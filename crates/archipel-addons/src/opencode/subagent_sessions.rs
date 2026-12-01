//! `opencode.subagent-sessions`: a subagent's work is shown in a session of its own.
//!
//! OpenCode starts a subagent with its `subagent` tool, which returns at once: the subagent
//! works in the background, often after the turn that started it has ended, and the agent
//! answers once it is done. Its adapter says the tool call and nothing else of the subagent,
//! unless the client asks for more with `_meta["opencode/child-session-updates"]` in
//! `initialize`. It then says the subagent's whole session as notifications of its own,
//! `opencode/session/child_update`: whether it runs, and each of its updates, in ACP v1's
//! shape.
//!
//! This addon asks for those, and turns them into what ACP has for a subagent: a
//! `subagent_update` in the parent with the subagent's state, the task as a message from the
//! parent, and the subagent's updates in its own session, in v2's shape. The parent's
//! `subagent` tool call is dropped once it has said which session it started; one that fails
//! is shown as the tool call it is.
//!
//! The flag is added to every agent's greeting that is not known to be another harness: while
//! `initialize` passes, the adapter has not said its name yet. Under `_meta`, the key is
//! ignored by any adapter that does not know it.

use super::is_opencode;
use crate::by_session::BySession;
use archipel_addon_api::{
    Addon, Agent, AgentNotification, Cx, Info, Keep, Kind, RemovedSession, Request, Update, Verdict,
};
use serde_json::{Map, Value, json};
use std::collections::HashMap;

/// The method of OpenCode's notifications about a subagent.
pub const CHILD_UPDATE: &str = "opencode/session/child_update";
/// The key in the client's `_meta` that asks for them.
pub const FLAG: &str = "opencode/child-session-updates";

/// A subagent this addon has announced.
struct Child {
    /// The session that started it.
    parent: String,
    running: bool,
}

#[derive(Default)]
pub struct SubagentSessions {
    /// The subagents announced, by their own session id.
    children: BySession<Child>,
    /// The `subagent` tool calls of each session that have not said yet which subagent they
    /// started, by tool call id: what the agent asked for.
    calls: BySession<HashMap<String, Value>>,
}

impl SubagentSessions {
    /// Says that `child` of `parent` runs or is over, to both sessions.
    fn say_state(cx: &mut Cx<'_>, parent: &str, child: &str, stop: Option<&str>) {
        let state = match stop {
            None => json!({"state": "running", "background": []}),
            Some(stop) => json!({"state": "idle", "stopReason": stop, "background": []}),
        };
        cx.append(
            parent,
            json!({"sessionUpdate": "subagent_update", "sessionId": child, "state": state}),
        );
        let mut own = state;
        own["sessionUpdate"] = json!("state_update");
        cx.append(child, own);
    }

    /// Announces `child`, started by `parent`, unless it is known. `title` is what OpenCode
    /// calls it, which is the description the agent gave the tool.
    fn announce(
        &mut self,
        cx: &mut Cx<'_>,
        agent: &Agent<'_>,
        parent: &str,
        child: &str,
        title: &str,
    ) {
        if self.children.get(child).is_some() {
            return;
        }
        // The tool call that started it, found by that description: it says what kind of
        // agent the subagent is.
        let kind = self
            .calls
            .get(parent)
            .and_then(|calls| calls.values().find(|input| input["description"] == title))
            .and_then(|input| input["agent"].as_str())
            .unwrap_or_default()
            .to_owned();
        self.children.insert(
            agent,
            child,
            Child {
                parent: parent.to_owned(),
                running: true,
            },
        );
        cx.append(
            parent,
            json!({"sessionUpdate": "subagent_update", "sessionId": child, "title": title,
                   "description": kind, "state": {"state": "running", "background": []}}),
        );
        cx.append(
            child,
            json!({"sessionUpdate": "state_update", "state": "running", "background": []}),
        );
    }

    /// Marks `child` as running or over, and says so when that changes.
    fn set_running(&mut self, cx: &mut Cx<'_>, child: &str, stop: Option<&str>) {
        let Some(known) = self.children.get_mut(child) else {
            return;
        };
        if known.running == stop.is_none() {
            return;
        }
        known.running = stop.is_none();
        let parent = known.parent.clone();
        Self::say_state(cx, &parent, child, stop);
    }

