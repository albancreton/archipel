//! Where sessions and their logs are kept. Implementations decide how; this crate has one in memory.

use crate::log::{LogEntry, Record};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeSet, HashMap},
    fmt,
};

/// What the daemon knows about a session without reading its log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionRecord {
    pub session_id: String,
    /// The agent that owns the session, such as `claude`.
    pub agent_id: String,
    pub cwd: String,
    pub title: Option<String>,
    /// The last ACP turn state: `running`, `requires_action` or `idle`.
    pub state: Option<String>,
    /// What the session was created with besides its directory, as in the params of
    /// `session/new`: `mcpServers`, `additionalDirectories`. Needed to resume it later.
    /// It can hold secrets (an MCP server's environment), so stores must be private files.
    pub setup: serde_json::Value,
    /// Sequence number of the newest log entry, or 0 when the log is empty.
    pub head_seq: u64,
    /// Milliseconds since the Unix epoch.
    pub created_at: u64,
    /// Milliseconds since the Unix epoch.
    pub updated_at: u64,
}

/// A storage failure, as text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreError(pub String);

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "store: {}", self.0)
    }
}

impl std::error::Error for StoreError {}

/// What a log entry changes in the summary of its session. A field that is `None` stays as
/// it is; no entry clears a title or a state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SummaryChange {
    pub title: Option<String>,
    /// The ACP turn state: `running`, `requires_action` or `idle`.
    pub state: Option<String>,
}

impl SummaryChange {
    /// Whether nothing changes.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.title.is_none() && self.state.is_none()
    }
}

/// Something the daemon has to know about a session after a restart, which says nothing of
/// the session itself and so has no place in its [`SessionRecord`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Mark {
    /// Its history is being loaded from its harness: the log holds a part of it, which must
    /// not be taken for the whole.
    Loading,
    /// Its harness has deleted it, and the copy in this store could not be removed then.
    Deleted,
}

impl Mark {
    /// The name a store may keep the mark under.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Loading => "loading",
            Self::Deleted => "deleted",
        }
    }
}

/// Sessions and their logs. One log per root session; a subagent's entries are in its parent's log.
pub trait Store: Send {
    /// Adds a session, or replaces what is known about one: its directory, title, state,
    /// setup and `updated_at`. An existing session keeps its `created_at`, its log and its
    /// agent. `head_seq` is ignored: it is the number of the newest entry.
    ///
    /// A session never changes hands. The stores of this library refuse a record that names
    /// another agent than the session has, and leave the session as it was; the daemon does
    /// not rely on that, and asks whose a session is before it stores one.
    ///
    /// # Errors
    /// When the storage fails, or when the session is another agent's.
    fn put_session(&mut self, record: &SessionRecord) -> Result<(), StoreError>;

    /// All sessions, most recently updated first. Sessions updated at the same time are in
    /// the order of their ids.
    ///
    /// # Errors
    /// When the storage fails.
    fn sessions(&self) -> Result<Vec<SessionRecord>, StoreError>;

    /// One session, if it exists.
    ///
    /// # Errors
    /// When the storage fails.
    fn session(&self, session_id: &str) -> Result<Option<SessionRecord>, StoreError>;

    /// Removes a session, its log and its marks. Removing an unknown session is not an error.
    ///
    /// # Errors
    /// When the storage fails. Nothing was removed then.
    fn delete_session(&mut self, session_id: &str) -> Result<(), StoreError>;

    /// Puts a [`Mark`] on a session (`on`), or takes it off. The session need not exist: the
    /// daemon marks a session as loading before it stores it, so that a session is never
    /// stored half loaded and unmarked. A mark that is already as asked is left so.
    ///
    /// The stores of this library keep marks as they keep sessions. The default, for a store
    /// that only has the methods above, keeps none: with such a store a daemon that restarts
    /// takes a half-loaded session for a whole one, and has forgotten a deletion it could
    /// not finish.
    ///
    /// # Errors
    /// When the storage fails.
    fn set_mark(&mut self, _session_id: &str, _mark: Mark, _on: bool) -> Result<(), StoreError> {
        Ok(())
    }

