//! The live option chain: every option we listen to, in memory, put together
//! once a minute (owner, 2026-12-24: "we need the entire option chain even for
//! this tickvbault also").
//!
//! ```text
//! frame drain ─ tap (one 56-byte copy an option packet) ─▶ ring
//!                                                            │ every 100 ms
//!   contract file, sockets, spot prices ─▶ `tv-option-chain` thread (keeper)
//!                                                            │ once a minute
//!   pages, saved tables ◀─ tickvault_common::option_chain ◀──┘
//! ```
//!
//! It only shows. No paper order, risk check or strategy reads it
//! (`crates/app/tests/option_chain_isolation_guard.rs`), it needs no database,
//! and switching it off (`[option_chain] enabled = false`) leaves one load a
//! packet.
//!
//! # Who fills what
//!
//! | File | Part |
//! |---|---|
//! | `tap`, `layout`, `keeper`, this file | the shared base |
//! | `flow` | who started each trade |
//! | `greeks` | volatility and Greeks |
//! | `history`, `yesterday` | put/call line, change of open interest |
//! | `save` | the saved Greeks (`option_greeks_1m`) |
//! | `history::saved` | the saved put/call rows (`option_pcr_1m`) |
//!
//! # Limits
//!
//! - "The whole chain" is every strike the exchange lists for the underlyings
//!   and expiries we listen to. A strike that is not on a socket is shown as
//!   not listened to; it has no numbers.
//! - Dhan refreshes a quiet option only every 40 to 54 seconds
//!   (`docs/dhan-support/2026-12-24-options-45s-refresh-cycle.md`), so a
//!   picture every minute is not a new price every minute. Each row carries
//!   its age.
//! - When the subscribed set changes (a dial, a top-up) the thread copies it
//!   once under its book's lock, as the data-quality poll already does.

pub mod flow;
pub mod greeks;
pub mod history;
pub mod keeper;
pub mod layout;
pub mod save;
pub mod tap;
pub mod yesterday;

#[cfg(test)]
mod fixture;

use std::sync::Arc;
use std::time::Duration;

use chrono::NaiveDate;
use tickvault_common::config::ApplicationConfig;
use tickvault_common::constants::EXCHANGE_SEGMENT_MCX_COMM;
use tickvault_common::option_chain::{ChainSnapshot, publish_option_chain};
use tickvault_common::trading_calendar::TradingCalendar;
use tickvault_common::types::ExchangeSegment;
use tickvault_core::websocket::frame_ring::FrameRingReceiver;
use tickvault_storage::ltt_correction::ist_day_date;
use tickvault_trading::brutex_host::contract_sheet::ContractLookup;
use tracing::{info, warn};

use self::keeper::{ChainKeeper, Moment, Spot};
use self::layout::{McxContractsDay, build_layout_with_mcx};
use self::tap::{ChainPacket, TAP};
use self::yesterday::YesterdayOpenInterest;
use crate::contract_clock_book::session_kind_of;
use crate::contract_facts::ContractFactsDay;
use crate::option_rank::OptionFamily;
use crate::spot_price_store::SpotPriceStore;

/// The I-P1-11 identity: `(security_id, wire segment byte)`.
pub type ContractKey = (u64, u8);

/// Copies waiting for the thread at most: about 20 s of option packets at the
/// rate measured on 24 Dec 2026 (1,200 to 1,480 a second). 2 MB, taken once.
const RING_CAPACITY: usize = 32_768;
const PASS_EVERY: Duration = Duration::from_millis(PASS_EVERY_MILLIS);
const PASS_EVERY_MILLIS: u64 = 100;
const SLICE_PAUSE: Duration = Duration::from_millis(SLICE_PAUSE_MILLIS);
const SLICE_PAUSE_MILLIS: u64 = 1;
/// The picture of a minute is made this many seconds after it ends, so packets
/// already on their way are in it.
const AFTER_MINUTE_SECS: i64 = 2;
const NANOS_PER_SEC: i64 = 1_000_000_000;
const SECS_PER_DAY: i64 = 86_400;

/// Choice B trading-session day number for IST epoch seconds `now_ist_secs`
/// (Wave 49).
///
/// Shifts back by [`crate::daily_archive_boot::ARCHIVE_WINDOW_END_SECS_IST`]
/// (`07:30:00 IST` = `27_000` s) before floor-dividing by `86_400`, matching
/// every Choice B daily scheduler:
/// - `00:00:00..07:29:59 D+1 IST` stays on session day `D`, so winter minute
///   `23:59` (`minute = D + 23:59:00`) is pictured cleanly at `00:00:02 D+1`
///   (`AFTER_MINUTE_SECS = 2`) instead of being wiped at `00:00:00.100`, and
///   `/chain` + `/flow` stay populated past the `00:35` stop until `07:30`.
/// - `07:30:00 D+1 IST` rolls cleanly to `D + 1` before the `08:30`/`09:00`
///   boot/open.
///
/// Pure, O(1), zero allocation.
#[must_use]
pub const fn session_day_ist(now_ist_secs: i64) -> i64 {
    now_ist_secs
        .saturating_sub(crate::daily_archive_boot::ARCHIVE_WINDOW_END_SECS_IST as i64)
        .div_euclid(SECS_PER_DAY)
}

/// What the thread reads from the rest of the app.
trait Sources {
    /// Today's contract file, once it is read.
    fn facts(&self, day: NaiveDate) -> Option<Arc<ContractFactsDay>>;
    /// Today's MCX commodity contracts (from the daily contract artifact).
    fn mcx_contracts(&self, _day: NaiveDate) -> Option<Arc<McxContractsDay>> {
        None
    }
    /// Every instrument on our sockets, when that changed since the last call.
    fn moved_watch_list(&mut self) -> Option<Vec<ContractKey>>;
    /// The share or index an option is on.
    fn owner(&self, option: ContractKey) -> Option<ContractKey>;
    fn spot(&self, key: ContractKey) -> Option<Spot>;
    fn yesterday(&self, day: NaiveDate) -> Option<Arc<YesterdayOpenInterest>>;
}

/// Production sources. Each read is a lock-free load or a hash probe, except
/// the subscribed set (see the module docs).
#[derive(Default)]
struct LiveSources {
    spots: Option<Arc<SpotPriceStore>>,
    /// Which book, and its epoch, the last watch list came from.
    seen: Option<(usize, u64)>,
}

impl LiveSources {
    /// Takes the running lane's price store. Once a pass.
    fn refresh(&mut self) {
        self.spots = crate::price_bands::shared_spot_prices();
    }
}

impl Sources for LiveSources {
    fn facts(&self, day: NaiveDate) -> Option<Arc<ContractFactsDay>> {
        crate::contract_facts::contract_facts_on(day)
    }

    fn mcx_contracts(&self, day: NaiveDate) -> Option<Arc<McxContractsDay>> {
        layout::cached_mcx_contracts_on(day)
    }

    fn moved_watch_list(&mut self) -> Option<Vec<ContractKey>> {
        let Some(book) = crate::contract_quality::live::watched_book() else {
            // No lane runs now: said once.
            return self.seen.take().map(|_| Vec::new());
        };
        let at = Arc::as_ptr(&book) as usize;
        let epoch = self.seen.filter(|s| s.0 == at).map(|s| s.1);
        let (epoch, all) = book.assignments_if_moved(epoch)?;
        self.seen = Some((at, epoch));
        Some(
            all.iter()
                .map(|a| (a.instrument.security_id, a.instrument.segment.binary_code()))
                .collect(),
        )
    }

    fn owner(&self, option: ContractKey) -> Option<ContractKey> {
        let segment = ExchangeSegment::from_byte(option.1)?;
        if segment == ExchangeSegment::McxComm {
            // MCX OPTFUT owners are expiry-paired FUTCOM keys resolved via
            // `McxContractsDay`, never NSE's equity/index underlying map.
            return None;
        }
        let owner = crate::contract_underlying_map::global_contract_underlying_map()
            .owner_of(option.0, segment)?;
        let segment = match owner.family {
            OptionFamily::Index => ExchangeSegment::IdxI,
            OptionFamily::Stock => ExchangeSegment::NseEquity,
        };
        Some((owner.underlying_id, segment.binary_code()))
    }

    fn spot(&self, key: ContractKey) -> Option<Spot> {
        let store = self.spots.as_ref()?;
        let segment = ExchangeSegment::from_byte(key.1)?;
        let (paise, exchange_secs) = store.latest_paise_and_secs(key.0, segment)?;
        Some(Spot {
            paise,
            trade_ist_secs: i64::from(exchange_secs),
        })
    }

    fn yesterday(&self, day: NaiveDate) -> Option<Arc<YesterdayOpenInterest>> {
        yesterday::yesterday_for(day)
    }
}

/// Single-probe packet classification result on the option-chain worker hot
/// path (Wave 48 H2).
enum PacketRoute {
    SkipNonOption,
    Option { owner: Option<ContractKey> },
}

/// The thread's state between passes.
struct Worker {
    keeper: ChainKeeper,
    rx: FrameRingReceiver<ChainPacket>,
    watched: Vec<ContractKey>,
    /// The file the present layout was built from.
    facts: Option<Arc<ContractFactsDay>>,
    /// Today's contract file loaded eagerly on the first pass (before `:02`
    /// builds a layout) so known futures are filtered at the top of `rx` drain
    /// and never enter `carry` or `keeper.held`. Kept separate from `facts` so
    /// `same_file` in `refresh_layout` never skips building the initial layout.
    filter_facts: Option<Arc<ContractFactsDay>>,
    /// The MCX commodity table the present layout was built from.
    mcx: Option<Arc<McxContractsDay>>,
    /// Today's MCX commodity table loaded eagerly on the first pass so known
    /// `FUTCOM` futures are filtered out of `rx` and `carry` immediately.
    filter_mcx: Option<Arc<McxContractsDay>>,
    /// The IST day of the most recent pass (`None` before the first).
    day: Option<i64>,
    /// Set when a pass rolls over IST midnight so `run` publishes a cleared
    /// snapshot for the new day.
    rolled_cleared: Option<i64>,
    old_after_secs: u32,
    /// The minute last looked at.
    minute: Option<i64>,
    /// Something changed since the last picture.
    changed: bool,
    /// When the newest packet read so far arrived, IST epoch nanoseconds.
    newest_ist_ns: i64,
    /// Packets arriving strictly after the minute waiting to be pictured
    /// (`received_ist_ns > (minute + 60) * NANOS_PER_SEC`), held with their
    /// receipt-time spot and loss deadline until after `keeper.picture()`.
    /// Bounded by [`MAX_CARRY_PACKETS`].
    carry: Vec<(ChainPacket, Option<i64>, i64)>,
    /// Persistent scratch buffer swapped with `carry` on each 100 ms pass so
    /// filtering carried packets never allocates per pass.
    carry_scratch: Vec<(ChainPacket, Option<i64>, i64)>,
    /// The minute boundary (`boundary_ns`) that carried packets are waiting
    /// past (`0` when `carry` is empty). Guards the pre-pass replay so ~20
    /// in-window 100 ms passes during the 2 s settle window do O(0) work on
    /// `carry` until `boundary_ns` advances or `awaiting_picture` clears.
    carry_boundary_ns: i64,
    /// Cumulative packets dropped because `carry` reached [`MAX_CARRY_PACKETS`].
    carry_dropped: u64,
}

