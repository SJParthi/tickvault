//! The last open interest of the previous session, for the change-of-OI column.
//!
//! One task, off the price path. On a session day it reads `candles_1m` of the
//! last session day once: one bounded query, one row a contract, the newest
//! bar that carries open interest. Until it succeeds every change reads "no
//! number from the last session"; nothing waits for it.
//!
//! What is taken:
//!
//! - Dhan gives an expired contract's id to a new one, so a number counts only
//!   when the contract's NAME is the same on both days.
//! - The whole read is refused when the newest bar is more than
//!   [`CLOSE_SLACK_SECS`] before options stopped trading that day: a day that
//!   stopped early would give changes that look like today's.
//! - A contract that never carried open interest is left out, never stored
//!   as 0.
//!
//! It is the last number WE received, not the exchange's end-of-day figure. A
//! contract that did not trade in the last session has no bar of it, so its
//! change is not known, even when it held open interest.
//!
//! Cost: QuestDB reads one day of 1-minute bars (millions of rows, a second or
//! two, not measured on the server), normally before 09:00. A restart during
//! the session reads it once then. A read that failed is tried again no sooner
//! than [`RETRY_SECS`] later, at most [`MAX_TRIES`] times a day.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwapOption;
use chrono::NaiveDate;
use tickvault_common::config::{ApplicationConfig, QuestDbConfig};
use tickvault_common::constants::{
    EXCHANGE_SEGMENT_BSE_FNO, EXCHANGE_SEGMENT_MCX_COMM, EXCHANGE_SEGMENT_NSE_FNO,
};
use tickvault_common::contract_clock::{DerivativeKind, SessionKind, contract_close};
use tickvault_common::feed::Feed;
use tickvault_common::segment::segment_str_to_code;
use tickvault_common::session_window::mcx_close_secs_of_day_ist;
use tickvault_common::trading_calendar::TradingCalendar;
use tickvault_common::types::OptionType;
use tickvault_storage::ltt_correction::{date_ist_day, ist_day_date};
use tickvault_trading::brutex_host::contract_sheet::ContractLookup;
use tickvault_trading::candles::tf_index::TfIndex;
use tracing::{info, warn};

use super::layout::{McxContractsDay, is_admitted_option_fact};
use super::tap::holds_options;
use super::{ContractKey, NANOS_PER_SEC, SECS_PER_DAY};
use crate::contract_facts::ContractFactsDay;
use crate::contract_quality::evening::{session_day_before, session_of};
use crate::contract_quality::report::parse_rows;
use crate::contract_underlying_map::contract_label;
use crate::expiry_scope_check::ymd_of;

const MICROS_PER_SEC: i64 = 1_000_000;
/// Seconds between two looks at whether there is anything to read.
const LOOK_SECS: u64 = 60;
/// Seconds between two reads that failed.
const RETRY_SECS: i64 = 900;
/// Most reads of one day.
const MAX_TRIES: u8 = 8;
/// Longest one query may take.
const QUERY_TIMEOUT_SECS: u64 = 60;
/// Most rows one read returns: twice what our sockets can carry.
const MAX_ROWS: usize = 50_000;
/// How long before the close the day's newest bar may be.
const CLOSE_SLACK_SECS: i64 = 300;

/// The previous session's last open interest, for use on `day`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct YesterdayOpenInterest {
    /// The IST day it is compared on, never the day it was read from.
    pub day: NaiveDate,
    pub shares: HashMap<ContractKey, u32>,
}

static HELD: ArcSwapOption<YesterdayOpenInterest> = ArcSwapOption::const_empty();

/// Makes a day's numbers the ones in force. One pointer swap.
pub fn publish_yesterday(numbers: YesterdayOpenInterest) {
    HELD.store(Some(Arc::new(numbers)));
}

/// The numbers to compare with on `day`; another day's never answer.
#[must_use]
pub fn yesterday_for(day: NaiveDate) -> Option<Arc<YesterdayOpenInterest>> {
    HELD.load_full().filter(|held| held.day == day)
}

/// `(security_id, segment, contract, open interest, bar start in IST micros)`.
pub type Cells = (i64, String, Option<String>, i64, i64);