    /// The ids that carry `mark`, in their order.
    ///
    /// # Errors
    /// When the storage fails.
    fn marked(&self, _mark: Mark) -> Result<Vec<String>, StoreError> {
        Ok(Vec::new())
    }

    /// Appends to the log of `root` and returns the new entry's sequence number.
    ///
    /// # Errors
    /// When the storage fails or the session does not exist.
    fn append(
        &mut self,
        root: &str,
        session_id: &str,
        record: &Record,
        at: u64,
    ) -> Result<u64, StoreError>;

    /// Appends like [`Store::append`] and sets what `change` names in the summary of `root`,
    /// in one step: after a crash or a failure, the log and the summary say the same. With
    /// [`Store::append`] followed by [`Store::put_session`], a turn's last entry could be
    /// stored and the session still be listed as running.
    ///
    /// The stores of this library do it in one step. The default, for a store that only has
    /// the methods above, does one after the other.
    ///
    /// # Errors
    /// When the storage fails or the session does not exist. Nothing was stored then, except
    /// by the default, which may have stored the entry alone.
    fn append_with_summary(
        &mut self,
        root: &str,
        session_id: &str,
        record: &Record,
        at: u64,
        change: &SummaryChange,
    ) -> Result<u64, StoreError> {
        let seq = self.append(root, session_id, record, at)?;
        if !change.is_empty()
            && let Some(mut session) = self.session(root)?
        {
            session.title = change.title.clone().or(session.title);
            session.state = change.state.clone().or(session.state);
            self.put_session(&session)?;
        }
        Ok(seq)
    }

    /// The entries of `root` after `seq`, oldest first.
    ///
    /// # Errors
    /// When the storage fails.
    fn after(&self, root: &str, seq: u64) -> Result<Vec<LogEntry>, StoreError>;

    /// The newest update of kind `kind` (its `sessionUpdate`) that `session_id` has in the
    /// log of `root`, with its sequence number. `session_id` is `root` itself or one of its
    /// subagents' sessions. `None` when there is no such update, or no such log.
    ///
    /// The stores of this library answer without reading the log. The default, for a store
    /// that only has the methods above, reads all of it.
    ///
    /// # Errors
    /// When the storage fails.
    fn last_update(
        &self,
        root: &str,
        session_id: &str,
        kind: &str,
    ) -> Result<Option<LogEntry>, StoreError> {
        Ok(self
            .after(root, 0)?
            .into_iter()
            .rfind(|entry| entry.session_id == session_id && kind_of(entry) == Some(kind)))
    }
}

/// The kind of the update an entry holds, if it holds one.
fn kind_of(entry: &LogEntry) -> Option<&str> {
    entry.update()?.get("sessionUpdate")?.as_str()
}

/// One session of a [`MemoryStore`].
#[derive(Debug, Clone)]
struct Kept {
    record: SessionRecord,
    entries: Vec<LogEntry>,
    /// Where the newest update of each kind is in `entries`, by session and kind.
    last: HashMap<(String, String), usize>,
}

/// A store held in memory. Used in tests and when nothing needs to survive a restart.
#[derive(Debug, Clone, Default)]
pub struct MemoryStore {
    sessions: IndexMap<String, Kept>,
    marks: BTreeSet<(String, Mark)>,
}

impl Store for MemoryStore {
    fn put_session(&mut self, record: &SessionRecord) -> Result<(), StoreError> {
        match self.sessions.get_mut(&record.session_id) {
            Some(kept) if kept.record.agent_id != record.agent_id => {
                return Err(StoreError(format!(
                    "session {} is another agent's than {}",
                    record.session_id, record.agent_id
                )));
            }
            Some(kept) => {
                kept.record = SessionRecord {
                    head_seq: kept.entries.len() as u64,
                    created_at: kept.record.created_at,
                    ..record.clone()
                };
            }
            None => {
                let record = SessionRecord {
                    head_seq: 0,
                    ..record.clone()
                };
                let kept = Kept {
                    record,
                    entries: Vec::new(),
                    last: HashMap::new(),
                };
                self.sessions.insert(kept.record.session_id.clone(), kept);
            }
        }
        Ok(())
    }

