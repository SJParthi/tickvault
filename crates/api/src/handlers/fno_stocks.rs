//! F&O stocks price movers — `GET /api/fno-stocks`.
//!
//! Owner, 30 Oct 2026: "yes add the fno stocks page to dashboard dude". The
//! same view as Dhan's Markets > Stocks > Price Movers filtered to "F&O
//! Stocks": every F&O stock with its last price, change and change % against
//! the previous session's close, the day's volume and traded value. Built
//! from OUR captured `ticks`, never from a broker REST call.
//!
//! # Where each number comes from
//!
//! | Field | Source |
//! |---|---|
//! | which stocks | today's F&O underlying list, `data/instrument-cache/dhan-fno-underlyings-<IST date>.json`, rows tagged `FNO_UNDERLYING` on `NSE_EQ`, written by the morning instrument build |
//! | LTP | `ticks.ltp` of the stock's latest `NSE_EQ` row; after the close, the official closing price its last candle ends at (`official_close`) |
//! | previous close | `ticks.close` of that row: on a Quote/Full packet Dhan carries the PREVIOUS session's close there (Ticket #5525125, `docs/dhan-ref/03-live-market-feed-websocket.md` §7.3). NULL on a row without it, and then change is `null` |
//! | change, change % | `ltp − prev_close`, `change / prev_close × 100`, only when both are finite and positive |
//! | volume | `ticks.volume`, the day's cumulative volume |
//! | value (Cr.) | an ESTIMATE, `volume × ticks.avg_price ÷ 1 crore`. The feed stores a rounded average price, so this endpoint labels the result as a turnover estimate. The Stocks page requires actual traded value |
//!
//! The live spot universe is NOT only F&O stocks (config subscribes the Nifty
//! Total Market list), so the F&O list is the filter, not the `NSE_EQ`
//! segment alone. A stock on the list that is not subscribed simply has no
//! row; the response reports how many of the list carry a price.
//!
//! # Honesty rules
//!
//! - Outside the trading session (`[09:00, 15:45)` IST on a trading day) the
//!   answer is `status = "closed"` with the day's stored session prices (owner
//!   2026-11-03). Before the day's 09:15 there are none: no query, no rows.
//! - Inside it, only rows from the last [`FNO_STOCKS_WINDOW_SECS`] are read,
//!   and the answer is `live` only when the newest row is at most
//!   [`FNO_STOCKS_LIVE_MAX_AGE_SECS`] old; otherwise `stale`, which the page
//!   shows as a warning, never as live.
//! - A failed query is `unreachable` (no answer) or `query_failed` (QuestDB
//!   answered with an error or a malformed body), never an empty "no movers".
//!
//! # Identity (I-P1-11)
//!
//! Every stock is keyed on `(security_id, exchange segment code)`. A row of a
//! different segment with the same id (for example an `IDX_I` index) is
//! dropped even if QuestDB returns it.
//!
//! # Complexity
//!
//! Cold path, never per tick. Per refresh: one bounded QuestDB query
//! (`LATEST ON ts PARTITION BY security_id, segment` over at most
//! [`FNO_STOCKS_WINDOW_SECS`] of `ticks`, ids in an `IN` list; after the close
//! a second one over `candles_1m`), then
//! O(F&O stocks) to parse and O(k log k) to sort the k priced rows (k ≤ about
//! 220). The F&O list file is read and parsed once per IST date (O(list
//! rows)) and kept; the 2 s response cache and the shared public rate limiter
//! bound how often the query runs. After the close the read covers the whole
//! session, so once the day has settled its answer is kept for 60 s and one
//! reader at a time runs the query ([`SettledSlot`], 2026-12-24).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use axum::extract::State;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use tickvault_common::constants::{
    EXCHANGE_SEGMENT_NSE_EQ, IST_UTC_OFFSET_NANOS, MARKET_OPEN_IST_NANOS,
};
use tickvault_common::segment::{segment_code_to_str, segment_str_to_code};

pub use super::official_close::CLOSING_QUERY_TIMEOUT;
use crate::response_cache::cached_json_response;
use crate::state::SharedAppState;

/// Folder the morning instrument build writes the day's artifacts into,
/// relative to the process working directory (the app and this API run in
/// one process). Pinned against the writer by a test in the app crate.
pub const FNO_UNDERLYING_ARTIFACT_DIR: &str = "data/instrument-cache";

/// File name prefix of the day's F&O underlying list; the full name is
/// `<prefix><YYYY-MM-DD>.json`. Pinned against the writer by a test in the
/// app crate.
pub const FNO_UNDERLYING_ARTIFACT_PREFIX: &str = "dhan-fno-underlyings-";

/// The `index_name` tag the writer puts on F&O stock rows (the same file also
/// carries NSE index rows, which are not F&O stocks).
pub const FNO_UNDERLYING_TAG: &str = "FNO_UNDERLYING";

/// Per-request timeout for the movers query (cold path).
const FNO_STOCKS_QUERY_TIMEOUT_SECS: u64 = 3;

/// How far back the query reads `ticks`. F&O stocks trade every few seconds
/// in session, so 15 minutes keeps the scan small and still finds each one.
pub const FNO_STOCKS_WINDOW_SECS: i64 = 900;

/// Upper bound on a reported window (one day), the wire's own limit.
pub(super) const FNO_STOCKS_MAX_WINDOW_SECS: i64 = 86_400;

/// The newest row may be at most this old for the answer to read `live`.
pub const FNO_STOCKS_LIVE_MAX_AGE_SECS: i64 = 60;

/// How far an exchange trade time may run ahead of this box's clock and still
/// count. The query keeps only each stock's newest row, so a tighter bound
/// would drop a stock whose newest trade is stamped a second ahead instead of
/// falling back to an older row. Same value as the spot price store's
/// `FUTURE_TRADE_TIME_SKEW_SECS`; a row further ahead is a wrong clock and is
/// still refused.
pub(super) const FNO_STOCKS_FUTURE_SKEW_SECS: i64 = 5;

/// Upper bound on rows the query may return. The F&O list is about 220
/// stocks; the bound only stops a malformed list from asking for more.
pub(super) const FNO_STOCKS_MAX_ROWS: usize = 1_000;
const FNO_STOCKS_QUERY_ROWS: usize = FNO_STOCKS_MAX_ROWS + 1;
const FNO_ARTIFACT_MAX_BYTES: usize = 256 * 1024;

/// One crore, for the value column.
const RUPEES_PER_CRORE: f64 = 10_000_000.0;

/// What the page shows under the value column.
const VALUE_BASIS: &str = "Value (Cr.) is an estimate: day volume x average traded price / 1 crore";

/// The `feed` whose rows the page reads (the one live market-data feed).
pub(super) const FNO_STOCKS_FEED: &str = "dhan";

/// One F&O stock on the page.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct FnoStockRow {
    pub security_id: u64,
    /// Always `"NSE_EQ"`.
    pub segment: &'static str,
    /// Trading symbol from the F&O list (for example `RELIANCE`).
    pub name: String,
    pub ltp: f64,
    /// Previous session's close; `None` when the row carried none.
    pub prev_close: Option<f64>,
    /// `ltp − prev_close`; `None` without a usable previous close.
    pub change: Option<f64>,
    /// `change / prev_close × 100`; `None` without a usable previous close.
    pub change_pct: Option<f64>,
    /// Day's cumulative volume; `None` when NULL.
    pub volume: Option<u64>,
    /// Turnover estimate in crore; `None` without volume or average price.
    pub value_cr: Option<f64>,
    /// Exchange time of the row, `HH:MM:SS` IST.
    pub last_trade_ist: String,
}

/// The full `GET /api/fno-stocks` answer.
#[derive(Debug, Serialize)]
pub struct FnoStocksResponse {
    /// `live`, `stale`, `closed`, `no_fno_list`, `no_data`, `unreachable`
    /// or `query_failed`. Only `live` may be shown as live.
    pub status: &'static str,
    /// Trading session open right now (weekend and holiday aware).
    pub market_open: bool,
    /// UTC epoch seconds of the original observation, before the query.
    /// Retained in cached bodies so callers can age `data_age_secs` correctly.
    pub observed_at_epoch_secs: i64,
    /// Time of the newest row, `HH:MM:SS` IST; `None` without rows.
    pub as_of_ist: Option<String>,
    /// Seconds between the newest row and the original observation; `None` without rows.
    pub data_age_secs: Option<i64>,
    /// F&O stocks on today's list (0 when the list is missing).
    pub fno_stocks_total: usize,
    /// F&O stocks with a price in the window.
    pub stocks_priced: usize,
    /// How far back the query reads, in seconds.
    pub window_secs: i64,
    /// How the value column is computed, and which shares show no change
    /// because they changed overnight. At most 256 bytes (the wire's limit).
    pub value_basis: std::borrow::Cow<'static, str>,
    /// Priced stocks, change % descending (no change last).
    pub stocks: Vec<FnoStockRow>,
}

impl FnoStocksResponse {
    pub(super) fn empty(
        status: &'static str,
        market_open: bool,
        fno_stocks_total: usize,
        observed_at_epoch_secs: i64,
    ) -> Self {
        Self {
            status,
            market_open,
            observed_at_epoch_secs,
            as_of_ist: None,
            data_age_secs: None,
            fno_stocks_total,
            stocks_priced: 0,
            window_secs: FNO_STOCKS_WINDOW_SECS,
            value_basis: VALUE_BASIS.into(),
            stocks: Vec::new(),
        }
    }
}

/// Appends `value` in base-10 ASCII into `out` without allocating or producing
/// a `#[must_use]` `fmt::Result`.
fn push_u64_decimal(out: &mut String, mut value: u64) {
    let mut buf = [0u8; 20];
    let mut pos = buf.len();
    loop {
        pos -= 1;
        buf[pos] = b'0' + (value % 10) as u8;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    for &byte in &buf[pos..] {
        out.push(char::from(byte));
    }
}

/// Formats ascending security IDs as comma-separated ASCII digits into a single
/// pre-sized `String` (zero intermediate per-ID `String` / `Vec<String>` allocations).
fn format_ids_csv(ids: &[u64]) -> String {
    let mut csv = String::with_capacity(ids.len().saturating_mul(8));
    for (idx, &id) in ids.iter().enumerate() {
        if idx > 0 {
            csv.push(',');
        }
        push_u64_decimal(&mut csv, id);
    }
    csv
}

/// Today's F&O stocks, keyed on the composite `(security_id, segment code)`.
///
/// Precomputes `sorted_ids` and `sorted_ids_csv` once at load time so cache
/// misses never re-sort or re-format ~220 IDs on every query.
#[derive(Debug, Default)]
pub struct FnoUnderlyings {
    pub(super) names: HashMap<(u64, u8), String>,
    sorted_ids: Vec<u64>,
    sorted_ids_csv: String,
}

impl FnoUnderlyings {
    /// Builds an [`FnoUnderlyings`] table and precomputes `sorted_ids` and
    /// `sorted_ids_csv` once.
    pub(super) fn from_names(names: HashMap<(u64, u8), String>) -> Self {
        let mut sorted_ids: Vec<u64> = names.keys().map(|(id, _)| *id).collect();
        sorted_ids.sort_unstable();
        sorted_ids.dedup();
        let sorted_ids_csv = format_ids_csv(&sorted_ids);
        Self {
            names,
            sorted_ids,
            sorted_ids_csv,
        }
    }

    /// Number of F&O stocks on the list.
    #[must_use]
    pub fn len(&self) -> usize {
        self.names.len()
    }

    /// True when the list holds no stock.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.names.is_empty()
    }

    /// The symbol of the stock with this composite key, if it is on the list.
    #[must_use]
    pub fn name_of(&self, security_id: u64, segment_code: u8) -> Option<&str> {
        self.names
            .get(&(security_id, segment_code))
            .map(String::as_str)
    }

    /// Precomputed security ids on the list, ascending (all `NSE_EQ`). O(1).
    pub(super) fn sorted_ids(&self) -> &[u64] {
        &self.sorted_ids
    }

    /// Precomputed comma-separated ascending security ids for SQL `IN (...)`. O(1).
    pub(super) fn sorted_ids_csv(&self) -> &str {
        &self.sorted_ids_csv
    }
}

#[derive(Deserialize)]
struct ArtifactEnvelope {
    count: usize,
    mappings: Vec<ArtifactEntry>,
}

#[derive(Deserialize)]
struct ArtifactEntry {
    index_name: String,
    symbol: String,
    security_id: u64,
    exchange_segment: u8,
}

/// Path of the day's F&O underlying list inside `dir`.
#[must_use]
pub fn fno_underlying_artifact_path(dir: &Path, date_ist: &str) -> PathBuf {
    dir.join(format!("{FNO_UNDERLYING_ARTIFACT_PREFIX}{date_ist}.json"))
}

