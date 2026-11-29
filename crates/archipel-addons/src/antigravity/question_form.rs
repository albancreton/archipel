//! `antigravity.question-form`: a question the agent asks is a question an app can answer.
//!
//! Antigravity asks with a tool, `ask_question`. Its adapter passes that on as a tool call
//! that stays `pending`, writes the question and its options as text, and ends the turn: the
//! answer is whatever the user says next. ACP has a request for a question
//! (`elicitation/create` with a form), which apps draw with its options, and during which
//! the turn waits in `requires_action`. This addon asks that request when the turn would
//! end, keeps the turn waiting meanwhile, and sends the answer as the next message.
//!
//! | The user | What happens |
//! |---|---|
//! | answers the form | the answer is sent as a message, the agent completes its tool call, and the turn goes on |
//! | declines or cancels the form, or stops the turn | the turn ends as the adapter ended it |
//! | writes a message instead | the form is taken back; the message is the answer |
//!
//! If the agent does not take the message that carries the answer, the turn ends as the
//! adapter ended it.

use super::{call_of, idle, is_antigravity};
use crate::by_session::BySession;
use archipel_addon_api::{
    Addon, Agent, Cx, Flow, Info, Keep, Kind, Notification, Origin, Outcome, RemovedSession,
    Request, Response, Update, Verdict,
};
use serde_json::{Map, Value, json};

/// A question of the agent that has no answer yet.
struct Open {
    /// The `ask_question` tool call.
    call: String,
    questions: Vec<Question>,
    stage: Stage,
}

struct Question {
    text: String,
    options: Vec<String>,
    several: bool,
}

enum Stage {
    /// The agent has asked and its turn still runs.
    Said,
    /// The form is with the apps. `turn_end` is the held update that ends the turn.
    Asked { form: u64, turn_end: u64 },
    /// The answer is on its way to the agent as a message.
    Answering { prompt: u64, turn_end: u64 },
    /// The user wrote a message instead, and it is on its way to the agent.
    Written { prompt: u64, turn_end: u64 },
}

#[derive(Default)]
pub struct QuestionForm {
    /// By session.
    open: BySession<Open>,
}

impl QuestionForm {
    /// The session whose question is at a stage that `wanted` picks.
    fn session_at(&self, wanted: impl Fn(&Stage) -> bool) -> Option<String> {
        self.open
            .iter()
            .find(|(_, open)| wanted(&open.stage))
            .map(|(session, _)| session.to_owned())
    }

    /// Drops what is kept for `session`.
    fn forget(&mut self, session: &str) -> Option<Open> {
        self.open.remove(session)
    }

    /// The agent took the message that answers the question, or could not: the end of
    /// the turn that asked is dropped or said.
    fn sent(cx: &mut Cx<'_>, turn_end: u64, outcome: &Outcome) {
        match outcome {
            // A new turn runs, so the old one's end is not said.
            Outcome::Result(_) => cx.discard(turn_end),
            Outcome::Error { .. } => cx.release(turn_end, Verdict::Pass),
        }
    }

    /// Adds to the question's tool call what became of it: the answer, or that there is
    /// none. With an answer the adapter completes the call itself once it has the message.
    fn close(cx: &mut Cx<'_>, session: &str, call: &str, answer: Option<&str>) {
        let mut update = json!({"sessionUpdate": "tool_call_update", "toolCallId": call});
        match answer {
            Some(answer) => {
                update["rawOutput"] = json!(answer);
                update["content"] =
                    json!([{"type": "content", "content": {"type": "text", "text": answer}}]);
            }
            None => update["status"] = json!("cancelled"),
        }
        cx.append(session, update);
    }
}

impl Addon for QuestionForm {
    fn info(&self) -> Info {
        Info {
            id: "antigravity.question-form",
            kind: Kind::Fix,
            summary: "Asks the agent's question as a form, and sends the answer as the next \
                      message.",
            because: "Antigravity's adapter writes the agent's question as text, leaves its \
                      `ask_question` tool call pending and ends the turn; no question reaches \
                      the app as a request (agy 1.5.18, November 2026).",
            until: "The adapter asks the question with `elicitation/create`.",
            scenario: Some("question.asked"),
        }
    }

