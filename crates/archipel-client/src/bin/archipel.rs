//! `archipel`: a command-line client for the daemon.

use archipel_client::{Connection, Endpoint, Error, args::value, switch};
use archipel_core::{
    mirror::{Mirror, seq_of},
    render,
};
use archipel_schema::{ext, rules::RuleSet};
use base64::Engine as _;
use serde_json::{Value, json};
use std::{io::Write as _, path::Path, time::Duration};

const USAGE: &str = "\
archipel: talk to the archipel daemon

  archipel agents                          start every agent the daemon has and say whether each
                                         works: `ready`, `needs_login`, `not_installed`, or `error`
                                         with the reason, and how to install or sign in. A
                                         harness the daemon found by itself (no `agents` in its
                                         config) may be missing; every other agent must be
                                         ready, and one at least. Run this first
  archipel sessions [--logged]             all sessions, newest first. `+` marks those only the
                                         harness knows; opening one loads its history.
                                         --logged leaves those out and starts no agent
  archipel new [--cwd DIR] [--agent ID] [--mode MODE]
                                         create a session and print its id
  archipel prompt SESSION TEXT... [--watch]
                                         send a message to the agent; with --watch, print what
                                         happens until the turn ends or the agent asks something.
                                         Everything after SESSION is the message, whatever it
                                         looks like: options go before SESSION, and --watch may
                                         also come last. After `--` even that is text
  archipel watch SESSION [--until-idle]    print the session as it happens; reconnects by itself,
                                         and ends when the session is deleted
  archipel show SESSION                    print the session as it stands and exit
  archipel answer SESSION OPTION           answer the oldest open approval with one of its options
  archipel answer SESSION --json JSON      answer the oldest open request with a raw result
  archipel cancel SESSION                  interrupt the running turn
  archipel set SESSION OPTION VALUE        change a setting, e.g. `set SESSION mode plan`
  archipel fork SESSION                    copy a session to continue with, and print the copy's
                                         id. For a session that is open somewhere else (`!` in
                                         the list): the daemon will not act on those
  archipel call METHOD [JSON]              send any request and print the result, for example
                                         an extension's `_x/<namespace>/…` method

SESSION may be the first characters of a session id. A session in the daemon's log is found
without starting any agent.

  archipel pair WS_URL CODE [--name NAME] [--save FILE]
                                         exchange a code from `archipeld pair` for a token of
                                         your own; printed, or written to FILE
  archipel connect --stdio                 carry a connection on stdin and stdout, for --via
  archipel --version

Where the daemon is:
  --home DIR       the daemon's directory (default: $ARCHIPEL_HOME or ~/.archipel; with
                   neither of those nor HOME set, it has to be given)
  --socket PATH    its local socket (default: HOME/daemon.sock)
  --ws URL         a WebSocket address instead, with --token TOKEN or --token-file PATH
  --via COMMAND    a command that reaches a daemon elsewhere, for example
                   --via 'ssh myhost archipel connect --stdio'
  --timeout SECS   give up when the daemon takes longer than this to connect or to answer a
                   request (default: wait). Starting an agent can take a while
";

type Failure = Box<dyn std::error::Error>;

/// The name this program gives the daemon. Other apps see it next to what it answered.
const NAME: &str = "archipel-cli";

/// The options that take a value, wherever they stand on the command line.
const VALUE_OPTIONS: [&str; 7] = [
    "--home",
    "--socket",
    "--ws",
    "--token",
    "--token-file",
    "--via",
    "--timeout",
];

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let code = match run(std::env::args().skip(1).collect()).await {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("archipel: {error}");
            1
        }
    };
    // Not by returning: a read of stdin that is still waiting (`connect --stdio`) would keep
    // the program from ending until its other side closes.
    let _ = std::io::stdout().flush();
    std::process::exit(code)
}

/// Where the first word that is not an option or an option's value stands, from `from` on.
fn positional(args: &[String], from: usize) -> Option<usize> {
    let mut at = from;
    while at < args.len() {
        if VALUE_OPTIONS.contains(&args[at].as_str()) {
            at += 2;
        } else if args[at].starts_with('-') {
            at += 1;
        } else {
            return Some(at);
        }
    }
    None
}

