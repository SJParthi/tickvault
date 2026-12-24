//! Tests for the rule-to-contract lookup.

use super::*;
use proptest::prelude::*;

const FNO: u8 = 2;
const LIMITS: RuleLimits = RuleLimits {
    max_price_age_secs: 60,
    max_spread_bps: 500,
};

/// Both legs at every strike; the call of strike `i` is `2i + 1`, the put
/// `2i + 2`.
fn legs(strikes: &[i64]) -> Vec<ListedLeg> {
    (1u64..)
        .step_by(2)
        .zip(strikes)
        .flat_map(|(id, &strike_paise)| {
            [(OptionLeg::Ce, id), (OptionLeg::Pe, id + 1)].map(|(leg, id)| ListedLeg {
                strike_paise,
                leg,
                security_id: Some(id),
            })
        })
        .collect()
}

fn ladder(underlying: &str, strikes: &[i64]) -> StrikeLadder {
    StrikeLadder::new(underlying, FNO, 20_261_229, legs(strikes)).expect("a list")
}

fn nifty() -> StrikeLadder {
    let strikes: Vec<i64> = (0..61).map(|i| 2_250_000 + i * 5_000).collect();
    ladder("NIFTY", &strikes)
}

fn no_quotes(_: InstrumentKey) -> Option<LegQuote> {
    None
}

fn strike_of(l: &StrikeLadder, rule: &str, spot: i64) -> Result<i64, RuleRefusal> {
    l.pick(&ContractRule::parse(rule)?, true, spot, &LIMITS, no_quotes)
        .map(|p| p.strike_paise)
}

/// Fixed answers, worked out by hand from brutex's published rule.
#[test]
fn test_pick_gives_the_fixed_nifty_answers() {
    let l = nifty();
    for (rule, spot, want) in [
        ("CE ATM", 2_401_200, 2_400_000),
        // Exactly halfway goes up.
        ("CE ATM", 2_402_500, 2_405_000),
        ("PE ATM", 2_402_500, 2_405_000),
        ("CE ATM", 2_402_499, 2_400_000),
        // On a strike.
        ("CE ATM", 2_400_000, 2_400_000),
        // Two steps out: up for a call, down for a put.
        ("CE OTM+2", 2_400_000, 2_410_000),
        ("PE OTM+2", 2_400_000, 2_390_000),
        ("CE ITM-1", 2_400_000, 2_395_000),
        ("PE ITM-1", 2_400_000, 2_405_000),
    ] {
        assert_eq!(strike_of(&l, rule, spot), Ok(want), "{rule} at {spot}");
    }
}

#[test]
fn test_pick_names_the_leg_the_expiry_and_the_atm() {
    let l = ladder("RELIANCE", &[130_000, 132_000, 134_000]);
    let rule = ContractRule::parse("PE ITM-1").expect("rule");
    let p = l
        .pick(&rule, true, 131_500, &RuleLimits::default(), no_quotes)
        .expect("listed");
    assert_eq!(p.key.security_id, 6, "the put of the third strike");
    assert_eq!(p.key.exchange_segment, FNO);
    assert_eq!((p.strike_paise, p.atm_paise), (134_000, 132_000));
    assert_eq!((p.expiry_ymd, l.expiry_ymd()), (20_261_229, 20_261_229));
}

/// The place a display counts from is the strike `pick` calls at the money,
/// for every paisa of two whole steps, and refuses where `pick` does.
#[test]
fn test_at_the_money_index_names_the_strike_pick_names() {
    let l = nifty();
    let strikes: Vec<i64> = l.strikes().collect();
    for spot in 2_400_000..=2_410_000 {
        let at = l.at_the_money_index(spot).expect("inside the list");
        assert_eq!(strike_of(&l, "CE ATM", spot), Ok(strikes[at]), "{spot}");
    }
    for spot in [0, -1, i64::MIN, i64::MAX] {
        assert_eq!(l.at_the_money_index(spot), Err(RuleRefusal::NoSpot));
    }
    assert_eq!(
        l.at_the_money_index(2_000_000),
        Err(RuleRefusal::SpotOffTheList)
    );
}

/// Shares have uneven gaps: the count runs along the strikes that exist.
#[test]
fn test_pick_counts_listed_strikes_where_there_is_no_fixed_grid() {
    let l = ladder("RELIANCE", &[100_000, 110_000, 112_000, 113_000, 130_000]);
    assert_eq!(l.grid_step_paise(), None);
    assert_eq!(strike_of(&l, "CE ATM", 112_400), Ok(112_000));
    assert_eq!(strike_of(&l, "CE OTM+2", 112_400), Ok(130_000));
    assert_eq!(strike_of(&l, "CE ITM-2", 112_400), Ok(100_000));
    assert_eq!(
        strike_of(&l, "CE ITM-3", 112_400),
        Err(RuleRefusal::PastTheLastStrike)
    );
    assert_eq!(
        strike_of(&l, "CE OTM+3", 112_400),
        Err(RuleRefusal::PastTheLastStrike)
    );
}

