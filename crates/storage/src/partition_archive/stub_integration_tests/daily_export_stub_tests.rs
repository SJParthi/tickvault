//! The daily Brutex export (owner Quote 60) against the archive's stub
//! QuestDB and a create-only stub S3 that also answers ListObjectsV2.

use super::*;
use crate::partition_archive::daily_export::{
    DailyExporter, EXPORT_PARTITION_WORST_SECS, ExportOptions, ExportOutcome, ExportReport,
    StopReason, counts_key, done_key, manifest_key,
};

/// The partition every test exports.
const PART: &str = "2026-04-01T09";

/// Rows in DEDUP-key order (what `ORDER BY` returns).
const SORTED: &str =
    "ts,security_id,segment,feed\n1,13,IDX_I,dhan\n1,25,IDX_I,dhan\n2,13,IDX_I,dhan\n";
/// The same rows in another physical order (what the unordered query returns).
const UNSORTED: &str =
    "ts,security_id,segment,feed\n2,13,IDX_I,dhan\n1,25,IDX_I,dhan\n1,13,IDX_I,dhan\n";

fn day() -> chrono::NaiveDate {
    chrono::NaiveDate::from_ymd_opt(2026, 4, 1).expect("date")
}

/// Stub key for an S3 key (path-style, bucket first).
fn stub_key(key: &str) -> String {
    format!("tv-test-cold/{key}")
}

/// Create-only S3: PUT with `If-None-Match` on an existing key is a 412;
/// HEAD answers length + checksum; GET `?list-type=2` lists a prefix.
fn create_only_s3(objects: StubObjects) -> Responder {
    Arc::new(move |req: &SeenRequest| {
        let mut parts = req.target.splitn(2, '?');
        let path = parts
            .next()
            .unwrap_or_default()
            .trim_start_matches('/')
            .to_string();
        let query = parts.next().unwrap_or_default().to_string();
        match req.method.as_str() {
            "PUT" => {
                let mut objs = objects.lock().expect("s3 lock");
                if req.header("if-none-match").is_some() && objs.contains_key(&path) {
                    return (
                        412,
                        Vec::new(),
                        b"<Error><Code>PreconditionFailed</Code></Error>".to_vec(),
                    );
                }
                let len = req
                    .header("content-length")
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(0);
                let sum = req.header("x-amz-checksum-sha256").map(ToString::to_string);
                objs.insert(path, (len, sum));
                (200, vec![("etag".into(), "\"stub\"".into())], Vec::new())
            }
            "HEAD" => match objects.lock().expect("s3 lock").get(&path) {
                Some((len, sum)) => {
                    let mut h = vec![
                        ("content-length".into(), len.to_string()),
                        ("etag".into(), "\"stub\"".into()),
                    ];
                    if let Some(s) = sum {
                        h.push(("x-amz-checksum-sha256".into(), s.clone()));
                    }
                    (200, h, Vec::new())
                }
                None => (404, vec![("content-length".into(), "0".into())], Vec::new()),
            },
            "GET" if query.contains("list-type=2") => {
                let prefix = query
                    .split('&')
                    .find_map(|kv| kv.strip_prefix("prefix="))
                    .unwrap_or_default()
                    .to_string();
                let bucket_prefix = format!("tv-test-cold/{prefix}");
                let contents: String = objects
                    .lock()
                    .expect("s3 lock")
                    .iter()
                    .filter(|(k, _)| k.starts_with(&bucket_prefix))
                    .map(|(k, (len, _))| {
                        format!(
                            "<Contents><Key>{}</Key><Size>{len}</Size></Contents>",
                            k.trim_start_matches("tv-test-cold/")
                        )
                    })
                    .collect();
                let body = format!(
                    "<?xml version=\"1.0\" encoding=\"UTF-8\"?><ListBucketResult \
                     xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Name>tv-test-cold</Name>\
                     <Prefix>{prefix}</Prefix><MaxKeys>1000</MaxKeys><IsTruncated>false</IsTruncated>\
                     {contents}</ListBucketResult>"
                );
                (
                    200,
                    vec![("content-type".into(), "application/xml".into())],
                    body.into_bytes(),
                )
            }
            _ => (500, Vec::new(), b"unexpected s3 method".to_vec()),
        }
    })
}

/// QuestDB stub: `ticks` lists [`PART`]; an export WITH `ORDER BY` returns
/// [`SORTED`], without it [`UNSORTED`]; the audit query answers `audit`.
fn qdb(audit: &'static str, tally: TallyStub) -> Responder {
    let inner = qdb_responder_tables(
        vec![("ticks", vec![PART])],
        tally,
        UNSORTED,
        Arc::new(|_| (200, wal_tables_body(&[], &[]))),
    );
    Arc::new(move |req: &SeenRequest| {
        if req.target.starts_with("/exp") && req.target.contains("ORDER BY") {
            return (200, Vec::new(), stub_export_body(&req.target, SORTED));
        }
        if req.target.contains("FROM partition_archive_audit") {
            return (200, Vec::new(), audit.as_bytes().to_vec());
        }
        inner(req)
    })
}

const NO_AUDIT: &str = "{\"columns\":[],\"dataset\":[]}";

fn three_rows() -> TallyStub {
    Arc::new(|_| (3, Some(STUB_MAX_TS.to_string())))
}

async fn setup(
    audit: &'static str,
    tally: TallyStub,
    objects: StubObjects,
    brutex: bool,
) -> (PartitionArchiver, Arc<Mutex<Vec<SeenRequest>>>) {
    let (qdb_url, _qlog) = spawn_stub(qdb(audit, tally)).await;
    let (ilp_url, _ilog) = spawn_stub(ilp_responder(204)).await;
    let (s3_url, s3_log) = spawn_stub(create_only_s3(objects)).await;
    let mut cfg = test_retention_cfg(200);
    cfg.brutex_export_enabled = brutex;
    (
        build_archiver(&qdb_url, &ilp_url, &s3_url, cfg).await,
        s3_log,
    )
}

fn puts(log: &Arc<Mutex<Vec<SeenRequest>>>) -> Vec<String> {
    log.lock()
        .expect("log")
        .iter()
        .filter(|r| r.method == "PUT")
        .map(|r| r.target.split('?').next().unwrap_or_default().to_string())
        .collect()
}

/// Runs one attempt that is never stopped and is not the last chance, and
/// expects a seal.
async fn seal(ex: &mut DailyExporter, reasons: Vec<String>) -> ExportReport {
    sealed_report(run(ex, reasons, false).await.expect("export")).expect("sealed, not stopped")
}

/// The report of a sealed outcome; `None` for a stop.
fn sealed_report(outcome: ExportOutcome) -> Option<ExportReport> {
    match outcome {
        ExportOutcome::Sealed(report) => Some(report),
        ExportOutcome::Stopped(_) => None,
    }
}

/// No floor in the stubs (the test box's own disk is whatever it is).
fn no_floor(_total: u64) -> u64 {
    0
}

/// No 08:30 bound.
fn unbounded() -> Option<std::time::Duration> {
    None
}

async fn run(
    ex: &mut DailyExporter,
    reasons: Vec<String>,
    last_chance: bool,
) -> anyhow::Result<ExportOutcome> {
    let go = || true;
    ex.export_day(
        day(),
        reasons,
        ExportOptions {
            keep_going: &go,
            time_left: &unbounded,
            floor_for_total: &no_floor,
            open_from: None,
            last_chance,
            wal_wait_open: false,
        },
    )
    .await
}

/// One attempt with the given clock and floor.
async fn run_with(
    ex: &mut DailyExporter,
    time_left: &(dyn Fn() -> Option<std::time::Duration> + Sync),
    floor_for_total: &(dyn Fn(u64) -> u64 + Sync),
) -> anyhow::Result<ExportOutcome> {
    let go = || true;
    ex.export_day(
        day(),
        vec![],
        ExportOptions {
            keep_going: &go,
            time_left,
            floor_for_total,
            open_from: None,
            last_chance: false,
            wal_wait_open: false,
        },
    )
    .await
}

fn has_sidecar(objects: &StubObjects) -> bool {
    objects
        .lock()
        .expect("o")
        .keys()
        .any(|k| k.contains(".sha-"))
}

