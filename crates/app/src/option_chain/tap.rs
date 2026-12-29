//! The option chain's copy of each live option packet.
//!
//! This is the only per-packet step of the chain. It is needed: the best bid
//! and ask are kept nowhere else in memory, and who started a trade can only
//! be judged against the packet just before it.
//!
//! # Cost
//!
//! [`ChainTap::offer`], once per live tick on the frame drain: one load and
//! one segment compare for an index or a share; for an option also one relaxed
//! load, a 56-byte copy and one push into a pre-allocated ring. O(1), no
//! allocation, no lock, no wake (the reader polls). A full ring drops the copy
//! and counts it; the drain never waits. Allocation is gated by
//! `crates/app/tests/dhat_option_chain_tap.rs`.
//!
//! # What reaches it
//!
//! Live packets only, one copy of each: the caller
//! (`dhan_feed_stack::ltt_feed`) refuses replayed frames and frames without a
//! receipt stamp, and the drain has already dropped a second socket's copy.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};

use tickvault_common::constants::{
    DEPTH_LEVEL_OFFSET_ASK_PRICE, DEPTH_LEVEL_OFFSET_ASK_QTY, DEPTH_LEVEL_OFFSET_BID_PRICE,
    DEPTH_LEVEL_OFFSET_BID_QTY, EXCHANGE_SEGMENT_BSE_FNO, EXCHANGE_SEGMENT_MCX_COMM,
    EXCHANGE_SEGMENT_NSE_FNO, FULL_OFFSET_DEPTH_START, IST_UTC_OFFSET_NANOS, RESPONSE_CODE_FULL,
    RESPONSE_CODE_INDEX_TICKER, RESPONSE_CODE_QUOTE, RESPONSE_CODE_TICKER,
};
use tickvault_common::tick_types::ParsedTick;
use tickvault_core::websocket::frame_ring::{
    FrameRingReceiver, FrameRingSender, frame_ring_poll_only,
};
use tickvault_core::websocket::pool_supervisor::live_shed::main_feed_live_shed_total;

/// Which packet it was, so an absent field is never read as 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PacketKind {
    /// Price and trade time only.
    Ticker,
    /// Also the day's volume.
    Quote,
    /// Also open interest and the best bid and ask.
    Full,
}

/// One live option packet, as it arrived. `Copy`, 56 bytes, no heap. Prices
/// stay the wire's `f32` rupees; the reader converts them.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ChainPacket {
    pub security_id: u64,
    /// When it arrived, IST epoch nanoseconds.
    pub received_ist_ns: i64,
    pub last: f32,
    /// Best bid and ask of a Full packet; 0.0 for none.
    pub bid: f32,
    pub ask: f32,
    pub bid_qty: u32,
    pub ask_qty: u32,
    /// When the last trade happened, IST epoch seconds.
    pub trade_ist_secs: u32,
    /// Shares traded in the day of that trade. 0 on a Ticker.
    pub day_volume: u32,
    /// 0 unless Full.
    pub open_interest: u32,
    /// Moves whenever a packet was lost: by this ring just before this one, or
    /// between the sockets and the drain before this one was read there. Older
    /// packets can still have waited for the drain then
    /// (`keeper::ChainKeeper::note_loss`). Wraps.
    pub loss_seq: u32,
    /// The last trade's own quantity. The wire has 16 bits for it, so a trade
    /// over 65,535 shares wraps.
    pub last_qty: u16,
    pub segment: u8,
    pub kind: PacketKind,
}

const _: () = assert!(std::mem::size_of::<ChainPacket>() == 56);

/// Whether a segment holds options (`2` = `NSE_FNO`, `5` = `MCX_COMM`,
/// `8` = `BSE_FNO`).
/// Wave 46/47/52 NSE, MCX, and BSE futures share these wire segments and are
/// filtered out by `Worker` via `ContractFactsDay` / `McxContractsDay` (and
/// ignored by `layout`). On `BSE_FNO`, only SENSEX `OPTIDX` is admitted by
/// `layout` (`BANKEX`, `SENSEX50`, and BSE stock options remain refused).
#[must_use]
#[inline]
pub const fn holds_options(segment: u8) -> bool {
    segment == EXCHANGE_SEGMENT_NSE_FNO
        || segment == EXCHANGE_SEGMENT_BSE_FNO
        || segment == EXCHANGE_SEGMENT_MCX_COMM
}

