//! `pi.own-notices`: what Pi says about itself is not something the model said.
//!
//! `pi-acp` sends two kinds of its own text as assistant messages: a banner when a session
//! starts, before any turn, and notices about its queue of messages during one ("Queued
//! message (position 1).", "Starting queued message. (0 remaining)"). An app would show them
//! as the agent's words. This addon drops them, and starts a new message after one, since
//! what follows a notice is not more of the message before it.

use archipel_addon_api::{
    Addon, Agent, Cx, Flow, Info, Keep, Kind, Request, Response, Update, Verdict,
};
use serde_json::json;
use std::collections::{HashMap, HashSet};

#[derive(Default)]
pub struct OwnNotices {
    /// The sessions whose turn runs.
    running: HashSet<String>,
    /// The sessions whose history is being replayed: what arrives then is from old turns.
    replaying: HashSet<String>,
    /// By session, the message a notice was dropped from, and the id of the message that
    /// what follows it becomes.
    cut: HashMap<String, (String, String)>,
    cuts: u64,
}

impl Addon for OwnNotices {
    fn info(&self) -> Info {
        Info {
            id: "pi.own-notices",
            kind: Kind::Fix,
            summary: "Drops Pi's startup banner and its notices about queued messages from \
                      what the agent says.",
            because: "pi-acp sends its banner and its queue notices as assistant text (seen \
                      since November 2026).",
            until: "pi-acp sends neither as an assistant message.",
            scenario: Some("turn.message_while_busy"),
        }
    }

    fn applies(&self, agent: &Agent<'_>) -> bool {
        agent.harness == Some("pi")
    }

    fn request(&mut self, _cx: &mut Cx<'_>, request: &mut Request<'_>) -> Verdict {
        if request.method == "session/resume"
            && let Some(session) = request.params["sessionId"].as_str()
        {
            self.replaying.insert(session.to_owned());
        }
        Verdict::Pass
    }

    fn response(&mut self, _cx: &mut Cx<'_>, response: &mut Response<'_>) -> Flow {
        if response.method == "session/resume"
            && let Some(session) = response.params["sessionId"].as_str()
        {
            self.replaying.remove(session);
        }
        Flow::Pass
    }

    fn update(&mut self, _cx: &mut Cx<'_>, update: &mut Update<'_>) -> Keep {
        let session = update.session_id;
        let body = &mut *update.update;
        match body["sessionUpdate"].as_str() {
            Some("state_update") => {
                if body["state"] == "idle" {
                    self.running.remove(session);
                } else {
                    self.running.insert(session.to_owned());
                }
                self.cut.remove(session);
                Keep::Yes
            }
            Some("agent_message_chunk" | "agent_thought_chunk") => {
                let text = body["content"]["text"].as_str().unwrap_or_default();
                let message = body["messageId"].as_str().unwrap_or_default().to_owned();
                // Outside a turn Pi only prints its banner.
                let in_a_turn = self.running.contains(session) || self.replaying.contains(session);
                if !in_a_turn || is_queue_notice(text) {
                    self.cuts += 1;
                    let next = format!("{message}-{}", self.cuts);
                    self.cut.insert(session.to_owned(), (message, next));
                    return Keep::No;
                }
                if let Some((cut, next)) = self.cut.get(session)
                    && *cut == message
                {
                    body["messageId"] = json!(next);
                }
                Keep::Yes
            }
            _ => Keep::Yes,
        }
    }
}

/// Pi announces its queue as assistant text: "Queued message (position 1)." and
/// "Starting queued message. (0 remaining)".
fn is_queue_notice(text: &str) -> bool {
    text.starts_with("Queued message (position") || text.starts_with("Starting queued message")
}

#[cfg(test)]
mod tests {
    use super::super::tests::{pi, update};
    use super::*;
    use crate::testing::{NoLog, agent};
    use archipel_addon_api::{Origin, Outcome};
    use serde_json::Value;

