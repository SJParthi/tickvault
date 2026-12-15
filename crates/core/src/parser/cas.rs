//! DhanHQ v2.6 Closing Auction Session (CAS) binary packet parsers.
//!
//! Decodes all three live-verified CAS binary packet shapes on the MainFeed
//! WebSocket (`wss://api-feed.dhan.co`) with **O(1) time and zero heap
//! allocations**:
//!
//! 1. **Code 9 (128 bytes)** — Stock CAS packet (`<BHBIfii` + 5×20B depth
//!    + `<if>`). Explicitly preserves NSE's `-0.01` ATO (At-The-Open / Market
//!    order) price sentinel (`has_market_orders = true`) and crossed call
//!    auction books (`bid_price > ask_price`).
//! 2. **Code 10 (12 bytes)** — Undocumented live CAS indicative index value
//!    packet (`<BHBIf>`): standard 8-byte header + `f32` indicative value.
//! 3. **Code 11 (33 bytes, SWAPPED HEADER)** — Documented CAS indicative index
//!    name packet: bytes `0..=1` carry `msg_length = 33` (`0x21 0x00`), byte
//!    `2` carries `response_code = 11` (`0x0b`), byte `3` carries
//!    `exchange_segment`, bytes `4..=24` carry a 21-byte NUL/space-padded
//!    index name, and bytes `25..=32` carry an `f64` indicative close.
//!
//! # Isolation
//! CAS packets represent *indicative* equilibrium prices and auction depth,
//! NOT executed trades (`LTP`). They decode into dedicated [`CasStockPacket`]
//! and [`CasIndexPacket`] types and never convert into `ParsedTick`.

use tickvault_common::constants::{
    CAS_ATO_PRICE_SENTINEL, CAS_INDEX_NAME_LEN, CAS_INDEX_NAME_OFFSET_CODE,
    CAS_INDEX_NAME_OFFSET_NAME, CAS_INDEX_NAME_OFFSET_SEGMENT, CAS_INDEX_NAME_OFFSET_VALUE,
    CAS_INDEX_NAME_PACKET_SIZE, CAS_INDEX_VALUE_OFFSET_VALUE, CAS_INDEX_VALUE_PACKET_SIZE,
    CAS_STOCK_OFFSET_BUY_QTY, CAS_STOCK_OFFSET_DEPTH, CAS_STOCK_OFFSET_IEP,
    CAS_STOCK_OFFSET_IMBALANCE_QTY, CAS_STOCK_OFFSET_REFERENCE_PRICE, CAS_STOCK_OFFSET_SELL_QTY,
    CAS_STOCK_PACKET_SIZE, DEPTH_LEVEL_OFFSET_ASK_ORDERS, DEPTH_LEVEL_OFFSET_ASK_PRICE,
    DEPTH_LEVEL_OFFSET_ASK_QTY, DEPTH_LEVEL_OFFSET_BID_ORDERS, DEPTH_LEVEL_OFFSET_BID_PRICE,
    DEPTH_LEVEL_OFFSET_BID_QTY, MARKET_DEPTH_LEVEL_SIZE, MARKET_DEPTH_LEVELS,
    RESPONSE_CODE_CAS_INDEX_NAME,
};
use tickvault_common::tick_types::MarketDepthLevel;

use super::read_helpers::{read_f32_le, read_f64_le};
use super::types::{PacketHeader, ParseError};

/// Decoded Code 9 (128-byte) CAS stock snapshot.
///
/// Copy, fixed-size, zero heap allocations. Price fields remain wire `f32`
/// here and are widened via `round_to_2dp(f32_to_f64_clean(_))` at the ILP
/// persistence boundary (STORAGE-GAP-02).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CasStockPacket {
    /// Security identifier (4-byte wire id widened to `u64`).
    pub security_id: u64,
    /// Binary exchange segment code (`1 = NSE_EQ`, `4 = BSE_EQ`).
    pub exchange_segment_code: u8,
    /// Local receive timestamp in nanoseconds since Unix epoch.
    pub received_at_nanos: i64,
    /// Indicative Equilibrium Price (`f32` from wire).
    pub iep: f32,
    /// Total buy quantity at IEP (signed `i32` widened to `i64`).
    pub buy_qty_at_iep: i64,
    /// Total sell quantity at IEP (signed `i32` widened to `i64`).
    pub sell_qty_at_iep: i64,
    /// Indicative imbalance quantity (signed `i32` widened to `i64` — safe for `i32::MIN`).
    pub imbalance_qty: i64,
    /// CAS reference price (15:15–15:30 VWAP, NSE transcode 7338).
    pub reference_price: f32,
    /// True iff any of the 5 depth levels carries the `-0.01` ATO market-order sentinel.
    pub has_market_orders: bool,
    /// 5-level closing-auction order book (may be intentionally crossed and carry `-0.01`).
    pub depth: [MarketDepthLevel; MARKET_DEPTH_LEVELS],
}

