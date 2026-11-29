//! The WebSocket transport: one JSON message per text frame, opened with a bearer token.
//!
//! The daemon can run commands as the user, so a connection is accepted only when it carries a
//! known token. What a token allows is the caller's business: the server asks a function, and
//! hands its answer over with the link.
//!
//! The token travels in an `Authorization: Bearer` header. A page in a browser cannot set that
//! header, so it may send the token as a WebSocket subprotocol instead (`archipel.token.<token>`,
//! next to `archipel`).
//!
//! Requests with an `Origin` header come from web pages, and any page a browser shows may try
//! to connect to a local port. They are refused unless the origin is on the server's list.
//!
//! Anything can open a connection to the port before it has shown a token. So what such a
//! connection may cost is bounded: it has [`HANDSHAKE_TIME`] to finish its handshake, and only
//! [`MAX_HANDSHAKES`] may be at it at once.

use crate::{Link, MAX_MESSAGE, QUEUE};
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use std::{io, net::SocketAddr, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::{TcpListener, TcpStream},
    runtime::{Handle, RuntimeFlavor},
    sync::{Semaphore, mpsc},
};
use tokio_tungstenite::{
    WebSocketStream, accept_hdr_async_with_config, connect_async_with_config,
    tungstenite::{
        self, Message,
        client::IntoClientRequest,
        handshake::server::{ErrorResponse, Request, Response},
        http::{HeaderValue, StatusCode, header},
        protocol::WebSocketConfig,
    },
};

/// How long a connection has to finish its handshake before it is dropped.
pub const HANDSHAKE_TIME: Duration = Duration::from_secs(10);

/// How many connections may be in their handshake at once. One more is dropped at once.
pub const MAX_HANDSHAKES: usize = 64;

/// How long to wait before accepting again after a failure.
const ACCEPT_PAUSE: Duration = Duration::from_millis(100);

/// Messages and frames up to the size the line transport takes.
fn limits() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE))
        .max_frame_size(Some(MAX_MESSAGE))
}

/// A new random token: 32 bytes from the operating system, as hex.
///
/// # Errors
/// When the operating system has no randomness to give.
pub fn new_token() -> io::Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(io::Error::other)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// Connects to a daemon's WebSocket, such as `ws://127.0.0.1:7890`.
///
/// # Errors
/// When the address is unreachable or the daemon refuses the token. A refusal has the kind
/// [`io::ErrorKind::PermissionDenied`], so it can be told from a daemon that is not there.
pub async fn connect(url: &str, token: &str) -> io::Result<Link> {
    let mut request = url.into_client_request().map_err(io::Error::other)?;
    let bearer = HeaderValue::from_str(&format!("Bearer {token}")).map_err(io::Error::other)?;
    request.headers_mut().insert(header::AUTHORIZATION, bearer);
    let (stream, _) = connect_async_with_config(request, Some(limits()), false)
        .await
        .map_err(|error| match error {
            tungstenite::Error::Io(error) => error,
            tungstenite::Error::Http(response)
                if matches!(
                    response.status(),
                    StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
                ) =>
            {
                let why = response
                    .body()
                    .as_deref()
                    .map(String::from_utf8_lossy)
                    .filter(|why| !why.is_empty())
                    .map_or_else(|| "refused".to_owned(), |why| why.into_owned());
                io::Error::new(io::ErrorKind::PermissionDenied, why)
            }
            other => io::Error::other(other),
        })?;
    Ok(link(stream))
}

/// Decides what a presented token allows. `None` refuses the connection.
///
/// It is never called with an empty token: a connection that presents none is refused before.
/// It may read files: on a runtime with several threads the others are not held up by it.
pub type Authorize<T> = Arc<dyn Fn(&str) -> Option<T> + Send + Sync>;

/// A listening WebSocket server. `T` is what a token grants, for example a scope.
pub struct WsServer<T> {
    listener: TcpListener,
    authorize: Authorize<T>,
    /// Web origins that may connect, such as `https://app.example.com`.
    origins: Arc<Vec<String>>,
    handshake_time: Duration,
    max_handshakes: usize,
}

