//! `antigravity.allow-commands`: honors Antigravity's command allow rules and adds a
//! session-wide "Always allow" option to command approvals.
//!
//! Antigravity's ACP server ignores `permissions.allow` command rules in
//! `~/.gemini/antigravity-cli/settings.json` when running in `default` or `accept-edits` mode,
//! and only sends `allow` (`allow_once`) and `deny` (`reject_once`) on
//! `session/request_permission`. So even commands the user explicitly allowed (like `ls`) or
//! already approved in the same session (like `node`) ask again every time.
//!
//! This addon:
//! - Auto-approves `run_command` requests whose command segments all match `permissions.allow`
//!   in Antigravity's `settings.json` (respecting `Deny > Ask > Allow` precedence) or a prefix
//!   the user approved with "Always allow" earlier in the session.
//! - Adds a session-scoped `allow_always` option to clean `run_command` approval prompts when
//!   the adapter did not offer one, remembers its command prefix(es) when chosen, and sends
//!   the adapter's own `allow_once` option back.
//!
//! Commands with redirection, subshells or backgrounding are never auto-approved by prefix
//! rules and always go to the user.
//!
//! The adapter says `requires_action` just before it asks. For a command this addon is about
//! to approve, that state is kept back: nobody is waited for, and an app that tells the user
//! when a session needs them would do so for every approved command. It is said after all
//! when the request does go to the user.

use super::is_antigravity;
use crate::by_session::{BySession, ids_of};
use archipel_addon_api::{
    Addon, Agent, AgentRequest, Answer, Cx, Flow, Info, Keep, Kind, Outcome, RemovedSession,
    Update, Verdict,
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    time::SystemTime,
};

/// The synthetic `optionId` this addon adds when the adapter offers no `allow_always` option.
const ALWAYS_OPTION: &str = "archipel:allow-always";

/// Programs whose first non-flag argument is a subcommand, so "Always allow" scopes to
/// `<program> <subcommand>` (e.g. `git status`, `cargo test`) rather than the whole binary.
const SUBCOMMAND_PROGRAMS: &[&str] = &[
    "agy",
    "brew",
    "cargo",
    "docker",
    "gh",
    "git",
    "go",
    "kubectl",
    "npm",
    "pnpm",
    "swift",
    "tmux",
    "xcodebuild",
    "yarn",
];

/// What a pending command approval needs when the user answers it.
struct Pending {
    agent: String,
    session: String,
    /// The adapter's `allow_once` option id (usually `"allow"`).
    allow_once: String,
    /// Command prefixes to remember for this session if the user chooses [`ALWAYS_OPTION`].
    prefixes: Vec<String>,
}

/// Where a session stands between a command waiting for approval and the request for it.
enum Quiet {
    /// A command this addon would approve is pending: the `requires_action` that follows
    /// is kept back.
    Expected,
    /// The adapter's `requires_action`, kept back until the request says who answers it.
    Kept(Value),
}

/// Command permission lists read from Antigravity's `settings.json`, cached by file mtime.
#[derive(Default)]
struct Rules {
    allow: Vec<String>,
    ask: Vec<String>,
    deny: Vec<String>,
}

struct SettingsCache {
    path: Option<PathBuf>,
    mtime: Option<SystemTime>,
    rules: Rules,
}

impl SettingsCache {
    fn new(path: Option<PathBuf>) -> Self {
        Self {
            path,
            mtime: None,
            rules: Rules::default(),
        }
    }

    fn default_path() -> Option<PathBuf> {
        std::env::var_os("HOME")
            .filter(|home| !home.is_empty())
            .map(|home| PathBuf::from(home).join(".gemini/antigravity-cli/settings.json"))
    }

    fn rules(&mut self) -> &Rules {
        let Some(path) = &self.path else {
            return &self.rules;
        };
        let mtime = std::fs::metadata(path)
            .ok()
            .and_then(|meta| meta.modified().ok());
        if mtime != self.mtime {
            self.mtime = mtime;
            self.rules = std::fs::read_to_string(path)
                .ok()
                .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                .map(|json| parse_rules(&json))
                .unwrap_or_default();
        }
        &self.rules
    }
}

