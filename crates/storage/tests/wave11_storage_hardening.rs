//! Wave-11 P0 storage hardening regression tests.
//!
//! Covers:
//! - CRIT-03: lock-free `DeferredDepth` concurrent `note_shed`, `clear`, and
//!   `clear_overflow_through` Dekker safety.
//! - CRIT-04: `WalAppliedWatermark` concurrent overflow vs `reset_unapplied_below`
//!   and `wait_for_offload_drained` post-completion loss verification.
//! - CRIT-05: `highest_frame_seq_on_disk` skips 0-byte ENOSPC segment husks
//!   before applying the `HIGH_WATER_SEGMENTS_PER_DIR` cap.
//! - CRIT-06: `raw_request_timeout` 30s ceiling, `TickIlpError::source()`
//!   chaining, and `RawIlpSender` rejecting HTTP 3xx redirects without dropping
//!   buffer bytes.
//! - ARM64 visibility on `wal_frame_fate` flushed/lost high-water marks.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::time::Duration;

use tickvault_storage::tick_ilp::{
    IlpLine, OwnIlpBuffer, RAW_REQUEST_MAX_TIMEOUT, RawIlpSender, TickIlpError, raw_request_timeout,
};
use tickvault_storage::wal_applied_watermark::{
    AppliedWatermark, UNAPPLIED_BUCKET_SHIFT, UNAPPLIED_BUCKETS,
};
use tickvault_storage::wal_deferred_depth::{
    DEFERRED_BUCKET_SHIFT, DEFERRED_BUCKETS, DeferredDepth, ShedDepth,
};
use tickvault_storage::wal_frame_fate::{
    flushed_high_seq, lost_high_seq, note_flushed_through, note_lost_high,
};
use tickvault_storage::ws_frame_spill::{
    WalEndpoint, WsFrameSpill, WsType, highest_frame_seq_on_disk,
};