    fn sessions(&self) -> Result<Vec<SessionRecord>, StoreError> {
        let mut all: Vec<_> = self
            .sessions
            .values()
            .map(|kept| kept.record.clone())
            .collect();
        all.sort_by(|a, b| (b.updated_at, &a.session_id).cmp(&(a.updated_at, &b.session_id)));
        Ok(all)
    }

    fn session(&self, session_id: &str) -> Result<Option<SessionRecord>, StoreError> {
        Ok(self
            .sessions
            .get(session_id)
            .map(|kept| kept.record.clone()))
    }

    fn delete_session(&mut self, session_id: &str) -> Result<(), StoreError> {
        self.sessions.shift_remove(session_id);
        self.marks.retain(|(marked, _)| marked != session_id);
        Ok(())
    }

    fn set_mark(&mut self, session_id: &str, mark: Mark, on: bool) -> Result<(), StoreError> {
        let key = (session_id.to_owned(), mark);
        if on {
            self.marks.insert(key);
        } else {
            self.marks.remove(&key);
        }
        Ok(())
    }

    fn marked(&self, mark: Mark) -> Result<Vec<String>, StoreError> {
        let marked = self.marks.iter().filter(|(_, kept)| *kept == mark);
        Ok(marked.map(|(session, _)| session.clone()).collect())
    }

    fn append(
        &mut self,
        root: &str,
        session_id: &str,
        record: &Record,
        at: u64,
    ) -> Result<u64, StoreError> {
        let kept = self
            .sessions
            .get_mut(root)
            .ok_or_else(|| StoreError(format!("unknown session {root}")))?;
        let seq = kept.entries.len() as u64 + 1;
        let entry = LogEntry {
            seq,
            session_id: session_id.to_owned(),
            record: record.clone(),
            at,
            until: None,
        };
        if let Some(kind) = kind_of(&entry) {
            kept.last
                .insert((session_id.to_owned(), kind.to_owned()), kept.entries.len());
        }
        kept.entries.push(entry);
        kept.record.head_seq = seq;
        kept.record.updated_at = at;
        Ok(seq)
    }

    fn append_with_summary(
        &mut self,
        root: &str,
        session_id: &str,
        record: &Record,
        at: u64,
        change: &SummaryChange,
    ) -> Result<u64, StoreError> {
        let seq = self.append(root, session_id, record, at)?;
        // Nothing can fail from here on, so the two are one step.
        if let Some(kept) = self.sessions.get_mut(root) {
            for (new, current) in [
                (&change.title, &mut kept.record.title),
                (&change.state, &mut kept.record.state),
            ] {
                if new.is_some() {
                    current.clone_from(new);
                }
            }
        }
        Ok(seq)
    }

    fn after(&self, root: &str, seq: u64) -> Result<Vec<LogEntry>, StoreError> {
        Ok(self.sessions.get(root).map_or_else(Vec::new, |kept| {
            let start = kept.entries.partition_point(|entry| entry.seq <= seq);
            kept.entries[start..].to_vec()
        }))
    }

    fn last_update(
        &self,
        root: &str,
        session_id: &str,
        kind: &str,
    ) -> Result<Option<LogEntry>, StoreError> {
        Ok(self.sessions.get(root).and_then(|kept| {
            let at = kept.last.get(&(session_id.to_owned(), kind.to_owned()))?;
            kept.entries.get(*at).cloned()
        }))
    }
}

