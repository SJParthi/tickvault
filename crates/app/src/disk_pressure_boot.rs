//! Pressure-triggered partition archival — the supervised loop.
//!
//! The decision lives in [`tickvault_storage::disk_pressure`] and is pure.
//! This module is the I/O half: probe the volume, ask what to do, do it.
//!
//! # The one property worth checking in review
//!
//! **This module contains no `DROP` of anything.** When the decision says to
//! act, it calls
//! [`PartitionArchiver::archive_and_drop_old_partitions`](tickvault_storage::partition_archive::PartitionArchiver::archive_and_drop_old_partitions)
//! — the unchanged, already-ratcheted path whose `VerifiedArchive` type-state
//! makes "drop without a verified S3 copy" unrepresentable. A partition that
//! could not be exported, uploaded, checksum-matched, row-count-matched and
//! audit-logged is KEPT.
//!
//! That is the whole safety argument for triggering archival mid-session
//! rather than only after the close: the trigger is new, the deletion is not.
//!
//! # Why mid-session at all
//!
//! The daily archive leg is triggered by partition AGE and runs once, after
//! market close. At the authorized scale the modelled volume fills a 200 GB
//! root well inside a session — hours before anything is age-eligible and
//! hours before that run. A full volume blocks every QuestDB write, which
//! backs the ILP flush up, which backs the frame drain up, which overflows
//! the socket receive buffer — and Dhan's own published architecture states
//! that a slow consumer is skipped forward to "the latest available state",
//! i.e. the intermediate ticks are dropped at the vendor. So a disk problem
//! becomes a tick-loss problem, and bounding the disk is part of staying a
//! fast consumer rather than a separate housekeeping errand.

use std::path::PathBuf;
use std::time::Duration;

use tickvault_common::config::{PartitionRetentionConfig, QuestDbConfig};
use tickvault_common::error_code::ErrorCode;
use tickvault_common::ingest_shed::{
    INGEST_SHED, ShedLevel, ShedSignalState, decide_shed_level_all_signals_tracked,
    free_fraction_from_used_pct, wal_apply_lag_growing,
};
use tickvault_common::trading_calendar::TradingCalendar;
use tickvault_storage::disk_health_watcher::{
    DiskHealthOutcome, probe_disk_free_bytes, published_hours_left,
};
use tickvault_storage::disk_pressure::{
    GatedStallTracker, PRESSURE_EMERGENCY_USED_PCT, PressureAction, PressureGateReason,
    PressureProbe, PressureSessionDay, PressureState, ProbeHealth, ProbeHealthTransition,
    apply_action, decide_pressure_action, hours_to_stop, in_session_rerun_skippable,
    lift_rearm_limit, note_episode_level, pressure_hot_days, pressure_pass_limits,
    projected_session_limits, projected_short, rearm_window_key, refresh_rearm_budget,
    thresholds_are_sane, used_pct_from,
};

/// PR AA step 4: the latest the box stays up after the stop (the drain
/// hold's 07:30 IST cap), as the projected-fill trigger's horizon outside the
/// session. Derived from the one drain-hold constant.
// APPROVED: cast — 27,000 fits u32; the assert below proves it at compile time.
#[allow(clippy::cast_possible_truncation)]
const PROJECTION_STOP_CEILING_SECS_IST: u32 = crate::drain_hold::DRAIN_HOLD_CEILING_SECS_IST as u32;
const _: () = assert!(crate::drain_hold::DRAIN_HOLD_CEILING_SECS_IST <= u32::MAX as u64);

/// Scheduled daily EC2 stop deadline (IST seconds since trading-day midnight)
/// for the disk-fill projection horizon: `00:35 D+1` IST (`88_500` s) when MCX
/// is enabled, or `16:30` IST (`59_400` s) when MCX is paused (Quote 73).
/// Pure, O(1).
#[inline]
const fn projection_daily_stop_secs_ist_for(mcx_enabled: bool) -> u32 {
    if mcx_enabled {
        tickvault_common::constants::SCHEDULED_DAILY_STOP_SESSION_SECS_IST
    } else {
        tickvault_common::constants::SCHEDULED_DAILY_STOP_NSE_SECS_IST
    }
}

#[inline]
fn projection_daily_stop_secs_ist() -> u32 {
    projection_daily_stop_secs_ist_for(tickvault_common::market_hours::mcx_subscription_enabled())
}

/// Minutes before a Muhurat session's published start that its pressure
/// gate opens: the same quarter hour the regular 08:45 gate leaves before
/// the 09:00 capture window (PR DP review L1).
const MUHURAT_GATE_LEAD_SECS: u32 = 15 * 60;

/// Days ahead the next session day is searched for. NSE never closes for
/// longer; past it the pass gets no deadline (the calendar cannot say).
const NEXT_SESSION_LOOKAHEAD_DAYS: i64 = 14;

/// The pressure gate window on `date`, from the calendar (PR DP review L1,
/// Wave 44 H5):
/// - On a day whose special session replaces ordinary hours (`own_session_secs`,
///   such as a shortened weekday Muhurat, weekend Muhurat, or drill session),
///   gates from 15 minutes before its published start to its end.
/// - On a regular trading day that also has a Muhurat session, covers the
///   union of `REGULAR_SESSION_GATE` and the Muhurat window (or all day if
///   Muhurat times are unpublished).
/// - On an ordinary regular trading day, gates 08:45 to 15:40 IST.
/// - On a non-trading Muhurat date whose times are not published yet, gates
///   all day (fail safe).
/// - `None` on a closed NSE holiday or ordinary weekend. O(1).
#[must_use]
pub fn pressure_gate_on(calendar: &TradingCalendar, date: chrono::NaiveDate) -> Option<(u32, u32)> {
    if let Some((start, end)) = calendar.own_session_secs(date) {
        return Some((start.saturating_sub(MUHURAT_GATE_LEAD_SECS), end));
    }
    if calendar.is_trading_day(date) {
        let (reg_start, session_end) =
            tickvault_storage::disk_pressure::regular_session_gate_on(date);
        if calendar.is_muhurat_trading_day(date) {
            return Some(match calendar.muhurat_session_secs(date) {
                Some((m_start, m_end)) => (
                    reg_start.min(m_start.saturating_sub(MUHURAT_GATE_LEAD_SECS)),
                    session_end.max(m_end),
                ),
                None => (0, 86_400),
            });
        }
        return Some((reg_start, session_end));
    }
    if !calendar.is_session_day(date) {
        return None;
    }
    Some((0, 86_400))
}

/// What the calendar says about the session around `now_unix_secs` (PR DP
/// review L1): today's gate window and the Unix second the next session
/// day's gate opens. O(14) calendar lookups, once a poll, cold.
#[must_use]
pub fn pressure_session_day(calendar: &TradingCalendar, now_unix_secs: i64) -> PressureSessionDay {
    let offset = i64::from(tickvault_common::constants::IST_UTC_OFFSET_SECONDS);
    let ist_day = now_unix_secs.saturating_add(offset).div_euclid(86_400);
    let date_of = |day: i64| {
        chrono::DateTime::from_timestamp(day.saturating_mul(86_400), 0).map(|t| t.date_naive())
    };
    let today_gate = date_of(ist_day).and_then(|d| pressure_gate_on(calendar, d));
    let next_gate_start_unix = (1..=NEXT_SESSION_LOOKAHEAD_DAYS).find_map(|ahead| {
        let day = ist_day.saturating_add(ahead);
        let (start, _) = pressure_gate_on(calendar, date_of(day)?)?;
        Some(
            day.saturating_mul(86_400)
                .saturating_add(i64::from(start))
                .saturating_sub(offset),
        )
    });
    PressureSessionDay {
        today_gate,
        next_gate_start_unix,
    }
}
use tickvault_storage::partition_archive::{ArchivePassLimits, PartitionArchiver};

/// Counter: pressure passes limited by the session gate (PR DP-2), by
/// `reason` (`in_session`, `in_session_emergency`, `pre_open_deadline`, and
/// `deadline_stopped` for a pass that actually stopped at 08:45 IST). Local
/// `/metrics` only, registered at 0 when the loop starts.
pub const PASS_GATED_COUNTER: &str = "tv_disk_pressure_pass_gated_total";

/// `reason` of [`PASS_GATED_COUNTER`] for a pass that reached its stop time.
pub const PASS_GATED_DEADLINE_STOPPED: &str = "deadline_stopped";

/// Counter: re-arm budgets refilled on a new date, the session close or a
/// newly eligible depth hour (PR DP-3/DP-10). Local `/metrics` only,
/// registered at 0 when the loop starts.
pub const REARM_RESET_COUNTER: &str = "tv_disk_pressure_rearm_reset_total";

/// PR11 local `/metrics` gauge: `1.0` once the emergency disk ballast file has
/// been automatically released at `ShedLevel::AllDepth`, `0.0` at boot.
/// Local `/metrics` only (never exported to CloudWatch EMF).
pub const DISK_BALLAST_RELEASED_GAUGE: &str = "tv_disk_ballast_released";

/// Default emergency ballast file path (shared with `host-tuning apply`).
const DEFAULT_DISK_BALLAST_PATH: &str = "/var/lib/tickvault/emergency-ballast.bin";
/// Optional override environment variable (`TV_DISK_BALLAST_PATH`) for an
/// app-writable ballast path.
const DISK_BALLAST_PATH_ENV: &str = "TV_DISK_BALLAST_PATH";
use tracing::{error, info, warn};

/// Poll cadence. 60s matches the disk-health watcher: fast enough that a
/// filling volume is caught with room to work, slow enough that the probe
/// itself is free.
pub const DISK_PRESSURE_POLL_INTERVAL_SECS: u64 = 60;

/// Backoff before respawning the loop after an unexpected exit.
pub const DISK_PRESSURE_RESPAWN_BACKOFF_SECS: u64 = 5;

/// How long the disk-pressure probe may fail CONSECUTIVELY before its silence
/// is itself the finding (2026-09-02, audit finding 10).
///
/// A failed probe correctly decides `Idle` — a blind probe must never trigger
/// a drop — but a probe that fails every poll idles the pressure archiver for
/// the whole session with only a per-poll `warn!` and a counter nothing
/// pages on. Five minutes is long enough that a transient `statvfs` hiccup
/// never pages, and short enough that an unmounted data volume is reported
/// while there is still a session left to act in.
pub const PRESSURE_PROBE_FAILING_AFTER_SECS: u64 = 300;

/// [`PRESSURE_PROBE_FAILING_AFTER_SECS`] expressed in polls — DERIVED from the
/// poll cadence so a change to the interval cannot silently change the
/// wall-clock threshold. Const-asserted: exact division (no rounding hides a
/// mismatch) and at least two polls (one failed poll is a blip).
pub const PRESSURE_PROBE_FAILING_POLLS: u32 = {
    let polls = PRESSURE_PROBE_FAILING_AFTER_SECS / DISK_PRESSURE_POLL_INTERVAL_SECS;
    assert!(
        polls * DISK_PRESSURE_POLL_INTERVAL_SECS == PRESSURE_PROBE_FAILING_AFTER_SECS,
        "PRESSURE_PROBE_FAILING_AFTER_SECS must be an exact multiple of the poll interval"
    );
    assert!(
        polls >= 2,
        "a sustained probe failure needs at least two polls"
    );
    // Bounded by the assert above (300 / 60 = 5); the cast cannot truncate.
    polls as u32
};

/// Build the retention config an archive pass should use while under
/// pressure: every high-volume class compressed to the pressure window.
///
/// `retention_days` (the STANDARD class — audit and daily tables) is left
/// alone deliberately. Those tables are small, several carry SEBI 5-year
/// obligations, and compressing them would trade a forensic record for
/// megabytes. Pressure comes from market data, so pressure acts on market
/// data.
/// # Pressure may only ever SHORTEN a window (fixed 2026-08-19)
///
/// Every field below takes `min(configured, pressure_days)`. The previous
/// version assigned `pressure_days` unconditionally, which was a real defect
/// once `depth_hot_days` dropped to 1 the same day: `pressure_hot_days`
/// floors at `PRESSURE_MIN_HOT_DAYS` (2), so a disk-pressure episode
/// **RAISED** the depth window 1 -> 2 and retained an EXTRA day of the
/// single heaviest table on the box — measured at 505,807,280 rows in one
/// session. The emergency path made the emergency worse, then escalated
/// "pressure could not be relieved".
///
/// `intraday_hot_days` is now compressed too. It was carried through
/// untouched by `..cfg.clone()`, so `ticks` plus the sixteen sub-minute
/// candle tables — the heaviest class after depth — were structurally
/// invisible to disk pressure. Benign only because the value happens to be 1
/// today; at any larger value pressure could not touch them at all.
///
/// # A projected-only episode keeps the day windows (PR AA review finding 4)
///
/// `projected_only` is true for a pass of an episode the projected-fill
/// trigger opened below high water (and that has not read high water since).
/// Quote 51 lets the projection act on the hour partitions of the five hour
/// tables only: "Candles, SEBI and audit tables keep their day windows". Such
/// a pass therefore keeps every day window as configured and sets only the
/// hour-path marker, as `daily_pass_config` does: it also keeps
/// `market_depth` off a pending spill file (recheck of finding 4), the same
/// as the daily leg. Day-window compression is for used-space episodes (at
/// or above high water, and down to low water while the episode lasts).
#[must_use]
pub fn pressure_config(
    cfg: &PartitionRetentionConfig,
    projected_only: bool,
) -> PartitionRetentionConfig {
    if projected_only {
        return PartitionRetentionConfig {
            under_disk_pressure: true,
            market_depth_force_with_spill_pending: false,
            ..cfg.clone()
        };
    }
    let days = pressure_hot_days(cfg);
    PartitionRetentionConfig {
        // min(), never a bare assignment: pressure SHORTENS or does nothing.
        market_data_hot_days: cfg.market_data_hot_days.min(days),
        depth_hot_days: cfg.depth_hot_days.min(days),
        intraday_hot_days: cfg.intraday_hot_days.min(days),
        // The marker the archiver reads to keep `market_depth` on its
        // hour-granular window while a spill replay may be in flight.
        //
        // Set ONLY here. Under sustained pressure the spill dirs are
        // non-empty BECAUSE the disk is full, so deferring to the day window
        // makes the one hourly-reclaimable table unreclaimable exactly when
        // reclaiming it is the point. The drop itself is unchanged and still
        // fail-closed: export -> recount -> HeadObject -> `VerifiedArchive`.
        under_disk_pressure: true,
        ..cfg.clone()
    }
}

/// Whether the pass about to run belongs to a projected-only episode (PR AA
/// review finding 4), for [`pressure_config`].
///
/// The episode record is created only after its first pass, so a pass that
/// STARTS an episode reads the volume directly: below high water, only the
/// projection could have opened it. Every later pass reads the episode's
/// `projected_only`, which `note_episode_level` clears once the volume reads
/// high water. Pure, O(1).
///
/// Below low water every pass keeps the day windows, whatever the episode's
/// flag says (recheck of finding 4). A used-space episode ends below low
/// water unless the projection is short, so a pass there runs only because
/// of the projection, and Quote 51 lets the projection move the hour tables
/// only. Between low and high water a used-space episode keeps compressing,
/// as before.
fn pass_is_projected_only(
    state: &PressureState,
    action: PressureAction,
    used_pct: u8,
    cfg: &PartitionRetentionConfig,
) -> bool {
    if used_pct < cfg.pressure_low_water_pct {
        return true;
    }
    if matches!(action, PressureAction::StartEpisode) {
        return used_pct < cfg.pressure_high_water_pct;
    }
    state.episode.is_some_and(|ep| ep.projected_only)
}

/// Free-space GAIN that invalidates the burn anchor.
///
/// 8 GiB is well above poll-to-poll jitter and well below a meaningful
/// archival pass, so it separates "the volume is the one we anchored" from
/// "something gave space back" without re-anchoring on noise.
const RE_ANCHOR_ON_GAIN_BYTES: u64 = 8 * 1024 * 1024 * 1024;

/// Seconds since IST midnight, right now.
///
/// The exhaustion decision needs the CAPTURE window's remaining time, and that
/// window is defined in seconds-of-day IST (`TICK_PERSIST_*`). Derived here
/// rather than threaded through the pure decision so the decision stays a
/// function of numbers only and remains testable without a clock.
fn secs_of_day_ist() -> u32 {
    let ist = chrono::Utc::now().timestamp()
        + i64::from(tickvault_common::constants::IST_UTC_OFFSET_SECONDS);
    // `rem_euclid` rather than `%`: a pre-1970 clock would make `%` negative,
    // and a negative seconds-of-day silently reads as "before the window
    // opened" — which HOLDS the gate rather than shedding, but only by luck.
    u32::try_from(ist.rem_euclid(86_400)).unwrap_or(0)
}

/// Spawn the supervised pressure loop.
///
/// Returns `None` when the feature is off or the thresholds are unusable —
/// the task is not spawned at all, so a disabled build is byte-identical to
/// the pre-2026-08-19 behaviour.
// Its two REFUSAL paths are directly tested below
// (`spawn_supervised_disk_pressure_loop_returns_none_when_disabled` and
// `..._refuses_unusable_thresholds`) — those are the paths that decide whether
// anything runs at all, so they are the ones worth pinning. The spawned body is
// covered indirectly: the decision it drives is unit-tested in
// `tickvault_storage::disk_pressure` (18 tests) and the config derivation by
// `pressure_config_compresses_market_data_not_audit`.
// and a negative seconds-of-day silently reads as "before the window
pub fn spawn_supervised_disk_pressure_loop(
    data_dir: PathBuf,
    questdb: QuestDbConfig,
    cfg: PartitionRetentionConfig,
    calendar: std::sync::Arc<TradingCalendar>,
) -> Option<tokio::task::JoinHandle<()>> {
    if !cfg.pressure_archive_enabled {
        info!("disk-pressure archival disabled — daily age-based archival only");
        return None;
    }
    if !thresholds_are_sane(&cfg) {
        // Refuse rather than silently repair: a threshold pair the operator
        // did not mean is a mistake they need to see, and quietly "fixing" it
        // would run behaviour nobody asked for.
        warn!(
            high_water_pct = cfg.pressure_high_water_pct,
            low_water_pct = cfg.pressure_low_water_pct,
            "disk-pressure archival REFUSED: thresholds are unusable (low must be \
             strictly below high, and high in 1..=100) — fix the config to enable it"
        );
        return None;
    }

    info!(
        high_water_pct = cfg.pressure_high_water_pct,
        low_water_pct = cfg.pressure_low_water_pct,
        hot_days = pressure_hot_days(&cfg),
        max_passes = cfg.pressure_max_passes,
        cooldown_secs = cfg.pressure_min_interval_secs,
        path = %data_dir.display(),
        "disk-pressure archival ARMED (archives to S3 with verification before any \
         drop; never deletes unarchived data)"
    );

    Some(tokio::spawn(async move {
        loop {
            let d = data_dir.clone();
            let q = questdb.clone();
            let c = cfg.clone();
            let cal = std::sync::Arc::clone(&calendar);
            let handle = tokio::spawn(async move { run_disk_pressure_loop(d, q, c, cal).await });
            match handle.await {
                Ok(()) => {
                    // The inner loop never returns on its own; reaching here
                    // means something ended it, so respawn rather than
                    // silently leaving the volume unwatched.
                    warn!("disk-pressure loop exited cleanly — respawning");
                }
                Err(err) => {
                    error!(
                        code = ErrorCode::DiskWatcher01Respawned.code_str(),
                        source = "disk_pressure_loop",
                        ?err,
                        "disk-pressure loop died — respawning (the volume is unwatched \
                         until it returns)"
                    );
                }
            }
            metrics::counter!("tv_disk_pressure_respawn_total").increment(1);
            tokio::time::sleep(Duration::from_secs(DISK_PRESSURE_RESPAWN_BACKOFF_SECS)).await;
        }
    }))
}

