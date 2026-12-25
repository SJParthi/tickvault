//! `index_membership_changes` — which company joined or left which NSE index,
//! and on which day.
//!
//! `index_constituency` keeps only today's state (its `ts` is pinned to 0 and
//! the left date is cleared when a stock returns), so "who was in Nifty 50 on
//! 5 November?" had no SQL answer. This table is the diary: the members a list
//! had on the first day it was read, then one row per change.
//!
//! ## Table
//!
//! ```sql
//! CREATE TABLE IF NOT EXISTS index_membership_changes (
//!     ts               TIMESTAMP, -- the day the list first showed it (IST midnight)
//!     index_name       SYMBOL,    -- "Nifty 50"
//!     member_key       SYMBOL,    -- ISIN; `SYMBOL:<ticker>` when the list had no ISIN; `-` on a list row
//!     change           SYMBOL,    -- start / joined / left / renamed / isin_changed / isin_replaced / list_missing / list_held
//!     exchange_segment SYMBOL,    -- NSE_EQ
//!     feed             SYMBOL,    -- dhan (the list is resolved through the Dhan master)
//!     isin             SYMBOL,
//!     symbol           SYMBOL,
//!     other_isin       SYMBOL,    -- isin_changed: the old one; isin_replaced: the new one
//!     other_symbol     SYMBOL,    -- renamed: the old ticker
//!     security_id      LONG,      -- NULL when the stock was listed but not matched that day
//!     compared_with    SYMBOL,    -- the earlier list day it was compared with; NULL on `start`
//!     file_sha256      STRING,    -- SHA-256 of the daily mapping file the row came from
//!     recorded_at      TIMESTAMP  -- when the row was written (IST)
//! ) timestamp(ts) PARTITION BY DAY WAL
//!   DEDUP UPSERT KEYS(ts, index_name, member_key, change, exchange_segment, feed);
//! ```
//!
//! ## Who was in an index on a day
//!
//! ```sql
//! SELECT symbol, isin FROM (
//!   SELECT * FROM index_membership_changes
//!   WHERE index_name = 'Nifty 50' AND ts <= '2026-11-05'
//!     AND change NOT IN ('list_missing', 'list_held')
//!   LATEST ON ts PARTITION BY member_key
//! ) WHERE change NOT IN ('left', 'isin_replaced');
//! ```
//!
//! The answer is only as complete as the lists: a `list_missing` or
//! `list_held` row for that index and day says its list did not arrive, or
//! came back too short to believe, so nothing was judged that day. A day
//! before the index's first `start` row is unknown, not empty.
//!
//! ## Why `security_id` is not in the key
//!
//! The diary is about companies in a published list, and the list names them by
//! ISIN. A listed company the Dhan master could not match that day has no
//! `security_id` at all, and a replay after the match is repaired must update
//! the same row, not add a second one. `exchange_segment` and `feed` are in the
//! key as everywhere else.
//!
//! Cold path: written once a day, off the price path, O(changes) rows (about
//! 4,600 once per index set, then a handful). Kept forever, never swept.

use std::time::Duration;

use anyhow::Context;
use questdb::ingress::{Buffer, ProtocolVersion, Sender, TimestampNanos};
use tracing::error;

use tickvault_common::config::QuestDbConfig;
use tickvault_common::error_code::ErrorCode;
use tickvault_common::sanitize::{sanitize_ilp_string, sanitize_ilp_symbol};

/// QuestDB table name.
pub const INDEX_MEMBERSHIP_CHANGES_TABLE: &str = "index_membership_changes";

/// DEDUP key: one row per day, index, member and kind of change. Re-reading the
/// same day's file writes the same rows again.
pub const DEDUP_KEY_INDEX_MEMBERSHIP_CHANGES: &str =
    "ts, index_name, member_key, change, exchange_segment, feed";

/// `member_key` of a row about the list itself, not one company.
pub const LIST_ROW_MEMBER_KEY: &str = "-";

/// Timeout of one DDL statement.
const DDL_TIMEOUT_SECS: u64 = 10;

/// `(column, type)` in DDL order: the one source for the `CREATE` and the
/// per-column self-heal.
pub const INDEX_MEMBERSHIP_CHANGES_COLUMNS: &[(&str, &str)] = &[
    ("ts", "TIMESTAMP"),
    ("index_name", "SYMBOL"),
    ("member_key", "SYMBOL"),
    ("change", "SYMBOL"),
    ("exchange_segment", "SYMBOL"),
    ("feed", "SYMBOL"),
    ("isin", "SYMBOL"),
    ("symbol", "SYMBOL"),
    ("other_isin", "SYMBOL"),
    ("other_symbol", "SYMBOL"),
    ("security_id", "LONG"),
    ("compared_with", "SYMBOL"),
    ("file_sha256", "STRING"),
    ("recorded_at", "TIMESTAMP"),
];

