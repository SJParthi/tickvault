//! Fees on every paper fill (`[charges]`, feature item 31, 2026-12-24).
//!
//! [`arm`] gives the order runtime's risk engine its checked price list and
//! says once, in the log, which rates are missing, unconfirmed or old.
//! [`book_fill`] books each fill's fees right after the risk engine recorded
//! it, on the one task that owns both. [`leg_columns`] puts them beside the
//! contract's profit in `order_leg_pnl`.
//!
//! Paper only. With `net_loss_stop` off (the default) nothing here changes
//! what any order does: it only counts, stores and shows.
//!
//! # Complexity
//!
//! Per fill and per marked second of a held contract, never per tick; O(1)
//! (see `tickvault_trading::charges`).

use chrono::{FixedOffset, NaiveDate, Utc};
use tickvault_common::charges_config::ChargesConfig;
use tickvault_common::constants::IST_UTC_OFFSET_SECONDS;
use tickvault_common::error_code::ErrorCode;
use tickvault_common::types::ExchangeSegment;
use tickvault_storage::candle_contract_labels::candle_contract_labels;
use tickvault_storage::order_leg_pnl_persistence::{LegChargeColumns, LegFillCharge};
use tickvault_trading::charges::ledger::{ChargeLedger, ChargedFill, FillOutcome};
use tickvault_trading::charges::rates::{ChargeRefusal, check_cards, rate_warnings};
use tickvault_trading::oms::FillEvent;
use tickvault_trading::risk::engine::RiskEngine;
use tracing::{info, warn};

use crate::expiry_scope_check::parse_contract_label;

const PAISE_PER_RUPEE: f64 = 100.0;
/// The largest whole number an `f64` still holds exactly, in paise.
const MAX_EXACT_PAISE: f64 = 9_007_199_254_740_992.0;

fn today_ist() -> Option<NaiveDate> {
    let ist = FixedOffset::east_opt(IST_UTC_OFFSET_SECONDS)?;
    Some(Utc::now().with_timezone(&ist).date_naive())
}

/// Gives `risk` its charge books when `[charges] enabled`. A bad, missing or
/// old rate is one log line; it never stops the runtime. Cold, once a start.
pub fn arm(risk: &mut RiskEngine, cfg: &ChargesConfig) {
    if !cfg.enabled {
        info!("paper order charges are OFF ([charges] enabled = false)");
        return;
    }
    let (cards, mut notes) = check_cards(cfg);
    if let Some(today) = today_ist() {
        notes.extend(rate_warnings(&cards, cfg.stale_after_days, today));
    }
    for note in &notes {
        warn!(
            code = ErrorCode::RiskGapPositionPnl.code_str(),
            source = "charge_rates_need_a_look",
            "RISK-GAP-02: paper order charges: {note}. Confirm it against the exchange and \
             broker fee pages, then update [charges] in the config"
        );
    }
    info!(
        cards = cards.len(),
        needs_a_look = notes.len(),
        net_loss_stop = cfg.net_loss_stop,
        "paper order charges are ON (paper only)"
    );
    risk.set_charge_ledger(ChargeLedger::new(cards, cfg.net_loss_stop));
}

/// Premium value of a fill, whole paise. `None` unless it is a positive
/// number an `f64` holds exactly to the paisa. O(1).
fn fill_value_paise(avg_price: f64, units: i64) -> Option<i64> {
    // Units are at most i32 lots x u32 lot size.
    // APPROVED: a value past 2^53 paise is refused just below, so no digit is lost silently.
    #[allow(clippy::cast_precision_loss)]
    let value = (avg_price * PAISE_PER_RUPEE * units as f64).round();
    if !value.is_finite() || !(1.0..MAX_EXACT_PAISE).contains(&value) {
        return None;
    }
    // APPROVED: whole, finite and inside (0, 2^53) by the check above.
    #[allow(clippy::cast_possible_truncation)]
    Some(value as i64)
}

/// Whether the day's contract list names `(security_id, segment)` as an
/// option (`...-CE` / `...-PE`). A future or an unknown contract is not one.
/// One hash probe and one short name parse, per fill.
fn is_known_option(security_id: u64, segment: ExchangeSegment) -> bool {
    let Ok(id) = i64::try_from(security_id) else {
        return false;
    };
    candle_contract_labels()
        .get(&(id, segment.as_str()))
        .is_some_and(|name| names_an_option(name))
}

fn names_an_option(name: &str) -> bool {
    parse_contract_label(name).is_some()
}

/// Books the fees of a fill the risk engine just recorded. A no-op with
/// charges off. O(1), once per fill.
pub fn book_fill(risk: &mut RiskEngine, fill: &FillEvent, segment: ExchangeSegment) {
    if risk.charge_ledger().is_some() {
        let known_option = is_known_option(fill.security_id, segment);
        book(risk, fill, segment, known_option);
    }
}

