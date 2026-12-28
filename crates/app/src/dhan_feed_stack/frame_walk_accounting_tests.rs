#![cfg(test)]
//! Accounting for the two arms where the frame walk gives up part-way.

use super::*;

/// An in-session exchange second on the SAME IST DAY as the receipt clock.
///
/// ⚠ Was a frozen `const any_ltt() = 1_755_141_600` until 2026-09-10, under a
/// comment reading *"the session window does not matter here: an
/// out-of-session tick still WRITES A ROW and still counts as folded, so
/// these assertions hold whatever the clock says."* That was true of the
/// session WINDOW and is now false of the DAY: these fixtures build their
/// frames with `received_at: Instant::now()`, so a frozen 2025 stamp is a
/// year stale against a live receipt, and the day gate added on 2026-09-10
/// refuses it — correctly. `folded` went to 0 and four frame-walk tests
/// failed.
///
/// Deriving it from the same clock the receipt uses is the honest repair,
/// not a relaxation: these tests are about FRAME-WALK ACCOUNTING — how many
/// packets a walk folds and how many bytes it abandons — and a fixture that
/// silently depended on the absence of a day gate was testing the walk
/// through a hole. The day gate itself is pinned by its own tests in
/// `multi_tf_aggregator`.
///
/// Returns the receipt instant itself, not a fixed hour: exchange and
/// receipt then agree exactly, so the fold clock takes neither side's
/// disagreement and the frame is same-day by construction, whatever time
/// the suite happens to run at.
fn any_ltt() -> u32 {
    let ist_now = chrono::Utc::now().timestamp().saturating_add(i64::from(
        tickvault_common::constants::IST_UTC_OFFSET_SECONDS,
    ));
    u32::try_from(ist_now.max(0)).unwrap_or(0)
}

/// The RECEIPT clock for those same fixtures, as UTC nanoseconds.
///
/// `drain_main_feed_frame` takes `received_at_nanos` in UTC and the fold
/// adds the IST offset back, so this is `any_ltt()` less that offset:
/// receipt and exchange then land on the same IST day by construction.
/// A frozen literal here was the other half of the same 2026-09-10
/// failure -- these call sites passed `1_000_000`, i.e. one millisecond
/// after the epoch, so a live exchange stamp read as FUTURE-dated by
/// fifty-six years and the day gate refused it.
fn any_recv_nanos() -> i64 {
    (i64::from(any_ltt()) - i64::from(tickvault_common::constants::IST_UTC_OFFSET_SECONDS))
        .saturating_mul(1_000_000_000)
}

// Wire codes for the three spot segments, for building test packets only.
// Production filters on the ENUM VARIANTS, not on numbers -- so these are
// asserted against `binary_code()` below rather than trusted.
const SPOT_IDX: u8 = 0;
const SPOT_NSE_EQ: u8 = 1;
const SPOT_BSE_EQ: u8 = 4;

fn ticker_packet(security_id: u32, ltp: f32, ltt: u32) -> [u8; 16] {
    let mut p = [0u8; 16];
    p[0] = 2; // response code: ticker
    p[1] = 16; // message length
    p[3] = 0; // exchange segment: IDX_I
    p[4..8].copy_from_slice(&security_id.to_le_bytes());
    p[8..12].copy_from_slice(&ltp.to_le_bytes());
    p[12..16].copy_from_slice(&ltt.to_le_bytes());
    p
}

/// The same packet with the segment byte under the caller's control, so a
/// test can prove which segments reach the spot-price store.
fn ticker_packet_in(security_id: u32, segment: u8, ltp: f32) -> [u8; 16] {
    let mut p = ticker_packet(security_id, ltp, any_ltt());
    p[3] = segment;
    p
}

/// The spot store refuses ticks stamped before its trading-day floor, and
/// `any_ltt()` is a fixed past instant — so every test that expects a price
/// to LAND first pins the floor to that instant's IST day. A test that
/// forgets this fails closed (the store refuses), never open.
fn floor_store_to_any_ltt(ingest: &LiveIngest) {
    ingest
        .spot_prices()
        .reset_for_trading_day(crate::spot_price_store::ist_day_of(any_ltt()));
}

fn drain_one(ingest: &mut LiveIngest, bytes: Vec<u8>) {
    let _out = drain_main_feed_frame(
        ingest,
        &CapturedFrame {
            seq: 1,
            endpoint: DhanEndpointType::MainFeed,
            connection_index: 0,
            received_at: std::time::Instant::now(),
            received_at_nanos: tickvault_storage::ws_frame_spill::receipt_nanos_from(
                std::time::Instant::now(),
            ),
            wal_backed: true,
            bytes: bytes.into(),
        },
        any_recv_nanos(),
        1_000,
        counters(),
    );
}

/// The end-to-end property the 2026-09-08 fix rests on: a decoded spot tick
/// puts its price in the store WITHOUT a database anywhere in the path.
///
/// This is the assertion that would have caught the outage. On that day the
/// contract selector asked QuestDB for these prices and got nothing for
/// thirty minutes after the open, while the drain held every one of them.
#[test]
fn record_spot_price_lands_a_decoded_tick_where_the_attach_tasks_read_it() {
    let mut ingest = LiveIngest::new(TickWriter::for_test(Feed::Dhan), 8);
    floor_store_to_any_ltt(&ingest);
    drain_one(&mut ingest, ticker_packet_in(13, 0, 24_500.1).to_vec());
    assert_eq!(
        ingest
            .spot_prices()
            .latest_paise(13, tickvault_common::types::ExchangeSegment::IdxI),
        Some(2_450_010),
        "the price the drain just decoded must be readable with no query"
    );
}

/// Only SPOT segments may price an underlying.
///
/// A derivative's own price is its PREMIUM, not the underlying's level, so
/// admitting one would centre that stock's entire option ladder on the
/// wrong number — a silent, plausible-looking corruption of ~50 strikes.
#[test]
fn a_derivative_tick_never_prices_an_underlying() {
    let mut ingest = LiveIngest::new(TickWriter::for_test(Feed::Dhan), 8);
    let mut bytes = Vec::new();
    // NSE_FNO (2) and BSE_FNO (8): contracts, not levels.
    bytes.extend_from_slice(&ticker_packet_in(77, 2, 412.25));
    bytes.extend_from_slice(&ticker_packet_in(78, 8, 88.10));
    drain_one(&mut ingest, bytes);
    assert!(
        ingest.spot_prices().is_empty(),
        "an option premium is not a spot level and must never reach the store"
    );
}

