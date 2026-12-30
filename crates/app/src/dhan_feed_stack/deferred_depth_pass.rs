//! The after-close deferred-depth pass (plan item 45a, 2026-09-29).
//!
//! # What it does
//!
//! When the database falls behind or the disk runs short, the ingest shed
//! stops writing order-book rows. The frame itself is already in the
//! capture-at-receipt WAL, and `wal_deferred_depth` records which ~4.6-minute
//! bucket it came from so the prunes keep that segment. This pass writes those
//! rows back: after the close, it re-reads ONLY the marked buckets' frames and
//! writes ONLY the depth the shed skipped — the five inline levels of a Full
//! packet for an inline mark, the dedicated depth-20/200 frame for a dedicated
//! mark. Ticks and candles are never touched: they were written live.
//!
//! Operator, 2026-09-29: "neevr ever anythign shodul be fucking missed dude
//! okay?" MEASURED the same morning: 5,792,427 inline-depth packets shed by
//! 10:08 IST, each one lost for good two to three days later before this pass
//! and the prune protection existed.
//!
//! # Why it runs where it runs
//!
//! * **After the close, not at the next boot.** The morning boot replay is what
//!   flooded QuestDB on 2026-09-29. It runs from 15:45 IST, the quietest time
//!   the box has, and since 2026-10-21 (operator Quote 31) it keeps running
//!   through the night, up to 07:15 IST, until every mark is written back;
//!   the drain hold (`crate::drain_hold`) keeps the box up until then.
//! * **On its own thread with its own depth writer.** The live drain's writer
//!   mixes rows into shared ILP batches; a failed batch marks its whole
//!   sequence range unapplied, and an hours-old row beside a live one would
//!   span dozens of buckets. A separate synchronous writer keeps every batch to
//!   one bucket and gives this pass a direct acknowledgement.
//! * **Paced.** It pauses while any QuestDB table's WAL apply lag is growing
//!   and while the applied watermark distrusts the sink, and (Quote 31) while
//!   QuestDB's apply backlog is above [`AFTER_CLOSE_APPLY_LAG_CEILING`]. It
//!   stops starting new work at 07:15 IST the next morning,
//!   and it stops early when free disk on the WAL volume falls below
//!   [`after_close_floor_bytes`] (the 5% pinned-delete line plus one partition
//!   rewrite plus 2 GiB, at least [`AFTER_CLOSE_DISK_FLOOR_MIN_FREE_BYTES`]),
//!   after first asking for a reclaim (only above the pinned line) and
//!   waiting, before its first bucket, up to
//!   [`AFTER_CLOSE_FLOOR_RECLAIM_WAIT_POLLS`] pauses for it (PR DP-4/DP-7).
//!
//! # Why the ingest shed does not pause it (fixed 2026-10-13)
//!
//! Until 2026-10-13 the pass also paused while the ingest shed refused the
//! kind it would write. MEASURED on 2026-10-12: the disk shed turned on at
//! 09:52 IST and never turned off (inline depth restores only above 28% free),
//! 51.4M inline-depth packets were shed, and the pass waited from 15:55 to
//! 17:15 and wrote nothing (`rows=0`, `cleared=0`, `stop=Deadline`). The shed
//! frames stay pinned in the WAL until this pass writes them back, so the disk
//! the shed was waiting for could only be freed by the pass that waited for
//! it, and below 5% free the byte prune deletes the pinned segments as a loss.
//!
//! After the close the shed gates nothing live (the pass starts after the
//! capture window ends, asserted below). Its two inputs are covered directly:
//! the apply-lag half is the same `wal_apply_lag_growing` signal this pass
//! already pauses on, and the disk half is replaced by a measured floor that
//! STOPS the pass (finished buckets are still settled and released) well
//! above the 5% point where pinned segments start being deleted.
//!
//! # When a mark is cleared
//!
//! Only after every row of the bucket was flushed without error AND a settle
//! period (one WAL-suspension poll) shows QuestDB applying, not lagging: a
//! lagging or suspended table acknowledges rows it has not applied. Anything
//! short of that keeps the mark for the next day's pass; a rewrite is
//! idempotent because `market_depth`'s DEDUP key carries `capture_seq`, and the
//! packet walk here numbers packets exactly as the live drain does.
//!
//! # Which table (ITEM 57a, 2026-10-13)
//!
//! With array rows on, the pass writes ONLY `market_depth_book`, every frame,
//! whatever its receipt time: its ingest is book-only
//! ([`DepthIngest::new_book_only`]) and opens no `market_depth` writer. Until
//! 2026-10-13 a frame received before the array-row switch went to
//! `market_depth`, and measured on 13 Oct those rewrites added about 9,842
//! transactions to that table's WAL backlog between 15:53 and 19:00, the
//! backlog whose apply holds the disk busy the next session. `market_depth_book`
//! carries `capture_seq` in its DEDUP key too, so a rewrite stays idempotent.
//! With array rows off (no start instant) the pass writes `market_depth` as
//! before.
//!
//! # Honest limits
//!
//! * A bucket from before the array-row switch is rewritten in full into
//!   `market_depth_book`; packets the live drain had already written to
//!   `market_depth` in that bucket then exist in both tables, and the packets
//!   that were shed exist only in `market_depth_book`, so a query of
//!   `market_depth` alone for that bucket still misses them. No loss; those
//!   rows are counted (rows SENT, so a bucket carried after a failed write is
//!   counted again) on
//!   `tv_wal_deferred_depth_rows_total{outcome="pre_switch_to_book"}`.
//!
//! * A bucket still overlapping the segment the writer holds open is carried.
//!   Segments rotate by size, so the session's last bucket usually is; since
//!   2026-10-21 each round first asks the writer to seal that segment in a
//!   lull (`wal_idle_seal::request_idle_seal`), so it is carried one round,
//!   not one day. A frame arriving in every 200 ms poll would keep it open.
//! * A frame recorded without a receipt time (a pre-TVW3 record) cannot be
//!   rewritten onto the row the live drain wrote, so it is counted and left.
//! * A segment damaged mid-file loses what follows the damage; that is counted
//!   and coded, and the mark is cleared because nothing more can be read.
//! * If the rescue of a failed batch ALSO fails, the depth writer marks that
//!   batch's range unapplied as it always does, and the next boot re-folds one
//!   bucket in full. Bounded to one bucket by flushing at every bucket edge.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::time::Duration;

use tickvault_common::error_code::ErrorCode;
use tickvault_core::parser::ParsedFrame;
use tickvault_core::parser::depth::DepthFeedKind;
use tickvault_core::parser::dispatcher::{dispatch_frame_uncounted, main_feed_packet_len};
use tickvault_core::websocket::pool_budget::DhanEndpointType;
use tickvault_core::websocket::pool_supervisor::CapturedFrame;
use tickvault_storage::copy_decisions::{CopyVerdict, DayDecisions};
use tickvault_storage::wal_applied_watermark::reorder_reach_lo;
use tickvault_storage::wal_deferred_depth::{
    DEFERRED_BUCKET_SHIFT, DeferredDepth, SHED_DEPTH_ALL, ShedDepth,
};
use tickvault_storage::ws_frame_spill::{
    ReplayedFrame, WAL_RECEIPT_UNKNOWN_NANOS, WalEndpoint, deferred_segment_spans,
    packet_capture_seq, read_segment_frames_matching, segments_for_bucket,
};
use tracing::{error, info, warn};

use super::{
    DepthIngest, DrainCounters, append_inline_depth, drain_depth_frame, unknown_packet_skip,
};

/// 15:50 IST — the pass may start (five minutes after the 15:45 capture end; Wave-19A).
pub const AFTER_CLOSE_DEPTH_START_SECS_IST: u64 = 15 * 3_600 + 50 * 60;
/// 07:15 IST the NEXT morning — the pass stops starting new work. The window
/// wraps midnight: `[15:45, 24:00) ∪ [00:00, 07:15)`. Operator Quote 31
/// (2026-10-21): the day's write-back finishes the same day, so the box stays
/// up until it is done; until then this stopped at 17:15 for a 17:30 stop and
/// a multi-day backlog arrived in one evening (3,067,442,594 rows on 20 Oct).
pub const AFTER_CLOSE_DEPTH_STOP_SECS_IST: u64 = 7 * 3_600 + 15 * 60;
/// 07:30 IST — the latest a drain hold can keep the box up (the 07:35 curfew
/// check stops it, and the 08:30 start boots it fresh). Stated here only to
/// prove the window ends in time; the stop itself is the Lambdas'.
const BOX_HOLD_CEILING_SECS_IST: u64 = 7 * 3_600 + 30 * 60;
/// Sleep while paused.
pub const AFTER_CLOSE_PAUSE_SECS: u64 = 10;
/// [`AFTER_CLOSE_PAUSE_SECS`] as a `Duration`.
pub const AFTER_CLOSE_PAUSE: Duration = Duration::from_secs(AFTER_CLOSE_PAUSE_SECS);
/// Wait after the last flush before trusting the acks: one WAL-suspension
/// poll (60 s, `wal_suspension_watcher::WAL_SUSPENSION_POLL_INTERVAL_SECS`)
/// plus five seconds.
pub const AFTER_CLOSE_SETTLE_SECS: u64 = 65;
/// [`AFTER_CLOSE_SETTLE_SECS`] as a `Duration`.
pub const AFTER_CLOSE_SETTLE: Duration = Duration::from_secs(AFTER_CLOSE_SETTLE_SECS);
/// Cancel-check granularity during [`AFTER_CLOSE_SETTLE`] and [`AFTER_CLOSE_PAUSE`]:
/// shutdown exits within one second instead of blocking for the full settle or pause window.
const AFTER_CLOSE_SETTLE_SLICE: Duration = Duration::from_secs(1); // APPROVED: named constant
/// Supervisor sleep slice so cancellation wakes the after-close supervisor
/// within one second instead of waiting up to 60 s (Wave-33 H4).
const AFTER_CLOSE_SUPERVISOR_CANCEL_SLICE_SECS: u64 = 1;
const AFTER_CLOSE_SUPERVISOR_CANCEL_SLICE: Duration =
    Duration::from_secs(AFTER_CLOSE_SUPERVISOR_CANCEL_SLICE_SECS);
/// Max supervisor poll interval while waiting for the after-close window.
const AFTER_CLOSE_SUPERVISOR_POLL_MAX_SECS: u64 = 60;
/// Bounded wait to join the `tv-deferred-depth` OS worker thread on shutdown
/// rather than detaching it (Wave-33 H4).
pub const DEFERRED_DEPTH_THREAD_JOIN_TIMEOUT_SECS: u64 = 5;
const DEFERRED_DEPTH_THREAD_JOIN_TIMEOUT: Duration =
    Duration::from_secs(DEFERRED_DEPTH_THREAD_JOIN_TIMEOUT_SECS);
/// Non-blocking poll interval while awaiting `JoinHandle::is_finished()`.
const DEFERRED_DEPTH_THREAD_JOIN_POLL_MS: u64 = 25;
const DEFERRED_DEPTH_THREAD_JOIN_POLL: Duration =
    Duration::from_millis(DEFERRED_DEPTH_THREAD_JOIN_POLL_MS);
/// Coarse safety fallback poll interval inside [`wait_until_cancelled`] when
/// `cancel` or `SOCKET_STOP` is flipped without calling [`notify_deferred_depth_shutdown`].
const DEFERRED_DEPTH_CANCEL_SAFETY_POLL_SECS: u64 = 1;
const DEFERRED_DEPTH_CANCEL_SAFETY_POLL: Duration =
    Duration::from_secs(DEFERRED_DEPTH_CANCEL_SAFETY_POLL_SECS);
/// Grace buffer after a Muhurat evening session closes before deferred-depth
/// write-back starts (5 minutes, matching the regular 15:40 → 15:45 gap).
pub const MUHURAT_AFTER_CLOSE_GRACE_SECS: u64 = 5 * 60;
/// The pass pauses while QuestDB's largest WAL apply lag (transactions) is
/// above this, or unknown. MEASURED 2026-10-21: a live session reads 12–350
/// once caught up; on 20 Oct the pass, pausing only on a GROWING lag, drove
/// it from 0 to 6,758 and the box stopped with ~6,000 unapplied, which the
/// next morning's boot then applied on top of the open (Quote 31). The value
/// is chosen above the live range so a quiet evening never pauses; it is not
/// a measured optimum.
pub const AFTER_CLOSE_APPLY_LAG_CEILING: u64 = 500;

/// Whether `secs_ist` is inside the wrapping after-close window. O(1).
#[must_use]
pub const fn in_after_close_window(secs_ist: u64) -> bool {
    secs_ist >= AFTER_CLOSE_DEPTH_START_SECS_IST || secs_ist < AFTER_CLOSE_DEPTH_STOP_SECS_IST
}

/// Pure Muhurat-aware after-close window predicate (Wave-33 H1):
/// - `muhurat_day = None`: regular day, identical to [`in_after_close_window`].
/// - `muhurat_day = Some(Some((_start, end)))`: Muhurat day with published
///   evening times — defers evening write-back until
///   `max(AFTER_CLOSE_DEPTH_START_SECS_IST, end + MUHURAT_AFTER_CLOSE_GRACE_SECS)`
///   so deferred depth NEVER runs during live Muhurat capture while keeping the
///   pre-07:15 overnight tail intact.
/// - `muhurat_day = Some(None)`: Muhurat day without published times — blocks
///   evening write-back fail-safe while keeping the pre-07:15 overnight tail.
#[must_use]
pub const fn in_after_close_window_for_muhurat(
    secs_ist: u64,
    muhurat_day: Option<Option<(u32, u32)>>,
) -> bool {
    if secs_ist < AFTER_CLOSE_DEPTH_STOP_SECS_IST {
        return true;
    }
    match muhurat_day {
        None => secs_ist >= AFTER_CLOSE_DEPTH_START_SECS_IST,
        Some(Some((_start, end))) => {
            let start_after = (end as u64).saturating_add(MUHURAT_AFTER_CLOSE_GRACE_SECS);
            let effective_start = if start_after > AFTER_CLOSE_DEPTH_START_SECS_IST {
                start_after
            } else {
                AFTER_CLOSE_DEPTH_START_SECS_IST
            };
            secs_ist >= effective_start
        }
        Some(None) => false,
    }
}

/// Calendar-aware after-close window check (Wave-33 H1): never returns `true`
/// during a live Muhurat evening session on `date_ist`. Pure, O(1).
#[must_use]
pub fn in_after_close_window_on(
    calendar: Option<&tickvault_common::trading_calendar::TradingCalendar>,
    date_ist: chrono::NaiveDate,
    secs_ist: u64,
) -> bool {
    let muhurat = calendar.and_then(|c| {
        if c.is_muhurat_trading_day(date_ist) {
            Some(c.muhurat_session_secs(date_ist))
        } else {
            None
        }
    });
    in_after_close_window_for_muhurat(secs_ist, muhurat)
}

/// Seconds until the after-close window opens on a day with optional Muhurat
/// schedule (`0` when already inside the window). Pure, O(1).
#[must_use]
pub const fn secs_until_window_for_muhurat(
    secs_ist: u64,
    muhurat_day: Option<Option<(u32, u32)>>,
) -> u64 {
    if in_after_close_window_for_muhurat(secs_ist, muhurat_day) {
        return 0;
    }
    match muhurat_day {
        None => AFTER_CLOSE_DEPTH_START_SECS_IST.saturating_sub(secs_ist),
        Some(Some((_start, end))) => {
            let start_after = (end as u64).saturating_add(MUHURAT_AFTER_CLOSE_GRACE_SECS);
            let effective_start = if start_after > AFTER_CLOSE_DEPTH_START_SECS_IST {
                start_after
            } else {
                AFTER_CLOSE_DEPTH_START_SECS_IST
            };
            if effective_start < 86_400 {
                effective_start.saturating_sub(secs_ist)
            } else {
                86_400_u64.saturating_sub(secs_ist)
            }
        }
        Some(None) => 86_400_u64.saturating_sub(secs_ist),
    }
}

fn installed_muhurat_day(date_ist: chrono::NaiveDate) -> Option<Option<(u32, u32)>> {
    if tickvault_common::market_hours::installed_calendar_says_muhurat(date_ist) == Some(true) {
        Some(tickvault_common::market_hours::installed_muhurat_session_secs(date_ist))
    } else {
        None
    }
}

fn now_ist_date_and_secs() -> (chrono::NaiveDate, u64) {
    let now_utc = chrono::Utc::now().timestamp();
    let date = crate::clock_offset_page::ist_date_of_unix_secs(now_utc);
    let secs = u64::from(tickvault_storage::fresh_start_reset::ist_secs_of_day(
        now_utc,
    ));
    (date, secs)
}

/// Calendar- and MCX-Choice-B-aware after-close window check against the
/// process-wide installed trading calendar (Wave 47 RT3-H2). Never returns
/// `true` at `15:50 IST` during live MCX capture (`[09:00, 23:34)` summer /
/// `[09:00, 23:59)` winter IST) or during a live Muhurat session. O(1).
#[must_use]
pub fn in_after_close_window_installed(date_ist: chrono::NaiveDate, secs_ist: u64) -> bool {
    let secs_u32 = u32::try_from(secs_ist).unwrap_or(u32::MAX);
    in_after_close_window_for_mcx(date_ist, secs_u32)
        && in_after_close_window_for_muhurat(secs_ist, installed_muhurat_day(date_ist))
}

/// Calendar- and MCX-Choice-B-aware seconds-until-window against the
/// process-wide installed trading calendar (Wave 47 RT3-H2). O(1).
#[must_use]
pub fn secs_until_window_installed(date_ist: chrono::NaiveDate, secs_ist: u64) -> u64 {
    secs_until_window_for_mcx(date_ist, secs_ist, installed_muhurat_day(date_ist))
}

/// Evening start second for deferred depth write-back on `date_ist`: waits
/// until `mcx_persist_end_secs_of_day_ist(date_ist)` (and any Muhurat evening
/// end) on weekday trading days without a replacing `own_session` (including
/// dual-session open weekday Muhurats), while weekend `FullDay` (e.g. Union
/// Budget Saturday), shortened `own_session`, and non-trading days use
/// `AFTER_CLOSE_DEPTH_START_SECS_IST` (`15:50`). Pure, O(1).
fn mcx_after_close_start_secs(date_ist: chrono::NaiveDate) -> u32 {
    use tickvault_common::market_hours as mh;
    let fallback = u32::try_from(AFTER_CLOSE_DEPTH_START_SECS_IST).unwrap_or(57_000);
    if !mh::mcx_subscription_enabled() {
        return fallback;
    }
    let mcx_end = tickvault_common::session_window::mcx_persist_end_secs_of_day_ist(date_ist);
    match mh::installed_calendar_session_day(date_ist) {
        Some(info) => {
            let has_own_session = u32::try_from(date_ist.to_epoch_days())
                .ok()
                .and_then(mh::own_session_on_ist_day)
                .is_some();
            if info.trading && !mh::is_weekend_date(date_ist) && !has_own_session {
                mcx_end.max(info.muhurat_end_secs.unwrap_or(0))
            } else {
                fallback
            }
        }
        None if !mh::is_weekend_date(date_ist) => mcx_end,
        None => fallback,
    }
}

/// MCX Choice B aware after-close window predicate (Wave 47, Quote 71 +
/// Wave 48 H1): never runs during live MCX evening capture on regular trading
/// days (including dual-session open weekday Muhurats, `[09:00, 23:34)` summer /
/// `[09:00, 23:59)` winter IST), falls back to
/// `AFTER_CLOSE_DEPTH_START_SECS_IST` on non-trading / Muhurat-only / weekend
/// `FullDay` sessions so they do not sleep until `23:59`, and runs continuously
/// across midnight through the `00:35 D+1` stop and drain-hold up to `07:15
/// IST` (`AFTER_CLOSE_DEPTH_STOP_SECS_IST`). Pure over installed calendar, O(1).
#[must_use]
pub fn in_after_close_window_for_mcx(date_ist: chrono::NaiveDate, secs_ist: u32) -> bool {
    let stop_morning = u32::try_from(AFTER_CLOSE_DEPTH_STOP_SECS_IST).unwrap_or(26_100);
    if secs_ist < stop_morning {
        let day = tickvault_common::session_window::archive_session_day(date_ist, secs_ist);
        let ssecs =
            tickvault_common::session_window::session_secs_since_trading_day_midnight(secs_ist);
        let mcx_end = tickvault_common::market_hours::effective_session_persist_end_secs_ist(day);
        let window_end = tickvault_common::constants::SECONDS_PER_DAY.saturating_add(stop_morning);
        return ssecs >= mcx_end && ssecs < window_end;
    }
    secs_ist >= mcx_after_close_start_secs(date_ist)
}

/// MCX Choice B + Muhurat-aware seconds until the after-close window opens on
/// `date_ist` (`0` when already inside the overnight `[00:00, 07:15)` tail or
/// past both `mcx_persist_end_secs_of_day_ist(date_ist)` on weekday MCX
/// evening days — including dual-session open weekday Muhurats — and any
/// Muhurat evening session; non-trading / Muhurat-only / weekend `FullDay`
/// sessions use `AFTER_CLOSE_DEPTH_START_SECS_IST` rather than waiting for MCX
/// `23:59`). Pure over installed calendar, O(1).
#[must_use]
pub fn secs_until_window_for_mcx(
    date_ist: chrono::NaiveDate,
    secs_ist: u64,
    muhurat_day: Option<Option<(u32, u32)>>,
) -> u64 {
    if secs_ist < AFTER_CLOSE_DEPTH_STOP_SECS_IST {
        return 0;
    }
    let base_start =
        u64::from(mcx_after_close_start_secs(date_ist)).max(AFTER_CLOSE_DEPTH_START_SECS_IST);
    let effective_start = match muhurat_day {
        None => base_start,
        Some(Some((_start, end))) => {
            let muhurat_start = u64::from(end).saturating_add(MUHURAT_AFTER_CLOSE_GRACE_SECS);
            base_start.max(muhurat_start)
        }
        // Unscheduled Muhurat day: block evening write-back fail-safe until midnight.
        Some(None) => 86_400,
    };
    if effective_start < 86_400 {
        effective_start.saturating_sub(secs_ist)
    } else {
        86_400_u64.saturating_sub(secs_ist)
    }
}

// The settle must fit between the stop and the hold ceiling.
const _: () = assert!(
    AFTER_CLOSE_DEPTH_STOP_SECS_IST + AFTER_CLOSE_SETTLE.as_secs() < BOX_HOLD_CEILING_SECS_IST
);
const _: () = assert!(AFTER_CLOSE_DEPTH_STOP_SECS_IST < AFTER_CLOSE_DEPTH_START_SECS_IST);
// The pass never runs while live capture writes depth, which is why the
// ingest shed no longer pauses it: after the capture end the shed gates
// nothing live. Moving either constant so the two overlap fails the build.
const _: () = assert!(
    AFTER_CLOSE_DEPTH_START_SECS_IST
        >= tickvault_common::constants::TICK_PERSIST_END_SECS_OF_DAY_IST as u64
);
const _: () = assert!(
    BOX_HOLD_CEILING_SECS_IST
        <= tickvault_common::constants::TICK_PERSIST_START_SECS_OF_DAY_IST as u64
);
// Wave 47 Choice B: the overnight window extends well past 00:35 D+1 (88,500 s)
// up to 07:15 D+1 (112,500 s), never halting at 16:30 IST.
const _: () = assert!(
    (tickvault_common::constants::SCHEDULED_DAILY_STOP_SESSION_SECS_IST as u64)
        < (tickvault_common::constants::SECONDS_PER_DAY as u64) + AFTER_CLOSE_DEPTH_STOP_SECS_IST
);

