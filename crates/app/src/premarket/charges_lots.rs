//! Brokerage, charges, the full cost of one lot, and the lot sizes, for the
//! morning check.
//!
//! The rates are the `[charges]` cards the paper books use, and the fees are
//! worked out by the same sums (`tickvault_trading::charges`), which are held
//! line by line against brutex's `costs` crate by its own worked examples
//! (`charges/brutex_golden_tests.rs`). The lots come from today's contract
//! file, never from a typed table.
//!
//! It only shows. A rate nobody confirmed gives no cost, never a zero.
//!
//! O(contracts) for each look, on the morning check's blocking thread.

use std::collections::{BTreeMap, BTreeSet};

use chrono::NaiveDate;
use tickvault_common::charges_config::ChargesConfig;
use tickvault_common::contract_clock::DerivativeKind;
use tickvault_common::moneyness::OptionLeg;
use tickvault_common::option_chain::{ChainGroup, ChainRow, ChainSnapshot, latest_option_chain};
use tickvault_common::premarket::{LineState, MorningLine};
use tickvault_common::types::ExchangeSegment;
use tickvault_trading::brutex_host::contract_sheet::ContractKind;
use tickvault_trading::charges::lot_cost::{LotCost, gap_cost_paise, one_lot_cost};
use tickvault_trading::charges::rates::{
    ChargeRefusal, OptionRates, RateCard, check_cards, rate_warnings, resolve,
};

use super::Morning;
use super::calendar::{day_text, derivative_kind, is_share, option_expiries};
use crate::contract_facts::{ContractFactsDay, contract_facts_on};
use crate::expiry_scope_check::ymd_of;
use crate::overnight_changes::compare::is_test_name;

const RATES_TITLE: &str = "Brokerage and charges";
const COST_TITLE: &str = "Full cost of one lot";
const LOTS_TITLE: &str = "Lot sizes";
/// Rs 100: the price the cost is worked out at until there is a real one.
const EXAMPLE_PRICE_PAISE: i64 = 10_000;
const SECS_PER_DAY: i64 = 86_400;
/// The chain is redrawn every minute; past three it is not the market of now.
const PICTURE_LATE_SECS: i64 = 180;
/// Names written out for a lot in doubt or missing.
const NAMES_SHOWN: usize = 12;

/// The two option segments, NSE first.
const SEGMENTS: [ExchangeSegment; 2] = [ExchangeSegment::NseFno, ExchangeSegment::BseFno];

/// The rate cards and how old they are, what one lot costs, and the lots.
#[must_use]
pub fn lines(morning: &Morning) -> Vec<MorningLine> {
    let facts = contract_facts_on(morning.day);
    let chain = latest_option_chain().filter(|c| {
        c.minute_ist_secs.div_euclid(SECS_PER_DAY) == morning.now_ist_secs.div_euclid(SECS_PER_DAY)
    });
    let (cards, problems) = check_cards(&morning.config.charges);
    vec![
        rates_line(&morning.config.charges, &cards, &problems, morning.day),
        cost_line(
            &cards,
            morning.day,
            facts.as_deref(),
            chain.as_deref().map(|c| (c, morning.now_ist_secs)),
        ),
        lots_line(facts.as_deref()),
    ]
}

/// `1,23,456.05` of paise, the way a contract note writes rupees.
fn money(paise: i64) -> String {
    let whole = (paise.unsigned_abs() / 100).to_string();
    let mut out = String::with_capacity(whole.len() + 8);
    if paise < 0 {
        out.push('-');
    }
    for (i, digit) in whole.chars().enumerate() {
        let left = whole.len() - i;
        if i > 0 && left >= 3 && (left - 3).is_multiple_of(2) {
            out.push(',');
        }
        out.push(digit);
    }
    out.push_str(&format!(".{:02}", paise.unsigned_abs() % 100));
    out
}

/// `0.15%` of a rate in paise a crore rupees, exact.
fn percent(ppb: i64) -> String {
    let digits = format!("{:07}", ppb.unsigned_abs() % 10_000_000);
    let digits = digits.trim_end_matches('0');
    if digits.is_empty() {
        format!("{}%", ppb / 10_000_000)
    } else {
        format!("{}.{digits}%", ppb / 10_000_000)
    }
}

