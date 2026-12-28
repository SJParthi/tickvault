//! Wave 49 regression tests:
//! - P0 Winter cross-midnight candle overwrite prevention (`trading_session_day_number_at`
//!   defers rollover across `2026-12-31 23:58:55 -> 2027-01-01 00:02:30` and rolls at `07:30 IST`)
//! - P1 Option-chain winter `23:59` minute preservation (`session_day_ist` keeps Day D at
//!   `00:00:00.100` & `00:00:02` and rolls at `07:30 IST`) + `greeks::spot_had_stopped(i64::MAX)`
//! - P1 MCX evening WAL catch-up blackout cut from `300s -> 20s` (`wal_catchup_budget_secs`,
//!   `replay_gate_wait_secs`, `wal_replay_pace_until`)
//! - P1 `withheld_bars` widened past `15:51 IST` through Choice B MCX evening close
//! - P1 `SCHED_FIFO` `OnceLock`-cached hot-path metric publishers

use std::time::{Duration, Instant};

use chrono::NaiveDate;
use tickvault_app::dhan_feed_stack::live_fill_tap::{LiveFillTap, live_fill_tap_ring};
use tickvault_app::dhan_feed_stack::{
    WAL_CATCHUP_BUDGET_SECS, WAL_CATCHUP_IN_SESSION_BUDGET_SECS, replay_gate_wait_secs,
    replay_gate_wait_secs_on, trading_session_day_number_at, wal_catchup_budget_secs,
    wal_catchup_budget_secs_on, wal_replay_pace_until, wal_replay_pace_until_on,
    withheld_bars_day_total_after_secs_on,
};
use tickvault_app::option_chain::greeks::{spot_had_stopped, spot_had_stopped_for_segment};
use tickvault_app::option_chain::session_day_ist;
use tickvault_app::spot_price_store::{RecordOutcome, SpotPriceStore};
use tickvault_common::constants::{
    EXCHANGE_SEGMENT_MCX_COMM, EXCHANGE_SEGMENT_NSE_FNO, IST_UTC_OFFSET_SECONDS_I64,
    MUHURAT_PERSIST_END_SECS_OF_DAY_IST,
};
use tickvault_common::types::ExchangeSegment;

fn ist_epoch_secs(y: i32, m: u32, d: u32, hh: u32, mm: u32, ss: u32) -> i64 {
    NaiveDate::from_ymd_opt(y, m, d)
        .expect("valid date")
        .and_hms_opt(hh, mm, ss)
        .expect("valid hms")
        .and_utc()
        .timestamp()
}

fn unix_secs_from_ist(y: i32, m: u32, d: u32, hh: u32, mm: u32, ss: u32) -> i64 {
    ist_epoch_secs(y, m, d, hh, mm, ss) - IST_UTC_OFFSET_SECONDS_I64
}

fn hm(h: u64, m: u64) -> u64 {
    h * 3_600 + m * 60
}

