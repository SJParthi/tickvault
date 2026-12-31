//! The daily order-record copy and the restore drill (2026-12-24) against a
//! stub QuestDB and a create-only stub S3 that keeps real bodies.

use super::*;
use crate::partition_archive::order_records::{
    DaySeal, OrderRecords, SealOutcome, SealedTable, exports_were_full,
};
use crate::partition_archive::sliced_export::ExportBusyBackoff;
use chrono::NaiveDate;

/// `key -> body`, bucket first.
type Bodies = Arc<Mutex<HashMap<String, Vec<u8>>>>;

const ORDERS: &str = "\"ts\",\"order_id\",\"feed\"\n\"2026-12-24T04:00:00.000000Z\",\"PAPER-1\",\"dhan\"\n\"2026-12-24T04:00:01.000000Z\",\"PAPER-2\",\"dhan\"\n";

fn day() -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 12, 24).expect("date")
}

fn stub_key(key: &str) -> String {
    format!("tv-test-cold/{key}")
}

fn sha(body: &[u8]) -> (String, String) {
    use sha2::Digest as _;
    let digest: [u8; 32] = sha2::Sha256::digest(body).into();
    (crate::s3_cold::hex_encode(&digest), base64_encode(&digest))
}

fn gzip(text: &str) -> Vec<u8> {
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    enc.write_all(text.as_bytes()).expect("gzip");
    enc.finish().expect("finish")
}

/// Create-only S3 over [`Bodies`] for reads, [`StubObjects`] for uploads (the
/// harness does not keep a request body): HEAD, GET and the listing answer
/// from both.
fn s3(bodies: Bodies, uploads: StubObjects) -> Responder {
    Arc::new(move |req: &SeenRequest| {
        let (path, query) = req
            .target
            .split_once('?')
            .unwrap_or((req.target.as_str(), ""));
        let path = path.trim_start_matches('/').to_string();
        let bodies = bodies.lock().expect("bodies");
        let mut uploads = uploads.lock().expect("uploads");
        match req.method.as_str() {
            "PUT" => {
                if bodies.contains_key(&path) || uploads.contains_key(&path) {
                    return (412, Vec::new(), Vec::new());
                }
                let len = req
                    .header("content-length")
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(0);
                let sum = req.header("x-amz-checksum-sha256").map(ToString::to_string);
                uploads.insert(path, (len, sum));
                (200, vec![("etag".into(), "\"stub\"".into())], Vec::new())
            }
            "HEAD" => {
                let found = bodies
                    .get(&path)
                    .map(|b| (b.len(), Some(sha(b).1)))
                    .or_else(|| uploads.get(&path).cloned());
                match found {
                    Some((len, sum)) => {
                        let mut h = vec![("content-length".into(), len.to_string())];
                        if let Some(s) = sum {
                            h.push(("x-amz-checksum-sha256".into(), s));
                        }
                        (200, h, Vec::new())
                    }
                    None => (404, vec![("content-length".into(), "0".into())], Vec::new()),
                }
            }
            "GET" if query.contains("list-type=2") => {
                let prefix = query
                    .split('&')
                    .find_map(|kv| kv.strip_prefix("prefix="))
                    .unwrap_or_default();
                let under = stub_key(prefix);
                let contents: String = bodies
                    .keys()
                    .chain(uploads.keys())
                    .filter(|k| k.starts_with(&under))
                    .map(|k| {
                        format!(
                            "<Contents><Key>{}</Key><Size>1</Size></Contents>",
                            k.trim_start_matches("tv-test-cold/")
                        )
                    })
                    .collect();
                let body = format!(
                    "<?xml version=\"1.0\" encoding=\"UTF-8\"?><ListBucketResult \
                     xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Name>tv-test-cold</Name>\
                     <IsTruncated>false</IsTruncated>{contents}</ListBucketResult>"
                );
                (
                    200,
                    vec![("content-type".into(), "application/xml".into())],
                    body.into_bytes(),
                )
            }
            "GET" => match bodies.get(&path) {
                Some(b) => (
                    200,
                    vec![("x-amz-checksum-sha256".into(), sha(b).1)],
                    b.clone(),
                ),
                None => (
                    404,
                    Vec::new(),
                    b"<Error><Code>NoSuchKey</Code></Error>".to_vec(),
                ),
            },
            _ => (500, Vec::new(), Vec::new()),
        }
    })
}

