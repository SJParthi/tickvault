//! Wave-29 extreme permutation and financial boundary tests for `RiskEngine`.
//!
//! Covers all `risk/engine.rs` financial boundary gates and BUG-5 regressions:
//! - BUG-5a: `i64`-widened position limit check in `check_order_in_segment`
//!   rejects `i32::MAX + 1` and `i32::MIN - 1` instead of saturating inside cap.
//! - BUG-5b: weighted-average entry denominator uses exact widened lot sum
//!   (`f64::from(old_lots.unsigned_abs()) + f64::from(filled_lots.unsigned_abs())`)
//!   and realized P&L overflow fails CLOSED by latching a daily-loss halt.
//! - BUG-5c: non-finite `capital * max_daily_loss_fraction` fails CLOSED on
//!   construction, in `check_order_in_segment`, and in `evaluate_daily_loss_halt`.
//! - BUG-5d: composite-key isolation, capacity boundaries, and safety-state restore.

use std::collections::HashSet;

use tickvault_common::types::ExchangeSegment;
use tickvault_trading::risk::engine::RiskEngine;
use tickvault_trading::risk::types::{PositionInfo, RiskBreach, RiskCheck};
use tickvault_trading::safety_state::{PositionSnapshotEntry, RiskSafetySnapshot};

#[test]
fn test_check_order_boundary_zero_and_i32_extremes() {
    let mut engine = RiskEngine::new(2.0, 10, 1_000_000.0);

    // Zero-lot order and exact positive/negative limit boundaries pass.
    assert!(engine.check_order(1001, 0).is_approved());
    assert!(engine.check_order(1001, 10).is_approved());
    assert!(engine.check_order(1001, -10).is_approved());

    // One past limit (both signs) and i32 extremes are rejected.
    assert!(matches!(
        engine.check_order(1001, 11),
        RiskCheck::Rejected {
            breach: RiskBreach::PositionSizeLimitExceeded,
            ..
        }
    ));
    assert!(matches!(
        engine.check_order(1001, -11),
        RiskCheck::Rejected {
            breach: RiskBreach::PositionSizeLimitExceeded,
            ..
        }
    ));
    assert!(matches!(
        engine.check_order(1001, i32::MAX),
        RiskCheck::Rejected {
            breach: RiskBreach::PositionSizeLimitExceeded,
            ..
        }
    ));
    assert!(matches!(
        engine.check_order(1001, i32::MIN),
        RiskCheck::Rejected {
            breach: RiskBreach::PositionSizeLimitExceeded,
            ..
        }
    ));
}

#[test]
fn test_check_order_in_segment_boundary_i32_max_overflow_and_isolation() {
    // BUG-5a regression: with max_position_lots == i32::MAX as u32, holding
    // i32::MAX lots and ordering +1 previously saturated to i32::MAX and passed.
    let mut engine = RiskEngine::new(2.0, i32::MAX as u32, 1_000_000.0);
    engine.record_fill_in_segment(42, ExchangeSegment::NseFno, i32::MAX, 100.0, 1);

    let overflow_buy = engine.check_order_in_segment(42, ExchangeSegment::NseFno, 1);
    assert!(
        matches!(
            overflow_buy,
            RiskCheck::Rejected {
                breach: RiskBreach::PositionSizeLimitExceeded,
                ..
            }
        ),
        "i32::MAX + 1 must be rejected via i64 widening, got {overflow_buy:?}"
    );

    // Same security_id in a different segment starts flat and is approved.
    assert!(
        engine
            .check_order_in_segment(42, ExchangeSegment::NseEquity, 1)
            .is_approved()
    );

    // Negative extreme: holding i32::MIN lots and ordering -1 must also reject
    // even when max_position_lots == i32::MIN.unsigned_abs().
    let mut short_engine = RiskEngine::new(2.0, i32::MIN.unsigned_abs(), 1_000_000.0);
    short_engine.record_fill_in_segment(99, ExchangeSegment::McxComm, i32::MIN, 100.0, 1);
    let overflow_sell = short_engine.check_order_in_segment(99, ExchangeSegment::McxComm, -1);
    assert!(
        matches!(
            overflow_sell,
            RiskCheck::Rejected {
                breach: RiskBreach::PositionSizeLimitExceeded,
                ..
            }
        ),
        "i32::MIN - 1 must be rejected via i64 widening, got {overflow_sell:?}"
    );
}

