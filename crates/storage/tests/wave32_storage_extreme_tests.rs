//! Wave-32 Lane 3 extreme-permutation integration tests for `tickvault-storage`
//! (`F01`, `F03`, `F05`, `F07`, `F12`, `F14`, `F16` + public end-to-end contracts).
//!
//! Private/crate-internal surfaces (`F02`, `F04`, `F06`, `F08`, `F09`, `F10`,
//! `F11`, `F13`, `F14` internal `s3_cold` helpers, `F15`) are additionally
//! covered by dedicated internal unit tests in their respective modules and
//! `loom_wal_applied_watermark`.

use std::io::Write as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;

use tickvault_common::feed::Feed;
use tickvault_storage::depth_spill_frame::{
    CORRUPT_BYTES_SUFFIX, ILP_VERSION_1, append_framed_records, replay_framed_spill_dir,
};
use tickvault_storage::http_client::build_probe_client;
use tickvault_storage::ilp_table_gate::EnsuredTables;
use tickvault_storage::raw_frame_fetch::gunzip_to;
use tickvault_storage::seal_spill::{SealSpillWriter, SerializedSeal};
use tickvault_storage::seal_writer_task::{
    MidSessionReplay, SEAL_ARCHIVE_SUBDIR, SEAL_REFUSED_SUBDIR, SEAL_REPLAYING_SUBDIR, SealSink,
    drain_recovered_seals_for_replay,
};
use tickvault_storage::strategy_recipe_fetch::plan_download;
use tickvault_storage::tick_spill_replay::{
    QUARANTINE_DIR, REJECTED_LINES_SUFFIX, REPLAY_MAX_CHUNK_BYTES,
    REPLAY_MAX_REJECTED_LINES_PER_CHUNK, REPLAY_STREAM_BUFFER_BYTES, SPILL_EMPTY_CONFIRM_PROBES,
    SPILL_LIVE_FILE_QUIET_SECS, SpillSinkView, replay_spill_dir,
};
use tickvault_storage::wal_applied_watermark::{
    AppliedSnapshot, AppliedWatermark, ProbeVerdict, REPLAY_REORDER_SLACK_SEQ,
    WATERMARK_DURABILITY_LAG_SECS,
};
use tickvault_storage::wal_deferred_depth::{
    DEFERRED_BUCKET_SHIFT, DeferredDepth, DeferredDepthSnapshot, ShedDepth,
};
use tickvault_storage::ws_frame_spill::{WsFrameSpill, WsType};
use tickvault_trading::candles::{BufferedSeal, LiveCandleState, TfIndex};

fn fresh_temp_dir(tag: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!(
        "tv-wave32-{tag}-{}-{nanos}-{seq}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn closed_view() -> SpillSinkView {
    // Wall clock far past epoch so files named `...-1.ilp` / `...-1.ilp.bin` are
    // strictly closed and quiet (mtime check).
    let now_unix_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(1_800_000_000, |d| d.as_secs())
        .saturating_add(SPILL_LIVE_FILE_QUIET_SECS.saturating_mul(4));
    SpillSinkView {
        suspect: false,
        clean_probes: 10,
        suspect_episodes: 0,
        episode_start: None,
        now_unix_secs,
        mono_secs: 1_000,
        live: false,
        market_data_floor_unix_nanos: None,
        ensured_tables: EnsuredTables::ALL,
    }
}

/// Minimal HTTP/1.1 mock QuestDB `/write` server that reads full request bodies
/// (including Content-Length) and returns status decided by `handler(body)`.
async fn spawn_mock_ilp_server<F>(handler: F) -> (String, tokio::task::JoinHandle<()>)
where
    F: Fn(&[u8]) -> u16 + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock ILP server");
    let addr = listener.local_addr().expect("local addr");
    let handler = Arc::new(handler);
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let handler = Arc::clone(&handler);
            tokio::spawn(async move {
                let mut buf = Vec::with_capacity(4096);
                let mut tmp = [0u8; 4096];
                loop {
                    let header_end = loop {
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos + 4;
                        }
                        match socket.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&tmp[..n]),
                        }
                    };
                    let headers_str = String::from_utf8_lossy(&buf[..header_end]);
                    let content_len: usize = headers_str
                        .lines()
                        .find_map(|line| {
                            let (k, v) = line.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    let total_needed = header_end + content_len;
                    while buf.len() < total_needed {
                        match socket.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&tmp[..n]),
                        }
                    }
                    let body = &buf[header_end..total_needed];
                    let status = handler(body);
                    let reason = match status {
                        204 => "No Content",
                        400 => "Bad Request",
                        503 => "Service Unavailable",
                        _ => "OK",
                    };
                    let resp = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Length: 0\r\nConnection: keep-alive\r\n\r\n"
                    );
                    if socket.write_all(resp.as_bytes()).await.is_err() {
                        return;
                    }
                    buf.drain(..total_needed);
                }
            });
        }
    });
    (format!("http://{addr}/write"), handle)
}

