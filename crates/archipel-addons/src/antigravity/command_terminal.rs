//! `antigravity.command-terminal`: what a command printed is a terminal's output.
//!
//! Antigravity's adapter gives a command's result as text written for the model: when it
//! started and ended, "Command exited with code 0.", sometimes a hint about its sandbox, and
//! only then what the command printed. ACP has a terminal for a command (`terminal_update`,
//! with the output and the exit code), which apps draw as one. This addon says the terminal
//! from that text and points the tool call at it.
//!
//! The adapter sends the result once, when the command has ended, so the output cannot be
//! shown while the command runs. No addon can change that.

use super::{call_of, is_antigravity};
use archipel_addon_api::{Addon, Agent, Cx, Info, Keep, Kind, Update};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::json;

pub struct CommandTerminal;

impl Addon for CommandTerminal {
    fn info(&self) -> Info {
        Info {
            id: "antigravity.command-terminal",
            kind: Kind::Fix,
            summary: "Shows what a command printed as a terminal with its exit code.",
            because: "Antigravity's adapter gives a command's output inside a text for the model, \
                      after lines about times, the exit code and its sandbox, and sends no \
                      terminal (agy 1.5.18, November 2026).",
            until: "The adapter sends a command's output as an ACP terminal.",
            scenario: Some("shell.output_streams"),
        }
    }

    fn applies(&self, agent: &Agent<'_>) -> bool {
        is_antigravity(agent)
    }

    fn update(&mut self, cx: &mut Cx<'_>, update: &mut Update<'_>) -> Keep {
        let Some(input) = call_of(update.update, "run_command") else {
            return Keep::Yes;
        };
        let (Some(call), Some(result)) = (
            update.update["toolCallId"].as_str(),
            update.update["rawOutput"]["output"].as_str(),
        ) else {
            return Keep::Yes;
        };
        // A command that never ran (refused, interrupted) has no such result and stays as
        // the adapter said it.
        let Some((code, printed)) = result_of(result) else {
            return Keep::Yes;
        };
        let code = update.update["rawOutput"]["exit_code"].as_i64().or(code);
        cx.append(
            update.session_id,
            json!({"sessionUpdate": "terminal_update", "terminalId": call,
                   "command": input["CommandLine"].as_str().unwrap_or_default(),
                   "output": {"data": STANDARD.encode(printed)},
                   "exitStatus": {"exitCode": code}}),
        );
        update.update["content"] = json!([{"type": "terminal", "terminalId": call}]);
        Keep::Yes
    }
}

/// The exit code and the command's own output in the text Antigravity gives as a result.
fn result_of(text: &str) -> Option<(Option<i64>, &str)> {
    const EXITED: &str = "Command exited with code ";
    const OUTPUT: &str = "Command output:\n";
    let after = &text[text.find(EXITED)? + EXITED.len()..];
    let code = after
        .split_once('.')
        .and_then(|(code, _)| code.parse().ok());
    let printed = after
        .find(OUTPUT)
        .map_or("", |at| &after[at + OUTPUT.len()..]);
    Some((code, printed))
}

#[cfg(test)]
mod tests {
    use super::super::tests::update;
    use super::*;
    use crate::testing::{NoLog, recorded};
    use archipel_addon_api::Effect;
    use serde_json::Value;

    #[test]
    fn the_result_text_is_split_into_exit_code_and_output() {
        let head =
            "Created At: 2026-11-28T09:05:22-08:00\nCompleted At: 2026-11-28T09:05:26-08:00\n";
        assert_eq!(
            result_of(&format!(
                "{head}Command exited with code 0.\n\nCommand output:\nline 1\r\nline 2\r\n"
            )),
            Some((Some(0), "line 1\r\nline 2\r\n"))
        );
        assert_eq!(
            result_of(&format!(
                "{head}Command exited with code 0.\n\nNo output from the command."
            )),
            Some((Some(0), ""))
        );
        assert_eq!(
            result_of(&format!(
                "{head}Command exited with code 1.\n\nThere were sandbox errors.\n\nCommand output:\nls: no\n"
            )),
            Some((Some(1), "ls: no\n"))
        );
        assert_eq!(
            result_of(&format!(
                "The output was truncated.\n\nHere is a preview:\n{head}Command exited with code -2.\n\nCommand output:\na"
            )),
            Some((Some(-2), "a"))
        );
        assert_eq!(result_of("user denied permission to run command"), None);
        assert_eq!(result_of(""), None);
    }