/// A strike missing from an index chain would shift every count after it away
/// from the backtest's fixed grid.
#[test]
fn test_pick_refuses_where_a_missing_index_strike_moves_the_answer() {
    let l = ladder("NIFTY", &[2_390_000, 2_395_000, 2_400_000, 2_410_000]);
    assert_eq!(strike_of(&l, "CE ATM", 2_400_000), Ok(2_400_000));
    assert_eq!(strike_of(&l, "CE ITM-1", 2_400_000), Ok(2_395_000));
    assert_eq!(
        strike_of(&l, "CE OTM+1", 2_400_000),
        Err(RuleRefusal::DiffersFromGrid)
    );
    // The at-the-money strike itself is the missing one.
    assert_eq!(
        strike_of(&l, "CE ATM", 2_405_000),
        Err(RuleRefusal::DiffersFromGrid)
    );
}

#[test]
fn test_pick_refuses_a_spot_that_is_missing_or_off_the_list() {
    let l = ladder("RELIANCE", &[100_000, 102_000, 104_000]);
    for spot in [0, -1, i64::MIN, i64::MAX, MAX_PAISE + 1] {
        assert_eq!(
            strike_of(&l, "CE ATM", spot),
            Err(RuleRefusal::NoSpot),
            "{spot}"
        );
    }
    // Half the end gap outside: down there a tie still rounds up onto the
    // list, up there it rounds up off it.
    assert_eq!(strike_of(&l, "CE ATM", 99_000), Ok(100_000));
    assert_eq!(
        strike_of(&l, "CE ATM", 98_999),
        Err(RuleRefusal::SpotOffTheList)
    );
    assert_eq!(strike_of(&l, "CE ATM", 104_999), Ok(104_000));
    assert_eq!(
        strike_of(&l, "CE ATM", 105_000),
        Err(RuleRefusal::SpotOffTheList)
    );
}

#[test]
fn test_new_keeps_a_doubtful_leg_as_a_strike_that_cannot_be_picked() {
    let mut l = legs(&[100_000, 102_000, 104_000]);
    // The 102,000 call twice under different ids; the 104,000 put unknown.
    l.push(ListedLeg {
        security_id: Some(99),
        ..l[2]
    });
    l[5].security_id = None;
    // Damaged rows are not strikes.
    for strike_paise in [0, -5, MAX_PAISE + 1] {
        l.push(ListedLeg {
            strike_paise,
            ..l[0]
        });
    }
    let l = StrikeLadder::new("RELIANCE", FNO, 1, l).expect("a list");
    assert_eq!(
        l.strikes().collect::<Vec<_>>(),
        vec![100_000, 102_000, 104_000]
    );
    assert_eq!(l.one_sided(), 2);
    assert_eq!(
        strike_of(&l, "CE ATM", 102_000),
        Err(RuleRefusal::LegNotListed)
    );
    assert_eq!(strike_of(&l, "PE ATM", 102_000), Ok(102_000));
    assert_eq!(
        strike_of(&l, "CE OTM+1", 102_000),
        Ok(104_000),
        "the doubtful strike still counts as a step"
    );
    assert!(StrikeLadder::new("RELIANCE", FNO, 1, legs(&[100_000])).is_none());
    assert!(StrikeLadder::new("RELIANCE", FNO, 1, []).is_none());
}

#[test]
fn test_parse_reads_only_the_written_forms() {
    for text in [
        "CE ATM",
        "PE ITM-1",
        "CE OTM+25",
        "PE PREMIUM 5000 MISS 0",
        "CE PREMIUM 1 MISS 500",
    ] {
        let rule = ContractRule::parse(text).expect(text);
        assert_eq!(rule.to_string(), text);
    }
    for text in [
        "",
        "ATM",
        "CE",
        "ce ATM",
        "CE atm",
        "CE ATM ATM",
        "CE ITM-0",
        "CE ITM-01",
        "CE ITM+1",
        "CE OTM-1",
        "CE OTM++1",
        "CE OTM+26",
        "CE OTM+999",
        "CE OTM+",
        "CE PREMIUM",
        "CE PREMIUM 5000",
        "CE PREMIUM 5000 500",
        "CE PREMIUM 0 MISS 5",
        "CE PREMIUM -5 MISS 5",
        "CE PREMIUM 50.5 MISS 5",
        "CE PREMIUM 5000 MISS 500 X",
        "CE PREMIUM 99999999999999999999 MISS 5",
    ] {
        assert_eq!(
            ContractRule::parse(text),
            Err(RuleRefusal::BadRule),
            "{text:?}"
        );
    }
    assert_eq!(
        ContractRule::parse("CE DELTA 0.20"),
        Err(RuleRefusal::DeltaNeedsGreeks)
    );
}

