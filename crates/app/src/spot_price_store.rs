//! Today's spot price per instrument, held in RAM, read without a database.
//!
//! ## Why this exists (measured, 2026-09-08)
//!
//! Locating at-the-money needs one number per underlying: what the stock is
//! trading at right now. Until this store, the contract selector obtained it
//! by asking QuestDB — `SELECT security_id, segment, ltp FROM ticks ...
//! LATEST ON ts PARTITION BY security_id, segment`.
//!
//! On 2026-09-08 that cost thirty minutes of the trading day:
//!
//! | IST | ingest ticks / 5 min | `priced_underlyings` | `stock_options` |
//! |---|---:|---:|---:|
//! | 09:15 (open) | 103,887 | 0 | 0 |
//! | 09:30 | 106,124 | 0 | 0 |
//! | 09:44 | 102,902 | 118 (indices only) | 0 |
//! | **09:45** | 104,801 | **861** | **20,224** |
//!
//! Ticks were arriving at full rate from the opening bell. The join saw
//! nothing for half an hour, because a row that QuestDB has ACCEPTED is not
//! queryable until it has been APPLIED, and `tv_questdb_wal_apply_lag_max`
//! read 11,503 at 09:00 and 27,089 by 09:55 — still climbing. The process
//! held every price it needed in memory the entire time.
//!
//! Cost of the wait: 20,224 stock-option contracts and every stock-option
//! depth socket, unsubscribed through the most volatile half hour of the
//! session. The lag grows, so the wait grows with it.
//!
//! This store removes the database from that path. The drain writes the
//! price it has just decoded; the attach task reads it. Nothing in between.
//!
//! ## What one slot holds, and why it is ONE atomic
//!
//! Each instrument owns a single `AtomicU64` packing the exchange's last
//! trade time (upper 32 bits, epoch seconds) and the raw `f32` bits of the
//! last traded price (lower 32 bits). One word, so a reader can never observe
//! a price from one tick beside a time from another — the torn-pair hazard
//! two separate atomics would carry — and so the write is one CAS rather than
//! a lock.
//!
//! ### Last EXCHANGE time wins, not last ARRIVAL
//!
//! ⚠ The first draft of this file (same day) stored last-arrival-wins, and a
//! hostile review of it found the defect within hours. The write-ahead log's
//! catch-up drain refolds DEFERRED segments through the same frame walk
//! while the live socket keeps delivering, so an old frame can be folded
//! AFTER a newer one; and Dhan itself sends a dormant instrument's snapshot
//! carrying whatever trade time it last printed at. Under last-arrival-wins
//! either of those overwrote a fresh price with an older one — and because
//! the contract selector lets RAM WIN over the database on every overlap, the
//! older price then centred that stock's entire option ladder. The database
//! path never had this problem: it is `LATEST ON ts`, ordered by the exchange
//! clock. This store now is too. A tick whose trade time is OLDER than the
//! one held is refused as [`RecordOutcome::OlderThanHeld`]; an equal time
//! (two ticks inside one second) takes the later arrival, which is the
//! later trade.
//!
//! ### The trading-day gate
//!
//! The database query bounds itself to `ts >= today`, and its own test says
//! why: an unbounded `LATEST ON` "returns yesterday's close and prices
//! at-the-money against it silently". Dhan sends the LAST TRADE TIME, so an
//! instrument that has not traded today arrives with yesterday's — measured
//! mean ~5 hours old, max 34 days (the aggregator's `stale_trading_day` gate
//! records the figures). RAM applies the SAME bound: a trade time from before
//! today's IST midnight is refused as [`RecordOutcome::StaleTradingDay`] and
//! never lands. The two sources therefore disagree only on freshness, never
//! on which day they describe — which is the whole point of overlaying them.
//!
//! The day is recomputed by [`SpotPriceStore::reset_daily`], which the drain
//! calls at its own IST-midnight rollover beside the leaderboard and
//! previous-close resets. Before the first reset the floor is the IST day of
//! construction.
//!
//! ## Why the raw `f32` bits and not paise
//!
//! The drain already widens the same `last_traded_price` for persistence
//! (`tick_persistence`); widening it again here, on every spot tick, would
//! be a second ryu round-trip on the hot path. The bits are stored as
//! decoded and the conversion — the house `f32_to_f64_clean` widener followed
//! by [`rupees_to_paise`] — runs on the READ side, which is ~870 probes a
//! minute against ~100,000 writes per five minutes. The conversion function
//! is shared with the database parser so the two sources can never drift by
//! a rounding step.
//!
//! ## Why `papaya` here, when `PrevCloseStore` next door is a plain `HashMap`
//!
//! That store is single-owner — it lives on the drain's state and is reached
//! through `&mut self`, so a concurrent map would buy lock-free reads nobody
//! makes and pay epoch-reclamation for them. This one has TWO parties by
//! construction: the drain writes it on the tick path, and the contract and
//! depth attach tasks read it from their own tasks, minutes later. That is
//! precisely the case `papaya` is for, and the reason the aggregator's header
//! gives for REJECTING it is the reason to accept it here.
//!
//! ## Ordering
//!
//! `Relaxed` everywhere. The only invariant is that a reader observes SOME
//! (time, price) pair this instrument actually printed — never a torn or
//! invented one, which the single aligned 64-bit word guarantees on its own.
//! There is no second location whose visibility must be ordered against this
//! one. (Every `record` already pays a `papaya` pin — a thread-local lookup
//! plus a light barrier — so `Relaxed` is correct here for the reason above,
//! not as a saving; the first draft claimed the saving and a review corrected
//! it.)
//!
//! ## Nothing on the tick path touches the metrics registry
//!
//! The refusal counters are plain atomics on this struct, folded into the
//! registry by [`SpotPriceStore::publish_metrics`], which the frame drain's
//! 30-second arm calls all session (until 2026-12-24 only `snapshot_prices`
//! did, so the counters froze once the contract attach finished at about
//! 09:16). `metrics::counter!` on a per-tick arm is the `record_ws_lag`
//! class this repository has already removed once, and the refused population
//! is not small: every exact-`0.0` pre-open sentinel print lands on the
//! `RejectedValue` arm.
//!
//! ## Complexity
//!
//! `record` is **O(1) average** — one hash probe on the I-P1-11 composite key
//! plus one CAS, with a bounded retry only when a concurrent writer moved the
//! same slot (in production there is exactly one writer, the drain, so the
//! CAS succeeds first time). Zero allocation for an already-tracked
//! instrument, which is every tick after the first. `latest_paise` is one
//! probe plus one load plus the conversion. `snapshot_prices` is
//! **O(tracked)** and says so: it runs on the contract attach path (once per
//! retry) and on the depth re-fit (**once a minute, all session** — the first
//! draft said "at most once per retry" and was stale on arrival), never on
//! the tick path. *(⚠ 2026-10-02: the depth steering loop no longer calls it
//! per minute; the depth path now snapshots once per attach attempt, like the
//! contract path.)* Space is O(instruments), hard-bounded by the cap below.
//!
//! The map hashes with `ahash` rather than SipHash (audit plan PR10): it is
//! faster on a short integer key, still draws a random key per process, and
//! `record` probes this map on every spot tick.

use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

use papaya::HashMap as PapayaHashMap;
use tickvault_common::constants::{IST_UTC_OFFSET_SECONDS_I64, SECONDS_PER_DAY};
use tickvault_common::price_precision::f32_to_f64_clean;
use tickvault_common::types::ExchangeSegment;

/// The I-P1-11 composite identity. `security_id` ALONE is not unique — Dhan
/// reuses one numeric id across segments, so keying on the bare id would let
/// an index's price answer a stock's query and place that stock's entire
/// option ladder around the wrong number.
pub type SpotPriceKey = (u64, ExchangeSegment);

