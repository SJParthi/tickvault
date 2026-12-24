//! Wave-32 extreme-permutation integration tests for `crates/app/` fixes F-1..F-6.
//!
//! Covers:
//! - F-1: `BackupDedup::reset_daily`, IST-day aware `BackupDedup::admit_tick`
//!   (new-day rollover & prior-day connect-snapshot poisoning defense), and
//!   `LiveIngest::roll_trading_day()` end-to-end wiring.
//! - F-2: `cas::sleep_or_closed_with_shutdown` prompt wakeup when Socket 0 hangs
//!   open during shutdown, and `cas::persist_cas_audit_with_shutdown_policy`
//!   skipping the 10s DB count probe and bounding QuestDB audit write with
//!   immediate `AuditSpill` fallback well inside the 5s shutdown join budget.
//! - F-3: `mid_session_exit::exit_window_for_session` 1:1 alignment across
//!   `mid_session_exit`, `ClosePlan`, `brutex_export_boot`, and `cas` on any
//!   configured Muhurat session window (e.g. `17:00-18:00`, `18:15-19:45`,
//!   `19:30-20:30`, `14:30-16:00`, `14:05-15:40`).
//! - F-4: `dhan_feed_stack::should_enter_wal_replay_or_catchup` and
//!   `dhan_feed_stack::boot_replay_intent_for_dir` backlog-only WAL catch-up
//!   entry when `wal_replay_live_feed` is empty but unapplied WAL segments exist.
//! - F-5: `tick_conservation::process_down_retry_delay`,
//!   `retry_process_down_write`, and `write_process_down_row_with_retry`
//!   bounded exponential retry/backoff including real local TCP mock recovery.
//! - F-6: `attach_depth_when_available` charging `planned` (not `dialed`)
//!   connections to `main_feed_connections_used`, matching `widen_running_session`
//!   and preventing phantom-capacity retry loops on partial dial shortfall.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use chrono::NaiveDate;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

use tickvault_app::brutex_export_boot::{MUHURAT_END_GRACE_SECS, export_open_secs};
use tickvault_app::dhan_feed_stack::cas::{
    CAS_AUDIT_SHUTDOWN_WRITE_TIMEOUT_SECS, cas_schedule_for_info,
    persist_cas_audit_with_shutdown_policy, sleep_or_closed_with_shutdown,
};
use tickvault_app::dhan_feed_stack::close_seal::{CLOSE_SEAL_DELAY_SECS, ClosePlan};
use tickvault_app::dhan_feed_stack::mid_session_exit::{
    exit_window_for_session, is_mid_session_exit_in,
};
use tickvault_app::dhan_feed_stack::{
    LiveIngest, boot_replay_intent_for_dir, build_feed_stack_plan, counters as drain_counters,
    drain_main_feed_frame, should_enter_wal_replay_or_catchup,
};
use tickvault_app::main_feed_backup::{BackupDedup, BackupVerdict, publish_backup_set};
use tickvault_app::tick_conservation::{
    PROCESS_DOWN_CONNECTION_INDEX, PROCESS_DOWN_REASON, PROCESS_DOWN_WRITE_BASE_DELAY,
    PROCESS_DOWN_WRITE_MAX_ATTEMPTS, PROCESS_DOWN_WRITE_MAX_DELAY, process_down_retry_delay,
    retry_process_down_write, write_process_down_row_with_retry,
};
use tickvault_common::config::QuestDbConfig;
use tickvault_common::constants::{
    IST_UTC_OFFSET_NANOS, SECONDS_PER_DAY, TICK_PERSIST_END_SECS_OF_DAY_IST,
    TICK_PERSIST_START_SECS_OF_DAY_IST,
};
use tickvault_common::feed::Feed;
use tickvault_common::market_hours::SessionDayInfo;
use tickvault_common::tick_types::ParsedTick;
use tickvault_common::types::ExchangeSegment;
use tickvault_common::ws_event_types::{WS_EVENT_NO_DHAN_CODE, WsType};
use tickvault_core::websocket::pool_budget::DhanEndpointType;
use tickvault_core::websocket::pool_supervisor::{
    CapturedFrame, LiveSubscriptionCommand, PoolSupervisor, SubscribeInstrument,
};
use tickvault_storage::cas_session_audit_persistence::{
    CasSessionAuditRow, CasSessionAuditWriteOutcome, encode_cas_session_audit_ilp,
};
use tickvault_storage::feed_gap_audit_persistence::FeedGapRow;
use tickvault_storage::tick_persistence::TickWriter;
use tickvault_storage::ws_frame_spill::{AppendOutcome, WsFrameSpill, WsType as WalWsType};
use tickvault_trading::candles::TfIndex;

const SEG_FNO: u8 = 2;

/// IST day 20_800 midnight in IST epoch seconds (`20_800 * 86_400 = 1_797_120_000`).
const DAY0_IST_SECS: u32 = 20_800 * SECONDS_PER_DAY;
const DAY1_IST_SECS: u32 = 20_801 * SECONDS_PER_DAY;
const DAY2_IST_SECS: u32 = 20_802 * SECONDS_PER_DAY;

const fn ist_hms(day_midnight: u32, h: u32, m: u32, s: u32) -> u32 {
    day_midnight + h * 3_600 + m * 60 + s
}

fn make_tick(security_id: u64, cum: u32, ltt_ist: u32, ltp: f32) -> ParsedTick {
    ParsedTick {
        security_id,
        exchange_segment_code: SEG_FNO,
        last_traded_price: ltp,
        exchange_timestamp: ltt_ist,
        volume: cum,
        ..ParsedTick::default()
    }
}

fn make_packet_bytes(t: &ParsedTick, salt: u32) -> Vec<u8> {
    let mut b = Vec::with_capacity(24);
    b.extend_from_slice(&t.security_id.to_le_bytes());
    b.extend_from_slice(&t.volume.to_le_bytes());
    b.extend_from_slice(&t.exchange_timestamp.to_le_bytes());
    b.extend_from_slice(&t.last_traded_price.to_le_bytes());
    b.extend_from_slice(&salt.to_le_bytes());
    b
}

/// Builds a 50-byte Dhan Quote packet (response code 4) for `drain_main_feed_frame`.
fn quote_wire_packet(security_id: u32, ltp: f32, ltt_ist: u32, volume: u32) -> [u8; 50] {
    let mut p = [0u8; 50];
    p[0] = 4; // Quote response code
    p[1..3].copy_from_slice(&50u16.to_le_bytes());
    p[3] = SEG_FNO;
    p[4..8].copy_from_slice(&security_id.to_le_bytes());
    p[8..12].copy_from_slice(&ltp.to_le_bytes());
    p[12..14].copy_from_slice(&10u16.to_le_bytes()); // ltq
    p[14..18].copy_from_slice(&ltt_ist.to_le_bytes());
    p[18..22].copy_from_slice(&ltp.to_le_bytes()); // atp
    p[22..26].copy_from_slice(&volume.to_le_bytes());
    p[26..30].copy_from_slice(&100u32.to_le_bytes());
    p[30..34].copy_from_slice(&100u32.to_le_bytes());
    p[34..38].copy_from_slice(&ltp.to_le_bytes()); // day_open
    p[38..42].copy_from_slice(&ltp.to_le_bytes()); // day_close
    p[42..46].copy_from_slice(&ltp.to_le_bytes()); // day_high
    p[46..50].copy_from_slice(&ltp.to_le_bytes()); // day_low
    p
}

