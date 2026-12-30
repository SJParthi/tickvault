//! The after-close drain hold (operator Quote 31, 2026-10-21).
//!
//! Operator, 2026-10-21: "until or unelss movign all tehse dtaa to db never
//! evr shut down" and "evryday move shdou lbe finsihed withint that day".
//! MEASURED the same morning: on 20 Oct the after-close depth pass wrote
//! 3,067,442,594 rows between 15:45 and 17:01, QuestDB fell 6,758
//! transactions behind, the box stopped at 17:30 still ~6,000 behind, and the
//! next morning QuestDB applied that backlog on top of the boot replay and the
//! open: the disk sat at its 500 MiB/s limit from 08:35 to 09:55 and live tick
//! flushes were rescued to spill every few seconds.
//!
//! # What it does
//!
//! From 15:40 IST until 07:30 IST the next morning, once a minute, it measures
//! whether the day's data is in the database ([`DayWork`]): every skipped
//! order-book bucket written back (or left only for a reason a rerun tonight
//! cannot fix), every spill folder empty, today's sealed-candle spill drained,
//! and QuestDB's WAL apply backlog at its idle level with no suspended table
//! and a trusted sink. While work is left it writes the SSM String parameter
//! `/tickvault/<env>/drain-hold`, refreshed every [`DRAIN_HOLD_REFRESH_SECS`]
//! with an expiry [`DRAIN_HOLD_TTL_SECS`] ahead and never past 07:30 IST. The
//! 16:30 daily stop (17:30 until 2026-10-22), the 16:45 stop check, the
//! hourly curfew check and the hard-stop guard's out-of-window stop leave the box running while it is
//! fresh (`crates/aws-lambdas/src/drain_hold.rs`). After
//! [`DRAIN_HOLD_DONE_POLLS`] done readings in a row it writes `released`, and
//! the next scheduled check stops the box.
//!
//! # What it never does
//!
//! It never gates the budget stop (the Lambdas read the hold only on their
//! schedule and curfew paths). A hold the app stops refreshing lapses within
//! [`DRAIN_HOLD_TTL_SECS`], so a crashed app cannot keep the box up. It never
//! pages: a failed write is one coded `DRAIN-HOLD-01` line per failure
//! episode, log-sink-only (Quote 31).
//!
//! # Cost
//!
//! Cold: once a minute, a handful of directory listings (O(files) in the spill
//! folders, empty on a healthy evening), one seal-spill scan for today, and a
//! few atomic loads; one SSM write every five minutes while holding.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tickvault_common::error_code::ErrorCode;
use tracing::{error, info, warn};

/// 15:40 IST, the capture end: the hold starts being judged.
pub const DRAIN_HOLD_START_SECS_IST: u64 =
    tickvault_common::constants::TICK_PERSIST_END_SECS_OF_DAY_IST as u64;
/// 07:30 IST: no hold reaches past this. The 07:35 curfew check then stops
/// the box and the 08:30 start boots it fresh.
pub const DRAIN_HOLD_CEILING_SECS_IST: u64 = 7 * 3_600 + 30 * 60;
/// How often the day's work is measured.
pub const DRAIN_HOLD_EVAL_SECS: u64 = 60;
/// How often a held box's parameter is rewritten.
pub const DRAIN_HOLD_REFRESH_SECS: i64 = 300;
/// How far ahead each written hold expires. Four refreshes' worth, so one
/// slow SSM write never lets the hold lapse; short enough that a dead app
/// frees the box within 20 minutes.
pub const DRAIN_HOLD_TTL_SECS: i64 = 1_200;
/// Done readings in a row before the hold is released. Two minutes apart, so
/// one quiet poll between two writes cannot release it.
pub const DRAIN_HOLD_DONE_POLLS: u32 = 2;
/// QuestDB's largest WAL apply lag (transactions) that counts as caught up.
/// After the close a few small writers (audit and monitor tables) keep
/// committing, so the backlog flickers between 0 and a handful rather than
/// sitting at exactly 0 (Assumed; MEASURED live 12–350 during a session).
pub const DRAIN_HOLD_IDLE_LAG: u64 = 10;
/// How long skipped-depth buckets keep the hold while every after-close pass
/// stops at its disk floor (PR DP-4, 2026-11-06). Measured on 5 Nov: the
/// pass stopped ~700 times at the floor while the hold kept the box up to the
/// 07:30 IST ceiling, paying for a night in which nothing could be written
/// back. Past this cap the buckets stop holding the box (they stay marked,
/// and their segments stay on disk, for the next evening).
pub const DRAIN_HOLD_FLOOR_BLOCKED_CAP_SECS: u64 = 3_600;
/// Gauge: skipped-depth buckets that are marked while the after-close pass
/// is blocked by its disk floor (0 otherwise). Local `/metrics` only,
/// registered at 0 when the supervisor starts.
pub const FLOOR_BLOCKED_BUCKETS_GAUGE: &str = "tv_drain_hold_floor_blocked_buckets";
/// Timeout for one SSM write.
const DRAIN_HOLD_PUT_TIMEOUT: Duration = Duration::from_secs(10); // APPROVED: this IS the named constant

// The hold must start after capture ends and end before capture starts.
const _: () = assert!(DRAIN_HOLD_CEILING_SECS_IST < DRAIN_HOLD_START_SECS_IST);
const _: () = assert!(
    DRAIN_HOLD_CEILING_SECS_IST
        <= tickvault_common::constants::TICK_PERSIST_START_SECS_OF_DAY_IST as u64
);
const _: () = assert!(DRAIN_HOLD_REFRESH_SECS * 3 < DRAIN_HOLD_TTL_SECS);

/// Set once this process has written a hold or a release tonight; cleared
/// when the window ends. Read once, at shutdown classification.
static HELD_TONIGHT: AtomicBool = AtomicBool::new(false);

/// How long after the hold window's 07:30 end a held box's stop can land:
/// the 07:35 curfew check plus EC2's delivery of the shutdown (Assumed).
const HELD_STOP_LAG_SECS: u64 = 600;

/// 16:25 IST (59,100 s; restored 2026-12-30 per Quote 73 from 00:30 IST): no
/// scheduled stop exists before this (the 16:30 daily stop's jitter window
/// opens here), so a stop between the first hold write and 16:25 is never the
/// hold's stop and stays loud (hostile review, 2026-10-21). Derived from the
/// one stop constant.
const HELD_STOP_EARLIEST_SECS_IST: u64 =
    crate::shutdown_class::SCHEDULED_STOP_WINDOW_START_SECS_OF_DAY_IST as u64;

/// Lead before the honoured stop window at which SSM `drain-hold` writes open
/// on regular weekdays (15 minutes — strictly inside [`DRAIN_HOLD_TTL_SECS`],
/// so a hold written at window open is still fresh when `daily_stop` fires).
pub const DRAIN_HOLD_SSM_WRITE_LEAD_SECS: u64 = 900;

/// 00:00 IST (`0 s`): earliest regular-weekday IST second at which the
/// supervisor writes SSM `drain-hold` and latches `HELD_TONIGHT` (Wave 48 C2:
/// opened from `00:15` to `00:00` so winter `00:04..00:14` post-MCX work and
/// evening-drain restarts are always covered by an active SSM drain-hold
/// while still keeping `15:46` NSE cleanup out of SSM).
pub const DRAIN_HOLD_SSM_WRITE_START_SECS_IST: u64 = 0;

/// 16:25 IST (`59_100 s`): earliest IST second on a Muhurat date at which a
/// held stop is classified quiet `ScheduledStop` (5 minutes before the
/// `16:30 IST` Muhurat box-stop floor `MUHURAT_BOX_STOP_NOT_BEFORE_SECS`;
/// Wave 47 RT4-#3).
pub const MUHURAT_HELD_STOP_EARLIEST_SECS_IST: u64 =
    crate::shutdown_class::MUHURAT_BOX_STOP_NOT_BEFORE_SECS as u64
        - crate::shutdown_class::SCHEDULED_STOP_WINDOW_LEAD_SECS as u64;

/// 16:15 IST (`58_500 s`): earliest IST second on a Muhurat date at which the
/// supervisor writes SSM `drain-hold` and latches `HELD_TONIGHT` (15 minutes
/// before `MUHURAT_BOX_STOP_NOT_BEFORE_SECS`, within [`DRAIN_HOLD_TTL_SECS`];
/// Wave 47 RT4-#3 / RT4-#4).
pub const MUHURAT_SSM_WRITE_START_SECS_IST: u64 =
    crate::shutdown_class::MUHURAT_BOX_STOP_NOT_BEFORE_SECS as u64 - DRAIN_HOLD_SSM_WRITE_LEAD_SECS;

const _: () = assert!(DRAIN_HOLD_SSM_WRITE_START_SECS_IST == 0);
const _: () = assert!(MUHURAT_HELD_STOP_EARLIEST_SECS_IST == 16 * 3_600 + 25 * 60);
const _: () = assert!(MUHURAT_SSM_WRITE_START_SECS_IST == 16 * 3_600 + 15 * 60);
const _: () = assert!(DRAIN_HOLD_SSM_WRITE_LEAD_SECS < DRAIN_HOLD_TTL_SECS as u64);

/// Like [`stop_follows_tonights_hold`] with an explicit `is_muhurat_day` flag
/// (Wave 47 RT4-#3): on Muhurat dates a held stop in `[16:25, 07:40)` IST
/// (wrapping midnight) is classified quiet `ScheduledStop`; on regular
/// weekdays under Quote 73 the wrap-aware held-stop window is likewise
/// `[16:25, 07:40)` IST (wrapping midnight). O(1).
#[must_use]
pub fn stop_follows_tonights_hold_with_muhurat(secs_ist: u32, is_muhurat_day: bool) -> bool {
    let secs = u64::from(secs_ist);
    let held_stop_end = DRAIN_HOLD_CEILING_SECS_IST + HELD_STOP_LAG_SECS;
    let in_held_stop_window = if is_muhurat_day {
        secs >= MUHURAT_HELD_STOP_EARLIEST_SECS_IST || secs < held_stop_end
    } else if HELD_STOP_EARLIEST_SECS_IST <= held_stop_end {
        (HELD_STOP_EARLIEST_SECS_IST..held_stop_end).contains(&secs)
    } else {
        secs >= HELD_STOP_EARLIEST_SECS_IST || secs < held_stop_end
    };
    HELD_TONIGHT.load(Ordering::Acquire) && in_held_stop_window
}

/// Maximum clock skew (seconds) around IST midnight (`23:59:xx <-> 00:00:xx`)
/// reconciled when a caller passes `secs_ist` captured moments before
/// [`stop_follows_tonights_hold`] reads the wall clock.
const MIDNIGHT_TOCTOU_SKEW_SECS: u32 = 60;

/// Resolves the trading session date that owns tonight's drain hold from a
/// single atomic `(date_ist, secs_ist)` IST clock snapshot (Wave 49):
/// instants in `[00:00, 07:40)` IST belong to `date_ist - 1` (yesterday's
/// evening hold wrapping past midnight), while instants `>= 07:40` belong to
/// `date_ist`. Pure, O(1).
#[must_use]
pub fn hold_session_day_at(date_ist: chrono::NaiveDate, secs_ist: u32) -> chrono::NaiveDate {
    if u64::from(secs_ist) < DRAIN_HOLD_CEILING_SECS_IST + HELD_STOP_LAG_SECS {
        date_ist.pred_opt().unwrap_or(date_ist)
    } else {
        date_ist
    }
}

/// Reconciles `caller_secs` with a single atomic `(now_date, now_secs)` wall
/// reading across an IST midnight boundary (`23:59:59 -> 00:00:00` or a slight
/// backward NTP step `00:00:00 -> 23:59:59`) so the date paired with
/// `caller_secs` can never split across midnight. Pure, O(1).
#[must_use]
pub fn reconcile_midnight_date(
    now_date: chrono::NaiveDate,
    now_secs: u32,
    caller_secs: u32,
) -> chrono::NaiveDate {
    const DAY_SECS: u32 = 86_400;
    if caller_secs >= DAY_SECS - MIDNIGHT_TOCTOU_SKEW_SECS && now_secs < MIDNIGHT_TOCTOU_SKEW_SECS {
        now_date.pred_opt().unwrap_or(now_date)
    } else if caller_secs < MIDNIGHT_TOCTOU_SKEW_SECS
        && now_secs >= DAY_SECS - MIDNIGHT_TOCTOU_SKEW_SECS
    {
        now_date.succ_opt().unwrap_or(now_date)
    } else {
        now_date
    }
}

/// Whether `day` uses the early `16:15 IST` SSM `drain-hold` write window and
/// `16:25 IST` held-stop window: Muhurat dates and weekend `FullDay` sessions
/// (e.g. Union Budget Saturday/Sunday, when MCX does not run an evening
/// session). O(1).
#[must_use]
pub fn uses_early_ssm_write_window(day: chrono::NaiveDate) -> bool {
    !tickvault_common::market_hours::mcx_subscription_enabled()
        || tickvault_common::market_hours::installed_calendar_says_muhurat(day).unwrap_or(false)
        || tickvault_common::market_hours::installed_is_weekend_full_day(day)
}

/// Like [`stop_follows_tonights_hold`], evaluating against a single atomic
/// `(date_ist, secs_ist)` snapshot so a `23:59:59 -> 00:00:00` midnight roll
/// can never pair `D`'s `secs_ist = 86_399` with `D+1`'s date (or vice
/// versa). O(1).
#[must_use]
pub fn stop_follows_tonights_hold_at(date_ist: chrono::NaiveDate, secs_ist: u32) -> bool {
    let session_day = hold_session_day_at(date_ist, secs_ist);
    let is_muhurat_day = uses_early_ssm_write_window(session_day);
    stop_follows_tonights_hold_with_muhurat(secs_ist, is_muhurat_day)
}

/// Whether a SIGTERM at `secs_ist` is the scheduled stop of a box this
/// process held after the close (Quote 31): a hold was written tonight, and
/// `secs_ist` lies inside the wrap-aware held-stop window (`[16:25, 07:40)`
/// IST on regular weekdays under Quote 73 and on configured Muhurat dates).
/// Captures `Utc::now()` once and reconciles any midnight rollover against
/// `secs_ist` (Wave 49). O(1).
#[must_use]
pub fn stop_follows_tonights_hold(secs_ist: u32) -> bool {
    use chrono::Timelike;
    let now_ist =
        chrono::Utc::now().with_timezone(&tickvault_common::trading_calendar::ist_offset());
    let date_ist = reconcile_midnight_date(
        now_ist.date_naive(),
        now_ist.time().num_seconds_from_midnight(),
        secs_ist,
    );
    stop_follows_tonights_hold_at(date_ist, secs_ist)
}