/// Hard ceiling on tracked instruments. 25,000 deliberately matches
/// `PrevCloseStore::MAX_TRACKED_INSTRUMENTS`, `DayOhlcTracker` and
/// `TickGapTracker`, so one figure covers every per-instrument map on the
/// same universe and there is no second number to keep in step.
pub const MAX_TRACKED_INSTRUMENTS: usize = 25_000;

/// Counter for a NEW instrument refused at the cap.
pub const REFUSED_COUNTER: &str = "tv_spot_price_store_refused_total";

/// Counter for a price refused because it could not locate at-the-money.
pub const REJECTED_VALUE_COUNTER: &str = "tv_spot_price_store_rejected_value_total";

/// Counter for a tick refused because its exchange trade time is from before
/// today's IST midnight — a dormant instrument's stale snapshot.
pub const STALE_DAY_COUNTER: &str = "tv_spot_price_store_stale_day_total";

/// Counter for a tick refused because a NEWER exchange trade time was already
/// held — a replayed or re-ordered frame arriving after a fresher one.
pub const OLDER_THAN_HELD_COUNTER: &str = "tv_spot_price_store_older_than_held_total";

/// Counter for a tick refused because its exchange trade time is from AFTER
/// today's IST day — a vendor clock fault or a garbage timestamp.
///
/// Added 2026-09-08 (identity sweep row 29). Before this gate the store
/// refused yesterday and accepted ANY later second, so one tick stamped
/// tomorrow pinned its slot: every real tick that followed read as
/// `OlderThanHeld`, and the counter that moved counted the VICTIMS, never the
/// cause. Refusing the future-dated tick is what keeps that counter honest.
pub const FUTURE_DAY_COUNTER: &str = "tv_spot_price_store_future_day_total";

/// Counter for a tick whose exchange trade time was LATER TODAY than this
/// machine's receipt of it, and whose held time was therefore capped at the
/// receipt.
///
/// Added 2026-10-01 (reality check). The day gate above stops a tick stamped
/// TOMORROW; it did nothing for one stamped 15:00 arriving at 10:00. That
/// tick was stored with 15:00, and the later-time-wins rule then refused every
/// honest tick for that instrument as `OlderThanHeld` until 15:00 — five hours
/// of a frozen price that the depth and contract selectors kept using. The
/// price is still taken (the exchange did print it), but its time is held at
/// `receipt + FUTURE_TRADE_TIME_SKEW_SECS`, so the next honest tick wins
/// within that skew. Not a loss: nothing is dropped, so the name does not end
/// in a loss suffix.
pub const FUTURE_TIME_CAPPED_COUNTER: &str = "tv_spot_price_store_future_time_capped_total";

/// How far ahead of this machine's receipt clock a trade time may be before
/// it is capped. The exchange stamps whole seconds and this box's clock is
/// chrony-disciplined (BOOT-03), so an honest tick is at most a second or two
/// ahead; 5 s is the same skew the candle fold allows a first live receipt.
/// The cap also bounds the worst case: a wrongly-stamped tick can now hold an
/// instrument's price for at most this long, never for hours.
pub const FUTURE_TRADE_TIME_SKEW_SECS: i64 = 5;

/// Gauge: how many instruments the store currently prices.
///
/// The number that separates "the RAM path is warming up" from "the RAM path
/// is not being fed", which no other signal distinguishes — both render as an
/// empty contract universe.
pub const TRACKED_GAUGE: &str = "tv_spot_price_store_tracked";

/// What `record` did with the offered tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordOutcome {
    /// Stored — a new instrument, or a fresher trade for a tracked one.
    Stored,
    /// Not finite or not positive. Refused before it could place a ladder.
    RejectedValue,
    /// The exchange trade time is from before today's IST midnight. The
    /// database path bounds itself to today for the same reason; RAM must
    /// not be the source that silently centres a ladder on yesterday.
    StaleTradingDay,
    /// A tick whose trade time is OLDER than the one already held. Replayed
    /// and re-ordered frames land here; the fresher price is kept.
    OlderThanHeld,
    /// The exchange trade time is from AFTER today's IST day. Never stored:
    /// stored, it would out-rank every honest tick for the rest of the day.
    FutureTradingDay,
    /// The map is at its ceiling and this instrument is not already in it.
    RefusedAtCapacity,
}

/// Converts a rupee price to paise, or says it cannot.
///
/// Shared by the RAM path and the QuestDB path deliberately. Two conversions
/// that must agree and are written twice is a drift waiting to happen: the
/// fallback would place ladders one rounding step away from the primary, and
/// the difference would appear as an off-by-one strike that no log explains.
///
/// Returns `None` for a price that cannot locate at-the-money: non-finite,
/// non-positive (a price of zero would put the window at the bottom of every
/// ladder), or beyond exact integer range in an `f64`.
#[must_use]
pub fn rupees_to_paise(rupees: f64) -> Option<i64> {
    if !rupees.is_finite() || rupees <= 0.0 {
        return None;
    }
    let paise = (rupees * 100.0).round();
    // The guard above is on RUPEES; this one is on PAISE, and they are not the
    // same test. Any price in (0, 0.005) rounds to ZERO paise — a sub-subnormal
    // f32, or a mis-framed packet whose bytes happen to decode small — and a
    // zero is not a small price, it is the ABSENCE of one.
    //
    // The overlay does `prices.extend(ram)`, so a zero here would OVERWRITE a
    // good database price and the underlying's entire ladder would disappear
    // into `underlyings_without_spot`. Both consumers guard `spot <= 0`, so
    // the failure is a silent absence rather than a wrong strike — the
    // harmless direction, and still not one to hand them.
    if paise <= 0.0 {
        return None;
    }
    // 2^53 - 1: past this an f64 no longer represents consecutive integers,
    // so the rounded value is not the price any more.
    if paise > 9_007_199_254_740_991.0 {
        return None;
    }
    #[allow(clippy::cast_possible_truncation)]
    // APPROVED: bounded above by the line before and below by the `<= 0.0`
    // guard — a whole number well inside i64.
    Some(paise as i64)
}

/// The latest exchange trade time (in the units Dhan stamps: IST epoch
/// seconds) an honest tick received at `received_at_nanos` (UTC nanos) can
/// carry: the receipt in IST epoch seconds plus [`FUTURE_TRADE_TIME_SKEW_SECS`].
///
/// `None` when there is no receipt (`<= 0`, the replay-of-an-old-frame
/// sentinel the candle fold also stands down on). Pure so the arithmetic is a
/// unit test.
#[must_use]
pub const fn trade_time_ceiling_secs(received_at_nanos: i64) -> Option<u32> {
    if received_at_nanos <= 0 {
        return None;
    }
    let ceiling = (received_at_nanos / 1_000_000_000)
        .saturating_add(IST_UTC_OFFSET_SECONDS_I64)
        .saturating_add(FUTURE_TRADE_TIME_SKEW_SECS);
    if ceiling > u32::MAX as i64 {
        // APPROVED: the `u32::MAX as i64` widening is lossless; a ceiling past
        // the wire field's range can never be exceeded, so there is no cap.
        return None;
    }
    // Bounded to `0..=u32::MAX` by the guard above and the positive receipt;
    // `TryFrom` is not const-stable.
    // APPROVED: lossless narrowing, range checked above.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let narrowed = ceiling as u32;
    Some(narrowed)
}

