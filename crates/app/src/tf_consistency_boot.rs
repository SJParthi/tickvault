//! Daily timeframe-consistency verifier (operator directive 2026-07-13:
//! *"how will you guarantee that all our defined timeframes internally are
//! correct — how do you identify whether any miscalculation or data
//! issues"*).
//!
//! At **15:40 IST** every trading day (after the Dhan 15:30:05 close-time
//! force-seal + writer drain and the 15:31 cross-verify burst, before the
//! 15:45 scoreboard), recompute every stored higher-timeframe candle — the
//! **5** minute-scale TFs `3m`, `5m`, `15m`, `30m`, `60m`
//! (`tf_verify_targets` = `TfIndex::ALL` minus the 3 second-scale frames
//! `1s`/`3s`/`5s`, minus `M1` the recompute baseline) — from its constituent
//! `candles_1m` rows and compare EXACTLY (integer-paise OHLC; volume compared
//! as the GROSS magnitude, because `volume` is signed and a signed sum across
//! frames is not the frame's own sign).
//!
//! *(**CORRECTED 2026-09-22:** this said "**6** … `2m` … minus the 16
//! second-scale frames … minus `D1`" and "exact i64 volume". Since the
//! 2026-09-19 nine-frame collapse `M2` and `D1` no longer exist, there are 3
//! second-scale frames, and the volume compare is `checked_abs` on both
//! sides.)*
//!
//! *(**CORRECTED 2026-08-25:** this said "the 3 TFs `3m..15m`". True when
//! written; `M2`, `M30` and `M60` joined `TfIndex::ALL` afterwards and
//! `tf_verify_targets` picked them up silently, so the verifier has been
//! checking SIX frames while its own header advertised three. Cite the
//! function, not a count: `tf_verify_targets` is derived from `TfIndex::ALL`
//! and moves with it, which a hand-written number cannot.)*
//!
//! One pass per run: `feed='dhan'` verifies **TODAY** (amend-frozen after
//! the close seal; Dhan finals are covered by the 15:30:05 close-time
//! force-seal).
//!
//! **⚠ "amend-frozen after the close seal" is MEASURED FALSE, and reading
//! `missing_tf_rows` as data loss is the trap it sets (2026-08-25).** The
//! stored set keeps moving for hours after 15:40, so an early pass reports a
//! shortfall that later passes do not:
//!
//! | pass (IST) | target day | `missing_tf_rows` | `mismatches` | `buckets_compared` |
//! |---|---|---:|---:|---:|
//! | 08-24 15:41 | 08-24 | 27,374 | 277,017 | 1,942,138 |
//! | 08-24 20:20 | 08-24 | **0** | 316,756 | 1,971,275 |
//! | 08-25 15:40 | 08-25 | 44,981 | 186,443 | 1,481,086 |
//! | 08-25 16:19 | 08-25 | 22,667 | 188,912 | 1,507,115 |
//! | 08-25 17:29..19:23 | 08-25 | 22,685 (flat) | 202,029 → 230,341 | 1,508,168 → 1,508,264 |
//!
//! Two things follow, and they point in opposite directions:
//!
//! 1. **`missing_tf_rows` at 15:40 is race-dominated, not loss.** On 08-24 it
//!    converged to ZERO — every one of those 27,374 "missing" candles existed,
//!    just not yet at 15:40. So the count is a lower bound on lateness, not an
//!    upper bound on loss, and paging on it at 15:40 pages on the write tail.
//!    A count that does NOT converge (08-25 stalls at 22,685) is the real
//!    signal — but only a later pass can tell the two apart, and today only
//!    repeated restarts produced later passes at all.
//! 2. **`mismatches` grew ~28,000 while `buckets_compared` moved +96.** A
//!    bucket already counted stays counted as more 1m rows land inside it, so
//!    that shape can only mean late `candles_1m` rows arriving for buckets
//!    whose higher-TF row was sealed once and never re-folded. The higher-TF
//!    row is not amended to match; the divergence is created AFTER the close.
//!
//! Deliberately NOT "fixed" here by moving the trigger: 2026-08-25 is the
//! disk-full / WAL-suspension day, so its write tail is contaminated by a
//! replay backlog and is the wrong day to calibrate a trigger against. What
//! is recorded is the READING — the number is not a loss figure — so the next
//! session does not open an incident over a value that converged to zero the
//! day before.
//!
//! **⚠ CHANGED 2026-10-26 (plan item M3).** Both readings above are now
//! measured and handled, in `tf_consistency_readiness`. (1) The run still
//! fires at 15:40 but waits, at most until 15:55 IST, until the live side
//! has sealed past 15:45 (the last 3/5/10/15/30-minute bucket ends), the
//! seal writer drained after that sweep, no seal spill file is staged and
//! every candle table it reads applied its WAL; a bucket whose natural end
//! is past the sealed floor at the read is skipped (`unsealed_at_read`),
//! never missing. Evidence: every later same-day run read
//! `missing_tf_rows = 0` (13, 14, 21, 22, 23 Oct). (2) The mismatches were
//! the fold crediting a longer bar with what it can prove happened inside
//! it: 38,850 of 38,850 on 2026-10-23 (S3 archive) were a wider high/low
//! (81.0%) or the day's first volume and open in the 09:15 bar (19.0%).
//! Those two exact shapes are counted (`attributed_wider`) and do not page.
//!
//! **CHANGED 2026-12-24.** (1) When the wait ends with candles still on their
//! way into the tables, a difference or an absent row is counted
//! (`unjudged_unsettled`) and the run reads `degraded`, never `mismatch` or
//! `pass`. (2) A contract whose values differ is read a second time, because
//! an official closing price can rewrite its last bars between the two reads.
//! (3) A `blind` or `degraded` answer is tried again before the 16:30 stop,
//! and a day that never got an answer is checked at the next start
//! (`tf_consistency_retry`).
//!
//! The bucket grid is REIMPLEMENTED here independently (windows
//! `[33_300 + k*S, min(+S, 55_800))` per trading day) and cross-pinned
//! against `TfIndex::bucket_start` by a hand-literal TRIPWIRE test below —
//! the parts of the aggregator that COULD be miscalculated (anchoring,
//! floor arithmetic) are exactly what this verifier must check, so it never
//! calls `bucket_start` in production code.
//!
//! Findings land in the `tf_consistency_audit` table (feed-keyed DEDUP,
//! deterministic run ts = target day 15:40:00 IST ⇒ reruns UPSERT in
//! place), counters `tv_tf_verify_*`, ONE coalesced TF-VERIFY-01 `error!`
//! per (feed, date) pass with ≥1 paging finding, and ONE
//! `TfConsistencySummary` Telegram per run. Cold path only — reads
//! `candles_*`, writes ONLY its own audit table (live-feed purity).
//!
//! Runbook: `.claude/rules/project/tf-consistency-error-codes.md`.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::NaiveDate;
use tracing::{error, info, warn};

use tickvault_common::config::{ApplicationConfig, QuestDbConfig};
use tickvault_common::constants::{MARKET_CLOSE_IST_NANOS, MARKET_OPEN_IST_NANOS};
use tickvault_common::error_code::ErrorCode;
use tickvault_common::segment::{segment_code_to_str, segment_str_to_code};
use tickvault_common::trading_calendar::TradingCalendar;
use tickvault_core::notification::position_check::clock_12h;
use tickvault_core::notification::{NotificationEvent, NotificationService};
use tickvault_storage::tf_consistency_audit_persistence::{
    FindingCategory, TfConsistencyAuditWriter, TfConsistencyFinding, TfConsistencyRunRow,
    ensure_tf_consistency_audit_table,
};
use tickvault_storage::tick_persistence::TICKS_TABLE;
use tickvault_trading::candles::TfIndex;

/// IST seconds-of-day of the daily trigger (15:45:00; Wave-19A SEBI CAS 2.0) —
/// at session close, before the 15:50 scoreboard and the 16:30 auto-stop. The
/// value lives in `common`, where the Telegram cards read it too.
pub use tickvault_common::constants::TF_VERIFY_TRIGGER_SECS_OF_DAY_IST;

/// Hard wall-clock budget for the whole run (both passes). Checked between
/// SIDs; on exceed the remaining SIDs count as read-degraded and the run
/// classifies Degraded — worst case ends well before the 17:30 auto-stop.
pub const TF_VERIFY_RUN_BUDGET_SECS: u64 = 900;

/// Per-request HTTP timeout against the local QuestDB `/exec` endpoint.
pub(crate) const TF_VERIFY_HTTP_TIMEOUT_SECS: u64 = 15;

/// Response-body byte cap on every `/exec` read — checked BEFORE the
/// serde_json parse (stage `oversize`), so a hostile / runaway response
/// can never be fed to the JSON parser. Sized well above any legitimate
/// bounded query result (≤3,000 rows).
pub const TF_VERIFY_MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

/// Row CAP on the per-SID `candles_1m` day query. Sized above the
/// theoretical max (375 rows/day) so a healthy day can never touch it. The
/// emitted SQL `LIMIT` is `cap + 1` (the 2026-07-18 LIMIT+1 probe — the
/// #1630 spot_crossverify convention): `returned > cap` is the truncation
/// TRIPWIRE (read-degraded, never a silent partial compare — QuestDB's
/// `/exec` default row cap is unverified-live, so this design refuses to
/// depend on it either way), while an exact-boundary `== cap` dataset is
/// legitimately complete.
pub const TF_VERIFY_1M_ROW_LIMIT: usize = 500;

/// Row CAP on the per-SID `candles_1m` day query for `MCX_COMM`. MCX runs
/// `[09:00, 23:34)` summer (874 minutes) / `[09:00, 23:59)` winter (899
/// minutes), so the NSE 500-row cap would always trip the truncation tripwire
/// on a full MCX session. Fetched as `cap + 1` (LIMIT+1 probe).
pub const TF_VERIFY_MCX_1M_ROW_LIMIT: usize = 1_000;

/// Row CAP on the per-SID 3-way higher-TF UNION query. Sized above the
/// arithmetic worst case (Σ per-TF daily bucket counts = 225); fetched as
/// `cap + 1` (LIMIT+1 probe), truncation = `> cap`.
pub const TF_VERIFY_TF_UNION_ROW_LIMIT: usize = 2_000;

/// Row CAP on the per-feed instrument-discovery query. Sized above the
/// universe envelope; fetched as `cap + 1` (LIMIT+1 probe), truncation
/// = `> cap`.
///
/// **Raised 3,000 → 26,000 on 2026-08-19**, in lockstep with
/// `MAX_DAILY_UNIVERSE_SIZE` 1,200 → 25,000 (the 2026-08-15 full-universe
/// authorization). The old value was explicitly "sized above the 1,200
/// envelope" — so widening the universe without touching this would have made
/// the daily timeframe-consistency pass truncate on **every single run**.
///
/// That failure would have been loud rather than silent (the LIMIT+1 probe
/// fires `count_query_failure("truncated")` plus a `warn!`, and the pass reads
/// degraded), which is exactly why it is worth fixing rather than tolerating:
/// a monitor that reports degraded every day is one nobody reads, and its
/// eventual real degradation is invisible inside the noise.
///
/// **Honest cost.** This is a once-a-day cold-path sweep, and at the top of
/// the range it walks ~25,000 SIDs instead of ~1,200. The politeness pause
/// (`TF_VERIFY_POLITENESS_SLEEP_MS` every `TF_VERIFY_POLITENESS_EVERY_SIDS`)
/// alone then contributes ~5 s per 1,000 SIDs — roughly **2 minutes of
/// deliberate sleep** across a full sweep, before any query time. Accepted:
/// the pause exists so this sweep never competes with the 15:45 scoreboard,
/// and a slow correct audit beats a fast truncated one.
pub const TF_VERIFY_DISCOVERY_ROW_LIMIT: usize = 26_000;

/// Audit-row blast-radius cap per run: a systemic bug (e.g. an anchoring
/// change) would otherwise produce ~1M rows in one run. Beyond the cap the
/// counts stay exact but only counters/summary carry them (`truncated`).
pub const TF_VERIFY_MAX_AUDIT_ROWS_PER_RUN: usize = 10_000;

/// Politeness: yield to the runtime + sleep briefly every N SIDs so the
/// once-a-day sweep never monopolizes the box next to the 15:45 scoreboard.
const TF_VERIFY_POLITENESS_EVERY_SIDS: usize = 25;
const TF_VERIFY_POLITENESS_SLEEP_MS: u64 = 5;

/// Max plain-English offender lines carried into the Telegram summary.
const TF_VERIFY_TOP_DETAIL_MAX: usize = 10;

/// Max sample `security_id segment` pairs named by the coalesced
/// data-derived out-of-session exclusion warn (refuter round 2 —
/// self-disarm visibility; one warn per pass, never per instrument).
const TF_VERIFY_OUT_OF_SESSION_SAMPLE_MAX: usize = 5;

/// Pause before a contract whose stored values differ is read a second time:
/// an official closing price rewrites a stock's last bar in all eight tables,
/// and the two reads can fall on either side of it.
const TF_VERIFY_RECHECK_PAUSE_SECS: u64 = 3;

/// Contracts read a second time per pass. Past it a difference is kept as
/// first read: that many at once is a fault, not a price correction.
const TF_VERIFY_RECHECK_MAX_INSTRUMENTS: u32 = 20;

/// How far back the Groww previous-trading-day walk searches before the
/// pass degrades loudly (a >7-day gap has never occurred on NSE).
pub const TF_VERIFY_PREV_DAY_LOOKBACK_DAYS: u32 = 7;

const NANOS_PER_SEC: i64 = 1_000_000_000;
const MICROS_PER_SEC: i64 = 1_000_000;
const SECS_PER_DAY: i64 = 86_400;

/// 09:15:00 IST as seconds-of-day. Compile-time drift-pinned against the
/// canonical common-crate G1 gate constants — editing either representation
/// alone fails the build (the `tf_index.rs` session-constant discipline).
/// 2026-08-28: 33_300 (09:15) -> 32_400 (09:00). This module walks the same
/// bucket grid the live fold uses, so it MUST anchor where
/// `TfIndex::bucket_start` anchors. Left at 09:15 it would have reported the
/// day's fifteen pre-open buckets as unexpected extras on every timeframe,
/// every day - a self-inflicted alarm about the feature working correctly.
/// **REVERSED 2026-10-05** (operator: candles start at 09:15, no pre-open
/// bar in any timeframe): `TfIndex::bucket_start` anchors at 09:15 again, so
/// this grid does too. Left at 09:00 it would expect fifteen pre-open
/// buckets the fold no longer seals, and would label M30/H1 windows 09:00 /
/// 09:30 while the stored rows sit at 09:15 / 09:45.
const SESSION_OPEN_SECS_OF_DAY_IST: u32 = 33_300;
/// 15:45:00 IST as seconds-of-day (exclusive session close; Wave-19A SEBI CAS 2.0).
const SESSION_CLOSE_SECS_OF_DAY_IST: u32 = 56_700;
/// 09:00:00 IST as seconds-of-day — the `MCX_COMM` candle grid anchor
/// (`TfIndex::bucket_start_for_segment`, Wave 48 C3).
const MCX_SESSION_OPEN_SECS_OF_DAY_IST: u32 = tickvault_common::constants::MCX_OPEN_SECS_OF_DAY_IST;
const _: () = assert!(
    SESSION_OPEN_SECS_OF_DAY_IST as i64 * NANOS_PER_SEC == MARKET_OPEN_IST_NANOS,
    "the candle grid opens at the market open (09:15 IST)"
);
const _: () = assert!(
    SESSION_CLOSE_SECS_OF_DAY_IST as i64 * NANOS_PER_SEC == MARKET_CLOSE_IST_NANOS,
    "session close drifted from the canonical common-crate constant"
);
const _: () = assert!(
    MCX_SESSION_OPEN_SECS_OF_DAY_IST == 9 * 3_600,
    "MCX candle grid must anchor at 09:00:00 IST"
);
const _: () = assert!(
    TF_VERIFY_MCX_1M_ROW_LIMIT > 899,
    "MCX 1m row cap must exceed a full winter [09:00, 23:59) session (899 minutes)"
);

/// Task slug for the once-per-trading-day delivery marker
/// (`data/state/daily/tf-consistency-YYYY-MM-DD.marker` — Telegram
/// cleanliness overhaul, coordinator-relayed directive 2026-07-15). ONLY the
/// `RunCatchUp` arm consults it; the real 15:40 fire (`SleepThenRun`) and
/// forced runs (`RunNow`) never do, and it is written ONLY after a `pass`
/// summary was dispatched — a FAILURE-class day re-runs AND re-pages on
/// restart (Rule 11), and a `no_data` day no longer seals it either (G4a,
/// fix round 2: a trading-day no_data can be a silently-empty discovery
/// dataset — the PR #1474 blind-since-birth class — so a same-day restart
/// must re-run, not read "nothing to check" forever).
pub(crate) const TF_CONSISTENCY_MARKER_TASK: &str = "tf-consistency";

/// Task slug for the once-per-trading-day Pass-2 post-MCX delivery marker
/// (`data/state/daily/tf-consistency-mcx-YYYY-MM-DD.marker`, Wave 49).
/// Written ONLY on a `pass` verdict from Pass 2 so MCX verification is tracked
/// independently of the `15:45` NSE/BSE Pass 1 marker and cross-midnight
/// winter restarts (`00:04..00:35 D+1`) pick up `prev_day` when absent.
pub const TF_CONSISTENCY_MCX_MARKER_TASK: &str = "tf-consistency-mcx";

/// Delay after MCX Choice B persist end (`23:34` summer / `23:59` winter IST)
/// before Pass-2 MCX timeframe consistency starts (`23:39` summer /
/// `00:04 D+1` winter session-secs, matching `coverage_report_boot` and
/// `expiry_scope_check`).
const TF_VERIFY_MCX_TRIGGER_DELAY_SECS: u32 = 300;

/// Which segments a verification pass inspects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TfVerifySegmentScope {
    /// All allowlisted segments (past-day backfill or post-MCX forced run).
    All,
    /// All allowlisted segments EXCEPT `MCX_COMM` (Pass 1 at `15:45 IST` while
    /// live MCX is still trading).
    ExcludeMcx,
    /// ONLY `MCX_COMM` (Pass 2 after MCX close at `23:39` summer / `00:04 D+1`
    /// winter — never re-pages NSE/BSE issues already checked in Pass 1).
    McxOnly,
}

impl TfVerifySegmentScope {
    /// `true` when `segment` is verified under this pass scope. Pure, O(1).
    #[must_use]
    pub fn admits(self, segment: &str) -> bool {
        match self {
            Self::All => true,
            Self::ExcludeMcx => !is_mcx_segment_str(segment),
            Self::McxOnly => is_mcx_segment_str(segment),
        }
    }
}

/// Session-extended IST second when Pass-2 post-MCX timeframe consistency
/// starts for trading day `day`: `mcx_persist_end_secs_of_day_ist(day) + 300`
/// (`23:39:00` = `85_140` summer / `24:04:00` = `86_640` = `00:04 D+1` winter).
/// Pure, O(1).
#[must_use]
pub fn tf_verify_mcx_trigger_session_secs(day: NaiveDate) -> u32 {
    tickvault_common::session_window::mcx_persist_end_secs_of_day_ist(day)
        .saturating_add(TF_VERIFY_MCX_TRIGGER_DELAY_SECS)
}

/// Deterministic audit run timestamp for Pass-2 MCX verification of `date`:
/// `day_start_ist_nanos + mcx_persist_end_secs_of_day_ist(date)` (`23:34:00`
/// summer / `23:59:00` winter IST), distinct from Pass 1's `15:45:00` stamp
/// and strictly inside `date`'s IST day partition so reruns UPSERT cleanly
/// without overwriting Pass 1's `run_summary` row. Pure, O(1).
#[must_use]
pub fn deterministic_mcx_run_ts_nanos(date: NaiveDate, day_start_ist_nanos: i64) -> i64 {
    let secs = i64::from(tickvault_common::session_window::mcx_persist_end_secs_of_day_ist(date));
    day_start_ist_nanos.saturating_add(secs.saturating_mul(NANOS_PER_SEC))
}

/// Notify predicate for Pass-2 post-MCX runs (`23:39` summer / `00:04 D+1`
/// winter): clean `pass` and `no_data` stay log-only (zero midnight Info phone
/// buzz; findings and run summary still persist and `pass` seals
/// `tf-consistency-mcx-<date>.marker`), while real failure verdicts
/// (`mismatch` / `degraded` / `blind` / unknown) notify immediately. Pure, O(1).
#[must_use]
pub fn should_notify_mcx_pass2_summary(status_label: &str) -> bool {
    !matches!(status_label, "pass" | "no_data")
}

/// One scheduled Pass-2 post-MCX verification step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct McxTfVerifyStep {
    /// Trading day whose `MCX_COMM` candles are verified.
    pub target_date: NaiveDate,
    /// Seconds to sleep before running (`0` when already at or past trigger).
    pub sleep_secs: u64,
    /// `true` when the trigger time has already passed (catch-up boot).
    pub is_catch_up: bool,
}

/// Resolves the Pass-2 post-MCX verification plan at `(now_ist_date,
/// now_ist_secs)` (Wave 49):
/// - During `00:00..07:30 IST` on `D+1` (`now_ist_secs <
///   ARCHIVE_WINDOW_END_SECS_IST`), schedules `prev_day = D` if `D` was a
///   weekday regular non-Muhurat trading day (picking up winter `00:04..00:35
///   D+1` restarts even when `D+1` is Saturday or Jan 1!), and also schedules
///   `D+1` if `D+1` is itself a weekday regular trading day (multi-day process).
/// - During `07:30..23:59:59 IST` on `D`, schedules `D` if `D` is a weekday
///   regular non-Muhurat trading day. Weekend `SpecialDayKind::FullDay`
///   sessions (e.g., Union Budget Saturday, when US COMEX/NYMEX is closed)
///   never schedule Pass 2.
/// Pure, O(1).
#[must_use]
pub fn decide_mcx_tf_verify_plan(
    now_ist_date: NaiveDate,
    now_ist_secs: u32,
    calendar: &TradingCalendar,
) -> Vec<McxTfVerifyStep> {
    use chrono::Datelike;
    let is_regular_mcx_day = |d: NaiveDate| {
        tickvault_common::market_hours::mcx_subscription_enabled()
            && calendar.is_trading_day(d)
            && !calendar.is_muhurat_trading_day(d)
            && !matches!(d.weekday(), chrono::Weekday::Sat | chrono::Weekday::Sun)
    };
    let mut plan = Vec::with_capacity(2);
    if now_ist_secs < crate::daily_archive_boot::ARCHIVE_WINDOW_END_SECS_IST {
        let prev_day =
            tickvault_common::session_window::archive_session_day(now_ist_date, now_ist_secs);
        if prev_day != now_ist_date && is_regular_mcx_day(prev_day) {
            let session_secs =
                tickvault_common::session_window::session_secs_since_trading_day_midnight(
                    now_ist_secs,
                );
            let trigger = tf_verify_mcx_trigger_session_secs(prev_day);
            plan.push(McxTfVerifyStep {
                target_date: prev_day,
                sleep_secs: u64::from(trigger.saturating_sub(session_secs)),
                is_catch_up: session_secs >= trigger,
            });
        }
    }
    if is_regular_mcx_day(now_ist_date) {
        let trigger = tf_verify_mcx_trigger_session_secs(now_ist_date);
        plan.push(McxTfVerifyStep {
            target_date: now_ist_date,
            sleep_secs: u64::from(trigger.saturating_sub(now_ist_secs)),
            is_catch_up: now_ist_secs >= trigger,
        });
    }
    plan
}

/// Pure notify predicate for the daily summary: a `no_data` day ("nothing to
/// check" — feeds were off) is LOG-ONLY, never a Telegram card; every other
/// verdict (pass / mismatch / degraded / blind) notifies.
///
/// F4 (2026-07-15 fix round): a FORCED run (`TICKVAULT_TF_VERIFY_NOW=1`)
/// ALWAYS notifies, `no_data` included — the catch-up skip message itself
/// tells the operator to force a run, and a forced run answering with
/// silence would be a Rule-11 hole. Scheduled/catch-up runs keep `no_data`
/// log-only.
///
/// MERGE RESOLVED 2026-07-15 (G9a collision site 1 — roles swapped: main's
/// #1581, the groww-live-off retirement, landed FIRST): main's 1-arg
/// `pub(crate)` version of this predicate was superseded by this 2-arg
/// forced-aware one per the recorded resolution rule — forced runs always
/// notify (the F4 Rule-11 fix). Main's TRAP-B rationale is preserved: with
/// the Groww live feed retired there are zero live candle producers, so a
/// scheduled run legitimately reads `no_data` EVERY trading day — an
/// unconditional daily Info card carries nothing actionable (commandment
/// 8); NoData is therefore log-only on scheduled runs while `blind` still
/// pages (Rule 11: BLIND ≠ no-data) and an unknown/drifted label fails
/// LOUD (notifies). Adapted TRAP-B arm coverage:
/// `test_should_notify_summary_nodata_is_log_only_all_other_arms_page`.
#[must_use]
pub fn should_notify_summary(status_label: &str, forced_run: bool) -> bool {
    forced_run || status_label != "no_data"
}

/// Whether a run's answer stays in the log and never becomes the daily card:
/// a scheduled run of a day that is not a trading day (a daytime Muhurat or
/// drill session, 2026-12-24). The card is a trading-day message, and a new
/// day for it needs a dated owner line first. Pure, O(1).
#[must_use]
fn summary_is_log_only(forced_run: bool, is_trading_day: bool) -> bool {
    !forced_run && !is_trading_day
}

// ---------------------------------------------------------------------------
// Scheduling (pure)
// ---------------------------------------------------------------------------

/// Decision for WHEN the daily timeframe-consistency run should fire.
/// Late-boot = `RunCatchUp` (the scoreboard idiom — the data only gets MORE
/// stable after 15:40, and the deterministic run ts makes reruns
/// DEDUP-idempotent), NOT the cross-verify `SkipPastTrigger`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TfVerifyStart {
    /// Not a trading day and not forced → do not run.
    SkipNonTradingDay,
    /// Operator forced an on-demand run (`TICKVAULT_TF_VERIFY_NOW`).
    RunNow,
    /// Past the trigger on a trading-day boot → run once, immediately.
    RunCatchUp,
    /// Sleep this many seconds, then run at 15:40:00 IST.
    SleepThenRun(u64),
}

/// Pure decision: when should the daily verifier fire.
#[must_use]
pub fn decide_tf_verify_start(
    now_secs_of_day_ist: u32,
    is_trading_day: bool,
    force_now: bool,
) -> TfVerifyStart {
    if force_now {
        return TfVerifyStart::RunNow;
    }
    if !is_trading_day {
        return TfVerifyStart::SkipNonTradingDay;
    }
    if now_secs_of_day_ist >= TF_VERIFY_TRIGGER_SECS_OF_DAY_IST {
        return TfVerifyStart::RunCatchUp;
    }
    TfVerifyStart::SleepThenRun(u64::from(
        TF_VERIFY_TRIGGER_SECS_OF_DAY_IST - now_secs_of_day_ist,
    ))
}