/// The SSM parameter the Lambdas read, for `environment` (e.g. `prod`).
#[must_use]
pub fn drain_hold_param(environment: &str) -> String {
    format!("/tickvault/{environment}/drain-hold")
}

/// Whether the hold is judged at `secs_ist` (15:40 to 07:30, wrapping
/// midnight). O(1).
#[must_use]
pub const fn in_hold_window(secs_ist: u64) -> bool {
    secs_ist >= DRAIN_HOLD_START_SECS_IST || secs_ist < DRAIN_HOLD_CEILING_SECS_IST
}

/// Whether the supervisor writes SSM `drain-hold` and latches `HELD_TONIGHT`
/// at `secs_ist` (Wave 47 RT4-#4): `[00:15, 07:30)` IST on regular weekdays,
/// or `[16:15, 07:30)` IST (wrapping midnight) on Muhurat dates. Work
/// measurement, `evening_drain`, and `EVENING_REPLAY_PENDING` remain active
/// across all of [`in_hold_window`]. Pure, O(1).
#[must_use]
pub fn in_ssm_write_window(secs_ist: u64, is_muhurat_day: bool) -> bool {
    if is_muhurat_day {
        !(DRAIN_HOLD_CEILING_SECS_IST..MUHURAT_SSM_WRITE_START_SECS_IST).contains(&secs_ist)
    } else {
        (DRAIN_HOLD_SSM_WRITE_START_SECS_IST..DRAIN_HOLD_CEILING_SECS_IST).contains(&secs_ist)
    }
}

/// The expiry to write at `now_unix`: [`DRAIN_HOLD_TTL_SECS`] ahead, cut at
/// the next 07:30 IST. O(1).
#[must_use]
pub const fn hold_until_unix(now_unix: i64, now_secs_ist: u64) -> i64 {
    let clamped_secs = if now_secs_ist > 86_400 {
        86_400
    } else {
        now_secs_ist
    };
    let to_ceiling = if clamped_secs < DRAIN_HOLD_CEILING_SECS_IST {
        DRAIN_HOLD_CEILING_SECS_IST - clamped_secs
    } else {
        86_400 - clamped_secs + DRAIN_HOLD_CEILING_SECS_IST
    };
    #[allow(clippy::cast_possible_wrap)] // APPROVED: to_ceiling <= 86_400
    let to_ceiling = to_ceiling as i64;
    let ahead = if to_ceiling < DRAIN_HOLD_TTL_SECS {
        to_ceiling
    } else {
        DRAIN_HOLD_TTL_SECS
    };
    now_unix.saturating_add(ahead)
}

/// What is still between the day's data and the database.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DayWork {
    /// Marked skipped-depth buckets.
    pub deferred_marks: usize,
    /// The mark table overflowed (it cannot name every bucket).
    pub deferred_overflowed: bool,
    /// The last after-close pass's buckets a rerun could still finish;
    /// `None` until a pass has finished in this process.
    pub deferred_retryable_left: Option<u64>,
    /// Seconds every after-close pass has been stopping at its disk floor;
    /// `None` when the last pass did not (PR DP-4).
    pub deferred_floor_blocked_secs: Option<u64>,
    /// Non-empty files waiting in the tick, depth, top-volume and audit
    /// spill folders.
    pub spill_files: usize,
    /// Pending tick and depth spill files the replay holds because their
    /// table is not yet ensured in this process (2026-11-07,
    /// `ilp_table_gate`). Shown in [`DayWork::left_text`] but NOT work: they
    /// cannot drain tonight, so they never keep the hold. Their rows stay on
    /// disk and replay once the table is ensured.
    pub spill_files_held_unensured: usize,
    /// Depth spill files saved in full but not emptied yet, because their
    /// hour has just ended or is still running (2026-12-24 audit). Stopping
    /// now would make each read as waiting all of tomorrow's session. Holds
    /// the box for at most two replay rounds past the file's hour, never the
    /// evening WAL restart.
    pub spill_files_to_empty: usize,
    /// Today's sealed-candle spill files not yet confirmed in the database,
    /// plus parked ones; `None` when the folder could not be read.
    pub seal_staged: Option<usize>,
    /// QuestDB's largest WAL apply lag; `None` when unknown.
    pub apply_lag: Option<u64>,
    /// Suspended QuestDB tables; `None` when unknown.
    pub suspended: Option<u64>,
    /// The applied watermark distrusts the sink.
    pub sink_suspect: bool,
    /// WAL segments the unapplied ranges still pin (replay work left for a
    /// boot's catch-up); `None` when the waiting set could not be read.
    pub wal_backlog: Option<u64>,
    /// The backlog keeps the hold: an evening restart will replay it
    /// (`evening_drain::EveningStep::holds`). Set by the supervisor.
    pub wal_holding: bool,
    /// Bytes of old partitions the daily archive leg still has to copy to
    /// S3 and drop, while free space is below its target (PR AA step 6,
    /// owner Quote 51); `None` when that copy work does not hold the box
    /// (nothing left, target met, a stale reading, or the switch off). See
    /// `archive_backlog::backlog_holds`.
    pub archive_backlog_bytes: Option<u64>,
    /// Today's daily Brutex export is due and not sealed or given up, or an
    /// export runs (owner Quote 60). Holds the box (`is_done`), and the
    /// one-hour stall rule does not release it (the export waits for its
    /// gates on purpose; bounded by its 20:45 horizon). Never the evening
    /// WAL restart.
    pub brutex_export_pending: bool,
    /// A Brutex export is running right now. Only this holds the evening
    /// WAL restart back (2026-11-14 review): a restart never cuts an export,
    /// and a DUE export never makes the restart wait, so the day's shed
    /// frames are replayed BEFORE the day is sealed, not after.
    pub brutex_export_running: bool,
    /// Files of the day's raw recording with no verified copy yet, on a day a
    /// table left rows out of the database (owner Quote 68 step 5; `0` on
    /// every other day). Holds the box like the other copy work, never the
    /// evening WAL restart.
    pub raw_copies_waiting: u64,
}

impl DayWork {
    /// Whether the day's data is in the database. Unknown readings count as
    /// not done, the direction that keeps the box up. O(1).
    #[must_use]
    pub fn is_done(&self) -> bool {
        self.data_in_database()
            && self.archive_backlog_bytes.is_none()
            && !self.brutex_export_pending
            && self.raw_copies_waiting == 0
            && self.spill_files_to_empty == 0
    }

    /// [`Self::is_done`] without the archive copy work: the day's data is in
    /// the database, whatever the archiver still has to copy to S3 (PR AA
    /// review). The Quote 31 evening WAL restart reads this, not `is_done`:
    /// the copy work holds the BOX (Quote 51), but it must never keep the
    /// restart that drains the WAL backlog from running. Before, a partition
    /// the archiver failed on every pass kept `is_done` false all night and
    /// the evening restart gave up at 05:00 without running. O(1).
    #[must_use]
    // TEST-EXEMPT: covered by test_regression_archive_backlog_never_blocks_the_evening_restart
    pub fn data_in_database(&self) -> bool {
        let deferred_done = (self.deferred_marks == 0 && !self.deferred_overflowed)
            || self.deferred_retryable_left == Some(0)
            || self.deferred_floor_blocked();
        deferred_done
            && self.spill_files == 0
            && self.seal_staged == Some(0)
            && self.apply_lag.is_some_and(|lag| lag <= DRAIN_HOLD_IDLE_LAG)
            && self.suspended == Some(0)
            && !self.sink_suspect
            && !self.wal_holding
    }

    /// What the evening WAL restart reads as "the day's other work is done":
    /// the day's data is in the database AND no Brutex export is RUNNING
    /// (owner Quote 60), so the restart never cuts an export. A due export
    /// waiting for its gates does not hold the restart: the export waits for
    /// the replay instead (2026-11-14 review). O(1).
    #[must_use]
    // TEST-EXEMPT: covered by test_evening_step_waits_only_while_an_export_runs
    pub fn evening_work_done(&self) -> bool {
        self.data_in_database() && !self.brutex_export_running
    }

    /// Whether the skipped-depth buckets stop holding the box: every pass
    /// has stopped at its disk floor for at least
    /// [`DRAIN_HOLD_FLOOR_BLOCKED_CAP_SECS`] (PR DP-4). O(1).
    #[must_use]
    pub fn deferred_floor_blocked(&self) -> bool {
        self.deferred_floor_blocked_secs
            .is_some_and(|secs| secs >= DRAIN_HOLD_FLOOR_BLOCKED_CAP_SECS)
    }

    /// Marked buckets the disk floor is blocking right now (0 when no pass
    /// is floor-blocked), for [`FLOOR_BLOCKED_BUCKETS_GAUGE`]. O(1).
    #[must_use]
    pub fn floor_blocked_buckets(&self) -> usize {
        if self.deferred_floor_blocked_secs.is_some() {
            self.deferred_marks
        } else {
            0
        }
    }

    /// A short, plain summary for the parameter and the log line.
    #[must_use]
    pub fn left_text(&self) -> String {
        let show = |v: Option<u64>| v.map_or_else(|| "unknown".to_string(), |v| v.to_string());
        format!(
            "depth_buckets={}{}{} spill_files={} seal_files={} db_backlog={} suspended={}{} \
             wal_segments={}{}",
            self.deferred_marks,
            if self.deferred_overflowed {
                "+overflow"
            } else {
                ""
            },
            if self.deferred_floor_blocked_secs.is_some() {
                "+floor_blocked"
            } else {
                ""
            },
            self.spill_files,
            self.seal_staged
                .map_or_else(|| "unknown".to_string(), |v| v.to_string()),
            show(self.apply_lag),
            show(self.suspended),
            if self.sink_suspect {
                " sink_suspect"
            } else {
                ""
            },
            show(self.wal_backlog),
            if self.wal_holding { "+replaying" } else { "" },
        ) + &self
            .archive_backlog_bytes
            .map_or_else(String::new, |bytes| {
                if bytes == crate::archive_backlog::PROVISIONAL_BACKLOG_BYTES {
                    // The first pass of the process is running, unmeasured.
                    " archive_bytes=pass_running".to_string()
                } else {
                    format!(" archive_bytes={bytes}")
                }
            })
            + &if self.spill_files_held_unensured > 0 {
                format!(
                    " spill_files_held_for_table={}",
                    self.spill_files_held_unensured
                )
            } else {
                String::new()
            }
            + &if self.raw_copies_waiting > 0 {
                format!(" raw_copies={}", self.raw_copies_waiting)
            } else {
                String::new()
            }
            + &if self.spill_files_to_empty > 0 {
                format!(" spill_files_to_empty={}", self.spill_files_to_empty)
            } else {
                String::new()
            }
            + if self.brutex_export_running {
                " brutex_export=running"
            } else if self.brutex_export_pending {
                " brutex_export=pending"
            } else {
                ""
            }
    }
}

/// The parameter value: `{"v":1,"state":…,"until_unix":…,"written_unix":…,
/// "left":…}`, the contract the Lambdas parse.
#[must_use]
pub fn hold_value(holding: bool, until_unix: i64, written_unix: i64, left: &str) -> String {
    serde_json::json!({
        "v": 1,
        "state": if holding { "holding" } else { "released" },
        "until_unix": if holding { until_unix } else { 0 },
        "written_unix": written_unix,
        "left": left,
    })
    .to_string()
}

/// Non-empty spill files waiting in `dir` (quarantine excluded). A drained
/// file can be left behind empty, which is not work. Counts the ILP text
/// files AND the framed depth files (`.dspl`, audit K1): the depth folder
/// holds both, and before K1 a night with only framed depth left released the
/// hold with that work undone. Two O(files) listings.
///
/// A file this process already drained to its end is not work either: the
/// replay never empties the newest file in a folder (its writer may still
/// append), so on 2026-10-27 three fully loaded files held the box an hour
/// for nothing and gave up as `stalled`. A file counts only while it has
/// bytes past the drained offset or loaded rows the database has not yet
/// confirmed (`spill_file_pending`, O(1) per file). After a restart the
/// offset is forgotten, so a file counts until the first round re-sends it.
fn waiting_spill_files(dir: &Path) -> usize {
    spill_file_counts(
        dir,
        tickvault_storage::tick_spill_replay::spill_file_held_for_unensured_table,
    )
    .waiting
}

/// Pending spill files in one folder, split by whether they can drain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct SpillFileCounts {
    /// Files the replay can still drain tonight: work that keeps the hold.
    waiting: usize,
    /// Files the replay holds for a table this process has not ensured
    /// (2026-11-07, `ilp_table_gate`). They cannot drain whatever the box
    /// does, so they do not keep the hold; their bytes stay on disk and
    /// replay once the table is ensured. Before, they held the box to 07:30
    /// IST every night (~14 paid hours) and blocked the evening restarts.
    held_unensured: usize,
}

/// [`waiting_spill_files`] with the held-file test `held_unensured` passed
/// in, so a test can drive it without the process-wide ensure flags. A file
/// with bytes past its drained offset or unconfirmed acks is pending; a
/// pending file `held_unensured` accepts is counted apart. O(files).
fn spill_file_counts(dir: &Path, held_unensured: impl Fn(&Path) -> bool) -> SpillFileCounts {
    let mut counts = SpillFileCounts::default();
    for path in tickvault_storage::tick_spill_replay::list_spill_files(dir)
        .into_iter()
        .chain(tickvault_storage::depth_spill_frame::list_framed_spill_files(dir))
    {
        let pending = std::fs::metadata(&path).is_ok_and(|m| {
            tickvault_storage::tick_spill_replay::spill_file_pending(&path, m.len())
        });
        if !pending {
            continue;
        }
        if held_unensured(&path) {
            counts.held_unensured = counts.held_unensured.saturating_add(1);
        } else {
            counts.waiting = counts.waiting.saturating_add(1);
        }
    }
    counts
}

/// The framed and text depth spill files in `dir` that are drained but not
/// emptied yet ([`DayWork::spill_files_to_empty`]). O(files).
fn spill_files_to_empty(dir: &Path, now_unix_secs: u64) -> usize {
    use tickvault_storage::tick_spill_replay as replay;
    replay::list_spill_files(dir)
        .into_iter()
        .chain(tickvault_storage::depth_spill_frame::list_framed_spill_files(dir))
        .filter(|path| {
            std::fs::metadata(path).is_ok_and(|m| {
                replay::drained_file_waits_to_be_emptied(path, m.len(), now_unix_secs)
            })
        })
        .count()
}