impl<T: Send + 'static> WsServer<T> {
    /// Starts listening on `addr`. Use a loopback address unless something in front adds TLS.
    ///
    /// `authorize` is called for every connection attempt, so tokens can be added and revoked
    /// while the server runs. Compare tokens with [`same`].
    ///
    /// # Errors
    /// When the address cannot be bound.
    pub async fn bind(addr: SocketAddr, authorize: Authorize<T>) -> io::Result<Self> {
        Ok(Self {
            listener: TcpListener::bind(addr).await?,
            authorize,
            origins: Arc::new(Vec::new()),
            handshake_time: HANDSHAKE_TIME,
            max_handshakes: MAX_HANDSHAKES,
        })
    }

    /// Lets pages served from these origins connect. Without this no browser page can.
    /// An origin is a scheme, host and port as the browser sends it: `http://localhost:5173`.
    #[must_use]
    pub fn allow_origins(mut self, origins: Vec<String>) -> Self {
        self.origins = Arc::new(origins);
        self
    }

    /// Gives a connection this long for its handshake, instead of [`HANDSHAKE_TIME`].
    #[must_use]
    pub fn handshake_time(mut self, time: Duration) -> Self {
        self.handshake_time = time;
        self
    }

    /// The address in use, which matters when the port was chosen by the system.
    ///
    /// # Errors
    /// When the socket has no address.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    /// Accepts clients until `links` is closed, sending each accepted link to it with what its
    /// token grants.
    ///
    /// Handshakes run on their own tasks, so a slow or refused client delays nobody. A failed
    /// accept does not end the listening: it is said once, as a warning, and tried again after a
    /// pause, since it is one connection's fault or it passes (no file descriptors left).
    pub async fn run(self, links: mpsc::Sender<(Link, T)>) {
        let slots = Arc::new(Semaphore::new(self.max_handshakes));
        let mut failing = false;
        loop {
            let accepted = tokio::select! {
                accepted = self.listener.accept() => accepted,
                () = links.closed() => return,
            };
            let stream = match accepted {
                Ok((stream, _)) => stream,
                Err(error) => {
                    if !failing {
                        tracing::warn!(
                            error = %error,
                            "cannot accept a WebSocket connection; trying again"
                        );
                    }
                    failing = true;
                    tokio::time::sleep(ACCEPT_PAUSE).await;
                    continue;
                }
            };
            if failing {
                tracing::info!("WebSocket connections are accepted again");
            }
            failing = false;
            // Too many are at it already: this one is dropped, which closes it.
            let Ok(slot) = slots.clone().try_acquire_owned() else {
                tracing::warn!(
                    limit = self.max_handshakes,
                    "a WebSocket connection was dropped: too many are in their handshake"
                );
                continue;
            };
            let (authorize, links) = (self.authorize.clone(), links.clone());
            let origins = self.origins.clone();
            let time = self.handshake_time;
            tokio::spawn(async move {
                let peer = stream.peer_addr().ok().map(tracing::field::display);
                let shaken =
                    tokio::time::timeout(time, handshake(stream, &authorize, &origins)).await;
                drop(slot);
                match shaken {
                    Ok(Ok(accepted)) => {
                        tracing::debug!(peer, "a WebSocket connection was let in");
                        let _ = links.send(accepted).await;
                    }
                    // What was wrong with a token or an origin is said where it is found.
                    Ok(Err(error)) => {
                        tracing::debug!(
                            peer,
                            error = %error,
                            "a WebSocket connection did not get through its handshake"
                        );
                    }
                    Err(_) => {
                        tracing::warn!(
                            peer,
                            seconds = time.as_secs(),
                            "a WebSocket connection was dropped: its handshake took too long"
                        );
                    }
                }
            });
        }
    }
}

/// Asks what a token allows. The function may read files, so on a runtime with several
/// threads the others are told that this one is busy.
fn ask<T>(authorize: &Authorize<T>, given: &str) -> Option<T> {
    if Handle::current().runtime_flavor() == RuntimeFlavor::MultiThread {
        tokio::task::block_in_place(|| authorize(given))
    } else {
        authorize(given)
    }
}

/// The subprotocol the server names when a client offers it.
const SUBPROTOCOL: &str = "archipel";
/// A token sent as a subprotocol starts with this.
const TOKEN_SUBPROTOCOL: &str = "archipel.token.";

