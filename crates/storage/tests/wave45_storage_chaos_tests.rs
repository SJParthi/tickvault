//! Wave-45 Lane W45-2 chaos & hardening integration regression suite.
//!
//! Exercises the public storage and `ingest_shed` APIs end-to-end without a
//! live QuestDB instance or `unsafe`:
//! - `test_wave45_seal_writer_and_tick_spill_replay_margin_lift_and_cas_streak`:
//!   `O_NOFOLLOW | O_NONBLOCK` + regular-file verification on `SealSpillWriter`,
//!   `SealDlqWriter`, `drain_recovered_seals`, and `replay_spill_dir`;
//!   `RENAME_NOREPLACE` collision-safe archiving in `seal_writer_task`;
//!   CAS held-file zero-accepted refusal streak preservation alongside healthy
//!   sibling tick spill files.
//! - `test_wave45_wal_watermark_cas_dlq_audit_spill_and_ingest_shed_mutant_kills`:
//!   Boot-safety `O_NOFOLLOW | O_NONBLOCK` + byte-cap rejection on
//!   `AppliedSnapshot::load` and `UnappliedRangesFile::load` (symlink, FIFO,
//!   directory, oversized corrupt file); QuestDB HTTP 200 JSON `"error"`
//!   envelope rejection in `ensure_cas_snapshots_table`; `cas_dlq` symlink
//!   refusal; `audit_spill` `O_NOFOLLOW | O_NONBLOCK` FIFO/symlink refusal and
//!   `RENAME_NOREPLACE` quarantine collision safety; and exact-boundary L967
//!   mutant-kill checks on `decide_shed_level_all_signals_tracked`.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use tickvault_common::config::QuestDbConfig;
use tickvault_common::constants::MARKET_DEPTH_LEVELS;
use tickvault_common::feed::Feed;
use tickvault_common::ingest_shed::{
    MAX_PLAUSIBLE_BURN_BYTES_PER_SEC, MIN_BURN_OBSERVATION_SECS, ShedLevel, ShedSignalState,
    decide_shed_level_all_signals_tracked,
};
use tickvault_common::tick_types::MarketDepthLevel;

use tickvault_storage::audit_spill::{AuditSpillTable, drain_audit_spill_dir};
use tickvault_storage::cas_dlq::{pending_cas_dlq_files, rescue_cas_stock_to_dlq};
use tickvault_storage::cas_persistence::{CasStockRow, ensure_cas_snapshots_table};
use tickvault_storage::http_client::build_probe_client;
use tickvault_storage::ilp_table_gate::EnsuredTables;
use tickvault_storage::seal_dlq::{SealDlqRecord, SealDlqWriter};
use tickvault_storage::seal_spill::{SealSpillWriter, SerializedSeal};
use tickvault_storage::seal_writer_task::{
    SEAL_ARCHIVE_SUBDIR, SEAL_REPLAYING_SUBDIR, SealSink, drain_recovered_seals,
};
use tickvault_storage::tick_spill_replay::{
    QUARANTINE_DIR, QuarantineStreak, REPLAY_MAX_REJECTED_LINES_PER_CHUNK,
    REPLAY_QUARANTINE_STREAK_STOP, SpillSinkView, list_spill_files, replay_spill_dir,
};
use tickvault_storage::wal_applied_watermark::{
    APPLIED_WATERMARK_FILE, APPLIED_WATERMARK_LEN, AppliedSnapshot,
};
use tickvault_storage::wal_unapplied_ranges::{
    UNAPPLIED_RANGES_FILE, UNAPPLIED_RANGES_LEN, UnappliedRangesFile,
};
use tickvault_trading::candles::BufferedSeal;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Fixed deterministic instant (2026-12-10 15:03:20 IST, inside regular NSE
/// capture hours).
const FIXED_UNIX_SECS: i64 = 1_796_900_000;
/// Real IST-epoch bucket start (09:15:00 IST on a real trading date, inside the
/// plausible-epoch band).
const CANDLE_FIXTURE_BUCKET_BASE: u32 = 1_716_023_700;

static NEXT_DIR_ID: AtomicUsize = AtomicUsize::new(1);

fn unique_temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = NEXT_DIR_ID.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "tv-wave45-{tag}-{}-{nanos}-{seq}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create wave45 temp dir");
    dir
}

