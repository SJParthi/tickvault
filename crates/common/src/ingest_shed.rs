//! The last lever: shed ingest when nothing else can reclaim space.
//!
//! Operator directive 2026-08-19 — the box must manage itself on a fixed
//! instance, with no human in the loop.
//!
//! # Why this exists
//!
//! The disk-pressure loop has exactly ONE lever: shorten retention and archive
//! to cold storage. It works, and it is bounded — retention has a floor
//! (`PRESSURE_MIN_HOT_DAYS`), and once there a pressure pass reclaims nothing.
//! At that point the loop raises a critical alert and deliberately stops
//! deleting, which is the right call: the alternative is deleting data the
//! operator asked never to lose.
//!
//! But stopping there means the disk keeps filling. The missing lever is the
//! other side of the equation — writing LESS rather than deleting more.
//!
//! # The order matters more than the mechanism
//!
//! Reclaim first, shed second, and never shed the thing the system exists to
//! capture. So:
//!
//! | Level | What stops | What survives |
//! |---|---|---|
//! | [`ShedLevel::None`] | nothing | everything |
//! | [`ShedLevel::InlineDepth`] | the 5 order-book levels riding inside every tick packet | ticks, both dedicated depth feeds |
//! | [`ShedLevel::AllDepth`] | every order-book row, from all three sources | **ticks, always** |
//!
//! Inline depth goes first because it is the largest and the most redundant:
//! ten rows per packet across the whole universe, on instruments the dedicated
//! feeds already cover more deeply. Dedicated depth goes second because it is
//! narrow — 255 instruments — and deep, so it is the last order-book data
//! worth keeping.
//!
//! **Ticks are never shed.** There is no level that stops them. A system that
//! discards prices to save space has stopped being the thing it was built to
//! be, and at that point the correct behaviour is to fill the disk loudly and
//! let the operator decide.
//!
//! # Hysteresis, because a flapping shed is worse than either state
//!
//! Shedding and restoring use DIFFERENT thresholds, with a wide gap. A single
//! threshold would toggle every poll while free space hovered around it —
//! producing a dataset with holes at both edges of every oscillation, which is
//! harder to reason about than a clean gap.
//!
//! # Complexity
//!
//! The gate is one `AtomicU8`. Reading it on the hot path is a single relaxed
//! load — O(1), no allocation, no lock, no contention (the writer touches it
//! once a minute at most). The decision function is pure arithmetic over two
//! numbers.
//!
//! # 2026-08-28 — the trigger was measuring the wrong thing
//!
//! Operator directive, on the session that filled the disk and stalled the
//! drain: *"whyt eh fuckign abckpressure is happenign i dont evenw ant to face
//! this fuckign backpressure ... not to lose any single ticks espeicllay to
//! chieve O(1)"*.
//!
//! Everything above this line was already the right SHAPE — it sheds depth and
//! never ticks, which is exactly the priority that directive states. What was
//! wrong is the UNIT. Every threshold above is a fraction of the volume, and
//! that session ended at **55% free** having burned **138 GB**: a
//! healthy-looking disk roughly one session of writes from full, with the 15%
//! shed bar never coming close while the frame ring refused 508,598 times.
//!
//! The failure compounds. Grow the volume and every fractional bar moves
//! FURTHER AWAY in bytes while the daily burn is unchanged, so the most
//! obvious remedy — a bigger disk — disarms the safety net.
//!
//! So a second trigger measured in SESSIONS OF RUNWAY joins the first, and the
//! two combine as a `max`: the more protective of the two, never the less.
//! See [`SESSION_BURN_BYTES_DEFAULT`], which also records why it ships INERT.
//!
//! **What this does NOT do.** It does not stop the disk burning a session's
//! worth of space — **138 GB when this was written, MEASURED at ~307 GB on
//! 2026-09-01** (see the correction on [`SESSION_BURN_BYTES_DEFAULT`]) — depth
//! is 80% of that and untouched here. It does not make the ILP
//! flush faster, and it does not remove backpressure; it arms the existing
//! relief valve early enough to matter instead of after the volume is full.

use std::sync::atomic::{AtomicI64, AtomicU8, AtomicU32, AtomicU64, Ordering};

/// Free-space fraction below which inline depth stops being captured.
pub const SHED_INLINE_DEPTH_BELOW_FREE: f64 = 0.15;

/// Free-space fraction below which ALL depth stops being captured.
pub const SHED_ALL_DEPTH_BELOW_FREE: f64 = 0.08;

/// Free-space fraction above which dedicated depth resumes.
///
/// Well clear of [`SHED_ALL_DEPTH_BELOW_FREE`] so the two cannot chatter.
pub const RESTORE_ALL_DEPTH_ABOVE_FREE: f64 = 0.18;

/// Free-space fraction above which inline depth resumes.
pub const RESTORE_INLINE_DEPTH_ABOVE_FREE: f64 = 0.28;

/// Free-space fraction at which shedding fires REGARDLESS of whether
/// retention has bottomed out.
///
/// Shedding is normally gated on retention having nothing left to give —
/// reclaim first, shed second. This is the escape hatch for the case where
/// the disk fills faster than the pressure loop can walk down its ladder: at
/// 4% free there is no time left to be polite about the ordering.
pub const SHED_REGARDLESS_BELOW_FREE: f64 = 0.04;

/// How much ingest is currently being dropped.
///
/// Ordered by severity and `repr(u8)` so the gate is one atomic. The ordering
/// is load-bearing: escalation compares levels numerically.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum ShedLevel {
    /// Everything is being captured.
    None = 0,
    /// The 5 order-book levels inside each tick packet are dropped.
    InlineDepth = 1,
    /// Every order-book row is dropped. Ticks continue.
    AllDepth = 2,
}

impl ShedLevel {
    /// Round-trips from the atomic. An unrecognised byte reads as
    /// [`Self::None`] — a corrupt gate must not silently stop capturing.
    #[must_use]
    pub const fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::InlineDepth,
            2 => Self::AllDepth,
            _ => Self::None,
        }
    }

    /// The stable label for logs and metrics. `&'static str`, so a
    /// `metrics!` label built from it takes the non-allocating arm.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::InlineDepth => "inline_depth",
            Self::AllDepth => "all_depth",
        }
    }

    /// Whether the 5 inline levels are still captured.
    #[must_use]
    pub const fn allows_inline_depth(self) -> bool {
        matches!(self, Self::None)
    }

    /// Whether the dedicated depth feeds are still captured.
    #[must_use]
    pub const fn allows_dedicated_depth(self) -> bool {
        matches!(self, Self::None | Self::InlineDepth)
    }

    /// Whether ticks are captured. Always true, at every level.
    ///
    /// A method rather than an absence, so the guarantee is greppable and a
    /// future level that tried to shed ticks would have to change a function
    /// that says in its name what it is for.
    #[must_use]
    pub const fn allows_ticks(self) -> bool {
        true
    }
}

/// The shared gate the hot path reads and the pressure loop writes.
#[derive(Debug)]
pub struct IngestShedGate {
    level: AtomicU8,
}

impl Default for IngestShedGate {
    fn default() -> Self {
        Self::new()
    }
}

impl IngestShedGate {
    /// A gate shedding nothing.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            level: AtomicU8::new(ShedLevel::None as u8),
        }
    }

    /// The current level. One relaxed load — this is the hot-path read.
    ///
    /// `Relaxed` is correct here and not a shortcut: the value is a single
    /// byte with no other state ordered against it, and a reader that sees
    /// the previous level for a few microseconds captures a few more depth
    /// rows than it strictly needed to. Paying for an `Acquire` on every
    /// packet to tighten that would be the wrong trade.
    #[must_use]
    pub fn level(&self) -> ShedLevel {
        ShedLevel::from_u8(self.level.load(Ordering::Relaxed))
    }

    /// Sets the level. Returns `true` when it actually changed, so the caller
    /// logs an edge rather than repeating itself every poll.
    pub fn set(&self, level: ShedLevel) -> bool {
        let prev = self.level.swap(level as u8, Ordering::Relaxed);
        prev != level as u8
    }

    /// Convenience for the hot path.
    #[must_use]
    pub fn allows_inline_depth(&self) -> bool {
        self.level().allows_inline_depth()
    }

    /// Convenience for the depth routing.
    #[must_use]
    pub fn allows_dedicated_depth(&self) -> bool {
        self.level().allows_dedicated_depth()
    }
}

/// The one gate for this process.
///
/// A `static` rather than an `Arc` threaded through the drain: the resource
/// being defended is the machine's disk, which is process-global, so the gate
/// defending it is too. Threading an `Arc` through six signatures to reach the
/// same single byte would buy nothing and would put a pointer chase on the
/// per-packet path. `IngestShedGate::new` is `const`, so this needs no lazy
/// initialiser, no lock, and no `unsafe`.
///
/// One writer (the disk-pressure loop, once a minute at most), many readers
/// (the drain, per packet). That is the access pattern an atomic is for.
pub static INGEST_SHED: IngestShedGate = IngestShedGate::new();

/// How many QuestDB tables are currently latched as FALLING FURTHER BEHIND on
/// WAL apply.
///
/// Written once a minute by the WAL-suspension watcher (storage crate), read
/// once a minute by the disk-pressure loop (app crate). Two tasks that never
/// share a handle, so — exactly like [`INGEST_SHED`] one screen above — the
/// process-global atomic is the join rather than an `Arc` threaded through
/// signatures neither task has a reason to share.
///
/// # Why this exists at all
///
/// Every shed trigger before it measures the DISK: a fraction, a runway in
/// sessions, a self-measured time-to-full. All three are downstream of the
/// failure that actually happens first. On 2026-08-25 fourteen tables stopped
/// applying rows while the disk still looked survivable, and on 2026-09-08 the
/// apply lag climbed 50,370 -> 94,281 across a session that never dropped a
/// single tick and never fell below 405 GB free. Not one disk trigger could
/// have armed on either day, because on neither day was the disk the problem.
///
/// The failure is the same one both times: ILP keeps ACKing, rows keep
/// arriving, and they stop becoming QUERYABLE. Left alone it ends at a full
/// volume — which the disk triggers would finally catch, far too late to be
/// called a defence.
///
/// # Zero is the honest reading of "unknown"
///
/// The watcher publishes only after a poll it could parse; a probe that failed
/// leaves the previous value standing rather than writing a fabricated zero.
/// But the value at process start IS zero, and before the watcher's first poll
/// that zero means "not yet measured", not "healthy". It fails toward NOT
/// shedding, which is the same direction [`ShedLevel::from_u8`] fails on a
/// corrupt byte and for the same reason: capturing more than strictly needed
/// costs disk, capturing less costs ticks.
static WAL_APPLY_LAG_GROWING_TABLES: AtomicU32 = AtomicU32::new(0);

/// Publishes the WAL-apply-lag table count. Called by the watcher, once per
/// successful poll.
///
/// Saturates rather than wrapping: the tracker caps its map at 256 entries, so
/// this can never be reached in practice, and a wrap would turn "many tables
/// stuck" into "none" — the one direction that must be impossible.
pub fn publish_wal_apply_lag_growing(tables: usize) {
    let v = u32::try_from(tables).unwrap_or(u32::MAX);
    WAL_APPLY_LAG_GROWING_TABLES.store(v, Ordering::Relaxed);
}

/// The current count. One relaxed load, read once a minute by the shed loop.
#[must_use]
pub fn wal_apply_lag_growing() -> u32 {
    WAL_APPLY_LAG_GROWING_TABLES.load(Ordering::Relaxed)
}

/// "Not measured": no parsed poll yet, or the watcher's probe went blind.
pub const WAL_APPLY_LAG_UNKNOWN: u64 = u64::MAX;

/// The largest WAL apply lag (sequencer minus writer transactions) of any
/// table at the watcher's last parsed poll, and the count of suspended
/// tables. Operator Quote 31 (2026-10-21): the after-close work paces on the
/// SIZE of the backlog, not only on whether it is growing, and the box may
/// stop only once the backlog is back to zero. Unlike the growing count
/// above, the start value is [`WAL_APPLY_LAG_UNKNOWN`]: here "unknown" must
/// read as "not done", the direction that keeps the box up.
static WAL_APPLY_LAG_MAX: AtomicU64 = AtomicU64::new(WAL_APPLY_LAG_UNKNOWN);
static WAL_SUSPENDED_TABLES: AtomicU64 = AtomicU64::new(WAL_APPLY_LAG_UNKNOWN);

/// Publishes the largest apply lag and the suspended-table count. Called by
/// the watcher once per parsed poll; a negative lag (never seen) reads as 0.
pub fn publish_wal_apply_lag_max(max_lag: i64, suspended_tables: usize) {
    WAL_APPLY_LAG_MAX.store(u64::try_from(max_lag).unwrap_or(0), Ordering::Relaxed);
    let suspended = u64::try_from(suspended_tables).unwrap_or(WAL_APPLY_LAG_UNKNOWN);
    WAL_SUSPENDED_TABLES.store(suspended, Ordering::Relaxed);
    WAL_APPLY_LAG_PUBLISHED_AT_UNIX_SECS.store(unix_now_secs(), Ordering::Relaxed);
}

/// Marks both readings unknown. Called when the watcher's probe goes blind.
// TEST-EXEMPT: covered by test_publish_wal_apply_lag_max_reads_back_and_unknown_withdraws_it (one test owns these globals).
pub fn publish_wal_apply_lag_unknown() {
    WAL_APPLY_LAG_MAX.store(WAL_APPLY_LAG_UNKNOWN, Ordering::Relaxed);
    WAL_SUSPENDED_TABLES.store(WAL_APPLY_LAG_UNKNOWN, Ordering::Relaxed);
    WAL_APPLY_LAG_PUBLISHED_AT_UNIX_SECS.store(0, Ordering::Relaxed);
}

/// Wall-clock second (Unix) of the last [`publish_wal_apply_lag_max`], 0 when
/// none or withdrawn. The watcher keeps its last reading through up to four
/// failed polls before it goes blind, so a reader that must not show a stale
/// reading as current (the operator dashboard) checks this age. One store per
/// watcher poll (60 s), cold.
static WAL_APPLY_LAG_PUBLISHED_AT_UNIX_SECS: AtomicI64 = AtomicI64::new(0);

fn unix_now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// When the current apply-lag reading was published (Unix seconds), `None`
/// when there is none. O(1).
#[must_use]
pub fn wal_apply_lag_published_at_unix_secs() -> Option<i64> {
    let v = WAL_APPLY_LAG_PUBLISHED_AT_UNIX_SECS.load(Ordering::Relaxed);
    (v > 0).then_some(v)
}

/// The largest apply lag at the last parsed poll, `None` when unknown. O(1).
#[must_use]
pub fn wal_apply_lag_max() -> Option<u64> {
    let v = WAL_APPLY_LAG_MAX.load(Ordering::Relaxed);
    (v != WAL_APPLY_LAG_UNKNOWN).then_some(v)
}