fn amend_count(objects: &StubObjects) -> usize {
    objects
        .lock()
        .expect("o")
        .keys()
        .filter(|k| k.contains("_daily/2026-04-01/amend-ticks-2026-04-01T09-"))
        .count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_daily_export_writes_done_last() {
    let objects: StubObjects = Arc::new(Mutex::new(HashMap::new()));
    let (archiver, log) = setup(NO_AUDIT, three_rows(), Arc::clone(&objects), true).await;
    let mut ex = DailyExporter::from_archiver(archiver);
    let report = seal(&mut ex, vec![]).await;
    assert_eq!(report.attempt, 1);
    assert_eq!(report.rows, 3);
    assert!(report.complete && report.sealed_by_this_run);
    let puts = puts(&log);
    assert_eq!(
        puts.last().map(String::as_str),
        Some(format!("/{}", stub_key(&done_key(day()))).as_str()),
        "DONE is the last write: {puts:?}"
    );
    let manifest_pos = puts.iter().position(|p| p.ends_with("manifest-1.json"));
    let counts_pos = puts.iter().position(|p| p.contains("instrument-counts-1"));
    let part_pos = puts
        .iter()
        .position(|p| p.ends_with("ticks/2026-04-01T09.csv.gz"));
    assert!(
        part_pos < counts_pos && counts_pos < manifest_pos,
        "{puts:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_daily_export_uploads_then_archiver_reuses_without_sidecar() {
    let objects: StubObjects = Arc::new(Mutex::new(HashMap::new()));
    let (archiver, _log) = setup(NO_AUDIT, three_rows(), Arc::clone(&objects), true).await;
    seal(&mut DailyExporter::from_archiver(archiver), vec![]).await;
    let (mut archiver, log) = setup(NO_AUDIT, three_rows(), Arc::clone(&objects), true).await;
    let summary = archiver.run_archive_pass().await;
    assert_eq!(summary.verified, 1);
    assert_eq!(
        summary.gzip_bytes_uploaded, 0,
        "the archive reused the export's object"
    );
    // Only the (small) amend record is written: no second copy.
    assert!(
        puts(&log)
            .iter()
            .all(|p| p.contains("/_daily/2026-04-01/amend-")),
        "no second copy: {:?}",
        puts(&log)
    );
    assert_eq!(amend_count(&objects), 1);
    assert!(!has_sidecar(&objects));
}

/// Regression (2026-11-14 review, MEDIUM): turning the export off must not
/// make the archive re-copy what the export already placed. The archiver
/// orders whenever an object sits at the canonical key, switch or not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_archive_with_the_switch_off_still_reuses_the_export_object() {
    let objects: StubObjects = Arc::new(Mutex::new(HashMap::new()));
    let (archiver, _log) = setup(NO_AUDIT, three_rows(), Arc::clone(&objects), true).await;
    seal(&mut DailyExporter::from_archiver(archiver), vec![]).await;
    let (mut archiver, log) = setup(NO_AUDIT, three_rows(), Arc::clone(&objects), false).await;
    let summary = archiver.run_archive_pass().await;
    assert_eq!(summary.verified, 1);
    assert_eq!(
        summary.gzip_bytes_uploaded,
        0,
        "no second copy: {:?}",
        puts(&log)
    );
    assert!(!has_sidecar(&objects));
}

/// Regression (2026-11-14 third review, MEDIUM): with the export switched
/// OFF (the documented rollback) the archiver still writes the amend record
/// for a copy of a day that already has a DONE, so a sealed day never hides
/// a later copy from Brutex; a day with no DONE gets none.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_switch_off_still_amends_a_sealed_day() {
    for sealed in [true, false] {
        let objects: StubObjects = Arc::new(Mutex::new(HashMap::new()));
        let (archiver, _) = setup(NO_AUDIT, three_rows(), Arc::clone(&objects), true).await;
        seal(&mut DailyExporter::from_archiver(archiver), vec![]).await;
        if !sealed {
            objects
                .lock()
                .expect("o")
                .remove(&stub_key(&done_key(day())));
        }
        let (mut archiver, log) = setup(NO_AUDIT, three_rows(), Arc::clone(&objects), false).await;
        let summary = archiver.run_archive_pass().await;
        assert_eq!(summary.verified, 1);
        assert!(
            puts(&log)
                .iter()
                .all(|p| p.contains("/_daily/2026-04-01/amend-")),
            "only an amend record: {:?}",
            puts(&log)
        );
        assert_eq!(
            amend_count(&objects),
            usize::from(sealed),
            "sealed={sealed}"
        );
    }
}

/// Regression (2026-11-14 review, MEDIUM x2): inside the trading-day window
/// the archiver never asks QuestDB to sort; the cost is a content-addressed
/// copy when the bytes differ (this is also the bite check for ordering).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_archiver_never_sorts_inside_the_trading_window() {
    let objects: StubObjects = Arc::new(Mutex::new(HashMap::new()));
    let (archiver, _log) = setup(NO_AUDIT, three_rows(), Arc::clone(&objects), true).await;
    seal(&mut DailyExporter::from_archiver(archiver), vec![]).await;
    let (qdb_url, qlog) = spawn_stub(qdb(NO_AUDIT, three_rows())).await;
    let (ilp_url, _) = spawn_stub(ilp_responder(204)).await;
    let (s3_url, _) = spawn_stub(create_only_s3(Arc::clone(&objects))).await;
    let mut archiver = build_archiver(&qdb_url, &ilp_url, &s3_url, test_retention_cfg(200)).await;
    archiver.trading_window_now = Arc::new(|| true);
    let _ = archiver.run_archive_pass().await;
    assert!(
        !qlog
            .lock()
            .expect("q")
            .iter()
            .any(|r| r.target.starts_with("/exp") && r.target.contains("ORDER BY")),
        "no sort in session"
    );
    assert!(has_sidecar(&objects), "unordered bytes differ: second copy");
}

