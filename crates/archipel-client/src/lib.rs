//! A client's connection to the daemon.
//!
//! [`Connection`] sends requests and hands out what the daemon sends. What a client holds for a
//! session, and how the daemon's messages change it, is [`archipel_core::mirror::Mirror`].

pub mod args;

use archipel_transport::{Link, local, ws};
pub use args::{option, switch};
use serde_json::{Value, json};
use std::{collections::VecDeque, fmt, io, path::PathBuf, time::Duration};
use tokio::time::Instant;

/// The version of archipel this was built from. Releases are tagged `v` and this, and the
/// programs print it with `--version`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// How many messages [`Connection::call`] keeps for [`Connection::next`] while it waits for
/// its answer. With more than that waiting, the answer is not coming.
pub const MAX_BACKLOG: usize = 65_536;

/// Where a daemon listens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Endpoint {
    /// The local socket of a daemon on this machine.
    Local(PathBuf),
    /// A WebSocket address such as `ws://127.0.0.1:7890`, with the daemon's token.
    Ws { url: String, token: String },
    /// A command whose stdin and stdout carry the messages, such as
    /// `ssh host archipel connect --stdio`. It is run through `sh -c`.
    Command(String),
}

impl Endpoint {
    /// Reads where the daemon is from command-line arguments, removing those it uses:
    /// `--home DIR`, `--socket PATH`, `--ws URL` with `--token TOKEN` or `--token-file PATH`,
    /// or `--via COMMAND`.
    /// The default is the socket in `$ARCHIPEL_HOME` or `~/.archipel`.
    ///
    /// # Errors
    /// When an option has no value, when a token is given without `--ws`, when the token is
    /// empty or its file cannot be read, and when the daemon's folder is needed and nothing
    /// says where it is.
    pub fn from_args(args: &mut Vec<String>) -> io::Result<Self> {
        let home = args::value(args, "--home")?;
        if let Some(command) = args::value(args, "--via")? {
            return Ok(Self::Command(command));
        }
        let socket = args::value(args, "--socket")?;
        let token = args::value(args, "--token")?;
        let token_file = args::value(args, "--token-file")?;
        let invalid = |why: String| io::Error::new(io::ErrorKind::InvalidInput, why);
        let Some(url) = args::value(args, "--ws")? else {
            if token.is_some() || token_file.is_some() {
                return Err(invalid(
                    "a token is for a WebSocket address: give --ws URL with it".to_owned(),
                ));
            }
            return Ok(Self::Local(match socket {
                Some(socket) => PathBuf::from(socket),
                None => args::home(home)?.join("daemon.sock"),
            }));
        };
        let token = match (token, token_file) {
            (Some(token), _) => token,
            (None, file) => {
                let path = match file {
                    Some(file) => PathBuf::from(file),
                    None => args::home(home)?.join("ws-token"),
                };
                let read = std::fs::read_to_string(&path).map_err(|error| {
                    io::Error::new(error.kind(), format!("{}: {error}", path.display()))
                })?;
                if read.trim().is_empty() {
                    return Err(invalid(format!("{}: the file is empty", path.display())));
                }
                read.trim().to_owned()
            }
        };
        if token.is_empty() {
            return Err(invalid("the token is empty".to_owned()));
        }
        Ok(Self::Ws { url, token })
    }
}

#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// The connection could not be opened.
    Connect(io::Error),
    /// The connection closed: the daemon went away, or what carried the connection did.
    Closed,
    /// The daemon or the agent refused the request.
    Refused { code: i64, message: String },
    /// No answer came within the time set with [`Connection::set_timeout`].
    TimedOut(Duration),
    /// More than [`MAX_BACKLOG`] other messages arrived while waiting for an answer.
    Flooded,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Connect(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                write!(f, "the daemon refused the connection: {error}")
            }
            Self::Connect(error) => write!(f, "cannot reach the daemon: {error}"),
            Self::Closed => write!(f, "the connection to the daemon closed"),
            Self::Refused { code, message } => write!(f, "{message} ({code})"),
            Self::TimedOut(after) => {
                write!(
                    f,
                    "the daemon did not answer within {} s",
                    after.as_secs_f32()
                )
            }
            Self::Flooded => write!(
                f,
                "{MAX_BACKLOG} messages arrived while waiting for an answer, and no answer"
            ),
        }
    }
}

