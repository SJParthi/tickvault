//! Unsigned-payload PutObject (2026-11-16) against the stub S3: the request
//! carries `x-amz-content-sha256: UNSIGNED-PAYLOAD` (the SDK did not hash the
//! body inside `send()`, on a runtime worker) AND the precomputed
//! `x-amz-checksum-sha256` S3 checks the body against, plus the
//! never-overwrite `If-None-Match: *`, and is still SigV4-signed. Also the
//! in-memory GetObject a packed WAL segment is read back with (2026-12-24,
//! owner Quote 68 step 4).

use super::*;
use crate::s3_cold::{ColdObjectBody, S3Cold};

/// A client pointed at the stub with the PRODUCTION checksum setting (the
/// SDK default, not the `WhenRequired` the archiver stub tests use), so the
/// headers asserted here are the ones the box sends.
fn stub_cold(s3_url: &str) -> S3Cold {
    let creds = aws_sdk_s3::config::Credentials::new("test", "test", None, None, "stub");
    let conf = aws_sdk_s3::config::Builder::new()
        .behavior_version(aws_sdk_s3::config::BehaviorVersion::latest())
        .region(aws_sdk_s3::config::Region::new("ap-south-1"))
        .endpoint_url(s3_url)
        .credentials_provider(creds)
        .force_path_style(true)
        .build();
    S3Cold::from_client(
        aws_sdk_s3::Client::from_conf(conf),
        "tv-test-cold".to_string(),
    )
}

fn sha256_b64(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    let digest: [u8; 32] = sha2::Sha256::digest(bytes).into();
    base64_encode(&digest)
}

/// The one PUT the stub saw.
fn only_put(log: &Mutex<Vec<SeenRequest>>) -> SeenRequest {
    let puts: Vec<SeenRequest> = log
        .lock()
        .expect("s3 log")
        .iter()
        .filter(|r| r.method == "PUT")
        .cloned()
        .collect();
    assert_eq!(puts.len(), 1, "exactly one PutObject: {puts:?}");
    puts.into_iter().next().expect("one put")
}

/// The headers every cold PutObject must carry.
fn assert_unsigned_with_checksum(put: &SeenRequest, sha_b64: &str, len: usize) {
    assert_eq!(
        put.header("x-amz-content-sha256"),
        Some("UNSIGNED-PAYLOAD"),
        "the body must not be hashed for signing: {put:?}"
    );
    assert_eq!(
        put.header("x-amz-checksum-sha256"),
        Some(sha_b64),
        "S3 must still get the precomputed checksum: {put:?}"
    );
    assert_eq!(put.header("if-none-match"), Some("*"));
    assert_eq!(
        put.header("content-length"),
        Some(len.to_string().as_str()),
        "a plain body (no aws-chunked trailer): {put:?}"
    );
    assert!(
        put.header("authorization")
            .is_some_and(|a| a.starts_with("AWS4-HMAC-SHA256 ")),
        "the request itself is still SigV4-signed: {put:?}"
    );
    assert!(
        put.header("x-amz-trailer").is_none(),
        "no trailer checksum: {put:?}"
    );
}

#[tokio::test]
async fn test_put_if_absent_bytes_sends_unsigned_payload_with_sha256_checksum() {
    let objects: StubObjects = Arc::new(Mutex::new(HashMap::new()));
    let (s3_url, log) = spawn_stub(s3_responder(Arc::clone(&objects))).await;
    let cold = stub_cold(&s3_url);
    // Bigger than one 64 KiB read, so the stub reads a multi-chunk body.
    let body: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
    let sha = sha256_b64(&body);
    cold.put_if_absent_bytes(
        "raw-frames/2026-11-16/seg.wal.gz",
        body.clone(),
        &sha,
        &[("tv-note", "x".to_string())],
    )
    .await
    .expect("put");
    let put = only_put(&log);
    assert_unsigned_with_checksum(&put, &sha, body.len());
    assert_eq!(put.header("x-amz-meta-tv-note"), Some("x"));
    // The read-back verification the callers do still sees the checksum.
    let meta = cold
        .head("raw-frames/2026-11-16/seg.wal.gz")
        .await
        .expect("head")
        .expect("present");
    assert_eq!(meta.len, body.len() as u64);
    assert_eq!(meta.checksum_sha256_b64.as_deref(), Some(sha.as_str()));
}

