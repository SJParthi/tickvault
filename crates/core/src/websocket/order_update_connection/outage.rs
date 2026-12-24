//! The order-update line's current outage: which close row opens it, and how
//! long the line was dark.
//!
//! Same rule as the price lines (`pool_supervisor/outage_rows.rs`): the first
//! close since the last connection is the `disconnected` row, and every failed
//! try after it is `outage_continued`, so ten failed tries read as one drop.
//! The row that brings the line back carries the seconds since that first
//! close; it used to say 0 whatever had happened.

use std::time::Duration;

use tickvault_common::ws_event_types::WsEventKind;
use tokio::time::Instant;

/// The open outage, if there is one.
#[derive(Debug, Default)]
pub(super) struct OrderOutage {
    /// The first close since the last connection.
    dark_since: Option<Instant>,
    /// The outage already has its in-market `disconnected` row.
    counted_in_market: bool,
}

impl OrderOutage {
    /// The kind of this close's row. An outage that began off-hours and is
    /// still failing in market hours is a market-hours drop, so it gets one
    /// `disconnected` row then as well.
    pub(super) fn next_close_kind(&mut self, within_hours: bool) -> WsEventKind {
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

    /// The line is up again: ends the outage and returns the whole seconds it
    /// was dark, 0 when it was not down.
    pub(super) fn connected(&mut self) -> u64 {
        let ended = std::mem::take(self);
        ended
            .dark_since
            .map_or(Duration::ZERO, |since| since.elapsed())
            .as_secs()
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
