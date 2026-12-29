//! `market_halt_events` — one row per change of the market-wide halt state.
//!
//! The rows answer, long after the day: when did an index cross a level, when
//! did we call the market halted, when did trading come back, and did the
//! rule say so or the owner. A normal day writes one or two rows (`unknown`
//! to `open`), which is also the proof that the previous close of the
//! indices was there.
//!
//! ```sql
//! CREATE TABLE IF NOT EXISTS market_halt_events (
//!     ts                   TIMESTAMP,  -- the change (IST nanos)
//!     security_id          LONG,       -- the index, 0 when none
//!     segment              SYMBOL,     -- IDX_I
//!     state                SYMBOL,     -- unknown / open / near_halt / suspected / halted / reopening / closed
//!     feed                 SYMBOL,     -- dhan
//!     source               SYMBOL,     -- rule / operator
//!     move_bps             LONG,       -- signed move from the previous close, 100 = 1%
//!     level_percent        LONG,       -- the level crossed, 0 for none
//!     halted_from          TIMESTAMP,  -- first second with no trading
//!     resume_at            TIMESTAMP,  -- when the halt itself ends
//!     trading_from         TIMESTAMP   -- when normal trading is expected
//! ) timestamp(ts) PARTITION BY DAY WAL
//!   DEDUP UPSERT KEYS(ts, security_id, segment, state, feed);
//! ```
//!
//! Cold: a few rows a day, from the halt watcher's own task. A row that could
//! not be written stays in the watcher's state file and is sent again.

use anyhow::{Context, Result};
use tracing::warn;

use tickvault_common::config::QuestDbConfig;
use tickvault_common::feed::Feed;
use tickvault_common::market_halt::{HALT_INDICES, HaltEvent};

use crate::tick_ilp::{IlpLine, OwnIlpBuffer};

/// QuestDB table name.
pub const MARKET_HALT_EVENTS_TABLE: &str = "market_halt_events";

/// DEDUP UPSERT key: the same change sent twice is one row.
pub const DEDUP_KEY_MARKET_HALT_EVENTS: &str = "ts, security_id, segment, state, feed";

const QUESTDB_TIMEOUT_SECS: u64 = 5;
const NANOS_PER_SEC: i64 = 1_000_000_000;

/// `(column, type)` for every column, in DDL order.
pub const MARKET_HALT_EVENTS_COLUMNS: &[(&str, &str)] = &[
    ("ts", "TIMESTAMP"),
    ("security_id", "LONG"),
    ("segment", "SYMBOL"),
    ("state", "SYMBOL"),
    ("feed", "SYMBOL"),
    ("source", "SYMBOL"),
    ("move_bps", "LONG"),
    ("level_percent", "LONG"),
    ("halted_from", "TIMESTAMP"),
    ("resume_at", "TIMESTAMP"),
    ("trading_from", "TIMESTAMP"),
];