/// Takes the words of a prompt off the arguments: all that follows `prompt SESSION`. They are
/// the user's text, so no option is looked for in them, except `--watch` at either end, where
/// it has always been accepted. After `--` nothing is.
fn prompt_text(args: &mut Vec<String>) -> Option<Vec<String>> {
    let command = positional(args, 0)?;
    if args[command] != "prompt" {
        return None;
    }
    let session = positional(args, command + 1)?;
    let mut text = args.split_off(session + 1);
    if text.first().map(String::as_str) == Some("--") {
        text.remove(0);
    } else if matches!(text.as_slice(), [only] if only == "--help" || only == "-h") {
        // Asking for help, not asking the agent what `--help` means.
        args.append(&mut text);
    } else if text.last().map(String::as_str) == Some("--watch") {
        args.extend(text.pop());
    } else if text.first().map(String::as_str) == Some("--watch") {
        args.push(text.remove(0));
    }
    Some(text)
}

async fn run(mut args: Vec<String>) -> Result<(), Failure> {
    let prompt = prompt_text(&mut args);
    if args.is_empty() || switch(&mut args, "--help") || switch(&mut args, "-h") {
        print!("{USAGE}");
        return Ok(());
    }
    if switch(&mut args, "--version") {
        println!("archipel {}", archipel_client::VERSION);
        return Ok(());
    }
    let timeout = match value(&mut args, "--timeout")? {
        Some(seconds) => Some(
            seconds
                .parse()
                .ok()
                .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
                .filter(|limit| !limit.is_zero())
                .ok_or_else(|| format!("--timeout {seconds}: not a number of seconds"))?,
        ),
        None => None,
    };
    if args.first().map(String::as_str) == Some("pair") {
        return pair(args.split_off(1)).await;
    }
    let endpoint = Endpoint::from_args(&mut args)?;
    if args.is_empty() {
        print!("{USAGE}");
        return Ok(());
    }
    let command = args.remove(0);
    if command == "connect" {
        return carry(&endpoint, &args).await;
    }
    if command == "watch" {
        return watch(&endpoint, args, timeout).await;
    }
    let (mut daemon, _) = Connection::open_within(&endpoint, NAME, timeout).await?;
    match command.as_str() {
        "agents" => {
            // The daemon starts an agent when it is first needed, and only then knows
            // whether it can. Asking each for its sessions starts it, and costs nothing.
            let known = daemon.call(ext::METHOD_AGENTS_LIST, json!({})).await?;
            for agent in known["agents"].as_array().into_iter().flatten() {
                let only = json!({"agentId": text(agent, "agentId")});
                let _ = daemon.call(ext::METHOD_SESSIONS_LIST, only).await;
            }
            let listed = daemon.call(ext::METHOD_AGENTS_LIST, json!({})).await?;
            let (mut unusable, mut usable) = (0, 0);
            for agent in listed["agents"].as_array().into_iter().flatten() {
                let readiness = text(agent, "readiness");
                println!(
                    "{:<12} {:<14} {:<14} {} {}",
                    text(agent, "agentId"),
                    text(agent, "name"),
                    readiness,
                    text(agent, "version"),
                    text(agent, "detail"),
                );
                let hint = match readiness {
                    "not_installed" => Some(("install", "install")),
                    "needs_login" => Some(("sign in", "login")),
                    _ => None,
                };
                if let Some((label, key)) = hint
                    && let Some(how) = agent[key].as_str()
                {
                    println!("{:<12} {label}: {how}", "");
                }
                // A harness the daemon offered by itself may simply not be installed here.
                let optional =
                    readiness == "not_installed" && text(agent, "source") == "discovered";
                usable += usize::from(readiness == "ready");
                unusable += usize::from(readiness != "ready" && !optional);
            }
            if unusable > 0 {
                return Err(format!("{unusable} agent(s) cannot be used as they are").into());
            }
            if usable == 0 {
                return Err("no agent can be used: install one of those above".into());
            }
        }
        "sessions" => {
            let params = json!({"loggedOnly": switch(&mut args, "--logged")});
            let listed = daemon.call(ext::METHOD_SESSIONS_LIST, params).await?;
            for session in listed["sessions"].as_array().into_iter().flatten() {
                println!(
                    "{}  {:<8} {:<5} {:>5}  {}  {}",
                    text(session, "sessionId"),
                    text(session, "agentId"),
                    if session["live"] == json!(true) {
                        "live"
                    } else if session["openElsewhere"] == json!(true) {
                        "!"
                    } else if session["logged"] == json!(false) {
                        "+"
                    } else {
                        "-"
                    },
                    session["headSeq"],
                    text(session, "state"),
                    text(session, "title"),
                );
            }
        }
        "new" => {
            let cwd = match value(&mut args, "--cwd")? {
                Some(cwd) => std::fs::canonicalize(cwd)?,
                None => std::env::current_dir()?,
            };
            // The protocol carries the directory as text.
            let cwd = cwd.to_str().ok_or_else(|| {
                format!(
                    "the directory {} has a name that is not UTF-8, which the agent cannot be told",
                    cwd.display()
                )
            })?;
            let mut params = json!({"cwd": cwd, "mcpServers": []});
            if let Some(agent) = value(&mut args, "--agent")? {
                params["_meta"] = json!({ext::META_KEY: {"agentId": agent}});
            }
            let created = daemon.call("session/new", params).await?;
            let session = text(&created, "sessionId").to_owned();
            if let Some(mode) = value(&mut args, "--mode")? {
                set(&mut daemon, &session, "mode", &mode).await?;
            }
            println!("{session}");
        }
        "prompt" => {
            let follow = switch(&mut args, "--watch");
            let session = session(&mut daemon, &mut args).await?;
            let words = prompt.unwrap_or_default().join(" ");
            if words.trim().is_empty() {
                return Err("what should the message say? archipel prompt SESSION TEXT...".into());
            }
            let mut mirror = Mirror::default();
            if follow {
                attach(&mut daemon, &session, &mut mirror, |_, _| {}).await?;
            }
            let prompt = json!([{"type": "text", "text": words}]);
            let params = json!({"sessionId": session, "prompt": prompt});
            let sent = daemon.call("session/prompt", params).await?;
            if !follow {
                println!("sent {}", text(&sent, "messageId"));
                return Ok(());
            }
            // Print what happens until the turn ends or the agent waits for an answer.
            let rules = RuleSet::pinned();
            let mut printer = Printer::default();
            // A session that had to be woken first reports `idle` before the turn starts, so
            // only an `idle` that follows another state ends the watch.
            let mut started = false;
            loop {
                // A connection lost in the middle of the turn is not a turn that ended.
                let message = daemon.next().await.ok_or(Error::Closed)?;
                mirror.received(&rules, &message)?;
                printer.print(&message);
                let params = &message["params"];
                let update = &params["update"];
                if message.get("id").is_some() && message.get("method").is_some() {
                    printer.note("waiting for an answer");
                    break;
                }
                // A subagent has states of its own, under its own session id. Its `idle` is
                // the end of its work, and the turn goes on.
                if update["sessionUpdate"] == json!("state_update")
                    && text(params, "sessionId") == session
                {
                    if update["state"] != json!("idle") {
                        started = true;
                    } else if started {
                        printer.note("idle");
                        break;
                    }
                }
            }
        }
        "show" => {
            let session = session(&mut daemon, &mut args).await?;
            let mut mirror = Mirror::default();
            attach(&mut daemon, &session, &mut mirror, |_, _| {}).await?;
            print!("{}", render::conversation(&mirror.conversation));
        }
        "answer" => {
            let raw = value(&mut args, "--json")?;
            let session = session(&mut daemon, &mut args).await?;
            let mut mirror = Mirror::default();
            // The requests in the order they were asked, as the replay gives them.
            let mut asked: Vec<Value> = Vec::new();
            attach(&mut daemon, &session, &mut mirror, |message, _| {
                if let (Some(id), Some(_)) = (message.get("id"), message.get("method"))
                    && !asked.contains(id)
                {
                    asked.push(id.clone());
                }
            })
            .await?;
            let open = |id: &Value| {
                mirror.conversation.sessions.values().find_map(|session| {
                    session
                        .pending_requests()
                        .find(|(pending, _)| **pending == id_text(id))
                        .map(|(_, request)| request)
                })
            };
            let (id, request) = asked
                .iter()
                .find_map(|id| Some((id, open(id)?)))
                .ok_or("nothing is waiting for an answer")?;
            let result = match raw {
                Some(raw) => serde_json::from_str(&raw)?,
                None => {
                    let choice = args.first().ok_or("which option?")?;
                    let options: Vec<&str> = request.params["options"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|option| text(option, "optionId"))
                        .collect();
                    if options.is_empty() {
                        return Err(format!(
                            "the open request (`{}`) has no options to choose from; \
                             answer it with --json",
                            request.method
                        )
                        .into());
                    }
                    if !options.contains(&choice.as_str()) {
                        return Err(format!(
                            "`{choice}` is not one of the options: {}",
                            options.join(", ")
                        )
                        .into());
                    }
                    json!({"outcome": {"outcome": "selected", "optionId": choice}})
                }
            };
            daemon.answer(id, result.clone()).await?;
            // The daemon confirms once an answer is recorded: this one, or another app's
            // that came first.
            while let Some(message) = daemon.next().await {
                let params = &message["params"];
                if message["method"] != ext::NOTIFICATION_REQUEST_RESOLVED
                    || id_text(&params["requestId"]) != id_text(id)
                {
                    continue;
                }
                if params["outcome"] == result {
                    println!("answered {}", params["outcome"]);
                    return Ok(());
                }
                let by = text(params, "resolvedBy");
                return Err(format!(
                    "the request was answered {}{}{by}, not with what was given here",
                    params["outcome"],
                    if by.is_empty() { "" } else { " by " },
                )
                .into());
            }
            return Err(Error::Closed.into());
        }
        "cancel" => {
            let session = session(&mut daemon, &mut args).await?;
            daemon
                .notify("session/cancel", json!({"sessionId": session}))
                .await?;
            // Make sure the notification was read before the connection goes away. Asking
            // what agents there are starts none.
            daemon.call(ext::METHOD_AGENTS_LIST, json!({})).await?;
        }
        "set" => {
            let session = session(&mut daemon, &mut args).await?;
            let [option, value] = args.as_slice() else {
                return Err("usage: archipel set SESSION OPTION VALUE".into());
            };
            set(&mut daemon, &session, option, value).await?;
        }
        "fork" => {
            let session = session(&mut daemon, &mut args).await?;
            let forked = daemon
                .call("session/fork", json!({"sessionId": session}))
                .await?;
            println!("{}", text(&forked, "sessionId"));
        }
        "call" => {
            let [method, rest @ ..] = args.as_slice() else {
                return Err("usage: archipel call METHOD [JSON]".into());
            };
            let params = match rest.first() {
                Some(raw) => serde_json::from_str(raw)?,
                None => json!({}),
            };
            let result = daemon.call(method, params).await?;
            println!("{}", serde_json::to_string_pretty(&result)?);
        }
        other => return Err(format!("unknown command `{other}`; try --help").into()),
    }
    Ok(())
}