impl std::error::Error for Error {}

/// An open connection to the daemon.
#[derive(Debug)]
pub struct Connection {
    link: Link,
    next_id: u64,
    /// Messages that arrived while waiting for a response, oldest first.
    backlog: VecDeque<Value>,
    /// How long [`call`](Self::call) waits for its answer. `None`: as long as it takes.
    timeout: Option<Duration>,
    /// The command that carries the connection, if any. Stopped when this is dropped.
    carrier: Option<tokio::process::Child>,
}

impl Connection {
    /// Connects and introduces the client under `name`. Returns the daemon's `initialize` result.
    ///
    /// It waits as long as the daemon takes, which can be a while when it starts its first
    /// agent for the occasion. [`open_within`](Self::open_within) sets a limit.
    ///
    /// # Errors
    /// When the daemon cannot be reached or refuses the connection.
    pub async fn open(endpoint: &Endpoint, name: &str) -> Result<(Self, Value), Error> {
        Self::open_within(endpoint, name, None).await
    }

    /// [`open`](Self::open), giving up when connecting or any later request takes longer than
    /// `timeout`. See [`set_timeout`](Self::set_timeout).
    ///
    /// # Errors
    /// When the daemon cannot be reached in that time or refuses the connection.
    pub async fn open_within(
        endpoint: &Endpoint,
        name: &str,
        timeout: Option<Duration>,
    ) -> Result<(Self, Value), Error> {
        let mut carrier = None;
        let connecting = async {
            match endpoint {
                Endpoint::Local(path) => local::connect(path).await,
                Endpoint::Ws { url, token } => ws::connect(url, token).await,
                Endpoint::Command(command) => {
                    let spawned = tokio::process::Command::new("sh")
                        .arg("-c")
                        .arg(command)
                        .stdin(std::process::Stdio::piped())
                        .stdout(std::process::Stdio::piped())
                        .kill_on_drop(true)
                        .spawn();
                    spawned.and_then(|mut child| {
                        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take())
                        else {
                            return Err(io::Error::other("the command has no stdin or stdout"));
                        };
                        carrier = Some(child);
                        Ok(archipel_transport::lines(stdout, stdin))
                    })
                }
            }
        };
        let link = match timeout {
            Some(limit) => tokio::time::timeout(limit, connecting)
                .await
                .map_err(|_| Error::TimedOut(limit))?,
            None => connecting.await,
        }
        .map_err(Error::Connect)?;
        let mut connection = Self {
            link,
            next_id: 1,
            backlog: VecDeque::new(),
            timeout,
            carrier,
        };
        let hello = json!({
            "protocolVersion": 2,
            "info": {"name": name, "version": env!("CARGO_PKG_VERSION")},
            "capabilities": {"elicitation": {"form": {}, "url": {}}},
        });
        match connection.call("initialize", hello).await {
            Ok(welcome) => Ok((connection, welcome)),
            Err(Error::Closed) => Err(connection.carrier_ended().await),
            Err(error) => Err(error),
        }
    }

    /// Why the connection closed before the daemon said anything. A command that carries the
    /// connection and has ended (`ssh` that could not log in, a misspelt program) is the
    /// reason, and not a daemon that closed anything.
    async fn carrier_ended(&mut self) -> Error {
        let Some(carrier) = &mut self.carrier else {
            return Error::Closed;
        };
        match tokio::time::timeout(Duration::from_secs(1), carrier.wait()).await {
            Ok(Ok(status)) => Error::Connect(io::Error::other(format!(
                "the command that carries the connection ended ({status}) before the daemon answered"
            ))),
            _ => Error::Closed,
        }
    }

    /// Sets how long [`call`](Self::call) waits for its answer. `None`, the default, waits as
    /// long as it takes: some requests are slow by nature, such as one that starts an agent.
    pub fn set_timeout(&mut self, timeout: Option<Duration>) {
        self.timeout = timeout;
    }

    /// Sends a request and waits for its result. Other messages that arrive meanwhile are kept
    /// for [`next`](Self::next), up to [`MAX_BACKLOG`] of them.
    ///
    /// # Errors
    /// When the request is refused, the connection closes, or the answer does not come in the
    /// time set. An answer that comes after that is handed out by [`next`](Self::next).
    pub async fn call(&mut self, method: &str, params: Value) -> Result<Value, Error> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await?;
        let deadline = self.timeout.map(|limit| (Instant::now() + limit, limit));
        loop {
            let message = match deadline {
                Some((deadline, limit)) => tokio::time::timeout_at(deadline, self.link.rx.recv())
                    .await
                    .map_err(|_| Error::TimedOut(limit))?,
                None => self.link.rx.recv().await,
            }
            .ok_or(Error::Closed)?;
            if message.get("method").is_some() || message.get("id") != Some(&json!(id)) {
                if self.backlog.len() >= MAX_BACKLOG {
                    return Err(Error::Flooded);
                }
                self.backlog.push_back(message);
                continue;
            }
            return match message.get("error").filter(|error| !error.is_null()) {
                Some(error) => Err(Error::Refused {
                    code: error["code"].as_i64().unwrap_or_default(),
                    message: error["message"].as_str().unwrap_or("refused").to_owned(),
                }),
                None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
            };
        }
    }

    /// The next message from the daemon, or `None` when the connection is closed.
    pub async fn next(&mut self) -> Option<Value> {
        match self.backlog.pop_front() {
            Some(message) => Some(message),
            None => self.link.rx.recv().await,
        }
    }

    /// Answers a request from the agent, such as an approval.
    ///
    /// # Errors
    /// When the connection is closed.
    pub async fn answer(&mut self, request_id: &Value, result: Value) -> Result<(), Error> {
        self.send(json!({"jsonrpc": "2.0", "id": request_id, "result": result}))
            .await
    }

    /// Refuses a request from the daemon, such as a call to a method an extension lacks.
    ///
    /// # Errors
    /// When the connection is closed.
    pub async fn refuse(&mut self, request_id: &Value, message: &str) -> Result<(), Error> {
        let error = json!({"code": -32601, "message": message});
        self.send(json!({"jsonrpc": "2.0", "id": request_id, "error": error}))
            .await
    }

    /// Sends a notification, such as `session/cancel`.
    ///
    /// # Errors
    /// When the connection is closed.
    pub async fn notify(&mut self, method: &str, params: Value) -> Result<(), Error> {
        self.send(json!({"jsonrpc": "2.0", "method": method, "params": params}))
            .await
    }

    /// Sends a message as it is. For a client that sends several requests at once and matches
    /// the responses itself, as they come out of [`next`](Self::next): give such requests ids
    /// that [`call`](Self::call) does not use, which counts up from 1.
    ///
    /// # Errors
    /// When the connection is closed.
    pub async fn send(&mut self, message: Value) -> Result<(), Error> {
        self.link.tx.send(message).await.map_err(|_| Error::Closed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A connection whose other end the test holds.
    fn connection() -> (Connection, Link) {
        let (ours, theirs) = Link::pair();
        let connection = Connection {
            link: ours,
            next_id: 1,
            backlog: VecDeque::new(),
            timeout: None,
            carrier: None,
        };
        (connection, theirs)
    }

    fn words(line: &str) -> Vec<String> {
        line.split(' ').map(str::to_owned).collect()
    }

    #[tokio::test(start_paused = true)]
    async fn a_call_gives_up_after_the_time_set_and_keeps_what_else_arrived() {
        let (mut connection, mut daemon) = connection();
        connection.set_timeout(Some(Duration::from_secs(5)));
        daemon.tx.send(json!({"method": "note"})).await.unwrap();
        let failed = connection.call("slow", json!({})).await.unwrap_err();
        assert!(matches!(failed, Error::TimedOut(after) if after.as_secs() == 5));
        assert_eq!(daemon.rx.recv().await.unwrap()["method"], "slow");
        assert_eq!(connection.next().await, Some(json!({"method": "note"})));

        // The next call has its own id and its own time.
        let answering = tokio::spawn(async move {
            let request = daemon.rx.recv().await.unwrap();
            let answer = json!({"id": request["id"], "result": {"ok": true}, "error": null});
            daemon.tx.send(answer).await.unwrap();
            daemon
        });
        let answered = connection.call("quick", json!({})).await.unwrap();
        assert_eq!(answered, json!({"ok": true}));
        drop(answering.await.unwrap());
    }

    #[tokio::test]
    async fn a_call_ends_when_too_much_else_arrives_instead_of_keeping_it_all() {
        let (mut connection, daemon) = connection();
        let flooding = tokio::spawn(async move {
            for n in 0..=MAX_BACKLOG {
                if daemon
                    .tx
                    .send(json!({"method": "note", "n": n}))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            daemon
        });
        let waited = tokio::time::timeout(
            Duration::from_secs(30),
            connection.call("anything", json!({})),
        )
        .await
        .expect("it ends");
        assert!(matches!(waited, Err(Error::Flooded)), "{waited:?}");
        assert_eq!(connection.backlog.len(), MAX_BACKLOG);
        drop(connection);
        drop(flooding.await.unwrap());
    }

    #[test]
    fn where_the_daemon_is_comes_from_the_arguments_and_what_is_wrong_is_said() {
        let mut args = words("--socket /s/daemon.sock sessions");
        assert_eq!(
            Endpoint::from_args(&mut args).unwrap(),
            Endpoint::Local("/s/daemon.sock".into())
        );
        assert_eq!(args, words("sessions"));

        let mut args = words("--home /h show abc");
        assert_eq!(
            Endpoint::from_args(&mut args).unwrap(),
            Endpoint::Local("/h/daemon.sock".into())
        );
        assert_eq!(args, words("show abc"));

        let mut args = words("--ws ws://127.0.0.1:1 --token t0ken agents");
        assert_eq!(
            Endpoint::from_args(&mut args).unwrap(),
            Endpoint::Ws {
                url: "ws://127.0.0.1:1".into(),
                token: "t0ken".into()
            }
        );
        assert_eq!(args, words("agents"));

        let mut args = vec!["--via".to_owned(), "ssh host archipel".to_owned()];
        assert_eq!(
            Endpoint::from_args(&mut args).unwrap(),
            Endpoint::Command("ssh host archipel".into())
        );

        // An option without its value is not read as absent.
        for line in [
            "sessions --ws",
            "sessions --socket",
            "--token x sessions --home",
        ] {
            let refused = Endpoint::from_args(&mut words(line)).unwrap_err();
            assert_eq!(refused.kind(), io::ErrorKind::InvalidInput, "{line}");
        }
        // A token goes with a WebSocket address, and is not empty.
        let alone = Endpoint::from_args(&mut words("--socket /s --token x sessions")).unwrap_err();
        assert!(alone.to_string().contains("--ws"), "{alone}");
        let mut empty = vec!["--ws".to_owned(), "ws://h".to_owned(), "--token".to_owned()];
        empty.push(String::new());
        assert!(Endpoint::from_args(&mut empty).is_err());

        let dir = std::env::temp_dir().join(format!("archipel-args-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("token");
        std::fs::write(&file, "  \n").unwrap();
        let line = format!("--ws ws://h --token-file {}", file.display());
        let blank = Endpoint::from_args(&mut words(&line)).unwrap_err();
        assert!(blank.to_string().contains("empty"), "{blank}");
        std::fs::write(&file, "abc\n").unwrap();
        assert_eq!(
            Endpoint::from_args(&mut words(&line)).unwrap(),
            Endpoint::Ws {
                url: "ws://h".into(),
                token: "abc".into()
            }
        );
        let line = format!("--ws ws://h --home {}", dir.join("none").display());
        let missing = Endpoint::from_args(&mut words(&line)).unwrap_err();
        assert!(missing.to_string().contains("ws-token"), "{missing}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
