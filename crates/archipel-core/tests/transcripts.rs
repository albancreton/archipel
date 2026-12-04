//! Runs every recorded transcript in `dev/testdata/transcripts` through the core.
//!
//! Set `UPDATE_VECTORS=1` to rewrite the expected renderings in `dev/testdata/vectors`.

use archipel_core::{
    log::{LogEntry, Record, condense, condense_delta},
    render,
    state::{Direction, SessionState},
    transcript::Transcript,
};
use archipel_schema::{acp, rules::RuleSet};
use indexmap::IndexMap;
use std::{
    collections::{BTreeSet, HashMap},
    fs,
    path::{Path, PathBuf},
};

/// The set of transcripts that were written by hand, to hold what ACP allows and no harness
/// has sent yet. The other sets are recordings.
const HANDWRITTEN: &str = "handwritten-v2/";

fn testdata() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../dev/testdata")
}

/// Every transcript as `(set/name, transcript)`, sorted.
fn transcripts() -> Vec<(String, Transcript)> {
    let root = testdata().join("transcripts");
    let mut found = Vec::new();
    for set in fs::read_dir(&root)
        .expect("dev/testdata/transcripts exists")
        .flatten()
    {
        if !set.path().is_dir() {
            continue;
        }
        for file in fs::read_dir(set.path()).expect("readable set").flatten() {
            let path = file.path();
            if path.extension().is_some_and(|ext| ext == "ndjson") {
                let name = format!(
                    "{}/{}",
                    set.file_name().to_string_lossy(),
                    path.file_stem().unwrap().to_string_lossy()
                );
                let text = fs::read_to_string(&path).expect("readable transcript");
                let transcript =
                    Transcript::parse(&text).unwrap_or_else(|error| panic!("{name}: {error}"));
                found.push((name, transcript));
            }
        }
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    assert!(!found.is_empty(), "no transcripts found");
    found
}

/// The state of each session after applying the given updates.
fn reduce<'a>(
    rules: &RuleSet,
    updates: impl Iterator<Item = (&'a str, &'a serde_json::Value)>,
) -> IndexMap<String, SessionState> {
    let mut sessions: IndexMap<String, SessionState> = IndexMap::new();
    for (session_id, update) in updates {
        sessions
            .entry(session_id.to_owned())
            .or_default()
            .apply_update(rules, update)
            .expect("update applies");
    }
    sessions
}

