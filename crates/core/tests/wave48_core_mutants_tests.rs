//! Wave 48 Lane B (`tickvault-core`) integration & mutation-killing tests.
//!
//! Covers:
//! 1. Choice B evening MCX parity for `mid_session_watchdog.rs` and
//!    `notification::service::digest_in_market_session_{now,at}`.
//! 2. Composite `(exchange_segment, security_id)` dedup in
//!    `websocket::subscription_builder::{build_cas_subscription_messages, build_cas_unsubscription_messages}`.
//! 3. Zero-nanosecond boundary on `SilentSwapRegister::try_take_elapsed`.

use chrono::{NaiveDate, NaiveTime};
use std::sync::Mutex;
use tickvault_common::constants::IST_UTC_OFFSET_SECONDS;
use tickvault_common::market_hours::{
    is_mcx_session_at, is_trading_session_at, set_test_force_in_market_hours,
    set_test_force_outside_market_hours,
};
use tickvault_common::types::ExchangeSegment;
use tickvault_core::notification::service::{
    digest_in_market_session_at, digest_in_market_session_now,
};
use tickvault_core::websocket::silent_swap::{SilentSwapRegister, TakeElapsed};
use tickvault_core::websocket::subscription_builder::{
    build_cas_subscription_messages, build_cas_unsubscription_messages,
};
use tickvault_core::websocket::types::InstrumentSubscription;

static MARKET_HOURS_OVERRIDE_LOCK: Mutex<()> = Mutex::new(());

struct ForceInGuard;
impl Drop for ForceInGuard {
    fn drop(&mut self) {
        set_test_force_in_market_hours(false);
    }
}

struct ForceOutsideGuard;
impl Drop for ForceOutsideGuard {
    fn drop(&mut self) {
        set_test_force_outside_market_hours(false);
    }
}

fn ist_unix(y: i32, m: u32, d: u32, hh: u32, mm: u32, ss: u32) -> i64 {
    let date = NaiveDate::from_ymd_opt(y, m, d).expect("valid date");
    let time = NaiveTime::from_hms_opt(hh, mm, ss).expect("valid time");
    date.and_time(time).and_utc().timestamp() - i64::from(IST_UTC_OFFSET_SECONDS)
}

#[test]
fn test_wave48_digest_in_market_session_now_and_at_kills_mutants_and_covers_mcx() {
    let _lock = MARKET_HOURS_OVERRIDE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    // 1. Thread-local outside override pins `digest_in_market_session_now()` to false
    //    (kills `replace digest_in_market_session_now -> bool with true`).
    {
        set_test_force_outside_market_hours(true);
        let _outside = ForceOutsideGuard;
        assert!(
            !digest_in_market_session_now(),
            "outside override must force digest_in_market_session_now() false"
        );
    }

    // 2. Process-local in-market override (isolated integration test binary — zero
    //    contention from other crates/binaries) pins `digest_in_market_session_now()`
    //    to true (kills `replace digest_in_market_session_now -> bool with false`).
    {
        set_test_force_in_market_hours(true);
        let _in_hours = ForceInGuard;
        assert!(
            digest_in_market_session_now(),
            "in-market override must force digest_in_market_session_now() true"
        );
    }

    // 3. Timestamp-parameterized Choice B MCX evening parity (no override active):
    //    NSE daytime -> true; summer & winter evening MCX (NSE closed, MCX open) -> true
    //    (kills `|| -> &&`); post-MCX close, weekend, and invalid timestamp -> false.
    let nse_day = ist_unix(2026, 6, 16, 10, 0, 0);
    assert!(is_trading_session_at(nse_day));
    assert!(digest_in_market_session_at(nse_day));

    for mcx_evening in [
        ist_unix(2026, 6, 16, 18, 0, 0),
        ist_unix(2026, 6, 16, 23, 29, 0),
        ist_unix(2026, 12, 16, 23, 45, 0),
    ] {
        assert!(
            !is_trading_session_at(mcx_evening),
            "NSE must be closed at evening timestamp {mcx_evening}"
        );
        assert!(
            is_mcx_session_at(mcx_evening),
            "MCX must be open at evening timestamp {mcx_evening}"
        );
        assert!(
            digest_in_market_session_at(mcx_evening),
            "digest_in_market_session_at must stay true during Choice B evening MCX \
             (kills || -> &&)"
        );
    }

    for closed_ts in [
        ist_unix(2026, 6, 16, 23, 30, 0),
        ist_unix(2026, 12, 16, 23, 55, 0),
        ist_unix(2026, 6, 21, 18, 0, 0), // Sunday
        i64::MAX,
    ] {
        assert!(
            !digest_in_market_session_at(closed_ts),
            "digest_in_market_session_at must be false outside NSE/MCX sessions ({closed_ts})"
        );
    }
}

