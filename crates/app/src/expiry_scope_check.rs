//! The expiry-scope guarantee (owner request 2026-10-28: "go ahead and add the
//! daily expiry check"): only the CURRENT expiry of each underlying is ever
//! subscribed, and every trading day proves it from the stored data.
//!
//! ## Two layers
//!
//! | Layer | When | What | On a violation |
//! |---|---|---|---|
//! | subscribe time | every contract attach attempt, in RAM, before the selection reaches the wire | every selected option's expiry must be on or after today AND equal to the nearest real expiry of its underlying, recomputed here from the day's contract file, independently of the selector | the contract is REFUSED (dropped from the selection), counted, one coded `error!` (`EXPIRY-SCOPE-01`) |
//! | daily | 15:50 IST on session days (trading days and Muhurat dates), its own task | today's distinct `(security_id, segment, contract)` of `NSE_FNO` / `BSE_FNO` from `candles_1m`, each contract's expiry (stored name, or the contract file), judged against the same nearest-expiry table | one `expiry_scope_audit` row (`clean` / `violation` / `partial`), local metrics, one coded `error!` |
//!
//! ### Why refuse at subscribe time instead of only counting
//!
//! A contract on the wrong expiry is a wrong instrument that looks healthy:
//! its ticks arrive, its candles are written, and a strategy reading the
//! chain sees two expiries mixed. Dropping it costs one leg of one ladder; the
//! selector cannot produce one by construction, so a refusal here means the
//! selector, the contract file or the vendor changed, and the coded line says
//! which contract. Fail-closed is the safer error.
//!
//! ### "Nearest real expiry"
//!
//! The same rule the selector uses (`dhan_contract_universe::nearest_expiry`),
//! computed by a separate pass: per selector bucket `(segment, index or
//! stock option, underlying exactly as the file spells it)`, over the option
//! rows of the day's contract file with expiry >= today, a usable strike, a
//! `CE`/`PE` leg and a non-empty underlying, the SMALLEST expiry carrying at
//! least `MIN_LEGS_FOR_A_REAL_EXPIRY` (4) legs. A thinner, earlier date is a
//! stub and is skipped. For INDEX options the expiry day itself counts as
//! current. For STOCK options it does not (owner, 2026-12-24): on a stock's own
//! expiry day the next real expiry is current, and today's counts only when no
//! later one has a real chain. Both as the selector does it. The bucket mirrors the selector's on
//! purpose: a looser one (trimmed name, index and stock merged) could judge a
//! contract against another chain and refuse one the selector rightly
//! picked, and the subscribe-time layer refuses (fail-closed). Pinned by
//! `proptest_selector_output_always_passes_the_expiry_scope_check`.
//!
//! A stored name the file does not list carries no option class, so it is
//! judged by `(segment, trimmed underlying)` only when every bucket of that
//! name agrees on the expiry; otherwise it reads `unknown_underlying`.
//! Stored under several names, it is judged by the worst of them (expired,
//! then off expiry, then no judged expiry, then current) and counted
//! `label_mismatch`, so the result never depends on the row order of the
//! read (`select distinct` has none).
//!
//! A composite key the file lists twice with a different underlying, option
//! class or expiry is AMBIGUOUS: which contract the vendor streams under that
//! id is unknown, so the subscribe-time layer refuses it (`unknown`) and the
//! daily check counts it `unresolved` (never judged, never `clean`). Only
//! rows the selector would admit count when the id has one (an expired or
//! leg-less duplicate under a reused id cannot be what the selector picked,
//! so it never refuses a selected contract); an id with no admissible row is
//! judged over its unusable rows, as before. The candle names and the
//! contract-to-underlying map read the same row per id
//! ([`preferred_option_rows`]), so a reused id is named and mapped as the
//! contract the selector subscribed, never as its expired twin.
//!
//! The daily check runs at 15:50 IST, or at once when the process starts
//! later on a trading day (an evening restart), so a restart never skips the
//! day. Each run is its own row. Before it reads, it waits (at most
//! [`EXPIRY_SCOPE_READINESS_WAIT_SECS`]) for the same three barriers the
//! 1-minute cross-check waits for (the last catch-up sweep sealed the
//! session, the seal writer drained after it with no spill file staged, and
//! `candles_1m` applied its WAL through a snapshot taken after that,
//! `dhan_live_crossverify_boot::live_side_readiness`). When they do not hold
//! it still reads (a violation found is real) but never writes `clean`.
//!
//! ## Verdicts (daily)
//!
//! | verdict | reason | when |
//! |---|---|---|
//! | `partial` | `artifact_missing` | today's contract file could not be read |
//! | `partial` | `read_failed` | the `candles_1m` read failed after every retry |
//! | `violation` | `expired` / `off_expiry` / `expired_and_off_expiry` | at least one stored contract is expired or not on its underlying's current expiry (reported even when other rows could not be judged) |
//! | `partial` | `seals_pending` / `seal_spill_parked` / `live_not_applied` / `live_not_final` | the live side was not final and saved when the read ran (see above), so a contract can be missing from the read |
//! | `partial` | `row_cap_hit` | the read returned more than [`EXPIRY_SCOPE_MAX_ROWS`] rows |
//! | `partial` | `no_rows` | nothing to check (a zero proves nothing) |
//! | `partial` | `unverifiable_rows` | some contract could not be judged (unknown underlying, no usable name and no file row, or an id the file lists twice on different contracts) |
//! | `partial` | `label_mismatch` | a stored name disagrees with the contract file (underlying, expiry, strike or leg) |
//! | `partial` | `malformed_labels` | a stored name does not parse (the contract file still identified it) |
//! | `partial` | `unlabelled_rows` | a candle was stored with no contract name (the 2026-10-28 naming gap); the contract is still judged from the file, but the day is not clean |
//! | `clean` | `all_current_expiry` | every stored contract was judged and every one is current |
//!
//! ## Complexity (honest)
//!
//! Subscribe time: **O(rows + subscribed)** per attach attempt — one pass over
//! the day's contract rows (~120,000) to count legs, then one O(1) probe per
//! selected contract. Cold, never on the frame drain. Daily: **O(rows +
//! contracts)** once a day on a blocking thread. Neither is O(1): "is every
//! subscribed contract current?" is a question about all of them, so it is
//! flagged here, never relabelled.
//!
//! ## Honest limits
//!
//! - The daily check reads `candles_1m`, so a contract that was subscribed
//!   and never traded leaves no candle and is not judged there; the
//!   subscribe-time layer covers every subscribed contract.
//! - It judges against TODAY's contract file. A contract the vendor delisted
//!   overnight but still delivered today reads `unverifiable_rows`, never
//!   `clean`.
//! - An evening restart reads at boot; its live-final barriers may not hold
//!   within the 300 s wait (the new process has not swept yet), and then the
//!   day reads `partial`, never `clean`.
//! - The subscribe-time `error!` is de-duplicated per day by a 64-bit
//!   fingerprint of the refused set; two different sets with the same
//!   fingerprint would log once (the counter still counts both). The day
//!   remembers the last 16 distinct refused sets (a fixed ring); a set
//!   refused again after 16 other sets that day logs once more.
//! - Delivery is log only: no CloudWatch filter, no EMF name, no alarm, no
//!   Telegram (`dhan-rest-only-noise-lock-2026-07-14.md` §3).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::time::Duration;

use chrono::{Datelike, NaiveDate};
use tracing::{debug, error, info, warn};

use tickvault_common::config::{QuestDbConfig, UniverseSelectionPolicy};
use tickvault_common::constants::{
    CSV_EXCHANGE_MCX, IST_UTC_OFFSET_NANOS, SCHEDULED_DAILY_STOP_SESSION_SECS_IST,
    TICK_PERSIST_END_SECS_OF_DAY_IST,
};
use tickvault_common::error_code::ErrorCode;
use tickvault_common::feed::Feed;
use tickvault_common::trading_calendar::TradingCalendar;
use tickvault_common::types::ExchangeSegment;
use tickvault_core::instrument::master_csv::InstrumentClass;
use tickvault_core::websocket::pool_supervisor::SubscribeInstrument;
use tickvault_storage::dhan_live_crossverify_persistence::DhanLiveXverifyNotReady;
use tickvault_storage::expiry_scope_audit_persistence::ExpiryScopeRow;
use tickvault_trading::candles::tf_index::TfIndex;

use crate::contract_underlying_map::{
    ContractKey, contract_label, future_label, row_contract_label,
};
use crate::dhan_contract_universe::{
    BSE_OPTION_INDEX_UNDERLYINGS, ContractRow, ContractSelection, FULL_CHAIN_INDEX_UNDERLYINGS,
    MAX_EXPIRIES_PER_FUTURE_UNDERLYING, MIN_LEGS_FOR_A_REAL_EXPIRY,
    authorized_equity_index_option_segment, commodity_option_segment, future_segment,
};
use crate::dhan_live_crossverify_boot::{Completeness, Durability, LiveReadiness};

const NANOS_PER_SEC: i64 = 1_000_000_000;
const NANOS_PER_DAY: i64 = 86_400 * NANOS_PER_SEC;

const POLICY_BIT_NSE_EQUITIES: u8 = 1 << 0;
const POLICY_BIT_OTHER_INDEX_FUTURES: u8 = 1 << 1;
const POLICY_BIT_STOCK_FUTURES: u8 = 1 << 2;
const POLICY_BIT_STOCK_OPTIONS: u8 = 1 << 3;
const POLICY_BIT_SENSEX_OPTIONS: u8 = 1 << 4;
const POLICY_BIT_MCX: u8 = 1 << 5;
const POLICY_BIT_INDEX_OPTIONS_ALL_EXPIRIES: u8 = 1 << 6;

const fn encode_universe_policy(p: UniverseSelectionPolicy) -> u8 {
    (if p.subscribe_nse_equities {
        POLICY_BIT_NSE_EQUITIES
    } else {
        0
    }) | (if p.subscribe_other_index_futures {
        POLICY_BIT_OTHER_INDEX_FUTURES
    } else {
        0
    }) | (if p.subscribe_stock_futures {
        POLICY_BIT_STOCK_FUTURES
    } else {
        0
    }) | (if p.subscribe_stock_options {
        POLICY_BIT_STOCK_OPTIONS
    } else {
        0
    }) | (if p.subscribe_sensex_options {
        POLICY_BIT_SENSEX_OPTIONS
    } else {
        0
    }) | (if p.subscribe_mcx { POLICY_BIT_MCX } else { 0 })
        | (if p.index_options_all_expiries {
            POLICY_BIT_INDEX_OPTIONS_ALL_EXPIRIES
        } else {
            0
        })
}

const fn decode_universe_policy(bits: u8) -> UniverseSelectionPolicy {
    UniverseSelectionPolicy {
        subscribe_nse_equities: (bits & POLICY_BIT_NSE_EQUITIES) != 0,
        subscribe_other_index_futures: (bits & POLICY_BIT_OTHER_INDEX_FUTURES) != 0,
        subscribe_stock_futures: (bits & POLICY_BIT_STOCK_FUTURES) != 0,
        subscribe_stock_options: (bits & POLICY_BIT_STOCK_OPTIONS) != 0,
        subscribe_sensex_options: (bits & POLICY_BIT_SENSEX_OPTIONS) != 0,
        subscribe_mcx: (bits & POLICY_BIT_MCX) != 0,
        index_options_all_expiries: (bits & POLICY_BIT_INDEX_OPTIONS_ALL_EXPIRIES) != 0,
    }
}

const DEFAULT_UNIVERSE_POLICY_BITS: u8 = encode_universe_policy(UniverseSelectionPolicy {
    subscribe_nse_equities: true,
    subscribe_other_index_futures: true,
    subscribe_stock_futures: true,
    subscribe_stock_options: true,
    subscribe_sensex_options: true,
    subscribe_mcx: true,
    index_options_all_expiries: false,
});

static INSTALLED_UNIVERSE_POLICY: AtomicU8 = AtomicU8::new(DEFAULT_UNIVERSE_POLICY_BITS);

/// Installs the process-wide [`UniverseSelectionPolicy`] consumed by the daily
/// expiry-scope audit task (Wave 53 Quote 73). Defaults to all-on Wave 52 scope.
pub fn set_installed_universe_policy(policy: UniverseSelectionPolicy) {
    INSTALLED_UNIVERSE_POLICY.store(encode_universe_policy(policy), Ordering::Release);
}

/// Returns the currently installed [`UniverseSelectionPolicy`]. O(1).
#[must_use]
pub fn installed_universe_policy() -> UniverseSelectionPolicy {
    #[cfg(test)]
    if let Some(bits) = wave47_rt3_tests::TEST_UNIVERSE_POLICY_OVERRIDE.with(std::cell::Cell::get) {
        return decode_universe_policy(bits);
    }
    decode_universe_policy(INSTALLED_UNIVERSE_POLICY.load(Ordering::Acquire))
}

/// IST seconds-of-day of the daily check: 15:55:00, ten minutes after the
/// persist window closes, so the session's last 1-minute candles are sealed
/// and written (the cross-verification's own first read is 15:49:05).
pub const EXPIRY_SCOPE_CHECK_SECS_OF_DAY_IST: u32 = TICK_PERSIST_END_SECS_OF_DAY_IST + 600;

// After the NSE/BSE persist close, before the scheduled daily stop window
// opens (`00:30 D+1 IST` = `88_200` trading-day session seconds).
const _: () = assert!(EXPIRY_SCOPE_CHECK_SECS_OF_DAY_IST > TICK_PERSIST_END_SECS_OF_DAY_IST);
const _: () = assert!(
    EXPIRY_SCOPE_CHECK_SECS_OF_DAY_IST
        < SCHEDULED_DAILY_STOP_SESSION_SECS_IST
            - crate::shutdown_class::SCHEDULED_STOP_WINDOW_LEAD_SECS
);

/// Most distinct rows one daily read takes. The main feed carries at most
/// 25,000 instruments, so a normal day is far below; more rows than this is
/// reported as `row_cap_hit`, never judged as complete.
pub const EXPIRY_SCOPE_MAX_ROWS: usize = 100_000;

/// Read attempts per day (a failed read is retried; a successful one is not).
pub const EXPIRY_SCOPE_MAX_READS: u32 = 3;

/// Seconds between read attempts.
pub const EXPIRY_SCOPE_READ_SPACING_SECS: u64 = 120;

/// Timeout on one read.
pub const EXPIRY_SCOPE_QUERY_TIMEOUT_SECS: u64 = 60;

/// Longest wait for the live side to be final and saved before the read
/// (the same bound the 1-minute cross-check gives its own readiness wait).
pub const EXPIRY_SCOPE_READINESS_WAIT_SECS: u64 = 300;

/// Attempts to write the day's audit row (a QuestDB stall at 15:50 must not
/// lose it).
pub const EXPIRY_SCOPE_PERSIST_ATTEMPTS: u32 = 3;

/// Seconds between audit-row write attempts.
pub const EXPIRY_SCOPE_PERSIST_SPACING_SECS: u64 = 60;

/// Allowance for the run's local, un-networked work: reading today's
/// contract file from disk and classifying the rows on a blocking thread.
/// **Assumed**, not measured: both are O(rows) over ~120,000 file rows and at
/// most [`EXPIRY_SCOPE_MAX_ROWS`] candle rows; a stalled disk has no bound
/// here (the file read has no timeout).
pub const EXPIRY_SCOPE_LOCAL_WORK_SLACK_SECS: u64 = 30;

/// Worst-case seconds from the start of a daily run to its last write
/// attempt ending, counting every bounded step:
///
/// | step | worst case |
/// |---|---|
/// | the task's own table ensure at spawn (a process started just before 15:50) | `ENSURE_WORST` |
/// | the readiness wait (bounded by its deadline) | [`EXPIRY_SCOPE_READINESS_WAIT_SECS`] |
/// | the contract-file read and the classification | [`EXPIRY_SCOPE_LOCAL_WORK_SLACK_SECS`] (Assumed) |
/// | the reads: each under its timeout, a spacing between two | `reads × timeout + (reads − 1) × spacing` |
/// | the closing-time check's one read | `CLOCK_QUERY_TIMEOUT_SECS` |
/// | the writes: each re-runs the ensure, then one ILP flush; a spacing between two | `attempts × (ENSURE_WORST + FLUSH_WORST) + (attempts − 1) × spacing` |
///
/// `ENSURE_WORST` is every DDL statement running to its timeout
/// (`EXPIRY_SCOPE_AUDIT_ENSURE_WORST_SECS`); `FLUSH_WORST` is the sender's
/// one bounded request (`EXPIRY_SCOPE_AUDIT_FLUSH_WORST_SECS`). Before
/// 2026-10-28 (review) the bound left out both, and counted a spacing after
/// the last read and the last write. Pure.
#[must_use]
pub const fn expiry_scope_run_worst_secs() -> u64 {
    use tickvault_storage::expiry_scope_audit_persistence::{
        EXPIRY_SCOPE_AUDIT_ENSURE_WORST_SECS, EXPIRY_SCOPE_AUDIT_FLUSH_WORST_SECS,
    };
    let reads = EXPIRY_SCOPE_MAX_READS as u64;
    let writes = EXPIRY_SCOPE_PERSIST_ATTEMPTS as u64;
    EXPIRY_SCOPE_AUDIT_ENSURE_WORST_SECS
        + EXPIRY_SCOPE_READINESS_WAIT_SECS
        + EXPIRY_SCOPE_LOCAL_WORK_SLACK_SECS
        + reads * EXPIRY_SCOPE_QUERY_TIMEOUT_SECS
        + reads.saturating_sub(1) * EXPIRY_SCOPE_READ_SPACING_SECS
        + crate::contract_clock_check::CLOCK_QUERY_TIMEOUT_SECS
        + writes * (EXPIRY_SCOPE_AUDIT_ENSURE_WORST_SECS + EXPIRY_SCOPE_AUDIT_FLUSH_WORST_SECS)
        + writes.saturating_sub(1) * EXPIRY_SCOPE_PERSIST_SPACING_SECS
}

