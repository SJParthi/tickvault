//! When the daily timeframe-consistency check may read, and which of its
//! differences the fold produces by design (plan item M3, 2026-10-26).
//!
//! # What the live data showed
//!
//! The check (`tf_consistency_boot`) fired at 15:40:00 IST every day and
//! reported, for example on 2026-10-26, 48,581 mismatches and 27,680 missing
//! higher-timeframe rows. Two separate things were wrong, and neither was a
//! fold bug.
//!
//! 1. **It read before the rows it judged existed.** A bucket seals when the
//!    live catch-up sweep passes its natural end plus
//!    `CATCHUP_LATENESS_MARGIN_SECS` (240 s). At 15:40:00 every bucket ending
//!    after about 15:36 is still open: the last 3/5/10-minute bars (end
//!    15:40 to 15:42), the 15- and 30-minute bars that span the close (end
//!    15:45, sealed at about 15:49) and the hourly bar 15:15 to 16:15. The
//!    seal writer logged 10,854 rows written at 15:43 to 15:44 and 18,632 at
//!    15:48 to 15:49 on 2026-10-26, after the check had read. Every later
//!    run of the same day read `missing_tf_rows = 0` (13, 14, 21, 22 and
//!    23 October). [`TfReadiness`] makes the run wait, bounded, until the
//!    live side has sealed past [`TF_VERIFY_SEALED_TARGET_SECS_OF_DAY_IST`],
//!    the seal writer drained after that sweep, no seal spill file for the
//!    day is staged, and every candle table it reads applied its WAL through
//!    a snapshot taken after that. Whatever is still unsealed when it reads
//!    (the hourly 15:15 bar, or anything past the floor if the wait ran out)
//!    is skipped and counted (`unsealed_at_read`), never called missing.
//!
//! 2. **Two differences are the fold attributing more to a longer bar.**
//!    The fold only credits a move to a bar when the move provably happened
//!    inside it. A longer bar spans more time, so it can prove more:
//!
//!    * [`AttributedShape::ExtremeStraddle`]: the exchange's day high or low
//!      moved between two of our packets that fall in different minutes of
//!      the same longer bar. The 1-minute bars refuse it (it could belong to
//!      either minute); the longer bar takes it. Live example, 2026-10-23,
//!      `IDX_I` id 3: day low 16232.25 at the packet received 12:51:59.95,
//!      16232.05 at 12:52:00.46. The 3-minute 12:51 bar stores low 16232.05;
//!      its 1-minute bars' lowest low is 16232.25. Open, close, volume and
//!      tick count agree.
//!    * [`AttributedShape::FirstTrade`]: a contract whose first packet of the
//!      day comes after 09:16. The trades before it happened between 09:15
//!      and that packet, inside the 09:15 bar of a longer timeframe but not
//!      inside one 1-minute bar, so the longer bar takes the day's first
//!      volume and open and the 1-minute bar does not. Live example,
//!      2026-10-23, `NSE_FNO` id 35633 (DIVISLAB 27 Oct 9400 CE): 5-minute
//!      09:15 volume 12,900, its 1-minute bars sum to 11,700, the first
//!      1-minute row is 09:16 with volume 0.
//!
//!    Reproduced offline from the 2026-10-23 S3 archive of `candles_1m` and
//!    the 3/5/15/30/60-minute tables: 38,850 mismatching bars; 31,474
//!    (81.0%) are the first shape and 7,376 (19.0%) the second; 0 are
//!    anything else. They are counted (`attributed_wider`) and kept out of
//!    the paging mismatch count. Anything outside the two exact shapes still
//!    pages as before.
//!
//! **Honest limits.** The classification trusts the shape: a fold bug that
//! only ever widened a longer bar's extremes, with open, close and volume
//! exact, would be counted here instead of paging; the count stays visible
//! on the run's log line and its counter. The hourly 15:15 bar is not judged
//! by the in-process run (it seals at about 16:19, the box stops at 16:30).

use tickvault_storage::seal_spill::SpillStaged;
use tickvault_storage::wal_suspension_watcher::WalTableRow;

use crate::tf_consistency_boot::{CandleRow, Recomputed, to_paise};

/// The session's first bucket start, 09:15:00 IST, as seconds of the day.
const SESSION_OPEN_SECS_OF_DAY: i64 = 33_300;

