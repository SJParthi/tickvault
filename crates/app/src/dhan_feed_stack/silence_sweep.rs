//! The drain's 30 s silence check, split into small idle steps (plan item
//! US1-D, 2026-11-24, owner card "Split into small pieces (Recommended)").
//!
//! Until this change the 30 s timer arm scanned every tracked instrument in
//! one go (measured release, x86 dev container, 20,000 instruments: median
//! 185 µs warm, 436 µs cold, one 1.95 ms maximum), and every frame that
//! arrived meanwhile waited in the ring. Now:
//!
//! * the timer arm calls [`LiveIngest::begin_silence_sweep`], **O(1)**: it
//!   freezes the scan instant, the reconcile instant and clock, the session
//!   gate's seconds, the trading-day flag and the tracked-slot count (`end`),
//!   and opens a chunked reconcile pass;
//! * the drain's idle arm runs one [`LiveIngest::step_silence_sweep`] at a
//!   time, [`SILENCE_SWEEP_STEP_SLOTS`] slots per step, **O(step) per idle
//!   step, plus the finish on the last step**, taking turns with the
//!   catch-up seal while both are pending;
//! * the step that reaches `end` also runs the finish: the reconcile finish
//!   (O(sockets + candidates), O(expected) on an IST day change), the two
//!   gauges and the dead-class verdict, and hands a [`SilenceDone`] to
//!   [`SilencePager::judge`], which runs the page logic that used to sit at
//!   the end of the timer arm, unchanged in text, codes, fields and order,
//!   on the frozen values.
//!
//! A timer that fires with a sweep still pending (the drain had too little idle
//! time for 30 s) counts it on [`SILENCE_SWEEP_OVERRUN_COUNTER`], keeps the
//! pending sweep's cursor and reconcile pass (matching `begin_catch_up_seal`:
//! never resetting to 0, which would starve high slots permanently under
//! sustained load), and advances at most ONE bounded `step_slots` chunk
//! (~10–22 µs) so every slot makes guaranteed forward progress without an
//! O(tracked) stall.
//!
//! Same counts as the one-go scan for the same instant when nothing touches
//! the detector or the reconcile book between steps (proptest
//! `proptest_sliced_silence_sweep_matches_the_one_go_scan`). Honest limit:
//! a tick or a re-seed on a slot not yet visited is judged at the begin
//! instant on its newer state (a slot that ticked after the begin reads
//! live, which it is), and slots added mid-sweep wait for the next sweep, as
//! a one-go scan at the begin instant would leave them out. A reconcile lock
//! taker between steps makes that sweep plan no round (counted by the book).

mod deaf_socket;

use std::time::Instant;

use tickvault_common::error_code::ErrorCode;
use tracing::{error, info, warn};

use super::silence_tally::SilenceTally;
use super::{
    INSTRUMENTS_NEVER_TICKED_GAUGE, INSTRUMENTS_SILENT_GAUGE, LiveIngest,
    SILENCE_SCANS_BEFORE_ALERT, SilentInstrument, WORST_SILENT_NAMED, dead_class_verdict_is_due,
    is_within_market_hours_ist, ist_secs_of_day_from_millis, muhurat_silence_check_due_now,
    now_ist_secs_of_day, silence_page_allowed_today, silence_page_floor, silence_page_is_cooling,
    silence_scan_pending, silence_warrants_page,
};

/// Detector slots one idle step visits. At the measured 97 to 436 µs per
/// full 20,000-instrument arm, one step MEASURED 9.5 µs warm and 22.5 µs
/// cold (medians, release `silence_arm_cost` harness, x86 dev container,
/// 2026-11-24); not measured on the prod host.
pub const SILENCE_SWEEP_STEP_SLOTS: u32 = 1_024;

/// Counter: 30 s timer fires that found the previous silence sweep still
/// pending (the drain had too little idle time for 30 s); the pending sweep
/// kept its cursor and advanced one bounded `step_slots` chunk.
/// Local `/metrics` only, registered at 0 when the ingest is built; no alarm,
/// filter or EMF name.
pub const SILENCE_SWEEP_OVERRUN_COUNTER: &str = "tv_silence_sweep_overrun_total";

/// Shortest gap between two RISK-GAP-03 pages, however many separate
/// silence episodes occur inside it. See `last_silence_page` in
/// [`SilencePager`].
pub(super) const SILENCE_PAGE_COOLDOWN_SECS: u64 = 1_800;

/// Non-blocking reconcile handshake state held by a pending [`SilenceSweep`]
/// so the `SCHED_FIFO` frame-drain thread NEVER blocks on a `SCHED_OTHER`
/// thread holding the reconcile mutex (Wave 48 H1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReconcileState {
    Disabled,
    NeedsBegin(Instant),
    Active,
    NeedsFinish,
}

/// One silence sweep part-way through the detector's slots. Everything the
/// finish reads is frozen at the begin, so the finish judges the begin
/// instant however many steps later it runs.
#[derive(Debug, Clone, Copy)]
struct SilenceSweep {
    /// The scan instant (unix millis): every report and the dead-class
    /// verdict are judged at it.
    now_millis: u64,
    /// The reconcile's `(IST seconds of day, IST day)` for its finish.
    reconcile_clock: (u32, i64),
    /// Frozen IST calendar date for segment-aware session end checks
    /// (`segment_session_end_secs_ist`, Wave 47 RT1-#6).
    date_ist: chrono::NaiveDate,
    /// Non-blocking state of this sweep's chunked reconcile pass.
    reconcile: ReconcileState,
    /// IST seconds of day for the page's session gate.
    gate_secs: u64,
    /// Today is a trading day (or the calendar is absent: fail open).
    page_allowed_today: bool,
    /// How far back quiet time counts for non-MCX segments, milliseconds;
    /// `None` while NSE/BSE is shut ([`quiet_cap_millis`]).
    quiet_cap_millis: Option<u64>,
    /// How far back quiet time counts for `ExchangeSegment::McxComm`,
    /// milliseconds; `None` while MCX is shut (Wave 47 RT1-#6).
    mcx_quiet_cap_millis: Option<u64>,
    /// Tracked slots at the begin; slots added later wait for the next sweep.
    end: u32,
    /// The next slot to visit.
    cursor: u32,
    tally: SilenceTally,
    worst: [SilentInstrument; WORST_SILENT_NAMED],
    /// MCX-only (`ExchangeSegment::McxComm`) slice for post-15:45 evening
    /// silence monitoring (`15:45..23:30/23:55 IST`).
    mcx_tracked: u64,
    mcx_silent: u64,
    mcx_never: u64,
    mcx_named: usize,
    mcx_worst: [SilentInstrument; WORST_SILENT_NAMED],
}

/// What a finished silence sweep found, for [`SilencePager::judge`]. `Copy`
/// and scalar-only, so handing it from the idle arm allocates nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SilenceDone {
    /// Alarm-worthy silent instruments.
    pub silent: u64,
    /// Of those, never ticked since being subscribed.
    pub never: u64,
    /// How many entries of `worst` are filled.
    pub named: usize,
    /// The quietest instruments, descending by silence.
    pub worst: [SilentInstrument; WORST_SILENT_NAMED],
    /// The frozen scan instant (unix millis).
    pub now_millis: u64,
    /// The frozen IST seconds of day for the session gate.
    pub gate_secs: u64,
    /// The frozen trading-day flag.
    pub page_allowed_today: bool,
    /// Tracked slots at the begin (the sweep's `end`).
    pub tracked: u64,
    /// Alarm-worthy silent `ExchangeSegment::McxComm` instruments (Wave 47 RT1-#6).
    pub mcx_silent: u64,
    /// Of those, never ticked since being subscribed.
    pub mcx_never: u64,
    /// How many entries of `mcx_worst` are filled.
    pub mcx_named: usize,
    /// The quietest MCX instruments, descending by silence.
    pub mcx_worst: [SilentInstrument; WORST_SILENT_NAMED],
    /// Tracked `ExchangeSegment::McxComm` slots visited by this sweep.
    pub mcx_tracked: u64,
    /// Frozen IST calendar date for US-DST-aware MCX session close checks.
    pub date_ist: chrono::NaiveDate,
}

/// The ingest's silence-sweep state: the pending sweep and its overrun count.
#[derive(Debug)]
pub(super) struct SilenceSweepSlot {
    pending: Option<SilenceSweep>,
    overruns: u64,
    overrun_counter: metrics::Counter,
    /// Slots per step; [`SILENCE_SWEEP_STEP_SLOTS`] outside tests.
    step_slots: u32,
    /// Whose turn the next idle step is when the catch-up seal and a silence
    /// sweep are both pending: `true` is the silence sweep.
    silence_turn: bool,
    /// How long each instrument has been quiet today (2026-12-24): two
    /// numbers per detector slot, written by the sweep and read off the drain.
    quiet: std::sync::Arc<crate::contract_quality::quiet::QuietBook>,
    /// Whether this drain's `quiet` is the one the cold readers see.
    quiet_published: bool,
}

impl SilenceSweepSlot {
    /// No sweep pending; the overrun counter registered at 0.
    pub(super) fn new() -> Self {
        let overrun_counter = metrics::counter!(SILENCE_SWEEP_OVERRUN_COUNTER);
        overrun_counter.increment(0);
        Self {
            pending: None,
            overruns: 0,
            overrun_counter,
            step_slots: SILENCE_SWEEP_STEP_SLOTS,
            silence_turn: false,
            quiet: std::sync::Arc::default(),
            quiet_published: false,
        }
    }

    /// Whether a sweep waits for idle steps. O(1).
    pub(super) const fn is_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// The idle arm's choice when the catch-up seal and a silence sweep are
    /// both pending: returns whether this step goes to the silence sweep and
    /// flips the turn, so the two alternate step by step and neither starves
    /// the other (the catch-up seal is begun again every 5 s). O(1).
    pub(super) fn take_idle_turn(&mut self) -> bool {
        let silence = self.silence_turn;
        self.silence_turn = !silence;
        silence
    }

    /// Test and harness seam: slots per step (at least 1).
    #[cfg(test)]
    pub(super) fn set_step_slots(&mut self, slots: u32) {
        self.step_slots = slots.max(1);
    }
}

/// IST calendar date for `now_millis` (unix epoch milliseconds). Pure, O(1).
fn ist_date_from_millis(now_millis: u64) -> chrono::NaiveDate {
    let ist_secs = i64::try_from(now_millis / 1_000)
        .unwrap_or(0)
        .saturating_add(i64::from(
            tickvault_common::constants::IST_UTC_OFFSET_SECONDS,
        ));
    chrono::DateTime::from_timestamp(ist_secs, 0)
        .map(|dt| dt.date_naive())
        .unwrap_or_else(|| chrono::DateTime::UNIX_EPOCH.date_naive())
}

/// True when `segment` is inside its live silence-monitoring window at
/// `(date_ist, secs_of_day)` (Wave 47 RT1-#6).
///
/// Wires [`tickvault_core::pipeline::tick_gap_detector::segment_session_end_secs_ist`]
/// live so non-MCX segments stand down past `15:30`/`15:45 IST` while
/// `ExchangeSegment::McxComm` remains actively monitored across
/// `[09:00, 23:30)` summer / `[09:00, 23:55)` winter IST. Pure, O(1).
fn segment_silence_monitoring_due(
    segment: tickvault_common::types::ExchangeSegment,
    secs_of_day: u64,
    date_ist: chrono::NaiveDate,
    trading_day: bool,
    muhurat_due: bool,
) -> bool {
    if muhurat_due {
        return true;
    }
    if !trading_day {
        return false;
    }
    let end = u64::from(
        tickvault_core::pipeline::tick_gap_detector::segment_session_end_secs_ist(
            segment, date_ist,
        ),
    );
    if matches!(segment, tickvault_common::types::ExchangeSegment::McxComm) {
        secs_of_day >= u64::from(tickvault_common::constants::MCX_OPEN_SECS_OF_DAY_IST)
            && secs_of_day < end
    } else {
        is_within_market_hours_ist(secs_of_day) && secs_of_day < end
    }
}

