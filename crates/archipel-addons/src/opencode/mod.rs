//! Addons for OpenCode (`opencode acp`, an ACP v1 adapter behind the v1 translation).
//!
//! OpenCode says almost everything in ACP's own kinds: approvals, questions as forms, a
//! command and its output as a tool call. What it says its own way is its subagents, and it
//! refuses a message sent while a turn runs, which it takes another way.

pub mod steer_while_busy;
pub mod subagent_sessions;

use archipel_addon_api::Agent;

/// The name OpenCode's adapter gives in `initialize`.
pub(crate) const ADAPTER: &str = "OpenCode";

/// Whether `agent` is OpenCode: configured as that harness, or a plain ACP adapter that gave
/// OpenCode's name when it started.
pub(crate) fn is_opencode(agent: &Agent<'_>) -> bool {
    agent.harness == Some("opencode") || agent.adapter == Some(ADAPTER)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::{ADAPTER, is_opencode};
    use crate::testing::agent;
    use archipel_addon_api::Agent;

    /// OpenCode as its documented entry in `config.json` makes it: no harness, known by the
    /// name its adapter gives.
    pub fn opencode() -> Agent<'static> {
        agent("opencode", None, Some(ADAPTER))
    }

    /// A second agent of the same adapter.
    pub fn other_opencode() -> Agent<'static> {
        agent("opencode-2", None, Some(ADAPTER))
    }

    #[test]
    fn opencode_is_known_by_its_harness_or_by_the_name_its_adapter_gives() {
        assert!(is_opencode(&agent("a", Some("opencode"), None)));
        assert!(is_opencode(&opencode()));
        assert!(!is_opencode(&agent("a", Some("codex"), None)));
        assert!(!is_opencode(&agent("a", None, None)));
    }
}