/// Suspended tables at the last parsed poll, `None` when unknown. O(1).
#[must_use]
// TEST-EXEMPT: covered by test_publish_wal_apply_lag_max_reads_back_and_unknown_withdraws_it (one test owns these globals).
pub fn wal_suspended_tables() -> Option<u64> {
    let v = WAL_SUSPENDED_TABLES.load(Ordering::Relaxed);
    (v != WAL_APPLY_LAG_UNKNOWN).then_some(v)
}

/// The WAL-apply-lag half of [`decide_shed_level_all_signals`], in isolation.
///
/// # Why ONE level, and no escalation to [`ShedLevel::AllDepth`]
///
/// Escalating would need a SECOND threshold — some number of stuck tables at
/// which the wider cut is warranted — and this repository has never measured
/// what that number is. `WalLagTracker`'s own header refuses an absolute lag
/// threshold on exactly this ground: *"picking an absolute number without that
/// measurement is the exact failure this detector exists to correct."* Picking
/// an absolute TABLE COUNT is the same mistake wearing a different unit.
///
/// The obvious substitute — escalate once we are already shedding and tables
/// are still latched — does not work either, and it is worth writing down why
/// so nobody adds it later believing it is free. The latch is edge-triggered
/// and clears only when lag actually FALLS, so it stays set across the poll
/// after the shed. That rule would escalate to `AllDepth` within one minute of
/// every single arming, collapsing the two levels into one and dropping 96% of
/// depth rows on evidence that only ever justified 42%.
///
/// So this signal arms [`ShedLevel::InlineDepth`] and stops. That is the
/// deliberately cheap end of the ladder — 5 book levels riding inside each
/// tick packet, across the whole universe, on instruments the dedicated depth
/// sockets already cover far more deeply. `AllDepth` stays reachable by the
/// disk triggers, which is where an unrelieved apply backlog ends up anyway,
/// and those have measured thresholds behind them.
///
/// # The hysteresis is in the detector, not duplicated here
///
/// Every other trigger in this module carries its own restore band because it
/// reads a continuous quantity that can hover on a threshold. This one reads a
/// count that is already the output of a five-consecutive-poll growth latch
/// which clears only on a real fall — so a second band here would be a second
/// place for the two to disagree, which the runway trigger's own header calls
/// out as "two bugs to be found separately".
///
/// # Why this takes NO `current`, unlike every sibling in this module
///
/// ⚠ It took one on 2026-09-08, for a few hours, and that was a REAL DEFECT
/// found by an adversarial sweep of this very commit. The body was
/// `current.max(ShedLevel::InlineDepth)`, which looked like the same
/// never-de-escalate discipline the fractional and runway triggers use. It
/// is not. Those two READ `current` because they own restore BANDS — they
/// must know where they are to decide whether to hand a rung back. This one
/// has no restore band at all, so reading `current` bought nothing and cost
/// this:
///
/// The disk trigger can legitimately return `None` from `AllDepth` once the
/// volume recovers (`free_fraction >= RESTORE_INLINE_DEPTH_ABOVE_FREE`) —
/// which is exactly what the nightly archival reclaim produces. With
/// `current` folded in here, that became
/// `max(None, AllDepth.max(InlineDepth)) = AllDepth`, **permanently**, for as
/// long as any one table stayed lag-latched. The header above refuses to
/// escalate to `AllDepth` because it would drop 96% of depth rows on evidence
/// that justified 42% — and the ratchet reached that outcome anyway, through
/// the other door: not by escalating, but by making the disk's restore
/// unreachable.
///
/// Passing `current` was also REDUNDANT for its stated purpose. The caller
/// already composes `decide_shed_level_with_runway(current, ..)` into the same
/// `max`, so a shed the disk CURRENTLY warrants is carried there. All
/// `current` added here was memory of a shed the disk no longer wants.
///
/// So the contract is now structural rather than promised: with no `current`
/// in scope, this function cannot latch, and a future edit that wants it back
/// has to change the signature and answer this comment.
#[must_use]
fn decide_shed_level_by_apply_lag(growing_tables: u32) -> ShedLevel {
    if growing_tables == 0 {
        // Asks for nothing. Composed with `max`, so this can never UNDO a
        // shed another signal is holding — it simply declines to add one.
        return ShedLevel::None;
    }
    ShedLevel::InlineDepth
}

/// Converts the disk-pressure loop's percent-USED reading into the free
/// fraction this module decides on.
///
/// The loop measures used; every threshold here is expressed as free, because
/// "how much room is left" is the question shedding answers. Keeping the
/// conversion in one named function stops the two conventions being mixed at
/// a call site, which would invert every threshold silently.
///
/// `used_pct` is rounded UP by the probe, so this rounds free DOWN — the
/// conservative direction for a decision about running out of space.
#[must_use]
pub fn free_fraction_from_used_pct(used_pct: u8) -> f64 {
    let used = f64::from(used_pct.min(100));
    (100.0 - used) / 100.0
}

/// Decides the shed level from the current one and what the disk looks like.
///
/// `retention_at_floor` is whether the disk-pressure loop has already walked
/// retention to its minimum and has nothing left to reclaim. Shedding is
/// normally gated on it — reclaim first, shed second — with
/// [`SHED_REGARDLESS_BELOW_FREE`] as the escape hatch for a disk filling
/// faster than the ladder can be walked.
///
/// Restoring is NOT gated on retention: once space is comfortable again there
/// is no reason to keep dropping data, whatever the retention window is doing.
#[must_use]
pub fn decide_shed_level(
    current: ShedLevel,
    free_fraction: f64,
    retention_at_floor: bool,
) -> ShedLevel {
    // A non-finite or out-of-range measurement is not evidence. Hold the
    // current level rather than acting on a number that cannot be true —
    // shedding on garbage loses data, and restoring on garbage fills a disk.
    if !free_fraction.is_finite() || !(0.0..=1.0).contains(&free_fraction) {
        return current;
    }

    // Restore first, so a recovered disk cannot be re-shed in the same call
    // by a threshold it no longer meets.
    if free_fraction >= RESTORE_INLINE_DEPTH_ABOVE_FREE {
        return ShedLevel::None;
    }
    if free_fraction >= RESTORE_ALL_DEPTH_ABOVE_FREE && current == ShedLevel::AllDepth {
        return ShedLevel::InlineDepth;
    }

    let may_shed = retention_at_floor || free_fraction < SHED_REGARDLESS_BELOW_FREE;
    if !may_shed {
        return current;
    }

    if free_fraction < SHED_ALL_DEPTH_BELOW_FREE {
        return ShedLevel::AllDepth;
    }
    if free_fraction < SHED_INLINE_DEPTH_BELOW_FREE {
        // `max` so a call at this threshold can never DE-escalate a gate
        // already at AllDepth. De-escalation belongs to the restore
        // thresholds above, which have the hysteresis gap.
        return current.max(ShedLevel::InlineDepth);
    }
    current
}

// ---------------------------------------------------------------------------
// Runway trigger — the same decision measured in SESSIONS, not percentages
// ---------------------------------------------------------------------------

/// One session's disk burn, in bytes, or `0` to leave the runway trigger inert.
///
/// # Why a fraction is the wrong unit for this
///
/// Every threshold above is a fraction of the volume, and that is a trap this
/// system walked into on 2026-08-28. Measured that session:
///
/// | | |
/// |---|---:|
/// | free at open | 314 GB |
/// | free at close | 176 GB |
/// | burned | **138 GB** |
/// | free at close, as a fraction | **55%** |
/// | `SHED_INLINE_DEPTH_BELOW_FREE` | 15% |
///
/// So the box spent the day at 55% free and the shed gate never armed — while
/// the frame ring refused 508,598 times and the drain stalled behind ILP
/// timeouts. The gate was not wrong; it was measuring the wrong thing. Free
/// space as a FRACTION says how full the disk is. What decides whether the
/// next session survives is free space divided by what a session BURNS, and
/// those two numbers move independently.
///
/// The consequence is worse than a missed trigger. Grow the volume and every
/// fractional threshold moves FURTHER AWAY in bytes while the daily burn is
/// unchanged — so buying a bigger disk makes the safety net arm LATER. A net
/// that is disarmed by the most obvious remedy is not a net.
///
/// # Why it defaults to inert
///
/// `0` disables the runway trigger entirely, and that is the shipped default.
/// Turning it on changes what the box CAPTURES — depth would be shed on an
/// ordinary busy afternoon rather than only on a nearly-full disk — and that
/// is an operator decision about data, not a bug fix. The mechanism ships
/// ready; the number that arms it is config.
///
/// Set it to the MEASURED burn of a real session, not to an estimate. The
/// 2026-08-28 figure is 138 GB.
///
/// # ⚠ CORRECTED 2026-09-06 — the burn has MORE THAN DOUBLED since that figure
///
/// The 138 GB above is the 2026-08-28 measurement and is the number an operator
/// would arm this with. It is now **2.2× low**. Measured 2026-09-01 from
/// `tv_spill_dir_free_bytes`: the box booted at ~309.6 GB free and ended the
/// session at 2.4 GB — a burn of **~307 GB in one session**. The volume has
/// since grown 300 → 600 GB, so free at open is ~626.7 GB.
///
/// What that changes for whoever arms this:
///
/// | | at 138 GB (quoted) | at 307 GB (measured) |
/// |---|---:|---:|
/// | runway at open, 600 GB volume | 4.54 sessions | **2.04 sessions** |
/// | sheds INLINE depth below | 207 GB free | **460 GB free** |
/// | sheds ALL depth below | 138 GB free | **307 GB free** |
///
/// So at the real burn this arms **mid-session on an ordinary day** — inline
/// depth stops after ~166 GB is written, roughly early afternoon — where the
/// quoted figure implies it would barely arm at all. That is not an argument
/// against arming it; it is the argument for arming it with the RIGHT number,
/// because the decision the paragraph above calls an operator's is a different
/// decision at 307 than at 138.
///
/// It is also why the fractional bars did not save 2026-09-04: at 15%/8% of a
/// 600 GB volume they sit at 90/48 GB, i.e. after ~537 GB of a ~307 GB session
/// has been written — arithmetically unreachable before the disk is full. This
/// module's own header predicted exactly that: *"grow the volume and every
/// fractional bar moves FURTHER AWAY in bytes while the daily burn is
/// unchanged, so the most obvious remedy — a bigger disk — disarms the safety
/// net."* The volume then doubled.
///
/// **STILL INERT, deliberately.** Arming it remains the operator decision the
/// paragraph above describes, and this correction does not make it. What it
/// removes is the possibility of making that decision against a number that is
/// less than half the real one.
pub const SESSION_BURN_BYTES_DEFAULT: u64 = 0;

/// Sessions of runway below which inline depth stops being captured.
///
/// 1.5 rather than 1.0: at exactly one session of runway the disk fills at
/// close, which is too late to help. On 2026-08-28 a 1.5 bar sits at
/// ~207 GB free, which the box crossed at roughly 14:00 IST — the hour the
/// ring-full count first became significant (35,982, rising to 189,332 in the
/// hour after). Arming there trades the afternoon's inline depth for the
/// afternoon's ticks, which is the trade this module's doctrine already makes:
/// ticks are never shed, depth is.
pub const SHED_INLINE_DEPTH_BELOW_RUNWAY: f64 = 1.5;

/// Sessions of runway below which ALL depth stops being captured.
pub const SHED_ALL_DEPTH_BELOW_RUNWAY: f64 = 1.0;

/// Sessions of runway above which inline depth resumes.
///
/// Clear of the shed bar by a wide margin for the same reason the fractional
/// thresholds are: a single bar toggles every poll while the measurement
/// hovers, producing holes at both edges of every oscillation.
pub const RESTORE_INLINE_DEPTH_ABOVE_RUNWAY: f64 = 2.0;

/// Sessions of runway above which dedicated depth resumes.
pub const RESTORE_ALL_DEPTH_ABOVE_RUNWAY: f64 = 1.75;

/// How many more sessions this much free space can absorb.
///
/// `None` when the burn is unknown (`0`) or the arithmetic cannot be trusted,
/// which is the same thing as "do not act on this" — an unknown runway must
/// never shed and must never restore.
#[must_use]
pub fn runway_sessions(free_bytes: u64, session_burn_bytes: u64) -> Option<f64> {
    if session_burn_bytes == 0 {
        return None;
    }
    // Precision: an f64 holds every integer below 2^53, i.e. 9 PB of bytes.
    // A volume that large would break far more than this function.
    #[allow(clippy::cast_precision_loss)] // APPROVED: see the note above.
    let runway = free_bytes as f64 / session_burn_bytes as f64;
    runway.is_finite().then_some(runway)
}

/// [`decide_shed_level`], plus the runway trigger.
///
/// The two triggers are combined so the result is the MORE protective of the
/// two, never the less. That ordering is the whole safety argument: adding a
/// second trigger must not be able to make the gate quieter than it was, or a
/// change meant to catch more would silently catch less.
///
/// With `session_burn_bytes == 0` the runway half is inert and this returns
/// exactly what [`decide_shed_level`] returns — which is why enabling the
/// feature is a config change and not a code change.
///
/// # Restoring needs BOTH halves
///
/// Because the combination is a `max`, a restore only lands when the fraction
/// AND the runway both permit it. That is not a side effect worth tidying: a
/// comfortable percentage on a volume with half a session of runway left is
/// not comfortable, and restoring on the fraction alone would undo the runway
/// trigger on its very next poll.
#[must_use]
pub fn decide_shed_level_with_runway(
    current: ShedLevel,
    free_fraction: f64,
    free_bytes: u64,
    session_burn_bytes: u64,
    retention_at_floor: bool,
) -> ShedLevel {
    let by_fraction = decide_shed_level(current, free_fraction, retention_at_floor);

    let Some(runway) = runway_sessions(free_bytes, session_burn_bytes) else {
        return by_fraction;
    };

    by_fraction.max(decide_shed_level_by_runway(current, runway))
}

/// The runway half of [`decide_shed_level_with_runway`], in isolation.
///
/// Deliberately the same SHAPE as [`decide_shed_level`] — restore first, then
/// shed, with `max` on the middle rung so a call at that threshold can never
/// de-escalate a gate already at [`ShedLevel::AllDepth`]. Two triggers that
/// decided differently would be two bugs to be found separately; one shape,
/// reviewed once, is the point.
///
/// Two deliberate differences from the fractional path, each load-bearing:
///
/// 1. **No retention gate.** Retention cannot help here by construction: its
///    floor is one day, and one day IS one session's writes — so waiting for
///    retention to give up first would mean waiting for the disk to be full.
/// 2. **No escape hatch.** [`SHED_REGARDLESS_BELOW_FREE`] exists because a
///    fraction can fall faster than the retention ladder is walked. A runway
///    is already expressed in the unit that matters, so there is nothing for
///    an escape hatch to escape.
fn decide_shed_level_by_runway(current: ShedLevel, runway: f64) -> ShedLevel {
    // Restore first, so a recovered runway cannot be re-shed in the same call
    // by a threshold it no longer meets.
    if runway >= RESTORE_INLINE_DEPTH_ABOVE_RUNWAY {
        return ShedLevel::None;
    }
    if runway >= RESTORE_ALL_DEPTH_ABOVE_RUNWAY && current == ShedLevel::AllDepth {
        return ShedLevel::InlineDepth;
    }

    if runway < SHED_ALL_DEPTH_BELOW_RUNWAY {
        return ShedLevel::AllDepth;
    }
    if runway < SHED_INLINE_DEPTH_BELOW_RUNWAY {
        return current.max(ShedLevel::InlineDepth);
    }
    current
}

