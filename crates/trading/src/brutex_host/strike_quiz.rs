//! `check_strikes.csv`: the strike answers brutex publishes with a version, so
//! both repositories prove, before a version may be used, that one rule names
//! one strike on both sides.
//!
//! Strict CSV, header row, one case per row, all money in whole paise:
//!
//! `underlying,spot_paise,side,rule,strikes_paise,quotes_paise,expected`
//!
//! | Column | Holds |
//! |---|---|
//! | `underlying` | the name as Dhan's file spells it (it picks the fixed grid) |
//! | `side` | `buy` or `sell` |
//! | `rule` | the rule text (`strike_rule`) |
//! | `strikes_paise` | the listed strikes, `\|` between; `C` or `P` after one listed for a call or a put only |
//! | `quotes_paise` | empty, or one `bid:ask` (or `-`) per strike for the rule's own leg |
//! | `expected` | the strike, or the name of the refusal |
//!
//! The first case answered differently refuses the version. A version whose
//! signals name contracts by rule must bring the file. O(cases x strikes),
//! cold, once per load.

// O(1) EXEMPT: begin — cold path: runs once per strategy load, never per tick.
use tickvault_common::moneyness::OptionLeg;

use super::manifest::VerifiedFolder;
use super::recipe::CHECK_STRIKES;
use super::replay::Mismatch;
use super::strike_rule::{ContractRule, LegQuote, ListedLeg, RuleLimits, StrikeLadder};
use super::{InstrumentKey, Refusal};

const HEADER: &str = "underlying,spot_paise,side,rule,strikes_paise,quotes_paise,expected";

/// Limits that let every two-sided quote in a case through: the case tests the
/// choice, not today's safety limits.
const CASE_LIMITS: RuleLimits = RuleLimits {
    max_price_age_secs: 1,
    max_spread_bps: 10_000,
};

fn bad(row: usize, detail: impl Into<String>) -> Refusal {
    Refusal::BadCheckFile {
        name: CHECK_STRIKES.to_owned(),
        row,
        detail: detail.into(),
    }
}

/// Checks the folder's strike answers and returns how many matched: 0 when the
/// file is absent and `needed` is false.
///
/// # Errors
/// The file is needed and absent, malformed, or answers a case differently.
pub fn check_folder(folder: &VerifiedFolder, needed: bool) -> Result<usize, Refusal> {
    if !needed && !folder.has(CHECK_STRIKES) {
        return Ok(0);
    }
    check_strike_answers(folder.file(CHECK_STRIKES)?)
}

/// Runs every case of the file. See the module docs.
///
/// # Errors
/// The file holds no case, a case cannot be read, or an answer differs.
pub fn check_strike_answers(bytes: &[u8]) -> Result<usize, Refusal> {
    let text = std::str::from_utf8(bytes).map_err(|_| bad(0, "not UTF-8"))?;
    let mut rows = text.lines().map(|l| l.trim_end_matches('\r')).enumerate();
    match rows.next() {
        Some((_, HEADER)) => {}
        other => return Err(bad(0, format!("header {:?}", other.map(|(_, h)| h)))),
    }
    let mut checked = 0;
    for (i, line) in rows.filter(|(_, l)| !l.trim().is_empty()) {
        let row = i + 1;
        let (got, expected) = answer(row, line)?;
        if got != expected {
            return Err(Refusal::Replay(Box::new(Mismatch {
                file: CHECK_STRIKES.to_owned(),
                row,
                ts_ist: "-".to_owned(),
                key: None,
                field: "expected".to_owned(),
                expected: expected.to_owned(),
                got,
            })));
        }
        checked += 1;
    }
    if checked == 0 {
        return Err(bad(0, "no cases"));
    }
    Ok(checked)
}

