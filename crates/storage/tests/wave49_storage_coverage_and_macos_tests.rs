//! Wave 49 Lane 3 (`W49-3`) storage coverage headroom and cross-platform
//! Unix FIFO portability end-to-end integration tests.
//!
//! - Exercises `ws_frame_spill` public APIs (`WalEndpoint::as_str()` all 4
//!   variants, `WsType::as_str()`, `AbortDrainOutcome::NoSpill` and
//!   `AbortDrainOutcome::SkippedOnWriterThread` via `drain_registered_for_abort`,
//!   plus pure helpers and `resource_monitor::resolve_memory_ceiling`) WITHOUT
//!   touching `crates/storage/src/ws_frame_spill.rs` (at its source-size
//!   ratchet ceiling).
//! - Verifies cross-platform Unix FIFO creation (`libc::mkfifo`, portable
//!   across Linux and macOS without unprivileged device-node syscall `EPERM`)
//!   and non-blocking FIFO rejection end-to-end across public storage APIs.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tickvault_common::feed::Feed;
use tickvault_storage::audit_spill::{AuditSpillTable, drain_audit_spill_dir};
use tickvault_storage::cas_dlq::pending_cas_dlq_files;
use tickvault_storage::http_client::build_probe_client;
use tickvault_storage::resource_monitor::resolve_memory_ceiling;
use tickvault_storage::seal_dlq::SealDlqWriter;
use tickvault_storage::seal_spill::SealSpillWriter;
use tickvault_storage::seal_writer_task::{SEAL_REPLAYING_SUBDIR, SealSink, drain_recovered_seals};
use tickvault_storage::tick_spill_replay::list_spill_files;
use tickvault_storage::wal_applied_watermark::{
    APPLIED_WATERMARK_FILE, AppliedSink, AppliedSnapshot,
};
use tickvault_storage::wal_unapplied_ranges::{UNAPPLIED_RANGES_FILE, UnappliedRangesFile};
use tickvault_storage::ws_frame_spill::{
    AbortDrainOutcome, REFUSAL_LINE_STRIDE, WAL_RECEIPT_UNKNOWN_NANOS, WAL_WRITER_THREAD_NAME,
    WalEndpoint, WsType, applied_sink_for, drain_registered_for_abort, frame_feeds_the_candle_fold,
    packet_capture_seq, plausible_receipt_nanos, process_boundary_is_gap, refusal_line_due,
    segment_name_nanos, should_page_replay_deferred, wal_replay_disk_floor_bytes,
};

const FIXED_UNIX_SECS: i64 = 1_796_900_000;
static NEXT_DIR_ID: AtomicUsize = AtomicUsize::new(1);

fn unique_temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let id = NEXT_DIR_ID.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "tv-wave49-{tag}-{}-{nanos}-{id}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

/// Cross-platform POSIX FIFO helper using `libc::mkfifo` (works unprivileged
/// on both Linux and macOS without requiring privileged node creation).
#[cfg(unix)]
fn create_fifo_portable(path: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt as _;
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidInput, err))?;
    // SAFETY: `c_path` is a valid NUL-terminated CString pointer for the duration of the syscall.
    let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[derive(Default)]
struct NoopSealSink;