fn book(risk: &mut RiskEngine, fill: &FillEvent, segment: ExchangeSegment, known_option: bool) {
    let Some(net_loss_stop) = risk.charge_ledger().map(ChargeLedger::net_loss_stop) else {
        return;
    };
    let Some(day) = today_ist() else {
        return;
    };
    let units = i64::from(fill.fill_lots.unsigned_abs()) * i64::from(fill.lot_size.max(1));
    let outcome = risk.book_fill_charge(&ChargedFill {
        security_id: fill.security_id,
        segment,
        known_option,
        buy: fill.fill_lots > 0,
        units,
        // 0 is refused as a bad fill, never booked as free.
        value_paise: fill_value_paise(fill.avg_price, units).unwrap_or(0),
        new_order: fill.opens_order,
        day,
    });
    if let Some(FillOutcome::Refused(why)) = outcome {
        warn!(
            code = ErrorCode::RiskGapPositionPnl.code_str(),
            source = "charge_unknown",
            security_id = fill.security_id,
            segment = segment.as_str(),
            reason = why.as_str(),
            entries_blocked = net_loss_stop,
            "RISK-GAP-02: the fees of a paper fill could not be worked out; today's profit \
             after fees is unknown (never counted as free)"
        );
        metrics::counter!("tv_charges_refused_total", "reason" => why.as_str()).increment(1);
    }
}