fn exchange_name(segment: ExchangeSegment) -> &'static str {
    match segment {
        ExchangeSegment::BseFno => "BSE options",
        _ => "NSE options",
    }
}

/// Which card is in force, line by line, and what needs a person.
fn rates_line(
    cfg: &ChargesConfig,
    cards: &[RateCard],
    problems: &[String],
    day: NaiveDate,
) -> MorningLine {
    let mut details = Vec::new();
    for segment in SEGMENTS {
        let name = exchange_name(segment);
        match resolve(cards, segment, day) {
            Ok(r) => {
                details.push(format!(
                    "{name}: brokerage ₹{} an order; exchange {} and SEBI {} of premium, both sides",
                    money(r.brokerage_paise_per_order),
                    percent(r.exchange_ppb),
                    percent(r.sebi_ppb)
                ));
                details.push(format!(
                    "{name}: tax {} of premium sold; stamp {} of premium bought; GST {} on \
                     brokerage, exchange and SEBI",
                    percent(r.stt_sell_ppb),
                    percent(r.stamp_buy_ppb),
                    percent(r.gst_bps.saturating_mul(100_000))
                ));
                if let Some(card) = cards
                    .iter()
                    .find(|c| c.segment == segment && c.rates.version == r.version)
                {
                    details.push(format!(
                        "{name}: in force from {}, last checked {} ({} days ago), good until {}",
                        day_text(card.effective_from),
                        day_text(card.last_checked),
                        (day - card.last_checked).num_days(),
                        day_text(card.valid_until)
                    ));
                }
            }
            Err(why) => details.push(format!("{name}: {}", refusal_text(why))),
        }
    }
    let warnings = rate_warnings(cards, cfg.stale_after_days, day).len();
    details.extend(problems.iter().map(|p| format!("Rate list: {p}")));
    let clean = warnings == 0 && problems.is_empty();
    let none = SEGMENTS.iter().all(|s| resolve(cards, *s, day).is_err());
    MorningLine {
        title: RATES_TITLE,
        state: if none {
            LineState::NotKnown
        } else if clean {
            LineState::Good
        } else {
            LineState::NeedsLook
        },
        text: if none {
            "No confirmed rate for today.".to_owned()
        } else if clean {
            "Every rate is in date and checked lately.".to_owned()
        } else {
            format!(
                "Check the rates below against the exchange and broker pages: one is not \
                 confirmed, or was last checked over {} days ago.",
                cfg.stale_after_days
            )
        },
        details,
    }
}

const fn refusal_text(why: ChargeRefusal) -> &'static str {
    match why {
        ChargeRefusal::NoRate => "no rate for today",
        ChargeRefusal::RateExpired => "the rates are out of date",
        ChargeRefusal::RateUnverified => "a rate is not confirmed, so no cost is given",
        _ => "no cost can be worked out",
    }
}

/// The at-the-money call of a group.
fn at_the_money_call<'a>(chain: &'a ChainSnapshot, group: &ChainGroup) -> Option<&'a ChainRow> {
    let strike = group.at_the_money_paise.ok()?;
    chain
        .rows_of(group)
        .iter()
        .find(|r| r.strike_paise == strike && r.leg == OptionLeg::Ce)
}

/// Whether a row's price is old at `now_ist_secs`: its last packet was old
/// when the picture was taken, or the picture itself is (the chain stopped, or
/// the market has closed).
fn price_is_old(chain: &ChainSnapshot, row: &ChainRow, now_ist_secs: i64) -> bool {
    let built = chain.built_ist_ns.div_euclid(1_000_000_000);
    now_ist_secs.saturating_sub(built) > PICTURE_LATE_SECS
        || row.is_old(chain.built_ist_ns, chain.old_after_secs)
}