/// How far back quiet time may count at `gate_secs` (IST seconds of the day):
/// to the open of the special session's part in force (`special`), else to
/// 09:15 on a trading day. `None` while the market is shut, a drill day's
/// break included: silence then says nothing about an instrument. Pure, O(1).
fn quiet_cap_millis(gate_secs: u64, trading_day: bool, special: Option<(u32, u32)>) -> Option<u64> {
    let open = match special {
        Some((from, to)) => (u64::from(from)..u64::from(to))
            .contains(&gate_secs)
            .then_some(u64::from(from)),
        None => (trading_day && is_within_market_hours_ist(gate_secs))
            .then_some(super::CONTINUOUS_SESSION_START_SECS_OF_DAY_IST),
    }?;
    Some(gate_secs.saturating_sub(open).saturating_mul(1_000))
}

/// How far back quiet time may count for `ExchangeSegment::McxComm` at
/// `gate_secs` (IST seconds of the day): when a Muhurat or special session
/// window (`special`) is in force, caps to that special window's open instead
/// of regular `09:00` MCX open; otherwise caps to `MCX_OPEN_SECS_OF_DAY_IST`
/// across regular MCX trading hours `[09:00, 23:30/23:55)` (Wave 48 H1).
/// Pure, O(1).
#[must_use]
pub fn mcx_quiet_cap_millis(
    gate_secs: u64,
    date_ist: chrono::NaiveDate,
    trading_day: bool,
    special: Option<(u32, u32)>,
) -> Option<u64> {
    if let Some((from, to)) = special {
        return (u64::from(from)..u64::from(to))
            .contains(&gate_secs)
            .then(|| {
                gate_secs
                    .saturating_sub(u64::from(from))
                    .saturating_mul(1_000)
            });
    }
    segment_silence_monitoring_due(
        tickvault_common::types::ExchangeSegment::McxComm,
        gate_secs,
        date_ist,
        trading_day,
        false,
    )
    .then(|| {
        gate_secs
            .saturating_sub(u64::from(
                tickvault_common::constants::MCX_OPEN_SECS_OF_DAY_IST,
            ))
            .saturating_mul(1_000)
    })
}

/// Attempts non-blocking start of a chunked reconcile pass; clears a stale pass
/// left by an earlier owner without ever blocking the `SCHED_FIFO` drain thread.
fn try_start_reconcile(
    book: &crate::subscribe_reconcile::SubscribeReconcile,
    reconcile_now: Instant,
) -> ReconcileState {
    match book.try_begin_chunked_at(reconcile_now) {
        Some(true) => ReconcileState::Active,
        Some(false) => {
            if book.try_abandon_chunked() && book.try_begin_chunked_at(reconcile_now) == Some(true)
            {
                ReconcileState::Active
            } else {
                ReconcileState::NeedsBegin(reconcile_now)
            }
        }
        None => ReconcileState::NeedsBegin(reconcile_now),
    }
}

impl LiveIngest {
    /// Starts a silence sweep at `now_millis` (the 30 s timer arm). **O(1)**
    /// plus non-blocking O(sockets) to open the chunked reconcile pass; no
    /// allocation.
    ///
    /// If the previous sweep is still pending (the drain had too little idle
    /// time for a whole period), the overrun is counted on
    /// [`SILENCE_SWEEP_OVERRUN_COUNTER`], the pending sweep **keeps its cursor**
    /// (matching `begin_catch_up_seal`: never reset to 0, which would starve
    /// high slots permanently under sustained load), and advances at most ONE
    /// bounded `step_slots` chunk (~10–22 µs) so every slot makes guaranteed
    /// forward progress without an O(tracked) stall. An empty detector finishes
    /// at once unless the reconcile mutex is contended.
    #[must_use]
    pub fn begin_silence_sweep(&mut self, now_millis: u64) -> Option<SilenceDone> {
        if !self.silence_sweep.quiet_published {
            self.silence_sweep.quiet_published = true;
            crate::contract_quality::quiet::publish_quiet_book(&self.silence_sweep.quiet);
        }
        let clock = (
            tickvault_core::websocket::silence_calendar::session_secs_of_day_now(),
            crate::subscribe_reconcile::ist_day_now(),
        );
        self.begin_silence_sweep_at(
            now_millis,
            Instant::now(),
            clock,
            now_ist_secs_of_day(),
            silence_page_allowed_today(),
        )
    }

    /// [`Self::begin_silence_sweep`] with every clock injected (tests and
    /// the harness).
    #[must_use]
    pub(super) fn begin_silence_sweep_at(
        &mut self,
        now_millis: u64,
        reconcile_now: Instant,
        reconcile_clock: (u32, i64),
        gate_secs: u64,
        page_allowed_today: bool,
    ) -> Option<SilenceDone> {
        if let Some(mut pending) = self.silence_sweep.pending.take() {
            // C5 O(1) p99 + anti-starvation fix: keep the pending sweep's
            // cursor and reconcile pass (never reset to 0 and never pass
            // u32::MAX). Advance ONE bounded `step_slots` chunk so every slot
            // reaches finish even with zero idle time, without stalling the
            // drain at peak traffic.
            self.record_overrun_silence_sweep(&pending);
            if self.scan_silence_sweep_slots(&mut pending, self.silence_sweep.step_slots)
                && let Some(done) = self.finish_silence_sweep(&mut pending)
            {
                return Some(done);
            }
            self.silence_sweep.pending = Some(pending);
            return None;
        }
        let end = u32::try_from(self.tracked_instruments()).unwrap_or(u32::MAX);
        let reconcile = match self.subscribe_reconcile.as_ref() {
            Some(book) => try_start_reconcile(book, reconcile_now),
            None => ReconcileState::Disabled,
        };
        let date_ist = tickvault_storage::ltt_correction::ist_day_date(reconcile_clock.1)
            .unwrap_or_else(|| ist_date_from_millis(now_millis));
        let special =
            tickvault_storage::ltt_correction::ist_day_date(reconcile_clock.1).and_then(|date| {
                tickvault_common::market_hours::installed_special_window_in_force(
                    date,
                    u32::try_from(gate_secs).unwrap_or(u32::MAX),
                )
            });
        let mcx_cap = mcx_quiet_cap_millis(gate_secs, date_ist, page_allowed_today, special);
        let mut sweep = SilenceSweep {
            now_millis,
            reconcile_clock,
            date_ist,
            reconcile,
            gate_secs,
            page_allowed_today,
            quiet_cap_millis: quiet_cap_millis(gate_secs, page_allowed_today, special),
            mcx_quiet_cap_millis: mcx_cap,
            end,
            cursor: 0,
            tally: SilenceTally::default(),
            worst: [SilentInstrument::EMPTY; WORST_SILENT_NAMED],
            mcx_tracked: 0,
            mcx_silent: 0,
            mcx_never: 0,
            mcx_named: 0,
            mcx_worst: [SilentInstrument::EMPTY; WORST_SILENT_NAMED],
        };
        if end == 0 && !matches!(sweep.reconcile, ReconcileState::NeedsBegin(_)) {
            if sweep.reconcile == ReconcileState::Active {
                sweep.reconcile = ReconcileState::NeedsFinish;
            }
            if let Some(done) = self.finish_silence_sweep(&mut sweep) {
                return Some(done);
            }
        }
        self.silence_sweep.pending = Some(sweep);
        None
    }

    /// One idle step of the pending sweep: at most the step's slots, then,
    /// when it reaches the sweep's end, the finish. Returns the finished
    /// sweep. **O(step)** per call, non-blocking `try_lock` per step, no
    /// allocation; if the reconcile mutex is contended (`WouldBlock`), leaves
    /// `pending` intact without advancing `cursor` so `SCHED_FIFO` never blocks
    /// on a `SCHED_OTHER` holder.
    #[must_use]
    pub fn step_silence_sweep(&mut self) -> Option<SilenceDone> {
        let mut sweep = self.silence_sweep.pending.take()?;
        if !self.scan_silence_sweep_slots(&mut sweep, self.silence_sweep.step_slots) {
            self.silence_sweep.pending = Some(sweep);
            return None;
        }
        if let Some(done) = self.finish_silence_sweep(&mut sweep) {
            return Some(done);
        }
        self.silence_sweep.pending = Some(sweep);
        None
    }

    /// Drops a pending sweep with no page and no gauge (shutdown or day roll).
    /// Non-blocking: if the reconcile mutex is contended, the next sweep's
    /// `try_start_reconcile` abandons the stale pass. O(1).
    pub fn abandon_silence_sweep(&mut self) {
        if self.silence_sweep.pending.take().is_some()
            && let Some(book) = self.subscribe_reconcile.as_ref()
            && !book.try_abandon_chunked()
        {
            tracing::debug!(
                "silence sweep abandon: reconcile mutex contended; stale pass will be \
                 abandoned on next sweep start"
            );
        }
    }

    /// Records a silence-sweep timer overrun (counts it and warns at powers of
    /// two) while preserving the pending sweep's cursor and reconcile pass so
    /// high slots are never starved. O(1).
    fn record_overrun_silence_sweep(&mut self, pending: &SilenceSweep) {
        let left = pending.end.saturating_sub(pending.cursor);
        let slot = &mut self.silence_sweep;
        slot.overruns = slot.overruns.saturating_add(1);
        slot.overrun_counter.increment(1);
        if slot.overruns.is_power_of_two() {
            warn!(
                code = ErrorCode::WsGapConnectionState.code_str(),
                counter = SILENCE_SWEEP_OVERRUN_COUNTER,
                overruns = slot.overruns,
                slots_left = left,
                "silence check: the 30 s timer fired while the previous sweep was still \
                 pending. Kept cursor and advanced one bounded chunk so every slot makes \
                 forward progress without stalling the drain. Sustained growth means the \
                 drain has little idle time."
            );
        }
    }

    /// Visits up to `count` slots of `sweep` from its cursor, noting each
    /// report in the reconcile chunk (one non-blocking `try_lock` for the
    /// whole call) and the tally. Returns whether the sweep reached its end.
    /// On `WouldBlock`, leaves `cursor` unchanged and returns `false`. O(count).
    fn scan_silence_sweep_slots(&self, sweep: &mut SilenceSweep, count: u32) -> bool {
        if sweep.reconcile == ReconcileState::NeedsFinish {
            return true;
        }
        if let ReconcileState::NeedsBegin(reconcile_now) = sweep.reconcile {
            let Some(book) = self.subscribe_reconcile.as_ref() else {
                sweep.reconcile = ReconcileState::Disabled;
                return sweep.end == 0;
            };
            sweep.reconcile = try_start_reconcile(book, reconcile_now);
            if matches!(sweep.reconcile, ReconcileState::NeedsBegin(_)) {
                return false;
            }
            if sweep.end == 0 {
                if sweep.reconcile == ReconcileState::Active {
                    sweep.reconcile = ReconcileState::NeedsFinish;
                }
                return true;
            }
        }
        let mut chunk = if sweep.reconcile == ReconcileState::Active {
            match self.subscribe_reconcile.as_ref() {
                Some(book) => match book.try_chunk() {
                    crate::subscribe_reconcile::TryChunk::Ready(chunk) => Some(chunk),
                    crate::subscribe_reconcile::TryChunk::NoPending => None,
                    crate::subscribe_reconcile::TryChunk::WouldBlock => return false,
                },
                None => None,
            }
        } else {
            None
        };
        // Quiet time before the session opened is not quiet time in it.
        let open_millis = sweep.quiet_cap_millis;
        let mcx_open_millis = sweep.mcx_quiet_cap_millis;
        let ist_day = sweep.reconcile_clock.1;
        let quiet = &self.silence_sweep.quiet;
        let SilenceSweep {
            now_millis,
            end,
            cursor,
            tally,
            worst,
            mcx_tracked,
            mcx_silent,
            mcx_never,
            mcx_named,
            mcx_worst,
            ..
        } = sweep;
        let next = self.detector.scan_silence_slot_range(
            *now_millis,
            *cursor,
            *end,
            count.max(1),
            |slot, report| {
                if let Some(chunk) = chunk.as_mut()
                    && !(report.verdict == super::SilenceVerdict::NeverTicked
                        && report.alarm_sparse)
                {
                    chunk.note_at_slot(slot, &report);
                }
                let is_mcx = report.key.1 == tickvault_common::types::ExchangeSegment::McxComm;
                let cap_millis = if is_mcx { mcx_open_millis } else { open_millis };
                if let Some(cap_millis) = cap_millis {
                    let key = (report.key.0, report.key.1.binary_code());
                    let silent = report.silent_millis.min(cap_millis);
                    quiet.note_slot(slot, key, ist_day, silent);
                }
                tally.observe(worst, &report);
                if is_mcx {
                    *mcx_tracked = mcx_tracked.saturating_add(1);
                    if report.counts_toward_alarm() && report.silent_millis > report.expected_millis
                    {
                        *mcx_silent = mcx_silent.saturating_add(1);
                        let is_never = report.verdict == super::SilenceVerdict::NeverTicked;
                        if is_never {
                            *mcx_never = mcx_never.saturating_add(1);
                        }
                        *mcx_named = super::rank_silent(
                            mcx_worst,
                            *mcx_named,
                            SilentInstrument {
                                security_id: report.key.0,
                                segment: report.key.1,
                                silent_millis: report.silent_millis,
                                expected_millis: report.expected_millis,
                                never_ticked: is_never,
                            },
                        );
                    }
                }
            },
        );
        drop(chunk);
        // No progress means the detector holds fewer slots than `end` (only a
        // test's session reset shrinks it): the sweep is over.
        let progressed = next > *cursor;
        *cursor = next;
        let reached_end = next >= *end || !progressed;
        if reached_end && sweep.reconcile == ReconcileState::Active {
            sweep.reconcile = ReconcileState::NeedsFinish;
        }
        reached_end
    }

