//! `premarket_checks`: what the morning check said before each session, one
//! row per check and day (owner, 2026-12-24: "oevrydya pre amrket check").
//!
//! ```sql
//! CREATE TABLE IF NOT EXISTS premarket_checks (
//!     ts          TIMESTAMP, -- the session day (IST midnight)
//!     check_name  SYMBOL,    -- "Contract file"
//!     feed        SYMBOL,    -- dhan
//!     state       SYMBOL,    -- ok / look / not_known
//!     answer      STRING,    -- the sentence on the page
//!     details     STRING,    -- the lines under it, joined with "; "
//!     checked_at  TIMESTAMP  -- when it was looked at (IST)
//! ) timestamp(ts) PARTITION BY DAY WAL
//!   DEDUP UPSERT KEYS(ts, check_name, feed);
//! ```
//!
//! `ts` is the day, so a later look of the same morning replaces the row. No
//! instrument is in a row, so there is no `security_id` or segment to key on.
//!
//! `answer` and `details` keep their first 1,024 characters; the page shows all.
//!
//! Size: about 14 rows a session day, some 3,500 a year, well under 1 MB of
//! rows. Kept like the audit tables: 90 days on the box, then copied to S3 and
//! verified before it leaves.

use std::time::Duration;

use anyhow::{Context, ensure};
use questdb::ingress::{Buffer, ProtocolVersion, Sender, TimestampNanos};

use tickvault_common::config::QuestDbConfig;
use tickvault_common::sanitize::{sanitize_ilp_string, sanitize_ilp_symbol};

/// QuestDB table name.
pub const PREMARKET_CHECKS_TABLE: &str = "premarket_checks";

/// DEDUP key: one row per day, check and feed.
pub const DEDUP_KEY_PREMARKET_CHECKS: &str = "ts, check_name, feed";

/// Timeout of one DDL statement.
const DDL_TIMEOUT_SECS: u64 = 10;

/// `(column, type)` in DDL order: the one source for the `CREATE` and the
/// per-column self-heal.
pub const PREMARKET_CHECKS_COLUMNS: &[(&str, &str)] = &[
    ("ts", "TIMESTAMP"),
    ("check_name", "SYMBOL"),
    ("feed", "SYMBOL"),
    ("state", "SYMBOL"),
    ("answer", "STRING"),
    ("details", "STRING"),
    ("checked_at", "TIMESTAMP"),
];

/// One check of one morning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PremarketCheckRow {
    /// IST midnight of the session day, IST-as-epoch nanoseconds.
    pub day_start_ist_nanos: i64,
    pub check_name: String,
    pub feed: &'static str,
    /// `ok`, `look` or `not_known`.
    pub state: &'static str,
    pub answer: String,
    pub details: String,
    /// IST-as-epoch nanoseconds.
    pub checked_at_ist_nanos: i64,
}

