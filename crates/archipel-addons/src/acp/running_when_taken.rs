//! `acp.running-when-taken`: when a prompt is answered, the session already reads `running`.
//!
//! An app sends a message, waits for the answer, then waits for the session to be `idle`
//! again. In ACP v2 the answer only says that the message was taken; `state_update`
//! `running` may follow it, and with most adapters it does. In between the session still
//! reads `idle` (or nothing, in a new session), and the app takes the turn for finished.
//!
//! So this addon holds the answer to a `session/prompt` until the adapter has said what the
//! session does, and lets it go right after that update. A prompt that starts no turn is
//! answered after [`LIMIT`].

use archipel_addon_api::{
    Addon, Agent, Cx, Flow, Info, Kind, Outcome, RemovedSession, Request, Response, Update, Verdict,
};
use std::{collections::HashMap, time::Duration};

/// How long an answer waits for the adapter to say that the turn runs. The recorded sessions
/// have it within 2 ms.
pub const LIMIT: Duration = Duration::from_secs(2);

/// A prompt sent to a session that was not at work, and not yet answered to whoever sent it.
struct Prompt {
    agent: String,
    session: String,
    /// The adapter has said since that the turn runs, or that it is over.
    moved: bool,
    /// The answer is here and held.
    held: bool,
}

#[derive(Default)]
pub struct RunningWhenTaken {
    /// By the id of the request.
    prompts: HashMap<u64, Prompt>,
    /// By the id of the timer: the request whose answer it releases.
    timers: HashMap<u64, u64>,
}

fn at_work(cx: &Cx<'_>, session: &str) -> bool {
    cx.session(session)
        .and_then(|info| info.state)
        .is_some_and(|state| state == "running" || state == "requires_action")
}

impl Addon for RunningWhenTaken {
    fn info(&self) -> Info {
        Info {
            id: "acp.running-when-taken",
            kind: Kind::Fix,
            summary: "A prompt is answered once the session reads `running`, so that an app \
                      which then waits for `idle` waits for the turn.",
            because: "ACP v2 lets an adapter answer `session/prompt` before it says \
                      `state_update` `running` (claude-agent-acp 0.109.1, and the v1 adapters \
                      behind the translation).",
            until: "ACP has an adapter say `running` before it answers the prompt, and the \
                    adapters do.",
            scenario: None,
        }
    }

    fn request(&mut self, cx: &mut Cx<'_>, request: &mut Request<'_>) -> Verdict {
        if request.method == "session/prompt"
            && let Some(session) = request.params["sessionId"].as_str()
            // A message to a turn that runs has nothing to wait for.
            && !at_work(cx, session)
        {
            let prompt = Prompt {
                agent: request.agent.id.to_owned(),
                session: session.to_owned(),
                moved: false,
                held: false,
            };
            self.prompts.insert(request.id, prompt);
        }
        Verdict::Pass
    }

    fn response(&mut self, cx: &mut Cx<'_>, response: &mut Response<'_>) -> Flow {
        let Some(prompt) = self.prompts.get_mut(&response.id) else {
            return Flow::Pass;
        };
        let refused = matches!(response.outcome, Outcome::Error { .. });
        if refused || prompt.moved || at_work(cx, &prompt.session) {
            self.prompts.remove(&response.id);
            return Flow::Pass;
        }
        prompt.held = true;
        let timer = cx.wake(LIMIT);
        self.timers.insert(timer, response.id);
        Flow::Hold
    }

    fn update(&mut self, cx: &mut Cx<'_>, update: &mut Update<'_>) -> archipel_addon_api::Keep {
        let body = &*update.update;
        // An `idle` without a stop reason ends no turn: it only says what runs in the
        // background.
        let turn = body["sessionUpdate"] == "state_update"
            && (body["state"] != "idle" || !body["stopReason"].is_null());
        if turn {
            let mut answered = Vec::new();
            for (request, prompt) in &mut self.prompts {
                if prompt.session == update.session_id {
                    prompt.moved = true;
                    if prompt.held {
                        answered.push(*request);
                    }
                }
            }
            answered.sort_unstable();
            for request in answered {
                self.prompts.remove(&request);
                // After this update, not before it: the app is to see the turn run first.
                cx.release_after(request);
            }
        }
        archipel_addon_api::Keep::Yes
    }

