//! The evening check that our contract closing times are right.
//!
//! Runs inside the evening (15:55 IST) expiry-scope check
//! (`expiry_scope_check`), after the close and never on the price path. It reads when each option contract
//! last traded today from our own `ticks`, gives each contract the closing
//! time the dated rule gives it (`contract_clock_book::clock_of_row`), and
//! compares them. The answer goes into the `clock_*` columns of the same
//! `expiry_scope_audit` row: no new table, no page, no alarm.
//!
//! # What it can and cannot show
//!
//! | Finding | Means |
//! |---|---|
//! | `late_trades` | a contract traded more than [`LATE_TRADE_GRACE_SECS`] after its close: our closing time is wrong (or its expiry is) |
//! | `quiet_early` | a whole group's last trade is over [`QUIET_GROUP_SECS`] before its close: the exchange may have closed it earlier, or our feed or database was behind |
//!
//! One thin contract with no late trade is normal, so quietness is judged on a
//! whole group, never on one contract. **Limit:** the feed keeps prices only
//! up to 15:45, so a trade after 15:45 cannot be seen here. The check can
//! prove the 15:30 rule wrong; it cannot prove 15:45 too early.
//!
//! # Complexity
//!
//! One grouped read of the last [`READ_BACK_SECS`] of the capture day,
//! O(those ticks) inside QuestDB, then O(contracts) here off the runtime
//! worker. Once a day.

use std::time::Duration;

use chrono::NaiveDate;
use tracing::{info, warn};

use tickvault_common::config::QuestDbConfig;
use tickvault_common::constants::TICK_PERSIST_END_SECS_OF_DAY_IST;
use tickvault_common::contract_clock::{ContractClock, DerivativeKind, SessionKind};
use tickvault_common::error_code::ErrorCode;
use tickvault_common::feed::Feed;
use tickvault_common::segment::segment_str_to_code;
use tickvault_common::session_window::{
    mcx_close_secs_of_day_ist, mcx_persist_end_secs_of_day_ist,
};
use tickvault_common::types::ExchangeSegment;
use tickvault_storage::expiry_scope_audit_persistence::ExpiryScopeClock;

#[cfg(test)]
use crate::contract_clock_book::clock_of_row;
use crate::contract_clock_book::{build_clock_map, session_kind_of};
use crate::contract_underlying_map::ContractKey;
use crate::dhan_contract_universe::ContractRow;
#[cfg(test)]
use crate::expiry_scope_check::preferred_derivative_rows;
use crate::expiry_scope_check::ymd_of;

const MICROS_PER_SEC: i64 = 1_000_000;

/// A trade this many seconds after the close still counts as on time.
pub const LATE_TRADE_GRACE_SECS: i64 = 5;
/// A group whose last trade is more than this before its close is reported.
/// Our own reading aid, not an exchange rule.
pub const QUIET_GROUP_SECS: i64 = 300;
/// How far back from the end of the capture day the read goes: one hour
/// covers every closing time in the table with room before it.
pub const READ_BACK_SECS: u32 = 3_600;
/// Timeout of the one read. Not retried: the next day checks again.
pub const CLOCK_QUERY_TIMEOUT_SECS: u64 = 60;
/// Most rows one read takes (the feed carries at most 25,000 instruments);
/// more is reported as `not_judged`.
pub const CLOCK_MAX_ROWS: usize = 100_000;

/// The groups the check judges, in column order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClockGroup {
    /// Index options on their own expiry day.
    ExpiringIndex,
    /// Every other index option.
    OtherIndex,
    /// Stock options, expiring or not.
    Stock,
}

impl ClockGroup {
    /// Every group, in index order.
    pub const ALL: [Self; 3] = [Self::ExpiringIndex, Self::OtherIndex, Self::Stock];

    /// The group of a contract. O(1).
    #[must_use]
    pub const fn of(clock: &ContractClock) -> Self {
        match (clock.kind, clock.expires_today) {
            (DerivativeKind::Index, true) => Self::ExpiringIndex,
            (DerivativeKind::Index, false) => Self::OtherIndex,
            (DerivativeKind::Stock, _) => Self::Stock,
        }
    }

    /// The group's name in the detail text.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ExpiringIndex => "expiring_index",
            Self::OtherIndex => "other_index",
            Self::Stock => "stock",
        }
    }

    const fn index(self) -> usize {
        match self {
            Self::ExpiringIndex => 0,
            Self::OtherIndex => 1,
            Self::Stock => 2,
        }
    }
}

/// What the day's trades say about the closing times.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClockVerdict {
    /// Every contract stopped in time and every group traded to its close.
    Clean,
    /// At least one contract traded after its close.
    LateTrades,
    /// A whole group stopped well before its close.
    QuietEarly,
    /// Nothing could be judged, or not completely.
    NotJudged,
}

impl ClockVerdict {
    /// The `clock_verdict` SYMBOL value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Clean => "clean",
            Self::LateTrades => "late_trades",
            Self::QuietEarly => "quiet_early",
            Self::NotJudged => "not_judged",
        }
    }
}

/// One contract's last trade: composite key and IST epoch seconds.
pub type LastTrade = (ContractKey, i64);

/// The judged day.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClockReport {
    /// The verdict.
    pub verdict: ClockVerdict,
    /// Contracts that traded after their close (plus the grace).
    pub late_contracts: usize,
    /// Contracts that traded but have no closing time.
    pub unknown_contracts: usize,
    /// Per [`ClockGroup::ALL`]: (last trade, close), IST epoch seconds;
    /// `None` when no contract of the group traded in the read window.
    pub groups: [Option<(i64, i64)>; ClockGroup::ALL.len()],
    /// MCX commodity derivatives group: (last trade, close), IST epoch seconds;
    /// `None` when no MCX contract traded in the read window. Kept separate
    /// from [`Self::groups`] so MCX (`23:30`/`23:55 IST`) never mixes with NSE
    /// stock derivatives (`15:45 IST`).
    pub mcx_group: Option<(i64, i64)>,
    /// The contract that traded furthest past its close.
    pub worst_late: Option<LastTrade>,
}