// ============================================================================
// [F-1] BackupDedup::reset_daily + IST cross-day admit_tick + roll_trading_day
// ============================================================================

#[test]
fn test_reset_daily_clears_slots_retains_table_and_rolls_trading_day() {
    // 1. Empty BackupDedup reset_daily is a safe no-op.
    let mut empty = BackupDedup::new();
    empty.reset_daily();
    assert!(empty.is_empty());
    assert_eq!(empty.len(), 0);

    // 2. Populated BackupDedup retains table/active while clearing slot high-water & rings.
    let mut dedup = BackupDedup::new();
    dedup.install(&[(101, SEG_FNO), (202, SEG_FNO)]);
    assert_eq!(dedup.len(), 2);
    assert!(dedup.holds(101, SEG_FNO));
    assert!(dedup.holds(202, SEG_FNO));

    let day1_hi = make_tick(101, 750_000, ist_hms(DAY0_IST_SECS, 15, 29, 59), 150.0);
    let b_hi = make_packet_bytes(&day1_hi, 1);
    assert_eq!(
        dedup.admit_tick(&day1_hi, &b_hi, 0, 1_000),
        BackupVerdict::Accept
    );
    assert_eq!(
        dedup.admit_tick(&day1_hi, &b_hi, 4, 1_001),
        BackupVerdict::DropIdentical
    );
    let aux_pkt = [6u8, 16, 0, SEG_FNO, 101, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8];
    assert_eq!(
        dedup.admit_aux(101, SEG_FNO, &aux_pkt, 0),
        BackupVerdict::Accept
    );
    assert_eq!(
        dedup.admit_aux(101, SEG_FNO, &aux_pkt, 4),
        BackupVerdict::DropIdentical
    );

    // Midnight reset: keeps membership intact, clears all per-slot rings & high-water.
    dedup.reset_daily();
    assert_eq!(dedup.len(), 2);
    assert!(dedup.holds(101, SEG_FNO));
    assert!(dedup.holds(202, SEG_FNO));

    // Even a tick with ltt=0 and low volume=10 MUST now be accepted (proves slot.has_newest was cleared).
    let fresh_zero_ltt = make_tick(101, 10, 0, 152.0);
    let b_fresh = make_packet_bytes(&fresh_zero_ltt, 2);
    assert_eq!(
        dedup.admit_tick(&fresh_zero_ltt, &b_fresh, 0, 2_000),
        BackupVerdict::Accept
    );
    // Peer duplicate is still caught because table & active stayed intact.
    assert_eq!(
        dedup.admit_tick(&fresh_zero_ltt, &b_fresh, 4, 2_001),
        BackupVerdict::DropIdentical
    );
    // Aux ring was also cleared: identical bytes from peer on the new day are accepted once.
    assert_eq!(
        dedup.admit_aux(101, SEG_FNO, &aux_pkt, 0),
        BackupVerdict::Accept
    );
    assert_eq!(
        dedup.admit_aux(101, SEG_FNO, &aux_pkt, 4),
        BackupVerdict::DropIdentical
    );

    // 3. End-to-end LiveIngest::roll_trading_day() resets self.backup without losing backup membership.
    let sid = 55_101u32;
    let inst = SubscribeInstrument {
        security_id: u64::from(sid),
        segment: ExchangeSegment::NseFno,
    };
    let pub_utc_nanos =
        i64::from(ist_hms(DAY0_IST_SECS, 9, 15, 0)) * 1_000_000_000 - IST_UTC_OFFSET_NANOS;
    publish_backup_set(&[inst], pub_utc_nanos);

    let mut ingest = LiveIngest::new(TickWriter::for_test(Feed::Dhan), 16);
    let counters = drain_counters();
    let now = Instant::now();

    // Feed a high-volume packet with ltt=0 so ONLY reset_daily() (not cross-day ltt check)
    // can let a lower-volume packet pass after roll_trading_day()!
    let p_day1 = quote_wire_packet(sid, 120.0, 0, 500_000);
    let f_day1_c0 = CapturedFrame {
        seq: 1,
        endpoint: DhanEndpointType::MainFeed,
        connection_index: 0,
        received_at: now,
        received_at_nanos: 0,
        wal_backed: false,
        bytes: bytes::Bytes::copy_from_slice(&p_day1),
    };
    let f_day1_c4 = CapturedFrame {
        seq: 2,
        endpoint: DhanEndpointType::MainFeed,
        connection_index: 4,
        received_at: now,
        received_at_nanos: 0,
        wal_backed: false,
        bytes: bytes::Bytes::copy_from_slice(&p_day1),
    };
    let o1 = drain_main_feed_frame(&mut ingest, &f_day1_c0, pub_utc_nanos, 10_000, counters);
    assert_eq!(o1.backup_dropped, 0, "first copy accepted");
    let o2 = drain_main_feed_frame(&mut ingest, &f_day1_c4, pub_utc_nanos, 10_001, counters);
    assert_eq!(o2.backup_dropped, 1, "second copy dropped as identical");

    // Before roll_trading_day, a lower-volume ltt=0 packet is dropped as older.
    let p_low = quote_wire_packet(sid, 121.0, 0, 25);
    let f_low_before = CapturedFrame {
        seq: 3,
        endpoint: DhanEndpointType::MainFeed,
        connection_index: 0,
        received_at: now,
        received_at_nanos: 0,
        wal_backed: false,
        bytes: bytes::Bytes::copy_from_slice(&p_low),
    };
    let o_before =
        drain_main_feed_frame(&mut ingest, &f_low_before, pub_utc_nanos, 10_002, counters);
    assert_eq!(
        o_before.backup_dropped, 1,
        "pre-roll lower volume with ltt=0 drops as older"
    );

    // Roll trading day -> self.backup.reset_daily() clears slot high-water while keeping membership.
    let _ = ingest.roll_trading_day();

    let f_low_after_c0 = CapturedFrame {
        seq: 4,
        endpoint: DhanEndpointType::MainFeed,
        connection_index: 0,
        received_at: now,
        received_at_nanos: 0,
        wal_backed: false,
        bytes: bytes::Bytes::copy_from_slice(&p_low),
    };
    let f_low_after_c4 = CapturedFrame {
        seq: 5,
        endpoint: DhanEndpointType::MainFeed,
        connection_index: 4,
        received_at: now,
        received_at_nanos: 0,
        wal_backed: false,
        bytes: bytes::Bytes::copy_from_slice(&p_low),
    };
    let o_after = drain_main_feed_frame(
        &mut ingest,
        &f_low_after_c0,
        pub_utc_nanos,
        20_000,
        counters,
    );
    assert_eq!(
        o_after.backup_dropped, 0,
        "post-roll lower volume must be accepted, proving roll_trading_day called backup.reset_daily()"
    );
    let o_after_dup = drain_main_feed_frame(
        &mut ingest,
        &f_low_after_c4,
        pub_utc_nanos,
        20_001,
        counters,
    );
    assert_eq!(
        o_after_dup.backup_dropped, 1,
        "backup dedup table must stay active after roll_trading_day()"
    );
}