/// Seconds the after-close pass has been floor-blocked at `now_unix`, from
/// the start instant it published; `None` when it is not blocked. A clock
/// behind the start reads as 0 seconds (still blocked, not yet capped).
/// Pure, O(1).
#[must_use]
pub fn floor_blocked_secs(since_unix: Option<i64>, now_unix: i64) -> Option<u64> {
    since_unix.map(|since| u64::try_from(now_unix.saturating_sub(since)).unwrap_or(0))
}

/// Sums staged + parked seal spill counts for `day` and, when measuring `day`
/// after IST midnight (`now_date > day` or `now_secs_ist < DRAIN_HOLD_CEILING_SECS_IST`),
/// also sums `day + 1` staged records (taking `max(parked)`) so winter MCX
/// close-seal spills stamped `D+1` keep `drain_hold` active (Wave 48 RT2 #4).
fn measure_seal_staged_with<F>(
    day: chrono::NaiveDate,
    now_date: chrono::NaiveDate,
    now_secs_ist: u64,
    mut read_day: F,
) -> Option<usize>
where
    F: FnMut(chrono::NaiveDate) -> std::io::Result<tickvault_storage::seal_spill::SpillStaged>,
{
    let mut s = read_day(day).ok()?;
    let include_next_day = now_date > day || now_secs_ist < DRAIN_HOLD_CEILING_SECS_IST;
    if include_next_day && let Some(next_day) = day.succ_opt() {
        let next = read_day(next_day).ok()?;
        s.staged = s.staged.saturating_add(next.staged);
        s.parked = s.parked.max(next.parked);
    }
    Some(s.staged.saturating_add(s.parked))
}

/// Measures the day's work. Blocking file I/O: run it off the async workers.
#[must_use]
// TEST-EXEMPT: reads the production spill folders and process globals; each part is unit-tested (waiting_spill_files, is_done, last_pass_retryable_left, wal_apply_lag_max).
pub fn measure_day_work(today_ist: chrono::NaiveDate) -> DayWork {
    use tickvault_storage::audit_spill::AuditSpillTable;
    use tickvault_storage::partition_archive::daily_export as export;
    let marks = tickvault_storage::wal_deferred_depth::deferred_depth().snapshot();
    // The top_volume spill folder left this list on 2026-10-22 (plan item
    // 62, operator Quote 34): nothing replays it any more, so a file left in
    // it would hold the box up all night for work no task will ever do.
    let mut spill_files = 0_usize;
    let mut spill_files_held_unensured = 0_usize;
    for dir in [
        tickvault_storage::tick_persistence::TICK_SPILL_DIR,
        tickvault_storage::depth_persistence::DEPTH_SPILL_DIR,
    ] {
        let counts = spill_file_counts(
            Path::new(dir),
            tickvault_storage::tick_spill_replay::spill_file_held_for_unensured_table,
        );
        spill_files = spill_files.saturating_add(counts.waiting);
        spill_files_held_unensured =
            spill_files_held_unensured.saturating_add(counts.held_unensured);
    }
    for table in AuditSpillTable::ALL {
        spill_files += waiting_spill_files(&table.default_dir());
    }
    let cas_dlq_pending = tickvault_storage::cas_dlq::pending_cas_dlq_files(Path::new(
        tickvault_storage::tick_persistence::TICK_SPILL_DIR,
    ));
    if tickvault_storage::ilp_table_gate::EnsuredTables::current()
        .contains(tickvault_storage::ilp_table_gate::GatedTable::CasSnapshots)
    {
        spill_files = spill_files.saturating_add(cas_dlq_pending);
    } else {
        spill_files_held_unensured = spill_files_held_unensured.saturating_add(cas_dlq_pending);
    }
    let (now_date, now_secs) = export::ist_now();
    let seal_staged = measure_seal_staged_with(
        today_ist,
        now_date,
        u64::from(now_secs),
        tickvault_storage::seal_spill::staged_production_spill_records_for_day,
    );
    DayWork {
        deferred_marks: marks.marked_buckets().len(),
        deferred_overflowed: marks.overflowed,
        deferred_retryable_left:
            crate::dhan_feed_stack::deferred_depth_pass::last_pass_retryable_left(),
        deferred_floor_blocked_secs: floor_blocked_secs(
            crate::dhan_feed_stack::deferred_depth_pass::floor_blocked_since_unix(),
            chrono::Utc::now().timestamp(),
        ),
        spill_files,
        spill_files_held_unensured,
        spill_files_to_empty: spill_files_to_empty(
            Path::new(tickvault_storage::depth_persistence::DEPTH_SPILL_DIR),
            u64::try_from(chrono::Utc::now().timestamp()).unwrap_or(0),
        ),
        seal_staged,
        apply_lag: tickvault_common::ingest_shed::wal_apply_lag_max(),
        suspended: tickvault_common::ingest_shed::wal_suspended_tables(),
        sink_suspect: tickvault_storage::wal_applied_watermark::applied_watermark()
            .is_sink_suspect(),
        wal_backlog: tickvault_storage::wal_unapplied_ranges::backlog_segments(
            &crate::boot_helpers::ws_wal_dir(),
        ),
        // Decided by the supervisor (`evening_drain::evening_step`).
        wal_holding: false,
        archive_backlog_bytes: crate::archive_backlog::held_backlog_bytes(
            chrono::Utc::now().timestamp(),
        ),
        brutex_export_pending: crate::brutex_export_boot::export_pending(),
        brutex_export_running: crate::brutex_export_boot::export_running(),
        raw_copies_waiting: crate::raw_only_boot::copies_waiting(
            today_ist,
            export::arrival_open_from(today_ist, now_date, now_secs),
        ),
    }
}

/// What the supervisor writes after one measurement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoldAction {
    /// Nothing to write.
    None,
    /// Write (or refresh) a hold.
    Hold,
    /// Write the release.
    Release,
}

/// How long the work may show no progress before the hold is released anyway.
/// Holding the box saves data only while something is moving; a reading that
/// never settles (a table that stays behind, a probe that stays blind) would
/// otherwise hold it to 07:30 every night, about 14 hours (security review,
/// 2026-10-21). An hour covers the longest pass seen between progress signals
/// (Assumed): the pass writes rows continuously and QuestDB's backlog falls
/// while it pauses.
pub const DRAIN_HOLD_STALL_SECS: i64 = 3_600;

/// Least age of this process before it makes the planned evening restart
/// (20 min). A deploy's check counts any restart as a crash and puts the old
/// build back, so a restart due right after an install waits until that check
/// is over. Limits in `deploy-aws.yml`: 12.5 min for the app to become ready,
/// about 2 min of log-agent steps, then 1 min of running (about 2 min of
/// polling), so about 17 min from the start at the longest.
const EVENING_RESTART_MIN_UPTIME: Duration = Duration::from_secs(1_200);

/// Whether a process this old may make the planned evening restart. O(1).
fn old_enough_to_restart(uptime: Duration) -> bool {
    uptime >= EVENING_RESTART_MIN_UPTIME
}

/// Tracks whether the day's work is still moving. Pure, O(1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ProgressTracker {
    /// Marks, spill files, seal files, backlog, WAL segments, archive bytes
    /// and raw copies left at the last progress; `u64::MAX` for a part that
    /// was unknown (or, for the archive bytes, not holding) then.
    anchor: [u64; 7],
    /// Pass rows written as of the last reading.
    pass_rows: u64,
    /// Archive partitions dropped (after a verified copy) as of the last
    /// reading (PR AA-G, finding 10).
    archive_drops: u64,
    /// When progress was last seen; `None` before the first reading.
    last_progress_unix: Option<i64>,
}

impl ProgressTracker {
    /// Folds one reading in; `true` when nothing has improved for
    /// [`DRAIN_HOLD_STALL_SECS`]. Improvement is the pass writing rows, or any
    /// part falling below its level at the last progress, which then becomes
    /// the new level. So a backlog that rose while the pass wrote and is now
    /// falling counts (3,000 → 600 after a pass), while one that only swings
    /// up and down around a level does not. Unknown parts never count.
    pub fn observe(&mut self, work: &DayWork, pass_rows: u64, now_unix: i64) -> bool {
        let archive_drops = self.archive_drops;
        self.observe_with_archive(work, pass_rows, archive_drops, now_unix)
    }

    /// [`Self::observe`] that also counts an archive partition DROPPED since
    /// the last reading (`archive_drops` is
    /// `partition_archive::archive_drops_total`) as progress, only while the
    /// archive backlog holds the box (`work.archive_backlog_bytes` is
    /// `Some`), and never re-anchors on it (PR AA-G, finding 10; both limits
    /// added 2026-11-11 after review). The archive backlog reading moves only at
    /// the END of a pass, so a pass longer than an hour that kept freeing
    /// disk was judged stalled; and a reading that rose (new hours past the
    /// floor) and then fell, still above its old level, never counted. Only
    /// an accepted DROP counts: an upload or a verify can repeat every pass
    /// with nothing freed, so a truly stuck backlog still releases after
    /// [`DRAIN_HOLD_STALL_SECS`]. O(1).
    pub fn observe_with_archive(
        &mut self,
        work: &DayWork,
        pass_rows: u64,
        archive_drops: u64,
        now_unix: i64,
    ) -> bool {
        let parts = [
            u64::try_from(work.deferred_marks).unwrap_or(u64::MAX),
            u64::try_from(work.spill_files).unwrap_or(u64::MAX),
            work.seal_staged
                .map_or(u64::MAX, |v| u64::try_from(v).unwrap_or(u64::MAX)),
            work.apply_lag.unwrap_or(u64::MAX),
            work.wal_backlog.unwrap_or(u64::MAX),
            work.archive_backlog_bytes.unwrap_or(u64::MAX),
            work.raw_copies_waiting,
        ];
        let Some(last) = self.last_progress_unix else {
            self.anchor = parts;
            self.pass_rows = pass_rows;
            self.archive_drops = archive_drops;
            self.last_progress_unix = Some(now_unix);
            return false;
        };
        let wrote = pass_rows > self.pass_rows;
        // ⚠ CHANGED 2026-11-11 (PR AA-G review): a drop counts only while
        // the archive backlog is part of the hold. Every leg's drops raise
        // the counter (routine retention included), so before, an unrelated
        // drop kept a stuck spill or deferred-mark hold alive, and re-held a
        // box the stall rule had released. The count is still taken, so a
        // later drop is measured from here.
        let dropped = work.archive_backlog_bytes.is_some() && archive_drops > self.archive_drops;
        self.pass_rows = pass_rows;
        self.archive_drops = archive_drops;
        let fell = self
            .anchor
            .iter()
            .zip(parts)
            .any(|(anchor, part)| part < *anchor);
        if wrote || fell {
            self.anchor = parts;
        }
        if wrote || fell || dropped {
            // ⚠ CHANGED 2026-11-11 (PR AA-G review): a drop alone moves the
            // clock but not the anchor; re-anchoring on it set a swinging
            // part's level at its high point, so its next ordinary dip read
            // as progress and restarted the hour.
            self.last_progress_unix = Some(now_unix);
            return false;
        }
        // Wave-33: use `saturating_sub` so an extreme backward clock glitch
        // (including `i64::MIN`) never overflows or panics, while preserving
        // `last` so transient backward readings cannot trigger a premature
        // stall once the wall clock resumes (pinned by `cov_drain_hold`).
        now_unix.saturating_sub(last) >= DRAIN_HOLD_STALL_SECS
    }

    /// Pauses progress tracking while live MCX capture holds off the evening
    /// WAL restart (Wave 47 RT3-C4 / RT4-#1): clears the progress anchor so
    /// the 1-hour stall timer starts fresh once MCX settles instead of
    /// latching `stalled = true` during ~8 hours of live MCX capture. O(1).
    pub fn pause(&mut self) {
        *self = Self::default();
    }
}

/// The supervisor's state between measurements.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HoldState {
    /// Done readings in a row.
    pub done_streak: u32,
    /// The release has been written and nothing has needed holding since.
    pub released: bool,
    /// When a hold was last written (unix seconds), `None` if never.
    pub last_hold_write: Option<i64>,
}

impl HoldState {
    /// Folds one measurement in and says what to write. Pure, O(1).
    pub fn step(&mut self, done: bool, now_unix: i64) -> HoldAction {
        if done {
            self.done_streak = self.done_streak.saturating_add(1);
            if self.done_streak >= DRAIN_HOLD_DONE_POLLS && !self.released {
                self.released = true;
                self.last_hold_write = None;
                return HoldAction::Release;
            }
            return HoldAction::None;
        }
        self.done_streak = 0;
        self.released = false;
        // Wave-33: if NTP stepped the wall clock backward (`now_unix < at`),
        // refresh the SSM hold immediately rather than waiting for the clock to
        // catch back up while the previous TTL silently expires mid-drain.
        let due = self.last_hold_write.is_none_or(|at| {
            now_unix < at || now_unix.saturating_sub(at) >= DRAIN_HOLD_REFRESH_SECS
        });
        if due {
            self.last_hold_write = Some(now_unix);
            HoldAction::Hold
        } else {
            HoldAction::None
        }
    }
}

/// Whether a stall releases the hold: never while the Brutex export is due
/// or running (2026-11-14 review). The session day waits for its gates
/// until 18:00 on purpose, with nothing moving; releasing at the one-hour
/// stall would stop the box before the export ever ran. Bounded: the export
/// is "due" only until its 20:45 horizon, and nothing holds past 07:30.
/// Pure, O(1).
#[must_use]
pub fn stall_releases_hold(stalled: bool, work: &DayWork) -> bool {
    stalled && !work.brutex_export_pending
}

/// Like [`stall_releases_hold`], additionally exempting live MCX capture
/// (`mcx_blocked`, Wave 47 RT3-C4 / RT4-#1): while MCX holds off the evening
/// WAL restart, the 1-hour stall rule never latches `stalled = true`. Pure,
/// O(1).
#[must_use]
pub fn stall_releases_hold_with_mcx(stalled: bool, work: &DayWork, mcx_blocked: bool) -> bool {
    !mcx_blocked && stall_releases_hold(stalled, work)
}

/// Whether the evening WAL drain will still replay tonight: it holds the box
/// (a restart is planned or waited for) and frames are waiting. Read by the
/// Brutex export (owner Quote 60), which seals the session day only after
/// that replay. Published once a minute by the supervisor; `false` outside
/// the hold window. O(1).
static EVENING_REPLAY_PENDING: AtomicBool = AtomicBool::new(false);

/// [`EVENING_REPLAY_PENDING`]'s value for one evaluation. Pure, O(1).
///
/// `stalled` is the stall rule's verdict this minute
/// ([`stall_releases_hold`]). A stalled evening makes no restart (the
/// supervisor's `restart_now` needs `!stalled`), so no replay comes tonight
/// and the flag is `false` (2026-11-15 audit, fix2252-1: a `Wait` caused by
/// stuck other work kept the flag `true` while the stall rule released the
/// box, so a forced Brutex day waited for a replay that never came).
#[must_use]
pub fn evening_replay_value(
    step: crate::evening_drain::EveningStep,
    wal_backlog: Option<u64>,
    stalled: bool,
) -> bool {
    !stalled && step.holds() && wal_backlog.is_some_and(|n| n > 0)
}

