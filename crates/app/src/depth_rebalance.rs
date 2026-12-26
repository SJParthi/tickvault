//! What the per-minute depth rebalance READS — the source layer between the
//! database and the two swap engines.
//!
//! # Why this module exists (2026-08-26)
//!
//! Three pieces of the minute-by-minute depth rebalance already exist and are
//! tested: the at-the-money tracker and its planner ([`crate::depth200_atm`]),
//! the top-mover socket, and the gainer/loser ranking ([`crate::movers`]).
//! Every one of them is a PURE function over data it is handed.
//!
//! Nothing handed them anything. They were, in the honest phrase, inert — not
//! broken, just never fed. This module is the feeding.
//!
//! # The two sources, and why only one needs new SQL
//!
//! | Engine needs | Comes from | New query? |
//! |---|---|---|
//! | Index chain snapshot (spot + CE/PE per strike) | the `DepthCandidate` slice the attach already builds every retry | **no** |
//! | Today's stock moves, ranked | `candles_1m.percentage_change` (aliased `close_pct_from_prev_day`) joined to the lifecycle master for the symbol | **yes** |
//!
//! Reusing `DepthCandidate` for the chain half is not a shortcut. It is the
//! same slice `select_depth_universe` consumes, so the strikes the rebalance
//! reasons about are *by construction* the strikes the attach would have
//! chosen. A second query for the same facts could drift from the first, and a
//! drift here moves a socket onto a contract the selector never considered.
//!
//! # The percentage this ranks on
//!
//! The move against YESTERDAY'S CLOSE. That is the quantity the operator
//! confirmed on 2026-08-26 when he corrected the labelling, and
//! [`crate::movers`] records at length why the other column produces a
//! plausible, completely different list. Since the 2026-09-19 candle-column
//! rename the stored column is `percentage_change` (formerly
//! `close_pct_from_prev_day`); the query reads that column and aliases it back
//! to `close_pct_from_prev_day`, which is the name the parser reads. It never
//! reads `open_percentage_change` (formerly `open_pct`, close vs today's open).
//!
//! # This module is pure
//!
//! It builds query strings and parses response bodies. It opens no socket and
//! holds no state, so every edge below is a unit test rather than a live
//! surprise.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};

use tickvault_common::types::ExchangeSegment;
use tickvault_core::websocket::pool_supervisor::{
    LiveSubscriptionCommand, SubscribeInstrument, SwapOutcome,
};

use crate::depth200_atm::{ChainMinute, PlannedSwap, StrikePair};
use crate::dhan_depth_universe::DepthCandidate;
use crate::dhan_feed_stack::ist_second_of_day_now;
use crate::movers::StockMove;

/// 09:20 IST — five minutes after the capture window opens at 09:15.
///
/// By then the drain has run ~60 five-second sweeps; a session whose steering
/// view is STILL `None` at this point has no ranking at all (the drain never
/// ranked, or nothing it saw was a stock option). Read by the steering loop
/// once a minute; log-sink detection, not a page.
pub const RANKING_PUBLISH_DEADLINE_SECS_OF_DAY_IST: u32 =
    tickvault_common::constants::TOP_VOLUME_CAPTURE_START_SECS_OF_DAY_IST + 5 * 60;

/// How long before the capture window closes the unsubscribe probe refuses to
/// arm.
///
/// The scope lock's 2026-09-12 REJECT list names this outright — *"Runs inside
/// the last 30 minutes of the session"* — and the reason is finding 4's
/// residual: an Arm B socket is not proven healthy again until a frame
/// arrives on it, so a probe that starts near the close can leave a socket in
/// a not-proven-healthy state that the next close then freezes in place.
///
/// It is also a budget: both arms plus their acks and restores run for roughly
/// four minutes, and a probe armed at 15:38 would still be watching after the
/// exchange had stopped sending anything to watch — producing a `Silent`
/// reading that means "the market shut", not "the vendor honoured the
/// unsubscribe". That is the single worst failure this probe can have: a
/// confident wrong verdict.
pub const PROBE_NO_ARM_BEFORE_CLOSE_SECS: u32 = 30 * 60;

/// 10:00 IST — forty-five minutes after the capture window opens.
///
/// A ranking that IS published but carries ZERO gainer-eligible stock-option
/// contracts at this point means the whole market is down on the day (every
/// verdict was `NotGainer`) — the operator's filter is then correctly
/// selecting nothing, and both depth pools hold whatever they carry for the
/// rest of the session. That is the truthful state, not a defect, but it must
/// not be SILENT: the hostile audit of 2026-09-08 (row 29) found nothing
/// said so. Deliberately later than the 09:20 deadline above, because the
/// first sweeps after the bell legitimately see few or no gainers while the
/// previous-close store is still filling; a 09:15:05 latch would fire on
/// every healthy morning. Log-sink only, once per session.
pub const GAINER_BOARD_EMPTY_DEADLINE_SECS_OF_DAY_IST: u32 =
    tickvault_common::constants::TOP_VOLUME_CAPTURE_START_SECS_OF_DAY_IST + 45 * 60;

/// The segment a STOCK option trades in.
///
/// Not derived per row, and that is deliberate. [`crate::dhan_depth_universe::contract_segment_for_underlying`]
/// is fail-closed and INDEX-only by design — it refuses `RELIANCE` rather than
/// guessing, and widening it would blunt the refusal that makes it useful.
///
/// For stocks the answer is a property of this system's scope rather than of
/// the row: the spot universe is NSE-only by construction (the 2026-08-22
/// narrowing to NSE indices + Nifty Total Market, with BSE excluded and two
/// tests pinning it), so every F&O stock reachable here trades its options in
/// `NSE_FNO`. It is also the only stock-option segment that CAN carry a depth
/// book — `segment_supports_depth` is true for `NSE_FNO` and false for
/// `BSE_FNO`, because Dhan serves depth on NSE only.
pub const STOCK_OPTION_SEGMENT: ExchangeSegment = ExchangeSegment::NseFno;

/// The segment the movers query reads.
///
/// Pinned in the SQL *and* asserted here rather than parsed back out of the
/// response. One place to drift is better than two, and a mis-parsed segment
/// would produce a well-formed ranking of the wrong instruments — id 13 is
/// NIFTY in `IDX_I` and an unrelated cash stock near ₹7,600 in `NSE_EQ`.
pub const MOVER_UNDERLYING_SEGMENT: ExchangeSegment = ExchangeSegment::NseEquity;

/// One stock's move, with the symbol kept alongside it.
///
/// [`StockMove`] carries only the numeric identity, which is all the ranking
/// needs. The symbol is what joins a winner back to its option ladder — the
/// contract rows key on the underlying's SYMBOL, not its id — so it is carried
/// here and dropped at the ranking boundary.
#[derive(Debug, Clone, PartialEq)]
pub struct MoverRow {
    /// Dhan `SecurityId` of the underlying stock.
    pub security_id: u64,
    /// Always [`MOVER_UNDERLYING_SEGMENT`]; see that constant.
    pub segment: ExchangeSegment,
    /// The stock's trading symbol, as the lifecycle master spells it.
    pub symbol: String,
    /// `close_pct_from_prev_day` — the move against yesterday's close.
    pub pct_change: f64,
}

impl MoverRow {
    /// The identity-only view the ranking consumes.
    #[must_use]
    pub const fn to_move(&self) -> StockMove {
        StockMove {
            security_id: self.security_id,
            segment: self.segment,
            pct_change: self.pct_change,
        }
    }
}

/// One underlying's chain view, owning its strikes.
///
/// [`ChainMinute`] borrows its pairs so the tracker can read a slice without
/// copying. Something has to own that slice for the duration of a minute, and
/// this is it.
#[derive(Debug, Clone, PartialEq)]
pub struct OwnedChainMinute {
    /// Canonical underlying symbol.
    pub underlying: String,
    /// Underlying spot at this snapshot.
    pub spot: f64,
    /// Every strike carrying BOTH legs, ascending.
    pub pairs: Vec<StrikePair>,
}

impl OwnedChainMinute {
    /// The borrowed view the tracker takes.
    #[must_use]
    pub fn as_minute(&self) -> ChainMinute<'_> {
        ChainMinute {
            underlying: &self.underlying,
            spot: self.spot,
            pairs: &self.pairs,
        }
    }
}

/// Strike in paise from a rupee `f64`, or `None` if it cannot be one.
///
/// Paise because the tracker compares strikes for EQUALITY, and two chain rows
/// for one strike must never fail to group through float drift. Rounding
/// rather than truncating: a strike arriving as `24499.999999` is 24500, and
/// truncation would file it one paise low and split the pair.
pub(crate) fn strike_paise(strike: f64) -> Option<i64> {
    if !strike.is_finite() || strike <= 0.0 {
        return None;
    }
    let paise = (strike * 100.0).round();
    // Far outside any real strike, but a NaN-free finite check is not enough
    // on its own: an absurd value would cast to a saturated i64 and compare
    // equal to another absurd value, silently pairing two different strikes.
    if paise > 9_000_000_000_000.0 {
        return None;
    }
    #[expect(
        clippy::cast_possible_truncation,
        reason = "bounded above by the check on the line above and below by the > 0.0 guard"
    )]
    Some(paise as i64)
}

/// Zero-clone index over a candidate slice, grouping references by underlying
/// in a single O(candidates) pass while preserving first-seen underlying order.
///
/// Replaces repeated full-slice scans (`nearest_expiry_for`, `consensus_spot`,
/// `atm_pair_for`, `order.contains`, and cloning ~20k stock candidates) with
/// one O(C) build followed by O(1) bucket lookups.
#[derive(Debug)]
pub struct CandidateIndex<'a> {
    by_underlying: HashMap<&'a str, Vec<&'a DepthCandidate>>,
    order: Vec<&'a str>,
}

impl<'a> CandidateIndex<'a> {
    /// Builds an index over every candidate in `candidates` in a single O(C) pass.
    #[must_use]
    pub fn build(candidates: &'a [DepthCandidate]) -> Self {
        Self::build_filtered(candidates, |_| true)
    }

    /// Builds an index over candidates matching `keep` in a single O(C) pass
    /// without cloning any [`DepthCandidate`].
    #[must_use]
    pub fn build_filtered(
        candidates: &'a [DepthCandidate],
        keep: impl Fn(&DepthCandidate) -> bool,
    ) -> Self {
        let mut by_underlying: HashMap<&'a str, Vec<&'a DepthCandidate>> = HashMap::new();
        let mut order: Vec<&'a str> = Vec::new();
        for c in candidates {
            if !keep(c) {
                continue;
            }
            let key = c.underlying.as_str();
            match by_underlying.entry(key) {
                Entry::Occupied(mut entry) => entry.get_mut().push(c),
                Entry::Vacant(entry) => {
                    order.push(key);
                    entry.insert(vec![c]);
                }
            }
        }
        Self {
            by_underlying,
            order,
        }
    }

    /// O(1) lookup of every indexed candidate for `underlying`, in input order.
    #[must_use]
    pub fn get(&self, underlying: &str) -> Option<&[&'a DepthCandidate]> {
        self.by_underlying.get(underlying).map(Vec::as_slice)
    }

    /// Distinct underlyings in first-seen input order.
    #[must_use]
    pub fn underlyings(&self) -> &[&'a str] {
        &self.order
    }

    /// Number of distinct indexed underlyings.
    #[must_use]
    pub fn len(&self) -> usize {
        self.order.len()
    }

    /// True when no candidates were indexed.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.order.is_empty()
    }
}

/// The nearest expiry among an underlying's rows, or `None` when none carry a
/// positive expiry. Ties are impossible — an expiry is a date — so `min` is
/// total here.
#[must_use]
fn nearest_expiry_iter<'a>(candidates: impl Iterator<Item = &'a DepthCandidate>) -> Option<i64> {
    candidates
        .filter(|c| c.expiry_micros > 0)
        .map(|c| c.expiry_micros)
        .min()
}

/// Nearest expiry for one pre-grouped underlying bucket in O(|bucket|).
#[must_use]
fn nearest_expiry_from_bucket(bucket: &[&DepthCandidate]) -> Option<i64> {
    nearest_expiry_iter(bucket.iter().copied())
}

/// The nearest expiry an underlying has in the slice, or `None` when it has
/// none.
///
/// Ties are impossible — an expiry is a date — so `min` is total here.
#[must_use]
pub fn nearest_expiry_for(candidates: &[DepthCandidate], underlying: &str) -> Option<i64> {
    nearest_expiry_iter(candidates.iter().filter(|c| c.underlying == underlying))
}

/// Whether a candidate belongs to its underlying's nearest expiry.
///
/// # Why every depth grouping must ask this
///
/// Operator, 2026-08-26: *"always current expiry alone only ... especially for
/// depth 20 and depth 200"*. The reason is not preference. The candidate slice
/// carries EVERY expiry from today forward — this week's, next month's, the
/// quarterly — because `depth_candidates_from_master` drops only what has
/// already expired.
///
/// Group that slice by `(underlying, strike)` and the same strike from two
/// different expiries lands in one bucket, so whichever row arrives last wins.
/// The socket then subscribes a far-month contract that barely quotes, at a
/// strike chosen from this month's spot — a well-formed subscription to an
/// almost-empty book, and nothing downstream can tell it from a real one.
///
/// So the expiry filter is not a refinement of the at-the-money search. It is
/// what makes the search meaningful at all.
///
/// # NEAREST, not "monthly" — and this distinction must not be tidied away
///
/// Operator, same day: *"for nifty always weekly current expiry and remaining
/// entirely only monthly, so current month expiry"*. Both are true, and ONE
/// rule delivers both:
///
/// | Underlying | Expiries NSE lists | Nearest is |
/// |---|---|---|
/// | NIFTY | weekly + monthly | this week's |
/// | BANKNIFTY, stocks | monthly only | this month's |
///
/// Taking the nearest gives the weekly for NIFTY and the monthly for
/// everything else without the code ever having to know which is which. A
/// future reader who "corrects" this into a month-matching filter would
/// silently push NIFTY onto a contract up to four weeks out — the exact
/// far-expiry subscription this function exists to prevent, arrived at by
/// making the rule look more explicit.
#[must_use]
fn is_nearest_expiry(candidate: &DepthCandidate, nearest: Option<i64>) -> bool {
    match nearest {
        Some(expiry) => candidate.expiry_micros == expiry,
        // An underlying whose rows all carry a missing expiry. Nothing to
        // compare against, so nothing is refused on that basis — the id and
        // strike guards still apply.
        None => true,
    }
}

/// Counts a chain whose rows disagree about one underlying's spot price.
///
/// Not an error on its own — see [`consensus_spot`] for why the disagreement
/// is a normal consequence of the query — but a chain where it climbs is one
/// where the at-the-money window is being centred on a price most of the
/// chain no longer quotes.
pub const SPOT_DISAGREEMENT: &str = "tv_depth_spot_disagreement_total";

/// The spot price the underlying's rows AGREE on: the most common usable
/// value, ties going to the lower one.
///
/// # Why the rows can disagree at all
///
/// They can, routinely, and the reason is in the query. `LATEST ON ts
/// PARTITION BY underlying_security_id, expiry, strike, leg` takes each
/// strike's own newest row, so a strike the vendor stopped returning at 09:47
/// keeps 09:47's `underlying_spot` while every actively-quoted strike carries
/// this minute's. One underlying, one slice, two prices — and by 15:00 they
/// can be hundreds of points apart.
///
/// # Why not first-seen or last-seen
///
/// Both were tried here, and both make the answer depend on the ORDER the
/// rows arrive in. The query carries no `ORDER BY`, and the grouping map is a
/// `HashMap` whose iteration order is not even stable between runs of the
/// same process — so the at-the-money strike could differ minute to minute on
/// identical data, recentring the window and swapping sockets for the rest of
/// the day while every counter reported healthy activity.
///
/// The most common value is order-independent by construction, and it is the
/// price the chain as a whole is quoting: stale strikes are the ones that
/// dropped out of the vendor's response, so they are the minority. Ties go to
/// the lower value — arbitrary between two equally-attested prices, but
/// deterministic, which is the property that matters.
///
/// Refusing the underlying outright on any disagreement was considered and
/// rejected: under this query a single stale strike is the NORMAL state, so
/// refusal would drop depth for an underlying the operator asked to be
/// covered, most days.
///
/// Grouping is on the bit pattern, so rows carrying literally the same column
/// value group exactly and no epsilon has to be invented.
///
/// # Complexity
///
/// O(candidates), one small map. Cold path, once a minute.
#[must_use]
pub fn consensus_spot(
    candidates: &[DepthCandidate],
    underlying: &str,
    nearest: Option<i64>,
) -> Option<f64> {
    consensus_spot_iter(
        candidates.iter().filter(|c| c.underlying == underlying),
        nearest,
    )
}

#[must_use]
fn consensus_spot_from_bucket(bucket: &[&DepthCandidate], nearest: Option<i64>) -> Option<f64> {
    consensus_spot_iter(bucket.iter().copied(), nearest)
}

#[must_use]
fn consensus_spot_iter<'a>(
    candidates: impl Iterator<Item = &'a DepthCandidate>,
    nearest: Option<i64>,
) -> Option<f64> {
    // APPROVED: not an instrument key — the key is a spot price's f64 bit pattern.
    let mut tally: HashMap<u64, (usize, f64)> = HashMap::new();
    for c in candidates {
        if !is_nearest_expiry(c, nearest) {
            continue;
        }
        if !c.spot.is_finite() || c.spot <= 0.0 {
            continue;
        }
        let slot = tally.entry(c.spot.to_bits()).or_insert((0, c.spot));
        slot.0 = slot.0.saturating_add(1);
    }
    if tally.len() > 1 {
        metrics::counter!(SPOT_DISAGREEMENT).increment(1);
    }
    let mut best: Option<(usize, f64)> = None;
    for (count, value) in tally.into_values() {
        let take = match best {
            None => true,
            Some((best_count, best_value)) => {
                count > best_count || (count == best_count && value < best_value)
            }
        };
        if take {
            best = Some((count, value));
        }
    }
    best.map(|(_, value)| value)
}

/// Builds one underlying's [`OwnedChainMinute`] from its pre-grouped candidate
/// bucket in O(|bucket| + k log k) without scanning any other underlying.
#[must_use]
pub fn chain_minute_from_bucket(
    underlying: &str,
    bucket: &[&DepthCandidate],
) -> Option<OwnedChainMinute> {
    if !bucket.iter().any(|c| c.is_index_option) {
        return None;
    }
    let nearest = nearest_expiry_from_bucket(bucket);
    let mut by_strike: HashMap<i64, (Option<i64>, Option<i64>)> = HashMap::new();
    let mut has_usable = false;
    for &c in bucket {
        if !c.is_index_option {
            continue;
        }
        if !is_nearest_expiry(c, nearest) {
            continue;
        }
        let Some(paise) = strike_paise(c.strike) else {
            continue;
        };
        if !c.spot.is_finite() || c.spot <= 0.0 || c.contract_security_id <= 0 {
            continue;
        }
        has_usable = true;
        let slot = by_strike.entry(paise).or_insert((None, None));
        // LOWEST id wins a contested leg, rather than the last row seen.
        //
        // A well-formed chain lists one contract per (underlying, expiry,
        // strike, leg), so this only bites on vendor data that is already
        // wrong. But "already wrong" is not "cannot happen", and the two
        // available behaviours differ in a way that matters:
        //
        //   last-write-wins  the answer depends on the ORDER the rows
        //                    arrive in. The query carries no ORDER BY, so
        //                    two minutes can legitimately return the same
        //                    rows in a different order and pick different
        //                    contracts — the socket then swaps back and
        //                    forth between two ids for the rest of the day,
        //                    reporting healthy swap counts the whole time.
        //   lowest id wins   the same input always gives the same answer.
        //
        // Neither can tell WHICH id is right; only one of them is stable.
        // Refusing the strike outright was considered and rejected: it
        // spends a real depth slot to punish a duplicate that is usually
        // benign, and the strike is one the operator asked to be covered.
        //
        // Found by a property test — the hand-written suite had no
        // malformed-chain case at all.
        match c.leg.as_str() {
            "CE" => {
                slot.0 = Some(slot.0.map_or(c.contract_security_id, |had| {
                    had.min(c.contract_security_id)
                }));
            }
            "PE" => {
                slot.1 = Some(slot.1.map_or(c.contract_security_id, |had| {
                    had.min(c.contract_security_id)
                }));
            }
            // An unrecognised leg. Not a future — those carry no strike and
            // were filtered upstream — so this is a row we cannot place, and
            // placing it on a guess would subscribe the wrong side.
            _ => {}
        }
    }
    if !has_usable {
        return None;
    }
    // The spot the underlying's rows AGREE on, not the last one this
    // loop happened to touch. `by_strike` is a `HashMap`, so its
    // iteration order is not stable even between runs of the same
    // process on identical input — last-wins made this function's own
    // output non-reproducible whenever the rows disagreed, which under
    // the per-strike `LATEST ON ts` query is routine. See
    // [`consensus_spot`].
    let spot = consensus_spot_from_bucket(bucket, nearest).unwrap_or(f64::NAN);
    if !spot.is_finite() {
        return None;
    }
    let mut pairs: Vec<StrikePair> = Vec::with_capacity(by_strike.len());
    for (paise, (ce, pe)) in by_strike {
        let (Some(ce), Some(pe)) = (ce, pe) else {
            continue;
        };
        // One contract cannot be both legs of its own strike. A chain
        // that says so is malformed, and honouring it would spend TWO of
        // the 250 authorized depth slots on a single instrument while
        // the strike's real other leg goes unsubscribed. Dropping the
        // strike is the same treatment a half-listed strike already
        // gets, and for the same reason: a CALL socket and a PUT socket
        // that are not reading two different books are not doing the job
        // they were dialed for.
        if ce == pe {
            continue;
        }
        pairs.push(StrikePair {
            strike_paise: paise,
            ce_security_id: ce,
            pe_security_id: pe,
        });
    }
    if pairs.is_empty() {
        return None;
    }
    pairs.sort_unstable_by_key(|p| p.strike_paise);
    Some(OwnedChainMinute {
        underlying: underlying.to_owned(),
        spot,
        pairs,
    })
}

/// Groups a pre-built [`CandidateIndex`] into per-underlying chain views in
/// O(candidates + sum(k log k)).
#[must_use]
pub fn chain_minutes_from_index(index: &CandidateIndex<'_>) -> Vec<OwnedChainMinute> {
    let mut out = Vec::with_capacity(index.len());
    for &underlying in index.underlyings() {
        let Some(bucket) = index.get(underlying) else {
            continue;
        };
        if let Some(minute) = chain_minute_from_bucket(underlying, bucket) {
            out.push(minute);
        }
    }
    out
}

/// Groups a candidate slice into per-underlying chain views.
///
/// # What is dropped, and why each is dropped rather than guessed
///
/// - **A strike with only one leg.** The tracker subscribes a CALL socket and
///   a PUT socket per underlying; a strike that can fill only one of them
///   would move one socket and strand the other on a different strike, so the
///   two sockets would no longer be reading the same book.
/// - **A non-positive or non-finite strike or spot.** There is no nearest
///   strike to a spot that is not a number.
/// - **A contract id of zero or below.** Subscribing instrument 0 is a
///   well-formed request that returns nothing forever and looks healthy.
///
/// Everything dropped is dropped SILENTLY at this layer and counted by the
/// caller against the totals it already has: this function's contract is
/// "usable pairs only", and a caller that gets fewer underlyings than it
/// expects knows immediately.
///
/// # Complexity
///
/// O(candidates) single pass to build [`CandidateIndex`], then O(|bucket| + k log k)
/// per underlying — strictly linear in candidate count across all underlyings.
///
/// # Current expiry only
///
/// Rows outside each underlying's NEAREST expiry are dropped before grouping.
/// See [`is_nearest_expiry`] — without it, one strike from two expiries shares
/// a bucket and the later row wins.
#[must_use]
pub fn chain_minutes_from_candidates(candidates: &[DepthCandidate]) -> Vec<OwnedChainMinute> {
    let index = CandidateIndex::build(candidates);
    chain_minutes_from_index(&index)
}