    #[test]
    fn a_finished_command_gets_a_terminal_and_its_tool_call_points_at_it() {
        let mut body = json!({"sessionUpdate": "tool_call_update", "toolCallId": "c1", "name": "run_command",
            "status": "completed", "rawInput": {"CommandLine": "echo hi"},
            "rawOutput": {"output": "Command exited with code 3.\n\nCommand output:\nhi\n", "exit_code": 3},
            "content": [{"type": "content", "content": {"type": "text", "text": "Command exited with code 3.…"}}]});
        let mut cx = Cx::new(&NoLog, 1);
        assert_eq!(
            CommandTerminal.update(&mut cx, &mut update(1, &mut body)),
            Keep::Yes
        );
        assert_eq!(
            body["content"],
            json!([{"type": "terminal", "terminalId": "c1"}])
        );
        assert_eq!(
            cx.effects(),
            [Effect::Append {
                session_id: "s".to_owned(),
                update: json!({"sessionUpdate": "terminal_update", "terminalId": "c1", "command": "echo hi",
                               "output": {"data": "aGkK"}, "exitStatus": {"exitCode": 3}}),
            }]
        );
    }

    #[test]
    fn a_command_that_runs_or_never_ran_and_other_tools_are_left_alone() {
        let mut cx = Cx::new(&NoLog, 1);
        for mut other in [
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "c", "name": "run_command", "status": "in_progress", "rawInput": {}}),
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "c", "name": "run_command", "status": "failed",
                   "rawInput": {}, "rawOutput": "user denied permission"}),
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "c", "name": "run_command", "status": "failed",
                   "rawInput": {}, "rawOutput": {"output": ""}}),
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "c", "name": "read_file", "rawInput": {},
                   "rawOutput": {"output": "Command exited with code 0."}}),
        ] {
            let before = other.clone();
            assert_eq!(
                CommandTerminal.update(&mut cx, &mut update(1, &mut other)),
                Keep::Yes
            );
            assert_eq!(other, before);
        }
        assert!(cx.effects().is_empty());
    }

    #[test]
    fn every_recorded_command_that_ended_has_a_terminal_with_only_what_it_printed() {
        let mut terminals: Vec<Value> = Vec::new();
        for scenario in [
            "command_output",
            "failing_command",
            "approval_command",
            "approval_denied",
            "interrupt",
            "files",
            "plan",
            "web_search",
        ] {
            let mut cx = Cx::new(&NoLog, 1);
            for (number, (_, mut body)) in recorded(scenario).into_iter().enumerate() {
                let ended = body["name"] == "run_command" && body["status"] == "completed";
                CommandTerminal.update(&mut cx, &mut update(number as u64, &mut body));
                if ended {
                    assert_eq!(body["content"][0]["type"], "terminal", "{scenario}");
                }
            }
            terminals.extend(cx.effects().iter().map(|effect| match effect {
                Effect::Append { update, .. } => update.clone(),
                other => panic!("{other:?}"),
            }));
        }
        assert_eq!(terminals.len(), 8);
        for terminal in &terminals {
            let printed = String::from_utf8(
                STANDARD
                    .decode(terminal["output"]["data"].as_str().unwrap())
                    .unwrap(),
            )
            .unwrap();
            assert!(!printed.contains("Command exited with code"), "{printed}");
            assert!(terminal["exitStatus"]["exitCode"].is_i64());
        }
        let streamed = terminals
            .iter()
            .find(|terminal| {
                terminal["command"]
                    .as_str()
                    .unwrap()
                    .starts_with("for i in")
            })
            .unwrap();
        assert_eq!(
            streamed["output"]["data"],
            STANDARD.encode("stream line 1\r\nstream line 2\r\nstream line 3\r\nstream line 4\r\n")
        );
    }
}
