//! Wave-44 Lane W44-2 chaos & property regression suite covering:
//! - C2: `WalLagTracker::is_suspicious_empty` preserving `watermark_hold` (unit + `proptest!`)
//! - C1: Caller-controlled `append_framed_records_synced(sync=false/true)` roundtrip & invariants
//! - C3: 5-point `.dspl` depth replay parity (symlink skipping, `O_NOFOLLOW`, `hold_began`/`suspect`,
//!   shrink handling, `set_aside` quarantine rollback/sync)
//! - H2: `sliced_export` RAII `TempFileGuard` + `O_NOFOLLOW|O_EXCL` & `quarantine_copy` `O_NOFOLLOW`
//! - H3: `tick_spill_replay` multi-side-file ENOSPC rollback + `empty_drained_closed_file` fd-len check
//! - H5: Muhurat/holiday calendar parity (`depth_replay_held_on`, `upload_window_open_on`,
//!   `replay_quiesce_wait_on`) unit + `proptest!`
//! - M1 & M2: Lock-free `cas_dlq` / `wal_replay_settle`, hardened `raw_frame_upload` markers,
//!   `wal_unapplied_ranges` / `wal_clock_step` `O_NOFOLLOW`, `seal_spill`/`seal_writer_task`
//!   `NOREPLACE` renames
//! - PR39: All 6 low-rate audit ILP writers pin `protocol_version=1;retry_timeout=0;request_timeout=5000;`

use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::{Datelike, NaiveDate};
use proptest::prelude::*;
use tickvault_common::config::{MuhuratTradingEntry, NseHolidayEntry, TradingConfig};
use tickvault_common::constants::{
    IST_UTC_OFFSET_SECONDS_I64, MARKET_DEPTH_LEVELS, MUHURAT_PERSIST_END_SECS_OF_DAY_IST,
    MUHURAT_PERSIST_START_SECS_OF_DAY_IST, TICK_PERSIST_END_SECS_OF_DAY_IST,
    TICK_PERSIST_START_SECS_OF_DAY_IST,
};
use tickvault_common::tick_types::MarketDepthLevel;
use tickvault_common::trading_calendar::TradingCalendar;

use tickvault_storage::archive_quiesce::{
    WRITER_QUIESCE_WAIT, replay_quiesce_wait_at_unix, replay_quiesce_wait_on,
};
use tickvault_storage::cas_dlq::{
    CAS_DLQ_SUBDIR, cas_dlq_path_for_date, pending_cas_dlq_files, rescue_cas_stock_to_dlq,
};
use tickvault_storage::cas_persistence::CasStockRow;
use tickvault_storage::depth_spill_frame::{
    FRAME_HEADER_BYTES, ILP_VERSION_1, ILP_VERSION_2, RecordAt, append_framed_records,
    append_framed_records_synced, list_framed_spill_files, read_record_at, replay_framed_spill_dir,
};
use tickvault_storage::raw_frame_upload::{
    UploadMarker, marker_matches, read_sibling_marker, upload_window_open, upload_window_open_on,
};
use tickvault_storage::tick_spill_replay::{
    DEPTH_REPLAY_HOLD_END_SECS_OF_DAY_IST, DEPTH_REPLAY_HOLD_START_SECS_OF_DAY_IST,
    DEPTH_REPLAY_MUHURAT_LEAD_SECS, SpillSinkView, depth_replay_held_at_unix, depth_replay_held_on,
    replay_spill_dir,
};
use tickvault_storage::wal_applied_watermark::AppliedWatermark;
use tickvault_storage::wal_replay_settle::{SettleBatchStart, SettleState, SettleVerdict};
use tickvault_storage::wal_suspension_watcher::{
    WAL_APPLY_LAG_GROWING_POLLS, WAL_APPLY_LAG_MIN_TXN, WalLagTracker, WalTableRow,
};
use tickvault_storage::wal_unapplied_ranges::{UNAPPLIED_RANGES_FILE, UnappliedRangesFile};

static NEXT_DIR_ID: AtomicUsize = AtomicUsize::new(1);

fn unique_temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = NEXT_DIR_ID.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "tv-wave44-{tag}-{}-{nanos}-{seq}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn make_row(name: &str, writer_txn: i64, sequencer_txn: i64) -> WalTableRow {
    WalTableRow {
        name: name.to_owned(),
        suspended: false,
        writer_txn: Some(writer_txn),
        sequencer_txn: Some(sequencer_txn),
        error_tag: None,
        error_message: None,
    }
}

fn make_wave44_calendar() -> TradingCalendar {
    let cfg = TradingConfig {
        market_open_time: "09:00:00".to_owned(),
        market_close_time: "15:30:00".to_owned(),
        order_cutoff_time: "15:29:00".to_owned(),
        data_collection_start: "09:00:00".to_owned(),
        data_collection_end: "16:00:00".to_owned(),
        timezone: "Asia/Kolkata".to_owned(),
        max_orders_per_second: 10,
        nse_holidays: vec![NseHolidayEntry {
            date: "2026-10-02".to_owned(),
            name: "Gandhi Jayanti".to_owned(),
        }],
        muhurat_trading_dates: vec![
            // Shortened weekday Muhurat (`own_session_secs` replaces regular hours).
            MuhuratTradingEntry {
                date: "2026-10-21".to_owned(),
                name: "Shortened Weekday Special".to_owned(),
                session_start_ist: "13:45".to_owned(),
                session_end_ist: "14:45".to_owned(),
            },
            // Weekend published Muhurat (Sunday).
            MuhuratTradingEntry {
                date: "2026-11-08".to_owned(),
                name: "Diwali Muhurat Published".to_owned(),
                session_start_ist: "18:00".to_owned(),
                session_end_ist: "19:15".to_owned(),
            },
            // Weekday regular trading + published evening Muhurat (Monday).
            MuhuratTradingEntry {
                date: "2026-11-09".to_owned(),
                name: "Weekday Evening Muhurat".to_owned(),
                session_start_ist: "18:15".to_owned(),
                session_end_ist: "19:15".to_owned(),
            },
            // Weekend unpublished Muhurat (Sunday).
            MuhuratTradingEntry {
                date: "2026-11-15".to_owned(),
                name: "Diwali Muhurat Unpublished".to_owned(),
                session_start_ist: String::new(),
                session_end_ist: String::new(),
            },
        ],
        nse_mock_trading_dates: Vec::new(),
    };
    TradingCalendar::from_config(&cfg).expect("calendar builds")
}