    /// Ends a sweep: non-blocking reconcile finish at the frozen clock, then
    /// the gauges and the dead-class verdict ([`Self::finish_silence_tally`]).
    /// Returns `None` on `WouldBlock` so the caller retries finish on the next
    /// idle step without blocking `SCHED_FIFO` or double-publishing gauges.
    fn finish_silence_sweep(&self, sweep: &mut SilenceSweep) -> Option<SilenceDone> {
        if matches!(
            sweep.reconcile,
            ReconcileState::Active | ReconcileState::NeedsFinish
        ) && let Some(book) = self.subscribe_reconcile.as_ref()
        {
            if book
                .try_finish_chunked_at(sweep.reconcile_clock.0, sweep.reconcile_clock.1)
                .is_none()
            {
                sweep.reconcile = ReconcileState::NeedsFinish;
                return None;
            }
            sweep.reconcile = ReconcileState::Disabled;
        }
        let (silent, never, named) =
            self.finish_silence_tally(&sweep.tally, sweep.now_millis, sweep.page_allowed_today);
        Some(SilenceDone {
            silent,
            never,
            named,
            worst: sweep.worst,
            now_millis: sweep.now_millis,
            gate_secs: sweep.gate_secs,
            page_allowed_today: sweep.page_allowed_today,
            tracked: u64::from(sweep.end),
            mcx_silent: sweep.mcx_silent,
            mcx_never: sweep.mcx_never,
            mcx_named: sweep.mcx_named,
            mcx_worst: sweep.mcx_worst,
            mcx_tracked: sweep.mcx_tracked,
            date_ist: sweep.date_ist,
        })
    }

    /// The end of every silence scan, one-go or sliced: the two gauges and
    /// the dead-class verdict judged at `now_millis`. Returns
    /// `(silent, never, named)`. O(segment classes).
    pub(super) fn finish_silence_tally(
        &self,
        tally: &SilenceTally,
        now_millis: u64,
        page_allowed_today: bool,
    ) -> (u64, u64, usize) {
        let SilenceTally {
            silent,
            never,
            named,
            classes,
        } = *tally;
        let gauges = silence_sweep_gauges();
        gauges.silent.set(silent as f64);
        gauges.never_ticked.set(never as f64);
        // CORRECTED 2026-09-10: the class verdict is judged ONLY inside the
        // continuous session. Until today this line ran unconditionally, and
        // on 2026-09-10 it fired `RISK-GAP-03` for NSE_FNO at 08:33 IST and
        // again at 09:00 IST: ~22,000 option contracts were seeded at the 08:31
        // boot, their warmup elapsed, and — because NOTHING trades before the
        // 09:15 bell — every one of them was still never-ticked. That is
        // "dead" by construction, on every trading morning, and it drives the
        // `errcode-risk-gap-03` log-filter alarm (noise lock §2.3a). The
        // per-instrument silence PAGE on the 30 s arm has been session-gated
        // since 2026-08-12; this rollup sat above that gate, inside the scan,
        // and inherited none of it.
        //
        // Judged on `now_millis` — the same wall clock the scan itself uses —
        // rather than a second clock read, so a test can drive both halves
        // with one number. Outside the session the latch is CLEARED, not held:
        // the pre-open must not carry a verdict into the bell, and a post-close
        // latch would only ever be consulted by the next boot's fresh state.
        let scan_secs = ist_secs_of_day_from_millis(now_millis);
        if dead_class_verdict_is_due(is_within_market_hours_ist(scan_secs), page_allowed_today)
            || muhurat_silence_check_due_now(scan_secs)
        {
            self.report_dead_classes(&classes);
        } else if segment_silence_monitoring_due(
            tickvault_common::types::ExchangeSegment::McxComm,
            scan_secs,
            ist_date_from_millis(now_millis),
            page_allowed_today,
            false,
        ) {
            // Wave 47 RT1-#6: after NSE closes (`15:30`/`15:45 IST`), non-MCX
            // segments stand down while `MCX_COMM` stays actively monitored
            // through `segment_session_end_secs_ist(McxComm, date)` (`23:30`
            // summer / `23:55` winter IST).
            self.report_dead_classes_mcx_only(&classes);
        } else {
            self.stand_down_dead_class_report();
        }
        (silent, never, named)
    }

    /// MCX-only counterpart of [`Self::report_dead_classes`] for MCX hours
    /// outside NSE continuous session (`09:00..09:15` and `15:30..23:30/23:55 IST`;
    /// Wave 47 RT1-#6): clears dead-class scan counters and latch bits for all
    /// non-MCX segments while actively judging `ExchangeSegment::McxComm`.
    /// O(segment classes), no allocation.
    fn report_dead_classes_mcx_only(&self, classes: &super::ClassLiveness) {
        use std::sync::atomic::Ordering;
        use tickvault_common::types::ExchangeSegment;

        let mcx_index = super::segment_class_index(ExchangeSegment::McxComm);
        for index in 0..super::SEGMENT_CLASS_COUNT {
            if index != mcx_index {
                self.dead_class_dead_scans[index].store(0, Ordering::Relaxed);
            }
        }
        let previous = self.dead_class_latch.load(Ordering::Relaxed);
        let mut current = 0u8;
        let mut dead_now = 0u64;
        if classes.is_dead(mcx_index) {
            dead_now = 1;
            let bit = 1u8 << mcx_index;
            current |= bit;
            if previous & bit == 0 {
                let seen = self.dead_class_dead_scans[mcx_index]
                    .load(Ordering::Relaxed)
                    .saturating_add(1);
                self.dead_class_dead_scans[mcx_index].store(seen, Ordering::Relaxed);
                if seen < super::DEAD_CLASS_SCANS_BEFORE_REPORT {
                    current &= !bit;
                } else {
                    super::drain_metrics::inc_dead_class(mcx_index, ExchangeSegment::McxComm);
                    error!(
                        code = ErrorCode::RiskGapTickGap.code_str(),
                        segment = ExchangeSegment::McxComm.as_str(),
                        instruments = classes.eligible[mcx_index],
                        "instrument class produced NOTHING since subscribe — every \
                         non-sparse instrument in this segment is still never-ticked \
                         past its warmup window, which is what a subscribe that did \
                         not take looks like; there is no payload to parse and no \
                         error to log, so absence against a seeded key is the only \
                         evidence"
                    );
                }
            }
        } else {
            self.dead_class_dead_scans[mcx_index].store(0, Ordering::Relaxed);
        }
        super::drain_metrics::set_dead_classes(dead_now as f64);
        self.dead_class_latch.store(current, Ordering::Relaxed);
    }
}

/// Pre-resolved handles for the silence sweep gauges so `SCHED_FIFO`
/// `tv-feed-drain` performs zero global metrics registry lookups when a sweep
/// finishes (Wave 49).
struct SilenceSweepGauges {
    silent: metrics::Gauge,
    never_ticked: metrics::Gauge,
}

impl SilenceSweepGauges {
    fn resolve() -> Self {
        Self {
            silent: metrics::gauge!(INSTRUMENTS_SILENT_GAUGE),
            never_ticked: metrics::gauge!(INSTRUMENTS_NEVER_TICKED_GAUGE),
        }
    }
}

#[cfg(not(test))]
fn silence_sweep_gauges() -> &'static SilenceSweepGauges {
    static HANDLES: std::sync::OnceLock<SilenceSweepGauges> = std::sync::OnceLock::new();
    HANDLES.get_or_init(SilenceSweepGauges::resolve)
}

/// What [`SilencePager::judge`] did with one finished sweep.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PagerAction {
    /// Outside the session or not a trading day: latches cleared.
    OutOfSession,
    /// Nothing pending: the episode (if any) cleared.
    Cleared,
    /// Pending, but no line this sweep (confirming, latched or cooling).
    Counting,
    /// Below the paging floor: logged once at `warn!`.
    Logged,
    /// The RISK-GAP-03 page.
    Paged,
}

/// The silent-instrument page's latches, owned by the drain. Edge-triggered
/// per audit Rule 4: the rising edge fires once, the falling edge logs
/// recovery at info and re-arms.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SilencePager {
    /// Consecutive alarm-worthy sweeps.
    silent_scans: u32,
    /// Whether this episode already paged. Re-armed when the count falls below
    /// the paging floor, not only at zero.
    silence_reported: bool,
    /// §2.19: an episode below the paging floor is logged once at `warn!`.
    /// A separate latch, so an episode that grows past the floor still pages.
    silence_logged: bool,
    /// Never-ticked instruments are paged once per session; see
    /// `silence_scan_pending` for why this is a separate latch.
    never_reported: bool,
    /// The most never-ticked instruments already paged or logged. 0 until the
    /// page fires.
    never_high: u64,
    /// MCX-specific never-ticked latch, tracked independently of the
    /// `09:15`/`15:30` `in_mcx_only_window` flip and reset only on
    /// `OutOfSession` or IST day roll (Wave 48 H1).
    mcx_never_reported: bool,
    /// Highest MCX never-ticked count already paged or logged this session.
    mcx_never_high: u64,
    /// IST date of the last in-session sweep; an IST day roll resets all
    /// per-session latches even if the feed never saw an `OutOfSession` sweep.
    last_date_ist: Option<chrono::NaiveDate>,
    /// When the last RISK-GAP-03 page fired (unix seconds).
    last_silence_page: Option<u64>,
    /// Sockets already named as delivering nothing; a main-feed one pages.
    deaf: deaf_socket::DeafSockets,
    /// True while judging the MCX-only window (`09:00..09:15` or
    /// `15:30..23:30/23:55 IST`) so transition across the NSE boundary resets
    /// went-quiet episode counters without wiping per-session never-ticked
    /// latches (Wave 48 H1).
    in_mcx_only_window: bool,
}