/// The at-the-money pair for one pre-grouped underlying bucket.
///
/// Nearest strike by absolute distance from consensus spot, ties going to the
/// LOWER strike — deterministic so an exact midpoint never flips between
/// alternating minutes.
///
/// # Complexity
///
/// O(|bucket| + k log k) where k is the number of distinct strikes in the
/// bucket — never touches any other underlying's rows.
#[must_use]
pub fn atm_pair_from_bucket(bucket: &[&DepthCandidate]) -> Option<StrikePair> {
    if bucket.is_empty() {
        return None;
    }
    // CURRENT EXPIRY ONLY. Without this the same strike from two expiries
    // shares one map slot and the later row wins — so the socket can land on
    // a far-month contract at a strike chosen from this month's spot. See
    // `is_nearest_expiry`.
    let nearest = nearest_expiry_from_bucket(bucket);
    // The spot the rows AGREE on. Neither the first nor the last usable
    // value: both make the at-the-money strike depend on the order the rows
    // arrived in, and the query carries no `ORDER BY`. See
    // [`consensus_spot`] — including why disagreement is routine rather than
    // a data error.
    let spot = consensus_spot_from_bucket(bucket, nearest).unwrap_or(f64::NAN);
    if !spot.is_finite() {
        return None;
    }
    let spot_paise = strike_paise(spot)?;
    let mut pairs: HashMap<i64, (Option<i64>, Option<i64>)> = HashMap::new();
    for &c in bucket {
        if !is_nearest_expiry(c, nearest) {
            continue;
        }
        let Some(paise) = strike_paise(c.strike) else {
            continue;
        };
        if c.contract_security_id <= 0 {
            continue;
        }
        let slot = pairs.entry(paise).or_insert((None, None));
        match c.leg.as_str() {
            "CE" => slot.0 = Some(c.contract_security_id),
            "PE" => slot.1 = Some(c.contract_security_id),
            _ => {}
        }
    }
    let mut best: Option<StrikePair> = None;
    let mut best_distance = i64::MAX;
    // Deterministic order, because a `HashMap` iteration is not. Without this
    // an exact tie would resolve differently run to run, and the socket would
    // move on a distinction that is not in the data.
    let mut strikes: Vec<i64> = pairs.keys().copied().collect();
    strikes.sort_unstable();
    for paise in strikes {
        let (Some(ce), Some(pe)) = pairs[&paise] else {
            continue;
        };
        // Same refusal as the chain view — see there for why.
        if ce == pe {
            continue;
        }
        let distance = (paise - spot_paise).abs();
        if distance < best_distance {
            best_distance = distance;
            best = Some(StrikePair {
                strike_paise: paise,
                ce_security_id: ce,
                pe_security_id: pe,
            });
        }
    }
    best
}

/// The at-the-money pair for one underlying, from the same candidate slice.
///
/// Nearest strike by absolute distance from spot, ties going to the LOWER
/// strike — a deterministic rule, so an exact midpoint does not flip the socket
/// between two strikes on alternating minutes.
///
/// # Complexity
///
/// Single O(candidates) filter pass into a borrowed bucket, then O(|bucket| + k log k)
/// via [`atm_pair_from_bucket`]. Callers querying multiple underlyings build
/// [`CandidateIndex`] once in O(candidates) and call [`atm_pair_from_bucket`]
/// per underlying in O(1) lookup + O(|bucket| + k log k).
#[must_use]
pub fn atm_pair_for(candidates: &[DepthCandidate], underlying: &str) -> Option<StrikePair> {
    let bucket: Vec<&DepthCandidate> = candidates
        .iter()
        .filter(|c| c.underlying == underlying)
        .collect();
    atm_pair_from_bucket(&bucket)
}

/// How many movers the boot set may try per depth-200 socket before it stops.
///
/// Each try is an [`atm_pair_from_bucket`] lookup over a pre-indexed underlying
/// bucket in [`CandidateIndex`]. Bounding the tries caps the boot walk at
/// `DEPTH_200_TOTAL_SOCKETS × this` bucket inspections.
///
/// CORRECTED 2026-09-23 (hostile review): a try is counted only when
/// [`atm_pair_from_bucket`] is actually CALLED. Until then a mover with no option
/// ladder at all (a Nifty Total Market name outside F&O) and a repeated
/// underlying each consumed a try, so on an ordinary morning the walk could
/// give up after four non-F&O leaders and dial FEWER than five sockets —
/// leaving `depth_done` false until the attach gave up at `out_of_time`. Both
/// are now rejected by an O(1) set probe before the budget is touched.
pub const DEPTH_200_BOOT_MOVER_TRIES_PER_SOCKET: usize = 4;

/// The depth-200 boot dial: up to `budget` STOCK-option at-the-money legs, one
/// per DISTINCT underlying, taken from today's movers in order of absolute move.
///
/// Scope lock 2026-09-23: depth-200 is stock options at every stage. Until
/// that day the boot dial put NIFTY and BANKNIFTY at-the-money pairs on four of
/// the five sockets, because the volume ranking that chooses stock options does
/// not exist before the open. This is the stock-only replacement.
///
/// # What is and is not chosen
///
/// * Only candidates with `is_index_option == false` are considered, so an
///   index contract cannot reach a depth-200 socket through this path even if
///   a mover's symbol collided with an index name.
/// * `held` is the I-P1-11 key of every depth-200 contract whose connection
///   slot is already spent. Each held contract is kept in the output and its
///   UNDERLYING is marked taken, so a later attempt whose movers re-ordered
///   (or whose leader flipped from a rise to a fall) can never place a second
///   contract of an underlying that already holds a socket. Held slots count
///   against `budget`.
/// * One contract per underlying: the call on a riser, the put on a faller —
///   the same leg rule [`crate::depth200_atm::TopMoverPick::leg_security_id`] uses, because the side
///   of the move is where the order flow is.
/// * A mover with a non-finite or zero move is skipped (it has no direction).
/// * A mover whose symbol has no stock-option ladder is skipped WITHOUT
///   spending a try (see [`DEPTH_200_BOOT_MOVER_TRIES_PER_SOCKET`]).
/// * Fewer than `budget` usable movers means FEWER than `budget` legs. The gap
///   is never filled with an index contract; the attach loop asks again.
///
/// # Complexity
///
/// Zero-clone O(candidates) to build [`CandidateIndex`] over stock options and
/// scan held contracts, O(movers log movers) to rank, then at most
/// `budget × DEPTH_200_BOOT_MOVER_TRIES_PER_SOCKET` O(1) index lookups into
/// [`atm_pair_from_bucket`]. Cold path: once per attach attempt, before depth
/// dials.
#[must_use]
pub fn stock_option_boot_set(
    rows: &[MoverRow],
    candidates: &[DepthCandidate],
    budget: usize,
    held: &HashSet<(u64, u8)>,
) -> Vec<SubscribeInstrument> {
    if budget == 0 {
        return Vec::new();
    }
    let stock_index = CandidateIndex::build_filtered(candidates, |c| !c.is_index_option);
    let stock_segment_code = STOCK_OPTION_SEGMENT.binary_code();
    let mut out: Vec<SubscribeInstrument> = Vec::with_capacity(budget);
    // Underlyings that already hold a socket, or were placed this call.
    let mut taken: HashSet<&str> = HashSet::with_capacity(budget);
    // Held contracts already emitted, so a contract listed twice in the
    // artifact is kept once.
    // APPROVED: single-segment context — every id here is a stock-option leg (STOCK_OPTION_SEGMENT, checked against held above).
    let mut held_emitted: HashSet<u64> = HashSet::with_capacity(held.len());
    for candidate in candidates.iter().filter(|c| !c.is_index_option) {
        let Some(security_id) = u64::try_from(candidate.contract_security_id)
            .ok()
            .filter(|id| *id > 0)
        else {
            continue;
        };
        if held.contains(&(security_id, stock_segment_code)) {
            taken.insert(candidate.underlying.as_str());
            if held_emitted.insert(security_id) {
                out.push(SubscribeInstrument {
                    security_id,
                    segment: STOCK_OPTION_SEGMENT,
                });
            }
        }
    }
    // A held slot the artifact no longer names still occupies a connection.
    let remaining = budget.saturating_sub(held.len().max(out.len()));
    if remaining == 0 {
        return out;
    }

    let mut ranked: Vec<&MoverRow> = rows
        .iter()
        .filter(|r| r.pct_change.is_finite() && r.pct_change != 0.0)
        .collect();
    // Largest absolute move first; ties broken on the id so two runs over the
    // same rows choose the same set.
    ranked.sort_by(|a, b| {
        b.pct_change
            .abs()
            .total_cmp(&a.pct_change.abs())
            .then(a.security_id.cmp(&b.security_id))
    });

    let max_tries = budget.saturating_mul(DEPTH_200_BOOT_MOVER_TRIES_PER_SOCKET);
    let mut tries: usize = 0;
    let mut placed: usize = 0;
    for row in ranked {
        if placed >= remaining || tries >= max_tries {
            break;
        }
        let symbol = row.symbol.as_str();
        // Both O(1), and neither spends a try.
        if taken.contains(symbol) {
            continue;
        }
        let Some(bucket) = stock_index.get(symbol) else {
            continue;
        };
        tries = tries.saturating_add(1);
        let Some(pair) = atm_pair_from_bucket(bucket) else {
            continue;
        };
        let leg = if row.pct_change > 0.0 {
            pair.ce_security_id
        } else {
            pair.pe_security_id
        };
        let Some(security_id) = u64::try_from(leg).ok().filter(|id| *id > 0) else {
            continue;
        };
        taken.insert(symbol);
        placed = placed.saturating_add(1);
        out.push(SubscribeInstrument {
            security_id,
            segment: STOCK_OPTION_SEGMENT,
        });
    }
    out
}

/// The per-minute movers query.
///
/// # Why `LATEST ON` and not `max(ts)`
///
/// The rebalance runs a few seconds after a minute seals, and not every stock
/// seals every minute — a thin F&O stock can go minutes without a trade, so
/// its newest candle is older than the newest candle in the table. Anchoring
/// on a single minute would silently drop exactly the illiquid names whose
/// depth is most worth reading. `LATEST ON ts PARTITION BY` gives each stock
/// its own newest row.
///
/// # Why the day bound is not optional
///
/// Without `ts >= today` the same `LATEST ON` returns the newest row per stock
/// from ANY day, so a pre-open caller gets YESTERDAY'S ranking — plausible,
/// completely stale, and indistinguishable from a real one. This is the same
/// bound, for the same reason, that
/// [`crate::dhan_depth_universe::build_depth_candidate_query`] carries.
///
/// # Why the join
///
/// The ranking needs only the id, but resolving a winner to its option ladder
/// needs the SYMBOL: contract rows key on the underlying's symbol, not its id.
/// A LEFT join would return rows with a null symbol that could rank but never
/// resolve, so this is an inner join — a stock the master cannot name is a
/// stock this socket cannot subscribe, and it is better absent from the
/// ranking than present and unusable.
#[must_use]
pub fn build_movers_query(today_ist_micros: i64) -> String {
    /// 09:15:00 IST as seconds-of-day. Local to this query on purpose: it is
    /// the MARKET open (when a real ranking becomes meaningful), which since
    /// 2026-08-28 is deliberately NOT the candle-grid open (09:00).
    const MARKET_OPEN_SECS_OF_DAY_IST: i64 = 9 * 3600 + 15 * 60;
    let segment = MOVER_UNDERLYING_SEGMENT.as_str();
    // 2026-08-28: floored at the MARKET open (09:15), not midnight.
    //
    // This is a defence of the 09:13 requirement, not a restriction of it.
    // When the candle grid moved to 09:00, `candles_1m` began holding
    // pre-open auction bars — so this query, which was reliably EMPTY before
    // ~09:16 and fell through to the purpose-built tick ranking below,
    // suddenly returned rows at 09:13 and the fallback became dead code.
    // Nothing would have failed: the `MOVERS_SOURCE` label would simply have
    // flipped `ticks` -> `candles` and the ranking would come from thin
    // auction bars (equities print nothing until ~09:07) instead of the tick
    // path that was measured against this exact deadline.
    //
    // A silent source swap on a stated operator requirement is the false-OK
    // class. The floor keeps the fallback reachable and the behaviour
    // identical to what was measured.
    let market_open_micros =
        today_ist_micros.saturating_add(MARKET_OPEN_SECS_OF_DAY_IST.saturating_mul(1_000_000));
    // Wave-12: `instrument_lifecycle` has had NO live writer since 2026-10-28
    // (owner Quote 44), so joining it dropped newly listed cash equities.
    // Query `(security_id, pct_change)` directly from `candles_1m` and resolve
    // tickers from today's authoritative Dhan symbol map (`read_symbol_map`).
    format!(
        "SELECT security_id, percentage_change AS close_pct_from_prev_day \
         FROM candles_1m \
         WHERE feed = 'dhan' AND segment = '{segment}' AND ts >= {market_open_micros} \
         LATEST ON ts PARTITION BY security_id;"
    )
}

/// The pre-open ranking, read from ticks instead of candles.
///
/// # Why this exists — the 09:13 gap, measured
///
/// The operator's requirement is that depth is connected and subscribed by
/// **09:13**. Five of the ten depth sockets could not meet it, and the reason
/// is a boundary two subsystems disagree about:
///
/// | Reads | From | Available at 09:13 |
/// |---|---|---|
/// | `fetch_spot_prices` | `ticks` | YES — capture starts 09:00 |
/// | `build_movers_query` | `candles_1m` | **NO** |
///
/// Ticks are PERSISTED from 09:00, but the aggregator refuses to FOLD
/// anything before 09:15:00 (`MARKET_OPEN_SECS_OF_DAY_IST`), so `candles_1m`
/// is necessarily empty until the 09:15 candle seals around 09:16. Anything
/// keyed on a ranking was therefore dark for the first three minutes the
/// operator asked to be covered:
///
/// - depth-20's three movers sockets (150 of its 250 instruments)
/// - depth-200's fifth socket, the day's biggest mover
///
/// The at-the-money sockets were unaffected — they read spot, which is there.
///
/// **The ranking itself is not missing at 09:13, only its usual source is.**
/// A tick carries the previous day's close (`day_close`, populated on Quote
/// and Full packets), and the pre-open equilibrium price is in `ltp` by
/// 09:12. Percent change is exactly the same arithmetic the candle column
/// performs — so this reads it one layer lower rather than inventing a
/// substitute.
///
/// `close > 0` is required, not assumed: a Ticker-mode packet carries
/// `0.0` there by documented design, and dividing by it would rank every
/// such instrument at infinity — putting the WORST-populated instruments at
/// the top of the list.
#[must_use]
pub fn build_preopen_movers_query(today_ist_micros: i64) -> String {
    let segment = MOVER_UNDERLYING_SEGMENT.as_str();
    // Wave-12: drop dead `JOIN instrument_lifecycle` (frozen since 2026-10-28);
    // ticker symbols are resolved in memory from today's `read_symbol_map`.
    format!(
        "SELECT t.security_id, ((t.ltp - t.close) / t.close) * 100.0 AS close_pct_from_prev_day \
         FROM (SELECT security_id, ltp, close FROM ticks \
         WHERE feed = 'dhan' AND segment = '{segment}' AND ts >= {today_ist_micros} \
         AND ltp > 0 AND close > 0 \
         LATEST ON ts PARTITION BY security_id) t;"
    )
}

/// Which source a minute's ranking came from.
pub const MOVERS_SOURCE: &str = "tv_depth_movers_source_total";

/// Build a reverse `(security_id, segment_byte) -> ticker` map from today's
/// authoritative `dhan_contract_universe::read_symbol_map` (`symbol -> (sid, seg)`).
#[must_use]
pub fn invert_symbol_map_for_movers(
    symbol_map: &std::collections::HashMap<String, (u64, u8)>,
) -> std::collections::HashMap<(u64, ExchangeSegment), String> {
    let seg_byte = MOVER_UNDERLYING_SEGMENT as u8;
    let mut out = std::collections::HashMap::with_capacity(symbol_map.len());
    for (sym, &(sid, seg)) in symbol_map {
        if seg == seg_byte && sid != 0 && !sym.is_empty() {
            out.entry((sid, MOVER_UNDERLYING_SEGMENT))
                .or_insert_with(|| sym.clone());
        }
    }
    out
}

/// Parse the `/exec` dataset into mover rows, resolving 2-column
/// `[security_id, pct_change]` rows against `id_to_symbol` (from today's
/// live Dhan symbol map) and also accepting legacy 3-column
/// `[security_id, symbol, pct_change]` rows.
///
/// Rows whose `security_id` has no symbol in `id_to_symbol` are skipped so an
/// unnamed stock can never rank.
///
/// # Errors
///
/// Returns `Err` when the body is not JSON or carries no `dataset` array.
pub fn parse_movers_dataset_with_symbols(
    body: &str,
    id_to_symbol: &std::collections::HashMap<(u64, ExchangeSegment), String>,
) -> Result<Vec<MoverRow>, String> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(body) else {
        return Err("malformed /exec response: not valid JSON".to_owned());
    };
    let Some(rows) = v.get("dataset").and_then(|d| d.as_array()) else {
        return Err("malformed /exec response: missing dataset array".to_owned());
    };
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let Some(cols) = row.as_array() else { continue };
        if cols.len() < 2 {
            continue;
        }
        let Some(security_id) = cols[0].as_u64() else {
            continue;
        };
        if security_id == 0 {
            continue;
        }
        let (symbol, pct_change) = if cols.len() >= 3 && cols[1].is_string() {
            let sym = cols[1].as_str().unwrap_or_default();
            let Some(pct) = cols[2].as_f64() else {
                continue;
            };
            (sym, pct)
        } else {
            let Some(sym) = id_to_symbol
                .get(&(security_id, MOVER_UNDERLYING_SEGMENT))
                .map(String::as_str)
            else {
                continue;
            };
            let Some(pct) = cols[1].as_f64() else {
                continue;
            };
            (sym, pct)
        };
        if symbol.is_empty() || !pct_change.is_finite() {
            continue;
        }
        out.push(MoverRow {
            security_id,
            segment: MOVER_UNDERLYING_SEGMENT,
            symbol: symbol.to_owned(),
            pct_change,
        });
    }
    Ok(out)
}

/// Parse the `/exec` dataset into mover rows (3-column `[sid, symbol, pct]`
/// compatibility entry point; production callers with 2-column datasets pass
/// today's live symbol map via [`parse_movers_dataset_with_symbols`]).
///
/// # Errors
///
/// Returns `Err` when the body is not JSON or carries no `dataset` array.
pub fn parse_movers_dataset(body: &str) -> Result<Vec<MoverRow>, String> {
    let empty = std::collections::HashMap::new();
    parse_movers_dataset_with_symbols(body, &empty)
}

/// What one minute's rebalance decided, for all five depth-200 sockets.
///
/// Returned rather than sent, so the decision is testable without a socket and
/// the caller owns every wire call. On an ordinary minute every field is empty
/// or `None` and the caller does nothing at all — which is the common case and
/// must stay free.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RebalanceDecision {
    /// The swaps to send this minute, in dial order. Since 2026-09-08 these
    /// come only from the volume-ranked planner
    /// (`depth200_ranked_steer::plan_ranked_minute`).
    ///
    /// 2026-10-02: the `top_mover_{swap,first,idle}` fields are gone. They
    /// were filled only by the retired `plan_minute`, so in production they
    /// were always `None`.
    pub atm_swaps: Vec<PlannedSwap>,
}

impl RebalanceDecision {
    /// Whether this minute costs any wire calls at all.
    #[must_use]
    pub fn is_quiet(&self) -> bool {
        self.atm_swaps.is_empty()
    }
}

/// One depth-200 connection the rebalance can steer.
///
/// The channel and what the connection currently holds, kept together because
/// the two must never disagree: the guard replaces IN PLACE and refuses
/// fail-closed if the old instrument is not on the connection, so a `held`
/// that has drifted from the wire produces a swap that is refused every time
/// and a socket that never moves again.
pub struct RebalanceSocket {
    /// Where a swap travels.
    pub tx: tokio::sync::mpsc::Sender<LiveSubscriptionCommand>,
    /// The pool-wide slot number of the connection behind `tx`.
    ///
    /// Carried from the dial rather than derived from this vector's position:
    /// the depth-200 pool's packing is the dial's business, and a probe that
    /// tears down the WRONG socket because the mapping was guessed is worse
    /// than one that never runs. Used only by the operator-armed unsubscribe
    /// probe's Arm B (scope lock, 2026-09-12), which closes one socket and
    /// watches whether the replay comes back without the instrument.
    pub connection_index: u8,
    /// What this connection holds. A depth-200 connection holds exactly one
    /// instrument; `None` only before its first subscription.
    pub held: Option<SubscribeInstrument>,
    /// The last swap sent and not yet answered by the connection task.
    ///
    /// `held` advances the moment a swap is QUEUED (a successful `try_send`),
    /// which proves nothing about the wire; the connection answers through
    /// this once the guard and the wire have both had their say, and
    /// [`reconcile_pending_swaps`] folds that answer back into `held` at the
    /// top of the next minute. One per socket: a socket gets at most one
    /// swap per minute, and the reconcile runs before the next is sent.
    pub pending: Option<PendingSwapAck>,
}

/// A swap the connection task has been handed but not yet answered.
///
/// Carries what `held` was BEFORE the swap so a refused command — or a task
/// that died with the command still queued — can revert it exactly.
#[derive(Debug)]
pub struct PendingSwapAck {
    /// The connection's verdict, once it has one.
    ack: tokio::sync::oneshot::Receiver<SwapOutcome>,
    /// What the socket was believed to hold before the swap was sent.
    old: Option<SubscribeInstrument>,
}

/// How often the rebalance looks — once a minute, offset past the boundary.
///
/// The offset is not politeness. A candle seals AT the boundary and the writer
/// needs a moment to flush it, so a query fired at :00 reads the minute before
/// last and the whole loop runs one minute behind the market for the entire
/// session — a bug that would look exactly like normal operation.
pub const REBALANCE_OFFSET_SECS: u64 = 8;

/// How long one steering iteration has before the next one starts.
///
/// Not decoration: `depth20_ranked_steer` const-asserts that a full per-socket
/// swap plan can DRAIN inside this window at the supervisor's worst-case wire
/// budget. A cap whose plan cannot finish before the next plan arrives is not a
/// cap — it is a backlog with a number on it.
pub const REBALANCE_INTERVAL_SECS: u64 = 60;

/// How often the heartbeat ticker republishes the age.
///
/// Half the alarm's own period, so every window carries a fresh reading
/// rather than one that happened to land badly.
pub const REBALANCE_HEARTBEAT_SECS: u64 = 30;

/// The age to publish, given the last stamp and the time now.
///
/// A pure function because the interesting cases are the boundaries — a loop
/// that has never evaluated, and a clock that went backwards — and neither is
/// assertable through a `tokio::time` sleep.
#[must_use]
pub fn rebalance_age_value(last_stamp_secs: i64, now_secs: i64) -> f64 {
    if last_stamp_secs <= 0 {
        // Never evaluated. Reported as the age since the process started
        // would be a guess; reporting a large constant says "not running"
        // without inventing a duration.
        return f64::from(u16::MAX);
    }
    // Saturating, and never negative: a backwards clock step must not make a
    // stalled loop look freshly alive, which is the one direction that
    // matters.
    now_secs.saturating_sub(last_stamp_secs).max(0) as f64
}

/// Seconds since the rebalance loop last completed a minute's evaluation.
///
/// # Why a gauge, when five counters already exist
///
/// The counters answer "how much moved". None of them answers the question an
/// operator actually has at 14:00, which is **"is depth steering still
/// running at all?"** — and that question has several causes with one
/// symptom: the task panicked, the loop is wedged on a query, every channel
/// closed, or the whole stack never spawned it. A counter that stops
/// incrementing is indistinguishable from a quiet market; this is not.
///
/// A GAUGE specifically, for a reason this repository has already paid to
/// learn: the CloudWatch agent's prometheus pipeline is ambiguous about
/// whether a `_total` arrives as a delta or a running cumulative, and an
/// alarm written for the wrong one is silently blind. A gauge is published
/// verbatim either way, so the alarm cannot be disarmed by a pipeline detail
/// nobody here can check.
///
/// Published on EVERY iteration, including quiet ones — a series that only
/// appears when something moves is missing at exactly the moment it is
/// needed.
pub const REBALANCE_AGE_SECS: &str = "tv_depth_rebalance_age_secs";