/// Set once the supervisor has stored [`EVENING_REPLAY_PENDING`] in this
/// process (2026-11-14 evening audit). Before that the flag's `false` is
/// only its start value, not a verdict.
static EVENING_REPLAY_PUBLISHED: AtomicBool = AtomicBool::new(false);

/// Whether a WAL replay will still write old rows (2026-11-14 evening
/// audit): the supervisor's `published_value` once it has `published`; on
/// the planned evening restart (`planned_boot`) a replay is pending until
/// then (the export loop starts before the supervisor's first verdict, and
/// that boot exists to replay); and always while a replay is running in this
/// process (`replay_running`: the boot refold or the catch-up drain, which
/// can run on a boot the evening step no longer holds for). Pure, O(1).
#[must_use]
pub fn replay_pending_from(
    published_value: bool,
    published: bool,
    planned_boot: bool,
    replay_running: bool,
) -> bool {
    replay_running || published_value || (!published && planned_boot)
}

/// Whether a WAL replay will still write old rows: one runs in this process,
/// or tonight's evening WAL drain still has one to make (owner Quote 60,
/// 2026-11-14 review and evening audit). Read by the Brutex export. Four
/// atomic loads, O(1).
#[must_use]
// TEST-EXEMPT: loads of the flags; the decision is test_replay_pending_from_holds_until_the_first_publish_on_a_planned_boot and test_evening_replay_value_needs_a_holding_step_and_a_backlog
pub fn evening_replay_pending() -> bool {
    let published = EVENING_REPLAY_PUBLISHED.load(Ordering::Acquire);
    replay_pending_from(
        EVENING_REPLAY_PENDING.load(Ordering::Relaxed),
        published,
        tickvault_storage::wal_replay_frame_cap::planned_evening_drain_boot(),
        tickvault_storage::archive_quiesce::old_hour_replay_registered(),
    )
}

/// The work count the drain hold's stall rule watches: rows the after-close
/// depth pass wrote plus objects the Brutex export placed (owner Quote 60), so
/// a running export is progress. Pure, O(1).
#[must_use]
// TEST-EXEMPT: covered by test_export_objects_count_as_drain_progress
pub fn drain_progress_count(pass_rows: u64, export_objects: u64) -> u64 {
    pass_rows.saturating_add(export_objects)
}

/// Maximum seconds past `repair_start_secs` that `evening_drain` waits for a
/// still-`Pending` contract-name repair before allowing an evening WAL restart
/// (30 minutes: covers normal repair duration without resetting repair's 30m
/// boot grace past `00:35 IST`, while never deadlocking if repair stalled).
const REPAIR_RESTART_HOLD_CAP_SECS: u32 = 1_800;

/// Derives the logical trading session day from a SINGLE IST `(today, secs_ist)`
/// snapshot (Wave 48 C2): eliminates the midnight split-clock TOCTOU where
/// `secs_ist` and `today` were previously read from two separate `Utc::now()`
/// calls. Pure, O(1).
#[must_use]
pub fn hold_session_day_from_ist(today: chrono::NaiveDate, secs_ist: u64) -> chrono::NaiveDate {
    if secs_ist < DRAIN_HOLD_CEILING_SECS_IST {
        today.pred_opt().unwrap_or(today)
    } else {
        today
    }
}

/// Pure rule for whether today's `contract_name_repair` has settled enough for
/// an evening WAL restart (Wave 48 C2): never restarts while repair is running,
/// waits while `Pending` up to `repair_start + REPAIR_RESTART_HOLD_CAP_SECS`
/// so an `00:04..00:14` restart cannot reset repair's 30m boot grace past
/// `00:35 IST`, and immediately unblocks once `Clean` or `GaveUpWithFailures`.
/// Pure, O(1).
#[must_use]
pub fn repair_settled_for_evening_restart_with(
    repair_state: crate::contract_name_repair_boot::RepairDayState,
    repair_running: bool,
    session_secs: u32,
    repair_start: u32,
) -> bool {
    if repair_running {
        return false;
    }
    if repair_state != crate::contract_name_repair_boot::RepairDayState::Pending {
        return true;
    }
    session_secs >= repair_start.saturating_add(REPAIR_RESTART_HOLD_CAP_SECS)
}

fn repair_settled_for_evening_restart(day: chrono::NaiveDate, secs_ist: u64) -> bool {
    let info = tickvault_storage::partition_archive::daily_export::session_info(day);
    if !info.trading && info.muhurat_end_secs.is_none() {
        return true;
    }
    let after_midnight = secs_ist < DRAIN_HOLD_CEILING_SECS_IST;
    let repair_state = crate::contract_name_repair_boot::repair_state_for(day, after_midnight);
    let repair_running = tickvault_storage::contract_name_repair::repair_run_covers_day(day);
    let secs_u32 = u32::try_from(secs_ist).unwrap_or(86_400);
    let session_secs = if after_midnight {
        secs_u32.saturating_add(86_400)
    } else {
        secs_u32
    };
    let repair_start = crate::contract_name_repair_boot::repair_start_secs_for(
        day,
        info.trading,
        info.muhurat_end_secs,
    );
    repair_settled_for_evening_restart_with(
        repair_state,
        repair_running,
        session_secs,
        repair_start,
    )
}

/// Whether the 1-hour stall tracker pauses this minute (Wave 47 RT3-C4 +
/// Wave 48 RT2 #3): pauses while live MCX capture blocks the evening WAL
/// restart OR while `in_ssm_write_window` is still closed, so off-day and
/// pre-midnight waits never burn the 1-hour stall budget or latch `stalled`.
/// Pure, O(1).
#[must_use]
pub fn should_pause_drain_progress(mcx_blocked: bool, secs_ist: u64, is_muhurat_day: bool) -> bool {
    mcx_blocked || !in_ssm_write_window(secs_ist, is_muhurat_day)
}

/// Spawns the drain-hold supervisor for `environment`. Runs for the life of
/// the process; outside 15:40–07:30 IST it only sleeps.
// TEST-EXEMPT: an endless loop over the SSM client; its decisions are HoldState::step, hold_value and hold_until_unix, all unit-tested.
pub fn spawn_drain_hold_supervisor(environment: String) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let param = drain_hold_param(&environment);
        metrics::gauge!(FLOOR_BLOCKED_BUCKETS_GAUGE).set(0.0);
        let mut ssm: Option<aws_sdk_ssm::Client> = None;
        let mut state = HoldState::default();
        let mut progress = ProgressTracker::default();
        let mut stall_reported = false;
        let mut put_failing = false;
        let mut evening_state_bad = false;
        // The supervisor starts with the process.
        let started = std::time::Instant::now();
        loop {
            // Wave 48 C2: derive BOTH `today` and `secs_ist` from ONE `Utc::now()`
            // snapshot so midnight rollover can never pair yesterday's date with
            // `00:00` seconds (or vice versa).
            let now_ist_dt =
                chrono::Utc::now().with_timezone(&tickvault_common::trading_calendar::ist_offset());
            let today = now_ist_dt.date_naive();
            let secs_ist = u64::from(chrono::Timelike::num_seconds_from_midnight(
                &now_ist_dt.time(),
            ));
            if !in_hold_window(secs_ist) {
                state = HoldState::default();
                progress = ProgressTracker::default();
                EVENING_REPLAY_PENDING.store(false, Ordering::Relaxed);
                EVENING_REPLAY_PUBLISHED.store(true, Ordering::Release);
                // Past the hold window's end plus the stop lag, tonight is over.
                if secs_ist >= DRAIN_HOLD_CEILING_SECS_IST + HELD_STOP_LAG_SECS {
                    HELD_TONIGHT.store(false, Ordering::Release);
                }
                tokio::time::sleep(Duration::from_secs(DRAIN_HOLD_EVAL_SECS)).await;
                continue;
            }
            // The evening belongs to the trading day that just closed.
            let day = hold_session_day_from_ist(today, secs_ist);
            let evening_path = Path::new(crate::evening_drain::EVENING_DRAIN_STATE_PATH);
            let measured = tokio::task::spawn_blocking(move || {
                (
                    measure_day_work(day),
                    crate::evening_drain::load_state_for_evening(
                        evening_path,
                        chrono::Utc::now().timestamp(),
                    ),
                    crate::daily_task_marker::daily_marker_exists(
                        crate::dhan_live_crossverify_boot::CROSSVERIFY_MARKER_TASK,
                        day,
                    ),
                    crate::daily_task_marker::daily_marker_exists(
                        crate::coverage_report_boot::SAVED_MARKER_TASK,
                        day,
                    ),
                )
            })
            .await;
            let (mut work, evening, xverify_marker, coverage_marker) = match measured {
                Ok(pair) => pair,
                Err(err) => {
                    // Not measured means not refreshed: repeated, the hold lapses.
                    error!(
                        code = ErrorCode::DrainHold01NotWritten.code_str(),
                        source = "drain_hold_measure_failed",
                        error = %err,
                        "drain hold: the day's work could not be measured this minute, so the \
                         hold was not refreshed; retrying in a minute"
                    );
                    tokio::time::sleep(Duration::from_secs(DRAIN_HOLD_EVAL_SECS)).await;
                    continue;
                }
            };
            let now_unix = chrono::Utc::now().timestamp();
            // Quote 31's evening drain: the WAL backlog holds the box only
            // while a planned restart will replay it (AWS only: elsewhere
            // nothing restarts the process).
            let on_aws = matches!(
                tickvault_core::notification::source_badge::runtime_source(),
                tickvault_core::notification::source_badge::RuntimeSource::Aws
            );
            let evening_day = chrono::Datelike::num_days_from_ce(&day);
            if evening.is_some() {
                evening_state_bad = false;
            }
            if evening.is_none() && !evening_state_bad {
                evening_state_bad = true;
                error!(
                    code = ErrorCode::DrainHold01NotWritten.code_str(),
                    source = "evening_drain_state",
                    path = crate::evening_drain::EVENING_DRAIN_STATE_PATH,
                    "evening drain: the state file cannot be read, so no restart is made (its \
                     count could not be kept); the WAL backlog waits for the next boot"
                );
            }
            let evening_step = match evening {
                Some(evening) if on_aws => crate::evening_drain::evening_step(
                    &evening,
                    evening_day,
                    // Owner Quote 60: the restart waits for the export.
                    work.evening_work_done(),
                    crate::evening_drain::crossverify_settled(xverify_marker, secs_ist)
                        && crate::evening_drain::coverage_settled(coverage_marker, secs_ist)
                        && repair_settled_for_evening_restart(day, secs_ist)
                        && crate::tick_conservation::recheck_settled(secs_ist),
                    work.wal_backlog,
                    now_unix,
                    secs_ist,
                ),
                _ => crate::evening_drain::EveningStep::Idle,
            };
            // Wave-12 + Wave-47 (RT3-C4 / RT4-#1) + Wave-48 (C2): never trigger
            // a planned evening-drain self-restart during an upcoming/active
            // Diwali Muhurat session OR during live Choice B MCX capture on a
            // regular MCX trading day (weekends/holidays/Muhurat/`own_session`
            // days never block manual WAL drains). Pass wall-clock `today` (NOT
            // pre-decremented `day`) to `restart_blocked_by_mcx_session`,
            // which itself resolves `< 05:00` via `archive_session_day` so
            // cross-midnight evaluation never double-decrements.
            let is_muhurat_day = uses_early_ssm_write_window(day);
            let mcx_blocked = !is_muhurat_day
                && crate::evening_drain::is_mcx_trading_day(day)
                && crate::evening_drain::restart_blocked_by_mcx_session(
                    today,
                    u32::try_from(secs_ist).unwrap_or(86_400),
                );
            let evening_step = if evening_step == crate::evening_drain::EveningStep::Restart
                && (crate::evening_drain::evening_restart_blocked_by_muhurat(day, secs_ist)
                    || mcx_blocked)
            {
                crate::evening_drain::EveningStep::Wait
            } else {
                evening_step
            };
            if let Some(evening) = evening.filter(|e| {
                evening_step == crate::evening_drain::EveningStep::GaveUp
                    && !(e.day == evening_day && e.gave_up)
            }) {
                // Latch the verdict so it cannot flip back as the count moves.
                let latched = crate::evening_drain::state_for_give_up(&evening, evening_day);
                let stored = tokio::task::spawn_blocking(move || {
                    crate::evening_drain::store_state(evening_path, &latched)
                })
                .await;
                if matches!(stored, Ok(Ok(()))) {
                    info!(
                        left = %work.left_text(),
                        restarts = evening.restarts,
                        "evening drain: no more restarts tonight (cap, clock or no progress); the \
                         WAL backlog no longer holds the box and waits for the next boot"
                    );
                }
            }
            work.wal_holding = evening_step.holds();
            #[allow(clippy::cast_precision_loss)] // APPROVED: a bucket count, far below 2^53
            let floor_blocked = work.floor_blocked_buckets() as f64;
            metrics::gauge!(FLOOR_BLOCKED_BUCKETS_GAUGE).set(floor_blocked);
            // An object the Brutex export placed or a Tier-3 CAS DLQ row
            // replayed is progress too (Quote 60 / Wave-25).
            let pass_rows = drain_progress_count(
                crate::dhan_feed_stack::deferred_depth_pass::pass_rows_written_total()
                    .saturating_add(
                        tickvault_storage::cas_persistence::cas_live_snapshot().dlq_replayed,
                    ),
                tickvault_storage::partition_archive::daily_export::objects_placed_total(),
            );
            // A due or running Brutex export is never released by the stall
            // rule (2026-11-14 review). While live MCX capture blocks the
            // evening WAL restart (`mcx_blocked`, Wave 47 RT3-C4 / RT4-#1) or
            // before `in_ssm_write_window` opens (Wave 48 RT2 #3), pause the
            // progress tracker so off-day/pre-midnight waits never burn the 1h
            // stall budget or latch `stalled = true`.
            let observed_stalled =
                if should_pause_drain_progress(mcx_blocked, secs_ist, is_muhurat_day) {
                    progress.pause();
                    false
                } else {
                    progress.observe_with_archive(
                        &work,
                        pass_rows,
                        tickvault_storage::partition_archive::archive_drops_total(),
                        now_unix,
                    )
                };
            let stalled = stall_releases_hold(
                stall_releases_hold_with_mcx(observed_stalled, &work, mcx_blocked),
                &work,
            );
            // Published after the stall verdict (2026-11-15 audit,
            // fix2252-1): a stalled evening makes no restart, so no replay.
            EVENING_REPLAY_PENDING.store(
                evening_replay_value(evening_step, work.wal_backlog, stalled),
                Ordering::Relaxed,
            );
            EVENING_REPLAY_PUBLISHED.store(true, Ordering::Release);
            let done = work.is_done();
            let restart_now =
                evening_step == crate::evening_drain::EveningStep::Restart && !stalled;
            // Until then the step stays `Restart`, so the hold stays too.
            let restart_now = restart_now && old_enough_to_restart(started.elapsed());
            if !in_ssm_write_window(secs_ist, is_muhurat_day) {
                // Wave 47 RT4-#4 + Wave 48 C2: keep `measure_day_work`,
                // `evening_drain`, and `EVENING_REPLAY_PENDING` active from
                // 15:45 IST, while SSM `drain-hold` writes and planned evening
                // restarts wait until `in_ssm_write_window` opens (`00:00 IST`
                // on regular weekdays / `16:15 IST` on Muhurat days) and
                // repair has settled so every restart is protected by a fresh
                // SSM hold and cannot reset repair's 30m boot grace.
                state = HoldState::default();
                tokio::time::sleep(Duration::from_secs(DRAIN_HOLD_EVAL_SECS)).await;
                continue;
            }
            if restart_now {
                // Refresh the hold this minute, so the restarted process
                // finds a fresh one while it boots.
                state.last_hold_write = None;
            }
            if stalled && !done && !stall_reported {
                stall_reported = true;
                warn!(
                    left = %work.left_text(),
                    stall_secs = DRAIN_HOLD_STALL_SECS,
                    "drain hold given up: nothing has moved for an hour, so holding the box \
                     would only cost money. The work stays on disk for the next evening"
                );
            }
            if !stalled {
                stall_reported = false;
            }
            let action = state.step(done || stalled, now_unix);
            let mut left = work.left_text();
            if stalled && !done {
                left.push_str(" stalled");
            }
            let value = match action {
                HoldAction::None => None,
                HoldAction::Hold => Some(hold_value(
                    true,
                    hold_until_unix(now_unix, secs_ist),
                    now_unix,
                    &left,
                )),
                HoldAction::Release => Some(hold_value(false, 0, now_unix, &left)),
            };
            if let Some(value) = value {
                if ssm.is_none() {
                    ssm = Some(
                        tickvault_core::auth::secret_manager::create_ssm_client_public().await,
                    );
                }
                let written = match &ssm {
                    Some(client) => put_hold(client, &param, &value).await,
                    None => Err("no SSM client".to_string()),
                };
                match written {
                    Ok(()) => {
                        // Only a HOLD marks the night held: a release-only
                        // evening (nothing to hold) keeps its stops loud
                        // outside the usual window.
                        if action == HoldAction::Hold {
                            HELD_TONIGHT.store(true, Ordering::Release);
                        }
                        if put_failing {
                            put_failing = false;
                            info!(param = %param, "drain hold: SSM write recovered");
                        }
                        if action == HoldAction::Release {
                            info!(
                                param = %param,
                                left = %left,
                                "drain hold released: the day's data is in the database, so the \
                                 next scheduled check may stop the box"
                            );
                        } else {
                            info!(
                                param = %param,
                                left = %left,
                                "drain hold written: the day's data is not all in the database \
                                 yet, so the scheduled stops keep the box running"
                            );
                        }
                        // A fresh hold is in place: restart now if due.
                        if let Some(evening) =
                            evening.filter(|_| restart_now && action == HoldAction::Hold)
                        {
                            request_evening_restart(&evening, evening_day, &work, now_unix).await;
                        }
                    }
                    Err(reason) => {
                        // Retry at the next measurement instead of waiting a
                        // whole refresh period.
                        if action == HoldAction::Hold {
                            state.last_hold_write = None;
                        } else {
                            state.released = false;
                            state.done_streak = DRAIN_HOLD_DONE_POLLS.saturating_sub(1);
                        }
                        if !put_failing {
                            put_failing = true;
                            error!(
                                code = ErrorCode::DrainHold01NotWritten.code_str(),
                                source = "drain_hold_put_failed",
                                param = %param,
                                error = %reason,
                                left = %left,
                                "drain hold could not be written to SSM — the box may be stopped \
                                 before the day's data is in the database. Nothing is lost: the \
                                 work stays on disk for the next evening"
                            );
                        }
                    }
                }
            }
            tokio::time::sleep(Duration::from_secs(DRAIN_HOLD_EVAL_SECS)).await;
        }
    })
}