/// Parse + validate the `TICKVAULT_TF_VERIFY_DATE=YYYY-MM-DD` backfill
/// override. STRICT fail-closed shape validation (exactly `YYYY-MM-DD`,
/// digits only, a real calendar date) — anything else yields `None` and the
/// caller refuses the run loudly rather than verifying the wrong day.
#[must_use]
pub fn parse_tf_verify_date(raw: &str) -> Option<NaiveDate> {
    let raw = raw.trim();
    if raw.len() != 10 {
        return None;
    }
    let ok_shape = raw.chars().enumerate().all(|(i, c)| {
        if i == 4 || i == 7 {
            c == '-'
        } else {
            c.is_ascii_digit()
        }
    });
    if !ok_shape {
        return None;
    }
    NaiveDate::parse_from_str(raw, "%Y-%m-%d").ok()
}

/// The previous trading day strictly before `from`, walking back at most
/// [`TF_VERIFY_PREV_DAY_LOOKBACK_DAYS`] calendar days. `None` when the
/// calendar has no trading day inside the window (the caller degrades the
/// Groww pass loudly — never guesses a date).
#[must_use]
pub fn previous_trading_day(calendar: &TradingCalendar, from: NaiveDate) -> Option<NaiveDate> {
    let mut d = from;
    for _ in 0..TF_VERIFY_PREV_DAY_LOOKBACK_DAYS {
        d = d.pred_opt()?;
        if calendar.is_trading_day(d) {
            return Some(d);
        }
    }
    None
}

/// IST-midnight-as-epoch nanoseconds for a trading date (our `candles_*`
/// `ts` stores IST wall-clock as an epoch — `data-integrity.md`). Pure.
#[must_use]
pub fn ist_day_start_nanos(date: NaiveDate) -> i64 {
    date.and_hms_opt(0, 0, 0)
        .map(|dt| dt.and_utc().timestamp())
        .unwrap_or(0)
        .saturating_mul(NANOS_PER_SEC)
}

/// The DETERMINISTIC audit run timestamp for a target day — the day's
/// 15:40:00 IST, regardless of when the run actually fired (catch-up /
/// forced backfill), so reruns UPSERT the same rows. Pure.
#[must_use]
pub fn deterministic_run_ts_nanos(day_start_ist_nanos: i64) -> i64 {
    day_start_ist_nanos
        .saturating_add(i64::from(TF_VERIFY_TRIGGER_SECS_OF_DAY_IST).saturating_mul(NANOS_PER_SEC))
}

// ---------------------------------------------------------------------------
// The verified timeframe set + the independent bucket grid (pure)
// ---------------------------------------------------------------------------

/// The comparison targets — today `M3`, `M5`, `M15`, `M30`, `M60`.
///
/// TWO filters, and the FIRST is the one that matters most:
///
/// 1. Second-scale frames are excluded — `S1`/`S3`/`S5` all emit, but a
///    30-second target's penultimate window sits inside the catchup margin
///    at the 15:40 pass, so a still-open bucket would read as a mismatch.
///    See `test_verify_targets_exclude_second_scale_frames`.
/// 2. `M1` is the recompute BASELINE — verifying it against itself proves
///    nothing.
///
/// A THIRD filter stood here until 2026-09-19: `is_operator_requested()`,
/// which kept a frame nothing WRITES out of the verifier. It mattered. The
/// verifier recomputes each target from `candles_1m` and reports a
/// `MissingTfRow` for every window where the recompute succeeds and the
/// stored row is absent, so a frame whose writer had been retired produced
/// one finding per bucket per instrument, every run, forever — and the
/// run's summary is an `Immediate` Telegram event, i.e. a page every
/// trading day about a table nobody fills. On the day the operator's
/// nine-frame set landed it was the difference between a silent pass and
/// ~187 false findings per instrument.
///
/// The nine-frame collapse retired it rather than weakening it: `TfIndex`
/// now carries ONLY emitting frames, so the filter could only ever return
/// true, and a filter that cannot filter reads as a live one to the next
/// author. `D1` — the other frame the old filter 3 excluded, because its
/// single window spans the whole session and is still open when the pass
/// runs — no longer exists to exclude either.
///
/// The two that remain are deliberately separate rather than one
/// hand-written list: filter 1 tracks the pass timing, filter 2 tracks the
/// method. A future frame change moves exactly one.
#[must_use]
pub fn tf_verify_targets() -> Vec<TfIndex> {
    TfIndex::ALL
        .into_iter()
        .filter(|tf| !tf.is_second_scale() && !matches!(tf, TfIndex::M1))
        .collect()
}

/// One session-truncated bucket window in IST seconds-of-day.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BucketWindow {
    /// The bucket OPEN (the stored row's `ts` label).
    pub start_secs_of_day: u32,
    /// `min(start + S, 15:30:00)` — 1m membership naturally truncates here
    /// (the aggregator's session gate admits no ≥15:30 tick).
    pub end_effective_secs_of_day: u32,
    /// The last window of the session (possibly partial).
    pub is_final: bool,
}

/// `true` when `segment` is the commodity segment (`MCX_COMM`), whose live
/// candles anchor at `09:00` IST and run through `mcx_persist_end_secs_of_day_ist`.
/// Pure, O(1).
#[must_use]
pub fn is_mcx_segment_str(segment: &str) -> bool {
    segment == "MCX_COMM"
}

/// Exclusive `[open_secs, close_secs)` IST session bounds for `segment` on
/// `date`: `(09:00, mcx_persist_end_secs_of_day_ist(date))` for `MCX_COMM`,
/// `(09:15, 15:45)` for NSE/BSE segments. Pure, O(1).
#[must_use]
pub fn segment_session_bounds(segment: &str, date: NaiveDate) -> (u32, u32) {
    if is_mcx_segment_str(segment) {
        (
            MCX_SESSION_OPEN_SECS_OF_DAY_IST,
            tickvault_common::session_window::mcx_persist_end_secs_of_day_ist(date),
        )
    } else {
        (SESSION_OPEN_SECS_OF_DAY_IST, SESSION_CLOSE_SECS_OF_DAY_IST)
    }
}

/// Per-SID `candles_1m` row cap for `segment`: `1_000` for `MCX_COMM` (up to
/// 899 winter 1m bars), `500` for NSE/BSE segments. Pure, O(1).
#[must_use]
pub fn row_limit_1m_for_segment(segment: &str) -> usize {
    if is_mcx_segment_str(segment) {
        TF_VERIFY_MCX_1M_ROW_LIMIT
    } else {
        TF_VERIFY_1M_ROW_LIMIT
    }
}

/// `true` when `MCX_COMM` instruments must be skipped from this pass because
/// the pass is verifying TODAY while the live MCX session is still open (e.g.
/// the `15:45` NSE pass). Post-MCX same-day runs (`>= 23:34` summer / `>= 23:59`
/// winter), post-midnight `D+1` runs, and past-day backfills all return `false`
/// so `MCX_COMM` is verified on its `09:00`-anchored grid. Pure, O(1).
#[must_use]
pub fn exclude_mcx_from_pass(
    pass_date: NaiveDate,
    now_ist_date: NaiveDate,
    now_ist_secs: u32,
) -> bool {
    tickvault_common::market_hours::mcx_subscription_enabled()
        && now_ist_date == pass_date
        && now_ist_secs
            < tickvault_common::session_window::mcx_persist_end_secs_of_day_ist(pass_date)
}

/// Full trading-day bucket grid for arbitrary `[open_secs, close_secs)` IST
/// bounds and bucket width `tf_secs`. INDEPENDENT of `TfIndex::bucket_start`
/// on purpose. Fails closed to an empty grid when `tf_secs == 0`. Pure.
#[must_use]
pub fn bucket_grid_for_bounds(tf_secs: u32, open_secs: u32, close_secs: u32) -> Vec<BucketWindow> {
    if tf_secs == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut start = open_secs;
    while start < close_secs {
        let natural_end = start.saturating_add(tf_secs);
        out.push(BucketWindow {
            start_secs_of_day: start,
            end_effective_secs_of_day: natural_end.min(close_secs),
            is_final: false,
        });
        start = natural_end;
    }
    if let Some(last) = out.last_mut() {
        last.is_final = true;
    }
    out
}

/// Segment- and date-aware bucket grid: `[09:00, mcx_persist_end)` for
/// `MCX_COMM`, `[09:15, 15:45)` for NSE/BSE segments. Pure.
#[must_use]
pub fn bucket_grid_for_segment(tf_secs: u32, segment: &str, date: NaiveDate) -> Vec<BucketWindow> {
    let (open, close) = segment_session_bounds(segment, date);
    bucket_grid_for_bounds(tf_secs, open, close)
}

/// The full trading-day bucket grid for a bucket size of `tf_secs` seconds:
/// windows `[33_300 + k*S, min(33_300 + (k+1)*S, 55_800))` while the start
/// is inside the session. INDEPENDENT of `TfIndex::bucket_start` on purpose
/// (see the module doc + the tripwire test). Pure.
#[must_use]
pub fn bucket_grid(tf_secs: u32) -> Vec<BucketWindow> {
    bucket_grid_for_bounds(
        tf_secs,
        SESSION_OPEN_SECS_OF_DAY_IST,
        SESSION_CLOSE_SECS_OF_DAY_IST,
    )
}

/// Seconds-of-day of an IST-epoch-nanosecond row timestamp relative to its
/// day start. Pure; may be negative / ≥86400 for a row outside the day
/// window (the caller classifies those off-grid).
#[must_use]
pub fn secs_of_day_from_nanos(ts_nanos: i64, day_start_ist_nanos: i64) -> i64 {
    ts_nanos.saturating_sub(day_start_ist_nanos) / NANOS_PER_SEC
}

/// `true` when `secs_of_day` sits on the `open_secs`-anchored grid inside
/// `[open_secs, close_secs)` for bucket width `tf_secs`. Fails closed to
/// `false` when `tf_secs == 0`. Pure, O(1).
#[must_use]
pub fn is_on_grid_for_bounds(
    secs_of_day: i64,
    tf_secs: u32,
    open_secs: u32,
    close_secs: u32,
) -> bool {
    if tf_secs == 0 {
        return false;
    }
    let open = i64::from(open_secs);
    let close = i64::from(close_secs);
    secs_of_day >= open && secs_of_day < close && (secs_of_day - open) % i64::from(tf_secs) == 0
}

/// Segment- and date-aware grid membership predicate: `09:00`-anchored for
/// `MCX_COMM`, `09:15`-anchored for NSE/BSE segments. Pure, O(1).
#[must_use]
pub fn is_on_grid_for_segment(
    secs_of_day: i64,
    tf_secs: u32,
    segment: &str,
    date: NaiveDate,
) -> bool {
    let (open, close) = segment_session_bounds(segment, date);
    is_on_grid_for_bounds(secs_of_day, tf_secs, open, close)
}

/// `true` when a stored row's seconds-of-day sits exactly on the
/// 09:15-anchored grid for a bucket size of `tf_secs`. An off-grid stored
/// timestamp is the purest anchoring-bug signal. Pure.
#[must_use]
pub fn is_on_grid(secs_of_day: i64, tf_secs: u32) -> bool {
    is_on_grid_for_bounds(
        secs_of_day,
        tf_secs,
        SESSION_OPEN_SECS_OF_DAY_IST,
        SESSION_CLOSE_SECS_OF_DAY_IST,
    )
}

// ---------------------------------------------------------------------------
// Rows, recompute + compare (pure)
// ---------------------------------------------------------------------------

/// One candle row read back from a `candles_*` table (the projected
/// columns: `ts_nanos, open, high, low, close, volume, tick_count`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CandleRow {
    pub ts_nanos: i64,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub volume: i64,
    pub tick_count: i64,
}

/// The recomputed higher-TF values over a window's 1m members.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Recomputed {
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub volume: i64,
    pub tick_count: i64,
}

/// Σ(|volume|) overflowed i64, or a member carried `i64::MIN` (whose absolute
/// value is not representable) — corrupt input data; the window is skipped and
/// the pass degrades (never a silent wrap).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VolumeOverflow;

/// Recompute a higher-TF candle from its window's 1m members (MUST be
/// sorted ascending by ts): O = first open, H = max, L = min, C = last
/// close, V = **Σ |volume| (checked)**, tick_count = Σ (soft signal). `None` on
/// an empty window (zero-tick buckets are never emitted by the aggregator,
/// so absence on both sides is legitimate silence). Pure.
///
/// # Why the MAGNITUDE and not the stored signed values (2026-09-18)
///
/// Since the 2026-09-18 directive the stored `volume` carries the bar's
/// DIRECTION in its sign, and **a signed volume is not additive across
/// timeframes**: five 1-minute bars of `+100, -100, +100, -100, +100` sum to
/// `+100` while the 5-minute bar covering them reads `±500`. Summing the
/// stored values would therefore report a mismatch on nearly every window
/// containing both up and down minutes — a `TF-VERIFY-01` and one
/// `TfConsistencySummary` page every trading day, and a 10,000-row audit
/// budget spent on noise so that a genuine M30/M60 mismatch degrades to
/// count-only. That is the exact shape PR #1919 fixed in this same file, and
/// the rule section that ordered the signing names it as a REJECT.
///
/// What IS conserved is the gross quantity, so that is what this sums and what
/// [`diff_strict_fields`] compares.
///
/// ⚠ **The SIGN is deliberately NOT verified here, and cannot be from this
/// input.** A higher-TF bar's sign comes from its close against the PREVIOUS
/// bar of the SAME timeframe, and that bar is outside the window — the members
/// are the 1-minute rows inside it. Checking it needs the preceding higher-TF
/// row, which this pass does not query. Flagged rather than faked: a
/// magnitude-only check is honest about what it covers, and a sign derived
/// from the wrong baseline would be worse than no check at all.
///
/// # Errors
/// [`VolumeOverflow`] when Σ(|volume|) overflows i64, or a member's volume is
/// `i64::MIN` (corrupt data — no real bar reaches it).
pub fn recompute_window(members: &[CandleRow]) -> Result<Option<Recomputed>, VolumeOverflow> {
    let (Some(first), Some(last)) = (members.first(), members.last()) else {
        return Ok(None);
    };
    let mut high = first.high;
    let mut low = first.low;
    let mut volume: i64 = 0;
    let mut tick_count: i64 = 0;
    for m in members {
        if m.high > high {
            high = m.high;
        }
        if m.low < low {
            low = m.low;
        }
        let gross = m.volume.checked_abs().ok_or(VolumeOverflow)?;
        volume = volume.checked_add(gross).ok_or(VolumeOverflow)?;
        tick_count = tick_count.saturating_add(m.tick_count);
    }
    Ok(Some(Recomputed {
        open: first.open,
        high,
        low,
        close: last.close,
        volume,
        tick_count,
    }))
}

/// Integer-paise comparison key for a 2dp-rounded price. Both sides are
/// `round_to_2dp` outputs of identical f64s (the recompute is pure
/// selection — max/min/first/last commute with monotone rounding), so this
/// survives any JSON float re-serialization wobble while staying EXACT —
/// never a float `|diff| <= epsilon` compare (the §37 house precedent).
#[must_use]
pub fn to_paise(v: f64) -> i64 {
    // Comparison key only (nothing is written back rounded); 2dp prices
    // ×100 fit i64 for every real NSE price.
    // APPROVED: cold-path paise comparison key — truncation impossible in range
    #[allow(clippy::cast_possible_truncation)]
    {
        (v * 100.0).round() as i64
    }
}

/// A strict field of the stored-vs-recomputed comparison.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiffField {
    Open,
    High,
    Low,
    Close,
    Volume,
}

impl DiffField {
    /// Stable wire label (audit `field` SYMBOL).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::High => "high",
            Self::Low => "low",
            Self::Close => "close",
            Self::Volume => "volume",
        }
    }
}

/// Strict-field diff: OHLC via integer-paise equality, volume via exact
/// i64 equality. `tick_count` is deliberately NOT here (soft — legitimate
/// divergence classes exist, e.g. a Dhan tick DiscardLate for 1m but
/// in-bucket for a longer TF). Pure.
#[must_use]
pub fn diff_strict_fields(stored: &CandleRow, rec: &Recomputed) -> Vec<DiffField> {
    let mut out = Vec::new();
    if to_paise(stored.open) != to_paise(rec.open) {
        out.push(DiffField::Open);
    }
    if to_paise(stored.high) != to_paise(rec.high) {
        out.push(DiffField::High);
    }
    if to_paise(stored.low) != to_paise(rec.low) {
        out.push(DiffField::Low);
    }
    if to_paise(stored.close) != to_paise(rec.close) {
        out.push(DiffField::Close);
    }
    // MAGNITUDE only. `rec.volume` is already `Sigma |1m volume|`; the stored
    // higher-TF value carries its own bar direction in its sign, and signed
    // volume does not add across timeframes (see `recompute_window`). A
    // `checked_abs` of `None` means the stored value is `i64::MIN`, which no
    // real bar reaches — reporting it as a diff is correct.
    if stored.volume.checked_abs() != Some(rec.volume) {
        out.push(DiffField::Volume);
    }
    out
}

/// Sorts + de-duplicates rows by `ts_nanos`, keeping the FIRST row per key
/// as returned (stable within one response — the stable sort preserves the
/// server's arrival order among equal keys, so WHICH duplicate is "first"
/// may differ across runs) and returning the duplicated keys — DEDUP
/// should make duplicates impossible, so their presence is a paging
/// finding. Pure.
#[must_use]
pub fn dedup_sorted_rows(mut rows: Vec<CandleRow>) -> (Vec<CandleRow>, Vec<i64>) {
    rows.sort_by_key(|r| r.ts_nanos);
    let mut dup_ts = Vec::new();
    let mut out: Vec<CandleRow> = Vec::with_capacity(rows.len());
    for r in rows {
        if out.last().is_some_and(|prev| prev.ts_nanos == r.ts_nanos) {
            if dup_ts.last() != Some(&r.ts_nanos) {
                dup_ts.push(r.ts_nanos);
            }
            continue;
        }
        out.push(r);
    }
    (out, dup_ts)
}

/// One finding cell drafted by the pure compare (identity added by the
/// pass when it builds the audit row).
#[derive(Clone, Debug, PartialEq)]
pub struct FindingDraft {
    pub tf: &'static str,
    pub bucket_secs_of_day: i64,
    pub category: FindingCategory,
    pub field: &'static str,
    pub stored_value: f64,
    pub recomputed_value: f64,
    pub stored_volume: i64,
    pub recomputed_volume: i64,
    pub one_m_rows: i64,
}

/// Pure per-(instrument, TF) compare counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TfCompareCounts {
    pub buckets_compared: u64,
    pub bucket_gaps: u64,
    pub soft_tick_count: u64,
    pub volume_overflows: u64,
    /// Buckets whose natural end was past the live side's sealed floor at the
    /// read: skipped, never judged missing (plan item M3).
    pub unsealed_at_read: u64,
    /// Mismatching buckets of the `ExtremeStraddle` shape (plan item M3).
    pub attributed_extreme: u64,
    /// Mismatching buckets of the `FirstTrade` shape (plan item M3).
    pub attributed_first_trade: u64,
}

/// Compare ONE instrument's stored rows of ONE higher TF against the
/// recompute over its (sorted, de-duplicated) 1m rows. Pure — O(rows) with
/// a single sweep over the grid.
///
/// `sealed_through_secs_of_day` (plan item M3, 2026-10-26): when `Some`, a
/// bucket whose NATURAL end (start plus the frame, not cut at the close) is
/// past it had not sealed when the run read, so it is skipped and counted
/// in `unsealed_at_read`, never reported missing. A mismatching bucket of a
/// shape the fold produces by design
/// ([`crate::tf_consistency_readiness::attributed_wider_shape`]) is counted
/// on its own and is not a finding.
struct CompareGrid<'a, F: Fn(i64) -> bool> {
    windows: &'a [BucketWindow],
    on_grid: F,
    session_open_secs_of_day: i64,
}

#[must_use]
pub fn compare_tf(
    tf: TfIndex,
    rows_1m_sorted: &[CandleRow],
    stored_rows: &[CandleRow],
    day_start_ist_nanos: i64,
    sealed_through_secs_of_day: Option<i64>,
) -> (Vec<FindingDraft>, TfCompareCounts) {
    let tf_secs = tf.seconds_per_bucket();
    let windows = bucket_grid(tf_secs);
    compare_tf_with_grid(
        tf,
        CompareGrid {
            windows: &windows,
            on_grid: |sod| is_on_grid(sod, tf_secs),
            session_open_secs_of_day: i64::from(SESSION_OPEN_SECS_OF_DAY_IST),
        },
        rows_1m_sorted,
        stored_rows,
        day_start_ist_nanos,
        sealed_through_secs_of_day,
    )
}

/// Segment- and date-aware counterpart of [`compare_tf`]: uses the `09:00`-anchored
/// `[09:00, mcx_persist_end_secs_of_day_ist(date))` grid and `09:00` FirstTrade
/// anchor for `MCX_COMM`, and the `09:15`-anchored `[09:15, 15:45)` grid for
/// NSE/BSE segments. Pure.
#[must_use]
pub fn compare_tf_for_segment(
    tf: TfIndex,
    segment: &str,
    date: NaiveDate,
    rows_1m_sorted: &[CandleRow],
    stored_rows: &[CandleRow],
    day_start_ist_nanos: i64,
    sealed_through_secs_of_day: Option<i64>,
) -> (Vec<FindingDraft>, TfCompareCounts) {
    let tf_secs = tf.seconds_per_bucket();
    let (open, _) = segment_session_bounds(segment, date);
    let windows = bucket_grid_for_segment(tf_secs, segment, date);
    compare_tf_with_grid(
        tf,
        CompareGrid {
            windows: &windows,
            on_grid: |sod| is_on_grid_for_segment(sod, tf_secs, segment, date),
            session_open_secs_of_day: i64::from(open),
        },
        rows_1m_sorted,
        stored_rows,
        day_start_ist_nanos,
        sealed_through_secs_of_day,
    )
}

fn compare_tf_with_grid<F: Fn(i64) -> bool>(
    tf: TfIndex,
    grid: CompareGrid<'_, F>,
    rows_1m_sorted: &[CandleRow],
    stored_rows: &[CandleRow],
    day_start_ist_nanos: i64,
    sealed_through_secs_of_day: Option<i64>,
) -> (Vec<FindingDraft>, TfCompareCounts) {
    use crate::tf_consistency_readiness::{AttributedShape, attributed_wider_shape_with_open};
    let CompareGrid {
        windows,
        on_grid,
        session_open_secs_of_day,
    } = grid;
    let tf_secs = tf.seconds_per_bucket();
    let tf_label = tf.display_name();
    let mut findings = Vec::new();
    let mut counts = TfCompareCounts::default();

    // Index stored rows by seconds-of-day; classify off-grid + duplicates.
    let mut stored_by_sod: HashMap<i64, CandleRow> = HashMap::with_capacity(stored_rows.len());
    for r in stored_rows {
        let sod = secs_of_day_from_nanos(r.ts_nanos, day_start_ist_nanos);
        if !on_grid(sod) {
            findings.push(FindingDraft {
                tf: tf_label,
                bucket_secs_of_day: sod,
                category: FindingCategory::OffGridTs,
                field: "n/a",
                stored_value: r.close,
                recomputed_value: 0.0,
                stored_volume: r.volume,
                recomputed_volume: 0,
                one_m_rows: 0,
            });
            continue;
        }
        if stored_by_sod.contains_key(&sod) {
            findings.push(FindingDraft {
                tf: tf_label,
                bucket_secs_of_day: sod,
                category: FindingCategory::DuplicateKey,
                field: "n/a",
                stored_value: r.close,
                recomputed_value: 0.0,
                stored_volume: r.volume,
                recomputed_volume: 0,
                one_m_rows: 0,
            });
            // Compare on the FIRST row seen (server-order-dependent
            // across runs; stable within this one response).
            continue;
        }
        stored_by_sod.insert(sod, *r);
    }

    let first_1m_secs_of_day = rows_1m_sorted
        .first()
        .map(|r| secs_of_day_from_nanos(r.ts_nanos, day_start_ist_nanos));

    // Single sweep: assign sorted 1m rows to windows via a moving cursor.
    let mut cursor = 0usize;
    for w in windows {
        let start = i64::from(w.start_secs_of_day);
        let end = i64::from(w.end_effective_secs_of_day);
        // Advance past rows before the window (defensive — rows outside
        // the session cannot exist for gated instruments).
        while cursor < rows_1m_sorted.len()
            && secs_of_day_from_nanos(rows_1m_sorted[cursor].ts_nanos, day_start_ist_nanos) < start
        {
            cursor += 1;
        }
        let member_start = cursor;
        while cursor < rows_1m_sorted.len()
            && secs_of_day_from_nanos(rows_1m_sorted[cursor].ts_nanos, day_start_ist_nanos) < end
        {
            cursor += 1;
        }
        let members = &rows_1m_sorted[member_start..cursor];
        let one_m_rows = members.len() as i64;
        let stored = stored_by_sod.remove(&start);

        let natural_end = start.saturating_add(i64::from(tf_secs));
        if sealed_through_secs_of_day.is_some_and(|floor| natural_end > floor) {
            if stored.is_some() || !members.is_empty() {
                counts.unsealed_at_read = counts.unsealed_at_read.saturating_add(1);
            }
            continue;
        }

        let recomputed = match recompute_window(members) {
            Ok(r) => r,
            Err(VolumeOverflow) => {
                counts.volume_overflows = counts.volume_overflows.saturating_add(1);
                continue; // corrupt input — the pass degrades; never a wrap.
            }
        };

        match (stored, recomputed) {
            (Some(s), Some(rec)) => {
                counts.buckets_compared = counts.buckets_compared.saturating_add(1);
                let fields = diff_strict_fields(&s, &rec);
                let shape = if fields.is_empty() {
                    None
                } else {
                    attributed_wider_shape_with_open(
                        &s,
                        &rec,
                        start,
                        first_1m_secs_of_day,
                        session_open_secs_of_day,
                    )
                };
                match shape {
                    Some(AttributedShape::ExtremeStraddle) => {
                        counts.attributed_extreme = counts.attributed_extreme.saturating_add(1);
                    }
                    Some(AttributedShape::FirstTrade) => {
                        counts.attributed_first_trade =
                            counts.attributed_first_trade.saturating_add(1);
                    }
                    None => {}
                }
                for field in fields.into_iter().filter(|_| shape.is_none()) {
                    let (sv, rv) = match field {
                        DiffField::Open => (s.open, rec.open),
                        DiffField::High => (s.high, rec.high),
                        DiffField::Low => (s.low, rec.low),
                        DiffField::Close => (s.close, rec.close),
                        // Exact i64 volumes ride the LONG columns — never a
                        // lossy i64→f64 widening in the DOUBLE cells.
                        DiffField::Volume => (0.0, 0.0),
                    };
                    findings.push(FindingDraft {
                        tf: tf_label,
                        bucket_secs_of_day: start,
                        category: FindingCategory::Mismatch,
                        field: field.as_str(),
                        stored_value: sv,
                        recomputed_value: rv,
                        stored_volume: s.volume,
                        recomputed_volume: rec.volume,
                        one_m_rows,
                    });
                }
                if s.tick_count != rec.tick_count {
                    counts.soft_tick_count = counts.soft_tick_count.saturating_add(1);
                }
                let window_minutes =
                    i64::from(w.end_effective_secs_of_day - w.start_secs_of_day) / 60;
                if one_m_rows < window_minutes {
                    counts.bucket_gaps = counts.bucket_gaps.saturating_add(1);
                }
            }
            (None, Some(rec)) => {
                findings.push(FindingDraft {
                    tf: tf_label,
                    bucket_secs_of_day: start,
                    category: FindingCategory::MissingTfRow,
                    field: "n/a",
                    stored_value: 0.0,
                    recomputed_value: rec.close,
                    stored_volume: 0,
                    recomputed_volume: rec.volume,
                    one_m_rows,
                });
            }
            (Some(s), None) => {
                findings.push(FindingDraft {
                    tf: tf_label,
                    bucket_secs_of_day: start,
                    category: FindingCategory::No1mCoverage,
                    field: "n/a",
                    stored_value: s.close,
                    recomputed_value: 0.0,
                    stored_volume: s.volume,
                    recomputed_volume: 0,
                    one_m_rows: 0,
                });
            }
            (None, None) => {}
        }
    }
    (findings, counts)
}

