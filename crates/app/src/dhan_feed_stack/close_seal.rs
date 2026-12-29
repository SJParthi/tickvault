//! The day's last candle bars are sealed at the close, not at shutdown (plan
//! item PR23, 2026-11-23).
//!
//! The catch-up seal's cutoff is `min(watermark, wall) − margin`. The
//! watermark is the newest vendor trade stamp, and it stops moving with the
//! last trade of the session, so the cutoff stops about 240 s before the
//! close. The day's last bars (every bucket ending after about 15:36, and the
//! last 15, 30 and 60 minute bars) then waited for the shutdown seal, and a
//! crash before shutdown left them to the next boot's WAL replay.
//!
//! From the session end plus the lateness margin plus one sweep interval
//! (15:49:05 IST on a regular day), [`close_seal_cutoff`] gives a second
//! cutoff: the end plus [`LONGEST_BUCKET_SECS`], capped at the next session's
//! start that day and at midnight. The catch-up takes the larger of the two,
//! so the same sliced sweep (O(1) to start, 256 slots a step on the drain's
//! idle arm) seals every bar of the session. Nothing is sealed earlier than a
//! late trade (up to the margin) could still reach it: the fold refuses
//! trades stamped at or after the end, and the term starts only once the
//! margin has passed.
//!
//! The sessions of one IST day are kept in a [`ClosePlan`], rebuilt once a
//! day (one calendar check, one Muhurat probe). The regular `[09:00, 15:45)`
//! session is in every day's plan, trading day or not, because the fold
//! admits trades there by time of day alone (a weekend daytime Muhurat or a
//! mock trading Saturday folds them too). A Muhurat evening session is the
//! fold's own evening window ([`super::mid_session_exit::muhurat_exit_window`]).
//! The one exception (2026-12-25): a special day whose published session ends
//! before 15:30 has that session alone, in the fold and here.
//!
//! # Honest limits
//! - The close term reads the box clock alone, where the usual cutoff is
//!   capped by `min(watermark, wall)`, and it starts 5 s after the lateness
//!   margin (245 − 240). A box clock more than about 5 s ahead of exchange
//!   time at the close therefore seals the day's last buckets before a trade
//!   stamped just before the end and delivered at the full 240 s margin; that
//!   trade then lands as a late amendment of the sealed bar, as any trade
//!   past the margin does. The clock-offset page (`CLOCK-SKEW-01`, over 1 ms
//!   for 5 minutes) watches the box clock, so this needs an unpaged clock
//!   error 5,000 times that threshold.
//! - The drain's wall reading comes from two clocks that are not ordered (a
//!   frame's receipt stamp and the catch-up timer's `now`), so within about a
//!   second of midnight the IST day can read back and forth and the plan is
//!   rebuilt more than once (each rebuild is cheap and allocation-free; the
//!   no-calendar `warn!` can then repeat, never in production, where the
//!   calendar is installed before the lane starts).
//!
//! # Complexity
//! [`close_seal_cutoff`] is O(sessions), at most 2, no allocation.

use tickvault_common::constants::{
    EXCHANGE_SEGMENT_MCX_COMM, MCX_ARRIVAL_GRACE_SECS, MCX_CLOSE_WINTER_SECS_OF_DAY_IST,
    MCX_OPEN_SECS_OF_DAY_IST, SECONDS_PER_DAY, TICK_PERSIST_END_SECS_OF_DAY_IST,
    TICK_PERSIST_START_SECS_OF_DAY_IST,
};
use tickvault_common::session_window::mcx_persist_end_secs_of_day_ist;
use tickvault_trading::candles::{TF_COUNT, TfIndex};

use super::{CATCHUP_LATENESS_MARGIN_SECS, CATCHUP_SEAL_INTERVAL_SECS};

/// One catch-up sweep interval past `mcx_persist_end_secs_of_day_ist(date)`
/// (`23:34:05` summer / `23:59:05` winter IST, strictly `< 86_400`).
pub const MCX_CLOSE_SEAL_MARGIN_SECS: u32 = CATCHUP_SEAL_INTERVAL_SECS as u32;

