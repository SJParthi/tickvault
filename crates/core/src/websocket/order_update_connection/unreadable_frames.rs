//! Order-update frames the read loop cannot turn into an order event: what is
//! counted, and which ones are logged with their text (2026-12-24).
//!
//! Production wires no write-ahead log on this socket, so the log line is the
//! only copy of a frame the parser refused.

use std::sync::atomic::{AtomicU64, Ordering};

use tickvault_common::error_code::ErrorCode;
use tokio_tungstenite::tungstenite::{Error as WsError, Message, Utf8Bytes};
use tracing::error;

/// The counter for frames that never became an order event.
const FRAMES_DROPPED_METRIC: &str = "tv_order_update_frames_dropped_total";

/// Unreadable frames of one kind logged in full per process, one line each.
/// Orders are 1 to 100 a day, so a normal day loses no text; past it only
/// powers of two are logged, so a frame storm cannot flood the sink.
const UNREADABLE_FRAMES_LOGGED_IN_FULL: u64 = 100;

/// Whether the `seen`-th (1-based) unreadable frame of its kind is logged
/// with its text. Pure, O(1).
pub(super) const fn excerpt_due(seen: u64) -> bool {
    seen <= UNREADABLE_FRAMES_LOGGED_IN_FULL || seen.is_power_of_two()
}

/// Binary frames that were not text, process-wide. Read only to throttle.
static BINARY_NOT_TEXT_FRAMES: AtomicU64 = AtomicU64::new(0);

/// Hands a binary frame holding UTF-8 text to the text arm; every other
/// message passes through untouched. Dhan documents JSON text here, but an
/// event sent as a binary frame used to be ignored with no count, while still
/// marking the socket alive. A binary frame that is not text is counted as a
/// dropped frame. The UTF-8 check is O(frame bytes); the bytes are not copied.
pub(super) fn binary_as_text(message: Message) -> Message {
    let Message::Binary(payload) = message else {
        return message;
    };
    let frame_bytes = payload.len();
    match Utf8Bytes::try_from(payload) {
        Ok(text) => Message::Text(text),
        Err(_not_utf8) => {
            metrics::counter!(FRAMES_DROPPED_METRIC, "reason" => "binary").increment(1);
            let seen = BINARY_NOT_TEXT_FRAMES
                .fetch_add(1, Ordering::Relaxed)
                .saturating_add(1);
            if excerpt_due(seen) {
                error!(
                    code = ErrorCode::OrderEvt02DecodedHollow.code_str(),
                    stage = "binary_not_text",
                    frame_bytes,
                    seen,
                    "order update DROPPED: a binary frame that is not text arrived on the \
                     order-update socket, which Dhan documents as JSON"
                );
            }
            Message::Binary(bytes::Bytes::new())
        }
    }
}

/// Counts a read error that is the library refusing a frame past this
/// socket's size cap: that frame is lost, and the parser's own size check
/// never sees it because the socket's cap is the smaller one. Any other read
/// error is only a disconnect. Ends the connection either way, so at most one
/// line per connection.
pub(super) fn note_oversize_read_error(err: &WsError) {
    let WsError::Capacity(refusal) = err else {
        return;
    };
    metrics::counter!(FRAMES_DROPPED_METRIC, "reason" => "too_large").increment(1);
    error!(
        code = ErrorCode::OrderEvt02DecodedHollow.code_str(),
        stage = "frame_too_large",
        %refusal,
        "order update DROPPED: a frame past the socket's size cap was refused and the \
         connection ends - an order event may have been lost"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::metric_totals::MetricTotals;
    use tokio_tungstenite::tungstenite::error::{CapacityError, ProtocolError};

    #[test]
    fn test_excerpt_due_logs_the_first_hundred_then_powers_of_two() {
        assert!((1..=UNREADABLE_FRAMES_LOGGED_IN_FULL).all(excerpt_due));
        assert!(!excerpt_due(UNREADABLE_FRAMES_LOGGED_IN_FULL + 1));
        assert!(excerpt_due(128));
        assert!(!excerpt_due(129));
        assert!(excerpt_due(1 << 40));
    }

    /// An order event sent as a binary frame used to be ignored uncounted.
    #[test]
    fn test_regression_binary_as_text_reads_json_and_counts_the_rest() {
        let json = r#"{"Data":{"OrderNo":"1"},"Type":"order_alert"}"#;
        let totals = MetricTotals::default();
        metrics::with_local_recorder(&totals, || {
            let text = binary_as_text(Message::Binary(json.as_bytes().to_vec().into()));
            assert_eq!(text, Message::text(json));
            // Everything else is handed back as it came.
            assert_eq!(binary_as_text(Message::text("x")), Message::text("x"));
            let ping = Message::Ping(vec![0xff_u8].into());
            assert_eq!(binary_as_text(ping.clone()), ping);
            // Not text: counted, and nothing for the text arm.
            let refused = binary_as_text(Message::Binary(vec![0xff_u8, 0xfe].into()));
            assert!(!refused.is_text());
        });
        assert_eq!(
            totals.counter("tv_order_update_frames_dropped_total{reason=binary}"),
            Some(1)
        );
    }

    /// The `too_large` count could never move: the socket refuses at 64 KiB
    /// what the parser would only refuse at 256 KiB.
    #[test]
    fn test_regression_note_oversize_read_error_counts_only_a_capacity_refusal() {
        let totals = MetricTotals::default();
        metrics::with_local_recorder(&totals, || {
            note_oversize_read_error(&WsError::Capacity(CapacityError::MessageTooLong {
                size: 70_000,
                max_size: 65_536,
            }));
            note_oversize_read_error(&WsError::Protocol(
                ProtocolError::ResetWithoutClosingHandshake,
            ));
            note_oversize_read_error(&WsError::ConnectionClosed);
        });
        assert_eq!(
            totals.counter("tv_order_update_frames_dropped_total{reason=too_large}"),
            Some(1)
        );
    }
}
