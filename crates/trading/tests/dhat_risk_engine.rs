//! DHAT allocation test for the risk engine, tick-gap tracker, and margin-gate
//! hot paths with a live `metrics::Recorder` installed.
//!
//! Installing a live zero-alloc `metrics::Recorder` ensures `metrics::counter!`
//! and `metrics::gauge!` expand their active label paths rather than short-
//! circuiting to a no-op — any non-literal label that constructs a `Vec<Label>`
//! on the heap immediately fails the 0-block budget.
//!
//! Covers all 6 `RiskEngine` hot methods plus `TickGapTracker`'s 4-bucket
//! backwards-jump metric path and `MarginGate::check_exit`:
//! 1. `RiskEngine::check_order` (approved path)
//! 2. `RiskEngine::check_order_in_segment` (composite approved path)
//! 3. `RiskEngine::record_fill_in_segment` (pre-warmed steady-state fill)
//! 4. `RiskEngine::update_market_price_in_segment` (valid mark + all 4
//!    invalid-mark static-literal counter arms)
//! 5. `RiskEngine::evaluate_daily_loss_halt` (steady-state non-halted)
//! 6. `RiskEngine::total_unrealized_pnl` (+ O(1) position accessors)
//! 7. `TickGapTracker::detect_timestamp_backwards_jump` (all 4
//!    `security_id_bucket` static-literal arms)
//! 8. `MarginGate::check_exit` (static-literal `tv_margin_gate_verdicts_total`)
//!
//! ONE profiler per test binary: `dhat::Profiler` is process-global and panics
//! if two tests construct one concurrently.

#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

use std::sync::Arc;

use secrecy::SecretString;
use tickvault_common::config::DhanMarginGateConfig;
use tickvault_common::types::ExchangeSegment;
use tickvault_trading::oms::{MarginGate, MarginVerdict, OmsError, OrderApiClient, TokenProvider};
use tickvault_trading::risk::engine::RiskEngine;
use tickvault_trading::risk::tick_gap_tracker::{BackwardsJumpResult, TickGapTracker};

mod dhat_support;

/// Zero-allocation live `metrics::Recorder` so `metrics::counter!` / `gauge!`
/// macros execute their real key/label construction paths during DHAT windows.
struct ZeroAllocRecorder;

impl metrics::Recorder for ZeroAllocRecorder {
    fn describe_counter(
        &self,
        _: metrics::KeyName,
        _: Option<metrics::Unit>,
        _: metrics::SharedString,
    ) {
    }
    fn describe_gauge(
        &self,
        _: metrics::KeyName,
        _: Option<metrics::Unit>,
        _: metrics::SharedString,
    ) {
    }
    fn describe_histogram(
        &self,
        _: metrics::KeyName,
        _: Option<metrics::Unit>,
        _: metrics::SharedString,
    ) {
    }
    fn register_counter(&self, _: &metrics::Key, _: &metrics::Metadata<'_>) -> metrics::Counter {
        metrics::Counter::noop()
    }
    fn register_gauge(&self, _: &metrics::Key, _: &metrics::Metadata<'_>) -> metrics::Gauge {
        metrics::Gauge::noop()
    }
    fn register_histogram(
        &self,
        _: &metrics::Key,
        _: &metrics::Metadata<'_>,
    ) -> metrics::Histogram {
        metrics::Histogram::noop()
    }
}

struct UnusedTokens;

impl TokenProvider for UnusedTokens {
    fn get_access_token(&self) -> Result<SecretString, OmsError> {
        Err(OmsError::NoToken)
    }
}

