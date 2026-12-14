//! Hardened TCP listener for the HTTP API server (Wave-12).
//!
//! Defends the public-facing API port against two classic slow-client DoS
//! classes without introducing any new workspace dependencies:
//!
//! 1. **Bounded concurrent TCP connections** (`MAX_CONCURRENT_CONNECTIONS = 256`):
//!    every accepted socket holds an [`OwnedSemaphorePermit`] for its full
//!    lifetime so an attacker cannot exhaust the process file-descriptor table.
//! 2. **Bounded HTTP header-read deadline** (`HEADER_READ_TIMEOUT = 10s`):
//!    [`HeaderTimeoutStream`] enforces a wall-clock deadline until the initial
//!    HTTP header terminator (`\r\n\r\n`) arrives, defeating both zero-byte
//!    idle sockets and trickle 1-byte-per-second Slowloris clients in O(1)
//!    memory (4-byte sliding suffix window, zero extra heap buffers).

use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::{Sleep, sleep};

/// Maximum simultaneous TCP connections accepted by [`HardenedTcpListener`].
pub const MAX_CONCURRENT_CONNECTIONS: usize = 256;

/// Seconds allowed for a newly accepted TCP connection to deliver its initial
/// HTTP request header terminator (`\r\n\r\n`).
pub const HEADER_READ_TIMEOUT_SECS: u64 = 10;

/// Wall-clock deadline for initial HTTP request headers (Slowloris defense).
pub const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(HEADER_READ_TIMEOUT_SECS);

/// Seconds allowed for an idle HTTP/1.1 keep-alive connection between requests
/// before the socket is closed and its connection permit is reclaimed.
pub const KEEPALIVE_IDLE_TIMEOUT_SECS: u64 = 60;

/// Wall-clock idle deadline between keep-alive requests (permit-exhaustion defense).
pub const KEEPALIVE_IDLE_TIMEOUT: Duration = Duration::from_secs(KEEPALIVE_IDLE_TIMEOUT_SECS);

/// Seconds allowed for a client socket to accept response bytes during
/// `poll_write`, `poll_flush`, or `poll_shutdown` before being evicted as a
/// slow reader (permit-exhaustion defense, Wave-27).
pub const WRITE_TIMEOUT_SECS: u64 = 30;

/// Wall-clock write stall deadline for slow-reading HTTP clients.
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(WRITE_TIMEOUT_SECS);

/// Brief backoff after a transient OS `accept(2)` error (e.g. `EMFILE`).
const ACCEPT_ERROR_BACKOFF_MILLIS: u64 = 50;
const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(ACCEPT_ERROR_BACKOFF_MILLIS);

/// HTTP header terminator `\r\n\r\n` packed big-endian for O(1) matching.
const HEADER_TERMINATOR_BE: u32 = u32::from_be_bytes(*b"\r\n\r\n");

/// A [`TcpStream`] guarded by an [`OwnedSemaphorePermit`], an initial HTTP
/// header read deadline, a bounded keep-alive idle deadline between requests,
/// and a bounded write-stall deadline against slow-reading clients.
///
/// The permit is automatically returned to the listener semaphore on `Drop`.
/// The deadline clears as soon as `\r\n\r\n` is observed in incoming bytes and
/// re-arms to a bounded idle timeout once the response writes/flushes.
pub struct HeaderTimeoutStream {
    inner: TcpStream,
    _permit: OwnedSemaphorePermit,
    deadline: Option<Pin<Box<Sleep>>>,
    idle_timeout: Duration,
    write_deadline: Option<Pin<Box<Sleep>>>,
    write_timeout: Duration,
    headers_done: bool,
    header_tail: u32,
}

impl HeaderTimeoutStream {
    /// Wraps `inner` with connection-cap `permit` and initial `header_timeout`.
    #[must_use]
    pub fn new(inner: TcpStream, permit: OwnedSemaphorePermit, header_timeout: Duration) -> Self {
        Self {
            inner,
            _permit: permit,
            deadline: Some(Box::pin(sleep(header_timeout))),
            idle_timeout: KEEPALIVE_IDLE_TIMEOUT.min(header_timeout.saturating_mul(6)),
            write_deadline: None,
            write_timeout: WRITE_TIMEOUT.min(header_timeout.saturating_mul(3)),
            headers_done: false,
            header_tail: 0,
        }
    }

