//! What today is on the market calendar, and an after-close look at a special
//! day's own data (weekend market day, Muhurat, drill).
//!
//! At start it writes one line: the kind of day, the day that counts as
//! "yesterday", and the next special day in the coming month. On a special day
//! it then waits until the session is over and its last candles are written,
//! and compares WHICH KINDS of instrument have 1-minute candles today with the
//! previous regular day. On 8 Nov 2026 brutex noticed that no stock option was
//! recorded; nothing here did.
//!
//! Read only: two bounded reads of `candles_1m`, one log line. No page, no
//! alarm, no table, no broker call. A read that fails, or a comparison day no
//! longer on the box, is reported as not checked, never as fine.
//!
//! # Limits
//! - It looks for a kind missing entirely, not for a thin one: a Muhurat
//!   session is thin by nature.
//! - It compares with our own previous day, not with Dhan. The Dhan 1-minute
//!   comparison runs on trading days only (the no-REST rule), so on a Muhurat
//!   or drill day the line says it did not run.
//! - It looks at the day the process started on. A process kept up past
//!   midnight does not look at the next day.
//!
//! # Complexity
//! Two queries, O(1-minute candles of a day) inside QuestDB, once on a special
//! day, on its own task.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use chrono::{NaiveDate, Timelike};
use tickvault_common::config::QuestDbConfig;
use tickvault_common::constants::{FULL_CHAIN_INDEX_SYMBOLS, TICK_PERSIST_END_SECS_OF_DAY_IST};
use tickvault_common::feed::Feed;
use tickvault_common::special_days::DayKind;
use tickvault_common::trading_calendar::{TradingCalendar, ist_offset};
use tickvault_trading::candles::TfIndex;
use tracing::{info, warn};

/// How long after the session (never before 15:45 IST) the look runs: the
/// day's last candles are written from 4 minutes after 15:45.
const REPORT_DELAY_SECS: u32 = 15 * 60;
/// Bound on each of the two reads.
const QUERY_TIMEOUT_SECS: u64 = 60;
/// How far ahead the start line looks for the next special day.
const LOOK_AHEAD_DAYS: u32 = 31;

static SPAWNED: AtomicBool = AtomicBool::new(false);

/// Instruments of one kind that have 1-minute candles on a day.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KindCount {
    pub kind: String,
    pub instruments: i64,
}

/// What the look found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DayLook {
    /// Every kind recorded on the comparison day was recorded today.
    AllKindsPresent,
    /// These kinds had candles on the comparison day and none today.
    Missing(Vec<String>),
    /// Nothing at all was recorded today.
    NothingRecorded,
    /// The comparison day has no candles on the box, so nothing was compared.
    NothingToCompare,
}

/// All NSE and BSE F&O index future underlying symbols.
///
/// Broader than [`FULL_CHAIN_INDEX_SYMBOLS`] (`NIFTY`, `BANKNIFTY`, `SENSEX`):
/// all NSE index futures (`NIFTY`, `BANKNIFTY`, `FINNIFTY`, `MIDCPNIFTY`,
/// `NIFTYNXT50`) plus BSE `SENSEX` are subscribed, and BSE also lists `BANKEX`
/// and `SENSEX50`. Listing all 8 explicitly ensures `FINNIFTY-*-FUT`,
/// `MIDCPNIFTY-*-FUT`, and `NIFTYNXT50-*-FUT` classify as `index_futures` and
/// never fall into `stock_futures` to mask a total `FUTSTK` outage.
pub const INDEX_FUTURE_SYMBOLS: &[&str] = &[
    "NIFTY",
    "BANKNIFTY",
    "FINNIFTY",
    "MIDCPNIFTY",
    "NIFTYNXT50",
    "SENSEX",
    "BANKEX",
    "SENSEX50",
];

/// An option candle saved with no contract name. It cannot be told apart as
/// index or stock, so it never stands in for either.
const KIND_UNNAMED_OPTIONS: &str = "unnamed_options";