/// The loop body. Separated from the supervisor so a panic is caught by the
/// `JoinHandle` above rather than taking the whole task tree down.
async fn run_disk_pressure_loop(
    data_dir: PathBuf,
    questdb: QuestDbConfig,
    cfg: PartitionRetentionConfig,
    calendar: std::sync::Arc<TradingCalendar>,
) {
    // Registered at 0 so the first increment is not eaten as a baseline.
    for reason in PressureGateReason::ALL {
        metrics::counter!(PASS_GATED_COUNTER, "reason" => reason.as_str()).increment(0);
    }
    metrics::counter!(PASS_GATED_COUNTER, "reason" => PASS_GATED_DEADLINE_STOPPED).increment(0);
    metrics::counter!(REARM_RESET_COUNTER).increment(0);
    metrics::gauge!(DISK_BALLAST_RELEASED_GAUGE).set(0.0);
    let mut state = PressureState::default();
    // DA-13d: the last pass stood aside for the after-close depth pass.
    let mut last_stood_aside = false;
    // PR AA review: the last pass stood aside ONLY for after-close depth
    // marks (`stood_aside_only_for_depth_marks`).
    let mut last_aside_for_depth_only = false;
    // PR AA review finding 3: polls held in a row by that wait; at
    // `DEPTH_ASIDE_MAX_SKIPPED_POLLS` one pass runs anyway. Reset by any pass.
    let mut depth_aside_skipped_polls: u32 = 0;
    // PR DP review M7: the (re-arm window key, depth allowed) of the last
    // in-session pass that stood aside; the same conditions skip the rerun.
    // Depth is allowed at 90%+ used or, since PR AA step 4, while the disk is
    // projected to fill before the stop.
    let mut last_in_session_aside: Option<(u64, bool)> = None;
    // PR DP review M1: refunded passes that did not lower the volume.
    let mut gated_stall = GatedStallTracker::default();
    // Edge latch for a PERSISTENTLY blind probe — fed every poll, pages once
    // per episode (2026-09-02, audit finding 10). It changes no action.
    let mut probe_health = ProbeHealth::new();
    let mut ticker = tokio::time::interval(Duration::from_secs(DISK_PRESSURE_POLL_INTERVAL_SECS));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Monotonic seconds since the loop started — supplied to the pure
    // decision so the cooldown does not depend on a wall clock that can jump.
    let started = tokio::time::Instant::now();
    let used_gauge = metrics::gauge!("tv_data_disk_used_pct");
    // The burn anchor: (free_bytes, monotonic_secs) of the first trustworthy
    // reading. Everything the box knows about its own burn rate is the
    // difference between this and now, so it is deliberately NOT re-taken on
    // every poll — a rolling short window measures noise, and the whole point
    // is the session rate.
    //
    // Re-anchored on a large INCREASE in free space, because that is a
    // different volume than the one anchored: an archival pass reclaimed, the
    // operator deleted something, or the disk was resized. Continuing to
    // measure against the old anchor after a 40 GB reclaim would report a
    // burn that already happened as if it were still ahead of us.
    let mut burn_anchor: Option<(u64, u64)> = None;
    let mut min_free_since_anchor: Option<u64> = None;
    let mut shed_state = ShedSignalState::default();
    let mut ballast = BallastReleaseTracker::new(configured_ballast_path());

    loop {
        ticker.tick().await;
        let now_secs = started.elapsed().as_secs();

        // Carried beside the probe rather than inside it: `PressureProbe` is a
        // storage-crate type whose only job is the retention decision, and the
        // runway trigger needs the RAW byte count that the percentage threw
        // away. Widening that type to serve a second consumer would couple two
        // decisions that must be able to disagree.
        let mut free_bytes_seen: Option<u64> = None;
        // `statvfs` can block on a wedged disk (the case this loop exists
        // for): run it on the blocking pool with a bounded timeout so a wedged
        // mount never freezes the shed/archival loop indefinitely.
        let probe_dir = data_dir.clone();
        let outcome = probe_disk_bounded(move || probe_disk_free_bytes(&probe_dir)).await;
        let probe = match outcome {
            DiskHealthOutcome::Ok {
                free_bytes,
                total_bytes,
            } => match used_pct_from(free_bytes, total_bytes) {
                Some(pct) => {
                    used_gauge.set(f64::from(pct));
                    free_bytes_seen = Some(free_bytes);
                    PressureProbe::used(pct)
                }
                None => {
                    // An impossible reading is treated exactly like a failed
                    // one. Never act on a number the probe could not have
                    // meant.
                    metrics::counter!("tv_disk_pressure_probe_failed_total").increment(1);
                    PressureProbe::failed()
                }
            },
            DiskHealthOutcome::ProbeFailed { reason } => {
                metrics::counter!("tv_disk_pressure_probe_failed_total").increment(1);
                warn!(
                    reason,
                    path = %data_dir.display(),
                    "disk-pressure probe failed — treating as no-pressure this poll \
                     (a blind probe must never trigger a drop)"
                );
                PressureProbe::failed()
            }
        };

        // PR DP-3/DP-10: refill an escalated episode's re-arm budget when the
        // reclaimable set can have grown (a new IST date, the 15:40 close, a
        // depth hour past its hot window). Before, three re-arms spent by
        // 11:37 IST held the volume at 92% all night (2026-11-05).
        let now_unix = chrono::Utc::now().timestamp();
        let window_key = rearm_window_key(now_unix, cfg.depth_hot_hours);
        if refresh_rearm_budget(&mut state, window_key) {
            metrics::counter!(REARM_RESET_COUNTER).increment(1);
            info!(
                "disk-pressure episode: re-arm budget refilled (new date, the close, or a \
                 depth hour newly eligible) — the next pass runs now"
            );
        }
        let used = probe.used_pct.unwrap_or(0);
        let session_day = pressure_session_day(&calendar, now_unix);
        // PR AA step 4 (Quote 51; Quote 71 stop 00:35 D+1 IST = 88_500 s;
        // Quote 73 NSE-only stop 16:30 IST = 59_400 s): the disk-health
        // watcher's projection. A fresh figure shorter than the hours left
        // until the box stops (MCX-flag-aware on a session day, else the drain
        // hold's 07:30 cap) plus one hour reads "short". Stale, unknown or not
        // filling is never short.
        let projection_short = cfg.pressure_projected_fill_enabled
            && projected_short(
                published_hours_left(now_unix),
                hours_to_stop(
                    now_unix,
                    session_day.today_gate,
                    projection_daily_stop_secs_ist(),
                    PROJECTION_STOP_CEILING_SECS_IST,
                ),
            );
        let probe = probe.with_projected_short(projection_short);
        // PR DP-2 / review L1: the session gate, from the calendar (a Muhurat
        // session is a session day with its own window). PR AA step 4: a
        // short projection lets the in-session pass take a depth partition
        // (still one partition a pass).
        let (limits, gate) = projected_session_limits(
            pressure_pass_limits(now_unix, session_day, used),
            projection_short,
        );
        let in_session = gate.is_some_and(PressureGateReason::is_in_session);
        let emergency = used >= PRESSURE_EMERGENCY_USED_PCT;
        // PR AA step 4: whether this poll's in-session pass may take depth
        // (90%+ used, or a short projection). A stood-aside pass reruns when
        // this changes.
        let depth_allowed = !limits.skip_depth;
        // PR DP review M3: after the session gate closes (and on a day with
        // no session) an escalated episode re-arms at every poll with no cap,
        // so the window before the 16:30 IST stop reclaims back to back. The
        // box is not kept up for it (cost lock); the Critical stays latched.
        let off_session = matches!(gate, None | Some(PressureGateReason::OffSessionDeadline));
        if off_session && lift_rearm_limit(&mut state) {
            tracing::debug!(
                used_pct = used,
                "disk-pressure episode re-armed off-session (no re-arm cap after the close)"
            );
        }
        let action = decide_pressure_action(probe, &state, &cfg, now_secs);
        // PR AA step 4: an open episode that reads at or above high water is a
        // used-space episode from now on (it may page as before).
        note_episode_level(&mut state, action, probe.used_pct, &cfg);

        // A probe that has been blind for PRESSURE_PROBE_FAILING_AFTER_SECS
        // has idled the whole pressure archiver for that long: every poll
        // above correctly decided `Idle` on a reading it never got, and the
        // only trace was a per-poll `warn!` plus a counter nothing pages on.
        // The archiver is the one automatic mechanism that reclaims disk, so
        // its silent stand-down is exactly the class STORAGE-GAP-05 exists
        // for — it rides that existing filtered code with its own `source`.
        match probe_health.observe(probe.used_pct.is_some(), PRESSURE_PROBE_FAILING_POLLS) {
            ProbeHealthTransition::Unchanged => {}
            ProbeHealthTransition::FailingSustained => {
                error!(
                    code = ErrorCode::StorageGap05DiskPressureUnrelievable.code_str(),
                    source = "pressure_probe_failing",
                    consecutive_failed_polls = probe_health.consecutive_failures(),
                    failing_after_secs = PRESSURE_PROBE_FAILING_AFTER_SECS,
                    path = %data_dir.display(),
                    "the disk-pressure probe has FAILED on every poll for \
                     {PRESSURE_PROBE_FAILING_AFTER_SECS}s — pressure archival is IDLE \
                     because it cannot see the volume, not because the volume is fine. \
                     Free space is UNKNOWN from here; check the data volume is mounted \
                     and readable (df on it) before trusting any disk gauge"
                );
            }
            ProbeHealthTransition::Recovered => {
                info!(
                    path = %data_dir.display(),
                    "the disk-pressure probe is reading the volume again — pressure \
                     archival resumes deciding on real numbers"
                );
            }
        }

        // The SECOND lever. Everything below this line reclaims space by
        // deleting old data; this one stops writing new data, and it only
        // engages once deleting has nothing left to give.
        //
        // `retention_at_floor` is that signal: every partition old enough to
        // archive already is, or the limited passes cannot keep up. On a
        // poll where it is NOT set, the decision HOLDS the current
        // level rather than lifting it — restoring is governed by the free
        // space recovering, not by a quiet poll.
        //
        // A failed probe reports `used_pct: None`, which would read as 0%
        // used = 100% free and RESTORE everything on a blind reading. So a
        // blind poll skips the decision entirely and holds, matching the
        // surrounding loop's rule that a blind probe never triggers an action.
        if let Some(pct) = probe.used_pct {
            let level = shed_for_reading(
                &mut shed_state,
                pct,
                free_bytes_seen,
                retention_at_floor(action, &state),
                &mut burn_anchor,
                &mut min_free_since_anchor,
                now_secs,
                &cfg,
            );
            ballast.on_shed_level_async(level).await;
        }

        match action {
            PressureAction::Disabled | PressureAction::Idle | PressureAction::Hold => {
                // Not `request_reclaim`: the uploader asks for the prune itself
                // once it has marked a segment, so an empty minute sweeps nothing.
                if hold_wakes_uploader(action, in_session, emergency) {
                    crate::reclaim_signal::request_raw_upload();
                }
                apply_action(&mut state, action, now_secs, None);
            }
            PressureAction::Cooldown => {
                info!(
                    used_pct = used,
                    "disk above high water but within the pressure cooldown — holding"
                );
                apply_action(&mut state, action, now_secs, None);
            }
            PressureAction::EndEpisode => {
                if used < cfg.pressure_low_water_pct {
                    info!(
                        used_pct = used,
                        low_water_pct = cfg.pressure_low_water_pct,
                        "disk-pressure episode ENDED — volume back below low water"
                    );
                } else {
                    // PR AA step 4: an episode opened by the projection (below
                    // high water) that could free nothing more ends without a
                    // page; the cooldown spaces the next try.
                    info!(
                        used_pct = used,
                        high_water_pct = cfg.pressure_high_water_pct,
                        projection_short,
                        "disk-pressure episode ENDED — it was opened by the projected \
                         fill and found nothing more it may free now; it retries after \
                         the cooldown"
                    );
                }
                apply_action(&mut state, action, now_secs, None);
                gated_stall.reset();
                last_in_session_aside = None;
            }
            PressureAction::StartEpisode | PressureAction::ContinuePass => {
                if matches!(action, PressureAction::StartEpisode) {
                    metrics::counter!("tv_disk_pressure_episodes_total").increment(1);
                    warn!(
                        used_pct = used,
                        high_water_pct = cfg.pressure_high_water_pct,
                        hot_days = pressure_hot_days(&cfg),
                        // PR DP-9 (2026-11-06): this said "today and
                        // yesterday are never eligible", which is true of the
                        // day-partitioned tables only. `market_depth` is
                        // archived by the HOUR: under pressure an hour is
                        // eligible once `depth_hot_hours` (4) have passed, so
                        // yesterday's hours and today's older ones can leave
                        // the box, each only after its S3 copy is verified.
                        "disk-pressure episode STARTED — archiving aged partitions to S3 \
                         now (verified before every drop; today's and yesterday's DAY \
                         partitions are never eligible, but market_depth hours older than \
                         depth_hot_hours, including yesterday's and today's earlier ones, \
                         are)"
                    );
                }
                // PR DP review M7: between 75% and 89% inside the session
                // every pass stands aside; rerun it only when the re-arm
                // window key moved or the volume crossed 90%.
                if in_session
                    && matches!(action, PressureAction::ContinuePass)
                    && in_session_rerun_skippable(last_in_session_aside, window_key, depth_allowed)
                {
                    tracing::debug!(
                        used_pct = used,
                        "disk-pressure pass skipped: the last in-session pass stood aside \
                         and nothing it depends on has changed"
                    );
                    // As on a `Hold`: no pass runs, so nothing else wakes it.
                    if raw_upload_wanted(in_session, emergency) {
                        crate::reclaim_signal::request_raw_upload();
                    }
                    continue;
                }
                // Wake the spill/WAL reclaim sweep NOW rather than letting it
                // wait out its 6-hourly timer (2026-09-01).
                //
                // This is the deadlock breaker. QuestDB tables suspend when
                // the volume fills, and `partition_archive` correctly refuses
                // to archive a suspended table — so the archival pass below
                // can reclaim NOTHING once the dominant table is suspended.
                // Our own capture segments are the one thing on this volume
                // that QuestDB does not own, so pruning them is the only
                // reclaim that still works in that state, and it is what lets
                // `wal_auto_resume` reach its free-space threshold.
                //
                // Requested BEFORE the pass, not after: the pass is the slow
                // part, and on a suspended table it is also the useless part.
                // Rate-floored inside the sweep, so a long episode cannot turn
                // a cold path into a hot loop.
                crate::reclaim_signal::request_reclaim();
                // The prune now deletes only segments with a verified S3
                // copy (plan item 45e-1), so the uploader is woken too; it
                // wakes the prune again once it has marked a segment.
                // PR DP review M7: not inside the session below 90% — the
                // upload gzips and copies a 128 MiB segment beside the hot
                // path, and the in-session pass there frees almost nothing.
                if raw_upload_wanted(in_session, emergency) {
                    crate::reclaim_signal::request_raw_upload();
                }

                // DA-13d: after a pass stood aside, hold further passes while the
                // after-close depth pass still has depth rows to write back:
                // another pass would find the same holds and nothing else to
                // reclaim. PR AA step 2 (2026-11-07): the all-night gate this
                // read is gone; it is now "marks are waiting, inside the
                // after-close window" (`depth_marks_hold_busy`), so in session a
                // stood-aside pass is retried at the next poll, as before.
                // PR AA review: only a pass that stood aside SOLELY for depth
                // marks waits for them; one that stood aside for a busy
                // quiesce lock (a spill replay, a catch-up chunk) is retried.
                // PR AA review finding 3: marks the depth pass cannot clear
                // (it stopped at its disk floor) do not hold the leg, and after
                // `DEPTH_ASIDE_MAX_SKIPPED_POLLS` held polls one pass runs anyway.
                let (today_ist, now_secs_ist) =
                    tickvault_storage::partition_archive::daily_export::ist_now();
                let depth_gate_busy = depth_aside_holds_poll(
                    last_aside_for_depth_only,
                    today_ist,
                    u64::from(now_secs_ist),
                    tickvault_storage::partition_archive::deferred_depth_marks_waiting(),
                    crate::dhan_feed_stack::deferred_depth_pass::floor_blocked_since_unix()
                        .is_some(),
                    depth_aside_skipped_polls,
                );
                if !pressure_pass_due(action, last_stood_aside, depth_gate_busy) {
                    depth_aside_skipped_polls = depth_aside_skipped_polls.saturating_add(1);
                    tracing::debug!(
                        used_pct = used,
                        skipped_polls = depth_aside_skipped_polls,
                        "disk-pressure pass held: the after-close depth pass still holds \
                         the depth partitions and the last pass found nothing else"
                    );
                    continue;
                }
                depth_aside_skipped_polls = 0;

                metrics::counter!("tv_disk_pressure_passes_total").increment(1);
                // PR DP-2: the session gate (computed above). Measured
                // 2026-11-06 08:31-09:13 IST: an unlimited pass at 95%
                // exported 41 partitions, nine of them market_depth hours of
                // 95-115M rows, through QuestDB while the session opened;
                // every ILP write waited.
                if let Some(reason) = gate {
                    metrics::counter!(PASS_GATED_COUNTER, "reason" => reason.as_str()).increment(1);
                }
                // PR AA review finding 4: a pass of a projected-only episode keeps
                // the day windows (Quote 51: only the hour tables move).
                let projected_only = pass_is_projected_only(&state, action, used, &cfg);
                // 2026-12-24 audit: one pass can wait for its locks and
                // export for a quarter of an hour. The volume is still read
                // every minute meanwhile, so the shed never waits for it.
                let at_floor = retention_at_floor(action, &state);
                let watch_dir = data_dir.clone();
                let (pass, aside_for_depth_only) = run_pass_watching_disk(
                    run_one_pass(&questdb, &cfg, limits, projected_only),
                    &mut ticker,
                    move || probe_disk_free_bytes(&watch_dir),
                    |pct, free_bytes| {
                        used_gauge.set(f64::from(pct));
                        let level = shed_for_reading(
                            &mut shed_state,
                            pct,
                            Some(free_bytes),
                            at_floor,
                            &mut burn_anchor,
                            &mut min_free_since_anchor,
                            started.elapsed().as_secs(),
                            &cfg,
                        );
                        ballast.on_shed_level_in_pass(level);
                    },
                )
                .await;
                let pass = refund_off_session_progress(pass, off_session);
                let pass = contended_at_emergency_is_not_run(pass, emergency);
                last_stood_aside = matches!(pass, PressurePass::StoodAside);
                last_aside_for_depth_only = last_stood_aside && aside_for_depth_only;
                last_in_session_aside = (in_session && matches!(pass, PressurePass::StoodAside))
                    .then_some((window_key, depth_allowed));
                // PR DP review M1: a refunded pass at 90%+ (gated progress, or an
                // in-session stand-aside) that did not lower the volume five
                // times in a row escalates the episode as an ungated one would.
                // Below 90% a gated pass that freed a partition is progress
                // (audit 2026-11-15, live-2): see the helper.
                let stalled =
                    gated_stall_after_pass(&mut gated_stall, pass, in_session, emergency, used);
                let dropped = match pass {
                    PressurePass::Dropped(n) | PressurePass::GatedProgress(n) => Some(n),
                    PressurePass::NotRun | PressurePass::Contended | PressurePass::StoodAside => {
                        None
                    }
                };
                if let Some(n) = dropped {
                    metrics::counter!("tv_disk_pressure_partitions_dropped_total").increment(n);
                    // A `warn!` beside the counter, not merely a counter
                    // (2026-09-01). `loss_counter_visibility_guard` caught
                    // this: the counter's only operator surface was its
                    // PROXIMITY to the episode-start `warn!` above, and
                    // inserting the reclaim-signal block between them pushed
                    // it out of range — the metric is not EMF-selected, so it
                    // reached nobody at all.
                    //
                    // Fixed by giving it its own line rather than by shuffling
                    // the code back: partitions leaving the box is worth
                    // stating on its own terms. Every one was verified present
                    // in S3 before the drop, so this is reclaim and not data
                    // loss — but it IS the box shedding history under
                    // pressure, and an operator should read it as such.
                    warn!(
                        partitions_dropped = n,
                        used_pct = used,
                        hot_days = pressure_hot_days(&cfg),
                        "disk-pressure pass dropped archived partitions — each was \
                         verified present in S3 before its drop, so the data is in \
                         cold storage, not gone; the box is shedding hot-window \
                         history to stay writable"
                    );
                }
                fold_pressure_pass(&mut state, action, now_secs, pass);
                // PR AA step 4: an episode opened below high water was opened by
                // the projection; it ends quietly instead of paging.
                note_episode_level(&mut state, action, probe.used_pct, &cfg);
                if stalled && let Some(ep) = state.episode.as_mut() {
                    if !ep.gated_stalled {
                        warn!(
                            used_pct = used,
                            passes = tickvault_storage::disk_pressure::GATED_STALL_PASSES,
                            "disk-pressure episode: the limited passes are not lowering \
                             the volume — escalating as an unlimited episode would"
                        );
                    }
                    ep.gated_stalled = true;
                }
            }
            PressureAction::Escalate => {
                // Escalation is the state where this matters MOST: the
                // archival pass reclaimed nothing, which on a full volume is
                // the signature of suspended tables. The spill sweep is then
                // the only reclaim left, so ask for it here too — the pass
                // arm above is not reached on an escalated poll.
                crate::reclaim_signal::request_reclaim();
                // The prune now deletes only segments with a verified S3
                // copy (plan item 45e-1), so the uploader is woken too; it
                // wakes the prune again once it has marked a segment.
                if raw_upload_wanted(in_session, emergency) {
                    crate::reclaim_signal::request_raw_upload();
                }

                metrics::counter!("tv_disk_pressure_unrelievable_total").increment(1);
                // Said of a stall whose passes go on (2026-12-24 audit): the
                // text below claimed nothing further would be deleted.
                let what = if state
                    .episode
                    .is_some_and(|e| e.gated_stalled && e.last_pass_dropped.is_some_and(|n| n > 0))
                {
                    "the archive passes free space more slowly than it fills. Limited \
                     passes keep running and drop only partitions verified in S3"
                } else {
                    "every partition old enough to archive is already archived, or could not \
                     be verified into S3 and was correctly kept. NOTHING further will be \
                     deleted: the remaining partitions are either still being written to or \
                     have no verified copy, and both are data-loss trades that are the \
                     operator's to make"
                };
                error!(
                    code = ErrorCode::StorageGap05DiskPressureUnrelievable.code_str(),
                    used_pct = used,
                    high_water_pct = cfg.pressure_high_water_pct,
                    hot_days = pressure_hot_days(&cfg),
                    passes_used = state.episode.map_or(0, |e| e.passes_used),
                    last_pass_dropped = state.episode.and_then(|e| e.last_pass_dropped),
                    "disk pressure could NOT be relieved — {what}. \
                     Remedy: grow the gp3 volume (online, one command, never shrinkable) \
                     or reduce ingest scope"
                );
                apply_action(&mut state, action, now_secs, None);
            }
        }
    }
}