/// A request id as the mirror keys it: the text of a string, or a number as written.
fn id_text(id: &Value) -> String {
    id.as_str().map_or_else(|| id.to_string(), str::to_owned)
}

/// `archipel pair`: exchanges a one-time code for a token.
async fn pair(mut args: Vec<String>) -> Result<(), Failure> {
    let name = value(&mut args, "--name")?;
    let save = value(&mut args, "--save")?;
    let [url, code] = args.as_slice() else {
        return Err("usage: archipel pair WS_URL CODE [--name NAME] [--save FILE]".into());
    };
    let mut link = archipel_transport::ws::connect(url, &format!("pair:{code}"))
        .await
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::PermissionDenied => {
                "the daemon refused the code (wrong, used, or expired)".to_owned()
            }
            // Not the code's fault: the address is wrong, or no daemon listens there.
            _ => format!("cannot reach a daemon at {url}: {error}"),
        })?;
    let request =
        json!({"jsonrpc": "2.0", "id": 1, "method": "_archipel/pair", "params": {"name": name}});
    link.tx.send(request).await?;
    let answer = tokio::time::timeout(Duration::from_secs(30), link.rx.recv())
        .await
        .map_err(|_| "the daemon did not answer")?
        .ok_or("the daemon closed the connection")?;
    let token = answer["result"]["token"]
        .as_str()
        .ok_or_else(|| format!("pairing failed: {}", text(&answer["error"], "message")))?;
    match save {
        Some(path) => {
            // Owner-only from the moment it exists.
            archipel_transport::private::write(Path::new(&path), token.as_bytes())
                .map_err(|error| format!("{path}: {error}"))?;
            println!(
                "paired as `{}` ({}); token saved to {path}",
                text(&answer["result"], "name"),
                text(&answer["result"], "scope")
            );
        }
        None => println!("{token}"),
    }
    Ok(())
}

