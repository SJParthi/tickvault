//! The day's strike lists, from the contract file the morning download already
//! writes. Two readers:
//!
//! - **Paper orders named by a rule** (`[strike_rules] enabled`, off): one
//!   [`StrikeBook`] built when the live paper chain starts, from the option
//!   chains tickvault streams (NSE: nearly every share also has a BSE chain
//!   under the same name). A chain that is not in it is refused; exits never
//!   need it. The chain's own setup is read from the same file, so a chain
//!   that could start has the file.
//! - **A read-only morning check** (`daily_check`): once per day, as soon as
//!   today's file is there, compare the lists with the last earlier file's and
//!   with the fixed gaps brutex counts on. Log lines only: no page, no metric,
//!   no table (the file itself is copied to the cold bucket every day, so
//!   nothing new needs saving).
//!
//! The expiry is the one tickvault streams for that underlying
//! (`expiry_scope_check::build_expiry_index`, the subscribe check's own rule):
//! an index's nearest, and for a share the next one on its own expiry day. A
//! strategy that wants a later expiry gets no list for it.
//!
//! Cold: O(file rows) per build, on its own task or before the chain's thread
//! starts, never the frame drain.

use std::collections::BTreeMap;
use std::time::Duration;

use chrono::NaiveDate;
use tickvault_common::constants::CHAIN_1M_UNDERLYINGS;
use tickvault_common::error_code::ErrorCode;
use tickvault_common::moneyness::{OptionLeg, observed_finest_step_paise};
use tickvault_common::strike_rules_config::StrikeRulesConfig;
use tickvault_common::types::ExchangeSegment;
use tickvault_core::instrument::master_csv::InstrumentClass;
use tickvault_storage::ltt_correction::ist_day_date;
use tickvault_trading::brutex_host::InstrumentKey;
use tickvault_trading::brutex_host::strike_rule::{
    ListedLeg, RuleLimits, StrikeBook, StrikeLadder,
};
use tracing::{info, warn};

use crate::contract_facts_boot::earlier_file;
use crate::dhan_contract_universe::{
    ContractRow, attached_stock_symbols, authorized_equity_index_option_segment,
    read_contract_artifact,
};
use crate::expiry_scope_check::{artifact_option_segment, build_expiry_index, ymd_of};

/// Between looks for today's file.
const FILE_POLL_SECS: u64 = 300;
/// Problems named in one log line.
const NAMED_PROBLEMS: usize = 20;

/// The symbol map of the day: the spot instrument of each share.
type SymbolMap = std::collections::HashMap<String, (u64, u8)>;

/// `(derivative segment, index option?, underlying as the file spells it)`.
type Bucket<'a> = (u8, bool, &'a str);

/// The option segment of a contract row, or `None` to leave it out.
type SegmentOf = fn(&ContractRow) -> Option<ExchangeSegment>;

/// Option segment streamed on the main feed: NSE `OPTIDX`/`OPTSTK` -> `NSE_FNO`,
/// BSE `"SENSEX"` `OPTIDX` -> `BSE_FNO` (refusing `BANKEX`, `SENSEX50`, and all
/// BSE `OPTSTK`).
fn streamed_option_segment(row: &ContractRow) -> Option<ExchangeSegment> {
    let class = InstrumentClass::from_master_field(&row.c);
    authorized_equity_index_option_segment(class, &row.x, &row.u)
}

/// Option segment from the contract artifact exchange field alone (for the
/// read-only morning check).
fn row_artifact_option_segment(row: &ContractRow) -> Option<ExchangeSegment> {
    artifact_option_segment(&row.x)
}