/// tickvault's answer to one case, and the published one.
fn answer(row: usize, line: &str) -> Result<(String, &str), Refusal> {
    let c: Vec<&str> = line.split(',').collect();
    let [underlying, spot, side, rule, strikes, quotes, expected] = c.as_slice() else {
        return Err(bad(row, format!("{} columns, want 7", c.len())));
    };
    let spot: i64 = spot.parse().map_err(|_| bad(row, "spot_paise"))?;
    let buying = match *side {
        "buy" => true,
        "sell" => false,
        other => return Err(bad(row, format!("side {other:?}"))),
    };
    let mut legs = Vec::new();
    // Strike i's call is id 2i + 1 and its put 2i + 2.
    let mut ids = 1u64..;
    for token in strikes.split('|') {
        let (digits, only) = match token.as_bytes().last() {
            Some(b'C') => (&token[..token.len() - 1], Some(OptionLeg::Ce)),
            Some(b'P') => (&token[..token.len() - 1], Some(OptionLeg::Pe)),
            _ => (token, None),
        };
        let strike_paise: i64 = digits
            .parse()
            .map_err(|_| bad(row, format!("strike {token:?}")))?;
        for &leg in OptionLeg::ALL {
            let id = ids.next();
            if only.is_none_or(|o| o == leg) {
                legs.push(ListedLeg {
                    strike_paise,
                    leg,
                    security_id: id,
                });
            }
        }
    }
    let prices = read_quotes(row, quotes)?;
    let listed = strikes.split('|').count();
    if !prices.is_empty() && prices.len() != listed {
        return Err(bad(row, "one quote per strike"));
    }
    let quote = |key: InstrumentKey| {
        let i = usize::try_from(key.security_id.checked_sub(1)? / 2).ok()?;
        prices.get(i).copied().flatten()
    };
    let picked = ContractRule::parse(rule).and_then(|rule| {
        StrikeLadder::new(underlying, 0, 0, legs)
            .ok_or(super::strike_rule::RuleRefusal::NoStrikeList)?
            .pick(&rule, buying, spot, &CASE_LIMITS, quote)
    });
    let got = match picked {
        Ok(p) => p.strike_paise.to_string(),
        Err(why) => why.as_str().to_owned(),
    };
    Ok((got, *expected))
}

fn read_quotes(row: usize, text: &str) -> Result<Vec<Option<LegQuote>>, Refusal> {
    if text.is_empty() {
        return Ok(Vec::new());
    }
    text.split('|')
        .map(|token| {
            if token == "-" {
                return Ok(None);
            }
            token
                .split_once(':')
                .and_then(|(bid, ask)| {
                    Some(LegQuote {
                        bid_paise: bid.parse().ok()?,
                        ask_paise: ask.parse().ok()?,
                        age_secs: 0,
                    })
                })
                .map(Some)
                .ok_or_else(|| bad(row, format!("quote {token:?}")))
        })
        .collect()
}
// O(1) EXEMPT: end

#[cfg(test)]
mod tests {
    use super::*;
    use crate::brutex_host::audit::CollectAlerts;
    use crate::brutex_host::engine::{IntentKind, IntentSink, OrderIntent, ReferenceDouble, Side};
    use crate::brutex_host::fixture::{FIXTURE_COMMIT, write_demo_fixture};
    use crate::brutex_host::loader::{LoadContext, LoadOutcome, load};
    use crate::brutex_host::manifest::manifest_json_for;
    use crate::brutex_host::recipe::{CHECK_CANDLES, CHECK_SIGNALS, CHECK_VALUES, RECIPE_FILE};
    use proptest::prelude::*;

    fn run(cases: &str) -> Result<usize, Refusal> {
        check_strike_answers(format!("{HEADER}\n{cases}").as_bytes())
    }

