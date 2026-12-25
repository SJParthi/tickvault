//! Any bytes at all through the live frame walk (audit 2026-12-24, item 45).
//!
//! `tick_quotes_route_tests` holds the live walk to the replay walk, but both
//! share the packet-length table and the skip rule, and its frames start with a
//! good quote. The walk below is written from Dhan's packet table alone (its
//! own sizes, its own skip rule, slices instead of offsets, nothing from the
//! drain or the parser), and its frames may start with, or be, pure noise.

use super::*;
use proptest::prelude::*;
use tickvault_common::feed::Feed;

/// 2026-10-28 10:01 IST, UTC nanos.
const RECEIPT_NANOS: i64 = 1_793_161_860 * 1_000_000_000;

/// The size of the packet `b` starts with, from Dhan's response codes.
fn hand_size(b: &[u8]) -> Option<usize> {
    match b {
        // The closing-auction index name is the one packet whose length comes
        // before its code.
        [33, 0, 11, ..] => Some(33),
        [1 | 2 | 6, ..] => Some(16),
        [4, ..] => Some(50),
        [5 | 10, ..] => Some(12),
        [7, ..] => Some(8),
        [8, ..] => Some(162),
        [9, ..] => Some(128),
        [50, ..] => Some(10),
        _ => None,
    }
}

/// Whether `b` starts with a whole known packet whose own length stamp is
/// right: the only place a walk may resume after an unknown packet.
fn hand_clean_start(b: &[u8]) -> bool {
    let (Some(size), [first, low, high, ..]) = (hand_size(b), b) else {
        return false;
    };
    let stamp_is_right = *first == 33 || usize::from(*high) * 256 + usize::from(*low) == size;
    stamp_is_right && b.len() >= size
}

/// `(whole packets, unknown packets stepped over, bytes given up)`.
fn hand_walk(frame: &[u8]) -> (u64, u64, u64) {
    let (mut rest, mut packets, mut skipped) = (frame, 0, 0);
    while !rest.is_empty() {
        let after = if let Some(size) = hand_size(rest) {
            let after = rest.split_at_checked(size).map(|(_, after)| after);
            packets += u64::from(after.is_some());
            after
        } else {
            let after = match rest {
                [_, low, high, _, _, _, _, _, ..] if *high > 0 || *low >= 8 => rest
                    .split_at_checked(usize::from(*high) * 256 + usize::from(*low))
                    .map(|(_, after)| after)
                    .filter(|after| after.is_empty() || hand_clean_start(after)),
                _ => None,
            };
            skipped += u64::from(after.is_some());
            after
        };
        let Some(after) = after else {
            return (packets, skipped, rest.len() as u64);
        };
        rest = after;
    }
    (packets, skipped, 0)
}

/// The same three numbers from the real frame drain.
fn drained(bytes: &[u8]) -> (u64, u64, u64) {
    let out = drain_main_feed_frame(
        &mut LiveIngest::new(TickWriter::for_test(Feed::Dhan), 8),
        &CapturedFrame {
            seq: 1 << 40,
            endpoint: DhanEndpointType::MainFeed,
            connection_index: 0,
            received_at: std::time::Instant::now(),
            received_at_nanos: RECEIPT_NANOS,
            wal_backed: true,
            bytes: bytes::Bytes::copy_from_slice(bytes),
        },
        RECEIPT_NANOS,
        1_000,
        counters(),
    );
    (out.packets, out.unknown_skipped, out.abandoned_bytes)
}

/// Frames counted by hand, so neither walk is only checked against the other.
#[test]
fn test_hand_walk_and_the_drain_agree_with_counts_made_by_hand() {
    let mut quote = vec![0_u8; 50];
    quote[..2].copy_from_slice(&[4, 50]);
    let unknown = |len: u8, stamp: u8| {
        let mut p = vec![0_u8; usize::from(len)];
        p[..2].copy_from_slice(&[200, stamp]);
        p
    };
    let mut wrong_stamp = quote.clone();
    wrong_stamp[1] = 49;
    let mut name = vec![0_u8; 33];
    name[..3].copy_from_slice(&[33, 0, 11]);
    for (what, frame, by_hand) in [
        ("empty", vec![], (0, 0, 0)),
        ("two quotes", [&quote[..], &quote].concat(), (2, 0, 0)),
        ("cut quote", [&quote[..], &quote[..49]].concat(), (1, 0, 49)),
        (
            "unknown stepped over",
            [&quote[..], &unknown(20, 20), &quote].concat(),
            (2, 1, 0),
        ),
        (
            "unknown at the end",
            [&quote[..], &unknown(20, 20)].concat(),
            (1, 1, 0),
        ),
        (
            "unknown with a wrong stamp",
            [&quote[..], &unknown(20, 19), &quote].concat(),
            (1, 0, 70),
        ),
        (
            "unknown before a quote with a wrong stamp",
            [&quote[..], &unknown(20, 20), &wrong_stamp].concat(),
            (1, 0, 70),
        ),
        (
            "a wrong stamp on a known packet is still read",
            [&wrong_stamp[..], &quote].concat(),
            (2, 0, 0),
        ),
        (
            "unknown before the index name packet",
            [&unknown(9, 9)[..], &name, &quote].concat(),
            (2, 1, 0),
        ),
    ] {
        assert_eq!(hand_walk(&frame), by_hand, "hand walk: {what}");
        assert_eq!(drained(&frame), by_hand, "the drain: {what}");
    }
}

/// One piece of a frame with a random payload: mostly known codes at their
/// real size (stamp right or random), some unknown codes, some plain noise.
fn random_piece() -> impl Strategy<Value = Vec<u8>> {
    let known = proptest::sample::select(vec![
        (1_u8, 16_usize),
        (2, 16),
        (4, 50),
        (5, 12),
        (6, 16),
        (7, 8),
        (8, 162),
        (9, 128),
        (10, 12),
        (50, 10),
    ]);
    let noise = |len: std::ops::Range<usize>| proptest::collection::vec(any::<u8>(), len);
    prop_oneof![
        8 => (known, noise(162..163), any::<bool>()).prop_map(|((code, size), body, stamped)| {
            let mut p = body[..size].to_vec();
            p[0] = code;
            if stamped {
                p[1..3].copy_from_slice(&(size as u16).to_le_bytes());
            }
            p
        }),
        1 => noise(33..34).prop_map(|mut p| {
            p[..3].copy_from_slice(&[33, 0, 11]);
            p
        }),
        2 => noise(8..60).prop_map(|mut p| {
            let len = p.len() as u16;
            p[1..3].copy_from_slice(&len.to_le_bytes());
            p
        }),
        1 => noise(0..40),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    /// Any bytes at all: the drain takes the packets, steps over the unknown
    /// ones and gives up the bytes the separately written walk does. One frame
    /// in four is pure noise.
    #[test]
    fn proptest_the_drain_agrees_with_a_separately_written_walk_on_any_bytes(
        bytes in prop_oneof![
            3 => proptest::collection::vec(random_piece(), 0..24).prop_map(|p| p.concat()),
            1 => proptest::collection::vec(any::<u8>(), 0..600),
        ],
    ) {
        prop_assert_eq!(drained(&bytes), hand_walk(&bytes));
    }
}