/// Whether the last trade itself was old when the picture was taken: a quiet
/// option's quote is sent again with its old trade.
fn trade_is_old(chain: &ChainSnapshot, row: &ChainRow) -> bool {
    let built = chain.built_ist_ns.div_euclid(1_000_000_000);
    row.last_trade_ist_secs
        .is_some_and(|at| built.saturating_sub(at) > i64::from(chain.old_after_secs))
}

fn cost_details(what: &str, price_note: &str, c: &LotCost) -> [String; 3] {
    let f = &c.fees;
    [
        format!(
            "{what}, 1 lot of {} at ₹{}{price_note}: pay ₹{}",
            c.units,
            money(c.price_paise),
            money(c.premium_paise)
        ),
        format!(
            "fees to buy and sell it ₹{}: brokerage {}, exchange {}, SEBI {}, tax {}, stamp {}, \
             GST {}",
            money(f.total_paise()),
            money(f.brokerage_paise),
            money(f.exchange_paise),
            money(f.sebi_paise),
            money(f.stt_paise),
            money(f.stamp_paise),
            money(f.gst_paise)
        ),
        format!(
            "the price must rise ₹{} only to cover the fees",
            money(c.cover_move_paise)
        ),
    ]
}

/// The lot of a name's contracts of one live expiry; `None` when it is missing
/// or two are listed. The exchange's dummy names are left out.
fn lots_of(facts: &ContractFactsDay) -> BTreeMap<(bool, &str, u8, u32), Option<u32>> {
    let mut out: BTreeMap<(bool, &str, u8, u32), Option<u32>> = BTreeMap::new();
    for f in facts.known_contracts().filter(|f| {
        f.option.is_some()
            && !matches!(
                f.kind,
                ContractKind::CommodityFuture | ContractKind::CommodityOption
            )
            && f.expiry >= facts.day
            && !is_test_name(&f.underlying)
    }) {
        let lot = (f.lot_size > 0).then_some(f.lot_size);
        out.entry((
            is_share(f.kind),
            &*f.underlying,
            f.key.exchange_segment,
            ymd_of(f.expiry),
        ))
        .and_modify(|held| {
            if *held != lot {
                *held = None;
            }
        })
        .or_insert(lot);
    }
    out
}

fn segment_of_code(code: u8) -> Option<ExchangeSegment> {
    SEGMENTS.into_iter().find(|s| s.binary_code() == code)
}

/// What one lot of every index costs in full, and the range over the shares.
/// One index without a cost makes the whole answer "not known".
fn cost_line(
    cards: &[RateCard],
    day: NaiveDate,
    facts: Option<&ContractFactsDay>,
    chain: Option<(&ChainSnapshot, i64)>,
) -> MorningLine {
    let Some(facts) = facts else {
        return MorningLine::not_known(COST_TITLE, "Today's contract file has not been read yet.");
    };
    let rates_of =
        |code: u8| -> Option<OptionRates> { resolve(cards, segment_of_code(code)?, day).ok() };
    let lots = lots_of(facts);
    let doubted = names_in_doubt(facts);
    let mut details = Vec::new();
    let mut costed = 0;
    let mut not_costed = 0;
    for ((share, name, code), listed) in &option_expiries(facts) {
        if *share || *code == ExchangeSegment::McxComm.binary_code() {
            continue;
        }
        let Some(expiry) = listed.current(ymd_of(day), derivative_kind(*share)).0 else {
            continue;
        };
        let lot = lots.get(&(*share, *name, *code, expiry)).copied().flatten();
        let row = chain.and_then(|(c, now)| {
            let group = c
                .group_named(name, Some(expiry))
                .filter(|g| g.option_segment == *code)?;
            let row = at_the_money_call(c, group)?;
            let note = if price_is_old(c, row, now) {
                " (an old price)"
            } else {
                ""
            };
            Some((row, note))
        });
        let (mut what, price, note) = match row.and_then(|(r, n)| Some((r, r.last_paise?, n))) {
            Some((r, last, note)) => {
                let old = chain.is_some_and(|(c, _)| trade_is_old(c, r));
                let note = if old { " (an old price)" } else { note };
                (r.contract.to_string(), last, note)
            }
            None => (
                (*name).to_owned(),
                EXAMPLE_PRICE_PAISE,
                " (an example, no price yet)",
            ),
        };
        let cost = rates_of(*code)
            .zip(lot)
            .and_then(|(rates, lot)| one_lot_cost(&rates, i64::from(lot), price));
        let Some(cost) = cost else {
            details.push(format!("{name}: not known (no confirmed rate, or no lot)"));
            not_costed += 1;
            continue;
        };
        costed += 1;
        if doubted.contains(name) {
            what.push_str(" (its lot size is in doubt)");
        }
        details.extend(cost_details(&what, note, &cost));
        if let Some((gap, note)) =
            row.and_then(|(r, n)| Some((gap_cost_paise(cost.units, r.bid_paise, r.ask_paise)?, n)))
        {
            details.push(format!(
                "the gap between buyer and seller takes ₹{} more{note}",
                money(gap)
            ));
        }
    }
    details.extend(chain.and_then(|(c, now)| share_range(c, now, &rates_of)));
    if costed == 0 {
        let mut line = MorningLine::not_known(COST_TITLE, "No lot could be costed.");
        line.details = details;
        return line;
    }
    if not_costed > 0 {
        let why = format!("The cost of {not_costed} index(es) is not known; the others are below.");
        let mut line = MorningLine::not_known(COST_TITLE, &why);
        line.details = details;
        return line;
    }
    MorningLine {
        title: COST_TITLE,
        state: LineState::Good,
        text: "Buying one lot and selling it again at the same price is a loss of the fees."
            .to_owned(),
        details,
    }
}