/// Compares each contract's last trade with its closing time on `day_ymd`.
/// `option_rows` may contain raw derivative rows; duplicate keys resolve via
/// [`build_clock_map`] so live rows strictly supersede expired/zero-expiry rows
/// and disagreeing live rows count as `unknown_contracts` (`NotJudged`),
/// independent of file order. Pure, O(rows + trades).
#[must_use]
pub fn judge_last_trades(
    option_rows: &[&ContractRow],
    trades: &[LastTrade],
    day_ymd: u32,
    session: SessionKind,
) -> ClockReport {
    let clocks = build_clock_map(option_rows.iter().copied(), day_ymd, session);
    let mut report = ClockReport {
        verdict: ClockVerdict::NotJudged,
        late_contracts: 0,
        unknown_contracts: 0,
        groups: [None; ClockGroup::ALL.len()],
        mcx_group: None,
        worst_late: None,
    };
    let mut worst_by = 0_i64;
    for &(key, last_secs) in trades {
        let Some(clock) = clocks.get(&key).and_then(|res| res.ok()) else {
            report.unknown_contracts += 1;
            continue;
        };
        let close = clock.close_today_ist_secs;
        let past = last_secs.saturating_sub(close);
        if past > LATE_TRADE_GRACE_SECS {
            report.late_contracts += 1;
            if past > worst_by {
                worst_by = past;
                report.worst_late = Some((key, last_secs));
            }
        }
        let slot = if key.1 == ExchangeSegment::McxComm {
            &mut report.mcx_group
        } else {
            &mut report.groups[ClockGroup::of(&clock).index()]
        };
        let newest = slot.map_or(last_secs, |(held, _)| held.max(last_secs));
        *slot = Some((newest, close));
    }
    let judged = report.groups.iter().flatten().count() + usize::from(report.mcx_group.is_some());
    let quiet = report
        .groups
        .iter()
        .flatten()
        .chain(report.mcx_group.iter())
        .any(|(last, close)| close.saturating_sub(*last) > QUIET_GROUP_SECS);
    report.verdict = if report.late_contracts > 0 {
        ClockVerdict::LateTrades
    } else if judged == 0 || report.unknown_contracts > 0 {
        ClockVerdict::NotJudged
    } else if quiet {
        ClockVerdict::QuietEarly
    } else {
        ClockVerdict::Clean
    };
    report
}

/// `HH:MM:SS` of an IST epoch second.
fn clock_text(ist_secs: i64) -> String {
    let s = ist_secs.rem_euclid(86_400);
    format!("{:02}:{:02}:{:02}", s / 3_600, s / 60 % 60, s % 60)
}

/// The report as the audit row's columns. The detail reads
/// `expiring_index=15:29:59/15:30:00;...`: each group's last trade, then the
/// closing time used; a group that did not trade is left out. `fallback` is the
/// reason written when the day was not judged. O(groups).
#[must_use]
pub fn audit_columns(report: &ClockReport, fallback: &str) -> ExpiryScopeClock {
    let mut detail = String::new();
    for g in ClockGroup::ALL {
        if let Some((last, close)) = report.groups[g.index()] {
            detail.push_str(&format!(
                "{}={}/{};",
                g.as_str(),
                clock_text(last),
                clock_text(close)
            ));
        }
    }
    if let Some((last, close)) = report.mcx_group {
        detail.push_str(&format!("mcx={}/{};", clock_text(last), clock_text(close)));
    }
    detail.push_str(&format!("unknown_contracts={}", report.unknown_contracts));
    if let Some(((id, segment), secs)) = report.worst_late {
        detail.push_str(&format!(
            ";latest_late={id}/{}@{}",
            segment.as_str(),
            clock_text(secs)
        ));
    }
    if report.verdict == ClockVerdict::NotJudged && !fallback.is_empty() {
        detail.push_str(";why=");
        detail.push_str(fallback);
    }
    ExpiryScopeClock {
        verdict: report.verdict.as_str(),
        // A day not judged, or not completely, has no late count: 0 would
        // read as "none were late".
        late_contracts: if report.verdict == ClockVerdict::NotJudged {
            -1
        } else {
            i64::try_from(report.late_contracts).unwrap_or(i64::MAX)
        },
        detail,
    }
}

/// The columns of a day that was not judged.
#[must_use]
pub fn not_judged(why: &str) -> ExpiryScopeClock {
    ExpiryScopeClock {
        detail: format!("why={why}"),
        ..ExpiryScopeClock::default()
    }
}

/// The read: the last trade second of every F&O contract in the last
/// [`READ_BACK_SECS`] of `day`'s capture. `ticks.ts` is the exchange trade
/// time (IST), so the newest row of a contract is its last trade; a repeated
/// quote more than 2 s old is not in `ticks` at all. Pure.
#[must_use]
pub fn last_trade_sql(day: NaiveDate) -> String {
    let d = day.format("%Y-%m-%d");
    let hms = |secs: u32| clock_text(i64::from(secs));
    format!(
        "select security_id, segment, cast(max(ts) as long) from ticks \
         where ts >= '{d}T{}.000000Z' and ts < '{d}T{}.000000Z' \
         and feed = '{}' and segment in ('NSE_FNO', 'BSE_FNO') \
         group by security_id, segment limit {}",
        hms(TICK_PERSIST_END_SECS_OF_DAY_IST - READ_BACK_SECS),
        hms(TICK_PERSIST_END_SECS_OF_DAY_IST),
        Feed::Dhan.as_str(),
        CLOCK_MAX_ROWS + 1
    )
}

/// The MCX counterpart of [`last_trade_sql`]: reads the last trade second of
/// every `MCX_COMM` contract from one hour before Choice B close
/// (`22:30` summer / `22:55` winter IST) through the end of the MCX persist
/// arrival window (`23:34` summer / `23:59` winter IST), so both early
/// quietness and post-close late trades are visible. Pure.
#[must_use]
pub fn last_trade_sql_for_mcx(day: NaiveDate) -> String {
    let d = day.format("%Y-%m-%d");
    let hms = |secs: u32| clock_text(i64::from(secs));
    let close = mcx_close_secs_of_day_ist(day);
    let persist_end = mcx_persist_end_secs_of_day_ist(day);
    format!(
        "select security_id, segment, cast(max(ts) as long) from ticks \
         where ts >= '{d}T{}.000000Z' and ts < '{d}T{}.000000Z' \
         and feed = '{}' and segment = 'MCX_COMM' \
         group by security_id, segment limit {}",
        hms(close - READ_BACK_SECS),
        hms(persist_end),
        Feed::Dhan.as_str(),
        CLOCK_MAX_ROWS + 1
    )
}