const _: () = assert!(
    MCX_CLOSE_WINTER_SECS_OF_DAY_IST + MCX_ARRIVAL_GRACE_SECS + MCX_CLOSE_SEAL_MARGIN_SECS
        < SECONDS_PER_DAY,
    "MCX winter close-seal fire time (23:59:05 IST = 86_345) must stay strictly < 86_400"
);

/// The longest candle bucket the fold carries, in seconds (3,600 today).
pub const LONGEST_BUCKET_SECS: u32 = longest_bucket_secs();

const fn longest_bucket_secs() -> u32 {
    let mut longest = 0_u32;
    let mut i = 0;
    while i < TF_COUNT {
        let secs = TfIndex::ALL[i].seconds_per_bucket();
        if secs > longest {
            longest = secs;
        }
        i += 1;
    }
    longest
}

const _: () = {
    let mut i = 0;
    while i < TF_COUNT {
        assert!(
            TfIndex::ALL[i].seconds_per_bucket() <= LONGEST_BUCKET_SECS,
            "LONGEST_BUCKET_SECS must cover every timeframe"
        );
        i += 1;
    }
};

/// How long after a session end the close term starts: the lateness margin
/// a quiet bucket waits for, plus one catch-up sweep interval (245 s).
pub const CLOSE_SEAL_DELAY_SECS: u32 =
    CATCHUP_LATENESS_MARGIN_SECS + CATCHUP_SEAL_INTERVAL_SECS as u32;

/// Sessions one IST day can hold: the regular one and a Muhurat evening.
const MAX_SESSIONS: usize = 2;

/// The close-seal cutoff, or 0 when no session qualifies.
///
/// `wall` and `watermark` are IST epoch seconds; `sessions` are `[start,
/// end)` IST epoch seconds of one day (end exclusive); `day_end` is that
/// day's next midnight. A session qualifies when `end + CLOSE_SEAL_DELAY_SECS
/// <= wall` and `watermark >= start` (this process folded a trade of it, or
/// later). The LATEST qualifying session gives `min(end +
/// LONGEST_BUCKET_SECS, next session start that day, day_end)`.
///
/// # Complexity
/// O(sessions), pure, no allocation.
#[must_use]
pub fn close_seal_cutoff(wall: u32, watermark: u32, sessions: &[(u32, u32)], day_end: u32) -> u32 {
    let mut chosen: Option<(u32, u32)> = None;
    for &(start, end) in sessions {
        let due = end.saturating_add(CLOSE_SEAL_DELAY_SECS) <= wall;
        if due && watermark >= start && chosen.is_none_or(|(s, _)| start >= s) {
            chosen = Some((start, end));
        }
    }
    let Some((start, end)) = chosen else {
        return 0;
    };
    let mut cutoff = end.saturating_add(LONGEST_BUCKET_SECS).min(day_end);
    for &(next_start, _) in sessions {
        if next_start > start {
            cutoff = cutoff.min(next_start);
        }
    }
    cutoff
}

/// The sessions of one IST day, for [`close_seal_cutoff`]. `Copy`, fixed size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClosePlan {
    /// The IST day (IST epoch seconds / 86,400) the plan is for; `i64::MIN`
    /// when unset.
    pub ist_day: i64,
    sessions: [(u32, u32); MAX_SESSIONS],
    len: u8,
    day_end: u32,
}

impl ClosePlan {
    /// No plan: every cutoff is 0 and the next wall reading rebuilds it.
    pub const UNSET: Self = Self {
        ist_day: i64::MIN,
        sessions: [(0, 0); MAX_SESSIONS],
        len: 0,
        day_end: 0,
    };