    /// Returns `true` once the initial `\r\n\r\n` header terminator has arrived.
    #[must_use]
    pub fn headers_received(&self) -> bool {
        self.headers_done
    }

    fn arm_keepalive_idle(&mut self) {
        if self.headers_done {
            self.deadline = Some(Box::pin(sleep(self.idle_timeout)));
            self.header_tail = 0;
        }
    }

    fn poll_write_stall(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let dl = self
            .write_deadline
            .get_or_insert_with(|| Box::pin(sleep(self.write_timeout)));
        if dl.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "HTTP response write timed out",
            )));
        }
        Poll::Pending
    }
}

impl AsyncRead for HeaderTimeoutStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        match Pin::new(&mut self.inner).poll_read(cx, buf) {
            Poll::Ready(Ok(())) => {
                let filled = &buf.filled()[before..];
                if self.deadline.is_some() {
                    for &byte in filled {
                        self.header_tail = (self.header_tail << 8) | u32::from(byte);
                        if self.header_tail == HEADER_TERMINATOR_BE {
                            self.headers_done = true;
                            self.deadline = None;
                            break;
                        }
                    }
                }
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
            Poll::Pending => {
                if let Some(deadline) = self.deadline.as_mut()
                    && deadline.as_mut().poll(cx).is_ready()
                {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "HTTP request header/idle read timed out",
                    )));
                }
                Poll::Pending
            }
        }
    }
}

impl AsyncWrite for HeaderTimeoutStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match Pin::new(&mut self.inner).poll_write(cx, buf) {
            Poll::Ready(Ok(n)) => {
                if n > 0 {
                    self.write_deadline = None;
                    if self.deadline.is_none() {
                        self.arm_keepalive_idle();
                    }
                }
                Poll::Ready(Ok(n))
            }
            Poll::Ready(Err(err)) => {
                self.write_deadline = None;
                Poll::Ready(Err(err))
            }
            Poll::Pending => match self.poll_write_stall(cx) {
                Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
                _ => Poll::Pending,
            },
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match Pin::new(&mut self.inner).poll_flush(cx) {
            Poll::Ready(Ok(())) => {
                self.write_deadline = None;
                self.arm_keepalive_idle();
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(err)) => {
                self.write_deadline = None;
                Poll::Ready(Err(err))
            }
            Poll::Pending => self.poll_write_stall(cx),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match Pin::new(&mut self.inner).poll_shutdown(cx) {
            Poll::Ready(res) => {
                self.write_deadline = None;
                Poll::Ready(res)
            }
            Poll::Pending => self.poll_write_stall(cx),
        }
    }
}

/// [`axum::serve::Listener`] wrapper over [`TcpListener`] enforcing a hard
/// concurrent-connection ceiling and per-connection header-read timeout.
pub struct HardenedTcpListener {
    inner: TcpListener,
    permits: Arc<Semaphore>,
    max_connections: usize,
    header_timeout: Duration,
}

impl HardenedTcpListener {
    /// Creates a listener with the production defaults
    /// ([`MAX_CONCURRENT_CONNECTIONS`], [`HEADER_READ_TIMEOUT`]).
    #[must_use]
    pub fn new(inner: TcpListener) -> Self {
        Self::with_limits(inner, MAX_CONCURRENT_CONNECTIONS, HEADER_READ_TIMEOUT)
    }

    /// Creates a listener with explicit connection cap and header-read timeout.
    /// `max_connections` is clamped to at least 1 so `accept` can always make
    /// progress.
    #[must_use]
    pub fn with_limits(
        inner: TcpListener,
        max_connections: usize,
        header_timeout: Duration,
    ) -> Self {
        let cap = max_connections.max(1);
        Self {
            inner,
            permits: Arc::new(Semaphore::new(cap)),
            max_connections: cap,
            header_timeout,
        }
    }