// The worst case, started at 15:55, ends well before the scheduled-stop
// window opens (`00:30 D+1 IST` = `88_200` trading-day session seconds).
// Today: 200 + 300 + 30 + 180 + 240 + 60 + 618 + 120 = 1,748 s from
// 15:55:00 IST, so 16:24:08 IST.
const _: () = assert!(
    EXPIRY_SCOPE_CHECK_SECS_OF_DAY_IST as u64 + expiry_scope_run_worst_secs()
        < (SCHEDULED_DAILY_STOP_SESSION_SECS_IST
            - crate::shutdown_class::SCHEDULED_STOP_WINDOW_LEAD_SECS) as u64
);

/// Counter: contracts the subscribe-time check refused (per attempt).
pub const SUBSCRIBE_REFUSED_COUNTER: &str = "tv_expiry_scope_subscribe_refused_total";
/// Gauge: contracts the latest subscribe-time check judged.
pub const SUBSCRIBE_CHECKED_GAUGE: &str = "tv_expiry_scope_subscribe_checked";
/// Counter: daily runs by verdict.
pub const DAILY_RUNS_COUNTER: &str = "tv_expiry_scope_daily_runs_total";
/// Gauge: the latest daily check's off-expiry contracts.
pub const DAILY_OFF_EXPIRY_GAUGE: &str = "tv_expiry_scope_off_expiry_contracts";
/// Gauge: the latest daily check's expired contracts.
pub const DAILY_EXPIRED_GAUGE: &str = "tv_expiry_scope_expired_contracts";
/// Gauge: the latest daily check's contracts with a missing stored name.
pub const DAILY_UNLABELLED_GAUGE: &str = "tv_expiry_scope_unlabelled_contracts";

// ---------------------------------------------------------------------------
// The contract name parser
// ---------------------------------------------------------------------------

/// One stored contract name, split. Borrowed from the name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParsedContractLabel<'a> {
    /// Underlying symbol (may itself contain `-`, e.g. `BAJAJ-AUTO`).
    pub underlying: &'a str,
    /// Expiry as `YYYYMMDD`.
    pub expiry_ymd: u32,
    /// Strike in paise.
    pub strike_paise: i64,
    /// `CE` or `PE`.
    pub leg: &'a str,
}

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

fn is_valid_label_underlying(underlying: &str) -> bool {
    !underlying.is_empty()
        && underlying.trim() == underlying
        && !underlying.chars().any(char::is_control)
}

/// Splits a name rendered by `contract_underlying_map::contract_label`
/// (`SBIN-23Nov2026-1040-PE`), reading from the RIGHT: leg, strike, expiry,
/// and everything left of them is the underlying, so a hyphenated underlying
/// (`BAJAJ-AUTO-23Nov2026-...`) survives. `None` for anything else: a missing
/// leg, a truncated (capped) name, a strike that is not `rupees[.paise]`, an
/// expiry that is not a real `DDMonYYYY` date, or an empty/padded/control
/// underlying. Pure, O(name length), no allocation.
#[must_use]
pub fn parse_contract_label(label: &str) -> Option<ParsedContractLabel<'_>> {
    let mut parts = label.rsplitn(4, '-');
    let leg = parts.next()?;
    let strike = parts.next()?;
    let expiry = parts.next()?;
    let underlying = parts.next()?;
    if leg != "CE" && leg != "PE" {
        return None;
    }
    if !is_valid_label_underlying(underlying) {
        return None;
    }
    Some(ParsedContractLabel {
        underlying,
        expiry_ymd: parse_label_expiry(expiry)?,
        strike_paise: parse_label_strike(strike)?,
        leg,
    })
}

/// One stored future contract name, split. Borrowed from the name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParsedFutureLabel<'a> {
    /// Underlying symbol (may itself contain `-`, e.g. `BAJAJ-AUTO`).
    pub underlying: &'a str,
    /// Expiry as `YYYYMMDD`.
    pub expiry_ymd: u32,
}

/// Splits a future name rendered by `contract_underlying_map::future_label`
/// (`NIFTY-29Jan2026-FUT`, `BAJAJ-AUTO-29Jan2026-FUT`,
/// `SENSEX-29Jan2026-FUT`), reading from the RIGHT: `-FUT` suffix, expiry,
/// and everything left of them is the underlying. `None` for anything else:
/// an option label (`-CE`/`-PE`), an empty/padded/control underlying, an
/// invalid `DDMonYYYY` date, or a truncated name. Pure, O(name length), no
/// allocation.
#[must_use]
pub fn parse_future_label(label: &str) -> Option<ParsedFutureLabel<'_>> {
    let mut parts = label.rsplitn(3, '-');
    let suffix = parts.next()?;
    let expiry = parts.next()?;
    let underlying = parts.next()?;
    if suffix != "FUT" {
        return None;
    }
    if !is_valid_label_underlying(underlying) {
        return None;
    }
    Some(ParsedFutureLabel {
        underlying,
        expiry_ymd: parse_label_expiry(expiry)?,
    })
}

/// `DDMonYYYY` → `YYYYMMDD`, only for a real calendar date on or after 1970.
fn parse_label_expiry(s: &str) -> Option<u32> {
    if s.len() != 9 || !s.is_ascii() {
        return None;
    }
    let day_s = s.get(0..2)?;
    let month_name = s.get(2..5)?;
    let year_s = s.get(5..9)?;
    if !day_s.bytes().all(|b| b.is_ascii_digit()) || !year_s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let day: u32 = day_s.parse().ok()?;
    let year: i32 = year_s.parse().ok()?;
    if year < 1_970 {
        return None;
    }
    let month = u32::try_from(MONTHS.iter().position(|m| *m == month_name)?).ok()? + 1;
    NaiveDate::from_ymd_opt(year, month, day)?;
    u32::try_from(year)
        .ok()?
        .checked_mul(10_000)?
        .checked_add(month * 100 + day)
}

/// `rupees` or `rupees.p` / `rupees.pp` → paise. Digits only, no sign.
fn parse_label_strike(s: &str) -> Option<i64> {
    let (rupees, paise) = match s.split_once('.') {
        Some((r, p)) => (r, Some(p)),
        None => (s, None),
    };
    if rupees.is_empty() || !rupees.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let whole: i64 = rupees.parse().ok()?;
    let fraction: i64 = match paise {
        None => 0,
        Some(p) if (1..=2).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit()) => {
            let v: i64 = p.parse().ok()?;
            if p.len() == 1 { v * 10 } else { v }
        }
        Some(_) => return None,
    };
    whole.checked_mul(100)?.checked_add(fraction)
}

// ---------------------------------------------------------------------------
// The nearest-expiry table, from the day's contract file
// ---------------------------------------------------------------------------

/// The derivative segment an option row of the contract file belongs to:
/// `NSE` → `NSE_FNO`, `BSE` → `BSE_FNO`. Deliberately its own mapping, not
/// the selector's (which refuses BSE), so a BSE contract that ever reached a
/// candle can still be judged. Pure.
#[must_use]
pub fn artifact_option_segment(exch_id: &str) -> Option<ExchangeSegment> {
    match exch_id {
        "NSE" => Some(ExchangeSegment::NseFno),
        "BSE" => Some(ExchangeSegment::BseFno),
        _ => None,
    }
}

/// Resolves the derivative segment of any contract-artifact row from its
/// `(exch_id, class)` pair with an exhaustive `InstrumentClass` match:
/// - `OPTIDX` / `OPTSTK` / `FUTIDX` / `FUTSTK`: `NSE` → `NSE_FNO`, `BSE` → `BSE_FNO`.
/// - `FUTCOM` / `OPTFUT`: `MCX` → `MCX_COMM`.
/// - Cash, index, currency, or mismatched exchange/class pairs → `None`.
/// Pure, O(1).
#[must_use]
pub(crate) fn artifact_derivative_segment(exch_id: &str, class: &str) -> Option<ExchangeSegment> {
    match InstrumentClass::from_master_field(class) {
        InstrumentClass::IndexOption
        | InstrumentClass::StockOption
        | InstrumentClass::IndexFuture
        | InstrumentClass::StockFuture => artifact_option_segment(exch_id),
        InstrumentClass::CommodityFuture | InstrumentClass::CommodityOption => {
            (exch_id == CSV_EXCHANGE_MCX).then_some(ExchangeSegment::McxComm)
        }
        InstrumentClass::Index | InstrumentClass::Equity | InstrumentClass::Other => None,
    }
}

fn option_class_of(row: &ContractRow) -> Option<InstrumentClass> {
    match InstrumentClass::from_master_field(&row.c) {
        c @ (InstrumentClass::IndexOption
        | InstrumentClass::StockOption
        | InstrumentClass::CommodityOption) => Some(c),
        InstrumentClass::Index
        | InstrumentClass::Equity
        | InstrumentClass::IndexFuture
        | InstrumentClass::StockFuture
        | InstrumentClass::CommodityFuture
        | InstrumentClass::Other => None,
    }
}

fn is_option_row(row: &ContractRow) -> bool {
    option_class_of(row).is_some()
}

fn future_class_of(row: &ContractRow) -> Option<InstrumentClass> {
    match InstrumentClass::from_master_field(&row.c) {
        c @ (InstrumentClass::IndexFuture
        | InstrumentClass::StockFuture
        | InstrumentClass::CommodityFuture) => Some(c),
        InstrumentClass::Index
        | InstrumentClass::Equity
        | InstrumentClass::IndexOption
        | InstrumentClass::StockOption
        | InstrumentClass::CommodityOption
        | InstrumentClass::Other => None,
    }
}

fn is_future_row(row: &ContractRow) -> bool {
    future_class_of(row).is_some()
}

/// Resolves the authorized segment of an option row:
/// - `OPTIDX` / `OPTSTK` on `NSE` → `NSE_FNO`.
/// - `OPTIDX` on `BSE` for `"SENSEX"` ONLY (`BSE_OPTION_INDEX_UNDERLYINGS`) →
///   `BSE_FNO` (`BANKEX`, `SENSEX50`, and all BSE `OPTSTK` strictly refused).
/// - `OPTFUT` on `MCX` for the 10 authorized `MCX_MAJOR_OPTION_UNDERLYINGS` →
///   `MCX_COMM` (futures-only & unauthorized MCX commodities refused).
/// Pure, O(n).
fn authorized_option_segment(row: &ContractRow) -> Option<ExchangeSegment> {
    match option_class_of(row)? {
        class @ (InstrumentClass::IndexOption | InstrumentClass::StockOption) => {
            authorized_equity_index_option_segment(class, &row.x, &row.u)
        }
        InstrumentClass::CommodityOption => {
            commodity_option_segment(InstrumentClass::CommodityOption, &row.x, &row.u)
        }
        InstrumentClass::Index
        | InstrumentClass::Equity
        | InstrumentClass::IndexFuture
        | InstrumentClass::StockFuture
        | InstrumentClass::CommodityFuture
        | InstrumentClass::Other => None,
    }
}

/// Resolves the authorized segment of a future row via the selector's own
/// `future_segment` rule, rejecting blank underlyings, control characters, and
/// ASCII case-insensitive NSE dummy symbols (`*NSETEST*`). Pure, O(n).
fn authorized_future_segment(row: &ContractRow) -> Option<ExchangeSegment> {
    let class = future_class_of(row)?;
    let trimmed = row.u.trim();
    if trimmed.is_empty()
        || row.u.chars().any(char::is_control)
        || trimmed
            .as_bytes()
            .windows(7)
            .any(|w| w.eq_ignore_ascii_case(b"NSETEST"))
    {
        return None;
    }
    future_segment(class, &row.x, &row.u)
}

fn policy_admits_option(
    row: &ContractRow,
    segment: ExchangeSegment,
    policy: UniverseSelectionPolicy,
) -> bool {
    match (option_class_of(row), segment) {
        (Some(InstrumentClass::IndexOption), ExchangeSegment::NseFno) => {
            FULL_CHAIN_INDEX_UNDERLYINGS.contains(&row.u.trim()) || policy.is_default()
        }
        (Some(InstrumentClass::IndexOption), ExchangeSegment::BseFno) => {
            policy.subscribe_sensex_options
        }
        (Some(InstrumentClass::StockOption), ExchangeSegment::NseFno) => {
            policy.subscribe_stock_options
        }
        (Some(InstrumentClass::CommodityOption), ExchangeSegment::McxComm) => policy.subscribe_mcx,
        _ => false,
    }
}

fn policy_admits_future(
    row: &ContractRow,
    segment: ExchangeSegment,
    policy: UniverseSelectionPolicy,
) -> bool {
    match (future_class_of(row), segment) {
        (Some(InstrumentClass::IndexFuture), ExchangeSegment::NseFno) => {
            FULL_CHAIN_INDEX_UNDERLYINGS.contains(&row.u.trim())
                || policy.subscribe_other_index_futures
        }
        (Some(InstrumentClass::IndexFuture), ExchangeSegment::BseFno) => {
            policy.subscribe_other_index_futures
        }
        (Some(InstrumentClass::StockFuture), ExchangeSegment::NseFno) => {
            policy.subscribe_stock_futures
        }
        (Some(InstrumentClass::CommodityFuture), ExchangeSegment::McxComm) => policy.subscribe_mcx,
        _ => false,
    }
}

fn authorized_option_segment_with_policy(
    row: &ContractRow,
    policy: UniverseSelectionPolicy,
) -> Option<ExchangeSegment> {
    authorized_option_segment(row).filter(|&seg| policy_admits_option(row, seg, policy))
}

fn authorized_future_segment_with_policy(
    row: &ContractRow,
    policy: UniverseSelectionPolicy,
) -> Option<ExchangeSegment> {
    authorized_future_segment(row).filter(|&seg| policy_admits_future(row, seg, policy))
}

/// One bucket of the selector: `(segment, index option?, trimmed underlying)`.
/// Underlying symbols are trimmed consistently across bucket keys, lookups,
/// contract comparisons, and selector-class checks so trailing whitespace from
/// broker CSVs never splits a chain or poisons `nearest_by_name`.
pub type ExpiryBucket<'a> = (ExchangeSegment, bool, &'a str);