    fn says(message: &str, text: &str) -> Value {
        json!({"sessionUpdate": "agent_message_chunk", "messageId": message, "content": {"type": "text", "text": text}})
    }

    fn state(state: &str) -> Value {
        json!({"sessionUpdate": "state_update", "state": state})
    }

    /// Passes `body` through the addon. `None` when it was dropped.
    fn pass(addon: &mut OwnNotices, mut body: Value) -> Option<Value> {
        let mut cx = Cx::new(&NoLog, 1);
        let kept = addon.update(&mut cx, &mut update(1, &mut body));
        assert!(cx.effects().is_empty());
        (kept == Keep::Yes).then_some(body)
    }

    #[test]
    fn text_outside_a_turn_is_the_banner_and_is_dropped() {
        let mut addon = OwnNotices::default();
        assert_eq!(pass(&mut addon, says("m0", "pi v1.2 ready")), None);
        pass(&mut addon, state("running"));
        assert_eq!(
            pass(&mut addon, says("m1", "Hello")),
            Some(says("m1", "Hello"))
        );
        pass(&mut addon, state("idle"));
        assert_eq!(pass(&mut addon, says("m2", "pi again")), None);
        // A turn that waits for the user is still a turn.
        pass(&mut addon, state("requires_action"));
        assert!(pass(&mut addon, says("m3", "so")).is_some());
    }

    #[test]
    fn a_queue_notice_is_dropped_and_what_follows_it_is_a_new_message() {
        let mut addon = OwnNotices::default();
        pass(&mut addon, state("running"));
        assert_eq!(
            pass(&mut addon, says("m1", "First answer.")),
            Some(says("m1", "First answer."))
        );
        assert_eq!(
            pass(&mut addon, says("m1", "Queued message (position 1).")),
            None
        );
        assert_eq!(
            pass(&mut addon, says("m1", " More.")),
            Some(says("m1-1", " More."))
        );
        assert_eq!(
            pass(
                &mut addon,
                says("m1", "Starting queued message. (0 remaining)")
            ),
            None
        );
        assert_eq!(
            pass(&mut addon, says("m1", "Second answer.")),
            Some(says("m1-2", "Second answer."))
        );
        // Another message is not touched, and a thought is treated like a message.
        assert_eq!(
            pass(&mut addon, says("m2", "Third.")),
            Some(says("m2", "Third."))
        );
        let mut thought = says("m3", "Queued message (position 2).");
        thought["sessionUpdate"] = json!("agent_thought_chunk");
        assert_eq!(pass(&mut addon, thought), None);
    }

    #[test]
    fn a_replayed_history_is_kept_though_no_turn_runs() {
        let mut addon = OwnNotices::default();
        let mut cx = Cx::new(&NoLog, 1);
        let mut params = json!({"sessionId": "s", "replayFrom": {"type": "start"}});
        let pi = pi();
        let mut resume = Request {
            id: 5,
            agent: pi,
            from: Origin::Daemon,
            method: "session/resume",
            params: &mut params,
        };
        assert_eq!(addon.request(&mut cx, &mut resume), Verdict::Pass);
        assert!(pass(&mut addon, says("m1", "An old answer.")).is_some());
        assert_eq!(
            pass(&mut addon, says("m1", "Queued message (position 1).")),
            None
        );

        let mut outcome = Outcome::Result(json!({}));
        let mut resumed = Response {
            id: 5,
            agent: pi,
            from: Origin::Daemon,
            method: "session/resume",
            params: &params,
            outcome: &mut outcome,
        };
        assert_eq!(addon.response(&mut cx, &mut resumed), Flow::Pass);
        assert_eq!(pass(&mut addon, says("m2", "pi v1.2 ready")), None);
        assert!(addon.applies(&pi));
        assert!(!addon.applies(&agent("a", Some("claude"), None)));
    }
}
