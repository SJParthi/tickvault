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

use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};

use tickvault_common::constants::{CAS_WINDOW_OPEN_SECS_OF_DAY_IST, SECONDS_PER_DAY};
use tickvault_common::market_halt::{HALT_INDICES, HaltSwitch, IndexReading};
use tickvault_common::tick_types::ParsedTick;
use tickvault_storage::ltt_correction::{
    SEGMENT_IDX_I, SEGMENT_NSE_EQ, SEGMENT_NSE_FNO, receipt_ist_secs,
};
use tickvault_trading::brutex_host::worst_fill::rupees_to_paise;

/// A trade stamped further ahead of its receipt than this is not believed.
const FUTURE_TRADE_SKEW_SECS: i64 = 5;
const SECS_PER_DAY: i64 = 86_400;
/// 18:00 IST: end of regular post-close freeze window (evening Muhurat starts at or after 18:00).
const REGULAR_POST_CLOSE_END_SOD: u32 = 64_800;

#[derive(Debug)]
struct IndexSlot {
    /// `receipt second << 32 | price bits`, 0 = never.
    price: AtomicU64,
    /// `receipt_ist_day << 32 | close bits`, 0 = never.
    close: AtomicU64,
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
                    close: AtomicU64::new(0),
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

    /// Records an index's `PreviousClose` packet (Dhan wire code 6) stamped
    /// with its receipt IST day. Respects the 15:30–18:00 IST regular post-close
    /// freeze when a close for the same IST day is already stored. O(1), no
    /// lock, no allocation.
    #[inline]
    pub fn note_previous_close(
        &self,
        security_id: u64,
        previous_close: f32,
        received_at_nanos: i64,
    ) {
        if !self.on.load(Ordering::Relaxed) || !previous_close.is_finite() || previous_close <= 0.0
        {
            return;
        }
        let Some(i) = HALT_INDICES.iter().position(|(id, _)| *id == security_id) else {
            return;
        };
        let receipt = receipt_ist_secs(received_at_nanos);
        let receipt_day = receipt.div_euclid(SECS_PER_DAY);
        let Ok(day_bits) = u32::try_from(receipt_day) else {
            return;
        };
        let recv_sod = u32::try_from(receipt.rem_euclid(SECS_PER_DAY)).unwrap_or(0);
        let frozen =
            (CAS_WINDOW_OPEN_SECS_OF_DAY_IST..REGULAR_POST_CLOSE_END_SOD).contains(&recv_sod);
        if frozen {
            let cur = self.indices[i].close.load(Ordering::Relaxed);
            if cur != 0 && (cur >> 32) == u64::from(day_bits) {
                return;
            }
        }
        let close_word = (u64::from(day_bits) << 32) | u64::from(previous_close.to_bits());
        self.indices[i].close.store(close_word, Ordering::Relaxed);
    }

    fn note_index(&self, tick: &ParsedTick, received_at_nanos: i64) {
        let Some(i) = HALT_INDICES
            .iter()
            .position(|(id, _)| *id == tick.security_id)
        else {
            return;
        };
        let receipt = receipt_ist_secs(received_at_nanos);
        let receipt_day = receipt.div_euclid(SECS_PER_DAY);
        // A packet still showing another day's trade carries that day's price
        // and the close of the day before it.
        if i64::from(tick.exchange_timestamp).div_euclid(SECS_PER_DAY) != receipt_day {
            return;
        }
        let secs = u32::try_from(receipt).unwrap_or(0);
        if tick.last_traded_price > 0.0 && tick.last_traded_price.is_finite() {
            let word = (u64::from(secs) << 32) | u64::from(tick.last_traded_price.to_bits());
            self.indices[i].price.store(word, Ordering::Relaxed);
        }
        let sod = tick.exchange_timestamp % SECONDS_PER_DAY;
        let recv_sod = u32::try_from(receipt.rem_euclid(SECS_PER_DAY)).unwrap_or(0);
        let regular_post_close = (CAS_WINDOW_OPEN_SECS_OF_DAY_IST..REGULAR_POST_CLOSE_END_SOD)
            .contains(&sod)
            || (CAS_WINDOW_OPEN_SECS_OF_DAY_IST..REGULAR_POST_CLOSE_END_SOD).contains(&recv_sod);
        let close_is_todays = if tick.received_at_nanos == received_at_nanos {
            tickvault_trading::candles::aggregator_cell::close_field_is_todays(tick)
        } else {
            let mut stamped = *tick;
            stamped.received_at_nanos = received_at_nanos;
            tickvault_trading::candles::aggregator_cell::close_field_is_todays(&stamped)
        };
        if tick.day_close > 0.0
            && tick.day_close.is_finite()
            && !regular_post_close
            && !close_is_todays
            && let Ok(day_bits) = u32::try_from(receipt_day)
        {
            let close_word = (u64::from(day_bits) << 32) | u64::from(tick.day_close.to_bits());
            self.indices[i].close.store(close_word, Ordering::Relaxed);
        }
    }