/// QuestDB: `order_audit` holds the day with `rows` counted rows and `csv`;
/// `candles_1m` holds that day and the next; every other table is empty.
fn qdb(csv: &'static str, rows: u64, lagging: Vec<&'static str>) -> Responder {
    let inner = qdb_responder_tables(
        vec![
            ("order_audit", vec!["2026-12-24"]),
            ("candles_1m", vec!["2026-12-24", "2026-12-25"]),
        ],
        Arc::new(move |_| (rows, Some(STUB_MAX_TS.to_string()))),
        csv,
        Arc::new(move |_| (200, wal_tables_body(&[], &lagging))),
    );
    Arc::new(move |req: &SeenRequest| {
        if req.target.contains("ALTER TABLE partition_archive_audit") {
            return (200, Vec::new(), b"{\"ddl\":\"OK\"}".to_vec());
        }
        if req.target.contains("ORDER BY ts DESC LIMIT 1")
            && req.target.contains("restore_drill_passed")
        {
            let body = "{\"columns\":[{\"name\":\"ts\"}],\"dataset\":[]}";
            return (200, Vec::new(), body.as_bytes().to_vec());
        }
        inner(req)
    })
}

struct Rig {
    records: OrderRecords,
    uploads: StubObjects,
    qdb_log: Arc<Mutex<Vec<SeenRequest>>>,
    ilp_log: Arc<Mutex<Vec<SeenRequest>>>,
}

async fn rig(questdb: Responder, bodies: Bodies) -> Rig {
    let uploads: StubObjects = Arc::new(Mutex::new(HashMap::new()));
    let (qdb_url, qdb_log) = spawn_stub(questdb).await;
    let (ilp_url, ilp_log) = spawn_stub(ilp_responder(204)).await;
    let (s3_url, _) = spawn_stub(s3(bodies, Arc::clone(&uploads))).await;
    let archiver = build_archiver(&qdb_url, &ilp_url, &s3_url, test_retention_cfg(10)).await;
    Rig {
        records: OrderRecords::from_archiver(archiver, unique_temp_dir()),
        uploads,
        qdb_log,
        ilp_log,
    }
}

fn no_bodies() -> Bodies {
    Arc::new(Mutex::new(HashMap::new()))
}

/// A seal of the day whose `order_audit` file is `csv`, with its file.
fn sealed_bodies(csv: &str, rows: u64) -> Bodies {
    let packed = gzip(csv);
    let hex = sha(&packed).0;
    let key = format!("order-records/2026-12-24/order_audit.sha-{hex}.csv.gz");
    let seal = DaySeal {
        schema_version: 1,
        day: "2026-12-24".to_string(),
        sealed_at_ist: "x".to_string(),
        complete: true,
        pending: Vec::new(),
        tables: vec![SealedTable {
            table: "order_audit".to_string(),
            order_by: crate::order_audit_persistence::DEDUP_KEY_ORDER_AUDIT.to_string(),
            key: key.clone(),
            rows,
            gzip_bytes: u64::try_from(packed.len()).expect("len"),
            sha256_hex: hex,
        }],
        no_rows: Vec::new(),
        no_table: Vec::new(),
        quarantined: Vec::new(),
    };
    let body = serde_json::to_vec(&seal).expect("json");
    Arc::new(Mutex::new(HashMap::from([
        (stub_key(&key), packed),
        (stub_key("order-records/2026-12-24/seal-1.json"), body),
    ])))
}

fn uploaded(r: &Rig, needle: &str) -> usize {
    r.uploads
        .lock()
        .expect("uploads")
        .keys()
        .filter(|k| k.contains(needle))
        .count()
}