#[test]
fn test_trading_session_day_number_at_defers_winter_midnight_and_rolls_at_0730() {
    let day_d = trading_session_day_number_at(unix_secs_from_ist(2026, 12, 31, 8, 30, 0));

    // Late winter MCX trade & cross-midnight grace window MUST stay on Day D.
    for (y, m, d, hh, mm, ss, label) in [
        (2026, 12, 31, 23, 55, 0, "winter MCX close"),
        (2026, 12, 31, 23, 58, 55, "late winter MCX trade"),
        (2026, 12, 31, 23, 59, 59, "last second of Day D"),
        (2027, 1, 1, 0, 0, 0, "exact year-end IST midnight"),
        (2027, 1, 1, 0, 0, 1, "00:00:01 D+1"),
        (
            2027,
            1,
            1,
            0,
            2,
            30,
            "00:02:30 D+1 winter MCX midnight grace",
        ),
        (
            2027,
            1,
            1,
            0,
            2,
            59,
            "last second of winter MCX midnight grace",
        ),
        (2027, 1, 1, 0, 35, 0, "Choice B scheduled daily stop"),
        (2027, 1, 1, 7, 29, 59, "one second before 07:30 rollover"),
    ] {
        assert_eq!(
            trading_session_day_number_at(unix_secs_from_ist(y, m, d, hh, mm, ss)),
            day_d,
            "{label} must stay on session day D (no midnight roll_trading_day wipe)"
        );
    }

    // RT-3 P2-1: A SpotPriceStore constructed on Choice B session day at
    // 00:01:00 D+1 accepts a late winter MCX 23:58:55 D tick, whereas a
    // calendar-midnight D+1 store rejects it as StaleTradingDay.
    let restart_day = trading_session_day_number_at(unix_secs_from_ist(2027, 1, 1, 0, 1, 0));
    let late_mcx_ltt = u32::try_from(ist_epoch_secs(2026, 12, 31, 23, 58, 55)).expect("ltt fits");
    let choice_b_store = SpotPriceStore::for_trading_day(restart_day);
    assert_eq!(
        choice_b_store.record(51_001, ExchangeSegment::McxComm, 6_050.0, late_mcx_ltt, 0),
        RecordOutcome::Stored
    );
    let calendar_midnight_store = SpotPriceStore::for_trading_day(day_d + 1);
    assert_eq!(
        calendar_midnight_store.record(51_001, ExchangeSegment::McxComm, 6_050.0, late_mcx_ltt, 0),
        RecordOutcome::StaleTradingDay
    );

    // At 07:30:00 IST on 2027-01-01 (well before 08:30/09:00 open), rolls cleanly to D+1.
    assert_eq!(
        trading_session_day_number_at(unix_secs_from_ist(2027, 1, 1, 7, 30, 0)),
        day_d + 1,
        "07:30:00 D+1 must roll cleanly to Day D+1"
    );
    assert_eq!(
        trading_session_day_number_at(unix_secs_from_ist(2027, 1, 1, 8, 30, 0)),
        day_d + 1,
        "08:30:00 D+1 belongs to Day D+1"
    );
}

#[test]
fn test_session_day_ist_preserves_winter_2359_at_000002_and_rolls_at_0730() {
    let day_d = session_day_ist(ist_epoch_secs(2026, 12, 31, 9, 0, 0));

    // At 00:00:00 and 00:00:02 D+1 (when minute 23:59 of Day D is pictured),
    // session_day_ist MUST remain Day D so carry/facts/mcx/keeper are not wiped.
    for (y, m, d, hh, mm, ss, label) in [
        (2026, 12, 31, 23, 59, 0, "minute 23:59 start"),
        (2026, 12, 31, 23, 59, 59, "minute 23:59 end"),
        (2027, 1, 1, 0, 0, 0, "00:00:00.100 D+1 pass"),
        (2027, 1, 1, 0, 0, 2, "00:00:02 D+1 minute 23:59 picture"),
        (2027, 1, 1, 0, 35, 0, "00:35 D+1 stop"),
        (2027, 1, 1, 7, 29, 59, "07:29:59 D+1"),
    ] {
        assert_eq!(
            session_day_ist(ist_epoch_secs(y, m, d, hh, mm, ss)),
            day_d,
            "{label} must remain Day D"
        );
    }

    assert_eq!(
        session_day_ist(ist_epoch_secs(2027, 1, 1, 7, 30, 0)),
        day_d + 1,
        "07:30:00 D+1 must roll option_chain to Day D+1"
    );
}

#[test]
fn test_spot_had_stopped_never_panics_at_i64_extremes() {
    assert!(spot_had_stopped(i64::MAX, 0));
    assert!(!spot_had_stopped(i64::MAX, i64::MAX));
    assert!(spot_had_stopped(i64::MAX - 1, 0));
    assert!(!spot_had_stopped(i64::MIN, i64::MIN));
    assert!(!spot_had_stopped(0, 0));

    assert!(spot_had_stopped_for_segment(
        EXCHANGE_SEGMENT_NSE_FNO,
        i64::MAX,
        0
    ));
    assert!(!spot_had_stopped_for_segment(
        EXCHANGE_SEGMENT_NSE_FNO,
        i64::MAX,
        i64::MAX
    ));
    assert!(spot_had_stopped_for_segment(
        EXCHANGE_SEGMENT_MCX_COMM,
        i64::MAX,
        0
    ));
    assert!(!spot_had_stopped_for_segment(
        EXCHANGE_SEGMENT_MCX_COMM,
        i64::MIN,
        i64::MIN
    ));
}