fn utc_secs_for_ist(date: NaiveDate, secs_of_day_ist: u32) -> i64 {
    let midnight_utc = date
        .and_hms_opt(0, 0, 0)
        .expect("valid midnight")
        .and_utc()
        .timestamp();
    midnight_utc - IST_UTC_OFFSET_SECONDS_I64 + i64::from(secs_of_day_ist)
}

// ============================================================================
// C2: WalLagTracker::is_suspicious_empty preserves watermark_hold
// ============================================================================

#[test]
fn test_wave44_c2_is_suspicious_empty_preserves_watermark_hold_after_reported_clears() {
    let mut tracker = WalLagTracker::new();
    // Grow lag past WAL_APPLY_LAG_MIN_TXN for WAL_APPLY_LAG_GROWING_POLLS to arm both
    // `reported` and `watermark_hold`.
    let mut lag = WAL_APPLY_LAG_MIN_TXN;
    for i in 0..=WAL_APPLY_LAG_GROWING_POLLS {
        lag += 500 + i64::from(i) * 100;
        let _ = tracker.observe_with_completeness(&[make_row("ticks", 100, 100 + lag)], true);
    }
    assert_eq!(tracker.reported_count(), 1);
    assert_eq!(tracker.untrusted_count(), 1);
    assert!(tracker.is_suspicious_empty(&[]));

    // Staircase drain: (fall, flat, fall) clears `reported` (2 non-rising falls)
    // while `strict_falls` resets on the flat poll so `watermark_hold` stays true!
    lag -= 100;
    let _ = tracker.observe_with_completeness(&[make_row("ticks", 200, 200 + lag)], true);
    let _ = tracker.observe_with_completeness(&[make_row("ticks", 200, 200 + lag)], true);
    lag -= 100;
    let _ = tracker.observe_with_completeness(&[make_row("ticks", 200, 200 + lag)], true);
    assert_eq!(
        tracker.reported_count(),
        0,
        "staircase drain clears reported after 2 falls"
    );
    assert_eq!(
        tracker.untrusted_count(),
        1,
        "watermark_hold MUST still be set after non-consecutive falls"
    );
    // CRITICAL C2 INVARIANT: an empty 2xx poll while `reported == 0` and
    // `untrusted_count == 1` MUST STILL be flagged as suspicious empty!
    assert!(
        tracker.is_suspicious_empty(&[]),
        "C2: empty poll while watermark_hold is active must be suspicious so hold is not evicted"
    );
    assert!(
        !tracker.is_suspicious_empty(&[make_row("ticks", 200, 200 + lag)]),
        "non-empty poll is never suspicious empty"
    );

    // Once lag truly drains below floor, both reported and untrusted_count clear.
    let _ = tracker.observe_with_completeness(&[make_row("ticks", 5000, 5000)], true);
    assert_eq!(tracker.untrusted_count(), 0);
    assert!(!tracker.is_suspicious_empty(&[]));
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn proptest_wave44_c2_is_suspicious_empty_iff_untrusted_nonzero(
        lags in proptest::collection::vec(0i64..20_000i64, 1..25)
    ) {
        let mut tracker = WalLagTracker::new();
        for (idx, lag) in lags.into_iter().enumerate() {
            let writer = 1000 + (idx as i64) * 10;
            let row = make_row("ticks", writer, writer + lag);
            let _ = tracker.observe_with_completeness(std::slice::from_ref(&row), true);
            // Invariant: empty rows is suspicious iff untrusted_count() > 0.
            prop_assert_eq!(
                tracker.is_suspicious_empty(&[]),
                tracker.untrusted_count() > 0
            );
            // Non-empty rows is NEVER suspicious empty.
            prop_assert!(!tracker.is_suspicious_empty(&[row]));
        }
    }
}

// ============================================================================
// C1 & C3: append_framed_records_synced + symlink/non-regular safety
// ============================================================================