/// Each option's newest bar with open interest on `session_day`. Pure.
fn newest_open_interest_sql(session_day: NaiveDate) -> String {
    let start = date_ist_day(session_day) * SECS_PER_DAY * MICROS_PER_SEC;
    format!(
        "SELECT security_id, segment, contract, oi, (ts / 1) AS ts_us FROM \
         (SELECT security_id, segment, contract, oi, ts FROM {} \
         WHERE ts >= {start} AND ts < {} AND feed = '{}' \
         AND segment IN ('NSE_FNO', 'BSE_FNO', 'MCX_COMM') AND oi > 0 \
         LATEST ON ts PARTITION BY security_id, segment) LIMIT {}",
        TfIndex::M1.table_name(),
        start + SECS_PER_DAY * MICROS_PER_SEC,
        Feed::Dhan.as_str(),
        MAX_ROWS + 1
    )
}

/// The name today's file gives an option, spelled as its candles carry it.
fn name_today(facts: &ContractFactsDay, key: ContractKey) -> Option<String> {
    if !holds_options(key.1) {
        return None;
    }
    let ContractLookup::Known(f) = facts.lookup(key.0, key.1) else {
        return None;
    };
    if !is_admitted_option_fact(f) {
        return None;
    }
    let leg = match f.option? {
        OptionType::Call => "CE",
        OptionType::Put => "PE",
    };
    Some(contract_label(
        &f.underlying,
        ymd_of(f.expiry),
        f.strike_paise,
        leg,
    ))
}

/// The name today's files give an option across NSE/BSE (`facts`) and MCX
/// (`mcx`).
fn name_today_with_mcx(
    facts: &ContractFactsDay,
    mcx: Option<&McxContractsDay>,
    key: ContractKey,
) -> Option<String> {
    if !holds_options(key.1) {
        return None;
    }
    if key.1 == EXCHANGE_SEGMENT_MCX_COMM {
        return mcx
            .and_then(|m| m.contract_name(key.0))
            .or_else(|| name_today(facts, key));
    }
    name_today(facts, key)
}

/// When NSE/BSE options stopped trading on `date`, IST epoch seconds: the
/// exchange's closing time of that day (15:45 since 7 December 2026), a
/// Muhurat day's published end. Pure.
fn options_close_ist_secs(calendar: &TradingCalendar, date: NaiveDate) -> Option<i64> {
    let close = if calendar.is_trading_day(date) {
        let ymd = ymd_of(date);
        contract_close(DerivativeKind::Stock, ymd, ymd, SessionKind::Regular).ok()?
    } else {
        session_of(calendar, date)?.close()
    };
    Some(date_ist_day(date) * SECS_PER_DAY + i64::from(close))
}

/// Segment-aware closing time for `date`, IST epoch seconds: `NSE_FNO` and
/// `BSE_FNO` use `15:45` (or Muhurat); `MCX_COMM` uses
/// `mcx_close_secs_of_day_ist(date)` (`23:30` summer / `23:55` winter IST) on
/// weekdays, `15:45` on weekend `FullDay` sessions (e.g. Union Budget
/// Saturday), or Muhurat/`own_session`; all other segments return `None`.
/// Pure.
#[must_use]
pub fn options_close_ist_secs_for_segment(
    calendar: &TradingCalendar,
    date: NaiveDate,
    segment: u8,
) -> Option<i64> {
    match segment {
        EXCHANGE_SEGMENT_NSE_FNO | EXCHANGE_SEGMENT_BSE_FNO => {
            options_close_ist_secs(calendar, date)
        }
        EXCHANGE_SEGMENT_MCX_COMM => {
            let close = if let Some((_, close)) = calendar.own_session_secs(date) {
                close
            } else if calendar.is_trading_day(date) {
                if tickvault_common::market_hours::is_weekend_date(date) {
                    tickvault_common::constants::TICK_PERSIST_END_SECS_OF_DAY_IST
                } else {
                    mcx_close_secs_of_day_ist(date)
                }
            } else {
                session_of(calendar, date)?.close()
            };
            Some(date_ist_day(date) * SECS_PER_DAY + i64::from(close))
        }
        _ => None,
    }
}