/// Per selector bucket the current expiry, plus composite-key indexes of
/// option rows and authorized future rows. Borrowed from the contract rows.
#[derive(Debug, Default)]
pub struct ExpiryIndex<'a> {
    /// Selector bucket → nearest real expiry `YYYYMMDD`.
    pub nearest: HashMap<ExpiryBucket<'a>, u32>,
    /// `(segment, trimmed underlying)` → nearest real expiry, for a stored
    /// name the file does not list (a name carries no option class). `None`
    /// when two buckets with that name disagree, so such a contract reads
    /// unjudged, never judged against the wrong chain.
    pub nearest_by_name: HashMap<(ExchangeSegment, &'a str), Option<u32>>,
    /// `(security_id, segment)` → its option row (every expiry, expired too).
    /// A duplicate composite key keeps its first row the selector would
    /// admit (see `counts_as_a_leg`), else its first row; see `ambiguous`.
    pub by_key: HashMap<ContractKey, &'a ContractRow>,
    /// Composite keys the file lists on two option rows that differ in
    /// underlying, option class or expiry. Which contract the vendor streams
    /// under such an id is unknown, so neither layer judges it. Counted only
    /// over rows the selector would admit when the key has one (an expired
    /// or leg-less duplicate cannot be what the selector picked, so it never
    /// makes a selected contract ambiguous); a key with no admissible row is
    /// judged over its unusable rows (the selector never picks it).
    pub ambiguous: HashSet<ContractKey>,
    /// Earlier expiries skipped for carrying fewer than the minimum legs.
    pub thin_expiries_skipped: usize,
    /// `(security_id, segment)` → its authorized future row (every expiry,
    /// expired and `e == 0` included). A duplicate composite key keeps its
    /// first admissible live future, else its first non-zero expiry, else its
    /// first row; see `futures_ambiguous`.
    pub(crate) futures_by_key: HashMap<(u64, ExchangeSegment), &'a ContractRow>,
    /// Composite keys the file lists on two differing authorized future rows
    /// (or on both a live option and a live future, or a live authorized
    /// future colliding with a live unauthorized future). Fail-closed: every
    /// caller checks `futures_ambiguous` before reading `futures_by_key`,
    /// while `futures_by_key` retains the first row for Layer 1 sample labels.
    pub(crate) futures_ambiguous: HashSet<(u64, ExchangeSegment)>,
    /// Authorized active future underlyings `(segment, trimmed underlying)`
    /// with at least one row having `e >= today_ymd`.
    pub(crate) future_underlyings: HashSet<(ExchangeSegment, &'a str)>,
    /// Earliest [`MAX_EXPIRIES_PER_FUTURE_UNDERLYING`] (6) distinct live
    /// expiries per `(future_class, segment, trimmed underlying)`, sorted
    /// ascending for O(log k) `binary_search` lookups.
    pub(crate) future_expiries: HashMap<(InstrumentClass, ExchangeSegment, &'a str), Vec<u32>>,
    /// Composite keys the file lists on an unauthorized future row
    /// (`FUTIDX`/`FUTSTK`/`FUTCOM` where `authorized_future_segment` is
    /// `None`). Layer 2 fails closed on these keys unless resolved to an
    /// unambiguous live authorized contract.
    pub(crate) unauthorized_futures: HashSet<ContractKey>,
    /// Subset of `unauthorized_futures` with `e >= today_ymd` (`e != 0`).
    /// Colliding with a live authorized contract on the same key marks
    /// `futures_ambiguous` / `ambiguous`.
    pub(crate) live_unauthorized_futures: HashSet<ContractKey>,
    /// All active real option expiries (`>= today_ymd`, `>= 4` legs) per bucket,
    /// sorted ascending, populated only for `FULL_CHAIN_INDEX_UNDERLYINGS` on
    /// `NSE_FNO` when `policy.index_options_all_expiries` is true (Wave 53).
    pub(crate) admitted_option_expiries: HashMap<ExpiryBucket<'a>, Vec<u32>>,
    /// `(segment, trimmed underlying)` → sorted admitted option expiries for
    /// unlisted stored names under `index_options_all_expiries`; `None` when a
    /// stock bucket shares the same name and disagrees.
    pub(crate) admitted_option_expiries_by_name:
        HashMap<(ExchangeSegment, &'a str), Option<Vec<u32>>>,
    /// Selection policy used to build this index.
    pub(crate) policy: UniverseSelectionPolicy,
}

impl<'a> ExpiryIndex<'a> {
    /// The current expiry of `row`'s bucket, or `None` when it has no real
    /// chain. O(1).
    #[must_use]
    pub fn current_expiry_of(&self, row: &ContractRow, segment: ExchangeSegment) -> Option<u32> {
        index_current_expiry(&self.nearest, row, segment)
    }

    /// The current expiry for a stored name's underlying, or `None` when no
    /// bucket or two disagreeing buckets carry that name. O(1).
    #[must_use]
    pub fn current_expiry_by_name(
        &self,
        segment: ExchangeSegment,
        underlying: &str,
    ) -> Option<u32> {
        self.nearest_by_name
            .get(&(segment, underlying.trim()))
            .copied()
            .flatten()
    }

    /// Whether `row.e` is admitted for `row`'s option bucket (`None` when the
    /// bucket has no real chain or is paused; `Some(true)` when admitted under
    /// nearest-expiry or `index_options_all_expiries`; `Some(false)` when off-expiry).
    #[must_use]
    pub fn is_admitted_option_expiry(
        &self,
        row: &ContractRow,
        segment: ExchangeSegment,
    ) -> Option<bool> {
        let bucket = (segment, is_index_option_row(row), row.u.trim());
        if let Some(dates) = self.admitted_option_expiries.get(&bucket) {
            return Some(dates.binary_search(&row.e).is_ok());
        }
        self.nearest.get(&bucket).map(|&nearest| nearest == row.e)
    }

    /// Whether `expiry` is admitted for an unlisted stored option name on
    /// `(segment, underlying)` (`None` when unknown or ambiguous across buckets).
    #[must_use]
    pub fn is_admitted_option_expiry_by_name(
        &self,
        segment: ExchangeSegment,
        underlying: &str,
        expiry: u32,
    ) -> Option<bool> {
        let trimmed = underlying.trim();
        if let Some(entry) = self
            .admitted_option_expiries_by_name
            .get(&(segment, trimmed))
        {
            return entry
                .as_ref()
                .map(|dates| dates.binary_search(&expiry).is_ok());
        }
        self.current_expiry_by_name(segment, trimmed)
            .map(|nearest| nearest == expiry)
    }

    /// Resolves `(security_id, segment)` to its unambiguous contract row
    /// (checking `by_key` first if not in `ambiguous`, then `futures_by_key`
    /// if not in `futures_ambiguous`), or `None` when missing or ambiguous.
    /// O(1).
    #[must_use]
    pub(crate) fn resolve_contract(
        &self,
        security_id: u64,
        segment: ExchangeSegment,
    ) -> Option<&'a ContractRow> {
        let key = (security_id, segment);
        if self.ambiguous.contains(&key) || self.futures_ambiguous.contains(&key) {
            return None;
        }
        if let Some(&row) = self.by_key.get(&key) {
            return Some(row);
        }
        self.futures_by_key.get(&key).copied()
    }

    /// Whether an authorized live future row's expiry falls within the earliest
    /// [`MAX_EXPIRIES_PER_FUTURE_UNDERLYING`] (6) distinct active expiries for
    /// its `(class, segment, underlying)`. O(log 6).
    fn is_admitted_future_expiry(&self, row: &ContractRow, segment: ExchangeSegment) -> bool {
        let Some(class) = future_class_of(row) else {
            return false;
        };
        self.future_expiries
            .get(&(class, segment, row.u.trim()))
            .is_some_and(|dates| dates.binary_search(&row.e).is_ok())
    }

    /// Whether an unlisted future stored under `(segment, underlying, expiry)`
    /// is admitted by the day's active `future_expiries` (Wave 47, RT3-M1):
    /// - `None` when no active authorized future bucket exists for
    ///   `(segment, underlying)` (caller counts `unresolved`).
    /// - `Some(true)` when `expiry` appears in the bucket's admitted earliest
    ///   [`MAX_EXPIRIES_PER_FUTURE_UNDERLYING`] (6) expiries (or, for non-MCX
    ///   segments whose bucket holds fewer than 6 expiries, a non-expired
    ///   unlisted future on that authorized underlying).
    /// - `Some(false)` when `expiry` is NOT admitted (e.g. a 7th MCX future
    ///   expiry beyond the 6-expiry cap or any unlisted MCX expiry outside
    ///   `future_expiries`), so Layer 2 flags an `off_expiry` violation instead
    ///   of letting it slip past as `Clean`.
    /// Pure, O(1).
    #[must_use]
    pub(crate) fn is_admitted_future_expiry_by_name(
        &self,
        segment: ExchangeSegment,
        underlying: &str,
        expiry: u32,
    ) -> Option<bool> {
        let trimmed = underlying.trim();
        let classes = [
            InstrumentClass::IndexFuture,
            InstrumentClass::StockFuture,
            InstrumentClass::CommodityFuture,
        ];
        let mut saw_bucket = false;
        let mut admitted = false;
        for class in classes {
            if let Some(dates) = self.future_expiries.get(&(class, segment, trimmed)) {
                saw_bucket = true;
                if dates.binary_search(&expiry).is_ok()
                    || (segment != ExchangeSegment::McxComm
                        && dates.len() < MAX_EXPIRIES_PER_FUTURE_UNDERLYING)
                {
                    admitted = true;
                }
            }
        }
        saw_bucket.then_some(admitted)
    }
}

fn is_index_option_row(row: &ContractRow) -> bool {
    matches!(option_class_of(row), Some(InstrumentClass::IndexOption))
}

/// The selector's own admission rule for a leg that counts toward an
/// expiry (`select_contract_universe` pass 1): a non-zero id, a real expiry
/// on or after today, a non-blank underlying, a positive strike and a
/// `CE`/`PE` leg.
fn counts_as_a_leg(row: &ContractRow, today_ymd: u32) -> bool {
    row.i != 0
        && row.e != 0
        && row.e >= today_ymd
        && !row.u.trim().is_empty()
        && row.s > 0
        && matches!(row.l.as_str(), "CE" | "PE")
}

/// Whether `row` is an admissible live authorized future on `today_ymd`:
/// non-zero id, real expiry on or after today, authorized segment/underlying.
fn counts_as_a_future(row: &ContractRow, today_ymd: u32) -> bool {
    row.i != 0 && row.e != 0 && row.e >= today_ymd && authorized_future_segment(row).is_some()
}

fn counts_as_a_future_with_policy(
    row: &ContractRow,
    today_ymd: u32,
    policy: UniverseSelectionPolicy,
) -> bool {
    row.i != 0
        && row.e != 0
        && row.e >= today_ymd
        && authorized_future_segment_with_policy(row, policy).is_some()
}

/// Whether `row` is an admissible live authorized option leg on `today_ymd`:
/// passes [`counts_as_a_leg`] AND resolves to an authorized option segment
/// (`NSE_FNO`, BSE `SENSEX` `OPTIDX` -> `BSE_FNO`, or MCX major 10 `OPTFUT`).
fn counts_as_an_authorized_leg(row: &ContractRow, today_ymd: u32) -> bool {
    counts_as_a_leg(row, today_ymd) && authorized_option_segment(row).is_some()
}

fn counts_as_an_authorized_leg_with_policy(
    row: &ContractRow,
    today_ymd: u32,
    policy: UniverseSelectionPolicy,
) -> bool {
    counts_as_a_leg(row, today_ymd) && authorized_option_segment_with_policy(row, policy).is_some()
}

/// Whether `row` takes over from `held` as the one row kept for their shared
/// composite key: only an authorized live row the selector would admit
/// replaces one it would not (expired, unusable, or unauthorized BSE/MCX
/// option); otherwise the first row stays. The rule [`ExpiryIndex::by_key`]
/// keeps, and the rule every per-id table built from the file must keep
/// ([`preferred_option_rows`]). Pure, O(1).
fn replaces_held_row(held: &ContractRow, row: &ContractRow, today_ymd: u32) -> bool {
    !counts_as_an_authorized_leg(held, today_ymd) && counts_as_an_authorized_leg(row, today_ymd)
}

fn replaces_held_row_with_policy(
    held: &ContractRow,
    row: &ContractRow,
    today_ymd: u32,
    policy: UniverseSelectionPolicy,
) -> bool {
    !counts_as_an_authorized_leg_with_policy(held, today_ymd, policy)
        && counts_as_an_authorized_leg_with_policy(row, today_ymd, policy)
}

/// Whether authorized future `row` replaces `held` for their shared composite
/// key: an admissible live future strictly beats an expired/unusable twin, and
/// a non-zero expiry beats `e == 0`; otherwise the first row stays. Pure, O(1).
fn replaces_held_future(held: &ContractRow, row: &ContractRow, today_ymd: u32) -> bool {
    (!counts_as_a_future(held, today_ymd) && counts_as_a_future(row, today_ymd))
        || (held.e == 0 && row.e != 0)
}

fn replaces_held_future_with_policy(
    held: &ContractRow,
    row: &ContractRow,
    today_ymd: u32,
    policy: UniverseSelectionPolicy,
) -> bool {
    (!counts_as_a_future_with_policy(held, today_ymd, policy)
        && counts_as_a_future_with_policy(row, today_ymd, policy))
        || (held.e == 0 && row.e != 0)
}

/// Two authorized future rows under one composite key name different contracts
/// when their trimmed underlying, future class or expiry differ. Pure, O(1).
fn differs_as_a_future(a: &ContractRow, b: &ContractRow) -> bool {
    a.e != b.e || a.u.trim() != b.u.trim() || a.c != b.c
}

/// The option rows of the day's file with every duplicate composite key
/// reduced to the ONE row [`ExpiryIndex::by_key`] keeps (the first row the
/// selector would admit, else the first row), in file order. Option rows with
/// id 0 or an unknown exchange are kept as they are (no key to share); rows
/// of any other class are left out.
///
/// Every per-id table built from the file (the candle names, the
/// contract-to-underlying map and its labels) reads these rows, so a reused
/// id whose expired twin sits later in the file is named and mapped as the
/// contract the selector subscribed, never as the expired one (regression,
/// 2026-10-28 review: the candle names took the LAST row, so a current SBIN
/// option was stored under an expired NIFTY name and the daily check read
/// `label_mismatch` every day). Two passes, O(rows), one hash entry per
/// option key; cold (boot, attach, after-close repair), never per tick.
#[must_use]
pub fn preferred_option_rows(contracts: &[ContractRow], today_ymd: u32) -> Vec<&ContractRow> {
    let option_key = |row: &ContractRow| -> Option<ContractKey> {
        if row.i == 0 {
            return None;
        }
        artifact_derivative_segment(&row.x, &row.c).map(|segment| (row.i, segment))
    };
    let mut kept: HashMap<ContractKey, usize> = HashMap::with_capacity(contracts.len());
    for (at, row) in contracts.iter().enumerate() {
        if !is_option_row(row) {
            continue;
        }
        let Some(key) = option_key(row) else {
            continue;
        };
        match kept.entry(key) {
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(at);
            }
            std::collections::hash_map::Entry::Occupied(mut slot) => {
                if contracts
                    .get(*slot.get())
                    .is_some_and(|held| replaces_held_row(held, row, today_ymd))
                {
                    slot.insert(at);
                }
            }
        }
    }
    contracts
        .iter()
        .enumerate()
        .filter(|&(at, row)| {
            is_option_row(row)
                && option_key(row).is_none_or(|key| kept.get(&key).copied() == Some(at))
        })
        .map(|(_, row)| row)
        .collect()
}

/// The authorized future rows (`FUTIDX` / `FUTSTK` / `FUTCOM`) of the day's
/// file with every duplicate composite key `(row.i, segment)` reduced to the
/// ONE row preferred on `today_ymd` (the first admissible live future with
/// `e >= today_ymd`, non-empty underlying, and `i != 0` strictly beats an
/// expired/unusable twin), in deterministic file order. Segment authorization
/// uses `dhan_contract_universe::future_segment`. Two passes, O(rows), cold.
#[must_use]
pub(crate) fn preferred_future_rows(rows: &[ContractRow], today_ymd: u32) -> Vec<&ContractRow> {
    let future_key = |row: &ContractRow| -> Option<ContractKey> {
        if row.i == 0 {
            return None;
        }
        authorized_future_segment(row).map(|segment| (row.i, segment))
    };
    let mut kept: HashMap<ContractKey, usize> = HashMap::new();
    for (at, row) in rows.iter().enumerate() {
        let Some(key) = future_key(row) else {
            continue;
        };
        match kept.entry(key) {
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(at);
            }
            std::collections::hash_map::Entry::Occupied(mut slot) => {
                if rows
                    .get(*slot.get())
                    .is_some_and(|held| replaces_held_future(held, row, today_ymd))
                {
                    slot.insert(at);
                }
            }
        }
    }
    rows.iter()
        .enumerate()
        .filter(|&(at, row)| future_key(row).is_some_and(|key| kept.get(&key).copied() == Some(at)))
        .map(|(_, row)| row)
        .collect()
}

fn derivative_key(row: &ContractRow) -> Option<ContractKey> {
    if row.i == 0 {
        return None;
    }
    if is_option_row(row) || is_future_row(row) {
        artifact_derivative_segment(&row.x, &row.c).map(|segment| (row.i, segment))
    } else {
        None
    }
}

/// Cross-class preference rank for a derivative row sharing a composite key:
/// 3 authorized live contract (NSE/MCX authorized option or authorized future),
/// 2 other live derivative (e.g. BSE option or unauthorized BSE/MCX derivative),
/// 1 expired/unusable derivative with a non-zero expiry,
/// 0 derivative with expiry 0.
fn derivative_row_rank(row: &ContractRow, today_ymd: u32) -> u8 {
    if (is_option_row(row)
        && authorized_option_segment(row).is_some()
        && counts_as_a_leg(row, today_ymd))
        || counts_as_a_future(row, today_ymd)
    {
        3
    } else if (is_option_row(row) && counts_as_a_leg(row, today_ymd))
        || (is_future_row(row) && row.e != 0 && row.e >= today_ymd && !row.u.trim().is_empty())
    {
        2
    } else if row.e != 0 {
        1
    } else {
        0
    }
}

/// Combines option and future rows with cross-class preference on
/// `(row.i, segment)`: an admissible live contract (`e >= today_ymd`) of
/// either class strictly beats an expired/unusable twin even when Dhan reused
/// an expired option's id for a new future (or vice versa), in deterministic
/// file order. Two passes, O(rows), cold.
#[must_use]
pub fn preferred_derivative_rows(rows: &[ContractRow], today_ymd: u32) -> Vec<&ContractRow> {
    let mut kept: HashMap<ContractKey, usize> = HashMap::with_capacity(rows.len());
    for (at, row) in rows.iter().enumerate() {
        let Some(key) = derivative_key(row) else {
            continue;
        };
        match kept.entry(key) {
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(at);
            }
            std::collections::hash_map::Entry::Occupied(mut slot) => {
                if rows.get(*slot.get()).is_some_and(|held| {
                    derivative_row_rank(row, today_ymd) > derivative_row_rank(held, today_ymd)
                }) {
                    slot.insert(at);
                }
            }
        }
    }
    rows.iter()
        .enumerate()
        .filter(|&(at, row)| {
            derivative_key(row).is_some_and(|key| kept.get(&key).copied() == Some(at))
        })
        .map(|(_, row)| row)
        .collect()
}

/// Builds the [`ExpiryIndex`]. `only`, when given, limits `by_key`,
/// `ambiguous`, `futures_by_key`, `futures_ambiguous`, `unauthorized_futures`,
/// and `live_unauthorized_futures` to those composite keys (the subscribe-time
/// check needs only the selection); the nearest-expiry, `future_expiries`, and
/// `future_underlyings` tables always cover the whole file. Legs are counted
/// exactly as the selector counts them (`counts_as_a_leg`, skipping rows with
/// id 0 just as `select_contract_universe` pass 1 does). Cold, O(rows).
#[must_use]
pub fn build_expiry_index<'a>(
    contracts: &'a [ContractRow],
    today_ymd: u32,
    only: Option<&HashSet<ContractKey>>,
) -> ExpiryIndex<'a> {
    build_expiry_index_inner(
        contracts,
        today_ymd,
        only,
        UniverseSelectionPolicy::default(),
    )
}

/// [`build_expiry_index`] parameterized by [`UniverseSelectionPolicy`]
/// (Wave 53 Quote 73): refuses paused option/future tiers fail-closed and,
/// when `policy.index_options_all_expiries` is true, admits every active real
/// expiry (`>= today_ymd`, `>= 4` unique legs) for `FULL_CHAIN_INDEX_UNDERLYINGS`
/// on `NSE_FNO`. Cold, O(rows).
#[must_use]
pub fn build_expiry_index_with_policy<'a>(
    contracts: &'a [ContractRow],
    today_ymd: u32,
    policy: UniverseSelectionPolicy,
) -> ExpiryIndex<'a> {
    build_expiry_index_inner(contracts, today_ymd, None, policy)
}

