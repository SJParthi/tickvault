//! One `order_audit` row per press of the owner's trading buttons (stop,
//! close everything, resume, pause, unpause) and one when a close-everything
//! ends. No new table: `order_audit` already keeps why trading stopped
//! (`risk_halt`), with the same key, retention and disk tier.
//!
//! Row shape: `event` = the press, `correlation_id` = the request id,
//! `outcome` = `ok` or `refused`, `detail` = who, what and the state after.
//! Cold: a few rows a day.
//!
//! Honest limit: a press refused before it reaches the app (a wrong key)
//! writes no row; it is counted on `tv_api_auth_failed_total`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tickvault_common::config::QuestDbConfig;
use tickvault_common::error_code::ErrorCode;
use tickvault_common::owner_control::Action;
use tracing::error;

use crate::audit_spill::{AuditSpillTable, spawn_audit_spill_drain_once};
use crate::order_audit_persistence::{
    ORDER_AUDIT_SYMBOL_NA, OrderAuditEvent, OrderAuditRow, OrderAuditWriter,
    ensure_order_audit_table,
};

const NANOS_PER_DAY: i64 = 86_400 * 1_000_000_000;

/// `order_audit` was confirmed keyed by this module in this process.
static KEYED: AtomicBool = AtomicBool::new(false);

/// Longest wait for the table before the row goes to the disk tier instead.
/// The ensure is 17 statements of up to 10 s each: a database that takes the
/// call and never answers would keep the row in memory for minutes.
const TABLE_READY_WAIT: Duration = Duration::from_secs(TABLE_READY_WAIT_SECS);
const TABLE_READY_WAIT_SECS: u64 = 15;

/// What to write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerActionNote {
    pub at_ist_nanos: i64,
    pub event: OrderAuditEvent,
    pub request_id: String,
    pub ok: bool,
    /// Plain text, cut to the column's limit by the writer.
    pub detail: String,
}

/// The audit event of a press.
#[must_use]
pub const fn owner_action_event(action: &Action) -> OrderAuditEvent {
    match action {
        Action::Stop => OrderAuditEvent::OwnerStop,
        Action::CloseAll => OrderAuditEvent::OwnerCloseAll,
        Action::Resume { .. } => OrderAuditEvent::OwnerResume,
        Action::Pause { .. } => OrderAuditEvent::OwnerPause,
        Action::Unpause { .. } => OrderAuditEvent::OwnerUnpause,
    }
}

/// The row for a note. Pure.
#[must_use]
pub fn owner_action_row(note: &OwnerActionNote) -> OrderAuditRow {
    OrderAuditRow {
        ts_ist_nanos: note.at_ist_nanos,
        trading_date_ist_nanos: note
            .at_ist_nanos
            .saturating_sub(note.at_ist_nanos.rem_euclid(NANOS_PER_DAY)),
        order_id: String::new(),
        correlation_id: note.request_id.clone(),
        leg: "single",
        event: note.event,
        feed: "dhan",
        mode: "paper",
        security_id: -1,
        exchange_segment: ORDER_AUDIT_SYMBOL_NA,
        transaction_type: ORDER_AUDIT_SYMBOL_NA,
        quantity: 0,
        price: 0.0,
        order_status: ORDER_AUDIT_SYMBOL_NA,
        outcome: if note.ok { "ok" } else { "refused" },
        detail: note.detail.clone(),
    }
}

/// Writes the note's row; a database that is down, silent or without the
/// keyed table leaves it on the order audit's disk tier. `false` when neither
/// took it (logged with its full text). At most [`TABLE_READY_WAIT`] plus one
/// 5 s request; never on a trading path.
pub async fn record_owner_action(questdb: &QuestDbConfig, note: OwnerActionNote) -> bool {
    let keyed = keyed_now(questdb).await;
    let config = questdb.clone();
    let written = write_note(note, move || writer_for(keyed, &config)).await;
    // Replays this row, and what an earlier outage left on disk. The drain
    // keys the table itself before it sends a row; one drain per process.
    spawn_audit_spill_drain_once(AuditSpillTable::OrderAudit, questdb);
    written
}