/// Hard bound on next-minute packets held in [`Worker::carry`] across the
/// 2 s minute-boundary settle window (matches [`RING_CAPACITY`]).
const MAX_CARRY_PACKETS: usize = 65_536;
/// Steady-state capacity retained by [`Worker::carry`] and
/// [`Worker::carry_scratch`] once empty after a burst (~2.7 s at 1,500 pkt/s).
const CARRY_STEADY_CAP: usize = 4_096;

impl Worker {
    fn new(rx: FrameRingReceiver<ChainPacket>, config: &ApplicationConfig) -> Self {
        Self {
            keeper: ChainKeeper::new(
                config.greeks.risk_free_rate,
                config.option_chain.old_after_secs,
            ),
            rx,
            watched: Vec::new(),
            facts: None,
            filter_facts: None,
            mcx: None,
            filter_mcx: None,
            day: None,
            rolled_cleared: None,
            old_after_secs: config.option_chain.old_after_secs,
            minute: None,
            changed: false,
            newest_ist_ns: i64::MIN,
            carry: Vec::new(),
            carry_scratch: Vec::new(),
            carry_boundary_ns: 0,
            carry_dropped: 0,
        }
    }

    fn active_mcx(&self) -> Option<&McxContractsDay> {
        self.filter_mcx.as_deref().or(self.mcx.as_deref())
    }

    fn is_known_non_option_in_facts(&self, security_id: u64, segment: u8) -> bool {
        self.filter_facts
            .as_deref()
            .or(self.facts.as_deref())
            .is_some_and(|f| {
                matches!(
                    f.lookup(security_id, segment),
                    ContractLookup::Known(cf) if !layout::is_admitted_option_fact(cf)
                )
            })
    }

    fn is_known_non_option(&self, security_id: u64, segment: u8) -> bool {
        if segment == EXCHANGE_SEGMENT_MCX_COMM
            && let Some(mcx) = self.active_mcx()
        {
            match mcx.classify_packet(security_id) {
                layout::McxPacketKind::Future => return true,
                layout::McxPacketKind::Option { .. } => return false,
                layout::McxPacketKind::UnknownOrAmbiguous => {}
            }
        }
        self.is_known_non_option_in_facts(security_id, segment)
    }

    /// Classifies an incoming packet and resolves its underlying owner in ONE
    /// `ahash` probe (collapsing the prior 11 SipHash probes per MCX packet;
    /// Wave 48 H2).
    fn classify_and_resolve_owner(
        &self,
        security_id: u64,
        segment: u8,
        sources: &impl Sources,
    ) -> PacketRoute {
        if segment == EXCHANGE_SEGMENT_MCX_COMM {
            if let Some(mcx) = self.active_mcx() {
                match mcx.classify_packet(security_id) {
                    layout::McxPacketKind::Future => return PacketRoute::SkipNonOption,
                    layout::McxPacketKind::Option { owner_key } => {
                        let owner = sources
                            .owner((security_id, segment))
                            .filter(|o| o.1 == EXCHANGE_SEGMENT_MCX_COMM)
                            .or(owner_key);
                        return PacketRoute::Option { owner };
                    }
                    layout::McxPacketKind::UnknownOrAmbiguous => {}
                }
            }
            if self.is_known_non_option_in_facts(security_id, segment) {
                return PacketRoute::SkipNonOption;
            }
            let owner = sources
                .owner((security_id, segment))
                .filter(|o| o.1 == EXCHANGE_SEGMENT_MCX_COMM);
            return PacketRoute::Option { owner };
        }
        if self.is_known_non_option_in_facts(security_id, segment) {
            return PacketRoute::SkipNonOption;
        }
        PacketRoute::Option {
            owner: sources.owner((security_id, segment)),
        }
    }

    fn prune_carry_facts(&mut self, facts: &ContractFactsDay) {
        if self.carry.is_empty() {
            return;
        }
        let keeper = &mut self.keeper;
        self.carry.retain(|(p, _, at_ns)| {
            if matches!(
                facts.lookup(p.security_id, p.segment),
                ContractLookup::Known(cf) if !layout::is_admitted_option_fact(cf)
            ) {
                keeper.note_loss(p.loss_seq, *at_ns);
                false
            } else {
                true
            }
        });
        if self.carry.is_empty() {
            self.carry_boundary_ns = 0;
        }
    }

    fn prune_carry_mcx(&mut self, mcx: &McxContractsDay) {
        if self.carry.is_empty() {
            return;
        }
        let keeper = &mut self.keeper;
        self.carry.retain(|(p, _, at_ns)| {
            if p.segment == EXCHANGE_SEGMENT_MCX_COMM && mcx.is_known_future(p.security_id) {
                keeper.note_loss(p.loss_seq, *at_ns);
                false
            } else {
                true
            }
        });
        if self.carry.is_empty() {
            self.carry_boundary_ns = 0;
        }
    }

    /// Applies an already-classified option packet to the keeper without
    /// re-probing `ContractFactsDay` or `McxContractsDay` (Wave 48 H2).
    fn apply_packet(&mut self, p: &ChainPacket, spot_paise: Option<i64>, loss_at_ns: i64) {
        self.keeper.note_loss(p.loss_seq, loss_at_ns);
        self.keeper.on_packet(p, spot_paise);
        if self
            .day
            .is_none_or(|d| p.received_ist_ns.div_euclid(SECS_PER_DAY * NANOS_PER_SEC) == d)
        {
            self.changed = true;
            self.newest_ist_ns = self.newest_ist_ns.max(p.received_ist_ns);
        }
    }

    /// Shrinks `carry` and `carry_scratch` back to [`CARRY_STEADY_CAP`] once
    /// `carry` has drained after a burst so peak 5+ MB allocations are not held
    /// indefinitely across quiet minutes.
    fn trim_carry_buffers(&mut self) {
        if !self.carry.is_empty() {
            return;
        }
        if self.carry.capacity() > CARRY_STEADY_CAP {
            self.carry.shrink_to(CARRY_STEADY_CAP);
        }
        if self.carry_scratch.is_empty() && self.carry_scratch.capacity() > CARRY_STEADY_CAP {
            self.carry_scratch.shrink_to(CARRY_STEADY_CAP);
        }
    }

    /// Consumes a pending IST midnight rollover and builds an empty cleared
    /// snapshot so `/chain` never shows yesterday's stale numbers after midnight.
    fn take_midnight_cleared(&mut self, now_ist_ns: i64) -> Option<ChainSnapshot> {
        let day = self.rolled_cleared.take()?;
        Some(ChainSnapshot {
            minute_ist_secs: day.saturating_mul(SECS_PER_DAY),
            built_ist_ns: now_ist_ns,
            since_ist_ns: None,
            packets_missed: 0,
            unplaced: 0,
            old_after_secs: self.old_after_secs,
            groups: Vec::new(),
            rows: Vec::new(),
        })
    }

    /// One pass: takes what arrived, and once a minute makes the picture.
    /// `None` when no new one was made (nothing arrived, or nothing to show).
    fn pass(
        &mut self,
        now_ist_ns: i64,
        missed: u32,
        sources: &mut impl Sources,
        pause: impl FnMut(),
    ) -> Option<ChainSnapshot> {
        let now = now_ist_ns.div_euclid(NANOS_PER_SEC);
        let day = session_day_ist(now);
        if self.day.is_some_and(|prev| prev != day) {
            self.carry.clear();
            self.carry_scratch.clear();
            self.carry.shrink_to_fit();
            self.carry_scratch.shrink_to_fit();
            self.carry_boundary_ns = 0;
            self.facts = None;
            self.filter_facts = None;
            self.mcx = None;
            self.filter_mcx = None;
            self.changed = false;
            self.rolled_cleared = Some(day);
        }
        self.day = Some(day);
        self.keeper.roll_to(day);
        if self.filter_facts.is_none()
            && let Some(date) = ist_day_date(day)
            && let Some(f) = sources.facts(date)
        {
            self.keeper.prune_known_non_options(&f);
            self.prune_carry_facts(&f);
            self.filter_facts = Some(f);
        }
        if self.filter_mcx.is_none()
            && let Some(date) = ist_day_date(day)
            && let Some(m) = sources.mcx_contracts(date)
        {
            self.keeper.prune_known_mcx_futures(&m);
            self.prune_carry_mcx(&m);
            self.filter_mcx = Some(m);
        }
        let into = now.rem_euclid(60);
        let minute = now - into - 60;
        let awaiting_picture = self.minute != Some(minute);
        let boundary_ns = (now - into).saturating_mul(NANOS_PER_SEC);
        let loss_at_ns = now_ist_ns.saturating_add(NANOS_PER_SEC);
        // Apply any carried packets that now belong to the current or earlier
        // minute, reusing `carry_scratch` capacity across passes (zero heap churn).
        // Skip entirely during in-window 100 ms passes while `awaiting_picture`
        // holds for the same `carry_boundary_ns` (O(0) instead of copying every
        // carried packet back and forth ~20 times across the 2 s settle window).
        if !self.carry.is_empty() && (!awaiting_picture || boundary_ns > self.carry_boundary_ns) {
            self.carry_scratch.clear();
            std::mem::swap(&mut self.carry, &mut self.carry_scratch);
            self.carry_boundary_ns = 0;
            let mut carried = std::mem::take(&mut self.carry_scratch);
            for (p, spot_paise, at_ns) in carried.drain(..) {
                if self.is_known_non_option(p.security_id, p.segment) {
                    self.keeper.note_loss(p.loss_seq, at_ns);
                    continue;
                }
                if awaiting_picture && p.received_ist_ns > boundary_ns {
                    if self.carry.len() < MAX_CARRY_PACKETS {
                        if self.carry.is_empty() {
                            self.carry_boundary_ns = boundary_ns;
                        }
                        self.carry.push((p, spot_paise, at_ns));
                    } else {
                        self.carry_dropped = self.carry_dropped.saturating_add(1);
                        self.keeper.note_loss(p.loss_seq.wrapping_add(1), at_ns);
                    }
                } else {
                    self.apply_packet(&p, spot_paise, at_ns);
                }
            }
            self.carry_scratch = carried;
            self.trim_carry_buffers();
        }
        // No more than the ring holds, so a pass always ends.
        for _ in 0..RING_CAPACITY {
            let Some(p) = self.rx.try_recv() else { break };
            let owner = match self.classify_and_resolve_owner(p.security_id, p.segment, sources) {
                PacketRoute::SkipNonOption => {
                    self.keeper.note_loss(p.loss_seq, loss_at_ns);
                    continue;
                }
                PacketRoute::Option { owner } => owner,
            };
            let spot = owner
                .and_then(|key| sources.spot(key))
                // A spot already old when this packet came is not its spot,
                // even if the underlying trades again before the picture is made.
                .filter(|s| {
                    let at = p.received_ist_ns.div_euclid(NANOS_PER_SEC);
                    !greeks::spot_had_stopped_for_segment(p.segment, at, s.trade_ist_secs)
                })
                .map(|s| s.paise);
            // Hold packets arriving strictly after minute `minute`'s end
            // (`received_ist_ns > (minute + 60) * NANOS_PER_SEC`) until after
            // minute `minute`'s snapshot is built so next-minute trades never
            // bleed into minute `minute`.
            if awaiting_picture && p.received_ist_ns > boundary_ns {
                if self.carry.len() < MAX_CARRY_PACKETS {
                    if self.carry.is_empty() {
                        self.carry_boundary_ns = boundary_ns;
                    } else {
                        self.carry_boundary_ns = self.carry_boundary_ns.min(boundary_ns);
                    }
                    self.carry.push((p, spot, loss_at_ns));
                } else {
                    let dropped = self.carry_dropped.saturating_add(1);
                    self.carry_dropped = dropped;
                    self.keeper
                        .note_loss(p.loss_seq.wrapping_add(1), loss_at_ns);
                    if dropped == 1 || dropped.is_power_of_two() {
                        warn!(
                            dropped,
                            cap = MAX_CARRY_PACKETS,
                            "option chain: carry buffer full across minute boundary; dropping excess next-minute packet"
                        );
                    }
                }
            } else {
                // One second more: this pass began at `now_ist_ns`.
                self.apply_packet(&p, spot, loss_at_ns);
            }
        }
        if into < AFTER_MINUTE_SECS || !awaiting_picture {
            return None;
        }
        self.minute = Some(minute);
        let snapshot = if let Some(date) = ist_day_date(day) {
            self.refresh_layout(date, sources);
            if self.changed && minute.div_euclid(SECS_PER_DAY) == day {
                self.changed = false;
                let moment = Moment {
                    now_ist_ns,
                    minute_ist_secs: minute,
                    session: session_kind_of(Some(date)),
                    packets_missed: u64::from(missed).saturating_add(self.carry_dropped),
                };
                let yesterday = sources.yesterday(date);
                self.keeper
                    .picture(&moment, |k| sources.spot(k), yesterday.as_deref(), pause)
            } else {
                self.changed = false;
                None
            }
        } else {
            None
        };
        if !self.carry.is_empty() {
            let mut carried = std::mem::take(&mut self.carry);
            for (p, spot_paise, at_ns) in carried.drain(..) {
                self.apply_packet(&p, spot_paise, at_ns);
            }
            self.carry = carried;
            self.carry_boundary_ns = 0;
        }
        self.trim_carry_buffers();
        if snapshot.is_some() {
            self.rolled_cleared = None;
        }
        snapshot
    }