    /// The parent's `subagent` tool call. Returns what to do with the update.
    fn tool_call(&mut self, cx: &mut Cx<'_>, update: &mut Update<'_>) -> Keep {
        let parent = update.session_id;
        let body = &mut *update.update;
        let Some(call) = body["toolCallId"].as_str().map(str::to_owned) else {
            return Keep::Yes;
        };
        let known = self
            .calls
            .get(parent)
            .is_some_and(|calls| calls.contains_key(&call));
        if !known && body["name"] != "subagent" {
            return Keep::Yes;
        }
        let calls = self.calls.entry(&update.agent, parent);
        let input = calls.entry(call.clone()).or_insert_with(|| json!({}));
        if body["rawInput"]
            .as_object()
            .is_some_and(|raw| !raw.is_empty())
        {
            *input = body["rawInput"].clone();
        }
        match body["status"].as_str() {
            Some("completed") => {
                let input = calls.remove(&call).unwrap_or_default();
                let Some(child) = body
                    .pointer("/rawOutput/metadata/sessionID")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                else {
                    // Done, but with no subagent to show for it: shown as it is.
                    body["name"] = json!("subagent");
                    body["rawInput"] = input;
                    return Keep::Yes;
                };
                let title = input["description"].as_str().unwrap_or_default();
                self.announce(cx, &update.agent, parent, &child, title);
                // The task is a message from the parent to the subagent, seen from both, as
                // Claude's adapter says it.
                let task = json!({"sessionUpdate": "session_message", "messageId": call,
                                  "senderSessionId": parent, "recipientSessionId": child,
                                  "content": [{"type": "text",
                                               "text": input["prompt"].as_str().unwrap_or_default()}]});
                for (session, view) in [
                    (parent, "recipientMessageId"),
                    (child.as_str(), "senderMessageId"),
                ] {
                    let mut message = task.clone();
                    message[view] = json!(call);
                    cx.append(session, message);
                }
                Keep::No
            }
            Some("failed") => {
                // No subagent: the tool call as it is, with what the agent asked for.
                let input = calls.remove(&call).unwrap_or_default();
                body["name"] = json!("subagent");
                body["rawInput"] = input;
                Keep::Yes
            }
            _ => Keep::No,
        }
    }
}

/// One of the subagent's updates, as OpenCode says it (ACP v1, marked as the subagent's), in
/// v2's shape. `title` is the subagent's, which OpenCode puts before each tool call's.
fn translated(update: &Value, title: &str) -> Value {
    let mut update = update.clone();
    if let Some(meta) = update.get_mut("_meta").and_then(Value::as_object_mut) {
        meta.remove("opencode/child-session");
        if meta.is_empty() {
            update.as_object_mut().map(|object| object.remove("_meta"));
        }
    }
    let kind = update["sessionUpdate"].as_str().unwrap_or_default();
    if kind == "tool_call" || kind == "tool_call_update" {
        update["sessionUpdate"] = json!("tool_call_update");
        let prefix = format!("{title}: ");
        if let Some(own) = update["title"]
            .as_str()
            .and_then(|full| full.strip_prefix(&prefix))
        {
            update["title"] = json!(own);
        }
        if let Some(content) = update.get_mut("content").and_then(Value::as_array_mut) {
            for block in content {
                if block["type"] == "diff" && block.get("changes").is_none() {
                    *block = diff(block);
                }
            }
        }
    }
    update
}

/// A v1 diff (old and new text) as a v2 diff, as the v1 translation makes it. OpenCode gives
/// whole paths.
fn diff(block: &Value) -> Value {
    let path = block["path"].as_str().unwrap_or_default();
    let old = block.get("oldText").and_then(Value::as_str);
    let new = block["newText"].as_str().unwrap_or_default();
    let (from, new_file) = match old {
        Some(_) => (path, ""),
        None => ("/dev/null", "new file mode 100644\n"),
    };
    let patch = similar::TextDiff::from_lines(old.unwrap_or_default(), new)
        .unified_diff()
        .header(from, path)
        .to_string();
    json!({
        "type": "diff",
        "changes": [{"operation": if old.is_some() { "modify" } else { "add" },
                     "path": path, "fileType": "text"}],
        "patch": {"format": "git_patch",
                  "text": format!("diff --git {path} {path}\n{new_file}{patch}")},
    })
}

