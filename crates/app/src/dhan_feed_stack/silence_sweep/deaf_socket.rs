//! One page when a main-feed socket of ours goes deaf (audit 2026-12-24; paged
//! since 2026-12-25, noise lock §2.26 row 2).
//!
//! The silent-instrument page counts instruments, and an option that has
//! ticked is never counted (its cadence is floored at 60 s, so it reads as
//! sparse). A main-feed socket carrying only options could therefore stop
//! delivering at 11:00 and leave no line at all: the lane gauge stays fresh
//! from the other sockets, and the worst-socket gauge is read by no alarm.
//!
//! This names the socket once per outage: a main-feed one at `error!`, which
//! the `RISK-GAP-03` filter pages on the live-feed alarm, a depth-20 one at
//! `warn!`, which it does not. An outage ends only when the socket delivers a
//! frame: a market halt, a redial or a subscribe answer inside it does not page
//! it again. Coming back is an `info!`, never a page.
//!
//! Depth-200 is left out: one contract per socket, so quiet is normal there.
//!
//! Limits: a socket parked for good has its own page and gets this one ten
//! minutes later too, because its contracts are dark. The state is in memory,
//! so a restart inside an outage can page it once more.

use std::sync::atomic::Ordering;

use tickvault_common::constants::IST_UTC_OFFSET_SECONDS_I64;
use tickvault_common::error_code::ErrorCode;
use tickvault_core::websocket::pool_budget::MAX_TOTAL_DHAN_CONNECTIONS;
use tickvault_core::websocket::pool_supervisor::{last_frame_wall_ms, subscribed_wall_ms};
use tracing::{error, info, warn};

use super::super::{DhanEndpointType, PER_CONN_LAST_TICK_MILLIS, endpoint_for_slot};

/// Quiet this long, a main-feed socket pages and a depth-20 one is logged. The
/// removed deaf-socket alarm used the same 600 s, twice the 300 s fallback
/// redial.
const DEAF_SOCKET_SECS: i64 = 600;

const SLOTS: usize = MAX_TOTAL_DHAN_CONNECTIONS as usize;

const _: () = assert!(SLOTS <= u32::BITS as usize, "one bit per slot");

/// What the registers say about one slot, UTC epoch ms.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct SlotReading {
    /// Its last frame, 0 when it never delivered one.
    last: i64,
    /// Its last subscribe answer, `None` when it never subscribed.
    subscribed: Option<i64>,
}

/// The watch on the sockets, stopped by the pager outside the session and in
/// a market halt, when quiet says nothing about a socket.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct DeafSockets {
    /// Sockets already named in their present outage, one bit per slot.
    named: u32,
    /// Each named slot's last frame when it was named: a different one ends the
    /// outage.
    last_when_named: [i64; SLOTS],
    /// When this watch began (UTC epoch ms). Quiet time before it never
    /// counts: not the pre-open, not the hours before a Muhurat evening, not
    /// a halt.
    pub(super) watch_from: Option<i64>,
    /// Since when each slot owes frames in this watch, 0 until it is seen
    /// subscribed. Set once: a socket that never delivers is redialled every
    /// 300 s, and counting from the newest subscribe answer would keep it
    /// under the limit for good.
    owes_from: [i64; SLOTS],
    /// IST day of the last sweep. A new day starts clean.
    day: Option<i64>,
}

impl DeafSockets {
    /// Judges every slot at `now_millis`. O(slots), no allocation; once per
    /// finished 30 s sweep, inside the session gate.
    pub(super) fn observe(&mut self, now_millis: u64) {
        let now = i64::try_from(now_millis).unwrap_or(i64::MAX);
        self.observe_with(now, |slot| {
            // The drain stamps a frame that carried a tick, the socket's read
            // task any frame at all: either one is a delivery.
            let ticked = PER_CONN_LAST_TICK_MILLIS
                .get(usize::from(slot))
                .map_or(0, |last| last.load(Ordering::Relaxed));
            SlotReading {
                last: ticked.max(last_frame_wall_ms(slot).unwrap_or(0)),
                subscribed: subscribed_wall_ms(slot),
            }
        });
    }

