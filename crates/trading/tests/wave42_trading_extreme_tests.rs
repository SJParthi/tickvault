//! Wave 42 Lane 2 (`W42-2`) extreme permutation integration tests across
//! `brutex_host`, `charges`, `risk`, `safety_state`, `oms`, and `in_mem`.

use chrono::{Datelike, NaiveDate};
use tickvault_common::moneyness::OptionLeg;
use tickvault_common::types::ExchangeSegment;
use tickvault_trading::brutex_host::InstrumentKey;
use tickvault_trading::brutex_host::engine::Side;
use tickvault_trading::brutex_host::live_candles::{
    ClosedBars, LiveCandleBook, TickVerdict, TradeVolume,
};
use tickvault_trading::brutex_host::price_limits::{
    RecentTrades, RecentTradesCheck, RecentTradesRule,
};
use tickvault_trading::brutex_host::session_grid::SessionSpan;
use tickvault_trading::brutex_host::strike_rule::{
    ContractRule, LegQuote, ListedLeg, RuleLimits, RuleRefusal, StrikeLadder, StrikeRule,
};
use tickvault_trading::brutex_host::worst_fill::MAX_PRICE_PAISE;
use tickvault_trading::oms::rate_limiter::OrderBudget;
use tickvault_trading::risk::{PositionInfo, RiskBreach, RiskEngine};
use tickvault_trading::safety_state::{
    OmsSafetySnapshot, PositionSnapshotEntry, RiskSafetySnapshot, SAFETY_STATE_SCHEMA_VERSION,
    SafetyLoadOutcome, SafetyStateWriter, TradingSafetyState, load_safety_state,
};

#[test]
fn test_wave42_live_candles_muhurat_open_sod_and_stale_open_last_secs() {
    let key = InstrumentKey {
        security_id: 91001,
        exchange_segment: 2,
    };
    // Evening Muhurat session: 18:00:00 (64_800) to 19:30:00 (70_200) IST.
    let muhurat = SessionSpan::new(64_800, 70_200).expect("valid Muhurat span");
    let mut book =
        LiveCandleBook::configure_in_session(&[key], &[60], muhurat).expect("configure book");
    let mut out = ClosedBars::with_capacity(16);

    let day_base: u32 = 20_500 * 86_400;
    let open_sec = day_base + 64_800; // 18:00:00 IST

    // First trade at 18:00:05 with first_session_delta = 500 vs delta = 100.
    // Because market_open comes from frame.span.open_sod() (64_800), this IS the
    // first session bucket and must credit first_session_delta (500)!
    let v1 = book.on_trade(
        key,
        open_sec + 5,
        i64::from(open_sec + 5) * 1_000_000_000,
        210.0,
        TradeVolume {
            delta: 100,
            first_session_delta: 500,
            stale: false,
            restart: false,
        },
        &mut out,
    );
    assert_eq!(v1, TickVerdict::Accepted { late_frames: 0 });

    // Close the 18:00:00..18:01:00 bucket via on_clock past 18:01:01.
    book.on_clock(i64::from(open_sec + 61) * 1_000_000_000, &mut out);
    assert_eq!(out.bars().len(), 1);
    assert_eq!(
        out.bars()[0].volume,
        500,
        "Muhurat first session bucket must derive market_open from frame.span.open_sod()"
    );
    out.clear();

    // Part B: Opening a new bucket (18:01:00..18:02:00) on a STALE packet must
    // set last_exchange_secs = i64::MIN so a subsequent non-stale tick with an
    // earlier exchange second inside the same bucket STILL moves close!
    let b2_start = open_sec + 60;
    let v_stale = book.on_trade(
        key,
        b2_start + 30,
        i64::from(b2_start + 30) * 1_000_000_000,
        220.0,
        TradeVolume {
            delta: 0,
            first_session_delta: 0,
            stale: true,
            restart: false,
        },
        &mut out,
    );
    assert_eq!(v_stale, TickVerdict::Accepted { late_frames: 0 });

    // Live tick inside the same bucket with an earlier exchange second (b2_start + 10 < b2_start + 30)
    // and price 215.0: must supersede the stale opener and set close = 215.0!
    let v_live = book.on_trade(
        key,
        b2_start + 10,
        i64::from(b2_start + 31) * 1_000_000_000,
        215.0,
        TradeVolume {
            delta: 75,
            first_session_delta: 75,
            stale: false,
            restart: false,
        },
        &mut out,
    );
    assert_eq!(v_live, TickVerdict::Accepted { late_frames: 0 });

    book.on_clock(i64::from(b2_start + 61) * 1_000_000_000, &mut out);
    assert_eq!(out.bars().len(), 1);
    let b2 = &out.bars()[0];
    assert!(
        (b2.close - 215.0).abs() < 1e-6,
        "stale-opened bucket must not block live tick close update, got {}",
        b2.close
    );
    assert_eq!(b2.volume, 75);
}

