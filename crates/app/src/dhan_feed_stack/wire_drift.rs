//! What the vendor's own headers say when they disagree with our decoder
//! (2026-12-24 audit): a length stamp that is not the packet's size, and a
//! response code we do not know.
//!
//! On 24 December 2026 about 20,000 packets carried a different stamp, and no
//! log said which code or stamp. An unknown code that ended a frame's walk
//! did not say how much of the frame was left undecoded. The code itself is
//! counted and named once by `dispatcher::note_unknown_main_feed_packet`,
//! which the walk calls first; this module never counts it again.
//!
//! Single owner (the drain), O(1) per call, no allocation except inside a log
//! line; each line is bounded (once per pair, or at powers of two).

use tickvault_common::error_code::ErrorCode;
use tickvault_core::parser::MainFeedPacketMeta;
use tracing::{error, warn};

/// Distinct (code, stamp) pairs named per process. Past it only the counter
/// moves, so corrupt headers cannot flood the log.
const MISMATCH_PAIRS_NAMED: usize = 16;

/// Marks a used slot, so code 0 with stamp 0 is not read as a free one.
const PAIR_SET: u32 = 1 << 24;

/// The drain's record of vendor header drift.
pub(super) struct WireDrift {
    pairs: [u32; MISMATCH_PAIRS_NAMED],
    abandoned_frames: u64,
}

impl WireDrift {
    pub(super) fn new() -> Self {
        Self {
            pairs: [0; MISMATCH_PAIRS_NAMED],
            abandoned_frames: 0,
        }
    }

    /// Names a (code, stamp) pair the first time it disagrees with the size
    /// we decode on. The packet is still decoded on our size. Returns whether
    /// it logged. O(`MISMATCH_PAIRS_NAMED`), only on a mismatched packet.
    pub(super) fn note_length_mismatch(&mut self, meta: &MainFeedPacketMeta) -> bool {
        let stamped_len = meta.stamped_len.unwrap_or(0);
        let pair = PAIR_SET | (u32::from(meta.response_code) << 16) | u32::from(stamped_len);
        for slot in &mut self.pairs {
            if *slot == pair {
                return false;
            }
            if *slot == 0 {
                *slot = pair;
                warn!(
                    source = "packet_length_stamp",
                    response_code = meta.response_code,
                    stamped_len,
                    decoded_len = meta.packet_len,
                    "Dhan live feed: a packet's own length stamp is not the size we decode it \
                     on. Decoded on our size as before, nothing dropped; logged once per code \
                     and stamp"
                );
                return true;
            }
        }
        false
    }

    /// Reports an unknown-code packet that ended a frame's walk:
    /// everything behind it was not decoded. `rest` starts at that packet.
    /// Logged at powers of two. Returns whether it logged. O(1).
    pub(super) fn note_abandoned(&mut self, rest: &[u8], offset: usize) -> bool {
        self.abandoned_frames = self.abandoned_frames.saturating_add(1);
        if !self.abandoned_frames.is_power_of_two() {
            return false;
        }
        let byte = |at: usize| rest.get(at).copied().unwrap_or(0);
        error!(
            code = ErrorCode::WsGapConnectionState.code_str(),
            source = "unknown_code_frame_cut",
            response_code = byte(0),
            stamped_len = u16::from_le_bytes([byte(1), byte(2)]),
            offset,
            abandoned_bytes = rest.len(),
            frames_abandoned = self.abandoned_frames,
            "Dhan live feed: a packet with a response code we do not know ended a frame's \
             decode, so the prices stacked behind it were not read. The raw frame is kept in \
             the write-ahead log; the decoder needs the new code"
        );
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(code: u8, stamp: u16) -> MainFeedPacketMeta {
        MainFeedPacketMeta {
            packet_len: 12,
            response_code: code,
            stamped_len: Some(stamp),
            swapped_header: false,
        }
    }

    /// Regression, 2026-12-24: about 20,000 mismatched stamps in one session
    /// and nothing said which code or stamp. Each pair is named once.
    #[test]
    fn test_regression_note_length_mismatch_names_each_code_and_stamp_once() {
        let mut drift = WireDrift::new();
        assert!(drift.note_length_mismatch(&meta(5, 11)));
        assert!(!drift.note_length_mismatch(&meta(5, 11)), "named already");
        assert!(drift.note_length_mismatch(&meta(5, 0)), "another stamp");
        assert!(drift.note_length_mismatch(&meta(6, 11)), "another code");
        assert!(
            drift.note_length_mismatch(&meta(0, 0)),
            "zero is a pair too"
        );
        assert!(!drift.note_length_mismatch(&meta(0, 0)));
    }

    #[test]
    fn test_note_length_mismatch_is_bounded_by_the_table() {
        let mut drift = WireDrift::new();
        let named = (0..1_000_u16)
            .filter(|stamp| drift.note_length_mismatch(&meta(5, *stamp)))
            .count();
        assert_eq!(named, MISMATCH_PAIRS_NAMED);
    }

    /// Regression, 2026-12-24: an unknown code that made the walk give up the
    /// rest of a frame wrote no line. Logged at powers of two; a short or
    /// empty remainder never panics.
    #[test]
    fn test_regression_note_abandoned_logs_at_powers_of_two() {
        let mut drift = WireDrift::new();
        let logged: Vec<u64> = (1..=9_u64)
            .filter(|_| drift.note_abandoned(&[0xFE, 24, 0, 1], 16))
            .collect();
        assert_eq!(logged, vec![1, 2, 4, 8]);
        drift.note_abandoned(&[], 0);
        drift.note_abandoned(&[0xFE], 0);
        assert_eq!(drift.abandoned_frames, 11);
    }
}