// ============================================================================
// [F01] WAL suspicion-exit visibility window & lock-order stress
// ============================================================================

#[test]
fn f01_concurrent_suspicion_exit_never_exposes_post_exit_without_exit_range_and_never_deadlocks() {
    let dir = fresh_temp_dir("f01-exit-visibility");
    let wm = Arc::new(AppliedWatermark::new());
    wm.bind(&dir);

    let base = 100 * REPLAY_REORDER_SLACK_SEQ;
    wm.note_ticks_acked(base);
    wm.note_depth_acked(base);
    wm.note_questdb_probe(true);

    let stop = Arc::new(AtomicBool::new(false));
    let current_parked = Arc::new(AtomicU64::new(0));
    let observed_post_exit = Arc::new(AtomicUsize::new(0));

    // Reader thread: aggressively checks that whenever `is_sink_suspect() == false`
    // after a parked ack was recorded for an episode, `snapshot()` ALREADY holds
    // the exit unapplied range covering that parked ack.
    let wm_reader = Arc::clone(&wm);
    let stop_reader = Arc::clone(&stop);
    let parked_reader = Arc::clone(&current_parked);
    let saw_reader = Arc::clone(&observed_post_exit);
    let reader = std::thread::spawn(move || {
        while !stop_reader.load(Ordering::Acquire) {
            let parked = parked_reader.load(Ordering::Acquire);
            if parked != 0 && !wm_reader.is_sink_suspect() {
                let snap = wm_reader.snapshot();
                // Double-check `parked` did not rotate underneath us while
                // reading `is_sink_suspect()` (if it stayed the same episode,
                // exit range MUST already be visible!).
                if parked_reader.load(Ordering::Acquire) == parked {
                    saw_reader.fetch_add(1, Ordering::Relaxed);
                    assert!(
                        snap.range_has_unapplied(parked, parked),
                        "F01 visibility window violated: sink_suspect=false while parked={parked} is missing from snapshot={snap:?}"
                    );
                }
            }
        }
    });

    // Persister + acker thread: stresses lock DAG (`ack_gate -> ranges` vs
    // `persist_lock -> ranges`) to prove zero deadlock under concurrent load.
    let wm_persister = Arc::clone(&wm);
    let stop_persister = Arc::clone(&stop);
    let persister = std::thread::spawn(move || {
        let mut seq = base;
        while !stop_persister.load(Ordering::Acquire) {
            seq = seq.saturating_add(10);
            wm_persister.note_ticks_acked(seq);
            wm_persister.note_depth_acked(seq);
            wm_persister.persist_now();
        }
    });

    // Probe driver thread: runs 40 suspicion episodes (alternating Unsafe and LagOnly).
    for round in 1..=40u64 {
        let parked = base + round * 10 * REPLAY_REORDER_SLACK_SEQ;
        let verdict = if round % 2 == 0 {
            ProbeVerdict::LagOnly
        } else {
            ProbeVerdict::Unsafe
        };
        current_parked.store(0, Ordering::Release);
        wm.note_questdb_probe_verdict(verdict, (base, base));
        wm.note_ticks_acked(parked);
        wm.note_depth_acked(parked);
        current_parked.store(parked, Ordering::Release);
        std::thread::yield_now();
        wm.note_questdb_probe_verdict(ProbeVerdict::Clean, (base, base));
        // Immediately after `note_questdb_probe_verdict(Clean)` returns, the
        // exit range MUST already be in RAM AND persisted to disk sidecar.
        let snap = wm.snapshot();
        assert!(
            snap.range_has_unapplied(parked, parked),
            "round {round}: parked={parked} missing from RAM snapshot immediately after clean exit"
        );
    }

    stop.store(true, Ordering::Release);
    reader.join().expect("reader thread must not panic");
    persister.join().expect("persister thread must not panic");

    // Cold reload from disk must preserve the exit ranges across restart.
    let reloaded = AppliedSnapshot::load(&dir).expect("reloaded watermark from disk");
    let final_parked = base + 40 * 10 * REPLAY_REORDER_SLACK_SEQ;
    assert!(
        reloaded.range_has_unapplied(final_parked, final_parked),
        "reloaded disk snapshot must retain final suspicion-exit range: {reloaded:?}"
    );
    assert!(
        observed_post_exit.load(Ordering::Relaxed) > 0,
        "reader thread must have actively observed post-exit state"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

// ============================================================================
// [F03] ws_frame_spill open_new_segment registration before disk create
// ============================================================================

#[test]
fn f03_ws_frame_spill_registers_open_segment_before_create_and_respects_size_ratchet() {
    let src = include_str!("../src/ws_frame_spill.rs");
    let line_count = src.lines().count();
    assert!(
        line_count <= 13_667,
        "ws_frame_spill.rs ({line_count} lines) exceeded source_size_ratchet_guard ceiling 13_667"
    );
    let fn_start = src
        .find("fn open_new_segment(wal_dir: &Path)")
        .expect("open_new_segment present");
    let fn_body = &src[fn_start..fn_start + 2_000];
    let set_pos = fn_body
        .find("set_open_segment(path);")
        .expect("set_open_segment(path); present");
    let open_pos = fn_body
        .find("opts.open(&open_path)")
        .expect("opts.open(&open_path) present");
    let clear_pos = fn_body
        .find("clear_open_segment_under(wal_dir);")
        .expect("clear_open_segment_under on open error present");
    assert!(
        set_pos < open_pos && open_pos < clear_pos,
        "F03: set_open_segment(path) MUST precede OpenOptions::open, with clear_open_segment_under on error"
    );

    // Live runtime check: while a WsFrameSpill is open and writing frames,
    // its active segment file exists on disk yet `wal_segments_in` / replay
    // excludes it (never staged while open), and becomes visible once closed.
    let dir = fresh_temp_dir("f03-open-seg");
    {
        let spill = WsFrameSpill::new(&dir).expect("open spill");
        let _ = spill.append(WsType::LiveFeed, &b"frame-f03"[..]);
        // Give writer thread time to create the segment and flush the record.
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while spill.persisted_count() == 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            spill.persisted_count() >= 1,
            "record persisted to active segment"
        );
        let raw_wals: Vec<_> = std::fs::read_dir(&dir)
            .expect("read dir")
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "wal"))
            .collect();
        assert!(
            !raw_wals.is_empty(),
            "active .wal file must exist on disk while spill is open"
        );
        let live_replay =
            tickvault_storage::ws_frame_spill::replay_all(&dir).expect("replay while open");
        assert!(
            live_replay.is_empty(),
            "F03: open segment must be excluded from replay while spill is live"
        );
        let _ = spill.shutdown(Duration::from_secs(5));
    }
    // After shutdown + drop, the flushed closed segment is replayable via replay_all.
    let frames = tickvault_storage::ws_frame_spill::replay_all(&dir).expect("replay after close");
    assert_eq!(
        frames.len(),
        1,
        "closed segment must replay cleanly: {frames:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ============================================================================
// [F05] DeferredDepth::persist_now blocking lock never drops final mark
// ============================================================================

#[test]
fn f05_deferred_depth_persist_now_blocks_and_never_drops_final_mark_under_contention() {
    let dir = fresh_temp_dir("f05-persist-now");
    let dd = Arc::new(DeferredDepth::new_for_tests());
    dd.bind(&dir);

    let stop = Arc::new(AtomicBool::new(false));
    let dd_bg = Arc::clone(&dd);
    let stop_bg = Arc::clone(&stop);
    let bg = std::thread::spawn(move || {
        let mut t = 10_000_000_000u64;
        while !stop_bg.load(Ordering::Acquire) {
            t = t.saturating_add(2_000_000_000);
            let _ = dd_bg.persist_if_due(t);
        }
    });

    for round in 1..=40u64 {
        let seq = (round + 500) << DEFERRED_BUCKET_SHIFT;
        dd.note_shed(seq, ShedDepth::Dedicated);
        // Must block if `bg` currently holds `persist_lock` and write `seq`
        // durably before returning — NEVER skip on `WouldBlock`!
        dd.persist_now();
        let disk = DeferredDepthSnapshot::load(&dir).expect("deferred_depth file on disk");
        assert!(
            disk.range_is_deferred(seq, Some(seq)),
            "round {round}: persist_now returned without persisting final mark seq={seq}"
        );
    }

    stop.store(true, Ordering::Release);
    bg.join().expect("bg thread");
    let _ = std::fs::remove_dir_all(&dir);
}

// ============================================================================
// [F07] tick_spill_replay deferred whole-file quarantine & suspicion rewind
// ============================================================================

#[tokio::test]
async fn f07_whole_file_refusal_defers_quarantine_rewinds_on_suspicion_and_recovers() {
    let dir = fresh_temp_dir("f07-rewind");
    let path = dir.join("ticks-dhan-1.ilp");

    // Chunk 1: valid lines up to REPLAY_MAX_CHUNK_BYTES.
    let mut body = Vec::with_capacity(REPLAY_MAX_CHUNK_BYTES + 4096);
    let mut sid = 0u64;
    loop {
        sid += 1;
        let line =
            format!("ticks,segment=NSE_EQ,feed=dhan security_id={sid}i 1780046400000000000\n");
        if body.len() + line.len() > REPLAY_MAX_CHUNK_BYTES - 64 {
            break;
        }
        body.extend_from_slice(line.as_bytes());
    }
    let chunk1_len = body.len() as u64;
    // Chunk 2: > REPLAY_MAX_REJECTED_LINES_PER_CHUNK poison lines -> WholeFile 400.
    body.extend_from_slice(format!("poison_marker {}\n", "x".repeat(256)).as_bytes());
    for i in 0..=REPLAY_MAX_REJECTED_LINES_PER_CHUNK {
        body.extend_from_slice(format!("poison_marker {i}\n").as_bytes());
    }
    std::fs::write(&path, &body).expect("write spill file");

    let accept_all = Arc::new(AtomicBool::new(false));
    let chunk1_posts = Arc::new(AtomicUsize::new(0));
    let accept_all_srv = Arc::clone(&accept_all);
    let chunk1_posts_srv = Arc::clone(&chunk1_posts);
    let (url, server) = spawn_mock_ilp_server(move |req_body| {
        if req_body.starts_with(b"ticks,") {
            chunk1_posts_srv.fetch_add(1, Ordering::Relaxed);
            return 204;
        }
        if accept_all_srv.load(Ordering::Acquire) {
            204
        } else {
            400
        }
    })
    .await;
    let client = build_probe_client(10).expect("client");

    // Round 1: Chunk 1 accepted (204), Chunk 2 refused whole (400).
    // F07: MUST defer quarantine because Chunk 1 is unconfirmed!
    let v1 = closed_view();
    let out1 = replay_spill_dir(&dir, &url, &client, &v1).await;
    assert_eq!(
        out1.files_quarantined, 0,
        "must NOT quarantine before confirm"
    );
    assert_eq!(out1.files_awaiting_confirm, 1);
    assert!(
        path.exists(),
        "file must stay on disk while awaiting confirm"
    );
    assert_eq!(chunk1_posts.load(Ordering::Relaxed), 1);

    // Round 2: only 1 clean probe -> STILL deferred, zero re-POSTs.
    let v2 = SpillSinkView {
        clean_probes: v1.clean_probes + 1,
        mono_secs: v1.mono_secs + WATERMARK_DURABILITY_LAG_SECS,
        ..v1
    };
    let out2 = replay_spill_dir(&dir, &url, &client, &v2).await;
    assert_eq!(out2.files_quarantined, 0);
    assert_eq!(out2.files_awaiting_confirm, 1);
    assert_eq!(
        chunk1_posts.load(Ordering::Relaxed),
        1,
        "must not re-POST while awaiting"
    );

    // Round 3: suspicion episode fires BEFORE confirmation! Server now recovered.
    // F07: MUST rewind to confirmed_through (0), clear pending quarantine, and
    // re-POST Chunk 1 from byte 0 so Chunk 1's rows are NOT lost!
    accept_all.store(true, Ordering::Release);
    let v3 = SpillSinkView {
        suspect_episodes: v1.suspect_episodes + 1,
        clean_probes: v1.clean_probes + 1,
        mono_secs: v1.mono_secs + 10,
        ..v1
    };
    let out3 = replay_spill_dir(&dir, &url, &client, &v3).await;
    assert_eq!(
        out3.files_quarantined, 0,
        "recovered after rewind — never quarantined"
    );
    assert_eq!(
        chunk1_posts.load(Ordering::Relaxed),
        2,
        "Chunk 1 MUST be re-POSTed from confirmed_through (0) after suspicion rewind"
    );
    assert!(out3.bytes_replayed >= chunk1_len);

    // Round 4: confirm the recovered full-file replay -> file truncates to 0.
    let v4 = SpillSinkView {
        clean_probes: v3.clean_probes + SPILL_EMPTY_CONFIRM_PROBES,
        mono_secs: v3.mono_secs + WATERMARK_DURABILITY_LAG_SECS,
        ..v3
    };
    let _out4 = replay_spill_dir(&dir, &url, &client, &v4).await;
    assert_eq!(
        std::fs::metadata(&path).expect("stat").len(),
        0,
        "recovered file must drain cleanly to 0 bytes after confirmation"
    );
    server.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn f07_deferred_quarantine_requires_both_two_clean_probes_and_full_durability_lag() {
    let dir = fresh_temp_dir("f07-confirm-gates");
    let path = dir.join("ticks-dhan-1.ilp");
    let good_line = b"ticks,segment=NSE_EQ,feed=dhan security_id=1i 1780046400000000000\n";
    let mut body = Vec::new();
    body.extend_from_slice(good_line);
    body.resize(body.len() + REPLAY_STREAM_BUFFER_BYTES + 128, b'z');
    std::fs::write(&path, &body).expect("write over-long file");
    drop(body);

    let (url, server) = spawn_mock_ilp_server(|_| 204).await;
    let client = build_probe_client(10).expect("client");

    let v1 = closed_view();
    let out1 = replay_spill_dir(&dir, &url, &client, &v1).await;
    assert_eq!(out1.files_quarantined, 0);
    assert_eq!(out1.files_awaiting_confirm, 1);
    assert_eq!(
        out1.bytes_replayed, 0,
        "must not credit bytes_replayed before confirmation"
    );

    // 2 clean probes but lag - 1s: MUST stay deferred.
    let v_short_lag = SpillSinkView {
        clean_probes: v1.clean_probes + SPILL_EMPTY_CONFIRM_PROBES,
        mono_secs: v1.mono_secs + WATERMARK_DURABILITY_LAG_SECS - 1,
        ..v1
    };
    let out_short = replay_spill_dir(&dir, &url, &client, &v_short_lag).await;
    assert_eq!(out_short.files_quarantined, 0);
    assert_eq!(out_short.files_awaiting_confirm, 1);
    assert!(path.exists());

    // 2 clean probes AND full lag: NOW quarantines and credits confirmed prefix.
    let v_ok = SpillSinkView {
        clean_probes: v1.clean_probes + SPILL_EMPTY_CONFIRM_PROBES,
        mono_secs: v1.mono_secs + WATERMARK_DURABILITY_LAG_SECS,
        ..v1
    };
    let out_ok = replay_spill_dir(&dir, &url, &client, &v_ok).await;
    server.abort();
    assert_eq!(out_ok.files_quarantined, 1);
    assert_eq!(out_ok.bytes_replayed, good_line.len() as u64);
    assert!(
        !path.exists(),
        "confirmed corrupt file moved to quarantine/"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ============================================================================
// [F12] Partial torn-range spanning resend_through (tick + framed depth)
// ============================================================================

#[tokio::test]
async fn f12_tick_spill_torn_tail_spanning_resend_through_quarantines_only_fresh_suffix() {
    let dir = fresh_temp_dir("f12-tick-torn");
    let path = dir.join("ticks-dhan-1.ilp");
    let line1 = b"ticks,segment=NSE_EQ,feed=dhan security_id=42i 1780000000000000000\n";
    let torn_part_a = b"ticks,segment=NSE_EQ,feed=dhan torn_a";
    let torn_part_b = b"_plus_fresh_torn_b";

    let mut initial = Vec::new();
    initial.extend_from_slice(line1);
    initial.extend_from_slice(torn_part_a);
    std::fs::write(&path, &initial).expect("write initial file");

    let (url, server) = spawn_mock_ilp_server(|_| 204).await;
    let client = build_probe_client(10).expect("client");

    // Round 1: drains line1 and sets aside torn_part_a (len = line1 + torn_part_a).
    let v1 = closed_view();
    let out1 = replay_spill_dir(&dir, &url, &client, &v1).await;
    assert_eq!(out1.lines_set_aside, 1, "initial torn tail set aside once");
    let rej_path = dir
        .join(QUARANTINE_DIR)
        .join(format!("ticks-dhan-1.ilp{REJECTED_LINES_SUFFIX}"));
    let rej_after_1 = std::fs::read(&rej_path).expect("rejected-lines after round 1");
    assert_eq!(
        rej_after_1,
        format!("{}\n", std::str::from_utf8(torn_part_a).unwrap()).as_bytes()
    );

    // Append torn_part_b (still no newline!) and fire suspicion rewind so
    // `resend_through == line1.len() + torn_part_a.len()` falls INSIDE `[window_at .. to)`.
    {
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .expect("open append");
        f.write_all(torn_part_b).expect("append torn_part_b");
        f.sync_all().expect("sync");
    }
    let v2 = SpillSinkView {
        suspect_episodes: v1.suspect_episodes + 1,
        now_unix_secs: v1.now_unix_secs + SPILL_LIVE_FILE_QUIET_SECS * 2,
        ..v1
    };
    let out2 = replay_spill_dir(&dir, &url, &client, &v2).await;
    server.abort();

    assert_eq!(
        out2.lines_set_aside, 1,
        "F12: fresh suffix past resend_through MUST be quarantined and counted"
    );
    let rej_after_2 = std::fs::read(&rej_path).expect("rejected-lines after round 2");
    let expected = format!(
        "{}\n{}\n",
        std::str::from_utf8(torn_part_a).unwrap(),
        std::str::from_utf8(torn_part_b).unwrap()
    );
    assert_eq!(
        rej_after_2,
        expected.as_bytes(),
        "F12: must skip [window_at..resend_through] (no duplicate torn_part_a) and quarantine ONLY [resend_through..to] (torn_part_b)"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn f12_depth_spill_frame_corrupt_tail_spanning_resend_through_quarantines_only_fresh_suffix()
{
    let dir = fresh_temp_dir("f12-depth-torn");
    let path = dir.join("depth-dhan-1.dspl");
    let rec1 = b"market_depth,segment=NSE_EQ,feed=dhan security_id=7i 1780046400000000000\n";
    let corrupt_a = b"CORRUPT_AAA_";
    let corrupt_b = b"CORRUPT_BBB_FRESH";
    {
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .expect("open depth spill");
        append_framed_records(&mut f, rec1, ILP_VERSION_1).expect("write record 1");
        f.write_all(corrupt_a).expect("write corrupt_a");
    }

    let (url, server) = spawn_mock_ilp_server(|_| 204).await;
    let client = build_probe_client(10).expect("client");

    // Round 1: replays rec1, sets aside corrupt_a into `<file>.corrupt-bytes`.
    let v1 = closed_view();
    let _out1 = replay_framed_spill_dir(&dir, &url, &client, &v1).await;
    let corrupt_path = dir
        .join(QUARANTINE_DIR)
        .join(format!("depth-dhan-1.dspl{CORRUPT_BYTES_SUFFIX}"));
    assert_eq!(
        std::fs::read(&corrupt_path).expect("corrupt-bytes round 1"),
        corrupt_a
    );

    // Append corrupt_b past resend_through and trigger suspicion rewind.
    {
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .expect("append corrupt_b");
        f.write_all(corrupt_b).expect("write corrupt_b");
    }
    let v2 = SpillSinkView {
        suspect_episodes: v1.suspect_episodes + 1,
        now_unix_secs: v1.now_unix_secs + SPILL_LIVE_FILE_QUIET_SECS * 2,
        ..v1
    };
    let _out2 = replay_framed_spill_dir(&dir, &url, &client, &v2).await;
    server.abort();

    let mut expected = Vec::new();
    expected.extend_from_slice(corrupt_a);
    expected.extend_from_slice(corrupt_b);
    assert_eq!(
        std::fs::read(&corrupt_path).expect("corrupt-bytes round 2"),
        expected,
        "F12: framed depth rewind must skip corrupt_a (below resend_through) and append ONLY corrupt_b (above resend_through)"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ============================================================================
// [F14] raw_frame_fetch 0-byte gunzip & strategy_recipe_fetch "." rejection
// ============================================================================

#[test]
fn f14_gunzip_to_rejects_zero_byte_input_before_multigzdecoder() {
    let dir = fresh_temp_dir("f14-zero-gz");
    let gz = dir.join("empty.wal.gz");
    let dst = dir.join("empty.wal");
    std::fs::write(&gz, b"").expect("create 0-byte gz");

    let err = gunzip_to(&gz, &dst).expect_err("0-byte .gz must be rejected");
    assert!(
        err.to_string().contains("0-byte"),
        "error should explain 0-byte rejection: {err}"
    );
    assert!(!dst.exists(), "dst must not be created on 0-byte input");
    let leftovers: Vec<_> = std::fs::read_dir(&dir)
        .expect("read dir")
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "zero .tmp files may remain");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn f14_plan_download_rejects_dot_backslash_and_traversal_strategy_names() {
    for bad in ["", ".", "..", "a/b", "a\\b", "../escape", "foo..bar"] {
        assert!(
            plan_download(&[], bad, "2026-12-19").is_err(),
            "strategy name {bad:?} must be rejected by plan_download"
        );
    }
    let ok = plan_download(&[], "alpha_v1", "2026-12-19").expect("valid strategy name succeeds");
    assert_eq!(ok.version, None);
    assert!(ok.files.is_empty());
}

// ============================================================================
// [F08][F16] seal_writer_task staging / archive / refused durability & rollback
// ============================================================================

struct CountingSealSink {
    flushed: usize,
    fail_append: bool,
}

impl SealSink for CountingSealSink {
    fn append_seal(&mut self, _seal: &BufferedSeal) -> anyhow::Result<()> {
        if self.fail_append {
            anyhow::bail!("simulated permanent seal refusal");
        }
        Ok(())
    }
    fn flush(&mut self) -> anyhow::Result<()> {
        self.flushed += 1;
        Ok(())
    }
    fn discard_pending(&mut self) {}
}

fn sample_seal(sec_id: u64) -> BufferedSeal {
    let mut state = LiveCandleState::empty();
    state.bucket_start_ist_secs = 34_200;
    state.open = 100.0;
    state.high = 105.0;
    state.low = 99.0;
    state.close = 102.0;
    state.volume = 500;
    BufferedSeal::new(sec_id, 0, TfIndex::M1, state, Feed::Dhan)
}

#[test]
fn f16_seal_staging_archive_and_refused_renames_sync_directories_and_preserve_files() {
    // 1. Source verification: all staging & archive/refused rename functions
    //    call `seal_spill::sync_directory` on both destination and source dirs.
    let src = include_str!("../src/seal_writer_task.rs");
    let prod = src.split("#[cfg(test)]\nmod tests").next().unwrap_or("");
    assert!(
        prod.matches("crate::seal_spill::sync_directory(").count() >= 6,
        "F16: stage_pending_files (2), archive_staged (2), and stage_live_spill_files (2) must sync both parent dirs"
    );

    // 2. End-to-end boot drain stages into replaying/ and archives cleanly.
    let dir = fresh_temp_dir("f16-seal-sync");
    let spill_dir = dir.join("spill");
    let dlq_dir = dir.join("dlq");
    std::fs::create_dir_all(&dlq_dir).expect("mkdir dlq");
    let spill = SealSpillWriter::with_spill_dir_for_test(spill_dir.clone());
    let seal = SerializedSeal::from(&sample_seal(101));
    assert!(spill.append_seal(&seal, 1_780_000_000).is_ok());

    let mut sink = CountingSealSink {
        flushed: 0,
        fail_append: false,
    };
    let mut replay = MidSessionReplay::default();
    let outcome =
        drain_recovered_seals_for_replay(&mut sink, &spill_dir, &dlq_dir, 64, &mut replay);
    assert_eq!(outcome.files_staged, 1);
    assert_eq!(outcome.files_archived, 1);
    assert_eq!(outcome.seals_reingested, 1);
    assert!(spill_dir.join(SEAL_REPLAYING_SUBDIR).exists());
    assert!(spill_dir.join(SEAL_ARCHIVE_SUBDIR).exists());
    assert!(
        !spill_dir.join(SEAL_REFUSED_SUBDIR).exists(),
        "clean drain moves to archive/, not refused/"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_counts_as_order_chain_loss_boundary_all_audit_tables() {
    use tickvault_storage::audit_spill::AuditSpillTable;

    assert!(AuditSpillTable::OrderAudit.counts_as_order_chain_loss());
    assert!(AuditSpillTable::PnlAudit.counts_as_order_chain_loss());
    assert!(AuditSpillTable::OrderLegPnl.counts_as_order_chain_loss());
    assert!(AuditSpillTable::LiveOrderEvents.counts_as_order_chain_loss());
    assert!(AuditSpillTable::TickConservationAudit.counts_as_order_chain_loss());
    assert!(
        !AuditSpillTable::CasSessionAudit.counts_as_order_chain_loss(),
        "CAS audit must never increment order-side SEBI chain-loss counters"
    );
    // 2026-12-24: the broker push records are the broker's words, not our chain.
    assert!(!AuditSpillTable::OrderUpdateEvents.counts_as_order_chain_loss());
    assert!(!AuditSpillTable::PositionUpdateEvents.counts_as_order_chain_loss());
    // Nor are the socket records.
    assert!(!AuditSpillTable::WsEventAudit.counts_as_order_chain_loss());
    assert!(!AuditSpillTable::FeedGapAudit.counts_as_order_chain_loss());
    assert!(!AuditSpillTable::TokenEventAudit.counts_as_order_chain_loss());
    let order_tables = AuditSpillTable::ALL
        .iter()
        .filter(|t| t.counts_as_order_chain_loss())
        .count();
    assert_eq!(order_tables, AuditSpillTable::ALL.len() - 6);
}

/// `/api/debug/spill/status` keeps its own list of audit folders; a table
/// missing from it would hide its waiting files.
#[test]
fn test_the_debug_spill_status_lists_every_audit_spill_table() {
    use tickvault_storage::audit_spill::AuditSpillTable;

    let debug =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../api/src/handlers/debug.rs");
    let src = std::fs::read_to_string(debug).expect("debug.rs");
    let list = src
        .split("const AUDIT_SPILL_TABLES: &[&str] = &[")
        .nth(1)
        .and_then(|rest| rest.split("];").next())
        .expect("the audit folder list");
    for table in AuditSpillTable::ALL {
        let name = format!("\"{}\"", table.table_name());
        assert!(list.contains(&name), "{name} is missing from debug.rs");
    }
    assert_eq!(list.matches(',').count(), AuditSpillTable::ALL.len());
}
