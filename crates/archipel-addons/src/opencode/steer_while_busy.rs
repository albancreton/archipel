//! `opencode.steer-while-busy`: a message sent while a turn runs reaches the agent.
//!
//! OpenCode takes one prompt per session at a time: a `session/prompt` while a turn runs is
//! refused ("Session already has an active ACP prompt"). Behind the v1 translation that
//! refusal comes after the app was told the message was taken, so it is lost. OpenCode takes
//! such a message another way, `_session/steering` (`{sessionId, prompt}`), which it
//! advertises in `initialize` and which hands the message to the running turn.
//!
//! While a turn runs, this addon holds the prompt and steers with it. Injected, the prompt
//! is answered here and the user's message is added to the session, as the translation adds
//! it for a prompt. When OpenCode says no turn runs any more, or refuses, the prompt goes on
//! as it was sent.

use super::is_opencode;
use archipel_addon_api::{
    Addon, Agent, Cx, Info, Kind, Origin, Outcome, RemovedSession, Request, Verdict,
};
use serde_json::{Value, json};
use std::collections::HashMap;

/// OpenCode's request that hands a message to the running turn.
pub const STEERING: &str = "_session/steering";

/// A prompt held while it is steered with.
struct Held {
    /// The held request.
    prompt: u64,
    session: String,
    content: Value,
}

#[derive(Default)]
pub struct SteerWhileBusy {
    /// By the id of the steering request.
    held: HashMap<u64, Held>,
}

/// A message id no other message of the session has.
fn message_id(prompt: u64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    format!("steered-{now:x}-{prompt}")
}

impl Addon for SteerWhileBusy {
    fn info(&self) -> Info {
        Info {
            id: "opencode.steer-while-busy",
            kind: Kind::Fix,
            summary: "Sends a message typed while OpenCode's turn runs as steering, which \
                      OpenCode takes, instead of as a prompt, which it refuses.",
            because: "OpenCode refuses a `session/prompt` while one runs in the session and \
                      takes such a message only with its own `_session/steering` \
                      (opencode 2.4.3, November 2026).",
            until: "OpenCode queues or injects a prompt sent while a turn runs.",
            scenario: Some("turn.message_while_busy"),
        }
    }

    fn applies(&self, agent: &Agent<'_>) -> bool {
        is_opencode(agent)
    }

    fn request(&mut self, cx: &mut Cx<'_>, request: &mut Request<'_>) -> Verdict {
        if request.method != "session/prompt" || matches!(request.from, Origin::Addon(_)) {
            return Verdict::Pass;
        }
        let Some(session) = request.params["sessionId"].as_str().map(str::to_owned) else {
            return Verdict::Pass;
        };
        let busy = cx
            .session(&session)
            .and_then(|info| info.state)
            .is_some_and(|state| state == "running" || state == "requires_action");
        if !busy {
            return Verdict::Pass;
        }
        let content = request.params["prompt"].clone();
        let call = cx.call(STEERING, json!({"sessionId": session, "prompt": content}));
        self.held.insert(
            call,
            Held {
                prompt: request.id,
                session,
                content,
            },
        );
        Verdict::Hold
    }

    fn reply(&mut self, cx: &mut Cx<'_>, id: u64, outcome: &Outcome) {
        let Some(held) = self.held.remove(&id) else {
            return;
        };
        match outcome {
            Outcome::Result(result) if result["outcome"] == "injected" => {
                let message = message_id(held.prompt);
                cx.append(
                    &held.session,
                    json!({"sessionUpdate": "user_message", "messageId": message,
                           "content": held.content}),
                );
                cx.release(held.prompt, Verdict::Answer(json!({"messageId": message})));
            }
            // The turn ended meanwhile, or OpenCode would not: a prompt as it was sent.
            _ => cx.release(held.prompt, Verdict::Pass),
        }
    }