    /// Builds the layout again when the day's file or the sockets' list is
    /// new. O(1) when neither is.
    fn refresh_layout(&mut self, day: NaiveDate, sources: &mut impl Sources) {
        let moved = sources.moved_watch_list();
        let facts = sources.facts(day);
        let same_file = match (&self.facts, &facts) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        };
        if !same_file || self.filter_mcx.is_none() {
            self.filter_mcx = sources.mcx_contracts(day);
        }
        let mcx = self.filter_mcx.clone();
        let same_mcx = match (&self.mcx, &mcx) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        };
        if moved.is_none() && same_file && same_mcx {
            return;
        }
        if let Some(list) = moved {
            let mut option_capable: Vec<ContractKey> = list
                .into_iter()
                .filter(|k| tap::holds_options(k.1))
                .collect();
            option_capable.sort_unstable();
            option_capable.dedup();
            if same_file && same_mcx && option_capable == self.watched {
                return;
            }
            self.watched = option_capable;
        }
        self.facts = facts;
        self.mcx = mcx;
        if !same_mcx && let Some(mcx_day) = self.mcx.clone() {
            self.keeper.prune_known_mcx_futures(&mcx_day);
            self.prune_carry_mcx(&mcx_day);
        }
        // Without today's file the last layout of today stays.
        let Some(facts) = self.facts.clone() else {
            return;
        };
        if !same_file {
            self.filter_facts = Some(Arc::clone(&facts));
            self.keeper.prune_known_non_options(&facts);
            self.prune_carry_facts(&facts);
        }
        let layout = build_layout_with_mcx(&facts, self.mcx.as_deref(), &self.watched, |k| {
            sources.owner(k)
        });
        if same_file && same_mcx && self.keeper.layout_eq(&layout) {
            return;
        }
        info!(
            day = %layout.day,
            underlyings = layout.groups.len(),
            contracts = layout.rows.len(),
            unplaced = layout.unplaced,
            "option chain: today's list of contracts is ready"
        );
        self.keeper.set_layout(layout);
        self.changed = true;
    }
}

fn run(mut worker: Worker) {
    let mut sources = LiveSources::default();
    loop {
        sources.refresh();
        let now = crate::live_fill::wall_ist_ns();
        let picture = worker.pass(now, TAP.missed(), &mut sources, || {
            std::thread::sleep(SLICE_PAUSE);
        });
        if let Some(picture) = picture.map(Arc::new) {
            publish_option_chain(Arc::clone(&picture));
            save::save_minute(&picture);
        } else if let Some(cleared) = worker.take_midnight_cleared(now).map(Arc::new) {
            publish_option_chain(cleared);
        }
        std::thread::sleep(PASS_EVERY);
    }
}

/// Starts the chain's thread, once, before the live lane starts. With
/// `[option_chain] enabled` off it starts nothing and the tap stays off.
// TEST-EXEMPT: a thread around `Worker::pass`, which is tested; its call is pinned by tests/option_chain_isolation_guard.rs.
pub fn spawn(config: &Arc<ApplicationConfig>, calendar: &Arc<TradingCalendar>) {
    if !config.option_chain.enabled {
        return;
    }
    yesterday::spawn(config, calendar);
    let Some(rx) = TAP.arm(RING_CAPACITY) else {
        return;
    };
    let worker = Worker::new(rx, config);
    let started = std::thread::Builder::new()
        .name("tv-option-chain".to_owned())
        .spawn(move || run(worker));
    match started {
        Ok(_) => info!("option chain: started; the pages show it at /chain"),
        // The reading end went with the closure, so the tap drops its copies.
        Err(e) => {
            warn!(error = %e, "option chain: its thread did not start; prices and orders are not affected")
        }
    }
}

#[cfg(test)]
#[path = "worker_tests.rs"]
mod tests;

#[cfg(test)]
mod wave42_tests {
    use super::fixture::{NIFTY_IDS, NS, chain, facts, packet, ten, watched};
    use super::*;
    use tickvault_core::websocket::frame_ring::frame_ring;

    #[derive(Default)]
    struct TestSources {
        facts: Option<Arc<ContractFactsDay>>,
        moved: Option<Vec<ContractKey>>,
        spot: Option<i64>,
    }

    impl Sources for TestSources {
        fn facts(&self, day: NaiveDate) -> Option<Arc<ContractFactsDay>> {
            self.facts.clone().filter(|f| f.day == day)
        }
        fn moved_watch_list(&mut self) -> Option<Vec<ContractKey>> {
            self.moved.take()
        }
        fn owner(&self, _option: ContractKey) -> Option<ContractKey> {
            Some((13, 0))
        }
        fn spot(&self, _key: ContractKey) -> Option<Spot> {
            self.spot.map(|paise| Spot {
                paise,
                trade_ist_secs: ten(),
            })
        }
        fn yesterday(&self, _day: NaiveDate) -> Option<Arc<YesterdayOpenInterest>> {
            None
        }
    }

    fn test_app_config() -> ApplicationConfig {
        use figment::Figment;
        use figment::providers::{Format, Toml};
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/base.toml");
        Figment::new()
            .merge(Toml::file(path))
            .extract()
            .expect("config/base.toml must parse")
    }

    #[test]
    fn test_wave42_option_chain_minute_boundary_carry_and_midnight_clear() {
        let rows = chain(
            "OPTIDX",
            "NIFTY",
            20_261_229,
            &[2_400_000, 2_405_000],
            NIFTY_IDS,
        );
        let mut sources = TestSources {
            facts: Some(Arc::new(facts(&rows))),
            moved: Some(watched(&[NIFTY_IDS])),
            spot: Some(2_400_000),
        };
        let (tx, rx) = frame_ring(64);
        let mut w = Worker::new(rx, &test_app_config());

        // Seed minute M-1 (`ten - 120`) so `w.minute` is established.
        tx.try_send(packet(NIFTY_IDS, ten() - 70, 99.0, 100))
            .expect("send");
        assert!(w.pass((ten() - 58) * NS, 0, &mut sources, || {}).is_some());

        // Packet inside minute M (`ten - 60`..`ten`): price 100.00.
        tx.try_send(packet(NIFTY_IDS, ten() - 10, 100.0, 200))
            .expect("send");
        assert!(w.pass((ten() - 5) * NS, 0, &mut sources, || {}).is_none());

        // Next-minute packet arriving at M+60.5s (during 100ms passes before M+62s):
        // price 125.00 MUST NOT bleed into minute M's snapshot!
        let mut next_min_pkt = packet(NIFTY_IDS, ten() + 1, 125.0, 400);
        next_min_pkt.received_ist_ns = ten() * NS + 500_000_000;
        tx.try_send(next_min_pkt).expect("send");
        assert!(
            w.pass(ten() * NS + 600_000_000, 0, &mut sources, || {})
                .is_none(),
            "pass at M+60.6s holds next-minute packet in carry buffer"
        );
        assert_eq!(w.carry.len(), 1);

        // At M+62s: minute M snapshot MUST show price 100.00 (NOT 125.00!), and then
        // carry flushes into keeper for minute M+1.
        let pic_m = w
            .pass((ten() + 2) * NS, 0, &mut sources, || {})
            .expect("minute M snapshot");
        assert_eq!(pic_m.minute_ist_secs, ten() - 60);
        assert_eq!(
            pic_m.rows[0].last_paise,
            Some(10_000),
            "next-minute packet must not bleed into minute M snapshot"
        );
        assert!(
            w.carry.is_empty(),
            "carry must flush after minute M picture"
        );

        // At M+122s (with no further packets): minute M+1 shows the carried 125.00 price!
        let pic_next = w
            .pass((ten() + 62) * NS, 0, &mut sources, || {})
            .expect("minute M+1 snapshot from carry");
        assert_eq!(pic_next.minute_ist_secs, ten());
        assert_eq!(pic_next.rows[0].last_paise, Some(12_500));

        // Choice B rollover (Wave 49): `00:00:02 D+1` stays on Day D so winter
        // minute `23:59` is never wiped; `07:30:00 D+1` rolls cleanly and
        // `take_midnight_cleared` emits one empty cleared snapshot for Day D+1.
        let next_day_secs = (ten().div_euclid(SECS_PER_DAY) + 1) * SECS_PER_DAY;
        assert!(
            w.pass((next_day_secs + 2) * NS, 0, &mut sources, || {})
                .is_none()
        );
        assert!(
            w.take_midnight_cleared((next_day_secs + 2) * NS).is_none(),
            "00:00:02 D+1 must NOT roll over before 07:30 IST"
        );
        let roll_secs =
            next_day_secs + i64::from(crate::daily_archive_boot::ARCHIVE_WINDOW_END_SECS_IST);
        assert!(
            w.pass((roll_secs + 2) * NS, 0, &mut sources, || {})
                .is_none()
        );
        let cleared = w
            .take_midnight_cleared((roll_secs + 2) * NS)
            .expect("cleared snapshot on 07:30 IST Choice B session rollover");
        assert!(cleared.groups.is_empty() && cleared.rows.is_empty());
        assert_eq!(cleared.minute_ist_secs, next_day_secs);
        assert!(
            w.take_midnight_cleared((roll_secs + 3) * NS).is_none(),
            "cleared snapshot is emitted once per rollover"
        );
    }

