//! The daily work behind [`crate::contract_facts`]: read the morning contract
//! file as soon as it is there, publish the table and the profit-row labels,
//! and check the lots after the close. Also the strategy's contract sheet at
//! chain start.
//!
//! Two tasks of their own, never the frame drain, plus one call at chain
//! start:
//!
//! - **Table:** looks for today's file every [`FILE_WAIT_SECS`] until it is
//!   read, then every [`FILE_RECHECK_SECS`] for a rewritten one (one `stat`).
//!   A restart in the middle of the day reads the file on disk at once. The
//!   last earlier file is read beside it, to name expiries the exchange moved.
//! - **Lot check:** at 16:05 IST on trading days, when `[contract_facts]
//!   lot_trade_check` is on (see [`crate::lot_trade_check`]). A process
//!   started later that day runs it at once; running it twice is harmless.
//! - **Sheet:** [`hand_over_contract_sheet`], O(contracts in the universe)
//!   over a table built once from the file.
//!
//! Log only: no page, no alarm, no metric leaves the box.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::Context as _;
use chrono::NaiveDate;
use tickvault_common::config::{ApplicationConfig, QuestDbConfig};
use tickvault_common::trading_calendar::TradingCalendar;
use tickvault_common::types::ExchangeSegment;
use tickvault_trading::brutex_host::InstrumentKey;
use tickvault_trading::brutex_host::contract_sheet::{ContractFacts, ContractLookup};
use tickvault_trading::brutex_host::engine::StrategyEngine;
use tracing::{info, warn};

use crate::contract_facts::{
    ContractFactsDay, MovedExpiry, build_contract_facts, contract_facts_on, moved_expiries,
    publish_contract_facts,
};
use crate::dhan_contract_universe::{ContractRow, contract_artifact_path, read_contract_artifact};
use crate::leg_identity::SharedLegIdentityIndex;
use crate::live_fill::chain::{ChainSetup, ContractSpec};
use crate::lot_trade_check::{LOT_CHECK_FILE, load_suspects, run_lot_trade_check};

/// Between looks for today's file while it is not there.
const FILE_WAIT_SECS: u64 = 30;
/// Between looks for a rewritten file.
const FILE_RECHECK_SECS: u64 = 300;
/// The lot check, seconds of the IST day: 16:05, after the after-close work
/// on candles and before the 16:30 stop.
const LOT_CHECK_SECS_OF_DAY_IST: i64 = 16 * 3_600 + 5 * 60;
/// 09:00 IST: a trading day's file missing after this is said once.
const FILE_LATE_SECS_OF_DAY_IST: i64 = 9 * 3_600;
const SECS_PER_DAY: i64 = 86_400;
/// Sleep this far past midnight before looking at the new day.
const NEXT_DAY_MARGIN_SECS: i64 = 5;
/// Days back searched for the last earlier file (local copies stay 7 days).
const EARLIER_FILE_DAYS: usize = 7;
/// Problems named when the sheet refuses.
const NAMED_PROBLEMS: usize = 10;

/// `(length, modified)`: enough to see a rewritten file.
type FileStamp = (u64, Option<SystemTime>);

/// Today's IST date and the second of the day.
fn ist_now() -> Option<(NaiveDate, i64)> {
    let ns = crate::live_fill::wall_ist_ns();
    let day = tickvault_storage::ltt_correction::ist_day_date(
        crate::trade_safety::ist_day_of_ist_nanos(ns),
    )?;
    Some((day, ns.div_euclid(1_000_000_000).rem_euclid(SECS_PER_DAY)))
}

fn iso(day: NaiveDate) -> String {
    day.format("%Y-%m-%d").to_string()
}

fn suspects_for(today: NaiveDate) -> Vec<crate::lot_trade_check::SuspectLot> {
    load_suspects(Path::new(LOT_CHECK_FILE), today).unwrap_or_else(|e| {
        warn!(error = %e, "contract facts: the last lot check could not be read; no lot is marked");
        Vec::new()
    })
}