/// Compares today's kinds with the comparison day's. Unnamed options are
/// counted in the line but are never themselves "missing". Pure, O(kinds²),
/// at most eight kinds.
#[must_use]
pub fn compare_kinds(today: &[KindCount], before: &[KindCount]) -> DayLook {
    let recorded = |counts: &[KindCount]| {
        counts
            .iter()
            .filter(|c| c.instruments > 0)
            .map(|c| c.kind.clone())
            .collect::<Vec<_>>()
    };
    let (today, before) = (recorded(today), recorded(before));
    if today.is_empty() {
        return DayLook::NothingRecorded;
    }
    if before.is_empty() {
        return DayLook::NothingToCompare;
    }
    let missing: Vec<String> = before
        .into_iter()
        .filter(|k| k != KIND_UNNAMED_OPTIONS && !today.contains(k))
        .collect();
    if missing.is_empty() {
        DayLook::AllKindsPresent
    } else {
        DayLook::Missing(missing)
    }
}

/// When the look runs on a day whose session ends at `session_end`, IST
/// seconds of day. O(1).
#[must_use]
pub fn look_at_secs(session_end: u32) -> u32 {
    session_end
        .max(TICK_PERSIST_END_SECS_OF_DAY_IST)
        .saturating_add(REPORT_DELAY_SECS)
}

/// Instruments with 1-minute candles on `day`, by kind. Futures are told by
/// their `-FUT` suffix and index futures by [`INDEX_FUTURE_SYMBOLS`]; an index
/// option is told from a stock option by its stored name (`NIFTY-...`); one
/// stored with no name is its own kind. An instrument is a security id in a
/// segment.
#[must_use]
pub fn kind_counts_sql(day: NaiveDate) -> String {
    let index_future_names = INDEX_FUTURE_SYMBOLS
        .iter()
        .map(|s| format!("contract like '{s}-%'"))
        .collect::<Vec<_>>()
        .join(" or ");
    let index_names = FULL_CHAIN_INDEX_SYMBOLS
        .iter()
        .map(|s| format!("contract like '{s}-%'"))
        .collect::<Vec<_>>()
        .join(" or ");
    format!(
        "select kind, count() instruments from (\
         select distinct security_id, segment, case \
         when segment = 'IDX_I' then 'index_spot' \
         when segment in ('NSE_EQ', 'BSE_EQ') then 'stock_spot' \
         when segment in ('NSE_FNO', 'BSE_FNO') and contract is null then '{KIND_UNNAMED_OPTIONS}' \
         when segment in ('NSE_FNO', 'BSE_FNO') and contract like '%-FUT' and ({index_future_names}) then 'index_futures' \
         when segment in ('NSE_FNO', 'BSE_FNO') and contract like '%-FUT' then 'stock_futures' \
         when segment in ('NSE_FNO', 'BSE_FNO') and ({index_names}) then 'index_options' \
         when segment in ('NSE_FNO', 'BSE_FNO') then 'stock_options' \
         when segment = 'MCX_COMM' and contract is null then '{KIND_UNNAMED_OPTIONS}' \
         when segment = 'MCX_COMM' and contract like '%-FUT' then 'commodity_futures' \
         when segment = 'MCX_COMM' then 'commodity_options' \
         else 'other' end kind \
         from {} where ts in '{}' and feed = '{}') group by kind",
        TfIndex::M1.table_name(),
        day.format("%Y-%m-%d"),
        Feed::Dhan.as_str(),
    )
}

/// Parses the answer to [`kind_counts_sql`].
///
/// # Errors
/// The body is not JSON, has no `dataset`, or a row is not a name and a count.
pub fn parse_kind_counts(body: &str) -> Result<Vec<KindCount>, String> {
    let value: serde_json::Value =
        serde_json::from_str(body).map_err(|_| "the answer is not JSON".to_owned())?;
    let rows = value
        .get("dataset")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| "the answer has no dataset".to_owned())?;
    rows.iter()
        .map(|row| {
            let kind = row.get(0).and_then(serde_json::Value::as_str);
            let instruments = row.get(1).and_then(serde_json::Value::as_i64);
            match (kind, instruments) {
                (Some(kind), Some(instruments)) => Ok(KindCount {
                    kind: kind.to_owned(),
                    instruments,
                }),
                _ => Err(format!("a row is not a name and a count: {row}")),
            }
        })
        .collect()
}