async fn handshake<T>(
    stream: TcpStream,
    authorize: &Authorize<T>,
    origins: &[String],
) -> io::Result<(Link, T)> {
    let mut granted = None;
    let peer = stream.peer_addr().ok().map(tracing::field::display);
    #[expect(
        clippy::result_large_err,
        reason = "the WebSocket library sets this signature"
    )]
    let check = |request: &Request, response: Response| -> Result<Response, ErrorResponse> {
        let refuse = |status: StatusCode, why: &str| {
            // Never the token: only that one was missing or wrong.
            tracing::warn!(
                peer,
                status = status.as_u16(),
                reason = why,
                "a WebSocket connection was refused"
            );
            let mut refused = ErrorResponse::new(Some(why.to_owned()));
            *refused.status_mut() = status;
            refused
        };
        let header_text = |name| {
            request
                .headers()
                .get(name)
                .and_then(|value: &HeaderValue| value.to_str().ok())
        };
        // An origin that cannot be read is an origin all the same, and not on the list.
        if let Some(origin) = request.headers().get(header::ORIGIN)
            && !origins
                .iter()
                .any(|allowed| origin.to_str().is_ok_and(|origin| origin == allowed))
        {
            return Err(refuse(StatusCode::FORBIDDEN, "this origin may not connect"));
        }
        let offered = header_text(header::SEC_WEBSOCKET_PROTOCOL).unwrap_or_default();
        let mut offered = offered.split(',').map(str::trim);
        let given = header_text(header::AUTHORIZATION)
            .and_then(|value| value.strip_prefix("Bearer "))
            .or_else(|| {
                offered
                    .clone()
                    .find_map(|protocol| protocol.strip_prefix(TOKEN_SUBPROTOCOL))
            })
            .unwrap_or_default();
        // No token is never the right token, whatever the function would make of it.
        if !given.is_empty() {
            granted = ask(authorize, given);
        }
        if granted.is_none() {
            return Err(refuse(StatusCode::UNAUTHORIZED, "missing or wrong token"));
        }
        let mut response = response;
        if offered.any(|protocol| protocol == SUBPROTOCOL) {
            // A client that offers subprotocols expects the server to pick one of them. One
            // that did not offer this one would end the connection on being told it.
            response.headers_mut().insert(
                header::SEC_WEBSOCKET_PROTOCOL,
                HeaderValue::from_static(SUBPROTOCOL),
            );
        }
        Ok(response)
    };
    let stream = accept_hdr_async_with_config(stream, check, Some(limits()))
        .await
        .map_err(io::Error::other)?;
    let granted = granted.ok_or_else(|| io::Error::other("no grant"))?;
    Ok((link(stream), granted))
}

