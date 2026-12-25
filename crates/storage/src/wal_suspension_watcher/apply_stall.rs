//! Names a table whose WAL apply has stopped moving, however few transactions
//! wait (2026-12-24).
//!
//! [`super::WalLagTracker`] looks only above [`super::WAL_APPLY_LAG_MIN_TXN`]
//! (1,000 transactions), because its verdict arms the order-book shed. A small
//! table (orders, audit) may not write 1,000 transactions in a day, so if
//! QuestDB stops applying it without setting `suspended`, nothing named it.
//!
//! This tracker judges by TIME: transactions are waiting and `writerTxn` has
//! not moved for [`WAL_APPLY_STALL_POLLS`] checks in a row. One log line per
//! table per episode, log only: it feeds no shed, no gauge and no page.
//!
//! O(tables) per poll (about 50), once a minute, cold.

use std::collections::BTreeMap;

use tickvault_common::error_code::ErrorCode;
use tickvault_common::sanitize::capture_rest_error_body;
use tracing::{info, warn};

use super::{MAX_LAG_TRACKED_TABLES, WalTableRow};

/// Checks in a row (one a minute) with transactions waiting and `writerTxn`
/// unmoved before the table is named.
pub const WAL_APPLY_STALL_POLLS: u32 = 5;

/// Local `/metrics` only: tables named, once per episode.
pub const WAL_APPLY_STALLED_COUNTER: &str = "tv_questdb_wal_apply_not_moving_total";

/// A table named on this poll.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StalledTable {
    /// The table.
    pub name: String,
    /// Transactions waiting now.
    pub waiting_txns: i64,
    /// The `writerTxn` that has not moved.
    pub writer_txn: i64,
}

#[derive(Debug, Clone, Copy)]
struct StallState {
    writer_txn: i64,
    unmoved_polls: u32,
    reported: bool,
}

/// What one poll changed.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct StallDelta {
    /// Tables that crossed the limit on this poll.
    pub stalled: Vec<StalledTable>,
    /// Tables named earlier that move again (or caught up).
    pub moving_again: Vec<String>,
}

/// Per-table "is apply moving?" state. Pure: no I/O and no clock.
#[derive(Debug, Default)]
pub struct WalApplyStallTracker {
    state: BTreeMap<String, StallState>,
}

impl WalApplyStallTracker {
    /// Nothing tracked yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds one successful poll. `complete` is false when a row failed to
    /// parse: a table missing from such a poll keeps its state, because
    /// silence is not a report.
    ///
    /// A suspended table is dropped without a word (WAL-SUSPEND-01 names it),
    /// and one with either number missing keeps its state: unknown is neither
    /// stuck nor moving. Only a table seen caught up, or with a new
    /// `writerTxn`, is reported as moving again.
    pub fn observe(&mut self, rows: &[WalTableRow], complete: bool) -> StallDelta {
        let mut delta = StallDelta::default();
        if complete {
            let present: std::collections::HashSet<&str> =
                rows.iter().map(|r| r.name.as_str()).collect();
            self.state.retain(|name, _| present.contains(name.as_str()));
        }
        for row in rows {
            if row.suspended {
                self.state.remove(&row.name);
                continue;
            }
            let (Some(sequencer_txn), Some(writer_txn)) = (row.sequencer_txn, row.writer_txn)
            else {
                continue;
            };
            let waiting_txns = sequencer_txn.saturating_sub(writer_txn);
            if waiting_txns <= 0 {
                if self.state.remove(&row.name).is_some_and(|s| s.reported) {
                    delta.moving_again.push(row.name.clone());
                }
                continue;
            }
            if !self.state.contains_key(&row.name) && self.state.len() >= MAX_LAG_TRACKED_TABLES {
                continue;
            }
            let entry = self.state.entry(row.name.clone()).or_insert(StallState {
                writer_txn,
                unmoved_polls: 0,
                reported: false,
            });
            if entry.writer_txn != writer_txn {
                if entry.reported {
                    delta.moving_again.push(row.name.clone());
                }
                *entry = StallState {
                    writer_txn,
                    unmoved_polls: 1,
                    reported: false,
                };
                continue;
            }
            // The poll that first saw this `writerTxn` counts as one, so more
            // than the limit means that many checks found it unmoved.
            entry.unmoved_polls = entry.unmoved_polls.saturating_add(1);
            if entry.unmoved_polls > WAL_APPLY_STALL_POLLS && !entry.reported {
                entry.reported = true;
                delta.stalled.push(StalledTable {
                    name: row.name.clone(),
                    waiting_txns,
                    writer_txn,
                });
            }
        }
        delta
    }
}

