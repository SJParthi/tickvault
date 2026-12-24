//! No new paper trade in an option whose price is not updating (owner,
//! 2026-12-24; daily-universe rule file, section 28.9).
//!
//! Dhan streams only about 560 to 700 options quickly. Every other option gets
//! a short burst of packets about every 26 to 54 seconds and nothing in
//! between, and the fast set changes at each clock minute. An order decided
//! between two bursts would be priced on an old quote.
//!
//! **The rule.** An ENTRY (a buy, or a sell that opens a position) in an
//! option goes out only when, at the decision:
//!
//! 1. its newest packet arrived at most `max_quiet_secs` ago, and
//! 2. its packets have come for at least `steady_secs` with no gap longer than
//!    `max_quiet_secs`.
//!
//! The first test alone is not enough: a slow option looks fresh for a few
//! seconds after each burst. An exit never asks ([`LiveFillChain::option_entry_refusal`]).
//!
//! What counts is ARRIVAL, of any live packet of that contract: a trade, a
//! repeat quote or an older trade. Trades alone would refuse most good
//! entries. A missing packet (a tap drop, a restart, a new day, a socket that
//! was down) can only make an option look older, never fresher. A loss or a
//! clock step that leaves no more than `max_quiet_secs` between two packets is
//! not seen here: the taint check earlier in `decide` judges those.
//!
//! Each order is judged on its own contract. When a strategy asks for several
//! entries on one candle, one can be refused while the others go out.
//!
//! Time is the pass's `stream_ns`, not the wall clock: when this thread or the
//! frame drain is behind, packets still queued do not make an option look
//! silent.
//!
//! **Not covered.** An order already held for its fill is not judged again: a
//! real one would have been sent by then. An option can stop updating right
//! after the decision, and nothing that looks back can see that coming.
//!
//! Per tick: one array read and one array store, O(1), no allocation. Per
//! entry order: one array read. Memory: 16 bytes per instrument.

use tickvault_common::types::ExchangeSegment;
use tickvault_trading::brutex_host::engine::{IntentKind, OrderIntent, StrategyEngine};

use super::{LiveFillChain, NANOS_PER_SEC};

/// First word of the reason on the refused entry's Reject row.
pub const REASON_OPTION_NOT_UPDATING: &str = "option_price_not_updating";

/// Two sockets may hand over packets slightly out of order; a receipt further
/// back than this is a clock that was set back.
const BACKWARD_SLACK_NS: i64 = NANOS_PER_SEC;

/// When an option counts as updating (`[live_fill] option_entry_*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UpdateLimits {
    /// The longest silence allowed, before the decision and between packets.
    pub max_quiet_secs: u32,
    /// How long packets must have come without a longer silence.
    pub steady_secs: u32,
}

/// When one instrument's packets arrived, IST nanoseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Arrivals {
    /// The newest packet; `i64::MIN` before the first.
    last_ns: i64,
    /// The first packet of the run that `last_ns` belongs to.
    run_from_ns: i64,
}

impl Arrivals {
    const NONE: Self = Self {
        last_ns: i64::MIN,
        run_from_ns: i64::MIN,
    };

    /// With one more packet. A silence over `max_quiet_ns`, a clock set back,
    /// or the first packet starts a new run. O(1).
    #[inline]
    fn with(self, receipt_ns: i64, max_quiet_ns: i64) -> Self {
        let gap = receipt_ns.saturating_sub(self.last_ns);
        if (-BACKWARD_SLACK_NS..=max_quiet_ns).contains(&gap) {
            Self {
                last_ns: self.last_ns.max(receipt_ns),
                run_from_ns: self.run_from_ns,
            }
        } else {
            Self {
                last_ns: receipt_ns,
                run_from_ns: receipt_ns,
            }
        }
    }
}

/// When every instrument's packets arrived. See the module docs.
#[derive(Debug)]
pub(super) struct OptionUpdates {
    limits: Option<UpdateLimits>,
    max_quiet_ns: i64,
    seen: Vec<Arrivals>,
}

impl OptionUpdates {
    // O(1) EXEMPT: begin — cold: sized once per chain and cleared once per day.
    /// For `keys` instruments; `None` keeps and judges nothing.
    pub(super) fn new(limits: Option<UpdateLimits>, keys: usize) -> Self {
        Self {
            limits,
            max_quiet_ns: limits.map_or(0, |l| secs_to_ns(l.max_quiet_secs)),
            seen: vec![Arrivals::NONE; if limits.is_some() { keys } else { 0 }],
        }
    }

    /// A new day: nothing has arrived yet.
    pub(super) fn clear(&mut self) {
        self.seen.fill(Arrivals::NONE);
    }
    // O(1) EXEMPT: end

    /// One live packet of instrument `ki`. Per tick: one read, one store.
    #[inline]
    pub(super) fn note(&mut self, ki: u32, receipt_ns: i64) {
        if let Some(a) = self.seen.get_mut(ki as usize) {
            *a = a.with(receipt_ns, self.max_quiet_ns);
        }
    }

    /// Why a new entry in instrument `ki` may not go out at `now_ns`; `None`
    /// when it may, or when it is not an option. O(1), per entry order.
    pub(super) fn refusal(&self, ki: u32, segment: u8, now_ns: i64) -> Option<String> {
        let limits = self.limits?;
        let is_option = matches!(
            ExchangeSegment::from_byte(segment),
            Some(ExchangeSegment::NseFno | ExchangeSegment::BseFno)
        );
        if !is_option {
            return None;
        }
        let a = self
            .seen
            .get(ki as usize)
            .copied()
            .unwrap_or(Arrivals::NONE);
        if a == Arrivals::NONE {
            return Some(format!("{REASON_OPTION_NOT_UPDATING};no_packet_yet"));
        }
        let quiet = now_ns.saturating_sub(a.last_ns);
        let steady = now_ns.saturating_sub(a.run_from_ns);
        if (-BACKWARD_SLACK_NS..=self.max_quiet_ns).contains(&quiet)
            && steady >= secs_to_ns(limits.steady_secs)
        {
            return None;
        }
        Some(format!(
            "{REASON_OPTION_NOT_UPDATING};quiet_ms={};steady_ms={}",
            quiet / 1_000_000,
            steady / 1_000_000
        ))
    }
}

fn secs_to_ns(secs: u32) -> i64 {
    i64::from(secs).saturating_mul(NANOS_PER_SEC)
}

impl<E: StrategyEngine> LiveFillChain<E> {
    /// Why this order may not open a position in instrument `ki` now. Always
    /// `None` for an exit, whatever the option is doing. O(1), per order.
    pub(super) fn option_entry_refusal(&self, intent: &OrderIntent, ki: u32) -> Option<String> {
        if intent.kind == IntentKind::Exit {
            return None;
        }
        self.option_updates
            .refusal(ki, intent.key.exchange_segment, self.stream_ns)
    }
}