/// `CREATE`, one `ADD COLUMN IF NOT EXISTS` per column, `DEDUP ENABLE`. Pure.
#[must_use]
pub fn market_halt_events_ddl_statements() -> Vec<String> {
    // O(1) EXEMPT: begin — cold: a fixed 11-column list, on a state change only.
    let cols = MARKET_HALT_EVENTS_COLUMNS
        .iter()
        .map(|(name, ty)| format!("{name} {ty}"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut out = vec![format!(
        "CREATE TABLE IF NOT EXISTS {MARKET_HALT_EVENTS_TABLE} ({cols}) \
         timestamp(ts) PARTITION BY DAY WAL \
         DEDUP UPSERT KEYS({DEDUP_KEY_MARKET_HALT_EVENTS});"
    )];
    for (col, ty) in MARKET_HALT_EVENTS_COLUMNS.iter().skip(1) {
        out.push(format!(
            "ALTER TABLE {MARKET_HALT_EVENTS_TABLE} ADD COLUMN IF NOT EXISTS {col} {ty};"
        ));
    }
    out.push(format!(
        "ALTER TABLE {MARKET_HALT_EVENTS_TABLE} DEDUP ENABLE UPSERT KEYS({DEDUP_KEY_MARKET_HALT_EVENTS});"
    ));
    // O(1) EXEMPT: end
    out
}

/// One change as an ILP line. A time that is not known is left out (NULL).
///
/// # Errors
/// A negative designated timestamp.
pub fn encode_market_halt_event_ilp(e: &HaltEvent) -> Result<Vec<u8>> {
    let index_id = e
        .index
        .and_then(|i| HALT_INDICES.get(usize::from(i)))
        .map_or(0, |(id, _)| *id);
    let mut buf = OwnIlpBuffer::new();
    buf.table(MARKET_HALT_EVENTS_TABLE).context("table")?;
    buf.symbol("segment", "IDX_I").context("segment")?;
    buf.symbol("state", e.state.label()).context("state")?;
    buf.symbol("feed", Feed::Dhan.as_str()).context("feed")?;
    buf.symbol("source", e.source.label()).context("source")?;
    buf.column_i64("security_id", i64::try_from(index_id).unwrap_or(0))
        .context("security_id")?;
    buf.column_i64("move_bps", e.move_bps).context("move_bps")?;
    buf.column_i64("level_percent", i64::from(e.percent))
        .context("level_percent")?;
    let times = [
        ("halted_from", e.halted_from),
        ("resume_at", e.resume_at),
        ("trading_from", e.trading_from),
    ];
    for (name, at) in times {
        if let Some(at) = at {
            buf.column_ts_nanos(name, at.saturating_mul(NANOS_PER_SEC))
                .context(name)?;
        }
    }
    buf.at_nanos(e.at.saturating_mul(NANOS_PER_SEC))
        .context("designated timestamp")?;
    Ok(buf.as_bytes().to_vec())
}

/// Ensures the table with its DEDUP key. `false` when any statement failed.
pub async fn ensure_market_halt_events_table(questdb: &QuestDbConfig) -> bool {
    let Ok(client) = crate::http_client::build_probe_client(QUESTDB_TIMEOUT_SECS) else {
        return false;
    };
    let url = format!("http://{}:{}/exec", questdb.host, questdb.http_port);
    for stmt in market_halt_events_ddl_statements() {
        match client.get(&url).query(&[("query", &stmt)]).send().await {
            Ok(r) => {
                if let Err(rej) = crate::http_client::check_questdb_ddl_response(r).await {
                    warn!(
                        status = %rej.status,
                        error_envelope = rej.error_envelope,
                        body = %rej.body_snippet,
                        %stmt,
                        "market_halt_events: DDL refused"
                    );
                    return false;
                }
            }
            Err(err) => {
                warn!(?err, "market_halt_events: DDL request failed");
                return false;
            }
        }
    }
    true
}

/// Sends one change. The caller ensures the table first, so a write never
/// makes QuestDB create it without its DEDUP key.
///
/// # Errors
/// The encoding, the request, a non-2xx answer, or a suspect QuestDB WAL sink.
pub async fn write_market_halt_event(questdb: &QuestDbConfig, e: &HaltEvent) -> Result<()> {
    write_market_halt_event_with_watermark(
        questdb,
        e,
        crate::wal_applied_watermark::applied_watermark(),
    )
    .await
}

// TEST-EXEMPT: Wave 42 internal helper exercised by test_wave42_token_and_audit_writers_respect_da13b_sink_suspect
pub(crate) async fn write_market_halt_event_with_watermark(
    questdb: &QuestDbConfig,
    e: &HaltEvent,
    wm: &crate::wal_applied_watermark::AppliedWatermark,
) -> Result<()> {
    let body = encode_market_halt_event_ilp(e)?;
    let pre_episode = wm.suspect_episode_count();
    anyhow::ensure!(
        !wm.is_sink_suspect(),
        "market_halt_events: QuestDB WAL sink is suspect; deferring write for retry"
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
        .context("market_halt_events write")?;
    anyhow::ensure!(
        resp.status().is_success(),
        "market_halt_events write answered {}",
        resp.status()
    );
    anyhow::ensure!(
        !wm.is_sink_suspect() && wm.suspect_episode_count() == pre_episode,
        "market_halt_events: QuestDB WAL sink turned suspect during write; deferring write for retry"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tickvault_common::market_halt::{HaltSource, HaltState};

    fn event() -> HaltEvent {
        HaltEvent {
            at: 1_728_036_010,
            state: HaltState::Halted,
            source: HaltSource::Rule,
            index: Some(1),
            move_bps: -1_003,
            percent: 10,
            halted_from: Some(1_728_036_001),
            resume_at: Some(1_728_038_700),
            trading_from: None,
        }
    }

    #[test]
    fn test_market_halt_events_ddl_statements_key_and_self_heal() {
        let s = market_halt_events_ddl_statements();
        assert_eq!(s.len(), MARKET_HALT_EVENTS_COLUMNS.len() + 1);
        assert!(s[0].contains("PARTITION BY DAY WAL"));
        assert!(s[0].contains("DEDUP UPSERT KEYS(ts, security_id, segment, state, feed)"));
        assert!(s.last().is_some_and(|l| l.contains("DEDUP ENABLE")));
        assert!(s.iter().all(|l| !l.contains("DROP")));
        for (col, ty) in &MARKET_HALT_EVENTS_COLUMNS[1..] {
            assert!(s.contains(&format!(
                "ALTER TABLE market_halt_events ADD COLUMN IF NOT EXISTS {col} {ty};"
            )));
        }
    }

    #[test]
    fn test_encode_market_halt_event_ilp_writes_known_values_only() {
        let line =
            String::from_utf8(encode_market_halt_event_ilp(&event()).expect("row")).expect("text");
        assert!(line.starts_with(
            "market_halt_events,segment=IDX_I,state=halted,feed=dhan,source=rule security_id=51i,"
        ));
        assert!(line.contains("move_bps=-1003i"));
        assert!(line.contains("level_percent=10i"));
        assert!(line.contains("halted_from="));
        assert!(!line.contains("trading_from"), "unknown stays NULL");
        assert!(line.ends_with(" 1728036010000000000\n"));
        let none = HaltEvent {
            index: None,
            ..event()
        };
        let line =
            String::from_utf8(encode_market_halt_event_ilp(&none).expect("row")).expect("text");
        assert!(line.contains("security_id=0i"));
    }

    #[tokio::test]
    async fn test_ensure_market_halt_events_table_and_write_market_halt_event_report_a_dead_database()
     {
        let dead = QuestDbConfig {
            host: "127.0.0.1".to_owned(),
            http_port: 1,
            pg_port: 1,
            ilp_port: 1,
        };
        assert!(!ensure_market_halt_events_table(&dead).await);
        assert!(write_market_halt_event(&dead, &event()).await.is_err());
    }
}
