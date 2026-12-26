//! Wave 43 (W43-1) hot-path O(1), DT1 parked-consumer WakeGate, and PF-3
//! verification tests for `tickvault-core`.

use std::sync::Arc;
use std::time::Duration;

use tickvault_common::constants::{
    CAS_INDEX_NAME_PACKET_SIZE, CAS_INDEX_VALUE_PACKET_SIZE, CAS_STOCK_PACKET_SIZE,
    DEEP_DEPTH_HEADER_OFFSET_FEED_CODE, DEEP_DEPTH_HEADER_SIZE, DEEP_DEPTH_LEVEL_SIZE,
    DISCONNECT_PACKET_SIZE, FULL_QUOTE_PACKET_SIZE, MARKET_STATUS_PACKET_SIZE, OI_PACKET_SIZE,
    PREVIOUS_CLOSE_PACKET_SIZE, QUOTE_PACKET_SIZE, RESPONSE_CODE_CAS_INDEX_NAME,
    RESPONSE_CODE_CAS_INDEX_VALUE, RESPONSE_CODE_CAS_STOCK, RESPONSE_CODE_DISCONNECT,
    RESPONSE_CODE_FULL, RESPONSE_CODE_INDEX_TICKER, RESPONSE_CODE_MARKET_STATUS, RESPONSE_CODE_OI,
    RESPONSE_CODE_PREVIOUS_CLOSE, RESPONSE_CODE_QUOTE, RESPONSE_CODE_TICKER, TICKER_PACKET_SIZE,
};
use tickvault_core::parser::depth::{DepthFeedKind, stacked_depth_disconnect_reason};
use tickvault_core::parser::dispatcher::stacked_disconnect_reason;
use tickvault_core::websocket::connection::{FrameClass, classify_frame};
use tickvault_core::websocket::frame_ring::{FrameRingTrySendError, frame_ring};
use tickvault_core::websocket::frame_ring_wake::{BeforeSleep, WakeGate};
use tickvault_core::websocket::pool_budget::DhanEndpointType;
use tickvault_core::websocket::pool_supervisor::{RingByteBudget, RingReserve};
use tickvault_core::websocket::types::DisconnectCode;

const DEPTH_DISCONNECT_PACKET_SIZE: usize = DEEP_DEPTH_HEADER_SIZE + 2;

const LEGACY_MAX_PACKETS_PER_FRAME: u32 = 70_000;

/// Exact pre-Wave-43 legacy `classify_frame` reference implementation (no O(1)
/// single-packet fast-path). Used as an oracle to prove 100% byte-for-byte
/// parity with the PF-3 fast-path across all frame shapes.
fn legacy_classify_frame(endpoint: DhanEndpointType, frame: &[u8]) -> FrameClass {
    let (expected_len, code_offset, reason_offset) = match endpoint {
        DhanEndpointType::Depth20 | DhanEndpointType::Depth200 => (
            DEEP_DEPTH_HEADER_SIZE + 2,
            DEEP_DEPTH_HEADER_OFFSET_FEED_CODE,
            DEEP_DEPTH_HEADER_SIZE,
        ),
        DhanEndpointType::MainFeed | DhanEndpointType::OrderUpdate => {
            (DISCONNECT_PACKET_SIZE, 0, DISCONNECT_PACKET_SIZE - 2)
        }
    };
    if frame.len() != expected_len {
        let stacked = match endpoint {
            DhanEndpointType::MainFeed => {
                stacked_disconnect_reason(frame, LEGACY_MAX_PACKETS_PER_FRAME)
            }
            DhanEndpointType::Depth20 => stacked_depth_disconnect_reason(
                frame,
                DepthFeedKind::Twenty,
                LEGACY_MAX_PACKETS_PER_FRAME,
            ),
            DhanEndpointType::Depth200 => stacked_depth_disconnect_reason(
                frame,
                DepthFeedKind::TwoHundred,
                LEGACY_MAX_PACKETS_PER_FRAME,
            ),
            DhanEndpointType::OrderUpdate => None,
        };
        if let Some(reason) = stacked {
            return FrameClass::Disconnect(DisconnectCode::from_u16(reason));
        }
        return FrameClass::Data;
    }
    let Some(&code) = frame.get(code_offset) else {
        return FrameClass::Data;
    };
    if code != RESPONSE_CODE_DISCONNECT {
        return FrameClass::Data;
    }
    let Some(raw) = frame.get(reason_offset..reason_offset + 2) else {
        return FrameClass::Data;
    };
    let reason = u16::from_le_bytes([raw[0], raw[1]]);
    FrameClass::Disconnect(DisconnectCode::from_u16(reason))
}