/// The latest natural bucket end the run waits for: 15:45:00 IST, where the
/// 15- and 30-minute bars that span the 15:40 close end. Every other target
/// except the hourly bar ends at or before it (the 3-minute 15:39 bar ends
/// 15:42). Pinned against the grid by
/// `test_sealed_target_is_the_latest_natural_end_below_the_hourly_bar`.
pub const TF_VERIFY_SEALED_TARGET_SECS_OF_DAY_IST: i64 = 15 * 3600 + 45 * 60;

/// The wait gives up at 16:00:00 IST: the 15:45 target plus the 240 s catch-up
/// margin, one 5 s sweep (15:49:05), and ~11 minutes for the seal writer and
/// QuestDB WAL apply. Well before the 16:15 hourly end and 16:30 stop.
pub const TF_VERIFY_READY_DEADLINE_SECS_OF_DAY_IST: i64 = 16 * 3600;

const _: () = assert!(
    TF_VERIFY_READY_DEADLINE_SECS_OF_DAY_IST
        > TF_VERIFY_SEALED_TARGET_SECS_OF_DAY_IST
            + crate::dhan_feed_stack::CATCHUP_LATENESS_MARGIN_SECS as i64
            + crate::dhan_feed_stack::CATCHUP_SEAL_INTERVAL_SECS as i64,
    "the wait must outlast the sweep that seals the target"
);

/// Longest wait for this process's first catch-up sweep when the 16:00
/// deadline is nearer or past: a restart after the close starts this check
/// before the feed lane has re-read its saved frames (2026-12-24).
pub const TF_VERIFY_FIRST_SWEEP_WAIT_SECS: u64 = 300;

/// Seconds between readiness samples.
pub const TF_VERIFY_READY_POLL_SECS: u64 = 5;

/// Seconds per day.
const SECS_PER_DAY: i64 = 86_400;

/// Sealed-floor target for Pass-2 post-MCX verification: exact day end
/// (`86_400`), which the live MCX close seal publishes at
/// `mcx_persist_end_secs_of_day_ist(date) + 5` (`23:34:05` summer /
/// `23:59:05` winter IST), strictly past `mcx_close_secs_of_day_ist(date)` and
/// covering every `MCX_COMM` 3/5/15/30/60-minute bucket's natural end.
pub const TF_VERIFY_MCX_SEALED_TARGET_SECS_OF_DAY_IST: i64 = SECS_PER_DAY;

/// Readiness wait budget past `mcx_persist_end_secs_of_day_ist(date)` for
/// Pass-2 post-MCX verification (15 minutes, matching NSE's `15:45 -> 16:00`
/// window; wraps cleanly past midnight to `00:14 D+1` on winter days).
pub const TF_VERIFY_MCX_READY_DEADLINE_OFFSET_SECS: i64 = 900;

const _: () = assert!(
    (tickvault_common::constants::MCX_CLOSE_WINTER_SECS_OF_DAY_IST
        + tickvault_common::constants::MCX_ARRIVAL_GRACE_SECS) as i64
        + TF_VERIFY_MCX_READY_DEADLINE_OFFSET_SECS
        < (tickvault_common::constants::SCHEDULED_DAILY_STOP_SESSION_SECS_IST
            - crate::shutdown_class::SCHEDULED_STOP_WINDOW_LEAD_SECS) as i64,
    "winter MCX readiness deadline (00:14 D+1) must end before the 00:30 stop window"
);

/// Sealed-floor target (IST seconds of `date`) for Pass-2 post-MCX
/// verification: exact day end (`86_400`), strictly at or above
/// `mcx_close_secs_of_day_ist(date)` and matching the `mcx_close_seal_cutoff`
/// floor so every MCX 3/5/15/30/60-minute bar is sealed before Pass 2 reads.
/// Pure, O(1).
#[must_use]
pub fn mcx_sealed_target_secs_of_day(date: chrono::NaiveDate) -> i64 {
    TF_VERIFY_MCX_SEALED_TARGET_SECS_OF_DAY_IST.max(i64::from(
        tickvault_common::session_window::mcx_close_secs_of_day_ist(date),
    ))
}

