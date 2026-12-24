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
//! 3. **HTTP/1.x only**: a connection opening with the HTTP/2 preface is
//!    refused. The timeouts above follow HTTP/1 request boundaries, which
//!    HTTP/2 frames do not have, so an HTTP/2 client could clear the idle
//!    deadline with a frame that needs no answer and keep its permit.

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

/// Bare-LF HTTP header terminator `\n\n` (matched by `hyper 1.8.1` / `httparse`).
const BARE_LF_TERMINATOR_MASK: u32 = 0x0000_FFFF;
const BARE_LF_TERMINATOR_BE: u32 = ((b'\n' as u32) << 8) | (b'\n' as u32);

/// Mixed LF + CRLF HTTP header terminator `\n\r\n` (accepted by `httparse`).
const LF_CRLF_TERMINATOR_MASK: u32 = 0x00FF_FFFF;
const LF_CRLF_TERMINATOR_BE: u32 = ((b'\n' as u32) << 16) | ((b'\r' as u32) << 8) | (b'\n' as u32);

/// Maximum leading empty CRLF bytes tolerated before the HTTP request-line
/// (RFC 9112 §2.2 permits at most one empty line; 8 bytes covers two CRLF
/// pairs while rejecting CRLF-flood probes in O(1)).
const MAX_LEADING_CRLF_BYTES: u8 = 8;

/// Length of the fixed stack buffer used to classify an HTTP request method
/// prefix (`GET `, `HEAD `, `DELETE `, `OPTIONS ` — longest is 8 bytes).
const REQ_METHOD_PREFIX_LEN: usize = 8;

/// First bytes of the HTTP/2 connection preface (`PRI * HTTP/2.0\r\n...`).
/// HTTP/2 is compiled in through another crate's features, so the server would
/// accept it. No HTTP/1.x request the API serves starts with these bytes.
const HTTP2_PREFACE_PREFIX: &[u8; REQ_METHOD_PREFIX_LEN] = b"PRI * HT";

/// Byte-by-byte O(1), zero-allocation header line state machine detecting
/// whether the current HTTP/1.x request declares a request body via a non-zero
/// `Content-Length` (`'1'..='9'`) or any `Transfer-Encoding` header
/// (Wave-33 Reviewer 4 #4 — closes the 256-permit Slowloris DoS bypass).
#[derive(Clone, Copy, Default)]
enum BodyHeaderScanState {
    /// Still on the request line or skipping an unrelated header line.
    #[default]
    SkipToLf,
    /// At column 0 of a header line (immediately after `\n`).
    LineStart,
    /// Matching lowercase ASCII `content-length:` at byte index `pos`.
    MatchCl(u8),
    /// Scanning a `content-length:` value until `\n` for any non-zero digit.
    ClValue,
    /// Matching lowercase ASCII `transfer-encoding:` at byte index `pos`.
    MatchTe(u8),
}

#[derive(Clone, Copy, Default)]
struct HeaderBodyScanner {
    state: BodyHeaderScanState,
    has_body: bool,
}

impl HeaderBodyScanner {
    const CL_PREFIX: &'static [u8] = b"content-length:";
    const TE_PREFIX: &'static [u8] = b"transfer-encoding:";

    #[inline]
    fn reset(&mut self) {
        self.state = BodyHeaderScanState::SkipToLf;
        self.has_body = false;
    }

    #[inline]
    const fn has_body(self) -> bool {
        self.has_body
    }

    #[inline]
    fn push(&mut self, byte: u8) {
        if self.has_body {
            return;
        }
        if byte == b'\n' {
            self.state = BodyHeaderScanState::LineStart;
            return;
        }
        match self.state {
            BodyHeaderScanState::SkipToLf => {}
            BodyHeaderScanState::LineStart => {
                let lc = byte.to_ascii_lowercase();
                if lc == b'c' {
                    self.state = BodyHeaderScanState::MatchCl(1);
                } else if lc == b't' {
                    self.state = BodyHeaderScanState::MatchTe(1);
                } else {
                    self.state = BodyHeaderScanState::SkipToLf;
                }
            }
            BodyHeaderScanState::MatchCl(pos) => {
                if Self::CL_PREFIX
                    .get(usize::from(pos))
                    .is_some_and(|&expected| byte.to_ascii_lowercase() == expected)
                {
                    let next = pos.saturating_add(1);
                    self.state = if usize::from(next) == Self::CL_PREFIX.len() {
                        BodyHeaderScanState::ClValue
                    } else {
                        BodyHeaderScanState::MatchCl(next)
                    };
                } else {
                    self.state = BodyHeaderScanState::SkipToLf;
                }
            }
            BodyHeaderScanState::ClValue => {
                if matches!(byte, b'1'..=b'9') {
                    self.has_body = true;
                }
            }
            BodyHeaderScanState::MatchTe(pos) => {
                if Self::TE_PREFIX
                    .get(usize::from(pos))
                    .is_some_and(|&expected| byte.to_ascii_lowercase() == expected)
                {
                    let next = pos.saturating_add(1);
                    if usize::from(next) == Self::TE_PREFIX.len() {
                        self.has_body = true;
                    } else {
                        self.state = BodyHeaderScanState::MatchTe(next);
                    }
                } else {
                    self.state = BodyHeaderScanState::SkipToLf;
                }
            }
        }
    }
}