/// Records the evening restart and asks `main` for it (Quote 31's evening
/// drain). The record is written first and the restart asked only when it
/// landed: an unrecorded restart would not count toward the evening's cap.
// TEST-EXEMPT: file I/O and a Notify around evening_drain::state_for_restart and request_self_restart, both unit-tested.
async fn request_evening_restart(
    evening: &crate::evening_drain::EveningState,
    day: i32,
    work: &DayWork,
    now_unix: i64,
) {
    let backlog = work.wal_backlog.unwrap_or(0);
    let next = crate::evening_drain::state_for_restart(evening, day, backlog, now_unix);
    let path = Path::new(crate::evening_drain::EVENING_DRAIN_STATE_PATH);
    let stored =
        tokio::task::spawn_blocking(move || crate::evening_drain::store_state(path, &next)).await;
    match stored {
        Ok(Ok(())) => {
            info!(
                restart = next.restarts,
                wal_segments = backlog,
                "evening drain: the day's work is in the database and WAL segments still wait \
                 for replay, so the app restarts to replay them; the hold stays in place"
            );
            crate::evening_drain::request_self_restart();
        }
        Ok(Err(err)) => error!(
            code = ErrorCode::DrainHold01NotWritten.code_str(),
            source = "evening_drain_state",
            error = %err,
            "evening drain: the restart could not be recorded, so it is not made this minute"
        ),
        Err(err) => error!(
            code = ErrorCode::DrainHold01NotWritten.code_str(),
            source = "evening_drain_state",
            error = %err,
            "evening drain: the restart record task failed, so it is not made this minute"
        ),
    }
}

