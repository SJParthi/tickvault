//! Who started each trade, judged packet by packet.
//!
//! The shared words and numbers are in `tickvault_common::option_chain::flow`.
//! It only shows; nothing here reaches a paper order.
//!
//! # The rule
//!
//! Dhan does not send who started a trade, and it does not send every trade.
//! One packet carries the price and size of the NEWEST trade only, and the
//! day's volume. So of the shares traded since the packet before it:
//!
//! - the newest trade is judged against the bid and ask of the packet before:
//!   at the ask or higher, the buyer started it; at the bid or lower, the
//!   seller did;
//! - every other share traded in between has no price of its own, so its side
//!   is not known.
//!
//! The newest trade is also "not known" when it was between the two prices,
//! when either price was missing or they crossed, when that bid and ask came
//! more than [`BOOK_NEAR_TRADE_SECS`] from the trade, when a packet was lost in
//! between, or when its size does not fit the volume. Nothing is guessed: in
//! particular the other shares are NOT given the newest trade's side, as some
//! charts do.
//!
//! # How often it is not known (two recordings of 23 Dec 2026)
//!
//! | | From 09:24, 264 s | From 12:28, 249 s |
//! |---|---|---|
//! | Newest trades with a known side | 61 of 100 | 62 of 100 |
//! | Shares with a known side | 3 of 100 | 4 of 100 |
//! | The same for the four busiest NIFTY options | under 1 of 100 | under 1 of 100 |
//!
//! So the counts are a sample, about one trade a second, not the whole tape.
//! The limit is what Dhan sends; code cannot raise it. With an older bid and
//! ask more trades would get a side, and a worse one: against prices 5 s
//! older the answer was the opposite for 21 to 23 of 100 trades, against
//! prices 45 s older for 38 to 40 of 100.
//!
//! # Which minute
//!
//! A share is counted in the minute its packet arrived. The picture is made
//! about 2 seconds after a minute ends; what arrives in those 2 seconds is
//! kept for the next one. Most options are refreshed every 40
//! to 54 seconds, so a trade can fall in the minute after its own. A minute
//! with no packet has no count, not a count of 0. After a restart, volume
//! traded before a contract's first packet is not counted, and that first,
//! partial minute is left out.

use tickvault_common::moneyness::price_to_paise_guarded;
use tickvault_common::option_chain::flow::FlowMinute;
use tickvault_common::option_chain::{Known, Unknown};
use tickvault_common::price_precision::f32_to_f64_clean;

use super::keeper::Reading;
use super::tap::{ChainPacket, PacketKind};

/// A trade is judged only against a bid and ask that arrived within this many
/// seconds of it. The measurement is in the module docs.
pub const BOOK_NEAR_TRADE_SECS: i64 = 2;
/// A trade stamped further ahead of its arrival than this is not believed
/// (matches `keeper::FUTURE_TRADE_SKEW_SECS`).
const FUTURE_TRADE_SKEW_SECS: i64 = 5;
const NANOS_PER_SEC: i64 = 1_000_000_000;
const SECS_PER_DAY: i64 = 86_400;

/// What the minute being counted covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Covers {
    /// No packet yet.
    #[default]
    Nothing,
    /// Only from the contract's first packet on, or the volume went back.
    Part,
    All,
}

/// One contract's running count since the start of the day. Kept beside its
/// newest reading, one per contract, and started again each IST day.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FlowState {
    minute: FlowMinute,
    /// The day's volume counted so far. `None` until one was heard.
    counted_to: Option<u32>,
    /// True only after a `Quote`/`Full` packet proved zero volume today
    /// (`day_volume == 0` or a prior-day trade timestamp), so a restart that
    /// first saw a `Ticker` or a bad-price/future packet never counts the
    /// whole day's cumulative volume into one minute.
    saw_zero_volume: bool,
    covers: Covers,
    /// The arrival minute (IST epoch minutes) `minute` and `covers` are of.
    at: i64,
    /// What earlier minutes hold until a picture takes them.
    done: (FlowMinute, Covers),
}