/// The current expiry's strike list of every underlying in the file on the
/// exchanges `segment_of` admits. O(rows).
fn current_lists(
    rows: &[ContractRow],
    today_ymd: u32,
    segment_of: SegmentOf,
) -> BTreeMap<Bucket<'_>, StrikeLadder> {
    let index = build_expiry_index(rows, today_ymd, None);
    let mut legs: BTreeMap<Bucket<'_>, (u32, Vec<ListedLeg>)> = BTreeMap::new();
    for row in rows {
        let is_index = match row.c.as_str() {
            "OPTIDX" => true,
            "OPTSTK" => false,
            _ => continue,
        };
        let (Some(segment), Some(leg)) = (segment_of(row), OptionLeg::parse(&row.l)) else {
            continue;
        };
        if index.current_expiry_of(row, segment) != Some(row.e) {
            continue;
        }
        // An id the file gives to two contracts names neither.
        let known = row.i != 0 && !index.ambiguous.contains(&(row.i, segment));
        legs.entry((segment.binary_code(), is_index, row.u.trim()))
            .or_insert_with(|| (row.e, Vec::new()))
            .1
            .push(ListedLeg {
                strike_paise: row.s,
                leg,
                security_id: known.then_some(row.i),
            });
    }
    legs.into_iter()
        .filter_map(|(bucket, (expiry, legs))| {
            StrikeLadder::new(bucket.2, bucket.0, expiry, legs).map(|l| (bucket, l))
        })
        .collect()
}

/// The spot instrument an option chain's signals come from.
fn spot_key(bucket: &Bucket<'_>, symbols: &SymbolMap) -> Option<InstrumentKey> {
    let (security_id, exchange_segment) = if bucket.1 {
        let (id, _) = CHAIN_1M_UNDERLYINGS
            .iter()
            .find(|(_, name)| *name == bucket.2)?;
        (*id, ExchangeSegment::IdxI.binary_code())
    } else {
        *symbols.get(bucket.2)?
    };
    Some(InstrumentKey {
        security_id,
        exchange_segment,
    })
}

/// Builds the book from the chains tickvault streams
/// (`authorized_equity_index_option_segment`, the subscriber's own rule: NSE
/// `OPTIDX`/`OPTSTK` + BSE `SENSEX` `OPTIDX`), and says how many have no usable
/// spot instrument (unknown, or shared by two chains). O(rows).
#[must_use]
fn build_strike_book(
    rows: &[ContractRow],
    today_ymd: u32,
    symbols: &SymbolMap,
    limits: RuleLimits,
) -> (StrikeBook, usize) {
    let mut by_spot: BTreeMap<InstrumentKey, Option<StrikeLadder>> = BTreeMap::new();
    let mut left_out = 0;
    for (bucket, ladder) in current_lists(rows, today_ymd, streamed_option_segment) {
        match spot_key(&bucket, symbols) {
            None => left_out += 1,
            Some(key) => {
                by_spot
                    .entry(key)
                    // Two chains on one instrument: neither is known to be it.
                    .and_modify(|held| *held = None)
                    .or_insert(Some(ladder));
            }
        }
    }
    let mut book = StrikeBook::new(limits);
    for (key, ladder) in by_spot {
        match ladder {
            Some(l) => book.insert(key, l),
            None => left_out += 1,
        }
    }
    (book, left_out)
}

fn iso(day: NaiveDate) -> String {
    day.format("%Y-%m-%d").to_string()
}

/// [`build_strike_book`] with the stock names the contract attach uses, its
/// stand-ins included: a day without the index lists' mapping, or a renamed
/// company, still streams its options.
fn book_of_day(day: NaiveDate, rows: &[ContractRow], limits: RuleLimits) -> (StrikeBook, usize) {
    let symbols = attached_stock_symbols(&iso(day), rows);
    build_strike_book(rows, ymd_of(day), &symbols, limits)
}

/// The strike lists for a paper chain set up for `trading_day` (IST day
/// number). `None` when the switch is off (`strike_rules_off`); a book with no
/// list when the day's contract file cannot be read (`no_strike_list`). Either way
/// every entry named by a rule is refused. Cold, once per chain start.
#[must_use]
pub fn strike_book_for(config: &StrikeRulesConfig, trading_day: i64) -> Option<StrikeBook> {
    if !config.enabled {
        return None;
    }
    let limits = RuleLimits {
        max_price_age_secs: config.max_price_age_secs,
        max_spread_bps: config.max_spread_bps,
    };
    let built = ist_day_date(trading_day)
        .ok_or_else(|| "the trading day is not a date".to_owned())
        .and_then(|day| {
            let rows = read_contract_artifact(&iso(day)).map_err(|e| e.to_string())?;
            Ok(book_of_day(day, &rows, limits))
        });
    match built {
        Ok((book, left_out)) => {
            info!(
                underlyings = book.underlyings(),
                left_out, "strike rules: today's strike lists are ready for paper orders"
            );
            Some(book)
        }
        Err(e) => {
            warn!(
                code = ErrorCode::OrderReady01GateRefused.code_str(),
                source = "strike_lists_missing",
                error = e.as_str(),
                "strike rules: today's strike lists could not be built; every paper entry named \
                 by a rule is refused"
            );
            Some(StrikeBook::new(limits))
        }
    }
}