fn no_floor(_total: u64) -> u64 {
    0
}

fn go() -> bool {
    true
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_seal_day_copies_the_rows_and_sealed_days_lists_the_day() {
    let mut r = rig(qdb(ORDERS, 2, vec![]), no_bodies()).await;
    let out = r.records.seal_day(day(), true, &go).await.expect("seal");
    assert_eq!(
        out,
        SealOutcome::Sealed {
            key: "order-records/2026-12-24/seal-1.json".to_string(),
            rows: 2,
            complete: true
        }
    );
    assert_eq!(uploaded(&r, "/order_audit.sha-"), 1);
    assert_eq!(uploaded(&r, "/seal-1.json"), 1);
    assert_eq!(r.uploads.lock().expect("uploads").len(), 2, "nothing else");
    assert_eq!(r.records.sealed_days().await.expect("days"), vec![day()]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_seal_day_again_with_the_same_rows_writes_nothing() {
    let mut r = rig(qdb(ORDERS, 2, vec![]), sealed_bodies(ORDERS, 2)).await;
    let out = r.records.seal_day(day(), true, &go).await.expect("seal");
    assert_eq!(out, SealOutcome::Unchanged { complete: true });
    assert!(r.uploads.lock().expect("uploads").is_empty());
}

/// Regression (2026-12-24 audit): rows QuestDB refused for good sat only in a
/// local quarantine folder while the day's seal said `complete`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_regression_seal_day_copies_refused_rows_and_is_not_complete() {
    const NOON_IST: i64 = 1_798_093_800; // 2026-12-24 12:00 IST
    let name = |secs: i64| {
        format!(
            "{:020}-7-0000000001-1.ilp.rejected-lines",
            secs * 1_000_000_000
        )
    };
    let bodies = sealed_bodies(ORDERS, 2);
    let mut r = rig(qdb(ORDERS, 2, vec![]), Arc::clone(&bodies)).await;
    let dir = r.records.spill_base.join("order_audit").join("quarantine");
    std::fs::create_dir_all(&dir).expect("dir");
    // A file of the day before changes nothing for this day.
    std::fs::write(dir.join(name(NOON_IST - 86_400)), b"old\n").expect("file");
    let out = r.records.seal_day(day(), true, &go).await.expect("seal");
    assert_eq!(out, SealOutcome::Unchanged { complete: true });
    assert!(r.uploads.lock().expect("uploads").is_empty());
    // One of the day itself: copied, named by the next seal. The outcome says
    // nothing waits, so the evening loop does not try again.
    let refused = b"order_audit,feed=dhan bad\n";
    std::fs::write(dir.join(name(NOON_IST)), refused).expect("file");
    let out = r.records.seal_day(day(), true, &go).await.expect("seal");
    assert_eq!(
        out,
        SealOutcome::Sealed {
            key: "order-records/2026-12-24/seal-2.json".to_string(),
            rows: 2,
            complete: true
        }
    );
    let copy = format!(
        "order-records/2026-12-24/quarantine/order_audit/{}.sha-{}",
        name(NOON_IST),
        sha(refused).0
    );
    assert_eq!(uploaded(&r, &copy), 1);
    assert_eq!(uploaded(&r, "/quarantine/"), 1, "only the day's file");
    assert!(dir.join(name(NOON_IST)).is_file(), "the local file stays");
    // What the seal itself says. The stub keeps no upload body, so the same
    // seal is built from the day's first one and read back through a new box
    // whose disk has no quarantine folder: the refused rows stay listed.
    let first = stub_key("order-records/2026-12-24/seal-1.json");
    let mut seal: DaySeal =
        serde_json::from_slice(&bodies.lock().expect("bodies")[&first]).expect("seal-1");
    seal.complete = false;
    seal.quarantined
        .push(crate::partition_archive::order_records::QuarantinedFile {
            table: "order_audit".to_string(),
            key: copy,
            bytes: u64::try_from(refused.len()).expect("len"),
            sha256_hex: sha(refused).0,
        });
    let body = serde_json::to_vec_pretty(&seal).expect("json");
    bodies
        .lock()
        .expect("bodies")
        .insert(stub_key("order-records/2026-12-24/seal-2.json"), body);
    let mut fresh = rig(qdb(ORDERS, 2, vec![]), bodies).await;
    let out = fresh.records.seal_day(day(), true, &go).await;
    assert_eq!(
        out.expect("seal"),
        SealOutcome::Unchanged { complete: true }
    );
    assert!(
        fresh.uploads.lock().expect("uploads").is_empty(),
        "never replaced by a seal that says complete"
    );
}

/// A row added after the seal gives the next seal number; the first stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_seal_day_with_a_late_row_writes_the_next_seal() {
    let one =
        "\"ts\",\"order_id\",\"feed\"\n\"2026-12-24T04:00:00.000000Z\",\"PAPER-1\",\"dhan\"\n";
    let mut r = rig(qdb(ORDERS, 2, vec![]), sealed_bodies(one, 1)).await;
    let out = r.records.seal_day(day(), true, &go).await.expect("seal");
    assert!(
        matches!(out, SealOutcome::Sealed { rows: 2, .. }),
        "{out:?}"
    );
    assert_eq!(uploaded(&r, "/seal-2.json"), 1);
}

/// A new box holds fewer rows than S3 does: the record is not replaced.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_seal_day_never_replaces_a_fuller_record() {
    let mut r = rig(qdb(ORDERS, 2, vec![]), sealed_bodies(ORDERS, 9)).await;
    let out = r.records.seal_day(day(), true, &go).await.expect("seal");
    assert_eq!(
        out,
        SealOutcome::Shrunk {
            table: "order_audit".to_string(),
            sealed_rows: 9,
            rows_now: 2
        }
    );
    assert!(r.uploads.lock().expect("uploads").is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_seal_day_writes_no_seal_when_anything_is_uncertain() {
    // QuestDB counts another row than the export held.
    let mut r = rig(qdb(ORDERS, 3, vec![]), no_bodies()).await;
    assert!(r.records.seal_day(day(), true, &go).await.is_err());
    assert_eq!(uploaded(&r, "/seal-"), 0);
    // Rows acknowledged and not applied yet.
    let mut r = rig(qdb(ORDERS, 2, vec!["pnl_audit"]), no_bodies()).await;
    assert!(r.records.seal_day(day(), true, &go).await.is_err());
    assert_eq!(uploaded(&r, "/seal-"), 0);
    // The caller's window closed.
    let mut r = rig(qdb(ORDERS, 2, vec![]), no_bodies()).await;
    let out = r.records.seal_day(day(), true, &|| false).await;
    assert_eq!(out.expect("stopped"), SealOutcome::Stopped);
}

/// Regression (2026-12-24): QuestDB's export slots stay taken. The error says
/// so, and says it apart from every real failure, so no try is used up.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_seal_day_names_a_busy_export_slot_apart_from_a_failure() {
    let inner = qdb(ORDERS, 2, vec![]);
    let full: Responder = Arc::new(move |req: &SeenRequest| {
        if req.target.starts_with("/exp") {
            return (429, Vec::new(), b"exceeded connection limit".to_vec());
        }
        inner(req)
    });
    let mut r = rig(full, no_bodies()).await;
    r.records.archiver.export_busy_backoff = ExportBusyBackoff {
        first: Duration::from_millis(1),
        step_cap: Duration::from_millis(1),
        total: Duration::from_millis(2),
        ..ExportBusyBackoff::PRODUCTION
    };
    // The second one fails at once, on the first one's verdict.
    for _ in 0..2 {
        let err = r
            .records
            .seal_day(day(), true, &go)
            .await
            .expect_err("full");
        assert!(exports_were_full(&err), "{err:#}");
    }
    assert_eq!(uploaded(&r, "/seal-"), 0);
    // A count that differs is a real failure.
    let mut r = rig(qdb(ORDERS, 3, vec![]), no_bodies()).await;
    let err = r
        .records
        .seal_day(day(), true, &go)
        .await
        .expect_err("differs");
    assert!(!exports_were_full(&err), "{err:#}");
}

#[test]
fn test_exports_were_full_reads_only_a_refused_export() {
    let busy = anyhow::anyhow!("/exp export returned 429 Too Many Requests: full")
        .context("order_audit: export");
    assert!(exports_were_full(&busy));
    for other in [
        "/exp export returned 500 Internal Server Error: 429 rows",
        "order-records/x returned 429",
    ] {
        assert!(!exports_were_full(&anyhow::anyhow!(other)), "{other}");
    }
}

/// A session day with no order is sealed as "no rows"; a holiday is not, and
/// neither is a day this database never saw (a new box).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_seal_day_with_no_rows_is_sealed_only_on_a_session_day() {
    let other = NaiveDate::from_ymd_opt(2026, 12, 25).expect("date");
    let mut r = rig(qdb(ORDERS, 2, vec![]), no_bodies()).await;
    let out = r
        .records
        .seal_day(other, false, &go)
        .await
        .expect("holiday");
    assert_eq!(out, SealOutcome::NothingToSeal);
    let out = r.records.seal_day(other, true, &go).await.expect("session");
    assert!(
        matches!(out, SealOutcome::Sealed { rows: 0, .. }),
        "{out:?}"
    );
    let unseen = NaiveDate::from_ymd_opt(2026, 12, 23).expect("date");
    assert!(r.records.seal_day(unseen, true, &go).await.is_err());
    assert_eq!(uploaded(&r, "2026-12-23"), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_backup_state_is_found_again_by_latest_state_backup() {
    let mut r = rig(qdb(ORDERS, 2, vec![]), no_bodies()).await;
    let none = r.records.latest_state_backup(day(), 86_400, 3).await;
    assert_eq!(none.expect("list"), None);
    let first = r
        .records
        .backup_state(day(), 9 * 3_600 + 5, b"one".to_vec())
        .await
        .expect("copy");
    assert!(first.starts_with("state-backup/trading-safety/2026-12-24/090005-"));
    let second = r
        .records
        .backup_state(day(), 15 * 3_600, b"two".to_vec())
        .await
        .expect("copy");
    let next = NaiveDate::from_ymd_opt(2026, 12, 26).expect("date");
    let latest = r.records.latest_state_backup(next, 0, 3).await;
    assert_eq!(
        latest.expect("list"),
        Some(second),
        "the newest, two days back"
    );
    let outside = r.records.latest_state_backup(next, 0, 1).await;
    assert_eq!(outside.expect("list"), None, "outside the look-back");
    // Regression (2026-12-24): a new box's own empty book, copied from 15:00
    // on, was named as the last good copy.
    let before = r.records.latest_state_backup(day(), 15 * 3_600, 3).await;
    assert_eq!(before.expect("list"), Some(first));
}

/// QuestDB refuses the audit table's DDL (a new box still starting): the book
/// is copied, and no row is sent that would make QuestDB create the table with
/// no key. Once the DDL is accepted the next copy is recorded.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_backup_state_sends_no_audit_row_before_the_table_is_keyed() {
    let refused = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let inner = qdb(ORDERS, 2, vec![]);
    let flag = Arc::clone(&refused);
    let questdb: Responder = Arc::new(move |req: &SeenRequest| {
        if flag.load(Ordering::SeqCst) {
            return (500, Vec::new(), b"starting".to_vec());
        }
        inner(req)
    });
    let mut r = rig(questdb, no_bodies()).await;
    let copied = r.records.backup_state(day(), 60, b"one".to_vec()).await;
    assert!(copied.is_ok(), "{copied:?}");
    assert_eq!(uploaded(&r, "state-backup/"), 1);
    assert!(r.ilp_log.lock().expect("log").is_empty(), "no row sent");
    refused.store(false, Ordering::SeqCst);
    let copied = r.records.backup_state(day(), 120, b"two".to_vec()).await;
    assert!(copied.is_ok(), "{copied:?}");
    assert_eq!(r.ilp_log.lock().expect("log").len(), 1);
}

/// The order file reads back and still agrees with QuestDB; the market files
/// are missing here, so the drill as a whole must NOT pass.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_run_restore_drill_and_last_drill_pass_never_call_a_partial_read_a_pass() {
    let mut r = rig(qdb(ORDERS, 2, vec![]), sealed_bodies(ORDERS, 2)).await;
    let report = r
        .records
        .run_restore_drill(day(), false, &no_floor, &go)
        .await
        .expect("drill");
    let orders = &report.files[0];
    assert_eq!(orders.problem, None, "{orders:?}");
    assert_eq!((orders.rows_expected, orders.rows_found), (2, 2));
    assert_eq!(orders.rows_loaded, None, "no scratch table asked for");
    assert!(!report.passed, "no daily export to read: {report:?}");
    assert!(report.files[1..].iter().all(|f| f.problem.is_some()));
    assert!(
        !r.qdb_log
            .lock()
            .expect("log")
            .iter()
            .any(|q| q.target.contains("restore_drill_order_audit")),
        "a read-only drill touches no table"
    );
    assert_eq!(r.records.last_drill_pass(true).await.expect("ask"), None);
    let qdb_queries: Vec<String> = r
        .qdb_log
        .lock()
        .expect("log")
        .iter()
        .map(|q| q.target.clone())
        .collect();
    assert!(
        qdb_queries.iter().any(|t| {
            t.contains("SELECT ts FROM partition_archive_audit")
                && t.contains("ORDER BY ts DESC LIMIT 1")
                && !t.contains("max(ts)")
        }),
        "last_drill_pass must use bounded ORDER BY ts DESC LIMIT 1 query: {qdb_queries:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_last_drill_pass_parses_single_row_desc_limit_1_timestamp() {
    let inner = qdb(ORDERS, 2, vec![]);
    let questdb: Responder = Arc::new(move |req: &SeenRequest| {
        if req.target.contains("ORDER BY ts DESC LIMIT 1")
            && req.target.contains("restore_drill_passed")
        {
            let body =
                "{\"columns\":[{\"name\":\"ts\"}],\"dataset\":[[\"2026-12-24T16:05:00.000000Z\"]]}";
            return (200, Vec::new(), body.as_bytes().to_vec());
        }
        inner(req)
    });
    let r = rig(questdb, sealed_bodies(ORDERS, 2)).await;
    assert_eq!(
        r.records.last_drill_pass(false).await.expect("ask"),
        NaiveDate::from_ymd_opt(2026, 12, 24)
    );
    assert_eq!(
        r.records.last_drill_pass(true).await.expect("ask load"),
        NaiveDate::from_ymd_opt(2026, 12, 24)
    );
    let log = r.qdb_log.lock().expect("log");
    assert_eq!(log.len(), 2);
    assert!(!log[0].target.contains("load=true"));
    assert!(log[1].target.contains("load=true"));
    assert!(log.iter().all(|q| {
        q.target.contains("SELECT ts FROM partition_archive_audit")
            && q.target.contains("ORDER BY ts DESC LIMIT 1")
            && !q.target.contains("max(ts)")
    }));
}

/// Regression (2026-12-24): a row written after the seal (a late expiry
/// settlement) read like a damaged file. Named, not passed over, and told apart
/// from a database that lost rows.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_run_restore_drill_reports_a_database_that_disagrees() {
    let mut r = rig(qdb(ORDERS, 7, vec![]), sealed_bodies(ORDERS, 2)).await;
    let report = r
        .records
        .run_restore_drill(day(), false, &no_floor, &go)
        .await
        .expect("drill");
    let problem = report.files[0].problem.clone().unwrap_or_default();
    assert!(problem.contains("7 rows"), "{problem}");
    assert!(problem.contains("sealed again"), "an old seal: {problem}");
    let mut r = rig(qdb(ORDERS, 1, vec![]), sealed_bodies(ORDERS, 2)).await;
    let report = r
        .records
        .run_restore_drill(day(), false, &no_floor, &go)
        .await
        .expect("drill");
    let problem = report.files[0].problem.clone().unwrap_or_default();
    assert!(problem.contains("1 rows"), "{problem}");
    assert!(!problem.contains("sealed again"), "rows lost: {problem}");
}