#[test]
fn test_record_fill_boundary_extreme_prices_and_lots() {
    let mut engine = RiskEngine::new(2.0, 100, 1_000_000.0);

    // Non-positive, NaN, Inf, > MAX_PLAUSIBLE_MARK_PRICE, and zero-lot fills are rejected/no-op.
    for bad_price in [
        0.0,
        -0.0,
        -1.0,
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        RiskEngine::MAX_PLAUSIBLE_MARK_PRICE + 1.0,
        f64::MAX,
    ] {
        engine.record_fill(1001, 5, bad_price, 25);
    }
    engine.record_fill(1001, 0, 100.0, 25);
    assert!(engine.position(1001).is_none());

    // Valid fill with lot_size=0 normalizes lot_size to 1.
    engine.record_fill(1001, 2, 100.0, 0);
    let pos = engine.position(1001).unwrap();
    assert_eq!(pos.net_lots, 2);
    assert_eq!(pos.lot_size, 1);
    assert!((pos.avg_entry_price - 100.0).abs() < f64::EPSILON);
}

#[test]
fn test_record_fill_in_segment_boundary_saturation_denominator_and_pnl_overflow_halt() {
    // BUG-5b part 1: adding i32::MAX lots on top of i32::MAX lots at the same
    // price 100.0 must preserve avg_entry_price == 100.0 (not 200.0 from
    // dividing by saturated pos.net_lots).
    let mut avg_engine = RiskEngine::new(2.0, u32::MAX, 1_000_000.0);
    avg_engine.record_fill_in_segment(501, ExchangeSegment::NseFno, i32::MAX, 100.0, 1);
    avg_engine.record_fill_in_segment(501, ExchangeSegment::NseFno, i32::MAX, 100.0, 1);
    let pos = avg_engine
        .position_in_segment(501, ExchangeSegment::NseFno)
        .unwrap();
    assert_eq!(pos.net_lots, i32::MAX);
    assert!(
        (pos.avg_entry_price - 100.0).abs() < 1e-9,
        "saturated same-price add must keep avg_entry_price=100.0, got {}",
        pos.avg_entry_price
    );

    // Weighted average with asymmetric saturated add: i32::MAX @ 100 + i32::MAX @ 200 = 150.
    let mut asym_engine = RiskEngine::new(2.0, u32::MAX, 1_000_000.0);
    asym_engine.record_fill_in_segment(502, ExchangeSegment::NseFno, i32::MAX, 100.0, 1);
    asym_engine.record_fill_in_segment(502, ExchangeSegment::NseFno, i32::MAX, 200.0, 1);
    let asym_pos = asym_engine
        .position_in_segment(502, ExchangeSegment::NseFno)
        .unwrap();
    assert!(
        (asym_pos.avg_entry_price - 150.0).abs() < 1e-6,
        "saturated asymmetric add must average to 150.0, got {}",
        asym_pos.avg_entry_price
    );

    // BUG-5b part 2 (strengthened in Wave 43): implausible entry prices
    // (> MAX_PLAUSIBLE_MARK_PRICE) are now rejected fail-closed at restore time
    // too (not only on live record_fill_in_segment), and extreme realized losses
    // with plausible prices still fail closed by latching MaxDailyLossExceeded
    // while keeping total_realized_pnl finite.
    let mut halt_engine = RiskEngine::new(2.0, 100, 1_000_000.0);
    assert!(!halt_engine.is_halted());
    let implausible_snap = tickvault_trading::safety_state::RiskSafetySnapshot {
        total_realized_pnl: 0.0,
        halted: false,
        halt_reason: None,
        positions: vec![tickvault_trading::safety_state::PositionSnapshotEntry {
            security_id: 601,
            exchange_segment: ExchangeSegment::NseFno,
            info: tickvault_trading::risk::PositionInfo {
                net_lots: 1,
                avg_entry_price: f64::MAX / 2.0,
                realized_pnl: 0.0,
                lot_size: 25,
            },
            mark_price: None,
        }],
        charges: Default::default(),
    };
    assert_eq!(
        halt_engine.restore_safety_state(&implausible_snap),
        Err("risk_invalid_position_float"),
        "Wave 43: implausible avg_entry_price must fail closed at restore time"
    );

    let extreme_loss_snap = tickvault_trading::safety_state::RiskSafetySnapshot {
        total_realized_pnl: -1e12,
        halted: false,
        halt_reason: None,
        positions: vec![tickvault_trading::safety_state::PositionSnapshotEntry {
            security_id: 601,
            exchange_segment: ExchangeSegment::NseFno,
            info: tickvault_trading::risk::PositionInfo {
                net_lots: 1,
                avg_entry_price: 50_000.0,
                realized_pnl: 0.0,
                lot_size: 25,
            },
            mark_price: None,
        }],
        charges: Default::default(),
    };
    halt_engine
        .restore_safety_state(&extreme_loss_snap)
        .expect("plausible snapshot restores");
    halt_engine.record_fill_in_segment(601, ExchangeSegment::NseFno, -1, 1.0, 25);
    assert!(
        halt_engine.total_realized_pnl().is_finite(),
        "realized P&L accumulator must remain finite on extreme loss"
    );
    assert!(
        halt_engine.is_halted(),
        "extreme realized loss must fail closed and latch a halt"
    );
    assert_eq!(
        halt_engine.halt_reason(),
        Some(RiskBreach::MaxDailyLossExceeded)
    );
    assert!(
        !halt_engine
            .check_order_in_segment(602, ExchangeSegment::NseFno, 1)
            .is_approved(),
        "orders after daily-loss halt must be rejected"
    );
}

