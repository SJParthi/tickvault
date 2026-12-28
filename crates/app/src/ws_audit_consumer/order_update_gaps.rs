//! The order-update line's rows in `feed_gap_audit` (2026-12-24).
//!
//! The price lines have written one gap row per drop since 2026-10-02; the
//! order line wrote none, so the gap count on the health page left it out.
//! The order line already reports every close and connect as a
//! `ws_event_audit` row, so its gaps are read from those rows here.
//!
//! Only a drop in market hours is a gap: off-hours Dhan closes this idle line
//! by itself and the app sleeps until the next open. A drop that never came
//! back before that sleep ends at the session close.
//!
//! **Honest limit:** the order line sends no event when the process stops, so
//! a gap still open then has no gap row (its `disconnected` row stays).

use tickvault_common::disconnect_cause::classify_disconnect_cause;
use tickvault_common::ws_event_types::{WsEventAuditRow, WsEventKind, WsType};
use tickvault_storage::feed_gap_audit_persistence::FeedGapRow;
use tokio::sync::mpsc::Sender;

use super::quiet_time::{quiet_secs, session_of};

const NANOS_PER_DAY: i64 = 86_400 * 1_000_000_000;

/// The order line's open gap: when it started, why, and the failed tries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct OpenOrderGap {
    start_ist_nanos: i64,
    reason: &'static str,
    failed_tries: i64,
}

/// Turns the order line's lifecycle rows into gap rows.
#[derive(Debug)]
pub(crate) struct OrderUpdateGaps {
    open: Option<OpenOrderGap>,
    tx: Sender<FeedGapRow>,
}

impl OrderUpdateGaps {
    /// Starts the gap writer.
    #[must_use]
    // TEST-EXEMPT: spawn wrapper, needs a live QuestDB; its logic is `on_row`, tested below.
    pub(crate) fn spawn(questdb_cfg: tickvault_common::config::QuestDbConfig) -> Self {
        Self {
            open: None,
            tx: super::spawn_feed_gap_audit_consumer(questdb_cfg),
        }
    }

    /// Feeds one lifecycle row; a connect that ends a gap hands its row to
    /// the writer (never waits). O(1), a few times a day.
    pub(crate) fn on_row(&mut self, row: &WsEventAuditRow) {
        if let Some(gap) = step(&mut self.open, row) {
            super::forward_gap_row(&self.tx, gap);
        }
    }
}

/// Why the line closed, from a fixed set (never the transport's own text).
fn close_reason(row: &WsEventAuditRow) -> &'static str {
    if row.source == "clean close" {
        "clean_close"
    } else {
        classify_disconnect_cause(&row.reason, None).label()
    }
}

/// `gap` as its row, ending at `end_ist_nanos`. `row` is the lifecycle row
/// that ended it.
fn gap_row(gap: OpenOrderGap, end_ist_nanos: i64, row: &WsEventAuditRow) -> FeedGapRow {
    FeedGapRow {
        gap_start_ist_nanos: gap.start_ist_nanos,
        gap_end_ist_nanos: end_ist_nanos,
        feed: row.feed,
        ws_type: WsType::OrderUpdate,
        connection_index: row.connection_index,
        reason: gap.reason,
        dhan_code: row.dhan_code,
        instruments_held: 0,
        attempts: gap.failed_tries,
        open_at_shutdown: false,
        // Not measured on this socket: orders are rare, so quiet is normal.
        silent_secs: None,
    }
}

/// The line gave up until the next open with `gap` never closed: the row runs
/// to the close of the session it dropped in. `None` when none of that session
/// was lost. Pure, O(1).
fn gap_at_sleep(gap: OpenOrderGap, row: &WsEventAuditRow) -> Option<FeedGapRow> {
    let start = gap.start_ist_nanos;
    let session = session_of(start)?;
    let close = start
        .saturating_sub(start.rem_euclid(NANOS_PER_DAY))
        .saturating_add(session.1);
    let end = row.event_ts_ist_nanos.min(close);
    let lost = quiet_secs(Some(start), end, Some(session))?;
    (lost > 0).then(|| gap_row(gap, end, row))
}

