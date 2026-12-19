//! Transport: byte-level framing over a Unix socket or in-process channels.
//!
//! Frames are a 4-byte big-endian length prefix followed by the payload. The
//! [`Transport`] trait abstracts this so unit tests can use an in-memory
//! transport pair with no operating-system resources.

use async_trait::async_trait;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::mpsc;

use super::IpcError;

/// Maximum permitted frame payload size (4 MiB).
pub const MAX_FRAME_SIZE: usize = 4 * 1024 * 1024;

/// A byte-level transport for length-prefixed IPC frames.
#[async_trait]
pub trait Transport: Send {
    /// Write one length-prefixed frame.
    ///
    /// # Errors
    ///
    /// Returns [`IpcError`] if the payload is too large or the write fails.
    async fn send_frame(&mut self, payload: &[u8]) -> Result<(), IpcError>;

    /// Read one length-prefixed frame.
    ///
    /// # Errors
    ///
    /// Returns [`IpcError::ConnectionClosed`] at end of stream, or another
    /// [`IpcError`] on a framing or I/O failure.
    async fn recv_frame(&mut self) -> Result<Vec<u8>, IpcError>;
}

/// Production transport over a [`tokio::net::UnixStream`].
pub struct UnixTransport {
    /// The underlying connected socket.
    stream: UnixStream,
    /// Largest frame accepted from the peer.
    limit: usize,
}

impl UnixTransport {
    /// Wrap a connected Unix stream.
    #[must_use]
    pub fn new(stream: UnixStream) -> Self {
        Self::with_limit(stream, MAX_FRAME_SIZE)
    }

    /// Wrap a connected Unix stream, accepting frames of at most `limit` bytes.
    #[must_use]
    pub fn with_limit(stream: UnixStream, limit: usize) -> Self {
        Self { stream, limit }
    }
}

#[async_trait]
impl Transport for UnixTransport {
    async fn send_frame(&mut self, payload: &[u8]) -> Result<(), IpcError> {
        if payload.len() > MAX_FRAME_SIZE {
            return Err(IpcError::FrameTooLarge {
                size: payload.len(),
                max: MAX_FRAME_SIZE,
            });
        }
        let len = payload.len() as u32;
        self.stream.write_all(&len.to_be_bytes()).await?;
        self.stream.write_all(payload).await?;
        self.stream.flush().await?;
        Ok(())
    }

    async fn recv_frame(&mut self) -> Result<Vec<u8>, IpcError> {
        let mut len_buf = [0_u8; 4];
        read_exact_or_closed(&mut self.stream, &mut len_buf).await?;
        let len = decode_frame_len(len_buf, self.limit)?;
        let mut payload = vec![0_u8; len];
        read_exact_or_closed(&mut self.stream, &mut payload).await?;
        Ok(payload)
    }
}

/// In-memory transport pair for tests: both ends are connected by in-process
/// channels, using no sockets or other operating-system resources.
pub struct InMemoryTransport {
    /// Sends frames to the paired transport.
    sender: mpsc::UnboundedSender<Vec<u8>>,
    /// Receives frames from the paired transport.
    receiver: mpsc::UnboundedReceiver<Vec<u8>>,
}

impl InMemoryTransport {
    /// Create a connected pair of transports.
    #[must_use]
    pub fn pair() -> (Self, Self) {
        let (a_tx, a_rx) = mpsc::unbounded_channel();
        let (b_tx, b_rx) = mpsc::unbounded_channel();
        (
            Self {
                sender: a_tx,
                receiver: b_rx,
            },
            Self {
                sender: b_tx,
                receiver: a_rx,
            },
        )
    }
}

#[async_trait]
impl Transport for InMemoryTransport {
    async fn send_frame(&mut self, payload: &[u8]) -> Result<(), IpcError> {
        if payload.len() > MAX_FRAME_SIZE {
            return Err(IpcError::FrameTooLarge {
                size: payload.len(),
                max: MAX_FRAME_SIZE,
            });
        }
        self.sender
            .send(payload.to_vec())
            .map_err(|_| IpcError::ConnectionClosed)
    }

    async fn recv_frame(&mut self) -> Result<Vec<u8>, IpcError> {
        self.receiver.recv().await.ok_or(IpcError::ConnectionClosed)
    }
}

/// Decode a 4-byte big-endian frame length, rejecting oversized frames.
fn decode_frame_len(bytes: [u8; 4], limit: usize) -> Result<usize, IpcError> {
    let len = u32::from_be_bytes(bytes) as usize;
    if len > limit {
        Err(IpcError::FrameTooLarge {
            size: len,
            max: limit,
        })
    } else {
        Ok(len)
    }
}

/// Read exactly `buf.len()` bytes, mapping a clean end-of-stream to
/// [`IpcError::ConnectionClosed`].
async fn read_exact_or_closed(stream: &mut UnixStream, buf: &mut [u8]) -> Result<(), IpcError> {
    match stream.read_exact(buf).await {
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => {
            Err(IpcError::ConnectionClosed)
        }
        Err(err) => Err(IpcError::Io(err)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_length_within_limit_decodes() {
        assert_eq!(decode_frame_len([0, 0, 1, 0], 256).expect("ok"), 256);
        assert_eq!(decode_frame_len([0, 0, 0, 0], 256).expect("ok"), 0);
    }

    #[test]
    fn oversized_frame_length_is_rejected() {
        let err = decode_frame_len([0, 0, 1, 1], 256);
        assert!(matches!(err, Err(IpcError::FrameTooLarge { .. })));
    }

    #[tokio::test]
    async fn in_memory_pair_round_trips_frames() {
        let (mut client, mut server) = InMemoryTransport::pair();
        client.send_frame(b"ping").await.expect("send");
        assert_eq!(server.recv_frame().await.expect("recv"), b"ping");
        server.send_frame(b"pong").await.expect("send");
        assert_eq!(client.recv_frame().await.expect("recv"), b"pong");
    }

    #[tokio::test]
    async fn dropping_one_end_closes_the_other() {
        let (client, mut server) = InMemoryTransport::pair();
        drop(client);
        assert!(matches!(
            server.recv_frame().await,
            Err(IpcError::ConnectionClosed),
        ));
    }

    #[tokio::test]
    async fn sending_after_peer_drop_reports_closed() {
        let (mut client, server) = InMemoryTransport::pair();
        drop(server);
        assert!(matches!(
            client.send_frame(b"data").await,
            Err(IpcError::ConnectionClosed),
        ));
    }
}