/// With nothing at the canonical key the archiver streams unordered (no
/// object to match, so no sort is paid for).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_archiver_streams_unordered_when_no_object_exists() {
    let objects: StubObjects = Arc::new(Mutex::new(HashMap::new()));
    let (qdb_url, qlog) = spawn_stub(qdb(NO_AUDIT, three_rows())).await;
    let (ilp_url, _) = spawn_stub(ilp_responder(204)).await;
    let (s3_url, _) = spawn_stub(create_only_s3(Arc::clone(&objects))).await;
    let mut cfg = test_retention_cfg(200);
    cfg.brutex_export_enabled = true;
    let mut archiver = build_archiver(&qdb_url, &ilp_url, &s3_url, cfg).await;
    let summary = archiver.run_archive_pass().await;
    assert_eq!(summary.verified, 1);
    let exports = export_runs(&qlog);
    assert_eq!(exports, vec![false]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_daily_export_never_overwrites_an_existing_key() {
    let objects: StubObjects = Arc::new(Mutex::new(HashMap::new()));
    let canonical = stub_key(&canonical_archive_key("ticks", PART));
    objects
        .lock()
        .expect("seed")
        .insert(canonical.clone(), (7, Some("b3RoZXI=".to_string())));
    let (archiver, log) = setup(NO_AUDIT, three_rows(), Arc::clone(&objects), true).await;
    let report = seal(&mut DailyExporter::from_archiver(archiver), vec![]).await;
    assert_eq!(report.objects, 1);
    assert!(
        !puts(&log).iter().any(|p| p.ends_with(&canonical)),
        "canonical never written over"
    );
    assert_eq!(
        objects.lock().expect("o").get(&canonical).map(|v| v.0),
        Some(7)
    );
    assert!(
        objects
            .lock()
            .expect("o")
            .keys()
            .any(|k| k.contains("2026-04-01T09.sha-"))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_done_present_means_nothing_to_do() {
    let objects: StubObjects = Arc::new(Mutex::new(HashMap::new()));
    let (archiver, _) = setup(NO_AUDIT, three_rows(), Arc::clone(&objects), true).await;
    seal(&mut DailyExporter::from_archiver(archiver), vec![]).await;
    let (archiver, log) = setup(NO_AUDIT, three_rows(), Arc::clone(&objects), true).await;
    let mut ex = DailyExporter::from_archiver(archiver);
    assert!(ex.is_sealed(day()).await.expect("head"));
    let again = seal(&mut ex, vec![]).await;
    assert!(!again.sealed_by_this_run);
    assert!(puts(&log).is_empty());
}

/// A crash between the manifest and DONE: the next run writes attempt 2.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_rerun_without_done_writes_the_next_attempt() {
    let objects: StubObjects = Arc::new(Mutex::new(HashMap::new()));
    objects
        .lock()
        .expect("seed")
        .insert(stub_key(&manifest_key(day(), 1)), (10, None));
    let (archiver, _) = setup(NO_AUDIT, three_rows(), Arc::clone(&objects), true).await;
    let report = seal(
        &mut DailyExporter::from_archiver(archiver),
        vec!["spill_pending:ticks".into()],
    )
    .await;
    assert_eq!(report.attempt, 2);
    assert!(!report.complete);
    assert_eq!(
        report.incomplete_reasons,
        vec!["spill_pending:ticks".to_string()]
    );
    let o = objects.lock().expect("o");
    assert_eq!(
        o.get(&stub_key(&manifest_key(day(), 1))).map(|v| v.0),
        Some(10)
    );
    assert!(o.contains_key(&stub_key(&manifest_key(day(), 2))));
}

/// Regression (2026-11-14 review, HIGH): a counts file whose manifest write
/// failed used to wedge the day (every retry picked the same `n` and got a
/// 412 on the counts PUT). The next attempt now skips its number.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_orphan_counts_file_does_not_wedge_the_day() {
    let objects: StubObjects = Arc::new(Mutex::new(HashMap::new()));
    objects
        .lock()
        .expect("seed")
        .insert(stub_key(&counts_key(day(), 1)), (10, None));
    let (archiver, _) = setup(NO_AUDIT, three_rows(), Arc::clone(&objects), true).await;
    let report = seal(&mut DailyExporter::from_archiver(archiver), vec![]).await;
    assert_eq!(report.attempt, 2);
    assert!(report.sealed_by_this_run);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_recount_mismatch_fails_the_attempt() {
    let objects: StubObjects = Arc::new(Mutex::new(HashMap::new()));
    let tally: TallyStub = Arc::new(|_| (4, Some(STUB_MAX_TS.to_string())));
    let (archiver, log) = setup(NO_AUDIT, tally, Arc::clone(&objects), true).await;
    let err = run(&mut DailyExporter::from_archiver(archiver), vec![], false)
        .await
        .expect_err("rows moved");
    assert!(format!("{err:#}").contains("recount mismatch"), "{err:#}");
    assert!(puts(&log).is_empty(), "nothing uploaded, no DONE");
}

fn audit_row(table: &str, partition: &str, rows: u64, digest: &[u8; 32]) -> String {
    format!(
        "[\"{table}\",\"{partition}\",\"questdb-partitions/{table}/{partition}.csv.gz\",{rows},9,\"{}\"]",
        crate::s3_cold::hex_encode(digest)
    )
}

fn seeded_copy(objects: &StubObjects, table: &str, partition: &str, digest: &[u8; 32]) {
    objects.lock().expect("seed").insert(
        stub_key(&format!("questdb-partitions/{table}/{partition}.csv.gz")),
        (9, Some(base64_encode(digest))),
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_daily_export_lists_dropped_partition_from_audit() {
    use sha2::Digest as _;
    let digest: [u8; 32] = sha2::Sha256::digest(b"old").into();
    let audit: &'static str = Box::leak(
        format!(
            "{{\"columns\":[],\"dataset\":[{}]}}",
            audit_row("market_depth", "2026-04-01T10", 42, &digest)
        )
        .into_boxed_str(),
    );
    let objects: StubObjects = Arc::new(Mutex::new(HashMap::new()));
    seeded_copy(&objects, "market_depth", "2026-04-01T10", &digest);
    let (archiver, _) = setup(audit, three_rows(), Arc::clone(&objects), true).await;
    let report = seal(&mut DailyExporter::from_archiver(archiver), vec![]).await;
    assert_eq!(report.objects, 2, "the live hour plus the dropped one");
    assert_eq!(report.rows, 3 + 42);
    assert!(report.complete);
}

/// QuestDB stub whose size listing shows [`PART`] only on its first call:
/// the archiver dropped the hour between the export's listing and its
/// re-list under the quiesce lock.
fn qdb_dropping_after_first_listing(audit: &'static str) -> Responder {
    let inner = qdb(audit, three_rows());
    let listings = Arc::new(AtomicU64::new(0));
    Arc::new(move |req: &SeenRequest| {
        if req.target.contains("diskSize")
            && req.target.contains("table_partitions('ticks')")
            && listings.fetch_add(1, Ordering::SeqCst) > 0
        {
            return (
                200,
                Vec::new(),
                b"{\"columns\":[{\"name\":\"name\"},{\"name\":\"diskSize\"}],\"dataset\":[]}"
                    .to_vec(),
            );
        }
        inner(req)
    })
}

/// Regression (2026-11-14 review, CRITICAL): an hour the archiver dropped
/// while the export ran is never exported as an empty hour and never left
/// out. With its verified audit row it is listed from the archive copy; with
/// none yet the day is refused (no DONE).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_hour_dropped_mid_export_is_listed_or_refused_never_sealed_empty() {
    use sha2::Digest as _;
    let digest: [u8; 32] = sha2::Sha256::digest(b"bulk").into();
    for with_audit in [false, true] {
        let audit: &'static str = if with_audit {
            Box::leak(
                format!(
                    "{{\"columns\":[],\"dataset\":[{}]}}",
                    audit_row("ticks", PART, 2_000, &digest)
                )
                .into_boxed_str(),
            )
        } else {
            NO_AUDIT
        };
        let objects: StubObjects = Arc::new(Mutex::new(HashMap::new()));
        seeded_copy(&objects, "ticks", PART, &digest);
        let (qdb_url, qlog) = spawn_stub(qdb_dropping_after_first_listing(audit)).await;
        let (ilp_url, _) = spawn_stub(ilp_responder(204)).await;
        let (s3_url, s3_log) = spawn_stub(create_only_s3(Arc::clone(&objects))).await;
        let mut cfg = test_retention_cfg(200);
        cfg.brutex_export_enabled = true;
        let archiver = build_archiver(&qdb_url, &ilp_url, &s3_url, cfg).await;
        let mut ex = DailyExporter::from_archiver(archiver);
        let out = run(&mut ex, vec![], false).await;
        assert!(
            !qlog
                .lock()
                .expect("q")
                .iter()
                .any(|r| r.target.starts_with("/exp")),
            "the vanished hour is never exported"
        );
        if with_audit {
            let report = sealed_report(out.expect("sealed")).expect("sealed");
            assert_eq!(report.rows, 2_000);
            assert!(report.complete);
        } else {
            let err = out.expect_err("refused");
            assert!(
                format!("{err:#}").contains("dropped during the export"),
                "{err:#}"
            );
            assert!(
                !puts(&s3_log).iter().any(|p| p.ends_with("/DONE")),
                "no DONE"
            );
        }
    }
}

/// Regression (2026-11-14 review, CRITICAL): the export waits for the shared
/// side of the archive quiesce lock; while the archiver holds the exclusive
/// side the partition is neither exported nor placed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_export_waits_for_the_archive_quiesce_lock() {
    let objects: StubObjects = Arc::new(Mutex::new(HashMap::new()));
    let (archiver, log) = setup(NO_AUDIT, three_rows(), Arc::clone(&objects), true).await;
    let lock: &'static crate::archive_quiesce::ArchiveQuiesce =
        Box::leak(Box::new(crate::archive_quiesce::ArchiveQuiesce::new()));
    let held = lock
        .hold_writers(std::time::Duration::from_secs(1))
        .await
        .expect("archiver side");
    let mut ex = DailyExporter::with_quiesce(archiver, lock, std::time::Duration::from_millis(200));
    let err = run(&mut ex, vec![], false).await.expect_err("lock held");
    assert!(format!("{err:#}").contains("quiesce lock"), "{err:#}");
    assert!(puts(&log).is_empty());
    drop(held);
    assert!(matches!(
        run(&mut ex, vec![], false).await.expect("free"),
        ExportOutcome::Sealed(_)
    ));
}

/// Regression (2026-11-15 audit, exportflow-4, MEDIUM): the exact-gate
/// archiver (no quiesce lock on a day-path partition) and the export never
/// copy one partition at once. While the archive copies it, the export
/// uploads nothing and the attempt fails after its bounded wait; while the
/// export copies it, the archive keeps it and uploads nothing; once free,
/// each proceeds. Before, both copied it and the second upload became a
/// second full copy in S3, kept forever.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_export_and_exact_gate_archive_never_copy_one_partition_at_once() {
    use crate::archive_quiesce::{ArchiveQuiesce, Copier};
    let lock: &'static ArchiveQuiesce = Box::leak(Box::new(ArchiveQuiesce::new()));
    // (a) The archive is copying: the export waits, then gives up.
    let objects: StubObjects = Arc::new(Mutex::new(HashMap::new()));
    let (archiver, log) = setup(NO_AUDIT, three_rows(), Arc::clone(&objects), true).await;
    let archiving = lock
        .try_claim_copy(Copier::Archive, "ticks", PART)
        .expect("archive claim");
    let mut ex = DailyExporter::with_quiesce(archiver, lock, std::time::Duration::from_millis(300));
    let err = run(&mut ex, vec![], false)
        .await
        .expect_err("the archive is copying the partition");
    assert!(format!("{err:#}").contains("kept copying"), "{err:#}");
    assert!(puts(&log).is_empty(), "nothing uploaded: {:?}", puts(&log));
    drop(archiving);
    assert!(matches!(
        run(&mut ex, vec![], false).await.expect("free"),
        ExportOutcome::Sealed(_)
    ));
    // (b) The export is copying: the archive keeps the partition.
    let objects: StubObjects = Arc::new(Mutex::new(HashMap::new()));
    let (archiver, log) = setup(NO_AUDIT, three_rows(), Arc::clone(&objects), true).await;
    let mut archiver =
        archiver.with_test_snapshot_gate(lock, Arc::new(|_, _| InFlightVerdict::Clear));
    let exporting = lock
        .try_claim_copy(Copier::Export, "ticks", PART)
        .expect("export claim");
    let summary = archiver.run_archive_pass().await;
    assert_eq!(summary.verified, 0, "kept while the export copies it");
    assert_eq!(summary.dropped, 0);
    assert!(puts(&log).is_empty(), "nothing uploaded: {:?}", puts(&log));
    drop(exporting);
    let summary = archiver.run_archive_pass().await;
    assert_eq!(summary.verified, 1, "archived once the export let go");
}

/// Regression (2026-11-14 review, HIGH/MEDIUM): `keep_going` turning false
/// (the trading-day window closing) stops the attempt before the next
/// table: nothing sealed, nothing failed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_stop_before_the_window_closes_writes_no_done() {
    let objects: StubObjects = Arc::new(Mutex::new(HashMap::new()));
    let (archiver, log) = setup(NO_AUDIT, three_rows(), Arc::clone(&objects), true).await;
    let mut ex = DailyExporter::from_archiver(archiver);
    let calls = AtomicU64::new(0);
    let go = || calls.fetch_add(1, Ordering::SeqCst) < 1;
    let out = ex
        .export_day(
            day(),
            vec![],
            ExportOptions {
                keep_going: &go,
                time_left: &unbounded,
                floor_for_total: &no_floor,
                open_from: None,
                last_chance: false,
                wal_wait_open: false,
            },
        )
        .await
        .expect("stopped is not an error");
    assert_eq!(out, ExportOutcome::Stopped(StopReason::Window));
    assert!(!puts(&log).iter().any(|p| p.ends_with("/DONE")));
    assert!(!ex.is_sealed(day()).await.expect("head"));
}