/// The load step always drops its scratch table, also when the load fails
/// (this stub answers no column list), and never names a live table in a DROP.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_run_restore_drill_drops_its_scratch_table_after_a_failed_load() {
    let inner = qdb(ORDERS, 2, vec![]);
    let questdb: Responder = Arc::new(move |req: &SeenRequest| {
        if req.target.contains("DROP TABLE") {
            return (200, Vec::new(), b"{\"ddl\":\"OK\"}".to_vec());
        }
        inner(req)
    });
    let mut r = rig(questdb, sealed_bodies(ORDERS, 2)).await;
    let report = r
        .records
        .run_restore_drill(day(), true, &no_floor, &go)
        .await
        .expect("drill");
    let problem = report.files[0].problem.clone().unwrap_or_default();
    assert!(problem.starts_with("load:"), "{problem}");
    let log = r.qdb_log.lock().expect("log");
    let drops: Vec<&str> = log
        .iter()
        .filter(|q| q.target.contains("DROP TABLE"))
        .map(|q| q.target.as_str())
        .collect();
    assert_eq!(drops.len(), 2, "before and after: {drops:?}");
    assert!(
        drops
            .iter()
            .all(|d| d.contains("DROP TABLE IF EXISTS restore_drill_"))
    );
}

/// A loaded sample that comes back equal passes, whatever order it is in.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_run_restore_drill_loads_the_sample_and_compares_it() {
    let inner = qdb(ORDERS, 2, vec![]);
    let questdb: Responder = Arc::new(move |req: &SeenRequest| {
        let t = &req.target;
        if t.starts_with("/exp") && t.contains("restore_drill_") {
            return (200, Vec::new(), ORDERS.as_bytes().to_vec());
        }
        let body = if t.contains("table_columns(") {
            "{\"dataset\":[[\"ts\",\"TIMESTAMP\"],[\"order_id\",\"SYMBOL\"],[\"feed\",\"SYMBOL\"]]}"
        } else if t.contains("SELECT count() FROM restore_drill_") {
            "{\"dataset\":[[2]]}"
        } else if t.contains("DROP TABLE") || t.contains("INSERT INTO restore_drill_") {
            "{\"ddl\":\"OK\"}"
        } else {
            return inner(req);
        };
        (200, Vec::new(), body.as_bytes().to_vec())
    });
    let mut r = rig(questdb, sealed_bodies(ORDERS, 2)).await;
    let report = r
        .records
        .run_restore_drill(day(), true, &no_floor, &go)
        .await
        .expect("drill");
    assert_eq!(report.files[0].problem, None, "{:?}", report.files[0]);
    assert_eq!(report.files[0].rows_loaded, Some(2));
}