/// What a row says happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum MembershipChange {
    /// A member on the first day this index's list was read.
    Start,
    /// In the list now, not in the last good one.
    Joined,
    /// In the last good list, not in this one.
    Left,
    /// Same ISIN, new ticker.
    Renamed,
    /// The same ticker carries a new ISIN (this row is the new ISIN).
    IsinChanged,
    /// The old ISIN of an [`Self::IsinChanged`] pair: not a company leaving.
    IsinReplaced,
    /// The list did not arrive that day; nothing was judged.
    ListMissing,
    /// The list came back too short to believe; nothing was judged.
    ListHeld,
}

impl MembershipChange {
    /// Stable label of the `change` column. O(1).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Joined => "joined",
            Self::Left => "left",
            Self::Renamed => "renamed",
            Self::IsinChanged => "isin_changed",
            Self::IsinReplaced => "isin_replaced",
            Self::ListMissing => "list_missing",
            Self::ListHeld => "list_held",
        }
    }
}

/// One row, ready to write. An empty optional text is stored as NULL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexMembershipChangeRow {
    /// IST midnight of the day the list first showed the change, IST-as-epoch
    /// nanoseconds.
    pub ts_nanos: i64,
    pub index_name: String,
    pub member_key: String,
    pub change: MembershipChange,
    pub exchange_segment: &'static str,
    pub feed: &'static str,
    pub isin: String,
    pub symbol: String,
    pub other_isin: String,
    pub other_symbol: String,
    pub security_id: Option<u64>,
    pub compared_with: String,
    pub file_sha256: String,
    pub recorded_at_nanos: i64,
}

/// `CREATE`, then one `ADD COLUMN IF NOT EXISTS` per column, then
/// `DEDUP ENABLE`. Never a drop. Pure.
#[must_use]
pub fn index_membership_changes_ddl_statements() -> Vec<String> {
    let cols = INDEX_MEMBERSHIP_CHANGES_COLUMNS
        .iter()
        .map(|(name, ty)| format!("{name} {ty}"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut statements = vec![format!(
        "CREATE TABLE IF NOT EXISTS {INDEX_MEMBERSHIP_CHANGES_TABLE} ({cols}) \
         timestamp(ts) PARTITION BY DAY WAL \
         DEDUP UPSERT KEYS({DEDUP_KEY_INDEX_MEMBERSHIP_CHANGES});"
    )];
    for (col, ty) in INDEX_MEMBERSHIP_CHANGES_COLUMNS {
        if *col == "ts" {
            continue;
        }
        statements.push(format!(
            "ALTER TABLE {INDEX_MEMBERSHIP_CHANGES_TABLE} ADD COLUMN IF NOT EXISTS {col} {ty};"
        ));
    }
    statements.push(format!(
        "ALTER TABLE {INDEX_MEMBERSHIP_CHANGES_TABLE} \
         DEDUP ENABLE UPSERT KEYS({DEDUP_KEY_INDEX_MEMBERSHIP_CHANGES});"
    ));
    statements
}

/// Ensures the table. `true` only when every statement was accepted: the caller
/// writes nothing otherwise, so QuestDB never auto-creates it without a key.
pub async fn ensure_index_membership_changes_table(questdb: &QuestDbConfig) -> bool {
    let url = format!("http://{}:{}/exec", questdb.host, questdb.http_port);
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(DDL_TIMEOUT_SECS))
        .no_proxy()
        .build()
    {
        Ok(c) => c,
        Err(err) => {
            error!(
                code = ErrorCode::StorageGap03AuditWriteFailed.code_str(),
                source = "index_membership_ensure",
                ?err,
                "index_membership_changes: no HTTP client, table not ensured"
            );
            return false;
        }
    };
    for ddl in index_membership_changes_ddl_statements() {
        let refused = match client
            .get(&url)
            .query(&[("query", ddl.as_str())])
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => None,
            Ok(resp) => Some(resp.status().to_string()),
            Err(err) => Some(err.to_string()),
        };
        if let Some(reason) = refused {
            error!(
                code = ErrorCode::StorageGap03AuditWriteFailed.code_str(),
                source = "index_membership_ensure",
                reason,
                ddl = ddl.as_str(),
                "index_membership_changes: a table statement was refused, so nothing is \
                 written until it is accepted"
            );
            return false;
        }
    }
    true
}

/// Maximum rows sent in one ILP-over-HTTP batch for `index_membership_changes`.
const INDEX_MEMBERSHIP_ROWS_PER_FLUSH: usize = 1_000;