/// Parses QuestDB's answer to [`last_trade_sql`]. A row that cannot be read
/// fails the whole answer: a silently dropped contract could be the late one.
/// Pure, O(rows).
///
/// # Errors
/// Not JSON, no `dataset`, an unreadable row, or more than
/// [`CLOCK_MAX_ROWS`] rows.
pub fn parse_last_trades(body: &str) -> Result<Vec<LastTrade>, String> {
    let value: serde_json::Value =
        serde_json::from_str(body).map_err(|_| "response is not valid JSON".to_owned())?;
    let dataset = value
        .get("dataset")
        .and_then(|d| d.as_array())
        .ok_or_else(|| "response has no `dataset` array".to_owned())?;
    if dataset.len() > CLOCK_MAX_ROWS {
        return Err("row cap hit".to_owned());
    }
    dataset
        .iter()
        .map(|row| {
            let id = row.get(0).and_then(serde_json::Value::as_u64)?;
            let code = segment_str_to_code(row.get(1)?.as_str()?)?;
            let segment = ExchangeSegment::from_byte(code)?;
            let micros = row.get(2).and_then(serde_json::Value::as_i64)?;
            Some(((id, segment), micros.div_euclid(MICROS_PER_SEC)))
        })
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| "unreadable row".to_owned())
}