/// Readiness wait deadline for Pass-2 post-MCX verification, in
/// session-extended IST seconds since `date`'s IST midnight:
/// `mcx_persist_end_secs_of_day_ist(date) + 900` (`23:49:00` = `85_740` in
/// US-DST summer; `24:14:00` = `87_240` = `00:14:00 D+1` in winter). Pure,
/// O(1).
#[must_use]
pub fn mcx_ready_deadline_session_secs(date: chrono::NaiveDate) -> i64 {
    i64::from(tickvault_common::session_window::mcx_persist_end_secs_of_day_ist(date))
        .saturating_add(TF_VERIFY_MCX_READY_DEADLINE_OFFSET_SECS)
}

/// `true` when `date` is the active MCX session day at `(now_ist_date,
/// now_ist_secs)`: either same-day (`now_ist_date == date`) or post-midnight
/// before `08:00 IST` (`archive_session_day == date`), so winter `00:04..00:35
/// D+1` Pass-2 runs enforce seal/drain/WAL barriers instead of treating `date`
/// as an already-settled past day. Pure, O(1).
#[must_use]
pub fn is_active_mcx_readiness_day(
    date: chrono::NaiveDate,
    now_ist_date: chrono::NaiveDate,
    now_ist_secs: u32,
) -> bool {
    now_ist_date == date
        || tickvault_common::session_window::archive_session_day(now_ist_date, now_ist_secs) == date
}

/// Why the read was not final when it happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TfNotReady {
    /// No catch-up sweep of the target day had sealed past the target.
    NotSealed,
    /// This process never finished a catch-up sweep, and what an earlier one
    /// left (saved frames, spilled bars, unapplied rows) was not all in the
    /// tables. The run must not read as a pass.
    NoSweep,
    /// The seal writer had not drained after the sweep.
    SealsPending,
    /// A seal spill file for the day was still staged (or the folder could
    /// not be listed).
    SealSpillStaged,
    /// A candle table had not applied its WAL through the snapshot.
    NotApplied,
}

impl TfNotReady {
    /// Stable log label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotSealed => "not_sealed",
            Self::NoSweep => "no_sweep",
            Self::SealsPending => "seals_pending",
            Self::SealSpillStaged => "seal_spill_staged",
            Self::NotApplied => "not_applied",
        }
    }
}

/// What the readiness wait found: the seconds of the day through which every
/// bucket was sealed (buckets ending after it are skipped), and whether the
/// read was final.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TfReadiness {
    /// `None` when no live lane published progress for the day in this
    /// process (a past day, or no lane): every bucket is judged.
    pub sealed_through_secs_of_day: Option<i64>,
    /// `Ok` when all barriers held.
    pub verdict: Result<(), TfNotReady>,
}

/// The catch-up floor as seconds of the target day, or `None` when the floor
/// is not inside that day. `floor_fold_secs` is the IST wall clock read as
/// epoch seconds (`CATCHUP_PROGRESS`). Pure, O(1).
#[must_use]
pub fn sealed_through_secs_of_day(floor_fold_secs: u32, day_start_fold_secs: i64) -> Option<i64> {
    let sod = i64::from(floor_fold_secs).saturating_sub(day_start_fold_secs);
    (0..=SECS_PER_DAY).contains(&sod).then_some(sod)
}

/// Pass-2 MCX counterpart of [`sealed_through_secs_of_day`]: maps floors in
/// `[0, 86_400]` as-is, and clamps post-midnight `D+1` overnight floors in
/// `(86_400, 86_400 + 07:30]` (e.g. a `00:04 D+1` always-on tick after winter
/// MCX closed) to `86_400` so drain, spill, and WAL-apply barriers remain
/// enforced instead of being bypassed as "another day". Pure, O(1).
#[must_use]
pub fn mcx_sealed_through_secs_of_day(
    floor_fold_secs: u32,
    day_start_fold_secs: i64,
) -> Option<i64> {
    let sod = i64::from(floor_fold_secs).saturating_sub(day_start_fold_secs);
    let max_overnight = SECS_PER_DAY.saturating_add(i64::from(
        crate::daily_archive_boot::ARCHIVE_WINDOW_END_SECS_IST,
    ));
    if (0..=SECS_PER_DAY).contains(&sod) {
        Some(sod)
    } else if sod > SECS_PER_DAY && sod <= max_overnight {
        Some(SECS_PER_DAY)
    } else {
        None
    }
}