/// Decoded CAS indicative index packet (Code 10 live 12B or Code 11 docs 33B).
///
/// Copy, fixed-size, zero heap allocations.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CasIndexPacket {
    /// Undocumented live Code 10 (12-byte standard header + `f32` value).
    ById {
        security_id: u64,
        exchange_segment_code: u8,
        received_at_nanos: i64,
        indicative_value: f32,
    },
    /// Documented Code 11 (33-byte swapped header + 21B ASCII name + `f64` close).
    ByName {
        exchange_segment_code: u8,
        received_at_nanos: i64,
        /// Sanitized printable ASCII bytes in `0..index_name_len as usize`, zero-padded.
        index_name: [u8; CAS_INDEX_NAME_LEN],
        /// Valid byte length inside `index_name` (`0..=21`).
        index_name_len: u8,
        /// 64-bit indicative index close.
        indicative_close: f64,
    },
}

impl CasIndexPacket {
    /// Returns the sanitized printable ASCII index name for `ByName`, or `""` for `ById`.
    #[must_use]
    #[inline]
    pub fn index_name_str(&self) -> &str {
        match self {
            Self::ById { .. } => "",
            Self::ByName {
                index_name,
                index_name_len,
                ..
            } => {
                let len = usize::from(*index_name_len).min(CAS_INDEX_NAME_LEN);
                index_name
                    .get(..len)
                    .and_then(|s| std::str::from_utf8(s).ok())
                    .unwrap_or("")
            }
        }
    }

    /// Returns the exchange segment code for either variant.
    #[must_use]
    #[inline]
    pub const fn exchange_segment_code(&self) -> u8 {
        match self {
            Self::ById {
                exchange_segment_code,
                ..
            }
            | Self::ByName {
                exchange_segment_code,
                ..
            } => *exchange_segment_code,
        }
    }

    /// Returns the local receipt timestamp in nanoseconds for either variant.
    #[must_use]
    #[inline]
    pub const fn received_at_nanos(&self) -> i64 {
        match self {
            Self::ById {
                received_at_nanos, ..
            }
            | Self::ByName {
                received_at_nanos, ..
            } => *received_at_nanos,
        }
    }
}

/// Returns `true` iff `raw` starts with the exact 3-byte Code 11 swapped header
/// `[33, 0, 11]` (`msg_length = 33u16 LE`, `response_code = 11u8`).
///
/// Standard-header `[11, ...]` and non-matching `[33, !=0, ...]` or `[33, 0, !=11]`
/// return `false`.
#[must_use]
#[inline]
pub fn is_swapped_cas_index_name(raw: &[u8]) -> bool {
    let Some(prefix) = raw.get(..3) else {
        return false;
    };
    let [len_lo, len_hi] = (CAS_INDEX_NAME_PACKET_SIZE as u16).to_le_bytes();
    prefix.first().copied() == Some(len_lo)
        && prefix.get(1).copied() == Some(len_hi)
        && prefix.get(CAS_INDEX_NAME_OFFSET_CODE).copied() == Some(RESPONSE_CODE_CAS_INDEX_NAME)
}

/// Returns `true` iff `price` is NSE's `-0.01` ATO market-order wire sentinel.
#[must_use]
#[inline]
pub fn is_ato_price_sentinel(price: f32) -> bool {
    price.is_finite() && price < 0.0 && (price - CAS_ATO_PRICE_SENTINEL).abs() < 1e-6_f32
}

/// Reads a signed `i16` LE at `offset` and clamps negative wire noise to `0`.
#[allow(clippy::indexing_slicing)] // APPROVED: fixed &[u8; 128] bounded by CAS_STOCK_PACKET_SIZE
#[allow(clippy::arithmetic_side_effects)] // APPROVED: offset + 1 bounded by 128-byte fixed array
#[inline(always)]
fn read_nonneg_i16_as_u16(raw: &[u8; CAS_STOCK_PACKET_SIZE], offset: usize) -> u16 {
    let signed = i16::from_le_bytes([raw[offset], raw[offset + 1]]);
    u16::try_from(signed).unwrap_or(0)
}