/// The IST day number of an exchange trade time (IST epoch seconds, matching
/// `trade_time_ceiling_secs` and `ltt_correction`).
///
/// Since `exchange_secs` is already shifted into IST epoch seconds (as Dhan
/// stamps / `ltt_correction` normalizes), floor-divide directly by a day so
/// 00:00:00–23:59:59 IST all map to the same day number as `ist_day_now()`.
#[must_use]
pub const fn ist_day_of(exchange_secs: u32) -> i64 {
    // APPROVED: `From` is not const-stable; a u32 -> i64 widening is lossless
    // by construction, and the test fixtures need this at compile time.
    (exchange_secs as i64).div_euclid(SECONDS_PER_DAY_I64)
}

// APPROVED: the same lossless widening, hoisted once so the two day-number
// helpers cannot disagree about the divisor.
const SECONDS_PER_DAY_I64: i64 = SECONDS_PER_DAY as i64;
const NANOS_PER_SEC_I64: i64 = 1_000_000_000;

/// Today's IST day number, from the wall clock.
fn ist_day_now() -> i64 {
    chrono::Utc::now()
        .timestamp()
        .saturating_add(IST_UTC_OFFSET_SECONDS_I64)
        .div_euclid(i64::from(SECONDS_PER_DAY))
}

/// Packs (exchange seconds, price bits) into the one word a slot holds.
#[inline]
const fn pack(exchange_secs: u32, price_bits: u32) -> u64 {
    ((exchange_secs as u64) << 32) | (price_bits as u64)
}

/// The exchange seconds half of a packed slot.
#[inline]
const fn packed_secs(word: u64) -> u32 {
    #[allow(clippy::cast_possible_truncation)]
    // APPROVED: the shift leaves exactly the upper 32 bits.
    let secs = (word >> 32) as u32;
    secs
}

/// The price half of a packed slot, as the `f32` the wire carried.
#[inline]
fn packed_price(word: u64) -> f32 {
    #[allow(clippy::cast_possible_truncation)]
    // APPROVED: the mask leaves exactly the lower 32 bits.
    let bits = (word & 0xFFFF_FFFF) as u32;
    f32::from_bits(bits)
}

/// Latest traded price per instrument for today.
///
/// Written by the drain on the tick path, read by the attach tasks. Both go
/// through `&self`; there is no lock on either side.
#[derive(Debug)]
pub struct SpotPriceStore {
    /// `(exchange_secs << 32) | f32 bits` per instrument — see the header.
    prices: PapayaHashMap<SpotPriceKey, AtomicU64, ahash::RandomState>,
    /// The IST day a trade time must belong to. Ticks from an earlier day are
    /// refused. Set at construction, advanced by [`Self::reset_daily`].
    trading_day: AtomicI64,
    /// Refusal tallies, folded into the metrics registry off the tick path.
    rejected_value: AtomicU64,
    stale_day: AtomicU64,
    older_than_held: AtomicU64,
    future_day: AtomicU64,
    future_time_capped: AtomicU64,
    refused_capacity: AtomicU64,
}

impl Default for SpotPriceStore {
    fn default() -> Self {
        Self::new()
    }
}

impl SpotPriceStore {
    /// An empty store whose trading day is today (IST), pre-sized to
    /// [`tickvault_common::constants::MAX_DAILY_UNIVERSE_SIZE`] (PR10) so
    /// mid-session universe growth never triggers a concurrent map rehash on
    /// the frame drain. The hard bound remains the explicit cap check in
    /// [`Self::record`].
    #[must_use]
    pub fn new() -> Self {
        Self::for_trading_day(ist_day_now())
    }

    /// An empty store gated to the given IST trading-day number.
    ///
    /// Used by the Choice B live drain (`trading_session_day_number_now()`, so a
    /// `00:00..00:02:59 D+1` winter restart still admits Day `D` ticks until
    /// `07:30 IST`) and by tests feeding ticks on a fixed historical day.
    #[must_use]
    pub fn for_trading_day(ist_day: i64) -> Self {
        Self {
            prices: PapayaHashMap::with_capacity_and_hasher(
                tickvault_common::constants::MAX_DAILY_UNIVERSE_SIZE,
                ahash::RandomState::new(),
            ),
            trading_day: AtomicI64::new(ist_day),
            rejected_value: AtomicU64::new(0),
            stale_day: AtomicU64::new(0),
            older_than_held: AtomicU64::new(0),
            future_day: AtomicU64::new(0),
            future_time_capped: AtomicU64::new(0),
            refused_capacity: AtomicU64::new(0),
        }
    }

    /// Smallest positive rupee price that still rounds to at least 1 paisa
    /// (`>= 0.005` rupees). Below this, `price_to_paise` returns `None`, so
    /// accepting the tick would degrade an existing valid slot's `latest_paise()`
    /// to `None`.
    pub const MIN_RECORDABLE_PRICE_RUPEES: f32 = 0.005_f32;

    /// Largest rupee price whose `* 100.0` paise conversion fits exact IEEE-754
    /// `f64` integer range (`<= 2^53 - 1` paise, i.e. `90_071_992_547_409.0`
    /// rupees; the next `f32` ULP exceeds `MAX_SAFE_PAISE` and degrades
    /// `latest_paise()` to `None`).
    pub const MAX_RECORDABLE_PRICE_RUPEES: f32 = 90_071_992_547_409.0_f32;

    /// The IST day number ticks must belong to.
    #[must_use]
    pub fn trading_day(&self) -> i64 {
        self.trading_day.load(Ordering::Acquire)
    }