/// Regression (2026-11-14 review, MEDIUM, Rule 11): a session day with no
/// `ticks` at all is never sealed complete. It is refused (a replay may
/// still bring the rows) and sealed INCOMPLETE only on the last chance.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_a_day_with_no_ticks_is_never_sealed_complete() {
    let responder = qdb_responder_tables(
        vec![],
        three_rows(),
        UNSORTED,
        Arc::new(|_| (200, wal_tables_body(&[], &[]))),
    );
    let wrapped: Responder = Arc::new(move |req: &SeenRequest| {
        if req.target.contains("FROM partition_archive_audit") {
            return (200, Vec::new(), NO_AUDIT.as_bytes().to_vec());
        }
        responder(req)
    });
    let (qdb_url, _) = spawn_stub(wrapped).await;
    let (ilp_url, _) = spawn_stub(ilp_responder(204)).await;
    let objects: StubObjects = Arc::new(Mutex::new(HashMap::new()));
    let (s3_url, _) = spawn_stub(create_only_s3(Arc::clone(&objects))).await;
    let archiver = build_archiver(&qdb_url, &ilp_url, &s3_url, test_retention_cfg(200)).await;
    let mut ex = DailyExporter::from_archiver(archiver);
    let err = run(&mut ex, vec![], false).await.expect_err("refused");
    assert!(format!("{err:#}").contains("nothing captured"), "{err:#}");
    assert!(!ex.is_sealed(day()).await.expect("head"));
    let report =
        sealed_report(run(&mut ex, vec![], true).await.expect("last chance")).expect("sealed");
    assert!(!report.complete);
    assert_eq!(
        report.incomplete_reasons,
        vec!["no_ticks_captured".to_string()]
    );
}

/// QuestDB stub whose ordered export always fails.
fn qdb_failing_ordered_export() -> Responder {
    let inner = qdb(NO_AUDIT, three_rows());
    Arc::new(move |req: &SeenRequest| {
        if req.target.starts_with("/exp") && req.target.contains("ORDER BY") {
            return (
                500,
                Vec::new(),
                b"{\"error\":\"sort out of memory\"}".to_vec(),
            );
        }
        inner(req)
    })
}

/// Under disk pressure the ordered export failing once falls back to the
/// old query, so freeing the disk never waits on the sort.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_archiver_falls_back_once_to_unordered_export() {
    let inner = qdb(NO_AUDIT, three_rows());
    let responder: Responder = Arc::new(move |req: &SeenRequest| {
        if req.target.starts_with("/exp") && req.target.contains("ORDER BY") {
            return (
                500,
                Vec::new(),
                b"{\"error\":\"sort out of memory\"}".to_vec(),
            );
        }
        inner(req)
    });
    let (qdb_url, qlog) = spawn_stub(responder).await;
    let (ilp_url, _) = spawn_stub(ilp_responder(204)).await;
    let objects: StubObjects = Arc::new(Mutex::new(HashMap::new()));
    // An object already at the canonical key is what makes the archiver sort.
    objects.lock().expect("seed").insert(
        stub_key(&canonical_archive_key("ticks", PART)),
        (7, Some("b3RoZXI=".to_string())),
    );
    let (s3_url, _) = spawn_stub(create_only_s3(Arc::clone(&objects))).await;
    let mut cfg = test_retention_cfg(200);
    cfg.brutex_export_enabled = true;
    cfg.under_disk_pressure = true;
    let mut archiver = build_archiver(&qdb_url, &ilp_url, &s3_url, cfg).await;
    let summary = archiver.run_archive_pass().await;
    assert_eq!(
        summary.verified, 1,
        "the unordered retry archived the partition"
    );
    let exports = export_runs(&qlog);
    assert_eq!(
        exports,
        vec![true, false],
        "one ordered try, then exactly one unordered"
    );
}

/// Regression (2026-11-14 review, MEDIUM): OUTSIDE disk pressure a failed
/// ordered export never falls back to the unordered query (whose bytes can
/// never match the canonical object, so one transient error would leave a
/// permanent full duplicate in S3): the partition is kept and retried.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_failed_ordered_export_keeps_the_partition_outside_pressure() {
    let (qdb_url, qlog) = spawn_stub(qdb_failing_ordered_export()).await;
    let (ilp_url, _) = spawn_stub(ilp_responder(204)).await;
    let objects: StubObjects = Arc::new(Mutex::new(HashMap::new()));
    objects.lock().expect("seed").insert(
        stub_key(&canonical_archive_key("ticks", PART)),
        (7, Some("b3RoZXI=".to_string())),
    );
    let (s3_url, s3_log) = spawn_stub(create_only_s3(Arc::clone(&objects))).await;
    let mut cfg = test_retention_cfg(200);
    cfg.brutex_export_enabled = true;
    let mut archiver = build_archiver(&qdb_url, &ilp_url, &s3_url, cfg).await;
    let summary = archiver.run_archive_pass().await;
    assert_eq!(summary.verified, 0);
    assert_eq!(summary.dropped, 0);
    let exports = export_runs(&qlog);
    assert_eq!(exports, vec![true], "no unordered retry outside pressure");
    assert!(
        puts(&s3_log).is_empty(),
        "no second copy: {:?}",
        puts(&s3_log)
    );
    assert!(!has_sidecar(&objects));
}

/// Regression (2026-11-14 reviews, MEDIUM): every verified archiver copy
/// gets one amend record, whatever the day's DONE state: a first canonical
/// upload, a content-addressed copy and a reuse of the canonical object
/// (an hour an earlier export attempt placed, which a later attempt may not
/// list); with the switch off none.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_archiver_copy_writes_one_amend_record_without_done() {
    for (brutex, seed_other, want) in [(true, false, 1), (true, true, 1), (false, true, 0)] {
        let objects: StubObjects = Arc::new(Mutex::new(HashMap::new()));
        if seed_other {
            objects.lock().expect("seed").insert(
                stub_key(&canonical_archive_key("ticks", PART)),
                (7, Some("b3RoZXI=".to_string())),
            );
        }
        let (mut archiver, _) = setup(NO_AUDIT, three_rows(), Arc::clone(&objects), brutex).await;
        let summary = archiver.run_archive_pass().await;
        assert_eq!(summary.verified, 1);
        assert_eq!(
            amend_count(&objects),
            want,
            "brutex={brutex} seed={seed_other}"
        );
        assert!(
            !objects
                .lock()
                .expect("o")
                .contains_key(&stub_key(&done_key(day())))
        );
    }
    // The export's own object reused by the archive (no DONE yet: attempt 1
    // failed after placing it): the reuse is recorded too.
    let objects: StubObjects = Arc::new(Mutex::new(HashMap::new()));
    let (archiver, _) = setup(NO_AUDIT, three_rows(), Arc::clone(&objects), true).await;
    seal(&mut DailyExporter::from_archiver(archiver), vec![]).await;
    objects
        .lock()
        .expect("o")
        .remove(&stub_key(&done_key(day())));
    let (mut archiver, _) = setup(NO_AUDIT, three_rows(), Arc::clone(&objects), true).await;
    let summary = archiver.run_archive_pass().await;
    assert_eq!(summary.verified, 1);
    assert_eq!(summary.gzip_bytes_uploaded, 0, "a reuse, not an upload");
    assert_eq!(amend_count(&objects), 1, "the reuse has its amend record");
}

/// Regression (2026-11-14 review, MEDIUM): an amend record that cannot be
/// written withholds the drop (the partition stays for the next pass).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_amend_failure_keeps_the_partition() {
    let objects: StubObjects = Arc::new(Mutex::new(HashMap::new()));
    let inner = create_only_s3(Arc::clone(&objects));
    let s3: Responder = Arc::new(move |req: &SeenRequest| {
        if req.method == "PUT" && req.target.contains("/_daily/") {
            return (
                503,
                Vec::new(),
                b"<Error><Code>SlowDown</Code></Error>".to_vec(),
            );
        }
        inner(req)
    });
    let (qdb_url, qlog) = spawn_stub(qdb(NO_AUDIT, three_rows())).await;
    let (ilp_url, _) = spawn_stub(ilp_responder(204)).await;
    let (s3_url, _) = spawn_stub(s3).await;
    let mut cfg = test_retention_cfg(200);
    cfg.brutex_export_enabled = true;
    let mut archiver = build_archiver(&qdb_url, &ilp_url, &s3_url, cfg).await;
    let summary = archiver.run_archive_pass().await;
    assert_eq!(summary.dropped, 0, "drop withheld");
    assert!(
        !qlog
            .lock()
            .expect("q")
            .iter()
            .any(|r| r.target.contains("DROP PARTITION")),
        "no DROP sent"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_pending_reasons_name_a_lagging_table() {
    let responder = qdb_responder_tables(
        vec![("ticks", vec![PART])],
        three_rows(),
        UNSORTED,
        Arc::new(|_| (200, wal_tables_body(&[], &["ticks"]))),
    );
    let (qdb_url, _) = spawn_stub(responder).await;
    let (ilp_url, _) = spawn_stub(ilp_responder(204)).await;
    let (s3_url, _) = spawn_stub(create_only_s3(Arc::new(Mutex::new(HashMap::new())))).await;
    let archiver = build_archiver(&qdb_url, &ilp_url, &s3_url, test_retention_cfg(200)).await;
    let reasons = DailyExporter::from_archiver(archiver)
        .pending_reasons()
        .await;
    assert!(
        reasons.contains(&"wal_not_applied:ticks".to_string()),
        "{reasons:?}"
    );
}

/// Regression (2026-11-14 review, MEDIUM): `partition_archive_audit` not
/// applied is a reason, because its verified rows are how the export lists
/// an hour the archiver already dropped.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_pending_reasons_name_a_lagging_archive_audit_table() {
    let body = "{\"columns\":[{\"name\":\"name\"},{\"name\":\"suspended\"},\
                {\"name\":\"writerTxn\"},{\"name\":\"sequencerTxn\"}],\
                \"dataset\":[[\"partition_archive_audit\",false,5,7],[\"ticks\",false,7,7]]}";
    let responder = qdb_responder_tables(
        vec![("ticks", vec![PART])],
        three_rows(),
        UNSORTED,
        Arc::new(move |_| (200, body.to_string())),
    );
    let (qdb_url, _) = spawn_stub(responder).await;
    let (ilp_url, _) = spawn_stub(ilp_responder(204)).await;
    let (s3_url, _) = spawn_stub(create_only_s3(Arc::new(Mutex::new(HashMap::new())))).await;
    let archiver = build_archiver(&qdb_url, &ilp_url, &s3_url, test_retention_cfg(200)).await;
    let reasons = DailyExporter::from_archiver(archiver)
        .pending_reasons()
        .await;
    assert!(
        reasons.contains(&"wal_not_applied:partition_archive_audit".to_string()),
        "{reasons:?}"
    );
    assert!(!reasons.contains(&"wal_not_applied:ticks".to_string()));
}