    #[test]
    fn test_check_strike_answers_passes_the_written_cases() {
        let cases = "\
NIFTY,2402500,buy,CE ATM,2395000|2400000|2405000|2410000,,2405000
NIFTY,2402499,buy,PE ITM-1,2395000|2400000|2405000|2410000,,2405000
NIFTY,2400000,buy,CE OTM+1,2395000|2400000|2410000,,differs_from_the_fixed_grid
RELIANCE,130000,buy,CE ITM-1,125000P|130000|135000,,leg_not_listed
RELIANCE,130000,buy,PE ITM-9,125000|130000|135000,,past_the_last_strike
RELIANCE,0,buy,CE ATM,125000|130000,,no_spot
RELIANCE,130000,buy,CE DELTA 0.2,125000|130000,,delta_needs_live_greeks
RELIANCE,130000,buy,CE PREMIUM 5000 MISS 200,125000|130000|135000,9900:10000|4900:5000|2900:3000,130000
RELIANCE,130000,sell,CE PREMIUM 5000 MISS 50,125000|130000|135000,9900:10000|4900:5000|-,no_premium_near_target
";
        assert_eq!(run(cases), Ok(9));
        assert_eq!(run(&cases.replace('\n', "\r\n")), Ok(9));
    }

    /// The lower strike on a tie is a different answer: refused by row.
    #[test]
    fn test_check_strike_answers_refuses_the_first_difference() {
        let cases = "\
NIFTY,2400000,buy,CE ATM,2395000|2400000|2405000,,2400000
NIFTY,2402500,buy,CE ATM,2395000|2400000|2405000,,2400000
";
        let Err(Refusal::Replay(m)) = run(cases) else {
            panic!("the tie must differ");
        };
        assert_eq!(
            (m.row, m.expected.as_str(), m.got.as_str()),
            (3, "2400000", "2405000")
        );
    }

    #[test]
    fn test_check_strike_answers_refuses_a_malformed_file() {
        for cases in [
            "",
            "\n\n",
            "NIFTY,1,buy,CE ATM,1|2,",
            "NIFTY,x,buy,CE ATM,1|2,,1",
            "NIFTY,1,hold,CE ATM,1|2,,1",
            "NIFTY,1,buy,CE ATM,1|b,,1",
            "NIFTY,1,buy,CE ATM,,,1",
            "NIFTY,1,buy,CE ATM,1|2,5:6,1",
            "NIFTY,1,buy,CE ATM,1|2,5|6,1",
        ] {
            assert!(
                matches!(run(cases), Err(Refusal::BadCheckFile { .. })),
                "{cases:?}"
            );
        }
        assert!(check_strike_answers(b"").is_err());
        assert!(check_strike_answers(b"\xff\xfe").is_err());
        assert!(check_strike_answers(b"wrong,header\n").is_err());
    }

    /// The demo version with `signals` as its signals file and, if given, a
    /// strike file, loaded through the real loader.
    fn load_with(
        tag: &str,
        signals: impl Fn(&str) -> String,
        strikes: Option<&str>,
    ) -> LoadOutcome {
        let root =
            std::env::temp_dir().join(format!("tv-strike-quiz-{tag}-{}", std::process::id()));
        let folder = write_demo_fixture(&root).expect("fixture")[0].clone();
        let version = folder.join("v1");
        let old = std::fs::read_to_string(version.join(CHECK_SIGNALS)).expect("signals");
        std::fs::write(version.join(CHECK_SIGNALS), signals(&old)).expect("write");
        let mut names = vec![RECIPE_FILE, CHECK_CANDLES, CHECK_VALUES, CHECK_SIGNALS];
        if let Some(text) = strikes {
            std::fs::write(version.join(CHECK_STRIKES), text).expect("write");
            names.push(CHECK_STRIKES);
        }
        let bodies: Vec<(&str, Vec<u8>)> = names
            .into_iter()
            .map(|n| (n, std::fs::read(version.join(n)).expect("read")))
            .collect();
        let listed: Vec<(&str, &[u8])> = bodies.iter().map(|(n, b)| (*n, b.as_slice())).collect();
        std::fs::write(version.join("manifest.json"), manifest_json_for(&listed)).expect("write");
        let ctx = LoadContext {
            built_commit: FIXTURE_COMMIT,
            trading_day: "2026-10-30",
            at_ist: "2026-10-30T08:40:00+05:30",
            is_known: &|_| true,
        };
        let out = load(
            &folder,
            &ctx,
            &mut ReferenceDouble::new(),
            None,
            &mut CollectAlerts::default(),
        );
        std::fs::remove_dir_all(&root).expect("clean up");
        out
    }