#[test]
fn test_wal_catchup_budget_secs_on_mcx_evening_and_holidays() {
    let summer = NaiveDate::from_ymd_opt(2026, 7, 15).expect("summer");
    let winter = NaiveDate::from_ymd_opt(2026, 12, 31).expect("winter");
    let muhurat = NaiveDate::from_ymd_opt(2026, 11, 8).expect("muhurat");

    // Wall-clock wrapper at 15:53 and 21:00 IST MUST take the 20s in-session budget.
    assert_eq!(
        wal_catchup_budget_secs(hm(15, 53)),
        WAL_CATCHUP_IN_SESSION_BUDGET_SECS
    );
    assert_eq!(
        wal_catchup_budget_secs(hm(21, 0)),
        WAL_CATCHUP_IN_SESSION_BUDGET_SECS
    );

    // Summer regular day: 20s through 23:33:59, 300s at 23:34:00.
    assert_eq!(
        wal_catchup_budget_secs_on(hm(15, 53), summer, true, false),
        WAL_CATCHUP_IN_SESSION_BUDGET_SECS
    );
    assert_eq!(
        wal_catchup_budget_secs_on(hm(21, 0), summer, true, false),
        WAL_CATCHUP_IN_SESSION_BUDGET_SECS
    );
    assert_eq!(
        wal_catchup_budget_secs_on(hm(23, 34) - 1, summer, true, false),
        WAL_CATCHUP_IN_SESSION_BUDGET_SECS
    );
    assert_eq!(
        wal_catchup_budget_secs_on(hm(23, 34), summer, true, false),
        WAL_CATCHUP_BUDGET_SECS
    );

    // Winter regular day: 20s through 23:58:59 (including 23:34!), 300s at 23:59:00.
    assert_eq!(
        wal_catchup_budget_secs_on(hm(23, 34), winter, true, false),
        WAL_CATCHUP_IN_SESSION_BUDGET_SECS
    );
    assert_eq!(
        wal_catchup_budget_secs_on(hm(23, 59) - 1, winter, true, false),
        WAL_CATCHUP_IN_SESSION_BUDGET_SECS
    );
    assert_eq!(
        wal_catchup_budget_secs_on(hm(23, 59), winter, true, false),
        WAL_CATCHUP_BUDGET_SECS
    );

    // Holiday / weekend (`session_day = false`): full 300s budget in daytime & evening.
    assert_eq!(
        wal_catchup_budget_secs_on(hm(15, 53), winter, false, false),
        WAL_CATCHUP_BUDGET_SECS
    );
    assert_eq!(
        wal_catchup_budget_secs_on(hm(21, 0), winter, false, false),
        WAL_CATCHUP_BUDGET_SECS
    );

    // Non-trading Muhurat day (`session_day = false, muhurat_day = true`):
    // 20s inside 18:00..19:30, 300s before/after.
    assert_eq!(
        wal_catchup_budget_secs_on(hm(17, 50), muhurat, false, true),
        WAL_CATCHUP_BUDGET_SECS
    );
    assert_eq!(
        wal_catchup_budget_secs_on(hm(18, 30), muhurat, false, true),
        WAL_CATCHUP_IN_SESSION_BUDGET_SECS
    );
    assert_eq!(
        wal_catchup_budget_secs_on(hm(19, 30), muhurat, false, true),
        WAL_CATCHUP_BUDGET_SECS
    );

    // Dual-session weekday Muhurat (`session_day = true, muhurat_day = true`):
    // MCX evening stays protected at 20s through `mcx_persist_end(date)`.
    assert_eq!(
        wal_catchup_budget_secs_on(hm(15, 53), summer, true, true),
        WAL_CATCHUP_IN_SESSION_BUDGET_SECS
    );
    assert_eq!(
        wal_catchup_budget_secs_on(hm(21, 0), winter, true, true),
        WAL_CATCHUP_IN_SESSION_BUDGET_SECS
    );
}