    #[test]
    fn test_wave42_option_chain_carry_cap_and_scratch_reuse() {
        let rows = chain("OPTIDX", "NIFTY", 20_261_229, &[2_400_000], NIFTY_IDS);
        let mut sources = TestSources {
            facts: Some(Arc::new(facts(&rows))),
            moved: Some(watched(&[NIFTY_IDS])),
            spot: Some(2_400_000),
        };
        let (tx, rx) = frame_ring(16);
        let mut w = Worker::new(rx, &test_app_config());

        // Pre-fill `carry` to `MAX_CARRY_PACKETS` with next-minute packets.
        let mut next_pkt = packet(NIFTY_IDS, ten() + 1, 105.0, 300);
        next_pkt.received_ist_ns = ten() * NS + 500_000_000;
        w.carry
            .resize(MAX_CARRY_PACKETS, (next_pkt, Some(2_400_000), ten() * NS));
        let cap_before = w.carry.capacity();

        // Send 3 more next-minute packets at M+60.6s: carry must stay capped at
        // MAX_CARRY_PACKETS, drops counted, and carry_scratch retains capacity across passes.
        for i in 0..3 {
            let mut extra = next_pkt;
            extra.received_ist_ns = ten() * NS + 550_000_000 + i;
            tx.try_send(extra).expect("send");
        }
        assert!(
            w.pass(ten() * NS + 600_000_000, 0, &mut sources, || {})
                .is_none()
        );
        assert_eq!(w.carry.len(), MAX_CARRY_PACKETS);
        assert_eq!(w.carry_dropped, 3);
        assert!(w.carry_scratch.capacity() >= cap_before);
        let scratch_cap_after_first = w.carry_scratch.capacity();
        // A second 100 ms pass reuses the existing scratch buffer capacity.
        assert!(
            w.pass(ten() * NS + 700_000_000, 0, &mut sources, || {})
                .is_none()
        );
        assert_eq!(w.carry.len(), MAX_CARRY_PACKETS);
        assert_eq!(w.carry_scratch.capacity(), scratch_cap_after_first);
    }

    #[test]
    fn test_wave42_option_chain_in_window_passes_skip_carry_replay_and_trim_buffers() {
        let rows = chain("OPTIDX", "NIFTY", 20_261_229, &[2_400_000], NIFTY_IDS);
        let mut sources = TestSources {
            facts: Some(Arc::new(facts(&rows))),
            moved: Some(watched(&[NIFTY_IDS])),
            spot: Some(2_400_000),
        };
        let (tx, rx) = frame_ring(64);
        let mut w = Worker::new(rx, &test_app_config());

        // Seed minute M-1 so `w.minute` is established, then feed minute M.
        tx.try_send(packet(NIFTY_IDS, ten() - 70, 99.0, 100))
            .expect("send");
        assert!(w.pass((ten() - 58) * NS, 0, &mut sources, || {}).is_some());
        tx.try_send(packet(NIFTY_IDS, ten() - 10, 100.0, 200))
            .expect("send");
        assert!(w.pass((ten() - 5) * NS, 0, &mut sources, || {}).is_none());

        // Next-minute packet arrives at M+60.5s: pushed directly into `carry`
        // (recording `carry_boundary_ns == ten() * NS`) without touching `carry_scratch`.
        let mut next_pkt = packet(NIFTY_IDS, ten() + 1, 130.0, 400);
        next_pkt.received_ist_ns = ten() * NS + 400_000_000;
        tx.try_send(next_pkt).expect("send");
        assert!(
            w.pass(ten() * NS + 500_000_000, 0, &mut sources, || {})
                .is_none()
        );
        assert_eq!(w.carry.len(), 1);
        assert_eq!(w.carry_boundary_ns, ten() * NS);
        assert_eq!(w.carry_scratch.capacity(), 0);
        let ptr_before = w.carry.as_ptr();

        // ~15 in-window 100 ms passes before M+62s MUST NOT swap or re-drain `carry`.
        for step in 6..=19 {
            assert!(
                w.pass(ten() * NS + step * 100_000_000, 0, &mut sources, || {})
                    .is_none()
            );
            assert_eq!(w.carry.len(), 1);
            assert_eq!(
                w.carry_scratch.capacity(),
                0,
                "in-window pass at +{step}00ms must skip pre-pass carry replay"
            );
            assert_eq!(w.carry.as_ptr(), ptr_before);
        }

        // Case 1: Advancing `boundary_ns` while `awaiting_picture` is still true
        // triggers pre-pass carry replay and applies carried packets <= new boundary.
        let mut w_advance = Worker::new(frame_ring(16).1, &test_app_config());
        w_advance.day = Some(ten().div_euclid(SECS_PER_DAY));
        w_advance.minute = Some(ten() - 120);
        w_advance
            .carry
            .push((next_pkt, Some(2_400_000), ten() * NS + 500_000_000));
        w_advance.carry_boundary_ns = ten() * NS;
        assert!(
            w_advance
                .pass((ten() + 60) * NS + 500_000_000, 0, &mut sources, || {})
                .is_none()
        );
        assert!(
            w_advance.carry.is_empty(),
            "advancing boundary_ns must drain carried packets belonging to <= new boundary"
        );
        assert_eq!(w_advance.carry_boundary_ns, 0);
        assert!(w_advance.changed);

        // Case 2: Clearing `awaiting_picture` at M+62s builds minute M cleanly,
        // flushes `carry` immediately, resets `carry_boundary_ns`, and trims
        // oversized empty buffers back to `CARRY_STEADY_CAP`.
        w.carry.reserve(MAX_CARRY_PACKETS);
        w.carry_scratch.reserve(MAX_CARRY_PACKETS);
        assert!(w.carry.capacity() > CARRY_STEADY_CAP);
        assert!(w.carry_scratch.capacity() > CARRY_STEADY_CAP);

        let pic_m = w
            .pass((ten() + 2) * NS, 0, &mut sources, || {})
            .expect("minute M snapshot");
        assert_eq!(pic_m.rows[0].last_paise, Some(10_000));
        assert!(w.carry.is_empty());
        assert_eq!(w.carry_boundary_ns, 0);
        assert!(
            w.carry.capacity() <= CARRY_STEADY_CAP,
            "oversized carry buffer must shrink after draining"
        );
        assert!(
            w.carry_scratch.capacity() <= CARRY_STEADY_CAP,
            "oversized carry_scratch buffer must shrink after draining"
        );

        // Case 3: If `carry` holds a packet when `awaiting_picture` is already false,
        // the next pass immediately drains it via `!awaiting_picture`.
        let mut extra_pkt = packet(NIFTY_IDS, ten() + 3, 135.0, 450);
        extra_pkt.received_ist_ns = (ten() + 3) * NS;
        w.carry.push((extra_pkt, Some(2_400_000), (ten() + 3) * NS));
        w.carry_boundary_ns = ten() * NS;
        assert!(w.pass((ten() + 3) * NS, 0, &mut sources, || {}).is_none());
        assert!(w.carry.is_empty());
        assert_eq!(w.carry_boundary_ns, 0);

        // Choice B session rollover at 07:30 IST frees carry buffers completely.
        let roll_secs = (ten().div_euclid(SECS_PER_DAY) + 1) * SECS_PER_DAY
            + i64::from(crate::daily_archive_boot::ARCHIVE_WINDOW_END_SECS_IST);
        assert!(
            w.pass((roll_secs + 2) * NS, 0, &mut sources, || {})
                .is_none()
        );
        assert_eq!(w.carry.capacity(), 0);
        assert_eq!(w.carry_scratch.capacity(), 0);
        assert_eq!(w.carry_boundary_ns, 0);
    }
}

#[cfg(test)]
mod wave46_tests {
    use tickvault_common::constants::{EXCHANGE_SEGMENT_BSE_FNO, EXCHANGE_SEGMENT_NSE_FNO};
    use tickvault_core::websocket::frame_ring::frame_ring;

    use super::fixture::{NIFTY_IDS, NS, chain, facts, packet, ten};
    use super::*;
    use crate::dhan_contract_universe::ContractRow;

    #[derive(Default)]
    struct TestSources {
        facts: Option<Arc<ContractFactsDay>>,
        moved: Option<Vec<ContractKey>>,
        spot: Option<i64>,
    }

    impl Sources for TestSources {
        fn facts(&self, day: NaiveDate) -> Option<Arc<ContractFactsDay>> {
            self.facts.clone().filter(|f| f.day == day)
        }
        fn moved_watch_list(&mut self) -> Option<Vec<ContractKey>> {
            self.moved.take()
        }
        fn owner(&self, _option: ContractKey) -> Option<ContractKey> {
            Some((13, 0))
        }
        fn spot(&self, _key: ContractKey) -> Option<Spot> {
            self.spot.map(|paise| Spot {
                paise,
                trade_ist_secs: ten(),
            })
        }
        fn yesterday(&self, _day: NaiveDate) -> Option<Arc<YesterdayOpenInterest>> {
            None
        }
    }

    fn test_app_config() -> ApplicationConfig {
        use figment::Figment;
        use figment::providers::{Format, Toml};
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/base.toml");
        Figment::new()
            .merge(Toml::file(path))
            .extract()
            .expect("config/base.toml must parse")
    }

    fn future_row(id: u64, exchange: &str, class: &str, underlying: &str, lot: u32) -> ContractRow {
        ContractRow {
            i: id,
            x: exchange.into(),
            c: class.into(),
            e: 20_261_229,
            s: 0,
            l: String::new(),
            u: underlying.into(),
            z: lot,
        }
    }

    fn mixed_facts() -> Arc<ContractFactsDay> {
        let mut rows = chain(
            "OPTIDX",
            "NIFTY",
            20_261_229,
            &[2_400_000, 2_405_000],
            NIFTY_IDS,
        );
        rows.push(future_row(50_001, "NSE", "FUTIDX", "NIFTY", 75));
        rows.push(future_row(50_002, "NSE", "FUTSTK", "RELIANCE", 500));
        rows.push(future_row(60_001, "BSE", "FUTIDX", "SENSEX", 20));
        Arc::new(facts(&rows))
    }

