//! The typed rows a CAPTURE writer hands out (owner Quote 68 step 5).
//!
//! The offline check (`tv-raw-rebuild-check`) refolds recorded frames through
//! the live drain's own packet walk and writers and compares the rows with
//! the stored tables. A capture writer is the production writer with no
//! network sender: every gate, refusal, route and name lookup runs as live,
//! and the rows are taken out of the staged batch as values instead of being
//! written as text. Never built by the live lane.

use crate::tick_persistence::TickRow;

/// One `ticks` or `tick_quotes` row, as the encoding thread would write it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CapturedTick<'a> {
    /// `ticks` or `tick_quotes`.
    pub table: &'static str,
    /// Every column but the two below.
    pub row: TickRow,
    /// `exchange_timestamp` (`tick_quotes` only), IST nanos.
    pub exchange_ts_ist_nanos: Option<i64>,
    /// `contract`; `None` leaves the cell blank.
    pub contract: Option<&'a str>,
}

/// One `market_depth_book` row (one side of one packet's book).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CapturedBook<'a> {
    pub security_id: i64,
    pub segment: &'static str,
    pub depth_kind: &'static str,
    pub side: &'static str,
    /// Level prices, best first; a slot QuestDB cannot hold is NaN.
    pub prices: &'a [f64],
    pub quantities: &'a [f64],
    pub orders: &'a [f64],
    pub capture_seq: i64,
    /// Designated timestamp, IST nanos.
    pub ts_nanos: i64,
    /// `contract`; `None` leaves the cell blank.
    pub contract: Option<&'a str>,
}

#[cfg(test)]
mod tests {
    use crate::depth_persistence::{DEPTH_KIND_5, DepthBookPair, DepthWriter};
    use crate::tick_persistence::TickWriter;
    use tickvault_common::feed::Feed;
    use tickvault_common::tick_types::ParsedTick;

    /// 2026-12-23 12:00:00 IST as UTC nanos.
    const NOON_UTC_NANOS: i64 = 1_798_007_400_000_000_000;
    const IST: i64 = tickvault_common::constants::IST_UTC_OFFSET_NANOS;

    fn tick(id: u64) -> ParsedTick {
        ParsedTick {
            security_id: id,
            exchange_segment_code: 2,
            last_traded_price: 101.35,
            exchange_timestamp: u32::try_from((NOON_UTC_NANOS + IST) / 1_000_000_000)
                .expect("fits"),
            received_at_nanos: NOON_UTC_NANOS + 40_000_000,
            volume: 1_000,
            ..ParsedTick::default()
        }
    }

    /// The visited rows are the encoded rows: same count, same table, the
    /// quote stamped at arrival with the trade time beside it, and the text
    /// the encoder writes carries the visited numbers.
    #[test]
    fn test_take_tick_rows_match_the_encoded_text_and_empty_the_writer() {
        let mut w = TickWriter::capture(Feed::Dhan);
        w.append_tick_with_seq(&tick(900_000_007), 1 << 17)
            .expect("tick");
        w.append_tick_quote_with_seq(&tick(900_000_008), 2 << 17)
            .expect("quote");
        let text = w.buffer_utf8();
        let mut seen = Vec::new();
        let taken = w.take_tick_rows(|r| {
            seen.push((
                r.table,
                r.row.security_id,
                r.row.ts_ist_nanos,
                r.exchange_ts_ist_nanos,
                r.row.capture_seq,
                r.contract.map(str::to_owned),
            ));
        });
        assert_eq!(taken, 2);
        let trade = (NOON_UTC_NANOS + IST) / 1_000_000_000 * 1_000_000_000;
        assert_eq!(seen[0], ("ticks", 900_000_007, trade, None, 1 << 17, None));
        assert_eq!(
            seen[1],
            (
                "tick_quotes",
                900_000_008,
                NOON_UTC_NANOS + 40_000_000 + IST,
                Some(trade),
                2 << 17,
                None
            )
        );
        assert_eq!(text.lines().count(), 2, "{text}");
        for (line, row) in text.lines().zip(&seen) {
            assert!(line.starts_with(row.0), "{line}");
            assert!(line.contains(&row.2.to_string()), "{line}");
            assert!(line.contains(&format!("capture_seq={}i", row.4)), "{line}");
        }
        assert_eq!(w.pending(), 0);
        assert_eq!(w.take_tick_rows(|_| {}), 0, "nothing is handed out twice");
    }

    #[test]
    fn test_take_book_rows_hands_out_both_sides_and_empties_the_writer() {
        let mut w = DepthWriter::capture_book(Feed::Dhan);
        let (p, q, o) = ([1.5, f64::NAN], [10.0, 0.0], [2.0, 0.0]);
        let pair = DepthBookPair {
            security_id: 900_000_009,
            segment: "NSE_FNO",
            depth_kind: DEPTH_KIND_5,
            bid_prices: &p,
            bid_quantities: &q,
            bid_orders: &o,
            ask_prices: &p,
            ask_quantities: &q,
            ask_orders: &o,
            capture_seq: 3 << 17,
            ts_nanos: NOON_UTC_NANOS + IST,
        };
        let (bid, ask) = w.append_book_pair(&pair);
        assert!(bid.is_ok() && ask.is_ok());
        let mut sides = Vec::new();
        let taken = w.take_book_rows(|r| {
            assert_eq!(r.security_id, 900_000_009);
            assert_eq!(r.capture_seq, 3 << 17);
            assert_eq!(r.ts_nanos, NOON_UTC_NANOS + IST);
            assert_eq!(r.prices[0].to_bits(), 1.5_f64.to_bits());
            assert!(r.prices[1].is_nan(), "a refused slot keeps its place");
            assert_eq!(r.quantities, &q);
            sides.push(r.side);
        });
        assert_eq!(taken, 2);
        assert_eq!(sides, vec!["bid", "ask"]);
        assert_eq!(w.pending(), 0);
        assert_eq!(w.take_book_rows(|_| {}), 0);
    }
}