    fn applies(&self, agent: &Agent<'_>) -> bool {
        is_antigravity(agent)
    }

    fn update(&mut self, cx: &mut Cx<'_>, update: &mut Update<'_>) -> Keep {
        let session = update.session_id;
        if let Some(stop) = idle(update.update) {
            let Some(open) = self.open.get_mut(session) else {
                return Keep::Yes;
            };
            // Only a turn that ended by itself waits for the answer; one that was stopped
            // or failed is over.
            if !matches!(open.stage, Stage::Said) || stop != "end_turn" {
                self.forget(session);
                return Keep::Yes;
            }
            // The state first, so that an app sees the form in a turn that waits.
            cx.append(
                session,
                json!({"sessionUpdate": "state_update", "state": "requires_action", "background": []}),
            );
            let form = cx.ask("elicitation/create", form(session, open));
            open.stage = Stage::Asked {
                form,
                turn_end: update.id,
            };
            return Keep::Hold;
        }
        let (Some(input), Some(call)) = (
            call_of(update.update, "ask_question"),
            update.update["toolCallId"].as_str().map(str::to_owned),
        ) else {
            return Keep::Yes;
        };
        let questions = questions(input);
        if let Some(first) = questions.first() {
            // The adapter's title is "Run ask_question".
            update.update["title"] = json!(first.text);
        }
        match update.update["status"].as_str() {
            Some("completed" | "failed" | "cancelled") => {
                self.forget(session);
            }
            _ if questions.is_empty() => {}
            _ => {
                let stage = Stage::Said;
                self.open.insert(
                    &update.agent,
                    session,
                    Open {
                        call,
                        questions,
                        stage,
                    },
                );
            }
        }
        Keep::Yes
    }

    fn reply(&mut self, cx: &mut Cx<'_>, id: u64, outcome: &Outcome) {
        // The form's answer.
        if let Some(session) =
            self.session_at(|stage| matches!(stage, Stage::Asked { form, .. } if *form == id))
            && let Some(open) = self.open.get_mut(&session)
            && let Stage::Asked { turn_end, .. } = open.stage
        {
            let answered = outcome
                .result()
                .filter(|result| result["action"] == "accept");
            // A form accepted with nothing in it is no answer.
            let Some(answer) =
                answered.and_then(|result| answer(&open.questions, &result["content"]))
            else {
                Self::close(cx, &session, &open.call, None);
                cx.release(turn_end, Verdict::Pass);
                self.forget(&session);
                return;
            };
            Self::close(cx, &session, &open.call, Some(&answer));
            let prompt = cx.app_call(
                "session/prompt",
                json!({"sessionId": session, "prompt": [{"type": "text", "text": answer}]}),
            );
            open.stage = Stage::Answering { prompt, turn_end };
            return;
        }
        // The agent took the answer, or could not.
        if let Some(session) = self
            .session_at(|stage| matches!(stage, Stage::Answering { prompt, .. } if *prompt == id))
            && let Some(Open {
                stage: Stage::Answering { turn_end, .. },
                ..
            }) = self.forget(&session)
        {
            Self::sent(cx, turn_end, outcome);
        }
    }

    /// A message the user writes while the form is open is their answer. The turn's end
    /// stays held until the agent has taken the message, as it does for a form's answer.
    fn request(&mut self, cx: &mut Cx<'_>, request: &mut Request<'_>) -> Verdict {
        if request.method != "session/prompt" || !matches!(request.from, Origin::App { .. }) {
            return Verdict::Pass;
        }
        let session = request.params["sessionId"].as_str().unwrap_or_default();
        if let Some(open) = self.open.get_mut(session)
            && let Stage::Asked { form, turn_end } = open.stage
        {
            let said: Vec<&str> = request.params["prompt"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|part| part["text"].as_str())
                .collect();
            cx.withdraw(form);
            Self::close(cx, session, &open.call, Some(&said.join("\n")));
            let prompt = request.id;
            open.stage = Stage::Written { prompt, turn_end };
        }
        Verdict::Pass
    }