#[test]
fn test_wave42_strike_rule_negative_age_and_premium_index_unlisted_tie() {
    let limits = RuleLimits {
        max_price_age_secs: 30,
        max_spread_bps: 500,
    };
    let rule = ContractRule {
        leg: OptionLeg::Ce,
        strike: StrikeRule::Premium {
            target_paise: 10_000,
            max_miss_paise: 5_000,
        },
    };

    // Ladder with 4 rungs:
    //   24000: CE id=101
    //   24050: CE id=102
    //   24100: PE-only (CE unlisted!)
    //   24150: CE id=104
    let ladder = StrikeLadder::new(
        "NIFTY",
        2,
        20260430,
        [
            ListedLeg {
                strike_paise: 2_400_000,
                leg: OptionLeg::Ce,
                security_id: Some(101),
            },
            ListedLeg {
                strike_paise: 2_405_000,
                leg: OptionLeg::Ce,
                security_id: Some(102),
            },
            ListedLeg {
                strike_paise: 2_410_000,
                leg: OptionLeg::Pe,
                security_id: Some(203),
            },
            ListedLeg {
                strike_paise: 2_415_000,
                leg: OptionLeg::Ce,
                security_id: Some(104),
            },
        ],
    )
    .expect("valid ladder");

    // 1. Negative age_secs (-1, i64::MIN) must be rejected as unusable quote!
    let res_neg = ladder.pick(&rule, true, 2_405_000, &limits, |k| match k.security_id {
        101 => Some(LegQuote {
            bid_paise: 10_000,
            ask_paise: 10_000,
            age_secs: -1,
        }),
        102 => Some(LegQuote {
            bid_paise: 10_000,
            ask_paise: 10_000,
            age_secs: i64::MIN,
        }),
        104 => Some(LegQuote {
            bid_paise: 10_000,
            ask_paise: 10_000,
            age_secs: -5,
        }),
        _ => None,
    });
    assert_eq!(
        res_neg,
        Err(RuleRefusal::NoPremiumNearTarget),
        "negative age_secs quotes must never be treated as usable"
    );

    // 2. When best strike 24050 (id=102) hits EXACT target (p == target = 10_000),
    // tie-breaking takes the higher listed CE strike (id=104, skipping PE-only 24100!).
    // If id=104 has no usable price, pick MUST refuse with NearerStrikeUnpriced.
    let res_tie_unpriced = ladder.pick(&rule, true, 2_405_000, &limits, |k| match k.security_id {
        101 => Some(LegQuote {
            bid_paise: 12_000,
            ask_paise: 12_000,
            age_secs: 1,
        }),
        102 => Some(LegQuote {
            bid_paise: 10_000,
            ask_paise: 10_000,
            age_secs: 1,
        }),
        104 => None,
        _ => None,
    });
    assert_eq!(
        res_tie_unpriced,
        Err(RuleRefusal::NearerStrikeUnpriced),
        "p == target must check next listed CE rung (skipping unlisted PE-only rung) for a tie"
    );

    // 3. Once the next listed CE rung (id=104) IS priced cleanly away from target,
    // skipping the PE-only rung 24100 lets id=102 win deterministically!
    let res_ok = ladder
        .pick(&rule, true, 2_405_000, &limits, |k| match k.security_id {
            101 => Some(LegQuote {
                bid_paise: 12_000,
                ask_paise: 12_000,
                age_secs: 1,
            }),
            102 => Some(LegQuote {
                bid_paise: 10_000,
                ask_paise: 10_000,
                age_secs: 1,
            }),
            104 => Some(LegQuote {
                bid_paise: 7_000,
                ask_paise: 7_000,
                age_secs: 1,
            }),
            _ => None,
        })
        .expect("must pick 24050 CE once next listed CE rung is priced");
    assert_eq!(res_ok.key.security_id, 102);
    assert_eq!(res_ok.strike_paise, 2_405_000);
}