/// Keeps the rows that are the same contract today, checking completeness per
/// segment (`NSE_FNO` and `BSE_FNO` independently against `nse_close_ist_secs`,
/// `MCX_COMM` against `mcx_close_ist_secs`) so a truncated session on one
/// segment refuses only that segment's OI without discarding a complete
/// session on another segment. Pure, O(rows).
///
/// # Errors
/// There is no row, or every present segment's bars stop too long before its
/// own close.
pub fn same_contracts_for_segments(
    rows: &[Cells],
    nse_close_ist_secs: i64,
    mcx_close_ist_secs: Option<i64>,
    name_today: impl Fn(ContractKey) -> Option<String>,
) -> Result<HashMap<ContractKey, u32>, String> {
    if rows.is_empty() {
        return Err("the last session has no open interest saved".to_owned());
    }
    let mut nse_newest: Option<i64> = None;
    let mut bse_newest: Option<i64> = None;
    let mut mcx_newest: Option<i64> = None;
    for (_, segment, _, _, ts_us) in rows {
        let secs = ts_us.div_euclid(MICROS_PER_SEC);
        match segment_str_to_code(segment) {
            Some(EXCHANGE_SEGMENT_NSE_FNO) => {
                nse_newest = Some(nse_newest.map_or(secs, |cur| cur.max(secs)));
            }
            Some(EXCHANGE_SEGMENT_BSE_FNO) => {
                bse_newest = Some(bse_newest.map_or(secs, |cur| cur.max(secs)));
            }
            Some(EXCHANGE_SEGMENT_MCX_COMM) => {
                mcx_newest = Some(mcx_newest.map_or(secs, |cur| cur.max(secs)));
            }
            _ => {}
        }
    }
    let nse_ok =
        nse_newest.is_some_and(|n| n.saturating_add(CLOSE_SLACK_SECS) >= nse_close_ist_secs);
    let bse_ok =
        bse_newest.is_some_and(|n| n.saturating_add(CLOSE_SLACK_SECS) >= nse_close_ist_secs);
    let mcx_ok = mcx_newest.is_some_and(|n| {
        mcx_close_ist_secs.is_some_and(|close| n.saturating_add(CLOSE_SLACK_SECS) >= close)
    });
    if !nse_ok && !bse_ok && !mcx_ok {
        return Err("the last session's saved prices stop before its close".to_owned());
    }
    Ok(rows
        .iter()
        .filter_map(|(id, segment, contract, shares, _)| {
            let seg = segment_str_to_code(segment)?;
            let segment_ok = match seg {
                EXCHANGE_SEGMENT_NSE_FNO => nse_ok,
                EXCHANGE_SEGMENT_BSE_FNO => bse_ok,
                EXCHANGE_SEGMENT_MCX_COMM => mcx_ok,
                _ => false,
            };
            if !segment_ok || !holds_options(seg) {
                return None;
            }
            let key = (u64::try_from(*id).ok()?, seg);
            let shares = u32::try_from(*shares).ok().filter(|n| *n > 0)?;
            let same = contract.as_deref()? == name_today(key)?;
            same.then_some((key, shares))
        })
        .collect())
}

