//! Whether Dhan accepted the server's public address today (owner Quote 68,
//! step 3, 2026-12-24).
//!
//! Once the fixed public address is detached, every start of the server gets a
//! new random address, and Dhan has refused fresh AWS addresses before (three
//! of them, HTTP 429, on 1 June 2026). The start-watchdog Lambda puts the kept
//! fixed address back before 09:00 IST when the app has no proof that Dhan
//! accepts the current one. This module makes that proof.
//!
//! **Input.** The main-feed socket lifecycle events that already pass through
//! `ws_audit_consumer::spawn_live_feed_lifecycle_audit` (connect, disconnect,
//! failed dial) plus that task's existing 1-second tick. Nothing here runs on
//! the frame path and no socket code changed.
//!
//! **Output.** One small JSON value in the SSM parameter
//! `/tickvault/<env>/feed-address-status`, written only when the state
//! changes:
//!
//! ```text
//! {"v":1,"state":"ok","written_unix":1798104590}
//! {"v":1,"state":"refused","written_unix":1798104590}
//! {"v":1,"state":"refused_partial","written_unix":1798104590}
//! {"v":1,"state":"trying","written_unix":1798104590}
//! ```
//!
//! - `ok`: any ONE main-feed socket stayed connected (subscribed) for
//!   [`OK_HOLD_SECS`]. Kept for the life of the process: a later drop never
//!   takes it back, because swapping the address under a working feed would
//!   lose ticks.
//! - `refused`: this process never reached `ok`, no main-feed socket is up, and
//!   at least [`REFUSED_MIN_FAILURES`] dials in a row failed over at least
//!   [`REFUSED_MIN_SPAN_SECS`], each with a reason that can come from the
//!   address (`upgrade_refused`, `timeout`, `connect`). A dial that never left
//!   this process (`instance_lock_not_held`, `no_token`, `tls_config`,
//!   `bad_url`) is never counted.
//! - `refused_partial`: `ok` was reached, but at least
//!   [`PARTIAL_MIN_SLOTS`] main-feed sockets that never connected in this
//!   lane each have such a run of failed dials. It goes back to `ok` when
//!   they connect. **Nothing acts on it by itself**: it is there for a person
//!   to read.
//! - `trying`: no proof either way. Written when a socket connects before
//!   `ok`, so an older `refused` (this process's or an earlier one's) stops
//!   counting at once, and when an event was lost (below).
//!
//! The value holds no address, token or URL. Without `TV_ENVIRONMENT` (a Mac)
//! nothing is written.
//!
//! **Honest limits.**
//! - `ok` proves ONE socket. At 08:31 IST only the spot socket dials; the four
//!   contract sockets (about 20,000 contracts) dial at about 09:09 IST and the
//!   order-update socket at 09:00. If Dhan takes the first connection from a
//!   new address and refuses the next ones, every contract stays dark and
//!   nothing puts the kept address back: the only sign is `refused_partial`,
//!   about two minutes after the first failed dial. Attaching on it would cut
//!   the spot socket in session, which the scope lock forbids without a fresh
//!   owner decision, so a person watches 09:09 to 09:15 IST on the first
//!   detached morning (`docs/runbooks/eip-release.md`, step A2.5).
//! - `ok` is remembered per app process. After a restart the new process judges
//!   the address again and can report `refused`; no socket is up then.
//! - A lifecycle event lost to a full channel makes every later judgement
//!   unsafe (a lost disconnect would read as a socket still up), so from then
//!   on this lane claims neither `ok` nor a refusal; an `ok` already reached
//!   stands, and a `refused_partial` already reported stands until its
//!   sockets are seen to connect.
//! - The hold is watched, not assumed: when this task did not run for more
//!   than [`MAX_LOOK_GAP_SECS`], every hold starts again, because a socket may
//!   have dropped long before its event was read.
//! - A link that goes dead without a close is reported down only when the idle
//!   watchdog has given up and the close has timed out, about 30 s after its
//!   last message. [`OK_HOLD_SECS`] is longer than that, so a socket that went
//!   dead after its first messages is never an `ok`; one that worked for about
//!   25 s and then went dead still is.
//! - If the write never lands, the Lambda finds no proof and puts the fixed
//!   address back between 08:46 and 08:57 IST. That swap is silent for the
//!   sockets that are up: the idle watchdog needs 27 s to notice, then they
//!   redial, so the feed is back about 30 to 45 s after the swap, before 09:00.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tickvault_common::ws_event_types::WsEventKind;
use tickvault_core::websocket::audit_drop_latch::lifecycle_audit_drops;
use tickvault_core::websocket::connection::CLOSE_HANDSHAKE_WAIT;
use tickvault_core::websocket::idle_watchdog::{
    DHAN_SERVER_PING_INTERVAL_SECS, IDLE_RECONNECT_TIMEOUT_SECS,
};
use tickvault_core::websocket::pool_budget::DhanEndpointType;
use tickvault_core::websocket::pool_supervisor::{GHOST_REDIAL_SLOTS, WsLifecycleEvent};
use tokio::sync::watch;
use tracing::{info, warn};

/// How long one main-feed socket must stay connected before the address counts
/// as accepted by Dhan. It was 30 s until 2026-12-24, about when a dead link is
/// first reported down (`DEAD_LINK_REPORT_SECS`).
pub const OK_HOLD_SECS: u64 = 60;

/// The longest a dead link reads as up after its last message: the idle
/// watchdog, its 1-second poll, the writer's 1-second stop, and two bounded
/// waits of the close.
const DEAD_LINK_REPORT_SECS: u64 =
    IDLE_RECONNECT_TIMEOUT_SECS + 2 + 2 * CLOSE_HANDSHAKE_WAIT.as_secs();