/// Parses the F&O underlying list: rows tagged [`FNO_UNDERLYING_TAG`] on
/// `NSE_EQ` only. `None` when the bytes are not the writer's envelope.
#[must_use]
pub fn parse_fno_underlyings(bytes: &[u8]) -> Option<FnoUnderlyings> {
    if bytes.len() > FNO_ARTIFACT_MAX_BYTES {
        return None;
    }
    let envelope: ArtifactEnvelope = serde_json::from_slice(bytes).ok()?;
    if envelope.count != envelope.mappings.len() {
        return None;
    }
    let mut names = HashMap::with_capacity(envelope.mappings.len());
    for entry in envelope.mappings {
        if entry.index_name == FNO_UNDERLYING_TAG
            && entry.exchange_segment == EXCHANGE_SEGMENT_NSE_EQ
            && entry.security_id != 0
        {
            match names.entry((entry.security_id, entry.exchange_segment)) {
                std::collections::hash_map::Entry::Vacant(slot) => {
                    slot.insert(entry.symbol);
                }
                std::collections::hash_map::Entry::Occupied(slot)
                    if slot.get() != &entry.symbol =>
                {
                    return None;
                }
                std::collections::hash_map::Entry::Occupied(_) => (),
            }
        }
    }
    // NSE dummy symbols such as 011NSETEST also appear in the Dhan derivatives
    // master. Validate all identities before excluding these from Stocks.
    // See NSE circular CMTR67144, Annexure 1.
    names.retain(|_, symbol| {
        !symbol.strip_suffix("NSETEST").is_some_and(|number| {
            number.len() == 3 && number.bytes().all(|byte| byte.is_ascii_digit())
        })
    });
    Some(FnoUnderlyings::from_names(names))
}

/// One cached file: its path, length, modification time and parsed value.
type CachedFile<T> = (PathBuf, u64, SystemTime, Arc<T>);

/// The two most recently read versions of a daily file, keyed by path (the
/// path carries the IST date). Two slots so a chosen-minute read of another
/// day does not evict today's list (plan PR MV review: one slot re-read and
/// re-parsed today's file after every `as_of` request). O(1): two compares.
pub(super) struct FileCache<T> {
    slots: Mutex<[Option<CachedFile<T>>; 2]>,
}

impl<T> FileCache<T> {
    pub(super) const fn new() -> Self {
        Self {
            slots: Mutex::new([None, None]),
        }
    }

    /// The cached value for exactly this file version, moved to the front.
    pub(super) fn get(&self, path: &Path, len: u64, modified: SystemTime) -> Option<Arc<T>> {
        let mut slots = self
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let at = slots.iter().position(|slot| {
            slot.as_ref()
                .is_some_and(|(p, l, m, _)| p == path && *l == len && *m == modified)
        })?;
        slots.swap(0, at);
        slots[0].as_ref().map(|(_, _, _, value)| Arc::clone(value))
    }

    /// Stores a freshly read version at the front: it replaces an older
    /// version of the same path, else the least recently used slot.
    pub(super) fn put(&self, path: &Path, len: u64, modified: SystemTime, value: Arc<T>) {
        let mut slots = self
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let at = slots
            .iter()
            .position(|slot| slot.as_ref().is_some_and(|(p, _, _, _)| p == path))
            .unwrap_or(1);
        slots[at] = Some((path.to_path_buf(), len, modified, value));
        slots.swap(0, at);
    }
}

static FNO_LIST_CACHE: FileCache<FnoUnderlyings> = FileCache::new();

/// Loads the day's list, re-reading after path, length or modification time
/// changes. Missing or invalid replacement files never reuse a cached list. `None` when the file is missing,
/// unreadable, malformed or empty.
pub(super) fn load_fno_underlyings(path: &Path) -> Option<Arc<FnoUnderlyings>> {
    let mut file = super::debug::open_regular_nofollow(path).ok()?;
    let metadata = file.metadata().ok()?;
    if metadata.len() > FNO_ARTIFACT_MAX_BYTES as u64 {
        return None;
    }
    let modified = metadata.modified().ok()?;
    if let Some(list) = FNO_LIST_CACHE.get(path, metadata.len(), modified) {
        return Some(list);
    }
    let bytes = super::debug::read_regular_file_capped(&mut file, FNO_ARTIFACT_MAX_BYTES).ok()?;
    let list = parse_fno_underlyings(&bytes)?;
    if list.is_empty() {
        return None;
    }
    let list = Arc::new(list);
    FNO_LIST_CACHE.put(path, metadata.len(), modified, Arc::clone(&list));
    Some(list)
}

/// Timeout for the after-close read, which covers the whole session that just
/// ended instead of the last 15 minutes. Measured 2026-11-03 on the live box:
/// 743 NSE_EQ stocks over 09:15–15:40 answered inside the portal's 4 s round
/// trip. Stays under the helper's 12 s capture bound.
pub(super) const FNO_STOCKS_CLOSED_QUERY_TIMEOUT_SECS: u64 = 8;

/// The session whose final stored prices the movers show while the market is
/// closed: `[date 09:15, min(now, date 15:40)]` IST. Owner, 2026-11-03: the
/// page must always show the data the server holds, never a blank table after
/// the close. `None` before the date's 09:15 (nothing traded yet that day).
/// A weekend or holiday yields a window with no rows, which reads `closed`.
/// Once a Muhurat session of the date has started, the window reaches its end.
#[must_use]
pub(super) fn closed_session_window(
    now_ist: chrono::NaiveDateTime,
) -> Option<(chrono::NaiveDateTime, chrono::NaiveDateTime)> {
    closed_window_on(
        now_ist,
        tickvault_common::market_hours::installed_muhurat_session_secs(now_ist.date()),
    )
}

/// [`closed_session_window`] with the date's Muhurat session (`start`, `end`
/// in seconds of the IST day) given. Pure, O(1).
fn closed_window_on(
    now_ist: chrono::NaiveDateTime,
    muhurat: Option<(u32, u32)>,
) -> Option<(chrono::NaiveDateTime, chrono::NaiveDateTime)> {
    let midnight = now_ist.date().and_time(chrono::NaiveTime::MIN);
    let open = midnight + chrono::Duration::nanoseconds(MARKET_OPEN_IST_NANOS);
    let at = |secs: u32| midnight + chrono::Duration::seconds(i64::from(secs));
    if let Some((start, end)) = muhurat.map(|(start, end)| (at(start), at(end)))
        && now_ist > start
    {
        return Some((open.min(start), now_ist.min(end)));
    }
    // Cash-market base close (15:40 IST); F&O-eligible stocks extend through
    // MARKET_CLOSE_IST_NANOS (15:45 IST) via `stock_movers::cash_auction_window`.
    let close = midnight + chrono::Duration::minutes(15 * 60 + 40);
    (now_ist > open).then_some((open, now_ist.min(close)))
}

/// Start of the query window: `now − window`, never before IST midnight.
#[must_use]
pub(super) fn window_start(now_ist: chrono::NaiveDateTime) -> chrono::NaiveDateTime {
    let midnight = now_ist.date().and_time(chrono::NaiveTime::MIN);
    let start = now_ist - chrono::Duration::seconds(FNO_STOCKS_WINDOW_SECS);
    start.max(midnight)
}

/// The movers SQL from a precomputed CSV of ascending security IDs.
/// Every interpolated value is a number or a constant; no caller text reaches it.
#[must_use]
fn build_fno_stocks_sql_csv(
    ids_csv: &str,
    window_start_ist: chrono::NaiveDateTime,
    window_end_ist: chrono::NaiveDateTime,
    row_limit: usize,
) -> String {
    build_equity_stocks_sql_csv(ids_csv, window_start_ist, window_end_ist, row_limit, None)
}

/// Price Movers can permit a wider interval for this date's F&O
/// IDs. The outer time predicate still prunes partitions before LATEST ON.
pub(super) fn build_equity_stocks_sql(
    ids: &[u64],
    start: chrono::NaiveDateTime,
    end: chrono::NaiveDateTime,
    row_limit: usize,
    auction: Option<(&[u64], chrono::NaiveDateTime, chrono::NaiveDateTime)>,
) -> String {
    let ids_csv = format_ids_csv(ids);
    let eligible_csv = auction
        .filter(|(eligible, _, _)| !eligible.is_empty())
        .map(|(eligible, lower, upper)| (format_ids_csv(eligible), lower, upper));
    let auction_csv = eligible_csv
        .as_ref()
        .map(|(csv, lower, upper)| (csv.as_str(), *lower, *upper));
    build_equity_stocks_sql_csv(&ids_csv, start, end, row_limit, auction_csv)
}

fn build_equity_stocks_sql_csv(
    ids_csv: &str,
    start: chrono::NaiveDateTime,
    end: chrono::NaiveDateTime,
    row_limit: usize,
    auction: Option<(&str, chrono::NaiveDateTime, chrono::NaiveDateTime)>,
) -> String {
    let stamp = |t: chrono::NaiveDateTime| t.format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string();
    let (lower, upper, extra) = match auction {
        Some((eligible_csv, lower, upper)) if !eligible_csv.is_empty() => (
            lower,
            upper,
            format!(
                " AND ((ts >= '{}' AND ts <= '{}') OR security_id IN ({eligible_csv}))",
                stamp(start),
                stamp(end),
            ),
        ),
        _ => (start, end, String::new()),
    };
    format!(
        "SELECT security_id, segment, ltp, close, volume, avg_price, ts, open, high, low FROM ticks \
         WHERE segment = '{}' AND feed = '{FNO_STOCKS_FEED}' AND ts >= '{}' AND ts <= '{}' \
         AND security_id IN ({ids_csv}){extra} \
         LATEST ON ts PARTITION BY security_id, segment LIMIT {row_limit}",
        segment_code_to_str(EXCHANGE_SEGMENT_NSE_EQ),
        stamp(lower),
        stamp(upper),
    )
}

/// One parsed `ticks` row.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct TickRow {
    pub(super) security_id: u64,
    pub(super) segment_code: u8,
    pub(super) ltp: f64,
    pub(super) close: Option<f64>,
    pub(super) session_open: Option<f64>,
    pub(super) session_high: Option<f64>,
    pub(super) session_low: Option<f64>,
    pub(super) volume: Option<u64>,
    pub(super) avg_price: Option<f64>,
    pub(super) ts: chrono::NaiveDateTime,
}

/// Parses one row in [`build_fno_stocks_sql`] column order. `None` for a row
/// missing a mandatory field.
fn parse_tick_row(row: &[serde_json::Value]) -> Option<TickRow> {
    let ts = parse_stored_ts(row.get(6)?)?;
    Some(TickRow {
        security_id: row.first()?.as_u64()?,
        segment_code: segment_str_to_code(row.get(1)?.as_str()?)?,
        ltp: row.get(2)?.as_f64()?,
        close: row.get(3).and_then(serde_json::Value::as_f64),
        session_open: row.get(7).and_then(serde_json::Value::as_f64),
        session_high: row.get(8).and_then(serde_json::Value::as_f64),
        session_low: row.get(9).and_then(serde_json::Value::as_f64),
        volume: row.get(4).and_then(serde_json::Value::as_u64),
        avg_price: row.get(5).and_then(serde_json::Value::as_f64),
        ts,
    })
}

/// A stored `ts` as naive IST. O(text length).
pub(super) fn parse_stored_ts(value: &serde_json::Value) -> Option<chrono::NaiveDateTime> {
    let ts_text = value.as_str()?;
    // QuestDB serializes its stored timestamp on the UTC axis. Tickvault already
    // stores IST wall time on that axis, so do not add the IST offset again.
    // Keep fractions for the window comparison, including older zone-less rows.
    chrono::DateTime::parse_from_rfc3339(ts_text)
        .map(|stamp| stamp.naive_utc())
        .or_else(|_| chrono::NaiveDateTime::parse_from_str(ts_text, "%Y-%m-%dT%H:%M:%S%.f"))
        .ok()
}

/// Why the query gave no rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum QueryFailure {
    /// No answer (refused, timed out).
    Unreachable,
    /// An answer that was an error or not a dataset.
    Refused,
}

/// Runs the movers query. Malformed rows are skipped (counted by the caller
/// as unpriced), a malformed body is a failure.
pub(super) async fn query_fno_rows(
    client: &reqwest::Client,
    base_url: &str,
    sql: &str,
    timeout: Duration,
    max_rows: usize,
    body_limit: usize,
) -> Result<Vec<TickRow>, QueryFailure> {
    query_rows(
        client,
        base_url,
        sql,
        timeout,
        max_rows,
        body_limit,
        parse_tick_row,
    )
    .await
}

/// Turns one row of a QuestDB answer into a `T`; `None` skips the row.
type RowParser<T> = fn(&[serde_json::Value]) -> Option<T>;