/// Bytes one late commit's `market_depth` HOUR-partition rewrite can need on
/// top of the data already there (PR DP review M5): measured ~7 GiB an hour
/// with level rows on 2026-11-06. QuestDB writes the new partition version
/// before it frees the old one.
pub const AFTER_CLOSE_PARTITION_REWRITE_ESTIMATE_BYTES: u64 = 7 * 1024 * 1024 * 1024;

/// Headroom above the pinned-delete line plus one rewrite (PR DP review M5):
/// two WAL segments (128 MiB each) and a 16 MiB late batch, many times over.
pub const AFTER_CLOSE_FLOOR_HEADROOM_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// The smallest floor in free bytes, whatever the volume size (PR DP review
/// M5): at least one rewrite plus headroom on any disk.
pub const AFTER_CLOSE_DISK_FLOOR_MIN_FREE_BYTES: u64 = 10 * 1024 * 1024 * 1024;

const _: () = assert!(
    AFTER_CLOSE_DISK_FLOOR_MIN_FREE_BYTES
        >= AFTER_CLOSE_PARTITION_REWRITE_ESTIMATE_BYTES + AFTER_CLOSE_FLOOR_HEADROOM_BYTES
);

/// Free bytes on the WAL volume below which the pass stops writing, for a
/// volume of `total_bytes`. Pure, O(1).
///
/// ⚠ CHANGED 2026-11-06 (PR DP-7, then the PR DP review M5). This was the
/// ingest shed's all-depth threshold (8%, 12.9 GB on the 150 GB root, where
/// the disk sat all night on 5 Nov: 795 early stops 15:45 to 05:35). DP-7
/// moved it to one point above `ws_frame_spill::WAL_PINNED_DISK_FLOOR_FREE_FRACTION`
/// (5%, where the byte prune deletes pinned segments as a counted loss),
/// 6% or 9 GB; the review showed one partition rewrite (~7 GiB) from there
/// crosses the 5% line, so the rewrite itself could push the box into
/// deleting the very segments this pass reads. The floor is now
/// `max(5% line + one hour-partition rewrite + 2 GiB, 10 GiB)`: about
/// 16 GiB (11%) on the 150 GB root, below the inline shed threshold (15%).
/// Honest consequence: 12.9 GB free on that box is BELOW this floor; the
/// pass asks for a reclaim and waits before its first bucket,
/// and the pressure loop reclaims back to back after 15:40 (review M3).
#[must_use]
pub fn after_close_floor_bytes(total_bytes: u64) -> u64 {
    // A few bytes either way cannot matter against a GiB-sized floor.
    // APPROVED: ratio of a byte count, rounded down
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    let pinned_line = (total_bytes as f64
        * tickvault_storage::ws_frame_spill::WAL_PINNED_DISK_FLOOR_FREE_FRACTION)
        as u64;
    pinned_line
        .saturating_add(AFTER_CLOSE_PARTITION_REWRITE_ESTIMATE_BYTES)
        .saturating_add(AFTER_CLOSE_FLOOR_HEADROOM_BYTES)
        .max(AFTER_CLOSE_DISK_FLOOR_MIN_FREE_BYTES)
}

/// Whether the pass may wake the reclaim sweep at this free fraction (PR DP
/// review M5): only above the pinned-delete line, where the byte prune takes
/// ordinary (uploaded, unpinned) segments. At or below it the prune deletes
/// PINNED segments, the very deferred-depth frames this pass reads, so the
/// pass never asks for that; the pressure loop and the WAL's own floor still
/// act there. Unmeasured reads as not safe. O(1).
#[must_use]
pub fn space_request_safe(free_fraction: Option<f64>) -> bool {
    free_fraction.is_some_and(|f| {
        f.is_finite() && f > tickvault_storage::ws_frame_spill::WAL_PINNED_DISK_FLOOR_FREE_FRACTION
    })
}

/// How many [`AFTER_CLOSE_PAUSE`] polls the pass waits, after asking for a
/// reclaim, for the disk to come back above its floor before it stops (PR
/// DP-4/DP-7): 18 × 10 s = 3 minutes. The reclaim sweep runs at most once a
/// minute (`reclaim_signal::RECLAIM_MIN_INTERVAL_SECS`), so this covers at
/// least two sweeps.
pub const AFTER_CLOSE_FLOOR_RECLAIM_WAIT_POLLS: u32 = 18;

/// The widest bucket range one segment may cover before the overflow sweep
/// stops trusting it (a segment normally spans one or two buckets).
const OVERFLOW_SPAN_MAX_BUCKETS: u64 = 8;

/// How long a bucket next to an unreadable segment is carried before it is
/// released as lost.
const UNCERTAIN_CARRY_MAX_DAYS: u64 = 3;

/// Age in whole days of bucket `id`, from the capture sequence it encodes
/// (nanoseconds since the epoch with low bits reserved). A bucket from the
/// future reads as age 0.
fn bucket_age_days(id: u64) -> u64 {
    let start_nanos = id.checked_shl(DEFERRED_BUCKET_SHIFT).unwrap_or(u64::MAX);
    let now_nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX));
    now_nanos.saturating_sub(start_nanos) / (86_400 * 1_000_000_000)
}

/// Counter: rows this pass wrote back (`written`), rows it refused
/// (`refused`), and, of the written ones, rows from frames received before
/// the array-row switch that went to `market_depth_book` (`pre_switch_to_book`,
/// ITEM 57a).
pub const DEFERRED_DEPTH_ROWS_COUNTER: &str = "tv_wal_deferred_depth_rows_total";
/// Counter: per-bucket outcomes of the pass.
pub const DEFERRED_DEPTH_PASS_COUNTER: &str = "tv_wal_deferred_depth_pass_total";

/// Why the pass stopped early.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassStop {
    /// Outside the window, in the afternoon (before 15:45 IST) — nothing is
    /// started.
    BeforeWindow,
    /// Outside the window, in the morning (07:15 IST reached).
    Deadline,
    /// The lane is shutting down.
    Cancelled,
    /// Free disk on the WAL volume fell below
    /// [`after_close_floor_bytes`], or could not be measured.
    DiskFloor,
}

/// What the pass should do next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassStep {
    Run,
    Pause,
    Stop(PassStop),
}

/// The pass's pacing rule. Pure and O(1).
///
/// Cancellation and the window win over everything. Inside the window a disk
/// below the floor (`disk_low`) STOPS the pass: nothing the pass does frees
/// disk before it finishes, so waiting would only run out the window, while
/// stopping lets the buckets already written be settled and released. The
/// pass pauses while QuestDB is falling behind (`lag_growing_tables > 0`),
/// while its apply backlog is above [`AFTER_CLOSE_APPLY_LAG_CEILING`] or
/// unknown (`apply_lag`, Quote 31), or while the applied watermark distrusts
/// the sink.
///
/// The ingest shed is deliberately NOT an input (2026-10-13, see the module
/// header): after the close it gates nothing live, its apply-lag half is
/// `lag_growing_tables`, and its disk half is `disk_low`. Pausing on it
/// deadlocked the pass against the disk only the pass can free.
#[must_use]
pub const fn after_close_step(
    secs_ist: u64,
    lag_growing_tables: u32,
    apply_lag: Option<u64>,
    sink_suspect: bool,
    disk_low: bool,
    cancelled: bool,
) -> PassStep {
    if cancelled {
        return PassStep::Stop(PassStop::Cancelled);
    }
    if !in_after_close_window(secs_ist) {
        // Out of the window: the morning half means the pass ran out of
        // night, the afternoon half that it was started too early.
        return if secs_ist < 12 * 3_600 {
            PassStep::Stop(PassStop::Deadline)
        } else {
            PassStep::Stop(PassStop::BeforeWindow)
        };
    }
    if disk_low {
        return PassStep::Stop(PassStop::DiskFloor);
    }
    let lag_high = match apply_lag {
        Some(lag) => lag > AFTER_CLOSE_APPLY_LAG_CEILING,
        None => true,
    };
    if lag_growing_tables > 0 || lag_high || sink_suspect {
        return PassStep::Pause;
    }
    PassStep::Run
}

/// Whether the measured free space is below the pass's disk floor
/// ([`after_close_floor_bytes`] of the volume, whose total is read from the
/// free bytes over the free fraction). An unmeasured disk (`None`, a failed
/// `statvfs`, a zero or nonsense fraction) reads as below it: adding rows to
/// a volume nobody can measure is the direction that loses data, and
/// stopping costs only a carry to the next evening. O(1).
fn disk_below_pass_floor(free_fraction: Option<f64>, free_bytes: Option<u64>) -> bool {
    match (free_fraction, free_bytes) {
        // At or below the pinned-delete line the free bytes are already under
        // it, so under the floor (decided on the fraction, which a saturated
        // total could not distort).
        (Some(f), Some(_))
            if f.is_finite()
                && f <= tickvault_storage::ws_frame_spill::WAL_PINNED_DISK_FLOOR_FREE_FRACTION =>
        {
            true
        }
        (Some(f), Some(b)) if f.is_finite() && f > 0.0 && f <= 1.0 => {
            // Rounding is far below the GiB-sized floor.
            // APPROVED: total bytes from the measured ratio
            #[allow(
                clippy::cast_precision_loss,
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss
            )]
            let total = (b as f64 / f) as u64;
            b < after_close_floor_bytes(total)
        }
        _ => true,
    }
}

/// The pass's floor read from the live signals. O(1), two `statvfs` reads.
fn disk_low(signals: &PassSignals<'_>, wal_dir: &Path) -> bool {
    disk_below_pass_floor(
        (signals.disk_free_fraction)(wal_dir),
        (signals.disk_free_bytes)(wal_dir),
    )
}

/// Asks for space (the reclaim sweep and the raw uploader) only where that
/// cannot delete the pass's own pinned segments ([`space_request_safe`], PR
/// DP review M5). Returns whether it asked. O(1).
fn request_space_if_safe(signals: &PassSignals<'_>, wal_dir: &Path) -> bool {
    let safe = space_request_safe((signals.disk_free_fraction)(wal_dir));
    if safe {
        (signals.request_space)();
    }
    safe
}

/// Calendar-aware counterpart to [`after_close_step`]: returns
/// `PassStep::Stop(PassStop::BeforeWindow)` during a live Muhurat evening
/// session so deferred depth never competes with Muhurat capture. Pure, O(1).
#[must_use]
#[allow(clippy::too_many_arguments)] // APPROVED: mirrors pure after_close_step plus explicit (calendar, date_ist)
pub fn after_close_step_on(
    calendar: Option<&tickvault_common::trading_calendar::TradingCalendar>,
    date_ist: chrono::NaiveDate,
    secs_ist: u64,
    lag_growing_tables: u32,
    apply_lag: Option<u64>,
    sink_suspect: bool,
    disk_low: bool,
    cancelled: bool,
) -> PassStep {
    if cancelled {
        return PassStep::Stop(PassStop::Cancelled);
    }
    if !in_after_close_window_on(calendar, date_ist, secs_ist) {
        return if secs_ist < 12 * 3_600 {
            PassStep::Stop(PassStop::Deadline)
        } else {
            PassStep::Stop(PassStop::BeforeWindow)
        };
    }
    after_close_step(
        secs_ist,
        lag_growing_tables,
        apply_lag,
        sink_suspect,
        disk_low,
        cancelled,
    )
}

/// MCX Choice B + Muhurat calendar-aware counterpart to [`after_close_step`]:
/// returns `PassStep::Stop(PassStop::BeforeWindow)` during live MCX evening
/// capture (`15:50..23:34` summer / `15:50..23:59` winter IST) and during a
/// live Muhurat session so heavy bulk depth rewrites never contend with live
/// MCX ingest (Wave 47 RT3-H2). Pure, O(1).
#[must_use]
#[allow(clippy::too_many_arguments)] // APPROVED: mirrors pure after_close_step plus explicit (calendar, date_ist)
pub fn after_close_step_for_mcx(
    calendar: Option<&tickvault_common::trading_calendar::TradingCalendar>,
    date_ist: chrono::NaiveDate,
    secs_ist: u64,
    lag_growing_tables: u32,
    apply_lag: Option<u64>,
    sink_suspect: bool,
    disk_low: bool,
    cancelled: bool,
) -> PassStep {
    if cancelled {
        return PassStep::Stop(PassStop::Cancelled);
    }
    let secs_u32 = u32::try_from(secs_ist).unwrap_or(u32::MAX);
    if !(in_after_close_window_for_mcx(date_ist, secs_u32)
        && in_after_close_window_on(calendar, date_ist, secs_ist))
    {
        return if secs_ist < 12 * 3_600 {
            PassStep::Stop(PassStop::Deadline)
        } else {
            PassStep::Stop(PassStop::BeforeWindow)
        };
    }
    after_close_step(
        secs_ist,
        lag_growing_tables,
        apply_lag,
        sink_suspect,
        disk_low,
        cancelled,
    )
}

/// Sleeps for [`AFTER_CLOSE_PAUSE`] in 1 s cancel-checked slices
/// ([`AFTER_CLOSE_SETTLE_SLICE`]) so SIGTERM / cancellation exits within 1 s
/// instead of blocking up to 10 s per pause (Wave-33 H4). Returns `true` when
/// cancelled or shutdown was requested.
fn sleep_pause_cancellable(signals: &PassSignals<'_>, cancel: &AtomicBool) -> bool {
    let mut remaining = AFTER_CLOSE_PAUSE;
    while !remaining.is_zero() {
        if cancel.load(Ordering::Acquire) || super::shutdown_requested() {
            return true;
        }
        let slice = remaining.min(AFTER_CLOSE_SETTLE_SLICE);
        (signals.sleep)(slice);
        remaining = remaining.saturating_sub(slice);
    }
    cancel.load(Ordering::Acquire) || super::shutdown_requested()
}

/// Whether the disk is still below the floor after asking for a reclaim and
/// waiting up to [`AFTER_CLOSE_FLOOR_RECLAIM_WAIT_POLLS`] pauses for it (PR
/// DP-4/DP-7). Before, the pass stopped at the first low reading and nothing
/// asked the reclaim sweep or the raw uploader to free anything, so on
/// 2026-11-05 it stopped ~700 times overnight at the same 12.9 GB. Returns
/// early on cancellation. Cold path, the pass's own thread.
///
/// PR DP review M4: called only before the pass's first bucket, and only
/// inside the window; between buckets the pass checks the floor without
/// waiting ([`disk_low`]). (PR AA step 2, 2026-11-07: the all-night
/// depth-partition hold this protected the archiver from is gone; each
/// flush takes the archive quiesce lock, [`flush_quiesced`].)
fn disk_stays_low(signals: &PassSignals<'_>, wal_dir: &Path, cancel: &AtomicBool) -> bool {
    if !disk_low(signals, wal_dir) {
        return false;
    }
    if !request_space_if_safe(signals, wal_dir) {
        // At or below the pinned-delete line: nothing safe to ask for.
        return true;
    }
    for _ in 0..AFTER_CLOSE_FLOOR_RECLAIM_WAIT_POLLS {
        if sleep_pause_cancellable(signals, cancel) {
            return true;
        }
        if !disk_low(signals, wal_dir) {
            metrics::counter!(DEFERRED_DEPTH_PASS_COUNTER, "outcome" => "floor_reclaimed")
                .increment(1);
            return false;
        }
    }
    true
}
/// Seconds until the next window opens, from `secs_ist`. `0` inside the
/// window. O(1).
#[must_use]
pub const fn secs_until_window(secs_ist: u64) -> u64 {
    if in_after_close_window(secs_ist) {
        0
    } else {
        AFTER_CLOSE_DEPTH_START_SECS_IST - secs_ist
    }
}

/// The live signals the pass paces on, injectable for tests.
pub struct PassSignals<'a> {
    pub now_secs_ist: &'a dyn Fn() -> u64,
    pub lag_growing_tables: &'a dyn Fn() -> u32,
    /// QuestDB's largest WAL apply lag, `None` when unknown (Quote 31).
    pub apply_lag: &'a dyn Fn() -> Option<u64>,
    pub sink_suspect: &'a dyn Fn() -> bool,
    /// Free-space fraction (0.0..=1.0) of the volume holding the WAL
    /// directory passed in; `None` when it cannot be measured.
    pub disk_free_fraction: &'a dyn Fn(&Path) -> Option<f64>,
    /// Free bytes of the same volume; `None` when it cannot be measured
    /// (PR DP-7).
    pub disk_free_bytes: &'a dyn Fn(&Path) -> Option<u64>,
    /// Asks the reclaim sweep and the raw uploader to free space (PR
    /// DP-4/DP-7). Live: one stored permit each, never a second sweep.
    pub request_space: &'a dyn Fn(),
    pub sleep: &'a dyn Fn(Duration),
    /// Which copy of a twice-subscribed packet the drain kept, for the
    /// sequences `[first, last]` of one bucket (owner Quote 68 step 5).
    pub copy_decisions: &'a dyn Fn(u64, u64) -> DayDecisions,
}

/// The live [`PassSignals::copy_decisions`]: this and earlier processes' local
/// files. What cannot be read counts as no verdict, so both copies are
/// written (one row too many, never one too few). Cold.
fn local_copy_decisions(first_seq: u64, last_seq: u64) -> DayDecisions {
    let dir = Path::new(tickvault_storage::copy_decisions::COPY_DECISIONS_DIR);
    DayDecisions::read_local(dir, first_seq, last_seq).unwrap_or_else(|err| {
        // APPROVED: no loss; both copies are written back, as before this record existed.
        warn!(
            %err,
            "after-close depth pass: the copy decisions could not be read, so both copies of \
             a twice-subscribed packet are written back"
        );
        DayDecisions::default()
    })
}

/// The live [`PassSignals::request_space`]: wakes the reclaim sweep and the
/// raw uploader (one stored permit each). Cold path.
fn request_reclaim_and_raw_upload() {
    crate::reclaim_signal::request_reclaim();
    crate::reclaim_signal::request_raw_upload();
}

/// Free bytes of the volume holding `path`: one `statvfs` call, `None` when
/// the probe fails. Cold path.
fn probe_free_bytes(path: &Path) -> Option<u64> {
    match tickvault_storage::disk_health_watcher::probe_disk_free_bytes(path) {
        tickvault_storage::disk_health_watcher::DiskHealthOutcome::Ok { free_bytes, .. } => {
            Some(free_bytes)
        }
        tickvault_storage::disk_health_watcher::DiskHealthOutcome::ProbeFailed { .. } => None,
    }
}

/// Free-space fraction of the volume holding `path`: one `statvfs` call,
/// `None` when the probe fails or reports an empty volume. Cold path.
fn probe_free_fraction(path: &Path) -> Option<f64> {
    match tickvault_storage::disk_health_watcher::probe_disk_free_bytes(path) {
        tickvault_storage::disk_health_watcher::DiskHealthOutcome::Ok {
            free_bytes,
            total_bytes,
        } if total_bytes > 0 => {
            #[allow(clippy::cast_precision_loss)] // APPROVED: ratio of byte counts
            let free = free_bytes as f64 / total_bytes as f64;
            Some(free)
        }
        _ => None,
    }
}

/// Pure helper behind [`live_after_close_secs_ist`]: returns `secs` when inside
/// the combined MCX Choice B + Muhurat after-close window, else returns a
/// daytime sentinel (`BeforeWindow` in afternoon/evening before MCX close,
/// `Deadline` after `07:15 IST`) so `after_close_step` and `run_after_close_pass`
/// never run heavy depth rewrites at `15:50 IST` during live MCX capture. O(1).
fn live_after_close_secs_ist_for(date: chrono::NaiveDate, secs: u64) -> u64 {
    if in_after_close_window_installed(date, secs) {
        secs
    } else if secs < 12 * 3_600 {
        AFTER_CLOSE_DEPTH_STOP_SECS_IST + AFTER_CLOSE_SETTLE_SECS
    } else {
        AFTER_CLOSE_DEPTH_START_SECS_IST - 1
    }
}

/// Live IST second-of-day gated by MCX Choice B (`in_after_close_window_for_mcx`)
/// and the installed trading calendar so live MCX evening capture and live
/// Muhurat sessions read as outside the after-close window.
fn live_after_close_secs_ist() -> u64 {
    let (date, secs) = now_ist_date_and_secs();
    live_after_close_secs_ist_for(date, secs)
}

/// The production signals.
#[must_use]
pub fn live_signals() -> PassSignals<'static> {
    PassSignals {
        now_secs_ist: &live_after_close_secs_ist,
        lag_growing_tables: &|| tickvault_common::ingest_shed::wal_apply_lag_growing(),
        apply_lag: &|| tickvault_common::ingest_shed::wal_apply_lag_max(),
        sink_suspect: &|| {
            tickvault_storage::wal_applied_watermark::applied_watermark().is_sink_suspect()
        },
        disk_free_fraction: &probe_free_fraction,
        disk_free_bytes: &probe_free_bytes,
        request_space: &request_reclaim_and_raw_upload,
        sleep: &|d| std::thread::sleep(d),
        copy_decisions: &local_copy_decisions,
    }
}

// Production `tv-deferred-depth` thread enables strict post-flush clean-probe
// confirmation via this thread-local flag; legacy unit tests calling
// `run_after_close_pass` directly with a no-op `sleep` default to `false`
// while still enforcing `suspect_episodes` immutability across the pass.
thread_local! {
    static LIVE_REQUIRE_CLEAN_PROBE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn require_clean_probe_advance() -> bool {
    LIVE_REQUIRE_CLEAN_PROBE.with(std::cell::Cell::get)
}

/// What one pass did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PassSummary {
    pub buckets_cleared: u64,
    pub buckets_carried: u64,
    pub rows_written: u64,
    pub frames_no_receipt: u64,
    pub segments_damaged: u64,
    pub buckets_missing: u64,
    /// Of `buckets_carried`, those carried ONLY because a neighbouring
    /// segment is unreadable: a rerun the same night cannot finish them
    /// (they wait for a restart to repair the file, or for
    /// `UNCERTAIN_CARRY_MAX_DAYS`), so they do not hold the box (Quote 31).
    pub buckets_uncertain: u64,
    pub stop: Option<PassStop>,
}

impl PassSummary {
    /// Buckets this pass left that another pass tonight could still finish.
    /// A pass that stopped early (disk floor, deadline, cancel) did not visit
    /// the rest of its work, so it reports at least one. O(1).
    #[must_use]
    pub const fn retryable_left(&self) -> u64 {
        let left = self.buckets_carried.saturating_sub(self.buckets_uncertain);
        if self.stop.is_some() && left == 0 {
            1
        } else {
            left
        }
    }
}