/// All three spot segments are admitted — the filter must not be so narrow
/// it silently drops BSE equities or the indices.
#[test]
fn spot_prices_holds_all_three_spot_segments() {
    let mut ingest = LiveIngest::new(TickWriter::for_test(Feed::Dhan), 8);
    floor_store_to_any_ltt(&ingest);
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&ticker_packet_in(13, SPOT_IDX, 24_500.0));
    bytes.extend_from_slice(&ticker_packet_in(2885, SPOT_NSE_EQ, 1_234.55));
    bytes.extend_from_slice(&ticker_packet_in(500_325, SPOT_BSE_EQ, 1_240.00));
    drain_one(&mut ingest, bytes);
    assert_eq!(
        ingest.spot_prices().tracked(),
        3,
        "indices, NSE equities and BSE equities are all spot levels"
    );
}

/// The test packets must carry the codes the enum actually assigns.
///
/// Every other test in this group builds its packets from these three
/// constants, so if the enum's numbering ever moved they would all keep
/// passing while testing the wrong segments entirely.
#[test]
fn the_test_packet_segment_codes_are_the_enums_own() {
    use tickvault_common::types::ExchangeSegment;
    assert_eq!(SPOT_IDX, ExchangeSegment::IdxI.binary_code());
    assert_eq!(SPOT_NSE_EQ, ExchangeSegment::NseEquity.binary_code());
    assert_eq!(SPOT_BSE_EQ, ExchangeSegment::BseEquity.binary_code());
}

/// The filter must name the three spot variants and NOTHING else.
///
/// A behavioural test can only prove the segments it thinks to try. This
/// pins the arm itself, so adding `NseFno` to the pattern — which would
/// centre every stock's ladder on an option premium, silently and
/// plausibly — fails the build rather than waiting to be noticed in a
/// strike that looks slightly wrong.
#[test]
fn only_the_three_spot_variants_may_price_an_underlying() {
    let src = include_str!("../dhan_feed_stack.rs");
    // Scans EVERY segment-binding arm rather than the first one.
    //
    // The previous version found the FIRST `segment @ (` and read forward
    // to the from_byte conversion. That was single-arm reasoning, and on
    // 2026-09-09 a second arm arrived (the previous-close recorder, which
    // admits IDX_I and NSE_EQ). The scan then began at that arm and ran
    // forward to the SPOT filter's conversion thousands of lines later,
    // slicing everything in between — the exact silent widening the old
    // comment warned about, one anchor further out. Anchoring harder would
    // have bought a third repeat; grading every arm cannot widen at all.
    const OPEN: &str = "segment @ (";
    const CLOSE: &str = "ExchangeSegment::from_byte(tick.exchange_segment_code)";
    let arms: Vec<&str> = src
        .split(OPEN)
        .skip(1)
        .filter_map(|tail| tail.find(CLOSE).map(|end| &tail[..end]))
        .collect();
    // Anti-vacuity: a scan that matched nothing passes every loop below.
    assert!(
        arms.len() >= 2,
        "expected at least 2 segment-binding arms, found {}",
        arms.len()
    );
    // The rule that binds EVERY arm: a contract's price is a premium, not
    // the underlying's level, so admitting one would centre that stock's
    // whole option ladder — or its gain percentage — on the wrong number.
    for arm in &arms {
        for contract in ["ExchangeSegment::NseFno", "ExchangeSegment::BseFno"] {
            assert!(
                !arm.contains(contract),
                "{contract} is a CONTRACT segment and must not be admitted \
                 by any underlying filter; arm was: {arm}"
            );
        }
    }
    // The spot-price filter admits all three spot variants.
    assert!(
        arms.iter().any(|arm| {
            arm.contains("ExchangeSegment::IdxI")
                && arm.contains("ExchangeSegment::NseEquity")
                && arm.contains("ExchangeSegment::BseEquity")
        }),
        "no arm admits all three spot variants — the spot-price filter is \
         missing or narrowed"
    );
    // The previous-close recorder admits the two UNDERLYING segments the
    // two option families need, and deliberately not BSE equity: no BSE
    // stock underlies an NSE option chain, and the store is capped.
    assert!(
        arms.iter().any(|arm| {
            arm.contains("ExchangeSegment::IdxI")
                && arm.contains("ExchangeSegment::NseEquity")
                && !arm.contains("ExchangeSegment::BseEquity")
        }),
        "no arm admits exactly the two underlying segments — without the \
         index one, every index row's gain percentage is refused and the \
         index half of `top_volume_rank` is empty"
    );
}

/// A frame that stacks many packets and hits an unknown response code
/// part-way must report HOW MUCH it threw away, not just that it gave up.
///
/// The give-up itself is correct and is not what this tests: resynchronising
/// on a guess would fabricate ticks out of misaligned bytes, which is worse
/// than losing them. What was wrong was the accounting — both give-up arms
/// bumped the frame counter by ONE, so a frame that dropped 1,500 packets
/// and a frame that dropped one reported the same number. An operator
/// reading `unparseable = 1` would reasonably conclude a single bad packet.
/// 2026-10-02: a main-feed frame the WAL REFUSED still folds every tick,
/// and marks BOTH its writers (tick + inline depth) unbacked, so a busy
/// rescue spills its rows inline instead of dropping them on the false
/// assumption a replay will restore them. A backed frame marks nothing.
#[test]
fn mark_frame_unbacked_is_driven_by_an_unbacked_main_feed_frame() {
    let good = ticker_packet(13, 100.5, any_ltt());
    let frame = |wal_backed: bool| CapturedFrame {
        seq: 1 << 20,
        endpoint: DhanEndpointType::MainFeed,
        connection_index: 0,
        received_at: std::time::Instant::now(),
        received_at_nanos: tickvault_storage::ws_frame_spill::receipt_nanos_from(
            std::time::Instant::now(),
        ),
        wal_backed,
        bytes: bytes::Bytes::copy_from_slice(&good),
    };

    let mut backed = LiveIngest::new(TickWriter::for_test(Feed::Dhan), 8)
        .with_inline_depth(DepthIngest::for_test());
    let out = drain_main_feed_frame(
        &mut backed,
        &frame(true),
        any_recv_nanos(),
        1_000,
        counters(),
    );
    assert_eq!(out.folded, 1);
    assert!(
        !backed.writer.pending_unbacked(),
        "backed behaviour unchanged"
    );
    assert!(
        !backed
            .inline_depth
            .as_ref()
            .is_some_and(|d| d.writer.pending_unbacked()),
        "backed behaviour unchanged for inline depth"
    );

    let mut unbacked = LiveIngest::new(TickWriter::for_test(Feed::Dhan), 8)
        .with_inline_depth(DepthIngest::for_test());
    let out = drain_main_feed_frame(
        &mut unbacked,
        &frame(false),
        any_recv_nanos(),
        1_000,
        counters(),
    );
    assert_eq!(out.folded, 1, "an unbacked frame still folds its tick");
    assert!(
        unbacked.writer.pending_unbacked(),
        "the tick rows must be marked unbacked"
    );
    assert!(
        unbacked
            .inline_depth
            .as_ref()
            .is_some_and(|d| d.writer.pending_unbacked()),
        "the inline-depth rows must be marked unbacked"
    );
}