/// [`query_fno_rows`] for any row shape: one bounded query, one bounded body.
pub(super) async fn query_rows<T: Send + 'static>(
    client: &reqwest::Client,
    base_url: &str,
    sql: &str,
    timeout: Duration,
    max_rows: usize,
    body_limit: usize,
    parse_row: RowParser<T>,
) -> Result<Vec<T>, QueryFailure> {
    let mut resp = client
        .get(format!("{base_url}/exec"))
        .timeout(timeout)
        .query(&[("query", sql)])
        .send()
        .await
        .map_err(|_| QueryFailure::Unreachable)?;
    if !resp.status().is_success() {
        return Err(QueryFailure::Refused);
    }
    if resp.content_length().is_some_and(|n| n > body_limit as u64) {
        return Err(QueryFailure::Refused);
    }
    let initial_cap = resp
        .content_length()
        .map_or(4_096, |n| usize::try_from(n).unwrap_or(body_limit))
        .min(body_limit);
    let mut bytes = Vec::with_capacity(initial_cap);
    while let Some(chunk) = resp.chunk().await.map_err(|_| QueryFailure::Refused)? {
        if chunk.len() > body_limit.saturating_sub(bytes.len()) {
            return Err(QueryFailure::Refused);
        }
        bytes.extend_from_slice(&chunk);
    }
    // Parsing up to two lists' worth of JSON is CPU work: it runs on the
    // blocking pool, never on a runtime worker (plan PR MV review).
    crate::response_cache::run_blocking_bounded(move || {
        parse_query_body(&bytes, max_rows, parse_row)
    })
    .await
    .ok_or(QueryFailure::Refused)?
}

/// Parses a QuestDB `/exec` body into rows. Malformed rows are skipped, a
/// malformed body or more than `max_rows` rows is a failure. O(bytes).
fn parse_query_body<T>(
    bytes: &[u8],
    max_rows: usize,
    parse_row: RowParser<T>,
) -> Result<Vec<T>, QueryFailure> {
    let body: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|_| QueryFailure::Refused)?;
    let dataset = body
        .get("dataset")
        .and_then(serde_json::Value::as_array)
        .ok_or(QueryFailure::Refused)?;
    if dataset.len() > max_rows {
        return Err(QueryFailure::Refused);
    }
    Ok(dataset
        .iter()
        .filter_map(|row| parse_row(row.as_array()?))
        .collect())
}

/// Change and change % against the previous close, only when both prices are
/// finite and positive.
#[must_use]
fn change_against(ltp: f64, prev_close: Option<f64>) -> (Option<f64>, Option<f64>) {
    match prev_close {
        Some(prev) if prev.is_finite() && prev > 0.0 && ltp.is_finite() && ltp > 0.0 => {
            let change = ltp - prev;
            let pct = change / prev * 100.0;
            (
                change.is_finite().then_some(change),
                pct.is_finite().then_some(pct),
            )
        }
        _ => (None, None),
    }
}

/// Turnover estimate in crore.
#[must_use]
fn value_crore(volume: Option<u64>, avg_price: Option<f64>) -> Option<f64> {
    let volume = volume?;
    let avg = avg_price.filter(|p| p.is_finite() && *p > 0.0)?;
    // A day volume fits in f64 exactly up to 2^53 shares; the column is an
    // estimate in any case.
    let value = volume as f64 * avg / RUPEES_PER_CRORE;
    value.is_finite().then_some(value)
}

/// Builds the page rows from the query rows: drops rows not on the list
/// (another segment with the same id included), sorts by change % descending.
pub(super) fn build_rows(list: &FnoUnderlyings, rows: Vec<TickRow>) -> Vec<FnoStockRow> {
    let mut out: Vec<FnoStockRow> = rows
        .into_iter()
        .filter_map(|r| {
            let name = list.name_of(r.security_id, r.segment_code)?;
            if !r.ltp.is_finite() || r.ltp <= 0.0 {
                return None;
            }
            let (change, change_pct) = change_against(r.ltp, r.close);
            Some(FnoStockRow {
                security_id: r.security_id,
                segment: segment_code_to_str(r.segment_code),
                name: name.to_string(),
                ltp: r.ltp,
                prev_close: r.close.filter(|p| p.is_finite() && *p > 0.0),
                change,
                change_pct,
                volume: r.volume,
                value_cr: value_crore(r.volume, r.avg_price),
                last_trade_ist: r.ts.format("%H:%M:%S").to_string(),
            })
        })
        .collect();
    // O(k log k), k ≤ the list size.
    // Security id breaks a name tie, so the order never depends on the
    // database's row order (plan PR MV: the universe's union query and the
    // per-list query return rows in different orders).
    out.sort_by(|a, b| {
        match (a.change_pct, b.change_pct) {
            (Some(x), Some(y)) => y.total_cmp(&x).then_with(|| a.name.cmp(&b.name)),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => a.name.cmp(&b.name),
        }
        .then_with(|| a.security_id.cmp(&b.security_id))
    });
    out
}

/// Everything the computation needs from outside, so tests can drive it.
pub(super) struct FnoStocksInputs<'a> {
    pub(super) client: &'a reqwest::Client,
    pub(super) base_url: &'a str,
    pub(super) artifact_dir: &'a Path,
    pub(super) market_open: bool,
    pub(super) now_ist: chrono::NaiveDateTime,
    /// A chosen past IST minute to read instead of now (owner 2026-11-03:
    /// pick any stored date and time). `None` reads now. When set, the
    /// answer is a stored-session read: `closed`, `market_open` false, the
    /// window `[that day 09:15, min(at, that day 15:40)]`.
    pub(super) read_at_ist: Option<chrono::NaiveDateTime>,
    pub(super) timeout: Duration,
}

/// For a live closed-market read during post-MCX closeout (`00:00:00..07:29:59`
/// IST), anchors the read to the ending session day (`prev_day 23:59:59`) so
/// closed-session windows, F&O lists, ban lists, and official closes stay
/// visible across midnight (`00:00..00:35 D+1`, including Dec 31 -> Jan 1).
/// Never shifts explicit historical `read_at_ist` queries or times >= `07:30`.
#[must_use]
pub fn closed_read_anchor(now_ist: chrono::NaiveDateTime) -> chrono::NaiveDateTime {
    use chrono::Timelike;
    let sod = now_ist.num_seconds_from_midnight();
    if sod < tickvault_common::session_window::ARCHIVE_ROLLOVER_SECS_IST
        && let Some(prev) = now_ist.date().pred_opt()
        && let Some(end_of_prev) = prev.and_hms_opt(23, 59, 59)
    {
        return end_of_prev;
    }
    now_ist
}

/// Computes the answer with an explicit `nse_equities_enabled` flag (production
/// passes [`tickvault_common::market_hours::nse_equities_subscription_enabled`]).
/// Never panics; every failure is a status.
async fn compute_fno_stocks_with_subscription(
    inputs: FnoStocksInputs<'_>,
    nse_equities_enabled: bool,
) -> FnoStocksResponse {
    if !nse_equities_enabled && inputs.read_at_ist.is_none() {
        return compute_for_list_with_subscription(inputs, None, false).await;
    }
    let open = inputs.market_open && inputs.read_at_ist.is_none();
    let effective_at = inputs
        .read_at_ist
        .map(|a| a.min(inputs.now_ist))
        .unwrap_or_else(|| {
            if open {
                inputs.now_ist
            } else {
                closed_read_anchor(inputs.now_ist)
            }
        });
    let date = effective_at.format("%Y-%m-%d").to_string();
    let path = fno_underlying_artifact_path(inputs.artifact_dir, &date);
    // File reads and JSON parsing are blocking work: run on the blocking pool,
    // never on a shared Tokio runtime worker (matches `stock_movers.rs`).
    let list = crate::response_cache::run_blocking_bounded(move || load_fno_underlyings(&path))
        .await
        .flatten();
    compute_for_list_with_subscription(inputs, list, nse_equities_enabled).await
}

/// Test-visible wrapper retaining the original 2-argument signature for
/// `official_close` unit tests.
#[cfg(test)]
pub(super) async fn compute_for_list(
    inputs: FnoStocksInputs<'_>,
    list: Option<Arc<FnoUnderlyings>>,
) -> FnoStocksResponse {
    compute_for_list_with_subscription(
        inputs,
        list,
        tickvault_common::market_hours::nse_equities_subscription_enabled(),
    )
    .await
}

/// Shared price engine: callers supply a canonical eligible-name set.
/// Market hours, query, prices, turnover and sorting retain one implementation.
///
/// Under Quote 73 (`!nse_equities_enabled`), `ticks` holds zero `NSE_EQ` rows;
/// live/today reads short-circuit here with zero QuestDB queries instead of
/// running full-day `LATEST ON` scans over the entire `ticks` partition.
async fn compute_for_list_with_subscription(
    inputs: FnoStocksInputs<'_>,
    list: Option<Arc<FnoUnderlyings>>,
    nse_equities_enabled: bool,
) -> FnoStocksResponse {
    let observed_at_epoch_secs = inputs.now_ist.and_utc().timestamp()
        - chrono::Duration::nanoseconds(IST_UTC_OFFSET_NANOS).num_seconds();
    let total = list.as_ref().map_or(0, |l| l.len());
    // A chosen minute is always a stored-session read, never live.
    let read_at = inputs.read_at_ist.map(|at| at.min(inputs.now_ist));
    let open = inputs.market_open && read_at.is_none();
    let at = read_at.unwrap_or_else(|| {
        if open {
            inputs.now_ist
        } else {
            closed_read_anchor(inputs.now_ist)
        }
    });
    // Closed: read the session that just ended (owner 2026-11-03). Before the
    // day's 09:15 there is nothing to show, so the answer stays empty `closed`.
    let closed_window = if open {
        None
    } else {
        match closed_session_window(at) {
            Some(window) => Some(window),
            None => {
                return FnoStocksResponse::empty("closed", false, total, observed_at_epoch_secs);
            }
        }
    };
    if !nse_equities_enabled && read_at.is_none() {
        let status = if open { "no_data" } else { "closed" };
        return FnoStocksResponse::empty(status, open, total, observed_at_epoch_secs);
    }
    let Some(list) = list else {
        let status = if open { "no_fno_list" } else { "closed" };
        return FnoStocksResponse::empty(status, open, 0, observed_at_epoch_secs);
    };
    let (start, end) = closed_window.unwrap_or((
        window_start(inputs.now_ist),
        inputs.now_ist + chrono::Duration::seconds(FNO_STOCKS_FUTURE_SKEW_SECS),
    ));
    let (start, end) =
        super::stock_movers::cash_auction_window(at, start, end, !open).unwrap_or((start, end));
    let sql = build_fno_stocks_sql_csv(list.sorted_ids_csv(), start, end, FNO_STOCKS_QUERY_ROWS);
    let timeout = if open {
        inputs.timeout
    } else {
        inputs
            .timeout
            .max(Duration::from_secs(FNO_STOCKS_CLOSED_QUERY_TIMEOUT_SECS))
    };
    let mut rows = match query_fno_rows(
        inputs.client,
        inputs.base_url,
        &sql,
        timeout,
        FNO_STOCKS_MAX_ROWS,
        tickvault_common::operator_movers_wire::MAX_SOURCE_BYTES,
    )
    .await
    {
        Ok(rows) => rows,
        Err(QueryFailure::Unreachable) => {
            return FnoStocksResponse::empty("unreachable", open, total, observed_at_epoch_secs);
        }
        Err(QueryFailure::Refused) => {
            return FnoStocksResponse::empty("query_failed", open, total, observed_at_epoch_secs);
        }
    };
    if !open {
        super::official_close::apply(inputs.client, inputs.base_url, at, &mut rows).await;
    }
    // A split shows no fall against a close nobody rescaled.
    let day = at.format("%Y-%m-%d").to_string();
    let rescaled = super::overnight_view::not_comparable(inputs.artifact_dir, &day).await;
    super::overnight_view::drop_previous_closes(&mut rows, &rescaled);
    let value_basis = super::overnight_view::note(VALUE_BASIS, &rescaled, &list);
    // A malformed price or out-of-window timestamp cannot make older accepted
    // prices look live. Use the same accepted rows for both age and rendering.
    let rows: Vec<_> = rows
        .into_iter()
        .filter(|r| r.ltp.is_finite() && r.ltp > 0.0 && r.ts >= start && r.ts <= end)
        .collect();
    let newest = rows
        .iter()
        .filter(|r| list.name_of(r.security_id, r.segment_code).is_some())
        .map(|r| r.ts)
        .max();
    let stocks = build_rows(&list, rows);
    let Some(newest) = newest.filter(|_| !stocks.is_empty()) else {
        let status = if open { "no_data" } else { "closed" };
        return FnoStocksResponse::empty(status, open, total, observed_at_epoch_secs);
    };
    // A newest row inside the forward skew reads as age 0, never negative.
    // Freshness on both Stocks routes follows their whole-second wire timestamps.
    // For live closed reads past midnight, measure age against real wall-clock
    // `now_ist` rather than the `23:59:59` session anchor so age keeps advancing.
    let age_at = read_at.unwrap_or(inputs.now_ist);
    let age = (age_at.and_utc().timestamp() - newest.and_utc().timestamp()).max(0);
    let window_secs = if open {
        (at - start)
            .num_seconds()
            .clamp(FNO_STOCKS_WINDOW_SECS, FNO_STOCKS_MAX_WINDOW_SECS)
    } else {
        (end - start)
            .num_seconds()
            .clamp(1, FNO_STOCKS_MAX_WINDOW_SECS)
    };
    FnoStocksResponse {
        status: if !open {
            "closed"
        } else if age <= FNO_STOCKS_LIVE_MAX_AGE_SECS {
            "live"
        } else {
            "stale"
        },
        market_open: open,
        observed_at_epoch_secs,
        as_of_ist: Some(newest.format("%H:%M:%S").to_string()),
        data_age_secs: Some(age),
        fno_stocks_total: total,
        stocks_priced: stocks.len(),
        window_secs,
        value_basis,
        stocks,
    }
}