/// An id as the log holds it, whether it was sent as a number or as text.
fn id_of(message: &serde_json::Value) -> Option<String> {
    match message.get("id")? {
        serde_json::Value::String(text) => Some(text.clone()),
        serde_json::Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

/// The transcript as the daemon logs it, numbered from 1: the updates, the requests of the
/// agent, and the answers they got.
fn log_of(transcript: &Transcript) -> Vec<LogEntry> {
    let mut records: Vec<(String, Record)> = Vec::new();
    // The session and method of each request that has no answer yet.
    let mut asked: HashMap<String, (String, String)> = HashMap::new();
    for frame in &transcript.frames {
        let message = &frame.m;
        let method = message.get("method").and_then(|method| method.as_str());
        let session_id = message
            .pointer("/params/sessionId")
            .and_then(|id| id.as_str());
        match (frame.dir, method, id_of(message)) {
            (Direction::In, Some("session/update"), None) => {
                if let (Some(session_id), Some(update)) =
                    (session_id, message.pointer("/params/update"))
                {
                    let update = update.clone();
                    records.push((session_id.to_owned(), Record::Update { update }));
                }
            }
            (Direction::In, Some(method), Some(id)) => {
                let Some(session_id) = session_id else {
                    continue;
                };
                asked.insert(id.clone(), (session_id.to_owned(), method.to_owned()));
                records.push((
                    session_id.to_owned(),
                    Record::Request {
                        request_id: id,
                        method: method.to_owned(),
                        params: message["params"].clone(),
                        outcome: None,
                        resolved_by: None,
                    },
                ));
            }
            (Direction::Out, None, Some(id)) => {
                let Some((session_id, method)) = asked.remove(&id) else {
                    continue;
                };
                let outcome = message
                    .get("result")
                    .or_else(|| message.get("error"))
                    .cloned()
                    .unwrap_or_default();
                records.push((
                    session_id,
                    Record::Resolved {
                        request_id: id,
                        method,
                        outcome,
                        resolved_by: None,
                    },
                ));
            }
            _ => {}
        }
    }
    records
        .into_iter()
        .zip(1..)
        .map(|((session_id, record), seq)| LogEntry {
            seq,
            session_id,
            record,
            at: 0,
            until: None,
        })
        .collect()
}

/// The state of each session after applying the given entries, as a client that gets them
/// from the daemon applies them.
fn reduce_log<'a>(
    rules: &RuleSet,
    entries: impl Iterator<Item = &'a LogEntry>,
) -> IndexMap<String, SessionState> {
    let mut sessions: IndexMap<String, SessionState> = IndexMap::new();
    for entry in entries {
        let state = sessions.entry(entry.session_id.clone()).or_default();
        match &entry.record {
            Record::Update { update } => {
                state.apply_update(rules, update).expect("update applies");
            }
            Record::Request {
                request_id,
                method,
                params,
                outcome,
                ..
            } => {
                state
                    .apply_request(rules, request_id, method, params)
                    .expect("request applies");
                if let Some(outcome) = outcome {
                    state.resolve_request(request_id, outcome.clone());
                }
            }
            Record::Resolved {
                request_id,
                outcome,
                ..
            } => {
                state.resolve_request(request_id, outcome.clone());
            }
        }
    }
    sessions
}

/// The files with this extension under a folder of `dev/testdata`, as `set/name`.
fn names_in(folder: &str, extension: &str) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for set in fs::read_dir(testdata().join(folder))
        .expect("readable folder")
        .flatten()
        .filter(|set| set.path().is_dir())
    {
        for file in fs::read_dir(set.path()).expect("readable set").flatten() {
            let path = file.path();
            if path.extension().is_some_and(|found| found == extension) {
                names.insert(format!(
                    "{}/{}",
                    set.file_name().to_string_lossy(),
                    path.file_stem().unwrap().to_string_lossy()
                ));
            }
        }
    }
    names
}

#[test]
fn rendering_matches_the_vectors() {
    let rules = RuleSet::pinned();
    let update = std::env::var_os("UPDATE_VECTORS").is_some();
    let mut stale = Vec::new();
    for (name, transcript) in transcripts() {
        let conversation = transcript
            .conversation(&rules)
            .unwrap_or_else(|error| panic!("{name}: {error}"));
        let mut rendered = format!("# {name}\n");
        for prompt in &transcript.header.prompts {
            rendered.push_str(&format!("# prompt: {prompt}\n"));
        }
        rendered.push('\n');
        rendered.push_str(&render::conversation(&conversation));

        // The same state as JSON, which is what the client SDKs in other languages must
        // reproduce exactly.
        let state = serde_json::to_string_pretty(&conversation).unwrap() + "\n";
        let state_path = testdata().join("states").join(format!("{name}.json"));
        let path = testdata().join("vectors").join(format!("{name}.txt"));
        if update {
            for (path, text) in [(&path, &rendered), (&state_path, &state)] {
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, text).unwrap();
            }
        } else if fs::read_to_string(&path).ok().as_deref() != Some(rendered.as_str())
            || fs::read_to_string(&state_path).ok().as_deref() != Some(state.as_str())
        {
            stale.push(name);
        }
    }
    assert!(
        stale.is_empty(),
        "renderings or states differ from dev/testdata/vectors and dev/testdata/states for {stale:?}; run with UPDATE_VECTORS=1 and review the diff"
    );
    // A transcript that was removed or renamed must not leave its results behind: the other
    // SDKs would go on being checked against a state that nothing produces.
    let recorded = names_in("transcripts", "ndjson");
    for (folder, extension) in [("vectors", "txt"), ("states", "json")] {
        let left: Vec<_> = names_in(folder, extension)
            .difference(&recorded)
            .cloned()
            .collect();
        assert!(
            left.is_empty(),
            "dev/testdata/{folder} holds files for transcripts that do not exist: {left:?}"
        );
    }
}

