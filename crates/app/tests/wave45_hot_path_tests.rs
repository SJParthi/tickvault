//! Wave 45 Lane 1 (`W45-1`) hot-path O(1), cache-line isolation, and
//! concurrency regression & stress tests:
//! - `SpotPriceStore`: repeat-word CAS skip, division-free day/ceiling checks,
//!   midnight cap bypass closure, and tear-free `latest_paise_and_secs`.
//! - `silent_swap`: `#[repr(align(64))]` on `SlotState`, 3-state `TakeElapsed`
//!   clearing preservation, and deterministic `record_first_packet` mutant kill.
//! - `hot_path_telemetry` & `live_fill_tap`: `#[repr(align(64))]` cache-line
//!   isolation on `StageExtremes` and `ChainWake`, plus read-first `park_unless`.
//! - `option_chain::flow`, `tick_ilp`, and `depth_first_packet`: future-day
//!   midnight skew guard before `Covers::All`, exact-length `push_u64_digits`
//!   slice push (zero spurious reallocation), and `OnceLock` cached outcome
//!   counter handles.

use std::mem::{align_of, size_of};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use metrics_exporter_prometheus::PrometheusBuilder;
use tickvault_app::depth_first_packet::{
    DepthFirstPacketTracker, FIRST_PACKET_ARRIVED_TOTAL, FIRST_PACKET_OUTCOME,
    FIRST_PACKET_SILENT_TOTAL, pre_register_first_packet_counters,
};
use tickvault_app::dhan_feed_stack::live_fill_tap::ChainWake;
use tickvault_app::option_chain::flow::FlowState;
use tickvault_app::option_chain::keeper::Reading;
use tickvault_app::option_chain::tap::{ChainPacket, PacketKind};
use tickvault_app::spot_price_store::{
    FUTURE_TRADE_TIME_SKEW_SECS, RecordOutcome, SpotPriceStore, ist_day_of,
};
use tickvault_common::constants::{IST_UTC_OFFSET_SECONDS_I64, SECONDS_PER_DAY};
use tickvault_common::option_chain::Unknown;
use tickvault_common::option_chain::flow::FlowMinute;
use tickvault_common::types::ExchangeSegment;
use tickvault_core::parser::depth::DepthFeedKind;
use tickvault_core::websocket::pool_supervisor::SubscribeInstrument;
use tickvault_core::websocket::silent_swap::{
    SilentSwapRegister, SilentSwapWatch, SlotState, TakeElapsed,
};
use tickvault_storage::hot_path_telemetry::{
    Stage, StageExtremes, TelemetryHandles, publish_once, record_stage_nanos, stage_snapshot,
};
use tickvault_storage::tick_ilp::{IlpLine, OwnIlpBuffer};

const NANOS_PER_SEC: i64 = 1_000_000_000;
const NANOS_PER_MILLI: i64 = 1_000_000;
const SECS_PER_DAY_I64: i64 = SECONDS_PER_DAY as i64;

fn utc_receipt_nanos_for_ist_secs(ist_secs: i64) -> i64 {
    (ist_secs - IST_UTC_OFFSET_SECONDS_I64) * NANOS_PER_SEC
}

fn prom_counter_u64(rendered: &str, series: &str) -> u64 {
    rendered
        .lines()
        .find_map(|line| {
            line.strip_prefix(series)
                .and_then(|rest| rest.strip_prefix(' '))
                .and_then(|val| val.trim().parse::<u64>().ok())
        })
        .unwrap_or(0)
}

