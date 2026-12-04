//! The session log: every event gets a sequence number, and a client catches up from one.

use crate::{json, state};
use archipel_schema::rules::{Action, RuleSet, StateRule};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{borrow::Cow, collections::HashMap};

/// What one log entry holds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum Record {
    /// The body of a `session/update`, as sent on the wire.
    Update { update: Value },
    /// A request from the agent that waits for the user: an approval or a question.
    Request {
        /// The id the daemon gave the request. Stable across clients and reconnects.
        request_id: String,
        method: String,
        params: Value,
        /// Never stored. [`condense`] sets it when the answer is later in the same run.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outcome: Option<Value>,
        /// Never stored. Set with `outcome`: who answered, as the answer's entry says.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resolved_by: Option<String>,
    },
    /// The answer to an earlier request.
    Resolved {
        request_id: String,
        method: String,
        outcome: Value,
        /// A label for the client that answered, when known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resolved_by: Option<String>,
    },
}

/// The most text one merged update holds, in bytes: 8 MiB.
///
/// A replay's message has to pass the same reader as the live ones, which refuses a message
/// above 64 MiB. Chunks that each passed could otherwise add up to an update that does not,
/// and a client attaching from the same position would be sent it again every time. Written
/// as JSON a byte of text takes six at the worst (a control character), so a merged update
/// stays under 48 MiB. Chunks beyond the limit start another update, which gives the same
/// state. A single chunk above the limit is passed as it came.
pub const MERGE_LIMIT: usize = 8 * 1024 * 1024;
const _: () = assert!(MERGE_LIMIT * 6 < 64 * 1024 * 1024);

/// One numbered entry of a session's log.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LogEntry {
    /// Position in the log, starting at 1, without gaps.
    pub seq: u64,
    /// The session the entry belongs to. A subagent's child session has its own id.
    pub session_id: String,
    pub record: Record,
    /// When the entry was stored, in milliseconds since the Unix epoch. 0 when the store
    /// does not say.
    #[serde(default)]
    pub at: u64,
    /// Never stored. [`condense`] sets it on an entry that stands for several: when the last
    /// chunk folded into it was stored, or when the request it holds was answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<u64>,
}

impl LogEntry {
    /// The update body, when the entry is an update.
    #[must_use]
    pub fn update(&self) -> Option<&Value> {
        match &self.record {
            Record::Update { update } => Some(update),
            _ => None,
        }
    }
}

/// Shortens a whole log for a replay from its start.
///
/// - Neighbouring chunks of the same item become one update, of at most [`MERGE_LIMIT`]
///   bytes of text.
/// - A request whose answer is in the run carries the answer and who gave it, and the
///   answer's entry is dropped.
///
/// Applying the result gives the same state as applying the input. A merged update keeps the
/// sequence number of its last part. A request that carries its answer keeps its own number,
/// so the number of a dropped answer is not in the result: when the log ends with an answer,
/// the result ends below the log's head. A replay therefore ends with a marker that carries
/// the head (`replay_complete`). For the entries after a position a client already has, where
/// nothing marks the end, use [`condense_delta`].
///
/// The work grows with the size of the input, not with its square: a chunk is added to the
/// end of the merged update, which is never copied or decoded again.
#[must_use]
pub fn condense(rules: &RuleSet, entries: &[LogEntry]) -> Vec<LogEntry> {
    condensed(rules, entries, false, MERGE_LIMIT)
}

/// Shortens the entries after a position for a client that has everything up to it.
///
/// Like [`condense`], except that an answer's entry stays: the result ends with the number of
/// the input's last entry, which is what a client waits for and attaches from the next time.
/// The request still carries the answer, so that no client takes it for one it can answer;
/// applying the answer a second time changes nothing.
///
/// Giving the request the answer's number instead would be wrong: a client that got the
/// request and then lost its connection would attach again from after the answer, and never
/// get what the log has between the two.
#[must_use]
pub fn condense_delta(rules: &RuleSet, entries: &[LogEntry]) -> Vec<LogEntry> {
    condensed(rules, entries, true, MERGE_LIMIT)
}