#[test]
fn test_wave42_recent_trades_extreme_inputs_and_safety_state_file_roundtrip() {
    let rule = RecentTradesRule::checked(5_000, 2_000, 4_000).expect("valid rule");
    let mut ring = RecentTrades::empty();
    // Boundary rejection matrix.
    for (sec, hi, lo) in [
        (i64::MIN, 10_000, 10_000),
        (500, 10_000, 0),
        (501, 10_000, -1),
        (502, 9_999, 10_000),
        (503, MAX_PRICE_PAISE + 1, 10_000),
    ] {
        ring.push_second(sec, hi, lo);
    }
    assert_eq!(
        ring.check(&rule, Side::Buy, 10_000, 535),
        RecentTradesCheck::Unknown
    );
    // Exact upper boundary MAX_PRICE_PAISE is accepted cleanly once 30s settled.
    ring.push_second(504, MAX_PRICE_PAISE, MAX_PRICE_PAISE);
    assert_eq!(
        ring.check(&rule, Side::Sell, MAX_PRICE_PAISE, 535),
        RecentTradesCheck::Allowed
    );

    // End-to-end safety_state disk persistence check for Wave 42 #7.
    let path = std::env::temp_dir().join(format!(
        "wave42_safety_state_{}_{}.json",
        std::process::id(),
        20261225
    ));
    let _ = std::fs::remove_file(&path);
    let day = NaiveDate::from_ymd_opt(2026, 4, 15).expect("date");
    let ordinal = i64::from(day.num_days_from_ce());

    let bad_state = TradingSafetyState {
        schema_version: SAFETY_STATE_SCHEMA_VERSION,
        ist_day_ordinal: ordinal,
        reset_epoch: ordinal,
        saved_at_epoch_secs: 1_796_200_000,
        risk: RiskSafetySnapshot {
            total_realized_pnl: 0.0,
            halted: false,
            halt_reason: None,
            positions: vec![PositionSnapshotEntry {
                security_id: 77777,
                exchange_segment: ExchangeSegment::NseFno,
                info: PositionInfo {
                    net_lots: 1,
                    avg_entry_price: 0.0, // illegal for non-flat position!
                    realized_pnl: 0.0,
                    lot_size: 75,
                },
                mark_price: Some(100.0),
            }],
            charges: Default::default(),
        },
        oms: OmsSafetySnapshot {
            order_budget: OrderBudget::new().snapshot(),
            paper_order_counter: 0,
            halt: None,
            active_orders: vec![],
            order_no_aliases: vec![],
            multi_slice_correlations: vec![],
            booked_baselines: Vec::new(),
        },
    };
    // 1. SafetyStateWriter itself refuses to persist a semantically invalid checkpoint.
    {
        let writer = SafetyStateWriter::spawn(path.clone()).expect("spawn writer");
        writer.publish(bad_state.clone());
    }
    assert_eq!(
        load_safety_state(&path),
        SafetyLoadOutcome::Absent,
        "SafetyStateWriter must refuse to write invalid zero avg_entry_price state"
    );

    // 2. Even if an attacker/corrupt file on disk has a valid SHA-256 frame for bad_state,
    // load_safety_state must classify it as Corrupt due to non-positive avg_entry_price.
    {
        use sha2::{Digest, Sha256};
        let payload = serde_json::to_string(&bad_state).expect("json");
        let digest = Sha256::digest(payload.as_bytes());
        let mut hex = String::with_capacity(64);
        for b in digest {
            use std::fmt::Write as _;
            let _ = write!(hex, "{b:02x}");
        }
        let framed = format!("TVSAFETY1 {hex}\n{payload}\n");
        std::fs::write(&path, framed.as_bytes()).expect("write framed corrupt state");
    }
    match load_safety_state(&path) {
        SafetyLoadOutcome::Corrupt { reason } => {
            assert!(
                reason.contains("avg_entry_price"),
                "expected avg_entry_price rejection, got: {reason}"
            );
        }
        other => panic!("expected Corrupt outcome for zero avg_entry_price, got {other:?}"),
    }
    let _ = std::fs::remove_file(&path);

    // 3. Valid breaching state persists + loads cleanly AND halts RiskEngine immediately on restore!
    let mut valid_breach = bad_state;
    valid_breach.risk.total_realized_pnl = -25_000.0;
    valid_breach.risk.positions[0].info.avg_entry_price = 100.0;
    {
        let writer = SafetyStateWriter::spawn(path.clone()).expect("spawn writer");
        writer.publish(valid_breach);
    }
    let loaded = match load_safety_state(&path) {
        SafetyLoadOutcome::Loaded(s) => s,
        other => panic!("expected Loaded, got {other:?}"),
    };
    let _ = std::fs::remove_file(&path);
    let mut engine = RiskEngine::new(2.0, 100, 1_000_000.0);
    engine
        .restore_safety_state(&loaded.risk)
        .expect("restore valid state");
    assert!(engine.is_halted());
    assert_eq!(engine.halt_reason(), Some(RiskBreach::MaxDailyLossExceeded));
}