/// Scope lock 2026-10-02: a backup contract arrives on two sockets. The
/// drain folds the first copy and drops the second, so one packet is one
/// stored row and one fold step, whichever socket wins.
#[test]
fn test_drain_main_feed_frame_folds_one_copy_of_a_backup_packet_from_two_sockets() {
    const SID: u32 = 987_654;
    let fno = ExchangeSegment::NseFno.binary_code();
    let mut packet = ticker_packet(SID, 101.25, any_ltt());
    packet[3] = fno;
    let frame = |connection_index: u8| CapturedFrame {
        seq: 1 << 21,
        endpoint: DhanEndpointType::MainFeed,
        connection_index,
        received_at: std::time::Instant::now(),
        received_at_nanos: tickvault_storage::ws_frame_spill::receipt_nanos_from(
            std::time::Instant::now(),
        ),
        wal_backed: true,
        bytes: bytes::Bytes::copy_from_slice(&packet),
    };
    let mut ingest = LiveIngest::new(TickWriter::for_test(Feed::Dhan), 8);
    // The published set is process-global. Held for the WHOLE test: the
    // frames drained below would otherwise adopt another test's
    // publication mid-assertion (a flake seen 2026-10-02).
    let _guard = crate::main_feed_backup::TEST_PUBLISH_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (first, second) = {
        crate::main_feed_backup::publish_backup_set(
            &[SubscribeInstrument {
                security_id: u64::from(SID),
                segment: ExchangeSegment::NseFno,
            }],
            any_recv_nanos(),
        );
        // Install the published set before the first frame. Adoption uses a
        // `try_lock` and is retried on the next frame, so another test's
        // drain holding the hand-off for an instant could delay it past the
        // first copy, which then left no fingerprint for the second to
        // match (ARM nightly, 2026-12-23). Production has one drain, and
        // both copies of a packet arriving in that instant are folded twice
        // at most once per publication.
        for _ in 0..10_000 {
            if ingest.backup.len() == 1 {
                break;
            }
            ingest.backup.on_frame(0, 999);
            std::thread::yield_now();
        }
        assert_eq!(ingest.backup.len(), 1, "the set was installed");
        let first =
            drain_main_feed_frame(&mut ingest, &frame(0), any_recv_nanos(), 1_000, counters());
        let second =
            drain_main_feed_frame(&mut ingest, &frame(4), any_recv_nanos(), 1_001, counters());
        crate::main_feed_backup::publish_backup_set(&[], any_recv_nanos());
        (first, second)
    };
    assert_eq!(first.folded, 1, "the first copy folds");
    assert_eq!(first.backup_dropped, 0);
    assert_eq!(second.folded, 0, "the second copy never reaches the fold");
    assert_eq!(second.backup_dropped, 1);
    // A contract outside the set is untouched: both copies fold.
    let mut other = ticker_packet(SID + 1, 101.25, any_ltt());
    other[3] = fno;
    let plain = |connection_index: u8| CapturedFrame {
        bytes: bytes::Bytes::copy_from_slice(&other),
        ..frame(connection_index)
    };
    let a = drain_main_feed_frame(&mut ingest, &plain(0), any_recv_nanos(), 1_002, counters());
    let b = drain_main_feed_frame(&mut ingest, &plain(4), any_recv_nanos(), 1_003, counters());
    assert_eq!((a.folded, b.folded), (1, 1));
    assert_eq!((a.backup_dropped, b.backup_dropped), (0, 0));
}

/// Attack-pass finding 1: a WAL replay of both copies of a backed-up
/// packet folds ONE, exactly as the live drain did, once the persisted
/// set is installed; with no set it folds both, as before.
#[test]
fn test_regression_refold_wal_frames_folds_one_copy_of_a_backup_packet() {
    const SID: u32 = 987_655;
    let fno = ExchangeSegment::NseFno.binary_code();
    let mut packet = ticker_packet(SID, 101.25, any_ltt());
    packet[3] = fno;
    let recv = any_recv_nanos();
    let frames = [
        (
            1u64 << 21,
            recv,
            WalEndpoint::MainFeed,
            bytes::Bytes::copy_from_slice(&packet),
        ),
        (
            2u64 << 21,
            recv,
            WalEndpoint::MainFeed,
            bytes::Bytes::copy_from_slice(&packet),
        ),
    ];
    let set = crate::main_feed_backup::PersistedBackupSet {
        published_at_nanos: recv - 1_000_000_000,
        process_started_at_nanos: 0,
        contracts: vec![(u64::from(SID), fno)],
    };
    let history = |set: &crate::main_feed_backup::PersistedBackupSet| {
        crate::main_feed_backup::PersistedBackupHistory {
            publications: vec![set.clone()],
            trimmed_through_day: None,
        }
    };
    let mut ingest = LiveIngest::new(TickWriter::for_test(Feed::Dhan), 8);
    ingest.install_replay_backup(Some(&history(&set)));
    let out = refold_wal_frames(&mut ingest, &frames, &[], None);
    assert_eq!(out.refolded, 1, "one copy folds");
    assert_eq!(
        out.backup_dropped, 1,
        "the second copy is skipped and counted"
    );
    assert_eq!(out.lost, 0);
    ingest.finish_wal_replay(false);
    assert!(ingest.replay_backup.is_none(), "dropped at the hand-over");

    let mut plain = LiveIngest::new(TickWriter::for_test(Feed::Dhan), 8);
    plain.install_replay_backup(None);
    let out = refold_wal_frames(&mut plain, &frames, &[], None);
    assert_eq!(
        (out.refolded, out.backup_dropped),
        (2, 0),
        "no set: as before"
    );

    // A set published AFTER these frames were received never touches them.
    let late = crate::main_feed_backup::PersistedBackupSet {
        published_at_nanos: recv + 1,
        process_started_at_nanos: 0,
        ..set
    };
    let mut later = LiveIngest::new(TickWriter::for_test(Feed::Dhan), 8);
    later.install_replay_backup(Some(&history(&late)));
    let out = refold_wal_frames(&mut later, &frames, &[], None);
    assert_eq!((out.refolded, out.backup_dropped), (2, 0));
}