/// A link that died at Dhan's first keep-alive ping is never an `ok`.
const _: () = assert!(
    OK_HOLD_SECS > DHAN_SERVER_PING_INTERVAL_SECS + DEAD_LINK_REPORT_SECS + MAX_LOOK_GAP_SECS
);

/// Failed dials in a row before the address counts as refused. The real
/// November and December 2026 failures never came more than two in a row.
pub const REFUSED_MIN_FAILURES: u32 = 3;

/// The failed dials must span at least this long, first to last.
pub const REFUSED_MIN_SPAN_SECS: u64 = 120;

/// Sockets that must each be refused before the feed counts as partly refused.
/// One failing socket is an ordinary fault.
pub const PARTIAL_MIN_SLOTS: usize = 2;

/// Longest pause between two looks at the sockets that still counts as watching
/// them. The tick comes every second.
pub const MAX_LOOK_GAP_SECS: u64 = 5;

/// Pause between two attempts to write a state that has not landed yet.
const WRITE_RETRY_SECS: u64 = 10;

/// Format version of the stored value; the Lambda ignores any other.
const STATUS_VERSION: u32 = 1;

/// Set once any lane of this process reached `ok`, so a respawned lane (which
/// builds a new [`FeedAddressProof`]) can never report `refused` after it.
static ACCEPTED_IN_THIS_PROCESS: AtomicBool = AtomicBool::new(false);

/// What the app knows about the current address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeedAddressState {
    /// Dhan kept a main-feed socket open on this address.
    Ok,
    /// Dhan has let no main-feed socket in on this address.
    Refused,
    /// Dhan accepted a main-feed socket in this process and refuses at least
    /// [`PARTIAL_MIN_SLOTS`] others.
    RefusedPartial,
    /// No proof either way; takes back an earlier `refused`.
    Trying,
}

impl FeedAddressState {
    /// The wire value (the Lambda parses exactly these).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Refused => "refused",
            Self::RefusedPartial => "refused_partial",
            Self::Trying => "trying",
        }
    }
}

/// Whether a failed dial's reason can be the address's fault. Everything else
/// means the dial never left this process. O(1).
fn reason_can_be_the_address(reason: &str) -> bool {
    matches!(reason, "upgrade_refused" | "timeout" | "connect")
}

/// A run of counted failed dials with no connect between them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FailureRun {
    first: Instant,
    last: Instant,
    count: u32,
}

impl FailureRun {
    /// `run` with one more failure at `now`.
    fn extend(run: Option<Self>, now: Instant) -> Self {
        run.map_or(
            Self {
                first: now,
                last: now,
                count: 1,
            },
            |run| Self {
                last: now,
                count: run.count.saturating_add(1),
                ..run
            },
        )
    }

    /// Enough failures over enough time.
    fn is_a_refusal(self) -> bool {
        self.count >= REFUSED_MIN_FAILURES
            && self.last.saturating_duration_since(self.first)
                >= Duration::from_secs(REFUSED_MIN_SPAN_SECS)
    }
}

/// One main-feed connection slot.
#[derive(Debug, Clone, Copy)]
struct Slot {
    /// When it last connected; `None` while it is down.
    up_since: Option<Instant>,
    /// It connected at least once in this lane.
    connected_once: bool,
    /// Its own failed dials, only until it first connects.
    failures: Option<FailureRun>,
}

impl Slot {
    const NEW: Self = Self {
        up_since: None,
        connected_once: false,
        failures: None,
    };

    fn is_refused(&self) -> bool {
        self.failures.is_some_and(FailureRun::is_a_refusal)
    }
}

/// The state machine: fixed size, no allocation. An event or a tick is at
/// most two scans of the 32 slots, on the audit forwarder's task.
#[derive(Debug)]
pub struct FeedAddressProof {
    slots: [Slot; GHOST_REDIAL_SLOTS],
    /// Failed dials of all slots together, since any slot last connected.
    failures: Option<FailureRun>,
    accepted: bool,
    /// An event was lost: nothing more is claimed.
    blind: bool,
    reported: Option<FeedAddressState>,
}

impl FeedAddressProof {
    /// A fresh proof. `accepted` carries an earlier `ok` of this process.
    #[must_use]
    pub const fn new(accepted: bool) -> Self {
        Self {
            slots: [Slot::NEW; GHOST_REDIAL_SLOTS],
            failures: None,
            accepted,
            blind: false,
            reported: None,
        }
    }

    /// The proof for a new lane of this process.
    fn for_this_process() -> Self {
        Self::new(ACCEPTED_IN_THIS_PROCESS.load(Ordering::Acquire))
    }

    /// An event was lost to a full channel, so what is up is no longer known.
    pub const fn note_lost_event(&mut self) {
        self.blind = true;
    }

    /// Nobody looked for a while, so a socket that reads as up may have been
    /// down since: every hold starts again at `now`. O(32).
    fn restart_holds(&mut self, now: Instant) {
        // O(1) EXEMPT: begin — fixed 32-slot scan, only after a stalled task
        for slot in &mut self.slots {
            slot.up_since = slot.up_since.map(|_| now);
        }
        // O(1) EXEMPT: end
    }

