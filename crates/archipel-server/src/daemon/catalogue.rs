//! The session list.
//!
//! This owns `_archipel/sessions/list`: the daemon's own sessions and those each harness
//! reports ([`HarnessSession`]), put in one order and cut into pages ([`ListJob`]). It also
//! owns the summary of a session that every app is told when it changes.

use super::{
    Daemon,
    adapters::{Call, Started},
    sessions::Holder,
    text,
};
use crate::wire;
use archipel_core::store::{SessionRecord, rfc3339};
use archipel_schema::ext::{self, Scope};
use serde_json::{Value, json};
use std::{cmp::Reverse, collections::HashSet};

/// A session only the harness knows, as its adapter listed it.
#[derive(Clone)]
pub(super) struct HarnessSession {
    pub(super) agent: String,
    pub(super) cwd: String,
    pub(super) title: Option<String>,
}

pub(super) struct ListJob {
    client: u64,
    id: Value,
    sessions: Vec<ext::SessionSummary>,
    /// The sessions in the daemon's log when the list was asked for, whatever the filter.
    logged: HashSet<String>,
    /// The sessions the harnesses reported so far.
    reported: HashSet<String>,
    /// Adapters that have not finished answering.
    waiting: usize,
    cwd: Option<String>,
    limit: Option<usize>,
    /// The last session of the previous page: its time and its id.
    after: Option<(Option<String>, String)>,
}

impl Daemon {
    /// A session of the log as the session list shows it. Whether another process has it
    /// open costs a look outside the daemon, so a list asks only for the sessions it returns
    /// ([`Daemon::finish_list`]) and passes `false` here.
    fn summary(&self, record: &SessionRecord, look_elsewhere: bool) -> ext::SessionSummary {
        ext::SessionSummary {
            live: self
                .sessions
                .get(&record.session_id)
                .is_some_and(|session| session.live),
            logged: true,
            open_elsewhere: look_elsewhere
                && self
                    .elsewhere(&record.agent_id, &record.session_id)
                    .is_some(),
            updated_at: Some(rfc3339(record.updated_at)),
            session_id: record.session_id.clone(),
            agent_id: record.agent_id.clone(),
            title: record.title.clone(),
            cwd: record.cwd.clone(),
            state: record.state.clone(),
            head_seq: record.head_seq,
        }
    }

    /// Tells every connected app that a session appeared or that its summary changed.
    pub(super) fn announce(&mut self, root: &str) {
        let Some(session) = self.sessions.get(root) else {
            return;
        };
        if self.clients.is_empty() {
            return;
        }
        let summary = self.summary(&session.record, true);
        let message = wire::notification(
            ext::NOTIFICATION_SESSIONS_UPDATED,
            json!({ "session": summary }),
        );
        let clients: Vec<u64> = self.clients.keys().copied().collect();
        for client in clients {
            self.send(client, message.clone());
        }
    }

    /// Lists the daemon's sessions and, unless asked not to, those each harness reports.
    pub(super) fn list_sessions(&mut self, client: u64, id: &Value, message: &Value) {
        let params = message.get("params").cloned().unwrap_or_else(|| json!({}));
        let Ok(request) = serde_json::from_value::<ext::ListSessionsRequest>(params) else {
            return self.refuse(client, id, wire::INVALID_PARAMS, "unexpected params");
        };
        // A cursor is `<updatedAt>|<sessionId>` of the last session of the previous page.
        let after = match request
            .cursor
            .as_deref()
            .map(|cursor| cursor.split_once('|'))
        {
            None => None,
            Some(Some((at, session))) if !session.is_empty() => Some((
                Some(at.to_owned()).filter(|at| !at.is_empty()),
                session.to_owned(),
            )),
            Some(_) => return self.refuse(client, id, wire::INVALID_PARAMS, "unknown cursor"),
        };
        if request.limit == Some(0) {
            return self.refuse(client, id, wire::INVALID_PARAMS, "limit must be 1 or more");
        }
        // A session the last daemon left half loaded is not listed as the daemon's. Which
        // those are has to be known first.
        if self.marks_unread
            && let Err(error) = self.drop_half_loaded()
        {
            return self.refuse_unstored(client, id, &error);
        }
        let records = match self.store.sessions() {
            Ok(mut records) => {
                // The copy of one that was set aside is not a session of the log.
                records.retain(|record| !self.aside.contains(&record.session_id));
                records
            }
            Err(error) => {
                return self.refuse_unstored(client, id, &error);
            }
        };
        let wanted = |agent: &str, cwd: &str| {
            request.agent_id.as_deref().is_none_or(|only| only == agent)
                && request.cwd.as_deref().is_none_or(|only| only == cwd)
        };
        let sessions: Vec<ext::SessionSummary> = records
            .iter()
            .filter(|record| wanted(&record.agent_id, &record.cwd))
            .map(|record| self.summary(record, false))
            .collect();
        // Ask every agent that can be reached. One that cannot start is left out, and so is
        // one that stops before it has answered. They are all started at once, so the list
        // waits for the slowest of them and not for one after the other. An app that only
        // reads starts none: it gets the sessions of the agents that run.
        let may_start = self.scope(client) >= Scope::Interact;
        let (mut ready, mut starting) = (Vec::new(), Vec::new());
        if !request.logged_only {
            let agents: Vec<String> = self
                .agents
                .keys()
                .filter(|agent| {
                    request
                        .agent_id
                        .as_deref()
                        .is_none_or(|only| only == *agent)
                })
                .cloned()
                .collect();
            for agent in agents {
                if !may_start && !self.is_running(&agent) {
                    continue;
                }
                match self.start(&agent) {
                    Started::Ready => ready.push(agent),
                    Started::Starting => starting.push(agent),
                    Started::No(_) => {}
                }
            }
        }
        let job = self.next_list;
        self.next_list += 1;
        self.lists.insert(
            job,
            ListJob {
                client,
                id: id.clone(),
                sessions,
                logged: records
                    .into_iter()
                    .map(|record| record.session_id)
                    .collect(),
                reported: HashSet::new(),
                waiting: ready.len() + starting.len(),
                cwd: request.cwd.clone(),
                limit: request.limit.map(|limit| limit as usize),
                after,
            },
        );
        if ready.is_empty() && starting.is_empty() {
            return self.finish_list(job);
        }
        for agent in starting {
            let adapter = self
                .agents
                .get_mut(&agent)
                .and_then(|agent| agent.running.as_mut());
            match adapter {
                Some(adapter) if adapter.initialized.is_none() => adapter.listing.push(job),
                // Starting another agent ran addon code, which may have changed this one.
                _ => self.ask_for_sessions(job, &agent, None),
            }
        }
        for agent in ready {
            self.ask_for_sessions(job, &agent, None);
        }
    }