    /// The agent took the message the user wrote instead, or the adapter or another addon
    /// refused it.
    fn response(&mut self, cx: &mut Cx<'_>, response: &mut Response<'_>) -> Flow {
        let session = response.params["sessionId"].as_str().unwrap_or_default();
        if let Some(Open {
            stage: Stage::Written { prompt, turn_end },
            ..
        }) = self.open.get(session)
            && *prompt == response.id
        {
            Self::sent(cx, *turn_end, response.outcome);
            self.forget(session);
        }
        Flow::Pass
    }

    /// Stopping the turn while the form is open ends the wait.
    fn notification(&mut self, cx: &mut Cx<'_>, notification: &mut Notification<'_>) -> Keep {
        let session = notification.params["sessionId"]
            .as_str()
            .unwrap_or_default();
        if notification.method == "session/cancel"
            && let Some(Open {
                call,
                stage: Stage::Asked { form, turn_end },
                ..
            }) = self.open.get(session)
        {
            cx.withdraw(*form);
            Self::close(cx, session, call, None);
            cx.release(*turn_end, Verdict::Pass);
            self.forget(session);
        }
        Keep::Yes
    }

    /// What the daemon held or asked for the adapter has ended with it. Left here is a
    /// question the agent had only said. Kept, it would be asked when a later turn ends.
    fn stopped(&mut self, _cx: &mut Cx<'_>, agent: &Agent<'_>, _why: &str) {
        self.open.stopped(agent);
    }

    /// The daemon no longer has the session: nothing is kept of it, nor of its subagents'
    /// sessions, whose ids could otherwise be taken for those of sessions to come.
    fn session_removed(&mut self, _cx: &mut Cx<'_>, session: &RemovedSession<'_>) {
        for id in crate::by_session::ids_of(session) {
            self.forget(id);
        }
    }
}

