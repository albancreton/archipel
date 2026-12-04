//! The session log in one SQLite file.
//!
//! The log is a cache: the harness keeps the transcript of record. So writes favour speed over
//! surviving a power cut (`synchronous = NORMAL` with a write-ahead log): a crash of the daemon
//! loses nothing, a crash of the machine may lose the last moments.

use archipel_core::{
    log::{LogEntry, Record},
    store::{Mark, SessionRecord, Store, StoreError, SummaryChange},
};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, TransactionBehavior, params};
use std::{path::Path, time::Duration};

/// Version of the tables, kept in SQLite's `user_version`.
///
/// - 2 added `sessions.setup`.
/// - 3 added `last_updates` and `marks`.
const SCHEMA_VERSION: i64 = 3;

/// How long a statement waits for another process that holds the file (a backup, a second
/// program reading the log) before it fails.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// The tables as a new file gets them. `last_updates` says where the newest update of each
/// kind is in a session's log, so that reading one does not mean reading the log. `marks`
/// holds what the daemon has to know about a session after a restart ([`Mark`]); a mark can
/// be there before its session is.
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS sessions (
    session_id TEXT PRIMARY KEY,
    agent_id   TEXT NOT NULL,
    cwd        TEXT NOT NULL,
    title      TEXT,
    state      TEXT,
    setup      TEXT NOT NULL DEFAULT '{}',
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS entries (
    root       TEXT NOT NULL,
    seq        INTEGER NOT NULL,
    session_id TEXT NOT NULL,
    record     TEXT NOT NULL,
    at         INTEGER NOT NULL,
    PRIMARY KEY (root, seq)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS last_updates (
    root       TEXT NOT NULL,
    session_id TEXT NOT NULL,
    kind       TEXT NOT NULL,
    seq        INTEGER NOT NULL,
    PRIMARY KEY (root, session_id, kind)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS marks (
    session_id TEXT NOT NULL,
    mark       TEXT NOT NULL,
    PRIMARY KEY (session_id, mark)
) WITHOUT ROWID;
";

/// Fills `last_updates` from a log written before the table existed. A record that is not
/// JSON is passed over here; reading it back still fails, as it did.
const FILL_LAST_UPDATES: &str = "
INSERT OR REPLACE INTO last_updates (root, session_id, kind, seq)
SELECT root, session_id, kind, MAX(seq) FROM (
    SELECT root, session_id, seq,
        CASE WHEN json_valid(record) AND json_extract(record, '$.kind') = 'update'
            THEN json_extract(record, '$.update.sessionUpdate') END AS kind
    FROM entries
)
WHERE typeof(kind) = 'text'
GROUP BY root, session_id, kind;
";

const SESSION_COLUMNS: &str = "session_id, agent_id, cwd, title, state, created_at, updated_at,
    (SELECT COALESCE(MAX(seq), 0) FROM entries WHERE root = sessions.session_id), setup";

/// A [`Store`] backed by a SQLite file.
#[derive(Debug)]
pub struct SqliteStore {
    db: Connection,
}

impl SqliteStore {
    /// Opens the file, creating it and its tables when missing. The file is readable by its
    /// owner only, from the moment it exists: it holds conversations, and possibly the
    /// secrets of MCP servers. SQLite gives the files it keeps next to it (`-wal`, `-shm`)
    /// the same permissions.
    ///
    /// # Errors
    /// When the file cannot be opened or made private, or was written by a newer version of
    /// this code.
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        #[cfg(unix)]
        private(path)?;
        let store = Self::prepare(Connection::open(path).map_err(failed)?)?;
        tracing::debug!(path = %path.display(), "the session log is open");
        Ok(store)
    }

    /// A store that lives in memory, for tests.
    ///
    /// # Errors
    /// When SQLite cannot start.
    pub fn in_memory() -> Result<Self, StoreError> {
        Self::prepare(Connection::open_in_memory().map_err(failed)?)
    }

    fn prepare(mut db: Connection) -> Result<Self, StoreError> {
        db.busy_timeout(BUSY_TIMEOUT).map_err(failed)?;
        db.pragma_update(None, "journal_mode", "WAL")
            .map_err(failed)?;
        db.pragma_update(None, "synchronous", "NORMAL")
            .map_err(failed)?;
        if version(&db)? != SCHEMA_VERSION {
            migrate(&mut db)?;
        }
        Ok(Self { db })
    }
}

/// Creates the file for its owner only, or narrows it and its companions if they exist.
#[cfg(unix)]
fn private(path: &Path) -> Result<(), StoreError> {
    use std::{
        fs::{self, OpenOptions, Permissions},
        io::ErrorKind,
        os::unix::fs::{OpenOptionsExt, PermissionsExt},
    };
    let created = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path);
    match created {
        Ok(_) => return Ok(()),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
        Err(error) => return Err(StoreError(format!("{}: {error}", path.display()))),
    }
    // A file from before, perhaps made when this code did not create it private. The two
    // companions exist only while a program has the file open, or after one was killed.
    for suffix in ["", "-wal", "-shm"] {
        let file = format!("{}{suffix}", path.display());
        match fs::set_permissions(&file, Permissions::from_mode(0o600)) {
            Ok(()) => {}
            Err(error) if !suffix.is_empty() && error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(StoreError(format!("{file}: {error}"))),
        }
    }
    Ok(())
}

fn version(db: &Connection) -> Result<i64, StoreError> {
    db.query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(failed)
}

/// Brings the tables to [`SCHEMA_VERSION`], in one transaction: a program that stops in the
/// middle leaves the file as it was, at its old version.
fn migrate(db: &mut Connection) -> Result<(), StoreError> {
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(failed)?;
    // Read again now that nobody else can write: another program may just have done it.
    let version = version(&tx)?;
    if version > SCHEMA_VERSION {
        return Err(StoreError(format!(
            "the log file has version {version}, this program knows up to {SCHEMA_VERSION}"
        )));
    }
    if version == SCHEMA_VERSION {
        return Ok(());
    }
    tx.execute_batch(SCHEMA).map_err(failed)?;
    // Version 2 added what a session was created with. The column is looked for, not
    // assumed missing: before the migration was one transaction, a program that stopped at
    // the wrong moment left a file of version 1 that already had it.
    let has_setup: bool = tx
        .query_row(
            "SELECT COUNT(*) FROM pragma_table_info('sessions') WHERE name = 'setup'",
            [],
            |row| row.get(0),
        )
        .map_err(failed)?;
    if !has_setup {
        tx.execute_batch("ALTER TABLE sessions ADD COLUMN setup TEXT NOT NULL DEFAULT '{}'")
            .map_err(failed)?;
    }
    tx.execute_batch(FILL_LAST_UPDATES).map_err(failed)?;
    tx.pragma_update(None, "user_version", SCHEMA_VERSION)
        .map_err(failed)?;
    tx.commit().map_err(failed)?;
    // Version 0 is a file that had no tables yet.
    if version > 0 {
        tracing::info!(
            from = version,
            to = SCHEMA_VERSION,
            "the session log was brought to this program's version; an older program no longer opens it"
        );
    }
    Ok(())
}

fn failed(error: impl std::fmt::Display) -> StoreError {
    StoreError(error.to_string())
}

fn session_from(row: &Row<'_>) -> rusqlite::Result<SessionRecord> {
    Ok(SessionRecord {
        session_id: row.get(0)?,
        agent_id: row.get(1)?,
        cwd: row.get(2)?,
        title: row.get(3)?,
        state: row.get(4)?,
        created_at: row.get::<_, i64>(5)?.cast_unsigned(),
        updated_at: row.get::<_, i64>(6)?.cast_unsigned(),
        head_seq: row.get::<_, i64>(7)?.cast_unsigned(),
        // A setup that cannot be read is an error, like an entry that cannot: a session
        // resumed without it would quietly lose its MCP servers.
        setup: serde_json::from_str(&row.get::<_, String>(8)?).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                8,
                rusqlite::types::Type::Text,
                format!("the setup of a session is not JSON: {error}").into(),
            )
        })?,
    })
}