#[allow(clippy::indexing_slicing)] // APPROVED: fixed &[u8; 128] bounded by CAS_STOCK_PACKET_SIZE
#[allow(clippy::arithmetic_side_effects)] // APPROVED: constant offset + 4 <= 128
#[inline(always)]
fn read_f32_128(raw: &[u8; CAS_STOCK_PACKET_SIZE], offset: usize) -> f32 {
    f32::from_le_bytes([
        raw[offset],
        raw[offset + 1],
        raw[offset + 2],
        raw[offset + 3],
    ])
}

#[allow(clippy::indexing_slicing)] // APPROVED: fixed &[u8; 128] bounded by CAS_STOCK_PACKET_SIZE
#[allow(clippy::arithmetic_side_effects)] // APPROVED: constant offset + 4 <= 128
#[inline(always)]
fn read_i32_128(raw: &[u8; CAS_STOCK_PACKET_SIZE], offset: usize) -> i32 {
    i32::from_le_bytes([
        raw[offset],
        raw[offset + 1],
        raw[offset + 2],
        raw[offset + 3],
    ])
}

/// Parses a 128-byte Code 9 CAS stock packet.
///
/// # Performance
/// O(1) — single length check to `&[u8; 128]`, zero per-field bounds checks,
/// zero heap allocations.
#[inline]
#[allow(clippy::arithmetic_side_effects)] // APPROVED: constant offsets bounded by CAS_STOCK_PACKET_SIZE (128); 5-level fixed loop
pub fn parse_cas_stock_packet(
    raw: &[u8],
    header: &PacketHeader,
    received_at_nanos: i64,
) -> Result<CasStockPacket, ParseError> {
    let Some(pkt): Option<&[u8; CAS_STOCK_PACKET_SIZE]> = raw
        .get(..CAS_STOCK_PACKET_SIZE)
        .and_then(|s| s.try_into().ok())
    else {
        return Err(ParseError::InsufficientBytes {
            expected: CAS_STOCK_PACKET_SIZE,
            actual: raw.len(),
        });
    };

    let iep = read_f32_128(pkt, CAS_STOCK_OFFSET_IEP);
    let buy_qty_at_iep = i64::from(read_i32_128(pkt, CAS_STOCK_OFFSET_BUY_QTY).max(0));
    let sell_qty_at_iep = i64::from(read_i32_128(pkt, CAS_STOCK_OFFSET_SELL_QTY).max(0));

    let mut depth = [MarketDepthLevel::default(); MARKET_DEPTH_LEVELS];
    let mut has_market_orders = false;
    for (i, level) in depth.iter_mut().enumerate() {
        let base = CAS_STOCK_OFFSET_DEPTH + i * MARKET_DEPTH_LEVEL_SIZE;
        let bid_quantity =
            u32::try_from(read_i32_128(pkt, base + DEPTH_LEVEL_OFFSET_BID_QTY)).unwrap_or(0);
        let ask_quantity =
            u32::try_from(read_i32_128(pkt, base + DEPTH_LEVEL_OFFSET_ASK_QTY)).unwrap_or(0);
        let bid_orders = read_nonneg_i16_as_u16(pkt, base + DEPTH_LEVEL_OFFSET_BID_ORDERS);
        let ask_orders = read_nonneg_i16_as_u16(pkt, base + DEPTH_LEVEL_OFFSET_ASK_ORDERS);
        let bid_price = read_f32_128(pkt, base + DEPTH_LEVEL_OFFSET_BID_PRICE);
        let ask_price = read_f32_128(pkt, base + DEPTH_LEVEL_OFFSET_ASK_PRICE);

        has_market_orders |= is_ato_price_sentinel(bid_price) | is_ato_price_sentinel(ask_price);

        *level = MarketDepthLevel {
            bid_quantity,
            ask_quantity,
            bid_orders,
            ask_orders,
            bid_price,
            ask_price,
        };
    }

    let imbalance_qty = i64::from(read_i32_128(pkt, CAS_STOCK_OFFSET_IMBALANCE_QTY));
    let reference_price = read_f32_128(pkt, CAS_STOCK_OFFSET_REFERENCE_PRICE);

    Ok(CasStockPacket {
        security_id: header.security_id,
        exchange_segment_code: header.exchange_segment_code,
        received_at_nanos,
        iep,
        buy_qty_at_iep,
        sell_qty_at_iep,
        imbalance_qty,
        reference_price,
        has_market_orders,
        depth,
    })
}