fn sample_serialized_seal(security_id: u64, bucket: u32) -> SerializedSeal {
    SerializedSeal {
        security_id,
        exchange_segment_code: 1,
        tf_ordinal: 0,
        feed: Feed::Dhan,
        bucket_start_ist_secs: bucket,
        tick_count: 42,
        volume: 10_000,
        bucket_start_cumulative: 50_000,
        oi: 1_250,
        open: 100.5,
        high: 102.0,
        low: 99.5,
        close: 101.25,
        close_pct_from_prev_day: 1.25,
        bucket_open_prev_close: 100.0,
        total_buy_qty: 500,
        total_sell_qty: 400,
        open_pct: 0.5,
        change_pct: 1.25,
        open_gap_pct: 0.5,
    }
}

#[derive(Default)]
struct FakeSealSink {
    buffered: usize,
    committed: usize,
}

impl SealSink for FakeSealSink {
    fn append_seal(&mut self, _seal: &BufferedSeal) -> anyhow::Result<()> {
        self.buffered += 1;
        Ok(())
    }

    fn flush(&mut self) -> anyhow::Result<()> {
        self.committed += self.buffered;
        self.buffered = 0;
        Ok(())
    }

    fn discard_pending(&mut self) {
        self.buffered = 0;
    }
}

/// Spawns a local HTTP/1.1 mock server that reads the full request body and
/// replies with `(status_code, response_body)`.
async fn spawn_mock_http_server<F>(decide: F) -> (u16, String, tokio::task::JoinHandle<()>)
where
    F: Fn(&[u8]) -> (u16, String) + Send + Sync + 'static,
{
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock questdb");
    let addr = listener.local_addr().expect("local_addr");
    let decide = Arc::new(decide);
    let handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let decide = Arc::clone(&decide);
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
                let (status, resp_body) = decide(body);
                let reason = match status {
                    200 => "OK",
                    204 => "No Content",
                    400 => "Bad Request",
                    503 => "Service Unavailable",
                    _ => "Error",
                };
                let resp = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (addr.port(), format!("http://{addr}/write"), handle)
}

#[cfg(unix)]
fn create_fifo(path: &std::path::Path) {
    #[cfg(not(target_vendor = "apple"))]
    let res: std::io::Result<()> = rustix::fs::mknodat(
        rustix::fs::CWD,
        path,
        rustix::fs::FileType::Fifo,
        rustix::fs::Mode::from_bits_truncate(0o600),
        0,
    )
    .map_err(std::io::Error::from);

    #[cfg(target_vendor = "apple")]
    let res: std::io::Result<()> = {
        use std::os::unix::ffi::OsStrExt as _;
        std::ffi::CString::new(path.as_os_str().as_bytes())
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidInput, err))
            .and_then(|c_path| {
                // SAFETY: c_path is a valid NUL-terminated CString pointer for the duration of the syscall.
                let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
                if rc == 0 {
                    Ok(())
                } else {
                    Err(std::io::Error::last_os_error())
                }
            })
    };

    assert!(
        res.is_ok(),
        "create_fifo should succeed for {}: {res:?}",
        path.display()
    );
}