    /// The plan for IST day `ist_day`: the regular `[09:00, 15:45)` session
    /// when `regular`, plus `muhurat` (`[start, end)` IST seconds of day) when
    /// given, sorted by start. A day that does not fit in `u32` seconds gets
    /// no sessions. Pure, O(1).
    #[must_use]
    pub fn build(ist_day: i64, regular: bool, muhurat: Option<(u32, u32)>) -> Self {
        let mut plan = Self {
            ist_day,
            ..Self::UNSET
        };
        let Some(day_start) = ist_day
            .checked_mul(i64::from(SECONDS_PER_DAY))
            .and_then(|s| u32::try_from(s).ok())
        else {
            return plan;
        };
        plan.day_end = day_start.saturating_add(SECONDS_PER_DAY);
        let mut push = |(start, end): (u32, u32)| {
            if let Some(slot) = plan.sessions.get_mut(usize::from(plan.len)) {
                *slot = (
                    day_start.saturating_add(start),
                    day_start.saturating_add(end),
                );
                plan.len = plan.len.saturating_add(1);
            }
        };
        if regular {
            push((
                TICK_PERSIST_START_SECS_OF_DAY_IST,
                TICK_PERSIST_END_SECS_OF_DAY_IST,
            ));
        }
        if let Some(window) = muhurat {
            push(window);
        }
        if let [a, b] = &mut plan.sessions
            && plan.len == 2
        {
            if b.0 < a.0 {
                std::mem::swap(a, b);
            }
            // Wave-32 Hostile Review #2: a configured Muhurat session that
            // overlaps or abuts `[09:00, 15:45)` (e.g. `(09:00, 16:00)` or
            // `(08:00, 18:00)`) forms ONE continuous trading session. Merging
            // in place keeps `plan.sessions` strictly disjoint so
            // `close_seal_cutoff` never force-seals live Muhurat bars at
            // `15:45 + delay` and never drops the true end-of-session close.
            if b.0 <= a.1 {
                a.1 = a.1.max(b.1);
                *b = (0, 0);
                plan.len = 1;
            }
        }
        plan
    }

    /// The plan for IST day `ist_day` from the installed trading calendar:
    /// the regular `[09:00, 15:45)` session on EVERY day, plus the date's
    /// Muhurat evening window. With no calendar installed, the regular
    /// session only, and `true` in the second slot (the caller logs it).
    ///
    /// The regular session is in every day's plan, trading day or not,
    /// because the fold admits trades in `[09:00, 15:45)` by time of day
    /// alone, whatever the calendar says: a daytime Muhurat on a weekend (the
    /// shipped 2026 shape, Sunday 2026-11-08, 14:05 to 15:40) or an NSE mock
    /// trading Saturday folds trades there, and their last bars need the same
    /// close seal (PR23 review, 2026-11-22: gating it on the trading-day flag
    /// left those days to the shutdown seal). A day with no trade costs
    /// nothing: the term needs this process to have folded a trade of the
    /// session (the watermark at or past its start).
    ///
    /// A special day whose session ends before 15:30 IST has that session
    /// alone (owner, 2026-12-25): the fold takes no trade outside it, so its
    /// last bars are sealed 245 s after its own end, not at 15:49:05.
    ///
    /// O(1): one calendar check and a few hash probes.
    #[must_use]
    pub fn for_installed_calendar(ist_day: i64) -> (Self, bool) {
        let own = u32::try_from(ist_day)
            .ok()
            .and_then(tickvault_common::market_hours::own_session_on_ist_day);
        if let Some((start, end)) = own
            && end < TICK_PERSIST_END_SECS_OF_DAY_IST
        {
            return (Self::build(ist_day, false, Some((start, end))), false);
        }
        let day_start = ist_day.saturating_mul(i64::from(SECONDS_PER_DAY));
        let date = chrono::DateTime::from_timestamp(day_start, 0).map(|t| t.date_naive());
        let info = date.and_then(tickvault_common::market_hours::installed_calendar_session_day);
        match info {
            Some(info) => {
                let muhurat = if info.muhurat_end_secs.is_some() {
                    super::mid_session_exit::muhurat_exit_window(day_start)
                } else {
                    None
                };
                (Self::build(ist_day, true, muhurat), false)
            }
            None => (Self::build(ist_day, true, None), true),
        }
    }

    /// The plan's sessions, `[start, end)` IST epoch seconds. O(1).
    #[must_use]
    pub fn sessions(&self) -> &[(u32, u32)] {
        self.sessions.get(..usize::from(self.len)).unwrap_or(&[])
    }

