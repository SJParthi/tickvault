//! Tests of the raw-only boot wiring (Quote 68 step 5).

use super::*;
use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use tickvault_storage::copy_decisions::COPY_DECISIONS_FILE_PREFIX;
use tickvault_storage::s3_cold::S3ObjectMeta;

fn config() -> ApplicationConfig {
    use figment::providers::{Format, Toml};
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/base.toml");
    let mut config: ApplicationConfig = figment::Figment::new()
        .merge(Toml::file(base))
        .extract()
        .expect("base config");
    config.depth_storage.array_rows = true;
    config
}

#[test]
fn test_decide_writes_by_default_and_refuses_what_is_not_safe() {
    let safe = config();
    assert_eq!(
        safe.raw_only_tables,
        tickvault_common::config::RawOnlyTablesConfig::default(),
        "the tracked base config writes both tables"
    );
    let day = NaiveDate::from_ymd_opt(2027, 1, 4).expect("date");
    for table in RawOnlyTable::ALL {
        assert_eq!(decide(table, "", &safe, true), Decision::Write);
        assert_eq!(decide(table, "  ", &safe, false), Decision::Write);
        assert_eq!(
            decide(table, "2027-01-04", &safe, true),
            Decision::From(day)
        );
        for bad in ["04-01-2027", "2027-13-01", "yes"] {
            assert!(matches!(
                decide(table, bad, &safe, true),
                Decision::Refused(_)
            ));
        }
        assert!(matches!(
            decide(table, "2027-01-04", &safe, false),
            Decision::Refused(_)
        ));
        let mut unguarded = config();
        unguarded.raw_frame_archive.require_upload_before_prune = false;
        assert!(matches!(
            decide(table, "2027-01-04", &unguarded, true),
            Decision::Refused(_)
        ));
    }
    let mut per_level = config();
    per_level.depth_storage.array_rows = false;
    assert!(matches!(
        decide(
            RawOnlyTable::MarketDepthBook,
            "2027-01-04",
            &per_level,
            true
        ),
        Decision::Refused(_)
    ));
    assert_eq!(
        decide(RawOnlyTable::TickQuotes, "2027-01-04", &per_level, true),
        Decision::From(day)
    );
}

/// `start` with the shipped config leaves both tables written as today.
#[test]
fn test_start_with_the_shipped_config_installs_nothing() {
    let mut shipped = config();
    // An invalid bucket name resolves to no bucket, so nothing is uploaded.
    shipped.partition_retention.archive_bucket = "not a bucket".to_owned();
    start(&shipped);
    for table in RawOnlyTable::ALL {
        assert_eq!(tickvault_storage::raw_only::start_day(table), None);
    }
}

#[derive(Default)]
struct FakeBucket {
    objects: Mutex<HashMap<String, (u64, String)>>,
    puts: AtomicUsize,
    fail: bool,
}

impl ColdObjectStore for FakeBucket {
    fn bucket_name(&self) -> &str {
        "tv-test-cold"
    }

    fn call_budget(&self, _gzip_len: u64) -> std::time::Duration {
        std::time::Duration::from_secs(60)
    }

    async fn head_object(&self, key: &str) -> anyhow::Result<Option<S3ObjectMeta>> {
        let objects = self.objects.lock().expect("lock");
        Ok(objects.get(key).map(|(len, sha)| S3ObjectMeta {
            len: *len,
            checksum_sha256_b64: Some(sha.clone()),
        }))
    }