/// Continuous trading of cash stocks ends here (15:30 IST): after it come only
/// the closing auction's prints.
const CASH_CONTINUOUS_CLOSE_SECS_OF_DAY_IST: u32 =
    tickvault_common::constants::CAS_WINDOW_OPEN_SECS_OF_DAY_IST;

/// The second half of the page's status line, where the status alone would
/// mislead. Cash stocks do not trade between the opening auction and 09:15,
/// nor from 15:30 until the closing auction matches, so an old newest price is
/// normal then. After the close the page shows the official closing price
/// (owner, 2026-12-25), or the last stored trade of a stock whose official
/// price did not reach us. O(1).
fn why(status: &str, now_ist: chrono::NaiveDateTime, muhurat: Option<(u32, u32)>) -> &'static str {
    use chrono::Timelike;
    let secs = now_ist.num_seconds_from_midnight();
    let open_secs = u32::try_from(MARKET_OPEN_IST_NANOS / 1_000_000_000).unwrap_or(0);
    let trading = (open_secs..CASH_CONTINUOUS_CLOSE_SECS_OF_DAY_IST).contains(&secs)
        || muhurat.is_some_and(|(start, end)| (start..end).contains(&secs));
    match status {
        "stale" if trading => "the newest price is old; the feed may be stalled",
        "stale" => "no trades right now (auction); these are the last traded prices",
        "closed" => {
            "each price is the official closing price where we have it, else the last trade we stored"
        }
        _ => "",
    }
}

/// The page's answer: the price movers as before, plus today's ban list.
#[derive(Serialize)]
struct FnoStocksPage {
    #[serde(flatten)]
    prices: FnoStocksResponse,
    /// The rest of the status line, from [`why`]; empty when there is none.
    why: &'static str,
    /// `null` only when its read did not finish.
    fno_ban: Option<super::fno_ban::FnoBanView>,
}

/// Bounded wait time (seconds) to acquire [`SharedAppState::fno_stocks_settled`]
/// before returning a cached fallback or `503 Service Unavailable`, preventing
/// unbounded FIFO waiter queues under slow QuestDB.
const FNO_STOCKS_LOCK_TIMEOUT_SECS: u64 = FNO_STOCKS_QUERY_TIMEOUT_SECS;

/// The answer of a settled closed day (or a Quote 73 NSE-equities-paused empty
/// answer), kept for [`stock_movers::SETTLED_REUSE_TTL`], behind the lock that
/// lets one reader at a time run the query. A reuse carries the observation
/// time of its own request, as a fresh read of the same rows would.
///
/// [`stock_movers::SETTLED_REUSE_TTL`]: super::stock_movers::SETTLED_REUSE_TTL
pub(crate) type SettledSlot = tokio::sync::Mutex<Option<SettledPage>>;

/// Distinguishes a settled closed-session cache entry from a Quote 73
/// NSE-equities-paused entry so flipping `subscribe_nse_equities` never serves
/// a stale mode's cached page.
#[derive(Debug, Clone, PartialEq, Eq)]
enum CachedPageKey {
    Settled(super::stock_movers::ClosedReadKey),
    NseEquitiesPaused {
        date_ist: chrono::NaiveDate,
        market_open: bool,
    },
}

/// One kept answer: when it was read, which day and window it answers, and
/// the page.
pub(crate) struct SettledPage {
    stored: std::time::Instant,
    key: CachedPageKey,
    page: FnoStocksPage,
}

impl SettledPage {
    /// The kept page as read at `now_epoch`: the same rows, older by the time
    /// gone since. O(rows) to serialize.
    fn body_at(&mut self, now_epoch: i64) -> Result<String, serde_json::Error> {
        let prices = &mut self.page.prices;
        let gone = now_epoch.saturating_sub(prices.observed_at_epoch_secs);
        prices.observed_at_epoch_secs = now_epoch;
        prices.data_age_secs = prices
            .data_age_secs
            .map(|age| age.saturating_add(gone).max(0));
        serde_json::to_string(&self.page)
    }
}

/// The key of a closed read whose window ended long enough ago that reading it
/// again gives the same rows; `None` for every other read. O(1).
fn settled_key(
    clock: super::stock_movers::LiveClock,
) -> Option<super::stock_movers::ClosedReadKey> {
    let settled_from = |end: i64| end.saturating_add(super::stock_movers::SETTLED_AFTER_SECS);
    super::stock_movers::closed_read_key(clock)
        .filter(|key| clock.now_ist.and_utc().timestamp() >= settled_from(key.window_end_ist_secs))
}

/// The body for this clock and whether the day's kept answer gave it. The
/// caller holds the slot's lock. When `nse_equities_enabled` is `true`, an
/// answer with no prices is never kept; when `false` (Quote 73), the paused
/// empty answer is cached for `SETTLED_REUSE_TTL` with zero QuestDB queries.
async fn body_at_with_subscription(
    held: &mut Option<SettledPage>,
    state: &SharedAppState,
    clock: super::stock_movers::LiveClock,
    dir: &Path,
    nse_equities_enabled: bool,
) -> Result<(String, bool), serde_json::Error> {
    let effective_at = if clock.market_open {
        clock.now_ist
    } else {
        closed_read_anchor(clock.now_ist)
    };
    let date = effective_at.date();
    let key = if nse_equities_enabled {
        settled_key(clock).map(CachedPageKey::Settled)
    } else {
        Some(CachedPageKey::NseEquitiesPaused {
            date_ist: date,
            market_open: clock.market_open,
        })
    };
    if let Some(kept) = held.as_mut()
        && key.as_ref() == Some(&kept.key)
        && kept.stored.elapsed() < super::stock_movers::SETTLED_REUSE_TTL
    {
        return Ok((kept.body_at(clock.now_epoch)?, true));
    }
    let cfg = state.questdb_config();
    let base_url = format!("http://{}:{}", cfg.host, cfg.http_port);
    let prices = compute_fno_stocks_with_subscription(
        FnoStocksInputs {
            client: state.questdb_http_client(),
            base_url: &base_url,
            artifact_dir: dir,
            market_open: clock.market_open,
            now_ist: clock.now_ist,
            read_at_ist: None,
            timeout: Duration::from_secs(FNO_STOCKS_QUERY_TIMEOUT_SECS),
        },
        nse_equities_enabled,
    )
    .await;
    let ban_dir = dir.to_path_buf();
    let fno_ban = crate::response_cache::run_blocking_bounded(move || {
        super::fno_ban::load_ban_view(&ban_dir, date)
    })
    .await;
    let priced = !prices.stocks.is_empty();
    let muhurat = tickvault_common::market_hours::installed_muhurat_session_secs(date);
    let why = if !nse_equities_enabled {
        if prices.status == "closed" {
            "NSE cash equity subscription paused"
        } else {
            " — NSE cash equity subscription paused"
        }
    } else if prices.status == "closed" && !priced {
        "no stored price to show for today"
    } else {
        why(prices.status, effective_at, muhurat)
    };
    let page = FnoStocksPage {
        prices,
        why,
        fno_ban,
    };
    let body = serde_json::to_string(&page)?;
    let cacheable = priced || !nse_equities_enabled;
    *held = key.filter(|_| cacheable).map(|key| SettledPage {
        stored: std::time::Instant::now(),
        key,
        page,
    });
    Ok((body, false))
}

async fn serve_fno_stocks_with_subscription(
    state: &SharedAppState,
    clock: super::stock_movers::LiveClock,
    dir: &Path,
    nse_equities_enabled: bool,
) -> Response {
    if let Some(body) = state.fno_stocks_cache().get() {
        crate::api_metrics::inc_cache_hit(crate::api_metrics::CacheHitEndpoint::FnoStocks);
        return cached_json_response(body, "hit");
    }
    let Ok(mut held) = tokio::time::timeout(
        Duration::from_secs(FNO_STOCKS_LOCK_TIMEOUT_SECS),
        state.fno_stocks_settled().lock(),
    )
    .await
    else {
        if let Some(body) = state.fno_stocks_cache().get() {
            crate::api_metrics::inc_cache_hit(crate::api_metrics::CacheHitEndpoint::FnoStocks);
            return cached_json_response(body, "hit");
        }
        return crate::response_cache::single_flight_busy_response();
    };
    // The request that held the lock may just have answered this one too.
    if let Some(body) = state.fno_stocks_cache().get() {
        crate::api_metrics::inc_cache_hit(crate::api_metrics::CacheHitEndpoint::FnoStocks);
        return cached_json_response(body, "hit");
    }
    match body_at_with_subscription(&mut held, state, clock, dir, nse_equities_enabled).await {
        Ok((body, true)) => {
            state.fno_stocks_cache().put(body.clone());
            crate::api_metrics::inc_cache_hit(crate::api_metrics::CacheHitEndpoint::FnoStocks);
            cached_json_response(body, "hit")
        }
        Ok((body, false)) => {
            state.fno_stocks_cache().put(body.clone());
            cached_json_response(body, "miss")
        }
        Err(_) => (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "F&O stocks unavailable",
        )
            .into_response(),
    }
}

async fn serve_fno_stocks_at(
    state: &SharedAppState,
    clock: super::stock_movers::LiveClock,
    dir: &Path,
) -> Response {
    serve_fno_stocks_with_subscription(
        state,
        clock,
        dir,
        tickvault_common::market_hours::nse_equities_subscription_enabled(),
    )
    .await
}

