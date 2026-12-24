//! A capped pass past a failed partition, and the WAL check between the two
//! recounts of an unquiesced drop (2026-12-24 audit), against stub servers.

use super::*;

// Multi-thread runtime: the questdb-rs ILP flush is SYNC-blocking;
// a current_thread runtime would starve the stub server tasks while
// the flush blocks (deadlock until the request timeout).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_stub_fully_applied_table_probes_before_export_and_drop_then_drops() {
    let (qdb_url, qdb_log) =
        spawn_stub(qdb_responder(vec!["2026-04-01T09"], 3, CSV, vec![], 200)).await;
    let (ilp_url, _ilp_log) = spawn_stub(ilp_responder(204)).await;
    let objects = Arc::new(Mutex::new(HashMap::new()));
    let (s3_url, _s3_log) = spawn_stub(s3_responder(Arc::clone(&objects))).await;

    let mut archiver = build_archiver(&qdb_url, &ilp_url, &s3_url, test_retention_cfg(200)).await;
    let summary = archiver.run_archive_pass().await;

    assert_eq!(summary.dropped, 1);
    assert_eq!(summary.tables_wal_not_applied, 0);
    let qdb_reqs = qdb_log.lock().expect("qdb log").clone();
    let pos = |needle: &str| -> Vec<usize> {
        qdb_reqs
            .iter()
            .enumerate()
            .filter(|(_, r)| r.target.contains(needle) || r.target.starts_with(needle))
            .map(|(i, _)| i)
            .collect()
    };
    let probes = pos("wal_tables()");
    let exports = pos("/exp");
    let drops = pos("DROP PARTITION");
    let counts = pos("count()");
    assert_eq!(
        probes.len(),
        4,
        "run start + pre-export + pre-drop + after the records committed"
    );
    assert_eq!(exports.len(), 1);
    assert_eq!(drops.len(), 1);
    assert_eq!(
        counts.len(),
        3,
        "verify recount + pre-commit recount + post-commit pre-drop re-read"
    );
    assert!(
        probes[1] < exports[0],
        "the pre-export gate precedes the export"
    );
    assert!(
        probes[2] < counts[1] && counts[1] < counts[2] && counts[2] < drops[0],
        "the pre-drop gate precedes both recounts, and the post-commit recount precedes the DROP"
    );
    assert!(
        counts[1] < probes[3] && probes[3] < counts[2],
        "the WAL is proven applied again between the two recounts"
    );
}

// Regression: 2026-12-24 audit — a row accepted while the audit and amend
// records were committing, still unapplied at the last recount, was
// dropped with the partition: the recount sees applied rows only.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_regression_stub_a_row_accepted_during_the_commit_keeps_the_partition() {
    // Probes 0 to 2 = run start, pre-export, pre-drop; 3 = after the commit.
    let wal: WalStub = Arc::new(|probe| {
        let lagging: &[&str] = if probe >= 3 { &["ticks"] } else { &[] };
        (200, wal_tables_body(&[], lagging))
    });
    let (qdb_url, qdb_log) = spawn_stub(qdb_responder_with(
        vec!["2026-04-01T09"],
        Arc::new(|_call| (3, Some(STUB_MAX_TS.to_string()))),
        CSV,
        wal,
    ))
    .await;
    let (ilp_url, _ilp_log) = spawn_stub(ilp_responder(204)).await;
    let objects = Arc::new(Mutex::new(HashMap::new()));
    let (s3_url, _s3_log) = spawn_stub(s3_responder(Arc::clone(&objects))).await;
    let mut archiver = build_archiver(&qdb_url, &ilp_url, &s3_url, test_retention_cfg(200)).await;
    let summary = archiver.run_archive_pass().await;
    assert_eq!((summary.verified, summary.dropped), (1, 0), "{summary:?}");
    assert_eq!(summary.tables_wal_not_applied, 1);
    assert!(
        !qdb_log
            .lock()
            .expect("qdb log")
            .iter()
            .any(|r| r.target.contains("DROP PARTITION")),
        "no drop while an accepted row is unapplied"
    );
    assert!(
        !objects.lock().expect("objects").is_empty(),
        "the committed records name the object, so it stays"
    );
}

