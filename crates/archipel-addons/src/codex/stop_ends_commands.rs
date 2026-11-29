//! `codex.stop-ends-commands`: stopping a turn also stops the command it was running.
//!
//! When a turn is stopped, Codex ends the turn and leaves the command that was running to
//! finish by itself: its adapter lists it as background work that can be cancelled. Other
//! harnesses end the command with the turn, and no kit offers a way to stop background
//! work. This addon cancels the terminals a stopped turn left behind.
//!
//! A terminal that was in the background before the stop is left alone: the agent put it
//! there to keep running.

use super::{is_codex, state_of};
use archipel_addon_api::{Addon, Agent, Cx, Info, Keep, Kind, Notification, Update};
use serde_json::{Value, json};
use std::collections::HashMap;

/// What the adapter last said of a session.
#[derive(Default)]
struct Known {
    /// The terminals in the background.
    background: Vec<String>,
    /// The turn is being stopped: the terminals that were in the background before.
    stopping: Option<Vec<String>>,
}

#[derive(Default)]
pub struct StopEndsCommands {
    /// By session, while its turn runs.
    turns: HashMap<String, Known>,
}

/// The terminals among a state's background work.
fn terminals(background: &Value) -> Vec<String> {
    background
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|work| work["terminalId"].as_str())
        .map(str::to_owned)
        .collect()
}

impl Addon for StopEndsCommands {
    fn info(&self) -> Info {
        Info {
            id: "codex.stop-ends-commands",
            kind: Kind::Fix,
            summary: "Cancels the command a stopped turn was running.",
            because: "Codex ends a stopped turn and leaves its running command to finish in \
                      the background; a 30-second command printed its output 27 seconds \
                      after the stop (codex-acp 2.12.1, Codex 0.172.0, November 2026).",
            until: "Codex ends a turn's command when the turn is stopped, or the kits offer \
                    a way to stop background work.",
            scenario: Some("turn.interrupt_command"),
        }
    }

    fn applies(&self, agent: &Agent<'_>) -> bool {
        is_codex(agent)
    }

    fn notification(&mut self, _cx: &mut Cx<'_>, notification: &mut Notification<'_>) -> Keep {
        if notification.method == "session/cancel"
            && let Some(session) = notification.params["sessionId"].as_str()
            && let Some(known) = self.turns.get_mut(session)
            && known.stopping.is_none()
        {
            known.stopping = Some(known.background.clone());
        }
        Keep::Yes
    }

    fn update(&mut self, cx: &mut Cx<'_>, update: &mut Update<'_>) -> Keep {
        let session = update.session_id;
        let Some((state, background)) = state_of(update.update) else {
            return Keep::Yes;
        };
        let now = terminals(background);
        if state != "idle" {
            self.turns.entry(session.to_owned()).or_default().background = now;
            return Keep::Yes;
        }
        // The turn is over. Only one that ended because it was stopped loses its commands.
        if let Some(Known {
            stopping: Some(before),
            ..
        }) = self.turns.remove(session)
            && update.update["stopReason"] == "cancelled"
        {
            for terminal in now.iter().filter(|terminal| !before.contains(terminal)) {
                cx.call(
                    "terminal/cancel",
                    json!({"sessionId": session, "terminalId": terminal}),
                );
            }
        }
        Keep::Yes
    }