/// The counter for swaps that actually reached a channel.
pub const REBALANCE_SWAPS_SENT: &str = "tv_depth_rebalance_swaps_sent_total";

/// The counter for swaps that could not be sent, by reason.
pub const REBALANCE_SWAPS_REFUSED: &str = "tv_depth_rebalance_swaps_refused_total";

/// Reasons a decided swap never reached the wire. Every one is COUNTED — a
/// swap that is decided and then quietly dropped is the worst outcome
/// available, because the socket stays on a stale contract while every log
/// line says the rebalance is working.
pub const REBALANCE_REFUSAL_REASONS: [&str; 6] = [
    "no_socket",
    "channel_full",
    "channel_closed",
    "not_held",
    "ack_pending",
    "rotation_halted",
];

/// Pre-register the counters so a session that never refuses anything still
/// publishes a zero, rather than a gap an alarm cannot distinguish from a dead
/// process.
pub fn pre_register_rebalance_counters() {
    metrics::counter!(REBALANCE_SWAPS_SENT).increment(0);
    for reason in REBALANCE_REFUSAL_REASONS {
        metrics::counter!(REBALANCE_SWAPS_REFUSED, "reason" => reason).increment(0);
    }
}

/// Sends one decided swap, updating what the socket is believed to hold.
///
/// # Why `try_send` and never `send().await`
///
/// This runs on its own task, but the channel's other end is the connection's
/// read loop — the same task that drains frames. An `await` here on a full
/// channel would apply backpressure to a socket whose job is to never fall
/// behind, and Dhan skips a slow consumer forward to the latest available
/// state with no sequence number for us to detect the loss. A full channel is
/// a refusal, counted, and retried next minute; a stalled drain is tick loss.
fn send_swap(socket: &mut RebalanceSocket, swap: &PlannedSwap) -> bool {
    // 2026-10-01: a swap is an in-place unsubscribe then subscribe on the live
    // socket (operator: "isntead of disconenct reocnenct follow the
    // unsubscribe and siubscribe apporach"; Dhan confirmed code 25 on
    // 2026-09-30). It replaced the 2026-09-24 close-and-redial. Once any
    // socket has taken an 805 ("too many requests/connections"), every further
    // change this session is still refused: the pools keep what they hold,
    // which is safe, while another request could get the account blocked. See
    // `pool_supervisor::rotation_halted`.
    if tickvault_core::websocket::pool_supervisor::rotation_halted() {
        metrics::counter!(REBALANCE_SWAPS_REFUSED, "reason" => "rotation_halted").increment(1);
        return false;
    }
    // A socket with an UNRECONCILED ack takes no second swap.
    //
    // `socket.pending` holds ONE oneshot receiver. Overwriting it drops the
    // previous receiver, and the connection side treats a dead receiver as a
    // no-op — so nothing errors, nothing is counted, and the first swap's
    // verdict is simply gone. Worse, `pending.old` is then the INTERMEDIATE
    // instrument rather than the one the socket actually carried, so if the
    // wire later refuses, `reconcile_pending_swaps` reverts `held` to a
    // contract the socket never held. The guard and the published view would
    // both name a strike the socket is not carrying, indefinitely, while
    // `tv_depth200_ranked_swaps_total` read success the whole time.
    //
    // Reachable because `reconcile_pending_swaps` deliberately KEEPS a pending
    // ack when `try_recv` is empty — the connection may simply not have
    // answered yet — and the planner then plans from the optimistically
    // advanced `held`. Skipping costs one minute of staleness on one socket;
    // the alternative costs the rest of the session on that socket.
    if socket.pending.is_some() {
        metrics::counter!(REBALANCE_SWAPS_REFUSED, "reason" => "ack_pending").increment(1);
        return false;
    }
    let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
    let command = LiveSubscriptionCommand::Swap {
        old: swap.old,
        new: swap.new,
        ack: Some(ack_tx),
    };
    match socket.tx.try_send(command) {
        Ok(()) => {
            // Believed-held moves only on a SUCCESSFUL send. Moving it
            // optimistically would leave the next minute's swap naming an old
            // instrument the connection never received, and the guard would
            // refuse it — one dropped message costing every future swap.
            //
            // And a successful send is still only "queued": the connection's
            // ack, folded in by `reconcile_pending_swaps` next minute, is
            // what settles whether the wire agreed.
            let before = socket.held;
            socket.held = Some(swap.new);
            socket.pending = Some(PendingSwapAck {
                ack: ack_rx,
                old: before,
            });
            // Start the dark-window clock for the ARRIVING contract
            // (2026-09-11), on the Ok arm only -- the Full and Closed arms
            // below never reach the wire, and a stamp there would age out
            // into a false `silent_window`.
            // Refuse the measurement when this process has a recent record of
            // the contract on a depth socket: an ignored unsubscribe leaves it
            // streaming from the OLD socket, and that packet would answer this
            // stamp with a fabricated ~0 ms. See `record_subscribe_at`.
            //
            // Drop any pending stamp for the DEPARTING contract first
            // (2026-09-25). A depth-200 contract rotated out before its first
            // packet would otherwise age into `silent_window` and be counted
            // as a blank new contract. A missing entry is the normal case.
            if let Some(departing) = before {
                crate::depth_first_packet::global_depth_first_packet_tracker().forget(
                    departing.security_id,
                    departing.segment,
                    tickvault_core::parser::depth::DepthFeedKind::TwoHundred,
                );
            }
            let now_nanos = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0);
            let may_already_be_streaming =
                crate::depth_subscription_view::global_depth_subscription_view()
                    .may_already_be_streaming(
                        swap.new.security_id,
                        swap.new.segment.binary_code(),
                        tickvault_core::parser::depth::DepthFeedKind::TwoHundred,
                        now_nanos / 1_000_000_000,
                    );
            crate::depth_first_packet::global_depth_first_packet_tracker().record_subscribe_at(
                swap.new.security_id,
                swap.new.segment,
                tickvault_core::parser::depth::DepthFeedKind::TwoHundred,
                now_nanos,
                may_already_be_streaming,
            );
            metrics::counter!(REBALANCE_SWAPS_SENT).increment(1);
            true
        }
        Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
            metrics::counter!(REBALANCE_SWAPS_REFUSED, "reason" => "channel_full").increment(1);
            tracing::warn!(
                code =
                    tickvault_common::error_code::ErrorCode::WsGapSubscriptionBatching.code_str(),
                socket_index = swap.socket_index,
                "depth rebalance: the command channel is full, so this minute's swap is \
                 dropped rather than awaited. Awaiting would apply backpressure to the \
                 frame drain, and a stalled drain is tick loss. Retried next minute."
            );
            false
        }
        Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
            metrics::counter!(REBALANCE_SWAPS_REFUSED, "reason" => "channel_closed").increment(1);
            tracing::error!(
                code =
                    tickvault_common::error_code::ErrorCode::WsGapSubscriptionBatching.code_str(),
                socket_index = swap.socket_index,
                "depth rebalance: the command channel is CLOSED — this connection is gone \
                 and its socket will never move again this session."
            );
            false
        }
    }
}

/// Folds every answered swap acknowledgement back into `held`.
///
/// Non-blocking (`try_recv`), run at the top of each minute BEFORE `held` is
/// read for the next plan, so the plan is made from what the connection
/// actually did rather than from what was queued. Returns how many sockets
/// were UN-marked (reverted to what they held before the swap).
///
/// | ack | meaning | action on `held` |
/// |---|---|---|
/// | `Held` | the new instrument reached the wire | none |
/// | `NotHeld { refused }` | the guard refused; it is UNCHANGED | revert to `old` |
/// | `NotHeld { wire_failed }` / `{ emptied }` | the guard already names the new instrument (a redial replays it) | none — reverting would plan a swap the guard refuses every minute |
/// | not yet answered | task still on the wire | keep pending |
/// | sender dropped | the connection task ended with the command queued | revert to `old` |
///
/// The middle row is the one worth a sentence: `held` must mirror the
/// GUARD, because the guard is what validates the next swap. See
/// [`SwapOutcome::caller_should_unmark`], which encodes exactly this.
// TEST-EXEMPT: pinned by a_held_ack_keeps_the_advanced_believed_hold, a_refused_ack_reverts_the_believed_hold_so_the_swap_is_retried, a_dropped_ack_sender_reverts_the_believed_hold and an_emptied_or_wire_failed_ack_keeps_the_hold_the_guard_already_names
pub fn reconcile_pending_swaps(sockets: &mut [RebalanceSocket]) -> usize {
    let mut unmarked = 0usize;
    for (index, socket) in sockets.iter_mut().enumerate() {
        let Some(pending) = socket.pending.as_mut() else {
            continue;
        };
        let verdict = match pending.ack.try_recv() {
            Ok(outcome) => Some(outcome.caller_should_unmark()),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty) => None,
            Err(tokio::sync::oneshot::error::TryRecvError::Closed) => Some(true),
        };
        let Some(unmark) = verdict else {
            continue;
        };
        let before = pending.old;
        socket.pending = None;
        if unmark {
            // The wire never took it, so its dark-window clock must stop here
            // — otherwise it is swept at 120 s into `silent_window`, reporting
            // a dark socket for a subscribe that never happened. Read from the
            // hold the swap ADVANCED to, before the revert restores `before`.
            if let Some(taken) = socket.held {
                crate::depth_first_packet::global_depth_first_packet_tracker().forget(
                    taken.security_id,
                    taken.segment,
                    tickvault_core::parser::depth::DepthFeedKind::TwoHundred,
                );
            }
            socket.held = before;
            unmarked = unmarked.saturating_add(1);
            metrics::counter!(REBALANCE_SWAPS_REFUSED, "reason" => "not_held").increment(1);
            tracing::warn!(
                code =
                    tickvault_common::error_code::ErrorCode::WsGapSubscriptionBatching.code_str(),
                socket_index = index,
                source = "swap_ack_not_held",
                "depth rebalance: the connection did NOT take a queued swap (refused, or the \
                 task ended with it unanswered) — the believed hold is reverted so next \
                 minute plans the swap again from what the socket really carries"
            );
        }
    }
    unmarked
}

/// Applies one minute's decision to the sockets.
///
/// Returns how many swaps reached a channel. Split from [`plan_minute`] so the
/// decision stays testable without a socket and the sending stays testable
/// without a market.
pub fn apply_decision(sockets: &mut [RebalanceSocket], decision: &RebalanceDecision) -> usize {
    let mut sent = 0usize;
    for swap in &decision.atm_swaps {
        let Some(socket) = sockets.get_mut(swap.socket_index) else {
            metrics::counter!(REBALANCE_SWAPS_REFUSED, "reason" => "no_socket").increment(1);
            tracing::error!(
                code =
                    tickvault_common::error_code::ErrorCode::WsGapSubscriptionBatching.code_str(),
                socket_index = swap.socket_index,
                sockets = sockets.len(),
                "depth rebalance decided a swap for a socket that does not exist"
            );
            continue;
        };
        if send_swap(socket, swap) {
            sent = sent.saturating_add(1);
        }
    }
    sent
}

/// How long a movers query may take before it is abandoned for the minute.
///
/// Deliberately shorter than the minute it runs in. A query that outlived its
/// own minute would return a ranking for a minute that has already passed,
/// and the socket would chase the market one step behind all session — which
/// looks exactly like working correctly.
const MOVERS_QUERY_TIMEOUT_SECS: u64 = 10;

/// Runs the movers query, returning an empty ranking on every failure.
///
/// Empty rather than an error, because the caller's response is identical
/// either way: leave the fifth socket where it is. Each failure is logged with
/// its reason so "the market is flat" and "the query died" are still
/// distinguishable to a reader, just not to the control flow.
// TEST-EXEMPT: HTTP composition of build_movers_query + parse_movers_dataset, both tested.
pub async fn fetch_movers(
    questdb: &tickvault_common::config::QuestDbConfig,
    today_ist_micros: i64,
) -> Vec<MoverRow> {
    let url = format!("http://{}:{}/exec", questdb.host, questdb.http_port);
    let Ok(client) = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(MOVERS_QUERY_TIMEOUT_SECS))
        .build()
    else {
        tracing::error!(
            code = tickvault_common::error_code::ErrorCode::WsGapSubscriptionBatching.code_str(),
            "depth rebalance: HTTP client build failed, so the fifth socket has no ranking \
             to follow this minute. It keeps whatever it holds."
        );
        return Vec::new();
    };
    let today_ist = chrono::Utc::now()
        .with_timezone(&tickvault_common::trading_calendar::ist_offset())
        .format("%Y-%m-%d")
        .to_string();
    let id_to_symbol = match crate::dhan_contract_universe::read_symbol_map(&today_ist) {
        Ok(map) => invert_symbol_map_for_movers(&map),
        Err(err) => {
            tracing::warn!(
                date = %today_ist,
                %err,
                "depth rebalance: symbol map unreadable — cannot resolve mover security_ids"
            );
            std::collections::HashMap::new()
        }
    };
    // Sealed candles first. They are the better source once they exist: a
    // candle's percent change is the same arithmetic but computed over a
    // whole minute rather than one instant.
    let rows = run_movers_query(
        &client,
        &url,
        &build_movers_query(today_ist_micros),
        &id_to_symbol,
    )
    .await;
    if !rows.is_empty() {
        metrics::counter!(MOVERS_SOURCE, "source" => "candles").increment(1);
        return rows;
    }

    // Empty is the NORMAL state before ~09:16, not a fault — the aggregator
    // refuses to fold anything before 09:15:00, so no candle can have sealed
    // yet. Falling back to ticks is what lets the movers sockets meet the
    // 09:13 deadline instead of standing dark for the first three minutes.
    //
    // Also reached, deliberately, if the candle query fails mid-session: a
    // ranking from ticks is worse than one from candles and far better than
    // none, and "none" leaves five sockets frozen wherever they were.
    let preopen = run_movers_query(
        &client,
        &url,
        &build_preopen_movers_query(today_ist_micros),
        &id_to_symbol,
    )
    .await;
    metrics::counter!(
        MOVERS_SOURCE,
        "source" => if preopen.is_empty() { "none" } else { "ticks" }
    )
    .increment(1);
    preopen
}

/// Runs one ranking query and parses it. Every failure is a warn plus an
/// empty result — the caller decides what an empty ranking means, because at
/// 09:13 it means "try ticks" and at 14:00 it means "keep what you hold".
async fn run_movers_query(
    client: &reqwest::Client,
    url: &str,
    sql: &str,
    id_to_symbol: &std::collections::HashMap<(u64, ExchangeSegment), String>,
) -> Vec<MoverRow> {
    let body = match client.get(url).query(&[("query", sql)]).send().await {
        Ok(resp) if resp.status().is_success() => match resp.text().await {
            Ok(b) => b,
            Err(err) => {
                tracing::warn!(?err, "depth rebalance: movers response unreadable");
                return Vec::new();
            }
        },
        Ok(resp) => {
            tracing::warn!(status = %resp.status(), "depth rebalance: movers query non-2xx");
            return Vec::new();
        }
        Err(err) => {
            tracing::warn!(?err, "depth rebalance: movers query failed");
            return Vec::new();
        }
    };
    match parse_movers_dataset_with_symbols(&body, id_to_symbol) {
        Ok(rows) => rows,
        Err(err) => {
            tracing::warn!(err, "depth rebalance: movers response unparseable");
            Vec::new()
        }
    }
}

/// Seconds to sleep to land [`REBALANCE_OFFSET_SECS`] past the next minute.
///
/// Pure so the boundary behaviour is testable without a clock — the whole
/// question is what happens at :00, at exactly the offset, and one second
/// after it, and an inline arithmetic expression inside a `sleep` cannot be
/// asserted at all.
///
/// Never returns zero. A zero sleep at the exact offset second would spin the
/// loop through the same minute repeatedly, firing a query every iteration
/// until the second rolled over — the sort of busy loop that shows up as
/// inexplicable database load.
#[must_use]
pub const fn secs_until_next_rebalance(second_of_minute: u64) -> u64 {
    let target = REBALANCE_OFFSET_SECS;
    if second_of_minute < target {
        target - second_of_minute
    } else {
        // Past this minute's slot: wait for the next one.
        60 - second_of_minute + target
    }
}

/// Publishes what BOTH depth pools currently believe they hold.
///
/// Called once before the loop (so the first minute is not blank) and once per
/// iteration immediately AFTER the reconcile, which is the only moment the
/// `held` vectors mean "acked on the wire".
///
/// Deliberately NOT called after `apply_*`: a swap sent this minute is
/// `pending`, not acknowledged, and publishing it would claim a subscription
/// the connection may still refuse. Publishing only reconciled state keeps the
/// error in the UNDERSTATING direction -- a contract reads unsubscribed for at
/// most one steering interval after it is taken -- so an operator auditing
/// "did the heaviest contract get a socket?" is never told yes when the answer
/// was no.
///
/// O(n) in held instruments (<=250 + <=5), once per minute, on this loop's own
/// task. The READ side, which is the one on the hot path, stays O(1).
fn publish_depth_subscriptions(
    view: &crate::depth_subscription_view::DepthSubscriptionView,
    sockets: &[RebalanceSocket],
    depth20: &[crate::depth20_track::Depth20LiveSocket],
) {
    view.publish_both_at(
        depth20
            .iter()
            .flat_map(|s| s.held.iter())
            .map(|i| (i.security_id, i.segment)),
        sockets
            .iter()
            .filter_map(|s| s.held)
            .map(|i| (i.security_id, i.segment)),
        chrono::Utc::now().timestamp(),
    );
}