/// The questions of an `ask_question` call. Options have been seen as plain strings.
fn questions(input: &Value) -> Vec<Question> {
    let list = input["questions"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    list.iter()
        .filter_map(|question| {
            Some(Question {
                text: question["question"].as_str()?.to_owned(),
                options: question["options"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|option| option.as_str().or_else(|| option["label"].as_str()))
                    .map(str::to_owned)
                    .collect(),
                several: question["is_multi_select"] == true,
            })
        })
        .collect()
}

/// The form for the questions, with the field names Claude's adapter uses: `question_0`,
/// and `question_0_custom` for an answer in the user's own words.
fn form(session: &str, open: &Open) -> Value {
    let mut fields = Map::new();
    for (number, question) in open.questions.iter().enumerate() {
        let field = if question.options.is_empty() {
            json!({"type": "string", "title": question.text})
        } else if question.several {
            json!({"type": "array", "title": question.text,
                   "items": {"type": "string", "enum": question.options}})
        } else {
            let choices: Vec<Value> = question
                .options
                .iter()
                .map(|option| json!({"const": option, "title": option}))
                .collect();
            json!({"type": "string", "title": question.text, "oneOf": choices})
        };
        fields.insert(format!("question_{number}"), field);
        if !question.options.is_empty() {
            fields.insert(
                format!("question_{number}_custom"),
                json!({"type": "string", "title": "Other", "description": "Your own answer (optional)."}),
            );
        }
    }
    let message = match open.questions.as_slice() {
        [only] => only.text.clone(),
        several => format!("The agent has {} questions", several.len()),
    };
    json!({"mode": "form", "sessionId": session, "toolCallId": open.call, "message": message,
           "requestedSchema": {"type": "object", "properties": fields}})
}

/// The message that says a filled form to the agent. With one question it is the answer
/// alone; with several, each question with its answer. `None` when nothing was filled in.
fn answer(questions: &[Question], content: &Value) -> Option<String> {
    let answers: Vec<String> = (0..questions.len())
        .map(|number| {
            let chosen = match &content[format!("question_{number}")] {
                Value::String(one) => vec![one.as_str()],
                Value::Array(several) => several.iter().filter_map(Value::as_str).collect(),
                _ => Vec::new(),
            };
            let own = content[format!("question_{number}_custom")].as_str();
            let all: Vec<&str> = chosen
                .into_iter()
                .chain(own)
                .filter(|part| !part.trim().is_empty())
                .collect();
            all.join(", ")
        })
        .collect();
    if answers.iter().all(String::is_empty) {
        return None;
    }
    Some(match (questions, answers.as_slice()) {
        ([_], [only]) => only.clone(),
        _ => questions
            .iter()
            .zip(&answers)
            .map(|(question, answer)| format!("{}: {answer}", question.text))
            .collect::<Vec<_>>()
            .join("\n"),
    })
}

#[cfg(test)]
mod tests {
    use super::super::tests::{agy, other_agy, update};
    use super::*;
    use crate::testing::{NoLog, recorded, removed, update_of};
    use archipel_addon_api::Effect;

    const TURN_END: u64 = 40;

    fn asks(status: &str) -> Value {
        json!({"sessionUpdate": "tool_call_update", "toolCallId": "c1", "name": "ask_question", "status": status,
               "title": "Run ask_question",
               "rawInput": {"questions": [{"is_multi_select": false, "options": ["Red", "Blue"], "question": "Which colour?"}]}})
    }

    fn turn_ends(stop: &str) -> Value {
        json!({"sessionUpdate": "state_update", "state": "idle", "stopReason": stop, "background": []})
    }

    /// An addon whose question is with the apps, and the id of its form.
    fn asked() -> (QuestionForm, u64) {
        let mut addon = QuestionForm::default();
        let mut cx = Cx::new(&NoLog, 1);
        let mut call = asks("pending");
        assert_eq!(addon.update(&mut cx, &mut update(1, &mut call)), Keep::Yes);
        assert_eq!(call["title"], "Which colour?");
        assert!(cx.effects().is_empty());
        assert_eq!(
            addon.update(&mut cx, &mut update(TURN_END, &mut turn_ends("end_turn"))),
            Keep::Hold
        );
        let form = json!({"mode": "form", "sessionId": "s", "toolCallId": "c1", "message": "Which colour?",
            "requestedSchema": {"type": "object", "properties": {
                "question_0": {"type": "string", "title": "Which colour?",
                               "oneOf": [{"const": "Red", "title": "Red"}, {"const": "Blue", "title": "Blue"}]},
                "question_0_custom": {"type": "string", "title": "Other", "description": "Your own answer (optional)."}}}});
        assert_eq!(
            cx.effects(),
            [
                Effect::Append {
                    session_id: "s".to_owned(),
                    update: json!({"sessionUpdate": "state_update", "state": "requires_action", "background": []}),
                },
                Effect::Ask {
                    id: 1,
                    method: "elicitation/create".to_owned(),
                    params: form
                },
            ]
        );
        (addon, 1)
    }

    fn closed(answer: Option<&str>) -> Effect {
        let update = match answer {
            Some(answer) => {
                json!({"sessionUpdate": "tool_call_update", "toolCallId": "c1",
                "rawOutput": answer, "content": [{"type": "content", "content": {"type": "text", "text": answer}}]})
            }
            None => {
                json!({"sessionUpdate": "tool_call_update", "toolCallId": "c1", "status": "cancelled"})
            }
        };
        Effect::Append {
            session_id: "s".to_owned(),
            update,
        }
    }

    fn app_prompt<'a>(params: &'a mut Value, from: Origin<'a>) -> Request<'a> {
        Request {
            id: 9,
            agent: agy(),
            from,
            method: "session/prompt",
            params,
        }
    }

    #[test]
    fn the_forms_answer_is_sent_as_a_message_and_the_old_turns_end_is_never_said() {
        let (mut addon, form) = asked();
        let mut cx = Cx::new(&NoLog, 2);
        let filled = Outcome::Result(json!({"action": "accept", "content": {"question_0": "Red"}}));
        addon.reply(&mut cx, form, &filled);
        assert_eq!(
            cx.effects(),
            [
                closed(Some("Red")),
                Effect::AppCall {
                    id: 2,
                    method: "session/prompt".to_owned(),
                    params: json!({"sessionId": "s", "prompt": [{"type": "text", "text": "Red"}]}),
                },
            ]
        );
        // Its own message is not taken for a message of the user.
        let mut own = json!({"sessionId": "s", "prompt": [{"type": "text", "text": "Red"}]});
        let mut cx = Cx::new(&NoLog, 3);
        assert_eq!(
            addon.request(
                &mut cx,
                &mut app_prompt(&mut own, Origin::Addon("antigravity.question-form"))
            ),
            Verdict::Pass
        );
        assert!(cx.effects().is_empty());
        // An answer to something it did not ask changes nothing.
        addon.reply(&mut cx, 77, &Outcome::Result(json!({})));
        assert!(cx.effects().is_empty());
        addon.reply(&mut cx, 2, &Outcome::Result(json!({"messageId": "m"})));
        assert_eq!(cx.effects(), [Effect::Discard { id: TURN_END }]);
        assert!(addon.open.get("s").is_none());
    }

    #[test]
    fn if_the_agent_does_not_take_the_answer_the_turn_ends_as_it_had() {
        let (mut addon, form) = asked();
        let mut cx = Cx::new(&NoLog, 2);
        addon.reply(
            &mut cx,
            form,
            &Outcome::Result(
                json!({"action": "accept", "content": {"question_0_custom": "Green"}}),
            ),
        );
        let mut cx = Cx::new(&NoLog, 3);
        addon.reply(
            &mut cx,
            2,
            &Outcome::Error {
                code: -32000,
                message: "gone".to_owned(),
                data: None,
            },
        );
        assert_eq!(
            cx.effects(),
            [Effect::Release {
                id: TURN_END,
                verdict: Verdict::Pass
            }]
        );
        assert!(addon.open.get("s").is_none());
    }

    #[test]
    fn a_form_that_is_declined_or_cancelled_lets_the_turn_end() {
        for outcome in [
            Outcome::Result(json!({"action": "decline"})),
            Outcome::Result(json!({"action": "cancel"})),
            Outcome::Error {
                code: -32800,
                message: "cancelled".to_owned(),
                data: None,
            },
        ] {
            let (mut addon, form) = asked();
            let mut cx = Cx::new(&NoLog, 2);
            addon.reply(&mut cx, form, &outcome);
            assert_eq!(
                cx.effects(),
                [
                    closed(None),
                    Effect::Release {
                        id: TURN_END,
                        verdict: Verdict::Pass
                    }
                ]
            );
            assert!(addon.open.get("s").is_none());
        }
    }

    #[test]
    fn a_message_written_instead_is_the_answer_and_takes_the_form_back() {
        let (mut addon, form) = asked();
        let mut cx = Cx::new(&NoLog, 2);
        let mut said =
            json!({"sessionId": "s", "prompt": [{"type": "text", "text": "Green, please"}]});
        let before = said.clone();
        assert_eq!(
            addon.request(
                &mut cx,
                &mut app_prompt(&mut said, Origin::App { name: None })
            ),
            Verdict::Pass
        );
        assert_eq!(said, before);
        // The turn's end stays held until the agent has the message.
        assert_eq!(
            cx.effects(),
            [Effect::Withdraw { id: form }, closed(Some("Green, please"))]
        );
        // The answer to another request, also one with the same number, is not it.
        let mut cx = Cx::new(&NoLog, 3);
        let taken = Outcome::Result(json!({"messageId": "m"}));
        prompt_answered(&mut addon, &mut cx, 8, "s", taken.clone());
        prompt_answered(&mut addon, &mut cx, 9, "other", taken.clone());
        assert!(cx.effects().is_empty());
        prompt_answered(&mut addon, &mut cx, 9, "s", taken);
        assert_eq!(cx.effects(), [Effect::Discard { id: TURN_END }]);
        assert!(addon.open.get("s").is_none());
    }

    /// The adapter's answer to a message for `session`. `app_prompt` makes the one with
    /// the id 9.
    fn prompt_answered(
        addon: &mut QuestionForm,
        cx: &mut Cx<'_>,
        id: u64,
        session: &str,
        mut outcome: Outcome,
    ) {
        let mut response = Response {
            id,
            agent: agy(),
            from: Origin::App { name: None },
            method: "session/prompt",
            params: &json!({"sessionId": session}),
            outcome: &mut outcome,
        };
        assert_eq!(addon.response(cx, &mut response), Flow::Pass);
    }

    #[test]
    fn if_the_message_written_instead_is_refused_the_turn_ends_as_it_had() {
        let (mut addon, _) = asked();
        let mut cx = Cx::new(&NoLog, 2);
        let mut said = json!({"sessionId": "s", "prompt": [{"type": "text", "text": "Green"}]});
        addon.request(
            &mut cx,
            &mut app_prompt(&mut said, Origin::App { name: None }),
        );
        let mut cx = Cx::new(&NoLog, 3);
        let refused = Outcome::Error {
            code: -32000,
            message: "no".to_owned(),
            data: None,
        };
        prompt_answered(&mut addon, &mut cx, 9, "s", refused);
        // Without this the session's last state would be the addon's `requires_action`.
        assert_eq!(
            cx.effects(),
            [Effect::Release {
                id: TURN_END,
                verdict: Verdict::Pass
            }]
        );
        assert!(addon.open.get("s").is_none());
    }

    #[test]
    fn a_form_accepted_with_nothing_in_it_is_no_answer() {
        for content in [
            json!({}),
            json!({"question_0": "", "question_0_custom": " "}),
        ] {
            let (mut addon, form) = asked();
            let mut cx = Cx::new(&NoLog, 2);
            let empty = Outcome::Result(json!({"action": "accept", "content": content}));
            addon.reply(&mut cx, form, &empty);
            assert_eq!(
                cx.effects(),
                [
                    closed(None),
                    Effect::Release {
                        id: TURN_END,
                        verdict: Verdict::Pass
                    }
                ]
            );
        }
    }

    #[test]
    fn a_question_said_before_the_adapter_stopped_is_not_asked_after_a_later_turn() {
        let mut addon = QuestionForm::default();
        let mut cx = Cx::new(&NoLog, 1);
        addon.update(&mut cx, &mut update(1, &mut asks("pending")));
        // Another Antigravity agent's question, in a session of its own.
        let other = other_agy();
        let mut theirs = asks("pending");
        addon.update(&mut cx, &mut update_of(other, 2, "t", &mut theirs));
        // The adapter stops before it ends the turn. The daemon ends the turn itself, and
        // no hook sees that.
        addon.stopped(&mut cx, &agy(), "exited");
        assert_eq!(
            addon.update(&mut cx, &mut update(3, &mut turn_ends("end_turn"))),
            Keep::Yes
        );
        assert!(cx.effects().is_empty());
        // The other agent's adapter runs on, and its question is asked.
        let mut over = turn_ends("end_turn");
        assert_eq!(
            addon.update(&mut cx, &mut update_of(other, 4, "t", &mut over)),
            Keep::Hold
        );
    }

    #[test]
    fn a_forgotten_session_has_no_question() {
        let mut addon = QuestionForm::default();
        let mut cx = Cx::new(&NoLog, 1);
        addon.update(&mut cx, &mut update(1, &mut asks("pending")));
        assert!(addon.open.get("s").is_some());
        addon.session_removed(&mut cx, &removed(agy(), "s", &[]));
        assert!(addon.open.get("s").is_none());
        assert_eq!(
            addon.update(&mut cx, &mut update(2, &mut turn_ends("end_turn"))),
            Keep::Yes
        );
        assert!(cx.effects().is_empty());
    }

    #[test]
    fn stopping_the_turn_while_the_form_is_open_takes_it_back_and_ends_the_turn() {
        let (mut addon, form) = asked();
        let mut cx = Cx::new(&NoLog, 2);
        let mut params = json!({"sessionId": "s"});
        let mut cancel = Notification {
            id: 9,
            agent: agy(),
            from: Origin::App { name: None },
            method: "session/cancel",
            params: &mut params,
        };
        assert_eq!(addon.notification(&mut cx, &mut cancel), Keep::Yes);
        assert_eq!(
            cx.effects(),
            [
                Effect::Withdraw { id: form },
                closed(None),
                Effect::Release {
                    id: TURN_END,
                    verdict: Verdict::Pass
                }
            ]
        );
    }

    #[test]
    fn nothing_is_asked_when_the_turn_was_stopped_or_the_question_was_answered_in_it() {
        let mut addon = QuestionForm::default();
        let mut cx = Cx::new(&NoLog, 1);
        addon.update(&mut cx, &mut update(1, &mut asks("pending")));
        assert_eq!(
            addon.update(&mut cx, &mut update(2, &mut turn_ends("cancelled"))),
            Keep::Yes
        );
        addon.update(&mut cx, &mut update(3, &mut asks("pending")));
        addon.update(&mut cx, &mut update(4, &mut asks("completed")));
        assert_eq!(
            addon.update(&mut cx, &mut update(5, &mut turn_ends("end_turn"))),
            Keep::Yes
        );
        // A message while the agent still works is an ordinary one.
        addon.update(&mut cx, &mut update(6, &mut asks("pending")));
        let mut said = json!({"sessionId": "s", "prompt": [{"type": "text", "text": "x"}]});
        addon.request(
            &mut cx,
            &mut app_prompt(&mut said, Origin::App { name: None }),
        );
        assert!(cx.effects().is_empty());
    }

    #[test]
    fn several_questions_make_one_form_and_one_message() {
        let input = json!({"questions": [
            {"question": "Colour?", "options": ["Red", "Blue"], "is_multi_select": true},
            {"question": "Name?"},
            {"no": "question"},
        ]});
        let open = Open {
            call: "c".to_owned(),
            questions: questions(&input),
            stage: Stage::Said,
        };
        let form = form("s", &open);
        assert_eq!(form["message"], "The agent has 2 questions");
        assert_eq!(
            form["requestedSchema"]["properties"],
            json!({"question_0": {"type": "array", "title": "Colour?", "items": {"type": "string", "enum": ["Red", "Blue"]}},
                   "question_0_custom": {"type": "string", "title": "Other", "description": "Your own answer (optional)."},
                   "question_1": {"type": "string", "title": "Name?"}})
        );
        let filled = json!({"question_0": ["Red", "Blue"], "question_0_custom": "also green", "question_1": "Ada"});
        assert_eq!(
            answer(&open.questions, &filled).unwrap(),
            "Colour?: Red, Blue, also green\nName?: Ada"
        );
        // One of them answered is an answer; none is not.
        assert_eq!(
            answer(&open.questions, &json!({"question_1": "Ada"})).unwrap(),
            "Colour?: \nName?: Ada"
        );
        assert_eq!(answer(&open.questions, &json!({})), None);
    }

    #[test]
    fn the_recorded_question_is_asked_when_its_turn_ends() {
        let mut addon = QuestionForm::default();
        let mut cx = Cx::new(&NoLog, 1);
        let mut held = 0;
        for (number, (_, mut body)) in recorded("question").into_iter().enumerate() {
            if addon.update(&mut cx, &mut update(number as u64, &mut body)) == Keep::Hold {
                held += 1;
                break;
            }
        }
        assert_eq!(held, 1);
        let Effect::Ask { params, .. } = &cx.effects()[1] else {
            panic!("{:?}", cx.effects());
        };
        assert_eq!(params["message"], "Which colour do you prefer?");
        assert_eq!(
            params["requestedSchema"]["properties"]["question_0"]["oneOf"][1]["const"],
            "Blue"
        );
    }
}