#[test]
fn test_wave45_spot_price_store_repeat_word_midnight_and_tear_free_pair() {
    const DAY: i64 = 20_756;
    const DAY_START_I64: i64 = DAY * SECS_PER_DAY_I64;
    const DAY_START: u32 = DAY_START_I64 as u32;
    const DAY_END: u32 = (DAY_START_I64 + SECS_PER_DAY_I64) as u32;
    const SEG: ExchangeSegment = ExchangeSegment::NseEquity;

    // 1. Division-free day gate matches exact IST-day boundaries across extreme days.
    let extreme_days = [
        (0_i64, 0_u32, RecordOutcome::Stored),
        (0_i64, 86_399_u32, RecordOutcome::Stored),
        (0_i64, 86_400_u32, RecordOutcome::FutureTradingDay),
        (-1_i64, 0_u32, RecordOutcome::FutureTradingDay),
        (i64::MIN, 0_u32, RecordOutcome::FutureTradingDay),
        (i64::MAX, u32::MAX, RecordOutcome::StaleTradingDay),
        (DAY, DAY_START - 1, RecordOutcome::StaleTradingDay),
        (DAY, DAY_START, RecordOutcome::Stored),
        (DAY, DAY_END - 1, RecordOutcome::Stored),
        (DAY, DAY_END, RecordOutcome::FutureTradingDay),
    ];
    for (day, exch_secs, want) in extreme_days {
        let store = SpotPriceStore::for_trading_day(day);
        assert_eq!(
            store.record(101, SEG, 125.50, exch_secs, 0),
            want,
            "day={day} exch_secs={exch_secs}"
        );
    }

    // 2. Midnight cap bypass closed: a today-stamped trade received yesterday
    //    past the +5 s skew must be refused as StaleTradingDay rather than
    //    clamped back across midnight into yesterday.
    let store = SpotPriceStore::for_trading_day(DAY);
    assert_eq!(ist_day_of(DAY_START), DAY);
    let yesterday_past_skew_utc_ns =
        utc_receipt_nanos_for_ist_secs(DAY_START_I64 - FUTURE_TRADE_TIME_SKEW_SECS - 1);
    assert_eq!(
        store.record(202, SEG, 500.0, DAY_START + 2, yesterday_past_skew_utc_ns),
        RecordOutcome::StaleTradingDay
    );
    assert_eq!(store.latest_paise_and_secs(202, SEG), None);
    assert_eq!(store.future_time_capped(), 0);
    assert_eq!(store.refusals().1, 1);

    // Exact midnight boundary inside the +5 s skew clamps cleanly to DAY_START.
    let yesterday_at_skew_utc_ns =
        utc_receipt_nanos_for_ist_secs(DAY_START_I64 - FUTURE_TRADE_TIME_SKEW_SECS);
    assert_eq!(
        store.record(202, SEG, 500.25, DAY_START + 10, yesterday_at_skew_utc_ns),
        RecordOutcome::Stored
    );
    assert_eq!(store.future_time_capped(), 1);
    assert_eq!(
        store.latest_paise_and_secs(202, SEG),
        Some((50_025, DAY_START))
    );

    // 3. Fractional-nanosecond ceiling check matches `trade_time_ceiling_secs`
    //    down to the single nanosecond without dividing on the uncapped path.
    let t1 = DAY_START + 600;
    let exact_uncapped_ns =
        utc_receipt_nanos_for_ist_secs(i64::from(t1) - FUTURE_TRADE_TIME_SKEW_SECS);
    assert_eq!(
        store.record(203, SEG, 300.0, t1, exact_uncapped_ns),
        RecordOutcome::Stored
    );
    assert_eq!(store.future_time_capped(), 1);
    assert_eq!(store.latest_paise_and_secs(203, SEG), Some((30_000, t1)));

    let one_ns_earlier = exact_uncapped_ns - 1;
    assert_eq!(
        store.record(204, SEG, 301.0, t1, one_ns_earlier),
        RecordOutcome::Stored
    );
    assert_eq!(store.future_time_capped(), 2);
    assert_eq!(
        store.latest_paise_and_secs(204, SEG),
        Some((30_100, t1 - 1))
    );

    // 4. Repeat-word fast path preserves held word; same-second price update
    //    writes new word; older second is refused.
    let r_t1 = utc_receipt_nanos_for_ist_secs(i64::from(t1) + 1);
    assert_eq!(
        store.record(203, SEG, 300.0, t1, r_t1),
        RecordOutcome::Stored
    );
    assert_eq!(store.latest_paise_and_secs(203, SEG), Some((30_000, t1)));
    assert_eq!(
        store.record(203, SEG, 300.50, t1, r_t1),
        RecordOutcome::Stored
    );
    assert_eq!(store.latest_paise_and_secs(203, SEG), Some((30_050, t1)));
    assert_eq!(
        store.record(203, SEG, 299.0, t1 - 1, r_t1),
        RecordOutcome::OlderThanHeld
    );
    assert_eq!(store.latest_paise_and_secs(203, SEG), Some((30_050, t1)));

    // 5. Concurrent tear-free stress on `latest_paise_and_secs`: writer steps
    //    `(100.0 + step * 0.25, t0 + step)` monotonically while 4 readers
    //    verify every loaded `(paise, secs)` belongs to the exact same step.
    let shared = Arc::new(SpotPriceStore::for_trading_day(DAY));
    let t0 = DAY_START + 3_600;
    assert_eq!(
        shared.record(
            777,
            SEG,
            100.0,
            t0,
            utc_receipt_nanos_for_ist_secs(i64::from(t0) + 1),
        ),
        RecordOutcome::Stored
    );

    let done = Arc::new(AtomicBool::new(false));
    let checks = Arc::new(AtomicUsize::new(0));
    let mut readers = Vec::new();
    for _ in 0..4 {
        let s = Arc::clone(&shared);
        let d = Arc::clone(&done);
        let c = Arc::clone(&checks);
        readers.push(std::thread::spawn(move || {
            let mut prev_secs = t0;
            while !d.load(Ordering::Acquire) {
                let (paise, secs) = s
                    .latest_paise_and_secs(777, SEG)
                    .expect("seeded spot key must remain present");
                assert!(
                    secs >= prev_secs,
                    "exchange_secs went backwards: {secs} < {prev_secs}"
                );
                prev_secs = secs;
                let step = i64::from(secs - t0);
                let expected_paise = 10_000 + step * 25;
                assert_eq!(
                    paise, expected_paise,
                    "torn (paise, secs) pair observed: paise={paise}, secs={secs}, expected={expected_paise}"
                );
                c.fetch_add(1, Ordering::Relaxed);
            }
        }));
    }

    for step in 1..=4_000_u32 {
        let secs = t0 + step;
        let price = 100.0 + (step as f32) * 0.25;
        let receipt = utc_receipt_nanos_for_ist_secs(i64::from(secs) + 1);
        assert_eq!(
            shared.record(777, SEG, price, secs, receipt),
            RecordOutcome::Stored
        );
        // Repeat identical word to stress read-first repeat-word skip beside readers.
        assert_eq!(
            shared.record(777, SEG, price, secs, receipt),
            RecordOutcome::Stored
        );
    }
    done.store(true, Ordering::Release);
    for h in readers {
        h.join().expect("reader thread");
    }
    assert!(checks.load(Ordering::Relaxed) > 0);
    assert_eq!(
        shared.latest_paise_and_secs(777, SEG),
        Some((10_000 + 4_000 * 25, t0 + 4_000))
    );
}

