//! The order-update line's current outage: which close row opens it, and how
//! long the line was dark.
//!
//! Same rule as the price lines (`pool_supervisor/outage_rows.rs`): the first
//! close since the last connection is the `disconnected` row, and every failed
//! try after it is `outage_continued`, so ten failed tries read as one drop.
//! The row that brings the line back carries the seconds since that first
//! close; it used to say 0 whatever had happened.
//!
//! 2026-12-24: an answered dial is not a come-back. Dhan refuses a login only
//! after it, so each refused login was stored as one healed drop. The outage
//! now stays open until the session is proven ([`ConnectRow`]).

use std::time::Duration;

use tickvault_common::ws_event_types::{WsEventAuditRow, WsEventKind};
use tokio::time::Instant;

/// The open outage, if there is one.
#[derive(Debug, Default)]
pub(super) struct OrderOutage {
    /// The first close since the last connection.
    dark_since: Option<Instant>,
    /// The outage already has its in-market `disconnected` row.
    counted_in_market: bool,
    /// When the current session's dial was answered.
    dialed_at: Option<Instant>,
}

impl OrderOutage {
    /// The kind of this close's row. An outage that began off-hours and is
    /// still failing in market hours is a market-hours drop, so it gets one
    /// `disconnected` row then as well.
    pub(super) fn next_close_kind(&mut self, within_hours: bool) -> WsEventKind {
        self.dialed_at = None;
        let first = self.dark_since.is_none();
        if first {
            self.dark_since = Some(Instant::now());
        }
        if within_hours && !std::mem::replace(&mut self.counted_in_market, true) {
            WsEventKind::Disconnected
        } else if first {
            WsEventKind::DisconnectedOffHours
        } else {
            WsEventKind::OutageContinued
        }
    }

    /// The dial was answered. The outage stays open: the login is not proven.
    pub(super) fn dialed(&mut self) {
        self.dialed_at = Some(Instant::now());
    }

    /// How long ago the current session's dial was answered.
    fn up_for(&self) -> Duration {
        self.dialed_at.map_or(Duration::ZERO, |at| at.elapsed())
    }

    /// The line is proven up: ends the outage and returns the whole seconds it
    /// was dark, up to the answered dial; 0 when it was not down.
    pub(super) fn connected(&mut self) -> u64 {
        let ended = std::mem::take(self);
        let back_at = ended.dialed_at.unwrap_or_else(Instant::now);
        ended
            .dark_since
            .map_or(Duration::ZERO, |since| {
                back_at.saturating_duration_since(since)
            })
            .as_secs()
    }
}

/// One session's come-back row, written once and only when the login is proven:
/// the first readable order frame, or the 60 s stability window (Dhan sends no
/// login answer, and an idle day sends no order). O(1), once per session.
pub(super) struct ConnectRow<'a> {
    outage: &'a mut OrderOutage,
    ws_audit_tx: Option<&'a tokio::sync::mpsc::Sender<WsEventAuditRow>>,
    failures_before_attempt: u32,
    written: bool,
}

impl<'a> ConnectRow<'a> {
    pub(super) fn new(
        outage: &'a mut OrderOutage,
        ws_audit_tx: Option<&'a tokio::sync::mpsc::Sender<WsEventAuditRow>>,
        failures_before_attempt: u32,
    ) -> Self {
        Self {
            outage,
            ws_audit_tx,
            failures_before_attempt,
            written: false,
        }
    }

    /// Ends the outage and writes the row, dated at the answered dial.
    pub(super) fn write_once(&mut self) {
        if std::mem::replace(&mut self.written, true) {
            return;
        }
        let up_for = self.outage.up_for();
        let down_secs = self.outage.connected();
        super::emit_connect_row(
            self.ws_audit_tx,
            self.failures_before_attempt,
            down_secs,
            up_for,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn test_next_close_kind_opens_once_and_connected_returns_the_dark_seconds() {
        let mut outage = OrderOutage::default();
        assert_eq!(outage.connected(), 0, "a first connect was never down");
        assert_eq!(outage.next_close_kind(true), WsEventKind::Disconnected);
        for _ in 0..10 {
            tokio::time::sleep(Duration::from_secs(9)).await;
            assert_eq!(outage.next_close_kind(true), WsEventKind::OutageContinued);
        }
        tokio::time::sleep(Duration::from_millis(5_900)).await;
        assert_eq!(
            outage.connected(),
            95,
            "from the first close, whole seconds"
        );
        assert_eq!(outage.connected(), 0, "said once");
        assert_eq!(outage.next_close_kind(true), WsEventKind::Disconnected);
    }

    /// An answered dial ends nothing: refused logins stay one outage, and the
    /// proven one is dated at its dial, without the time the proof took.
    #[tokio::test(start_paused = true)]
    async fn test_dialed_keeps_the_outage_open_until_write_once() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let mut outage = OrderOutage::default();
        assert_eq!(outage.next_close_kind(true), WsEventKind::Disconnected);
        for _ in 0..4 {
            tokio::time::sleep(Duration::from_secs(10)).await;
            outage.dialed();
            let refused = ConnectRow::new(&mut outage, Some(&tx), 1);
            assert!(!refused.written, "a refused login proves nothing");
            assert_eq!(outage.next_close_kind(true), WsEventKind::OutageContinued);
        }
        assert!(rx.try_recv().is_err(), "no come-back was proven");
        tokio::time::sleep(Duration::from_secs(10)).await;
        outage.dialed();
        let mut row = ConnectRow::new(&mut outage, Some(&tx), 5);
        tokio::time::sleep(Duration::from_secs(60)).await;
        row.write_once();
        row.write_once();
        let back = rx.try_recv().expect("the proven session writes its row");
        assert_eq!(back.event_kind, WsEventKind::Reconnected);
        assert_eq!((back.down_secs, back.attempts), (50, 5));
        assert!(rx.try_recv().is_err(), "written once");
        assert_eq!(outage.next_close_kind(true), WsEventKind::Disconnected);
    }

    #[tokio::test(start_paused = true)]
    async fn test_next_close_kind_counts_an_off_hours_outage_once_when_the_market_opens() {
        let mut outage = OrderOutage::default();
        let kinds: Vec<WsEventKind> = [false, false, true, true, false]
            .into_iter()
            .map(|within_hours| outage.next_close_kind(within_hours))
            .collect();
        assert_eq!(
            kinds,
            vec![
                WsEventKind::DisconnectedOffHours,
                WsEventKind::OutageContinued,
                WsEventKind::Disconnected,
                WsEventKind::OutageContinued,
                WsEventKind::OutageContinued,
            ]
        );
    }
}