/// Whether deleting old data has nothing left to give on this poll, which is
/// what lets the shed act at its 15% and 8% limits. Until 2026-12-24 only the
/// one poll that escalates said so, so a limit crossed after it was missed
/// until 4% free. `Hold` is an escalated episode that runs no pass, whatever
/// its last pass freed (its passes may be used up), so nothing is being
/// reclaimed then either. Pure, O(1).
fn retention_at_floor(action: PressureAction, state: &PressureState) -> bool {
    matches!(action, PressureAction::Escalate)
        || matches!(action, PressureAction::Hold)
        || state.episode.is_some_and(|ep| ep.reclaim_exhausted())
}

/// The shed level and projections `(level, secs_to_disk_full, runway_sessions)`
/// for one volume reading. Keeps `shed_state` (independent per-signal
/// hysteresis) and `burn_anchor`. O(1).
///
/// Passing `free_bytes_seen: Option<u64>` directly into
/// [`decide_shed_level_all_signals_tracked`] ensures an absent byte count NEVER
/// feeds a synthetic `0` into `runway_sessions` or `seconds_to_disk_full`.
// APPROVED: cold 1/min disk-pressure helper passing explicit testable state without wrapper boilerplate
#[allow(clippy::too_many_arguments)]
fn shed_level_for(
    shed_state: &mut ShedSignalState,
    pct: u8,
    free_bytes_seen: Option<u64>,
    retention_at_floor: bool,
    burn_anchor: &mut Option<(u64, u64)>,
    min_free_since_anchor: &mut Option<u64>,
    now_secs: u64,
    cfg: &PartitionRetentionConfig,
) -> (ShedLevel, Option<u64>, Option<f64>) {
    // Anchor maintenance, before the decision reads it (Wave 44 H1 + Red-Team
    // LOW-1: track monotone `min_free_since_anchor`, reset on re-anchor, so
    // both single-poll and gradual multi-poll reclaims >8 GiB immediately
    // refresh the burn anchor).
    if let Some(bytes) = free_bytes_seen {
        let min_free = match *min_free_since_anchor {
            Some(min_so_far) => min_so_far.min(bytes),
            None => bytes,
        };
        let reclaim_gain = bytes > min_free.saturating_add(RE_ANCHOR_ON_GAIN_BYTES);
        let re_anchor = reclaim_gain
            || burn_anchor.is_none_or(|(anchored, _)| {
                bytes > anchored.saturating_add(RE_ANCHOR_ON_GAIN_BYTES)
            });
        if re_anchor {
            *burn_anchor = Some((bytes, now_secs));
            *min_free_since_anchor = Some(bytes);
        } else {
            *min_free_since_anchor = Some(min_free);
        }
    }
    decide_shed_level_all_signals_tracked(
        shed_state,
        free_fraction_from_used_pct(pct),
        free_bytes_seen,
        cfg.ingest_shed_session_burn_bytes,
        retention_at_floor,
        *burn_anchor,
        now_secs,
        secs_of_day_ist(),
        // The database's own verdict, joined here rather than given a task of
        // its own: the WAL watcher already polls once a minute and this loop
        // already decides once a minute, so the join costs one relaxed atomic
        // load. See `decide_shed_level_by_apply_lag` for why a growing apply
        // backlog is a shed signal at all — briefly, it is the failure that
        // PRECEDES a full disk, and every other trigger here measures the disk.
        wal_apply_lag_growing(),
    )
}

/// Decides and sets the shed level for one volume reading, and publishes the
/// two projections directly from [`shed_level_for`] without recomputing them.
/// Called on every readable poll, during a pass too. O(1).
// APPROVED: cold 1/min disk-pressure helper forwarding explicit testable state to shed_level_for
#[allow(clippy::too_many_arguments)]
fn shed_for_reading(
    shed_state: &mut ShedSignalState,
    pct: u8,
    free_bytes_seen: Option<u64>,
    retention_at_floor: bool,
    burn_anchor: &mut Option<(u64, u64)>,
    min_free_since_anchor: &mut Option<u64>,
    now_secs: u64,
    cfg: &PartitionRetentionConfig,
) -> ShedLevel {
    let (next, secs_to_full, runway) = shed_level_for(
        shed_state,
        pct,
        free_bytes_seen,
        retention_at_floor,
        burn_anchor,
        min_free_since_anchor,
        now_secs,
        cfg,
    );
    // Published every poll, not only on a transition: a runway that is quietly
    // shortening across a session is the signal an operator wants BEFORE the
    // gate arms, and a gauge that only moved at transitions could never show
    // the approach. The box's own measurement, published so the operator can
    // see the burn it is acting on rather than only its verdict.
    if let Some(secs) = secs_to_full {
        // The gauge is f64 and the value is at most ~86,400 seconds.
        // APPROVED: seconds within a day, far below 2^53.
        #[allow(clippy::cast_precision_loss)]
        metrics::gauge!("tv_disk_seconds_to_full").set(secs as f64);
    }

    if let Some(sessions) = runway {
        metrics::gauge!("tv_disk_runway_sessions").set(sessions);
    }
    if INGEST_SHED.set(next) {
        metrics::counter!("tv_ingest_shed_transitions_total", "level" => next.as_str())
            .increment(1);
        warn!(
            level = next.as_str(),
            used_pct = pct,
            runway_sessions = runway.unwrap_or(f64::NAN),
            secs_to_disk_full = secs_to_full.unwrap_or(0),
            retention_at_floor,
            "ingest shedding CHANGED — the box is writing less to stay alive on a \
             full disk. Ticks are never shed at any level; order-book depth is \
             dropped first inline, then entirely, and comes back automatically \
             once free space recovers"
        );
    }
    next
}

/// Longest one volume reading may take while a pass runs; a later one is
/// skipped, as a failed one is.
const IN_PASS_PROBE_TIMEOUT: Duration = Duration::from_secs(IN_PASS_PROBE_TIMEOUT_SECS);
const IN_PASS_PROBE_TIMEOUT_SECS: u64 = 10;

/// Longest the main-loop `statvfs` probe may block before returning
/// `ProbeFailed`, so a wedged mount never freezes the shed/archival loop.
const MAIN_LOOP_PROBE_TIMEOUT_SECS: u64 = IN_PASS_PROBE_TIMEOUT_SECS;
const MAIN_LOOP_PROBE_TIMEOUT: Duration = Duration::from_secs(MAIN_LOOP_PROBE_TIMEOUT_SECS);

/// Runs `probe` on Tokio's blocking pool with a hard [`MAIN_LOOP_PROBE_TIMEOUT`].
async fn probe_disk_bounded(
    probe: impl FnOnce() -> DiskHealthOutcome + Send + 'static,
) -> DiskHealthOutcome {
    probe_disk_bounded_with_timeout(probe, MAIN_LOOP_PROBE_TIMEOUT).await
}

async fn probe_disk_bounded_with_timeout(
    probe: impl FnOnce() -> DiskHealthOutcome + Send + 'static,
    timeout: Duration,
) -> DiskHealthOutcome {
    match tokio::time::timeout(timeout, tokio::task::spawn_blocking(probe)).await {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(_)) => DiskHealthOutcome::ProbeFailed {
            reason: "probe task did not complete",
        },
        Err(_) => DiskHealthOutcome::ProbeFailed {
            reason: "probe timed out on wedged filesystem",
        },
    }
}

/// Forbidden prefix for `TV_DISK_BALLAST_PATH`: ballast must never live inside
/// the QuestDB / WAL / spill data tree.
const FORBIDDEN_BALLAST_PREFIX: &str = "/opt/tickvault/data";

/// Validates a candidate `TV_DISK_BALLAST_PATH` override.
///
/// Requires an absolute path with zero `..` (`Component::ParentDir`) segments,
/// a valid normal leaf filename, and a location outside `/opt/tickvault/data`.
pub(crate) fn validate_ballast_path(raw: &str) -> Result<PathBuf, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty path");
    }
    let path = std::path::Path::new(trimmed);
    if !path.is_absolute() {
        return Err("path must be absolute");
    }
    let Some(raw_leaf) = trimmed.rsplit('/').next() else {
        return Err("path must have a valid leaf filename");
    };
    if raw_leaf.is_empty() || raw_leaf == "." || raw_leaf == ".." {
        return Err("path must have a valid leaf filename");
    }
    if !matches!(
        path.components().next_back(),
        Some(std::path::Component::Normal(_))
    ) {
        return Err("path must have a valid leaf filename");
    }
    let mut normalized = PathBuf::new();
    for comp in path.components() {
        match comp {
            std::path::Component::ParentDir => return Err("path must not contain '..'"),
            std::path::Component::CurDir => continue,
            other => normalized.push(other.as_os_str()),
        }
    }
    if normalized.file_name().is_none()
        || normalized.parent().is_none_or(|p| p.as_os_str().is_empty())
    {
        return Err("path must have a valid leaf filename");
    }
    if normalized.starts_with(FORBIDDEN_BALLAST_PREFIX) {
        return Err("path must not be inside /opt/tickvault/data");
    }
    Ok(normalized)
}

/// Resolves `TV_DISK_BALLAST_PATH` from an optional environment value, falling
/// back to [`DEFAULT_DISK_BALLAST_PATH`] and invoking `on_invalid(raw, reason)`
/// when validation rejects the configured value.
pub(crate) fn resolve_ballast_path(
    env_val: Option<&str>,
    on_invalid: &dyn Fn(&str, &str),
) -> PathBuf {
    let Some(raw) = env_val.map(str::trim).filter(|s| !s.is_empty()) else {
        return PathBuf::from(DEFAULT_DISK_BALLAST_PATH);
    };
    match validate_ballast_path(raw) {
        Ok(valid) => valid,
        Err(reason) => {
            on_invalid(raw, reason);
            PathBuf::from(DEFAULT_DISK_BALLAST_PATH)
        }
    }
}

fn configured_ballast_path() -> PathBuf {
    let raw = std::env::var(DISK_BALLAST_PATH_ENV).ok();
    resolve_ballast_path(raw.as_deref(), &|value, reason| {
        warn!(
            path = value,
            reason,
            fallback = DEFAULT_DISK_BALLAST_PATH,
            "ignoring invalid TV_DISK_BALLAST_PATH — falling back to default ballast path"
        );
    })
}

/// Walks every component of `path`'s parent directory with
/// `O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC` and returns
/// `(dirfd, leaf_name)` so subsequent `openat`/`statat`/`unlinkat`
/// operations are anchored to the verified directory descriptor with zero
/// ancestor/parent/leaf symlink TOCTOU (Wave 44 H4).
#[cfg(unix)]
pub(crate) fn open_ballast_parent_dir(
    path: &std::path::Path,
) -> std::io::Result<(std::fs::File, std::ffi::OsString)> {
    use std::path::Component;
    let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "ballast path has no parent directory",
        ));
    };
    let Some(leaf) = path.file_name().filter(|n| !n.is_empty()) else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "ballast path has no leaf filename",
        ));
    };
    for comp in parent.components() {
        match comp {
            Component::ParentDir => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "ballast parent path must not contain '..'",
                ));
            }
            Component::Prefix(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "unsupported path prefix in ballast parent",
                ));
            }
            Component::RootDir | Component::CurDir | Component::Normal(_) => {}
        }
    }
    let flags = rustix::fs::OFlags::RDONLY
        | rustix::fs::OFlags::DIRECTORY
        | rustix::fs::OFlags::NOFOLLOW
        | rustix::fs::OFlags::CLOEXEC;
    let mut cur: Option<std::fs::File> = None;
    for comp in parent.components() {
        match comp {
            Component::RootDir => {
                let fd = rustix::fs::openat(rustix::fs::CWD, "/", flags, rustix::fs::Mode::empty())
                    .map_err(std::io::Error::from)?;
                cur = Some(std::fs::File::from(fd));
            }
            Component::CurDir => {
                if cur.is_none() {
                    let fd =
                        rustix::fs::openat(rustix::fs::CWD, ".", flags, rustix::fs::Mode::empty())
                            .map_err(std::io::Error::from)?;
                    cur = Some(std::fs::File::from(fd));
                }
            }
            Component::ParentDir => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "ballast parent path must not contain '..'",
                ));
            }
            Component::Normal(seg) => {
                let fd = match &cur {
                    Some(dirfd) => rustix::fs::openat(dirfd, seg, flags, rustix::fs::Mode::empty()),
                    None => {
                        rustix::fs::openat(rustix::fs::CWD, seg, flags, rustix::fs::Mode::empty())
                    }
                }
                .map_err(std::io::Error::from)?;
                cur = Some(std::fs::File::from(fd));
            }
            Component::Prefix(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "unsupported path prefix in ballast parent",
                ));
            }
        }
    }
    let dirfd = cur.ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "ballast path has no resolvable parent directory",
        )
    })?;
    Ok((dirfd, leaf.to_os_string()))
}

#[derive(Debug)]
pub(crate) enum BallastReleaseOutcome {
    Released,
    AlreadyAbsent,
    PermissionDenied,
    RefusedNonRegular,
    Failed(std::io::Error),
}

/// Unlinks the emergency ballast file using a parent `dirfd` opened with
/// `O_RDONLY | O_DIRECTORY | O_NOFOLLOW` plus anchored `statat(AT_SYMLINK_NOFOLLOW)`
/// and `unlinkat`, then calls `dirfd.sync_all()` so the reclaim is durable.
pub(crate) fn release_ballast_file_anchored(path: &std::path::Path) -> BallastReleaseOutcome {
    #[cfg(unix)]
    {
        let (dirfd, leaf) = match open_ballast_parent_dir(path) {
            Ok(pair) => pair,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return BallastReleaseOutcome::AlreadyAbsent;
            }
            Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
                return BallastReleaseOutcome::PermissionDenied;
            }
            Err(err)
                if err.kind() == std::io::ErrorKind::InvalidInput
                    || matches!(
                        rustix::io::Errno::from_io_error(&err),
                        Some(rustix::io::Errno::LOOP | rustix::io::Errno::NOTDIR)
                    ) =>
            {
                return BallastReleaseOutcome::RefusedNonRegular;
            }
            Err(err) => return BallastReleaseOutcome::Failed(err),
        };
        let stat = match rustix::fs::statat(&dirfd, &leaf, rustix::fs::AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) => st,
            Err(errno) => {
                let err = std::io::Error::from(errno);
                return match err.kind() {
                    std::io::ErrorKind::NotFound => BallastReleaseOutcome::AlreadyAbsent,
                    std::io::ErrorKind::PermissionDenied => BallastReleaseOutcome::PermissionDenied,
                    _ => BallastReleaseOutcome::Failed(err),
                };
            }
        };
        if rustix::fs::FileType::from_raw_mode(stat.st_mode) != rustix::fs::FileType::RegularFile {
            return BallastReleaseOutcome::RefusedNonRegular;
        }
        match rustix::fs::unlinkat(&dirfd, &leaf, rustix::fs::AtFlags::empty()) {
            Ok(()) => {
                if let Err(err) = dirfd.sync_all() {
                    tracing::debug!(
                        path = %path.display(),
                        error = %err,
                        "ballast parent directory fsync failed after unlink"
                    );
                }
                BallastReleaseOutcome::Released
            }
            Err(errno) => {
                let err = std::io::Error::from(errno);
                match err.kind() {
                    std::io::ErrorKind::NotFound => BallastReleaseOutcome::AlreadyAbsent,
                    std::io::ErrorKind::PermissionDenied => BallastReleaseOutcome::PermissionDenied,
                    _ => BallastReleaseOutcome::Failed(err),
                }
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        BallastReleaseOutcome::AlreadyAbsent
    }
}

/// Checks via anchored `dirfd` + `statat(AT_SYMLINK_NOFOLLOW)` whether a regular
/// ballast file currently exists at `path`.
fn ballast_regular_file_exists_sync(path: &std::path::Path) -> bool {
    #[cfg(unix)]
    {
        let Ok((dirfd, leaf)) = open_ballast_parent_dir(path) else {
            return false;
        };
        rustix::fs::statat(&dirfd, &leaf, rustix::fs::AtFlags::SYMLINK_NOFOLLOW).is_ok_and(|st| {
            rustix::fs::FileType::from_raw_mode(st.st_mode) == rustix::fs::FileType::RegularFile
        })
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
    }
}

/// RAII guard that always clears `BallastReleaseTracker::in_flight` on drop,
/// even if a release/re-arm future is cancelled or panics.
struct BallastInFlightGuard(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl Drop for BallastInFlightGuard {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::Release);
    }
}

