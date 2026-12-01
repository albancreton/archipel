//! `archipeld`: the daemon. One per user per machine.
//!
//! This is everything the `archipeld` program does, as a library, so that a daemon with addons
//! of one's own is a few lines and not a fork (`examples/own-daemon`):
//!
//! ```no_run
//! # struct Mine;
//! # impl archipel_server::Addon for Mine {
//! #     fn info(&self) -> archipel_server::addon::Info { unimplemented!() }
//! # }
//! #[tokio::main]
//! async fn main() -> std::process::ExitCode {
//!     let mut addons = archipel_addons::all();
//!     addons.push(Box::new(Mine));
//!     archipeld::main(addons).await
//! }
//! ```

mod credentials;

use archipel_agents::{
    AgentSpec, Fake, Process, Program, catalog, claude,
    install::{self, Decision},
    pi::Pi,
    v1::Acp,
};
use archipel_client::args::{self, switch, value};
use archipel_core::transcript::Transcript;
use archipel_server::{
    Addon, Ended, Scope, Server, SqliteStore,
    addon::{Info, Kind},
};
use archipel_transport::{Link, local::LocalServer, ws};
use credentials::{Grant, Pairing, Refused};
use serde::Deserialize;
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    net::SocketAddr,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
    time::Duration,
};
use tokio::{
    signal::unix::{SignalKind, signal},
    sync::mpsc,
};
use tracing_subscriber::filter::{LevelFilter, Targets};

const USAGE: &str = "\
archipeld: the archipel daemon

  archipeld [--home DIR] [--ws ADDR [--ws-exposed]] [--fake TRANSCRIPT [--fake-speed N]]
            [--agent-stderr] [--log LEVEL]
  archipeld [--home DIR] pair [--scope SCOPE] [--name NAME] [--minutes N]
  archipeld [--home DIR] token add NAME [--scope observe|interact|extend|admin]
  archipeld [--home DIR] token list
  archipeld [--home DIR] token remove NAME
  archipeld [--home DIR] addons
  archipeld [--home DIR] agents
  archipeld [--home DIR] adapters install [ID...] [--dry-run]
  archipeld --version

  --home DIR         where the daemon keeps its files (default: $ARCHIPEL_HOME or ~/.archipel;
                     with neither of those nor HOME set, it has to be given).
                     Only its owner may enter it: a directory open to others is closed to them
                     when the daemon starts, and the daemon says so
                       daemon.sock   the local socket apps connect to. One daemon runs on a
                                     home: it holds daemon.sock.lock for as long as it lives
                       log.sqlite    the session log. A newer archipeld brings it up to its
                                     own version, and an older one then does not start on it
                       config.json   the agents and settings (optional)
                       ws-token      the owner's WebSocket token (written when --ws is used
                                     and the file is not there; remove it to get a new one).
                                     With --ws the daemon does not start on a file that
                                     holds no token
                       tokens.json   further WebSocket tokens, made with `archipeld token add`
                       pairings.json one-time codes made with `archipeld pair`
                       credentials.lock  held while one of the three files above is changed
  --ws ADDR          also listen for WebSocket clients, e.g. 127.0.0.1:7890. Off by default.
                     The WebSocket is not encrypted, so ADDR must be a loopback address. From
                     another machine, reach the daemon through SSH instead: nothing to set up
                     here, see `archipel --help` (--via).
  --ws-exposed       accept an ADDR other machines can reach. Only when something in front
                     encrypts the traffic and decides who gets in: without that, anyone on the
                     network can read the sessions and take the tokens.
  --ws-origin ORIGIN let pages served from this web origin connect, e.g. http://localhost:5173.
                     May be given several times. Without it no browser page can connect.
  --fake TRANSCRIPT  use a fake agent that replays a recorded session instead of the agents
                     in the config. What else the config says still applies
  --fake-speed N     pace of the fake agent: 1 as recorded (default), 0 without pauses
  --agent-stderr     show what adapters print on stderr
  --log LEVEL        how much the daemon says of its work on stderr: off, error, warn, info
                     (default), debug or trace. Without it, $ARCHIPEL_LOG says. Each line has
                     the time, the level, the part of the daemon and what happened, with the
                     ids it is about (app, agent, session, addon): never a token, a pairing
                     code, or what a message holds.
                       info   apps connecting and leaving, agents starting and stopping with
                              the reason, sessions made and removed, tokens used and refused
                       debug  also what addons hold, what is dropped or skipped, attaches
                       trace  also one line for every message, with its kind
                     One part can be given a level of its own, as in
                     `--log warn,archipel_server=debug`: the parts are archipeld,
                     archipel_server, archipel_agents, archipel_transport and
                     archipel_store_sqlite.