    #[test]
    fn test_wave46_apply_packet_ignores_known_futures_once_facts_loaded() {
        let table = mixed_facts();
        let watched = vec![
            (NIFTY_IDS, EXCHANGE_SEGMENT_NSE_FNO),
            (50_001, EXCHANGE_SEGMENT_NSE_FNO),
            (50_002, EXCHANGE_SEGMENT_NSE_FNO),
            (60_001, EXCHANGE_SEGMENT_BSE_FNO),
        ];
        let mut sources = TestSources {
            facts: Some(table),
            moved: Some(watched),
            spot: Some(2_400_000),
        };
        let (tx, rx) = frame_ring(64);
        let mut w = Worker::new(rx, &test_app_config());

        // Establish facts and initial snapshot at M-1.
        tx.try_send(packet(NIFTY_IDS, ten() - 70, 99.0, 100))
            .expect("send");
        let initial = w
            .pass((ten() - 58) * NS, 0, &mut sources, || {})
            .expect("initial snapshot");
        assert_eq!(initial.unplaced, 0);
        assert_eq!(initial.groups.len(), 1);
        assert!(!w.changed);

        // Once facts are loaded, NSE and BSE future packets are ignored by
        // `apply_packet` without touching `keeper` or setting `changed = true`.
        let nse_idx_fut = packet(50_001, ten() - 20, 24_050.0, 150);
        let nse_stk_fut = packet(50_002, ten() - 19, 1_305.0, 500);
        let mut bse_idx_fut = packet(60_001, ten() - 18, 79_500.0, 40);
        bse_idx_fut.segment = EXCHANGE_SEGMENT_BSE_FNO;
        for pkt in [nse_idx_fut, nse_stk_fut, bse_idx_fut] {
            tx.try_send(pkt).expect("send");
        }
        assert!(w.pass((ten() - 10) * NS, 0, &mut sources, || {}).is_none());
        assert!(!w.changed);
        assert!(
            w.keeper
                .reading((50_001, EXCHANGE_SEGMENT_NSE_FNO))
                .is_none()
        );
        assert!(
            w.keeper
                .reading((50_002, EXCHANGE_SEGMENT_NSE_FNO))
                .is_none()
        );
        assert!(
            w.keeper
                .reading((60_001, EXCHANGE_SEGMENT_BSE_FNO))
                .is_none()
        );
        // No new snapshot at M+2s because only ignored future packets arrived.
        assert!(w.pass((ten() + 2) * NS, 0, &mut sources, || {}).is_none());

        // An option packet still updates keeper and produces the next snapshot.
        tx.try_send(packet(NIFTY_IDS, ten() + 10, 102.0, 200))
            .expect("send");
        let next = w
            .pass((ten() + 62) * NS, 0, &mut sources, || {})
            .expect("option update snapshot");
        assert_eq!(next.rows[0].last_paise, Some(10_200));
    }

    #[test]
    fn test_wave46_early_boot_futures_are_pruned_when_facts_load() {
        let watched = vec![
            (NIFTY_IDS, EXCHANGE_SEGMENT_NSE_FNO),
            (50_001, EXCHANGE_SEGMENT_NSE_FNO),
            (60_001, EXCHANGE_SEGMENT_BSE_FNO),
        ];
        let mut sources = TestSources {
            facts: None,
            moved: Some(watched),
            spot: Some(2_400_000),
        };
        let (tx, rx) = frame_ring(64);
        let mut w = Worker::new(rx, &test_app_config());

        // Early-boot packets arrive before `facts` is loaded.
        let opt_pkt = packet(NIFTY_IDS, ten() - 70, 100.0, 100);
        let nse_fut = packet(50_001, ten() - 69, 24_050.0, 150);
        let mut bse_fut = packet(60_001, ten() - 68, 79_500.0, 40);
        bse_fut.segment = EXCHANGE_SEGMENT_BSE_FNO;
        for pkt in [opt_pkt, nse_fut, bse_fut] {
            tx.try_send(pkt).expect("send");
        }
        assert!(w.pass((ten() - 58) * NS, 0, &mut sources, || {}).is_none());
        assert!(
            w.keeper
                .reading((NIFTY_IDS, EXCHANGE_SEGMENT_NSE_FNO))
                .is_some()
        );
        assert!(
            w.keeper
                .reading((50_001, EXCHANGE_SEGMENT_NSE_FNO))
                .is_some()
        );
        assert!(
            w.keeper
                .reading((60_001, EXCHANGE_SEGMENT_BSE_FNO))
                .is_some()
        );

        // Installing `facts` evicts early-boot futures while keeping the option
        // reading intact for the snapshot.
        sources.facts = Some(mixed_facts());
        let snap = w
            .pass((ten() + 2) * NS, 0, &mut sources, || {})
            .expect("snapshot once facts load");
        assert_eq!(snap.unplaced, 0);
        assert_eq!(snap.groups.len(), 1);
        assert_eq!(snap.rows[0].last_paise, Some(10_000));
        assert!(
            w.keeper
                .reading((NIFTY_IDS, EXCHANGE_SEGMENT_NSE_FNO))
                .is_some()
        );
        assert!(
            w.keeper
                .reading((50_001, EXCHANGE_SEGMENT_NSE_FNO))
                .is_none()
        );
        assert!(
            w.keeper
                .reading((60_001, EXCHANGE_SEGMENT_BSE_FNO))
                .is_none()
        );
    }

    #[test]
    fn test_wave46_settle_window_futures_never_enter_carry_or_poison_loss() {
        use std::cell::Cell;

        struct CountingSources {
            inner: TestSources,
            owner_calls: Cell<usize>,
            spot_calls: Cell<usize>,
        }

        impl Sources for CountingSources {
            fn facts(&self, day: NaiveDate) -> Option<Arc<ContractFactsDay>> {
                self.inner.facts(day)
            }
            fn moved_watch_list(&mut self) -> Option<Vec<ContractKey>> {
                self.inner.moved_watch_list()
            }
            fn owner(&self, option: ContractKey) -> Option<ContractKey> {
                self.owner_calls.set(self.owner_calls.get() + 1);
                self.inner.owner(option)
            }
            fn spot(&self, key: ContractKey) -> Option<Spot> {
                self.spot_calls.set(self.spot_calls.get() + 1);
                self.inner.spot(key)
            }
            fn yesterday(&self, day: NaiveDate) -> Option<Arc<YesterdayOpenInterest>> {
                self.inner.yesterday(day)
            }
        }

        let watched = vec![
            (NIFTY_IDS, EXCHANGE_SEGMENT_NSE_FNO),
            (50_001, EXCHANGE_SEGMENT_NSE_FNO),
            (60_001, EXCHANGE_SEGMENT_BSE_FNO),
        ];
        let mut sources = CountingSources {
            inner: TestSources {
                facts: Some(mixed_facts()),
                moved: Some(watched),
                spot: Some(2_400_000),
            },
            owner_calls: Cell::new(0),
            spot_calls: Cell::new(0),
        };
        let (tx, rx) = frame_ring(2_048);
        let mut w = Worker::new(rx, &test_app_config());

        // Seed minute M-1 so `w.minute` and initial option layout are active.
        tx.try_send(packet(NIFTY_IDS, ten() - 70, 100.0, 650))
            .expect("send");
        assert!(w.pass((ten() - 58) * NS, 0, &mut sources, || {}).is_some());

        // Seed minute M with an option reading (bid 99.5, ask 100.5, vol 650)
        // at `ten() - 1` so the next-minute ask trade at `ten() + 1` is within
        // `BOOK_NEAR_TRADE_SECS` (2s) and classifies as buyer flow.
        tx.try_send(packet(NIFTY_IDS, ten() - 1, 100.0, 650))
            .expect("send");
        assert!(
            w.pass(ten() * NS - 500_000_000, 0, &mut sources, || {})
                .is_none()
        );

        // Reset counters before blasting > MAX_CARRY_PACKETS future packets
        // during the `:00..:02` settle window (`received_ist_ns > boundary_ns`).
        sources.owner_calls.set(0);
        sources.spot_calls.set(0);
        let mut nse_fut = packet(50_001, ten() + 1, 24_050.0, 150);
        nse_fut.received_ist_ns = ten() * NS + 200_000_000;
        let mut bse_fut = packet(60_001, ten() + 1, 79_500.0, 40);
        bse_fut.segment = EXCHANGE_SEGMENT_BSE_FNO;
        bse_fut.received_ist_ns = ten() * NS + 250_000_000;

        let total_futures = MAX_CARRY_PACKETS + 1_024;
        let batch = 1_024;
        let mut sent = 0usize;
        while sent < total_futures {
            let chunk = (total_futures - sent).min(batch);
            for i in 0..chunk {
                let pkt = if (sent + i).is_multiple_of(2) {
                    nse_fut
                } else {
                    bse_fut
                };
                tx.try_send(pkt).expect("ring room");
            }
            assert!(
                w.pass(ten() * NS + 600_000_000, 0, &mut sources, || {})
                    .is_none()
            );
            sent += chunk;
        }
        assert!(
            w.carry.is_empty(),
            "known futures during settle window must never enter carry"
        );
        assert_eq!(
            w.carry_dropped, 0,
            "known futures must never trigger carry overflow drops"
        );
        assert_eq!(
            sources.owner_calls.get(),
            0,
            "known futures must bypass sources.owner completely"
        );
        assert_eq!(
            sources.spot_calls.get(),
            0,
            "known futures must bypass sources.spot completely"
        );

        // Next-minute option trade at ask (100.5, +65 shares) during settle window
        // must enter carry cleanly and classify as buyer flow (proving note_loss was
        // never poisoned by >MAX_CARRY_PACKETS futures).
        let mut opt_next = packet(NIFTY_IDS, ten() + 1, 100.5, 715);
        opt_next.received_ist_ns = ten() * NS + 800_000_000;
        tx.try_send(opt_next).expect("send");
        assert!(
            w.pass(ten() * NS + 900_000_000, 0, &mut sources, || {})
                .is_none()
        );
        assert_eq!(w.carry.len(), 1);

        let pic_m = w
            .pass((ten() + 2) * NS, 0, &mut sources, || {})
            .expect("minute M snapshot");
        assert_eq!(pic_m.packets_missed, 0);
        assert!(w.carry.is_empty());

        let pic_m1 = w
            .pass((ten() + 62) * NS, 0, &mut sources, || {})
            .expect("minute M+1 snapshot from carried option");
        let flow = pic_m1.rows[0].flow.expect("whole minute flow");
        assert_eq!(
            (flow.buyer, flow.seller, flow.not_known),
            (65, 0, 0),
            "note_loss must not be poisoned by filtered future traffic"
        );

        // Real ring-loss bump arriving on a filtered future packet at +79s IS observed
        // by `note_loss` (pinning `lost_by_ist_ns` to +80s) so clean option trades arriving
        // later at +85s..+86s with the same `loss_seq = 1` are NOT falsely tainted.
        // (Without calling `note_loss` on the filtered future, `opt_pre_gap` at +85s would
        // first observe `loss_seq = 1`, set `lost_by_ist_ns` to +87s, and misclassify
        // `opt_post_gap` at +86s as `(0, 0, 65)` instead of `(65, 0, 0)`.)
        let mut fut_with_loss = packet(50_001, ten() + 79, 24_060.0, 200);
        fut_with_loss.loss_seq = 1;
        tx.try_send(fut_with_loss).expect("send");
        assert!(w.pass((ten() + 79) * NS, 0, &mut sources, || {}).is_none());

        let mut opt_pre_gap = packet(NIFTY_IDS, ten() + 85, 100.0, 715);
        opt_pre_gap.loss_seq = 1;
        tx.try_send(opt_pre_gap).expect("send");
        let mut opt_post_gap = packet(NIFTY_IDS, ten() + 86, 100.5, 780);
        opt_post_gap.loss_seq = 1;
        tx.try_send(opt_post_gap).expect("send");
        assert!(w.pass((ten() + 86) * NS, 0, &mut sources, || {}).is_none());

        let pic_m2 = w
            .pass((ten() + 122) * NS, 0, &mut sources, || {})
            .expect("minute M+2 snapshot");
        let flow_m2 = pic_m2.rows[0].flow.expect("whole minute flow");
        assert_eq!(
            (flow_m2.buyer, flow_m2.seller, flow_m2.not_known),
            (65, 0, 0),
            "filtered future at +79s must advance note_loss so +85s..+86s option pair is not falsely tainted"
        );
    }