/// The saved rows go back into the real table, whole, typed, and only after
/// every file was checked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_restore_order_day_inserts_the_sealed_rows() {
    let inner = qdb(ORDERS, 0, vec![]);
    let questdb: Responder = Arc::new(move |req: &SeenRequest| {
        let body = if req.target.contains("table_columns('order_audit')") {
            "{\"dataset\":[[\"ts\",\"TIMESTAMP\"],[\"order_id\",\"SYMBOL\"],[\"feed\",\"SYMBOL\"]]}"
        } else if req.target.contains("INSERT INTO order_audit ") {
            "{\"ddl\":\"OK\"}"
        } else {
            return inner(req);
        };
        (200, Vec::new(), body.as_bytes().to_vec())
    });
    let r = rig(questdb, sealed_bodies(ORDERS, 2)).await;
    let sent = r.records.restore_order_day(day(), &no_floor).await;
    assert_eq!(sent.expect("restored"), 2);
    let log = r.qdb_log.lock().expect("log");
    let inserts: Vec<&str> = log
        .iter()
        .filter(|q| q.target.contains("INSERT INTO"))
        .map(|q| q.target.as_str())
        .collect();
    assert_eq!(inserts.len(), 1);
    assert!(inserts[0].contains("'PAPER-1'") && inserts[0].contains("'PAPER-2'"));
    assert!(!log.iter().any(|q| q.target.contains("DROP")));
}