/// `archipel connect --stdio`: carries one connection to the daemon on stdin and stdout.
/// Run on the daemon's machine by a client elsewhere, typically through SSH.
async fn carry(endpoint: &Endpoint, args: &[String]) -> Result<(), Failure> {
    if args != ["--stdio"] {
        return Err("usage: archipel connect --stdio".into());
    }
    let Endpoint::Local(path) = endpoint else {
        return Err("connect --stdio carries the local socket".into());
    };
    let (mut daemon, to_daemon) = archipel_transport::local::connect_watched(path).await?;
    let (mut remote, to_remote) =
        archipel_transport::watched_lines(tokio::io::stdin(), tokio::io::stdout());
    loop {
        tokio::select! {
            message = remote.rx.recv() => match message {
                Some(message) => {
                    if daemon.tx.send(message).await.is_err() {
                        break;
                    }
                }
                None => break,
            },
            message = daemon.rx.recv() => match message {
                Some(message) => {
                    if remote.tx.send(message).await.is_err() {
                        break;
                    }
                }
                None => break,
            },
        }
    }
    // One side is done. What it said last is still on its way to the other: let both
    // directions finish writing before the program ends, but do not wait on a side that
    // has stopped reading.
    drop((daemon, remote));
    let written = async {
        let _ = to_daemon.writing.await;
        let _ = to_remote.writing.await;
    };
    let _ = tokio::time::timeout(Duration::from_secs(5), written).await;
    Ok(())
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("")
}