    /// Feeds one lifecycle event. Returns a state only when it changed.
    /// `stopping` = the process asked its sockets to stop: nothing is judged
    /// from then on.
    pub fn on_event(
        &mut self,
        event: &WsLifecycleEvent,
        now: Instant,
        stopping: bool,
    ) -> Option<FeedAddressState> {
        if stopping || event.endpoint != DhanEndpointType::MainFeed {
            return None;
        }
        let slot = self.slots.get_mut(usize::from(event.connection_index))?;
        match event.kind {
            WsEventKind::Connected | WsEventKind::Reconnected => {
                *slot = Slot {
                    up_since: Some(now),
                    connected_once: true,
                    failures: None,
                };
                self.failures = None;
            }
            WsEventKind::Disconnected | WsEventKind::DisconnectedOffHours => {
                // The close can beat the tick that would have seen the hold.
                let held = slot
                    .up_since
                    .take()
                    .is_some_and(|since| held_long_enough(since, now));
                self.accepted |= held && !self.blind;
            }
            WsEventKind::DialFailed if reason_can_be_the_address(event.reason) => {
                if !slot.connected_once {
                    slot.failures = Some(FailureRun::extend(slot.failures, now));
                }
                self.failures = Some(FailureRun::extend(self.failures, now));
            }
            _ => {}
        }
        self.changed()
    }

    /// The 1-second tick. Returns a state only when it changed.
    pub fn on_tick(&mut self, now: Instant, stopping: bool) -> Option<FeedAddressState> {
        if stopping {
            return None;
        }
        if !self.accepted && !self.blind {
            // O(1) EXEMPT: begin — fixed 32-slot scan, once a second, until `ok`
            self.accepted = self
                .slots
                .iter()
                .filter_map(|slot| slot.up_since)
                .any(|since| held_long_enough(since, now));
            // O(1) EXEMPT: end
        }
        self.changed()
    }

    /// The state right now; `None` before the first connect or refusal.
    #[must_use]
    pub fn state(&self) -> Option<FeedAddressState> {
        // O(1) EXEMPT: begin — fixed 32-slot scans, cold task, never per tick of the feed
        if self.accepted {
            let refused = self.slots.iter().filter(|slot| slot.is_refused()).count();
            // A lost event starts no new refusal, but it does not turn one
            // already reported back into `ok` either.
            let may_say_so = !self.blind || self.reported == Some(FeedAddressState::RefusedPartial);
            return Some(if refused >= PARTIAL_MIN_SLOTS && may_say_so {
                FeedAddressState::RefusedPartial
            } else {
                FeedAddressState::Ok
            });
        }
        if self.blind || self.slots.iter().any(|slot| slot.up_since.is_some()) {
            return Some(FeedAddressState::Trying);
        }
        // O(1) EXEMPT: end
        self.failures
            .is_some_and(FailureRun::is_a_refusal)
            .then_some(FeedAddressState::Refused)
    }

    /// Reports a state once per change. A `refused` never outlives the first
    /// connect after it: that connect reports `trying`.
    fn changed(&mut self) -> Option<FeedAddressState> {
        let state = self.state()?;
        if self.reported == Some(state) {
            return None;
        }
        self.reported = Some(state);
        Some(state)
    }
}

fn held_long_enough(since: Instant, now: Instant) -> bool {
    now.saturating_duration_since(since) >= Duration::from_secs(OK_HOLD_SECS)
}

/// The SSM parameter for an environment.
#[must_use]
pub fn feed_address_status_param(environment: &str) -> String {
    format!("/tickvault/{environment}/feed-address-status")
}

/// The stored value. Both fields it carries are fixed words or a number, so
/// no escaping is needed.
#[must_use]
pub fn status_value(state: FeedAddressState, written_unix: i64) -> String {
    format!(
        r#"{{"v":{STATUS_VERSION},"state":"{}","written_unix":{written_unix}}}"#,
        state.as_str()
    )
}

/// The proof plus the hand-off to its writer task, owned by the lifecycle
/// forwarder.
pub struct FeedAddressReporter {
    proof: FeedAddressProof,
    /// Lifecycle events lost in this process when the lane started.
    drops_at_start: u64,
    /// When the sockets were last looked at.
    last_look: Option<Instant>,
    tx: Option<watch::Sender<Option<FeedAddressState>>>,
}

impl FeedAddressReporter {
    /// The production reporter: writes to SSM only when `TV_ENVIRONMENT` names
    /// this server's environment (never on a Mac). Must run inside the tokio
    /// runtime.
    #[must_use]
    // TEST-EXEMPT: reads the process environment and spawns the SSM writer; for_environment is tested.
    pub fn from_process_env() -> Self {
        let on_the_server =
            std::env::var("TV_ENVIRONMENT").is_ok_and(|value| !value.trim().is_empty());
        let environment = on_the_server
            .then(|| tickvault_core::auth::secret_manager::resolve_environment().ok())
            .flatten();
        Self::for_environment(environment)
    }

    /// `None` keeps the proof running but writes nothing.
    #[must_use]
    pub fn for_environment(environment: Option<String>) -> Self {
        let tx = environment.map(|environment| {
            let (tx, rx) = watch::channel(None);
            tokio::spawn(run_status_writer(
                rx,
                feed_address_status_param(&environment),
            ));
            tx
        });
        Self {
            proof: FeedAddressProof::for_this_process(),
            drops_at_start: lifecycle_audit_drops(),
            last_look: None,
            tx,
        }
    }

    /// Stops the proof from claiming anything once an event was lost. Read
    /// before every judgement. One atomic load.
    fn check_for_lost_events(&mut self, drops_now: u64) {
        if drops_now != self.drops_at_start {
            self.proof.note_lost_event();
        }
    }

    /// Starts every hold again when the last look was too long ago. O(1).
    fn note_look(&mut self, now: Instant) {
        let watched = self.last_look.replace(now).is_none_or(|last| {
            now.saturating_duration_since(last) <= Duration::from_secs(MAX_LOOK_GAP_SECS)
        });
        if !watched {
            self.proof.restart_holds(now);
        }
    }