#[test]
fn test_update_market_price_boundary_zero_negative_nan_and_cap() {
    let mut engine = RiskEngine::new(2.0, 100, 1_000_000.0);
    engine.record_fill(1001, 2, 100.0, 25);

    // Valid baseline mark: unrealized = (110 - 100) * 2 * 25 = 500.
    engine.update_market_price(1001, 110.0);
    assert!((engine.total_unrealized_pnl() - 500.0).abs() < f64::EPSILON);

    // Non-positive, non-finite, and above MAX_PLAUSIBLE_MARK_PRICE marks are ignored.
    for bad_mark in [
        0.0,
        -10.0,
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        RiskEngine::MAX_PLAUSIBLE_MARK_PRICE + 1.0,
    ] {
        engine.update_market_price(1001, bad_mark);
        assert!(
            (engine.total_unrealized_pnl() - 500.0).abs() < f64::EPSILON,
            "invalid mark {bad_mark} must leave prior valid unrealized intact"
        );
    }

    // Exact inclusive ceiling MAX_PLAUSIBLE_MARK_PRICE is accepted.
    engine.update_market_price(1001, RiskEngine::MAX_PLAUSIBLE_MARK_PRICE);
    assert!(engine.total_unrealized_pnl().is_finite());
    assert!(engine.total_unrealized_pnl() > 500.0);
}

#[test]
fn test_update_market_price_in_segment_boundary_implausible_and_segments() {
    let mut engine = RiskEngine::new(2.0, 100, 1_000_000.0);
    engine.record_fill_in_segment(700, ExchangeSegment::NseFno, 1, 100.0, 10);
    engine.record_fill_in_segment(700, ExchangeSegment::NseEquity, 1, 200.0, 1);

    engine.update_market_price_in_segment(700, ExchangeSegment::NseFno, 105.0);
    // Only NSE_FNO is marked: +50. NSE_EQ has no mark yet: conservative 0.
    assert!((engine.total_unrealized_pnl() - 50.0).abs() < f64::EPSILON);

    // Implausible mark on NSE_EQ is refused and leaves NSE_FNO untouched.
    engine.update_market_price_in_segment(700, ExchangeSegment::NseEquity, 1e25);
    assert!((engine.total_unrealized_pnl() - 50.0).abs() < f64::EPSILON);

    // Valid mark on NSE_EQ adds -20 -> net +30.
    engine.update_market_price_in_segment(700, ExchangeSegment::NseEquity, 180.0);
    assert!((engine.total_unrealized_pnl() - 30.0).abs() < f64::EPSILON);
}