#[inline]
fn le4(packet: &[u8], at: usize) -> [u8; 4] {
    packet
        .get(at..at + 4)
        .and_then(|b| b.try_into().ok())
        .unwrap_or([0; 4])
}

impl ChainPacket {
    /// Reads what the chain needs from a parsed tick and, for a Full packet,
    /// the first level of its book. `None` for any other packet. O(1).
    #[must_use]
    #[inline]
    pub fn from_wire(
        packet: &[u8],
        tick: &ParsedTick,
        received_utc_ns: i64,
        loss_seq: u32,
    ) -> Option<Self> {
        let kind = match *packet.first()? {
            RESPONSE_CODE_FULL => PacketKind::Full,
            RESPONSE_CODE_QUOTE => PacketKind::Quote,
            RESPONSE_CODE_TICKER | RESPONSE_CODE_INDEX_TICKER => PacketKind::Ticker,
            _ => return None,
        };
        let full = kind == PacketKind::Full;
        let book = |offset: usize| {
            if full {
                le4(packet, FULL_OFFSET_DEPTH_START + offset)
            } else {
                [0; 4]
            }
        };
        Some(Self {
            security_id: tick.security_id,
            received_ist_ns: received_utc_ns.saturating_add(IST_UTC_OFFSET_NANOS),
            last: tick.last_traded_price,
            bid: f32::from_le_bytes(book(DEPTH_LEVEL_OFFSET_BID_PRICE)),
            ask: f32::from_le_bytes(book(DEPTH_LEVEL_OFFSET_ASK_PRICE)),
            bid_qty: u32::from_le_bytes(book(DEPTH_LEVEL_OFFSET_BID_QTY)),
            ask_qty: u32::from_le_bytes(book(DEPTH_LEVEL_OFFSET_ASK_QTY)),
            trade_ist_secs: tick.exchange_timestamp,
            day_volume: tick.volume,
            open_interest: if full { tick.open_interest } else { 0 },
            loss_seq,
            last_qty: tick.last_trade_quantity,
            segment: tick.exchange_segment_code,
            kind,
        })
    }
}

/// The drain's end of the hand-over ring. Off until [`Self::arm`].
#[derive(Debug, Default)]
pub struct ChainTap {
    tx: OnceLock<FrameRingSender<ChainPacket>>,
    missed: AtomicU32,
}

/// The process-wide tap.
pub static TAP: ChainTap = ChainTap::new();