    /// The signals file with the optional rule column, `rule` on every signal.
    fn with_rules(text: &str, rule: &str) -> String {
        text.lines()
            .enumerate()
            .map(|(i, l)| match i {
                0 => format!("{l},contract_rule\n"),
                _ if l.contains(",none,") => format!("{l},\n"),
                _ => format!("{l},{rule}\n"),
            })
            .collect()
    }

    fn details(out: &LoadOutcome) -> String {
        out.events.iter().map(|e| e.detail.as_str()).collect()
    }

    const GOOD: &str = "underlying,spot_paise,side,rule,strikes_paise,quotes_paise,expected\n\
                        NIFTY,2402500,buy,CE ATM,2400000|2405000,,2405000\n";

    #[test]
    fn test_check_folder_is_run_by_the_loader() {
        let plain = load_with("plain", str::to_owned, None);
        assert!(plain.live.is_some(), "{}", details(&plain));
        let empty_column = load_with("empty", |s| with_rules(s, ""), None);
        assert!(empty_column.live.is_some(), "{}", details(&empty_column));
        let good = load_with("good", str::to_owned, Some(GOOD));
        assert!(good.live.is_some(), "{}", details(&good));
        assert!(details(&good).contains("1 strike answers matched"));
        let wrong = load_with(
            "wrong",
            str::to_owned,
            Some(&GOOD.replace(",,2405000", ",,2400000")),
        );
        assert!(wrong.live.is_none());
        assert!(details(&wrong).contains("strike answers"));
    }

    /// Signals that name contracts by rule need the strike file, and the
    /// engine must name the same rule.
    #[test]
    fn test_check_folder_needs_the_file_when_signals_name_rules() {
        let missing = load_with("missing", |s| with_rules(s, "CE ATM"), None);
        assert!(missing.live.is_none());
        assert!(details(&missing).contains(CHECK_STRIKES));
        // The toy engine names no rule, so the replay sees the difference.
        let unnamed = load_with("unnamed", |s| with_rules(s, "CE ATM"), Some(GOOD));
        assert!(unnamed.live.is_none());
        assert!(
            details(&unnamed).contains("contract_rule: expected CE ATM, got none"),
            "{}",
            details(&unnamed)
        );
        let unreadable = load_with("unreadable", |s| with_rules(s, "CE SOMETHING"), Some(GOOD));
        assert!(unreadable.live.is_none());
        assert!(details(&unreadable).contains("bad_rule"));
    }

    #[test]
    fn test_push_by_rule_and_rule_of_keep_each_rule_with_its_intent() {
        let intent = OrderIntent {
            key: InstrumentKey {
                security_id: 13,
                exchange_segment: 0,
            },
            timeframe: 0,
            kind: IntentKind::Entry,
            side: Side::Buy,
            qty_lots: 1,
            entry_price: 0.0,
            stop_loss: 0.0,
            target: 0.0,
            intent_id: 1,
            at_ist_secs: 0,
        };
        let rule = ContractRule::parse("CE ATM").expect("rule");
        let mut sink = IntentSink::with_capacity(2);
        assert!(sink.push(intent));
        assert!(sink.push_by_rule(intent, rule));
        assert!(!sink.push_by_rule(intent, rule), "full");
        assert_eq!(
            (sink.rule_of(0), sink.rule_of(1), sink.rule_of(2)),
            (None, Some(rule), None)
        );
        assert_eq!((sink.intents().len(), sink.overflowed()), (2, 1));
        sink.clear();
        assert_eq!(sink.rule_of(1), None);
    }

    proptest! {
        #[test]
        fn proptest_check_strike_answers_never_panics(
            cases in "([A-Z]{0,3},[0-9-]{0,20},(buy|sell),(CE|PE) (ATM|ITM-[0-9]|OTM\\+[0-9]),[0-9CP|-]{0,30},[0-9:|-]{0,20},[0-9]{0,4}\n){0,4}",
        ) {
            let _ = run(&cases);
        }
    }
}