#[test]
fn test_wave42_redteam_oversized_position_partial_exits_allowed() {
    use tickvault_trading::risk::RiskCheck;

    // Max position limit is 5 lots, but an oversized 12-lot long position exists
    // (e.g. tightened limit across restart, late fill, or manual account fill).
    let mut engine = RiskEngine::new(5.0, 5, 1_000_000.0);
    engine.record_fill_in_segment(60001, ExchangeSegment::NseFno, 12, 100.0, 75);

    // Partial / freeze-sliced exit of -4 lots leaves +8 lots (still > max 5),
    // yet strictly shrinks exposure (+12 -> +8) and MUST be Approved!
    assert_eq!(
        engine.check_order_in_segment(60001, ExchangeSegment::NseFno, -4),
        RiskCheck::Approved,
        "partial risk-reducing exit from oversized long must never be trapped"
    );
    // Full exit to flat (+12 -> 0) also Approved.
    assert_eq!(
        engine.check_order_in_segment(60001, ExchangeSegment::NseFno, -12),
        RiskCheck::Approved
    );
    // Adding exposure (+12 -> +13) or reversing past flat (+12 -> -6) MUST still be rejected!
    assert!(matches!(
        engine.check_order_in_segment(60001, ExchangeSegment::NseFno, 1),
        RiskCheck::Rejected {
            breach: RiskBreach::PositionSizeLimitExceeded,
            ..
        }
    ));
    assert!(matches!(
        engine.check_order_in_segment(60001, ExchangeSegment::NseFno, -18),
        RiskCheck::Rejected {
            breach: RiskBreach::PositionSizeLimitExceeded,
            ..
        }
    ));

    // Symmetric check for an oversized short position (-12 lots, max 5).
    let mut short_engine = RiskEngine::new(5.0, 5, 1_000_000.0);
    short_engine.record_fill_in_segment(60002, ExchangeSegment::NseFno, -12, 100.0, 75);
    assert_eq!(
        short_engine.check_order_in_segment(60002, ExchangeSegment::NseFno, 4),
        RiskCheck::Approved,
        "partial risk-reducing buy-to-cover from oversized short must never be trapped"
    );
    assert!(matches!(
        short_engine.check_order_in_segment(60002, ExchangeSegment::NseFno, -1),
        RiskCheck::Rejected {
            breach: RiskBreach::PositionSizeLimitExceeded,
            ..
        }
    ));
}

#[test]
fn test_wave42_redteam_worst_fill_one_tick_expiry_option_sell_exit() {
    use tickvault_trading::brutex_host::worst_fill::{
        BookAtDecision, FillParams, FillRefusal, FillSchedule, SecondBar, worst_fill,
    };

    const DECISION: i64 = 1_796_200_000;
    let bar = |sec: i64, hi: i64, lo: i64, vol: u64| SecondBar {
        sec,
        high_paise: hi,
        low_paise: lo,
        volume: vol,
    };

    // 1. Expiry-day long option trading at Rs 0.05 (5 paise = 1 tick):
    // Sell exit must floor at tick (5 paise) instead of 5 - 5 = 0 -> AdjustedPriceOutOfRange!
    let mut p = FillParams::new(Side::Sell, 75, 5, DECISION, 5);
    p.tick_paise = 5;
    p.participation_bps = 10_000;
    let db = bar(DECISION, 5, 5, 1_000);
    let secs = [bar(DECISION + 1, 5, 5, 1_000)];
    let mut out = FillSchedule::with_capacity(8);
    let summary = worst_fill(&p, &db, &secs, None, &mut out)
        .expect("Rs 0.05 expiry-day option Sell exit must fill at tick floor (5 paise)");
    assert_eq!(summary.filled_qty, 75);
    assert_eq!(summary.vwap_paise, Some(5));
    assert_eq!(out.slices().len(), 1);
    assert_eq!(out.slices()[0].price_paise, 5);

    // 2. Exhausted depth book at Rs 0.05 / Rs 0.10 Sell also floors at 1 tick (5 paise).
    let book = BookAtDecision {
        best_paise: 5,
        best_qty: 25,
        levels: &[],
    };
    let mut out_book = FillSchedule::with_capacity(8);
    let summary_book = worst_fill(&p, &db, &secs, Some(&book), &mut out_book)
        .expect("exhausted depth book at 1 tick must still floor Sell at 5 paise");
    assert_eq!(summary_book.filled_qty, 75);
    assert_eq!(summary_book.vwap_paise, Some(5));

    // 3. Sub-tick bar price (price < tick, e.g. 4 paise with tick = 5) MUST still be refused!
    let sub_tick_secs = [bar(DECISION + 1, 5, 4, 1_000)];
    let mut out_sub = FillSchedule::with_capacity(8);
    assert_eq!(
        worst_fill(&p, &db, &sub_tick_secs, None, &mut out_sub),
        Err(FillRefusal::AdjustedPriceOutOfRange),
        "sub-tick price (< tick) must still be refused"
    );
    assert!(out_sub.slices().is_empty());
}
