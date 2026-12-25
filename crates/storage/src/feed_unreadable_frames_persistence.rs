//! `feed_unreadable_frames`: one row per live main-feed message that was not
//! read to its end.
//!
//! The daily totals (`tick_conservation_audit.decode_*`) say how many; this
//! says WHICH: the message number, the connection it came on, when it
//! arrived, and how much of it was not read. `capture_seq` is the number the
//! write-ahead log stored the message under, so the raw bytes can be found
//! there (or in the `raw-frames/` copy) and read again once the decoder knows
//! the packet. A row in `ticks` from the same message carries the same number
//! plus the packet's place in the message.
//!
//! ```sql
//! CREATE TABLE IF NOT EXISTS feed_unreadable_frames (
//!     ts                   TIMESTAMP,  -- when the message arrived (IST nanos)
//!     feed                 SYMBOL,     -- dhan
//!     connection_index     LONG,       -- the socket, as in feed_gap_audit
//!     capture_seq          LONG,       -- the message's number in the log
//!     unreadable           LONG,       -- packets refused, or an unknown code that ended the read
//!     cut_short            LONG,       -- 1 when it ended inside a packet
//!     skipped              LONG,       -- unknown packets stepped over whole
//!     bytes_lost           LONG,       -- bytes never read
//!     message_bytes        LONG,       -- the whole message
//!     in_log               BOOLEAN     -- false: the log refused it, so no copy exists
//! ) timestamp(ts) PARTITION BY DAY WAL
//!   DEDUP UPSERT KEYS(ts, capture_seq, feed);
//! ```
//!
//! A message holds many instruments, so no `security_id` or `segment` applies
//! to a row; `capture_seq` is unique per message.
//!
//! Cold: rows arrive only for messages with a fault, at most a fixed number a
//! day, from the app's own writer task.

use anyhow::{Context, Result};
use tracing::warn;

use tickvault_common::config::QuestDbConfig;
use tickvault_common::feed::Feed;

use crate::tick_ilp::{IlpLine, OwnIlpBuffer};

/// QuestDB table name.
pub const FEED_UNREADABLE_FRAMES_TABLE: &str = "feed_unreadable_frames";

/// DEDUP UPSERT key: the same message sent twice is one row.
pub const DEDUP_KEY_FEED_UNREADABLE_FRAMES: &str = "ts, capture_seq, feed";

const QUESTDB_TIMEOUT_SECS: u64 = 5;

/// `(column, type)` for every column, in DDL order.
pub const FEED_UNREADABLE_FRAMES_COLUMNS: &[(&str, &str)] = &[
    ("ts", "TIMESTAMP"),
    ("feed", "SYMBOL"),
    ("connection_index", "LONG"),
    ("capture_seq", "LONG"),
    ("unreadable", "LONG"),
    ("cut_short", "LONG"),
    ("skipped", "LONG"),
    ("bytes_lost", "LONG"),
    ("message_bytes", "LONG"),
    ("in_log", "BOOLEAN"),
];

/// One message that was not read to its end. `Copy`, so handing one over
/// allocates nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnreadableFrameRow {
    /// When the message arrived, IST-epoch nanos.
    pub received_at_ist_nanos: i64,
    /// Which feed.
    pub feed: Feed,
    /// The socket it came on.
    pub connection_index: u8,
    /// The message's number in the write-ahead log.
    pub capture_seq: u64,
    /// Packets refused, or an unknown code that ended the read.
    pub unreadable: u64,
    /// 1 when the message ended inside a packet or passed the packet cap.
    pub cut_short: u64,
    /// Unknown packets stepped over on their own length.
    pub skipped: u64,
    /// Bytes never read.
    pub bytes_lost: u64,
    /// The whole message's length.
    pub message_bytes: u64,
    /// The write-ahead log took the message.
    pub in_log: bool,
}