pub struct AllowCommands {
    /// Approved command prefixes per session, learned from "Always allow".
    allowed: BySession<HashSet<String>>,
    /// In-flight permission requests where this addon injected [`ALWAYS_OPTION`].
    pending: HashMap<u64, Pending>,
    /// Sessions whose `requires_action` is, or is about to be, kept back.
    quiet: BySession<Quiet>,
    settings: SettingsCache,
}

impl Default for AllowCommands {
    fn default() -> Self {
        Self::with_settings_path(SettingsCache::default_path())
    }
}

impl AllowCommands {
    /// With a specific Antigravity `settings.json` path (or `None` to ignore disk settings).
    #[must_use]
    pub fn with_settings_path(path: Option<PathBuf>) -> Self {
        Self {
            allowed: BySession::default(),
            pending: HashMap::new(),
            quiet: BySession::default(),
            settings: SettingsCache::new(path),
        }
    }

    fn is_allowed(&mut self, session: &str, segments: &[String]) -> bool {
        let rules = self.settings.rules();
        // Precedence: Deny > Ask > Allow. Any protected subcommand blocks auto-approval.
        if segments.iter().any(|segment| {
            rules.deny.iter().any(|rule| matches_rule(segment, rule))
                || rules.ask.iter().any(|rule| matches_rule(segment, rule))
        }) {
            return false;
        }
        let session_rules = self.allowed.get(session);
        segments.iter().all(|segment| {
            rules.allow.iter().any(|rule| matches_rule(segment, rule))
                || session_rules
                    .is_some_and(|set| set.iter().any(|rule| matches_rule(segment, rule)))
        })
    }
}

impl AllowCommands {
    /// What to do with a request for approval: answer it, add "Always allow" to it, or
    /// leave it as it is.
    fn approve(&mut self, request: &mut AgentRequest<'_>) -> Verdict {
        if request.method != "session/request_permission" {
            return Verdict::Pass;
        }
        let Some(command) = command_of(request.params) else {
            return Verdict::Pass;
        };
        let Some(session) = request.params["sessionId"].as_str().map(str::to_owned) else {
            return Verdict::Pass;
        };
        let Some((allow_idx, allow_once)) = allow_once_option(request.params) else {
            return Verdict::Pass;
        };
        let Some(segments) = safe_segments(&command) else {
            return Verdict::Pass;
        };
        if self.is_allowed(&session, &segments) {
            return Verdict::Answer(json!({
                "outcome": {"outcome": "selected", "optionId": allow_once}
            }));
        }
        // If the adapter already offers `allow_always`, leave its options alone.
        if has_allow_always(request.params) {
            return Verdict::Pass;
        }
        let prefixes = prefixes_of(&segments);
        if prefixes.is_empty() {
            return Verdict::Pass;
        }
        // If any segment is explicitly denied or forced to ask, do not offer "Always allow".
        let rules = self.settings.rules();
        if segments.iter().any(|segment| {
            rules.deny.iter().any(|rule| matches_rule(segment, rule))
                || rules.ask.iter().any(|rule| matches_rule(segment, rule))
        }) {
            return Verdict::Pass;
        }
        let label = prefixes
            .iter()
            .map(|prefix| format!("`{prefix}`"))
            .collect::<Vec<_>>()
            .join(", ");
        if let Some(options) = request.params["options"].as_array_mut() {
            options.insert(
                allow_idx + 1,
                json!({
                    "optionId": ALWAYS_OPTION,
                    "name": format!("Always allow {label}"),
                    "kind": "allow_always",
                }),
            );
            self.pending.insert(
                request.id,
                Pending {
                    agent: request.agent.id.to_owned(),
                    session,
                    allow_once,
                    prefixes,
                },
            );
        }
        Verdict::Pass
    }
}

