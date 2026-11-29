//! What an addon that follows sessions keeps about them.

use archipel_addon_api::{Agent, RemovedSession};
use std::collections::HashMap;

/// One value per session, each with the agent the session belongs to.
///
/// A session's id is the daemon's only one of that name, so the id alone finds the value.
/// The agent is kept beside it because an adapter that stops takes only its own sessions
/// with it, and a daemon may have several agents of one harness.
pub(crate) struct BySession<T> {
    sessions: HashMap<String, (String, T)>,
}

/// The ids under which something may be kept for a session the daemon dropped: its own, and
/// those of its subagents' sessions, which were in its log and went with it.
pub(crate) fn ids_of<'a>(removed: &RemovedSession<'a>) -> impl Iterator<Item = &'a str> {
    std::iter::once(removed.session_id).chain(removed.subagents.iter().map(String::as_str))
}

impl<T> Default for BySession<T> {
    fn default() -> Self {
        Self {
            sessions: HashMap::new(),
        }
    }
}

impl<T> BySession<T> {
    pub fn get(&self, session: &str) -> Option<&T> {
        self.sessions.get(session).map(|(_, value)| value)
    }

    pub fn get_mut(&mut self, session: &str) -> Option<&mut T> {
        self.sessions.get_mut(session).map(|(_, value)| value)
    }

    /// The value of `session`, which belongs to `agent`. A new one is the default.
    pub fn entry(&mut self, agent: &Agent<'_>, session: &str) -> &mut T
    where
        T: Default,
    {
        let entry = self
            .sessions
            .entry(session.to_owned())
            .or_insert_with(|| (agent.id.to_owned(), T::default()));
        &mut entry.1
    }

    pub fn insert(&mut self, agent: &Agent<'_>, session: &str, value: T) {
        self.sessions
            .insert(session.to_owned(), (agent.id.to_owned(), value));
    }

    pub fn remove(&mut self, session: &str) -> Option<T> {
        self.sessions.remove(session).map(|(_, value)| value)
    }

    /// Every session with its value, in no order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &T)> {
        self.sessions
            .iter()
            .map(|(session, (_, value))| (session.as_str(), value))
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = (&str, &mut T)> {
        self.sessions
            .iter_mut()
            .map(|(session, (_, value))| (session.as_str(), value))
    }

    /// The adapter of `agent` stopped: takes out what was kept for its sessions, and
    /// leaves every other agent's. The sessions come back in the order of their ids.
    pub fn stopped(&mut self, agent: &Agent<'_>) -> Vec<(String, T)> {
        let mut gone: Vec<String> = self
            .sessions
            .iter()
            .filter(|(_, (owner, _))| owner == agent.id)
            .map(|(session, _)| session.clone())
            .collect();
        gone.sort();
        gone.into_iter()
            .filter_map(|session| {
                let value = self.remove(&session)?;
                Some((session, value))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::agent;

    #[test]
    fn a_stopped_adapter_takes_its_own_sessions_and_no_other_agents() {
        let (one, two) = (
            agent("one", Some("codex"), None),
            agent("two", Some("codex"), None),
        );
        let mut kept: BySession<u32> = BySession::default();
        *kept.entry(&one, "b") += 1;
        *kept.entry(&one, "a") += 2;
        kept.insert(&two, "c", 3);
        // A session stays its first agent's.
        *kept.entry(&two, "a") += 2;
        assert_eq!(kept.get("a"), Some(&4));
        if let Some(value) = kept.get_mut("c") {
            *value += 1;
        }
        for (_, value) in kept.iter_mut() {
            *value *= 10;
        }
        assert_eq!(
            kept.stopped(&one),
            [("a".to_owned(), 40), ("b".to_owned(), 10)]
        );
        assert_eq!(kept.iter().collect::<Vec<_>>(), [("c", &40)]);
        assert_eq!(kept.remove("c"), Some(40));
        assert_eq!(kept.get("c"), None);
        assert!(kept.stopped(&two).is_empty());
    }
}