    pub(super) fn ask_for_sessions(&mut self, job: u64, agent: &str, cursor: Option<&str>) {
        let Some(list) = self.lists.get(&job) else {
            return;
        };
        let mut params = json!({});
        if let Some(cwd) = &list.cwd {
            params["cwd"] = cwd.as_str().into();
        }
        if let Some(cursor) = cursor {
            params["cursor"] = cursor.into();
        }
        let call = Call::List {
            job,
            agent: agent.to_owned(),
        };
        self.call(agent, call, "session/list", params);
    }

    /// One adapter answered (or failed) a list request.
    pub(super) fn sessions_listed(&mut self, job: u64, agent: &str, response: &Value) {
        // Taken out while it is filled: whose an id is asks the rest of the daemon.
        let Some(mut list) = self.lists.remove(&job) else {
            return;
        };
        let found = response
            .pointer("/result/sessions")
            .and_then(Value::as_array);
        for session in found.into_iter().flatten() {
            let (Some(session_id), Some(cwd)) =
                (text(session, "/sessionId"), text(session, "/cwd"))
            else {
                continue;
            };
            if list.logged.contains(session_id) {
                continue; // already in the log
            }
            // The list has read which ids the store has, so the store is not asked again.
            let held = self
                .holder_in_memory(session_id)
                .or_else(|| self.holder_listed(session_id));
            match held {
                None if self.aside.contains(session_id) => continue, // whose it is is not known
                None => {}
                Some(Holder::Session {
                    agent: owner,
                    logged: false,
                }) if owner == agent => {}
                // Another agent listed the id first. An app that opens it gets that agent's
                // session, which is the one it was shown: this one cannot be reached by
                // its id, and is not shown as if it could.
                Some(Holder::Session {
                    agent: owner,
                    logged: false,
                }) => {
                    tracing::debug!(
                        session = %session_id,
                        agent = %agent,
                        owner = %owner,
                        "a session a harness listed was left out: another agent listed a session of its id first"
                    );
                    continue;
                }
                Some(_) => continue, // already in the log, or a subagent's session
            }
            if !list.reported.insert(session_id.to_owned()) {
                continue; // already reported
            }
            let title = text(session, "/title").map(str::to_owned);
            self.harness.insert(
                session_id.to_owned(),
                HarnessSession {
                    agent: agent.to_owned(),
                    cwd: cwd.to_owned(),
                    title: title.clone(),
                },
            );
            list.sessions.push(ext::SessionSummary {
                session_id: session_id.to_owned(),
                agent_id: agent.to_owned(),
                title,
                cwd: cwd.to_owned(),
                live: false,
                logged: false,
                open_elsewhere: false, // looked up for the sessions that are returned
                state: None,
                head_seq: 0,
                updated_at: text(session, "/updatedAt").map(str::to_owned),
            });
        }
        let more = text(response, "/result/nextCursor");
        if more.is_none() {
            list.waiting = list.waiting.saturating_sub(1);
        }
        let done = list.waiting == 0;
        self.lists.insert(job, list);
        if let Some(cursor) = more {
            return self.ask_for_sessions(job, agent, Some(cursor));
        }
        if done {
            self.finish_list(job);
        }
    }