    /// Number of currently live connections holding permits. O(1).
    #[must_use]
    pub fn active_connections(&self) -> usize {
        self.max_connections
            .saturating_sub(self.permits.available_permits())
    }
}

impl axum::serve::Listener for HardenedTcpListener {
    type Io = HeaderTimeoutStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            let Ok(permit) = Arc::clone(&self.permits).acquire_owned().await else {
                // Unreachable: `self.permits` is never closed while `self` exists.
                sleep(ACCEPT_ERROR_BACKOFF).await;
                continue;
            };
            match self.inner.accept().await {
                Ok((stream, addr)) => {
                    if let Err(err) = stream.set_nodelay(true) {
                        tracing::debug!(?err, "set_nodelay failed on API client socket");
                    }
                    return (
                        HeaderTimeoutStream::new(stream, permit, self.header_timeout),
                        addr,
                    );
                }
                Err(err) => {
                    drop(permit);
                    tracing::warn!(?err, "HardenedTcpListener accept error; backing off");
                    sleep(ACCEPT_ERROR_BACKOFF).await;
                }
            }
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.inner.local_addr()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn header_timeout_stream_evicts_slow_reader_on_write_stall() {
        let tcp_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = tcp_listener.local_addr().expect("local_addr");
        // Hold client open without reading so kernel send buffer fills and blocks writes.
        let _silent_client = TcpStream::connect(addr).await.expect("connect");
        let (server_stream, _) = tcp_listener.accept().await.expect("accept");
        let permits = Arc::new(Semaphore::new(1));
        let permit = Arc::clone(&permits).acquire_owned().await.expect("permit");
        // header_timeout = 20ms => write_timeout = min(30s, 60ms) = 60ms.
        let mut wrapped =
            HeaderTimeoutStream::new(server_stream, permit, Duration::from_millis(20));
        let chunk = vec![b'X'; 256 * 1024];
        let mut got_timeout = false;
        for _ in 0..256 {
            match wrapped.write_all(&chunk).await {
                Ok(()) => continue,
                Err(err) => {
                    assert_eq!(err.kind(), io::ErrorKind::TimedOut);
                    got_timeout = true;
                    break;
                }
            }
        }
        assert!(
            got_timeout,
            "stalled TCP write to a non-reading peer must fail with TimedOut"
        );
        drop(wrapped);
        assert_eq!(
            permits.available_permits(),
            1,
            "dropping evicted stream must release its connection permit"
        );
    }

    #[tokio::test]
    async fn header_timeout_stream_handles_peer_reset_and_clean_flush_shutdown() {
        use tokio::io::AsyncReadExt;

        // 1) Normal write + flush + shutdown clears deadlines cleanly.
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let mut client = TcpStream::connect(addr).await.expect("connect");
        let (server_stream, _) = listener.accept().await.expect("accept");
        let permits = Arc::new(Semaphore::new(2));
        let permit = Arc::clone(&permits).acquire_owned().await.expect("permit");
        let mut wrapped = HeaderTimeoutStream::new(server_stream, permit, Duration::from_secs(1));
        wrapped.write_all(b"hello").await.expect("write");
        wrapped.flush().await.expect("flush");
        wrapped.shutdown().await.expect("shutdown");
        let mut got = Vec::new();
        client.read_to_end(&mut got).await.expect("read");
        assert_eq!(got, b"hello");

        // 2) Writing after the peer closes hits the Poll::Ready(Err) arm and clears write_deadline.
        let (server_stream2, _) = {
            let c2 = TcpStream::connect(addr).await.expect("connect2");
            let pair = listener.accept().await.expect("accept2");
            drop(c2);
            pair
        };
        let permit2 = Arc::clone(&permits).acquire_owned().await.expect("permit2");
        let mut wrapped2 =
            HeaderTimeoutStream::new(server_stream2, permit2, Duration::from_millis(200));
        let mut saw_err = false;
        let payload = vec![b'Z'; 64 * 1024];
        for _ in 0..32 {
            if wrapped2.write_all(&payload).await.is_err() {
                saw_err = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(saw_err, "writing to a closed peer must surface an IO error");
        let _ = wrapped2.flush().await;
    }
}
