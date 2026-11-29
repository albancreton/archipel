//! How JSON-RPC messages travel: lines over a byte stream, a local socket, or a WebSocket.
//!
//! Every transport ends in a [`Link`]: a pair of queues of JSON messages. The daemon, its clients
//! and the adapter connections all work on links, so there is one codec.

pub mod local;
pub mod private;
pub mod ws;

use serde_json::Value;
use std::io;
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
    sync::mpsc,
    task::JoinHandle,
};

/// How many messages may wait in each direction before the sender is told the queue is full.
pub const QUEUE: usize = 4096;

/// The largest message a transport takes in, in bytes. A peer that sends more is cut off:
/// without a limit, one that never ends its line would fill the memory.
///
/// Large enough for a prompt with images or a file's content. The WebSocket has the same limit.
pub const MAX_MESSAGE: usize = 64 * 1024 * 1024;

/// A connection to a peer, as two queues of JSON-RPC messages.
///
/// `rx` yields `None` once the peer is gone. Dropping `tx` closes our side.
#[derive(Debug)]
pub struct Link {
    pub tx: mpsc::Sender<Value>,
    pub rx: mpsc::Receiver<Value>,
}

impl Link {
    /// Two connected links in memory: what one sends, the other receives.
    #[must_use]
    pub fn pair() -> (Self, Self) {
        let (a_tx, b_rx) = mpsc::channel(QUEUE);
        let (b_tx, a_rx) = mpsc::channel(QUEUE);
        (Self { tx: a_tx, rx: a_rx }, Self { tx: b_tx, rx: b_rx })
    }
}

/// Why a link stopped yielding messages.
#[derive(Debug)]
pub enum Closed {
    /// The peer ended the stream.
    Ended,
    /// Reading failed.
    Failed(io::Error),
    /// The peer sent a line longer than [`MAX_MESSAGE`].
    TooLong,
    /// This side dropped the link's `rx`.
    Dropped,
}

/// The two tasks behind a link made by [`watched_lines`], for a caller that needs to know how
/// the link ended or when everything it sent has been written.
#[derive(Debug)]
pub struct Ends {
    /// Finishes when the link yields no more messages, and says why.
    pub reading: JoinHandle<Closed>,
    /// Finishes once the link's `tx` is dropped and everything sent before has been written,
    /// or with the error that stopped the writing.
    pub writing: JoinHandle<io::Result<()>>,
}

/// A link over a byte stream carrying one JSON message per line (what ACP uses on stdio).
///
/// Lines that are not JSON are skipped: adapters sometimes print other text, which need not
/// even be UTF-8. A line longer than [`MAX_MESSAGE`] closes the link.
/// Must be called inside a tokio runtime.
pub fn lines<R, W>(reader: R, writer: W) -> Link
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    watched_lines(reader, writer).0
}

/// [`lines`], with the means to learn why the link closed and to wait for what was sent.
pub fn watched_lines<R, W>(reader: R, mut writer: W) -> (Link, Ends)
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (in_tx, in_rx) = mpsc::channel(QUEUE);
    let (out_tx, mut out_rx) = mpsc::channel::<Value>(QUEUE);
    let reading = tokio::spawn(async move {
        let mut reader = BufReader::new(reader);
        let mut line = Vec::new();
        loop {
            match read_line(&mut reader, &mut line, MAX_MESSAGE).await {
                Ok(Read::Line) => {}
                Ok(Read::End) => return Closed::Ended,
                Ok(Read::TooLong) => {
                    tracing::warn!(
                        limit = MAX_MESSAGE,
                        "a link was closed: its peer sent a line longer than a message may be"
                    );
                    return Closed::TooLong;
                }
                Err(error) => {
                    tracing::debug!(error = %error, "a link was closed: it could not be read");
                    return Closed::Failed(error);
                }
            }
            match serde_json::from_slice::<Value>(&line) {
                Ok(message) => {
                    if in_tx.send(message).await.is_err() {
                        return Closed::Dropped;
                    }
                }
                Err(_) => {
                    tracing::debug!(bytes = line.len(), "a line that is not JSON was skipped");
                }
            }
        }
    });
    let writing = tokio::spawn(async move {
        let mut written = Ok(());
        while let Some(message) = out_rx.recv().await {
            let mut line = message.to_string();
            line.push('\n');
            written = writer.write_all(line.as_bytes()).await;
            if written.is_ok() {
                written = writer.flush().await;
            }
            if let Err(error) = &written {
                tracing::debug!(error = %error, "a link stopped taking what it is sent");
                break;
            }
        }
        let _ = writer.shutdown().await;
        written
    });
    let link = Link {
        tx: out_tx,
        rx: in_rx,
    };
    (link, Ends { reading, writing })
}

enum Read {
    /// `line` holds the next line, without its end.
    Line,
    End,
    TooLong,
}