/// Attack-pass finding 2: the set is persisted and published BEFORE the
/// subscribe goes out; a truncation republishes the held subset and a
/// refusal publishes an empty set.
#[test]
fn test_regression_subscribe_main_feed_backup_publishes_before_the_extend() {
    let inst = |s: u64| SubscribeInstrument {
        security_id: s,
        segment: ExchangeSegment::NseFno,
    };
    let fno = ExchangeSegment::NseFno.binary_code();
    let ranked = [inst(501), inst(502), inst(503)];
    let pool: std::collections::HashSet<(u64, u8)> =
        ranked.iter().map(|i| (i.security_id, fno)).collect();
    let dir = std::env::temp_dir().join(format!(
        "tv-backup-subscribe-{}-{}",
        std::process::id(),
        crate::main_feed_backup::packet_fingerprint(b"subscribe")
    ));
    let path = dir.join("set.json");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let _guard = crate::main_feed_backup::TEST_PUBLISH_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // Answered with a truncation: 503 never went out.
    let (seen_at_send, held, final_keys) = runtime.block_on(async {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<LiveSubscriptionCommand>(4);
        let responder = tokio::spawn(async move {
            let Some(LiveSubscriptionCommand::Extend { more, ack, .. }) = rx.recv().await else {
                return Vec::new();
            };
            let seen = crate::main_feed_backup::published_keys();
            if let Some(ack) = ack {
                let _ = ack.send(ExtendOutcome::Truncated {
                    not_held: vec![more[2]],
                });
            }
            seen
        });
        let spot = (tx, 100usize);
        let held =
            subscribe_main_feed_backup(10, &ranked, &pool, Some(&spot), false, &[], &path).await;
        let seen = responder.await.expect("responder");
        (seen, held, crate::main_feed_backup::published_keys())
    });
    assert_eq!(
        seen_at_send,
        vec![(501, fno), (502, fno), (503, fno)],
        "the set is published before the socket receives the subscribe"
    );
    assert_eq!(held, 2);
    assert_eq!(final_keys, vec![(501, fno), (502, fno)], "the held subset");
    let saved = crate::main_feed_backup::read_backup_history(&path)
        .expect("readable")
        .expect("saved");
    let latest = saved.latest().expect("a publication");
    assert_eq!(latest.contracts, vec![(501, fno), (502, fno)]);
    assert!(latest.published_at_nanos > 0);
    assert_eq!(
        saved.publications.len(),
        1,
        "the narrowing shares the attach's instant and replaces it"
    );
    let first_instant = latest.published_at_nanos;

    // Answered with a refusal: nothing is deduplicated.
    let (held, final_keys) = runtime.block_on(async {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<LiveSubscriptionCommand>(4);
        let responder = tokio::spawn(async move {
            if let Some(LiveSubscriptionCommand::Extend { ack: Some(ack), .. }) = rx.recv().await {
                let _ = ack.send(ExtendOutcome::Refused);
            }
        });
        let spot = (tx, 100usize);
        let held =
            subscribe_main_feed_backup(10, &ranked, &pool, Some(&spot), false, &[], &path).await;
        responder.await.expect("responder");
        (held, crate::main_feed_backup::published_keys())
    });
    assert_eq!(held, 0);
    assert!(final_keys.is_empty(), "a refusal publishes an empty set");
    let saved = crate::main_feed_backup::read_backup_history(&path)
        .expect("readable")
        .expect("saved");
    assert!(saved.latest().expect("a publication").contracts.is_empty());
    // The first attach's publication is kept for the replay of its frames
    // (review 2026-10-02, F1), unless both attaches read one clock value.
    assert!(
        saved
            .publications
            .iter()
            .any(|p| p.published_at_nanos == first_instant)
    );
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_dir(&dir);
}
/// The backup's room is the spot socket's own room: before the contract
/// overflow is handed to it, the room it was dialled with; after, the
/// matching live top-up entry, already reduced by the overflow.
#[test]
fn test_backup_socket_room_reads_the_spot_socket_room() {
    let (spot_tx, _spot_rx) = tokio::sync::mpsc::channel::<LiveSubscriptionCommand>(1);
    let (other_tx, _other_rx) = tokio::sync::mpsc::channel::<LiveSubscriptionCommand>(1);
    let spot = (spot_tx.clone(), 4_132usize);
    assert_eq!(backup_socket_room(None, false, &[]), None);
    assert_eq!(backup_socket_room(Some(&spot), false, &[]), Some(4_132));
    let live = [(other_tx.clone(), 10usize), (spot_tx, 2_662usize)];
    assert_eq!(backup_socket_room(Some(&spot), true, &live), Some(2_662));
    // Used but not found among the live sockets: no room, never a guess.
    assert_eq!(
        backup_socket_room(Some(&spot), true, &[(other_tx, 10usize)]),
        Some(0)
    );
}

#[test]
fn an_unknown_packet_code_reports_the_bytes_it_abandoned() {
    let good = ticker_packet(13, 100.5, any_ltt());
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&good);
    bytes.extend_from_slice(&good);
    // An unrecognised response code, followed by what would have been two
    // more perfectly good ticker packets.
    bytes.push(0xFE);
    bytes.extend_from_slice(&[0u8; 15]);
    bytes.extend_from_slice(&good);
    bytes.extend_from_slice(&good);

    let mut ingest = LiveIngest::new(TickWriter::for_test(Feed::Dhan), 8);
    let out = drain_main_feed_frame(
        &mut ingest,
        &CapturedFrame {
            seq: 1,
            endpoint: DhanEndpointType::MainFeed,
            connection_index: 0,
            received_at: std::time::Instant::now(),
            received_at_nanos: tickvault_storage::ws_frame_spill::receipt_nanos_from(
                std::time::Instant::now(),
            ),
            wal_backed: true,
            bytes: bytes.into(),
        },
        any_recv_nanos(),
        1_000,
        counters(),
    );

    assert_eq!(out.folded, 2, "the two packets before the bad code fold");
    assert_eq!(out.unparseable, 1, "one give-up, as before");
    assert_eq!(
        out.abandoned_bytes, 48,
        "16 bytes of the unknown packet plus the two 16-byte ticker packets \
         behind it were thrown away — reporting 1 here is what made a \
         large loss look like a small one. outcome={out:?}"
    );
}

fn drain_bytes(bytes: Vec<u8>) -> FrameOutcome {
    let mut ingest = LiveIngest::new(TickWriter::for_test(Feed::Dhan), 8);
    drain_main_feed_frame(
        &mut ingest,
        &CapturedFrame {
            seq: 1,
            endpoint: DhanEndpointType::MainFeed,
            connection_index: 0,
            received_at: std::time::Instant::now(),
            received_at_nanos: tickvault_storage::ws_frame_spill::receipt_nanos_from(
                std::time::Instant::now(),
            ),
            wal_backed: true,
            bytes: bytes.into(),
        },
        any_recv_nanos(),
        1_000,
        counters(),
    )
}