/// Regression (2026-11-14 review, HIGH): with less than the after-close floor
/// plus the partition's size free the export stops (not a failure) before
/// it takes the lock or exports anything.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_export_stops_when_the_disk_is_below_the_floor() {
    let objects: StubObjects = Arc::new(Mutex::new(HashMap::new()));
    let (qdb_url, qlog) = spawn_stub(qdb(NO_AUDIT, three_rows())).await;
    let (ilp_url, _) = spawn_stub(ilp_responder(204)).await;
    let (s3_url, s3_log) = spawn_stub(create_only_s3(Arc::clone(&objects))).await;
    let archiver = build_archiver(&qdb_url, &ilp_url, &s3_url, test_retention_cfg(200)).await;
    let mut ex = DailyExporter::from_archiver(archiver);
    let all = |total: u64| total;
    let out = run_with(&mut ex, &unbounded, &all)
        .await
        .expect("not an error");
    assert_eq!(out, ExportOutcome::Stopped(StopReason::Disk));
    assert!(
        !qlog
            .lock()
            .expect("q")
            .iter()
            .any(|r| r.target.starts_with("/exp")),
        "nothing exported"
    );
    assert!(puts(&s3_log).is_empty());
}

/// Regression (2026-11-14 evening audit, MEDIUM): free space is checked again
/// right after the quiesce lock is taken (the wait can last minutes, and a
/// writer beside the export can fill the disk meanwhile). Fine before the
/// lock and short after it: the lock is released, the export stops for disk
/// (not a failure), and nothing is exported or uploaded.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_export_partition_quiesced_rechecks_the_disk_after_taking_the_lock() {
    let objects: StubObjects = Arc::new(Mutex::new(HashMap::new()));
    let (qdb_url, qlog) = spawn_stub(qdb(NO_AUDIT, three_rows())).await;
    let (ilp_url, _) = spawn_stub(ilp_responder(204)).await;
    let (s3_url, s3_log) = spawn_stub(create_only_s3(Arc::clone(&objects))).await;
    let archiver = build_archiver(&qdb_url, &ilp_url, &s3_url, test_retention_cfg(200)).await;
    let lock: &'static crate::archive_quiesce::ArchiveQuiesce =
        Box::leak(Box::new(crate::archive_quiesce::ArchiveQuiesce::new()));
    let mut ex = DailyExporter::with_quiesce(archiver, lock, std::time::Duration::from_secs(5));
    // The first check (before the lock) sees no floor; every later one (after
    // the lock) sees the whole volume as floor: the disk filled meanwhile.
    let calls = std::sync::atomic::AtomicUsize::new(0);
    let fills = |total: u64| {
        if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            0
        } else {
            total
        }
    };
    let out = run_with(&mut ex, &unbounded, &fills)
        .await
        .expect("not an error");
    assert_eq!(out, ExportOutcome::Stopped(StopReason::Disk));
    assert!(
        calls.load(std::sync::atomic::Ordering::SeqCst) >= 2,
        "checked before and after the lock"
    );
    assert!(
        !qlog
            .lock()
            .expect("q")
            .iter()
            .any(|r| r.target.starts_with("/exp")),
        "nothing exported"
    );
    assert!(puts(&s3_log).is_empty(), "nothing uploaded");
    assert!(
        lock.hold_writers(std::time::Duration::from_millis(200))
            .await
            .is_some(),
        "the shared side was released"
    );
}

/// Regression (2026-11-14 review, MEDIUM): a partition never starts with
/// less than its worst case left before 08:30, and a lock wait cut by that
/// clock is a stop, never a failure and never a sort in the session.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_export_never_starts_a_partition_it_cannot_finish_before_0830() {
    let objects: StubObjects = Arc::new(Mutex::new(HashMap::new()));
    let (qdb_url, qlog) = spawn_stub(qdb(NO_AUDIT, three_rows())).await;
    let (ilp_url, _) = spawn_stub(ilp_responder(204)).await;
    let (s3_url, s3_log) = spawn_stub(create_only_s3(Arc::clone(&objects))).await;
    let archiver = build_archiver(&qdb_url, &ilp_url, &s3_url, test_retention_cfg(200)).await;
    let mut ex = DailyExporter::from_archiver(archiver);
    let short = || {
        Some(std::time::Duration::from_secs(
            EXPORT_PARTITION_WORST_SECS - 1,
        ))
    };
    let out = run_with(&mut ex, &short, &no_floor)
        .await
        .expect("not an error");
    assert_eq!(out, ExportOutcome::Stopped(StopReason::Window));
    assert!(
        !qlog
            .lock()
            .expect("q")
            .iter()
            .any(|r| r.target.starts_with("/exp")),
        "nothing exported"
    );
    assert!(puts(&s3_log).is_empty());

    // Enough for the partition but not for the full lock wait: the archiver
    // holds the lock, the wait is cut to the 200 ms left over, and the
    // attempt stops instead of failing.
    let lock: &'static crate::archive_quiesce::ArchiveQuiesce =
        Box::leak(Box::new(crate::archive_quiesce::ArchiveQuiesce::new()));
    let held = lock
        .hold_writers(std::time::Duration::from_secs(1))
        .await
        .expect("archiver side");
    let (archiver, _) = setup(NO_AUDIT, three_rows(), Arc::clone(&objects), true).await;
    let mut ex = DailyExporter::with_quiesce(archiver, lock, std::time::Duration::from_secs(900));
    let tight = || {
        Some(
            std::time::Duration::from_secs(EXPORT_PARTITION_WORST_SECS)
                + std::time::Duration::from_millis(200),
        )
    };
    let out = run_with(&mut ex, &tight, &no_floor)
        .await
        .expect("a stop, not an error");
    assert_eq!(out, ExportOutcome::Stopped(StopReason::Window));
    drop(held);
}

/// QuestDB stub for the exact-gate archiver dropping [`PART`] while the
/// export reads it (`process_one` takes no quiesce lock): the size listing
/// shows it for the first two calls (the table listing and the re-list
/// under the lock), then not; every recount reads 0 rows.
fn qdb_dropped_by_the_exact_gate_mid_export(audit: &'static str) -> Responder {
    let inner = qdb(audit, Arc::new(|_| (0, None)));
    let listings = Arc::new(AtomicU64::new(0));
    Arc::new(move |req: &SeenRequest| {
        if req.target.contains("diskSize")
            && req.target.contains("table_partitions('ticks')")
            && listings.fetch_add(1, Ordering::SeqCst) >= 2
        {
            return (
                200,
                Vec::new(),
                b"{\"columns\":[{\"name\":\"name\"},{\"name\":\"diskSize\"}],\"dataset\":[]}"
                    .to_vec(),
            );
        }
        inner(req)
    })
}

/// Regression (2026-11-14 third review, MEDIUM): a partition the exact-gate
/// archiver drops (without the quiesce lock) while the export reads it is
/// recorded as dropped mid-export and listed from its verified copy; it was
/// a failed attempt (recount mismatch, then 0 rows), and three such races
/// gave up the day.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_partition_dropped_without_the_lock_mid_export_is_not_a_failure() {
    use sha2::Digest as _;
    let digest: [u8; 32] = sha2::Sha256::digest(b"bulk").into();
    let audit: &'static str = Box::leak(
        format!(
            "{{\"columns\":[],\"dataset\":[{}]}}",
            audit_row("ticks", PART, 2_000, &digest)
        )
        .into_boxed_str(),
    );
    let objects: StubObjects = Arc::new(Mutex::new(HashMap::new()));
    seeded_copy(&objects, "ticks", PART, &digest);
    let (qdb_url, qlog) = spawn_stub(qdb_dropped_by_the_exact_gate_mid_export(audit)).await;
    let (ilp_url, _) = spawn_stub(ilp_responder(204)).await;
    let (s3_url, s3_log) = spawn_stub(create_only_s3(Arc::clone(&objects))).await;
    let mut cfg = test_retention_cfg(200);
    cfg.brutex_export_enabled = true;
    let archiver = build_archiver(&qdb_url, &ilp_url, &s3_url, cfg).await;
    let mut ex = DailyExporter::from_archiver(archiver);
    let report =
        sealed_report(run(&mut ex, vec![], false).await.expect("not a failure")).expect("sealed");
    assert_eq!(report.rows, 2_000, "listed from the archive copy");
    assert!(report.complete);
    assert!(
        qlog.lock()
            .expect("q")
            .iter()
            .any(|r| r.target.starts_with("/exp")),
        "the export did run before the drop"
    );
    assert!(
        !puts(&s3_log)
            .iter()
            .any(|p| p.ends_with("ticks/2026-04-01T09.csv.gz")),
        "no partial object placed"
    );
}

