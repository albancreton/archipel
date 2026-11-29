//! Addons for OpenAI's Codex (`@agentclientprotocol/codex-acp`, an ACP v2 adapter).
//!
//! The adapter says everything in ACP's own kinds, so nothing here rewrites what it says.
//! Each addon changes one thing Codex does by design and a user of another harness would
//! not expect.

pub mod question_needs_you;
pub mod stop_ends_commands;

use archipel_addon_api::Agent;
use serde_json::Value;

/// Whether `agent` is Codex: configured as that harness, or a plain ACP adapter that gave
/// the Codex adapter's name when it started.
pub(crate) fn is_codex(agent: &Agent<'_>) -> bool {
    agent.harness == Some("codex") || agent.adapter == Some("@agentclientprotocol/codex-acp")
}

/// The state and the background work of `update`, when it says the session's state.
pub(crate) fn state_of(update: &Value) -> Option<(&str, &Value)> {
    (update["sessionUpdate"] == "state_update")
        .then(|| Some((update["state"].as_str()?, &update["background"])))
        .flatten()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::is_codex;
    use crate::testing::{agent, update_of};
    use archipel_addon_api::{Agent, Update};
    use serde_json::Value;

    /// Codex as its documented entry in `config.json` makes it: no harness, known by the
    /// name its adapter gives.
    pub fn codex() -> Agent<'static> {
        agent("codex", None, Some("@agentclientprotocol/codex-acp"))
    }

    /// A second agent of the same adapter.
    pub fn other_codex() -> Agent<'static> {
        agent("codex-2", None, Some("@agentclientprotocol/codex-acp"))
    }

    /// An update of `session` from Codex's adapter.
    pub fn update<'a>(id: u64, session: &'a str, body: &'a mut Value) -> Update<'a> {
        update_of(codex(), id, session, body)
    }

    #[test]
    fn codex_is_known_by_its_harness_or_by_the_name_its_adapter_gives() {
        assert!(is_codex(&agent("a", Some("codex"), None)));
        assert!(is_codex(&codex()));
        assert!(!is_codex(&agent(
            "a",
            Some("claude"),
            Some("claude-agent-acp")
        )));
        assert!(!is_codex(&agent("a", None, None)));
    }
}