/// The fee columns of one contract's `order_leg_pnl` row: the fill's own
/// lines on a `fill` row, and the contract's day either way. `gross` is its
/// realized + unrealized profit, rupees. A contract with one unknown fee
/// today shows its reason and no number on every later row. `None` with
/// charges off, or for a contract that was not traded. O(1).
#[must_use]
pub fn leg_columns(
    risk: &RiskEngine,
    key: (u64, ExchangeSegment),
    gross: f64,
    fill: bool,
) -> Option<LegChargeColumns> {
    let ledger = risk.charge_ledger()?;
    let mut out = LegChargeColumns {
        status: "priced",
        fill: None,
        day_paise: None,
        exit_estimate_paise: None,
        net_pnl: None,
    };
    if fill {
        match ledger.last_outcome()? {
            FillOutcome::Charged(c) => {
                out.fill = Some(LegFillCharge {
                    total_paise: c.bill.total_paise(),
                    brokerage_paise: c.bill.brokerage_paise,
                    exchange_fee_paise: c.bill.exchange_paise,
                    sebi_fee_paise: c.bill.sebi_paise,
                    stt_paise: c.bill.stt_paise,
                    stamp_paise: c.bill.stamp_paise,
                    gst_paise: c.bill.gst_paise,
                    rate_version: c.rate_version,
                });
            }
            FillOutcome::Refused(why) => {
                out.status = why.as_str();
                return Some(out);
            }
            FillOutcome::NotTradable => return None,
        }
    } else if ledger.is_unknown(key.0, key.1) {
        out.status = ChargeRefusal::EarlierFillUnknown.as_str();
        return Some(out);
    }
    let (day, exit) = ledger.contract_paise(key.0, key.1)?;
    out.day_paise = Some(day);
    out.exit_estimate_paise = Some(exit);
    // APPROVED: a stored display figure; exact below 2^53 paise.
    #[allow(clippy::cast_precision_loss)]
    let owed = day.saturating_add(exit) as f64 / PAISE_PER_RUPEE;
    out.net_pnl = Some(gross - owed);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tickvault_common::charges_config::ChargeRateCardConfig;

    const NSE: ExchangeSegment = ExchangeSegment::NseFno;

    /// A card that covers any real date.
    fn config(net_loss_stop: bool) -> ChargesConfig {
        ChargesConfig {
            enabled: true,
            net_loss_stop,
            stale_after_days: 30,
            rate_cards: vec![ChargeRateCardConfig {
                segment: "NSE_FNO".to_owned(),
                effective_from: "2026-04-01".to_owned(),
                valid_until: "2099-12-31".to_owned(),
                last_checked: "2026-10-16".to_owned(),
                revision: 1,
                brokerage_paise_per_order: 2_000,
                exchange_paise_per_crore: 355_300,
                sebi_paise_per_crore: 1_000,
                stt_sell_paise_per_crore: 1_500_000,
                stamp_buy_paise_per_crore: 30_000,
                gst_bps: 1_800,
                unverified: String::new(),
                sources: vec!["test".to_owned()],
            }],
        }
    }

    fn fill(sid: u64, lots: i32, opens_order: bool) -> FillEvent {
        FillEvent {
            security_id: sid,
            segment_code: NSE.binary_code(),
            fill_lots: lots,
            avg_price: 100.0,
            lot_size: 65,
            order_id: "PAPER-1".to_owned(),
            opens_order,
        }
    }

    fn armed(net_loss_stop: bool) -> RiskEngine {
        let mut risk = RiskEngine::new(2.0, 100, 1_000_000.0);
        arm(&mut risk, &config(net_loss_stop));
        risk
    }

    #[test]
    fn test_arm_off_leaves_the_engine_without_books() {
        let mut risk = RiskEngine::new(2.0, 100, 1_000_000.0);
        arm(&mut risk, &ChargesConfig::default());
        assert!(risk.charge_ledger().is_none());
        book_fill(&mut risk, &fill(1, 1, true), NSE);
        assert!(risk.charge_ledger().is_none());
        assert!(leg_columns(&risk, (1, NSE), 0.0, true).is_none());
        assert!(!armed(false).charge_ledger().expect("on").net_loss_stop());
        assert!(armed(true).charge_ledger().expect("on").net_loss_stop());
    }

    /// A contract nobody named is refused, with its reason on the row and no
    /// number that could read as free.
    #[test]
    fn test_book_fill_and_leg_columns_say_unknown_for_an_unnamed_contract() {
        let mut risk = armed(false);
        let f = fill(987_654_321, 1, true);
        risk.record_fill_in_segment(f.security_id, NSE, 1, f.avg_price, f.lot_size);
        book_fill(&mut risk, &f, NSE);
        let ledger = risk.charge_ledger().expect("on");
        assert_eq!((ledger.refused(), ledger.booked_paise()), (1, 0));
        assert_eq!(risk.net_pnl_if_closed(), None);
        let row = leg_columns(&risk, (f.security_id, NSE), 0.0, true).expect("row");
        assert_eq!(row.status, "not_a_known_option");
        assert_eq!((row.fill, row.day_paise, row.net_pnl), (None, None, None));
        // The next mark row still says unknown, not a price.
        let mark = leg_columns(&risk, (f.security_id, NSE), 0.0, false).expect("mark row");
        assert_eq!(mark.status, "earlier_fill_unknown");
        assert_eq!((mark.day_paise, mark.net_pnl), (None, None));
        // And a fill that could be priced by itself does not hide the hole.
        book(&mut risk, &f, NSE, true);
        let row = leg_columns(&risk, (f.security_id, NSE), 0.0, true).expect("row");
        assert_eq!((row.status, row.net_pnl), ("earlier_fill_unknown", None));
        assert!(leg_columns(&risk, (1, NSE), 0.0, false).is_none());
    }

    /// The self-test trades an index: no fee, and nothing unknown.
    #[test]
    fn test_book_fill_charges_zero_for_the_index_self_test() {
        let mut risk = armed(true);
        book_fill(&mut risk, &fill(13, 1, true), ExchangeSegment::IdxI);
        let ledger = risk.charge_ledger().expect("on");
        assert_eq!((ledger.refused(), ledger.booked_paise()), (0, 0));
        assert!(leg_columns(&risk, (13, ExchangeSegment::IdxI), 0.0, true).is_none());
    }

    #[test]
    fn test_names_an_option_never_a_future_or_a_cut_name() {
        assert!(names_an_option("NIFTY-26Nov2026-25000-CE"));
        assert!(names_an_option("BAJAJ-AUTO-24Dec2026-9000-PE"));
        for other in [
            "NIFTY-26Nov2026-FUT",
            "NIFTY-26Nov2026-25000",
            "RELIANCE",
            "",
        ] {
            assert!(!names_an_option(other), "{other}");
        }
    }

    #[test]
    fn test_a_known_option_is_priced_and_leg_columns_show_the_net() {
        let sid = 9_345_671_u64;
        let mut risk = armed(false);
        for lots in [1, -1] {
            let f = fill(sid, lots, true);
            risk.record_fill_in_segment(sid, NSE, lots, f.avg_price, f.lot_size);
            book(&mut risk, &f, NSE, true);
        }
        let row = leg_columns(&risk, (sid, NSE), 0.0, true).expect("row");
        assert_eq!(row.status, "priced");
        assert_eq!(row.day_paise, Some(6_266));
        assert_eq!(row.exit_estimate_paise, Some(0));
        assert!(row.net_pnl.is_some_and(|n| (n + 62.66).abs() < 1e-9));
        assert_eq!(
            row.fill.map(|c| c.total_paise),
            risk.charge_ledger().and_then(ChargeLedger::last_fill_paise)
        );
        let mark = leg_columns(&risk, (sid, NSE), 0.0, false).expect("mark row");
        assert_eq!((mark.fill, mark.day_paise), (None, Some(6_266)));
    }

    #[test]
    fn test_fill_value_paise_boundaries() {
        assert_eq!(fill_value_paise(100.0, 65), Some(650_000));
        assert_eq!(fill_value_paise(0.05, 1), Some(5));
        assert_eq!(fill_value_paise(33.34, 75), Some(250_050));
        for bad in [0.0, -1.0, 0.001, f64::NAN, f64::INFINITY, 1e20] {
            assert_eq!(fill_value_paise(bad, 1), None, "{bad}");
        }
        assert_eq!(fill_value_paise(100.0, 0), None);
    }
}