/// The last finished pass's [`PassSummary::retryable_left`], or
/// [`PASS_OUTCOME_UNKNOWN`] until a pass has finished in this process.
/// Read by the drain hold (`crate::drain_hold`).
static LAST_PASS_RETRYABLE_LEFT: AtomicU64 = AtomicU64::new(PASS_OUTCOME_UNKNOWN);
/// "No pass has finished yet."
pub const PASS_OUTCOME_UNKNOWN: u64 = u64::MAX;

/// Rows every pass in this process has written back, for the drain hold's
/// progress check: a long pass clears its marks only at its end, so rows are
/// the evidence it is moving. One relaxed add per frame on the pass's own
/// thread, never on the frame drain.
static PASS_ROWS_WRITTEN: AtomicU64 = AtomicU64::new(0);

/// Total rows written back by the pass in this process. O(1).
#[must_use]
pub fn pass_rows_written_total() -> u64 {
    PASS_ROWS_WRITTEN.load(Ordering::Relaxed)
}

/// Unix second at which passes started stopping at the disk floor, run after
/// run with no pass in between that finished another way; `0` = not blocked.
/// Read by the drain hold (PR DP-4).
static FLOOR_BLOCKED_SINCE_UNIX: AtomicI64 = AtomicI64::new(0);

/// The next [`FLOOR_BLOCKED_SINCE_UNIX`] after a pass that ended with
/// `stop`, at `now_unix`: a floor stop keeps the earliest start (or starts
/// one), anything else clears it. A floor stop by a pass that `progressed`
/// (wrote rows or cleared a bucket) restarts the clock at `now_unix` (PR DP
/// review M2): the drain hold's one-hour cap measures time blocked with no
/// progress, not time since the first floor stop of a night that is still
/// writing back. Pure, O(1).
#[must_use]
pub const fn next_floor_blocked_since(
    prev: i64,
    stop: Option<PassStop>,
    progressed: bool,
    now_unix: i64,
) -> i64 {
    match stop {
        Some(PassStop::DiskFloor) => {
            if prev > 0 && !progressed {
                prev
            } else {
                now_unix
            }
        }
        _ => 0,
    }
}

/// Records a finished pass for the drain hold. O(1).
pub fn publish_pass_outcome(summary: &PassSummary) {
    LAST_PASS_RETRYABLE_LEFT.store(summary.retryable_left(), Ordering::Release);
    let prev = FLOOR_BLOCKED_SINCE_UNIX.load(Ordering::Acquire);
    let progressed = summary.rows_written > 0 || summary.buckets_cleared > 0;
    FLOOR_BLOCKED_SINCE_UNIX.store(
        next_floor_blocked_since(
            prev,
            summary.stop,
            progressed,
            chrono::Utc::now().timestamp(),
        ),
        Ordering::Release,
    );
}

/// Unix second since which every finished pass stopped at the disk floor;
/// `None` when the last pass did not (or none finished tonight). O(1).
#[must_use]
pub fn floor_blocked_since_unix() -> Option<i64> {
    let v = FLOOR_BLOCKED_SINCE_UNIX.load(Ordering::Acquire);
    (v > 0).then_some(v)
}

/// Buckets the last finished pass left that a rerun could still finish;
/// `None` until a pass has finished in this process. O(1).
#[must_use]
pub fn last_pass_retryable_left() -> Option<u64> {
    let v = LAST_PASS_RETRYABLE_LEFT.load(Ordering::Acquire);
    (v != PASS_OUTCOME_UNKNOWN).then_some(v)
}

/// The counter set the pass hands to the shared drain helpers. Every drain
/// counter is a no-op except the two depth-row outcomes, which land on this
/// pass's own series — so a rewrite never double-counts the live
/// `tv_dhan_feed_depth_total`.
pub(crate) fn pass_counters() -> &'static DrainCounters {
    static COUNTERS: std::sync::OnceLock<DrainCounters> = std::sync::OnceLock::new();
    COUNTERS.get_or_init(|| {
        let noop = metrics::Counter::noop;
        DrainCounters {
            folded: noop(),
            non_tick: noop(),
            main_feed_disconnects: noop(),
            unparseable: noop(),
            seq_unrepresentable: noop(),
            aggregator_refused: noop(),
            write_failed: noop(),
            ingest_ticks: noop(),
            ingest_seq_refused: noop(),
            tick_unknown_segment: noop(),
            verdict_ltt_backward: noop(),
            verdict_volume_jump: noop(),
            refused_price: noop(),
            refused_timestamp: noop(),
            refused_slot: noop(),
            refused_session: noop(),
            refused_stale_day: noop(),
            refused_future_day: noop(),
            seals_emitted: noop(),
            seals_dropped: noop(),
            seals_rescued: noop(),
            flush_ok: noop(),
            flush_failed: noop(),
            depth_flush_failed: noop(),
            depth_unconsumed: noop(),
            shed_inline_depth: noop(),
            shed_dedicated_depth: noop(),
            depth_rows: metrics::counter!(DEFERRED_DEPTH_ROWS_COUNTER, "outcome" => "written"),
            depth_refused: metrics::counter!(DEFERRED_DEPTH_ROWS_COUNTER, "outcome" => "refused"),
            depth_implausible_kept: metrics::counter!(
                DEFERRED_DEPTH_ROWS_COUNTER,
                "outcome" => "implausible_kept"
            ),
            depth_dropped: noop(),
            depth_disconnects: noop(),
            depth_length_mismatch: noop(),
            depth_ghost: noop(),
            depth_unsubscribed_grace: noop(),
            depth_ghost_unsubscribes: noop(),
            depth_ghost_exhausted: noop(),
            truncated: noop(),
            main_feed_length_mismatch: noop(),
            abandoned_bytes: noop(),
            unknown_skipped: noop(),
            frames_wal_unbacked: noop(),
            depth_unbacked_not_shed: noop(),
            lag_excluded_ltt_not_advanced: noop(),
            lag_excluded_not_new_trade: noop(),
            lag_excluded_not_a_trade: noop(),
        }
    })
}

/// Writes back ONLY the inline depth of one main-feed frame. The packet walk
/// is the live drain's, step for step — including the unknown-packet skip and
/// the per-frame packet cap — because the packet index is part of
/// `capture_seq`, and `capture_seq` is part of the `market_depth` DEDUP key: a
/// walk that numbered packets differently would write DUPLICATE rows instead
/// of landing on the ones the live drain wrote. Returns rows appended.
pub(crate) fn rewrite_inline_depth(
    sink: &mut DepthIngest,
    bytes: &[u8],
    frame_seq: u64,
    received_at_nanos: i64,
    copies: &DayDecisions,
    c: &DrainCounters,
) -> u64 {
    let mut rows = 0u64;
    let mut offset = 0usize;
    let mut packets = 0u32;
    while offset < bytes.len() {
        let Some(len) = bytes.get(offset..).and_then(main_feed_packet_len) else {
            match unknown_packet_skip(bytes, offset) {
                Some(next) => {
                    offset = next;
                    packets = packets.saturating_add(1);
                    if packets >= tickvault_common::constants::MAX_PACKETS_PER_FRAME {
                        return rows;
                    }
                    continue;
                }
                None => return rows,
            }
        };
        let end = offset.saturating_add(len);
        let Some(packet) = bytes.get(offset..end) else {
            return rows;
        };
        // The copy the drain dropped has no row: writing it back would store
        // one packet twice (Quote 68 step 5). No verdict writes it.
        let dropped = packet_capture_seq(frame_seq, u64::from(packets))
            .is_some_and(|seq| copies.verdict(seq) == CopyVerdict::Dropped);
        if !dropped
            // Uncounted: this pass re-reads old packets, and the per-code
            // count is of packets that arrived live.
            && let Ok(ParsedFrame::TickWithDepth(tick, levels)) =
                dispatch_frame_uncounted(packet, received_at_nanos)
        {
            rows = rows.saturating_add(append_inline_depth(
                sink,
                &tick,
                &levels,
                received_at_nanos,
                frame_seq,
                packets,
                false,
                c,
            ));
        }
        offset = end;
        packets = packets.saturating_add(1);
        if packets >= tickvault_common::constants::MAX_PACKETS_PER_FRAME {
            return rows;
        }
    }
    rows
}

/// Writes back one dedicated depth frame, exactly as the boot refold does.
fn rewrite_dedicated_depth(
    sink: &mut DepthIngest,
    frame: &ReplayedFrame,
    c: &DrainCounters,
) -> u64 {
    let (kind, endpoint) = match frame.endpoint {
        WalEndpoint::Depth20 => (DepthFeedKind::Twenty, DhanEndpointType::Depth20),
        WalEndpoint::Depth200 => (DepthFeedKind::TwoHundred, DhanEndpointType::Depth200),
        _ => return 0,
    };
    let captured = CapturedFrame {
        seq: frame.frame_seq,
        endpoint,
        // Outside every real connection index: skips the first-packet tracker
        // and ghost classification, as the boot refold's sentinel does.
        connection_index: u8::MAX,
        // A dwell anchor only; the receipt used is the WAL's.
        received_at: std::time::Instant::now(),
        received_at_nanos: frame.received_at_nanos,
        // Re-read out of the WAL, so WAL-backed by definition.
        wal_backed: true,
        // APPROVED: one copy of a frame on the cold after-close path.
        bytes: bytes::Bytes::copy_from_slice(&frame.frame),
    };
    drain_depth_frame(sink, &captured, frame.received_at_nanos, kind, c).rows
}

/// Whether a frame belongs to a bucket's shed kinds.
const fn endpoint_matches(endpoint: WalEndpoint, kinds: u8) -> bool {
    match endpoint {
        WalEndpoint::MainFeed => kinds & ShedDepth::Inline as u8 != 0,
        WalEndpoint::Depth20 | WalEndpoint::Depth200 => kinds & ShedDepth::Dedicated as u8 != 0,
        _ => false,
    }
}

/// Waits until the pacing rule says run. `Err` carries the stop reason.
///
/// PR DP review M4: runs between buckets (outside every flush's hold of
/// the archive quiesce lock), so the disk floor is read WITHOUT the reclaim wait ([`disk_low`]), and only inside the
/// window (outside it the step stops on the clock and no `statvfs` is read).
fn wait_for_run(
    signals: &PassSignals<'_>,
    wal_dir: &Path,
    cancel: &AtomicBool,
) -> Result<(), PassStop> {
    loop {
        let secs_ist = (signals.now_secs_ist)();
        let low = in_after_close_window(secs_ist) && disk_low(signals, wal_dir);
        match after_close_step(
            secs_ist,
            (signals.lag_growing_tables)(),
            (signals.apply_lag)(),
            (signals.sink_suspect)(),
            low,
            cancel.load(Ordering::Acquire),
        ) {
            PassStep::Run => return Ok(()),
            PassStep::Pause => {
                if sleep_pause_cancellable(signals, cancel) {
                    return Err(PassStop::Cancelled);
                }
            }
            PassStep::Stop(reason) => return Err(reason),
        }
    }
}

/// Counts and logs the pass stopping at the disk floor. Once per pass (the
/// pass ends right after). Log-only `warn!`: nothing is lost here, the
/// unfinished buckets stay marked and their segments stay pinned.
fn report_disk_floor_stop(signals: &PassSignals<'_>, wal_dir: &Path, bucket: u64) {
    metrics::counter!(DEFERRED_DEPTH_PASS_COUNTER, "outcome" => "disk_floor").increment(1);
    // PR DP-4: the stop asks the reclaim sweep and the raw uploader to free
    // space for the next round (one stored permit, never a second sweep),
    // only above the pinned-delete line (PR DP review M5).
    let asked = request_space_if_safe(signals, wal_dir);
    let free = (signals.disk_free_fraction)(wal_dir);
    let free_bytes = (signals.disk_free_bytes)(wal_dir);
    warn!(
        code = ErrorCode::WsSpill01WriterRespawn.code_str(),
        source = "deferred_depth_disk_floor",
        bucket,
        free_fraction = ?free,
        free_bytes = ?free_bytes,
        floor_min_bytes = AFTER_CLOSE_DISK_FLOOR_MIN_FREE_BYTES,
        rewrite_estimate_bytes = AFTER_CLOSE_PARTITION_REWRITE_ESTIMATE_BYTES,
        space_requested = asked,
        "after-close depth pass stopped early: free disk on the frame-log volume is below its \
         floor (5% line + one partition rewrite + 2 GiB, at least 10 GiB; or unmeasured). \
         Buckets already finished are settled and released; the rest stay marked, and their \
         segments stay on disk for the next pass"
    );
}