#[test]
fn test_wave44_c1_append_framed_records_synced_both_modes_roundtrip() {
    let dir = unique_temp_dir("c1-synced");
    let path = dir.join("depth-dhan-1.dspl");
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .expect("open dspl");
    let p1 = b"market_depth,sec=1 bid=100.0 1\n";
    let p2 = b"market_depth,sec=2 bid=200.0 2\n";
    let len1 = (FRAME_HEADER_BYTES + p1.len()) as u64;
    let len2 = (FRAME_HEADER_BYTES + p2.len()) as u64;
    let len3 = (FRAME_HEADER_BYTES + p1.len()) as u64;
    assert_eq!(
        append_framed_records_synced(&mut file, p1, ILP_VERSION_1, false).expect("unsynced"),
        len1
    );
    assert_eq!(
        append_framed_records_synced(&mut file, p2, ILP_VERSION_2, true).expect("synced"),
        len2
    );
    assert_eq!(
        append_framed_records(&mut file, p1, ILP_VERSION_1).expect("default synced"),
        1
    );
    drop(file);
    let file_len = fs::metadata(&path).expect("meta").len();
    assert_eq!(file_len, len1 + len2 + len3);
    let reader = File::open(&path).expect("reopen");
    let mut buf = Vec::new();
    match read_record_at(&reader, 0, file_len, &mut buf).expect("rec 1") {
        RecordAt::Whole { version, next } => {
            assert_eq!(version, ILP_VERSION_1);
            assert_eq!(buf, p1);
            assert_eq!(next, len1);
        }
        other => panic!("unexpected record 1: {other:?}"),
    }
    match read_record_at(&reader, len1, file_len, &mut buf).expect("rec 2") {
        RecordAt::Whole { version, next } => {
            assert_eq!(version, ILP_VERSION_2);
            assert_eq!(buf, p2);
            assert_eq!(next, len1 + len2);
        }
        other => panic!("unexpected record 2: {other:?}"),
    }
    match read_record_at(&reader, len1 + len2, file_len, &mut buf).expect("rec 3") {
        RecordAt::Whole { version, next } => {
            assert_eq!(version, ILP_VERSION_1);
            assert_eq!(buf, p1);
            assert_eq!(next, len1 + len2 + len3);
        }
        other => panic!("unexpected record 3: {other:?}"),
    }
    let _ = fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn test_wave44_c3_list_framed_spill_files_skips_symlinks() {
    let dir = unique_temp_dir("c3-symlink");
    let real = dir.join("depth-dhan-1.dspl");
    fs::write(&real, b"placeholder").expect("write real");
    let link = dir.join("depth-dhan-2.dspl");
    std::os::unix::fs::symlink(&real, &link).expect("symlink");

    let listed = list_framed_spill_files(&dir);
    assert_eq!(
        listed,
        vec![real],
        "C3: list_framed_spill_files must use symlink_metadata and skip symlinks"
    );
    let _ = fs::remove_dir_all(&dir);
}

// ============================================================================
// H5: Muhurat / holiday calendar parity across storage gates
// ============================================================================

#[test]
fn test_depth_replay_held_on_calendar_parity() {
    let cal = make_wave44_calendar();
    let regular_mon = NaiveDate::from_ymd_opt(2026, 9, 21).unwrap();
    let holiday = NaiveDate::from_ymd_opt(2026, 10, 2).unwrap();
    let weekend = NaiveDate::from_ymd_opt(2026, 9, 26).unwrap();
    let shortened = NaiveDate::from_ymd_opt(2026, 10, 21).unwrap();
    let sun_muhurat = NaiveDate::from_ymd_opt(2026, 11, 8).unwrap();
    let mon_muhurat = NaiveDate::from_ymd_opt(2026, 11, 9).unwrap();
    let sun_unpub = NaiveDate::from_ymd_opt(2026, 11, 15).unwrap();

    // Regular Monday (Wave 47 Choice B): held [08:00, mcx_persist_end(date)),
    // free before 08:00 and at/after mcx_persist_end(date).
    let regular_end =
        tickvault_common::session_window::mcx_persist_end_secs_of_day_ist(regular_mon);
    assert!(!depth_replay_held_on(
        Some(&cal),
        regular_mon,
        DEPTH_REPLAY_HOLD_START_SECS_OF_DAY_IST - 1
    ));
    assert!(depth_replay_held_on(
        Some(&cal),
        regular_mon,
        DEPTH_REPLAY_HOLD_START_SECS_OF_DAY_IST
    ));
    assert!(depth_replay_held_on(
        Some(&cal),
        regular_mon,
        DEPTH_REPLAY_HOLD_END_SECS_OF_DAY_IST
    ));
    assert!(!depth_replay_held_on(Some(&cal), regular_mon, regular_end));

    // Holiday & normal weekend: NEVER held so depth spill drains freely.
    assert!(!depth_replay_held_on(Some(&cal), holiday, 10 * 3600));
    assert!(!depth_replay_held_on(Some(&cal), weekend, 10 * 3600));

    // Shortened weekday Muhurat (13:45-14:45): held from 12:45..14:45, NOT at 10:00 or 15:00.
    assert!(!depth_replay_held_on(Some(&cal), shortened, 10 * 3600));
    assert!(depth_replay_held_on(
        Some(&cal),
        shortened,
        13 * 3600 + 45 * 60 - DEPTH_REPLAY_MUHURAT_LEAD_SECS
    ));
    assert!(!depth_replay_held_on(Some(&cal), shortened, 15 * 3600));

    // Sunday published Muhurat (18:00-19:15): free at 10:00, held [17:00, 19:15), free at 19:15.
    assert!(!depth_replay_held_on(Some(&cal), sun_muhurat, 10 * 3600));
    assert!(depth_replay_held_on(Some(&cal), sun_muhurat, 17 * 3600));
    assert!(depth_replay_held_on(
        Some(&cal),
        sun_muhurat,
        18 * 3600 + 30 * 60
    ));
    assert!(!depth_replay_held_on(
        Some(&cal),
        sun_muhurat,
        19 * 3600 + 15 * 60
    ));

    // Monday regular + evening Muhurat (18:15-19:15): held continuously across daytime + MCX + Muhurat,
    // free at/after mcx_persist_end_secs_of_day_ist(mon_muhurat).
    let mon_muhurat_end =
        tickvault_common::session_window::mcx_persist_end_secs_of_day_ist(mon_muhurat);
    assert!(depth_replay_held_on(Some(&cal), mon_muhurat, 10 * 3600));
    assert!(depth_replay_held_on(Some(&cal), mon_muhurat, 16 * 3600));
    assert!(depth_replay_held_on(
        Some(&cal),
        mon_muhurat,
        17 * 3600 + 15 * 60
    ));
    assert!(depth_replay_held_on(
        Some(&cal),
        mon_muhurat,
        18 * 3600 + 30 * 60
    ));
    assert!(!depth_replay_held_on(
        Some(&cal),
        mon_muhurat,
        mon_muhurat_end
    ));

    // Sunday unpublished Muhurat: held during fallback [MUHURAT_START - 1h, MUHURAT_END).
    assert!(!depth_replay_held_on(Some(&cal), sun_unpub, 10 * 3600));
    assert!(depth_replay_held_on(
        Some(&cal),
        sun_unpub,
        MUHURAT_PERSIST_START_SECS_OF_DAY_IST - DEPTH_REPLAY_MUHURAT_LEAD_SECS
    ));
    assert!(!depth_replay_held_on(
        Some(&cal),
        sun_unpub,
        MUHURAT_PERSIST_END_SECS_OF_DAY_IST
    ));

    // None calendar falls back to regular window on weekdays only (never holding ordinary weekends).
    assert!(!depth_replay_held_on(None, weekend, 10 * 3600));
    assert!(depth_replay_held_on(None, regular_mon, 10 * 3600));
}

#[test]
fn test_upload_window_open_on_muhurat_and_holidays() {
    let cal = make_wave44_calendar();
    let regular_mon = NaiveDate::from_ymd_opt(2026, 9, 21).unwrap();
    let holiday = NaiveDate::from_ymd_opt(2026, 10, 2).unwrap();
    let weekend = NaiveDate::from_ymd_opt(2026, 9, 26).unwrap();
    let shortened = NaiveDate::from_ymd_opt(2026, 10, 21).unwrap();
    let sun_muhurat = NaiveDate::from_ymd_opt(2026, 11, 8).unwrap();
    let mon_muhurat = NaiveDate::from_ymd_opt(2026, 11, 9).unwrap();
    let sun_unpub = NaiveDate::from_ymd_opt(2026, 11, 15).unwrap();

    // Regular Monday (2026-09-21, US DST summer): closed 09:00..23:34 IST (Choice B MCX), open outside.
    assert!(upload_window_open_on(
        Some(&cal),
        utc_secs_for_ist(regular_mon, 8 * 3600 + 59 * 60)
    ));
    assert!(!upload_window_open_on(
        Some(&cal),
        utc_secs_for_ist(regular_mon, 10 * 3600)
    ));
    assert!(!upload_window_open_on(
        Some(&cal),
        utc_secs_for_ist(regular_mon, 15 * 3600 + 45 * 60)
    ));
    assert!(upload_window_open_on(
        Some(&cal),
        utc_secs_for_ist(regular_mon, 23 * 3600 + 34 * 60)
    ));

    // Holiday & normal weekend: open all day!
    assert!(upload_window_open_on(
        Some(&cal),
        utc_secs_for_ist(holiday, 11 * 3600)
    ));
    assert!(upload_window_open_on(
        Some(&cal),
        utc_secs_for_ist(weekend, 11 * 3600)
    ));

    // Shortened weekday session (13:45-14:45): open at 10:00, closed at 14:00, open at 15:00.
    assert!(upload_window_open_on(
        Some(&cal),
        utc_secs_for_ist(shortened, 10 * 3600)
    ));
    assert!(!upload_window_open_on(
        Some(&cal),
        utc_secs_for_ist(shortened, 14 * 3600)
    ));
    assert!(upload_window_open_on(
        Some(&cal),
        utc_secs_for_ist(shortened, 15 * 3600)
    ));

    // Weekend published Muhurat (18:00-19:15): open at 10:00, closed at 18:30, open at 19:15.
    assert!(upload_window_open_on(
        Some(&cal),
        utc_secs_for_ist(sun_muhurat, 10 * 3600)
    ));
    assert!(!upload_window_open_on(
        Some(&cal),
        utc_secs_for_ist(sun_muhurat, 18 * 3600 + 30 * 60)
    ));
    assert!(upload_window_open_on(
        Some(&cal),
        utc_secs_for_ist(sun_muhurat, 19 * 3600 + 15 * 60)
    ));

    // Weekday + evening Muhurat (2026-11-09 winter): closed across Choice B MCX 09:00..23:59, open at 23:59.
    assert!(!upload_window_open_on(
        Some(&cal),
        utc_secs_for_ist(mon_muhurat, 10 * 3600)
    ));
    assert!(!upload_window_open_on(
        Some(&cal),
        utc_secs_for_ist(mon_muhurat, 16 * 3600 + 30 * 60)
    ));
    assert!(!upload_window_open_on(
        Some(&cal),
        utc_secs_for_ist(mon_muhurat, 18 * 3600 + 30 * 60)
    ));
    assert!(upload_window_open_on(
        Some(&cal),
        utc_secs_for_ist(mon_muhurat, 23 * 3600 + 59 * 60)
    ));

    // Unpublished Sunday Muhurat: closed during default Muhurat persist window.
    assert!(upload_window_open_on(
        Some(&cal),
        utc_secs_for_ist(sun_unpub, 10 * 3600)
    ));
    assert!(!upload_window_open_on(
        Some(&cal),
        utc_secs_for_ist(sun_unpub, MUHURAT_PERSIST_START_SECS_OF_DAY_IST)
    ));
}

#[test]
fn test_replay_quiesce_wait_on_muhurat_and_holidays() {
    let cal = make_wave44_calendar();
    let regular_mon = NaiveDate::from_ymd_opt(2026, 9, 21).unwrap();
    let holiday = NaiveDate::from_ymd_opt(2026, 10, 2).unwrap();
    let shortened = NaiveDate::from_ymd_opt(2026, 10, 21).unwrap();
    let sun_muhurat = NaiveDate::from_ymd_opt(2026, 11, 8).unwrap();
    let mon_muhurat = NaiveDate::from_ymd_opt(2026, 11, 9).unwrap();

    // Sentinel u64::MAX / >= 86_400 always returns Some(WRITER_QUIESCE_WAIT).
    assert_eq!(
        replay_quiesce_wait_on(Some(&cal), regular_mon, u64::MAX),
        Some(WRITER_QUIESCE_WAIT)
    );
    assert_eq!(
        replay_quiesce_wait_on(Some(&cal), regular_mon, 86_400),
        Some(WRITER_QUIESCE_WAIT)
    );
    // Regular Monday (summer): None inside [09:00, 23:34), Some at 23:34.
    assert_eq!(
        replay_quiesce_wait_on(
            Some(&cal),
            regular_mon,
            u64::from(TICK_PERSIST_START_SECS_OF_DAY_IST)
        ),
        None
    );
    assert_eq!(
        replay_quiesce_wait_on(
            Some(&cal),
            regular_mon,
            u64::from(TICK_PERSIST_END_SECS_OF_DAY_IST)
        ),
        None
    );
    assert_eq!(
        replay_quiesce_wait_on(Some(&cal), regular_mon, 23 * 3600 + 34 * 60),
        Some(WRITER_QUIESCE_WAIT)
    );
    // Holiday: Some(WRITER_QUIESCE_WAIT) even at 10:00 IST.
    assert_eq!(
        replay_quiesce_wait_on(Some(&cal), holiday, 10 * 3600),
        Some(WRITER_QUIESCE_WAIT)
    );
    // Shortened session (13:45-14:45): Some at 10:00, None at 14:00, Some at 15:00.
    assert_eq!(
        replay_quiesce_wait_on(Some(&cal), shortened, 10 * 3600),
        Some(WRITER_QUIESCE_WAIT)
    );
    assert_eq!(
        replay_quiesce_wait_on(Some(&cal), shortened, 14 * 3600),
        None
    );
    assert_eq!(
        replay_quiesce_wait_on(Some(&cal), shortened, 15 * 3600),
        Some(WRITER_QUIESCE_WAIT)
    );
    // Sunday published Muhurat (18:00-19:15): Some at 10:00, None at 18:30.
    assert_eq!(
        replay_quiesce_wait_on(Some(&cal), sun_muhurat, 10 * 3600),
        Some(WRITER_QUIESCE_WAIT)
    );
    assert_eq!(
        replay_quiesce_wait_on(Some(&cal), sun_muhurat, 18 * 3600 + 30 * 60),
        None
    );
    // Weekday + evening Muhurat (winter): None across [09:00, 23:59), Some at 23:59.
    assert_eq!(
        replay_quiesce_wait_on(Some(&cal), mon_muhurat, 10 * 3600),
        None
    );
    assert_eq!(
        replay_quiesce_wait_on(Some(&cal), mon_muhurat, 16 * 3600 + 30 * 60),
        None
    );
    assert_eq!(
        replay_quiesce_wait_on(Some(&cal), mon_muhurat, 18 * 3600 + 30 * 60),
        None
    );
    assert_eq!(
        replay_quiesce_wait_on(Some(&cal), mon_muhurat, 23 * 3600 + 59 * 60),
        Some(WRITER_QUIESCE_WAIT)
    );
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(300))]

    /// Cross-gate consistency property (Wave 44 H5): on any calendar date and
    /// IST second of day, `upload_window_open_on` and `replay_quiesce_wait_on`
    /// MUST agree on whether a live capture session is active, and whenever
    /// they report an active session `depth_replay_held_on` MUST also hold!
    #[test]
    fn proptest_wave44_h5_calendar_gates_agree_across_all_days_and_times(
        day_offset in 0i64..365i64,
        secs_ist in 0u32..86_400u32,
    ) {
        let cal = make_wave44_calendar();
        let date = NaiveDate::from_ymd_opt(2026, 1, 1)
            .unwrap()
            .checked_add_days(chrono::Days::new(day_offset as u64))
            .unwrap();
        let utc_secs = utc_secs_for_ist(date, secs_ist);
        let upload_open = upload_window_open_on(Some(&cal), utc_secs);
        let quiesce_allows_wait = replay_quiesce_wait_on(Some(&cal), date, u64::from(secs_ist)).is_some();
        let depth_held = depth_replay_held_on(Some(&cal), date, secs_ist);

        // `upload_window_open_on` and `replay_quiesce_wait_on` share the exact same
        // session-active boundary ([09:00, 15:45) + Muhurat/special windows + holidays).
        prop_assert_eq!(
            upload_open,
            quiesce_allows_wait,
            "upload_window_open_on and replay_quiesce_wait_on disagreed on {} at {}s (weekday {:?})",
            date,
            secs_ist,
            date.weekday()
        );
        // Whenever capture is active (`!upload_open`), depth replay MUST be held
        // (depth replay holds a strict superset due to its 1-hour pre-open lead).
        if !upload_open {
            prop_assert!(
                depth_held,
                "depth_replay_held_on must hold whenever upload_window_open_on is closed ({} @ {}s)",
                date,
                secs_ist
            );
        }
    }
}