/// Item 44b: an unknown code whose stamp lands on a clean known header is
/// SKIPPED, and the packets stacked behind it — a disconnect included —
/// are decoded instead of thrown away.
#[test]
fn an_unknown_packet_with_a_validated_stamp_is_skipped_and_the_rest_decodes() {
    let good = ticker_packet(13, 100.5, any_ltt());
    let mut unknown = [0u8; 16];
    unknown[0] = 0xFE;
    unknown[1] = 16;
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&good);
    bytes.extend_from_slice(&unknown);
    bytes.extend_from_slice(&good);
    bytes.extend_from_slice(&good);
    bytes.extend_from_slice(&disconnect_packet(807));
    let out = drain_bytes(bytes);
    assert_eq!(out.unknown_skipped, 1, "outcome={out:?}");
    assert_eq!(out.folded, 3, "all three tickers fold, outcome={out:?}");
    assert_eq!(out.disconnects, 1, "the stacked disconnect is decoded");
    assert_eq!(out.abandoned_bytes, 0, "nothing is abandoned");
    assert_eq!(out.unparseable, 0, "a skip is not a give-up");
}

/// Item 44b: two consecutive unknown packets abandon at the FIRST — the
/// first one's stamp lands on another unknown code, which does not
/// validate — exactly as before.
#[test]
fn two_consecutive_unknown_packets_abandon_at_the_first() {
    let good = ticker_packet(13, 100.5, any_ltt());
    let mut unknown = [0u8; 16];
    unknown[0] = 0xFE;
    unknown[1] = 16;
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&good);
    bytes.extend_from_slice(&unknown);
    bytes.extend_from_slice(&unknown);
    bytes.extend_from_slice(&good);
    let out = drain_bytes(bytes);
    assert_eq!(out.unknown_skipped, 0);
    assert_eq!(out.folded, 1);
    assert_eq!(out.unparseable, 1);
    assert_eq!(out.abandoned_bytes, 48, "outcome={out:?}");
}

/// Item 44b: an unknown packet that is the LAST thing in the frame and
/// whose stamp lands exactly on the frame end is skipped, not abandoned.
#[test]
fn a_trailing_unknown_packet_that_fits_exactly_is_skipped() {
    let good = ticker_packet(13, 100.5, any_ltt());
    let mut unknown = [0u8; 12];
    unknown[0] = 0xFE;
    unknown[1] = 12;
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&good);
    bytes.extend_from_slice(&unknown);
    let out = drain_bytes(bytes);
    assert_eq!(out.unknown_skipped, 1);
    assert_eq!(out.folded, 1);
    assert_eq!(out.abandoned_bytes, 0);
}

/// Market sweep row 27 (2026-09-08): the vendor's own length stamp is
/// COUNTED when it disagrees with the fixed size, and the packet is still
/// decoded on the fixed size — the stamp is a measurement, never a resync.
#[test]
fn a_vendor_length_stamp_that_disagrees_is_counted_and_the_packet_still_folds() {
    let good = ticker_packet(13, 100.5, any_ltt());
    let mut lying = ticker_packet(13, 100.5, any_ltt());
    lying[1] = 15; // vendor says 15 bytes; the ticker layout is 16
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&good);
    bytes.extend_from_slice(&lying);
    bytes.extend_from_slice(&good);

    let mut ingest = LiveIngest::new(TickWriter::for_test(Feed::Dhan), 8);
    let out = drain_main_feed_frame(
        &mut ingest,
        &CapturedFrame {
            seq: 1,
            endpoint: DhanEndpointType::MainFeed,
            connection_index: 0,
            received_at: std::time::Instant::now(),
            received_at_nanos: tickvault_storage::ws_frame_spill::receipt_nanos_from(
                std::time::Instant::now(),
            ),
            wal_backed: true,
            bytes: bytes.into(),
        },
        any_recv_nanos(),
        1_000,
        counters(),
    );
    assert_eq!(
        out.length_mismatch, 1,
        "exactly the lying packet is counted"
    );
    assert_eq!(out.folded, 3, "all three still fold on the fixed size");
    assert_eq!(
        out.abandoned_bytes, 0,
        "a stamp disagreement abandons nothing"
    );
    assert_eq!(out.unparseable, 0);
}

/// Non-vacuity: a frame that decodes cleanly must abandon NOTHING, or the
/// assertion above would pass against a counter that always fires.
#[test]
fn a_clean_frame_abandons_no_bytes() {
    let good = ticker_packet(13, 100.5, any_ltt());
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&good);
    bytes.extend_from_slice(&good);

    let mut ingest = LiveIngest::new(TickWriter::for_test(Feed::Dhan), 8);
    let out = drain_main_feed_frame(
        &mut ingest,
        &CapturedFrame {
            seq: 1,
            endpoint: DhanEndpointType::MainFeed,
            connection_index: 0,
            received_at: std::time::Instant::now(),
            received_at_nanos: tickvault_storage::ws_frame_spill::receipt_nanos_from(
                std::time::Instant::now(),
            ),
            wal_backed: true,
            bytes: bytes.into(),
        },
        any_recv_nanos(),
        1_000,
        counters(),
    );

    assert_eq!(out.folded, 2);
    assert_eq!(out.unparseable, 0);
    assert_eq!(out.abandoned_bytes, 0, "a clean frame loses nothing");
}

/// A trailing PARTIAL packet is the other give-up arm and must account the
/// same way — it was the second half of the same blind spot.
#[test]
fn a_truncated_trailing_packet_reports_its_abandoned_bytes() {
    let good = ticker_packet(13, 100.5, any_ltt());
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&good);
    // A ticker header promising 16 bytes, with only 9 present.
    bytes.extend_from_slice(&good[..9]);

    let mut ingest = LiveIngest::new(TickWriter::for_test(Feed::Dhan), 8);
    let out = drain_main_feed_frame(
        &mut ingest,
        &CapturedFrame {
            seq: 1,
            endpoint: DhanEndpointType::MainFeed,
            connection_index: 0,
            received_at: std::time::Instant::now(),
            received_at_nanos: tickvault_storage::ws_frame_spill::receipt_nanos_from(
                std::time::Instant::now(),
            ),
            wal_backed: true,
            bytes: bytes.into(),
        },
        any_recv_nanos(),
        1_000,
        counters(),
    );

    assert_eq!(out.folded, 1);
    assert_eq!(
        out.abandoned_bytes, 9,
        "the 9 bytes of the partial packet are lost and must be counted"
    );
}

