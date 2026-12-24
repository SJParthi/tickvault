//! DHAT zero-allocation proof for the option chain's tap, the one step it adds
//! to the frame drain (`option_chain::tap::ChainTap::offer`).
//!
//! Three arms: off (a load), on with a reader, and on with the ring full.
//! Budget 0 bytes and 0 blocks: the ring is allocated when it is armed.
//!
//! Run: `cargo test -p tickvault-app --test dhat_option_chain_tap`

#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

use tickvault_app::option_chain::tap::{ChainTap, TAP};
use tickvault_common::tick_types::ParsedTick;

mod dhat_support;

const CALLS: u32 = 10_000;

#[test]
fn dhat_option_chain_tap_offer_zero_alloc() {
    let mut full = vec![0u8; 162];
    full[0] = 8;
    full[74..78].copy_from_slice(&99.5f32.to_le_bytes());
    let tick = ParsedTick {
        security_id: 1,
        exchange_segment_code: 2,
        last_traded_price: 100.0,
        ..ParsedTick::default()
    };
    let read = ChainTap::new();
    let mut rx = read.arm(16).expect("armed");
    let full_ring = ChainTap::new();
    let _kept = full_ring.arm(1).expect("armed");
    let mut taken = 0u32;
    let _profiler = dhat::Profiler::builder().testing().build();
    let (bytes, blocks) = dhat_support::measure_with_phantom_retry(
        0,
        0,
        || {},
        || {
            taken = 0;
            for at in 0..CALLS {
                TAP.offer(&full, &tick, i64::from(at));
                read.offer(&full, &tick, i64::from(at));
                taken += u32::from(rx.try_recv().is_some());
                full_ring.offer(&full, &tick, i64::from(at));
            }
        },
    );
    assert_eq!((bytes, blocks), (0, 0), "over {CALLS} packets");
    assert_eq!(taken, CALLS, "the reading arm really ran");
    assert!(full_ring.missed() >= CALLS - 1, "the full arm really ran");
}