#[test]
fn test_as_str_is_distinct_for_every_refusal() {
    let names: std::collections::BTreeSet<&str> =
        RuleRefusal::ALL.iter().map(|r| r.as_str()).collect();
    assert_eq!(names.len(), RuleRefusal::ALL.len());
}

/// A call chain whose premium falls Rs 10 a strike: 100, 90, ... at the ask,
/// one rupee less at the bid.
fn call_quote(key: InstrumentKey) -> Option<LegQuote> {
    let i = i64::try_from(key.security_id / 2).ok()?;
    let ask_paise = 10_000 - i * 1_000;
    (ask_paise > 100).then_some(LegQuote {
        bid_paise: ask_paise - 100,
        ask_paise,
        age_secs: 1,
    })
}

fn premium_ladder() -> StrikeLadder {
    let strikes: Vec<i64> = (0..9).map(|i| 100_000 + i * 2_000).collect();
    ladder("RELIANCE", &strikes)
}

fn premium(
    text: &str,
    buying: bool,
    quote: impl Fn(InstrumentKey) -> Option<LegQuote>,
) -> Result<i64, RuleRefusal> {
    premium_ladder()
        .pick(&ContractRule::parse(text)?, buying, 108_000, &LIMITS, quote)
        .map(|p| p.strike_paise)
}

#[test]
fn test_pick_by_premium_buys_on_the_ask_and_sells_on_the_bid() {
    // Asks: 104,000 -> 8,000; 106,000 -> 7,000; bids 7,900 and 6,900.
    assert_eq!(
        premium("CE PREMIUM 7000 MISS 0", true, call_quote),
        Ok(106_000)
    );
    assert_eq!(
        premium("CE PREMIUM 7000 MISS 0", false, call_quote),
        Err(RuleRefusal::NoPremiumNearTarget)
    );
    assert_eq!(
        premium("CE PREMIUM 6900 MISS 0", false, call_quote),
        Ok(106_000)
    );
    // Halfway between two premiums: the higher strike.
    assert_eq!(
        premium("CE PREMIUM 7500 MISS 500", true, call_quote),
        Ok(106_000)
    );
    assert_eq!(
        premium("CE PREMIUM 7500 MISS 499", true, call_quote),
        Err(RuleRefusal::NoPremiumNearTarget)
    );
}

/// An old, one-sided or wide quote is not a price; when it hides the strike
/// that could be nearer, the pick is refused, not moved to the next best.
#[test]
fn test_pick_by_premium_refuses_when_the_nearer_strike_has_no_usable_price() {
    let broken = |bad: LegQuote| {
        move |key: InstrumentKey| {
            if key.security_id == 7 {
                Some(bad)
            } else {
                call_quote(key)
            }
        }
    };
    let good = call_quote(InstrumentKey {
        security_id: 7,
        exchange_segment: FNO,
    })
    .expect("quoted");
    for bad in [
        LegQuote {
            age_secs: 61,
            ..good
        },
        LegQuote {
            bid_paise: 0,
            ..good
        },
        LegQuote {
            ask_paise: 0,
            ..good
        },
        LegQuote {
            bid_paise: good.ask_paise + 5,
            ..good
        },
        LegQuote {
            bid_paise: good.ask_paise / 2,
            ..good
        },
    ] {
        assert_eq!(
            premium("CE PREMIUM 7000 MISS 1000", true, broken(bad)),
            Err(RuleRefusal::NearerStrikeUnpriced),
            "{bad:?}"
        );
        // The same broken quote on the far side of the answer hides nothing.
        assert_eq!(
            premium("CE PREMIUM 6000 MISS 0", true, broken(bad)),
            Ok(108_000)
        );
    }
    assert_eq!(
        premium("CE PREMIUM 7000 MISS 1000", true, no_quotes),
        Err(RuleRefusal::NoPremiumNearTarget)
    );
}

#[test]
fn test_pick_by_premium_refuses_until_both_limits_are_set() {
    let l = premium_ladder();
    let rule = ContractRule::parse("CE PREMIUM 7000 MISS 0").expect("rule");
    for limits in [
        RuleLimits::default(),
        RuleLimits {
            max_spread_bps: 0,
            ..LIMITS
        },
        RuleLimits {
            max_price_age_secs: 0,
            ..LIMITS
        },
    ] {
        assert_eq!(
            l.pick(&rule, true, 108_000, &limits, call_quote),
            Err(RuleRefusal::LimitsNotSet)
        );
    }
}