fn entry_from(row: &Row<'_>) -> rusqlite::Result<(i64, String, String, i64)> {
    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
}

fn entry((seq, session_id, body, at): (i64, String, String, i64)) -> Result<LogEntry, StoreError> {
    Ok(LogEntry {
        seq: seq.cast_unsigned(),
        session_id,
        record: serde_json::from_str(&body).map_err(failed)?,
        at: at.cast_unsigned(),
        until: None,
    })
}

/// Adds an entry to the log of `root` inside a transaction, and returns its number.
fn append_in(
    tx: &Transaction<'_>,
    root: &str,
    session_id: &str,
    record: &Record,
    at: u64,
) -> Result<u64, StoreError> {
    let body = serde_json::to_string(record).map_err(failed)?;
    let at = at.cast_signed();
    let known = tx
        .prepare_cached("UPDATE sessions SET updated_at = ?2 WHERE session_id = ?1")
        .and_then(|mut statement| statement.execute(params![root, at]))
        .map_err(failed)?;
    if known == 0 {
        return Err(StoreError(format!("unknown session {root}")));
    }
    let seq: i64 = tx
        .prepare_cached(
            "INSERT INTO entries (root, seq, session_id, record, at)
             SELECT ?1, COALESCE(MAX(seq), 0) + 1, ?2, ?3, ?4 FROM entries WHERE root = ?1
             RETURNING seq",
        )
        .and_then(|mut statement| {
            statement.query_row(params![root, session_id, body, at], |row| row.get(0))
        })
        .map_err(failed)?;
    if let Record::Update { update } = record
        && let Some(kind) = update.get("sessionUpdate").and_then(|kind| kind.as_str())
    {
        tx.prepare_cached(
            "INSERT INTO last_updates (root, session_id, kind, seq) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (root, session_id, kind) DO UPDATE SET seq = excluded.seq",
        )
        .and_then(|mut statement| statement.execute(params![root, session_id, kind, seq]))
        .map_err(failed)?;
    }
    Ok(seq.cast_unsigned())
}