#[test]
fn every_update_kind_is_known_to_the_rules() {
    let rules = RuleSet::pinned();
    let recordings = transcripts()
        .into_iter()
        // The hand-written set holds unknown kinds on purpose.
        .filter(|(name, _)| !name.starts_with(HANDWRITTEN));
    for (name, transcript) in recordings {
        for (session_id, state) in reduce(&rules, transcript.updates()) {
            assert!(
                state.unknown.is_empty(),
                "{name} session {session_id}: unknown updates {:?}",
                state.unknown
            );
        }
    }
}

#[test]
fn a_condensed_replay_gives_the_same_state() {
    let rules = RuleSet::pinned();
    let (mut total, mut kept, mut answered) = (0, 0, 0);
    for (name, transcript) in transcripts() {
        let all = log_of(&transcript);
        let condensed = condense(&rules, &all);
        total += all.len();
        kept += condensed.len();
        answered += condensed
            .iter()
            .filter(|entry| {
                matches!(
                    &entry.record,
                    Record::Request {
                        outcome: Some(_),
                        ..
                    }
                )
            })
            .count();

        assert_eq!(
            reduce_log(&rules, all.iter()),
            reduce_log(&rules, condensed.iter()),
            "{name}: condensed replay differs"
        );
        // No recording ends with an answer. A log that does ends below its head when
        // condensed: `log.rs` has that case, and the replay's end marker carries the head.
        assert_eq!(
            condensed.last().map(|entry| entry.seq),
            all.last().map(|entry| entry.seq),
            "{name}: head moved"
        );
        assert!(
            condensed.windows(2).all(|pair| pair[0].seq < pair[1].seq),
            "{name}: sequence numbers out of order"
        );
    }
    assert!(
        kept < total,
        "condensing removed nothing ({kept} of {total})"
    );
    assert!(
        answered > 20,
        "only {answered} requests were folded with their answer"
    );
    println!("condensed {total} entries to {kept}");
}

#[test]
fn catching_up_from_any_point_gives_the_same_state() {
    let rules = RuleSet::pinned();
    for (name, transcript) in transcripts() {
        let all = log_of(&transcript);
        let full = reduce_log(&rules, all.iter());
        // A client that applied the first part, then gets the condensed rest. The cuts fall
        // in the middle of messages, between requests and their answers, and right after an
        // answer and right before one, where the rest begins or ends with it.
        let mut cuts = vec![all.len() / 4, all.len() / 2, all.len() * 3 / 4];
        for (at, entry) in all.iter().enumerate() {
            if matches!(entry.record, Record::Resolved { .. }) {
                cuts.extend([at, at + 1]);
            }
        }
        for cut in cuts {
            let later = condense_delta(&rules, &all[cut..]);
            let resumed = reduce_log(&rules, all[..cut].iter().chain(later.iter()));
            assert_eq!(full, resumed, "{name}: catching up from {cut} differs");
            // The client ends where the log ends, also when the log stops at an answer.
            for end in [cut + 1, all.len()] {
                let part = &all[cut..end.min(all.len())];
                assert_eq!(
                    condense_delta(&rules, part).last().map(|entry| entry.seq),
                    part.last().map(|entry| entry.seq),
                    "{name}: the rest from {cut} to {end} ends below its last entry"
                );
            }
        }
    }
}

#[test]
fn every_update_parses_with_the_official_acp_types() {
    for (name, transcript) in transcripts() {
        for (_, update) in transcript.updates() {
            let kind = update["sessionUpdate"].as_str().unwrap_or_default();
            let typed: acp::SessionUpdate = serde_json::from_value(update.clone())
                .unwrap_or_else(|error| panic!("{name}: `{kind}` does not parse: {error}"));
            let back = serde_json::to_value(&typed).expect("serialises");
            assert_eq!(
                back["sessionUpdate"], update["sessionUpdate"],
                "{name}: `{kind}` changed kind when parsed"
            );
        }
    }
}
