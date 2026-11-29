//! The addons the library ships.
//!
//! One file per addon, in a folder named after what it is about: `acp` for any adapter,
//! `pi`, `antigravity`, `codex` and so on for one harness. To remove an addon, delete its
//! file and its line in [`all`].
//!
//! Each addon's [`Info`](archipel_addon_api::Info) says what it stands in for and what has to
//! happen upstream before it can go. `archipeld addons` prints them.

pub mod acp;
pub mod antigravity;
mod by_session;
pub mod codex;
pub mod pi;
#[cfg(test)]
mod testing;

use archipel_addon_api::Addon;

/// Every addon in this crate, in the order they should see messages.
#[must_use]
pub fn all() -> Vec<Box<dyn Addon>> {
    vec![
        Box::new(acp::restore_settings::RestoreSettings),
        Box::new(pi::check_setting_values::CheckSettingValues),
        Box::new(pi::own_notices::OwnNotices::default()),
        Box::new(pi::tool_names::ToolNames::default()),
        Box::new(pi::queue_data::QueueData),
        Box::new(antigravity::steps_as_plan::StepsAsPlan::default()),
        Box::new(antigravity::subagent_item::SubagentItem::default()),
        Box::new(antigravity::command_terminal::CommandTerminal),
        Box::new(antigravity::question_form::QuestionForm::default()),
        Box::new(codex::stop_ends_commands::StopEndsCommands::default()),
        Box::new(codex::question_needs_you::QuestionNeedsYou::default()),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use archipel_addon_api::Kind;
    use std::collections::BTreeSet;

    #[test]
    fn every_addon_has_a_unique_well_formed_id_and_says_why_it_exists() {
        let mut ids = BTreeSet::new();
        for addon in all() {
            let info = addon.info();
            let (scope, name) = info.id.split_once('.').expect("<scope>.<name>");
            let lower = |part: &str| {
                !part.is_empty()
                    && part
                        .chars()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
            };
            assert!(lower(scope) && lower(name), "{}", info.id);
            assert!(ids.insert(info.id), "{} is used twice", info.id);
            assert!(
                !info.summary.is_empty() && !info.because.is_empty(),
                "{}",
                info.id
            );
            if info.kind == Kind::Fix {
                assert!(
                    !info.until.is_empty(),
                    "{}: a fix says when it can go",
                    info.id
                );
            }
        }
    }

    #[test]
    fn an_addon_of_one_harness_applies_to_that_harness_only() {
        let agent = |harness: Option<&'static str>| testing::agent("a", harness, None);
        for addon in all() {
            let scope = addon.info().id.split_once('.').unwrap().0;
            for harness in ["claude", "pi", "antigravity", "codex"] {
                let applies = addon.applies(&agent(Some(harness)));
                if scope != "acp" {
                    assert_eq!(
                        applies,
                        scope == harness,
                        "{} for {harness}",
                        addon.info().id
                    );
                }
            }
            if scope != "acp" {
                assert!(!addon.applies(&agent(None)), "{}", addon.info().id);
            }
        }
    }
}
