//! The same-machine transport: a Unix socket only its owner can open.

use crate::{Ends, Link, lines, watched_lines};
use std::{
    ffi::OsString,
    fs::{self, File, TryLockError},
    io,
    os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::net::{UnixListener, UnixStream};

/// Connects to a daemon's socket.
///
/// # Errors
/// When nothing listens on the path or it cannot be opened.
pub async fn connect(path: &Path) -> io::Result<Link> {
    let (reader, writer) = UnixStream::connect(path).await?.into_split();
    Ok(lines(reader, writer))
}

/// [`connect`], with the means to learn why the link closed and to wait for what was sent.
///
/// # Errors
/// When nothing listens on the path or it cannot be opened.
pub async fn connect_watched(path: &Path) -> io::Result<(Link, Ends)> {
    let (reader, writer) = UnixStream::connect(path).await?.into_split();
    Ok(watched_lines(reader, writer))
}

/// A listening socket. The file is removed when this is dropped.
#[derive(Debug)]
pub struct LocalServer {
    listener: UnixListener,
    path: PathBuf,
    /// The device and inode of the socket file this server made.
    made: (u64, u64),
    /// Whether the last accept failed, so that a lasting fault is reported once.
    failing: std::sync::atomic::AtomicBool,
    /// Locked for as long as this server lives. Declared last: the socket file goes first.
    _lock: File,
}

/// How long to wait before accepting again after a failure.
const ACCEPT_PAUSE: Duration = Duration::from_millis(100);

impl LocalServer {
    /// Starts listening. A socket file left by a daemon that is gone is replaced.
    ///
    /// A lock file beside the socket (its name and `.lock`) is held for as long as the server
    /// lives, so two daemons that start at the same moment cannot both take the path. The lock
    /// file stays when the server is gone; the lock itself ends with the process.
    ///
    /// The socket gets owner-only permissions. Keep it in a directory only the owner can enter,
    /// since the permissions are set just after the file appears.
    ///
    /// # Errors
    /// When another daemon is listening on the path, when something that is not a socket is
    /// at the path (it is left alone), or when the socket cannot be created.
    pub fn bind(path: &Path) -> io::Result<Self> {
        let in_use = || {
            io::Error::new(
                io::ErrorKind::AddrInUse,
                format!("a daemon is already listening on {}", path.display()),
            )
        };
        let mut lock_name = OsString::from(path.file_name().unwrap_or_default());
        lock_name.push(".lock");
        let lock = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path.with_file_name(lock_name))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Err(in_use()),
            Err(TryLockError::Error(error)) => return Err(error),
        }
        // From here on no other server can be between its check and its bind.
        match fs::symlink_metadata(path) {
            Ok(found) if !found.file_type().is_socket() => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!(
                        "{} is not a socket, so it is left alone; move it away",
                        path.display()
                    ),
                ));
            }
            Ok(_) => {
                // A daemon that does not take the lock (an earlier version) may still listen.
                if std::os::unix::net::UnixStream::connect(path).is_ok() {
                    return Err(in_use());
                }
                fs::remove_file(path)?;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let listener = UnixListener::bind(path)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        let made = fs::symlink_metadata(path)?;
        Ok(Self {
            listener,
            path: path.to_owned(),
            made: (made.dev(), made.ino()),
            failing: false.into(),
            _lock: lock,
        })
    }

    /// Waits for the next client.
    ///
    /// A failed accept does not end the wait. It is the fault of one connection (a client that
    /// left at once) or it passes (no file descriptors left), and a daemon that stopped
    /// listening for it would take every session down. The failure is said once, as a warning, and
    /// the accept is tried again after a pause.
    ///
    /// # Errors
    /// None as it stands. The result is kept so that callers need not change.
    pub async fn accept(&self) -> io::Result<Link> {
        use std::sync::atomic::Ordering::Relaxed;
        loop {
            match self.listener.accept().await {
                Ok((stream, _)) => {
                    if self.failing.swap(false, Relaxed) {
                        tracing::info!(
                            socket = %self.path.display(),
                            "connections are accepted again"
                        );
                    }
                    let (reader, writer) = stream.into_split();
                    return Ok(lines(reader, writer));
                }
                Err(error) => {
                    if !self.failing.swap(true, Relaxed) {
                        tracing::warn!(
                            socket = %self.path.display(),
                            error = %error,
                            "cannot accept a connection on the local socket; trying again"
                        );
                    }
                    tokio::time::sleep(ACCEPT_PAUSE).await;
                }
            }
        }
    }
}

impl Drop for LocalServer {
    fn drop(&mut self) {
        // Only the file this server made: the path may hold something else by now.
        if fs::symlink_metadata(&self.path)
            .is_ok_and(|found| (found.dev(), found.ino()) == self.made)
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("archipel-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn a_client_and_the_server_exchange_messages_and_the_file_is_private() {
        let dir = dir("local");
        let path = dir.join("d.sock");
        let server = LocalServer::bind(&path).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let mut client = connect(&path).await.unwrap();
        let mut served = server.accept().await.unwrap();
        client.tx.send(json!({"id": 1})).await.unwrap();
        assert_eq!(served.rx.recv().await, Some(json!({"id": 1})));
        served.tx.send(json!({"id": 2})).await.unwrap();
        assert_eq!(client.rx.recv().await, Some(json!({"id": 2})));

        assert_eq!(
            LocalServer::bind(&path).unwrap_err().kind(),
            io::ErrorKind::AddrInUse,
            "a second daemon is refused"
        );
        drop(server);
        assert!(!path.exists(), "socket file removed");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn a_second_server_is_refused_even_when_the_socket_file_is_gone_or_stale() {
        let dir = dir("local-lock");
        let path = dir.join("d.sock");
        // What a killed daemon leaves: a socket file nobody listens on.
        drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
        assert!(path.exists());
        let server = LocalServer::bind(&path).expect("a stale socket file is replaced");

        // Without the file the old check found nothing to connect to and went on to bind.
        fs::remove_file(&path).unwrap();
        assert_eq!(
            LocalServer::bind(&path).unwrap_err().kind(),
            io::ErrorKind::AddrInUse
        );
        assert!(!path.exists(), "the refused server made no socket");

        // Something else took the path meanwhile. The first server leaves it there.
        fs::write(&path, "not ours").unwrap();
        drop(server);
        assert_eq!(fs::read_to_string(&path).unwrap(), "not ours");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn a_file_at_the_path_that_is_not_a_socket_is_left_alone() {
        let dir = dir("local-file");
        let path = dir.join("d.sock");
        fs::write(&path, "somebody's notes").unwrap();
        let refused = LocalServer::bind(&path).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read_to_string(&path).unwrap(), "somebody's notes");

        // Once it is out of the way the path can be used, and after the server too.
        fs::remove_file(&path).unwrap();
        drop(LocalServer::bind(&path).unwrap());
        drop(LocalServer::bind(&path).unwrap());
        fs::remove_dir_all(&dir).unwrap();
    }
}