    /// [`close_seal_cutoff`] for this plan, or 0 when `wall` is not on the
    /// plan's day. O(sessions).
    #[must_use]
    pub fn cutoff(&self, wall: u32, watermark: u32) -> u32 {
        if i64::from(wall / SECONDS_PER_DAY) != self.ist_day {
            return 0;
        }
        close_seal_cutoff(wall, watermark, self.sessions(), self.day_end)
    }

    /// Per-segment close-seal cutoff for `segment` (Wave 47 Quote 71, Wave 48 C1):
    /// - Non-MCX segments (`segment != EXCHANGE_SEGMENT_MCX_COMM`) use the
    ///   regular NSE/BSE + Muhurat plan (`15:49:05 IST` on regular days).
    /// - `EXCHANGE_SEGMENT_MCX_COMM` (`5`) checks non-regular Muhurat /
    ///   special-day sessions in `self.sessions()` FIRST so Muhurat MCX bars
    ///   seal cleanly at the Muhurat close; on regular trading days it is
    ///   NEVER force-sealed at `15:49:05` and seals cleanly at
    ///   [`mcx_close_seal_fire_secs_of_day_ist`] (`23:34:05` summer /
    ///   `23:59:05` winter IST, strictly `< 86_400`).
    ///
    /// Pure, O(1), zero allocation.
    #[must_use]
    pub fn cutoff_for_segment(&self, wall: u32, watermark: u32, segment: u8) -> u32 {
        if segment == EXCHANGE_SEGMENT_MCX_COMM {
            if i64::from(wall / SECONDS_PER_DAY) != self.ist_day {
                return 0;
            }
            let day_start = self.day_end.saturating_sub(SECONDS_PER_DAY);
            let regular_nse = (
                day_start.saturating_add(TICK_PERSIST_START_SECS_OF_DAY_IST),
                day_start.saturating_add(TICK_PERSIST_END_SECS_OF_DAY_IST),
            );
            let mut has_regular_nse = false;
            let mut special = [(0u32, 0u32); MAX_SESSIONS];
            let mut special_len = 0usize;
            for &session in self.sessions() {
                if session == regular_nse {
                    has_regular_nse = true;
                } else if let Some(slot) = special.get_mut(special_len) {
                    *slot = session;
                    special_len += 1;
                }
            }
            if !has_regular_nse && special_len > 0 {
                return close_seal_cutoff(wall, watermark, &special[..special_len], self.day_end);
            }
            mcx_close_seal_cutoff(wall, watermark, self.ist_day)
        } else {
            self.cutoff(wall, watermark)
        }
    }
}

/// Returns `true` iff `segment` is eligible for the NSE/BSE `15:49:05 IST`
/// close seal (`segment != EXCHANGE_SEGMENT_MCX_COMM`), sparing live MCX
/// candles that trade through `23:30`/`23:55 IST`. Pure, O(1).
#[must_use]
pub const fn segment_eligible_for_nse_close_seal(segment: u8) -> bool {
    segment != EXCHANGE_SEGMENT_MCX_COMM
}

/// IST seconds-of-day at which the MCX Choice B close seal fires for `date`:
/// `mcx_persist_end_secs_of_day_ist(date) + MCX_CLOSE_SEAL_MARGIN_SECS`
/// (`23:34:05` = `84_845` in US DST summer, `23:59:05` = `86_345` in winter;
/// strictly `< SECONDS_PER_DAY`). Pure, O(1), zero allocation.
#[must_use]
pub fn mcx_close_seal_fire_secs_of_day_ist(date: chrono::NaiveDate) -> u32 {
    mcx_persist_end_secs_of_day_ist(date).saturating_add(MCX_CLOSE_SEAL_MARGIN_SECS)
}