/// A [`TcpStream`] guarded by an [`OwnedSemaphorePermit`], an initial HTTP
/// header read deadline, a bounded keep-alive idle deadline between requests,
/// and a bounded cumulative write-stall deadline against slow-reading clients.
///
/// The permit is automatically returned to the listener semaphore on `Drop`.
/// The deadline clears only after at least one non-CRLF request-line byte AND
/// a header terminator (`\r\n\r\n`, `\n\n`, or `\n\r\n`) have been observed
/// (Wave-28 API-C1 / Wave-33 M8), and re-arms to a bounded idle timeout once
/// the response writes/flushes unless a pipelined request's headers already
/// arrived on the stream.
pub struct HeaderTimeoutStream {
    inner: TcpStream,
    _permit: OwnedSemaphorePermit,
    deadline: Option<Pin<Box<Sleep>>>,
    idle_timeout: Duration,
    write_deadline: Option<Pin<Box<Sleep>>>,
    write_timeout: Duration,
    headers_done: bool,
    wrote_response_bytes: bool,
    seen_non_crlf: bool,
    leading_crlf_bytes: u8,
    header_tail: u32,
    /// First 8 non-leading-CRLF bytes of the current HTTP request line
    /// (O(1) stack storage) to identify bodyless methods (`GET `, `HEAD `,
    /// `DELETE `, `OPTIONS `) that may be followed immediately by pipelined
    /// request headers on the same TCP read (Wave-33 M8).
    req_method: [u8; REQ_METHOD_PREFIX_LEN],
    req_method_len: u8,
    /// O(1) tracker for non-zero `Content-Length` or `Transfer-Encoding` in
    /// the current request's header block (reset when header block completes).
    req_body_scanner: HeaderBodyScanner,
    /// Number of complete pipelined request header blocks already read from
    /// TCP while earlier responses were still being written.
    pipelined_complete: u16,
    /// Whether bytes arriving after the current headers are scanned as
    /// pipelined HTTP request headers (true only after a bodyless request with
    /// no non-zero `Content-Length` and no `Transfer-Encoding`).
    pipe_scanning: bool,
    pipe_seen_non_crlf: bool,
    pipe_leading_crlf_bytes: u8,
    pipe_header_tail: u32,
    pipe_method: [u8; REQ_METHOD_PREFIX_LEN],
    pipe_method_len: u8,
    pipe_body_scanner: HeaderBodyScanner,
    /// First 13 bytes of the current outgoing HTTP response status line
    /// (`HTTP/1.x 1dd ` / `HTTP/1.x 1dd\r`), captured in O(1) stack storage so
    /// split writes and `1xx` interim responses are classified identically to
    /// single-buffer writes (Wave-32 RT1-05).
    resp_prefix: [u8; 13],
    resp_prefix_len: u8,
    /// 4-byte sliding suffix used ONLY while scanning a `1xx` interim header
    /// block for `\r\n\r\n` so a coalesced final response resets the prefix.
    resp_header_tail: u32,
    interim_header_ended: bool,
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
            wrote_response_bytes: false,
            seen_non_crlf: false,
            leading_crlf_bytes: 0,
            header_tail: 0,
            req_method: [0u8; REQ_METHOD_PREFIX_LEN],
            req_method_len: 0,
            req_body_scanner: HeaderBodyScanner::default(),
            pipelined_complete: 0,
            pipe_scanning: false,
            pipe_seen_non_crlf: false,
            pipe_leading_crlf_bytes: 0,
            pipe_header_tail: 0,
            pipe_method: [0u8; REQ_METHOD_PREFIX_LEN],
            pipe_method_len: 0,
            pipe_body_scanner: HeaderBodyScanner::default(),
            resp_prefix: [0u8; 13],
            resp_prefix_len: 0,
            resp_header_tail: 0,
            interim_header_ended: false,
        }
    }

    /// Returns `true` once the initial HTTP header terminator has arrived.
    #[must_use]
    pub fn headers_received(&self) -> bool {
        self.headers_done
    }

    /// Returns `true` when the sliding 4-byte header tail ends with a valid
    /// HTTP/1.x header terminator accepted by `hyper` / `httparse`:
    /// `\r\n\r\n`, bare-LF `\n\n` (covers `\r\n\n`), or mixed `\n\r\n`. O(1).
    #[inline]
    #[must_use]
    const fn is_header_terminator(tail: u32) -> bool {
        tail == HEADER_TERMINATOR_BE
            || (tail & BARE_LF_TERMINATOR_MASK) == BARE_LF_TERMINATOR_BE
            || (tail & LF_CRLF_TERMINATOR_MASK) == LF_CRLF_TERMINATOR_BE
    }

    /// Returns `true` when the captured request-line prefix starts with a
    /// bodyless HTTP method (`GET `, `HEAD `, `DELETE `, `OPTIONS `), meaning
    /// bytes immediately following its header terminator belong to pipelined
    /// request headers rather than a request body (when no non-zero
    /// `Content-Length` or `Transfer-Encoding` header was declared). Pure, O(1).
    #[inline]
    #[must_use]
    fn is_bodyless_method(prefix: &[u8; REQ_METHOD_PREFIX_LEN], len: u8) -> bool {
        let slice = &prefix[..usize::from(len).min(REQ_METHOD_PREFIX_LEN)];
        slice.starts_with(b"GET ")
            || slice.starts_with(b"HEAD ")
            || slice.starts_with(b"DELETE ")
            || slice.starts_with(b"OPTIONS ")
    }

    /// Returns `true` when the captured request-line prefix starts with a known
    /// HTTP method token (`GET `, `POST `, `PUT `, `DELETE `, `HEAD `,
    /// `OPTIONS `, `PATCH `). Pure, O(1).
    #[inline]
    #[must_use]
    fn is_known_http_method(prefix: &[u8; REQ_METHOD_PREFIX_LEN], len: u8) -> bool {
        let slice = &prefix[..usize::from(len).min(REQ_METHOD_PREFIX_LEN)];
        slice.starts_with(b"GET ")
            || slice.starts_with(b"POST ")
            || slice.starts_with(b"PUT ")
            || slice.starts_with(b"DELETE ")
            || slice.starts_with(b"HEAD ")
            || slice.starts_with(b"OPTIONS ")
            || slice.starts_with(b"PATCH ")
    }

    /// Scans trailing bytes after a bodyless request's headers for pipelined
    /// HTTP requests so their headers are accounted for before Response 1
    /// flushes and a pipelined `POST` body starting with whitespace/CRLF is
    /// never misclassified as a leading-CRLF flood (Wave-33 M8). O(len), zero alloc.
    fn scan_pipelined_bytes(&mut self, bytes: &[u8]) -> io::Result<()> {
        for &byte in bytes {
            if !self.pipe_scanning {
                return Ok(());
            }
            if !self.pipe_seen_non_crlf {
                if byte == b'\r' || byte == b'\n' {
                    self.pipe_leading_crlf_bytes = self.pipe_leading_crlf_bytes.saturating_add(1);
                    if self.pipe_leading_crlf_bytes > MAX_LEADING_CRLF_BYTES {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "excessive leading CRLF before HTTP request line",
                        ));
                    }
                    continue;
                }
                self.pipe_seen_non_crlf = true;
            }
            let mlen = usize::from(self.pipe_method_len);
            if mlen < REQ_METHOD_PREFIX_LEN {
                self.pipe_method[mlen] = byte;
                self.pipe_method_len = self.pipe_method_len.saturating_add(1);
            }
            self.pipe_body_scanner.push(byte);
            self.pipe_header_tail = (self.pipe_header_tail << 8) | u32::from(byte);
            if Self::is_header_terminator(self.pipe_header_tail) {
                let known_method =
                    Self::is_known_http_method(&self.pipe_method, self.pipe_method_len);
                let bodyless = known_method
                    && Self::is_bodyless_method(&self.pipe_method, self.pipe_method_len)
                    && !self.pipe_body_scanner.has_body();
                if known_method {
                    self.pipelined_complete = self.pipelined_complete.saturating_add(1);
                }
                self.pipe_seen_non_crlf = false;
                self.pipe_leading_crlf_bytes = 0;
                self.pipe_header_tail = 0;
                self.pipe_method = [0u8; REQ_METHOD_PREFIX_LEN];
                self.pipe_method_len = 0;
                self.pipe_body_scanner.reset();
                if !bodyless {
                    // Any bytes following a pipelined POST/PUT/PATCH, a
                    // body-bearing request, or non-HTTP bytes are not another
                    // pipelined header block.
                    self.pipe_scanning = false;
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    /// Returns `true` when the captured status-line prefix is an HTTP/1.x `1xx`
    /// interim response (`HTTP/1.x 1dd ` or `HTTP/1.x 1dd\r`). Pure, O(1).
    #[must_use]
    fn is_interim_1xx_prefix(prefix: &[u8; 13], len: u8) -> bool {
        len == 13
            && &prefix[..7] == b"HTTP/1."
            && prefix[7].is_ascii_digit()
            && prefix[8] == b' '
            && prefix[9] == b'1'
            && prefix[10].is_ascii_digit()
            && prefix[11].is_ascii_digit()
            && (prefix[12] == b' ' || prefix[12] == b'\r')
    }

    fn reset_response_tracker(&mut self) {
        self.resp_prefix_len = 0;
        self.resp_header_tail = 0;
        self.interim_header_ended = false;
    }

    /// Observes written response bytes in O(1) for non-`1xx` responses (copies
    /// at most 13 bytes per response). For `1xx` interim responses, scans for
    /// `\r\n\r\n` so a subsequent response coalesced in the same write buffer
    /// resets and classifies the final response properly.
    fn observe_written_response(&mut self, written: &[u8]) {
        let mut idx = 0;
        while idx < written.len() {
            if self.interim_header_ended {
                self.reset_response_tracker();
            }
            let cur_len = usize::from(self.resp_prefix_len);
            if cur_len < self.resp_prefix.len() {
                let take = (self.resp_prefix.len() - cur_len).min(written.len() - idx);
                self.resp_prefix[cur_len..cur_len + take]
                    .copy_from_slice(&written[idx..idx + take]);
                for &b in &written[idx..idx + take] {
                    self.resp_header_tail = (self.resp_header_tail << 8) | u32::from(b);
                }
                self.resp_prefix_len = self
                    .resp_prefix_len
                    .saturating_add(u8::try_from(take).unwrap_or(0));
                idx += take;
                continue;
            }
            if !Self::is_interim_1xx_prefix(&self.resp_prefix, self.resp_prefix_len) {
                return;
            }
            while idx < written.len() {
                self.resp_header_tail = (self.resp_header_tail << 8) | u32::from(written[idx]);
                idx += 1;
                if self.resp_header_tail == HEADER_TERMINATOR_BE {
                    self.interim_header_ended = true;
                    break;
                }
            }
        }
    }

    fn arm_keepalive_idle(&mut self, cx: &mut Context<'_>) {
        if self.headers_done && self.wrote_response_bytes {
            let is_interim = Self::is_interim_1xx_prefix(&self.resp_prefix, self.resp_prefix_len);
            self.wrote_response_bytes = false;
            self.reset_response_tracker();
            if is_interim {
                // Wave-32 RT1-05 + Hostile Review #4: 1xx interim responses
                // (e.g. `100 Continue`, `103 Early Hints`) precede the request
                // body upload or final response — clear any stale keep-alive
                // deadline from a pipelined previous request and do NOT arm
                // idle/CRLF scanning across the request body upload.
                self.deadline = None;
                return;
            }
            if self.pipelined_complete > 0 {
                // Wave-33 M8: the next pipelined request's headers were already
                // completely received from TCP — do NOT arm idle/leading-CRLF
                // scanning across its request body!
                self.pipelined_complete -= 1;
                self.deadline = None;
                return;
            }
            let mut dl = Box::pin(sleep(self.idle_timeout));
            // Immediately register the timer waker on the current task so an
            // already-armed idle keep-alive deadline always wakes the reader.
            let _registered = dl.as_mut().poll(cx);
            self.deadline = Some(dl);
            if self.pipe_scanning && (self.pipe_seen_non_crlf || self.pipe_leading_crlf_bytes > 0) {
                // Transfer partial pipelined request header state into the
                // active header scanner so completion bytes (e.g. final `\n\n`
                // or `\r\n\r\n`) disarm cleanly while a stalled partial header
                // still times out.
                self.seen_non_crlf = self.pipe_seen_non_crlf;
                self.leading_crlf_bytes = self.pipe_leading_crlf_bytes;
                self.header_tail = self.pipe_header_tail;
                self.req_method = self.pipe_method;
                self.req_method_len = self.pipe_method_len;
                self.req_body_scanner = self.pipe_body_scanner;
            } else {
                self.seen_non_crlf = false;
                self.leading_crlf_bytes = 0;
                self.header_tail = 0;
                self.req_method = [0u8; REQ_METHOD_PREFIX_LEN];
                self.req_method_len = 0;
                self.req_body_scanner.reset();
            }
            self.pipe_scanning = false;
            self.pipe_seen_non_crlf = false;
            self.pipe_leading_crlf_bytes = 0;
            self.pipe_header_tail = 0;
            self.pipe_method = [0u8; REQ_METHOD_PREFIX_LEN];
            self.pipe_method_len = 0;
            self.pipe_body_scanner.reset();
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
        if let Some(deadline) = self.deadline.as_mut()
            && deadline.as_mut().poll(cx).is_ready()
        {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "HTTP request header/idle read timed out",
            )));
        }
        let before = buf.filled().len();
        match Pin::new(&mut self.inner).poll_read(cx, buf) {
            Poll::Ready(Ok(())) => {
                let filled = &buf.filled()[before..];
                if self.deadline.is_some() {
                    let mut trailing_start: Option<usize> = None;
                    for (idx, &byte) in filled.iter().enumerate() {
                        if !self.seen_non_crlf {
                            if byte == b'\r' || byte == b'\n' {
                                self.leading_crlf_bytes = self.leading_crlf_bytes.saturating_add(1);
                                if self.leading_crlf_bytes > MAX_LEADING_CRLF_BYTES {
                                    return Poll::Ready(Err(io::Error::new(
                                        io::ErrorKind::InvalidData,
                                        "excessive leading CRLF before HTTP request line",
                                    )));
                                }
                                continue;
                            }
                            self.seen_non_crlf = true;
                        }
                        let mlen = usize::from(self.req_method_len);
                        if mlen < REQ_METHOD_PREFIX_LEN {
                            self.req_method[mlen] = byte;
                            self.req_method_len = self.req_method_len.saturating_add(1);
                            if &self.req_method == HTTP2_PREFACE_PREFIX {
                                return Poll::Ready(Err(io::Error::new(
                                    io::ErrorKind::InvalidData,
                                    "HTTP/2 is not served on this listener",
                                )));
                            }
                        }
                        self.req_body_scanner.push(byte);
                        self.header_tail = (self.header_tail << 8) | u32::from(byte);
                        if Self::is_header_terminator(self.header_tail) {
                            self.headers_done = true;
                            self.deadline = None;
                            self.write_deadline = None;
                            self.wrote_response_bytes = false;
                            self.reset_response_tracker();
                            self.pipe_scanning =
                                Self::is_bodyless_method(&self.req_method, self.req_method_len)
                                    && !self.req_body_scanner.has_body();
                            self.req_body_scanner.reset();
                            self.pipe_seen_non_crlf = false;
                            self.pipe_leading_crlf_bytes = 0;
                            self.pipe_header_tail = 0;
                            self.pipe_method = [0u8; REQ_METHOD_PREFIX_LEN];
                            self.pipe_method_len = 0;
                            self.pipe_body_scanner.reset();
                            trailing_start = Some(idx + 1);
                            break;
                        }
                    }
                    if let Some(start) = trailing_start
                        && self.pipe_scanning
                        && start < filled.len()
                        && let Err(err) = self.scan_pipelined_bytes(&filled[start..])
                    {
                        return Poll::Ready(Err(err));
                    }
                } else if self.pipe_scanning
                    && !filled.is_empty()
                    && let Err(err) = self.scan_pipelined_bytes(filled)
                {
                    return Poll::Ready(Err(err));
                }
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl AsyncWrite for HeaderTimeoutStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        // Wave-28 (API-H1): enforce a cumulative per-response write deadline so
        // a slow reader draining 1 byte every (write_timeout - 1s) cannot reset
        // the timer indefinitely; cleared on successful `poll_flush`, when the
        // next request's headers arrive, on `poll_shutdown`, or on I/O error.
        if let Poll::Ready(Err(err)) = self.poll_write_stall(cx) {
            self.write_deadline = None;
            return Poll::Ready(Err(err));
        }
        match Pin::new(&mut self.inner).poll_write(cx, buf) {
            Poll::Ready(Ok(n)) => {
                if n > 0 {
                    self.wrote_response_bytes = true;
                    self.observe_written_response(&buf[..n]);
                }
                Poll::Ready(Ok(n))
            }
            Poll::Ready(Err(err)) => {
                self.write_deadline = None;
                Poll::Ready(Err(err))
            }
            Poll::Pending => match self.poll_write_stall(cx) {
                Poll::Ready(Err(err)) => {
                    self.write_deadline = None;
                    Poll::Ready(Err(err))
                }
                _ => Poll::Pending,
            },
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        // Wave-32 Hostile Review #3: only check an ALREADY-armed write deadline
        // before calling `inner.poll_flush` so ready no-op flushes from hyper's
        // poll loop never allocate/register/drop a `Box<Sleep>` per poll.
        if let Some(dl) = self.write_deadline.as_mut()
            && dl.as_mut().poll(cx).is_ready()
        {
            self.write_deadline = None;
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "HTTP response write timed out",
            )));
        }
        match Pin::new(&mut self.inner).poll_flush(cx) {
            Poll::Ready(Ok(())) => {
                // Wave-32 RT1-05: clear the cumulative write deadline once the
                // flush completes cleanly so subsequent writes (e.g. final 200
                // OK after 100 Continue or pipelined responses) get a fresh
                // write budget.
                self.write_deadline = None;
                self.arm_keepalive_idle(cx);
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(err)) => {
                self.write_deadline = None;
                Poll::Ready(Err(err))
            }
            Poll::Pending => match self.poll_write_stall(cx) {
                Poll::Ready(Err(err)) => {
                    self.write_deadline = None;
                    Poll::Ready(Err(err))
                }
                _ => Poll::Pending,
            },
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

    #[tokio::test]
    async fn header_timeout_stream_does_not_disarm_on_leading_crlf_and_rejects_crlf_flood() {
        use tokio::io::AsyncReadExt;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let permits = Arc::new(Semaphore::new(2));

        // 1) Sending 4 bytes `\r\n\r\n` alone must NOT disarm the read deadline (API-C1).
        let mut client1 = TcpStream::connect(addr).await.expect("connect1");
        let (server1, _) = listener.accept().await.expect("accept1");
        let p1 = Arc::clone(&permits).acquire_owned().await.expect("p1");
        let mut wrapped1 = HeaderTimeoutStream::new(server1, p1, Duration::from_millis(40));
        client1.write_all(b"\r\n\r\n").await.expect("send crlf");
        let mut buf = [0u8; 64];
        let n = wrapped1.read(&mut buf).await.expect("read crlf");
        assert_eq!(n, 4);
        assert!(
            !wrapped1.headers_received(),
            "leading CRLF alone must not mark headers received"
        );
        // Next read must hit TimedOut instead of parking forever.
        let err = wrapped1
            .read(&mut buf)
            .await
            .expect_err("must time out after leading CRLF without request line");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        drop(wrapped1);

        // 2) > MAX_LEADING_CRLF_BYTES before request-line is rejected immediately with InvalidData.
        let mut client2 = TcpStream::connect(addr).await.expect("connect2");
        let (server2, _) = listener.accept().await.expect("accept2");
        let p2 = Arc::clone(&permits).acquire_owned().await.expect("p2");
        let mut wrapped2 = HeaderTimeoutStream::new(server2, p2, Duration::from_secs(5));
        client2
            .write_all(b"\r\n\r\n\r\n\r\n\r\n")
            .await
            .expect("send flood");
        let err2 = wrapped2
            .read(&mut buf)
            .await
            .expect_err("CRLF flood must fail with InvalidData");
        assert_eq!(err2.kind(), io::ErrorKind::InvalidData);
        drop(wrapped2);
        assert_eq!(permits.available_permits(), 2);
    }

    /// An HTTP/2 client could clear the idle deadline with a WINDOW_UPDATE
    /// whose payload is CR LF CR LF and hold its permit for ever, so the
    /// preface itself is refused, whole or in pieces.
    #[tokio::test]
    async fn test_regression_http2_preface_is_refused_and_releases_its_permit() {
        use tokio::io::AsyncReadExt;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let permits = Arc::new(Semaphore::new(1));
        let preface: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
        for split in [0, 5] {
            let mut client = TcpStream::connect(addr).await.expect("connect");
            let (server, _) = listener.accept().await.expect("accept");
            let permit = Arc::clone(&permits).acquire_owned().await.expect("permit");
            let mut wrapped = HeaderTimeoutStream::new(server, permit, Duration::from_secs(5));
            let mut buf = [0u8; 64];
            if split > 0 {
                client.write_all(&preface[..split]).await.expect("send");
                let n = wrapped.read(&mut buf).await.expect("partial preface");
                assert_eq!(n, split);
            }
            client.write_all(&preface[split..]).await.expect("send");
            let err = wrapped.read(&mut buf).await.expect_err("refused");
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            drop(wrapped);
            assert_eq!(permits.available_permits(), 1, "permit released");
        }
    }

    #[tokio::test]
    async fn header_timeout_stream_enforces_cumulative_write_deadline_against_trickle_reader() {
        use tokio::io::AsyncReadExt;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let mut client = TcpStream::connect(addr).await.expect("connect");
        let (server, _) = listener.accept().await.expect("accept");
        let permits = Arc::new(Semaphore::new(1));
        let permit = Arc::clone(&permits).acquire_owned().await.expect("permit");
        // header_timeout = 20ms => cumulative write_timeout = 60ms.
        let mut wrapped = HeaderTimeoutStream::new(server, permit, Duration::from_millis(20));

        // Client trickles 1 byte every 15ms (well under 60ms per-write) — cumulative
        // deadline must still evict the slow writer once total write span exceeds 60ms.
        let reader = tokio::spawn(async move {
            let mut b = [0u8; 1];
            for _ in 0..12 {
                tokio::time::sleep(Duration::from_millis(15)).await;
                if client.read(&mut b).await.unwrap_or(0) == 0 {
                    break;
                }
            }
        });

        let mut timed_out = false;
        let payload = vec![b'A'; 4096];
        for _ in 0..20 {
            match wrapped.write(&payload).await {
                Ok(_) => tokio::time::sleep(Duration::from_millis(12)).await,
                Err(err) => {
                    assert_eq!(err.kind(), io::ErrorKind::TimedOut);
                    timed_out = true;
                    break;
                }
            }
        }
        reader.abort();
        assert!(
            timed_out,
            "cumulative write deadline must evict slow trickle writes without flushing"
        );
    }

    #[tokio::test]
    async fn header_timeout_stream_rearms_idle_waker_after_response_flush_and_evicts_slow_request2()
    {
        use tokio::io::AsyncReadExt;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let mut client = TcpStream::connect(addr).await.expect("connect");
        let (server, _) = listener.accept().await.expect("accept");
        let permits = Arc::new(Semaphore::new(1));
        let permit = Arc::clone(&permits).acquire_owned().await.expect("permit");
        // header_timeout = 20ms => idle_timeout = 120ms.
        let mut wrapped = HeaderTimeoutStream::new(server, permit, Duration::from_millis(20));

        // Request 1 arrives completely.
        client
            .write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .expect("req1");
        let mut buf = [0u8; 128];
        let _ = wrapped.read(&mut buf).await.expect("read req1");
        assert!(wrapped.headers_received());

        // Response 1 writes + flushes, arming keep-alive idle timer with waker registered.
        wrapped
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
            .await
            .expect("write resp1");
        wrapped.flush().await.expect("flush resp1");
        let mut resp_buf = [0u8; 64];
        let _ = client.read(&mut resp_buf).await.expect("client read resp1");

        // Request 2 sends only a partial header and stalls (keep-alive Slowloris).
        client.write_all(b"GET /slow ").await.expect("req2 partial");
        let n = wrapped.read(&mut buf).await.expect("read partial req2");
        assert!(n > 0);
        let err = wrapped
            .read(&mut buf)
            .await
            .expect_err("stalled partial Request 2 must time out");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    }

    #[tokio::test]
    async fn header_timeout_stream_allows_crlf_heavy_post_body_after_headers() {
        use tokio::io::AsyncReadExt;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let mut client = TcpStream::connect(addr).await.expect("connect");
        let (server, _) = listener.accept().await.expect("accept");
        let permits = Arc::new(Semaphore::new(1));
        let permit = Arc::clone(&permits).acquire_owned().await.expect("permit");
        let mut wrapped = HeaderTimeoutStream::new(server, permit, Duration::from_secs(2));

        // Send headers first, read them, call an empty flush (as hyper can),
        // then send a multi-packet POST body starting with >8 CRLF bytes.
        client
            .write_all(b"POST /data HTTP/1.1\r\nContent-Length: 20\r\n\r\n")
            .await
            .expect("post headers");
        let mut buf = [0u8; 128];
        let _ = wrapped.read(&mut buf).await.expect("read headers");
        assert!(wrapped.headers_received());
        // Empty flush before any response bytes are written must NOT arm keep-alive idle.
        wrapped.flush().await.expect("pre-response flush");

        let body = b"\r\n\r\n\r\n\r\n\r\n\r\nhello!\r\n";
        client.write_all(body).await.expect("post body");
        let mut got = vec![0u8; body.len()];
        wrapped
            .read_exact(&mut got)
            .await
            .expect("CRLF-heavy POST body must not be rejected as leading CRLF flood");
        assert_eq!(got, body);
    }

    #[tokio::test]
    async fn header_timeout_stream_flush_times_out_after_write_deadline_expires() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let _client = TcpStream::connect(addr).await.expect("connect");
        let (server, _) = listener.accept().await.expect("accept");
        let permits = Arc::new(Semaphore::new(2));
        let permit = Arc::clone(&permits).acquire_owned().await.expect("permit");
        // header_timeout = 15ms => write_timeout = 45ms.
        let mut wrapped = HeaderTimeoutStream::new(server, permit, Duration::from_millis(15));
        let n = wrapped.write(b"ok").await.expect("initial write succeeds");
        assert_eq!(n, 2);
        // Let the cumulative write deadline expire before calling flush.
        tokio::time::sleep(Duration::from_millis(65)).await;
        let err = wrapped
            .flush()
            .await
            .expect_err("flush after expired write deadline must time out");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        // Shutdown clears any residual write_deadline cleanly.
        wrapped.shutdown().await.expect("shutdown succeeds");
        drop(wrapped);
        assert_eq!(permits.available_permits(), 2);
    }

    // -----------------------------------------------------------------------
    // Wave-32 RT1-05 — poll_flush clears write_deadline + 1xx interim detection
    // -----------------------------------------------------------------------

    #[test]
    fn is_interim_1xx_prefix_classifies_all_permutations() {
        let check = |s: &[u8]| -> bool {
            let mut buf = [0u8; 13];
            let len = s.len().min(13);
            buf[..len].copy_from_slice(&s[..len]);
            HeaderTimeoutStream::is_interim_1xx_prefix(&buf, len as u8)
        };
        // Valid HTTP/1.x 1xx interim responses (100..=199 with space or CR).
        assert!(check(b"HTTP/1.1 100 Continue\r\n\r\n"));
        assert!(check(b"HTTP/1.1 100\r\n\r\n"));
        assert!(check(b"HTTP/1.1 101 Switching Protocols\r\n"));
        assert!(check(b"HTTP/1.1 102 Processing\r\n"));
        assert!(check(b"HTTP/1.1 103 Early Hints\r\n"));
        assert!(check(b"HTTP/1.1 199 Custom\r\n"));
        assert!(check(b"HTTP/1.0 100 Continue\r\n"));

        // Non-1xx responses & malformed prefixes must return false.
        assert!(!check(b"HTTP/1.1 200 OK\r\n"));
        assert!(!check(b"HTTP/1.1 204 No Content\r\n"));
        assert!(!check(b"HTTP/1.1 301 Moved\r\n"));
        assert!(!check(b"HTTP/1.1 400 Bad Request\r\n"));
        assert!(!check(b"HTTP/1.1 500 Internal\r\n"));
        assert!(!check(b"HTTP/2.0 100 Continue\r\n"));
        assert!(!check(b"HTTP/1.1 1000 Bad\r\n"));
        assert!(!check(b"HTTP/1.1 10a Bad\r\n"));
        assert!(!check(b"HTTP/1.1 100")); // only 12 bytes (incomplete)
        assert!(!check(b"hello"));
        assert!(!check(b""));
    }

    #[tokio::test]
    async fn header_timeout_stream_100_continue_does_not_arm_idle_or_crlf_scan_and_clears_write_deadline()
     {
        use tokio::io::AsyncReadExt;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let mut client = TcpStream::connect(addr).await.expect("connect");
        let (server, _) = listener.accept().await.expect("accept");
        let permits = Arc::new(Semaphore::new(1));
        let permit = Arc::clone(&permits).acquire_owned().await.expect("permit");
        // header_timeout = 20ms => write_timeout = 60ms, idle_timeout = 120ms.
        let mut wrapped = HeaderTimeoutStream::new(server, permit, Duration::from_millis(20));

        // 1. Client sends POST with Expect: 100-continue.
        client
            .write_all(
                b"POST /upload HTTP/1.1\r\nHost: localhost\r\nExpect: 100-continue\r\nContent-Length: 20\r\n\r\n",
            )
            .await
            .expect("send headers");
        let mut buf = [0u8; 256];
        let _ = wrapped.read(&mut buf).await.expect("read headers");
        assert!(wrapped.headers_received());

        // 2. Server writes `100 Continue` split across tiny chunks (extreme
        //    permutation: byte-by-byte / split write!) and flushes.
        for chunk in [b"HTTP/1." as &[u8], b"1 100 ", b"Continue\r\n\r\n"] {
            wrapped.write_all(chunk).await.expect("write 100 chunk");
        }
        wrapped.flush().await.expect("flush 100 Continue");
        let mut interim = [0u8; 25];
        client
            .read_exact(&mut interim)
            .await
            .expect("client read 100 Continue");
        assert_eq!(&interim, b"HTTP/1.1 100 Continue\r\n\r\n");

        // 3. Sleep 150ms (> write_timeout=60ms AND > idle_timeout=120ms!) while
        //    client prepares upload. Neither keep-alive idle nor stale
        //    write_deadline may fire!
        tokio::time::sleep(Duration::from_millis(150)).await;

        // 4. Client uploads a CRLF-heavy POST body (> MAX_LEADING_CRLF_BYTES).
        //    Must NOT fail with InvalidData or TimedOut.
        let body = b"\r\n\r\n\r\n\r\n\r\n\r\nbody!!\r\n";
        client.write_all(body).await.expect("send body");
        let mut got = vec![0u8; body.len()];
        wrapped
            .read_exact(&mut got)
            .await
            .expect("100 Continue body upload must not trigger idle timeout or CRLF scan");
        assert_eq!(got, body);

        // 5. Server now writes final `200 OK` and flushes — must succeed
        //    because `100 Continue`'s flush cleared `write_deadline`!
        let final_resp = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
        wrapped
            .write_all(final_resp)
            .await
            .expect("200 OK write must succeed with fresh write_deadline");
        wrapped.flush().await.expect("200 OK flush");
        let mut got_resp = vec![0u8; final_resp.len()];
        client
            .read_exact(&mut got_resp)
            .await
            .expect("client read 200 OK");
        assert_eq!(got_resp, final_resp);

        // 6. After final `200 OK` flush, keep-alive idle MUST be armed again:
        //    a stalled Request 2 must time out.
        client.write_all(b"GET /next ").await.expect("req2 partial");
        let _ = wrapped.read(&mut buf).await.expect("read partial req2");
        let err = wrapped
            .read(&mut buf)
            .await
            .expect_err("stalled Request 2 after final 200 OK must time out");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    }

    #[tokio::test]
    async fn header_timeout_stream_multiple_1xx_and_coalesced_103_plus_200_behave_correctly() {
        use tokio::io::AsyncReadExt;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let mut client = TcpStream::connect(addr).await.expect("connect");
        let (server, _) = listener.accept().await.expect("accept");
        let permits = Arc::new(Semaphore::new(1));
        let permit = Arc::clone(&permits).acquire_owned().await.expect("permit");
        // header_timeout = 20ms => write_timeout = 60ms, idle_timeout = 120ms.
        let mut wrapped = HeaderTimeoutStream::new(server, permit, Duration::from_millis(20));

        // Request 1 headers arrive.
        client
            .write_all(b"GET /early HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .expect("req1");
        let mut buf = [0u8; 128];
        let _ = wrapped.read(&mut buf).await.expect("read req1");

        // Flush a standalone `103 Early Hints` -> must NOT arm idle.
        let early = b"HTTP/1.1 103 Early Hints\r\nLink: </app.js>; rel=preload\r\n\r\n";
        wrapped.write_all(early).await.expect("write 103");
        wrapped.flush().await.expect("flush 103");
        let mut cbuf = vec![0u8; early.len()];
        client.read_exact(&mut cbuf).await.expect("read 103");
        assert!(
            wrapped.deadline.is_none(),
            "103 Early Hints flush must not arm keep-alive idle"
        );
        assert!(
            wrapped.write_deadline.is_none(),
            "poll_flush Ready(Ok(())) must clear write_deadline"
        );

        // Coalesced `103 Early Hints` + `200 OK` in a SINGLE write buffer + flush
        // -> MUST recognize the final `200 OK` and arm keep-alive idle!
        let coalesced = b"HTTP/1.1 103 Early Hints\r\nLink: </b.css>; rel=preload\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
        wrapped.write_all(coalesced).await.expect("write coalesced");
        wrapped.flush().await.expect("flush coalesced");
        let mut cbuf2 = vec![0u8; coalesced.len()];
        client.read_exact(&mut cbuf2).await.expect("read coalesced");
        assert!(
            wrapped.deadline.is_some(),
            "coalesced 103 + 200 OK flush must arm keep-alive idle for Request 2"
        );
        assert!(
            wrapped.write_deadline.is_none(),
            "poll_flush Ready(Ok(())) must clear write_deadline after 200 OK"
        );
    }

    #[tokio::test]
    async fn header_timeout_stream_flush_clears_write_deadline_between_pipelined_responses() {
        use tokio::io::AsyncReadExt;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let mut client = TcpStream::connect(addr).await.expect("connect");
        let (server, _) = listener.accept().await.expect("accept");
        let permits = Arc::new(Semaphore::new(1));
        let permit = Arc::clone(&permits).acquire_owned().await.expect("permit");
        // header_timeout = 20ms => write_timeout = 60ms.
        let mut wrapped = HeaderTimeoutStream::new(server, permit, Duration::from_millis(20));

        // Write & flush response 1.
        let r1 = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nr1";
        wrapped.write_all(r1).await.expect("write r1");
        wrapped.flush().await.expect("flush r1");
        let mut got1 = vec![0u8; r1.len()];
        client.read_exact(&mut got1).await.expect("read r1");

        // Pause 90ms (> write_timeout=60ms) before writing response 2 (e.g.
        // pipelined response whose handler took 90ms). Because r1's flush cleared
        // `write_deadline`, r2 must succeed with a fresh write budget.
        tokio::time::sleep(Duration::from_millis(90)).await;
        let r2 = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nr2";
        wrapped
            .write_all(r2)
            .await
            .expect("write r2 must get fresh write_deadline after r1 flush");
        wrapped.flush().await.expect("flush r2");
        let mut got2 = vec![0u8; r2.len()];
        client.read_exact(&mut got2).await.expect("read r2");
        assert_eq!(got2, r2);
    }

    /// A request with no body, then a flood of empty lines where the next
    /// request should start: refused, in the same read and in a later one.
    #[tokio::test]
    async fn test_a_flood_of_empty_lines_after_a_whole_request_is_refused() {
        use tokio::io::AsyncReadExt;
        const WHOLE: &[u8] = b"GET /health HTTP/1.1\r\nhost: x\r\n\r\n";
        let flood = b"\r\n".repeat(usize::from(MAX_LEADING_CRLF_BYTES));
        for together in [true, false] {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let addr = listener.local_addr().expect("addr");
            let mut client = TcpStream::connect(addr).await.expect("connect");
            let (server, _) = listener.accept().await.expect("accept");
            let permit = Arc::new(Semaphore::new(1))
                .acquire_owned()
                .await
                .expect("permit");
            let mut wrapped = HeaderTimeoutStream::new(server, permit, Duration::from_secs(5));
            let mut buf = [0u8; 1_024];
            if together {
                client
                    .write_all(&[WHOLE, &flood].concat())
                    .await
                    .expect("send");
            } else {
                client.write_all(WHOLE).await.expect("send");
                let n = wrapped.read(&mut buf).await.expect("the whole request");
                assert_eq!(&buf[..n], WHOLE);
                client.write_all(&flood).await.expect("send");
            }
            let err = loop {
                match wrapped.read(&mut buf).await {
                    Ok(n) => assert!(n > 0, "refused before the stream ends"),
                    Err(err) => break err,
                }
            };
            assert_eq!(
                err.kind(),
                io::ErrorKind::InvalidData,
                "together={together}"
            );
        }
    }
}