/// Formats milliseconds since the Unix epoch as an RFC 3339 time in UTC.
#[must_use]
pub fn rfc3339(ms: u64) -> String {
    let secs = ms / 1000;
    let (days, rest) = (secs / 86_400, secs % 86_400);
    // Civil date from a day count (Howard Hinnant's algorithm), for dates from 1970 on.
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60,
        ms % 1000
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn record(id: &str) -> SessionRecord {
        SessionRecord {
            session_id: id.into(),
            agent_id: "claude".into(),
            cwd: "/tmp".into(),
            title: None,
            state: None,
            setup: json!({}),
            head_seq: 0,
            created_at: 1,
            updated_at: 1,
        }
    }

    #[test]
    fn sequence_numbers_start_at_one_per_session_and_after_returns_the_rest() {
        let mut store = MemoryStore::default();
        store.put_session(&record("a")).unwrap();
        store.put_session(&record("b")).unwrap();
        let update = Record::Update {
            update: json!({"sessionUpdate": "state_update", "state": "idle"}),
        };
        assert_eq!(store.append("a", "a", &update, 5).unwrap(), 1);
        assert_eq!(store.append("a", "child", &update, 6).unwrap(), 2);
        assert_eq!(store.append("b", "b", &update, 7).unwrap(), 1);
        assert!(store.append("missing", "x", &update, 8).is_err());
        let later = store.after("a", 1).unwrap();
        let later: Vec<(u64, u64)> = later.iter().map(|e| (e.seq, e.at)).collect();
        assert_eq!(later, vec![(2, 6)], "with the time each was stored");
        assert_eq!(store.session("a").unwrap().unwrap().head_seq, 2);
        assert_eq!(store.sessions().unwrap()[0].session_id, "b");
        store.delete_session("b").unwrap();
        assert_eq!(store.session("b").unwrap(), None);
        assert!(store.after("b", 0).unwrap().is_empty());
    }

    fn state(state: &str) -> Record {
        Record::Update {
            update: json!({"sessionUpdate": "state_update", "state": state}),
        }
    }

    /// A store that has only the methods a store must have, to try the ones it gets for free.
    #[derive(Default)]
    struct Plain(MemoryStore);

    impl Store for Plain {
        fn put_session(&mut self, record: &SessionRecord) -> Result<(), StoreError> {
            self.0.put_session(record)
        }
        fn sessions(&self) -> Result<Vec<SessionRecord>, StoreError> {
            self.0.sessions()
        }
        fn session(&self, session_id: &str) -> Result<Option<SessionRecord>, StoreError> {
            self.0.session(session_id)
        }
        fn delete_session(&mut self, session_id: &str) -> Result<(), StoreError> {
            self.0.delete_session(session_id)
        }
        fn append(
            &mut self,
            root: &str,
            session_id: &str,
            record: &Record,
            at: u64,
        ) -> Result<u64, StoreError> {
            self.0.append(root, session_id, record, at)
        }
        fn after(&self, root: &str, seq: u64) -> Result<Vec<LogEntry>, StoreError> {
            self.0.after(root, seq)
        }
    }

    fn stores() -> [(&'static str, Box<dyn Store>); 2] {
        [
            ("memory", Box::new(MemoryStore::default())),
            ("default methods", Box::new(Plain::default())),
        ]
    }

    #[test]
    fn the_last_update_of_a_kind_is_per_session_and_per_kind() {
        for (name, mut store) in stores() {
            store.put_session(&record("a")).unwrap();
            store.put_session(&record("b")).unwrap();
            assert_eq!(store.last_update("a", "a", "state_update").unwrap(), None);
            store.append("a", "a", &state("running"), 2).unwrap();
            store.append("a", "child", &state("running"), 3).unwrap();
            store.append("a", "a", &state("idle"), 4).unwrap();
            let chunk = Record::Update {
                update: json!({"sessionUpdate": "agent_message_chunk", "messageId": "m"}),
            };
            store.append("a", "a", &chunk, 5).unwrap();
            store
                .append("b", "b", &state("requires_action"), 6)
                .unwrap();
            // A request is not an update, whatever its params look like.
            let request = Record::Request {
                request_id: "r".into(),
                method: "session/request_permission".into(),
                params: json!({"sessionUpdate": "state_update"}),
                outcome: None,
                resolved_by: None,
            };
            store.append("a", "a", &request, 7).unwrap();

            let last = store
                .last_update("a", "a", "state_update")
                .unwrap()
                .unwrap();
            assert_eq!((last.seq, &last.record), (3, &state("idle")), "{name}");
            let child = store
                .last_update("a", "child", "state_update")
                .unwrap()
                .unwrap();
            assert_eq!(
                (child.seq, child.session_id.as_str()),
                (2, "child"),
                "{name}"
            );
            for (root, session, kind) in [
                ("a", "b", "state_update"),
                ("a", "a", "plan_update"),
                ("missing", "missing", "state_update"),
            ] {
                assert_eq!(
                    store.last_update(root, session, kind).unwrap(),
                    None,
                    "{name}"
                );
            }

            store.delete_session("a").unwrap();
            store.put_session(&record("a")).unwrap();
            assert_eq!(
                store.last_update("a", "a", "state_update").unwrap(),
                None,
                "{name}: a session made again starts with an empty log"
            );
        }
    }

    #[test]
    fn an_entry_can_be_appended_with_what_it_changes_in_the_summary() {
        for (name, mut store) in stores() {
            store.put_session(&record("a")).unwrap();
            let running = SummaryChange {
                state: Some("running".into()),
                ..SummaryChange::default()
            };
            assert_eq!(
                store
                    .append_with_summary("a", "a", &state("running"), 5, &running)
                    .unwrap(),
                1
            );
            let titled = SummaryChange {
                title: Some("Hello".into()),
                ..SummaryChange::default()
            };
            store
                .append_with_summary("a", "a", &state("running"), 6, &titled)
                .unwrap();
            // Nothing named: the entry alone.
            store
                .append_with_summary("a", "a", &state("running"), 7, &SummaryChange::default())
                .unwrap();
            let session = store.session("a").unwrap().unwrap();
            assert_eq!(
                (
                    session.head_seq,
                    session.updated_at,
                    session.created_at,
                    session.state.as_deref(),
                    session.title.as_deref()
                ),
                (3, 7, 1, Some("running"), Some("Hello")),
                "{name}"
            );
            assert!(
                store
                    .append_with_summary("missing", "m", &state("idle"), 8, &running)
                    .is_err(),
                "{name}"
            );
        }
    }

    #[test]
    fn a_session_does_not_change_hands() {
        let mut store = MemoryStore::default();
        store.put_session(&record("a")).unwrap();
        let other = SessionRecord {
            agent_id: "pi".into(),
            title: Some("Theirs".into()),
            ..record("a")
        };
        assert!(store.put_session(&other).is_err());
        let kept = store.session("a").unwrap().unwrap();
        assert_eq!((kept.agent_id.as_str(), kept.title), ("claude", None));
        let titled = SessionRecord {
            title: Some("Ours".into()),
            ..record("a")
        };
        store.put_session(&titled).unwrap();
        let kept = store.session("a").unwrap().unwrap();
        assert_eq!(kept.title.as_deref(), Some("Ours"));
    }

    #[test]
    fn marks_are_kept_per_session_and_go_with_it() {
        let mut store = MemoryStore::default();
        // A session is marked before it is stored.
        store.set_mark("b", Mark::Loading, true).unwrap();
        store.set_mark("a", Mark::Loading, true).unwrap();
        store.set_mark("a", Mark::Loading, true).unwrap();
        store.set_mark("a", Mark::Deleted, true).unwrap();
        store.put_session(&record("a")).unwrap();
        assert_eq!(store.marked(Mark::Loading).unwrap(), ["a", "b"]);
        assert_eq!(store.marked(Mark::Deleted).unwrap(), ["a"]);
        store.set_mark("b", Mark::Loading, false).unwrap();
        store.set_mark("b", Mark::Loading, false).unwrap();
        assert_eq!(store.marked(Mark::Loading).unwrap(), ["a"]);
        store.delete_session("a").unwrap();
        assert!(store.marked(Mark::Loading).unwrap().is_empty());
        assert!(store.marked(Mark::Deleted).unwrap().is_empty());

        // A store that has only what it must have keeps none, and says so by having none.
        let mut plain = Plain::default();
        plain.set_mark("a", Mark::Loading, true).unwrap();
        assert!(plain.marked(Mark::Loading).unwrap().is_empty());
    }

    #[test]
    fn sessions_updated_at_the_same_time_are_listed_by_id() {
        let mut store = MemoryStore::default();
        for id in ["b", "c", "a"] {
            store.put_session(&record(id)).unwrap();
        }
        store.append("c", "c", &state("idle"), 9).unwrap();
        let listed: Vec<_> = store
            .sessions()
            .unwrap()
            .into_iter()
            .map(|session| session.session_id)
            .collect();
        assert_eq!(listed, ["c", "a", "b"]);
    }

    #[test]
    fn times_are_formatted_in_utc() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(rfc3339(1_795_392_000_123), "2026-11-23T00:00:00.123Z");
        assert_eq!(rfc3339(951_782_400_000), "2000-02-29T00:00:00.000Z");
    }
}