    #[test]
    fn test_wave46_eager_filter_facts_drops_futures_on_first_pass_and_builds_layout_at_02() {
        let watched = vec![
            (NIFTY_IDS, EXCHANGE_SEGMENT_NSE_FNO),
            (50_001, EXCHANGE_SEGMENT_NSE_FNO),
            (60_001, EXCHANGE_SEGMENT_BSE_FNO),
        ];
        let mut sources = TestSources {
            facts: Some(mixed_facts()),
            moved: Some(watched),
            spot: Some(2_400_000),
        };
        let (tx, rx) = frame_ring(64);
        let mut w = Worker::new(rx, &test_app_config());

        // On the VERY FIRST pass (before `:02` layout build), eager `filter_facts`
        // loads today's contract facts and drops NSE + BSE futures immediately,
        // leaving `w.facts` as `None` so `:02` still runs `build_layout`.
        let nse_fut = packet(50_001, ten() - 1, 24_050.0, 150);
        let mut bse_fut = packet(60_001, ten() - 1, 79_500.0, 40);
        bse_fut.segment = EXCHANGE_SEGMENT_BSE_FNO;
        tx.try_send(nse_fut).expect("send");
        tx.try_send(bse_fut).expect("send");
        assert!(
            w.pass(ten() * NS + 500_000_000, 0, &mut sources, || {})
                .is_none()
        );
        assert!(w.filter_facts.is_some());
        assert!(
            w.facts.is_none(),
            "layout facts must stay None until refresh_layout runs at :02"
        );
        assert!(w.carry.is_empty());
        assert!(!w.changed);
        assert!(
            w.keeper
                .reading((50_001, EXCHANGE_SEGMENT_NSE_FNO))
                .is_none()
        );
        assert!(
            w.keeper
                .reading((60_001, EXCHANGE_SEGMENT_BSE_FNO))
                .is_none()
        );

        // At `:02`, `refresh_layout` still builds the real option layout and emits
        // the initial snapshot even though `filter_facts` was loaded earlier.
        tx.try_send(packet(NIFTY_IDS, ten() - 1, 100.0, 650))
            .expect("send");
        let snap = w
            .pass((ten() + 2) * NS, 0, &mut sources, || {})
            .expect("real option layout must build at :02");
        assert!(w.facts.is_some());
        assert_eq!(snap.unplaced, 0);
        assert_eq!(snap.groups.len(), 1);
        assert_eq!(snap.rows[0].last_paise, Some(10_000));

        // Choice B session rollover at 07:30 IST clears both `facts` and `filter_facts`.
        let roll_secs = (ten().div_euclid(SECS_PER_DAY) + 1) * SECS_PER_DAY
            + i64::from(crate::daily_archive_boot::ARCHIVE_WINDOW_END_SECS_IST);
        assert!(
            w.pass((roll_secs + 2) * NS, 0, &mut sources, || {})
                .is_none()
        );
        assert!(w.facts.is_none());
        assert!(w.filter_facts.is_none());
    }

    #[test]
    fn test_wave46_spot_and_future_only_watched_churn_skips_layout_rebuild_and_snapshot() {
        let mut sources = TestSources {
            facts: Some(mixed_facts()),
            moved: Some(vec![(NIFTY_IDS, EXCHANGE_SEGMENT_NSE_FNO)]),
            spot: Some(2_400_000),
        };
        let (_tx, rx) = frame_ring(16);
        let mut w = Worker::new(rx, &test_app_config());

        // Initial layout build at M-1.
        let initial = w
            .pass((ten() - 58) * NS, 0, &mut sources, || {})
            .expect("initial layout snapshot");
        assert_eq!(initial.groups[0].contracts_watched, 1);
        assert!(!w.changed);

        // 1) Spot-only watched_book churn (adding SENSEX 51 IDX_I + NSE_EQ):
        //    must NOT set `changed = true` or emit a spurious snapshot.
        sources.moved = Some(vec![
            (NIFTY_IDS, EXCHANGE_SEGMENT_NSE_FNO),
            (51, 0),
            (13, 0),
            (2_885, 1),
        ]);
        assert!(
            w.pass((ten() + 2) * NS, 0, &mut sources, || {}).is_none(),
            "spot-only watched churn must not emit a spurious snapshot"
        );
        assert!(!w.changed);

        // 2) Future-only watched_book churn (adding NSE + BSE futures, then dropping one):
        //    must NOT set `changed = true` or emit a spurious snapshot.
        sources.moved = Some(vec![
            (NIFTY_IDS, EXCHANGE_SEGMENT_NSE_FNO),
            (50_001, EXCHANGE_SEGMENT_NSE_FNO),
            (50_002, EXCHANGE_SEGMENT_NSE_FNO),
            (60_001, EXCHANGE_SEGMENT_BSE_FNO),
        ]);
        assert!(
            w.pass((ten() + 62) * NS, 0, &mut sources, || {}).is_none(),
            "adding futures to watched_book must not emit a spurious snapshot"
        );
        assert!(!w.changed);

        sources.moved = Some(vec![
            (NIFTY_IDS, EXCHANGE_SEGMENT_NSE_FNO),
            (60_001, EXCHANGE_SEGMENT_BSE_FNO),
        ]);
        assert!(
            w.pass((ten() + 122) * NS, 0, &mut sources, || {}).is_none(),
            "removing expired futures from watched_book must not emit a spurious snapshot"
        );
        assert!(!w.changed);

        // 3) Genuine option watch-list change STILL updates layout and emits snapshot.
        sources.moved = Some(vec![
            (NIFTY_IDS, EXCHANGE_SEGMENT_NSE_FNO),
            (NIFTY_IDS + 1, EXCHANGE_SEGMENT_NSE_FNO),
            (60_001, EXCHANGE_SEGMENT_BSE_FNO),
        ]);
        let updated = w
            .pass((ten() + 182) * NS, 0, &mut sources, || {})
            .expect("adding a real option must update layout and emit snapshot");
        assert_eq!(updated.groups[0].contracts_watched, 2);
    }
}

#[cfg(test)]
mod wave47_tests {
    use std::collections::HashMap;

    use tickvault_common::constants::{
        CSV_EXCHANGE_MCX, CSV_INSTRUMENT_FUTCOM, CSV_INSTRUMENT_OPTFUT, EXCHANGE_SEGMENT_BSE_EQ,
        EXCHANGE_SEGMENT_BSE_FNO, EXCHANGE_SEGMENT_MCX_COMM, EXCHANGE_SEGMENT_NSE_FNO,
    };
    use tickvault_core::websocket::frame_ring::frame_ring;

    use super::fixture::{NIFTY_IDS, NS, chain, facts, packet, ten, today};
    use super::layout::McxContractsDay;
    use super::*;
    use crate::dhan_contract_universe::ContractRow;

    struct McxSources {
        facts: Option<Arc<ContractFactsDay>>,
        mcx: Option<Arc<McxContractsDay>>,
        moved: Option<Vec<ContractKey>>,
        spots: HashMap<ContractKey, Spot>,
    }

    impl Sources for McxSources {
        fn facts(&self, day: NaiveDate) -> Option<Arc<ContractFactsDay>> {
            self.facts.clone().filter(|f| f.day == day)
        }
        fn mcx_contracts(&self, day: NaiveDate) -> Option<Arc<McxContractsDay>> {
            self.mcx.clone().filter(|m| m.day == Some(day))
        }
        fn moved_watch_list(&mut self) -> Option<Vec<ContractKey>> {
            self.moved.take()
        }
        fn owner(&self, option: ContractKey) -> Option<ContractKey> {
            // Mirror LiveSources: NSE returns NIFTY spot, BSE returns SENSEX spot,
            // MCX returns None so Worker resolves MCX front-month FUTCOM via
            // McxContractsDay.
            if option.1 == EXCHANGE_SEGMENT_NSE_FNO {
                Some((13, 0))
            } else if option.1 == EXCHANGE_SEGMENT_BSE_FNO {
                Some((51, 0))
            } else {
                None
            }
        }
        fn spot(&self, key: ContractKey) -> Option<Spot> {
            self.spots.get(&key).copied()
        }
        fn yesterday(&self, _day: NaiveDate) -> Option<Arc<YesterdayOpenInterest>> {
            None
        }
    }

    fn test_app_config() -> ApplicationConfig {
        use figment::Figment;
        use figment::providers::{Format, Toml};
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/base.toml");
        Figment::new()
            .merge(Toml::file(path))
            .extract()
            .expect("config/base.toml must parse")
    }

    fn mcx_row(
        id: u64,
        class: &str,
        underlying: &str,
        expiry: u32,
        strike: i64,
        leg: &str,
    ) -> ContractRow {
        ContractRow {
            i: id,
            x: CSV_EXCHANGE_MCX.into(),
            c: class.into(),
            e: expiry,
            s: strike,
            l: leg.into(),
            u: underlying.into(),
            z: 100,
        }
    }

