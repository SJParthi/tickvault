//! Market-wide halt, live: what the frame drain hands over, and the
//! once-a-second watcher that decides (`[market_halt]`).
//!
//! ```text
//! frame drain ─ note_tick (two or three relaxed atomics) ─▶ INPUTS
//!                                                             │ once a second
//! owner: POST /api/market-halt ─▶ common SWITCH.command ─▶ watcher ─▶ SWITCH
//!                                      state file + market_halt_events ◀┘
//! SWITCH ─▶ paper chain (entries), silence redials, two silence pages
//! ```
//!
//! The rules and the state machine are `tickvault_common::market_halt`.
//! Nothing here places, blocks or changes a real order.
//!
//! # What runs per tick
//!
//! [`FeedInputs::note_tick`], called once per live index, stock or option
//! packet: one relaxed load while the watcher is off. While it is on, a trade
//! moves one atomic at most once a second per kind; only the two halting
//! indices store a price and a close. O(1), no lock, no allocation.
//!
//! The newest TRADE time is used, not the newest packet: a quote that repeats
//! an old trade during a halt carries the old time and moves nothing.

pub mod watcher;

use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};

use tickvault_common::market_halt::{HALT_INDICES, HaltSwitch, IndexReading};
use tickvault_common::tick_types::ParsedTick;
use tickvault_storage::ltt_correction::{
    SEGMENT_IDX_I, SEGMENT_NSE_EQ, SEGMENT_NSE_FNO, receipt_ist_secs,
};
use tickvault_trading::brutex_host::worst_fill::rupees_to_paise;

/// A trade stamped further ahead of its receipt than this is not believed.
const FUTURE_TRADE_SKEW_SECS: i64 = 5;
const SECS_PER_DAY: i64 = 86_400;

#[derive(Debug)]
struct IndexSlot {
    /// `receipt second << 32 | price bits`, 0 = never.
    price: AtomicU64,
    close: AtomicU32,
}

/// What the drain hands the watcher. One writer, one reader.
#[derive(Debug)]
pub struct FeedInputs {
    on: AtomicBool,
    indices: [IndexSlot; 2],
    last_stock_trade: AtomicI64,
    last_option_trade: AtomicI64,
}

/// The process-wide inputs.
pub static INPUTS: FeedInputs = FeedInputs::new();

impl Default for FeedInputs {
    fn default() -> Self {
        Self::new()
    }
}

impl FeedInputs {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            on: AtomicBool::new(false),
            indices: [const {
                IndexSlot {
                    price: AtomicU64::new(0),
                    close: AtomicU32::new(0),
                }
            }; 2],
            last_stock_trade: AtomicI64::new(0),
            last_option_trade: AtomicI64::new(0),
        }
    }

    /// Starts taking ticks (once, when the watcher starts).
    pub fn turn_on(&self) {
        self.on.store(true, Ordering::Release);
    }

    /// One live packet. See the module docs for the cost.
    #[inline]
    pub fn note_tick(&self, tick: &ParsedTick, received_at_nanos: i64) {
        if !self.on.load(Ordering::Relaxed) {
            return;
        }
        match tick.exchange_segment_code {
            SEGMENT_NSE_FNO => note_trade(&self.last_option_trade, tick, received_at_nanos),
            SEGMENT_NSE_EQ => note_trade(&self.last_stock_trade, tick, received_at_nanos),
            SEGMENT_IDX_I => self.note_index(tick, received_at_nanos),
            _ => {}
        }
    }

    fn note_index(&self, tick: &ParsedTick, received_at_nanos: i64) {
        let Some(i) = HALT_INDICES
            .iter()
            .position(|(id, _)| *id == tick.security_id)
        else {
            return;
        };
        let receipt = receipt_ist_secs(received_at_nanos);
        // A packet still showing another day's trade carries that day's price
        // and the close of the day before it.
        if i64::from(tick.exchange_timestamp).div_euclid(SECS_PER_DAY)
            != receipt.div_euclid(SECS_PER_DAY)
        {
            return;
        }
        let secs = u32::try_from(receipt).unwrap_or(0);
        if tick.last_traded_price > 0.0 && tick.last_traded_price.is_finite() {
            let word = (u64::from(secs) << 32) | u64::from(tick.last_traded_price.to_bits());
            self.indices[i].price.store(word, Ordering::Relaxed);
        }
        if tick.day_close > 0.0 && tick.day_close.is_finite() {
            self.indices[i]
                .close
                .store(tick.day_close.to_bits(), Ordering::Relaxed);
        }
    }

    /// Index `i` of [`HALT_INDICES`] when its price arrived in the last
    /// `max_age_secs`. The close is 0 until a packet carried one.
    #[must_use]
    pub fn index_reading(&self, i: usize, now: i64, max_age_secs: i64) -> Option<IndexReading> {
        let slot = self.indices.get(i)?;
        let word = slot.price.load(Ordering::Relaxed);
        let secs = i64::try_from(word >> 32).unwrap_or(0);
        if word == 0 || now.saturating_sub(secs) > max_age_secs {
            return None;
        }
        // APPROVED: masked to the low 32 bits.
        #[allow(clippy::cast_possible_truncation)]
        let price = f32::from_bits((word & 0xffff_ffff) as u32);
        let close = f32::from_bits(slot.close.load(Ordering::Relaxed));
        let paise = |v: f32| {
            rupees_to_paise(tickvault_common::price_precision::f32_to_f64_clean(v)).unwrap_or(0)
        };
        Some(IndexReading {
            price_paise: paise(price),
            close_paise: paise(close),
        })
    }

    /// The newest trade second of any NSE stock and of any NSE option.
    #[must_use]
    pub fn last_trades(&self) -> (i64, i64) {
        (
            self.last_stock_trade.load(Ordering::Relaxed),
            self.last_option_trade.load(Ordering::Relaxed),
        )
    }
}