fn condensed(
    rules: &RuleSet,
    entries: &[LogEntry],
    keep_answers: bool,
    limit: usize,
) -> Vec<LogEntry> {
    let mut condensed: Vec<LogEntry> = Vec::with_capacity(entries.len());
    let mut requests: HashMap<&str, usize> = HashMap::new();
    // Whether the last entry already holds merged chunks.
    let mut merged = false;
    for entry in entries {
        match &entry.record {
            Record::Update { update } => {
                if let Some(previous) = condensed.last_mut()
                    && let Some(rule) = chunk_rule(rules, update)
                    && merge_chunk(previous, entry, update, &rule, merged, limit)
                {
                    merged = true;
                    continue;
                }
            }
            Record::Request { request_id, .. } => {
                requests.insert(request_id, condensed.len());
            }
            Record::Resolved {
                request_id,
                outcome: answer,
                resolved_by: by,
                ..
            } => {
                if let Some(&position) = requests.get(request_id.as_str())
                    && let Record::Request {
                        outcome,
                        resolved_by,
                        ..
                    } = &mut condensed[position].record
                {
                    *outcome = Some(answer.clone());
                    resolved_by.clone_from(by);
                    if entry.at > 0 {
                        condensed[position].until = Some(entry.at);
                    }
                    if !keep_answers {
                        continue;
                    }
                }
            }
        }
        condensed.push(entry.clone());
        merged = false;
    }
    condensed
}

/// The rule of an update that only appends to one item: one of the schema's, or the one an
/// extension's update carries for itself.
fn chunk_rule<'a>(rules: &'a RuleSet, update: &Value) -> Option<Cow<'a, StateRule>> {
    let kind = update.get("sessionUpdate")?.as_str()?;
    let rule = match rules.updates.get(kind) {
        Some(known) => match known.session.as_slice() {
            [rule] => Cow::Borrowed(rule),
            _ => return None,
        },
        None => Cow::Owned(state::own_rule(kind, update)?),
    };
    (rule.action == Action::Append
        && rule.id.is_some()
        && rule.field.is_some()
        && rule.value.is_some())
    .then_some(rule)
}