#[test]
fn test_strike_book_insert_ladder_limits_and_underlyings() {
    let key = |security_id| InstrumentKey {
        security_id,
        exchange_segment: 1,
    };
    let mut b = StrikeBook::new(LIMITS);
    assert_eq!((b.underlyings(), b.limits()), (0, LIMITS));
    b.insert(key(2885), premium_ladder());
    assert!(b.ladder(&key(2885)).is_some());
    assert!(b.ladder(&key(1)).is_none());
    // The same id on another segment is another instrument.
    assert!(
        b.ladder(&InstrumentKey {
            exchange_segment: 0,
            ..key(2885)
        })
        .is_none()
    );
    assert_eq!(b.underlyings(), 1);
}

proptest! {
    /// On a full index chain the listed count and brutex's fixed-grid sums are
    /// the same answer, for every spot and step.
    #[test]
    fn proptest_pick_equals_the_fixed_grid_on_a_full_chain(
        spot in 2_300_000i64..2_500_000,
        steps in -8i8..=8,
        put in any::<bool>(),
    ) {
        let leg = if put { OptionLeg::Pe } else { OptionLeg::Ce };
        let rule = ContractRule { leg, strike: StrikeRule::Steps(steps) };
        let up = if put { -i64::from(steps) } else { i64::from(steps) };
        let want = (spot + 2_500).div_euclid(5_000) * 5_000 + up * 5_000;
        let got = nifty().pick(&rule, true, spot, &LIMITS, no_quotes);
        prop_assert_eq!(got.map(|p| p.strike_paise), Ok(want));
    }

    /// Any list, any spot: the at-the-money strike is a nearest listed one,
    /// the higher of two equally near, and nothing overflows or panics.
    #[test]
    fn proptest_pick_at_the_money_is_the_nearest_listed_strike(
        strikes in proptest::collection::btree_set(1i64..=MAX_PAISE, 2..40),
        spot in any::<i64>(),
        near in 0usize..40,
        nudge in -3i64..=3,
    ) {
        let strikes: Vec<i64> = strikes.into_iter().collect();
        let l = ladder("RELIANCE", &strikes);
        for spot in [spot, strikes[near % strikes.len()] + nudge] {
            match strike_of(&l, "CE ATM", spot) {
                Ok(got) => {
                    let miss = (got - spot).abs();
                    for s in &strikes {
                        let other = (s - spot).abs();
                        prop_assert!(miss < other || (miss == other && got >= *s));
                    }
                }
                Err(why) => prop_assert!(matches!(
                    why,
                    RuleRefusal::NoSpot | RuleRefusal::SpotOffTheList
                )),
            }
        }
    }

    /// Any text and any quotes: never a panic, and an answer is always within
    /// the miss the rule allows, on a fresh two-sided quote.
    #[test]
    fn proptest_pick_by_premium_answers_only_within_its_limits(
        target in 1i64..20_000,
        max_miss in 0i64..3_000,
        buying in any::<bool>(),
        put in any::<bool>(),
        quotes in proptest::collection::vec(
            proptest::option::of((-5i64..20_000, -5i64..20_000, -1i64..200)), 18),
    ) {
        let leg = if put { OptionLeg::Pe } else { OptionLeg::Ce };
        let rule = ContractRule {
            leg,
            strike: StrikeRule::Premium { target_paise: target, max_miss_paise: max_miss },
        };
        let quote = |k: InstrumentKey| {
            let i = usize::try_from(k.security_id - 1).ok()?;
            quotes.get(i).copied().flatten().map(|(bid_paise, ask_paise, age_secs)| LegQuote {
                bid_paise,
                ask_paise,
                age_secs,
            })
        };
        if let Ok(p) = premium_ladder().pick(&rule, buying, 108_000, &LIMITS, quote) {
            let q = quote(p.key).expect("priced");
            let price = if buying { q.ask_paise } else { q.bid_paise };
            prop_assert!((price - target).abs() <= max_miss);
            prop_assert!(q.bid_paise >= 1 && q.bid_paise <= q.ask_paise);
            prop_assert!(q.age_secs <= 60);
        }
    }

    #[test]
    fn proptest_parse_never_panics_and_round_trips(text in "[A-Z0-9+ -]{0,30}") {
        if let Ok(rule) = ContractRule::parse(&text) {
            prop_assert_eq!(ContractRule::parse(&rule.to_string()), Ok(rule));
        }
    }
}