/// Runs one after-close pass over every marked bucket in `marks`, writing to
/// `sink`. Cold path: its own thread, after the close.
///
/// O(buckets × segments per bucket × frames per segment), bounded by the
/// window; nothing here runs per tick.
pub fn run_after_close_pass(
    sink: &mut DepthIngest,
    marks: &DeferredDepth,
    wal_dir: &Path,
    cancel: &AtomicBool,
    signals: &PassSignals<'_>,
) -> PassSummary {
    let mut summary = PassSummary::default();
    // PR AA-G review (2026-11-11): time this pass spent waiting for the
    // archive quiesce lock, logged with the pass summary (no metric).
    let mut quiesce_wait = Duration::ZERO;
    // Wave-33 H3 (cross-lane contract with `wal_deferred_depth`): capture
    // `overflow_gen` immediately BEFORE `snapshot()` so any new overflow event
    // arriving during or after this pass advances the generation and prevents
    // `clear_overflow_through_gen` from clearing a newer overflow.
    let overflow_gen = marks.overflow_gen();
    let snap = marks.snapshot();
    // O(1) EXEMPT: cold after-close work list, at most DEFERRED_BUCKETS entries
    let mut work = snap.marked_buckets();
    if work.is_empty() && !snap.overflowed {
        return summary;
    }
    // A listing that failed must never read as "those segments are gone" —
    // that would clear marks while the rows are still on disk.
    let spans = match deferred_segment_spans(wal_dir) {
        Ok(spans) => spans,
        Err(err) => {
            warn!(
                code = ErrorCode::WsSpill01WriterRespawn.code_str(),
                source = "deferred_depth_listing_failed",
                error = %err,
                "after-close depth pass could not list the WAL directory — every mark stays \
                 for the next pass"
            );
            summary.buckets_carried = work.len() as u64;
            return summary;
        }
    };
    // An overflowed table cannot name the buckets it lost: every closed
    // segment at or below the overflow height is swept for both kinds.
    let mut overflow_complete = snap.overflowed;
    if snap.overflowed {
        // Plan item W2 (2026-10-27): every lost mark is at or below the
        // height, so a segment whose reach (one reorder slack below its first
        // record, as the prune reads it) starts above the height holds none
        // of them and is skipped BEFORE the open and unbounded checks. Until
        // this change the newest segment, which never has an upper bound,
        // marked every sweep incomplete and the overflow never cleared. An
        // unknown height reaches every segment, as before.
        let sweep_height = snap.overflow_height().unwrap_or(u64::MAX);
        for span in &spans {
            if span.lo != 0 && reorder_reach_lo(span.lo) > sweep_height {
                continue;
            }
            if span.lo == 0 || span.is_open {
                overflow_complete = false;
                continue;
            }
            let Some(hi) = span.hi else {
                // An unbounded segment cannot be swept completely.
                overflow_complete = false;
                continue;
            };
            let (lo_id, hi_id) = (
                span.lo >> DEFERRED_BUCKET_SHIFT,
                hi >> DEFERRED_BUCKET_SHIFT,
            );
            // A segment spans at most two buckets at the measured write rate;
            // a wider range means a forged or clock-stepped successor, so it
            // is not trusted and the overflow is not cleared.
            if hi_id.saturating_sub(lo_id) > OVERFLOW_SPAN_MAX_BUCKETS {
                overflow_complete = false;
                continue;
            }
            // O(1) EXEMPT: cold, at most OVERFLOW_SPAN_MAX_BUCKETS + 1 per segment
            for id in lo_id..=hi_id {
                work.push((id, SHED_DEPTH_ALL));
            }
        }
        // O(1) EXEMPT: cold, one sort over the work list
        work.sort_unstable_by_key(|&(id, _)| id);
        // Duplicate ids keep the union of their kinds.
        work.dedup_by(|later, earlier| {
            if later.0 == earlier.0 {
                earlier.1 |= later.1;
                true
            } else {
                false
            }
        });
    }
    if work.is_empty() {
        // Wave-33 H3: when `overflowed` was set but every covered segment is
        // already gone (or above `overflow_high_seq`) so `work` is empty while
        // `overflow_complete` holds, clear the latched overflow flag and
        // persist instead of leaving `overflowed = true` spinning every 60s all
        // night and blocking `drain_hold`.
        if overflow_complete && summary.stop.is_none() {
            let _ = marks.clear_overflow_through_gen(snap.overflow_high_seq, overflow_gen);
            marks.persist_now();
        }
        return summary;
    }
    // PR DP review M4: the disk floor's reclaim wait (up to 3 minutes) runs
    // HERE, before the first bucket, and only inside the window, so it never
    // holds the archive quiesce lock the archiver needs to free that space.
    // Between buckets the floor is read without waiting.
    if in_after_close_window((signals.now_secs_ist)()) && disk_stays_low(signals, wal_dir, cancel) {
        let first = work.first().map_or(0, |&(id, _)| id);
        report_disk_floor_stop(signals, wal_dir, first);
        summary.buckets_carried = u64::try_from(work.len()).unwrap_or(u64::MAX);
        summary.stop = Some(PassStop::DiskFloor);
        return summary;
    }
    // B1 review (2026-11-13): with the writer's table not keyed in this
    // process (the boot DDL was refused and its re-run has not succeeded),
    // every flush would rescue the bucket's rows to the depth spill and fail,
    // the bucket would stay marked, and the next round would read the same
    // segments and spill the same rows again, every minute through the night.
    // Carry every bucket untouched instead; a round that wrote and cleared
    // nothing waits the idle gap. The rows stay in the frame log.
    if !pass_table_keyed(sink) {
        warn!(
            code = ErrorCode::WsSpill01WriterRespawn.code_str(),
            source = "deferred_depth_table_not_keyed",
            buckets = work.len(),
            "after-close depth pass skipped this round: its depth table is not keyed with \
             its DEDUP key in this process yet (the boot DDL was refused); every mark stays \
             and the frames stay in the frame log until the DDL re-run keys the table"
        );
        summary.buckets_carried = u64::try_from(work.len()).unwrap_or(u64::MAX);
        return summary;
    }
    // DA-13d, reworked by PR AA step 2 (owner Quote 51, 2026-11-07): a row
    // written back here must never land between an archive's recount and
    // its DROP and vanish with the partition, and an hour must never be
    // copied while rows of it are still to be written back. Until PR AA the
    // pass held a process-wide depth-partition gate from here until its marks
    // were cleared, which kept EVERY depth partition on the box all night.
    // Now:
    // - each flush takes the shared side of the archive quiesce lock
    //   ([`flush_quiesced`], PR AA-G finding 17: per flush, not per
    //   bucket), so the archiver, which holds the lock from its WAL snapshot
    //   to its DROP, never runs a copy or a drop while this pass commits
    //   rows, and waits for at most one flush;
    // - the archiver holds every hour whose frames still carry an after-close
    //   mark (the marks are cleared only at the end of this pass, after the
    //   settle), so an hour is copied only once its rows are all written back.
    // A hold for marks is read by the archivers as "stand aside", never as a
    // failure, exactly as the old gate was.
    info!(
        buckets = work.len(),
        overflowed = snap.overflowed,
        "after-close deferred-depth pass starting — writing back order-book rows the ingest \
         shed skipped during the session"
    );

    let c = pass_counters();
    // ITEM 57a: rows of a frame received before the array-row switch that the
    // book-only ingest sent to `market_depth_book` (a subset of `written`).
    let pre_switch_to_book =
        metrics::counter!(DEFERRED_DEPTH_ROWS_COUNTER, "outcome" => "pre_switch_to_book");
    let pass_counter = |outcome: &'static str| {
        metrics::counter!(DEFERRED_DEPTH_PASS_COUNTER, "outcome" => outcome).increment(1);
    };
    let mut done: Vec<(u64, u8)> = Vec::with_capacity(work.len()); // APPROVED: cold
    // Snapshot `suspect_episodes` right before bucket #1 starts writing (after
    // `wait_for_run` confirms the sink is healthy) so any transient mid-pass
    // WAL suspension episode — even one that recovers before settle finishes —
    // refuses to clear marks.
    let mut pre_write_suspect_episodes: Option<u64> = None;

    for &(id, kinds) in &work {
        if let Err(reason) = wait_for_run(signals, wal_dir, cancel) {
            if reason == PassStop::DiskFloor {
                report_disk_floor_stop(signals, wal_dir, id);
            }
            summary.stop = Some(reason);
            break;
        }
        if pre_write_suspect_episodes.is_none() {
            pre_write_suspect_episodes = Some(watermark_suspect_episodes());
        }
        let bucket = segments_for_bucket(&spans, id);
        // An unreadable neighbour makes a bucket uncertain. Carried while it
        // is young (the neighbour may be a writer's torn tail that a restart
        // repairs), but not forever: past UNCERTAIN_CARRY_MAX_DAYS it is
        // reported as lost and released, so one bad file cannot pin its
        // neighbourhood for as long as any other mark exists.
        let expired_uncertain = bucket.uncertain
            && !bucket.touches_open
            && bucket_age_days(id) > UNCERTAIN_CARRY_MAX_DAYS;
        // PR RD review (finding 1, 2026-11-08): an expired uncertain bucket
        // whose READABLE segments still hold its rows is written back from
        // them first; only the rows in the unreadable neighbour are released
        // (reported after the write below). Releasing it unread would clear
        // the only mark protecting a readable, possibly archived, segment.
        if expired_uncertain && bucket.paths.is_empty() {
            summary.segments_damaged += 1;
            pass_counter("uncertain_expired");
            error!(
                code = ErrorCode::WsSpill02FrameDropped.code_str(),
                source = "deferred_depth_uncertain_expired",
                bucket = id,
                kinds,
                "order-book rows skipped under load sit next to an unreadable WAL segment and \
                 could not be read for several days — released as lost"
            );
            done.push((id, kinds));
            continue;
        }
        if bucket.touches_open || (bucket.uncertain && !expired_uncertain) {
            summary.buckets_carried += 1;
            if !bucket.touches_open {
                summary.buckets_uncertain += 1;
            }
            overflow_complete = false;
            pass_counter("carried");
            continue;
        }
        if bucket.paths.is_empty() {
            // The segments are gone — nothing can be written back.
            summary.buckets_missing += 1;
            pass_counter("missing");
            error!(
                code = ErrorCode::WsSpill02FrameDropped.code_str(),
                source = "deferred_depth_segment_missing",
                bucket = id,
                kinds,
                "order-book rows skipped under load cannot be written back: no WAL segment \
                 holding them is left on disk. They are lost."
            );
            done.push((id, kinds));
            continue;
        }
        let keep = |seq: u64, endpoint: WalEndpoint| {
            seq >> DEFERRED_BUCKET_SHIFT == id && endpoint_matches(endpoint, kinds)
        };
        let copies = if endpoint_matches(WalEndpoint::MainFeed, kinds) {
            let first = id << DEFERRED_BUCKET_SHIFT;
            (signals.copy_decisions)(first, first | ((1 << DEFERRED_BUCKET_SHIFT) - 1))
        } else {
            DayDecisions::default()
        };
        let mut failed = false;
        let mut disk_stop = false;
        let mut cancelled = false;
        let mut damaged = false;
        let mut bucket_no_receipt = 0u64;
        // PR AA (owner Quote 51): this bucket's rows go into OLD depth
        // hours, so each FLUSH (the only step that commits rows to QuestDB)
        // runs only while no archiver is copying and dropping one of them
        // ([`flush_quiesced`]). ⚠ CHANGED 2026-11-09 (PR AA-G, finding 17):
        // the lock was held for the whole bucket (segment reads, staging and
        // every flush), so a queued archiver could wait longer than its 120 s
        // and hold every hour-path partition of its run; now it waits for at
        // most one flush.
        'segments: for path in &bucket.paths {
            let read = match read_segment_frames_matching(path, &keep) {
                Ok(read) => read,
                Err(err) => {
                    warn!(
                        code = ErrorCode::WsSpill01WriterRespawn.code_str(),
                        source = "deferred_depth_read_failed",
                        segment = %path.display(),
                        error = %err,
                        "after-close depth pass could not read a WAL segment — the bucket stays \
                         marked and is retried at the next pass"
                    );
                    failed = true;
                    break 'segments;
                }
            };
            damaged |= read.damaged;
            for frame in &read.frames {
                if cancel.load(Ordering::Acquire) {
                    cancelled = true;
                    break 'segments;
                }
                if frame.received_at_nanos == WAL_RECEIPT_UNKNOWN_NANOS {
                    summary.frames_no_receipt += 1;
                    bucket_no_receipt += 1;
                    continue;
                }
                let rows = match frame.endpoint {
                    WalEndpoint::MainFeed => {
                        let rows = rewrite_inline_depth(
                            sink,
                            &frame.frame,
                            frame.frame_seq,
                            frame.received_at_nanos,
                            &copies,
                            c,
                        );
                        // `append_inline_depth` does not count its own rows;
                        // the dedicated drain does.
                        c.depth_rows.increment(rows);
                        rows
                    }
                    _ => rewrite_dedicated_depth(sink, frame, c),
                };
                if sink.writes_pre_switch_to_book(frame.received_at_nanos) {
                    pre_switch_to_book.increment(rows);
                }
                summary.rows_written = summary.rows_written.saturating_add(rows);
                PASS_ROWS_WRITTEN.fetch_add(rows, Ordering::Relaxed);
                // The LATE-row trigger (plan item 55): every commit here
                // rewrites a whole hour partition, so fewer, larger ones.
                // The disk floor is re-checked before every late commit (one
                // `statvfs` per 16 MiB batch): a bucket can hold many
                // batches, and each commit rewrites an hour partition.
                // ⚠ CHANGED 2026-11-11 (PR AA-G review): the check runs
                // INSIDE the lock, after any archiver turn this flush waited
                // behind ([`flush_quiesced`]), so it is never stale by the
                // time the commit lands.
                if sink.late_flush_due() {
                    match flush_quiesced(sink, Some((signals, wal_dir)), &mut quiesce_wait) {
                        Ok(QuiescedFlush::Flushed) => {}
                        Ok(QuiescedFlush::DiskLow) => {
                            disk_stop = true;
                            break 'segments;
                        }
                        Err(_) => {
                            failed = true;
                            break 'segments;
                        }
                    }
                }
            }
        }
        // Flush at every bucket edge so no ILP batch spans two buckets.
        if !failed
            && !disk_stop
            && !cancelled
            && flush_quiesced(sink, None, &mut quiesce_wait).is_err()
        {
            failed = true;
        }
        if cancelled {
            discard_pending_rows(sink);
            summary.buckets_carried += 1;
            overflow_complete = false;
            summary.stop = Some(PassStop::Cancelled);
            break;
        }
        if disk_stop {
            // The unflushed rows of this bucket are not sent: it stays
            // marked and is rewritten onto the same keys next evening.
            discard_pending_rows(sink);
            summary.buckets_carried += 1;
            overflow_complete = false;
            report_disk_floor_stop(signals, wal_dir, id);
            summary.stop = Some(PassStop::DiskFloor);
            break;
        }
        if failed {
            // Discard buffered rows from this aborted bucket so none leak into
            // the next bucket's ILP batch (preserves one-bucket-per-batch).
            discard_pending_rows(sink);
            summary.buckets_carried += 1;
            overflow_complete = false;
            pass_counter("write_failed");
            warn!(
                code = ErrorCode::WsSpill01WriterRespawn.code_str(),
                source = "deferred_depth_write_failed",
                bucket = id,
                "after-close depth pass could not finish a bucket — it stays marked; the rows \
                 written so far collapse onto the same keys when it is retried"
            );
            continue;
        }
        if damaged {
            summary.segments_damaged += 1;
            pass_counter("damaged");
            error!(
                code = ErrorCode::WsSpill02FrameDropped.code_str(),
                source = "deferred_depth_segment_corrupt",
                bucket = id,
                "a WAL segment holding skipped order-book rows is damaged mid-file — the rows \
                 before the damage were written back, the rows after it are lost"
            );
        }
        if bucket_no_receipt > 0 {
            // A pre-TVW3 record has no receipt time, so a rewrite cannot land
            // on the row the live drain keyed by receipt. Lost, and said so.
            pass_counter("no_receipt");
            error!(
                code = ErrorCode::WsSpill02FrameDropped.code_str(),
                source = "deferred_depth_no_receipt",
                bucket = id,
                frames = bucket_no_receipt,
                "skipped order-book frames carry no receipt time and cannot be written back \
                 onto their original keys — they are lost"
            );
        }
        if expired_uncertain {
            // The readable segments were written back above; what remains
            // unread is the unreadable neighbour's share, released as lost.
            summary.segments_damaged += 1;
            pass_counter("uncertain_expired");
            error!(
                code = ErrorCode::WsSpill02FrameDropped.code_str(),
                source = "deferred_depth_uncertain_expired",
                bucket = id,
                kinds,
                "order-book rows skipped under load were written back from the readable WAL \
                 segments; the rows in the unreadable neighbour could not be read for several \
                 days — those are released as lost"
            );
        }
        done.push((id, kinds));
    }

    // Settle: acks from a lagging or suspended table are not proof. Snapshot
    // `clean_probe_count` immediately after the final flush, wait one
    // suspension poll (in cancel-checked 1s slices), then require:
    //   1. `suspect_episodes` never advanced since before bucket #1 wrote
    //      (catches transient mid-pass WAL suspensions that recovered before
    //      settle finished),
    //   2. `lag_growing_tables() == 0 && !sink_suspect()`, and
    //   3. in production (`require_clean_probe_advance()`), at least one clean
    //      WAL-suspension probe completed after the final flush.
    if !done.is_empty() && !cancel.load(Ordering::Acquire) {
        let post_flush_clean_probes = watermark_clean_probe_count();
        let mut settle_cancelled = false;
        let mut mid_pass_suspension = false;
        let mut remaining = AFTER_CLOSE_SETTLE;
        while !remaining.is_zero() {
            if cancel.load(Ordering::Acquire) {
                settle_cancelled = true;
                break;
            }
            let slice = remaining.min(AFTER_CLOSE_SETTLE_SLICE);
            (signals.sleep)(slice);
            remaining = remaining.saturating_sub(slice);
        }
        let healthy = !settle_cancelled
            && loop {
                if cancel.load(Ordering::Acquire) {
                    settle_cancelled = true;
                    break false;
                }
                if pre_write_suspect_episodes.is_some_and(|pre| watermark_suspect_episodes() != pre)
                {
                    mid_pass_suspension = true;
                    break false;
                }
                let clean_probe_confirmed = !require_clean_probe_advance()
                    || watermark_clean_probe_count() > post_flush_clean_probes;
                if (signals.lag_growing_tables)() == 0
                    && !(signals.sink_suspect)()
                    && clean_probe_confirmed
                {
                    break true;
                }
                // Past the morning stop plus one settle (the window wraps
                // midnight, so "past" is the daytime gap before 15:45).
                let now = (signals.now_secs_ist)();
                if now >= AFTER_CLOSE_DEPTH_STOP_SECS_IST + AFTER_CLOSE_SETTLE.as_secs()
                    && now < AFTER_CLOSE_DEPTH_START_SECS_IST
                {
                    break false;
                }
                if sleep_pause_cancellable(signals, cancel) {
                    settle_cancelled = true;
                    break false;
                }
            };
        if healthy {
            for &(id, kinds) in &done {
                marks.clear(id, kinds);
                summary.buckets_cleared += 1;
                pass_counter("cleared");
            }
            if overflow_complete && summary.stop.is_none() {
                let _ = marks.clear_overflow_through_gen(snap.overflow_high_seq, overflow_gen);
            }
            marks.persist_now();
        } else {
            summary.buckets_carried += done.len() as u64;
            if settle_cancelled {
                summary.stop = Some(PassStop::Cancelled);
            } else if mid_pass_suspension {
                warn!(
                    code = ErrorCode::WsSpill01WriterRespawn.code_str(),
                    source = "deferred_depth_mid_pass_suspension",
                    buckets = done.len(),
                    "after-close depth pass saw a QuestDB WAL suspension episode during or after \
                     its bucket writes — the marks stay and the next pass rewrites them onto the \
                     same keys"
                );
            } else {
                warn!(
                    code = ErrorCode::WsSpill01WriterRespawn.code_str(),
                    source = "deferred_depth_carryover",
                    buckets = done.len(),
                    "after-close depth pass wrote its buckets but QuestDB never showed healthy \
                     before the deadline — the marks stay and the next pass rewrites them onto the \
                     same keys"
                );
            }
        }
    } else if !done.is_empty() {
        summary.buckets_carried += done.len() as u64;
        if summary.stop.is_none() {
            summary.stop = Some(PassStop::Cancelled);
        }
    }
    // Whatever happened, the marks on disk reflect this pass's end state.
    marks.persist_now();
    info!(
        cleared = summary.buckets_cleared,
        carried = summary.buckets_carried,
        rows = summary.rows_written,
        no_receipt = summary.frames_no_receipt,
        damaged = summary.segments_damaged,
        missing = summary.buckets_missing,
        stop = ?summary.stop,
        quiesce_wait_ms = u64::try_from(quiesce_wait.as_millis()).unwrap_or(u64::MAX),
        "after-close deferred-depth pass finished"
    );
    summary
}

/// Drops buffered rows in memory on an aborted, disk-stopped, or cancelled
/// bucket so no leftover rows leak into a subsequent bucket's ILP batch
/// (preserving the one-bucket-per-batch invariant) without writing a depth
/// spill file or firing `HOT-PATH-02`.
fn discard_pending_rows(sink: &mut DepthIngest) {
    if sink.writer.pending() > 0 {
        sink.writer.clear_pending_in_memory();
    }
    if let Some(book) = sink.book.as_deref_mut()
        && book.levels.pending() > 0
    {
        book.levels.clear_pending_in_memory();
    }
}

/// What [`flush_quiesced`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QuiescedFlush {
    /// The flush ran (or there was nothing to commit).
    Flushed,
    /// The disk floor, re-read under the lock, was low: nothing committed.
    DiskLow,
}

/// PR AA-G (finding 17, 2026-11-09): one flush of the pass's writer under the
/// shared side of the process archive quiesce lock, so no commit of this
/// pass lands while an archiver copies and drops an old depth hour.
///
/// The pass commits rows to QuestDB in exactly two places: here, and the
/// in-append commit a pin cut makes on the book writer (a ninth contract-name
/// table inside one batch, `DepthWriter::stage_pin_after_cut`), which holds
/// the same lock itself (`DepthWriter::hold_archive_quiesce_on_pin_cut`,
/// set by `DepthIngest::new_book_only`). A segment read touches only local
/// files and an append only stages rows in RAM. ⚠ CORRECTED 2026-11-11 (PR
/// AA-G review): this doc said the flush was the ONLY committing step; the
/// pin cut was missed.
///
/// With nothing pending the flush only hands parked rescue batches to their
/// thread (no commit), so it runs WITHOUT the lock and never queues behind
/// an archiver turn for a no-op (PR AA-G review). `floor`: for a late flush,
/// the disk floor is re-read once the lock is held, after any archiver turn
/// this flush waited behind; low → nothing is committed ([`QuiescedFlush::DiskLow`]).
///
/// The wait, honestly (Risk, unmeasured on the box): the ARCHIVER now waits
/// for at most one flush, which is the writer's 5 s request timeout plus the
/// batch at the library's minimum throughput (about 100 KiB/s): about 87 s
/// for an 8 MiB book batch, about 169 s for a 16 MiB level batch
/// (`DEPTH_LATE_FLUSH_BYTES`, array rows off), plus a failed flush's inline
/// rescue spill. So the archiver's 120 s `archive_quiesce_wait_secs` CAN
/// still run out on a slow QuestDB (always possible for a level batch).
/// The PASS, in turn, waits once per committing flush behind at most one
/// archived partition (export, upload, verify, drop; the S3 client stops one
/// upload at 900 s), where it used to wait once per bucket; the wait is added to
/// `quiesce_wait` and logged with the pass summary. Pass's own OS thread,
/// never an async one. Cold, once per flush.
fn flush_quiesced(
    sink: &mut DepthIngest,
    floor: Option<(&PassSignals<'_>, &Path)>,
    quiesce_wait: &mut Duration,
) -> anyhow::Result<QuiescedFlush> {
    let pending = sink.pending_rows() > 0;
    flush_quiesced_with(
        pending,
        || {
            let started = std::time::Instant::now();
            let guard = tickvault_storage::archive_quiesce::archive_quiesce_shared_blocking();
            *quiesce_wait = quiesce_wait.saturating_add(started.elapsed());
            guard
        },
        || floor.is_some_and(|(signals, wal_dir)| disk_low(signals, wal_dir)),
        || sink.flush(),
    )
}

/// [`flush_quiesced`] with the lock, the floor check and the flush passed
/// in, so a test can drive a local lock instead of the process one. With
/// nothing `pending` the flush runs without the lock and the floor is not
/// read. Otherwise the guard lives exactly as long as the floor check and
/// the flush. O(1) plus the flush.
fn flush_quiesced_with<G>(
    pending: bool,
    hold: impl FnOnce() -> G,
    floor_low: impl FnOnce() -> bool,
    flush: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<QuiescedFlush> {
    if !pending {
        flush()?;
        return Ok(QuiescedFlush::Flushed);
    }
    let _quiesce = hold();
    if floor_low() {
        return Ok(QuiescedFlush::DiskLow);
    }
    flush()?;
    Ok(QuiescedFlush::Flushed)
}

/// The pass's depth writer (ITEM 57a, 2026-10-13): book-only when the lane
/// has an array-row start instant, so the pass cannot write `market_depth`
/// at all; the level writer as before when array rows are off. Cold, once per
/// pass.
fn pass_depth_ingest(
    questdb: &tickvault_common::config::QuestDbConfig,
    book_since: Option<i64>,
) -> DepthIngest {
    match book_since {
        Some(since) => DepthIngest::new_book_only(questdb, since),
        None => DepthIngest::new(questdb, None),
    }
}

/// How long a round waits after asking the WAL writer to seal its open
/// segment: ten of the writer's 200 ms lull polls.
pub const AFTER_CLOSE_SEAL_WAIT: Duration = Duration::from_secs(2); // APPROVED: this IS the named constant
/// Pause between rounds while the last one made progress or left nothing.
pub const AFTER_CLOSE_ROUND_GAP_SECS: u64 = 60;
/// Pause after a round that wrote nothing and cleared nothing (a disk floor,
/// a bucket waiting on an unreadable neighbour): retrying every minute would
/// only repeat the same log lines.
pub const AFTER_CLOSE_IDLE_ROUND_GAP_SECS: u64 = 600;

/// The pause before the next round, from the round just finished. Pure, O(1).
#[must_use]
pub const fn next_round_gap_secs(summary: &PassSummary) -> u64 {
    if summary.rows_written == 0 && summary.buckets_cleared == 0 && summary.buckets_carried > 0 {
        AFTER_CLOSE_IDLE_ROUND_GAP_SECS
    } else {
        AFTER_CLOSE_ROUND_GAP_SECS
    }
}

/// Non-blockingly waits up to `timeout` for `handle` to finish, then joins the
/// OS thread. Returns `true` if the thread exited and was joined cleanly within
/// `timeout`, or `false` if the timeout elapsed first (Wave-33 H4).
pub async fn join_os_thread_bounded(
    handle: std::thread::JoinHandle<()>,
    timeout: Duration,
) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    while !handle.is_finished() {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return false;
        }
        let remaining = deadline.saturating_duration_since(now);
        tokio::time::sleep(remaining.min(DEFERRED_DEPTH_THREAD_JOIN_POLL)).await;
    }
    drop(handle.join());
    true
}

/// Sleeps up to `secs` seconds in 1 s cancel-checked slices so SIGTERM /
/// `cancel` wakes the supervisor promptly. Returns `true` when cancelled.
async fn sleep_supervisor_cancellable(secs: u64, cancel: &AtomicBool) -> bool {
    let mut remaining = secs;
    while remaining > 0 {
        if cancel.load(Ordering::Acquire) || super::shutdown_requested() {
            return true;
        }
        tokio::time::sleep(AFTER_CLOSE_SUPERVISOR_CANCEL_SLICE).await;
        remaining = remaining.saturating_sub(AFTER_CLOSE_SUPERVISOR_CANCEL_SLICE_SECS);
    }
    cancel.load(Ordering::Acquire) || super::shutdown_requested()
}

/// Process-wide wake for [`wait_until_cancelled`] so stop/cancel transitions
/// resolve in 0ms without an all-day 25ms busy poll.
static DEFERRED_DEPTH_CANCEL_NOTIFY: std::sync::LazyLock<tokio::sync::Notify> =
    std::sync::LazyLock::new(tokio::sync::Notify::new);

/// Wakes any task awaiting [`wait_until_cancelled`] immediately on shutdown or cancel. O(1).
pub(super) fn notify_deferred_depth_shutdown() {
    DEFERRED_DEPTH_CANCEL_NOTIFY.notify_waiters();
}

/// Resolves once `cancel` or process shutdown is set, waking immediately via
/// [`notify_deferred_depth_shutdown`] with a coarse
/// [`DEFERRED_DEPTH_CANCEL_SAFETY_POLL`] fallback if `cancel` or `SOCKET_STOP`
/// was flipped directly.
async fn wait_until_cancelled(cancel: &AtomicBool) {
    if cancel.load(Ordering::Acquire) || super::shutdown_requested() {
        return;
    }
    loop {
        let notified = DEFERRED_DEPTH_CANCEL_NOTIFY.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if cancel.load(Ordering::Acquire) || super::shutdown_requested() {
            return;
        }
        tokio::select! {
            biased;
            () = &mut notified => {
                if cancel.load(Ordering::Acquire) || super::shutdown_requested() {
                    return;
                }
            }
            () = tokio::time::sleep(DEFERRED_DEPTH_CANCEL_SAFETY_POLL) => {
                if cancel.load(Ordering::Acquire) || super::shutdown_requested() {
                    return;
                }
            }
        }
    }
}

/// Bounded wait for `spawn_after_close_supervisor` to cancel and join its
/// `tv-deferred-depth` OS thread during lane shutdown (Wave-33 H4/H7).
const DEFERRED_DEPTH_SUPERVISOR_SHUTDOWN_TIMEOUT_SECS: u64 =
    DEFERRED_DEPTH_THREAD_JOIN_TIMEOUT_SECS + 2;
const DEFERRED_DEPTH_SUPERVISOR_SHUTDOWN_TIMEOUT: Duration =
    Duration::from_secs(DEFERRED_DEPTH_SUPERVISOR_SHUTDOWN_TIMEOUT_SECS);

/// Runs alongside `drain.join()` for the lifetime of the lane (Wave-33 H4/H7):
/// idles until planned shutdown fires, `drain_done` signals drain exit, or
/// `task` completes, then sets `cancel = true` and performs a bounded await on
/// the supervisor (which joins `tv-deferred-depth`) before falling back to
/// `task.abort()`.
pub(super) async fn shutdown_after_close_supervisor_on_stop(
    mut task: tokio::task::JoinHandle<()>,
    cancel: std::sync::Arc<AtomicBool>,
    mut drain_done: tokio::sync::oneshot::Receiver<()>,
) {
    tokio::select! {
        biased;
        () = wait_until_cancelled(&cancel) => {}
        _ = &mut drain_done => {}
        _ = &mut task => return,
    }
    cancel.store(true, Ordering::Release);
    notify_deferred_depth_shutdown();
    if tokio::time::timeout(DEFERRED_DEPTH_SUPERVISOR_SHUTDOWN_TIMEOUT, &mut task)
        .await
        .is_err()
    {
        task.abort();
    }
}