// ---------------------------------------------------------------------------
// Self-measured exhaustion — the box answers the question itself
// ---------------------------------------------------------------------------

/// Minimum observation window before a burn RATE is trusted.
///
/// Two hours, and the reason is that the early session is not representative:
/// the box boots at 08:30 and burns almost nothing until the feed opens at
/// 09:00, so a projection taken at 09:15 divides a real burn by a mostly-idle
/// elapsed time and reads far too slow. By 11:00 the rate is the session's
/// actual rate.
///
/// Erring long is the safe direction here: too short gives a wrong number,
/// too long merely delays the trigger to a point where the fractional gate is
/// still nowhere near arming anyway.
pub const MIN_BURN_OBSERVATION_SECS: u64 = 7_200;

/// A burn measurement is discarded above this rate.
///
/// 200 MB/s sustained is roughly 4.8 TB across a session — two orders of
/// magnitude above the measured 138 GB. A reading that large is not a fast
/// day, it is a bad measurement: a volume swap, a resize, a `df` on the wrong
/// mount, or a probe that read a different filesystem. Acting on it would shed
/// every order-book row on the strength of a number nobody could produce.
pub const MAX_PLAUSIBLE_BURN_BYTES_PER_SEC: u64 = 200_000_000;

/// Seconds until the volume is full at the observed burn rate, or `None` when
/// there is nothing trustworthy to say.
///
/// `None` — never a guess, and never a zero — for every one of:
///
/// * the observation window is too short ([`MIN_BURN_OBSERVATION_SECS`]);
/// * free space did NOT fall, so there is no burn to measure. This is the
///   normal case right after an archival pass reclaims space, and it must read
///   as "no measurement", never as "burning zero, infinite runway";
/// * the clock went backwards or stood still (an NTP step, a suspend);
/// * the rate exceeds [`MAX_PLAUSIBLE_BURN_BYTES_PER_SEC`].
///
/// O(1): two subtractions, a divide, three comparisons. No allocation.
#[must_use]
pub fn seconds_to_disk_full(
    anchor_free_bytes: u64,
    anchor_secs: u64,
    free_bytes_now: u64,
    secs_now: u64,
) -> Option<u64> {
    let elapsed = secs_now.checked_sub(anchor_secs)?;
    if elapsed < MIN_BURN_OBSERVATION_SECS {
        return None;
    }
    // `checked_sub` rather than `saturating_sub`: free space GROWING is a
    // different event from free space holding steady, and only the second is
    // "no burn". Both return None, but the distinction is why this is not a
    // saturating subtract that would silently call a 40 GB reclaim "zero
    // burn" and then divide by it.
    let burned = anchor_free_bytes.checked_sub(free_bytes_now)?;
    if burned == 0 {
        return None;
    }
    let rate = burned / elapsed;
    if rate == 0 || rate > MAX_PLAUSIBLE_BURN_BYTES_PER_SEC {
        return None;
    }
    Some(free_bytes_now / rate)
}

/// Pure calendar-aware capture-window countdown for IST `(date, secs_of_day_ist)`.
///
/// Uses the exchange calendar when present:
/// - On a day whose special/Muhurat session replaces ordinary hours
///   ([`TradingCalendar::own_session_secs`]), counts down to that session's end.
/// - On a regular weekday trading day, counts down to
///   [`crate::session_window::mcx_persist_end_secs_of_day_ist`] (`23:34 IST`
///   summer / `23:59 IST` winter, Choice B MCX close + arrival grace) so
///   burn-rate disk exhaustion protection stays armed across both NSE
///   (`09:00..15:45`) and MCX (`09:00..23:59`) live trading (extended if the
///   calendar also schedules an even later special session); on a weekend
///   `FullDay` trading day (e.g. Union Budget Saturday/Sunday, when US
///   COMEX/NYMEX is closed), caps at `TICK_PERSIST_END_SECS_OF_DAY_IST`
///   (`15:45 IST`).
/// - On a non-regular Muhurat trading day (weekend/holiday Diwali session),
///   counts down to the published Muhurat end, or
///   `MUHURAT_PERSIST_END_SECS_OF_DAY_IST` if times are not yet published.
/// - On a closed NSE holiday or regular weekend, returns `None` (no capture
///   session is active, so exhaustion projection is inert).
/// - When `calendar` is `None`, falls back to
///   [`crate::session_window::mcx_persist_end_secs_of_day_ist`].
///
/// Pure, O(1).
#[must_use]
pub fn seconds_left_in_capture_window_on(
    calendar: Option<&crate::trading_calendar::TradingCalendar>,
    date: chrono::NaiveDate,
    secs_of_day_ist: u32,
) -> Option<u32> {
    let Some(cal) = calendar else {
        return crate::market_hours::effective_session_persist_end_secs_ist(date)
            .checked_sub(secs_of_day_ist);
    };
    if let Some((_start, own_end)) = cal.own_session_secs(date) {
        return own_end.checked_sub(secs_of_day_ist);
    }
    if cal.is_trading_day(date) {
        let regular_end =
            if crate::market_hours::has_mcx_evening_session_on(date, true, false, false) {
                crate::session_window::mcx_persist_end_secs_of_day_ist(date)
            } else {
                crate::constants::TICK_PERSIST_END_SECS_OF_DAY_IST
            };
        let mut end = regular_end;
        if let Some((_start, special_end)) = cal.muhurat_session_secs(date) {
            end = end.max(special_end);
        }
        return end.checked_sub(secs_of_day_ist);
    }
    if cal.is_muhurat_trading_day(date) {
        return crate::constants::MUHURAT_PERSIST_END_SECS_OF_DAY_IST.checked_sub(secs_of_day_ist);
    }
    None
}

fn calendar_covers_capture_date(
    cal: &crate::trading_calendar::TradingCalendar,
    date: chrono::NaiveDate,
    secs_of_day_ist: u32,
) -> bool {
    cal.covers_year(date)
        || cal.is_muhurat_trading_day(date)
        || cal.special_window_in_force(date, secs_of_day_ist).is_some()
}

fn seconds_left_in_capture_window_at(utc_secs: i64, secs_of_day_ist: u32) -> Option<u32> {
    let today_ist = utc_secs
        .checked_add(crate::constants::IST_UTC_OFFSET_SECONDS_I64)
        .and_then(|s| chrono::DateTime::from_timestamp(s, 0))
        .map(|dt| dt.date_naive());
    let Some(date) = today_ist else {
        return crate::market_hours::effective_fallback_persist_end_secs_ist()
            .checked_sub(secs_of_day_ist);
    };
    let cal = crate::market_hours::installed_session_calendar()
        .filter(|c| calendar_covers_capture_date(c, date, secs_of_day_ist));
    seconds_left_in_capture_window_on(cal, date, secs_of_day_ist)
}

/// Seconds left in the capture window, or `None` once it has closed (or on a
/// closed holiday/weekend when a calendar covering the current year is installed).
///
/// The window covers the full Choice B trading day — up to
/// [`crate::session_window::mcx_persist_end_secs_of_day_ist`] (`23:34 IST`
/// summer / `23:59 IST` winter) on regular trading days, or the calendar's
/// Muhurat/special session window on special days. Burn happens while the feed
/// is up; once the session closes there is nothing left to protect against.
#[must_use]
pub fn seconds_left_in_capture_window(secs_of_day_ist: u32) -> Option<u32> {
    seconds_left_in_capture_window_at(chrono::Utc::now().timestamp(), secs_of_day_ist)
}

/// Will the disk outlast the session? The whole decision, in one comparison.
///
/// Reuses the [`SHED_INLINE_DEPTH_BELOW_RUNWAY`] family verbatim rather than
/// introducing a second set of ratios: "1.5 sessions of runway" and "1.5x the
/// time left in this session" are the same statement, and two sets of numbers
/// meaning the same thing is how they drift apart.
///
/// Same SHAPE as [`decide_shed_level`] — restore first, then shed, `max` on
/// the middle rung so a call at that threshold can never de-escalate a gate
/// already at [`ShedLevel::AllDepth`].
#[must_use]
pub fn decide_shed_level_by_exhaustion(
    current: ShedLevel,
    secs_to_full: u64,
    secs_left_in_window: u32,
) -> ShedLevel {
    let left = f64::from(secs_left_in_window);
    if left <= 0.0 {
        // The window is closed; nothing is burning. Hold — restoring belongs
        // to the free-space measurement, which is evidence about the disk
        // rather than about the clock.
        return current;
    }
    // Precision: both values are seconds within a day, far below 2^53.
    #[allow(clippy::cast_precision_loss)] // APPROVED: see above.
    let ratio = secs_to_full as f64 / left;

    if ratio >= RESTORE_INLINE_DEPTH_ABOVE_RUNWAY {
        return ShedLevel::None;
    }
    if ratio >= RESTORE_ALL_DEPTH_ABOVE_RUNWAY && current == ShedLevel::AllDepth {
        return ShedLevel::InlineDepth;
    }
    if ratio < SHED_ALL_DEPTH_BELOW_RUNWAY {
        return ShedLevel::AllDepth;
    }
    if ratio < SHED_INLINE_DEPTH_BELOW_RUNWAY {
        return current.max(ShedLevel::InlineDepth);
    }
    current
}

/// Per-signal hysteresis state for [`decide_shed_level_all_signals_tracked`].
///
/// Tracking each signal's hysteresis level independently prevents a transient
/// trigger on one signal (for instance WAL apply lag climbing to `InlineDepth`
/// while free space sits in the `[15%, 28%)` hysteresis band) from permanently
/// latching another signal after the triggering condition has cleared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShedSignalState {
    /// Level currently held by the free-fraction hysteresis gate.
    pub by_fraction: ShedLevel,
    /// Level currently held by the configured session-runway hysteresis gate.
    pub by_runway: ShedLevel,
    /// Level currently held by the self-measured exhaustion hysteresis gate.
    pub by_exhaustion: ShedLevel,
    /// Level currently requested by the WAL apply-lag signal.
    pub by_apply_lag: ShedLevel,
}

impl Default for ShedSignalState {
    fn default() -> Self {
        Self {
            by_fraction: ShedLevel::None,
            by_runway: ShedLevel::None,
            by_exhaustion: ShedLevel::None,
            by_apply_lag: ShedLevel::None,
        }
    }
}

impl ShedSignalState {
    /// Combined effective shed level across all four independent signals. O(1).
    #[must_use]
    pub fn effective(self) -> ShedLevel {
        self.by_fraction
            .max(self.by_runway)
            .max(self.by_exhaustion)
            .max(self.by_apply_lag)
    }
}

/// Stateful, cross-signal-latch-free version of [`decide_shed_level_all_signals`].
///
/// Updates each of the four signals' hysteresis levels independently inside
/// `state` and returns `(effective_level, secs_to_disk_full, runway_sessions)`
/// so callers publish the exact diagnostics that drove the decision without
/// duplicating the arithmetic.
///
/// Passing `free_bytes: None` (a reading without raw byte counts) never feeds a
/// synthetic `0` into `runway_sessions` or `seconds_to_disk_full`: both
/// byte-based signals hold their current state rather than false-shedding.
#[must_use]
#[allow(clippy::too_many_arguments)] // APPROVED: stateful counterpart of decide_shed_level_all_signals
pub fn decide_shed_level_all_signals_tracked(
    state: &mut ShedSignalState,
    free_fraction: f64,
    free_bytes: Option<u64>,
    session_burn_bytes: u64,
    retention_at_floor: bool,
    anchor: Option<(u64, u64)>,
    secs_now: u64,
    secs_of_day_ist: u32,
    wal_lag_growing_tables: u32,
) -> (ShedLevel, Option<u64>, Option<f64>) {
    state.by_fraction = decide_shed_level(state.by_fraction, free_fraction, retention_at_floor);

    let runway = free_bytes.and_then(|bytes| runway_sessions(bytes, session_burn_bytes));
    if let Some(r) = runway {
        state.by_runway = decide_shed_level_by_runway(state.by_runway, r);
    } else if session_burn_bytes == 0 {
        state.by_runway = ShedLevel::None;
    }

    let secs_to_full = free_bytes.and_then(|bytes| {
        anchor.and_then(|(af, asec)| seconds_to_disk_full(af, asec, bytes, secs_now))
    });
    let left_in_window = seconds_left_in_capture_window(secs_of_day_ist);
    match (secs_to_full, left_in_window) {
        (_, None) | (_, Some(0)) => {
            // Capture window closed (or non-session holiday/weekend): clear
            // exhaustion so a prior session's burn rate cannot latch across close.
            state.by_exhaustion = ShedLevel::None;
        }
        (Some(stf), Some(left)) => {
            state.by_exhaustion = decide_shed_level_by_exhaustion(state.by_exhaustion, stf, left);
        }
        (None, Some(_)) => {
            // Inside an active capture window with no measurable burn rate:
            // hold on a blind byte reading (`free_bytes == None`), backward
            // clock, immature anchor (`elapsed < MIN_BURN_OBSERVATION_SECS`),
            // or implausible spike; clear ONLY on verified non-burning once
            // the observation window has matured without cross-signal gating
            // on `free_fraction` (fractional headroom is tracked independently
            // in `state.by_fraction`).
            if let (Some(bytes), Some((af, asec))) = (free_bytes, anchor)
                && let Some(elapsed) = secs_now.checked_sub(asec)
                && elapsed >= MIN_BURN_OBSERVATION_SECS
                && af.saturating_sub(bytes) / elapsed == 0
            {
                state.by_exhaustion = ShedLevel::None;
            }
        }
    }

    state.by_apply_lag = decide_shed_level_by_apply_lag(wal_lag_growing_tables);

    (state.effective(), secs_to_full, runway)
}