/// Regression (2026-11-14 third review, MEDIUM): a FAILED HeadObject on the
/// canonical key is "may exist", so the archiver sorts and reuses the
/// export's object; read as absent it exported unordered and wrote a second
/// full copy kept forever.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_archiver_head_failure_still_orders_and_reuses() {
    let objects: StubObjects = Arc::new(Mutex::new(HashMap::new()));
    let (archiver, _) = setup(NO_AUDIT, three_rows(), Arc::clone(&objects), true).await;
    seal(&mut DailyExporter::from_archiver(archiver), vec![]).await;
    let inner = create_only_s3(Arc::clone(&objects));
    let failed_once = Arc::new(AtomicU64::new(0));
    let canonical = format!("/{}", stub_key(&canonical_archive_key("ticks", PART)));
    let s3: Responder = Arc::new(move |req: &SeenRequest| {
        if req.method == "HEAD"
            && req.target.split('?').next() == Some(canonical.as_str())
            && failed_once.fetch_add(1, Ordering::SeqCst) == 0
        {
            return (403, vec![("content-length".into(), "0".into())], Vec::new());
        }
        inner(req)
    });
    let (qdb_url, qlog) = spawn_stub(qdb(NO_AUDIT, three_rows())).await;
    let (ilp_url, _) = spawn_stub(ilp_responder(204)).await;
    let (s3_url, _) = spawn_stub(s3).await;
    let mut cfg = test_retention_cfg(200);
    cfg.brutex_export_enabled = true;
    let mut archiver = build_archiver(&qdb_url, &ilp_url, &s3_url, cfg).await;
    let summary = archiver.run_archive_pass().await;
    assert_eq!(summary.verified, 1);
    let exports = export_runs(&qlog);
    assert_eq!(exports, vec![true], "the failed HEAD still orders");
    assert_eq!(summary.gzip_bytes_uploaded, 0, "the export's object reused");
    assert!(!has_sidecar(&objects), "no second copy");
}

/// Regression (2026-11-14 third review, MEDIUM x2): on the session day the
/// arrival-time tables' hours that may still take rows are left out (never
/// exported, never placed at their canonical key), and the manifest names
/// them; the hours before the cut are exported as usual.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_open_arrival_hours_are_left_out_of_the_session_day() {
    let late = "2026-04-01T16";
    let inner = qdb_responder_tables(
        vec![("ticks", vec![PART]), ("tick_quotes", vec![PART, late])],
        three_rows(),
        UNSORTED,
        Arc::new(|_| (200, wal_tables_body(&[], &[]))),
    );
    let responder: Responder = Arc::new(move |req: &SeenRequest| {
        if req.target.starts_with("/exp") && req.target.contains("ORDER BY") {
            return (200, Vec::new(), stub_export_body(&req.target, SORTED));
        }
        if req.target.contains("FROM partition_archive_audit") {
            return (200, Vec::new(), NO_AUDIT.as_bytes().to_vec());
        }
        inner(req)
    });
    let (qdb_url, qlog) = spawn_stub(responder).await;
    let (ilp_url, _) = spawn_stub(ilp_responder(204)).await;
    let objects: StubObjects = Arc::new(Mutex::new(HashMap::new()));
    let (s3_url, s3_log) = spawn_stub(create_only_s3(Arc::clone(&objects))).await;
    let archiver = build_archiver(&qdb_url, &ilp_url, &s3_url, test_retention_cfg(200)).await;
    let mut ex = DailyExporter::from_archiver(archiver);
    let go = || true;
    let cut = day().and_hms_opt(16, 0, 0);
    let out = ex
        .export_day(
            day(),
            vec![],
            ExportOptions {
                keep_going: &go,
                time_left: &unbounded,
                floor_for_total: &no_floor,
                open_from: cut,
                last_chance: false,
                wal_wait_open: false,
            },
        )
        .await
        .expect("sealed");
    let report = sealed_report(out).expect("sealed");
    assert_eq!(report.objects, 2, "ticks T09 and tick_quotes T09 only");
    assert!(report.complete);
    assert!(
        !qlog
            .lock()
            .expect("q")
            .iter()
            .any(|r| r.target.starts_with("/exp")
                && r.target.contains("tick_quotes")
                && r.target.contains("2026-04-01T16:00")),
        "the open hour is never exported"
    );
    assert!(
        !puts(&s3_log)
            .iter()
            .any(|p| p.ends_with(&format!("tick_quotes/{late}.csv.gz"))),
        "nothing placed at the open hour's key"
    );
}

/// The second hour every pressure-order test lists beside [`PART`].
const PART_LATER: &str = "2026-04-01T10";

/// An archiver for a disk-pressure pass inside the trading-day window
/// (at most one partition, as the in-session gate sets it) over `ticks`
/// hours [`PART`] and [`PART_LATER`].
async fn in_session_pressure_archiver(
    objects: &StubObjects,
) -> (PartitionArchiver, Arc<Mutex<Vec<SeenRequest>>>) {
    pressure_archiver(objects, 200, Some(1)).await
}

/// The same pass with a per-run cap of `max_per_run` and the caller's pass
/// cap `pass_cap` (`None`: no cap, as a pre-open pass from 08:30 to 08:45
/// or a pass before a weekend Muhurat gate has).
async fn pressure_archiver(
    objects: &StubObjects,
    max_per_run: u32,
    pass_cap: Option<u32>,
) -> (PartitionArchiver, Arc<Mutex<Vec<SeenRequest>>>) {
    let responder = qdb_responder_tables(
        vec![("ticks", vec![PART, PART_LATER])],
        three_rows(),
        UNSORTED,
        Arc::new(|_| (200, wal_tables_body(&[], &[]))),
    );
    let (qdb_url, qlog) = spawn_stub(responder).await;
    let (ilp_url, _) = spawn_stub(ilp_responder(204)).await;
    let (s3_url, _) = spawn_stub(create_only_s3(Arc::clone(objects))).await;
    let mut cfg = test_retention_cfg(max_per_run);
    cfg.under_disk_pressure = true;
    let mut archiver = build_archiver(&qdb_url, &ilp_url, &s3_url, cfg)
        .await
        .with_pass_limits(crate::partition_archive::ArchivePassLimits {
            max_partitions: pass_cap,
            ..crate::partition_archive::ArchivePassLimits::default()
        });
    archiver.trading_window_now = Arc::new(|| true);
    (archiver, qlog)
}

/// Places an object (the export's ordered copy) at `partition`'s canonical
/// key of `ticks`.
fn place_export_object(objects: &StubObjects, partition: &str) {
    objects.lock().expect("o").insert(
        stub_key(&canonical_archive_key("ticks", partition)),
        (64, Some("ZXhwb3J0LW9yZGVyZWQtY29weQ==".to_string())),
    );
}

/// The partitions a pass sent a DROP for.
fn dropped_partitions(qlog: &Arc<Mutex<Vec<SeenRequest>>>) -> Vec<String> {
    qlog.lock()
        .expect("q")
        .iter()
        .filter(|r| r.target.contains("DROP PARTITION"))
        .map(|r| {
            if r.target.contains(PART_LATER) {
                PART_LATER.to_string()
            } else {
                PART.to_string()
            }
        })
        .collect()
}

/// Regression (2026-11-15, Quote 60 open limit): an in-session pressure pass
/// takes the hour with NOTHING at its canonical key before an older hour the
/// export already placed, so freeing space writes no second copy.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_regression_in_session_pressure_prefers_an_unexported_hour() {
    let objects: StubObjects = Arc::new(Mutex::new(HashMap::new()));
    place_export_object(&objects, PART);
    let (mut archiver, qlog) = in_session_pressure_archiver(&objects).await;
    let summary = archiver.run_archive_pass().await;
    assert_eq!(summary.dropped, 1, "{summary:?}");
    assert_eq!(dropped_partitions(&qlog), vec![PART_LATER.to_string()]);
    assert!(!has_sidecar(&objects), "no second copy: {:?}", objects);
    assert!(
        objects
            .lock()
            .expect("o")
            .contains_key(&stub_key(&canonical_archive_key("ticks", PART_LATER))),
        "the unexported hour went to its canonical key"
    );
}

/// With every candidate already exported the in-session pressure pass still
/// frees space: it takes the oldest, at the cost of one content-addressed
/// copy (the remaining unavoidable case).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_in_session_pressure_with_only_exported_hours_still_frees_space() {
    let objects: StubObjects = Arc::new(Mutex::new(HashMap::new()));
    place_export_object(&objects, PART);
    place_export_object(&objects, PART_LATER);
    let (mut archiver, qlog) = in_session_pressure_archiver(&objects).await;
    let summary = archiver.run_archive_pass().await;
    assert_eq!(summary.dropped, 1, "{summary:?}");
    assert_eq!(dropped_partitions(&qlog), vec![PART.to_string()]);
    assert!(has_sidecar(&objects), "the unavoidable copy");
}