/// PR11 automatic ballast release tracker triggered only at `ShedLevel::AllDepth`.
struct BallastReleaseTracker {
    path: PathBuf,
    released: std::sync::Arc<std::sync::atomic::AtomicBool>,
    in_flight: std::sync::Arc<std::sync::atomic::AtomicBool>,
    attempted_in_episode: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl BallastReleaseTracker {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            released: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            in_flight: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            attempted_in_episode: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    fn try_acquire_in_flight(&self) -> Option<BallastInFlightGuard> {
        self.in_flight
            .compare_exchange(
                false,
                true,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            )
            .ok()
            .map(|_| BallastInFlightGuard(std::sync::Arc::clone(&self.in_flight)))
    }

    fn apply_outcome(&mut self, outcome: BallastReleaseOutcome) {
        match outcome {
            BallastReleaseOutcome::Released => {
                self.released
                    .store(true, std::sync::atomic::Ordering::Release);
                self.attempted_in_episode
                    .store(true, std::sync::atomic::Ordering::Release);
                metrics::gauge!(DISK_BALLAST_RELEASED_GAUGE).set(1.0);
                warn!(
                    code = ErrorCode::StorageGap05DiskPressureUnrelievable.code_str(),
                    source = "disk_ballast_auto_released",
                    path = %self.path.display(),
                    "disk pressure reached AllDepth — automatically released emergency \
                     disk ballast file to reclaim emergency headroom"
                );
            }
            BallastReleaseOutcome::AlreadyAbsent => {
                self.attempted_in_episode
                    .store(true, std::sync::atomic::Ordering::Release);
                tracing::debug!(
                    path = %self.path.display(),
                    "disk-ballast auto-release skipped: ballast file already absent"
                );
            }
            BallastReleaseOutcome::PermissionDenied => {
                self.attempted_in_episode
                    .store(true, std::sync::atomic::Ordering::Release);
                warn!(
                    code = ErrorCode::StorageGap05DiskPressureUnrelievable.code_str(),
                    source = "disk_ballast_auto_release_eacces",
                    path = %self.path.display(),
                    "disk pressure reached AllDepth but automatic emergency ballast \
                     release received EACCES — continuing without crash; release manually \
                     via `tickvault-host host-tuning release-ballast` or configure \
                     TV_DISK_BALLAST_PATH on an app-writable path"
                );
            }
            BallastReleaseOutcome::RefusedNonRegular => {
                self.attempted_in_episode
                    .store(true, std::sync::atomic::Ordering::Release);
                warn!(
                    code = ErrorCode::StorageGap05DiskPressureUnrelievable.code_str(),
                    source = "disk_ballast_auto_release_non_regular",
                    path = %self.path.display(),
                    "refused to auto-release emergency disk ballast: path is not a regular file"
                );
            }
            BallastReleaseOutcome::Failed(err) => {
                // Wave 44 H4: transient I/O or timeout errors must NOT latch
                // `attempted_in_episode`, so the next AllDepth poll can retry
                // once `in_flight` releases.
                warn!(
                    code = ErrorCode::StorageGap05DiskPressureUnrelievable.code_str(),
                    source = "disk_ballast_auto_release_failed",
                    path = %self.path.display(),
                    error = %err,
                    "emergency disk ballast auto-release failed transiently — will retry on next AllDepth poll"
                );
            }
        }
    }

    /// Main-loop entry point: executes ballast release off Tokio worker threads
    /// with a bounded timeout when `level == ShedLevel::AllDepth`, and re-arms
    /// (`released = false`, gauge `0.0`) when `level == ShedLevel::None` and
    /// the regular ballast file exists again.
    async fn on_shed_level_async(&mut self, level: ShedLevel) {
        if level != ShedLevel::AllDepth {
            self.attempted_in_episode
                .store(false, std::sync::atomic::Ordering::Release);
            if level == ShedLevel::None
                && self.released.load(std::sync::atomic::Ordering::Acquire)
                && let Some(in_flight_guard) = self.try_acquire_in_flight()
            {
                let path = self.path.clone();
                let exists = tokio::time::timeout(
                    MAIN_LOOP_PROBE_TIMEOUT,
                    tokio::task::spawn_blocking(move || {
                        let _guard = in_flight_guard;
                        ballast_regular_file_exists_sync(&path)
                    }),
                )
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or(false);
                if exists {
                    self.released
                        .store(false, std::sync::atomic::Ordering::Release);
                    metrics::gauge!(DISK_BALLAST_RELEASED_GAUGE).set(0.0);
                    info!(
                        path = %self.path.display(),
                        "emergency disk ballast file restored on disk — re-armed auto-release"
                    );
                }
            }
            return;
        }
        if self.released.load(std::sync::atomic::Ordering::Acquire)
            || self
                .attempted_in_episode
                .load(std::sync::atomic::Ordering::Acquire)
        {
            return;
        }
        let Some(in_flight_guard) = self.try_acquire_in_flight() else {
            return;
        };
        let path = self.path.clone();
        let outcome = match tokio::time::timeout(
            MAIN_LOOP_PROBE_TIMEOUT,
            tokio::task::spawn_blocking(move || {
                let _guard = in_flight_guard;
                release_ballast_file_anchored(&path)
            }),
        )
        .await
        {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(_)) => {
                BallastReleaseOutcome::Failed(std::io::Error::other("ballast task aborted"))
            }
            Err(_) => BallastReleaseOutcome::Failed(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "ballast release timed out on wedged filesystem",
            )),
        };
        self.apply_outcome(outcome);
    }

    /// In-pass entry point (called from sync `on_reading`): fires a bounded
    /// background release task if `AllDepth` is entered mid-pass (or re-arms
    /// if `None` is reached after the ballast file has been restored).
    fn on_shed_level_in_pass(&mut self, level: ShedLevel) {
        if level != ShedLevel::AllDepth {
            self.attempted_in_episode
                .store(false, std::sync::atomic::Ordering::Release);
            if level == ShedLevel::None
                && self.released.load(std::sync::atomic::Ordering::Acquire)
                && let Some(in_flight_guard) = self.try_acquire_in_flight()
            {
                let path = self.path.clone();
                let released = std::sync::Arc::clone(&self.released);
                tokio::spawn(async move {
                    let p = path.clone();
                    let exists = tokio::time::timeout(
                        MAIN_LOOP_PROBE_TIMEOUT,
                        tokio::task::spawn_blocking(move || {
                            let _guard = in_flight_guard;
                            ballast_regular_file_exists_sync(&p)
                        }),
                    )
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .unwrap_or(false);
                    if exists {
                        released.store(false, std::sync::atomic::Ordering::Release);
                        metrics::gauge!(DISK_BALLAST_RELEASED_GAUGE).set(0.0);
                        info!(
                            path = %path.display(),
                            "emergency disk ballast file restored on disk — re-armed auto-release"
                        );
                    }
                });
            }
            return;
        }
        if self.released.load(std::sync::atomic::Ordering::Acquire)
            || self
                .attempted_in_episode
                .load(std::sync::atomic::Ordering::Acquire)
        {
            return;
        }
        let Some(in_flight_guard) = self.try_acquire_in_flight() else {
            return;
        };
        let path = self.path.clone();
        let released = std::sync::Arc::clone(&self.released);
        let in_flight = std::sync::Arc::clone(&self.in_flight);
        let attempted_in_episode = std::sync::Arc::clone(&self.attempted_in_episode);
        tokio::spawn(async move {
            let p = path.clone();
            let outcome = match tokio::time::timeout(
                MAIN_LOOP_PROBE_TIMEOUT,
                tokio::task::spawn_blocking(move || {
                    let _guard = in_flight_guard;
                    release_ballast_file_anchored(&p)
                }),
            )
            .await
            {
                Ok(Ok(outcome)) => outcome,
                Ok(Err(_)) => {
                    BallastReleaseOutcome::Failed(std::io::Error::other("ballast task aborted"))
                }
                Err(_) => BallastReleaseOutcome::Failed(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "ballast release timed out on wedged filesystem",
                )),
            };
            let mut tmp = Self {
                path,
                released,
                in_flight,
                attempted_in_episode,
            };
            tmp.apply_outcome(outcome);
        });
    }
}

/// Drives `pass` to its end and, at every tick of `ticker` meanwhile, reads
/// the volume with `probe` on the blocking pool and hands a usable reading
/// (used percent, free bytes) to `on_reading`. A failed, late or impossible
/// reading is skipped, as a blind poll is. Never starts a second pass.
async fn run_pass_watching_disk<T>(
    pass: impl Future<Output = T>,
    ticker: &mut tokio::time::Interval,
    probe: impl Fn() -> DiskHealthOutcome + Clone + Send + 'static,
    mut on_reading: impl FnMut(u8, u64),
) -> T {
    let mut pass = std::pin::pin!(pass);
    loop {
        tokio::select! {
            biased;
            done = &mut pass => return done,
            _ = ticker.tick() => {}
        }
        let reading = tokio::time::timeout(
            IN_PASS_PROBE_TIMEOUT,
            tokio::task::spawn_blocking(probe.clone()),
        );
        // The pass is driven during the reading too: a wedged disk must not
        // hold the pass's locks.
        let reading = tokio::select! {
            biased;
            done = &mut pass => return done,
            reading = reading => reading,
        };
        if let Ok(Ok(DiskHealthOutcome::Ok {
            free_bytes,
            total_bytes,
        })) = reading
            && let Some(pct) = used_pct_from(free_bytes, total_bytes)
        {
            on_reading(pct, free_bytes);
        }
    }
}

/// What one pressure pass did, as the episode logic reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PressurePass {
    /// The pass never happened (no bucket, client build failure, or the WAL
    /// probe failed closed). Counted against `pressure_max_passes`, so a loop
    /// that can never run a pass still escalates.
    NotRun,
    /// Another pass (the daily leg) held the archive guard for this poll: it
    /// is doing this work, so nothing is counted. Until 2026-12-24 it counted
    /// as [`Self::NotRun`], and four such polls paged "could not be relieved"
    /// while the daily leg was freeing space.
    Contended,
    /// DA-13d: the pass ran, dropped nothing, and held depth partitions
    /// because the after-close depth pass is writing rows back into them.
    /// Those partitions are reclaimable once that pass ends (at most
    /// ~17:16 IST, and since 2026-10-21 the pass runs [15:45, 07:15) IST),
    /// so this is not "nothing left to reclaim".
    ///
    /// PR DP-2 (2026-11-06): also a pass the session gate held
    /// ([`ArchivePassLimits`]) that dropped nothing: the held partitions are
    /// reclaimable by a later pass, so it must not escalate either.
    StoodAside,
    /// The pass ran and dropped this many partitions (`0` escalates).
    Dropped(u64),
    /// PR DP-2: the pass dropped this many partitions (more than 0) and the
    /// session gate held the rest. Progress, recorded as a drop, but NOT
    /// counted against `pressure_max_passes`: one partition a pass inside
    /// the session would otherwise spend the four passes on four partitions
    /// and page "could not be relieved" while relieving it.
    GatedProgress(u64),
}

/// Reads an archive summary as a [`PressurePass`]. Pure, O(1).
///
/// A pass that dropped something counts as a pass even if it also held depth
/// partitions: it reclaimed space, and the episode logic should see that.
/// A pass that dropped nothing stands aside ONLY when the hold is the sole
/// thing that stopped it: a failed partition, a suspended or unapplied WAL,
/// or a table that could not be listed makes it `Dropped(0)`, so the normal
/// escalation still runs (DA-13d re-review).
#[must_use]
pub const fn classify_pressure_pass(
    summary: &tickvault_storage::partition_archive::ArchiveRunSummary,
) -> PressurePass {
    if !summary.pass_ran {
        return if summary.contended {
            PressurePass::Contended
        } else {
            PressurePass::NotRun
        };
    }
    // PR DP review H1: a CAPPED in-session pass (`pass_gated`) that dropped
    // nothing because a table's WAL was behind is standing aside, not
    // "nothing reclaimable"; an off-session or pre-open pass escalates.
    // PR AA step 2: a partition held because an old-hour writer had the
    // archive quiesce lock is the same "another job is doing this right now"
    // stand-aside. A partition held because its rows may still be in flight
    // (`held_in_flight`) is NOT: that can persist, and a pass that frees
    // nothing for that reason must still escalate.
    let held = summary.held_deferred_depth > 0
        || summary.held_by_gate > 0
        || summary.held_quiesce_busy > 0;
    let gated_wal_only = summary.pass_gated && summary.tables_wal_not_applied > 0;
    if summary.dropped == 0
        && (held || gated_wal_only)
        && summary.failed == 0
        && summary.tables_wal_suspended == 0
        && (summary.tables_wal_not_applied == 0 || summary.pass_gated)
        && summary.tables_list_failed == 0
    {
        return PressurePass::StoodAside;
    }
    if summary.dropped > 0 && summary.held_by_gate > 0 {
        // APPROVED: cast — u32 to u64 widening, lossless (`From` is not const).
        return PressurePass::GatedProgress(summary.dropped as u64);
    }
    // APPROVED: cast — u32 to u64 widening, lossless (`From` is not const).
    PressurePass::Dropped(summary.dropped as u64)
}

/// Whether a pass stood aside ONLY because the after-close depth pass still
/// has rows of some depth hours to write back (PR AA review): it dropped
/// nothing, held depth hours for that reason, and nothing else held it (no
/// busy quiesce lock, no session gate, no WAL-lagging gated table). Only then
/// may the next polls wait for the marks to clear; a pass that stood aside
/// because a spill replay or a catch-up chunk had the quiesce lock is retried
/// at the next poll. Pure, O(1).
#[must_use]
pub const fn stood_aside_only_for_depth_marks(
    summary: &tickvault_storage::partition_archive::ArchiveRunSummary,
) -> bool {
    matches!(classify_pressure_pass(summary), PressurePass::StoodAside)
        && summary.held_deferred_depth > 0
        && summary.held_quiesce_busy == 0
        && summary.held_by_gate == 0
        && summary.tables_wal_not_applied == 0
}

/// Whether a pressure poll wakes the raw-frame uploader (PR DP review M7):
/// not inside the session below [`PRESSURE_EMERGENCY_USED_PCT`], where the
/// upload's gzip and S3 copy of a 128 MiB WAL segment runs beside the hot
/// path for a pass that frees almost nothing. Pure, O(1).
#[must_use]
pub const fn raw_upload_wanted(in_session: bool, emergency: bool) -> bool {
    !in_session || emergency
}

/// Whether a poll that runs no pass still wakes the raw-frame uploader. On a
/// `Hold` nothing else frees space, and the prune takes only segments the
/// uploader has copied (Quote 69 row 8). Inside the session the uploader runs
/// only when woken, a few segments a time, so until 2026-12-25 raw logs sealed
/// during a hold stayed on a 90% full disk for hours. Pure, O(1).
const fn hold_wakes_uploader(action: PressureAction, in_session: bool, emergency: bool) -> bool {
    matches!(action, PressureAction::Hold) && raw_upload_wanted(in_session, emergency)
}

/// Off-session (after the gate, or a day with no session) a pass that
/// dropped partitions is refunded like a gated one (PR DP review M3): the
/// passes run back to back until the stop, and `pressure_max_passes` would
/// otherwise page "could not be relieved" while each pass is relieving it.
/// A pass that dropped nothing still escalates. Pure, O(1).
#[must_use]
pub const fn refund_off_session_progress(pass: PressurePass, off_session: bool) -> PressurePass {
    match pass {
        PressurePass::Dropped(n) if off_session && n > 0 => PressurePass::GatedProgress(n),
        other => other,
    }
}

/// At [`PRESSURE_EMERGENCY_USED_PCT`] (90%) a poll that found the archive
/// guard taken counts as a pass that did not run, as before 2026-12-24: the
/// other pass may be stuck, and at that level the episode must be able to
/// escalate. Below it the pass that holds the guard is trusted. Pure, O(1).
const fn contended_at_emergency_is_not_run(pass: PressurePass, emergency: bool) -> PressurePass {
    match pass {
        PressurePass::Contended if emergency => PressurePass::NotRun,
        other => other,
    }
}

/// Feeds one pass into the gated-stall tracker; returns `true` once the
/// tracker says the episode has stalled. O(1).
///
/// Audit 2026-11-15 (live-2): below [`PRESSURE_EMERGENCY_USED_PCT`] (90%) a
/// gated pass that freed a partition is progress and resets the stall.
/// Before, five one-partition in-session passes that did not move the
/// whole-number used% paged STORAGE-GAP-05 (12 Nov at 75%, 13 Nov at 72%),
/// while the same episode freed 18 partitions right after the close.
/// At 90% and above a gated pass still counts toward the stall, as PR DP
/// review M1 asked: one partition a pass that does not lower the volume is
/// not keeping up, and the episode must be able to escalate. An in-session
/// stand-aside at 90%+ counts too. (`GatedProgress` always carries n > 0.)
fn gated_stall_after_pass(
    tracker: &mut GatedStallTracker,
    pass: PressurePass,
    in_session: bool,
    emergency: bool,
    used: u8,
) -> bool {
    match pass {
        PressurePass::GatedProgress(_) if emergency => tracker.observe_gated_pass(used),
        PressurePass::StoodAside if in_session && emergency => tracker.observe_gated_pass(used),
        PressurePass::Dropped(_) | PressurePass::GatedProgress(_) => {
            tracker.reset();
            false
        }
        PressurePass::NotRun | PressurePass::Contended | PressurePass::StoodAside => false,
    }
}

/// Whether this poll runs a pressure pass (DA-13d re-review). Pure, O(1).
///
/// After a pass stood aside, a `ContinuePass` (a re-arm of an escalated
/// episode included) is held, as `Hold` would, while the depth-partition gate
/// is still taken: a pass would find the same hold and nothing else to
/// reclaim, and rerunning it every minute would spend QuestDB and S3 work for
/// nothing. A `StartEpisode` always runs; the first poll after the gate frees
/// runs a real pass that counts.
#[must_use]
pub const fn pressure_pass_due(
    action: PressureAction,
    last_stood_aside: bool,
    depth_gate_busy: bool,
) -> bool {
    !(matches!(action, PressureAction::ContinuePass) && last_stood_aside && depth_gate_busy)
}

/// Whether the after-close depth pass is still busy writing depth back, as
/// far as a stood-aside pressure pass cares (PR AA step 2): after-close marks
/// are waiting AND the clock is inside the pass's after-close window. In
/// session the marks wait for the evening pass, while newly old hours keep
/// becoming archivable, so the next poll runs a pass as it did before the
/// DA-13d gate was replaced. Pure, O(1).
#[must_use]
pub(crate) fn depth_marks_hold_busy(
    date_ist: chrono::NaiveDate,
    now_secs_ist: u64,
    marks_waiting: bool,
) -> bool {
    marks_waiting
        && crate::dhan_feed_stack::deferred_depth_pass::in_after_close_window_installed(
            date_ist,
            now_secs_ist,
        )
}

/// Held polls in a row after which a pass that stood aside only for depth
/// marks runs once more anyway (PR AA review finding 3): 10 minutes at the
/// 60 s poll, so a mark the depth pass can never clear (an uncertain bucket
/// carried for days) does not hold the leg all night.
const DEPTH_ASIDE_MAX_SKIPPED_POLLS: u32 = 10;

/// Whether this poll waits for the after-close depth pass instead of running
/// a pressure pass (PR AA review finding 3). Only after a pass that stood
/// aside solely for depth marks, only while marks wait inside the after-close
/// window, only while that pass is not stopped at its disk floor (it cannot
/// clear the marks until space is freed, which is this leg's job), and only
/// for fewer than [`DEPTH_ASIDE_MAX_SKIPPED_POLLS`] polls in a row. Before the
/// fix the wait ended only when the marks cleared or at 07:15 IST. Pure, O(1).
#[must_use]
fn depth_aside_holds_poll(
    last_aside_for_depth_only: bool,
    date_ist: chrono::NaiveDate,
    now_secs_ist: u64,
    marks_waiting: bool,
    depth_floor_blocked: bool,
    skipped_polls: u32,
) -> bool {
    last_aside_for_depth_only
        && depth_marks_hold_busy(date_ist, now_secs_ist, marks_waiting)
        && !depth_floor_blocked
        && skipped_polls < DEPTH_ASIDE_MAX_SKIPPED_POLLS
}