/// Parses a 12-byte Code 10 live CAS indicative index value packet.
///
/// # Performance
/// O(1) — single `f32` read after header check, zero heap allocations.
#[inline]
pub fn parse_cas_index_value_packet(
    raw: &[u8],
    header: &PacketHeader,
    received_at_nanos: i64,
) -> Result<CasIndexPacket, ParseError> {
    if raw.len() < CAS_INDEX_VALUE_PACKET_SIZE {
        return Err(ParseError::InsufficientBytes {
            expected: CAS_INDEX_VALUE_PACKET_SIZE,
            actual: raw.len(),
        });
    }
    let indicative_value = read_f32_le(raw, CAS_INDEX_VALUE_OFFSET_VALUE);
    Ok(CasIndexPacket::ById {
        security_id: header.security_id,
        exchange_segment_code: header.exchange_segment_code,
        received_at_nanos,
        indicative_value,
    })
}

/// Parses a 33-byte Code 11 swapped-header CAS indicative index name packet.
///
/// Caller has already matched [`is_swapped_cas_index_name`] (`raw[0..3] == [33, 0, 11]`).
/// Truncates `index_name` at the first `0x00` byte, sanitizes non-printable,
/// non-ASCII, and ILP tag delimiter (`','`, `'='`) bytes to `'?'` (guaranteeing
/// valid UTF-8 and zero-alloc `Cow::Borrowed` downstream in ILP encoding),
/// and trims trailing ASCII spaces — all on the stack with zero heap allocations.
///
/// # Performance
/// O(1) — bounded 21-byte scan + one `f64` read, zero heap allocations.
#[inline]
#[allow(clippy::indexing_slicing)] // APPROVED: length verified >= CAS_INDEX_NAME_PACKET_SIZE (33)
#[allow(clippy::arithmetic_side_effects)] // APPROVED: bounded by CAS_INDEX_NAME_LEN (21)
pub fn parse_cas_index_name_packet(
    raw: &[u8],
    received_at_nanos: i64,
) -> Result<CasIndexPacket, ParseError> {
    if raw.len() < CAS_INDEX_NAME_PACKET_SIZE {
        return Err(ParseError::InsufficientBytes {
            expected: CAS_INDEX_NAME_PACKET_SIZE,
            actual: raw.len(),
        });
    }

    let exchange_segment_code = raw[CAS_INDEX_NAME_OFFSET_SEGMENT];
    let name_slice = &raw[CAS_INDEX_NAME_OFFSET_NAME..CAS_INDEX_NAME_OFFSET_VALUE];

    let mut index_name = [0u8; CAS_INDEX_NAME_LEN];
    let mut len: usize = 0;
    for &b in name_slice {
        if b == 0 {
            break;
        }
        // Keep printable ASCII (0x20..=0x7E) excluding ILP symbol delimiters (',' and '=');
        // replace others with '?' so downstream ILP encoding stays 100% zero-alloc (Cow::Borrowed).
        let clean = if matches!(b, 0x20..=0x7E) && !matches!(b, b',' | b'=') {
            b
        } else {
            b'?'
        };
        index_name[len] = clean;
        len += 1;
    }
    while len > 0 && index_name[len - 1] == b' ' {
        index_name[len - 1] = 0;
        len -= 1;
    }

    let indicative_close = read_f64_le(raw, CAS_INDEX_NAME_OFFSET_VALUE);

    Ok(CasIndexPacket::ByName {
        exchange_segment_code,
        received_at_nanos,
        index_name,
        index_name_len: len as u8,
        indicative_close,
    })
}

#[cfg(test)]
#[allow(clippy::indexing_slicing)] // APPROVED: test fixture construction
#[allow(clippy::arithmetic_side_effects)] // APPROVED: test fixture construction
mod tests {
    use super::*;
    use tickvault_common::constants::{
        EXCHANGE_SEGMENT_IDX_I, EXCHANGE_SEGMENT_NSE_EQ, RESPONSE_CODE_CAS_INDEX_VALUE,
        RESPONSE_CODE_CAS_STOCK,
    };