fn build_expiry_index_inner<'a>(
    contracts: &'a [ContractRow],
    today_ymd: u32,
    only: Option<&HashSet<ContractKey>>,
    policy: UniverseSelectionPolicy,
) -> ExpiryIndex<'a> {
    let mut legs: HashMap<(ExpiryBucket<'a>, u32), usize> = HashMap::new();
    let mut seen_bucket_keys: HashSet<(ExpiryBucket<'a>, u64)> = HashSet::new();
    let mut index = ExpiryIndex {
        policy,
        ..ExpiryIndex::default()
    };
    for row in contracts {
        if !is_option_row(row) {
            continue;
        }
        let Some(segment) = artifact_derivative_segment(&row.x, &row.c) else {
            continue;
        };
        // On MCX_COMM and BSE_FNO, only authorized option underlyings
        // (`MCX_MAJOR_OPTION_UNDERLYINGS` and `BSE_OPTION_INDEX_UNDERLYINGS`,
        // i.e. BSE SENSEX `OPTIDX`) may enter `nearest` / `nearest_by_name`,
        // so unauthorized commodities and unauthorized BSE options (`BANKEX`,
        // `SENSEX50`, BSE `OPTSTK`) fail closed in BOTH Layer 1 and Layer 2.
        // Paused tiers (Quote 73) also fail closed here.
        if (matches!(segment, ExchangeSegment::McxComm | ExchangeSegment::BseFno)
            && authorized_option_segment(row).is_none())
            || !policy_admits_option(row, segment, policy)
        {
            continue;
        }
        if counts_as_a_leg(row, today_ymd) {
            let bucket = (segment, is_index_option_row(row), row.u.trim());
            if seen_bucket_keys.insert((bucket, row.i)) {
                *legs.entry((bucket, row.e)).or_insert(0) += 1;
            }
        }
    }
    for (&(bucket, expiry), &n) in &legs {
        if n >= MIN_LEGS_FOR_A_REAL_EXPIRY {
            index
                .nearest
                .entry(bucket)
                .and_modify(|held| {
                    if expiry_rank(bucket, expiry, today_ymd)
                        < expiry_rank(bucket, *held, today_ymd)
                    {
                        *held = expiry;
                    }
                })
                .or_insert(expiry);
            if policy.index_options_all_expiries
                && bucket.0 == ExchangeSegment::NseFno
                && bucket.1
                && FULL_CHAIN_INDEX_UNDERLYINGS.contains(&bucket.2)
            {
                index
                    .admitted_option_expiries
                    .entry(bucket)
                    .or_default()
                    .push(expiry);
            }
        }
    }
    for dates in index.admitted_option_expiries.values_mut() {
        dates.sort_unstable();
        dates.dedup();
    }
    index.thin_expiries_skipped = legs
        .iter()
        .filter(|&(&(bucket, expiry), &n)| {
            n < MIN_LEGS_FOR_A_REAL_EXPIRY
                && (index.admitted_option_expiries.contains_key(&bucket)
                    || index
                        .nearest
                        .get(&bucket)
                        .is_some_and(|&nearest| expiry < nearest))
        })
        .count();
    for (&(segment, _, underlying), &expiry) in &index.nearest {
        index
            .nearest_by_name
            .entry((segment, underlying.trim()))
            .and_modify(|held| {
                if *held != Some(expiry) {
                    *held = None;
                }
            })
            .or_insert(Some(expiry));
    }
    for (&(segment, _, underlying), dates) in &index.admitted_option_expiries {
        let entry = if index.nearest.contains_key(&(segment, false, underlying)) {
            None
        } else {
            Some(dates.clone())
        };
        index
            .admitted_option_expiries_by_name
            .insert((segment, underlying.trim()), entry);
    }
    for row in contracts {
        if !is_option_row(row) || row.i == 0 {
            continue;
        }
        let Some(segment) = artifact_derivative_segment(&row.x, &row.c) else {
            continue;
        };
        let key = (row.i, segment);
        if !only.is_none_or(|keys| keys.contains(&key)) {
            continue;
        }
        match index.by_key.entry(key) {
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(row);
            }
            std::collections::hash_map::Entry::Occupied(mut slot) => {
                let held = *slot.get();
                // The first ADMISSIBLE authorized row replaces unusable or
                // unauthorized ones, and any ambiguity recorded among those
                // goes with them. The same rule `preferred_option_rows` applies
                // for every per-id table.
                if replaces_held_row_with_policy(held, row, today_ymd, policy) {
                    slot.insert(row);
                    index.ambiguous.remove(&key);
                    continue;
                }
                match (
                    counts_as_an_authorized_leg_with_policy(held, today_ymd, policy),
                    counts_as_an_authorized_leg_with_policy(row, today_ymd, policy),
                ) {
                    // An unusable or unauthorized duplicate (expired, no leg,
                    // no strike, no underlying, or unauthorized BSE/MCX option)
                    // is a row the selector never admits, so it cannot be what
                    // the selector picked: it neither replaces an admissible
                    // authorized row nor makes the id ambiguous.
                    // (`(false, true)` was taken by `replaces_held_row` above.)
                    (true, false) | (false, true) => {}
                    // Both admissible authorized: two contracts the selector
                    // could pick under one id. Both unusable/unauthorized: the
                    // selector picks neither, so refusing costs no selected
                    // contract, and the daily check keeps it unjudged
                    // (fail-closed).
                    (true, true) | (false, false) => {
                        if differs_as_a_contract(held, row) {
                            index.ambiguous.insert(key);
                        }
                    }
                }
            }
        }
    }
    index_futures(contracts, today_ymd, only, policy, &mut index);
    reconcile_option_future_keys(today_ymd, policy, &mut index);
    index
}

/// Indexes authorized futures (`authorized_future_segment_with_policy` returns `Some(seg)`,
/// `i != 0`, including expired and `e == 0` rows) using a symmetric
/// live > expired > zero-expiry rule, records every active future underlying
/// `(seg, trimmed underlying)` and its earliest
/// [`MAX_EXPIRIES_PER_FUTURE_UNDERLYING`] (6) distinct active expiries, and
/// records unauthorized/paused file-listed future keys in `unauthorized_futures` /
/// `live_unauthorized_futures`.
fn index_futures<'a>(
    contracts: &'a [ContractRow],
    today_ymd: u32,
    only: Option<&HashSet<ContractKey>>,
    policy: UniverseSelectionPolicy,
    index: &mut ExpiryIndex<'a>,
) {
    for row in contracts {
        if row.i == 0 {
            continue;
        }
        let Some(class) = future_class_of(row) else {
            continue;
        };
        let Some(segment) = authorized_future_segment_with_policy(row, policy) else {
            if let Some(seg) = artifact_derivative_segment(&row.x, &row.c) {
                let key = (row.i, seg);
                if only.is_none_or(|keys| keys.contains(&key)) {
                    index.unauthorized_futures.insert(key);
                    if row.e != 0 && row.e >= today_ymd {
                        index.live_unauthorized_futures.insert(key);
                    }
                }
            }
            continue;
        };
        if row.e != 0 && row.e >= today_ymd {
            let trimmed = row.u.trim();
            index.future_underlyings.insert((segment, trimmed));
            index
                .future_expiries
                .entry((class, segment, trimmed))
                .or_default()
                .push(row.e);
        }
        let key = (row.i, segment);
        if !only.is_none_or(|keys| keys.contains(&key)) {
            continue;
        }
        match index.futures_by_key.entry(key) {
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(row);
            }
            std::collections::hash_map::Entry::Occupied(mut slot) => {
                let held = *slot.get();
                if replaces_held_future_with_policy(held, row, today_ymd, policy) {
                    slot.insert(row);
                    index.futures_ambiguous.remove(&key);
                } else if !replaces_held_future_with_policy(row, held, today_ymd, policy)
                    && differs_as_a_future(held, row)
                {
                    index.futures_ambiguous.insert(key);
                }
            }
        }
    }
    for dates in index.future_expiries.values_mut() {
        dates.sort_unstable();
        dates.dedup();
        dates.truncate(MAX_EXPIRIES_PER_FUTURE_UNDERLYING);
    }
}

/// Reconciles composite keys shared across `by_key` (options),
/// `futures_by_key` (authorized futures), and `live_unauthorized_futures`
/// (live unauthorized futures). Keeps the first row in `futures_by_key` even
/// when inserting into `futures_ambiguous` (mirroring `by_key` / `ambiguous`)
/// so Layer 1 refusal logs retain the `-FUT` sample label while every reader
/// checks `futures_ambiguous` first (fail-closed).
fn reconcile_option_future_keys(
    today_ymd: u32,
    policy: UniverseSelectionPolicy,
    index: &mut ExpiryIndex<'_>,
) {
    let shared: Vec<ContractKey> = index
        .futures_by_key
        .keys()
        .filter(|k| index.by_key.contains_key(*k))
        .copied()
        .collect();
    for key in shared {
        let opt_live = index
            .by_key
            .get(&key)
            .is_some_and(|r| counts_as_an_authorized_leg_with_policy(r, today_ymd, policy));
        let fut_live = index
            .futures_by_key
            .get(&key)
            .is_some_and(|r| counts_as_a_future_with_policy(r, today_ymd, policy));
        match (opt_live, fut_live) {
            // Live authorized option strictly beats expired/zero-expiry future.
            (true, false) => {
                index.futures_by_key.remove(&key);
                index.futures_ambiguous.remove(&key);
            }
            // Live authorized future strictly beats expired/unusable/unauthorized option.
            (false, true) => {
                index.by_key.remove(&key);
                index.ambiguous.remove(&key);
            }
            // Both live (or both expired/unusable/unauthorized across classes): ambiguous, fail-closed.
            (true, true) | (false, false) => {
                index.ambiguous.insert(key);
                index.futures_ambiguous.insert(key);
            }
        }
    }
    for &key in &index.live_unauthorized_futures {
        if index
            .futures_by_key
            .get(&key)
            .is_some_and(|r| counts_as_a_future_with_policy(r, today_ymd, policy))
        {
            index.futures_ambiguous.insert(key);
        }
        if index
            .by_key
            .get(&key)
            .is_some_and(|r| counts_as_an_authorized_leg_with_policy(r, today_ymd, policy))
        {
            index.ambiguous.insert(key);
        }
    }
}

/// Orders a bucket's expiries: the smallest is the current one.
///
/// Nearest first, except that an NSE STOCK option's own expiry day sorts last
/// (owner, 2026-12-24): on that day the next expiry is current, and today's
/// counts only when no later one carries a real chain. Index options and MCX
/// commodity options (`OPTFUT`) keep the plain nearest, today included. The
/// selector applies the same rule in `dhan_contract_universe::current_stock_expiry`
/// and `build_commodity_ladders`. Pure, O(1).
const fn expiry_rank(bucket: ExpiryBucket<'_>, expiry: u32, today_ymd: u32) -> (bool, u32) {
    let defer_expiry_day = !bucket.1 && !matches!(bucket.0, ExchangeSegment::McxComm);
    (defer_expiry_day && expiry == today_ymd, expiry)
}

/// Two rows under one composite key name different contracts when their
/// underlying, option class or expiry differ. Pure.
fn differs_as_a_contract(a: &ContractRow, b: &ContractRow) -> bool {
    a.e != b.e || a.u.trim() != b.u.trim() || a.c != b.c
}

fn index_current_expiry(
    nearest: &HashMap<ExpiryBucket<'_>, u32>,
    row: &ContractRow,
    segment: ExchangeSegment,
) -> Option<u32> {
    nearest
        .get(&(segment, is_index_option_row(row), row.u.trim()))
        .copied()
}

// ---------------------------------------------------------------------------
// Layer 1: subscribe time
// ---------------------------------------------------------------------------

/// What the subscribe-time check found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SubscribeScopeReport {
    /// Selected contracts judged.
    pub checked: usize,
    /// Selected contracts on a live expiry that is not the current one.
    pub off_expiry: usize,
    /// Selected contracts whose expiry is before today.
    pub expired: usize,
    /// Selected contracts the contract file does not list as an option,
    /// whose underlying has no real expiry, or whose id the file lists on
    /// two different contracts.
    pub unknown: usize,
    /// Every contract to refuse (`off_expiry + expired + unknown` of them).
    pub refused: Vec<SubscribeInstrument>,
    /// The first refused contract's name, for the log line.
    pub sample: Option<String>,
}

/// Judges every selected contract against the day's contract file. Pure,
/// O(rows + selected). See the module header.
#[must_use]
pub fn check_selected_expiries(
    selected: &[SubscribeInstrument],
    contracts: &[ContractRow],
    today_ymd: u32,
) -> SubscribeScopeReport {
    check_selected_expiries_with_policy(
        selected,
        contracts,
        today_ymd,
        UniverseSelectionPolicy::default(),
    )
}

/// [`check_selected_expiries`] parameterized by [`UniverseSelectionPolicy`]
/// (Wave 53 Quote 73). Pure, O(rows + selected).
#[must_use]
pub fn check_selected_expiries_with_policy(
    selected: &[SubscribeInstrument],
    contracts: &[ContractRow],
    today_ymd: u32,
    policy: UniverseSelectionPolicy,
) -> SubscribeScopeReport {
    let keys: HashSet<ContractKey> = selected
        .iter()
        .map(|i| (i.security_id, i.segment))
        .collect();
    let index = build_expiry_index_inner(contracts, today_ymd, Some(&keys), policy);
    let mut report = SubscribeScopeReport::default();
    // A contract selected twice (same composite key, I-P1-11) is judged
    // once: counted once, refused once. The selector never repeats a key,
    // so this only guards a hand-built or merged selection.
    let mut judged: HashSet<ContractKey> = HashSet::with_capacity(keys.len());
    for instrument in selected {
        let key = (instrument.security_id, instrument.segment);
        if !judged.insert(key) {
            continue;
        }
        let option_row = index.by_key.get(&key).copied();
        let future_row = index.futures_by_key.get(&key).copied();
        let ambiguous = index.ambiguous.contains(&key) || index.futures_ambiguous.contains(&key);
        let (refuse, sample_row) = if ambiguous {
            report.unknown += 1;
            (true, option_row.or(future_row))
        } else if let Some(r) = option_row {
            let refuse = if authorized_option_segment_with_policy(r, policy).is_none() {
                report.unknown += 1;
                true
            } else if r.e < today_ymd {
                report.checked += 1;
                report.expired += 1;
                true
            } else {
                match index.is_admitted_option_expiry(r, instrument.segment) {
                    None => {
                        report.unknown += 1;
                        true
                    }
                    Some(admitted) => {
                        report.checked += 1;
                        let off = !admitted;
                        if off {
                            report.off_expiry += 1;
                        }
                        off
                    }
                }
            };
            (refuse, Some(r))
        } else if let Some(r) = future_row {
            report.checked += 1;
            if r.e < today_ymd {
                report.expired += 1;
                (true, Some(r))
            } else if !index.is_admitted_future_expiry(r, instrument.segment) {
                report.off_expiry += 1;
                (true, Some(r))
            } else {
                // Up to MAX_EXPIRIES_PER_FUTURE_UNDERLYING (6) active expiries
                // (`e >= today_ymd`) are allowed per authorized underlying.
                (false, Some(r))
            }
        } else {
            report.unknown += 1;
            (true, None)
        };
        if !refuse {
            continue;
        }
        if report.sample.is_none() {
            report.sample = Some(match sample_row {
                Some(r) => row_contract_label(r),
                None => format!(
                    "security_id {} segment {}",
                    instrument.security_id,
                    tickvault_common::segment::segment_code_to_str(
                        instrument.segment.binary_code()
                    )
                ),
            });
        }
        report.refused.push(*instrument);
    }
    report
}

/// The per-class count the selector raised for a picked contract.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SelectorClass {
    /// Pushed by the index-futures pass (`index_futures`).
    IndexFuture,
    /// Pushed by the stock-futures pass (`stock_futures`).
    StockFuture,
    /// Pushed by the MCX commodity-futures pass (`commodity_futures`).
    CommodityFuture,
    /// Pushed by the index-options pass (`index_options`).
    IndexOption,
    /// Pushed by the stock-options pass (`stock_options`).
    StockOption,
    /// Pushed by the MCX commodity-options pass (`commodity_options`).
    CommodityOption,
}

/// Precomputes the earliest [`MAX_EXPIRIES_PER_FUTURE_UNDERLYING`] distinct
/// live expiries per `(future_class, segment, trimmed underlying)`,
/// mirroring `dhan_contract_universe::push_futures_tier`. Pure, O(rows log rows).
fn admitted_future_expiries(
    contracts: &[ContractRow],
    today_ymd: u32,
) -> HashMap<(InstrumentClass, ExchangeSegment, &str), Vec<u32>> {
    let mut expiries: HashMap<(InstrumentClass, ExchangeSegment, &str), Vec<u32>> = HashMap::new();
    for row in contracts {
        if counts_as_a_future(row, today_ymd)
            && let Some(class) = future_class_of(row)
            && let Some(segment) = authorized_future_segment(row)
        {
            expiries
                .entry((class, segment, row.u.trim()))
                .or_default()
                .push(row.e);
        }
    }
    for dates in expiries.values_mut() {
        dates.sort_unstable();
        dates.dedup();
        dates.truncate(MAX_EXPIRIES_PER_FUTURE_UNDERLYING);
    }
    expiries
}