/// One 10-byte disconnect packet: code 50 header, disconnect code in the
/// last two bytes.
/// `record_previous_close` is the store's ONE write door on `LiveIngest`,
/// and `prev_close` is the read side. They are separate so a second writer
/// cannot overwrite a real close with a value that never came off the wire.
#[test]
fn record_previous_close_writes_what_prev_close_reads_back() {
    use tickvault_common::types::ExchangeSegment;
    let mut ingest = LiveIngest::new(TickWriter::for_test(Feed::Dhan), 8);
    assert_eq!(
        ingest.record_previous_close(77, ExchangeSegment::NseFno, 412.25),
        crate::prev_close_store::RecordOutcome::Stored
    );
    assert_eq!(
        ingest.prev_close().get(77, ExchangeSegment::NseFno),
        Some(412.25)
    );
    // The refusals belong to the store and must survive the wrapper.
    assert_eq!(
        ingest.record_previous_close(78, ExchangeSegment::NseFno, 0.0),
        crate::prev_close_store::RecordOutcome::RejectedValue
    );
    assert_eq!(ingest.prev_close().tracked(), 1);
}

/// `reset_prev_close_daily` is dormant by design — see the WIRING-EXEMPT
/// note at its definition — so this test is the only thing keeping it
/// honest until its consumer arrives. The failure mode it guards is QUIET:
/// a process that spans midnight would compute every gain against
/// yesterday's close and say nothing.
#[test]
fn reset_prev_close_daily_clears_the_store_it_owns() {
    use tickvault_common::types::ExchangeSegment;
    let mut ingest = LiveIngest::new(TickWriter::for_test(Feed::Dhan), 8);
    ingest.record_previous_close(77, ExchangeSegment::NseFno, 412.25);
    assert_eq!(ingest.prev_close().tracked(), 1);
    ingest.reset_prev_close_daily();
    assert_eq!(ingest.prev_close().tracked(), 0);
    assert_eq!(ingest.prev_close().get(77, ExchangeSegment::NseFno), None);
}

/// A process that spans an IST midnight must not centre today's ladders on
/// yesterday's close.
///
/// The store's own `reset_daily` had NO production caller when it was
/// written — the same dormant shape `PrevCloseStore::reset_daily` and
/// `VolumeLeaderboard::reset_daily` each carried, and which this repo's
/// O(1) table records twice as "bounded by the deploy schedule, not by the
/// code". The box stopping at 17:30 is a schedule, not a bound: a manual
/// start or a stop that did not take spans the boundary, and then an index
/// that gapped overnight centres its window several strikes off the money
/// through entirely plausible numbers, with nothing in any log to say the
/// price was stale.
///
/// (Placed AFTER `reset_prev_close_daily_clears_the_store_it_owns`, not
/// between its `#[test]` attribute and its body: the first draft of this
/// test was inserted exactly there, which silently stripped the attribute
/// off the neighbour and turned it into a plain function nothing ran. The
/// compiler's only word on it was a `duplicated attribute` warning.)
#[test]
fn the_daily_reset_clears_the_spot_store_too() {
    let mut ingest = LiveIngest::new(TickWriter::for_test(Feed::Dhan), 8);
    // Dhan's wire `exchange_timestamp` is IST epoch seconds (UTC + 05:30).
    // Passing raw UTC fails between 18:30-23:59 UTC (00:00-05:29 IST),
    // when UTC is still yesterday while IST has crossed into today.
    let now_ist = u32::try_from(
        chrono::Utc::now().timestamp()
            + i64::from(tickvault_common::constants::IST_UTC_OFFSET_SECONDS),
    )
    .unwrap_or(u32::MAX);
    assert_eq!(
        ingest.record_spot_price(13, ExchangeSegment::IdxI, 24_500.0, now_ist, 0),
        crate::spot_price_store::RecordOutcome::Stored
    );
    assert_eq!(ingest.spot_prices().tracked(), 1);
    ingest.reset_ranking_daily();
    assert!(
        ingest.spot_prices().is_empty(),
        "yesterday's spot level must never centre today's ladder"
    );
}

#[test]
fn record_spot_price_rejects_yesterday_ist_and_accepts_today_ist_midnight() {
    let ingest = LiveIngest::new(TickWriter::for_test(Feed::Dhan), 8);
    let ist_today_secs = ingest.spot_prices().trading_day().saturating_mul(86_400);
    let today_midnight = u32::try_from(ist_today_secs).unwrap_or(u32::MAX);
    let yesterday_last_sec = u32::try_from(ist_today_secs.saturating_sub(1)).unwrap_or(0);
    assert_eq!(
        ingest.record_spot_price(13, ExchangeSegment::IdxI, 24_500.0, yesterday_last_sec, 0),
        crate::spot_price_store::RecordOutcome::StaleTradingDay,
        "23:59:59 IST yesterday (which equals 18:29:59 UTC) must be rejected as stale"
    );
    assert_eq!(
        ingest.record_spot_price(13, ExchangeSegment::IdxI, 24_500.0, today_midnight, 0),
        crate::spot_price_store::RecordOutcome::Stored,
        "00:00:00 IST today (even when UTC is still yesterday) must be stored"
    );
}

/// A response-code-6 previous-close packet: 8-byte header, f32 close at
/// offset 8, u32 previous OI at 12.
fn previous_close_packet(security_id: u32, segment_code: u8, previous_close: f32) -> [u8; 16] {
    let mut p = [0u8; 16];
    p[0] = 6; // response code: previous close
    p[1] = 16; // message length
    p[3] = segment_code;
    p[4..8].copy_from_slice(&security_id.to_le_bytes());
    p[8..12].copy_from_slice(&previous_close.to_le_bytes());
    p
}

/// The packet the drain used to decode and throw away.
///
/// Until 2026-09-06 previous-close packets fell into the catch-all arm,
/// counted and dropped. That was correct while nothing needed the value —
/// and it meant the gainer-eligibility filter had no second argument, so a
/// caller that defaulted it to zero would have admitted the whole universe
/// while looking like it was filtering. This asserts the value now reaches
/// the store, and that the frame mix still reads the same.
#[test]
fn a_previous_close_packet_reaches_the_store_and_stays_non_tick_traffic() {
    let mut ingest = LiveIngest::new(TickWriter::for_test(Feed::Dhan), 8);
    assert_eq!(
        ingest.prev_close().tracked(),
        0,
        "nothing is tracked before the packet arrives"
    );

    let bytes = previous_close_packet(4242, 2, 250.5).to_vec();
    let out = drain_main_feed_frame(
        &mut ingest,
        &CapturedFrame {
            seq: 1,
            endpoint: DhanEndpointType::MainFeed,
            connection_index: 0,
            received_at: std::time::Instant::now(),
            received_at_nanos: tickvault_storage::ws_frame_spill::receipt_nanos_from(
                std::time::Instant::now(),
            ),
            wal_backed: true,
            bytes: bytes.into(),
        },
        any_recv_nanos(),
        1_000,
        counters(),
    );

    assert_eq!(
        ingest
            .prev_close()
            .get(4242, tickvault_common::types::ExchangeSegment::NseFno),
        Some(250.5),
        "the close must reach the store under its composite key"
    );
    assert_eq!(
        out.folded, 0,
        "a previous-close packet opens no candle and must not count as folded"
    );
    assert_eq!(
        out.unparseable, 0,
        "it is real protocol traffic, not garbage"
    );
}