#[test]
fn test_f1_admit_tick_cross_day_permutations_never_drop_new_day_or_poison_today() {
    // Scenario A: Prior-day connect snapshot (D0, cum=500_000) -> today's open (D1, cum=10).
    let mut d = BackupDedup::new();
    d.install(&[(42, SEG_FNO)]);
    let snap_d0 = make_tick(42, 500_000, ist_hms(DAY0_IST_SECS, 15, 29, 59), 100.0);
    let b_d0 = make_packet_bytes(&snap_d0, 1);
    assert_eq!(d.admit_tick(&snap_d0, &b_d0, 0, 100), BackupVerdict::Accept);

    let open_d1 = make_tick(42, 10, ist_hms(DAY1_IST_SECS, 9, 15, 1), 102.0);
    let b_d1 = make_packet_bytes(&open_d1, 1);
    assert_eq!(
        d.admit_tick(&open_d1, &b_d1, 0, 101),
        BackupVerdict::Accept,
        "newer IST day must NEVER drop as DropOlder even when cumulative resets from 500_000 -> 10"
    );
    // Peer's identical copies of both D1 open and D0 snapshot still deduplicate cleanly.
    assert_eq!(
        d.admit_tick(&open_d1, &b_d1, 4, 102),
        BackupVerdict::DropIdentical
    );
    assert_eq!(
        d.admit_tick(&snap_d0, &b_d0, 4, 103),
        BackupVerdict::DropIdentical
    );
    // Conflation recovery across day boundary: conn 0 jumped D0 -> (cum=100, D1), conn 4 delivers (cum=50, D1).
    let d1_100 = make_tick(42, 100, ist_hms(DAY1_IST_SECS, 9, 15, 5), 103.0);
    let d1_50 = make_tick(42, 50, ist_hms(DAY1_IST_SECS, 9, 15, 3), 102.5);
    assert_eq!(
        d.admit_tick(&d1_100, &make_packet_bytes(&d1_100, 1), 0, 104),
        BackupVerdict::Accept
    );
    assert_eq!(
        d.admit_tick(&d1_50, &make_packet_bytes(&d1_50, 1), 4, 105),
        BackupVerdict::AcceptLate,
        "ring holds conn 0's earlier D1 entry (cum=10), proving conn 0 skipped cum=50"
    );

    // Scenario B: Today's tick arrives FIRST (D1, cum=50), THEN reconnecting socket sends
    // non-identical prior-day connect snapshot (D0, cum=900_000).
    let mut d = BackupDedup::new();
    d.install(&[(77, SEG_FNO)]);
    let today_50 = make_tick(77, 50, ist_hms(DAY1_IST_SECS, 9, 15, 1), 200.0);
    assert_eq!(
        d.admit_tick(&today_50, &make_packet_bytes(&today_50, 1), 0, 100),
        BackupVerdict::Accept
    );
    let stale_d0 = make_tick(77, 900_000, ist_hms(DAY0_IST_SECS, 15, 29, 58), 195.0);
    assert_eq!(
        d.admit_tick(&stale_d0, &make_packet_bytes(&stale_d0, 9), 4, 101),
        BackupVerdict::DropOlder,
        "prior-day snapshot after today's tick must NOT be accepted as newer or poison high-water"
    );
    // Verify high-water was NOT poisoned to 900_000: next tick cum=51 MUST be Accept!
    let today_51 = make_tick(77, 51, ist_hms(DAY1_IST_SECS, 9, 15, 2), 200.5);
    assert_eq!(
        d.admit_tick(&today_51, &make_packet_bytes(&today_51, 1), 0, 102),
        BackupVerdict::Accept
    );
    // Even a prior-day snapshot with u32::MAX - 1 cannot poison today's high-water.
    let stale_huge = make_tick(77, u32::MAX - 1, ist_hms(DAY0_IST_SECS, 15, 0, 0), 190.0);
    assert_eq!(
        d.admit_tick(&stale_huge, &make_packet_bytes(&stale_huge, 7), 4, 103),
        BackupVerdict::DropOlder
    );
    let today_52 = make_tick(77, 52, ist_hms(DAY1_IST_SECS, 9, 15, 3), 201.0);
    assert_eq!(
        d.admit_tick(&today_52, &make_packet_bytes(&today_52, 1), 0, 104),
        BackupVerdict::Accept
    );

    // Scenario C: Exact IST midnight boundary vs UTC midnight (18:30 IST).
    // ParsedTick::exchange_timestamp is IST epoch seconds, so 18:29:59 -> 18:30:00 IST
    // MUST stay on the SAME IST day, whereas 23:59:59 -> 00:00:00 IST IS a new IST day!
    let mut d = BackupDedup::new();
    d.install(&[(88, SEG_FNO)]);
    let before_utc_mid = make_tick(88, 10_000, ist_hms(DAY0_IST_SECS, 18, 29, 59), 50.0);
    let at_utc_mid = make_tick(88, 5, ist_hms(DAY0_IST_SECS, 18, 30, 0), 50.0);
    assert_eq!(
        d.admit_tick(
            &before_utc_mid,
            &make_packet_bytes(&before_utc_mid, 1),
            0,
            1
        ),
        BackupVerdict::Accept
    );
    // Same IST day: a cum drop 10_000 -> 5 whose trade second is LATER is a counter
    // that fell (2026-12-24), never an old copy, so it is kept, on replay too.
    assert_eq!(
        d.admit_tick(&at_utc_mid, &make_packet_bytes(&at_utc_mid, 2), u8::MAX, 2),
        BackupVerdict::Accept,
        "a lower volume traded later is not an older copy"
    );
    // The other order proves we did NOT erroneously add +19_800 to already-IST
    // timestamps: were 18:29:59 another IST day, its higher volume would drop as
    // a prior-day snapshot.
    let mut same_day = BackupDedup::new();
    same_day.install(&[(88, SEG_FNO)]);
    let (late_low, early_high, early_low) = (
        make_tick(88, 10_000, ist_hms(DAY0_IST_SECS, 18, 30, 0), 50.0),
        make_tick(88, 10_001, ist_hms(DAY0_IST_SECS, 18, 29, 59), 50.0),
        make_tick(88, 5, ist_hms(DAY0_IST_SECS, 18, 29, 59), 50.0),
    );
    for (t, want) in [
        (&late_low, BackupVerdict::Accept),
        (&early_high, BackupVerdict::Accept),
        (&early_low, BackupVerdict::DropOlder),
    ] {
        assert_eq!(
            same_day.admit_tick(t, &make_packet_bytes(t, 3), u8::MAX, 2),
            want,
            "18:29:59 and 18:30:00 IST are the SAME IST day"
        );
    }
    let just_before_ist_mid = make_tick(88, 20_000, ist_hms(DAY0_IST_SECS, 23, 59, 59), 50.0);
    assert_eq!(
        d.admit_tick(
            &just_before_ist_mid,
            &make_packet_bytes(&just_before_ist_mid, 1),
            0,
            3
        ),
        BackupVerdict::Accept
    );
    let at_ist_mid = make_tick(88, 1, ist_hms(DAY1_IST_SECS, 0, 0, 0), 51.0);
    assert_eq!(
        d.admit_tick(&at_ist_mid, &make_packet_bytes(&at_ist_mid, 1), u8::MAX, 4),
        BackupVerdict::Accept,
        "23:59:59 IST -> 00:00:00 IST is a NEW IST day and resets cumulative high-water"
    );

    // Scenario D: 3-day multi-socket stream with injected prior-day snapshots mid-day.
    let mut d = BackupDedup::new();
    d.install(&[(99, SEG_FNO)]);
    for (day_idx, &day_mid) in [DAY0_IST_SECS, DAY1_IST_SECS, DAY2_IST_SECS]
        .iter()
        .enumerate()
    {
        for step in 1u32..=25 {
            let cum = step * 100;
            let ltt = ist_hms(day_mid, 9, 15, step);
            let t = make_tick(99, cum, ltt, 100.0 + step as f32);
            let b = make_packet_bytes(&t, 0);
            let primary = if (step + day_idx as u32).is_multiple_of(2) {
                0
            } else {
                4
            };
            let peer = if primary == 0 { 4 } else { 0 };
            assert_eq!(
                d.admit_tick(&t, &b, primary, u64::from(step) * 10),
                BackupVerdict::Accept,
                "day {day_idx} step {step} primary must accept"
            );
            assert_eq!(
                d.admit_tick(&t, &b, peer, u64::from(step) * 10 + 1),
                BackupVerdict::DropIdentical,
                "day {day_idx} step {step} peer copy must drop identical"
            );
            // Inject a stale prior-day snapshot mid-session on days 1 & 2.
            if day_idx > 0 && step == 5 {
                let prev_mid = day_mid - SECONDS_PER_DAY;
                let stale = make_tick(99, 999_999, ist_hms(prev_mid, 15, 29, 0), 99.0);
                assert_eq!(
                    d.admit_tick(&stale, &make_packet_bytes(&stale, 99), peer, 55),
                    BackupVerdict::DropOlder
                );
            }
        }
    }
}

