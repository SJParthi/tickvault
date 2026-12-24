//! How long after a candle ended the database took it (audit 2026-12-24).
//!
//! Counted in the candle saver after a clean flush, never on the tick path:
//! each candle of the batch falls in one of five fixed boxes of
//! `tv_candle_save_delay_total{within}`. Local `/metrics` only; the operator
//! console's speed page reads it. Nothing is written to the candle row.
//!
//! # Honest limits
//!
//! * A quiet contract's candle is closed by the clock about four minutes after
//!   it ended (the late-price margin), so the `5m` box is normal for it.
//! * A candle saved again after a late price counts again, at its new delay.
//! * A candle closed early at the end of the day (its bucket ends after the
//!   close) reads as no delay.
//! * Only live saves count. A candle put back from the disk tier does not.
//!
//! O(candles in the batch), five compares each, no allocation after the first
//! call.

use std::sync::OnceLock;

use tickvault_common::constants::IST_UTC_OFFSET_SECONDS_I64;
use tickvault_trading::candles::BufferedSeal;

/// Counter: candles the database took, by how long after their end.
pub const CANDLE_SAVE_DELAY_COUNTER: &str = "tv_candle_save_delay_total";

/// The `within` label of each box, shortest first.
pub const CANDLE_SAVE_DELAY_BOXES: [&str; 5] = ["5s", "1m", "5m", "1h", "over_1h"];

/// Upper edge of every box but the last, in seconds.
const BOX_EDGES_SECS: [i64; 4] = [5, 60, 300, 3_600];
const _: () = assert!(BOX_EDGES_SECS.len() + 1 == CANDLE_SAVE_DELAY_BOXES.len());

type Boxes = [u64; CANDLE_SAVE_DELAY_BOXES.len()];

fn counters() -> &'static [metrics::Counter; CANDLE_SAVE_DELAY_BOXES.len()] {
    static COUNTERS: OnceLock<[metrics::Counter; CANDLE_SAVE_DELAY_BOXES.len()]> = OnceLock::new();
    COUNTERS.get_or_init(|| {
        CANDLE_SAVE_DELAY_BOXES
            .map(|within| metrics::counter!(CANDLE_SAVE_DELAY_COUNTER, "within" => within))
    })
}

/// Puts every box on `/metrics` at zero. Called once when the saver starts.
// FINANCIAL-TEST-EXEMPT: registers its series at 0; no price or quantity.
pub fn register_candle_save_delay() {
    for counter in counters() {
        counter.increment(0);
    }
}

/// How many of `saved` fall in each box at `now_unix_secs` (UTC). Pure.
fn save_delay_boxes(saved: &[BufferedSeal], now_unix_secs: i64) -> Boxes {
    let now_ist = now_unix_secs.saturating_add(IST_UTC_OFFSET_SECONDS_I64);
    let mut boxes = Boxes::default();
    for seal in saved {
        let end = seal.tf.bucket_end(seal.state.bucket_start_ist_secs);
        let delay = now_ist.saturating_sub(i64::from(end));
        let index = BOX_EDGES_SECS
            .iter()
            .position(|edge| delay <= *edge)
            .unwrap_or(BOX_EDGES_SECS.len());
        if let Some(count) = boxes.get_mut(index) {
            *count = count.saturating_add(1);
        }
    }
    boxes
}

/// Counts one batch the database has just accepted.
// FINANCIAL-TEST-EXEMPT: a delay in seconds, no price; the bounds test below covers it.
pub fn record_candle_save_delay(saved: &[BufferedSeal], now_unix_secs: i64) {
    let boxes = save_delay_boxes(saved, now_unix_secs);
    for (counter, count) in counters().iter().zip(boxes) {
        if count > 0 {
            counter.increment(count);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tickvault_common::feed::Feed;
    use tickvault_trading::candles::{LiveCandleState, TfIndex};

    fn minute_candle(bucket_start_ist_secs: u32) -> BufferedSeal {
        let mut state = LiveCandleState::empty();
        state.bucket_start_ist_secs = bucket_start_ist_secs;
        BufferedSeal::new(13, 0, TfIndex::M1, state, Feed::Dhan)
    }

    #[test]
    fn save_delay_boxes_use_the_candle_end_and_inclusive_edges() {
        const START: u32 = 1_798_110_000;
        let end_utc = i64::from(START) + 60 - IST_UTC_OFFSET_SECONDS_I64;
        for (delay, index) in [
            (-30, 0),
            (0, 0),
            (5, 0),
            (6, 1),
            (60, 1),
            (61, 2),
            (300, 2),
            (301, 3),
            (3_600, 3),
            (3_601, 4),
        ] {
            let mut want = Boxes::default();
            want[index] = 2;
            assert_eq!(
                save_delay_boxes(&[minute_candle(START); 2], end_utc + delay),
                want,
                "{delay} s after the candle ended"
            );
        }
        assert_eq!(save_delay_boxes(&[], end_utc), Boxes::default());
    }

    /// The saver counts a batch only after the database took it, and puts the
    /// boxes on `/metrics` when it starts.
    #[test]
    fn test_record_candle_save_delay_and_register_candle_save_delay_are_wired() {
        register_candle_save_delay();
        record_candle_save_delay(&[minute_candle(1_798_110_000)], 1_798_110_100);
        let task = include_str!("seal_writer_task.rs");
        let clean = task
            .find("pipeline.note_clean_flush();")
            .expect("the clean-flush arm");
        let call = task
            .find("candle_save_delay::record_candle_save_delay(")
            .expect("the saver counts the batch");
        let failed = task[clean..]
            .find("Err(flush_err) =>")
            .map(|at| clean + at)
            .expect("the failed-flush arm");
        assert!(clean < call && call < failed);
        assert!(include_str!("seal_writer_loop.rs").contains("register_candle_save_delay();"));
    }
}
