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

use std::collections::HashMap;
use std::time::Duration;

use chrono::NaiveDate;
use tracing::{info, warn};

use tickvault_common::config::QuestDbConfig;
use tickvault_common::constants::TICK_PERSIST_END_SECS_OF_DAY_IST;
use tickvault_common::contract_clock::{ContractClock, DerivativeKind, SessionKind};
use tickvault_common::error_code::ErrorCode;
use tickvault_common::feed::Feed;
use tickvault_common::segment::segment_str_to_code;
use tickvault_common::types::ExchangeSegment;
use tickvault_storage::expiry_scope_audit_persistence::ExpiryScopeClock;

use crate::contract_clock_book::{clock_of_row, session_kind_of};
use crate::contract_underlying_map::ContractKey;
use crate::dhan_contract_universe::ContractRow;
use crate::expiry_scope_check::{artifact_option_segment, preferred_option_rows, ymd_of};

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
    /// The contract that traded furthest past its close.
    pub worst_late: Option<LastTrade>,
}

/// Compares each contract's last trade with its closing time on `day_ymd`.
/// `option_rows` holds one row per contract. Pure, O(rows + trades).
#[must_use]
pub fn judge_last_trades(
    option_rows: &[&ContractRow],
    trades: &[LastTrade],
    day_ymd: u32,
    session: SessionKind,
) -> ClockReport {
    let mut rows: HashMap<ContractKey, &ContractRow> = HashMap::with_capacity(option_rows.len());
    for row in option_rows {
        if let Some(segment) = artifact_option_segment(&row.x) {
            rows.insert((row.i, segment), row);
        }
    }
    let mut report = ClockReport {
        verdict: ClockVerdict::NotJudged,
        late_contracts: 0,
        unknown_contracts: 0,
        groups: [None; ClockGroup::ALL.len()],
        worst_late: None,
    };
    let mut worst_by = 0_i64;
    for &(key, last_secs) in trades {
        let clock = rows
            .get(&key)
            .and_then(|row| clock_of_row(row, day_ymd, session).ok());
        let Some(clock) = clock else {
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
        let slot = &mut report.groups[ClockGroup::of(&clock).index()];
        let newest = slot.map_or(last_secs, |(held, _)| held.max(last_secs));
        *slot = Some((newest, close));
    }
    let judged = report.groups.iter().flatten().count();
    let quiet = report
        .groups
        .iter()
        .flatten()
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

async fn read_last_trades(
    questdb: &QuestDbConfig,
    day: NaiveDate,
) -> Result<Vec<LastTrade>, String> {
    let client = tickvault_storage::http_client::build_probe_client(CLOCK_QUERY_TIMEOUT_SECS)
        .map_err(|e| format!("client build: {e}"))?;
    let url = format!("http://{}:{}/exec", questdb.host, questdb.http_port);
    let sql = last_trade_sql(day);
    let read = async {
        let resp = client
            .get(&url)
            .query(&[("query", sql.as_str())])
            .send()
            .await
            .map_err(|e| format!("request: {e}"))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(format!("status {status}"));
        }
        resp.text().await.map_err(|e| format!("body: {e}"))
    };
    let body = tokio::time::timeout(Duration::from_secs(CLOCK_QUERY_TIMEOUT_SECS), read)
        .await
        .map_err(|_| "timeout".to_owned())??;
    parse_last_trades(&body)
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
    let Some(contracts) = contracts else {
        return not_judged("artifact_missing");
    };
    let session = session_kind_of(Some(day));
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
        judge_last_trades(
            &preferred_option_rows(contracts, ymd),
            &trades,
            ymd,
            session,
        )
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
            "contract closing times: every option group traded to its close and none after it"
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