/// Reads the numbers for `facts.day` from the last session before it.
async fn read_yesterday(
    questdb: &QuestDbConfig,
    calendar: &TradingCalendar,
    facts: Arc<ContractFactsDay>,
) -> Result<(NaiveDate, YesterdayOpenInterest), String> {
    let day = facts.day;
    let before = session_day_before(calendar, day).ok_or("no session in the last two weeks")?;
    let nse_close =
        options_close_ist_secs(calendar, before).ok_or("that session's hours are not known")?;
    let mcx_close = options_close_ist_secs_for_segment(calendar, before, EXCHANGE_SEGMENT_MCX_COMM);
    let client = tickvault_storage::http_client::build_probe_client(QUERY_TIMEOUT_SECS)
        .map_err(|e| format!("client: {e}"))?;
    let answer = client
        .get(format!(
            "http://{}:{}/exec",
            questdb.host, questdb.http_port
        ))
        .query(&[("query", newest_open_interest_sql(before))])
        .send()
        .await
        .map_err(|e| format!("request: {e}"))?;
    let status = answer.status();
    if !status.is_success() {
        return Err(format!("status {status}"));
    }
    let body = answer.text().await.map_err(|e| format!("body: {e}"))?;
    let shares = tokio::task::spawn_blocking(move || {
        let rows: Vec<Cells> = parse_rows(&body, MAX_ROWS)?;
        let mcx = crate::dhan_contract_universe::read_contract_artifact(&day.to_string())
            .ok()
            .map(|artifact| McxContractsDay::from_rows(&artifact, day));
        same_contracts_for_segments(&rows, nse_close, mcx_close, |key| {
            name_today_with_mcx(&facts, mcx.as_ref(), key)
        })
    })
    .await
    .map_err(|e| format!("reading the answer: {e}"))??;
    Ok((before, YesterdayOpenInterest { day, shares }))
}

/// The reads made for one day.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Tries {
    day: NaiveDate,
    made: u8,
    /// When the last one began, IST epoch seconds.
    last: i64,
}

impl Tries {
    /// With one more read, begun `now`. A new day starts its own count.
    fn and_one_more(before: Option<Self>, day: NaiveDate, now: i64) -> Self {
        let made = before.filter(|t| t.day == day).map_or(0, |t| t.made);
        Self {
            day,
            made: made.saturating_add(1),
            last: now,
        }
    }
}

/// Whether to read for `today` now: nothing held for it, tries left, and the
/// last one at least [`RETRY_SECS`] ago. A clock put back does not wait. Pure.
fn read_is_due(held: bool, today: NaiveDate, now: i64, tries: Option<Tries>) -> bool {
    !held
        && tries
            .filter(|t| t.day == today)
            .is_none_or(|t| t.made < MAX_TRIES && (now < t.last || now - t.last >= RETRY_SECS))
}

async fn run(config: Arc<ApplicationConfig>, calendar: Arc<TradingCalendar>) {
    let mut tries: Option<Tries> = None;
    loop {
        let now = crate::live_fill::wall_ist_ns().div_euclid(NANOS_PER_SEC);
        if let Some(today) = ist_day_date(now.div_euclid(SECS_PER_DAY))
            && calendar.is_session_day(today)
            && read_is_due(yesterday_for(today).is_some(), today, now, tries)
            // The names to compare with come from today's file: wait for it.
            && let Some(facts) = crate::contract_facts::contract_facts_on(today)
        {
            let this = Tries::and_one_more(tries, today, now);
            tries = Some(this);
            match read_yesterday(&config.questdb, &calendar, facts).await {
                Ok((before, numbers)) => {
                    info!(
                        read_from = %before,
                        contracts = numbers.shares.len(),
                        "option chain: the last session's open interest is ready"
                    );
                    publish_yesterday(numbers);
                }
                Err(why) => {
                    // Said on the first and the last try only.
                    if this.made == 1 || this.made == MAX_TRIES {
                        warn!(
                            why,
                            tries = this.made,
                            most = MAX_TRIES,
                            "option chain: no open interest from the last session, so its change \
                             reads as not known"
                        );
                    }
                }
            }
        }
        tokio::time::sleep(Duration::from_secs(LOOK_SECS)).await;
    }
}

/// Starts the two background tasks of the put/call part, once: the morning
/// read above, and the one that saves the put/call table.
// TEST-EXEMPT: two spawned loops around tested steps; pinned by tests/ensure_ddl_boot_wiring_guard.rs.
pub fn spawn(config: &Arc<ApplicationConfig>, calendar: &Arc<TradingCalendar>) {
    tokio::spawn(run(Arc::clone(config), Arc::clone(calendar)));
    super::history::saved::spawn(config, calendar);
}

#[cfg(test)]
mod tests {
    use super::super::fixture::{NIFTY_IDS, chain, facts, today};
    use super::*;
    use crate::contract_facts::tests::calendar;