    fn timer(&mut self, cx: &mut Cx<'_>, id: u64) {
        if let Some(request) = self.timers.remove(&id)
            && self.prompts.remove(&request).is_some()
        {
            cx.release(request, Verdict::Pass);
        }
    }

    /// The daemon has failed what waited for this adapter, the held answers included.
    fn stopped(&mut self, _cx: &mut Cx<'_>, agent: &Agent<'_>, _why: &str) {
        self.prompts.retain(|_, prompt| prompt.agent != agent.id);
    }

    fn session_removed(&mut self, cx: &mut Cx<'_>, session: &RemovedSession<'_>) {
        self.prompts.retain(|request, prompt| {
            let gone = prompt.session == session.session_id;
            if gone && prompt.held {
                cx.release(*request, Verdict::Pass);
            }
            !gone
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{agent, removed, update_of};
    use archipel_addon_api::{Effect, Origin, SessionInfo, Sessions};
    use serde_json::{Value, json};

    /// A session `s` in this state.
    struct In(Option<&'static str>);

    impl Sessions for In {
        fn last_update(&self, _session_id: &str, _kind: &str) -> Option<Value> {
            None
        }

        fn session(&self, _session_id: &str) -> Option<SessionInfo> {
            Some(SessionInfo {
                root: "s".to_owned(),
                agent: "a".to_owned(),
                cwd: "/w".to_owned(),
                title: None,
                state: self.0.map(str::to_owned),
            })
        }
    }

    const NEW: In = In(None);
    const IDLE: In = In(Some("idle"));
    const RUNNING: In = In(Some("running"));

    fn send(addon: &mut RunningWhenTaken, log: &In, id: u64) {
        let mut params = json!({"sessionId": "s", "prompt": []});
        let mut cx = Cx::new(log, 100);
        let verdict = addon.request(
            &mut cx,
            &mut Request {
                id,
                agent: agent("a", None, None),
                from: Origin::App { name: None },
                method: "session/prompt",
                params: &mut params,
            },
        );
        assert_eq!((verdict, cx.effects()), (Verdict::Pass, &[][..]));
    }

    fn answer(
        addon: &mut RunningWhenTaken,
        log: &In,
        id: u64,
        mut outcome: Outcome,
    ) -> (Flow, Vec<Effect>) {
        let params = json!({"sessionId": "s"});
        let mut cx = Cx::new(log, 200);
        let flow = addon.response(
            &mut cx,
            &mut Response {
                id,
                agent: agent("a", None, None),
                from: Origin::App { name: None },
                method: "session/prompt",
                params: &params,
                outcome: &mut outcome,
            },
        );
        (flow, cx.effects().to_vec())
    }

    fn says(addon: &mut RunningWhenTaken, session: &str, mut body: Value) -> Vec<Effect> {
        let mut cx = Cx::new(&IDLE, 300);
        addon.update(
            &mut cx,
            &mut update_of(agent("a", None, None), 9, session, &mut body),
        );
        cx.effects().to_vec()
    }

    fn fire(addon: &mut RunningWhenTaken, timer: u64) -> Vec<Effect> {
        let mut cx = Cx::new(&IDLE, 400);
        addon.timer(&mut cx, timer);
        cx.effects().to_vec()
    }

    fn state(state: &str) -> Value {
        json!({"sessionUpdate": "state_update", "state": state})
    }

    fn taken() -> Outcome {
        Outcome::Result(json!({"messageId": "m"}))
    }

    fn release(id: u64) -> Effect {
        Effect::Release {
            id,
            verdict: Verdict::Pass,
        }
    }

    fn wake(id: u64, after: Duration) -> Effect {
        Effect::Wake { id, after }
    }

    #[test]
    fn an_answer_that_comes_first_waits_for_the_turn_to_run_and_follows_it() {
        for log in [NEW, IDLE] {
            let mut addon = RunningWhenTaken::default();
            send(&mut addon, &log, 1);
            let held = answer(&mut addon, &log, 1, taken());
            assert_eq!(held, (Flow::Hold, vec![wake(200, LIMIT)]));
            assert_eq!(says(&mut addon, "other", state("running")), []);
            assert_eq!(
                says(&mut addon, "s", state("running")),
                [Effect::ReleaseAfter { id: 1 }]
            );
            assert_eq!(
                fire(&mut addon, 200),
                [],
                "the limit has nothing left to do"
            );
        }
    }

    #[test]
    fn an_answer_that_comes_after_the_turn_started_or_ended_is_not_held() {
        let ended =
            json!({"sessionUpdate": "state_update", "state": "idle", "stopReason": "end_turn"});
        for said in [state("running"), state("requires_action"), ended] {
            let mut addon = RunningWhenTaken::default();
            send(&mut addon, &IDLE, 1);
            assert_eq!(says(&mut addon, "s", said), []);
            assert_eq!(answer(&mut addon, &IDLE, 1, taken()), (Flow::Pass, vec![]));
        }
    }

    #[test]
    fn an_idle_that_ends_no_turn_does_not_let_the_answer_go() {
        let mut addon = RunningWhenTaken::default();
        send(&mut addon, &IDLE, 1);
        answer(&mut addon, &IDLE, 1, taken());
        let background =
            json!({"sessionUpdate": "state_update", "state": "idle", "background": []});
        assert_eq!(says(&mut addon, "s", background), []);
        assert_eq!(
            says(&mut addon, "s", json!({"sessionUpdate": "plan_update"})),
            []
        );
    }

    #[test]
    fn a_prompt_that_starts_no_turn_is_answered_after_the_limit() {
        let mut addon = RunningWhenTaken::default();
        send(&mut addon, &IDLE, 1);
        answer(&mut addon, &IDLE, 1, taken());
        assert_eq!(fire(&mut addon, 200), [release(1)]);
    }

    #[test]
    fn a_refusal_and_a_message_to_a_running_turn_are_not_held() {
        let mut addon = RunningWhenTaken::default();
        send(&mut addon, &IDLE, 1);
        let refused = Outcome::Error {
            code: -32000,
            message: "Authentication required".to_owned(),
            data: None,
        };
        assert_eq!(answer(&mut addon, &IDLE, 1, refused), (Flow::Pass, vec![]));
        send(&mut addon, &RUNNING, 2);
        assert_eq!(
            answer(&mut addon, &RUNNING, 2, taken()),
            (Flow::Pass, vec![])
        );
    }

    #[test]
    fn nothing_is_kept_of_a_session_that_went_or_an_adapter_that_stopped() {
        let mut addon = RunningWhenTaken::default();
        send(&mut addon, &IDLE, 1);
        answer(&mut addon, &IDLE, 1, taken());
        send(&mut addon, &IDLE, 2);
        let mut cx = Cx::new(&IDLE, 500);
        addon.session_removed(&mut cx, &removed(agent("a", None, None), "s", &[]));
        assert_eq!(cx.effects(), [release(1)]);
        assert_eq!(fire(&mut addon, 200), []);

        send(&mut addon, &IDLE, 3);
        addon.stopped(&mut Cx::new(&IDLE, 600), &agent("b", None, None), "gone");
        assert_eq!(addon.prompts.len(), 1);
        addon.stopped(&mut Cx::new(&IDLE, 600), &agent("a", None, None), "gone");
        assert!(addon.prompts.is_empty());
    }
}