impl SqliteStore {
    fn writing(&mut self) -> Result<Transaction<'_>, StoreError> {
        self.db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(failed)
    }
}

impl Store for SqliteStore {
    fn put_session(&mut self, record: &SessionRecord) -> Result<(), StoreError> {
        // A session stays its agent's: a record that names another one changes no row.
        let changed = self
            .db
            .prepare_cached(
                "INSERT INTO sessions (session_id, agent_id, cwd, title, state, created_at, updated_at, setup)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT (session_id) DO UPDATE SET
                    cwd = ?3, title = ?4, state = ?5, updated_at = ?7, setup = ?8
                 WHERE sessions.agent_id = ?2",
            )
            .and_then(|mut statement| {
                statement.execute(params![
                    record.session_id,
                    record.agent_id,
                    record.cwd,
                    record.title,
                    record.state,
                    record.created_at.cast_signed(),
                    record.updated_at.cast_signed(),
                    record.setup.to_string(),
                ])
            })
            .map_err(failed)?;
        if changed == 0 {
            return Err(StoreError(format!(
                "session {} is another agent's than {}",
                record.session_id, record.agent_id
            )));
        }
        Ok(())
    }

    fn sessions(&self) -> Result<Vec<SessionRecord>, StoreError> {
        // No index serves this order: `updated_at` changes with every entry, so an index on
        // it would be rewritten for every streamed chunk, to save sorting one short table.
        let mut query = self
            .db
            .prepare_cached(&format!(
                "SELECT {SESSION_COLUMNS} FROM sessions ORDER BY updated_at DESC, session_id"
            ))
            .map_err(failed)?;
        query
            .query_map([], session_from)
            .and_then(Iterator::collect)
            .map_err(failed)
    }

    fn session(&self, session_id: &str) -> Result<Option<SessionRecord>, StoreError> {
        self.db
            .prepare_cached(&format!(
                "SELECT {SESSION_COLUMNS} FROM sessions WHERE session_id = ?1"
            ))
            .and_then(|mut query| query.query_row([session_id], session_from).optional())
            .map_err(failed)
    }

    fn delete_session(&mut self, session_id: &str) -> Result<(), StoreError> {
        let tx = self.writing()?;
        for table in [
            "DELETE FROM entries WHERE root = ?1",
            "DELETE FROM last_updates WHERE root = ?1",
            "DELETE FROM marks WHERE session_id = ?1",
            "DELETE FROM sessions WHERE session_id = ?1",
        ] {
            tx.execute(table, [session_id]).map_err(failed)?;
        }
        tx.commit().map_err(failed)
    }

    fn set_mark(&mut self, session_id: &str, mark: Mark, on: bool) -> Result<(), StoreError> {
        let statement = if on {
            "INSERT OR IGNORE INTO marks (session_id, mark) VALUES (?1, ?2)"
        } else {
            "DELETE FROM marks WHERE session_id = ?1 AND mark = ?2"
        };
        self.db
            .prepare_cached(statement)
            .and_then(|mut statement| statement.execute(params![session_id, mark.name()]))
            .map(drop)
            .map_err(failed)
    }

