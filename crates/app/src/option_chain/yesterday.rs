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
use tickvault_common::contract_clock::{DerivativeKind, SessionKind, contract_close};
use tickvault_common::feed::Feed;
use tickvault_common::segment::segment_str_to_code;
use tickvault_common::trading_calendar::TradingCalendar;
use tickvault_common::types::OptionType;
use tickvault_storage::ltt_correction::{date_ist_day, ist_day_date};
use tickvault_trading::brutex_host::contract_sheet::ContractLookup;
use tickvault_trading::candles::tf_index::TfIndex;
use tracing::{info, warn};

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
type Cells = (i64, String, Option<String>, i64, i64);

/// Each option's newest bar with open interest on `session_day`. Pure.
fn newest_open_interest_sql(session_day: NaiveDate) -> String {
    let start = date_ist_day(session_day) * SECS_PER_DAY * MICROS_PER_SEC;
    format!(
        "SELECT security_id, segment, contract, oi, (ts / 1) AS ts_us FROM \
         (SELECT security_id, segment, contract, oi, ts FROM {} \
         WHERE ts >= {start} AND ts < {} AND feed = '{}' \
         AND segment IN ('NSE_FNO', 'BSE_FNO') AND oi > 0 \
         LATEST ON ts PARTITION BY security_id, segment) LIMIT {}",
        TfIndex::M1.table_name(),
        start + SECS_PER_DAY * MICROS_PER_SEC,
        Feed::Dhan.as_str(),
        MAX_ROWS + 1
    )
}

/// The name today's file gives an option, spelled as its candles carry it.
fn name_today(facts: &ContractFactsDay, key: ContractKey) -> Option<String> {
    let ContractLookup::Known(f) = facts.lookup(key.0, key.1) else {
        return None;
    };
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

/// When options stopped trading on `date`, IST epoch seconds: the exchange's
/// closing time of that day (15:45 since 7 December 2026), a Muhurat day's
/// published end. Pure.
fn options_close_ist_secs(calendar: &TradingCalendar, date: NaiveDate) -> Option<i64> {
    let close = if calendar.is_trading_day(date) {
        let ymd = ymd_of(date);
        contract_close(DerivativeKind::Stock, ymd, ymd, SessionKind::Regular).ok()?
    } else {
        session_of(calendar, date)?.close()
    };
    Some(date_ist_day(date) * SECS_PER_DAY + i64::from(close))
}

/// Keeps the rows that are the same contract today. `close_ist_secs` is when
/// options stopped trading that day. Pure, O(rows).
///
/// # Errors
/// There is no row, or the day's bars stop too long before the close.
fn same_contracts(
    rows: &[Cells],
    close_ist_secs: i64,
    name_today: impl Fn(ContractKey) -> Option<String>,
) -> Result<HashMap<ContractKey, u32>, String> {
    let newest = rows
        .iter()
        .map(|r| r.4.div_euclid(MICROS_PER_SEC))
        .max()
        .ok_or("the last session has no open interest saved")?;
    if newest < close_ist_secs - CLOSE_SLACK_SECS {
        return Err("the last session's saved prices stop before its close".to_owned());
    }
    Ok(rows
        .iter()
        .filter_map(|(id, segment, contract, shares, _)| {
            let key = (u64::try_from(*id).ok()?, segment_str_to_code(segment)?);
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
    let close =
        options_close_ist_secs(calendar, before).ok_or("that session's hours are not known")?;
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
        same_contracts(&rows, close, |key| name_today(&facts, key))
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
             AND segment IN ('NSE_FNO', 'BSE_FNO') AND oi > 0 \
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
            // Not in today's file, and the same number on another exchange.
            cell(999, "NSE_FNO", Some("NIFTY-29Dec2026-1-CE"), 900, CLOSE),
            cell(104, "BSE_FNO", Some("NIFTY-29Dec2026-24050-PE"), 1, CLOSE),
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
}