impl SilencePager {
    /// Logs, never pages, never-ticked instruments that joined AFTER the
    /// session's one never-ticked page (2026-12-24 audit). The set grows during
    /// a session: contracts attach late and are judged only after a warmup, so
    /// a lost subscribe message behind an earlier page left no line at all.
    /// Judged against the highest count said so far, so instruments that tick
    /// and leave cannot make it repeat. Returns whether it logged. O(1).
    fn note_never_ticked_growth(&mut self, never: u64, tracked: u64) -> bool {
        if !self.never_reported || never <= self.never_high {
            return false;
        }
        warn!(
            code = ErrorCode::RiskGapTickGap.code_str(),
            source = "never_ticked_grew",
            never_ticked = never,
            already_reported = self.never_high,
            tracked,
            "Dhan live feed: more subscribed instruments have produced nothing since today's \
             never-ticked page. Logged and counted, not paged again; their subscribe may not \
             have taken"
        );
        self.never_high = never;
        true
    }

    /// MCX-specific counterpart of [`Self::note_never_ticked_growth`]. O(1).
    fn note_mcx_never_ticked_growth(&mut self, mcx_never: u64, mcx_tracked: u64) -> bool {
        if !self.mcx_never_reported || mcx_never <= self.mcx_never_high {
            return false;
        }
        warn!(
            code = ErrorCode::RiskGapTickGap.code_str(),
            source = "never_ticked_grew",
            segment = tickvault_common::types::ExchangeSegment::McxComm.as_str(),
            never_ticked = mcx_never,
            already_reported = self.mcx_never_high,
            tracked = mcx_tracked,
            "Dhan live feed: more subscribed MCX instruments have produced nothing since today's \
             never-ticked page. Logged and counted, not paged again; their subscribe may not \
             have taken"
        );
        self.mcx_never_high = mcx_never;
        true
    }

    /// The page logic that ran at the end of the 30 s timer arm until
    /// 2026-11-24, unchanged in text, codes, fields and order, judged on the
    /// sweep's frozen values. O(named), no allocation.
    pub fn judge(&mut self, done: &SilenceDone) -> PagerAction {
        let now_millis = done.now_millis;
        // Gauges publish unconditionally — a dashboard reading zero
        // outside market hours is correct, and gating the gauge would
        // make "no data" and "nothing wrong" indistinguishable.
        // Only the PAGE is market-hours gated (audit Rule 3): the
        // whole universe is legitimately silent after 15:30, and a
        // detector that pages every evening gets muted by lunchtime.
        //
        // The TRADING-DAY half of that gate is just as load-bearing and
        // was missing until 2026-08-14. EventBridge starts this box on
        // `MON-FRI`, which includes NSE holidays, so on a weekday
        // holiday the lane seeds the whole universe, receives nothing —
        // correctly, the market is shut — and every seeded instrument
        // crosses the silence floor at once. The page that follows says
        // `silent=<universe>, never_ticked=<universe>`, which is
        // indistinguishable from a total subscribe failure. Every
        // sibling leg in this repo already gates on the calendar
        // (`groww_contract_1m_boot`, `groww_option_chain_1m_boot`,
        // `brutex_crossverify_boot`, `feed_scoreboard_boot`); the
        // revived lane was the one regression.
        //
        // US1-D (2026-11-24): both halves are the values frozen when the
        // sweep began (`gate_secs`, `page_allowed_today`).
        let silence_secs = done.gate_secs;
        // Audit L3: on a Muhurat day (an NSE holiday) the check runs
        // in the Muhurat continuous session too.
        let regular_or_muhurat_open = (is_within_market_hours_ist(silence_secs)
            && done.page_allowed_today)
            || muhurat_silence_check_due_now(silence_secs);
        // Wave 47 RT1-#6: outside NSE continuous hours (`09:00..09:15` and
        // `15:30..23:30/23:55 IST`), stand down non-MCX segments while keeping
        // `ExchangeSegment::McxComm` actively monitored through
        // `segment_session_end_secs_ist(McxComm, date_ist)`.
        let mcx_only_open = !regular_or_muhurat_open
            && done.mcx_tracked > 0
            && segment_silence_monitoring_due(
                tickvault_common::types::ExchangeSegment::McxComm,
                silence_secs,
                done.date_ist,
                done.page_allowed_today,
                false,
            );
        if !regular_or_muhurat_open && !mcx_only_open {
            self.silent_scans = 0;
            self.silence_reported = false;
            self.silence_logged = false;
            self.never_reported = false;
            self.never_high = 0;
            self.mcx_never_reported = false;
            self.mcx_never_high = 0;
            self.last_date_ist = None;
            self.in_mcx_only_window = false;
            self.deaf.pause();
            return PagerAction::OutOfSession;
        }
        if self.last_date_ist.is_some_and(|d| d != done.date_ist) {
            self.silent_scans = 0;
            self.silence_reported = false;
            self.silence_logged = false;
            self.never_reported = false;
            self.never_high = 0;
            self.mcx_never_reported = false;
            self.mcx_never_high = 0;
            self.in_mcx_only_window = false;
        }
        self.last_date_ist = Some(done.date_ist);
        if self.in_mcx_only_window != mcx_only_open {
            // Wave 48 H1: reset only the active went-quiet episode counters on
            // the 09:15 / 15:30 boundary. Never wipe `never_reported` or
            // `mcx_never_reported` here, or far-OTM MCX contracts already
            // reported during NSE hours trigger a guaranteed false RISK-GAP-03
            // page at 15:31 IST every day.
            self.silent_scans = 0;
            self.silence_reported = false;
            self.silence_logged = false;
            self.in_mcx_only_window = mcx_only_open;
        }
        if !mcx_only_open && self.never_reported && done.mcx_never > 0 {
            self.mcx_never_reported = true;
            self.mcx_never_high = self.mcx_never_high.max(done.mcx_never);
        }
        let (silent, never, named, worst_silent, tracked_now) = if mcx_only_open {
            (
                done.mcx_silent,
                done.mcx_never,
                done.mcx_named,
                &done.mcx_worst,
                done.mcx_tracked,
            )
        } else {
            (
                done.silent,
                done.never,
                done.named,
                &done.worst,
                done.tracked,
            )
        };
        if mcx_only_open {
            self.note_mcx_never_ticked_growth(never, tracked_now);
        } else {
            self.note_never_ticked_growth(never, tracked_now);
            if !self.never_reported && self.mcx_never_reported {
                self.note_mcx_never_ticked_growth(done.mcx_never, done.mcx_tracked);
            }
        }
        let effective_never_reported = if mcx_only_open {
            self.mcx_never_reported
        } else {
            self.never_reported || (self.mcx_never_reported && done.never <= done.mcx_never)
        };
        let halted = crate::market_halt::silence_checks_paused();
        // `DeafSockets` watches every MainFeed/Depth20 socket without segment
        // filtering, so pause it during MCX-only hours when NSE sockets are
        // legitimately quiet (MCX deafness is still caught by `mcx_silent` /
        // `mcx_never` and `report_dead_classes_mcx_only`).
        if halted || mcx_only_open {
            self.deaf.pause();
        } else {
            self.deaf.observe(now_millis);
        }
        if !silence_scan_pending(silent, never, effective_never_reported) {
            if self.silence_reported {
                info!(
                    silent,
                    never_ticked = never,
                    "Dhan live feed: every instrument that has ticked is ticking \
                     again within its own expected cadence"
                );
            }
            self.silent_scans = 0;
            // Re-arm whenever the went-quiet episode clears, even
            // while never-ticked instruments remain: those were
            // paged once (`never_reported`); more of them are only
            // logged, above. Until 2026-10-06 this re-armed only
            // at `never == 0`, which a never-traded far strike keeps
            // false all day, so the page fired once per session
            // (see `silence_scan_pending`).
            //
            // This gate alone is NOT what stops the page storm; see
            // the cooldown at the emit below, and the measured numbers
            // recorded there.
            self.silence_reported = false;
            self.silence_logged = false;
            return PagerAction::Cleared;
        }
        if halted {
            // A market-wide halt: everything is quiet and nothing is wrong
            // with the feed. Said once, not paged.
            self.silent_scans = 0;
            if self.silence_logged {
                return PagerAction::Counting;
            }
            self.silence_logged = true;
            warn!(
                code = ErrorCode::RiskGapTickGap.code_str(),
                silent,
                never_ticked = never,
                "Dhan live feed: {silent} instrument(s) are quiet because the market is \
                 halted; not paged"
            );
            return PagerAction::Logged;
        }
        let page_floor = silence_page_floor(tracked_now);
        if self.silence_reported && silent.saturating_sub(never) < page_floor {
            // The episode that paged is over once fewer than the floor are
            // quiet (audit 2026-12-24). Waiting for zero let one slow stock
            // hold the latch, and a later outage neither paged nor logged.
            // The stocks left over count as said, and the cooldown still
            // spaces the pages.
            info!(
                silent,
                never_ticked = never,
                page_floor,
                "Dhan live feed: fewer instruments are quiet than the paging floor; the \
                 page is armed again"
            );
            self.silence_reported = false;
            self.silence_logged = true;
        }
        self.silent_scans = self.silent_scans.saturating_add(1);
        let silent_scans = self.silent_scans;
        // A cooldown between PAGES, not between episodes.
        //
        // # What the 2026-08-14 session actually did
        //
        // 25 distinct RISK-GAP-03 emits in one trading day. The
        // `silent` count oscillated the whole time — 4, 9, 1, 2, 1, 3,
        // 208, 10 — clearing to zero between episodes and re-arming
        // the latch each time, entirely legitimately: these are
        // sparse-cadence instruments going quiet and coming back.
        //
        // So the per-episode latch was working exactly as designed and
        // still produced ~25 pages, because the real world produced ~25
        // episodes. `never_ticked` was 4 on the 09:15 emit and 0 on
        // every one after it, so the feed WAS delivering — gating on
        // never-ticked alone (above) would have suppressed almost none
        // of this.
        //
        // That became a paging problem on 2026-08-15, when RISK-GAP-03
        // gained a CloudWatch alarm: at a 5-minute window with a
        // recovery page, 25 episodes is ~50 operator messages a day.
        // Half an hour is chosen to sit above the observed inter-episode
        // gap (two to five minutes through the afternoon) while staying
        // far below the session, so a genuinely new problem hours later
        // still pages.
        //
        // The counter is deliberately NOT gated — every episode still
        // increments `tv_dhan_feed_instruments_silent`, so the
        // suppressed ones remain countable on the dashboard. Only the
        // page is rate-limited, and the log line says how many were
        // folded in.
        // `now_millis` is the sweep's frozen scan instant.
        let now_secs = now_millis / 1_000;
        let cooling =
            silence_page_is_cooling(self.last_silence_page, now_secs, SILENCE_PAGE_COOLDOWN_SECS);
        // §2.19 (2026-11-11): below the floor the episode is logged, not paged.
        // US1-D: the tracked count frozen when the sweep began (its `end`, or
        // `mcx_tracked` in MCX-only hours).
        let pages = silence_warrants_page(silent, never, effective_never_reported, tracked_now);
        let silence_reported = self.silence_reported;
        if !pages && self.silence_logged {
            // Already said, nothing to page. The confirming count starts over,
            // so slow stocks quiet all day never stand in for the second
            // sweep a page needs.
            self.silent_scans = 0;
            return PagerAction::Counting;
        }
        if silent_scans >= SILENCE_SCANS_BEFORE_ALERT
            && !silence_reported
            && !self.silence_logged
            && !pages
        {
            self.silence_logged = true;
            warn!(
                code = ErrorCode::RiskGapTickGap.code_str(),
                silent,
                never_ticked = never,
                tracked = tracked_now,
                page_floor,
                consecutive_scans = silent_scans,
                "Dhan live feed: {silent} subscribed instrument(s) are quiet beyond their \
                 own learned cadence, below the paging floor (1% of tracked); logged and \
                 counted, not paged"
            );
            for entry in worst_silent.iter().take(named) {
                warn!(
                    code = ErrorCode::RiskGapTickGap.code_str(),
                    security_id = entry.security_id,
                    segment = entry.segment.as_str(),
                    silent_millis = entry.silent_millis,
                    expected_millis = entry.expected_millis,
                    "quiet instrument named (below the paging floor)"
                );
            }
            return PagerAction::Logged;
        }
        if silent_scans >= SILENCE_SCANS_BEFORE_ALERT && !silence_reported && !cooling && pages {
            self.silence_reported = true;
            if never > 0 {
                if mcx_only_open {
                    self.mcx_never_reported = true;
                    self.mcx_never_high = self.mcx_never_high.max(never);
                } else {
                    self.never_reported = true;
                    self.never_high = self.never_high.max(never);
                    if done.mcx_never > 0 {
                        self.mcx_never_reported = true;
                        self.mcx_never_high = self.mcx_never_high.max(done.mcx_never);
                    }
                }
            }
            self.last_silence_page = Some(now_secs);
            error!(
                code = ErrorCode::RiskGapTickGap.code_str(),
                silent,
                never_ticked = never,
                tracked = tracked_now,
                consecutive_scans = silent_scans,
                "Dhan live feed: {silent} subscribed instrument(s) are quiet beyond \
                 their own learned cadence across {silent_scans} consecutive 30s scans, \
                 of which {never} have produced NOTHING since being subscribed. A \
                 never-ticked instrument usually means its subscribe did not take — \
                 there is no other signal for that, because a stream that never \
                 arrives leaves nothing to count or fail to parse. \
                 Legitimately-sparse instruments are excluded from this count."
            );
            // NAME them. The line above says how many; these say WHICH.
            //
            // Until 2026-08-21 no `security_id` reached any log, metric
            // or table on this path, so "which instruments went silent
            // yesterday?" had no answer anywhere in the system — the
            // information was computed, counted, and thrown away. It is
            // also the one failure with no other evidence: a stream
            // that never arrives leaves nothing to count and nothing to
            // fail to parse, so absence against a seeded key is all
            // there is.
            //
            // One line per instrument rather than one line listing
            // them: each is greppable by `security_id`, each carries
            // its own cadence context, and no line needs a formatted
            // collection — so this stays allocation-free. Bounded by
            // `named` (<= WORST_SILENT_NAMED) and by the same
            // once-per-episode latch as the page above.
            for entry in worst_silent.iter().take(named) {
                error!(
                    code = ErrorCode::RiskGapTickGap.code_str(),
                    security_id = entry.security_id,
                    segment = entry.segment.as_str(),
                    silent_millis = entry.silent_millis,
                    expected_millis = entry.expected_millis,
                    never_ticked = entry.never_ticked,
                    "silent instrument named: quiet for {}ms against an earned cadence \
                     of {}ms{}",
                    entry.silent_millis,
                    entry.expected_millis,
                    if entry.never_ticked {
                        " — and it has produced NOTHING since being subscribed, which \
                         usually means the subscribe did not take"
                    } else {
                        ""
                    }
                );
            }
            return PagerAction::Paged;
        }
        PagerAction::Counting
    }
}