/// What one look at the file did.
enum Look {
    Missing,
    Unchanged,
    Read {
        stamp: FileStamp,
        table: Arc<ContractFactsDay>,
        moved: Vec<MovedExpiry>,
    },
    Failed(String),
}

/// The newest file before `today` that reads, taken directly: the shared cache
/// holds one file and must keep today's.
pub(crate) fn earlier_file(today: NaiveDate) -> Option<Vec<ContractRow>> {
    newest_readable(today, |d| {
        std::fs::read(contract_artifact_path(&iso(d))).ok()
    })
}

/// The rows of the newest day before `today` whose bytes parse; a damaged file
/// is passed over for the one before it.
fn newest_readable(
    today: NaiveDate,
    read: impl Fn(NaiveDate) -> Option<Vec<u8>>,
) -> Option<Vec<ContractRow>> {
    std::iter::successors(today.pred_opt(), |d| d.pred_opt())
        .take(EARLIER_FILE_DAYS)
        .find_map(|d| serde_json::from_slice(&read(d)?).ok())
}

/// One look, on a blocking thread. O(1) while the file is unchanged, O(rows)
/// when it is new.
fn look(today: NaiveDate, held: Option<FileStamp>, calendar: &TradingCalendar) -> Look {
    let date = iso(today);
    let stamp = match std::fs::metadata(contract_artifact_path(&date)) {
        Ok(m) => (m.len(), m.modified().ok()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Look::Missing,
        Err(e) => return Look::Failed(e.to_string()),
    };
    if held == Some(stamp) {
        return Look::Unchanged;
    }
    let rows = match read_contract_artifact(&date) {
        Ok(r) => r,
        Err(e) => return Look::Failed(e.to_string()),
    };
    let table = Arc::new(build_contract_facts(
        &rows,
        today,
        calendar,
        &suspects_for(today),
    ));
    // A same-day rewrite was already compared once.
    let moved = if held.is_none() {
        earlier_file(today).map_or_else(Vec::new, |old| moved_expiries(&old, &rows, today))
    } else {
        Vec::new()
    };
    Look::Read {
        stamp,
        table,
        moved,
    }
}

fn report(table: &ContractFactsDay, moved: &[MovedExpiry]) {
    info!(
        day = %table.day,
        contracts = table.contracts(),
        ambiguous = table.ambiguous_ids(),
        without_lot = table.without_lot(),
        unusable_rows = table.unusable,
        "contract facts: today's contracts read"
    );
    for m in moved {
        warn!(
            underlying = m.underlying.as_str(),
            was = %m.was,
            now = m.now.map(|d| d.to_string()).unwrap_or_default().as_str(),
            "contract facts: an expiry still ahead in the last file is gone from today's"
        );
    }
}

/// Whether the labels in place are another day's. Pure.
fn labels_are_stale(held: Option<NaiveDate>, today: NaiveDate) -> bool {
    held.is_some_and(|d| d != today)
}

/// Takes the labels away when they are another day's, judged on the day the
/// labels carry: the contract attach publishes them, so they can be there on a
/// day this task never managed to read the file. O(1).
fn drop_stale_labels(index: &SharedLegIdentityIndex, today: NaiveDate) {
    let named = index.load().as_ref().map(|labels| labels.0);
    if labels_are_stale(named, today) {
        index.store(None);
    }
}

async fn run_table_task(index: SharedLegIdentityIndex, calendar: Arc<TradingCalendar>) {
    let mut held: Option<(NaiveDate, FileStamp)> = None;
    let mut late_said: Option<NaiveDate> = None;
    loop {
        let mut wait = FILE_WAIT_SECS;
        if let Some((today, secs)) = ist_now() {
            // The profit-row reader does not check the labels' day, so
            // yesterday's (Dhan reuses ids) are taken away at the day change;
            // rows read "unresolved" until today's contract attach publishes
            // them (`leg_identity::publish_leg_identities`, the one writer).
            drop_stale_labels(&index, today);
            let stamp = held.filter(|(d, _)| *d == today).map(|(_, s)| s);
            let cal = Arc::clone(&calendar);
            let seen = tokio::task::spawn_blocking(move || look(today, stamp, &cal))
                .await
                .unwrap_or_else(|e| Look::Failed(e.to_string()));
            match seen {
                Look::Read {
                    stamp,
                    table,
                    moved,
                } => {
                    let day = table.day;
                    publish_contract_facts(Arc::clone(&table));
                    report(&table, &moved);
                    held = Some((day, stamp));
                    wait = FILE_RECHECK_SECS;
                }
                Look::Unchanged => wait = FILE_RECHECK_SECS,
                Look::Missing => {
                    if secs >= FILE_LATE_SECS_OF_DAY_IST
                        && calendar.is_session_day(today)
                        && late_said != Some(today)
                    {
                        late_said = Some(today);
                        warn!(
                            day = %today,
                            "contract facts: today's contract file is not there; orders and \
                             records carry no expiry until it is"
                        );
                    }
                }
                Look::Failed(e) => {
                    warn!(
                        error = e.as_str(),
                        "contract facts: today's file could not be read"
                    );
                    wait = FILE_RECHECK_SECS;
                }
            }
        }
        tokio::time::sleep(Duration::from_secs(wait)).await;
    }
}

/// Seconds to sleep from second `now` of the IST day to the lot check; 0 when
/// it is due or past. Pure.
#[must_use]
fn secs_until_lot_check(now: i64) -> u64 {
    u64::try_from(LOT_CHECK_SECS_OF_DAY_IST - now).unwrap_or(0)
}

/// Seconds to sleep from second `now` of the IST day into the next one. Pure.
#[must_use]
fn secs_until_next_day(now: i64) -> u64 {
    u64::try_from(SECS_PER_DAY - now + NEXT_DAY_MARGIN_SECS).unwrap_or(0)
}

async fn run_lot_check_task(questdb: QuestDbConfig, calendar: Arc<TradingCalendar>) {
    loop {
        let started = ist_now();
        if let Some((today, secs)) = started
            && calendar.is_trading_day(today)
        {
            tokio::time::sleep(Duration::from_secs(secs_until_lot_check(secs))).await;
            // Just after a late start the table may still be loading.
            if contract_facts_on(today).is_none() {
                tokio::time::sleep(Duration::from_secs(FILE_WAIT_SECS)).await;
            }
            match contract_facts_on(today) {
                Some(table) => run_lot_trade_check(&questdb, &table).await,
                None => warn!("lot check: today's contract file was never read; not checked"),
            }
        }
        // A run that crossed midnight looks at the new day at once, so that
        // day is never skipped.
        let wait = match (started, ist_now()) {
            (Some((was, _)), Some((now, secs))) if was == now => secs_until_next_day(secs),
            _ => FILE_WAIT_SECS,
        };
        tokio::time::sleep(Duration::from_secs(wait)).await;
    }
}

/// Starts both tasks. Cold, once per process, from `main`.
// TEST-EXEMPT: tokio::spawn wrapper over look and the pure timing functions (tested); its call in main is pinned by tests/contract_facts_wiring_guard.rs.
pub fn spawn(
    index: SharedLegIdentityIndex,
    calendar: &Arc<TradingCalendar>,
    config: &ApplicationConfig,
) {
    crate::contract_facts::register_metrics();
    let _table = tokio::spawn(run_table_task(index, Arc::clone(calendar)));
    if config.contract_facts.lot_trade_check {
        let _lots = tokio::spawn(run_lot_check_task(
            config.questdb.clone(),
            Arc::clone(calendar),
        ));
    }
}

/// Whether the key is an index or a share, which has no contract row.
fn is_spot(key: &InstrumentKey) -> bool {
    matches!(
        ExchangeSegment::from_byte(key.exchange_segment),
        Some(ExchangeSegment::IdxI | ExchangeSegment::NseEquity | ExchangeSegment::BseEquity)
    )
}

/// The rows of every contract in the universe, or every reason they cannot be
/// used: a contract today's file does not list, lists twice, has expired, has
/// no lot for, or sizes differently from the chain's own setup. O(universe).
fn sheet_rows(
    universe: &[InstrumentKey],
    specs: &HashMap<InstrumentKey, ContractSpec>,
    table: &ContractFactsDay,
) -> Result<Vec<ContractFacts>, Vec<String>> {
    let mut rows = Vec::new();
    let mut problems = Vec::new();
    for key in universe.iter().filter(|k| !is_spot(k)) {
        let why = match table.lookup(key.security_id, key.exchange_segment) {
            ContractLookup::Known(f) => {
                if f.expiry < table.day {
                    Some("expired".to_owned())
                } else if f.lot_size == 0 {
                    Some("the file gives no lot".to_owned())
                } else if let Some(spec) = specs.get(key)
                    && spec.lot_size != f.lot_size
                {
                    Some(format!(
                        "the setup says lot {}, the file {}",
                        spec.lot_size, f.lot_size
                    ))
                } else {
                    rows.push(f.clone());
                    None
                }
            }
            ContractLookup::Ambiguous => Some("two live contracts share the id".to_owned()),
            ContractLookup::Unknown | ContractLookup::FactsMissing => {
                Some("not in today's file".to_owned())
            }
        };
        if let Some(why) = why {
            problems.push(format!(
                "{}/{}: {why}",
                key.exchange_segment, key.security_id
            ));
        }
    }
    if problems.is_empty() {
        Ok(rows)
    } else {
        Err(problems)
    }
}

/// Hands the strategy engine its contract sheet, before the chain configures
/// it, and refuses the start when any contract of the setup does not match the
/// day's file (so yesterday's lots can never size today's orders). Reads the
/// file itself, because this runs at boot before the daily table is
/// published; the engine must therefore be selected only after the morning
/// file is written. A universe of indices and shares needs no file. Cold,
/// once per chain start.
///
/// # Errors
/// The file, the calendar or a contract refused, or the engine refused the
/// sheet; the chain must not start.
pub fn hand_over_contract_sheet<E: StrategyEngine>(
    engine: &mut E,
    setup: &ChainSetup,
    config: &ApplicationConfig,
) -> anyhow::Result<()> {
    let rows = if setup.universe.iter().all(is_spot) {
        Vec::new()
    } else {
        let today = tickvault_storage::ltt_correction::ist_day_date(setup.trading_day)
            .context("the setup's trading day is not a date")?;
        let calendar = TradingCalendar::from_app_config(config)?;
        let file = read_contract_artifact(&iso(today)).context("the day's contract file")?;
        let table = build_contract_facts(&file, today, &calendar, &suspects_for(today));
        checked_sheet(setup, &table)?
    };
    engine
        .load_contracts(&rows)
        .map_err(|e| anyhow::anyhow!("the strategy refused its contract sheet: {e}"))
}

fn checked_sheet(
    setup: &ChainSetup,
    table: &ContractFactsDay,
) -> anyhow::Result<Vec<ContractFacts>> {
    sheet_rows(&setup.universe, &setup.contracts, table).map_err(|problems| {
        anyhow::anyhow!(
            "{} contract(s) do not match today's file: {}",
            problems.len(),
            problems
                .iter()
                .take(NAMED_PROBLEMS)
                .cloned()
                .collect::<Vec<_>>()
                .join("; ")
        )
    })
}

#[cfg(test)]
#[path = "contract_facts_boot_tests.rs"]
mod tests;