    /// Records the tick's last traded price, or says why it would not.
    ///
    /// `exchange_secs` is the exchange's last-trade time in epoch seconds —
    /// `ParsedTick::exchange_timestamp` as decoded, never the receipt clock.
    /// `received_at_nanos` is this machine's receipt of the frame
    /// (`ParsedTick::received_at_nanos`, UTC nanos; `<= 0` means "no receipt",
    /// and then no cap applies). A trade time more than
    /// [`FUTURE_TRADE_TIME_SKEW_SECS`] ahead of the receipt is held at that
    /// ceiling — see [`FUTURE_TIME_CAPPED_COUNTER`].
    /// O(1) average, and allocation-free for an already-tracked instrument.
    pub fn record(
        &self,
        security_id: u64,
        segment: ExchangeSegment,
        last_price: f32,
        exchange_secs: u32,
        received_at_nanos: i64,
    ) -> RecordOutcome {
        // Cheap f32 compares first, before the day arithmetic or the probe.
        // `is_finite()` FIRST: it refuses NaN and both infinities, which is
        // what lets the range checks after it be ordinary comparisons — NaN
        // never reaches them. Refusing sub-half-paisa (< 0.005) and oversized
        // (> 90_071_992_547_409.0) ticks BEFORE writing ensures a corrupt tick
        // can never overwrite a valid slot and degrade `latest_paise()` to None.
        if !last_price.is_finite()
            || !(Self::MIN_RECORDABLE_PRICE_RUPEES..=Self::MAX_RECORDABLE_PRICE_RUPEES)
                .contains(&last_price)
        {
            self.rejected_value.fetch_add(1, Ordering::Relaxed);
            return RecordOutcome::RejectedValue;
        }
        // Compare against `[day_start, day_end)` directly instead of dividing
        // `exchange_secs` by `SECONDS_PER_DAY` on every tick.
        let trading_day = self.trading_day.load(Ordering::Acquire);
        let day_start = trading_day.saturating_mul(SECONDS_PER_DAY_I64);
        let day_end = day_start.saturating_add(SECONDS_PER_DAY_I64);
        let exch = i64::from(exchange_secs);
        if exch < day_start {
            self.stale_day.fetch_add(1, Ordering::Relaxed);
            return RecordOutcome::StaleTradingDay;
        }
        // The symmetric gate. Without it a single tick stamped tomorrow (a
        // vendor clock fault, a garbage timestamp) would be STORED, and the
        // later-time-wins rule below would then refuse every honest tick for
        // the rest of the session as `OlderThanHeld` — counting the victims
        // and never the cause.
        if exch >= day_end {
            self.future_day.fetch_add(1, Ordering::Relaxed);
            return RecordOutcome::FutureTradingDay;
        }
        // The same hazard INSIDE today (2026-10-01): a trade time hours ahead
        // of the receipt would out-rank every honest tick until the clock
        // caught up. Held at the receipt ceiling instead; every comparison
        // below uses the capped time, so the next honest tick wins within the
        // skew. Comparing in nanoseconds avoids a 64-bit division on the common
        // uncapped hot path (`exch <= u32::MAX`, so the product fits in `i64`);
        // only the cold capped branch calls `trade_time_ceiling_secs`.
        let exchange_secs = if received_at_nanos > 0 {
            let min_receipt_nanos =
                (exch - IST_UTC_OFFSET_SECONDS_I64 - FUTURE_TRADE_TIME_SKEW_SECS)
                    * NANOS_PER_SEC_I64;
            if received_at_nanos < min_receipt_nanos {
                match trade_time_ceiling_secs(received_at_nanos) {
                    Some(ceiling) if i64::from(ceiling) < day_start => {
                        // Close the midnight cap bypass: a frame received on an
                        // earlier IST day (past the skew window) cannot cap a
                        // today-stamped trade back across midnight into
                        // yesterday and store a stale-day timestamp.
                        self.stale_day.fetch_add(1, Ordering::Relaxed);
                        return RecordOutcome::StaleTradingDay;
                    }
                    Some(ceiling) => {
                        self.future_time_capped.fetch_add(1, Ordering::Relaxed);
                        ceiling
                    }
                    None => exchange_secs,
                }
            } else {
                exchange_secs
            }
        } else {
            exchange_secs
        };
        let word = pack(exchange_secs, last_price.to_bits());
        let pinned = self.prices.pin();
        let key = (security_id, segment);
        if let Some(slot) = pinned.get(&key) {
            let mut held = slot.load(Ordering::Relaxed);
            loop {
                if packed_secs(held) > exchange_secs {
                    self.older_than_held.fetch_add(1, Ordering::Relaxed);
                    return RecordOutcome::OlderThanHeld;
                }
                // Read-first repeat-word skip: when both exchange second and
                // raw `f32` price bits already match, avoid an atomic CAS and
                // its exclusive cache-line transition.
                if held == word {
                    return RecordOutcome::Stored;
                }
                match slot.compare_exchange_weak(held, word, Ordering::Relaxed, Ordering::Relaxed) {
                    Ok(_) => return RecordOutcome::Stored,
                    // Another writer moved the slot between our load and our
                    // CAS. Re-read and re-judge against what it wrote; in
                    // production there is exactly one writer, so this arm is
                    // a spurious-failure retry and nothing more.
                    Err(now) => held = now,
                }
            }
        }
        // First price for this instrument. Two threads racing on the SAME new
        // key can both miss this `get` and both insert, so an older price can
        // land after a newer one. It self-heals on that instrument's next
        // tick, which at the observed ~100,000 ticks per five minutes is
        // immediate — and the alternative, a CAS loop on the INSERT, buys
        // sub-second accuracy for a value the attach loop reads every 15 s.
        //
        // The cap check also races — two threads can both observe
        // `len < MAX` and both insert — so the true ceiling is
        // `MAX + (concurrent inserters - 1)`. That is deliberate and is the
        // same trade `DayOhlcTracker` records: making it exact needs a lock
        // on the tick path to tighten a bound that is already an arbitrary
        // round number, and the overshoot is bounded by thread count —
        // single digits against 25,000.
        if pinned.len() >= MAX_TRACKED_INSTRUMENTS {
            let n = self
                .refused_capacity
                .fetch_add(1, Ordering::Relaxed)
                .saturating_add(1);
            // Throttled to powers of two, the `TickGapTracker` /
            // `DayOhlcTracker` discipline. Unthrottled, a widened segment
            // filter or a garbage id stream would put a synchronous
            // formatting call on the drain for every one of ~100,000 ticks
            // per five minutes — the flood this line exists to warn about,
            // caused by the warning.
            //
            // CODED, and the code is not decoration: every CloudWatch metric
            // filter that can page an operator matches on `$.code`, so an
            // uncoded `error!` here would reach the log sink and nothing
            // else. WS-GAP-03 is what the rest of the contract-universe path
            // already carries for its own failures, and the `source` field is
            // what makes this one findable among them.
            //
            // Deliberately NOT alarmed: a new alarm is ~$0.10/mo against a
            // September forecast of $142.24 and an automatic
            // STOP_EC2_INSTANCES line at $135.00, so it needs an operator
            // lever rather than a cost note.
            if n.is_power_of_two() {
                tracing::error!(
                    code = tickvault_common::error_code::ErrorCode::WsGapConnectionState.code_str(),
                    source = "spot_price_store_full",
                    security_id,
                    ?segment,
                    tracked = pinned.len(),
                    max = MAX_TRACKED_INSTRUMENTS,
                    refused_so_far = n,
                    "spot price store is FULL — refusing a new instrument. Its option ladder \
                     cannot be centred and will be absent from the contract universe. \
                     Already-tracked instruments are unaffected. Logged at powers of two."
                );
            }
            return RecordOutcome::RefusedAtCapacity;
        }
        pinned.insert(key, AtomicU64::new(word));
        RecordOutcome::Stored
    }

    /// The latest price for one instrument, in paise.
    ///
    /// `None` means no price has been observed today — which is not the same
    /// as zero and must never be rendered as one.
    #[must_use]
    pub fn latest_paise(&self, security_id: u64, segment: ExchangeSegment) -> Option<i64> {
        let word = self
            .prices
            .pin()
            .get(&(security_id, segment))?
            .load(Ordering::Relaxed);
        rupees_to_paise(f32_to_f64_clean(packed_price(word)))
    }

    /// The exchange trade time (epoch seconds) of the price held for one
    /// instrument, or `None` if none is held.
    #[must_use]
    pub fn latest_exchange_secs(&self, security_id: u64, segment: ExchangeSegment) -> Option<u32> {
        Some(packed_secs(
            self.prices
                .pin()
                .get(&(security_id, segment))?
                .load(Ordering::Relaxed),
        ))
    }

    /// The latest `(price_paise, exchange_secs)` pair for one instrument,
    /// decoded from a single atomic word load so callers never observe a torn
    /// price/timestamp pair across a concurrent `record` or daily reset.
    ///
    /// Returns `None` when no recordable price is held today.
    #[must_use]
    pub fn latest_paise_and_secs(
        &self,
        security_id: u64,
        segment: ExchangeSegment,
    ) -> Option<(i64, u32)> {
        let word = self
            .prices
            .pin()
            .get(&(security_id, segment))?
            .load(Ordering::Relaxed);
        let paise = rupees_to_paise(f32_to_f64_clean(packed_price(word)))?;
        Some((paise, packed_secs(word)))
    }