#[cfg(test)]
fn silence_sweep_gauges() -> SilenceSweepGauges {
    SilenceSweepGauges::resolve()
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use super::{
        PagerAction, SILENCE_PAGE_COOLDOWN_SECS, SilenceDone, SilencePager, quiet_cap_millis,
    };
    use crate::subscribe_reconcile::SubscribeReconcile;
    use proptest::prelude::*;
    use std::time::Duration;
    use tickvault_core::pipeline::tick_gap_detector::TickObservation;
    use tickvault_core::websocket::pool_supervisor::LiveSubscriptionCommand;
    use tokio::sync::mpsc;

    const SEGMENTS: [ExchangeSegment; 3] = [
        ExchangeSegment::IdxI,
        ExchangeSegment::NseEquity,
        ExchangeSegment::NseFno,
    ];
    /// An IST day for the reconcile clock.
    const DAY: i64 = 20_000;
    /// 10:00 IST, inside the session and the reconcile window.
    const IN_SESSION: u32 = 10 * 3_600;
    /// A scan instant long after every seed below, so seeded instruments
    /// read silent and never-ticked.
    const LATE_MILLIS: u64 = 10_000_000_000;
    /// Unix millis on epoch day 0 whose IST time is inside 09:15 to 15:30
    /// (09:16:40 to 15:28:20 IST).
    const IN_SESSION_MILLIS: std::ops::Range<u64> = 13_600_000..35_900_000;

    fn lane(book: Option<&Arc<SubscribeReconcile>>, capacity: usize) -> LiveIngest {
        let ingest =
            LiveIngest::new(TickWriter::for_test(Feed::Dhan), 8).with_detector_capacity(capacity);
        match book {
            Some(book) => ingest.with_subscribe_reconcile(Arc::clone(book)),
            None => ingest,
        }
    }

    /// Runs a sliced sweep to its end with injected clocks; returns the
    /// finished sweep and the idle steps it took.
    fn run_sliced(
        ingest: &mut LiveIngest,
        now: u64,
        at: Instant,
        clock: (u32, i64),
        gate_secs: u64,
        step: u32,
    ) -> (SilenceDone, u32) {
        ingest.silence_sweep.set_step_slots(step);
        if let Some(done) =
            ingest.begin_silence_sweep_at(now, at, clock, gate_secs, silence_page_allowed_today())
        {
            return (done, 0);
        }
        let mut steps = 0u32;
        loop {
            steps += 1;
            if let Some(done) = ingest.step_silence_sweep() {
                return (done, steps);
            }
        }
    }

    /// The one-go scan's result as a [`SilenceDone`] with the same frozen
    /// gate inputs, so the pager judges both alike.
    fn run_one_go(
        ingest: &LiveIngest,
        now: u64,
        at: Instant,
        clock: (u32, i64),
        gate_secs: u64,
    ) -> SilenceDone {
        let mut worst = [SilentInstrument::EMPTY; WORST_SILENT_NAMED];
        let (silent, never, named) = ingest.scan_silence_named_at(now, &mut worst, at, Some(clock));
        let date_ist = tickvault_storage::ltt_correction::ist_day_date(clock.1)
            .unwrap_or_else(|| super::ist_date_from_millis(now));
        SilenceDone {
            silent,
            never,
            named,
            worst,
            now_millis: now,
            gate_secs,
            page_allowed_today: silence_page_allowed_today(),
            tracked: ingest.tracked_instruments() as u64,
            mcx_silent: 0,
            mcx_never: 0,
            mcx_named: 0,
            mcx_worst: [SilentInstrument::EMPTY; WORST_SILENT_NAMED],
            mcx_tracked: 0,
            date_ist,
        }
    }

    fn list(keys: &[(u64, usize)]) -> Vec<SubscribeInstrument> {
        keys.iter()
            .map(|(id, seg)| SubscribeInstrument {
                security_id: *id,
                segment: SEGMENTS[*seg],
            })
            .collect()
    }

    #[derive(Debug, Clone)]
    enum Op {
        Seed {
            id: u64,
            seg: usize,
            at: u64,
        },
        Tick {
            id: u64,
            seg: usize,
            ltt: u32,
            vol: u32,
            at: u64,
        },
        ResetSession,
        Record {
            socket: usize,
            keys: Vec<(u64, usize)>,
            at_ms: u64,
        },
        CloseSocket {
            socket: usize,
        },
        Forget {
            keys: Vec<(u64, usize)>,
        },
        Sweep {
            now: u64,
            at_ms: u64,
            secs: u32,
            day: i64,
            gate: u64,
            step: u32,
        },
    }

    fn op_strategy() -> impl Strategy<Value = Op> {
        let keys = || prop::collection::vec((0u64..12, 0usize..3), 0..6);
        prop_oneof![
            4 => (0u64..12, 0usize..3, 0u64..2_000_000)
                .prop_map(|(id, seg, at)| Op::Seed { id, seg, at }),
            6 => (0u64..12, 0usize..3, 0u32..60, 0u32..5_000, 0u64..2_000_000)
                .prop_map(|(id, seg, ltt, vol, at)| Op::Tick { id, seg, ltt, vol, at }),
            1 => Just(Op::ResetSession),
            3 => (0usize..3, keys(), 0u64..900_000)
                .prop_map(|(socket, keys, at_ms)| Op::Record { socket, keys, at_ms }),
            1 => (0usize..3).prop_map(|socket| Op::CloseSocket { socket }),
            1 => keys().prop_map(|keys| Op::Forget { keys }),
            5 => (
                // A third of the sweeps fall inside 09:15 to 15:30 IST on
                // epoch day 0, so the dead-class report (its grace counter
                // and latch) runs, not only its stand-down.
                prop_oneof![2 => 0u64..2_500_000, 1 => IN_SESSION_MILLIS],
                0u64..900_000,
                prop_oneof![3 => 33_420u32..54_900, 1 => 0u32..86_400],
                0i64..3,
                prop_oneof![3 => 33_300u64..55_800, 1 => 0u64..86_400],
                1u32..18,
            )
                .prop_map(|(now, at_ms, secs, day, gate, step)| Op::Sweep {
                    now,
                    at_ms,
                    secs,
                    day: DAY + day,
                    gate,
                    step,
                }),
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]

        /// A sweep run in idle steps of random size, with nothing touching
        /// the detector or the book between steps, equals the one-go scan at
        /// the same instant: counts, named instruments, the dead-class latch,
        /// every reconcile book field, every round, and the pager's action
        /// and latches.
        #[test]
        fn proptest_sliced_silence_sweep_matches_the_one_go_scan(
            auto in any::<bool>(),
            ops in prop::collection::vec(op_strategy(), 1..80),
        ) {
            let (book_new, mut rounds_new) = SubscribeReconcile::new(auto);
            let (book_old, mut rounds_old) = SubscribeReconcile::new(auto);
            let mut new = lane(Some(&book_new), 16);
            let mut old = lane(Some(&book_old), 16);
            let mut pager_new = SilencePager::default();
            let mut pager_old = SilencePager::default();
            let base = Instant::now();
            let at = |ms: u64| base + Duration::from_millis(ms);
            let mut sockets: Vec<(
                mpsc::Sender<LiveSubscriptionCommand>,
                Option<mpsc::Receiver<LiveSubscriptionCommand>>,
            )> = (0..3)
                .map(|_| {
                    let (tx, rx) = mpsc::channel(4);
                    (tx, Some(rx))
                })
                .collect();
            for op in ops {
                match op {
                    Op::Seed { id, seg, at } => {
                        let s = SEGMENTS[seg];
                        prop_assert_eq!(new.seed(id, s, at), old.seed(id, s, at));
                    }
                    Op::Tick { id, seg, ltt, vol, at } => {
                        let obs = TickObservation {
                            key: (id, SEGMENTS[seg]),
                            ltt_epoch_secs: 1_786_800_000 + ltt,
                            volume: vol,
                            open_interest: 0,
                            recv_monotonic_millis: at,
                        };
                        prop_assert_eq!(new.detector.observe(obs), old.detector.observe(obs));
                    }
                    Op::ResetSession => {
                        new.detector.reset_session();
                        old.detector.reset_session();
                    }
                    Op::Record { socket, keys, at_ms } => {
                        let l = list(&keys);
                        book_new.record_subscribed_at(&sockets[socket].0, &l, at(at_ms));
                        book_old.record_subscribed_at(&sockets[socket].0, &l, at(at_ms));
                    }
                    Op::CloseSocket { socket } => {
                        sockets[socket].1 = None;
                        let (tx, rx) = mpsc::channel(4);
                        sockets[socket] = (tx, Some(rx));
                    }
                    Op::Forget { keys } => {
                        let l = list(&keys);
                        book_new.forget(&l);
                        book_old.forget(&l);
                    }
                    Op::Sweep { now, at_ms, secs, day, gate, step } => {
                        let clock = (secs, day);
                        let tracked = new.tracked_instruments() as u32;
                        let (got, steps) = run_sliced(&mut new, now, at(at_ms), clock, gate, step);
                        let want = run_one_go(&old, now, at(at_ms), clock, gate);
                        prop_assert_eq!(got, want);
                        prop_assert!(!new.idle_work_pending(), "the sweep finished");
                        prop_assert!(steps <= tracked.div_ceil(step).max(1));
                        prop_assert_eq!(
                            new.dead_class_latch.load(Ordering::Relaxed),
                            old.dead_class_latch.load(Ordering::Relaxed)
                        );
                        for (a, b) in new
                            .dead_class_dead_scans
                            .iter()
                            .zip(old.dead_class_dead_scans.iter())
                        {
                            prop_assert_eq!(a.load(Ordering::Relaxed), b.load(Ordering::Relaxed));
                        }
                        prop_assert_eq!(pager_new.judge(&got), pager_old.judge(&want));
                        prop_assert_eq!(&pager_new, &pager_old);
                    }
                }
                book_new.assert_cell_invariant();
                prop_assert_eq!(book_new.test_fingerprint(), book_old.test_fingerprint());
                loop {
                    match (rounds_new.try_recv(), rounds_old.try_recv()) {
                        (Ok(a), Ok(b)) => prop_assert_eq!(a.test_view(), b.test_view()),
                        (Err(_), Err(_)) => break,
                        (a, b) => prop_assert!(
                            false,
                            "rounds differ: {} vs {}",
                            a.is_ok(),
                            b.is_ok()
                        ),
                    }
                }
            }
        }
    }

    /// Regression (2026-12-24 audit): a drill day's break, the wait before an
    /// afternoon Muhurat session and a holiday were counted as quiet time, and
    /// an evening session was not counted at all.
    #[test]
    fn test_quiet_cap_millis_counts_only_the_session_in_force() {
        let hm = |h: u64, m: u64| h * 3_600 + m * 60;
        let second_part = Some((41_400, 45_000)); // 11:30 to 12:30
        let afternoon = Some((50_700, 56_400)); // 14:05 to 15:40
        let evening = Some((64_800, 70_200)); // 18:00 to 19:30
        for (gate, trading, special, want) in [
            (hm(11, 0), false, second_part, None),
            (hm(11, 30), false, second_part, Some(0)),
            (hm(11, 31), false, second_part, Some(60_000)),
            (hm(12, 30), false, second_part, None),
            (hm(14, 4), false, afternoon, None),
            (hm(15, 35), false, afternoon, Some(5_400_000)),
            (hm(18, 10), false, evening, Some(600_000)),
            (hm(9, 14), true, None, None),
            (hm(10, 0), true, None, Some(2_700_000)),
            (hm(15, 30), true, None, None),
            (hm(10, 0), false, None, None),
        ] {
            assert_eq!(
                quiet_cap_millis(gate, trading, special),
                want,
                "{gate} {trading} {special:?}"
            );
        }
    }

    /// The sweep notes quiet time on a trading day, at most since the open,
    /// and nothing at the same hour of a day with no session.
    #[test]
    fn test_sweep_notes_quiet_time_only_while_the_market_is_open() {
        for (trading, want) in [(true, vec![2_700, 2_700]), (false, Vec::new())] {
            let mut ingest = seeded(2);
            let gate = u64::from(IN_SESSION);
            let clock = (IN_SESSION, DAY);
            let begun =
                ingest.begin_silence_sweep_at(LATE_MILLIS, Instant::now(), clock, gate, trading);
            assert!(begun.is_none());
            assert!(ingest.step_silence_sweep().is_some());
            let noted: Vec<u32> = ingest
                .silence_sweep
                .quiet
                .read_day(DAY)
                .iter()
                .map(|q| q.longest_secs)
                .collect();
            assert_eq!(noted, want, "trading day: {trading}");
        }
    }

    fn seeded(count: u64) -> LiveIngest {
        let mut ingest = lane(None, 16);
        for id in 0..count {
            assert!(ingest.seed(100 + id, ExchangeSegment::NseFno, 0));
        }
        ingest
    }

    #[test]
    fn test_begin_silence_sweep_on_an_empty_detector_finishes_at_once() {
        let mut ingest = lane(None, 16);
        let done = ingest
            .begin_silence_sweep(LATE_MILLIS)
            .expect("an empty detector has nothing to step through");
        assert_eq!(
            (done.silent, done.never, done.named, done.tracked),
            (0, 0, 0, 0)
        );
        assert_eq!(done.now_millis, LATE_MILLIS);
        assert!(!ingest.idle_work_pending());
        assert_eq!(ingest.step_idle_work(), IdleStep::default());
    }

    #[test]
    fn test_step_silence_sweep_returns_done_only_at_the_end() {
        let mut ingest = seeded(5);
        assert!(ingest.step_silence_sweep().is_none(), "nothing pending");
        ingest.silence_sweep.set_step_slots(2);
        let begun = ingest.begin_silence_sweep_at(
            LATE_MILLIS,
            Instant::now(),
            (IN_SESSION, DAY),
            u64::from(IN_SESSION),
            true,
        );
        assert!(begun.is_none());
        assert!(ingest.idle_work_pending());
        assert!(ingest.step_silence_sweep().is_none(), "slots 0..2");
        assert!(ingest.step_silence_sweep().is_none(), "slots 2..4");
        let done = ingest.step_silence_sweep().expect("slot 4 ends the sweep");
        assert_eq!((done.silent, done.never, done.tracked), (5, 5, 5));
        assert_eq!(done.named, 5);
        assert!(!ingest.idle_work_pending());
        assert!(ingest.step_silence_sweep().is_none());
    }

    /// The idle arm steps the sweep after the seed and catch-up work, and
    /// hands the finished sweep out in `silence_done`.
    #[test]
    fn test_step_idle_work_steps_the_silence_sweep_last() {
        let mut ingest = seeded(3);
        ingest.silence_sweep.set_step_slots(2);
        let _ = ingest.begin_silence_sweep(LATE_MILLIS);
        let queued = ingest.queue_seed_batch(
            vec![SubscribeInstrument {
                security_id: 900,
                segment: ExchangeSegment::NseFno,
            }],
            1,
        );
        assert!(queued.is_none(), "the queue has room");
        let first = ingest.step_idle_work();
        assert!(first.seed_done.is_some(), "the seed batch goes first");
        assert!(first.silence_done.is_none());
        assert!(ingest.step_idle_work().silence_done.is_none());
        let last = ingest.step_idle_work();
        let done = last.silence_done.expect("the second silence step ends it");
        assert_eq!(done.tracked, 3, "the slot seeded mid-sweep waits");
        assert!(!ingest.idle_work_pending());
    }

    #[test]
    fn test_timer_overrun_keeps_the_pending_sweep_and_advances_one_step() {
        let (book, _rounds) = SubscribeReconcile::new(false);
        let mut ingest = lane(Some(&book), 16);
        let mut twin = lane(None, 16);
        for id in 0..6 {
            assert!(ingest.seed(100 + id, ExchangeSegment::NseFno, 0));
            assert!(twin.seed(100 + id, ExchangeSegment::NseFno, 0));
        }
        ingest.silence_sweep.set_step_slots(2);
        let clock = (IN_SESSION, DAY);
        let gate = u64::from(IN_SESSION);
        let at = Instant::now();
        // Start sweep over 6 slots (0..6). One idle step advances cursor 0 -> 2.
        assert!(
            ingest
                .begin_silence_sweep_at(LATE_MILLIS, at, clock, gate, true)
                .is_none()
        );
        assert!(ingest.step_silence_sweep().is_none());
        // A slot added mid-sweep waits for the next sweep (cursor preserved).
        assert!(ingest.seed(700, ExchangeSegment::NseFno, 0));
        let later = LATE_MILLIS + 30_000;
        // C5 O(1) p99 + anti-starvation: overrun #1 keeps cursor (2 -> 4) and
        // stays bounded to `step_slots = 2` (never resets to 0, never stalls
        // with u32::MAX).
        assert!(
            ingest
                .begin_silence_sweep_at(later, at, clock, gate, true)
                .is_none(),
            "overrun #1 advances slots 2..4 and stays bounded to step_slots"
        );
        assert_eq!(ingest.silence_sweep.overruns, 1);
        assert!(
            ingest.idle_work_pending(),
            "remaining 2 slots stay pending without losing cursor or reconcile"
        );
        // Even with ZERO idle steps between ticks, overrun #2 advances 4 -> 6
        // and finishes the sweep (proving zero high-slot starvation!).
        let finished = ingest
            .begin_silence_sweep_at(later + 30_000, at, clock, gate, true)
            .expect("overrun #2 finishes slots 4..6 with zero starvation");
        assert_eq!(ingest.silence_sweep.overruns, 2);
        let want = run_one_go(&twin, LATE_MILLIS, at, clock, gate);
        assert_eq!(
            (
                finished.silent,
                finished.never,
                finished.named,
                finished.worst,
                finished.tracked
            ),
            (
                want.silent,
                want.never,
                want.named,
                want.worst,
                want.tracked
            ),
            "every slot 0..6 was judged with zero skips and zero starvation"
        );
        assert_eq!((finished.now_millis, finished.tracked), (LATE_MILLIS, 6));
        assert!(!ingest.idle_work_pending(), "nothing is left pending");
        assert!(
            book.chunk().is_none(),
            "the preserved reconcile pass finished cleanly"
        );
        // The next timer starts a fresh sweep seeing the newly seeded 7th slot
        // and finishes in idle steps with no new overrun.
        assert!(
            ingest
                .begin_silence_sweep_at(later + 60_000, at, clock, gate, true)
                .is_none()
        );
        let mut done = None;
        while done.is_none() {
            done = ingest.step_silence_sweep();
        }
        let done = done.expect("fresh sweep finishes");
        assert_eq!((done.now_millis, done.tracked), (later + 60_000, 7));
        assert_eq!(
            ingest.silence_sweep.overruns, 2,
            "a sweep that finished in steps is no overrun"
        );
    }

    /// The equivalence proptest runs a third of its sweeps inside the
    /// session; this pins that the sliced finish takes the in-session
    /// dead-class report there (grace counter, then latch), and that it
    /// matches the one-go scan when today's calendar allows the page.
    #[test]
    fn test_sliced_sweep_in_session_runs_the_dead_class_report() {
        let now = IN_SESSION_MILLIS.start + 3_600_000;
        assert!(
            is_within_market_hours_ist(ist_secs_of_day_from_millis(now)),
            "the fixture instant is in session"
        );
        let mut sliced = lane(None, 16);
        let mut one_go = lane(None, 16);
        for id in 0..4 {
            assert!(sliced.seed(100 + id, ExchangeSegment::NseFno, 0));
            assert!(one_go.seed(100 + id, ExchangeSegment::NseFno, 0));
        }
        sliced.silence_sweep.set_step_slots(1);
        let gate = ist_secs_of_day_from_millis(now);
        let clock = (u32::try_from(gate).unwrap_or(0), DAY);
        let at = Instant::now();
        let allowed = silence_page_allowed_today();
        for scan in 0..DEAD_CLASS_SCANS_BEFORE_REPORT {
            // An explicit trading day for the sliced lane: the report must run.
            let mut done = sliced.begin_silence_sweep_at(now, at, clock, gate, true);
            while done.is_none() {
                done = sliced.step_silence_sweep();
            }
            let _ = run_one_go(&one_go, now, at, clock, gate);
            if scan + 1 < DEAD_CLASS_SCANS_BEFORE_REPORT {
                assert_eq!(sliced.dead_class_latch.load(Ordering::Relaxed), 0, "grace");
            }
        }
        assert_ne!(
            sliced.dead_class_latch.load(Ordering::Relaxed),
            0,
            "the in-session report latched the dead class"
        );
        if allowed {
            assert_eq!(
                sliced.dead_class_latch.load(Ordering::Relaxed),
                one_go.dead_class_latch.load(Ordering::Relaxed)
            );
        }
    }

    #[test]
    fn test_slots_added_mid_sweep_wait_for_the_next_sweep() {
        let mut ingest = seeded(3);
        ingest.silence_sweep.set_step_slots(1);
        let gate = u64::from(IN_SESSION);
        assert!(
            ingest
                .begin_silence_sweep_at(LATE_MILLIS, Instant::now(), (IN_SESSION, DAY), gate, true)
                .is_none()
        );
        assert!(ingest.step_silence_sweep().is_none());
        assert!(ingest.seed(700, ExchangeSegment::NseFno, 0));
        assert!(ingest.seed(701, ExchangeSegment::NseFno, 0));
        let mut done = None;
        while done.is_none() {
            done = ingest.step_silence_sweep();
        }
        let done = done.expect("finished");
        assert_eq!((done.tracked, done.silent), (3, 3));
        assert!(done.worst[..done.named].iter().all(|w| w.security_id < 700));
        let mut next = ingest.begin_silence_sweep_at(
            LATE_MILLIS,
            Instant::now(),
            (IN_SESSION, DAY),
            gate,
            true,
        );
        while next.is_none() {
            next = ingest.step_silence_sweep();
        }
        let next = next.expect("finished");
        assert_eq!(
            (next.tracked, next.silent),
            (5, 5),
            "the next sweep sees them"
        );
    }

    #[test]
    fn test_abandon_silence_sweep_leaves_nothing_pending() {
        let (book, _rounds) = SubscribeReconcile::new(false);
        let mut ingest = lane(Some(&book), 16);
        for id in 0..4 {
            assert!(ingest.seed(100 + id, ExchangeSegment::NseFno, 0));
        }
        ingest.silence_sweep.set_step_slots(1);
        assert!(ingest.begin_silence_sweep(LATE_MILLIS).is_none());
        assert!(ingest.step_silence_sweep().is_none());
        assert!(book.chunk().is_some(), "the reconcile pass is pending");
        ingest.abandon_silence_sweep();
        assert!(!ingest.idle_work_pending());
        assert!(ingest.step_silence_sweep().is_none());
        assert!(book.chunk().is_none(), "the reconcile pass is dropped too");
        ingest.abandon_silence_sweep();
        // A new sweep begins cleanly afterwards.
        assert!(ingest.begin_silence_sweep(LATE_MILLIS).is_none());
        assert!(book.chunk().is_some());
    }

    /// A pass left pending in the book by an earlier owner is dropped, not
    /// finished, and the new sweep takes its place.
    #[test]
    fn test_begin_silence_sweep_drops_a_stale_reconcile_pass() {
        let (book, _rounds) = SubscribeReconcile::new(false);
        let mut ingest = lane(Some(&book), 16);
        assert!(ingest.seed(100, ExchangeSegment::NseFno, 0));
        assert!(book.begin_chunked_at(Instant::now()));
        ingest.silence_sweep.set_step_slots(1);
        assert!(ingest.begin_silence_sweep(LATE_MILLIS).is_none());
        let done = ingest.step_silence_sweep().expect("one slot, one step");
        assert_eq!(done.tracked, 1);
        assert!(book.chunk().is_none(), "the pass was finished");
    }

    fn done_with(silent: u64, never: u64, gate_secs: u64, now_millis: u64) -> SilenceDone {
        let mut worst = [SilentInstrument::EMPTY; WORST_SILENT_NAMED];
        worst[0] = SilentInstrument {
            security_id: 42,
            segment: ExchangeSegment::NseFno,
            silent_millis: 600_000,
            expected_millis: 60_000,
            never_ticked: never > 0,
        };
        SilenceDone {
            silent,
            never,
            named: 1,
            worst,
            now_millis,
            gate_secs,
            page_allowed_today: true,
            tracked: 1_000,
            mcx_silent: 0,
            mcx_never: 0,
            mcx_named: 0,
            mcx_worst: [SilentInstrument::EMPTY; WORST_SILENT_NAMED],
            mcx_tracked: 0,
            date_ist: super::ist_date_from_millis(now_millis),
        }
    }

    #[test]
    fn test_silence_pager_judge_pages_on_the_second_scan_then_cools() {
        let gate = u64::from(IN_SESSION);
        let mut pager = SilencePager::default();
        let now = LATE_MILLIS;
        assert_eq!(
            pager.judge(&done_with(50, 0, gate, now)),
            PagerAction::Counting
        );
        assert_eq!(
            pager.judge(&done_with(50, 0, gate, now)),
            PagerAction::Paged
        );
        assert_eq!(
            pager.judge(&done_with(50, 0, gate, now)),
            PagerAction::Counting
        );
        assert_eq!(
            pager.judge(&done_with(0, 0, gate, now)),
            PagerAction::Cleared
        );
        // A new episode inside the 30 minutes does not page again.
        assert_eq!(
            pager.judge(&done_with(50, 0, gate, now + 60_000)),
            PagerAction::Counting
        );
        assert_eq!(
            pager.judge(&done_with(50, 0, gate, now + 90_000)),
            PagerAction::Counting
        );
        // Past the cooldown it does.
        let later = now + (SILENCE_PAGE_COOLDOWN_SECS + 1) * 1_000;
        assert_eq!(
            pager.judge(&done_with(50, 0, gate, later)),
            PagerAction::Paged
        );
    }

    /// Regression, 2026-12-24 audit: a page fired in the morning, then one to
    /// three slow stocks were quiet in every sweep. The latch cleared only at
    /// zero, so a large outage hours later neither paged nor logged.
    #[test]
    fn test_regression_a_few_slow_stocks_do_not_hold_the_page_latch() {
        let gate = u64::from(IN_SESSION);
        // First page for quiet instruments, then for a never-ticked one.
        for never in [0, 1] {
            let mut pager = SilencePager::default();
            let mut now = LATE_MILLIS;
            let mut judge = |went_quiet: u64, now: u64| {
                pager.judge(&done_with(went_quiet + never, never, gate, now))
            };
            assert_eq!(judge(50, now), PagerAction::Counting);
            assert_eq!(judge(50, now), PagerAction::Paged);
            for sweep in 0..=SILENCE_PAGE_COOLDOWN_SECS / 30 {
                now += 30_000;
                assert_eq!(judge(1 + sweep % 3, now), PagerAction::Counting);
            }
            // The outage: confirmed by a second sweep, then paged once.
            assert_eq!(judge(400, now + 30_000), PagerAction::Counting);
            assert_eq!(judge(400, now + 60_000), PagerAction::Paged);
            assert_eq!(judge(400, now + 90_000), PagerAction::Counting);
        }
    }

    /// The re-arm adds no page inside the 30 minutes: a count that keeps
    /// crossing the floor pages once per cooldown.
    #[test]
    fn test_a_count_crossing_the_floor_pages_once_per_cooldown() {
        let gate = u64::from(IN_SESSION);
        let mut pager = SilencePager::default();
        let mut pages = 0;
        // Two hours of 30 s sweeps, two over the floor of 10, two under.
        for sweep in 0..240u64 {
            let silent = if sweep % 4 < 2 { 11 } else { 9 };
            let now = LATE_MILLIS + sweep * 30_000;
            if pager.judge(&done_with(silent, 0, gate, now)) == PagerAction::Paged {
                pages += 1;
            }
        }
        assert_eq!(pages, 4, "one per 30 minutes over two hours");
    }

    /// Regression, 2026-12-24 audit: one dead contract paged at 09:16, then a
    /// lost subscribe left a hundred more never-ticked and nothing was written.
    /// The growth is logged once per new high, and never pages.
    #[test]
    fn test_regression_never_ticked_growth_after_the_page_is_logged_once() {
        let gate = u64::from(IN_SESSION);
        let mut pager = SilencePager::default();
        assert!(
            !pager.note_never_ticked_growth(5, 1_000),
            "nothing paged yet"
        );
        for want in [PagerAction::Counting, PagerAction::Paged] {
            assert_eq!(pager.judge(&done_with(1, 1, gate, LATE_MILLIS)), want);
        }
        assert_eq!(pager.never_high, 1);
        // The same one again: nothing to say.
        assert!(!pager.note_never_ticked_growth(1, 1_000));
        // A hundred more: no page (the page is once per session), one line.
        let grown = done_with(101, 101, gate, LATE_MILLIS);
        assert_eq!(pager.judge(&grown), PagerAction::Cleared);
        assert_eq!(pager.never_high, 101, "logged by the judge");
        assert!(!pager.note_never_ticked_growth(101, 1_000), "once");
        // Some tick and leave, then the count comes back: already said.
        assert!(!pager.note_never_ticked_growth(60, 1_000));
        assert!(!pager.note_never_ticked_growth(101, 1_000));
        assert!(pager.note_never_ticked_growth(102, 1_000));
    }

    /// Regression, 2026-12-24 audit: a socket carrying only options could go
    /// deaf with 0 instruments silent, so the pager watches the sockets on
    /// every in-session sweep, a clean one included, and never outside it.
    #[test]
    fn test_regression_the_pager_watches_sockets_on_a_clean_sweep() {
        let from = i64::try_from(LATE_MILLIS).expect("fits");
        let mut pager = SilencePager::default();
        let clean = done_with(0, 0, u64::from(IN_SESSION), LATE_MILLIS);
        assert_eq!(pager.judge(&clean), PagerAction::Cleared);
        assert_eq!(pager.deaf.watch_from, Some(from));
        let night = done_with(0, 0, 3 * 3_600, LATE_MILLIS);
        assert_eq!(pager.judge(&night), PagerAction::OutOfSession);
        assert_eq!(pager.deaf.watch_from, None);
    }

    #[test]
    fn test_silence_pager_judge_logs_below_the_floor_and_clears_out_of_session() {
        let gate = u64::from(IN_SESSION);
        let mut pager = SilencePager::default();
        assert_eq!(
            pager.judge(&done_with(2, 0, gate, LATE_MILLIS)),
            PagerAction::Counting
        );
        assert_eq!(
            pager.judge(&done_with(2, 0, gate, LATE_MILLIS)),
            PagerAction::Logged
        );
        assert_eq!(
            pager.judge(&done_with(2, 0, gate, LATE_MILLIS)),
            PagerAction::Counting
        );
        // 03:00 IST: out of session, every latch cleared.
        assert_eq!(
            pager.judge(&done_with(2, 0, 3 * 3_600, LATE_MILLIS)),
            PagerAction::OutOfSession
        );
        assert_eq!(pager, SilencePager::default());
        let mut holiday = done_with(50, 0, gate, LATE_MILLIS);
        holiday.page_allowed_today = false;
        // Not a trading day: no page whatever the count (Muhurat aside).
        if !muhurat_silence_check_due_now(gate) {
            assert_eq!(pager.judge(&holiday), PagerAction::OutOfSession);
        }
    }

    /// Wave 47 RT1-#6: after `15:30`/`15:45 IST` during live MCX hours
    /// (`15:45..23:30` summer / `15:45..23:55` winter IST), non-MCX segments
    /// stand down while `ExchangeSegment::McxComm` stays actively monitored
    /// and alerts if deaf.
    #[test]
    fn test_mcx_evening_silence_monitoring_stands_down_nse_and_alerts_deaf_mcx() {
        let ist_millis =
            |date: chrono::NaiveDate, h: u32, m: u32, s: u32| -> (u64, u64, (u32, i64)) {
                let secs_of_day = h * 3_600 + m * 60 + s;
                let utc_secs = date
                    .and_hms_opt(0, 0, 0)
                    .expect("midnight")
                    .and_utc()
                    .timestamp()
                    - i64::from(tickvault_common::constants::IST_UTC_OFFSET_SECONDS)
                    + i64::from(secs_of_day);
                let day = tickvault_storage::ltt_correction::date_ist_day(date);
                (
                    u64::try_from(utc_secs).expect("positive epoch") * 1_000,
                    u64::from(secs_of_day),
                    (secs_of_day, day),
                )
            };
        let sweep_once =
            |ingest: &mut LiveIngest, now_ms: u64, gate: u64, clock: (u32, i64)| -> SilenceDone {
                let mut done =
                    ingest.begin_silence_sweep_at(now_ms, Instant::now(), clock, gate, true);
                while done.is_none() {
                    done = ingest.step_silence_sweep();
                }
                done.expect("sweep finishes")
            };

        // 1. Summer evening (US DST active -> MCX closes 23:30 IST).
        let summer = chrono::NaiveDate::from_ymd_opt(2026, 7, 15).expect("summer date");
        let (seed_ms, _, _) = ist_millis(summer, 9, 0, 0);
        let (evening_ms, evening_gate, evening_clock) = ist_millis(summer, 17, 0, 0);
        let mut ingest = lane(None, 16);
        ingest.silence_sweep.set_step_slots(2);
        // Seed NSE (closed at 17:00) + MCX (live at 17:00).
        for sid in [101u64, 102, 103] {
            assert!(ingest.seed(sid, ExchangeSegment::NseFno, seed_ms));
        }
        for sid in [201u64, 202] {
            assert!(ingest.seed(sid, ExchangeSegment::McxComm, seed_ms));
            // Healthy recent ticks on MCX at 16:59:55 IST.
            let _ = ingest.detector.observe(TickObservation {
                key: (sid, ExchangeSegment::McxComm),
                ltt_epoch_secs: u32::try_from((evening_ms - 5_000) / 1_000).expect("ltt"),
                volume: 10,
                open_interest: 100,
                recv_monotonic_millis: evening_ms - 5_000,
            });
        }
        let mut pager = SilencePager::default();
        // NSE is silent at 17:00 IST, MCX is healthy -> Cleared (zero false page)
        // and non-MCX dead-class latch stays 0.
        let healthy = sweep_once(&mut ingest, evening_ms, evening_gate, evening_clock);
        assert!(healthy.silent >= 3, "NSE slots are silent after close");
        assert_eq!(healthy.mcx_tracked, 2);
        assert_eq!(healthy.mcx_silent, 0);
        assert_eq!(pager.judge(&healthy), PagerAction::Cleared);
        assert_eq!(ingest.dead_class_latch.load(Ordering::Relaxed), 0);

        // 2. Now test deaf MCX + silent NSE at 17:00 IST: MCX must page on the
        //    2nd scan and latch ONLY the MCX_COMM bit (never NSE_FNO).
        let mut deaf_ingest = lane(None, 16);
        deaf_ingest.silence_sweep.set_step_slots(2);
        for sid in [101u64, 102] {
            assert!(deaf_ingest.seed(sid, ExchangeSegment::NseFno, seed_ms));
        }
        for sid in [201u64, 202] {
            assert!(deaf_ingest.seed(sid, ExchangeSegment::McxComm, seed_ms));
        }
        let mut deaf_pager = SilencePager::default();
        let d1 = sweep_once(&mut deaf_ingest, evening_ms, evening_gate, evening_clock);
        assert_eq!(d1.mcx_tracked, 2);
        assert_eq!(d1.mcx_silent, 2);
        assert_eq!(d1.mcx_never, 2);
        assert_eq!(d1.mcx_worst[0].segment, ExchangeSegment::McxComm);
        assert_eq!(deaf_pager.judge(&d1), PagerAction::Counting);
        let d2 = sweep_once(
            &mut deaf_ingest,
            evening_ms + 30_000,
            evening_gate + 30,
            (evening_clock.0 + 30, evening_clock.1),
        );
        assert_eq!(deaf_pager.judge(&d2), PagerAction::Paged);
        let mcx_bit = 1u8 << segment_class_index(ExchangeSegment::McxComm);
        let nse_bit = 1u8 << segment_class_index(ExchangeSegment::NseFno);
        let latch = deaf_ingest.dead_class_latch.load(Ordering::Relaxed);
        assert_eq!(
            latch & mcx_bit,
            mcx_bit,
            "deaf MCX must latch MCX_COMM during MCX evening hours"
        );
        assert_eq!(
            latch & nse_bit,
            0,
            "closed NSE_FNO must remain stood down after 15:30 IST"
        );

        // 3. At 23:30:00 IST in summer, MCX has closed -> OutOfSession & latch cleared.
        let (close_ms, close_gate, close_clock) = ist_millis(summer, 23, 30, 0);
        let closed = sweep_once(&mut deaf_ingest, close_ms, close_gate, close_clock);
        assert_eq!(deaf_pager.judge(&closed), PagerAction::OutOfSession);
        assert_eq!(deaf_ingest.dead_class_latch.load(Ordering::Relaxed), 0);

        // 4. Winter evening (US standard time -> MCX closes 23:55 IST):
        //    23:40 IST is STILL active for MCX; 23:55 IST stands down.
        let winter = chrono::NaiveDate::from_ymd_opt(2026, 12, 16).expect("winter date");
        let (w_seed_ms, _, _) = ist_millis(winter, 9, 0, 0);
        let (w_2340_ms, w_2340_gate, w_2340_clock) = ist_millis(winter, 23, 40, 0);
        let mut winter_ingest = lane(None, 16);
        assert!(winter_ingest.seed(301, ExchangeSegment::McxComm, w_seed_ms));
        let mut winter_pager = SilencePager::default();
        let w1 = sweep_once(&mut winter_ingest, w_2340_ms, w_2340_gate, w_2340_clock);
        assert_eq!(winter_pager.judge(&w1), PagerAction::Counting);
        let w2 = sweep_once(
            &mut winter_ingest,
            w_2340_ms + 30_000,
            w_2340_gate + 30,
            (w_2340_clock.0 + 30, w_2340_clock.1),
        );
        assert_eq!(
            winter_pager.judge(&w2),
            PagerAction::Paged,
            "winter MCX remains actively monitored at 23:40 IST until 23:55 IST"
        );
        let (w_2355_ms, w_2355_gate, w_2355_clock) = ist_millis(winter, 23, 55, 0);
        let w_end = sweep_once(&mut winter_ingest, w_2355_ms, w_2355_gate, w_2355_clock);
        assert_eq!(winter_pager.judge(&w_end), PagerAction::OutOfSession);
        assert_eq!(winter_ingest.dead_class_latch.load(Ordering::Relaxed), 0);
    }

    /// Wave 58 (Quote 73): GIFTNIFTY (`5024`, `IDX_I`) and far-expiry LEAPs
    /// must NOT fire `RISK-GAP-03` (`done.silent == 0 && done.never == 0`) AND
    /// must NOT inflate `tv_subscribe_reconcile_missing`, while live indices
    /// still count as delivering and real dead instruments still trigger both.
    #[test]
    fn test_wave58_giftnifty_and_far_expiry_leaps_excluded_from_alarm_and_reconcile_missing() {
        use tickvault_core::pipeline::tick_gap_detector::LIVE_ATTACH_WARMUP_MILLIS;
        let gift_id = tickvault_common::constants::GIFTNIFTY_INDEX_SECURITY_ID;
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();

        metrics::with_local_recorder(&recorder, || {
            let (book, _rounds) = SubscribeReconcile::new(false);
            let (tx, _rx) = mpsc::channel(4);
            let t0 = Instant::now();
            let subs = vec![
                SubscribeInstrument {
                    security_id: 13,
                    segment: ExchangeSegment::IdxI,
                },
                SubscribeInstrument {
                    security_id: gift_id,
                    segment: ExchangeSegment::IdxI,
                },
                SubscribeInstrument {
                    security_id: 700_001,
                    segment: ExchangeSegment::NseFno,
                },
                SubscribeInstrument {
                    security_id: 700_002,
                    segment: ExchangeSegment::NseFno,
                },
            ];
            book.record_subscribed_at(&tx, &subs, t0);

            let mut ingest = lane(Some(&book), 16);
            ingest.detector = TickGapDetector::with_capacity(16, DetectorConfig::live_lane());
            ingest.silence_sweep.set_step_slots(2);

            let seed_ms = 1_000_u64;
            for inst in &subs {
                assert!(ingest.seed(inst.security_id, inst.segment, seed_ms));
            }
            // Mark 700_001 as a 2027-2030 far-expiry LEAP.
            ingest
                .detector
                .mark_far_expiry((700_001, ExchangeSegment::NseFno));

            // NIFTY (13, IDX_I) ticks live; 700_002 (near option) stays dead.
            let scan_ms = seed_ms + LIVE_ATTACH_WARMUP_MILLIS + 120_000;
            for step in 0..8_u64 {
                let ts = scan_ms - (8 - step) * 1_000;
                let _ = ingest.detector.observe(TickObservation {
                    key: (13, ExchangeSegment::IdxI),
                    ltt_epoch_secs: u32::try_from(ts / 1_000).expect("ltt"),
                    volume: 0,
                    open_interest: 0,
                    recv_monotonic_millis: ts,
                });
            }

            let reconcile_at =
                t0 + Duration::from_secs(crate::subscribe_reconcile::RECONCILE_DELTA_SECS + 10);
            let (done, _) = run_sliced(
                &mut ingest,
                scan_ms,
                reconcile_at,
                (IN_SESSION, DAY),
                u64::from(IN_SESSION),
                2,
            );

            // Only the real dead near-expiry option (700_002) counts toward RISK-GAP-03.
            assert_eq!(done.silent, 1, "only 700_002 should be silent");
            assert_eq!(done.never, 1, "only 700_002 should be never-ticked");
            assert_eq!(done.worst[0].security_id, 700_002);
        });

        let rendered = handle.render();
        let expected_missing = format!("{} 1", crate::subscribe_reconcile::RECONCILE_MISSING_GAUGE);
        assert!(
            rendered.lines().any(|l| l == expected_missing),
            "only real dead contract 700_002 (not GIFTNIFTY or LEAP 700_001) should count in \
             tv_subscribe_reconcile_missing: {rendered}"
        );

        // Now verify a clean lane with ONLY NIFTY (live) + GIFTNIFTY (never) + LEAP (never)
        // never triggers RISK-GAP-03 and reports 0 missing in subscribe_reconcile.
        let clean_rec = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let clean_handle = clean_rec.handle();
        metrics::with_local_recorder(&clean_rec, || {
            let (book, _rounds) = SubscribeReconcile::new(false);
            let (tx, _rx) = mpsc::channel(4);
            let t0 = Instant::now();
            let subs = vec![
                SubscribeInstrument {
                    security_id: 13,
                    segment: ExchangeSegment::IdxI,
                },
                SubscribeInstrument {
                    security_id: gift_id,
                    segment: ExchangeSegment::IdxI,
                },
                SubscribeInstrument {
                    security_id: 700_001,
                    segment: ExchangeSegment::NseFno,
                },
            ];
            book.record_subscribed_at(&tx, &subs, t0);
            let mut ingest = lane(Some(&book), 16);
            ingest.detector = TickGapDetector::with_capacity(16, DetectorConfig::live_lane());
            let seed_ms = 1_000_u64;
            for inst in &subs {
                assert!(ingest.seed(inst.security_id, inst.segment, seed_ms));
            }
            ingest
                .detector
                .mark_far_expiry((700_001, ExchangeSegment::NseFno));
            let scan_ms = seed_ms + LIVE_ATTACH_WARMUP_MILLIS + 120_000;
            for step in 0..8_u64 {
                let ts = scan_ms - (8 - step) * 1_000;
                let _ = ingest.detector.observe(TickObservation {
                    key: (13, ExchangeSegment::IdxI),
                    ltt_epoch_secs: u32::try_from(ts / 1_000).expect("ltt"),
                    volume: 0,
                    open_interest: 0,
                    recv_monotonic_millis: ts,
                });
            }
            let reconcile_at =
                t0 + Duration::from_secs(crate::subscribe_reconcile::RECONCILE_DELTA_SECS + 10);
            let (done, _) = run_sliced(
                &mut ingest,
                scan_ms,
                reconcile_at,
                (IN_SESSION, DAY),
                u64::from(IN_SESSION),
                2,
            );
            assert_eq!((done.silent, done.never), (0, 0));
            let mut pager = SilencePager::default();
            assert_eq!(pager.judge(&done), PagerAction::Cleared);
        });
        let clean_rendered = clean_handle.render();
        let expected_zero = format!("{} 0", crate::subscribe_reconcile::RECONCILE_MISSING_GAUGE);
        assert!(
            clean_rendered.lines().any(|l| l == expected_zero),
            "clean Quote 73 lane must report 0 missing in subscribe_reconcile: {clean_rendered}"
        );
    }
}
