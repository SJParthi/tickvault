//! Is there a saved price from the end of the last session for every share and
//! index we listened to then? One bounded read of its hourly candles a look,
//! until the answer is yes; that answer is kept for the day.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use chrono::NaiveDate;
use tickvault_common::config::QuestDbConfig;
use tickvault_common::constants::MAX_DAILY_UNIVERSE_SIZE;
use tickvault_common::premarket::{LineState, MorningCheck, MorningLine};
use tickvault_common::trading_calendar::TradingCalendar;
use tracing::info;

use super::{Morning, line, shown, some_names};
use crate::dhan_contract_universe::read_symbol_map;
use crate::price_bands::job::previous_session;
use crate::xverify_day_record::read_spot_day_record;

const TITLE: &str = "Last session's prices";
/// The bar that opened at 14:15 IST: a share with this one or a later one has
/// a price from the last 75 minutes of the day.
const LAST_BARS_FROM: &str = "14:15:00";
const QUERY_TIMEOUT_SECS: u64 = 10;

/// `(security_id, segment name)`, the pair QuestDB answers with.
type Key = (u64, String);

/// The good answer an earlier look of `day` already has: a finished session
/// does not change.
pub(super) fn answered(earlier: Option<&MorningCheck>, day: NaiveDate) -> Option<MorningLine> {
    earlier?
        .lines
        .iter()
        .find(|l| l.title == TITLE && l.state == LineState::Good)
        .filter(|_| earlier.is_some_and(|c| c.day == day))
        .cloned()
}

/// The line. Never waits longer than [`QUERY_TIMEOUT_SECS`] for the database.
pub(super) async fn last_prices_line(morning: &Morning) -> MorningLine {
    let Some(last) = previous_session(&morning.calendar, morning.day) else {
        return MorningLine::not_known(TITLE, "The calendar names no earlier session.");
    };
    let listened = tokio::task::spawn_blocking(move || listened_on(last))
        .await
        .unwrap_or_default();
    if listened.is_empty() {
        return MorningLine::not_known(
            TITLE,
            &format!(
                "There is no list of what we listened to on {}.",
                shown(last)
            ),
        );
    }
    let sql = last_bars_sql(last, &morning.calendar, &listened);
    match ask(&morning.config.questdb, &sql).await {
        Ok(have) => judge(last, &listened, &have),
        Err(why) => {
            // For the log: the page is open to everyone.
            info!(%why, "morning check: no answer about the last session's prices");
            MorningLine::not_known(TITLE, "The database did not answer. It is asked again.")
        }
    }
}

/// `GIFTNIFTY` (`5024`, `IDX_I`) never emits live ticks on Dhan (exempted in
/// `coverage_report.rs`, `dhan_live_crossverify_boot.rs`, and
/// `tick_gap_detector.rs`), so it has no `candles_60m` bar from the session.
fn is_non_ticking_spot(security_id: u64, segment: &str) -> bool {
    security_id == tickvault_common::constants::GIFTNIFTY_INDEX_SECURITY_ID
        && segment == tickvault_common::types::ExchangeSegment::IdxI.as_str()
}

/// Every share and index on the main sockets that day, with its name.
fn listened_on(day: NaiveDate) -> HashMap<Key, String> {
    let Ok(Some(record)) = read_spot_day_record(day) else {
        return HashMap::new();
    };
    let names: HashMap<(u64, u8), String> = read_symbol_map(&day.to_string())
        .map(|m| m.iter().map(|(name, key)| (*key, name.clone())).collect())
        .unwrap_or_default();
    record
        .instruments()
        .into_iter()
        .filter(|(i, _)| !is_non_ticking_spot(i.security_id, i.segment.as_str()))
        .map(|(i, _)| {
            let segment = i.segment.as_str();
            let name = names
                .get(&(i.security_id, i.segment.binary_code()))
                .cloned()
                .unwrap_or_else(|| format!("{segment} {}", i.security_id));
            ((i.security_id, segment.to_owned()), name)
        })
        .collect()
}

/// Which of the day's last bars are there. Every value in it is a date, a
/// constant or a segment name. A Muhurat evening has no 14:15 bar, so its
/// whole day is read.
fn last_bars_sql(
    day: NaiveDate,
    calendar: &TradingCalendar,
    listened: &HashMap<Key, String>,
) -> String {
    let from = if calendar.is_trading_day(day) {
        LAST_BARS_FROM
    } else {
        "00:00:00"
    };
    let next = day.succ_opt().unwrap_or(day);
    let mut segments: Vec<String> = listened
        .keys()
        .map(|(_, segment)| format!("'{segment}'"))
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    segments.sort_unstable();
    format!(
        "SELECT DISTINCT security_id, segment FROM candles_60m \
         WHERE ts >= '{day}T{from}.000000Z' AND ts < '{next}T00:00:00.000000Z' \
         AND feed = 'dhan' AND segment IN ({}) AND close > 0 LIMIT {MAX_DAILY_UNIVERSE_SIZE}",
        segments.join(",")
    )
}

async fn ask(questdb: &QuestDbConfig, sql: &str) -> Result<HashSet<Key>, String> {
    let url = format!("http://{}:{}/exec", questdb.host, questdb.http_port);
    let answer = tickvault_storage::http_client::shared_probe_client()
        .map_err(|e| e.to_string())?
        .get(&url)
        .timeout(Duration::from_secs(QUERY_TIMEOUT_SECS))
        .query(&[("query", sql)])
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !answer.status().is_success() {
        return Err(format!("status {}", answer.status()));
    }
    parse(&answer.bytes().await.map_err(|e| e.to_string())?)
}

fn parse(body: &[u8]) -> Result<HashSet<Key>, String> {
    #[derive(serde::Deserialize)]
    struct Answer {
        dataset: Vec<(u64, String)>,
    }
    serde_json::from_slice::<Answer>(body)
        .map(|a| a.dataset.into_iter().collect())
        .map_err(|e| e.to_string())
}

fn judge(last: NaiveDate, listened: &HashMap<Key, String>, have: &HashSet<Key>) -> MorningLine {
    let expected: Vec<(&Key, &String)> = listened
        .iter()
        .filter(|((id, segment), _)| !is_non_ticking_spot(*id, segment))
        .collect();
    let mut missing: Vec<&str> = expected
        .iter()
        .filter(|(key, _)| !have.contains(*key))
        .map(|(_, name)| name.as_str())
        .collect();
    missing.sort_unstable();
    let mut out = line(
        TITLE,
        if missing.is_empty() && !expected.is_empty() {
            LineState::Good
        } else {
            LineState::NeedsLook
        },
        format!(
            "{} of {} shares and indices have a saved price from the end of {}.",
            expected.len() - missing.len(),
            expected.len(),
            shown(last)
        ),
    );
    if !missing.is_empty() {
        out.details
            .push(format!("None for: {}", some_names(&missing)));
    }
    out
}

#[cfg(test)]
#[path = "last_prices_tests.rs"]
mod tests;