/// The per-minute rebalance: the thing that makes every engine above live.
///
/// # Why the sockets are owned, not borrowed
///
/// It runs for the session and outlives the attach that dialed the
/// connections. Holding the channels is also what keeps them OPEN: a
/// `Sender` dropped at the end of the attach closes the channel, which is
/// exactly why the machinery was inert rather than merely idle.
///
/// # Why it refuses to start with no sockets
///
/// A rebalance over zero connections wakes every minute for a whole session to
/// decide swaps that can never be sent. Refusing loudly at the
/// start is the difference between a visible gap and a silent one.
// TEST-EXEMPT: async loop over secs_until_next_rebalance + depth200_ranked_steer::plan_ranked_minute + apply_decision, each separately tested.
pub async fn run_depth_rebalance(
    // 2026-10-02: the QuestDB config and the spot store are no longer taken.
    // Each minute used to load the ~22,000-row candidate set and run the
    // movers queries, and both results reached only a log count; nothing the
    // loop decides reads them. The attach still loads both, once.
    date_ist: String,
    mut sockets: Vec<RebalanceSocket>,
    mut depth20: Vec<crate::depth20_track::Depth20LiveSocket>,
    // What the pools hold, published for the tick drain to read.
    //
    // This loop is the ONLY place in the process that knows the answer: both
    // pools' `held` vectors are owned `&mut` here, and the frame drain -- where
    // the top-volume snapshot is taken -- cannot reach them. Without this the
    // `subscribed` column would have to be written `false` for every row, which
    // the column's own docs make worse than useless: it is the difference
    // between "we ranked it first" and "we were watching it".
    subscription_view: std::sync::Arc<crate::depth_subscription_view::DepthSubscriptionView>,
    // The operator-armed unsubscribe probe's config (scope lock, 2026-09-12).
    // Taken by value because it is three bools and this loop outlives every
    // borrow anyone could hand it. DEFAULT OFF -- see the struct.
    probe_cfg: tickvault_common::config::DepthUnsubscribeProbeConfig,
) {
    if sockets.is_empty() && depth20.is_empty() {
        tracing::error!(
            code = tickvault_common::error_code::ErrorCode::WsGapSubscriptionBatching.code_str(),
            "depth rebalance refused to start: NEITHER depth pool handed it a steerable \
             connection, so every at-the-money strike and every index window stays wherever \
             it was dialed for the whole session"
        );
        return;
    }
    pre_register_rebalance_counters();
    crate::depth20_track::pre_register_depth20_counters();
    // Seed all three first-packet outcome series at zero (2026-09-11), so a
    // counter whose first increment is the event it reports cannot be the
    // sample an exporter drops -- the 2026-08-28 seeding defect, not repeated.
    crate::depth_first_packet::pre_register_first_packet_counters();
    // The silent depth-200 swap resubscribe outcomes (scope lock 2026-10-13).
    tickvault_core::websocket::silent_swap::pre_register_silent_swap_counters();
    crate::depth200_ranked_steer::pre_register_ranked_counters();
    crate::depth20_ranked_steer::pre_register_depth20_ranked_counters();
    crate::depth_seed::pre_register_seed_counters();
    crate::dhan_contract_universe::pre_register_spot_backstop_counters();
    crate::depth_subscription_view::pre_register_view_counters();
    // The heartbeat, published by a task this loop cannot wedge.
    //
    // Registered BEFORE the first iteration: a loop that dies on its very
    // first pass would otherwise never create the series at all, and a
    // never-created series reads as missing data rather than as stale.
    let heartbeat = std::sync::Arc::new(std::sync::atomic::AtomicI64::new(0));
    spawn_rebalance_heartbeat(std::sync::Arc::clone(&heartbeat));
    tracing::info!(
        sockets = sockets.len(),
        offset_secs = REBALANCE_OFFSET_SECS,
        "depth rebalance started: the at-the-money strikes now follow spot through the session"
    );

    // The dial-time truth, published BEFORE the first sleep. Without it the
    // view stays empty for a whole steering interval and every snapshot in
    // that window records `subscribed = false` for contracts that were dialed
    // with a socket at boot.
    publish_depth_subscriptions(&subscription_view, &sockets, &depth20);
    {
        // Once per session, at info: an operator reading the boot log can see
        // that the view is POPULATED rather than having to infer it from
        // `subscribed` columns downstream. Reported as a PAIR, never a sum --
        // a pool that published nothing must not be hidden behind the other
        // pool's count, and that is exactly the state worth seeing.
        let (d20, d200) = subscription_view.published_counts();
        tracing::info!(
            depth20_instruments = d20,
            depth200_instruments = d200,
            "depth subscription view seeded from the dial — this is what the top-volume \
             snapshot will record as `subscribed`"
        );
    }

    // The probe fires at most ONCE per process, armed or not: a second run
    // would empty a second depth-200 socket, and the arming register in the
    // supervisor refuses Arm B a second time anyway.
    // Seeded from the PERSISTED day latch, not from `false` (2026-09-13).
    //
    // An in-memory flag is once-per-PROCESS, and the scope lock requires once
    // per SESSION. The unit restarts on deploy and on an OOM kill, so those
    // differ exactly when it matters: a restart at 11:00 would re-arm a probe
    // that already spent its shot at 09:20 and empty a SECOND depth-200
    // socket. The latch file carries the IST day it was spent on.
    let probe_latch = crate::depth_unsubscribe_probe::day_latch_path();
    // Sweep S5: the latch read runs off the shared tokio worker.
    let mut probe_run = tickvault_storage::off_worker::off_worker(|| {
        crate::depth_unsubscribe_probe::probe_already_ran_today(
            &probe_latch,
            crate::depth_unsubscribe_probe::today_ymd_ist(),
        )
    });
    // Depth-200 swap-in times for the 2026-10-20 minimum hold (scope lock
    // "DEPTH-200 HOLDS A SWAPPED-IN CONTRACT FOR AT LEAST 10 MINUTES"). Lives
    // here, beside `sockets`, because this loop is the only writer of what
    // the depth-200 sockets hold. Starts empty: a dial-placed contract has no
    // swap-in and is not held.
    let mut hold_book = crate::depth200_min_hold::Depth200HoldBook::new(sockets.len());
    let mut post_close_logged = false;
    let mut no_ranking_reported = false;
    let mut gainer_board_empty_reported = false;
    loop {
        let second = u64::from(ist_second_of_day_now() % 60);
        tokio::time::sleep(std::time::Duration::from_secs(secs_until_next_rebalance(
            second,
        )))
        .await;

        // Fold in last minute's swap verdicts BEFORE `held` is read: a swap
        // the connection refused (or never got to) must not be planned from.
        let unmarked_200 = reconcile_pending_swaps(&mut sockets);
        let unmarked_20 = crate::depth20_track::reconcile_pending_depth20_swaps(&mut depth20);
        if unmarked_200 > 0 || unmarked_20 > 0 {
            tracing::info!(
                unmarked_depth200_sockets = unmarked_200,
                unmarked_depth20_swaps = unmarked_20,
                "depth rebalance: believed holds reverted from connection acks — the \
                 affected swaps are planned again this minute"
            );
        }
        // Give up on contracts still dark past the first-packet window, on the
        // same beat that settles the swap-ack half of the same swap
        // (2026-09-11). Here and NOT on the drain: this walk is O(pending) and
        // the drain is the one task that must never stop reading the socket.
        crate::depth_first_packet::global_depth_first_packet_tracker()
            .sweep_expired_at(chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0));

        // Republish the reconciled truth. Placed here rather than at the end of
        // the iteration on purpose -- see `publish_depth_subscriptions`.
        publish_depth_subscriptions(&subscription_view, &sockets, &depth20);

        // ---- post-close gate (2026-09-08) ----
        //
        // The ranking stops at the capture-window end (15:40 IST — the last
        // snapshot is 15:39:59) and its last publish stays in the ArcSwap. Before
        // this gate the loop kept planning against that FROZEN ranking every
        // minute until the box stopped, re-sending capped and unfunded swaps to
        // a market that had closed: wire traffic on the depth sockets for a
        // ranking that could never change again. Reconcile and the published
        // subscription view above still run (they are reads); only the two
        // planners are skipped. The pre-open side is deliberately NOT gated:
        // the legacy at-the-money engine has to centre the boot dial before
        // 09:15, and the ranked engine cannot exist before then anyway.
        let secs_of_day = crate::dhan_feed_stack::ist_second_of_day_now();

        // ---- the operator-armed unsubscribe probe (scope lock, 2026-09-12) ----
        //
        // ONCE per session, in-session, and OFF by default. Placed here rather
        // than before the loop because the probe's baseline needs a live book:
        // run at 08:35 it would find a contract that has not traded yet,
        // report `inconclusive_thin_book`, and burn the session's one shot on
        // a market that was not open.
        //
        // The window is the one this loop already reasons about — from the
        // ranking deadline (09:20) to the capture end — so the probe cannot
        // run in the pre-open or after the close, and needs no second
        // market-hours notion of its own.
        //
        // ⚠ IT BLOCKS THIS LOOP for roughly two minutes when armed, and that
        // is deliberate: the at-the-money strikes go stale for a minute or
        // two, once, on a session an operator chose to spend on a
        // measurement. The alternative — a spawned task holding a cloned
        // sender — cannot stop the steering from swapping the socket
        // underneath the measurement, which would contaminate the one thing
        // the probe exists to produce.
        if !probe_run
            && probe_cfg.enabled
            && (RANKING_PUBLISH_DEADLINE_SECS_OF_DAY_IST
                ..tickvault_common::constants::TOP_VOLUME_CAPTURE_END_SECS_OF_DAY_IST
                    .saturating_sub(PROBE_NO_ARM_BEFORE_CLOSE_SECS))
                .contains(&secs_of_day)
        {
            probe_run = true;
            // The day is resolved HERE, not at boot.
            //
            // `today_ymd_ist` documents exactly this: "resolved at the moment
            // of the call rather than at boot … a process that spans midnight
            // would mark the wrong day". A boot-time value made that claim
            // false at its only caller, which is the shape this file keeps
            // recording — a correct docstring undone by its wiring.
            let probe_day = crate::depth_unsubscribe_probe::today_ymd_ist();
            // The stamp, BEFORE the block rather than after it.
            //
            // The heartbeat gauge is published by its own task, but the VALUE
            // it publishes is `now - stamp`, and only this loop writes the
            // stamp. So a blocking probe does not stop the heartbeat — it
            // makes the heartbeat report a growing age, which is exactly what
            // `depth-steering-stalled` alarms on at 180 s. Stamping here
            // starts that clock at the probe rather than at the END of the
            // PREVIOUS iteration, which is worth a whole minute of the budget.
            //
            // ⚠ RESIDUAL, stated rather than papered over: both arms plus
            // acks and restores run for roughly four minutes, so the age
            // still crosses 180 s for the back half of the probe. The alarm
            // needs TWO consecutive breaching 300 s periods, so a single
            // probe normally produces one — but an unlucky straddle of two
            // period boundaries would page. That is a once-a-day,
            // operator-armed window; the fix if it ever bites is to hand the
            // probe the stamp, which means widening its signature.
            heartbeat.store(now_epoch_secs(), std::sync::atomic::Ordering::Relaxed);
            // BEFORE the arm, never after: a crash mid-probe must leave the
            // day spent. Declining a re-run costs one measurement; permitting
            // one costs a second emptied socket on a live steering path.
            tickvault_storage::off_worker::off_worker(|| {
                crate::depth_unsubscribe_probe::mark_probe_ran_today(&probe_latch, probe_day)
            });
            crate::depth_unsubscribe_probe::run_configured(&probe_cfg, &mut sockets).await;
            // And again on the way out, so the very next heartbeat tick
            // reports a fresh age instead of carrying the block forward.
            heartbeat.store(now_epoch_secs(), std::sync::atomic::Ordering::Relaxed);
        }
        // The 2026-10-20 minimum hold's COMPARISON reading for this minute,
        // taken AFTER the probe block (which can hold this loop for minutes):
        // every swap-in is compared against this instant. The STAMP of a new
        // swap-in is a separate reading taken after `apply_decision` returns
        // (below), so a stamp never predates the real send. A contract is
        // released on the first minute at or past 600 s, never earlier.
        let steer_now = std::time::Instant::now();
        // ---- "no ranking by 09:20" (2026-09-08) ----
        //
        // Once per session, coded, log-sink only (no CloudWatch filter reads
        // this `source`; the cost decision is the operator's). `None` here
        // means the drain has never published a ranking: every counter reads
        // green while both depth pools sit on the boot dial for the whole
        // session — the 2026-09-08 morning, where the sockets steered on
        // nothing for thirty minutes and nothing said so. On an NSE holiday the
        // box runs and this line is EXPECTED once; that is the price of not
        // needing the trading calendar on this task.
        if !no_ranking_reported
            && (RANKING_PUBLISH_DEADLINE_SECS_OF_DAY_IST
                ..tickvault_common::constants::TOP_VOLUME_CAPTURE_END_SECS_OF_DAY_IST)
                .contains(&secs_of_day)
            && crate::depth200_candidates::global_depth200_candidates()
                .latest()
                .is_none()
        {
            no_ranking_reported = true;
            tracing::error!(
                code =
                    tickvault_common::error_code::ErrorCode::WsGapSubscriptionBatching.code_str(),
                source = "no_ranking_by_0920",
                secs_of_day,
                deadline = RANKING_PUBLISH_DEADLINE_SECS_OF_DAY_IST,
                "depth steering: NO volume ranking has been published five minutes into the \
                 session — both depth pools are still on the boot dial and will stay there. \
                 Expected while no code publishes a ranking: the publisher was removed with \
                 top_volume on 2026-10-22, so depth-200 steering cannot run until a new ranking \
                 is authorized and built. Nothing on this box can fix it."
            );
        }
        // ---- "gainer board empty by 10:00" (2026-09-08, audit row 29) ----
        //
        // Distinct from the arm above: a ranking EXISTS, it just admits no
        // stock option, because no underlying is up on the day. The sockets
        // will keep their current set all session and every counter reads
        // green. Once per session, coded, log-sink only — the all-falling day
        // is real and the filter is doing what the operator asked; the line
        // exists so the stillness is a decision he can read, not a silence.
        if !gainer_board_empty_reported
            && (GAINER_BOARD_EMPTY_DEADLINE_SECS_OF_DAY_IST
                ..tickvault_common::constants::TOP_VOLUME_CAPTURE_END_SECS_OF_DAY_IST)
                .contains(&secs_of_day)
            && crate::depth20_ranked_steer::global_depth20_candidates()
                .latest()
                .is_some_and(|list| list.is_empty())
        {
            gainer_board_empty_reported = true;
            tracing::error!(
                code =
                    tickvault_common::error_code::ErrorCode::WsGapSubscriptionBatching.code_str(),
                source = "gainer_board_empty_by_1000",
                secs_of_day,
                deadline = GAINER_BOARD_EMPTY_DEADLINE_SECS_OF_DAY_IST,
                "depth steering: the volume ranking is published but NO stock-option contract \
                 is gainer-eligible forty-five minutes into the session — every underlying \
                 is down on the day, so the depth-20 and depth-200 pools will hold their \
                 current set until a stock turns positive. This is the gainer filter working \
                 as locked, not a fault; it is reported once so the stillness is not silent."
            );
        }
        if secs_of_day >= tickvault_common::constants::TOP_VOLUME_CAPTURE_END_SECS_OF_DAY_IST {
            if !post_close_logged {
                post_close_logged = true;
                tracing::info!(
                    secs_of_day,
                    capture_end =
                        tickvault_common::constants::TOP_VOLUME_CAPTURE_END_SECS_OF_DAY_IST,
                    "depth rebalance: past the capture window — steering holds every socket \
                     where it is until the box stops"
                );
                // ---- tomorrow's seed (2026-09-08 THIRD) ----
                //
                // Written ONCE, here, from what the sockets HOLD — the steered
                // state after the hysteresis band — and only if a ranking was
                // published this session OR the pools were dialed from a seed
                // this boot. A session that never ranked still holds the boot
                // dial (index options), and a seed of those would be refused
                // at read time anyway; not writing it is simply the honest
                // form of the same answer. The seeded-boot arm is the
                // 2026-09-08 hostile-sweep finding: a process RESTARTED after
                // 15:40 has no ranking of its own, so without it a post-close
                // restart left yesterday's file in place — and the sockets it
                // holds (the seed itself, ranked and admitted the day before)
                // are exactly what tomorrow should start from.
                if crate::depth200_candidates::global_depth200_candidates()
                    .latest()
                    .is_some()
                    || crate::depth_seed::boot_seeded(crate::depth_seed::SeedPool::Depth200)
                    || crate::depth_seed::boot_seeded(crate::depth_seed::SeedPool::Depth20)
                {
                    write_tomorrows_seed(&date_ist, &sockets, &depth20);
                }
            }
            // Keep the rebalance heartbeat fresh post-close so the stall alarm
            // does not climb forever while the steering loop intentionally holds.
            heartbeat.store(now_epoch_secs(), std::sync::atomic::Ordering::Relaxed);
            continue;
        }

        // No per-minute candidate load and no movers query (2026-10-02).
        // Both used to run here and reached only the log line at the end of
        // this iteration; the ranked steering below reads the drain's volume
        // ranking, and the pre-ranking arms hold. A per-minute database query
        // also delayed the heartbeat stamp by up to its timeout.
        // Pinned by `the_steering_loop_runs_no_per_minute_candidate_or_movers_load`.

        // What the four index sockets are believed to hold, in dial order.
        // Read from the sockets rather than tracked separately: two records of
        // the same fact drift, and a drift here produces swaps the guard
        // refuses forever.
        let held: Vec<SubscribeInstrument> = sockets.iter().filter_map(|s| s.held).collect();

        // ---- the volume-ranking divergence report (2026-09-08) ----
        //
        // READ-ONLY. This block changes no subscription and sends no command;
        // the ranked steering BELOW is what moves the sockets, at most one
        // swap per socket per minute. The line exists so a reader can tell
        // "the ranking and the sockets disagree" from "the planner chose not
        // to act this minute" (capped, unfunded, or an empty ranking). Kept
        // after the steering was wired, because the 2026-08-26 violation was
        // found by reading the code rather than by a line that said so.
        //
        // Read AFTER the reconcile, which is the only moment `held` means
        // "acked on the wire" rather than "sent and hoped for", matching the
        // discipline `publish_depth_subscriptions` already documents.
        {
            let held_keys: Vec<(u64, ExchangeSegment)> =
                held.iter().map(|i| (i.security_id, i.segment)).collect();
            match crate::depth200_candidates::report_divergence(
                crate::depth200_candidates::global_depth200_candidates(),
                &held_keys,
            ) {
                // Before the drain's first 5-second ranking -- and every minute
                // of a session in which the drain never ranks at all. Logged at
                // debug rather than info: on a healthy morning this is true for
                // under a minute, and a per-minute info line for a transient
                // startup state is how a log stops being read.
                None => tracing::debug!(
                    held = held_keys.len(),
                    "depth-200 volume ranking not yet published — no divergence claimed"
                ),
                Some(d) if d.is_aligned() => tracing::debug!(
                    held = d.held_total,
                    "depth-200 holds exactly what the volume ranking selects"
                ),
                Some(d) => tracing::info!(
                    held = d.held_total,
                    sockets_off_ranking = d.held_off_ranking.len(),
                    ranked_unheld = d.ranked_unheld.len(),
                    off_ranking = ?d.held_off_ranking,
                    should_hold = ?d.ranked_unheld,
                    "depth-200 diverges from the volume ranking the 2026-09-06 lock \
                     mandates — this line only REPORTS; the ranked steering below \
                     is what moves the sockets, at most one swap per socket per minute"
                ),
            }
        }

        // ---- depth-20: a STATIC day set, never steered (2026-09-24) ----
        //
        // The operator's 2026-09-24 design (scope lock "2026-09-24 — DEPTH-20
        // IS A STATIC DAY SET") fixes depth-20 at the attach: every F&O
        // underlying's NSE cash spot from 09:00, plus NIFTY and BANKNIFTY
        // ATM ±k once the pre-open price is final at 09:12. The set then holds
        // until the close.
        //
        // So this loop plans NOTHING for depth-20 and sends no swap and no
        // unsubscribe. Dhan was measured ignoring the depth unsubscribe on
        // both codes, and a set that never changes cannot leave a ghost
        // stream behind. The reconcile and the published view above still
        // run, so the `subscribed` column and tomorrow's seed stay truthful.

        // The heartbeat stamp. Written on EVERY iteration — including the
        // overwhelmingly common quiet one, which is exactly when a signal
        // that only appears on activity would be missing.
        //
        // A STAMP, not the gauge itself: the ticker below publishes the age.
        // Publishing here would freeze the gauge at its last value if this
        // loop ever wedged, and a frozen zero reads as perfectly healthy —
        // the false-OK the gauge exists to prevent.
        heartbeat.store(now_epoch_secs(), std::sync::atomic::Ordering::Relaxed);

        // ---- depth-200: the VOLUME ranking once it exists, the ATM engine until then ----
        //
        // 2026-09-08. The divergence block above made the 2026-09-06 lock's
        // gap MEASURABLE; this is the step that closes it. Once the drain has
        // published a ranking, the five depth-200 sockets follow it —
        // delta-only, edge-triggered, capped per minute
        // (`depth200_ranked_steer`) — and the at-the-money engine is not
        // consulted again this session. Before the first ranking (pre-open:
        // every volume is zero and a ranking would be meaningless) the
        // legacy engine keeps the sockets where the dial put them.
        //
        // `Some(empty)` is NOT the same as `None`: an empty ranking means the
        // ranking layer ran and selected nothing (a quiet window, or every
        // row refused by its monotonicity gate), and the planner answers that
        // with zero swaps rather than a fallback to the banned engine.
        let ranking = crate::depth200_candidates::global_depth200_candidates().latest();
        let (decision, engine) = match ranking.as_deref() {
            Some(ranked) => {
                // Real socket indices, `None` for a socket that never
                // subscribed — the planner needs the position, so the
                // `filter_map` above (which collapses gaps) is not used here.
                let held_slots: Vec<Option<SubscribeInstrument>> =
                    sockets.iter().map(|s| s.held).collect();
                // The 2026-10-20 minimum hold: line the book up with the
                // reconciled holds (a refused swap gets its old contract's
                // swap-in back), then per socket the held contract's underlying
                // when it is locked (`None` otherwise), so the planner keeps that
                // name on that socket and never places a same-underlying contract
                // elsewhere. O(sockets), one map probe per held socket; not per frame.
                hold_book.observe(&held_slots);
                let hold_mask = hold_book.locked_mask(&held_slots, steer_now, |instrument| {
                    crate::depth200_min_hold::depth200_held_underlying(
                        crate::contract_underlying_map::global_contract_underlying_map(),
                        instrument,
                    )
                });
                let ranked_decision = crate::depth200_ranked_steer::plan_ranked_minute(
                    &held_slots,
                    ranked,
                    &hold_mask,
                );
                crate::depth200_ranked_steer::record_ranked_decision(&ranked_decision);
                // Same per-minute read-out as depth-20 above (observability
                // audit gap 1): every count the counters carry, in one line,
                // only on a minute that moved or refused something.
                let planned_200 = ranked_decision.swaps.len();
                if planned_200 > 0
                    || ranked_decision.capped > 0
                    || ranked_decision.unplaced > 0
                    || ranked_decision.min_hold > 0
                    || ranked_decision.held_back > 0
                {
                    tracing::info!(
                        planned = planned_200,
                        capped = ranked_decision.capped,
                        unplaced = ranked_decision.unplaced,
                        kept = ranked_decision.kept,
                        min_hold = ranked_decision.min_hold,
                        held_back = ranked_decision.held_back,
                        ranked = ranked.len(),
                        "depth-200 ranked steering this minute — planned swaps go to the wire; \
                         capped and unplaced are retried next minute; min_hold sockets keep a \
                         contract swapped in under 10 minutes ago, and held_back contracts \
                         wait for them (never counted as unplaced)"
                    );
                }
                (
                    RebalanceDecision {
                        atm_swaps: ranked_decision.swaps,
                    },
                    "volume_ranking",
                )
            }
            // Same hold as depth-20 above: a seeded pool is not handed to the
            // at-the-money engine, which would re-centre it onto index pairs.
            None if crate::depth_seed::boot_seeded(crate::depth_seed::SeedPool::Depth200) => {
                (RebalanceDecision::default(), "seed_until_first_ranking")
            }
            // 2026-09-23 (websocket-connection-scope-lock.md, "DEPTH-200 IS
            // STOCK OPTIONS AT EVERY STAGE"): before the first ranking the
            // pool HOLDS what the boot dial placed — up to five stock-option
            // at-the-money legs from distinct movers. It is NOT handed to
            // `plan_minute`, whose four index sockets would re-centre the pool
            // onto NIFTY/BANKNIFTY options: the exact class the operator
            // banned from depth-200. An empty slot stays empty until the
            // ranking fills it; an index option is never a gap-filler.
            None => (RebalanceDecision::default(), "hold_until_first_ranking"),
        };
        if decision.is_quiet() {
            // The overwhelmingly common minute. No log line: ~375 of these a
            // session would bury the ones that matter.
            continue;
        }
        let sent = apply_decision(&mut sockets, &decision);
        // Stamp the swaps that actually queued (their socket now holds the new
        // contract): each starts its 600 s minimum hold NOW, read after
        // `apply_decision` returned, so the stamp is never earlier than the
        // send (a stamp from the top of the minute would release the contract
        // up to the probe's duration early).
        let sent_at = std::time::Instant::now();
        hold_book.note_sent_swaps(
            &decision.atm_swaps,
            |index| sockets.get(index).and_then(|s| s.held),
            sent_at,
        );
        tracing::info!(
            sent,
            engine,
            swaps = decision.atm_swaps.len(),
            "depth rebalance moved sockets"
        );
    }
}

/// Writes what the depth sockets hold to the seed file the next boot dials
/// from. Fail-soft: a write failure is logged at warn and costs nothing else —
/// tomorrow simply dials as today did.
// TEST-EXEMPT: thin composition of DepthSeed::from_holdings + write_depth_seed, both tested in depth_seed.rs; the call site is pinned by the_loop_writes_tomorrows_seed_at_the_capture_window_close.
fn write_tomorrows_seed(
    date_ist: &str,
    sockets: &[RebalanceSocket],
    depth20: &[crate::depth20_track::Depth20LiveSocket],
) {
    // Stamp each held contract with today's (expiry, strike, leg) so tomorrow's
    // boot refuses an id that has come to mean a different contract overnight
    // (Dhan documents derivative ids as unstable). An unreadable artifact
    // stamps zeros — identity unknown — and the seed is still written, so the
    // pre-2026-09-08 behaviour is the floor, never a lost seed.
    let identities = match tickvault_storage::off_worker::off_worker(|| {
        crate::dhan_contract_universe::read_contract_artifact(date_ist)
    }) {
        Ok(rows) => crate::depth_seed::identity_index(&rows),
        Err(err) => {
            tracing::warn!(
                %err,
                "depth rebalance: today's contract artifact is unreadable at the close — \
                 the dial seed is written without contract identities"
            );
            std::collections::HashMap::new()
        }
    };
    let seed = crate::depth_seed::DepthSeed::from_holdings(
        date_ist,
        sockets.iter().filter_map(|s| s.held),
        depth20.iter().flat_map(|s| s.held.iter().copied()),
        |id| identities.get(&id).copied(),
    );
    if seed.is_empty() {
        return;
    }
    let path = crate::depth_seed::seed_path();
    // Sweep S5: the write, fsync and rename run off the shared tokio worker.
    match tickvault_storage::off_worker::off_worker(|| {
        crate::depth_seed::write_depth_seed(&path, &seed)
    }) {
        Ok(()) => tracing::info!(
            path = %path.display(),
            depth_200 = seed.depth_200.len(),
            depth_20 = seed.depth_20.len(),
            "depth rebalance: wrote the close-of-session holdings as tomorrow's dial seed"
        ),
        Err(err) => tracing::warn!(
            path = %path.display(),
            %err,
            "depth rebalance: could not write tomorrow's dial seed — the next boot dials \
             the index at-the-money set until its first ranking"
        ),
    }
}

/// Seconds since the Unix epoch, or 0 if the clock is unreadable.
#[must_use]
fn now_epoch_secs() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Publishes the rebalance age forever, from a task the loop cannot wedge.
///
/// Separate from the loop deliberately. If the loop stalls on a query, this
/// keeps publishing a GROWING age and the alarm fires. If the whole task tree
/// dies, nothing publishes at all and CloudWatch sees missing data — which,
/// treated as breaching, fires too. Those are the two ways depth steering can
/// die, and both are visible.
// TEST-EXEMPT: spawn wrapper over rebalance_age_value, which is tested directly.
fn spawn_rebalance_heartbeat(stamp: std::sync::Arc<std::sync::atomic::AtomicI64>) {
    tokio::spawn(async move {
        loop {
            let last = stamp.load(std::sync::atomic::Ordering::Relaxed);
            metrics::gauge!(REBALANCE_AGE_SECS).set(rebalance_age_value(last, now_epoch_secs()));
            tokio::time::sleep(std::time::Duration::from_secs(REBALANCE_HEARTBEAT_SECS)).await;
        }
    });
}

/// Everything the attach needs to shape depth, loaded once.
///
/// Both halves — the depth-20 layout and the fifth depth-200 socket — need the
/// same candidate slice and the same ranking. Loading them once is not only
/// cheaper: two loads a few seconds apart can disagree, and a disagreement
/// here means the fifth socket is chosen from one moment's ranking while the
/// movers sockets are filled from another's.
#[derive(Debug, Clone, Default)]
pub struct AttachInputs {
    /// The contract slice the depth selector consumes.
    pub candidates: Vec<DepthCandidate>,
    /// Today's stock moves, unranked.
    pub movers: Vec<MoverRow>,
}