/// What the morning check found.
#[derive(Debug, Default, PartialEq, Eq)]
struct ListReport {
    chains: usize,
    strikes: usize,
    /// Strikes listed for a call or a put only.
    one_sided: usize,
    /// New strikes on an expiry both files hold (the exchange adds them as the
    /// price moves).
    added: usize,
    /// A fixed gap the file does not agree with, strikes that disappeared, and
    /// chains that are gone, by name.
    problems: Vec<String>,
}

/// Compares today's lists with the earlier ones and with the fixed gaps.
/// O(strikes log strikes).
fn compare_lists(
    today: &BTreeMap<Bucket<'_>, StrikeLadder>,
    earlier: Option<&BTreeMap<Bucket<'_>, StrikeLadder>>,
) -> ListReport {
    let mut r = ListReport {
        chains: today.len(),
        ..ListReport::default()
    };
    for (bucket, ladder) in today {
        let strikes: Vec<i64> = ladder.strikes().collect();
        r.strikes += strikes.len();
        r.one_sided += ladder.one_sided();
        if let Some(want) = ladder.grid_step_paise() {
            let got = observed_finest_step_paise(&strikes).unwrap_or(0);
            if got != want {
                r.problems.push(format!(
                    "{}: strikes are {got} paise apart, {want} expected",
                    bucket.2
                ));
            }
        }
    }
    for (bucket, old) in earlier.into_iter().flatten() {
        let Some(new) = today.get(bucket) else {
            r.problems
                .push(format!("{}: no strike list today", bucket.2));
            continue;
        };
        if new.expiry_ymd() != old.expiry_ymd() {
            continue;
        }
        let now: std::collections::BTreeSet<i64> = new.strikes().collect();
        let before: std::collections::BTreeSet<i64> = old.strikes().collect();
        r.added += now.difference(&before).count();
        let gone = before.difference(&now).count();
        if gone > 0 {
            r.problems.push(format!(
                "{}: {gone} of {} strikes are gone from expiry {}",
                bucket.2,
                before.len(),
                new.expiry_ymd()
            ));
        }
    }
    r
}

/// The check for one day; `None` until today's file can be read.
fn check_day(today: NaiveDate) -> Option<ListReport> {
    let rows = read_contract_artifact(&iso(today)).ok()?;
    let ymd = ymd_of(today);
    let old_rows = earlier_file(today);
    // Both under today's date, so an expiry that has passed is not compared.
    let old = old_rows
        .as_deref()
        .map(|r| current_lists(r, ymd, row_artifact_option_segment));
    let new = current_lists(&rows, ymd, row_artifact_option_segment);
    Some(compare_lists(&new, old.as_ref()))
}

fn log_report(today: NaiveDate, r: &ListReport) {
    info!(
        day = %today,
        chains = r.chains,
        strikes = r.strikes,
        one_sided = r.one_sided,
        added = r.added,
        problems = r.problems.len(),
        "strike lists: checked against the last ones and the fixed gaps"
    );
    if !r.problems.is_empty() {
        let named: Vec<&str> = r
            .problems
            .iter()
            .take(NAMED_PROBLEMS)
            .map(String::as_str)
            .collect();
        warn!(
            day = %today,
            total = r.problems.len(),
            first = %named.join("; "),
            "strike lists: something changed that should not have"
        );
    }
}