/// Folds one pass's result into the episode state (DA-13d).
///
/// A stood-aside pass is NOT a pass: it opens the episode when this poll
/// starts one (the volume is over high water, which is true), but counts no
/// pass, records no drop, and spends no re-arm, so it can never reach
/// `Escalate` and its STORAGE-GAP-05 page. Further passes wait for the gate
/// ([`pressure_pass_due`]); the first one after the depth pass releases its
/// partitions counts normally. A poll that found the archive guard taken
/// ([`PressurePass::Contended`]) is folded the same way.
pub fn fold_pressure_pass(
    state: &mut PressureState,
    action: PressureAction,
    now_secs: u64,
    pass: PressurePass,
) {
    match pass {
        PressurePass::Dropped(n) => apply_action(state, action, now_secs, Some(n)),
        PressurePass::GatedProgress(n) => {
            // Recorded as a drop (it reclaimed), the pass refunded (PR DP-2).
            let passes_before = state.episode.map_or(0, |e| e.passes_used);
            apply_action(state, action, now_secs, Some(n));
            if let Some(ep) = state.episode.as_mut() {
                ep.passes_used = passes_before;
            }
        }
        PressurePass::NotRun => apply_action(state, action, now_secs, None),
        PressurePass::StoodAside | PressurePass::Contended => {
            if matches!(action, PressureAction::StartEpisode) {
                apply_action(state, action, now_secs, None);
                if let Some(ep) = state.episode.as_mut() {
                    ep.passes_used = 0;
                }
            }
            // ContinuePass (and a re-arm): nothing changes.
        }
    }
}