/// Moves the open gap by one lifecycle row and returns the gap it closed.
fn step(open: &mut Option<OpenOrderGap>, row: &WsEventAuditRow) -> Option<FeedGapRow> {
    match row.event_kind {
        WsEventKind::Disconnected => {
            *open = Some(OpenOrderGap {
                start_ist_nanos: row.event_ts_ist_nanos,
                reason: close_reason(row),
                failed_tries: 0,
            });
            None
        }
        WsEventKind::OutageContinued => {
            if let Some(gap) = open.as_mut() {
                gap.failed_tries = gap.failed_tries.saturating_add(1);
            }
            None
        }
        WsEventKind::Connected | WsEventKind::Reconnected => open
            .take()
            .map(|gap| gap_row(gap, row.event_ts_ist_nanos, row)),
        // The sleep to the next open ends the outage without a reconnect.
        WsEventKind::SleepEntered => open.take().and_then(|gap| gap_at_sleep(gap, row)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tickvault_common::ws_event_types::{WS_EVENT_NO_DHAN_CODE, WsSubscriptionDetail};

    const START_NANOS: i64 = 1_798_000_000_000_000_000;
    const NANOS_PER_SEC: i64 = 1_000_000_000;

    fn row(secs: i64, event_kind: WsEventKind) -> WsEventAuditRow {
        WsEventAuditRow {
            event_ts_ist_nanos: START_NANOS + secs * NANOS_PER_SEC,
            trading_date_ist_nanos: 0,
            feed: tickvault_common::feed::Feed::Dhan,
            ws_type: WsType::OrderUpdate,
            connection_index: 0,
            pool_size: 1,
            event_kind,
            source: "x".to_string(),
            reason: "connection reset by peer".to_string(),
            dhan_code: WS_EVENT_NO_DHAN_CODE,
            down_secs: 0,
            attempts: 0,
            market_hours: true,
            subscription: WsSubscriptionDetail::NONE,
        }
    }

    fn tracker() -> (OrderUpdateGaps, tokio::sync::mpsc::Receiver<FeedGapRow>) {
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        (OrderUpdateGaps { open: None, tx }, rx)
    }

    #[test]
    fn test_on_row_writes_one_gap_row_per_order_line_outage() {
        let (mut gaps, mut rx) = tracker();
        for (secs, kind) in [
            (0, WsEventKind::Connected),
            (10, WsEventKind::Disconnected),
            (11, WsEventKind::OutageContinued),
            (13, WsEventKind::OutageContinued),
        ] {
            gaps.on_row(&row(secs, kind));
            assert!(rx.try_recv().is_err(), "no gap ends at {kind:?}");
        }
        gaps.on_row(&row(52, WsEventKind::Reconnected));
        let gap = rx.try_recv().expect("the reconnect ends the gap");
        assert_eq!(gap.gap_start_ist_nanos, START_NANOS + 10 * NANOS_PER_SEC);
        assert_eq!(gap.down_secs(), 42);
        assert_eq!(gap.attempts, 2);
        assert_eq!(gap.ws_type, WsType::OrderUpdate);
        assert_eq!(gap.reason, "Dhan or network");
        gaps.on_row(&row(53, WsEventKind::Connected));
        assert!(rx.try_recv().is_err(), "a gap is written once");
    }

    /// The line dropped at 14:00 and never came back: the app gave up after
    /// Choice B MCX close (23:59 winter on 2026-11-12) and slept, and the
    /// outage clamps to the 23:59 MCX persist end rather than past it.
    #[test]
    fn test_regression_on_row_writes_a_drop_that_lasted_to_the_sleep() {
        // Thu 2026-11-12 14:00:00 IST (winter: MCX persist end is 23:59:00 = 86_340 s,
        // i.e. 35_940 s after 14:00:00).
        const DROP: i64 = 1_794_492_000 * NANOS_PER_SEC;
        let at = |secs: i64, kind| WsEventAuditRow {
            event_ts_ist_nanos: DROP + secs * NANOS_PER_SEC,
            ..row(0, kind)
        };
        let (mut gaps, mut rx) = tracker();
        gaps.on_row(&at(0, WsEventKind::Disconnected));
        gaps.on_row(&at(60, WsEventKind::OutageContinued));
        gaps.on_row(&at(35_960, WsEventKind::OutageContinued));
        gaps.on_row(&at(35_970, WsEventKind::SleepEntered));
        let gap = rx.try_recv().expect("the outage has a row");
        assert_eq!(gap.gap_start_ist_nanos, DROP);
        assert_eq!(
            gap.down_secs(),
            35_940,
            "to the 23:59 Choice B MCX persist end, not to 23:59:30"
        );
        assert_eq!(gap.attempts, 2);
        gaps.on_row(&at(70_000, WsEventKind::Connected));
        assert!(rx.try_recv().is_err(), "a gap is written once");

        // Dropped after the 23:59 MCX close (23:59:10 -> 23:59:30): nothing of
        // the session was lost.
        gaps.on_row(&at(35_950, WsEventKind::Disconnected));
        gaps.on_row(&at(35_970, WsEventKind::SleepEntered));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn test_on_row_writes_no_gap_for_off_hours_closes_or_the_sleep_to_the_next_open() {
        let (mut gaps, mut rx) = tracker();
        for (secs, kind) in [
            (0, WsEventKind::DisconnectedOffHours),
            (1, WsEventKind::Reconnected),
            (2, WsEventKind::Disconnected),
            (3, WsEventKind::SleepEntered),
            (60_000, WsEventKind::SleepResumed),
            (60_001, WsEventKind::Connected),
        ] {
            gaps.on_row(&row(secs, kind));
        }
        assert!(rx.try_recv().is_err());
    }
}