    /// Every price the store holds, in the `(security_id, segment_code)` shape
    /// the contract selector's join already consumes.
    ///
    /// O(tracked), and named `snapshot` rather than `get` because of it. This
    /// is the ONE place a caller pays for the whole map. It runs on the
    /// contract and depth attach paths, once per retry — never on
    /// the tick path — and the alternative, handing out the map and letting
    /// the join probe it per symbol, would hold a `papaya` pin across the
    /// caller's whole join, which is a worse trade for a set of ~870.
    ///
    /// Also publishes the store's metrics, so a figure read during the attach
    /// is current; the drain's 30-second arm publishes them the rest of the day.
    #[must_use]
    pub fn snapshot_prices(&self) -> std::collections::HashMap<(u64, u8), i64> {
        self.publish_metrics();
        let pinned = self.prices.pin();
        let mut out = std::collections::HashMap::with_capacity(pinned.len());
        for ((security_id, segment), slot) in pinned.iter() {
            let word = slot.load(Ordering::Relaxed);
            // A held price that no longer converts — impossible by
            // construction, since `record` refused everything non-positive —
            // is skipped rather than rendered as zero, for the reason the
            // header gives: zero is the absence of a price.
            if let Some(paise) = rupees_to_paise(f32_to_f64_clean(packed_price(word))) {
                out.insert((*security_id, segment.binary_code()), paise);
            }
        }
        out
    }

    /// Folds the tick-path tallies into the metrics registry.
    ///
    /// Counters are published as ABSOLUTE values via `absolute`, so a reader
    /// that calls this more often than the tallies move re-states the same
    /// number rather than double-counting.
    pub fn publish_metrics(&self) {
        let m = spot_price_metrics();
        #[allow(clippy::cast_precision_loss)]
        // APPROVED: bounded by MAX_TRACKED_INSTRUMENTS (25,000), far inside
        // exact f64 integer range.
        m.tracked.set(self.tracked() as f64);
        m.rejected_value
            .absolute(self.rejected_value.load(Ordering::Relaxed));
        m.stale_day.absolute(self.stale_day.load(Ordering::Relaxed));
        m.older_than_held
            .absolute(self.older_than_held.load(Ordering::Relaxed));
        m.future_day
            .absolute(self.future_day.load(Ordering::Relaxed));
        m.future_time_capped
            .absolute(self.future_time_capped.load(Ordering::Relaxed));
        m.refused
            .absolute(self.refused_capacity.load(Ordering::Relaxed));
    }

    /// Ticks refused because their exchange trade time was from a LATER IST
    /// day than the one this store is gated to.
    #[must_use]
    pub fn future_day_refusals(&self) -> u64 {
        self.future_day.load(Ordering::Relaxed)
    }

    /// Ticks whose trade time was held at the receipt ceiling because it was
    /// later today than this machine received it.
    #[must_use]
    pub fn future_time_capped(&self) -> u64 {
        self.future_time_capped.load(Ordering::Relaxed)
    }

    /// Refusals so far, as `(rejected_value, stale_day, older_than_held,
    /// refused_capacity)`. For tests and the periodic drain log line.
    #[must_use]
    pub fn refusals(&self) -> (u64, u64, u64, u64) {
        (
            self.rejected_value.load(Ordering::Relaxed),
            self.stale_day.load(Ordering::Relaxed),
            self.older_than_held.load(Ordering::Relaxed),
            self.refused_capacity.load(Ordering::Relaxed),
        )
    }

    /// Number of instruments currently priced.
    #[must_use]
    pub fn tracked(&self) -> usize {
        self.prices.pin().len()
    }

    /// True iff no price has been observed.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.tracked() == 0
    }

    /// Clears every price and moves the day gate to today for the next
    /// session.
    ///
    /// Yesterday's close is not today's spot: carrying one across the daily
    /// boundary would centre a ladder on a stale number while every counter
    /// read normal, which is worse than having no price at all. The gate
    /// moves in the same call so a tick from the day just ended — which the
    /// old gate admitted — is refused from here on.
    pub fn reset_daily(&self) {
        self.reset_for_trading_day(ist_day_now());
    }

    /// [`Self::reset_daily`] with an explicit day, for tests.
    pub fn reset_for_trading_day(&self, ist_day: i64) {
        // Advance the day gate FIRST with Release ordering so concurrent
        // `record()` calls (Acquire load) immediately refuse yesterday's ticks
        // instead of racing back into the map between `clear()` and the day
        // store and leaving stale-day prices behind.
        self.trading_day.store(ist_day, Ordering::Release);
        self.prices.pin().clear();
    }
}

/// Pre-resolved handles for [`SpotPriceStore::publish_metrics`] so
/// `SCHED_FIFO` `tv-feed-drain` performs zero global metrics registry lookups
/// on its 30 s arm (Wave 49).
struct SpotPriceMetrics {
    tracked: metrics::Gauge,
    rejected_value: metrics::Counter,
    stale_day: metrics::Counter,
    older_than_held: metrics::Counter,
    future_day: metrics::Counter,
    future_time_capped: metrics::Counter,
    refused: metrics::Counter,
}

impl SpotPriceMetrics {
    fn resolve() -> Self {
        Self {
            tracked: metrics::gauge!(TRACKED_GAUGE),
            rejected_value: metrics::counter!(REJECTED_VALUE_COUNTER),
            stale_day: metrics::counter!(STALE_DAY_COUNTER),
            older_than_held: metrics::counter!(OLDER_THAN_HELD_COUNTER),
            future_day: metrics::counter!(FUTURE_DAY_COUNTER),
            future_time_capped: metrics::counter!(FUTURE_TIME_CAPPED_COUNTER),
            refused: metrics::counter!(REFUSED_COUNTER),
        }
    }
}

#[cfg(not(test))]
fn spot_price_metrics() -> &'static SpotPriceMetrics {
    static HANDLES: std::sync::OnceLock<SpotPriceMetrics> = std::sync::OnceLock::new();
    HANDLES.get_or_init(SpotPriceMetrics::resolve)
}

#[cfg(test)]
fn spot_price_metrics() -> SpotPriceMetrics {
    SpotPriceMetrics::resolve()
}

#[cfg(test)]
mod tests {
    use super::*;

    const NSE_EQ: ExchangeSegment = ExchangeSegment::NseEquity;
    const IDX: ExchangeSegment = ExchangeSegment::IdxI;

    /// The spot store and the candle fold judge the same shape (a trade time
    /// ahead of our receipt). This store holds such a stamp at its ceiling;
    /// the fold REFUSES the candle past its own margin. So the fold's margin
    /// must be at least this one: a tick this store takes unchanged is never
    /// refused a candle.
    #[test]
    fn test_future_skew_never_exceeds_the_candle_fold() {
        assert!(
            FUTURE_TRADE_TIME_SKEW_SECS
                <= tickvault_trading::candles::multi_tf_aggregator::FOLD_FUTURE_TRADE_TIME_SKEW_SECS
        );
    }

    /// 2026-08-14 10:00:00 UTC — a fixed in-session trade time.
    const T0: u32 = 1_755_165_600;
    const DAY: i64 = ist_day_of(T0);

    const _: () = assert!(DAY == 20_314, "2026-08-14 IST");

    fn store() -> SpotPriceStore {
        SpotPriceStore::for_trading_day(DAY)
    }

    #[test]
    fn record_stores_a_price_that_reads_back_in_paise() {
        let s = store();
        assert_eq!(
            s.record(2885, NSE_EQ, 1234.55, T0, 0),
            RecordOutcome::Stored
        );
        assert_eq!(s.latest_paise(2885, NSE_EQ), Some(123_455));
        assert_eq!(s.latest_exchange_secs(2885, NSE_EQ), Some(T0));
    }

    #[test]
    fn a_later_trade_replaces_an_earlier_one_without_adding_a_second_entry() {
        let s = store();
        s.record(2885, NSE_EQ, 1234.55, T0, 0);
        s.record(2885, NSE_EQ, 1240.00, T0 + 1, 0);
        assert_eq!(
            s.latest_paise(2885, NSE_EQ),
            Some(124_000),
            "the store holds the LATEST trade; a stale one centres the ladder wrong"
        );
        assert_eq!(s.tracked(), 1, "an update must not add a second entry");
    }

