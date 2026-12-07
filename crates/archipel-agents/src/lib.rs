//! Starting adapters and talking to them.
//!
//! An agent is described by an [`AgentSpec`]. Its [`Launcher`] starts the adapter and returns a
//! [`Link`] of JSON-RPC messages: [`Process`] runs a program and uses its stdin and stdout,
//! [`Fake`] replays a recorded session without any program.
//!
//! The daemon speaks ACP v2. [`v1::Acp`] stands in front of an adapter that may speak v1
//! instead, and translates if it does. [`pi::Pi`] is the Pi profile: that translation, plus one
//! `pi-acp` process per session. What a harness says in a way of its own is not put right
//! here but by addons (`crates/archipel-addons`).

pub mod catalog;
pub mod fake;
pub mod install;
pub mod pi;
mod registry;
pub mod v1;

use archipel_core::transcript::Transcript;
use archipel_transport::{Closed, Link, MAX_MESSAGE, watched_lines};
use serde_json::{Value, json};
use std::{
    any::Any,
    collections::BTreeMap,
    ffi::OsString,
    io,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::{Notify, oneshot, watch};

/// A started adapter.
pub struct Running {
    pub link: Link,
    /// Whatever keeps the adapter alive. Dropping it stops the adapter. For an adapter that
    /// is a program ([`Process`]) it is a [`Lifeline`], which can also say why the adapter
    /// stopped by itself.
    pub guard: Option<Box<dyn Any + Send>>,
}

/// What keeps an adapter process alive: the [`Running::guard`] of a [`Process`]. Dropping it
/// stops the adapter. While it is kept, it says why the adapter's link closed, when that
/// was not asked for.
pub struct Lifeline {
    _stop: oneshot::Sender<()>,
    why: watch::Receiver<Option<String>>,
}

impl Lifeline {
    /// Waits until the adapter has stopped by itself or its link has failed, and says why:
    /// how the program ended and the last it printed on stderr, or what was wrong with
    /// what it sent. `None` when the adapter was stopped by dropping this.
    ///
    /// A link closes a moment before its reason is known, since the program has to be seen
    /// to end and its last words read. Whoever reports the closing waits for this, briefly.
    pub fn ended(&self) -> impl Future<Output = Option<String>> + Send + 'static {
        let mut why = self.why.clone();
        async move {
            let known = why.wait_for(Option::is_some).await;
            known.ok().and_then(|why| why.clone())
        }
    }
}

/// Starts an adapter.
pub trait Launcher: Send + Sync {
    /// Starts the adapter. Called inside a tokio runtime.
    ///
    /// # Errors
    /// When the adapter cannot be started.
    fn launch(&self) -> io::Result<Running>;

    /// Another process of the harness, not started by this daemon, that has the session open
    /// right now. The default says there is none, for harnesses that offer no way to know.
    ///
    /// The daemon asks for every session it lists and at every request, on the task that
    /// does everything else. So an answer has to be cheap, and may be a moment old.
    fn elsewhere(&self, _session_id: &str) -> Option<Elsewhere> {
        None
    }

    /// The program the adapter runs, and whether it is there, found without starting
    /// anything. `None` for an adapter that is not a program, or that cannot tell.
    ///
    /// The daemon asks when apps list the agents and before it starts one, so that a missing
    /// program is reported as such without a failed start. An answer looks at the disk and
    /// nothing else.
    fn program(&self) -> Option<Program> {
        None
    }
}

/// Where an adapter's program is, as [`Launcher::program`] says it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Program {
    /// Found at this path.
    Found(PathBuf),
    /// Not found: neither on the `PATH` it would be started with, nor in the other places
    /// it is looked for. Holds the command as it was given.
    Missing(String),
}

/// A process outside the daemon that has a session open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Elsewhere {
    pub pid: u32,
    /// What the process says it is doing, such as `busy` or `idle`.
    pub status: Option<String>,
    /// How the process was started, such as `cli`.
    pub client: Option<String>,
}

/// One agent the daemon can start.
#[derive(Clone)]
pub struct AgentSpec {
    /// Stable id used by clients, such as `claude`.
    pub id: String,
    /// Name shown to users.
    pub name: String,
    /// Which harness this is, such as `claude` or `pi`, for addons that are about one harness.
    /// `None` for a plain ACP adapter.
    pub harness: Option<String>,
    pub launcher: Arc<dyn Launcher>,
}