    #[test]
    fn test_wave47_worker_mcx_evening_chain_pairs_front_month_futcom_filters_futures_and_isolates_ids()
     {
        // 22:00 IST on 2026-12-24 (`ten()` is 10:00 IST -> +12 hours).
        let evening = ten() + 12 * 3_600;
        let expiry = 20_261_229;

        // Share security_id = NIFTY_IDS across NSE_FNO, BSE_FNO, and MCX_COMM.
        let mut nse_bse_rows = chain(
            "OPTIDX",
            "NIFTY",
            expiry,
            &[2_400_000, 2_405_000],
            NIFTY_IDS,
        );
        // BSE SENSEX OPTIDX on BSE_FNO (same ids as NSE NIFTY & MCX CRUDEOIL).
        for (id, strike, leg) in [
            (NIFTY_IDS, 8_000_000, "CE"),
            (NIFTY_IDS + 1, 8_000_000, "PE"),
            (NIFTY_IDS + 2, 8_010_000, "CE"),
            (NIFTY_IDS + 3, 8_010_000, "PE"),
        ] {
            nse_bse_rows.push(ContractRow {
                i: id,
                x: "BSE".into(),
                c: "OPTIDX".into(),
                e: expiry,
                s: strike,
                l: leg.into(),
                u: "SENSEX".into(),
                z: 20,
            });
        }
        // BSE SENSEX FUTIDX on BSE_FNO -> must STILL be pruned!
        nse_bse_rows.push(ContractRow {
            i: 60_001,
            x: "BSE".into(),
            c: "FUTIDX".into(),
            e: expiry,
            s: 0,
            l: String::new(),
            u: "SENSEX".into(),
            z: 20,
        });
        // Unauthorized BSE BANKEX OPTIDX on BSE_FNO -> pruned by ContractFactsDay!
        nse_bse_rows.push(ContractRow {
            i: 70_002,
            x: "BSE".into(),
            c: "OPTIDX".into(),
            e: expiry,
            s: 6_000_000,
            l: "CE".into(),
            u: "BANKEX".into(),
            z: 30,
        });

        let mcx_rows = vec![
            mcx_row(90_001, CSV_INSTRUMENT_FUTCOM, "CRUDEOIL", expiry, 0, ""),
            mcx_row(90_002, CSV_INSTRUMENT_FUTCOM, "CRUDEOIL", 20_270_128, 0, ""),
            mcx_row(
                NIFTY_IDS,
                CSV_INSTRUMENT_OPTFUT,
                "CRUDEOIL",
                expiry,
                600_000,
                "CE",
            ),
            mcx_row(
                NIFTY_IDS + 1,
                CSV_INSTRUMENT_OPTFUT,
                "CRUDEOIL",
                expiry,
                600_000,
                "PE",
            ),
            mcx_row(
                NIFTY_IDS + 2,
                CSV_INSTRUMENT_OPTFUT,
                "CRUDEOIL",
                expiry,
                605_000,
                "CE",
            ),
            mcx_row(
                NIFTY_IDS + 3,
                CSV_INSTRUMENT_OPTFUT,
                "CRUDEOIL",
                expiry,
                605_000,
                "PE",
            ),
        ];

        let mut spots = HashMap::new();
        spots.insert(
            (13, 0),
            Spot {
                paise: 2_400_000,
                trade_ist_secs: ten() + 5 * 3_600 + 1_795, // 15:29:55 IST
            },
        );
        spots.insert(
            (51, 0),
            Spot {
                paise: 8_000_000,
                trade_ist_secs: ten() + 5 * 3_600 + 1_795, // 15:29:55 IST
            },
        );
        spots.insert(
            (90_001, EXCHANGE_SEGMENT_MCX_COMM),
            Spot {
                paise: 600_000,
                trade_ist_secs: evening - 5,
            },
        );

        let mut sources = McxSources {
            facts: Some(Arc::new(facts(&nse_bse_rows))),
            mcx: Some(Arc::new(McxContractsDay::from_rows(&mcx_rows, today()))),
            moved: Some(vec![
                (NIFTY_IDS, EXCHANGE_SEGMENT_NSE_FNO),
                (NIFTY_IDS, EXCHANGE_SEGMENT_BSE_FNO), // BSE SENSEX OPTIDX -> admitted
                (60_001, EXCHANGE_SEGMENT_BSE_FNO),    // BSE SENSEX FUTIDX -> pruned
                (70_002, EXCHANGE_SEGMENT_BSE_FNO),    // BSE BANKEX OPTIDX -> refused/pruned
                (NIFTY_IDS, EXCHANGE_SEGMENT_MCX_COMM),
                (90_001, EXCHANGE_SEGMENT_MCX_COMM), // MCX FUTCOM -> ignored
                (70_001, EXCHANGE_SEGMENT_BSE_EQ), // non-option equity -> refused by tap::holds_options
            ]),
            spots,
        };
        let (tx, rx) = frame_ring(64);
        let mut w = Worker::new(rx, &test_app_config());

        // Send filtered packets (MCX FUTCOM, BSE SENSEX FUTIDX, BSE BANKEX OPTIDX) +
        // admitted packets (MCX OPTFUT + BSE SENSEX OPTIDX).
        let mut fut_pkt = packet(90_001, evening - 15, 6_000.0, 500);
        fut_pkt.segment = EXCHANGE_SEGMENT_MCX_COMM;
        let mut bse_fut_pkt = packet(60_001, evening - 14, 80_100.0, 40);
        bse_fut_pkt.segment = EXCHANGE_SEGMENT_BSE_FNO;
        let mut bse_bankex_pkt = packet(70_002, evening - 13, 250.0, 60);
        bse_bankex_pkt.segment = EXCHANGE_SEGMENT_BSE_FNO;
        let mut opt_pkt = packet(NIFTY_IDS, evening - 10, 140.0, 200);
        opt_pkt.segment = EXCHANGE_SEGMENT_MCX_COMM;
        let mut bse_opt_pkt = packet(NIFTY_IDS, evening - 8, 420.0, 100);
        bse_opt_pkt.segment = EXCHANGE_SEGMENT_BSE_FNO;
        for pkt in [fut_pkt, bse_fut_pkt, bse_bankex_pkt, opt_pkt, bse_opt_pkt] {
            tx.try_send(pkt).expect("send");
        }

        let snap = w
            .pass((evening + 2) * NS, 0, &mut sources, || {})
            .expect("evening MCX+BSE+NSE snapshot");
        assert_eq!(snap.unplaced, 0);
        assert!(
            w.keeper
                .reading((90_001, EXCHANGE_SEGMENT_MCX_COMM))
                .is_none(),
            "MCX FUTCOM must never enter keeper.held"
        );
        assert!(
            w.keeper
                .reading((60_001, EXCHANGE_SEGMENT_BSE_FNO))
                .is_none(),
            "BSE SENSEX FUTIDX must never enter keeper.held"
        );
        assert!(
            w.keeper
                .reading((70_002, EXCHANGE_SEGMENT_BSE_FNO))
                .is_none(),
            "unauthorized BSE BANKEX OPTIDX must never enter keeper.held"
        );
        assert!(
            w.keeper
                .reading((NIFTY_IDS, EXCHANGE_SEGMENT_MCX_COMM))
                .is_some()
        );
        assert!(
            w.keeper
                .reading((NIFTY_IDS, EXCHANGE_SEGMENT_BSE_FNO))
                .is_some()
        );
        assert!(
            w.keeper
                .reading((NIFTY_IDS, EXCHANGE_SEGMENT_NSE_FNO))
                .is_none(),
            "composite key isolation: MCX/BSE packets must not populate NSE reading for same id"
        );

        assert_eq!(snap.groups.len(), 3);
        assert!(snap.groups.iter().all(|g| &*g.underlying != "BANKEX"));

        let bse_group = snap
            .groups
            .iter()
            .find(|g| g.option_segment == EXCHANGE_SEGMENT_BSE_FNO)
            .expect("BSE SENSEX group");
        assert_eq!(&*bse_group.underlying, "SENSEX");
        assert_eq!(bse_group.underlying_key, Some((51, 0)));
        let bse_ce = &snap.rows[bse_group.rows.start];
        assert_eq!(bse_ce.segment, EXCHANGE_SEGMENT_BSE_FNO);
        assert_eq!(bse_ce.last_paise, Some(42_000));
        assert_eq!(bse_ce.spot_then_paise, Some(8_000_000));
        let bse_g = bse_ce.greeks.expect("BSE SENSEX Black-Scholes Greeks");
        assert!(bse_g.rho_per_rate_point > 0.0);

        let mcx_group = snap
            .groups
            .iter()
            .find(|g| g.option_segment == EXCHANGE_SEGMENT_MCX_COMM)
            .expect("MCX CRUDEOIL group");
        assert_eq!(&*mcx_group.underlying, "CRUDEOIL");
        assert_eq!(
            mcx_group.underlying_key,
            Some((90_001, EXCHANGE_SEGMENT_MCX_COMM))
        );
        let mcx_ce = &snap.rows[mcx_group.rows.start];
        assert_eq!(mcx_ce.segment, EXCHANGE_SEGMENT_MCX_COMM);
        assert_eq!(mcx_ce.spot_then_paise, Some(600_000));
        let g = mcx_ce.greeks.expect("MCX Black-76 Greeks at 22:00 IST");
        assert!(g.rho_per_rate_point < 0.0);

        // Choice B session rollover at 07:30 IST clears MCX caches alongside NSE facts.
        let next_day_secs = (evening.div_euclid(SECS_PER_DAY) + 1) * SECS_PER_DAY;
        assert!(
            w.pass((next_day_secs + 2) * NS, 0, &mut sources, || {})
                .is_none()
        );
        assert!(
            w.mcx.is_some() && w.filter_mcx.is_some(),
            "00:00:02 D+1 must NOT wipe MCX caches before 07:30 IST"
        );
        let roll_secs =
            next_day_secs + i64::from(crate::daily_archive_boot::ARCHIVE_WINDOW_END_SECS_IST);
        assert!(
            w.pass((roll_secs + 2) * NS, 0, &mut sources, || {})
                .is_none()
        );
        assert!(w.mcx.is_none());
        assert!(w.filter_mcx.is_none());
    }

    #[test]
    fn test_wave49_winter_2359_minute_pictured_at_000002_and_rolls_at_0730() {
        let day_d = ten().div_euclid(SECS_PER_DAY);
        let day_d_midnight = day_d * SECS_PER_DAY;
        let next_day_midnight = (day_d + 1) * SECS_PER_DAY;
        let min_2358 = day_d_midnight + 23 * 3_600 + 58 * 60;
        let min_2359 = day_d_midnight + 23 * 3_600 + 59 * 60;
        let expiry = 20_261_229;

        let nse_rows = chain("OPTIDX", "NIFTY", expiry, &[2_400_000], NIFTY_IDS);
        let mcx_rows = vec![
            mcx_row(90_001, CSV_INSTRUMENT_FUTCOM, "CRUDEOIL", expiry, 0, ""),
            mcx_row(
                NIFTY_IDS,
                CSV_INSTRUMENT_OPTFUT,
                "CRUDEOIL",
                expiry,
                600_000,
                "CE",
            ),
            mcx_row(
                NIFTY_IDS + 1,
                CSV_INSTRUMENT_OPTFUT,
                "CRUDEOIL",
                expiry,
                600_000,
                "PE",
            ),
        ];

        let mut spots = HashMap::new();
        spots.insert(
            (90_001, EXCHANGE_SEGMENT_MCX_COMM),
            Spot {
                paise: 600_000,
                trade_ist_secs: day_d_midnight + 23 * 3_600 + 54 * 60 + 55,
            },
        );
        let mut sources = McxSources {
            facts: Some(Arc::new(facts(&nse_rows))),
            mcx: Some(Arc::new(McxContractsDay::from_rows(&mcx_rows, today()))),
            moved: Some(vec![(NIFTY_IDS, EXCHANGE_SEGMENT_MCX_COMM)]),
            spots,
        };
        let (tx, rx) = frame_ring(64);
        let mut w = Worker::new(rx, &test_app_config());

        // Picture minute 23:58 at 23:59:02 so layout & DayHistory are active.
        let mut pkt_2358 = packet(NIFTY_IDS, min_2358 + 30, 140.0, 200);
        pkt_2358.segment = EXCHANGE_SEGMENT_MCX_COMM;
        tx.try_send(pkt_2358).expect("send 23:58");
        let pic_2358 = w
            .pass((min_2359 + 2) * NS, 0, &mut sources, || {})
            .expect("23:58 snapshot");
        assert_eq!(pic_2358.minute_ist_secs, min_2358);

        // Winter MCX minute 23:59 trade arrives at 23:59:30 D.
        let mut pkt_2359 = packet(NIFTY_IDS, min_2359 + 30, 145.0, 300);
        pkt_2359.segment = EXCHANGE_SEGMENT_MCX_COMM;
        tx.try_send(pkt_2359).expect("send 23:59");
        assert!(
            w.pass((min_2359 + 40) * NS, 0, &mut sources, || {})
                .is_none()
        );

        // At 00:00:00.100 D+1 (1.9s before 00:00:02 picture): MUST NOT wipe!
        assert!(
            w.pass(next_day_midnight * NS + 100_000_000, 0, &mut sources, || {})
                .is_none()
        );
        assert!(
            w.take_midnight_cleared(next_day_midnight * NS + 100_000_000)
                .is_none()
        );
        assert!(w.facts.is_some() && w.mcx.is_some());
        assert!(
            w.keeper
                .reading((NIFTY_IDS, EXCHANGE_SEGMENT_MCX_COMM))
                .is_some()
        );

        // At 00:00:02 D+1: minute 23:59 of Day D IS pictured with price 145.00!
        let pic_2359 = w
            .pass((next_day_midnight + 2) * NS, 0, &mut sources, || {})
            .expect("winter minute 23:59 snapshot MUST be pictured at 00:00:02 D+1");
        assert_eq!(pic_2359.minute_ist_secs, min_2359);
        let mcx_group = pic_2359
            .groups
            .iter()
            .find(|g| g.option_segment == EXCHANGE_SEGMENT_MCX_COMM)
            .expect("MCX CRUDEOIL group");
        assert_eq!(pic_2359.rows[mcx_group.rows.start].last_paise, Some(14_500));

        // 00:35:00 D+1 and 07:29:59 D+1 stay populated on Day D (not wiped!).
        for hold_secs in [
            next_day_midnight + 35 * 60,
            next_day_midnight + 7 * 3_600 + 29 * 60 + 59,
        ] {
            assert!(w.pass(hold_secs * NS, 0, &mut sources, || {}).is_none());
            assert!(w.take_midnight_cleared(hold_secs * NS).is_none());
            assert!(
                w.keeper
                    .reading((NIFTY_IDS, EXCHANGE_SEGMENT_MCX_COMM))
                    .is_some()
            );
        }

        // 07:30:00 D+1 rolls cleanly to Day D+1 and emits the cleared snapshot.
        let roll_0730 = next_day_midnight + 7 * 3_600 + 30 * 60;
        assert!(w.pass(roll_0730 * NS, 0, &mut sources, || {}).is_none());
        let cleared = w
            .take_midnight_cleared(roll_0730 * NS)
            .expect("07:30:00 D+1 must emit cleared snapshot");
        assert!(cleared.groups.is_empty() && cleared.rows.is_empty());
        assert_eq!(cleared.minute_ist_secs, next_day_midnight);
        assert!(w.facts.is_none() && w.mcx.is_none());
        assert!(
            w.keeper
                .reading((NIFTY_IDS, EXCHANGE_SEGMENT_MCX_COMM))
                .is_none()
        );
    }