async fn set(
    daemon: &mut Connection,
    session: &str,
    option: &str,
    value: &str,
) -> Result<(), Error> {
    let params = json!({"sessionId": session, "configId": option, "type": "id", "value": value});
    daemon
        .call("session/set_config_option", params)
        .await
        .map(drop)
}

/// Takes the session argument and completes it to a full id.
///
/// The daemon's log is asked first, which starts no agent. Only for a session that is not in
/// it are the harnesses asked for theirs, which starts every agent.
///
/// A beginning that one logged session has is taken for that session without asking the
/// harnesses, so a harness's own session whose whole id is the beginning of a logged one
/// cannot be named here. The harnesses' ids are UUIDs, all of one length, where that cannot
/// happen; asking every time would start every agent for each command.
async fn session(daemon: &mut Connection, args: &mut Vec<String>) -> Result<String, Failure> {
    if args.is_empty() {
        return Err("which session? see `archipel sessions`".into());
    }
    let prefix = args.remove(0);
    for logged_only in [true, false] {
        let params = json!({"loggedOnly": logged_only});
        let listed = daemon.call(ext::METHOD_SESSIONS_LIST, params).await?;
        let matches: Vec<&str> = listed["sessions"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|session| text(session, "sessionId"))
            .filter(|id| id.starts_with(&prefix))
            .collect();
        match matches.as_slice() {
            [] => {}
            [one] => return Ok((*one).to_owned()),
            // A whole id is that session, whatever longer ids start with it.
            several if several.contains(&prefix.as_str()) => return Ok(prefix),
            _ => return Err(format!("several sessions start with `{prefix}`").into()),
        }
    }
    Err(format!("no session starts with `{prefix}`").into())
}