/// The full decision: fractional gate, configured runway, and the box's own
/// measurement, combined as the MOST protective of the three.
///
/// # Why this needs no number from an operator
///
/// `ingest_shed`'s founding directive (2026-08-19) is that the box must manage
/// itself *"on a fixed instance, with no human in the loop"*. A trigger that
/// requires someone to measure a session and type the figure in is a human in
/// the loop, and it goes stale the moment the subscribed universe changes.
/// Measuring its own burn is the version of this feature that actually honours
/// that directive.
///
/// # The asymmetry, stated because it is the whole justification
///
/// A false shed costs order-book depth for a while, reversibly, on data that
/// has no live reader. A false NON-shed costs ticks — permanently, upstream,
/// where no counter of ours can even see them. Those are not comparable, so
/// this errs toward shedding.
#[must_use]
#[allow(clippy::too_many_arguments)] // APPROVED: four independent measurements
// WIRING-EXEMPT: stateless compatibility wrapper; production loop calls decide_shed_level_all_signals_tracked.
pub fn decide_shed_level_all_signals(
    current: ShedLevel,
    free_fraction: f64,
    free_bytes: u64,
    session_burn_bytes: u64,
    retention_at_floor: bool,
    anchor: Option<(u64, u64)>,
    secs_now: u64,
    secs_of_day_ist: u32,
    wal_lag_growing_tables: u32,
) -> ShedLevel {
    // The WAL-apply signal is folded HERE, into the value every early return
    // below hands back — not at the bottom beside the exhaustion signal.
    //
    // That placement is load-bearing. The three `return by_configured` paths
    // below all mean "the self-measured exhaustion trigger has nothing to say
    // yet": no anchor, no derivable burn rate, or outside the capture window.
    // Not one of them is a reason to ignore a database that has stopped
    // keeping up — and the first two are the NORMAL state for the opening
    // minutes of a session, which is exactly when apply lag starts climbing.
    // Folding at the bottom would have let all three skip it silently, which
    // is the shape of bug this file's own header calls a false NON-shed.
    let by_configured = decide_shed_level_with_runway(
        current,
        free_fraction,
        free_bytes,
        session_burn_bytes,
        retention_at_floor,
    )
    .max(decide_shed_level_by_apply_lag(wal_lag_growing_tables));

    let Some((anchor_free, anchor_secs)) = anchor else {
        return by_configured;
    };
    let Some(secs_to_full) = seconds_to_disk_full(anchor_free, anchor_secs, free_bytes, secs_now)
    else {
        return by_configured;
    };
    let Some(left) = seconds_left_in_capture_window(secs_of_day_ist) else {
        return by_configured;
    };

    by_configured.max(decide_shed_level_by_exhaustion(current, secs_to_full, left))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shed_level_from_u8_reads_a_corrupt_byte_as_capturing_everything() {
        assert_eq!(ShedLevel::from_u8(0), ShedLevel::None);
        assert_eq!(ShedLevel::from_u8(1), ShedLevel::InlineDepth);
        assert_eq!(ShedLevel::from_u8(2), ShedLevel::AllDepth);
        // A corrupt gate must fail toward CAPTURING, never toward dropping —
        // a byte nobody wrote must not silently stop the order book.
        assert_eq!(ShedLevel::from_u8(3), ShedLevel::None);
        assert_eq!(ShedLevel::from_u8(255), ShedLevel::None);
    }

    #[test]
    fn allows_ticks_is_true_at_every_level_that_exists() {
        // The guarantee that makes shedding acceptable at all. If a future
        // level ever sheds ticks, this test is where it has to be argued.
        for level in [ShedLevel::None, ShedLevel::InlineDepth, ShedLevel::AllDepth] {
            assert!(level.allows_ticks(), "{level:?} must never shed ticks");
        }
    }

    #[test]
    fn allows_inline_depth_goes_first_because_it_is_widest_and_most_redundant() {
        assert!(ShedLevel::None.allows_inline_depth());
        // The FIRST thing shed: 10 rows per packet across the whole universe,
        // on instruments the dedicated feeds already cover more deeply.
        assert!(!ShedLevel::InlineDepth.allows_inline_depth());
        assert!(!ShedLevel::AllDepth.allows_inline_depth());
    }

    #[test]
    fn allows_dedicated_depth_survives_the_first_level_and_dies_at_the_second() {
        assert!(ShedLevel::None.allows_dedicated_depth());
        // Narrow (255 instruments) and deep, so it is the LAST order-book
        // data worth keeping — it must still be captured at the level that
        // sheds inline depth, or the escalation order has inverted.
        assert!(ShedLevel::InlineDepth.allows_dedicated_depth());
        assert!(!ShedLevel::AllDepth.allows_dedicated_depth());
    }

    #[test]
    fn decide_shed_level_does_nothing_while_retention_can_still_reclaim() {
        // Reclaim first, shed second. At 10% free with retention still able
        // to give, deleting old data is the better lever and this must not
        // pre-empt it.
        assert_eq!(
            decide_shed_level(ShedLevel::None, 0.10, false),
            ShedLevel::None
        );
    }

    #[test]
    fn decide_shed_level_sheds_once_retention_has_nothing_left() {
        assert_eq!(
            decide_shed_level(ShedLevel::None, 0.10, true),
            ShedLevel::InlineDepth
        );
        assert_eq!(
            decide_shed_level(ShedLevel::InlineDepth, 0.05, true),
            ShedLevel::AllDepth
        );
    }

    #[test]
    fn decide_shed_level_sheds_regardless_when_the_disk_is_nearly_gone() {
        // The escape hatch: a disk filling faster than the retention ladder
        // can be walked leaves no time to be polite about ordering.
        assert_eq!(
            decide_shed_level(ShedLevel::None, 0.03, false),
            ShedLevel::AllDepth
        );
    }

    #[test]
    fn decide_shed_level_restores_in_reverse_order_with_a_gap() {
        // Dedicated depth comes back first, inline second — the reverse of
        // the shed order, so the narrow deep data returns before the wide
        // redundant data.
        assert_eq!(
            decide_shed_level(ShedLevel::AllDepth, 0.20, true),
            ShedLevel::InlineDepth
        );
        assert_eq!(
            decide_shed_level(ShedLevel::InlineDepth, 0.30, true),
            ShedLevel::None
        );
    }

    #[test]
    fn decide_shed_level_restores_even_while_retention_is_still_at_its_floor() {
        // Retention gates SHEDDING, not restoring. Once space is comfortable
        // there is no reason to keep dropping data, whatever the window is
        // doing.
        assert_eq!(
            decide_shed_level(ShedLevel::AllDepth, 0.50, true),
            ShedLevel::None
        );
    }

    #[test]
    fn decide_shed_level_does_not_flap_across_a_single_threshold() {
        // The property the two threshold sets exist for. Walk free space
        // slowly up and down through the shed band; the level must change at
        // most once per direction, never oscillate.
        let mut level = ShedLevel::None;
        let mut transitions = 0;
        // Fall from comfortable to critical.
        for step in 0..=40 {
            let free = 0.40 - f64::from(step) * 0.01;
            let next = decide_shed_level(level, free, true);
            if next != level {
                transitions += 1;
                level = next;
            }
        }
        assert_eq!(level, ShedLevel::AllDepth);
        assert_eq!(transitions, 2, "None -> InlineDepth -> AllDepth, no more");

        // And back up.
        transitions = 0;
        for step in 0..=40 {
            let free = f64::from(step) * 0.01;
            let next = decide_shed_level(level, free, true);
            if next != level {
                transitions += 1;
                level = next;
            }
        }
        assert_eq!(level, ShedLevel::None);
        assert_eq!(transitions, 2, "AllDepth -> InlineDepth -> None, no more");
    }

    #[test]
    fn decide_shed_level_never_de_escalates_inside_the_shed_band() {
        // Between the shed thresholds and the restore thresholds the level
        // must HOLD. A call at 0.10 with the gate already at AllDepth must
        // not drop it back to InlineDepth — that is what the restore band is
        // for, and doing it here would reopen the flapping this design closes.
        assert_eq!(
            decide_shed_level(ShedLevel::AllDepth, 0.10, true),
            ShedLevel::AllDepth
        );
        assert_eq!(
            decide_shed_level(ShedLevel::AllDepth, 0.16, true),
            ShedLevel::AllDepth
        );
    }

    #[test]
    fn decide_shed_level_holds_on_a_measurement_that_cannot_be_true() {
        // Shedding on garbage loses data; restoring on garbage fills a disk.
        // Holding does neither.
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -0.5, 1.5] {
            assert_eq!(
                decide_shed_level(ShedLevel::InlineDepth, bad, true),
                ShedLevel::InlineDepth,
                "free_fraction {bad} must not move the level"
            );
            assert_eq!(
                decide_shed_level(ShedLevel::None, bad, true),
                ShedLevel::None
            );
        }
    }

    #[test]
    #[allow(clippy::assertions_on_constants)] // APPROVED: this guard pins a relation between compile-time constants and is meant to fail when one is edited.
    fn the_thresholds_leave_a_real_gap_in_both_directions() {
        // If a shed threshold ever met or crossed its restore partner, the
        // hysteresis is gone and the level chatters every poll.
        assert!(
            RESTORE_ALL_DEPTH_ABOVE_FREE > SHED_ALL_DEPTH_BELOW_FREE,
            "dedicated depth would chatter"
        );
        assert!(
            RESTORE_INLINE_DEPTH_ABOVE_FREE > SHED_INLINE_DEPTH_BELOW_FREE,
            "inline depth would chatter"
        );
        assert!(
            SHED_ALL_DEPTH_BELOW_FREE < SHED_INLINE_DEPTH_BELOW_FREE,
            "all-depth must shed at a TIGHTER disk than inline, or the \
             escalation order inverts"
        );
        assert!(
            SHED_REGARDLESS_BELOW_FREE < SHED_ALL_DEPTH_BELOW_FREE,
            "the escape hatch must be the last threshold, not the first"
        );
    }

    #[test]
    fn level_and_set_round_trip_and_report_only_real_edges() {
        let gate = IngestShedGate::new();
        assert_eq!(gate.level(), ShedLevel::None);
        assert!(gate.allows_inline_depth());
        assert!(gate.allows_dedicated_depth());

        assert!(gate.set(ShedLevel::InlineDepth), "a change is an edge");
        assert!(
            !gate.set(ShedLevel::InlineDepth),
            "setting the same level twice is NOT an edge — otherwise the \
             pressure loop logs the same line every minute for hours"
        );
        assert_eq!(gate.level(), ShedLevel::InlineDepth);
        assert!(!gate.allows_inline_depth());
        assert!(gate.allows_dedicated_depth());

        assert!(gate.set(ShedLevel::AllDepth));
        assert!(!gate.allows_dedicated_depth());
        assert!(gate.set(ShedLevel::None));
        assert!(gate.allows_inline_depth());
    }

    #[test]
    fn as_str_labels_are_static_so_a_metric_label_does_not_allocate() {
        // A `metrics!` macro given a non-literal String label takes its
        // ALLOCATING arm — the exact bug that cost ~36M allocations/hour in
        // `record_ws_lag`. These are `&'static str` by construction.
        let labels: [&'static str; 3] = [
            ShedLevel::None.as_str(),
            ShedLevel::InlineDepth.as_str(),
            ShedLevel::AllDepth.as_str(),
        ];
        assert_eq!(labels, ["none", "inline_depth", "all_depth"]);
    }

    #[test]
    fn free_fraction_from_used_pct_maps_the_probes_units_onto_this_modules() {
        assert!((free_fraction_from_used_pct(0) - 1.0).abs() < f64::EPSILON);
        assert!((free_fraction_from_used_pct(100) - 0.0).abs() < f64::EPSILON);
        assert!((free_fraction_from_used_pct(75) - 0.25).abs() < 1e-12);
        // The probe cannot report above 100, but an impossible reading must
        // clamp rather than produce a NEGATIVE free fraction, which
        // `decide_shed_level` would then reject as garbage and hold on —
        // silently declining to shed on the fullest possible disk.
        assert!((free_fraction_from_used_pct(255) - 0.0).abs() < f64::EPSILON);
    }

    #[test]
    fn free_fraction_from_used_pct_lands_on_the_right_side_of_every_threshold() {
        // The conversion and the thresholds have to agree, or the loop sheds
        // at a disk level nobody chose. Walk the real percentages.
        assert_eq!(
            decide_shed_level(ShedLevel::None, free_fraction_from_used_pct(80), true),
            ShedLevel::None,
            "20% free is above the inline shed threshold"
        );
        assert_eq!(
            decide_shed_level(ShedLevel::None, free_fraction_from_used_pct(90), true),
            ShedLevel::InlineDepth,
            "10% free sheds inline depth"
        );
        assert_eq!(
            decide_shed_level(
                ShedLevel::InlineDepth,
                free_fraction_from_used_pct(95),
                true
            ),
            ShedLevel::AllDepth,
            "5% free sheds all depth"
        );
        assert_eq!(
            decide_shed_level(ShedLevel::AllDepth, free_fraction_from_used_pct(70), true),
            ShedLevel::None,
            "30% free restores everything"
        );
    }

    #[test]
    fn ingest_shed_static_starts_open_and_round_trips() {
        // The process-global gate the drain reads. It must START capturing —
        // a gate that defaulted to shedding would drop depth on every boot
        // until the first pressure poll ran.
        assert_eq!(INGEST_SHED.level(), ShedLevel::None);
        assert!(INGEST_SHED.allows_inline_depth());
        assert!(INGEST_SHED.allows_dedicated_depth());

        INGEST_SHED.set(ShedLevel::AllDepth);
        assert!(!INGEST_SHED.allows_dedicated_depth());
        // Restore it: this static is shared by every test in the binary, so
        // leaving it shed would be a cross-test dependency.
        INGEST_SHED.set(ShedLevel::None);
        assert!(INGEST_SHED.allows_inline_depth());
    }

    // -----------------------------------------------------------------------
    // Runway trigger
    // -----------------------------------------------------------------------

    /// The measured 2026-08-28 session: 138 GB burned between open and close.
    const BURN_2026_08_28: u64 = 148_000_000_000;

    #[test]
    fn runway_is_none_when_the_burn_is_unknown() {
        // Zero is the shipped default and it means "nobody has measured this
        // box yet". An unmeasured burn must never shed and must never
        // restore — acting on a number nobody supplied is how a safety net
        // becomes a data-loss mechanism.
        assert_eq!(runway_sessions(200_000_000_000, 0), None);
    }

    #[test]
    fn runway_divides_free_space_by_one_session_of_writes() {
        // 296 GB of free space against a 148 GB session is exactly 2.
        let runway = runway_sessions(296_000_000_000, BURN_2026_08_28)
            .expect("a measured burn has a runway");
        assert!(
            (runway - 2.0).abs() < 1e-9,
            "expected 2 sessions of runway, got {runway}"
        );
    }

    #[test]
    fn a_zero_burn_makes_the_runway_path_byte_identical_to_the_fraction_path() {
        // This is the shipped configuration, so it is the case that must be
        // provably inert: turning the feature ON is an operator decision, and
        // until they take it the new code path may not change one verdict.
        for &current in &[ShedLevel::None, ShedLevel::InlineDepth, ShedLevel::AllDepth] {
            for &free_fraction in &[0.0, 0.03, 0.05, 0.10, 0.15, 0.20, 0.28, 0.55, 1.0] {
                for &at_floor in &[false, true] {
                    // Free bytes deliberately varied too: with a zero burn it
                    // must not matter what they are.
                    for &free_bytes in &[0_u64, 1, 200_000_000_000] {
                        assert_eq!(
                            decide_shed_level_with_runway(
                                current,
                                free_fraction,
                                free_bytes,
                                0,
                                at_floor,
                            ),
                            decide_shed_level(current, free_fraction, at_floor),
                            "runway path drifted from the fraction path at \
                             current={current:?} free_fraction={free_fraction} \
                             free_bytes={free_bytes} at_floor={at_floor}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn the_2026_08_28_session_sheds_on_runway_where_the_fraction_never_armed() {
        // The whole reason this trigger exists. That session closed at 176 GB
        // free — 55% of the volume, nowhere near the 15% fractional bar — yet
        // barely one session of writes from a full disk.
        let free_at_close = 176_000_000_000;
        let fraction_at_close = 0.55;

        assert_eq!(
            decide_shed_level(ShedLevel::None, fraction_at_close, true),
            ShedLevel::None,
            "the fractional gate did not arm that day; if this ever changes, \
             the premise of the runway trigger has changed with it"
        );

        assert_eq!(
            decide_shed_level_with_runway(
                ShedLevel::None,
                fraction_at_close,
                free_at_close,
                BURN_2026_08_28,
                true,
            ),
            ShedLevel::InlineDepth,
            "1.19 sessions of runway must shed inline depth"
        );
    }

    #[test]
    fn under_one_session_of_runway_sheds_every_order_book_row() {
        // 74 GB against a 148 GB session: half a session left. Ticks still
        // survive — there is no level that stops them, which is the doctrine
        // this module opens with.
        let level = decide_shed_level_with_runway(
            ShedLevel::None,
            0.30,
            74_000_000_000,
            BURN_2026_08_28,
            false,
        );
        assert_eq!(level, ShedLevel::AllDepth);
        assert!(level.allows_ticks(), "ticks are never shed, at any level");
    }

    #[test]
    fn runway_sheds_without_waiting_for_retention_to_give_up() {
        // The fractional path is gated on `retention_at_floor` — reclaim
        // first, shed second. The runway path deliberately is not: retention's
        // floor is one day, and one day IS one session's writes, so waiting
        // for it would mean waiting for the disk to be full.
        assert_eq!(
            decide_shed_level_with_runway(
                ShedLevel::None,
                0.40,
                74_000_000_000,
                BURN_2026_08_28,
                false, // retention has NOT bottomed out
            ),
            ShedLevel::AllDepth
        );
    }

    #[test]
    fn a_comfortable_percentage_cannot_restore_while_the_runway_is_short() {
        // 55% free reads as a healthy disk to the fractional path, which would
        // restore all the way to None. Half a session of runway says otherwise,
        // and the more protective of the two wins.
        assert_eq!(
            decide_shed_level_with_runway(
                ShedLevel::AllDepth,
                0.55,
                74_000_000_000,
                BURN_2026_08_28,
                true,
            ),
            ShedLevel::AllDepth
        );
    }

    #[test]
    fn runway_restores_in_reverse_order_with_a_gap() {
        // 1.8 sessions: past the 1.75 bar that returns dedicated depth, short
        // of the 2.0 bar that returns inline depth. A partial restore.
        assert_eq!(
            decide_shed_level_with_runway(
                ShedLevel::AllDepth,
                0.55,
                266_400_000_000, // 1.8 sessions
                BURN_2026_08_28,
                true,
            ),
            ShedLevel::InlineDepth
        );

        // 2.1 sessions clears both bars, so everything comes back.
        assert_eq!(
            decide_shed_level_with_runway(
                ShedLevel::InlineDepth,
                0.55,
                310_800_000_000,
                BURN_2026_08_28,
                true,
            ),
            ShedLevel::None
        );
    }

    #[test]
    fn a_short_runway_cannot_be_dragged_down_by_a_healthy_fraction() {
        // The `max` combination, stated as a property: adding the runway
        // trigger may only ever make the gate MORE protective. If this can
        // fail, a change meant to catch more is silently catching less.
        for &current in &[ShedLevel::None, ShedLevel::InlineDepth, ShedLevel::AllDepth] {
            for &free_fraction in &[0.0, 0.05, 0.10, 0.20, 0.55, 1.0] {
                for &at_floor in &[false, true] {
                    for &free_bytes in &[0_u64, 74_000_000_000, 296_000_000_000] {
                        let with = decide_shed_level_with_runway(
                            current,
                            free_fraction,
                            free_bytes,
                            BURN_2026_08_28,
                            at_floor,
                        );
                        let without = decide_shed_level(current, free_fraction, at_floor);
                        assert!(
                            with >= without,
                            "runway made the gate QUIETER at current={current:?} \
                             free_fraction={free_fraction} free_bytes={free_bytes} \
                             at_floor={at_floor}: {with:?} < {without:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn an_empty_volume_with_a_measured_burn_restores_everything() {
        // The far end: nothing shed, nothing to shed, and the runway trigger
        // must not invent a reason to act.
        assert_eq!(
            decide_shed_level_with_runway(ShedLevel::None, 1.0, u64::MAX, BURN_2026_08_28, false),
            ShedLevel::None
        );
    }

    #[test]
    fn a_garbage_fraction_still_holds_even_with_a_healthy_runway() {
        // `decide_shed_level` refuses to act on a non-finite measurement. The
        // runway half must not launder that refusal into a restore.
        assert_eq!(
            decide_shed_level_with_runway(
                ShedLevel::AllDepth,
                f64::NAN,
                296_000_000_000,
                BURN_2026_08_28,
                true,
            ),
            ShedLevel::AllDepth,
            "a NaN fraction must not restore a shed gate"
        );
    }

    // -----------------------------------------------------------------------
    // Self-measured exhaustion — every way the measurement can be wrong
    // -----------------------------------------------------------------------

    const H: u64 = 3_600;
    /// 138 GB across the 24,000 s capture window = 5.75 MB/s.
    const RATE_2026_08_28: u64 = 5_750_000;

    #[test]
    fn a_short_observation_window_is_not_a_measurement() {
        // The box boots at 08:30 and burns almost nothing until the feed opens
        // at 09:00. A projection taken early divides a real burn by a mostly
        // idle elapsed time and reads far too slow.
        for elapsed in [0, 1, 60, MIN_BURN_OBSERVATION_SECS - 1] {
            assert_eq!(
                seconds_to_disk_full(300_000_000_000, 0, 200_000_000_000, elapsed),
                None,
                "trusted a {elapsed}s window"
            );
        }
        // At the boundary it becomes a measurement.
        assert!(
            seconds_to_disk_full(
                300_000_000_000,
                0,
                200_000_000_000,
                MIN_BURN_OBSERVATION_SECS
            )
            .is_some()
        );
    }

    #[test]
    fn free_space_growing_is_no_measurement_never_infinite_runway() {
        // The normal state right after an archival pass reclaims space. The
        // dangerous reading is "burned 0 bytes, therefore the disk lasts
        // forever" — which would RESTORE every depth feed at the exact moment
        // the archiver proved the disk was under pressure.
        assert_eq!(
            seconds_to_disk_full(200_000_000_000, 0, 260_000_000_000, 4 * H),
            None,
            "a 60 GB reclaim must read as no-measurement, not as zero burn"
        );
        // Dead flat is also no measurement.
        assert_eq!(
            seconds_to_disk_full(200_000_000_000, 0, 200_000_000_000, 4 * H),
            None
        );
    }

    #[test]
    fn a_clock_that_moves_backward_or_stands_still_yields_nothing() {
        // An NTP step, a VM suspend/resume, a container clock skew.
        assert_eq!(
            seconds_to_disk_full(300_000_000_000, 10 * H, 200_000_000_000, 4 * H),
            None,
            "negative elapsed must not underflow into a huge window"
        );
        assert_eq!(
            seconds_to_disk_full(300_000_000_000, 4 * H, 200_000_000_000, 4 * H),
            None
        );
    }

    #[test]
    fn an_impossible_burn_rate_is_discarded_not_acted_on() {
        // A volume swap, a resize, a probe that read a different mount. 500 GB
        // vanishing in two hours is ~69 MB/s... plausible. 5 PB is not.
        assert_eq!(
            seconds_to_disk_full(u64::MAX, 0, 1_000, 2 * H),
            None,
            "an absurd rate must be refused — acting on it sheds everything"
        );
        // Just under the ceiling still measures.
        let just_under = MAX_PLAUSIBLE_BURN_BYTES_PER_SEC * 2 * H - 1;
        assert!(seconds_to_disk_full(just_under + 1_000, 0, 1_000, 2 * H).is_some());
    }

    fn today_mcx_persist_end() -> u32 {
        let today_ist = chrono::Utc::now()
            .timestamp()
            .checked_add(crate::constants::IST_UTC_OFFSET_SECONDS_I64)
            .and_then(|s| chrono::DateTime::from_timestamp(s, 0))
            .map(|dt| dt.date_naive())
            .expect("valid IST date");
        crate::session_window::mcx_persist_end_secs_of_day_ist(today_ist)
    }

    #[test]
    fn the_2026_08_28_session_is_caught_before_the_disk_fills() {
        // Under Choice B MCX persist close (23:34 IST summer / 23:59 IST winter),
        // at 11:00 IST there are ~45,240..46,740 s of capture window remaining.
        // A 500 GB volume at open burning 5.75 MB/s (~79,756 s to full, >1.7x
        // remaining window) comfortably outlasts the full NSE+MCX day -> None.
        let free_at_11_ample = 500_000_000_000 - (RATE_2026_08_28 * 2 * H);
        let to_full_ample = seconds_to_disk_full(500_000_000_000, 0, free_at_11_ample, 2 * H)
            .expect("a two-hour window is a measurement");
        let left = seconds_left_in_capture_window(39_600).expect("11:00 is inside the window");
        assert_eq!(
            decide_shed_level_by_exhaustion(ShedLevel::None, to_full_ample, left),
            ShedLevel::None,
            "a disk that comfortably outlasts the NSE+MCX session must not shed"
        );

        // 314 GB at open burning 5.75 MB/s (~47,478 s to full) sits inside the
        // [1.0, 1.5) margin against the full NSE+MCX day -> sheds InlineDepth.
        let free_at_11_mid = 314_000_000_000 - (RATE_2026_08_28 * 2 * H);
        let to_full_mid = seconds_to_disk_full(314_000_000_000, 0, free_at_11_mid, 2 * H)
            .expect("a two-hour window is a measurement");
        assert_eq!(
            decide_shed_level_by_exhaustion(ShedLevel::None, to_full_mid, left),
            ShedLevel::InlineDepth,
            "a disk with <1.5x margin to MCX close must shed inline depth"
        );

        // Now the case that matters: same rate, but the volume started the day
        // far fuller — 60 GB free at 11:00 (10,434 s to full). It does NOT
        // survive the day (neither at 11:00 nor during 18:00 MCX evening trade).
        let to_full_tight = seconds_to_disk_full(
            60_000_000_000 + RATE_2026_08_28 * 2 * H,
            0,
            60_000_000_000,
            2 * H,
        )
        .expect("measurement");
        assert_eq!(
            decide_shed_level_by_exhaustion(ShedLevel::None, to_full_tight, left),
            ShedLevel::AllDepth,
            "a disk that runs out before the close must shed every depth row"
        );
        let left_mcx_evening = seconds_left_in_capture_window(18 * 3_600)
            .expect("18:00 IST must remain inside the Choice B MCX capture window");
        assert_eq!(
            decide_shed_level_by_exhaustion(ShedLevel::None, to_full_tight, left_mcx_evening),
            ShedLevel::AllDepth,
            "burn-rate exhaustion must stay armed during 15:45..23:59 live MCX trading"
        );
    }

    #[test]
    fn ticks_survive_every_exhaustion_verdict() {
        // The one invariant that must hold at every level, under every input.
        for secs_to_full in [0_u64, 1, 1_000, 100_000, u64::MAX] {
            for left in [1_u32, 600, 16_800, 24_000] {
                for &current in &[ShedLevel::None, ShedLevel::InlineDepth, ShedLevel::AllDepth] {
                    let level = decide_shed_level_by_exhaustion(current, secs_to_full, left);
                    assert!(
                        level.allows_ticks(),
                        "a tick was shed at secs_to_full={secs_to_full} left={left}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_closed_capture_window_holds_rather_than_restoring() {
        // Choice B MCX persist close keeps the window armed past 15:45/16:00 IST
        // and closes at mcx_persist_end_secs_of_day_ist(today_ist).
        let end = today_mcx_persist_end();
        assert_eq!(seconds_left_in_capture_window(56_700), Some(end - 56_700));
        assert_eq!(seconds_left_in_capture_window(57_600), Some(end - 57_600));
        assert_eq!(seconds_left_in_capture_window(end), Some(0));
        assert_eq!(seconds_left_in_capture_window(end + 1), None);
        assert_eq!(
            decide_shed_level_by_exhaustion(ShedLevel::AllDepth, u64::MAX, 0),
            ShedLevel::AllDepth,
            "an idle window must not hand back a gate the disk earned"
        );
    }

    #[test]
    fn the_combined_decision_is_never_quieter_than_any_single_signal() {
        // The property that makes adding a FOURTH signal safe: it may only
        // ever make the gate MORE protective. If this can fail, a change
        // meant to catch more is silently catching less.
        //
        // The WAL-apply dimension is in this loop rather than in a test of its
        // own precisely because that is where the risk lives: a signal folded
        // in the wrong place could de-escalate a shed the disk had earned, and
        // only a cross-product catches it.
        for &current in &[ShedLevel::None, ShedLevel::InlineDepth, ShedLevel::AllDepth] {
            for &free_fraction in &[0.0, 0.10, 0.55, 1.0] {
                for &free_bytes in &[1_000_u64, 60_000_000_000, 300_000_000_000] {
                    for &burn in &[0_u64, 148_000_000_000] {
                        for &at_floor in &[false, true] {
                            for anchor in [None, Some((314_000_000_000_u64, 0_u64))] {
                                for &lag in &[0_u32, 1, 14] {
                                    let all = decide_shed_level_all_signals(
                                        current,
                                        free_fraction,
                                        free_bytes,
                                        burn,
                                        at_floor,
                                        anchor,
                                        4 * H,
                                        39_600,
                                        lag,
                                    );
                                    let fraction_only =
                                        decide_shed_level(current, free_fraction, at_floor);
                                    let configured = decide_shed_level_with_runway(
                                        current,
                                        free_fraction,
                                        free_bytes,
                                        burn,
                                        at_floor,
                                    );
                                    let by_lag = decide_shed_level_by_apply_lag(lag);
                                    assert!(
                                        all >= fraction_only && all >= configured && all >= by_lag,
                                        "combining signals made the gate QUIETER: \
                                         current={current:?} frac={free_fraction} \
                                         bytes={free_bytes} burn={burn} \
                                         floor={at_floor} anchor={anchor:?} lag={lag}"
                                    );
                                    // The UPPER bound, added 2026-09-08 by a
                                    // hostile re-read of this test: the lower
                                    // bound alone was satisfied by the very
                                    // ratchet defect (5) this PR fixed, because
                                    // a ratchet only ever makes `all` LARGER.
                                    // The combined decision may be exactly the
                                    // max of its parts and nothing more —
                                    // there is no fifth signal hiding inside
                                    // the composition, and `current` alone is
                                    // not a reason to shed.
                                    let exhaustion = anchor
                                        .and_then(|(af, asecs)| {
                                            seconds_to_disk_full(af, asecs, free_bytes, 4 * H)
                                        })
                                        .and_then(|secs_to_full| {
                                            seconds_left_in_capture_window(39_600).map(|left| {
                                                decide_shed_level_by_exhaustion(
                                                    current,
                                                    secs_to_full,
                                                    left,
                                                )
                                            })
                                        })
                                        .unwrap_or(ShedLevel::None);
                                    assert!(
                                        all <= configured.max(by_lag).max(exhaustion),
                                        "combining signals INVENTED a shed no single signal \
                                         asked for (a ratchet): current={current:?} \
                                         frac={free_fraction} bytes={free_bytes} burn={burn} \
                                         floor={at_floor} anchor={anchor:?} lag={lag} all={all:?}"
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn without_an_anchor_the_measurement_changes_nothing() {
        // A restart clears the anchor. Until two hours of fresh observation
        // exist the box must behave exactly as it did before this feature.
        for &current in &[ShedLevel::None, ShedLevel::InlineDepth, ShedLevel::AllDepth] {
            for &free_fraction in &[0.03, 0.20, 0.55] {
                for &at_floor in &[false, true] {
                    assert_eq!(
                        decide_shed_level_all_signals(
                            current,
                            free_fraction,
                            60_000_000_000,
                            0,
                            at_floor,
                            None,
                            4 * H,
                            39_600,
                            // No lag: this test asserts the pre-feature behaviour is
                            // unchanged, and a stuck database legitimately changes it.
                            0,
                        ),
                        decide_shed_level(current, free_fraction, at_floor),
                    );
                }
            }
        }
    }

    #[test]
    fn no_growing_tables_asks_for_nothing() {
        // Zero is also the value at process start, before the watcher's first
        // poll. It must never be read as a reason to shed, and — composed
        // with `max` — never as a reason to restore either.
        assert_eq!(
            decide_shed_level_by_apply_lag(0),
            ShedLevel::None,
            "an unmeasured or healthy database must ask for nothing"
        );
    }

    #[test]
    fn one_growing_table_arms_inline_depth_and_never_more() {
        // The whole contract of this signal in one assertion: it reaches the
        // cheap, redundant rung and stops. A future change that escalates on
        // a table COUNT has to come here and argue for the number it picked —
        // which is the point, because no such number has been measured.
        for &tables in &[1_u32, 2, 14, 256, u32::MAX] {
            assert_eq!(
                decide_shed_level_by_apply_lag(tables),
                ShedLevel::InlineDepth,
                "{tables} stuck tables must arm inline depth, and only inline depth"
            );
        }
    }

    #[test]
    fn a_recovered_disk_is_handed_back_even_while_the_database_is_still_stuck() {
        // ⚠ REPLACES `a_growing_backlog_never_de_escalates_a_shed_the_disk_earned`,
        // which asserted a RATCHET and was therefore pinning a defect.
        //
        // That test read `decide_shed_level_by_apply_lag(AllDepth, 3) ==
        // AllDepth` and called it "never de-escalates a shed the disk
        // earned". Its own name was the tell: once the volume recovers, the
        // disk no longer WANTS that shed, and its restore band is the
        // mechanism for handing the rung back. Folding `current` in here made
        // that band unreachable, so a box that hit AllDepth on a full volume
        // and then fully recovered — the nightly archival reclaim — would sit
        // at AllDepth for the life of the process, dropping 96% of depth rows
        // on evidence that justified 42%.
        //
        // This asserts the property that actually matters, at the level where
        // it actually lives: the COMBINED decision. A shed the disk currently
        // warrants is still carried, because the same `max` folds in
        // `decide_shed_level_with_runway(current, ..)`.

        // Disk fully recovered (55% free, no burn, retention fine), database
        // still stuck, gate currently at the deepest rung.
        let recovered = decide_shed_level_all_signals(
            ShedLevel::AllDepth,
            0.55,
            300_000_000_000,
            0,
            false,
            None,
            4 * H,
            39_600,
            3,
        );
        assert_eq!(
            recovered,
            ShedLevel::InlineDepth,
            "a recovered disk must hand back the deep rung; only the cheap \
             rung the database is still asking for may remain"
        );

        // And the other direction, unchanged: a disk that STILL wants the
        // deepest rung keeps it, because the runway/fraction signal carries it
        // through the same `max`.
        let still_full = decide_shed_level_all_signals(
            ShedLevel::AllDepth,
            0.01,
            1_000,
            0,
            true,
            None,
            4 * H,
            39_600,
            3,
        );
        assert_eq!(
            still_full,
            ShedLevel::AllDepth,
            "a database asking for the cheap rung must never walk back a shed \
             the disk currently warrants"
        );
    }

    #[test]
    fn the_lag_signal_survives_every_early_return_in_the_combined_decision() {
        // THE test for this feature, and the reason the fold sits at the top
        // of `decide_shed_level_all_signals` rather than the bottom.
        //
        // All three early returns mean "the self-measured exhaustion trigger
        // has nothing to say yet": no anchor (a fresh restart), no derivable
        // burn rate, or outside the capture window. The first two are the
        // NORMAL state of the opening minutes of a session — which is exactly
        // when apply lag starts climbing. A fold at the bottom would compile,
        // pass every other test in this file, and silently do nothing for the
        // first two hours of every trading day.
        //
        // Healthy disk on purpose: 55% free, no burn, retention fine. The ONLY
        // thing asking for a shed here is the database.
        let healthy_disk_stuck_database = |anchor, secs_of_day| {
            decide_shed_level_all_signals(
                ShedLevel::None,
                0.55,
                300_000_000_000,
                0,
                false,
                anchor,
                4 * H,
                secs_of_day,
                1,
            )
        };

        // Path 1: no anchor — a restart inside the session.
        assert_eq!(
            healthy_disk_stuck_database(None, 39_600),
            ShedLevel::InlineDepth,
            "a restart must not blind the gate to a stuck database"
        );
        // Path 2: anchor present but no burn to derive a rate from.
        assert_eq!(
            healthy_disk_stuck_database(Some((300_000_000_000, 4 * H)), 39_600),
            ShedLevel::InlineDepth,
            "an underivable burn rate must not blind the gate either"
        );
        // Path 3: outside the capture window.
        assert_eq!(
            healthy_disk_stuck_database(Some((314_000_000_000, 0)), 0),
            ShedLevel::InlineDepth,
            "a stuck database out of hours is still a stuck database"
        );
    }
    #[test]
    fn publish_wal_apply_lag_growing_saturates_rather_than_wrapping() {
        publish_wal_apply_lag_growing(0);
        assert_eq!(wal_apply_lag_growing(), 0);
        publish_wal_apply_lag_growing(14);
        assert_eq!(wal_apply_lag_growing(), 14);
        // Unreachable in practice (the tracker caps its map at 256), but a
        // wrap here would turn "every table is stuck" into "none are" — the
        // one direction that must be impossible.
        publish_wal_apply_lag_growing(usize::MAX);
        assert_eq!(wal_apply_lag_growing(), u32::MAX);
        // Leave the global as the rest of the suite expects to find it.
        publish_wal_apply_lag_growing(0);
    }

    #[test]
    fn wal_apply_lag_growing_reads_back_what_the_watcher_published() {
        // The read half of the join, asserted on its own: a value the watcher
        // stores must be the value the shed loop acts on. Trivially true of
        // one atomic today, and the place a future change to a smarter
        // carrier (a window, a decay, a per-table map) has to keep proving.
        publish_wal_apply_lag_growing(3);
        assert_eq!(wal_apply_lag_growing(), 3);
        assert_eq!(
            decide_shed_level_by_apply_lag(wal_apply_lag_growing()),
            ShedLevel::InlineDepth,
            "what is read back must be what the gate decides on"
        );
        publish_wal_apply_lag_growing(0);
    }

    #[test]
    fn test_publish_wal_apply_lag_max_reads_back_and_unknown_withdraws_it() {
        // One test owns these two globals, so no other test races it.
        publish_wal_apply_lag_unknown();
        assert_eq!(wal_apply_lag_max(), None, "unknown must never read as 0");
        assert_eq!(wal_suspended_tables(), None);
        publish_wal_apply_lag_max(4_440, 0);
        assert_eq!(wal_apply_lag_max(), Some(4_440));
        assert_eq!(wal_suspended_tables(), Some(0));
        publish_wal_apply_lag_max(0, 2);
        assert_eq!(wal_apply_lag_max(), Some(0));
        assert_eq!(wal_suspended_tables(), Some(2));
        // A negative lag is never produced; if it were, it reads as caught up.
        publish_wal_apply_lag_max(-5, 0);
        assert_eq!(wal_apply_lag_max(), Some(0));
        // Every publish stamps when it was read.
        assert!(wal_apply_lag_published_at_unix_secs().is_some_and(|s| s > 0));
        // A blind probe withdraws both readings and the stamp.
        publish_wal_apply_lag_unknown();
        assert_eq!(wal_apply_lag_max(), None);
        assert_eq!(wal_suspended_tables(), None);
        assert_eq!(wal_apply_lag_published_at_unix_secs(), None);
    }

    #[test]
    fn test_wal_apply_lag_published_at_unix_secs_is_never_zero_or_negative() {
        // The globals belong to the test above; this one only checks the
        // sentinel never leaks out as a time, whatever that test is doing.
        assert!(wal_apply_lag_published_at_unix_secs().is_none_or(|s| s > 0));
        assert!(
            unix_now_secs() > 1_700_000_000,
            "the wall clock reads Unix seconds"
        );
    }

    #[test]
    fn test_runway_sessions_handles_zero_and_positive_burn() {
        assert_eq!(runway_sessions(100_000, 0), None);
        let r = runway_sessions(300_000, 100_000).expect("finite runway");
        assert!((r - 3.0).abs() < 1e-9);
        assert_eq!(runway_sessions(0, 100_000), Some(0.0));
    }

    #[test]
    fn test_decide_shed_level_with_runway_takes_more_protective_signal() {
        // Burn=0 -> falls back purely to fraction gate (50% free -> None).
        assert_eq!(
            decide_shed_level_with_runway(ShedLevel::None, 0.50, 100, 0, true),
            ShedLevel::None
        );
        // Healthy fraction (50%) but tiny runway (0.5 sessions) -> AllDepth.
        assert_eq!(
            decide_shed_level_with_runway(ShedLevel::None, 0.50, 50, 100, false),
            ShedLevel::AllDepth
        );
        // Healthy runway (10 sessions) and healthy fraction -> restores to None.
        assert_eq!(
            decide_shed_level_with_runway(ShedLevel::AllDepth, 0.50, 1_000, 100, false),
            ShedLevel::None
        );
    }

    #[test]
    fn test_seconds_to_disk_full_validates_window_burn_and_bounds() {
        // Window shorter than MIN_BURN_OBSERVATION_SECS -> None.
        assert_eq!(
            seconds_to_disk_full(
                10_000_000,
                100,
                5_000_000,
                100 + MIN_BURN_OBSERVATION_SECS - 1
            ),
            None
        );
        // Free space grew or unchanged -> None.
        assert_eq!(
            seconds_to_disk_full(10_000_000, 100, 10_000_000, 100 + MIN_BURN_OBSERVATION_SECS),
            None
        );
        assert_eq!(
            seconds_to_disk_full(10_000_000, 100, 12_000_000, 100 + MIN_BURN_OBSERVATION_SECS),
            None
        );
        // Clock went backwards -> None.
        assert_eq!(
            seconds_to_disk_full(10_000_000, 1_000, 5_000_000, 500),
            None
        );
        // Implausibly fast burn (> MAX_PLAUSIBLE_BURN_BYTES_PER_SEC) -> None.
        let huge = (MAX_PLAUSIBLE_BURN_BYTES_PER_SEC + 10) * MIN_BURN_OBSERVATION_SECS;
        assert_eq!(
            seconds_to_disk_full(huge + 1_000, 0, 1_000, MIN_BURN_OBSERVATION_SECS),
            None
        );
        // Valid burn: 1000 B/s over 7200s = 7_200_000 burned, 3_600_000 left -> 3600s to full.
        assert_eq!(
            seconds_to_disk_full(10_800_000, 0, 3_600_000, MIN_BURN_OBSERVATION_SECS),
            Some(3_600)
        );
    }

    #[test]
    fn test_seconds_left_in_capture_window_tracks_ist_cutoff() {
        let end = today_mcx_persist_end();
        assert_eq!(
            seconds_left_in_capture_window(16 * 3_600),
            Some(end - 16 * 3_600)
        );
        assert_eq!(seconds_left_in_capture_window(end - 600), Some(600));
        assert_eq!(seconds_left_in_capture_window(end), Some(0));
        assert_eq!(seconds_left_in_capture_window(end + 1), None);
    }

    #[test]
    fn test_decide_shed_level_by_exhaustion_escalates_and_restores() {
        // Window closed (0s left) holds current level.
        assert_eq!(
            decide_shed_level_by_exhaustion(ShedLevel::InlineDepth, 10, 0),
            ShedLevel::InlineDepth
        );
        // Ratio < 1.0 -> AllDepth.
        assert_eq!(
            decide_shed_level_by_exhaustion(ShedLevel::None, 500, 1_000),
            ShedLevel::AllDepth
        );
        // Ratio very large -> None.
        assert_eq!(
            decide_shed_level_by_exhaustion(ShedLevel::AllDepth, 10_000, 1_000),
            ShedLevel::None
        );
    }

    #[test]
    fn test_decide_shed_level_all_signals_combines_wal_lag_and_exhaustion() {
        let mid_session_ist = 11 * 3_600;
        // No anchor, healthy disk, but WAL apply lag growing -> InlineDepth.
        assert_eq!(
            decide_shed_level_all_signals(
                ShedLevel::None,
                0.80,
                500_000_000_000,
                0,
                false,
                None,
                10_000,
                mid_session_ist,
                3,
            ),
            ShedLevel::InlineDepth
        );
        // Active self-measured burn leaving only 1000s with >4h left in session -> AllDepth.
        let burn_per_sec = 10_000_000_u64;
        let anchor_free = burn_per_sec * (MIN_BURN_OBSERVATION_SECS + 1_000);
        let free_now = burn_per_sec * 1_000;
        assert_eq!(
            decide_shed_level_all_signals(
                ShedLevel::None,
                0.80,
                free_now,
                0,
                false,
                Some((anchor_free, 0)),
                MIN_BURN_OBSERVATION_SECS,
                mid_session_ist,
                0,
            ),
            ShedLevel::AllDepth
        );
    }

    #[test]
    fn test_decide_shed_level_all_signals_tracked_unlatches_wal_lag_in_hysteresis_band() {
        // Free fraction 0.22 sits inside the fractional hysteresis band [0.15, 0.28).
        // Previously, passing the shared `current = InlineDepth` into `decide_shed_level`
        // latched `InlineDepth` forever even after WAL apply lag cleared to 0.
        let mid_session_ist = 11 * 3_600;
        let mut state = ShedSignalState::default();

        // Poll 1: WAL lag rises -> InlineDepth via by_apply_lag only.
        let (lvl1, _, _) = decide_shed_level_all_signals_tracked(
            &mut state,
            0.22,
            Some(220_000_000_000),
            0,
            false,
            None,
            1_000,
            mid_session_ist,
            2,
        );
        assert_eq!(lvl1, ShedLevel::InlineDepth);
        assert_eq!(state.by_apply_lag, ShedLevel::InlineDepth);
        assert_eq!(state.by_fraction, ShedLevel::None);
        assert_eq!(state.effective(), ShedLevel::InlineDepth);

        // Poll 2: WAL lag clears while free_fraction stays at 0.22 -> cleanly restores to None!
        let (lvl2, _, _) = decide_shed_level_all_signals_tracked(
            &mut state,
            0.22,
            Some(220_000_000_000),
            0,
            false,
            None,
            1_060,
            mid_session_ist,
            0,
        );
        assert_eq!(
            lvl2,
            ShedLevel::None,
            "clearing WAL lag must un-latch InlineDepth when free_fraction never shed"
        );
        assert_eq!(state.effective(), ShedLevel::None);

        // Same test with runway in its [1.5, 2.0) hysteresis band (1.7 sessions):
        let burn = 100_000_000_000_u64;
        let (lvl3, _, runway) = decide_shed_level_all_signals_tracked(
            &mut state,
            0.22,
            Some(170_000_000_000),
            burn,
            false,
            None,
            1_120,
            mid_session_ist,
            1,
        );
        assert_eq!(lvl3, ShedLevel::InlineDepth);
        assert!(runway.is_some_and(|r| (r - 1.7).abs() < 1e-6));
        assert_eq!(state.by_runway, ShedLevel::None);

        let (lvl4, _, _) = decide_shed_level_all_signals_tracked(
            &mut state,
            0.22,
            Some(170_000_000_000),
            burn,
            false,
            None,
            1_180,
            mid_session_ist,
            0,
        );
        assert_eq!(
            lvl4,
            ShedLevel::None,
            "clearing WAL lag must also not latch runway in [1.5, 2.0)"
        );

        // Meanwhile, genuine fractional shed still keeps its own hysteresis band!
        let (lvl5, _, _) = decide_shed_level_all_signals_tracked(
            &mut state,
            0.12,
            Some(120_000_000_000),
            0,
            true,
            None,
            1_240,
            mid_session_ist,
            0,
        );
        assert_eq!(lvl5, ShedLevel::InlineDepth);
        assert_eq!(state.by_fraction, ShedLevel::InlineDepth);
        let (lvl6, _, _) = decide_shed_level_all_signals_tracked(
            &mut state,
            0.22,
            Some(220_000_000_000),
            0,
            true,
            None,
            1_300,
            mid_session_ist,
            0,
        );
        assert_eq!(
            lvl6,
            ShedLevel::InlineDepth,
            "genuine fractional shed must still hold inside [0.15, 0.28)"
        );
    }

    #[test]
    fn test_decide_shed_level_all_signals_tracked_none_free_bytes_never_triggers_exhaustion() {
        let mid_session_ist = 11 * 3_600;
        let mut state = ShedSignalState::default();
        let anchor = Some((500_000_000_000_u64, 0_u64));

        // Previously passing `0` when free_bytes was `None` made seconds_to_disk_full
        // see a 100% burn to 0 bytes -> Some(0) -> false AllDepth!
        let (lvl, secs_to_full, runway) = decide_shed_level_all_signals_tracked(
            &mut state,
            0.60,
            None,
            300_000_000_000,
            false,
            anchor,
            MIN_BURN_OBSERVATION_SECS + 60,
            mid_session_ist,
            0,
        );
        assert_eq!(lvl, ShedLevel::None);
        assert_eq!(secs_to_full, None);
        assert_eq!(runway, None);
        assert_eq!(state.by_exhaustion, ShedLevel::None);
        assert_eq!(state.by_runway, ShedLevel::None);
    }

    #[test]
    fn test_decide_shed_level_all_signals_tracked_unlatches_exhaustion_below_restore_fraction() {
        let mid_session_ist = 11 * 3_600;
        let mut state = ShedSignalState {
            by_exhaustion: ShedLevel::AllDepth,
            ..ShedSignalState::default()
        };
        // Free fraction 0.22 sits below RESTORE_INLINE_DEPTH_ABOVE_FREE (0.28)
        // while by_fraction is None. A blind reading (free_bytes = None) or a
        // backward clock must hold by_exhaustion.
        let (lvl_blind, _, _) = decide_shed_level_all_signals_tracked(
            &mut state,
            0.22,
            None,
            0,
            false,
            Some((220_000_000_000, 100)),
            100 + MIN_BURN_OBSERVATION_SECS + 60,
            mid_session_ist,
            0,
        );
        assert_eq!(lvl_blind, ShedLevel::AllDepth);
        assert_eq!(state.by_exhaustion, ShedLevel::AllDepth);

        let (lvl_back, _, _) = decide_shed_level_all_signals_tracked(
            &mut state,
            0.22,
            Some(230_000_000_000),
            0,
            false,
            Some((220_000_000_000, 500)),
            400,
            mid_session_ist,
            0,
        );
        assert_eq!(lvl_back, ShedLevel::AllDepth);
        assert_eq!(state.by_exhaustion, ShedLevel::AllDepth);

        // Verified non-burning (bytes >= af) clears by_exhaustion even at 0.22 free.
        let (lvl_non_burning, _, _) = decide_shed_level_all_signals_tracked(
            &mut state,
            0.22,
            Some(220_000_000_000),
            0,
            false,
            Some((220_000_000_000, 100)),
            100 + MIN_BURN_OBSERVATION_SECS + 60,
            mid_session_ist,
            0,
        );
        assert_eq!(lvl_non_burning, ShedLevel::None);
        assert_eq!(state.by_exhaustion, ShedLevel::None);

        // Re-anchored with immature observation window (`elapsed < MIN_BURN_OBSERVATION_SECS`)
        // must HOLD `by_exhaustion` unchanged (both when burning and when flat/higher)
        // until `MIN_BURN_OBSERVATION_SECS` elapses to verify burn actually stopped.
        state.by_exhaustion = ShedLevel::AllDepth;
        let (lvl_reanchored_burning, _, _) = decide_shed_level_all_signals_tracked(
            &mut state,
            0.22,
            Some(219_000_000_000),
            0,
            false,
            Some((220_000_000_000, 1_000)),
            1_000 + MIN_BURN_OBSERVATION_SECS - 1,
            mid_session_ist,
            0,
        );
        assert_eq!(lvl_reanchored_burning, ShedLevel::AllDepth);
        assert_eq!(state.by_exhaustion, ShedLevel::AllDepth);

        let (lvl_reanchored_flat, _, _) = decide_shed_level_all_signals_tracked(
            &mut state,
            0.22,
            Some(225_000_000_000),
            0,
            false,
            Some((220_000_000_000, 1_000)),
            1_000 + MIN_BURN_OBSERVATION_SECS - 1,
            mid_session_ist,
            0,
        );
        assert_eq!(lvl_reanchored_flat, ShedLevel::AllDepth);
        assert_eq!(state.by_exhaustion, ShedLevel::AllDepth);

        // Once the observation window reaches MIN_BURN_OBSERVATION_SECS with non-burning
        // readings, `by_exhaustion` clears cleanly.
        let (lvl_matured_clear, _, _) = decide_shed_level_all_signals_tracked(
            &mut state,
            0.22,
            Some(225_000_000_000),
            0,
            false,
            Some((220_000_000_000, 1_000)),
            1_000 + MIN_BURN_OBSERVATION_SECS,
            mid_session_ist,
            0,
        );
        assert_eq!(lvl_matured_clear, ShedLevel::None);
        assert_eq!(state.by_exhaustion, ShedLevel::None);

        // Sub-1-byte/sec burn (af - bytes < elapsed) also clears without gating on 0.28.
        state.by_exhaustion = ShedLevel::AllDepth;
        let elapsed = MIN_BURN_OBSERVATION_SECS + 120;
        let (lvl_sub_bps, _, _) = decide_shed_level_all_signals_tracked(
            &mut state,
            0.22,
            Some(220_000_000_000 - (elapsed - 1)),
            0,
            false,
            Some((220_000_000_000, 1_000)),
            1_000 + elapsed,
            mid_session_ist,
            0,
        );
        assert_eq!(lvl_sub_bps, ShedLevel::None);
        assert_eq!(state.by_exhaustion, ShedLevel::None);

        // Active burn inside capture window drives state.by_exhaustion through
        // `decide_shed_level_by_exhaustion` (`(Some(stf), Some(left))` arm).
        let mut active_state = ShedSignalState::default();
        let (lvl_burn, stf_burn, _) = decide_shed_level_all_signals_tracked(
            &mut active_state,
            0.35,
            Some(40_000_000_000),
            0,
            false,
            Some((160_000_000_000, 100)),
            100 + MIN_BURN_OBSERVATION_SECS + 60,
            mid_session_ist,
            0,
        );
        assert!(stf_burn.is_some());
        assert_eq!(active_state.by_exhaustion, ShedLevel::AllDepth);
        assert_eq!(lvl_burn, ShedLevel::AllDepth);
    }

    #[test]
    fn test_seconds_left_in_capture_window_on_muhurat_and_holidays() {
        use crate::config::{MuhuratTradingEntry, NseHolidayEntry, TradingConfig};
        use crate::trading_calendar::TradingCalendar;

        let cfg = TradingConfig {
            market_open_time: "09:00:00".to_string(),
            market_close_time: "15:30:00".to_string(),
            order_cutoff_time: "15:29:00".to_string(),
            data_collection_start: "09:00:00".to_string(),
            data_collection_end: "15:30:00".to_string(),
            timezone: "Asia/Kolkata".to_string(),
            max_orders_per_second: 10,
            nse_holidays: vec![NseHolidayEntry {
                date: "2026-01-26".to_string(),
                name: "Republic Day".to_string(),
            }],
            muhurat_trading_dates: vec![
                MuhuratTradingEntry {
                    date: "2026-11-08".to_string(), // Sunday Diwali Muhurat with published times
                    name: "Diwali 2026".to_string(),
                    session_start_ist: "18:00".to_string(),
                    session_end_ist: "19:15".to_string(),
                },
                MuhuratTradingEntry {
                    date: "2026-11-09".to_string(), // Weekday Muhurat with unpublished times
                    name: "Diwali Unpublished Weekday".to_string(),
                    session_start_ist: String::new(),
                    session_end_ist: String::new(),
                },
                MuhuratTradingEntry {
                    date: "2026-06-17".to_string(), // Summer weekday with late special session past 23:34
                    name: "Summer Late Special".to_string(),
                    session_start_ist: "23:00".to_string(),
                    session_end_ist: "23:50".to_string(),
                },
                MuhuratTradingEntry {
                    date: "2026-11-15".to_string(), // Sunday Muhurat with unpublished times
                    name: "Diwali Unpublished Sunday".to_string(),
                    session_start_ist: String::new(),
                    session_end_ist: String::new(),
                },
            ],
            nse_mock_trading_dates: vec![],
        };
        let cal = TradingCalendar::from_config(&cfg).expect("valid calendar");

        // Regular winter weekday trading day (Tue 2026-01-27): closes at 23:59 IST (86_340).
        // 16:00 IST (57_600) stays armed throughout live MCX trading.
        let regular_winter = chrono::NaiveDate::from_ymd_opt(2026, 1, 27).expect("date");
        let winter_end = crate::session_window::mcx_persist_end_secs_of_day_ist(regular_winter);
        assert_eq!(winter_end, 86_340);
        assert_eq!(
            seconds_left_in_capture_window_on(Some(&cal), regular_winter, 16 * 3_600),
            Some(winter_end - 16 * 3_600)
        );
        assert_eq!(
            seconds_left_in_capture_window_on(Some(&cal), regular_winter, winter_end - 600),
            Some(600)
        );
        assert_eq!(
            seconds_left_in_capture_window_on(Some(&cal), regular_winter, winter_end),
            Some(0)
        );
        assert_eq!(
            seconds_left_in_capture_window_on(Some(&cal), regular_winter, winter_end + 1),
            None
        );

        // Regular summer weekday trading day (Tue 2026-06-16): closes at 23:34 IST (84_840).
        let regular_summer = chrono::NaiveDate::from_ymd_opt(2026, 6, 16).expect("date");
        let summer_end = crate::session_window::mcx_persist_end_secs_of_day_ist(regular_summer);
        assert_eq!(summer_end, 84_840);
        assert_eq!(
            seconds_left_in_capture_window_on(Some(&cal), regular_summer, 16 * 3_600),
            Some(summer_end - 16 * 3_600)
        );
        assert_eq!(
            seconds_left_in_capture_window_on(Some(&cal), regular_summer, summer_end),
            Some(0)
        );
        assert_eq!(
            seconds_left_in_capture_window_on(Some(&cal), regular_summer, summer_end + 1),
            None
        );

        // NSE weekday holiday (Mon 2026-01-26): no capture window.
        let holiday = chrono::NaiveDate::from_ymd_opt(2026, 1, 26).expect("date");
        assert_eq!(
            seconds_left_in_capture_window_on(Some(&cal), holiday, 11 * 3_600),
            None
        );

        // Regular Saturday (2026-01-24): no capture window.
        let saturday = chrono::NaiveDate::from_ymd_opt(2026, 1, 24).expect("date");
        assert_eq!(
            seconds_left_in_capture_window_on(Some(&cal), saturday, 11 * 3_600),
            None
        );

        // Diwali Sunday Muhurat (2026-11-08, 18:00-19:15 IST = 64_800..69_300):
        // Own session replaces regular hours: at 18:30 there are 45m left; past 19:15 -> None.
        let muhurat = chrono::NaiveDate::from_ymd_opt(2026, 11, 8).expect("date");
        assert_eq!(
            seconds_left_in_capture_window_on(Some(&cal), muhurat, 18 * 3_600 + 30 * 60),
            Some(45 * 60)
        );
        assert_eq!(
            seconds_left_in_capture_window_on(Some(&cal), muhurat, 19 * 3_600 + 15 * 60 + 1),
            None
        );

        // Weekday Muhurat without published times uses Choice B MCX persist close (winter 23:59).
        let unpub = chrono::NaiveDate::from_ymd_opt(2026, 11, 9).expect("date");
        let unpub_end = crate::session_window::mcx_persist_end_secs_of_day_ist(unpub);
        assert_eq!(
            seconds_left_in_capture_window_on(Some(&cal), unpub, unpub_end - 300),
            Some(300)
        );

        // Summer weekday with published late special session (23:00-23:50) extends past 23:34 to 23:50.
        let pub_summer_late = chrono::NaiveDate::from_ymd_opt(2026, 6, 17).expect("date");
        assert_eq!(
            seconds_left_in_capture_window_on(Some(&cal), pub_summer_late, 23 * 3_600 + 40 * 60),
            Some(10 * 60)
        );
        assert_eq!(
            seconds_left_in_capture_window_on(
                Some(&cal),
                pub_summer_late,
                23 * 3_600 + 50 * 60 + 1
            ),
            None
        );

        // Non-trading Sunday Muhurat without published times falls back to MUHURAT_PERSIST_END_SECS_OF_DAY_IST.
        let unpub_sun = chrono::NaiveDate::from_ymd_opt(2026, 11, 15).expect("date");
        assert_eq!(
            seconds_left_in_capture_window_on(
                Some(&cal),
                unpub_sun,
                crate::constants::MUHURAT_PERSIST_END_SECS_OF_DAY_IST - 180
            ),
            Some(180)
        );

        // Without calendar, falls back safely to Choice B MCX persist close for that date.
        let sat_end = crate::session_window::mcx_persist_end_secs_of_day_ist(saturday);
        assert_eq!(
            seconds_left_in_capture_window_on(None, saturday, sat_end - 120),
            Some(120)
        );
        assert_eq!(
            seconds_left_in_capture_window_on(None, saturday, sat_end + 1),
            None
        );

        // Calendar date coverage helper covers 2026 holidays, Muhurat dates, and rejects uncovered years.
        assert!(calendar_covers_capture_date(
            &cal,
            regular_winter,
            11 * 3_600
        ));
        assert!(calendar_covers_capture_date(&cal, muhurat, 18 * 3_600));
        let uncovered = chrono::NaiveDate::from_ymd_opt(2035, 1, 10).expect("date");
        assert!(!calendar_covers_capture_date(&cal, uncovered, 11 * 3_600));
    }

    #[test]
    fn test_effective_returns_max_across_four_shed_signals() {
        let mut s = ShedSignalState::default();
        assert_eq!(s.effective(), ShedLevel::None);
        s.by_apply_lag = ShedLevel::InlineDepth;
        assert_eq!(s.effective(), ShedLevel::InlineDepth);
        s.by_exhaustion = ShedLevel::AllDepth;
        assert_eq!(s.effective(), ShedLevel::AllDepth);
        s.by_exhaustion = ShedLevel::None;
        assert_eq!(s.effective(), ShedLevel::InlineDepth);
    }

    #[test]
    fn test_wave45_ingest_shed_tracked_exhaustion_l967_mutant_kills() {
        let mid_session_ist = 11 * 3_600;
        let elapsed = MIN_BURN_OBSERVATION_SECS;
        let anchor_secs = 1_000_u64;
        let now_secs = anchor_secs + elapsed;

        // 1. Implausible burn spike (exact multiple of `elapsed` so `burned % elapsed == 0`):
        // `seconds_to_disk_full` returns `None`, `bytes < af`, and `burned / elapsed > 0`.
        // Must HOLD `by_exhaustion` — kills `==` -> `!=`, `/` -> `%`, `&&` -> `||`, and `>=` -> `<`.
        let spike_burned_exact = (MAX_PLAUSIBLE_BURN_BYTES_PER_SEC + 1) * elapsed;
        let spike_anchor_free = spike_burned_exact + 50_000_000_000;
        let spike_now_free = 50_000_000_000_u64;
        let mut state = ShedSignalState {
            by_exhaustion: ShedLevel::AllDepth,
            ..ShedSignalState::default()
        };
        let (lvl_spike_exact, stf_spike_exact, _) = decide_shed_level_all_signals_tracked(
            &mut state,
            0.35,
            Some(spike_now_free),
            0,
            false,
            Some((spike_anchor_free, anchor_secs)),
            now_secs,
            mid_session_ist,
            0,
        );
        assert_eq!(stf_spike_exact, None);
        assert_eq!(state.by_exhaustion, ShedLevel::AllDepth);
        assert_eq!(lvl_spike_exact, ShedLevel::AllDepth);

        // 2. Implausible burn spike (non-multiple of `elapsed`): must also HOLD.
        let (lvl_spike_nonmult, stf_spike_nonmult, _) = decide_shed_level_all_signals_tracked(
            &mut state,
            0.35,
            Some(spike_now_free - 17),
            0,
            false,
            Some((spike_anchor_free, anchor_secs)),
            now_secs,
            mid_session_ist,
            0,
        );
        assert_eq!(stf_spike_nonmult, None);
        assert_eq!(state.by_exhaustion, ShedLevel::AllDepth);
        assert_eq!(lvl_spike_nonmult, ShedLevel::AllDepth);

        // 3. Exact 1 byte/sec boundary (`af - bytes == elapsed`): `seconds_to_disk_full`
        // returns `Some(bytes)`, taking the `(Some(stf), Some(left))` arm rather than clearing.
        let small_free = 1_000_u64;
        let (lvl_one_bps, stf_one_bps, _) = decide_shed_level_all_signals_tracked(
            &mut state,
            0.35,
            Some(small_free),
            0,
            false,
            Some((small_free + elapsed, anchor_secs)),
            now_secs,
            mid_session_ist,
            0,
        );
        assert_eq!(stf_one_bps, Some(small_free));
        assert_eq!(state.by_exhaustion, ShedLevel::AllDepth);
        assert_eq!(lvl_one_bps, ShedLevel::AllDepth);

        // 4. Sub-1 byte/sec boundaries (`af - bytes == 1` and `af - bytes == elapsed - 1`):
        // kills `/` -> `*` and `/` -> `%` because both must clear `by_exhaustion`.
        for burned in [1_u64, elapsed - 1] {
            state.by_exhaustion = ShedLevel::AllDepth;
            let af = 220_000_000_000_u64;
            let (lvl_sub, stf_sub, _) = decide_shed_level_all_signals_tracked(
                &mut state,
                0.35,
                Some(af - burned),
                0,
                false,
                Some((af, anchor_secs)),
                now_secs,
                mid_session_ist,
                0,
            );
            assert_eq!(stf_sub, None);
            assert_eq!(state.by_exhaustion, ShedLevel::None);
            assert_eq!(lvl_sub, ShedLevel::None);
        }

        // 5. Flat (`bytes == af`) and growing (`bytes > af`) clear once `elapsed == MIN_BURN_OBSERVATION_SECS`,
        // but hold at `elapsed == MIN_BURN_OBSERVATION_SECS - 1`.
        for delta_free in [0_u64, 1_000_000_u64] {
            state.by_exhaustion = ShedLevel::AllDepth;
            let af = 220_000_000_000_u64;
            let (lvl_immature, _, _) = decide_shed_level_all_signals_tracked(
                &mut state,
                0.35,
                Some(af + delta_free),
                0,
                false,
                Some((af, anchor_secs)),
                anchor_secs + MIN_BURN_OBSERVATION_SECS - 1,
                mid_session_ist,
                0,
            );
            assert_eq!(lvl_immature, ShedLevel::AllDepth);
            assert_eq!(state.by_exhaustion, ShedLevel::AllDepth);

            let (lvl_mature, _, _) = decide_shed_level_all_signals_tracked(
                &mut state,
                0.35,
                Some(af + delta_free),
                0,
                false,
                Some((af, anchor_secs)),
                anchor_secs + MIN_BURN_OBSERVATION_SECS,
                mid_session_ist,
                0,
            );
            assert_eq!(lvl_mature, ShedLevel::None);
            assert_eq!(state.by_exhaustion, ShedLevel::None);
        }
    }

    #[test]
    fn test_wave48_mcx_capture_window_burn_protection_and_clock_fallback() {
        // Out-of-range UTC timestamps fall back cleanly to winter MCX persist close (86_340).
        let winter_end = crate::constants::MCX_CLOSE_WINTER_SECS_OF_DAY_IST
            + crate::constants::MCX_ARRIVAL_GRACE_SECS;
        assert_eq!(winter_end, 86_340);
        assert_eq!(
            seconds_left_in_capture_window_at(i64::MAX, 86_000),
            Some(340)
        );
        assert_eq!(
            seconds_left_in_capture_window_at(i64::MAX, winter_end),
            Some(0)
        );
        assert_eq!(
            seconds_left_in_capture_window_at(i64::MAX, winter_end + 1),
            None
        );
        assert_eq!(
            seconds_left_in_capture_window_at(i64::MIN, 86_000),
            Some(340)
        );

        // IST offset (+05:30) rollover across 2026-03-07 (winter) -> 2026-03-08 (US DST summer):
        // 2026-03-07 18:00 UTC = 2026-03-07 23:30 IST (winter, end = 86_340)
        // 2026-03-07 19:00 UTC = 2026-03-08 00:30 IST (summer, end = 84_840)
        let utc_winter = chrono::NaiveDate::from_ymd_opt(2026, 3, 7)
            .expect("date")
            .and_hms_opt(18, 0, 0)
            .expect("hms")
            .and_utc()
            .timestamp();
        let utc_summer = chrono::NaiveDate::from_ymd_opt(2026, 3, 7)
            .expect("date")
            .and_hms_opt(19, 0, 0)
            .expect("hms")
            .and_utc()
            .timestamp();
        assert_eq!(
            seconds_left_in_capture_window_at(utc_winter, 84_840),
            Some(1_500)
        );
        assert_eq!(
            seconds_left_in_capture_window_at(utc_summer, 84_840),
            Some(0)
        );
        assert_eq!(seconds_left_in_capture_window_at(utc_summer, 84_841), None);

        // Burn-rate exhaustion stays armed during live MCX trading (16:00 & 22:00 IST)
        // and clears to None once MCX persist close is reached (Some(0) and None).
        let elapsed = MIN_BURN_OBSERVATION_SECS + 60;
        for mcx_evening_secs in [16 * 3_600_u32, 22 * 3_600_u32] {
            let mut state = ShedSignalState::default();
            let (lvl, stf, _) = decide_shed_level_all_signals_tracked(
                &mut state,
                0.55,
                Some(20_000_000_000),
                0,
                false,
                Some((140_000_000_000, 100)),
                100 + elapsed,
                mcx_evening_secs,
                0,
            );
            assert!(stf.is_some());
            assert_eq!(state.by_exhaustion, ShedLevel::AllDepth);
            assert_eq!(lvl, ShedLevel::AllDepth);
        }

        let end = today_mcx_persist_end();
        for closed_secs in [end, end + 1] {
            let mut state = ShedSignalState {
                by_exhaustion: ShedLevel::AllDepth,
                ..ShedSignalState::default()
            };
            let (lvl, _, _) = decide_shed_level_all_signals_tracked(
                &mut state,
                0.55,
                Some(20_000_000_000),
                0,
                false,
                Some((140_000_000_000, 100)),
                100 + elapsed,
                closed_secs,
                0,
            );
            assert_eq!(state.by_exhaustion, ShedLevel::None);
            assert_eq!(lvl, ShedLevel::None);
        }
    }

    #[test]
    fn test_wave49_runway_sessions_none_and_extreme_bounds() {
        assert_eq!(runway_sessions(0, 0), None);
        assert_eq!(runway_sessions(u64::MAX, 0), None);
        assert_eq!(runway_sessions(0, 1), Some(0.0));
        let max_runway = runway_sessions(u64::MAX, 1).expect("u64::MAX / 1 is finite");
        assert!(max_runway.is_finite() && max_runway > 0.0);
        // When runway_sessions is None (burn == 0), decide_shed_level_with_runway
        // delegates solely to decide_shed_level.
        assert_eq!(
            decide_shed_level_with_runway(ShedLevel::None, 0.50, 0, 0, false),
            ShedLevel::None
        );
        assert_eq!(
            decide_shed_level_with_runway(ShedLevel::None, 0.10, u64::MAX, 0, true),
            ShedLevel::InlineDepth
        );
    }

    #[test]
    fn test_wave50_calendar_covers_capture_date_or_branches() {
        let cfg = crate::config::TradingConfig {
            market_open_time: "09:00:00".to_owned(),
            market_close_time: "15:30:00".to_owned(),
            order_cutoff_time: "15:29:00".to_owned(),
            data_collection_start: "09:00:00".to_owned(),
            data_collection_end: "15:45:00".to_owned(),
            timezone: "Asia/Kolkata".to_owned(),
            max_orders_per_second: 10,
            nse_holidays: vec![crate::config::NseHolidayEntry {
                date: "2025-05-01".to_owned(),
                name: "Maharashtra Day".to_owned(),
            }],
            muhurat_trading_dates: vec![crate::config::MuhuratTradingEntry {
                date: "2026-11-08".to_owned(),
                name: "Diwali Muhurat (no published times)".to_owned(),
                session_start_ist: String::new(),
                session_end_ist: String::new(),
            }],
            nse_mock_trading_dates: vec![],
        };
        let cal = crate::trading_calendar::TradingCalendar::from_config(&cfg).expect("calendar");

        // 1. Covered year only (`covers_year == true`, not Muhurat, no special window).
        let covered_date = chrono::NaiveDate::from_ymd_opt(2025, 5, 13).expect("date");
        assert!(calendar_covers_capture_date(&cal, covered_date, 36_000));

        // 2. Uncovered year (`2026`) but listed Muhurat day with no published times
        //    (`covers_year == false`, `is_muhurat_trading_day == true`, `special_window_in_force == None`):
        //    kills both `||` -> `&&` mutants.
        let muhurat_no_times = chrono::NaiveDate::from_ymd_opt(2026, 11, 8).expect("date");
        assert!(calendar_covers_capture_date(&cal, muhurat_no_times, 36_000));

        // 3. Completely uncovered year and ordinary day returns false.
        let uncovered = chrono::NaiveDate::from_ymd_opt(2027, 1, 5).expect("date");
        assert!(!calendar_covers_capture_date(&cal, uncovered, 36_000));
    }

    #[test]
    fn test_wave53_ingest_shed_caps_at_1545_when_mcx_paused() {
        struct ResetMcxOverride;
        impl Drop for ResetMcxOverride {
            fn drop(&mut self) {
                crate::market_hours::set_test_mcx_subscription_override(None);
            }
        }
        let _guard = ResetMcxOverride;
        crate::market_hours::set_test_mcx_subscription_override(Some(false));

        let cfg = crate::config::TradingConfig {
            market_open_time: "09:00:00".to_owned(),
            market_close_time: "15:45:00".to_owned(),
            order_cutoff_time: "15:29:00".to_owned(),
            data_collection_start: "09:00:00".to_owned(),
            data_collection_end: "15:45:00".to_owned(),
            timezone: "Asia/Kolkata".to_owned(),
            max_orders_per_second: 10,
            nse_holidays: vec![],
            muhurat_trading_dates: vec![],
            nse_mock_trading_dates: vec![],
        };
        let cal = crate::trading_calendar::TradingCalendar::from_config(&cfg).expect("calendar");
        let winter_fri = chrono::NaiveDate::from_ymd_opt(2026, 1, 30).expect("date");
        let end = crate::constants::TICK_PERSIST_END_SECS_OF_DAY_IST;

        // Calendar = Some: weekday trading day caps at 15:45 IST when MCX is paused.
        assert_eq!(
            seconds_left_in_capture_window_on(Some(&cal), winter_fri, end - 1),
            Some(1)
        );
        assert_eq!(
            seconds_left_in_capture_window_on(Some(&cal), winter_fri, end),
            Some(0)
        );
        assert_eq!(
            seconds_left_in_capture_window_on(Some(&cal), winter_fri, end + 1),
            None
        );

        // Calendar = None fallback uses effective_session_persist_end_secs_ist (15:45 IST).
        assert_eq!(
            seconds_left_in_capture_window_on(None, winter_fri, end - 1),
            Some(1)
        );
        assert_eq!(
            seconds_left_in_capture_window_on(None, winter_fri, end + 1),
            None
        );

        // Unrepresentable timestamp fallback uses effective_fallback_persist_end_secs_ist (15:45 IST).
        assert_eq!(
            seconds_left_in_capture_window_at(i64::MAX, end - 1),
            Some(1)
        );
        assert_eq!(seconds_left_in_capture_window_at(i64::MAX, end), Some(0));
        assert_eq!(seconds_left_in_capture_window_at(i64::MAX, end + 1), None);
    }
}
