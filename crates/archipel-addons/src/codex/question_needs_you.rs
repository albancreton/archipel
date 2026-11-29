//! `codex.question-needs-you`: while a question of the agent is open, the turn waits for
//! the user.
//!
//! Codex asks its questions without stopping ("Codex keeps working while you answer"), so
//! its adapter leaves the turn `running` for as long as the form is open. Nothing it sends
//! says whether Codex still works or only waits, and in every session seen it waited. An
//! app that shows which sessions need the user goes by the state, so a Codex question
//! never showed there. This addon says `requires_action` while a form is open and
//! `running` again once it is answered.
//!
//! The cost: a turn that does work while its question is open reads as waiting too.

use super::{is_codex, state_of};
use archipel_addon_api::{
    Addon, Agent, AgentRequest, Answer, Cx, Flow, Info, Keep, Kind, Origin, Update, Verdict,
};
use serde_json::{Value, json};
use std::collections::HashMap;

#[derive(Default)]
pub struct QuestionNeedsYou {
    /// By session, while its turn runs: the background work the adapter last said.
    running: HashMap<String, Value>,
    /// The open forms, each with its session.
    open: HashMap<u64, String>,
}

impl QuestionNeedsYou {
    fn asks(&self, session: &str) -> bool {
        self.open.values().any(|other| other == session)
    }

    fn state(state: &str, background: &Value) -> Value {
        json!({"sessionUpdate": "state_update", "state": state, "background": background})
    }
}

impl Addon for QuestionNeedsYou {
    fn info(&self) -> Info {
        Info {
            id: "codex.question-needs-you",
            kind: Kind::Fix,
            summary: "Says a turn waits for the user while a question of the agent is open.",
            because: "Codex asks without stopping and its adapter leaves the turn `running` \
                      while the form is open, so an app never shows that the session needs \
                      the user (codex-acp 2.12.1, Codex 0.172.0, November 2026).",
            until: "The adapter says `requires_action` when Codex only waits for the answer, \
                    or says in the form whether Codex still works.",
            scenario: Some("question.asked"),
        }
    }

    fn applies(&self, agent: &Agent<'_>) -> bool {
        is_codex(agent)
    }

    fn agent_request(&mut self, cx: &mut Cx<'_>, request: &mut AgentRequest<'_>) -> Verdict {
        if request.method != "elicitation/create"
            || request.from != Origin::Adapter
            || request.params["_meta"]["codex"]["delivery"] != "async"
        {
            return Verdict::Pass;
        }
        let Some(session) = request.params["sessionId"].as_str() else {
            return Verdict::Pass;
        };
        // A question outside a turn has no turn to keep waiting.
        let Some(background) = self.running.get(session) else {
            return Verdict::Pass;
        };
        if !self.asks(session) {
            // The state first, so that an app sees the form in a turn that waits.
            cx.append(session, Self::state("requires_action", background));
        }
        self.open.insert(request.id, session.to_owned());
        Verdict::Pass
    }

    fn answer(&mut self, cx: &mut Cx<'_>, answer: &mut Answer<'_>) -> Flow {
        if let Some(session) = self.open.remove(&answer.id)
            && !self.asks(&session)
            && let Some(background) = self.running.get(&session)
        {
            cx.append(&session, Self::state("running", background));
        }
        Flow::Pass
    }

    fn update(&mut self, _cx: &mut Cx<'_>, update: &mut Update<'_>) -> Keep {
        let session = update.session_id;
        let Some((state, background)) = state_of(update.update) else {
            return Keep::Yes;
        };
        if state == "running" {
            self.running.insert(session.to_owned(), background.clone());
            if self.asks(session) {
                update.update["state"] = json!("requires_action");
            }
        } else {
            // The turn is over, and with it the wait: a late answer starts another.
            self.running.remove(session);
            self.open.retain(|_, other| other != session);
        }
        Keep::Yes
    }