/// Attaches to a session from the mirror's position and reads until the mirror is up to date.
/// `seen` gets every message that was applied, with the mirror after applying it.
async fn attach(
    daemon: &mut Connection,
    session: &str,
    mirror: &mut Mirror,
    mut seen: impl FnMut(&Value, &Mirror),
) -> Result<Value, Failure> {
    let rules = RuleSet::pinned();
    let after = (mirror.seq > 0).then_some(mirror.seq);
    let params = json!({"sessionId": session, "afterSeq": after});
    let attached = daemon.call(ext::METHOD_SESSION_ATTACH, params).await?;
    let head = attached["headSeq"].as_u64().unwrap_or_default();
    let replay = attached["catchUp"] == json!("replay");
    if replay {
        mirror.reset();
    }
    while replay || mirror.seq < head {
        let message = daemon.next().await.ok_or(Error::Closed)?;
        mirror.received(&rules, &message)?;
        if message["params"]["update"]["sessionUpdate"] == json!("replay_complete") {
            break;
        }
        seen(&message, mirror);
    }
    Ok(attached)
}

/// How long `watch` waits before it connects again: longer each time it fails, up to a limit.
const RETRY_FIRST: Duration = Duration::from_millis(500);
const RETRY_LONGEST: Duration = Duration::from_secs(10);

/// Whether trying again can help: the connection could not be opened, or was lost, or the
/// daemon cannot write its log just now. Anything else the daemon will say again next time,
/// such as a session that was deleted.
fn passing(error: &Failure) -> bool {
    match error.downcast_ref::<Error>() {
        Some(Error::Connect(_) | Error::Closed | Error::TimedOut(_)) => true,
        Some(Error::Refused { code, .. }) => *code == ext::ERROR_STORAGE,
        _ => false,
    }
}

/// Prints a session as it happens. When the connection drops, connects again and continues
/// from the last sequence number seen.
async fn watch(
    endpoint: &Endpoint,
    mut args: Vec<String>,
    timeout: Option<Duration>,
) -> Result<(), Failure> {
    let until_idle = switch(&mut args, "--until-idle");
    let rules = RuleSet::pinned();
    let mut mirror = Mirror::default();
    let mut printer = Printer::default();
    let mut session_id: Option<String> = None;
    let mut pause = RETRY_FIRST;
    // Whether the session was followed at all. Until then, whatever is wrong is for the user
    // to know at once.
    let mut followed = false;
    loop {
        // One connection, followed until it is lost.
        let lost: Result<(), Failure> = async {
            let (mut daemon, _) = Connection::open_within(endpoint, NAME, timeout).await?;
            let session_id = match &session_id {
                Some(known) => known.clone(),
                None => session_id
                    .insert(session(&mut daemon, &mut args).await?)
                    .clone(),
            };
            let before = mirror.seq;
            let attached = attach(&mut daemon, &session_id, &mut mirror, |message, _| {
                printer.print(message);
            })
            .await?;
            if followed {
                printer.note(&format!(
                    "reconnected: {} from {before} to {}",
                    text(&attached, "catchUp"),
                    mirror.seq
                ));
            }
            followed = true;
            pause = RETRY_FIRST;
            loop {
                if until_idle && is_idle(&mirror) {
                    printer.note("idle");
                    return Err(Done.into());
                }
                let Some(message) = daemon.next().await else {
                    return Ok(());
                };
                if message["method"] == ext::NOTIFICATION_SESSIONS_REMOVED
                    && text(&message["params"], "sessionId") == session_id
                {
                    return Err("the session was deleted".into());
                }
                mirror.received(&rules, &message)?;
                printer.print(&message);
            }
        }
        .await;
        match lost {
            Ok(()) => {}
            Err(error) if error.is::<Done>() => return Ok(()),
            Err(error) if !followed || !passing(&error) => return Err(error),
            Err(_) => {}
        }
        printer.note(&format!(
            "connection lost at {}; trying again in {} s",
            mirror.seq,
            pause.as_secs_f32()
        ));
        tokio::time::sleep(pause).await;
        pause = (pause * 2).min(RETRY_LONGEST);
    }
}