    /// Builds a valid 128-byte Code 9 CAS stock packet (modeled on live Nov 23 `CAS_1333`).
    #[allow(clippy::too_many_arguments)]
    fn build_cas_stock_bytes(
        segment: u8,
        security_id: u32,
        iep: f32,
        buy_qty: i32,
        sell_qty: i32,
        depth: [(i32, i32, i16, i16, f32, f32); 5],
        imbalance: i32,
        ref_price: f32,
    ) -> [u8; CAS_STOCK_PACKET_SIZE] {
        let mut buf = [0u8; CAS_STOCK_PACKET_SIZE];
        buf[0] = RESPONSE_CODE_CAS_STOCK;
        buf[1..3].copy_from_slice(&(CAS_STOCK_PACKET_SIZE as u16).to_le_bytes());
        buf[3] = segment;
        buf[4..8].copy_from_slice(&security_id.to_le_bytes());
        buf[8..12].copy_from_slice(&iep.to_le_bytes());
        buf[12..16].copy_from_slice(&buy_qty.to_le_bytes());
        buf[16..20].copy_from_slice(&sell_qty.to_le_bytes());
        for (i, (bq, aq, bo, ao, bp, ap)) in depth.iter().enumerate() {
            let base = CAS_STOCK_OFFSET_DEPTH + i * MARKET_DEPTH_LEVEL_SIZE;
            buf[base..base + 4].copy_from_slice(&bq.to_le_bytes());
            buf[base + 4..base + 8].copy_from_slice(&aq.to_le_bytes());
            buf[base + 8..base + 10].copy_from_slice(&bo.to_le_bytes());
            buf[base + 10..base + 12].copy_from_slice(&ao.to_le_bytes());
            buf[base + 12..base + 16].copy_from_slice(&bp.to_le_bytes());
            buf[base + 16..base + 20].copy_from_slice(&ap.to_le_bytes());
        }
        buf[120..124].copy_from_slice(&imbalance.to_le_bytes());
        buf[124..128].copy_from_slice(&ref_price.to_le_bytes());
        buf
    }

    fn build_cas_index_value_bytes(
        segment: u8,
        security_id: u32,
        value: f32,
    ) -> [u8; CAS_INDEX_VALUE_PACKET_SIZE] {
        let mut buf = [0u8; CAS_INDEX_VALUE_PACKET_SIZE];
        buf[0] = RESPONSE_CODE_CAS_INDEX_VALUE;
        buf[1..3].copy_from_slice(&(CAS_INDEX_VALUE_PACKET_SIZE as u16).to_le_bytes());
        buf[3] = segment;
        buf[4..8].copy_from_slice(&security_id.to_le_bytes());
        buf[8..12].copy_from_slice(&value.to_le_bytes());
        buf
    }

    fn build_cas_index_name_bytes(
        segment: u8,
        name: &[u8],
        value: f64,
    ) -> [u8; CAS_INDEX_NAME_PACKET_SIZE] {
        let mut buf = [0u8; CAS_INDEX_NAME_PACKET_SIZE];
        buf[0..2].copy_from_slice(&(CAS_INDEX_NAME_PACKET_SIZE as u16).to_le_bytes());
        buf[2] = RESPONSE_CODE_CAS_INDEX_NAME;
        buf[3] = segment;
        let n = name.len().min(CAS_INDEX_NAME_LEN);
        buf[4..4 + n].copy_from_slice(&name[..n]);
        buf[25..33].copy_from_slice(&value.to_le_bytes());
        buf
    }