/// Like [`classify_seal_barriers`] with an explicit `sealed_target_secs_of_day`
/// (Pass-1 NSE uses [`TF_VERIFY_SEALED_TARGET_SECS_OF_DAY_IST`]; Pass-2 MCX
/// uses [`mcx_sealed_target_secs_of_day`]). Pure, O(1).
pub fn classify_seal_barriers_with_target(
    sealed_through_secs_of_day: i64,
    sealed_target_secs_of_day: i64,
    sweep_done_unix_secs: i64,
    drained_unix_secs: Option<i64>,
    spill: &std::io::Result<SpillStaged>,
) -> Result<(), TfNotReady> {
    if sealed_through_secs_of_day < sealed_target_secs_of_day {
        return Err(TfNotReady::NotSealed);
    }
    match drained_unix_secs {
        Some(d) if d > sweep_done_unix_secs => {}
        _ => return Err(TfNotReady::SealsPending),
    }
    match spill {
        Ok(s) if s.staged == 0 => Ok(()),
        _ => Err(TfNotReady::SealSpillStaged),
    }
}

/// The first three barriers for one sample. `drained` must be strictly after
/// the sweep that reached the floor (a drain in the same second may predate
/// its seals); a spill folder that could not be listed reads as staged
/// (fail closed). Pure, O(1).
pub fn classify_seal_barriers(
    sealed_through_secs_of_day: i64,
    sweep_done_unix_secs: i64,
    drained_unix_secs: Option<i64>,
    spill: &std::io::Result<SpillStaged>,
) -> Result<(), TfNotReady> {
    classify_seal_barriers_with_target(
        sealed_through_secs_of_day,
        TF_VERIFY_SEALED_TARGET_SECS_OF_DAY_IST,
        sweep_done_unix_secs,
        drained_unix_secs,
        spill,
    )
}

/// `sequencerTxn` of each named table that QuestDB reports as a WAL table.
/// A table absent from the listing has nothing pending and gets no entry.
/// O(tables × rows), cold.
#[must_use]
pub fn snapshot_sequencer_txns(tables: &[&str], rows: &[WalTableRow]) -> Vec<(String, i64)> {
    tables
        .iter()
        .filter_map(|t| {
            rows.iter()
                .find(|r| r.name == *t)
                .map(|r| ((*t).to_string(), r.sequencer_txn.unwrap_or(0)))
        })
        .collect()
}

/// `true` when every snapshotted table's `writerTxn` reached its snapshot and
/// none is suspended. A table missing from `rows` is not applied (its listing
/// vanished). O(snapshot × rows), cold.
#[must_use]
pub fn tables_applied(snapshot: &[(String, i64)], rows: &[WalTableRow]) -> bool {
    snapshot.iter().all(|(name, seq)| {
        rows.iter()
            .find(|r| &r.name == name)
            .is_some_and(|r| !r.suspended && r.writer_txn.is_some_and(|w| w >= *seq))
    })
}

/// Which by-design difference a mismatching longer bar is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttributedShape {
    /// A day high or low the exchange set between two packets in different
    /// minutes of this bar.
    ExtremeStraddle,
    /// The day's first volume and open, in the 09:15 bar, for a contract
    /// whose first packet came after the bar opened.
    FirstTrade,
}

impl AttributedShape {
    /// Stable counter label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ExtremeStraddle => "extreme_straddle",
            Self::FirstTrade => "first_trade",
        }
    }
}

/// Whether a stored longer bar that differs from its 1-minute recompute is
/// one of the two by-design shapes. Call only when the bar differs.
///
/// Both shapes need: close equal, stored high at or above the recompute and
/// stored low at or below it (a longer bar can only know MORE). Then:
///
/// * `ExtremeStraddle`: open and volume equal too, and an extreme is wider.
/// * `FirstTrade`: the bar is the session's first (09:15), the contract's
///   first 1-minute row of the day is after that bar opened, and the stored
///   volume is at least the recompute's.
///
/// Anything else returns `None` and stays a paging mismatch. Pure, O(1).
#[must_use]
pub fn attributed_wider_shape(
    stored: &CandleRow,
    rec: &Recomputed,
    window_start_secs_of_day: i64,
    first_1m_secs_of_day: Option<i64>,
) -> Option<AttributedShape> {
    attributed_wider_shape_with_open(
        stored,
        rec,
        window_start_secs_of_day,
        first_1m_secs_of_day,
        SESSION_OPEN_SECS_OF_DAY,
    )
}

