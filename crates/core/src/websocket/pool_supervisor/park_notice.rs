//! What the park error tells the operator, per reason (2026-12-24).
//!
//! Until then every park said only a process restart brings the socket back.
//! That is false for a market-data socket closed with 805 (too many
//! connections): since 2 October 2026 the app redials those by itself, one at
//! a time, through the overflow probe.

use super::{DhanEndpointType, OverflowEpisodeKind, ParkReason};

/// The park line for `reason` on an `endpoint` socket. O(1), cold.
///
/// It does not read the probe's state, so the 805 lines say what happens both
/// while tests are left and once they are used up.
pub(super) const fn park_notice(reason: ParkReason, endpoint: DhanEndpointType) -> &'static str {
    match (reason, OverflowEpisodeKind::for_endpoint(endpoint)) {
        (ParkReason::PoolOverflow, Some(OverflowEpisodeKind::MainFeed)) => {
            "a Dhan live-feed socket is PARKED after 805 (too many connections) and carries no \
             data while it waits. While tests are left, the app redials by itself: in market \
             hours, one parked main-feed socket as a test, 5 minutes after the 805, then after \
             10 and 20 more minutes if a test fails, and the rest one at a time once a test \
             passes. A restart is needed only when all 3 tests are used up (the overflow probe \
             line then says down_for_session)"
        }
        (ParkReason::PoolOverflow, Some(OverflowEpisodeKind::Depth)) => {
            "a Dhan live-feed socket is PARKED after 805 (too many connections) and carries no \
             data while it waits. While tests are left, the app redials by itself: in market \
             hours, once the main feed is settled, one parked depth socket as a test, after 5 \
             minutes and then up to 30 minutes apart, and the rest one at a time once a test \
             passes. A restart is needed only when all 6 tests are used up (the overflow probe \
             line then says down_for_session)"
        }
        _ => {
            "a Dhan live-feed socket has PARKED PERMANENTLY and will not dial again this \
             session — the pool is now carrying fewer connections than it was planned for, \
             and this one only returns on a process restart"
        }
    }
}