fn symbol_or_na(raw: &str) -> std::borrow::Cow<'_, str> {
    let clean = sanitize_ilp_symbol(raw);
    if clean.is_empty() {
        std::borrow::Cow::Borrowed("n/a")
    } else {
        clean
    }
}

/// Writes one row into `buffer`. Symbols first (ILP needs every symbol before
/// any column); an empty optional symbol is left out, which QuestDB stores as
/// NULL.
fn build_index_membership_change_row(
    buffer: &mut Buffer,
    row: &IndexMembershipChangeRow,
) -> anyhow::Result<()> {
    buffer.table(INDEX_MEMBERSHIP_CHANGES_TABLE)?;
    buffer.symbol("index_name", symbol_or_na(&row.index_name).as_ref())?;
    buffer.symbol("member_key", symbol_or_na(&row.member_key).as_ref())?;
    buffer.symbol("change", row.change.as_str())?;
    buffer.symbol(
        "exchange_segment",
        symbol_or_na(row.exchange_segment).as_ref(),
    )?;
    buffer.symbol("feed", symbol_or_na(row.feed).as_ref())?;
    let isin = sanitize_ilp_symbol(&row.isin);
    if !isin.is_empty() {
        buffer.symbol("isin", isin.as_ref())?;
    }
    let symbol = sanitize_ilp_symbol(&row.symbol);
    if !symbol.is_empty() {
        buffer.symbol("symbol", symbol.as_ref())?;
    }
    let other_isin = sanitize_ilp_symbol(&row.other_isin);
    if !other_isin.is_empty() {
        buffer.symbol("other_isin", other_isin.as_ref())?;
    }
    let other_symbol = sanitize_ilp_symbol(&row.other_symbol);
    if !other_symbol.is_empty() {
        buffer.symbol("other_symbol", other_symbol.as_ref())?;
    }
    let compared_with = sanitize_ilp_symbol(&row.compared_with);
    if !compared_with.is_empty() {
        buffer.symbol("compared_with", compared_with.as_ref())?;
    }
    if let Some(id) = row.security_id {
        let id = i64::try_from(id).context("security_id does not fit a LONG")?;
        buffer.column_i64("security_id", id)?;
    }
    buffer.column_str("file_sha256", &sanitize_ilp_string(&row.file_sha256))?;
    buffer.column_ts("recorded_at", TimestampNanos::new(row.recorded_at_nanos))?;
    buffer.at(TimestampNanos::new(row.ts_nanos))?;
    Ok(())
}