/// Close-seal cutoff for `EXCHANGE_SEGMENT_MCX_COMM` on IST day `ist_day`.
///
/// Checks Muhurat / special-day sessions (`own_session_on_ist_day` and
/// holiday Muhurat windows) FIRST (Wave 48 C1) so Muhurat MCX bars seal
/// cleanly after the Muhurat close instead of waiting until `23:34:05`.
/// On regular weekdays returns `0` before [`mcx_close_seal_fire_secs_of_day_ist`]
/// (including at `15:49:05` when NSE/BSE closes) or if no trade of the day has
/// been folded yet; once `wall >= day_start + mcx_close_seal_fire_secs_of_day_ist(date)`
/// and `watermark >= day_start + MCX_OPEN_SECS_OF_DAY_IST`, returns
/// `min(day_start + mcx_persist_end + LONGEST_BUCKET_SECS, day_end)`.
/// Pure, O(1), zero allocation.
#[must_use]
pub fn mcx_close_seal_cutoff(wall: u32, watermark: u32, ist_day: i64) -> u32 {
    if i64::from(wall / SECONDS_PER_DAY) != ist_day {
        return 0;
    }
    let Some(day_start) = ist_day
        .checked_mul(i64::from(SECONDS_PER_DAY))
        .and_then(|s| u32::try_from(s).ok())
    else {
        return 0;
    };
    let Some(date) =
        chrono::DateTime::from_timestamp(i64::from(day_start), 0).map(|t| t.date_naive())
    else {
        return 0;
    };
    let day_end = day_start.saturating_add(SECONDS_PER_DAY);
    if let Ok(day_u32) = u32::try_from(ist_day)
        && let Some((start, end)) = tickvault_common::market_hours::own_session_on_ist_day(day_u32)
    {
        let session = [(
            day_start.saturating_add(start),
            day_start.saturating_add(end),
        )];
        return close_seal_cutoff(wall, watermark, &session, day_end);
    }
    if let Some(info) = tickvault_common::market_hours::installed_calendar_session_day(date) {
        if !info.trading
            && info.muhurat_end_secs.is_some()
            && let Some((start, end)) =
                super::mid_session_exit::muhurat_exit_window(i64::from(day_start))
        {
            let session = [(
                day_start.saturating_add(start),
                day_start.saturating_add(end),
            )];
            return close_seal_cutoff(wall, watermark, &session, day_end);
        }
        if info.trading && tickvault_common::market_hours::is_weekend_date(date) {
            let session = [(
                day_start.saturating_add(TICK_PERSIST_START_SECS_OF_DAY_IST),
                day_start.saturating_add(TICK_PERSIST_END_SECS_OF_DAY_IST),
            )];
            return close_seal_cutoff(wall, watermark, &session, day_end);
        }
    }
    let mcx_start = day_start.saturating_add(MCX_OPEN_SECS_OF_DAY_IST);
    if watermark < mcx_start {
        return 0;
    }
    let fire_at = day_start.saturating_add(mcx_close_seal_fire_secs_of_day_ist(date));
    if wall < fire_at {
        return 0;
    }
    let persist_end = day_start.saturating_add(mcx_persist_end_secs_of_day_ist(date));
    persist_end.saturating_add(LONGEST_BUCKET_SECS).min(day_end)
}

#[cfg(test)]
mod close_seal_cutoff_tests {
    use super::*;
    use proptest::prelude::*;
    use tickvault_common::constants::{
        MUHURAT_PERSIST_END_SECS_OF_DAY_IST, MUHURAT_PERSIST_START_SECS_OF_DAY_IST,
    };

    /// An IST day (IST epoch seconds / 86,400).
    const DAY: i64 = 20_594;
    const DAY_START: u32 = 20_594 * 86_400;

    const fn at(h: u32, m: u32, s: u32) -> u32 {
        DAY_START + h * 3_600 + m * 60 + s
    }

    fn regular() -> ClosePlan {
        ClosePlan::build(DAY, true, None)
    }

    #[test]
    fn test_longest_bucket_secs_is_the_hour() {
        assert_eq!(LONGEST_BUCKET_SECS, 3_600);
        assert_eq!(CLOSE_SEAL_DELAY_SECS, 245);
    }

    #[test]
    fn test_close_seal_cutoff_zero_until_end_plus_margin_plus_interval() {
        let plan = regular();
        assert_eq!(plan.cutoff(at(15, 49, 4), at(15, 39, 50)), 0);
        assert_eq!(plan.cutoff(at(15, 49, 5), at(15, 39, 50)), at(16, 45, 0));
        assert_eq!(plan.cutoff(at(16, 20, 0), at(15, 39, 50)), at(16, 45, 0));
    }

