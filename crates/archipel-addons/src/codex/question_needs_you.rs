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
use crate::by_session::BySession;
use archipel_addon_api::{
    Addon, Agent, AgentRequest, Answer, Cx, Flow, Info, Keep, Kind, Origin, RemovedSession, Update,
    Verdict,
};
use serde_json::{Value, json};

/// A turn that runs.
#[derive(Default)]
struct Turn {
    /// What the adapter last said: `running`, or `requires_action` while an approval is
    /// open.
    state: String,
    /// The background work the adapter last said.
    background: Value,
    /// The open forms.
    open: Vec<u64>,
}

impl Turn {
    /// Whether the adapter says the turn runs. One that waits for an approval reads
    /// `requires_action` already, and the addon has nothing to say of it.
    fn only_runs(&self) -> bool {
        self.state == "running"
    }
}

#[derive(Default)]
pub struct QuestionNeedsYou {
    /// By session, while its turn runs.
    turns: BySession<Turn>,
}

impl QuestionNeedsYou {
    fn state(state: &str, background: &Value) -> Value {
        json!({"sessionUpdate": "state_update", "state": state, "background": background})
    }

    /// Drops what is kept for `session`.
    fn forget(&mut self, session: &str) {
        self.turns.remove(session);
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
        let Some(turn) = self.turns.get_mut(session) else {
            return Verdict::Pass;
        };
        if turn.open.is_empty() && turn.only_runs() {
            // The state first, so that an app sees the form in a turn that waits.
            cx.append(session, Self::state("requires_action", &turn.background));
        }
        turn.open.push(request.id);
        Verdict::Pass
    }

    fn answer(&mut self, cx: &mut Cx<'_>, answer: &mut Answer<'_>) -> Flow {
        let asked = self
            .turns
            .iter_mut()
            .find(|(_, turn)| turn.open.contains(&answer.id));
        if let Some((session, turn)) = asked {
            turn.open.retain(|form| *form != answer.id);
            if turn.open.is_empty() && turn.only_runs() {
                cx.append(session, Self::state("running", &turn.background));
            }
        }
        Flow::Pass
    }

    fn update(&mut self, _cx: &mut Cx<'_>, update: &mut Update<'_>) -> Keep {
        let session = update.session_id;
        let Some((state, background)) = state_of(update.update) else {
            return Keep::Yes;
        };
        if state == "idle" {
            // The turn is over, and with it the wait: a late answer starts another.
            self.forget(session);
            return Keep::Yes;
        }
        // The turn goes on, also while it waits for an approval: the adapter says
        // `requires_action` for one, and a form that is open then stays open.
        let turn = self.turns.entry(&update.agent, session);
        turn.state = state.to_owned();
        turn.background = background.clone();
        if turn.only_runs() && !turn.open.is_empty() {
            update.update["state"] = json!("requires_action");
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
    use super::super::tests::{codex, other_codex, update};
    use super::*;
    use crate::testing::{NoLog, frames, removed, update_of};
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
        assert!(addon.turns.get("s").unwrap().open.is_empty());
    }

    fn waits_for_an_approval() -> Value {
        json!({"sessionUpdate": "state_update", "state": "requires_action", "background": []})
    }

    #[test]
    fn an_approval_asked_while_the_form_is_open_does_not_end_the_wait() {
        let mut addon = QuestionNeedsYou::default();
        let mut cx = Cx::new(&NoLog, 1);
        addon.update(&mut cx, &mut update(1, "s", &mut running(json!([]))));
        ask(&mut addon, &mut cx, 5, &mut question("s", "async"));
        // Codex goes on and asks for an approval: the adapter says the state itself.
        let mut approval = waits_for_an_approval();
        let before = approval.clone();
        addon.update(&mut cx, &mut update(2, "s", &mut approval));
        assert_eq!(approval, before);
        // The approval is given. The form is still open, so the turn still waits.
        let mut after = running(json!([]));
        addon.update(&mut cx, &mut update(3, "s", &mut after));
        assert_eq!(after["state"], "requires_action");
        answered(&mut addon, &mut cx, 5);
        assert_eq!(
            cx.effects(),
            [
                said("requires_action", json!([])),
                said("running", json!([]))
            ]
        );
    }

    #[test]
    fn a_form_asked_while_an_approval_is_open_keeps_the_turn_waiting_after_it() {
        let mut addon = QuestionNeedsYou::default();
        let mut cx = Cx::new(&NoLog, 1);
        addon.update(&mut cx, &mut update(1, "s", &mut running(json!([]))));
        addon.update(&mut cx, &mut update(2, "s", &mut waits_for_an_approval()));
        // The turn waits already: nothing to say, but the form counts.
        ask(&mut addon, &mut cx, 5, &mut question("s", "async"));
        ask(&mut addon, &mut cx, 6, &mut question("s", "async"));
        // A form answered while the approval is open does not make the turn run.
        answered(&mut addon, &mut cx, 6);
        assert!(cx.effects().is_empty());
        let mut after = running(json!([]));
        addon.update(&mut cx, &mut update(3, "s", &mut after));
        assert_eq!(after["state"], "requires_action");
        answered(&mut addon, &mut cx, 5);
        assert_eq!(cx.effects(), [said("running", json!([]))]);
    }

    #[test]
    fn an_adapter_that_stopped_has_no_open_question_and_another_agents_keeps_its_own() {
        let mut addon = QuestionNeedsYou::default();
        let mut cx = Cx::new(&NoLog, 1);
        addon.update(&mut cx, &mut update(1, "s", &mut running(json!([]))));
        ask(&mut addon, &mut cx, 5, &mut question("s", "async"));
        // A second Codex agent, with a question of its own open.
        let other = other_codex();
        let mut theirs = running(json!([]));
        addon.update(&mut cx, &mut update_of(other, 2, "t", &mut theirs));
        ask(&mut addon, &mut cx, 6, &mut question("t", "async"));
        assert_eq!(cx.effects().len(), 2);

        addon.stopped(&mut cx, &codex(), "exited");
        answered(&mut addon, &mut cx, 5);
        assert_eq!(cx.effects().len(), 2);
        let mut next = running(json!([]));
        addon.update(&mut cx, &mut update(3, "s", &mut next));
        assert_eq!(next["state"], "running");
        // The other agent's turn still waits, until its own form is answered.
        let mut still = running(json!([]));
        addon.update(&mut cx, &mut update_of(other, 4, "t", &mut still));
        assert_eq!(still["state"], "requires_action");
        answered(&mut addon, &mut cx, 6);
        assert_eq!(cx.effects().len(), 3);
    }

    #[test]
    fn a_forgotten_session_has_no_turn_and_no_open_question() {
        let mut addon = QuestionNeedsYou::default();
        let mut cx = Cx::new(&NoLog, 1);
        addon.update(&mut cx, &mut update(1, "s", &mut running(json!([]))));
        ask(&mut addon, &mut cx, 5, &mut question("s", "async"));
        // A subagent's session has a turn of its own, which goes with the session.
        addon.update(&mut cx, &mut update(2, "child", &mut running(json!([]))));
        let subagents = ["child".to_owned()];
        addon.session_removed(&mut cx, &removed(codex(), "s", &subagents));
        answered(&mut addon, &mut cx, 5);
        assert_eq!(cx.effects().len(), 1);
        assert!(addon.turns.get("s").is_none());
        assert!(addon.turns.get("child").is_none());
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