The daemon stops, ending its turns and closing its log, on SIGINT (Ctrl-C), SIGTERM and SIGHUP.
Its adapters are asked to end and have two seconds for it before they are killed, each with
everything it started. A second signal stops the daemon at once.
If the daemon's own work ends without being asked to (a fault in an addon), the program
exits with a failure and the reason, instead of listening on with nothing behind it.

Tokens: a WebSocket client presents a token. `ws-token` is the owner's and may do everything.
Other tokens may do what their scope says: observe (list and read), interact (also prompt,
answer, create), extend (also act as an extension), admin (also delete sessions). Only their
hashes are stored. An observe connection starts no agent: it reads what is in the log.
  pair         prints a one-time code. The app exchanges it for its own token (`archipel pair`),
               over the WebSocket: the daemon has to run with --ws.
  token add    prints a token to copy by hand.
  token remove revokes one. All of these work while the daemon runs.

Agents: without a config, or without `agents` in it, the daemon offers every harness it knows:
claude (claude-agent-acp), codex (codex-acp), opencode (opencode acp), antigravity (agy acp)
and pi (pi-acp). Those whose program is found are used; the first of them is the default.
The others are listed to apps as not installed, with how to install them, and are never
started. Programs are looked for on PATH, then where npm, nvm, Volta, Bun, Homebrew and the
harnesses' installers put them, and in DIR/adapters/node_modules/.bin. They are looked for
again whenever apps list the agents, so one installed later needs no restart.
  agents    prints the agents this daemon offers, where each program was found, and how to
            install a missing one or sign in. Starts nothing; the daemon need not run.
  adapters install
            installs with npm, into DIR/adapters, the ACP adapter of every harness that is on
            this machine and lacks one (Claude Code's always: it brings Claude Code with it),
            in one npm call. With IDs, the adapters of those harnesses, whether or not the
            harness is found. --dry-run prints what it would do and why. npm and Node are
            looked for like the agents' programs and are not installed; Node must be as new
            as an adapter needs. Fails only when an install it tried failed. Apps can do the
            same for one agent with `_archipel/agents/install` (admin scope).

config.json:
  {\"agents\": [{\"id\": \"claude\", \"profile\": \"claude\", \"command\": \"claude-agent-acp\",
               \"args\": [], \"env\": {}}],
   \"retentionDays\": 30}
`agents` names the only agents the daemon offers; `\"discover\": true` adds the harnesses it
knows that the list does not name (an agent listed with a known id takes that harness's
place, e.g. to give it `env`). Each agent has an id of its own. The daemon does not start
on a config it cannot mean: a key it does not know, an id used twice, a key the agent's
profile would not use.
Adapters run in a process group of their own, so that what they start stops with them.
Pi: {\"id\": \"pi\", \"profile\": \"pi\", \"command\": \"pi-acp\", \"model\": \"provider/model\",
     \"idleSeconds\": 600}. One pi process runs per session and is stopped when idle.
Any other ACP adapter: {\"id\": \"name\", \"command\": \"its-program\"}, with no profile. It may
speak ACP v2 or v1: it is asked when it starts, and a v1 adapter is translated. \"protocol\": 1
or 2 skips the question, for an adapter that answers it wrongly.
whenOpenElsewhere: \"block\" (default) refuses to act on a session that another process of the
harness has open, such as its own terminal UI; the app can fork it. \"allow\" acts anyway.
addons: {\"<id>\": true|false} switches addons on and off. An addon is code between the daemon
and an adapter: a fix for something a harness gets wrong (on unless switched off) or a feature
(off unless switched on). `archipeld addons` lists them, with what each is for.
retentionDays: remove sessions from the log when unused for that long (default: never). The
harness keeps its own copy; a removed session stays listed and is loaded again when opened.
startTimeoutSeconds: how long an adapter may take to answer when it is started (default: 60).
One that takes longer is stopped, and what waited for it fails with that reason.
";

use credentials::Failure;

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Config {
    /// Absent: every harness the daemon knows (`archipel_agents::catalog`).
    agents: Option<Vec<AgentConfig>>,
    /// Also offer every harness the daemon knows that `agents` does not name. Absent: only
    /// when there is no `agents`.
    discover: Option<bool>,
    retention_days: Option<u64>,
    /// How long an adapter may take to answer `initialize`. Absent: a minute.
    start_timeout_seconds: Option<u64>,
    /// `block` (the default) or `allow`: what to do with a session that another process of
    /// the harness has open.
    when_open_elsewhere: Option<String>,
    /// Addon id to on or off, for those that should differ from their default.
    #[serde(default)]
    addons: BTreeMap<String, bool>,
}

/// Which of its events the daemon writes to stderr: what `--log` says, else what
/// `$ARCHIPEL_LOG` says, else those of level `info` and above.
///
/// A level alone is for everything. A list such as `warn,archipel_server=debug` gives parts
/// of the daemon a level of their own.
fn log_filter(given: Option<String>) -> Result<Targets, Failure> {
    let (text, from) = match given {
        Some(text) => (text, "--log"),
        None => match std::env::var("ARCHIPEL_LOG") {
            Ok(text) if !text.trim().is_empty() => (text, "ARCHIPEL_LOG:"),
            _ => return Ok(Targets::new().with_default(LevelFilter::INFO)),
        },
    };
    let wrong = || {
        format!(
            "{from} {text}: not off, error, warn, info, debug or trace, nor a list such as `warn,archipel_server=debug`"
        )
    };
    // A word that is no level would be taken for a part of the daemon, and silence the rest.
    let meant = text.split(',').all(|part| {
        let level = part.rsplit('=').next().unwrap_or_default().trim();
        level.parse::<LevelFilter>().is_ok()
    });
    if !meant {
        return Err(wrong().into());
    }
    text.trim().parse().map_err(|_| wrong().into())
}

/// Has the daemon's events written to stderr, one line each. A program that hosts the
/// daemon and listens to the events in its own way keeps that: the first to ask is served.
fn write_events(filter: Targets) {
    use tracing_subscriber::{layer::SubscriberExt as _, util::SubscriberInitExt as _};
    let to_stderr = tracing_subscriber::fmt::layer().with_writer(io::stderr);
    let _ = tracing_subscriber::registry()
        .with(filter)
        .with(to_stderr)
        .try_init();
}

fn parse_scope(text: &str) -> Result<Scope, Failure> {
    serde_json::from_value(text.into()).map_err(|_| format!("unknown scope `{text}`").into())
}

/// `archipeld token …`: manage `tokens.json`.
fn token_command(home: &Path, mut args: Vec<String>) -> Result<(), Failure> {
    let scope = value(&mut args, "--scope")?.unwrap_or_else(|| "observe".to_owned());
    match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["add", name] => {
            let token = credentials::add_token(home, name, parse_scope(&scope)?)?;
            // Shown once. Only its hash is kept.
            println!("{token}");
        }
        ["list"] => {
            for token in credentials::tokens(home)? {
                println!(
                    "{:<20} {}",
                    token.name,
                    serde_json::to_value(token.scope)?.as_str().unwrap_or("")
                );
            }
        }
        ["remove", name] => credentials::remove_token(home, name)?,
        _ => return Err("usage: archipeld token add NAME [--scope S] | list | remove NAME".into()),
    }
    Ok(())
}

/// `archipeld pair`: make a one-time code that an app exchanges for its own token.
fn pair_command(home: &Path, mut args: Vec<String>) -> Result<(), Failure> {
    let scope =
        parse_scope(&value(&mut args, "--scope")?.unwrap_or_else(|| "interact".to_owned()))?;
    let name = value(&mut args, "--name")?.unwrap_or_else(|| "paired".to_owned());
    let minutes: u64 = match value(&mut args, "--minutes")? {
        Some(text) => text
            .parse()
            .map_err(|_| format!("--minutes {text}: not a whole number of minutes"))?,
        None => 10,
    };
    if let Some(unknown) = args.first() {
        return Err(format!("unknown argument `{unknown}`").into());
    }
    let code = credentials::add_pairing(home, scope, &name, minutes)?;
    println!("{}-{}", &code[..5], &code[5..]);
    eprintln!("Valid once, for {minutes} minutes. In the app, or: archipel pair WS_URL CODE");
    // This command cannot see how the daemon was started, and without a WebSocket the code
    // has nowhere to be presented.
    eprintln!("The daemon takes it on its WebSocket: it has to run with --ws ADDR.");
    Ok(())
}

/// Serves a connection that came with a pairing code: one request, `_archipel/pair`, answered
/// with a new token. The code stops working the moment it is used, and the connection ends
/// with the code's time: being let in before that is no leave to exchange it later.
async fn serve_pairing(home: PathBuf, mut link: Link, pairing: Pairing) {
    let left = Duration::from_millis(pairing.expires_at.saturating_sub(credentials::now()));
    let serving = async {
        while let Some(message) = link.rx.recv().await {
            let Some(id) = message.get("id") else {
                continue;
            };
            let refusal =
                |code: i64, message: &str| json!({"error": {"code": code, "message": message}});
            let answer = if message["method"] == "_archipel/pair" {
                let name = message["params"]["name"]
                    .as_str()
                    .unwrap_or(&pairing.name)
                    .to_owned();
                let (home, pairing) = (home.clone(), pairing.clone());
                // It waits for a lock and writes files: not on a thread that serves others.
                let exchanged = tokio::task::spawn_blocking(move || {
                    if !credentials::valid_name(&name) {
                        return Err((
                            -32602,
                            "`name` is 1 to 64 characters, without line breaks".to_owned(),
                        ));
                    }
                    credentials::redeem(&home, &pairing, &name)
                        .map(|(token, name)| (token, name, pairing.scope))
                        .map_err(|refused| match refused {
                            Refused::Spent => (
                                -32003,
                                "this code was already used, or its time is over".to_owned(),
                            ),
                            Refused::Failed(error) => (-32603, error.to_string()),
                        })
                })
                .await;
                match exchanged {
                    Ok(Ok((token, name, scope))) => {
                        tracing::info!(
                            token = %name,
                            scope = ?scope,
                            "a pairing code was exchanged for a token"
                        );
                        json!({"result": {"token": token, "scope": scope, "name": name}})
                    }
                    Ok(Err((code, message))) => {
                        tracing::warn!(
                            code,
                            reason = %message,
                            "a pairing code was not exchanged for a token"
                        );
                        refusal(code, &message)
                    }
                    Err(error) => refusal(-32603, &error.to_string()),
                }
            } else {
                refusal(-32003, "this connection can only call `_archipel/pair`")
            };
            let mut reply = answer;
            reply["jsonrpc"] = "2.0".into();
            reply["id"] = id.clone();
            let done = reply.get("result").is_some();
            let _ = link.tx.send(reply).await;
            if done {
                return;
            }
        }
    };
    let _ = tokio::time::timeout(left, serving).await;
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AgentConfig {
    id: String,
    /// Shown to users. Defaults to the id.
    name: Option<String>,
    /// `claude` applies the Claude Code settings; `pi` puts the Pi translator in front of
    /// `pi-acp`. Absent: a plain ACP adapter, v1 or v2.
    profile: Option<String>,
    /// Without a profile: the ACP version the adapter speaks, 1 or 2. Absent: the adapter is
    /// asked when it starts.
    protocol: Option<u8>,
    /// Pi only: the model to select in every new session.
    model: Option<String>,
    /// Pi only: stop a session's process after this many seconds without a turn (default 600).
    idle_seconds: Option<u64>,
    command: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
}

impl AgentConfig {
    /// Refuses a setting that this agent's profile would not use. Left alone, it would look
    /// as if it had been applied.
    fn check(&self) -> Result<(), Failure> {
        let profile = self.profile.as_deref();
        let given = [
            ("protocol", self.protocol.is_some(), profile.is_none()),
            ("model", self.model.is_some(), profile == Some("pi")),
            (
                "idleSeconds",
                self.idle_seconds.is_some(),
                profile == Some("pi"),
            ),
        ];
        for (setting, set, used) in given {
            if set && !used {
                let whose = if setting == "protocol" {
                    "an agent without a profile"
                } else {
                    "the profile `pi`"
                };
                return Err(format!(
                    "agent `{}`: `{setting}` is for {whose}; this one would ignore it",
                    self.id
                )
                .into());
            }
        }
        Ok(())
    }
}

/// Where the WebSocket may listen. Nothing here encrypts, so on the network the sessions and
/// the tokens could be read: an address other machines can reach has to be asked for.
fn ws_address(text: &str, exposed: bool) -> Result<SocketAddr, Failure> {
    let addr: SocketAddr = text
        .parse()
        .map_err(|_| format!("--ws {text}: not an address such as 127.0.0.1:7890"))?;
    if addr.ip().is_loopback() || exposed {
        return Ok(addr);
    }
    Err(format!(
        "--ws {addr}: the WebSocket is not encrypted, so it listens on a loopback address only \
         (127.0.0.1 or [::1]). From another machine, use SSH: \
         archipel --via 'ssh HOST archipel connect --stdio'. \
         --ws-exposed lifts this, for when something in front encrypts the traffic"
    )
    .into())
}

/// What `config.json` says besides the agents.
#[derive(Default)]
struct Settings {
    retention_days: Option<u64>,
    start_timeout: Option<Duration>,
    share: bool,
    /// From `addons` in the config.
    switches: BTreeMap<String, bool>,
}

/// Whether an addon runs: what the config says, or else fixes run and features do not.
fn switched_on(info: &Info, switches: &BTreeMap<String, bool>) -> bool {
    switches
        .get(info.id)
        .copied()
        .unwrap_or(info.kind == Kind::Fix)
}

/// `archipeld addons`: what is compiled in, whether it runs, and what it is for.
fn addons_command(addons: &[Box<dyn Addon>], switches: &BTreeMap<String, bool>) {
    for addon in addons {
        let info = addon.info();
        let state = if switched_on(&info, switches) {
            "on"
        } else {
            "off"
        };
        let kind = match info.kind {
            Kind::Fix => "fix",
            Kind::Feature => "feature",
        };
        println!("{}  {state}  ({kind})", info.id);
        println!("  {}", info.summary);
        println!("  because: {}", info.because);
        if !info.until.is_empty() {
            println!("  until:   {}", info.until);
        }
        if let Some(scenario) = info.scenario {
            println!("  checked by the conformance scenario `{scenario}`");
        }
    }
}

/// `archipeld agents`: the agents this daemon would offer and where their programs are, found
/// as the daemon finds them, without starting anything.
fn agents_command(agents: &[Offered], places: &[PathBuf]) {
    for Offered { spec, discovered } in agents {
        let source = if *discovered {
            "discovered"
        } else {
            "configured"
        };
        println!("{}  {}  ({source})", spec.id, spec.name);
        let harness = spec.harness.as_deref().and_then(catalog::harness);
        match spec.launcher.program() {
            Some(Program::Found(path)) => println!("  program: {}", path.display()),
            Some(Program::Missing(command)) => {
                println!("  program: `{command}` not found");
                if let Some(harness) = harness {
                    let present = harness
                        .present(places)
                        .filter(|_| harness.adapter.is_some());
                    if let Some(found) = &present {
                        println!("  harness: {} (its adapter is missing)", found.display());
                    }
                    println!("  install: {}", harness.install(present.is_some()));
                }
            }
            None => {}
        }
        if let Some(harness) = harness {
            println!("  sign in: {}", harness.login);
        }
    }
}

/// Where this daemon looks for programs besides the `PATH`.
fn places(home: &Path) -> Vec<PathBuf> {
    let user_home = std::env::var_os("HOME").map(PathBuf::from);
    catalog::places(user_home.as_deref(), Some(home))
}

/// `archipeld adapters install [ID…] [--dry-run]`: installs with npm, into `<home>/adapters`,
/// the adapter of each harness that is on this machine and lacks one, or of the harnesses
/// named. Fails only when an install that was tried failed, npm and Node included.
async fn adapters_command(
    home: &Path,
    mut args: Vec<String>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let usage = "usage: archipeld adapters install [ID...] [--dry-run]";
    let dry = switch(&mut args, "--dry-run");
    if args.first().map(String::as_str) != Some("install") {
        return Err(usage.into());
    }
    let ids = args.split_off(1);
    if let Some(option) = ids.iter().find(|id| id.starts_with('-')) {
        return Err(format!("unknown option `{option}`; {usage}").into());
    }
    let places = places(home);
    let path = std::env::var_os("PATH").unwrap_or_default();
    let find =
        |command: &str| archipel_agents::find(command, &path, &places).map(|(found, _)| found);
    let steps = install::plan(&ids, find)?;
    let mut chosen = Vec::new();
    for step in &steps {
        let harness = step.harness;
        let said = match &step.decision {
            Decision::NoAdapter => "no adapter needed: it speaks ACP itself".to_owned(),
            Decision::There(found) => format!("already there: {}", found.display()),
            Decision::Absent => format!("not on this machine (no `{}`)", harness.program),
            Decision::Install => {
                chosen.push(harness);
                let package = harness
                    .adapter
                    .map(|adapter| adapter.package)
                    .unwrap_or_default();
                let why = match find(harness.program) {
                    Some(found) => format!("{} is at {}", harness.program, found.display()),
                    None if ids.is_empty() => format!("it brings {} with it", harness.name),
                    None => "asked for".to_owned(),
                };
                let verb = if dry { "would install" } else { "installing" };
                format!("{verb} {package} ({why})")
            }
        };
        println!("{:<12} {said}", harness.id);
    }
    if dry || chosen.is_empty() {
        return Ok(());
    }
    let dir = home.join("adapters");
    install::install(&dir, &chosen, path.clone(), &places).await?;
    for harness in chosen {
        let found = dir.join("node_modules/.bin").join(harness.command);
        println!("{:<12} installed now: {}", harness.id, found.display());
    }
    Ok(())
}

/// An agent this daemon offers, and whether it was found rather than asked for.
struct Offered {
    spec: AgentSpec,
    discovered: bool,
}

/// The agents and settings of this daemon: from `config.json`, with `--fake` in place of its
/// agents when given.
fn agents(home: &Path, args: &mut Vec<String>) -> Result<(Vec<Offered>, Settings), Failure> {
    let show_stderr = switch(args, "--agent-stderr");
    let speed = value(args, "--fake-speed")?;
    let fake = value(args, "--fake")?;
    if speed.is_some() && fake.is_none() {
        return Err("--fake-speed sets the pace of --fake TRANSCRIPT, which is not given".into());
    }
    let path = home.join("config.json");
    let config = if path.exists() {
        serde_json::from_str::<Config>(&fs::read_to_string(&path)?)
            .map_err(|error| format!("{}: {error}", path.display()))?
    } else {
        Config::default()
    };
    // No time at all would stop every adapter as it starts.
    if config.start_timeout_seconds == Some(0) {
        return Err(format!(
            "{}: startTimeoutSeconds is 0, which no agent could meet; leave it out for a minute",
            path.display()
        )
        .into());
    }
    let settings = Settings {
        retention_days: config.retention_days,
        start_timeout: config.start_timeout_seconds.map(Duration::from_secs),
        switches: config.addons,
        share: match config.when_open_elsewhere.as_deref() {
            None | Some("block") => false,
            Some("allow") => true,
            Some(other) => {
                return Err(format!("whenOpenElsewhere: `{other}` is not block or allow").into());
            }
        },
    };
    if let Some(path) = fake {
        let speed = match speed {
            Some(text) => text
                .parse::<f64>()
                .map_err(|_| format!("--fake-speed {text}: not a number"))?,
            None => 1.0,
        };
        let transcript = Transcript::parse(
            &fs::read_to_string(&path).map_err(|error| format!("--fake {path}: {error}"))?,
        )?;
        let fake = AgentSpec {
            id: transcript.header.agent.clone(),
            name: format!("Fake ({})", transcript.header.scenario),
            harness: Some(transcript.header.agent.clone()),
            launcher: Arc::new(Fake { transcript, speed }),
        };
        let fake = Offered {
            spec: fake,
            discovered: false,
        };
        return Ok((vec![fake], settings));
    }
    // A daemon run as a service has a short PATH: programs are also looked for where npm
    // and the harnesses' installers put them.
    let places = places(home);
    let discover = config.discover.unwrap_or(config.agents.is_none());
    let listed = config.agents.unwrap_or_default();
    // Agents are known by their id. A second one with the same id would take the first one's
    // place without a word.
    let mut ids = BTreeSet::new();
    if let Some(twice) = listed.iter().find(|agent| !ids.insert(agent.id.clone())) {
        return Err(format!(
            "{}: two agents have the id `{}`; give each its own",
            path.display(),
            twice.id
        )
        .into());
    }
    let specs: Result<Vec<Offered>, Failure> = listed
        .into_iter()
        .map(|agent| {
            agent.check()?;
            let process = Process {
                command: agent.command,
                args: agent.args,
                env: agent.env,
                show_stderr,
                places: places.clone(),
            };
            let mut spec = match agent.profile.as_deref() {
                Some("claude") => claude(process),
                Some("pi") => {
                    let mut pi = Pi::new(Arc::new(process));
                    pi.model = agent.model;
                    if let Some(seconds) = agent.idle_seconds {
                        pi.idle = Duration::from_secs(seconds);
                    }
                    pi.spec()
                }
                None => AgentSpec {
                    id: String::new(),
                    name: agent.id.clone(),
                    harness: None,
                    launcher: match agent.protocol {
                        Some(2) => Arc::new(process),
                        None | Some(1) => {
                            let mut acp = Acp::new(Arc::new(process));
                            acp.protocol = agent.protocol;
                            Arc::new(acp)
                        }
                        Some(other) => {
                            return Err(format!("protocol: {other} is not 1 or 2").into());
                        }
                    },
                },
                Some(other) => return Err(format!("unknown profile `{other}`").into()),
            };
            if let Some(name) = agent.name {
                spec.name = name;
            }
            spec.id = agent.id;
            Ok(Offered {
                spec,
                discovered: false,
            })
        })
        .collect();
    let mut offered = specs?;
    if discover {
        for harness in catalog::HARNESSES {
            if ids.contains(harness.id) {
                continue;
            }
            let process = Process {
                show_stderr,
                places: places.clone(),
                ..Process::default()
            };
            offered.push(Offered {
                spec: harness.spec(process),
                discovered: true,
            });
        }
    }
    Ok((offered, settings))
}

/// Makes the daemon's folder if it is not there, for its owner only.
///
/// A daemon about to listen also closes a folder that is there and open to others, and says
/// so: the socket inside gives the power to run commands as the owner, and is only made
/// owner-only just after it appears. The other commands leave the folder as they find it.
fn prepare(home: &Path, listening: bool) -> Result<(), Failure> {
    let failed = |error: io::Error| format!("{}: {error}", home.display());
    match fs::metadata(home) {
        Ok(found) => {
            if listening && found.permissions().mode() & 0o077 != 0 {
                fs::set_permissions(home, fs::Permissions::from_mode(0o700)).map_err(failed)?;
                eprintln!(
                    "archipeld: {} was open to other users; now only its owner may enter",
                    home.display()
                );
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(home)
                .map_err(failed)?;
        }
        Err(error) => return Err(failed(error).into()),
    }
    Ok(())
}

/// The whole program: reads the command line, runs until stopped. `addons` is everything
/// compiled into this daemon; `config.json` decides which of them run.
pub async fn main(addons: Vec<Box<dyn Addon>>) -> ExitCode {
    match run(std::env::args().skip(1).collect(), addons).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("archipeld: {error}");
            ExitCode::FAILURE
        }
    }
}

/// [`main`] with the command line given (without the program's name) and the failure
/// returned instead of printed: for a program that reads its own command line first, and
/// for tests. It installs the handlers of SIGINT, SIGTERM and SIGHUP for the whole process,
/// and the `tracing` subscriber that writes the daemon's events to stderr unless the program
/// has installed one of its own.
///
/// # Errors
/// When the command line or the config cannot be meant, when the daemon cannot start, when
/// it ends without having been asked to (a panic in an addon, with what the panic said),
/// or when a second signal stops it before its agents have stopped.
pub async fn run(
    mut args: Vec<String>,
    addons: Vec<Box<dyn Addon>>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    if switch(&mut args, "--help") || switch(&mut args, "-h") {
        print!("{USAGE}");
        return Ok(());
    }
    if switch(&mut args, "--version") {
        println!("archipeld {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    let home = args::home(value(&mut args, "--home")?)?;
    let events = log_filter(value(&mut args, "--log")?)?;
    let ws_addr = value(&mut args, "--ws")?;
    let ws_exposed = switch(&mut args, "--ws-exposed");
    let command = match args.first().map(String::as_str) {
        Some(command @ ("token" | "pair" | "addons" | "agents" | "adapters")) => {
            Some(command.to_owned())
        }
        _ => None,
    };
    if command.is_some() {
        args.remove(0);
    }
    prepare(&home, command.is_none())?;
    match command.as_deref() {
        Some("token") => return token_command(&home, args),
        Some("pair") => return pair_command(&home, args),
        Some("adapters") => return adapters_command(&home, args).await,
        _ => {}
    }
    let mut origins = Vec::new();
    while let Some(origin) = value(&mut args, "--ws-origin")? {
        origins.push(origin);
    }
    if ws_addr.is_none() && (ws_exposed || !origins.is_empty()) {
        return Err(
            "--ws-exposed and --ws-origin are about the WebSocket, which is off without --ws ADDR"
                .into(),
        );
    }
    let ws_addr = ws_addr
        .map(|addr| ws_address(&addr, ws_exposed))
        .transpose()?;
    let (agents, settings) = agents(&home, &mut args)?;
    if let Some(unknown) = args.first() {
        return Err(format!("unknown argument `{unknown}`; try --help").into());
    }
    // A misspelt id would silently leave an addon as it was.
    if let Some(unknown) = settings
        .switches
        .keys()
        .find(|id| addons.iter().all(|addon| addon.info().id != id.as_str()))
    {
        return Err(format!("addons: no addon `{unknown}`; `archipeld addons` lists them").into());
    }
    match command.as_deref() {
        Some("addons") => {
            addons_command(&addons, &settings.switches);
            return Ok(());
        }
        Some("agents") => {
            agents_command(&agents, &places(&home));
            return Ok(());
        }
        _ => {}
    }

    // From here on the daemon runs. What it says of its work is for whoever runs it; what
    // the program itself says (where it listens, why it does not start) is printed as it is.
    write_events(events);
    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        home = %home.display(),
        "archipeld starts"
    );
    let socket = home.join("daemon.sock");
    let local = LocalServer::bind(&socket)?;
    // Everything that can refuse the start comes before the first agent or connection.
    let ws_server = match ws_addr {
        Some(addr) => {
            credentials::owner_token(&home)?;
            let tokens_home = home.clone();
            let authorize: ws::Authorize<Grant> =
                Arc::new(move |presented| credentials::grant(&tokens_home, presented));
            let server = ws::WsServer::bind(addr, authorize)
                .await
                .map_err(|error| format!("--ws {addr}: {error}"))?
                .allow_origins(origins);
            Some(server)
        }
        None => None,
    };
    let log = home.join("log.sqlite");
    // The file is left as it is: it may be all there is of the user's sessions.
    let store = SqliteStore::open(&log).map_err(|error| {
        format!(
            "cannot read the session log {}: {error}. Move the file away to start with an empty log",
            log.display()
        )
    })?;
    let mut builder = Server::builder()
        .store(store)
        .adapters(home.join("adapters"), places(&home));
    builder = builder.act_on_sessions_open_elsewhere(settings.share);
    if let Some(days) = settings.retention_days {
        builder = builder.retention(Duration::from_secs(days.saturating_mul(86_400)));
    }
    if let Some(limit) = settings.start_timeout {
        builder = builder.start_timeout(limit);
    }
    for Offered { spec, discovered } in agents {
        if discovered {
            let found = match spec.launcher.program() {
                Some(Program::Missing(_)) => "not installed",
                _ => "found",
            };
            eprintln!("archipeld: agent `{}` ({}), {found}", spec.id, spec.name);
            builder = builder.discovered_agent(spec);
        } else {
            eprintln!("archipeld: agent `{}` ({})", spec.id, spec.name);
            builder = builder.agent(spec);
        }
    }
    for addon in addons {
        let info = addon.info();
        if switched_on(&info, &settings.switches) {
            eprintln!("archipeld: addon `{}`", info.id);
            builder = builder.addons([addon]);
        }
    }
    let server = builder.start();
    eprintln!("archipeld: listening on {}", socket.display());

    let (links, mut accepted) = mpsc::channel(16);
    if let Some(ws_server) = ws_server {
        eprintln!(
            "archipeld: listening on ws://{} (token in {})",
            ws_server.local_addr()?,
            home.join("ws-token").display()
        );
        tokio::spawn(ws_server.run(links));
    }

    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    // A closed terminal, or a service manager's way to say stop: the turns are ended and the
    // log closed as for the others, where the default would be to die with both open.
    let mut hangup = signal(SignalKind::hangup())?;
    let asked = loop {
        tokio::select! {
            link = local.accept() => match link {
                Ok(link) => server.connect(link),
                Err(error) => {
                    tracing::error!(error = %error, "the local socket is lost");
                    break None;
                }
            },
            Some((link, grant)) = accepted.recv() => match grant {
                Grant::Scope(scope) => server.connect_as(link, scope),
                Grant::Pair(pairing) => {
                    tokio::spawn(serve_pairing(home.clone(), link, pairing));
                }
            },
            // The daemon's task is gone. Listening on would take connections nothing can
            // serve, in a process a service manager takes for a healthy one: it ends, with
            // the reason, and whoever watches it can start it again.
            how = server.ended() => {
                let why = match how {
                    Ended::Panicked(said) => format!("it panicked: {said}"),
                    Ended::Shutdown => "its runtime stopped it".to_owned(),
                };
                let stopped = format!(
                    "the daemon ended without being asked to; {why}. Sessions and their log are as they were at that moment"
                );
                // Its adapters are stopped by now. They get their time to end as below.
                wait_for_adapters().await;
                return Err(stopped.into());
            }
            _ = interrupt.recv() => break Some("SIGINT"),
            _ = terminate.recv() => break Some("SIGTERM"),
            _ = hangup.recv() => break Some("SIGHUP"),
        }
    };
    if let Some(signal) = asked {
        tracing::info!(signal, "asked to stop");
    }
    eprintln!("archipeld: stopping");
    let stopping = async {
        server.shutdown().await;
        wait_for_adapters().await;
    };
    tokio::select! {
        () = stopping => Ok(()),
        // Asked twice: whoever asks does not want to wait for what the first is waiting on.
        _ = interrupt.recv() => Err(IMPATIENT.into()),
        _ = terminate.recv() => Err(IMPATIENT.into()),
        _ = hangup.recv() => Err(IMPATIENT.into()),
    }
}

const IMPATIENT: &str = "stopped at once on a second signal, before the agents had stopped";

/// Gives the adapters the daemon has stopped the time they are allowed to end by themselves.
/// When this program exits, what is left of them is killed: without the wait that would be
/// at once, in the middle of whatever a harness does when it is asked to end. The wait ends
/// as soon as the last adapter has, and a little after their time otherwise.
async fn wait_for_adapters() {
    let limit = archipel_agents::GRACE + Duration::from_secs(1);
    let _ = tokio::time::timeout(limit, archipel_agents::processes_ended()).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_websocket_listens_on_loopback_unless_exposed_is_asked_for() {
        assert!(ws_address("127.0.0.1:7890", false).is_ok());
        assert!(ws_address("[::1]:7890", false).is_ok());
        for reachable in ["0.0.0.0:7890", "192.168.1.20:7890", "[::]:7890"] {
            assert!(ws_address(reachable, false).is_err(), "{reachable}");
            assert!(ws_address(reachable, true).is_ok(), "{reachable}");
        }
        assert!(ws_address("localhost", false).is_err());
    }

    async fn soon<T>(wait: impl Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(10), wait)
            .await
            .expect("within 10 seconds")
    }

    #[tokio::test]
    async fn a_pairing_connection_ends_with_the_time_of_its_code() {
        let home = std::env::temp_dir().join(format!("archipeld-serve-{}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        fs::create_dir_all(&home).unwrap();
        let code = credentials::add_pairing(&home, Scope::Observe, "phone", 10).unwrap();
        let Some(Grant::Pair(mut pairing)) = credentials::grant(&home, &format!("pair:{code}"))
        else {
            panic!("the code is good");
        };
        // As if the connection had been let in just before the code's time was over.
        pairing.expires_at = credentials::now() + 300;
        let (served, mut app) = Link::pair();
        let serving = tokio::spawn(serve_pairing(home.clone(), served, pairing));

        let other = json!({"jsonrpc": "2.0", "id": 1, "method": "session/new", "params": {}});
        app.tx.send(other).await.unwrap();
        let refused = soon(app.rx.recv()).await.expect("an answer");
        assert_eq!(refused["error"]["code"], json!(-32003));

        // Nothing more is asked. The connection is closed all the same, without a token.
        assert_eq!(soon(app.rx.recv()).await, None);
        soon(serving).await.unwrap();
        assert!(credentials::tokens(&home).unwrap().is_empty());
        fs::remove_dir_all(&home).unwrap();
    }
}