/// Spawns the after-close supervisor. Inside the wrapping window
/// (15:45–07:15 IST, deferred past Muhurat close on Muhurat trading days) it
/// asks the WAL writer to seal its open segment, runs one pass on its own OS
/// thread with its own synchronous depth writer, publishes the outcome for the
/// drain hold, and repeats a minute later (ten when a round made no progress)
/// until no mark is left. Operator Quote 31 (2026-10-21): the day's write-back
/// finishes the same day; until then this ran ONE pass a day ending at 17:15,
/// and whatever was left waited a day. `cancel` stops it (set by the lane when
/// its drain ends); it never waits on the lane's shutdown `Notify`, which wakes
/// a single waiter and would be stolen from the drain.
///
/// `book_since` is the lane's array-row start instant (plan item 49e step 3),
/// passed rather than re-read. `Some` builds a book-only ingest
/// ([`pass_depth_ingest`], ITEM 57a): every frame goes to
/// `market_depth_book`, and the instant only marks which rows count as
/// `pre_switch_to_book`. `None` (array rows off) writes `market_depth`.
pub fn spawn_after_close_supervisor(
    questdb: tickvault_common::config::QuestDbConfig,
    wal_dir: std::path::PathBuf,
    cancel: std::sync::Arc<AtomicBool>,
    book_since: Option<i64>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            if cancel.load(Ordering::Acquire) || super::shutdown_requested() {
                return;
            }
            // Poll the calendar-aware clock at most once a minute, sleeping in
            // 1 s cancel-checked slices so cancellation is seen promptly and
            // live Muhurat evening sessions are never interrupted.
            let (date_ist, secs_ist) = now_ist_date_and_secs();
            let wait = secs_until_window_installed(date_ist, secs_ist)
                .min(AFTER_CLOSE_SUPERVISOR_POLL_MAX_SECS);
            if wait > 0 {
                // Between windows: forget the last night's outcome, so a process
                // that outlives a day never reads yesterday's "nothing left" as
                // tonight's (hostile review, 2026-10-21).
                LAST_PASS_RETRYABLE_LEFT.store(PASS_OUTCOME_UNKNOWN, Ordering::Release);
                FLOOR_BLOCKED_SINCE_UNIX.store(0, Ordering::Release);
                if sleep_supervisor_cancellable(wait, &cancel).await {
                    return;
                }
                continue;
            }
            // Nothing marked: nothing to open a writer for. Report the empty
            // outcome so the drain hold sees this half done, and look again
            // in a minute (a crash-recovered mark file can add work).
            let marks = tickvault_storage::wal_deferred_depth::deferred_depth().snapshot();
            if marks.is_empty() {
                publish_pass_outcome(&PassSummary::default());
                if sleep_supervisor_cancellable(AFTER_CLOSE_ROUND_GAP_SECS, &cancel).await {
                    return;
                }
                continue;
            }
            // The session's last segment is still open (no frame comes after
            // the close to fill and rotate it), and a bucket overlapping an
            // open segment is carried. Ask the writer to seal it in its next
            // lull, and give it a few of its 200 ms polls to do so.
            tickvault_storage::wal_idle_seal::request_idle_seal(&wal_dir);
            if sleep_supervisor_cancellable(AFTER_CLOSE_SEAL_WAIT.as_secs(), &cancel).await {
                return;
            }
            let (tx, mut rx) = tokio::sync::oneshot::channel();
            let questdb = questdb.clone();
            let thread_wal_dir = wal_dir.clone();
            let thread_cancel = std::sync::Arc::clone(&cancel);
            let spawned = std::thread::Builder::new()
                .name("tv-deferred-depth".to_string())
                .spawn(move || {
                    LIVE_REQUIRE_CLEAN_PROBE.with(|c| c.set(true));
                    let mut sink = pass_depth_ingest(&questdb, book_since);
                    let summary = run_after_close_pass(
                        &mut sink,
                        tickvault_storage::wal_deferred_depth::deferred_depth(),
                        &thread_wal_dir,
                        &thread_cancel,
                        &live_signals(),
                    );
                    drop(tx.send(summary));
                });
            let mut gap = AFTER_CLOSE_ROUND_GAP_SECS;
            match spawned {
                Err(err) => {
                    error!(
                        code = ErrorCode::WsSpill01WriterRespawn.code_str(),
                        source = "deferred_depth_thread_spawn_failed",
                        error = %err,
                        "after-close depth pass thread could not start — skipped order-book rows \
                         stay marked and on disk until a later pass"
                    );
                }
                Ok(thread_handle) => {
                    let mut cancelled_during_pass = false;
                    tokio::select! {
                        biased;
                        () = wait_until_cancelled(&cancel) => {
                            cancelled_during_pass = true;
                        }
                        res = &mut rx => {
                            if let Ok(summary) = res {
                                publish_pass_outcome(&summary);
                                gap = next_round_gap_secs(&summary);
                            }
                        }
                    }
                    // Wave-33 H4: retain and bounded-join the OS thread instead
                    // of detaching it so shutdown waits cleanly for cancel exit
                    // and mark persistence.
                    if !join_os_thread_bounded(thread_handle, DEFERRED_DEPTH_THREAD_JOIN_TIMEOUT)
                        .await
                    {
                        warn!(
                            code = ErrorCode::WsSpill01WriterRespawn.code_str(),
                            source = "deferred_depth_thread_join_timeout",
                            timeout_secs = DEFERRED_DEPTH_THREAD_JOIN_TIMEOUT_SECS,
                            "tv-deferred-depth OS thread did not finish within bounded shutdown join"
                        );
                    } else if cancelled_during_pass && let Ok(summary) = rx.try_recv() {
                        publish_pass_outcome(&summary);
                    }
                    if cancelled_during_pass {
                        return;
                    }
                }
            }
            if sleep_supervisor_cancellable(gap, &cancel).await {
                return;
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use tickvault_core::parser::dispatcher::dispatch_frame;
    use tickvault_storage::ws_frame_spill::WsType;

    const IN_WINDOW: u64 = AFTER_CLOSE_DEPTH_START_SECS_IST + 60;

    /// A free fraction well clear of every shed and floor threshold.
    const HEALTHY_FREE: f64 = 0.5;

    // Regression: 2026-11-09 — PR AA-G (finding 17). Each bucket held the
    // shared side of the archive quiesce lock through every segment read,
    // staged append and flush, so a queued archiver could wait longer than
    // its 120 s and then hold every hour-path partition of its run. Only a
    // commit may hold it now: a flush ([`flush_quiesced`]) or the book
    // writer's in-append pin-cut commit (2026-11-11 review). A source scan,
    // because the lock is process-wide and a behavioural test holding it
    // would stall every other pass test (the local-lock behaviour is pinned
    // by `test_flush_quiesced_with_holds_the_lock_only_for_the_flush`).
    #[test]
    fn test_regression_item17_only_flushes_hold_the_archive_quiesce_lock() {
        let src = include_str!("deferred_depth_pass.rs");
        let production = src.split("#[cfg(test)]").next().unwrap_or(src);
        let pass_at = production
            .find("pub fn run_after_close_pass(")
            .expect("the pass must exist");
        let pass_end = production[pass_at..]
            .find("\n\u{7d}\n")
            .map_or(production.len(), |i| pass_at + i);
        let pass = &production[pass_at..pass_end];
        // Other ways of taking the lock in the pass body (2026-11-11
        // review: the scan only knew one spelling). A list of substrings,
        // not proof: a lock taken inside a helper the pass calls is not
        // seen. `shared_blocking` carries no `(` so the point-free
        // `.map(ArchiveQuiesce::shared_blocking)` spelling (the one the
        // book writer's pin cut uses) is caught too (2026-11-11 review 2).
        for taker in [
            "archive_quiesce_shared_blocking",
            "shared_blocking",
            "blocking_read",
            "archive_quiesce(",
            "archive_quiesce_for_replay",
            "ArchiveQuiesce",
            "hold_writers",
            "try_shared",
            "archive_quiesce_shared(",
        ] {
            assert!(
                !pass.contains(taker),
                "the pass body takes the lock only through flush_quiesced: {taker}"
            );
        }
        assert_eq!(
            pass.matches("flush_quiesced(sink, Some((signals, wal_dir)), &mut quiesce_wait)")
                .count(),
            1,
            "the late flush holds the lock and re-reads the floor under it"
        );
        assert_eq!(
            pass.matches("flush_quiesced(sink, None, &mut quiesce_wait)")
                .count(),
            1,
            "the bucket-edge flush holds the lock"
        );
        assert!(
            !pass.contains("sink.flush()"),
            "no flush commits rows outside the lock"
        );
        assert!(
            !pass.contains("&& disk_low(signals, wal_dir)"),
            "the late-commit floor check runs under the lock, not before it"
        );
        assert_eq!(
            production
                .matches("tickvault_storage::archive_quiesce::archive_quiesce_shared_blocking")
                .count(),
            1,
            "the lock is taken in exactly one place"
        );
        // 2026-11-11 review 2: the production wrapper skips the lock only
        // when the sink really has nothing pending (helper-level test:
        // `test_flush_quiesced_with_skips_the_lock_when_nothing_is_pending`).
        let wrapper_at = production
            .find("fn flush_quiesced(")
            .expect("the production wrapper exists");
        let wrapper_end = production[wrapper_at..]
            .find("\n\u{7d}\n")
            .map_or(production.len(), |i| wrapper_at + i);
        let wrapper = &production[wrapper_at..wrapper_end];
        assert_eq!(
            wrapper
                .matches("let pending = sink.pending_rows() > 0;")
                .count(),
            1,
            "`pending` is the sink's pending row count, nothing else"
        );
        assert!(
            wrapper.contains("flush_quiesced_with(\n        pending,"),
            "the wrapper passes that `pending` to the helper"
        );
        let helper_at = production
            .find("fn flush_quiesced_with<G>(")
            .expect("the guard seam exists");
        assert!(
            production[helper_at..helper_at + 600].contains("let _quiesce = hold();"),
            "the guard is bound for the flush, not dropped at once"
        );
        // The book writer's in-append pin-cut commit holds the same lock.
        let stack = include_str!("../dhan_feed_stack.rs");
        let book_only_at = stack
            .find("fn new_book_only(")
            .expect("the pass's ingest constructor exists");
        assert!(
            stack[book_only_at..book_only_at + 700]
                .contains("writer.hold_archive_quiesce_on_pin_cut();"),
            "the pass's book writer holds the lock for its pin-cut commit"
        );
        let pass_writer_at = production
            .find("fn pass_depth_ingest(")
            .expect("the pass writer constructor exists");
        assert!(
            production[pass_writer_at..pass_writer_at + 400]
                .contains("DepthIngest::new_book_only(questdb, since)"),
            "the book pass writer is built through new_book_only"
        );
    }

    /// PR AA-G (finding 17): with a local lock, a queued archiver is held
    /// out while one flush is in flight, gets in as soon as that flush
    /// returns, and is never held out by the work between flushes. ⚠ RENAMED
    /// 2026-11-11 (review): this was `..._archiver_waits_at_most_one_flush`,
    /// which the helper alone cannot prove for the whole pass; that rests on
    /// the source scan above.
    #[test]
    fn test_flush_quiesced_with_holds_the_lock_only_for_the_flush() {
        use tickvault_storage::archive_quiesce::ArchiveQuiesce;
        let quiesce = ArchiveQuiesce::new();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("runtime");
        let (in_flight_tx, in_flight_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let (between_tx, between_rx) = std::sync::mpsc::channel::<()>();
        let (finish_tx, finish_rx) = std::sync::mpsc::channel::<()>();
        let quiesce = &quiesce;
        std::thread::scope(|scope| {
            let writer = scope.spawn(move || {
                let flushed = flush_quiesced_with(
                    true,
                    || quiesce.shared_blocking(),
                    || false,
                    || {
                        let _ = in_flight_tx.send(());
                        let _ = release_rx.recv_timeout(Duration::from_secs(30));
                        Ok(())
                    },
                );
                // The next segment read and staging: no lock held.
                let _ = between_tx.send(());
                let _ = finish_rx.recv_timeout(Duration::from_secs(30));
                flushed
            });
            in_flight_rx
                .recv_timeout(Duration::from_secs(30))
                .expect("the flush starts");
            assert!(
                runtime
                    .block_on(quiesce.hold_writers(Duration::from_millis(50)))
                    .is_none(),
                "an archiver waits while a flush is in flight"
            );
            release_tx.send(()).expect("release the flush");
            between_rx
                .recv_timeout(Duration::from_secs(30))
                .expect("the flush returned");
            assert!(
                runtime
                    .block_on(quiesce.hold_writers(Duration::from_secs(1)))
                    .is_some(),
                "between flushes the archiver gets in at once"
            );
            finish_tx.send(()).expect("finish");
            assert_eq!(
                writer.join().expect("writer thread").ok(),
                Some(QuiescedFlush::Flushed)
            );
        });
    }

    /// PR AA-G (finding 17): a failed flush is reported as a failure, so the
    /// bucket stays marked.
    #[test]
    fn test_flush_quiesced_with_returns_the_flush_error() {
        let quiesce = tickvault_storage::archive_quiesce::ArchiveQuiesce::new();
        let failed = flush_quiesced_with(
            true,
            || quiesce.shared_blocking(),
            || false,
            || Err(anyhow::anyhow!("questdb refused")),
        );
        assert!(failed.is_err());
        // Only an EXCLUSIVE take proves the shared guard was dropped: a
        // shared `try_shared` succeeds beside a leaked shared guard
        // (2026-11-11 review 2: that assertion was vacuous).
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("runtime");
        assert!(
            runtime
                .block_on(quiesce.hold_writers(Duration::from_millis(200)))
                .is_some(),
            "the guard is released on the error return"
        );
    }

    // Regression: 2026-11-11 — PR AA-G review. A flush with nothing pending
    // (right after a late flush, or a bucket that produced no rows) commits
    // nothing, but queued for the lock behind a whole archiver turn.
    #[test]
    fn test_flush_quiesced_with_skips_the_lock_when_nothing_is_pending() {
        let held = std::cell::Cell::new(false);
        let floor_read = std::cell::Cell::new(false);
        let flushed = std::cell::Cell::new(false);
        let outcome = flush_quiesced_with(
            false,
            || held.set(true),
            || {
                floor_read.set(true);
                true
            },
            || {
                flushed.set(true);
                Ok(())
            },
        );
        assert_eq!(outcome.ok(), Some(QuiescedFlush::Flushed));
        assert!(!held.get(), "no lock for a flush that commits nothing");
        assert!(!floor_read.get(), "no floor read either");
        assert!(flushed.get(), "parked rescue batches are still handed on");
    }

    // Regression: 2026-11-11 — PR AA-G review. The disk floor was read
    // BEFORE the lock, so an archiver turn the flush then waited behind (a
    // local export into the temp folder) could leave it stale by the commit.
    // It is read under the lock now; low → nothing is committed.
    #[test]
    fn test_flush_quiesced_with_reads_the_floor_under_the_lock() {
        let quiesce = tickvault_storage::archive_quiesce::ArchiveQuiesce::new();
        let flushed = std::cell::Cell::new(false);
        let outcome = flush_quiesced_with(
            true,
            || quiesce.shared_blocking(),
            || {
                assert!(
                    quiesce.try_shared().is_some() && {
                        let runtime = tokio::runtime::Builder::new_current_thread()
                            .enable_time()
                            .build()
                            .expect("runtime");
                        runtime
                            .block_on(quiesce.hold_writers(Duration::from_millis(20)))
                            .is_none()
                    },
                    "the floor is read while the shared side is held"
                );
                true
            },
            || {
                flushed.set(true);
                Ok(())
            },
        );
        assert_eq!(outcome.ok(), Some(QuiescedFlush::DiskLow));
        assert!(!flushed.get(), "a low floor commits nothing");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("runtime");
        assert!(
            runtime
                .block_on(quiesce.hold_writers(Duration::from_secs(1)))
                .is_some(),
            "the guard is released on the low-floor return"
        );
    }

    #[test]
    fn after_close_step_over_the_full_grid() {
        use PassStep::{Pause, Run, Stop};
        let before = AFTER_CLOSE_DEPTH_START_SECS_IST - 1;
        let at_stop = AFTER_CLOSE_DEPTH_STOP_SECS_IST;
        let caught_up = Some(0);
        assert_eq!(
            after_close_step(IN_WINDOW, 0, caught_up, false, false, false),
            Run
        );
        assert_eq!(
            after_close_step(IN_WINDOW, 1, caught_up, false, false, false),
            Pause
        );
        assert_eq!(
            after_close_step(IN_WINDOW, 0, caught_up, true, false, false),
            Pause
        );
        // A low disk stops the pass (never a pause), even while QuestDB lags.
        assert_eq!(
            after_close_step(IN_WINDOW, 3, caught_up, true, true, false),
            Stop(PassStop::DiskFloor)
        );
        assert_eq!(
            after_close_step(before, 0, caught_up, false, false, false),
            Stop(PassStop::BeforeWindow)
        );
        assert_eq!(
            after_close_step(at_stop, 0, caught_up, false, false, false),
            Stop(PassStop::Deadline)
        );
        // Cancellation wins over everything, including a paused state.
        assert_eq!(
            after_close_step(IN_WINDOW, 5, caught_up, true, true, true),
            Stop(PassStop::Cancelled)
        );
    }

    /// Regression (Quote 31, 2026-10-21): on 20 Oct the pass paused only on a
    /// GROWING lag and drove QuestDB from 0 to 6,758 transactions behind; the
    /// box stopped ~6,000 behind and the next morning applied them on top of
    /// the open. The pass now pauses on the backlog's SIZE, and on an unknown
    /// size, and the window runs past midnight instead of ending at 17:15.
    #[test]
    fn test_regression_pass_pauses_on_a_large_backlog_and_runs_past_midnight() {
        use PassStep::{Pause, Run};
        let ceiling = AFTER_CLOSE_APPLY_LAG_CEILING;
        assert_eq!(
            after_close_step(IN_WINDOW, 0, Some(ceiling), false, false, false),
            Run
        );
        assert_eq!(
            after_close_step(IN_WINDOW, 0, Some(ceiling + 1), false, false, false),
            Pause,
            "a non-growing but large backlog must pause the pass"
        );
        assert_eq!(
            after_close_step(IN_WINDOW, 0, Some(6_758), false, false, false),
            Pause
        );
        assert_eq!(
            after_close_step(IN_WINDOW, 0, None, false, false, false),
            Pause,
            "an unmeasured backlog never reads as caught up"
        );
        // 17:30, 21:00, 23:59 and 03:00 IST are all inside the window now.
        for secs in [63_000, 75_600, 86_399, 10_800] {
            assert_eq!(
                after_close_step(secs, 0, Some(0), false, false, false),
                Run,
                "{secs}s IST must be inside the after-close window"
            );
        }
    }

    proptest::proptest! {
        /// Outside the window the pass never runs; inside, it runs only when
        /// every pressure signal is clear.
        #[test]
        fn after_close_pass_stops_before_the_stop_time(
            secs in 0u64..86_400,
            lag in 0u32..4,
            backlog in proptest::option::of(0u64..2_000),
            suspect in proptest::bool::ANY,
            disk_low in proptest::bool::ANY,
        ) {
            let step = after_close_step(secs, lag, backlog, suspect, disk_low, false);
            let in_window = !(AFTER_CLOSE_DEPTH_STOP_SECS_IST..AFTER_CLOSE_DEPTH_START_SECS_IST)
                .contains(&secs);
            let backlog_high = backlog.is_none_or(|b| b > AFTER_CLOSE_APPLY_LAG_CEILING);
            if !in_window {
                proptest::prop_assert!(matches!(step, PassStep::Stop(_)));
            } else if disk_low {
                proptest::prop_assert_eq!(step, PassStep::Stop(PassStop::DiskFloor));
            } else if lag > 0 || suspect || backlog_high {
                proptest::prop_assert_eq!(step, PassStep::Pause);
            } else {
                proptest::prop_assert_eq!(step, PassStep::Run);
            }
        }
    }

    #[test]
    fn secs_until_window_is_zero_inside_and_counts_to_the_afternoon_start() {
        assert_eq!(secs_until_window(IN_WINDOW), 0);
        assert_eq!(secs_until_window(0), 0, "midnight is inside the window");
        assert_eq!(
            secs_until_window(AFTER_CLOSE_DEPTH_START_SECS_IST - 100),
            100
        );
        assert_eq!(
            secs_until_window(AFTER_CLOSE_DEPTH_STOP_SECS_IST),
            AFTER_CLOSE_DEPTH_START_SECS_IST - AFTER_CLOSE_DEPTH_STOP_SECS_IST
        );
    }

    #[test]
    fn pass_rows_written_total_never_falls() {
        let before = pass_rows_written_total();
        PASS_ROWS_WRITTEN.fetch_add(3, Ordering::Relaxed);
        assert!(
            pass_rows_written_total() >= before + 3,
            "a running total only grows"
        );
    }

    #[test]
    fn in_after_close_window_wraps_midnight() {
        assert!(in_after_close_window(AFTER_CLOSE_DEPTH_START_SECS_IST));
        assert!(in_after_close_window(86_399));
        assert!(in_after_close_window(0));
        assert!(in_after_close_window(AFTER_CLOSE_DEPTH_STOP_SECS_IST - 1));
        assert!(!in_after_close_window(AFTER_CLOSE_DEPTH_STOP_SECS_IST));
        assert!(!in_after_close_window(AFTER_CLOSE_DEPTH_START_SECS_IST - 1));
    }

    #[test]
    fn retryable_left_ignores_uncertain_carries_but_not_an_early_stop() {
        let mut s = PassSummary {
            buckets_carried: 3,
            buckets_uncertain: 3,
            ..PassSummary::default()
        };
        assert_eq!(
            s.retryable_left(),
            0,
            "only unreadable-neighbour carries: done tonight"
        );
        s.buckets_uncertain = 1;
        assert_eq!(s.retryable_left(), 2);
        let stopped = PassSummary {
            stop: Some(PassStop::DiskFloor),
            ..PassSummary::default()
        };
        assert_eq!(
            stopped.retryable_left(),
            1,
            "an early stop left unvisited work"
        );
        assert_eq!(PassSummary::default().retryable_left(), 0);
    }

    #[test]
    fn test_publish_pass_outcome_reads_back_via_retryable_left_and_floor_blocked_since_unix() {
        publish_pass_outcome(&PassSummary {
            buckets_carried: 2,
            ..PassSummary::default()
        });
        assert_eq!(last_pass_retryable_left(), Some(2));
        publish_pass_outcome(&PassSummary::default());
        assert_eq!(last_pass_retryable_left(), Some(0));
        // PR DP-4: a floor stop starts the floor-blocked clock; a pass that
        // ends any other way clears it. (One test owns these globals.)
        assert_eq!(floor_blocked_since_unix(), None);
        publish_pass_outcome(&PassSummary {
            stop: Some(PassStop::DiskFloor),
            buckets_carried: 3,
            ..PassSummary::default()
        });
        let since = floor_blocked_since_unix().expect("blocked");
        publish_pass_outcome(&PassSummary {
            stop: Some(PassStop::DiskFloor),
            ..PassSummary::default()
        });
        assert_eq!(floor_blocked_since_unix(), Some(since), "earliest kept");
        publish_pass_outcome(&PassSummary::default());
        assert_eq!(floor_blocked_since_unix(), None);
    }

    #[test]
    fn test_next_floor_blocked_since_keeps_the_earliest_and_clears_on_any_other_end() {
        assert_eq!(
            next_floor_blocked_since(0, Some(PassStop::DiskFloor), false, 100),
            100
        );
        assert_eq!(
            next_floor_blocked_since(50, Some(PassStop::DiskFloor), false, 100),
            50
        );
        assert_eq!(next_floor_blocked_since(50, None, false, 100), 0);
        assert_eq!(
            next_floor_blocked_since(50, Some(PassStop::Deadline), false, 100),
            0
        );
        assert_eq!(
            next_floor_blocked_since(50, Some(PassStop::Cancelled), true, 100),
            0
        );
        // Regression: PR DP review M2 — a floor stop after progress restarts
        // the clock, so the one-hour cap counts time blocked with no progress.
        assert_eq!(
            next_floor_blocked_since(50, Some(PassStop::DiskFloor), true, 100),
            100
        );
    }

    // Regression: PR DP review M5 — the 6% / 9 GB floor sat below one
    // partition rewrite above the 5% pinned-delete line.
    #[test]
    fn test_regression_m5_after_close_floor_bytes_and_space_request_safe() {
        let gib: u64 = 1024 * 1024 * 1024;
        let total: u64 = 150 * 1_000_000_000;
        let floor = after_close_floor_bytes(total);
        let pinned_line = total / 20;
        assert!(
            floor
                >= pinned_line
                    + AFTER_CLOSE_PARTITION_REWRITE_ESTIMATE_BYTES
                    + AFTER_CLOSE_FLOOR_HEADROOM_BYTES
                    - 1
        );
        assert!(
            (floor as f64 / total as f64)
                < tickvault_common::ingest_shed::SHED_INLINE_DEPTH_BELOW_FREE,
            "below the inline shed threshold on the 150 GB root"
        );
        // A small volume still gets the 10 GiB minimum.
        assert_eq!(
            after_close_floor_bytes(20 * gib),
            AFTER_CLOSE_DISK_FLOOR_MIN_FREE_BYTES
        );
        // The reclaim is never woken at or below the pinned-delete line.
        assert!(!space_request_safe(Some(0.05)));
        assert!(!space_request_safe(Some(0.03)));
        assert!(!space_request_safe(None));
        assert!(!space_request_safe(Some(f64::NAN)));
        assert!(space_request_safe(Some(0.08)));
    }

    // Regression: PR DP review M4 — the 3-minute reclaim wait ran while the
    // pass held the depth partitions, blocking the archiver. It runs before
    // the first bucket, so a pass at its floor returns without writing
    // anything. (PR AA step 2, 2026-11-07: the all-night depth-partition hold
    // is gone; each flush takes the archive quiesce lock only after this
    // wait, which the source order below pins.)
    #[test]
    fn test_regression_m4_floor_wait_runs_before_the_first_bucket() {
        use std::sync::Arc;
        use std::sync::atomic::AtomicU32;
        let (dir, seq) = wal_with_refused_frames("m4-floor-before-hold", 1);
        let marks = Arc::new(DeferredDepth::new_for_tests());
        marks.note_shed(seq, ShedDepth::Inline);
        let sleeps = Arc::new(AtomicU32::new(0));
        let requests = Arc::new(AtomicU32::new(0));
        let (tx, rx) = std::sync::mpsc::channel();
        let (thread_marks, thread_dir) = (Arc::clone(&marks), dir.clone());
        let (thread_sleeps, thread_requests) = (Arc::clone(&sleeps), Arc::clone(&requests));
        std::thread::spawn(move || {
            let sleep = |d: Duration| {
                thread_sleeps.fetch_add(u32::try_from(d.as_secs()).unwrap_or(0), Ordering::Relaxed);
            };
            let request = || {
                thread_requests.fetch_add(1, Ordering::Relaxed);
            };
            let signals = PassSignals {
                now_secs_ist: &|| IN_WINDOW,
                lag_growing_tables: &|| 0,
                apply_lag: &|| Some(0),
                sink_suspect: &|| false,
                disk_free_fraction: &|_| Some(0.08),
                disk_free_bytes: &|_| Some(1024),
                request_space: &request,
                sleep: &sleep,
                copy_decisions: &|_, _| DayDecisions::default(),
            };
            let summary = run_after_close_pass(
                &mut DepthIngest::for_test(),
                &thread_marks,
                &thread_dir,
                &AtomicBool::new(false),
                &signals,
            );
            let _ = tx.send(summary);
        });
        let summary = rx
            .recv_timeout(Duration::from_secs(30))
            .expect("the pass must return at its floor");
        let src = include_str!("deferred_depth_pass.rs");
        let production = src.split("#[cfg(test)]").next().unwrap_or(src);
        let floor_at = production
            .find("disk_stays_low(signals, wal_dir, cancel)")
            .expect("the floor wait must exist");
        let lock_at = production
            .find("flush_quiesced(sink,")
            .expect("each flush must take the quiesce lock");
        assert!(
            floor_at < lock_at,
            "the floor wait runs before the first flush_quiesced lock (per flush since PR AA-G)"
        );
        assert_eq!(summary.stop, Some(PassStop::DiskFloor));
        assert_eq!(summary.rows_written, 0);
        assert_eq!(
            u64::from(sleeps.load(Ordering::Relaxed)),
            u64::from(AFTER_CLOSE_FLOOR_RECLAIM_WAIT_POLLS) * AFTER_CLOSE_PAUSE_SECS
        );
        assert!(requests.load(Ordering::Relaxed) >= 1);
        assert!(summary.retryable_left() >= 1);
        assert_eq!(marks.snapshot().marked_buckets().len(), 1, "still marked");
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn next_round_gap_secs_backs_off_only_when_a_round_made_no_progress() {
        let idle = PassSummary {
            buckets_carried: 1,
            ..PassSummary::default()
        };
        assert_eq!(next_round_gap_secs(&idle), AFTER_CLOSE_IDLE_ROUND_GAP_SECS);
        let progress = PassSummary {
            buckets_carried: 1,
            rows_written: 10,
            ..PassSummary::default()
        };
        assert_eq!(next_round_gap_secs(&progress), AFTER_CLOSE_ROUND_GAP_SECS);
        assert_eq!(
            next_round_gap_secs(&PassSummary::default()),
            AFTER_CLOSE_ROUND_GAP_SECS
        );
    }

    /// 2026-05-28 10:00:00 IST (a Thursday, inside the depth writer's open
    /// window) as a receipt, and a capture sequence at the same instant. A
    /// receipt outside the session is refused by the writer, which would make
    /// every row-count assertion here vacuous.
    fn in_session() -> (u64, i64) {
        let rx: i64 = 1_779_942_600 * 1_000_000_000;
        (u64::try_from(rx).unwrap() >> 17 << 17, rx)
    }

    /// A minimal well-formed Full-mode packet on IDX_I.
    fn full_packet(security_id: u32) -> Vec<u8> {
        let mut buf = vec![0u8; tickvault_common::constants::FULL_QUOTE_PACKET_SIZE];
        buf[0] = tickvault_common::constants::RESPONSE_CODE_FULL;
        buf[1..3].copy_from_slice(
            &(tickvault_common::constants::FULL_QUOTE_PACKET_SIZE as u16).to_le_bytes(),
        );
        buf[3] = 0;
        buf[4..8].copy_from_slice(&security_id.to_le_bytes());
        buf[8..12].copy_from_slice(&100.5f32.to_le_bytes());
        buf[14..18].copy_from_slice(&1_700_000_000u32.to_le_bytes());
        buf
    }

    /// The rewrite numbers packets exactly as the live append does: for a
    /// two-packet frame, the second packet's rows carry packet index 1.
    #[test]
    fn test_rewrite_inline_depth_matches_the_live_capture_seq_for_every_packet() {
        let mut frame = full_packet(13);
        frame.extend_from_slice(&full_packet(25));
        let (seq, rx) = in_session();

        let mut rewritten = DepthIngest::for_test();
        let rows = rewrite_inline_depth(
            &mut rewritten,
            &frame,
            seq,
            rx,
            &DayDecisions::default(),
            pass_counters(),
        );
        assert_eq!(rows, 20, "two packets x 5 levels x 2 sides");
        assert_eq!(
            rewritten.pending_rows(),
            20,
            "the rows must reach the writer, not be refused as out of window"
        );

        let mut live = DepthIngest::for_test();
        for (idx, sid) in [(0u32, 13u32), (1, 25)] {
            let packet = full_packet(sid);
            let Ok(ParsedFrame::TickWithDepth(tick, levels)) = dispatch_frame(&packet, rx) else {
                panic!("fixture must parse as a Full packet");
            };
            append_inline_depth(
                &mut live,
                &tick,
                &levels,
                rx,
                seq,
                idx,
                false,
                pass_counters(),
            );
        }
        assert_eq!(
            rewritten.pending_ilp(),
            live.pending_ilp(),
            "same rows, same capture_seq — a rewrite lands on the live rows"
        );
    }

    /// ITEM 57a (2026-10-13; replaces the 49e step 3 receipt-routing test):
    /// with array rows on, the after-close pass writes every frame to
    /// `market_depth_book`, both one received at or after the start instant
    /// and one received before it. Nothing reaches `market_depth`, and only
    /// the older frame counts as received before the switch.
    #[test]
    fn test_rewrite_inline_depth_goes_to_the_book_table_with_array_rows_on() {
        let frame = full_packet(13);
        let (seq, rx) = in_session();

        // Received at the start instant (post-switch).
        let mut post = DepthIngest::for_test_book_only(rx);
        assert!(!post.writes_pre_switch_to_book(rx));
        let rows = rewrite_inline_depth(
            &mut post,
            &frame,
            seq,
            rx,
            &DayDecisions::default(),
            pass_counters(),
        );
        assert_eq!(rows, 10, "5 levels x 2 sides, counted in levels");
        assert!(!post.pending_book_bytes().is_empty(), "array rows written");
        assert_eq!(
            post.book.as_ref().map(|b| b.levels.pending()),
            Some(0),
            "nothing on the level writer"
        );
        assert!(!post.pending_ilp().contains("market_depth,"));

        // Received before the start instant (pre-switch): still the book.
        let mut pre = DepthIngest::for_test_book_only(rx + 1);
        assert!(pre.writes_pre_switch_to_book(rx), "counted as pre-switch");
        assert!(pre.writes_book(rx, false), "routed to the book anyway");
        let rows = rewrite_inline_depth(
            &mut pre,
            &frame,
            seq,
            rx,
            &DayDecisions::default(),
            pass_counters(),
        );
        assert_eq!(rows, 10);
        assert!(!pre.pending_book_bytes().is_empty(), "array rows written");
        assert_eq!(
            pre.book.as_ref().map(|b| b.levels.pending()),
            Some(0),
            "a pre-switch frame must not reach the market_depth writer"
        );
        assert!(!pre.pending_ilp().contains("market_depth,"));
        assert_eq!(
            pre.pending_book_bytes(),
            post.pending_book_bytes(),
            "the same book rows whatever the receipt time"
        );

        // The lane's receipt routing is unchanged: the same pre-switch frame
        // on a non-book-only ingest still goes to the level writer.
        let mut lane = DepthIngest::for_test_book(rx + 1);
        assert!(!lane.writes_pre_switch_to_book(rx), "only book-only counts");
        let rows = rewrite_inline_depth(
            &mut lane,
            &frame,
            seq,
            rx,
            &DayDecisions::default(),
            pass_counters(),
        );
        assert_eq!(rows, 10);
        assert!(lane.pending_book_bytes().is_empty(), "no array row");
        assert!(lane.pending_ilp().contains("market_depth,"));
    }

    /// ITEM 57a: the pass builds its writer through `pass_depth_ingest`,
    /// which is book-only whenever there is an array-row instant, and the
    /// pass counts the pre-switch rows.
    #[test]
    fn test_the_pass_writer_is_book_only_with_an_array_row_instant() {
        let questdb = tickvault_common::config::QuestDbConfig {
            host: "127.0.0.1".to_string(),
            http_port: 9000,
            pg_port: 8812,
            ilp_port: 9009,
        };
        let since = 1_000_000;
        // Book-only: a frame from before the switch is counted as one the
        // pass moves into the book table; one at or after it is not.
        let sink = pass_depth_ingest(&questdb, Some(since));
        assert!(sink.writes_pre_switch_to_book(since - 1));
        assert!(!sink.writes_pre_switch_to_book(since));
        // No instant (array rows off): no book mode, so nothing counts.
        let sink = pass_depth_ingest(&questdb, None);
        assert!(!sink.writes_pre_switch_to_book(since - 1));
        assert!(!DepthIngest::for_test().writes_pre_switch_to_book(0));
    }

    /// Regression, B1 review (2026-11-13): with the writer's table not keyed,
    /// a round reads no segment and hands the writer no row (so nothing is
    /// rescued to the depth spill), keeps every mark, and asks for the idle
    /// gap; a second round does the same. Before, each 60 s round re-read the
    /// bucket and spilled the same rows again, all night.
    #[test]
    fn test_regression_table_keyed_false_carries_every_bucket_without_writing() {
        let dir = std::env::temp_dir().join(format!(
            "tv-deferred-pass-unkeyed-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let (seq, rx) = in_session();
        {
            let wal = tickvault_storage::ws_frame_spill::WsFrameSpill::new(&dir).expect("wal");
            wal.append_with_seq_at(
                WsType::LiveFeed,
                full_packet(13),
                seq,
                rx,
                WalEndpoint::MainFeed,
            );
            wal.shutdown(Duration::from_secs(5));
        }
        let marks = DeferredDepth::new_for_tests();
        marks.note_shed(seq, ShedDepth::Inline);
        let sleep = |_: Duration| {};
        let signals = PassSignals {
            now_secs_ist: &|| IN_WINDOW,
            lag_growing_tables: &|| 0,
            apply_lag: &|| Some(0),
            sink_suspect: &|| false,
            disk_free_fraction: &|_| Some(HEALTHY_FREE),
            disk_free_bytes: &|_| Some(u64::MAX),
            request_space: &|| {},
            sleep: &sleep,
            copy_decisions: &|_, _| DayDecisions::default(),
        };
        let cancel = AtomicBool::new(false);
        let mut sink = DepthIngest::for_test();
        PASS_TABLE_KEYED_FOR_TEST.with(|k| k.set(Some(false)));
        for round in 0..2 {
            let summary = run_after_close_pass(&mut sink, &marks, &dir, &cancel, &signals);
            assert_eq!(summary.rows_written, 0, "round {round}: nothing re-read");
            assert_eq!(
                sink.pending_rows(),
                0,
                "round {round}: no row reached the writer"
            );
            assert_eq!(summary.buckets_cleared, 0);
            assert_eq!(summary.buckets_carried, 1);
            assert_eq!(
                next_round_gap_secs(&summary),
                AFTER_CLOSE_IDLE_ROUND_GAP_SECS
            );
            assert!(
                !marks.snapshot().is_empty(),
                "round {round}: the mark stays"
            );
        }
        PASS_TABLE_KEYED_FOR_TEST.with(|k| k.set(None));
        assert!(sink.table_keyed(), "an unarmed gate reads keyed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The verdicts of `(sequence, dropped)` pairs.
    fn decided(verdicts: Vec<(u64, bool)>) -> DayDecisions {
        let mut out = DayDecisions::default();
        out.add(&tickvault_storage::copy_decisions::DecodedFile {
            verdicts,
            ..Default::default()
        });
        out
    }

    /// Quote 68 step 5: the packet whose copy the drain dropped is not written
    /// back; a kept one and one with no verdict are.
    #[test]
    fn test_rewrite_inline_depth_skips_the_copy_the_drain_dropped() {
        let mut frame = full_packet(13);
        frame.extend_from_slice(&full_packet(25));
        let (seq, rx) = in_session();
        let rows = |copies: &DayDecisions| {
            let mut sink = DepthIngest::for_test();
            rewrite_inline_depth(&mut sink, &frame, seq, rx, copies, pass_counters())
        };
        assert_eq!(rows(&decided(vec![(seq, false), (seq + 1, true)])), 10);
        assert_eq!(rows(&decided(vec![(seq, true), (seq + 1, true)])), 0);
        assert_eq!(rows(&DayDecisions::default()), 20, "no verdict: both");
    }

    /// A shed bucket that holds both copies of one packet gives one stored
    /// row per side and level: the pass asks for the bucket's own verdicts.
    #[test]
    fn test_regression_a_shed_bucket_with_a_dropped_copy_writes_one_copy() {
        for (known, want) in [(true, 10), (false, 20)] {
            let dir = std::env::temp_dir().join(format!(
                "tv-deferred-pass-copies-{known}-{}-{}",
                std::process::id(),
                chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let (seq, rx) = in_session();
            let second = seq + (1 << 17);
            {
                let wal = tickvault_storage::ws_frame_spill::WsFrameSpill::new(&dir).expect("wal");
                for copy in [seq, second] {
                    wal.append_with_seq_at(
                        WsType::LiveFeed,
                        full_packet(13),
                        copy,
                        rx,
                        WalEndpoint::MainFeed,
                    );
                }
                wal.shutdown(Duration::from_secs(5));
            }
            let marks = DeferredDepth::new_for_tests();
            marks.note_shed(seq, ShedDepth::Inline);
            let verdicts = |first: u64, last: u64| {
                assert!((first..=last).contains(&seq) && (first..=last).contains(&second));
                if known {
                    decided(vec![(seq, false), (second, true)])
                } else {
                    DayDecisions::default()
                }
            };
            let signals = PassSignals {
                now_secs_ist: &|| IN_WINDOW,
                lag_growing_tables: &|| 0,
                apply_lag: &|| Some(0),
                sink_suspect: &|| false,
                disk_free_fraction: &|_| Some(HEALTHY_FREE),
                disk_free_bytes: &|_| Some(u64::MAX),
                request_space: &|| {},
                sleep: &|_| {},
                copy_decisions: &verdicts,
            };
            let summary = run_after_close_pass(
                &mut DepthIngest::for_test(),
                &marks,
                &dir,
                &AtomicBool::new(false),
                &signals,
            );
            assert_eq!(summary.rows_written, want, "verdicts known: {known}");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// A shed frame's depth is written back; a frame outside the bucket is
    /// not; the mark clears only after a healthy settle.
    #[test]
    fn after_close_pass_writes_depth_only_and_clears_after_a_healthy_settle() {
        let dir = std::env::temp_dir().join(format!(
            "tv-deferred-pass-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let (seq, rx) = in_session();
        {
            let wal = tickvault_storage::ws_frame_spill::WsFrameSpill::new(&dir).expect("wal");
            wal.append_with_seq_at(
                WsType::LiveFeed,
                full_packet(13),
                seq,
                rx,
                WalEndpoint::MainFeed,
            );
            // A frame in a much later bucket: must not be rewritten.
            wal.append_with_seq_at(
                WsType::LiveFeed,
                full_packet(25),
                seq + (10u64 << DEFERRED_BUCKET_SHIFT),
                rx,
                WalEndpoint::MainFeed,
            );
            wal.shutdown(Duration::from_secs(5));
        }
        let marks = DeferredDepth::new_for_tests();
        marks.note_shed(seq, ShedDepth::Inline);

        let slept = Cell::new(0u64);
        let sleep = |d: Duration| slept.set(slept.get() + d.as_secs());
        let signals = PassSignals {
            now_secs_ist: &|| IN_WINDOW,
            lag_growing_tables: &|| 0,
            apply_lag: &|| Some(0),
            sink_suspect: &|| false,
            disk_free_fraction: &|_| Some(HEALTHY_FREE),
            disk_free_bytes: &|_| Some(u64::MAX),
            request_space: &|| {},
            sleep: &sleep,
            copy_decisions: &|_, _| DayDecisions::default(),
        };
        let cancel = AtomicBool::new(false);
        let mut sink = DepthIngest::for_test();
        let summary = run_after_close_pass(&mut sink, &marks, &dir, &cancel, &signals);

        // `for_test` has no QuestDB: its flush fails, so the bucket must be
        // CARRIED, never cleared on a write it could not prove.
        assert_eq!(summary.buckets_cleared, 0);
        assert_eq!(summary.buckets_carried, 1);
        assert_eq!(
            summary.rows_written, 10,
            "only the shed frame's 10 inline rows"
        );
        assert!(
            !marks.snapshot().is_empty(),
            "a failed flush keeps the mark"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Regression: 2026-11-08 (PR RD, RD-3). A replay batch whose depth rows
    // landed nowhere is now confirmed (its segment moves to `archive/`) once
    // the lost range is marked with `defer_lost_range`. The after-close pass
    // must still find that segment in `archive/` and write the depth rows
    // back from it, or the deferral would be a loss.
    #[test]
    fn test_regression_rd3_pass_rewrites_a_lost_depth_range_from_an_archived_segment() {
        let dir = std::env::temp_dir().join(format!(
            "tv-deferred-pass-rd3-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let (seq, rx) = in_session();
        {
            let wal = tickvault_storage::ws_frame_spill::WsFrameSpill::new(&dir).expect("wal");
            wal.append_with_seq_at(
                WsType::LiveFeed,
                full_packet(13),
                seq,
                rx,
                WalEndpoint::MainFeed,
            );
            wal.shutdown(Duration::from_secs(5));
        }
        // What the replay confirm does once the ack says LandedDepthDeferred.
        let archive = dir.join("archive");
        std::fs::create_dir_all(&archive).unwrap();
        let mut moved = 0;
        for entry in std::fs::read_dir(&dir).unwrap().flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("wal") {
                std::fs::rename(&path, archive.join(entry.file_name())).unwrap();
                moved += 1;
            }
        }
        assert!(moved >= 1, "the segment is archived");

        // What the depth writer does when the batch's write and rescue fail.
        let marks = DeferredDepth::new_for_tests();
        assert!(marks.defer_lost_range(seq, seq));

        let signals = PassSignals {
            now_secs_ist: &|| IN_WINDOW,
            lag_growing_tables: &|| 0,
            apply_lag: &|| Some(0),
            sink_suspect: &|| false,
            disk_free_fraction: &|_| Some(HEALTHY_FREE),
            disk_free_bytes: &|_| Some(u64::MAX),
            request_space: &|| {},
            sleep: &|_| {},
            copy_decisions: &|_, _| DayDecisions::default(),
        };
        let summary = run_after_close_pass(
            &mut DepthIngest::for_test(),
            &marks,
            &dir,
            &AtomicBool::new(false),
            &signals,
        );
        assert_eq!(
            summary.rows_written, 10,
            "the five inline levels a side of the archived frame are written back"
        );
        // `for_test` has no QuestDB: the bucket is carried, never cleared on a
        // write it could not prove, so the archived segment stays protected.
        assert_eq!(summary.buckets_cleared, 0);
        assert!(!marks.snapshot().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Regression: PR RD review finding 1 (2026-11-08). A replayed backlog
    // bucket is days old; an unreadable neighbour (an empty segment written
    // after the archived one) makes it `uncertain`. Before the fix the pass
    // released it as lost on its FIRST visit without reading the readable
    // archived segment that holds the rows, and cleared the mark. It must
    // write those rows back first.
    #[test]
    fn test_regression_expired_uncertain_bucket_is_written_back_from_its_readable_segment() {
        let dir = std::env::temp_dir().join(format!(
            "tv-deferred-pass-rd-uncertain-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        // 2026-05-28: far past UNCERTAIN_CARRY_MAX_DAYS.
        let (seq, rx) = in_session();
        assert!(bucket_age_days(seq >> DEFERRED_BUCKET_SHIFT) > UNCERTAIN_CARRY_MAX_DAYS);
        {
            let wal = tickvault_storage::ws_frame_spill::WsFrameSpill::new(&dir).expect("wal");
            wal.append_with_seq_at(
                WsType::LiveFeed,
                full_packet(13),
                seq,
                rx,
                WalEndpoint::MainFeed,
            );
            wal.shutdown(Duration::from_secs(5));
        }
        let archive = dir.join("archive");
        std::fs::create_dir_all(&archive).unwrap();
        for entry in std::fs::read_dir(&dir).unwrap().flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("wal") {
                std::fs::rename(&path, archive.join(entry.file_name())).unwrap();
            }
        }
        // The unreadable neighbour, sorting after the archived segment.
        std::fs::write(archive.join("zz-empty-neighbour.wal"), b"").unwrap();
        let spans = deferred_segment_spans(&dir).unwrap();
        let bucket = segments_for_bucket(&spans, seq >> DEFERRED_BUCKET_SHIFT);
        assert!(
            bucket.uncertain,
            "the empty neighbour makes the bucket uncertain"
        );
        assert_eq!(bucket.paths.len(), 1, "the archived segment is readable");

        let marks = DeferredDepth::new_for_tests();
        assert!(marks.defer_lost_range(seq, seq));
        let signals = PassSignals {
            now_secs_ist: &|| IN_WINDOW,
            lag_growing_tables: &|| 0,
            apply_lag: &|| Some(0),
            sink_suspect: &|| false,
            disk_free_fraction: &|_| Some(HEALTHY_FREE),
            disk_free_bytes: &|_| Some(u64::MAX),
            request_space: &|| {},
            sleep: &|_| {},
            copy_decisions: &|_, _| DayDecisions::default(),
        };
        let summary = run_after_close_pass(
            &mut DepthIngest::for_test(),
            &marks,
            &dir,
            &AtomicBool::new(false),
            &signals,
        );
        assert_eq!(
            summary.rows_written, 10,
            "the readable archived segment is read before the bucket is released"
        );
        // `for_test` cannot flush, so the bucket is carried and its mark kept;
        // the old code cleared it unread.
        assert_eq!(summary.buckets_cleared, 0);
        assert!(!marks.snapshot().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Cancellation stops the pass before it touches a bucket.
    #[test]
    fn test_run_after_close_pass_cancelled_touches_nothing() {
        let marks = DeferredDepth::new_for_tests();
        marks.note_shed(1_780_000_000_000_000_000u64, ShedDepth::Inline);
        let signals = PassSignals {
            now_secs_ist: &|| IN_WINDOW,
            lag_growing_tables: &|| 0,
            apply_lag: &|| Some(0),
            sink_suspect: &|| false,
            disk_free_fraction: &|_| Some(HEALTHY_FREE),
            disk_free_bytes: &|_| Some(u64::MAX),
            request_space: &|| {},
            sleep: &|_| {},
            copy_decisions: &|_, _| DayDecisions::default(),
        };
        let cancel = AtomicBool::new(true);
        let mut sink = DepthIngest::for_test();
        let summary =
            run_after_close_pass(&mut sink, &marks, &std::env::temp_dir(), &cancel, &signals);
        assert_eq!(summary.stop, Some(PassStop::Cancelled));
        assert_eq!(summary.buckets_cleared, 0);
        assert!(!marks.snapshot().is_empty());
    }

    /// A pass started outside the window does nothing.
    #[test]
    fn test_run_after_close_pass_outside_the_window_touches_nothing() {
        let marks = DeferredDepth::new_for_tests();
        marks.note_shed(1_780_000_000_000_000_000u64, ShedDepth::Dedicated);
        let signals = PassSignals {
            now_secs_ist: &|| AFTER_CLOSE_DEPTH_STOP_SECS_IST,
            lag_growing_tables: &|| 0,
            apply_lag: &|| Some(0),
            sink_suspect: &|| false,
            disk_free_fraction: &|_| Some(HEALTHY_FREE),
            disk_free_bytes: &|_| Some(u64::MAX),
            request_space: &|| {},
            sleep: &|_| {},
            copy_decisions: &|_, _| DayDecisions::default(),
        };
        let cancel = AtomicBool::new(false);
        let mut sink = DepthIngest::for_test();
        let summary =
            run_after_close_pass(&mut sink, &marks, &std::env::temp_dir(), &cancel, &signals);
        assert_eq!(summary.stop, Some(PassStop::Deadline));
        assert!(!marks.snapshot().is_empty());
    }

    /// Writes one shed Full frame whose receipt is OUTSIDE the session: the
    /// writer refuses its rows by design, so the flush has nothing to send and
    /// succeeds — which lets these tests reach the settle-and-clear step
    /// without a QuestDB.
    fn wal_with_one_refused_frame(tag: &str) -> (std::path::PathBuf, u64) {
        wal_with_refused_frames(tag, 1)
    }

    /// [`wal_with_one_refused_frame`] with `buckets` frames, one in each of
    /// that many consecutive deferred buckets. Returns the first frame's
    /// sequence; frame `i` is at `seq + (i << DEFERRED_BUCKET_SHIFT)`.
    fn wal_with_refused_frames(tag: &str, buckets: u64) -> (std::path::PathBuf, u64) {
        let dir = std::env::temp_dir().join(format!(
            "tv-deferred-{tag}-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let rx: i64 = 1_780_000_000 * 1_000_000_000; // 01:56 IST
        let seq = u64::try_from(rx).unwrap() >> 17 << 17;
        let wal = tickvault_storage::ws_frame_spill::WsFrameSpill::new(&dir).expect("wal");
        for i in 0..buckets {
            wal.append_with_seq_at(
                WsType::LiveFeed,
                full_packet(13),
                seq + (i << DEFERRED_BUCKET_SHIFT),
                rx,
                WalEndpoint::MainFeed,
            );
        }
        wal.shutdown(Duration::from_secs(5));
        (dir, seq)
    }

    /// A clean flush plus a healthy settle clears the mark.
    #[test]
    fn deferred_mark_clears_after_a_healthy_settle() {
        let (dir, seq) = wal_with_one_refused_frame("healthy");
        let marks = DeferredDepth::new_for_tests();
        marks.note_shed(seq, ShedDepth::Inline);
        let clock = Cell::new(IN_WINDOW);
        let sleep = |d: Duration| clock.set(clock.get() + d.as_secs());
        let signals = PassSignals {
            now_secs_ist: &|| clock.get(),
            lag_growing_tables: &|| 0,
            apply_lag: &|| Some(0),
            sink_suspect: &|| false,
            disk_free_fraction: &|_| Some(HEALTHY_FREE),
            disk_free_bytes: &|_| Some(u64::MAX),
            request_space: &|| {},
            sleep: &sleep,
            copy_decisions: &|_, _| DayDecisions::default(),
        };
        let summary = run_after_close_pass(
            &mut DepthIngest::for_test(),
            &marks,
            &dir,
            &AtomicBool::new(false),
            &signals,
        );
        assert_eq!(summary.buckets_cleared, 1);
        assert!(marks.snapshot().is_empty());
        assert!(
            clock.get() >= IN_WINDOW + AFTER_CLOSE_SETTLE.as_secs(),
            "it waited to settle"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Two segments, A holding a frame at `seq` and B (the newest, so with
    /// no upper bound) holding one three buckets later, each written by its
    /// own WAL so B is a separate file. Both frames are outside the session
    /// (01:56 IST), so the pass writes nothing and its flush succeeds.
    fn wal_with_two_segments(tag: &str) -> (std::path::PathBuf, u64, u64) {
        let (dir, seq) = wal_with_one_refused_frame(tag);
        let later = seq + (3u64 << DEFERRED_BUCKET_SHIFT);
        let rx: i64 = 1_780_000_000 * 1_000_000_000;
        {
            let wal = tickvault_storage::ws_frame_spill::WsFrameSpill::new(&dir).expect("wal");
            wal.append_with_seq_at(
                WsType::LiveFeed,
                full_packet(13),
                later,
                rx,
                WalEndpoint::MainFeed,
            );
            wal.shutdown(Duration::from_secs(5));
        }
        (dir, seq, later)
    }

    /// Plan item W2 (2026-10-27): an overflow whose height is below the
    /// newest segment is cleared once every segment reaching the height is
    /// swept. Before, the newest segment (no upper bound) marked every sweep
    /// incomplete, so the overflow never cleared and pinned every later
    /// segment for good. An unknown height still reaches the newest segment
    /// and stays set.
    #[test]
    fn test_regression_pass_clears_an_overflow_below_the_newest_segment() {
        use tickvault_storage::wal_deferred_depth::DeferredDepthSnapshot;
        let (dir, seq, later) = wal_with_two_segments("w2-overflow");
        let spans = deferred_segment_spans(&dir).expect("listable");
        assert_eq!(spans.len(), 2, "two segments: {spans:?}");
        assert!(spans[1].hi.is_none(), "the newest has no upper bound");
        let height = (((seq >> DEFERRED_BUCKET_SHIFT) + 1) << DEFERRED_BUCKET_SHIFT) - 1;
        assert!(height < later);
        let run = |overflow_high_seq: u64| {
            let marks = DeferredDepth::new_for_tests();
            marks.seed(&DeferredDepthSnapshot {
                overflowed: true,
                overflow_high_seq,
                ..Default::default()
            });
            let clock = Cell::new(IN_WINDOW);
            let sleep = |d: Duration| clock.set(clock.get() + d.as_secs());
            let signals = PassSignals {
                now_secs_ist: &|| clock.get(),
                lag_growing_tables: &|| 0,
                apply_lag: &|| Some(0),
                sink_suspect: &|| false,
                disk_free_fraction: &|_| Some(HEALTHY_FREE),
                disk_free_bytes: &|_| Some(u64::MAX),
                request_space: &|| {},
                sleep: &sleep,
                copy_decisions: &|_, _| DayDecisions::default(),
            };
            let summary = run_after_close_pass(
                &mut DepthIngest::for_test(),
                &marks,
                &dir,
                &AtomicBool::new(false),
                &signals,
            );
            assert!(summary.stop.is_none(), "{summary:?}");
            marks.snapshot().overflowed
        };
        assert!(!run(height), "a known height below B: swept and cleared");
        assert!(run(u64::MAX), "an unknown height reaches B: kept");
        assert!(run(later), "a height reaching B: kept");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Regression: 2026-10-13 (DA-13d), reworked for PR AA step 2 — the pass
    // wrote depth rows back while the partition archiver could be between a
    // recount and a DROP of the same partition. The archiver now holds every
    // hour whose frames still carry a mark, so the marks must stay set
    // through the writes AND the settle and be cleared only at the end; and
    // the pass must no longer take an all-night hold on every depth
    // partition.
    #[test]
    fn test_regression_da13d_marks_stay_set_through_the_settle_and_no_all_night_hold() {
        let src = include_str!("deferred_depth_pass.rs");
        let production = src.split("#[cfg(test)]").next().unwrap_or(src);
        assert!(
            !production.contains("hold_depth_partitions_for_rewrite"),
            "the all-night depth-partition hold must not come back"
        );
        let (dir, seq) = wal_with_one_refused_frame("gate");
        let marks = DeferredDepth::new_for_tests();
        marks.note_shed(seq, ShedDepth::Inline);
        let clock = Cell::new(IN_WINDOW);
        let settle_slices = Cell::new(0u64);
        let marked_during_settle = Cell::new(Some(true));
        let sleep = |d: Duration| {
            if d == AFTER_CLOSE_SETTLE_SLICE {
                settle_slices.set(settle_slices.get() + 1);
                let marked = !marks.snapshot().marked_buckets().is_empty();
                if !marked {
                    marked_during_settle.set(Some(false));
                }
            }
            clock.set(clock.get() + d.as_secs());
        };
        let signals = PassSignals {
            now_secs_ist: &|| clock.get(),
            lag_growing_tables: &|| 0,
            apply_lag: &|| Some(0),
            sink_suspect: &|| false,
            disk_free_fraction: &|_| Some(HEALTHY_FREE),
            disk_free_bytes: &|_| Some(u64::MAX),
            request_space: &|| {},
            sleep: &sleep,
            copy_decisions: &|_, _| DayDecisions::default(),
        };
        let summary = run_after_close_pass(
            &mut DepthIngest::for_test(),
            &marks,
            &dir,
            &AtomicBool::new(false),
            &signals,
        );
        assert_eq!(summary.buckets_cleared, 1);
        assert_eq!(settle_slices.get(), AFTER_CLOSE_SETTLE.as_secs());
        assert_eq!(
            marked_during_settle.get(),
            Some(true),
            "the archiver could copy the hour while the pass settles"
        );
        assert!(
            marks.snapshot().marked_buckets().is_empty(),
            "the marks are cleared at the end of the pass"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A lagging QuestDB after the writes means the acks are not proof: the
    /// mark stays for the next pass, and the pass still ends by the deadline.
    #[test]
    fn deferred_mark_clears_only_after_ack_on_a_healthy_database() {
        let (dir, seq) = wal_with_one_refused_frame("lagging");
        let marks = DeferredDepth::new_for_tests();
        marks.note_shed(seq, ShedDepth::Inline);
        let clock = Cell::new(IN_WINDOW);
        let settling = Cell::new(false);
        let sleep = |d: Duration| {
            if d == AFTER_CLOSE_SETTLE_SLICE {
                settling.set(true);
            }
            // Wraps at midnight like the real IST clock: the window does.
            clock.set((clock.get() + d.as_secs()) % 86_400);
        };
        let signals = PassSignals {
            now_secs_ist: &|| clock.get(),
            // Healthy while writing, lagging from the settle onwards.
            lag_growing_tables: &|| u32::from(settling.get()),
            apply_lag: &|| Some(0),
            sink_suspect: &|| false,
            disk_free_fraction: &|_| Some(HEALTHY_FREE),
            disk_free_bytes: &|_| Some(u64::MAX),
            request_space: &|| {},
            sleep: &sleep,
            copy_decisions: &|_, _| DayDecisions::default(),
        };
        let summary = run_after_close_pass(
            &mut DepthIngest::for_test(),
            &marks,
            &dir,
            &AtomicBool::new(false),
            &signals,
        );
        assert_eq!(summary.buckets_cleared, 0);
        assert_eq!(summary.buckets_carried, 1);
        assert!(
            !marks.snapshot().is_empty(),
            "the mark survives an unhealthy settle"
        );
        let bound = AFTER_CLOSE_DEPTH_STOP_SECS_IST + AFTER_CLOSE_SETTLE.as_secs();
        assert!(
            (bound..=bound + AFTER_CLOSE_PAUSE.as_secs()).contains(&clock.get()),
            "the settle wait is bounded by the MORNING deadline: {}",
            clock.get()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression, 2026-10-12 (MEASURED on the box): the disk shed turned on
    /// at 09:52 IST at 80% used and never turned off, because inline depth
    /// restores only above 28% free. The pass paused on the shed from 15:55 to
    /// 17:15 and wrote nothing (`rows=0`, `cleared=0`, `stop=Deadline`), so the
    /// pinned segments it alone can release kept filling the disk.
    ///
    /// Here the disk sits at 15% free (the day's reading), where the disk
    /// shed is on and stays on, and QuestDB is healthy: the pass must run,
    /// settle and clear the bucket, not wait out the window.
    #[test]
    fn test_regression_deferred_pass_runs_while_the_disk_shed_is_on() {
        use tickvault_common::ingest_shed::{ShedLevel, decide_shed_level};
        const DAY_FREE: f64 = 0.15;
        // Precondition: at this free fraction the disk shed is ON and holds.
        assert_eq!(
            decide_shed_level(ShedLevel::InlineDepth, DAY_FREE, true),
            ShedLevel::InlineDepth,
            "the fixture must reproduce a disk-held inline shed"
        );

        let (dir, seq) = wal_with_one_refused_frame("disk-shed");
        let marks = DeferredDepth::new_for_tests();
        marks.note_shed(seq, ShedDepth::Inline);
        let clock = Cell::new(IN_WINDOW);
        let sleep = |d: Duration| clock.set(clock.get() + d.as_secs());
        let signals = PassSignals {
            now_secs_ist: &|| clock.get(),
            lag_growing_tables: &|| 0,
            apply_lag: &|| Some(0),
            sink_suspect: &|| false,
            disk_free_fraction: &|_| Some(DAY_FREE),
            disk_free_bytes: &|_| Some(u64::MAX),
            request_space: &|| {},
            sleep: &sleep,
            copy_decisions: &|_, _| DayDecisions::default(),
        };
        let summary = run_after_close_pass(
            &mut DepthIngest::for_test(),
            &marks,
            &dir,
            &AtomicBool::new(false),
            &signals,
        );
        assert_eq!(summary.stop, None, "the pass must not wait out the window");
        assert_eq!(summary.buckets_cleared, 1);
        assert!(marks.snapshot().is_empty(), "the mark is released");
        assert!(
            clock.get() < IN_WINDOW + AFTER_CLOSE_SETTLE.as_secs() + AFTER_CLOSE_PAUSE.as_secs(),
            "no pause before the bucket: only the settle elapsed"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The disk floor sits above the point where pinned segments are deleted
    /// as a loss, and below the inline shed threshold, so a disk-only inline
    /// shed never stops the pass on its own.
    #[test]
    fn test_disk_floor_sits_between_the_pinned_delete_floor_and_the_inline_shed() {
        let gib: u64 = 1024 * 1024 * 1024;
        let total: u64 = 150 * 1_000_000_000;
        let floor = after_close_floor_bytes(total);
        // APPROVED: test ratio of byte counts
        #[allow(clippy::cast_precision_loss)]
        let floor_fraction = floor as f64 / total as f64;
        assert!(
            floor_fraction > tickvault_storage::ws_frame_spill::WAL_PINNED_DISK_FLOOR_FREE_FRACTION
        );
        assert!(floor_fraction < tickvault_common::ingest_shed::SHED_INLINE_DEPTH_BELOW_FREE);
        let plenty = Some(u64::MAX);
        assert!(!disk_below_pass_floor(Some(0.15), plenty));
        assert!(
            disk_below_pass_floor(Some(0.05), plenty),
            "at the pinned line"
        );
        assert!(disk_below_pass_floor(Some(0.0), plenty));
        // Unmeasured or nonsense reads as low: never add rows blind.
        assert!(disk_below_pass_floor(None, plenty));
        assert!(disk_below_pass_floor(Some(f64::NAN), plenty));
        assert!(disk_below_pass_floor(Some(0.5), None));
        // The byte floor binds: 20 GiB free on a 40 GiB volume is above the
        // 10 GiB minimum; 9 GiB free on a 18 GiB volume is below it.
        assert!(!disk_below_pass_floor(Some(0.5), Some(20 * gib)));
        assert!(disk_below_pass_floor(Some(0.5), Some(9 * gib)));
    }

    // Regression: 2026-11-05 (PR DP-7) then PR DP review M5 — the floor on
    // the 150 GB root is about 16 GiB: 12.9 GB free (where the disk sat all
    // night on 5 Nov) is below it, 20 GB free is above it.
    #[test]
    fn test_regression_dp7_m5_the_floor_on_150_gb() {
        let total: u64 = 150 * 1_000_000_000;
        // APPROVED: test ratio of byte counts
        #[allow(clippy::cast_precision_loss)]
        let at = |free: u64| disk_below_pass_floor(Some(free as f64 / total as f64), Some(free));
        assert!(at(12_900_000_000), "12.9 GB is below one rewrite above 5%");
        assert!(!at(20_000_000_000));
        const {
            assert!(AFTER_CLOSE_FLOOR_RECLAIM_WAIT_POLLS >= 12);
        }
    }
    /// PR DP-4/DP-7: a low disk asks for a reclaim and waits; a reclaim that
    /// frees space lets the pass go on instead of stopping.
    #[test]
    fn test_disk_stays_low_waits_for_a_reclaim_and_resumes() {
        // 8% free (above the 5% pinned line, so asking is safe) with 1 KiB
        // free reads below the floor; u64::MAX free bytes reads above it.
        let probes = Cell::new(0u32);
        let bytes = |_: &Path| {
            probes.set(probes.get() + 1);
            if probes.get() <= 3 {
                Some(1024)
            } else {
                Some(u64::MAX)
            }
        };
        let slept_secs = Cell::new(0u64);
        let sleep = |d: Duration| {
            assert_eq!(d, AFTER_CLOSE_SETTLE_SLICE);
            slept_secs.set(slept_secs.get() + d.as_secs());
        };
        let requests = Cell::new(0u32);
        let request = || requests.set(requests.get() + 1);
        let signals = PassSignals {
            now_secs_ist: &|| IN_WINDOW,
            lag_growing_tables: &|| 0,
            apply_lag: &|| Some(0),
            sink_suspect: &|| false,
            disk_free_fraction: &|_| Some(0.08),
            disk_free_bytes: &bytes,
            request_space: &request,
            sleep: &sleep,
            copy_decisions: &|_, _| DayDecisions::default(),
        };
        let dir = std::env::temp_dir();
        assert!(!disk_stays_low(&signals, &dir, &AtomicBool::new(false)));
        assert_eq!(
            slept_secs.get(),
            3 * AFTER_CLOSE_PAUSE_SECS,
            "waited three pauses for the reclaim"
        );
        assert_eq!(requests.get(), 1, "asked for space once before waiting");
        // Never recovers: waits the full budget, then reports low.
        let low = PassSignals {
            disk_free_bytes: &|_| Some(1024),
            ..signals
        };
        slept_secs.set(0);
        assert!(disk_stays_low(&low, &dir, &AtomicBool::new(false)));
        assert_eq!(
            slept_secs.get(),
            u64::from(AFTER_CLOSE_FLOOR_RECLAIM_WAIT_POLLS) * AFTER_CLOSE_PAUSE_SECS
        );
        // Cancellation ends the wait at once.
        slept_secs.set(0);
        assert!(disk_stays_low(&low, &dir, &AtomicBool::new(true)));
        assert_eq!(slept_secs.get(), 0);
        // PR DP review M5: at or below the 5% pinned line nothing is asked
        // for (the sweep would delete this pass's pinned segments) and the
        // pass does not wait.
        let pinned = PassSignals {
            disk_free_fraction: &|_| Some(0.04),
            ..low
        };
        requests.set(0);
        assert!(disk_stays_low(&pinned, &dir, &AtomicBool::new(false)));
        assert_eq!(slept_secs.get(), 0);
        assert_eq!(requests.get(), 0);
        // Healthy: no wait at all, and nothing asked for.
        let healthy = PassSignals {
            disk_free_fraction: &|_| Some(HEALTHY_FREE),
            disk_free_bytes: &|_| Some(u64::MAX),
            ..low
        };
        assert!(!disk_stays_low(&healthy, &dir, &AtomicBool::new(false)));
        assert_eq!(slept_secs.get(), 0);
        assert_eq!(requests.get(), 0);
    }

    /// Two marked buckets; the disk falls below the floor after the first.
    /// The pass stops (counted), still settles and releases the finished
    /// bucket, and keeps the second marked for the next evening.
    #[test]
    fn test_deferred_pass_stops_at_the_disk_floor_and_releases_finished_buckets() {
        let (dir, seq) = wal_with_refused_frames("disk-floor", 2);
        let seq2 = seq + (1u64 << DEFERRED_BUCKET_SHIFT);
        let marks = DeferredDepth::new_for_tests();
        marks.note_shed(seq, ShedDepth::Inline);
        marks.note_shed(seq2, ShedDepth::Inline);
        assert_eq!(marks.snapshot().marked_buckets().len(), 2);

        // Probe 1 is the pre-hold floor check (PR DP review M4), 2 the first
        // bucket's pacing check; from 3 on the disk is low.
        let probes = Cell::new(0u32);
        let disk = |_: &Path| {
            probes.set(probes.get() + 1);
            if probes.get() <= 2 {
                Some(HEALTHY_FREE)
            } else {
                Some(0.01)
            }
        };
        let clock = Cell::new(IN_WINDOW);
        let sleep = |d: Duration| clock.set(clock.get() + d.as_secs());
        let signals = PassSignals {
            now_secs_ist: &|| clock.get(),
            lag_growing_tables: &|| 0,
            apply_lag: &|| Some(0),
            sink_suspect: &|| false,
            disk_free_fraction: &disk,
            disk_free_bytes: &|_| Some(u64::MAX),
            request_space: &|| {},
            sleep: &sleep,
            copy_decisions: &|_, _| DayDecisions::default(),
        };
        let summary = run_after_close_pass(
            &mut DepthIngest::for_test(),
            &marks,
            &dir,
            &AtomicBool::new(false),
            &signals,
        );
        assert_eq!(summary.stop, Some(PassStop::DiskFloor));
        assert_eq!(
            summary.buckets_cleared, 1,
            "the finished bucket is released"
        );
        let left = marks.snapshot().marked_buckets();
        assert_eq!(left.len(), 1, "the unfinished bucket stays marked");
        assert_eq!(left[0].0, seq2 >> DEFERRED_BUCKET_SHIFT);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A disk below the floor from the start touches nothing.
    #[test]
    fn test_deferred_pass_below_the_disk_floor_touches_nothing() {
        let (dir, seq) = wal_with_one_refused_frame("disk-low");
        let marks = DeferredDepth::new_for_tests();
        marks.note_shed(seq, ShedDepth::Inline);
        let signals = PassSignals {
            now_secs_ist: &|| IN_WINDOW,
            lag_growing_tables: &|| 0,
            apply_lag: &|| Some(0),
            sink_suspect: &|| false,
            disk_free_fraction: &|_| None,
            disk_free_bytes: &|_| Some(u64::MAX),
            request_space: &|| {},
            sleep: &|_| {},
            copy_decisions: &|_, _| DayDecisions::default(),
        };
        let summary = run_after_close_pass(
            &mut DepthIngest::for_test(),
            &marks,
            &dir,
            &AtomicBool::new(false),
            &signals,
        );
        assert_eq!(summary.stop, Some(PassStop::DiskFloor));
        assert_eq!(summary.rows_written, 0);
        assert_eq!(summary.buckets_cleared, 0);
        assert!(!marks.snapshot().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn endpoint_matches_only_the_shed_kind() {
        let inline = ShedDepth::Inline as u8;
        let dedicated = ShedDepth::Dedicated as u8;
        assert!(endpoint_matches(WalEndpoint::MainFeed, inline));
        assert!(!endpoint_matches(WalEndpoint::MainFeed, dedicated));
        assert!(endpoint_matches(WalEndpoint::Depth20, dedicated));
        assert!(endpoint_matches(WalEndpoint::Depth200, dedicated));
        assert!(!endpoint_matches(WalEndpoint::Depth20, inline));
        assert!(!endpoint_matches(WalEndpoint::OrderUpdate, SHED_DEPTH_ALL));
    }

    /// The production signals read real state: the clock is a second of the
    /// day, and the disk probe measures a real directory as a fraction and an
    /// absent one as unmeasured.
    #[test]
    fn test_live_signals_read_a_valid_clock_and_a_real_disk() {
        let signals = live_signals();
        assert!((signals.now_secs_ist)() < 86_400);
        let free = (signals.disk_free_fraction)(&std::env::temp_dir());
        assert!(free.is_some_and(|f| (0.0..=1.0).contains(&f)), "{free:?}");
        let missing =
            std::env::temp_dir().join(format!("tv-deferred-no-such-dir-{}", std::process::id()));
        assert_eq!((signals.disk_free_fraction)(&missing), None);
    }

    /// A cancelled supervisor exits at once and never opens a writer.
    #[tokio::test]
    async fn test_spawn_after_close_supervisor_exits_when_cancelled() {
        let questdb = tickvault_common::config::QuestDbConfig {
            host: "127.0.0.1".to_string(),
            http_port: 9000,
            pg_port: 8812,
            ilp_port: 9009,
        };
        let cancel = std::sync::Arc::new(AtomicBool::new(true));
        let handle = spawn_after_close_supervisor(questdb, std::env::temp_dir(), cancel, None);
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("a cancelled supervisor must exit promptly")
            .expect("the supervisor task must not panic");
    }

    #[test]
    fn test_regression_settle_cancel_stops_on_first_1s_slice() {
        let (dir, seq) = wal_with_one_refused_frame("settle-cancel");
        let marks = DeferredDepth::new_for_tests();
        marks.note_shed(seq, ShedDepth::Inline);
        let cancel = AtomicBool::new(false);
        let slices = Cell::new(0u64);
        let sleep = |d: Duration| {
            assert_eq!(d, AFTER_CLOSE_SETTLE_SLICE);
            slices.set(slices.get() + 1);
            if slices.get() == 2 {
                cancel.store(true, Ordering::Release);
            }
        };
        let signals = PassSignals {
            now_secs_ist: &|| IN_WINDOW,
            lag_growing_tables: &|| 0,
            apply_lag: &|| Some(0),
            sink_suspect: &|| false,
            disk_free_fraction: &|_| Some(HEALTHY_FREE),
            disk_free_bytes: &|_| Some(u64::MAX),
            request_space: &|| {},
            sleep: &sleep,
            copy_decisions: &|_, _| DayDecisions::default(),
        };
        let mut sink = DepthIngest::for_test();
        let summary = run_after_close_pass(&mut sink, &marks, &dir, &cancel, &signals);
        assert_eq!(slices.get(), 2, "cancel must abort settle within 1s slices");
        assert_eq!(summary.stop, Some(PassStop::Cancelled));
        assert_eq!(summary.buckets_cleared, 0);
        assert_eq!(summary.buckets_carried, 1);
        assert_eq!(sink.pending_rows(), 0);
        assert!(!marks.snapshot().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_discard_pending_rows_clears_both_writers_in_memory_without_spill_or_drop() {
        let frame = full_packet(13);
        let (seq, rx) = in_session();
        let mut sink = DepthIngest::for_test_book(rx);

        // Post-switch frame stages on `sink.writer` (book writer); pre-switch
        // frame stages on `sink.book.levels` (level writer).
        let book_rows = rewrite_inline_depth(
            &mut sink,
            &frame,
            seq,
            rx,
            &DayDecisions::default(),
            pass_counters(),
        );
        let level_rows = rewrite_inline_depth(
            &mut sink,
            &frame,
            seq + 1,
            rx - 1,
            &DayDecisions::default(),
            pass_counters(),
        );
        assert_eq!(book_rows, 10);
        assert_eq!(level_rows, 10);
        assert!(sink.writer.pending() > 0);
        assert!(sink.book.as_ref().expect("book wired").levels.pending() > 0);
        assert_eq!(sink.writer.dropped(), 0);
        assert_eq!(sink.book.as_ref().expect("book wired").levels.dropped(), 0);

        discard_pending_rows(&mut sink);

        assert_eq!(sink.writer.pending(), 0);
        assert_eq!(sink.book.as_ref().expect("book wired").levels.pending(), 0);
        assert_eq!(
            sink.writer.dropped(),
            0,
            "in-memory clear must not spill or increment writer dropped_rows"
        );
        assert_eq!(
            sink.book.as_ref().expect("book wired").levels.dropped(),
            0,
            "in-memory clear must not spill or increment level writer dropped_rows"
        );
    }

    /// Wave 42 Chaos C2:
    /// (a) A transient mid-pass WAL suspension episode (`suspect_episodes` bumps
    ///     while buckets are writing, even if `sink_suspect()` returns `false`
    ///     by the time settle checks) must NEVER clear deferred depth marks.
    /// (b) With `LIVE_REQUIRE_CLEAN_PROBE` enabled (production supervisor), a
    ///     stalled `clean_probe_count` must carry marks at deadline instead of
    ///     clearing on a stale pre-flush probe.
    /// (c) Once `clean_probe_count` advances after flush with unchanged
    ///     `suspect_episodes`, marks clear cleanly.
    #[test]
    fn test_wave42_deferred_depth_mid_pass_suspension_and_clean_probe_guard() {
        use std::sync::Arc;
        struct ResetGuard;
        impl Drop for ResetGuard {
            fn drop(&mut self) {
                LIVE_REQUIRE_CLEAN_PROBE.with(|c| c.set(false));
                WATERMARK_SUSPECT_EPISODES_FOR_TEST.with(|c| *c.borrow_mut() = None);
                WATERMARK_CLEAN_PROBES_FOR_TEST.with(|c| *c.borrow_mut() = None);
            }
        }
        let _guard = ResetGuard;

        // (a) Mid-pass transient WAL suspension episode -> marks carried, NOT cleared.
        {
            let episodes = Arc::new(AtomicU64::new(4));
            let probes = Arc::new(AtomicU64::new(10));
            WATERMARK_SUSPECT_EPISODES_FOR_TEST
                .with(|c| *c.borrow_mut() = Some(Arc::clone(&episodes)));
            WATERMARK_CLEAN_PROBES_FOR_TEST.with(|c| *c.borrow_mut() = Some(Arc::clone(&probes)));
            LIVE_REQUIRE_CLEAN_PROBE.with(|c| c.set(true));

            let (dir, seq) = wal_with_one_refused_frame("w42-mid-pass-susp");
            let marks = DeferredDepth::new_for_tests();
            marks.note_shed(seq, ShedDepth::Inline);
            let clock = Cell::new(IN_WINDOW);
            let episodes_cb = Arc::clone(&episodes);
            let probes_cb = Arc::clone(&probes);
            let sleep = |d: Duration| {
                // Transient episode happens mid-pass, then a clean probe runs:
                // sink_suspect() is already false, yet suspect_episodes changed.
                episodes_cb.store(5, Ordering::Release);
                probes_cb.store(11, Ordering::Release);
                clock.set((clock.get() + d.as_secs()) % 86_400);
            };
            let signals = PassSignals {
                now_secs_ist: &|| clock.get(),
                lag_growing_tables: &|| 0,
                apply_lag: &|| Some(0),
                sink_suspect: &|| false,
                disk_free_fraction: &|_| Some(HEALTHY_FREE),
                disk_free_bytes: &|_| Some(u64::MAX),
                request_space: &|| {},
                sleep: &sleep,
                copy_decisions: &|_, _| DayDecisions::default(),
            };
            let summary = run_after_close_pass(
                &mut DepthIngest::for_test(),
                &marks,
                &dir,
                &AtomicBool::new(false),
                &signals,
            );
            assert_eq!(summary.buckets_cleared, 0);
            assert_eq!(summary.buckets_carried, 1);
            assert!(
                !marks.snapshot().marked_buckets().is_empty(),
                "mid-pass WAL suspension must leave marks set"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }

        // (b) Clean probe stalled when LIVE_REQUIRE_CLEAN_PROBE=true -> carried at deadline.
        {
            let episodes = Arc::new(AtomicU64::new(7));
            let probes = Arc::new(AtomicU64::new(20));
            WATERMARK_SUSPECT_EPISODES_FOR_TEST
                .with(|c| *c.borrow_mut() = Some(Arc::clone(&episodes)));
            WATERMARK_CLEAN_PROBES_FOR_TEST.with(|c| *c.borrow_mut() = Some(Arc::clone(&probes)));
            LIVE_REQUIRE_CLEAN_PROBE.with(|c| c.set(true));

            let (dir, seq) = wal_with_one_refused_frame("w42-stalled-probe");
            let marks = DeferredDepth::new_for_tests();
            marks.note_shed(seq, ShedDepth::Inline);
            let clock = Cell::new(IN_WINDOW);
            let sleep = |d: Duration| {
                clock.set((clock.get() + d.as_secs()) % 86_400);
            };
            let signals = PassSignals {
                now_secs_ist: &|| clock.get(),
                lag_growing_tables: &|| 0,
                apply_lag: &|| Some(0),
                sink_suspect: &|| false,
                disk_free_fraction: &|_| Some(HEALTHY_FREE),
                disk_free_bytes: &|_| Some(u64::MAX),
                request_space: &|| {},
                sleep: &sleep,
                copy_decisions: &|_, _| DayDecisions::default(),
            };
            let summary = run_after_close_pass(
                &mut DepthIngest::for_test(),
                &marks,
                &dir,
                &AtomicBool::new(false),
                &signals,
            );
            assert_eq!(summary.buckets_cleared, 0);
            assert_eq!(summary.buckets_carried, 1);
            assert!(!marks.snapshot().marked_buckets().is_empty());
            let _ = std::fs::remove_dir_all(&dir);
        }

        // (c) Clean probe advances post-flush & episodes unchanged -> clears cleanly.
        {
            let episodes = Arc::new(AtomicU64::new(7));
            let probes = Arc::new(AtomicU64::new(20));
            WATERMARK_SUSPECT_EPISODES_FOR_TEST
                .with(|c| *c.borrow_mut() = Some(Arc::clone(&episodes)));
            WATERMARK_CLEAN_PROBES_FOR_TEST.with(|c| *c.borrow_mut() = Some(Arc::clone(&probes)));
            LIVE_REQUIRE_CLEAN_PROBE.with(|c| c.set(true));

            let (dir, seq) = wal_with_one_refused_frame("w42-clean-probe-advances");
            let marks = DeferredDepth::new_for_tests();
            marks.note_shed(seq, ShedDepth::Inline);
            let clock = Cell::new(IN_WINDOW);
            let probes_cb = Arc::clone(&probes);
            let sleep = |d: Duration| {
                if d == AFTER_CLOSE_SETTLE_SLICE {
                    probes_cb.store(21, Ordering::Release);
                }
                clock.set((clock.get() + d.as_secs()) % 86_400);
            };
            let signals = PassSignals {
                now_secs_ist: &|| clock.get(),
                lag_growing_tables: &|| 0,
                apply_lag: &|| Some(0),
                sink_suspect: &|| false,
                disk_free_fraction: &|_| Some(HEALTHY_FREE),
                disk_free_bytes: &|_| Some(u64::MAX),
                request_space: &|| {},
                sleep: &sleep,
                copy_decisions: &|_, _| DayDecisions::default(),
            };
            let summary = run_after_close_pass(
                &mut DepthIngest::for_test(),
                &marks,
                &dir,
                &AtomicBool::new(false),
                &signals,
            );
            assert_eq!(summary.buckets_cleared, 1);
            assert_eq!(summary.buckets_carried, 0);
            assert!(marks.snapshot().marked_buckets().is_empty());
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn test_in_after_close_window_for_mcx_avoids_live_mcx_and_runs_across_0035_stop() {
        let summer = chrono::NaiveDate::from_ymd_opt(2026, 7, 15).expect("summer");
        let winter = chrono::NaiveDate::from_ymd_opt(2026, 12, 16).expect("winter");
        let winter_next = chrono::NaiveDate::from_ymd_opt(2026, 12, 17).expect("winter next");
        // Live MCX at 16:30 IST: never runs during live MCX capture.
        assert!(!in_after_close_window_for_mcx(summer, 16 * 3_600 + 30 * 60));
        assert!(!in_after_close_window_for_mcx(winter, 16 * 3_600 + 30 * 60));
        // Summer opens at 23:34 IST; winter opens at 23:59 IST.
        assert!(!in_after_close_window_for_mcx(
            summer,
            23 * 3_600 + 33 * 60 + 59
        ));
        assert!(in_after_close_window_for_mcx(summer, 23 * 3_600 + 34 * 60));
        assert!(!in_after_close_window_for_mcx(
            winter,
            23 * 3_600 + 58 * 60 + 59
        ));
        assert!(in_after_close_window_for_mcx(winter, 23 * 3_600 + 59 * 60));
        // Runs continuously across midnight (00:05, 00:35 stop, 07:14) and stops at 07:15.
        assert!(in_after_close_window_for_mcx(winter_next, 5 * 60));
        assert!(in_after_close_window_for_mcx(winter_next, 35 * 60));
        assert!(in_after_close_window_for_mcx(
            winter_next,
            7 * 3_600 + 14 * 60 + 59
        ));
        assert!(!in_after_close_window_for_mcx(
            winter_next,
            7 * 3_600 + 15 * 60
        ));
    }

    #[test]
    fn test_secs_until_window_for_mcx_combines_mcx_choice_b_and_muhurat() {
        let summer = chrono::NaiveDate::from_ymd_opt(2026, 7, 15).expect("summer");
        let winter = chrono::NaiveDate::from_ymd_opt(2026, 12, 16).expect("winter");
        // Overnight tail [00:00, 07:15): already open (0 s wait).
        assert_eq!(secs_until_window_for_mcx(summer, 0, None), 0);
        assert_eq!(
            secs_until_window_for_mcx(winter, AFTER_CLOSE_DEPTH_STOP_SECS_IST - 1, Some(None)),
            0
        );
        // 15:50 IST during live MCX: MUST wait until 23:34 (summer) / 23:59 (winter).
        let at_1550 = AFTER_CLOSE_DEPTH_START_SECS_IST;
        assert_eq!(
            secs_until_window_for_mcx(summer, at_1550, None),
            (23 * 3_600 + 34 * 60) - at_1550
        );
        assert_eq!(
            secs_until_window_for_mcx(winter, at_1550, None),
            (23 * 3_600 + 59 * 60) - at_1550
        );
        // Summer opens at 23:34; winter still waits 25 minutes at 23:34 and opens at 23:59.
        assert_eq!(
            secs_until_window_for_mcx(summer, 23 * 3_600 + 34 * 60, None),
            0
        );
        assert_eq!(
            secs_until_window_for_mcx(winter, 23 * 3_600 + 34 * 60, None),
            25 * 60
        );
        assert_eq!(
            secs_until_window_for_mcx(winter, 23 * 3_600 + 59 * 60, None),
            0
        );
        // Scheduled Muhurat evening ending at 19:15 still defers to MCX close (23:59).
        assert_eq!(
            secs_until_window_for_mcx(winter, 19 * 3_600 + 20 * 60, Some(Some((65_700, 69_300)))),
            (23 * 3_600 + 59 * 60) - (19 * 3_600 + 20 * 60)
        );
        // Unscheduled Muhurat day blocks entire evening fail-safe until midnight.
        assert_eq!(
            secs_until_window_for_mcx(summer, 23 * 3_600 + 40 * 60, Some(None)),
            20 * 60
        );
    }

    #[test]
    fn test_after_close_step_for_mcx_and_live_clock_block_1550_during_live_mcx() {
        let summer = chrono::NaiveDate::from_ymd_opt(2026, 7, 15).expect("summer");
        let winter = chrono::NaiveDate::from_ymd_opt(2026, 12, 16).expect("winter");
        // 15:50 IST must NEVER run heavy depth rewrites during live MCX.
        assert_eq!(
            after_close_step_for_mcx(
                None,
                summer,
                AFTER_CLOSE_DEPTH_START_SECS_IST,
                0,
                Some(0),
                false,
                false,
                false
            ),
            PassStep::Stop(PassStop::BeforeWindow)
        );
        assert_eq!(
            after_close_step_for_mcx(
                None,
                winter,
                23 * 3_600 + 34 * 60,
                0,
                Some(0),
                false,
                false,
                false
            ),
            PassStep::Stop(PassStop::BeforeWindow)
        );
        // Opens cleanly at 23:34 summer / 23:59 winter and stays open at 00:35 D+1.
        assert_eq!(
            after_close_step_for_mcx(
                None,
                summer,
                23 * 3_600 + 34 * 60,
                0,
                Some(0),
                false,
                false,
                false
            ),
            PassStep::Run
        );
        assert_eq!(
            after_close_step_for_mcx(
                None,
                winter,
                23 * 3_600 + 59 * 60,
                0,
                Some(0),
                false,
                false,
                false
            ),
            PassStep::Run
        );
        assert_eq!(
            after_close_step_for_mcx(None, winter, 35 * 60, 0, Some(0), false, false, false),
            PassStep::Run
        );
        // Live clock helper routes 15:50 -> BeforeWindow and 07:15 -> Deadline through after_close_step.
        let at_1550_live = live_after_close_secs_ist_for(summer, AFTER_CLOSE_DEPTH_START_SECS_IST);
        assert_eq!(
            after_close_step(at_1550_live, 0, Some(0), false, false, false),
            PassStep::Stop(PassStop::BeforeWindow)
        );
        let at_0715_live = live_after_close_secs_ist_for(summer, AFTER_CLOSE_DEPTH_STOP_SECS_IST);
        assert_eq!(
            after_close_step(at_0715_live, 0, Some(0), false, false, false),
            PassStep::Stop(PassStop::Deadline)
        );
        let at_2334_live = live_after_close_secs_ist_for(summer, 23 * 3_600 + 34 * 60);
        assert_eq!(
            after_close_step(at_2334_live, 0, Some(0), false, false, false),
            PassStep::Run
        );
    }
}

// Kept below the tests module: the source scans above read the production
// code as the text before the first test-only attribute.

/// Whether the pass's writer may post now ([`DepthIngest::table_keyed`]). A
/// test can override it on its own thread (the live gate is process-wide).
fn pass_table_keyed(sink: &DepthIngest) -> bool {
    #[cfg(test)]
    if let Some(keyed) = PASS_TABLE_KEYED_FOR_TEST.with(std::cell::Cell::get) {
        return keyed;
    }
    sink.table_keyed()
}

/// Current QuestDB WAL-suspension episode count from the process-wide
/// applied watermark, overridable per-thread in tests.
fn watermark_suspect_episodes() -> u64 {
    #[cfg(test)]
    if let Some(v) = WATERMARK_SUSPECT_EPISODES_FOR_TEST
        .with(|c| c.borrow().as_ref().map(|a| a.load(Ordering::Acquire)))
    {
        return v;
    }
    tickvault_storage::wal_applied_watermark::applied_watermark().suspect_episode_count()
}

/// Current count of clean QuestDB WAL-suspension probes from the process-wide
/// applied watermark, overridable per-thread in tests.
fn watermark_clean_probe_count() -> u64 {
    #[cfg(test)]
    if let Some(v) = WATERMARK_CLEAN_PROBES_FOR_TEST
        .with(|c| c.borrow().as_ref().map(|a| a.load(Ordering::Acquire)))
    {
        return v;
    }
    tickvault_storage::wal_applied_watermark::applied_watermark().clean_probe_count()
}

#[cfg(test)]
thread_local! {
    static PASS_TABLE_KEYED_FOR_TEST: std::cell::Cell<Option<bool>> =
        const { std::cell::Cell::new(None) };
    static WATERMARK_SUSPECT_EPISODES_FOR_TEST: std::cell::RefCell<
        Option<std::sync::Arc<std::sync::atomic::AtomicU64>>,
    > = const { std::cell::RefCell::new(None) };
    static WATERMARK_CLEAN_PROBES_FOR_TEST: std::cell::RefCell<
        Option<std::sync::Arc<std::sync::atomic::AtomicU64>>,
    > = const { std::cell::RefCell::new(None) };
}