/// Regression (2026-11-15 review): the not-yet-exported hour is chosen
/// BEFORE the per-run cap. With a cap of one, cutting first kept only the
/// oldest hour (already exported) and the pass wrote a second copy of it
/// while the newer, unexported hour was on the box.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_regression_unexported_hour_survives_the_per_run_cap() {
    let objects: StubObjects = Arc::new(Mutex::new(HashMap::new()));
    place_export_object(&objects, PART);
    let (mut archiver, qlog) = pressure_archiver(&objects, 1, None).await;
    let summary = archiver.run_archive_pass().await;
    assert_eq!(summary.dropped, 1, "{summary:?}");
    assert_eq!(dropped_partitions(&qlog), vec![PART_LATER.to_string()]);
    assert!(!has_sidecar(&objects), "no second copy: {:?}", objects);
}

/// Regression (2026-11-15 review): an uncapped pressure pass inside the
/// no-sort window (08:30 to 08:45, or before a weekend Muhurat gate) stops
/// taking exported hours once an unexported one was dropped; the exported
/// hour is left for a later pass (held by the gate) instead of being copied
/// a second time.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_regression_uncapped_pressure_pass_skips_exported_after_a_fresh_drop() {
    let objects: StubObjects = Arc::new(Mutex::new(HashMap::new()));
    place_export_object(&objects, PART);
    let (mut archiver, qlog) = pressure_archiver(&objects, 200, None).await;
    let summary = archiver.run_archive_pass().await;
    assert_eq!(summary.dropped, 1, "{summary:?}");
    assert_eq!(summary.held_by_gate, 1, "{summary:?}");
    assert_eq!(dropped_partitions(&qlog), vec![PART_LATER.to_string()]);
    assert!(!has_sidecar(&objects), "no second copy: {:?}", objects);
}

/// Regression (daily-universe Quote 63, 2026-11-20): a held day's partition
/// is neither copied nor dropped by the archive pass, and the export (even a
/// last-chance run) writes no object, manifest or DONE, until a verified
/// repair's `.done` releases it; then both run as usual.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_regression_held_day_archive_pass_and_export_day_write_nothing_until_done() {
    let scratch = std::env::temp_dir().join(format!(
        "tv-held-day-stub-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
    ));
    let held = crate::held_days::HeldDays::with_dirs(
        vec![day()],
        scratch.join("held-days"),
        scratch.join("day-repair"),
    )
    // Today pinned after the `.done` below (a later `.done` releases nothing).
    .with_today(day() + chrono::TimeDelta::days(30));
    let objects: StubObjects = Arc::new(Mutex::new(HashMap::new()));
    let (archiver, log) = setup(NO_AUDIT, three_rows(), Arc::clone(&objects), true).await;
    let mut archiver = archiver.with_test_held_days(held.clone());
    let summary = archiver.run_archive_pass().await;
    assert!(summary.pass_ran, "{summary:?}");
    assert_eq!(summary.held_day, 1, "{summary:?}");
    assert_eq!(summary.verified, 0, "{summary:?}");
    assert_eq!(summary.dropped, 0, "{summary:?}");
    let mut ex = DailyExporter::from_archiver(archiver);
    let out = run(&mut ex, vec![], true).await.expect("held export");
    assert_eq!(out, ExportOutcome::Stopped(StopReason::Held));
    assert!(puts(&log).is_empty(), "nothing written: {:?}", puts(&log));
    assert!(objects.lock().expect("o").is_empty());

    // The repair's verify passed: the hold releases on both paths.
    crate::held_days::write_day_marker(
        held.done_dir(),
        crate::held_days::MarkerKind::Done,
        day(),
        day() + chrono::TimeDelta::days(4),
        "verified",
    )
    .expect("done marker");
    let report = seal(&mut ex, vec![]).await;
    assert!(report.sealed_by_this_run && report.rows == 3, "{report:?}");
    // Hostile review 2026-11-20: with the export on, the archiver waits for
    // the export to seal the released day (`.exported`) before it copies.
    let waiting = held
        .clone()
        .with_export_first(true)
        .with_today(day() + chrono::TimeDelta::days(5));
    let (archiver, _log) = setup(NO_AUDIT, three_rows(), Arc::clone(&objects), true).await;
    let mut archiver = archiver.with_test_held_days(waiting.clone());
    let summary = archiver.run_archive_pass().await;
    assert_eq!(summary.held_day, 1, "{summary:?}");
    assert_eq!(summary.verified, 0, "{summary:?}");
    assert!(waiting.note_exported(day()).expect("exported marker"));
    let (archiver, _log) = setup(NO_AUDIT, three_rows(), Arc::clone(&objects), true).await;
    let mut archiver = archiver.with_test_held_days(waiting);
    let summary = archiver.run_archive_pass().await;
    assert_eq!(summary.held_day, 0, "{summary:?}");
    assert_eq!(summary.verified, 1, "{summary:?}");
    let _ = std::fs::remove_dir_all(&scratch);
}

/// Hostile review 2026-11-20: a `.hold` written while a pass runs stops the
/// copy at the next held-kind partition (`held_since_pass_start`), counted
/// once on `held_day`; a table that is never held reads no file.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_held_since_pass_start_counts_a_hold_written_mid_pass() {
    let scratch = std::env::temp_dir().join(format!(
        "tv-held-mid-pass-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
    ));
    let held = crate::held_days::HeldDays::with_dirs(
        Vec::new(),
        scratch.join("held-days"),
        scratch.join("day-repair"),
    );
    let objects: StubObjects = Arc::new(Mutex::new(HashMap::new()));
    let (archiver, _log) = setup(NO_AUDIT, three_rows(), objects, true).await;
    let archiver = archiver.with_test_held_days(held.clone());
    let mut summary = ArchiveRunSummary::default();
    let partition = format!("{}T10", day().format("%Y-%m-%d"));
    assert!(!archiver.held_since_pass_start("ticks", &partition, &mut summary));
    crate::held_days::write_day_marker(
        held.hold_dir(),
        crate::held_days::MarkerKind::Hold,
        day(),
        day(),
        "feed time page",
    )
    .expect("hold marker");
    assert!(archiver.held_since_pass_start("ticks", &partition, &mut summary));
    assert!(!archiver.held_since_pass_start("market_depth_book", &partition, &mut summary));
    assert_eq!(summary.held_day, 1, "{summary:?}");
    let _ = std::fs::remove_dir_all(&scratch);
}

/// One verified audit row with its `ts` (IST written as Z).
fn audit_row_at(table: &str, partition: &str, rows: u64, digest: &[u8; 32], ts: &str) -> String {
    format!(
        "[\"{table}\",\"{partition}\",\"questdb-partitions/{table}/{partition}.csv.gz\",{rows},9,\"{}\",\"{ts}\"]",
        crate::s3_cold::hex_encode(digest)
    )
}

/// Quote 63 tool, Brutex row (2026-11-21): on a day a verified repair
/// released, an archiver copy of a held-kind table recorded before 00:00
/// IST of the `.done` date is left out of the manifest's partitions (it is
/// listed under `superseded_by_repair` instead); a copy after the cutoff and
/// a depth copy stay. The same copies on a day never held are all listed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_regression_released_day_leaves_pre_repair_copies_out_of_the_manifest() {
    use sha2::Digest as _;
    let digest: [u8; 32] = sha2::Sha256::digest(b"old").into();
    let audit: &'static str = Box::leak(
        format!(
            "{{\"columns\":[],\"dataset\":[{},{},{}]}}",
            audit_row_at(
                "ticks",
                "2026-04-01T10",
                100,
                &digest,
                "2026-04-02T10:00:00.000000Z"
            ),
            audit_row_at(
                "ticks",
                "2026-04-01T11",
                7,
                &digest,
                "2026-04-06T10:00:00.000000Z"
            ),
            audit_row_at(
                "market_depth",
                "2026-04-01T10",
                42,
                &digest,
                "2026-04-02T10:00:00.000000Z"
            ),
        )
        .into_boxed_str(),
    );
    let seed = |objects: &StubObjects| {
        seeded_copy(objects, "ticks", "2026-04-01T10", &digest);
        seeded_copy(objects, "ticks", "2026-04-01T11", &digest);
        seeded_copy(objects, "market_depth", "2026-04-01T10", &digest);
    };

    // Control: a day never held lists every verified copy.
    let objects: StubObjects = Arc::new(Mutex::new(HashMap::new()));
    seed(&objects);
    let (archiver, _) = setup(audit, three_rows(), Arc::clone(&objects), true).await;
    let report = seal(&mut DailyExporter::from_archiver(archiver), vec![]).await;
    assert_eq!(report.objects, 4, "{report:?}");
    assert_eq!(report.rows, 3 + 100 + 7 + 42);

    // Released: the `.done` was written on 5 Apr, so the 2 Apr ticks copy is
    // superseded and the 6 Apr one is kept.
    let scratch = std::env::temp_dir().join(format!(
        "tv-released-manifest-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
    ));
    let held = crate::held_days::HeldDays::with_dirs(
        vec![day()],
        scratch.join("held-days"),
        scratch.join("day-repair"),
    )
    .with_today(day() + chrono::TimeDelta::days(30));
    crate::held_days::write_day_marker(
        held.done_dir(),
        crate::held_days::MarkerKind::Done,
        day(),
        day() + chrono::TimeDelta::days(4),
        "verified",
    )
    .expect("done marker");
    let objects: StubObjects = Arc::new(Mutex::new(HashMap::new()));
    seed(&objects);
    let (archiver, _) = setup(audit, three_rows(), Arc::clone(&objects), true).await;
    let archiver = archiver.with_test_held_days(held);
    let report = seal(&mut DailyExporter::from_archiver(archiver), vec![]).await;
    assert_eq!(
        report.objects, 3,
        "the pre-repair ticks copy is out: {report:?}"
    );
    assert_eq!(report.rows, 3 + 7 + 42);
    assert!(report.sealed_by_this_run, "{report:?}");
    let _ = std::fs::remove_dir_all(&scratch);
}

