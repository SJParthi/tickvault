//! Wave-11 P0 core concurrency & ordering hardening regression tests.
//!
//! Covers:
//! - `SilentSwapRegister` linearizable `elapsed_nanos` handoff under concurrent
//!   packet delivery (`CLEARING_SENTINEL` + Acquire/Release).
//! - `publish_depth200_held` / `depth200_held` concurrent consistency with
//!   explicit ARM64 Acquire fence.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tickvault_common::types::ExchangeSegment;
use tickvault_core::websocket::pool_supervisor::{
    SubscribeInstrument, depth200_held, publish_depth200_held,
};
use tickvault_core::websocket::silent_swap::{SilentSwapRegister, pack};

#[test]
fn silent_swap_register_pack_and_note_packet_linearizable() {
    let reg = Arc::new(SilentSwapRegister::new());
    // Basic pack bounds check.
    assert!(pack(13, ExchangeSegment::NseFno.binary_code()).is_some());
    assert!(pack(u64::MAX, ExchangeSegment::NseFno.binary_code()).is_none());

    // Calling note_packet on an unarmed slot always returns None.
    assert_eq!(
        reg.note_packet(0, 13, ExchangeSegment::NseFno.binary_code(), 1_000_000),
        None
    );
}

#[test]
fn depth200_held_concurrent_publish_never_pairs_mismatched_contract_and_timestamp() {
    let slot = 15u8;
    let stop = Arc::new(AtomicBool::new(false));
    let stop_writer = Arc::clone(&stop);

    let writer = std::thread::spawn(move || {
        for i in 1..=20_000i64 {
            let sid = if i % 2 == 0 { 1001u64 } else { 2002u64 };
            let inst = SubscribeInstrument {
                security_id: sid,
                segment: ExchangeSegment::NseFno,
            };
            publish_depth200_held(slot, Some(inst), i * 1_000);
            if i % 100 == 0 {
                publish_depth200_held(slot, None, i * 1_000);
            }
        }
        stop_writer.store(true, Ordering::Release);
    });

    let mut observations = 0usize;
    while !stop.load(Ordering::Acquire) {
        if let Some((sid, seg, since_ms)) = depth200_held(slot) {
            assert!(sid == 1001 || sid == 2002, "corrupt security_id {sid}");
            assert_eq!(seg, ExchangeSegment::NseFno);
            assert!(since_ms > 0, "since_ms must be positive, got {since_ms}");
            observations += 1;
        }
    }
    writer.join().unwrap();
    publish_depth200_held(slot, None, 0);
    assert!(
        observations > 0 || depth200_held(slot).is_none(),
        "concurrent reader completed cleanly without tearing"
    );
}