#[tokio::test]
async fn test_wave45_seal_writer_and_tick_spill_replay_margin_lift_and_cas_streak() {
    let root = unique_temp_dir("seal-and-replay");

    // 1. SealSpillWriter & SealDlqWriter regular roundtrip + O_NOFOLLOW|O_NONBLOCK refusal.
    let spill_dir = root.join("seal_spill");
    let dlq_dir = root.join("seal_dlq");
    let spill_writer = SealSpillWriter::with_spill_dir_for_test(spill_dir.clone());
    let dlq_writer = SealDlqWriter::with_dlq_dir_for_test(dlq_dir.clone());

    let seal = sample_serialized_seal(1333, CANDLE_FIXTURE_BUCKET_BASE);
    spill_writer
        .append_seal(&seal, FIXED_UNIX_SECS)
        .expect("append regular seal");
    let read_seals = spill_writer
        .read_all(FIXED_UNIX_SECS)
        .expect("read regular seals");
    assert_eq!(read_seals.len(), 1);
    assert_eq!(read_seals[0].security_id, 1333);

    let dlq_seal = sample_serialized_seal(2444, CANDLE_FIXTURE_BUCKET_BASE);
    let dlq_rec = SealDlqRecord::from(&dlq_seal);
    dlq_writer
        .append_record(&dlq_rec, FIXED_UNIX_SECS)
        .expect("append regular dlq record");
    assert!(dlq_writer.sync_written(), "regular dlq sync must succeed");
    let read_dlq = dlq_writer
        .read_all(FIXED_UNIX_SECS)
        .expect("read regular dlq");
    assert_eq!(read_dlq.len(), 1);
    assert_eq!(read_dlq[0].security_id, 2444);

    // 2. seal_writer_task: RENAME_NOREPLACE collision-safe archiving preserves pre-existing archive.
    let spill_file = spill_writer.spill_path(FIXED_UNIX_SECS);
    let spill_name = spill_file
        .file_name()
        .expect("spill filename")
        .to_os_string();
    let archive_dir = spill_dir.join(SEAL_ARCHIVE_SUBDIR);
    fs::create_dir_all(&archive_dir).expect("mkdir archive");
    let colliding_archive = archive_dir.join(&spill_name);
    fs::write(&colliding_archive, b"original-archived-seal-bytes").expect("seed collision");

    let mut sink = FakeSealSink::default();
    let boot_out = drain_recovered_seals(&mut sink, &spill_dir, &dlq_dir, 64);
    assert!(
        boot_out.seals_reingested >= 1,
        "recovered seals must be reingested"
    );
    assert!(
        sink.committed >= 1,
        "FakeSealSink must commit recovered seals"
    );
    assert_eq!(
        fs::read(&colliding_archive).expect("read original archive"),
        b"original-archived-seal-bytes",
        "RENAME_NOREPLACE must preserve pre-existing archive file on collision"
    );
    let archived_count = fs::read_dir(&archive_dir)
        .expect("list archive dir")
        .flatten()
        .count();
    assert!(
        archived_count >= 2,
        "colliding archive rename must allocate a free numbered slot (got {archived_count} entries)"
    );

    #[cfg(unix)]
    {
        // Symlink & FIFO refusal on SealSpillWriter and SealDlqWriter.
        let outside = root.join("outside_secret.txt");
        fs::write(&outside, b"do-not-follow").expect("write outside");

        let sym_spill_dir = root.join("seal_spill_sym");
        fs::create_dir_all(&sym_spill_dir).expect("mkdir sym spill");
        let sym_spill = SealSpillWriter::with_spill_dir_for_test(sym_spill_dir.clone());
        let sym_spill_path = sym_spill.spill_path(FIXED_UNIX_SECS);
        std::os::unix::fs::symlink(&outside, &sym_spill_path).expect("symlink spill");
        assert!(
            sym_spill.append_seal(&seal, FIXED_UNIX_SECS).is_err(),
            "SealSpillWriter::append_seal must refuse symlink"
        );
        assert!(
            sym_spill.read_all(FIXED_UNIX_SECS).is_err(),
            "SealSpillWriter::read_all must refuse symlink"
        );

        let fifo_spill_dir = root.join("seal_spill_fifo");
        fs::create_dir_all(&fifo_spill_dir).expect("mkdir fifo spill");
        let fifo_spill = SealSpillWriter::with_spill_dir_for_test(fifo_spill_dir.clone());
        create_fifo(&fifo_spill.spill_path(FIXED_UNIX_SECS));
        assert!(
            fifo_spill.read_all(FIXED_UNIX_SECS).is_err(),
            "SealSpillWriter::read_all must refuse FIFO without blocking"
        );

        let sym_dlq_dir = root.join("seal_dlq_sym");
        fs::create_dir_all(&sym_dlq_dir).expect("mkdir sym dlq");
        let sym_dlq = SealDlqWriter::with_dlq_dir_for_test(sym_dlq_dir.clone());
        std::os::unix::fs::symlink(&outside, sym_dlq.dlq_path(FIXED_UNIX_SECS))
            .expect("symlink dlq");
        assert!(
            sym_dlq.append_record(&dlq_rec, FIXED_UNIX_SECS).is_err(),
            "SealDlqWriter::append_record must refuse symlink"
        );
        assert!(
            sym_dlq.read_all(FIXED_UNIX_SECS).is_err(),
            "SealDlqWriter::read_all must refuse symlink"
        );

        let fifo_dlq_dir = root.join("seal_dlq_fifo");
        fs::create_dir_all(&fifo_dlq_dir).expect("mkdir fifo dlq");
        let fifo_dlq = SealDlqWriter::with_dlq_dir_for_test(fifo_dlq_dir.clone());
        create_fifo(&fifo_dlq.dlq_path(FIXED_UNIX_SECS));
        assert!(
            fifo_dlq.read_all(FIXED_UNIX_SECS).is_err(),
            "SealDlqWriter::read_all must refuse FIFO without blocking"
        );

        // Staged symlink + FIFO inside seal_writer_task replaying/ must never hang or follow.
        let trap_spill = root.join("seal_trap_spill");
        let trap_dlq = root.join("seal_trap_dlq");
        let replaying = trap_spill.join(SEAL_REPLAYING_SUBDIR);
        fs::create_dir_all(&replaying).expect("mkdir replaying");
        fs::create_dir_all(&trap_dlq).expect("mkdir trap dlq");
        std::os::unix::fs::symlink(&outside, replaying.join("seals-2026-12-10.bin"))
            .expect("symlink staged seal");
        create_fifo(&replaying.join("seals-2026-12-11.bin"));
        let mut trap_sink = FakeSealSink::default();
        let trap_out = drain_recovered_seals(&mut trap_sink, &trap_spill, &trap_dlq, 32);
        assert_eq!(trap_out.seals_reingested, 0);
        assert_eq!(
            fs::read(&outside).expect("outside intact"),
            b"do-not-follow",
            "symlink target must remain untouched"
        );
    }

    // 3. QuarantineStreak state machine + tick_spill_replay CAS refusal streak + FIFO/symlink safety.
    let mut streak = QuarantineStreak::default();
    for step in 1..REPLAY_QUARANTINE_STREAK_STOP {
        assert!(!streak.record(400));
        assert_eq!(streak.count(), step);
        assert!(!streak.stopped_for(400));
    }
    assert!(streak.record(400));
    assert!(streak.stopped_for(400));
    assert!(!streak.stopped_for(422));
    streak.reset();
    assert_eq!(streak.count(), 0);

    let replay_dir = root.join("tick_replay");
    fs::create_dir_all(&replay_dir).expect("mkdir replay dir");

    #[cfg(unix)]
    {
        let outside = root.join("outside_replay_secret.txt");
        fs::write(&outside, b"ticks,sym=SECRET p=1i 1796900000000000000\n")
            .expect("write outside replay");
        std::os::unix::fs::symlink(&outside, replay_dir.join("ticks-dhan-2026121015-sym.ilp"))
            .expect("symlink tick spill");
        create_fifo(&replay_dir.join("ticks-dhan-2026121015-fifo.ilp"));
    }

    // Seed 4 refused held-cas_snapshots files + 1 healthy sibling ticks file.
    for i in 1..=4 {
        let cas_path = replay_dir.join(format!("held-cas_snapshots-dhan-202612100{i}.ilp"));
        let mut body = Vec::new();
        for n in 0..=REPLAY_MAX_REJECTED_LINES_PER_CHUNK {
            body.extend_from_slice(
                format!("cas_snapshots,feed=dhan bad=1i seq={n}i {FIXED_UNIX_SECS}000000000\n")
                    .as_bytes(),
            );
        }
        fs::write(&cas_path, &body).expect("write bad cas spill");
    }
    let sibling = replay_dir.join("ticks-dhan-2026121015.ilp");
    let sibling_line =
        format!("ticks,segment=NSE_EQ,feed=dhan security_id=99i {FIXED_UNIX_SECS}000000000\n");
    fs::write(&sibling, sibling_line.as_bytes()).expect("write sibling ticks spill");

    let (_port, write_url, server) = spawn_mock_http_server(|body| {
        if body.windows(b"bad=1i".len()).any(|w| w == b"bad=1i") {
            (400, "bad cas schema".to_owned())
        } else {
            (204, String::new())
        }
    })
    .await;

    let client = build_probe_client(10).expect("build probe client");
    let view = SpillSinkView {
        suspect: false,
        clean_probes: 10,
        suspect_episodes: 0,
        episode_start: None,
        now_unix_secs: u64::try_from(FIXED_UNIX_SECS).expect("positive unix secs"),
        mono_secs: 10_000,
        live: false,
        market_data_floor_unix_nanos: None,
        ensured_tables: EnsuredTables::ALL,
    };

    let count_quarantined_cas_files = |q_dir: &std::path::Path| -> usize {
        fs::read_dir(q_dir)
            .ok()
            .into_iter()
            .flat_map(|rd| rd.flatten())
            .filter(|entry| {
                entry.file_name().to_str().is_some_and(|name| {
                    name.starts_with("held-cas_snapshots-")
                        && !name.ends_with(".below-floor-lines")
                        && !name.ends_with(".rejected-lines")
                })
            })
            .count()
    };

    let out = replay_spill_dir(&replay_dir, &write_url, &client, &view).await;
    assert_eq!(
        out.bytes_replayed,
        u64::try_from(sibling_line.len()).expect("len fits u64"),
        "healthy sibling ticks spill must drain even when CAS held files hit refusal streak and symlinks/FIFOs exist"
    );
    assert_eq!(
        out.files_quarantined, 0,
        "held CAS files deliberately keep tick-alarm out.files_quarantined == 0"
    );
    let quarantine_dir = replay_dir.join(QUARANTINE_DIR);
    let quarantined_cas_round1 = count_quarantined_cas_files(&quarantine_dir);
    assert!(
        quarantined_cas_round1 >= usize::try_from(REPLAY_QUARANTINE_STREAK_STOP).expect("u32 fits"),
        "refused CAS files up to streak cap must be moved into quarantine/ (got {quarantined_cas_round1})"
    );
    let leftover_fourth_cas = replay_dir.join("held-cas_snapshots-dhan-2026121004.ilp");
    assert!(
        leftover_fourth_cas.exists(),
        "4th refused CAS file must remain in replay_dir once the CAS streak stops"
    );
    // Remove the leftover 4th CAS file before Round 2 so `...121009.ilp`
    // (`zero_accepted_cas`) actually runs first and exercises the zero-accepted
    // below-floor CAS path rather than sitting behind a refused canary.
    fs::remove_file(&leftover_fourth_cas).expect("remove leftover 4th cas file before round 2");

    // Zero-accepted below-floor CAS file must NOT falsely reset the tripped CAS streak:
    // a subsequent 400-refused CAS file must remain held rather than getting quarantined.
    let zero_accepted_cas = replay_dir.join("held-cas_snapshots-dhan-2026121009.ilp");
    fs::write(
        &zero_accepted_cas,
        b"cas_snapshots,feed=dhan security_id=7i 1700000000000000000\n",
    )
    .expect("write below-floor cas");
    let mut floor_view = view;
    floor_view.market_data_floor_unix_nanos = Some(1_790_000_000_000_000_000);
    let out_floor = replay_spill_dir(&replay_dir, &write_url, &client, &floor_view).await;
    assert_eq!(
        out_floor.lines_below_floor, 1,
        "Round 2 must genuinely process zero_accepted_cas as below-floor"
    );
    assert_eq!(
        out_floor.bytes_replayed, 0,
        "below-floor CAS file must replay zero bytes to QuestDB"
    );
    let _ = fs::remove_file(&zero_accepted_cas);

    let post_zero_bad = replay_dir.join("held-cas_snapshots-dhan-2026121010.ilp");
    let mut bad_body = Vec::new();
    for n in 0..=REPLAY_MAX_REJECTED_LINES_PER_CHUNK {
        bad_body.extend_from_slice(
            format!("cas_snapshots,feed=dhan bad=1i seq={n}i {FIXED_UNIX_SECS}000000000\n")
                .as_bytes(),
        );
    }
    fs::write(&post_zero_bad, &bad_body).expect("write post-zero bad cas");
    let out_after = replay_spill_dir(&replay_dir, &write_url, &client, &view).await;
    assert_eq!(
        out_after.files_quarantined, 0,
        "zero-accepted CAS file must NOT reset the tripped CAS refusal streak"
    );
    assert!(
        post_zero_bad.exists(),
        "post-streak refused CAS file must stay in place rather than quarantining"
    );
    assert_eq!(
        count_quarantined_cas_files(&quarantine_dir),
        quarantined_cas_round1,
        "post-streak refused CAS file must not be added to quarantine/ after zero-accepted CAS round"
    );

    server.abort();
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn test_wave45_wal_watermark_cas_dlq_audit_spill_and_ingest_shed_mutant_kills() {
    let root = unique_temp_dir("wm-dlq-audit-shed");

    // 1. WAL applied watermark + unapplied ranges boot-safety (oversized, dir, symlink, FIFO).
    let wm_oversized = root.join("wm_oversized");
    fs::create_dir_all(&wm_oversized).expect("mkdir wm_oversized");
    fs::write(
        wm_oversized.join(APPLIED_WATERMARK_FILE),
        vec![0xABu8; APPLIED_WATERMARK_LEN + 4096],
    )
    .expect("write oversized watermark");
    fs::write(
        wm_oversized.join(UNAPPLIED_RANGES_FILE),
        vec![0xCDu8; UNAPPLIED_RANGES_LEN + 4096],
    )
    .expect("write oversized ranges");
    assert!(
        AppliedSnapshot::load(&wm_oversized).is_none(),
        "oversized applied.tvaw must fail closed"
    );
    assert!(
        UnappliedRangesFile::load(&wm_oversized).is_none(),
        "oversized unapplied_ranges.tvur must fail closed"
    );

    let wm_dir_as_file = root.join("wm_dir");
    fs::create_dir_all(wm_dir_as_file.join(APPLIED_WATERMARK_FILE)).expect("mkdir fake tvaw");
    fs::create_dir_all(wm_dir_as_file.join(UNAPPLIED_RANGES_FILE)).expect("mkdir fake tvur");
    assert!(AppliedSnapshot::load(&wm_dir_as_file).is_none());
    assert!(UnappliedRangesFile::load(&wm_dir_as_file).is_none());

    #[cfg(unix)]
    {
        let wm_fifo = root.join("wm_fifo");
        fs::create_dir_all(&wm_fifo).expect("mkdir wm_fifo");
        create_fifo(&wm_fifo.join(APPLIED_WATERMARK_FILE));
        create_fifo(&wm_fifo.join(UNAPPLIED_RANGES_FILE));
        assert!(
            AppliedSnapshot::load(&wm_fifo).is_none(),
            "FIFO at applied.tvaw must be rejected immediately without hanging boot"
        );
        assert!(
            UnappliedRangesFile::load(&wm_fifo).is_none(),
            "FIFO at unapplied_ranges.tvur must be rejected immediately without hanging boot"
        );

        let wm_sym = root.join("wm_sym");
        fs::create_dir_all(&wm_sym).expect("mkdir wm_sym");
        let real_dummy = root.join("dummy_wm.bin");
        fs::write(&real_dummy, vec![0u8; APPLIED_WATERMARK_LEN]).expect("write dummy");
        std::os::unix::fs::symlink(&real_dummy, wm_sym.join(APPLIED_WATERMARK_FILE))
            .expect("symlink tvaw");
        std::os::unix::fs::symlink(&real_dummy, wm_sym.join(UNAPPLIED_RANGES_FILE))
            .expect("symlink tvur");
        assert!(AppliedSnapshot::load(&wm_sym).is_none());
        assert!(UnappliedRangesFile::load(&wm_sym).is_none());
    }

    // 2. CAS persistence HTTP 200 JSON `"error"` envelope rejection vs clean 200 OK.
    let (err_port, _err_url, err_srv) = spawn_mock_http_server(|_body| {
        (
            200,
            r#"{"query":"CREATE TABLE ...","error":"syntax error","position":0}"#.to_owned(),
        )
    })
    .await;
    let err_cfg = QuestDbConfig {
        host: "127.0.0.1".to_owned(),
        http_port: err_port,
        pg_port: 8812,
        ilp_port: 9009,
    };
    assert!(
        !ensure_cas_snapshots_table(&err_cfg).await,
        "HTTP 200 JSON error envelope must fail ensure_cas_snapshots_table"
    );
    err_srv.abort();

    let (ok_port, _ok_url, ok_srv) =
        spawn_mock_http_server(|_body| (200, r#"{"ddl":"OK"}"#.to_owned())).await;
    let ok_cfg = QuestDbConfig {
        host: "127.0.0.1".to_owned(),
        http_port: ok_port,
        pg_port: 8812,
        ilp_port: 9009,
    };
    assert!(
        ensure_cas_snapshots_table(&ok_cfg).await,
        "clean HTTP 200 DDL response must succeed"
    );
    ok_srv.abort();

    // 3. CAS DLQ regular rescue + symlink refusal on target date file.
    let spill_ticks = root.join("data").join("spill").join("ticks");
    let dlq_root = root.join("data").join("dlq");
    fs::create_dir_all(&spill_ticks).expect("mkdir spill ticks");
    let stock = CasStockRow::from_wire(
        1333,
        1,
        FIXED_UNIX_SECS * 1_000_000_000,
        101,
        817.80,
        100,
        200,
        -100,
        817.60,
        true,
        [MarketDepthLevel::default(); MARKET_DEPTH_LEVELS],
    )
    .expect("construct CasStockRow");
    let rescued_path = rescue_cas_stock_to_dlq(&dlq_root, "dhan", &stock, "wave45_chaos")
        .expect("rescue cas stock to dlq");
    assert!(rescued_path.is_file());
    assert_eq!(pending_cas_dlq_files(&spill_ticks), 1);

    #[cfg(unix)]
    {
        fs::remove_file(&rescued_path).expect("remove rescued file");
        let outside = root.join("cas_dlq_outside.txt");
        fs::write(&outside, b"keep-intact").expect("write outside");
        std::os::unix::fs::symlink(&outside, &rescued_path).expect("symlink cas dlq");
        assert!(
            rescue_cas_stock_to_dlq(&dlq_root, "dhan", &stock, "wave45_sym").is_err(),
            "CAS DLQ append must refuse symlink target"
        );
        assert_eq!(
            fs::read(&outside).expect("read outside"),
            b"keep-intact",
            "symlink target must remain unmodified"
        );
    }

    // 4. Audit spill drain: RENAME_NOREPLACE quarantine collision + FIFO/symlink refusal.
    let audit_dir = root.join("audit_spill");
    let audit_q = audit_dir.join(QUARANTINE_DIR);
    fs::create_dir_all(&audit_q).expect("mkdir audit quarantine");
    let existing_q = audit_q.join("00000000000000000010-1-1.ilp");
    fs::write(&existing_q, b"pre-existing-quarantined-audit\n").expect("seed existing audit q");
    let audit_src = audit_dir.join("00000000000000000010-1-1.ilp");
    fs::write(
        &audit_src,
        b"order_audit,ord=1 qty=1i 1796900000000000000\n",
    )
    .expect("seed audit spill");

    let (_q_port, q_write_url, q_srv) =
        spawn_mock_http_server(|_body| (400, "permanent refusal".to_owned())).await;
    let client = build_probe_client(10).expect("probe client");
    let audit_out = drain_audit_spill_dir(
        &audit_dir,
        AuditSpillTable::OrderAudit,
        &q_write_url,
        &client,
    )
    .await;
    assert_eq!(audit_out.files_quarantined, 1);
    assert!(
        list_spill_files(&audit_dir).is_empty(),
        "quarantined audit spill file must leave the active directory"
    );
    assert_eq!(
        fs::read(&existing_q).expect("read existing audit q"),
        b"pre-existing-quarantined-audit\n",
        "audit quarantine RENAME_NOREPLACE must not clobber existing quarantined file"
    );
    let audit_q_entries = fs::read_dir(&audit_q)
        .expect("list audit q")
        .flatten()
        .count();
    assert!(
        audit_q_entries >= 2,
        "colliding audit quarantine must create a numbered sibling file"
    );
    q_srv.abort();

    #[cfg(unix)]
    {
        let audit_trap = root.join("audit_trap");
        fs::create_dir_all(&audit_trap).expect("mkdir audit_trap");
        let outside_audit = root.join("outside_audit_secret.ilp");
        fs::write(
            &outside_audit,
            b"order_audit,ord=99 qty=1i 1796900000000000000\n",
        )
        .expect("write outside audit");
        std::os::unix::fs::symlink(
            &outside_audit,
            audit_trap.join("00000000000000000010-1-1.ilp"),
        )
        .expect("symlink audit spill");
        create_fifo(&audit_trap.join("00000000000000000011-1-1.ilp"));
        assert!(
            list_spill_files(&audit_trap).is_empty(),
            "list_spill_files must filter out symlinks and FIFOs via symlink_metadata"
        );
        let trap_out = drain_audit_spill_dir(
            &audit_trap,
            AuditSpillTable::OrderAudit,
            "http://127.0.0.1:9/write",
            &client,
        )
        .await;
        assert_eq!(trap_out.files_replayed, 0);
        assert_eq!(trap_out.files_quarantined, 0);
        assert!(
            !trap_out.failed,
            "symlink/FIFO traps must be skipped cleanly without hanging or failing the round"
        );
        assert!(
            outside_audit.is_file(),
            "symlink target outside audit dir must never be consumed or unlinked"
        );
    }

    // 5. ingest_shed L967 mutant kills via public `decide_shed_level_all_signals_tracked`:
    //    pins exact equality boundaries on `elapsed >= MIN_BURN_OBSERVATION_SECS` and
    //    `af.saturating_sub(bytes) / elapsed == 0`.
    let anchor_secs = 1_000_000_u64;
    let elapsed = MIN_BURN_OBSERVATION_SECS;
    let now_secs = anchor_secs + elapsed;
    let mid_session_ist = 11 * 3_600_u32;

    // 5a. Implausible burn spike (`> MAX_PLAUSIBLE_BURN_BYTES_PER_SEC`) must HOLD exhaustion.
    let spike_rate = MAX_PLAUSIBLE_BURN_BYTES_PER_SEC + 1;
    let spike_now_free = 50_000_000_000_u64;
    let spike_anchor_free = spike_now_free + spike_rate * elapsed;
    let mut state = ShedSignalState {
        by_exhaustion: ShedLevel::AllDepth,
        ..ShedSignalState::default()
    };
    let (lvl_spike, stf_spike, _) = decide_shed_level_all_signals_tracked(
        &mut state,
        0.35,
        Some(spike_now_free),
        0,
        false,
        Some((spike_anchor_free, anchor_secs)),
        now_secs,
        mid_session_ist,
        0,
    );
    assert_eq!(stf_spike, None);
    assert_eq!(state.by_exhaustion, ShedLevel::AllDepth);
    assert_eq!(lvl_spike, ShedLevel::AllDepth);

    // 5b. Immature window (`elapsed == MIN_BURN_OBSERVATION_SECS - 1`) with zero burn must HOLD.
    state.by_exhaustion = ShedLevel::AllDepth;
    let base_free = 220_000_000_000_u64;
    let (lvl_immature, _, _) = decide_shed_level_all_signals_tracked(
        &mut state,
        0.35,
        Some(base_free),
        0,
        false,
        Some((base_free, anchor_secs)),
        anchor_secs + elapsed - 1,
        mid_session_ist,
        0,
    );
    assert_eq!(state.by_exhaustion, ShedLevel::AllDepth);
    assert_eq!(lvl_immature, ShedLevel::AllDepth);

    // 5c. Exact maturity boundary (`elapsed == MIN_BURN_OBSERVATION_SECS`) with zero or sub-1 B/s
    //     burn (`burned == 0`, `1`, `elapsed - 1`) MUST clear `by_exhaustion` to `ShedLevel::None`.
    for burned in [0_u64, 1_u64, elapsed - 1] {
        state.by_exhaustion = ShedLevel::AllDepth;
        let (lvl_clear, stf_clear, _) = decide_shed_level_all_signals_tracked(
            &mut state,
            0.35,
            Some(base_free - burned),
            0,
            false,
            Some((base_free, anchor_secs)),
            now_secs,
            mid_session_ist,
            0,
        );
        assert_eq!(stf_clear, None);
        assert_eq!(state.by_exhaustion, ShedLevel::None);
        assert_eq!(lvl_clear, ShedLevel::None);
    }

    let _ = fs::remove_dir_all(&root);
}