/// The cheapest and the dearest share to trade one at-the-money call lot of.
/// A quiet share's last price may be old; how many are is said. A lot in doubt
/// gives no cost.
fn share_range(
    chain: &ChainSnapshot,
    now_ist_secs: i64,
    rates_of: &impl Fn(u8) -> Option<OptionRates>,
) -> Option<String> {
    let mut old = 0;
    let mut costs: Vec<(i64, &str)> = chain
        .groups
        .iter()
        .filter(|g| {
            g.kind == DerivativeKind::Stock
                && g.option_segment != ExchangeSegment::McxComm.binary_code()
        })
        .filter_map(|g| {
            let row = at_the_money_call(chain, g).filter(|r| !r.lot_in_doubt)?;
            let cost = one_lot_cost(
                &rates_of(g.option_segment)?,
                i64::from(row.lot?),
                row.last_paise?,
            )?;
            old += usize::from(price_is_old(chain, row, now_ist_secs) || trade_is_old(chain, row));
            Some((cost.fees.total_paise(), &*g.underlying))
        })
        .collect();
    costs.sort_unstable();
    let ((low, low_name), (high, high_name)) = (costs.first()?, costs.last()?);
    Some(format!(
        "Shares, one at-the-money call lot bought and sold: fees from ₹{} ({low_name}) to ₹{} \
         ({high_name}), {} share(s) with a price, {old} of them old",
        money(*low),
        money(*high),
        costs.len()
    ))
}

/// Names whose lot did not fit what traded at the last check, in order.
fn names_in_doubt(facts: &ContractFactsDay) -> BTreeSet<&str> {
    facts
        .known_contracts()
        .filter(|f| {
            f.lot_suspect
                && !matches!(
                    f.kind,
                    ContractKind::CommodityFuture | ContractKind::CommodityOption
                )
        })
        .map(|f| &*f.underlying)
        .collect()
}