/// Two stretches of time as one; a stretch only partly heard makes it partial.
fn joined(a: (FlowMinute, Covers), b: (FlowMinute, Covers)) -> (FlowMinute, Covers) {
    let covers = match (a.1, b.1) {
        (Covers::Part, _) | (_, Covers::Part) => Covers::Part,
        (Covers::All, _) | (_, Covers::All) => Covers::All,
        (Covers::Nothing, Covers::Nothing) => Covers::Nothing,
    };
    let minute = FlowMinute {
        buyer: a.0.buyer.saturating_add(b.0.buyer),
        seller: a.0.seller.saturating_add(b.0.seller),
        not_known: a.0.not_known.saturating_add(b.0.not_known),
    };
    (minute, covers)
}

/// Whether the newest trade was started by the buyer (`Some(true)`), the
/// seller (`Some(false)`), or cannot be judged. O(1).
fn buyer_started(before: &Reading, p: &ChainPacket) -> Option<bool> {
    if p.loss_seq != before.loss_seq {
        return None;
    }
    let book_secs = before.book_ist_ns?.div_euclid(NANOS_PER_SEC);
    let apart = i64::from(p.trade_ist_secs).saturating_sub(book_secs);
    if apart.saturating_abs() > BOOK_NEAR_TRADE_SECS {
        return None;
    }
    let (bid, ask) = (before.bid_paise?, before.ask_paise?);
    let last = price_to_paise_guarded(f32_to_f64_clean(p.last))?;
    if bid >= ask {
        None
    } else if last >= ask {
        Some(true)
    } else if last <= bid {
        Some(false)
    } else {
        None
    }
}

impl FlowState {
    /// One packet, with the contract's reading as it was just before it (its
    /// bid and ask are what the trade is judged against). Never called for a
    /// late copy. Off the frame drain; O(1), no allocation.
    pub fn note(&mut self, before: &Reading, p: &ChainPacket) {
        // A Ticker has no volume, so it says nothing here.
        if p.kind == PacketKind::Ticker {
            return;
        }
        // The first packet of a later minute sets the one before it aside.
        let at = p.received_ist_ns.div_euclid(60 * NANOS_PER_SEC);
        if at > self.at {
            self.done = joined(self.done, self.take_open());
            self.at = at;
        }
        let traded_secs = i64::from(p.trade_ist_secs);
        let arrived_secs = p.received_ist_ns.div_euclid(NANOS_PER_SEC);
        // Reject future-skewed trade timestamps before touching `covers` or
        // `saw_zero_volume` so corrupt wire timestamps cannot poison the baseline.
        if traded_secs > arrived_secs.saturating_add(FUTURE_TRADE_SKEW_SECS) {
            return;
        }
        let traded_on = traded_secs.div_euclid(SECS_PER_DAY);
        let arrived_on = arrived_secs.div_euclid(SECS_PER_DAY);
        // Reject future-day midnight skew (e.g. arrived 23:59:58, trade 00:00:01
        // next day inside the +5 s skew) BEFORE promoting `covers` to `Covers::All`,
        // so a rejected future-day print never fabricates an empty zero-volume minute.
        if traded_on > arrived_on {
            return;
        }
        if self.covers == Covers::Nothing {
            self.covers = Covers::All;
        }
        // Its newest trade is of an earlier day: it has not traded today.
        if traded_on < arrived_on {
            self.saw_zero_volume = true;
            return;
        }
        if p.day_volume == 0 {
            self.saw_zero_volume = true;
        }
        let from = match self.counted_to {
            Some(n) => n,
            // Heard earlier today on a Quote/Full before its first trade: all of it is new.
            None if self.saw_zero_volume => 0,
            // The first we hear of it: what came before cannot be placed.
            None => {
                self.counted_to = Some(p.day_volume);
                self.covers = Covers::Part;
                return;
            }
        };
        self.counted_to = Some(p.day_volume);
        let Some(traded) = p.day_volume.checked_sub(from) else {
            self.covers = Covers::Part;
            return;
        };
        let newest = u32::from(p.last_qty);
        let side = if newest <= traded {
            buyer_started(before, p)
        } else {
            None
        };
        let m = &mut self.minute;
        let rest = match side {
            Some(true) => {
                m.buyer = m.buyer.saturating_add(newest);
                traded - newest
            }
            Some(false) => {
                m.seller = m.seller.saturating_add(newest);
                traded - newest
            }
            None => traded,
        };
        m.not_known = m.not_known.saturating_add(rest);
    }

