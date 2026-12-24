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
use tickvault_common::option_chain::{ChainSnapshot, publish_option_chain};
use tickvault_common::trading_calendar::TradingCalendar;
use tickvault_common::types::ExchangeSegment;
use tickvault_core::websocket::frame_ring::FrameRingReceiver;
use tickvault_storage::ltt_correction::ist_day_date;
use tracing::{info, warn};

use self::keeper::{ChainKeeper, Moment, Spot};
use self::layout::build_layout;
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

/// What the thread reads from the rest of the app.
trait Sources {
    /// Today's contract file, once it is read.
    fn facts(&self, day: NaiveDate) -> Option<Arc<ContractFactsDay>>;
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
        Some(Spot {
            paise: store.latest_paise(key.0, segment)?,
            trade_ist_secs: i64::from(store.latest_exchange_secs(key.0, segment)?),
        })
    }

    fn yesterday(&self, day: NaiveDate) -> Option<Arc<YesterdayOpenInterest>> {
        yesterday::yesterday_for(day)
    }
}

/// The thread's state between passes.
struct Worker {
    keeper: ChainKeeper,
    rx: FrameRingReceiver<ChainPacket>,
    watched: Vec<ContractKey>,
    /// The file the present layout was built from.
    facts: Option<Arc<ContractFactsDay>>,
    /// The minute last looked at.
    minute: Option<i64>,
    /// Something changed since the last picture.
    changed: bool,
    /// When the newest packet read so far arrived, IST epoch nanoseconds.
    newest_ist_ns: i64,
}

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
            minute: None,
            changed: false,
            newest_ist_ns: i64::MIN,
        }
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
        let day = now.div_euclid(SECS_PER_DAY);
        self.keeper.roll_to(day);
        // No more than the ring holds, so a pass always ends.
        for _ in 0..RING_CAPACITY {
            let Some(p) = self.rx.try_recv() else { break };
            let spot = sources
                .owner((p.security_id, p.segment))
                .and_then(|key| sources.spot(key))
                // A spot already old when this packet came is not its spot,
                // even if the share trades again before the picture is made.
                .filter(|s| {
                    let at = p.received_ist_ns.div_euclid(NANOS_PER_SEC);
                    !greeks::spot_had_stopped(at, s.trade_ist_secs)
                });
            // One second more: this pass began at `now_ist_ns`.
            self.keeper
                .note_loss(p.loss_seq, now_ist_ns.saturating_add(NANOS_PER_SEC));
            self.keeper.on_packet(&p, spot.map(|s| s.paise));
            self.changed = true;
            self.newest_ist_ns = self.newest_ist_ns.max(p.received_ist_ns);
        }
        let into = now.rem_euclid(60);
        let minute = now - into - 60;
        if into < AFTER_MINUTE_SECS || self.minute == Some(minute) {
            return None;
        }
        self.minute = Some(minute);
        let date = ist_day_date(day)?;
        self.refresh_layout(date, sources);
        if !self.changed {
            return None;
        }
        // What already arrived after this minute waits for the next picture.
        self.changed = self.newest_ist_ns >= (now - into).saturating_mul(NANOS_PER_SEC);
        let moment = Moment {
            now_ist_ns,
            minute_ist_secs: minute,
            session: session_kind_of(Some(date)),
            packets_missed: u64::from(missed),
        };
        let yesterday = sources.yesterday(date);
        self.keeper
            .picture(&moment, |k| sources.spot(k), yesterday.as_deref(), pause)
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
        if moved.is_none() && same_file {
            return;
        }
        if let Some(list) = moved {
            self.watched = list;
        }
        self.facts = facts;
        // Without today's file the last layout of today stays.
        let Some(facts) = &self.facts else { return };
        let layout = build_layout(facts, &self.watched, |k| sources.owner(k));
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
