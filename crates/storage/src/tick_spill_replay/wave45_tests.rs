//! Wave 45 hardening and coverage-lift tests for `tick_spill_replay`.

use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn w45_temp_dir(tag: &str) -> PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("tv-w45-replay-{tag}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create wave45 temp dir");
    dir
}

fn w45_view() -> SpillSinkView {
    SpillSinkView {
        ensured_tables: crate::ilp_table_gate::EnsuredTables::ALL,
        suspect: false,
        live: false,
        clean_probes: 10,
        suspect_episodes: 0,
        episode_start: None,
        now_unix_secs: 1_796_900_000,
        mono_secs: 10_000,
        market_data_floor_unix_nanos: None,
    }
}

fn w45_confirmed(v: &SpillSinkView) -> SpillSinkView {
    SpillSinkView {
        clean_probes: v.clean_probes + SPILL_EMPTY_CONFIRM_PROBES,
        mono_secs: v.mono_secs + crate::wal_applied_watermark::WATERMARK_DURABILITY_LAG_SECS,
        ..*v
    }
}

/// Minimal HTTP/1.1 mock QuestDB server that reads the full request body and
/// dispatches each POST body to `decide(body) -> status_code`.
async fn spawn_body_router<F>(decide: F) -> (String, tokio::task::JoinHandle<()>)
where
    F: Fn(&[u8]) -> u16 + Send + Sync + 'static,
{
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock questdb");
    let addr = listener.local_addr().expect("local_addr");
    let decide = std::sync::Arc::new(decide);
    let handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let decide = std::sync::Arc::clone(&decide);
            tokio::spawn(async move {
                let mut raw = Vec::new();
                let mut tmp = [0u8; 4096];
                let header_end = loop {
                    match stream.read(&mut tmp).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => {
                            raw.extend_from_slice(&tmp[..n]);
                            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                                break pos + 4;
                            }
                        }
                    }
                };
                let headers = String::from_utf8_lossy(&raw[..header_end]);
                let content_len: usize = headers
                    .lines()
                    .find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                while raw.len().saturating_sub(header_end) < content_len {
                    match stream.read(&mut tmp).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => raw.extend_from_slice(&tmp[..n]),
                    }
                }
                let body = &raw[header_end..raw.len().min(header_end + content_len)];
                let status = decide(body);
                let reason = match status {
                    204 => "No Content",
                    400 => "Bad Request",
                    503 => "Service Unavailable",
                    _ => "OK",
                };
                let resp = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (format!("http://{addr}/write"), handle)
}