    /// THE defect the first draft carried. The WAL catch-up drain refolds
    /// deferred segments through the same frame walk while the live socket
    /// keeps delivering, so an OLD frame can arrive AFTER a newer one — and
    /// RAM wins over the database on every overlap.
    #[test]
    fn latest_exchange_secs_keeps_the_fresher_trade_when_an_older_frame_replays() {
        let s = store();
        assert_eq!(
            s.record(2885, NSE_EQ, 1240.00, T0 + 60, 0),
            RecordOutcome::Stored
        );
        assert_eq!(
            s.record(2885, NSE_EQ, 1234.55, T0, 0),
            RecordOutcome::OlderThanHeld,
            "a replayed frame from a minute ago must not replace the live price"
        );
        assert_eq!(s.latest_paise(2885, NSE_EQ), Some(124_000));
        assert_eq!(s.refusals().2, 1);
    }

    #[test]
    fn two_trades_in_the_same_second_take_the_later_arrival() {
        let s = store();
        s.record(2885, NSE_EQ, 1234.55, T0, 0);
        assert_eq!(
            s.record(2885, NSE_EQ, 1234.60, T0, 0),
            RecordOutcome::Stored
        );
        assert_eq!(
            s.latest_paise(2885, NSE_EQ),
            Some(123_460),
            "equal exchange seconds: the later arrival is the later trade"
        );
    }

    /// The database path bounds itself to today; RAM must too, or an
    /// instrument that has not traded today centres its ladder on yesterday.
    #[test]
    fn a_trade_time_from_before_today_is_refused_not_stored() {
        let s = store();
        let yesterday = T0 - SECONDS_PER_DAY;
        assert_eq!(
            s.record(2885, NSE_EQ, 1234.55, yesterday, 0),
            RecordOutcome::StaleTradingDay
        );
        assert_eq!(s.latest_paise(2885, NSE_EQ), None);
        assert!(s.is_empty(), "a refused tick must not create a slot");
        assert_eq!(s.refusals().1, 1);
    }

    /// Identity sweep row 29 (2026-09-08): before the future-day gate, one tick
    /// stamped tomorrow was STORED and then out-ranked every honest tick for
    /// the rest of the session — `older_than_held` counted the victims.
    #[test]
    fn future_day_refusals_count_a_trade_stamped_tomorrow_and_the_slot_is_not_pinned() {
        let s = store();
        assert_eq!(
            s.record(2885, NSE_EQ, 1234.55, T0, 0),
            RecordOutcome::Stored
        );
        let tomorrow = T0 + SECONDS_PER_DAY;
        assert_eq!(
            s.record(2885, NSE_EQ, 9999.99, tomorrow, 0),
            RecordOutcome::FutureTradingDay,
            "a tick from a later IST day must never be stored"
        );
        assert_eq!(
            s.latest_paise(2885, NSE_EQ),
            Some(123_455),
            "the honest price survives the garbage stamp"
        );
        assert_eq!(
            s.record(2885, NSE_EQ, 1234.60, T0 + 1, 0),
            RecordOutcome::Stored,
            "the NEXT honest tick still lands — the slot was never pinned"
        );
        assert_eq!(s.future_day_refusals(), 1);
        assert_eq!(
            s.refusals().2,
            0,
            "nothing was counted as older-than-held — the cause is counted, not the victims"
        );
        // A brand-new instrument whose FIRST tick is future-dated gets no slot.
        assert_eq!(
            s.record(11_536, NSE_EQ, 100.0, tomorrow, 0),
            RecordOutcome::FutureTradingDay
        );
        assert_eq!(s.latest_paise(11_536, NSE_EQ), None);
        assert_eq!(s.future_day_refusals(), 2);
    }

    /// The receipt (UTC nanos) at which an honest tick carries trade time `t`
    /// (Dhan stamps IST epoch seconds).
    fn receipt_for(t: u32) -> i64 {
        (i64::from(t) - IST_UTC_OFFSET_SECONDS_I64) * 1_000_000_000
    }

    /// 2026-10-01 reality check: a tick stamped LATER TODAY than its receipt
    /// (15:00 arriving at 10:00) was stored with its own time, and every
    /// honest tick after it was refused as `OlderThanHeld` until 15:00 — a
    /// price frozen for five hours. Its time is now held at the receipt
    /// ceiling, so the freeze lasts at most the skew.
    #[test]
    fn a_trade_stamped_hours_ahead_of_its_receipt_cannot_freeze_the_price() {
        let s = store();
        let five_hours = 5 * 3_600;
        assert_eq!(
            s.record(2885, NSE_EQ, 1300.00, T0 + five_hours, receipt_for(T0)),
            RecordOutcome::Stored,
            "the price is taken; only its time is capped"
        );
        assert_eq!(s.future_time_capped(), 1);
        let skew = u32::try_from(FUTURE_TRADE_TIME_SKEW_SECS).unwrap_or(5);
        assert_eq!(
            s.latest_exchange_secs(2885, NSE_EQ),
            Some(T0 + skew),
            "held at receipt + skew, never at the 5-hour stamp"
        );
        let next = T0 + skew + 1;
        assert_eq!(
            s.record(2885, NSE_EQ, 1234.60, next, receipt_for(next)),
            RecordOutcome::Stored,
            "the next honest tick past the skew wins at once, not at 15:00"
        );
        assert_eq!(s.latest_paise(2885, NSE_EQ), Some(123_460));
        assert_eq!(
            s.refusals().2,
            0,
            "no honest tick was refused as older-than-held"
        );
        assert_eq!(s.future_time_capped(), 1, "the honest tick was not capped");
    }

    #[test]
    fn a_trade_inside_the_skew_or_with_no_receipt_is_not_capped() {
        let s = store();
        let skew = u32::try_from(FUTURE_TRADE_TIME_SKEW_SECS).unwrap_or(5);
        assert_eq!(
            s.record(1, NSE_EQ, 100.0, T0 + skew, receipt_for(T0)),
            RecordOutcome::Stored
        );
        assert_eq!(s.latest_exchange_secs(1, NSE_EQ), Some(T0 + skew));
        // No receipt (a replayed pre-receipt frame): nothing to judge against.
        assert_eq!(
            s.record(2, NSE_EQ, 100.0, T0 + 3_600, 0),
            RecordOutcome::Stored
        );
        assert_eq!(s.latest_exchange_secs(2, NSE_EQ), Some(T0 + 3_600));
        assert_eq!(s.future_time_capped(), 0);
    }

    #[test]
    fn trade_time_ceiling_is_the_receipt_in_ist_seconds_plus_the_skew() {
        assert_eq!(trade_time_ceiling_secs(0), None);
        assert_eq!(trade_time_ceiling_secs(-1), None);
        let skew = u32::try_from(FUTURE_TRADE_TIME_SKEW_SECS).unwrap_or(5);
        assert_eq!(trade_time_ceiling_secs(receipt_for(T0)), Some(T0 + skew));
        // Sub-second receipt floors to the whole second.
        assert_eq!(
            trade_time_ceiling_secs(receipt_for(T0) + 999_999_999),
            Some(T0 + skew)
        );
        // A ceiling past the u32 wire range can never be exceeded: no cap.
        assert_eq!(trade_time_ceiling_secs(i64::MAX), None);
    }