// ============================================================================
// M1 & M2: Lock-free CAS DLQ / settle, O_NOFOLLOW markers & sidecars
// ============================================================================

#[test]
fn test_wave44_m1_cas_dlq_concurrent_rescues_and_pending_visibility() {
    let base = unique_temp_dir("m1-cas-dlq");
    let spill_dir = base.join("spill").join("ticks");
    let dlq_root = base.join("dlq");
    fs::create_dir_all(&spill_dir).expect("mkdir spill/ticks");
    let row = CasStockRow {
        security_id: 2885,
        segment: "NSE_EQ",
        ts_ist_nanos: 1_750_000_000_000_000_000,
        received_at_ist_nanos: Some(1_750_000_000_000_000_000),
        capture_seq: 1,
        iep: 2500.0,
        buy_qty_at_iep: 500,
        sell_qty_at_iep: 400,
        imbalance_qty: 100,
        reference_price: 2490.0,
        has_market_orders: false,
        depth: [MarketDepthLevel::default(); MARKET_DEPTH_LEVELS],
    };
    let mut handles = Vec::new();
    for t in 0..4 {
        let dlq_c = dlq_root.clone();
        let mut r = row;
        r.capture_seq = t + 1;
        handles.push(std::thread::spawn(move || {
            for _ in 0..10 {
                rescue_cas_stock_to_dlq(&dlq_c, "dhan", &r, "wave44_chaos")
                    .expect("rescue succeeds");
            }
        }));
    }
    for h in handles {
        h.join().expect("thread join");
    }
    assert_eq!(pending_cas_dlq_files(&spill_dir), 1);
    let dlq_dir = dlq_root.join(CAS_DLQ_SUBDIR);
    let dlq_files: Vec<PathBuf> = fs::read_dir(&dlq_dir)
        .expect("read cas dlq dir")
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "ndjson"))
        .collect();
    assert_eq!(dlq_files.len(), 1);
    let data = fs::read_to_string(&dlq_files[0]).expect("read ndjson");
    assert_eq!(data.lines().count(), 40);
    assert!(cas_dlq_path_for_date(&dlq_root, "2025-06-15").starts_with(&dlq_dir));
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn test_wave44_m1_wal_replay_settle_roundtrip_without_holding_lock_on_io() {
    let wal_dir = unique_temp_dir("m1-settle");
    let replaying = wal_dir.join("replaying");
    fs::create_dir_all(&replaying).expect("mkdir replaying");
    let seg = replaying.join("ws-frames-1000.wal");
    fs::write(&seg, b"dummy-wal").expect("write seg");

    let wm = AppliedWatermark::new();
    let mut st = SettleState::new();
    let t0 = Instant::now();
    let start = SettleBatchStart::of(&wm);
    assert_eq!(st.settle(&wal_dir, &wm, t0, start), 1);
    assert!(!seg.exists());
    assert!(wal_dir.join("settling").join("ws-frames-1000.wal").exists());

    // Waiting before durability lag and clean probes.
    assert_eq!(st.promote(&wm, t0), SettleVerdict::Waiting);

    // After 2 clean probes + durability lag -> Promoted(1) and moved to archive/.
    wm.note_questdb_probe(true);
    wm.note_questdb_probe(true);
    let t_later = t0 + Duration::from_secs(120);
    assert_eq!(st.promote(&wm, t_later), SettleVerdict::Promoted(1));
    assert!(wal_dir.join("archive").join("ws-frames-1000.wal").exists());
    let _ = fs::remove_dir_all(&wal_dir);
}