#[test]
fn test_replay_gate_wait_secs_on_and_replay_gate_wait_secs_mcx_evening_zero_blackout() {
    let summer = NaiveDate::from_ymd_opt(2026, 7, 15).expect("summer");
    let winter = NaiveDate::from_ymd_opt(2026, 12, 31).expect("winter");
    let muhurat = NaiveDate::from_ymd_opt(2026, 11, 8).expect("muhurat");

    // Wall-clock wrapper at 15:53 and 21:00 IST MUST NOT block for 300s.
    assert_eq!(replay_gate_wait_secs(hm(15, 53)), 0);
    assert_eq!(replay_gate_wait_secs(hm(21, 0)), 0);

    // Regular trading days (summer & winter).
    assert_eq!(replay_gate_wait_secs_on(hm(15, 53), summer, true, false), 0);
    assert_eq!(replay_gate_wait_secs_on(hm(21, 0), summer, true, false), 0);
    assert_eq!(
        replay_gate_wait_secs_on(hm(23, 34), summer, true, false),
        WAL_CATCHUP_BUDGET_SECS
    );
    assert_eq!(replay_gate_wait_secs_on(hm(23, 34), winter, true, false), 0);
    assert_eq!(
        replay_gate_wait_secs_on(hm(23, 59), winter, true, false),
        WAL_CATCHUP_BUDGET_SECS
    );

    // Dual-session weekday Muhurat keeps 0s gate wait through MCX evening.
    assert_eq!(replay_gate_wait_secs_on(hm(15, 53), summer, true, true), 0);
    assert_eq!(replay_gate_wait_secs_on(hm(21, 0), winter, true, true), 0);

    // Holiday / weekend keeps full 300s wait.
    assert_eq!(
        replay_gate_wait_secs_on(hm(21, 0), winter, false, false),
        WAL_CATCHUP_BUDGET_SECS
    );

    // Muhurat day preserves 17:57 cutoff, 18:00..19:30 zero wait, and 19:30+ 300s wait.
    assert_eq!(
        replay_gate_wait_secs_on(hm(17, 56), muhurat, false, true),
        60
    );
    assert_eq!(
        replay_gate_wait_secs_on(hm(17, 57), muhurat, false, true),
        0
    );
    assert_eq!(replay_gate_wait_secs_on(hm(18, 5), muhurat, false, true), 0);
    assert_eq!(
        replay_gate_wait_secs_on(hm(19, 30), muhurat, false, true),
        WAL_CATCHUP_BUDGET_SECS
    );
}

#[test]
fn test_wal_replay_pace_until_on_mcx_evening_unpaced_and_holiday_paced() {
    let now = Instant::now();
    let summer = NaiveDate::from_ymd_opt(2026, 7, 15).expect("summer");
    let winter = NaiveDate::from_ymd_opt(2026, 12, 31).expect("winter");
    let muhurat = NaiveDate::from_ymd_opt(2026, 11, 8).expect("muhurat");

    // Wall-clock wrapper: 15:53 and 21:00 IST are unpaced (`None`).
    assert_eq!(wal_replay_pace_until(hm(15, 53), now), None);
    assert_eq!(wal_replay_pace_until(hm(21, 0), now), None);

    // Summer & winter regular trading days.
    assert_eq!(
        wal_replay_pace_until_on(hm(15, 53), now, summer, true, None),
        None
    );
    assert_eq!(
        wal_replay_pace_until_on(hm(21, 0), now, summer, true, None),
        None
    );
    assert_eq!(
        wal_replay_pace_until_on(hm(23, 34), now, summer, true, None),
        Some(now + Duration::from_secs(WAL_CATCHUP_BUDGET_SECS))
    );
    assert_eq!(
        wal_replay_pace_until_on(hm(23, 34), now, winter, true, None),
        None
    );
    assert_eq!(
        wal_replay_pace_until_on(hm(23, 59), now, winter, true, None),
        Some(now + Duration::from_secs(WAL_CATCHUP_BUDGET_SECS))
    );

    // Holiday / weekend: paced full 300s even at 15:53 & 21:00.
    assert_eq!(
        wal_replay_pace_until_on(hm(15, 53), now, winter, false, None),
        Some(now + Duration::from_secs(WAL_CATCHUP_BUDGET_SECS))
    );
    assert_eq!(
        wal_replay_pace_until_on(hm(21, 0), now, winter, false, None),
        Some(now + Duration::from_secs(WAL_CATCHUP_BUDGET_SECS))
    );

    // Muhurat evening session.
    let evening_muhurat = Some((18 * 3_600, 19 * 3_600 + 30 * 60));
    assert_eq!(
        wal_replay_pace_until_on(hm(17, 55), now, muhurat, false, evening_muhurat),
        Some(now + Duration::from_secs(180))
    );
    assert_eq!(
        wal_replay_pace_until_on(hm(18, 20), now, muhurat, false, evening_muhurat),
        None
    );
    assert_eq!(
        wal_replay_pace_until_on(hm(19, 30), now, muhurat, false, evening_muhurat),
        Some(now + Duration::from_secs(WAL_CATCHUP_BUDGET_SECS))
    );
}