// ============================================================================
// [F-2] CAS scheduler shutdown wakeup + bounded audit write + AuditSpill
// ============================================================================

#[tokio::test(start_paused = true)]
async fn test_sleep_or_closed_with_shutdown_wakes_promptly_on_shutdown_and_close() {
    // 1. Hung Socket 0 (receiver stays open): shutdown flag flips at 100ms during a 3600s sleep.
    let (tx, _rx) = mpsc::channel::<LiveSubscriptionCommand>(4);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_setter = Arc::clone(&stop);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        stop_setter.store(true, Ordering::Release);
    });
    let started = tokio::time::Instant::now();
    let stop_reader = Arc::clone(&stop);
    sleep_or_closed_with_shutdown(&tx, Duration::from_secs(3_600), move || {
        stop_reader.load(Ordering::Acquire)
    })
    .await;
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(100) && elapsed <= Duration::from_millis(500),
        "must wake on next poll slice well inside 5s join timeout, got {elapsed:?}"
    );

    // 2. Shutdown already true -> returns immediately (0ms).
    let started = tokio::time::Instant::now();
    sleep_or_closed_with_shutdown(&tx, Duration::from_secs(3_600), || true).await;
    assert_eq!(started.elapsed(), Duration::ZERO);

    // 3. Socket 0 closes while shutdown is still false -> wakes immediately on tx.closed().
    let (tx2, rx2) = mpsc::channel::<LiveSubscriptionCommand>(4);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(40)).await;
        drop(rx2);
    });
    let started = tokio::time::Instant::now();
    sleep_or_closed_with_shutdown(&tx2, Duration::from_secs(3_600), || false).await;
    assert_eq!(started.elapsed(), Duration::from_millis(40));

    // 4. Short duration (< poll slice) finishes at exact duration.
    let started = tokio::time::Instant::now();
    sleep_or_closed_with_shutdown(&tx, Duration::from_millis(75), || false).await;
    assert_eq!(started.elapsed(), Duration::from_millis(75));

    // 5. Multi-slice duration finishes at exact duration when neither closed nor shutdown.
    let started = tokio::time::Instant::now();
    sleep_or_closed_with_shutdown(&tx, Duration::from_millis(1_150), || false).await;
    assert_eq!(started.elapsed(), Duration::from_millis(1_150));
}

fn sample_cas_audit_row(db_cas_rows: i64) -> CasSessionAuditRow {
    CasSessionAuditRow {
        checked_at_ist_nanos: CasSessionAuditRow::ist_nanos_from_utc_secs(1_796_897_460),
        day_ist_nanos: CasSessionAuditRow::ist_nanos_from_utc_secs(1_796_897_460),
        feed: Feed::Dhan,
        verdict: "socket_closed",
        reason: "planned_shutdown_mid_window",
        cohort_universe_len: 869,
        cohort_fno_count: 224,
        cohort_truncated_count: 469,
        subscribed: 400,
        aborted_today: false,
        abort_code: 0,
        stock_packets: 120,
        index_id_packets: 10,
        index_name_packets: 5,
        ato_packets: 4,
        rows_staged: 135,
        rows_encoded: 135,
        rows_spilled: 0,
        rows_wal_deferred: 0,
        rows_dropped: 0,
        rows_encode_failed: 0,
        dlq_rescued: 0,
        dlq_replayed: 0,
        db_cas_rows,
    }
}