#[cfg(unix)]
#[test]
fn test_wave44_m2_symlink_refusal_in_raw_frame_markers_and_unapplied_ranges() {
    let dir = unique_temp_dir("m2-nofollow");

    // 1. raw_frame_upload::marker_matches / read_sibling_marker refuse symlinked marker files.
    let seg = dir.join("ws-frames-12345.wal");
    fs::write(&seg, b"payload").expect("write seg");
    let markers = dir.join("uploaded");
    fs::create_dir_all(&markers).expect("mkdir uploaded");
    let real_marker = dir.join("real-marker.json");
    let marker = UploadMarker {
        version: 1,
        key: "raw-frames/2026-12-26/ws-frames-12345.wal.gz".to_owned(),
        bucket: "test-bucket".to_owned(),
        raw_sha256: "a".repeat(64),
        raw_len: 7,
        raw_mtime_secs: 1_700_000_000,
        first_frame_seq: None,
        raw_file: None,
        gzip_sha256: "b".repeat(64),
        gzip_len: 20,
    };
    fs::write(&real_marker, serde_json::to_vec(&marker).unwrap()).expect("write marker");
    let sym_marker = markers.join("ws-frames-12345.wal");
    std::os::unix::fs::symlink(&real_marker, &sym_marker).expect("symlink marker");
    assert!(
        !marker_matches(&markers, &seg, 7),
        "M2: read_marker must refuse symlinked upload markers via O_NOFOLLOW"
    );
    assert!(read_sibling_marker(&seg).is_none());

    // 2. UnappliedRangesFile::load refuses symlinked sidecar file.
    let wal_dir = dir.join("wal");
    fs::create_dir_all(&wal_dir).expect("mkdir wal");
    let target = dir.join("real-ranges.tvur");
    fs::write(&target, vec![0u8; 64]).expect("write target");
    std::os::unix::fs::symlink(&target, wal_dir.join(UNAPPLIED_RANGES_FILE)).expect("symlink tvur");
    assert!(
        UnappliedRangesFile::load(&wal_dir).is_none(),
        "M2: UnappliedRangesFile::load must refuse symlinks via O_NOFOLLOW"
    );

    let _ = fs::remove_dir_all(&dir);
}