#[test]
fn test_wave45_silent_swap_align64_clearing_and_record_first_packet_mutant_kill() {
    // 1. Cache-line alignment guarantees zero false sharing between adjacent slots.
    assert_eq!(align_of::<SlotState>(), 64);
    assert_eq!(size_of::<SlotState>(), 64);
    assert_eq!(align_of::<SilentSwapRegister>(), 64);

    // 2. `try_take_elapsed` contract on empty / out-of-range / armed-then-cleared slots.
    let reg = Arc::new(SilentSwapRegister::new());
    assert_eq!(reg.try_take_elapsed(0), TakeElapsed::None);
    assert_eq!(reg.try_take_elapsed(u8::MAX), TakeElapsed::None);

    let fno_code = ExchangeSegment::NseFno.binary_code();
    let base_ns: i64 = 1_780_000_000 * NANOS_PER_SEC;

    // Concurrent multi-slot stress across 4 adjacent slots: producer arms and
    // reader delivers matching packets; every cleared slot yields exact elapsed.
    let gate = Arc::new(Barrier::new(4));
    let mut workers = Vec::new();
    for slot in 0..4_u8 {
        let r = Arc::clone(&reg);
        let g = Arc::clone(&gate);
        workers.push(std::thread::spawn(move || {
            g.wait();
            for round in 0..250_u64 {
                let sec_id = 50_000 + u64::from(slot) * 1_000 + round;
                let word = tickvault_core::websocket::silent_swap::pack(sec_id, fno_code)
                    .expect("packable security_id");
                let armed_at = base_ns + (round as i64) * 100 * NANOS_PER_MILLI;
                let expected_elapsed = (i64::from(slot) + 1) * 5 * NANOS_PER_MILLI;
                r.store(slot, word, armed_at);
                assert_eq!(
                    r.note_packet(slot, sec_id, fno_code, armed_at + expected_elapsed),
                    Some(expected_elapsed)
                );
                let mut claimed = r.try_take_elapsed(slot);
                while claimed == TakeElapsed::Clearing {
                    std::thread::yield_now();
                    claimed = r.try_take_elapsed(slot);
                }
                assert_eq!(claimed, TakeElapsed::Ready(expected_elapsed));
                assert_eq!(r.try_take_elapsed(slot), TakeElapsed::None);
            }
        }));
    }
    for w in workers {
        w.join().expect("slot worker");
    }

    // 3. Deterministic mutant kill for `silent_swap::record_first_packet`:
    //    driving `SilentSwapWatch::poll_in` after a cleared swap MUST publish
    //    incremented `tv_depth_first_packet_latency_ms_{bucket,count,sum}` with
    //    `basis="depth200_socket"`. Replacing `record_first_packet` with `()`
    //    causes all three assertions to fail immediately.
    let recorder = PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    metrics::with_local_recorder(&recorder, || {
        let local_reg = SilentSwapRegister::new();
        let mut watch = SilentSwapWatch::new_in(&local_reg, 2);
        let now = Instant::now();

        // Swap 1 (15 ms) establishes the baseline counter values in this recorder.
        watch.arm_in(
            &local_reg,
            SubscribeInstrument {
                security_id: 91_001,
                segment: ExchangeSegment::NseFno,
            },
            now,
            base_ns,
            Duration::from_secs(90),
        );
        assert_eq!(
            local_reg.note_packet(2, 91_001, fno_code, base_ns + 15 * NANOS_PER_MILLI),
            Some(15 * NANOS_PER_MILLI)
        );
        assert_eq!(
            watch.poll_in(&local_reg, now + Duration::from_secs(1)),
            None
        );

        let before = handle.render();
        let count_before = prom_counter_u64(
            &before,
            "tv_depth_first_packet_latency_ms_count{basis=\"depth200_socket\"}",
        );
        let sum_before = prom_counter_u64(
            &before,
            "tv_depth_first_packet_latency_ms_sum{basis=\"depth200_socket\"}",
        );
        let le50_before = prom_counter_u64(
            &before,
            "tv_depth_first_packet_latency_ms_bucket{basis=\"depth200_socket\",le=\"50\"}",
        );
        assert!(
            count_before >= 1,
            "first poll_in must publish basis=depth200_socket count: {before}"
        );

        // Swap 2 (35 ms) MUST advance count by 1, sum by 35, and le="50" by 1.
        watch.arm_in(
            &local_reg,
            SubscribeInstrument {
                security_id: 91_002,
                segment: ExchangeSegment::NseFno,
            },
            now + Duration::from_secs(2),
            base_ns + 2 * NANOS_PER_SEC,
            Duration::from_secs(90),
        );
        assert_eq!(
            local_reg.note_packet(
                2,
                91_002,
                fno_code,
                base_ns + 2 * NANOS_PER_SEC + 35 * NANOS_PER_MILLI,
            ),
            Some(35 * NANOS_PER_MILLI)
        );
        assert_eq!(
            watch.poll_in(&local_reg, now + Duration::from_secs(3)),
            None
        );

        let after = handle.render();
        let count_after = prom_counter_u64(
            &after,
            "tv_depth_first_packet_latency_ms_count{basis=\"depth200_socket\"}",
        );
        let sum_after = prom_counter_u64(
            &after,
            "tv_depth_first_packet_latency_ms_sum{basis=\"depth200_socket\"}",
        );
        let le50_after = prom_counter_u64(
            &after,
            "tv_depth_first_packet_latency_ms_bucket{basis=\"depth200_socket\",le=\"50\"}",
        );
        assert_eq!(count_after - count_before, 1, "count delta:\n{after}");
        assert_eq!(sum_after - sum_before, 35, "sum delta:\n{after}");
        assert_eq!(le50_after - le50_before, 1, "le=50 bucket delta:\n{after}");
    });
}