#[tokio::test(start_paused = true)]
async fn test_persist_cas_audit_with_shutdown_policy_skips_probe_and_spills_on_timeout() {
    const {
        assert!(
            CAS_AUDIT_SHUTDOWN_WRITE_TIMEOUT_SECS <= 2,
            "shutdown write timeout must stay <= 2s so spill finishes inside 5s CAS_SHUTDOWN_JOIN_TIMEOUT"
        );
    }
    let timeout = Duration::from_secs(CAS_AUDIT_SHUTDOWN_WRITE_TIMEOUT_SECS);

    // 1. Shutting down + hung 10s DB probe + hung 10s QuestDB write:
    //    probe MUST be skipped (0 calls, db_cas_rows = -1), write MUST time out at <= 2s,
    //    and spill MUST immediately persist the exact row.
    let probe_calls = Arc::new(AtomicUsize::new(0));
    let spill_calls = Arc::new(AtomicUsize::new(0));
    let spilled_db_rows = Arc::new(std::sync::Mutex::new(None::<i64>));
    let pc = Arc::clone(&probe_calls);
    let sc = Arc::clone(&spill_calls);
    let sdr = Arc::clone(&spilled_db_rows);
    let started = tokio::time::Instant::now();
    let (db_rows, outcome) = persist_cas_audit_with_shutdown_policy(
        true,
        timeout,
        move || {
            let pc = Arc::clone(&pc);
            async move {
                pc.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_secs(10)).await;
                Some(999)
            }
        },
        sample_cas_audit_row,
        |_row| async move {
            tokio::time::sleep(Duration::from_secs(10)).await;
            CasSessionAuditWriteOutcome::Persisted
        },
        move |row| {
            let sc = Arc::clone(&sc);
            let sdr = Arc::clone(&sdr);
            async move {
                // Verify the spilled row encodes into valid ILP.
                let encoded = encode_cas_session_audit_ilp(&row).expect("valid ILP");
                assert!(!encoded.is_empty());
                sc.fetch_add(1, Ordering::SeqCst);
                *sdr.lock().expect("lock") = Some(row.db_cas_rows);
                CasSessionAuditWriteOutcome::Spilled
            }
        },
    )
    .await;
    assert_eq!(db_rows, -1);
    assert_eq!(outcome, CasSessionAuditWriteOutcome::Spilled);
    assert_eq!(
        probe_calls.load(Ordering::SeqCst),
        0,
        "10s probe must be skipped on shutdown"
    );
    assert_eq!(
        spill_calls.load(Ordering::SeqCst),
        1,
        "timeout must fall back to AuditSpill"
    );
    assert_eq!(*spilled_db_rows.lock().expect("lock"), Some(-1));
    assert_eq!(started.elapsed(), timeout);

    // 2. Shutting down + fast QuestDB write returns Persisted -> no spill invoked.
    let spill_calls_2 = Arc::new(AtomicUsize::new(0));
    let sc2 = Arc::clone(&spill_calls_2);
    let (db_rows, outcome) = persist_cas_audit_with_shutdown_policy(
        true,
        timeout,
        || async {
            panic!("probe must never run during shutdown");
        },
        sample_cas_audit_row,
        |_row| async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            CasSessionAuditWriteOutcome::Persisted
        },
        move |_row| {
            let sc2 = Arc::clone(&sc2);
            async move {
                sc2.fetch_add(1, Ordering::SeqCst);
                CasSessionAuditWriteOutcome::Spilled
            }
        },
    )
    .await;
    assert_eq!(db_rows, -1);
    assert_eq!(outcome, CasSessionAuditWriteOutcome::Persisted);
    assert_eq!(spill_calls_2.load(Ordering::SeqCst), 0);

    // 3. Shutting down + write already spilled internally -> no double spill.
    let spill_calls_3 = Arc::new(AtomicUsize::new(0));
    let sc3 = Arc::clone(&spill_calls_3);
    let (_, outcome) = persist_cas_audit_with_shutdown_policy(
        true,
        timeout,
        || async { None },
        sample_cas_audit_row,
        |_row| async { CasSessionAuditWriteOutcome::Spilled },
        move |_row| {
            let sc3 = Arc::clone(&sc3);
            async move {
                sc3.fetch_add(1, Ordering::SeqCst);
                CasSessionAuditWriteOutcome::Spilled
            }
        },
    )
    .await;
    assert_eq!(outcome, CasSessionAuditWriteOutcome::Spilled);
    assert_eq!(spill_calls_3.load(Ordering::SeqCst), 0);

    // 4. Shutting down + write returns Failed -> spill fallback executes.
    let spill_calls_4 = Arc::new(AtomicUsize::new(0));
    let sc4 = Arc::clone(&spill_calls_4);
    let (_, outcome) = persist_cas_audit_with_shutdown_policy(
        true,
        timeout,
        || async { None },
        sample_cas_audit_row,
        |_row| async { CasSessionAuditWriteOutcome::Failed },
        move |_row| {
            let sc4 = Arc::clone(&sc4);
            async move {
                sc4.fetch_add(1, Ordering::SeqCst);
                CasSessionAuditWriteOutcome::Spilled
            }
        },
    )
    .await;
    assert_eq!(outcome, CasSessionAuditWriteOutcome::Spilled);
    assert_eq!(spill_calls_4.load(Ordering::SeqCst), 1);

    // 5. Normal (non-shutdown): runs DB count probe AND allows >2s write without shutdown cap.
    let probe_calls_5 = Arc::new(AtomicUsize::new(0));
    let pc5 = Arc::clone(&probe_calls_5);
    let started = tokio::time::Instant::now();
    let (db_rows, outcome) = persist_cas_audit_with_shutdown_policy(
        false,
        timeout,
        move || {
            let pc5 = Arc::clone(&pc5);
            async move {
                pc5.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_secs(3)).await;
                Some(135)
            }
        },
        sample_cas_audit_row,
        |row| async move {
            assert_eq!(row.db_cas_rows, 135);
            tokio::time::sleep(Duration::from_secs(4)).await;
            CasSessionAuditWriteOutcome::Persisted
        },
        |_row| async { panic!("spill must not run when non-shutdown write succeeds") },
    )
    .await;
    assert_eq!(probe_calls_5.load(Ordering::SeqCst), 1);
    assert_eq!(db_rows, 135);
    assert_eq!(outcome, CasSessionAuditWriteOutcome::Persisted);
    assert_eq!(started.elapsed(), Duration::from_secs(7));
}

// ============================================================================
// [F-3] Muhurat exit_window_for_session 1:1 alignment
// ============================================================================

