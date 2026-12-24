//! What Dhan says on a feed socket besides market data, for the log
//! (2026-12-24): a WebSocket Close frame, a text message, the body of a
//! refused upgrade. Each was dropped or logged below the production level, so
//! a login rejection and a network fault read the same.
//!
//! Dhan's own disconnect codes (800 to 814) come as a binary packet and are
//! typed elsewhere; nothing here feeds the reconnect classification.

use tickvault_common::error_code::ErrorCode;
use tickvault_common::sanitize::capture_rest_error_body;
use tokio_tungstenite::tungstenite::Error as WsError;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tracing::{info, warn};

use super::DhanEndpointType;

/// Peer text made fit for a log line: credentials redacted, control
/// characters stripped, length bounded. Cold: allocates.
fn peer_text(raw: &str) -> String {
    capture_rest_error_body(raw)
}

/// Logs the peer's Close frame. Its code (1000 to 4999) is not a Dhan
/// disconnect code. Once per connection.
#[cold]
#[inline(never)]
pub(super) fn note_close_frame(endpoint: DhanEndpointType, frame: Option<&CloseFrame>) {
    warn!(
        code = ErrorCode::WsGapConnectionState.code_str(),
        source = "peer_close_frame",
        endpoint = endpoint.as_str(),
        close_code = frame.map_or(0, |f| u16::from(f.code)),
        reason = %frame.map_or_else(String::new, |f| peer_text(f.reason.as_str())),
        "Dhan closed this feed socket with a WebSocket close frame"
    );
}

/// Logs a stream that ended with no Close frame and no error.
#[cold]
#[inline(never)]
pub(super) fn note_stream_end(endpoint: DhanEndpointType) {
    warn!(
        code = ErrorCode::WsGapConnectionState.code_str(),
        source = "peer_stream_end",
        endpoint = endpoint.as_str(),
        "the Dhan feed stream ended with no close frame"
    );
}

/// Text messages seen on one connection.
#[derive(Debug, Default)]
pub(super) struct TextMessages {
    seen: u64,
}

impl TextMessages {
    pub(super) const fn new() -> Self {
        Self { seen: 0 }
    }

    /// Whether the next text message is logged: the first of a connection,
    /// then powers of two. O(1).
    const fn due(&mut self) -> bool {
        self.seen = self.seen.saturating_add(1);
        self.seen.is_power_of_two()
    }

    /// Logs a text message Dhan sent on a binary feed.
    #[cold]
    #[inline(never)]
    pub(super) fn note(&mut self, endpoint: DhanEndpointType, text: &str) {
        if self.due() {
            info!(
                code = ErrorCode::WsGapConnectionState.code_str(),
                source = "peer_text",
                endpoint = endpoint.as_str(),
                seen = self.seen,
                text = %peer_text(text),
                "Dhan sent a text message on a feed socket"
            );
        }
    }
}

/// The body Dhan sent with a refused upgrade (HTTP 400, 429 ...), or empty.
/// The library's own error text carries only the status.
#[cold]
#[inline(never)]
pub(super) fn refused_upgrade_body(err: &WsError) -> String {
    let body = match err {
        WsError::Http(response) => response.body().as_deref(),
        _ => None,
    };
    body.map_or_else(String::new, |raw| peer_text(&String::from_utf8_lossy(raw)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_tungstenite::tungstenite::http::Response;

    // Shaped like a token, not one.
    const JWT: &str = concat!("ey", "JhbGciOiJIUzUxMiJ9.fixture.fixture");

    #[test]
    fn peer_text_keeps_the_words_and_never_a_token() {
        let raw = format!("policy: bad login\n wss://feed.example/x?token={JWT}&clientId=11");
        let out = peer_text(&raw);
        assert!(out.contains("policy: bad login"), "{out}");
        assert!(!out.contains(JWT) && !out.contains("clientId=11"), "{out}");
        assert!(!out.contains('\n'), "one line: {out}");
        assert!(peer_text(&"x".repeat(100_000)).chars().count() < 2_000);
    }

    #[test]
    fn text_messages_are_logged_first_then_at_powers_of_two() {
        let mut texts = TextMessages::new();
        let due: Vec<u64> = (1..=20).filter(|_| texts.due()).collect();
        assert_eq!(due, vec![1, 2, 4, 8, 16]);
    }

    #[test]
    fn test_regression_refused_upgrade_body_is_read() {
        let refused = |body: Option<Vec<u8>>| {
            let mut response = Response::new(body);
            *response.status_mut() = tokio_tungstenite::tungstenite::http::StatusCode::BAD_REQUEST;
            WsError::Http(Box::new(response))
        };
        assert_eq!(
            refused_upgrade_body(&refused(Some(b"Invalid client".to_vec()))),
            "Invalid client"
        );
        assert_eq!(refused_upgrade_body(&refused(None)), "");
        assert_eq!(refused_upgrade_body(&WsError::ConnectionClosed), "");
    }

    /// The read path hands every one of these to this module; at `debug!` a
    /// close left no trace in production, which runs at `info`.
    #[test]
    fn test_regression_the_read_path_reports_what_the_peer_said() {
        let src = include_str!("../connection.rs");
        let prod = src.split("#[cfg(test)]\nmod ").next().unwrap_or(src);
        for call in [
            "peer_words::note_close_frame(endpoint, frame.as_ref());",
            "peer_words::note_stream_end(endpoint);",
            "self.texts.note(endpoint, text);",
            "peer_words::refused_upgrade_body(&err)",
        ] {
            assert_eq!(prod.matches(call).count(), 1, "{call}");
        }
    }
}