// Regression: 2026-12-24 audit — with the in-session cap of 1, one failed
// export used the only slot, so the pass dropped nothing and relief
// stopped; and the same partition was first again on every later pass.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_regression_capped_pass_goes_past_a_failed_partition() {
    let inner = qdb_responder(
        vec!["2026-04-01T09", "2026-04-01T10", "2026-04-01T11"],
        3,
        CSV,
        vec![],
        200,
    );
    // The oldest partition's export always fails.
    let failing: Responder = Arc::new(move |req: &SeenRequest| {
        if req.target.starts_with("/exp") && req.target.contains("ts >= '2026-04-01T09") {
            return (500, Vec::new(), b"export broke".to_vec());
        }
        inner(req)
    });
    let (qdb_url, qdb_log) = spawn_stub(failing).await;
    let (ilp_url, _ilp_log) = spawn_stub(ilp_responder(204)).await;
    let objects = Arc::new(Mutex::new(HashMap::new()));
    let (s3_url, _s3_log) = spawn_stub(s3_responder(Arc::clone(&objects))).await;
    let mut archiver = build_archiver(&qdb_url, &ilp_url, &s3_url, test_retention_cfg(50))
        .await
        .with_pass_limits(ArchivePassLimits {
            skip_depth: true,
            max_partitions: Some(1),
            stop_at_unix_secs: None,
        });
    let first_exports = |log: &Mutex<Vec<SeenRequest>>| -> Vec<String> {
        log.lock()
            .expect("qdb log")
            .iter()
            .filter(|r| r.target.starts_with("/exp") && is_first_export_slice(&r.target))
            .filter_map(|r| {
                let at = r.target.find("ts >= '")? + "ts >= '".len();
                r.target.get(at..at + 13).map(ToString::to_string)
            })
            .collect()
    };
    let summary = archiver.run_archive_pass().await;
    assert_eq!((summary.failed, summary.dropped), (1, 1), "{summary:?}");
    assert_eq!(
        first_exports(&qdb_log),
        ["2026-04-01T09", "2026-04-01T10"],
        "the failure left the slot to the next partition"
    );
    // The next pass starts with a healthy partition, not the failed one.
    qdb_log.lock().expect("qdb log").clear();
    let summary = archiver.run_archive_pass().await;
    assert_eq!((summary.failed, summary.dropped), (0, 1), "{summary:?}");
    assert_eq!(first_exports(&qdb_log), ["2026-04-01T10"]);
}

// A capped pass where every partition fails still ends: two free
// failures, then the slot is spent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_capped_pass_failures_are_bounded() {
    let inner = qdb_responder(
        vec![
            "2026-04-01T09",
            "2026-04-01T10",
            "2026-04-01T11",
            "2026-04-01T12",
            "2026-04-01T13",
        ],
        3,
        CSV,
        vec![],
        200,
    );
    let failing: Responder = Arc::new(move |req: &SeenRequest| {
        if req.target.starts_with("/exp") {
            return (500, Vec::new(), b"export broke".to_vec());
        }
        inner(req)
    });
    let (qdb_url, _qdb_log) = spawn_stub(failing).await;
    let (ilp_url, _ilp_log) = spawn_stub(ilp_responder(204)).await;
    let objects = Arc::new(Mutex::new(HashMap::new()));
    let (s3_url, _s3_log) = spawn_stub(s3_responder(Arc::clone(&objects))).await;
    let mut archiver = build_archiver(&qdb_url, &ilp_url, &s3_url, test_retention_cfg(50))
        .await
        .with_pass_limits(ArchivePassLimits {
            skip_depth: true,
            max_partitions: Some(1),
            stop_at_unix_secs: None,
        });
    let summary = archiver.run_archive_pass().await;
    assert_eq!(summary.dropped, 0, "{summary:?}");
    assert_eq!(summary.failed, CAPPED_PASS_FREE_FAILURES + 1);
    assert_eq!(summary.held_by_gate, 2, "the rest wait for a later pass");
}