#[test]
fn test_f3_exit_window_for_session_all_muhurat_shapes_align_with_close_plan_and_export() {
    const fn hm(h: u32, m: u32) -> u32 {
        h * 3_600 + m * 60
    }

    // Invalid / empty intervals ALWAYS return None.
    for (s, e) in [
        (0, 0),
        (hm(18, 0), hm(18, 0)),
        (hm(19, 0), hm(18, 0)),
        (hm(15, 45), hm(9, 0)),
        (86_400, 0),
    ] {
        assert_eq!(
            exit_window_for_session(s, e),
            None,
            "invalid interval ({s}, {e}) must return None"
        );
    }

    // Windows wholly inside [TICK_PERSIST_START, TICK_PERSIST_END] return None.
    for (s, e) in [
        (
            TICK_PERSIST_START_SECS_OF_DAY_IST,
            TICK_PERSIST_END_SECS_OF_DAY_IST,
        ),
        (hm(14, 5), hm(15, 40)),
        (hm(9, 15), hm(15, 30)),
        (hm(14, 5), hm(15, 45)),
        (hm(9, 0), hm(9, 1)),
    ] {
        assert_eq!(
            exit_window_for_session(s, e),
            None,
            "regular-contained ({s}, {e}) must return None"
        );
    }

    // Every configured Muhurat session extending outside [09:00, 15:45] returns Some((start, end))
    // and aligns 1:1 across mid_session_exit, ClosePlan, brutex_export_boot, and CAS!
    let day_num: i64 = 20_800;
    let day_start = DAY0_IST_SECS;
    let date = NaiveDate::from_ymd_opt(2026, 12, 12).expect("valid date");

    for (start, end) in [
        (hm(17, 0), hm(18, 0)),
        (hm(18, 0), hm(19, 0)),
        (hm(18, 15), hm(19, 45)),
        (hm(19, 30), hm(20, 30)),
        (hm(14, 30), hm(16, 0)),
        (hm(8, 0), hm(9, 30)),
        (hm(15, 45), hm(16, 45)),
        (hm(22, 30), hm(23, 45)),
    ] {
        let win = exit_window_for_session(start, end);
        assert_eq!(
            win,
            Some((start, end)),
            "must preserve exact ({start}, {end})"
        );

        // 1. mid_session_exit withholds inside [start, end) and force-seals at end (unless in regular).
        assert!(is_mid_session_exit_in(u64::from(start), win));
        assert!(is_mid_session_exit_in(u64::from(end - 1), win));
        if end >= TICK_PERSIST_END_SECS_OF_DAY_IST {
            assert!(
                !is_mid_session_exit_in(u64::from(end), win),
                "exit at exact end {end} must force-seal"
            );
        }

        // 2. ClosePlan: merges overlapping/adjacent sessions, never seals live
        //    Muhurat buckets early, and covers the configured Muhurat end.
        let plan = ClosePlan::build(day_num, true, win);
        let overlaps_regular =
            start <= TICK_PERSIST_END_SECS_OF_DAY_IST && end >= TICK_PERSIST_START_SECS_OF_DAY_IST;
        let expected_sessions = if overlaps_regular { 1 } else { 2 };
        assert_eq!(
            plan.sessions().len(),
            expected_sessions,
            "({start}-{end}) overlap={overlaps_regular} expected {expected_sessions} merged session(s), got {:?}",
            plan.sessions()
        );
        let effective_end = if overlaps_regular {
            end.max(TICK_PERSIST_END_SECS_OF_DAY_IST)
        } else {
            end
        };
        let due_wall = day_start + effective_end + CLOSE_SEAL_DELAY_SECS;
        if due_wall < day_start + SECONDS_PER_DAY {
            // If overlapping past 15:45 (e.g. 09:00-16:00 or 08:00-18:00),
            // wall = 15:45 + CLOSE_SEAL_DELAY_SECS must NOT force-seal live Muhurat buckets!
            if overlaps_regular && end > TICK_PERSIST_END_SECS_OF_DAY_IST {
                let reg_due = day_start + TICK_PERSIST_END_SECS_OF_DAY_IST + CLOSE_SEAL_DELAY_SECS;
                if reg_due < due_wall {
                    let mid_cutoff =
                        plan.cutoff(reg_due, day_start + TICK_PERSIST_END_SECS_OF_DAY_IST);
                    let live_bucket_end = TfIndex::M1.bucket_end(
                        TfIndex::M1.bucket_start(day_start + TICK_PERSIST_END_SECS_OF_DAY_IST),
                    );
                    assert!(
                        live_bucket_end > mid_cutoff,
                        "({start}-{end}) overlapping Muhurat live bucket sealed prematurely at 15:45+delay (cutoff={mid_cutoff}, b_end={live_bucket_end})"
                    );
                }
            }
            // Conversely, if Muhurat starts before 09:00 and ends inside [09:00, 15:45)
            // (e.g. 08:00-09:30), it merges into [08:00, 15:45) so wall = end+delay must
            // NOT prematurely close-seal the live regular session!
            if overlaps_regular && end < TICK_PERSIST_END_SECS_OF_DAY_IST {
                let early_due = day_start + end + CLOSE_SEAL_DELAY_SECS;
                assert_eq!(
                    plan.cutoff(early_due, day_start + end - 60),
                    0,
                    "({start}-{end}) merged continuous session must not prematurely seal at {end}+delay"
                );
            }
            let pre_cutoff = plan.cutoff(due_wall - 1, day_start + effective_end - 60);
            for tf in TfIndex::ALL {
                let b_end = tf.bucket_end(tf.bucket_start(day_start + effective_end - 60));
                assert!(
                    b_end > pre_cutoff,
                    "({start}-{end}) {tf:?} bucket sealed prematurely before due_wall"
                );
            }
            let seal_cutoff = plan.cutoff(due_wall, day_start + effective_end - 60);
            assert!(
                seal_cutoff >= (day_start + effective_end).min(day_start + SECONDS_PER_DAY),
                "({start}-{end}) close seal must cover effective session end ({effective_end})"
            );
        }

        // 3. brutex_export_boot waits at least until end + MUHURAT_END_GRACE_SECS.
        let info = SessionDayInfo {
            trading: false,
            muhurat_end_secs: Some(end),
        };
        let exp_open = export_open_secs(info).expect("muhurat export open");
        assert!(
            exp_open >= end.saturating_add(MUHURAT_END_GRACE_SECS),
            "({start}-{end}) export must not start before end + grace"
        );

        // 4. CAS schedule covers the configured Muhurat closing window.
        let sched = cas_schedule_for_info(date, Some((start, end)), Some(info))
            .expect("muhurat CAS schedule");
        assert!(sched.subscribe_sod >= start && sched.subscribe_sod <= end);
        assert!(sched.unsubscribe_sod >= end);
    }
}

// ============================================================================
// [F-4] WAL catch-up backlog-only entry & boot_replay_intent_for_dir
// ============================================================================