/// `CREATE`, one `ADD COLUMN IF NOT EXISTS` per column, `DEDUP ENABLE`. Pure.
#[must_use]
pub fn feed_unreadable_frames_ddl_statements() -> Vec<String> {
    // O(1) EXEMPT: begin — cold: a fixed 10-column list, once per process.
    let cols = FEED_UNREADABLE_FRAMES_COLUMNS
        .iter()
        .map(|(name, ty)| format!("{name} {ty}"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut out = vec![format!(
        "CREATE TABLE IF NOT EXISTS {FEED_UNREADABLE_FRAMES_TABLE} ({cols}) \
         timestamp(ts) PARTITION BY DAY WAL \
         DEDUP UPSERT KEYS({DEDUP_KEY_FEED_UNREADABLE_FRAMES});"
    )];
    for (col, ty) in FEED_UNREADABLE_FRAMES_COLUMNS.iter().skip(1) {
        out.push(format!(
            "ALTER TABLE {FEED_UNREADABLE_FRAMES_TABLE} ADD COLUMN IF NOT EXISTS {col} {ty};"
        ));
    }
    out.push(format!(
        "ALTER TABLE {FEED_UNREADABLE_FRAMES_TABLE} DEDUP ENABLE UPSERT KEYS({DEDUP_KEY_FEED_UNREADABLE_FRAMES});"
    ));
    // O(1) EXEMPT: end
    out
}

/// One row as an ILP line.
///
/// # Errors
/// A negative designated timestamp.
pub fn encode_feed_unreadable_frame_ilp(r: &UnreadableFrameRow) -> Result<Vec<u8>> {
    let long = |n: u64| i64::try_from(n).unwrap_or(i64::MAX);
    let mut buf = OwnIlpBuffer::new();
    buf.table(FEED_UNREADABLE_FRAMES_TABLE).context("table")?;
    buf.symbol("feed", r.feed.as_str()).context("feed")?;
    buf.column_i64("connection_index", i64::from(r.connection_index))
        .context("connection_index")?;
    buf.column_i64("capture_seq", long(r.capture_seq))
        .context("capture_seq")?;
    buf.column_i64("unreadable", long(r.unreadable))
        .context("unreadable")?;
    buf.column_i64("cut_short", long(r.cut_short))
        .context("cut_short")?;
    buf.column_i64("skipped", long(r.skipped))
        .context("skipped")?;
    buf.column_i64("bytes_lost", long(r.bytes_lost))
        .context("bytes_lost")?;
    buf.column_i64("message_bytes", long(r.message_bytes))
        .context("message_bytes")?;
    buf.column_bool("in_log", r.in_log).context("in_log")?;
    buf.at_nanos(r.received_at_ist_nanos)
        .context("designated timestamp")?;
    Ok(buf.as_bytes().to_vec())
}

/// Ensures the table with its DEDUP key. `false` when any statement failed.
pub async fn ensure_feed_unreadable_frames_table(questdb: &QuestDbConfig) -> bool {
    let Ok(client) = crate::http_client::build_probe_client(QUESTDB_TIMEOUT_SECS) else {
        return false;
    };
    let url = format!("http://{}:{}/exec", questdb.host, questdb.http_port);
    for stmt in feed_unreadable_frames_ddl_statements() {
        match client.get(&url).query(&[("query", &stmt)]).send().await {
            Ok(r) if r.status().is_success() => {}
            Ok(r) => {
                warn!(status = %r.status(), %stmt, "feed_unreadable_frames: DDL refused");
                return false;
            }
            Err(err) => {
                warn!(?err, "feed_unreadable_frames: DDL request failed");
                return false;
            }
        }
    }
    true
}

/// Sends `rows` in one request. The caller ensures the table first, so a
/// write never makes QuestDB create it without its DEDUP key. Sending the
/// same rows again changes nothing. A row that cannot be encoded is left out
/// with a warning, so it never holds the others back.
///
/// # Errors
/// The request, a non-2xx answer, or a suspect QuestDB WAL sink: none of the
/// rows is known to be stored.
pub async fn write_feed_unreadable_frames(
    questdb: &QuestDbConfig,
    rows: &[UnreadableFrameRow],
) -> Result<()> {
    write_feed_unreadable_frames_with_watermark(
        questdb,
        rows,
        crate::wal_applied_watermark::applied_watermark(),
    )
    .await
}

// TEST-EXEMPT: Wave 42 internal helper exercised by test_wave42_token_and_audit_writers_respect_da13b_sink_suspect
pub(crate) async fn write_feed_unreadable_frames_with_watermark(
    questdb: &QuestDbConfig,
    rows: &[UnreadableFrameRow],
    wm: &crate::wal_applied_watermark::AppliedWatermark,
) -> Result<()> {
    let mut body = Vec::new();
    for row in rows {
        match encode_feed_unreadable_frame_ilp(row) {
            Ok(line) => body.extend_from_slice(&line),
            Err(err) => warn!(?err, ?row, "feed_unreadable_frames: row left out"),
        }
    }
    if body.is_empty() {
        return Ok(());
    }
    let pre_episode = wm.suspect_episode_count();
    anyhow::ensure!(
        !wm.is_sink_suspect(),
        "feed_unreadable_frames: QuestDB WAL sink is suspect; deferring write for retry"
    );
    let client = crate::http_client::build_probe_client(QUESTDB_TIMEOUT_SECS)
        .map_err(|err| anyhow::anyhow!("{err}"))?;
    let url = format!(
        "http://{}:{}/write?precision=n",
        questdb.host, questdb.http_port
    );
    let resp = client
        .post(&url)
        .body(body)
        .send()
        .await
        .context("feed_unreadable_frames write")?;
    anyhow::ensure!(
        resp.status().is_success(),
        "feed_unreadable_frames write answered {}",
        resp.status()
    );
    anyhow::ensure!(
        !wm.is_sink_suspect() && wm.suspect_episode_count() == pre_episode,
        "feed_unreadable_frames: QuestDB WAL sink turned suspect during write; deferring write for retry"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row() -> UnreadableFrameRow {
        UnreadableFrameRow {
            received_at_ist_nanos: 1_728_036_010_250_000_000,
            feed: Feed::Dhan,
            connection_index: 3,
            capture_seq: 1_786_000_000_000_131_072,
            unreadable: 1,
            cut_short: 0,
            skipped: 2,
            bytes_lost: 96,
            message_bytes: 1_600,
            in_log: true,
        }
    }

    #[test]
    fn test_feed_unreadable_frames_ddl_statements_key_and_self_heal() {
        let s = feed_unreadable_frames_ddl_statements();
        assert_eq!(s.len(), FEED_UNREADABLE_FRAMES_COLUMNS.len() + 1);
        assert!(s[0].contains("PARTITION BY DAY WAL"));
        assert!(s[0].contains("DEDUP UPSERT KEYS(ts, capture_seq, feed)"));
        assert!(s.last().is_some_and(|l| l.contains("DEDUP ENABLE")));
        assert!(s.iter().all(|l| !l.contains("DROP")));
        for (col, ty) in &FEED_UNREADABLE_FRAMES_COLUMNS[1..] {
            assert!(s.contains(&format!(
                "ALTER TABLE feed_unreadable_frames ADD COLUMN IF NOT EXISTS {col} {ty};"
            )));
        }
    }

    #[test]
    fn test_encode_feed_unreadable_frame_ilp_names_the_message_and_the_connection() {
        let line = String::from_utf8(encode_feed_unreadable_frame_ilp(&row()).expect("row"))
            .expect("text");
        assert_eq!(
            line,
            "feed_unreadable_frames,feed=dhan connection_index=3i,\
             capture_seq=1786000000000131072i,unreadable=1i,cut_short=0i,skipped=2i,\
             bytes_lost=96i,message_bytes=1600i,in_log=t 1728036010250000000\n"
        );
        let refused = UnreadableFrameRow {
            received_at_ist_nanos: -1,
            ..row()
        };
        assert!(encode_feed_unreadable_frame_ilp(&refused).is_err());
    }

    #[tokio::test]
    async fn test_ensure_feed_unreadable_frames_table_and_write_feed_unreadable_frames_report_a_dead_database()
     {
        let dead = QuestDbConfig {
            host: "127.0.0.1".to_owned(),
            http_port: 1,
            pg_port: 1,
            ilp_port: 1,
        };
        assert!(!ensure_feed_unreadable_frames_table(&dead).await);
        assert!(write_feed_unreadable_frames(&dead, &[row()]).await.is_err());
        let unstorable = UnreadableFrameRow {
            received_at_ist_nanos: -1,
            ..row()
        };
        let sent = write_feed_unreadable_frames(&dead, &[unstorable]).await;
        assert!(
            sent.is_ok(),
            "nothing to send, so nothing to retry for ever"
        );
    }
}