/// `CREATE`, then one `ADD COLUMN IF NOT EXISTS` per column, then
/// `DEDUP ENABLE`. Never a drop. Pure.
#[must_use]
pub fn premarket_checks_ddl_statements() -> Vec<String> {
    let cols = PREMARKET_CHECKS_COLUMNS
        .iter()
        .map(|(name, ty)| format!("{name} {ty}"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut statements = vec![format!(
        "CREATE TABLE IF NOT EXISTS {PREMARKET_CHECKS_TABLE} ({cols}) \
         timestamp(ts) PARTITION BY DAY WAL \
         DEDUP UPSERT KEYS({DEDUP_KEY_PREMARKET_CHECKS});"
    )];
    statements.extend(
        PREMARKET_CHECKS_COLUMNS
            .iter()
            .filter(|(col, _)| *col != "ts")
            .map(|(col, ty)| {
                format!("ALTER TABLE {PREMARKET_CHECKS_TABLE} ADD COLUMN IF NOT EXISTS {col} {ty};")
            }),
    );
    statements.push(format!(
        "ALTER TABLE {PREMARKET_CHECKS_TABLE} \
         DEDUP ENABLE UPSERT KEYS({DEDUP_KEY_PREMARKET_CHECKS});"
    ));
    statements
}

/// Ensures the table. The caller writes nothing after an error, so QuestDB
/// never makes the table itself without its key.
///
/// # Errors
/// No HTTP client, QuestDB did not answer, or it refused a statement.
pub async fn ensure_premarket_checks_table(questdb: &QuestDbConfig) -> anyhow::Result<()> {
    let url = format!("http://{}:{}/exec", questdb.host, questdb.http_port);
    let client = crate::http_client::shared_probe_client().context("no HTTP client")?;
    for ddl in premarket_checks_ddl_statements() {
        let resp = client
            .get(&url)
            .timeout(Duration::from_secs(DDL_TIMEOUT_SECS))
            .query(&[("query", ddl.as_str())])
            .send()
            .await
            .context("QuestDB did not answer")?;
        if let Err(rej) = crate::http_client::check_questdb_ddl_response(resp).await {
            anyhow::bail!("QuestDB rejected `{ddl}` ({rej})");
        }
    }
    Ok(())
}

fn symbol_or_na(raw: &str) -> std::borrow::Cow<'_, str> {
    let clean = sanitize_ilp_symbol(raw);
    if clean.is_empty() {
        std::borrow::Cow::Borrowed("n/a")
    } else {
        clean
    }
}

fn build_premarket_check_row(buffer: &mut Buffer, row: &PremarketCheckRow) -> anyhow::Result<()> {
    buffer.table(PREMARKET_CHECKS_TABLE)?;
    buffer.symbol("check_name", symbol_or_na(&row.check_name).as_ref())?;
    buffer.symbol("feed", symbol_or_na(row.feed).as_ref())?;
    buffer.symbol("state", symbol_or_na(row.state).as_ref())?;
    buffer.column_str("answer", &sanitize_ilp_string(&row.answer))?;
    buffer.column_str("details", &sanitize_ilp_string(&row.details))?;
    buffer.column_ts("checked_at", TimestampNanos::new(row.checked_at_ist_nanos))?;
    buffer.at(TimestampNanos::new(row.day_start_ist_nanos))?;
    Ok(())
}

/// Writes `rows` in one acknowledged ILP-over-HTTP request, on the blocking
/// pool. Writing the same day again replaces its rows.
///
/// # Errors
/// A row that cannot be built, no sender, a refused or failed request, or a
/// suspect QuestDB WAL sink. The caller keeps the rows and tries again.
pub async fn append_premarket_checks(
    questdb: &QuestDbConfig,
    rows: &[PremarketCheckRow],
) -> anyhow::Result<()> {
    append_premarket_checks_with_watermark(
        questdb,
        rows,
        crate::wal_applied_watermark::applied_watermark(),
    )
    .await
}

// TEST-EXEMPT: Wave 42 internal helper exercised by test_wave42_token_and_audit_writers_respect_da13b_sink_suspect
pub(crate) async fn append_premarket_checks_with_watermark(
    questdb: &QuestDbConfig,
    rows: &[PremarketCheckRow],
    wm: &crate::wal_applied_watermark::AppliedWatermark,
) -> anyhow::Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    let pre_episode = wm.suspect_episode_count();
    ensure!(
        !wm.is_sink_suspect(),
        "premarket_checks: QuestDB WAL sink is suspect; deferring write for retry"
    );
    let conf = crate::instrument_lifecycle_persistence::sebi_master_ilp_http_conf(questdb);
    let mut buffer = Buffer::new(ProtocolVersion::V1);
    for row in rows {
        build_premarket_check_row(&mut buffer, row).context("building a premarket_checks row")?;
    }
    tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        let mut sender =
            Sender::from_conf(&conf).context("connect QuestDB ILP (premarket_checks)")?;
        sender
            .flush(&mut buffer)
            .context("flush premarket_checks rows")?;
        Ok(())
    })
    .await
    .context("premarket_checks flush task")??;
    ensure!(
        !wm.is_sink_suspect() && wm.suspect_episode_count() == pre_episode,
        "premarket_checks: QuestDB WAL sink turned suspect during write; deferring write for retry"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row() -> PremarketCheckRow {
        PremarketCheckRow {
            day_start_ist_nanos: 1_798_070_400_000_000_000,
            check_name: "Ban list".to_owned(),
            feed: "dhan",
            state: "look",
            answer: "2 names\nare \"banned\" today.".to_owned(),
            details: "SAIL; M&M".to_owned(),
            checked_at_ist_nanos: 1_798_103_107_000_000_000,
        }
    }

    fn server(answer: &'static [u8]) -> QuestDbConfig {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut buf = [0u8; 65_536];
                let read = stream.read(&mut buf).unwrap_or(0);
                if read > 0 {
                    stream.write_all(answer).unwrap_or_default();
                }
            }
        });
        QuestDbConfig {
            host: "127.0.0.1".to_owned(),
            http_port: port,
            pg_port: 1,
            ilp_port: 1,
        }
    }

    const OK: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
    const REFUSED: &[u8] =
        b"HTTP/1.1 400 Bad Request\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";

    #[test]
    fn test_premarket_checks_ddl_statements_create_heal_and_key() {
        let ddl = premarket_checks_ddl_statements();
        assert_eq!(ddl.len(), PREMARKET_CHECKS_COLUMNS.len() + 1);
        assert!(ddl[0].starts_with("CREATE TABLE IF NOT EXISTS premarket_checks (ts TIMESTAMP,"));
        assert!(ddl[0].contains("PARTITION BY DAY WAL DEDUP UPSERT KEYS(ts, check_name, feed)"));
        assert!(
            ddl.last()
                .is_some_and(|s| s.contains("DEDUP ENABLE UPSERT KEYS("))
        );
        assert!(ddl.iter().all(|s| !s.contains("DROP")));
        for key in DEDUP_KEY_PREMARKET_CHECKS.split(", ") {
            assert!(PREMARKET_CHECKS_COLUMNS.iter().any(|(c, _)| *c == key));
        }
    }

    #[test]
    fn test_build_row_is_one_line_with_every_value_and_a_bounded_text() {
        let wire = |r: &PremarketCheckRow| {
            let mut b = Buffer::new(ProtocolVersion::V1);
            build_premarket_check_row(&mut b, r).expect("row builds");
            String::from_utf8(b.as_bytes().to_vec()).expect("utf8")
        };
        let line = wire(&row());
        assert!(line.starts_with("premarket_checks,check_name=Ban\\ list,feed=dhan,state=look "));
        assert!(line.contains("details=\"SAIL; M&M\""), "{line}");
        assert!(line.ends_with(" 1798070400000000000\n"), "{line}");
        assert_eq!(line.matches('\n').count(), 1, "{line}");
        let mut long = row();
        long.answer = "é".repeat(5_000);
        assert_eq!(wire(&long).matches('é').count(), 1_024);
    }

    #[tokio::test]
    async fn test_ensure_premarket_checks_table_and_append_premarket_checks_report_a_refusal() {
        let good = server(OK);
        ensure_premarket_checks_table(&good).await.expect("ready");
        append_premarket_checks(&good, &[row()])
            .await
            .expect("written");
        let bad = server(REFUSED);
        let why = ensure_premarket_checks_table(&bad)
            .await
            .expect_err("refused");
        assert!(why.to_string().contains("400"), "{why}");
        assert!(append_premarket_checks(&bad, &[row()]).await.is_err());
        // Nothing to write asks nobody.
        append_premarket_checks(&bad, &[]).await.expect("no rows");
    }
}