    fn marked(&self, mark: Mark) -> Result<Vec<String>, StoreError> {
        let mut query = self
            .db
            .prepare_cached("SELECT session_id FROM marks WHERE mark = ?1 ORDER BY session_id")
            .map_err(failed)?;
        query
            .query_map([mark.name()], |row| row.get(0))
            .and_then(Iterator::collect)
            .map_err(failed)
    }

    fn append(
        &mut self,
        root: &str,
        session_id: &str,
        record: &Record,
        at: u64,
    ) -> Result<u64, StoreError> {
        let tx = self.writing()?;
        let seq = append_in(&tx, root, session_id, record, at)?;
        tx.commit().map_err(failed)?;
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
        let tx = self.writing()?;
        let seq = append_in(&tx, root, session_id, record, at)?;
        // Most entries change neither: a streamed chunk is then one write to the row, not two.
        if !change.is_empty() {
            tx.prepare_cached(
                "UPDATE sessions SET title = COALESCE(?2, title), state = COALESCE(?3, state)
                 WHERE session_id = ?1",
            )
            .and_then(|mut statement| statement.execute(params![root, change.title, change.state]))
            .map_err(failed)?;
        }
        tx.commit().map_err(failed)?;
        Ok(seq)
    }

    fn after(&self, root: &str, seq: u64) -> Result<Vec<LogEntry>, StoreError> {
        // SQLite's integers are signed. No entry has a number above their range.
        let Ok(seq) = i64::try_from(seq) else {
            return Ok(Vec::new());
        };
        let mut query = self
            .db
            .prepare_cached(
                "SELECT seq, session_id, record, at FROM entries WHERE root = ?1 AND seq > ?2 ORDER BY seq",
            )
            .map_err(failed)?;
        let rows = query
            .query_map(params![root, seq], entry_from)
            .map_err(failed)?;
        rows.map(|row| entry(row.map_err(failed)?)).collect()
    }

