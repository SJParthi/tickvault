//! Writes one `pnl_audit` row on its own: to the database, or to the audit
//! disk tier while the database is down, silent or without the keyed table.
//! The `pnl_audit` twin of `owner_action_audit::record_order_audit_row`; the
//! paper order runtime calls it once a day, at its reset.

use std::time::Duration;

use tickvault_common::config::QuestDbConfig;

use crate::audit_spill::{AuditSpillTable, spawn_audit_spill_drain_once};
use crate::pnl_audit_persistence::{PnlAuditRow, PnlAuditWriter, ensure_pnl_audit_table};

/// Longest wait for the table before the row goes to the disk tier instead:
/// the ensure is one statement a column, each with its own time-out.
const TABLE_READY_WAIT: Duration = Duration::from_secs(TABLE_READY_WAIT_SECS);
const TABLE_READY_WAIT_SECS: u64 = 15;

/// Writes the row. Cold: once a day, and never on a trading path.
///
/// # Errors
/// Neither the database nor the disk tier took the row; the caller logs it.
// TEST-EXEMPT: tested below by test_record_pnl_audit_row_* (tokio tests, which the guard does not read)
pub async fn record_pnl_audit_row(questdb: &QuestDbConfig, row: PnlAuditRow) -> Result<(), String> {
    let config = questdb.clone();
    let writer = move |keyed| writer_for(keyed, &config);
    let written = record_with(questdb, TABLE_READY_WAIT, row, writer).await;
    // Replays this row, and what an earlier outage left; one per process.
    spawn_audit_spill_drain_once(AuditSpillTable::PnlAudit, questdb);
    written
}

/// The writer of the row. Without a confirmed table the row is never sent: a
/// write to a missing table makes QuestDB create one with no DEDUP key.
fn writer_for(keyed: bool, questdb: &QuestDbConfig) -> PnlAuditWriter {
    if keyed {
        PnlAuditWriter::new(questdb)
    } else {
        PnlAuditWriter::disk_only()
    }
}

/// Asks for the table for at most `wait`, then appends and flushes the row
/// off the runtime workers.
async fn record_with(
    questdb: &QuestDbConfig,
    wait: Duration,
    row: PnlAuditRow,
    writer: impl FnOnce(bool) -> PnlAuditWriter + Send + 'static,
) -> Result<(), String> {
    let keyed = tokio::time::timeout(wait, ensure_pnl_audit_table(questdb))
        .await
        .unwrap_or(false);
    let written = tokio::task::spawn_blocking(move || {
        let mut writer = writer(keyed);
        writer.append_pnl_audit_row(&row)?;
        writer.flush()
    })
    .await;
    match written {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(format!("{e:#}")),
        Err(e) => Err(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pnl_audit_persistence::{
        PNL_AUDIT_AGGREGATE_SECURITY_ID, PNL_AUDIT_AGGREGATE_SEGMENT, PnlSnapshotKind,
    };

    fn row(realized_pnl: f64) -> PnlAuditRow {
        PnlAuditRow {
            ts_ist_nanos: 1_770_000_900_000_000_000,
            trading_date_ist_nanos: 1_769_990_400_000_000_000,
            security_id: PNL_AUDIT_AGGREGATE_SECURITY_ID,
            exchange_segment: PNL_AUDIT_AGGREGATE_SEGMENT,
            snapshot_kind: PnlSnapshotKind::OnEod,
            net_position_qty: 0,
            avg_entry_price: 0.0,
            mark_price: 0.0,
            realized_pnl,
            unrealized_pnl: -0.05,
            mode: "paper",
            feed: "dhan",
            open_positions: Some(1),
        }
    }

    fn questdb(http_port: u16) -> QuestDbConfig {
        QuestDbConfig {
            host: "127.0.0.1".to_string(),
            http_port,
            pg_port: 1,
            ilp_port: 1,
        }
    }

    fn on_disk(dir: &std::path::Path) -> String {
        std::fs::read_dir(dir)
            .expect("spill folder")
            .map(|e| std::fs::read_to_string(e.expect("entry").path()).expect("row"))
            .collect()
    }

    /// With the database down the day's row is on disk with its own figures,
    /// at both ends of the range, and a figure that is no number reads 0.
    #[tokio::test]
    async fn test_record_pnl_audit_row_keeps_zero_and_extreme_figures_while_the_database_is_down() {
        let dir = std::env::temp_dir().join(format!("tv-pnl-day-{}", std::process::id()));
        let cfg = questdb(1);
        for (realized, wanted) in [
            (0.0, "realized_pnl=0"),
            (-1.0e12, "realized_pnl=-1000000000000"),
            (f64::NAN, "realized_pnl=0"),
        ] {
            let _ = std::fs::remove_dir_all(&dir);
            let (spill, config) = (dir.clone(), cfg.clone());
            let writer = move |keyed| writer_for(keyed, &config).with_spill_dir(spill);
            let wait = Duration::from_secs(TABLE_READY_WAIT_SECS);
            assert_eq!(record_with(&cfg, wait, row(realized), writer).await, Ok(()));
            let kept = on_disk(&dir);
            assert!(kept.contains(wanted), "{kept}");
            assert!(kept.contains("snapshot_kind=on_eod"), "{kept}");
            assert!(kept.contains("open_positions=1i"), "{kept}");
        }
        let _ = std::fs::remove_dir_all(&dir);
        // Neither the database nor a disk tier: told so, not hidden.
        let refused = record_with(&cfg, Duration::from_secs(1), row(1.0), |_| {
            PnlAuditWriter::for_test()
        });
        assert!(refused.await.is_err());
    }

    /// A database that takes the call and never answers holds the row for the
    /// wait only, and is sent nothing it could make an unkeyed table from.
    #[tokio::test]
    async fn test_record_pnl_audit_row_never_waits_on_a_silent_database() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let cfg = questdb(listener.local_addr().expect("addr").port());
        let dir = std::env::temp_dir().join(format!("tv-pnl-silent-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (spill, config) = (dir.clone(), cfg.clone());
        let writer = move |keyed: bool| {
            assert!(!keyed, "nobody confirmed the table");
            writer_for(keyed, &config).with_spill_dir(spill)
        };
        let began = std::time::Instant::now();
        let wait = Duration::from_millis(200);
        assert_eq!(record_with(&cfg, wait, row(5.0), writer).await, Ok(()));
        assert!(began.elapsed() < Duration::from_secs(5));
        assert!(on_disk(&dir).contains("realized_pnl=5"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