    fn finish_list(&mut self, job: u64) {
        let Some(mut list) = self.lists.remove(&job) else {
            return;
        };
        // Newest first, and by id among equals, so that a cursor names one place in the order.
        // The times are compared as times: a harness may write them with another offset or
        // precision than the daemon does. One without a time comes last.
        let place =
            |at: Option<&str>, session: &str| (Reverse(at.and_then(instant)), session.to_owned());
        list.sessions
            .sort_by_cached_key(|s| place(s.updated_at.as_deref(), &s.session_id));
        if let Some((at, session)) = &list.after {
            let cursor = place(at.as_deref(), session);
            list.sessions
                .retain(|s| place(s.updated_at.as_deref(), &s.session_id) > cursor);
        }
        let mut response = json!({});
        if let Some(limit) = list.limit
            && list.sessions.len() > limit
        {
            list.sessions.truncate(limit);
            let last = &list.sessions[limit - 1];
            let at = last.updated_at.as_deref().unwrap_or_default();
            response["nextCursor"] = format!("{at}|{}", last.session_id).into();
        }
        for session in &mut list.sessions {
            session.open_elsewhere = self
                .elsewhere(&session.agent_id, &session.session_id)
                .is_some();
        }
        response["sessions"] = json!(list.sessions);
        self.reply(list.client, &list.id, response);
    }
}

/// An RFC 3339 time as milliseconds since the Unix epoch, whatever its offset and however
/// many digits its seconds have. `None` for anything else.
fn instant(time: &str) -> Option<i64> {
    let bytes = time.as_bytes();
    let shaped = bytes.len() >= 19
        && bytes[..19].is_ascii()
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && matches!(bytes[10], b'T' | b't' | b' ')
        && bytes[13] == b':'
        && bytes[16] == b':';
    if !shaped {
        return None;
    }
    let number = |from: usize, to: usize| time.get(from..to)?.parse::<u32>().ok().map(i64::from);
    let (year, month, day) = (number(0, 4)?, number(5, 7)?, number(8, 10)?);
    let (hour, minute, second) = (number(11, 13)?, number(14, 16)?, number(17, 19)?);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let mut rest = &time[19..];
    let mut millis = 0;
    if let Some(fraction) = rest.strip_prefix('.') {
        let digits = fraction.bytes().take_while(u8::is_ascii_digit).count();
        millis = format!("{:0<3}", fraction.get(..digits.min(3))?)
            .parse::<i64>()
            .ok()?;
        rest = &fraction[digits..];
    }
    let offset = match rest {
        "" | "Z" | "z" => 0,
        _ => {
            let sign = match rest.as_bytes()[0] {
                b'+' => 1,
                b'-' => -1,
                _ => return None,
            };
            let hours = rest.get(1..3)?.parse::<i64>().ok()?;
            let minutes = rest.get(4..6)?.parse::<i64>().ok()?;
            if rest.len() != 6 || rest.as_bytes()[3] != b':' {
                return None;
            }
            sign * (hours * 60 + minutes)
        }
    };
    // Days since the epoch of a date in the Gregorian calendar.
    let year = if month <= 2 { year - 1 } else { year };
    let (era, of_era) = (year.div_euclid(400), year.rem_euclid(400));
    let of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let days = era * 146_097 + of_era * 365 + of_era / 4 - of_era / 100 + of_year - 719_468;
    let seconds = days * 86_400 + hour * 3600 + minute * 60 + second - offset * 60;
    Some(seconds * 1000 + millis)
}

#[cfg(test)]
mod tests {
    use super::instant;

    #[test]
    fn a_time_is_read_whatever_its_offset_and_precision() {
        assert_eq!(instant("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(instant("2026-11-28T10:20:30.123Z"), Some(1_795_861_230_123));
        // The same moment, written five ways.
        for same in [
            "2026-11-28T10:20:30Z",
            "2026-11-28T10:20:30.000000Z",
            "2026-11-28T12:20:30+02:00",
            "2026-11-28T04:50:30.0-05:30",
            "2026-11-28 10:20:30",
        ] {
            assert_eq!(instant(same), Some(1_795_861_230_000), "{same}");
        }
        assert_eq!(instant("2024-02-29T00:00:00Z"), Some(1_709_164_800_000));
        assert_eq!(instant("2026-11-28T10:20:30.5Z"), Some(1_795_861_230_500));
        for not_a_time in [
            "",
            "yesterday",
            "2026-11-28",
            "2026-13-01T00:00:00Z",
            "2026-11-28T10:20:30+2",
            "2026-11-28T10:20:30é",
        ] {
            assert_eq!(instant(not_a_time), None, "{not_a_time}");
        }
    }
}