impl Addon for AllowCommands {
    fn info(&self) -> Info {
        Info {
            id: "antigravity.allow-commands",
            kind: Kind::Fix,
            summary: "Honors Antigravity's command allow rules and offers a session-wide \
                      \"Always allow\" option on command approvals.",
            because: "Antigravity's ACP server ignores ~/.gemini/antigravity-cli/settings.json \
                      command allow rules in default and accept-edits modes, and only sends \
                      allow_once / reject_once (agy 1.5.25, December 2026).",
            until: "The adapter honors command allow rules and offers an allow_always option.",
            scenario: Some("approval.answered"),
        }
    }

    fn applies(&self, agent: &Agent<'_>) -> bool {
        is_antigravity(agent)
    }

    /// Keeps back the `requires_action` that the adapter says between a pending command this
    /// addon would approve and its request for approval.
    fn update(&mut self, _cx: &mut Cx<'_>, update: &mut Update<'_>) -> Keep {
        let body = &*update.update;
        if body["sessionUpdate"] == "state_update" {
            let expected = matches!(self.quiet.remove(update.session_id), Some(Quiet::Expected));
            if expected && body["state"] == "requires_action" {
                let kept = Quiet::Kept(body.clone());
                self.quiet.insert(&update.agent, update.session_id, kept);
                return Keep::No;
            }
        } else if body["status"] == "pending"
            && let Some(command) = command_of_call(body)
            && let Some(segments) = safe_segments(&command)
            && self.is_allowed(update.session_id, &segments)
        {
            self.quiet
                .insert(&update.agent, update.session_id, Quiet::Expected);
        }
        Keep::Yes
    }

    fn agent_request(&mut self, cx: &mut Cx<'_>, request: &mut AgentRequest<'_>) -> Verdict {
        let verdict = self.approve(request);
        // A request that goes to the user after all: the session does wait for them.
        if let Some(session) = request.params["sessionId"].as_str()
            && let Some(Quiet::Kept(state)) = self.quiet.remove(session)
            && !matches!(verdict, Verdict::Answer(_))
        {
            cx.append(session, state);
        }
        verdict
    }

    fn answer(&mut self, _cx: &mut Cx<'_>, answer: &mut Answer<'_>) -> Flow {
        let Some(pending) = self.pending.remove(&answer.id) else {
            return Flow::Pass;
        };
        let Outcome::Result(result) = answer.outcome else {
            return Flow::Pass;
        };
        let selected =
            result.pointer("/outcome/outcome").and_then(Value::as_str) == Some("selected");
        let always =
            result.pointer("/outcome/optionId").and_then(Value::as_str) == Some(ALWAYS_OPTION);
        if selected && always {
            let allowed = self.allowed.entry(&answer.agent, &pending.session);
            for prefix in pending.prefixes {
                allowed.insert(prefix);
            }
            if let Some(outcome) = result.get_mut("outcome").and_then(Value::as_object_mut) {
                outcome.insert("optionId".to_owned(), json!(pending.allow_once));
            }
        }
        Flow::Pass
    }

    fn stopped(&mut self, _cx: &mut Cx<'_>, agent: &Agent<'_>, _reason: &str) {
        self.allowed.stopped(agent);
        self.quiet.stopped(agent);
        self.pending.retain(|_, pending| pending.agent != agent.id);
    }

    fn session_removed(&mut self, _cx: &mut Cx<'_>, removed: &RemovedSession<'_>) {
        let ids: HashSet<&str> = ids_of(removed).collect();
        for id in &ids {
            self.allowed.remove(id);
            self.quiet.remove(id);
        }
        self.pending
            .retain(|_, pending| !ids.contains(pending.session.as_str()));
    }
}

/// The command line of a `run_command` tool-call approval, in ACP v2's `subject` shape.
fn command_of(params: &Value) -> Option<String> {
    command_of_call(params.pointer("/subject/toolCall")?)
}

