//! Socket audit rows the writer's channel had no room for go straight to disk
//! (2026-12-24). Until then such a row was counted and lost.
//!
//! The drain that `spawn_supervised_wal_suspension_watcher` starts for every
//! spill table writes them once QuestDB answers. Only the audit tasks call
//! this, never a socket's read task, and only after the 1,024-row channel
//! refused: one small file and two syncs per row, off the async worker.

use tickvault_common::error_code::ErrorCode;
use tickvault_common::ws_event_types::WsEventAuditRow;
use tickvault_core::websocket::audit_drop_latch::DropLatch;
use tickvault_storage::feed_gap_audit_persistence::{FeedGapAuditWriter, FeedGapRow};
use tickvault_storage::off_worker::off_worker;
use tickvault_storage::ws_event_audit_persistence::WsEventAuditWriter;
use tracing::error;

/// Open while rows are going to disk, so one full channel is one log line.
static WRITER_BEHIND: DropLatch = DropLatch::new();

/// Puts one `ws_event_audit` row on disk. `false`: the disk refused it too,
/// and the row is lost unless the caller keeps it.
pub(crate) fn save_event_row(row: &WsEventAuditRow) -> bool {
    let mut writer = WsEventAuditWriter::disk_only();
    let saved = writer.append_row(row).is_ok() && off_worker(|| writer.spill_pending());
    say_once(saved, "ws_event_audit");
    saved
}

/// Puts one `feed_gap_audit` row on disk; see [`save_event_row`].
pub(crate) fn save_gap_row(row: &FeedGapRow) -> bool {
    let mut writer = FeedGapAuditWriter::disk_only();
    let saved = writer.append_row(row).is_ok() && off_worker(|| writer.spill_pending());
    say_once(saved, "feed_gap_audit");
    saved
}

/// A row fitted the channel again: the next refusal is a new episode.
pub(super) fn note_row_fits() {
    let _closed = WRITER_BEHIND.on_ok();
}

fn say_once(saved: bool, table: &'static str) {
    if saved && WRITER_BEHIND.on_drop() {
        error!(
            code = ErrorCode::AuditWs01EventWriteFailed.code_str(),
            source = "socket_audit_row_straight_to_disk",
            table,
            "the socket audit writer is behind, so rows go straight to local disk; none \
             is lost, and they are written once QuestDB answers"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tickvault_common::ws_event_types::{WsEventKind, WsSubscriptionDetail, WsType};
    use tickvault_storage::audit_spill::AuditSpillTable;
    use tickvault_storage::tick_spill_replay::list_spill_files;

    /// Removes and counts the waiting files of `table` that hold `marker`.
    fn take_files_with(table: AuditSpillTable, marker: &str) -> usize {
        let mut found = 0;
        for path in list_spill_files(&table.default_dir()) {
            if std::fs::read_to_string(&path).is_ok_and(|body| body.contains(marker)) {
                let _ = std::fs::remove_file(&path);
                found += 1;
            }
        }
        found
    }

    #[test]
    fn test_save_event_row_puts_the_refused_row_on_disk() {
        const MARKER: &str = "connection_index=770017i";
        take_files_with(AuditSpillTable::WsEventAudit, MARKER);
        let row = WsEventAuditRow {
            event_ts_ist_nanos: 1_790_000_000_000_000_000,
            trading_date_ist_nanos: 1_789_948_800_000_000_000,
            feed: tickvault_common::feed::Feed::Dhan,
            ws_type: WsType::OrderUpdate,
            connection_index: 770_017,
            pool_size: 1,
            event_kind: WsEventKind::Disconnected,
            source: "x".to_string(),
            reason: "y".to_string(),
            dhan_code: -1,
            down_secs: 0,
            attempts: 0,
            market_hours: true,
            subscription: WsSubscriptionDetail::NONE,
        };
        assert!(save_event_row(&row));
        assert_eq!(take_files_with(AuditSpillTable::WsEventAudit, MARKER), 1);
    }

    /// A gap row the full channel refused used to be counted and lost.
    #[test]
    fn test_regression_save_gap_row_keeps_a_row_the_full_channel_refused() {
        const MARKER: &str = "connection_index=770018i";
        take_files_with(AuditSpillTable::FeedGapAudit, MARKER);
        let row = FeedGapRow {
            gap_start_ist_nanos: 1_790_000_000_000_000_000,
            gap_end_ist_nanos: 1_790_000_042_000_000_000,
            feed: tickvault_common::feed::Feed::Dhan,
            ws_type: WsType::MainFeed,
            connection_index: 770_018,
            reason: "transport_error",
            dhan_code: -1,
            instruments_held: 1,
            attempts: 0,
            open_at_shutdown: false,
            silent_secs: None,
        };
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        super::super::forward_gap_row(&tx, row);
        assert_eq!(take_files_with(AuditSpillTable::FeedGapAudit, MARKER), 0);
        super::super::forward_gap_row(&tx, row);
        assert_eq!(take_files_with(AuditSpillTable::FeedGapAudit, MARKER), 1);
        assert!(save_gap_row(&row));
        assert_eq!(take_files_with(AuditSpillTable::FeedGapAudit, MARKER), 1);
    }
}