/// Whether every option has a lot, and which lots are in doubt.
fn lots_line(facts: Option<&ContractFactsDay>) -> MorningLine {
    let Some(facts) = facts else {
        return MorningLine::not_known(LOTS_TITLE, "Today's contract file has not been read yet.");
    };
    let lots = lots_of(facts);
    if lots.is_empty() {
        return MorningLine::not_known(LOTS_TITLE, "Today's contract file lists no option.");
    }
    let missing: BTreeSet<&str> = lots
        .iter()
        .filter(|(_, lot)| lot.is_none())
        .map(|((_, name, _, _), _)| *name)
        .collect();
    let doubted = names_in_doubt(facts);
    let mut details = Vec::new();
    for ((share, name, code), listed) in &option_expiries(facts) {
        if *share || *code == ExchangeSegment::McxComm.binary_code() {
            continue;
        }
        let current = listed.current(ymd_of(facts.day), derivative_kind(*share)).0;
        if let Some(lot) =
            current.and_then(|e| lots.get(&(*share, *name, *code, e)).copied().flatten())
        {
            details.push(format!("{name}: {lot}"));
        }
    }
    for (names, why) in [
        (&missing, "no single lot size in the file"),
        (
            &doubted,
            "the lot does not fit what traded at the last check",
        ),
    ] {
        if !names.is_empty() {
            let shown: Vec<&str> = names.iter().take(NAMES_SHOWN).copied().collect();
            details.push(format!(
                "{} name(s), {why}: {}",
                names.len(),
                shown.join(", ")
            ));
        }
    }
    let clean = missing.is_empty() && doubted.is_empty();
    MorningLine {
        title: LOTS_TITLE,
        state: if clean {
            LineState::Good
        } else {
            LineState::NeedsLook
        },
        text: if clean {
            format!(
                "Every option in today's file has one lot size ({} contracts read).",
                facts.contracts()
            )
        } else {
            "Some lot sizes are missing or in doubt.".to_owned()
        },
        details,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::super::tests::morning;
    use super::*;
    use crate::contract_facts::build_contract_facts;
    use crate::contract_facts::tests::{calendar, day, option};
    use crate::dhan_contract_universe::ContractRow;
    use crate::lot_trade_check::SuspectLot;
    use tickvault_common::option_chain::{Unknown, blank_row};

    const EXPIRY: u32 = 20_261_229;

    fn chain_rows(name: &str, class: &str, lot: u32, first_id: u64) -> Vec<ContractRow> {
        let mut rows = Vec::new();
        for (i, strike) in [2_400_000, 2_405_000].into_iter().enumerate() {
            for (j, leg) in ["CE", "PE"].into_iter().enumerate() {
                let id = first_id + (i * 2 + j) as u64;
                let mut r = option(id, class, name, EXPIRY, strike, leg);
                r.z = lot;
                rows.push(r);
            }
        }
        rows
    }

    fn cards() -> Vec<RateCard> {
        check_cards(&morning(day(2026, 12, 24)).config.charges).0
    }

    /// A picture with one group and its two legs at the money.
    fn picture(kind: DerivativeKind, last: Option<i64>) -> ChainSnapshot {
        let mut call = blank_row(1, 2_400_000, OptionLeg::Ce);
        call.last_paise = last;
        call.bid_paise = Some(9_950);
        call.ask_paise = Some(10_050);
        call.lot = Some(65);
        call.contract = Arc::from("NIFTY-29Dec2026-24000-CE");
        call.updated_ist_ns = Some(0);
        let put = blank_row(2, 2_400_000, OptionLeg::Pe);
        ChainSnapshot {
            minute_ist_secs: 0,
            built_ist_ns: 1,
            since_ist_ns: None,
            packets_missed: 0,
            unplaced: 0,
            old_after_secs: 5,
            groups: vec![ChainGroup {
                underlying: Arc::from("NIFTY"),
                underlying_key: None,
                option_segment: 2,
                kind,
                expiry_ymd: EXPIRY,
                ends_ist_secs: Err(Unknown::NoClosingTime),
                spot_paise: None,
                spot_trade_ist_secs: None,
                at_the_money_paise: Ok(2_400_000),
                strikes_listed: 1,
                contracts_listed: 2,
                contracts_watched: 2,
                pcr: Default::default(),
                history: Arc::from([]),
                rows: 0..2,
            }],
            rows: vec![call, put],
        }
    }

    #[test]
    fn test_money_and_percent_read_like_a_contract_note() {
        for (paise, want) in [
            (0, "0.00"),
            (5, "0.05"),
            (99_999, "999.99"),
            (650_000, "6,500.00"),
            (12_345_605, "1,23,456.05"),
            (1_234_567_800, "1,23,45,678.00"),
            (-650_001, "-6,500.01"),
        ] {
            assert_eq!(money(paise), want, "{paise}");
        }
        assert_eq!(money(i64::MIN).chars().next(), Some('-'));
        for (ppb, want) in [
            (1_500_000, "0.15%"),
            (355_300, "0.03553%"),
            (1_000, "0.0001%"),
            (30_000, "0.003%"),
            (180_000_000, "18%"),
            (0, "0%"),
        ] {
            assert_eq!(percent(ppb), want, "{ppb}");
        }
    }

    #[test]
    fn test_rates_line_shows_every_rate_and_flags_the_old_and_the_unconfirmed() {
        let m = morning(day(2026, 12, 24));
        let line = rates_line(&m.config.charges, &cards(), &[], m.day);
        assert_eq!(line.state, LineState::NeedsLook);
        let all = line.details.join("\n");
        for part in ["₹20.00 an order", "0.03553%", "0.15%", "0.003%", "18%"] {
            assert!(all.contains(part), "{part}: {all}");
        }
        assert!(all.contains("last checked Fri 16 Oct 2026 (69 days ago)"));
        assert!(all.contains("BSE options: a rate is not confirmed"));
        // Every card refuses before it starts.
        let none = rates_line(&m.config.charges, &cards(), &[], day(2025, 1, 1));
        assert_eq!(none.state, LineState::NotKnown);
        // NSE and BSE both confirmed and fresh.
        let mut fresh = cards();
        for c in &mut fresh {
            c.unverified = false;
            c.last_checked = m.day;
        }
        let good = rates_line(&m.config.charges, &fresh, &[], m.day);
        assert_eq!(good.state, LineState::Good);
        let bad = rates_line(&m.config.charges, &fresh, &["card 3: x".to_owned()], m.day);
        assert_eq!(bad.state, LineState::NeedsLook);
    }

    #[test]
    fn test_cost_line_is_an_example_until_there_is_a_price() {
        let today = day(2026, 12, 24);
        let facts = build_contract_facts(
            &chain_rows("NIFTY", "OPTIDX", 65, 1),
            today,
            &calendar(),
            &[],
        );
        let line = cost_line(&cards(), today, Some(&facts), None);
        assert_eq!(line.state, LineState::Good);
        assert_eq!(
            line.details,
            [
                "NIFTY, 1 lot of 65 at ₹100.00 (an example, no price yet): pay ₹6,500.00",
                "fees to buy and sell it ₹62.66: brokerage 40.00, exchange 4.62, SEBI 0.01, \
                 tax 10.00, stamp 0.00, GST 8.03",
                "the price must rise ₹0.97 only to cover the fees",
            ]
        );
        let live = picture(DerivativeKind::Index, Some(12_000));
        let line = cost_line(&cards(), today, Some(&facts), Some((&live, 0)));
        assert!(
            line.details[0]
                .starts_with("NIFTY-29Dec2026-24000-CE, 1 lot of 65 at ₹120.00: pay ₹7,800.00"),
            "{line:?}"
        );
        assert_eq!(
            line.details[3],
            "the gap between buyer and seller takes ₹65.00 more"
        );
        // The chain stopped, or the market closed: the same price is now old,
        // and so is the gap.
        let line = cost_line(&cards(), today, Some(&facts), Some((&live, 181)));
        assert!(
            line.details[0].contains("₹120.00 (an old price)"),
            "{line:?}"
        );
        assert!(line.details[3].ends_with("₹65.00 more (an old price)"));
        // A fresh quote behind a trade of hours ago: the price is old, the gap
        // between buyer and seller is not.
        let mut resent = picture(DerivativeKind::Index, Some(12_000));
        resent.rows[0].last_trade_ist_secs = Some(-6);
        let line = cost_line(&cards(), today, Some(&facts), Some((&resent, 0)));
        assert!(
            line.details[0].contains("₹120.00 (an old price)"),
            "{line:?}"
        );
        assert!(line.details[3].ends_with("₹65.00 more"), "{line:?}");
        resent.rows[0].last_trade_ist_secs = Some(-5);
        let line = cost_line(&cards(), today, Some(&facts), Some((&resent, 0)));
        assert!(!line.details[0].contains("old price"), "{line:?}");
        // No trade today: the example price again, and it says so.
        let quiet = picture(DerivativeKind::Index, None);
        let line = cost_line(&cards(), today, Some(&facts), Some((&quiet, 0)));
        assert!(line.details[0].contains("an example"));
        assert_eq!(
            cost_line(&cards(), today, None, None).state,
            LineState::NotKnown
        );
    }

    #[test]
    fn test_cost_line_gives_no_cost_without_a_confirmed_rate_or_a_lot() {
        let today = day(2026, 12, 24);
        let facts = |lot| {
            build_contract_facts(
                &chain_rows("NIFTY", "OPTIDX", lot, 1),
                today,
                &calendar(),
                &[],
            )
        };
        for line in [
            cost_line(&cards(), today, Some(&facts(0)), None),
            cost_line(&[], today, Some(&facts(65)), None),
        ] {
            assert_eq!(line.state, LineState::NotKnown);
            assert!(line.details[0].contains("not known"), "{line:?}");
            assert!(!line.details[0].contains('₹'));
        }
    }

    /// The BSE card is not confirmed, so SENSEX has no cost: the line must not
    /// be green over it.
    #[test]
    fn test_cost_line_is_not_known_while_one_index_has_no_cost() {
        let today = day(2026, 12, 24);
        let mut rows = chain_rows("NIFTY", "OPTIDX", 65, 1);
        for mut r in chain_rows("SENSEX", "OPTIDX", 20, 100) {
            r.x = "BSE".to_owned();
            rows.push(r);
        }
        let facts = build_contract_facts(&rows, today, &calendar(), &[]);
        let line = cost_line(&cards(), today, Some(&facts), None);
        assert_eq!(line.state, LineState::NotKnown);
        assert!(line.text.starts_with("The cost of 1 index(es)"), "{line:?}");
        let all = line.details.join("\n");
        assert!(all.contains("NIFTY, 1 lot of 65"), "{all}");
        assert!(all.contains("SENSEX: not known"), "{all}");
    }

    #[test]
    fn test_share_range_covers_only_shares_with_a_price() {
        let rates = |_: u8| resolve(&cards(), ExchangeSegment::NseFno, day(2026, 12, 24)).ok();
        let shares = picture(DerivativeKind::Stock, Some(10_000));
        let text = share_range(&shares, 0, &rates).expect("a range");
        assert!(text.contains("₹62.66 (NIFTY)"), "{text}");
        assert!(text.ends_with("1 share(s) with a price, 0 of them old"));
        let mut resent = picture(DerivativeKind::Stock, Some(10_000));
        resent.rows[0].last_trade_ist_secs = Some(-6);
        let text = share_range(&resent, 0, &rates).expect("a range");
        assert!(text.ends_with("1 of them old"), "{text}");
        let mut quiet = shares;
        quiet.built_ist_ns = 6_000_000_000;
        let text = share_range(&quiet, 6, &rates).expect("a range");
        assert!(text.ends_with("1 share(s) with a price, 1 of them old"));
        quiet.rows[0].lot_in_doubt = true;
        assert_eq!(share_range(&quiet, 6, &rates), None, "no cost on a guess");
        assert_eq!(
            share_range(&picture(DerivativeKind::Stock, None), 0, &rates),
            None
        );
        assert_eq!(
            share_range(&picture(DerivativeKind::Index, Some(1)), 0, &rates),
            None
        );
    }

    #[test]
    fn test_lots_line_lists_index_lots_and_names_the_missing_and_the_mixed() {
        let today = day(2026, 12, 24);
        let mut rows = chain_rows("NIFTY", "OPTIDX", 65, 1);
        rows.extend(chain_rows("TCS", "OPTSTK", 175, 100));
        // The exchange's dummy name, and a contract that has ended, with no
        // lot: neither is a fault of today's list.
        rows.extend(chain_rows("011NSETEST", "OPTSTK", 0, 300));
        let mut ended = option(900, "OPTSTK", "SBIN", 20_261_201, 2_400_000, "CE");
        ended.z = 0;
        rows.push(ended);
        let good = lots_line(Some(&build_contract_facts(&rows, today, &calendar(), &[])));
        assert_eq!((good.state, good.details), {
            (LineState::Good, vec!["NIFTY: 65".to_owned()])
        });
        rows.extend(chain_rows("SBIN", "OPTSTK", 0, 200));
        rows[4].z = 350;
        let bad = lots_line(Some(&build_contract_facts(&rows, today, &calendar(), &[])));
        assert_eq!(bad.state, LineState::NeedsLook);
        assert_eq!(
            bad.details[1],
            "2 name(s), no single lot size in the file: SBIN, TCS"
        );
        // The last check found NIFTY's lot does not fit: the cost says so.
        let suspect = SuspectLot {
            found_on: today,
            segment: 2,
            underlying: "NIFTY".to_owned(),
            expiry_ymd: EXPIRY,
            lot_size: 65,
            trades_in: 75,
        };
        let facts = build_contract_facts(&rows, today, &calendar(), &[suspect]);
        assert!(
            lots_line(Some(&facts)).details[2].ends_with("the last check: NIFTY"),
            "{:?}",
            lots_line(Some(&facts))
        );
        let cost = cost_line(&cards(), today, Some(&facts), None);
        assert!(cost.details[0].starts_with("NIFTY (its lot size is in doubt), 1 lot of 65"));
        assert_eq!(lots_line(None).state, LineState::NotKnown);
        let none = build_contract_facts(&[], today, &calendar(), &[]);
        assert_eq!(lots_line(Some(&none)).state, LineState::NotKnown);
    }

    #[test]
    fn test_lines_are_the_rates_the_cost_and_the_lots() {
        let lines = lines(&morning(day(2026, 12, 24)));
        let titles: Vec<&str> = lines.iter().map(|l| l.title).collect();
        assert_eq!(titles, [RATES_TITLE, COST_TITLE, LOTS_TITLE]);
    }

    #[test]
    fn test_mcx_commodity_rows_do_not_trigger_false_premarket_warnings() {
        let today = day(2026, 12, 24);
        let mut rows = chain_rows("NIFTY", "OPTIDX", 65, 1);
        // Add MCX FUTCOM and OPTFUT rows (including one with lot_size == 0)
        // which have no NSE/BSE equity RateCard.
        rows.push(ContractRow {
            i: 90_001,
            x: "MCX".to_owned(),
            c: "FUTCOM".to_owned(),
            e: EXPIRY,
            s: 0,
            l: String::new(),
            u: "GOLD".to_owned(),
            z: 100,
        });
        for (idx, strike) in [7_500_000_i64, 7_600_000].into_iter().enumerate() {
            for (j, leg) in ["CE", "PE"].into_iter().enumerate() {
                rows.push(ContractRow {
                    i: 91_000 + (idx * 2 + j) as u64,
                    x: "MCX".to_owned(),
                    c: "OPTFUT".to_owned(),
                    e: EXPIRY,
                    s: strike,
                    l: leg.to_owned(),
                    u: "GOLD".to_owned(),
                    z: 0,
                });
            }
        }
        let facts = build_contract_facts(&rows, today, &calendar(), &[]);
        assert_eq!(facts.unusable, 0);

        let cost = cost_line(&cards(), today, Some(&facts), None);
        assert_eq!(cost.state, LineState::Good, "{cost:?}");
        assert!(
            !cost.details.iter().any(|d| d.contains("GOLD")),
            "MCX GOLD must not appear as an uncosted index: {:?}",
            cost.details
        );

        let lots = lots_line(Some(&facts));
        assert_eq!(lots.state, LineState::Good, "{lots:?}");
        assert_eq!(lots.details, vec!["NIFTY: 65".to_owned()]);
    }
}