/// Loads both halves in one pass.
// TEST-EXEMPT: async composition of load_depth_candidates + fetch_movers, both tested.
pub async fn load_attach_inputs(
    questdb: &tickvault_common::config::QuestDbConfig,
    spot_store: &crate::spot_price_store::SpotPriceStore,
    date_ist: &str,
    today_ymd: u32,
    today_ist_micros: i64,
) -> AttachInputs {
    AttachInputs {
        candidates: crate::dhan_depth_universe::load_depth_candidates(
            questdb, spot_store, date_ist, today_ymd,
        )
        .await,
        movers: fetch_movers(questdb, today_ist_micros).await,
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(underlying: &str, strike: f64, leg: &str, id: i64, spot: f64) -> DepthCandidate {
        DepthCandidate {
            underlying: underlying.to_owned(),
            contract_security_id: id,
            expiry_micros: 1_900_000_000_000_000,
            strike,
            spot,
            leg: leg.to_owned(),
            is_index_option: underlying == "NIFTY" || underlying == "BANKNIFTY",
        }
    }

    fn mover(id: u64, symbol: &str, pct: f64) -> MoverRow {
        MoverRow {
            security_id: id,
            segment: MOVER_UNDERLYING_SEGMENT,
            symbol: symbol.to_owned(),
            pct_change: pct,
        }
    }

    // ---- strike_paise ----

    #[test]
    fn a_strike_becomes_exact_paise() {
        assert_eq!(strike_paise(24_500.0), Some(2_450_000));
        assert_eq!(strike_paise(24_500.5), Some(2_450_050));
    }

    #[test]
    fn a_strike_a_hair_under_rounds_up_rather_than_splitting_the_pair() {
        // The whole reason paise exist here. Truncation would file this one
        // paise low, and the CE at 24499.999999 would never meet the PE at
        // 24500.0 — two legs of one strike, silently unpaired.
        assert_eq!(strike_paise(24_499.999_999), strike_paise(24_500.0));
    }

    #[test]
    fn a_strike_that_is_not_a_number_is_refused() {
        assert_eq!(strike_paise(f64::NAN), None);
        assert_eq!(strike_paise(f64::INFINITY), None);
        assert_eq!(strike_paise(0.0), None);
        assert_eq!(strike_paise(-100.0), None);
    }

    #[test]
    fn an_absurd_strike_is_refused_rather_than_saturated() {
        // Two absurd values both saturate to i64::MAX and would compare EQUAL,
        // pairing a call at 1e30 with a put at 2e30 as one strike.
        assert_eq!(strike_paise(1e30), None);
        assert_eq!(strike_paise(2e30), None);
    }

    // ---- consensus_spot ----

    /// The ordinary case: every row carries the same price, so there is
    /// nothing to decide.
    #[test]
    fn one_agreed_spot_is_returned_unchanged() {
        let rows = [
            candidate("NIFTY", 24_500.0, "CE", 101, 24_480.0),
            candidate("NIFTY", 24_550.0, "PE", 102, 24_480.0),
        ];
        let got = consensus_spot(&rows, "NIFTY", nearest_expiry_for(&rows, "NIFTY"));
        assert!((got.expect("a spot") - 24_480.0).abs() < f64::EPSILON);
    }

    /// The stale-strike shape the per-strike `LATEST ON ts` query produces:
    /// one strike stopped being quoted at 09:47 and kept 09:47's price while
    /// the rest of the chain moved on. The majority price wins — NOT the
    /// first row, NOT the last.
    #[test]
    fn the_majority_price_wins_over_a_stale_strike() {
        let rows = [
            // The stale one, FIRST in the slice — first-wins would take it.
            candidate("NIFTY", 24_400.0, "CE", 101, 24_100.0),
            candidate("NIFTY", 24_500.0, "CE", 102, 24_480.0),
            candidate("NIFTY", 24_550.0, "CE", 103, 24_480.0),
        ];
        let got = consensus_spot(&rows, "NIFTY", nearest_expiry_for(&rows, "NIFTY"));
        assert!((got.expect("a spot") - 24_480.0).abs() < f64::EPSILON);
    }

    /// Reversing the rows cannot change the answer — the property the whole
    /// rule exists for, pinned here as a case a reader can see rather than
    /// only as a generated one.
    #[test]
    fn reversing_the_rows_gives_the_same_spot() {
        let rows = [
            candidate("NIFTY", 24_400.0, "CE", 101, 24_100.0),
            candidate("NIFTY", 24_500.0, "CE", 102, 24_480.0),
            candidate("NIFTY", 24_550.0, "CE", 103, 24_480.0),
        ];
        let mut back = rows.clone();
        back.reverse();
        let nearest = nearest_expiry_for(&rows, "NIFTY");
        assert_eq!(
            consensus_spot(&rows, "NIFTY", nearest).map(f64::to_bits),
            consensus_spot(&back, "NIFTY", nearest).map(f64::to_bits),
        );
    }

    /// A tie between two equally-attested prices goes to the LOWER one.
    /// Arbitrary between them, deterministic against the input order — which
    /// is the property that stops the socket alternating all day.
    #[test]
    fn an_exact_tie_goes_to_the_lower_price() {
        let rows = [
            candidate("NIFTY", 24_500.0, "CE", 101, 24_600.0),
            candidate("NIFTY", 24_550.0, "CE", 102, 24_400.0),
        ];
        let got = consensus_spot(&rows, "NIFTY", nearest_expiry_for(&rows, "NIFTY"));
        assert!((got.expect("a spot") - 24_400.0).abs() < f64::EPSILON);
    }

    /// Values that are not prices are not candidates for the consensus at
    /// all, however many rows carry them.
    #[test]
    fn non_prices_never_win_the_vote() {
        let rows = [
            candidate("NIFTY", 24_400.0, "CE", 101, 0.0),
            candidate("NIFTY", 24_450.0, "CE", 102, -1.0),
            candidate("NIFTY", 24_500.0, "CE", 103, f64::NAN),
            candidate("NIFTY", 24_550.0, "CE", 104, 24_480.0),
        ];
        let got = consensus_spot(&rows, "NIFTY", nearest_expiry_for(&rows, "NIFTY"));
        assert!((got.expect("a spot") - 24_480.0).abs() < f64::EPSILON);
    }

    /// No usable price at all is `None`, never a guess.
    #[test]
    fn no_usable_price_is_none() {
        let rows = [candidate("NIFTY", 24_400.0, "CE", 101, 0.0)];
        assert!(consensus_spot(&rows, "NIFTY", nearest_expiry_for(&rows, "NIFTY")).is_none());
    }

    // ---- chain_minutes_from_candidates ----

    #[test]
    fn both_legs_of_a_strike_become_one_pair() {
        let got = chain_minutes_from_candidates(&[
            candidate("NIFTY", 24_500.0, "CE", 101, 24_480.0),
            candidate("NIFTY", 24_500.0, "PE", 102, 24_480.0),
        ]);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].underlying, "NIFTY");
        assert!((got[0].spot - 24_480.0).abs() < f64::EPSILON);
        assert_eq!(got[0].pairs.len(), 1);
        assert_eq!(got[0].pairs[0].ce_security_id, 101);
        assert_eq!(got[0].pairs[0].pe_security_id, 102);
    }

    #[test]
    fn a_strike_with_one_leg_is_dropped_whole() {
        // Not "subscribe the call and leave the put where it was" — the two
        // sockets would then be reading different strikes of the same
        // underlying, which is worse than not moving at all.
        let got = chain_minutes_from_candidates(&[
            candidate("NIFTY", 24_500.0, "CE", 101, 24_480.0),
            candidate("NIFTY", 24_600.0, "CE", 103, 24_480.0),
            candidate("NIFTY", 24_600.0, "PE", 104, 24_480.0),
        ]);
        assert_eq!(got[0].pairs.len(), 1);
        assert_eq!(got[0].pairs[0].strike_paise, 2_460_000);
    }

    #[test]
    fn pairs_come_back_in_ascending_strike_order() {
        let got = chain_minutes_from_candidates(&[
            candidate("NIFTY", 24_600.0, "CE", 103, 24_480.0),
            candidate("NIFTY", 24_600.0, "PE", 104, 24_480.0),
            candidate("NIFTY", 24_400.0, "CE", 105, 24_480.0),
            candidate("NIFTY", 24_400.0, "PE", 106, 24_480.0),
            candidate("NIFTY", 24_500.0, "CE", 101, 24_480.0),
            candidate("NIFTY", 24_500.0, "PE", 102, 24_480.0),
        ]);
        let strikes: Vec<i64> = got[0].pairs.iter().map(|p| p.strike_paise).collect();
        assert_eq!(strikes, vec![2_440_000, 2_450_000, 2_460_000]);
    }

    #[test]
    fn two_underlyings_stay_separate() {
        let got = chain_minutes_from_candidates(&[
            candidate("NIFTY", 24_500.0, "CE", 101, 24_480.0),
            candidate("NIFTY", 24_500.0, "PE", 102, 24_480.0),
            candidate("BANKNIFTY", 54_000.0, "CE", 201, 53_950.0),
            candidate("BANKNIFTY", 54_000.0, "PE", 202, 53_950.0),
        ]);
        assert_eq!(got.len(), 2);
        let nifty = got.iter().find(|m| m.underlying == "NIFTY").expect("nifty");
        let bank = got
            .iter()
            .find(|m| m.underlying == "BANKNIFTY")
            .expect("banknifty");
        assert_eq!(nifty.pairs[0].ce_security_id, 101);
        assert_eq!(bank.pairs[0].ce_security_id, 201);
        assert!((bank.spot - 53_950.0).abs() < f64::EPSILON);
    }

    #[test]
    fn a_stock_option_never_reaches_the_index_chain() {
        // The index tracker's four sockets are NIFTY and BANKNIFTY by
        // operator lock. A stock leaking in would take one.
        let mut stock = candidate("RELIANCE", 3_000.0, "CE", 301, 2_990.0);
        stock.is_index_option = false;
        let mut stock_pe = candidate("RELIANCE", 3_000.0, "PE", 302, 2_990.0);
        stock_pe.is_index_option = false;
        let got = chain_minutes_from_candidates(&[stock, stock_pe]);
        assert!(got.is_empty());
    }

    #[test]
    fn a_zero_contract_id_is_refused_rather_than_subscribed() {
        // Instrument 0 is a perfectly well-formed subscription that returns
        // nothing forever and looks completely healthy.
        let got = chain_minutes_from_candidates(&[
            candidate("NIFTY", 24_500.0, "CE", 0, 24_480.0),
            candidate("NIFTY", 24_500.0, "PE", 102, 24_480.0),
        ]);
        assert!(got.is_empty());
    }

    #[test]
    fn a_spot_that_is_not_a_number_drops_the_underlying() {
        let got = chain_minutes_from_candidates(&[
            candidate("NIFTY", 24_500.0, "CE", 101, f64::NAN),
            candidate("NIFTY", 24_500.0, "PE", 102, f64::NAN),
        ]);
        assert!(got.is_empty());
    }

    #[test]
    fn an_unrecognised_leg_does_not_fill_either_side() {
        let got = chain_minutes_from_candidates(&[
            candidate("NIFTY", 24_500.0, "XX", 101, 24_480.0),
            candidate("NIFTY", 24_500.0, "PE", 102, 24_480.0),
        ]);
        assert!(got.is_empty());
    }

    #[test]
    fn an_empty_slice_is_an_empty_result_not_a_panic() {
        assert!(chain_minutes_from_candidates(&[]).is_empty());
    }

    // ---- atm_pair_for ----

    #[test]
    fn the_nearest_strike_to_spot_wins() {
        let rows = vec![
            candidate("RELIANCE", 2_900.0, "CE", 1, 2_988.0),
            candidate("RELIANCE", 2_900.0, "PE", 2, 2_988.0),
            candidate("RELIANCE", 3_000.0, "CE", 3, 2_988.0),
            candidate("RELIANCE", 3_000.0, "PE", 4, 2_988.0),
        ];
        let got = atm_pair_for(&rows, "RELIANCE").expect("a pair");
        assert_eq!(got.strike_paise, 300_000);
        assert_eq!(got.ce_security_id, 3);
        assert_eq!(got.pe_security_id, 4);
    }

    #[test]
    fn an_exact_midpoint_resolves_the_same_way_every_time() {
        // Spot exactly between two strikes. Without the deterministic order
        // the `HashMap` iteration decides, and the socket flips between two
        // strikes on alternating minutes over a distinction not in the data.
        let rows = vec![
            candidate("RELIANCE", 2_900.0, "CE", 1, 2_950.0),
            candidate("RELIANCE", 2_900.0, "PE", 2, 2_950.0),
            candidate("RELIANCE", 3_000.0, "CE", 3, 2_950.0),
            candidate("RELIANCE", 3_000.0, "PE", 4, 2_950.0),
        ];
        let first = atm_pair_for(&rows, "RELIANCE").expect("a pair");
        for _ in 0..50 {
            assert_eq!(atm_pair_for(&rows, "RELIANCE"), Some(first));
        }
        // And it is the LOWER strike, as documented.
        assert_eq!(first.strike_paise, 290_000);
    }

    #[test]
    fn a_ladder_with_no_complete_pair_yields_nothing() {
        let rows = vec![
            candidate("RELIANCE", 2_900.0, "CE", 1, 2_988.0),
            candidate("RELIANCE", 3_000.0, "CE", 3, 2_988.0),
        ];
        assert_eq!(atm_pair_for(&rows, "RELIANCE"), None);
    }

    #[test]
    fn an_underlying_absent_from_the_slice_yields_nothing() {
        let rows = vec![candidate("NIFTY", 24_500.0, "CE", 101, 24_480.0)];
        assert_eq!(atm_pair_for(&rows, "RELIANCE"), None);
    }

    #[test]
    fn a_ladder_with_no_usable_spot_yields_nothing() {
        let rows = vec![
            candidate("RELIANCE", 2_900.0, "CE", 1, 0.0),
            candidate("RELIANCE", 2_900.0, "PE", 2, 0.0),
        ];
        assert_eq!(atm_pair_for(&rows, "RELIANCE"), None);
    }

    // ---- build_movers_query ----

    #[test]
    fn the_movers_query_ranks_on_the_previous_day_column() {
        // 2026-09-22: the previous form of this test was VACUOUS. It asserted
        // `contains("close_pct_from_prev_day")` — satisfied by the SELECT
        // ALIAS whatever column feeds it — and `!contains("open_pct")`, a
        // column name that no longer exists after the 2026-09-19 rename to
        // `open_percentage_change`. Pointing the query at the wrong column
        // passed both. It now pins the SOURCE column, token-anchored, because
        // `percentage_change` is a substring of `open_percentage_change`.
        let sql = build_movers_query(1_900_000_000_000_000);
        assert!(
            sql.contains(
                "SELECT security_id, percentage_change AS close_pct_from_prev_day FROM candles_1m"
            ),
            "the query must read and alias the previous-day percentage_change column directly from candles_1m: {sql}"
        );
        for forbidden in ["open_percentage_change", "open_pct", "open_gap_pct"] {
            assert!(
                !sql.contains(forbidden),
                "{forbidden} is an open-anchored percentage — a plausible, \
                 completely different ranking: {sql}"
            );
        }
    }

    #[test]
    fn the_movers_query_is_bounded_to_today() {
        // Without this the same LATEST ON returns yesterday's ranking, which
        // is indistinguishable from a real one.
        //
        // 2026-08-28: the bound is now today's midnight PLUS the 09:15 market
        // open (33_300 s = 33_300_000_000 micros), so pre-open auction candles
        // cannot pre-empt the purpose-built tick ranking that meets the 09:13
        // deadline. Still bounded to today - that property is what this test
        // is for and it is asserted below independently of the offset.
        let sql = build_movers_query(1_900_000_000_000_000);
        assert!(sql.contains("ts >= 1900033300000000"), "{sql}");
        // Bounded-to-today, restated in a form the offset cannot weaken: the
        // floor must be at or after midnight and strictly inside the same day.
        assert!(
            !sql.contains("ts >= 1899"),
            "floor fell into yesterday: {sql}"
        );
        assert!(
            sql.contains("LATEST ON ts PARTITION BY security_id"),
            "{sql}"
        );
    }

    #[test]
    fn the_movers_query_reads_cash_equities_not_indices() {
        let sql = build_movers_query(1);
        assert!(sql.contains("'NSE_EQ'"), "{sql}");
        assert!(!sql.contains("IDX_I"), "{sql}");
    }

    #[test]
    fn the_movers_query_does_not_join_frozen_instrument_lifecycle() {
        for sql in [build_movers_query(1), build_preopen_movers_query(1)] {
            assert!(
                !sql.contains("instrument_lifecycle"),
                "instrument_lifecycle has no live writer (Quote 44); symbols resolve via read_symbol_map: {sql}"
            );
            assert!(
                !sql.to_ascii_uppercase().contains("LEFT JOIN"),
                "must never LEFT JOIN: {sql}"
            );
        }
    }

    #[test]
    fn test_invert_symbol_map_for_movers_and_parse_movers_dataset_with_symbols() {
        let mut raw_map = std::collections::HashMap::new();
        raw_map.insert(
            "RELIANCE".to_owned(),
            (2885_u64, MOVER_UNDERLYING_SEGMENT as u8),
        );
        raw_map.insert(
            "INFY".to_owned(),
            (1594_u64, MOVER_UNDERLYING_SEGMENT as u8),
        );
        raw_map.insert("NIFTY".to_owned(), (13_u64, ExchangeSegment::IdxI as u8));
        let id_to_sym = invert_symbol_map_for_movers(&raw_map);
        assert_eq!(
            id_to_sym
                .get(&(2885, MOVER_UNDERLYING_SEGMENT))
                .map(String::as_str),
            Some("RELIANCE")
        );
        assert!(
            !id_to_sym.contains_key(&(13, ExchangeSegment::IdxI)),
            "index segment must be excluded"
        );

        // 2-column QuestDB response: [security_id, pct_change]; unknown sid 999999 is dropped.
        let body = r#"{"dataset":[[2885,8.21],[999999,12.5],[1594,-5.93]]}"#;
        let got = parse_movers_dataset_with_symbols(body, &id_to_sym).expect("parses 2-col");
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].symbol, "RELIANCE");
        assert_eq!(got[1].symbol, "INFY");
    }

    // ---- parse_movers_dataset ----

    #[test]
    fn a_well_formed_dataset_parses() {
        let body = r#"{"dataset":[[2885,"RELIANCE",8.21],[1594,"INFY",-5.93]]}"#;
        let got = parse_movers_dataset(body).expect("valid dataset");
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].security_id, 2885);
        assert_eq!(got[0].symbol, "RELIANCE");
        assert!((got[0].pct_change - 8.21).abs() < 1e-9);
        assert_eq!(got[0].segment, ExchangeSegment::NseEquity);
        assert!((got[1].pct_change + 5.93).abs() < 1e-9);
    }

    #[test]
    fn garbage_is_an_error_not_an_empty_ranking() {
        // The distinction that matters: an empty Vec for garbage is
        // indistinguishable from a genuinely flat market, and the response to
        // those two differs.
        assert!(parse_movers_dataset("not json").is_err());
        assert!(parse_movers_dataset(r#"{"columns":[]}"#).is_err());
    }

    #[test]
    fn an_empty_dataset_is_a_flat_market_not_an_error() {
        let got = parse_movers_dataset(r#"{"dataset":[]}"#).expect("valid, empty");
        assert!(got.is_empty());
    }

    #[test]
    fn a_bad_row_is_skipped_and_the_good_ones_survive() {
        let body = r#"{"dataset":[
            [0,"ZEROID",1.0],
            [2885,"",2.0],
            [1594,"INFY"],
            "not a row",
            [7,"SHORT"],
            [2885,"RELIANCE",8.21]
        ]}"#;
        let got = parse_movers_dataset(body).expect("valid dataset");
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].symbol, "RELIANCE");
    }

    #[test]
    fn a_null_percentage_is_skipped_rather_than_read_as_flat() {
        // A stock whose candle carried no baseline. Zero would rank it as
        // flat, which is a claim; absent is the truth.
        let body = r#"{"dataset":[[2885,"RELIANCE",null],[1594,"INFY",1.5]]}"#;
        let got = parse_movers_dataset(body).expect("valid dataset");
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].symbol, "INFY");
    }

    #[test]
    fn the_row_converts_to_the_identity_the_ranking_takes() {
        let row = mover(2885, "RELIANCE", 8.21);
        let m = row.to_move();
        assert_eq!(m.security_id, 2885);
        assert_eq!(m.segment, ExchangeSegment::NseEquity);
        assert!((m.pct_change - 8.21).abs() < f64::EPSILON);
        assert_eq!(m.key(), (2885, ExchangeSegment::NseEquity));
    }

    // ---- the borrowed view ----

    #[test]
    fn the_owned_minute_lends_the_tracker_its_pairs() {
        let owned = OwnedChainMinute {
            underlying: "NIFTY".to_owned(),
            spot: 24_480.0,
            pairs: vec![StrikePair {
                strike_paise: 2_450_000,
                ce_security_id: 101,
                pe_security_id: 102,
            }],
        };
        let borrowed = owned.as_minute();
        assert_eq!(borrowed.underlying, "NIFTY");
        assert!((borrowed.spot - 24_480.0).abs() < f64::EPSILON);
        assert_eq!(borrowed.pairs.len(), 1);
        assert_eq!(borrowed.pairs[0].ce_security_id, 101);
    }

    #[test]
    fn the_stock_option_segment_can_actually_carry_a_book() {
        // A segment Dhan does not serve depth on would produce a socket that
        // dies on connect (200-level) or sits live and silent (20-level).
        assert!(crate::dhan_depth_universe::segment_supports_depth(
            STOCK_OPTION_SEGMENT
        ));
    }
}

#[cfg(test)]
mod apply_tests {
    use super::*;
    use crate::depth200_atm::SwitchReason;

    fn instrument(id: u64, segment: ExchangeSegment) -> SubscribeInstrument {
        SubscribeInstrument {
            security_id: id,
            segment,
        }
    }

    fn swap(socket_index: usize, old: u64, new: u64) -> PlannedSwap {
        PlannedSwap {
            socket_index,
            old: instrument(old, ExchangeSegment::NseFno),
            new: instrument(new, ExchangeSegment::NseFno),
            reason: SwitchReason::SpotMoved,
        }
    }

    fn socket(
        capacity: usize,
        held: u64,
    ) -> (
        RebalanceSocket,
        tokio::sync::mpsc::Receiver<LiveSubscriptionCommand>,
    ) {
        let (tx, rx) = tokio::sync::mpsc::channel(capacity);
        (
            RebalanceSocket {
                connection_index: 0,
                tx,
                held: Some(instrument(held, ExchangeSegment::NseFno)),
                pending: None,
            },
            rx,
        )
    }

    #[test]
    fn a_swap_reaches_its_own_socket_and_no_other() {
        let (s0, mut r0) = socket(4, 1_000);
        let (s1, mut r1) = socket(4, 2_000);
        let mut sockets = vec![s0, s1];
        let decision = RebalanceDecision {
            atm_swaps: vec![swap(1, 2_000, 2_001)],
        };
        assert_eq!(apply_decision(&mut sockets, &decision), 1);
        assert!(r0.try_recv().is_err(), "socket 0 must be untouched");
        match r1.try_recv().expect("socket 1 receives") {
            LiveSubscriptionCommand::Swap { old, new, .. } => {
                assert_eq!(old.security_id, 2_000);
                assert_eq!(new.security_id, 2_001);
            }
            other => panic!("expected an in-place swap, got {other:?}"),
        }
    }

    /// The ranked depth-200 change of contract (2026-10-01): what reaches the
    /// connection is an in-place `Swap` (unsubscribe then subscribe on the
    /// live socket), never a close-and-redial, and the 805 breaker is still
    /// read before anything is sent.
    #[test]
    fn ranked_rotation_sends_an_in_place_swap_not_a_redial() {
        let (s0, mut r0) = socket(4, 1_000);
        let mut sockets = vec![s0];
        let decision = RebalanceDecision {
            atm_swaps: vec![swap(0, 1_000, 1_001)],
        };
        if tickvault_core::websocket::pool_supervisor::rotation_halted() {
            // The latch is process-global; another test may have tripped it.
            // The source half below still pins the order.
            assert_eq!(apply_decision(&mut sockets, &decision), 0);
        } else {
            assert_eq!(apply_decision(&mut sockets, &decision), 1);
            match r0.try_recv().expect("one command") {
                LiveSubscriptionCommand::Swap { old, new, ack } => {
                    assert_eq!(old.security_id, 1_000);
                    assert_eq!(new.security_id, 1_001);
                    assert!(ack.is_some(), "the steering loop reconciles on the ack");
                }
                other => panic!("expected an in-place swap, got {other:?}"),
            }
        }
        let src = include_str!("depth_rebalance.rs");
        let prod = src.split("#[cfg(test)]").next().expect("production half");
        let body = prod
            .split("fn send_swap(")
            .nth(1)
            .expect("send_swap exists");
        let halted = body
            .find("rotation_halted()")
            .expect("reads the 805 breaker");
        let command = body
            .find("LiveSubscriptionCommand::Swap {")
            .expect("send_swap builds an in-place swap");
        assert!(
            halted < command,
            "the breaker is read before the command is built"
        );
    }