/// A day sealed with no order row at all: nothing to put back, nothing sent.
#[tokio::test]
async fn test_restore_order_day_with_zero_rows_sends_nothing() {
    let empty = "\"ts\",\"order_id\",\"feed\"\n";
    let r = rig(qdb(ORDERS, 0, vec![]), sealed_bodies(empty, 0)).await;
    let sent = r.records.restore_order_day(day(), &no_floor).await;
    assert_eq!(sent.expect("nothing to do"), 0);
    let log = r.qdb_log.lock().expect("log");
    assert!(!log.iter().any(|q| q.target.contains("INSERT")));
}

/// A saved file that is not what its seal says restores nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_restore_order_day_sends_nothing_when_a_file_is_wrong() {
    let r = rig(qdb(ORDERS, 0, vec![]), sealed_bodies(ORDERS, 5)).await;
    assert!(r.records.restore_order_day(day(), &no_floor).await.is_err());
    let unsealed = NaiveDate::from_ymd_opt(2026, 12, 1).expect("date");
    assert!(
        r.records
            .restore_order_day(unsealed, &no_floor)
            .await
            .is_err()
    );
    let log = r.qdb_log.lock().expect("log");
    assert!(!log.iter().any(|q| q.target.contains("INSERT")));
}

/// 2026-12-25: a day with no order whose candles have already moved to S3 was
/// refused four times an evening and reported as "no complete copy". The
/// database's own archive record of that day proves it held the day; without
/// one (a new box) the day is still not sealed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_regression_a_day_whose_candles_moved_to_s3_is_sealed_without_orders() {
    let past = NaiveDate::from_ymd_opt(2026, 12, 21).expect("date");
    let with_audit = |row: &'static str| -> Responder {
        let inner = qdb(ORDERS, 0, vec![]);
        Arc::new(move |req: &SeenRequest| {
            if req.target.contains("FROM partition_archive_audit")
                || req.target.contains("FROM+partition_archive_audit")
            {
                let body =
                    format!("{{\"columns\":[{{\"name\":\"table_name\"}}],\"dataset\":[{row}]}}");
                return (200, Vec::new(), body.into_bytes());
            }
            inner(req)
        })
    };
    let mut r = rig(with_audit("[\"candles_1m\"]"), no_bodies()).await;
    let out = r.records.seal_day(past, true, &go).await.expect("sealed");
    assert_eq!(
        out,
        SealOutcome::Sealed {
            key: "order-records/2026-12-21/seal-1.json".to_string(),
            rows: 0,
            complete: true
        }
    );
    let asked = r.qdb_log.lock().expect("log").iter().any(|q| {
        q.target.contains("candles_1m")
            && q.target.contains("'verified'")
            && q.target.contains("2026-12-21")
    });
    assert!(asked, "the archive record of that day's candles is read");
    // Nothing recorded (a new box), or the day's orders left with its candles.
    for record in ["", "[\"candles_1m\"],[\"order_audit\"]"] {
        let mut other = rig(with_audit(record), no_bodies()).await;
        let refused = other.records.seal_day(past, true, &go).await;
        assert!(refused.is_err(), "{record}: {refused:?}");
        assert_eq!(uploaded(&other, "seal-"), 0);
    }
}