#[test]
fn test_should_enter_wal_replay_or_catchup_exhaustive_matrix() {
    for has_boot in [false, true] {
        for backlog in [None, Some(0), Some(1), Some(2), Some(500), Some(u64::MAX)] {
            // Wave-32 Hostile Review #4: `None` means unreadable-first-record or
            // listing failure — fail closed by entering catch-up to CRC-resync /
            // quarantine; only `Some(0)` (proven empty/clean wal_dir) skips.
            let expected = has_boot || !matches!(backlog, Some(0));
            assert_eq!(
                should_enter_wal_replay_or_catchup(has_boot, backlog),
                expected,
                "mismatch for has_boot={has_boot}, backlog={backlog:?}"
            );
        }
    }
}

#[test]
fn test_boot_replay_intent_for_dir_acquires_on_backlog_segments() {
    struct TempDir(std::path::PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir_path =
        std::env::temp_dir().join(format!("tv-wave32-app-f4-{}-{}", std::process::id(), nanos));
    std::fs::create_dir_all(&dir_path).expect("create temp wal_dir");
    let _guard = TempDir(dir_path.clone());
    let wal_dir = dir_path.as_path();

    // 1. Clean empty dir + empty staged frames -> None (never blocks archiver unnecessarily).
    let none: [u8; 0] = [];
    assert!(boot_replay_intent_for_dir(&none, wal_dir).is_none());

    // 2. Empty dir + non-empty staged frames -> Some(intent).
    let intent_frames = boot_replay_intent_for_dir(&[1u8], wal_dir);
    assert!(intent_frames.is_some());
    drop(intent_frames);

    // 3. Empty staged frames + real unapplied WAL segment on disk -> Some(intent)!
    let spill = WsFrameSpill::new(wal_dir).expect("open WAL spill");
    let frame_seq = tickvault_storage::ws_frame_spill::next_frame_seq();
    assert_eq!(
        spill.append_with_seq(WalWsType::LiveFeed, &[2u8; 16][..], frame_seq),
        AppendOutcome::Spilled
    );
    let _ = spill.shutdown(Duration::from_secs(5));

    // Ensure the written sequence is marked unapplied in the global watermark so
    // `wal_unapplied_ranges::backlog_segments(wal_dir)` sees the waiting segment.
    let wm = tickvault_storage::wal_applied_watermark::applied_watermark();
    let _ = wm.add_unapplied_range(frame_seq, frame_seq);
    assert!(
        wm.snapshot().ranges.intersects(frame_seq, frame_seq),
        "global watermark must mark frame_seq unapplied"
    );

    let backlog = tickvault_storage::wal_unapplied_ranges::backlog_segments(wal_dir);
    assert!(
        backlog.is_some_and(|n| n > 0),
        "expected >= 1 unapplied backlog segment on disk, got {backlog:?}"
    );
    let intent_backlog = boot_replay_intent_for_dir(&none, wal_dir);
    assert!(
        intent_backlog.is_some(),
        "backlog-only boot (empty wal_replay_live_feed) MUST acquire ReplayIntent"
    );
    drop(intent_backlog);
}

// ============================================================================
// [F-5] tick_conservation write_process_down_row bounded retry/backoff
// ============================================================================

#[test]
fn test_process_down_retry_delay_exponential_cap_and_overflow_safety() {
    assert_eq!(PROCESS_DOWN_WRITE_MAX_ATTEMPTS, 6);
    assert_eq!(PROCESS_DOWN_WRITE_BASE_DELAY, Duration::from_secs(2));
    assert_eq!(PROCESS_DOWN_WRITE_MAX_DELAY, Duration::from_secs(30));

    let expected_secs = [2, 4, 8, 16, 30, 30, 30];
    for (idx, &secs) in expected_secs.iter().enumerate() {
        assert_eq!(
            process_down_retry_delay(
                idx,
                PROCESS_DOWN_WRITE_BASE_DELAY,
                PROCESS_DOWN_WRITE_MAX_DELAY
            ),
            Duration::from_secs(secs),
            "retry_index={idx}"
        );
    }

    // Extreme indices and saturating bounds must never overflow or panic.
    for huge_idx in [30, 31, 32, 64, 1_000, usize::MAX] {
        assert_eq!(
            process_down_retry_delay(
                huge_idx,
                PROCESS_DOWN_WRITE_BASE_DELAY,
                PROCESS_DOWN_WRITE_MAX_DELAY
            ),
            PROCESS_DOWN_WRITE_MAX_DELAY
        );
    }
    assert_eq!(
        process_down_retry_delay(0, Duration::ZERO, Duration::from_secs(10)),
        Duration::ZERO
    );
    assert_eq!(
        process_down_retry_delay(0, Duration::from_secs(60), Duration::from_secs(10)),
        Duration::from_secs(10)
    );
    assert_eq!(
        process_down_retry_delay(10, Duration::MAX, Duration::from_secs(5)),
        Duration::from_secs(5)
    );
}

#[tokio::test(start_paused = true)]
async fn test_retry_process_down_write_backoff_success_and_exhaustion() {
    // 1. Immediate success on attempt 1 -> 0 delay.
    let started = tokio::time::Instant::now();
    let res = retry_process_down_write(
        5,
        Duration::from_millis(10),
        Duration::from_millis(100),
        |attempt| async move {
            assert_eq!(attempt, 1);
            Ok(())
        },
    )
    .await;
    assert_eq!(res.expect("attempt 1 succeeds"), 1);
    assert_eq!(started.elapsed(), Duration::ZERO);

    // 2. Transient failures on attempts 1..=3, success on attempt 4 -> 10 + 20 + 40 = 70ms.
    let seen = Arc::new(AtomicUsize::new(0));
    let seen_c = Arc::clone(&seen);
    let started = tokio::time::Instant::now();
    let res = retry_process_down_write(
        6,
        Duration::from_millis(10),
        Duration::from_millis(100),
        move |attempt| {
            let seen_c = Arc::clone(&seen_c);
            async move {
                let n = seen_c.fetch_add(1, Ordering::SeqCst) + 1;
                assert_eq!(attempt, n);
                if n < 4 {
                    anyhow::bail!("transient failure #{n}");
                }
                Ok(())
            }
        },
    )
    .await;
    assert_eq!(res.expect("attempt 4 succeeds"), 4);
    assert_eq!(seen.load(Ordering::SeqCst), 4);
    assert_eq!(started.elapsed(), Duration::from_millis(10 + 20 + 40));

    // 3. Permanent failure exhausts all 5 attempts with capped delays: 10 + 20 + 25 + 25 = 80ms.
    let started = tokio::time::Instant::now();
    let err = retry_process_down_write(
        5,
        Duration::from_millis(10),
        Duration::from_millis(25),
        |attempt| async move { anyhow::bail!("still down #{attempt}") },
    )
    .await
    .expect_err("must exhaust");
    assert_eq!(err.0, 5);
    assert!(err.1.to_string().contains("still down #5"));
    assert_eq!(started.elapsed(), Duration::from_millis(10 + 20 + 25 + 25));

    // 4. max_attempts = 0 still executes 1 attempt safely.
    let err0 = retry_process_down_write(
        0,
        Duration::from_millis(10),
        Duration::from_millis(25),
        |attempt| async move {
            assert_eq!(attempt, 1);
            anyhow::bail!("failed once")
        },
    )
    .await
    .expect_err("clamped to 1 attempt");
    assert_eq!(err0.0, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_write_process_down_row_with_retry_recovers_from_transient_questdb_boot_outage() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let write_attempts = Arc::new(AtomicUsize::new(0));
    let captured_ilp = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));

    let wa = Arc::clone(&write_attempts);
    let cap = Arc::clone(&captured_ilp);
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let wa = Arc::clone(&wa);
            let cap = Arc::clone(&cap);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 16_384];
                let mut total = 0usize;
                loop {
                    let Ok(n) = sock.read(&mut buf[total..]).await else {
                        return;
                    };
                    if n == 0 {
                        break;
                    }
                    total += n;
                    let req = String::from_utf8_lossy(&buf[..total]);
                    if let Some(hdr_end) = req.find("\r\n\r\n") {
                        let headers = &req[..hdr_end];
                        let content_len: usize = headers
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        if total >= hdr_end + 4 + content_len {
                            let body = &req[hdr_end + 4..hdr_end + 4 + content_len];
                            if headers.starts_with("GET /exec") {
                                let resp = "HTTP/1.1 200 OK\r\nContent-Length: 12\r\nConnection: close\r\n\r\n{\"ddl\":\"OK\"}";
                                let _ = sock.write_all(resp.as_bytes()).await;
                            } else {
                                let attempt = wa.fetch_add(1, Ordering::SeqCst) + 1;
                                if attempt <= 2 {
                                    let resp = "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 7\r\nConnection: close\r\n\r\nbooting";
                                    let _ = sock.write_all(resp.as_bytes()).await;
                                } else {
                                    cap.lock().expect("lock").push(body.to_owned());
                                    let resp = "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                                    let _ = sock.write_all(resp.as_bytes()).await;
                                }
                            }
                            let _ = sock.shutdown().await;
                            return;
                        }
                    }
                }
            });
        }
    });

    let cfg = QuestDbConfig {
        host: "127.0.0.1".to_owned(),
        http_port: port,
        ilp_port: 9009,
        pg_port: 8812,
    };
    let start_ist_nanos = i64::from(ist_hms(DAY0_IST_SECS, 10, 0, 0)) * 1_000_000_000;
    let end_ist_nanos = i64::from(ist_hms(DAY0_IST_SECS, 10, 2, 0)) * 1_000_000_000;
    let row = FeedGapRow {
        gap_start_ist_nanos: start_ist_nanos,
        gap_end_ist_nanos: end_ist_nanos,
        feed: Feed::Dhan,
        ws_type: WsType::MainFeed,
        connection_index: PROCESS_DOWN_CONNECTION_INDEX,
        reason: PROCESS_DOWN_REASON,
        dhan_code: WS_EVENT_NO_DHAN_CODE,
        instruments_held: 0,
        attempts: 0,
        open_at_shutdown: false,
        silent_secs: None,
    };

    let attempts_used = write_process_down_row_with_retry(
        &cfg,
        &row,
        5,
        Duration::from_millis(15),
        Duration::from_millis(60),
    )
    .await
    .expect("must recover on attempt 3 once QuestDB stops returning 503");
    assert_eq!(attempts_used, 3);
    assert_eq!(write_attempts.load(Ordering::SeqCst), 3);

    let lines = captured_ilp.lock().expect("lock");
    assert_eq!(lines.len(), 1);
    assert!(lines[0].contains("feed_gap_audit"));
    assert!(lines[0].contains("reason=process_down"));
    assert!(lines[0].contains("connection_index=-1i"));
    assert!(lines[0].contains("down_secs=120i"));

    server.abort();
}