impl ChainTap {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            tx: OnceLock::new(),
            missed: AtomicU32::new(0),
        }
    }

    /// Turns the tap on and gives back the reading end, once. `None` when it
    /// is on already. Allocates the whole ring now.
    #[must_use]
    pub fn arm(&self, capacity: usize) -> Option<FrameRingReceiver<ChainPacket>> {
        // The reader polls via `try_recv`, so a poll-only ring skips the
        // `SeqCst` fence and wake path on every push.
        let (tx, rx) = frame_ring_poll_only(capacity);
        self.tx.set(tx).is_ok().then_some(rx)
    }

    /// One live tick. See the module docs for the cost.
    #[inline]
    pub fn offer(&self, packet: &[u8], tick: &ParsedTick, received_utc_ns: i64) {
        let Some(tx) = self.tx.get() else {
            return;
        };
        if !holds_options(tick.exchange_segment_code) {
            return;
        }
        let missed = self.missed.load(Ordering::Relaxed);
        // APPROVED: only a change matters, so the low 32 bits are enough.
        #[allow(clippy::cast_possible_truncation)]
        let shed = main_feed_live_shed_total() as u32;
        let copy = ChainPacket::from_wire(packet, tick, received_utc_ns, missed.wrapping_add(shed));
        if let Some(copy) = copy
            && tx.try_send(copy).is_err()
        {
            // One writer (the drain), so a load and a store lose nothing.
            self.missed.store(missed.wrapping_add(1), Ordering::Relaxed);
        }
    }

    /// Copies the ring had no room for since the start.
    #[must_use]
    pub fn missed(&self) -> u32 {
        self.missed.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tickvault_common::constants::{
        EXCHANGE_SEGMENT_BSE_CURRENCY, EXCHANGE_SEGMENT_BSE_EQ, EXCHANGE_SEGMENT_IDX_I,
        EXCHANGE_SEGMENT_NSE_CURRENCY, EXCHANGE_SEGMENT_NSE_EQ,
    };
    use tickvault_core::parser::dispatcher::dispatch_frame_uncounted_unstamped;
    use tickvault_core::parser::types::ParsedFrame;

    const NSE_FNO: u8 = EXCHANGE_SEGMENT_NSE_FNO;
    const MCX_COMM: u8 = EXCHANGE_SEGMENT_MCX_COMM;
    const BSE_FNO: u8 = EXCHANGE_SEGMENT_BSE_FNO;
    const RECEIPT_UTC_NS: i64 = 1_771_000_000_000_000_000;

    /// A Full packet of the documented layout: 162 bytes, five book levels.
    fn full(id: u32, bid: f32, ask: f32) -> Vec<u8> {
        let mut p = vec![0u8; 162];
        p[0] = 8;
        p[1..3].copy_from_slice(&162u16.to_le_bytes());
        p[3] = NSE_FNO;
        p[4..8].copy_from_slice(&id.to_le_bytes());
        p[8..12].copy_from_slice(&101.5f32.to_le_bytes());
        p[12..14].copy_from_slice(&65u16.to_le_bytes());
        p[14..18].copy_from_slice(&1_771_019_700u32.to_le_bytes());
        p[22..26].copy_from_slice(&12_345u32.to_le_bytes());
        p[34..38].copy_from_slice(&777u32.to_le_bytes());
        for level in 0..5u8 {
            let at = 62 + usize::from(level) * 20;
            let away = f32::from(level);
            p[at..at + 4].copy_from_slice(&(130 + u32::from(level)).to_le_bytes());
            p[at + 4..at + 8].copy_from_slice(&(195 + u32::from(level)).to_le_bytes());
            p[at + 12..at + 16].copy_from_slice(&(bid - away).to_le_bytes());
            p[at + 16..at + 20].copy_from_slice(&(ask + away).to_le_bytes());
        }
        p
    }

    fn parsed(packet: &[u8]) -> ParsedFrame {
        dispatch_frame_uncounted_unstamped(packet, RECEIPT_UTC_NS).expect("a valid packet")
    }

    /// The copy carries exactly what the core parser reads.
    #[test]
    fn test_from_wire_reads_a_full_packet_as_the_core_parser_does() {
        let packet = full(40_123, 101.45, 101.6);
        let ParsedFrame::TickWithDepth(tick, levels) = parsed(&packet) else {
            panic!("not a full packet");
        };
        let c = ChainPacket::from_wire(&packet, &tick, RECEIPT_UTC_NS, 9).expect("a copy");
        assert_eq!(c.kind, PacketKind::Full);
        assert_eq!((c.bid, c.ask), (levels[0].bid_price, levels[0].ask_price));
        assert_eq!(
            (c.bid_qty, c.ask_qty),
            (levels[0].bid_quantity, levels[0].ask_quantity)
        );
        assert_eq!((c.security_id, c.segment), (40_123, NSE_FNO));
        assert_eq!((c.open_interest, c.day_volume), (777, 12_345));
        assert_eq!((c.last, c.last_qty, c.loss_seq), (101.5, 65, 9));
        assert_eq!(c.trade_ist_secs, tick.exchange_timestamp);
        assert_eq!(c.received_ist_ns, RECEIPT_UTC_NS + 19_800_000_000_000);
    }

    #[test]
    fn test_from_wire_never_invents_a_book_or_open_interest() {
        let tick = ParsedTick {
            security_id: 1,
            exchange_segment_code: NSE_FNO,
            open_interest: 5,
            ..ParsedTick::default()
        };
        // A Quote packet long enough to hold a book has none.
        let mut quote = full(1, 10.0, 11.0);
        quote[0] = 4;
        let c = ChainPacket::from_wire(&quote, &tick, 0, 0).expect("a copy");
        assert_eq!((c.kind, c.bid, c.ask), (PacketKind::Quote, 0.0, 0.0));
        assert_eq!((c.bid_qty, c.ask_qty, c.open_interest), (0, 0, 0));
        // A Full packet cut short reads no book, and does not crash.
        for len in [1, 62, 77, 81] {
            let cut = &full(1, 10.0, 11.0)[..len];
            let c = ChainPacket::from_wire(cut, &tick, 0, 0).expect("a copy");
            assert_eq!(c.ask, 0.0, "{len}");
        }
        for code in [1, 2] {
            let c = ChainPacket::from_wire(&[code], &tick, 0, 0).expect("a copy");
            assert_eq!(c.kind, PacketKind::Ticker);
        }
        for other in [&[][..], &[5], &[6], &[50]] {
            assert_eq!(ChainPacket::from_wire(other, &tick, 0, 0), None);
        }
    }

    #[test]
    fn test_offer_arm_and_missed() {
        let tap = ChainTap::new();
        let packet = full(1, 10.0, 11.0);
        let tick = |segment: u8| ParsedTick {
            security_id: 1,
            exchange_segment_code: segment,
            ..ParsedTick::default()
        };
        // Off: nothing happens.
        tap.offer(&packet, &tick(NSE_FNO), RECEIPT_UTC_NS);
        assert_eq!(tap.missed(), 0);
        let mut rx = tap.arm(2).expect("the first arm");
        assert!(tap.arm(2).is_none(), "one reader");
        // Indices, shares, currency, and unknown segment bytes are not options.
        for segment in [
            EXCHANGE_SEGMENT_IDX_I,
            EXCHANGE_SEGMENT_NSE_EQ,
            EXCHANGE_SEGMENT_NSE_CURRENCY,
            EXCHANGE_SEGMENT_BSE_EQ,
            EXCHANGE_SEGMENT_BSE_CURRENCY,
            6,
            9,
            99,
        ] {
            tap.offer(&packet, &tick(segment), RECEIPT_UTC_NS);
        }
        assert!(rx.try_recv().is_none());
        for segment in [NSE_FNO, MCX_COMM, BSE_FNO] {
            tap.offer(&packet, &tick(segment), RECEIPT_UTC_NS);
        }
        assert_eq!(tap.missed(), 1, "the third found the ring full");
        let first = rx.try_recv().expect("queued");
        assert_eq!(first.segment, NSE_FNO);
        assert_eq!(rx.try_recv().map(|p| p.segment), Some(MCX_COMM));
        // BSE_FNO also reaches the ring and carries the bumped loss_seq.
        tap.offer(&packet, &tick(BSE_FNO), RECEIPT_UTC_NS);
        let next = rx.try_recv().expect("queued");
        assert_eq!(next.segment, BSE_FNO);
        assert_ne!(next.loss_seq, first.loss_seq);
        // The reader is gone: counted, never a wait or a crash.
        drop(rx);
        tap.offer(&packet, &tick(NSE_FNO), RECEIPT_UTC_NS);
        assert_eq!(tap.missed(), 2);
    }

    #[test]
    fn test_holds_options_is_the_two_derivative_segments() {
        let held: Vec<u8> = (0..=u8::MAX).filter(|s| holds_options(*s)).collect();
        assert_eq!(held, [NSE_FNO, MCX_COMM, BSE_FNO]);
        assert_eq!((NSE_FNO, MCX_COMM, BSE_FNO), (2, 5, 8));
        assert!(holds_options(BSE_FNO));
        for non_option in [
            EXCHANGE_SEGMENT_IDX_I,
            EXCHANGE_SEGMENT_NSE_EQ,
            EXCHANGE_SEGMENT_NSE_CURRENCY,
            EXCHANGE_SEGMENT_BSE_EQ,
            EXCHANGE_SEGMENT_BSE_CURRENCY,
            6,
            9,
            99,
            u8::MAX,
        ] {
            assert!(!holds_options(non_option), "segment {non_option}");
        }
    }
}