fn main_packet(code: u8, len: usize) -> Vec<u8> {
    let mut buf = vec![0u8; len];
    if !buf.is_empty() {
        buf[0] = code;
    }
    buf
}

fn main_disconnect(reason: u16) -> Vec<u8> {
    let mut buf = vec![0u8; DISCONNECT_PACKET_SIZE];
    buf[0] = RESPONSE_CODE_DISCONNECT;
    buf[8..10].copy_from_slice(&reason.to_le_bytes());
    buf
}

fn swapped_cas_index_name() -> Vec<u8> {
    let mut buf = vec![0u8; CAS_INDEX_NAME_PACKET_SIZE];
    buf[0..2].copy_from_slice(&(CAS_INDEX_NAME_PACKET_SIZE as u16).to_le_bytes());
    buf[2] = RESPONSE_CODE_CAS_INDEX_NAME;
    buf
}

fn depth_packet(feed_code: u8, row_count: u32, total_len: usize) -> Vec<u8> {
    let mut buf = vec![0u8; total_len];
    buf[0..2].copy_from_slice(&(total_len as u16).to_le_bytes());
    buf[DEEP_DEPTH_HEADER_OFFSET_FEED_CODE] = feed_code;
    buf[8..12].copy_from_slice(&row_count.to_le_bytes());
    buf
}

fn depth_disconnect(reason: u16) -> Vec<u8> {
    let mut buf = vec![0u8; DEPTH_DISCONNECT_PACKET_SIZE];
    buf[0..2].copy_from_slice(&(DEPTH_DISCONNECT_PACKET_SIZE as u16).to_le_bytes());
    buf[DEEP_DEPTH_HEADER_OFFSET_FEED_CODE] = RESPONSE_CODE_DISCONNECT;
    buf[DEEP_DEPTH_HEADER_SIZE..DEEP_DEPTH_HEADER_SIZE + 2].copy_from_slice(&reason.to_le_bytes());
    buf
}