async fn read_kinds(questdb: &QuestDbConfig, day: NaiveDate) -> Result<Vec<KindCount>, String> {
    let client = tickvault_storage::http_client::build_probe_client(QUERY_TIMEOUT_SECS)
        .map_err(|e| format!("client: {e}"))?;
    let url = format!("http://{}:{}/exec", questdb.host, questdb.http_port);
    let sql = kind_counts_sql(day);
    let read = async {
        let answer = client
            .get(&url)
            .query(&[("query", sql.as_str())])
            .send()
            .await
            .map_err(|e| format!("request: {e}"))?;
        let status = answer.status();
        if !status.is_success() {
            return Err(format!("status {status}"));
        }
        answer.text().await.map_err(|e| format!("body: {e}"))
    };
    let body = tokio::time::timeout(Duration::from_secs(QUERY_TIMEOUT_SECS), read)
        .await
        .map_err(|_| "timed out".to_owned())??;
    parse_kind_counts(&body)
}

/// Reads both days, compares them and writes the one line.
async fn look(questdb: &QuestDbConfig, calendar: &TradingCalendar, day: NaiveDate, kind: DayKind) {
    // The Dhan comparison follows the trading-day rule, not this module.
    let compared_with_dhan = calendar.is_trading_day(day);
    let Some(before) = calendar.previous_regular_day(day) else {
        warn!(
            %day, ?kind, compared_with_dhan,
            "special day NOT checked: the previous regular day is not known"
        );
        return;
    };
    let (today_kinds, before_kinds) = match (
        read_kinds(questdb, day).await,
        read_kinds(questdb, before).await,
    ) {
        (Ok(today), Ok(before)) => (today, before),
        (Err(reason), _) | (_, Err(reason)) => {
            warn!(
                %day, ?kind, compared_with_dhan, %reason,
                "special day NOT checked: the candles could not be read"
            );
            return;
        }
    };
    match compare_kinds(&today_kinds, &before_kinds) {
        DayLook::AllKindsPresent => info!(
            %day, ?kind, compared_with = %before, compared_with_dhan, counts = ?today_kinds,
            "special day checked: every kind of instrument was recorded"
        ),
        DayLook::Missing(missing) => warn!(
            %day, ?kind, compared_with = %before, compared_with_dhan, ?missing,
            counts = ?today_kinds, counts_before = ?before_kinds,
            "special day checked: some kinds of instrument have no candle at all"
        ),
        DayLook::NothingRecorded => warn!(
            %day, ?kind, compared_with_dhan,
            "special day checked: NOTHING was recorded today"
        ),
        DayLook::NothingToCompare => warn!(
            %day, ?kind, compared_with = %before, compared_with_dhan, counts = ?today_kinds,
            "special day NOT checked: the previous regular day's candles are not on the box"
        ),
    }
}