/// For each key in `keys`, the class the selector counted it under, by the
/// selector's own priority order (`select_contract_universe`): Tier 0 index
/// futures (`FUTIDX` NSE + BSE SENSEX, earliest
/// [`MAX_EXPIRIES_PER_FUTURE_UNDERLYING`] distinct live expiries per
/// underlying), Tier 1 stock futures (`FUTSTK` NSE) and MCX commodity futures
/// (`FUTCOM` MCX major 20, same cap), Tier 2 index options (`OPTIDX` of
/// [`FULL_CHAIN_INDEX_UNDERLYINGS`] on `NSE_FNO` and
/// [`BSE_OPTION_INDEX_UNDERLYINGS`] on `BSE_FNO` on nearest real expiry),
/// Tier 3 stock options (`OPTSTK` NSE), any other admissible `OPTIDX`, and
/// Tier 4 MCX commodity options (`OPTFUT` MCX major 10). A key with no
/// admissible derivative row is absent: the selector counted it under no class.
/// Two passes, O(rows), cold.
fn selector_classes_with_policy(
    keys: &HashSet<ContractKey>,
    contracts: &[ContractRow],
    today_ymd: u32,
    policy: UniverseSelectionPolicy,
) -> HashMap<ContractKey, SelectorClass> {
    let index_underlying = |row: &ContractRow, segment: ExchangeSegment| {
        let trimmed = row.u.trim();
        match segment {
            ExchangeSegment::NseFno => FULL_CHAIN_INDEX_UNDERLYINGS
                .iter()
                .position(|u| *u == trimmed),
            ExchangeSegment::BseFno => BSE_OPTION_INDEX_UNDERLYINGS
                .iter()
                .position(|u| *u == trimmed)
                .map(|pos| FULL_CHAIN_INDEX_UNDERLYINGS.len() + pos),
            _ => None,
        }
    };
    let admitted = |row: &ContractRow| {
        is_option_row(row)
            && authorized_option_segment(row).is_some()
            && counts_as_a_leg(row, today_ymd)
    };
    let future_expiries = admitted_future_expiries(contracts, today_ymd);
    let mut legs: HashMap<(usize, u32), usize> = HashMap::new();
    let mut seen_index_keys: HashSet<(usize, u64, ExchangeSegment)> = HashSet::new();
    for row in contracts {
        if admitted(row)
            && is_index_option_row(row)
            && let Some(segment) = authorized_option_segment(row)
            && policy_admits_option(row, segment, policy)
            && let Some(at) = index_underlying(row, segment)
            && seen_index_keys.insert((at, row.i, segment))
        {
            *legs.entry((at, row.e)).or_insert(0) += 1;
        }
    }
    let mut nearest =
        [None::<u32>; FULL_CHAIN_INDEX_UNDERLYINGS.len() + BSE_OPTION_INDEX_UNDERLYINGS.len()];
    for (&(at, expiry), &n) in &legs {
        if n >= MIN_LEGS_FOR_A_REAL_EXPIRY
            && let Some(slot) = nearest.get_mut(at)
        {
            *slot = Some(slot.map_or(expiry, |held| held.min(expiry)));
        }
    }
    // Highest rank wins, so the answer does not depend on the row order.
    // Policy-admitted rows outrank paused rows (+8) so a reused security_id
    // shared with a paused tier decrements the active tier the selector chose,
    // while a paused-only refused contract still decrements its own class:
    // 6 admissible index future (Tier 0), 5 admissible stock future (Tier 1),
    // 4 admissible MCX commodity future (Tier 1), 3 index-option pass (Tier 2,
    // including all active real expiries of FULL_CHAIN_INDEX_UNDERLYINGS when
    // `policy.index_options_all_expiries`), 2 admissible stock option (Tier 3),
    // 1 any other admissible index option, 0 admissible MCX commodity option (Tier 4).
    const ADMITTED_RANK_OFFSET: u8 = 8;
    let mut ranks: HashMap<ContractKey, u8> = HashMap::with_capacity(keys.len());
    for row in contracts {
        if counts_as_a_future(row, today_ymd)
            && let Some(class) = future_class_of(row)
            && let Some(segment) = authorized_future_segment(row)
        {
            let expiry_admitted = future_expiries
                .get(&(class, segment, row.u.trim()))
                .is_some_and(|dates| dates.binary_search(&row.e).is_ok());
            let key = (row.i, segment);
            if expiry_admitted && keys.contains(&key) {
                let base_rank = match class {
                    InstrumentClass::IndexFuture => 6,
                    InstrumentClass::StockFuture => 5,
                    InstrumentClass::CommodityFuture => 4,
                    InstrumentClass::Index
                    | InstrumentClass::Equity
                    | InstrumentClass::IndexOption
                    | InstrumentClass::StockOption
                    | InstrumentClass::CommodityOption
                    | InstrumentClass::Other => continue,
                };
                let rank = if policy_admits_future(row, segment, policy) {
                    base_rank + ADMITTED_RANK_OFFSET
                } else {
                    base_rank
                };
                let held = ranks.entry(key).or_insert(rank);
                *held = (*held).max(rank);
            }
            continue;
        }
        if !admitted(row) {
            continue;
        }
        let Some(segment) = authorized_option_segment(row) else {
            continue;
        };
        let key = (row.i, segment);
        if !keys.contains(&key) {
            continue;
        }
        let policy_ok = policy_admits_option(row, segment, policy);
        let base_rank = match option_class_of(row) {
            Some(InstrumentClass::StockOption) => 2,
            Some(InstrumentClass::CommodityOption) => 0,
            Some(InstrumentClass::IndexOption) => {
                let tier2 = index_underlying(row, segment).is_some_and(|at| {
                    if policy.index_options_all_expiries && at < FULL_CHAIN_INDEX_UNDERLYINGS.len()
                    {
                        legs.get(&(at, row.e))
                            .copied()
                            .is_some_and(|n| n >= MIN_LEGS_FOR_A_REAL_EXPIRY)
                    } else {
                        nearest
                            .get(at)
                            .copied()
                            .flatten()
                            .is_some_and(|expiry| expiry == row.e)
                    }
                });
                if tier2 { 3 } else { 1 }
            }
            Some(
                InstrumentClass::Index
                | InstrumentClass::Equity
                | InstrumentClass::IndexFuture
                | InstrumentClass::StockFuture
                | InstrumentClass::CommodityFuture
                | InstrumentClass::Other,
            )
            | None => continue,
        };
        let rank = if policy_ok {
            base_rank + ADMITTED_RANK_OFFSET
        } else {
            base_rank
        };
        let held = ranks.entry(key).or_insert(rank);
        *held = (*held).max(rank);
    }
    ranks
        .into_iter()
        .map(|(key, rank)| {
            let class = match rank % ADMITTED_RANK_OFFSET {
                6 => SelectorClass::IndexFuture,
                5 => SelectorClass::StockFuture,
                4 => SelectorClass::CommodityFuture,
                2 => SelectorClass::StockOption,
                0 => SelectorClass::CommodityOption,
                _ => SelectorClass::IndexOption,
            };
            (key, class)
        })
        .collect()
}

/// Runs [`check_selected_expiries`] and REMOVES every refused contract from
/// the selection (instruments and backup rank), lowering the per-class counts
/// and recording the total in `refused_off_expiry`. Pure apart from the
/// mutation of `selection`.
#[must_use]
pub fn enforce_subscribe_expiry_scope(
    selection: &mut ContractSelection,
    contracts: &[ContractRow],
    today_ymd: u32,
) -> SubscribeScopeReport {
    enforce_subscribe_expiry_scope_with_policy(
        selection,
        contracts,
        today_ymd,
        UniverseSelectionPolicy::default(),
    )
}

/// [`enforce_subscribe_expiry_scope`] parameterized by [`UniverseSelectionPolicy`]
/// (Wave 53 Quote 73). Pure apart from the mutation of `selection`.
#[must_use]
pub fn enforce_subscribe_expiry_scope_with_policy(
    selection: &mut ContractSelection,
    contracts: &[ContractRow],
    today_ymd: u32,
    policy: UniverseSelectionPolicy,
) -> SubscribeScopeReport {
    let report =
        check_selected_expiries_with_policy(&selection.instruments, contracts, today_ymd, policy);
    if report.refused.is_empty() {
        return report;
    }
    let refused: HashSet<ContractKey> = report
        .refused
        .iter()
        .map(|i| (i.security_id, i.segment))
        .collect();
    let classes = selector_classes_with_policy(&refused, contracts, today_ymd, policy);
    for key in &refused {
        match classes.get(key) {
            Some(SelectorClass::IndexFuture) => {
                selection.index_futures = selection.index_futures.saturating_sub(1);
            }
            Some(SelectorClass::StockFuture) => {
                selection.stock_futures = selection.stock_futures.saturating_sub(1);
            }
            Some(SelectorClass::CommodityFuture) => {
                selection.commodity_futures = selection.commodity_futures.saturating_sub(1);
            }
            Some(SelectorClass::IndexOption) => {
                selection.index_options = selection.index_options.saturating_sub(1);
            }
            Some(SelectorClass::StockOption) => {
                selection.stock_options = selection.stock_options.saturating_sub(1);
            }
            Some(SelectorClass::CommodityOption) => {
                selection.commodity_options = selection.commodity_options.saturating_sub(1);
            }
            None => {}
        }
    }
    selection
        .instruments
        .retain(|i| !refused.contains(&(i.security_id, i.segment)));
    selection
        .backup_rank
        .retain(|i| !refused.contains(&(i.security_id, i.segment)));
    selection
        .far_expiry_option_keys
        .retain(|i| !refused.contains(&(i.security_id, i.segment)));
    selection.refused_off_expiry = selection
        .refused_off_expiry
        .saturating_add(report.refused.len());
    report
}

/// The IST day (`YYYYMMDD`) of the latest subscribe-time check, 0 before any.
static SUBSCRIBE_SCOPE_DAY: AtomicU32 = AtomicU32::new(0);
/// The largest refusal count of any subscribe-time check on that day.
static SUBSCRIBE_SCOPE_REFUSED: AtomicU64 = AtomicU64::new(0);

/// Distinct refused sets remembered per day for the log de-duplication.
/// A day's selection normally settles on one set; a flapping one moves
/// between a few. Past this many distinct sets in one day the OLDEST is
/// forgotten (a ring), so a set refused again after this many other sets
/// logs its `error!` once more: the memory stays fixed and a refusal is
/// never silenced, at the cost of a repeat line in that rare case.
const SUBSCRIBE_SCOPE_LOGGED_SETS: usize = 16;

/// The refused-set fingerprints already logged at `error!` on one day.
/// Fixed size, no allocation.
#[derive(Debug)]
struct LoggedSets {
    /// The IST day (`YYYYMMDD`) the fingerprints belong to, 0 before any.
    day: u32,
    /// Remembered fingerprints; slots `0..len` are in use.
    sets: [u64; SUBSCRIBE_SCOPE_LOGGED_SETS],
    /// Slots in use.
    len: usize,
    /// The slot the next new fingerprint replaces once every slot is used.
    next: usize,
}

impl LoggedSets {
    const EMPTY: Self = Self {
        day: 0,
        sets: [0; SUBSCRIBE_SCOPE_LOGGED_SETS],
        len: 0,
        next: 0,
    };

    /// Records `fingerprint` for `day` and says whether it is new that day
    /// (so its `error!` is due). A new day forgets every earlier set.
    /// O([`SUBSCRIBE_SCOPE_LOGGED_SETS`]), no allocation.
    fn first_time(&mut self, day: u32, fingerprint: u64) -> bool {
        if self.day != day {
            *self = Self::EMPTY;
            self.day = day;
        }
        if self
            .sets
            .get(..self.len)
            .is_some_and(|held| held.contains(&fingerprint))
        {
            return false;
        }
        if let Some(slot) = self.sets.get_mut(self.next) {
            *slot = fingerprint;
        }
        self.len = (self.len + 1).min(SUBSCRIBE_SCOPE_LOGGED_SETS);
        self.next = (self.next + 1) % SUBSCRIBE_SCOPE_LOGGED_SETS;
        true
    }
}

/// The refused sets already logged at `error!` today. Taken once per attach
/// attempt, cold; never held across the log call.
static SUBSCRIBE_SCOPE_LOGGED: std::sync::Mutex<LoggedSets> =
    std::sync::Mutex::new(LoggedSets::EMPTY);

/// splitmix64 finaliser: spreads one word over all 64 bits. Pure, O(1).
const fn mix64(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// An order-independent fingerprint of one day's refused set: the day mixed
/// in, then the wrapping sum of each refused composite key's mix. Never 0
/// for a non-empty set (0 means "nothing logged"). Pure, O(refused), no
/// allocation.
fn refusal_fingerprint(report: &SubscribeScopeReport, today_ymd: u32) -> u64 {
    if report.refused.is_empty() {
        return 0;
    }
    let sum = report.refused.iter().fold(0_u64, |acc, i| {
        acc.wrapping_add(mix64(
            i.security_id ^ (u64::from(i.segment.binary_code()) << 56),
        ))
    });
    (mix64(u64::from(today_ymd)) ^ sum).max(1)
}

/// Logs, counts and remembers one subscribe-time check. A refused set is one
/// coded `error!` (`EXPIRY-SCOPE-01`, log only) the first time that exact set
/// is refused that day; the same set refused again on a later attach attempt
/// (the attach retries every few seconds through the morning) is `debug!`,
/// while the counter still counts every refusal, also when the selection
/// flaps between sets (A, B, A logs A once). The memory is a fixed ring of
/// [`SUBSCRIBE_SCOPE_LOGGED_SETS`] fingerprints per day. A clean check is
/// `debug!`.
// TEST-EXEMPT: logging + metrics side effects over the unit-tested report; the day memory it writes is tested through `subscribe_refused_for_day`, the de-duplication through `test_refusal_fingerprint_*`.
pub fn record_subscribe_expiry_scope(report: &SubscribeScopeReport, today_ymd: u32) {
    let refused = report.refused.len() as u64;
    if SUBSCRIBE_SCOPE_DAY.swap(today_ymd, Ordering::AcqRel) != today_ymd {
        SUBSCRIBE_SCOPE_REFUSED.store(refused, Ordering::Release);
    } else {
        SUBSCRIBE_SCOPE_REFUSED.fetch_max(refused, Ordering::AcqRel);
    }
    metrics::gauge!(SUBSCRIBE_CHECKED_GAUGE).set(report.checked as f64);
    let fingerprint = refusal_fingerprint(report, today_ymd);
    let repeat = fingerprint != 0
        && !SUBSCRIBE_SCOPE_LOGGED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .first_time(today_ymd, fingerprint);
    // Counted here, beside the coded `error!` below that reports a new
    // refused set (the loss-counter visibility guard reads that pairing).
    metrics::counter!(SUBSCRIBE_REFUSED_COUNTER).increment(refused);
    if repeat {
        debug!(
            refused,
            "expiry scope: the same contracts were refused again on this attach attempt"
        );
    } else if refused > 0 {
        error!(
            code = ErrorCode::ExpiryScope01OffExpiry.code_str(),
            stage = "subscribe",
            refused,
            off_expiry = report.off_expiry,
            expired = report.expired,
            unknown = report.unknown,
            checked = report.checked,
            sample = report.sample.as_deref().unwrap_or(""),
            "EXPIRY-SCOPE-01: the contract selection held contracts outside their underlying's \
             current expiry; they were REFUSED and will not be subscribed"
        );
    } else {
        debug!(
            checked = report.checked,
            "expiry scope: every selected contract is on its underlying's current expiry"
        );
    }
}

/// The refusal count the subscribe-time check recorded for `today_ymd`, or
/// `None` when this process has not checked that day.
#[must_use]
pub fn subscribe_refused_for_day(today_ymd: u32) -> Option<u64> {
    (SUBSCRIBE_SCOPE_DAY.load(Ordering::Acquire) == today_ymd)
        .then(|| SUBSCRIBE_SCOPE_REFUSED.load(Ordering::Acquire))
}

// ---------------------------------------------------------------------------
// Layer 2: the daily check over today's stored candles
// ---------------------------------------------------------------------------

/// One distinct `(security_id, segment, contract)` row of `candles_1m`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CandleContractRow {
    /// `security_id` as stored.
    pub security_id: i64,
    /// Segment name (`NSE_FNO`, `BSE_FNO`).
    pub segment: String,
    /// Stored contract name; `None` when the column is NULL or empty.
    pub contract: Option<String>,
}

/// The daily read: today's distinct derivative contracts of feed `dhan` in
/// `candles_1m` (`NSE_FNO`, `BSE_FNO`, `MCX_COMM`), at most
/// [`EXPIRY_SCOPE_MAX_ROWS`] + 1 rows (one more than the cap, so a capped read
/// is detectable). Pure.
#[must_use]
pub fn expiry_scope_sql(day: NaiveDate) -> String {
    format!(
        "select distinct security_id, segment, contract from {} where ts in '{}' \
         and feed = '{}' and segment in ('NSE_FNO', 'BSE_FNO', 'MCX_COMM') limit {}",
        TfIndex::M1.table_name(),
        day.format("%Y-%m-%d"),
        Feed::Dhan.as_str(),
        EXPIRY_SCOPE_MAX_ROWS + 1
    )
}

/// Parses QuestDB's `/exec` answer to [`expiry_scope_sql`]. A row whose id is
/// not an integer is KEPT with id `-1` (and a missing segment as an empty
/// string), so the classifier counts it as `unresolved` instead of it
/// silently vanishing. `Err` when the body has no `dataset` array. Pure,
/// O(rows).
///
/// # Errors
/// The body is not JSON or carries no `dataset` array.
pub fn parse_candle_contract_rows(body: &str) -> Result<Vec<CandleContractRow>, String> {
    let value: serde_json::Value =
        serde_json::from_str(body).map_err(|_| "response is not valid JSON".to_owned())?;
    let dataset = value
        .get("dataset")
        .and_then(|d| d.as_array())
        .ok_or_else(|| "response has no `dataset` array".to_owned())?;
    let mut rows = Vec::with_capacity(dataset.len());
    for row in dataset {
        let Some(cols) = row.as_array() else {
            continue;
        };
        let security_id = match cols.first() {
            Some(serde_json::Value::String(s)) => s.trim().parse::<i64>().unwrap_or(-1),
            Some(other) => other.as_i64().unwrap_or(-1),
            None => -1,
        };
        let segment = cols
            .get(1)
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_owned();
        let contract = cols
            .get(2)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        rows.push(CandleContractRow {
            security_id,
            segment,
            contract,
        });
    }
    Ok(rows)
}

/// What the daily check counted. Every count is of DISTINCT contracts
/// (composite key), so a contract stored under two names counts once.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExpiryScopeCounts {
    /// Distinct rows the read returned.
    pub rows_read: usize,
    /// Contracts whose expiry was judged.
    pub contracts_checked: usize,
    /// Judged contracts on a live expiry that is not the current one.
    pub off_expiry: usize,
    /// Judged contracts whose expiry is before the day.
    pub expired: usize,
    /// Contracts with at least one candle carrying no name.
    pub unlabelled: usize,
    /// Contracts whose underlying has no real expiry in the contract file.
    pub unknown_underlying: usize,
    /// Contracts with a stored name that does not parse (judged from the
    /// contract file when it lists them).
    pub malformed_labels: usize,
    /// Contracts whose stored name(s) disagree with the contract file, or
    /// with each other.
    pub label_mismatch: usize,
    /// Contracts with no usable name (none, or one that does not parse) that
    /// the contract file does not list, and rows with an unusable id or
    /// segment.
    pub unresolved: usize,
}