/// `GET /api/fno-stocks` — the F&O stocks price movers. Bearer-gated and on
/// the shared public rate limiter (both in `build_router_with_auth`); the
/// body is cached for 2 s (`SharedAppState::fno_stocks_cache`), so a cache
/// hit runs no query and reads no file. On a miss one request reads and the
/// others wait for its answer (bounded by [`FNO_STOCKS_LOCK_TIMEOUT_SECS`]);
/// after the close or under Quote 73 see [`SettledSlot`]. Every answer is 200
/// with a status (or 503 if the single-flight lock times out); see the module docs.
// TEST-EXEMPT: covered by #[tokio::test] test_get_fno_stocks_cache_hit_skips_the_query (the pub-fn-test-guard greps #[test] files only, not #[tokio::test]).
pub async fn get_fno_stocks(State(state): State<SharedAppState>) -> Response {
    let clock = super::stock_movers::LiveClock::now();
    let dir = Path::new(FNO_UNDERLYING_ARTIFACT_DIR);
    serve_fno_stocks_at(&state, clock, dir).await
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    fn build_fno_stocks_sql(
        ids: &[u64],
        window_start_ist: chrono::NaiveDateTime,
        window_end_ist: chrono::NaiveDateTime,
        row_limit: usize,
    ) -> String {
        build_equity_stocks_sql(ids, window_start_ist, window_end_ist, row_limit, None)
    }

    async fn compute_fno_stocks(inputs: FnoStocksInputs<'_>) -> FnoStocksResponse {
        compute_fno_stocks_with_subscription(inputs, true).await
    }

    async fn body_at(
        held: &mut Option<SettledPage>,
        state: &SharedAppState,
        clock: crate::handlers::stock_movers::LiveClock,
        dir: &Path,
    ) -> Result<(String, bool), serde_json::Error> {
        body_at_with_subscription(held, state, clock, dir, true).await
    }

    fn at(text: &str) -> chrono::NaiveDateTime {
        chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S").expect("valid time")
    }

    const NOW: &str = "2026-10-30 11:15:30";

    /// A temp folder holding today's list: RELIANCE (2885), INFY (1594), and
    /// id 27 on NSE_EQ (whose id an IDX_I index also uses), plus an index row
    /// that must not count.
    fn list_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tv-fno-stocks-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let body = r#"{"count":5,"mappings":[
            {"index_name":"FNO_UNDERLYING","symbol":"RELIANCE","isin":"INE002A01018","security_id":2885,"exchange_segment":1},
            {"index_name":"FNO_UNDERLYING","symbol":"INFY","isin":"INE009A01021","security_id":1594,"exchange_segment":1},
            {"index_name":"FNO_UNDERLYING","symbol":"TWENTYSEVEN","isin":"X","security_id":27,"exchange_segment":1},
            {"index_name":"NSE_INDEX","symbol":"NIFTY 50","isin":"","security_id":13,"exchange_segment":0},
            {"index_name":"FNO_UNDERLYING","symbol":"BADSEG","isin":"","security_id":99,"exchange_segment":0}
        ]}"#;
        std::fs::write(fno_underlying_artifact_path(&dir, "2026-10-30"), body).expect("write");
        dir
    }

    async fn mock(status_line: &'static str, body: String) -> String {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept");
            let mut buf = vec![0u8; 16 * 1024];
            let _ = tokio::io::AsyncReadExt::read(&mut stream, &mut buf).await;
            let resp = format!(
                "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            let _ = stream.shutdown().await;
        });
        format!("http://127.0.0.1:{}", addr.port())
    }

    /// A listener that accepts and never answers.
    async fn black_hole() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                held.push(stream);
            }
        });
        format!("http://127.0.0.1:{}", addr.port())
    }

    async fn run(base_url: &str, dir: &Path, market_open: bool) -> FnoStocksResponse {
        let client = reqwest::Client::new();
        compute_fno_stocks(FnoStocksInputs {
            client: &client,
            base_url,
            artifact_dir: dir,
            market_open,
            now_ist: at(NOW),
            read_at_ist: None,
            timeout: Duration::from_millis(300),
        })
        .await
    }

    fn dataset(rows: &[&str]) -> String {
        format!(r#"{{"dataset":[{}]}}"#, rows.join(","))
    }

    const RELIANCE: &str =
        r#"[2885,"NSE_EQ",1450.5,1400.0,1200000,1430.25,"2026-10-30T11:15:20.123456Z"]"#;
    const INFY: &str =
        r#"[1594,"NSE_EQ",1500.0,1550.0,800000,1510.0,"2026-10-30T11:15:25.000000Z"]"#;

    // ---- SQL ----

    #[test]
    fn test_build_fno_stocks_sql_is_bounded_keyed_and_constant() {
        let sql = build_fno_stocks_sql(
            &[1594, 2885],
            window_start(at(NOW)),
            at(NOW) + chrono::Duration::seconds(FNO_STOCKS_FUTURE_SKEW_SECS),
            FNO_STOCKS_QUERY_ROWS,
        );
        assert!(
            sql.contains("FROM ticks WHERE segment = 'NSE_EQ' AND feed = 'dhan'"),
            "{sql}"
        );
        assert!(
            sql.contains("AND ts >= '2026-10-30T11:00:30.000000Z'"),
            "{sql}"
        );
        assert!(sql.contains("AND security_id IN (1594,2885)"), "{sql}");
        assert!(
            sql.contains("LATEST ON ts PARTITION BY security_id, segment"),
            "{sql}"
        );
        assert!(
            sql.ends_with(&format!("LIMIT {FNO_STOCKS_QUERY_ROWS}")),
            "{sql}"
        );
    }

    #[test]
    fn test_window_start_never_before_ist_midnight() {
        assert_eq!(
            window_start(at("2026-10-30 00:05:00")),
            at("2026-10-30 00:00:00")
        );
        assert_eq!(
            window_start(at("2026-10-30 09:30:00")),
            at("2026-10-30 09:15:00")
        );
    }

    // ---- arithmetic ----

    #[test]
    fn test_change_against_needs_a_finite_positive_prev_close() {
        let (c, p) = change_against(110.0, Some(100.0));
        assert!((c.expect("change") - 10.0).abs() < 1e-9);
        assert!((p.expect("pct") - 10.0).abs() < 1e-9);
        for bad in [
            None,
            Some(0.0),
            Some(-5.0),
            Some(f64::NAN),
            Some(f64::INFINITY),
        ] {
            assert_eq!(change_against(110.0, bad), (None, None), "{bad:?}");
        }
        assert_eq!(change_against(f64::NAN, Some(100.0)), (None, None));
    }

    #[test]
    fn test_value_crore_is_volume_times_average_price() {
        let v = value_crore(Some(1_000_000), Some(1500.0)).expect("value");
        assert!((v - 150.0).abs() < 1e-9);
        assert_eq!(value_crore(None, Some(1500.0)), None);
        assert_eq!(value_crore(Some(10), None), None);
        assert_eq!(value_crore(Some(10), Some(f64::NAN)), None);
        assert_eq!(value_crore(Some(10), Some(0.0)), None);
    }

    // ---- the list ----

    #[test]
    fn test_parse_fno_underlyings_keeps_only_tagged_nse_eq_rows() {
        let dir = list_dir("parse");
        let bytes = std::fs::read(fno_underlying_artifact_path(&dir, "2026-10-30")).expect("read");
        let list = parse_fno_underlyings(&bytes).expect("parses");
        assert_eq!(list.len(), 3);
        assert_eq!(
            list.name_of(2885, EXCHANGE_SEGMENT_NSE_EQ),
            Some("RELIANCE")
        );
        assert_eq!(list.name_of(13, 0), None, "index rows are not F&O stocks");
        assert_eq!(list.name_of(99, 0), None, "a non-NSE_EQ row is refused");
        assert_eq!(
            list.name_of(27, 0),
            None,
            "composite key: id 27 on IDX_I is not on the list"
        );
        assert!(parse_fno_underlyings(b"not json").is_none());
        assert!(parse_fno_underlyings(br#"{"mappings":7}"#).is_none());
    }

    #[test]
    fn test_fno_underlying_artifact_path_is_dir_prefix_date_json() {
        assert_eq!(
            fno_underlying_artifact_path(Path::new(FNO_UNDERLYING_ARTIFACT_DIR), "2026-10-30"),
            PathBuf::from("data/instrument-cache/dhan-fno-underlyings-2026-10-30.json")
        );
    }

    #[test]
    fn test_name_of_needs_the_full_composite_key() {
        let list = parse_fno_underlyings(
            br#"{"count":1,"mappings":[{"index_name":"FNO_UNDERLYING","symbol":"ABC","isin":"","security_id":5,"exchange_segment":1}]}"#,
        )
        .expect("parses");
        assert_eq!(list.name_of(5, EXCHANGE_SEGMENT_NSE_EQ), Some("ABC"));
        assert_eq!(list.name_of(5, 2), None, "same id, other segment");
        assert_eq!(list.name_of(6, EXCHANGE_SEGMENT_NSE_EQ), None);
        assert!(!list.is_empty());
    }

    // ---- the handler computation ----

    #[tokio::test]
    async fn test_closed_market_shows_the_ended_sessions_stored_prices() {
        // Owner 2026-11-03: after the close the page shows the stored prices.
        let dir = list_dir("closed");
        let url = mock("200 OK", dataset(&[RELIANCE, INFY])).await;
        let r = run(&url, &dir, false).await;
        assert_eq!(r.status, "closed");
        assert!(!r.market_open);
        assert_eq!(r.stocks.len(), 2);
        assert_eq!(r.stocks_priced, 2);
        assert_eq!(r.fno_stocks_total, 3);
        assert_eq!(r.as_of_ist.as_deref(), Some("11:15:25"));
        // 09:15 to NOW (11:15:30): the whole session so far, not 15 minutes.
        assert_eq!(r.window_secs, 2 * 3600 + 30);
    }

    #[tokio::test]
    async fn test_closed_market_with_no_rows_reads_closed_not_no_data() {
        let dir = list_dir("closed-empty");
        let url = mock("200 OK", dataset(&[])).await;
        let r = run(&url, &dir, false).await;
        assert_eq!(r.status, "closed");
        assert!(r.stocks.is_empty());
        assert!(!r.market_open);
    }

    #[tokio::test]
    async fn test_closed_market_failure_stays_a_failure_and_never_reads_open() {
        let dir = list_dir("closed-fail");
        let r = run("http://127.0.0.1:1", &dir, false).await;
        assert_eq!(r.status, "unreachable");
        assert!(!r.market_open);
        assert!(r.stocks.is_empty());
    }

    #[test]
    fn test_closed_session_window_bounds() {
        assert_eq!(closed_session_window(at("2026-10-30 09:15:00")), None);
        assert_eq!(closed_session_window(at("2026-10-30 08:00:00")), None);
        assert_eq!(
            closed_session_window(at("2026-10-30 11:15:30")),
            Some((at("2026-10-30 09:15:00"), at("2026-10-30 11:15:30")))
        );
        assert_eq!(
            closed_session_window(at("2026-10-30 18:40:00")),
            Some((at("2026-10-30 09:15:00"), at("2026-10-30 15:40:00")))
        );
    }

    /// Regression (2026-12-24): after an evening Muhurat session the read
    /// looked at 09:15 to 15:40, where nothing had traded, and went blank.
    #[test]
    fn test_regression_closed_window_reaches_an_evening_muhurat_session() {
        let evening = Some((18 * 3_600, 19 * 3_600 + 15 * 60));
        let on = |time: &str, session| closed_window_on(at(&format!("2027-10-29 {time}")), session);
        let window = |a: &str, b: &str| {
            Some((
                at(&format!("2027-10-29 {a}")),
                at(&format!("2027-10-29 {b}")),
            ))
        };
        assert_eq!(on("20:00:00", evening), window("09:15:00", "19:15:00"));
        // A chosen minute inside it, and one before it starts.
        assert_eq!(on("18:30:00", evening), window("09:15:00", "18:30:00"));
        assert_eq!(on("17:59:00", evening), window("09:15:00", "15:40:00"));
        assert_eq!(on("20:00:00", None), window("09:15:00", "15:40:00"));
        // The closing-auction stretch of an ordinary day leaves it alone.
        let (start, end) = on("20:00:00", evening).expect("window");
        let at_eight = at("2027-10-29 20:00:00");
        assert_eq!(
            super::super::stock_movers::cash_auction_window(at_eight, start, end, true),
            None
        );
        // A session that starts before 09:15 is read from its own start.
        let early = Some((8 * 3_600, 10 * 3_600));
        assert_eq!(on("09:00:00", early), window("08:00:00", "09:00:00"));
    }

    #[test]
    fn test_both_sql_windows_bound_the_rows_before_latest_on() {
        let end = at("2026-10-30 15:40:00");
        let closed = build_fno_stocks_sql(
            &[1594],
            at("2026-10-30 09:15:00"),
            end,
            FNO_STOCKS_QUERY_ROWS,
        );
        assert!(
            closed.contains(
                "ts >= '2026-10-30T09:15:00.000000Z' AND ts <= '2026-10-30T15:40:00.000000Z'"
            ),
            "{closed}"
        );
        let live = build_fno_stocks_sql(
            &[1594],
            at("2026-10-30 09:15:00"),
            at(NOW) + chrono::Duration::seconds(FNO_STOCKS_FUTURE_SKEW_SECS),
            FNO_STOCKS_QUERY_ROWS,
        );
        let (predicates, _) = live
            .split_once("LATEST ON")
            .expect("latest row per security");
        assert!(
            predicates.contains("ts <= '2026-10-30T11:15:35.000000Z'"),
            "{live}"
        );
    }

    #[tokio::test]
    async fn test_missing_list_is_no_fno_list() {
        let dir = std::env::temp_dir().join("tv-fno-stocks-missing-list-dir");
        let r = run("http://127.0.0.1:1", &dir, true).await;
        assert_eq!(r.status, "no_fno_list");
        assert_eq!(r.fno_stocks_total, 0);
    }

    #[tokio::test]
    async fn test_empty_result_is_no_data_not_live() {
        let dir = list_dir("empty");
        let url = mock("200 OK", dataset(&[])).await;
        let r = run(&url, &dir, true).await;
        assert_eq!(r.status, "no_data");
        assert!(r.stocks.is_empty());
        assert_eq!(r.as_of_ist, None);
    }

    #[tokio::test]
    async fn test_one_row_is_live_with_change_and_value() {
        let dir = list_dir("one");
        let url = mock("200 OK", dataset(&[RELIANCE])).await;
        let r = run(&url, &dir, true).await;
        assert_eq!(r.status, "live");
        assert_eq!(r.stocks_priced, 1);
        assert_eq!(r.as_of_ist.as_deref(), Some("11:15:20"));
        assert_eq!(r.data_age_secs, Some(10));
        assert_eq!(
            r.observed_at_epoch_secs,
            chrono::DateTime::parse_from_rfc3339("2026-10-30T05:45:30Z")
                .unwrap()
                .timestamp(),
            "age must retain its original pre-query UTC clock, with the IST offset removed"
        );
        let s = &r.stocks[0];
        assert_eq!((s.name.as_str(), s.segment), ("RELIANCE", "NSE_EQ"));
        assert!((s.change.expect("change") - 50.5).abs() < 1e-9);
        assert!((s.change_pct.expect("pct") - 3.607_142_857).abs() < 1e-6);
        assert!((s.value_cr.expect("value") - 171.63).abs() < 1e-9);
        assert_eq!(s.volume, Some(1_200_000));
    }

    #[tokio::test]
    async fn test_rows_sort_by_change_pct_with_no_change_last() {
        let dir = list_dir("sort");
        let no_prev = r#"[27,"NSE_EQ",10.0,null,5,10.0,"2026-10-30T11:15:00.000000Z"]"#;
        let url = mock("200 OK", dataset(&[INFY, no_prev, RELIANCE])).await;
        let r = run(&url, &dir, true).await;
        let names: Vec<&str> = r.stocks.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["RELIANCE", "INFY", "TWENTYSEVEN"]);
        assert_eq!(
            r.stocks[2].change_pct, None,
            "missing prev close gives no change"
        );
        assert_eq!(r.stocks[2].prev_close, None);
        assert_eq!(
            r.as_of_ist.as_deref(),
            Some("11:15:25"),
            "newest row is the time"
        );
    }

    #[tokio::test]
    async fn test_zero_and_nan_prev_close_give_no_change() {
        let dir = list_dir("zero");
        let zero = r#"[2885,"NSE_EQ",1450.5,0.0,1,1450.0,"2026-10-30T11:15:20.000000Z"]"#;
        let url = mock("200 OK", dataset(&[zero])).await;
        let r = run(&url, &dir, true).await;
        assert_eq!(r.stocks[0].change, None);
        assert_eq!(r.stocks[0].prev_close, None);
        // JSON has no NaN: QuestDB writes a NaN double as null.
        let nan = r#"[2885,"NSE_EQ",1450.5,null,1,1450.0,"2026-10-30T11:15:20.000000Z"]"#;
        let url = mock("200 OK", dataset(&[nan])).await;
        let r = run(&url, &dir, true).await;
        assert_eq!(r.stocks[0].change_pct, None);
    }

    #[tokio::test]
    async fn test_same_security_id_in_two_segments_keeps_only_nse_eq() {
        let dir = list_dir("collide");
        let index = r#"[27,"IDX_I",21500.0,21400.0,null,null,"2026-10-30T11:15:29.000000Z"]"#;
        let stock = r#"[27,"NSE_EQ",412.25,400.0,9000,411.0,"2026-10-30T11:15:10.000000Z"]"#;
        let url = mock("200 OK", dataset(&[index, stock])).await;
        let r = run(&url, &dir, true).await;
        assert_eq!(r.stocks.len(), 1);
        assert_eq!(r.stocks[0].segment, "NSE_EQ");
        assert!((r.stocks[0].ltp - 412.25).abs() < 1e-9);
        assert_eq!(
            r.as_of_ist.as_deref(),
            Some("11:15:10"),
            "the index row sets no time"
        );
    }

    #[tokio::test]
    async fn test_regression_newest_row_slightly_ahead_of_the_clock_is_kept() {
        // NOW is 11:15:30. The newest trade is stamped 3 s ahead: the stock
        // stays on the page with age 0. One 10 s ahead is a wrong clock and is
        // refused, so only the other stock remains.
        let dir = list_dir("ahead");
        let ahead = r#"[2885,"NSE_EQ",1450.5,1400.0,1,1450.0,"2026-10-30T11:15:33.000000Z"]"#;
        let url = mock("200 OK", dataset(&[ahead])).await;
        let r = run(&url, &dir, true).await;
        assert_eq!(r.status, "live");
        assert_eq!(r.stocks_priced, 1);
        assert_eq!(r.data_age_secs, Some(0));
        assert_eq!(r.as_of_ist.as_deref(), Some("11:15:33"));

        let far = r#"[2885,"NSE_EQ",1450.5,1400.0,1,1450.0,"2026-10-30T11:15:40.000000Z"]"#;
        let url = mock("200 OK", dataset(&[far, INFY])).await;
        let r = run(&url, &dir, true).await;
        let names: Vec<&str> = r.stocks.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["INFY"]);
        assert_eq!(r.data_age_secs, Some(5));
    }

    #[test]
    fn test_stock_timestamp_preserves_questdb_fractions_and_checks_the_entire_field() {
        let parse = |text: &str| {
            let row = serde_json::json!([1594, "NSE_EQ", 100.0, 95.0, 1, 100.0, text]);
            parse_tick_row(row.as_array().unwrap()).map(|r| r.ts)
        };
        let whole = at("2026-10-30 11:15:00");
        let fractional = whole + chrono::Duration::microseconds(125_001);
        for text in [
            "2026-10-30T11:15:00.125001Z",
            "2026-10-30T16:45:00.125001+05:30",
            "2026-10-30T11:15:00.125001",
        ] {
            assert_eq!(parse(text), Some(fractional), "{text}");
        }
        assert_eq!(parse("2026-10-30T11:15:00Z"), Some(whole));
        assert_eq!(parse("2026-10-30T11:15:00"), Some(whole));
        for text in [
            "2026-10-30T11:15:00garbage",
            "2026-10-30T11:15:00Zignored",
            "2026-10-30T11:15:00+25:00",
        ] {
            assert_eq!(parse(text), None, "{text}");
        }
    }

    #[tokio::test]
    async fn test_fractional_window_accepts_in_range_tick_and_rejects_tick_past_end() {
        let dir = list_dir("subsecond-window");
        let now = at(NOW) + chrono::Duration::milliseconds(400);
        let within = r#"[1594,"NSE_EQ",120.0,100.0,7,120.0,"2026-10-30T11:00:30.400001Z"]"#;
        let outside = r#"[2885,"NSE_EQ",150.0,100.0,9,150.0,"2026-10-30T11:15:35.400001Z"]"#;
        let url = mock("200 OK", dataset(&[within, outside])).await;
        let result = compute_fno_stocks(FnoStocksInputs {
            client: &reqwest::Client::new(),
            base_url: &url,
            artifact_dir: &dir,
            market_open: true,
            now_ist: now,
            read_at_ist: None,
            timeout: Duration::from_secs(2),
        })
        .await;
        let ids: Vec<_> = result.stocks.iter().map(|s| s.security_id).collect();
        assert_eq!(ids, [1594]);
        assert_eq!(result.data_age_secs, Some(900));
        assert_eq!(result.as_of_ist.as_deref(), Some("11:00:30"));
        assert_eq!(result.status, "stale");
    }

    #[tokio::test]
    async fn test_old_newest_row_is_stale_not_live() {
        let dir = list_dir("stale");
        let old = r#"[2885,"NSE_EQ",1450.5,1400.0,1,1450.0,"2026-10-30T11:10:00.000000Z"]"#;
        let url = mock("200 OK", dataset(&[old])).await;
        let r = run(&url, &dir, true).await;
        assert_eq!(r.status, "stale");
        assert_eq!(r.data_age_secs, Some(330));
    }

    #[tokio::test]
    async fn test_questdb_timeout_is_unreachable() {
        let dir = list_dir("timeout");
        let url = black_hole().await;
        let r = run(&url, &dir, true).await;
        assert_eq!(r.status, "unreachable");
        assert!(r.stocks.is_empty());
    }

    #[tokio::test]
    async fn test_questdb_error_answer_is_query_failed() {
        let dir = list_dir("refused");
        let url = mock(
            "400 Bad Request",
            r#"{"error":"table does not exist"}"#.to_string(),
        )
        .await;
        assert_eq!(run(&url, &dir, true).await.status, "query_failed");
        let url = mock("200 OK", r#"{"nope":1}"#.to_string()).await;
        assert_eq!(run(&url, &dir, true).await.status, "query_failed");
    }

    // ---- the status line ----

    /// Regression (2026-12-24): the page blamed the feed every afternoon while
    /// stocks were only waiting for the closing auction to match.
    #[test]
    fn test_regression_why_blames_the_feed_only_while_stocks_trade() {
        let stale = |time: &str, session| why("stale", at(&format!("2026-12-24 {time}")), session);
        for time in ["09:15:00", "12:00:00", "15:29:59"] {
            assert!(stale(time, None).contains("feed may be stalled"), "{time}");
        }
        for time in ["09:14:59", "15:30:00", "15:34:00", "15:44:59"] {
            let text = stale(time, None);
            assert!(text.contains("no trades right now"), "{time}: {text}");
            assert!(!text.contains("feed"), "{time}: {text}");
        }
        let evening = Some((18 * 3_600, 19 * 3_600));
        assert!(stale("18:30:00", evening).contains("feed may be stalled"));
        let closed = why("closed", at("2026-12-24 18:00:00"), None);
        assert!(closed.contains("the official closing price where we have it"));
        assert!(closed.contains("else the last trade we stored"));
        assert_eq!(why("live", at("2026-12-24 12:00:00"), None), "");
    }

    // ---- the settled day ----

    /// A database that answers every query with `body`, and its query count.
    async fn counting(body: String) -> (u16, Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let count = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&count);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = vec![0_u8; 16_384];
                let _ = stream.read(&mut buf).await;
                seen.fetch_add(1, Ordering::SeqCst);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        (port, count)
    }

    fn clock(text: &str, market_open: bool) -> crate::handlers::stock_movers::LiveClock {
        let now_ist = at(text);
        crate::handlers::stock_movers::LiveClock {
            market_open,
            now_ist,
            now_epoch: now_ist.and_utc().timestamp() - 19_800,
        }
    }

    async fn poll(
        held: &mut Option<SettledPage>,
        state: &SharedAppState,
        dir: &Path,
        time: &str,
        market_open: bool,
    ) -> (String, bool) {
        body_at(held, state, clock(time, market_open), dir)
            .await
            .expect("body")
    }

    /// Regression (2026-12-24): with the dashboard open after the close, each
    /// 5 s poll read the whole day's ticks again.
    #[tokio::test]
    async fn test_regression_body_at_reads_a_settled_day_once() {
        use std::sync::atomic::Ordering;
        let dir = list_dir("settled");
        let (port, count) = counting(dataset(&[RELIANCE])).await;
        let state = mock_state(port);
        let mut held = None;
        let (first, kept) = poll(&mut held, &state, &dir, "2026-10-30 16:00:00", false).await;
        assert!(!kept && first.contains("RELIANCE"), "{first}");
        let (second, kept) = poll(&mut held, &state, &dir, "2026-10-30 16:00:05", false).await;
        assert!(kept, "the second poll must not query");
        // Exactly what a fresh read of the same rows would say, 5 s later.
        let json = |body: &str| serde_json::from_str::<serde_json::Value>(body).expect("json");
        let (mut expected, second) = (json(&first), json(&second));
        for field in ["observed_at_epoch_secs", "data_age_secs"] {
            let was = expected[field].as_i64().expect("a number");
            expected[field] = (was + 5).into();
        }
        assert_eq!(second, expected);
        // One read of `ticks`, one of `candles_1m` for the closing prices.
        assert_eq!(count.load(Ordering::SeqCst), 2);
        // In session, and before the day has settled, every read is fresh.
        for (time, open) in [
            ("2026-10-30 11:15:30", true),
            ("2026-10-30 15:41:00", false),
            ("2026-10-30 15:41:05", false),
        ] {
            let (_, kept) = poll(&mut held, &state, &dir, time, open).await;
            assert!(!kept, "{time}");
        }
        // Before 15:45 there is no closing price to read: `ticks` only.
        assert_eq!(count.load(Ordering::SeqCst), 5);
    }

    #[tokio::test]
    async fn test_body_at_keeps_no_failed_or_old_answer() {
        let dir = list_dir("settled-fail");
        let evening = clock("2026-10-30 18:00:00", false);
        let mut held = None;
        let down = mock_state(1);
        let failed = body_at(&mut held, &down, evening, &dir)
            .await
            .expect("body");
        assert!(failed.0.contains("unreachable"), "{}", failed.0);
        assert!(held.is_none(), "a failure is never kept");

        let kept_at = |stored| {
            Some(SettledPage {
                stored,
                key: CachedPageKey::Settled(settled_key(evening).expect("settled")),
                page: FnoStocksPage {
                    prices: FnoStocksResponse::empty("closed", false, 3, evening.now_epoch),
                    why: "kept",
                    fno_ban: None,
                },
            })
        };
        let mut held = kept_at(std::time::Instant::now());
        let answer = body_at(&mut held, &down, evening, &dir)
            .await
            .expect("body");
        assert!(answer.1 && answer.0.contains("kept"), "{}", answer.0);
        let ttl = crate::handlers::stock_movers::SETTLED_REUSE_TTL;
        // A host up for less than a minute cannot hold this age.
        if let Some(old) = std::time::Instant::now().checked_sub(ttl) {
            let mut held = kept_at(old);
            assert!(
                !body_at(&mut held, &down, evening, &dir)
                    .await
                    .expect("body")
                    .1
            );
        }
    }

    /// Regression (2026-12-25): from the 08:30 start until 09:15 the page
    /// called the prices of an empty table official closing prices.
    #[tokio::test]
    async fn test_regression_body_at_claims_no_closing_price_over_an_empty_table() {
        let dir = list_dir("no-prices-yet");
        let state = mock_state(1);
        let (body, _) = poll(&mut None, &state, &dir, "2026-10-30 08:31:00", false).await;
        assert!(body.contains("no stored price to show for today"), "{body}");
        assert!(!body.contains("official closing price"), "{body}");
    }

    /// Two tabs that miss together run one read: the second waits for it.
    #[tokio::test]
    async fn test_fno_stocks_settled_makes_a_second_request_wait_for_the_first() {
        let state = mock_state(1);
        let reading = state.fno_stocks_settled().lock().await;
        let mut second = Box::pin(get_fno_stocks(State(state.clone())));
        let early = tokio::time::timeout(Duration::from_millis(50), &mut second).await;
        assert!(early.is_err(), "it must wait");
        state.fno_stocks_cache().put(r#"{"first":true}"#.to_owned());
        drop(reading);
        let response = second.await;
        assert_eq!(response.headers()["x-tv-cache"], "hit");
    }

    // ---- route ----

    pub(in crate::handlers) fn mock_state(http_port: u16) -> SharedAppState {
        use tickvault_common::config::{DhanConfig, InstrumentConfig, QuestDbConfig};
        SharedAppState::new(
            QuestDbConfig {
                host: "127.0.0.1".to_string(),
                http_port,
                pg_port: 1,
                ilp_port: 1,
            },
            DhanConfig {
                websocket_url: "wss://test".to_string(),
                order_update_websocket_url: "wss://test".to_string(),
                rest_api_base_url: "https://test".to_string(),
                auth_base_url: "https://test".to_string(),
                instrument_csv_url: "https://test".to_string(),
                instrument_csv_fallback_url: "https://test".to_string(),
                max_instruments_per_connection: 5000,
                max_websocket_connections: 5,
                sandbox_base_url: String::new(),
            },
            InstrumentConfig {
                daily_download_time: "08:55:00".to_string(),
                csv_cache_directory: "/tmp/tv-cache".to_string(),
                csv_cache_filename: "instruments.csv".to_string(),
                csv_download_timeout_secs: 120,
                build_window_start: "08:25:00".to_string(),
                build_window_end: "08:55:00".to_string(),
            },
            Arc::new(crate::state::SystemHealthStatus::new()),
        )
    }

    #[tokio::test]
    async fn test_get_fno_stocks_cache_hit_skips_the_query() {
        let state = mock_state(1);
        state.fno_stocks_cache().put(
            r#"{"status":"live","observed_at_epoch_secs":1800000000,"sentinel":true}"#.to_string(),
        );
        let resp = get_fno_stocks(State(state)).await;
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .expect("body");
        assert!(String::from_utf8_lossy(&body).contains("sentinel"));
        let cached: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            cached["observed_at_epoch_secs"], 1_800_000_000_i64,
            "a cache hit must not refresh the original observation clock"
        );
    }

    /// The ban list rides beside the price fields, which stay where they were.
    #[tokio::test]
    async fn test_get_fno_stocks_adds_the_ban_list_beside_the_prices() {
        let resp = get_fno_stocks(State(mock_state(1))).await;
        let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .expect("body");
        let v: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert!(v["status"].is_string() && v["stocks"].is_array(), "{v}");
        assert!(v["fno_ban"]["state"].is_string(), "{v}");
        assert!(v["fno_ban"]["banned"].is_array(), "{v}");
        assert!(v.get("prices").is_none(), "flattened");
    }

    #[tokio::test]
    async fn test_fno_stocks_route_requires_the_bearer_token() {
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use secrecy::SecretString;
        use tower::ServiceExt;

        let auth = crate::middleware::ApiAuthConfig::from_token(SecretString::from(
            "secret-tok".to_string(),
        ));
        let router = crate::build_router_with_auth(mock_state(1), &[], auth.clone(), false);
        let resp = router
            .oneshot(
                Request::builder()
                    .uri("/api/fno-stocks")
                    .body(Body::empty())
                    .expect("req"),
            )
            .await
            .expect("response");
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        let router = crate::build_router_with_auth(mock_state(1), &[], auth, false);
        let resp = router
            .oneshot(
                Request::builder()
                    .uri("/api/fno-stocks")
                    .header("Authorization", "Bearer secret-tok")
                    .body(Body::empty())
                    .expect("req"),
            )
            .await
            .expect("response");
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "a valid token reaches the handler"
        );
    }

    #[test]
    fn test_handler_uses_the_shared_client_and_a_timeout() {
        let source = include_str!("fno_stocks.rs");
        let (production, _) = source
            .split_once("\n#[cfg(test)]\npub(super) mod tests {")
            .expect("the shared F&O test-module boundary must remain explicit");
        assert!(production.contains("state.questdb_http_client()"));
        assert!(production.contains(".timeout(timeout)"));
        assert!(!production.contains(concat!("Client::", "builder")));
        assert!(!production.contains(concat!("Client::", "new")));
    }
    #[test]
    fn fno_artifact_rejects_missing_or_mismatched_declared_count() {
        for bytes in [
            br#"{"mappings":[]}"#.as_slice(),
            br#"{"count":1,"mappings":[]}"#.as_slice(),
        ] {
            assert!(parse_fno_underlyings(bytes).is_none());
        }
        assert!(parse_fno_underlyings(&vec![b' '; FNO_ARTIFACT_MAX_BYTES + 1]).is_none());
    }
    #[test]
    fn fno_duplicate_identity_cannot_choose_a_conflicting_symbol() {
        let body = |name: &str| {
            serde_json::json!({"count":2,"mappings":[{"index_name":"FNO_UNDERLYING","symbol":"ABC","security_id":5,"exchange_segment":1},{"index_name":"FNO_UNDERLYING","symbol":name,"security_id":5,"exchange_segment":1}]}).to_string()
        };
        assert_eq!(
            parse_fno_underlyings(body("ABC").as_bytes())
                .unwrap()
                .name_of(5, 1),
            Some("ABC")
        );
        assert!(parse_fno_underlyings(body("WRONG").as_bytes()).is_none());
        assert!(parse_fno_underlyings(body("011NSETEST").as_bytes()).is_none());
    }

    #[test]
    fn stock_list_removes_exchange_dummies_and_keeps_real_numeric_symbols() {
        let mut symbols: Vec<_> = (1..=18).map(|n| format!("{n:02}1NSETEST")).collect();
        symbols.extend(
            ["360ONE", "20MICRONS", "TEST", "ABCNSETEST", "011NSETESTX"].map(str::to_owned),
        );
        let rows: Vec<_> = symbols.iter().enumerate().map(|(i,symbol)|
            serde_json::json!({"index_name":FNO_UNDERLYING_TAG,"symbol":symbol,"security_id":i + 1,"exchange_segment":EXCHANGE_SEGMENT_NSE_EQ})
        ).collect();
        let bytes =
            serde_json::to_vec(&serde_json::json!({"count":rows.len(),"mappings":rows})).unwrap();
        let list = parse_fno_underlyings(&bytes).unwrap();
        assert_eq!(list.len(), 5);
        for (i, symbol) in symbols.iter().enumerate() {
            assert_eq!(
                list.name_of(i as u64 + 1, EXCHANGE_SEGMENT_NSE_EQ),
                (i >= 18).then_some(symbol.as_str())
            );
        }
    }

    #[tokio::test]
    async fn test_sebi_cas_20_window_preserves_cash_prices_and_reads_1545_close() {
        let dir = list_dir("sebi-cas-20");
        let list_body =
            std::fs::read_to_string(fno_underlying_artifact_path(&dir, "2026-10-30")).unwrap();
        std::fs::write(fno_underlying_artifact_path(&dir, "2026-12-07"), list_body).unwrap();
        let row_1529 =
            r#"[2885,"NSE_EQ",1450.5,1400.0,1200000,1430.25,"2026-12-07T15:29:50.000000Z"]"#;
        let row_1542 =
            r#"[2885,"NSE_EQ",1455.0,1400.0,1205000,1431.0,"2026-12-07T15:42:10.000000Z"]"#;
        let client = reqwest::Client::new();
        // During CAS at 15:34 IST (live): window stretches back before 15:30 so
        // continuous-session prices are preserved instead of flashing no_data.
        let url_cas = mock("200 OK", dataset(&[row_1529])).await;
        let cas = compute_fno_stocks(FnoStocksInputs {
            client: &client,
            base_url: &url_cas,
            artifact_dir: &dir,
            market_open: true,
            now_ist: at("2026-12-07 15:34:00"),
            read_at_ist: None,
            timeout: Duration::from_millis(300),
        })
        .await;
        assert_eq!(cas.status, "stale");
        assert_eq!(cas.stocks.len(), 1);
        assert_eq!(cas.as_of_ist.as_deref(), Some("15:29:50"));
        // After 15:45 IST close: closed window reaches 15:45:00 so a 15:42 CAS print is kept.
        let url_closed = mock("200 OK", dataset(&[row_1542])).await;
        let closed = compute_fno_stocks(FnoStocksInputs {
            client: &client,
            base_url: &url_closed,
            artifact_dir: &dir,
            market_open: false,
            now_ist: at("2026-12-07 18:40:00"),
            read_at_ist: None,
            timeout: Duration::from_millis(300),
        })
        .await;
        assert_eq!(closed.status, "closed");
        assert_eq!(closed.stocks.len(), 1);
        assert_eq!(closed.as_of_ist.as_deref(), Some("15:42:10"));
        assert_eq!(closed.window_secs, 390 * 60);
    }

    #[tokio::test]
    async fn test_settled_hit_populates_fno_stocks_cache_for_lock_free_reuse() {
        let dir = list_dir("settled-cache-warm");
        let (port, _count) = counting(dataset(&[RELIANCE])).await;
        let state = mock_state(port);
        // Seed the settled slot directly while leaving the 2s response cache empty.
        {
            let mut held = state.fno_stocks_settled().lock().await;
            let (_, kept) = body_at(&mut held, &state, clock("2026-10-30 16:00:00", false), &dir)
                .await
                .expect("seed settled");
            assert!(!kept);
            assert!(held.is_some());
        }
        assert!(state.fno_stocks_cache().get().is_none());

        // First request hits the settled slot (`Ok((body, true))`) and warms `fno_stocks_cache`.
        let r1 = serve_fno_stocks_at(&state, clock("2026-10-30 16:00:05", false), &dir).await;
        assert_eq!(r1.headers()["x-tv-cache"], "hit");
        assert!(
            state.fno_stocks_cache().get().is_some(),
            "settled hit must warm fno_stocks_cache"
        );

        // Even while the settled Mutex is held, a subsequent request answers immediately
        // from the lock-free 2s cache without re-serializing under the Mutex.
        let _held_lock = state.fno_stocks_settled().lock().await;
        let r2 = tokio::time::timeout(
            Duration::from_millis(100),
            serve_fno_stocks_at(&state, clock("2026-10-30 16:00:06", false), &dir),
        )
        .await
        .expect("must not block on settled Mutex when fno_stocks_cache is warm");
        assert_eq!(r2.headers()["x-tv-cache"], "hit");
    }

    #[tokio::test]
    async fn test_wave51_compute_fno_stocks_and_body_at_midnight_rollover() {
        use std::sync::atomic::Ordering;
        use tickvault_common::fno_ban_list::{
            BanDayRecord, BanDayState, BannedStock, FNO_BAN_RECORD_SCHEMA, ban_record_file_name,
        };

        let dir = std::env::temp_dir().join(format!(
            "tv-fno-stocks-wave51-midnight-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let list_body = r#"{"count":1,"mappings":[
            {"index_name":"FNO_UNDERLYING","symbol":"RELIANCE","isin":"INE002A01018","security_id":2885,"exchange_segment":1}
        ]}"#;
        std::fs::write(fno_underlying_artifact_path(&dir, "2026-12-31"), list_body)
            .expect("write dec 31 list");
        let dec31 = chrono::NaiveDate::from_ymd_opt(2026, 12, 31).expect("dec 31");
        let ban_record = BanDayRecord {
            schema: FNO_BAN_RECORD_SCHEMA,
            trade_date: "2026-12-31".to_owned(),
            state: BanDayState::Listed,
            detail: String::new(),
            blocks_entries: true,
            banned: vec![BannedStock {
                symbol: "RELIANCE".to_owned(),
                security_id: None,
                exchange_segment: None,
            }],
            unknown_names: Vec::new(),
            updated_ist: String::new(),
            versions: Vec::new(),
        };
        std::fs::write(
            dir.join(ban_record_file_name(dec31)),
            serde_json::to_vec(&ban_record).expect("ban json"),
        )
        .expect("write dec 31 ban");

        let row_dec31 =
            r#"[2885,"NSE_EQ",1455.0,1400.0,1205000,1431.0,"2026-12-31T15:42:10.000000Z"]"#;
        let (port, count) = counting(dataset(&[row_dec31])).await;
        let base_url = format!("http://127.0.0.1:{port}");
        let client = reqwest::Client::new();

        // 1. Live closed read at 2027-01-01 00:20:00 loads Dec 31 list & window,
        //    while measuring data_age_secs against real wall-clock now_ist (not 23:59:59).
        let after_midnight = compute_fno_stocks(FnoStocksInputs {
            client: &client,
            base_url: &base_url,
            artifact_dir: &dir,
            market_open: false,
            now_ist: at("2027-01-01 00:20:00"),
            read_at_ist: None,
            timeout: Duration::from_millis(300),
        })
        .await;
        assert_eq!(after_midnight.status, "closed");
        assert_eq!(after_midnight.stocks.len(), 1);
        assert_eq!(after_midnight.as_of_ist.as_deref(), Some("15:42:10"));
        assert_eq!(after_midnight.window_secs, 390 * 60);
        let expected_age_0020 = at("2027-01-01 00:20:00").and_utc().timestamp()
            - at("2026-12-31 15:42:10").and_utc().timestamp();
        assert_eq!(after_midnight.data_age_secs, Some(expected_age_0020));

        // 2. Live closed read at 2027-01-01 07:29:59 still anchors to Dec 31 with advancing age.
        let before_rollover = compute_fno_stocks(FnoStocksInputs {
            client: &client,
            base_url: &base_url,
            artifact_dir: &dir,
            market_open: false,
            now_ist: at("2027-01-01 07:29:59"),
            read_at_ist: None,
            timeout: Duration::from_millis(300),
        })
        .await;
        assert_eq!(before_rollover.stocks.len(), 1);
        let expected_age_072959 = at("2027-01-01 07:29:59").and_utc().timestamp()
            - at("2026-12-31 15:42:10").and_utc().timestamp();
        assert_eq!(before_rollover.data_age_secs, Some(expected_age_072959));

        // 3. At 2027-01-01 07:30:00, live closed read rolls cleanly to Jan 1 BeforeSession
        //    (no DB query).
        let before_0730_queries = count.load(Ordering::SeqCst);
        let at_rollover = compute_fno_stocks(FnoStocksInputs {
            client: &client,
            base_url: &base_url,
            artifact_dir: &dir,
            market_open: false,
            now_ist: at("2027-01-01 07:30:00"),
            read_at_ist: None,
            timeout: Duration::from_millis(300),
        })
        .await;
        assert_eq!(at_rollover.status, "closed");
        assert!(at_rollover.stocks.is_empty());
        assert_eq!(at_rollover.data_age_secs, None);
        assert_eq!(count.load(Ordering::SeqCst), before_0730_queries);

        // 4. Explicit historical read_at_ist = Some(2027-01-01 00:20:00) is NOT rolled back.
        let explicit = compute_fno_stocks(FnoStocksInputs {
            client: &client,
            base_url: &base_url,
            artifact_dir: &dir,
            market_open: false,
            now_ist: at("2027-01-01 00:25:00"),
            read_at_ist: Some(at("2027-01-01 00:20:00")),
            timeout: Duration::from_millis(300),
        })
        .await;
        assert_eq!(explicit.status, "closed");
        assert!(explicit.stocks.is_empty());
        assert_eq!(count.load(Ordering::SeqCst), before_0730_queries);

        // 5. body_at: Dec 31 23:55 -> Jan 1 00:20 hits SettledPage with zero extra DB queries,
        //    advances real wall-clock data_age_secs, and keeps Dec 31 ban list.
        let state = mock_state(port);
        let mut held = None;
        let q_before_body = count.load(Ordering::SeqCst);
        let (first_body, kept1) = poll(&mut held, &state, &dir, "2026-12-31 23:55:00", false).await;
        assert!(!kept1);
        let q_after_first = count.load(Ordering::SeqCst);
        assert_eq!(q_after_first, q_before_body + 2);
        let first_json: serde_json::Value = serde_json::from_str(&first_body).expect("json 1");
        assert_eq!(first_json["fno_ban"]["state"], "listed");
        assert_eq!(first_json["fno_ban"]["banned"][0], "RELIANCE");

        let (reused_body, kept2) =
            poll(&mut held, &state, &dir, "2027-01-01 00:20:00", false).await;
        assert!(
            kept2,
            "00:20 must reuse Dec 31 settled page across midnight"
        );
        assert_eq!(
            count.load(Ordering::SeqCst),
            q_after_first,
            "settled reuse across midnight must run zero DB queries"
        );
        let reused_json: serde_json::Value = serde_json::from_str(&reused_body).expect("json 2");
        assert_eq!(
            reused_json["data_age_secs"].as_i64(),
            Some(expected_age_0020)
        );
        assert_eq!(
            reused_json["observed_at_epoch_secs"].as_i64(),
            Some(first_json["observed_at_epoch_secs"].as_i64().unwrap() + 1_500)
        );
        assert_eq!(reused_json["fno_ban"]["state"], "listed");
        assert_eq!(reused_json["fno_ban"]["banned"][0], "RELIANCE");

        // Fresh uncached body_at at 2027-01-01 00:20:00 also loads Dec 31 ban list and
        // matches the settled-reused data_age_secs exactly.
        let mut empty_held = None;
        let (fresh_body, kept_fresh) =
            poll(&mut empty_held, &state, &dir, "2027-01-01 00:20:00", false).await;
        assert!(!kept_fresh);
        let fresh_json: serde_json::Value = serde_json::from_str(&fresh_body).expect("fresh json");
        assert_eq!(fresh_json["fno_ban"]["state"], "listed");
        assert_eq!(fresh_json["fno_ban"]["banned"][0], "RELIANCE");
        assert_eq!(
            fresh_json["data_age_secs"].as_i64(),
            Some(expected_age_0020)
        );

        // 07:30:00 transitions cleanly to Jan 1 (empty prices, not_read ban list, drops held).
        let (rollover_body, kept3) =
            poll(&mut held, &state, &dir, "2027-01-01 07:30:00", false).await;
        assert!(!kept3);
        assert!(held.is_none());
        let rollover_json: serde_json::Value =
            serde_json::from_str(&rollover_body).expect("rollover json");
        assert_eq!(rollover_json["status"], "closed");
        assert_eq!(rollover_json["stocks"].as_array().map(Vec::len), Some(0));
        assert_eq!(rollover_json["fno_ban"]["state"], "not_read");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_wave58_sorted_ids_csv_precomputed_and_decimal_edges() {
        assert_eq!(format_ids_csv(&[]), "");
        assert_eq!(format_ids_csv(&[0]), "0");
        assert_eq!(
            format_ids_csv(&[0, 27, 1594, u64::MAX]),
            format!("0,27,1594,{}", u64::MAX)
        );

        let dir = list_dir("sorted-csv");
        let bytes = std::fs::read(fno_underlying_artifact_path(&dir, "2026-10-30")).expect("read");
        let list = parse_fno_underlyings(&bytes).expect("parse");
        assert_eq!(list.sorted_ids(), &[27, 1594, 2885]);
        assert_eq!(list.sorted_ids_csv(), "27,1594,2885");
        let start = window_start(at(NOW));
        let end = at(NOW) + chrono::Duration::seconds(FNO_STOCKS_FUTURE_SKEW_SECS);
        assert_eq!(
            build_fno_stocks_sql_csv(list.sorted_ids_csv(), start, end, FNO_STOCKS_QUERY_ROWS),
            build_fno_stocks_sql(list.sorted_ids(), start, end, FNO_STOCKS_QUERY_ROWS),
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_wave58_quote73_nse_equities_paused_skips_questdb_and_caches_empty() {
        use std::sync::atomic::Ordering;

        let dir = list_dir("quote73-paused");
        let (port, count) = counting(dataset(&[RELIANCE])).await;
        let state = mock_state(port);

        // 1. subscribe_nse_equities = false during OPEN session: 0 QuestDB queries,
        //    valid empty response, cached in BOTH 2s fno_stocks_cache and 60s SettledSlot.
        let r1 = serve_fno_stocks_with_subscription(
            &state,
            clock("2026-10-30 11:15:30", true),
            &dir,
            false,
        )
        .await;
        assert_eq!(r1.status(), axum::http::StatusCode::OK);
        assert_eq!(r1.headers()["x-tv-cache"], "miss");
        assert_eq!(
            count.load(Ordering::SeqCst),
            0,
            "Quote 73 paused open session must issue 0 QuestDB queries"
        );
        let body1 = axum::body::to_bytes(r1.into_body(), 64 * 1024)
            .await
            .expect("body1");
        let j1: serde_json::Value = serde_json::from_slice(&body1).expect("json1");
        assert_eq!(j1["status"], "no_data");
        assert_eq!(j1["market_open"], true);
        assert_eq!(j1["stocks_priced"], 0);
        assert!(
            j1["why"]
                .as_str()
                .is_some_and(|w| w.contains("subscription paused")),
            "{j1}"
        );

        // Immediate poll within 2s TTL hits lock-free fno_stocks_cache (0 QuestDB queries).
        let r2 = serve_fno_stocks_with_subscription(
            &state,
            clock("2026-10-30 11:15:31", true),
            &dir,
            false,
        )
        .await;
        assert_eq!(r2.status(), axum::http::StatusCode::OK);
        assert_eq!(r2.headers()["x-tv-cache"], "hit");
        assert_eq!(count.load(Ordering::SeqCst), 0);

        // Simulate 5s dashboard poll after 2s TTL expires: SettledSlot caches the
        // paused answer across 5s polls (0 QuestDB queries, hit, advancing clock).
        let mut held = state.fno_stocks_settled().lock().await;
        assert!(
            held.is_some(),
            "paused empty page must be cached in SettledSlot"
        );
        let (reused_body, kept) = body_at_with_subscription(
            &mut held,
            &state,
            clock("2026-10-30 11:15:35", true),
            &dir,
            false,
        )
        .await
        .expect("reused body");
        assert!(kept, "5s poll under Quote 73 must hit SettledSlot");
        assert_eq!(count.load(Ordering::SeqCst), 0);
        let j_reused: serde_json::Value = serde_json::from_str(&reused_body).expect("reused json");
        assert_eq!(
            j_reused["observed_at_epoch_secs"].as_i64(),
            Some(j1["observed_at_epoch_secs"].as_i64().expect("epoch") + 5)
        );

        // 2. subscribe_nse_equities = false during CLOSED session: 0 QuestDB queries,
        //    status = "closed", cached in SettledSlot across 5s polls.
        let (closed_body, kept_closed1) = body_at_with_subscription(
            &mut held,
            &state,
            clock("2026-10-30 16:00:00", false),
            &dir,
            false,
        )
        .await
        .expect("closed body");
        assert!(!kept_closed1);
        assert_eq!(count.load(Ordering::SeqCst), 0);
        let j_closed: serde_json::Value = serde_json::from_str(&closed_body).expect("closed json");
        assert_eq!(j_closed["status"], "closed");
        assert_eq!(j_closed["market_open"], false);
        assert_eq!(j_closed["why"], "NSE cash equity subscription paused");

        let (_closed_body2, kept_closed2) = body_at_with_subscription(
            &mut held,
            &state,
            clock("2026-10-30 16:00:05", false),
            &dir,
            false,
        )
        .await
        .expect("closed body 2");
        assert!(
            kept_closed2,
            "closed 5s poll under Quote 73 must hit SettledSlot"
        );
        assert_eq!(count.load(Ordering::SeqCst), 0);

        // Direct compute_for_list_with_subscription with populated list still skips QuestDB when false.
        let list_bytes =
            std::fs::read(fno_underlying_artifact_path(&dir, "2026-10-30")).expect("read list");
        let list = Arc::new(parse_fno_underlyings(&list_bytes).expect("parse list"));
        let direct_paused = compute_for_list_with_subscription(
            FnoStocksInputs {
                client: state.questdb_http_client(),
                base_url: &format!("http://127.0.0.1:{port}"),
                artifact_dir: &dir,
                market_open: true,
                now_ist: at("2026-10-30 11:15:30"),
                read_at_ist: None,
                timeout: Duration::from_millis(300),
            },
            Some(list),
            false,
        )
        .await;
        assert_eq!(direct_paused.status, "no_data");
        assert_eq!(direct_paused.fno_stocks_total, 3);
        assert!(direct_paused.stocks.is_empty());
        assert_eq!(count.load(Ordering::SeqCst), 0);

        // 3. subscribe_nse_equities = true: cached paused entry is NOT reused; QuestDB
        //    is queried normally and returns live prices (100% existing behavior).
        let (enabled_body, kept_enabled) = body_at_with_subscription(
            &mut held,
            &state,
            clock("2026-10-30 16:00:10", false),
            &dir,
            true,
        )
        .await
        .expect("enabled body");
        assert!(
            !kept_enabled,
            "switching subscribe_nse_equities to true must never reuse a paused cache entry"
        );
        assert!(
            count.load(Ordering::SeqCst) > 0,
            "subscribe_nse_equities = true must query QuestDB normally"
        );
        let j_enabled: serde_json::Value =
            serde_json::from_str(&enabled_body).expect("enabled json");
        assert_eq!(j_enabled["stocks_priced"], 1);
        assert_eq!(j_enabled["stocks"][0]["name"], "RELIANCE");

        // Verify production code wires nse_equities_subscription_enabled().
        let src = include_str!("fno_stocks.rs");
        let (prod, _) = src
            .split_once("\n#[cfg(test)]\npub(super) mod tests {")
            .expect("test boundary");
        assert!(
            prod.contains("tickvault_common::market_hours::nse_equities_subscription_enabled()"),
            "production fno_stocks.rs must read nse_equities_subscription_enabled()"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(start_paused = true)]
    async fn test_wave58_fno_stocks_lock_timeout_returns_503_and_cached_fallback() {
        let dir = list_dir("lock-timeout");
        let state = mock_state(1);
        let _held = state.fno_stocks_settled().lock().await;

        // 1. Lock held past FNO_STOCKS_LOCK_TIMEOUT_SECS with empty cache -> 503.
        let busy = serve_fno_stocks_with_subscription(
            &state,
            clock("2026-10-30 11:15:30", true),
            &dir,
            true,
        )
        .await;
        assert_eq!(busy.status(), axum::http::StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            busy.headers()
                .get(axum::http::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok()),
            Some("1")
        );

        // 2. Cache populated while waiter is parked -> timeout serves warm cached fallback.
        let mut waiting = Box::pin(serve_fno_stocks_with_subscription(
            &state,
            clock("2026-10-30 11:15:31", true),
            &dir,
            true,
        ));
        assert!(
            tokio::time::timeout(Duration::from_millis(10), &mut waiting)
                .await
                .is_err(),
            "waiter should park on held fno_stocks_settled lock"
        );
        state
            .fno_stocks_cache()
            .put(r#"{"status":"live","stocks":[]}"#.to_string());
        let fallback = waiting.await;
        assert_eq!(fallback.status(), axum::http::StatusCode::OK);
        assert_eq!(fallback.headers()["x-tv-cache"], "hit");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
