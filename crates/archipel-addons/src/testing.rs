//! What the addons' tests share.

use archipel_addon_api::{Agent, Origin, Removal, RemovedSession, Sessions, Update};
use serde_json::Value;

pub struct NoLog;

impl Sessions for NoLog {
    fn last_update(&self, _session_id: &str, _kind: &str) -> Option<Value> {
        None
    }
}

/// An agent with the id `id`: of `harness`, or a plain ACP adapter that gave the name
/// `adapter` when it started.
pub fn agent(
    id: &'static str,
    harness: Option<&'static str>,
    adapter: Option<&'static str>,
) -> Agent<'static> {
    Agent {
        id,
        harness,
        adapter,
        version: None,
        capabilities: None,
        os: "macos",
    }
}

/// An update of `session` from the adapter of `agent`.
pub fn update_of<'a>(
    agent: Agent<'static>,
    id: u64,
    session: &'a str,
    body: &'a mut Value,
) -> Update<'a> {
    Update {
        id,
        agent,
        from: Origin::Adapter,
        session_id: session,
        update: body,
    }
}

/// The session `session` of `agent`, deleted with the sessions of its subagents.
pub fn removed<'a>(
    agent: Agent<'static>,
    session: &'a str,
    subagents: &'a [String],
) -> RemovedSession<'a> {
    RemovedSession {
        session_id: session,
        subagents,
        agent,
        why: Removal::Deleted,
    }
}

/// Every message of a recorded session of `set` (such as `pi-v2`), with its direction:
/// `{"dir": "in" | "out", "m": …}`.
pub fn frames(set: &str, scenario: &str) -> Vec<Value> {
    let path = format!(
        "{}/../../dev/testdata/transcripts/{set}/{scenario}.ndjson",
        env!("CARGO_MANIFEST_DIR")
    );
    let text = std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{path}: {error}"));
    text.lines()
        .skip(1)
        .map(|line| {
            serde_json::from_str::<Value>(line).unwrap_or_else(|error| panic!("{path}: {error}"))
        })
        .collect()
}

/// The names of the recorded sessions of `set`.
pub fn scenarios(set: &str) -> Vec<String> {
    let folder = format!(
        "{}/../../dev/testdata/transcripts/{set}",
        env!("CARGO_MANIFEST_DIR")
    );
    let mut names: Vec<String> = std::fs::read_dir(&folder)
        .unwrap_or_else(|error| panic!("{folder}: {error}"))
        .filter_map(|entry| {
            entry
                .ok()?
                .file_name()
                .to_str()?
                .strip_suffix(".ndjson")
                .map(str::to_owned)
        })
        .collect();
    names.sort();
    names
}

/// The updates of a recorded session of `set`, with the session each is for.
pub fn recorded_of(set: &str, scenario: &str) -> Vec<(String, Value)> {
    frames(set, scenario)
        .into_iter()
        .filter(|frame| frame["m"]["method"] == "session/update")
        .map(|frame| {
            let params = &frame["m"]["params"];
            (
                params["sessionId"].as_str().unwrap_or_default().to_owned(),
                params["update"].clone(),
            )
        })
        .collect()
}

/// The updates of a recorded Antigravity session.
pub fn recorded(scenario: &str) -> Vec<(String, Value)> {
    recorded_of("antigravity-v2", scenario)
}

#[test]
fn the_log_the_tests_share_is_empty() {
    assert!(NoLog.last_update("s", "state_update").is_none());
    assert!(NoLog.updates("s").is_empty());
}