    #[test]
    fn test_parse_cas_stock_packet_live_nov23_hdfcbank_crossed_book_and_is_ato_price_sentinel() {
        // Modeled on DhanHQ-py live Nov 23, 2026 capture CAS_1333 (HDFC Bank).
        assert!(is_ato_price_sentinel(-0.01_f32));
        assert!(!is_ato_price_sentinel(0.0_f32));
        assert!(!is_ato_price_sentinel(817.80_f32));
        assert!(!is_ato_price_sentinel(f32::NAN));
        assert!(!is_ato_price_sentinel(f32::NEG_INFINITY));
        let raw = build_cas_stock_bytes(
            EXCHANGE_SEGMENT_NSE_EQ,
            1333,
            817.80,
            5_137_854,
            3_872_091,
            [
                (100_000, 95_000, 42, 38, 842.10, 793.10), // intentionally crossed book!
                (80_000, 70_000, 30, 25, 830.00, 805.00),
                (60_000, 50_000, 20, 18, 825.00, 810.00),
                (40_000, 30_000, 15, 12, 820.00, 815.00),
                (1_802_786, 2_318_926, 696, 203, -0.01, -0.01), // ATO market-order sentinel!
            ],
            53_857,
            817.60,
        );
        let hdr = PacketHeader {
            response_code: RESPONSE_CODE_CAS_STOCK,
            message_length: 128,
            exchange_segment_code: EXCHANGE_SEGMENT_NSE_EQ,
            security_id: 1333,
        };
        let pkt = parse_cas_stock_packet(&raw, &hdr, 1_795_447_800_000_000_000)
            .expect("valid 128B CAS stock packet");
        assert_eq!(pkt.security_id, 1333);
        assert_eq!(pkt.exchange_segment_code, EXCHANGE_SEGMENT_NSE_EQ);
        assert!((pkt.iep - 817.80_f32).abs() < 1e-4);
        assert_eq!(pkt.buy_qty_at_iep, 5_137_854);
        assert_eq!(pkt.sell_qty_at_iep, 3_872_091);
        assert_eq!(pkt.imbalance_qty, 53_857);
        assert!((pkt.reference_price - 817.60_f32).abs() < 1e-4);
        assert!(pkt.has_market_orders, "-0.01 ATO sentinel must set flag");
        // Crossed book at level 0 preserved verbatim.
        assert!(pkt.depth[0].bid_price > pkt.depth[0].ask_price);
        assert!((pkt.depth[4].bid_price - (-0.01_f32)).abs() < 1e-6);
        assert_eq!(pkt.depth[4].bid_quantity, 1_802_786);
        assert_eq!(pkt.depth[4].ask_quantity, 2_318_926);
        assert_eq!(pkt.depth[4].bid_orders, 696);
        assert_eq!(pkt.depth[4].ask_orders, 203);
    }

    #[test]
    fn test_cas_stock_i32_min_imbalance_and_no_market_orders() {
        let raw = build_cas_stock_bytes(
            EXCHANGE_SEGMENT_NSE_EQ,
            2885,
            2950.25,
            100,
            200,
            [(10, 20, 1, 2, 2950.0, 2950.5); 5],
            i32::MIN,
            2948.0,
        );
        let hdr = PacketHeader {
            response_code: RESPONSE_CODE_CAS_STOCK,
            message_length: 128,
            exchange_segment_code: EXCHANGE_SEGMENT_NSE_EQ,
            security_id: 2885,
        };
        let pkt = parse_cas_stock_packet(&raw, &hdr, 123).expect("valid");
        assert_eq!(pkt.imbalance_qty, i64::from(i32::MIN));
        assert!(!pkt.has_market_orders);
    }

    #[test]
    fn test_cas_stock_truncation_fails_with_expected_128() {
        let hdr = PacketHeader {
            response_code: RESPONSE_CODE_CAS_STOCK,
            message_length: 128,
            exchange_segment_code: EXCHANGE_SEGMENT_NSE_EQ,
            security_id: 1333,
        };
        for len in [0, 8, 64, 127] {
            let err = parse_cas_stock_packet(&vec![0u8; len], &hdr, 0).unwrap_err();
            assert!(matches!(
                err,
                ParseError::InsufficientBytes {
                    expected: 128,
                    actual
                } if actual == len
            ));
        }
    }

    #[test]
    fn test_parse_cas_index_value_packet_live_nov23_index_13_and_25_code_10() {
        let raw13 = build_cas_index_value_bytes(EXCHANGE_SEGMENT_IDX_I, 13, 25_349.65);
        let hdr13 = PacketHeader {
            response_code: RESPONSE_CODE_CAS_INDEX_VALUE,
            message_length: 12,
            exchange_segment_code: EXCHANGE_SEGMENT_IDX_I,
            security_id: 13,
        };
        let pkt = parse_cas_index_value_packet(&raw13, &hdr13, 42).expect("valid 12B");
        match pkt {
            CasIndexPacket::ById {
                security_id,
                exchange_segment_code,
                received_at_nanos,
                indicative_value,
            } => {
                assert_eq!(security_id, 13);
                assert_eq!(exchange_segment_code, EXCHANGE_SEGMENT_IDX_I);
                assert_eq!(received_at_nanos, 42);
                assert!((indicative_value - 25_349.65_f32).abs() < 1e-2);
            }
            other => panic!("expected ById, got {other:?}"),
        }
        assert_eq!(pkt.index_name_str(), "");
        assert_eq!(pkt.exchange_segment_code(), EXCHANGE_SEGMENT_IDX_I);
        assert_eq!(pkt.received_at_nanos(), 42);
    }