impl ExpiryScopeCounts {
    /// `off_expiry + expired`.
    #[must_use]
    pub const fn violations(&self) -> usize {
        self.off_expiry.saturating_add(self.expired)
    }

    /// Contracts that could not be judged.
    #[must_use]
    pub const fn unverifiable(&self) -> usize {
        self.unknown_underlying.saturating_add(self.unresolved)
    }
}

/// One stored contract name that parsed as either an option or a future.
/// Derives `Ord` so the per-key worst-name choice is a maximum under a total
/// order and therefore never depends on SQL row order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum ParsedStoredName<'a> {
    /// Option label: `(trimmed underlying, expiry_ymd, strike in paise, leg)`.
    Option(&'a str, u32, i64, &'a str),
    /// Future label: `(trimmed underlying, expiry_ymd)`.
    Future(&'a str, u32),
}

fn parse_stored_name(name: &str) -> Option<ParsedStoredName<'_>> {
    if let Some(p) = parse_contract_label(name) {
        return Some(ParsedStoredName::Option(
            p.underlying.trim(),
            p.expiry_ymd,
            p.strike_paise,
            p.leg,
        ));
    }
    parse_future_label(name).map(|p| ParsedStoredName::Future(p.underlying.trim(), p.expiry_ymd))
}

#[derive(Clone, Copy)]
enum ArtifactRow<'a> {
    Option(&'a ContractRow),
    Future(&'a ContractRow),
}

#[derive(Default)]
struct KeyState<'a> {
    any_unlabelled: bool,
    malformed: bool,
    /// The parsed name kept for the key, with its [`name_severity`] and the
    /// stored name it came from: the MAXIMUM of `(severity, parsed, name)`
    /// over the key's rows. A maximum under a total order does not depend on
    /// the row order (`select distinct` has none), so a contract the file
    /// does not list, stored under one current and one off-expiry/expired
    /// name, is judged by the offending one whichever row comes first.
    parsed: Option<(u8, ParsedStoredName<'a>, &'a str)>,
    /// At least two distinct parsed names were seen. Order-independent: the
    /// kept name is one of the seen ones, so a second distinct name always
    /// differs from it when it arrives.
    conflicting: bool,
    /// The smallest stored name (a total order), the audit sample for a
    /// contract the file lists.
    min_name: Option<&'a str>,
}

/// How bad a stored name is as the evidence for a contract the file does not
/// list: 3 expired, 2 off its underlying's current expiry, 1 underlying with
/// no judged expiry / unauthorized future underlying, 0 current. Any offending
/// name therefore wins over a current one. Pure, O(1).
fn name_severity(
    index: &ExpiryIndex<'_>,
    segment: ExchangeSegment,
    parsed: ParsedStoredName<'_>,
    today_ymd: u32,
) -> u8 {
    match parsed {
        ParsedStoredName::Option(underlying, expiry, _, _) => {
            if expiry < today_ymd {
                return 3;
            }
            match index.is_admitted_option_expiry_by_name(segment, underlying, expiry) {
                Some(false) => 2,
                Some(true) => 0,
                None => 1,
            }
        }
        ParsedStoredName::Future(underlying, expiry) => {
            if expiry < today_ymd {
                3
            } else {
                match index.is_admitted_future_expiry_by_name(segment, underlying, expiry) {
                    Some(false) => 2,
                    Some(true) => 0,
                    None => 1,
                }
            }
        }
    }
}

fn judge_option_admitted(
    expiry: u32,
    admitted: Option<bool>,
    today_ymd: u32,
    counts: &mut ExpiryScopeCounts,
) -> bool {
    if expiry < today_ymd {
        counts.contracts_checked += 1;
        counts.expired += 1;
        true
    } else {
        match admitted {
            None => {
                counts.unknown_underlying += 1;
                false
            }
            Some(is_admitted) => {
                counts.contracts_checked += 1;
                let off = !is_admitted;
                if off {
                    counts.off_expiry += 1;
                }
                off
            }
        }
    }
}

/// Judges every stored contract. Returns the counts and the name of the
/// lowest-keyed offender (off-expiry or expired), for the audit row. The
/// result does not depend on the row order: every per-key choice is a
/// maximum or minimum under a total order. Pure, O(rows), one index probe
/// per parsed name and per contract.
#[must_use]
pub fn classify_candle_contracts(
    rows: &[CandleContractRow],
    index: &ExpiryIndex<'_>,
    today_ymd: u32,
) -> (ExpiryScopeCounts, Option<String>) {
    classify_candle_contracts_with_policy(rows, index, today_ymd, index.policy)
}

/// [`classify_candle_contracts`] parameterized by [`UniverseSelectionPolicy`]
/// (Wave 53 Quote 73). Pure, O(rows).
#[must_use]
pub fn classify_candle_contracts_with_policy(
    rows: &[CandleContractRow],
    index: &ExpiryIndex<'_>,
    today_ymd: u32,
    policy: UniverseSelectionPolicy,
) -> (ExpiryScopeCounts, Option<String>) {
    let mut counts = ExpiryScopeCounts {
        rows_read: rows.len(),
        ..ExpiryScopeCounts::default()
    };
    let mut keys: HashMap<ContractKey, KeyState<'_>> = HashMap::with_capacity(rows.len());
    for row in rows {
        let segment = tickvault_common::segment::segment_str_to_code(row.segment.trim())
            .and_then(ExchangeSegment::from_byte);
        let (Ok(id), Some(segment)) = (u64::try_from(row.security_id), segment) else {
            counts.unresolved += 1;
            continue;
        };
        let state = keys.entry((id, segment)).or_default();
        let Some(name) = row.contract.as_deref() else {
            state.any_unlabelled = true;
            continue;
        };
        if state.min_name.is_none_or(|held| name < held) {
            state.min_name = Some(name);
        }
        match parse_stored_name(name) {
            None => state.malformed = true,
            Some(seen) => {
                let ranked = (name_severity(index, segment, seen, today_ymd), seen, name);
                match state.parsed {
                    None => state.parsed = Some(ranked),
                    Some(held) => {
                        if held.1 != seen {
                            state.conflicting = true;
                        }
                        if ranked > held {
                            state.parsed = Some(ranked);
                        }
                    }
                }
            }
        }
    }
    let mut worst: Option<(ContractKey, String)> = None;
    for (key, state) in &keys {
        if state.any_unlabelled {
            counts.unlabelled += 1;
        }
        if state.malformed {
            counts.malformed_labels += 1;
        }
        // An id the file lists on two different contracts (or both a live
        // option and a live future): which one the vendor streamed is unknown,
        // so it is never judged (unresolved).
        if index.ambiguous.contains(key) || index.futures_ambiguous.contains(key) {
            counts.unresolved += 1;
            continue;
        }
        let artifact = index
            .by_key
            .get(key)
            .copied()
            .map(ArtifactRow::Option)
            .or_else(|| {
                index
                    .futures_by_key
                    .get(key)
                    .copied()
                    .map(ArtifactRow::Future)
            });
        // A file-listed unauthorized future (`BSE BANKEX`, `BSE FUTSTK`,
        // `*NSETEST*`, unauthorized MCX `CARDAMOM`/`GOLDMINI`, blank/control
        // underlying, or paused tier) must fail closed unless the key resolved
        // to an unambiguous live authorized contract; otherwise a forged/mismatched
        // `-FUT` label carrying an active underlying would fall through to the
        // unlisted-name path and read Clean.
        let resolved_live_authorized = match artifact {
            Some(ArtifactRow::Option(row)) => {
                authorized_option_segment_with_policy(row, policy).is_some()
                    && counts_as_a_leg(row, today_ymd)
            }
            Some(ArtifactRow::Future(row)) => {
                counts_as_a_future_with_policy(row, today_ymd, policy)
                    && index.is_admitted_future_expiry(row, key.1)
            }
            None => false,
        };
        if index.unauthorized_futures.contains(key) && !resolved_live_authorized {
            counts.unresolved += 1;
            continue;
        }
        // The file is the truth when it lists the contract; a stored name is
        // used only for a contract the file does not list. The whole name (and
        // its option vs future class) is compared, so an option key carrying a
        // `-FUT` label or a future key carrying a `-CE`/`-PE` label is a
        // mismatch even when the expiry agrees.
        let parsed = state.parsed.map(|(_, p, _)| p);
        let offends = match (artifact, parsed) {
            (Some(ArtifactRow::Option(row)), parsed) => {
                let truth = ParsedStoredName::Option(row.u.trim(), row.e, row.s, row.l.as_str());
                if state.conflicting || parsed.is_some_and(|p| p != truth) {
                    counts.label_mismatch += 1;
                }
                let admitted = authorized_option_segment_with_policy(row, policy)
                    .and_then(|seg| index.is_admitted_option_expiry(row, seg));
                judge_option_admitted(row.e, admitted, today_ymd, &mut counts)
            }
            (Some(ArtifactRow::Future(row)), parsed) => {
                let truth = ParsedStoredName::Future(row.u.trim(), row.e);
                if state.conflicting || parsed.is_some_and(|p| p != truth) {
                    counts.label_mismatch += 1;
                }
                counts.contracts_checked += 1;
                if row.e < today_ymd {
                    counts.expired += 1;
                    true
                } else if !index.is_admitted_future_expiry(row, key.1) {
                    counts.off_expiry += 1;
                    true
                } else {
                    false
                }
            }
            // Judged by the worst of its names (see `KeyState::parsed`).
            (None, Some(ParsedStoredName::Option(underlying, expiry, _, _))) => {
                if state.conflicting {
                    counts.label_mismatch += 1;
                }
                judge_option_admitted(
                    expiry,
                    index.is_admitted_option_expiry_by_name(key.1, underlying, expiry),
                    today_ymd,
                    &mut counts,
                )
            }
            (None, Some(ParsedStoredName::Future(underlying, expiry))) => {
                if state.conflicting {
                    counts.label_mismatch += 1;
                }
                if expiry < today_ymd {
                    counts.contracts_checked += 1;
                    counts.expired += 1;
                    true
                } else {
                    match index.is_admitted_future_expiry_by_name(key.1, underlying, expiry) {
                        Some(true) => {
                            counts.contracts_checked += 1;
                            false
                        }
                        Some(false) => {
                            counts.contracts_checked += 1;
                            counts.off_expiry += 1;
                            true
                        }
                        None => {
                            counts.unresolved += 1;
                            false
                        }
                    }
                }
            }
            (None, None) => {
                counts.unresolved += 1;
                false
            }
        };
        if offends
            && worst
                .as_ref()
                .is_none_or(|(held, _)| sort_key(*key) < sort_key(*held))
        {
            // A contract the file does not list is named by the name it was
            // judged by; one the file lists by its smallest stored name. Both
            // are total-order choices, so the sample is order-independent.
            let judged_by = state
                .parsed
                .filter(|_| artifact.is_none())
                .map(|(_, _, n)| n);
            let name = match (judged_by.or(state.min_name), artifact) {
                (Some(n), _) => n.to_owned(),
                (None, Some(ArtifactRow::Option(row))) => {
                    contract_label(&row.u, row.e, row.s, &row.l)
                }
                (None, Some(ArtifactRow::Future(row))) => future_label(&row.u, row.e),
                (None, None) => format!("security_id {}", key.0),
            };
            worst = Some((*key, name));
        }
    }
    (counts, worst.map(|(_, name)| name))
}

/// A total order on a composite key (`ExchangeSegment` is not `Ord`): the
/// segment's wire code, then the id.
fn sort_key(key: ContractKey) -> (u8, u64) {
    (key.1.binary_code(), key.0)
}

/// The outcome of one daily check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExpiryScopeVerdict {
    /// Every stored contract was judged and is on its current expiry.
    Clean,
    /// At least one stored contract is expired or off its current expiry.
    Violation,
    /// The check could not vouch for the whole day.
    Partial,
}

impl ExpiryScopeVerdict {
    /// The `verdict` SYMBOL value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Clean => "clean",
            Self::Violation => "violation",
            Self::Partial => "partial",
        }
    }
}

/// What one daily check classifies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExpiryScopeInputs {
    /// Today's contract file was read.
    pub artifact_read: bool,
    /// The `candles_1m` read succeeded.
    pub rows_read_ok: bool,
    /// The read returned more than [`EXPIRY_SCOPE_MAX_ROWS`] rows.
    pub truncated: bool,
    /// Why the live side was not final and saved when the read ran
    /// ([`readiness_reason`]); `None` when it was.
    pub live_not_final: Option<&'static str>,
    /// The counts (all zero when either read failed).
    pub counts: ExpiryScopeCounts,
}

/// Classifies one daily check. Pure, O(1). See the module table. A real
/// violation is reported even when other rows could not be judged; a read
/// failure or a missing file is never `clean`.
#[must_use]
pub const fn classify_expiry_scope(i: ExpiryScopeInputs) -> (ExpiryScopeVerdict, &'static str) {
    if !i.artifact_read {
        return (ExpiryScopeVerdict::Partial, "artifact_missing");
    }
    if !i.rows_read_ok {
        return (ExpiryScopeVerdict::Partial, "read_failed");
    }
    let c = i.counts;
    match (c.expired > 0, c.off_expiry > 0) {
        (true, true) => return (ExpiryScopeVerdict::Violation, "expired_and_off_expiry"),
        (true, false) => return (ExpiryScopeVerdict::Violation, "expired"),
        (false, true) => return (ExpiryScopeVerdict::Violation, "off_expiry"),
        (false, false) => {}
    }
    if let Some(reason) = i.live_not_final {
        return (ExpiryScopeVerdict::Partial, reason);
    }
    if i.truncated {
        return (ExpiryScopeVerdict::Partial, "row_cap_hit");
    }
    if c.rows_read == 0 || c.contracts_checked == 0 {
        return (ExpiryScopeVerdict::Partial, "no_rows");
    }
    if c.unverifiable() > 0 {
        return (ExpiryScopeVerdict::Partial, "unverifiable_rows");
    }
    if c.label_mismatch > 0 {
        return (ExpiryScopeVerdict::Partial, "label_mismatch");
    }
    if c.malformed_labels > 0 {
        return (ExpiryScopeVerdict::Partial, "malformed_labels");
    }
    if c.unlabelled > 0 {
        return (ExpiryScopeVerdict::Partial, "unlabelled_rows");
    }
    (ExpiryScopeVerdict::Clean, "all_current_expiry")
}

/// The `partial` reason for a live side that was not final and saved when
/// the daily read ran, or `None` when every candle of the session was sealed
/// (`Final`) and readable (`Applied`). A `Frozen` or `Moving` floor, or an
/// unknown one, means a bucket after the floor may be unsealed, so a contract
/// that traded only there can be missing from the read. Pure, total, O(1).
#[must_use]
pub const fn readiness_reason(readiness: LiveReadiness) -> Option<&'static str> {
    match (readiness.durability, readiness.completeness) {
        (Durability::NotReady(DhanLiveXverifyNotReady::SealsPending), _) => Some("seals_pending"),
        (Durability::NotReady(DhanLiveXverifyNotReady::SealSpillParked), _) => {
            Some("seal_spill_parked")
        }
        (Durability::NotReady(DhanLiveXverifyNotReady::NotApplied), _) => Some("live_not_applied"),
        (Durability::NotReady(DhanLiveXverifyNotReady::CompletenessUnknown), _) => {
            Some("live_not_final")
        }
        (Durability::Applied, Completeness::Final) => None,
        (Durability::Applied, _) => Some("live_not_final"),
    }
}

/// Seconds to sleep before today's check: 0 when the check time has already
/// passed, so a process started after 15:50 IST on a trading day (a restart
/// in the evening, an evening-drain planned restart) still checks that day
/// instead of skipping it. Each run is its own row (`ts` is in the DEDUP
/// key), so a second process the same day adds a later row, never replaces
/// one. Pure.
#[must_use]
pub const fn secs_until_expiry_scope_check(now_secs_of_day_ist: u32) -> u64 {
    EXPIRY_SCOPE_CHECK_SECS_OF_DAY_IST.saturating_sub(now_secs_of_day_ist) as u64
}

/// Session-extended IST second when the post-MCX Choice B expiry-scope and
/// contract-clock audit runs for regular trading day `session_day` (Wave 47,
/// RT3-M3): `mcx_persist_end_secs_of_day_ist(session_day) + 300` (`23:39`
/// summer / `00:04 D+1` = `86_640` winter session-secs), so evening-only MCX
/// candles and MCX closing times are audited live. Pure, O(1).
#[must_use]
pub fn post_mcx_expiry_scope_check_secs(session_day: NaiveDate) -> u32 {
    tickvault_common::session_window::mcx_persist_end_secs_of_day_ist(session_day)
        .saturating_add(300)
}

/// Seconds to wait from `now_session_secs` (seconds since `session_day`'s IST
/// midnight, past `86_400` after midnight) until
/// [`post_mcx_expiry_scope_check_secs`]. Returns `0` once due. Pure, O(1).
#[must_use]
pub fn secs_until_post_mcx_expiry_scope_check(
    session_day: NaiveDate,
    now_session_secs: u32,
) -> u64 {
    u64::from(post_mcx_expiry_scope_check_secs(session_day).saturating_sub(now_session_secs))
}

/// Seconds past the next IST midnight after a day the daily loop already
/// handled, at which the loop wakes for the following day.
pub const EXPIRY_SCOPE_NEXT_DAY_MARGIN_SECS: u64 = 5;