    fn session_removed(&mut self, cx: &mut Cx<'_>, session: &RemovedSession<'_>) {
        let gone: Vec<u64> = self
            .held
            .iter()
            .filter(|(_, held)| held.session == session.session_id)
            .map(|(id, _)| *id)
            .collect();
        for id in gone {
            if let Some(held) = self.held.remove(&id) {
                cx.release(held.prompt, Verdict::Pass);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::opencode;
    use super::*;
    use crate::testing::{NoLog, removed};
    use archipel_addon_api::{Effect, SessionInfo, Sessions};

    /// A log in which session `s` is in the state `state`.
    struct InState(&'static str);

    impl Sessions for InState {
        fn last_update(&self, _session_id: &str, _kind: &str) -> Option<Value> {
            None
        }
        fn session(&self, session_id: &str) -> Option<SessionInfo> {
            Some(SessionInfo {
                root: session_id.to_owned(),
                agent: "opencode".to_owned(),
                cwd: "/w".to_owned(),
                title: None,
                state: Some(self.0.to_owned()),
            })
        }
    }

    fn prompt(addon: &mut SteerWhileBusy, cx: &mut Cx<'_>, from: Origin<'static>) -> Verdict {
        let mut params =
            json!({"sessionId": "s", "prompt": [{"type": "text", "text": "also MARMOT"}]});
        addon.request(
            cx,
            &mut Request {
                id: 9,
                agent: opencode(),
                from,
                method: "session/prompt",
                params: &mut params,
            },
        )
    }

    #[test]
    fn a_message_while_a_turn_runs_is_steered_and_answered_here() {
        let mut addon = SteerWhileBusy::default();
        let log = InState("running");
        let mut cx = Cx::new(&log, 1);
        assert_eq!(
            prompt(&mut addon, &mut cx, Origin::App { name: Some("a") }),
            Verdict::Hold
        );
        let Effect::Call { id, method, params } = &cx.effects()[0] else {
            panic!("{:?}", cx.effects());
        };
        assert_eq!(method, STEERING);
        assert_eq!(params["prompt"][0]["text"], json!("also MARMOT"));
        let call = *id;

        let mut cx = Cx::new(&log, 2);
        addon.reply(
            &mut cx,
            call,
            &Outcome::Result(json!({"outcome": "injected"})),
        );
        let [
            Effect::Append { session_id, update },
            Effect::Release { id, verdict },
        ] = cx.effects()
        else {
            panic!("{:?}", cx.effects());
        };
        assert_eq!(session_id, "s");
        assert_eq!(update["sessionUpdate"], json!("user_message"));
        assert_eq!(update["content"][0]["text"], json!("also MARMOT"));
        assert_eq!(*id, 9);
        assert_eq!(
            verdict,
            &Verdict::Answer(json!({"messageId": update["messageId"]}))
        );
    }

    #[test]
    fn a_message_goes_as_a_prompt_when_no_turn_runs() {
        let mut addon = SteerWhileBusy::default();
        for state in ["idle", "requires_action"] {
            let log = InState(state);
            let mut cx = Cx::new(&log, 1);
            let verdict = prompt(&mut addon, &mut cx, Origin::App { name: Some("a") });
            assert_eq!(verdict == Verdict::Hold, state != "idle", "{state}");
        }
        // An addon's own prompt is left alone.
        let log = InState("running");
        let mut cx = Cx::new(&log, 1);
        assert_eq!(
            prompt(&mut addon, &mut cx, Origin::Addon("x.y")),
            Verdict::Pass
        );
        // The turn ended before the steering arrived, or it failed: the prompt goes on.
        let mut cx = Cx::new(&NoLog, 5);
        let calls: Vec<u64> = addon.held.keys().copied().collect();
        addon.reply(
            &mut cx,
            calls[0],
            &Outcome::Result(json!({"outcome": "promptRequired"})),
        );
        assert!(matches!(
            cx.effects(),
            [Effect::Release {
                id: 9,
                verdict: Verdict::Pass
            }]
        ));
        // And a removed session lets go of what it held.
        let mut cx = Cx::new(&log, 6);
        prompt(&mut addon, &mut cx, Origin::App { name: Some("a") });
        assert_eq!(addon.held.len(), 1);
        let mut cx = Cx::new(&NoLog, 7);
        addon.session_removed(&mut cx, &removed(opencode(), "s", &[]));
        assert!(addon.held.is_empty());
        assert_eq!(cx.effects().len(), 1);
    }
}