    #[test]
    fn test_is_swapped_cas_index_name_and_parse_cas_index_name_packet_and_index_name_str() {
        // Exact match: [33, 0, 11]
        assert!(is_swapped_cas_index_name(&[33, 0, 11]));
        assert!(is_swapped_cas_index_name(&[33, 0, 11, 0, 0]));
        // Short / non-matching prefixes must return false.
        assert!(!is_swapped_cas_index_name(&[]));
        assert!(!is_swapped_cas_index_name(&[33]));
        assert!(!is_swapped_cas_index_name(&[33, 0]));
        assert!(!is_swapped_cas_index_name(&[11, 33, 0]));
        assert!(!is_swapped_cas_index_name(&[33, 1, 11]));
        assert!(!is_swapped_cas_index_name(&[33, 0, 10]));

        // NUL truncation stops at FIRST 0x00 and trims trailing spaces.
        let raw =
            build_cas_index_name_bytes(EXCHANGE_SEGMENT_IDX_I, b"NIFTY 50  \0GARBAGE", 25_349.65);
        let pkt = parse_cas_index_name_packet(&raw, 99).expect("valid 33B");
        assert_eq!(pkt.index_name_str(), "NIFTY 50");
        assert_eq!(pkt.exchange_segment_code(), EXCHANGE_SEGMENT_IDX_I);
        assert_eq!(pkt.received_at_nanos(), 99);
        match pkt {
            CasIndexPacket::ByName {
                indicative_close, ..
            } => assert!((indicative_close - 25_349.65).abs() < 1e-9),
            other => panic!("expected ByName, got {other:?}"),
        }

        // Non-UTF8 / control bytes sanitized to '?' without panic.
        let raw_bad = build_cas_index_name_bytes(
            EXCHANGE_SEGMENT_IDX_I,
            &[b'N', 0xFF, b'\n', b'I', b'F'],
            1234.5,
        );
        let pkt_bad = parse_cas_index_name_packet(&raw_bad, 0).expect("valid");
        assert_eq!(pkt_bad.index_name_str(), "N??IF");
    }

    #[test]
    fn test_code_11_truncation_returns_expected_33() {
        for len in 3..CAS_INDEX_NAME_PACKET_SIZE {
            let mut buf = vec![0u8; len];
            buf[0] = 33;
            buf[1] = 0;
            buf[2] = 11;
            let err = parse_cas_index_name_packet(&buf, 0).unwrap_err();
            assert!(matches!(
                err,
                ParseError::InsufficientBytes {
                    expected: 33,
                    actual
                } if actual == len
            ));
        }
    }