/// The command line of a `run_command` tool call, as a request or an update carries it.
fn command_of_call(call: &Value) -> Option<String> {
    if call["name"].as_str() != Some("run_command") {
        return None;
    }
    call.pointer("/rawInput/CommandLine")
        .or_else(|| call.pointer("/args/CommandLine"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|command| !command.is_empty())
        .map(str::to_owned)
}

/// The index and `optionId` of the adapter's first `allow_once` option.
fn allow_once_option(params: &Value) -> Option<(usize, String)> {
    params["options"]
        .as_array()?
        .iter()
        .enumerate()
        .find_map(|(index, option)| {
            (option["kind"].as_str() == Some("allow_once"))
                .then(|| option["optionId"].as_str().map(|id| (index, id.to_owned())))
                .flatten()
        })
}

fn has_allow_always(params: &Value) -> bool {
    params["options"].as_array().is_some_and(|options| {
        options
            .iter()
            .any(|option| option["kind"].as_str() == Some("allow_always"))
    })
}

/// Reads `command(...)` rules from `permissions.{allow,ask,deny}` in `settings.json`.
fn parse_rules(settings: &Value) -> Rules {
    let extract = |key: &str| -> Vec<String> {
        settings
            .pointer(&format!("/permissions/{key}"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter_map(|entry| entry.strip_prefix("command(")?.strip_suffix(')'))
            .map(str::trim)
            .filter(|rule| !rule.is_empty())
            .map(str::to_owned)
            .collect()
    };
    Rules {
        allow: extract("allow"),
        ask: extract("ask"),
        deny: extract("deny"),
    }
}

/// Splits a shell command into segments on `&&`, `||`, `;`, `|` (outside quotes).
/// Returns `None` if the command contains redirection (`>`, `<`), command substitution
/// (`$(`, `` ` ``), newlines, or backgrounding (`&`), so unsafe constructs always prompt.
fn safe_segments(command: &str) -> Option<Vec<String>> {
    if command.contains('\n') || command.contains('\r') {
        return None;
    }
    let bytes = command.as_bytes();
    let mut segments = Vec::new();
    let mut start = 0usize;
    let mut quote: Option<u8> = None;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) => {
                if b == b'\\' && q == b'"' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                // Command substitution still runs inside double quotes.
                if q == b'"' && (b == b'`' || (b == b'$' && bytes.get(i + 1) == Some(&b'('))) {
                    return None;
                }
                if b == q {
                    quote = None;
                }
                i += 1;
            }
            None => match b {
                b'\\' => {
                    i += 2;
                }
                b'\'' | b'"' => {
                    quote = Some(b);
                    i += 1;
                }
                b'`' | b'>' | b'<' => return None,
                b'$' if bytes.get(i + 1) == Some(&b'(') => return None,
                b'(' | b')' => return None,
                b';' => {
                    push_segment(&mut segments, &command[start..i])?;
                    start = i + 1;
                    i += 1;
                }
                b'|' => {
                    let step = if bytes.get(i + 1) == Some(&b'|') {
                        2
                    } else {
                        1
                    };
                    push_segment(&mut segments, &command[start..i])?;
                    start = i + step;
                    i += step;
                }
                b'&' => {
                    if bytes.get(i + 1) != Some(&b'&') {
                        // Single `&` backgrounds a command.
                        return None;
                    }
                    push_segment(&mut segments, &command[start..i])?;
                    start = i + 2;
                    i += 2;
                }
                _ => i += 1,
            },
        }
    }
    if quote.is_some() {
        return None;
    }
    push_segment(&mut segments, &command[start..])?;
    (!segments.is_empty()).then_some(segments)
}

fn push_segment(segments: &mut Vec<String>, raw: &str) -> Option<()> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    segments.push(trimmed.to_owned());
    Some(())
}

/// Whether `segment` matches a `command(<rule>)` pattern on a token boundary.
fn matches_rule(segment: &str, rule: &str) -> bool {
    let rule = rule.trim();
    if rule.is_empty() {
        return false;
    }
    if rule == "*" {
        return true;
    }
    let pattern = rule.strip_suffix('*').map_or(rule, str::trim_end);
    if pattern.is_empty() {
        return true;
    }
    let Some(rest) = segment.strip_prefix(pattern) else {
        return false;
    };
    rest.is_empty() || rest.starts_with(char::is_whitespace)
}