// ---------------------------------------------------------------------------
// SQL builders (pure — every literal is an i64/const; no user input)
//
// REGRESSION LOCK (the cross_verify_1m 2026-07-10 lesson, empirically
// confirmed on the pinned QuestDB 9.3.5): a bare integer literal compared
// against a TIMESTAMP column is interpreted as epoch MICROSECONDS; `(ts/1)`
// projects MICROS, so the key is re-scaled `* 1000` back to nanoseconds.
// ---------------------------------------------------------------------------

fn day_bounds_micros(day_start_ist_nanos: i64) -> (i64, i64) {
    let start = day_start_ist_nanos / 1_000;
    (start, start.saturating_add(SECS_PER_DAY * MICROS_PER_SEC))
}

/// Per-SID `candles_1m` day query — micros WHERE window, nanos-projected
/// key, feed-scoped, ordered, explicitly LIMIT-bounded. Pure.
#[must_use]
pub fn select_1m_sql(
    feed: &str,
    security_id: i64,
    segment: &str,
    day_start_ist_nanos: i64,
) -> String {
    let (start, end) = day_bounds_micros(day_start_ist_nanos);
    // 2026-07-18 LIMIT+1 probe: fetch ONE row past the cap so an
    // exact-boundary day is complete; `> cap` rows proves truncation.
    let fetch_limit = TF_VERIFY_1M_ROW_LIMIT.saturating_add(1);
    format!(
        "SELECT (ts / 1) * 1000 AS ts_nanos, open, high, low, close, volume, tick_count \
         FROM candles_1m \
         WHERE security_id = {security_id} AND segment = '{segment}' AND feed = '{feed}' \
         AND ts >= {start} AND ts < {end} ORDER BY ts ASC LIMIT {fetch_limit}"
    )
}

/// Segment-aware `candles_1m` day query: uses `TF_VERIFY_MCX_1M_ROW_LIMIT + 1`
/// for `MCX_COMM` (up to 899 winter 1m bars) and delegates to [`select_1m_sql`]
/// for NSE/BSE segments. Pure.
#[must_use]
pub fn select_1m_sql_for_segment(
    feed: &str,
    security_id: i64,
    segment: &str,
    day_start_ist_nanos: i64,
) -> String {
    if !is_mcx_segment_str(segment) {
        return select_1m_sql(feed, security_id, segment, day_start_ist_nanos);
    }
    let (start, end) = day_bounds_micros(day_start_ist_nanos);
    let fetch_limit = TF_VERIFY_MCX_1M_ROW_LIMIT.saturating_add(1);
    format!(
        "SELECT (ts / 1) * 1000 AS ts_nanos, open, high, low, close, volume, tick_count \
         FROM candles_1m \
         WHERE security_id = {security_id} AND segment = '{segment}' AND feed = '{feed}' \
         AND ts >= {start} AND ts < {end} ORDER BY ts ASC LIMIT {fetch_limit}"
    )
}

/// Per-SID UNION ALL with one arm per [`tf_verify_targets`] frame (today
/// 5: `candles_3m`, `_5m`, `_15m`, `_30m`, `_60m`), each arm tagged with its
/// display label. Pure; excludes `candles_1m` (the baseline). There is no
/// `candles_1d` to exclude since the 2026-09-19 nine-frame collapse.
#[must_use]
pub fn select_tf_union_sql(
    feed: &str,
    security_id: i64,
    segment: &str,
    day_start_ist_nanos: i64,
) -> String {
    let (start, end) = day_bounds_micros(day_start_ist_nanos);
    let arms: Vec<String> = tf_verify_targets()
        .into_iter()
        .map(|tf| {
            format!(
                "SELECT '{label}' AS tf, (ts / 1) * 1000 AS ts_nanos, \
                 open, high, low, close, volume, tick_count \
                 FROM {table} \
                 WHERE security_id = {security_id} AND segment = '{segment}' \
                 AND feed = '{feed}' AND ts >= {start} AND ts < {end}",
                label = tf.display_name(),
                table = tf.table_name(),
            )
        })
        .collect();
    // M4: wrap the UNION in a subquery so the LIMIT binds to the WHOLE
    // union (the discovery-builder shape) — a bare LIMIT after the last
    // UNION ALL arm binds unreliably on QuestDB.
    // 2026-07-18 LIMIT+1 probe (see select_1m_sql).
    let fetch_limit = TF_VERIFY_TF_UNION_ROW_LIMIT.saturating_add(1);
    format!(
        "SELECT * FROM ({}) LIMIT {fetch_limit}",
        arms.join(" UNION ALL ")
    )
}

/// Per-feed instrument discovery: DISTINCT (security_id, segment) over a
/// UNION of `candles_1m` + the 10 higher-TF tables for the day window —
/// higher-TF tables INCLUDED so a phantom TF row with no 1m data is still
/// discovered. Pure.
#[must_use]
pub fn select_instruments_sql(feed: &str, day_start_ist_nanos: i64) -> String {
    select_instruments_sql_for_scope(feed, day_start_ist_nanos, TfVerifySegmentScope::All)
}

/// Segment-scoped counterpart of [`select_instruments_sql`]: Pass-2 MCX
/// (`TfVerifySegmentScope::McxOnly`) restricts discovery to `segment =
/// 'MCX_COMM'` so Pass 2 verifies only commodity contracts without scanning
/// 25k NSE/BSE symbols or falsely classifying an MCX-empty day as `blind`.
/// Pure.
#[must_use]
pub fn select_instruments_sql_for_scope(
    feed: &str,
    day_start_ist_nanos: i64,
    scope: TfVerifySegmentScope,
) -> String {
    let (start, end) = day_bounds_micros(day_start_ist_nanos);
    let seg_clause = match scope {
        TfVerifySegmentScope::McxOnly => " AND segment = 'MCX_COMM'",
        TfVerifySegmentScope::All | TfVerifySegmentScope::ExcludeMcx => "",
    };
    let mut tables: Vec<&'static str> = vec![TfIndex::M1.table_name()];
    tables.extend(tf_verify_targets().into_iter().map(TfIndex::table_name));
    let arms: Vec<String> = tables
        .into_iter()
        .map(|table| {
            format!(
                "SELECT security_id, segment FROM {table} \
                 WHERE feed = '{feed}'{seg_clause} AND ts >= {start} AND ts < {end}"
            )
        })
        .collect();
    // 2026-07-18 LIMIT+1 probe (see select_1m_sql).
    let fetch_limit = TF_VERIFY_DISCOVERY_ROW_LIMIT.saturating_add(1);
    format!(
        "SELECT DISTINCT security_id, segment FROM ({}) LIMIT {fetch_limit}",
        arms.join(" UNION ALL ")
    )
}

/// HIGH-3 (dead-fold false-OK, 2026-07-16): bounded COUNT of the SOURCE
/// rows for a (feed, day) window. Fired ONLY when candle discovery came
/// back EMPTY — "zero candles" is genuinely NoData only when the source is
/// ALSO empty; source-rows-without-candles means the fold died silently and
/// the pass must classify Blind (High), never NoData (Info). Same micros
/// WHERE window shape as the sibling builders. Pure.
///
/// **RE-POINTED 2026-09-16, from `rest_spot_1m` to `ticks`.** The original
/// docblock justified the check with "the REST-era bar-fold is the SOLE
/// `candles_*` author". That premise stopped being true on 2026-08-11, when
/// the Dhan live lane took over candle authorship — so for a month this
/// check has been asking a table that is not the source of the candles it
/// guards. The per-minute REST writer is deleted as of today, which would
/// have frozen that count at zero for every future day and silently
/// downgraded this pass from **Blind (High Telegram)** to **NoData (Info)**
/// on exactly the case it exists to catch.
///
/// Deleting the check was the smaller diff and would have been an
/// UNDECLARED alarm-severity reduction. Re-pointing it at `ticks` — the
/// live lane's own source — preserves the intent and repairs the stale
/// premise in the same change. It is the same question, finally asked of
/// the right table.
#[must_use]
pub fn select_source_row_count_sql(feed: &str, day_start_ist_nanos: i64) -> String {
    select_source_row_count_sql_for_scope(feed, day_start_ist_nanos, TfVerifySegmentScope::All)
}

/// Segment-scoped counterpart of [`select_source_row_count_sql`]: Pass-2 MCX
/// counts only `segment = 'MCX_COMM'` ticks so an NSE-only day with zero MCX
/// ticks honestly reads `no_data` instead of false `blind`. Pure.
#[must_use]
pub fn select_source_row_count_sql_for_scope(
    feed: &str,
    day_start_ist_nanos: i64,
    scope: TfVerifySegmentScope,
) -> String {
    let (start, end) = day_bounds_micros(day_start_ist_nanos);
    let seg_clause = match scope {
        TfVerifySegmentScope::McxOnly => " AND segment = 'MCX_COMM'",
        TfVerifySegmentScope::All | TfVerifySegmentScope::ExcludeMcx => "",
    };
    format!(
        "SELECT count(*) FROM {TICKS_TABLE} \
         WHERE feed = '{feed}'{seg_clause} AND ts >= {start} AND ts < {end}"
    )
}

// ---------------------------------------------------------------------------
// /exec dataset parsing (pure — skip-malformed, never panics)
// ---------------------------------------------------------------------------

fn json_dataset(body: &str) -> Result<Vec<serde_json::Value>, String> {
    let v: serde_json::Value =
        serde_json::from_str(body).map_err(|e| format!("malformed JSON: {e}"))?;
    let rows = v
        .get("dataset")
        .and_then(|d| d.as_array())
        .ok_or_else(|| "missing dataset".to_string())?;
    Ok(rows.clone())
}

fn row_i64(cols: &[serde_json::Value], idx: usize) -> Option<i64> {
    cols.get(idx).and_then(|c| {
        c.as_i64().or_else(|| {
            // Cold-path JSON fallback for numeric columns QuestDB may
            // serialize as floats; matches the cross_verify volume parse.
            // APPROVED: cold-path float-to-i64 column fallback precedent
            #[allow(clippy::cast_possible_truncation)]
            c.as_f64().map(|f| f as i64)
        })
    })
}

fn candle_row_from_cols(cols: &[serde_json::Value], offset: usize) -> Option<CandleRow> {
    Some(CandleRow {
        ts_nanos: row_i64(cols, offset)?,
        open: cols.get(offset + 1)?.as_f64()?,
        high: cols.get(offset + 2)?.as_f64()?,
        low: cols.get(offset + 3)?.as_f64()?,
        close: cols.get(offset + 4)?.as_f64()?,
        volume: row_i64(cols, offset + 5).unwrap_or(0),
        tick_count: row_i64(cols, offset + 6).unwrap_or(0),
    })
}

/// Parse the per-SID `candles_1m` dataset. `truncated` = MORE than `limit`
/// rows came back (the query fetches `limit + 1` — the 2026-07-18 LIMIT+1
/// probe — so `len > limit` proves genuine truncation while an
/// exact-boundary `len == limit` day is legitimately complete; the tripwire
/// is still never a silent partial compare).
///
/// # Errors
/// Malformed body (not JSON / no dataset). Individual bad rows are skipped.
pub fn parse_1m_dataset(body: &str, limit: usize) -> Result<(Vec<CandleRow>, bool), String> {
    let rows = json_dataset(body)?;
    let truncated = rows.len() > limit;
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        let Some(cols) = row.as_array() else { continue };
        if let Some(r) = candle_row_from_cols(cols, 0) {
            out.push(r);
        }
    }
    Ok((out, truncated))
}

/// Parse the per-SID higher-TF UNION dataset (`[tf, ts_nanos, o, h, l, c,
/// volume, tick_count]`). Unknown tf labels are skipped (cannot happen for
/// SQL we built; defensive). `truncated` as above.
///
/// # Errors
/// Malformed body (not JSON / no dataset).
pub fn parse_tf_union_dataset(
    body: &str,
    limit: usize,
) -> Result<(Vec<(TfIndex, CandleRow)>, bool), String> {
    let rows = json_dataset(body)?;
    let truncated = rows.len() > limit;
    // PERF: the label→TfIndex lookup table is hoisted ABOVE the row loop —
    // a fresh tf_verify_targets() Vec per ROW allocated quadratically.
    let targets = tf_verify_targets();
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        let Some(cols) = row.as_array() else { continue };
        let Some(label) = cols.first().and_then(|c| c.as_str()) else {
            continue;
        };
        let Some(tf) = targets
            .iter()
            .copied()
            .find(|tf| tf.display_name() == label)
        else {
            continue;
        };
        if let Some(r) = candle_row_from_cols(cols, 1) {
            out.push((tf, r));
        }
    }
    Ok((out, truncated))
}

/// Parse the discovery dataset (`[security_id, segment]`). `truncated` as
/// above.
///
/// # Errors
/// Malformed body (not JSON / no dataset).
pub fn parse_instruments_dataset(
    body: &str,
    limit: usize,
) -> Result<(Vec<(i64, String)>, bool), String> {
    let rows = json_dataset(body)?;
    let truncated = rows.len() > limit;
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        let Some(cols) = row.as_array() else { continue };
        let (Some(sid), Some(segment)) = (row_i64(cols, 0), cols.get(1).and_then(|c| c.as_str()))
        else {
            continue;
        };
        out.push((sid, segment.to_string()));
    }
    Ok((out, truncated))
}

/// Parse a single-cell COUNT dataset (`{"dataset": [[N]]}`). `None` on any
/// malformed shape — the caller treats that as a failed read (degraded),
/// never as zero. Pure.
#[must_use]
pub fn parse_count_dataset(body: &str) -> Option<i64> {
    let rows = json_dataset(body).ok()?;
    let cols = rows.first()?.as_array()?;
    row_i64(cols, 0)
}

// ---------------------------------------------------------------------------
// Run status + summary (pure)
// ---------------------------------------------------------------------------

/// Honest per-pass / per-run verdict (audit Rule 11 — `compared == 0`
/// never reads as a pass).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunStatus {
    /// Coverage + zero paging findings — the verdict is trustworthy.
    Pass,
    /// ≥1 paging finding (mismatch / missing / no-coverage / off-grid /
    /// duplicate) — the operator must judge the audit rows.
    MismatchFound,
    /// Some leg degraded (query/truncation/flush/budget) — the run cannot
    /// vouch for the full universe.
    Degraded,
    /// Zero candles compared while rows existed (or reads failed) — the
    /// run vouches for NOTHING.
    Blind,
    /// Zero rows on BOTH sides and zero failures — feed off; genuinely
    /// nothing to check (never a daily High page).
    NoData,
}

impl RunStatus {
    /// Stable wire label (`tv_tf_verify_runs_total{status}` + Telegram).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::MismatchFound => "mismatch",
            Self::Degraded => "degraded",
            Self::Blind => "blind",
            Self::NoData => "no_data",
        }
    }
}

/// Classify one pass. Precedence (design contract): `compared == 0` with
/// rows seen or any degrade → Blind; `compared == 0` clean-and-empty →
/// NoData; paging findings → MismatchFound; degraded → Degraded; else
/// Pass. Pure.
#[must_use]
pub fn classify_run_status(
    buckets_compared: u64,
    paging_findings: u64,
    degraded: bool,
    rows_seen: bool,
) -> RunStatus {
    if buckets_compared == 0 {
        if rows_seen || degraded {
            return RunStatus::Blind;
        }
        return RunStatus::NoData;
    }
    if paging_findings > 0 {
        return RunStatus::MismatchFound;
    }
    if degraded {
        return RunStatus::Degraded;
    }
    RunStatus::Pass
}

/// HIGH-3 (2026-07-16): the empty-discovery source check — a positive
/// source (`ticks`) row count while candle discovery is EMPTY means the
/// bar-fold (the sole `candles_*` author) produced nothing; the pass must
/// mark the source as seen so `classify_run_status` yields Blind, never
/// NoData. Pure.
#[must_use]
pub fn empty_candles_with_source_rows_is_blind(source_rows: i64) -> bool {
    source_rows > 0
}

/// Combine the two per-pass statuses into the run verdict: both feeds off
/// → NoData; nothing comparable anywhere → Blind; any paging finding →
/// MismatchFound; any degraded/blind leg → Degraded; else Pass (a
/// feed-off NoData leg never demotes the other leg's Pass). Pure.
#[must_use]
pub fn combine_statuses(a: RunStatus, b: RunStatus) -> RunStatus {
    use RunStatus::{Blind, Degraded, MismatchFound, NoData, Pass};
    match (a, b) {
        (NoData, NoData) => NoData,
        (Blind | NoData, Blind | NoData) => Blind,
        (MismatchFound, _) | (_, MismatchFound) => MismatchFound,
        (Blind | Degraded, _) | (_, Blind | Degraded) => Degraded,
        (Pass, Pass) | (Pass, NoData) | (NoData, Pass) => Pass,
    }
}

/// Per-(feed, date) pass counters.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PassStats {
    pub date_label: String,
    pub instruments: u64,
    pub buckets_compared: u64,
    pub mismatch_cells: u64,
    pub missing_tf_rows: u64,
    pub no_coverage: u64,
    pub off_grid: u64,
    pub duplicates: u64,
    pub bucket_gaps: u64,
    pub soft_tick_count: u64,
    pub query_failures: u64,
    pub rows_seen: bool,
    pub degraded: bool,
    /// Buckets not yet sealed when the run read (plan item M3). Never pages.
    pub unsealed_at_read: u64,
    /// Mismatches of the `ExtremeStraddle` shape (plan item M3). Never pages.
    pub attributed_extreme: u64,
    /// Mismatches of the `FirstTrade` shape (plan item M3). Never pages.
    pub attributed_first_trade: u64,
    /// Differences and absent rows seen while the candles were not all in the
    /// tables: not judged, so never a finding and never a pass (2026-12-24).
    pub unjudged_unsettled: u64,
    /// Findings gone on the second read of a contract (2026-12-24).
    pub cleared_on_recheck: u64,
}

impl PassStats {
    /// Total paging-class findings (the TF-VERIFY-01 trigger). Pure.
    #[must_use]
    pub fn paging_findings(&self) -> u64 {
        self.mismatch_cells
            .saturating_add(self.missing_tf_rows)
            .saturating_add(self.no_coverage)
            .saturating_add(self.off_grid)
            .saturating_add(self.duplicates)
    }
}

/// The run-level summary the boot wiring converts into the typed
/// `TfConsistencySummary` Telegram event.
#[derive(Clone, Debug, PartialEq)]
pub struct TfConsistencySummaryData {
    pub dhan_date_ist: String,
    pub instruments: u64,
    pub buckets_compared: u64,
    pub mismatches: u64,
    pub missing_tf_rows: u64,
    pub no_coverage: u64,
    pub off_grid: u64,
    pub duplicates: u64,
    pub degraded: bool,
    pub truncated: bool,
    pub status_label: String,
    pub top_detail: Vec<String>,
}

/// IST 12-hour rendering of a seconds-of-day instant ("9:15 AM",
/// "3:29 PM") — the Telegram commandment 9 form. Pure.
#[must_use]
pub fn format_ist_12h(secs_of_day: i64) -> String {
    let sod = secs_of_day.rem_euclid(SECS_PER_DAY);
    let hour24 = sod / 3600;
    let minute = (sod % 3600) / 60;
    let (hour12, suffix) = match hour24 {
        0 => (12, "AM"),
        1..=11 => (hour24, "AM"),
        12 => (12, "PM"),
        _ => (hour24 - 12, "PM"),
    };
    format!("{hour12}:{minute:02} {suffix}")
}

/// One plain-English offender line for the Telegram top-detail block
/// (no library names, no file paths — the 10 commandments). Pure.
#[must_use]
pub fn detail_line(feed: &str, segment: &str, security_id: i64, d: &FindingDraft) -> String {
    let when = format_ist_12h(d.bucket_secs_of_day);
    match d.category {
        FindingCategory::Mismatch => {
            if d.field == "volume" {
                format!(
                    "{feed} {segment} id {security_id} {tf} {when}: volume stored \
                     {sv} recomputed {rv}",
                    tf = d.tf,
                    sv = d.stored_volume,
                    rv = d.recomputed_volume,
                )
            } else {
                format!(
                    "{feed} {segment} id {security_id} {tf} {when}: {field} stored \
                     {sv:.2} recomputed {rv:.2}",
                    tf = d.tf,
                    field = d.field,
                    sv = d.stored_value,
                    rv = d.recomputed_value,
                )
            }
        }
        FindingCategory::MissingTfRow => format!(
            "{feed} {segment} id {security_id} {tf} {when}: candle missing \
             (1-minute data present)",
            tf = d.tf,
        ),
        FindingCategory::No1mCoverage => format!(
            "{feed} {segment} id {security_id} {tf} {when}: candle has no \
             1-minute data behind it",
            tf = d.tf,
        ),
        FindingCategory::OffGridTs => {
            let grid = if is_mcx_segment_str(segment) {
                "9:00"
            } else {
                "9:15"
            };
            format!(
                "{feed} {segment} id {security_id} {tf} {when}: timestamp is off \
                 the {grid} grid",
                tf = d.tf,
            )
        }
        FindingCategory::DuplicateKey => format!(
            "{feed} {segment} id {security_id} {tf} {when}: duplicate rows \
             for one key",
            tf = d.tf,
        ),
    }
}

/// Convert the process-global always-on set (`(security_id, segment_code)`
/// — GIFT Nifty today) into the `(security_id, segment_str)` form the
/// discovery rows use. Always-on instruments are EXCLUDED from the
/// compare (midnight-only seals + pre-open clamp semantics). Pure.
#[must_use]
pub fn always_on_string_set(set: &HashSet<(u64, u8)>) -> HashSet<(i64, String)> {
    set.iter()
        .filter_map(|(sid, code)| {
            i64::try_from(*sid)
                .ok()
                .map(|sid| (sid, segment_code_to_str(*code).to_string()))
        })
        .collect()
}

/// H2 — state-independent always-on detection. `true` when ANY parsed 1m
/// baseline row for the target day sits outside the `[09:15:00, 15:30:00)`
/// IST session window. Only always-on instruments (GIFT Nifty) can carry
/// out-of-session 1m rows — the aggregator's session gate blocks everyone
/// else — so this identifies always-on membership from the DATA itself,
/// even when the process-global `always_on::current()` set is empty (the
/// FAST crash-recovery boot arm never initializes it). Applied BEFORE any
/// classification (including `off_grid_ts`). Pure.
#[must_use]
pub fn has_out_of_session_1m_row(rows_1m: &[CandleRow], day_start_ist_nanos: i64) -> bool {
    rows_1m.iter().any(|r| {
        let sod = secs_of_day_from_nanos(r.ts_nanos, day_start_ist_nanos);
        sod < i64::from(SESSION_OPEN_SECS_OF_DAY_IST)
            || sod >= i64::from(SESSION_CLOSE_SECS_OF_DAY_IST)
    })
}

/// Segment- and date-aware counterpart of [`has_out_of_session_1m_row`]:
/// `MCX_COMM` rows are in-session inside `[09:00, mcx_persist_end_secs_of_day_ist(date))`,
/// while NSE/BSE rows use `[09:15, 15:45)`. Pure.
#[must_use]
pub fn has_out_of_session_1m_row_for_segment(
    rows_1m: &[CandleRow],
    day_start_ist_nanos: i64,
    segment: &str,
    date: NaiveDate,
) -> bool {
    let (open, close) = segment_session_bounds(segment, date);
    rows_1m.iter().any(|r| {
        let sod = secs_of_day_from_nanos(r.ts_nanos, day_start_ist_nanos);
        sod < i64::from(open) || sod >= i64::from(close)
    })
}

/// L8 — second-order SQL-injection defense. A discovered `segment` string
/// comes back from the database and is re-interpolated into the follow-up
/// per-SID queries, so it MUST be one of the exact literals
/// `segment_code_to_str` can produce (the 8 known segment strings; the
/// `"UNKNOWN"` fallback arm is deliberately NOT allowlisted).
/// `segment_str_to_code` IS that exact allowlist — a poisoned segment
/// (e.g. `x' OR '1'='1`) is refused and never reaches a query. Pure.
#[must_use]
pub fn is_allowlisted_segment(segment: &str) -> bool {
    segment_str_to_code(segment).is_some()
}

/// SEC — the `/exec` response-body cap classify arm: `true` when the body
/// exceeds [`TF_VERIFY_MAX_RESPONSE_BYTES`], in which case the caller
/// refuses it (stage `oversize`) BEFORE any JSON parse. Pure.
#[must_use]
pub fn response_exceeds_cap(body_len: usize) -> bool {
    body_len > TF_VERIFY_MAX_RESPONSE_BYTES
}

/// L7(a) + L7-completion (refuter round 2) — pure refusal decision for a
/// FORCED run (`TICKVAULT_TF_VERIFY_NOW`).
/// Refused on a non-trading day without a DATE (nothing to verify — the
/// scoreboard round-5 mechanic) AND — whenever the run targets TODAY,
/// i.e. bare `NOW` OR `NOW` + `DATE=today` (the round-1 bypass) — on a
/// trading day BEFORE the 15:40 IST trigger (today's candles are still
/// being sealed — verifying them would page false findings). `NOW` +
/// `DATE` for a PAST trading day is validated separately and is never
/// refused here; `DATE=today` AT/AFTER the trigger is allowed.
/// `None` = run proceeds. Pure.
#[must_use]
pub fn forced_run_refusal(
    has_date_override: bool,
    date_override_is_today: bool,
    is_trading_day: bool,
    now_secs_of_day_ist: u32,
) -> Option<&'static str> {
    if has_date_override && !date_override_is_today {
        // A PAST trading day (already validated) — sealed data; proceed.
        return None;
    }
    if !has_date_override && !is_trading_day {
        return Some("non-trading day — nothing sealed to verify");
    }
    // Targets TODAY (bare NOW, or NOW + DATE=today — the L7-completion
    // bypass closure): refuse before the trigger on a trading day.
    if is_trading_day && now_secs_of_day_ist < TF_VERIFY_TRIGGER_SECS_OF_DAY_IST {
        return Some(
            "before today's daily check time on a trading day — today's \
             candles are still unsealed",
        );
    }
    None
}