/// An unknown segment code must not be mapped to a default.
///
/// Filing a close under the wrong segment is the I-P1-11 collision the
/// composite key exists to prevent, and a wrong divisor is worse than a
/// missing one: every gain computed against it would be silently wrong
/// rather than absent. Code 6 is the documented GAP in Dhan's mapping.
#[test]
fn a_previous_close_with_an_unknown_segment_is_refused_not_defaulted() {
    let mut ingest = LiveIngest::new(TickWriter::for_test(Feed::Dhan), 8);
    let bytes = previous_close_packet(4242, 6, 250.5).to_vec();
    drain_main_feed_frame(
        &mut ingest,
        &CapturedFrame {
            seq: 1,
            endpoint: DhanEndpointType::MainFeed,
            connection_index: 0,
            received_at: std::time::Instant::now(),
            received_at_nanos: tickvault_storage::ws_frame_spill::receipt_nanos_from(
                std::time::Instant::now(),
            ),
            wal_backed: true,
            bytes: bytes.into(),
        },
        any_recv_nanos(),
        1_000,
        counters(),
    );
    assert_eq!(
        ingest.prev_close().tracked(),
        0,
        "an unknown segment code stores nothing at all"
    );
}

fn disconnect_packet(code: u16) -> [u8; 10] {
    let mut p = [0u8; 10];
    p[0] = 50; // response code: disconnect
    p[1] = 10; // message length
    p[8..10].copy_from_slice(&code.to_le_bytes());
    p
}

/// The THIRD give-up arm — the packet cap — must account its abandoned
/// bytes like the other two.
///
/// 2026-09-03: it did not. The 2026-08-21 change that added byte
/// accounting fixed the unknown-code and trailing-partial arms and missed
/// this one, so a frame stopped at the cap incremented the outcome counter
/// by the integer 1 while discarding up to ~1 MB — leaving that change's
/// own claim ("say HOW MUCH was thrown away") true of two arms out of
/// three, in the reassuring direction.
#[test]
fn the_packet_cap_arm_reports_its_abandoned_bytes() {
    let cap = tickvault_common::constants::MAX_PACKETS_PER_FRAME;
    let packet = disconnect_packet(805);
    // One packet PAST the cap, so the walk stops with real bytes left.
    let mut bytes = Vec::with_capacity((cap as usize + 1) * packet.len());
    for _ in 0..=cap {
        bytes.extend_from_slice(&packet);
    }

    let mut ingest = LiveIngest::new(TickWriter::for_test(Feed::Dhan), 8);
    let out = drain_main_feed_frame(
        &mut ingest,
        &CapturedFrame {
            seq: 1,
            endpoint: DhanEndpointType::MainFeed,
            connection_index: 0,
            received_at: std::time::Instant::now(),
            received_at_nanos: tickvault_storage::ws_frame_spill::receipt_nanos_from(
                std::time::Instant::now(),
            ),
            wal_backed: true,
            bytes: bytes.into(),
        },
        any_recv_nanos(),
        1_000,
        counters(),
    );

    assert_eq!(
        out.disconnects, cap as u64,
        "every packet up to the cap must be COUNTED — throttling the log              line must never throttle the counter"
    );
    assert_eq!(
        out.abandoned_bytes,
        packet.len() as u64,
        "the one packet past the cap is abandoned and must be counted in              bytes, not folded into a bare outcome tally"
    );
}

/// Stacked disconnect packets are counted per packet and LOGGED ONCE.
///
/// 2026-09-03: the arm justified being unthrottled with "a disconnect
/// packet ends the socket, so this is bounded by reconnects, not by frame
/// rate" — which the walk contradicts three lines later: it does not
/// return, it advances and keeps decoding. A frame of stacked disconnect
/// packets therefore formatted one `error!` per packet SYNCHRONOUSLY on
/// the only task emptying the socket, which is the drain-stall shape that
/// ends in upstream tick loss.
///
/// The counter is the half that must NOT be throttled, and that is what
/// this asserts behaviourally; the log latch itself is not observable from
/// here, so it is pinned structurally below.
#[test]
fn stacked_disconnect_packets_are_counted_per_packet_but_logged_once() {
    let mut bytes = Vec::new();
    for code in [805u16, 806, 807] {
        bytes.extend_from_slice(&disconnect_packet(code));
    }

    let mut ingest = LiveIngest::new(TickWriter::for_test(Feed::Dhan), 8);
    let out = drain_main_feed_frame(
        &mut ingest,
        &CapturedFrame {
            seq: 1,
            endpoint: DhanEndpointType::MainFeed,
            connection_index: 0,
            received_at: std::time::Instant::now(),
            received_at_nanos: tickvault_storage::ws_frame_spill::receipt_nanos_from(
                std::time::Instant::now(),
            ),
            wal_backed: true,
            bytes: bytes.into(),
        },
        any_recv_nanos(),
        1_000,
        counters(),
    );

    assert_eq!(
        out.disconnects, 3,
        "all three disconnect packets must be counted"
    );
    assert_eq!(
        out.abandoned_bytes, 0,
        "a fully-walked frame abandons nothing"
    );

    // The latch: the `error!` must sit INSIDE `if !disconnect_logged`, and
    // the counter must sit OUTSIDE it. A future edit that hoists the log
    // back out restores the per-packet storm silently.
    let source = include_str!("../dhan_feed_stack.rs");
    let production = source
        .split_once("#[cfg(test)]")
        .map_or(source, |(prod, _)| prod);
    let arm = production
        .split_once("Ok(ParsedFrame::Disconnect(reason)) => {")
        .expect("the decoded-disconnect arm must exist")
        .1;
    let counter_at = arm
        .find("c.main_feed_disconnects.increment(1);")
        .expect("the arm must still count every disconnect packet");
    let latch_at = arm
        .find("if !disconnect_logged {")
        .expect("the decoded-disconnect log MUST be latched per frame");
    let log_at = arm
        .find("source = \"drain_decoded_disconnect\",")
        .expect("the arm must still carry its log line");
    assert!(
        counter_at < latch_at && latch_at < log_at,
        "order must be count -> latch -> log: counting outside the latch              keeps the rate visible, logging inside it keeps the drain free"
    );
}