    #[test]
    fn for_trading_day_admits_the_first_second_of_today_and_refuses_the_last_of_yesterday() {
        // IST midnight of DAY, as IST epoch seconds (matching Dhan LTT / ltt_correction).
        let midnight_ist = u32::try_from(DAY * i64::from(SECONDS_PER_DAY)).unwrap_or(0);
        let s = store();
        assert_eq!(
            s.record(1, NSE_EQ, 100.0, midnight_ist - 1, 0),
            RecordOutcome::StaleTradingDay,
            "23:59:59 IST yesterday"
        );
        assert_eq!(
            s.record(1, NSE_EQ, 100.0, midnight_ist, 0),
            RecordOutcome::Stored,
            "00:00:00 IST today"
        );
        let muhurat_ist = midnight_ist + 19 * 3_600 + 15 * 60;
        assert_eq!(
            s.record(2, NSE_EQ, 250.0, muhurat_ist, receipt_for(muhurat_ist)),
            RecordOutcome::Stored,
            "19:15:00 IST Muhurat trade must be accepted on DAY"
        );
        assert_eq!(
            s.record(3, NSE_EQ, 250.0, muhurat_ist - SECONDS_PER_DAY, 0),
            RecordOutcome::StaleTradingDay,
            "19:15:00 IST yesterday must be rejected as stale"
        );
    }

    #[test]
    fn the_same_numeric_id_in_two_segments_is_two_instruments() {
        // I-P1-11. Dhan reuses one numeric id across segments; sharing a slot
        // would let an index's level price a stock's entire option ladder.
        let s = store();
        s.record(27, IDX, 26_000.0, T0, 0);
        s.record(27, NSE_EQ, 415.25, T0, 0);
        assert_eq!(s.latest_paise(27, IDX), Some(2_600_000));
        assert_eq!(s.latest_paise(27, NSE_EQ), Some(41_525));
        assert_eq!(s.tracked(), 2);
    }

    #[test]
    fn latest_paise_is_absent_not_zero_for_an_instrument_that_has_not_traded() {
        let s = store();
        assert_eq!(
            s.latest_paise(2885, NSE_EQ),
            None,
            "zero would place at-the-money at the bottom of the ladder; absent \
             must stay absent"
        );
    }

    #[test]
    fn record_refuses_a_price_that_cannot_centre_a_ladder() {
        let s = store();
        for bad in [0.0_f32, -1.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert_eq!(
                s.record(2885, NSE_EQ, bad, T0, 0),
                RecordOutcome::RejectedValue,
                "{bad} must not reach the ladder"
            );
        }
        assert!(s.is_empty(), "a refused price must not create a slot");
        assert_eq!(s.refusals().0, 5);
    }

    /// A price too small to be ONE PAISE is an absence, not a small price —
    /// and the overlay lets RAM overwrite a good database price. The `f32`
    /// is admitted by `record` (it is positive and finite) and refused on the
    /// READ side by the shared conversion, so it can never reach a ladder.
    #[test]
    fn a_price_too_small_to_be_one_paise_never_reaches_a_reader() {
        let s = store();
        s.record(1, NSE_EQ, 0.004, T0, 0);
        assert_eq!(s.latest_paise(1, NSE_EQ), None);
        assert!(
            s.snapshot_prices().is_empty(),
            "the snapshot must skip it rather than render zero"
        );
        // The smallest value that IS a paise still lands, so the guard has not
        // quietly become a floor on real prices. 0.005 rounds to 1.
        s.record(2, NSE_EQ, 0.005, T0, 0);
        assert_eq!(s.latest_paise(2, NSE_EQ), Some(1));
    }

    #[test]
    fn rupees_to_paise_is_the_same_conversion_the_database_path_uses() {
        // The anti-drift test. If these ever disagree the fallback centres
        // ladders one rounding step from the primary, and the difference shows
        // up as an off-by-one strike that no log explains.
        for rupees in [1234.55, 0.05, 99_999.994, 99_999.995, 1.0, 0.004, 1e17] {
            let ram = rupees_to_paise(rupees);
            let database = {
                if !rupees.is_finite() || rupees <= 0.0 {
                    None
                } else {
                    let paise = (rupees * 100.0).round();
                    if paise <= 0.0 || paise > 9_007_199_254_740_991.0 {
                        None
                    } else {
                        #[allow(clippy::cast_possible_truncation)]
                        // APPROVED: mirrors parse_spot_prices exactly; this
                        // test exists to prove they agree.
                        Some(paise as i64)
                    }
                }
            };
            assert_eq!(ram, database, "conversions diverged at {rupees}");
        }
    }

    #[test]
    fn the_read_side_widens_through_the_house_cleaner_not_a_plain_cast() {
        // STORAGE-GAP-02: `f64::from(10.20_f32)` is 10.19999980926514, which
        // rounds to 1020 paise either way — so the fixture is a price where
        // the naive widening lands on the wrong side of a half-paise. Found by
        // exhaustive search over every 2-decimal price up to 2 lakh: 131072.1
        // (an MRF-class share price) widens naively to 131072.09375 →
        // 13107209 paise, while the shortest-decimal cleaner gives 13107210.
        let s = store();
        s.record(1, NSE_EQ, 131_072.1, T0, 0);
        assert_eq!(
            s.latest_paise(1, NSE_EQ),
            Some(13_107_210),
            "131072.1 is 13107210 paise through the clean widener; the plain \
             cast gives 131072.09375 and 13107209"
        );
    }

    #[test]
    fn snapshot_prices_is_the_shape_the_contract_join_already_consumes() {
        let s = store();
        s.record(2885, NSE_EQ, 1234.55, T0, 0);
        s.record(13, IDX, 24_500.1, T0, 0);
        let snap = s.snapshot_prices();
        assert_eq!(snap.get(&(2885, NSE_EQ.binary_code())), Some(&123_455));
        assert_eq!(snap.get(&(13, IDX.binary_code())), Some(&2_450_010));
        assert_eq!(snap.len(), 2);
    }

    #[test]
    fn tracked_stops_at_the_cap_and_an_already_tracked_instrument_still_updates() {
        let s = store();
        for id in 0..MAX_TRACKED_INSTRUMENTS as u64 {
            assert_eq!(s.record(id, NSE_EQ, 100.0, T0, 0), RecordOutcome::Stored);
        }
        assert_eq!(
            s.record(999_999, NSE_EQ, 100.0, T0, 0),
            RecordOutcome::RefusedAtCapacity,
            "past the ceiling a NEW instrument is refused"
        );
        assert_eq!(
            s.record(0, NSE_EQ, 250.0, T0 + 1, 0),
            RecordOutcome::Stored,
            "refusing the newcomer must never cost an already-tracked instrument \
             its price — that would be the strictly worse trade"
        );
        assert_eq!(s.latest_paise(0, NSE_EQ), Some(25_000));
        assert_eq!(s.refusals().3, 1);
    }

    #[test]
    fn reset_for_trading_day_clears_prices_and_moves_the_day_gate_forward() {
        let s = store();
        s.record(2885, NSE_EQ, 1234.55, T0, 0);
        s.reset_for_trading_day(DAY + 1);
        assert!(s.is_empty());
        assert_eq!(s.latest_paise(2885, NSE_EQ), None);
        assert_eq!(
            s.record(2885, NSE_EQ, 1234.55, T0, 0),
            RecordOutcome::StaleTradingDay,
            "a tick from the day that just ended must be refused after the rollover"
        );
    }

    #[test]
    fn reset_daily_gates_to_the_wall_clock_day() {
        let s = SpotPriceStore::new();
        assert_eq!(s.trading_day(), ist_day_now());
        s.reset_daily();
        assert_eq!(s.trading_day(), ist_day_now());
    }