/// Compares two tokens without stopping at the first difference, so timing does not reveal
/// how much of a guess was right.
#[must_use]
pub fn same(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn link<S>(stream: WebSocketStream<S>) -> Link
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut sink, mut source) = stream.split();
    let (in_tx, in_rx) = mpsc::channel(QUEUE);
    let (out_tx, mut out_rx) = mpsc::channel::<Value>(QUEUE);
    tokio::spawn(async move {
        while let Some(Ok(frame)) = source.next().await {
            let Message::Text(text) = frame else {
                continue;
            };
            if let Ok(message) = serde_json::from_str::<Value>(text.as_str())
                && in_tx.send(message).await.is_err()
            {
                break;
            }
        }
    });
    tokio::spawn(async move {
        while let Some(message) = out_rx.recv().await {
            if sink.send(Message::text(message.to_string())).await.is_err() {
                break;
            }
        }
        let _ = sink.close().await;
    });
    Link {
        tx: out_tx,
        rx: in_rx,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_tungstenite::connect_async;

    /// A test waits this long at most, so that a fault fails it instead of hanging it.
    async fn soon<T>(wait: impl Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(10), wait)
            .await
            .expect("within 10 seconds")
    }

    fn known() -> Authorize<&'static str> {
        Arc::new(|token| {
            [("secret", "owner"), ("peek", "guest")]
                .into_iter()
                .find_map(|(known, grant)| same(token, known).then_some(grant))
        })
    }

    async fn serve<T: Send + 'static>(
        authorize: Authorize<T>,
        change: impl FnOnce(WsServer<T>) -> WsServer<T>,
    ) -> (SocketAddr, mpsc::Receiver<(Link, T)>) {
        let server = WsServer::bind("127.0.0.1:0".parse().unwrap(), authorize)
            .await
            .unwrap()
            .allow_origins(vec!["http://localhost:5173".to_owned()]);
        let addr = server.local_addr().unwrap();
        let (links_tx, links_rx) = mpsc::channel(4);
        tokio::spawn(change(server).run(links_tx));
        (addr, links_rx)
    }

    async fn server() -> (String, mpsc::Receiver<(Link, &'static str)>) {
        let (addr, links) = serve(known(), |server| server).await;
        (format!("ws://{addr}"), links)
    }

    /// Sends an upgrade request with these further header lines, as bytes so that they can be
    /// anything, and returns the head of the answer.
    async fn raw(addr: SocketAddr, headers: &[u8]) -> String {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let mut request = b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: Upgrade\r\n\
            Upgrade: websocket\r\nSec-WebSocket-Version: 13\r\n\
            Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n"
            .to_vec();
        request.extend_from_slice(headers);
        request.extend_from_slice(b"\r\n");
        stream.write_all(&request).await.unwrap();
        let mut answer = Vec::new();
        let mut byte = [0u8; 1];
        while !answer.ends_with(b"\r\n\r\n") {
            if soon(stream.read(&mut byte)).await.unwrap() == 0 {
                break;
            }
            answer.push(byte[0]);
        }
        String::from_utf8_lossy(&answer).to_lowercase()
    }

    #[tokio::test]
    async fn the_right_token_gets_a_link() {
        let (url, mut links) = server().await;
        let mut client = connect(&url, "secret").await.unwrap();
        let (mut served, grant) = soon(links.recv()).await.unwrap();
        assert_eq!(grant, "owner");
        client.tx.send(json!({"id": 1})).await.unwrap();
        assert_eq!(soon(served.rx.recv()).await, Some(json!({"id": 1})));
        served.tx.send(json!({"id": 2})).await.unwrap();
        assert_eq!(soon(client.rx.recv()).await, Some(json!({"id": 2})));

        let _guest = connect(&url, "peek").await.unwrap();
        assert_eq!(
            soon(links.recv()).await.unwrap().1,
            "guest",
            "each token has its grant"
        );
    }

    #[tokio::test]
    async fn a_wrong_token_and_a_browser_origin_are_refused() {
        let (url, _links) = server().await;
        let refused = connect(&url, "wrong").await.unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::PermissionDenied);
        assert!(connect(&url, "").await.is_err());
        // Nothing listens there: that is not a refusal.
        let unreachable = connect("ws://127.0.0.1:1", "secret").await.unwrap_err();
        assert_ne!(unreachable.kind(), io::ErrorKind::PermissionDenied);

        let mut request = url.as_str().into_client_request().unwrap();
        request.headers_mut().insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer secret"),
        );
        request.headers_mut().insert(
            header::ORIGIN,
            HeaderValue::from_static("https://example.com"),
        );
        assert!(connect_async(request).await.is_err());
    }

    /// The server's own check, whatever the function it asks would say.
    #[tokio::test]
    async fn no_token_is_refused_even_by_a_function_that_would_accept_it() {
        let lenient: Authorize<&'static str> = Arc::new(|_| Some("anything goes"));
        let (addr, mut links) = serve(lenient, |server| server).await;
        let url = format!("ws://{addr}");
        assert!(connect(&url, "").await.is_err());
        assert!(
            raw(addr, b"").await.starts_with("http/1.1 401"),
            "no header"
        );
        let empty = raw(
            addr,
            b"Sec-WebSocket-Protocol: archipel.token., archipel\r\n",
        )
        .await;
        assert!(empty.starts_with("http/1.1 401"), "{empty}");
        let _client = connect(&url, "x").await.expect("any token passes here");
        assert_eq!(soon(links.recv()).await.unwrap().1, "anything goes");
    }

    #[tokio::test]
    async fn a_page_from_an_allowed_origin_connects_with_its_token_as_a_subprotocol() {
        let (url, mut links) = server().await;
        let page = |origin: &'static str, protocols: &'static str| {
            let mut request = url.as_str().into_client_request().unwrap();
            let headers = request.headers_mut();
            headers.insert(header::ORIGIN, HeaderValue::from_static(origin));
            headers.insert(
                header::SEC_WEBSOCKET_PROTOCOL,
                HeaderValue::from_static(protocols),
            );
            connect_async(request)
        };
        let (_stream, response) = page("http://localhost:5173", "archipel.token.peek, archipel")
            .await
            .expect("accepted");
        assert_eq!(
            response.headers()[header::SEC_WEBSOCKET_PROTOCOL],
            "archipel"
        );
        assert_eq!(soon(links.recv()).await.unwrap().1, "guest");

        assert!(
            page("http://localhost:5173", "archipel.token.wrong, archipel")
                .await
                .is_err()
        );
        assert!(
            page("http://localhost:9999", "archipel.token.peek, archipel")
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn the_subprotocol_is_named_only_to_a_client_that_offered_it() {
        let (addr, mut links) = serve(known(), |server| server).await;
        let offered = raw(
            addr,
            b"Sec-WebSocket-Protocol: archipel.token.peek, archipel\r\n",
        )
        .await;
        assert!(offered.starts_with("http/1.1 101"), "{offered}");
        assert!(
            offered.contains("sec-websocket-protocol: archipel\r\n"),
            "{offered}"
        );
        soon(links.recv()).await.unwrap();

        let token_only = raw(addr, b"Sec-WebSocket-Protocol: archipel.token.peek\r\n").await;
        assert!(token_only.starts_with("http/1.1 101"), "{token_only}");
        assert!(
            !token_only.contains("sec-websocket-protocol"),
            "{token_only}"
        );
    }

    #[tokio::test]
    async fn an_origin_that_is_not_plain_text_is_refused_like_any_unknown_one() {
        let (addr, _links) = serve(known(), |server| server).await;
        let odd = raw(
            addr,
            b"Authorization: Bearer secret\r\nOrigin: http://caf\xc3\xa9.example\r\n",
        )
        .await;
        assert!(odd.starts_with("http/1.1 403"), "{odd}");
        let none = raw(addr, b"Authorization: Bearer secret\r\n").await;
        assert!(none.starts_with("http/1.1 101"), "{none}");
    }

    #[tokio::test]
    async fn a_connection_that_does_not_finish_its_handshake_is_dropped() {
        let (addr, _links) = serve(known(), |server| {
            server.handshake_time(Duration::from_millis(200))
        })
        .await;
        let mut idle = TcpStream::connect(addr).await.unwrap();
        let mut byte = [0u8; 1];
        // The server closes it: the read ends instead of waiting for ever.
        let read = soon(idle.read(&mut byte)).await;
        assert!(matches!(read, Ok(0) | Err(_)), "{read:?}");
    }

    #[tokio::test]
    async fn only_so_many_connections_may_be_in_their_handshake_at_once() {
        let (addr, mut links) = serve(known(), |mut server| {
            server.max_handshakes = 2;
            server
        })
        .await;
        let url = format!("ws://{addr}");
        let first = TcpStream::connect(addr).await.unwrap();
        let second = TcpStream::connect(addr).await.unwrap();
        // Accepted in order, so both slots are taken when this one comes.
        assert!(connect(&url, "secret").await.is_err(), "no slot left");
        // The listening goes on, and a slot is free again once its connection has left.
        drop((first, second));
        let connected = soon(async {
            loop {
                if let Ok(link) = connect(&url, "secret").await {
                    break link;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        assert_eq!(soon(links.recv()).await.unwrap().1, "owner");
        drop(connected);
    }

    #[tokio::test]
    async fn the_listening_ends_when_nobody_takes_the_links() {
        let server = WsServer::bind("127.0.0.1:0".parse().unwrap(), known())
            .await
            .unwrap();
        let (links_tx, links_rx) = mpsc::channel(4);
        let running = tokio::spawn(server.run(links_tx));
        drop(links_rx);
        soon(running).await.unwrap();
    }

    #[test]
    fn tokens_are_long_and_differ() {
        let (a, b) = (new_token().unwrap(), new_token().unwrap());
        assert_eq!(a.len(), 64);
        assert_ne!(a, b);
    }
}