#[test]
fn test_wave45_open_regular_spill_for_read_and_quarantine_fail_closed() {
    let dir = w45_temp_dir("open-and-quarantine");
    let regular = dir.join("ticks-dhan-2026122709.ilp");
    std::fs::write(&regular, b"ticks,sym=A p=1i 1\n").expect("write regular");

    // Regular file opens cleanly.
    assert!(open_regular_spill_for_read(&regular).is_ok());

    // Directory is rejected as non-regular.
    let subdir = dir.join("sub");
    std::fs::create_dir_all(&subdir).expect("mkdir");
    let dir_err = open_regular_spill_for_read(&subdir).expect_err("dir must fail");
    assert_eq!(dir_err.kind(), std::io::ErrorKind::InvalidInput);

    // free_quarantine_path fails closed on NotADirectory (file occupying quarantine path).
    let file_as_dir = dir.join("not-a-dir");
    std::fs::write(&file_as_dir, b"x").expect("write file_as_dir");
    assert!(
        free_quarantine_path(&file_as_dir, std::ffi::OsStr::new("ticks.ilp")).is_err(),
        "non-NotFound symlink_metadata error must fail closed"
    );

    // quarantine_spill_file preserves existing quarantined files and dangling symlinks.
    let quarantine = dir.join(QUARANTINE_DIR);
    std::fs::create_dir_all(&quarantine).expect("mkdir quarantine");
    std::fs::write(quarantine.join("ticks-dhan-2026122709.ilp"), b"existing").expect("existing");
    #[cfg(unix)]
    {
        let dangling = quarantine.join("ticks-dhan-2026122709.ilp.1");
        std::os::unix::fs::symlink(dir.join("nowhere"), &dangling).expect("dangling");
    }
    let moved = quarantine_spill_file(&dir, &regular).expect("quarantine move");
    #[cfg(unix)]
    assert_eq!(
        moved.file_name().and_then(|s| s.to_str()),
        Some("ticks-dhan-2026122709.ilp.2")
    );
    assert_eq!(
        std::fs::read(quarantine.join("ticks-dhan-2026122709.ilp")).expect("existing intact"),
        b"existing"
    );
    assert_eq!(
        std::fs::read(&moved).expect("moved intact"),
        b"ticks,sym=A p=1i 1\n"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        // Symlink rejected by O_NOFOLLOW.
        let sym = dir.join("ticks-dhan-2026122710.ilp");
        std::os::unix::fs::symlink(&moved, &sym).expect("symlink");
        assert!(open_regular_spill_for_read(&sym).is_err());

        // FIFO rejected non-blockingly by O_NONBLOCK + is_file().
        let fifo = dir.join("ticks-dhan-2026122711.ilp");
        crate::test_fifo::create_fifo(&fifo).expect("create fifo");
        let fifo_err = open_regular_spill_for_read(&fifo).expect_err("FIFO must fail");
        assert_eq!(fifo_err.kind(), std::io::ErrorKind::InvalidInput);

        // PermissionDenied on quarantine dir must fail closed (not report slot free).
        let locked_q = dir.join("locked-quarantine");
        std::fs::create_dir_all(&locked_q).expect("mkdir locked");
        std::fs::set_permissions(&locked_q, std::fs::Permissions::from_mode(0o000))
            .expect("chmod 000");
        let probe = free_quarantine_path(&locked_q, std::ffi::OsStr::new("a.ilp"));
        std::fs::set_permissions(&locked_q, std::fs::Permissions::from_mode(0o700))
            .expect("restore chmod");
        // Non-root users get PermissionDenied (root bypasses DAC mode bits).
        if let Err(err) = probe {
            assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        }
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn test_wave45_cas_zero_accepted_does_not_reset_streak_and_sibling_continues() {
    let _guard = CAS_STREAK_TEST_LOCK.lock().await;
    reset_cas_held_quarantine_streak();

    let dir = w45_temp_dir("cas-streak-zero-accepted");
    let client = crate::http_client::build_probe_client(10).expect("client");

    // 1. Unensured CasSnapshots short-circuits before opening the file.
    let unensured_cas = dir.join("held-cas_snapshots-dhan-2026122701.ilp");
    std::fs::write(
        &unensured_cas,
        b"cas_snapshots,feed=dhan security_id=1i 1796900000000000000\n",
    )
    .expect("write unensured");
    let mut unensured_view = w45_view();
    unensured_view.ensured_tables =
        crate::ilp_table_gate::EnsuredTables::NONE.with(crate::ilp_table_gate::GatedTable::Ticks);
    let out_unensured =
        replay_spill_dir(&dir, "http://127.0.0.1:9/write", &client, &unensured_view).await;
    assert_eq!(out_unensured.files_held_table_not_ensured, 1);
    let _ = std::fs::remove_file(&unensured_cas);

    // 2. Drive CAS held quarantine streak to REPLAY_QUARANTINE_STREAK_STOP (3 files)
    //    plus 2 extra CAS files (lookahead probe + stopped skip) alongside a healthy sibling
    //    ticks file that MUST keep draining!
    for i in 1..=5 {
        let cas_path = dir.join(format!("held-cas_snapshots-dhan-202612270{i}.ilp"));
        let mut body = Vec::new();
        for n in 0..=REPLAY_MAX_REJECTED_LINES_PER_CHUNK {
            body.extend_from_slice(
                format!("cas_snapshots,feed=dhan bad=1i seq={n}i 1796900000000000000\n").as_bytes(),
            );
        }
        std::fs::write(&cas_path, &body).expect("write bad cas");
    }
    let sibling = dir.join("ticks-dhan-2026122709.ilp");
    let sibling_line = b"ticks,segment=NSE_EQ,feed=dhan security_id=99i 1796900000000000000\n";
    std::fs::write(&sibling, sibling_line).expect("write sibling");

    let (url, server) = spawn_body_router(|body| {
        if body.windows(b"bad=1i".len()).any(|w| w == b"bad=1i") {
            400
        } else {
            204
        }
    })
    .await;

    let view = w45_view();
    let out = replay_spill_dir(&dir, &url, &client, &view).await;
    assert!(
        cas_held_quarantine_streak_stopped_for(400),
        "3 refused CAS files must trip the CAS quarantine streak"
    );
    assert_eq!(
        out.bytes_replayed,
        sibling_line.len() as u64,
        "sibling tick spill file must continue draining when CAS streak stops"
    );
    // Clean up remaining CAS files before zero-accepted streak-reset checks.
    for i in 1..=5 {
        let p = dir.join(format!("held-cas_snapshots-dhan-202612270{i}.ilp"));
        let _ = std::fs::remove_file(&p);
    }
    let _ = std::fs::remove_file(&sibling);

    // 3. Zero-accepted CAS file (all lines below market-data floor -> accepted > 0,
    //    refused_bytes == accepted, 0 rows accepted by QuestDB) MUST NOT reset CAS streak!
    let below_floor_cas = dir.join("held-cas_snapshots-dhan-2026122710.ilp");
    std::fs::write(
        &below_floor_cas,
        b"cas_snapshots,feed=dhan security_id=2i 1700000000000000000\n",
    )
    .expect("write below-floor cas");
    let mut floor_view = w45_view();
    floor_view.market_data_floor_unix_nanos = Some(1_790_000_000_000_000_000);
    let _ = replay_spill_dir(&dir, &url, &client, &floor_view).await;
    assert!(
        cas_held_quarantine_streak_stopped_for(400),
        "Wave 45: all-below-floor CAS file with 0 accepted rows must NOT reset CAS streak"
    );
    let _ = std::fs::remove_file(&below_floor_cas);

    // 4. Isolated CAS chunk where resume_from > 0 allows LineIsolation::Isolated with
    //    ALL sent bytes rejected (chunk_accepted_bytes == 0) MUST NOT reset CAS streak!
    let all_rejected_cas = dir.join("held-cas_snapshots-dhan-2026122711.ilp");
    let prefix = b"cas_snapshots,feed=dhan security_id=3i 1796900000000000000\n";
    let bad_tail = b"cas_snapshots,feed=dhan bad=1i 1796900000000000000\n";
    let mut content = Vec::new();
    content.extend_from_slice(prefix);
    content.extend_from_slice(bad_tail);
    std::fs::write(&all_rejected_cas, &content).expect("write all-rejected cas");
    record_resume_offset(&all_rejected_cas, prefix.len() as u64);
    let _ = replay_spill_dir(&dir, &url, &client, &view).await;
    assert!(
        cas_held_quarantine_streak_stopped_for(400),
        "Wave 45: isolated CAS chunk with 0 accepted bytes must NOT reset CAS streak"
    );
    forget_resume_offset(&all_rejected_cas);
    let _ = std::fs::remove_file(&all_rejected_cas);

    // 5. Real accepted CAS row (204) DOES reset the CAS streak.
    let good_cas = dir.join("held-cas_snapshots-dhan-2026122712.ilp");
    let good_line = b"cas_snapshots,feed=dhan security_id=4i 1796900000000000000\n";
    std::fs::write(&good_cas, good_line).expect("write good cas");
    let out_good = replay_spill_dir(&dir, &url, &client, &view).await;
    assert_eq!(out_good.bytes_replayed, good_line.len() as u64);
    assert!(
        !cas_held_quarantine_streak_stopped_for(400),
        "real 204 accepted CAS row must reset CAS streak"
    );

    server.abort();
    reset_cas_held_quarantine_streak();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn test_wave45_pending_quarantine_byte_credit_accounting_no_drift() {
    let _guard = CAS_STREAK_TEST_LOCK.lock().await;
    reset_cas_held_quarantine_streak();

    let dir = w45_temp_dir("pending-quarantine-credit");
    let client = crate::http_client::build_probe_client(10).expect("client");
    let (url, server) = spawn_body_router(|body| {
        if body.windows(b"poison".len()).any(|w| w == b"poison") {
            400
        } else {
            204
        }
    })
    .await;

    // Build a CAS file whose chunk 1 is accepted (204) and chunk 2 is refused whole (400).
    let cas_file = dir.join("held-cas_snapshots-dhan-2026122715.ilp");
    let mut body: Vec<u8> = Vec::with_capacity(REPLAY_MAX_CHUNK_BYTES + 1024);
    let mut sid: u64 = 0;
    loop {
        sid += 1;
        let line = format!("cas_snapshots,feed=dhan security_id={sid}i 1796900000000000000\n");
        if body.len() + line.len() > REPLAY_MAX_CHUNK_BYTES - 64 {
            break;
        }
        body.extend_from_slice(line.as_bytes());
    }
    let chunk1_len = body.len() as u64;
    body.extend_from_slice(
        format!(
            "cas_snapshots,feed=dhan poison={} 1796900000000000000\n",
            "x".repeat(256)
        )
        .as_bytes(),
    );
    for n in 0..=REPLAY_MAX_REJECTED_LINES_PER_CHUNK {
        body.extend_from_slice(
            format!("cas_snapshots,feed=dhan poison={n}i 1796900000000000000\n").as_bytes(),
        );
    }
    std::fs::write(&cas_file, &body).expect("write two-chunk cas");

    let view1 = w45_view();
    let out1 = replay_spill_dir(&dir, &url, &client, &view1).await;
    assert_eq!(out1.files_awaiting_confirm, 1);
    assert_eq!(out1.bytes_replayed, 0);
    assert!(pending_quarantine_for(&cas_file).is_some());

    // Case A: trip the CAS 400 streak before Round 2 confirms. Round 2 enters
    // `if still_refused`, clears PendingQuarantine, and MUST still credit chunk1_len!
    for _ in 0..REPLAY_QUARANTINE_STREAK_STOP {
        let _ = record_cas_held_quarantine_streak(400);
    }
    let view2 = w45_confirmed(&view1);
    let out2 = replay_spill_dir(&dir, &url, &client, &view2).await;
    assert_eq!(
        out2.bytes_replayed, chunk1_len,
        "Wave 45: still_refused fallthrough must credit pq.landed_this_round before clearing PendingQuarantine"
    );
    assert!(pending_quarantine_for(&cas_file).is_none());
    forget_resume_offset(&cas_file);
    let _ = std::fs::remove_file(&cas_file);

    // Case B: reset_cas_held_quarantine_streak preserves pq.landed_this_round in
    // uncredited_landed_bytes, drained once confirmed (0 while suspect, 0 on rewind).
    let carried = dir.join("held-cas_snapshots-dhan-2026122716.ilp");
    set_pending_quarantine(
        &carried,
        PendingQuarantine {
            reason: DeferredQuarantineReason::Refused { status: 400 },
            resume_from: 0,
            accepted_this_round: 256,
            landed_this_round: 256,
            file_len_at_start: 512,
        },
    );
    // Double set_pending_quarantine accumulates landed_this_round rather than clobbering.
    set_pending_quarantine(
        &carried,
        PendingQuarantine {
            reason: DeferredQuarantineReason::Refused { status: 400 },
            resume_from: 256,
            accepted_this_round: 128,
            landed_this_round: 128,
            file_len_at_start: 512,
        },
    );
    reset_cas_held_quarantine_streak();
    assert!(pending_quarantine_for(&carried).is_none());
    let mut suspect_view = w45_view();
    suspect_view.suspect = true;
    assert_eq!(
        take_confirmed_uncredited_landed_bytes(&carried, &suspect_view),
        0
    );
    assert_eq!(
        take_confirmed_uncredited_landed_bytes(&carried, &view2),
        384
    );
    assert_eq!(
        take_confirmed_uncredited_landed_bytes(&carried, &view2),
        0,
        "uncredited landed bytes must be credited at most once"
    );

    // Case C: suspicion rewind zeroes uncredited_landed_bytes.
    for _ in 0..REPLAY_QUARANTINE_STREAK_STOP {
        let _ = record_cas_held_quarantine_streak(400);
    }
    set_pending_quarantine(
        &carried,
        PendingQuarantine {
            reason: DeferredQuarantineReason::Refused { status: 400 },
            resume_from: 0,
            accepted_this_round: 100,
            landed_this_round: 100,
            file_len_at_start: 200,
        },
    );
    reset_cas_held_quarantine_streak();
    rewind_unconfirmed_to(&carried, 0, 100, "ticks");
    assert_eq!(
        take_confirmed_uncredited_landed_bytes(&carried, &view2),
        0,
        "rewind must clear uncredited_landed_bytes so re-sent bytes are not double-counted"
    );
    forget_resume_offset(&carried);

    server.abort();
    reset_cas_held_quarantine_streak();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_wave45_aged_undated_and_cold_helper_coverage() {
    let dir = w45_temp_dir("aged-and-helpers");
    let view = w45_view();

    // Aged file (hour 100, far older than now_unix_secs) and undated non-empty file are moved;
    // undated 0-byte file stays put.
    let aged = dir.join("ticks-dhan-100.ilp");
    std::fs::write(&aged, b"ticks,sym=A p=1i 1\n").expect("write aged");
    let undated = dir.join("stray-no-hour.ilp");
    std::fs::write(&undated, b"ticks,sym=B p=2i 2\n").expect("write undated");
    let undated_empty = dir.join("stray-empty.ilp");
    std::fs::write(&undated_empty, b"").expect("write empty");

    // Touch mtime to the past isn't needed for undated; aged checks closed_and_quiet (mtime age),
    // so undated definitely moves and aged tests the quiet check cleanly.
    let moved = set_aside_aged_spill_files(&dir, 3_600, &view);
    assert!(moved >= 1, "non-empty undated spill file must be set aside");
    assert!(!undated.exists());
    assert!(undated_empty.exists());

    // Cold helper coverage.
    register_replay_baseline();
    assert_eq!(write_url("127.0.0.1", 9000), "http://127.0.0.1:9000/write");
    assert!(is_permanent_refusal(400));
    assert!(!is_permanent_refusal(429));
    assert!(!is_permanent_refusal(503));
    assert!(is_depth_spill_dir(Path::new("/var/data/spill/depth")));
    assert!(!is_depth_spill_dir(Path::new("/var/data/spill/ticks")));
    assert_eq!(
        replay_policy_for_dir(Path::new("/var/data/spill/depth")).hold,
        ReplayHold::InSession
    );
    assert!(spill_max_bytes_for_dir(Path::new("/var/data/spill/depth")) > 0);
    assert!(is_cas_line(b"cas_snapshots,feed=dhan a=1 1\n"));
    assert!(!is_cas_line(b"ticks,feed=dhan a=1 1\n"));
    assert!(is_feed_aux_line(b"feed_aux_packets,feed=dhan a=1 1\n"));
    assert!(is_tick_quotes_line(b"tick_quotes,feed=dhan a=1 1\n"));
    assert!(plausible_line_timestamp(b"ticks,a=1 v=1i 1796900000000000000\n").is_some());
    assert!(plausible_line_timestamp(b"ticks,a=1 v=1i\n").is_none());

    let mut streak = QuarantineStreak::default();
    assert_eq!(streak.count(), 0);
    assert!(!streak.stopped_for(400));
    assert!(!streak.record(400));
    assert!(!streak.record(422));
    assert_eq!(streak.count(), 1);
    assert!(!streak.record(422));
    assert!(streak.record(422));
    assert!(streak.stopped_for(422));
    streak.reset();
    assert_eq!(streak.count(), 0);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_wave50_rollback_side_file_appends_fifo_and_commit_unensured_rollback() {
    use crate::ilp_table_gate::GatedTable;

    let dir = w45_temp_dir("rollback-fifo-commit");

    // 1. `rollback_side_file_appends` on `prev_len == 0` in depth spill dir AND `depth/quarantine/`.
    let depth_dir = dir.join("depth");
    let depth_quarantine = depth_dir.join(QUARANTINE_DIR);
    std::fs::create_dir_all(&depth_quarantine).expect("mkdir depth/quarantine");
    let depth_file = depth_dir.join("held-market_depth-replay-dhan-1.ilp");
    let depth_q_file = depth_quarantine.join("depth-dhan-1.ilp.rejected-lines");
    std::fs::write(&depth_file, b"market_depth x=1i 1\n").expect("write depth file");
    std::fs::write(&depth_q_file, b"market_depth x=2i 2\n").expect("write depth quarantine file");
    rollback_side_file_appends(&[
        (depth_file.clone(), 0, true),
        (depth_q_file.clone(), 0, true),
    ]);
    assert!(
        !depth_file.exists(),
        "rollback with prev_len == 0 & newly_created must unlink depth spill file"
    );
    assert!(
        !depth_q_file.exists(),
        "rollback with prev_len == 0 & newly_created must unlink depth quarantine file"
    );

    // 2. `set_aside_lines_with_suffix_tracked` against Unix FIFO fails closed without blocking.
    #[cfg(unix)]
    {
        let fifo_root = dir.join("fifo_reject");
        let fifo_q = fifo_root.join(QUARANTINE_DIR);
        std::fs::create_dir_all(&fifo_q).expect("mkdir fifo quarantine");
        let spill_path = fifo_root.join("ticks-dhan-99.ilp");
        let fifo_target = fifo_q.join("ticks-dhan-99.ilp.rejected-lines");
        crate::test_fifo::create_fifo(&fifo_target).expect("create quarantine fifo");
        let chunk = b"ticks,feed=dhan security_id=1i 1796900000000000000\n";
        let err = set_aside_lines_with_suffix_tracked(
            &fifo_root,
            &spill_path,
            chunk,
            std::slice::from_ref(&(0..chunk.len())),
            ".rejected-lines",
        )
        .expect_err("set_aside_lines_with_suffix_tracked must reject FIFO target");
        assert!(err.to_string().contains("not a regular file"));
    }

    // 3. `commit_unensured_split_tracked` rolls back the 1st target when the 2nd target
    //    is a directory (or symlink on Unix).
    let split_dir = dir.join("split_rollback");
    std::fs::create_dir_all(&split_dir).expect("mkdir split_rollback");
    let rest = "dhan-1.ilp";
    let first_target = split_dir.join(format!(
        "{}-replay-{rest}",
        crate::tick_persistence::held_spill_prefix(GatedTable::TickQuotes)
    ));
    let second_target = split_dir.join(format!(
        "{}-replay-{rest}",
        crate::tick_persistence::held_spill_prefix(GatedTable::FeedAuxPackets)
    ));
    std::fs::create_dir_all(&second_target).expect("block 2nd target with directory");

    let moved = vec![
        (
            GatedTable::TickQuotes,
            b"tick_quotes,feed=dhan security_id=1i 1796900000000000000\n".to_vec(),
        ),
        (
            GatedTable::FeedAuxPackets,
            b"feed_aux_packets,feed=dhan security_id=1i 1796900000000000000\n".to_vec(),
        ),
    ];
    let err = commit_unensured_split_tracked(&split_dir, rest, &moved)
        .expect_err("2nd target directory must abort commit_unensured_split_tracked");
    assert!(err.to_string().contains("not a regular file"));
    assert!(
        !first_target.exists(),
        "1st committed side-file must be unlinked by rollback when 2nd target fails"
    );

    #[cfg(unix)]
    {
        let sym_dir = dir.join("split_symlink");
        std::fs::create_dir_all(&sym_dir).expect("mkdir split_symlink");
        let decoy = sym_dir.join("decoy.txt");
        std::fs::write(&decoy, b"decoy").expect("write decoy");
        let first_sym = sym_dir.join(format!(
            "{}-replay-{rest}",
            crate::tick_persistence::held_spill_prefix(GatedTable::TickQuotes)
        ));
        let second_sym = sym_dir.join(format!(
            "{}-replay-{rest}",
            crate::tick_persistence::held_spill_prefix(GatedTable::FeedAuxPackets)
        ));
        std::os::unix::fs::symlink(&decoy, &second_sym).expect("symlink 2nd target");
        assert!(commit_unensured_split_tracked(&sym_dir, rest, &moved).is_err());
        assert!(
            !first_sym.exists(),
            "1st committed side-file must be rolled back when 2nd target is a symlink"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}