    /// Feeds one lifecycle event.
    pub fn on_event(&mut self, event: &WsLifecycleEvent, stopping: bool) {
        self.check_for_lost_events(lifecycle_audit_drops());
        let now = Instant::now();
        self.note_look(now);
        let change = self.proof.on_event(event, now, stopping);
        self.report(change);
    }

    /// Feeds the 1-second tick.
    pub fn on_tick(&mut self, stopping: bool) {
        self.check_for_lost_events(lifecycle_audit_drops());
        let now = Instant::now();
        self.note_look(now);
        let change = self.proof.on_tick(now, stopping);
        self.report(change);
    }

    fn report(&self, change: Option<FeedAddressState>) {
        let Some(state) = change else {
            return;
        };
        if matches!(
            state,
            FeedAddressState::Ok | FeedAddressState::RefusedPartial
        ) {
            ACCEPTED_IN_THIS_PROCESS.store(true, Ordering::Release);
        }
        match state {
            FeedAddressState::Ok => info!(
                hold_secs = OK_HOLD_SECS,
                "feed address proof: Dhan accepts this server's public address"
            ),
            FeedAddressState::RefusedPartial => warn!(
                sockets = PARTIAL_MIN_SLOTS,
                failures = REFUSED_MIN_FAILURES,
                span_secs = REFUSED_MIN_SPAN_SECS,
                "feed address proof: Dhan accepted a main-feed socket from this server's public \
                 address but refuses others, so part of the feed is dark. Nothing fixes this by \
                 itself: see step A2.5 of docs/runbooks/eip-release.md"
            ),
            FeedAddressState::Trying => {
                info!("feed address proof: no proof yet for this server's public address");
            }
            FeedAddressState::Refused => warn!(
                failures = REFUSED_MIN_FAILURES,
                span_secs = REFUSED_MIN_SPAN_SECS,
                "feed address proof: Dhan has let no main-feed socket in from this server's \
                 public address; the start watchdog puts the kept fixed address back if it is \
                 not in use"
            ),
        }
        if let Some(tx) = &self.tx {
            // The latest state always wins; the writer re-reads it.
            tx.send_replace(Some(state));
        }
    }
}

/// Writes each new state, retrying every [`WRITE_RETRY_SECS`] until it lands
/// or a newer state replaces it. Ends when the forwarder ends.
async fn run_status_writer(mut rx: watch::Receiver<Option<FeedAddressState>>, param: String) {
    let mut client: Option<aws_sdk_ssm::Client> = None;
    while rx.changed().await.is_ok() {
        let mut failing = false;
        loop {
            // Copied out: a watch borrow must not live across an await.
            let latest = *rx.borrow_and_update();
            let Some(state) = latest else {
                break;
            };
            if client.is_none() {
                client =
                    Some(tickvault_core::auth::secret_manager::create_ssm_client_public().await);
            }
            let Some(ssm) = &client else {
                break;
            };
            let value = status_value(state, chrono::Utc::now().timestamp());
            match crate::drain_hold::put_hold(ssm, &param, &value).await {
                Ok(()) => {
                    info!(
                        param = %param,
                        state = state.as_str(),
                        "feed address status written"
                    );
                    break;
                }
                Err(reason) => {
                    if !failing {
                        failing = true;
                        warn!(
                            param = %param,
                            state = state.as_str(),
                            error = %reason,
                            retry_secs = WRITE_RETRY_SECS,
                            "feed address status not saved yet; trying again. Without it the \
                             start watchdog puts the kept fixed address back before 9:00 AM IST"
                        );
                    }
                    if !wait_to_retry(&mut rx).await {
                        return;
                    }
                }
            }
        }
    }
}