    fn stopped(&mut self, _cx: &mut Cx<'_>, _agent: &Agent<'_>, _why: &str) {
        self.running.clear();
        self.open.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{codex, update};
    use super::*;
    use crate::testing::{NoLog, frames};
    use archipel_addon_api::{Effect, Outcome};

    fn running(background: Value) -> Value {
        json!({"sessionUpdate": "state_update", "state": "running", "background": background})
    }

    fn question(session: &str, delivery: &str) -> Value {
        json!({"sessionId": session, "mode": "form", "message": "Codex keeps working while you answer.",
               "requestedSchema": {"type": "object", "properties": {}},
               "_meta": {"codex": {"delivery": delivery}}})
    }

    fn ask(addon: &mut QuestionNeedsYou, cx: &mut Cx<'_>, id: u64, params: &mut Value) {
        let mut request = AgentRequest {
            id,
            agent: codex(),
            from: Origin::Adapter,
            method: "elicitation/create",
            params,
        };
        assert_eq!(addon.agent_request(cx, &mut request), Verdict::Pass);
    }

    fn answered(addon: &mut QuestionNeedsYou, cx: &mut Cx<'_>, id: u64) {
        let params = question("s", "async");
        let mut outcome = Outcome::Result(json!({"action": "accept", "content": {}}));
        let before = outcome.clone();
        let mut answer = Answer {
            id,
            agent: codex(),
            from: Origin::App { name: None },
            method: "elicitation/create",
            params: &params,
            outcome: &mut outcome,
        };
        assert_eq!(addon.answer(cx, &mut answer), Flow::Pass);
        assert_eq!(outcome, before);
    }

    fn said(state: &str, background: Value) -> Effect {
        Effect::Append {
            session_id: "s".to_owned(),
            update: json!({"sessionUpdate": "state_update", "state": state, "background": background}),
        }
    }

    #[test]
    fn the_turn_waits_while_the_form_is_open_and_runs_again_once_it_is_answered() {
        let mut addon = QuestionNeedsYou::default();
        let mut cx = Cx::new(&NoLog, 1);
        let work = json!([{"type": "terminal", "terminalId": "t"}]);
        addon.update(&mut cx, &mut update(1, "s", &mut running(work.clone())));
        let mut form = question("s", "async");
        let before = form.clone();
        ask(&mut addon, &mut cx, 5, &mut form);
        assert_eq!(form, before, "the form goes on as it is");
        assert_eq!(cx.effects(), [said("requires_action", work.clone())]);
        // What the adapter says of the state meanwhile does not end the wait.
        let mut again = running(json!([]));
        assert_eq!(
            addon.update(&mut cx, &mut update(2, "s", &mut again)),
            Keep::Yes
        );
        assert_eq!(again["state"], "requires_action");
        assert_eq!(again["background"], json!([]));
        answered(&mut addon, &mut cx, 5);
        assert_eq!(
            cx.effects(),
            [said("requires_action", work), said("running", json!([]))]
        );
        let mut after = running(json!([]));
        addon.update(&mut cx, &mut update(3, "s", &mut after));
        assert_eq!(after["state"], "running");
    }

    #[test]
    fn with_two_forms_open_the_turn_waits_until_both_are_answered() {
        let mut addon = QuestionNeedsYou::default();
        let mut cx = Cx::new(&NoLog, 1);
        addon.update(&mut cx, &mut update(1, "s", &mut running(json!([]))));
        ask(&mut addon, &mut cx, 5, &mut question("s", "async"));
        ask(&mut addon, &mut cx, 6, &mut question("s", "async"));
        answered(&mut addon, &mut cx, 5);
        assert_eq!(cx.effects(), [said("requires_action", json!([]))]);
        answered(&mut addon, &mut cx, 6);
        assert_eq!(cx.effects().len(), 2);
        // An answer to something else changes nothing.
        answered(&mut addon, &mut cx, 77);
        assert_eq!(cx.effects().len(), 2);
    }

    #[test]
    fn a_turn_that_ends_with_its_form_open_is_over() {
        let mut addon = QuestionNeedsYou::default();
        let mut cx = Cx::new(&NoLog, 1);
        addon.update(&mut cx, &mut update(1, "s", &mut running(json!([]))));
        ask(&mut addon, &mut cx, 5, &mut question("s", "async"));
        let mut idle = json!({"sessionUpdate": "state_update", "state": "idle", "stopReason": "cancelled", "background": []});
        let before = idle.clone();
        addon.update(&mut cx, &mut update(2, "s", &mut idle));
        assert_eq!(idle, before);
        // The next turn runs, and the late answer says nothing of the state.
        let mut next = running(json!([]));
        addon.update(&mut cx, &mut update(3, "s", &mut next));
        assert_eq!(next["state"], "running");
        answered(&mut addon, &mut cx, 5);
        assert_eq!(cx.effects().len(), 1);
    }

    #[test]
    fn only_a_question_codex_asks_without_stopping_during_a_turn_counts() {
        let mut addon = QuestionNeedsYou::default();
        let mut cx = Cx::new(&NoLog, 1);
        // No turn runs.
        ask(&mut addon, &mut cx, 1, &mut question("s", "async"));
        addon.update(&mut cx, &mut update(1, "s", &mut running(json!([]))));
        // A form that does stop the turn: the adapter says the state itself.
        ask(&mut addon, &mut cx, 2, &mut question("s", "blocking"));
        // Another session's, one without a session, another addon's, and an approval.
        ask(&mut addon, &mut cx, 3, &mut question("other", "async"));
        ask(
            &mut addon,
            &mut cx,
            4,
            &mut json!({"_meta": {"codex": {"delivery": "async"}}}),
        );
        let mut params = question("s", "async");
        let mut theirs = AgentRequest {
            id: 5,
            agent: codex(),
            from: Origin::Addon("x.other"),
            method: "elicitation/create",
            params: &mut params,
        };
        addon.agent_request(&mut cx, &mut theirs);
        let mut approval = AgentRequest {
            id: 6,
            agent: codex(),
            from: Origin::Adapter,
            method: "session/request_permission",
            params: &mut params,
        };
        addon.agent_request(&mut cx, &mut approval);
        let mut other = json!({"sessionUpdate": "usage_update", "used": 1});
        addon.update(&mut cx, &mut update(2, "s", &mut other));
        assert!(cx.effects().is_empty());
        assert!(addon.open.is_empty());
    }

    #[test]
    fn an_adapter_that_stopped_has_no_open_question() {
        let mut addon = QuestionNeedsYou::default();
        let mut cx = Cx::new(&NoLog, 1);
        addon.update(&mut cx, &mut update(1, "s", &mut running(json!([]))));
        ask(&mut addon, &mut cx, 5, &mut question("s", "async"));
        addon.stopped(&mut cx, &codex(), "exited");
        answered(&mut addon, &mut cx, 5);
        assert_eq!(cx.effects().len(), 1);
        let mut next = running(json!([]));
        addon.update(&mut cx, &mut update(2, "s", &mut next));
        assert_eq!(next["state"], "running");
    }

    #[test]
    fn the_recorded_question_makes_its_turn_wait() {
        let mut addon = QuestionNeedsYou::default();
        let mut cx = Cx::new(&NoLog, 1);
        let mut asked = None;
        for (number, frame) in frames("codex-v2", "question").into_iter().enumerate() {
            let message = &frame["m"];
            let mut params = message["params"].clone();
            let session = params["sessionId"].as_str().unwrap_or_default().to_owned();
            if message["method"] == "session/update" {
                addon.update(
                    &mut cx,
                    &mut update(number as u64, &session, &mut params["update"]),
                );
            } else if message["method"] == "elicitation/create" {
                ask(&mut addon, &mut cx, number as u64, &mut params);
                asked = Some(number as u64);
            } else if frame["dir"] == "out" && message["result"]["action"].is_string() {
                answered(&mut addon, &mut cx, asked.expect("the question came first"));
            }
        }
        let states: Vec<&str> = cx
            .effects()
            .iter()
            .map(|effect| match effect {
                Effect::Append { update, .. } => update["state"].as_str().unwrap(),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(states, ["requires_action", "running"]);
    }
}