impl Addon for SubagentSessions {
    fn info(&self) -> Info {
        Info {
            id: "opencode.subagent-sessions",
            kind: Kind::Fix,
            summary: "Shows each subagent OpenCode starts as a subagent with its task, its \
                      state and its own session, not as a tool call.",
            because: "OpenCode's adapter announces no subagent session: it says the `subagent` \
                      tool call, and the subagent's work only in notifications of its own \
                      (`opencode/session/child_update`, in ACP v1's shape) when asked for them \
                      (opencode 2.4.3, November 2026).",
            until: "The adapter announces subagents as ACP sessions.",
            scenario: Some("subagent.shown"),
        }
    }

    /// OpenCode, and any agent whose adapter has not said its name yet: the greeting is
    /// where the subagents' updates are asked for.
    fn applies(&self, agent: &Agent<'_>) -> bool {
        is_opencode(agent) || (agent.harness.is_none() && agent.adapter.is_none())
    }

    fn request(&mut self, _cx: &mut Cx<'_>, request: &mut Request<'_>) -> Verdict {
        if request.method == "initialize"
            && let Some(params) = request.params.as_object_mut()
        {
            let capabilities = params.entry("capabilities").or_insert_with(|| json!({}));
            if let Some(capabilities) = capabilities.as_object_mut() {
                let meta = capabilities
                    .entry("_meta")
                    .or_insert_with(|| Value::Object(Map::new()));
                if let Some(meta) = meta.as_object_mut() {
                    meta.insert(FLAG.to_owned(), json!(true));
                }
            }
        }
        Verdict::Pass
    }

    fn update(&mut self, cx: &mut Cx<'_>, update: &mut Update<'_>) -> Keep {
        if !is_opencode(&update.agent) || update.update["sessionUpdate"] != "tool_call_update" {
            return Keep::Yes;
        }
        self.tool_call(cx, update)
    }

    fn agent_notification(
        &mut self,
        cx: &mut Cx<'_>,
        notification: &mut AgentNotification<'_>,
    ) -> Keep {
        if notification.method != CHILD_UPDATE {
            return Keep::Yes;
        }
        let params = &*notification.params;
        let (Some(child), Some(parent)) = (
            params["childSessionId"].as_str(),
            params["parentSessionId"].as_str(),
        ) else {
            return Keep::No;
        };
        let title = params["title"].as_str().unwrap_or_default();
        self.announce(cx, &notification.agent, parent, child, title);
        match (params["type"].as_str(), params["status"].as_str()) {
            (Some("status"), Some("created" | "running")) => self.set_running(cx, child, None),
            (Some("status"), Some("completed")) => self.set_running(cx, child, Some("end_turn")),
            (Some("status"), Some(_)) => self.set_running(cx, child, Some("cancelled")),
            (Some("update"), _) => {
                // Work means it runs, also after it was done once and was sent more.
                self.set_running(cx, child, None);
                cx.append(child, translated(&params["update"], title));
            }
            _ => {}
        }
        Keep::No
    }

    /// The daemon ends the turn of a stopped adapter itself; its subagents stopped with it.
    fn stopped(&mut self, cx: &mut Cx<'_>, agent: &Agent<'_>, _why: &str) {
        for (child, known) in self.children.stopped(agent) {
            if known.running {
                Self::say_state(cx, &known.parent, &child, Some("cancelled"));
            }
        }
        self.calls.stopped(agent);
    }