    fn last_update(
        &self,
        root: &str,
        session_id: &str,
        kind: &str,
    ) -> Result<Option<LogEntry>, StoreError> {
        self.db
            .prepare_cached(
                "SELECT entries.seq, entries.session_id, entries.record, entries.at
                 FROM last_updates JOIN entries
                    ON entries.root = last_updates.root AND entries.seq = last_updates.seq
                 WHERE last_updates.root = ?1 AND last_updates.session_id = ?2
                    AND last_updates.kind = ?3",
            )
            .and_then(|mut query| {
                query
                    .query_row(params![root, session_id, kind], entry_from)
                    .optional()
            })
            .map_err(failed)?
            .map(entry)
            .transpose()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;

    fn record(id: &str, at: u64) -> SessionRecord {
        SessionRecord {
            session_id: id.into(),
            agent_id: "claude".into(),
            cwd: "/work".into(),
            title: None,
            state: None,
            setup: json!({"mcpServers": [{"name": "docs"}]}),
            head_seq: 0,
            created_at: at,
            updated_at: at,
        }
    }

    fn update(text: &str) -> Record {
        Record::Update {
            update: json!({"sessionUpdate": "agent_message_chunk", "messageId": "m", "content": {"type": "text", "text": text}}),
        }
    }

    fn state(state: &str) -> Record {
        Record::Update {
            update: json!({"sessionUpdate": "state_update", "state": state}),
        }
    }

    /// A file of its own for one test, removed with its companions when the test ends.
    struct TempFile(PathBuf);

    impl TempFile {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "archipel-store-{}-{name}.sqlite",
                std::process::id()
            ));
            let file = Self(path);
            file.remove();
            file
        }

        fn companions(&self) -> [String; 3] {
            ["", "-wal", "-shm"].map(|suffix| format!("{}{suffix}", self.0.display()))
        }

        fn remove(&self) {
            for file in self.companions() {
                let _ = std::fs::remove_file(file);
            }
        }
    }

    impl Drop for TempFile {
        fn drop(&mut self) {
            self.remove();
        }
    }

    /// The tables of version 1, with one session and its log.
    fn version_1(path: &Path) -> Connection {
        let db = Connection::open(path).unwrap();
        db.execute_batch(
            "CREATE TABLE sessions (
                session_id TEXT PRIMARY KEY, agent_id TEXT NOT NULL, cwd TEXT NOT NULL,
                title TEXT, state TEXT, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
            CREATE TABLE entries (
                root TEXT NOT NULL, seq INTEGER NOT NULL, session_id TEXT NOT NULL,
                record TEXT NOT NULL, at INTEGER NOT NULL, PRIMARY KEY (root, seq)) WITHOUT ROWID;
            INSERT INTO sessions VALUES ('a', 'claude', '/work', 'Old', 'idle', 1, 2);
            PRAGMA user_version = 1;",
        )
        .unwrap();
        for (seq, record) in [state("running"), update("x"), state("idle")]
            .iter()
            .enumerate()
        {
            db.execute(
                "INSERT INTO entries VALUES ('a', ?1, 'a', ?2, 2)",
                params![seq as i64 + 1, serde_json::to_string(record).unwrap()],
            )
            .unwrap();
        }
        db
    }

    fn columns(db: &Connection) -> Vec<String> {
        db.prepare("SELECT name FROM pragma_table_info('sessions')")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    #[test]
    fn entries_are_numbered_per_session_and_read_back_in_order() {
        let mut store = SqliteStore::in_memory().unwrap();
        store.put_session(&record("a", 1)).unwrap();
        store.put_session(&record("b", 2)).unwrap();
        assert_eq!(store.append("a", "a", &update("x"), 10).unwrap(), 1);
        assert_eq!(store.append("a", "child", &update("y"), 11).unwrap(), 2);
        assert_eq!(store.append("b", "b", &update("z"), 5).unwrap(), 1);
        assert!(store.append("missing", "m", &update("?"), 6).is_err());

        let later = store.after("a", 1).unwrap();
        assert_eq!(later.len(), 1);
        assert_eq!((later[0].seq, later[0].session_id.as_str()), (2, "child"));
        assert_eq!(later[0].record, update("y"));
        assert_eq!(later[0].at, 11, "an entry says when it was stored");

        let sessions = store.sessions().unwrap();
        let listed: Vec<_> = sessions
            .iter()
            .map(|s| (s.session_id.as_str(), s.head_seq, s.updated_at))
            .collect();
        assert_eq!(listed, vec![("a", 2, 11), ("b", 1, 5)]);
        assert_eq!(sessions[0].setup["mcpServers"][0]["name"], json!("docs"));

        store.delete_session("a").unwrap();
        assert_eq!(store.session("a").unwrap(), None);
        assert!(store.after("a", 0).unwrap().is_empty());
        assert_eq!(store.after("b", 0).unwrap().len(), 1, "other logs are kept");
    }

    #[test]
    fn a_session_does_not_change_hands() {
        let mut store = SqliteStore::in_memory().unwrap();
        store.put_session(&record("a", 1)).unwrap();
        store.append("a", "a", &update("x"), 2).unwrap();
        let other = SessionRecord {
            agent_id: "pi".into(),
            title: Some("Theirs".into()),
            ..record("a", 9)
        };
        assert!(store.put_session(&other).is_err());
        let kept = store.session("a").unwrap().unwrap();
        assert_eq!(
            (kept.agent_id.as_str(), kept.title, kept.head_seq),
            ("claude", None, 1)
        );
        // Its own agent still changes what is known of it.
        let titled = SessionRecord {
            title: Some("Ours".into()),
            ..record("a", 9)
        };
        store.put_session(&titled).unwrap();
        let kept = store.session("a").unwrap().unwrap();
        assert_eq!(kept.title.as_deref(), Some("Ours"));
    }

    #[test]
    fn a_session_keeps_its_log_when_its_title_changes_and_survives_reopening() {
        let file = TempFile::new("reopen");
        {
            let mut store = SqliteStore::open(&file.0).unwrap();
            store.put_session(&record("a", 1)).unwrap();
            store.append("a", "a", &update("x"), 2).unwrap();
            store
                .put_session(&SessionRecord {
                    title: Some("Hello".into()),
                    state: Some("idle".into()),
                    created_at: 99,
                    updated_at: 3,
                    ..record("a", 1)
                })
                .unwrap();
        }
        let store = SqliteStore::open(&file.0).unwrap();
        let session = store.session("a").unwrap().unwrap();
        assert_eq!(session.title.as_deref(), Some("Hello"));
        assert_eq!(
            (session.created_at, session.updated_at, session.head_seq),
            (1, 3, 1)
        );
        assert_eq!(store.session("nope").unwrap(), None);
    }

    #[test]
    fn nothing_is_after_a_number_no_entry_can_have() {
        let mut store = SqliteStore::in_memory().unwrap();
        store.put_session(&record("a", 1)).unwrap();
        store.append("a", "a", &update("x"), 2).unwrap();
        // Read as a signed number, `u64::MAX` is -1, and everything is after -1.
        for seq in [u64::MAX, i64::MAX as u64 + 1, i64::MAX as u64, 1] {
            assert_eq!(store.after("a", seq).unwrap(), vec![], "after {seq}");
        }
        assert_eq!(store.after("a", 0).unwrap().len(), 1);
    }

    #[test]
    fn the_last_update_of_a_kind_is_found_without_reading_the_log() {
        let mut store = SqliteStore::in_memory().unwrap();
        store.put_session(&record("a", 1)).unwrap();
        store.put_session(&record("b", 1)).unwrap();
        assert_eq!(store.last_update("a", "a", "state_update").unwrap(), None);
        store.append("a", "a", &state("running"), 2).unwrap();
        store.append("a", "child", &state("running"), 3).unwrap();
        store.append("a", "a", &update("x"), 4).unwrap();
        store.append("a", "a", &state("idle"), 5).unwrap();
        store.append("a", "a", &update("y"), 6).unwrap();
        store
            .append("b", "b", &state("requires_action"), 7)
            .unwrap();

        let last = store
            .last_update("a", "a", "state_update")
            .unwrap()
            .unwrap();
        assert_eq!((last.seq, &last.record), (4, &state("idle")));
        // A subagent's updates are its own, and so are another session's.
        let child = store
            .last_update("a", "child", "state_update")
            .unwrap()
            .unwrap();
        assert_eq!((child.seq, child.session_id.as_str()), (2, "child"));
        assert_eq!(
            store.last_update("a", "b", "state_update").unwrap(),
            None,
            "b's updates are in b's log"
        );
        assert_eq!(store.last_update("a", "a", "plan_update").unwrap(), None);
        // A request is not an update, whatever its params look like.
        let request = Record::Request {
            request_id: "r".into(),
            method: "session/request_permission".into(),
            params: json!({"sessionUpdate": "state_update"}),
            outcome: None,
            resolved_by: None,
        };
        store.append("a", "a", &request, 8).unwrap();
        assert_eq!(
            store
                .last_update("a", "a", "state_update")
                .unwrap()
                .unwrap()
                .seq,
            4
        );

        // It agrees with reading the whole log, which is what a store does by default.
        let scanned = store.after("a", 0).unwrap().into_iter().rfind(|entry| {
            entry.session_id == "a"
                && entry
                    .update()
                    .is_some_and(|update| update["sessionUpdate"] == "agent_message_chunk")
        });
        assert_eq!(
            store.last_update("a", "a", "agent_message_chunk").unwrap(),
            scanned
        );

        store.delete_session("a").unwrap();
        store.put_session(&record("a", 9)).unwrap();
        assert_eq!(
            store.last_update("a", "a", "state_update").unwrap(),
            None,
            "a session made again under the same id starts with an empty log"
        );
    }

    #[test]
    fn an_entry_and_what_it_changes_in_the_summary_are_stored_together() {
        let mut store = SqliteStore::in_memory().unwrap();
        store.put_session(&record("a", 1)).unwrap();
        let running = SummaryChange {
            state: Some("running".into()),
            ..SummaryChange::default()
        };
        let seq = store
            .append_with_summary("a", "a", &state("running"), 5, &running)
            .unwrap();
        let session = store.session("a").unwrap().unwrap();
        assert_eq!(
            (
                seq,
                session.head_seq,
                session.updated_at,
                session.state.as_deref(),
                session.title
            ),
            (1, 1, 5, Some("running"), None)
        );
        // A field that is not named stays.
        let titled = SummaryChange {
            title: Some("Hello".into()),
            ..SummaryChange::default()
        };
        store
            .append_with_summary("a", "a", &update("x"), 6, &titled)
            .unwrap();
        let session = store.session("a").unwrap().unwrap();
        assert_eq!(
            (session.state.as_deref(), session.title.as_deref()),
            (Some("running"), Some("Hello"))
        );
        assert_eq!(session.setup, record("a", 1).setup, "the rest is untouched");

        // When the entry cannot be stored, the summary does not change either.
        store
            .db
            .execute_batch(
                "CREATE TRIGGER full BEFORE INSERT ON entries
                 BEGIN SELECT RAISE(ABORT, 'the disk is full'); END;",
            )
            .unwrap();
        let idle = SummaryChange {
            state: Some("idle".into()),
            title: Some("Late".into()),
        };
        let error = store
            .append_with_summary("a", "a", &state("idle"), 7, &idle)
            .unwrap_err();
        assert!(error.0.contains("the disk is full"), "{error}");
        let session = store.session("a").unwrap().unwrap();
        assert_eq!(
            (
                session.state.as_deref(),
                session.title.as_deref(),
                session.updated_at,
                session.head_seq
            ),
            (Some("running"), Some("Hello"), 6, 2)
        );
        assert!(
            store
                .append_with_summary("missing", "m", &state("idle"), 8, &idle)
                .is_err()
        );
    }

    #[test]
    fn marks_survive_reopening_and_go_with_their_session() {
        let file = TempFile::new("marks");
        let mut store = SqliteStore::open(&file.0).unwrap();
        // A session is marked before it is stored.
        store.set_mark("b", Mark::Loading, true).unwrap();
        store.set_mark("a", Mark::Loading, true).unwrap();
        store.set_mark("a", Mark::Loading, true).unwrap();
        store.set_mark("a", Mark::Deleted, true).unwrap();
        store.put_session(&record("a", 1)).unwrap();
        store.append("a", "a", &update("x"), 2).unwrap();
        drop(store);

        let mut store = SqliteStore::open(&file.0).unwrap();
        assert_eq!(store.marked(Mark::Loading).unwrap(), ["a", "b"]);
        assert_eq!(store.marked(Mark::Deleted).unwrap(), ["a"]);
        store.set_mark("b", Mark::Loading, false).unwrap();
        store.set_mark("b", Mark::Loading, false).unwrap();
        assert_eq!(store.marked(Mark::Loading).unwrap(), ["a"]);
        // The marks say nothing a session's record holds.
        assert_eq!(
            store.session("a").unwrap().unwrap().setup,
            record("a", 1).setup
        );
        store.delete_session("a").unwrap();
        assert!(store.marked(Mark::Loading).unwrap().is_empty());
        assert!(store.marked(Mark::Deleted).unwrap().is_empty());
    }

    #[test]
    fn a_file_of_version_2_is_brought_up_to_date() {
        let file = TempFile::new("upgrade-2");
        let db = version_1(&file.0);
        db.execute_batch(
            "ALTER TABLE sessions ADD COLUMN setup TEXT NOT NULL DEFAULT '{}';
            UPDATE sessions SET setup = '{\"mcpServers\":[]}';
            PRAGMA user_version = 2;",
        )
        .unwrap();
        drop(db);
        let mut store = SqliteStore::open(&file.0).unwrap();
        let session = store.session("a").unwrap().unwrap();
        assert_eq!(session.setup, json!({"mcpServers": []}));
        assert_eq!(session.head_seq, 3);
        let last = store.last_update("a", "a", "state_update").unwrap();
        assert_eq!(last.map(|entry| entry.seq), Some(3));
        store.set_mark("a", Mark::Loading, true).unwrap();
        assert_eq!(store.marked(Mark::Loading).unwrap(), ["a"]);
        drop(store);
        assert_eq!(version(&Connection::open(&file.0).unwrap()).unwrap(), 3);
    }

    #[test]
    fn a_file_of_an_older_version_is_brought_up_to_date() {
        let file = TempFile::new("upgrade");
        drop(version_1(&file.0));
        let mut store = SqliteStore::open(&file.0).unwrap();
        // It can hold marks, which the older versions had no table for.
        store.set_mark("a", Mark::Deleted, true).unwrap();
        assert_eq!(store.marked(Mark::Deleted).unwrap(), ["a"]);
        store.set_mark("a", Mark::Deleted, false).unwrap();
        let session = store.session("a").unwrap().unwrap();
        assert_eq!(session.title.as_deref(), Some("Old"));
        assert_eq!(session.setup, json!({}));
        assert_eq!(session.head_seq, 3);
        // The log from before can be asked for its last update of a kind too.
        let last = store
            .last_update("a", "a", "state_update")
            .unwrap()
            .unwrap();
        assert_eq!((last.seq, &last.record), (3, &state("idle")));
        assert_eq!(
            store
                .last_update("a", "a", "agent_message_chunk")
                .unwrap()
                .unwrap()
                .seq,
            2
        );
        assert_eq!(store.append("a", "a", &update("y"), 9).unwrap(), 4);
        drop(store);
        assert_eq!(version(&Connection::open(&file.0).unwrap()).unwrap(), 3);
        // Opening again changes nothing.
        let store = SqliteStore::open(&file.0).unwrap();
        assert_eq!(store.after("a", 0).unwrap().len(), 4);
    }

    #[test]
    fn a_migration_that_fails_leaves_the_file_as_it_was() {
        let file = TempFile::new("interrupted");
        let db = version_1(&file.0);
        // Something that makes a late step of the migration fail: rows cannot be put into a view.
        db.execute_batch("CREATE VIEW last_updates AS SELECT 1 AS root")
            .unwrap();
        drop(db);
        assert!(SqliteStore::open(&file.0).is_err());
        let db = Connection::open(&file.0).unwrap();
        assert_eq!(version(&db).unwrap(), 1);
        assert!(
            !columns(&db).contains(&"setup".to_owned()),
            "the column of version 2 was added without the rest"
        );
        // With the obstacle gone, the same file opens.
        db.execute_batch("DROP VIEW last_updates").unwrap();
        drop(db);
        let store = SqliteStore::open(&file.0).unwrap();
        assert_eq!(store.session("a").unwrap().unwrap().head_seq, 3);
    }

    #[test]
    fn a_file_left_half_migrated_by_an_older_program_opens() {
        let file = TempFile::new("half");
        let db = version_1(&file.0);
        // Where the migration to version 2 stopped when it was not one transaction.
        db.execute_batch("ALTER TABLE sessions ADD COLUMN setup TEXT NOT NULL DEFAULT '{}'")
            .unwrap();
        drop(db);
        let store = SqliteStore::open(&file.0).unwrap();
        assert_eq!(store.session("a").unwrap().unwrap().setup, json!({}));
    }

    #[test]
    fn a_file_of_a_newer_version_is_refused() {
        let file = TempFile::new("newer");
        Connection::open(&file.0)
            .unwrap()
            .pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .unwrap();
        let error = SqliteStore::open(&file.0).unwrap_err();
        assert!(error.0.contains("knows up to"), "{error}");
    }

    #[test]
    fn a_setup_that_cannot_be_read_is_an_error_and_not_an_empty_setup() {
        let mut store = SqliteStore::in_memory().unwrap();
        store.put_session(&record("a", 1)).unwrap();
        store
            .db
            .execute("UPDATE sessions SET setup = '{\"mcpServers\": [' ", [])
            .unwrap();
        let error = store.session("a").unwrap_err();
        assert!(error.0.contains("setup"), "{error}");
        assert!(store.sessions().is_err());
    }

    #[test]
    fn a_statement_waits_for_another_program_that_holds_the_file() {
        let store = SqliteStore::in_memory().unwrap();
        let waits: i64 = store
            .db
            .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
            .unwrap();
        assert_eq!(waits, 5000);
    }

    #[cfg(unix)]
    #[test]
    fn the_file_and_its_companions_are_private_from_the_start() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |file: &str| std::fs::metadata(file).unwrap().permissions().mode() & 0o777;

        let file = TempFile::new("private");
        let mut store = SqliteStore::open(&file.0).unwrap();
        store.put_session(&record("a", 1)).unwrap();
        store.append("a", "a", &update("x"), 2).unwrap();
        for name in file.companions() {
            assert_eq!(mode(&name), 0o600, "{name}");
        }
        drop(store);

        // A file that another program made readable by all is narrowed when it is opened,
        // and the companions SQLite makes for it later are private as well.
        let [main, wal, shm] = file.companions();
        std::fs::set_permissions(&main, std::fs::Permissions::from_mode(0o644)).unwrap();
        let mut store = SqliteStore::open(&file.0).unwrap();
        store.append("a", "a", &update("y"), 3).unwrap();
        for name in [main, wal, shm] {
            assert_eq!(mode(&name), 0o600, "{name}");
        }
    }
}