/// Not a failure: what `watch --until-idle` waited for has happened.
#[derive(Debug)]
struct Done;

impl std::fmt::Display for Done {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "done")
    }
}

impl std::error::Error for Done {}

/// The user's session has finished its turn and nothing waits for an answer.
fn is_idle(mirror: &Mirror) -> bool {
    mirror.conversation.root().is_some_and(|(_, root)| {
        root.values.get("state").map(|state| text(state, "state")) == Some("idle")
            && root.pending_requests().next().is_none()
    })
}

/// Prints messages as lines. Streamed text is printed as it arrives, under one heading per item.
#[derive(Default)]
struct Printer {
    /// The item whose text is being streamed: session, kind and id.
    streaming: Option<(String, String, String)>,
}

impl Printer {
    fn line(&mut self, line: &str) {
        if self.streaming.take().is_some() {
            println!();
        }
        println!("{line}");
    }

    fn note(&mut self, note: &str) {
        self.line(&format!("-- {note}"));
    }

    fn print(&mut self, message: &Value) {
        let params = &message["params"];
        let seq = seq_of(message).unwrap_or_default();
        let child = if params["_meta"][ext::META_KEY]["rootSessionId"].is_string() {
            "  (subagent) "
        } else {
            " "
        };
        match message["method"].as_str() {
            Some("session/update") => {
                let update = &params["update"];
                let kind = text(update, "sessionUpdate");
                // Command output is streamed as base64.
                let decoded = update["data"]
                    .as_str()
                    .filter(|_| kind.ends_with("_chunk"))
                    .and_then(|data| base64::engine::general_purpose::STANDARD.decode(data).ok())
                    .map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
                let streamed = update["content"]["text"].as_str().or(decoded.as_deref());
                if let (true, Some(piece)) = (kind.ends_with("_chunk"), streamed) {
                    let id = ["messageId", "terminalId", "compactionId"]
                        .iter()
                        .find_map(|key| update[key].as_str())
                        .unwrap_or_default();
                    let item = (
                        text(params, "sessionId").to_owned(),
                        kind.to_owned(),
                        id.to_owned(),
                    );
                    if self.streaming.as_ref() != Some(&item) {
                        if self.streaming.is_some() {
                            println!();
                        }
                        print!("{seq:>5}{child}[{}] ", kind.trim_end_matches("_chunk"));
                        self.streaming = Some(item);
                    }
                    print!("{piece}");
                    let _ = std::io::stdout().flush();
                    return;
                }
                let details: Vec<&str> = ["title", "status", "state", "stopReason"]
                    .iter()
                    .filter_map(|key| update[key].as_str())
                    .collect();
                self.line(&format!("{seq:>5}{child}[{kind}] {}", details.join(" · ")));
            }
            Some(ext::NOTIFICATION_REQUEST_RESOLVED) => {
                let by = text(params, "resolvedBy");
                self.line(&format!(
                    "{seq:>5}{child}[answered] {}{}{}",
                    params["outcome"],
                    if by.is_empty() { "" } else { " by " },
                    by
                ));
            }
            Some(method) if message.get("id").is_some() => {
                let title = ["title", "message"]
                    .iter()
                    .find_map(|key| params[key].as_str())
                    .unwrap_or_default();
                self.line(&format!("{seq:>5}{child}[{method}] {title}"));
                for choice in params["options"].as_array().into_iter().flatten() {
                    self.line(&format!(
                        "        option `{}`: {}",
                        text(choice, "optionId"),
                        text(choice, "name")
                    ));
                }
                self.line("        answer with: archipel answer SESSION OPTION");
            }
            _ => {}
        }
    }
}