    /// Stops the watch: outside the session, or in a market halt. The time
    /// until it starts again counts for no socket, and an outage already named
    /// stays named.
    pub(super) fn pause(&mut self) {
        if self.named == 0 {
            *self = Self::default();
        } else {
            self.watch_from = None;
            self.owes_from = [0; SLOTS];
        }
    }

    /// [`Self::observe`] with each slot's reading passed in. Returns the slots
    /// named by this call, one bit each.
    fn observe_with(&mut self, now: i64, read: impl Fn(u8) -> SlotReading) -> u32 {
        let day = now
            .saturating_add(IST_UTC_OFFSET_SECONDS_I64 * 1_000)
            .div_euclid(86_400_000);
        if self.day != Some(day) {
            *self = Self {
                day: Some(day),
                ..Self::default()
            };
        }
        let from = *self.watch_from.get_or_insert(now);
        let mut fresh = 0u32;
        for slot in 0..MAX_TOTAL_DHAN_CONNECTIONS {
            let Some(endpoint @ (DhanEndpointType::MainFeed | DhanEndpointType::Depth20)) =
                endpoint_for_slot(slot)
            else {
                continue;
            };
            let (Some(last_when_named), Some(owes_from)) = (
                self.last_when_named.get_mut(usize::from(slot)),
                self.owes_from.get_mut(usize::from(slot)),
            ) else {
                continue;
            };
            let bit = 1u32 << slot;
            let SlotReading { last, subscribed } = read(slot);
            if self.named & bit != 0 {
                if last == *last_when_named {
                    continue;
                }
                self.named &= !bit;
                info!(
                    connection = slot,
                    endpoint = endpoint.as_str(),
                    "Dhan live feed: the socket named deaf is delivering again"
                );
            }
            if *owes_from == 0 {
                // An unused slot never subscribed and owes nothing.
                let Some(since) = subscribed.or((last != 0).then_some(from)) else {
                    continue;
                };
                *owes_from = since.max(from);
            }
            let silent_secs = now.saturating_sub(last.max(*owes_from)).max(0) / 1_000;
            if silent_secs < DEAF_SOCKET_SECS {
                continue;
            }
            self.named |= bit;
            *last_when_named = last;
            fresh |= bit;
            if endpoint == DhanEndpointType::MainFeed {
                error!(
                    code = ErrorCode::RiskGapTickGap.code_str(),
                    source = "socket_deaf",
                    connection = slot,
                    endpoint = endpoint.as_str(),
                    silent_secs,
                    "Dhan live feed: one main-feed socket has delivered nothing for \
                     {silent_secs} s while the session is open. Every instrument it carries \
                     alone is dark. Said once per outage"
                );
            } else {
                warn!(
                    code = ErrorCode::RiskGapTickGap.code_str(),
                    source = "socket_deaf",
                    connection = slot,
                    endpoint = endpoint.as_str(),
                    silent_secs,
                    "Dhan live feed: one depth socket has delivered nothing for {silent_secs} s \
                     while the session is open. Logged, not paged"
                );
            }
        }
        fresh
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-10-12 (a Monday), 09:15:00 IST as UTC epoch ms.
    const OPEN_MS: i64 = 1_791_776_700_000;
    const BOOT_MS: i64 = OPEN_MS - 44 * 60_000;

    /// A main-feed socket that carries only options.
    fn contract_slot() -> u8 {
        DhanEndpointType::MainFeed.jitter_base() + 2
    }

    /// Sweeps every 30 s from `from` for `secs`, `deaf` reading as given and
    /// every other slot delivering, and returns the seconds after `from` at
    /// which `deaf` was named.
    fn sweeps(
        sockets: &mut DeafSockets,
        from: i64,
        secs: i64,
        deaf: u8,
        reading: impl Fn(i64) -> SlotReading,
    ) -> Vec<i64> {
        let mut named = Vec::new();
        for after in (0..=secs).step_by(30) {
            let now = from + after * 1_000;
            let fresh = sockets.observe_with(now, |slot| {
                if slot == deaf {
                    reading(now)
                } else {
                    SlotReading {
                        last: now - 1_000,
                        subscribed: Some(BOOT_MS),
                    }
                }
            });
            assert_eq!(fresh & !(1u32 << deaf), 0, "only slot {deaf} is deaf");
            if fresh != 0 {
                named.push(after);
            }
        }
        named
    }

    fn silent_since(last: i64) -> SlotReading {
        SlotReading {
            last,
            subscribed: Some(BOOT_MS),
        }
    }

    /// Regression, 2026-12-24 audit: a contract socket goes dark at 11:00
    /// while the others deliver. The instrument count reads 0 silent, so this
    /// line is the only one. Once per episode, and again for the next.
    #[test]
    fn test_regression_a_deaf_contract_socket_is_named_once_per_episode() {
        let deaf = contract_slot();
        let dark = OPEN_MS + 6_300_000;
        let mut sockets = DeafSockets::default();
        let named = sweeps(&mut sockets, OPEN_MS, 6_300, deaf, |now| {
            silent_since(now - 3_000)
        });
        assert!(named.is_empty(), "it delivers until 11:00: {named:?}");
        let named = sweeps(&mut sockets, dark, 3_600, deaf, |_| silent_since(dark));
        assert_eq!(named, [600], "at 600 s, not at 570, and once in an hour");
        // It delivers again, then goes dark for a second time.
        let back = dark + 3_630_000;
        let named = sweeps(&mut sockets, back, 1_200, deaf, |_| silent_since(back));
        assert_eq!(named, [600], "a new outage");
    }

    /// Regression, 2026-12-25: a socket that subscribes and never delivers is
    /// redialled every 300 s, and each answer restarted its age, so it was
    /// quiet for a whole session and never named.
    #[test]
    fn test_regression_redials_do_not_hide_a_socket_that_never_delivers() {
        let deaf = contract_slot();
        let mut sockets = DeafSockets::default();
        let named = sweeps(&mut sockets, OPEN_MS, 3_600, deaf, |now| SlotReading {
            last: 0,
            subscribed: Some(now - (now - OPEN_MS) % 300_000),
        });
        assert_eq!(named, [600]);
        // One subscribed at 09:45 owes frames from then on, not from 09:15.
        let late = OPEN_MS + 1_800_000;
        let mut sockets = DeafSockets::default();
        let named = sweeps(&mut sockets, OPEN_MS, 3_600, deaf, |now| SlotReading {
            last: 0,
            subscribed: (now >= late).then_some(late),
        });
        assert_eq!(named, [2_400]);
    }

    /// Regression, 2026-12-25: stopping the watch forgot the outage, so one
    /// dead socket paged again ten minutes after a halt.
    #[test]
    fn test_regression_a_halt_does_not_page_the_same_outage_twice() {
        let deaf = contract_slot();
        let mut sockets = DeafSockets::default();
        let named = sweeps(&mut sockets, OPEN_MS, 900, deaf, |_| silent_since(OPEN_MS));
        assert_eq!(named, [600]);
        sockets.pause();
        let after = OPEN_MS + 4_500_000;
        let named = sweeps(&mut sockets, after, 1_800, deaf, |_| silent_since(OPEN_MS));
        assert!(named.is_empty(), "still the same outage: {named:?}");
        // It delivered during the halt and died after it: a new outage.
        let named = sweeps(&mut sockets, after + 1_830_000, 900, deaf, |_| {
            silent_since(after)
        });
        assert_eq!(named, [0], "quiet since the halt ended, and not named yet");
        // The next morning starts clean, whatever was named the day before.
        let next = OPEN_MS + 86_400_000;
        let named = sweeps(&mut sockets, next, 900, deaf, |_| silent_since(after));
        assert_eq!(named, [600]);
        // With nothing named, a stop forgets everything.
        let mut quiet = DeafSockets::default();
        quiet.observe_with(OPEN_MS, |_| SlotReading::default());
        quiet.pause();
        assert_eq!(quiet, DeafSockets::default());
    }

    #[test]
    fn test_only_main_feed_and_depth20_sockets_are_named() {
        let mut sockets = DeafSockets::default();
        sockets.observe_with(OPEN_MS, |_| silent_since(BOOT_MS));
        let named = sockets.observe_with(OPEN_MS + 700_000, |_| silent_since(BOOT_MS));
        for slot in 0..MAX_TOTAL_DHAN_CONNECTIONS {
            let want = matches!(
                endpoint_for_slot(slot),
                Some(DhanEndpointType::MainFeed | DhanEndpointType::Depth20)
            );
            assert_eq!(named & (1u32 << slot) != 0, want, "slot {slot}");
        }
        // An unused slot never subscribed and is no fault.
        let mut sockets = DeafSockets::default();
        for now in [OPEN_MS, OPEN_MS + 3_600_000] {
            assert_eq!(sockets.observe_with(now, |_| SlotReading::default()), 0);
        }
    }

    /// 2026-12-25 (noise lock §2.26 row 2): the paging filter matches
    /// `level = ERROR`, so only a main-feed socket may write one, once, and
    /// coming back is no page.
    #[test]
    fn test_a_main_feed_socket_pages_and_a_depth_socket_only_logs() {
        #[derive(Clone, Default)]
        struct Lines(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Lines {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().expect("lines").extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let depth20 = (0..MAX_TOTAL_DHAN_CONNECTIONS)
            .find(|slot| endpoint_for_slot(*slot) == Some(DhanEndpointType::Depth20))
            .expect("a depth-20 slot");
        for (deaf, errors, warns) in [(contract_slot(), 1, 0), (depth20, 0, 1)] {
            let lines = Lines::default();
            let sink = lines.clone();
            let subscriber = tracing_subscriber::fmt()
                .with_ansi(false)
                .with_writer(move || sink.clone())
                .finish();
            tracing::subscriber::with_default(subscriber, || {
                let mut sockets = DeafSockets::default();
                sweeps(&mut sockets, OPEN_MS, 1_800, deaf, |_| {
                    silent_since(OPEN_MS)
                });
                let back = OPEN_MS + 1_830_000;
                sweeps(&mut sockets, back, 60, deaf, silent_since);
            });
            let text = String::from_utf8(lines.0.lock().expect("lines").clone()).expect("utf8");
            let at = |level: &str| {
                text.lines()
                    .filter(|line| line.contains(level) && line.contains("RISK-GAP-03"))
                    .count()
            };
            assert_eq!((at("ERROR"), at(" WARN")), (errors, warns), "{text}");
            assert!(text.contains("delivering again"), "{text}");
        }
    }

    #[test]
    fn test_quiet_time_before_the_watch_never_counts() {
        let deaf = contract_slot();
        // Last frame 08:31, or none at all: ten minutes from 09:15, not 44
        // minutes at 09:15:30.
        for last in [BOOT_MS, 0] {
            let mut sockets = DeafSockets::default();
            let named = sweeps(&mut sockets, OPEN_MS, 900, deaf, |_| silent_since(last));
            assert_eq!(named, [600]);
        }
        // A clock stepped back reads as no quiet at all.
        let mut sockets = DeafSockets::default();
        sockets.observe_with(OPEN_MS + 3_600_000, |_| silent_since(OPEN_MS));
        let named = sockets.observe_with(OPEN_MS + 1_000, |_| silent_since(OPEN_MS));
        assert_eq!(named, 0);
    }

    #[test]
    fn test_observe_starts_the_watch_once() {
        let mut sockets = DeafSockets::default();
        sockets.observe(OPEN_MS.unsigned_abs());
        assert_eq!(sockets.watch_from, Some(OPEN_MS));
        assert_eq!(sockets.named, 0, "nothing is deaf in the first instant");
        sockets.observe(OPEN_MS.unsigned_abs() + 30_000);
        assert_eq!(sockets.watch_from, Some(OPEN_MS));
    }
}