    async fn put_object_if_absent(
        &self,
        key: &str,
        body: Vec<u8>,
        sha256_b64: &str,
        _metadata: &[(&'static str, String)],
    ) -> anyhow::Result<()> {
        self.puts.fetch_add(1, Ordering::SeqCst);
        anyhow::ensure!(!self.fail, "injected PutObject failure");
        self.objects
            .lock()
            .expect("lock")
            .insert(key.to_owned(), (body.len() as u64, sha256_b64.to_owned()));
        Ok(())
    }

    async fn get_object_bytes(
        &self,
        key: &str,
        _max_bytes: u64,
    ) -> anyhow::Result<tickvault_storage::s3_cold::ColdObjectBody> {
        anyhow::bail!("the copy step never downloads: {key}")
    }
}

/// 2026-12-28 in UTC seconds: 08:00, 16:05 and 18:00 IST, then 00:05 IST the
/// next day.
const MORNING: i64 = 1_798_425_000;
const AFTER_CLOSE: i64 = 1_798_454_100;
const EVENING: i64 = 1_798_461_000;
const NEXT_DAY: i64 = 1_798_482_900;

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "tv-{tag}-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).expect("dir");
    dir
}

fn day() -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 12, 28).expect("date")
}

#[tokio::test(flavor = "multi_thread")]
async fn test_upload_round_removes_a_file_only_when_its_day_needs_it_no_more() {
    let dir = scratch("copy-upload");
    let folder = dir.join("2026-12-28");
    std::fs::create_dir_all(&folder).expect("dir");
    let other = folder.join(format!("{COPY_DECISIONS_FILE_PREFIX}17.tvcd"));
    let own = folder.join(format!(
        "{COPY_DECISIONS_FILE_PREFIX}{}.tvcd",
        tickvault_storage::copy_decisions::process_stamp_nanos()
    ));
    for path in [&other, &own] {
        std::fs::write(path, b"verdicts").expect("file");
    }
    std::fs::write(folder.join("copy-decisions-17.tvcd.holed"), b"").expect("note");
    let (none, waits) = (|_: NaiveDate| false, |_: NaiveDate| true);

    let failing = FakeBucket {
        fail: true,
        ..FakeBucket::default()
    };
    upload_round(&failing, &dir, NEXT_DAY, &none).await;
    assert!(
        other.exists() && own.exists(),
        "a failed copy keeps the file"
    );
    assert_eq!(copied(&other), None);

    let bucket = FakeBucket::default();
    let puts = || bucket.puts.load(Ordering::SeqCst);
    upload_round(&bucket, &dir, MORNING, &none).await;
    upload_round(&bucket, &dir, MORNING, &none).await;
    assert_eq!(puts(), 1, "the earlier process's file, once");
    assert!(other.exists(), "its day is not over");

    // Live MCX Choice B runs past 16:05 and 18:00 IST on trading weekdays, so
    // own copy-decisions must NOT be prematurely copied/sealed at 16:05 or 18:00.
    upload_round(&bucket, &dir, AFTER_CLOSE, &none).await;
    assert_eq!(
        puts(),
        1,
        "this process's file waits while live MCX capture is still running"
    );
    std::fs::write(&own, b"verdicts and more").expect("grown");
    upload_round(&bucket, &dir, EVENING, &none).await;
    assert_eq!(puts(), 1, "still inside live MCX evening capture");

    upload_round(&bucket, &dir, NEXT_DAY, &waits).await;
    assert_eq!(puts(), 2, "copied once the MCX day and arrival hours ended");
    assert!(
        other.exists(),
        "skipped order-book rows of the day still wait: the depth pass needs the file"
    );
    upload_round(&bucket, &dir, NEXT_DAY, &none).await;
    assert!(!other.exists(), "copied, and nothing needs it");
    assert!(!folder.join("copy-decisions-17.tvcd.holed").exists());
    assert!(!note_path(&other).exists());
    assert!(own.exists(), "this process may still add to its own file");
    let objects = bucket.objects.lock().expect("lock");
    assert!(objects.contains_key("raw-frames/2026-12-28/copy-decisions-17.tvcd.gz"));
    drop(objects);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The uploader starts before the lane: a killed process's file stays, copied,
/// until the lane has read it and written its hole.
#[tokio::test(flavor = "multi_thread")]
async fn test_regression_a_killed_processs_file_is_not_removed_before_its_hole_is_written() {
    let dir = scratch("copy-killed");
    let folder = dir.join("2026-12-28");
    std::fs::create_dir_all(&folder).expect("dir");
    let killed = folder.join(format!("{COPY_DECISIONS_FILE_PREFIX}17.tvcd"));
    std::fs::write(&killed, b"verdicts").expect("file");
    let bucket = FakeBucket::default();
    let none = |_: NaiveDate| false;
    upload_round(&bucket, &dir, NEXT_DAY, &none).await;
    assert_eq!(bucket.puts.load(Ordering::SeqCst), 1);
    assert!(killed.exists(), "nothing has read it for a kill yet");
    std::fs::write(folder.join("copy-decisions-17.tvcd.holed"), b"").expect("note");
    upload_round(&bucket, &dir, NEXT_DAY, &none).await;
    assert!(!killed.exists());
    let _ = std::fs::remove_dir_all(&dir);
}

/// A day whose rows are only in the raw recording waits while a segment of it,
/// or its copy decisions, have no verified copy; a later segment does not.
#[test]
fn test_copies_waiting_counts_the_days_segments_and_decisions() {
    let (wal, decisions) = (scratch("raw-wait-wal"), scratch("raw-wait-dec"));
    let waiting = |open_from| copies_waiting_in(&wal, &decisions, day(), open_from);
    assert_eq!(waiting(None), 0);
    // A segment opened at 15:30 IST, last written at 16:00.
    let from = (AFTER_CLOSE - 2_100) * NANOS_PER_SEC;
    let segment = wal.join(format!("ws-frames-{from:020}.wal"));
    std::fs::write(&segment, b"frames").expect("segment");
    std::fs::File::options()
        .write(true)
        .open(&segment)
        .expect("open")
        .set_modified(
            std::time::UNIX_EPOCH
                + std::time::Duration::from_secs((AFTER_CLOSE - 300).unsigned_abs()),
        )
        .expect("mtime");
    assert_eq!(waiting(None), 1, "no verified copy");
    assert_eq!(
        waiting(day().and_hms_opt(15, 0, 0)),
        0,
        "the segment holds nothing from before 15:00"
    );
    assert_eq!(waiting(day().and_hms_opt(16, 0, 0)), 1);
    std::fs::remove_file(&segment).expect("remove");

    let folder = decisions.join("2026-12-28");
    std::fs::create_dir_all(&folder).expect("dir");
    let file = folder.join(format!("{COPY_DECISIONS_FILE_PREFIX}17.tvcd"));
    std::fs::write(&file, b"verdicts").expect("file");
    assert_eq!(waiting(None), 1, "never copied");
    // An earlier process's file, copied before the last session hour ended
    // (the evening restart does that every day), is copied for good.
    std::fs::write(note_path(&file), format!("7 {MORNING}")).expect("note");
    assert_eq!(waiting(None), 1, "a shorter copy");
    std::fs::write(note_path(&file), format!("8 {MORNING}")).expect("note");
    assert_eq!(waiting(None), 0);
    // This process's own still grows until then.
    let own = folder.join(format!(
        "{COPY_DECISIONS_FILE_PREFIX}{}.tvcd",
        tickvault_storage::copy_decisions::process_stamp_nanos()
    ));
    std::fs::write(&own, b"verdicts").expect("file");
    std::fs::write(note_path(&own), format!("8 {MORNING}")).expect("note");
    assert_eq!(waiting(None), 1, "copied before the session ended");
    std::fs::write(note_path(&own), format!("8 {AFTER_CLOSE}")).expect("note");
    assert_eq!(waiting(None), 1, "16:05 copy predates MCX close");
    std::fs::write(note_path(&own), format!("8 {NEXT_DAY}")).expect("note");
    assert_eq!(waiting(None), 0);
    // The public question first asks whether the day left any row out.
    assert_eq!(copies_waiting(day(), None), 0, "both tables were stored");
    for dir in [wal, decisions] {
        let _ = std::fs::remove_dir_all(dir);
    }
}