/// Seconds the daily loop sleeps after handling the IST day that contains
/// `checked_ist_nanos` (any instant of that day; the loop passes the instant
/// it read before the run), when the clock now reads `now_ist_nanos`: until
/// [`EXPIRY_SCOPE_NEXT_DAY_MARGIN_SECS`] past the end of THAT day, and 0 when
/// that point has already passed (a run that crossed midnight), so the next
/// day is never skipped. Before (2026-10-28 review), the sleep ran to the
/// midnight after the run ended, which skipped the next day whenever the run
/// crossed one. Pure, O(1).
#[must_use]
pub const fn secs_until_after_checked_day(checked_ist_nanos: i64, now_ist_nanos: i64) -> u64 {
    let day_start = checked_ist_nanos.saturating_sub(checked_ist_nanos.rem_euclid(NANOS_PER_DAY));
    let wake = day_start
        .saturating_add(NANOS_PER_DAY)
        .saturating_add(EXPIRY_SCOPE_NEXT_DAY_MARGIN_SECS as i64 * NANOS_PER_SEC);
    let left = wake.saturating_sub(now_ist_nanos);
    if left <= 0 {
        0
    } else {
        // Round up so the wake never lands a fraction before the target.
        (left as u64).div_ceil(NANOS_PER_SEC as u64)
    }
}

/// `YYYYMMDD` of an IST date. Pure.
#[must_use]
pub fn ymd_of(day: NaiveDate) -> u32 {
    let year = u32::try_from(day.year()).unwrap_or(0);
    year.saturating_mul(10_000)
        .saturating_add(day.month() * 100)
        .saturating_add(day.day())
}

/// Registers every series at 0 so the first sample is a real baseline.
pub fn pre_register_expiry_scope_metrics() {
    tickvault_storage::ilp_overflow::register_given_up_rows(
        tickvault_storage::expiry_scope_audit_persistence::EXPIRY_SCOPE_AUDIT_TABLE,
    );
    metrics::counter!(SUBSCRIBE_REFUSED_COUNTER).increment(0);
    metrics::gauge!(SUBSCRIBE_CHECKED_GAUGE).set(0.0);
    for verdict in [
        ExpiryScopeVerdict::Clean,
        ExpiryScopeVerdict::Violation,
        ExpiryScopeVerdict::Partial,
    ] {
        metrics::counter!(DAILY_RUNS_COUNTER, "verdict" => verdict.as_str()).increment(0);
    }
    for gauge in [
        DAILY_OFF_EXPIRY_GAUGE,
        DAILY_EXPIRED_GAUGE,
        DAILY_UNLABELLED_GAUGE,
    ] {
        metrics::gauge!(gauge).set(0.0);
    }
}

/// The wall clock, UTC epoch nanos. Named `wall_now_...` on purpose (B3
/// review, 2026-11-13): the clocked task's functions take their clock as a
/// parameter named `now_utc_nanos`. If this function had that name too, a
/// refactor that dropped the parameter would still compile, the call would
/// bind here, and the task would read the wall clock again with every test
/// still green. With distinct names, a dropped parameter fails to compile.
fn wall_now_utc_nanos() -> i64 {
    chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
}

fn ist_date_of(ist_nanos: i64) -> Option<NaiveDate> {
    chrono::DateTime::from_timestamp(ist_nanos.div_euclid(NANOS_PER_SEC), 0)
        .map(|dt| dt.date_naive())
}

fn secs_of_day(ist_nanos: i64) -> u32 {
    u32::try_from(ist_nanos.rem_euclid(NANOS_PER_DAY) / NANOS_PER_SEC).unwrap_or(0)
}

/// Spawns the daily check on its own task (never the frame drain), reading
/// the wall clock. Returns the task handle.
// TEST-EXEMPT: tokio::spawn wrapper over the unit-tested pure parts (parse_contract_label, build_expiry_index, classify_candle_contracts, classify_expiry_scope, expiry_scope_sql, parse_candle_contract_rows, secs_until_expiry_scope_check, secs_until_after_checked_day); spawn site pinned by test_main_wires_spawn_expiry_scope_check; the task body is driven end to end through spawn_expiry_scope_check_with_clock in tests/cov_xvs_expiry_spawn.rs.
pub fn spawn_expiry_scope_check(
    questdb: QuestDbConfig,
    calendar: Arc<TradingCalendar>,
) -> tokio::task::JoinHandle<()> {
    spawn_expiry_scope_check_with_clock(questdb, calendar, wall_now_utc_nanos)
}

/// [`spawn_expiry_scope_check`] with the clock passed in: `now_utc_nanos`
/// returns the current UTC epoch nanos and is read at every point the task
/// reads the time (today's date, the wait to 15:50 IST, the readiness wait's
/// sleep to the live-final instant, the sleep past the checked day, and the
/// row's `checked_at`). Production passes the wall
/// clock; a test passes a fixed weekday and a fixed weekend instant, so the
/// run path and the weekend path both run on every test run instead of only
/// on the IST weekday CI happens to start on (B3 review, 2026-11-13: the
/// production coverage floor depended on it). The sleeps are tokio sleeps
/// either way. O(1) per call.
// TEST-EXEMPT: tokio::spawn wrapper; driven end to end with a fixed clock (weekday and weekend) by tests/cov_xvs_expiry_spawn.rs.
pub fn spawn_expiry_scope_check_with_clock<C>(
    questdb: QuestDbConfig,
    calendar: Arc<TradingCalendar>,
    now_utc_nanos: C,
) -> tokio::task::JoinHandle<()>
where
    C: Fn() -> i64 + Send + Sync + 'static,
{
    pre_register_expiry_scope_metrics();
    tokio::spawn(async move {
        tickvault_storage::expiry_scope_audit_persistence::ensure_expiry_scope_audit_table(
            &questdb,
        )
        .await;
        run_boot_post_mcx_check_if_due(&questdb, &calendar, &now_utc_nanos).await;
        loop {
            let now_ist = now_utc_nanos().saturating_add(IST_UTC_OFFSET_NANOS);
            let today = ist_date_of(now_ist);
            // A session day, Muhurat included (operator Quote 49, B3
            // review 2026-11-13): `is_trading_day` is false for a Muhurat
            // session on a weekend or a holiday, so that day's candles were
            // never checked and no row was written.
            let session_day = today.is_some_and(|d| calendar.is_session_day(d));
            if let (true, Some(day)) = (session_day, today) {
                let wait = secs_until_expiry_scope_check(secs_of_day(now_ist));
                tokio::time::sleep(Duration::from_secs(wait)).await;
                run_one_check(&questdb, day, now_ist, &now_utc_nanos).await;
                run_post_mcx_check_if_trading(&questdb, &calendar, day, now_ist, &now_utc_nanos)
                    .await;
            }
            // Sleep to just past the END of the day this iteration looked at
            // (a multi-day process), measured from that day, never from the
            // clock after the run: a run that crossed IST midnight (an
            // evening restart that began close to it) must not skip the next
            // day, so the sleep is then 0 and the next iteration takes it.
            let after = now_utc_nanos().saturating_add(IST_UTC_OFFSET_NANOS);
            let secs = secs_until_after_checked_day(now_ist, after);
            tokio::time::sleep(Duration::from_secs(secs)).await;
        }
    })
}