/// Like [`attributed_wider_shape`], parameterized by the segment's session open
/// (`33_300` = `09:15` for NSE/BSE; `32_400` = `09:00` for `MCX_COMM`). Pure, O(1).
#[must_use]
pub fn attributed_wider_shape_with_open(
    stored: &CandleRow,
    rec: &Recomputed,
    window_start_secs_of_day: i64,
    first_1m_secs_of_day: Option<i64>,
    session_open_secs_of_day: i64,
) -> Option<AttributedShape> {
    if to_paise(stored.close) != to_paise(rec.close)
        || to_paise(stored.high) < to_paise(rec.high)
        || to_paise(stored.low) > to_paise(rec.low)
    {
        return None;
    }
    let stored_volume = stored.volume.checked_abs()?;
    let wider =
        to_paise(stored.high) > to_paise(rec.high) || to_paise(stored.low) < to_paise(rec.low);
    if wider && to_paise(stored.open) == to_paise(rec.open) && stored_volume == rec.volume {
        return Some(AttributedShape::ExtremeStraddle);
    }
    let first_trade_bar = window_start_secs_of_day == session_open_secs_of_day
        && first_1m_secs_of_day.is_some_and(|f| f > window_start_secs_of_day);
    if first_trade_bar && stored_volume >= rec.volume {
        return Some(AttributedShape::FirstTrade);
    }
    None
}

/// The candle tables one run reads: `candles_1m` and every target.
#[must_use]
pub fn read_tables() -> Vec<&'static str> {
    std::iter::once(tickvault_trading::candles::TfIndex::M1.table_name())
        .chain(
            crate::tf_consistency_boot::tf_verify_targets()
                .into_iter()
                .map(|tf| tf.table_name()),
        )
        .collect()
}

/// This process's first finished catch-up sweep, waiting up to `wait` for it.
/// `None` when none finished. One atomic load per poll.
async fn wait_for_first_sweep(wait: std::time::Duration) -> Option<(u32, u32)> {
    let give_up = tokio::time::Instant::now() + wait;
    loop {
        let progress = crate::dhan_feed_stack::CATCHUP_PROGRESS.load();
        if progress.is_some() || tokio::time::Instant::now() >= give_up {
            return progress;
        }
        tokio::time::sleep(std::time::Duration::from_secs(TF_VERIFY_READY_POLL_SECS)).await;
    }
}

/// Current IST calendar date from the system wall clock.
fn current_ist_date() -> Option<chrono::NaiveDate> {
    chrono::Utc::now()
        .checked_add_signed(chrono::TimeDelta::seconds(
            tickvault_common::constants::IST_UTC_OFFSET_SECONDS_I64,
        ))
        .map(|t| t.date_naive())
}

/// Staged seal spill (and Tier-3 candle DLQ) records for `date`, plus
/// `date + 1` whenever `now_ist_date` has rolled past `date` (winter MCX close
/// seals after `00:00 IST` on `D+1` rotate into `seals_v4-<D+1>.bin`, matching
/// `dhan_live_crossverify_boot::ProductionReadiness::staged_spill`).
/// O(spill files), blocking I/O offloaded via `spawn_blocking`.
async fn staged_spill_for_day_and_next(
    date: chrono::NaiveDate,
    now_ist_date: Option<chrono::NaiveDate>,
) -> std::io::Result<SpillStaged> {
    use tickvault_storage::seal_spill::staged_production_spill_records_for_day as spill_on;
    let next = now_ist_date
        .is_some_and(|today| today > date)
        .then(|| date.succ_opt())
        .flatten();
    tokio::task::spawn_blocking(move || {
        spill_on(date).and_then(|mut s| {
            if let Some(n) = next.map(spill_on).transpose()? {
                s.staged = s.staged.saturating_add(n.staged);
                s.parked = s.parked.max(n.parked);
            }
            Ok(s)
        })
    })
    .await
    .unwrap_or_else(|join| Err(std::io::Error::other(join)))
}