    #[test]
    fn test_wave48_rt1_6_refresh_layout_prunes_mcx_futures_when_mcx_arrives_before_facts() {
        let evening = ten() + 12 * 3_600;
        let expiry = 20_261_229;
        let mcx_rows = vec![
            mcx_row(90_001, CSV_INSTRUMENT_FUTCOM, "CRUDEOIL", expiry, 0, ""),
            mcx_row(
                NIFTY_IDS,
                CSV_INSTRUMENT_OPTFUT,
                "CRUDEOIL",
                expiry,
                600_000,
                "CE",
            ),
        ];
        let mcx_day = Arc::new(McxContractsDay::from_rows(&mcx_rows, today()));

        // Start with BOTH `facts` and `mcx` unavailable: an MCX FUTCOM packet
        // lands in `keeper` and a next-minute FUTCOM packet lands in `carry`.
        let mut sources = McxSources {
            facts: None,
            mcx: None,
            moved: None,
            spots: HashMap::new(),
        };
        let (tx, rx) = frame_ring(16);
        let mut w = Worker::new(rx, &test_app_config());

        let mut fut_in_keeper = packet(90_001, evening - 10, 6_000.0, 500);
        fut_in_keeper.segment = EXCHANGE_SEGMENT_MCX_COMM;
        let mut fut_in_carry = packet(90_001, evening + 1, 6_005.0, 510);
        fut_in_carry.segment = EXCHANGE_SEGMENT_MCX_COMM;
        fut_in_carry.received_ist_ns = evening * NS + 500_000_000;
        tx.try_send(fut_in_keeper).expect("send fut1");
        tx.try_send(fut_in_carry).expect("send fut2");
        assert!(
            w.pass(evening * NS + 600_000_000, 0, &mut sources, || {})
                .is_none()
        );
        assert!(
            w.keeper
                .reading((90_001, EXCHANGE_SEGMENT_MCX_COMM))
                .is_some(),
            "before mcx_contracts lands, unknown FUTCOM entered keeper"
        );
        assert_eq!(
            w.carry.len(),
            1,
            "before mcx_contracts lands, next-minute FUTCOM entered carry"
        );

        // Now `mcx_contracts` arrives BEFORE `facts` (`facts` is still `None`).
        // Call `refresh_layout` directly to verify RT1 #6 prunes BOTH keeper
        // and carry before the `facts == None` early return.
        sources.mcx = Some(Arc::clone(&mcx_day));
        w.refresh_layout(today(), &mut sources);
        assert!(w.mcx.is_some());
        assert!(w.facts.is_none());
        assert!(
            w.keeper
                .reading((90_001, EXCHANGE_SEGMENT_MCX_COMM))
                .is_none(),
            "MCX FUTCOM must be pruned from keeper when mcx arrives before facts"
        );
        assert!(
            w.carry.is_empty(),
            "MCX FUTCOM must be pruned from carry when mcx arrives before facts"
        );

        // When `facts` later arrives (`same_mcx == true`), keeper stays clean.
        let nse_rows = chain("OPTIDX", "NIFTY", expiry, &[2_400_000], NIFTY_IDS);
        sources.facts = Some(Arc::new(facts(&nse_rows)));
        sources.moved = Some(vec![(NIFTY_IDS, EXCHANGE_SEGMENT_MCX_COMM)]);
        w.refresh_layout(today(), &mut sources);
        assert!(
            w.keeper
                .reading((90_001, EXCHANGE_SEGMENT_MCX_COMM))
                .is_none(),
            "MCX FUTCOM must remain absent after facts later lands"
        );
    }

    #[test]
    fn test_wave49_rt3_post_midnight_d_plus_1_packet_and_refresh_never_emit_d_plus_1_snapshot() {
        let day_d = ten().div_euclid(SECS_PER_DAY);
        let day_d_midnight = day_d * SECS_PER_DAY;
        let next_day_midnight = (day_d + 1) * SECS_PER_DAY;
        let min_2359 = day_d_midnight + 23 * 3_600 + 59 * 60;
        let expiry = 20_261_229;

        let nse_rows = chain("OPTIDX", "NIFTY", expiry, &[2_400_000], NIFTY_IDS);
        let mcx_rows = vec![
            mcx_row(90_001, CSV_INSTRUMENT_FUTCOM, "CRUDEOIL", expiry, 0, ""),
            mcx_row(
                NIFTY_IDS,
                CSV_INSTRUMENT_OPTFUT,
                "CRUDEOIL",
                expiry,
                600_000,
                "CE",
            ),
            mcx_row(
                NIFTY_IDS + 1,
                CSV_INSTRUMENT_OPTFUT,
                "CRUDEOIL",
                expiry,
                600_000,
                "PE",
            ),
        ];

        let mut spots = HashMap::new();
        spots.insert(
            (90_001, EXCHANGE_SEGMENT_MCX_COMM),
            Spot {
                paise: 600_000,
                trade_ist_secs: day_d_midnight + 23 * 3_600 + 54 * 60 + 55,
            },
        );
        let mut sources = McxSources {
            facts: Some(Arc::new(facts(&nse_rows))),
            mcx: Some(Arc::new(McxContractsDay::from_rows(&mcx_rows, today()))),
            moved: Some(vec![(NIFTY_IDS, EXCHANGE_SEGMENT_MCX_COMM)]),
            spots,
        };
        let (tx, rx) = frame_ring(64);
        let mut w = Worker::new(rx, &test_app_config());

        // Day D winter minute 23:59 packet pictured cleanly at 00:00:02 D+1.
        let mut pkt_2359 = packet(NIFTY_IDS, min_2359 + 30, 145.0, 300);
        pkt_2359.segment = EXCHANGE_SEGMENT_MCX_COMM;
        tx.try_send(pkt_2359).expect("send 23:59");
        let pic_2359 = w
            .pass((next_day_midnight + 2) * NS, 0, &mut sources, || {})
            .expect("winter 23:59 must picture at 00:00:02 D+1");
        assert_eq!(pic_2359.minute_ist_secs, min_2359);
        let newest_before_d1 = w.newest_ist_ns;
        assert!(!w.changed);

        // Inject a stray post-midnight D+1 packet at 00:00:15 D+1 while Worker
        // is still holding Day D until 07:30:00 D+1.
        let mut pkt_d1 = packet(NIFTY_IDS, next_day_midnight + 15, 149.0, 350);
        pkt_d1.segment = EXCHANGE_SEGMENT_MCX_COMM;
        tx.try_send(pkt_d1).expect("send 00:00:15 D+1");
        assert!(
            w.pass((next_day_midnight + 20) * NS, 0, &mut sources, || {})
                .is_none()
        );
        assert!(
            !w.changed,
            "D+1 packet arriving while self.day == Some(D) must NOT dirty self.changed"
        );
        assert_eq!(
            w.newest_ist_ns, newest_before_d1,
            "D+1 packet arriving while self.day == Some(D) must NOT advance newest_ist_ns"
        );

        // At 00:01:02 D+1 (minute = 00:00 D+1): MUST return None (no D+1 ChainSnapshot
        // that would wipe Day D's /flow or DayHistory).
        assert!(
            w.pass((next_day_midnight + 62) * NS, 0, &mut sources, || {})
                .is_none(),
            "00:01:02 D+1 must NOT emit a D+1 ChainSnapshot"
        );

        // Even if refresh_layout triggers at 00:02:02 D+1 (e.g. socket watch-list
        // change), Worker::pass MUST suppress picturing and clear self.changed.
        sources.moved = Some(vec![
            (NIFTY_IDS, EXCHANGE_SEGMENT_MCX_COMM),
            (NIFTY_IDS + 1, EXCHANGE_SEGMENT_MCX_COMM),
        ]);
        assert!(
            w.pass((next_day_midnight + 122) * NS, 0, &mut sources, || {})
                .is_none(),
            "refresh_layout at 00:02:02 D+1 must NOT emit a D+1 ChainSnapshot"
        );
        assert!(
            !w.changed,
            "suppressed post-midnight layout change must clear self.changed"
        );

        // Day D's keeper state remains intact and un-cleared until 07:30:00 D+1.
        assert_eq!(
            w.keeper
                .reading((NIFTY_IDS, EXCHANGE_SEGMENT_MCX_COMM))
                .and_then(|r| r.last_paise),
            Some(14_500)
        );
        assert!(
            w.take_midnight_cleared((next_day_midnight + 122) * NS)
                .is_none()
        );

        let roll_0730 = next_day_midnight + 7 * 3_600 + 30 * 60;
        assert!(w.pass(roll_0730 * NS, 0, &mut sources, || {}).is_none());
        let cleared = w
            .take_midnight_cleared(roll_0730 * NS)
            .expect("07:30:00 D+1 must roll cleanly");
        assert_eq!(cleared.minute_ist_secs, next_day_midnight);
        assert!(
            w.keeper
                .reading((NIFTY_IDS, EXCHANGE_SEGMENT_MCX_COMM))
                .is_none()
        );
    }
}