    /// Index `i` of [`HALT_INDICES`] when its price arrived in the last
    /// `max_age_secs`. The close is 0 until a packet of the same IST day
    /// carried one.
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
        let close_word = slot.close.load(Ordering::Relaxed);
        let price_day = secs.div_euclid(SECS_PER_DAY);
        let close_day = i64::try_from(close_word >> 32).unwrap_or(-1);
        let paise = |v: f32| {
            rupees_to_paise(tickvault_common::price_precision::f32_to_f64_clean(v)).unwrap_or(0)
        };
        let close_paise = if close_word != 0 && close_day == price_day {
            // APPROVED: masked to the low 32 bits.
            #[allow(clippy::cast_possible_truncation)]
            let close = f32::from_bits((close_word & 0xffff_ffff) as u32);
            paise(close)
        } else {
            0
        };
        Some(IndexReading {
            price_paise: paise(price),
            close_paise,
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

    #[test]
    fn test_wave42_market_halt_day_stamped_close_and_previous_close_forward() {
        let f = FeedInputs::new();
        // IST day 20_500 = 2026-02-17. Pick UTC receipt nanos corresponding to exact IST times.
        let ist_to_utc_ns = |day: i64, sod: i64| -> i64 {
            let ist_secs = day * SECS_PER_DAY + sod;
            let utc_secs =
                ist_secs - i64::from(tickvault_common::constants::IST_UTC_OFFSET_SECONDS);
            utc_secs * 1_000_000_000
        };
        let day1 = 20_500_i64;
        let day2 = day1 + 1;

        // Off switch ignores note_previous_close.
        let t1_1000_utc = ist_to_utc_ns(day1, 36_000);
        let t1_1000_ist = day1 * SECS_PER_DAY + 36_000;
        f.note_previous_close(13, 24_000.0, t1_1000_utc);
        assert_eq!(f.index_reading(0, t1_1000_ist, 60), None);

        f.turn_on();
        // 1) PreviousClose packet arrives for NIFTY (13) at 09:05 IST on day 1 before any LTP.
        let t1_0905_utc = ist_to_utc_ns(day1, 32_700);
        f.note_previous_close(13, 24_500.25, t1_0905_utc);
        // Unknown security id and non-finite / non-positive values are ignored.
        f.note_previous_close(999, 25_000.0, t1_0905_utc);
        f.note_previous_close(13, f32::NAN, t1_0905_utc);
        f.note_previous_close(13, 0.0, t1_0905_utc);
        f.note_previous_close(13, -10.0, t1_0905_utc);
        // Live price tick without day_close sees day-1 previous close.
        f.note_tick(
            &tick(SEGMENT_IDX_I, 13, 24_400.0, 0.0, t1_1000_ist),
            t1_1000_utc,
        );
        assert_eq!(
            f.index_reading(0, t1_1000_ist, 60),
            Some(IndexReading {
                price_paise: 2_440_000,
                close_paise: 2_450_025,
            })
        );

        // 2) Regular post-close (15:30..18:00 IST) must NOT overwrite day-1 previous close via
        //    either Full/Quote day_close or PreviousClose packet.
        //    First test a post-close packet stamped with 15:29:59 trade time received at 15:42.
        let t1_1542_utc = ist_to_utc_ns(day1, 56_520);
        let t1_152959_ist = day1 * SECS_PER_DAY + 55_799;
        let mut late_flip = tick(SEGMENT_IDX_I, 13, 24_800.0, 24_800.0, t1_152959_ist);
        late_flip.received_at_nanos = t1_1542_utc;
        f.note_tick(&late_flip, t1_1542_utc);
        //    Then a 15:45 post-close tick and PreviousClose packet.
        let t1_1545_utc = ist_to_utc_ns(day1, 56_700);
        let t1_1545_ist = day1 * SECS_PER_DAY + 56_700;
        let mut post_close_tick = tick(SEGMENT_IDX_I, 13, 24_800.0, 24_800.0, t1_1545_ist);
        post_close_tick.received_at_nanos = t1_1545_utc;
        f.note_tick(&post_close_tick, t1_1545_utc);
        f.note_previous_close(13, 24_800.0, t1_1545_utc);
        assert_eq!(
            f.index_reading(0, t1_1545_ist, 60),
            Some(IndexReading {
                price_paise: 2_480_000,
                close_paise: 2_450_025,
            }),
            "15:30-18:00 post-close packets must preserve morning previous close"
        );

        // 3) Day 2 rollover: price arrives on day 2 with day_close = 0.0 -> stale day-1 close
        //    must read as 0 until a day-2 close arrives.
        let t2_0915_utc = ist_to_utc_ns(day2, 33_300);
        let t2_0915_ist = day2 * SECS_PER_DAY + 33_300;
        f.note_tick(
            &tick(SEGMENT_IDX_I, 13, 24_900.0, 0.0, t2_0915_ist),
            t2_0915_utc,
        );
        assert_eq!(
            f.index_reading(0, t2_0915_ist, 60),
            Some(IndexReading {
                price_paise: 2_490_000,
                close_paise: 0,
            }),
            "day-1 close must not bleed into day-2 reading"
        );

        // 4) Day-2 PreviousClose packet unlocks day-2 close immediately (and SENSEX slot 1 works).
        f.note_previous_close(13, 24_800.0, t2_0915_utc);
        f.note_previous_close(51, 80_000.5, t2_0915_utc);
        f.note_tick(
            &tick(SEGMENT_IDX_I, 51, 80_100.0, 0.0, t2_0915_ist),
            t2_0915_utc,
        );
        assert_eq!(
            f.index_reading(0, t2_0915_ist, 60),
            Some(IndexReading {
                price_paise: 2_490_000,
                close_paise: 2_480_000,
            })
        );
        assert_eq!(
            f.index_reading(1, t2_0915_ist, 60),
            Some(IndexReading {
                price_paise: 8_010_000,
                close_paise: 8_000_050,
            })
        );

        // 5) After 18:00 IST (e.g. Muhurat evening session 18:15 IST), a legitimate evening tick
        //    carrying day_close != LTP (not today's post-close flip) is accepted; a post-close
        //    flip with LTP == day_close after session end is rejected by close_field_is_todays.
        let t2_1815_utc = ist_to_utc_ns(day2, 65_700);
        let t2_1815_ist = day2 * SECS_PER_DAY + 65_700;
        let mut muhurat_tick = tick(SEGMENT_IDX_I, 13, 25_100.0, 24_810.0, t2_1815_ist);
        muhurat_tick.received_at_nanos = t2_1815_utc;
        f.note_tick(&muhurat_tick, t2_1815_utc);
        assert_eq!(
            f.index_reading(0, t2_1815_ist, 60).map(|r| r.close_paise),
            Some(2_481_000)
        );
        let mut post_flip = tick(SEGMENT_IDX_I, 13, 25_200.0, 25_200.0, t2_1815_ist);
        post_flip.received_at_nanos = t2_1815_utc;
        f.note_tick(&post_flip, t2_1815_utc);
        assert_eq!(
            f.index_reading(0, t2_1815_ist, 60).map(|r| r.close_paise),
            Some(2_481_000),
            "close_field_is_todays must reject post-close LTP == day_close flip"
        );
    }

    #[test]
    fn test_note_previous_close_day_stamped() {
        let f = FeedInputs::new();
        let ist_to_utc_ns = |day: i64, sod: i64| -> i64 {
            let ist_secs = day * SECS_PER_DAY + sod;
            let utc_secs =
                ist_secs - i64::from(tickvault_common::constants::IST_UTC_OFFSET_SECONDS);
            utc_secs * 1_000_000_000
        };
        let day1 = 20_510_i64;
        let day2 = day1 + 1;
        let d1_0905_utc = ist_to_utc_ns(day1, 32_700);
        let d1_1000_utc = ist_to_utc_ns(day1, 36_000);
        let d1_1000_ist = day1 * SECS_PER_DAY + 36_000;

        // Inert until turned on.
        f.note_previous_close(13, 24_100.0, d1_0905_utc);
        f.turn_on();
        f.note_tick(
            &tick(SEGMENT_IDX_I, 13, 24_200.0, 0.0, d1_1000_ist),
            d1_1000_utc,
        );
        assert_eq!(
            f.index_reading(0, d1_1000_ist, 60).map(|r| r.close_paise),
            Some(0)
        );

        // Stores valid close stamped with receipt IST day; ignores invalid inputs.
        f.note_previous_close(13, 24_100.5, d1_0905_utc);
        f.note_previous_close(13, f32::INFINITY, d1_0905_utc);
        f.note_previous_close(13, 0.0, d1_0905_utc);
        f.note_previous_close(999, 25_000.0, d1_0905_utc);
        assert_eq!(
            f.index_reading(0, d1_1000_ist, 60).map(|r| r.close_paise),
            Some(2_410_050)
        );

        // 15:30-18:00 post-close freeze preserves the already-stored same-day close.
        let d1_1600_utc = ist_to_utc_ns(day1, 57_600);
        f.note_previous_close(13, 24_999.0, d1_1600_utc);
        assert_eq!(
            f.index_reading(0, d1_1000_ist, 60).map(|r| r.close_paise),
            Some(2_410_050)
        );

        // Next IST day accepts a fresh previous close.
        let d2_0915_utc = ist_to_utc_ns(day2, 33_300);
        let d2_0915_ist = day2 * SECS_PER_DAY + 33_300;
        f.note_tick(
            &tick(SEGMENT_IDX_I, 13, 24_300.0, 0.0, d2_0915_ist),
            d2_0915_utc,
        );
        assert_eq!(
            f.index_reading(0, d2_0915_ist, 60).map(|r| r.close_paise),
            Some(0)
        );
        f.note_previous_close(13, 24_250.0, d2_0915_utc);
        assert_eq!(
            f.index_reading(0, d2_0915_ist, 60).map(|r| r.close_paise),
            Some(2_425_000)
        );
    }
}