/// With no sweep in this process, whether the tables hold everything an
/// earlier process captured: no saved-frame replay is running, no spilled bar
/// of the day is waiting, and every candle table has applied its log. That is
/// an evening restart, where nothing is left to seal. O(spill files + tables).
pub(crate) async fn settled_without_a_sweep(
    client: &reqwest::Client,
    exec_url: &str,
    date: chrono::NaiveDate,
    tables: &[&str],
) -> bool {
    if tickvault_storage::archive_quiesce::old_hour_replay_registered() {
        return false;
    }
    let spill = staged_spill_for_day_and_next(date, current_ist_date()).await;
    if !spill.is_ok_and(|s| s.staged == 0) {
        return false;
    }
    tickvault_storage::wal_suspension_watcher::fetch_wal_tables(client, exec_url)
        .await
        .is_ok_and(|rows| tables_applied(&snapshot_sequencer_txns(tables, &rows), &rows))
}

/// Waits, bounded by [`TF_VERIFY_READY_DEADLINE_SECS_OF_DAY_IST`], until the
/// candles the run reads are final for `date`, sampling every
/// [`TF_VERIFY_READY_POLL_SECS`]. Returns at once with no floor when `date`
/// is not today. When this process has finished no sweep yet it waits for the
/// first one to that deadline, and at least
/// [`TF_VERIFY_FIRST_SWEEP_WAIT_SECS`].
///
/// O(spill files + tables) per sample, cold; one task, once a day.
// TEST-EXEMPT: tokio + QuestDB wiring over the unit-tested pure decisions (sealed_through_secs_of_day / classify_seal_barriers / snapshot_sequencer_txns / tables_applied); called once from run_tf_consistency.
pub async fn wait_for_sealed_candles(
    client: &reqwest::Client,
    exec_url: &str,
    date: chrono::NaiveDate,
    day_start_ist_nanos: i64,
) -> TfReadiness {
    wait_for_sealed_candles_inner(client, exec_url, date, day_start_ist_nanos, false).await
}

/// Pass-2 post-MCX counterpart of [`wait_for_sealed_candles`]: waits until the
/// live MCX close seal has advanced the floor to
/// [`mcx_sealed_target_secs_of_day`] (`86_400`, strictly past
/// `mcx_close_secs_of_day_ist(date)`), bounded by
/// [`mcx_ready_deadline_session_secs`] (`mcx_persist_end + 900`, wrapping
/// cleanly past midnight to `00:14 D+1` on winter days). Enforces all barriers
/// across winter cross-midnight `00:00..07:30 D+1` runs as well.
///
/// O(spill files + tables) per sample, cold; once per trading day.
// TEST-EXEMPT: tokio + QuestDB wiring over the unit-tested pure decisions (is_active_mcx_readiness_day / mcx_sealed_through_secs_of_day / mcx_sealed_target_secs_of_day / mcx_ready_deadline_session_secs / classify_seal_barriers_with_target); called from run_tf_consistency_mcx and covered in tests/cov_tf_consistency_readiness.rs.
pub async fn wait_for_sealed_candles_mcx(
    client: &reqwest::Client,
    exec_url: &str,
    date: chrono::NaiveDate,
    day_start_ist_nanos: i64,
) -> TfReadiness {
    wait_for_sealed_candles_inner(client, exec_url, date, day_start_ist_nanos, true).await
}