/// Logs one poll's result: one coded `warn!` per table per episode and one
/// `info!` when it moves again.
pub fn log_stall_delta(delta: &StallDelta) {
    for table in &delta.stalled {
        metrics::counter!(WAL_APPLY_STALLED_COUNTER).increment(1);
        warn!(
            code = ErrorCode::WalSuspend01TableSuspended.code_str(),
            source = "apply_not_moving",
            table = %capture_rest_error_body(&table.name),
            waiting_txns = table.waiting_txns,
            writer_txn = table.writer_txn,
            checks = WAL_APPLY_STALL_POLLS,
            "QuestDB has not applied anything to this table for {WAL_APPLY_STALL_POLLS} \
             checks in a row while transactions wait. It is NOT flagged `suspended`. \
             Check the disk and the QuestDB log. Runbook: \
             docs/error-runbooks/wal-suspension-error-codes.md"
        );
    }
    for name in &delta.moving_again {
        info!(
            table = %capture_rest_error_body(name),
            "QuestDB is applying this table again"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn row(name: &str, seq: i64, writer: i64) -> WalTableRow {
        WalTableRow {
            name: name.to_string(),
            suspended: false,
            writer_txn: Some(writer),
            sequencer_txn: Some(seq),
            error_tag: None,
            error_message: None,
        }
    }

    #[test]
    fn test_observe_names_a_small_stuck_table_once() {
        let mut t = WalApplyStallTracker::new();
        for poll in 0..WAL_APPLY_STALL_POLLS {
            let d = t.observe(&[row("order_audit", 12, 10)], true);
            assert!(d.stalled.is_empty(), "poll {poll}: too early");
        }
        let d = t.observe(&[row("order_audit", 13, 10)], true);
        assert_eq!(
            d.stalled,
            vec![StalledTable {
                name: "order_audit".to_string(),
                waiting_txns: 3,
                writer_txn: 10,
            }]
        );
        for _ in 0..50 {
            assert_eq!(
                t.observe(&[row("order_audit", 20, 10)], true),
                StallDelta::default(),
                "one line per episode"
            );
        }
        let d = t.observe(&[row("order_audit", 20, 11)], true);
        assert_eq!(d.moving_again, vec!["order_audit".to_string()]);
    }

    #[test]
    fn test_log_stall_delta_accepts_every_shape_no_panic() {
        log_stall_delta(&StallDelta::default());
        log_stall_delta(&StallDelta {
            stalled: vec![StalledTable {
                name: "t".to_string(),
                waiting_txns: 1,
                writer_txn: 0,
            }],
            moving_again: vec!["u".to_string()],
        });
    }

    #[test]
    fn a_suspended_or_unreadable_table_is_never_named() {
        let mut t = WalApplyStallTracker::new();
        for _ in 0..20 {
            let mut suspended = row("ticks", 100, 1);
            suspended.suspended = true;
            let mut unreadable = row("candles_1m", 100, 1);
            unreadable.writer_txn = None;
            assert_eq!(
                t.observe(&[suspended, unreadable], true),
                StallDelta::default()
            );
        }
    }

    /// A named table that QuestDB then marks suspended has not started to
    /// move, and neither has one whose numbers went missing for a check.
    #[test]
    fn test_regression_suspended_or_unreadable_is_never_reported_as_moving_again() {
        let named = || {
            let mut t = WalApplyStallTracker::new();
            for _ in 0..WAL_APPLY_STALL_POLLS {
                let _ = t.observe(&[row("pnl_audit", 12, 10)], true);
            }
            assert_eq!(
                t.observe(&[row("pnl_audit", 12, 10)], true).stalled.len(),
                1
            );
            t
        };
        let mut suspended = row("pnl_audit", 12, 10);
        suspended.suspended = true;
        assert_eq!(named().observe(&[suspended], true), StallDelta::default());

        let mut unreadable = row("pnl_audit", 12, 10);
        unreadable.sequencer_txn = None;
        let mut t = named();
        assert_eq!(t.observe(&[unreadable], true), StallDelta::default());
        assert_eq!(
            t.observe(&[row("pnl_audit", 12, 10)], true),
            StallDelta::default(),
            "still the same episode"
        );
        assert_eq!(
            t.observe(&[row("pnl_audit", 12, 12)], true).moving_again,
            vec!["pnl_audit".to_string()]
        );
    }

    #[test]
    fn a_partial_poll_keeps_the_count_and_a_complete_one_drops_a_gone_table() {
        let mut t = WalApplyStallTracker::new();
        for _ in 0..WAL_APPLY_STALL_POLLS {
            let _ = t.observe(&[row("pnl_audit", 2, 1)], true);
        }
        let _ = t.observe(&[], false);
        assert_eq!(t.observe(&[row("pnl_audit", 2, 1)], true).stalled.len(), 1);
        let _ = t.observe(&[row("ticks", 1, 1)], true);
        assert!(t.state.is_empty(), "a dropped table is forgotten");
    }

    proptest! {
        /// Tables with very few transactions, random apply progress: a table
        /// is named exactly when it has stood still, with work waiting, for
        /// more than the limit of consecutive polls, and once per such run.
        #[test]
        fn proptest_observe_matches_a_simple_model(
            steps in prop::collection::vec((0i64..3, 0i64..3), 1..200)
        ) {
            let (mut seq, mut writer) = (0i64, 0i64);
            let mut t = WalApplyStallTracker::new();
            let mut still: Option<(i64, u32)> = None;
            for (commit, apply) in steps {
                seq += commit;
                writer = (writer + apply).min(seq);
                still = if seq == writer {
                    None
                } else {
                    match still {
                        Some((at, n)) if at == writer => Some((at, n + 1)),
                        _ => Some((writer, 0)),
                    }
                };
                let expected = still.is_some_and(|(_, n)| n == WAL_APPLY_STALL_POLLS);
                let d = t.observe(&[row("order_audit", seq, writer)], true);
                prop_assert_eq!(!d.stalled.is_empty(), expected);
            }
        }
    }
}