static MCX_FUTCOM_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Live `MCX_COMM` ticks whose `security_id` is in `MCX_FUTCOM_SPOT_IDS` feed
/// `SpotPriceStore` under `ExchangeSegment::McxComm`, while `OPTFUT` legs,
/// zero IDs, and same-ID ticks on `NSE_FNO`/`BSE_FNO` are strictly excluded.
#[test]
fn test_set_mcx_futcom_spot_ids_records_futcom_and_excludes_optfut() {
    use tickvault_common::constants::EXCHANGE_SEGMENT_MCX_COMM;
    use tickvault_common::types::ExchangeSegment;

    let _guard = MCX_FUTCOM_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    set_mcx_futcom_spot_ids(&[0, 51_001]);

    let mut ingest = LiveIngest::new(TickWriter::for_test(Feed::Dhan), 8);
    floor_store_to_any_ltt(&ingest);

    let mut bytes = Vec::new();
    // Subscribed MCX FUTCOM -> must record under McxComm
    bytes.extend_from_slice(&ticker_packet_in(
        51_001,
        EXCHANGE_SEGMENT_MCX_COMM,
        75_125.5,
    ));
    // MCX OPTFUT (not in FUTCOM set) -> must NOT record
    bytes.extend_from_slice(&ticker_packet_in(51_002, EXCHANGE_SEGMENT_MCX_COMM, 240.0));
    // Zero ID on MCX_COMM -> must NOT record even though 0 was passed to setter
    bytes.extend_from_slice(&ticker_packet_in(0, EXCHANGE_SEGMENT_MCX_COMM, 100.0));
    // Same numeric ID 51_001 on NSE_FNO and BSE_FNO -> must NOT record
    bytes.extend_from_slice(&ticker_packet_in(
        51_001,
        ExchangeSegment::NseFno.binary_code(),
        320.0,
    ));
    bytes.extend_from_slice(&ticker_packet_in(
        51_001,
        ExchangeSegment::BseFno.binary_code(),
        410.0,
    ));

    drain_one(&mut ingest, bytes);
    let snap = ingest.spot_prices().snapshot_prices();
    assert_eq!(
        snap.get(&(51_001, EXCHANGE_SEGMENT_MCX_COMM)),
        Some(&7_512_550),
        "subscribed MCX FUTCOM LTP must be recorded in SpotPriceStore"
    );
    assert!(
        !snap.contains_key(&(51_002, EXCHANGE_SEGMENT_MCX_COMM)),
        "MCX OPTFUT leg must never be recorded as underlying spot"
    );
    assert!(
        !snap.contains_key(&(0, EXCHANGE_SEGMENT_MCX_COMM)),
        "zero security_id must never be recorded"
    );
    assert!(
        !snap.contains_key(&(51_001, ExchangeSegment::NseFno.binary_code())),
        "NSE_FNO contract sharing an MCX FUTCOM numeric id must never be recorded"
    );
    assert!(
        !snap.contains_key(&(51_001, ExchangeSegment::BseFno.binary_code())),
        "BSE_FNO contract sharing an MCX FUTCOM numeric id must never be recorded"
    );

    set_mcx_futcom_spot_ids(&[]);
}

/// When total selected contracts exceed the 4-socket pool room, MCX contracts
/// stay inside `pool_contracts` (Sockets 1..4) and NEVER spill into NSE CAS
/// Socket-0 `overflow`.
#[test]
fn test_mcx_contracts_are_excluded_from_socket0_overflow_routing() {
    use tickvault_common::types::ExchangeSegment;

    let instruments = vec![
        SubscribeInstrument {
            security_id: 1,
            segment: ExchangeSegment::NseFno,
        },
        SubscribeInstrument {
            security_id: 2,
            segment: ExchangeSegment::McxComm,
        },
        SubscribeInstrument {
            security_id: 3,
            segment: ExchangeSegment::NseFno,
        },
        SubscribeInstrument {
            security_id: 4,
            segment: ExchangeSegment::NseFno,
        },
        SubscribeInstrument {
            security_id: 5,
            segment: ExchangeSegment::McxComm,
        },
        SubscribeInstrument {
            security_id: 6,
            segment: ExchangeSegment::NseFno,
        },
    ];

    let (pool_contracts, overflow) =
        partition_contracts_for_pool_and_socket0_overflow(&instruments, 4);
    assert_eq!(pool_contracts.len(), 4);
    assert_eq!(overflow.len(), 2);
    assert!(
        overflow
            .iter()
            .all(|inst| inst.segment != ExchangeSegment::McxComm),
        "no MCX instrument may ever spill onto NSE CAS Socket-0 overflow"
    );
    let mcx_in_pool: Vec<u64> = pool_contracts
        .iter()
        .filter(|inst| inst.segment == ExchangeSegment::McxComm)
        .map(|inst| inst.security_id)
        .collect();
    assert_eq!(mcx_in_pool, vec![2, 5]);
}

/// MCX-carrying MainFeed sockets use `FrameSilenceGate::McxSessionIst` while
/// NSE/BSE-only MainFeed sockets and Depth sockets keep `ContinuousSessionIst`.
#[test]
fn test_frame_silence_gate_for_connection_uses_mcx_session_ist_for_mcx_main_feed() {
    use tickvault_common::types::ExchangeSegment;

    let mcx_guard = SubscribeGuard::try_new(
        DhanEndpointType::MainFeed,
        vec![
            SubscribeInstrument {
                security_id: 100,
                segment: ExchangeSegment::NseFno,
            },
            SubscribeInstrument {
                security_id: 200,
                segment: ExchangeSegment::McxComm,
            },
        ],
    )
    .expect("mcx guard builds");
    assert_eq!(
        frame_silence_gate_for_connection(DhanEndpointType::MainFeed, &mcx_guard),
        FrameSilenceGate::McxSessionIst
    );

    let nse_guard = SubscribeGuard::try_new(
        DhanEndpointType::MainFeed,
        vec![
            SubscribeInstrument {
                security_id: 100,
                segment: ExchangeSegment::NseFno,
            },
            SubscribeInstrument {
                security_id: 51,
                segment: ExchangeSegment::BseFno,
            },
        ],
    )
    .expect("nse guard builds");
    assert_eq!(
        frame_silence_gate_for_connection(DhanEndpointType::MainFeed, &nse_guard),
        FrameSilenceGate::ContinuousSessionIst
    );

    let depth_guard = SubscribeGuard::try_new(
        DhanEndpointType::Depth20,
        vec![SubscribeInstrument {
            security_id: 200,
            segment: ExchangeSegment::McxComm,
        }],
    )
    .expect("depth guard builds");
    assert_eq!(
        frame_silence_gate_for_connection(DhanEndpointType::Depth20, &depth_guard),
        FrameSilenceGate::ContinuousSessionIst
    );
}