    fn stopped(&mut self, _cx: &mut Cx<'_>, _agent: &Agent<'_>, _why: &str) {
        self.turns.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{codex, update};
    use super::*;
    use crate::testing::{NoLog, frames};
    use archipel_addon_api::{Effect, Origin};

    fn state(state: &str, stop: Option<&str>, background: &[&str]) -> Value {
        let background: Vec<Value> = background
            .iter()
            .map(|terminal| json!({"type": "terminal", "terminalId": terminal}))
            .collect();
        let mut update =
            json!({"sessionUpdate": "state_update", "state": state, "background": background});
        if let Some(stop) = stop {
            update["stopReason"] = json!(stop);
        }
        update
    }

    fn stop(addon: &mut StopEndsCommands, cx: &mut Cx<'_>, session: &str) {
        let mut params = json!({"sessionId": session});
        let mut cancel = Notification {
            id: 9,
            agent: codex(),
            from: Origin::App { name: None },
            method: "session/cancel",
            params: &mut params,
        };
        assert_eq!(addon.notification(cx, &mut cancel), Keep::Yes);
    }

    fn cancelled(id: u64, terminal: &str) -> Effect {
        Effect::Call {
            id,
            method: "terminal/cancel".to_owned(),
            params: json!({"sessionId": "s", "terminalId": terminal}),
        }
    }

    #[test]
    fn the_command_a_stopped_turn_leaves_behind_is_cancelled() {
        let mut addon = StopEndsCommands::default();
        let mut cx = Cx::new(&NoLog, 1);
        addon.update(
            &mut cx,
            &mut update(1, "s", &mut state("running", None, &[])),
        );
        stop(&mut addon, &mut cx, "s");
        // The adapter moves the command to the background, then ends the turn.
        let mut moved = state("running", None, &["t1"]);
        let before = moved.clone();
        assert_eq!(
            addon.update(&mut cx, &mut update(2, "s", &mut moved)),
            Keep::Yes
        );
        assert_eq!(moved, before);
        assert!(cx.effects().is_empty());
        let mut over = state("idle", Some("cancelled"), &["t1"]);
        assert_eq!(
            addon.update(&mut cx, &mut update(3, "s", &mut over)),
            Keep::Yes
        );
        assert_eq!(cx.effects(), [cancelled(1, "t1")]);
        // Once: the state the adapter says when the command has ended asks for nothing.
        addon.update(&mut cx, &mut update(4, "s", &mut state("idle", None, &[])));
        assert_eq!(cx.effects().len(), 1);
        assert!(addon.turns.is_empty());
    }

    #[test]
    fn a_command_the_agent_left_running_before_the_stop_is_kept() {
        let mut addon = StopEndsCommands::default();
        let mut cx = Cx::new(&NoLog, 1);
        addon.update(
            &mut cx,
            &mut update(1, "s", &mut state("running", None, &["server"])),
        );
        stop(&mut addon, &mut cx, "s");
        // A second stop does not forget what ran before the first.
        addon.update(
            &mut cx,
            &mut update(2, "s", &mut state("running", None, &["server", "t1"])),
        );
        stop(&mut addon, &mut cx, "s");
        addon.update(
            &mut cx,
            &mut update(
                3,
                "s",
                &mut state("idle", Some("cancelled"), &["server", "t1"]),
            ),
        );
        assert_eq!(cx.effects(), [cancelled(1, "t1")]);
    }

    #[test]
    fn nothing_is_cancelled_when_the_turn_was_not_stopped_or_did_not_end_as_stopped() {
        let mut addon = StopEndsCommands::default();
        let mut cx = Cx::new(&NoLog, 1);
        // A turn that ends by itself with a command in the background.
        addon.update(
            &mut cx,
            &mut update(1, "s", &mut state("running", None, &[])),
        );
        addon.update(
            &mut cx,
            &mut update(2, "s", &mut state("idle", Some("end_turn"), &["t1"])),
        );
        // A stop with no turn running is not remembered for the next turn.
        stop(&mut addon, &mut cx, "s");
        addon.update(
            &mut cx,
            &mut update(3, "s", &mut state("running", None, &[])),
        );
        addon.update(
            &mut cx,
            &mut update(4, "s", &mut state("idle", Some("cancelled"), &["t2"])),
        );
        // A stop that came too late: the turn ended by itself.
        addon.update(
            &mut cx,
            &mut update(5, "s", &mut state("running", None, &[])),
        );
        stop(&mut addon, &mut cx, "s");
        addon.update(
            &mut cx,
            &mut update(6, "s", &mut state("idle", Some("end_turn"), &["t3"])),
        );
        // Another session's stop, and an update that is not a state.
        addon.update(
            &mut cx,
            &mut update(7, "s", &mut state("running", None, &[])),
        );
        stop(&mut addon, &mut cx, "other");
        let mut other = json!({"sessionUpdate": "usage_update", "used": 1});
        addon.update(&mut cx, &mut update(8, "s", &mut other));
        addon.update(
            &mut cx,
            &mut update(9, "s", &mut state("idle", Some("cancelled"), &["t4"])),
        );
        assert!(cx.effects().is_empty());
    }

    #[test]
    fn an_adapter_that_stopped_leaves_nothing_to_cancel() {
        let mut addon = StopEndsCommands::default();
        let mut cx = Cx::new(&NoLog, 1);
        addon.update(
            &mut cx,
            &mut update(1, "s", &mut state("running", None, &[])),
        );
        stop(&mut addon, &mut cx, "s");
        addon.stopped(&mut cx, &codex(), "exited");
        addon.update(
            &mut cx,
            &mut update(2, "s", &mut state("idle", Some("cancelled"), &["t1"])),
        );
        assert!(cx.effects().is_empty());
    }

    #[test]
    fn the_recorded_stop_cancels_the_recorded_command() {
        let mut addon = StopEndsCommands::default();
        let mut cx = Cx::new(&NoLog, 1);
        for (number, frame) in frames("codex-v2", "interrupt").into_iter().enumerate() {
            let message = &frame["m"];
            let mut params = message["params"].clone();
            let session = params["sessionId"].as_str().unwrap_or_default().to_owned();
            if frame["dir"] == "out" && message["method"] == "session/cancel" {
                stop(&mut addon, &mut cx, &session);
            } else if message["method"] == "session/update" {
                addon.update(
                    &mut cx,
                    &mut update(number as u64, &session, &mut params["update"]),
                );
            }
        }
        let [Effect::Call { method, params, .. }] = cx.effects() else {
            panic!("{:?}", cx.effects());
        };
        assert_eq!(method, "terminal/cancel");
        assert!(params["terminalId"].as_str().unwrap().starts_with("exec-"));
    }
}