async fn run_last_trade_query(
    client: &reqwest::Client,
    url: &str,
    sql: &str,
) -> Result<Vec<LastTrade>, String> {
    let resp = client
        .get(url)
        .query(&[("query", sql)])
        .send()
        .await
        .map_err(|e| format!("request: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("status {status}"));
    }
    let body = resp.text().await.map_err(|e| format!("body: {e}"))?;
    parse_last_trades(&body)
}

async fn read_last_trades(
    questdb: &QuestDbConfig,
    day: NaiveDate,
) -> Result<Vec<LastTrade>, String> {
    let client = tickvault_storage::http_client::build_probe_client(CLOCK_QUERY_TIMEOUT_SECS)
        .map_err(|e| format!("client build: {e}"))?;
    let url = format!("http://{}:{}/exec", questdb.host, questdb.http_port);
    let nse_sql = last_trade_sql(day);
    let mcx_sql = last_trade_sql_for_mcx(day);
    // Run NSE/BSE and MCX last-trade queries concurrently inside the single
    // CLOCK_QUERY_TIMEOUT_SECS ceiling so worst-case wall time is unchanged
    // while evening MCX closing times are audited live (Wave 47, RT3-H4).
    let read = async {
        let (mut nse, mcx) = tokio::try_join!(
            run_last_trade_query(&client, &url, &nse_sql),
            run_last_trade_query(&client, &url, &mcx_sql),
        )?;
        if nse.len().saturating_add(mcx.len()) > CLOCK_MAX_ROWS {
            return Err("row cap hit".to_owned());
        }
        nse.extend(mcx);
        Ok(nse)
    };
    tokio::time::timeout(Duration::from_secs(CLOCK_QUERY_TIMEOUT_SECS), read)
        .await
        .map_err(|_| "timeout".to_owned())?
}

/// Checks `day`'s closing times against its last trades and returns the audit
/// columns. Never fails: anything that stops it is `not_judged` with the
/// reason. `contracts` is the day's contract file, `None` when it could not be
/// read. One read, at most [`CLOCK_QUERY_TIMEOUT_SECS`]. Cold.
pub async fn check_closing_times(
    questdb: &QuestDbConfig,
    day: NaiveDate,
    contracts: Option<&[ContractRow]>,
) -> ExpiryScopeClock {
    check_closing_times_with_session(questdb, day, contracts, session_kind_of(Some(day))).await
}

async fn check_closing_times_with_session(
    questdb: &QuestDbConfig,
    day: NaiveDate,
    contracts: Option<&[ContractRow]>,
    session: SessionKind,
) -> ExpiryScopeClock {
    let Some(contracts) = contracts else {
        return not_judged("artifact_missing");
    };
    if session == SessionKind::Special {
        return not_judged("special_session");
    }
    let trades = match read_last_trades(questdb, day).await {
        Ok(trades) => trades,
        Err(err) => {
            info!(%err, "contract closing times: today's last trades could not be read");
            return not_judged("read_failed");
        }
    };
    let ymd = ymd_of(day);
    let report = tickvault_storage::off_worker::off_worker(|| {
        let row_refs: Vec<&ContractRow> = contracts.iter().collect();
        judge_last_trades(&row_refs, &trades, ymd, session)
    });
    let why = if session == SessionKind::Unknown {
        "calendar_unknown"
    } else if trades.is_empty() {
        "no_trades"
    } else {
        "unknown_contracts"
    };
    let columns = audit_columns(&report, why);
    match report.verdict {
        ClockVerdict::Clean => info!(
            detail = columns.detail.as_str(),
            "contract closing times: every derivative group traded to its close and none after it"
        ),
        ClockVerdict::LateTrades | ClockVerdict::QuietEarly | ClockVerdict::NotJudged => warn!(
            code = ErrorCode::ExpiryScope01OffExpiry.code_str(),
            stage = "contract_clock",
            verdict = report.verdict.as_str(),
            late_contracts = report.late_contracts,
            detail = columns.detail.as_str(),
            "contract closing times: today's trades do not confirm the closing times we use \
             (late_trades = a contract traded after its close; quiet_early = a whole group \
             stopped well before it)"
        ),
    }
    columns
}

#[cfg(test)]
#[path = "contract_clock_check_tests.rs"]
mod tests;

#[cfg(test)]
mod wave46_tests {
    use super::*;
    use tickvault_common::contract_clock::{CloseRefusal, ist_midnight_secs};

    const TODAY: u32 = 20261229;
    const LATER: u32 = 20270128;
    const EXPIRED: u32 = 20261222;
    const H15_30: i64 = 55_800;
    const H15_45: i64 = 56_700;

    fn midnight(ymd: u32) -> i64 {
        ist_midnight_secs(ymd).expect("valid date")
    }

    fn fut_row(id: u64, exch: &str, class: &str, underlying: &str, expiry: u32) -> ContractRow {
        ContractRow {
            i: id,
            x: exch.to_owned(),
            c: class.to_owned(),
            e: expiry,
            s: 0,
            l: String::new(),
            u: underlying.to_owned(),
            z: 20,
        }
    }

    fn opt_row(id: u64, exch: &str, class: &str, underlying: &str, expiry: u32) -> ContractRow {
        ContractRow {
            i: id,
            x: exch.to_owned(),
            c: class.to_owned(),
            e: expiry,
            s: 2_400_000,
            l: "CE".to_owned(),
            u: underlying.to_owned(),
            z: 75,
        }
    }

    #[test]
    fn test_wave46_bse_sensex_and_nse_futures_pass_judge_last_trades_as_clean() {
        let day_midnight = midnight(TODAY);
        let rows = vec![
            fut_row(60_001, "BSE", "FUTIDX", "SENSEX", TODAY),
            fut_row(60_002, "BSE", "FUTIDX", "SENSEX", LATER),
            fut_row(50_001, "NSE", "FUTIDX", "NIFTY", TODAY),
            fut_row(50_002, "NSE", "FUTIDX", "NIFTY", LATER),
            fut_row(50_003, "NSE", "FUTSTK", "SBIN", TODAY),
            fut_row(50_004, "NSE", "FUTSTK", "SBIN", LATER),
        ];
        let preferred = preferred_derivative_rows(&rows, TODAY);
        assert_eq!(preferred.len(), 6);

        let trades: Vec<LastTrade> = vec![
            ((60_001, ExchangeSegment::BseFno), day_midnight + H15_30 - 1),
            ((60_002, ExchangeSegment::BseFno), day_midnight + H15_45 - 2),
            ((50_001, ExchangeSegment::NseFno), day_midnight + H15_30 - 2),
            ((50_002, ExchangeSegment::NseFno), day_midnight + H15_45 - 1),
            ((50_003, ExchangeSegment::NseFno), day_midnight + H15_45 - 1),
            ((50_004, ExchangeSegment::NseFno), day_midnight + H15_45 - 3),
        ];
        let report = judge_last_trades(&preferred, &trades, TODAY, SessionKind::Regular);
        assert_eq!(report.verdict, ClockVerdict::Clean);
        assert_eq!(report.late_contracts, 0);
        assert_eq!(report.unknown_contracts, 0);
    }

    #[test]
    fn test_wave46_bse_sensex_futidx_only_passes_clean_on_expiry_and_normal_days() {
        let day_midnight = midnight(TODAY);
        // Expiry day (15:30 IST close)
        let expiry_rows = vec![fut_row(60_001, "BSE", "FUTIDX", "SENSEX", TODAY)];
        let expiry_report = judge_last_trades(
            &preferred_derivative_rows(&expiry_rows, TODAY),
            &[((60_001, ExchangeSegment::BseFno), day_midnight + H15_30 - 1)],
            TODAY,
            SessionKind::Regular,
        );
        assert_eq!(expiry_report.verdict, ClockVerdict::Clean);
        assert_eq!(expiry_report.unknown_contracts, 0);

        // Normal day (non-expiry future; pre-CAS 15:30 IST row)
        let pre_cas = 20260715_u32;
        let pre_cas_later = 20260730_u32;
        let pre_rows = vec![fut_row(60_002, "BSE", "FUTIDX", "SENSEX", pre_cas_later)];
        let pre_report = judge_last_trades(
            &preferred_derivative_rows(&pre_rows, pre_cas),
            &[(
                (60_002, ExchangeSegment::BseFno),
                midnight(pre_cas) + H15_30 - 1,
            )],
            pre_cas,
            SessionKind::Regular,
        );
        assert_eq!(pre_report.verdict, ClockVerdict::Clean);
        assert_eq!(pre_report.unknown_contracts, 0);
    }

    #[test]
    fn test_wave46_unauthorized_bse_contracts_stay_not_judged() {
        let day_midnight = midnight(TODAY);
        let bankex = fut_row(70_001, "BSE", "FUTIDX", "BANKEX", TODAY);
        let bankex_opt = opt_row(70_002, "BSE", "OPTIDX", "BANKEX", TODAY);
        let bse_futstk = fut_row(70_003, "BSE", "FUTSTK", "SBIN", TODAY);
        let sensex50_opt = opt_row(70_004, "BSE", "OPTIDX", "SENSEX50", TODAY);
        let bse_optstk = opt_row(70_005, "BSE", "OPTSTK", "SBIN", TODAY);

        for row in [
            &bankex,
            &bankex_opt,
            &bse_futstk,
            &sensex50_opt,
            &bse_optstk,
        ] {
            assert_eq!(
                clock_of_row(row, TODAY, SessionKind::Regular),
                Err(CloseRefusal::VenueNotCovered)
            );
        }

        let rows = vec![bankex, bankex_opt, bse_futstk, sensex50_opt, bse_optstk];
        let trades: Vec<LastTrade> = vec![
            ((70_001, ExchangeSegment::BseFno), day_midnight + H15_30 - 1),
            ((70_002, ExchangeSegment::BseFno), day_midnight + H15_30 - 1),
            ((70_003, ExchangeSegment::BseFno), day_midnight + H15_30 - 1),
            ((70_004, ExchangeSegment::BseFno), day_midnight + H15_30 - 1),
            ((70_005, ExchangeSegment::BseFno), day_midnight + H15_30 - 1),
        ];
        let report = judge_last_trades(
            &preferred_derivative_rows(&rows, TODAY),
            &trades,
            TODAY,
            SessionKind::Regular,
        );
        assert_eq!(report.verdict, ClockVerdict::NotJudged);
        assert_eq!(report.unknown_contracts, 5);

        // Wave 52 Quote 72: BSE SENSEX OPTIDX is authorized and judges Clean.
        let sensex_opt = opt_row(70_010, "BSE", "OPTIDX", "SENSEX", TODAY);
        assert!(clock_of_row(&sensex_opt, TODAY, SessionKind::Regular).is_ok());
        let sensex_report = judge_last_trades(
            &preferred_derivative_rows(&[sensex_opt], TODAY),
            &[((70_010, ExchangeSegment::BseFno), day_midnight + H15_30 - 1)],
            TODAY,
            SessionKind::Regular,
        );
        assert_eq!(sensex_report.verdict, ClockVerdict::Clean);
        assert_eq!(sensex_report.unknown_contracts, 0);
    }

    #[test]
    fn test_wave46_preferred_derivative_rows_cross_class_reused_id_judges_clean() {
        let day_midnight = midnight(TODAY);
        let expired_nse_opt = opt_row(80_001, "NSE", "OPTIDX", "NIFTY", EXPIRED);
        let live_nse_fut = fut_row(80_001, "NSE", "FUTIDX", "NIFTY", TODAY);
        let expired_bse_opt = opt_row(80_002, "BSE", "OPTIDX", "SENSEX", EXPIRED);
        let live_bse_fut = fut_row(80_002, "BSE", "FUTIDX", "SENSEX", TODAY);

        for rows in [
            vec![
                expired_nse_opt.clone(),
                live_nse_fut.clone(),
                expired_bse_opt.clone(),
                live_bse_fut.clone(),
            ],
            vec![live_nse_fut, expired_nse_opt, live_bse_fut, expired_bse_opt],
        ] {
            let trades: Vec<LastTrade> = vec![
                ((80_001, ExchangeSegment::NseFno), day_midnight + H15_30 - 1),
                ((80_002, ExchangeSegment::BseFno), day_midnight + H15_30 - 1),
            ];
            let report = judge_last_trades(
                &preferred_derivative_rows(&rows, TODAY),
                &trades,
                TODAY,
                SessionKind::Regular,
            );
            assert_eq!(report.verdict, ClockVerdict::Clean);
            assert_eq!(report.unknown_contracts, 0);
            assert_eq!(report.late_contracts, 0);
        }
    }

    #[test]
    fn test_wave46_judge_last_trades_order_independent_live_ambiguity_and_expired_precedence() {
        let day_midnight = midnight(TODAY);

        // 1. Live NSE OPTIDX expiring today (15:30) + live NSE FUTSTK later (15:45)
        //    in BOTH orders -> Ambiguous -> NotJudged (unknown_contracts = 1).
        let live_opt_today = opt_row(42_001, "NSE", "OPTIDX", "NIFTY", TODAY);
        let live_fut_later = fut_row(42_001, "NSE", "FUTSTK", "SBIN", LATER);
        let trade_nse: Vec<LastTrade> =
            vec![((42_001, ExchangeSegment::NseFno), day_midnight + H15_30 - 1)];
        for rows in [
            vec![live_opt_today.clone(), live_fut_later.clone()],
            vec![live_fut_later, live_opt_today],
        ] {
            let refs: Vec<&ContractRow> = rows.iter().collect();
            let report = judge_last_trades(&refs, &trade_nse, TODAY, SessionKind::Regular);
            assert_eq!(report.verdict, ClockVerdict::NotJudged);
            assert_eq!(report.unknown_contracts, 1);
            assert_eq!(report.late_contracts, 0);
        }

        // 2. Expired BSE OPTIDX id=20 + live BSE SENSEX FUTIDX id=20 in BOTH orders
        //    -> live SENSEX 15:30 close wins (Clean before 15:30, LateTrades after 15:30+grace).
        let exp_bse_opt = opt_row(20, "BSE", "OPTIDX", "SENSEX", EXPIRED);
        let live_sensex = fut_row(20, "BSE", "FUTIDX", "SENSEX", TODAY);
        let sensex_on_time: Vec<LastTrade> =
            vec![((20, ExchangeSegment::BseFno), day_midnight + H15_30 - 1)];
        let sensex_late: Vec<LastTrade> = vec![(
            (20, ExchangeSegment::BseFno),
            day_midnight + H15_30 + LATE_TRADE_GRACE_SECS + 1,
        )];
        for rows in [
            vec![exp_bse_opt.clone(), live_sensex.clone()],
            vec![live_sensex.clone(), exp_bse_opt],
        ] {
            let refs: Vec<&ContractRow> = rows.iter().collect();
            let clean = judge_last_trades(&refs, &sensex_on_time, TODAY, SessionKind::Regular);
            assert_eq!(clean.verdict, ClockVerdict::Clean);
            assert_eq!(clean.unknown_contracts, 0);
            assert_eq!(clean.late_contracts, 0);
            let late = judge_last_trades(&refs, &sensex_late, TODAY, SessionKind::Regular);
            assert_eq!(late.verdict, ClockVerdict::LateTrades);
            assert_eq!(late.late_contracts, 1);
        }

        // 3. Live BSE BANKEX FUTIDX id=20 + live BSE SENSEX FUTIDX id=20 in BOTH orders
        //    -> Ambiguous -> NotJudged (unknown_contracts = 1).
        let live_bankex = fut_row(20, "BSE", "FUTIDX", "BANKEX", TODAY);
        for rows in [
            vec![live_bankex.clone(), live_sensex.clone()],
            vec![live_sensex, live_bankex],
        ] {
            let refs: Vec<&ContractRow> = rows.iter().collect();
            let report = judge_last_trades(&refs, &sensex_on_time, TODAY, SessionKind::Regular);
            assert_eq!(report.verdict, ClockVerdict::NotJudged);
            assert_eq!(report.unknown_contracts, 1);
        }

        // 4. Live NSE FUTSTK + trailing expired NSE FUTSTK (and reversed) in raw
        //    `judge_last_trades` -> live row wins, NOT overwritten by trailing expired row.
        let live_stk_fut = fut_row(55_001, "NSE", "FUTSTK", "SBIN", LATER);
        let exp_stk_fut = fut_row(55_001, "NSE", "FUTSTK", "SBIN", EXPIRED);
        let stk_trade: Vec<LastTrade> =
            vec![((55_001, ExchangeSegment::NseFno), day_midnight + H15_45 - 1)];
        for rows in [
            vec![live_stk_fut.clone(), exp_stk_fut.clone()],
            vec![exp_stk_fut, live_stk_fut],
        ] {
            let refs: Vec<&ContractRow> = rows.iter().collect();
            let report = judge_last_trades(&refs, &stk_trade, TODAY, SessionKind::Regular);
            assert_eq!(report.verdict, ClockVerdict::Clean);
            assert_eq!(report.unknown_contracts, 0);
            assert_eq!(report.late_contracts, 0);
        }
    }

    #[tokio::test]
    async fn test_wave46_check_closing_times_live_collision_is_not_judged_in_both_orders() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let day = NaiveDate::from_ymd_opt(2026, 12, 29).expect("valid date");
        let ts_micros = (midnight(TODAY) + H15_30 - 1) * MICROS_PER_SEC;
        let nse_body = format!(r#"{{"dataset":[[42001,"NSE_FNO",{ts_micros}]]}}"#);
        let empty_body = r#"{"dataset":[]}"#;
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let server = tokio::spawn(async move {
            for _ in 0..4 {
                let (mut stream, _) = listener.accept().await.expect("accept");
                let mut buf = [0_u8; 2048];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let body = if req.contains("MCX_COMM") {
                    empty_body
                } else {
                    nse_body.as_str()
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream
                    .write_all(response.as_bytes())
                    .await
                    .expect("write response");
                drop(stream.shutdown().await);
            }
        });

        let cfg = QuestDbConfig {
            host: "127.0.0.1".to_owned(),
            http_port: port,
            pg_port: 1,
            ilp_port: 1,
        };
        let live_opt_today = opt_row(42_001, "NSE", "OPTIDX", "NIFTY", TODAY);
        let live_fut_later = fut_row(42_001, "NSE", "FUTSTK", "SBIN", LATER);
        for rows in [
            vec![live_opt_today.clone(), live_fut_later.clone()],
            vec![live_fut_later, live_opt_today],
        ] {
            let columns = check_closing_times(&cfg, day, Some(&rows)).await;
            assert_eq!(columns.verdict, ClockVerdict::NotJudged.as_str());
            assert_eq!(columns.late_contracts, -1);
            assert!(
                columns.detail.contains("unknown_contracts=1"),
                "expected ambiguous contract to be unjudged: {}",
                columns.detail
            );
        }
        server.abort();
    }
}

#[cfg(test)]
mod wave47_tests {
    use super::*;
    use tickvault_common::contract_clock::ist_midnight_secs;

    const SUMMER_DAY: u32 = 20260715;
    const SUMMER_LATER: u32 = 20260728;
    const WINTER_DAY: u32 = 20261229;
    const WINTER_LATER: u32 = 20270128;
    const WINTER_EXPIRED: u32 = 20261222;
    const H15_30: i64 = 55_800;
    const H15_45: i64 = 56_700;
    const H23_30: i64 = 84_600;
    const H23_55: i64 = 86_100;

    fn midnight(ymd: u32) -> i64 {
        ist_midnight_secs(ymd).expect("valid date")
    }

    fn fut_row(id: u64, exch: &str, class: &str, underlying: &str, expiry: u32) -> ContractRow {
        ContractRow {
            i: id,
            x: exch.to_owned(),
            c: class.to_owned(),
            e: expiry,
            s: 0,
            l: String::new(),
            u: underlying.to_owned(),
            z: 100,
        }
    }

    fn opt_row(id: u64, exch: &str, class: &str, underlying: &str, expiry: u32) -> ContractRow {
        ContractRow {
            i: id,
            x: exch.to_owned(),
            c: class.to_owned(),
            e: expiry,
            s: 7_500_000,
            l: "CE".to_owned(),
            u: underlying.to_owned(),
            z: 100,
        }
    }

    #[test]
    fn test_last_trade_sql_for_mcx_uses_summer_and_winter_choice_b_close() {
        // US DST summer (2026-07-15): close 23:30, persist end 23:34, readback 22:30.
        let summer = NaiveDate::from_ymd_opt(2026, 7, 15).expect("summer date");
        let summer_sql = last_trade_sql_for_mcx(summer);
        assert!(
            summer_sql.contains("ts >= '2026-07-15T22:30:00.000000Z'"),
            "{summer_sql}"
        );
        assert!(
            summer_sql.contains("ts < '2026-07-15T23:34:00.000000Z'"),
            "{summer_sql}"
        );
        assert!(summer_sql.contains("segment = 'MCX_COMM'"), "{summer_sql}");
        assert!(summer_sql.contains("feed = 'dhan'"), "{summer_sql}");
        assert!(
            summer_sql.contains("group by security_id, segment limit 100001"),
            "{summer_sql}"
        );

        // Winter (2026-12-29): close 23:55, persist end 23:59, readback 22:55.
        let winter = NaiveDate::from_ymd_opt(2026, 12, 29).expect("winter date");
        let winter_sql = last_trade_sql_for_mcx(winter);
        assert!(
            winter_sql.contains("ts >= '2026-12-29T22:55:00.000000Z'"),
            "{winter_sql}"
        );
        assert!(
            winter_sql.contains("ts < '2026-12-29T23:59:00.000000Z'"),
            "{winter_sql}"
        );
        assert!(winter_sql.contains("segment = 'MCX_COMM'"), "{winter_sql}");

        // parse_last_trades preserves MCX_COMM segment.
        let parsed = parse_last_trades(r#"{"dataset":[[90001,"MCX_COMM",1784158199000000]]}"#)
            .expect("parse MCX_COMM");
        assert_eq!(
            parsed,
            vec![((90_001, ExchangeSegment::McxComm), 1_784_158_199)]
        );
    }

    #[test]
    fn test_wave47_mcx_judge_last_trades_summer_and_winter_verdicts_and_audit_columns() {
        // Summer day (2026-07-15, close 23:30 IST).
        let smid = midnight(SUMMER_DAY);
        let summer_rows = [
            fut_row(90_001, "MCX", "FUTCOM", "GOLD", SUMMER_DAY),
            opt_row(90_002, "MCX", "OPTFUT", "GOLD", SUMMER_LATER),
        ];
        let summer_refs: Vec<&ContractRow> = summer_rows.iter().collect();

        // Thin FUTCOM stopped 1h early, active OPTFUT traded to 23:29:59 -> Clean.
        let clean_summer = judge_last_trades(
            &summer_refs,
            &[
                ((90_001, ExchangeSegment::McxComm), smid + H23_30 - 3_600),
                ((90_002, ExchangeSegment::McxComm), smid + H23_30 - 1),
            ],
            SUMMER_DAY,
            SessionKind::Regular,
        );
        assert_eq!(clean_summer.verdict, ClockVerdict::Clean);
        assert_eq!(clean_summer.groups, [None, None, None]);
        assert_eq!(
            clean_summer.mcx_group,
            Some((smid + H23_30 - 1, smid + H23_30))
        );
        let cols = audit_columns(&clean_summer, "ignored");
        assert_eq!(cols.verdict, "clean");
        assert_eq!(cols.late_contracts, 0);
        assert_eq!(cols.detail, "mcx=23:29:59/23:30:00;unknown_contracts=0");

        // Trade at 23:30:06 (> 5s grace) on summer day -> LateTrades!
        let late_summer = judge_last_trades(
            &summer_refs,
            &[(
                (90_001, ExchangeSegment::McxComm),
                smid + H23_30 + LATE_TRADE_GRACE_SECS + 1,
            )],
            SUMMER_DAY,
            SessionKind::Regular,
        );
        assert_eq!(late_summer.verdict, ClockVerdict::LateTrades);
        assert_eq!(late_summer.late_contracts, 1);
        let late_cols = audit_columns(&late_summer, "ignored");
        assert!(
            late_cols
                .detail
                .contains("latest_late=90001/MCX_COMM@23:30:06"),
            "{}",
            late_cols.detail
        );

        // Whole MCX group stopped > 300s before 23:30 -> QuietEarly.
        let quiet_summer = judge_last_trades(
            &summer_refs,
            &[(
                (90_001, ExchangeSegment::McxComm),
                smid + H23_30 - QUIET_GROUP_SECS - 1,
            )],
            SUMMER_DAY,
            SessionKind::Regular,
        );
        assert_eq!(quiet_summer.verdict, ClockVerdict::QuietEarly);

        // Winter day (2026-12-29, close 23:55 IST): 23:54:59 is Clean, 23:55:06 is LateTrades.
        let wmid = midnight(WINTER_DAY);
        let winter_rows = [
            fut_row(90_010, "MCX", "FUTCOM", "CRUDEOIL", WINTER_DAY),
            opt_row(90_011, "MCX", "OPTFUT", "CRUDEOIL", WINTER_LATER),
        ];
        let winter_refs: Vec<&ContractRow> = winter_rows.iter().collect();
        let clean_winter = judge_last_trades(
            &winter_refs,
            &[
                ((90_010, ExchangeSegment::McxComm), wmid + H23_55 - 1),
                ((90_011, ExchangeSegment::McxComm), wmid + H23_55 - 2),
            ],
            WINTER_DAY,
            SessionKind::Regular,
        );
        assert_eq!(clean_winter.verdict, ClockVerdict::Clean);
        assert_eq!(
            audit_columns(&clean_winter, "ignored").detail,
            "mcx=23:54:59/23:55:00;unknown_contracts=0"
        );
        let late_winter = judge_last_trades(
            &winter_refs,
            &[(
                (90_010, ExchangeSegment::McxComm),
                wmid + H23_55 + LATE_TRADE_GRACE_SECS + 1,
            )],
            WINTER_DAY,
            SessionKind::Regular,
        );
        assert_eq!(late_winter.verdict, ClockVerdict::LateTrades);
        assert_eq!(late_winter.late_contracts, 1);

        // Unauthorized MCX contract trading -> unknown_contracts = 1 -> NotJudged.
        let unauth_rows = [
            fut_row(90_020, "MCX", "FUTCOM", "CARDAMOM", WINTER_DAY),
            opt_row(90_021, "MCX", "OPTFUT", "ALUMINIUM", WINTER_DAY),
        ];
        let unauth_refs: Vec<&ContractRow> = unauth_rows.iter().collect();
        let unauth_report = judge_last_trades(
            &unauth_refs,
            &[
                ((90_020, ExchangeSegment::McxComm), wmid + H23_55 - 1),
                ((90_021, ExchangeSegment::McxComm), wmid + H23_55 - 1),
            ],
            WINTER_DAY,
            SessionKind::Regular,
        );
        assert_eq!(unauth_report.verdict, ClockVerdict::NotJudged);
        assert_eq!(unauth_report.unknown_contracts, 2);
    }

    #[test]
    fn test_wave47_mixed_nse_and_mcx_keeps_nse_groups_isolated_and_order_independent() {
        let wmid = midnight(WINTER_DAY);
        let rows = [
            opt_row(1, "NSE", "OPTIDX", "NIFTY", WINTER_DAY),
            fut_row(2, "NSE", "FUTSTK", "SBIN", WINTER_LATER),
            // Same id=2 on MCX must stay composite-isolated and never contaminate NSE Stock slot!
            fut_row(2, "MCX", "FUTCOM", "GOLD", WINTER_DAY),
        ];
        let refs: Vec<&ContractRow> = rows.iter().collect();
        let forward_trades: Vec<LastTrade> = vec![
            ((1, ExchangeSegment::NseFno), wmid + H15_30 - 1),
            ((2, ExchangeSegment::NseFno), wmid + H15_45 - 1),
            ((2, ExchangeSegment::McxComm), wmid + H23_55 - 1),
        ];
        let mut reverse_trades = forward_trades.clone();
        reverse_trades.reverse();

        for trades in [forward_trades, reverse_trades] {
            let report = judge_last_trades(&refs, &trades, WINTER_DAY, SessionKind::Regular);
            assert_eq!(report.verdict, ClockVerdict::Clean);
            assert_eq!(report.unknown_contracts, 0);
            assert_eq!(report.late_contracts, 0);
            assert_eq!(
                report.groups,
                [
                    Some((wmid + H15_30 - 1, wmid + H15_30)),
                    None,
                    Some((wmid + H15_45 - 1, wmid + H15_45)),
                ],
                "MCX must never overwrite NSE Stock group close (15:45)"
            );
            assert_eq!(report.mcx_group, Some((wmid + H23_55 - 1, wmid + H23_55)));
        }

        // If NSE Stock is quiet early while MCX trades to 23:55, QuietEarly is still detected!
        let nse_quiet_report = judge_last_trades(
            &refs,
            &[
                ((1, ExchangeSegment::NseFno), wmid + H15_30 - 1),
                (
                    (2, ExchangeSegment::NseFno),
                    wmid + H15_45 - QUIET_GROUP_SECS - 1,
                ),
                ((2, ExchangeSegment::McxComm), wmid + H23_55 - 1),
            ],
            WINTER_DAY,
            SessionKind::Regular,
        );
        assert_eq!(nse_quiet_report.verdict, ClockVerdict::QuietEarly);
    }

    #[test]
    fn test_wave47_mcx_order_independent_live_ambiguity_and_expired_precedence() {
        let wmid = midnight(WINTER_DAY);

        // 1. Live MCX GOLD FUTCOM + live MCX GOLD OPTFUT sharing id -> Ambiguous -> NotJudged in BOTH orders.
        let gold_fut = fut_row(92_001, "MCX", "FUTCOM", "GOLD", WINTER_DAY);
        let gold_opt = opt_row(92_001, "MCX", "OPTFUT", "GOLD", WINTER_DAY);
        let trade_92001 = [((92_001, ExchangeSegment::McxComm), wmid + H23_55 - 1)];
        for rows in [
            vec![gold_fut.clone(), gold_opt.clone()],
            vec![gold_opt, gold_fut.clone()],
        ] {
            let refs: Vec<&ContractRow> = rows.iter().collect();
            let report = judge_last_trades(&refs, &trade_92001, WINTER_DAY, SessionKind::Regular);
            assert_eq!(report.verdict, ClockVerdict::NotJudged);
            assert_eq!(report.unknown_contracts, 1);
        }

        // 2. Live GOLD FUTCOM + live unauthorized CARDAMOM FUTCOM sharing id -> Ambiguous -> NotJudged in BOTH orders.
        let cardamom_live = fut_row(92_001, "MCX", "FUTCOM", "CARDAMOM", WINTER_DAY);
        for rows in [
            vec![gold_fut.clone(), cardamom_live.clone()],
            vec![cardamom_live, gold_fut],
        ] {
            let refs: Vec<&ContractRow> = rows.iter().collect();
            let report = judge_last_trades(&refs, &trade_92001, WINTER_DAY, SessionKind::Regular);
            assert_eq!(report.verdict, ClockVerdict::NotJudged);
            assert_eq!(report.unknown_contracts, 1);
        }

        // 3. Expired unauthorized CARDAMOM FUTCOM + live GOLD FUTCOM sharing id -> live GOLD wins in BOTH orders.
        let cardamom_exp = fut_row(92_002, "MCX", "FUTCOM", "CARDAMOM", WINTER_EXPIRED);
        let gold_live = fut_row(92_002, "MCX", "FUTCOM", "GOLD", WINTER_DAY);
        let trade_92002 = [((92_002, ExchangeSegment::McxComm), wmid + H23_55 - 1)];
        for rows in [
            vec![cardamom_exp.clone(), gold_live.clone()],
            vec![gold_live, cardamom_exp],
        ] {
            let refs: Vec<&ContractRow> = rows.iter().collect();
            let report = judge_last_trades(&refs, &trade_92002, WINTER_DAY, SessionKind::Regular);
            assert_eq!(report.verdict, ClockVerdict::Clean);
            assert_eq!(report.unknown_contracts, 0);
            assert_eq!(report.late_contracts, 0);
        }
    }

    /// Wave 47 RT3-H4: `check_closing_times` executes BOTH `last_trade_sql`
    /// and `last_trade_sql_for_mcx` live over HTTP so MCX evening closing times
    /// (Clean, LateTrades, QuietEarly) are audited in production.
    #[tokio::test]
    async fn test_wave47_check_closing_times_live_mcx_sql_audits_summer_and_winter() {
        use std::sync::{Arc, Mutex};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let day = NaiveDate::from_ymd_opt(2026, 12, 29).expect("winter day");
        let wmid = midnight(WINTER_DAY);
        let nse_micros = (wmid + H15_45 - 1) * MICROS_PER_SEC;
        let mcx_clean_micros = (wmid + H23_55 - 1) * MICROS_PER_SEC;
        let mcx_late_micros = (wmid + H23_55 + LATE_TRADE_GRACE_SECS + 5) * MICROS_PER_SEC;
        let seen_queries: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = Arc::clone(&seen_queries);

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let server = tokio::spawn(async move {
            let mut mcx_call = 0_u32;
            for _ in 0..4 {
                let (mut stream, _) = listener.accept().await.expect("accept");
                let mut buf = [0_u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                seen_clone.lock().expect("lock").push(req.clone());
                let body = if req.contains("MCX_COMM") {
                    mcx_call += 1;
                    let ts = if mcx_call == 1 {
                        mcx_clean_micros
                    } else {
                        mcx_late_micros
                    };
                    format!(r#"{{"dataset":[[91001,"MCX_COMM",{ts}]]}}"#)
                } else {
                    format!(r#"{{"dataset":[[50001,"NSE_FNO",{nse_micros}]]}}"#)
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(resp.as_bytes()).await.expect("write");
                drop(stream.shutdown().await);
            }
        });

        let cfg = QuestDbConfig {
            host: "127.0.0.1".to_owned(),
            http_port: port,
            pg_port: 1,
            ilp_port: 1,
        };
        let rows = vec![
            fut_row(50_001, "NSE", "FUTSTK", "SBIN", WINTER_LATER),
            fut_row(91_001, "MCX", "FUTCOM", "GOLD", WINTER_DAY),
        ];

        // Call 1: both NSE and MCX close cleanly -> Clean with mcx=23:54:59/23:55:00.
        let clean =
            check_closing_times_with_session(&cfg, day, Some(&rows), SessionKind::Regular).await;
        assert_eq!(clean.verdict, ClockVerdict::Clean.as_str(), "{clean:?}");
        assert_eq!(clean.late_contracts, 0);
        assert!(clean.detail.contains("mcx=23:54:59/23:55:00;"), "{clean:?}");

        // Call 2: MCX trades 35s past 23:55 -> LateTrades caught live!
        let late =
            check_closing_times_with_session(&cfg, day, Some(&rows), SessionKind::Regular).await;
        assert_eq!(late.verdict, ClockVerdict::LateTrades.as_str(), "{late:?}");
        assert_eq!(late.late_contracts, 1);
        assert!(late.detail.contains("MCX_COMM"), "{late:?}");

        let queries = seen_queries.lock().expect("lock");
        assert_eq!(queries.len(), 4);
        assert_eq!(queries.iter().filter(|q| q.contains("MCX_COMM")).count(), 2);
        assert_eq!(queries.iter().filter(|q| q.contains("NSE_FNO")).count(), 2);
        server.abort();
    }
}