/// An adapter that is a program speaking ACP on its stdin and stdout.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Process {
    pub command: String,
    pub args: Vec<String>,
    /// Added to the daemon's own environment.
    pub env: BTreeMap<String, String>,
    /// Show everything the adapter prints on stderr. Without it only the last of it is
    /// shown, and only when the adapter stops by itself with a failure.
    pub show_stderr: bool,
    /// Folders to look in for a bare command that is not on the `PATH`, such as
    /// [`catalog::places`]. A daemon run as a service gets a short `PATH`, without the
    /// folders where npm and the harnesses' installers put their programs. A program found
    /// here is started with its folder first on its `PATH`, and every adapter gets these
    /// folders after the rest of its `PATH`: what it runs in turn (`node` for an npm adapter,
    /// the harness's own program) may be in any of them, and not next to it.
    pub places: Vec<PathBuf>,
}

impl Launcher for Process {
    fn launch(&self) -> io::Result<Running> {
        self.start(Arc::new(|line| {
            tracing::warn!(reason = %line, "an adapter's program ended with a failure");
        }))
    }

    fn program(&self) -> Option<Program> {
        Some(match self.locate() {
            Some((found, _)) => Program::Found(found),
            None => Program::Missing(self.command.clone()),
        })
    }
}

/// Told why an adapter stopped, when it stopped by itself and not well.
type Report = Arc<dyn Fn(String) + Send + Sync>;

/// How long a stopped adapter has to end by itself before it is killed.
pub const GRACE: Duration = Duration::from_secs(2);

/// The adapter processes of this program that have not ended yet, stopped or not.
static PROCESSES: AtomicUsize = AtomicUsize::new(0);
static PROCESS_ENDED: Notify = Notify::const_new();

/// One adapter process, counted from its start until it has ended or been killed.
struct Counted;

impl Counted {
    fn new() -> Self {
        PROCESSES.fetch_add(1, Ordering::SeqCst);
        Self
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        PROCESSES.fetch_sub(1, Ordering::SeqCst);
        PROCESS_ENDED.notify_waiters();
    }
}

/// Waits until none of the adapter processes this program started ([`Process`]) is left:
/// each has ended by itself, or was stopped and has ended or been killed after [`GRACE`].
///
/// For a program that is about to exit. A stopped adapter is asked to end and killed only
/// after [`GRACE`], by a task: a program that exits right after it stopped its daemon ends
/// that task, and the adapter is killed at once, with no time to end what it was doing.
/// Waiting for this first, for a little longer than [`GRACE`] at most, gives it that time.
///
/// It counts every adapter process of the program, so with two daemons in one program it
/// waits for the adapters of both.
pub async fn processes_ended() {
    loop {
        let ended = PROCESS_ENDED.notified();
        tokio::pin!(ended);
        // Listening before the count is read, so that an end in between is not missed.
        ended.as_mut().enable();
        if PROCESSES.load(Ordering::SeqCst) == 0 {
            return;
        }
        ended.await;
    }
}

/// How much of what an adapter last printed on stderr is kept, to say why it stopped.
const LAST_WORDS: usize = 2048;

impl Process {
    /// The `PATH` the program is started with: the one given in `env`, or the daemon's.
    fn path(&self) -> OsString {
        self.env
            .get("PATH")
            .map(OsString::from)
            .or_else(|| std::env::var_os("PATH"))
            .unwrap_or_default()
    }

    /// Where the program is, and whether it was found in one of [`Process::places`] rather
    /// than on the `PATH`. A command with a folder in it is only looked for there.
    fn locate(&self) -> Option<(PathBuf, bool)> {
        find(&self.command, &self.path(), &self.places)
    }