/// Writes one `order_audit` row the same way: to the database, or to the disk
/// tier while it is down or its table is not ready.
///
/// # Errors
/// Neither took the row; the caller logs it.
pub async fn record_order_audit_row(
    questdb: &QuestDbConfig,
    row: OrderAuditRow,
) -> Result<(), String> {
    record_order_audit_rows(questdb, vec![row]).await
}

/// [`record_order_audit_row`] for several rows: one look at the table and one
/// flush, so a book of positions waits for a silent database once, not once
/// a position.
///
/// # Errors
/// A row was refused by the buffer (the others are still written), or neither
/// the database nor the disk tier took the batch.
pub async fn record_order_audit_rows(
    questdb: &QuestDbConfig,
    rows: Vec<OrderAuditRow>,
) -> Result<(), String> {
    let keyed = keyed_now(questdb).await;
    let config = questdb.clone();
    let written = put_rows(rows, move || writer_for(keyed, &config)).await;
    spawn_audit_spill_drain_once(AuditSpillTable::OrderAudit, questdb);
    written
}

/// Whether `order_audit` is confirmed keyed, asked for until it is.
async fn keyed_now(questdb: &QuestDbConfig) -> bool {
    let keyed = KEYED.load(Ordering::Acquire) || table_ready(questdb, TABLE_READY_WAIT).await;
    if keyed {
        KEYED.store(true, Ordering::Release);
    }
    keyed
}

/// Whether `order_audit` is there with its key, asked for at most `wait`.
async fn table_ready(questdb: &QuestDbConfig, wait: Duration) -> bool {
    tokio::time::timeout(wait, ensure_order_audit_table(questdb))
        .await
        .unwrap_or(false)
}

/// The writer of one row. Without a confirmed table the row is never sent: a
/// write to a missing table makes QuestDB create one with no DEDUP key.
fn writer_for(keyed: bool, questdb: &QuestDbConfig) -> OrderAuditWriter {
    if keyed {
        OrderAuditWriter::new(questdb)
    } else {
        OrderAuditWriter::disk_only()
    }
}

/// [`put_rows`] for one row.
async fn put_row(
    row: OrderAuditRow,
    writer: impl FnOnce() -> OrderAuditWriter + Send + 'static,
) -> Result<(), String> {
    put_rows(vec![row], writer).await
}

/// Appends and flushes the rows off the runtime workers. A row the buffer
/// refuses never takes the others with it.
async fn put_rows(
    rows: Vec<OrderAuditRow>,
    writer: impl FnOnce() -> OrderAuditWriter + Send + 'static,
) -> Result<(), String> {
    let written = tokio::task::spawn_blocking(move || {
        let mut writer = writer();
        let mut refused = None;
        for row in &rows {
            if let Err(err) = writer.append_order_audit_row(row) {
                refused = Some(err);
            }
        }
        writer.flush()?;
        refused.map_or(Ok(()), Err)
    })
    .await;
    match written {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(format!("{e:#}")),
        Err(e) => Err(e.to_string()),
    }
}