/// Reads the next line into `line` as bytes, giving up once it is longer than `limit`.
async fn read_line<R>(reader: &mut R, line: &mut Vec<u8>, limit: usize) -> io::Result<Read>
where
    R: AsyncBufRead + Unpin,
{
    line.clear();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            // The stream ended. What came after the last line end is a line too.
            return Ok(if line.is_empty() {
                Read::End
            } else {
                Read::Line
            });
        }
        let end = available.iter().position(|byte| *byte == b'\n');
        let taken = end.unwrap_or(available.len());
        if line.len() + taken > limit {
            return Ok(Read::TooLong);
        }
        line.extend_from_slice(&available[..taken]);
        reader.consume(taken + usize::from(end.is_some()));
        if end.is_some() {
            return Ok(Read::Line);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Duration;

    /// A test waits this long at most, so that a fault fails it instead of hanging it.
    async fn soon<T>(wait: impl Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(10), wait)
            .await
            .expect("within 10 seconds")
    }

    #[tokio::test]
    async fn lines_carry_messages_both_ways_and_skip_text_that_is_not_json() {
        let (near, far) = tokio::io::duplex(1024);
        let (near_read, near_write) = tokio::io::split(near);
        let (far_read, mut far_write) = tokio::io::split(far);
        let mut link = lines(near_read, near_write);

        far_write
            .write_all(b"starting up...\n{\"id\":1}\n")
            .await
            .unwrap();
        assert_eq!(soon(link.rx.recv()).await, Some(json!({"id": 1})));

        link.tx.send(json!({"method": "x"})).await.unwrap();
        let mut far_lines = BufReader::new(far_read).lines();
        assert_eq!(
            soon(far_lines.next_line()).await.unwrap().as_deref(),
            Some(r#"{"method":"x"}"#)
        );

        drop(far_write);
        drop(far_lines);
        assert_eq!(soon(link.rx.recv()).await, None, "peer gone");
    }

    #[tokio::test]
    async fn a_line_that_is_not_text_is_skipped_like_any_other_that_is_not_json() {
        let (near, far) = tokio::io::duplex(1024);
        let (near_read, near_write) = tokio::io::split(near);
        let (_far_read, mut far_write) = tokio::io::split(far);
        let (mut link, ends) = watched_lines(near_read, near_write);

        far_write
            .write_all(b"\xff\xfe not text\n{\"id\":1}\n{\"id\":2}")
            .await
            .unwrap();
        assert_eq!(soon(link.rx.recv()).await, Some(json!({"id": 1})));
        // The last line needs no line end.
        far_write.shutdown().await.unwrap();
        assert_eq!(soon(link.rx.recv()).await, Some(json!({"id": 2})));
        assert_eq!(soon(link.rx.recv()).await, None);
        assert!(matches!(soon(ends.reading).await.unwrap(), Closed::Ended));
    }

    #[tokio::test]
    async fn a_line_without_end_is_given_up_at_the_limit() {
        let mut reader = BufReader::with_capacity(8, &b"0123456789abcdefghij\nnext\n"[..]);
        let mut line = Vec::new();
        assert!(matches!(
            read_line(&mut reader, &mut line, 16).await.unwrap(),
            Read::TooLong
        ));
        assert!(line.len() <= 16, "no more than the limit was kept");

        let mut reader = BufReader::with_capacity(8, &b"0123456789abcdef\nnext\n"[..]);
        assert!(matches!(
            read_line(&mut reader, &mut line, 16).await.unwrap(),
            Read::Line
        ));
        assert_eq!(
            line, b"0123456789abcdef",
            "a line of exactly the limit passes"
        );
        assert!(matches!(
            read_line(&mut reader, &mut line, 16).await.unwrap(),
            Read::Line
        ));
        assert_eq!(line, b"next");
        assert!(matches!(
            read_line(&mut reader, &mut line, 16).await.unwrap(),
            Read::End
        ));
    }

    #[tokio::test]
    async fn what_was_sent_before_the_link_is_dropped_is_written() {
        // A pipe so small that the writer has to wait for the reader.
        let (near, far) = tokio::io::duplex(16);
        let (near_read, near_write) = tokio::io::split(near);
        let (far_read, _far_write) = tokio::io::split(far);
        let (link, ends) = watched_lines(near_read, near_write);
        for id in 0..50 {
            link.tx.send(json!({"id": id})).await.unwrap();
        }
        drop(link);
        let reader = tokio::spawn(async move {
            let mut lines = BufReader::new(far_read).lines();
            let mut count = 0;
            while let Ok(Some(_)) = lines.next_line().await {
                count += 1;
            }
            count
        });
        soon(ends.writing).await.unwrap().expect("all written");
        assert_eq!(soon(reader).await.unwrap(), 50);
    }
}