async fn wait_for_sealed_candles_inner(
    client: &reqwest::Client,
    exec_url: &str,
    date: chrono::NaiveDate,
    day_start_ist_nanos: i64,
    is_mcx_pass: bool,
) -> TfReadiness {
    use chrono::Timelike;
    use tracing::{info, warn};
    let day_start_fold_secs = day_start_ist_nanos.div_euclid(1_000_000_000);
    let now_ist = chrono::Utc::now().checked_add_signed(chrono::TimeDelta::seconds(
        tickvault_common::constants::IST_UTC_OFFSET_SECONDS_I64,
    ));
    let no_floor = TfReadiness {
        sealed_through_secs_of_day: None,
        verdict: Ok(()),
    };
    let active_day = now_ist.is_some_and(|t| {
        if is_mcx_pass {
            is_active_mcx_readiness_day(date, t.date_naive(), t.time().num_seconds_from_midnight())
        } else {
            t.date_naive() == date
        }
    });
    if !active_day {
        return no_floor;
    }
    let sealed_target = if is_mcx_pass {
        mcx_sealed_target_secs_of_day(date)
    } else {
        TF_VERIFY_SEALED_TARGET_SECS_OF_DAY_IST
    };
    let deadline_session_secs = if is_mcx_pass {
        mcx_ready_deadline_session_secs(date)
    } else {
        TF_VERIFY_READY_DEADLINE_SECS_OF_DAY_IST
    };
    let deadline_unix = day_start_fold_secs
        .saturating_add(deadline_session_secs)
        .saturating_sub(tickvault_common::constants::IST_UTC_OFFSET_SECONDS_I64);
    let tables = read_tables();
    let mut snapshot: Option<Vec<(String, i64)>> = None;
    let first_sweep_wait =
        u64::try_from(deadline_unix.saturating_sub(chrono::Utc::now().timestamp()))
            .unwrap_or(0)
            .max(TF_VERIFY_FIRST_SWEEP_WAIT_SECS);
    let mut progress = wait_for_first_sweep(std::time::Duration::from_secs(first_sweep_wait)).await;
    loop {
        let Some((floor, done)) = progress else {
            if settled_without_a_sweep(client, exec_url, date, &tables).await {
                info!(
                    is_mcx_pass,
                    "tf_consistency: no live catch-up progress in this process and nothing \
                     left to save — judging every bucket"
                );
                return no_floor;
            }
            warn!(
                reason = TfNotReady::NoSweep.as_str(),
                is_mcx_pass,
                "tf_consistency: no catch-up sweep finished in this process and saved \
                 candles may still be waiting — judging every bucket, never as a pass"
            );
            return TfReadiness {
                sealed_through_secs_of_day: None,
                verdict: Err(TfNotReady::NoSweep),
            };
        };
        let sealed_opt = if is_mcx_pass {
            mcx_sealed_through_secs_of_day(floor, day_start_fold_secs)
        } else {
            sealed_through_secs_of_day(floor, day_start_fold_secs)
        };
        let Some(sealed) = sealed_opt else {
            info!(
                floor,
                is_mcx_pass,
                "tf_consistency: catch-up progress is not for the target day — judging every bucket"
            );
            return no_floor;
        };
        let done = i64::from(done);
        let spill = staged_spill_for_day_and_next(date, current_ist_date()).await;
        let mut verdict = classify_seal_barriers_with_target(
            sealed,
            sealed_target,
            done,
            tickvault_storage::seal_writer_loop::last_seal_drained_unix_secs(),
            &spill,
        );
        if verdict.is_err() {
            snapshot = None;
        } else {
            match tickvault_storage::wal_suspension_watcher::fetch_wal_tables(client, exec_url)
                .await
            {
                Ok(rows) => {
                    // One snapshot, taken the first time the floor is past
                    // the target and the drain and spill barriers hold: no
                    // target bucket ends between the target and the hourly
                    // bar's 16:15 (NSE) or day end (MCX), so a later sweep
                    // seals nothing the run judges. An official closing price
                    // can still rewrite a stock's last bars after this; the
                    // run reads a bar that differs twice
                    // (`tf_consistency_boot::recheck`). Dropped whenever a
                    // barrier fails again.
                    let snap =
                        snapshot.get_or_insert_with(|| snapshot_sequencer_txns(&tables, &rows));
                    if !tables_applied(snap, &rows) {
                        verdict = Err(TfNotReady::NotApplied);
                    }
                }
                Err(_) => verdict = Err(TfNotReady::NotApplied),
            }
        }
        let now = chrono::Utc::now().timestamp();
        if verdict.is_ok() || now >= deadline_unix {
            if let Err(reason) = verdict {
                warn!(
                    reason = reason.as_str(),
                    is_mcx_pass,
                    sealed_through_secs_of_day = sealed,
                    "tf_consistency: candles not final by the wait deadline — \
                     buckets past the sealed floor are skipped, and the run is \
                     never a pass"
                );
            }
            return TfReadiness {
                sealed_through_secs_of_day: Some(sealed),
                verdict,
            };
        }
        tokio::time::sleep(std::time::Duration::from_secs(TF_VERIFY_READY_POLL_SECS)).await;
        progress = crate::dhan_feed_stack::CATCHUP_PROGRESS.load();
    }
}

#[cfg(test)]
#[path = "tf_consistency_readiness_tests.rs"]
mod tests;
