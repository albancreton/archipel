//! Addons for Google's Antigravity (`agy acp`, an ACP v1 adapter behind the v1 translation).
//!
//! Antigravity says several things as plain tool calls that ACP has a kind of its own for.
//! Each addon here turns one of them into that kind, so an app draws it as it draws Claude's.

pub mod allow_commands;
pub mod command_terminal;
pub mod question_form;
pub mod steps_as_plan;
pub mod subagent_item;

use archipel_addon_api::Agent;
use serde_json::Value;

/// Whether `agent` is Antigravity: configured as that harness, or a plain ACP adapter that
/// gave Antigravity's name when it started.
pub(crate) fn is_antigravity(agent: &Agent<'_>) -> bool {
    agent.harness == Some("antigravity") || agent.adapter == Some("Antigravity ACP Server")
}

/// The arguments of the tool call in `update`, when it is a call of the tool `name`.
/// Antigravity repeats the name and the arguments in every update of a call.
pub(crate) fn call_of<'a>(update: &'a Value, name: &str) -> Option<&'a Value> {
    (update["sessionUpdate"] == "tool_call_update" && update["name"] == name)
        .then(|| update.get("rawInput").or_else(|| update.get("args")))
        .flatten()
}

/// Whether `update` says the session's turn is over, and how it ended.
pub(crate) fn idle(update: &Value) -> Option<&str> {
    (update["sessionUpdate"] == "state_update" && update["state"] == "idle")
        .then(|| update["stopReason"].as_str().unwrap_or_default())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::is_antigravity;
    use crate::testing::{agent, update_of};
    use archipel_addon_api::{Agent, Update};
    use serde_json::Value;

    /// Antigravity as its documented entry in `config.json` makes it: no harness, known by
    /// the name its adapter gives.
    pub fn agy() -> Agent<'static> {
        agent("agy", None, Some("Antigravity ACP Server"))
    }

    /// A second agent of the same adapter.
    pub fn other_agy() -> Agent<'static> {
        agent("agy-2", None, Some("Antigravity ACP Server"))
    }

    /// An update of the session `s` from Antigravity's adapter.
    pub fn update(id: u64, body: &mut Value) -> Update<'_> {
        update_of(agy(), id, "s", body)
    }

    #[test]
    fn antigravity_is_known_by_its_harness_or_by_the_name_its_adapter_gives() {
        assert!(is_antigravity(&agent("a", Some("antigravity"), None)));
        assert!(is_antigravity(&agy()));
        assert!(!is_antigravity(&agent(
            "a",
            Some("claude"),
            Some("claude-agent-acp")
        )));
        assert!(!is_antigravity(&agent("a", None, None)));
    }
}