/// Writes `rows` in bounded 1,000-row acknowledged ILP-over-HTTP batches, on
/// the blocking pool. `Ok` means QuestDB accepted every batch. Writing the
/// same rows again changes nothing (the DEDUP key).
///
/// # Errors
/// A row that cannot be built, no sender, or a refused or failed flush. The
/// caller then keeps its place and writes the same rows on the next run.
pub async fn append_index_membership_changes(
    questdb: &QuestDbConfig,
    rows: &[IndexMembershipChangeRow],
) -> anyhow::Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    let conf = crate::instrument_lifecycle_persistence::sebi_master_ilp_http_conf(questdb);
    for chunk in rows.chunks(INDEX_MEMBERSHIP_ROWS_PER_FLUSH) {
        let mut buffer = Buffer::new(ProtocolVersion::V1);
        for row in chunk {
            build_index_membership_change_row(&mut buffer, row)
                .context("building an index_membership_changes row")?;
        }
        let batch_conf = conf.clone();
        tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            let mut sender = Sender::from_conf(&batch_conf)
                .context("connect QuestDB ILP (index_membership_changes)")?;
            sender
                .flush(&mut buffer)
                .context("flush index_membership_changes rows")?;
            Ok(())
        })
        .await
        .context("index_membership_changes flush task")??;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL_CHANGES: [MembershipChange; 8] = [
        MembershipChange::Start,
        MembershipChange::Joined,
        MembershipChange::Left,
        MembershipChange::Renamed,
        MembershipChange::IsinChanged,
        MembershipChange::IsinReplaced,
        MembershipChange::ListMissing,
        MembershipChange::ListHeld,
    ];

    fn row() -> IndexMembershipChangeRow {
        IndexMembershipChangeRow {
            ts_nanos: 1_793_836_800_000_000_000,
            index_name: "Nifty Bank".to_owned(),
            member_key: "INE040A01034".to_owned(),
            change: MembershipChange::Joined,
            exchange_segment: "NSE_EQ",
            feed: "dhan",
            isin: "INE040A01034".to_owned(),
            symbol: "HDFCBANK".to_owned(),
            other_isin: String::new(),
            other_symbol: String::new(),
            security_id: Some(1333),
            compared_with: "2026-11-04".to_owned(),
            file_sha256: "ab".repeat(32),
            recorded_at_nanos: 1_793_865_600_000_000_000,
        }
    }

    fn wire(row: &IndexMembershipChangeRow) -> String {
        let mut buffer = Buffer::new(ProtocolVersion::V1);
        build_index_membership_change_row(&mut buffer, row).expect("row builds");
        String::from_utf8(buffer.as_bytes().to_vec()).expect("utf8")
    }

    fn server(answer: &'static [u8]) -> QuestDbConfig {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut buf = [0u8; 65_536];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(answer);
            }
        });
        QuestDbConfig {
            host: "127.0.0.1".to_owned(),
            http_port: port,
            pg_port: 1,
            ilp_port: 1,
        }
    }

    #[test]
    fn test_dedup_key_index_membership_changes_columns_exist() {
        assert!(DEDUP_KEY_INDEX_MEMBERSHIP_CHANGES.starts_with("ts, "));
        for key in DEDUP_KEY_INDEX_MEMBERSHIP_CHANGES.split(", ") {
            assert!(
                INDEX_MEMBERSHIP_CHANGES_COLUMNS
                    .iter()
                    .any(|(c, _)| *c == key),
                "{key} is not a column"
            );
        }
        for needed in ["exchange_segment", "feed", "member_key", "change"] {
            assert!(DEDUP_KEY_INDEX_MEMBERSHIP_CHANGES.contains(needed));
        }
    }

    #[test]
    fn test_index_membership_changes_ddl_statements_create_heal_and_key() {
        let ddl = index_membership_changes_ddl_statements();
        assert_eq!(ddl.len(), INDEX_MEMBERSHIP_CHANGES_COLUMNS.len() + 1);
        assert!(ddl[0].starts_with("CREATE TABLE IF NOT EXISTS index_membership_changes ("));
        assert!(ddl[0].contains("PARTITION BY DAY WAL DEDUP UPSERT KEYS(ts, index_name,"));
        assert!(
            ddl.last()
                .is_some_and(|s| s.contains("DEDUP ENABLE UPSERT KEYS("))
        );
        assert!(ddl.iter().all(|s| !s.contains("DROP")));
    }

    #[test]
    fn test_membership_change_as_str_labels_are_distinct() {
        let mut labels: Vec<&str> = ALL_CHANGES.iter().map(|c| c.as_str()).collect();
        labels.sort_unstable();
        labels.dedup();
        assert_eq!(labels.len(), ALL_CHANGES.len());
    }

    #[test]
    fn test_build_row_writes_every_filled_value() {
        let line = wire(&row());
        for part in [
            "index_name=Nifty\\ Bank",
            "member_key=INE040A01034",
            "change=joined",
            "exchange_segment=NSE_EQ",
            "feed=dhan",
            "symbol=HDFCBANK",
            "security_id=1333i",
            "compared_with=2026-11-04",
            "file_sha256=\"abab",
            "recorded_at=",
        ] {
            assert!(line.contains(part), "{part} missing from {line}");
        }
        assert!(line.trim_end().ends_with("1793836800000000000"), "{line}");
    }

    #[test]
    fn test_build_row_leaves_unknown_values_out_instead_of_zero() {
        let mut r = row();
        r.security_id = None;
        r.isin = String::new();
        r.compared_with = String::new();
        let line = wire(&r);
        for absent in ["security_id", ",isin=", "compared_with", "other_"] {
            assert!(!line.contains(absent), "{absent} must be NULL: {line}");
        }
    }

    #[test]
    fn test_build_row_refuses_an_id_that_does_not_fit() {
        let mut r = row();
        r.security_id = Some(u64::MAX);
        let mut buffer = Buffer::new(ProtocolVersion::V1);
        assert!(build_index_membership_change_row(&mut buffer, &r).is_err());
    }

    #[tokio::test]
    async fn test_append_index_membership_changes_is_ok_only_when_accepted() {
        let yes = server(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n");
        assert!(
            append_index_membership_changes(&yes, &[row()])
                .await
                .is_ok()
        );
        let no =
            server(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        assert!(
            append_index_membership_changes(&no, &[row()])
                .await
                .is_err()
        );
        assert!(
            append_index_membership_changes(&no, &[]).await.is_ok(),
            "nothing to write is not a failure"
        );
    }

    #[tokio::test]
    async fn test_ensure_index_membership_changes_table_says_no_when_refused() {
        let no =
            server(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        assert!(!ensure_index_membership_changes_table(&no).await);
        let yes = server(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}");
        assert!(ensure_index_membership_changes_table(&yes).await);
    }
}