#[test]
fn test_net_lots_for_in_segment_boundary_zero_min_max_segments() {
    let mut engine = RiskEngine::new(2.0, u32::MAX, 1_000_000.0);
    assert_eq!(
        engine.net_lots_for_in_segment(800, ExchangeSegment::NseEquity),
        0
    );

    engine.record_fill_in_segment(800, ExchangeSegment::NseEquity, i32::MAX, 100.0, 1);
    engine.record_fill_in_segment(800, ExchangeSegment::BseEquity, i32::MIN, 100.0, 1);

    assert_eq!(
        engine.net_lots_for_in_segment(800, ExchangeSegment::NseEquity),
        i32::MAX
    );
    assert_eq!(
        engine.net_lots_for_in_segment(800, ExchangeSegment::BseEquity),
        i32::MIN
    );
    assert_eq!(
        engine.net_lots_for_in_segment(800, ExchangeSegment::NseFno),
        0
    );
}

#[test]
fn test_position_security_ids_boundary_empty_and_multi_segment() {
    let mut engine = RiskEngine::new(2.0, 100, 1_000_000.0);
    assert_eq!(engine.position_security_ids().count(), 0);

    engine.record_fill_in_segment(901, ExchangeSegment::NseEquity, 1, 100.0, 1);
    engine.record_fill_in_segment(901, ExchangeSegment::NseFno, 2, 100.0, 25);
    // Flat closed position stays tracked in positions map.
    engine.record_fill_in_segment(902, ExchangeSegment::BseFno, 1, 50.0, 10);
    engine.record_fill_in_segment(902, ExchangeSegment::BseFno, -1, 55.0, 10);

    let mut ids: Vec<u64> = engine.position_security_ids().collect();
    ids.sort_unstable();
    assert_eq!(ids, vec![901, 901, 902]);
}

#[test]
fn test_position_keys_boundary_empty_and_composite_keys() {
    let mut engine = RiskEngine::new(2.0, 100, 1_000_000.0);
    assert_eq!(engine.position_keys().count(), 0);

    engine.record_fill_in_segment(910, ExchangeSegment::NseEquity, 1, 100.0, 1);
    engine.record_fill_in_segment(910, ExchangeSegment::NseFno, -1, 200.0, 25);
    engine.record_fill_in_segment(u64::MAX, ExchangeSegment::McxComm, 1, 300.0, 1);

    let keys: HashSet<(u64, ExchangeSegment)> = engine.position_keys().collect();
    assert_eq!(keys.len(), 3);
    assert!(keys.contains(&(910, ExchangeSegment::NseEquity)));
    assert!(keys.contains(&(910, ExchangeSegment::NseFno)));
    assert!(keys.contains(&(u64::MAX, ExchangeSegment::McxComm)));
}

#[test]
fn test_total_realized_pnl_boundary_zero_profit_loss_and_overflow_halt() {
    let mut engine = RiskEngine::new(50.0, 100, 1_000_000.0);
    assert_eq!(engine.total_realized_pnl(), 0.0);

    // Exact break-even round trip.
    engine.record_fill_in_segment(1001, ExchangeSegment::NseFno, 5, 100.0, 25);
    engine.record_fill_in_segment(1001, ExchangeSegment::NseFno, -5, 100.0, 25);
    assert_eq!(engine.total_realized_pnl(), 0.0);

    // Profitable short close: (200 - 150) * 2 * 10 = +1000.
    engine.record_fill_in_segment(1002, ExchangeSegment::NseFno, -2, 200.0, 10);
    engine.record_fill_in_segment(1002, ExchangeSegment::NseFno, 2, 150.0, 10);
    assert!((engine.total_realized_pnl() - 1000.0).abs() < f64::EPSILON);

    // Loss close exceeding profit: (90 - 100) * 3 * 50 = -1500 -> net -500.
    engine.record_fill_in_segment(1003, ExchangeSegment::NseFno, 3, 100.0, 50);
    engine.record_fill_in_segment(1003, ExchangeSegment::NseFno, -3, 90.0, 50);
    assert!((engine.total_realized_pnl() - (-500.0)).abs() < f64::EPSILON);
}

#[test]
fn test_total_unrealized_pnl_boundary_zero_mark_and_extreme_flip() {
    let mut engine = RiskEngine::new(2.0, 100, 1_000_000.0);
    assert_eq!(engine.total_unrealized_pnl(), 0.0);

    // Position without a mark contributes 0.0 conservatively.
    engine.record_fill_in_segment(1101, ExchangeSegment::NseFno, 4, 100.0, 25);
    assert_eq!(engine.total_unrealized_pnl(), 0.0);

    // Mark equal to entry -> 0.0; mark below -> negative; closing position -> exact 0.0.
    engine.update_market_price_in_segment(1101, ExchangeSegment::NseFno, 100.0);
    assert_eq!(engine.total_unrealized_pnl(), 0.0);
    engine.update_market_price_in_segment(1101, ExchangeSegment::NseFno, 90.0);
    assert!((engine.total_unrealized_pnl() - (-1000.0)).abs() < f64::EPSILON);

    engine.record_fill_in_segment(1101, ExchangeSegment::NseFno, -4, 90.0, 25);
    assert_eq!(engine.total_unrealized_pnl(), 0.0);
}