#[test]
fn test_wave43_classify_frame_single_packet_o1_matches_legacy_walk() {
    let main_single_packets = [
        main_packet(RESPONSE_CODE_INDEX_TICKER, TICKER_PACKET_SIZE),
        main_packet(RESPONSE_CODE_TICKER, TICKER_PACKET_SIZE),
        main_packet(RESPONSE_CODE_QUOTE, QUOTE_PACKET_SIZE),
        main_packet(RESPONSE_CODE_OI, OI_PACKET_SIZE),
        main_packet(RESPONSE_CODE_PREVIOUS_CLOSE, PREVIOUS_CLOSE_PACKET_SIZE),
        main_packet(RESPONSE_CODE_MARKET_STATUS, MARKET_STATUS_PACKET_SIZE),
        main_packet(RESPONSE_CODE_FULL, FULL_QUOTE_PACKET_SIZE),
        main_packet(RESPONSE_CODE_CAS_STOCK, CAS_STOCK_PACKET_SIZE),
        main_packet(RESPONSE_CODE_CAS_INDEX_VALUE, CAS_INDEX_VALUE_PACKET_SIZE),
        swapped_cas_index_name(),
    ];

    for pkt in &main_single_packets {
        assert_eq!(
            classify_frame(DhanEndpointType::MainFeed, pkt),
            FrameClass::Data
        );
        assert_eq!(
            classify_frame(DhanEndpointType::MainFeed, pkt),
            legacy_classify_frame(DhanEndpointType::MainFeed, pkt)
        );
    }

    // Lone disconnects, stacked disconnects, corrupt tails, and truncated packets.
    let mut stacked_cases: Vec<(DhanEndpointType, Vec<u8>, FrameClass)> = vec![
        (
            DhanEndpointType::MainFeed,
            main_disconnect(805),
            FrameClass::Disconnect(DisconnectCode::from_u16(805)),
        ),
        (
            DhanEndpointType::MainFeed,
            [
                main_packet(RESPONSE_CODE_QUOTE, QUOTE_PACKET_SIZE),
                main_disconnect(804),
            ]
            .concat(),
            FrameClass::Disconnect(DisconnectCode::from_u16(804)),
        ),
        (
            DhanEndpointType::MainFeed,
            [
                main_disconnect(804),
                main_packet(RESPONSE_CODE_QUOTE, QUOTE_PACKET_SIZE),
            ]
            .concat(),
            FrameClass::Disconnect(DisconnectCode::from_u16(804)),
        ),
        (
            DhanEndpointType::MainFeed,
            [main_disconnect(804), vec![0xFF; 6]].concat(),
            FrameClass::Data,
        ),
        (
            DhanEndpointType::MainFeed,
            main_packet(RESPONSE_CODE_QUOTE, QUOTE_PACKET_SIZE - 1),
            FrameClass::Data,
        ),
        (
            DhanEndpointType::Depth20,
            depth_packet(41, 1, DEEP_DEPTH_HEADER_SIZE + 20 * DEEP_DEPTH_LEVEL_SIZE),
            FrameClass::Data,
        ),
        (
            DhanEndpointType::Depth20,
            depth_disconnect(805),
            FrameClass::Disconnect(DisconnectCode::from_u16(805)),
        ),
        (
            DhanEndpointType::Depth20,
            [
                depth_packet(41, 1, DEEP_DEPTH_HEADER_SIZE + 20 * DEEP_DEPTH_LEVEL_SIZE),
                depth_disconnect(805),
            ]
            .concat(),
            FrameClass::Disconnect(DisconnectCode::from_u16(805)),
        ),
        (
            DhanEndpointType::Depth20,
            [depth_disconnect(805), vec![0xAA; 4]].concat(),
            FrameClass::Data,
        ),
        (
            DhanEndpointType::Depth200,
            depth_packet(51, 0, DEEP_DEPTH_HEADER_SIZE),
            FrameClass::Data,
        ),
        (
            DhanEndpointType::Depth200,
            depth_packet(
                51,
                200,
                DEEP_DEPTH_HEADER_SIZE + 200 * DEEP_DEPTH_LEVEL_SIZE,
            ),
            FrameClass::Data,
        ),
        (
            DhanEndpointType::Depth200,
            [
                depth_packet(41, 5, DEEP_DEPTH_HEADER_SIZE + 5 * DEEP_DEPTH_LEVEL_SIZE),
                depth_disconnect(804),
            ]
            .concat(),
            FrameClass::Disconnect(DisconnectCode::from_u16(804)),
        ),
        (
            DhanEndpointType::Depth200,
            [
                depth_packet(41, 0, DEEP_DEPTH_HEADER_SIZE),
                depth_disconnect(805),
            ]
            .concat(),
            FrameClass::Disconnect(DisconnectCode::from_u16(805)),
        ),
        (
            DhanEndpointType::OrderUpdate,
            main_disconnect(805),
            FrameClass::Disconnect(DisconnectCode::from_u16(805)),
        ),
        (
            DhanEndpointType::OrderUpdate,
            [
                main_packet(RESPONSE_CODE_QUOTE, QUOTE_PACKET_SIZE),
                main_disconnect(805),
            ]
            .concat(),
            FrameClass::Data,
        ),
    ];

    // Add empty + 1..=20 byte edge frames across all endpoints.
    for ep in [
        DhanEndpointType::MainFeed,
        DhanEndpointType::Depth20,
        DhanEndpointType::Depth200,
        DhanEndpointType::OrderUpdate,
    ] {
        for len in 0..=20 {
            let f = vec![RESPONSE_CODE_DISCONNECT; len];
            let expected = legacy_classify_frame(ep, &f);
            stacked_cases.push((ep, f, expected));
        }
    }

    for (ep, frame, expected) in stacked_cases {
        let actual = classify_frame(ep, &frame);
        assert_eq!(
            actual,
            legacy_classify_frame(ep, &frame),
            "parity mismatch for {ep:?} len={}",
            frame.len()
        );
        assert_eq!(actual, expected, "expected mismatch for {ep:?}");
    }

    // Deterministic pseudo-random fuzzing across 2,000 frames x 4 endpoints.
    let mut seed: u64 = 0x5EED_4343_1234_ABCD;
    let mut next_u64 = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let codes = [1u8, 2, 4, 5, 6, 7, 8, 9, 10, 11, 33, 41, 50, 51, 99, 255];
    for _ in 0..2_000 {
        let len = (next_u64() % 400) as usize;
        let mut frame = vec![0u8; len];
        for b in &mut frame {
            *b = (next_u64() & 0xFF) as u8;
        }
        if !frame.is_empty() {
            frame[0] = codes[(next_u64() as usize) % codes.len()];
        }
        if frame.len() > DEEP_DEPTH_HEADER_OFFSET_FEED_CODE {
            frame[DEEP_DEPTH_HEADER_OFFSET_FEED_CODE] = codes[(next_u64() as usize) % codes.len()];
        }
        for ep in [
            DhanEndpointType::MainFeed,
            DhanEndpointType::Depth20,
            DhanEndpointType::Depth200,
            DhanEndpointType::OrderUpdate,
        ] {
            assert_eq!(
                classify_frame(ep, &frame),
                legacy_classify_frame(ep, &frame),
                "fuzz parity mismatch for {ep:?} len={len}"
            );
        }
    }
}