// ---------------------------------------------------------------------------
// The orchestrator (async — live QuestDB deps; pure helpers tested above)
// ---------------------------------------------------------------------------

struct PassParams<'a> {
    client: &'a reqwest::Client,
    exec_url: &'a str,
    feed: &'static str,
    date: NaiveDate,
    always_on: &'a HashSet<(i64, String)>,
    run_started: std::time::Instant,
    /// Longest this pass may take.
    budget_secs: u64,
    /// The live side's sealed floor at the read (plan item M3).
    sealed_through_secs_of_day: Option<i64>,
    /// Some of the day's candles were still on their way into the tables, so
    /// a difference or an absent row proves nothing.
    unsettled: bool,
    /// Which segments this pass verifies (Pass 1 NSE excludes live `MCX_COMM`;
    /// Pass 2 post-MCX verifies `MCX_COMM` only; past-day backfills verify all).
    segment_scope: TfVerifySegmentScope,
}

/// Shared mutable run state across the two passes.
struct RunState {
    writer: TfConsistencyAuditWriter,
    audit_rows_written: usize,
    truncated: bool,
    top_detail: Vec<String>,
}

pub(crate) async fn http_get_text(
    client: &reqwest::Client,
    url: &str,
    query: &str,
) -> Result<String, (String, &'static str)> {
    let resp = client
        .get(url)
        .query(&[("query", query)])
        .send()
        .await
        .map_err(|e| (format!("send: {e}"), "questdb_unreachable"))?;
    if !resp.status().is_success() {
        return Err((format!("http {}", resp.status()), "query_failed"));
    }
    // SEC (refuter round 2): refuse a DECLARED oversize body BEFORE
    // reading it at all. Honest residual: a chunked-transfer response
    // (no Content-Length header) is still fully buffered by `.text()`
    // before the post-read cap below can fire — bounded in practice by
    // the per-request timeout; documented in the runbook honest
    // envelope.
    if let Some(declared) = resp.content_length()
        && declared > TF_VERIFY_MAX_RESPONSE_BYTES as u64
    {
        return Err((
            format!(
                "declared content-length {declared} bytes exceeds the \
                 {TF_VERIFY_MAX_RESPONSE_BYTES}-byte cap"
            ),
            "oversize",
        ));
    }
    let body = resp
        .text()
        .await
        .map_err(|e| (format!("read: {e}"), "query_failed"))?;
    // SEC: refuse an oversize body BEFORE the serde_json parse.
    if response_exceeds_cap(body.len()) {
        return Err((
            format!(
                "response body {} bytes exceeds the {TF_VERIFY_MAX_RESPONSE_BYTES}-byte cap",
                body.len()
            ),
            "oversize",
        ));
    }
    Ok(body)
}

fn count_query_failure(stats: &mut PassStats, stage: &'static str) {
    stats.query_failures = stats.query_failures.saturating_add(1);
    stats.degraded = true;
    metrics::counter!("tv_tf_verify_query_failures_total", "stage" => stage).increment(1);
}

/// Every finding of one contract, and its summed counts: duplicate 1-minute
/// keys, then each target timeframe against the 1-minute rows, as
/// [`dedup_sorted_rows`] returns them. Pure.
fn compare_instrument(
    (rows_1m_sorted, dup_1m_ts): (Vec<CandleRow>, Vec<i64>),
    tf_rows: Vec<(TfIndex, CandleRow)>,
    segment: &str,
    date: NaiveDate,
    day_start_nanos: i64,
    sealed_through_secs_of_day: Option<i64>,
) -> (Vec<FindingDraft>, TfCompareCounts) {
    // 1m duplicates are their own paging finding (DEDUP not engaged).
    let mut drafts: Vec<FindingDraft> = dup_1m_ts
        .into_iter()
        .map(|ts| FindingDraft {
            tf: TfIndex::M1.display_name(),
            bucket_secs_of_day: secs_of_day_from_nanos(ts, day_start_nanos),
            category: FindingCategory::DuplicateKey,
            field: "n/a",
            stored_value: 0.0,
            recomputed_value: 0.0,
            stored_volume: 0,
            recomputed_volume: 0,
            one_m_rows: 0,
        })
        .collect();
    let mut total = TfCompareCounts::default();
    let mut by_tf: HashMap<u8, Vec<CandleRow>> = HashMap::new();
    for (tf, row) in tf_rows {
        by_tf.entry(tf as u8).or_default().push(row);
    }
    for tf in tf_verify_targets() {
        let stored = by_tf.remove(&(tf as u8)).unwrap_or_default();
        if stored.is_empty() && rows_1m_sorted.is_empty() {
            continue;
        }
        let (tf_drafts, c) = compare_tf_for_segment(
            tf,
            segment,
            date,
            &rows_1m_sorted,
            &stored,
            day_start_nanos,
            sealed_through_secs_of_day,
        );
        drafts.extend(tf_drafts);
        for (sum, n) in [
            (&mut total.buckets_compared, c.buckets_compared),
            (&mut total.bucket_gaps, c.bucket_gaps),
            (&mut total.soft_tick_count, c.soft_tick_count),
            (&mut total.volume_overflows, c.volume_overflows),
            (&mut total.unsealed_at_read, c.unsealed_at_read),
            (&mut total.attributed_extreme, c.attributed_extreme),
            (&mut total.attributed_first_trade, c.attributed_first_trade),
        ] {
            *sum = sum.saturating_add(n);
        }
    }
    (drafts, total)
}

/// The findings of the second read that the first read had too: the same bar,
/// kind and field. A bar corrected between the two reads leaves neither. Pure,
/// O(first x second), a handful each.
#[must_use]
fn repeated_findings(first: &[FindingDraft], second: Vec<FindingDraft>) -> Vec<FindingDraft> {
    let key = |d: &FindingDraft| (d.tf, d.bucket_secs_of_day, d.category, d.field);
    second
        .into_iter()
        .filter(|d| first.iter().any(|f| key(f) == key(d)))
        .collect()
}

/// Reads one contract's 1-minute and longer rows again after a short pause
/// and compares them. `None` when either read failed or was cut short: the
/// first read's findings then stand.
async fn recheck(
    p: &PassParams<'_>,
    security_id: i64,
    segment: &str,
    day_start_nanos: i64,
) -> Option<(Vec<FindingDraft>, TfCompareCounts)> {
    tokio::time::sleep(std::time::Duration::from_secs(TF_VERIFY_RECHECK_PAUSE_SECS)).await;
    let row_limit_1m = row_limit_1m_for_segment(segment);
    let sql_1m = select_1m_sql_for_segment(p.feed, security_id, segment, day_start_nanos);
    let body = http_get_text(p.client, p.exec_url, &sql_1m).await.ok()?;
    let (rows_1m, cut_1m) = parse_1m_dataset(&body, row_limit_1m).ok()?;
    let sql_tf = select_tf_union_sql(p.feed, security_id, segment, day_start_nanos);
    let body = http_get_text(p.client, p.exec_url, &sql_tf).await.ok()?;
    let (tf_rows, cut_tf) = parse_tf_union_dataset(&body, TF_VERIFY_TF_UNION_ROW_LIMIT).ok()?;
    if cut_1m || cut_tf || rows_1m.is_empty() {
        return None;
    }
    Some(compare_instrument(
        dedup_sorted_rows(rows_1m),
        tf_rows,
        segment,
        p.date,
        day_start_nanos,
        p.sealed_through_secs_of_day,
    ))
}

/// One (feed, date) verification pass. Private live-deps helper — the
/// classification/recompute/SQL/parse decisions it drives are the pure
/// fns unit-tested below.
async fn run_tf_pass(p: PassParams<'_>, state: &mut RunState) -> PassStats {
    let mut stats = PassStats {
        date_label: p.date.format("%Y-%m-%d").to_string(),
        ..PassStats::default()
    };
    let day_start_nanos = ist_day_start_nanos(p.date);
    let run_ts_nanos = match p.segment_scope {
        TfVerifySegmentScope::McxOnly => deterministic_mcx_run_ts_nanos(p.date, day_start_nanos),
        TfVerifySegmentScope::All | TfVerifySegmentScope::ExcludeMcx => {
            deterministic_run_ts_nanos(day_start_nanos)
        }
    };

    // D1 is excluded by design for BOTH feeds — counted once per pass so
    // the exclusion is visible, never silent.
    metrics::counter!("tv_tf_verify_excluded_total", "reason" => "d1").increment(1);

    // ── Discovery ──
    let discovery_sql = select_instruments_sql_for_scope(p.feed, day_start_nanos, p.segment_scope);
    let instruments = match http_get_text(p.client, p.exec_url, &discovery_sql).await {
        Ok(body) => match parse_instruments_dataset(&body, TF_VERIFY_DISCOVERY_ROW_LIMIT) {
            Ok((rows, truncated)) => {
                if truncated {
                    count_query_failure(&mut stats, "truncated");
                    warn!(
                        feed = p.feed,
                        "tf_consistency: instrument discovery exceeded its row \
                         cap (LIMIT+1 probe) — coverage partial; the pass reads \
                         degraded (truncation tripwire)"
                    );
                }
                rows
            }
            Err(reason) => {
                count_query_failure(&mut stats, "discovery");
                warn!(feed = p.feed, %reason, "tf_consistency: discovery parse failed");
                Vec::new()
            }
        },
        Err((reason, stage)) => {
            // Transport-class stages (questdb_unreachable / oversize) keep
            // their identity; generic HTTP/read failures fold into the
            // discovery stage.
            let stage = if stage == "query_failed" {
                "discovery"
            } else {
                stage
            };
            count_query_failure(&mut stats, stage);
            warn!(feed = p.feed, %reason, "tf_consistency: discovery query failed");
            Vec::new()
        }
    };
    if instruments.is_empty() {
        // HIGH-3 (dead-fold false-OK, 2026-07-16): with the REST-era
        // bar-fold as the SOLE candles_* author, zero candle rows is
        // genuinely "nothing to check" ONLY when the SOURCE table is also
        // empty. One bounded COUNT against `ticks` decides: source
        // rows without candles = the fold died silently → the pass marks
        // the source seen so classification reads Blind (High Telegram),
        // never NoData (Info). A failed count read degrades the pass
        // (which ALSO classifies Blind at zero compared) — never a silent
        // NoData on an unproven emptiness.
        let count_sql =
            select_source_row_count_sql_for_scope(p.feed, day_start_nanos, p.segment_scope);
        match http_get_text(p.client, p.exec_url, &count_sql).await {
            Ok(body) => match parse_count_dataset(&body) {
                Some(source_rows) if empty_candles_with_source_rows_is_blind(source_rows) => {
                    stats.rows_seen = true;
                    error!(
                        code = ErrorCode::TfVerify02RunDegraded.code_str(),
                        stage = "source_without_candles",
                        feed = p.feed,
                        date = %stats.date_label,
                        source_rows,
                        "TF-VERIFY-02: `ticks` carries rows for this \
                         (feed, day) but candle discovery is EMPTY — the \
                         bar-fold derived NOTHING (dead-fold class; pass \
                         classifies Blind, never NoData)"
                    );
                }
                Some(_) => {
                    // Source genuinely empty too — honest NoData.
                }
                None => {
                    count_query_failure(&mut stats, "query_failed");
                    warn!(
                        feed = p.feed,
                        "tf_consistency: source-row count parse failed \
                         (empty-discovery source check degraded)"
                    );
                }
            },
            Err((reason, stage)) => {
                count_query_failure(&mut stats, stage);
                warn!(
                    feed = p.feed,
                    %reason,
                    "tf_consistency: source-row count query failed \
                     (empty-discovery source check degraded)"
                );
            }
        }
        info!(
            feed = p.feed,
            date = %stats.date_label,
            degraded = stats.degraded,
            "tf_consistency: no instruments discovered for this feed/day"
        );
        emit_pass_degrade_signal(p.feed, &stats);
        return stats;
    }
    stats.rows_seen = true;

    // ── Per-instrument sweep ──
    let mut pass_samples: Vec<String> = Vec::new();
    let mut bad_segments: u64 = 0;
    let mut rechecked: u32 = 0;
    // Refuter round 2 (self-disarm visibility): data-derived
    // out-of-session exclusions — reported via ONE coalesced warn after
    // the sweep, never per instrument.
    let mut out_of_session_excluded: u64 = 0;
    let mut out_of_session_samples: Vec<String> = Vec::new();
    for (idx, (sid, segment)) in instruments.iter().enumerate() {
        // Wall-clock budget between SIDs: remaining SIDs read-degraded.
        // The `break` right after guarantees exactly ONE coalesced emission.
        if p.run_started.elapsed().as_secs() >= p.budget_secs {
            let remaining = (instruments.len() - idx) as u64;
            stats.query_failures = stats.query_failures.saturating_add(remaining);
            stats.degraded = true;
            metrics::counter!("tv_tf_verify_query_failures_total", "stage" => "budget_exceeded")
                .increment(remaining);
            error!(
                code = ErrorCode::TfVerify02RunDegraded.code_str(),
                stage = "budget_exceeded",
                feed = p.feed,
                remaining,
                "TF-VERIFY-02: run budget exceeded — remaining instruments \
                 skipped (run classifies Degraded)"
            );
            break;
        }
        if idx > 0 && idx % TF_VERIFY_POLITENESS_EVERY_SIDS == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(
                TF_VERIFY_POLITENESS_SLEEP_MS,
            ))
            .await;
        }
        // L8: the discovered segment string is re-interpolated into the
        // follow-up per-SID SQL — refuse anything outside the exact
        // known-segment allowlist BEFORE building any query (second-order
        // injection defense). Counted per instrument; ONE coalesced
        // TF-VERIFY-02 error! per pass after the sweep.
        if !is_allowlisted_segment(segment) {
            bad_segments = bad_segments.saturating_add(1);
            count_query_failure(&mut stats, "bad_segment");
            continue;
        }
        // Wave 48 C3 + Wave 49: Pass 1 (15:45 NSE) skips live MCX_COMM; Pass 2
        // (post-MCX) verifies MCX_COMM only so NSE issues are never re-paged.
        if !p.segment_scope.admits(segment) {
            let reason = match p.segment_scope {
                TfVerifySegmentScope::ExcludeMcx => "mcx_live_session",
                TfVerifySegmentScope::McxOnly => "non_mcx_pass2",
                TfVerifySegmentScope::All => "scope_excluded",
            };
            metrics::counter!("tv_tf_verify_excluded_total", "reason" => reason).increment(1);
            continue;
        }
        if p.always_on.contains(&(*sid, segment.clone())) {
            metrics::counter!("tv_tf_verify_excluded_total", "reason" => "always_on").increment(1);
            continue;
        }
        stats.instruments = stats.instruments.saturating_add(1);

        // Query A — the 1m baseline. The parsed rows are kept even when
        // the LIMIT tripped — the always-on exclusion below must see them
        // FIRST (refuter round 3).
        let row_limit_1m = row_limit_1m_for_segment(segment);
        let sql_1m = if is_mcx_segment_str(segment) {
            select_1m_sql_for_segment(p.feed, *sid, segment, day_start_nanos)
        } else {
            select_1m_sql(p.feed, *sid, segment, day_start_nanos)
        };
        let (rows_1m, truncated_1m) = match http_get_text(p.client, p.exec_url, &sql_1m).await {
            Ok(body) => match parse_1m_dataset(&body, row_limit_1m) {
                Ok(pair) => pair,
                Err(reason) => {
                    count_query_failure(&mut stats, "query_failed");
                    warn!(feed = p.feed, security_id = sid, %reason, "tf_consistency: 1m parse failed (skip)");
                    continue;
                }
            },
            Err((reason, stage)) => {
                count_query_failure(&mut stats, stage);
                warn!(feed = p.feed, security_id = sid, %reason, "tf_consistency: 1m query failed (skip)");
                continue;
            }
        };

        // H2: state-independent always-on exclusion. Only always-on
        // instruments (GIFT Nifty) can carry out-of-session 1m rows (the
        // aggregator session gate blocks everyone else), so a single 1m
        // row outside the segment's session window marks the instrument
        // always-on even when the process-global set is empty (the FAST
        // crash-recovery boot arm never initializes it). Applied BEFORE
        // any classification, including off_grid — AND BEFORE the Query-A
        // truncation tripwire (refuter round 3): GIFT Nifty's ~21h day
        // (~1,260 1m rows) exceeds TF_VERIFY_1M_ROW_LIMIT, so classifying
        // truncation first made every FAST-arm boot (empty always_on set)
        // a guaranteed daily Degraded page. The exclusion is still sound
        // on a TRUNCATED row set: with 1m DEDUP engaged the session
        // window holds at most 375 distinct 1m rows (< the 500-row cap —
        // pinned by the `TF_VERIFY_1M_ROW_LIMIT > 375` assertion below),
        // so a truncated (> cap rows; the query fetches cap + 1 per the
        // 2026-07-18 LIMIT+1 probe) response carries out-of-session
        // rows, and under the query's ORDER BY ts ASC the pre-open rows
        // sort into the returned prefix (even a purely post-close
        // overflow lands inside the returned set because in-session rows
        // fill at most 375 of its slots). If 1m DEDUP were broken (duplicate
        // keys inflating the in-session count past the LIMIT with zero
        // out-of-session rows), this exclusion simply does not fire and
        // the instrument falls through to the LOUD Query-A truncation
        // degrade below — never a silent partial compare.
        let out_of_session = if is_mcx_segment_str(segment) {
            has_out_of_session_1m_row_for_segment(&rows_1m, day_start_nanos, segment, p.date)
        } else {
            has_out_of_session_1m_row(&rows_1m, day_start_nanos)
        };
        if out_of_session {
            // Refuter round 2: the DATA-derived exclusion gets its own
            // reason label — an instrument reaching this arm is by
            // construction NOT in the always-on registry set (the
            // set-based arm above already `continue`d), so folding it
            // into reason="always_on" misattributed it.
            metrics::counter!("tv_tf_verify_excluded_total", "reason" => "out_of_session")
                .increment(1);
            out_of_session_excluded = out_of_session_excluded.saturating_add(1);
            if out_of_session_samples.len() < TF_VERIFY_OUT_OF_SESSION_SAMPLE_MAX {
                out_of_session_samples.push(format!("{sid} {segment}"));
            }
            // Mirror the set-based exclusion above: an excluded instrument
            // is not counted as examined.
            stats.instruments = stats.instruments.saturating_sub(1);
            continue;
        }

        // Truncation tripwire — ONLY for a NON-excluded instrument
        // (refuter round 3): a truncated compare set is never trusted
        // (no silent partial compare), but an EXCLUDED always-on
        // instrument was never going to be compared at all, so its
        // truncation must not degrade the run.
        if truncated_1m {
            count_query_failure(&mut stats, "truncated");
            continue;
        }

        // Query B — the 3-way higher-TF union.
        let sql_tf = select_tf_union_sql(p.feed, *sid, segment, day_start_nanos);
        let tf_rows = match http_get_text(p.client, p.exec_url, &sql_tf).await {
            Ok(body) => match parse_tf_union_dataset(&body, TF_VERIFY_TF_UNION_ROW_LIMIT) {
                Ok((rows, false)) => rows,
                Ok((_, true)) => {
                    count_query_failure(&mut stats, "truncated");
                    continue;
                }
                Err(reason) => {
                    count_query_failure(&mut stats, "query_failed");
                    warn!(feed = p.feed, security_id = sid, %reason, "tf_consistency: TF-union parse failed (skip)");
                    continue;
                }
            },
            Err((reason, stage)) => {
                count_query_failure(&mut stats, stage);
                warn!(feed = p.feed, security_id = sid, %reason, "tf_consistency: TF-union query failed (skip)");
                continue;
            }
        };

        let (mut drafts, mut counts) = compare_instrument(
            dedup_sorted_rows(rows_1m),
            tf_rows,
            segment,
            p.date,
            day_start_nanos,
            p.sealed_through_secs_of_day,
        );
        // A value that differs is read twice before it is a finding: a closing
        // price correction can land between the two reads above.
        if !p.unsettled
            && rechecked < TF_VERIFY_RECHECK_MAX_INSTRUMENTS
            && drafts
                .iter()
                .any(|d| d.category == FindingCategory::Mismatch)
        {
            rechecked += 1;
            if let Some((second, second_counts)) = recheck(&p, *sid, segment, day_start_nanos).await
            {
                let kept = repeated_findings(&drafts, second);
                stats.cleared_on_recheck = stats
                    .cleared_on_recheck
                    .saturating_add(drafts.len().saturating_sub(kept.len()) as u64);
                (drafts, counts) = (kept, second_counts);
            }
        }
        stats.buckets_compared = stats
            .buckets_compared
            .saturating_add(counts.buckets_compared);
        stats.bucket_gaps = stats.bucket_gaps.saturating_add(counts.bucket_gaps);
        stats.soft_tick_count = stats.soft_tick_count.saturating_add(counts.soft_tick_count);
        stats.unsealed_at_read = stats
            .unsealed_at_read
            .saturating_add(counts.unsealed_at_read);
        stats.attributed_extreme = stats
            .attributed_extreme
            .saturating_add(counts.attributed_extreme);
        stats.attributed_first_trade = stats
            .attributed_first_trade
            .saturating_add(counts.attributed_first_trade);
        if counts.volume_overflows > 0 {
            // Corrupt data — Σ(volume) overflowed i64. Degrades the run
            // under the query_failed stage (the data was unusable).
            stats.query_failures = stats.query_failures.saturating_add(counts.volume_overflows);
            stats.degraded = true;
            metrics::counter!("tv_tf_verify_query_failures_total", "stage" => "query_failed")
                .increment(counts.volume_overflows);
        }

        // Fold the drafts into audit rows + counters + samples.
        for d in &drafts {
            if p.unsettled
                && matches!(
                    d.category,
                    FindingCategory::Mismatch
                        | FindingCategory::MissingTfRow
                        | FindingCategory::No1mCoverage
                )
            {
                stats.unjudged_unsettled = stats.unjudged_unsettled.saturating_add(1);
                continue;
            }
            match d.category {
                FindingCategory::Mismatch => {
                    stats.mismatch_cells = stats.mismatch_cells.saturating_add(1);
                }
                FindingCategory::MissingTfRow => {
                    stats.missing_tf_rows = stats.missing_tf_rows.saturating_add(1);
                }
                FindingCategory::No1mCoverage => {
                    stats.no_coverage = stats.no_coverage.saturating_add(1);
                }
                FindingCategory::OffGridTs => {
                    stats.off_grid = stats.off_grid.saturating_add(1);
                }
                FindingCategory::DuplicateKey => {
                    stats.duplicates = stats.duplicates.saturating_add(1);
                }
            }
            metrics::counter!("tv_tf_verify_findings_total", "category" => d.category.as_str())
                .increment(1);
            if pass_samples.len() < TF_VERIFY_TOP_DETAIL_MAX {
                pass_samples.push(detail_line(p.feed, segment, *sid, d));
            }
            if state.top_detail.len() < TF_VERIFY_TOP_DETAIL_MAX {
                state.top_detail.push(detail_line(p.feed, segment, *sid, d));
            }
            if state.audit_rows_written >= TF_VERIFY_MAX_AUDIT_ROWS_PER_RUN {
                state.truncated = true;
                continue; // count-only past the cap (blast-radius bound).
            }
            let finding = TfConsistencyFinding {
                run_ts_ist_nanos: run_ts_nanos,
                trading_date_ist_nanos: day_start_nanos,
                feed: p.feed,
                security_id: *sid,
                segment: segment.clone(),
                tf: d.tf,
                bucket_ts_ist_nanos: day_start_nanos
                    .saturating_add(d.bucket_secs_of_day.saturating_mul(NANOS_PER_SEC)),
                category: d.category,
                field: d.field,
                stored_value: d.stored_value,
                recomputed_value: d.recomputed_value,
                stored_volume: d.stored_volume,
                recomputed_volume: d.recomputed_volume,
                one_m_rows: d.one_m_rows,
            };
            if state.writer.append_finding(&finding).is_err() {
                count_query_failure(&mut stats, "flush_failed");
            } else {
                state.audit_rows_written = state.audit_rows_written.saturating_add(1);
            }
        }
    }

    // M3: the compared/gap/tail counters are emitted ONCE per pass — the
    // stats fields are CUMULATIVE across instruments, so an in-loop
    // emission would overcount quadratically.
    metrics::counter!("tv_tf_verify_buckets_compared_total").increment(stats.buckets_compared);
    metrics::counter!("tv_tf_verify_bucket_gap_total").increment(stats.bucket_gaps);
    // H1 (widened): Groww un-catch-up-able tail windows absent by design
    // (never sealed on the prod schedule) — visible, never silent, never
    // a page.

    // Soft tick_count divergence is a counter, never a page.
    metrics::counter!("tv_tf_verify_soft_divergence_total", "field" => "tick_count")
        .increment(stats.soft_tick_count);
    // Plan item M3: by-design differences and buckets read before they
    // sealed. Counted, never paged.
    metrics::counter!("tv_tf_verify_attributed_wider_total", "shape" => "extreme_straddle")
        .increment(stats.attributed_extreme);
    metrics::counter!("tv_tf_verify_attributed_wider_total", "shape" => "first_trade")
        .increment(stats.attributed_first_trade);
    metrics::counter!("tv_tf_verify_unsealed_at_read_total").increment(stats.unsealed_at_read);

    // Refuter round 2 (H2 self-disarm visibility): ONE coalesced warn per
    // pass naming instruments excluded by the DATA-derived out-of-session
    // rule while absent from the always-on registry — expected only on
    // FAST-arm boots (the registry set is never initialized there);
    // anywhere else it flags a possible exclusion misattribution.
    if out_of_session_excluded > 0 {
        warn!(
            feed = p.feed,
            date = %stats.date_label,
            count = out_of_session_excluded,
            samples = %out_of_session_samples.join(", "),
            "tf_consistency: instrument(s) excluded by the data-derived \
             out-of-session rule without an always-on registration"
        );
    }

    // L8: ONE coalesced bad-segment error per pass (never per instrument).
    // The poisoned value itself is deliberately NOT logged — it is
    // attacker-controlled text; the audit trail is the count + the stage
    // counter.
    if bad_segments > 0 {
        error!(
            code = ErrorCode::TfVerify02RunDegraded.code_str(),
            stage = "bad_segment",
            feed = p.feed,
            date = %stats.date_label,
            count = bad_segments,
            "TF-VERIFY-02: discovered segment value(s) outside the \
             known-segment allowlist — those instruments were skipped and \
             their segment strings never reached a follow-up query"
        );
    }

    // Coalesced TF-VERIFY-01 — ONE per (feed, date) pass with ≥1 paging
    // finding; the samples name up to 10 offenders (never per-row spam).
    if stats.paging_findings() > 0 {
        error!(
            code = ErrorCode::TfVerify01MismatchFound.code_str(),
            feed = p.feed,
            date = %stats.date_label,
            mismatches = stats.mismatch_cells,
            missing_tf_rows = stats.missing_tf_rows,
            no_coverage = stats.no_coverage,
            off_grid = stats.off_grid,
            duplicates = stats.duplicates,
            buckets_compared = stats.buckets_compared,
            attributed_extreme = stats.attributed_extreme,
            attributed_first_trade = stats.attributed_first_trade,
            unsealed_at_read = stats.unsealed_at_read,
            samples = %pass_samples.join(" | "),
            "TF-VERIFY-01: higher-timeframe candles diverge from their \
             1-minute recompute — operator judgment required over the \
             tf_consistency_audit rows"
        );
    }
    emit_pass_degrade_signal(p.feed, &stats);
    stats
}

