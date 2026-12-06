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

/// Brief backoff after a transient OS `accept(2)` error (e.g. `EMFILE`).
const ACCEPT_ERROR_BACKOFF_MILLIS: u64 = 50;
const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(ACCEPT_ERROR_BACKOFF_MILLIS);

/// HTTP header terminator `\r\n\r\n` packed big-endian for O(1) matching.
const HEADER_TERMINATOR_BE: u32 = u32::from_be_bytes(*b"\r\n\r\n");

/// A [`TcpStream`] guarded by an [`OwnedSemaphorePermit`] and an initial HTTP
/// header read deadline.
///
/// The permit is automatically returned to the listener semaphore on `Drop`.
/// The deadline clears as soon as `\r\n\r\n` is observed in incoming bytes.
pub struct HeaderTimeoutStream {
    inner: TcpStream,
    _permit: OwnedSemaphorePermit,
    deadline: Option<Pin<Box<Sleep>>>,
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
            header_tail: 0,
        }
    }

    /// Returns `true` once the initial `\r\n\r\n` header terminator has arrived.
    #[must_use]
    pub fn headers_received(&self) -> bool {
        self.deadline.is_none()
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
                        "HTTP request header read timed out",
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
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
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