/// Writes the start line and, on a special day, runs the look after the close.
/// Once per process; later calls do nothing.
// TEST-EXEMPT: tokio::spawn wrapper over the tested compare_kinds, look_at_secs, kind_counts_sql and parse_kind_counts; its call is pinned by tests/special_days_wiring_guard.rs.
pub fn spawn_special_day_report(questdb: QuestDbConfig, calendar: Arc<TradingCalendar>) {
    if SPAWNED.swap(true, Ordering::SeqCst) {
        return;
    }
    tokio::spawn(async move {
        let now = chrono::Utc::now().with_timezone(&ist_offset());
        let day = now.date_naive();
        let kind = calendar.day_kind(day);
        info!(
            %day,
            ?kind,
            previous_regular_day = ?calendar.previous_regular_day(day),
            next_special_day = ?calendar.next_special_day(day, LOOK_AHEAD_DAYS),
            "market calendar: what today is"
        );
        if !kind.is_special_session() {
            return;
        }
        let Some((_, end)) = calendar.dated_box_session_secs(day) else {
            warn!(%day, ?kind, "special day will NOT be checked: its times are not in the config");
            return;
        };
        let wait = look_at_secs(end).saturating_sub(now.num_seconds_from_midnight());
        tokio::time::sleep(Duration::from_secs(u64::from(wait))).await;
        look(&questdb, &calendar, day, kind).await;
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn counts(rows: &[(&str, i64)]) -> Vec<KindCount> {
        rows.iter()
            .map(|(kind, instruments)| KindCount {
                kind: (*kind).to_owned(),
                instruments: *instruments,
            })
            .collect()
    }

    #[test]
    fn test_compare_kinds_names_the_missing_stock_options_of_8_nov_2026() {
        let before = counts(&[
            ("index_spot", 3),
            ("stock_spot", 210),
            ("index_options", 400),
            ("stock_options", 19_000),
        ]);
        let today = counts(&[
            ("index_spot", 3),
            ("stock_spot", 190),
            ("index_options", 80),
        ]);
        assert_eq!(
            compare_kinds(&today, &before),
            DayLook::Missing(vec!["stock_options".to_owned()])
        );
        assert_eq!(compare_kinds(&before, &before), DayLook::AllKindsPresent);
        // A thin session is not a missing kind.
        let thin = counts(&[
            ("index_spot", 1),
            ("stock_spot", 1),
            ("index_options", 1),
            ("stock_options", 1),
        ]);
        assert_eq!(compare_kinds(&thin, &before), DayLook::AllKindsPresent);
    }

    #[test]
    fn test_compare_kinds_never_reads_an_empty_side_as_fine() {
        let some = counts(&[("index_spot", 3)]);
        let zero = counts(&[("index_spot", 0)]);
        for empty in [&zero, &Vec::new()] {
            assert_eq!(compare_kinds(empty, &some), DayLook::NothingRecorded);
            assert_eq!(compare_kinds(&some, empty), DayLook::NothingToCompare);
            assert_eq!(compare_kinds(empty, empty), DayLook::NothingRecorded);
        }
    }

    /// Options saved without a name must not hide that no stock option was
    /// recorded, and are never reported missing themselves.
    #[test]
    fn test_compare_kinds_never_lets_unnamed_options_stand_in_for_stock_options() {
        let before = counts(&[("stock_options", 9), (KIND_UNNAMED_OPTIONS, 2)]);
        let today = counts(&[(KIND_UNNAMED_OPTIONS, 40)]);
        assert_eq!(
            compare_kinds(&today, &before),
            DayLook::Missing(vec!["stock_options".to_owned()])
        );
        let named = counts(&[("stock_options", 9)]);
        assert_eq!(compare_kinds(&named, &before), DayLook::AllKindsPresent);
    }

    #[test]
    fn test_look_at_secs_waits_for_the_last_candles() {
        // A drill over at 12:30, a Muhurat over at 15:40, a full day: 16:00.
        for end in [45_000, 56_400, 56_700] {
            assert_eq!(look_at_secs(end), 57_600);
        }
        // An evening session: 15 minutes after its own end.
        assert_eq!(look_at_secs(19 * 3_600), 19 * 3_600 + 900);
        assert_eq!(look_at_secs(u32::MAX), u32::MAX);
    }

    #[test]
    fn test_kind_counts_sql_reads_one_day_of_one_feed() {
        let day = NaiveDate::from_ymd_opt(2026, 11, 8).expect("date");
        let sql = kind_counts_sql(day);
        for part in [
            "from candles_1m where ts in '2026-11-08' and feed = 'dhan'",
            "contract like 'BANKNIFTY-%'",
            "select distinct security_id, segment, case",
            "contract is null then 'unnamed_options'",
            "'stock_options'",
        ] {
            assert!(sql.contains(part), "`{part}` not in {sql}");
        }
    }

    #[test]
    fn test_kind_counts_sql_distinguishes_futures_options_and_unnamed_in_order() {
        let day = NaiveDate::from_ymd_opt(2026, 12, 24).expect("date");
        let sql = kind_counts_sql(day);
        let index_future_names = INDEX_FUTURE_SYMBOLS
            .iter()
            .map(|s| format!("contract like '{s}-%'"))
            .collect::<Vec<_>>()
            .join(" or ");
        let index_names =
            "contract like 'NIFTY-%' or contract like 'BANKNIFTY-%' or contract like 'SENSEX-%'";
        let unnamed = format!(
            "when segment in ('NSE_FNO', 'BSE_FNO') and contract is null then '{KIND_UNNAMED_OPTIONS}'"
        );
        let index_futures = format!(
            "when segment in ('NSE_FNO', 'BSE_FNO') and contract like '%-FUT' and ({index_future_names}) then 'index_futures'"
        );
        let stock_futures =
            "when segment in ('NSE_FNO', 'BSE_FNO') and contract like '%-FUT' then 'stock_futures'";
        let index_options = format!(
            "when segment in ('NSE_FNO', 'BSE_FNO') and ({index_names}) then 'index_options'"
        );
        let stock_options = "when segment in ('NSE_FNO', 'BSE_FNO') then 'stock_options'";

        let pos_unnamed = sql.find(&unnamed).expect("unnamed_options arm");
        let pos_idx_fut = sql.find(&index_futures).expect("index_futures arm");
        let pos_stk_fut = sql.find(stock_futures).expect("stock_futures arm");
        let pos_idx_opt = sql.find(&index_options).expect("index_options arm");
        let pos_stk_opt = sql.find(stock_options).expect("stock_options arm");

        assert!(pos_unnamed < pos_idx_fut);
        assert!(pos_idx_fut < pos_stk_fut);
        assert!(pos_stk_fut < pos_idx_opt);
        assert!(pos_idx_opt < pos_stk_opt);

        let before = counts(&[
            ("index_spot", 3),
            ("stock_spot", 210),
            ("index_futures", 18),
            ("stock_futures", 600),
            ("index_options", 400),
            ("stock_options", 19_000),
        ]);
        let missing_fut = counts(&[
            ("index_spot", 3),
            ("stock_spot", 210),
            ("stock_futures", 600),
            ("index_options", 400),
            ("stock_options", 19_000),
        ]);
        assert_eq!(
            compare_kinds(&missing_fut, &before),
            DayLook::Missing(vec!["index_futures".to_owned()])
        );
        assert_eq!(compare_kinds(&before, &before), DayLook::AllKindsPresent);
    }

    /// Regression (W46-RedTeam-5): `FINNIFTY`, `MIDCPNIFTY`, `NIFTYNXT50`,
    /// `BANKEX`, and `SENSEX50` futures must match the `index_futures` SQL
    /// `CASE` arm rather than falling into `stock_futures`, so they can never
    /// mask a total `FUTSTK` outage.
    #[test]
    fn test_index_future_symbols_never_fall_into_stock_futures_or_mask_outage() {
        use std::collections::{BTreeMap, HashSet};

        assert_eq!(
            INDEX_FUTURE_SYMBOLS,
            [
                "NIFTY",
                "BANKNIFTY",
                "FINNIFTY",
                "MIDCPNIFTY",
                "NIFTYNXT50",
                "SENSEX",
                "BANKEX",
                "SENSEX50",
            ]
            .as_slice()
        );
        let unique: HashSet<&str> = INDEX_FUTURE_SYMBOLS.iter().copied().collect();
        assert_eq!(unique.len(), INDEX_FUTURE_SYMBOLS.len());
        for &sym in FULL_CHAIN_INDEX_SYMBOLS {
            assert!(
                unique.contains(sym),
                "FULL_CHAIN_INDEX_SYMBOLS entry `{sym}` missing from INDEX_FUTURE_SYMBOLS"
            );
        }
        for &sym in INDEX_FUTURE_SYMBOLS {
            assert!(
                !sym.is_empty()
                    && sym
                        .bytes()
                        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit()),
                "unsafe SQL literal symbol `{sym}`"
            );
        }

        // Parse the actual generated `index_futures` LIKE clauses from SQL so
        // this test evaluates the emitted SQL predicate directly.
        let day = NaiveDate::from_ymd_opt(2026, 12, 24).expect("date");
        let sql = kind_counts_sql(day);
        let prefix = "when segment in ('NSE_FNO', 'BSE_FNO') and contract like '%-FUT' and (";
        let suffix = ") then 'index_futures'";
        let start = sql.find(prefix).expect("index_futures arm") + prefix.len();
        let end = start + sql[start..].find(suffix).expect("index_futures arm end");
        let sql_idx_fut_prefixes: Vec<&str> = sql[start..end]
            .split(" or ")
            .map(|clause| {
                clause
                    .strip_prefix("contract like '")
                    .and_then(|rest| rest.strip_suffix("%'"))
                    .unwrap_or_else(|| panic!("unexpected LIKE clause: {clause}"))
            })
            .collect();

        let classify_fno = |contract: Option<&str>| -> &'static str {
            let Some(label) = contract else {
                return KIND_UNNAMED_OPTIONS;
            };
            if label.ends_with("-FUT") {
                if sql_idx_fut_prefixes.iter().any(|p| label.starts_with(p)) {
                    "index_futures"
                } else {
                    "stock_futures"
                }
            } else if FULL_CHAIN_INDEX_SYMBOLS
                .iter()
                .any(|sym| label.starts_with(&format!("{sym}-")))
            {
                "index_options"
            } else {
                "stock_options"
            }
        };

        for label in [
            "NIFTY-29Dec2026-FUT",
            "BANKNIFTY-29Dec2026-FUT",
            "FINNIFTY-29Dec2026-FUT",
            "MIDCPNIFTY-29Dec2026-FUT",
            "NIFTYNXT50-29Dec2026-FUT",
            "SENSEX-29Dec2026-FUT",
            "BANKEX-29Dec2026-FUT",
            "SENSEX50-29Dec2026-FUT",
        ] {
            assert_eq!(
                classify_fno(Some(label)),
                "index_futures",
                "`{label}` must classify as index_futures, never stock_futures"
            );
        }
        for label in ["RELIANCE-29Dec2026-FUT", "BAJAJ-AUTO-29Dec2026-FUT"] {
            assert_eq!(classify_fno(Some(label)), "stock_futures", "`{label}`");
        }
        assert_eq!(classify_fno(None), KIND_UNNAMED_OPTIONS);

        // Simulate a special day where stock futures suffered a 100% outage while
        // FINNIFTY, MIDCPNIFTY, and NIFTYNXT50 futures traded normally.
        let mut today_map: BTreeMap<&str, i64> = BTreeMap::from([
            ("index_spot", 3),
            ("stock_spot", 210),
            ("index_options", 400),
            ("stock_options", 19_000),
        ]);
        for label in [
            "FINNIFTY-29Dec2026-FUT",
            "MIDCPNIFTY-29Dec2026-FUT",
            "NIFTYNXT50-29Dec2026-FUT",
        ] {
            *today_map.entry(classify_fno(Some(label))).or_insert(0) += 1;
        }
        assert_eq!(today_map.get("index_futures"), Some(&3));
        assert_eq!(today_map.get("stock_futures"), None);

        let before = counts(&[
            ("index_spot", 3),
            ("stock_spot", 210),
            ("index_futures", 18),
            ("stock_futures", 600),
            ("index_options", 400),
            ("stock_options", 19_000),
        ]);
        let today: Vec<KindCount> = today_map
            .into_iter()
            .map(|(k, v)| KindCount {
                kind: k.to_owned(),
                instruments: v,
            })
            .collect();
        assert_eq!(
            compare_kinds(&today, &before),
            DayLook::Missing(vec!["stock_futures".to_owned()])
        );
    }

    #[test]
    fn test_kind_counts_sql_classifies_mcx_commodity_futures_options_and_unnamed() {
        let day = NaiveDate::from_ymd_opt(2026, 12, 24).expect("date");
        let sql = kind_counts_sql(day);
        let stock_options = "when segment in ('NSE_FNO', 'BSE_FNO') then 'stock_options'";
        let mcx_unnamed =
            format!("when segment = 'MCX_COMM' and contract is null then '{KIND_UNNAMED_OPTIONS}'");
        let mcx_fut =
            "when segment = 'MCX_COMM' and contract like '%-FUT' then 'commodity_futures'";
        let mcx_opt = "when segment = 'MCX_COMM' then 'commodity_options'";
        let other = "else 'other' end kind";

        let pos_stk_opt = sql.find(stock_options).expect("stock_options arm");
        let pos_mcx_unnamed = sql.find(&mcx_unnamed).expect("mcx unnamed arm");
        let pos_mcx_fut = sql.find(mcx_fut).expect("commodity_futures arm");
        let pos_mcx_opt = sql.find(mcx_opt).expect("commodity_options arm");
        let pos_other = sql.find(other).expect("else other arm");

        assert!(pos_stk_opt < pos_mcx_unnamed);
        assert!(pos_mcx_unnamed < pos_mcx_fut);
        assert!(pos_mcx_fut < pos_mcx_opt);
        assert!(pos_mcx_opt < pos_other);

        let before = counts(&[
            ("index_spot", 3),
            ("stock_spot", 210),
            ("index_futures", 18),
            ("stock_futures", 600),
            ("index_options", 400),
            ("stock_options", 19_000),
            ("commodity_futures", 100),
            ("commodity_options", 1_000),
        ]);
        let missing_mcx_opt = counts(&[
            ("index_spot", 3),
            ("stock_spot", 210),
            ("index_futures", 18),
            ("stock_futures", 600),
            ("index_options", 400),
            ("stock_options", 19_000),
            ("commodity_futures", 100),
            (KIND_UNNAMED_OPTIONS, 25),
        ]);
        assert_eq!(
            compare_kinds(&missing_mcx_opt, &before),
            DayLook::Missing(vec!["commodity_options".to_owned()]),
            "unnamed MCX rows must never mask a commodity_options outage"
        );
        let missing_mcx_fut = counts(&[
            ("index_spot", 3),
            ("stock_spot", 210),
            ("index_futures", 18),
            ("stock_futures", 600),
            ("index_options", 400),
            ("stock_options", 19_000),
            ("commodity_options", 1_000),
        ]);
        assert_eq!(
            compare_kinds(&missing_mcx_fut, &before),
            DayLook::Missing(vec!["commodity_futures".to_owned()])
        );
    }

    #[test]
    fn test_parse_kind_counts_refuses_what_it_cannot_read() {
        assert_eq!(
            parse_kind_counts(r#"{"dataset":[["index_spot",3],["stock_options",0]]}"#),
            Ok(counts(&[("index_spot", 3), ("stock_options", 0)]))
        );
        assert_eq!(parse_kind_counts(r#"{"dataset":[]}"#), Ok(Vec::new()));
        for bad in [
            "",
            "{}",
            r#"{"error":"table does not exist"}"#,
            r#"{"dataset":[["index_spot"]]}"#,
            r#"{"dataset":[[null,3]]}"#,
            r#"{"dataset":[["index_spot","3"]]}"#,
        ] {
            assert!(parse_kind_counts(bad).is_err(), "{bad}");
        }
    }

    proptest! {
        /// A kind is named missing exactly when the comparison day had it and
        /// today does not.
        #[test]
        fn proptest_compare_kinds_matches_the_set_difference(
            today in proptest::collection::vec(0i64..3, 7),
            before in proptest::collection::vec(0i64..3, 7),
        ) {
            const KINDS: [&str; 7] = [
                "index_spot",
                "stock_spot",
                "index_futures",
                "stock_futures",
                "index_options",
                "stock_options",
                "other",
            ];
            let rows = |n: &[i64]| {
                counts(&KINDS.iter().copied().zip(n.iter().copied()).collect::<Vec<_>>())
            };
            let want: Vec<String> = KINDS
                .iter()
                .enumerate()
                .filter(|&(i, _)| {
                    before.get(i).copied().unwrap_or(0) > 0
                        && today.get(i).copied().unwrap_or(0) == 0
                })
                .map(|(_, kind)| (*kind).to_owned())
                .collect();
            let got = compare_kinds(&rows(&today), &rows(&before));
            if today.iter().all(|n| *n == 0) {
                prop_assert_eq!(got, DayLook::NothingRecorded);
            } else if before.iter().all(|n| *n == 0) {
                prop_assert_eq!(got, DayLook::NothingToCompare);
            } else if want.is_empty() {
                prop_assert_eq!(got, DayLook::AllKindsPresent);
            } else {
                prop_assert_eq!(got, DayLook::Missing(want));
            }
        }
    }
}