    #[test]
    fn a_successful_send_advances_what_the_socket_is_believed_to_hold() {
        let (s0, _r0) = socket(4, 1_000);
        let mut sockets = vec![s0];
        let decision = RebalanceDecision {
            atm_swaps: vec![swap(0, 1_000, 1_001)],
        };
        apply_decision(&mut sockets, &decision);
        assert_eq!(
            sockets[0].held,
            Some(instrument(1_001, ExchangeSegment::NseFno))
        );
    }

    #[test]
    fn a_dropped_send_does_not_advance_the_believed_hold() {
        // The failure this prevents is permanent, not transient: if `held`
        // moved on a dropped message, every future swap would name an old
        // instrument the connection never received, the guard would refuse
        // each one fail-closed, and the socket would never move again.
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        drop(rx);
        let mut sockets = vec![RebalanceSocket {
            connection_index: 0,
            tx,
            held: Some(instrument(1_000, ExchangeSegment::NseFno)),
            pending: None,
        }];
        let decision = RebalanceDecision {
            atm_swaps: vec![swap(0, 1_000, 1_001)],
        };
        assert_eq!(apply_decision(&mut sockets, &decision), 0);
        assert_eq!(
            sockets[0].held,
            Some(instrument(1_000, ExchangeSegment::NseFno)),
            "a swap that never reached the wire must not move the believed hold"
        );
    }

    /// Pulls the ack sender out of the one command a socket received, so a
    /// test can play the connection task's part.
    fn take_ack(
        rx: &mut tokio::sync::mpsc::Receiver<LiveSubscriptionCommand>,
    ) -> tokio::sync::oneshot::Sender<SwapOutcome> {
        match rx.try_recv().expect("one command") {
            LiveSubscriptionCommand::Swap { ack: Some(ack), .. } => ack,
            other => panic!("expected an in-place swap carrying an ack, got {other:?}"),
        }
    }

    /// A socket whose ack has not come back yet takes NO second swap.
    ///
    /// Without the gate the second `send_swap` overwrote `socket.pending`,
    /// dropping the first oneshot receiver. The connection side treats a dead
    /// receiver as a no-op, so the first verdict vanished with nothing
    /// counted — and `pending.old` became the INTERMEDIATE instrument, so a
    /// later refusal reverted `held` to a contract the socket never carried.
    /// The guard and the published view would then both name a strike the
    /// wire is not carrying for the rest of the session, while the swap
    /// counter read success.
    ///
    /// Reachable on any minute where the connection has not answered yet:
    /// `reconcile_pending_swaps` deliberately KEEPS such a pending, and the
    /// planner plans from the optimistically advanced `held`.
    #[test]
    fn a_socket_with_an_unreconciled_ack_takes_no_second_swap() {
        let (s0, mut r0) = socket(4, 1_000);
        let mut sockets = vec![s0];

        let first = RebalanceDecision {
            atm_swaps: vec![swap(0, 1_000, 1_001)],
        };
        assert_eq!(apply_decision(&mut sockets, &first), 1);
        assert!(
            sockets[0].pending.is_some(),
            "the first swap awaits its ack"
        );

        // The connection has not answered. Next minute plans another swap for
        // the same socket, from the optimistically advanced hold.
        let second = RebalanceDecision {
            atm_swaps: vec![swap(0, 1_001, 1_002)],
        };
        assert_eq!(
            apply_decision(&mut sockets, &second),
            0,
            "an unreconciled socket must refuse the second swap rather than \
             overwrite the ack it is still waiting on"
        );
        assert_eq!(
            sockets[0].held,
            Some(instrument(1_001, ExchangeSegment::NseFno)),
            "the refused second swap must not move the believed hold again"
        );

        // The first verdict is still recoverable — which is the whole point.
        take_ack(&mut r0)
            .send(SwapOutcome::Held)
            .expect("the first receiver must still be alive");
        assert_eq!(reconcile_pending_swaps(&mut sockets), 0);
        assert!(sockets[0].pending.is_none());
        assert_eq!(
            sockets[0].held,
            Some(instrument(1_001, ExchangeSegment::NseFno)),
            "the socket really carries what the first swap put there"
        );
    }

    #[test]
    fn a_held_ack_keeps_the_advanced_believed_hold() {
        let (s0, mut r0) = socket(4, 1_000);
        let mut sockets = vec![s0];
        let decision = RebalanceDecision {
            atm_swaps: vec![swap(0, 1_000, 1_001)],
        };
        assert_eq!(apply_decision(&mut sockets, &decision), 1);
        assert!(
            sockets[0].pending.is_some(),
            "a sent swap is pending its ack"
        );
        // Not yet answered: nothing moves, still pending.
        assert_eq!(reconcile_pending_swaps(&mut sockets), 0);
        assert!(sockets[0].pending.is_some());
        take_ack(&mut r0)
            .send(SwapOutcome::Held)
            .expect("receiver alive");
        assert_eq!(reconcile_pending_swaps(&mut sockets), 0);
        assert!(sockets[0].pending.is_none(), "answered acks are cleared");
        assert_eq!(
            sockets[0].held,
            Some(instrument(1_001, ExchangeSegment::NseFno))
        );
    }

    #[test]
    fn a_refused_ack_reverts_the_believed_hold_so_the_swap_is_retried() {
        // The defect (audit finding 8): `held` advanced when the command was
        // QUEUED, so a swap the guard then refused left the caller believing
        // the socket carried a strike it never received — and every later
        // swap was planned from that belief.
        let (s0, mut r0) = socket(4, 1_000);
        let mut sockets = vec![s0];
        let decision = RebalanceDecision {
            atm_swaps: vec![swap(0, 1_000, 1_001)],
        };
        apply_decision(&mut sockets, &decision);
        take_ack(&mut r0)
            .send(SwapOutcome::NotHeld {
                reason: SwapOutcome::REASON_REFUSED,
            })
            .expect("receiver alive");
        assert_eq!(reconcile_pending_swaps(&mut sockets), 1);
        assert_eq!(
            sockets[0].held,
            Some(instrument(1_000, ExchangeSegment::NseFno)),
            "a refused swap must un-mark so next minute plans it again"
        );
        assert!(sockets[0].pending.is_none());
    }

    #[test]
    fn a_dropped_ack_sender_reverts_the_believed_hold() {
        // The connection task ended with the command still queued: the guard
        // never saw it, so the belief must fall back to what the wire had.
        let (s0, r0) = socket(4, 1_000);
        let mut sockets = vec![s0];
        let decision = RebalanceDecision {
            atm_swaps: vec![swap(0, 1_000, 1_001)],
        };
        apply_decision(&mut sockets, &decision);
        drop(r0);
        assert_eq!(reconcile_pending_swaps(&mut sockets), 1);
        assert_eq!(
            sockets[0].held,
            Some(instrument(1_000, ExchangeSegment::NseFno))
        );
    }

    #[test]
    fn an_emptied_or_wire_failed_ack_keeps_the_hold_the_guard_already_names() {
        // The guard was replaced in place before the wire moved, and a redial
        // replays it: reverting here would plan `old -> new` against a guard
        // that no longer holds `old`, which is refused every minute forever.
        for reason in [SwapOutcome::REASON_EMPTIED, SwapOutcome::REASON_WIRE_FAILED] {
            let (s0, mut r0) = socket(4, 1_000);
            let mut sockets = vec![s0];
            let decision = RebalanceDecision {
                atm_swaps: vec![swap(0, 1_000, 1_001)],
            };
            apply_decision(&mut sockets, &decision);
            take_ack(&mut r0)
                .send(SwapOutcome::NotHeld { reason })
                .expect("receiver alive");
            assert_eq!(reconcile_pending_swaps(&mut sockets), 0);
            assert_eq!(
                sockets[0].held,
                Some(instrument(1_001, ExchangeSegment::NseFno)),
                "reason {reason}: held must keep mirroring the guard"
            );
            assert!(sockets[0].pending.is_none());
        }
    }

    #[test]
    fn a_full_channel_drops_this_minute_rather_than_blocking() {
        // Awaiting here would apply backpressure to the frame drain, and a
        // stalled drain is tick loss at Dhan's side with no sequence number to
        // detect it. Dropping costs one stale minute.
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        tx.try_send(LiveSubscriptionCommand::Extend {
            more: vec![],
            ack: None,
        })
        .expect("fills the channel");
        let mut sockets = vec![RebalanceSocket {
            connection_index: 0,
            tx,
            held: Some(instrument(1_000, ExchangeSegment::NseFno)),
            pending: None,
        }];
        let decision = RebalanceDecision {
            atm_swaps: vec![swap(0, 1_000, 1_001)],
        };
        assert_eq!(apply_decision(&mut sockets, &decision), 0);
        assert_eq!(
            sockets[0].held,
            Some(instrument(1_000, ExchangeSegment::NseFno))
        );
    }

    #[test]
    fn a_swap_for_a_socket_that_does_not_exist_is_counted_not_panicked() {
        // A planned swap whose socket index is past the dialed pool (a slot
        // the attach never filled) must be refused and counted, not panic.
        let (s0, _r0) = socket(4, 1_000);
        let mut sockets = vec![s0];
        let decision = RebalanceDecision {
            atm_swaps: vec![swap(4, 9_000, 9_001)],
        };
        assert_eq!(apply_decision(&mut sockets, &decision), 0);
    }

    #[test]
    fn a_quiet_minute_sends_nothing() {
        let (s0, mut r0) = socket(4, 1_000);
        let mut sockets = vec![s0];
        let decision = RebalanceDecision::default();
        assert!(decision.is_quiet());
        assert_eq!(apply_decision(&mut sockets, &decision), 0);
        assert!(r0.try_recv().is_err());
    }

    #[test]
    fn every_socket_in_a_multi_swap_minute_gets_exactly_its_own() {
        let (s0, mut r0) = socket(4, 1_000);
        let (s1, mut r1) = socket(4, 2_000);
        let (s2, mut r2) = socket(4, 3_000);
        let (s3, mut r3) = socket(4, 4_000);
        let mut sockets = vec![s0, s1, s2, s3];
        let decision = RebalanceDecision {
            atm_swaps: vec![
                swap(0, 1_000, 1_001),
                swap(1, 2_000, 2_001),
                swap(2, 3_000, 3_001),
                swap(3, 4_000, 4_001),
            ],
        };
        assert_eq!(apply_decision(&mut sockets, &decision), 4);
        for (rx, expected) in [
            (&mut r0, 1_001_u64),
            (&mut r1, 2_001),
            (&mut r2, 3_001),
            (&mut r3, 4_001),
        ] {
            match rx.try_recv().expect("one command") {
                LiveSubscriptionCommand::Swap { new, .. } => {
                    assert_eq!(new.security_id, expected);
                }
                other => panic!("expected an in-place swap, got {other:?}"),
            }
            assert!(rx.try_recv().is_err(), "exactly one command per socket");
        }
    }

    #[test]
    fn the_offset_clears_the_boundary_the_writer_needs() {
        // A query fired at :00 reads the minute before last, because the
        // candle seals AT the boundary and the writer has not flushed yet.
        // The whole loop would then run a minute behind the market all
        // session, looking exactly like normal operation.
        assert!(REBALANCE_OFFSET_SECS > 0);
        assert!(REBALANCE_OFFSET_SECS < 60);
    }

    #[test]
    fn every_refusal_reason_is_a_registered_label() {
        // Scans the SOURCE for every `"reason" =>` literal emitted against
        // `REBALANCE_SWAPS_REFUSED` and holds it against the registry, in both
        // directions.
        //
        // Until 2026-09-09 this named three by hand — `no_socket`,
        // `channel_full`, `channel_closed` — while `not_held` and the newer
        // `ack_pending` were live emit sites. A label the pre-register loop
        // never seeds publishes NOTHING on its first refusal, because the
        // CloudWatch agent drops the first sample of a label set it has never
        // seen, and the first refusal is the one worth reading. A hand-written
        // subset under an "every" name is how that stayed invisible.
        let src = include_str!("depth_rebalance.rs");
        let mut found: Vec<&str> = Vec::new();
        for tail in src
            .split("REBALANCE_SWAPS_REFUSED, \"reason\" => \"")
            .skip(1)
        {
            let Some(label) = tail.split('"').next() else {
                continue;
            };
            if !found.contains(&label) {
                found.push(label);
            }
        }
        // Anti-vacuity: a scan that matched nothing would pass every
        // assertion below and prove nothing at all.
        assert!(
            found.len() >= 4,
            "expected at least 4 emitted reason labels, found {found:?}"
        );
        for label in &found {
            assert!(
                REBALANCE_REFUSAL_REASONS.contains(label),
                "`{label}` is emitted but never pre-registered — its first \
                 refusal would publish nothing"
            );
        }
        for reason in REBALANCE_REFUSAL_REASONS {
            assert!(
                found.contains(&reason),
                "`{reason}` is pre-registered but no longer emitted — a stale \
                 label is a series that can never move"
            );
        }
        pre_register_rebalance_counters();
    }
}

#[cfg(test)]
mod schedule_tests {
    use super::*;

    #[test]
    fn before_the_slot_it_waits_only_the_remaining_seconds() {
        assert_eq!(secs_until_next_rebalance(0), REBALANCE_OFFSET_SECS);
        assert_eq!(secs_until_next_rebalance(1), REBALANCE_OFFSET_SECS - 1);
        assert_eq!(secs_until_next_rebalance(REBALANCE_OFFSET_SECS - 1), 1);
    }

    #[test]
    fn at_the_slot_it_waits_a_whole_minute_rather_than_spinning() {
        // A zero sleep at the exact offset second would fire a query every
        // loop iteration until the second rolled over — a busy loop that
        // surfaces as inexplicable database load, not as an error.
        assert_eq!(secs_until_next_rebalance(REBALANCE_OFFSET_SECS), 60);
    }

    #[test]
    fn it_never_sleeps_for_zero_at_any_second_of_the_minute() {
        for second in 0..60 {
            let wait = secs_until_next_rebalance(second);
            assert!(wait > 0, "second {second} would spin");
            assert!(wait <= 60, "second {second} would skip a minute: {wait}");
        }
    }

    #[test]
    fn every_second_lands_on_the_offset() {
        // The property that actually matters: whatever second we start at,
        // waking up puts us at the offset past a minute boundary — never at
        // :00, where the candle has sealed but the writer has not flushed.
        for second in 0..60 {
            let landed = (second + secs_until_next_rebalance(second)) % 60;
            assert_eq!(landed, REBALANCE_OFFSET_SECS, "from second {second}");
        }
    }

    #[test]
    fn late_in_the_minute_it_waits_into_the_next_one() {
        assert_eq!(secs_until_next_rebalance(59), 1 + REBALANCE_OFFSET_SECS);
        assert_eq!(secs_until_next_rebalance(30), 30 + REBALANCE_OFFSET_SECS);
    }

    #[test]
    fn the_movers_timeout_cannot_outlive_its_own_minute() {
        // A query that outlived its minute would return a ranking for a minute
        // that has already passed, and the socket would chase the market one
        // step behind all session — which looks exactly like working.
        assert!(MOVERS_QUERY_TIMEOUT_SECS < 60);
        assert!(MOVERS_QUERY_TIMEOUT_SECS > 0);
    }
}

#[cfg(test)]
mod fifth_socket_tests {
    use crate::depth200_atm::DEPTH_200_TOP_MOVER_SOCKET;

    #[test]
    fn the_fifth_socket_index_is_the_last_of_the_authorized_connections() {
        // The index the planner names and the connection the dial creates must
        // be the same socket. `plan_pool` assigns instruments to connections
        // in order, so five depth-200 instruments become indices 0..4 — and 4
        // is where the top mover belongs. Off by one here and the top mover
        // would land on BANKNIFTY's put socket, which is a valid subscription
        // to entirely the wrong contract.
        assert_eq!(
            DEPTH_200_TOP_MOVER_SOCKET,
            crate::dhan_depth_universe::DEPTH_200_TOTAL_SOCKETS - 1
        );
    }

    #[test]
    fn the_pair_budget_stays_even_so_no_lone_leg_can_strand() {
        // The reason the two budgets are separate constants. An odd PAIR
        // budget lets the selector reach for a third underlying and stop
        // half-way, filling the fifth socket with a lone leg — the exact shape
        // the 2026-08-26 retirement removed.
        assert_eq!(crate::dhan_depth_universe::DEPTH_200_MAX_SOCKETS % 2, 0);
        assert!(
            crate::dhan_depth_universe::DEPTH_200_MAX_SOCKETS
                < crate::dhan_depth_universe::DEPTH_200_TOTAL_SOCKETS
        );
    }

    #[test]
    fn the_four_pair_sockets_and_the_fifth_together_are_the_whole_budget() {
        assert_eq!(
            crate::dhan_depth_universe::DEPTH_200_MAX_SOCKETS + 1,
            crate::dhan_depth_universe::DEPTH_200_TOTAL_SOCKETS
        );
    }

    /// 2026-09-23 (websocket-connection-scope-lock.md, "DEPTH-200 IS STOCK
    /// OPTIONS AT EVERY STAGE"). This test replaced
    /// `the_attach_dials_the_fifth_socket_from_the_same_rule_that_steers_it`,
    /// which pinned the boot dial to `top_mover_pick` for ONE socket beside
    /// four NIFTY/BANKNIFTY index sockets — the shape the operator banned. The
    /// boot dial now fills ALL depth-200 sockets from `stock_option_boot_set`,
    /// and must never again take its depth-200 set from the index selector.
    #[test]
    fn the_attach_dials_depth200_from_the_stock_only_boot_set() {
        let source = include_str!("dhan_feed_stack.rs");
        let production = source
            .split_once("\n#[cfg(test)]")
            .map_or(source, |(before, _)| before);
        assert!(
            production.contains("crate::depth_rebalance::stock_option_boot_set("),
            "the depth-200 boot dial must come from stock_option_boot_set"
        );
        assert!(
            !production.contains("crate::depth_rebalance::top_mover_pick("),
            "the boot dial must not reintroduce the one-socket top-mover beside index pairs"
        );
    }

    /// The production body of `run_depth_rebalance` and nothing after it.
    ///
    /// Bounded at the function's own closing brace (the first column-0 closing brace
    /// after its signature, which rustfmt guarantees). The earlier form of the
    /// guard below sliced from the signature to the END of the production
    /// half, so it also scanned `load_attach_inputs` further down — which
    /// legitimately calls the candidate load and the movers query once per
    /// attach — and could not have pinned their absence from the loop.
    fn rebalance_loop_body() -> &'static str {
        let source = include_str!("depth_rebalance.rs");
        let production = source
            .split_once("\n#[cfg(test)]")
            .map_or(source, |(before, _)| before);
        let loop_start = production
            .find("pub async fn run_depth_rebalance")
            .expect("the rebalance loop exists");
        let rest = &production[loop_start..];
        let end = rest
            .find("\n\u{7d}\n")
            .expect("the rebalance loop has a closing brace");
        let body = &rest[..end];
        // Non-vacuity: the slice really is the loop, not a stub before it.
        assert!(
            body.contains("plan_ranked_minute(") && body.contains("apply_decision("),
            "the bounded slice must contain the loop's own steering calls"
        );
        body
    }

    /// 2026-09-23. Replaced
    /// `the_loop_seeds_its_tracker_from_the_socket_rather_than_a_parameter`:
    /// the loop no longer runs the index at-the-money engine at all, so there
    /// is no tracker to seed. Before the first ranking the pool HOLDS; it is
    /// never handed to the index at-the-money engine (the retired
    /// `plan_minute`, deleted 2026-10-02), whose four index sockets would put
    /// NIFTY/BANKNIFTY options back on depth-200.
    #[test]
    fn test_run_depth_rebalance_holds_depth200_until_the_first_ranking_and_never_runs_the_index_engine()
     {
        let loop_body = rebalance_loop_body();
        assert!(
            !loop_body.contains("plan_minute("),
            "the rebalance loop must not call the index at-the-money engine"
        );
        assert!(
            !loop_body.contains("Depth200AtmTracker::new("),
            "the rebalance loop must not build an index at-the-money tracker"
        );
        assert!(
            !loop_body.contains("plan_swaps("),
            "the rebalance loop must not plan index at-the-money swaps"
        );
        assert!(
            loop_body.contains("\"hold_until_first_ranking\""),
            "before the first ranking depth-200 must hold, under its own engine label"
        );
    }

    /// 2026-10-02. Each minute used to load the ~22,000-row candidate set
    /// (a spot snapshot plus a QuestDB backstop query) and run the movers
    /// query (plus a tick fallback query before about 09:16), and both
    /// results reached only the `candidates` / `movers` counts of one log
    /// line. Nothing the loop decides reads them: the swaps come from the
    /// drain's volume ranking. This pins their absence, so the waste and the
    /// heartbeat delay behind those queries cannot come back unnoticed. The
    /// attach still calls both once (`load_attach_inputs`), outside this body.
    #[test]
    fn the_steering_loop_runs_no_per_minute_candidate_or_movers_load() {
        let loop_body = rebalance_loop_body();
        for forbidden in [
            "load_depth_candidates(",
            "fetch_movers(",
            "load_attach_inputs(",
            "snapshot_prices(",
            "fetch_spot_prices_backstop(",
            "depth_candidates_from_master(",
        ] {
            assert!(
                !loop_body.contains(forbidden),
                "the per-minute steering loop must not call `{forbidden}`: its result \
                 feeds no steering decision, and a database call here delays the \
                 heartbeat stamp by up to its timeout"
            );
        }
        // The attach keeps its one-shot load: the guard above must not be
        // satisfied by deleting the function the attach depends on.
        let source = include_str!("depth_rebalance.rs");
        let production = source
            .split_once("\n#[cfg(test)]")
            .map_or(source, |(before, _)| before);
        let attach = production
            .find(concat!("pub async fn ", "load_attach_inputs"))
            .expect("the attach loader exists");
        let attach_body = &production[attach..];
        assert!(
            attach_body.contains("load_depth_candidates(") && attach_body.contains("fetch_movers("),
            "the attach still loads the candidates and the movers once"
        );
    }

    /// Audit row 29 (2026-09-08): an all-falling day leaves the gainer board
    /// empty and, before this latch, nothing said so. The latch must sit AFTER
    /// the 09:20 no-ranking latch (a board cannot be empty before it exists),
    /// INSIDE the capture window, and must read the depth-20 list — the pool
    /// whose published set is the gainer-eligible top set itself.
    #[test]
    fn the_empty_gainer_board_is_reported_once_after_ten_and_never_before_the_ranking_exists() {
        assert!(
            crate::depth_rebalance::RANKING_PUBLISH_DEADLINE_SECS_OF_DAY_IST
                < crate::depth_rebalance::GAINER_BOARD_EMPTY_DEADLINE_SECS_OF_DAY_IST,
            "an empty board can only be judged after a ranking is expected to exist"
        );
        assert!(
            crate::depth_rebalance::GAINER_BOARD_EMPTY_DEADLINE_SECS_OF_DAY_IST
                < tickvault_common::constants::TOP_VOLUME_CAPTURE_END_SECS_OF_DAY_IST,
            "the latch must be reachable inside the capture window"
        );
        assert_eq!(
            crate::depth_rebalance::GAINER_BOARD_EMPTY_DEADLINE_SECS_OF_DAY_IST,
            10 * 3600,
            "10:00 IST — late enough that the previous-close store has filled"
        );
        let source = include_str!("depth_rebalance.rs");
        let production = source
            .split_once("\n#[cfg(test)]")
            .map_or(source, |(before, _)| before);
        let no_ranking = production
            .find("source = \"no_ranking_by_0920\"")
            .expect("the 09:20 latch exists");
        let empty_board = production
            .find("source = \"gainer_board_empty_by_1000\"")
            .expect("the empty-board latch exists in the production half");
        assert!(
            empty_board > no_ranking,
            "the empty-board latch follows the no-ranking latch"
        );
        let region = &production[no_ranking..empty_board];
        assert!(
            region.contains("global_depth20_candidates()")
                && region.contains("is_some_and(|list| list.is_empty())"),
            "the verdict reads the PUBLISHED depth-20 list and requires it to exist and be empty"
        );
        assert!(
            region.contains("gainer_board_empty_reported = true"),
            "the latch is once per session"
        );
    }

    /// The seed for tomorrow's dial is written at the capture-window close,
    /// from HOLDINGS, and only when a ranking was published this session.
    #[test]
    fn the_loop_writes_tomorrows_seed_at_the_capture_window_close() {
        let source = include_str!("depth_rebalance.rs");
        let production = source
            .split_once("\n#[cfg(test)]")
            .map_or(source, |(before, _)| before);
        let gate = production
            .find("TOP_VOLUME_CAPTURE_END_SECS_OF_DAY_IST {")
            .expect("the post-close gate exists");
        let write = production
            .find("write_tomorrows_seed(&date_ist, &sockets, &depth20)")
            .expect("the seed write call exists");
        assert!(
            write > gate,
            "the seed is written inside the post-close gate"
        );
        let region = &production[gate..write];
        assert!(
            region.contains("global_depth200_candidates()"),
            "the write is gated on a ranking having been published"
        );
        // ...OR on the pools having been dialed from a seed this boot: a
        // process restarted after 15:40 has no ranking of its own, and
        // without this arm a post-close restart left yesterday's file in
        // place (2026-09-08 hostile sweep, finding #12).
        assert!(
            region.contains("boot_seeded(crate::depth_seed::SeedPool::Depth200)")
                && region.contains("boot_seeded(crate::depth_seed::SeedPool::Depth20)"),
            "a seeded boot must also write tomorrow's seed"
        );
        // Only depth-200 has a pre-ranking arm that HOLDS a seeded pool.
        // Depth-20 is a static day set since 2026-09-24 and is never steered,
        // so it has no pre-ranking arm at all.
        assert_eq!(
            production.matches("seed_until_first_ranking").count(),
            1,
            "depth-200 holds a seeded pool until the first ranking; depth-20 is static"
        );
    }
}