#[test]
fn test_withheld_bars_day_total_after_secs_on_stays_open_through_mcx_evening() {
    let summer = NaiveDate::from_ymd_opt(2026, 7, 15).expect("summer");
    let winter = NaiveDate::from_ymd_opt(2026, 12, 31).expect("winter");
    let muhurat = NaiveDate::from_ymd_opt(2026, 11, 8).expect("muhurat");

    let summer_cutoff = withheld_bars_day_total_after_secs_on(summer, true, None, false, None);
    let winter_cutoff = withheld_bars_day_total_after_secs_on(winter, true, None, false, None);
    assert_eq!(summer_cutoff, 23 * 3_600 + 40 * 60); // 23:40:00 IST
    assert_eq!(winter_cutoff, 86_400 + 5 * 60); // 00:05:00 D+1 session-extended
    assert!(summer_cutoff > 21 * 3_600);
    assert!(winter_cutoff > 86_400 + 150); // past 00:02:30 D+1 winter midnight grace

    // Dual-session weekday Muhurat (`is_trading_day = true`) stays open through MCX close.
    assert_eq!(
        withheld_bars_day_total_after_secs_on(
            winter,
            true,
            Some((18 * 3_600, 19 * 3_600 + 30 * 60)),
            true,
            None
        ),
        winter_cutoff
    );

    // Non-trading Muhurat (evening, afternoon, unpublished fallback) & own-session special day.
    assert_eq!(
        withheld_bars_day_total_after_secs_on(
            muhurat,
            false,
            Some((18 * 3_600, 19 * 3_600 + 30 * 60)),
            true,
            None
        ),
        19 * 3_600 + 36 * 60
    );
    assert_eq!(
        withheld_bars_day_total_after_secs_on(
            muhurat,
            false,
            Some((14 * 3_600 + 5 * 60, 15 * 3_600 + 40 * 60)),
            true,
            None
        ),
        15 * 3_600 + 46 * 60
    );
    assert_eq!(
        withheld_bars_day_total_after_secs_on(muhurat, false, None, true, None),
        MUHURAT_PERSIST_END_SECS_OF_DAY_IST + 360
    );
    assert_eq!(
        withheld_bars_day_total_after_secs_on(
            muhurat,
            true,
            Some((18 * 3_600, 19 * 3_600 + 30 * 60)),
            true,
            Some(12 * 3_600 + 30 * 60)
        ),
        12 * 3_600 + 36 * 60
    );
}

#[test]
fn test_cached_hotpath_metrics_publish_without_panic_across_repeated_calls() {
    // Exercise OnceLock handle init + cached hot-path reuse in library (non-#[cfg(test)]) build.
    for _ in 0..4 {
        tickvault_core::websocket::pool_supervisor::publish_frame_gap_peaks();
    }

    let day = 20_800_i64;
    let store = SpotPriceStore::for_trading_day(day);
    let ts = u32::try_from(day * 86_400 + 36_000).expect("ts fits u32");
    let _ = store.record(13, ExchangeSegment::IdxI, 24_000.0, ts, 0);
    for _ in 0..4 {
        store.publish_metrics();
    }

    let (tx, _rx) = live_fill_tap_ring(2);
    let mut tap = LiveFillTap::new(tx);
    for _ in 0..4 {
        tap.publish_dropped();
    }
}