    fn start(&self, report: Report) -> io::Result<Running> {
        let placed = self.locate().filter(|(_, placed)| *placed);
        let mut command = match &placed {
            Some((found, _)) => tokio::process::Command::new(found),
            None => tokio::process::Command::new(&self.command),
        };
        command.args(&self.args).envs(&self.env);
        let first = placed.as_ref().and_then(|(found, _)| found.parent());
        if first.is_some() || !self.places.is_empty() {
            let rest = self.path();
            let path = std::env::join_paths(
                first
                    .map(Path::to_owned)
                    .into_iter()
                    .chain(std::env::split_paths(&rest))
                    .chain(self.places.iter().cloned()),
            )
            .map_err(io::Error::other)?;
            command.env("PATH", path);
        }
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(if self.show_stderr {
                Stdio::inherit()
            } else {
                Stdio::piped()
            })
            .kill_on_drop(true);
        // A group of its own, so that what the adapter starts (the harness, the harness's
        // commands) can be stopped with it.
        #[cfg(unix)]
        command.process_group(0);
        let mut child = command
            .spawn()
            .map_err(|error| io::Error::new(error.kind(), format!("{}: {error}", self.command)))?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(io::Error::other("the adapter has no stdin or stdout"));
        };
        tracing::debug!(
            command = %self.command,
            pid = child.id(),
            "an adapter's program was started"
        );
        let said = Arc::new(Mutex::new(Vec::new()));
        let listening = child.stderr.take().map(|stderr| {
            let said = said.clone();
            tokio::spawn(async move { keep_last_words(stderr, &said).await })
        });
        let (stop, dropped) = oneshot::channel::<()>();
        let (reason, why) = watch::channel(None);
        let (link, ends) = watched_lines(stdout, stdin);
        let name = self.command.clone();
        let counted = Counted::new();
        tokio::spawn(async move {
            // Dropped last, when nothing of the adapter is left: see `processes_ended`.
            let _counted = counted;
            let group = Group(child.id());
            let mut reading = ends.reading;
            let mut dropped = dropped;
            // What was wrong with the link, if it closed for another reason than the
            // program ending.
            let mut fault = None;
            let ended = loop {
                tokio::select! {
                    status = child.wait() => break Some(status),
                    _ = &mut dropped => break None,
                    closed = &mut reading, if fault.is_none() => {
                        fault = Some(match closed {
                            Ok(Closed::TooLong) => format!(
                                "{name} sent a message of more than {MAX_MESSAGE} bytes, so its link was closed"
                            ),
                            Ok(Closed::Failed(error)) => {
                                format!("what {name} sends could not be read: {error}")
                            }
                            // It closed its output, which a program does when it ends, or
                            // the daemon let go of the link. Either shows above.
                            _ => String::new(),
                        });
                        if let Some(fault) = fault.as_deref().filter(|fault| !fault.is_empty()) {
                            tracing::warn!(
                                command = %name,
                                reason = fault,
                                "an adapter's link was closed while its program runs"
                            );
                            reason.send_replace(Some(fault.to_owned()));
                        }
                    }
                }
            };
            match ended {
                Some(status) => {
                    // It stopped by itself. Say why, if it left a reason.
                    if let Some(listening) = listening {
                        let _ = tokio::time::timeout(Duration::from_millis(200), listening).await;
                    }
                    let (well, how) = match status {
                        Ok(status) => (status.success(), status.to_string()),
                        Err(error) => (false, error.to_string()),
                    };
                    tracing::debug!(
                        command = %name,
                        status = %how,
                        "an adapter's program ended by itself"
                    );
                    let said = said.lock().map(|said| said.clone()).unwrap_or_default();
                    let words = last_words(&name, &how, &said);
                    if !well {
                        report(words.clone());
                    }
                    reason.send_if_modified(|why| {
                        // A fault of the link is the earlier and the truer reason.
                        let first = why.is_none();
                        if first {
                            *why = Some(words);
                        }
                        first
                    });
                }
                None => {
                    tracing::debug!(command = %name, "an adapter's program is asked to end");
                    group.signal(false);
                    if tokio::time::timeout(GRACE, child.wait()).await.is_err() {
                        tracing::warn!(
                            command = %name,
                            seconds = GRACE.as_secs(),
                            "an adapter's program did not end when asked: it is killed, with everything it started"
                        );
                    }
                }
            }
            // Dropping `group` kills whatever is left of it, here or when the runtime ends.
        });
        Ok(Running {
            link,
            guard: Some(Box::new(Lifeline { _stop: stop, why })),
        })
    }
}

/// Reads an adapter's stderr to its end and keeps the last of it.
async fn keep_last_words(mut stderr: tokio::process::ChildStderr, said: &Mutex<Vec<u8>>) {
    use tokio::io::AsyncReadExt as _;
    let mut buffer = [0u8; 1024];
    while let Ok(read) = stderr.read(&mut buffer).await {
        if read == 0 {
            return;
        }
        let Ok(mut said) = said.lock() else { return };
        said.extend_from_slice(&buffer[..read]);
        let extra = said.len().saturating_sub(LAST_WORDS);
        said.drain(..extra);
    }
}

fn last_words(command: &str, status: &str, said: &[u8]) -> String {
    let said = String::from_utf8_lossy(said);
    match said.trim() {
        "" => format!("{command} stopped ({status}) and said nothing on stderr"),
        said => format!("{command} stopped ({status}). The last it said on stderr:\n{said}"),
    }
}

