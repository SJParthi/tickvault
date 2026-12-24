//! Every order of drops, retries, come-backs and stops on 32 lines, with the
//! clock allowed to jump back, against a plain model: one gap row per outage,
//! starting at its first drop, never a negative length.

use proptest::prelude::*;
use tickvault_common::ws_event_types::WsEventKind;
use tickvault_core::websocket::pool_budget::DhanEndpointType;
use tickvault_core::websocket::pool_supervisor::{ParkReason, WsLifecycleEvent};

use super::{GAP_SLOTS, GapStep, GapTracker};

const SEC: i64 = 1_000_000_000;
const T0: i64 = 1_790_000_000 * SEC;

/// `(line, what happened, seconds the clock moved)`.
type Step = (u8, u8, i64);

const STOP_ALL: u8 = 8;

fn event(line: u8, what: u8) -> WsLifecycleEvent {
    let (kind, reason) = match what {
        0 => (WsEventKind::Disconnected, "eof"),
        1 => (WsEventKind::DisconnectedOffHours, "eof"),
        2 => (WsEventKind::OutageContinued, "eof"),
        3 => (WsEventKind::DialFailed, "dial_failed"),
        4 => (WsEventKind::Connected, "subscribe_acked"),
        5 => (WsEventKind::Reconnected, "subscribe_acked"),
        6 => (WsEventKind::Disconnected, ParkReason::Shutdown.as_str()),
        _ => (WsEventKind::DialStarted, "dial"),
    };
    WsLifecycleEvent {
        endpoint: DhanEndpointType::MainFeed,
        connection_index: line,
        kind,
        reason,
        dhan_code: None,
        instruments_held: 1,
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn proptest_gap_tracker_writes_one_row_per_outage_from_its_first_drop(
        // Lines 32 and 33 do not exist and must change nothing.
        steps in proptest::collection::vec((0_u8..34, 0_u8..=STOP_ALL, -5_i64..120), 1..400),
    ) {
        let mut tracker = GapTracker::new();
        // Per line: the first drop and the failed retries since.
        let mut model: [Option<(i64, i64)>; GAP_SLOTS] = [None; GAP_SLOTS];
        let mut now = T0;
        let steps: Vec<Step> = steps;
        for (line, what, moved) in steps {
            now += moved * SEC;
            if what == STOP_ALL {
                let mut rows = Vec::new();
                let closed = tracker.close_all(now, |row| rows.push(row));
                let expected: Vec<(i64, i64, i64)> = model
                    .iter_mut()
                    .zip(0_i64..)
                    .filter_map(|(open, i)| open.take().map(|(start, tries)| (i, start, tries)))
                    .collect();
                let written: Vec<(i64, i64, i64)> = rows
                    .iter()
                    .map(|r| (r.connection_index, r.gap_start_ist_nanos, r.attempts))
                    .collect();
                prop_assert_eq!(closed, expected.len());
                prop_assert_eq!(written, expected);
                for row in rows {
                    prop_assert!(row.open_at_shutdown && row.down_secs() >= 0);
                }
                continue;
            }
            let step = tracker.on_event(&event(line, what), now);
            let Some(open) = model.get_mut(usize::from(line)) else {
                prop_assert_eq!(step, GapStep::default());
                continue;
            };
            let came_back = matches!(what, 4 | 5).then(|| open.take()).flatten();
            if what <= 2 && open.is_none() {
                *open = Some((now, 0));
            } else if what == 3
                && let Some((_, tries)) = open.as_mut()
            {
                *tries += 1;
            }
            let Some((start, tries)) = came_back else {
                prop_assert_eq!(step, GapStep::default());
                continue;
            };
            let Some(row) = step.closed else {
                return Err(TestCaseError::fail("a come-back must close its outage"));
            };
            prop_assert_eq!(row.connection_index, i64::from(line));
            prop_assert_eq!(row.gap_start_ist_nanos, start);
            prop_assert_eq!(row.gap_end_ist_nanos, now);
            prop_assert_eq!((row.attempts, step.attempts), (tries, tries));
            prop_assert_eq!(step.down_secs, row.down_secs());
            prop_assert_eq!(row.down_secs(), ((now - start) / SEC).max(0));
            prop_assert!(!row.open_at_shutdown);
        }
    }
}