/// Folds `next` into `previous` when both are chunks of the same item. Returns whether it did.
///
/// `merged` says that `previous` already holds merged chunks, and so is known to be sound.
/// Nothing is folded when the two texts together are longer than `limit` bytes.
fn merge_chunk(
    previous: &mut LogEntry,
    next: &LogEntry,
    new: &Value,
    rule: &StateRule,
    merged: bool,
    limit: usize,
) -> bool {
    if previous.session_id != next.session_id {
        return false;
    }
    let Record::Update { update: old } = &mut previous.record else {
        return false;
    };
    let (Some(id_path), Some(value_path)) = (rule.id.as_deref(), rule.value.as_deref()) else {
        return false;
    };
    let same_item = old.get("sessionUpdate") == new.get("sessionUpdate")
        && json::get(old, id_path).is_some()
        && json::get(old, id_path) == json::get(new, id_path)
        // An extension's chunks merge only when they say the same about themselves.
        && old.pointer("/_meta/archipel/state") == new.pointer("/_meta/archipel/state");
    if !same_item {
        return false;
    }
    let (Some(old_value), Some(new_value)) =
        (json::get_mut(old, value_path), json::get(new, value_path))
    else {
        return false;
    };
    match (old_value, new_value) {
        (Value::String(old), Value::String(new)) => {
            if old.len().saturating_add(new.len()) > limit {
                return false;
            }
            let base64 = state::is_base64(rule);
            // Base64 text is joined as bytes. Text that is not base64 is left for the
            // reducer, which knows what to make of it: such chunks stay apart.
            if base64
                && (state::base64_bytes(new).is_none()
                    || (!merged && state::base64_bytes(old).is_none()))
            {
                return false;
            }
            state::push_text(old, new, base64);
        }
        (old, new) => {
            let Some(new_text) = state::text_of(new) else {
                return false;
            };
            if state::text_of(old).is_none() {
                return false;
            }
            let Some(Value::String(old_text)) = old.get_mut("text") else {
                return false;
            };
            if old_text.len().saturating_add(new_text.len()) > limit {
                return false;
            }
            old_text.push_str(new_text);
        }
    }
    previous.seq = next.seq;
    if next.at > 0 {
        previous.until = Some(next.until.unwrap_or(next.at));
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn chunk(seq: u64, session: &str, id: &str, text: &str) -> LogEntry {
        LogEntry {
            seq,
            session_id: session.to_owned(),
            record: Record::Update {
                update: json!({"sessionUpdate": "agent_message_chunk", "messageId": id, "content": {"type": "text", "text": text}}),
            },
            at: 0,
            until: None,
        }
    }

    #[test]
    fn condense_merges_only_neighbouring_chunks_of_the_same_item_and_session() {
        let entries = vec![
            chunk(1, "s", "m1", "Hel"),
            chunk(2, "s", "m1", "lo"),
            chunk(3, "s", "m2", "x"),
            chunk(4, "child", "m2", "y"),
            LogEntry {
                seq: 5,
                session_id: "s".into(),
                record: Record::Update {
                    update: json!({"sessionUpdate": "state_update", "state": "idle"}),
                },
                at: 0,
                until: None,
            },
        ];
        let condensed = condense(&RuleSet::pinned(), &entries);
        assert_eq!(
            condensed.iter().map(|e| e.seq).collect::<Vec<_>>(),
            vec![2, 3, 4, 5]
        );
        assert_eq!(
            condensed[0].update().unwrap()["content"]["text"],
            json!("Hello")
        );
    }

    #[test]
    fn a_condensed_entry_says_when_its_first_and_its_last_part_were_stored() {
        let at = |mut entry: LogEntry, at| {
            entry.at = at;
            entry
        };
        let request = LogEntry {
            seq: 4,
            session_id: "s".into(),
            record: Record::Request {
                request_id: "a".into(),
                method: "session/request_permission".into(),
                params: json!({"sessionId": "s"}),
                outcome: None,
                resolved_by: None,
            },
            at: 400,
            until: None,
        };
        let answer = LogEntry {
            seq: 5,
            session_id: "s".into(),
            record: Record::Resolved {
                request_id: "a".into(),
                method: "session/request_permission".into(),
                outcome: json!({"outcome": {"outcome": "cancelled"}}),
                resolved_by: None,
            },
            at: 900,
            until: None,
        };
        let entries = vec![
            at(chunk(1, "s", "m1", "Hel"), 100),
            at(chunk(2, "s", "m1", "lo"), 150),
            at(chunk(3, "s", "m1", "!"), 250),
            request,
            answer,
            at(chunk(6, "s", "m2", "alone"), 950),
        ];
        let times = |entries: Vec<LogEntry>| -> Vec<(u64, u64, Option<u64>)> {
            let times = |entry: &LogEntry| (entry.seq, entry.at, entry.until);
            entries.iter().map(times).collect()
        };
        assert_eq!(
            times(condense(&RuleSet::pinned(), &entries)),
            // The message: from its first chunk to its last. The request: from when it was
            // asked to when it was answered. What stands for itself has no second time.
            vec![(3, 100, Some(250)), (4, 400, Some(900)), (6, 950, None)]
        );
        // A store that keeps no time gives none to carry.
        let untimed: Vec<LogEntry> = entries.into_iter().map(|entry| at(entry, 0)).collect();
        let condensed = condense(&RuleSet::pinned(), &untimed);
        assert!(condensed.iter().all(|entry| entry.until.is_none()));
    }

    #[test]
    fn condense_puts_the_answer_on_its_request() {
        let request = |seq, id: &str| LogEntry {
            seq,
            session_id: "s".into(),
            record: Record::Request {
                request_id: id.into(),
                method: "session/request_permission".into(),
                params: json!({"sessionId": "s"}),
                outcome: None,
                resolved_by: None,
            },
            at: 0,
            until: None,
        };
        let entries = vec![
            request(1, "a"),
            request(2, "b"),
            LogEntry {
                seq: 3,
                session_id: "s".into(),
                record: Record::Resolved {
                    request_id: "a".into(),
                    method: "session/request_permission".into(),
                    outcome: json!({"outcome": {"outcome": "cancelled"}}),
                    resolved_by: Some("phone".into()),
                },
                at: 0,
                until: None,
            },
        ];
        let condensed = condense(&RuleSet::pinned(), &entries);
        assert_eq!(condensed.len(), 2);
        assert!(
            matches!(
                &condensed[0].record,
                Record::Request {
                    outcome: Some(_),
                    resolved_by: Some(by),
                    ..
                } if by == "phone"
            ),
            "answered request carries its answer and who gave it"
        );
        assert!(
            matches!(&condensed[1].record, Record::Request { outcome: None, .. }),
            "unanswered request stays pending"
        );
        // An answer whose request is not in the run is kept.
        assert_eq!(condense(&RuleSet::pinned(), &entries[2..]).len(), 1);
    }

    /// A client waits for the head it was told, and attaches from the last number it got.
    #[test]
    fn a_condensed_delta_ends_with_the_number_of_its_last_entry() {
        let rules = RuleSet::pinned();
        let entries = vec![
            chunk(1, "s", "m1", "Hel"),
            LogEntry {
                seq: 2,
                session_id: "s".into(),
                record: Record::Request {
                    request_id: "a".into(),
                    method: "session/request_permission".into(),
                    params: json!({"sessionId": "s"}),
                    outcome: None,
                    resolved_by: None,
                },
                at: 0,
                until: None,
            },
            chunk(3, "s", "m1", "lo"),
            LogEntry {
                seq: 4,
                session_id: "s".into(),
                record: Record::Resolved {
                    request_id: "a".into(),
                    method: "session/request_permission".into(),
                    outcome: json!({"outcome": {"outcome": "cancelled"}}),
                    resolved_by: None,
                },
                at: 0,
                until: None,
            },
        ];
        for from in 0..entries.len() {
            let delta = condense_delta(&rules, &entries[from..]);
            assert_eq!(delta.last().map(|entry| entry.seq), Some(4), "from {from}");
            assert!(delta.windows(2).all(|pair| pair[0].seq < pair[1].seq));
        }
        let delta = condense_delta(&rules, &entries);
        assert!(
            matches!(
                &delta[1].record,
                Record::Request {
                    outcome: Some(_),
                    ..
                }
            ),
            "the request is not one a client could answer"
        );
        // A replay drops the answer's entry, and with it the log's last number.
        let replay = condense(&rules, &entries);
        assert_eq!(replay.last().map(|entry| entry.seq), Some(3));
    }

    fn update(seq: u64, update: Value) -> LogEntry {
        LogEntry {
            seq,
            session_id: "s".to_owned(),
            record: Record::Update { update },
            at: 0,
            until: None,
        }
    }

    /// The state a client ends with after these entries.
    fn state_of(entries: &[LogEntry]) -> state::SessionState {
        let mut state = state::SessionState::default();
        for entry in entries {
            state
                .apply_update(&RuleSet::pinned(), entry.update().expect("an update"))
                .expect("applies");
        }
        state
    }

    #[test]
    fn condense_merges_the_chunks_of_an_extension_by_the_rule_they_carry() {
        let note = |seq, id: &str, action: &str, field: Option<&str>, text: &str| {
            let mut rule = json!({"action": action, "id": "noteId", "value": "text"});
            if let Some(field) = field {
                rule["field"] = json!(field);
            }
            update(
                seq,
                json!({"sessionUpdate": "x.demo.note", "noteId": id, "text": text, "_meta": {"archipel": {"state": rule}}}),
            )
        };
        let entries = vec![
            note(1, "n1", "append", Some("body"), "Hel"),
            note(2, "n1", "append", Some("body"), "lo"),
            // Another item, another field, and another action: none of them joins the first.
            note(3, "n2", "append", Some("body"), "x"),
            note(4, "n2", "append", Some("title"), "y"),
            note(5, "n2", "replace", Some("title"), "z"),
            note(6, "n2", "replace", Some("title"), "!"),
            // An append without a field replaces, so two of them are not one longer text.
            note(7, "n3", "append", None, "a"),
            note(8, "n3", "append", None, "b"),
        ];
        let condensed = condense(&RuleSet::pinned(), &entries);
        assert_eq!(
            condensed.iter().map(|e| e.seq).collect::<Vec<_>>(),
            vec![2, 3, 4, 5, 6, 7, 8]
        );
        assert_eq!(condensed[0].update().unwrap()["text"], json!("Hello"));
        assert_eq!(state_of(&condensed), state_of(&entries));
    }

    #[test]
    fn condense_joins_terminal_output_as_bytes_and_leaves_what_is_not_base64_apart() {
        let chunk = |seq, data: &str| {
            update(
                seq,
                json!({"sessionUpdate": "terminal_output_chunk", "terminalId": "t", "data": data}),
            )
        };
        // "ab" and "cd", each padded: joined as text they would not be base64.
        let entries = vec![chunk(1, "YWI="), chunk(2, "Y2Q="), chunk(3, "ZWY=")];
        let condensed = condense(&RuleSet::pinned(), &entries);
        assert_eq!(condensed.len(), 1);
        assert_eq!(condensed[0].update().unwrap()["data"], json!("YWJjZGVm"));

        for entries in [
            vec![chunk(1, "YWI="), chunk(2, "not base64"), chunk(3, "Y2Q=")],
            vec![chunk(1, "ab!d"), chunk(2, "Y2Q="), chunk(3, "ZWY=")],
            vec![chunk(1, "YWI="), chunk(2, "Y2Q="), chunk(3, "é")],
        ] {
            let condensed = condense(&RuleSet::pinned(), &entries);
            assert_eq!(state_of(&condensed), state_of(&entries));
        }
    }

    /// 8 MiB of terminal output and as much message text, in 4 KiB chunks. Copying what is
    /// already merged for every chunk takes minutes; the limit is far above what it takes now.
    #[test]
    fn condensing_long_output_costs_what_it_weighs() {
        const CHUNKS: u64 = 2048;
        let data = {
            use base64::Engine as _;
            // 4096 characters of base64, so that the whole is one update's worth.
            base64::engine::general_purpose::STANDARD.encode(vec![b'x'; 3072])
        };
        let text = "y".repeat(4096);
        let mut entries = Vec::new();
        for seq in 1..=CHUNKS {
            entries.push(update(
                seq,
                json!({"sessionUpdate": "terminal_output_chunk", "terminalId": "t", "data": data}),
            ));
        }
        for seq in 1..=CHUNKS {
            entries.push(chunk(CHUNKS + seq, "s", "m1", &text));
        }
        let started = std::time::Instant::now();
        let condensed = condense(&RuleSet::pinned(), &entries);
        let taken = started.elapsed();
        assert_eq!(
            condensed.iter().map(|e| e.seq).collect::<Vec<_>>(),
            vec![CHUNKS, 2 * CHUNKS]
        );
        assert_eq!(
            condensed[1].update().unwrap()["content"]["text"]
                .as_str()
                .map(str::len),
            Some(4096 * CHUNKS as usize)
        );
        assert!(
            taken < std::time::Duration::from_secs(20),
            "condensing {} chunks took {taken:?}",
            2 * CHUNKS
        );
    }
    /// Chunks that add up to more than the limit become several updates, each within it,
    /// with the numbers of their last parts, and the same state.
    #[test]
    fn a_merged_update_stays_within_the_limit() {
        let output = |seq, data: &str| {
            update(
                seq,
                json!({"sessionUpdate": "terminal_output_chunk", "terminalId": "t", "data": data}),
            )
        };
        let text = |seq, text: &str| {
            let mut entry = chunk(seq, "s", "m", text);
            entry.seq = seq;
            entry
        };
        // Four bytes of base64 each, then four of text each.
        let entries = vec![
            output(1, "YWJj"),
            output(2, "ZGVm"),
            output(3, "Z2hp"),
            output(4, "amts"),
            output(5, "bW5v"),
            text(6, "abcd"),
            text(7, "efgh"),
            text(8, "ijkl"),
        ];
        for keep_answers in [false, true] {
            let condensed = condensed(&RuleSet::pinned(), &entries, keep_answers, 8);
            assert_eq!(
                condensed.iter().map(|e| e.seq).collect::<Vec<_>>(),
                vec![2, 4, 5, 7, 8]
            );
            assert_eq!(condensed[0].update().unwrap()["data"], json!("YWJjZGVm"));
            assert_eq!(
                condensed[3].update().unwrap()["content"]["text"],
                json!("abcdefgh")
            );
            assert_eq!(state_of(&condensed), state_of(&entries));
        }
        // A chunk above the limit by itself is passed as it came.
        let condensed = condensed(&RuleSet::pinned(), &entries[..2], false, 2);
        assert_eq!(condensed, entries[..2]);
    }
}