/// The process group of a started adapter. Dropping it kills what is left of the group:
/// `kill_on_drop` alone reaches the adapter and not what the adapter started.
struct Group(Option<u32>);

impl Group {
    /// Asks the whole group to end, or kills it.
    fn signal(&self, kill: bool) {
        #[cfg(unix)]
        if let Some(group) = self
            .0
            .and_then(|id| i32::try_from(id).ok())
            .and_then(rustix::process::Pid::from_raw)
        {
            let signal = if kill {
                rustix::process::Signal::KILL
            } else {
                rustix::process::Signal::TERM
            };
            let _ = rustix::process::kill_process_group(group, signal);
        }
        #[cfg(not(unix))]
        let _ = kill;
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        self.signal(true);
    }
}

/// An adapter that replays a recorded session. See [`fake::replay`].
#[derive(Debug, Clone)]
pub struct Fake {
    pub transcript: Transcript,
    /// 1.0 replays at the recorded pace, 10.0 ten times faster, 0.0 without waiting.
    pub speed: f64,
}

impl Launcher for Fake {
    fn launch(&self) -> io::Result<Running> {
        let (ours, theirs) = Link::pair();
        tokio::spawn(fake::replay(self.transcript.clone(), self.speed, theirs));
        Ok(Running {
            link: ours,
            guard: None,
        })
    }
}

/// The Claude Code profile: `claude-agent-acp`, driven over ACP v2.
///
/// `process` starts the adapter, for example `claude-agent-acp` with no arguments, or `node`
/// with the path of its `dist/index.js`.
#[must_use]
pub fn claude(mut process: Process) -> AgentSpec {
    // Without this the adapter sends no reasoning (docs/research/11).
    process
        .env
        .entry("CLAUDE_CODE_THINKING_DISPLAY".to_owned())
        .or_insert_with(|| "summarized".to_owned());
    AgentSpec {
        id: "claude".to_owned(),
        name: "Claude Code".to_owned(),
        harness: Some("claude".to_owned()),
        launcher: Arc::new(Claude {
            process,
            registry: Claude::default_registry(),
        }),
    }
}

/// Claude Code's adapter, plus a look at Claude Code's own record of its running processes.
#[derive(Debug, Clone)]
pub struct Claude {
    pub process: Process,
    /// The directory where every Claude Code process writes `<pid>.json` with the session it
    /// has open. This is Claude Code's own layout (seen in 2.1.330), not a documented
    /// interface: if it is missing or changes, the answer is "nobody else", not an error.
    pub registry: std::path::PathBuf,
}

impl Claude {
    /// `$CLAUDE_CONFIG_DIR/sessions`, or `~/.claude/sessions`.
    #[must_use]
    pub fn default_registry() -> std::path::PathBuf {
        std::env::var_os("CLAUDE_CONFIG_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| {
                std::path::PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
                    .join(".claude")
            })
            .join("sessions")
    }
}

impl Launcher for Claude {
    fn launch(&self) -> io::Result<Running> {
        self.process.launch()
    }

    fn elsewhere(&self, session_id: &str) -> Option<Elsewhere> {
        registry::look(&self.registry).get(session_id).cloned()
    }

    fn program(&self) -> Option<Program> {
        self.process.program()
    }
}

/// Where the program `command` is: on `path` (a `PATH` value), else in one of `places`, and
/// whether it was found in one of `places`. A command with a folder in it is only looked for
/// there. This looks at the disk and runs nothing.
#[must_use]
pub fn find(command: &str, path: &std::ffi::OsStr, places: &[PathBuf]) -> Option<(PathBuf, bool)> {
    let program = Path::new(command);
    if program.components().count() > 1 {
        return executable(program).then(|| (program.to_owned(), false));
    }
    let on_path = std::env::split_paths(path).map(|dir| (dir, false));
    let elsewhere = places.iter().map(|dir| (dir.clone(), true));
    on_path
        .chain(elsewhere)
        .map(|(dir, placed)| (dir.join(program), placed))
        .find(|(candidate, _)| executable(candidate))
}

/// Whether `path` is a file that may be run.
fn executable(path: &Path) -> bool {
    let Ok(found) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        found.is_file() && found.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        found.is_file()
    }
}