async fn run_daily_check() {
    let mut done: Option<NaiveDate> = None;
    loop {
        if let Some(today) = ist_day_date(crate::trade_safety::ist_day_now())
            && done != Some(today)
        {
            match tokio::task::spawn_blocking(move || check_day(today)).await {
                Ok(Some(report)) => {
                    log_report(today, &report);
                    done = Some(today);
                }
                Ok(None) => {}
                Err(e) => warn!(error = %e, "strike lists: the morning check did not finish"),
            }
        }
        tokio::time::sleep(Duration::from_secs(FILE_POLL_SECS)).await;
    }
}

/// Starts the read-only morning check when `daily_check` is on. Cold, once per
/// process.
// TEST-EXEMPT: tokio::spawn wrapper over check_day / compare_lists (tested); its call is in live_fill::boot.
pub fn spawn_daily_strike_check(config: &StrikeRulesConfig) {
    if config.daily_check {
        let _check = tokio::spawn(run_daily_check());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tickvault_trading::brutex_host::strike_rule::{ContractRule, RuleRefusal};

    const TODAY: u32 = 20_261_224;

    fn row(
        class: &str,
        underlying: &str,
        expiry: u32,
        strike: i64,
        leg: &str,
        id: u64,
    ) -> ContractRow {
        ContractRow {
            i: id,
            x: "NSE".to_owned(),
            c: class.to_owned(),
            e: expiry,
            s: strike,
            l: leg.to_owned(),
            u: underlying.to_owned(),
            z: 65,
        }
    }

    /// A chain with both legs at each strike; ids run up from `first_id`.
    fn chain(
        class: &str,
        underlying: &str,
        expiry: u32,
        strikes: &[i64],
        first_id: u64,
    ) -> Vec<ContractRow> {
        (first_id..)
            .step_by(2)
            .zip(strikes)
            .flat_map(|(id, &s)| {
                [
                    row(class, underlying, expiry, s, "CE", id),
                    row(class, underlying, expiry, s, "PE", id + 1),
                ]
            })
            .collect()
    }

    fn symbols() -> SymbolMap {
        SymbolMap::from([
            ("RELIANCE".to_owned(), (2885, 1)),
            ("TWIN-A".to_owned(), (500, 1)),
            ("TWIN-B".to_owned(), (500, 1)),
        ])
    }

    const LIMITS: RuleLimits = RuleLimits {
        max_price_age_secs: 60,
        max_spread_bps: 0,
    };

    fn key(security_id: u64, exchange_segment: u8) -> InstrumentKey {
        InstrumentKey {
            security_id,
            exchange_segment,
        }
    }

    fn pick(
        book: &StrikeBook,
        spot_key: InstrumentKey,
        rule: &str,
        spot: i64,
    ) -> Result<u64, RuleRefusal> {
        book.ladder(&spot_key)
            .ok_or(RuleRefusal::NoStrikeList)?
            .pick(&ContractRule::parse(rule)?, true, spot, &LIMITS, |_| None)
            .map(|p| p.key.security_id)
    }

    #[test]
    fn test_build_strike_book_uses_the_streamed_expiry_of_each_underlying() {
        let mut rows = chain("OPTIDX", "NIFTY", TODAY, &[2_400_000, 2_405_000], 100);
        // A later index expiry, and a share whose own expiry is today.
        rows.extend(chain(
            "OPTIDX",
            "NIFTY",
            20_261_231,
            &[2_400_000, 2_405_000],
            200,
        ));
        rows.extend(chain("OPTSTK", "RELIANCE", TODAY, &[130_000, 132_000], 300));
        rows.extend(chain(
            "OPTSTK",
            "RELIANCE",
            20_270_128,
            &[130_000, 132_000],
            400,
        ));
        rows.extend(chain(
            "OPTSTK",
            "NOT-MAPPED",
            20_270_128,
            &[1_000, 2_000],
            500,
        ));
        rows.extend(chain(
            "OPTIDX",
            "FINNIFTY",
            20_270_128,
            &[1_000, 2_000],
            600,
        ));
        rows.push(row("FUTIDX", "NIFTY", TODAY, 0, "", 700));
        let (book, left_out) = build_strike_book(&rows, TODAY, &symbols(), LIMITS);
        assert_eq!((book.underlyings(), left_out), (2, 2));
        assert_eq!(pick(&book, key(13, 0), "CE ATM", 2_400_000), Ok(100));
        assert_eq!(pick(&book, key(13, 0), "PE ATM", 2_402_500), Ok(103));
        assert_eq!(pick(&book, key(2885, 1), "CE ATM", 130_000), Ok(400));
        assert_eq!(
            pick(&book, key(2885, 0), "CE ATM", 130_000),
            Err(RuleRefusal::NoStrikeList),
            "the id alone is not the instrument"
        );
    }

    #[test]
    fn test_build_strike_book_leaves_out_what_the_file_does_not_settle() {
        // Two chains on one spot instrument.
        let mut rows = chain("OPTSTK", "TWIN-A", 20_270_128, &[1_000, 2_000], 100);
        rows.extend(chain("OPTSTK", "TWIN-B", 20_270_128, &[1_000, 2_000], 200));
        // One id on two live contracts: the strike stays, picking it refuses.
        let mut reliance = chain(
            "OPTSTK",
            "RELIANCE",
            20_270_128,
            &[130_000, 132_000, 134_000],
            300,
        );
        reliance[2].i = 100;
        rows.extend(reliance);
        let (book, left_out) = build_strike_book(&rows, TODAY, &symbols(), LIMITS);
        assert_eq!((book.underlyings(), left_out), (1, 1));
        let spot = key(2885, 1);
        assert_eq!(
            pick(&book, spot, "CE ATM", 132_000),
            Err(RuleRefusal::LegNotListed)
        );
        assert_eq!(pick(&book, spot, "PE ATM", 132_000), Ok(303));
        assert_eq!(pick(&book, spot, "CE OTM+1", 132_000), Ok(304));
        let (empty, left_out) = build_strike_book(&[], TODAY, &symbols(), LIMITS);
        assert_eq!((empty.underlyings(), left_out), (0, 0));
    }

    /// Nearly every share has a BSE chain under the same name (216 of 218 in
    /// the file of 24 December 2026). Only the streamed NSE share chain and
    /// BSE SENSEX `OPTIDX` are admitted; BSE `OPTSTK`, `BANKEX`, and
    /// `SENSEX50` remain refused.
    #[test]
    fn test_build_strike_book_ignores_the_bse_chain_of_the_same_share() {
        let strikes = [130_000, 132_000];
        let sensex_strikes = [8_000_000, 8_010_000];
        let mut rows = chain("OPTSTK", "RELIANCE", 20_270_128, &strikes, 100);
        let bse_start = rows.len();
        rows.extend(chain("OPTSTK", "RELIANCE", 20_270_128, &strikes, 200));
        rows.extend(chain("OPTIDX", "SENSEX", 20_261_231, &sensex_strikes, 300));
        rows.extend(chain("OPTIDX", "BANKEX", 20_261_231, &sensex_strikes, 400));
        rows.extend(chain(
            "OPTIDX",
            "SENSEX50",
            20_261_231,
            &sensex_strikes,
            500,
        ));
        for r in &mut rows[bse_start..] {
            r.x = "BSE".to_owned();
        }
        let (book, left_out) = build_strike_book(&rows, TODAY, &symbols(), LIMITS);
        assert_eq!((book.underlyings(), left_out), (2, 0));
        assert_eq!(pick(&book, key(2885, 1), "CE ATM", 130_000), Ok(100));
        assert_eq!(
            book.ladder(&key(51, 0))
                .expect("SENSEX ladder")
                .pick(
                    &ContractRule::parse("CE ATM").expect("rule"),
                    true,
                    8_000_000,
                    &LIMITS,
                    |_| None
                )
                .map(|p| p.key),
            Ok(key(300, ExchangeSegment::BseFno.binary_code()))
        );
        // The read-only morning check sees NSE RELIANCE and authorized BSE SENSEX
        // (`build_expiry_index` excludes unauthorized BSE BANKEX/SENSEX50/OPTSTK).
        assert_eq!(
            current_lists(&rows, TODAY, row_artifact_option_segment).len(),
            2
        );
    }

    #[test]
    fn test_strike_book_for_is_none_when_off_and_empty_without_a_file() {
        let off = StrikeRulesConfig::default();
        assert!(strike_book_for(&off, 20_446).is_none());
        let on = StrikeRulesConfig {
            enabled: true,
            max_price_age_secs: 60,
            ..off
        };
        // IST day 0 (1970) has no contract file; an impossible day no date.
        for day in [0, i64::MAX] {
            let book = strike_book_for(&on, day).expect("on");
            assert_eq!(book.underlyings(), 0);
            assert_eq!(book.limits().max_price_age_secs, 60);
        }
    }

    /// The morning the index lists' mapping is never written: the attach takes
    /// the stocks from the F&O list beside it and streams their options, so
    /// the strike lists must be there too, the index one first of all.
    #[test]
    fn test_regression_book_of_day_works_without_the_index_mapping() {
        use crate::dhan_universe::{fno_underlying_artifact_path, mapping_artifact_path};
        // No other test uses this date or the week before it.
        let date = NaiveDate::from_ymd_opt(2097, 9, 17).expect("date");
        let day = iso(date);
        let mut rows = chain("OPTIDX", "NIFTY", 20_970_924, &[2_400_000, 2_405_000], 100);
        rows.extend(chain(
            "OPTSTK",
            "RELIANCE",
            20_970_924,
            &[130_000, 132_000],
            300,
        ));
        let path = fno_underlying_artifact_path(&day);
        std::fs::create_dir_all(path.parent().expect("folder")).expect("folder");
        std::fs::write(
            &path,
            r#"{"count":1,"mappings":[{"index_name":"F","symbol":"RELIANCE","isin":"I",
                "security_id":2885,"exchange_segment":1}]}"#,
        )
        .expect("F&O list");
        assert!(!mapping_artifact_path(&day).exists());
        let (book, left_out) = book_of_day(date, &rows, LIMITS);
        let _ = std::fs::remove_file(&path);
        assert_eq!((book.underlyings(), left_out), (2, 0));
        assert_eq!(pick(&book, key(13, 0), "CE ATM", 2_400_000), Ok(100));
        assert_eq!(pick(&book, key(2885, 1), "CE ATM", 130_000), Ok(300));
    }

    #[test]
    fn test_compare_lists_names_gaps_lost_strikes_and_lost_chains() {
        let mut old = chain(
            "OPTIDX",
            "NIFTY",
            20_261_229,
            &[2_400_000, 2_405_000, 2_410_000],
            1,
        );
        old.extend(chain(
            "OPTSTK",
            "RELIANCE",
            20_270_128,
            &[130_000, 132_000, 134_000],
            100,
        ));
        old.extend(chain("OPTSTK", "GONE", 20_270_128, &[1_000, 2_000], 200));
        old.extend(chain("OPTSTK", "ROLLED", TODAY, &[1_000, 2_000], 300));
        old.extend(chain("OPTSTK", "ROLLED", 20_270_128, &[1_000, 2_000], 400));
        let mut new = chain(
            "OPTIDX",
            "NIFTY",
            20_261_229,
            &[2_400_000, 2_410_000, 2_420_000],
            1,
        );
        new.extend(chain(
            "OPTSTK",
            "RELIANCE",
            20_270_128,
            &[130_000, 132_000, 134_000, 136_000],
            100,
        ));
        new.extend(chain("OPTSTK", "ROLLED", 20_270_128, &[1_000, 2_000], 400));
        let old = current_lists(&old, TODAY, row_artifact_option_segment);
        let new = current_lists(&new, TODAY, row_artifact_option_segment);
        let r = compare_lists(&new, Some(&old));
        assert_eq!((r.chains, r.strikes, r.one_sided, r.added), (3, 9, 0, 2));
        assert_eq!(
            r.problems,
            vec![
                "NIFTY: strikes are 10000 paise apart, 5000 expected".to_owned(),
                "GONE: no strike list today".to_owned(),
                "NIFTY: 1 of 3 strikes are gone from expiry 20261229".to_owned(),
            ]
        );
        // Nothing to compare with: only the fixed gap is checked.
        let r = compare_lists(&new, None);
        assert_eq!((r.added, r.problems.len()), (0, 1));
    }
}