#[test]
fn test_wave45_hot_path_telemetry_and_chain_wake_cache_line_isolation() {
    // 1. Cache-line isolation assertions for `StageExtremes` and `ChainWake`.
    assert_eq!(align_of::<StageExtremes>(), 64);
    assert_eq!(size_of::<StageExtremes>(), 64);
    assert_eq!(align_of::<ChainWake>(), 64);
    assert!(size_of::<ChainWake>().is_multiple_of(64));

    // 2. Multi-thread `Stage::SocketToWal` stress: 4 threads write 2,000 samples
    //    each with one exact peak above the 100 us budget; `stage_snapshot` and
    //    `publish_once` must preserve every sample, over-budget tally, and peak.
    let mut handles = TelemetryHandles::resolve();
    let _baseline = publish_once(&mut handles, Instant::now());
    let snap_before = stage_snapshot(Stage::SocketToWal);

    const THREADS: u64 = 4;
    const SAMPLES_PER_THREAD: u64 = 2_000;
    const PEAK_NS: u64 = 777_777;
    let barrier = Arc::new(Barrier::new(THREADS as usize));
    let mut threads = Vec::new();
    for tid in 0..THREADS {
        let b = Arc::clone(&barrier);
        threads.push(std::thread::spawn(move || {
            b.wait();
            for i in 0..SAMPLES_PER_THREAD {
                let sample = if tid == 2 && i == 1_234 {
                    PEAK_NS
                } else {
                    400 + (i % 500)
                };
                record_stage_nanos(Stage::SocketToWal, sample);
            }
        }));
    }
    for t in threads {
        t.join().expect("telemetry worker");
    }

    let snap_after = stage_snapshot(Stage::SocketToWal);
    assert_eq!(
        snap_after.count - snap_before.count,
        THREADS * SAMPLES_PER_THREAD
    );
    assert_eq!(snap_after.over_budget - snap_before.over_budget, 1);

    let readings = publish_once(&mut handles, Instant::now());
    assert_eq!(
        readings.stage_max_nanos[Stage::SocketToWal as usize],
        PEAK_NS
    );
    let after_reset = publish_once(&mut handles, Instant::now());
    assert_eq!(after_reset.stage_max_nanos[Stage::SocketToWal as usize], 0);

    // 3. `ChainWake::park_unless` read-first fast return + concurrent park/wake
    //    stress proving zero stranded ticks.
    let wake = Arc::new(ChainWake::new());
    let start = Instant::now();
    assert!(
        !wake.park_unless(|| false, Duration::from_secs(5)),
        "non-empty read-first check must return false immediately"
    );
    assert!(
        start.elapsed() < Duration::from_millis(250),
        "read-first park_unless must not park when work is already present"
    );
    assert!(!wake.is_parked());

    const ROUNDS: usize = 200;
    let ready = Arc::new(AtomicBool::new(false));
    let consumed = Arc::new(AtomicUsize::new(0));
    let consumer_registered = Arc::new(Barrier::new(2));

    let wake_c = Arc::clone(&wake);
    let ready_c = Arc::clone(&ready);
    let consumed_c = Arc::clone(&consumed);
    let reg_c = Arc::clone(&consumer_registered);
    let consumer = std::thread::spawn(move || {
        wake_c.register_current_thread();
        reg_c.wait();
        for _ in 0..ROUNDS {
            while !ready_c.load(Ordering::SeqCst) {
                let _woken =
                    wake_c.park_unless(|| !ready_c.load(Ordering::SeqCst), Duration::from_secs(2));
            }
            ready_c.store(false, Ordering::SeqCst);
            consumed_c.fetch_add(1, Ordering::SeqCst);
        }
    });

    consumer_registered.wait();
    let stress_start = Instant::now();
    for round in 0..ROUNDS {
        while ready.load(Ordering::SeqCst) {
            std::thread::yield_now();
        }
        ready.store(true, Ordering::SeqCst);
        wake.wake();
        while consumed.load(Ordering::SeqCst) <= round {
            std::thread::yield_now();
        }
    }
    consumer.join().expect("chain wake consumer");
    assert_eq!(consumed.load(Ordering::SeqCst), ROUNDS);
    assert!(
        stress_start.elapsed() < Duration::from_secs(2),
        "ChainWake park/wake stress took too long (possible missed wake): {:?}",
        stress_start.elapsed()
    );
    assert!(!wake.is_parked());
}