#[test]
fn test_wave43_ring_byte_budget_packed_u64_exact_and_no_skew() {
    assert!(
        std::mem::align_of::<RingByteBudget>() >= 64,
        "RingByteBudget must be cache-line aligned to prevent false sharing"
    );

    // 40-bit byte field handles > 4 GiB cleanly without truncation or leaking into slots.
    let big_cap: usize = 100 * 1024 * 1024 * 1024; // 100 GiB
    let five_gib: usize = 5 * 1024 * 1024 * 1024;
    let big = RingByteBudget::with_slot_cap(big_cap, 100_000);
    assert_eq!(big.try_reserve_detailed(five_gib), RingReserve::Granted);
    assert_eq!(big.try_reserve_detailed(five_gib), RingReserve::Granted);
    assert_eq!(big.slots_resident(), 2);
    assert_eq!(big.resident(), 2 * five_gib);
    big.release(five_gib);
    assert_eq!(big.slots_resident(), 1);
    assert_eq!(big.resident(), five_gib);
    // Saturating byte release must never underflow into the upper 24-bit slot count.
    big.release(usize::MAX);
    assert_eq!(big.slots_resident(), 0);
    assert_eq!(big.resident(), 0);

    // Independent saturation: releasing > resident bytes when 2 slots held leaves 1 slot, 0 bytes.
    let b = RingByteBudget::with_slot_cap(1_000, 4);
    assert_eq!(b.try_reserve_detailed(10), RingReserve::Granted);
    assert_eq!(b.try_reserve_detailed(20), RingReserve::Granted);
    b.release(999);
    assert_eq!(b.slots_resident(), 1, "slot count must decrement by 1 only");
    assert_eq!(
        b.resident(),
        0,
        "byte count saturates at 0 without borrowing from slots"
    );
    b.release(1);
    assert_eq!(b.slots_resident(), 0);
    assert_eq!(b.resident(), 0);

    // Priority: when both slot and byte caps would be exceeded, SlotsFull wins.
    let tight = RingByteBudget::with_slot_cap(10, 1);
    assert_eq!(tight.try_reserve_detailed(10), RingReserve::Granted);
    assert_eq!(tight.try_reserve_detailed(999), RingReserve::SlotsFull);
    assert_eq!(tight.slots_resident(), 1);
    assert_eq!(tight.resident(), 10);

    // Multi-threaded atomic invariant: slots and bytes never skew or breach caps.
    const CAP: usize = 256;
    const SLOTS: usize = 4;
    let shared = Arc::new(RingByteBudget::with_slot_cap(CAP, SLOTS));
    let mut threads = Vec::new();
    for tid in 0..8_usize {
        let budget = Arc::clone(&shared);
        threads.push(std::thread::spawn(move || {
            for i in 0..5_000_usize {
                let len = 16 + ((tid * 13 + i) % 96);
                if budget.try_reserve(len) {
                    assert!(budget.slots_resident() <= SLOTS);
                    assert!(budget.resident() <= CAP);
                    budget.release(len);
                }
            }
        }));
    }
    for h in threads {
        h.join().expect("budget worker");
    }
    assert_eq!(shared.slots_resident(), 0);
    assert_eq!(shared.resident(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_wave43_dt1_frame_ring_parked_wake_cancel_and_burst_safety() {
    // Exercise the exact `DrainThreadPlan::Own` shape (`spin_before_park = 0`)
    // under concurrent multi-producer bursts and frequent `select!` cancellations.
    let gate = WakeGate::new();
    assert!(!gate.is_parked());
    assert_eq!(
        gate.before_sleep(|| {}, || Err::<u8, _>(concurrent_queue::PopError::Empty)),
        BeforeSleep::Sleep
    );
    assert!(gate.is_parked());
    gate.after_wake();
    assert!(!gate.is_parked());

    const PRODUCERS: u64 = 4;
    const PER_PRODUCER: u64 = 4_000;
    let (tx, mut rx) = frame_ring::<u64>(64);
    assert_eq!(rx.spin_before_park(), Duration::ZERO);

    let mut handles = Vec::new();
    for p in 0..PRODUCERS {
        let tx = tx.clone();
        handles.push(std::thread::spawn(move || {
            let mut sent = 0_u64;
            while sent < PER_PRODUCER {
                match tx.try_send(p * PER_PRODUCER + sent) {
                    Ok(()) => {
                        sent += 1;
                        if sent.is_multiple_of(37) {
                            std::thread::yield_now();
                        }
                    }
                    Err(FrameRingTrySendError::Full(_)) => std::thread::yield_now(),
                    Err(FrameRingTrySendError::Closed(_)) => panic!("receiver alive"),
                }
            }
        }));
    }
    drop(tx);

    let mut tick = tokio::time::interval(Duration::from_micros(200));
    let mut sum = 0_u64;
    let mut count = 0_u64;
    let res = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            tokio::select! {
                biased;
                item = rx.recv() => match item {
                    Some(v) => {
                        sum = sum.wrapping_add(v);
                        count += 1;
                    }
                    None => break,
                },
                _ = tick.tick() => {
                    // Frequent timer fires cancel a parked `recv()` future,
                    // exercising `ParkGuard::drop -> after_wake()` in real select!.
                }
            }
        }
    })
    .await;
    for h in handles {
        h.join().expect("producer thread");
    }
    assert!(res.is_ok(), "DT1 parked-consumer ring must never hang");
    let total = PRODUCERS * PER_PRODUCER;
    assert_eq!(count, total);
    assert_eq!(sum, total * (total - 1) / 2);
}