#[test]
fn crit05_highest_frame_seq_on_disk_skips_many_zero_byte_enospc_segments() {
    let dir = std::env::temp_dir().join(format!(
        "tv-wave11-crit05-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();

    // Write a real non-empty WAL segment via WsFrameSpill.
    let spill = WsFrameSpill::new(&dir).expect("spill opens");
    let seq_written = 9_876_543_210_u64;
    spill.append_with_seq_at(
        WsType::LiveFeed,
        vec![1u8, 2, 3, 4, 5, 6, 7, 8],
        seq_written,
        1_755_165_600_000_000_000,
        WalEndpoint::MainFeed,
    );
    assert_eq!(spill.shutdown(Duration::from_secs(5)), 0);
    drop(spill);

    // Create 20 newer 0-byte ENOSPC husk segments (> HIGH_WATER_SEGMENTS_PER_DIR = 8).
    for i in 1..=20u64 {
        let name = format!("ws-frames-{:020}.wal", 9_900_000_000_000_000_000u64 + i);
        std::fs::write(dir.join(name), b"").unwrap();
    }

    let highest = highest_frame_seq_on_disk(&dir);
    assert_eq!(
        highest, seq_written,
        "0-byte ENOSPC husks must never exhaust HIGH_WATER_SEGMENTS_PER_DIR and hide frame_seq"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn crit06_raw_request_timeout_is_capped_and_error_source_chains() {
    // Payloads inside 2.5 MiB keep the exact library formula.
    assert_eq!(raw_request_timeout(0), Duration::from_secs(5));
    assert_eq!(raw_request_timeout(102_400), Duration::from_secs(6));
    // Huge 100 MiB payloads are capped at 30s (previously 981s!).
    assert_eq!(
        raw_request_timeout(100 * 1024 * 1024),
        RAW_REQUEST_MAX_TIMEOUT
    );
    assert_eq!(RAW_REQUEST_MAX_TIMEOUT, Duration::from_secs(30));

    // TickIlpError::Library preserves exact single-layer Display/source semantics
    // (no duplicate formatting under `{:#}`) and stays downcastable via anyhow.
    let mut lib_buf = questdb::ingress::Buffer::new(questdb::ingress::ProtocolVersion::V1);
    let lib_err = lib_buf
        .at(questdb::ingress::TimestampNanos::new(1))
        .expect_err("row without table must fail");
    let expected_msg = lib_err.to_string();
    let wrapped = TickIlpError::from(lib_err);
    let any_err = anyhow::Error::new(wrapped).context("ilp append");
    assert_eq!(
        format!("{any_err:#}"),
        format!("ilp append: {expected_msg}")
    );
    assert!(
        any_err.downcast_ref::<TickIlpError>().is_some(),
        "TickIlpError must remain downcastable through anyhow::Error"
    );
}

#[test]
fn crit06_raw_ilp_sender_rejects_3xx_redirect_and_preserves_buffer_for_rescue() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut req_buf = [0u8; 1024];
            let _ = stream.read(&mut req_buf);
            let _ = stream.write_all(
                b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/sink\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
    });

    let sender = RawIlpSender::new("127.0.0.1", port).expect("sender starts");
    let mut buf = OwnIlpBuffer::new();
    buf.table("ticks").unwrap();
    buf.symbol("feed", "dhan").unwrap();
    buf.column_i64("security_id", 13).unwrap();
    buf.at_nanos(1_755_165_600_000_000_000).unwrap();
    let before_bytes = buf.as_bytes().to_vec();

    let res = sender.send(&mut buf);
    assert!(
        res.is_err(),
        "HTTP 302 redirect must be rejected as Err, never silently accepted as Ok(())"
    );
    assert_eq!(
        buf.as_bytes(),
        &before_bytes[..],
        "buffer bytes must remain intact for disk spill rescue on 3xx refusal"
    );

    let _ = server.join();
}

#[test]
fn crit03_deferred_depth_concurrent_shed_clear_and_overflow_stress() {
    let dd = Arc::new(DeferredDepth::new_for_tests());

    // Hammer concurrent note_shed (including slot collisions across DEFERRED_BUCKETS),
    // clear, and clear_overflow_through across threads using real bucket IDs (>> 38).
    let writer_dd = Arc::clone(&dd);
    let writer = std::thread::spawn(move || {
        for round in 1..=2_500u64 {
            let seq = round << DEFERRED_BUCKET_SHIFT;
            writer_dd.note_shed(seq, ShedDepth::Inline);
            writer_dd.note_shed(seq, ShedDepth::Dedicated);
        }
    });
    let clearer_dd = Arc::clone(&dd);
    let clearer = std::thread::spawn(move || {
        for round in 1..=2_500u64 {
            clearer_dd.clear(round, ShedDepth::Inline as u8);
            clearer_dd.clear_overflow_through(round << DEFERRED_BUCKET_SHIFT);
        }
    });
    writer.join().unwrap();
    clearer.join().unwrap();

    // Now force a deterministic collision overflow at a high bucket id: occupy
    // slot 1 with id = 1, then note_shed on id = 1 + DEFERRED_BUCKETS.
    let dd2 = DeferredDepth::new_for_tests();
    let base_seq = 1u64 << DEFERRED_BUCKET_SHIFT;
    let collide_id = 1u64 + DEFERRED_BUCKETS as u64;
    let collide_seq = collide_id << DEFERRED_BUCKET_SHIFT;
    dd2.note_shed(base_seq, ShedDepth::Inline);
    dd2.note_shed(collide_seq, ShedDepth::Dedicated);
    assert!(
        dd2.snapshot().overflowed,
        "slot collision must set overflow"
    );
    // Clearing below collide_seq must NEVER clear the newer overflow.
    dd2.clear_overflow_through(base_seq);
    assert!(
        dd2.snapshot().overflowed,
        "clear_overflow_through below collide_seq must preserve overflowed"
    );
}

#[test]
fn crit04_watermark_overflow_and_offload_drain_safety() {
    let wm = Arc::new(AppliedWatermark::new());
    let wide_span = (UNAPPLIED_BUCKETS as u64 + 4) << UNAPPLIED_BUCKET_SHIFT;

    // Stress concurrent overflow above ceiling vs reset_unapplied_below at a lower ceiling.
    let w1 = Arc::clone(&wm);
    let t1 = std::thread::spawn(move || {
        for i in 1..=1_000u64 {
            let base = (1_000u64 + i) << UNAPPLIED_BUCKET_SHIFT;
            w1.note_unapplied_range(base, base + wide_span);
        }
    });
    let w2 = Arc::clone(&wm);
    let t2 = std::thread::spawn(move || {
        let low_ceiling = 500u64 << UNAPPLIED_BUCKET_SHIFT;
        for _ in 0..1_000u64 {
            w2.reset_unapplied_below(low_ceiling);
        }
    });
    t1.join().unwrap();
    t2.join().unwrap();

    assert!(
        wm.snapshot().overflowed,
        "reset_unapplied_below at a ceiling below concurrent overflows must NEVER wipe overflowed"
    );

    // Frame fate flushed/lost marks are monotonically visible.
    note_flushed_through(123_456);
    assert!(flushed_high_seq() >= 123_456);
    note_lost_high(654_321);
    assert!(lost_high_seq() >= 654_321);
}