    const EXPIRY: u32 = 20_261_229;
    const CLOSE: i64 = 56_700;

    fn same_contracts(
        rows: &[Cells],
        close_ist_secs: i64,
        name_today: impl Fn(ContractKey) -> Option<String>,
    ) -> Result<HashMap<ContractKey, u32>, String> {
        same_contracts_for_segments(rows, close_ist_secs, Some(close_ist_secs), name_today)
    }

    #[test]
    fn test_publish_yesterday_then_yesterday_for_its_own_day_only() {
        publish_yesterday(YesterdayOpenInterest {
            day: today(),
            shares: HashMap::from([((101, 2), 650)]),
        });
        let held = yesterday_for(today()).expect("today's numbers");
        assert_eq!(held.shares.get(&(101, 2)), Some(&650));
        let tomorrow = today().succ_opt().expect("a date");
        assert!(yesterday_for(tomorrow).is_none());
    }

    #[test]
    fn test_newest_open_interest_sql_reads_one_day_and_is_bounded() {
        let sql = newest_open_interest_sql(NaiveDate::from_ymd_opt(1970, 1, 3).expect("a date"));
        assert_eq!(
            sql,
            "SELECT security_id, segment, contract, oi, (ts / 1) AS ts_us FROM \
             (SELECT security_id, segment, contract, oi, ts FROM candles_1m \
             WHERE ts >= 172800000000 AND ts < 259200000000 AND feed = 'dhan' \
             AND segment IN ('NSE_FNO', 'BSE_FNO', 'MCX_COMM') AND oi > 0 \
             LATEST ON ts PARTITION BY security_id, segment) LIMIT 50001"
        );
    }

    fn cell(id: i64, segment: &str, contract: Option<&str>, oi: i64, at: i64) -> Cells {
        (
            id,
            segment.to_owned(),
            contract.map(str::to_owned),
            oi,
            at * MICROS_PER_SEC,
        )
    }

    #[test]
    fn test_same_contracts_needs_the_same_name_not_only_the_id() {
        let file = facts(&chain(
            "OPTIDX",
            "NIFTY",
            EXPIRY,
            &[2_400_000, 2_405_000],
            NIFTY_IDS,
        ));
        let rows = [
            cell(101, "NSE_FNO", Some("NIFTY-29Dec2026-24000-CE"), 650, CLOSE),
            // The id was another contract yesterday.
            cell(102, "NSE_FNO", Some("NIFTY-22Dec2026-24000-PE"), 700, CLOSE),
            // Saved without its name: not known to be the same.
            cell(103, "NSE_FNO", None, 800, CLOSE),
            // Not in today's file, the same number on another exchange, and equity segment.
            cell(999, "NSE_FNO", Some("NIFTY-29Dec2026-1-CE"), 900, CLOSE),
            cell(104, "BSE_FNO", Some("NIFTY-29Dec2026-24050-PE"), 1, CLOSE),
            cell(101, "BSE_EQ", Some("NIFTY-29Dec2026-24000-CE"), 1, CLOSE),
            // Numbers no contract can have.
            cell(-1, "NSE_FNO", Some("x"), 1, CLOSE),
            cell(
                104,
                "NSE_FNO",
                Some("NIFTY-29Dec2026-24050-PE"),
                i64::MAX,
                0,
            ),
        ];
        let kept = same_contracts(&rows, CLOSE, |k| name_today(&file, k)).expect("a full day");
        assert_eq!(kept, HashMap::from([((101, 2), 650)]));
    }

    /// The options' own close, not the 15:30 of the shares: a day whose prices
    /// stop at 15:30 is not a whole one since 7 December 2026.
    #[test]
    fn test_options_close_follows_the_exchange_and_the_muhurat_hours() {
        let c = calendar();
        let on = |y, m, d| {
            let date = NaiveDate::from_ymd_opt(y, m, d).expect("a date");
            let start = date_ist_day(date) * SECS_PER_DAY;
            options_close_ist_secs(&c, date).map(|at| at - start)
        };
        assert_eq!(on(2026, 12, 23), Some(CLOSE));
        assert_eq!(on(2026, 12, 4), Some(15 * 3_600 + 40 * 60));
        let muhurat = NaiveDate::from_ymd_opt(2026, 11, 8).expect("a date");
        let (_, close) = c.muhurat_session_secs(muhurat).expect("published");
        assert_eq!(on(2026, 11, 8), Some(i64::from(close)));
        assert_eq!(on(2026, 12, 25), None, "a holiday");
    }