/// One SSM write of the hold, under [`DRAIN_HOLD_PUT_TIMEOUT`]. Also used by
/// `feed_address_proof` for its own small parameter.
// TEST-EXEMPT: a single AWS SDK call; the value it writes is unit-tested via hold_value, and the decision to write via HoldState::step.
pub(crate) async fn put_hold(
    ssm: &aws_sdk_ssm::Client,
    param: &str,
    value: &str,
) -> Result<(), String> {
    let put = ssm
        .put_parameter()
        .name(param)
        .value(value)
        .r#type(aws_sdk_ssm::types::ParameterType::String)
        .overwrite(true)
        .send();
    match tokio::time::timeout(DRAIN_HOLD_PUT_TIMEOUT, put).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(err)) => Err(aws_sdk_ssm::error::DisplayErrorContext(&err).to_string()),
        Err(_) => Err("timed out".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn done_work() -> DayWork {
        DayWork {
            deferred_retryable_left: Some(0),
            seal_staged: Some(0),
            apply_lag: Some(0),
            suspended: Some(0),
            ..DayWork::default()
        }
    }

    /// Owner Quote 60: a due Brutex export holds the box.
    #[test]
    fn test_brutex_export_pending_keeps_day_not_done() {
        assert!(done_work().is_done());
        let work = DayWork {
            brutex_export_pending: true,
            ..done_work()
        };
        assert!(!work.is_done());
        assert!(work.left_text().ends_with(" brutex_export=pending"));
        assert!(!done_work().left_text().contains("brutex"));
    }

    /// Quote 68 step 5: a raw recording that is the only copy of some rows
    /// holds the box until it is copied, never the evening WAL restart; a
    /// copy that lands is progress, and one that never does still ends with
    /// the one-hour stall rule.
    #[test]
    fn test_raw_copies_waiting_hold_the_box_and_count_as_progress() {
        let waiting = |n| DayWork {
            raw_copies_waiting: n,
            ..done_work()
        };
        assert!(!waiting(2).is_done());
        assert!(waiting(2).data_in_database() && waiting(2).evening_work_done());
        assert!(waiting(2).left_text().ends_with(" raw_copies=2"));
        assert!(!done_work().left_text().contains("raw_copies"));
        let mut t = ProgressTracker::default();
        assert!(!t.observe(&waiting(2), 0, 0));
        assert!(!t.observe(&waiting(1), 0, DRAIN_HOLD_STALL_SECS));
        assert!(!t.observe(&waiting(1), 0, 2 * DRAIN_HOLD_STALL_SECS - 1));
        assert!(t.observe(&waiting(1), 0, 2 * DRAIN_HOLD_STALL_SECS));
    }

    /// Regression (2026-12-24 audit): a depth spill file saved in full but
    /// not emptied keeps the box up, or tomorrow's replay hold leaves it
    /// looking unsaved all session. The evening WAL restart does not wait.
    #[test]
    fn test_regression_a_saved_spill_file_not_yet_emptied_holds_the_box() {
        let work = DayWork {
            spill_files_to_empty: 1,
            ..done_work()
        };
        assert!(!work.is_done());
        assert!(work.data_in_database() && work.evening_work_done());
        assert!(work.left_text().ends_with(" spill_files_to_empty=1"));
        assert!(!done_work().left_text().contains("to_empty"));
        // An empty file, a file with rows still to post and a missing folder
        // are not in this count.
        let dir = std::env::temp_dir().join(format!("tv-drain-to-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(spill_files_to_empty(&dir, 3_600), 0);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("depth-dhan-1.dspl"), b"").unwrap();
        std::fs::write(dir.join("depth-dhan-1.ilp"), b"row\n").unwrap();
        assert_eq!(spill_files_to_empty(&dir, 3_600), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// ... but never the evening WAL restart, which waits for it instead.
    #[test]
    fn test_brutex_export_pending_does_not_block_data_in_database() {
        let work = DayWork {
            brutex_export_pending: true,
            ..done_work()
        };
        assert!(work.data_in_database());
    }

    /// Regression (2026-11-14 review, HIGH): the evening restart waits only
    /// while an export RUNS (a restart never cuts one); an export that is
    /// merely due no longer makes it wait, so the day's shed frames are
    /// replayed before the export seals the day, not after.
    #[test]
    fn test_evening_step_waits_only_while_an_export_runs() {
        let pending = DayWork {
            brutex_export_pending: true,
            ..done_work()
        };
        let running = DayWork {
            brutex_export_pending: true,
            brutex_export_running: true,
            ..done_work()
        };
        assert!(done_work().evening_work_done());
        assert!(
            pending.evening_work_done(),
            "a due export never holds the restart"
        );
        assert!(!running.evening_work_done());
        assert!(running.left_text().ends_with(" brutex_export=running"));
        let state = crate::evening_drain::EveningState::default();
        let evening = 17 * 3600;
        let step = |done: bool| {
            crate::evening_drain::evening_step(&state, 1, done, true, Some(9), 1_000_000, evening)
        };
        assert_eq!(
            step(running.evening_work_done()),
            crate::evening_drain::EveningStep::Wait
        );
        assert_ne!(
            step(pending.evening_work_done()),
            crate::evening_drain::EveningStep::Wait,
            "the restart may go while the export only waits"
        );
    }

    /// Regression (2026-11-14 review, MEDIUM): the one-hour stall rule never
    /// releases the hold while the export is due or running.
    #[test]
    fn test_stall_releases_hold_never_for_a_due_export() {
        let pending = DayWork {
            brutex_export_pending: true,
            ..done_work()
        };
        assert!(stall_releases_hold(true, &done_work()));
        assert!(!stall_releases_hold(true, &pending));
        assert!(!stall_releases_hold(false, &done_work()));
    }

    /// Regression (2026-11-14 review, HIGH): the export reads a pending
    /// evening replay only while a holding step has frames to replay.
    #[test]
    fn test_evening_replay_value_needs_a_holding_step_and_a_backlog() {
        use crate::evening_drain::EveningStep;
        assert!(evening_replay_value(EveningStep::Wait, Some(3), false));
        assert!(evening_replay_value(EveningStep::Restart, Some(1), false));
        assert!(!evening_replay_value(EveningStep::Wait, Some(0), false));
        assert!(!evening_replay_value(EveningStep::Wait, None, false));
        assert!(!evening_replay_value(EveningStep::Idle, Some(3), false));
        assert!(!evening_replay_value(EveningStep::GaveUp, Some(3), false));
    }

    /// 2026-12-25: a planned evening restart a few minutes after an install
    /// read as a crash of the new build, which was then rolled back.
    #[test]
    fn test_old_enough_to_restart_outlasts_a_deploys_check() {
        assert!(!old_enough_to_restart(Duration::ZERO));
        assert!(!old_enough_to_restart(Duration::from_secs(1_199)));
        assert!(old_enough_to_restart(Duration::from_secs(1_200)));
        // The wait is over long before the stall rule gives the evening up.
        assert!(EVENING_RESTART_MIN_UPTIME.as_secs() * 2 < DRAIN_HOLD_STALL_SECS.unsigned_abs());
    }

    /// Regression (2026-11-15 audit, fix2252-1, MEDIUM): an evening that
    /// waits on stuck other work (`other_done` false) and has stalled makes
    /// no restart, so the published flag reads "no replay" and a forced
    /// Brutex day that is not at its last chance runs. Before, the flag stayed
    /// `true` on every `Wait`, the stall rule released the box, and the day
    /// was never tried that night.
    #[test]
    fn test_evening_replay_value_is_false_when_the_evening_stalled() {
        use crate::brutex_export_boot as bx;
        use crate::evening_drain::EveningStep;
        let state = crate::evening_drain::EveningState::default();
        let step = crate::evening_drain::evening_step(
            &state,
            739_000,
            false,
            true,
            Some(30),
            1_800_000_000,
            19 * 3_600,
        );
        assert_eq!(
            step,
            EveningStep::Wait,
            "stuck other work: the evening waits"
        );
        assert!(
            evening_replay_value(step, Some(30), false),
            "not stalled yet: the restart may still come"
        );
        let stalled = stall_releases_hold(true, &done_work());
        let pending = evening_replay_value(step, Some(30), stalled);
        assert!(!pending, "stalled: no restart, so no replay tonight");
        let gates = bx::Gates {
            seal_applied: None,
            candles_final: None,
            repair: None,
            repair_running: false,
            arrival_hours_open: None,
            wal_backlog: Some(30),
            evening_replay_pending: pending,
            depth_pass_floor_blocked: false,
        };
        let reasons = bx::compose_reasons(Vec::new(), gates);
        // A forced day four days back, not at its last chance.
        let blocked = bx::blocks_even_forced(&reasons, false, false);
        assert!(!blocked, "reasons {reasons:?} must not hold the forced day");
        let st = bx::DayState::default();
        assert_eq!(
            bx::past_day_step(st, 0, bx::ready(&reasons), true, blocked),
            bx::DayStep::Run
        );
    }

    /// Regression (2026-11-14 evening audit, MEDIUM): the flag starts
    /// `false` in a new process and the Brutex export loop starts before the
    /// supervisor's first verdict. On the planned evening restart that start
    /// value no longer reads as "no replay"; a replay running in this
    /// process always reads as pending, whatever was published; once the
    /// supervisor has published, its verdict stands.
    #[test]
    fn test_replay_pending_from_holds_until_the_first_publish_on_a_planned_boot() {
        // value, published, planned boot, replay running
        assert!(replay_pending_from(false, false, true, false));
        assert!(!replay_pending_from(false, true, true, false));
        assert!(replay_pending_from(true, true, true, false));
        assert!(!replay_pending_from(false, false, false, false));
        assert!(replay_pending_from(false, true, false, true));
        assert!(replay_pending_from(false, false, false, true));
        // The wiring (every store marked published; the loads) is pinned by
        // `chaos_combined_evening_drain.rs`, which reads this file's source.
    }

    /// Owner Quote 60: an object the export placed moves the stall clock.
    #[test]
    fn test_export_objects_count_as_drain_progress() {
        assert!(drain_progress_count(5, 1) > drain_progress_count(5, 0));
        assert_eq!(drain_progress_count(u64::MAX, 1), u64::MAX);
    }

    /// `measure_day_work` reads the export scheduler's pending flag.
    #[test]
    fn test_measure_day_work_reads_the_export_pending_flag() {
        let day = chrono::NaiveDate::from_ymd_opt(2026, 10, 29).expect("date");
        crate::brutex_export_boot::set_export_pending_for_test(true);
        let pending = measure_day_work(day).brutex_export_pending;
        crate::brutex_export_boot::set_export_pending_for_test(false);
        assert!(pending);
        assert!(!measure_day_work(day).brutex_export_pending);
    }

    // Regression: 2026-11-05 (PR DP-4) — the after-close pass stopped ~700
    // times at its disk floor while the marked depth buckets held the box up
    // to the 07:30 IST ceiling. Floor-blocked buckets hold for one hour, then
    // stop holding.
    #[test]
    fn test_regression_dp4_floor_blocked_depth_buckets_hold_at_most_an_hour() {
        let blocked = |secs: Option<u64>| DayWork {
            deferred_marks: 40,
            deferred_retryable_left: Some(40),
            deferred_floor_blocked_secs: secs,
            ..done_work()
        };
        assert!(!blocked(None).is_done(), "not floor-blocked: holds");
        assert!(!blocked(Some(0)).is_done(), "just blocked: holds");
        assert!(
            !blocked(Some(DRAIN_HOLD_FLOOR_BLOCKED_CAP_SECS - 1)).is_done(),
            "inside the hour: holds"
        );
        assert!(
            blocked(Some(DRAIN_HOLD_FLOOR_BLOCKED_CAP_SECS)).is_done(),
            "an hour blocked: released"
        );
        // Other work still holds the box on its own.
        let with_spill = DayWork {
            spill_files: 2,
            ..blocked(Some(DRAIN_HOLD_FLOOR_BLOCKED_CAP_SECS))
        };
        assert!(!with_spill.is_done());
        assert_eq!(blocked(Some(5)).floor_blocked_buckets(), 40);
        assert_eq!(blocked(None).floor_blocked_buckets(), 0);
        assert!(blocked(Some(5)).left_text().contains("+floor_blocked"));
        assert!(!blocked(None).left_text().contains("+floor_blocked"));
    }

    #[test]
    fn test_deferred_floor_blocked_only_past_the_cap_and_floor_blocked_buckets_while_blocked() {
        let work = |secs: Option<u64>| DayWork {
            deferred_marks: 7,
            deferred_retryable_left: Some(7),
            deferred_floor_blocked_secs: secs,
            ..done_work()
        };
        assert!(!work(None).deferred_floor_blocked());
        assert!(!work(Some(1)).deferred_floor_blocked(), "inside the hour");
        assert!(work(Some(DRAIN_HOLD_FLOOR_BLOCKED_CAP_SECS)).deferred_floor_blocked());
        assert_eq!(work(Some(1)).floor_blocked_buckets(), 7);
        assert_eq!(work(None).floor_blocked_buckets(), 0);
    }

    #[test]
    fn test_floor_blocked_secs_from_the_published_start() {
        assert_eq!(floor_blocked_secs(None, 1_000), None);
        assert_eq!(floor_blocked_secs(Some(400), 1_000), Some(600));
        assert_eq!(
            floor_blocked_secs(Some(2_000), 1_000),
            Some(0),
            "a clock behind the start reads 0"
        );
    }

    static HELD_TONIGHT_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn stop_follows_tonights_hold_only_after_a_hold_and_only_out_of_hours() {
        let _guard = HELD_TONIGHT_TEST_LOCK.lock().expect("lock");
        let t = |h: u32, m: u32| h * 3_600 + m * 60;
        HELD_TONIGHT.store(false, Ordering::Release);
        assert!(
            !stop_follows_tonights_hold(t(1, 30)),
            "no hold tonight: stays loud"
        );
        HELD_TONIGHT.store(true, Ordering::Release);
        // 2026-12-30 (Quote 73): held-stop window is [16:25, 07:40) IST wrapping midnight.
        assert!(
            !stop_follows_tonights_hold(t(16, 25) - 1),
            "16:24:59 IST stays loud"
        );
        assert!(
            stop_follows_tonights_hold(t(16, 25)),
            "16:25 IST, the stop window opens"
        );
        assert!(
            stop_follows_tonights_hold(t(16, 30)),
            "16:30 IST daily stop of a held box"
        );
        assert!(
            stop_follows_tonights_hold(t(23, 55)),
            "23:55 IST held past close"
        );
        assert!(
            stop_follows_tonights_hold(t(23, 59)),
            "23:59 IST before midnight wrap"
        );
        assert!(
            stop_follows_tonights_hold(t(0, 0)),
            "00:00 IST midnight wrap"
        );
        assert!(
            stop_follows_tonights_hold(t(0, 5)),
            "00:05 IST post-midnight hold"
        );
        assert!(
            stop_follows_tonights_hold(t(0, 30)),
            "00:30 IST post-midnight hold"
        );
        assert!(
            stop_follows_tonights_hold(t(1, 30)),
            "01:30 IST after a hold"
        );
        assert!(
            stop_follows_tonights_hold(t(7, 29)),
            "07:29 IST before hold ceiling"
        );
        assert!(
            stop_follows_tonights_hold(t(7, 31)),
            "07:31 IST inside 07:30 + 600s curfew stop lag"
        );
        assert!(
            stop_follows_tonights_hold(t(7, 35)),
            "the 07:35 curfew stop"
        );
        assert!(
            !stop_follows_tonights_hold(t(7, 40)),
            "07:40 IST past the held-stop lag"
        );
        assert!(
            !stop_follows_tonights_hold(t(8, 30)),
            "08:30 IST is a new day"
        );
        assert!(
            !stop_follows_tonights_hold(t(11, 0)),
            "mid-session stays loud"
        );
        HELD_TONIGHT.store(false, Ordering::Release);
    }

    #[test]
    fn observe_reports_a_stall_only_after_an_hour_without_any_progress() {
        let stuck = DayWork {
            apply_lag: Some(40),
            ..done_work()
        };
        let mut t = ProgressTracker::default();
        assert!(!t.observe(&stuck, 0, 0), "the first reading is a baseline");
        assert!(!t.observe(&stuck, 0, DRAIN_HOLD_STALL_SECS - 1));
        assert!(
            t.observe(&stuck, 0, DRAIN_HOLD_STALL_SECS),
            "an hour with nothing moving"
        );
        // The pass writing rows is progress, and it resets the clock.
        assert!(!t.observe(&stuck, 10, DRAIN_HOLD_STALL_SECS + 60));
        assert!(!t.observe(&stuck, 10, 2 * DRAIN_HOLD_STALL_SECS));
        assert!(t.observe(&stuck, 10, 2 * DRAIN_HOLD_STALL_SECS + 60));
        // A falling backlog is progress.
        let lower = DayWork {
            apply_lag: Some(30),
            ..done_work()
        };
        assert!(!t.observe(&lower, 10, 3 * DRAIN_HOLD_STALL_SECS));
    }

    /// Hostile review (2026-10-21): a backlog that rose while the pass wrote
    /// and is now falling is progress; one that only swings around a level
    /// is not.
    #[test]
    fn observe_counts_a_falling_backlog_after_a_rise_but_not_a_swing() {
        let lag = |l: u64| DayWork {
            deferred_marks: 3,
            apply_lag: Some(l),
            ..done_work()
        };
        let mut t = ProgressTracker::default();
        assert!(!t.observe(&lag(12), 0, 0));
        // The pass writes; the backlog rises to 3,000 meanwhile.
        assert!(!t.observe(&lag(3_000), 500, 60));
        // The pass pauses; the backlog falls for over an hour.
        let mut now = 60;
        for l in [2_500, 2_000, 1_500, 1_000, 600] {
            now += 900;
            assert!(!t.observe(&lag(l), 500, now), "falling to {l} is progress");
        }
        // Swinging between 600 and 650 for an hour is not.
        for (i, l) in [650, 600, 650, 600, 650].into_iter().enumerate() {
            now += 900;
            let stalled = t.observe(&lag(l), 500, now);
            assert_eq!(stalled, i >= 3, "swing step {i}");
        }
    }

    #[test]
    fn observe_never_counts_an_unknown_reading_as_progress() {
        let blind = DayWork {
            apply_lag: None,
            seal_staged: None,
            ..done_work()
        };
        let mut t = ProgressTracker::default();
        assert!(!t.observe(&blind, 0, 0));
        assert!(
            t.observe(&blind, 0, DRAIN_HOLD_STALL_SECS),
            "a blind probe holds for an hour, not all night"
        );
        // A rising part is not progress either.
        let worse = DayWork {
            spill_files: 5,
            ..blind
        };
        assert!(t.observe(&worse, 0, DRAIN_HOLD_STALL_SECS + 60));
    }

    #[test]
    fn drain_hold_param_names_the_environment() {
        assert_eq!(drain_hold_param("prod"), "/tickvault/prod/drain-hold");
    }

    #[test]
    fn in_hold_window_covers_the_evening_and_night_only() {
        assert!(!in_hold_window(DRAIN_HOLD_START_SECS_IST - 1));
        assert!(in_hold_window(DRAIN_HOLD_START_SECS_IST));
        assert!(in_hold_window(63_000), "17:30 IST");
        assert!(in_hold_window(0), "midnight");
        assert!(in_hold_window(DRAIN_HOLD_CEILING_SECS_IST - 1));
        assert!(!in_hold_window(DRAIN_HOLD_CEILING_SECS_IST), "07:30 IST");
        assert!(!in_hold_window(9 * 3_600 + 15 * 60), "the session");
    }

    #[test]
    fn hold_until_unix_never_passes_the_morning_ceiling() {
        let now = 1_800_000_000;
        // Evening: a full TTL ahead.
        assert_eq!(hold_until_unix(now, 63_000), now + DRAIN_HOLD_TTL_SECS);
        // 07:25 IST: only five minutes left to the ceiling.
        assert_eq!(
            hold_until_unix(now, DRAIN_HOLD_CEILING_SECS_IST - 300),
            now + 300
        );
        // 23:59 IST: a TTL ahead (the ceiling is hours away).
        assert_eq!(hold_until_unix(now, 86_399), now + DRAIN_HOLD_TTL_SECS);
    }

    proptest::proptest! {
        /// The written expiry never reaches past the next 07:30 IST and never
        /// more than the TTL ahead, at any time inside the window.
        #[test]
        fn hold_until_is_bounded(secs in 0u64..86_400, now in 1_700_000_000i64..1_900_000_000) {
            proptest::prop_assume!(in_hold_window(secs));
            let until = hold_until_unix(now, secs);
            proptest::prop_assert!(until > now);
            proptest::prop_assert!(until - now <= DRAIN_HOLD_TTL_SECS);
            let to_ceiling = if secs < DRAIN_HOLD_CEILING_SECS_IST {
                DRAIN_HOLD_CEILING_SECS_IST - secs
            } else {
                86_400 - secs + DRAIN_HOLD_CEILING_SECS_IST
            };
            proptest::prop_assert!(until - now <= i64::try_from(to_ceiling).unwrap());
        }
    }

    // PR AA step 6 (AA-5, owner Quote 51): copy work the daily archive leg
    // still has to do holds the box, shows in the parameter, and its fall
    // counts as progress; a stuck backlog still releases after an hour.
    #[test]
    fn test_archive_backlog_holds_and_its_fall_is_progress() {
        let holding = |bytes: u64| DayWork {
            archive_backlog_bytes: Some(bytes),
            ..done_work()
        };
        assert!(!holding(5).is_done(), "copy work left holds the box");
        assert!(done_work().is_done(), "no copy work (None) does not hold");
        assert!(holding(5).left_text().contains("archive_bytes=5"));
        assert!(!done_work().left_text().contains("archive_bytes"));

        let mut tracker = ProgressTracker::default();
        let t0 = 1_000_000;
        assert!(!tracker.observe(&holding(900), 0, t0));
        // Bytes fall: progress, the stall clock restarts.
        assert!(!tracker.observe(&holding(400), 0, t0 + DRAIN_HOLD_STALL_SECS - 1));
        assert!(!tracker.observe(&holding(400), 0, t0 + DRAIN_HOLD_STALL_SECS + 10));
        // Stuck for an hour after the last fall: released anyway.
        assert!(tracker.observe(&holding(400), 0, t0 + 2 * DRAIN_HOLD_STALL_SECS - 1));
    }

    // Regression: 2026-11-09 — PR AA-G (finding 10). The backlog reading
    // moves only at the end of a pass, so a pass that kept dropping
    // partitions for over an hour was judged stalled and the box released
    // with copy work left.
    #[test]
    fn test_regression_archive_drop_mid_pass_is_progress() {
        let work = DayWork {
            archive_backlog_bytes: Some(900),
            ..done_work()
        };
        let mut tracker = ProgressTracker::default();
        let t0 = 1_000_000;
        assert!(!tracker.observe_with_archive(&work, 0, 0, t0));
        let t1 = t0 + 3_500;
        assert!(!tracker.observe_with_archive(&work, 0, 1, t1), "a drop");
        assert!(
            !tracker.observe_with_archive(&work, 0, 1, t0 + DRAIN_HOLD_STALL_SECS),
            "an hour after the first reading, but a drop since"
        );
        assert!(!tracker.observe_with_archive(&work, 0, 1, t1 + DRAIN_HOLD_STALL_SECS - 1));
        assert!(
            tracker.observe_with_archive(&work, 0, 1, t1 + DRAIN_HOLD_STALL_SECS),
            "an hour with no drop and nothing else moving"
        );
    }

    // Regression: 2026-11-09 — PR AA-G (finding 10). A reading that rose
    // (new hours past the floor) and then fell, still above its old level,
    // never counted, while the archiver was dropping partitions.
    #[test]
    fn test_regression_backlog_rise_then_drops_is_progress() {
        let holding = |bytes: u64| DayWork {
            archive_backlog_bytes: Some(bytes),
            ..done_work()
        };
        let mut tracker = ProgressTracker::default();
        let t0 = 1_000_000;
        assert!(!tracker.observe_with_archive(&holding(400), 0, 10, t0));
        assert!(!tracker.observe_with_archive(&holding(900), 0, 12, t0 + 1_800));
        assert!(!tracker.observe_with_archive(&holding(600), 0, 15, t0 + DRAIN_HOLD_STALL_SECS));
        // The old rule (no drop count) stalls on the same readings.
        let mut old = ProgressTracker::default();
        assert!(!old.observe(&holding(400), 0, t0));
        assert!(!old.observe(&holding(900), 0, t0 + 1_800));
        assert!(old.observe(&holding(600), 0, t0 + DRAIN_HOLD_STALL_SECS));
    }

    /// PR AA-G (finding 10): a backlog with no drop and no part falling
    /// (every pass re-verifies a partition it cannot drop) still releases
    /// after exactly an hour.
    #[test]
    fn test_observe_with_archive_stuck_backlog_without_drops_still_releases_after_an_hour() {
        let work = DayWork {
            archive_backlog_bytes: Some(900),
            ..done_work()
        };
        let mut tracker = ProgressTracker::default();
        let t0 = 1_000_000;
        assert!(!tracker.observe_with_archive(&work, 0, 7, t0));
        for step in 1..DRAIN_HOLD_STALL_SECS / 60 {
            assert!(!tracker.observe_with_archive(&work, 0, 7, t0 + step * 60));
        }
        assert!(tracker.observe_with_archive(&work, 0, 7, t0 + DRAIN_HOLD_STALL_SECS));
    }

    // Regression: 2026-11-11 — PR AA-G review. Every leg's drops raise the
    // counter (routine retention too), so an unrelated drop kept a stuck
    // spill hold alive while the archive backlog was not holding at all.
    #[test]
    fn test_regression_drop_counts_only_while_the_archive_backlog_holds() {
        let stuck = DayWork {
            spill_files: 3,
            archive_backlog_bytes: None,
            ..done_work()
        };
        let mut tracker = ProgressTracker::default();
        let t0 = 1_000_000;
        assert!(!tracker.observe_with_archive(&stuck, 0, 0, t0));
        let mut drops = 0;
        for minute in 1..DRAIN_HOLD_STALL_SECS / 60 {
            drops += 1;
            assert!(!tracker.observe_with_archive(&stuck, 0, drops, t0 + minute * 60));
        }
        assert!(
            tracker.observe_with_archive(&stuck, 0, drops + 1, t0 + DRAIN_HOLD_STALL_SECS),
            "an hour with nothing that holds moving: stalled, whatever other tables dropped"
        );
    }

    // Regression: 2026-11-11 — PR AA-G review. A drop re-anchored every part
    // at its current level, so a drop taken while the apply lag swung high
    // made its next ordinary dip read as progress and restarted the hour.
    #[test]
    fn test_regression_drop_does_not_reanchor_a_swinging_part() {
        let at = |lag: u64| DayWork {
            archive_backlog_bytes: Some(900),
            apply_lag: Some(lag),
            ..done_work()
        };
        let mut tracker = ProgressTracker::default();
        let t0 = 1_000_000;
        assert!(!tracker.observe_with_archive(&at(40), 0, 0, t0));
        assert!(
            !tracker.observe_with_archive(&at(600), 0, 1, t0 + 60),
            "a drop"
        );
        let mut now = t0 + 60;
        let mut high = false;
        while now + 60 < t0 + 60 + DRAIN_HOLD_STALL_SECS {
            now += 60;
            high = !high;
            assert!(!tracker.observe_with_archive(&at(if high { 600 } else { 40 }), 0, 1, now));
        }
        assert!(
            tracker.observe_with_archive(&at(40), 0, 1, t0 + 60 + DRAIN_HOLD_STALL_SECS),
            "exactly an hour after the last drop, the swings never counted"
        );
    }

    proptest::proptest! {
        /// PR AA-G (finding 10): never stalled within an hour of a drop (or of
        /// the first reading); always stalled an hour after the last drop when
        /// nothing else moved.
        #[test]
        fn proptest_observe_with_archive_stalls_exactly_an_hour_after_the_last_drop(
            steps in proptest::collection::vec(
                (1i64..1_200, proptest::bool::ANY, proptest::bool::ANY),
                1..80,
            ),
        ) {
            // 2026-11-11 review: the apply lag swings around its first level
            // (never below it), which must never count as progress, drops or
            // not; before, a drop at a high point re-anchored it there.
            let work_at = |high: bool| DayWork {
                archive_backlog_bytes: Some(900),
                apply_lag: Some(if high { 600 } else { 40 }),
                ..done_work()
            };
            let mut tracker = ProgressTracker::default();
            let mut now = 1_000_000_i64;
            let mut drops = 0_u64;
            let mut last_progress = now;
            proptest::prop_assert!(!tracker.observe_with_archive(&work_at(false), 0, drops, now));
            for (gap, dropped, high) in steps {
                now += gap;
                if dropped {
                    drops += 1;
                }
                let stalled = tracker.observe_with_archive(&work_at(high), 0, drops, now);
                if dropped {
                    last_progress = now;
                    proptest::prop_assert!(!stalled);
                } else {
                    proptest::prop_assert_eq!(stalled, now - last_progress >= DRAIN_HOLD_STALL_SECS);
                }
            }
        }
    }

    /// PR AA finding 5: the first daily pass of a process starts on an empty
    /// backlog cell. With every other part done, the day still reads not done
    /// while that pass runs below the free-space target.
    #[test]
    fn test_regression_first_archive_pass_on_an_empty_cell_keeps_the_day_open() {
        let cell = crate::archive_backlog::ArchiveBacklog::new();
        let t0 = 1_800_000_000;
        cell.note_pass_started(t0, true);
        let work = DayWork {
            archive_backlog_bytes: crate::archive_backlog::backlog_holds(
                cell.reading(),
                None,
                t0 + 600,
            ),
            ..done_work()
        };
        assert!(
            !work.is_done(),
            "the first pass holds the box while it runs"
        );
        assert!(
            work.data_in_database(),
            "it never holds the evening restart"
        );
        assert!(work.left_text().contains("archive_bytes=pass_running"));
    }

    /// PR AA review: archive copy work holds the box but never the Quote 31
    /// evening WAL restart. With a partition the archiver fails on every
    /// pass, `is_done` stays false all night; the restart reads
    /// `data_in_database`, so it still runs at 19:00.
    #[test]
    fn test_regression_archive_backlog_never_blocks_the_evening_restart() {
        let work = DayWork {
            archive_backlog_bytes: Some(1 << 30),
            ..done_work()
        };
        assert!(!work.is_done(), "the copy work holds the box");
        assert!(work.data_in_database(), "the day's data is in the database");
        let state = crate::evening_drain::EveningState::default();
        let step = |other_done: bool| {
            crate::evening_drain::evening_step(
                &state,
                739_000,
                other_done,
                true,
                Some(12),
                1_800_000_000,
                19 * 3_600,
            )
        };
        assert_eq!(
            step(work.data_in_database()),
            crate::evening_drain::EveningStep::Restart
        );
        assert_eq!(
            step(work.is_done()),
            crate::evening_drain::EveningStep::Wait
        );
        // Every other kind of unfinished work still keeps the restart waiting.
        let spill = DayWork {
            spill_files: 1,
            ..done_work()
        };
        assert!(!spill.data_in_database());
    }

    /// A box held only for archive copy work is never held past 07:30 IST:
    /// the written expiry stops there and no hold is judged from 07:30.
    #[test]
    fn test_never_past_0730() {
        let work = DayWork {
            archive_backlog_bytes: Some(1 << 40),
            ..done_work()
        };
        assert!(!work.is_done());
        assert!(!in_hold_window(DRAIN_HOLD_CEILING_SECS_IST));
        assert!(in_hold_window(DRAIN_HOLD_CEILING_SECS_IST - 1));
        // One minute before 07:30 the expiry is 07:30, never later.
        let now_secs = DRAIN_HOLD_CEILING_SECS_IST - 60;
        let now_unix = 1_762_500_000;
        assert_eq!(hold_until_unix(now_unix, now_secs), now_unix + 60);
        let mut state = HoldState::default();
        assert_eq!(state.step(work.is_done(), now_unix), HoldAction::Hold);
        assert_eq!(
            ARCHIVE_WINDOW_END_IS_THE_CEILING,
            DRAIN_HOLD_CEILING_SECS_IST
        );
    }

    /// The daily archive leg's own window ends at the same 07:30 (it is
    /// derived from the hold's ceiling), so its readings go stale then.
    const ARCHIVE_WINDOW_END_IS_THE_CEILING: u64 =
        crate::daily_archive_boot::ARCHIVE_WINDOW_END_SECS_IST as u64;

    #[test]
    fn is_done_needs_every_part_and_unknown_is_not_done() {
        assert!(done_work().is_done());
        assert!(
            DayWork {
                deferred_marks: 0,
                deferred_retryable_left: None,
                ..done_work()
            }
            .is_done(),
            "no marks at all is done even before a pass ran"
        );
        let cases = [
            DayWork {
                deferred_marks: 3,
                deferred_retryable_left: Some(2),
                ..done_work()
            },
            DayWork {
                deferred_marks: 3,
                deferred_retryable_left: None,
                ..done_work()
            },
            DayWork {
                deferred_overflowed: true,
                deferred_retryable_left: None,
                ..done_work()
            },
            DayWork {
                spill_files: 1,
                ..done_work()
            },
            DayWork {
                seal_staged: Some(1),
                ..done_work()
            },
            DayWork {
                seal_staged: None,
                ..done_work()
            },
            DayWork {
                apply_lag: Some(DRAIN_HOLD_IDLE_LAG + 1),
                ..done_work()
            },
            DayWork {
                apply_lag: None,
                ..done_work()
            },
            DayWork {
                suspended: Some(1),
                ..done_work()
            },
            DayWork {
                suspended: None,
                ..done_work()
            },
            DayWork {
                sink_suspect: true,
                ..done_work()
            },
            DayWork {
                wal_backlog: Some(4),
                wal_holding: true,
                ..done_work()
            },
        ];
        assert!(
            DayWork {
                wal_backlog: Some(4),
                ..done_work()
            }
            .is_done(),
            "a backlog no evening restart will replay does not hold the box"
        );
        for work in cases {
            assert!(!work.is_done(), "must hold: {work:?}");
        }
        // Marks left only for reasons a rerun tonight cannot fix do not hold.
        assert!(
            DayWork {
                deferred_marks: 2,
                deferred_retryable_left: Some(0),
                ..done_work()
            }
            .is_done()
        );
        assert!(
            DayWork {
                apply_lag: Some(DRAIN_HOLD_IDLE_LAG),
                ..done_work()
            }
            .is_done()
        );
    }

    /// Regression (Quote 31, 2026-10-21): on 20 Oct the box stopped at 17:30
    /// with QuestDB ~6,000 transactions behind. That reading must hold.
    #[test]
    fn test_regression_a_6000_transaction_backlog_holds_the_box() {
        let evening = DayWork {
            apply_lag: Some(6_000),
            ..done_work()
        };
        assert!(!evening.is_done());
        let mut state = HoldState::default();
        assert_eq!(state.step(evening.is_done(), 1_000), HoldAction::Hold);
    }

    #[test]
    fn step_refreshes_releases_once_and_reholds() {
        let mut s = HoldState::default();
        assert_eq!(s.step(false, 0), HoldAction::Hold);
        assert_eq!(s.step(false, 60), HoldAction::None, "not due yet");
        assert_eq!(
            s.step(false, DRAIN_HOLD_REFRESH_SECS),
            HoldAction::Hold,
            "refresh"
        );
        assert_eq!(
            s.step(true, 400),
            HoldAction::None,
            "one done reading is not enough"
        );
        assert_eq!(s.step(true, 460), HoldAction::Release);
        assert_eq!(s.step(true, 520), HoldAction::None, "released once");
        // A done reading broken by work: the streak restarts.
        let mut t = HoldState::default();
        assert_eq!(t.step(true, 0), HoldAction::None);
        assert_eq!(t.step(false, 60), HoldAction::Hold);
        assert_eq!(t.step(true, 120), HoldAction::None);
        assert_eq!(t.step(true, 180), HoldAction::Release);
        // New work after the release holds again at once.
        assert_eq!(t.step(false, 240), HoldAction::Hold);
    }

    #[test]
    fn hold_value_is_the_lambda_contract() {
        let held: serde_json::Value =
            serde_json::from_str(&hold_value(true, 1_800_001_200, 1_800_000_000, "x")).unwrap();
        assert_eq!(held["v"], 1);
        assert_eq!(held["state"], "holding");
        assert_eq!(held["until_unix"], 1_800_001_200_i64);
        assert_eq!(held["written_unix"], 1_800_000_000_i64);
        assert_eq!(held["left"], "x");
        let released: serde_json::Value =
            serde_json::from_str(&hold_value(false, 99, 1_800_000_000, "")).unwrap();
        assert_eq!(released["state"], "released");
        assert_eq!(
            released["until_unix"], 0,
            "a release never carries an expiry"
        );
    }

    #[test]
    fn left_text_names_every_part_and_unknowns() {
        let text = DayWork {
            deferred_marks: 2,
            deferred_overflowed: true,
            spill_files: 1,
            seal_staged: None,
            apply_lag: Some(42),
            suspended: None,
            sink_suspect: true,
            wal_backlog: Some(7),
            wal_holding: true,
            ..DayWork::default()
        }
        .left_text();
        assert_eq!(
            text,
            "depth_buckets=2+overflow spill_files=1 seal_files=unknown db_backlog=42 \
             suspended=unknown sink_suspect wal_segments=7+replaying"
        );
        assert!(
            DayWork::default()
                .left_text()
                .ends_with("wal_segments=unknown"),
            "an unread backlog says so"
        );
    }

    #[test]
    fn waiting_spill_files_ignores_empty_and_missing() {
        let dir = std::env::temp_dir().join(format!("tv-drain-hold-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            waiting_spill_files(&dir),
            0,
            "a missing folder holds nothing"
        );
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("ticks-dhan-1.ilp"), b"").unwrap();
        assert_eq!(waiting_spill_files(&dir), 0, "an emptied file is not work");
        std::fs::write(dir.join("ticks-dhan-2.ilp"), b"row\n").unwrap();
        assert_eq!(waiting_spill_files(&dir), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Regression: 2026-11-07 — a spill file the replay holds for a table this
    // process has not ensured cannot drain, yet it counted as work and held
    // the box to 07:30 IST every night. It is now counted apart, never as
    // work, and never touched. Bite: count a held file as `waiting` and the
    // second assert fails.
    #[test]
    fn test_regression_spill_files_held_for_an_unensured_table_are_not_night_work() {
        let dir = std::env::temp_dir().join(format!("tv-drain-hold-held-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let held = dir.join("depth-dhan-1.dspl");
        std::fs::write(&held, b"framed book record").unwrap();
        std::fs::write(dir.join("depth-dhan-2.dspl"), b"framed level record").unwrap();
        let counts = spill_file_counts(&dir, |p| p == held.as_path());
        assert_eq!(counts.held_unensured, 1, "the held file is counted apart");
        assert_eq!(counts.waiting, 1, "only the file that can drain is work");
        assert_eq!(
            std::fs::read(&held).unwrap(),
            b"framed book record",
            "the held file is never touched"
        );
        let work = DayWork {
            spill_files: 0,
            spill_files_held_unensured: 3,
            ..done_work()
        };
        assert!(work.is_done(), "held files alone never keep the box up");
        assert!(
            work.left_text().ends_with(" spill_files_held_for_table=3"),
            "{}",
            work.left_text()
        );
        assert!(
            !done_work().left_text().contains("held_for_table"),
            "nothing held: the summary is unchanged"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Audit K1: a non-empty framed depth spill file is work; an empty one
    /// is not. Bite: drop the `list_framed_spill_files` chain and the count
    /// reads 0.
    #[test]
    fn test_regression_k1_waiting_spill_files_counts_framed_depth_files() {
        let dir = std::env::temp_dir().join(format!("tv-drain-hold-dspl-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("depth-dhan-1.dspl"), b"").unwrap();
        assert_eq!(
            waiting_spill_files(&dir),
            0,
            "an emptied framed file is not work"
        );
        std::fs::write(dir.join("depth-dhan-2.dspl"), b"framed").unwrap();
        assert_eq!(waiting_spill_files(&dir), 1, "a framed depth file is work");
        std::fs::write(dir.join("depth-dhan-3.ilp"), b"row\n").unwrap();
        assert_eq!(waiting_spill_files(&dir), 2, "both kinds in one folder");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Wave 47 RT4-#3 (updated Quote 73): a held stop in `[16:25, 07:40)` IST
    /// (wrapping midnight) classifies quiet `ScheduledStop` on both Muhurat
    /// dates and regular weekdays.
    #[test]
    fn test_stop_follows_tonights_hold_with_muhurat_covers_muhurat_evening_and_regular_overnight() {
        let _guard = HELD_TONIGHT_TEST_LOCK.lock().expect("lock");
        let t = |h: u32, m: u32| h * 3_600 + m * 60;

        HELD_TONIGHT.store(false, Ordering::Release);
        assert!(!stop_follows_tonights_hold_with_muhurat(t(16, 45), true));
        assert!(!stop_follows_tonights_hold_with_muhurat(t(1, 30), false));

        HELD_TONIGHT.store(true, Ordering::Release);
        // Muhurat date: [16:25, 07:40) IST wrapping midnight is quiet.
        assert!(!stop_follows_tonights_hold_with_muhurat(t(14, 30), true));
        assert!(!stop_follows_tonights_hold_with_muhurat(
            t(16, 25) - 1,
            true
        ));
        assert!(stop_follows_tonights_hold_with_muhurat(t(16, 25), true));
        assert!(stop_follows_tonights_hold_with_muhurat(t(16, 45), true));
        assert!(stop_follows_tonights_hold_with_muhurat(t(20, 0), true));
        assert!(stop_follows_tonights_hold_with_muhurat(t(23, 59), true));
        assert!(stop_follows_tonights_hold_with_muhurat(t(0, 0), true));
        assert!(stop_follows_tonights_hold_with_muhurat(t(0, 15), true));
        assert!(stop_follows_tonights_hold_with_muhurat(t(7, 39), true));
        assert!(!stop_follows_tonights_hold_with_muhurat(t(7, 40), true));

        // Regular weekday (Quote 73): [16:25, 07:40) IST wrapping midnight is quiet.
        assert!(!stop_follows_tonights_hold_with_muhurat(t(14, 30), false));
        assert!(!stop_follows_tonights_hold_with_muhurat(
            t(16, 25) - 1,
            false
        ));
        assert!(stop_follows_tonights_hold_with_muhurat(t(16, 25), false));
        assert!(stop_follows_tonights_hold_with_muhurat(t(16, 45), false));
        assert!(stop_follows_tonights_hold_with_muhurat(t(23, 59), false));
        assert!(stop_follows_tonights_hold_with_muhurat(t(0, 0), false));
        assert!(stop_follows_tonights_hold_with_muhurat(t(0, 30), false));
        assert!(stop_follows_tonights_hold_with_muhurat(t(7, 39), false));
        assert!(!stop_follows_tonights_hold_with_muhurat(t(7, 40), false));

        HELD_TONIGHT.store(false, Ordering::Release);
    }

    /// Wave 47 RT4-#4: SSM `drain-hold` writes and `HELD_TONIGHT` open at
    /// `00:15 IST` on regular weekdays (15 min before `00:30`, strictly inside
    /// `DRAIN_HOLD_TTL_SECS`) and `16:15 IST` on Muhurat days, so a routine
    /// `15:46` NSE cleanup never writes an SSM record on regular MCX nights.
    #[test]
    fn test_in_ssm_write_window_opens_at_0000_regular_and_1615_muhurat() {
        let t = |h: u64, m: u64| h * 3_600 + m * 60;
        // Regular weekdays: closed across 15:45..23:59:59, open across [00:00, 07:30).
        for (secs, expected, label) in [
            (t(15, 45), false, "15:45 NSE close"),
            (t(15, 46), false, "15:46 routine NSE cleanup"),
            (t(16, 15), false, "16:15 regular afternoon"),
            (t(18, 30), false, "18:30 MCX evening"),
            (t(23, 59) + 59, false, "23:59:59 regular"),
            (0, true, "00:00:00 regular SSM write open"),
            (t(0, 4), true, "00:04:00 winter post-MCX repair/restart"),
            (t(0, 15) - 1, true, "00:14:59 regular"),
            (t(0, 15), true, "00:15:00 regular"),
            (t(0, 30), true, "00:30:00 jitter open"),
            (t(0, 35), true, "00:35:00 daily_stop"),
            (t(7, 30) - 1, true, "07:29:59 before ceiling"),
            (t(7, 30), false, "07:30:00 ceiling"),
            (t(9, 15), false, "09:15:00 market open"),
        ] {
            assert_eq!(in_ssm_write_window(secs, false), expected, "{label}");
        }

        // Muhurat days: open across [16:15, 07:30) wrapping midnight.
        for (secs, expected, label) in [
            (t(15, 45), false, "15:45 Muhurat before 16:15"),
            (t(16, 15) - 1, false, "16:14:59 Muhurat"),
            (t(16, 15), true, "16:15:00 Muhurat SSM write open"),
            (t(16, 40), true, "16:40:00 Muhurat box_stop"),
            (t(23, 59) + 59, true, "23:59:59 Muhurat"),
            (0, true, "00:00:00 Muhurat overnight"),
            (t(0, 14), true, "00:14:00 Muhurat overnight"),
            (t(7, 30) - 1, true, "07:29:59 Muhurat ceiling edge"),
            (t(7, 30), false, "07:30:00 Muhurat ceiling"),
            (t(14, 15), false, "14:15:00 Muhurat session"),
        ] {
            assert_eq!(in_ssm_write_window(secs, true), expected, "{label}");
        }
    }

    /// Wave 47 RT3-C4 / RT4-#1: pausing `ProgressTracker` during ~8 hours of
    /// live MCX capture (15:45..23:39 summer / 00:04 winter) clears the anchor
    /// so the 1-hour stall clock starts fresh once MCX settles, never latching
    /// `stalled = true` on the first minute after MCX closes.
    #[test]
    fn test_pause_clears_anchor_so_8h_mcx_session_never_latches_stall() {
        let wal_waiting = DayWork {
            wal_backlog: Some(42),
            wal_holding: true,
            ..done_work()
        };
        let mut tracker = ProgressTracker::default();
        let t_1545 = 1_800_000_000_i64;
        // Anchor taken before pause, then 8 hours of live MCX capture (every minute paused).
        assert!(!tracker.observe_with_archive(&wal_waiting, 0, 0, t_1545));
        for mins in 1..=(8 * 60) {
            tracker.pause();
            let _ = t_1545 + mins * 60;
        }
        // At 00:04 IST (8h19m later), MCX settles: first observation re-anchors (NOT stalled!).
        let t_0004 = t_1545 + 8 * 3_600 + 19 * 60;
        assert!(
            !tracker.observe_with_archive(&wal_waiting, 0, 0, t_0004),
            "first reading after MCX pause must re-anchor rather than immediately stalling"
        );
        // Still not stalled 59m59s later; stalls only after a full fresh hour without progress.
        assert!(!tracker.observe_with_archive(
            &wal_waiting,
            0,
            0,
            t_0004 + DRAIN_HOLD_STALL_SECS - 1
        ));
        assert!(tracker.observe_with_archive(&wal_waiting, 0, 0, t_0004 + DRAIN_HOLD_STALL_SECS));
    }

    /// Wave 47 RT3-C4 / RT4-#1: `stall_releases_hold_with_mcx` never releases
    /// while `mcx_blocked` is true, and otherwise preserves `stall_releases_hold`.
    #[test]
    fn test_stall_releases_hold_with_mcx_exempts_live_mcx_capture() {
        let export = DayWork {
            brutex_export_pending: true,
            ..done_work()
        };
        assert!(!stall_releases_hold_with_mcx(true, &done_work(), true));
        assert!(!stall_releases_hold_with_mcx(false, &done_work(), true));
        assert!(!stall_releases_hold_with_mcx(true, &export, true));
        assert!(stall_releases_hold_with_mcx(true, &done_work(), false));
        assert!(!stall_releases_hold_with_mcx(false, &done_work(), false));
        assert!(!stall_releases_hold_with_mcx(true, &export, false));
    }

    #[test]
    fn test_should_pause_drain_progress_pauses_outside_ssm_window_and_during_mcx() {
        // Off-day / pre-midnight regular evening (18:00, 23:45 IST) with mcx_blocked=false:
        // must pause so off-day/summer pre-00:00 waits never burn the 1h stall budget!
        assert!(should_pause_drain_progress(false, 18 * 3_600, false));
        assert!(should_pause_drain_progress(
            false,
            23 * 3_600 + 45 * 60,
            false
        ));
        // Inside regular SSM write window (00:05 IST): paused ONLY if mcx_blocked is true.
        assert!(should_pause_drain_progress(true, 5 * 60, false));
        assert!(!should_pause_drain_progress(false, 5 * 60, false));
        // Muhurat day: paused before 16:15, active from 16:15 when not mcx_blocked.
        assert!(should_pause_drain_progress(false, 16 * 3_600, true));
        assert!(!should_pause_drain_progress(
            false,
            16 * 3_600 + 15 * 60,
            true
        ));
    }

    #[test]
    fn test_measure_seal_staged_with_includes_next_day_after_midnight() {
        use tickvault_storage::seal_spill::SpillStaged;

        let d = chrono::NaiveDate::from_ymd_opt(2026, 11, 10).expect("day");
        let d_next = d.succ_opt().expect("next day");
        let reader = |date: chrono::NaiveDate| -> std::io::Result<SpillStaged> {
            if date == d {
                Ok(SpillStaged {
                    staged: 1,
                    parked: 2,
                })
            } else if date == d_next {
                Ok(SpillStaged {
                    staged: 4,
                    parked: 2,
                })
            } else {
                Ok(SpillStaged {
                    staged: 0,
                    parked: 0,
                })
            }
        };

        // Same-day evening (23:55 IST): only reads day D (1 staged + 2 parked = 3).
        assert_eq!(
            measure_seal_staged_with(d, d, 23 * 3_600 + 55 * 60, reader),
            Some(3)
        );
        // Post-midnight D+1 (00:02 IST): sums D+1 staged (1 + 4) + max(parked) (2) = 7.
        assert_eq!(measure_seal_staged_with(d, d_next, 2 * 60, reader), Some(7));
        // Fail-closed if D+1 read fails.
        let failing_next = |date: chrono::NaiveDate| -> std::io::Result<SpillStaged> {
            if date == d_next {
                Err(std::io::Error::other("io"))
            } else {
                Ok(SpillStaged {
                    staged: 0,
                    parked: 0,
                })
            }
        };
        assert_eq!(
            measure_seal_staged_with(d, d_next, 2 * 60, failing_next),
            None
        );
    }

    #[test]
    fn test_repair_settled_for_evening_restart_protects_muhurat_only_day() {
        let muhurat_day = chrono::NaiveDate::from_ymd_opt(2026, 11, 8).expect("muhurat");
        let muhurat_end = 19 * 3_600 + 15 * 60;
        let muhurat_repair_start = crate::contract_name_repair_boot::repair_start_secs_for(
            muhurat_day,
            false,
            Some(muhurat_end),
        );
        assert_eq!(muhurat_repair_start, 19 * 3_600 + 20 * 60);
        // While Pending at 19:25 IST on Muhurat-only day: NOT settled yet!
        assert!(!repair_settled_for_evening_restart_with(
            crate::contract_name_repair_boot::RepairDayState::Pending,
            false,
            19 * 3_600 + 25 * 60,
            muhurat_repair_start,
        ));
        // Once past repair_start + 1800s cap (19:50 IST): unblocks cleanly.
        assert!(repair_settled_for_evening_restart_with(
            crate::contract_name_repair_boot::RepairDayState::Pending,
            false,
            muhurat_repair_start + REPAIR_RESTART_HOLD_CAP_SECS,
            muhurat_repair_start,
        ));
    }
}