/// What the daemon sends as `initialize` params to an adapter.
#[must_use]
pub fn initialize_params() -> Value {
    json!({
        "protocolVersion": 2,
        "info": {"name": "archipel", "version": env!("CARGO_PKG_VERSION")},
        // `session.promptSuggestions`: an adapter that predicts the user's next prompt may send it
        // (`prompt_suggestions_update`, which the apps keep as the session's `promptSuggestions`).
        "capabilities": {
            "elicitation": {"form": {}, "url": {}},
            "session": {"promptSuggestions": {}},
        },
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn shell(script: &str) -> Process {
        Process {
            command: "sh".to_owned(),
            args: vec!["-c".to_owned(), script.to_owned()],
            ..Process::default()
        }
    }

    #[tokio::test]
    async fn an_adapter_that_stops_by_itself_leaves_its_reason() {
        let (reasons, mut reason) = tokio::sync::mpsc::unbounded_channel();
        let report: Report = Arc::new(move |line| {
            let _ = reasons.send(line);
        });
        let _running = shell("echo starting >&2; echo no such model >&2; exit 3")
            .start(report)
            .unwrap();
        let reason = tokio::time::timeout(Duration::from_secs(10), reason.recv())
            .await
            .expect("a reason within 10 seconds")
            .unwrap();
        assert!(reason.contains("exit status: 3"), "{reason}");
        assert!(reason.ends_with("starting\nno such model"), "{reason}");
    }

    /// The guard of a started adapter, which says why it stopped.
    fn lifeline(running: &Running) -> &Lifeline {
        let guard = running.guard.as_ref().expect("a guard");
        guard.downcast_ref().expect("a process has a lifeline")
    }

    #[tokio::test]
    async fn the_lifeline_of_an_adapter_says_why_it_stopped_or_why_its_link_closed() {
        let quiet: Report = Arc::new(|_| {});
        let soon = |ended| tokio::time::timeout(Duration::from_secs(10), ended);

        // It ended by itself, badly or well: the status and its last words.
        let running = shell("echo no such model >&2; exit 3")
            .start(quiet.clone())
            .unwrap();
        let why = soon(lifeline(&running).ended()).await.unwrap().unwrap();
        assert!(why.contains("exit status: 3"), "{why}");
        assert!(why.ends_with("no such model"), "{why}");
        let running = shell("exit 0").start(quiet.clone()).unwrap();
        let why = soon(lifeline(&running).ended()).await.unwrap().unwrap();
        assert!(why.contains("exit status: 0"), "{why}");

        // It runs on, and sent a line no link takes: that is why the link closed.
        let endless = format!(
            "head -c {} /dev/zero | tr '\\0' a; sleep 300",
            MAX_MESSAGE + 1
        );
        let mut running = shell(&endless).start(quiet.clone()).unwrap();
        let why = soon(lifeline(&running).ended()).await.unwrap().unwrap();
        assert!(why.contains("sent a message of more than"), "{why}");
        let closed = tokio::time::timeout(Duration::from_secs(10), running.link.rx.recv());
        assert_eq!(closed.await.unwrap(), None);

        // One that was stopped has no reason of its own.
        let running = shell("sleep 300").start(quiet).unwrap();
        let ended = lifeline(&running).ended();
        drop(running);
        assert_eq!(soon(ended).await.unwrap(), None);
    }

    #[tokio::test]
    async fn stopping_an_adapter_stops_what_it_started_even_if_it_will_not_end() {
        let (reasons, mut reason) = tokio::sync::mpsc::unbounded_channel();
        let report: Report = Arc::new(move |line| {
            let _ = reasons.send(line);
        });
        // The adapter and the program it starts both ignore being asked to end.
        let mut running = shell(r#"trap '' TERM; sleep 300 & echo "{\"started\": $!}"; wait"#)
            .start(report)
            .unwrap();
        let said = tokio::time::timeout(Duration::from_secs(10), running.link.rx.recv())
            .await
            .expect("the adapter speaks within 10 seconds")
            .unwrap();
        let started = said["started"].as_u64().unwrap().to_string();
        let runs = || {
            std::process::Command::new("ps")
                .args(["-o", "pid=", "-p", &started])
                .output()
                .is_ok_and(|output| output.status.success())
        };
        assert!(runs());

        drop(running.guard);
        let asked = std::time::Instant::now();
        while runs() {
            assert!(asked.elapsed() < Duration::from_secs(10), "it still runs");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(asked.elapsed() >= GRACE / 2, "it was given time to end");
        assert!(
            reason.try_recv().is_err(),
            "a stop that was asked for is no fault"
        );
    }
}