    #[test]
    fn test_same_contracts_refuses_an_empty_day_and_one_that_stopped_early() {
        let name = |_| Some("A".to_owned());
        assert!(same_contracts(&[], CLOSE, name).is_err());
        let at = |secs| [cell(1, "NSE_FNO", Some("A"), 5, secs)];
        assert!(same_contracts(&at(CLOSE - 301), CLOSE, name).is_err());
        assert_eq!(
            same_contracts(&at(CLOSE - 300), CLOSE, name).map(|kept| kept.len()),
            Ok(1)
        );
    }

    #[test]
    fn test_read_is_due_every_quarter_hour_until_it_works_eight_times_at_most() {
        let day = today();
        assert!(read_is_due(false, day, 1_000, None));
        assert!(!read_is_due(true, day, 1_000, None), "already held");
        let one = Tries::and_one_more(None, day, 1_000);
        assert_eq!(one.made, 1);
        assert!(!read_is_due(false, day, 1_899, Some(one)));
        assert!(read_is_due(false, day, 1_900, Some(one)));
        assert!(read_is_due(false, day, 10, Some(one)), "clock put back");
        let last = (1..MAX_TRIES).fold(one, |t, _| Tries::and_one_more(Some(t), day, 1_000));
        assert_eq!(last.made, MAX_TRIES);
        assert!(!read_is_due(false, day, 90_000, Some(last)));
        // A new day counts again.
        let next = day.succ_opt().expect("a date");
        assert!(read_is_due(false, next, 1_001, Some(last)));
        assert_eq!(Tries::and_one_more(Some(last), next, 90_000).made, 1);
    }

    /// With no database the read says so and gives nothing.
    #[tokio::test]
    async fn test_read_yesterday_without_a_database_is_an_error() {
        let questdb = QuestDbConfig {
            host: "127.0.0.1".to_owned(),
            http_port: 1,
            pg_port: 1,
            ilp_port: 1,
        };
        let file = Arc::new(facts(&chain(
            "OPTIDX",
            "NIFTY",
            EXPIRY,
            &[2_400_000],
            NIFTY_IDS,
        )));
        let why = read_yesterday(&questdb, &calendar(), file)
            .await
            .expect_err("nothing listens there");
        assert!(why.starts_with("request: "), "{why}");
    }