#[test]
fn test_wave48_digest_in_market_session_at_summer_winter_mcx_and_off_hours() {
    let _lock = MARKET_HOURS_OVERRIDE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    // NSE daytime session -> true.
    assert!(digest_in_market_session_at(ist_unix(2026, 6, 16, 10, 0, 0)));
    // Summer MCX evening [15:45, 23:30) IST -> true, closes at 23:30:00.
    assert!(digest_in_market_session_at(ist_unix(
        2026, 6, 16, 23, 29, 59
    )));
    assert!(!digest_in_market_session_at(ist_unix(
        2026, 6, 16, 23, 30, 0
    )));
    // Winter MCX evening [15:45, 23:55) IST -> true, closes at 23:55:00.
    assert!(digest_in_market_session_at(ist_unix(
        2026, 12, 16, 23, 54, 59
    )));
    assert!(!digest_in_market_session_at(ist_unix(
        2026, 12, 16, 23, 55, 0
    )));
    // Weekend and out-of-range timestamps -> false.
    assert!(!digest_in_market_session_at(ist_unix(
        2026, 6, 21, 18, 0, 0
    )));
    assert!(!digest_in_market_session_at(i64::MAX));
}

#[test]
fn test_wave48_cas_subscription_composite_dedup_end_to_end() {
    // 60 unique NSE_EQ instruments duplicated twice (120 raw entries) must dedup
    // down to 60 and fit inside ONE RequestCode 23 / 24 frame (<= 100 per message).
    let mut raw: Vec<InstrumentSubscription> = (1..=60u64)
        .map(|id| InstrumentSubscription::new(ExchangeSegment::NseEquity, id))
        .collect();
    // Cross-segment collision on id=27: IDX_I:27 must survive alongside NSE_EQ:27.
    raw.push(InstrumentSubscription::new(ExchangeSegment::IdxI, 27));
    // Exact repeats of both segments.
    raw.extend((1..=60u64).map(|id| InstrumentSubscription::new(ExchangeSegment::NseEquity, id)));
    raw.push(InstrumentSubscription::new(ExchangeSegment::IdxI, 27));

    let sub_msgs = build_cas_subscription_messages(&raw, 100)
        .expect("NSE_EQ + IDX_I batch must succeed after composite dedup");
    assert_eq!(
        sub_msgs.len(),
        1,
        "122 raw entries with 61 unique composite keys must fit in 1 CAS subscribe frame"
    );
    let parsed: serde_json::Value = serde_json::from_str(&sub_msgs[0]).unwrap();
    assert_eq!(parsed["RequestCode"], 23);
    assert_eq!(parsed["InstrumentCount"], 61);
    let list = parsed["InstrumentList"].as_array().unwrap();
    assert_eq!(list.len(), 61);
    assert!(
        list.iter()
            .any(|it| it["ExchangeSegment"] == "NSE_EQ" && it["SecurityId"] == "27")
    );
    assert!(
        list.iter()
            .any(|it| it["ExchangeSegment"] == "IDX_I" && it["SecurityId"] == "27")
    );

    let unsub_msgs = build_cas_unsubscription_messages(&raw, 100);
    assert_eq!(unsub_msgs.len(), 1);
    let unsub_parsed: serde_json::Value = serde_json::from_str(&unsub_msgs[0]).unwrap();
    assert_eq!(unsub_parsed["RequestCode"], 24);
    assert_eq!(unsub_parsed["InstrumentCount"], 61);
}

#[test]
fn test_wave48_mid_session_watchdog_mcx_gate_wiring_guard() {
    let src = include_str!("../src/auth/mid_session_watchdog.rs");
    let prod = tickvault_common::source_scan::production_region(src)
        .expect("mid_session_watchdog.rs must have a production region before mod tests");
    assert!(
        prod.contains("is_trading_session_now()"),
        "mid_session_watchdog.rs must retain calendar-aware is_trading_session_now()"
    );
    assert!(
        prod.contains("is_mcx_session_now()"),
        "mid_session_watchdog.rs must include Choice B evening MCX coverage via is_mcx_session_now()"
    );
}

#[test]
fn test_wave48_silent_swap_zero_ns_and_repeat_take_public_contract() {
    let reg = SilentSwapRegister::new();
    let slot = 0_u8;
    let seg_code = ExchangeSegment::NseFno.binary_code();
    let sec_id = 55_123_u64;
    let arm_nanos = 1_700_000_000_000_000_000_i64;
    let packed = tickvault_core::websocket::silent_swap::pack(sec_id, seg_code).expect("packable");

    reg.store(slot, packed, arm_nanos);
    assert_eq!(reg.note_packet(slot, sec_id, seg_code, arm_nanos), Some(0));
    assert_eq!(
        reg.try_take_elapsed(slot),
        TakeElapsed::Ready(0),
        "0 ns elapsed latency must be claimed as Ready(0)"
    );
    assert_eq!(reg.try_take_elapsed(slot), TakeElapsed::None);
    assert_eq!(reg.try_take_elapsed(u8::MAX), TakeElapsed::None);
}