#[cfg(test)]
mod current_expiry_tests {
    use super::*;

    const THIS_WEEK: i64 = 1_900_000_000_000_000;
    const NEXT_WEEK: i64 = 1_900_604_800_000_000;
    const NEXT_MONTH: i64 = 1_902_592_000_000_000;

    fn at(
        underlying: &str,
        expiry: i64,
        strike: f64,
        leg: &str,
        id: i64,
        index: bool,
    ) -> DepthCandidate {
        DepthCandidate {
            underlying: underlying.to_owned(),
            contract_security_id: id,
            expiry_micros: expiry,
            strike,
            spot: 24_500.0,
            leg: leg.to_owned(),
            is_index_option: index,
        }
    }

    /// The collision the operator caught, reproduced exactly.
    ///
    /// Both expiries list a 24500 strike. Keyed on (underlying, strike) alone
    /// they share one map slot, and the row that happens to arrive last wins.
    #[test]
    fn a_far_expiry_never_wins_a_strike_from_the_near_one() {
        let c = vec![
            at("NIFTY", THIS_WEEK, 24_500.0, "CE", 101, true),
            at("NIFTY", THIS_WEEK, 24_500.0, "PE", 102, true),
            // Same strike, next week. Listed AFTER, so without the filter it
            // overwrites — and nothing downstream could tell.
            at("NIFTY", NEXT_WEEK, 24_500.0, "CE", 901, true),
            at("NIFTY", NEXT_WEEK, 24_500.0, "PE", 902, true),
        ];
        let got = chain_minutes_from_candidates(&c);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].pairs.len(), 1);
        assert_eq!(
            got[0].pairs[0].ce_security_id, 101,
            "the near expiry's contract must win"
        );
        assert_eq!(got[0].pairs[0].pe_security_id, 102);
    }

    #[test]
    fn the_at_the_money_pair_comes_from_the_near_expiry_too() {
        let c = vec![
            at("RELIANCE", THIS_WEEK, 24_500.0, "CE", 101, false),
            at("RELIANCE", THIS_WEEK, 24_500.0, "PE", 102, false),
            at("RELIANCE", NEXT_MONTH, 24_500.0, "CE", 901, false),
            at("RELIANCE", NEXT_MONTH, 24_500.0, "PE", 902, false),
        ];
        let got = atm_pair_for(&c, "RELIANCE").expect("a pair");
        assert_eq!(got.ce_security_id, 101);
        assert_eq!(got.pe_security_id, 102);
    }

    #[test]
    fn a_far_expiry_strike_nearer_to_spot_still_loses() {
        // The nastiest shape: the far expiry lists a strike CLOSER to spot.
        // A filter applied after the at-the-money search would pick it.
        let c = vec![
            at("NIFTY", THIS_WEEK, 24_400.0, "CE", 101, true),
            at("NIFTY", THIS_WEEK, 24_400.0, "PE", 102, true),
            at("NIFTY", NEXT_WEEK, 24_500.0, "CE", 901, true),
            at("NIFTY", NEXT_WEEK, 24_500.0, "PE", 902, true),
        ];
        let got = atm_pair_for(&c, "NIFTY").expect("a pair");
        assert_eq!(
            got.ce_security_id, 101,
            "spot is 24500 and the far expiry has the exact strike — it must \
             STILL lose, because expiry is filtered before the search, not after"
        );
    }

    #[test]
    fn nifty_takes_its_weekly_while_banknifty_takes_its_monthly() {
        // ONE rule, both answers. NIFTY lists weeklies so its nearest is this
        // week's; BANKNIFTY lists monthlies only so its nearest is this
        // month's. Neither needs the code to know which is which.
        let c = vec![
            at("NIFTY", THIS_WEEK, 24_500.0, "CE", 101, true),
            at("NIFTY", THIS_WEEK, 24_500.0, "PE", 102, true),
            at("NIFTY", NEXT_WEEK, 24_500.0, "CE", 111, true),
            at("NIFTY", NEXT_WEEK, 24_500.0, "PE", 112, true),
            at("NIFTY", NEXT_MONTH, 24_500.0, "CE", 121, true),
            at("NIFTY", NEXT_MONTH, 24_500.0, "PE", 122, true),
            at("BANKNIFTY", THIS_WEEK, 24_500.0, "CE", 201, true),
            at("BANKNIFTY", THIS_WEEK, 24_500.0, "PE", 202, true),
            at("BANKNIFTY", NEXT_MONTH, 24_500.0, "CE", 211, true),
            at("BANKNIFTY", NEXT_MONTH, 24_500.0, "PE", 212, true),
        ];
        let got = chain_minutes_from_candidates(&c);
        let nifty = got.iter().find(|m| m.underlying == "NIFTY").expect("nifty");
        let bank = got
            .iter()
            .find(|m| m.underlying == "BANKNIFTY")
            .expect("banknifty");
        assert_eq!(nifty.pairs[0].ce_security_id, 101);
        assert_eq!(bank.pairs[0].ce_security_id, 201);
    }

    #[test]
    fn each_underlying_gets_its_own_nearest_not_the_slices() {
        // BANKNIFTY's nearest is later than NIFTY's. A single slice-wide
        // minimum would drop BANKNIFTY entirely.
        let c = vec![
            at("NIFTY", THIS_WEEK, 24_500.0, "CE", 101, true),
            at("NIFTY", THIS_WEEK, 24_500.0, "PE", 102, true),
            at("BANKNIFTY", NEXT_MONTH, 54_000.0, "CE", 201, true),
            at("BANKNIFTY", NEXT_MONTH, 54_000.0, "PE", 202, true),
        ];
        let got = chain_minutes_from_candidates(&c);
        assert_eq!(got.len(), 2, "both underlyings must survive: {got:?}");
    }

    #[test]
    fn the_whole_near_expiry_ladder_survives_not_just_one_strike() {
        let mut c = Vec::new();
        for k in 0..5_i64 {
            #[expect(clippy::cast_precision_loss, reason = "k is tiny")]
            let strike = 24_400.0 + (k as f64) * 50.0;
            c.push(at("NIFTY", THIS_WEEK, strike, "CE", 100 + k * 2, true));
            c.push(at("NIFTY", THIS_WEEK, strike, "PE", 101 + k * 2, true));
            c.push(at("NIFTY", NEXT_WEEK, strike, "CE", 900 + k * 2, true));
            c.push(at("NIFTY", NEXT_WEEK, strike, "PE", 901 + k * 2, true));
        }
        let got = chain_minutes_from_candidates(&c);
        assert_eq!(got[0].pairs.len(), 5, "every near-expiry strike survives");
        for pair in &got[0].pairs {
            assert!(
                pair.ce_security_id < 900,
                "a far-expiry id leaked into the ladder: {pair:?}"
            );
        }
    }

    #[test]
    fn rows_with_no_expiry_at_all_are_not_refused_on_that_basis() {
        // Nothing to compare against. The id and strike guards still apply;
        // refusing here would drop a whole underlying over a missing field.
        let c = vec![
            at("NIFTY", 0, 24_500.0, "CE", 101, true),
            at("NIFTY", 0, 24_500.0, "PE", 102, true),
        ];
        let got = chain_minutes_from_candidates(&c);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].pairs[0].ce_security_id, 101);
    }

    #[test]
    fn the_nearest_expiry_lookup_ignores_other_underlyings() {
        let c = vec![
            at("NIFTY", NEXT_MONTH, 24_500.0, "CE", 101, true),
            at("BANKNIFTY", THIS_WEEK, 54_000.0, "CE", 201, true),
        ];
        assert_eq!(nearest_expiry_for(&c, "NIFTY"), Some(NEXT_MONTH));
        assert_eq!(nearest_expiry_for(&c, "BANKNIFTY"), Some(THIS_WEEK));
        assert_eq!(nearest_expiry_for(&c, "MISSING"), None);
    }
}

#[cfg(test)]
mod preopen_readiness_tests {
    use super::*;

    const TODAY: i64 = 1_700_000_000_000_000;

    #[test]
    fn the_preopen_ranking_reads_ticks_not_candles() {
        // The whole point: candles_1m cannot have a row before ~09:16.
        let sql = build_preopen_movers_query(TODAY);
        assert!(sql.contains("FROM ticks"), "{sql}");
        assert!(
            !sql.contains("candles_1m"),
            "the fallback reads the very table it exists to avoid: {sql}"
        );
    }

    #[test]
    fn a_zero_previous_close_can_never_reach_the_ranking() {
        // A Ticker-mode packet carries close = 0.0 by documented design.
        // Dividing by it ranks the WORST-populated instruments at the top.
        let sql = build_preopen_movers_query(TODAY);
        assert!(sql.contains("close > 0"), "{sql}");
        assert!(sql.contains("ltp > 0"), "{sql}");
    }

    #[test]
    fn the_preopen_ranking_computes_the_same_quantity_as_the_candle_column() {
        // Not a substitute metric — the same arithmetic, one layer lower.
        let sql = build_preopen_movers_query(TODAY);
        assert!(
            sql.contains("((t.ltp - t.close) / t.close) * 100.0"),
            "{sql}"
        );
        assert!(
            sql.contains("AS close_pct_from_prev_day"),
            "the column must be named what the parser reads: {sql}"
        );
    }

    #[test]
    fn both_rankings_are_bounded_to_today_and_keyed_per_instrument() {
        // An unbounded LATEST ON walks every partition ever written.
        //
        // 2026-08-28: the two rankings now have DIFFERENT floors, and that
        // asymmetry is the point. The candle ranking floors at the 09:15
        // market open so pre-open auction bars cannot pre-empt the tick path;
        // the pre-open tick ranking floors at midnight because it must be
        // available from the 09:00 capture start. Both are still bounded to
        // today, which is what this test guards.
        let floors = [
            (build_movers_query(TODAY), "ts >= 1700033300000000"),
            (build_preopen_movers_query(TODAY), "ts >= 1700000000000000"),
        ];
        for (sql, floor) in floors {
            assert!(sql.contains(floor), "{sql}");
            assert!(
                !sql.contains("ts >= 1699"),
                "floor fell into yesterday: {sql}"
            );
            assert!(
                sql.contains("LATEST ON ts PARTITION BY security_id"),
                "{sql}"
            );
        }
    }

    #[test]
    fn both_rankings_agree_on_the_segment_and_the_feed() {
        // A ranking that changed segment between its two sources would rank
        // different instruments depending on the time of day.
        let a = build_movers_query(TODAY);
        let b = build_preopen_movers_query(TODAY);
        let seg = MOVER_UNDERLYING_SEGMENT.as_str();
        for sql in [&a, &b] {
            assert!(sql.contains(&format!("segment = '{seg}'")), "{sql}");
            assert!(sql.contains("feed = 'dhan'"), "{sql}");
        }
    }

    #[test]
    fn the_preopen_ranking_parses_with_the_same_parser() {
        // Shipping a second parser is how two readings of one thing drift.
        let body = r#"{"dataset":[[1234,"RELIANCE",2.5],[5678,"TCS",-1.25]]}"#;
        let rows = parse_movers_dataset(body).expect("parses");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].security_id, 1234);
        assert!((rows[0].pct_change - 2.5).abs() < f64::EPSILON);
    }
}

#[cfg(test)]
mod heartbeat_tests {
    use super::*;

    #[test]
    fn a_loop_that_never_evaluated_does_not_report_as_fresh() {
        // Zero would read as "evaluated this instant" — the exact false-OK
        // this gauge exists to prevent.
        let v = rebalance_age_value(0, 1_700_000_000);
        assert!(v > 60.0, "a never-run loop reported an age of {v}");
    }

    #[test]
    fn a_running_loop_reports_the_real_gap() {
        assert!((rebalance_age_value(1_700_000_000, 1_700_000_045) - 45.0).abs() < f64::EPSILON);
    }

    #[test]
    fn a_fresh_evaluation_reports_zero() {
        assert!(rebalance_age_value(1_700_000_000, 1_700_000_000).abs() < f64::EPSILON);
    }

    #[test]
    fn a_backwards_clock_never_makes_a_stalled_loop_look_alive() {
        // NTP steps backwards. Reporting a negative age would let a wedged
        // loop read as healthy, which is the one direction that matters.
        assert!(rebalance_age_value(1_700_000_100, 1_700_000_000) >= 0.0);
    }

    #[test]
    fn the_heartbeat_is_published_more_often_than_an_alarm_period() {
        assert!(
            REBALANCE_HEARTBEAT_SECS <= 30,
            "a heartbeat slower than the alarm period can land badly and \
             report a value nearly a full period old"
        );
    }
}

#[cfg(test)]
mod expiry_permutation_tests {
    use super::*;

    const NEAR: i64 = 1_900_000_000_000_000;
    const FAR: i64 = 1_902_592_000_000_000;

    fn c(underlying: &str, expiry: i64, strike: f64, leg: &str, id: i64) -> DepthCandidate {
        DepthCandidate {
            underlying: underlying.to_owned(),
            contract_security_id: id,
            expiry_micros: expiry,
            strike,
            spot: 24_500.0,
            leg: leg.to_owned(),
            is_index_option: true,
        }
    }

    /// The mixed case: some rows carry an expiry, some carry the missing
    /// sentinel. The rows that KNOW their expiry decide, and the ones that do
    /// not are refused rather than allowed to ride along.
    ///
    /// That is the right way round. A row with no expiry could belong to any
    /// month, so admitting it beside dated rows would put an unknown-month
    /// contract on a socket reserved for the current one — exactly what the
    /// filter exists to prevent. Refusing it costs one strike; admitting it
    /// costs the guarantee.
    #[test]
    fn a_row_with_no_expiry_loses_to_siblings_that_have_one() {
        let rows = vec![
            c("NIFTY", NEAR, 24_500.0, "CE", 101),
            c("NIFTY", NEAR, 24_500.0, "PE", 102),
            c("NIFTY", 0, 24_550.0, "CE", 901),
            c("NIFTY", 0, 24_550.0, "PE", 902),
        ];
        let got = chain_minutes_from_candidates(&rows);
        assert_eq!(
            got[0].pairs.len(),
            1,
            "the undated strike rode along: {got:?}"
        );
        assert_eq!(got[0].pairs[0].ce_security_id, 101);
    }

    /// A NEGATIVE expiry is the missing sentinel by another name — a parse
    /// that produced garbage, not a contract that expired before the epoch.
    #[test]
    fn a_negative_expiry_is_treated_as_missing_not_as_the_nearest() {
        let rows = vec![
            c("NIFTY", -5, 24_450.0, "CE", 901),
            c("NIFTY", -5, 24_450.0, "PE", 902),
            c("NIFTY", NEAR, 24_500.0, "CE", 101),
            c("NIFTY", NEAR, 24_500.0, "PE", 102),
        ];
        let got = chain_minutes_from_candidates(&rows);
        assert_eq!(got[0].pairs.len(), 1);
        assert_eq!(
            got[0].pairs[0].ce_security_id, 101,
            "a negative expiry ranked as 'nearest' and won: {got:?}"
        );
    }

    /// Three expiries, not two. The filter takes the nearest, not merely
    /// "not the farthest".
    #[test]
    fn with_three_expiries_only_the_nearest_survives() {
        let mid = (NEAR + FAR) / 2;
        let rows = vec![
            c("NIFTY", FAR, 24_500.0, "CE", 901),
            c("NIFTY", FAR, 24_500.0, "PE", 902),
            c("NIFTY", mid, 24_500.0, "CE", 501),
            c("NIFTY", mid, 24_500.0, "PE", 502),
            c("NIFTY", NEAR, 24_500.0, "CE", 101),
            c("NIFTY", NEAR, 24_500.0, "PE", 102),
        ];
        let got = chain_minutes_from_candidates(&rows);
        assert_eq!(got[0].pairs.len(), 1);
        assert_eq!(got[0].pairs[0].ce_security_id, 101);
    }

    /// Input order must not decide the outcome. The far expiry listed FIRST
    /// is the arrangement that would fool a first-wins implementation.
    #[test]
    fn the_order_rows_arrive_in_does_not_change_which_expiry_wins() {
        let far_first = vec![
            c("NIFTY", FAR, 24_500.0, "CE", 901),
            c("NIFTY", FAR, 24_500.0, "PE", 902),
            c("NIFTY", NEAR, 24_500.0, "CE", 101),
            c("NIFTY", NEAR, 24_500.0, "PE", 102),
        ];
        let near_first: Vec<DepthCandidate> = far_first.iter().rev().cloned().collect();
        let a = chain_minutes_from_candidates(&far_first);
        let b = chain_minutes_from_candidates(&near_first);
        assert_eq!(a[0].pairs[0].ce_security_id, 101);
        assert_eq!(b[0].pairs[0].ce_security_id, 101);
    }

    /// A strike listed in the near expiry with only ONE leg, and both legs in
    /// the far one. The single-leg rule and the expiry rule must not combine
    /// into "fall back to the far month" — that would subscribe exactly what
    /// the operator ruled out, and only for the strikes where it is least
    /// noticeable.
    #[test]
    fn a_single_legged_near_strike_does_not_fall_back_to_the_far_month() {
        let rows = vec![
            c("NIFTY", NEAR, 24_500.0, "CE", 101),
            c("NIFTY", FAR, 24_500.0, "CE", 901),
            c("NIFTY", FAR, 24_500.0, "PE", 902),
        ];
        let got = chain_minutes_from_candidates(&rows);
        assert!(
            got.is_empty() || got[0].pairs.is_empty(),
            "the far month filled a gap the near month left: {got:?}"
        );
    }

    /// Every underlying resolves its own expiry, and one underlying having
    /// only far-dated rows must not drag another onto its month.
    #[test]
    fn one_underlyings_far_expiry_does_not_reach_another() {
        let rows = vec![
            c("NIFTY", NEAR, 24_500.0, "CE", 101),
            c("NIFTY", NEAR, 24_500.0, "PE", 102),
            c("BANKNIFTY", FAR, 54_000.0, "CE", 201),
            c("BANKNIFTY", FAR, 54_000.0, "PE", 202),
        ];
        let got = chain_minutes_from_candidates(&rows);
        assert_eq!(got.len(), 2, "an underlying was dropped: {got:?}");
        for m in &got {
            assert_eq!(m.pairs.len(), 1, "{m:?}");
        }
    }

    /// The at-the-money search and the chain view must agree about which
    /// expiry is current. Two answers to one question is how a socket ends up
    /// holding a month the rest of the system is not looking at.
    #[test]
    fn the_atm_search_and_the_chain_view_pick_the_same_expiry() {
        let mut rows = Vec::new();
        for (exp, base) in [(NEAR, 100_i64), (FAR, 900)] {
            for k in 0..5_i64 {
                #[expect(clippy::cast_precision_loss, reason = "k is tiny")]
                let strike = (k as f64).mul_add(50.0, 24_400.0);
                rows.push(c("NIFTY", exp, strike, "CE", base + k * 2));
                rows.push(c("NIFTY", exp, strike, "PE", base + k * 2 + 1));
            }
        }
        let chain = chain_minutes_from_candidates(&rows);
        let pair = atm_pair_for(&rows, "NIFTY").expect("a pair");
        assert!(
            chain[0]
                .pairs
                .iter()
                .any(|p| p.ce_security_id == pair.ce_security_id),
            "the at-the-money pick is not in the chain view's own expiry: \
             atm={pair:?} chain={:?}",
            chain[0].pairs
        );
        assert!(
            pair.ce_security_id < 900,
            "the at-the-money pick is far-dated"
        );
    }

    // ---- the NAME-board wiring's own two helpers (2026-09-13) ----

    /// `strike_paise` became `pub(crate)` so `depth20_name_board::strike_window`
    /// could use the SAME rounding rule rather than carry a second copy of it.
    /// A second copy is how two groupings of the same strike drift apart.
    #[test]
    fn test_strike_paise_rounds_to_paise_and_refuses_what_cannot_be_one() {
        assert_eq!(strike_paise(100.0), Some(10_000));
        // Rounding, never truncation: 24499.999999 is 24500, and truncating
        // files it one paise low and splits the pair.
        assert_eq!(strike_paise(24_499.999_999), Some(2_450_000));
        assert_eq!(strike_paise(0.0), None);
        assert_eq!(strike_paise(-1.0), None);
        assert_eq!(strike_paise(f64::NAN), None);
        assert_eq!(strike_paise(f64::INFINITY), None);
        // Absurd values would cast to a saturated i64 and compare EQUAL to
        // another absurd value, silently pairing two different strikes.
        assert_eq!(strike_paise(1.0e20), None);
    }
}

/// 2026-09-23 ratchets for the stock-only depth-200 boot set
/// (websocket-connection-scope-lock.md, "DEPTH-200 IS STOCK OPTIONS AT EVERY
/// STAGE"). Kept at the END of the file on purpose: the source-scan tests
/// above slice "production" at the FIRST `#[cfg(test)]`, so a test module
/// placed earlier would silently hide the rebalance loop from them.
#[cfg(test)]
mod stock_boot_set_tests {
    use super::*;

    fn candidate(underlying: &str, strike: f64, leg: &str, id: i64, spot: f64) -> DepthCandidate {
        DepthCandidate {
            underlying: underlying.to_owned(),
            contract_security_id: id,
            expiry_micros: 1_900_000_000_000_000,
            strike,
            spot,
            leg: leg.to_owned(),
            is_index_option: underlying == "NIFTY" || underlying == "BANKNIFTY",
        }
    }

    /// One at-the-money CE/PE pair: CE id = `base`, PE id = `base + 1`.
    fn ladder(underlying: &str, spot: f64, base: i64) -> Vec<DepthCandidate> {
        vec![
            candidate(underlying, spot, "CE", base, spot),
            candidate(underlying, spot, "PE", base + 1, spot),
        ]
    }

    fn mover(id: u64, symbol: &str, pct: f64) -> MoverRow {
        MoverRow {
            security_id: id,
            segment: MOVER_UNDERLYING_SEGMENT,
            symbol: symbol.to_owned(),
            pct_change: pct,
        }
    }

    fn ids(set: &[SubscribeInstrument]) -> Vec<u64> {
        set.iter().map(|i| i.security_id).collect()
    }

    #[test]
    fn test_stock_option_boot_set_never_admits_an_index_option_even_when_the_index_is_the_biggest_mover()
     {
        let mut candidates = ladder("NIFTY", 24_500.0, 900);
        candidates.extend(ladder("RELIANCE", 2_900.0, 100));
        let movers = [mover(13, "NIFTY", 9.0), mover(2885, "RELIANCE", 1.0)];
        let set = stock_option_boot_set(&movers, &candidates, 5, &HashSet::new());
        assert_eq!(ids(&set), vec![100]);
        assert!(set.iter().all(|i| i.segment == STOCK_OPTION_SEGMENT));
    }