impl SealSink for NoopSealSink {
    fn append_seal(
        &mut self,
        _seal: &tickvault_trading::candles::BufferedSeal,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    fn flush(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    fn discard_pending(&mut self) {}
}

#[test]
fn test_wave49_ws_frame_spill_public_apis_and_unregistered_abort_drain() {
    // 1. `WalEndpoint::as_str()` covers all 4 variants.
    assert_eq!(WalEndpoint::MainFeed.as_str(), "main_feed");
    assert_eq!(WalEndpoint::Depth20.as_str(), "depth_20");
    assert_eq!(WalEndpoint::Depth200.as_str(), "depth_200");
    assert_eq!(WalEndpoint::OrderUpdate.as_str(), "order_update");

    for (raw, expected) in [
        (0u8, WalEndpoint::MainFeed),
        (1u8, WalEndpoint::Depth20),
        (2u8, WalEndpoint::Depth200),
        (3u8, WalEndpoint::OrderUpdate),
    ] {
        assert_eq!(WalEndpoint::from_u8(raw), expected);
        assert_eq!(expected.as_u8(), raw);
    }
    // Unknown endpoint byte falls back safely to `MainFeed`.
    assert_eq!(WalEndpoint::from_u8(255), WalEndpoint::MainFeed);

    assert_eq!(
        WalEndpoint::for_ws_type(WsType::OrderUpdate),
        WalEndpoint::OrderUpdate
    );
    assert_eq!(
        WalEndpoint::for_ws_type(WsType::LiveFeed),
        WalEndpoint::MainFeed
    );
    assert_eq!(
        WalEndpoint::for_ws_type(WsType::TruedataFeed),
        WalEndpoint::MainFeed
    );

    assert_eq!(applied_sink_for(WalEndpoint::MainFeed), AppliedSink::Ticks);
    assert_eq!(applied_sink_for(WalEndpoint::Depth20), AppliedSink::Depth);
    assert_eq!(applied_sink_for(WalEndpoint::Depth200), AppliedSink::Depth);
    assert_eq!(
        applied_sink_for(WalEndpoint::OrderUpdate),
        AppliedSink::Ticks
    );

    assert!(frame_feeds_the_candle_fold(
        WsType::LiveFeed,
        WalEndpoint::MainFeed
    ));
    assert!(!frame_feeds_the_candle_fold(
        WsType::LiveFeed,
        WalEndpoint::Depth20
    ));
    assert!(!frame_feeds_the_candle_fold(
        WsType::OrderUpdate,
        WalEndpoint::OrderUpdate
    ));

    // 2. `WsType` roundtrip + `as_str()` + `owning_feed()`.
    assert_eq!(WsType::LiveFeed.as_str(), "live_feed");
    assert_eq!(WsType::OrderUpdate.as_str(), "order_update");
    assert_eq!(WsType::TruedataFeed.as_str(), "truedata_feed");
    assert_eq!(WsType::LiveFeed.owning_feed(), Some(Feed::Dhan));
    assert_eq!(WsType::TruedataFeed.owning_feed(), Some(Feed::Truedata));
    assert_eq!(WsType::OrderUpdate.owning_feed(), None);
    for ws in [WsType::LiveFeed, WsType::OrderUpdate, WsType::TruedataFeed] {
        assert_eq!(WsType::from_u8(ws.as_u8()), Some(ws));
    }
    assert_eq!(WsType::from_u8(99), None);

    // 3. `drain_registered_for_abort` returns `NoSpill` in an integration test
    //    process where no `WsFrameSpill` has been registered, and
    //    `SkippedOnWriterThread` when called on `WAL_WRITER_THREAD_NAME`.
    assert_eq!(
        drain_registered_for_abort(Duration::from_millis(10)),
        AbortDrainOutcome::NoSpill,
        "unregistered process must return AbortDrainOutcome::NoSpill"
    );
    let writer_outcome = std::thread::Builder::new()
        .name(WAL_WRITER_THREAD_NAME.to_string())
        .spawn(|| drain_registered_for_abort(Duration::from_millis(10)))
        .expect("spawn named thread")
        .join()
        .expect("join named thread");
    assert_eq!(
        writer_outcome,
        AbortDrainOutcome::SkippedOnWriterThread,
        "writer thread must skip abort drain to avoid self-deadlock"
    );

    // 4. Pure `ws_frame_spill` helpers.
    assert_eq!(
        plausible_receipt_nanos(1_780_000_000_000_000_000),
        1_780_000_000_000_000_000
    );
    assert_eq!(plausible_receipt_nanos(0), WAL_RECEIPT_UNKNOWN_NANOS);
    assert_eq!(plausible_receipt_nanos(-1), WAL_RECEIPT_UNKNOWN_NANOS);
    assert_eq!(plausible_receipt_nanos(i64::MAX), WAL_RECEIPT_UNKNOWN_NANOS);

    assert!(refusal_line_due(1));
    assert!(refusal_line_due(2));
    assert!(!refusal_line_due(3));
    assert!(refusal_line_due(REFUSAL_LINE_STRIDE));
    assert!(!refusal_line_due(REFUSAL_LINE_STRIDE + 1));
    assert!(refusal_line_due(REFUSAL_LINE_STRIDE * 2));

    assert!(wal_replay_disk_floor_bytes(200 * 1024 * 1024 * 1024) > 0);
    assert!(should_page_replay_deferred(1, false));
    assert!(!should_page_replay_deferred(1, true));
    assert!(!should_page_replay_deferred(0, false));
    assert!(process_boundary_is_gap(
        1_780_000_000_000_000_000,
        1_780_000_005_000_000_001
    ));
    assert!(!process_boundary_is_gap(
        1_780_000_000_000_000_000,
        1_780_000_005_000_000_000
    ));
    assert!(packet_capture_seq(1, 0).is_some());
    assert!(segment_name_nanos("ws-frames-1780000000000000000.wal").is_some());
    assert!(segment_name_nanos("not-a-segment.txt").is_none());

    // 5. `resolve_memory_ceiling` (which feeds `ws_frame_spill` queue budget resolution):
    //    verify cgroup clamp, machine RAM fallback on `max`, and unknown fallback.
    let dir = unique_temp_dir("mem-ceiling");
    let cgroup = dir.join("memory.max");
    let meminfo = dir.join("meminfo");
    fs::write(&cgroup, "68719476736\n").expect("write 64 GiB cgroup");
    fs::write(&meminfo, "MemTotal:       134217728 kB\n").expect("write 128 GiB meminfo");
    let capped = resolve_memory_ceiling(&cgroup, &meminfo);
    assert_eq!(capped.bytes(), Some(68_719_476_736));

    fs::write(&cgroup, "max\n").expect("write max cgroup");
    let machine = resolve_memory_ceiling(&cgroup, &meminfo);
    assert_eq!(machine.bytes(), Some(134_217_728 * 1024));

    let missing = resolve_memory_ceiling(&dir.join("absent-cg"), &dir.join("absent-mi"));
    assert_eq!(missing.bytes(), None);

    let _ = fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[tokio::test]
async fn test_wave49_cross_platform_fifo_rejection_end_to_end() {
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::FileTypeExt as _;

    let root = unique_temp_dir("fifo-e2e");

    // 1. Portable FIFO helper itself: real FIFO, EEXIST, interior NUL rejected.
    let probe_fifo = root.join("probe.fifo");
    create_fifo_portable(&probe_fifo).expect("create portable fifo");
    assert!(
        fs::symlink_metadata(&probe_fifo)
            .expect("stat fifo")
            .file_type()
            .is_fifo()
    );
    assert_eq!(
        create_fifo_portable(&probe_fifo)
            .expect_err("duplicate fifo must fail with AlreadyExists")
            .kind(),
        std::io::ErrorKind::AlreadyExists
    );
    let nul_path = root.join(std::ffi::OsStr::from_bytes(b"bad\0pipe"));
    assert_eq!(
        create_fifo_portable(&nul_path)
            .expect_err("interior NUL byte must fail with InvalidInput")
            .kind(),
        std::io::ErrorKind::InvalidInput
    );

    let client = build_probe_client(60).expect("probe client");
    let started = Instant::now();

    // 2. Applied watermark & unapplied ranges sidecars reject FIFOs non-blockingly.
    let wal_dir = root.join("wal");
    fs::create_dir_all(&wal_dir).expect("mkdir wal");
    create_fifo_portable(&wal_dir.join(APPLIED_WATERMARK_FILE)).expect("fifo tvaw");
    create_fifo_portable(&wal_dir.join(UNAPPLIED_RANGES_FILE)).expect("fifo tvur");
    assert!(AppliedSnapshot::load(&wal_dir).is_none());
    assert!(UnappliedRangesFile::load(&wal_dir).is_none());

    // 3. SealSpillWriter & SealDlqWriter & drain_recovered_seals reject FIFOs non-blockingly.
    let spill_dir = root.join("seal_spill");
    let dlq_dir = root.join("seal_dlq");
    fs::create_dir_all(&spill_dir).expect("mkdir spill");
    fs::create_dir_all(&dlq_dir).expect("mkdir dlq");
    let spill = SealSpillWriter::with_spill_dir_for_test(spill_dir.clone());
    let dlq = SealDlqWriter::with_dlq_dir_for_test(dlq_dir.clone());
    create_fifo_portable(&spill.spill_path(FIXED_UNIX_SECS)).expect("fifo seal spill");
    create_fifo_portable(&dlq.dlq_path(FIXED_UNIX_SECS)).expect("fifo seal dlq");
    assert!(spill.read_all(FIXED_UNIX_SECS).is_err());
    assert!(dlq.read_all(FIXED_UNIX_SECS).is_err());

    let replaying_dir = root.join("seal_replaying_root");
    let replaying = replaying_dir.join(SEAL_REPLAYING_SUBDIR);
    fs::create_dir_all(&replaying).expect("mkdir replaying");
    create_fifo_portable(&replaying.join("seals-2026-12-28.bin")).expect("fifo staged seal");
    let mut sink = NoopSealSink;
    let out = drain_recovered_seals(&mut sink, &replaying_dir, &root.join("empty_dlq"), 16);
    assert_eq!(out.seals_reingested, 0);

    // 4. Audit spill & CAS DLQ filter out / refuse FIFOs non-blockingly.
    let audit_dir = root.join("audit_spill");
    fs::create_dir_all(&audit_dir).expect("mkdir audit");
    create_fifo_portable(&audit_dir.join("00000000000000000001-1-1.ilp")).expect("fifo audit");
    assert!(list_spill_files(&audit_dir).is_empty());
    let audit_out = drain_audit_spill_dir(
        &audit_dir,
        AuditSpillTable::OrderAudit,
        "http://127.0.0.1:9/write",
        &client,
    )
    .await;
    assert_eq!(audit_out.files_replayed, 0);

    let cas_dir = root.join("cas_dlq");
    fs::create_dir_all(&cas_dir).expect("mkdir cas_dlq");
    create_fifo_portable(&cas_dir.join("cas-dlq-2026-12-28.ndjson")).expect("fifo cas dlq");
    assert_eq!(pending_cas_dlq_files(&cas_dir), 0);

    assert!(
        started.elapsed() < Duration::from_secs(15),
        "all FIFO rejection paths must complete non-blockingly, took {:?}",
        started.elapsed()
    );

    let _ = fs::remove_dir_all(&root);
}