    #[test]
    fn test_ato_epsilon_rejects_near_misses_and_negative_i16_orders_clamp_to_zero() {
        assert!(is_ato_price_sentinel(-0.01_f32));
        assert!(!is_ato_price_sentinel(-0.009_99_f32));
        assert!(!is_ato_price_sentinel(-0.010_01_f32));
        assert!(!is_ato_price_sentinel(-0.02_f32));
        assert!(!is_ato_price_sentinel(0.01_f32));
        assert!(!is_ato_price_sentinel(f32::NAN));
        assert!(!is_ato_price_sentinel(f32::NEG_INFINITY));

        let mut raw = [0u8; CAS_STOCK_PACKET_SIZE];
        raw[0] = 9;
        raw[1..3].copy_from_slice(&(CAS_STOCK_PACKET_SIZE as u16).to_le_bytes());
        raw[3] = 1; // NSE_EQ
        raw[4..8].copy_from_slice(&1333_u32.to_le_bytes());
        raw[CAS_STOCK_OFFSET_IEP..CAS_STOCK_OFFSET_IEP + 4]
            .copy_from_slice(&817.80_f32.to_le_bytes());
        // Level 0: negative i16 bid_orders (-1) and ask_orders (i16::MIN), plus -0.00999 (not ATO)
        let base = CAS_STOCK_OFFSET_DEPTH;
        raw[base + DEPTH_LEVEL_OFFSET_BID_ORDERS..base + DEPTH_LEVEL_OFFSET_BID_ORDERS + 2]
            .copy_from_slice(&(-1_i16).to_le_bytes());
        raw[base + DEPTH_LEVEL_OFFSET_ASK_ORDERS..base + DEPTH_LEVEL_OFFSET_ASK_ORDERS + 2]
            .copy_from_slice(&i16::MIN.to_le_bytes());
        raw[base + DEPTH_LEVEL_OFFSET_BID_PRICE..base + DEPTH_LEVEL_OFFSET_BID_PRICE + 4]
            .copy_from_slice(&(-0.009_99_f32).to_le_bytes());
        raw[base + DEPTH_LEVEL_OFFSET_ASK_PRICE..base + DEPTH_LEVEL_OFFSET_ASK_PRICE + 4]
            .copy_from_slice(&(-0.02_f32).to_le_bytes());

        let hdr = PacketHeader {
            response_code: 9,
            message_length: CAS_STOCK_PACKET_SIZE as u16,
            exchange_segment_code: 1,
            security_id: 1333,
        };
        raw[CAS_STOCK_OFFSET_BUY_QTY..CAS_STOCK_OFFSET_BUY_QTY + 4]
            .copy_from_slice(&(-50_i32).to_le_bytes());
        raw[CAS_STOCK_OFFSET_SELL_QTY..CAS_STOCK_OFFSET_SELL_QTY + 4]
            .copy_from_slice(&i32::MIN.to_le_bytes());
        let pkt = parse_cas_stock_packet(&raw, &hdr, 123).expect("valid stock packet");
        assert_eq!(pkt.buy_qty_at_iep, 0, "negative buy_qty_at_iep clamps to 0");
        assert_eq!(
            pkt.sell_qty_at_iep, 0,
            "negative sell_qty_at_iep clamps to 0"
        );
        assert_eq!(pkt.depth[0].bid_orders, 0);
        assert_eq!(pkt.depth[0].ask_orders, 0);
        assert!(
            !pkt.has_market_orders,
            "-0.00999 and -0.02 must not trigger ATO flag"
        );

        // Code 11: ',' and '=' must be replaced on-stack with '?' for zero-alloc ILP encoding.
        let mut raw11 = [0u8; CAS_INDEX_NAME_PACKET_SIZE];
        raw11[0..2].copy_from_slice(&(CAS_INDEX_NAME_PACKET_SIZE as u16).to_le_bytes());
        raw11[2] = 11;
        raw11[3] = 0;
        raw11[4..13].copy_from_slice(b"NIFTY,50=");
        raw11[25..33].copy_from_slice(&25_100.25_f64.to_le_bytes());
        let CasIndexPacket::ByName {
            index_name,
            index_name_len,
            ..
        } = parse_cas_index_name_packet(&raw11, 456).expect("valid code 11")
        else {
            panic!("expected ByName"); // APPROVED: test
        };
        assert_eq!(&index_name[..usize::from(index_name_len)], b"NIFTY?50?");
    }

    #[test]
    fn test_cas_index_packet_exchange_segment_code_returns_nonzero_segment() {
        let raw_by_id = build_cas_index_value_bytes(EXCHANGE_SEGMENT_NSE_EQ, 1333, 25_000.0);
        let hdr_by_id = PacketHeader {
            response_code: RESPONSE_CODE_CAS_INDEX_VALUE,
            message_length: 12,
            exchange_segment_code: EXCHANGE_SEGMENT_NSE_EQ,
            security_id: 1333,
        };
        let by_id = parse_cas_index_value_packet(&raw_by_id, &hdr_by_id, 100)
            .expect("valid 12B non-zero segment");
        assert_eq!(by_id.exchange_segment_code(), EXCHANGE_SEGMENT_NSE_EQ);
        assert_eq!(by_id.exchange_segment_code(), 1);

        let raw_by_name =
            build_cas_index_name_bytes(EXCHANGE_SEGMENT_NSE_EQ, b"NIFTY 50", 25_000.0);
        let by_name =
            parse_cas_index_name_packet(&raw_by_name, 200).expect("valid 33B non-zero segment");
        assert_eq!(by_name.exchange_segment_code(), EXCHANGE_SEGMENT_NSE_EQ);
        assert_eq!(by_name.exchange_segment_code(), 1);
    }
}