/// [`put_row`] for a press; a row neither tier took is logged in full.
async fn write_note(
    note: OwnerActionNote,
    writer: impl FnOnce() -> OrderAuditWriter + Send + 'static,
) -> bool {
    let Err(failed) = put_row(owner_action_row(&note), writer).await else {
        return true;
    };
    error!(
        code = ErrorCode::Audit06OrderWriteFailed.code_str(),
        stage = "owner_action",
        event = note.event.as_str(),
        request_id = %note.request_id,
        ok = note.ok,
        detail = %note.detail,
        err = %failed,
        "AUDIT-06: the owner's press was carried out but its audit row was not written"
    );
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_owner_action_event_and_owner_action_row() {
        for (a, wire) in [
            (Action::Stop, "owner_stop"),
            (Action::CloseAll, "owner_close_all"),
            (Action::Resume { seq: 1 }, "owner_resume"),
            (Action::Pause { recipe: "x".into() }, "owner_pause"),
            (
                Action::Unpause {
                    recipe: "x".into(),
                    seq: 1,
                },
                "owner_unpause",
            ),
        ] {
            assert_eq!(owner_action_event(&a).as_str(), wire);
        }
        let row = owner_action_row(&OwnerActionNote {
            at_ist_nanos: NANOS_PER_DAY * 3 + 5,
            event: OrderAuditEvent::OwnerStop,
            request_id: "r1".into(),
            ok: false,
            detail: "x".into(),
        });
        assert_eq!(row.trading_date_ist_nanos, NANOS_PER_DAY * 3);
        assert_eq!((row.outcome, row.mode), ("refused", "paper"));
        assert_eq!(row.correlation_id, "r1");
        let mut w = OrderAuditWriter::for_test();
        assert!(w.append_order_audit_row(&row).is_ok());
    }

    /// A press at midnight belongs to the day that begins; its row never carries
    /// a quantity or a price.
    #[test]
    fn test_owner_action_event_and_owner_action_row_at_the_day_boundary() {
        let press = |at_ist_nanos| {
            owner_action_row(&OwnerActionNote {
                at_ist_nanos,
                event: owner_action_event(&Action::CloseAll),
                request_id: "r1".into(),
                ok: true,
                detail: String::new(),
            })
        };
        let midnight = NANOS_PER_DAY * 20_811;
        for (at, day) in [
            (midnight - 1, midnight - NANOS_PER_DAY),
            (midnight, midnight),
            (midnight + NANOS_PER_DAY - 1, midnight),
            (0, 0),
            (-1, -NANOS_PER_DAY),
        ] {
            let row = press(at);
            assert_eq!((row.ts_ist_nanos, row.trading_date_ist_nanos), (at, day));
            assert_eq!((row.quantity, row.price), (0, 0.0));
        }
        // A clock that makes no sense must not stop the press being recorded.
        assert_eq!(press(i64::MIN).trading_date_ist_nanos, i64::MIN);
    }

    /// Regression (join review 2026-12-24): a database that accepted the
    /// connection and never answered held the press in memory for 17 DDL
    /// time-outs, and a refused ensure was followed by a write that would have
    /// made QuestDB create `order_audit` without its key.
    #[tokio::test]
    async fn test_regression_owner_press_never_waits_on_or_writes_to_an_unready_table() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let cfg = QuestDbConfig {
            host: "127.0.0.1".to_string(),
            http_port: listener.local_addr().expect("addr").port(),
            pg_port: 1,
            ilp_port: 1,
        };
        // The kernel takes the connection; nobody ever answers.
        let began = std::time::Instant::now();
        assert!(!table_ready(&cfg, Duration::from_millis(200)).await);
        assert!(began.elapsed() < Duration::from_secs(5));
        // That one call is all the database sees: the row goes to disk.
        listener.set_nonblocking(true).expect("nonblocking");
        while listener.accept().is_ok() {}
        let dir = std::env::temp_dir().join(format!("tv-owner-unready-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let spill = dir.clone();
        let note = OwnerActionNote {
            at_ist_nanos: 1,
            event: OrderAuditEvent::OwnerStop,
            request_id: "r".into(),
            ok: true,
            detail: String::new(),
        };
        assert!(write_note(note, move || writer_for(false, &cfg).with_spill_dir(spill)).await);
        assert!(std::fs::read_dir(&dir).is_ok_and(|d| d.count() > 0));
        assert!(listener.accept().is_err(), "nothing was sent");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Any `order_audit` row takes the same way: with no confirmed table it
    /// goes to disk instead of being dropped.
    #[tokio::test]
    async fn test_record_order_audit_row_keeps_a_row_on_disk_while_the_table_is_not_ready() {
        let dir = std::env::temp_dir().join(format!("tv-order-unready-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let spill = dir.clone();
        let cfg = QuestDbConfig {
            host: "127.0.0.1".to_string(),
            http_port: 1,
            pg_port: 1,
            ilp_port: 1,
        };
        let mut row = owner_action_row(&OwnerActionNote {
            at_ist_nanos: 1,
            event: OrderAuditEvent::RiskHalt,
            request_id: String::new(),
            ok: true,
            detail: "daily loss limit hit".into(),
        });
        row.outcome = "halted";
        assert!(!keyed_now(&cfg).await, "nobody answers");
        let writer = move || writer_for(false, &cfg).with_spill_dir(spill);
        assert_eq!(put_row(row.clone(), writer).await, Ok(()));
        assert!(std::fs::read_dir(&dir).is_ok_and(|d| d.count() > 0));
        assert!(put_row(row, OrderAuditWriter::for_test).await.is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Several rows wait for the table once and land in one disk file; each
    /// keeps its own key although all carry the same instant.
    #[tokio::test]
    async fn test_record_order_audit_rows_keeps_every_row_and_takes_zero_rows() {
        let dir = std::env::temp_dir().join(format!("tv-order-rows-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let rows: Vec<OrderAuditRow> = (1..=3)
            .map(|i| {
                let mut row = owner_action_row(&OwnerActionNote {
                    at_ist_nanos: 1,
                    event: OrderAuditEvent::PositionCleared,
                    request_id: String::new(),
                    ok: true,
                    detail: String::new(),
                });
                row.order_id = format!("position-{i}-NSE_FNO");
                row
            })
            .collect();
        let spill = dir.clone();
        let writer = move || OrderAuditWriter::disk_only().with_spill_dir(spill);
        assert_eq!(put_rows(rows, writer).await, Ok(()));
        // Nothing to write asks for nothing, not even a disk tier.
        let none = put_rows(Vec::new(), OrderAuditWriter::for_test).await;
        assert_eq!(none, Ok(()));
        let files: Vec<String> = std::fs::read_dir(&dir)
            .expect("spill folder")
            .map(|e| std::fs::read_to_string(e.expect("entry").path()).expect("rows"))
            .collect();
        assert_eq!(files.len(), 1);
        for i in 1..=3 {
            assert!(
                files[0].contains(&format!("order_id=position-{i}-NSE_FNO")),
                "{}",
                files[0]
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The figures reach the disk tier as they are, at both ends of the range.
    #[tokio::test]
    async fn test_record_order_audit_row_keeps_zero_and_extreme_figures() {
        let dir = std::env::temp_dir().join(format!("tv-order-figures-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for quantity in [0, 1, i64::MAX] {
            let mut row = owner_action_row(&OwnerActionNote {
                at_ist_nanos: 1,
                event: OrderAuditEvent::RiskHalt,
                request_id: String::new(),
                ok: true,
                detail: String::new(),
            });
            row.quantity = quantity;
            row.price = f64::NAN;
            let spill = dir.clone();
            let writer = move || OrderAuditWriter::disk_only().with_spill_dir(spill);
            assert_eq!(put_row(row, writer).await, Ok(()));
        }
        let kept: String = std::fs::read_dir(&dir)
            .expect("spill folder")
            .map(|e| std::fs::read_to_string(e.expect("entry").path()).expect("row"))
            .collect();
        for quantity in [
            "quantity=0i",
            "quantity=1i",
            "quantity=9223372036854775807i",
        ] {
            assert_eq!(kept.matches(quantity).count(), 1, "{quantity} in {kept}");
        }
        assert!(!kept.to_lowercase().contains("nan"), "{kept}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_record_owner_action_keeps_the_row_on_disk_when_the_database_is_down() {
        let dir = std::env::temp_dir().join(format!("tv-owner-audit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let spill = dir.clone();
        let cfg = QuestDbConfig {
            host: "127.0.0.1".to_string(),
            http_port: 1,
            pg_port: 1,
            ilp_port: 1,
        };
        let note = OwnerActionNote {
            at_ist_nanos: 1,
            event: OrderAuditEvent::OwnerStop,
            request_id: "r".into(),
            ok: true,
            detail: String::new(),
        };
        let kept = write_note(note.clone(), move || {
            OrderAuditWriter::new(&cfg).with_spill_dir(spill)
        })
        .await;
        assert!(kept, "the disk tier took it");
        assert!(std::fs::read_dir(&dir).is_ok_and(|d| d.count() > 0));
        // Neither the database nor a disk tier: told so, not hidden.
        assert!(!write_note(note, OrderAuditWriter::for_test).await);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