#[test]
fn dhat_check_order_approved_zero_alloc() {
    metrics::set_global_recorder(ZeroAllocRecorder).expect("install ZeroAllocRecorder");

    // Pre-build MarginGate outside the profiler window.
    let api = Arc::new(OrderApiClient::new(
        reqwest::Client::new(),
        "https://api.dhan.co/v2".to_owned(),
        "100".to_owned(),
    ));
    let gate = MarginGate::new(
        api,
        Arc::new(UnusedTokens),
        "100".to_owned(),
        DhanMarginGateConfig::default(),
    );

    let _profiler = dhat::Profiler::builder().testing().build();

    let mut engine = RiskEngine::new(2.0, 100, 1_000_000.0);
    // Pre-warm: first fill and first mark allocate HashMap entries.
    engine.record_fill(1001, 10, 100.0, 25);
    engine.update_market_price(1001, 101.0);
    engine.record_fill_in_segment(2002, ExchangeSegment::NseFno, 5, 200.0, 25);
    engine.update_market_price_in_segment(2002, ExchangeSegment::NseFno, 205.0);

    // 1. RiskEngine::check_order (approved path)
    let (bytes, allocs) = dhat_support::measure_with_phantom_retry(
        0,
        0,
        || {},
        || {
            for _ in 0..1_000 {
                let result = engine.check_order(1001, 5);
                assert!(result.is_approved());
            }
        },
    );
    assert_eq!(
        (bytes, allocs),
        (0, 0),
        "check_order (approved) must be zero-alloc, got {bytes} B / {allocs} blocks"
    );

    // 2. RiskEngine::check_order_in_segment (composite approved path)
    let (bytes, allocs) = dhat_support::measure_with_phantom_retry(
        0,
        0,
        || {},
        || {
            for _ in 0..1_000 {
                let result = engine.check_order_in_segment(2002, ExchangeSegment::NseFno, 3);
                assert!(result.is_approved());
            }
        },
    );
    assert_eq!(
        (bytes, allocs),
        (0, 0),
        "check_order_in_segment (approved) must be zero-alloc, got {bytes} B / {allocs} blocks"
    );

    // 3. RiskEngine::record_fill_in_segment (steady-state add & reduce on pre-warmed key)
    let (bytes, allocs) = dhat_support::measure_with_phantom_retry(
        0,
        0,
        || {},
        || {
            for _ in 0..500 {
                engine.record_fill_in_segment(2002, ExchangeSegment::NseFno, 2, 202.0, 25);
                engine.record_fill_in_segment(2002, ExchangeSegment::NseFno, -2, 204.0, 25);
            }
        },
    );
    assert_eq!(
        (bytes, allocs),
        (0, 0),
        "record_fill_in_segment (steady-state) must be zero-alloc, got {bytes} B / {allocs} blocks"
    );

    // 4. RiskEngine::update_market_price_in_segment (valid mark + all 4 invalid-mark counter arms)
    let (bytes, allocs) = dhat_support::measure_with_phantom_retry(
        0,
        0,
        || {},
        || {
            for i in 0..250_u32 {
                let px = 205.0 + f64::from(i % 10) * 0.05;
                engine.update_market_price_in_segment(2002, ExchangeSegment::NseFno, px);
                engine.update_market_price_in_segment(2002, ExchangeSegment::NseFno, f64::NAN);
                engine.update_market_price_in_segment(2002, ExchangeSegment::NseFno, f64::INFINITY);
                engine.update_market_price_in_segment(2002, ExchangeSegment::NseFno, -1.0);
                engine.update_market_price_in_segment(2002, ExchangeSegment::NseFno, 1.0e12);
            }
        },
    );
    assert_eq!(
        (bytes, allocs),
        (0, 0),
        "update_market_price_in_segment must be zero-alloc, got {bytes} B / {allocs} blocks"
    );

    // 5. RiskEngine::evaluate_daily_loss_halt (steady-state non-halted)
    let (bytes, allocs) = dhat_support::measure_with_phantom_retry(
        0,
        0,
        || {},
        || {
            for _ in 0..1_000 {
                assert!(!engine.evaluate_daily_loss_halt());
            }
        },
    );
    assert_eq!(
        (bytes, allocs),
        (0, 0),
        "evaluate_daily_loss_halt must be zero-alloc, got {bytes} B / {allocs} blocks"
    );

    // 6. RiskEngine::total_unrealized_pnl (+ O(1) read accessors)
    let (bytes, allocs) = dhat_support::measure_with_phantom_retry(
        0,
        0,
        || {},
        || {
            for _ in 0..1_000 {
                let u = std::hint::black_box(engine.total_unrealized_pnl());
                assert!(u.is_finite());
                assert_eq!(
                    engine.net_lots_for_in_segment(2002, ExchangeSegment::NseFno),
                    5
                );
                assert_eq!(engine.net_lots_for_any_segment(2002), 5);
                assert!(
                    engine
                        .position_in_segment(2002, ExchangeSegment::NseFno)
                        .is_some()
                );
                assert_eq!(engine.open_position_count(), 2);
            }
        },
    );
    assert_eq!(
        (bytes, allocs),
        (0, 0),
        "total_unrealized_pnl & O(1) accessors must be zero-alloc, got {bytes} B / {allocs} blocks"
    );

    // 7. TickGapTracker bucketed backwards-jump metric path across all 4 SID buckets
    let mut tracker = TickGapTracker::new(16);
    const BUCKET_SIDS: [u64; 4] = [1_001, 50_000, 500_000, 5_000_000];
    for sid in BUCKET_SIDS {
        assert_eq!(
            tracker.detect_timestamp_backwards_jump(sid, 0, 1_700_000_100),
            BackwardsJumpResult::FirstSeen
        );
    }
    let (bytes, allocs) = dhat_support::measure_with_phantom_retry(
        0,
        0,
        || {},
        || {
            for _ in 0..250 {
                for sid in BUCKET_SIDS {
                    let res = tracker.detect_timestamp_backwards_jump(sid, 0, 1_700_000_090);
                    assert_eq!(
                        res,
                        BackwardsJumpResult::Backwards {
                            delta_secs: 10,
                            last_seen: 1_700_000_100,
                        }
                    );
                }
            }
        },
    );
    assert_eq!(
        (bytes, allocs),
        (0, 0),
        "TickGapTracker bucketed backwards-jump metric path must be zero-alloc, got {bytes} B / {allocs} blocks"
    );

    // 8. MarginGate::check_exit (static-literal verdict counter)
    let (bytes, allocs) = dhat_support::measure_with_phantom_retry(
        0,
        0,
        || {},
        || {
            for _ in 0..1_000 {
                assert_eq!(gate.check_exit(), MarginVerdict::ExitAlwaysAllowed);
            }
        },
    );
    assert_eq!(
        (bytes, allocs),
        (0, 0),
        "MarginGate::check_exit must be zero-alloc, got {bytes} B / {allocs} blocks"
    );
}