/// Regression (2026-12-24 audit, id 82): while the caller would still wait for
/// a table's WAL, a table that is behind stops the attempt (nothing exported,
/// no DONE); once that wait is over the day is sealed and the table named.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_export_stops_for_a_lagging_wal_while_the_wait_is_open() {
    let lagging = qdb_responder_tables(
        vec![("ticks", vec![PART])],
        three_rows(),
        UNSORTED,
        Arc::new(|_| (200, wal_tables_body(&[], &["ticks"]))),
    );
    let sorted = qdb(NO_AUDIT, three_rows());
    let responder: Responder = Arc::new(move |req: &SeenRequest| {
        if req.target.contains("wal_tables()") {
            lagging(req)
        } else {
            sorted(req)
        }
    });
    let (qdb_url, qlog) = spawn_stub(responder).await;
    let (ilp_url, _) = spawn_stub(ilp_responder(204)).await;
    let objects: StubObjects = Arc::new(Mutex::new(HashMap::new()));
    let (s3_url, s3_log) = spawn_stub(create_only_s3(Arc::clone(&objects))).await;
    let mut cfg = test_retention_cfg(200);
    cfg.archive_wal_snapshot_wait_secs = 0; // no polls: judged at once
    let archiver = build_archiver(&qdb_url, &ilp_url, &s3_url, cfg).await;
    let mut ex = DailyExporter::from_archiver(archiver);
    let go = || true;
    let opts = ExportOptions {
        keep_going: &go,
        time_left: &unbounded,
        floor_for_total: &no_floor,
        open_from: None,
        last_chance: false,
        wal_wait_open: true,
    };
    let out = ex.export_day(day(), vec![], opts).await.expect("a stop");
    assert_eq!(out, ExportOutcome::Stopped(StopReason::WalBehind));
    assert!(
        export_runs(&qlog).is_empty() && puts(&s3_log).is_empty(),
        "nothing exported, no manifest, no DONE"
    );

    let report = sealed_report(
        ex.export_day(
            day(),
            vec![],
            ExportOptions {
                wal_wait_open: false,
                ..opts
            },
        )
        .await
        .expect("sealed"),
    )
    .expect("sealed");
    assert!(!report.complete);
    assert_eq!(
        report.incomplete_reasons,
        vec!["wal_not_applied:ticks".to_string()]
    );
}

/// Regression (2026-12-24 audit, id 83): after a stop for disk the next
/// attempt of the day starts only once the partition it stopped at fits, so a
/// disk that stays short never exports the placed partitions again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_retry_after_a_disk_stop_exports_nothing_while_the_disk_stays_short() {
    let objects: StubObjects = Arc::new(Mutex::new(HashMap::new()));
    let responder = qdb_responder_tables(
        vec![("ticks", vec![PART, PART_LATER])],
        three_rows(),
        UNSORTED,
        Arc::new(|_| (200, wal_tables_body(&[], &[]))),
    );
    let sorted = qdb(NO_AUDIT, three_rows());
    let (qdb_url, qlog) = spawn_stub(Arc::new(move |req: &SeenRequest| {
        if req.target.starts_with("/exp") || req.target.contains("FROM partition_archive_audit") {
            sorted(req)
        } else {
            responder(req)
        }
    }))
    .await;
    let (ilp_url, _) = spawn_stub(ilp_responder(204)).await;
    let (s3_url, _) = spawn_stub(create_only_s3(Arc::clone(&objects))).await;
    let archiver = build_archiver(&qdb_url, &ilp_url, &s3_url, test_retention_cfg(200)).await;
    let mut ex = DailyExporter::from_archiver(archiver);
    // Room for the first partition (one look before the lock, one after),
    // then none.
    let looks = std::sync::atomic::AtomicUsize::new(0);
    let fills = |total: u64| {
        if looks.fetch_add(1, Ordering::SeqCst) < 2 {
            0
        } else {
            total
        }
    };
    let out = run_with(&mut ex, &unbounded, &fills).await.expect("a stop");
    assert_eq!(out, ExportOutcome::Stopped(StopReason::Disk));
    let first = export_runs(&qlog).len();
    assert!(first > 0, "the first partition was exported");
    let out = run_with(&mut ex, &unbounded, &fills).await.expect("a stop");
    assert_eq!(out, ExportOutcome::Stopped(StopReason::Disk));
    assert_eq!(
        export_runs(&qlog).len(),
        first,
        "the short disk exported the first partition again"
    );
    // Room again: the day is exported and sealed.
    let out = run_with(&mut ex, &unbounded, &no_floor)
        .await
        .expect("sealed");
    assert!(matches!(out, ExportOutcome::Sealed(_)));
}

/// Regression (2026-12-24 audit, id 78): a partition whose first copy went up
/// unsorted and whose drop was withheld is exported unsorted again, so the
/// retry reuses the object; sorted, it stored a second full copy for good.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_retry_after_a_withheld_drop_keeps_the_first_copys_row_order() {
    let objects: StubObjects = Arc::new(Mutex::new(HashMap::new()));
    let inner = create_only_s3(Arc::clone(&objects));
    let amend_refused = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let refuse = Arc::clone(&amend_refused);
    // Without the amend record the drop is withheld.
    let s3: Responder = Arc::new(move |req: &SeenRequest| {
        if refuse.load(Ordering::SeqCst) && req.method == "PUT" && req.target.contains("/_daily/") {
            return (
                403,
                Vec::new(),
                b"<Error><Code>AccessDenied</Code></Error>".to_vec(),
            );
        }
        inner(req)
    });
    let (qdb_url, qlog) = spawn_stub(qdb(NO_AUDIT, three_rows())).await;
    let (ilp_url, _) = spawn_stub(ilp_responder(204)).await;
    let (s3_url, _) = spawn_stub(s3).await;
    let mut cfg = test_retention_cfg(200);
    cfg.brutex_export_enabled = true;
    let mut archiver = build_archiver(&qdb_url, &ilp_url, &s3_url, cfg).await;
    let summary = archiver.run_archive_pass().await;
    assert_eq!((summary.verified, summary.dropped), (1, 0), "withheld");
    assert!(archiver.first_copies.contains("ticks", PART));

    amend_refused.store(false, Ordering::SeqCst);
    let summary = archiver.run_archive_pass().await;
    assert_eq!((summary.verified, summary.dropped), (1, 1));
    assert_eq!(summary.gzip_bytes_uploaded, 0, "the first copy is reused");
    assert_eq!(export_runs(&qlog), vec![false, false], "never sorted");
    assert!(!has_sidecar(&objects), "no second copy");
    assert!(
        !archiver.first_copies.contains("ticks", PART),
        "forgotten once dropped"
    );
}

/// Regression (2026-12-24 audit, id 79): a DROP that got no answer is waited
/// for until QuestDB ran it (the partition is gone) or let go of it (still
/// there), bounded, and one still running at half the budget is cancelled.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_settle_unanswered_drop_waits_until_the_drop_ended() {
    use crate::partition_archive::drop_settle::{DropSettle, DropSettleTiming};
    let timing = DropSettleTiming {
        // Wide enough that a loaded test host answers inside one poll.
        budget: std::time::Duration::from_millis(3_000),
        poll: std::time::Duration::from_millis(400),
    };
    // (looks the DROP stays listed, partition still there after, outcome)
    for (running_looks, still_listed, want) in [
        (2_u64, false, DropSettle::Dropped),
        (0, true, DropSettle::NotRun),
        (u64::MAX, true, DropSettle::Unsettled),
    ] {
        let parts = if still_listed { vec![PART] } else { vec![] };
        let inner = qdb_responder_tables(
            vec![("ticks", parts)],
            three_rows(),
            UNSORTED,
            Arc::new(|_| (200, wal_tables_body(&[], &[]))),
        );
        let looks = Arc::new(AtomicU64::new(0));
        let (qdb_url, qlog) = spawn_stub(Arc::new(move |req: &SeenRequest| {
            if req.target.contains("query_activity()") {
                let running = looks.fetch_add(1, Ordering::SeqCst) < running_looks;
                let body: &[u8] = if running {
                    b"{\"dataset\":[[42]]}"
                } else {
                    b"{\"dataset\":[]}"
                };
                return (200, Vec::new(), body.to_vec());
            }
            inner(req)
        }))
        .await;
        let (ilp_url, _) = spawn_stub(ilp_responder(204)).await;
        let (s3_url, _) = spawn_stub(create_only_s3(Arc::new(Mutex::new(HashMap::new())))).await;
        let archiver = build_archiver(&qdb_url, &ilp_url, &s3_url, test_retention_cfg(200)).await;
        let settled = archiver.settle_unanswered_drop("ticks", PART, timing).await;
        assert_eq!(settled, want);
        let cancels = qlog
            .lock()
            .expect("q")
            .iter()
            .filter(|r| r.target.contains("CANCEL QUERY 42"))
            .count();
        assert_eq!(cancels, usize::from(want == DropSettle::Unsettled));
    }
}