// ============================================================================
// PR39 Storage Half & Source-Level Guardrails
// ============================================================================

#[test]
fn test_wave44_pr39_six_audit_writers_bound_ilp_retries_and_timeouts() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let writers = [
        "src/feed_scoreboard_persistence.rs",
        "src/feed_episode_audit_persistence.rs",
        "src/tick_conservation_audit_persistence.rs",
        "src/table_storage_probe.rs",
        "src/ws_connection_daily_persistence.rs",
        "src/hot_path_latency_minute.rs",
    ];
    for rel in writers {
        let full = manifest_dir.join(rel);
        let src = fs::read_to_string(&full).expect("read writer source");
        let prod = src.split("#[cfg(test)]").next().unwrap_or(&src);
        assert!(
            prod.contains("protocol_version=1;retry_timeout=0;request_timeout=5000;"),
            "PR39: {rel} must pin protocol_version=1;retry_timeout=0;request_timeout=5000;"
        );
    }
}

#[test]
fn test_wave44_storage_source_hardening_invariants() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));

    // C2: watcher wraps spawn_blocking(promote_settled_now) and probe_disk_free_bytes in timeout.
    let watcher = fs::read_to_string(manifest_dir.join("src/wal_suspension_watcher.rs")).unwrap();
    let watcher_prod = watcher.split("#[cfg(test)]").next().unwrap_or(&watcher);
    assert!(watcher_prod.contains("rows.is_empty() && self.untrusted_count() > 0"));
    assert!(watcher_prod.contains("WAL_WATCHER_BLOCKING_IO_TIMEOUT_SECS"));

    // H2: sliced_export uses TempFileGuard & create_export_temp_file; quarantine_copy uses O_NOFOLLOW.
    let sliced =
        fs::read_to_string(manifest_dir.join("src/partition_archive/sliced_export.rs")).unwrap();
    let sliced_prod = sliced
        .split("\n#[cfg(test)]\nmod tests")
        .next()
        .unwrap_or(&sliced);
    assert!(sliced_prod.contains("struct TempFileGuard"));
    assert!(sliced_prod.contains("create_export_temp_file"));
    let qcopy =
        fs::read_to_string(manifest_dir.join("src/partition_archive/quarantine_copy.rs")).unwrap();
    let qcopy_prod = qcopy.split("#[cfg(test)]").next().unwrap_or(&qcopy);
    assert!(qcopy_prod.contains("O_NOFOLLOW | libc::O_NONBLOCK"));

    // M2: seal_spill and seal_writer_task use NOREPLACE renames.
    let seal_spill = fs::read_to_string(manifest_dir.join("src/seal_spill.rs")).unwrap();
    assert!(seal_spill.contains("RenameFlags::NOREPLACE"));
    let seal_task = fs::read_to_string(manifest_dir.join("src/seal_writer_task.rs")).unwrap();
    let seal_task_prod = seal_task
        .split("\n#[cfg(test)]\nmod tests")
        .next()
        .unwrap_or(&seal_task);
    assert!(seal_task_prod.contains("rename_to_free_path("));
}

// ============================================================================
// Red-Team #2 Remediations (HIGH-1..3, MEDIUM-1, MEDIUM-5, LOW-2)
// ============================================================================