/// Unique command prefixes for "Always allow", preserving order.
fn prefixes_of(segments: &[String]) -> Vec<String> {
    let mut prefixes = Vec::new();
    for segment in segments {
        let Some(prefix) = prefix_of(segment) else {
            return Vec::new();
        };
        if !prefixes.contains(&prefix) {
            prefixes.push(prefix);
        }
    }
    prefixes
}

/// The prefix to remember for one command segment: `<program> <subcommand>` for common
/// subcommand CLIs (like `git status`, `cargo test`), otherwise `<program>` (like `node`, `ls`).
fn prefix_of(segment: &str) -> Option<String> {
    let mut parts = segment.split_whitespace();
    let first = parts.next()?;
    // Skip leading env assignments like `FOO=bar`? Refuse so env overrides still prompt.
    if first.contains('=') || first.starts_with('-') {
        return None;
    }
    let base = first.rsplit('/').next().unwrap_or(first);
    if SUBCOMMAND_PROGRAMS.contains(&base)
        && let Some(second) = parts.next()
        && !second.starts_with('-')
        && !second.contains('=')
        && !second.starts_with('\'')
        && !second.starts_with('"')
    {
        return Some(format!("{first} {second}"));
    }
    Some(first.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::antigravity::tests::{agy, other_agy};
    use crate::testing::{NoLog, agent, frames, removed, update_of};
    use archipel_addon_api::{Effect, Origin};

    fn permission_params(session: &str, command: &str) -> Value {
        json!({
            "sessionId": session,
            "title": command,
            "subject": {
                "type": "tool_call",
                "toolCall": {
                    "toolCallId": "call_1",
                    "name": "run_command",
                    "kind": "execute",
                    "title": command,
                    "rawInput": {"CommandLine": command, "WaitMsBeforeAsync": 5000}
                }
            },
            "options": [
                {"optionId": "allow", "name": "Allow", "kind": "allow_once"},
                {"optionId": "deny", "name": "Deny", "kind": "reject_once"}
            ]
        })
    }

    fn ask(addon: &mut AllowCommands, id: u64, params: &mut Value) -> Verdict {
        let mut cx = Cx::new(&NoLog, 1);
        let mut req = AgentRequest {
            id,
            agent: agy(),
            from: Origin::Adapter,
            method: "session/request_permission",
            params,
        };
        addon.agent_request(&mut cx, &mut req)
    }

    fn reply(addon: &mut AllowCommands, id: u64, params: &Value, option: &str) -> Outcome {
        let mut cx = Cx::new(&NoLog, 1);
        let mut outcome = Outcome::Result(json!({
            "outcome": {"outcome": "selected", "optionId": option}
        }));
        let mut ans = Answer {
            id,
            agent: agy(),
            from: Origin::App {
                name: Some("Minitel"),
            },
            method: "session/request_permission",
            params,
            outcome: &mut outcome,
        };
        assert_eq!(addon.answer(&mut cx, &mut ans), Flow::Pass);
        outcome
    }

    fn temp_settings(name: &str, content: &Value) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "archipel-agy-allow-{name}-{}.json",
            std::process::id()
        ));
        std::fs::write(&path, serde_json::to_string_pretty(content).unwrap()).unwrap();
        path
    }

    #[test]
    fn settings_allow_rules_auto_approve_and_respect_deny_ask_precedence() {
        let path = temp_settings(
            "precedence",
            &json!({
                "permissions": {
                    "allow": ["command(ls)", "command(git status)", "command(git *)"],
                    "ask": ["command(git push)"],
                    "deny": ["command(git reset)"]
                }
            }),
        );
        let mut addon = AllowCommands::with_settings_path(Some(path.clone()));

        // Allowed single command and compound command of allowed segments.
        let mut params = permission_params("s1", "ls -la && git status -s");
        assert_eq!(
            ask(&mut addon, 1, &mut params),
            Verdict::Answer(json!({"outcome": {"outcome": "selected", "optionId": "allow"}}))
        );

        // Token boundary: `ls` must not match `lsof`.
        let mut params = permission_params("s1", "lsof -i");
        assert_eq!(ask(&mut addon, 2, &mut params), Verdict::Pass);
        assert_eq!(params["options"][1]["optionId"], ALWAYS_OPTION);
        assert_eq!(params["options"][1]["name"], "Always allow `lsof`");

        // `ask` overrides `allow` (`git *`), and does not inject "Always allow".
        let mut params = permission_params("s1", "git push origin main");
        assert_eq!(ask(&mut addon, 3, &mut params), Verdict::Pass);
        assert_eq!(params["options"].as_array().unwrap().len(), 2);

        // `deny` overrides `allow` (`git *`).
        let mut params = permission_params("s1", "git reset --hard");
        assert_eq!(ask(&mut addon, 4, &mut params), Verdict::Pass);
        assert_eq!(params["options"].as_array().unwrap().len(), 2);

        // Compound command containing one `ask` segment is not auto-approved.
        let mut params = permission_params("s1", "ls && git push");
        assert_eq!(ask(&mut addon, 5, &mut params), Verdict::Pass);
        assert_eq!(params["options"].as_array().unwrap().len(), 2);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn always_allow_remembers_prefix_for_the_session_and_rewrites_answer() {
        let mut addon = AllowCommands::with_settings_path(None);

        let mut first = permission_params("s1", "node scripts/check.mjs");
        assert_eq!(ask(&mut addon, 10, &mut first), Verdict::Pass);
        assert_eq!(first["options"][1]["optionId"], ALWAYS_OPTION);
        assert_eq!(first["options"][1]["name"], "Always allow `node`");
        assert_eq!(first["options"][1]["kind"], "allow_always");

        // User chooses Always allow: adapter receives its own `allow` optionId.
        let outcome = reply(&mut addon, 10, &first, ALWAYS_OPTION);
        assert_eq!(
            outcome,
            Outcome::Result(json!({"outcome": {"outcome": "selected", "optionId": "allow"}}))
        );

        // Subsequent `node` commands in the same session auto-approve.
        let mut second = permission_params("s1", "node -v");
        assert_eq!(
            ask(&mut addon, 11, &mut second),
            Verdict::Answer(json!({"outcome": {"outcome": "selected", "optionId": "allow"}}))
        );

        // Another session does not inherit s1's approval.
        let mut other_session = permission_params("s2", "node -v");
        assert_eq!(ask(&mut addon, 12, &mut other_session), Verdict::Pass);

        // Plain `allow` does not remember the prefix.
        let _ = reply(&mut addon, 12, &other_session, "allow");
        let mut third = permission_params("s2", "node -v");
        assert_eq!(ask(&mut addon, 13, &mut third), Verdict::Pass);
    }

    #[test]
    fn compound_always_allow_and_subcommand_scoping() {
        let mut addon = AllowCommands::with_settings_path(None);

        let mut params = permission_params("s1", "cd /tmp && cargo test --lib");
        assert_eq!(ask(&mut addon, 1, &mut params), Verdict::Pass);
        assert_eq!(
            params["options"][1]["name"],
            "Always allow `cd`, `cargo test`"
        );
        let _ = reply(&mut addon, 1, &params, ALWAYS_OPTION);

        let mut ok = permission_params("s1", "cargo test --all");
        assert_eq!(
            ask(&mut addon, 2, &mut ok),
            Verdict::Answer(json!({"outcome": {"outcome": "selected", "optionId": "allow"}}))
        );

        // `cargo publish` is a different subcommand and still asks.
        let mut other = permission_params("s1", "cargo publish");
        assert_eq!(ask(&mut addon, 3, &mut other), Verdict::Pass);
    }

    #[test]
    fn unsafe_shell_constructs_and_non_commands_are_left_alone() {
        let path = temp_settings(
            "unsafe",
            &json!({"permissions": {"allow": ["command(ls)", "command(printf)"]}}),
        );
        let mut addon = AllowCommands::with_settings_path(Some(path.clone()));

        // Redirection, command substitution, backgrounding never auto-approve or get Always allow.
        for cmd in [
            "printf 'hi' > out.txt",
            "ls $(whoami)",
            "ls `whoami`",
            "ls &",
            "ls\nid",
        ] {
            let mut params = permission_params("s1", cmd);
            assert_eq!(ask(&mut addon, 1, &mut params), Verdict::Pass, "{cmd}");
            assert_eq!(params["options"].as_array().unwrap().len(), 2, "{cmd}");
        }

        // Non-run_command (edit_file) is untouched.
        let mut edit = json!({
            "sessionId": "s1",
            "title": "File package.json",
            "subject": {"type": "tool_call", "toolCall": {"name": "edit_file"}},
            "options": [{"optionId": "allow", "name": "Allow", "kind": "allow_once"}]
        });
        assert_eq!(ask(&mut addon, 2, &mut edit), Verdict::Pass);
        assert_eq!(edit["options"].as_array().unwrap().len(), 1);

        // If the adapter already provides allow_always, nothing is added.
        let mut already = permission_params("s1", "node -v");
        already["options"]
            .as_array_mut()
            .unwrap()
            .push(json!({"optionId": "always", "name": "Always", "kind": "allow_always"}));
        assert_eq!(ask(&mut addon, 3, &mut already), Verdict::Pass);
        assert_eq!(already["options"].as_array().unwrap().len(), 3);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn stopped_and_removed_sessions_drop_remembered_commands_only_for_that_agent() {
        let mut addon = AllowCommands::with_settings_path(None);
        let mut p1 = permission_params("s1", "node -v");
        assert_eq!(ask(&mut addon, 1, &mut p1), Verdict::Pass);
        let _ = reply(&mut addon, 1, &p1, ALWAYS_OPTION);

        let mut p2 = permission_params("s2", "node -v");
        let mut cx = Cx::new(&NoLog, 1);
        let mut req = AgentRequest {
            id: 2,
            agent: other_agy(),
            from: Origin::Adapter,
            method: "session/request_permission",
            params: &mut p2,
        };
        assert_eq!(addon.agent_request(&mut cx, &mut req), Verdict::Pass);
        let mut outcome = Outcome::Result(json!({
            "outcome": {"outcome": "selected", "optionId": ALWAYS_OPTION}
        }));
        let mut ans = Answer {
            id: 2,
            agent: other_agy(),
            from: Origin::App { name: None },
            method: "session/request_permission",
            params: &p2,
            outcome: &mut outcome,
        };
        addon.answer(&mut cx, &mut ans);

        // Stopping `agy` clears s1 but keeps other_agy's s2.
        addon.stopped(&mut cx, &agy(), "exited");
        let mut p1_again = permission_params("s1", "node -v");
        assert_eq!(ask(&mut addon, 3, &mut p1_again), Verdict::Pass);

        let mut p2_again = permission_params("s2", "node -v");
        let mut req2 = AgentRequest {
            id: 4,
            agent: other_agy(),
            from: Origin::Adapter,
            method: "session/request_permission",
            params: &mut p2_again,
        };
        assert_eq!(
            addon.agent_request(&mut cx, &mut req2),
            Verdict::Answer(json!({"outcome": {"outcome": "selected", "optionId": "allow"}}))
        );

        // Removing s2 clears s2.
        addon.session_removed(&mut cx, &removed(other_agy(), "s2", &[]));
        let mut p2_after = permission_params("s2", "node -v");
        let mut req3 = AgentRequest {
            id: 5,
            agent: other_agy(),
            from: Origin::Adapter,
            method: "session/request_permission",
            params: &mut p2_after,
        };
        assert_eq!(addon.agent_request(&mut cx, &mut req3), Verdict::Pass);
    }

    fn pending(command: &str) -> Value {
        json!({"sessionUpdate": "tool_call_update", "toolCallId": "call_1", "name": "run_command",
               "status": "pending", "kind": "execute", "title": command,
               "rawInput": {"CommandLine": command}})
    }

    fn waits() -> Value {
        json!({"sessionUpdate": "state_update", "state": "requires_action", "background": []})
    }

    #[test]
    fn an_approved_command_never_says_that_the_session_waits_for_the_user() {
        let path = temp_settings("quiet", &json!({"permissions": {"allow": ["command(ls)"]}}));
        let mut addon = AllowCommands::with_settings_path(Some(path.clone()));
        let mut cx = Cx::new(&NoLog, 1);
        let state = |addon: &mut AllowCommands, cx: &mut Cx<'_>| {
            addon.update(cx, &mut update_of(agy(), 1, "s1", &mut waits()))
        };
        let request = |addon: &mut AllowCommands, cx: &mut Cx<'_>, params: &mut Value| {
            let mut req = AgentRequest {
                id: 1,
                agent: agy(),
                from: Origin::Adapter,
                method: "session/request_permission",
                params,
            };
            addon.agent_request(cx, &mut req)
        };

        // An allowed command: its `requires_action` is dropped, and the request is answered.
        let mut call = pending("ls -la");
        assert_eq!(
            addon.update(&mut cx, &mut update_of(agy(), 1, "s1", &mut call)),
            Keep::Yes
        );
        assert_eq!(state(&mut addon, &mut cx), Keep::No);
        let mut params = permission_params("s1", "ls -la");
        assert!(matches!(
            request(&mut addon, &mut cx, &mut params),
            Verdict::Answer(_)
        ));
        assert_eq!(cx.effects(), []);

        // A command that is not allowed: the state goes on as the adapter said it.
        let mut call = pending("node -v");
        addon.update(&mut cx, &mut update_of(agy(), 1, "s1", &mut call));
        assert_eq!(state(&mut addon, &mut cx), Keep::Yes);

        // The state was kept back and the request goes to the user after all: it is said.
        let mut call = pending("ls");
        addon.update(&mut cx, &mut update_of(agy(), 1, "s1", &mut call));
        assert_eq!(state(&mut addon, &mut cx), Keep::No);
        let mut params = permission_params("s1", "node -v");
        assert_eq!(request(&mut addon, &mut cx, &mut params), Verdict::Pass);
        assert_eq!(
            cx.effects(),
            [Effect::Append {
                session_id: "s1".to_owned(),
                update: waits(),
            }]
        );

        // Any other state after the pending command ends the wait for `requires_action`.
        let mut call = pending("ls");
        addon.update(&mut cx, &mut update_of(agy(), 1, "s1", &mut call));
        let mut running = json!({"sessionUpdate": "state_update", "state": "running"});
        assert_eq!(
            addon.update(&mut cx, &mut update_of(agy(), 1, "s1", &mut running)),
            Keep::Yes
        );
        assert_eq!(state(&mut addon, &mut cx), Keep::Yes);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn recorded_antigravity_permission_requests_behave_as_expected() {
        let mut addon = AllowCommands::with_settings_path(None);
        assert!(addon.applies(&agent("a", Some("antigravity"), None)));

        // `approval_command` runs `printf 'approval fixture' > probe-write.txt` (redirection): untouched.
        let approval_req = frames("antigravity-v2", "approval_command")
            .into_iter()
            .find(|frame| frame["m"]["method"] == "session/request_permission")
            .expect("a permission request");
        let mut params = approval_req["m"]["params"].clone();
        assert_eq!(ask(&mut addon, 1, &mut params), Verdict::Pass);
        assert_eq!(params["options"].as_array().unwrap().len(), 2);

        // `files` runs `grep -rn "strict" .` (clean command): gets Always allow `grep`.
        let files_req = frames("antigravity-v2", "files")
            .into_iter()
            .find(|frame| frame["m"]["method"] == "session/request_permission")
            .expect("a permission request");
        let mut params = files_req["m"]["params"].clone();
        assert_eq!(ask(&mut addon, 2, &mut params), Verdict::Pass);
        assert_eq!(params["options"][1]["optionId"], ALWAYS_OPTION);
        assert_eq!(params["options"][1]["name"], "Always allow `grep`");
    }
}