/// Regression (2026-12-24 audit, id 87): a PutObject that takes longer than
/// the client's read timeout is not cancelled by it, while any other request
/// still is.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn test_put_if_absent_outlasts_the_clients_read_timeout() {
    use aws_sdk_s3::config::{retry::RetryConfig, timeout::TimeoutConfig};
    const CLIENT_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(400);
    const ANSWER_AFTER: std::time::Duration = std::time::Duration::from_millis(1_500);

    let objects: StubObjects = Arc::new(Mutex::new(HashMap::new()));
    let answer = s3_responder(Arc::clone(&objects));
    let (s3_url, _log) = spawn_stub(Arc::new(move |req: &SeenRequest| {
        // Hands this worker's other tasks on first: a plain sleep could also
        // hold the timers the client's read timeout runs on.
        tokio::task::block_in_place(|| std::thread::sleep(ANSWER_AFTER));
        answer(req)
    }))
    .await;
    let creds = aws_sdk_s3::config::Credentials::new("test", "test", None, None, "stub");
    let conf = aws_sdk_s3::config::Builder::new()
        .behavior_version(aws_sdk_s3::config::BehaviorVersion::latest())
        .region(aws_sdk_s3::config::Region::new("ap-south-1"))
        .endpoint_url(s3_url.as_str())
        .credentials_provider(creds)
        .force_path_style(true)
        .retry_config(RetryConfig::disabled())
        .timeout_config(
            TimeoutConfig::builder()
                .read_timeout(CLIENT_READ_TIMEOUT)
                .build(),
        )
        .build();
    let cold = S3Cold::from_client(
        aws_sdk_s3::Client::from_conf(conf),
        "tv-test-cold".to_string(),
    );
    let body = b"slow".to_vec();
    let sha = sha256_b64(&body);
    cold.put_if_absent_bytes("raw-frames/2026-12-24/a.gz", body.clone(), &sha, &[])
        .await
        .expect("an in-memory body is given its own time");
    let dir = unique_temp_dir();
    std::fs::create_dir_all(&dir).expect("dir");
    let path = dir.join("part.csv.gz");
    std::fs::write(&path, &body).expect("write");
    cold.put_if_absent_path(&path, "questdb-partitions/ticks/slow.csv.gz", &sha)
        .await
        .expect("a file body is given its own time");
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(objects.lock().expect("objects").len(), 2);
    assert!(
        cold.head("raw-frames/2026-12-24/a.gz").await.is_err(),
        "every other request keeps the client's read timeout"
    );
}

#[tokio::test]
async fn test_put_if_absent_path_sends_unsigned_payload_with_sha256_checksum() {
    let objects: StubObjects = Arc::new(Mutex::new(HashMap::new()));
    let (s3_url, log) = spawn_stub(s3_responder(Arc::clone(&objects))).await;
    let cold = stub_cold(&s3_url);
    let dir = unique_temp_dir();
    std::fs::create_dir_all(&dir).expect("dir");
    let path = dir.join("part.csv.gz");
    let body = b"ts,security_id\n2026-11-16T09:15:00Z,13\n".to_vec();
    std::fs::write(&path, &body).expect("write");
    let sha = sha256_b64(&body);
    cold.put_if_absent_path(&path, "questdb-partitions/ticks/x.csv.gz", &sha)
        .await
        .expect("put");
    let put = only_put(&log);
    assert_unsigned_with_checksum(&put, &sha, body.len());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Answers every GetObject with `status`, `headers` and `body`.
fn get_responder(status: u16, headers: Vec<(String, String)>, body: Vec<u8>) -> Responder {
    Arc::new(move |req: &SeenRequest| {
        assert_eq!(req.method, "GET", "a read-back only reads: {req:?}");
        (status, headers.clone(), body.clone())
    })
}

#[tokio::test]
async fn test_get_bytes_capped_checks_the_stored_checksum_and_the_cap() {
    const KEY: &str = "raw-frames/2026-12-24/seg.wal.gz";
    let body: Vec<u8> = (0..150_000u32).map(|i| (i % 241) as u8).collect();
    let sha = vec![("x-amz-checksum-sha256".to_string(), sha256_b64(&body))];
    let len = body.len() as u64;

    let (url, log) = spawn_stub(get_responder(200, sha.clone(), body.clone())).await;
    let cold = stub_cold(&url);
    let got = cold.get_bytes_capped(KEY, len).await.expect("whole");
    assert_eq!(got, ColdObjectBody::Bytes(body.clone()));
    let seen = log.lock().expect("log")[0].clone();
    assert_eq!(seen.header("x-amz-checksum-mode"), Some("ENABLED"));
    let e = cold.get_bytes_capped(KEY, len - 1).await.expect_err("cap");
    assert!(e.to_string().contains("byte cap"), "{e:#}");

    let mut changed = body.clone();
    changed[70_000] ^= 1;
    let (url, _log) = spawn_stub(get_responder(200, sha, changed)).await;
    assert!(
        stub_cold(&url).get_bytes_capped(KEY, len).await.is_err(),
        "a body that does not match its stored checksum is refused"
    );
}

/// An object in Deep Archive answers `InvalidObjectState`: told apart from a
/// failed read, because the uploader treats the two differently.
#[tokio::test]
async fn test_get_bytes_capped_tells_an_archived_object_from_a_refusal() {
    let xml = |code: &str| {
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Error><Code>{code}</Code>\
             <Message>m</Message><StorageClass>DEEP_ARCHIVE</StorageClass></Error>"
        )
        .into_bytes()
    };
    let (url, _log) = spawn_stub(get_responder(403, Vec::new(), xml("InvalidObjectState"))).await;
    let got = stub_cold(&url).get_bytes_capped("k", 10).await;
    assert_eq!(got.expect("answered"), ColdObjectBody::Archived);
    let (url, _log) = spawn_stub(get_responder(403, Vec::new(), xml("AccessDenied"))).await;
    assert!(stub_cold(&url).get_bytes_capped("k", 10).await.is_err());
}