async fn spawn_http_204_collector() -> (
    String,
    std::sync::Arc<std::sync::Mutex<Vec<Vec<u8>>>>,
    tokio::task::JoinHandle<()>,
) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind local test server");
    let addr = listener.local_addr().expect("local_addr");
    let received = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Vec<u8>>::new()));
    let received_bg = received.clone();
    let handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            let mut header_end: Option<usize> = None;
            let mut content_len: usize = 0;
            loop {
                match stream.read(&mut buf).await {
                    Ok(0) => break,
                    Ok(n) => {
                        raw.extend_from_slice(&buf[..n]);
                        if header_end.is_none()
                            && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                        {
                            let end = pos + 4;
                            header_end = Some(end);
                            let head = String::from_utf8_lossy(&raw[..pos]);
                            for line in head.lines() {
                                if let Some((k, v)) = line.split_once(':')
                                    && k.eq_ignore_ascii_case("content-length")
                                {
                                    content_len = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                        if let Some(end) = header_end
                            && raw.len() >= end + content_len
                        {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            if let Some(end) = header_end {
                let body = raw[end..raw.len().min(end + content_len)].to_vec();
                received_bg.lock().unwrap().push(body);
            }
            let _ = stream
                .write_all(
                    b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await;
            let _ = stream.shutdown().await;
        }
    });
    (format!("http://{addr}/write"), received, handle)
}

#[tokio::test]
async fn test_wave44_rt2_high1_shrunk_text_and_framed_spill_replay_from_zero_not_truncated() {
    let (url, received, server) = spawn_http_204_collector().await;
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("client");

    // 1. Shrunk text spill file (`.ilp`): first round drains large payload so
    //    `resume_offset = len1`, then file shrinks to smaller fresh payload
    //    `len2 < len1`. Second round MUST forget stale offset and replay ALL
    //    `len2` bytes from offset 0 rather than clamping and truncating them!
    let text_dir = unique_temp_dir("rt2-high1-text");
    let text_path = text_dir.join("ticks-dhan-1.ilp");
    // Inside regular session (10:00 IST on 2026-09-21, IST-shifted ILP nanos).
    let ts_ns: i64 = NaiveDate::from_ymd_opt(2026, 9, 21)
        .unwrap()
        .and_hms_opt(10, 0, 0)
        .unwrap()
        .and_utc()
        .timestamp()
        * 1_000_000_000;
    let big_payload = format!(
        "ticks,security_id=101,feed=dhan ltp=100.0 {ts_ns}\n\
         ticks,security_id=102,feed=dhan ltp=200.0 {ts_ns}\n\
         ticks,security_id=103,feed=dhan ltp=300.0 {ts_ns}\n"
    );
    fs::write(&text_path, &big_payload).expect("write big ilp");

    let view = SpillSinkView {
        suspect: false,
        clean_probes: 10,
        suspect_episodes: 0,
        episode_start: None,
        // Keep file appearing live on round 1 so it stays un-emptied with
        // `resume_offset == big_payload.len()`.
        now_unix_secs: 3_600,
        mono_secs: 1_000,
        live: false,
        market_data_floor_unix_nanos: None,
        ensured_tables: tickvault_storage::ilp_table_gate::EnsuredTables::ALL,
    };
    let round1 = replay_spill_dir(&text_dir, &url, &client, &view).await;
    assert_eq!(round1.files_failed, 0);
    assert_eq!(round1.bytes_replayed, big_payload.len() as u64);

    // Replace with a SHORTER fresh payload (`len2 < len1`) while closed!
    let small_payload = format!("ticks,security_id=999,feed=dhan ltp=999.0 {ts_ns}\n");
    assert!(small_payload.len() < big_payload.len());
    fs::write(&text_path, &small_payload).expect("shrink ilp");
    let closed_view = SpillSinkView {
        now_unix_secs: 100 * 3_600,
        mono_secs: 5_000,
        clean_probes: 50,
        ..view
    };
    let round2 = replay_spill_dir(&text_dir, &url, &client, &closed_view).await;
    assert_eq!(round2.files_failed, 0);
    assert_eq!(
        round2.bytes_replayed,
        small_payload.len() as u64,
        "HIGH-1: shrunk text spill file must replay from 0, never silently truncate"
    );
    assert!(
        received
            .lock()
            .unwrap()
            .iter()
            .any(|b| b == small_payload.as_bytes()),
        "shrunk text payload must actually be POSTed to QuestDB"
    );

    // 2. Shrunk framed depth spill file (`.dspl`): same invariant!
    let depth_dir = unique_temp_dir("rt2-high1-depth");
    let depth_path = depth_dir.join("depth-dhan-1.dspl");
    let big_depth = format!(
        "market_depth,security_id=1,feed=dhan price=10.0 {ts_ns}\n\
         market_depth,security_id=2,feed=dhan price=20.0 {ts_ns}\n\
         market_depth,security_id=3,feed=dhan price=30.0 {ts_ns}\n"
    );
    {
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&depth_path)
            .expect("open dspl");
        append_framed_records_synced(&mut f, big_depth.as_bytes(), ILP_VERSION_1, false)
            .expect("append big dspl");
    }
    let d1 = replay_framed_spill_dir(&depth_dir, &url, &client, &view).await;
    assert_eq!(d1.files_failed, 0);
    assert_eq!(d1.bytes_replayed, big_depth.len() as u64);

    let small_depth = format!("market_depth,security_id=77,feed=dhan price=77.0 {ts_ns}\n");
    assert!(small_depth.len() < big_depth.len());
    {
        let mut f = OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&depth_path)
            .expect("truncate dspl");
        append_framed_records_synced(&mut f, small_depth.as_bytes(), ILP_VERSION_1, false)
            .expect("append small dspl");
    }
    let d2 = replay_framed_spill_dir(&depth_dir, &url, &client, &closed_view).await;
    assert_eq!(d2.files_failed, 0);
    assert_eq!(
        d2.bytes_replayed,
        small_depth.len() as u64,
        "HIGH-1: shrunk framed depth spill file must replay from 0, never silently truncate"
    );
    assert!(
        received
            .lock()
            .unwrap()
            .iter()
            .any(|b| b == small_depth.as_bytes()),
        "shrunk framed depth payload must actually be POSTed to QuestDB"
    );

    server.abort();
    let _ = fs::remove_dir_all(&text_dir);
    let _ = fs::remove_dir_all(&depth_dir);
}

#[cfg(unix)]
#[test]
fn test_wave44_rt2_high3_cas_dlq_refuses_symlink_target_and_invariants() {
    let dir = unique_temp_dir("rt2-high3-cas-symlink");
    let cas_dir = dir.join(CAS_DLQ_SUBDIR);
    fs::create_dir_all(&cas_dir).expect("mkdir cas");
    let victim = dir.join("victim.ndjson");
    fs::write(&victim, b"precious\n").expect("seed victim");
    let dlq_path = cas_dlq_path_for_date(&dir, "2025-06-15");
    std::os::unix::fs::symlink(&victim, &dlq_path).expect("symlink daily cas dlq");

    let row = CasStockRow {
        security_id: 9999,
        segment: "NSE_EQ",
        ts_ist_nanos: 1_750_000_000_000_000_000,
        received_at_ist_nanos: Some(1_750_000_000_000_000_000),
        capture_seq: 1,
        iep: 1500.0,
        buy_qty_at_iep: 100,
        sell_qty_at_iep: 100,
        imbalance_qty: 0,
        reference_price: 1495.0,
        has_market_orders: false,
        depth: [MarketDepthLevel::default(); MARKET_DEPTH_LEVELS],
    };
    let res = rescue_cas_stock_to_dlq(&dir, "dhan", &row, "test_symlink_refusal");
    assert!(
        res.is_err(),
        "HIGH-3: O_NOFOLLOW must refuse symlinked CAS DLQ file"
    );
    assert_eq!(
        fs::read(&victim).expect("victim intact"),
        b"precious\n",
        "symlink target must remain untouched"
    );

    // Source invariants for HIGH-3 lock/rescan boundaries & below-floor sync rollback.
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let cas_src = fs::read_to_string(manifest_dir.join("src/cas_dlq.rs")).unwrap();
    let cas_prod = cas_src.split("#[cfg(test)]").next().unwrap_or(&cas_src);
    assert!(cas_prod.contains("fn cas_dlq_usage_record_append_locked("));
    assert!(cas_prod.contains("drop(io_guard);"));
    let rot_start = cas_prod
        .find("fn rotate_active_cas_dlq_to_replaying(")
        .expect("rotate fn");
    let rot_end = cas_prod[rot_start..]
        .find("fn quarantine_cas_dlq_file(")
        .map_or(cas_prod.len(), |n| rot_start + n);
    let rot_body = &cas_prod[rot_start..rot_end];
    let inv_pos = rot_body
        .find("invalidate_cas_dlq_usage_cache(cas_dlq_dir);")
        .expect("invalidate inside rotate");
    let ret_dsts = rot_body
        .find("rotated_dsts\n    } else {")
        .expect("guard scope end");
    assert!(
        inv_pos < ret_dsts,
        "HIGH-3: invalidate_cas_dlq_usage_cache must run BEFORE dropping CAS_DLQ_IO_LOCK"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_wave44_rt2_medium1_medium5_low2_invariants_and_uncovered_weekend_parity() {
    // MEDIUM-5: single-timestamp `depth_replay_held_at_unix`,
    // `replay_quiesce_wait_at_unix`, and `upload_window_open` all agree on
    // uncovered year (2035): weekdays gated during regular hours, weekends open/free.
    let mon_2035 = NaiveDate::from_ymd_opt(2035, 1, 8).unwrap();
    let sat_2035 = NaiveDate::from_ymd_opt(2035, 1, 6).unwrap();
    let sun_2035 = NaiveDate::from_ymd_opt(2035, 1, 7).unwrap();

    for weekend in [sat_2035, sun_2035] {
        let noon_utc = utc_secs_for_ist(weekend, 11 * 3600);
        assert!(
            !depth_replay_held_at_unix(noon_utc),
            "MEDIUM-5: uncovered weekend must not hold depth replay"
        );
        assert_eq!(
            replay_quiesce_wait_at_unix(noon_utc),
            Some(WRITER_QUIESCE_WAIT),
            "MEDIUM-5: uncovered weekend must allow archive quiesce wait"
        );
        assert!(
            upload_window_open(noon_utc),
            "MEDIUM-5: uncovered weekend must leave raw-frame upload window open"
        );
    }
    let mon_noon_utc = utc_secs_for_ist(mon_2035, 11 * 3600);
    assert!(depth_replay_held_at_unix(mon_noon_utc));
    assert_eq!(replay_quiesce_wait_at_unix(mon_noon_utc), None);
    assert!(!upload_window_open(mon_noon_utc));

    // MEDIUM-1 & LOW-2 source invariants.
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let watcher = fs::read_to_string(manifest_dir.join("src/wal_suspension_watcher.rs")).unwrap();
    let watcher_prod = watcher.split("#[cfg(test)]").next().unwrap_or(&watcher);
    assert!(watcher_prod.contains("PROMOTE_IN_FLIGHT"));
    assert!(watcher_prod.contains("RESUME_PROBE_IN_FLIGHT"));
    assert!(watcher_prod.contains("BlockingInFlightGuard::try_acquire"));

    let upload = fs::read_to_string(manifest_dir.join("src/raw_frame_upload.rs")).unwrap();
    let wm_start = upload.find("fn write_marker(").expect("write_marker");
    let wm_body = &upload[wm_start..wm_start + 1600];
    let dir_open = wm_body
        .find("O_DIRECTORY | libc::O_NOFOLLOW")
        .expect("O_DIRECTORY | O_NOFOLLOW in write_marker");
    let tmp_join = wm_body
        .find("let tmp = markers_dir.join")
        .expect("tmp join in write_marker");
    assert!(
        dir_open < tmp_join,
        "LOW-2: write_marker must open markers_dir with O_DIRECTORY | O_NOFOLLOW BEFORE touching tmp"
    );

    let sliced =
        fs::read_to_string(manifest_dir.join("src/partition_archive/sliced_export.rs")).unwrap();
    let sliced_prod = sliced
        .split("\n#[cfg(test)]\nmod tests")
        .next()
        .unwrap_or(&sliced);
    assert!(sliced_prod.contains("fn cleanup_off_worker(&mut self)"));
    assert!(sliced_prod.contains("handle.spawn_blocking(move || remove_temp_file(&path))"));
}