/// Coalesced per-pass TF-VERIFY-02 degrade signal (edge — one line per
/// pass, not per SID). L5: the runs-verdict counters are deliberately NOT
/// emitted here — they are emitted once in `run_tf_consistency` AFTER the
/// final audit flush, so a flush failure can never record a pass verdict
/// for a run that reports degraded.
fn emit_pass_degrade_signal(feed: &'static str, stats: &PassStats) {
    if stats.degraded {
        error!(
            code = ErrorCode::TfVerify02RunDegraded.code_str(),
            stage = "query_failed",
            feed,
            date = %stats.date_label,
            query_failures = stats.query_failures,
            "TF-VERIFY-02: the timeframe-consistency pass degraded — the run \
             cannot vouch for the full universe (per-stage counts in \
             tv_tf_verify_query_failures_total)"
        );
    }
}

/// The run's own audit row: what this run concluded about `date`. Pure.
fn run_row_with_ts(
    date: NaiveDate,
    run_ts_ist_nanos: i64,
    status: RunStatus,
    stats: &PassStats,
) -> TfConsistencyRunRow {
    let day_start = ist_day_start_nanos(date);
    TfConsistencyRunRow {
        run_ts_ist_nanos,
        trading_date_ist_nanos: day_start,
        feed: "dhan",
        status: status.as_str(),
        instruments: stats.instruments,
        buckets_compared: stats.buckets_compared,
        findings: stats.paging_findings(),
    }
}

fn run_row(date: NaiveDate, status: RunStatus, stats: &PassStats) -> TfConsistencyRunRow {
    let day_start = ist_day_start_nanos(date);
    run_row_with_ts(date, deterministic_run_ts_nanos(day_start), status, stats)
}

fn build_verify_http_client() -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(TF_VERIFY_HTTP_TIMEOUT_SECS))
        .redirect(reqwest::redirect::Policy::none())
        .build()
}

async fn blind_client_build_summary(
    questdb_config: &QuestDbConfig,
    dhan_date: NaiveDate,
    run_ts_ist_nanos: i64,
    err: reqwest::Error,
) -> TfConsistencySummaryData {
    let dhan_label = dhan_date.format("%Y-%m-%d").to_string();
    metrics::counter!("tv_tf_verify_query_failures_total", "stage" => "client_build").increment(1);
    error!(
        code = ErrorCode::TfVerify02RunDegraded.code_str(),
        stage = "client_build",
        ?err,
        "TF-VERIFY-02: HTTP client build failed — verification skipped (blind)"
    );
    metrics::counter!("tv_tf_verify_runs_total", "status" => RunStatus::Blind.as_str())
        .increment(1);
    let row = run_row_with_ts(
        dhan_date,
        run_ts_ist_nanos,
        RunStatus::Blind,
        &PassStats::default(),
    );
    crate::tf_consistency_run_row::persist_run_row(questdb_config, row).await;
    TfConsistencySummaryData {
        dhan_date_ist: dhan_label,
        instruments: 0,
        buckets_compared: 0,
        mismatches: 0,
        missing_tf_rows: 0,
        no_coverage: 0,
        off_grid: 0,
        duplicates: 0,
        degraded: true,
        truncated: false,
        status_label: RunStatus::Blind.as_str().to_string(),
        top_detail: Vec::new(),
    }
}

/// Run the full daily verification: the Dhan pass for `dhan_date` (today,
/// once its candles are final). Cold path, fail-soft; never blocks.
/// Returns the summary for the caller to emit the typed Telegram event.
// TEST-EXEMPT: live-deps async orchestrator (grid/recompute/compare/classify/SQL/parse decisions are pure fns unit-tested below); wiring pinned by crates/app/tests/tf_consistency_wiring_guard.rs.
pub async fn run_tf_consistency(
    questdb_config: &QuestDbConfig,
    dhan_date: NaiveDate,
) -> TfConsistencySummaryData {
    ensure_tf_consistency_audit_table(questdb_config).await;

    let exec_url = format!(
        "http://{}:{}/exec",
        questdb_config.host, questdb_config.http_port
    );
    let day_start = ist_day_start_nanos(dhan_date);
    let client = match build_verify_http_client() {
        Ok(c) => c,
        Err(err) => {
            return blind_client_build_summary(
                questdb_config,
                dhan_date,
                deterministic_run_ts_nanos(day_start),
                err,
            )
            .await;
        }
    };

    // Plan item M3: read only once the candles are final (bounded wait), and
    // skip any bucket still unsealed at the read.
    let readiness = crate::tf_consistency_readiness::wait_for_sealed_candles(
        &client, &exec_url, dhan_date, day_start,
    )
    .await;
    judge_candles(questdb_config, &client, dhan_date, readiness).await
}

/// Run the Pass-2 post-MCX timeframe-consistency verification for `dhan_date`
/// (`MCX_COMM` only, waiting for the MCX close-seal readiness barrier so NSE
/// issues from Pass 1 are never re-paged and 100% of MCX multi-TF candles are
/// verified on regular trading days; Wave 49). Cold path, fail-soft.
// TEST-EXEMPT: live-deps async orchestrator over the unit-tested pure MCX helpers; exercised against a loopback server in tests/wave49_mcx_pass2_and_evening_ops_tests.rs.
pub async fn run_tf_consistency_mcx(
    questdb_config: &QuestDbConfig,
    dhan_date: NaiveDate,
) -> TfConsistencySummaryData {
    ensure_tf_consistency_audit_table(questdb_config).await;

    let exec_url = format!(
        "http://{}:{}/exec",
        questdb_config.host, questdb_config.http_port
    );
    let day_start = ist_day_start_nanos(dhan_date);
    let client = match build_verify_http_client() {
        Ok(c) => c,
        Err(err) => {
            return blind_client_build_summary(
                questdb_config,
                dhan_date,
                deterministic_mcx_run_ts_nanos(dhan_date, day_start),
                err,
            )
            .await;
        }
    };

    let readiness = crate::tf_consistency_readiness::wait_for_sealed_candles_mcx(
        &client, &exec_url, dhan_date, day_start,
    )
    .await;
    judge_candles_with_scope(
        questdb_config,
        &client,
        dhan_date,
        readiness,
        TfVerifySegmentScope::McxOnly,
    )
    .await
}

/// Reads and judges `dhan_date`'s candles, given what the wait found. When
/// the wait ended with candles still on their way in, a difference or an
/// absent row is counted but not judged, and the run is never a pass.
pub async fn judge_candles(
    questdb_config: &QuestDbConfig,
    client: &reqwest::Client,
    dhan_date: NaiveDate,
    readiness: crate::tf_consistency_readiness::TfReadiness,
) -> TfConsistencySummaryData {
    let (now_ist_date, now_ist_secs) = crate::tf_consistency_retry::ist_now();
    let scope = if exclude_mcx_from_pass(dhan_date, now_ist_date, now_ist_secs) {
        TfVerifySegmentScope::ExcludeMcx
    } else {
        TfVerifySegmentScope::All
    };
    judge_candles_with_scope(questdb_config, client, dhan_date, readiness, scope).await
}

/// Like [`judge_candles`] with an explicit [`TfVerifySegmentScope`] (Pass 1
/// NSE uses `ExcludeMcx`/`All`; Pass 2 post-MCX uses `McxOnly`).
pub async fn judge_candles_with_scope(
    questdb_config: &QuestDbConfig,
    client: &reqwest::Client,
    dhan_date: NaiveDate,
    readiness: crate::tf_consistency_readiness::TfReadiness,
    segment_scope: TfVerifySegmentScope,
) -> TfConsistencySummaryData {
    let exec_url = format!(
        "http://{}:{}/exec",
        questdb_config.host, questdb_config.http_port
    );
    let always_on = always_on_string_set(&tickvault_common::always_on::current());
    let run_started = std::time::Instant::now();
    let mut state = RunState {
        writer: TfConsistencyAuditWriter::new(questdb_config),
        audit_rows_written: 0,
        truncated: false,
        top_detail: Vec::new(),
    };

    // ── Pass 1/2: Dhan verifies `dhan_date` for `segment_scope`. Official
    // closing prices still rewrite last bars after the close seal, so a value
    // that differs is read twice.
    let (_, now_ist_secs) = crate::tf_consistency_retry::ist_now();
    let dhan_stats = run_tf_pass(
        PassParams {
            client,
            exec_url: &exec_url,
            feed: "dhan",
            date: dhan_date,
            always_on: &always_on,
            run_started,
            budget_secs: crate::tf_consistency_retry::read_budget_secs(now_ist_secs),
            sealed_through_secs_of_day: readiness.sealed_through_secs_of_day,
            unsettled: readiness.verdict.is_err(),
            segment_scope,
        },
        &mut state,
    )
    .await;

    // ── Final audit flush (skip-when-empty is the writer's contract). A
    // failed flush discards pending rows (poisoned-buffer defense) and the
    // run must not read Pass over unpersisted findings.
    let mut flush_degraded = false;
    if let Err(err) = tickvault_storage::off_worker::off_worker(|| state.writer.flush()) {
        flush_degraded = true;
        metrics::counter!("tv_tf_verify_query_failures_total", "stage" => "flush_failed")
            .increment(1);
        error!(
            code = ErrorCode::TfVerify02RunDegraded.code_str(),
            stage = "flush_failed",
            error_chain = %format!("{err:#}"),
            "TF-VERIFY-02: final audit flush failed — findings unpersisted \
             (discarded; rerun is DEDUP-idempotent)"
        );
    }

    // Rows were read while candles were still on their way in: the run
    // cannot vouch for the day, so it is never a pass and leaves no marker
    // (2026-12-24). A day with no rows stays `no_data`, unless its candles
    // are known to be waiting on disk.
    let read_unsettled = readiness.verdict.is_err()
        && (dhan_stats.rows_seen
            || readiness.verdict
                == Err(crate::tf_consistency_readiness::TfNotReady::SealSpillStaged));
    let degraded = dhan_stats.degraded || flush_degraded || read_unsettled;
    let dhan_status = classify_run_status(
        dhan_stats.buckets_compared,
        dhan_stats.paging_findings(),
        degraded,
        dhan_stats.rows_seen,
    );
    let combined = dhan_status;

    // L5: the runs-verdict counters are emitted HERE — after the final
    // flush fed into the per-pass classification above — so a failed
    // flush can never record status="pass" while the run reads degraded.
    metrics::counter!("tv_tf_verify_runs_total", "status" => dhan_status.as_str()).increment(1);
    let day_start = ist_day_start_nanos(dhan_date);
    let row = match segment_scope {
        TfVerifySegmentScope::McxOnly => run_row_with_ts(
            dhan_date,
            deterministic_mcx_run_ts_nanos(dhan_date, day_start),
            dhan_status,
            &dhan_stats,
        ),
        TfVerifySegmentScope::All | TfVerifySegmentScope::ExcludeMcx => {
            run_row(dhan_date, dhan_status, &dhan_stats)
        }
    };
    crate::tf_consistency_run_row::persist_run_row(questdb_config, row).await;

    let summary = TfConsistencySummaryData {
        dhan_date_ist: dhan_stats.date_label.clone(),
        instruments: dhan_stats.instruments,
        buckets_compared: dhan_stats.buckets_compared,
        mismatches: dhan_stats.mismatch_cells,
        missing_tf_rows: dhan_stats.missing_tf_rows,
        no_coverage: dhan_stats.no_coverage,
        off_grid: dhan_stats.off_grid,
        duplicates: dhan_stats.duplicates,
        degraded,
        truncated: state.truncated,
        status_label: combined.as_str().to_string(),
        top_detail: state.top_detail,
    };
    info!(
        status = %summary.status_label,
        dhan_date = %summary.dhan_date_ist,
        mcx_only = matches!(segment_scope, TfVerifySegmentScope::McxOnly),
        instruments = summary.instruments,
        buckets_compared = summary.buckets_compared,
        mismatches = summary.mismatches,
        missing_tf_rows = summary.missing_tf_rows,
        no_coverage = summary.no_coverage,
        off_grid = summary.off_grid,
        duplicates = summary.duplicates,
        attributed_extreme = dhan_stats.attributed_extreme,
        attributed_first_trade = dhan_stats.attributed_first_trade,
        unsealed_at_read = dhan_stats.unsealed_at_read,
        sealed_through_secs_of_day = readiness.sealed_through_secs_of_day.unwrap_or(-1),
        read_final = readiness.verdict.is_ok(),
        not_final_reason = readiness.verdict.err().map_or("", |r| r.as_str()),
        unjudged_unsettled = dhan_stats.unjudged_unsettled,
        cleared_on_recheck = dhan_stats.cleared_on_recheck,
        elapsed_secs = run_started.elapsed().as_secs(),
        budget_secs = TF_VERIFY_RUN_BUDGET_SECS,
        "tf_consistency: daily timeframe-consistency verification complete"
    );
    summary
}

// ---------------------------------------------------------------------------
// Spawn wiring (dual-spawn from main.rs — process-global prefix + FAST arm)
// ---------------------------------------------------------------------------

/// The run's answer as its Telegram event. Pure.
#[must_use]
pub fn summary_event(s: TfConsistencySummaryData) -> NotificationEvent {
    NotificationEvent::TfConsistencySummary {
        dhan_date_ist: s.dhan_date_ist,
        instruments: s.instruments,
        buckets_compared: s.buckets_compared,
        mismatches: s.mismatches,
        missing_tf_rows: s.missing_tf_rows,
        no_coverage: s.no_coverage,
        off_grid: s.off_grid,
        duplicates: s.duplicates,
        degraded: s.degraded,
        truncated: s.truncated,
        status_label: s.status_label,
        top_detail: s.top_detail,
    }
}

/// Once-per-process guard: main.rs calls this from BOTH boot paths (the
/// FAST crash-recovery arm returns before the process-global prefix), and
/// a runtime lane restart must never double-spawn the daily task.
static TF_CONSISTENCY_SPAWNED: AtomicBool = AtomicBool::new(false);

/// Spawn the daily timeframe-consistency verifier: the inner task decides
/// (skip / sleep-to-15:40 / catch-up / forced run), runs the two passes,
/// and returns the summary; the outer supervisor converts the outcome into
/// the typed Telegram (`TfConsistencySummary` on success,
/// `TfConsistencyAborted` on Err/panic; graceful-shutdown cancellation
/// stays silent). Self-gates on `[tf_consistency] enabled` + the trading
/// day; `TICKVAULT_TF_VERIFY_NOW` forces a run and
/// `TICKVAULT_TF_VERIFY_DATE=YYYY-MM-DD` backfills a past trading day.
// TEST-EXEMPT: tokio wiring over the unit-tested pure decisions (decide_tf_verify_start / previous_trading_day / parse_tf_verify_date); the dual spawn sites are pinned by crates/app/tests/tf_consistency_wiring_guard.rs.
pub fn spawn_tf_consistency_tasks(
    config: &ApplicationConfig,
    trading_calendar: &std::sync::Arc<TradingCalendar>,
    notifier: &std::sync::Arc<NotificationService>,
) {
    // The market calendar line, and the after-close look at a special day.
    crate::special_day_report::spawn_special_day_report(
        config.questdb.clone(),
        std::sync::Arc::clone(trading_calendar),
    );
    if !config.tf_consistency.enabled {
        info!("tf_consistency: disabled by [tf_consistency] config — nothing spawned");
        return;
    }
    if TF_CONSISTENCY_SPAWNED.swap(true, Ordering::SeqCst) {
        // The other boot path already spawned it this process.
        return;
    }
    // Plan item M3: seeded at 0 so the first run's increment is a delta.
    for shape in ["extreme_straddle", "first_trade"] {
        metrics::counter!("tv_tf_verify_attributed_wider_total", "shape" => shape).increment(0);
    }
    metrics::counter!("tv_tf_verify_unsealed_at_read_total").increment(0);
    let qcfg = config.questdb.clone();
    let calendar = std::sync::Arc::clone(trading_calendar);
    let previous_notifier = std::sync::Arc::clone(notifier);
    let force_now_outer = std::env::var("TICKVAULT_TF_VERIFY_NOW")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    let inner: tokio::task::JoinHandle<Result<Option<(TfConsistencySummaryData, bool)>, String>> =
        tokio::spawn(async move {
            use chrono::{FixedOffset, TimeZone, Timelike, Utc};
            use tickvault_common::constants::IST_UTC_OFFSET_SECONDS;
            let Some(ist_offset) = FixedOffset::east_opt(IST_UTC_OFFSET_SECONDS) else {
                return Err("IST offset construction failed".to_string());
            };
            let force_now = std::env::var("TICKVAULT_TF_VERIFY_NOW")
                .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                .unwrap_or(false);
            // The previous session day, if its check never reached an answer:
            // before today's session, or after today's own check.
            let started = crate::tf_consistency_retry::ist_now();
            let previous_done = force_now
                || (started.1 < TF_VERIFY_TRIGGER_SECS_OF_DAY_IST
                    && crate::tf_consistency_retry::check_previous_session(
                        &qcfg,
                        &calendar,
                        &previous_notifier,
                        started,
                    )
                    .await);
            let now_ist = ist_offset.from_utc_datetime(&Utc::now().naive_utc());
            let today_ist = now_ist.date_naive();
            let now_secs_of_day = now_ist.time().num_seconds_from_midnight();
            // Past-day backfill: TICKVAULT_TF_VERIFY_DATE=YYYY-MM-DD,
            // honored ONLY alongside TICKVAULT_TF_VERIFY_NOW. Fail-closed:
            // a malformed / future / non-trading target refuses the run
            // loudly (the outer supervisor pages Aborted).
            let date_override: Option<NaiveDate> = if force_now {
                match std::env::var("TICKVAULT_TF_VERIFY_DATE") {
                    Ok(raw) => match parse_tf_verify_date(&raw) {
                        Some(d) if d <= today_ist && calendar.after_close_checks_apply(d) => {
                            Some(d)
                        }
                        Some(d) => {
                            return Err(format!(
                                "TICKVAULT_TF_VERIFY_DATE {d} must be a past-or-today \
                                 trading day — refusing the forced backfill"
                            ));
                        }
                        None => {
                            return Err(format!(
                                "invalid TICKVAULT_TF_VERIFY_DATE {raw:?} — expected YYYY-MM-DD"
                            ));
                        }
                    },
                    Err(_) => None,
                }
            } else {
                // L7(b): DATE without NOW does nothing — say so ONCE
                // instead of silently ignoring the operator's override.
                if std::env::var("TICKVAULT_TF_VERIFY_DATE").is_ok() {
                    warn!(
                        "tf_consistency: TICKVAULT_TF_VERIFY_DATE is ignored \
                         without TICKVAULT_TF_VERIFY_NOW=1 — set both to \
                         backfill a past trading day"
                    );
                }
                None
            };
            // A daytime Muhurat or drill session is checked too (2026-12-24);
            // an evening one is not over at 15:45, so it is left out.
            let is_trading_day = calendar.after_close_checks_apply(today_ist);
            match decide_tf_verify_start(now_secs_of_day, is_trading_day, force_now) {
                TfVerifyStart::SkipNonTradingDay => {
                    info!("tf_consistency: skipping (non-trading day)");
                    return Ok(None);
                }
                TfVerifyStart::RunNow => {
                    // L7(a) + the scoreboard round-5 mechanic: NOW without a
                    // DATE is refused on a non-trading day (an empty weekend
                    // "today") AND — for ANY run targeting today, i.e. bare
                    // NOW or NOW + DATE=today (L7-completion, refuter round
                    // 2) — on a trading day BEFORE the 15:40 trigger
                    // (today's candles are still unsealed — verifying them
                    // would page false findings). Info log, never a page;
                    // NOW + DATE for a past trading day stays allowed, and
                    // DATE=today AFTER the trigger stays allowed.
                    if let Some(reason) = forced_run_refusal(
                        date_override.is_some(),
                        date_override == Some(today_ist),
                        is_trading_day,
                        now_secs_of_day,
                    ) {
                        info!(
                            %reason,
                            check_time_ist = %clock_12h(TF_VERIFY_TRIGGER_SECS_OF_DAY_IST),
                            "tf_consistency: forced run refused (pass \
                             TICKVAULT_TF_VERIFY_DATE=YYYY-MM-DD for a PAST \
                             trading day, or re-run after check_time_ist)"
                        );
                        return Ok(None);
                    }
                    info!(
                        backfill_date = date_override
                            .map(|d| d.to_string())
                            .unwrap_or_else(|| "today".to_string()),
                        "tf_consistency: forced run (operator dry-run / backfill)"
                    );
                }
                TfVerifyStart::RunCatchUp => {
                    // Once-per-trading-day gate (2026-07-15): a post-15:40
                    // restart must not re-fire an already-delivered daily
                    // card. ONLY this catch-up arm consults the marker —
                    // the scheduled 15:40 fire and forced runs never do,
                    // and a FAILURE-class day never writes one (Rule 11:
                    // suppression never hides a failure).
                    if crate::daily_task_marker::daily_marker_exists(
                        TF_CONSISTENCY_MARKER_TASK,
                        today_ist,
                    ) {
                        // G11 (fix round 2): name the EXACT honored marker
                        // path so the operator hint is copy-pasteable.
                        let marker_path = crate::daily_task_marker::daily_marker_path(
                            TF_CONSISTENCY_MARKER_TASK,
                            today_ist,
                        );
                        info!(
                            marker_date = %today_ist,
                            marker_path = %marker_path.display(),
                            "tf_consistency: today's summary was already delivered — \
                             honoring the {today_ist} delivery marker and skipping \
                             the catch-up re-run (remove the marker file above or \
                             set TICKVAULT_TF_VERIFY_NOW=1 to force)"
                        );
                        return Ok(None);
                    }
                    info!(
                        now = %now_ist.time(),
                        "tf_consistency: late boot (past 15:45 IST) — running the day's \
                         verification now as a catch-up (DEDUP-idempotent)"
                    );
                }
                TfVerifyStart::SleepThenRun(secs_until) => {
                    info!(secs_until, "tf_consistency: sleeping until 15:45:00 IST");
                    tokio::time::sleep(std::time::Duration::from_secs(secs_until)).await;
                }
            }
            let target = date_override.unwrap_or(today_ist);
            // An answer that vouches for nothing, or not for everything, is
            // tried again while a whole attempt still ends before the stop.
            // Only the last answer is sent.
            let mut attempts: u32 = 1;
            let summary = loop {
                let summary = run_tf_consistency(&qcfg, target).await;
                let wait = crate::tf_consistency_retry::next_attempt_in_secs(
                    &summary.status_label,
                    attempts,
                    crate::tf_consistency_retry::ist_now().1,
                )
                .filter(|_| !force_now);
                let Some(wait) = wait else {
                    break summary;
                };
                warn!(
                    status = %summary.status_label,
                    attempts,
                    retry_in_secs = wait,
                    "tf_consistency: the check could not vouch for the day — trying again"
                );
                tokio::time::sleep(std::time::Duration::from_secs(u64::from(wait))).await;
                attempts = attempts.saturating_add(1);
            };
            info!("PROOF: tf_consistency verifier fired @ 15:45:00 IST");
            // Its own task: the summary above never waits for it.
            let after_calendar = std::sync::Arc::clone(&calendar);
            tokio::spawn(async move {
                crate::tf_consistency_seconds::run_seconds_sample(&qcfg, target).await;
                if !previous_done {
                    crate::tf_consistency_retry::check_previous_session(
                        &qcfg,
                        &after_calendar,
                        &previous_notifier,
                        crate::tf_consistency_retry::ist_now(),
                    )
                    .await;
                }
            });
            if summary_is_log_only(force_now, calendar.is_trading_day(target)) {
                warn!(
                    dhan_date = %summary.dhan_date_ist,
                    status = %summary.status_label,
                    instruments = summary.instruments,
                    buckets_compared = summary.buckets_compared,
                    mismatches = summary.mismatches,
                    missing_tf_rows = summary.missing_tf_rows,
                    "tf_consistency: special session day checked; no Telegram card is sent \
                     (its findings are in the audit table)"
                );
                return Ok(None);
            }
            // F4: the forced flag rides along so the notify predicate can
            // keep a forced run's answer LOUD (no_data included).
            Ok(Some((summary, force_now)))
        });
    let tf_notifier = std::sync::Arc::clone(notifier);
    tokio::spawn(async move {
        match inner.await {
            Ok(Ok(Some((s, forced_run)))) => {
                // MERGE RESOLVED 2026-07-15 (G9a collision site 2, roles
                // swapped — #1581 landed first): main's un-tupled arm +
                // 1-arg predicate were superseded by this tupled
                // (summary, forced_run) shape — forced runs always notify
                // (the F4 Rule-11 fix). Main's TRAP-B semantics are
                // preserved by the 2-arg predicate's scheduled-run arm.
                let status_label = s.status_label.clone();
                // Marker keyed on the VERIFIED (Dhan) date, never blindly
                // "today" — a forced past-date backfill must not suppress
                // today's catch-up (2026-07-15 once-per-day gate).
                let marker_date =
                    chrono::NaiveDate::parse_from_str(&s.dhan_date_ist, "%Y-%m-%d").ok();
                if should_notify_summary(&status_label, forced_run) {
                    tf_notifier.notify(summary_event(s));
                } else {
                    // no_data is log-only (2026-07-15): "nothing to check"
                    // must never page — the suppressed send is replaced by
                    // this one visible line (never a silent skip).
                    //
                    // TRAP-B (main #1581, preserved through the 2026-07-15
                    // merge): with the Groww live feed retired there are
                    // ZERO live candle producers, so a scheduled run
                    // legitimately reads no_data EVERY trading day — an
                    // unconditional daily Info page carries nothing
                    // actionable. NoData → log-only; blind still pages
                    // (Rule 11: BLIND ≠ no-data).
                    //
                    // G4b (fix round 2): warn!, not info! — this arm is
                    // structurally TRADING-DAY-only (scheduled/catch-up
                    // runs exist only on trading days per
                    // decide_tf_verify_start; forced runs always notify).
                    // Post-#1581 this is one EXPECTED warn line per
                    // trading day (log-only, no spam); it stays warn!
                    // rather than info! so the day any candle producer
                    // returns, an unexpectedly-empty discovery query (the
                    // PR #1474 blind-since-birth class) sits above the
                    // info noise floor.
                    //
                    // G4c — RULE-CONTRACT TENSION, recorded deliberately
                    // (see the plan file's Observability section):
                    // `tf-consistency-error-codes.md` §3's delivery
                    // contract reads "the typed TfConsistencySummary
                    // Telegram (ONE per run — Info only when clean WITH
                    // coverage or pure no-data)". This suppression
                    // intentionally deviates for the scheduled/catch-up
                    // no_data arm per the operator's direct 2026-07-15
                    // cleanliness escalation — PENDING the rule-file
                    // supersession the operator must land with a dated
                    // quote. Rule files are not editable in this PR.
                    warn!(
                        status = %status_label,
                        dhan_date = %s.dhan_date_ist,
                        "tf_consistency: nothing to check today (trading day) — \
                         Telegram summary suppressed (log-only; pass, failure \
                         and FORCED days still notify). If the feeds DID run \
                         today, suspect an empty discovery query."
                    );
                }
                // G4a (fix round 2): ONLY a "pass" marks the day delivered.
                // no_data no longer seals the marker — a trading-day
                // no_data can be a silently-empty discovery dataset (the
                // PR #1474 class), and marker-sealing it made every
                // same-day restart's catch-up skip too ("nothing to check"
                // forever, zero operator signal). mismatch/degraded/blind
                // ALSO leave the marker unwritten so a restart re-runs +
                // re-pages (Rule 11).
                //
                // F5 HONEST RESIDUAL (fix round 1, 2026-07-15 — timeboxed
                // decision): `notify()` is spawn-and-return with NO public
                // completion signal, so this marker records DISPATCH, not
                // DELIVERY. A Telegram-transport failure on a PASS day
                // still writes the marker, and every same-day restart then
                // skips — the operator gets no card until the next trading
                // day (self-heals). Bounded by: the TELEGRAM-01 drop
                // counter + the tv-telegram-drops CloudWatch alarm cover
                // transport-failure visibility, and the catch-up skip line
                // above names the honored marker date so a suppressed day
                // is diagnosable from logs. Gating the marker on delivery
                // needs a service.rs completion signal — deliberately not
                // smuggled into this fix round (see the plan file's
                // Failure Modes entry).
                if status_label == "pass"
                    && let Some(d) = marker_date
                {
                    // 2026-10-06 (plan item 51a): the write now reports its
                    // result. A failure changes nothing here except the log:
                    // a restart may re-send today's card (noisy-not-silent).
                    match crate::daily_task_marker::try_write_daily_marker(
                        TF_CONSISTENCY_MARKER_TASK,
                        d,
                    ) {
                        Ok(crate::daily_task_marker::MarkerDurability::Durable) => {}
                        Ok(crate::daily_task_marker::MarkerDurability::RenamedNotDirSynced) => {
                            warn!(
                                code = ErrorCode::TfVerify02RunDegraded.code_str(),
                                source = "tf_marker_write_failed",
                                durability = "renamed_not_dir_synced",
                                "tf_consistency: today's delivered marker was saved but its \
                                 folder was not synced to disk — a restart may re-send today's card"
                            );
                        }
                        Err(err) => {
                            warn!(
                                code = ErrorCode::TfVerify02RunDegraded.code_str(),
                                source = "tf_marker_write_failed",
                                ?err,
                                "tf_consistency: today's delivered marker could not be saved — \
                                 a restart may re-send today's card"
                            );
                        }
                    }
                }
            }
            // Non-trading-day skip, refused force, or a special day whose
            // answer is log-only: no page.
            Ok(Ok(None)) => {}
            Ok(Err(reason)) => {
                error!(
                    code = ErrorCode::TfVerify02RunDegraded.code_str(),
                    stage = "daily_run",
                    %reason,
                    "TF-VERIFY-02: the daily timeframe-consistency run failed"
                );
                tf_notifier.notify(NotificationEvent::TfConsistencyAborted { detail: reason });
            }
            Err(join_err) if join_err.is_panic() => {
                error!(
                    code = ErrorCode::TfVerify02RunDegraded.code_str(),
                    stage = "daily_panic",
                    %join_err,
                    "TF-VERIFY-02: the daily timeframe-consistency task crashed"
                );
                tf_notifier.notify(NotificationEvent::TfConsistencyAborted {
                    detail: format!("the timeframe check task crashed: {join_err}"),
                });
            }
            Err(_) => {
                // Cancellation during graceful shutdown (17:30 IST auto-stop,
                // `make stop`) — normal teardown, NOT an abort. No page.
                info!("tf_consistency: task cancelled during shutdown");
            }
        }
    });
    if !force_now_outer {
        spawn_mcx_pass2_task(
            config.questdb.clone(),
            std::sync::Arc::clone(trading_calendar),
            std::sync::Arc::clone(notifier),
        );
    }
    info!("tf_consistency: daily timeframe-consistency verifier spawned (process-global)");
}