fn chain_packet(
    received_ist_secs: i64,
    trade_ist_secs: u32,
    last: f32,
    day_volume: u32,
    last_qty: u16,
    kind: PacketKind,
) -> ChainPacket {
    ChainPacket {
        security_id: 55_001,
        received_ist_ns: received_ist_secs * NANOS_PER_SEC,
        last,
        bid: 99.0,
        ask: 100.0,
        bid_qty: 100,
        ask_qty: 100,
        trade_ist_secs,
        day_volume,
        open_interest: 1_000,
        loss_seq: 0,
        last_qty,
        segment: ExchangeSegment::NseFno.binary_code(),
        kind,
    }
}

#[test]
fn test_wave45_option_chain_flow_midnight_skew_and_tick_ilp_exact_len() {
    // 1. Option-chain `FlowState`: future-day midnight skew (arrived 23:59:58,
    //    trade stamped 00:00:01 next day inside the +5 s skew) must be rejected
    //    BEFORE promoting `Covers::All` and BEFORE setting `saw_zero_volume`.
    const NEXT_DAY_START_I64: i64 = 20_757 * SECS_PER_DAY_I64;
    const NEXT_DAY_START: u32 = NEXT_DAY_START_I64 as u32;
    let mut flow = FlowState::default();
    let empty_reading = Reading::default();

    let skewed = chain_packet(
        NEXT_DAY_START_I64 - 2,
        NEXT_DAY_START + 1,
        100.0,
        500,
        50,
        PacketKind::Full,
    );
    flow.note(&empty_reading, &skewed);
    assert_eq!(
        flow.close_minute(NEXT_DAY_START_I64 - 60),
        Err(Unknown::NotWorkedOut),
        "future-day midnight skew must not promote Covers::All"
    );

    // First real packet of the new day with cumulative volume 120 must be
    // treated as mid-session baseline (`Covers::Part`), not dumped from 0.
    let first_real = chain_packet(
        NEXT_DAY_START_I64 + 70,
        NEXT_DAY_START + 70,
        100.0,
        120,
        120,
        PacketKind::Full,
    );
    flow.note(&empty_reading, &first_real);
    assert_eq!(
        flow.close_minute(NEXT_DAY_START_I64 + 60),
        Err(Unknown::NotWorkedOut),
        "rejected future-day skew must not poison saw_zero_volume"
    );

    // Subsequent buyer-initiated 50-share trade in minute 2 counts cleanly.
    let book_reading = Reading {
        bid_paise: Some(9_900),
        ask_paise: Some(10_000),
        book_ist_ns: Some((NEXT_DAY_START_I64 + 129) * NANOS_PER_SEC),
        loss_seq: 0,
        ..Reading::default()
    };
    let next_trade = chain_packet(
        NEXT_DAY_START_I64 + 130,
        NEXT_DAY_START + 130,
        100.0,
        170,
        50,
        PacketKind::Full,
    );
    flow.note(&book_reading, &next_trade);
    assert_eq!(
        flow.close_minute(NEXT_DAY_START_I64 + 120),
        Ok(FlowMinute {
            buyer: 50,
            seller: 0,
            not_known: 0,
        })
    );

    // Clean start after a rejected future-day skew followed by genuine day_volume == 0.
    let mut clean_flow = FlowState::default();
    clean_flow.note(&empty_reading, &skewed);
    let zero_vol = chain_packet(
        NEXT_DAY_START_I64 + 65,
        NEXT_DAY_START + 65,
        100.0,
        0,
        0,
        PacketKind::Quote,
    );
    clean_flow.note(&empty_reading, &zero_vol);
    let first_open_trade = chain_packet(
        NEXT_DAY_START_I64 + 70,
        NEXT_DAY_START + 70,
        99.0,
        75,
        75,
        PacketKind::Full,
    );
    let zero_book = Reading {
        bid_paise: Some(9_900),
        ask_paise: Some(10_000),
        book_ist_ns: Some((NEXT_DAY_START_I64 + 69) * NANOS_PER_SEC),
        loss_seq: 0,
        ..Reading::default()
    };
    clean_flow.note(&zero_book, &first_open_trade);
    assert_eq!(
        clean_flow.close_minute(NEXT_DAY_START_I64 + 60),
        Ok(FlowMinute {
            buyer: 0,
            seller: 75,
            not_known: 0,
        })
    );

    // 2. `OwnIlpBuffer` exact-len integer slice push: reserving the exact byte
    //    length of a rendered ILP row (where the trailing timestamp is < 20
    //    digits) must NEVER trigger a spurious reallocation.
    let cases = [
        (
            0_i64,
            0.05_f64,
            1_i64,
            "ticks,feed=dhan sid=0i,ltp=0.05 1\n",
        ),
        (
            7_i64,
            123.45_f64,
            1_000_i64,
            "ticks,feed=dhan sid=7i,ltp=123.45 1000\n",
        ),
        (
            -1_i64,
            100.0_f64,
            999_999_i64,
            "ticks,feed=dhan sid=-1i,ltp=100.0 999999\n",
        ),
        (
            i64::MIN,
            10.50_f64,
            42_i64,
            "ticks,feed=dhan sid=-9223372036854775808i,ltp=10.5 42\n",
        ),
        (
            i64::MAX,
            99_999.95_f64,
            1_793_268_000_000_000_000_i64,
            "ticks,feed=dhan sid=9223372036854775807i,ltp=99999.95 1793268000000000000\n",
        ),
    ];
    for (sid, ltp, ts, expected) in cases {
        let mut buf = OwnIlpBuffer::new();
        buf.reserve(expected.len());
        let cap_before = buf.capacity();
        let ptr_before = buf.as_bytes().as_ptr();
        buf.table("ticks").expect("table");
        buf.symbol("feed", "dhan").expect("symbol");
        buf.column_i64("sid", sid).expect("sid");
        buf.column_f64("ltp", ltp).expect("ltp");
        buf.at_nanos(ts).expect("at_nanos");
        assert_eq!(buf.as_bytes(), expected.as_bytes());
        assert_eq!(buf.row_count(), 1);
        assert_eq!(
            buf.capacity(),
            cap_before,
            "exact-capacity OwnIlpBuffer must not reallocate for sid={sid} ts={ts}"
        );
        assert_eq!(
            buf.as_bytes().as_ptr(),
            ptr_before,
            "OwnIlpBuffer backing pointer must not move for sid={sid} ts={ts}"
        );
    }

    // 3. `DepthFirstPacketTracker` `OnceLock<FirstPacketOutcomeCounters>`:
    //    every outcome counter and alarmed twin increments accurately under a
    //    fresh Prometheus recorder with zero per-call registry lookups after init.
    let recorder = PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    let tracker = DepthFirstPacketTracker::new();
    let fno_code = ExchangeSegment::NseFno.binary_code();
    let t0: i64 = 1_790_000_000 * NANOS_PER_SEC;
    metrics::with_local_recorder(&recorder, || {
        pre_register_first_packet_counters();
        // Unmeasurable (may_already_be_streaming = true)
        assert!(!tracker.record_subscribe_at(
            1,
            ExchangeSegment::NseFno,
            DepthFeedKind::Twenty,
            t0,
            true,
        ));
        // Arrived
        assert!(tracker.record_subscribe_at(
            2,
            ExchangeSegment::NseFno,
            DepthFeedKind::Twenty,
            t0,
            false,
        ));
        assert_eq!(
            tracker.observe_at(
                2,
                fno_code,
                DepthFeedKind::Twenty,
                t0 + 12 * NANOS_PER_MILLI
            ),
            Some(12 * NANOS_PER_MILLI)
        );
        // Reordered (receipt precedes subscribe)
        assert!(tracker.record_subscribe_at(
            3,
            ExchangeSegment::NseFno,
            DepthFeedKind::Twenty,
            t0 + 50 * NANOS_PER_MILLI,
            false,
        ));
        assert_eq!(
            tracker.observe_at(
                3,
                fno_code,
                DepthFeedKind::Twenty,
                t0 + 10 * NANOS_PER_MILLI
            ),
            None
        );
        // Silent window (expired on sweep)
        assert!(tracker.record_subscribe_at(
            4,
            ExchangeSegment::NseFno,
            DepthFeedKind::TwoHundred,
            t0,
            false,
        ));
        assert_eq!(tracker.sweep_expired_at(t0 + 200 * NANOS_PER_SEC), 1);
    });

    let rendered = handle.render();
    assert_eq!(
        prom_counter_u64(
            &rendered,
            &format!("{FIRST_PACKET_OUTCOME}{{outcome=\"arrived\"}}")
        ),
        1,
        "{rendered}"
    );
    assert_eq!(
        prom_counter_u64(&rendered, FIRST_PACKET_ARRIVED_TOTAL),
        1,
        "{rendered}"
    );
    assert_eq!(
        prom_counter_u64(
            &rendered,
            &format!("{FIRST_PACKET_OUTCOME}{{outcome=\"silent_window\"}}")
        ),
        1,
        "{rendered}"
    );
    assert_eq!(
        prom_counter_u64(&rendered, FIRST_PACKET_SILENT_TOTAL),
        1,
        "{rendered}"
    );
    assert_eq!(
        prom_counter_u64(
            &rendered,
            &format!("{FIRST_PACKET_OUTCOME}{{outcome=\"unmeasurable\"}}")
        ),
        1,
        "{rendered}"
    );
    assert_eq!(
        prom_counter_u64(
            &rendered,
            &format!("{FIRST_PACKET_OUTCOME}{{outcome=\"reordered\"}}")
        ),
        1,
        "{rendered}"
    );
}