    fn take_open(&mut self) -> (FlowMinute, Covers) {
        (
            std::mem::take(&mut self.minute),
            std::mem::take(&mut self.covers),
        )
    }

    /// What was counted since the last call, up to the end of the minute that
    /// starts at `minute_ist_secs`; what arrived later stays for its own
    /// minute. Called once a minute. O(1).
    pub fn close_minute(&mut self, minute_ist_secs: i64) -> Known<FlowMinute> {
        let mut all = std::mem::take(&mut self.done);
        if self.at <= minute_ist_secs.div_euclid(60) {
            all = joined(all, self.take_open());
        }
        match all.1 {
            Covers::All => Ok(all.0),
            Covers::Nothing | Covers::Part => Err(Unknown::NotWorkedOut),
        }
    }
}

#[cfg(test)]
#[path = "flow_tests.rs"]
mod tests;

#[cfg(test)]
mod wave42_tests {
    use super::super::fixture::{NS, packet, ten};
    use super::*;

    #[test]
    fn test_wave42_restart_bad_ticker_and_future_packet_never_dump_session_volume() {
        let mut flow = FlowState::default();
        // Simulate mid-day restart where Reading saw a Ticker with bad price or
        // future trade time (`updated_ist_ns = Some`, `last_trade_ist_secs = None`).
        let mut bad_ticker = packet(1, ten() + 60, f32::NAN, 0);
        bad_ticker.kind = PacketKind::Ticker;
        bad_ticker.received_ist_ns = ten() * NS;
        flow.note(&Reading::default(), &bad_ticker);

        let reading_after_bad_ticker = Reading {
            updated_ist_ns: Some(ten() * NS),
            last_trade_ist_secs: None,
            day_volume: None,
            ..Reading::default()
        };
        // A future-skewed Quote packet (> +5s ahead of receipt) must also be ignored
        // and must NOT set `saw_zero_volume`.
        let mut future_quote = packet(1, ten() + 30, 100.0, 0);
        future_quote.received_ist_ns = ten() * NS;
        flow.note(&reading_after_bad_ticker, &future_quote);

        // Now the real Quote arrives with cumulative day volume = 500,000.
        // Without `saw_zero_volume`, it MUST baseline at 500,000 (Part) instead of
        // dumping 500,000 shares into 1 minute!
        let real_quote = packet(1, ten() + 1, 100.0, 500_000);
        flow.note(&reading_after_bad_ticker, &real_quote);
        assert_eq!(flow.close_minute(ten()), Err(Unknown::NotWorkedOut));

        // Subsequent real trade adds only the 65-share delta.
        let next_quote = packet(1, ten() + 2, 100.5, 500_065);
        flow.note(&reading_after_bad_ticker, &next_quote);
        let m = flow.close_minute(ten()).expect("delta counted cleanly");
        assert_eq!(m.total(), 65);
    }

    #[test]
    fn test_wave45_future_day_midnight_skew_does_not_promote_covers_all() {
        let mut flow = FlowState::default();
        let next_midnight = (ten().div_euclid(SECS_PER_DAY) + 1) * SECS_PER_DAY;
        let arrived_secs = next_midnight - 2; // 23:59:58 IST
        // Trade stamped 00:00:01 next day (+3 s <= +5 s skew, but traded_on > arrived_on).
        let mut skewed = packet(1, next_midnight + 1, 100.0, 500);
        skewed.received_ist_ns = arrived_secs * NS;
        flow.note(&Reading::default(), &skewed);

        // Must remain Covers::Nothing (NotWorkedOut), never fabricated 0-volume Covers::All.
        assert_eq!(
            flow.close_minute(next_midnight - 60),
            Err(Unknown::NotWorkedOut)
        );
        assert!(
            !flow.saw_zero_volume,
            "future-day skew must never set saw_zero_volume"
        );
    }
}