/// Spawns Pass-2 post-MCX timeframe-consistency verification (`23:39` summer /
/// `00:04 D+1` winter IST) on its own task so `MCX_COMM` candles are verified
/// daily after MCX close without blocking or re-paging Pass 1's NSE/BSE run,
/// and winter cross-midnight restarts (`00:04..00:35 D+1`) pick up `prev_day`
/// whenever `tf-consistency-mcx-<prev_day>.marker` is absent (Wave 49).
fn spawn_mcx_pass2_task(
    qcfg: QuestDbConfig,
    calendar: std::sync::Arc<TradingCalendar>,
    notifier: std::sync::Arc<NotificationService>,
) {
    let mcx_notifier = std::sync::Arc::clone(&notifier);
    let inner = tokio::spawn(async move {
        let (now_date, now_secs) = crate::tf_consistency_retry::ist_now();
        let plan = decide_mcx_tf_verify_plan(now_date, now_secs, &calendar);
        for step in plan {
            let target = step.target_date;
            let (cur_date, cur_secs) = crate::tf_consistency_retry::ist_now();
            let trigger = tf_verify_mcx_trigger_session_secs(target);
            let elapsed_secs = if cur_date > target {
                tickvault_common::session_window::session_secs_since_trading_day_midnight(cur_secs)
            } else {
                cur_secs
            };
            let wait_secs = u64::from(trigger.saturating_sub(elapsed_secs));
            if wait_secs > 0 {
                info!(
                    %target,
                    wait_secs,
                    "tf_consistency_mcx: sleeping until post-MCX Pass-2 verification"
                );
                tokio::time::sleep(std::time::Duration::from_secs(wait_secs)).await;
            }
            let already_done = tokio::task::spawn_blocking(move || {
                crate::daily_task_marker::daily_marker_exists(
                    TF_CONSISTENCY_MCX_MARKER_TASK,
                    target,
                )
            })
            .await
            .unwrap_or(false);
            if already_done {
                let marker_path = crate::daily_task_marker::daily_marker_path(
                    TF_CONSISTENCY_MCX_MARKER_TASK,
                    target,
                );
                info!(
                    marker_date = %target,
                    marker_path = %marker_path.display(),
                    is_catch_up = step.is_catch_up,
                    "tf_consistency_mcx: post-MCX Pass-2 marker already present — skipping"
                );
                continue;
            }
            let mut attempts: u32 = 1;
            let summary = loop {
                let summary = run_tf_consistency_mcx(&qcfg, target).await;
                let retry_wait = crate::tf_consistency_retry::next_attempt_in_secs(
                    &summary.status_label,
                    attempts,
                    crate::tf_consistency_retry::ist_now().1,
                );
                let Some(retry_wait) = retry_wait else {
                    break summary;
                };
                warn!(
                    %target,
                    status = %summary.status_label,
                    attempts,
                    retry_in_secs = retry_wait,
                    "tf_consistency_mcx: Pass-2 check could not vouch for MCX — retrying"
                );
                tokio::time::sleep(std::time::Duration::from_secs(u64::from(retry_wait))).await;
                attempts = attempts.saturating_add(1);
            };
            let status_label = summary.status_label.clone();
            if should_notify_mcx_pass2_summary(&status_label) {
                notifier.notify(summary_event(summary));
            } else {
                info!(
                    %target,
                    status = %status_label,
                    instruments = summary.instruments,
                    buckets_compared = summary.buckets_compared,
                    "tf_consistency_mcx: Pass-2 completed cleanly (log-only; no midnight page)"
                );
            }
            if status_label == "pass" {
                let write_res = tokio::task::spawn_blocking(move || {
                    crate::daily_task_marker::try_write_daily_marker(
                        TF_CONSISTENCY_MCX_MARKER_TASK,
                        target,
                    )
                })
                .await;
                match write_res {
                    Ok(Ok(crate::daily_task_marker::MarkerDurability::Durable)) => {}
                    Ok(Ok(crate::daily_task_marker::MarkerDurability::RenamedNotDirSynced)) => {
                        warn!(
                            code = ErrorCode::TfVerify02RunDegraded.code_str(),
                            source = "tf_mcx_marker_write_failed",
                            %target,
                            durability = "renamed_not_dir_synced",
                            "tf_consistency_mcx: Pass-2 marker saved without folder sync"
                        );
                    }
                    Ok(Err(err)) => {
                        warn!(
                            code = ErrorCode::TfVerify02RunDegraded.code_str(),
                            source = "tf_mcx_marker_write_failed",
                            %target,
                            ?err,
                            "tf_consistency_mcx: Pass-2 marker could not be saved"
                        );
                    }
                    Err(err) => {
                        warn!(
                            code = ErrorCode::TfVerify02RunDegraded.code_str(),
                            source = "tf_mcx_marker_write_failed",
                            %target,
                            ?err,
                            "tf_consistency_mcx: Pass-2 marker task join failed"
                        );
                    }
                }
            }
        }
    });
    tokio::spawn(async move {
        match inner.await {
            Ok(()) => {}
            Err(join_err) if join_err.is_panic() => {
                error!(
                    code = ErrorCode::TfVerify02RunDegraded.code_str(),
                    stage = "mcx_pass2_panic",
                    %join_err,
                    "TF-VERIFY-02: the post-MCX Pass-2 timeframe-consistency task crashed"
                );
                mcx_notifier.notify(NotificationEvent::TfConsistencyAborted {
                    detail: format!("the post-MCX Pass-2 timeframe check crashed: {join_err}"),
                });
            }
            Err(_) => {
                info!("tf_consistency_mcx: Pass-2 task cancelled during shutdown");
            }
        }
    });
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn row(sod: i64, o: f64, h: f64, l: f64, c: f64, v: i64, tc: i64) -> CandleRow {
        CandleRow {
            ts_nanos: DAY_START + sod * NANOS_PER_SEC,
            open: o,
            high: h,
            low: l,
            close: c,
            volume: v,
            tick_count: tc,
        }
    }

    /// A whole IST day number (multiple of 86_400) so `bucket_start`'s
    /// day-floor arithmetic aligns with the verifier's seconds-of-day.
    const DAY_START: i64 = 20_000 * 86_400 * NANOS_PER_SEC;

    // -------------------------------------------------------------------
    // Scheduling
    // -------------------------------------------------------------------

    #[test]
    fn test_decide_tf_verify_start_trigger_constant_is_1540_ist() {
        assert_eq!(TF_VERIFY_TRIGGER_SECS_OF_DAY_IST, 56_700);
    }

    // -------------------------------------------------------------------
    // should_notify_summary (2026-07-15 no_data log-only gate)
    // -------------------------------------------------------------------

    #[test]
    fn test_should_notify_summary_suppresses_only_no_data() {
        assert!(
            !should_notify_summary("no_data", false),
            "a nothing-to-check day is log-only on scheduled/catch-up runs"
        );
    }

    #[test]
    fn test_should_notify_summary_forced_run_always_notifies() {
        // F4 (2026-07-15 fix round): a FORCED run must never answer with
        // silence — the catch-up skip message itself tells the operator to
        // force one; no_data included.
        assert!(
            should_notify_summary("no_data", true),
            "a forced run must notify even on no_data"
        );
        for label in ["pass", "mismatch", "degraded", "blind", ""] {
            assert!(should_notify_summary(label, true), "{label} forced");
        }
    }

    #[test]
    fn test_should_notify_summary_pass_and_failure_classes_notify() {
        // Rule 11: every verdict with information content still notifies —
        // pass (positive daily signal) AND every failure class.
        for label in ["pass", "mismatch", "degraded", "blind"] {
            assert!(
                should_notify_summary(label, false),
                "{label} must keep notifying"
            );
        }
        // Fail-open on an unknown / drifted label: notify, never silence.
        assert!(should_notify_summary("some_future_label", false));
        assert!(should_notify_summary("", false));
    }

    #[test]
    fn test_tf_consistency_marker_task_slug_is_pinned() {
        // The marker filename is derived from this slug — a drift would
        // orphan existing markers and re-fire the day's card once.
        assert_eq!(TF_CONSISTENCY_MARKER_TASK, "tf-consistency");
    }

    #[test]
    fn test_decide_tf_verify_start_sleeps_before_trigger() {
        // 15:44:00 IST → sleep 60s to 15:45:00.
        let now = 15 * 3600 + 44 * 60;
        assert_eq!(
            decide_tf_verify_start(now, true, false),
            TfVerifyStart::SleepThenRun(60)
        );
    }

    #[test]
    fn test_decide_tf_verify_start_catch_up_at_and_after_trigger() {
        assert_eq!(
            decide_tf_verify_start(TF_VERIFY_TRIGGER_SECS_OF_DAY_IST, true, false),
            TfVerifyStart::RunCatchUp
        );
        assert_eq!(
            decide_tf_verify_start(17 * 3600, true, false),
            TfVerifyStart::RunCatchUp
        );
    }

    #[test]
    fn test_decide_tf_verify_start_skips_non_trading_day() {
        assert_eq!(
            decide_tf_verify_start(10 * 3600, false, false),
            TfVerifyStart::SkipNonTradingDay
        );
    }

    #[test]
    fn test_decide_tf_verify_start_force_overrides_everything() {
        assert_eq!(
            decide_tf_verify_start(10 * 3600, false, true),
            TfVerifyStart::RunNow
        );
        assert_eq!(
            decide_tf_verify_start(20 * 3600, true, true),
            TfVerifyStart::RunNow
        );
    }

    #[test]
    fn test_parse_tf_verify_date_strict_shape() {
        assert_eq!(
            parse_tf_verify_date("2026-07-10"),
            NaiveDate::from_ymd_opt(2026, 7, 10)
        );
        assert_eq!(
            parse_tf_verify_date(" 2026-07-10 "),
            parse_tf_verify_date("2026-07-10")
        );
        assert!(parse_tf_verify_date("2026-7-10").is_none());
        assert!(parse_tf_verify_date("2026/07/10").is_none());
        assert!(parse_tf_verify_date("2026-13-01").is_none());
        assert!(parse_tf_verify_date("garbage").is_none());
        assert!(parse_tf_verify_date("").is_none());
    }

    fn test_calendar() -> TradingCalendar {
        use tickvault_common::config::{NseHolidayEntry, TradingConfig};
        TradingCalendar::from_config(&TradingConfig {
            market_open_time: "09:00:00".to_string(),
            market_close_time: "15:30:00".to_string(),
            order_cutoff_time: "15:29:00".to_string(),
            data_collection_start: "09:00:00".to_string(),
            data_collection_end: "15:30:00".to_string(),
            timezone: "Asia/Kolkata".to_string(),
            max_orders_per_second: 10,
            nse_holidays: vec![NseHolidayEntry {
                date: "2026-07-10".to_string(),
                name: "Synthetic Holiday".to_string(),
            }],
            muhurat_trading_dates: vec![],
            nse_mock_trading_dates: vec![],
        })
        .expect("test calendar")
    }

    #[test]
    fn test_summary_is_log_only_on_a_special_day_unless_forced() {
        assert!(summary_is_log_only(false, false));
        assert!(!summary_is_log_only(false, true));
        assert!(!summary_is_log_only(true, false));
        assert!(!summary_is_log_only(true, true));
    }

    #[test]
    fn test_previous_trading_day_walks_back_over_weekend_and_holiday() {
        let cal = test_calendar();
        // Monday 2026-07-13 walks back over Sun 12 / Sat 11 / holiday Fri 10
        // to Thursday 2026-07-09.
        let monday = NaiveDate::from_ymd_opt(2026, 7, 13).expect("date");
        assert_eq!(
            previous_trading_day(&cal, monday),
            NaiveDate::from_ymd_opt(2026, 7, 9)
        );
        // A plain mid-week day walks back exactly one day.
        let thursday = NaiveDate::from_ymd_opt(2026, 7, 9).expect("date");
        assert_eq!(
            previous_trading_day(&cal, thursday),
            NaiveDate::from_ymd_opt(2026, 7, 8)
        );
    }

    #[test]
    fn test_ist_day_start_nanos_is_midnight_epoch() {
        let d = NaiveDate::from_ymd_opt(2026, 7, 13).expect("date");
        let nanos = ist_day_start_nanos(d);
        assert_eq!(nanos % (SECS_PER_DAY * NANOS_PER_SEC), 0, "whole IST day");
        // Round-trips through chrono.
        let secs = nanos / NANOS_PER_SEC;
        assert_eq!(
            chrono::DateTime::from_timestamp(secs, 0).map(|dt| dt.date_naive()),
            Some(d)
        );
    }

    #[test]
    fn test_deterministic_run_ts_nanos_is_1540_of_target_day() {
        let day = 20_000_i64 * 86_400 * NANOS_PER_SEC;
        let run_ts = deterministic_run_ts_nanos(day);
        assert_eq!((run_ts - day) / NANOS_PER_SEC, 56_700, "15:45:00 IST");
    }

    // -------------------------------------------------------------------
    // Targets + grid
    // -------------------------------------------------------------------
    #[test]
    fn test_tf_verify_targets_are_every_written_minute_frame_above_1m() {
        // Asserted BY NAME. The old form of this test pinned `len() == 3` with
        // the comment "5 TFs minus M1 minus D1"; when M2/M30/M60 joined the
        // frame set it failed on the count alone, which tells you a number
        // changed but not whether the RIGHT frames are covered. Naming them
        // means a frame that quietly loses verification coverage — the actual
        // risk — fails the build too.
        //
        // 2026-09-18: `M2` LEFT this list, and the reason is the point. It
        // stopped being written when the operator's nine-frame set landed, but
        // this function still targeted it, and the verifier reports a missing
        // row for every window it can recompute from 1m and cannot find
        // stored. That is ~187 findings per instrument per run against a table
        // nobody fills, and the run summary pages on Telegram.
        //
        // 2026-09-19: `M2` and `D1` left the ENUM, so neither can be named
        // here at all — the guarantee those two assertions carried is now
        // structural rather than tested. What replaces them is the retired-name
        // scan at the end: it is the only form that still fails the build if a
        // dead frame ever comes back into verification.
        let targets = tf_verify_targets();
        assert_eq!(
            targets,
            vec![
                TfIndex::M3,
                TfIndex::M5,
                TfIndex::M15,
                TfIndex::M30,
                TfIndex::M60,
                // 2026-09-22: M10 became a real fold frame (ordinal 9, the
                // `candles_10m` table) so it is written and therefore verified.
                TfIndex::M10,
            ],
            "every minute-scale frame the lane WRITES must be verified"
        );

        // M1 is the baseline the others are recomputed FROM — verifying it
        // against itself proves nothing.
        assert!(!targets.contains(&TfIndex::M1));

        // Structural cross-check: every frame the lane writes, minus the
        // second-scale ones and the baseline, must appear here. This is what
        // catches a NEW frame being added to the fold and silently never
        // verified. Since 2026-09-19 `TfIndex::ALL` IS the written set, so the
        // cross-check no longer needs a writer predicate to express that.
        let written_minute_frames: Vec<TfIndex> = TfIndex::ALL
            .into_iter()
            .filter(|tf| !tf.is_second_scale() && !matches!(tf, TfIndex::M1))
            .collect();
        assert_eq!(
            targets, written_minute_frames,
            "a frame written by the lane but absent here would ship unverified"
        );

        // The other direction, and the half that outlived the M2 assertion: a
        // retired frame must never reappear as a target. Checked by TABLE NAME
        // rather than by variant, because a retired variant does not exist to
        // name — which is exactly why the variant-level assertions had to go.
        let target_tables: Vec<&'static str> = targets.iter().map(|tf| tf.table_name()).collect();
        for retired in [
            "candles_1d",
            "candles_2m",
            "candles_2s",
            "candles_4s",
            "candles_6s",
            "candles_10s",
            "candles_15s",
            "candles_30s",
        ] {
            assert!(
                !target_tables.contains(&retired),
                "{retired} lost its writer in the nine-frame collapse; \
                 verifying it would page daily against a table nobody fills"
            );
        }
    }

    /// C3: second-scale frames are GDF-feed-gated (zero rows arrive from
    /// the REST 1m fold), and a 30s target's penultimate window
    /// E=55_770 would sit inside the catchup margin — so the 15:40
    /// verify pass must stay minute-scale.
    #[test]
    fn test_verify_targets_exclude_second_scale_frames() {
        let targets = tf_verify_targets();
        assert!(
            targets.iter().all(|tf| !tf.is_second_scale()),
            "second-scale frame leaked into verify targets: {targets:?}"
        );
        // Deliberately NOT re-listing the frames here: the sibling test above
        // owns that list. Two copies of the same expectation is how one of
        // them goes stale unnoticed.
    }

    /// Per-TF daily bucket counts pinned as literals — each equals
    /// ceil(390 / minutes-per-bucket) for the 390-minute session.
    ///
    /// 2026-08-07 (NSE CAS change of 2026-08-03, session 375 -> 385 min):
    /// M3 125 -> 129, M5 75 -> 77, M15 25 -> 26.
    /// 2026-12-08 (SEBI CAS 2.0 effective 2026-12-07, session 385 -> 390 min):
    /// M3 129 -> 130, M5 77 -> 78, M15 stays 26 (now divides evenly).
    #[test]
    fn test_bucket_grid_daily_counts_all_3_tfs() {
        // 2026-08-28: 385 -> 400 minute session (09:00 pre-open open).
        // 2026-10-05: back to 385 (candles start at 09:15 again).
        // 2026-12-08: 385 -> 390 (SEBI CAS 2.0 close 15:40 -> 15:45).
        let expected: [(TfIndex, usize); 3] =
            [(TfIndex::M3, 130), (TfIndex::M5, 78), (TfIndex::M15, 26)];
        for (tf, count) in expected {
            let grid = bucket_grid(tf.seconds_per_bucket());
            assert_eq!(grid.len(), count, "window count for {}", tf.display_name());
            // ceil(390 / S_minutes) cross-check computed independently.
            let s_min = (tf.seconds_per_bucket() / 60) as usize;
            assert_eq!(count, 390usize.div_ceil(s_min), "{}", tf.display_name());
            // Exactly the last window is final; every end ≤ 15:45.
            assert!(grid.last().is_some_and(|w| w.is_final));
            assert_eq!(grid.iter().filter(|w| w.is_final).count(), 1);
            for w in &grid {
                assert!(w.end_effective_secs_of_day <= SESSION_CLOSE_SECS_OF_DAY_IST);
                assert!(w.start_secs_of_day < w.end_effective_secs_of_day);
            }
        }
    }

    #[test]
    fn test_bucket_grid_partial_final_windows_truncate_at_close() {
        // 2026-12-08: from 09:15 the 390-minute session is EVEN, so M2's last
        // window is [15:43, 15:45).
        let m2 = bucket_grid(120);
        let last = m2.last().expect("windows");
        assert_eq!(last.start_secs_of_day, 15 * 3600 + 43 * 60);
        assert_eq!(
            last.end_effective_secs_of_day,
            SESSION_CLOSE_SECS_OF_DAY_IST
        );
        // H1's last window is [15:15, 16:15) effective 15:40 (09:15-relative
        // grid again since 2026-10-05).
        let h1 = bucket_grid(3_600);
        let last = h1.last().expect("windows");
        assert_eq!(last.start_secs_of_day, 15 * 3600 + 15 * 60);
        assert_eq!(
            last.end_effective_secs_of_day,
            SESSION_CLOSE_SECS_OF_DAY_IST
        );
        // H4's last window is [13:15, 17:15) effective 15:40 (09:15-relative
        // grid again since 2026-10-05).
        let h4 = bucket_grid(14_400);
        let last = h4.last().expect("windows");
        assert_eq!(last.start_secs_of_day, 13 * 3600 + 15 * 60);
        assert_eq!(
            last.end_effective_secs_of_day,
            SESSION_CLOSE_SECS_OF_DAY_IST
        );
    }

    /// TRIPWIRE (the mask-risk answer): the verifier's INDEPENDENT grid
    /// must agree with `TfIndex::bucket_start` for probe instants across
    /// every target TF, AND with hand-typed literals computed by a human
    /// (neither implementation). If the aggregator's anchoring ever
    /// changes, this fails the build and forces a conscious dual update.
    #[test]
    fn test_tripwire_grid_agrees_with_tf_index_bucket_start() {
        let day_start_secs = 20_000_u32 * 86_400;
        let probes_sod: [u32; 9] = [
            33_300, // 09:15:00
            33_301, // 09:15:01
            33_450, // 09:17:30
            35_099, // 09:44:59
            35_100, // 09:45:00
            43_200, // 12:00:00
            54_899, // 15:14:59
            54_900, // 15:15:00
            55_799, // 15:29:59
        ];
        for tf in tf_verify_targets() {
            let grid = bucket_grid(tf.seconds_per_bucket());
            for sod in probes_sod {
                let tick = day_start_secs + sod;
                let agg_bucket = tf.bucket_start(tick) - day_start_secs;
                let ours = grid
                    .iter()
                    .find(|w| (w.start_secs_of_day..w.end_effective_secs_of_day).contains(&sod))
                    .unwrap_or_else(|| {
                        panic!("no window contains {sod} for {}", tf.display_name())
                    });
                assert_eq!(
                    ours.start_secs_of_day,
                    agg_bucket,
                    "grid drift vs TfIndex::bucket_start for {} at sod {sod}",
                    tf.display_name()
                );
            }
        }
        // Hand-typed literals (typed by a human, computed by neither impl):
        // 5m @ 09:17:30 → 09:15:00.
        assert_eq!(
            TfIndex::M5.bucket_start(day_start_secs + 33_450) - day_start_secs,
            33_300
        );
        // 15m @ 15:20:00 → 15:15:00.
        assert_eq!(
            TfIndex::M15.bucket_start(day_start_secs + 55_200) - day_start_secs,
            54_900
        );
        // 3m @ 09:45:00 → 09:45:00 (exact boundary opens the next bucket).
        assert_eq!(
            TfIndex::M3.bucket_start(day_start_secs + 35_100) - day_start_secs,
            35_100
        );
        // And the verifier's own grid agrees with those literals.
        assert!(
            bucket_grid(300)
                .iter()
                .any(|w| w.start_secs_of_day == 33_300)
        );
        // 2026-10-05: H1 and M30 are the two frames whose grid moves with
        // the anchor (900 s does not divide 3_600 or 1_800). Back on the
        // 09:15 anchor, H1's labels are 09:15/10:15/.../15:15 and M30's are
        // 09:15/09:45/..., so 15:15 (54_900) and 09:45 (35_100) are on grid.
        assert!(
            bucket_grid(3_600)
                .iter()
                .any(|w| w.start_secs_of_day == 54_900)
        );
        assert!(
            bucket_grid(1_800)
                .iter()
                .any(|w| w.start_secs_of_day == 35_100)
        );
    }

    #[test]
    fn test_is_on_grid_boundaries() {
        // 5m grid: 09:15 on, 09:16 off, 09:20 on; outside the session off.
        assert!(is_on_grid(33_300, 300));
        assert!(!is_on_grid(33_360, 300));
        assert!(is_on_grid(33_600, 300));
        assert!(!is_on_grid(i64::from(SESSION_CLOSE_SECS_OF_DAY_IST), 300));
        assert!(!is_on_grid(0, 300));
        assert!(!is_on_grid(-60, 300));
        // H1 grid: 15:15 on, 15:00 off (09:15 anchor again since 2026-10-05).
        assert!(is_on_grid(54_900, 3_600));
        assert!(!is_on_grid(54_000, 3_600));
        assert!(!is_on_grid(54_060, 3_600));
    }

    #[test]
    fn test_secs_of_day_from_nanos_round_trip() {
        assert_eq!(
            secs_of_day_from_nanos(DAY_START + 33_300 * NANOS_PER_SEC, DAY_START),
            33_300
        );
        assert_eq!(secs_of_day_from_nanos(DAY_START, DAY_START), 0);
    }

    // -------------------------------------------------------------------
    // Recompute + compare
    // -------------------------------------------------------------------

    #[test]
    fn test_recompute_window_first_max_min_last_sum() {
        let members = [
            row(33_300, 100.0, 101.0, 99.5, 100.5, 10, 3),
            row(33_360, 100.5, 102.0, 100.0, 101.5, 20, 4),
            row(33_420, 101.5, 101.75, 98.0, 99.0, 30, 5),
        ];
        let rec = recompute_window(&members)
            .expect("no overflow")
            .expect("non-empty");
        assert_eq!(rec.open, 100.0, "first open");
        assert_eq!(rec.high, 102.0, "max high");
        assert_eq!(rec.low, 98.0, "min low");
        assert_eq!(rec.close, 99.0, "last close");
        assert_eq!(rec.volume, 60, "sum volume");
        assert_eq!(rec.tick_count, 12, "sum tick_count");
    }

    #[test]
    fn a_mixed_sign_window_sums_the_gross_and_is_not_a_diff() {
        // The 2026-09-18 defect this guards: signed volume is NOT additive
        // across timeframes. Three minutes of +100, -100, +100 sum to +100 as
        // stored values, while the higher-TF bar covering them holds the gross
        // 300 with its OWN direction. Summing the stored values would report a
        // mismatch on nearly every window containing both up and down minutes
        // — a Telegram page every trading day.
        let members = [
            row(33_300, 100.0, 101.0, 99.5, 100.5, 100, 3),
            row(33_360, 100.5, 102.0, 100.0, 100.0, -100, 4),
            row(33_420, 100.0, 101.75, 98.0, 101.0, 100, 5),
        ];
        let rec = recompute_window(&members)
            .expect("no overflow")
            .expect("non-empty");
        assert_eq!(
            rec.volume, 300,
            "the recompute sums the GROSS quantity, which is what is conserved"
        );

        // A stored higher-TF bar of the same gross is clean whichever way it
        // closed — both signs must pass, or the verifier pages on half of all
        // windows by construction.
        for stored_volume in [300_i64, -300] {
            let stored = CandleRow {
                ts_nanos: 33_300,
                open: 100.0,
                high: 102.0,
                low: 98.0,
                close: 101.0,
                volume: stored_volume,
                tick_count: 12,
            };
            assert!(
                !diff_strict_fields(&stored, &rec).contains(&DiffField::Volume),
                "stored_volume={stored_volume}: matching gross is not a diff"
            );
        }

        // And a genuine magnitude mismatch still IS one.
        let wrong = CandleRow {
            ts_nanos: 33_300,
            open: 100.0,
            high: 102.0,
            low: 98.0,
            close: 101.0,
            volume: -299,
            tick_count: 12,
        };
        assert!(
            diff_strict_fields(&wrong, &rec).contains(&DiffField::Volume),
            "a real magnitude mismatch must still be reported"
        );
    }
    #[test]
    fn test_recompute_window_empty_and_single_member() {
        assert_eq!(recompute_window(&[]), Ok(None));
        let single = [row(33_300, 5.0, 6.0, 4.0, 5.5, 7, 2)];
        let rec = recompute_window(&single).expect("ok").expect("some");
        assert_eq!(
            rec,
            Recomputed {
                open: 5.0,
                high: 6.0,
                low: 4.0,
                close: 5.5,
                volume: 7,
                tick_count: 2
            }
        );
    }

    #[test]
    fn test_recompute_window_volume_checked_add_flags_overflow() {
        let members = [
            row(33_300, 1.0, 1.0, 1.0, 1.0, i64::MAX, 1),
            row(33_360, 1.0, 1.0, 1.0, 1.0, 1, 1),
        ];
        assert_eq!(recompute_window(&members), Err(VolumeOverflow));
        // i64::MAX alone is fine (boundary, no wrap).
        let max_only = [row(33_300, 1.0, 1.0, 1.0, 1.0, i64::MAX, 1)];
        assert_eq!(
            recompute_window(&max_only).expect("ok").map(|r| r.volume),
            Some(i64::MAX)
        );
    }

    #[test]
    fn test_to_paise_boundaries() {
        assert_eq!(to_paise(0.0), 0);
        assert_eq!(to_paise(25_647.50), 2_564_750);
        assert_eq!(to_paise(25_647.49), 2_564_749);
        // 0.005 neighborhood: ties round away from zero.
        assert_eq!(to_paise(0.005), 1);
        assert_eq!(to_paise(0.004), 0);
        assert_eq!(to_paise(-1.25), -125);
        // Large price stays exact at 2dp.
        assert_eq!(to_paise(99_999.99), 9_999_999);
    }

    #[test]
    fn test_diff_strict_fields_per_field_and_volume_exact() {
        let stored = row(33_300, 100.0, 101.0, 99.0, 100.5, 10, 3);
        let rec = Recomputed {
            open: 100.25,
            high: 101.0,
            low: 99.0,
            close: 100.75,
            volume: 12,
            tick_count: 3,
        };
        let diffs = diff_strict_fields(&stored, &rec);
        assert_eq!(
            diffs,
            vec![DiffField::Open, DiffField::Close, DiffField::Volume]
        );
        // Identical values (incl. a sub-paise wobble) do not diff.
        let rec_eq = Recomputed {
            open: 100.000_000_1,
            high: 101.0,
            low: 99.0,
            close: 100.5,
            volume: 10,
            tick_count: 99,
        };
        assert!(diff_strict_fields(&stored, &rec_eq).is_empty());
    }

    #[test]
    fn test_diff_field_as_str_labels_stable() {
        assert_eq!(DiffField::Open.as_str(), "open");
        assert_eq!(DiffField::High.as_str(), "high");
        assert_eq!(DiffField::Low.as_str(), "low");
        assert_eq!(DiffField::Close.as_str(), "close");
        assert_eq!(DiffField::Volume.as_str(), "volume");
    }

    #[test]
    fn test_dedup_sorted_rows_keeps_first_and_reports_dups() {
        let a = row(33_300, 1.0, 1.0, 1.0, 1.0, 1, 1);
        let mut b = a;
        b.close = 2.0;
        let c = row(33_360, 2.0, 2.0, 2.0, 2.0, 2, 2);
        let (rows, dups) = dedup_sorted_rows(vec![c, a, b]);
        assert_eq!(rows.len(), 2);
        // Which duplicate is "first" is server-order-dependent across
        // runs; within THIS response the first-seen row wins (stable sort).
        assert_eq!(rows[0].close, 1.0, "first-seen row wins in this response");
        assert_eq!(dups, vec![a.ts_nanos]);
        // No duplicates → empty dup list.
        let (rows, dups) = dedup_sorted_rows(vec![c]);
        assert_eq!(rows.len(), 1);
        assert!(dups.is_empty());
    }

    // -------------------------------------------------------------------
    // compare_tf classification
    // -------------------------------------------------------------------

    /// 5m window [09:15, 09:20): three 1m members recompute to the stored
    /// row exactly → one compared bucket, zero findings; the two missing
    /// interior minutes count a bucket gap (never a finding).
    #[test]
    fn test_compare_tf_matching_window_counts_gap_not_finding() {
        let ones = vec![
            row(33_300, 100.0, 101.0, 99.5, 100.5, 10, 3),
            row(33_360, 100.5, 102.0, 100.0, 101.5, 20, 4),
            row(33_420, 101.5, 101.75, 98.0, 99.0, 30, 5),
        ];
        let stored = vec![row(33_300, 100.0, 102.0, 98.0, 99.0, 60, 12)];
        let (findings, counts) = compare_tf(TfIndex::M5, &ones, &stored, DAY_START, None);
        assert!(findings.is_empty(), "{findings:?}");
        assert_eq!(counts.buckets_compared, 1);
        assert_eq!(counts.bucket_gaps, 1, "3 of 5 minutes present");
        assert_eq!(counts.soft_tick_count, 0);
    }

    #[test]
    fn test_compare_tf_reports_mismatch_per_field() {
        let ones = vec![row(33_300, 100.0, 101.0, 99.0, 100.5, 10, 3)];
        // Stored high + volume wrong.
        let stored = vec![row(33_300, 100.0, 105.0, 99.0, 100.5, 11, 3)];
        let (findings, counts) = compare_tf(TfIndex::M5, &ones, &stored, DAY_START, None);
        assert_eq!(counts.buckets_compared, 1);
        let cats: Vec<_> = findings.iter().map(|f| (f.category, f.field)).collect();
        assert!(cats.contains(&(FindingCategory::Mismatch, "high")));
        assert!(cats.contains(&(FindingCategory::Mismatch, "volume")));
        assert_eq!(findings.len(), 2);
        // Volume rows carry the exact i64s in the LONG cells.
        let vol = findings
            .iter()
            .find(|f| f.field == "volume")
            .expect("volume");
        assert_eq!((vol.stored_volume, vol.recomputed_volume), (11, 10));
        assert_eq!((vol.stored_value, vol.recomputed_value), (0.0, 0.0));
    }

    #[test]
    fn test_compare_tf_missing_tf_row_pages_when_1m_present() {
        let ones = vec![row(33_300, 100.0, 101.0, 99.0, 100.5, 10, 3)];
        let (findings, counts) = compare_tf(TfIndex::M5, &ones, &[], DAY_START, None);
        assert_eq!(counts.buckets_compared, 0);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].category, FindingCategory::MissingTfRow);
        assert_eq!(findings[0].bucket_secs_of_day, 33_300);
        assert_eq!(findings[0].one_m_rows, 1);
    }

    #[test]
    fn test_compare_tf_no_1m_coverage_when_stored_over_nothing() {
        let stored = vec![row(33_300, 100.0, 101.0, 99.0, 100.5, 10, 3)];
        let (findings, counts) = compare_tf(TfIndex::M5, &[], &stored, DAY_START, None);
        assert_eq!(counts.buckets_compared, 0);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].category, FindingCategory::No1mCoverage);
    }

    #[test]
    fn test_compare_tf_off_grid_stored_ts_detected() {
        // A 09:16:00 "5m" row is off the 09:15-anchored grid.
        let stored = vec![row(33_360, 100.0, 101.0, 99.0, 100.5, 10, 3)];
        let (findings, _) = compare_tf(TfIndex::M5, &[], &stored, DAY_START, None);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].category, FindingCategory::OffGridTs);
        assert_eq!(findings[0].bucket_secs_of_day, 33_360);
    }

    #[test]
    fn test_compare_tf_duplicate_stored_rows_flagged_first_wins() {
        let ones = vec![row(33_300, 100.0, 101.0, 99.0, 100.5, 10, 3)];
        let first = row(33_300, 100.0, 101.0, 99.0, 100.5, 10, 3);
        let mut second = first;
        second.close = 999.0;
        let (findings, counts) = compare_tf(TfIndex::M5, &ones, &[first, second], DAY_START, None);
        // The duplicate is flagged; the compare ran on the FIRST row and
        // matched, so no mismatch rows.
        assert_eq!(counts.buckets_compared, 1);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].category, FindingCategory::DuplicateKey);
    }

    #[test]
    fn test_compare_tf_window_boundary_membership() {
        // ts == window start is IN; ts == window end is OUT (next window).
        let ones = vec![
            row(33_300, 1.0, 1.0, 1.0, 1.0, 1, 1), // [09:15, 09:20)
            row(33_600, 2.0, 2.0, 2.0, 2.0, 2, 1), // exactly 09:20 → next
        ];
        let stored = vec![
            row(33_300, 1.0, 1.0, 1.0, 1.0, 1, 1),
            row(33_600, 2.0, 2.0, 2.0, 2.0, 2, 1),
        ];
        let (findings, counts) = compare_tf(TfIndex::M5, &ones, &stored, DAY_START, None);
        assert!(findings.is_empty(), "{findings:?}");
        assert_eq!(counts.buckets_compared, 2);
    }

    #[test]
    fn test_compare_tf_final_window_m15_members_stop_at_1529() {
        // M15 final window [15:15, 15:30) (exact — 375 divides by 15): the
        // 15:29 minute is a member; nothing ≥ 15:30 can exist.
        let ones = vec![
            row(54_900, 10.0, 11.0, 9.0, 10.5, 5, 2),  // 15:15
            row(55_740, 10.5, 12.0, 10.0, 11.0, 5, 2), // 15:29
        ];
        let stored = vec![row(54_900, 10.0, 12.0, 9.0, 11.0, 10, 4)];
        let (findings, counts) = compare_tf(TfIndex::M15, &ones, &stored, DAY_START, None);
        assert!(findings.is_empty(), "{findings:?}");
        assert_eq!(counts.buckets_compared, 1);
    }

    #[test]
    fn test_compare_tf_tick_count_divergence_is_soft() {
        let ones = vec![row(33_300, 1.0, 1.0, 1.0, 1.0, 1, 5)];
        let stored = vec![row(33_300, 1.0, 1.0, 1.0, 1.0, 1, 6)];
        let (findings, counts) = compare_tf(TfIndex::M5, &ones, &stored, DAY_START, None);
        assert!(findings.is_empty(), "soft signal must not page");
        assert_eq!(counts.soft_tick_count, 1);
    }

    #[test]
    fn test_compare_tf_volume_overflow_degrades_window() {
        let ones = vec![
            row(33_300, 1.0, 1.0, 1.0, 1.0, i64::MAX, 1),
            row(33_360, 1.0, 1.0, 1.0, 1.0, 1, 1),
        ];
        let stored = vec![row(33_300, 1.0, 1.0, 1.0, 1.0, 1, 1)];
        let (findings, counts) = compare_tf(TfIndex::M5, &ones, &stored, DAY_START, None);
        assert_eq!(counts.volume_overflows, 1);
        assert_eq!(counts.buckets_compared, 0, "corrupt window not compared");
        assert!(findings.is_empty());
    }

    // -------------------------------------------------------------------
    // SQL builders
    // -------------------------------------------------------------------

    /// REGRESSION LOCK (the cross_verify 2026-07-10 lesson): micros WHERE
    /// window (16 digits for a 2026 day), nanos-rescaled key, feed filter,
    /// explicit LIMIT. Digit-magnitude semantics, not substring presence.
    #[test]
    fn test_select_1m_sql_micros_window_nanos_key_feed_filter_and_limit() {
        let day_start_ist_nanos = 1_784_005_200_000_000_000_i64;
        let sql = select_1m_sql("dhan", 13, "IDX_I", day_start_ist_nanos);
        let start_micros = day_start_ist_nanos / 1_000;
        let end_micros = start_micros + 86_400 * MICROS_PER_SEC;
        assert_eq!(start_micros.to_string().len(), 16, "16-digit micros bound");
        assert!(sql.contains(&format!("ts >= {start_micros}")), "{sql}");
        assert!(sql.contains(&format!("ts < {end_micros}")), "{sql}");
        assert!(
            !sql.contains(&day_start_ist_nanos.to_string()),
            "19-digit nanos literal banned: {sql}"
        );
        assert!(sql.contains("(ts / 1) * 1000 AS ts_nanos"), "{sql}");
        assert!(sql.contains("FROM candles_1m"), "{sql}");
        assert!(sql.contains("security_id = 13"), "{sql}");
        assert!(sql.contains("segment = 'IDX_I'"), "{sql}");
        assert!(sql.contains("feed = 'dhan'"), "{sql}");
        assert!(sql.contains("ORDER BY ts ASC"), "{sql}");
        // 2026-07-18 LIMIT+1 probe: cap 500 → fetch 501.
        assert!(sql.contains("LIMIT 501"), "explicit LIMIT+1 probe: {sql}");
        assert!(sql.contains("tick_count"), "{sql}");
    }

    #[test]
    fn test_select_tf_union_sql_has_one_arm_per_target_and_excludes_1m_and_1d() {
        let sql = select_tf_union_sql("groww", 1333, "NSE_EQ", 1_784_005_200_000_000_000);
        // Derived from the target list rather than hardcoded, so adding a
        // frame cannot leave this arm count behind.
        let targets = tf_verify_targets();
        assert_eq!(
            sql.matches(" UNION ALL ").count(),
            targets.len() - 1,
            "one arm per verify target ({} targets): {sql}",
            targets.len()
        );
        for tf in tf_verify_targets() {
            assert!(
                sql.contains(&format!("FROM {}", tf.table_name())),
                "missing arm for {}: {sql}",
                tf.display_name()
            );
            assert!(
                sql.contains(&format!("'{}' AS tf", tf.display_name())),
                "{sql}"
            );
        }
        assert!(
            !sql.contains("FROM candles_1m "),
            "1m is the baseline: {sql}"
        );
        assert!(!sql.contains("candles_1d"), "D1 excluded by design: {sql}");
        assert!(sql.contains("feed = 'groww'"), "{sql}");
        // M4: the LIMIT must bind to the WHOLE union via the wrapped
        // subquery shape (the discovery-builder precedent) — a bare LIMIT
        // after the last UNION ALL arm binds unreliably on QuestDB.
        assert!(
            sql.starts_with("SELECT * FROM ("),
            "union must be wrapped so LIMIT binds to the whole union: {sql}"
        );
        // 2026-07-18 LIMIT+1 probe: cap 2,000 → fetch 2,001.
        assert!(
            sql.ends_with(") LIMIT 2001"),
            "explicit whole-union LIMIT+1 probe: {sql}"
        );
    }

    #[test]
    fn test_select_instruments_sql_unions_1m_plus_every_target_with_limit() {
        let sql = select_instruments_sql("dhan", 1_784_005_200_000_000_000);
        assert!(sql.starts_with("SELECT DISTINCT security_id, segment FROM ("));
        // 1m (the baseline) plus one arm per verify target.
        assert_eq!(
            sql.matches(" UNION ALL ").count(),
            tf_verify_targets().len(),
            "1m + one arm per target: {sql}"
        );
        assert!(sql.contains("FROM candles_1m"), "{sql}");
        assert!(sql.contains("FROM candles_15m"), "{sql}");
        assert!(!sql.contains("candles_1d"), "{sql}");
        assert!(sql.contains("feed = 'dhan'"), "{sql}");
        // 2026-07-18 LIMIT+1 probe. RE-BLESSED 2026-08-19: this pinned the
        // literal `LIMIT 3001`, so raising the cap with the universe (3,000 →
        // 26,000) broke it. Derived from the constant now — the property worth
        // pinning is "exactly one row past the cap, so truncation is
        // detectable", not the arithmetic of one particular cap.
        assert!(
            sql.ends_with(&format!(
                "LIMIT {}",
                TF_VERIFY_DISCOVERY_ROW_LIMIT.saturating_add(1)
            )),
            "{sql}"
        );
    }

    // -------------------------------------------------------------------
    // Parsers
    // -------------------------------------------------------------------

    #[test]
    fn test_parse_1m_dataset_happy_path_skips_malformed_flags_cap() {
        let body = r#"{"dataset":[
            [1780380120000000000,100.0,101.0,99.0,100.5,10,3],
            ["bad row"],
            [1780380180000000000,101.0,102.0,100.0,101.5,20,4]
        ]}"#;
        let (rows, truncated) = parse_1m_dataset(body, 500).expect("parse");
        assert_eq!(rows.len(), 2);
        assert!(!truncated);
        assert_eq!(rows[0].tick_count, 3);
        // Malformed body errors (never a silent empty pass).
        assert!(parse_1m_dataset("not json", 500).is_err());
        assert!(parse_1m_dataset("{}", 500).is_err());
        // 2026-07-18 LIMIT+1 semantics: an at-cap dataset is COMPLETE;
        // only MORE than the cap (the +1 probe row) trips the tripwire.
        let two_rows = r#"{"dataset":[
            [1,1.0,1.0,1.0,1.0,1,1],
            [2,1.0,1.0,1.0,1.0,1,1]
        ]}"#;
        let (_, at_cap) = parse_1m_dataset(two_rows, 2).expect("parse");
        assert!(!at_cap, "returned == cap is a COMPLETE exact-boundary day");
        let (_, truncated) = parse_1m_dataset(two_rows, 1).expect("parse");
        assert!(truncated, "returned > cap must trip");
    }

    #[test]
    fn test_parse_tf_union_dataset_groups_by_label_and_flags_cap() {
        let body = r#"{"dataset":[
            ["5m",1780380120000000000,100.0,101.0,99.0,100.5,10,3],
            ["15m",1780380120000000000,100.0,102.0,98.0,101.0,60,12],
            ["bogus",1,1.0,1.0,1.0,1.0,1,1]
        ]}"#;
        let (rows, truncated) = parse_tf_union_dataset(body, 2_000).expect("parse");
        assert!(!truncated);
        assert_eq!(rows.len(), 2, "unknown tf label skipped");
        assert_eq!(rows[0].0, TfIndex::M5);
        assert_eq!(rows[1].0, TfIndex::M15);
        assert!(parse_tf_union_dataset("nope", 10).is_err());
        // 2026-07-18 LIMIT+1 semantics: at-cap complete, over-cap trips.
        let (_, at_cap) = parse_tf_union_dataset(body, 3).expect("parse");
        assert!(!at_cap);
        let (_, truncated) = parse_tf_union_dataset(body, 2).expect("parse");
        assert!(truncated);
    }

    #[test]
    fn test_parse_instruments_dataset_rows_and_cap() {
        let body = r#"{"dataset":[[13,"IDX_I"],[1333,"NSE_EQ"],["bad"]]}"#;
        let (rows, truncated) = parse_instruments_dataset(body, 3_000).expect("parse");
        assert_eq!(
            rows,
            vec![(13, "IDX_I".to_string()), (1333, "NSE_EQ".to_string())]
        );
        assert!(!truncated);
        // 2026-07-18 LIMIT+1 semantics: at-cap complete, over-cap trips.
        let (_, at_cap) = parse_instruments_dataset(body, 3).expect("parse");
        assert!(!at_cap);
        let (_, truncated) = parse_instruments_dataset(body, 2).expect("parse");
        assert!(truncated);
        assert!(parse_instruments_dataset("x", 10).is_err());
    }

    // -------------------------------------------------------------------
    // Status classification
    // -------------------------------------------------------------------

    #[test]
    fn test_classify_run_status_precedence() {
        use RunStatus::{Blind, Degraded, MismatchFound, NoData, Pass};
        // compared == 0: rows seen (or any degrade) → Blind; clean-empty →
        // NoData (Rule 11: never a pass on an empty compare set).
        assert_eq!(classify_run_status(0, 0, false, true), Blind);
        assert_eq!(classify_run_status(0, 0, true, false), Blind);
        assert_eq!(
            classify_run_status(0, 5, false, true),
            Blind,
            "compared==0 wins"
        );
        assert_eq!(classify_run_status(0, 0, false, false), NoData);
        // Coverage: findings beat degraded; degraded beats pass.
        assert_eq!(classify_run_status(10, 1, true, true), MismatchFound);
        assert_eq!(classify_run_status(10, 0, true, true), Degraded);
        assert_eq!(classify_run_status(10, 0, false, true), Pass);
    }

    /// HIGH-3 (dead-fold false-OK, 2026-07-16): zero candles + nonzero
    /// source rows must classify Blind (the source check flips
    /// rows_seen); zero + zero stays NoData.
    #[test]
    fn test_empty_candles_with_source_rows_is_blind_vs_nodata() {
        use RunStatus::{Blind, NoData};
        // Nonzero source rows → the fold is the dead component → Blind.
        assert!(empty_candles_with_source_rows_is_blind(1));
        assert!(empty_candles_with_source_rows_is_blind(375));
        assert_eq!(
            classify_run_status(0, 0, false, empty_candles_with_source_rows_is_blind(375)),
            Blind,
            "zero candles + nonzero spot rows must page Blind, never NoData"
        );
        // Zero (or nonsensical negative) source rows → genuinely nothing
        // to check → NoData stands.
        assert!(!empty_candles_with_source_rows_is_blind(0));
        assert!(!empty_candles_with_source_rows_is_blind(-1));
        assert_eq!(
            classify_run_status(0, 0, false, empty_candles_with_source_rows_is_blind(0)),
            NoData
        );
    }

    /// HIGH-3 companions: the COUNT SQL keeps the hardened read shape
    /// (micros window, feed scope) and the parser is total on garbage.
    #[test]
    fn test_select_source_row_count_sql_and_parse_count_dataset() {
        let day_start_nanos = 1_752_600_600_000_000_000_i64;
        let sql = select_source_row_count_sql("dhan", day_start_nanos);
        // ⚠ RE-POINTED 2026-09-16: the source table is `ticks`, not `rest_spot_1m`.
        // The operator's SOCKETS-ONLY directive
        // (`no-rest-except-live-feed-2026-06-27.md` §12.10) deleted the
        // per-minute spot-1m WRITER, so `rest_spot_1m` stops receiving rows and
        // a count over it would read 0 every day. This verifier was RE-POINTED
        // rather than deleted: with zero source rows its verdict degrades from
        // Blind/High to NoData/Info, which is an undeclared alarm-severity
        // REDUCTION — the false-OK class the rule file forbids. `ticks` is the
        // socket-era source the candles are actually folded from, so the
        // Blind-vs-NoData distinction stays honest.
        assert!(sql.starts_with("SELECT count(*) FROM ticks"), "{sql}");
        assert!(sql.contains("feed = 'dhan'"));
        // Micros window, same day-bounds shape as the sibling builders.
        let (start, end) = day_bounds_micros(day_start_nanos);
        assert!(sql.contains(&format!("ts >= {start}")));
        assert!(sql.contains(&format!("ts < {end}")));

        assert_eq!(parse_count_dataset(r#"{"dataset": [[42]]}"#), Some(42));
        assert_eq!(parse_count_dataset(r#"{"dataset": [[0]]}"#), Some(0));
        // Float-serialized counts fold through the row_i64 fallback.
        assert_eq!(parse_count_dataset(r#"{"dataset": [[7.0]]}"#), Some(7));
        // Malformed shapes are None (degraded read), never zero.
        assert_eq!(parse_count_dataset("not json"), None);
        assert_eq!(parse_count_dataset(r#"{"dataset": []}"#), None);
        assert_eq!(parse_count_dataset(r#"{"nope": true}"#), None);
    }

    #[test]
    fn test_should_notify_summary_nodata_is_log_only_all_other_arms_page() {
        // TRAP-B (2026-07-15, main #1581) adapted to the 2-arg forced-aware
        // predicate (merge resolution): scheduled NoData → log-only;
        // Pass / MismatchFound / Degraded / Blind ALL page (Rule 11:
        // blind ≠ no-data); an unknown/drifted label fails LOUD; and a
        // FORCED run notifies even on NoData (the F4 Rule-11 fix).
        assert!(!should_notify_summary(RunStatus::NoData.as_str(), false));
        assert!(should_notify_summary(RunStatus::Pass.as_str(), false));
        assert!(should_notify_summary(
            RunStatus::MismatchFound.as_str(),
            false
        ));
        assert!(should_notify_summary(RunStatus::Degraded.as_str(), false));
        assert!(should_notify_summary(RunStatus::Blind.as_str(), false));
        assert!(should_notify_summary("some_future_label", false));
        assert!(should_notify_summary(RunStatus::NoData.as_str(), true));
    }

    #[test]
    fn test_run_status_as_str_labels_stable() {
        assert_eq!(RunStatus::Pass.as_str(), "pass");
        assert_eq!(RunStatus::MismatchFound.as_str(), "mismatch");
        assert_eq!(RunStatus::Degraded.as_str(), "degraded");
        assert_eq!(RunStatus::Blind.as_str(), "blind");
        assert_eq!(RunStatus::NoData.as_str(), "no_data");
    }

    #[test]
    fn test_combine_statuses_matrix() {
        use RunStatus::{Blind, Degraded, MismatchFound, NoData, Pass};
        assert_eq!(combine_statuses(NoData, NoData), NoData);
        assert_eq!(combine_statuses(Blind, NoData), Blind);
        assert_eq!(combine_statuses(Blind, Blind), Blind);
        assert_eq!(combine_statuses(MismatchFound, Blind), MismatchFound);
        assert_eq!(combine_statuses(Pass, MismatchFound), MismatchFound);
        assert_eq!(
            combine_statuses(Pass, Blind),
            Degraded,
            "one leg unreadable"
        );
        assert_eq!(combine_statuses(Degraded, Pass), Degraded);
        assert_eq!(combine_statuses(Pass, Pass), Pass);
        assert_eq!(
            combine_statuses(Pass, NoData),
            Pass,
            "feed-off leg never demotes"
        );
        assert_eq!(combine_statuses(NoData, Pass), Pass);
    }

    #[test]
    fn test_pass_stats_paging_findings_sums_paging_classes_only() {
        let stats = PassStats {
            mismatch_cells: 1,
            missing_tf_rows: 2,
            no_coverage: 3,
            off_grid: 4,
            duplicates: 5,
            bucket_gaps: 100,
            soft_tick_count: 100,
            ..PassStats::default()
        };
        assert_eq!(stats.paging_findings(), 15, "gaps + soft never page");
    }

    // -------------------------------------------------------------------
    // Rendering helpers
    // -------------------------------------------------------------------

    #[test]
    fn test_format_ist_12h_bands() {
        assert_eq!(format_ist_12h(33_300), "9:15 AM");
        assert_eq!(format_ist_12h(35_100), "9:45 AM");
        assert_eq!(format_ist_12h(43_200), "12:00 PM");
        assert_eq!(format_ist_12h(54_900), "3:15 PM");
        assert_eq!(format_ist_12h(55_740), "3:29 PM");
        assert_eq!(format_ist_12h(0), "12:00 AM");
    }

    #[test]
    fn test_detail_line_wordings_per_category() {
        let base = FindingDraft {
            tf: "5m",
            bucket_secs_of_day: 36_900, // 10:15 AM
            category: FindingCategory::Mismatch,
            field: "high",
            stored_value: 25_647.5,
            recomputed_value: 25_647.0,
            stored_volume: 11,
            recomputed_volume: 10,
            one_m_rows: 5,
        };
        let line = detail_line("dhan", "IDX_I", 13, &base);
        assert_eq!(
            line,
            "dhan IDX_I id 13 5m 10:15 AM: high stored 25647.50 recomputed 25647.00"
        );
        let vol = FindingDraft {
            field: "volume",
            ..base.clone()
        };
        assert!(detail_line("dhan", "IDX_I", 13, &vol).contains("volume stored 11 recomputed 10"));
        let missing = FindingDraft {
            category: FindingCategory::MissingTfRow,
            field: "n/a",
            ..base.clone()
        };
        assert!(detail_line("groww", "NSE_EQ", 1333, &missing).contains("candle missing"));
        let no_cov = FindingDraft {
            category: FindingCategory::No1mCoverage,
            field: "n/a",
            ..base.clone()
        };
        assert!(detail_line("dhan", "IDX_I", 13, &no_cov).contains("no 1-minute data"));
        let off = FindingDraft {
            category: FindingCategory::OffGridTs,
            field: "n/a",
            ..base.clone()
        };
        assert!(detail_line("dhan", "IDX_I", 13, &off).contains("off the 9:15 grid"));
        let dup = FindingDraft {
            category: FindingCategory::DuplicateKey,
            field: "n/a",
            ..base
        };
        assert!(detail_line("dhan", "IDX_I", 13, &dup).contains("duplicate rows"));
    }

    #[test]
    fn test_always_on_string_set_maps_codes_to_segment_strings() {
        let mut raw: HashSet<(u64, u8)> = HashSet::new();
        raw.insert((5024, 0)); // GIFT Nifty, IDX_I
        raw.insert((42, 2)); // NSE_FNO
        let mapped = always_on_string_set(&raw);
        assert!(mapped.contains(&(5024, "IDX_I".to_string())));
        assert!(mapped.contains(&(42, "NSE_FNO".to_string())));
        assert_eq!(mapped.len(), 2);
        assert!(always_on_string_set(&HashSet::new()).is_empty());
    }

    // -------------------------------------------------------------------
    // Session-constant drift pin (runtime twin of the const asserts)
    // -------------------------------------------------------------------

    #[test]
    fn test_session_bounds_agree_with_common_constants() {
        // 2026-10-05: back to 09:15 (candles start at the market open).
        assert_eq!(SESSION_OPEN_SECS_OF_DAY_IST, 33_300);
        // 2026-08-07: 15:30 -> 15:40 (NSE CAS change 2026-08-03).
        // 2026-12-08: 15:40 -> 15:45 (SEBI CAS 2.0 effective 2026-12-07).
        assert_eq!(SESSION_CLOSE_SECS_OF_DAY_IST, 56_700);
        assert_eq!(
            i64::from(SESSION_OPEN_SECS_OF_DAY_IST) * NANOS_PER_SEC,
            MARKET_OPEN_IST_NANOS
        );
        assert_eq!(
            i64::from(SESSION_CLOSE_SECS_OF_DAY_IST) * NANOS_PER_SEC,
            MARKET_CLOSE_IST_NANOS
        );
    }

    #[test]
    fn test_run_budget_and_caps_are_sane() {
        // The budget ends the worst case at ~15:55 IST, before the 17:30
        // auto-stop; the caps sit strictly above the arithmetic maxima.
        assert_eq!(TF_VERIFY_RUN_BUDGET_SECS, 900);
        assert!(TF_VERIFY_1M_ROW_LIMIT > 375);
        assert!(TF_VERIFY_TF_UNION_ROW_LIMIT > 903);
        // Re-blessed 2026-08-19 with the universe cap (1,200 → 25,000): the
        // discovery query must clear the WHOLE authorized universe, or the
        // daily pass truncates on every run and reads degraded forever.
        assert!(TF_VERIFY_DISCOVERY_ROW_LIMIT > 25_000);
        assert_eq!(TF_VERIFY_MAX_AUDIT_ROWS_PER_RUN, 10_000);
        assert_eq!(TF_VERIFY_PREV_DAY_LOOKBACK_DAYS, 7);
        assert_eq!(TF_VERIFY_MAX_RESPONSE_BYTES, 8 * 1024 * 1024);
    }

    // -------------------------------------------------------------------
    // H1 — Groww final-window tail carve-out
    // -------------------------------------------------------------------

    // -------------------------------------------------------------------
    // H2 — state-independent always-on exclusion
    // -------------------------------------------------------------------

    /// H2: an out-of-session 1m row marks the instrument always-on from
    /// the DATA alone — no registry set involved, so the exclusion holds
    /// even on FAST-arm boots where `always_on::current()` is empty.
    #[test]
    fn test_has_out_of_session_1m_row_detects_always_on_without_registry() {
        // 03:00 IST — the GIFT-Nifty overnight signature.
        let overnight = vec![row(3 * 3600, 1.0, 1.0, 1.0, 1.0, 0, 1)];
        assert!(has_out_of_session_1m_row(&overnight, DAY_START));
        // Boundary: exactly 15:45:00 is OUT of session (close is exclusive).
        let at_close = vec![row(56_700, 1.0, 1.0, 1.0, 1.0, 0, 1)];
        assert!(has_out_of_session_1m_row(&at_close, DAY_START));
        // Boundary: 09:14:59 is OUT; 09:15:00 and 15:44:00 are IN.
        // 2026-10-05: no pre-open bar exists any more, so a 09:00-09:14 1m
        // row is out of session again.
        let before_open = vec![row(33_299, 1.0, 1.0, 1.0, 1.0, 0, 1)];
        assert!(has_out_of_session_1m_row(&before_open, DAY_START));
        let pre_open = vec![row(32_400, 1.0, 1.0, 1.0, 1.0, 0, 1)];
        assert!(has_out_of_session_1m_row(&pre_open, DAY_START));
        let in_session = vec![
            row(33_300, 1.0, 1.0, 1.0, 1.0, 0, 1),
            row(56_640, 1.0, 1.0, 1.0, 1.0, 0, 1),
        ];
        assert!(!has_out_of_session_1m_row(&in_session, DAY_START));
        assert!(!has_out_of_session_1m_row(&[], DAY_START));
    }

    /// H2: a NORMAL instrument (all 1m rows in-session) is NOT excluded —
    /// an out-of-grid STORED TF row still pages off_grid.
    #[test]
    fn test_in_session_1m_with_off_grid_stored_still_pages_off_grid() {
        let ones = vec![row(33_300, 100.0, 101.0, 99.0, 100.5, 10, 3)];
        assert!(
            !has_out_of_session_1m_row(&ones, DAY_START),
            "in-session 1m rows must not trip the always-on exclusion"
        );
        // A 09:16:00 "5m" stored row is off the 09:15-anchored grid —
        // still a paging finding (the exclusion never swallows off_grid
        // for normal instruments), carve-out flag irrelevant.
        let stored = vec![row(33_360, 100.0, 101.0, 99.0, 100.5, 10, 3)];
        let (findings, _) = compare_tf(TfIndex::M5, &ones, &stored, DAY_START, None);
        assert!(
            findings
                .iter()
                .any(|f| f.category == FindingCategory::OffGridTs),
            "{findings:?}"
        );
    }

    // -------------------------------------------------------------------
    // L8 — segment allowlist (second-order injection defense)
    // -------------------------------------------------------------------

    #[test]
    fn test_is_allowlisted_segment_exact_allowlist_and_poison() {
        // Exactly the 8 strings segment_code_to_str can produce.
        for seg in [
            "IDX_I",
            "NSE_EQ",
            "NSE_FNO",
            "NSE_CURRENCY",
            "BSE_EQ",
            "MCX_COMM",
            "BSE_CURRENCY",
            "BSE_FNO",
        ] {
            assert!(is_allowlisted_segment(seg), "{seg} must be allowlisted");
        }
        // The unknown-arm fallback string is deliberately NOT allowlisted.
        assert!(!is_allowlisted_segment("UNKNOWN"));
        // A poisoned DB value must be refused, never interpolated.
        assert!(!is_allowlisted_segment("x' OR '1'='1"));
        assert!(!is_allowlisted_segment("IDX_I'; DROP TABLE ticks; --"));
        assert!(!is_allowlisted_segment(""));
        assert!(!is_allowlisted_segment("nse_eq"), "case-sensitive");
    }

    // -------------------------------------------------------------------
    // SEC — response body cap classify arm
    // -------------------------------------------------------------------

    #[test]
    fn test_response_exceeds_cap_boundary() {
        assert!(!response_exceeds_cap(0));
        assert!(!response_exceeds_cap(TF_VERIFY_MAX_RESPONSE_BYTES));
        assert!(response_exceeds_cap(TF_VERIFY_MAX_RESPONSE_BYTES + 1));
        assert!(response_exceeds_cap(usize::MAX));
    }

    // -------------------------------------------------------------------
    // L7(a) — forced-run refusal decision
    // -------------------------------------------------------------------

    #[test]
    fn test_forced_run_refusal_variants() {
        // NOW + DATE for a PAST trading day (validated separately) →
        // never refused here, at ANY time of day.
        assert_eq!(forced_run_refusal(true, false, true, 10 * 3600), None);
        assert_eq!(forced_run_refusal(true, false, false, 10 * 3600), None);
        // NOW without DATE on a non-trading day → refused.
        assert!(forced_run_refusal(false, false, false, 10 * 3600).is_some());
        // NOW without DATE on a trading day BEFORE 15:40 → refused (the
        // day's candles are still unsealed).
        let before = forced_run_refusal(false, false, true, TF_VERIFY_TRIGGER_SECS_OF_DAY_IST - 1);
        assert!(before.is_some_and(|r| r.contains("unsealed")), "{before:?}");
        // Regression (24 Dec 2026 audit): it named 3:40 PM while refusing
        // until 3:45 PM. The time is a field of the log line, from the
        // constant.
        assert!(before.is_some_and(|r| !r.contains(" PM")), "{before:?}");
        // NOW without DATE AT/AFTER the 15:40 trigger on a trading day →
        // allowed (today is sealed).
        assert_eq!(
            forced_run_refusal(false, false, true, TF_VERIFY_TRIGGER_SECS_OF_DAY_IST),
            None
        );
        assert_eq!(forced_run_refusal(false, false, true, 17 * 3600), None);
    }

    /// L7-completion (refuter round 2): `NOW` + `DATE=today` on a trading
    /// day BEFORE the 15:40 trigger was a documented-refusal BYPASS (the
    /// date validator accepts `d <= today`; the old refusal short-circuited
    /// on any date override). It must now refuse exactly like bare `NOW`.
    #[test]
    fn test_forced_run_refusal_date_today_before_trigger_bypass_closed() {
        let refused = forced_run_refusal(
            true, // has_date_override
            true, // date_override_is_today
            true, // trading day
            TF_VERIFY_TRIGGER_SECS_OF_DAY_IST - 1,
        );
        assert!(
            refused.is_some_and(|r| r.contains("unsealed")),
            "DATE=today before the trigger must be refused: {refused:?}"
        );
    }

    /// L7-completion: `NOW` + `DATE=today` AT/AFTER the 15:40 trigger on a
    /// trading day stays ALLOWED (today is sealed — a same-day backfill).
    #[test]
    fn test_forced_run_refusal_date_today_after_trigger_allowed() {
        assert_eq!(
            forced_run_refusal(true, true, true, TF_VERIFY_TRIGGER_SECS_OF_DAY_IST),
            None
        );
        assert_eq!(forced_run_refusal(true, true, true, 17 * 3600), None);
        // A PAST date before the trigger remains unchanged (allowed).
        assert_eq!(
            forced_run_refusal(true, false, true, TF_VERIFY_TRIGGER_SECS_OF_DAY_IST - 1),
            None
        );
    }

    // -------------------------------------------------------------------
    // Structural ratchets (M3 / L5 / H2 / L8 wiring — source-order scans
    // over the PRODUCTION regions of this file; the extraction markers are
    // first-occurrence anchors, which always land in production code
    // because the tests sit at the end of the file)
    // -------------------------------------------------------------------

    const OWN_SRC: &str = include_str!("tf_consistency_boot.rs");

    fn run_tf_pass_body() -> &'static str {
        let start = OWN_SRC
            .find("async fn run_tf_pass")
            .expect("run_tf_pass must exist");
        let end = OWN_SRC
            .find("fn emit_pass_degrade_signal")
            .expect("emit_pass_degrade_signal must exist");
        assert!(start < end, "run_tf_pass must precede its degrade helper");
        &OWN_SRC[start..end]
    }

    /// M3: the cumulative-stats counters are emitted ONCE per pass — never
    /// inside the per-instrument loop (which double-counts quadratically).
    #[test]
    fn test_ratchet_pass_counters_emitted_once_outside_instrument_loop() {
        let body = run_tf_pass_body();
        let loop_start = body
            .find("for (idx, (sid, segment)) in instruments.iter()")
            .expect("per-instrument loop must exist");
        let post_loop = body
            .find("// M3:")
            .expect("the M3 once-per-pass emission block must exist");
        assert!(loop_start < post_loop);
        let loop_region = &body[loop_start..post_loop];
        // `tv_tf_verify_tail_unsealed_total` left this list on 2026-08-21:
        // the tail carve-out it counted only ever applied to the retired
        // feed's structurally-unsealed session tails.
        for counter in [
            "tv_tf_verify_buckets_compared_total",
            "tv_tf_verify_bucket_gap_total",
        ] {
            assert!(
                !loop_region.contains(counter),
                "{counter} must not be emitted inside the per-instrument loop"
            );
            assert_eq!(
                body.matches(counter).count(),
                1,
                "{counter} must be emitted exactly once per pass"
            );
        }
    }

    /// L5: the runs-verdict counter is never emitted from the per-pass
    /// path — only after the final flush feeds the classification.
    #[test]
    fn test_ratchet_runs_counter_emitted_after_final_flush() {
        assert!(
            !run_tf_pass_body().contains("tv_tf_verify_runs_total"),
            "runs verdict must not be emitted per pass (pre-flush)"
        );
        let flush_at = OWN_SRC
            .find("state.writer.flush()")
            .expect("final flush must exist");
        let runs_at = OWN_SRC
            .find(r#""tv_tf_verify_runs_total", "status" => dhan_status"#)
            .expect("post-flush runs emission must exist");
        assert!(
            flush_at < runs_at,
            "the runs verdict counters must be emitted AFTER the final flush"
        );
    }

    /// H2 + L8 wiring order inside the per-instrument sweep: the segment
    /// allowlist gate precedes ANY query build, the data-derived
    /// always-on exclusion precedes the Query-A truncation tripwire
    /// (refuter round 3 — a truncated always-on instrument must be
    /// EXCLUDED, never degraded), Query B, and all classification.
    #[test]
    fn test_ratchet_exclusion_gates_precede_queries_and_classification() {
        let body = run_tf_pass_body();
        let allowlist = body
            .find("is_allowlisted_segment(segment)")
            .expect("L8 allowlist gate must exist");
        let q_a = body.find("select_1m_sql(").expect("Query A must exist");
        let out_of_session = body
            .find("has_out_of_session_1m_row(&rows_1m")
            .expect("H2 data-derived exclusion must exist");
        let q_b = body
            .find("select_tf_union_sql(")
            .expect("Query B must exist");
        let classify = body
            .find("dedup_sorted_rows(")
            .expect("classification start must exist");
        assert!(allowlist < q_a, "L8: allowlist before any interpolation");
        assert!(out_of_session < q_b, "H2: exclusion before Query B");
        assert!(
            out_of_session < classify,
            "H2: exclusion before ANY classification (incl. off_grid)"
        );
        // Refuter round 3: within the per-instrument loop, the FIRST
        // "truncated" classification is the Query-A tripwire — it must sit
        // AFTER the data-derived exclusion, otherwise GIFT Nifty's ~1,260
        // 1m rows (> the 500 LIMIT) turn every FAST-arm boot into a
        // guaranteed daily Degraded page.
        let loop_start = body
            .find("for (idx, (sid, segment)) in instruments.iter()")
            .expect("per-instrument loop must exist");
        let loop_body = &body[loop_start..];
        let out_of_session_in_loop = loop_body
            .find("has_out_of_session_1m_row(&rows_1m")
            .expect("H2 exclusion must be inside the loop");
        // Final-refuter hardening: anchor the Query-A tripwire on its
        // literal `if truncated_1m` guard, NOT on the first generic
        // "truncated" classification — otherwise deleting the Query-A
        // tripwire would let this ratchet match the Query-B occurrence
        // and pass vacuously.
        let query_a_tripwire = loop_body
            .find("if truncated_1m")
            .expect("the Query-A truncation tripwire (`if truncated_1m`) must exist");
        assert!(
            out_of_session_in_loop < query_a_tripwire,
            "refuter round 3: the always-on exclusion must precede the \
             Query-A truncation tripwire (a truncated always-on \
             instrument is excluded, never degraded)"
        );
        // Belt-and-braces: BOTH in-loop truncation classifications
        // (Query A + Query B) must exist — a refactor deleting either
        // tripwire fails here instead of passing vacuously.
        let in_loop_truncated_count = loop_body
            .matches(r#"count_query_failure(&mut stats, "truncated")"#)
            .count();
        assert_eq!(
            in_loop_truncated_count, 2,
            "exactly two in-loop truncation tripwires expected (Query A \
             + Query B); found {in_loop_truncated_count}"
        );
    }

    /// Refuter round 3: a >cap always-on instrument (GIFT Nifty's ~21h
    /// day) parses truncated=true AND its returned prefix still carries
    /// out-of-session rows (ORDER BY ts ASC sorts pre-open rows first;
    /// the session window holds at most 375 rows < the cap) — so the
    /// exclusion decision fires and the instrument is skipped WITHOUT a
    /// truncation degrade or page.
    #[test]
    fn test_truncated_always_on_prefix_still_excluded_not_degraded() {
        // Simulate the truncated response of a >cap always-on day: the
        // first returned rows are pre-open (00:00 IST onward), exactly as
        // ORDER BY ts ASC delivers them. Cap 3 stands in for the 500 (the
        // 2026-07-18 LIMIT+1 probe fetches cap + 1 = 4 rows).
        let limit = 3;
        let body = format!(
            r#"{{"dataset":[
                [{a},1.0,1.0,1.0,1.0,0,1],
                [{b},1.0,1.0,1.0,1.0,0,1],
                [{c},1.0,1.0,1.0,1.0,0,1],
                [{d},1.0,1.0,1.0,1.0,0,1]
            ]}}"#,
            a = DAY_START,
            b = DAY_START + 60 * NANOS_PER_SEC,
            c = DAY_START + 33_300 * NANOS_PER_SEC,
            d = DAY_START + 33_360 * NANOS_PER_SEC,
        );
        let (rows, truncated) = parse_1m_dataset(&body, limit).expect("parse");
        assert!(
            truncated,
            "over-cap (cap+1-row) response must flag the tripwire"
        );
        assert!(
            has_out_of_session_1m_row(&rows, DAY_START),
            "the truncated prefix must still expose the out-of-session \
             rows, so the exclusion (NOT a degrade) decides the instrument"
        );
        // The real-limit arithmetic backing the reasoning: a truncated
        // (> cap-row) response cannot be all in-session (375 max).
        assert!(TF_VERIFY_1M_ROW_LIMIT > 375);
    }

    /// 2026-10-06 (plan item 51a): the PASS-day marker write's result is
    /// matched, and a failure (or an unsynced folder) logs a coded warn. No
    /// behaviour change: a restart may re-send today's card.
    #[test]
    fn test_pass_marker_write_failure_is_logged_coded() {
        let prod = OWN_SRC.split("#[cfg(test)]").next().unwrap_or("");
        let at = prod
            .find("match crate::daily_task_marker::try_write_daily_marker(")
            .expect("the PASS marker write must be matched, not dropped");
        let arm = &prod[at..];
        let arm = &arm[..arm.find("Ok(Ok(None))").unwrap_or(arm.len())];
        assert!(arm.contains("TF_CONSISTENCY_MARKER_TASK"));
        assert!(arm.contains("MarkerDurability::RenamedNotDirSynced"));
        assert!(arm.contains("Err(err)"));
        assert_eq!(
            arm.matches("code = ErrorCode::TfVerify02RunDegraded.code_str()")
                .count(),
            2,
            "both failure arms must be coded"
        );
        assert_eq!(
            arm.matches("source = \"tf_marker_write_failed\"").count(),
            2
        );
        assert!(
            !prod.contains("daily_task_marker::write_daily_marker("),
            "the unit-returning writer must not come back"
        );
    }

    #[test]
    fn test_decide_mcx_tf_verify_plan_skips_weekend_full_day_budget_saturday() {
        use tickvault_common::config::{MuhuratTradingEntry, TradingConfig};
        use tickvault_common::special_days::{
            SpecialDayEntry, SpecialDayKind, SpecialSessionsConfig,
        };

        let regular_fri = NaiveDate::from_ymd_opt(2026, 1, 30).expect("fri");
        let budget_sat = NaiveDate::from_ymd_opt(2026, 1, 31).expect("sat");
        let regular_sun = NaiveDate::from_ymd_opt(2026, 2, 1).expect("sun");

        let trading = TradingConfig {
            market_open_time: "09:15:00".to_owned(),
            market_close_time: "15:30:00".to_owned(),
            order_cutoff_time: "15:29:00".to_owned(),
            data_collection_start: "09:00:00".to_owned(),
            data_collection_end: "16:00:00".to_owned(),
            timezone: "Asia/Kolkata".to_owned(),
            max_orders_per_second: 10,
            nse_holidays: Vec::new(),
            muhurat_trading_dates: vec![MuhuratTradingEntry {
                date: budget_sat.to_string(),
                name: "Union Budget Saturday".to_owned(),
                session_start_ist: "09:15".to_owned(),
                session_end_ist: "15:30".to_owned(),
            }],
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
            .expect("calendar")
            .with_special_days(&special)
            .expect("special sessions");

        assert!(cal.is_trading_day(budget_sat));
        assert!(!cal.is_muhurat_trading_day(budget_sat));

        // Daytime on Budget Saturday schedules NO Pass-2 MCX step.
        assert!(decide_mcx_tf_verify_plan(budget_sat, 10 * 3600, &cal).is_empty());
        // 00:10 IST on Budget Saturday catches up Friday's winter Pass 2 ONLY (never Saturday!).
        assert_eq!(
            decide_mcx_tf_verify_plan(budget_sat, 10 * 60, &cal),
            vec![McxTfVerifyStep {
                target_date: regular_fri,
                sleep_secs: 0,
                is_catch_up: true,
            }]
        );
        // 00:10 IST on Sunday after Budget Saturday schedules NOTHING.
        assert!(decide_mcx_tf_verify_plan(regular_sun, 10 * 60, &cal).is_empty());
    }
}