/// One archive pass, read as a [`PressurePass`].
///
/// `NotRun` and `Dropped(0)` are deliberately distinct: `Dropped(0)` means
/// the pass ran and found nothing reclaimable, which escalates; `NotRun`
/// means the pass never happened, which should not be read as "nothing left
/// to reclaim". `StoodAside` is neither (DA-13d).
async fn run_one_pass(
    questdb: &QuestDbConfig,
    cfg: &PartitionRetentionConfig,
    limits: ArchivePassLimits,
    projected_only: bool,
) -> (PressurePass, bool) {
    let pressure_cfg = pressure_config(cfg, projected_only);
    match PartitionArchiver::new(questdb, &pressure_cfg).await {
        Ok(Some(archiver)) => {
            let mut archiver = archiver.with_pass_limits(limits);
            let summary = archiver.archive_and_drop_old_partitions().await;
            // The pass may have returned WITHOUT running — the daily leg holds
            // the concurrency guard, or the WAL probe failed closed. Both hand
            // back an all-zero summary, and `dropped == 0` is this function's
            // escalation signal, so reporting it as `Dropped(0)` would raise a
            // false STORAGE-GAP-05 Critical for a pass that never started.
            // `NotRun` (or `Contended`, when the guard was taken) is exactly
            // the "never happened" case this function's own doc comment
            // reserves.
            if !summary.pass_ran {
                info!(
                    contended = summary.contended,
                    "disk-pressure archive pass did not run (another pass holds the \
                     archive guard, or the WAL probe failed closed) — reporting as \
                     not-run rather than as nothing-reclaimable"
                );
                return (classify_pressure_pass(&summary), false);
            }
            info!(
                verified = summary.verified,
                dropped = summary.dropped,
                failed = summary.failed,
                tables_wal_suspended = summary.tables_wal_suspended,
                tables_wal_not_applied = summary.tables_wal_not_applied,
                rows_archived = summary.rows_archived,
                gzip_bytes_uploaded = summary.gzip_bytes_uploaded,
                held_deferred_depth = summary.held_deferred_depth,
                held_by_gate = summary.held_by_gate,
                stopped_at_deadline = summary.stopped_at_deadline,
                "disk-pressure archive pass complete (every drop had a verified S3 copy)"
            );
            if summary.stopped_at_deadline {
                metrics::counter!(PASS_GATED_COUNTER, "reason" => PASS_GATED_DEADLINE_STOPPED)
                    .increment(1);
            }
            (
                classify_pressure_pass(&summary),
                stood_aside_only_for_depth_marks(&summary),
            )
        }
        Ok(None) => {
            // No bucket resolvable. Archival is the ONLY way this loop frees
            // space, so without it there is nothing to do but say so — and
            // NOT report it as "nothing reclaimable", which would escalate
            // with a misleading reason.
            warn!(
                "disk-pressure pass skipped: no archive bucket resolvable (set \
                 [partition_retention] archive_bucket or TV_ENVIRONMENT) — no partition \
                 can be freed until this is fixed"
            );
            (PressurePass::NotRun, false)
        }
        Err(err) => {
            error!(
                ?err,
                code = ErrorCode::StorageGap04S3ArchiveFailed.code_str(),
                "disk-pressure pass could not build the archiver — no partition touched"
            );
            (PressurePass::NotRun, false)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tickvault_storage::disk_pressure::REGULAR_SESSION_GATE;

    fn test_calendar() -> std::sync::Arc<TradingCalendar> {
        std::sync::Arc::new(
            TradingCalendar::from_config(&tickvault_common::config::TradingConfig {
                market_open_time: "09:15:00".to_owned(),
                market_close_time: "15:30:00".to_owned(),
                order_cutoff_time: "15:29:00".to_owned(),
                data_collection_start: "09:00:00".to_owned(),
                data_collection_end: "16:00:00".to_owned(),
                timezone: "Asia/Kolkata".to_owned(),
                max_orders_per_second: 10,
                nse_holidays: Vec::new(),
                muhurat_trading_dates: Vec::new(),
                nse_mock_trading_dates: Vec::new(),
            })
            .expect("calendar"),
        )
    }

    /// IST wall time as Unix seconds.
    fn ist_unix(y: i32, m: u32, d: u32, hh: u32, mm: u32) -> i64 {
        chrono::NaiveDate::from_ymd_opt(y, m, d)
            .and_then(|day| day.and_hms_opt(hh, mm, 0))
            .map(|t| t.and_utc().timestamp())
            .expect("valid time")
            - i64::from(tickvault_common::constants::IST_UTC_OFFSET_SECONDS)
    }

    // Regression: PR DP review L1 — the gate used is_trading_day, so a
    // Muhurat session ran unlimited passes, and a pass after 15:40 or on a
    // holiday eve had no stop time.
    #[test]
    fn test_regression_l1_pressure_session_day_and_pressure_gate_on_read_muhurat_and_holidays() {
        let calendar = TradingCalendar::from_config(&tickvault_common::config::TradingConfig {
            market_open_time: "09:15:00".to_owned(),
            market_close_time: "15:30:00".to_owned(),
            order_cutoff_time: "15:29:00".to_owned(),
            data_collection_start: "09:00:00".to_owned(),
            data_collection_end: "16:00:00".to_owned(),
            timezone: "Asia/Kolkata".to_owned(),
            max_orders_per_second: 10,
            nse_holidays: vec![tickvault_common::config::NseHolidayEntry {
                date: "2026-11-09".to_owned(),
                name: "test holiday".to_owned(),
            }],
            muhurat_trading_dates: vec![tickvault_common::config::MuhuratTradingEntry {
                date: "2026-11-08".to_owned(),
                name: "test muhurat".to_owned(),
                session_start_ist: "18:00".to_owned(),
                session_end_ist: "19:15".to_owned(),
            }],
            nse_mock_trading_dates: Vec::new(),
        })
        .expect("calendar");
        // Friday (winter): regular + MCX gate 08:45..23:59; the next gate is
        // Sunday's Muhurat 17:45.
        let friday_date = chrono::NaiveDate::from_ymd_opt(2026, 11, 6).expect("d");
        let friday_end =
            tickvault_common::session_window::mcx_persist_end_secs_of_day_ist(friday_date);
        let friday = pressure_session_day(&calendar, ist_unix(2026, 11, 6, 18, 0));
        assert_eq!(
            friday.today_gate,
            Some((REGULAR_SESSION_GATE.0, friday_end))
        );
        assert_eq!(
            friday.next_gate_start_unix,
            Some(ist_unix(2026, 11, 8, 17, 45))
        );
        // At 18:00 IST live MCX is still open, so a 95% pass stays in-session.
        assert_eq!(
            pressure_pass_limits(ist_unix(2026, 11, 6, 18, 0), friday, 95).1,
            Some(PressureGateReason::InSessionEmergency)
        );
        // After MCX persist end (23:59:30 IST), the pass runs off-session and
        // stops at Sunday's Muhurat 17:45 gate.
        let (limits, gate) = pressure_pass_limits(ist_unix(2026, 11, 6, 23, 59) + 30, friday, 95);
        assert_eq!(gate, Some(PressureGateReason::OffSessionDeadline));
        assert_eq!(
            limits.stop_at_unix_secs,
            Some(ist_unix(2026, 11, 8, 17, 45))
        );
        // Sunday (Muhurat): gated around its own session; the next gate skips
        // Monday's holiday to Tuesday 08:45.
        let sunday = pressure_session_day(&calendar, ist_unix(2026, 11, 8, 12, 0));
        assert_eq!(
            sunday.today_gate,
            Some((17 * 3_600 + 45 * 60, 19 * 3_600 + 15 * 60))
        );
        assert_eq!(
            sunday.next_gate_start_unix,
            Some(ist_unix(2026, 11, 10, 8, 45))
        );
        assert_eq!(
            pressure_pass_limits(ist_unix(2026, 11, 8, 18, 30), sunday, 80).1,
            Some(PressureGateReason::InSession)
        );
        // Monday holiday and Saturday: no session.
        assert_eq!(
            pressure_session_day(&calendar, ist_unix(2026, 11, 9, 10, 0)).today_gate,
            None
        );
        assert_eq!(
            pressure_gate_on(
                &calendar,
                chrono::NaiveDate::from_ymd_opt(2026, 11, 7).expect("d")
            ),
            None
        );
    }

    // Regression: PR DP review H1 — a gated pass whose only problem was a
    // table still being written read Dropped(0) and paged a false Critical.
    #[test]
    fn test_regression_h1_gated_wal_lag_only_stands_aside_ungated_escalates() {
        use tickvault_storage::partition_archive::ArchiveRunSummary;
        let gated = ArchiveRunSummary {
            pass_ran: true,
            pass_gated: true,
            tables_wal_not_applied: 1,
            ..ArchiveRunSummary::default()
        };
        assert_eq!(classify_pressure_pass(&gated), PressurePass::StoodAside);
        let ungated = ArchiveRunSummary {
            pass_gated: false,
            ..gated
        };
        assert_eq!(classify_pressure_pass(&ungated), PressurePass::Dropped(0));
        let gated_with_failure = ArchiveRunSummary { failed: 1, ..gated };
        assert_eq!(
            classify_pressure_pass(&gated_with_failure),
            PressurePass::Dropped(0)
        );
    }

    // Regression: PR DP review M3/M7 — off-session progress is refunded; the
    // in-session raw upload waits for 90%.
    #[test]
    fn test_regression_m3_m7_refund_off_session_progress_and_raw_upload_wanted() {
        assert_eq!(
            refund_off_session_progress(PressurePass::Dropped(3), true),
            PressurePass::GatedProgress(3)
        );
        assert_eq!(
            refund_off_session_progress(PressurePass::Dropped(0), true),
            PressurePass::Dropped(0),
            "nothing dropped still escalates"
        );
        assert_eq!(
            refund_off_session_progress(PressurePass::Dropped(3), false),
            PressurePass::Dropped(3)
        );
        assert_eq!(
            refund_off_session_progress(PressurePass::StoodAside, true),
            PressurePass::StoodAside
        );
        assert!(!raw_upload_wanted(true, false));
        assert!(raw_upload_wanted(true, true));
        assert!(raw_upload_wanted(false, false));
    }

    /// Regression, 2026-12-25: an escalated episode holds for hours in session,
    /// and only a pass or an escalation woke the uploader. The state here is the
    /// one the loop decides `Hold` on. The call in the loop is pinned by
    /// `test_projected_fill_is_wired_into_the_loop`.
    #[test]
    fn test_regression_an_in_session_hold_at_90_pct_wakes_the_uploader() {
        let cfg = cfg();
        let mut state = PressureState::default();
        fold_pressure_pass(
            &mut state,
            PressureAction::StartEpisode,
            0,
            PressurePass::Dropped(0),
        );
        apply_action(&mut state, PressureAction::Escalate, 60, None);
        let probe = PressureProbe::used(PRESSURE_EMERGENCY_USED_PCT);
        let action = decide_pressure_action(probe, &state, &cfg, 120);
        assert_eq!(action, PressureAction::Hold);
        assert!(hold_wakes_uploader(action, true, true));
        assert!(
            !hold_wakes_uploader(action, true, false),
            "below 90% the session's disk and network stay with capture"
        );
        for quiet in [PressureAction::Idle, PressureAction::Disabled] {
            assert!(!hold_wakes_uploader(quiet, true, true), "{quiet:?}");
            assert!(!hold_wakes_uploader(quiet, false, true), "{quiet:?}");
        }
    }

    // Regression: 2026-11-06 (PR DP-2) — a gated pass that dropped nothing
    // must not escalate, and a gated pass that dropped one partition must not
    // spend one of the four passes.
    #[test]
    fn test_regression_dp2_gated_passes_never_escalate_or_spend_passes() {
        use tickvault_storage::partition_archive::ArchiveRunSummary;
        let gated_nothing = ArchiveRunSummary {
            pass_ran: true,
            held_by_gate: 3,
            ..ArchiveRunSummary::default()
        };
        assert_eq!(
            classify_pressure_pass(&gated_nothing),
            PressurePass::StoodAside
        );
        let gated_one = ArchiveRunSummary {
            dropped: 1,
            ..gated_nothing
        };
        assert_eq!(
            classify_pressure_pass(&gated_one),
            PressurePass::GatedProgress(1)
        );
        assert_eq!(
            classify_pressure_pass(&ArchiveRunSummary {
                failed: 1,
                ..gated_nothing
            }),
            PressurePass::Dropped(0),
            "a failure still escalates"
        );
        assert_eq!(
            classify_pressure_pass(&ArchiveRunSummary {
                pass_ran: true,
                dropped: 2,
                ..ArchiveRunSummary::default()
            }),
            PressurePass::Dropped(2)
        );

        let cfg = cfg();
        let over = PressureProbe::used(cfg.pressure_high_water_pct.saturating_add(5).min(100));
        let mut state = PressureState::default();
        // Twenty one-partition passes in the session: never Escalate.
        for poll in 0..20_u64 {
            let action = decide_pressure_action(over, &state, &cfg, poll * 60);
            assert!(
                matches!(
                    action,
                    PressureAction::StartEpisode | PressureAction::ContinuePass
                ),
                "poll {poll}: {action:?}"
            );
            fold_pressure_pass(
                &mut state,
                action,
                poll * 60,
                PressurePass::GatedProgress(1),
            );
        }
        let ep = state.episode.expect("episode");
        assert_eq!(ep.passes_used, 0, "gated passes are refunded");
        assert_eq!(ep.last_pass_dropped, Some(1));
        assert!(!ep.escalated);
    }

    // Regression: audit 2026-11-15 (live-2) — five one-partition in-session
    // passes at a flat whole-number used% paged STORAGE-GAP-05 (12 Nov at
    // 75%, 13 Nov at 72%) although each pass freed a partition. Below 90% such
    // a pass is progress; at 90%+ it still counts toward the stall (PR DP
    // review M1), so a disk filling faster than one partition a pass pages.
    #[test]
    fn test_regression_live2_gated_stall_after_pass_counts_progress_only_at_emergency() {
        use tickvault_storage::disk_pressure::{GATED_STALL_PASSES, GatedStallTracker};
        let cfg = cfg();
        // The two live cases (72%, 75% = high water) and the top of the band.
        for used in [
            72_u8,
            cfg.pressure_high_water_pct,
            PRESSURE_EMERGENCY_USED_PCT - 1,
        ] {
            let emergency = used >= PRESSURE_EMERGENCY_USED_PCT;
            assert!(!emergency, "used {used}");
            let probe = PressureProbe::used(used);
            let mut tracker = GatedStallTracker::default();
            let mut state = PressureState::default();
            for poll in 0..20_u64 {
                let action = decide_pressure_action(probe, &state, &cfg, poll * 60);
                if !matches!(
                    action,
                    PressureAction::StartEpisode | PressureAction::ContinuePass
                ) {
                    break;
                }
                let pass = PressurePass::GatedProgress(1);
                let stalled = gated_stall_after_pass(&mut tracker, pass, true, emergency, used);
                assert!(
                    !stalled,
                    "used {used} poll {poll}: a pass that freed a partition is progress"
                );
                fold_pressure_pass(&mut state, action, poll * 60, pass);
            }
            if let Some(ep) = state.episode {
                assert!(!ep.gated_stalled, "used {used}");
            }
        }
        // At 90%+ the M1 escalation stays: five flat one-partition passes
        // stall the episode, in session or not.
        let used = PRESSURE_EMERGENCY_USED_PCT.saturating_add(2);
        for in_session in [true, false] {
            let mut tracker = GatedStallTracker::default();
            let mut stalled = false;
            for _ in 0..=GATED_STALL_PASSES {
                stalled = gated_stall_after_pass(
                    &mut tracker,
                    PressurePass::GatedProgress(1),
                    in_session,
                    true,
                    used,
                );
            }
            assert!(
                stalled,
                "in_session {in_session}: 90%+ gated progress at a flat used% stalls"
            );
        }
        // A pass that freed nothing still counts: five emergency stand-asides
        // at a flat used% stall the episode, as PR DP review M1 asked.
        let mut tracker = GatedStallTracker::default();
        let mut stalled = false;
        for _ in 0..=GATED_STALL_PASSES {
            stalled =
                gated_stall_after_pass(&mut tracker, PressurePass::StoodAside, true, true, used);
        }
        assert!(stalled, "stand-asides that free nothing still stall");
        // A drop resets it; a pass that never ran leaves it alone.
        assert!(!gated_stall_after_pass(
            &mut tracker,
            PressurePass::Dropped(3),
            true,
            true,
            used
        ));
        assert!(!gated_stall_after_pass(
            &mut tracker,
            PressurePass::NotRun,
            true,
            true,
            used
        ));
    }

    fn test_questdb() -> QuestDbConfig {
        QuestDbConfig {
            host: "127.0.0.1".to_string(),
            http_port: 9000,
            pg_port: 8812,
            ilp_port: 9009,
        }
    }

    fn cfg() -> PartitionRetentionConfig {
        PartitionRetentionConfig {
            retention_days: 90,
            market_data_hot_days: 35,
            // 1, matching config/base.toml since 2026-08-19. The fixture used
            // 3 before, which MASKED the widening defect: with 3 > the
            // pressure floor of 2, min() and a bare assignment agree, so the
            // bug was invisible to every test that used this fixture.
            depth_hot_days: 1,
            intraday_hot_days: 1,
            archive_enabled: true,
            pressure_archive_enabled: true,
            pressure_hot_days: 2,
            ..PartitionRetentionConfig::default()
        }
    }

    /// Four polls that met the daily leg's archive guard paged "could not be
    /// relieved" while that leg was freeing space (2026-12-24).
    #[test]
    fn test_regression_contended_polls_never_escalate_below_emergency() {
        use tickvault_storage::partition_archive::ArchiveRunSummary;
        let contended = classify_pressure_pass(&ArchiveRunSummary {
            contended: true,
            ..ArchiveRunSummary::default()
        });
        assert_eq!(contended, PressurePass::Contended);
        let cfg = cfg();
        let over = PressureProbe::used(cfg.pressure_high_water_pct);
        let polls = |emergency: bool| {
            let mut state = PressureState::default();
            for poll in 0..30_u64 {
                let action = decide_pressure_action(over, &state, &cfg, poll * 60);
                if action == PressureAction::Escalate {
                    return Some(poll);
                }
                let pass = contended_at_emergency_is_not_run(contended, emergency);
                fold_pressure_pass(&mut state, action, poll * 60, pass);
            }
            None
        };
        assert_eq!(polls(false), None, "another pass is doing the work");
        // At 90% and above it still counts, so a stuck pass is reported.
        assert_eq!(polls(true), Some(u64::from(cfg.pressure_max_passes)));
        // No bucket, or a failed WAL probe, still escalates.
        assert_eq!(
            contended_at_emergency_is_not_run(PressurePass::NotRun, false),
            PressurePass::NotRun
        );
    }

    // Regression: 2026-10-13 (DA-13d review) — a pressure pass that held
    // every depth partition for the after-close depth pass dropped 0, read as
    // "nothing reclaimable", and the next poll escalated: a false
    // STORAGE-GAP-05 Critical, then an hour with no reclaim. A stood-aside
    // pass must never escalate; a pass that genuinely dropped 0 still does.
    #[test]
    fn test_regression_da13d_held_depth_pass_never_escalates() {
        use tickvault_storage::partition_archive::ArchiveRunSummary;
        let held = ArchiveRunSummary {
            pass_ran: true,
            held_deferred_depth: 4,
            ..ArchiveRunSummary::default()
        };
        assert_eq!(classify_pressure_pass(&held), PressurePass::StoodAside);
        let held_and_dropped = ArchiveRunSummary { dropped: 2, ..held };
        assert_eq!(
            classify_pressure_pass(&held_and_dropped),
            PressurePass::Dropped(2)
        );
        assert_eq!(
            classify_pressure_pass(&ArchiveRunSummary::default()),
            PressurePass::NotRun
        );

        let cfg = cfg();
        let over = PressureProbe::used(cfg.pressure_high_water_pct.saturating_add(5).min(100));
        let mut state = PressureState::default();
        // Ninety polls: the depth pass's whole window at one poll a minute.
        for poll in 0..90_u64 {
            let action = decide_pressure_action(over, &state, &cfg, poll * 60);
            assert!(
                matches!(
                    action,
                    PressureAction::StartEpisode | PressureAction::ContinuePass
                ),
                "poll {poll}: a held depth pass must keep trying, got {action:?}"
            );
            fold_pressure_pass(&mut state, action, poll * 60, PressurePass::StoodAside);
        }
        let episode = state.episode.expect("the episode opened");
        assert_eq!(episode.passes_used, 0, "a stood-aside pass is not a pass");
        assert!(!episode.escalated);

        // Once the depth pass is done, a pass that really drops 0 escalates
        // exactly as before.
        let action = decide_pressure_action(over, &state, &cfg, 90 * 60);
        assert_eq!(action, PressureAction::ContinuePass);
        fold_pressure_pass(&mut state, action, 90 * 60, PressurePass::Dropped(0));
        assert_eq!(
            decide_pressure_action(over, &state, &cfg, 91 * 60),
            PressureAction::Escalate
        );
    }

    /// PR AA step 2: a pass held only because an old-hour writer had the
    /// archive quiesce lock stands aside; a pass held only because rows may
    /// still be in flight does NOT (it can persist, so it must escalate).
    #[test]
    fn test_quiesce_busy_stands_aside_but_in_flight_holds_escalate() {
        use tickvault_storage::partition_archive::ArchiveRunSummary;
        let busy = ArchiveRunSummary {
            pass_ran: true,
            held_quiesce_busy: 3,
            ..ArchiveRunSummary::default()
        };
        assert_eq!(classify_pressure_pass(&busy), PressurePass::StoodAside);
        let in_flight = ArchiveRunSummary {
            pass_ran: true,
            held_in_flight: 3,
            ..ArchiveRunSummary::default()
        };
        assert_eq!(classify_pressure_pass(&in_flight), PressurePass::Dropped(0));
    }

    /// PR AA step 2: the stood-aside hold of further passes needs marks AND
    /// the after-close window; in session (marks waiting for the evening)
    /// the next poll runs a pass, since newly old hours become archivable.
    #[test]
    fn test_depth_marks_hold_busy_only_after_close_with_marks() {
        let trading_day = chrono::NaiveDate::from_ymd_opt(2026, 7, 15).expect("summer weekday");
        let in_session = 11 * 3_600;
        let mcx_evening = 18 * 3_600;
        let post_mcx = 23 * 3_600 + 35 * 60;
        let before_dawn = 3 * 3_600;
        assert!(!depth_marks_hold_busy(trading_day, in_session, true));
        // Live MCX evening capture: deferred depth pass is NOT running yet.
        assert!(!depth_marks_hold_busy(trading_day, mcx_evening, true));
        assert!(depth_marks_hold_busy(trading_day, post_mcx, true));
        assert!(depth_marks_hold_busy(trading_day, before_dawn, true));
        assert!(!depth_marks_hold_busy(trading_day, post_mcx, false));
        assert!(!depth_marks_hold_busy(trading_day, before_dawn, false));
    }

    /// Regression: PR AA review finding 3. After one depth-only stand-aside,
    /// waiting marks held every later pressure pass until the marks cleared
    /// or 07:15 IST, although the depth pass sat at its disk floor and could
    /// clear nothing until this leg freed space. A floor-blocked depth pass no
    /// longer holds the leg, and an unblocked wait ends after
    /// `DEPTH_ASIDE_MAX_SKIPPED_POLLS` held polls.
    #[test]
    fn test_regression_depth_aside_wait_ends_at_floor_block_or_poll_cap() {
        let trading_day = chrono::NaiveDate::from_ymd_opt(2026, 7, 15).expect("summer weekday");
        let post_mcx = 23 * 3_600 + 41 * 60;
        let due = |busy| pressure_pass_due(PressureAction::ContinuePass, true, busy);
        // The depth pass stopped at its floor: the pass runs.
        assert!(due(depth_aside_holds_poll(
            true,
            trading_day,
            post_mcx,
            true,
            true,
            0
        )));
        // The depth pass can progress: the poll is held.
        assert!(!due(depth_aside_holds_poll(
            true,
            trading_day,
            post_mcx,
            true,
            false,
            0
        )));
        // Not a depth-only stand-aside, or no marks: never held.
        assert!(due(depth_aside_holds_poll(
            false,
            trading_day,
            post_mcx,
            true,
            false,
            0
        )));
        assert!(due(depth_aside_holds_poll(
            true,
            trading_day,
            post_mcx,
            false,
            false,
            0
        )));

        // The loop's counter: held polls add one, a pass resets it. With the
        // depth pass never finishing, a pass runs every 11th poll.
        let mut skipped: u32 = 0;
        let mut passes_at = Vec::new();
        for poll in 0..23_u32 {
            let busy = depth_aside_holds_poll(true, trading_day, post_mcx, true, false, skipped);
            if due(busy) {
                passes_at.push(poll);
                skipped = 0;
            } else {
                skipped = skipped.saturating_add(1);
            }
        }
        assert_eq!(DEPTH_ASIDE_MAX_SKIPPED_POLLS, 10);
        assert_eq!(passes_at, vec![10, 21]);
    }

    /// PR AA review: only a pass that stood aside SOLELY for depth marks may
    /// hold the next polls. One that stood aside because a spill replay or a
    /// catch-up chunk had the quiesce lock (even with depth hours held too)
    /// is retried at the next poll; before the fix it waited for the marks,
    /// all night when the depth pass sat at its disk floor.
    #[test]
    fn test_regression_quiesce_busy_stand_aside_never_waits_for_depth_marks() {
        use tickvault_storage::partition_archive::ArchiveRunSummary;
        let summary = |deferred: u32, busy: u32, gate: u32| ArchiveRunSummary {
            pass_ran: true,
            held_deferred_depth: deferred,
            held_quiesce_busy: busy,
            held_by_gate: gate,
            ..ArchiveRunSummary::default()
        };
        assert!(stood_aside_only_for_depth_marks(&summary(2, 0, 0)));
        assert!(!stood_aside_only_for_depth_marks(&summary(0, 3, 0)));
        assert!(!stood_aside_only_for_depth_marks(&summary(2, 3, 0)));
        assert!(!stood_aside_only_for_depth_marks(&summary(2, 0, 1)));
        let dropped = ArchiveRunSummary {
            dropped: 1,
            ..summary(2, 0, 0)
        };
        assert!(!stood_aside_only_for_depth_marks(&dropped));
        // In the loop: a quiesce-busy stand-aside never holds the next poll,
        // even with marks waiting after the close.
        let trading_day = chrono::NaiveDate::from_ymd_opt(2026, 7, 15).expect("summer weekday");
        let post_mcx = 23 * 3_600 + 40 * 60;
        let busy_only = summary(0, 3, 0);
        let depth_gate_busy = stood_aside_only_for_depth_marks(&busy_only)
            && depth_marks_hold_busy(trading_day, post_mcx, true);
        assert!(pressure_pass_due(
            PressureAction::ContinuePass,
            true,
            depth_gate_busy
        ));
    }

    // Regression: 2026-10-13 (DA-13d re-review) — a pass that held depth AND
    // hit a real failure stood aside, so passes_used never moved, passes
    // reran every minute past the cap, and a real STORAGE-GAP-05 waited up to
    // ~90 minutes. Only a pure hold stands aside; a stood-aside episode,
    // escalated or not, runs no further pass while the gate stays taken.
    #[test]
    fn test_regression_da13d_fold_pressure_pass_only_a_pure_hold_stands_aside() {
        use tickvault_storage::partition_archive::ArchiveRunSummary;
        let held = ArchiveRunSummary {
            pass_ran: true,
            held_deferred_depth: 2,
            ..ArchiveRunSummary::default()
        };
        assert_eq!(classify_pressure_pass(&held), PressurePass::StoodAside);
        let real_trouble = [
            ArchiveRunSummary { failed: 1, ..held },
            ArchiveRunSummary {
                tables_wal_suspended: 1,
                ..held
            },
            ArchiveRunSummary {
                tables_wal_not_applied: 1,
                ..held
            },
            ArchiveRunSummary {
                tables_list_failed: 1,
                ..held
            },
        ];
        let cfg = cfg();
        let over = PressureProbe::used(cfg.pressure_high_water_pct.saturating_add(5).min(100));
        for summary in real_trouble {
            let pass = classify_pressure_pass(&summary);
            assert_eq!(pass, PressurePass::Dropped(0), "{summary:?}");
            let mut state = PressureState::default();
            let action = decide_pressure_action(over, &state, &cfg, 0);
            assert_eq!(action, PressureAction::StartEpisode);
            fold_pressure_pass(&mut state, action, 0, pass);
            assert_eq!(
                decide_pressure_action(over, &state, &cfg, 60),
                PressureAction::Escalate,
                "a real failure behind a hold must still escalate: {summary:?}"
            );
        }

        // A pure hold: the next ContinuePass is held while the gate is busy,
        // runs once it frees; a StartEpisode always runs.
        assert!(!pressure_pass_due(PressureAction::ContinuePass, true, true));
        assert!(pressure_pass_due(PressureAction::ContinuePass, true, false));
        assert!(pressure_pass_due(
            PressureAction::ContinuePass,
            false,
            false
        ));
        assert!(pressure_pass_due(PressureAction::StartEpisode, true, true));

        // An escalated episode whose re-arm stood aside: its next re-arm
        // polls are held too, and no re-arm is spent while held.
        let mut state = PressureState::default();
        let a = decide_pressure_action(over, &state, &cfg, 0);
        fold_pressure_pass(&mut state, a, 0, PressurePass::Dropped(5));
        let a = decide_pressure_action(over, &state, &cfg, 60);
        fold_pressure_pass(&mut state, a, 60, PressurePass::Dropped(0));
        let a = decide_pressure_action(over, &state, &cfg, 120);
        assert_eq!(a, PressureAction::Escalate);
        apply_action(&mut state, a, 120, None);
        let rearm_at = 120 + tickvault_storage::disk_pressure::PRESSURE_REARM_AFTER_SECS;
        let a = decide_pressure_action(over, &state, &cfg, rearm_at);
        assert_eq!(a, PressureAction::ContinuePass, "the re-arm is due");
        fold_pressure_pass(&mut state, a, rearm_at, PressurePass::StoodAside);
        let rearms_before = state.episode.map(|e| e.rearms_used);
        let mut passes = 0;
        for poll in 1..=90_u64 {
            let a = decide_pressure_action(over, &state, &cfg, rearm_at + poll * 60);
            if pressure_pass_due(a, true, true) {
                passes += 1;
            }
        }
        assert_eq!(passes, 0, "no pass reruns while the depth pass holds");
        assert_eq!(state.episode.map(|e| e.rearms_used), rearms_before);
    }

    #[test]
    fn pressure_config_compresses_market_data_not_audit() {
        let p = pressure_config(&cfg(), false);
        assert_eq!(
            p.market_data_hot_days, 2,
            "minute history compresses 35 -> 2"
        );
        // 1, NOT 2. Re-blessed 2026-08-19: this line asserted 2, which was
        // the DEFECT stated as the contract — pressure raising the depth
        // window from the configured 1 to the floor of 2, retaining an extra
        // day of the heaviest table exactly when the disk is full.
        assert_eq!(
            p.depth_hot_days, 1,
            "pressure must never RAISE a window above what is configured"
        );
        assert_eq!(
            p.intraday_hot_days, 1,
            "intraday must be compressible by pressure, and never raised"
        );
        assert_eq!(
            p.retention_days, 90,
            "audit/daily tables are small and several are SEBI 5y — pressure comes \
             from market data, so pressure acts on market data"
        );
    }

    #[test]
    fn pressure_never_widens_any_window() {
        // The general invariant, asserted per class rather than per literal:
        // whatever pressure computes, no class may come back LARGER than it
        // went in. This is the test whose absence let the depth defect ship.
        for configured in [0_u32, 1, 2, 3, 15, 35, u32::MAX] {
            let mut c = cfg();
            c.market_data_hot_days = configured;
            c.depth_hot_days = configured;
            c.intraday_hot_days = configured;
            let p = pressure_config(&c, false);
            assert!(
                p.market_data_hot_days <= configured,
                "market_data widened {configured} -> {}",
                p.market_data_hot_days
            );
            assert!(
                p.depth_hot_days <= configured,
                "depth widened {configured} -> {}",
                p.depth_hot_days
            );
            assert!(
                p.intraday_hot_days <= configured,
                "intraday widened {configured} -> {}",
                p.intraday_hot_days
            );
        }
    }

    #[test]
    fn pressure_leaves_audit_retention_alone_at_every_input() {
        // The other half of the contract: SEBI/audit tables are never touched
        // by pressure, whatever the market-data windows are set to.
        for configured in [0_u32, 1, 35, u32::MAX] {
            let mut c = cfg();
            c.depth_hot_days = configured;
            assert_eq!(pressure_config(&c, false).retention_days, 90);
        }
    }

    #[test]
    fn pressure_config_cannot_reach_below_the_floor() {
        let mut c = cfg();
        c.pressure_hot_days = 0;
        let p = pressure_config(&c, false);
        assert_eq!(
            p.market_data_hot_days, 2,
            "today and yesterday stay untouchable even when the config asks for 0"
        );
        // The configured 1 stands: min(1, floor 2) == 1. The floor bounds how
        // far pressure may COMPRESS, never how much it may retain.
        assert_eq!(p.depth_hot_days, 1);
    }

    // Regression: PR AA review finding 4 (2026-11-08). An episode the
    // projected-fill trigger opened at 58% used went through this config and
    // cut the candle and other market-data day windows 15 -> 2, so candle day
    // partitions 3 to 15 days old were copied and dropped. Quote 51 lets the
    // projection move only the hour tables; the day windows must stay.
    #[test]
    fn test_regression_projected_only_pass_keeps_the_day_windows() {
        let mut c = cfg();
        c.market_data_hot_days = 15;
        c.depth_hot_days = 3;
        c.intraday_hot_days = 4;
        let p = pressure_config(&c, true);
        assert_eq!(p.market_data_hot_days, 15, "candle day window kept");
        assert_eq!(p.depth_hot_days, 3);
        assert_eq!(p.intraday_hot_days, 4);
        assert_eq!(p.retention_days, 90);
        assert!(p.under_disk_pressure, "the hour path still runs");
        // Recheck of finding 4: the same as the daily leg, which never forces
        // `market_depth` past a pending spill file.
        let mut forcing = c.clone();
        forcing.market_depth_force_with_spill_pending = true;
        assert!(
            !pressure_config(&forcing, true).market_depth_force_with_spill_pending,
            "a projected-only pass never forces market_depth past a spill file"
        );
        assert!(pressure_config(&forcing, false).market_depth_force_with_spill_pending);
        let used_space = pressure_config(&c, false);
        assert_eq!(used_space.market_data_hot_days, 2, "used-space compresses");
        assert!(used_space.under_disk_pressure);
    }

    #[test]
    fn test_pass_is_projected_only_reads_the_volume_then_the_episode() {
        let c = cfg();
        let high = c.pressure_high_water_pct;
        let none = PressureState::default();
        // A pass that opens the episode: below high water only the projection
        // could have opened it.
        assert!(pass_is_projected_only(
            &none,
            PressureAction::StartEpisode,
            high - 17,
            &c
        ));
        assert!(!pass_is_projected_only(
            &none,
            PressureAction::StartEpisode,
            high,
            &c
        ));
        // Later passes in the low-to-high band follow the episode's own flag.
        let band = c.pressure_low_water_pct;
        let mut st = PressureState::default();
        apply_action(&mut st, PressureAction::StartEpisode, 0, Some(1));
        assert!(!pass_is_projected_only(
            &st,
            PressureAction::ContinuePass,
            band,
            &c
        ));
        if let Some(ep) = st.episode.as_mut() {
            ep.projected_only = true;
        }
        assert!(pass_is_projected_only(
            &st,
            PressureAction::ContinuePass,
            band,
            &c
        ));
        assert!(!pass_is_projected_only(
            &none,
            PressureAction::ContinuePass,
            band,
            &c
        ));
    }

    // Regression: recheck of PR AA finding 4 (2026-11-08). A used-space
    // episode opened at 76% fell to 58% (below the 60% low water) while the
    // projection stayed short, so the episode stayed open, and its passes
    // took the compressing config: candle day partitions 3 to 15 days old
    // went at 58% used, only because of the projection.
    #[test]
    fn test_regression_used_space_episode_below_low_water_keeps_the_day_windows() {
        let mut c = cfg();
        c.market_data_hot_days = 15;
        let low = c.pressure_low_water_pct;
        let mut st = PressureState::default();
        apply_action(&mut st, PressureAction::StartEpisode, 0, Some(1));
        note_episode_level(&mut st, PressureAction::StartEpisode, Some(76), &c);
        assert!(
            !st.episode.expect("open").projected_only,
            "a used-space episode"
        );
        assert!(pass_is_projected_only(
            &st,
            PressureAction::ContinuePass,
            low - 2,
            &c
        ));
        let p = pressure_config(
            &c,
            pass_is_projected_only(&st, PressureAction::ContinuePass, low - 2, &c),
        );
        assert_eq!(
            p.market_data_hot_days, 15,
            "candle day window kept below low water"
        );
    }

    /// Recheck of PR AA finding 4: the decision sequence of one day through the
    /// real decision, episode-level and fold functions. Every pass below low
    /// water, and every pass of an episode the projection opened below high
    /// water, keeps the candle day window; only a pass at or above high water
    /// (or in the band after high water was read) compresses.
    #[test]
    fn test_pressure_day_keeps_candle_day_windows_unless_used_space_drives_the_pass() {
        let mut c = cfg();
        c.market_data_hot_days = 15;
        c.pressure_projected_fill_enabled = true;
        c.pressure_projected_min_used_pct = 50;
        c.pressure_max_passes = 1_000;
        let high = c.pressure_high_water_pct;
        let low = c.pressure_low_water_pct;
        // (used %, projection short) per poll, two days: a projection-only
        // day at 58%, then a used-space episode that falls below low water
        // while the projection stays short.
        let polls: [(u8, bool); 10] = [
            (58, true),
            (58, true),
            (59, true),
            (52, false),
            (76, true),
            (70, true),
            (62, true),
            (58, true),
            (55, true),
            (55, false),
        ];
        let mut st = PressureState::default();
        let mut now = 1_000_000_u64;
        let mut passes = 0_u32;
        for (used, short) in polls {
            now += 3_600;
            let probe = PressureProbe {
                used_pct: Some(used),
                projected_short: short,
            };
            let action = decide_pressure_action(probe, &st, &c, now);
            note_episode_level(&mut st, action, Some(used), &c);
            if matches!(
                action,
                PressureAction::StartEpisode | PressureAction::ContinuePass
            ) {
                passes += 1;
                let keep = pass_is_projected_only(&st, action, used, &c);
                let days = pressure_config(&c, keep).market_data_hot_days;
                if used < high && (used < low || keep) {
                    assert_eq!(days, 15, "pass at {used}% must keep the day window");
                } else {
                    assert_eq!(days, 2, "a used-space pass at {used}% compresses");
                }
                if used < low {
                    assert_eq!(days, 15, "below low water nothing compresses ({used}%)");
                }
            }
            apply_action(&mut st, action, now, Some(1));
            note_episode_level(&mut st, action, Some(used), &c);
        }
        assert!(
            passes >= 7,
            "the sequence must reach its passes, ran {passes}"
        );
    }

    #[test]
    fn test_projected_only_reaches_the_pass_config() {
        // Source scan: the loop computes the flag and the pass builds its
        // config from it, so a projected episode can never take the
        // compressing config.
        let src = include_str!("disk_pressure_boot.rs");
        let prod = src.split("#[cfg(test)]").next().unwrap_or("");
        assert!(
            prod.contains("pass_is_projected_only(&state, action, used, &cfg)")
                && prod.contains("run_one_pass(&questdb, &cfg, limits, projected_only)")
                && prod.contains("pressure_config(cfg, projected_only)"),
            "the projected-only flag must reach pressure_config"
        );
    }

    #[test]
    fn pressure_config_preserves_everything_else() {
        let mut c = cfg();
        c.archive_bucket = "tv-prod-cold".to_string();
        c.max_partitions_per_run = 200;
        let p = pressure_config(&c, false);
        assert_eq!(p.archive_bucket, "tv-prod-cold");
        assert_eq!(p.max_partitions_per_run, 200);
        assert!(p.archive_enabled, "the pass still needs the archive leg on");
    }

    #[test]
    fn spawn_supervised_disk_pressure_loop_returns_none_when_disabled() {
        let mut c = cfg();
        c.pressure_archive_enabled = false;
        assert!(
            spawn_supervised_disk_pressure_loop(
                PathBuf::from("/tmp"),
                test_questdb(),
                c,
                test_calendar()
            )
            .is_none(),
            "a disabled build must not even spawn the task"
        );
    }

    #[test]
    fn spawn_supervised_disk_pressure_loop_refuses_unusable_thresholds() {
        let mut c = cfg();
        c.pressure_low_water_pct = 90; // above the 75 high water
        assert!(
            spawn_supervised_disk_pressure_loop(
                PathBuf::from("/tmp"),
                test_questdb(),
                c,
                test_calendar()
            )
            .is_none(),
            "a threshold pair the operator did not mean must be visible, not quietly fixed"
        );
    }

    #[test]
    fn the_pressure_loop_decides_shedding_only_on_a_reading_it_actually_got() {
        // The failure this pins: `probe.used_pct` is `None` on a blind probe,
        // and `unwrap_or(0)` two lines above reads as 0% used = 100% free.
        // Feeding that to the shed decision would RESTORE every depth feed on
        // the exact poll where the loop cannot see the disk at all.
        let src = include_str!("disk_pressure_boot.rs");
        let test_marker = concat!("#[cfg(", "test)]");
        let production = src.split(test_marker).next().unwrap_or(src);

        assert!(
            production.contains("if let Some(pct) = probe.used_pct"),
            "the shed decision must be inside a Some(pct) binding, never on the \
             unwrap_or(0) fallback"
        );
        assert!(
            production.contains("free_fraction_from_used_pct(pct)"),
            "the loop measures USED and the gate decides on FREE — the named \
             converter is what stops the two conventions being mixed"
        );
        assert!(
            production.contains("matches!(action, PressureAction::Escalate)"),
            "shedding must be gated on retention having nothing left to reclaim \
             — reclaim first, shed second"
        );
        assert!(
            production.contains("if INGEST_SHED.set(next)"),
            "only a real transition may log — a level held for hours must not \
             repeat the same warning every poll"
        );
    }

    /// Regression (2026-12-24 audit): the 15% and 8% limits were read only on
    /// the one poll that escalates. A volume that escalated at 78% used with
    /// nothing old enough to move, then filled, kept writing every order-book
    /// row until 4% free.
    #[test]
    fn test_regression_shed_limits_apply_after_the_escalating_poll() {
        let cfg = cfg();
        let mut state = PressureState::default();
        apply_action(&mut state, PressureAction::StartEpisode, 0, Some(0));
        let mut shed_state = ShedSignalState::default();
        let mut anchor = None;
        // The same poll time throughout, so no burn rate can be measured and
        // only the free-space limits decide.
        let mut prev_free = None;
        for (used, action, want) in [
            (78, PressureAction::Escalate, ShedLevel::None),
            (87, PressureAction::Hold, ShedLevel::InlineDepth),
            (93, PressureAction::Hold, ShedLevel::AllDepth),
        ] {
            let decided = decide_pressure_action(PressureProbe::used(used), &state, &cfg, 60);
            assert_eq!(decided, action, "used {used}");
            let at_floor = retention_at_floor(decided, &state);
            let level = shed_level_for(
                &mut shed_state,
                used,
                None,
                at_floor,
                &mut anchor,
                &mut prev_free,
                60,
                &cfg,
            )
            .0;
            assert_eq!(level, want, "used {used}");
            apply_action(&mut state, decided, 60, None);
        }
        // An episode that escalated with its passes used up, the last of
        // which still freed something, runs no pass until its re-arm.
        let mut used_up = PressureState::default();
        apply_action(&mut used_up, PressureAction::StartEpisode, 0, Some(3));
        apply_action(&mut used_up, PressureAction::Escalate, 0, None);
        let decided = decide_pressure_action(PressureProbe::used(87), &used_up, &cfg, 60);
        assert_eq!(decided, PressureAction::Hold);
        assert!(retention_at_floor(decided, &used_up));
        // An open episode that still frees space is not at its floor.
        let mut freeing = PressureState::default();
        apply_action(&mut freeing, PressureAction::StartEpisode, 0, Some(4));
        assert!(!retention_at_floor(PressureAction::ContinuePass, &freeing));
        assert!(!retention_at_floor(
            PressureAction::Idle,
            &PressureState::default()
        ));
    }

    /// Regression (2026-12-24 audit): the loop awaited a pass with nothing
    /// else running, so for a quarter of an hour nobody read the volume and
    /// the 4% limit could not act.
    #[tokio::test(start_paused = true)]
    async fn test_regression_a_long_pass_never_stops_the_shed_decision() {
        let cfg = cfg();
        let mut ticker =
            tokio::time::interval(Duration::from_secs(DISK_PRESSURE_POLL_INTERVAL_SECS));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker.tick().await;
        let mut shed_state = ShedSignalState::default();
        let mut level = ShedLevel::None;
        let mut anchor = None;
        let mut prev_free = None;
        let mut readings = 0_u32;
        let done = run_pass_watching_disk(
            async {
                tokio::time::sleep(Duration::from_secs(15 * 60)).await;
                7_u8
            },
            &mut ticker,
            || DiskHealthOutcome::Ok {
                free_bytes: 3,
                total_bytes: 100,
            },
            |pct, free| {
                readings += 1;
                level = shed_level_for(
                    &mut shed_state,
                    pct,
                    Some(free),
                    false,
                    &mut anchor,
                    &mut prev_free,
                    0,
                    &cfg,
                )
                .0;
            },
        )
        .await;
        assert_eq!(done, 7, "the pass ran to its own end");
        assert!(readings >= 14, "one reading a minute: {readings}");
        assert_eq!(level, ShedLevel::AllDepth);
        // A blind volume never reaches the decision, and the pass still ends.
        let pass = tokio::time::sleep(Duration::from_secs(300));
        let blind = || DiskHealthOutcome::ProbeFailed { reason: "test" };
        run_pass_watching_disk(pass, &mut ticker, blind, |_, _| panic!("blind reading")).await;
    }

    #[test]
    fn a_blind_probe_would_have_restored_everything_if_it_reached_the_decision() {
        // Why the guard above is worth a test rather than a comment: this is
        // the actual arithmetic of the bug it prevents.
        let blind_used = 0_u8; // what `unwrap_or(0)` produces
        let free = free_fraction_from_used_pct(blind_used);
        assert_eq!(
            tickvault_common::ingest_shed::decide_shed_level(
                tickvault_common::ingest_shed::ShedLevel::AllDepth,
                free,
                true
            ),
            tickvault_common::ingest_shed::ShedLevel::None,
            "a blind probe fed through as 0% used restores everything — which \
             is precisely why it must never reach the decision"
        );
    }

    #[test]
    fn the_pressure_loop_decides_shedding_on_runway_as_well_as_percentage() {
        // The 2026-08-28 session ended at 55% free — nowhere near the 15%
        // fractional bar — and roughly one session of writes from a full
        // disk. A loop that consults only the percentage cannot see that, so
        // this pins that it consults both.
        let src = include_str!("disk_pressure_boot.rs");
        let test_marker = concat!("#[cfg(", "test)]");
        let production = src.split(test_marker).next().unwrap_or(src);

        assert!(
            production.contains("decide_shed_level_all_signals_tracked("),
            "the loop must use the stateful tracked all-signals decision"
        );
        assert!(
            production.contains("cfg.ingest_shed_session_burn_bytes"),
            "the burn must come from config — a hardcoded number would decide \
             what a box captures without an operator ever setting it"
        );
        assert!(
            production.contains("tv_disk_runway_sessions"),
            "the runway must be published every poll, or an operator can only \
             ever learn about it from the transition that already happened"
        );
    }

    #[test]
    fn a_byte_count_the_probe_never_returned_stands_the_runway_down() {
        // The blind-reading bug, in both its runway and exhaustion forms:
        // passing `None` directly into `decide_shed_level_all_signals_tracked`
        // prevents a synthetic `0` byte count from flowing into EITHER
        // `runway_sessions` OR `seconds_to_disk_full`.
        let src = include_str!("disk_pressure_boot.rs");
        let test_marker = concat!("#[cfg(", "test)]");
        let production = src.split(test_marker).next().unwrap_or(src);

        assert!(
            !production.contains("None => (0, 0)"),
            "converting None free_bytes to 0 previously triggered false exhaustion AllDepth"
        );
        assert!(
            !production.contains("free_bytes_seen.unwrap_or(0)"),
            "a bare 0-byte fallback is exactly the shape this guard forbids"
        );

        // Behavioral regression proof: anchored at 500 GiB, 2h later a poll with
        // `free_bytes_seen = None` and a live session burn must NOT trigger AllDepth.
        let mut c = cfg();
        c.ingest_shed_session_burn_bytes = 148_000_000_000;
        let mut shed_state = ShedSignalState::default();
        let mut anchor = Some((500_000_000_000_u64, 0_u64));
        let mut prev_free = Some(500_000_000_000_u64);
        let (lvl, secs_to_full, runway) = shed_level_for(
            &mut shed_state,
            45, // 55% free
            None,
            false,
            &mut anchor,
            &mut prev_free,
            tickvault_common::ingest_shed::MIN_BURN_OBSERVATION_SECS + 120,
            &c,
        );
        assert_eq!(lvl, ShedLevel::None);
        assert_eq!(secs_to_full, None);
        assert_eq!(runway, None);
    }

    #[test]
    fn test_wave44_h1_step_gain_reanchors_burn_after_mid_session_reclaim() {
        let mut c = cfg();
        c.ingest_shed_session_burn_bytes = 0; // isolate exhaustion/anchor maintenance
        let mut shed_state = ShedSignalState::default();
        let gib = 1024 * 1024 * 1024_u64;
        let mut anchor = None;
        let mut prev_free = None;
        // Start at 100 GiB free, burn down to 50 GiB free.
        let _ = shed_level_for(
            &mut shed_state,
            50,
            Some(100 * gib),
            false,
            &mut anchor,
            &mut prev_free,
            0,
            &c,
        );
        assert_eq!(anchor, Some((100 * gib, 0)));
        let _ = shed_level_for(
            &mut shed_state,
            75,
            Some(50 * gib),
            false,
            &mut anchor,
            &mut prev_free,
            3_600,
            &c,
        );
        assert_eq!(anchor, Some((100 * gib, 0)));
        // Mid-session reclaim frees +12 GiB -> 62 GiB (still below original 100 GiB anchor,
        // but > prev_free + 8 GiB): MUST re-anchor immediately to (62 GiB, 3_660).
        let _ = shed_level_for(
            &mut shed_state,
            69,
            Some(62 * gib),
            false,
            &mut anchor,
            &mut prev_free,
            3_660,
            &c,
        );
        assert_eq!(
            anchor,
            Some((62 * gib, 3_660)),
            "a >8 GiB step gain over min_free_since_anchor must re-anchor even below initial anchor"
        );
        // Now burn down to 40 GiB, then reclaim gradually (+3 GiB/poll across 3 polls = +9 GiB > 8 GiB):
        // each individual poll is <= 8 GiB, yet cumulative gain over monotone min_free_since_anchor
        // exceeds 8 GiB and MUST re-anchor!
        let _ = shed_level_for(
            &mut shed_state,
            80,
            Some(40 * gib),
            false,
            &mut anchor,
            &mut prev_free,
            4_200,
            &c,
        );
        assert_eq!(anchor, Some((62 * gib, 3_660)));
        let _ = shed_level_for(
            &mut shed_state,
            78,
            Some(43 * gib),
            false,
            &mut anchor,
            &mut prev_free,
            4_260,
            &c,
        );
        assert_eq!(anchor, Some((62 * gib, 3_660)));
        let _ = shed_level_for(
            &mut shed_state,
            77,
            Some(46 * gib),
            false,
            &mut anchor,
            &mut prev_free,
            4_320,
            &c,
        );
        assert_eq!(anchor, Some((62 * gib, 3_660)));
        let _ = shed_level_for(
            &mut shed_state,
            75,
            Some(49 * gib),
            false,
            &mut anchor,
            &mut prev_free,
            4_380,
            &c,
        );
        assert_eq!(
            anchor,
            Some((49 * gib, 4_380)),
            "gradual multi-poll reclaim >8 GiB above min_free_since_anchor must re-anchor"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_wave44_h4_ballast_intermediate_symlink_and_transient_failed_retry() {
        let temp_root =
            std::fs::canonicalize(std::env::temp_dir()).unwrap_or_else(|_| std::env::temp_dir());
        let base = temp_root.join(format!(
            "tv-ballast-w44-h4-{}-{}",
            std::process::id(),
            line!()
        ));
        std::fs::create_dir_all(&base).expect("mkdir base");
        let real_root = base.join("real-root");
        let real_sub = real_root.join("sub");
        std::fs::create_dir_all(&real_sub).expect("mkdir real_sub");
        let victim = real_sub.join("emergency-ballast.bin");
        std::fs::write(&victim, b"precious").expect("seed victim");
        // Intermediate ancestor is a symlink (`sym-mid -> real-root`), while final parent `sub` is a real dir!
        let sym_mid = base.join("sym-mid");
        let _ = rustix::fs::unlink(&sym_mid);
        std::os::unix::fs::symlink(&real_root, &sym_mid).expect("symlink intermediate");
        let attack_path = sym_mid.join("sub").join("emergency-ballast.bin");
        assert!(matches!(
            release_ballast_file_anchored(&attack_path),
            BallastReleaseOutcome::RefusedNonRegular
        ));
        assert_eq!(
            std::fs::read(&victim).expect("victim intact"),
            b"precious",
            "intermediate symlink ancestor must be rejected without touching victim"
        );

        // Transient Failed outcome must NOT latch attempted_in_episode, while terminal outcomes DO.
        let mut tracker = BallastReleaseTracker::new(base.join("missing.bin"));
        tracker.apply_outcome(BallastReleaseOutcome::Failed(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "simulated wedge",
        )));
        assert!(
            !tracker
                .attempted_in_episode
                .load(std::sync::atomic::Ordering::Acquire),
            "transient Failed outcome must leave attempted_in_episode false for retry"
        );
        tracker.apply_outcome(BallastReleaseOutcome::AlreadyAbsent);
        assert!(
            tracker
                .attempted_in_episode
                .load(std::sync::atomic::Ordering::Acquire),
            "terminal outcome must latch attempted_in_episode true"
        );

        let _ = rustix::fs::unlink(&sym_mid);
        let _ = rustix::fs::unlink(&victim);
        let _ = rustix::fs::rmdir(&real_sub);
        let _ = rustix::fs::rmdir(&real_root);
        let _ = rustix::fs::rmdir(&base);
    }

    #[test]
    fn test_wave44_h5_pressure_gate_on_own_session_and_weekday_evening_muhurat() {
        use tickvault_common::config::{MuhuratTradingEntry, NseHolidayEntry, TradingConfig};
        let cal_cfg = TradingConfig {
            market_open_time: "09:00:00".to_owned(),
            market_close_time: "15:30:00".to_owned(),
            order_cutoff_time: "15:29:00".to_owned(),
            data_collection_start: "09:00:00".to_owned(),
            data_collection_end: "16:00:00".to_owned(),
            timezone: "Asia/Kolkata".to_owned(),
            max_orders_per_second: 10,
            nse_holidays: vec![NseHolidayEntry {
                date: "2026-01-26".to_owned(),
                name: "Republic Day".to_owned(),
            }],
            muhurat_trading_dates: vec![
                MuhuratTradingEntry {
                    date: "2026-10-21".to_owned(),
                    name: "Shortened Weekday Special".to_owned(),
                    session_start_ist: "13:45".to_owned(),
                    session_end_ist: "14:45".to_owned(),
                },
                MuhuratTradingEntry {
                    date: "2026-11-08".to_owned(),
                    name: "Diwali Muhurat Sun".to_owned(),
                    session_start_ist: "18:15".to_owned(),
                    session_end_ist: "19:15".to_owned(),
                },
                MuhuratTradingEntry {
                    date: "2026-11-09".to_owned(),
                    name: "Weekday Evening Muhurat".to_owned(),
                    session_start_ist: "18:15".to_owned(),
                    session_end_ist: "19:15".to_owned(),
                },
            ],
            nse_mock_trading_dates: Vec::new(),
        };
        let cal = TradingCalendar::from_config(&cal_cfg).expect("parse calendar");
        // 1. Holiday -> None.
        let holiday = chrono::NaiveDate::from_ymd_opt(2026, 1, 26).unwrap();
        assert_eq!(pressure_gate_on(&cal, holiday), None);
        // 2. Shortened weekday session (2026-10-21 Wed 13:45-14:45) -> own_session_secs: 13:30..14:45.
        let shortened = chrono::NaiveDate::from_ymd_opt(2026, 10, 21).unwrap();
        assert_eq!(
            pressure_gate_on(&cal, shortened),
            Some((13 * 3600 + 30 * 60, 14 * 3600 + 45 * 60))
        );
        // 3. Weekend Muhurat (2026-11-08 Sun 18:15-19:15) -> 18:00..19:15.
        let sun_muhurat = chrono::NaiveDate::from_ymd_opt(2026, 11, 8).unwrap();
        assert_eq!(
            pressure_gate_on(&cal, sun_muhurat),
            Some((18 * 3600, 19 * 3600 + 15 * 60))
        );
        // 4. Weekday trading day + evening Muhurat (2026-11-09 Mon 18:15-19:15)
        //    -> union with live winter MCX capture 08:45..23:59.
        let mon_muhurat = chrono::NaiveDate::from_ymd_opt(2026, 11, 9).unwrap();
        let mon_end =
            tickvault_common::session_window::mcx_persist_end_secs_of_day_ist(mon_muhurat);
        assert_eq!(
            pressure_gate_on(&cal, mon_muhurat),
            Some((REGULAR_SESSION_GATE.0, mon_end.max(19 * 3600 + 15 * 60)))
        );
    }

    #[tokio::test]
    async fn test_main_loop_probe_disk_bounded_times_out_on_wedged_disk() {
        const TEST_PROBE_TIMEOUT_MS: u64 = 50;
        const TEST_WEDGED_WAIT_SECS: u64 = 5;
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let outcome = probe_disk_bounded_with_timeout(
            move || {
                // Simulate a wedged kernel statvfs call that blocks past the probe timeout.
                let _ = rx.recv_timeout(Duration::from_secs(TEST_WEDGED_WAIT_SECS));
                DiskHealthOutcome::Ok {
                    free_bytes: 100,
                    total_bytes: 100,
                }
            },
            Duration::from_millis(TEST_PROBE_TIMEOUT_MS),
        )
        .await;
        drop(tx);
        assert!(
            matches!(outcome, DiskHealthOutcome::ProbeFailed { .. }),
            "wedged probe must time out and return ProbeFailed instead of hanging the loop"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_pr11_ballast_auto_releases_only_at_all_depth_and_handles_symlink_and_eacces() {
        use std::os::unix::fs::PermissionsExt as _;

        let base =
            std::env::temp_dir().join(format!("tv-ballast-auto-release-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&base);

        // 1. Regular ballast file: untouched at None / InlineDepth, released at AllDepth.
        let ballast_file = base.join("emergency-ballast.bin");
        std::fs::write(&ballast_file, vec![0u8; 4096]).expect("seed ballast");
        let mut tracker = BallastReleaseTracker::new(ballast_file.clone());
        tracker.on_shed_level_async(ShedLevel::None).await;
        assert!(ballast_file.exists(), "must not release at ShedLevel::None");
        tracker.on_shed_level_async(ShedLevel::InlineDepth).await;
        assert!(
            ballast_file.exists(),
            "must not release at ShedLevel::InlineDepth"
        );
        tracker.on_shed_level_async(ShedLevel::AllDepth).await;
        assert!(
            !ballast_file.exists(),
            "must auto-release regular ballast file at ShedLevel::AllDepth"
        );
        assert!(
            tracker.released.load(std::sync::atomic::Ordering::Acquire),
            "released flag must flip to true"
        );

        // 2. Symlink at ballast path: refused without touching target or unlinking symlink.
        let victim = base.join("victim.bin");
        std::fs::write(&victim, b"keep-me").expect("seed victim");
        let link = base.join("symlink-ballast.bin");
        let _ = rustix::fs::unlink(&link);
        std::os::unix::fs::symlink(&victim, &link).expect("symlink");
        let mut link_tracker = BallastReleaseTracker::new(link.clone());
        link_tracker.on_shed_level_async(ShedLevel::AllDepth).await;
        assert!(
            link.symlink_metadata().is_ok(),
            "symlink ballast must be refused"
        );
        assert_eq!(std::fs::read(&victim).expect("victim intact"), b"keep-me");
        assert!(
            !link_tracker
                .released
                .load(std::sync::atomic::Ordering::Acquire)
        );
        let _ = rustix::fs::unlink(&link);
        let _ = rustix::fs::unlink(&victim);

        // 3. EACCES directory: graceful coded warning, zero crash, released stays false.
        let ro_dir = base.join("ro-dir");
        let _ = std::fs::create_dir_all(&ro_dir);
        let ro_ballast = ro_dir.join("emergency-ballast.bin");
        std::fs::write(&ro_ballast, vec![0u8; 64]).expect("seed ro ballast");
        let _ = std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o555));
        let mut ro_tracker = BallastReleaseTracker::new(ro_ballast.clone());
        ro_tracker.on_shed_level_async(ShedLevel::AllDepth).await;
        // Restore write bit for cleanup.
        let _ = std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o755));
        if rustix::process::getuid().is_root() {
            // Root bypasses DAC 0555; test still verifies no panic.
        } else {
            assert!(
                ro_ballast.exists(),
                "unprivileged EACCES leaves ballast intact without crashing"
            );
            assert!(
                !ro_tracker
                    .released
                    .load(std::sync::atomic::Ordering::Acquire)
            );
        }
        let _ = rustix::fs::unlink(&ro_ballast);
        let _ = rustix::fs::rmdir(&ro_dir);
        let _ = rustix::fs::rmdir(&base);
    }

    #[test]
    fn test_validate_and_resolve_ballast_path_rejects_unsafe_paths() {
        // Valid absolute path outside /opt/tickvault/data.
        assert_eq!(
            validate_ballast_path("/var/lib/tickvault/custom-ballast.bin"),
            Ok(PathBuf::from("/var/lib/tickvault/custom-ballast.bin"))
        );

        // Relative, parent traversal, missing leaf, and /opt/tickvault/data paths are rejected.
        for bad in [
            "",
            "   ",
            "relative/ballast.bin",
            "/var/lib/tickvault/../etc/passwd",
            "/",
            "/var/lib/tickvault/",
            "/var/lib/tickvault/.",
            "/opt/tickvault/data",
            "/opt/tickvault/data/ballast.bin",
            "/opt/tickvault/data/./sub/ballast.bin",
            "/opt/tickvault//data/questdb/ballast.bin",
        ] {
            assert!(
                validate_ballast_path(bad).is_err(),
                "expected invalid ballast path to be rejected: {bad:?}"
            );
        }

        // resolve_ballast_path falls back to default and invokes warning callback.
        let warned = std::cell::RefCell::new(Vec::<String>::new());
        let resolved =
            resolve_ballast_path(Some("/opt/tickvault/data/evil.bin"), &|raw, reason| {
                warned.borrow_mut().push(format!("{raw}:{reason}"))
            });
        assert_eq!(resolved, PathBuf::from(DEFAULT_DISK_BALLAST_PATH));
        assert_eq!(warned.borrow().len(), 1);

        // Empty / unset env silently returns default without warning.
        let warned_unset = std::cell::RefCell::new(Vec::<String>::new());
        assert_eq!(
            resolve_ballast_path(None, &|r, msg| warned_unset
                .borrow_mut()
                .push(format!("{r}:{msg}"))),
            PathBuf::from(DEFAULT_DISK_BALLAST_PATH)
        );
        assert!(warned_unset.borrow().is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_ballast_tracker_in_flight_guard_rearms_on_none_and_rejects_symlink_parent() {
        let temp_root =
            std::fs::canonicalize(std::env::temp_dir()).unwrap_or_else(|_| std::env::temp_dir());
        let base = temp_root.join(format!(
            "tv-ballast-rearm-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&base).expect("mkdir");

        // 1. Parent directory symlink must be refused by O_DIRECTORY | O_NOFOLLOW.
        let real_dir = base.join("real-parent");
        std::fs::create_dir_all(&real_dir).expect("mkdir real");
        let victim = real_dir.join("emergency-ballast.bin");
        std::fs::write(&victim, b"untouched").expect("seed victim");
        let sym_parent = base.join("sym-parent");
        std::os::unix::fs::symlink(&real_dir, &sym_parent).expect("symlink parent");
        assert!(matches!(
            release_ballast_file_anchored(&sym_parent.join("emergency-ballast.bin")),
            BallastReleaseOutcome::RefusedNonRegular
        ));
        assert_eq!(std::fs::read(&victim).expect("victim intact"), b"untouched");

        // 2. in_flight CAS guard blocks duplicate concurrent release attempts.
        let ballast = base.join("emergency-ballast.bin");
        std::fs::write(&ballast, vec![0u8; 4096]).expect("seed ballast");
        let mut tracker = BallastReleaseTracker::new(ballast.clone());
        let held = tracker.try_acquire_in_flight().expect("acquire in_flight");
        tracker.on_shed_level_async(ShedLevel::AllDepth).await;
        assert!(
            ballast.exists(),
            "while in_flight is true, on_shed_level_async must not run a concurrent unlink"
        );
        drop(held);

        // 3. Once in_flight clears, AllDepth releases ballast; recreating ballast
        //    and transitioning to ShedLevel::None resets `released` so a second
        //    AllDepth episode releases it again!
        tracker.on_shed_level_async(ShedLevel::AllDepth).await;
        assert!(!ballast.exists());
        assert!(tracker.released.load(std::sync::atomic::Ordering::Acquire));

        // Transition to None while file is still absent keeps `released = true`.
        tracker.on_shed_level_async(ShedLevel::None).await;
        assert!(tracker.released.load(std::sync::atomic::Ordering::Acquire));

        // Recreate ballast file and observe ShedLevel::None -> resets `released = false`.
        std::fs::write(&ballast, vec![0u8; 4096]).expect("recreate ballast");
        tracker.on_shed_level_async(ShedLevel::None).await;
        assert!(
            !tracker.released.load(std::sync::atomic::Ordering::Acquire),
            "ShedLevel::None with restored ballast file must re-arm tracker"
        );

        // Second AllDepth episode releases the restored ballast file.
        tracker.on_shed_level_async(ShedLevel::AllDepth).await;
        assert!(!ballast.exists());
        assert!(tracker.released.load(std::sync::atomic::Ordering::Acquire));

        let _ = rustix::fs::unlink(&sym_parent);
        let _ = rustix::fs::unlink(&victim);
        let _ = rustix::fs::rmdir(&real_dir);
        let _ = rustix::fs::rmdir(&base);
    }
}

#[cfg(test)]
mod self_measured_burn_tests {
    use super::*;

    #[test]
    fn the_loop_uses_the_all_signals_decision_and_maintains_an_anchor() {
        // The whole point of this change: the box measures its own burn rather
        // than waiting for an operator to type a number in. A refactor back to
        // the configured-only decision would silently restore the human in the
        // loop that `ingest_shed`'s founding directive forbids.
        let src = include_str!("disk_pressure_boot.rs");
        let marker = concat!("#[cfg(", "test)]");
        let production = src.split(marker).next().unwrap_or(src);

        assert!(
            production.contains("decide_shed_level_all_signals_tracked("),
            "the loop must consult the self-measured signal via tracked state, not only config"
        );
        assert!(
            production.contains("let mut burn_anchor: Option<(u64, u64)> = None;"),
            "the burn anchor is what makes the measurement possible"
        );
        assert!(
            production.contains("RE_ANCHOR_ON_GAIN_BYTES"),
            "free space GROWING means a different volume than the one anchored \
             — measuring against a stale anchor after a reclaim reports a burn \
             that already happened as if it were still ahead"
        );
        assert!(
            production.contains("tv_disk_seconds_to_full"),
            "the measurement must be visible, not only acted on"
        );
    }

    #[test]
    fn the_anchor_is_taken_only_from_a_reading_the_probe_actually_got() {
        // Same hazard as the percentage path: a blind probe reports no bytes,
        // and anchoring on a fabricated 0 would make every later poll compute
        // a colossal burn and shed everything.
        let src = include_str!("disk_pressure_boot.rs");
        let marker = concat!("#[cfg(", "test)]");
        let production = src.split(marker).next().unwrap_or(src);

        assert!(
            production.contains("if let Some(bytes) = free_bytes_seen {"),
            "the anchor must be taken inside a Some(bytes) binding"
        );
    }

    #[test]
    fn seconds_of_day_is_never_negative_even_on_a_pre_epoch_clock() {
        // `%` on a negative timestamp yields a negative seconds-of-day, which
        // reads as "before the window opened" — safe by luck rather than by
        // construction. `rem_euclid` makes it safe by construction.
        let src = include_str!("disk_pressure_boot.rs");
        let marker = concat!("#[cfg(", "test)]");
        let production = src.split(marker).next().unwrap_or(src);
        assert!(
            production.contains("rem_euclid(86_400)"),
            "seconds-of-day must use rem_euclid, not %"
        );

        // And the live value is in range on this machine's clock.
        let now = secs_of_day_ist();
        assert!(now < 86_400, "seconds-of-day out of range: {now}");
    }
}

#[cfg(test)]
mod probe_health_wiring_tests {
    use super::{
        DISK_PRESSURE_POLL_INTERVAL_SECS, PRESSURE_PROBE_FAILING_AFTER_SECS,
        PRESSURE_PROBE_FAILING_POLLS, PROJECTION_STOP_CEILING_SECS_IST,
    };

    /// 2026-09-02 (audit finding 10): the sustained-failure threshold is
    /// DERIVED from the poll cadence, not typed beside it, so a future change
    /// to the interval cannot silently change how long a blind probe stays
    /// unreported.
    #[test]
    fn the_failing_threshold_is_derived_from_the_poll_cadence() {
        assert_eq!(
            u64::from(PRESSURE_PROBE_FAILING_POLLS) * DISK_PRESSURE_POLL_INTERVAL_SECS,
            PRESSURE_PROBE_FAILING_AFTER_SECS,
            "polls × interval must equal the wall-clock threshold exactly"
        );
        assert!(
            PRESSURE_PROBE_FAILING_POLLS >= 2,
            "a single failed poll is a blip, never a sustained failure"
        );
    }

    /// The latch is fed on EVERY poll (both probe arms), pages once on the
    /// sustained edge with the existing STORAGE-GAP-05 filter and a `source`
    /// field, and logs the recovery. Source-scan, because the loop needs a
    /// disk and a tokio runtime to reach.
    #[test]
    fn the_probe_health_latch_is_wired_into_the_loop() {
        let src = include_str!("disk_pressure_boot.rs");
        let cutoff = src.find("#[cfg(test)]").unwrap_or(src.len());
        let prod = &src[..cutoff];
        assert!(
            prod.contains(
                "probe_health.observe(probe.used_pct.is_some(), PRESSURE_PROBE_FAILING_POLLS)"
            ),
            "the latch must be fed the probe verdict every poll"
        );
        assert!(
            prod.contains("ProbeHealthTransition::FailingSustained =>")
                && prod.contains("source = \"pressure_probe_failing\"")
                && prod.contains("StorageGap05DiskPressureUnrelievable.code_str()"),
            "the sustained edge must page on the existing STORAGE-GAP-05 filter with its source"
        );
        assert!(
            prod.contains("ProbeHealthTransition::Recovered =>"),
            "the recovery edge must be logged"
        );
    }

    /// PR AA step 4: the projection reaches the decision, the in-session
    /// gate and the episode marker, and the horizon is the drain hold's
    /// 07:30 IST cap and the 16:30 IST daily stop.
    #[test]
    fn test_projected_fill_is_wired_into_the_loop() {
        assert_eq!(PROJECTION_STOP_CEILING_SECS_IST, 7 * 3_600 + 30 * 60);
        let src = include_str!("disk_pressure_boot.rs");
        let cutoff = src.find("#[cfg(test)]").unwrap_or(src.len());
        let prod = &src[..cutoff];
        for needle in [
            "cfg.pressure_projected_fill_enabled",
            "published_hours_left(now_unix)",
            "tickvault_common::constants::SCHEDULED_DAILY_STOP_SESSION_SECS_IST",
            "PROJECTION_STOP_CEILING_SECS_IST",
            "let probe = probe.with_projected_short(projection_short);",
            "projected_session_limits(",
            "in_session_rerun_skippable(last_in_session_aside, window_key, depth_allowed)",
            // PR AA review: the depth-marks wait reads the depth-only flag.
            "let depth_gate_busy = depth_aside_holds_poll(\n                    last_aside_for_depth_only,",
            // PR AA review finding 3: the floor check and the held-poll cap.
            "deferred_depth_pass::floor_blocked_since_unix()",
            "depth_aside_skipped_polls = depth_aside_skipped_polls.saturating_add(1);",
            "depth_aside_skipped_polls = 0;",
            "last_aside_for_depth_only = last_stood_aside && aside_for_depth_only;",
            // 2026-12-25: a hold keeps the uploader that feeds the prune awake.
            "if hold_wakes_uploader(action, in_session, emergency) {\n                    crate::reclaim_signal::request_raw_upload();",
            // So does a skipped rerun after a pass that stood aside at 90%.
            "if raw_upload_wanted(in_session, emergency) {\n                        crate::reclaim_signal::request_raw_upload();\n                    }\n                    continue;",
        ] {
            assert!(prod.contains(needle), "missing in the loop: {needle}");
        }
        // The projection is attached before the decision reads the probe.
        let attach = prod
            .find("let probe = probe.with_projected_short(projection_short);")
            .expect("attached");
        let decide = prod
            .find("let action = decide_pressure_action(probe, &state, &cfg, now_secs);")
            .expect("decided");
        assert!(
            attach < decide,
            "the probe must carry the projection when decided"
        );
        // The episode marker runs after the decision and after the fold.
        assert_eq!(
            prod.matches("note_episode_level(&mut state, action, probe.used_pct, &cfg);")
                .count(),
            2
        );
        let fold = prod
            .find("fold_pressure_pass(&mut state, action, now_secs, pass);")
            .expect("folded");
        assert!(
            prod[fold..].contains("note_episode_level(&mut state, action, probe.used_pct, &cfg);"),
            "a just-opened episode is marked after the fold"
        );
    }

    #[test]
    fn test_validate_ballast_path_open_ballast_parent_dir_and_release_ballast_file_anchored() {
        #[cfg(unix)]
        use crate::disk_pressure_boot::open_ballast_parent_dir;
        use crate::disk_pressure_boot::{
            BallastReleaseOutcome, release_ballast_file_anchored, validate_ballast_path,
        };

        assert!(validate_ballast_path("/var/lib/tickvault/ballast.bin").is_ok());
        assert!(validate_ballast_path("relative.bin").is_err());
        assert!(validate_ballast_path("/var/lib/../etc/passwd").is_err());
        assert!(validate_ballast_path("/opt/tickvault/data/ballast.bin").is_err());

        let temp_root =
            std::fs::canonicalize(std::env::temp_dir()).unwrap_or_else(|_| std::env::temp_dir());
        let tmp = temp_root.join(format!(
            "tv_ballast_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&tmp).expect("create tempdir");
        let file_path = tmp.join("ballast.bin");
        std::fs::write(&file_path, b"x").expect("write ballast");

        #[cfg(unix)]
        {
            let (_dirfd, leaf) = open_ballast_parent_dir(&file_path).expect("open parent dirfd");
            assert_eq!(leaf, "ballast.bin");
            assert!(
                matches!(
                    release_ballast_file_anchored(&tmp.join("..").join("ballast.bin")),
                    BallastReleaseOutcome::RefusedNonRegular
                ),
                "InvalidInput from open_ballast_parent_dir must map to RefusedNonRegular"
            );
        }

        assert!(matches!(
            release_ballast_file_anchored(&file_path),
            BallastReleaseOutcome::Released
        ));
        assert!(matches!(
            release_ballast_file_anchored(&file_path),
            BallastReleaseOutcome::AlreadyAbsent
        ));
        #[cfg(unix)]
        let _ = rustix::fs::rmdir(&tmp);
    }

    #[test]
    fn test_wave58_projection_daily_stop_scales_with_mcx_flag() {
        use crate::disk_pressure_boot::projection_daily_stop_secs_ist_for;
        use tickvault_common::constants::{
            IST_UTC_OFFSET_SECONDS, SCHEDULED_DAILY_STOP_NSE_SECS_IST,
            SCHEDULED_DAILY_STOP_SESSION_SECS_IST,
        };
        use tickvault_storage::disk_pressure::{hours_to_stop, projected_short};

        assert_eq!(
            projection_daily_stop_secs_ist_for(false),
            SCHEDULED_DAILY_STOP_NSE_SECS_IST
        );
        assert_eq!(
            projection_daily_stop_secs_ist_for(true),
            SCHEDULED_DAILY_STOP_SESSION_SECS_IST
        );

        // At 12:00 IST on a regular NSE session day (today_gate ends at 15:45 IST):
        // - Under Quote 73 (MCX off -> 16:30 IST stop), only 4.5h remain, so a
        //   6.0h fill projection is NOT short (avoids +8h 5m false InSessionProjected trigger).
        // - Under MCX on (00:35 D+1 stop), 12.58h remain, so 6.0h IS short.
        let midday_ist = chrono::NaiveDate::from_ymd_opt(2026, 12, 30)
            .expect("date")
            .and_hms_opt(12, 0, 0)
            .expect("time")
            .and_utc()
            .timestamp()
            - i64::from(IST_UTC_OFFSET_SECONDS);
        let nse_gate = Some((8 * 3_600 + 45 * 60, 15 * 3_600 + 45 * 60));

        let nse_hours = hours_to_stop(
            midday_ist,
            nse_gate,
            projection_daily_stop_secs_ist_for(false),
            PROJECTION_STOP_CEILING_SECS_IST,
        );
        let mcx_hours = hours_to_stop(
            midday_ist,
            nse_gate,
            projection_daily_stop_secs_ist_for(true),
            PROJECTION_STOP_CEILING_SECS_IST,
        );
        assert!((nse_hours - 4.5).abs() < 1e-6, "nse_hours={nse_hours}");
        assert!(
            (mcx_hours - (12.0 + 35.0 / 60.0)).abs() < 1e-6,
            "mcx_hours={mcx_hours}"
        );
        assert!(!projected_short(Some(6.0), nse_hours));
        assert!(projected_short(Some(6.0), mcx_hours));
    }
}