/// The pause after a failed write: [`WRITE_RETRY_SECS`], cut short by a newer
/// state, so a `refused` that landed although its reply was lost is taken back
/// at once. `false` = the lane ended: a respawned lane has its own writer, and
/// this older state must not land after it.
async fn wait_to_retry(rx: &mut watch::Receiver<Option<FeedAddressState>>) -> bool {
    tokio::select! {
        _ = rx.changed() => {}
        () = tokio::time::sleep(Duration::from_secs(WRITE_RETRY_SECS)) => {}
    }
    rx.has_changed().is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn event(slot: u8, kind: WsEventKind, reason: &'static str) -> WsLifecycleEvent {
        WsLifecycleEvent {
            endpoint: DhanEndpointType::MainFeed,
            connection_index: slot,
            kind,
            reason,
            dhan_code: None,
            instruments_held: 0,
        }
    }

    fn at(base: Instant, secs: u64) -> Instant {
        base + Duration::from_secs(secs)
    }

    #[test]
    fn test_feed_address_state_as_str_is_the_wire_word() {
        assert_eq!(FeedAddressState::Ok.as_str(), "ok");
        assert_eq!(FeedAddressState::Refused.as_str(), "refused");
        assert_eq!(FeedAddressState::RefusedPartial.as_str(), "refused_partial");
        assert_eq!(FeedAddressState::Trying.as_str(), "trying");
    }

    /// The Lambda parses these exact bytes
    /// (`address_check::tests::test_parse_status_reads_what_the_app_writes`).
    #[test]
    fn test_status_value_is_the_golden_wire_value() {
        assert_eq!(
            status_value(FeedAddressState::Ok, 1_798_104_590),
            r#"{"v":1,"state":"ok","written_unix":1798104590}"#
        );
        assert_eq!(
            status_value(FeedAddressState::Refused, 1_798_104_590),
            r#"{"v":1,"state":"refused","written_unix":1798104590}"#
        );
        assert_eq!(
            status_value(FeedAddressState::RefusedPartial, 1_798_104_590),
            r#"{"v":1,"state":"refused_partial","written_unix":1798104590}"#
        );
        assert_eq!(
            status_value(FeedAddressState::Trying, 1_798_104_590),
            r#"{"v":1,"state":"trying","written_unix":1798104590}"#
        );
    }

    #[test]
    fn test_feed_address_status_param_names_the_environment() {
        assert_eq!(
            feed_address_status_param("prod"),
            "/tickvault/prod/feed-address-status"
        );
    }

    #[test]
    fn test_on_tick_reports_ok_once_after_the_hold() {
        let t = Instant::now();
        let mut p = FeedAddressProof::new(false);
        assert_eq!(p.state(), None);
        assert_eq!(
            p.on_event(
                &event(0, WsEventKind::Connected, "subscribe_acked"),
                t,
                false
            ),
            Some(FeedAddressState::Trying)
        );
        assert_eq!(p.on_tick(at(t, OK_HOLD_SECS - 1), false), None);
        assert_eq!(
            p.on_tick(at(t, OK_HOLD_SECS), false),
            Some(FeedAddressState::Ok)
        );
        assert_eq!(p.on_tick(at(t, OK_HOLD_SECS + 1), false), None, "once");
    }

    #[test]
    fn test_on_event_counts_a_hold_the_tick_missed() {
        let t = Instant::now();
        let mut p = FeedAddressProof::new(false);
        p.on_event(
            &event(3, WsEventKind::Connected, "subscribe_acked"),
            t,
            false,
        );
        assert_eq!(
            p.on_event(
                &event(3, WsEventKind::Disconnected, "idle_silence"),
                at(t, OK_HOLD_SECS),
                false
            ),
            Some(FeedAddressState::Ok)
        );
        // A shorter connect proves nothing.
        let mut p = FeedAddressProof::new(false);
        p.on_event(
            &event(3, WsEventKind::Connected, "subscribe_acked"),
            t,
            false,
        );
        assert_eq!(
            p.on_event(
                &event(3, WsEventKind::Disconnected, "idle_silence"),
                at(t, OK_HOLD_SECS - 1),
                false
            ),
            None
        );
        assert_eq!(p.on_tick(at(t, OK_HOLD_SECS * 10), false), None);
    }

    #[test]
    fn test_on_event_reports_refused_after_three_failures_over_two_minutes() {
        for reason in ["upgrade_refused", "timeout", "connect"] {
            let t = Instant::now();
            let mut p = FeedAddressProof::new(false);
            let fail = event(0, WsEventKind::DialFailed, reason);
            assert_eq!(p.on_event(&fail, t, false), None);
            assert_eq!(p.on_event(&fail, at(t, 60), false), None);
            // Third failure, but one second short of the span.
            assert_eq!(
                p.on_event(&fail, at(t, REFUSED_MIN_SPAN_SECS - 1), false),
                None
            );
            assert_eq!(
                p.on_event(&fail, at(t, REFUSED_MIN_SPAN_SECS), false),
                Some(FeedAddressState::Refused),
                "{reason}"
            );
            assert_eq!(p.on_event(&fail, at(t, 200), false), None, "once");
        }
    }

    #[test]
    fn test_two_failures_far_apart_are_not_a_refusal() {
        let t = Instant::now();
        let mut p = FeedAddressProof::new(false);
        let fail = event(0, WsEventKind::DialFailed, "upgrade_refused");
        p.on_event(&fail, t, false);
        assert_eq!(p.on_event(&fail, at(t, 3_600), false), None);
        // Time alone never turns old failures into a refusal.
        assert_eq!(p.on_tick(at(t, 7_200), false), None);
    }

    #[test]
    fn test_a_connect_between_failures_starts_the_count_again() {
        let t = Instant::now();
        let mut p = FeedAddressProof::new(false);
        let fail = event(0, WsEventKind::DialFailed, "connect");
        p.on_event(&fail, t, false);
        p.on_event(&fail, at(t, 60), false);
        p.on_event(
            &event(0, WsEventKind::Connected, "subscribe_acked"),
            at(t, 70),
            false,
        );
        p.on_event(
            &event(0, WsEventKind::Disconnected, "closed"),
            at(t, 71),
            false,
        );
        assert_eq!(p.on_event(&fail, at(t, 200), false), None);
        assert_eq!(p.state(), None);
    }

    #[test]
    fn test_refused_can_turn_ok_but_ok_never_turns_refused() {
        let t = Instant::now();
        let mut p = FeedAddressProof::new(false);
        let fail = event(0, WsEventKind::DialFailed, "upgrade_refused");
        for s in [0, 60, 130] {
            p.on_event(&fail, at(t, s), false);
        }
        assert_eq!(p.state(), Some(FeedAddressState::Refused));
        p.on_event(
            &event(0, WsEventKind::Connected, "subscribe_acked"),
            at(t, 140),
            false,
        );
        assert_eq!(
            p.on_tick(at(t, 140 + OK_HOLD_SECS), false),
            Some(FeedAddressState::Ok)
        );
        p.on_event(
            &event(0, WsEventKind::Disconnected, "closed"),
            at(t, 210),
            false,
        );
        for s in [220, 300, 400, 500] {
            assert_eq!(p.on_event(&fail, at(t, s), false), None);
        }
        assert_eq!(p.state(), Some(FeedAddressState::Ok));
        // A respawned lane starts from the process's own `ok`.
        let mut next = FeedAddressProof::new(true);
        for s in [0, 60, 130] {
            assert_ne!(
                next.on_event(&fail, at(t, s), false),
                Some(FeedAddressState::Refused)
            );
        }
    }

    /// 2026-12-24: the stored `refused` must stop counting the moment a socket
    /// connects, not a minute later when `ok` is proven: the start watchdog would
    /// swap the address under the socket that just came back.
    #[test]
    fn test_a_connect_takes_back_refused_at_once() {
        let t = Instant::now();
        let mut p = FeedAddressProof::new(false);
        let fail = event(0, WsEventKind::DialFailed, "upgrade_refused");
        for s in [0, 60, 130] {
            p.on_event(&fail, at(t, s), false);
        }
        assert_eq!(p.state(), Some(FeedAddressState::Refused));
        let up = event(1, WsEventKind::Reconnected, "subscribe_acked");
        assert_eq!(
            p.on_event(&up, at(t, 140), false),
            Some(FeedAddressState::Trying)
        );
        // Down again before the hold: refused only after a full new run.
        p.on_event(
            &event(1, WsEventKind::Disconnected, "closed"),
            at(t, 150),
            false,
        );
        assert_eq!(p.on_event(&fail, at(t, 160), false), None);
        assert_eq!(p.on_event(&fail, at(t, 200), false), None);
        assert_eq!(
            p.on_event(&fail, at(t, 280), false),
            Some(FeedAddressState::Refused)
        );
        // A new process knows nothing of an older process's `refused`, so its
        // first connect always reports.
        let mut next = FeedAddressProof::new(false);
        assert_eq!(
            next.on_event(&up, at(t, 300), false),
            Some(FeedAddressState::Trying)
        );
    }

    /// The real shape of a morning: the spot socket is up from 08:31 IST and
    /// the four contract sockets dial at 09:09.
    #[test]
    fn test_contract_sockets_refused_after_ok_read_as_refused_partial() {
        let t = Instant::now();
        let mut p = FeedAddressProof::new(false);
        p.on_event(
            &event(0, WsEventKind::Connected, "subscribe_acked"),
            t,
            false,
        );
        assert_eq!(
            p.on_tick(at(t, OK_HOLD_SECS), false),
            Some(FeedAddressState::Ok)
        );
        let dial = 2_300;
        for (after, want) in [
            (0, None),
            (60, None),
            (120, Some(FeedAddressState::RefusedPartial)),
            (180, None),
        ] {
            let mut got = None;
            for slot in 1..5 {
                let fail = event(slot, WsEventKind::DialFailed, "upgrade_refused");
                got = got.or(p.on_event(&fail, at(t, dial + after), false));
            }
            assert_eq!(got, want, "{after} s after the first contract dial");
        }
        // Three of the four get in: one refused socket is not a partial refusal.
        for slot in 1..4 {
            p.on_event(
                &event(slot, WsEventKind::Connected, "subscribe_acked"),
                at(t, dial + 200),
                false,
            );
        }
        assert_eq!(p.state(), Some(FeedAddressState::Ok));
    }

    #[test]
    fn test_one_refused_socket_or_a_socket_that_once_connected_is_not_partial() {
        let t = Instant::now();
        let mut p = FeedAddressProof::new(true);
        assert_eq!(p.on_tick(t, false), Some(FeedAddressState::Ok));
        // Slot 2 worked before, so its failures are not a refusal of new ones.
        p.on_event(
            &event(2, WsEventKind::Connected, "subscribe_acked"),
            t,
            false,
        );
        p.on_event(
            &event(2, WsEventKind::Disconnected, "closed"),
            at(t, 60),
            false,
        );
        for s in [100, 160, 230, 300] {
            for slot in [1, 2] {
                let fail = event(slot, WsEventKind::DialFailed, "timeout");
                assert_eq!(p.on_event(&fail, at(t, s), false), None);
            }
        }
        assert_eq!(p.state(), Some(FeedAddressState::Ok));
    }

    /// 2026-12-24: with a disconnect lost on the full channel the slot looks
    /// up for ever, and `ok` would be written for an address that fails.
    #[test]
    fn test_a_lost_event_stops_every_later_claim() {
        let t = Instant::now();
        let mut p = FeedAddressProof::new(false);
        p.on_event(
            &event(0, WsEventKind::Connected, "subscribe_acked"),
            t,
            false,
        );
        p.note_lost_event();
        assert_eq!(p.on_tick(at(t, 600), false), None);
        assert_eq!(p.state(), Some(FeedAddressState::Trying));
        p.on_event(
            &event(0, WsEventKind::Disconnected, "closed"),
            at(t, 610),
            false,
        );
        for s in [700, 800, 900, 1_000] {
            p.on_event(
                &event(0, WsEventKind::DialFailed, "connect"),
                at(t, s),
                false,
            );
        }
        assert_eq!(p.state(), Some(FeedAddressState::Trying), "nor a refusal");
        // An `ok` reached before the loss stands.
        let mut p = FeedAddressProof::new(true);
        p.note_lost_event();
        assert_eq!(p.on_tick(t, false), Some(FeedAddressState::Ok));
    }

    /// 2026-12-24: a lost event turned a stored `refused_partial` back into
    /// `ok` while the contract sockets were still refused.
    #[test]
    fn test_regression_a_lost_event_never_turns_refused_partial_into_ok() {
        let t = Instant::now();
        let mut p = FeedAddressProof::new(true);
        let refuse = |p: &mut FeedAddressProof| {
            for s in [0, 60, 120] {
                for slot in [1, 2] {
                    let fail = event(slot, WsEventKind::DialFailed, "upgrade_refused");
                    p.on_event(&fail, at(t, s), false);
                }
            }
        };
        refuse(&mut p);
        assert_eq!(p.state(), Some(FeedAddressState::RefusedPartial));
        p.note_lost_event();
        assert_eq!(p.on_tick(at(t, 130), false), None, "no `ok` is written");
        assert_eq!(p.state(), Some(FeedAddressState::RefusedPartial));
        // One of the two is seen to connect: that is a real recovery.
        let up = event(1, WsEventKind::Connected, "subscribe_acked");
        assert_eq!(
            p.on_event(&up, at(t, 140), false),
            Some(FeedAddressState::Ok)
        );
        // Lost before any refusal was reported: none is claimed.
        let mut p = FeedAddressProof::new(true);
        p.on_tick(t, false);
        p.note_lost_event();
        refuse(&mut p);
        assert_eq!(p.state(), Some(FeedAddressState::Ok));
    }

    /// 2026-12-24: the socket dropped after 5 s, but this task was held up past
    /// the hold time and read the drop only then: that is not a hold.
    #[test]
    fn test_regression_a_stalled_task_never_counts_an_unwatched_hold() {
        let t = Instant::now();
        let reporter = || FeedAddressReporter {
            proof: FeedAddressProof::new(false),
            drops_at_start: 0,
            last_look: None,
            tx: None,
        };
        let up = event(0, WsEventKind::Connected, "subscribe_acked");
        let down = event(0, WsEventKind::Disconnected, "closed");
        // Whichever comes first after the stall, the event or the tick.
        for tick_first in [false, true] {
            let mut r = reporter();
            r.note_look(t);
            r.proof.on_event(&up, t, false);
            let late = at(t, OK_HOLD_SECS + 10);
            r.note_look(late);
            if tick_first {
                assert_eq!(r.proof.on_tick(late, false), None);
            }
            r.proof.on_event(&down, late, false);
            assert_eq!(r.proof.state(), None, "tick first: {tick_first}");
        }
        // Watched every second, the same hold counts.
        let mut r = reporter();
        r.note_look(t);
        r.proof.on_event(&up, t, false);
        for s in 1..=OK_HOLD_SECS {
            r.note_look(at(t, s));
            r.proof.on_tick(at(t, s), false);
        }
        assert_eq!(r.proof.state(), Some(FeedAddressState::Ok));
    }

    /// 2026-12-24: Dhan answers the subscribe, then the link goes dead. The
    /// idle watchdog gives up at 28 s, the close waits 2 s for a reply, and the
    /// drop is reported 30.5 s after the connect: a 30 s hold called that `ok`.
    #[test]
    fn test_regression_a_link_dead_after_its_first_messages_is_never_ok() {
        let t = Instant::now();
        for (drop_ms, looks) in [(30_500, 30), (47_000, 46)] {
            let mut p = FeedAddressProof::new(false);
            p.on_event(
                &event(0, WsEventKind::Connected, "subscribe_acked"),
                t,
                false,
            );
            for s in 1..=looks {
                assert_eq!(p.on_tick(at(t, s), false), None, "{s} s");
            }
            p.on_event(
                &event(0, WsEventKind::Disconnected, "idle_silence"),
                t + Duration::from_millis(drop_ms),
                false,
            );
            assert_eq!(p.state(), None, "dropped at {drop_ms} ms");
        }
    }

    #[test]
    fn test_the_reporter_stops_claiming_when_the_drop_count_moves() {
        let mut r = FeedAddressReporter {
            proof: FeedAddressProof::new(false),
            drops_at_start: 7,
            last_look: None,
            tx: None,
        };
        r.check_for_lost_events(7);
        assert!(!r.proof.blind);
        r.check_for_lost_events(8);
        assert!(r.proof.blind);
    }

    #[test]
    fn test_depth_sockets_out_of_range_slots_and_shutdown_are_ignored() {
        let t = Instant::now();
        let mut p = FeedAddressProof::new(false);
        let mut depth = event(0, WsEventKind::Connected, "subscribe_acked");
        depth.endpoint = DhanEndpointType::Depth20;
        p.on_event(&depth, t, false);
        p.on_event(
            &event(200, WsEventKind::Connected, "subscribe_acked"),
            t,
            false,
        );
        assert_eq!(p.on_tick(at(t, 600), false), None);
        // After the stop is requested nothing is judged any more.
        let fail = event(0, WsEventKind::DialFailed, "connect");
        for s in [0, 60, 130, 260] {
            assert_eq!(p.on_event(&fail, at(t, s), true), None);
            assert_eq!(p.on_tick(at(t, s), true), None);
        }
        assert_eq!(p.state(), None);
    }

    /// Every failed main-feed dial of 1 Nov to 24 Dec 2026, from the app log
    /// (IST seconds of day). All were `connect` errors ("Handshake not
    /// finished") and all recovered by themselves, so none may read as a
    /// refusal, even with the healing connect left out.
    #[test]
    fn test_the_real_november_and_december_failures_never_read_as_refused() {
        const DAYS: [(&str, &[f64]); 13] = [
            ("2026-11-09", &[30_897.003, 30_903.006]),
            ("2026-11-11", &[30_785.901]),
            ("2026-11-12", &[30_980.710, 30_986.714]),
            ("2026-11-13", &[31_139.075, 31_145.080]),
            ("2026-11-16", &[30_862.641]),
            ("2026-11-23", &[30_704.658]),
            ("2026-11-26", &[30_955.346, 30_961.351]),
            ("2026-11-30", &[30_710.512]),
            ("2026-12-01", &[30_714.816]),
            ("2026-12-03", &[30_720.257]),
            ("2026-12-04", &[30_759.338]),
            ("2026-12-17", &[31_218.481, 31_224.486]),
            ("2026-12-21", &[30_829.829]),
        ];
        assert_eq!(DAYS.iter().map(|(_, f)| f.len()).sum::<usize>(), 18);
        let base = Instant::now();
        for (day, fails) in DAYS {
            let mut p = FeedAddressProof::new(false);
            for secs in fails {
                let now = base + Duration::from_secs_f64(*secs);
                let out = p.on_event(&event(0, WsEventKind::DialFailed, "connect"), now, false);
                assert_eq!(out, None, "{day}");
            }
            assert_eq!(p.on_tick(at(base, 32_400), false), None, "{day}");
        }
    }

    #[tokio::test]
    async fn test_for_environment_none_writes_nothing_and_still_judges() {
        let mut r = FeedAddressReporter::for_environment(None);
        assert!(r.tx.is_none());
        r.on_event(&event(0, WsEventKind::DialFailed, "connect"), false);
        r.on_tick(false);
        assert_eq!(r.proof.failures.map(|run| run.count), Some(1));
    }

    #[test]
    fn test_report_hands_the_latest_state_to_the_writer() {
        let (tx, rx) = watch::channel(None);
        let r = FeedAddressReporter {
            proof: FeedAddressProof::new(false),
            drops_at_start: 0,
            last_look: None,
            tx: Some(tx),
        };
        r.report(None);
        assert_eq!(*rx.borrow(), None);
        r.report(Some(FeedAddressState::Refused));
        assert_eq!(*rx.borrow(), Some(FeedAddressState::Refused));
    }

    /// 2026-12-24: a newer state must not wait behind a failing write, or a
    /// `refused` stays stored for up to 10 s after a socket connected.
    #[tokio::test]
    async fn test_wait_to_retry_ends_at_once_on_a_newer_state_or_the_lane_end() {
        let quick = Duration::from_secs(WRITE_RETRY_SECS / 2);
        let (tx, mut rx) = watch::channel(Some(FeedAddressState::Refused));
        tx.send_replace(Some(FeedAddressState::Trying));
        assert_eq!(
            tokio::time::timeout(quick, wait_to_retry(&mut rx)).await,
            Ok(true)
        );
        assert_eq!(*rx.borrow(), Some(FeedAddressState::Trying));
        drop(tx);
        assert_eq!(
            tokio::time::timeout(quick, wait_to_retry(&mut rx)).await,
            Ok(false)
        );
    }

    const REASONS: [&str; 8] = [
        "upgrade_refused",
        "timeout",
        "connect",
        "instance_lock_not_held",
        "no_token",
        "tls_config",
        "bad_url",
        "something_new",
    ];

    proptest! {
        /// Whatever the order of events: `refused` never while a main-feed
        /// socket is up, never after `ok`, and never without three counted
        /// failures in a row spanning two minutes. `ok` only after a socket
        /// really held, `refused_partial` only after `ok` with two sockets
        /// that never connected each refused. Checked against a plain
        /// re-count of the history. The last reported state always equals the
        /// current one once there is any, so nothing stale stays stored.
        #[test]
        fn proptest_refused_needs_real_failures_and_no_socket_up(
            steps in proptest::collection::vec(
                (0_u8..5, 0_u8..5, 0_usize..REASONS.len(), 0_u64..90),
                1..120,
            )
        ) {
            let base = Instant::now();
            let mut now = 0_u64;
            let mut p = FeedAddressProof::new(false);
            let mut up: [Option<u64>; 5] = [None; 5];
            let mut run: Vec<u64> = Vec::new();
            let mut own: [Option<Vec<u64>>; 5] = std::array::from_fn(|_| Some(Vec::new()));
            let mut held = false;
            let mut stored = None;
            for (op, slot, reason, gap) in steps {
                now += gap;
                let s = usize::from(slot);
                let out;
                match op {
                    0 => {
                        out = p.on_event(
                            &event(slot, WsEventKind::Connected, "subscribe_acked"),
                            at(base, now),
                            false,
                        );
                        up[s] = Some(now);
                        own[s] = None;
                        run.clear();
                    }
                    1 => {
                        held |= up[s].is_some_and(|since| now - since >= OK_HOLD_SECS);
                        up[s] = None;
                        out = p.on_event(
                            &event(slot, WsEventKind::Disconnected, "closed"),
                            at(base, now),
                            false,
                        );
                    }
                    2 | 3 => {
                        if reason < 3 {
                            run.push(now);
                            if let Some(own) = &mut own[s] {
                                own.push(now);
                            }
                        }
                        out = p.on_event(
                            &event(slot, WsEventKind::DialFailed, REASONS[reason]),
                            at(base, now),
                            false,
                        );
                    }
                    _ => {
                        held |= up
                            .iter()
                            .flatten()
                            .any(|since| now - since >= OK_HOLD_SECS);
                        out = p.on_tick(at(base, now), false);
                    }
                }
                stored = out.or(stored);
                let is_refusal = |run: &[u64]| {
                    run.len() >= 3 && run[run.len() - 1] - run[0] >= REFUSED_MIN_SPAN_SECS
                };
                let partly = own.iter().flatten().filter(|run| is_refusal(run)).count() >= 2;
                let expected = if held && partly {
                    Some(FeedAddressState::RefusedPartial)
                } else if held {
                    Some(FeedAddressState::Ok)
                } else if up.iter().any(Option::is_some) {
                    Some(FeedAddressState::Trying)
                } else if is_refusal(&run) {
                    Some(FeedAddressState::Refused)
                } else {
                    None
                };
                prop_assert_eq!(p.state(), expected);
                if expected.is_some() {
                    prop_assert_eq!(stored, expected);
                }
                // A refusal is never left stored once it is no longer true.
                prop_assert!(
                    stored != Some(FeedAddressState::Refused)
                        || expected == Some(FeedAddressState::Refused)
                );
            }
        }
    }
}