    #[test]
    fn test_close_seal_cutoff_zero_without_session_trade() {
        let plan = regular();
        // No trade folded today (yesterday's watermark, or an empty boot).
        assert_eq!(plan.cutoff(at(15, 50, 0), 0), 0);
        assert_eq!(plan.cutoff(at(15, 50, 0), DAY_START - 600), 0);
        assert_eq!(plan.cutoff(at(15, 50, 0), at(8, 59, 59)), 0);
        assert_eq!(plan.cutoff(at(15, 50, 0), at(9, 0, 0)), at(16, 45, 0));
    }

    #[test]
    fn test_close_seal_cutoff_capped_at_next_session_start() {
        let plan = ClosePlan::build(
            DAY,
            true,
            Some((
                MUHURAT_PERSIST_START_SECS_OF_DAY_IST,
                MUHURAT_PERSIST_END_SECS_OF_DAY_IST,
            )),
        );
        // A session starting at 16:00 would cut the regular term there.
        let early = close_seal_cutoff(
            at(15, 49, 5),
            at(15, 39, 0),
            &[(at(9, 0, 0), at(15, 45, 0)), (at(16, 0, 0), at(17, 0, 0))],
            DAY_START + 86_400,
        );
        assert_eq!(early, at(16, 0, 0));
        // The fold's evening window (18:00) is past 16:45: no cap needed.
        assert_eq!(plan.cutoff(at(15, 49, 5), at(15, 39, 0)), at(16, 45, 0));
        // Before the evening end + delay, an evening trade leaves the regular
        // term in place.
        assert_eq!(plan.cutoff(at(19, 0, 0), at(18, 30, 0)), at(16, 45, 0));
    }

    #[test]
    fn test_close_seal_cutoff_capped_at_midnight() {
        let day_end = DAY_START + 86_400;
        let cutoff = close_seal_cutoff(
            at(23, 55, 0),
            at(23, 0, 0),
            &[(at(22, 0, 0), at(23, 30, 0))],
            day_end,
        );
        assert_eq!(cutoff, day_end);
    }

    #[test]
    fn test_close_seal_cutoff_muhurat_published_end() {
        let plan = ClosePlan::build(
            DAY,
            true,
            Some((
                MUHURAT_PERSIST_START_SECS_OF_DAY_IST,
                MUHURAT_PERSIST_END_SECS_OF_DAY_IST,
            )),
        );
        assert_eq!(plan.cutoff(at(19, 34, 4), at(19, 29, 0)), at(16, 45, 0));
        assert_eq!(plan.cutoff(at(19, 34, 5), at(19, 29, 0)), at(20, 30, 0));
    }

    #[test]
    fn test_close_seal_cutoff_muhurat_only_date_no_regular_term() {
        let plan = ClosePlan::build(
            DAY,
            false,
            Some((
                MUHURAT_PERSIST_START_SECS_OF_DAY_IST,
                MUHURAT_PERSIST_END_SECS_OF_DAY_IST,
            )),
        );
        assert_eq!(plan.sessions().len(), 1);
        assert_eq!(plan.cutoff(at(15, 49, 5), at(15, 39, 0)), 0);
        assert_eq!(plan.cutoff(at(19, 34, 5), at(19, 0, 0)), at(20, 30, 0));
    }

    #[test]
    fn test_build_sorts_sessions_and_cutoff_checks_the_day() {
        let plan = ClosePlan::build(DAY, true, Some((7 * 3_600, 8 * 3_600)));
        assert_eq!(
            plan.sessions(),
            &[(at(7, 0, 0), at(8, 0, 0)), (at(9, 0, 0), at(15, 45, 0))]
        );
        // A wall on another day reads 0.
        assert_eq!(plan.cutoff(at(15, 50, 0) + 86_400, at(15, 39, 0)), 0);
        assert_eq!(ClosePlan::UNSET.cutoff(at(15, 50, 0), at(15, 39, 0)), 0);
        assert!(ClosePlan::UNSET.sessions().is_empty());
        // A day past u32 seconds gets no sessions.
        assert!(ClosePlan::build(i64::MAX, true, None).sessions().is_empty());
    }