    /// The daemon no longer has the session: nothing is kept of it, nor of its subagents.
    fn session_removed(&mut self, _cx: &mut Cx<'_>, session: &RemovedSession<'_>) {
        for id in crate::by_session::ids_of(session) {
            self.children.remove(id);
            self.calls.remove(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{opencode, other_opencode};
    use super::*;
    use crate::testing::{NoLog, agent, frames, removed, update_of};
    use archipel_addon_api::{Effect, Origin};

    fn cx(log: &NoLog) -> Cx<'_> {
        Cx::new(log, 1)
    }

    /// What OpenCode says of a subagent, as its adapter sends it.
    fn child_update(child: &str, parent: &str, body: Value) -> Value {
        let mut params = json!({"rootSessionId": parent, "childSessionId": child,
                                "parentSessionId": parent, "depth": 1, "title": "Read the name"});
        for (key, value) in body.as_object().unwrap() {
            params[key] = value.clone();
        }
        params
    }

    fn notify(
        addon: &mut SubagentSessions,
        cx: &mut Cx<'_>,
        agent: Agent<'static>,
        mut params: Value,
    ) -> Keep {
        addon.agent_notification(
            cx,
            &mut AgentNotification {
                id: 1,
                agent,
                from: Origin::Adapter,
                method: CHILD_UPDATE,
                params: &mut params,
            },
        )
    }

    fn appended(cx: &Cx<'_>) -> Vec<(String, Value)> {
        cx.effects()
            .iter()
            .map(|effect| match effect {
                Effect::Append { session_id, update } => (session_id.clone(), update.clone()),
                other => panic!("{other:?}"),
            })
            .collect()
    }

    #[test]
    fn the_greeting_asks_for_the_subagents_updates() {
        let mut addon = SubagentSessions::default();
        let log = NoLog;
        let mut cx = cx(&log);
        let mut params =
            json!({"protocolVersion": 2, "capabilities": {"elicitation": {"form": {}}}});
        let verdict = addon.request(
            &mut cx,
            &mut Request {
                id: 1,
                agent: agent("a", None, None),
                from: Origin::Daemon,
                method: "initialize",
                params: &mut params,
            },
        );
        assert_eq!(verdict, Verdict::Pass);
        assert_eq!(params["capabilities"]["_meta"][FLAG], json!(true));
        assert_eq!(params["capabilities"]["elicitation"], json!({"form": {}}));
        // Every agent not known to be another harness is greeted so; others are not.
        assert!(addon.applies(&agent("a", None, None)));
        assert!(addon.applies(&opencode()));
        assert!(!addon.applies(&agent("a", Some("claude"), None)));
        assert!(!addon.applies(&agent("a", None, Some("@agentclientprotocol/codex-acp"))));
    }

    #[test]
    fn a_subagent_is_announced_with_its_task_and_its_work_goes_to_its_session() {
        let mut addon = SubagentSessions::default();
        let log = NoLog;
        let mut cx = cx(&log);
        let input = json!({"agent": "general", "description": "Read the name", "prompt": "Read package.json"});
        // The tool call, until it says which session it started, is not shown.
        for mut body in [
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "c1", "name": "subagent", "status": "pending", "rawInput": {}}),
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "c1", "status": "in_progress", "rawInput": input}),
        ] {
            let keep = addon.update(&mut cx, &mut update_of(opencode(), 1, "p", &mut body));
            assert_eq!(keep, Keep::No);
        }
        // The subagent is said to exist: announced, with the kind of agent the call asked for.
        let keep = notify(
            &mut addon,
            &mut cx,
            opencode(),
            child_update("c", "p", json!({"type": "status", "status": "created"})),
        );
        assert_eq!(keep, Keep::No);
        let said = appended(&cx);
        assert_eq!(said[0].0, "p");
        assert_eq!(said[0].1["sessionUpdate"], json!("subagent_update"));
        assert_eq!(said[0].1["sessionId"], json!("c"));
        assert_eq!(said[0].1["title"], json!("Read the name"));
        assert_eq!(said[0].1["description"], json!("general"));
        assert_eq!(said[0].1["state"]["state"], json!("running"));
        assert_eq!(
            said[1],
            (
                "c".to_owned(),
                json!({"sessionUpdate": "state_update", "state": "running", "background": []})
            )
        );
        assert_eq!(said.len(), 2, "running is not said twice");
        notify(
            &mut addon,
            &mut cx,
            opencode(),
            child_update("c", "p", json!({"type": "status", "status": "running"})),
        );
        assert_eq!(appended(&cx).len(), 2);

        // The call completes with the subagent's id: the task, seen from both, and no call.
        let mut done = json!({"sessionUpdate": "tool_call_update", "toolCallId": "c1", "status": "completed",
                              "rawOutput": {"metadata": {"sessionID": "c", "status": "running"}}});
        assert_eq!(
            addon.update(&mut cx, &mut update_of(opencode(), 2, "p", &mut done)),
            Keep::No
        );
        let said = appended(&cx);
        let tasks: Vec<_> = said[2..].iter().collect();
        assert_eq!(tasks.len(), 2);
        for (session, message) in &tasks {
            assert_eq!(message["sessionUpdate"], json!("session_message"));
            assert_eq!(message["content"][0]["text"], json!("Read package.json"));
            assert_eq!(message["senderSessionId"], json!("p"), "{session}");
            assert_eq!(message["recipientSessionId"], json!("c"));
        }
        assert_eq!(tasks[0].1["recipientMessageId"], json!("c1"));
        assert_eq!(tasks[1].1["senderMessageId"], json!("c1"));

        // Its work, in v2's shape, in its own session, with its own titles.
        let work = json!({"type": "update", "update": {
            "sessionUpdate": "tool_call", "toolCallId": "c:t1", "title": "Read the name: read", "kind": "read",
            "status": "pending", "_meta": {"opencode/child-session": {"id": "c", "parentID": "p", "depth": 1}}}});
        notify(
            &mut addon,
            &mut cx,
            opencode(),
            child_update("c", "p", work),
        );
        let (session, update) = appended(&cx).pop().unwrap();
        assert_eq!(session, "c");
        assert_eq!(
            update,
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "c:t1", "title": "read", "kind": "read", "status": "pending"})
        );
        let edit = json!({"type": "update", "update": {
            "sessionUpdate": "tool_call_update", "toolCallId": "c:t2", "status": "completed",
            "content": [{"type": "diff", "path": "/w/a.txt", "oldText": "a\n", "newText": "b\n"}]}});
        notify(
            &mut addon,
            &mut cx,
            opencode(),
            child_update("c", "p", edit),
        );
        let (_, update) = appended(&cx).pop().unwrap();
        let patch = update["content"][0]["patch"]["text"].as_str().unwrap();
        assert!(patch.contains("-a\n+b\n"), "{patch}");
        assert_eq!(
            update["content"][0]["changes"][0]["operation"],
            json!("modify")
        );
        let words = json!({"type": "update", "update": {"sessionUpdate": "agent_message_chunk", "messageId": "m", "content": {"type": "text", "text": "acp-probe"}}});
        notify(
            &mut addon,
            &mut cx,
            opencode(),
            child_update("c", "p", words),
        );
        assert_eq!(
            appended(&cx).pop().unwrap().1["content"]["text"],
            json!("acp-probe")
        );

        // Done, in both sessions; then sent more, it runs again.
        let before = appended(&cx).len();
        notify(
            &mut addon,
            &mut cx,
            opencode(),
            child_update("c", "p", json!({"type": "status", "status": "completed"})),
        );
        let said = appended(&cx);
        assert_eq!(
            said[before].1["state"],
            json!({"state": "idle", "stopReason": "end_turn", "background": []})
        );
        assert_eq!(said[before + 1].1["stopReason"], json!("end_turn"));
        notify(
            &mut addon,
            &mut cx,
            opencode(),
            child_update("c", "p", json!({"type": "status", "status": "running"})),
        );
        assert_eq!(appended(&cx).pop().unwrap().1["state"], json!("running"));
        notify(
            &mut addon,
            &mut cx,
            opencode(),
            child_update("c", "p", json!({"type": "status", "status": "interrupted"})),
        );
        assert_eq!(
            appended(&cx).pop().unwrap().1["stopReason"],
            json!("cancelled")
        );
    }

    #[test]
    fn a_call_that_starts_no_subagent_is_shown_as_a_tool_call() {
        let mut addon = SubagentSessions::default();
        let log = NoLog;
        let mut cx = cx(&log);
        let mut first = json!({"sessionUpdate": "tool_call_update", "toolCallId": "c1", "name": "subagent", "status": "in_progress", "rawInput": {"description": "d"}});
        addon.update(&mut cx, &mut update_of(opencode(), 1, "p", &mut first));
        let mut failed = json!({"sessionUpdate": "tool_call_update", "toolCallId": "c1", "status": "failed", "rawInput": {}});
        assert_eq!(
            addon.update(&mut cx, &mut update_of(opencode(), 2, "p", &mut failed)),
            Keep::Yes
        );
        assert_eq!(failed["name"], json!("subagent"));
        assert_eq!(failed["rawInput"], json!({"description": "d"}));
        let mut first = json!({"sessionUpdate": "tool_call_update", "toolCallId": "c2", "name": "subagent", "status": "pending"});
        addon.update(&mut cx, &mut update_of(opencode(), 3, "p", &mut first));
        let mut odd = json!({"sessionUpdate": "tool_call_update", "toolCallId": "c2", "status": "completed", "rawOutput": {}});
        assert_eq!(
            addon.update(&mut cx, &mut update_of(opencode(), 4, "p", &mut odd)),
            Keep::Yes
        );
        assert!(cx.effects().is_empty());
        // Other tool calls, and other harnesses' notifications, are left alone.
        let mut other = json!({"sessionUpdate": "tool_call_update", "toolCallId": "c3", "name": "read", "status": "pending"});
        assert_eq!(
            addon.update(&mut cx, &mut update_of(opencode(), 5, "p", &mut other)),
            Keep::Yes
        );
        let mut params = json!({});
        let keep = addon.agent_notification(
            &mut cx,
            &mut AgentNotification {
                id: 6,
                agent: opencode(),
                from: Origin::Adapter,
                method: "auth/status_update",
                params: &mut params,
            },
        );
        assert_eq!(keep, Keep::Yes);
    }

    #[test]
    fn a_stopped_adapter_takes_its_own_subagents_only() {
        let mut addon = SubagentSessions::default();
        let log = NoLog;
        let mut cx = cx(&log);
        let created = json!({"type": "status", "status": "created"});
        notify(
            &mut addon,
            &mut cx,
            opencode(),
            child_update("c", "p", created.clone()),
        );
        notify(
            &mut addon,
            &mut cx,
            other_opencode(),
            child_update("d", "q", created.clone()),
        );
        notify(
            &mut addon,
            &mut cx,
            opencode(),
            child_update("e", "p", created),
        );
        notify(
            &mut addon,
            &mut cx,
            opencode(),
            child_update("e", "p", json!({"type": "status", "status": "completed"})),
        );
        let before = appended(&cx).len();
        addon.stopped(&mut cx, &opencode(), "gone");
        let ended: Vec<_> = appended(&cx).split_off(before);
        assert_eq!(ended.len(), 2, "only c, which still ran: {ended:?}");
        assert_eq!(ended[0].0, "p");
        assert_eq!(ended[0].1["sessionId"], json!("c"));
        assert_eq!(ended[1].1["stopReason"], json!("cancelled"));
        // The other agent's subagent is still known; a removed session is forgotten.
        assert!(addon.children.get("d").is_some());
        addon.session_removed(&mut cx, &removed(other_opencode(), "q", &["d".to_owned()]));
        assert!(addon.children.get("d").is_none());
    }

    /// The recorded session, played through the addon: the subagent is announced once, the
    /// tool call goes, and everything the subagent said is in its session.
    #[test]
    fn the_recorded_subagent_is_a_session_of_its_own() {
        let mut addon = SubagentSessions::default();
        let log = NoLog;
        let mut cx = cx(&log);
        let mut shown = Vec::new();
        for frame in frames("opencode-v2", "subagent") {
            let message = &frame["m"];
            if frame["dir"] != "in" {
                continue;
            }
            if message["method"] == "session/update" {
                let session = message["params"]["sessionId"].as_str().unwrap().to_owned();
                let mut body = message["params"]["update"].clone();
                if addon.update(&mut cx, &mut update_of(opencode(), 1, &session, &mut body))
                    == Keep::Yes
                {
                    shown.push(body);
                }
            } else if message["method"] == CHILD_UPDATE {
                let keep = notify(&mut addon, &mut cx, opencode(), message["params"].clone());
                assert_eq!(keep, Keep::No);
            }
        }
        assert!(
            !shown.iter().any(|update| update["title"] == "subagent"),
            "the tool call is gone"
        );
        let said = appended(&cx);
        let announced: Vec<_> = said
            .iter()
            .filter(|(_, update)| {
                update["sessionUpdate"] == "subagent_update" && update.get("title").is_some()
            })
            .collect();
        assert_eq!(announced.len(), 1, "{said:?}");
        let child = announced[0].1["sessionId"].as_str().unwrap();
        let in_child: Vec<&Value> = said
            .iter()
            .filter(|(session, _)| session == child)
            .map(|(_, update)| update)
            .collect();
        assert!(
            in_child
                .iter()
                .any(|update| update["sessionUpdate"] == "session_message"),
            "the task"
        );
        assert!(
            in_child
                .iter()
                .any(|update| update["sessionUpdate"] == "tool_call_update"),
            "its read"
        );
        assert!(
            in_child
                .iter()
                .any(|update| update["content"]["text"] == "acp-probe"),
            "its answer"
        );
        assert_eq!(in_child.last().unwrap()["stopReason"], json!("end_turn"));
        for update in in_child {
            assert_ne!(update["sessionUpdate"], "tool_call", "v2's shape");
            assert!(update.pointer("/_meta/opencode~1child-session").is_none());
        }
    }
}