    #[test]
    fn ist_day_of_matches_the_drains_rollover_arithmetic() {
        // 2025-08-14 00:00:00 IST in IST-epoch seconds = 20_314 * 86_400 = 1_755_129_600
        // (same instant as 2025-08-13 18:30:00 UTC + 19_800s IST offset).
        let utc_midnight_ist: i64 = 1_755_109_800;
        let ist_epoch_midnight =
            u32::try_from(utc_midnight_ist + IST_UTC_OFFSET_SECONDS_I64).unwrap_or(0);
        assert_eq!(ist_epoch_midnight, 1_755_129_600);
        assert_eq!(ist_day_of(ist_epoch_midnight), 20_314);
        assert_eq!(ist_day_of(ist_epoch_midnight - 1), 20_313);
        // 23:59:59 IST on day 20_314 stays on day 20_314 (no double +5h30m shift).
        assert_eq!(ist_day_of(ist_epoch_midnight + SECONDS_PER_DAY - 1), 20_314);
        assert_eq!(ist_day_of(0), 0);
    }

    #[test]
    fn pack_and_unpack_round_trip_every_bit() {
        for (secs, price) in [
            (0_u32, 0.0_f32),
            (u32::MAX, f32::MAX),
            (T0, 1234.55),
            (7, -0.0),
        ] {
            let w = pack(secs, price.to_bits());
            assert_eq!(packed_secs(w), secs);
            assert_eq!(packed_price(w).to_bits(), price.to_bits());
        }
    }

    #[test]
    fn refusals_are_absolute_tallies_that_publish_metrics_never_double_counts() {
        let s = store();
        s.record(1, NSE_EQ, -1.0, T0, 0);
        s.record(1, NSE_EQ, -1.0, T0, 0);
        s.publish_metrics();
        s.publish_metrics();
        assert_eq!(
            s.refusals(),
            (2, 0, 0, 0),
            "publishing must not move the tallies"
        );
    }

    #[test]
    fn is_empty_and_snapshot_prices_hold_under_concurrent_writers_with_no_lock() {
        // The property that makes this store the right shape: the drain writes
        // through &self while an attach task reads through &self, with no lock
        // on either side. A regression to a Mutex-per-value or an RwLock map
        // would still pass every other test here.
        let s = std::sync::Arc::new(store());
        let writers: Vec<_> = (0..4u64)
            .map(|w| {
                let s = std::sync::Arc::clone(&s);
                std::thread::spawn(move || {
                    for i in 0..250u64 {
                        s.record(w * 1000 + i, NSE_EQ, 100.0 + i as f32, T0, 0);
                    }
                })
            })
            .collect();
        let reader = {
            let s = std::sync::Arc::clone(&s);
            std::thread::spawn(move || {
                for _ in 0..200 {
                    let _ignored = s.snapshot_prices();
                }
            })
        };
        for w in writers {
            w.join().expect("writer panicked");
        }
        reader.join().expect("reader panicked");
        assert_eq!(s.tracked(), 1000);
        assert_eq!(s.latest_paise(3_249, NSE_EQ), Some(34_900));
    }

    /// Concurrent writers on ONE slot with mixed trade times must leave the
    /// FRESHEST trade, whatever order the threads ran in.
    #[test]
    fn concurrent_writers_on_one_slot_leave_the_freshest_trade() {
        let s = std::sync::Arc::new(store());
        s.record(1, NSE_EQ, 1.0, T0, 0);
        let writers: Vec<_> = (0..8u32)
            .map(|w| {
                let s = std::sync::Arc::clone(&s);
                std::thread::spawn(move || {
                    for i in 0..500u32 {
                        let offset = (i * 8 + w) % 400;
                        let secs = T0 + offset;
                        // The price is the OFFSET, not the epoch: an epoch
                        // second (~1.75e9) is beyond f32's 24-bit mantissa
                        // and would round, hiding which write actually won.
                        // APPROVED: offset < 400, exact in f32.
                        s.record(1, NSE_EQ, (offset + 1) as f32, secs, 0);
                    }
                })
            })
            .collect();
        for w in writers {
            w.join().expect("writer panicked");
        }
        assert_eq!(s.latest_exchange_secs(1, NSE_EQ), Some(T0 + 399));
        assert_eq!(s.latest_paise(1, NSE_EQ), Some(400 * 100));
    }

    #[test]
    fn test_publish_metrics_and_future_time_capped_record_and_render_counts() {
        let s = store();
        // Record one tick whose exchange time (IST) is 300s ahead of UTC receipt time -> capped.
        let receipt_nanos = (i64::from(T0) - IST_UTC_OFFSET_SECONDS_I64) * 1_000_000_000;
        let outcome = s.record(42, NSE_EQ, 250.5, T0 + 300, receipt_nanos);
        assert_eq!(outcome, RecordOutcome::Stored);
        assert_eq!(s.future_time_capped(), 1);

        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            s.publish_metrics();
        });
        let rendered = handle.render();
        assert!(
            rendered.contains(&format!("{TRACKED_GAUGE} 1")),
            "expected tracked gauge == 1:\n{rendered}"
        );
        assert!(
            rendered.contains(&format!("{FUTURE_TIME_CAPPED_COUNTER} 1")),
            "expected future_time_capped counter == 1:\n{rendered}"
        );
    }

    #[test]
    fn test_wave45_latest_paise_and_secs_repeat_word_and_midnight_cap_bypass() {
        let s = store();
        let midnight_ist = u32::try_from(DAY * SECONDS_PER_DAY_I64).expect("midnight fits u32");

        // Absent instrument returns None from tear-free pair reader.
        assert_eq!(s.latest_paise_and_secs(2885, NSE_EQ), None);

        // Midnight cap bypass closure: a frame received on DAY - 1 past the
        // 5-second skew window (`23:59:54 IST`, ceiling = `midnight_ist - 1`)
        // carrying a DAY-stamped `exchange_secs` MUST be refused as
        // `StaleTradingDay`, NEVER stored with yesterday's timestamp.
        let stale_receipt = receipt_for(midnight_ist - 6);
        assert_eq!(
            s.record(2885, NSE_EQ, 1200.0, midnight_ist, stale_receipt),
            RecordOutcome::StaleTradingDay
        );
        assert_eq!(
            s.record(2885, NSE_EQ, 1200.0, midnight_ist + 300, stale_receipt),
            RecordOutcome::StaleTradingDay
        );
        assert_eq!(s.latest_paise_and_secs(2885, NSE_EQ), None);
        assert_eq!(s.future_time_capped(), 0);
        assert_eq!(s.refusals().1, 2);

        // Inside the 5-second skew window right before midnight (`23:59:56 IST`,
        // ceiling = `midnight_ist + 1` which IS on DAY): honest midnight trade
        // passes uncapped, and an hour-ahead trade caps cleanly to `midnight_ist + 1`.
        let near_midnight_receipt = receipt_for(midnight_ist - 4);
        assert_eq!(
            s.record(2885, NSE_EQ, 1234.55, midnight_ist, near_midnight_receipt),
            RecordOutcome::Stored
        );
        assert_eq!(
            s.latest_paise_and_secs(2885, NSE_EQ),
            Some((123_455, midnight_ist))
        );
        assert_eq!(s.future_time_capped(), 0);

        // Repeat-word fast path returns Stored and leaves the exact pair intact.
        assert_eq!(
            s.record(2885, NSE_EQ, 1234.55, midnight_ist, near_midnight_receipt),
            RecordOutcome::Stored
        );
        assert_eq!(
            s.latest_paise_and_secs(2885, NSE_EQ),
            Some((123_455, midnight_ist))
        );

        // Hour-ahead trade caps to `midnight_ist + 1` (still on DAY).
        assert_eq!(
            s.record(
                2885,
                NSE_EQ,
                1235.00,
                midnight_ist + 3_600,
                near_midnight_receipt,
            ),
            RecordOutcome::Stored
        );
        assert_eq!(s.future_time_capped(), 1);
        assert_eq!(
            s.latest_paise_and_secs(2885, NSE_EQ),
            Some((123_500, midnight_ist + 1))
        );
    }
}