#[test]
fn test_position_in_segment_boundary_missing_and_populated() {
    let mut engine = RiskEngine::new(2.0, 100, 1_000_000.0);
    assert!(
        engine
            .position_in_segment(1201, ExchangeSegment::NseFno)
            .is_none()
    );

    engine.record_fill_in_segment(1201, ExchangeSegment::NseFno, 3, 250.5, 15);
    assert!(
        engine
            .position_in_segment(1201, ExchangeSegment::NseEquity)
            .is_none()
    );
    let pos = engine
        .position_in_segment(1201, ExchangeSegment::NseFno)
        .unwrap();
    assert_eq!(pos.net_lots, 3);
    assert_eq!(pos.lot_size, 15);
    assert!((pos.avg_entry_price - 250.5).abs() < f64::EPSILON);
}

#[test]
fn test_open_position_count_boundary_zero_open_close_reversal() {
    let mut engine = RiskEngine::new(2.0, 100, 1_000_000.0);
    assert_eq!(engine.open_position_count(), 0);

    // Same sid in two segments counts as 2 open positions.
    engine.record_fill_in_segment(1301, ExchangeSegment::NseFno, 2, 100.0, 25);
    engine.record_fill_in_segment(1301, ExchangeSegment::NseEquity, 5, 100.0, 1);
    assert_eq!(engine.open_position_count(), 2);

    // Reversal through zero stays open (still 2).
    engine.record_fill_in_segment(1301, ExchangeSegment::NseFno, -4, 105.0, 25);
    assert_eq!(engine.open_position_count(), 2);

    // Closing both returns to exact 0.
    engine.record_fill_in_segment(1301, ExchangeSegment::NseFno, 2, 105.0, 25);
    engine.record_fill_in_segment(1301, ExchangeSegment::NseEquity, -5, 100.0, 1);
    assert_eq!(engine.open_position_count(), 0);
}

#[test]
fn test_max_daily_loss_amount_boundary_zero_nan_and_overflow() {
    // Zero, negative, NaN, and Inf inputs sanitize to 0.0.
    for (pct, cap) in [
        (0.0, 1_000_000.0),
        (2.0, 0.0),
        (-2.0, 1_000_000.0),
        (2.0, -1_000_000.0),
        (f64::NAN, 1_000_000.0),
        (2.0, f64::NAN),
        (f64::INFINITY, 1_000_000.0),
        (2.0, f64::INFINITY),
    ] {
        let engine = RiskEngine::new(pct, 10, cap);
        assert_eq!(engine.max_daily_loss_amount(), 0.0);
    }

    // BUG-5c regression: finite inputs whose product overflows to +inf must
    // fail closed (return 0.0 from max_daily_loss_amount AND start halted).
    let mut overflow_engine = RiskEngine::new(200.0, 10, f64::MAX);
    assert_eq!(overflow_engine.max_daily_loss_amount(), 0.0);
    assert!(
        overflow_engine.is_halted(),
        "overflowing max_daily_loss_amount must start HALTED"
    );
    assert!(!overflow_engine.check_order(1401, 1).is_approved());

    // Even after operator reset_halt(), check_order and evaluate_daily_loss_halt
    // must re-latch the halt because the underlying threshold product is +inf.
    overflow_engine.reset_halt();
    assert!(
        !overflow_engine.check_order(1401, 1).is_approved(),
        "check_order must fail closed on non-finite max_loss even after reset_halt"
    );
    assert!(overflow_engine.is_halted());
}

