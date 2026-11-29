//! `pi.queue-data`: the state of Pi's message queue is not part of a session's title.
//!
//! `pi-acp` sends `session_info_update`, which is for a session's title, each time its
//! queue of messages changes, with the queue's depth and a running flag under
//! `_meta.piAcp` and often nothing else. An app has the turn state already, from the
//! prompts. This addon takes the queue's state out, and drops an update that then says
//! nothing.

use archipel_addon_api::{Addon, Agent, Cx, Info, Keep, Kind, Update};
use serde_json::Value;

pub struct QueueData;

impl Addon for QueueData {
    fn info(&self) -> Info {
        Info {
            id: "pi.queue-data",
            kind: Kind::Fix,
            summary: "Takes the state of Pi's message queue out of the updates of a session's \
                      title.",
            because: "pi-acp sends `session_info_update` with `_meta.piAcp` (queue depth, \
                      running flag) whenever its queue changes, mostly with no title (seen \
                      since November 2026).",
            until: "pi-acp sends `session_info_update` only for the title.",
            scenario: Some("turn.message_while_busy"),
        }
    }

    fn applies(&self, agent: &Agent<'_>) -> bool {
        agent.harness == Some("pi")
    }

    fn update(&mut self, _cx: &mut Cx<'_>, update: &mut Update<'_>) -> Keep {
        let Some(object) = update.update.as_object_mut().filter(|object| {
            object
                .get("sessionUpdate")
                .is_some_and(|kind| kind == "session_info_update")
        }) else {
            return Keep::Yes;
        };
        if let Some(Value::Object(meta)) = object.get_mut("_meta") {
            meta.remove("piAcp");
            if meta.is_empty() {
                object.remove("_meta");
            }
        }
        // What is left besides the kind: a title, or anything else that is not the queue's.
        if object.len() > 1 {
            Keep::Yes
        } else {
            Keep::No
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::update;
    use super::*;
    use crate::testing::NoLog;
    use serde_json::json;

    #[test]
    fn the_queues_state_is_taken_out_and_an_update_that_then_says_nothing_is_dropped() {
        let mut cx = Cx::new(&NoLog, 1);
        let mut only_queue = json!({"sessionUpdate": "session_info_update", "_meta": {"piAcp": {"queueDepth": 1, "running": true}}});
        assert_eq!(
            QueueData.update(&mut cx, &mut update(1, &mut only_queue)),
            Keep::No
        );

        let mut titled = json!({"sessionUpdate": "session_info_update", "title": "A title",
                                "_meta": {"piAcp": {"queueDepth": 0}, "other": 1}});
        assert_eq!(
            QueueData.update(&mut cx, &mut update(2, &mut titled)),
            Keep::Yes
        );
        assert_eq!(
            titled,
            json!({"sessionUpdate": "session_info_update", "title": "A title", "_meta": {"other": 1}})
        );

        let mut plain = json!({"sessionUpdate": "session_info_update", "title": "A title", "_meta": {"piAcp": {}}});
        assert_eq!(
            QueueData.update(&mut cx, &mut update(3, &mut plain)),
            Keep::Yes
        );
        assert_eq!(
            plain,
            json!({"sessionUpdate": "session_info_update", "title": "A title"})
        );

        // Without a title, whatever else it says is kept.
        let mut dated = json!({"sessionUpdate": "session_info_update", "updatedAt": "2026-11-28T10:00:00Z",
                               "_meta": {"piAcp": {"queueDepth": 2}}});
        assert_eq!(
            QueueData.update(&mut cx, &mut update(4, &mut dated)),
            Keep::Yes
        );
        assert_eq!(
            dated,
            json!({"sessionUpdate": "session_info_update", "updatedAt": "2026-11-28T10:00:00Z"})
        );
        let mut noted =
            json!({"sessionUpdate": "session_info_update", "_meta": {"piAcp": {}, "other": 1}});
        assert_eq!(
            QueueData.update(&mut cx, &mut update(4, &mut noted)),
            Keep::Yes
        );
        assert_eq!(
            noted,
            json!({"sessionUpdate": "session_info_update", "_meta": {"other": 1}})
        );

        let mut other = json!({"sessionUpdate": "usage_update", "_meta": {"piAcp": {}}});
        let before = other.clone();
        assert_eq!(
            QueueData.update(&mut cx, &mut update(4, &mut other)),
            Keep::Yes
        );
        assert_eq!(other, before);
        assert!(cx.effects().is_empty());
    }
}