    #[test]
    fn one_socket_per_underlying_even_when_it_appears_twice() {
        let candidates = ladder("RELIANCE", 2_900.0, 100);
        let movers = [mover(2885, "RELIANCE", 4.0), mover(2885, "RELIANCE", 3.0)];
        assert_eq!(
            ids(&stock_option_boot_set(
                &movers,
                &candidates,
                5,
                &HashSet::new()
            )),
            vec![100]
        );
    }

    #[test]
    fn a_riser_takes_the_call_and_a_faller_takes_the_put() {
        let mut candidates = ladder("RELIANCE", 2_900.0, 100);
        candidates.extend(ladder("TCS", 4_100.0, 200));
        let movers = [mover(2885, "RELIANCE", 3.0), mover(11536, "TCS", -2.0)];
        assert_eq!(
            ids(&stock_option_boot_set(
                &movers,
                &candidates,
                5,
                &HashSet::new()
            )),
            vec![100, 201]
        );
    }

    #[test]
    fn the_largest_absolute_move_is_placed_first_and_the_budget_is_a_hard_cap() {
        let mut candidates = Vec::new();
        let mut movers = Vec::new();
        for n in 0..8_u64 {
            let symbol = format!("STK{n}");
            let base = i64::try_from(1_000 + n * 10).expect("small");
            candidates.extend(ladder(&symbol, 1_000.0, base));
            // Movers 1% .. 8%; the biggest must win.
            let pct = f64::from(u32::try_from(n + 1).expect("small"));
            movers.push(mover(500 + n, &symbol, pct));
        }
        let set = stock_option_boot_set(&movers, &candidates, 5, &HashSet::new());
        assert_eq!(set.len(), 5);
        assert_eq!(ids(&set), vec![1_070, 1_060, 1_050, 1_040, 1_030]);
    }

    #[test]
    fn empty_movers_zero_budget_and_flat_or_unpriced_rows_place_nothing() {
        let candidates = ladder("RELIANCE", 2_900.0, 100);
        assert!(stock_option_boot_set(&[], &candidates, 5, &HashSet::new()).is_empty());
        assert!(
            stock_option_boot_set(
                &[mover(1, "RELIANCE", 3.0)],
                &candidates,
                0,
                &HashSet::new()
            )
            .is_empty()
        );
        let flat = [mover(1, "RELIANCE", 0.0), mover(2, "RELIANCE", f64::NAN)];
        assert!(stock_option_boot_set(&flat, &candidates, 5, &HashSet::new()).is_empty());
    }

    /// CORRECTED 2026-09-23 (hostile review). This test was
    /// `the_walk_gives_up_after_its_try_budget_rather_than_scanning_every_mover`
    /// and it pinned the DEFECT: four non-F&O leaders spent the whole try
    /// budget and the slot stayed empty. A mover with no option ladder is now
    /// rejected by an O(1) set probe BEFORE a try is spent.
    #[test]
    fn ladderless_movers_are_skipped_without_spending_the_try_budget() {
        let mut movers: Vec<MoverRow> = (0..40_u64)
            .map(|n| mover(700 + n, &format!("NOLADDER{n}"), 9.0))
            .collect();
        movers.push(mover(2885, "RELIANCE", 1.0));
        let candidates = ladder("RELIANCE", 2_900.0, 100);
        assert_eq!(
            ids(&stock_option_boot_set(
                &movers,
                &candidates,
                1,
                &HashSet::new()
            )),
            vec![100]
        );
    }

    #[test]
    fn a_repeated_underlying_does_not_spend_the_try_budget_either() {
        let mut movers: Vec<MoverRow> = (0..40_u64)
            .map(|n| {
                mover(
                    2885,
                    "RELIANCE",
                    9.0 - f64::from(u32::try_from(n).expect("small")) * 0.1,
                )
            })
            .collect();
        movers.push(mover(11536, "TCS", 0.5));
        let mut candidates = ladder("RELIANCE", 2_900.0, 100);
        candidates.extend(ladder("TCS", 4_100.0, 200));
        assert_eq!(
            ids(&stock_option_boot_set(
                &movers,
                &candidates,
                2,
                &HashSet::new()
            )),
            vec![100, 200]
        );
    }

    #[test]
    fn the_walk_still_gives_up_after_its_try_budget_on_movers_with_no_pair() {
        // A one-legged ladder IS a ladder, so it passes the free probe, but
        // `atm_pair_for` finds no CE/PE pair — that IS a try. With budget 1
        // the walk may try 4 such rows and never reaches the fifth.
        let mut movers: Vec<MoverRow> = (0..4_u64)
            .map(|n| mover(700 + n, &format!("ONELEG{n}"), 9.0))
            .collect();
        movers.push(mover(2885, "RELIANCE", 1.0));
        let mut candidates = ladder("RELIANCE", 2_900.0, 100);
        for n in 0..4_i64 {
            candidates.push(candidate(
                &format!("ONELEG{n}"),
                1_000.0,
                "CE",
                500 + n,
                1_000.0,
            ));
        }
        assert!(stock_option_boot_set(&movers, &candidates, 1, &HashSet::new()).is_empty());
        assert_eq!(
            DEPTH_200_BOOT_MOVER_TRIES_PER_SOCKET, 4,
            "the try budget is part of the bounded-walk claim; move it deliberately"
        );
    }

    /// Hostile review 2026-09-23: the movers re-order between attempts, and a
    /// leader can flip from a rise to a fall. Without the held set the next
    /// attempt picked RELIANCE's PUT while its CALL was already on a socket,
    /// and the top-up dialed a SECOND contract of the same underlying.
    #[test]
    fn a_held_underlying_is_never_given_a_second_socket() {
        let mut candidates = ladder("RELIANCE", 2_900.0, 100);
        candidates.extend(ladder("TCS", 4_100.0, 200));
        // Attempt 1 placed RELIANCE's call (id 100).
        let held: HashSet<(u64, u8)> = [(100_u64, STOCK_OPTION_SEGMENT.binary_code())]
            .into_iter()
            .collect();
        // Attempt 2: RELIANCE now falls, TCS rises.
        let movers = [mover(2885, "RELIANCE", -6.0), mover(11536, "TCS", 2.0)];
        let set = stock_option_boot_set(&movers, &candidates, 5, &held);
        assert_eq!(
            ids(&set),
            vec![100, 200],
            "the held call stays; no RELIANCE put"
        );
    }

    #[test]
    fn held_slots_count_against_the_budget() {
        let mut candidates = ladder("RELIANCE", 2_900.0, 100);
        candidates.extend(ladder("TCS", 4_100.0, 200));
        candidates.extend(ladder("INFY", 1_600.0, 300));
        let segment = STOCK_OPTION_SEGMENT.binary_code();
        let held: HashSet<(u64, u8)> = [(100_u64, segment), (200_u64, segment)]
            .into_iter()
            .collect();
        let movers = [mover(1594, "INFY", 3.0)];
        assert_eq!(
            ids(&stock_option_boot_set(&movers, &candidates, 2, &held)),
            vec![100, 200],
            "two held slots fill a budget of two; INFY waits"
        );
        // A held id the artifact no longer names still occupies its slot.
        let ghost: HashSet<(u64, u8)> = [(999_u64, segment)].into_iter().collect();
        assert!(stock_option_boot_set(&movers, &candidates, 1, &ghost).is_empty());
    }

    #[test]
    fn candidate_index_and_bucket_helpers_cover_empty_expiries_ties_and_scale() {
        // 1. Empty input.
        let empty = CandidateIndex::build(&[]);
        assert!(empty.is_empty());
        assert_eq!(empty.len(), 0);
        assert!(empty.underlyings().is_empty());
        assert!(empty.get("NIFTY").is_none());
        assert_eq!(atm_pair_from_bucket(&[]), None);
        assert!(chain_minutes_from_candidates(&[]).is_empty());
        assert!(stock_option_boot_set(&[], &[], 5, &HashSet::new()).is_empty());

        // 2. Multiple expiries + midpoint tie (lower strike must win) + spot tie (lower spot wins).
        let near = 1_900_000_000_000_000_i64;
        let far = 1_905_000_000_000_000_i64;
        let edge_rows = vec![
            // Far expiry at exact spot — MUST be ignored in favour of near expiry.
            DepthCandidate {
                underlying: "NIFTY".to_owned(),
                contract_security_id: 9001,
                expiry_micros: far,
                strike: 24_525.0,
                spot: 24_525.0,
                leg: "CE".to_owned(),
                is_index_option: true,
            },
            DepthCandidate {
                underlying: "NIFTY".to_owned(),
                contract_security_id: 9002,
                expiry_micros: far,
                strike: 24_525.0,
                spot: 24_525.0,
                leg: "PE".to_owned(),
                is_index_option: true,
            },
            // Near expiry: two strikes equidistant (24_500 and 24_550) from spot 24_525.0.
            // Lower strike (24_500) must win the midpoint tie.
            DepthCandidate {
                underlying: "NIFTY".to_owned(),
                contract_security_id: 1003,
                expiry_micros: near,
                strike: 24_550.0,
                spot: 24_525.0,
                leg: "CE".to_owned(),
                is_index_option: true,
            },
            DepthCandidate {
                underlying: "NIFTY".to_owned(),
                contract_security_id: 1004,
                expiry_micros: near,
                strike: 24_550.0,
                spot: 24_525.0,
                leg: "PE".to_owned(),
                is_index_option: true,
            },
            DepthCandidate {
                underlying: "NIFTY".to_owned(),
                contract_security_id: 1001,
                expiry_micros: near,
                strike: 24_500.0,
                spot: 24_525.0,
                leg: "CE".to_owned(),
                is_index_option: true,
            },
            DepthCandidate {
                underlying: "NIFTY".to_owned(),
                contract_security_id: 1002,
                expiry_micros: near,
                strike: 24_500.0,
                spot: 24_525.0,
                leg: "PE".to_owned(),
                is_index_option: true,
            },
        ];
        let idx = CandidateIndex::build(&edge_rows);
        assert_eq!(idx.underlyings(), &["NIFTY"]);
        let nifty_bucket = idx.get("NIFTY").expect("NIFTY bucket");
        let atm = atm_pair_from_bucket(nifty_bucket);
        assert_eq!(
            atm,
            Some(StrikePair {
                strike_paise: 2_450_000,
                ce_security_id: 1001,
                pe_security_id: 1002,
            })
        );
        assert_eq!(atm, atm_pair_for(&edge_rows, "NIFTY"));
        let minutes = chain_minutes_from_candidates(&edge_rows);
        assert_eq!(minutes.len(), 1);
        assert_eq!(minutes[0].underlying, "NIFTY");
        assert_eq!(minutes[0].spot.to_bits(), 24_525.0_f64.to_bits());
        assert_eq!(minutes[0].pairs.len(), 2);
        assert_eq!(minutes[0].pairs[0].strike_paise, 2_450_000);
        assert_eq!(minutes[0].pairs[1].strike_paise, 2_455_000);

        // 3. 500+ candidates across index + stock underlyings and multiple expiries.
        let mut many: Vec<DepthCandidate> = Vec::with_capacity(640);
        let mut next_id = 10_000_i64;
        for u_idx in 0..32_u32 {
            let is_idx = u_idx < 4;
            let name = if is_idx {
                format!("IDX{u_idx}")
            } else {
                format!("STK{u_idx}")
            };
            let spot = 1_000.0 + f64::from(u_idx) * 100.0;
            for exp_offset in [near, far] {
                for step in -2_i32..=2_i32 {
                    let strike = spot + f64::from(step) * 50.0;
                    for leg in ["CE", "PE"] {
                        many.push(DepthCandidate {
                            underlying: name.clone(),
                            contract_security_id: next_id,
                            expiry_micros: exp_offset,
                            strike,
                            spot,
                            leg: leg.to_owned(),
                            is_index_option: is_idx,
                        });
                        next_id += 1;
                    }
                }
            }
        }
        assert!(
            many.len() >= 500,
            "expected >= 500 rows, got {}",
            many.len()
        );

        let big_idx = CandidateIndex::build(&many);
        assert_eq!(big_idx.len(), 32);
        let big_minutes = chain_minutes_from_candidates(&many);
        assert_eq!(big_minutes.len(), 4, "only the 4 index underlyings");
        for m in &big_minutes {
            assert_eq!(
                m.pairs.len(),
                5,
                "5 strikes on nearest expiry for {}",
                m.underlying
            );
            let bucket = big_idx.get(&m.underlying).expect("bucket exists");
            assert_eq!(
                chain_minute_from_bucket(&m.underlying, bucket),
                Some(m.clone())
            );
            assert_eq!(
                atm_pair_from_bucket(bucket),
                atm_pair_for(&many, &m.underlying)
            );
        }

        // Verify zero-clone stock_option_boot_set picks exact ATM CE/PE for stock movers.
        let movers: Vec<MoverRow> = (4..12_u32)
            .map(|i| {
                let pct = 5.0 - f64::from(i) * 0.1;
                mover(
                    u64::from(i),
                    &format!("STK{i}"),
                    if i % 2 == 0 { pct } else { -pct },
                )
            })
            .collect();
        let boot = stock_option_boot_set(&movers, &many, 5, &HashSet::new());
        assert_eq!(boot.len(), 5);
        for (inst, row) in boot.iter().zip(movers.iter()) {
            let expected_pair = atm_pair_for(&many, &row.symbol).expect("stock ATM pair");
            let expected_id = if row.pct_change > 0.0 {
                expected_pair.ce_security_id
            } else {
                expected_pair.pe_security_id
            };
            assert_eq!(
                inst.security_id,
                u64::try_from(expected_id).expect("positive id"),
                "boot leg for {} must match atm_pair_for bit-for-bit",
                row.symbol
            );
        }
    }

    #[test]
    fn test_as_minute_borrows_owned_chain_minute() {
        let owned = OwnedChainMinute {
            underlying: "NIFTY".to_owned(),
            spot: 24_500.0,
            pairs: vec![StrikePair {
                strike_paise: 2_450_000,
                ce_security_id: 101,
                pe_security_id: 102,
            }],
        };
        let view = owned.as_minute();
        assert_eq!(view.underlying, "NIFTY");
        assert!((view.spot - 24_500.0).abs() < f64::EPSILON);
        assert_eq!(view.pairs.len(), 1);
        assert_eq!(view.pairs[0].ce_security_id, 101);
    }

    #[test]
    fn test_build_filtered_indexes_only_matching_candidates() {
        let rows = vec![
            DepthCandidate {
                underlying: "NIFTY".to_owned(),
                contract_security_id: 1,
                expiry_micros: 1_900_000_000_000_000,
                strike: 24_500.0,
                spot: 24_500.0,
                leg: "CE".to_owned(),
                is_index_option: true,
            },
            DepthCandidate {
                underlying: "RELIANCE".to_owned(),
                contract_security_id: 2,
                expiry_micros: 1_900_000_000_000_000,
                strike: 1_400.0,
                spot: 1_400.0,
                leg: "CE".to_owned(),
                is_index_option: false,
            },
        ];
        let idx = CandidateIndex::build_filtered(&rows, |c| c.is_index_option);
        assert_eq!(idx.len(), 1);
        assert_eq!(idx.underlyings(), &["NIFTY"]);
        assert!(idx.get("RELIANCE").is_none());
    }

    #[test]
    fn test_nearest_expiry_for_picks_smallest_positive_expiry() {
        let rows = vec![
            DepthCandidate {
                underlying: "NIFTY".to_owned(),
                contract_security_id: 1,
                expiry_micros: 0,
                strike: 24_500.0,
                spot: 24_500.0,
                leg: "CE".to_owned(),
                is_index_option: true,
            },
            DepthCandidate {
                underlying: "NIFTY".to_owned(),
                contract_security_id: 2,
                expiry_micros: 2_000_000,
                strike: 24_500.0,
                spot: 24_500.0,
                leg: "CE".to_owned(),
                is_index_option: true,
            },
            DepthCandidate {
                underlying: "NIFTY".to_owned(),
                contract_security_id: 3,
                expiry_micros: 1_000_000,
                strike: 24_500.0,
                spot: 24_500.0,
                leg: "PE".to_owned(),
                is_index_option: true,
            },
        ];
        assert_eq!(nearest_expiry_for(&rows, "NIFTY"), Some(1_000_000));
        assert_eq!(nearest_expiry_for(&rows, "UNKNOWN"), None);
    }

    #[test]
    fn test_chain_minute_from_bucket_and_chain_minutes_from_index_and_candidates() {
        let exp = 1_900_000_000_000_000;
        let rows = vec![
            DepthCandidate {
                underlying: "NIFTY".to_owned(),
                contract_security_id: 11,
                expiry_micros: exp,
                strike: 24_500.0,
                spot: 24_500.0,
                leg: "CE".to_owned(),
                is_index_option: true,
            },
            DepthCandidate {
                underlying: "NIFTY".to_owned(),
                contract_security_id: 12,
                expiry_micros: exp,
                strike: 24_500.0,
                spot: 24_500.0,
                leg: "PE".to_owned(),
                is_index_option: true,
            },
            DepthCandidate {
                underlying: "RELIANCE".to_owned(),
                contract_security_id: 21,
                expiry_micros: exp,
                strike: 1_400.0,
                spot: 1_400.0,
                leg: "CE".to_owned(),
                is_index_option: false,
            },
        ];
        let index = CandidateIndex::build(&rows);
        let bucket = index.get("NIFTY").expect("NIFTY bucket");
        let minute = chain_minute_from_bucket("NIFTY", bucket).expect("NIFTY minute");
        assert_eq!(minute.pairs.len(), 1);
        assert_eq!(minute.pairs[0].ce_security_id, 11);
        assert_eq!(minute.pairs[0].pe_security_id, 12);
        assert_eq!(chain_minutes_from_index(&index), vec![minute.clone()]);
        assert_eq!(chain_minutes_from_candidates(&rows), vec![minute]);
    }

    #[test]
    fn test_chain_minutes_from_candidates_filters_non_index_and_far_expiry() {
        let near = 1_900_000_000_000_000;
        let far = 1_902_592_000_000_000;
        let rows = vec![
            DepthCandidate {
                underlying: "NIFTY".to_owned(),
                contract_security_id: 101,
                expiry_micros: near,
                strike: 24_500.0,
                spot: 24_500.0,
                leg: "CE".to_owned(),
                is_index_option: true,
            },
            DepthCandidate {
                underlying: "NIFTY".to_owned(),
                contract_security_id: 102,
                expiry_micros: near,
                strike: 24_500.0,
                spot: 24_500.0,
                leg: "PE".to_owned(),
                is_index_option: true,
            },
            DepthCandidate {
                underlying: "NIFTY".to_owned(),
                contract_security_id: 999,
                expiry_micros: far,
                strike: 24_500.0,
                spot: 24_500.0,
                leg: "CE".to_owned(),
                is_index_option: true,
            },
            DepthCandidate {
                underlying: "INFY".to_owned(),
                contract_security_id: 201,
                expiry_micros: near,
                strike: 1_500.0,
                spot: 1_500.0,
                leg: "CE".to_owned(),
                is_index_option: false,
            },
        ];
        let minutes = chain_minutes_from_candidates(&rows);
        assert_eq!(minutes.len(), 1);
        assert_eq!(minutes[0].underlying, "NIFTY");
        assert_eq!(minutes[0].pairs.len(), 1);
        assert_eq!(minutes[0].pairs[0].ce_security_id, 101);
        assert_eq!(minutes[0].pairs[0].pe_security_id, 102);
    }

    #[test]
    fn test_atm_pair_from_bucket_and_atm_pair_for_tie_break_to_lower_strike() {
        let exp = 1_900_000_000_000_000;
        let rows = vec![
            DepthCandidate {
                underlying: "NIFTY".to_owned(),
                contract_security_id: 31,
                expiry_micros: exp,
                strike: 24_500.0,
                spot: 24_525.0,
                leg: "CE".to_owned(),
                is_index_option: true,
            },
            DepthCandidate {
                underlying: "NIFTY".to_owned(),
                contract_security_id: 32,
                expiry_micros: exp,
                strike: 24_500.0,
                spot: 24_525.0,
                leg: "PE".to_owned(),
                is_index_option: true,
            },
            DepthCandidate {
                underlying: "NIFTY".to_owned(),
                contract_security_id: 33,
                expiry_micros: exp,
                strike: 24_550.0,
                spot: 24_525.0,
                leg: "CE".to_owned(),
                is_index_option: true,
            },
            DepthCandidate {
                underlying: "NIFTY".to_owned(),
                contract_security_id: 34,
                expiry_micros: exp,
                strike: 24_550.0,
                spot: 24_525.0,
                leg: "PE".to_owned(),
                is_index_option: true,
            },
        ];
        let idx = CandidateIndex::build(&rows);
        let bucket = idx.get("NIFTY").expect("NIFTY bucket");
        let from_bucket = atm_pair_from_bucket(bucket).expect("ATM pair from bucket");
        let from_slice = atm_pair_for(&rows, "NIFTY").expect("ATM pair from slice");
        assert_eq!(from_bucket, from_slice);
        assert_eq!(from_bucket.strike_paise, 2_450_000);
        assert_eq!(from_bucket.ce_security_id, 31);
        assert_eq!(from_bucket.pe_security_id, 32);
    }

    #[test]
    fn test_build_movers_query_and_build_preopen_movers_query_sql_contracts() {
        let day_micros = 1_700_000_000_000_000_i64;
        let q = build_movers_query(day_micros);
        let expected_open = day_micros + (9 * 3600 + 15 * 60) * 1_000_000;
        assert!(q.contains("FROM candles_1m"));
        assert!(q.contains(&format!("ts >= {expected_open}")));
        assert!(q.contains("LATEST ON ts PARTITION BY security_id"));

        let pre = build_preopen_movers_query(day_micros);
        assert!(pre.contains("FROM ticks"));
        assert!(pre.contains(&format!("ts >= {day_micros}")));
        assert!(pre.contains("ltp > 0 AND close > 0"));
    }

    #[test]
    fn test_rebalance_age_value_handles_uninitialized_normal_and_backward_clock() {
        assert_eq!(rebalance_age_value(0, 1_700_000_000), f64::from(u16::MAX));
        assert_eq!(rebalance_age_value(-1, 1_700_000_000), f64::from(u16::MAX));
        assert_eq!(rebalance_age_value(1_000, 1_045), 45.0);
        assert_eq!(rebalance_age_value(1_045, 1_000), 0.0);
    }

    #[test]
    fn test_pre_register_rebalance_counters_seeds_all_series_at_zero() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            pre_register_rebalance_counters();
        });
        let rendered = handle.render();
        assert!(rendered.contains(&format!("{REBALANCE_SWAPS_SENT} 0")));
        for reason in REBALANCE_REFUSAL_REASONS {
            assert!(
                rendered.contains(&format!(
                    "{REBALANCE_SWAPS_REFUSED}{{reason=\"{reason}\"}} 0"
                )),
                "missing pre-registered refusal reason {reason}:\n{rendered}"
            );
        }
    }

    #[test]
    fn test_apply_decision_sends_swap_and_updates_socket_held() {
        let old_inst = SubscribeInstrument {
            security_id: 1001,
            segment: ExchangeSegment::NseFno,
        };
        let new_inst = SubscribeInstrument {
            security_id: 2002,
            segment: ExchangeSegment::NseFno,
        };
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let mut sockets = vec![RebalanceSocket {
            tx,
            connection_index: 0,
            held: Some(old_inst),
            pending: None,
        }];
        let decision = RebalanceDecision {
            atm_swaps: vec![PlannedSwap {
                socket_index: 0,
                old: old_inst,
                new: new_inst,
                reason: crate::depth200_atm::SwitchReason::SpotMoved,
            }],
        };
        let sent = apply_decision(&mut sockets, &decision);
        assert_eq!(sent, 1);
        assert_eq!(sockets[0].held, Some(new_inst));
        assert!(sockets[0].pending.is_some());
        assert!(rx.try_recv().is_ok());
    }
}