#[inline]
fn note_trade(cell: &AtomicI64, tick: &ParsedTick, received_at_nanos: i64) {
    let t = i64::from(tick.exchange_timestamp);
    if t > cell.load(Ordering::Relaxed)
        && t <= receipt_ist_secs(received_at_nanos).saturating_add(FUTURE_TRADE_SKEW_SECS)
    {
        // One writer (the drain), so a load and a store lose nothing.
        cell.store(t, Ordering::Relaxed);
    }
}

/// Whether the silence-only feed checks stand down now (30 s scans only).
#[must_use]
pub fn silence_checks_paused() -> bool {
    tickvault_common::market_halt::SWITCH.pauses_silence_checks(now_ist_secs())
}

/// The wall clock, IST epoch seconds.
#[must_use]
pub fn now_ist_secs() -> i64 {
    crate::live_fill::wall_ist_ns().div_euclid(1_000_000_000)
}

/// The switch production code reads. Under the crate's own unit tests each
/// caller gets a private one, so no test can stop another test's entries.
#[cfg(not(test))]
#[must_use]
pub(crate) fn default_switch() -> &'static HaltSwitch {
    &tickvault_common::market_halt::SWITCH
}

/// Test build: a fresh private switch per call (leaked, a few bytes each).
#[cfg(test)]
#[must_use]
pub(crate) fn default_switch() -> &'static HaltSwitch {
    Box::leak(Box::new(HaltSwitch::new()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const RECEIPT_UTC_NS: i64 = 1_771_000_000_000_000_000;

    fn tick(segment: u8, id: u64, price: f32, close: f32, trade_secs: i64) -> ParsedTick {
        ParsedTick {
            security_id: id,
            exchange_segment_code: segment,
            last_traded_price: price,
            day_close: close,
            exchange_timestamp: u32::try_from(trade_secs).expect("fits"),
            ..ParsedTick::default()
        }
    }

    #[test]
    fn test_turn_on_note_tick_index_reading_and_last_trades() {
        let f = FeedInputs::new();
        let now = receipt_ist_secs(RECEIPT_UTC_NS);
        f.note_tick(
            &tick(SEGMENT_IDX_I, 13, 25_000.0, 26_000.0, now),
            RECEIPT_UTC_NS,
        );
        assert_eq!(f.index_reading(0, now, 60), None, "off takes nothing");
        f.turn_on();
        f.note_tick(
            &tick(SEGMENT_IDX_I, 13, 25_000.05, 0.0, now),
            RECEIPT_UTC_NS,
        );
        let r = f.index_reading(0, now, 60).expect("reading");
        assert_eq!((r.price_paise, r.close_paise), (2_500_005, 0));
        f.note_tick(
            &tick(SEGMENT_IDX_I, 13, 25_000.05, 26_000.0, now),
            RECEIPT_UTC_NS,
        );
        assert_eq!(
            f.index_reading(0, now + 60, 60).map(|r| r.close_paise),
            Some(2_600_000)
        );
        assert_eq!(f.index_reading(0, now + 61, 60), None, "stale");
        // Another index, a broken price and an unknown slot store nothing.
        f.note_tick(&tick(SEGMENT_IDX_I, 25, 50_000.0, 1.0, now), RECEIPT_UTC_NS);
        f.note_tick(&tick(SEGMENT_IDX_I, 51, f32::NAN, 1.0, now), RECEIPT_UTC_NS);
        assert_eq!(f.index_reading(1, now, 60), None);
        assert_eq!(f.index_reading(9, now, 60), None);
        // Yesterday's packet carries yesterday's price and an older close.
        f.note_tick(
            &tick(SEGMENT_IDX_I, 13, 1.0, 2.0, now - SECS_PER_DAY),
            RECEIPT_UTC_NS,
        );
        assert_eq!(
            f.index_reading(0, now, 60),
            Some(IndexReading {
                price_paise: 2_500_005,
                close_paise: 2_600_000
            })
        );
        // The id alone is not the key: stock 13 is not NIFTY.
        f.note_tick(&tick(SEGMENT_NSE_EQ, 13, 10.0, 10.0, now), RECEIPT_UTC_NS);
        assert_eq!(
            f.index_reading(0, now, 60).map(|r| r.price_paise),
            Some(2_500_005)
        );
        assert_eq!(f.last_trades(), (now, 0));
        // An older trade, and one from the future, move nothing.
        f.note_tick(
            &tick(SEGMENT_NSE_EQ, 7, 10.0, 10.0, now - 9),
            RECEIPT_UTC_NS,
        );
        f.note_tick(
            &tick(SEGMENT_NSE_FNO, 7, 10.0, 0.0, now + 6),
            RECEIPT_UTC_NS,
        );
        assert_eq!(f.last_trades(), (now, 0));
        f.note_tick(
            &tick(SEGMENT_NSE_FNO, 7, 10.0, 0.0, now - 1),
            RECEIPT_UTC_NS,
        );
        assert_eq!(f.last_trades(), (now, now - 1));
    }

    #[test]
    fn test_silence_checks_paused_now_ist_secs_and_default_switch_start_inert() {
        assert!(now_ist_secs() > 1_700_000_000);
        assert!(!silence_checks_paused());
        let s = default_switch();
        assert_eq!(s.entry_refusal(now_ist_secs(), 0, i64::MAX), None);
        assert!(!std::ptr::eq(s, default_switch()));
    }
}