    #[test]
    fn test_for_installed_calendar_keeps_the_day() {
        // A unit-test process may or may not have a calendar installed; either
        // way a weekday plan holds at most two sessions and the day is kept.
        let (plan, _missing) = ClosePlan::for_installed_calendar(DAY);
        assert_eq!(plan.ist_day, DAY);
        assert!(plan.sessions().len() <= 2);
    }

    proptest! {
        /// No bucket a close-seal cutoff seals can hold a tick of a session
        /// starting after the one that qualified, and nothing is sealed before
        /// that session's end plus the delay.
        #[test]
        fn proptest_close_seal_cutoff_never_seals_a_bucket_holding_a_later_session_tick(
            reg in any::<bool>(),
            m_start in TICK_PERSIST_END_SECS_OF_DAY_IST..86_000,
            m_len in 1u32..7_200,
            wall_off in 0u32..86_400,
            wm_off in 0u32..86_400,
            tick_off in 0u32..86_400,
        ) {
            let m_end = (m_start + m_len).min(86_399);
            let plan = ClosePlan::build(DAY, reg, Some((m_start, m_end)));
            let wall = DAY_START + wall_off;
            let watermark = DAY_START + wm_off;
            let cutoff = plan.cutoff(wall, watermark);
            if cutoff == 0 {
                return Ok(());
            }
            prop_assert!(cutoff <= DAY_START + 86_400);
            // The qualifying session ended at least the delay before the wall.
            let qualified = plan
                .sessions()
                .iter()
                .any(|&(s, e)| e + CLOSE_SEAL_DELAY_SECS <= wall && watermark >= s);
            prop_assert!(qualified, "a session qualified");
            // A tick of any session not yet due is never inside a sealed bucket.
            let tick = DAY_START + tick_off;
            for &(s, e) in plan.sessions() {
                let due = e + CLOSE_SEAL_DELAY_SECS <= wall && watermark >= s;
                if !due && tick >= s && tick < e {
                    for tf in TfIndex::ALL {
                        let end = tf.bucket_end(tf.bucket_start(tick));
                        prop_assert!(
                            end > cutoff,
                            "{tf:?} bucket ending {end} holds a later-session tick {tick} but cutoff is {cutoff}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn test_segment_eligible_for_nse_close_seal_excludes_mcx() {
        use tickvault_common::constants::{
            EXCHANGE_SEGMENT_BSE_EQ, EXCHANGE_SEGMENT_BSE_FNO, EXCHANGE_SEGMENT_IDX_I,
            EXCHANGE_SEGMENT_NSE_EQ, EXCHANGE_SEGMENT_NSE_FNO,
        };
        assert!(!segment_eligible_for_nse_close_seal(
            EXCHANGE_SEGMENT_MCX_COMM
        ));
        for seg in [
            EXCHANGE_SEGMENT_IDX_I,
            EXCHANGE_SEGMENT_NSE_EQ,
            EXCHANGE_SEGMENT_NSE_FNO,
            EXCHANGE_SEGMENT_BSE_EQ,
            EXCHANGE_SEGMENT_BSE_FNO,
        ] {
            assert!(segment_eligible_for_nse_close_seal(seg));
        }
    }

    #[test]
    fn test_mcx_close_seal_fire_secs_of_day_ist_summer_and_winter_before_midnight() {
        let summer = chrono::NaiveDate::from_ymd_opt(2026, 7, 15).expect("summer");
        let winter = chrono::NaiveDate::from_ymd_opt(2026, 12, 16).expect("winter");
        let fire_summer = mcx_close_seal_fire_secs_of_day_ist(summer);
        let fire_winter = mcx_close_seal_fire_secs_of_day_ist(winter);
        assert_eq!(fire_summer, 23 * 3_600 + 34 * 60 + 5, "23:34:05 IST summer");
        assert_eq!(fire_winter, 23 * 3_600 + 59 * 60 + 5, "23:59:05 IST winter");
        assert!(fire_summer < SECONDS_PER_DAY);
        assert!(fire_winter < SECONDS_PER_DAY);
    }

    #[test]
    fn test_mcx_close_seal_cutoff_spares_154905_and_seals_at_choice_b_close() {
        let day_of = |y: i32, m: u32, d: u32| -> (i64, u32) {
            let secs = chrono::NaiveDate::from_ymd_opt(y, m, d)
                .and_then(|date| date.and_hms_opt(0, 0, 0))
                .expect("date")
                .and_utc()
                .timestamp();
            let day = secs / i64::from(SECONDS_PER_DAY);
            (day, u32::try_from(secs).expect("u32"))
        };
        // Summer US DST (2026-07-15): fire at 23:34:05 IST.
        let (s_day, s_start) = day_of(2026, 7, 15);
        let s_at = |h: u32, m: u32, s: u32| s_start + h * 3_600 + m * 60 + s;
        assert_eq!(
            mcx_close_seal_cutoff(s_at(15, 49, 5), s_at(15, 44, 0), s_day),
            0
        );
        assert_eq!(
            mcx_close_seal_cutoff(s_at(23, 34, 4), s_at(23, 30, 0), s_day),
            0
        );
        assert_eq!(
            mcx_close_seal_cutoff(s_at(23, 34, 5), s_at(23, 30, 0), s_day),
            s_start + SECONDS_PER_DAY
        );
        // No trade folded today -> never seals.
        assert_eq!(
            mcx_close_seal_cutoff(s_at(23, 35, 0), s_at(8, 59, 59), s_day),
            0
        );

        // Winter US Standard (2026-12-16): fire at 23:59:05 IST.
        let (w_day, w_start) = day_of(2026, 12, 16);
        let w_at = |h: u32, m: u32, s: u32| w_start + h * 3_600 + m * 60 + s;
        assert_eq!(
            mcx_close_seal_cutoff(w_at(15, 49, 5), w_at(15, 44, 0), w_day),
            0
        );
        assert_eq!(
            mcx_close_seal_cutoff(w_at(23, 34, 5), w_at(23, 30, 0), w_day),
            0
        );
        assert_eq!(
            mcx_close_seal_cutoff(w_at(23, 59, 4), w_at(23, 55, 0), w_day),
            0
        );
        assert_eq!(
            mcx_close_seal_cutoff(w_at(23, 59, 5), w_at(23, 55, 0), w_day),
            w_start + SECONDS_PER_DAY
        );
    }

    #[test]
    fn test_cutoff_for_segment_seals_nse_at_154905_and_spares_mcx_until_choice_b_close() {
        use tickvault_common::constants::{EXCHANGE_SEGMENT_BSE_FNO, EXCHANGE_SEGMENT_NSE_FNO};
        let winter_secs = chrono::NaiveDate::from_ymd_opt(2026, 12, 16)
            .and_then(|d| d.and_hms_opt(0, 0, 0))
            .expect("date")
            .and_utc()
            .timestamp();
        let w_day = winter_secs / i64::from(SECONDS_PER_DAY);
        let w_start = u32::try_from(winter_secs).expect("u32");
        let w_at = |h: u32, m: u32, s: u32| w_start + h * 3_600 + m * 60 + s;
        let plan = ClosePlan::build(w_day, true, None);

        // At 15:49:05 IST: NSE_FNO and BSE_FNO seal (cutoff = 16:45), MCX_COMM is SPARED (cutoff = 0)!
        assert_eq!(
            plan.cutoff_for_segment(w_at(15, 49, 5), w_at(15, 44, 0), EXCHANGE_SEGMENT_NSE_FNO),
            w_at(16, 45, 0)
        );
        assert_eq!(
            plan.cutoff_for_segment(w_at(15, 49, 5), w_at(15, 44, 0), EXCHANGE_SEGMENT_BSE_FNO),
            w_at(16, 45, 0)
        );
        assert_eq!(
            plan.cutoff_for_segment(w_at(15, 49, 5), w_at(15, 44, 0), EXCHANGE_SEGMENT_MCX_COMM),
            0,
            "15:49:05 NSE/BSE close seal must NEVER force-seal live MCX candles"
        );
        // At 23:59:05 IST (winter): MCX_COMM seals cleanly!
        assert_eq!(
            plan.cutoff_for_segment(w_at(23, 59, 5), w_at(23, 55, 0), EXCHANGE_SEGMENT_MCX_COMM),
            w_start + SECONDS_PER_DAY
        );
    }
}