// ============================================================================
// [F-6] attach_depth_when_available planned-not-dialed connection accounting
// ============================================================================

#[test]
fn test_f6_attach_depth_when_available_charges_planned_not_dialed_matching_widen() {
    // 1. Verify production source wiring in BOTH widen_running_session and attach_depth_when_available.
    let stack = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/dhan_feed_stack.rs"),
    )
    .expect("read dhan_feed_stack.rs");
    let prod = stack
        .split("\n#[cfg(test)]\nmod tests")
        .next()
        .unwrap_or(&stack);
    assert!(
        !prod.contains("main_feed_connections_used.saturating_add(dialed)"),
        "attach_depth_when_available must NEVER charge `dialed`; `admit` spends slots at plan time"
    );
    assert_eq!(
        prod.matches("main_feed_connections_used.saturating_add(planned)")
            .count(),
        2,
        "both widen_running_session and attach_depth_when_available must charge `planned`"
    );

    // 2. Behavioral verification against real PoolSupervisor:
    //    boot plans 1 spot socket, late-attach plans 4 contract sockets (all 5 pool slots spent!).
    //    Even if dialing suffers partial shortfall (dialed = 2 < planned = 4), the supervisor
    //    has 0 main-feed slots left — charging `planned` matches supervisor reality 1:1.
    let mut pool = PoolSupervisor::new();
    let now = Instant::now();
    let boot_spots = vec![SubscribeInstrument {
        security_id: 13,
        segment: ExchangeSegment::IdxI,
    }];
    let boot_plan =
        build_feed_stack_plan(&mut pool, now, &boot_spots, &[], &[]).expect("boot plan");
    assert_eq!(boot_plan.connections.len(), 1);
    let mut used = boot_plan.connections.len();

    // 16_000 contracts need ceil(16_000 / 5_000) = 4 connections -> consumes remaining 4 of 5 slots.
    let contracts: Vec<SubscribeInstrument> = (1..=16_000u64)
        .map(|id| SubscribeInstrument {
            security_id: id,
            segment: ExchangeSegment::NseFno,
        })
        .collect();
    let contract_plan =
        build_feed_stack_plan(&mut pool, now, &contracts, &[], &[]).expect("contract plan");
    let planned = contract_plan.connections.len();
    assert_eq!(planned, 4);

    // Partial dial shortfall (e.g. dialed = 2 < planned = 4): supervisor STILL spent all 4 planned slots!
    let extra = vec![SubscribeInstrument {
        security_id: 99_999,
        segment: ExchangeSegment::NseFno,
    }];
    assert!(
        build_feed_stack_plan(&mut pool, now, &extra, &[], &[]).is_err(),
        "supervisor budget is truly exhausted at 5/5 planned slots regardless of partial dial shortfall"
    );
    used = used.saturating_add(planned);
    assert_eq!(
        used, 5,
        "charging planned keeps used-count aligned with supervisor budget"
    );
}