async fn read_candle_contracts(
    questdb: &QuestDbConfig,
    day: NaiveDate,
) -> Result<Vec<CandleContractRow>, String> {
    let client =
        tickvault_storage::http_client::build_probe_client(EXPIRY_SCOPE_QUERY_TIMEOUT_SECS)
            .map_err(|e| format!("client build: {e}"))?;
    let url = format!("http://{}:{}/exec", questdb.host, questdb.http_port);
    let sql = expiry_scope_sql(day);
    let resp = tokio::time::timeout(
        Duration::from_secs(EXPIRY_SCOPE_QUERY_TIMEOUT_SECS),
        client.get(&url).query(&[("query", sql.as_str())]).send(),
    )
    .await
    .map_err(|_| "timeout".to_owned())?
    .map_err(|e| format!("request: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("status {status}"));
    }
    let body = resp.text().await.map_err(|e| format!("body: {e}"))?;
    parse_candle_contract_rows(&body)
}

async fn run_one_check(
    questdb: &QuestDbConfig,
    day: NaiveDate,
    day_ist_nanos: i64,
    now_utc_nanos: &(impl Fn() -> i64 + Sync),
) {
    run_one_check_for_pass(questdb, day, day_ist_nanos, now_utc_nanos, false).await;
}

async fn run_one_check_for_pass(
    questdb: &QuestDbConfig,
    day: NaiveDate,
    day_ist_nanos: i64,
    now_utc_nanos: &(impl Fn() -> i64 + Sync),
    is_post_mcx: bool,
) {
    let today_ymd = ymd_of(day);
    // The same three barriers the 1-minute cross-check waits for: today's
    // candles sealed, drained and applied. Pass 2 (`is_post_mcx = true`) waits
    // for the MCX close seal rather than NSE's 15:45/15:49 floor. The read
    // runs either way (a violation found is real); a live side that is not
    // final is never `clean`.
    // The wait reads this task's clock too (B3 review, 2026-11-13), so its
    // sleep to the live-final instant follows an injected clock in tests.
    let now_unix_secs = || now_utc_nanos().div_euclid(NANOS_PER_SEC);
    let readiness = crate::dhan_live_crossverify_boot::live_side_readiness_with_clock_for_pass(
        &format!("http://{}:{}/exec", questdb.host, questdb.http_port),
        day,
        day_ist_nanos.saturating_sub(day_ist_nanos.rem_euclid(NANOS_PER_DAY)),
        tokio::time::Instant::now() + Duration::from_secs(EXPIRY_SCOPE_READINESS_WAIT_SECS),
        &now_unix_secs,
        is_post_mcx,
    )
    .await;
    let live_not_final = readiness_reason(readiness);
    let date = day.format("%Y-%m-%d").to_string();
    let artifact = tokio::task::spawn_blocking(move || {
        crate::dhan_contract_universe::read_contract_artifact(&date).map_err(|e| e.to_string())
    })
    .await
    .unwrap_or_else(|e| Err(format!("artifact read task: {e}")));
    let mut reads = 0_u32;
    let rows = loop {
        reads += 1;
        match read_candle_contracts(questdb, day).await {
            Ok(rows) => break Ok(rows),
            Err(err) if reads >= EXPIRY_SCOPE_MAX_READS => break Err(err),
            Err(_) => {
                tokio::time::sleep(Duration::from_secs(EXPIRY_SCOPE_READ_SPACING_SECS)).await;
            }
        }
    };
    // The closing-time check of the same evening: one more bounded read of
    // `ticks`, its answer in this row's `clock_*` columns.
    let contracts = artifact.as_ref().ok().map(|rows| rows.as_slice());
    let clock = crate::contract_clock_check::check_closing_times(questdb, day, contracts).await;
    let read_error = rows.as_ref().err().cloned();
    let artifact_error = artifact.as_ref().err().cloned();
    let policy = installed_universe_policy();
    let (inputs, sample) = match (artifact, rows) {
        (Ok(contracts), Ok(rows)) => tokio::task::spawn_blocking(move || {
            let truncated = rows.len() > EXPIRY_SCOPE_MAX_ROWS;
            let index = build_expiry_index_with_policy(&contracts, today_ymd, policy);
            let (counts, sample) =
                classify_candle_contracts_with_policy(&rows, &index, today_ymd, policy);
            (
                ExpiryScopeInputs {
                    artifact_read: true,
                    rows_read_ok: true,
                    truncated,
                    live_not_final,
                    counts,
                },
                sample,
            )
        })
        .await
        .unwrap_or((
            ExpiryScopeInputs {
                artifact_read: true,
                rows_read_ok: false,
                truncated: false,
                live_not_final,
                counts: ExpiryScopeCounts::default(),
            },
            None,
        )),
        (artifact, rows) => (
            ExpiryScopeInputs {
                artifact_read: artifact.is_ok(),
                rows_read_ok: rows.is_ok(),
                truncated: false,
                live_not_final,
                counts: ExpiryScopeCounts::default(),
            },
            None,
        ),
    };
    let (verdict, reason) = classify_expiry_scope(inputs);
    let c = inputs.counts;
    let to_i64 = |n: usize| i64::try_from(n).unwrap_or(i64::MAX);
    let row = ExpiryScopeRow {
        checked_at_ist_nanos: now_utc_nanos().saturating_add(IST_UTC_OFFSET_NANOS),
        day_ist_nanos,
        feed: Feed::Dhan,
        verdict: verdict.as_str(),
        reason,
        rows_read: if inputs.rows_read_ok {
            to_i64(c.rows_read)
        } else {
            -1
        },
        contracts_checked: to_i64(c.contracts_checked),
        off_expiry: to_i64(c.off_expiry),
        expired: to_i64(c.expired),
        unlabelled: to_i64(c.unlabelled),
        unknown_underlying: to_i64(c.unknown_underlying),
        malformed_labels: to_i64(c.malformed_labels),
        label_mismatch: to_i64(c.label_mismatch),
        unresolved: to_i64(c.unresolved),
        subscribe_refused: subscribe_refused_for_day(today_ymd)
            .map_or(-1, |n| i64::try_from(n).unwrap_or(i64::MAX)),
        sample_offender: sample.unwrap_or_default(),
        clock,
    };
    report_daily(
        &row,
        verdict,
        read_error.as_deref(),
        artifact_error.as_deref(),
    );
    persist(questdb, &row).await;
}

fn report_daily(
    row: &ExpiryScopeRow,
    verdict: ExpiryScopeVerdict,
    read_error: Option<&str>,
    artifact_error: Option<&str>,
) {
    metrics::counter!(DAILY_RUNS_COUNTER, "verdict" => verdict.as_str()).increment(1);
    metrics::gauge!(DAILY_OFF_EXPIRY_GAUGE).set(row.off_expiry as f64);
    metrics::gauge!(DAILY_EXPIRED_GAUGE).set(row.expired as f64);
    metrics::gauge!(DAILY_UNLABELLED_GAUGE).set(row.unlabelled as f64);
    match verdict {
        ExpiryScopeVerdict::Violation => error!(
            code = ErrorCode::ExpiryScope01OffExpiry.code_str(),
            stage = "daily",
            reason = row.reason,
            off_expiry = row.off_expiry,
            expired = row.expired,
            contracts_checked = row.contracts_checked,
            sample = row.sample_offender.as_str(),
            "EXPIRY-SCOPE-01: today's stored option candles include contracts outside their \
             underlying's current expiry"
        ),
        ExpiryScopeVerdict::Partial => warn!(
            code = ErrorCode::ExpiryScope01OffExpiry.code_str(),
            stage = "daily",
            verdict = "partial",
            reason = row.reason,
            rows_read = row.rows_read,
            contracts_checked = row.contracts_checked,
            unknown_underlying = row.unknown_underlying,
            unresolved = row.unresolved,
            malformed_labels = row.malformed_labels,
            label_mismatch = row.label_mismatch,
            unlabelled = row.unlabelled,
            read_error = read_error.unwrap_or(""),
            artifact_error = artifact_error.unwrap_or(""),
            "expiry scope: today's check could not vouch for every contract (partial)"
        ),
        ExpiryScopeVerdict::Clean => info!(
            contracts_checked = row.contracts_checked,
            unlabelled = row.unlabelled,
            subscribe_refused = row.subscribe_refused,
            "expiry scope: every stored option contract today is on its underlying's current \
             expiry"
        ),
    }
}

/// Writes the day's row, up to [`EXPIRY_SCOPE_PERSIST_ATTEMPTS`] times
/// [`EXPIRY_SCOPE_PERSIST_SPACING_SECS`] apart, re-running the table's
/// ensure first each time (so a QuestDB that was down when the task started
/// does not leave ILP to create the table without its DEDUP key). One coded
/// `error!` only when every attempt failed.
async fn persist(questdb: &QuestDbConfig, row: &ExpiryScopeRow) {
    use tickvault_storage::expiry_scope_audit_persistence::{
        EXPIRY_SCOPE_AUDIT_TABLE, ExpiryScopeAuditWriter, ensure_expiry_scope_audit_table,
    };
    let mut attempt = 0_u32;
    loop {
        attempt += 1;
        ensure_expiry_scope_audit_table(questdb).await;
        let mut writer = ExpiryScopeAuditWriter::new(questdb);
        let written = writer
            .append_row(row)
            .and_then(|()| crate::order_observability::blocking_flush(|| writer.flush()));
        let Err(err) = written else {
            return;
        };
        if attempt >= EXPIRY_SCOPE_PERSIST_ATTEMPTS {
            error!(
                code = ErrorCode::StorageGap03AuditWriteFailed.code_str(),
                stage = "expiry_scope_audit_write",
                verdict = row.verdict,
                attempts = attempt,
                ?err,
                "expiry_scope_audit: today's row was not written (the verdict is in this log)"
            );
            tickvault_storage::ilp_overflow::count_given_up_rows(EXPIRY_SCOPE_AUDIT_TABLE, 1);
            return;
        }
        debug!(
            attempt,
            ?err,
            "expiry_scope_audit: write attempt refused; retrying"
        );
        tokio::time::sleep(Duration::from_secs(EXPIRY_SCOPE_PERSIST_SPACING_SECS)).await;
    }
}

/// Whether `day` is a weekday regular trading day eligible for the Pass-2
/// post-MCX Choice B expiry-scope check: excludes holidays, Muhurat sessions,
/// and weekend `SpecialDayKind::FullDay` sessions (e.g., Union Budget
/// Saturday, when US COMEX/NYMEX is closed so MCX evening does not run).
/// Pure, O(1).
#[must_use]
pub fn should_run_post_mcx_expiry_scope_check(calendar: &TradingCalendar, day: NaiveDate) -> bool {
    tickvault_common::market_hours::mcx_subscription_enabled()
        && calendar.is_trading_day(day)
        && !calendar.is_muhurat_trading_day(day)
        && !matches!(day.weekday(), chrono::Weekday::Sat | chrono::Weekday::Sun)
}

/// Runs the post-MCX Choice B expiry-scope and contract-clock audit when a
/// process boots between `00:00` and `07:30 IST` on `D+1` after a weekday
/// regular trading day `D` (Wave 47, RT3-M3), ensuring winter `00:04 D+1`
/// checks still run after a midnight restart.
async fn run_boot_post_mcx_check_if_due(
    questdb: &QuestDbConfig,
    calendar: &TradingCalendar,
    now_utc_nanos: &(impl Fn() -> i64 + Sync),
) {
    let now_ist = now_utc_nanos().saturating_add(IST_UTC_OFFSET_NANOS);
    let secs_today = secs_of_day(now_ist);
    if secs_today >= crate::daily_archive_boot::ARCHIVE_WINDOW_END_SECS_IST {
        return;
    }
    let Some(today) = ist_date_of(now_ist) else {
        return;
    };
    let prev = tickvault_common::session_window::archive_session_day(today, secs_today);
    if prev == today || !should_run_post_mcx_expiry_scope_check(calendar, prev) {
        return;
    }
    let session_secs =
        tickvault_common::session_window::session_secs_since_trading_day_midnight(secs_today);
    let wait = secs_until_post_mcx_expiry_scope_check(prev, session_secs);
    tokio::time::sleep(Duration::from_secs(wait)).await;
    let prev_midnight_ist_nanos = prev.and_hms_opt(0, 0, 0).map_or(0, |dt| {
        dt.and_utc().timestamp().saturating_mul(NANOS_PER_SEC)
    });
    run_one_check_for_pass(questdb, prev, prev_midnight_ist_nanos, now_utc_nanos, true).await;
}

/// Runs a second expiry-scope and contract-clock audit after MCX Choice B
/// persist ends (`23:39` summer / `00:04 D+1` winter session-secs) on weekday
/// regular trading days so evening-only MCX candles and MCX closing times are
/// audited live in production (Wave 47, RT3-M3).
async fn run_post_mcx_check_if_trading(
    questdb: &QuestDbConfig,
    calendar: &TradingCalendar,
    day: NaiveDate,
    day_ist_nanos: i64,
    now_utc_nanos: &(impl Fn() -> i64 + Sync),
) {
    if !should_run_post_mcx_expiry_scope_check(calendar, day) {
        return;
    }
    let cur_ist = now_utc_nanos().saturating_add(IST_UTC_OFFSET_NANOS);
    let day_start = day_ist_nanos.saturating_sub(day_ist_nanos.rem_euclid(NANOS_PER_DAY));
    let elapsed_secs = u32::try_from(
        cur_ist
            .saturating_sub(day_start)
            .max(0)
            .div_euclid(NANOS_PER_SEC),
    )
    .unwrap_or(u32::MAX);
    let wait = secs_until_post_mcx_expiry_scope_check(day, elapsed_secs);
    tokio::time::sleep(Duration::from_secs(wait)).await;
    run_one_check_for_pass(questdb, day, day_ist_nanos, now_utc_nanos, true).await;
}

#[cfg(test)]
#[path = "expiry_scope_check_tests.rs"]
mod tests;

#[cfg(test)]
mod wave47_rt3_tests {
    use super::*;

    thread_local! {
        pub(super) static TEST_UNIVERSE_POLICY_OVERRIDE: std::cell::Cell<Option<u8>> =
            const { std::cell::Cell::new(None) };
    }

    fn mcx_fut(id: u64, underlying: &str, expiry: u32) -> ContractRow {
        ContractRow {
            i: id,
            x: "MCX".to_owned(),
            c: "FUTCOM".to_owned(),
            e: expiry,
            s: 0,
            l: String::new(),
            u: underlying.to_owned(),
            z: 100,
        }
    }

    #[test]
    fn test_is_admitted_future_expiry_by_name_blocks_7th_mcx_future_in_layer2() {
        let today = 20_260_715_u32;
        let admitted_expiries = [
            20_260_730_u32,
            20_260_828,
            20_260_929,
            20_261_029,
            20_261_127,
            20_261_230,
        ];
        let seventh_expiry = 20_270_129_u32;
        let contracts: Vec<ContractRow> = admitted_expiries
            .iter()
            .enumerate()
            .map(|(idx, &exp)| mcx_fut(80_001 + idx as u64, "GOLD", exp))
            .collect();
        let index = build_expiry_index(&contracts, today, None);

        // 1st..6th admitted expiries pass, 7th expiry fails closed as Some(false),
        // and unknown/unauthorized underlying returns None.
        assert_eq!(
            index.is_admitted_future_expiry_by_name(
                ExchangeSegment::McxComm,
                "GOLD",
                admitted_expiries[0]
            ),
            Some(true)
        );
        assert_eq!(
            index.is_admitted_future_expiry_by_name(
                ExchangeSegment::McxComm,
                "GOLD",
                seventh_expiry
            ),
            Some(false)
        );
        assert_eq!(
            index.is_admitted_future_expiry_by_name(
                ExchangeSegment::McxComm,
                "CARDAMOM",
                admitted_expiries[0]
            ),
            None
        );

        // Unlisted 7th MCX future stored in candles_1m MUST be flagged as Violation
        // (off_expiry = 1), never slipping past Layer 2 as Clean!
        let rows = vec![CandleContractRow {
            security_id: 999_007,
            segment: "MCX_COMM".to_owned(),
            contract: Some("GOLD-29Jan2027-FUT".to_owned()),
        }];
        let (counts, sample) = classify_candle_contracts(&rows, &index, today);
        assert_eq!(counts.contracts_checked, 1);
        assert_eq!(counts.off_expiry, 1);
        assert_eq!(counts.expired, 0);
        assert_eq!(counts.unresolved, 0);
        assert_eq!(sample.as_deref(), Some("GOLD-29Jan2027-FUT"));

        // Conflicting rows on same unlisted key: offending 7th expiry outranks admitted expiry!
        let conflicting = vec![
            CandleContractRow {
                security_id: 999_008,
                segment: "MCX_COMM".to_owned(),
                contract: Some("GOLD-30Jul2026-FUT".to_owned()),
            },
            CandleContractRow {
                security_id: 999_008,
                segment: "MCX_COMM".to_owned(),
                contract: Some("GOLD-29Jan2027-FUT".to_owned()),
            },
        ];
        let (c2, s2) = classify_candle_contracts(&conflicting, &index, today);
        assert_eq!(c2.off_expiry, 1);
        assert_eq!(c2.label_mismatch, 1);
        assert_eq!(s2.as_deref(), Some("GOLD-29Jan2027-FUT"));
    }

    #[test]
    fn test_post_mcx_expiry_scope_check_secs_summer_and_winter() {
        let summer = NaiveDate::from_ymd_opt(2026, 7, 15).expect("summer");
        let winter = NaiveDate::from_ymd_opt(2026, 12, 16).expect("winter");
        // Summer: 23:34 + 5m = 23:39 IST (85_140). Winter: 23:59 + 5m = 00:04 D+1 (86_640).
        assert_eq!(
            post_mcx_expiry_scope_check_secs(summer),
            23 * 3_600 + 39 * 60
        );
        assert_eq!(post_mcx_expiry_scope_check_secs(winter), 86_400 + 4 * 60);
    }

    #[test]
    fn test_secs_until_post_mcx_expiry_scope_check_waits_for_mcx_close() {
        let summer = NaiveDate::from_ymd_opt(2026, 7, 15).expect("summer");
        let winter = NaiveDate::from_ymd_opt(2026, 12, 16).expect("winter");
        assert_eq!(
            secs_until_post_mcx_expiry_scope_check(summer, 23 * 3_600 + 34 * 60),
            300
        );
        assert_eq!(
            secs_until_post_mcx_expiry_scope_check(summer, 23 * 3_600 + 39 * 60),
            0
        );
        assert_eq!(
            secs_until_post_mcx_expiry_scope_check(winter, 86_400),
            240,
            "midnight D+1 waits 4m until 00:04 D+1"
        );
        assert_eq!(
            secs_until_post_mcx_expiry_scope_check(winter, 86_400 + 5 * 60),
            0
        );
    }

    #[test]
    fn test_should_run_post_mcx_expiry_scope_check_skips_weekend_full_day() {
        use tickvault_common::config::{MuhuratTradingEntry, NseHolidayEntry, TradingConfig};
        use tickvault_common::special_days::{
            SpecialDayEntry, SpecialDayKind, SpecialSessionsConfig,
        };

        let regular_fri = NaiveDate::from_ymd_opt(2026, 1, 30).expect("fri");
        let budget_sat = NaiveDate::from_ymd_opt(2026, 1, 31).expect("sat");
        let budget_sun = NaiveDate::from_ymd_opt(2026, 2, 1).expect("sun");
        let holiday_mon = NaiveDate::from_ymd_opt(2026, 1, 26).expect("holiday");
        let muhurat_thu = NaiveDate::from_ymd_opt(2026, 11, 12).expect("muhurat");

        let trading = TradingConfig {
            market_open_time: "09:15:00".to_owned(),
            market_close_time: "15:30:00".to_owned(),
            order_cutoff_time: "15:29:00".to_owned(),
            data_collection_start: "09:00:00".to_owned(),
            data_collection_end: "16:00:00".to_owned(),
            timezone: "Asia/Kolkata".to_owned(),
            max_orders_per_second: 10,
            nse_holidays: vec![NseHolidayEntry {
                date: holiday_mon.to_string(),
                name: "Republic Day".to_owned(),
            }],
            muhurat_trading_dates: vec![
                MuhuratTradingEntry {
                    date: budget_sat.to_string(),
                    name: "Union Budget Saturday".to_owned(),
                    session_start_ist: "09:15".to_owned(),
                    session_end_ist: "15:30".to_owned(),
                },
                MuhuratTradingEntry {
                    date: muhurat_thu.to_string(),
                    name: "Muhurat".to_owned(),
                    ..Default::default()
                },
            ],
            nse_mock_trading_dates: Vec::new(),
        };
        let special = SpecialSessionsConfig {
            days: vec![SpecialDayEntry {
                date: budget_sat.to_string(),
                kind: SpecialDayKind::FullDay,
                circular: "NSE/BUDGET".to_owned(),
                break_start_ist: String::new(),
                break_end_ist: String::new(),
            }],
            ..SpecialSessionsConfig::default()
        };
        let cal = TradingCalendar::from_config(&trading)
            .expect("base calendar")
            .with_special_days(&special)
            .expect("special sessions");

        assert!(cal.is_trading_day(budget_sat));
        assert!(!cal.is_muhurat_trading_day(budget_sat));
        assert!(should_run_post_mcx_expiry_scope_check(&cal, regular_fri));
        assert!(
            !should_run_post_mcx_expiry_scope_check(&cal, budget_sat),
            "weekend FullDay (Union Budget Saturday) has no MCX evening session"
        );
        assert!(!should_run_post_mcx_expiry_scope_check(&cal, budget_sun));
        assert!(!should_run_post_mcx_expiry_scope_check(&cal, holiday_mon));
        assert!(!should_run_post_mcx_expiry_scope_check(&cal, muhurat_thu));
    }

    #[test]
    fn test_wave53_policy_expiries_and_installed_universe_policy_roundtrip() {
        struct RestoreOverride;
        impl Drop for RestoreOverride {
            fn drop(&mut self) {
                TEST_UNIVERSE_POLICY_OVERRIDE.with(|c| c.set(None));
            }
        }
        let _restore = RestoreOverride;
        // Exercise global setter safely with default so parallel tests never observe Quote 73.
        set_installed_universe_policy(UniverseSelectionPolicy::default());
        assert_eq!(
            installed_universe_policy(),
            UniverseSelectionPolicy::default()
        );
        let quote73 = UniverseSelectionPolicy {
            subscribe_nse_equities: false,
            subscribe_other_index_futures: false,
            subscribe_stock_futures: false,
            subscribe_stock_options: false,
            subscribe_sensex_options: false,
            subscribe_mcx: false,
            index_options_all_expiries: true,
        };
        TEST_UNIVERSE_POLICY_OVERRIDE.with(|c| c.set(Some(encode_universe_policy(quote73))));
        assert_eq!(installed_universe_policy(), quote73);
        TEST_UNIVERSE_POLICY_OVERRIDE.with(|c| c.set(None));
        assert_eq!(
            installed_universe_policy(),
            UniverseSelectionPolicy::default()
        );

        let today = 20_261_230_u32;
        let near = 20_270_107_u32;
        let far = 20_270_624_u32;
        let mk_opt = |id: u64, x: &str, c: &str, u: &str, e: u32, s: i64, l: &str| ContractRow {
            i: id,
            x: x.to_owned(),
            c: c.to_owned(),
            e,
            s,
            l: l.to_owned(),
            u: u.to_owned(),
            z: 25,
        };
        let mut contracts = Vec::new();
        for (idx, exp) in [near, far].into_iter().enumerate() {
            let base = 50_000 + (idx as u64) * 100;
            for (k, (strike, leg)) in [
                (2_400_000, "CE"),
                (2_400_000, "PE"),
                (2_410_000, "CE"),
                (2_410_000, "PE"),
            ]
            .into_iter()
            .enumerate()
            {
                contracts.push(mk_opt(
                    base + k as u64,
                    "NSE",
                    "OPTIDX",
                    "NIFTY",
                    exp,
                    strike,
                    leg,
                ));
            }
        }
        // Paused RELIANCE stock option (4 legs).
        for (k, (strike, leg)) in [
            (150_000, "CE"),
            (150_000, "PE"),
            (155_000, "CE"),
            (155_000, "PE"),
        ]
        .into_iter()
        .enumerate()
        {
            contracts.push(mk_opt(
                60_000 + k as u64,
                "NSE",
                "OPTSTK",
                "RELIANCE",
                near,
                strike,
                leg,
            ));
        }

        let idx = build_expiry_index_with_policy(&contracts, today, quote73);
        assert_eq!(
            idx.is_admitted_option_expiry(&contracts[0], ExchangeSegment::NseFno),
            Some(true)
        );
        assert_eq!(
            idx.is_admitted_option_expiry(&contracts[4], ExchangeSegment::NseFno),
            Some(true)
        );
        assert_eq!(
            idx.is_admitted_option_expiry(&contracts[8], ExchangeSegment::NseFno),
            None
        );
        assert_eq!(
            idx.is_admitted_option_expiry_by_name(ExchangeSegment::NseFno, "NIFTY", far),
            Some(true)
        );
        assert_eq!(
            idx.is_admitted_option_expiry_by_name(ExchangeSegment::NseFno, "RELIANCE", near),
            None
        );

        let near_inst = SubscribeInstrument {
            security_id: 50_000,
            segment: ExchangeSegment::NseFno,
        };
        let far_inst = SubscribeInstrument {
            security_id: 50_100,
            segment: ExchangeSegment::NseFno,
        };
        let paused_inst = SubscribeInstrument {
            security_id: 60_000,
            segment: ExchangeSegment::NseFno,
        };
        let rpt = check_selected_expiries_with_policy(
            &[near_inst, far_inst, paused_inst],
            &contracts,
            today,
            quote73,
        );
        assert_eq!(rpt.checked, 2);
        assert_eq!(rpt.unknown, 1);
        assert_eq!(rpt.refused, vec![paused_inst]);

        let mut sel = ContractSelection {
            instruments: vec![near_inst, far_inst, paused_inst],
            index_options: 2,
            stock_options: 1,
            far_expiry_option_keys: vec![far_inst],
            ..ContractSelection::default()
        };
        let enf = enforce_subscribe_expiry_scope_with_policy(&mut sel, &contracts, today, quote73);
        assert_eq!(enf.refused, vec![paused_inst]);
        assert_eq!(sel.instruments, vec![near_inst, far_inst]);
        assert_eq!(sel.stock_options, 0);

        // Non-core NSE OPTIDX (FINNIFTY) is refused under any partial pause policy.
        let finnifty_opt = mk_opt(61_000, "NSE", "OPTIDX", "FINNIFTY", near, 2_400_000, "CE");
        let partial_policy = UniverseSelectionPolicy {
            subscribe_mcx: false,
            ..UniverseSelectionPolicy::default()
        };
        assert!(policy_admits_option(
            &finnifty_opt,
            ExchangeSegment::NseFno,
            UniverseSelectionPolicy::default()
        ));
        assert!(!policy_admits_option(
            &finnifty_opt,
            ExchangeSegment::NseFno,
            partial_policy
        ));

        // Reused security_id shared between a paused FUTSTK and an active NIFTY far-expiry
        // OPTIDX classifies as IndexOption (not StockFuture) under `selector_classes_with_policy`.
        let mut reused_contracts = contracts.clone();
        reused_contracts.push(ContractRow {
            i: 50_100,
            x: "NSE".to_owned(),
            c: "FUTSTK".to_owned(),
            e: near,
            s: 0,
            l: String::new(),
            u: "RELIANCE".to_owned(),
            z: 500,
        });
        let reused_keys: HashSet<ContractKey> = [(50_100, ExchangeSegment::NseFno)].into();
        let classes = selector_classes_with_policy(&reused_keys, &reused_contracts, today, quote73);
        assert_eq!(
            classes.get(&(50_100, ExchangeSegment::NseFno)),
            Some(&SelectorClass::IndexOption)
        );

        let candles = vec![
            CandleContractRow {
                security_id: 50_000,
                segment: "NSE_FNO".to_owned(),
                contract: Some("NIFTY-07Jan2027-24000-CE".to_owned()),
            },
            CandleContractRow {
                security_id: 50_100,
                segment: "NSE_FNO".to_owned(),
                contract: Some("NIFTY-24Jun2027-24000-CE".to_owned()),
            },
            CandleContractRow {
                security_id: 60_000,
                segment: "NSE_FNO".to_owned(),
                contract: Some("RELIANCE-07Jan2027-1500-CE".to_owned()),
            },
        ];
        let (counts, _) = classify_candle_contracts_with_policy(&candles, &idx, today, quote73);
        assert_eq!(counts.contracts_checked, 2);
        assert_eq!(counts.off_expiry, 0);
        assert_eq!(counts.unknown_underlying, 1);
    }
}