    #[test]
    fn test_wave47_yesterday_mcx_summer_winter_partial_stop_and_bse_refused() {
        use tickvault_common::constants::{
            CSV_EXCHANGE_MCX, CSV_INSTRUMENT_OPTFUT, EXCHANGE_SEGMENT_BSE_EQ,
            MCX_CLOSE_SUMMER_SECS_OF_DAY_IST, MCX_CLOSE_WINTER_SECS_OF_DAY_IST,
        };

        use crate::dhan_contract_universe::ContractRow;

        let c = calendar();
        let on_seg = |y, m, d, seg| {
            let date = NaiveDate::from_ymd_opt(y, m, d).expect("a date");
            let start = date_ist_day(date) * SECS_PER_DAY;
            options_close_ist_secs_for_segment(&c, date, seg).map(|at| at - start)
        };
        assert_eq!(
            on_seg(2026, 7, 15, EXCHANGE_SEGMENT_MCX_COMM),
            Some(i64::from(MCX_CLOSE_SUMMER_SECS_OF_DAY_IST))
        );
        assert_eq!(
            on_seg(2026, 12, 23, EXCHANGE_SEGMENT_MCX_COMM),
            Some(i64::from(MCX_CLOSE_WINTER_SECS_OF_DAY_IST))
        );
        assert_eq!(
            on_seg(2026, 12, 23, EXCHANGE_SEGMENT_BSE_FNO),
            on_seg(2026, 12, 23, EXCHANGE_SEGMENT_NSE_FNO)
        );
        assert_eq!(on_seg(2026, 12, 23, EXCHANGE_SEGMENT_BSE_FNO), Some(CLOSE));
        assert_eq!(on_seg(2026, 12, 23, EXCHANGE_SEGMENT_BSE_EQ), None);
        assert_eq!(on_seg(2026, 12, 23, 99), None);

        let mut nse_bse = chain("OPTIDX", "NIFTY", EXPIRY, &[2_400_000], NIFTY_IDS);
        // Same id as NSE & MCX on BSE_FNO SENSEX OPTIDX -> admitted and isolated.
        nse_bse.push(ContractRow {
            i: NIFTY_IDS,
            x: "BSE".into(),
            c: "OPTIDX".into(),
            e: EXPIRY,
            s: 8_000_000,
            l: "CE".into(),
            u: "SENSEX".into(),
            z: 20,
        });
        // Unauthorized BSE BANKEX OPTIDX -> refused by SENSEX-only guard.
        nse_bse.push(ContractRow {
            i: 202,
            x: "BSE".into(),
            c: "OPTIDX".into(),
            e: EXPIRY,
            s: 6_000_000,
            l: "CE".into(),
            u: "BANKEX".into(),
            z: 30,
        });
        let file = facts(&nse_bse);
        let mcx = McxContractsDay::from_rows(
            &[ContractRow {
                i: NIFTY_IDS, // same id as NSE and BSE to prove composite key isolation
                x: CSV_EXCHANGE_MCX.into(),
                c: CSV_INSTRUMENT_OPTFUT.into(),
                e: EXPIRY,
                s: 600_000,
                l: "CE".into(),
                u: "CRUDEOIL".into(),
                z: 100,
            }],
            today(),
        );

        let mcx_close = i64::from(MCX_CLOSE_WINTER_SECS_OF_DAY_IST);
        let full_rows = [
            cell(101, "NSE_FNO", Some("NIFTY-29Dec2026-24000-CE"), 650, CLOSE),
            cell(
                101,
                "MCX_COMM",
                Some("CRUDEOIL-29Dec2026-6000-CE"),
                900,
                mcx_close - 60,
            ),
            cell(
                101,
                "BSE_FNO",
                Some("SENSEX-29Dec2026-80000-CE"),
                500,
                CLOSE,
            ),
            cell(
                202,
                "BSE_FNO",
                Some("BANKEX-29Dec2026-60000-CE"),
                300,
                CLOSE,
            ),
            cell(101, "BSE_EQ", Some("SENSEX-29Dec2026-80000-CE"), 400, CLOSE),
        ];
        let kept = same_contracts_for_segments(&full_rows, CLOSE, Some(mcx_close), |k| {
            name_today_with_mcx(&file, Some(&mcx), k)
        })
        .expect("NSE, BSE_FNO SENSEX, and MCX complete");
        assert_eq!(
            kept,
            HashMap::from([
                ((101, EXCHANGE_SEGMENT_NSE_FNO), 650),
                ((101, EXCHANGE_SEGMENT_BSE_FNO), 500),
                ((101, EXCHANGE_SEGMENT_MCX_COMM), 900),
            ])
        );

        // MCX stopped early at 20:00 IST while NSE/BSE completed to 15:45:
        // MCX OI must be refused as truncated without discarding NSE/BSE OI!
        let early_mcx_rows = [
            cell(101, "NSE_FNO", Some("NIFTY-29Dec2026-24000-CE"), 650, CLOSE),
            cell(
                101,
                "BSE_FNO",
                Some("SENSEX-29Dec2026-80000-CE"),
                500,
                CLOSE,
            ),
            cell(
                101,
                "MCX_COMM",
                Some("CRUDEOIL-29Dec2026-6000-CE"),
                900,
                20 * 3_600,
            ),
        ];
        let partial = same_contracts_for_segments(&early_mcx_rows, CLOSE, Some(mcx_close), |k| {
            name_today_with_mcx(&file, Some(&mcx), k)
        })
        .expect("NSE/BSE still complete");
        assert_eq!(
            partial,
            HashMap::from([
                ((101, EXCHANGE_SEGMENT_NSE_FNO), 650),
                ((101, EXCHANGE_SEGMENT_BSE_FNO), 500),
            ])
        );

        // Both stopped early -> Err.
        let both_early = [
            cell(
                101,
                "NSE_FNO",
                Some("NIFTY-29Dec2026-24000-CE"),
                650,
                CLOSE - 301,
            ),
            cell(
                101,
                "BSE_FNO",
                Some("SENSEX-29Dec2026-80000-CE"),
                500,
                CLOSE - 301,
            ),
            cell(
                101,
                "MCX_COMM",
                Some("CRUDEOIL-29Dec2026-6000-CE"),
                900,
                mcx_close - 301,
            ),
        ];
        assert!(
            same_contracts_for_segments(&both_early, CLOSE, Some(mcx_close), |k| {
                name_today_with_mcx(&file, Some(&mcx), k)
            })
            .is_err()
        );
    }