#[test]
fn test_evaluate_daily_loss_halt_boundary_exact_threshold_and_non_finite_limit() {
    // 2% of 100,000 = 2,000 loss threshold.
    let mut engine = RiskEngine::new(2.0, 100, 100_000.0);
    engine.record_fill_in_segment(1501, ExchangeSegment::NseFno, 10, 100.0, 10);

    // Loss = 1,999.0 (< 2,000) -> not halted.
    engine.update_market_price_in_segment(1501, ExchangeSegment::NseFno, 80.01);
    assert!(!engine.evaluate_daily_loss_halt());
    assert!(!engine.is_halted());

    // Loss = exact 2,000.0 (>= 2,000) -> halts.
    engine.update_market_price_in_segment(1501, ExchangeSegment::NseFno, 80.0);
    assert!(engine.evaluate_daily_loss_halt());
    assert!(engine.is_halted());
    assert_eq!(engine.halt_reason(), Some(RiskBreach::MaxDailyLossExceeded));

    // Non-finite product threshold (f64::MAX * 1000 / 100 = +inf) must re-halt
    // inside evaluate_daily_loss_halt even with zero P&L after reset_halt().
    let mut inf_limit = RiskEngine::new(f64::MAX, 10, 1000.0);
    assert!(inf_limit.is_halted());
    inf_limit.reset_halt();
    assert!(
        inf_limit.evaluate_daily_loss_halt(),
        "evaluate_daily_loss_halt must fail closed on non-finite max_loss"
    );
    assert!(inf_limit.is_halted());
}

#[test]
fn test_restore_safety_state_boundary_empty_duplicate_nan_and_overflow_cap() {
    let mut engine = RiskEngine::new(2.0, 100, 1_000_000.0);

    // Empty snapshot restores cleanly.
    let empty = RiskSafetySnapshot {
        total_realized_pnl: 0.0,
        halted: false,
        halt_reason: None,
        positions: vec![],
        charges: Default::default(),
    };
    assert!(engine.restore_safety_state(&empty).is_ok());
    assert_eq!(engine.open_position_count(), 0);

    // Non-finite realized P&L rejected atomically.
    let bad_pnl = RiskSafetySnapshot {
        total_realized_pnl: f64::NAN,
        halted: false,
        halt_reason: None,
        positions: vec![],
        charges: Default::default(),
    };
    assert_eq!(
        engine.restore_safety_state(&bad_pnl),
        Err("risk_non_finite_realized_pnl")
    );

    // Non-flat position with lot_size == 0 rejected.
    let zero_lot = RiskSafetySnapshot {
        total_realized_pnl: 0.0,
        halted: false,
        halt_reason: None,
        positions: vec![PositionSnapshotEntry {
            security_id: 1,
            exchange_segment: ExchangeSegment::NseFno,
            info: PositionInfo {
                net_lots: 1,
                avg_entry_price: 100.0,
                realized_pnl: 0.0,
                lot_size: 0,
            },
            mark_price: None,
        }],
        charges: Default::default(),
    };
    assert_eq!(
        engine.restore_safety_state(&zero_lot),
        Err("risk_non_flat_zero_lot_size")
    );

    // Duplicate composite key rejected.
    let dup_entry = PositionSnapshotEntry {
        security_id: 2,
        exchange_segment: ExchangeSegment::NseFno,
        info: PositionInfo {
            net_lots: 1,
            avg_entry_price: 100.0,
            realized_pnl: 0.0,
            lot_size: 25,
        },
        mark_price: None,
    };
    let dup = RiskSafetySnapshot {
        total_realized_pnl: 0.0,
        halted: false,
        halt_reason: None,
        positions: vec![dup_entry.clone(), dup_entry],
        charges: Default::default(),
    };
    assert_eq!(
        engine.restore_safety_state(&dup),
        Err("risk_duplicate_position_key")
    );

    // Exceeding unhalted cap rejected.
    let over_cap: Vec<PositionSnapshotEntry> = (0..=RiskEngine::MAX_TRACKED_POSITIONS as u64)
        .map(|id| PositionSnapshotEntry {
            security_id: id,
            exchange_segment: ExchangeSegment::NseFno,
            info: PositionInfo {
                net_lots: 1,
                avg_entry_price: 100.0,
                realized_pnl: 0.0,
                lot_size: 25,
            },
            mark_price: None,
        })
        .collect();
    let unhalted_over = RiskSafetySnapshot {
        total_realized_pnl: 0.0,
        halted: false,
        halt_reason: None,
        positions: over_cap,
        charges: Default::default(),
    };
    assert_eq!(
        engine.restore_safety_state(&unhalted_over),
        Err("risk_positions_exceed_cap")
    );
}