    #[test]
    fn test_wave52_yesterday_nse_and_bse_completeness_isolated() {
        use crate::dhan_contract_universe::ContractRow;

        let mut nse_bse = chain("OPTIDX", "NIFTY", EXPIRY, &[2_400_000], NIFTY_IDS);
        nse_bse.push(ContractRow {
            i: NIFTY_IDS,
            x: "BSE".into(),
            c: "OPTIDX".into(),
            e: EXPIRY,
            s: 8_000_000,
            l: "CE".into(),
            u: "SENSEX".into(),
            z: 20,
        });
        let file = facts(&nse_bse);
        let at_15_44 = 15 * 3_600 + 44 * 60;
        let at_11_00 = 11 * 3_600;

        // 1. NSE completes to 15:44 while BSE truncates at 11:00 -> keep NSE OI, reject BSE OI.
        let bse_truncated = [
            cell(
                NIFTY_IDS as i64,
                "NSE_FNO",
                Some("NIFTY-29Dec2026-24000-CE"),
                650,
                at_15_44,
            ),
            cell(
                NIFTY_IDS as i64,
                "BSE_FNO",
                Some("SENSEX-29Dec2026-80000-CE"),
                500,
                at_11_00,
            ),
        ];
        let kept_nse =
            same_contracts_for_segments(&bse_truncated, CLOSE, None, |k| name_today(&file, k))
                .expect("complete NSE survives truncated BSE");
        assert_eq!(
            kept_nse,
            HashMap::from([((NIFTY_IDS, EXCHANGE_SEGMENT_NSE_FNO), 650)])
        );

        // 2. Vice versa: BSE completes to 15:44 while NSE truncates at 11:00 -> keep BSE OI, reject NSE OI.
        let nse_truncated = [
            cell(
                NIFTY_IDS as i64,
                "NSE_FNO",
                Some("NIFTY-29Dec2026-24000-CE"),
                650,
                at_11_00,
            ),
            cell(
                NIFTY_IDS as i64,
                "BSE_FNO",
                Some("SENSEX-29Dec2026-80000-CE"),
                500,
                at_15_44,
            ),
        ];
        let kept_bse =
            same_contracts_for_segments(&nse_truncated, CLOSE, None, |k| name_today(&file, k))
                .expect("complete BSE survives truncated NSE");
        assert_eq!(
            kept_bse,
            HashMap::from([((NIFTY_IDS, EXCHANGE_SEGMENT_BSE_FNO), 500)])
        );

        // 3. Both truncated at 11:00 -> error.
        let both_truncated = [
            cell(
                NIFTY_IDS as i64,
                "NSE_FNO",
                Some("NIFTY-29Dec2026-24000-CE"),
                650,
                at_11_00,
            ),
            cell(
                NIFTY_IDS as i64,
                "BSE_FNO",
                Some("SENSEX-29Dec2026-80000-CE"),
                500,
                at_11_00,
            ),
        ];
        assert!(
            same_contracts_for_segments(&both_truncated, CLOSE, None, |k| name_today(&file, k))
                .is_err()
        );
    }
}
