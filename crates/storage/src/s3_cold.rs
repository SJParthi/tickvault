//! The cold S3 bucket (`tv-<env>-cold`): client, bucket resolution, the
//! never-overwrite PutObject, the checksum-reading HeadObject, and the content
//! identity helpers (SHA-256 as base64 for the wire and hex for audit rows).
//!
//! Extracted 2026-10-02 (plan item 45e-1) from `partition_archive`, which was
//! its only user, so the raw WAL segment uploader (`raw_frame_upload`) uses the
//! same code instead of a second copy that could drift. The move changes no
//! behaviour: `partition_archive` calls these exactly as it called its private
//! versions.
//!
//! Cold path only — every call here is a network round trip or a pure helper
//! on a fixed-size digest. Nothing here runs on the frame drain or the WAL
//! writer thread.
//!
//! ⚠ CHANGED 2026-11-16: every PutObject here is sent with an unsigned
//! payload (`x-amz-content-sha256: UNSIGNED-PAYLOAD`, through
//! `customize().disable_payload_signing()`). For an in-memory body the SDK
//! otherwise hashed the whole body (SHA-256) inside `send()`, on a runtime
//! worker, in one poll, so a ~64 MiB WAL segment held that worker and every
//! timer on the main runtime waited (Assumed the cause of the measured
//! `main_runtime_lag` spikes of 10 to 114 ms after the close; not re-measured
//! yet). Integrity is unchanged: the request still
//! carries the precomputed `x-amz-checksum-sha256`, which S3 checks against
//! the body it received (a mismatch is refused), the transport is TLS, and
//! every read-back check a caller made before (`head`, comparing length and
//! checksum) is unchanged. Not every caller reads back: the daily export's
//! small records (amend, counts, manifest, DONE) rely on the S3 checksum
//! check alone, as they did before. A file body (`put_if_absent_path`) was
//! already sent unsigned by the SDK (a streamed body cannot be hashed before
//! signing); the explicit call there only makes that visible.

use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result};

// ---------------------------------------------------------------------------
// Content identity (pure — review round 2)
// ---------------------------------------------------------------------------

/// Standard base64 (RFC 4648, with padding) — exactly what S3's
/// `x-amz-checksum-sha256` header carries. Hand-rolled for a fixed 32-byte
/// digest rather than adding a new supply-chain root; pinned by a
/// known-vector unit test below.
pub(crate) fn base64_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[(triple >> 18) as usize & 0x3f] as char);
        out.push(ALPHABET[(triple >> 12) as usize & 0x3f] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[(triple >> 6) as usize & 0x3f] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[triple as usize & 0x3f] as char
        } else {
            '='
        });
    }
    out
}

/// Lowercase hex of a digest (audit-row provenance column).
pub(crate) fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// `Write` adapter folding every byte into a SHA-256 digest on its way to
/// the inner writer — the gzip stream is hashed AS IT IS WRITTEN, so the
/// content-identity digest covers exactly the bytes on disk (and therefore
/// exactly the bytes S3 receives) with no second file read.
pub(crate) struct Sha256Writer<W: Write> {
    inner: W,
    hasher: sha2::Sha256,
}

impl<W: Write> Sha256Writer<W> {
    pub(crate) fn new(inner: W) -> Self {
        use sha2::Digest as _;
        Self {
            inner,
            hasher: sha2::Sha256::new(),
        }
    }

    /// Consumes the adapter: `(inner writer, 32-byte digest)`.
    pub(crate) fn finish(self) -> (W, [u8; 32]) {
        use sha2::Digest as _;
        (self.inner, self.hasher.finalize().into())
    }
}

impl<W: Write> Write for Sha256Writer<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        use sha2::Digest as _;
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

// ---------------------------------------------------------------------------
// Bucket resolution (pure + thin env shim)
// ---------------------------------------------------------------------------

/// Resolves the archive bucket (review round 1, F1b — FAIL-CLOSED): an
/// explicit non-empty config value ALWAYS wins; an empty config derives the
/// house cold bucket `tv-<env>-cold` (terraform `tv-${environment}-cold`)
/// ONLY when the environment was EXPLICITLY provided by an env var. No
/// explicit environment → `None` → the caller SKIPS archival entirely for
/// the run. There is deliberately NO `"prod"` default here: a dev box /
/// worktree / CI shell without env vars must never write (or overwrite)
/// objects in the prod cold bucket.
pub fn resolve_archive_bucket(configured: &str, environment: Option<&str>) -> Option<String> {
    let trimmed = configured.trim();
    if !trimmed.is_empty() {
        return trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
            .then(|| trimmed.to_string());
    }
    environment.map(|env| format!("tv-{env}-cold"))
}

/// Environment-name resolution from raw env-var reads (pure — testable
/// without process-global env mutation). Precedence: `TV_ENVIRONMENT` →
/// `ENVIRONMENT`. `None` when neither is set (F1b fail-closed — the
/// SSM-path `"prod"` fallback in `secret_manager::resolve_environment` is
/// DELIBERATELY not mirrored here). A value with characters outside
/// `[a-zA-Z0-9-]` also resolves `None` (bucket-name safety, fail-closed).
pub(crate) fn resolve_environment_from(
    tv_environment: Option<&str>,
    environment: Option<&str>,
) -> Option<String> {
    let candidate = tv_environment
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| environment.map(str::trim).filter(|s| !s.is_empty()))?;
    if candidate
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-')
    {
        Some(candidate.to_string())
    } else {
        None
    }
}

/// Reads the explicitly-set runtime environment name (`TV_ENVIRONMENT` →
/// `ENVIRONMENT`); `None` when neither env var is set — archival is then
/// skipped for the run (F1b fail-closed).
// TEST-EXEMPT: two env reads; the decision is resolve_environment_from, tested directly
pub fn runtime_environment() -> Option<String> {
    resolve_environment_from(
        std::env::var("TV_ENVIRONMENT").ok().as_deref(),
        std::env::var("ENVIRONMENT").ok().as_deref(),
    )
}

/// S3 `HeadObject` metadata relevant to the reuse/conflict decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct S3ObjectMeta {
    /// ContentLength.
    pub len: u64,
    /// `x-amz-checksum-sha256` attribute (base64), when the object carries
    /// one. Our uploads ALWAYS set it; a foreign/legacy object may not.
    pub checksum_sha256_b64: Option<String>,
}

/// What already sits at an S3 key, compared with the bytes about to go there.
///
/// Content identity is length AND the stored SHA-256 checksum attribute. An
/// object with no checksum attribute (foreign or legacy) is `Different`:
/// nothing proves it holds these bytes, and the never-overwrite rule means it
/// is never written over either.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExistingObject {
    /// Nothing at the key.
    Absent,
    /// Same length and same SHA-256: the upload already happened (a crash
    /// between the upload and its local record, or a re-run).
    Identical,
    /// Something else is there. Never overwritten.
    Different,
}

/// Classifies `meta` (the HeadObject result for a key) against the local
/// bytes' length and base64 SHA-256. Pure, O(1).
#[must_use]
pub(crate) fn classify_existing(
    meta: Option<&S3ObjectMeta>,
    len: u64,
    sha256_b64: &str,
) -> ExistingObject {
    match meta {
        None => ExistingObject::Absent,
        Some(m) if m.len == len && m.checksum_sha256_b64.as_deref() == Some(sha256_b64) => {
            ExistingObject::Identical
        }
        Some(_) => ExistingObject::Different,
    }
}

/// What a GetObject into memory gave.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ColdObjectBody {
    /// The whole object, its length and stored SHA-256 checked.
    Bytes(Vec<u8>),
    /// The object is there but in a storage class that must be restored first
    /// (S3 answered `InvalidObjectState`).
    Archived,
}

/// An S3 client bound to the cold bucket.
pub struct S3Cold {
    s3: aws_sdk_s3::Client,
    bucket: String,
}

/// Cold-bucket S3 client TCP/TLS connect timeout.
const S3_CONNECT_TIMEOUT_SECS: u64 = 5;
const S3_CONNECT_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(S3_CONNECT_TIMEOUT_SECS);
/// Longest wait from the start of a request to its response headers. The SDK
/// counts the time spent SENDING the body in it, so it is no stall bound for
/// an upload: a PutObject replaces it with [`put_read_timeout_secs`]
/// (2026-12-24 audit, id 87: until then an upload that took over 30 s was
/// cancelled, and every retry of it too).
const S3_READ_TIMEOUT_SECS: u64 = 30;
const S3_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(S3_READ_TIMEOUT_SECS);
/// Cold-bucket S3 client per-attempt timeout (large Parquet partition uploads).
const S3_OP_ATTEMPT_TIMEOUT_SECS: u64 = 600;
const S3_OP_ATTEMPT_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(S3_OP_ATTEMPT_TIMEOUT_SECS);
/// Cold-bucket S3 client total operation timeout across retries.
const S3_OP_TIMEOUT_SECS: u64 = 900;
const S3_OP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(S3_OP_TIMEOUT_SECS);

/// Shortest [`put_read_timeout_secs`].
const PUT_READ_TIMEOUT_MIN_SECS: u64 = 60;
/// Slowest upload rate a PutObject is given time for, bytes a second.
const PUT_SLOWEST_BYTES_PER_SEC: u64 = 1_024 * 1_024;

/// The longest a PutObject of `body_len` bytes may take to its response, in
/// seconds: 60 s plus the body at 1 MiB/s, rounded UP to 60, 120, 240, 480 or
/// 600 (the attempt timeout, which bounds a larger body as before). Few steps
/// on purpose: the SDK keeps one connector, with its own connection pool, per
/// distinct timeout. A connection that stops moving is still ended early by
/// the SDK's stalled-stream protection. Pure, O(1).
fn put_read_timeout_secs(body_len: u64) -> u64 {
    let need = PUT_READ_TIMEOUT_MIN_SECS
        .saturating_add(body_len.div_ceil(PUT_SLOWEST_BYTES_PER_SEC))
        .min(S3_OP_ATTEMPT_TIMEOUT_SECS);
    let mut secs = PUT_READ_TIMEOUT_MIN_SECS;
    while secs < need {
        secs *= 2;
    }
    secs.min(S3_OP_ATTEMPT_TIMEOUT_SECS)
}

/// The per-request settings of a PutObject of `body_len` bytes: only the read
/// timeout differs from the client's (the SDK merges the rest).
fn put_config_override(body_len: u64) -> aws_sdk_s3::config::Builder {
    aws_sdk_s3::config::Builder::new().timeout_config(
        aws_config::timeout::TimeoutConfig::builder()
            .read_timeout(std::time::Duration::from_secs(put_read_timeout_secs(
                body_len,
            )))
            .build(),
    )
}

impl S3Cold {
    /// Wraps an existing client (the partition archiver's stub tests inject
    /// one pointed at a local server).
    #[must_use]
    // TEST-EXEMPT: struct constructor around an AWS SDK client
    pub(crate) fn from_client(s3: aws_sdk_s3::Client, bucket: String) -> Self {
        Self { s3, bucket }
    }

    /// Builds the client from the default AWS credential chain (the
    /// instance role on the box) for an already-resolved bucket.
    pub(crate) async fn connect(bucket: String) -> Self {
        let timeout_config = aws_config::timeout::TimeoutConfig::builder()
            .connect_timeout(S3_CONNECT_TIMEOUT)
            .read_timeout(S3_READ_TIMEOUT)
            .operation_attempt_timeout(S3_OP_ATTEMPT_TIMEOUT)
            .operation_timeout(S3_OP_TIMEOUT)
            .build();
        let aws_conf = aws_config::defaults(aws_config::BehaviorVersion::latest())
            .timeout_config(timeout_config)
            .load()
            .await;
        Self::from_client(aws_sdk_s3::Client::new(&aws_conf), bucket)
    }

    /// Resolves the cold bucket ([`resolve_archive_bucket`]: an explicit
    /// config value, else `tv-<env>-cold` only when `TV_ENVIRONMENT` /
    /// `ENVIRONMENT` is set) and connects. `None` when no bucket resolves —
    /// fail closed, never a guessed prod bucket.
    // TEST-EXEMPT: loads the live AWS config chain; the resolution it
    // delegates to is unit-tested below, the client calls by the stub-server
    // tests in `partition_archive`.
    pub async fn load(configured_bucket: &str) -> Option<Self> {
        let bucket = resolve_archive_bucket(configured_bucket, runtime_environment().as_deref())?;
        Some(Self::connect(bucket).await)
    }

    /// The bucket this client writes to.
    #[must_use]
    pub fn bucket(&self) -> &str {
        &self.bucket
    }

    /// Conditional create from a file (`If-None-Match: "*"`), with the
    /// precomputed SHA-256 as `x-amz-checksum-sha256`: S3 rejects a body that
    /// does not match it, and stores it as the object's content identity. A
    /// lost race against another writer is a loud 412, never an overwrite.
    // TEST-EXEMPT: one AWS SDK call; the upload decisions around it are tested through the ColdObjectStore fake
    pub(crate) async fn put_if_absent_path(
        &self,
        path: &Path,
        key: &str,
        sha256_b64: &str,
    ) -> Result<()> {
        let body = aws_sdk_s3::primitives::ByteStream::from_path(path)
            .await
            .context("open temp file for S3 upload")?;
        let body_len = tokio::fs::metadata(path)
            .await
            .context("size of the temp file for S3 upload")?
            .len();
        self.s3
            .put_object()
            .bucket(&self.bucket)
            .key(key)
            .if_none_match("*")
            .checksum_sha256(sha256_b64)
            .body(body)
            // Unsigned payload: no SHA-256 of the body on a runtime worker;
            // S3 still checks `x-amz-checksum-sha256` (see module header).
            .customize()
            .disable_payload_signing()
            .config_override(put_config_override(body_len))
            .send()
            .await
            .context("S3 conditional PutObject (If-None-Match + checksum_sha256) failed")?;
        Ok(())
    }

    /// [`Self::put_if_absent_path`] for an in-memory body, with user metadata.
    // TEST-EXEMPT: one AWS SDK call; the upload decisions around it are tested through the ColdObjectStore fake
    pub(crate) async fn put_if_absent_bytes(
        &self,
        key: &str,
        body: Vec<u8>,
        sha256_b64: &str,
        metadata: &[(&'static str, String)],
    ) -> Result<()> {
        let body_len = body.len() as u64;
        let mut req = self
            .s3
            .put_object()
            .bucket(&self.bucket)
            .key(key)
            .if_none_match("*")
            .checksum_sha256(sha256_b64)
            .body(aws_sdk_s3::primitives::ByteStream::from(body));
        for (k, v) in metadata {
            req = req.metadata(*k, v.as_str());
        }
        // Unsigned payload: the SDK would otherwise SHA-256 the whole in-memory
        // body inside `send()`, on a runtime worker (64 MiB segments stalled
        // main-runtime timers). S3 still checks `x-amz-checksum-sha256`.
        req.customize()
            .disable_payload_signing()
            .config_override(put_config_override(body_len))
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("{}", aws_sdk_s3::error::DisplayErrorContext(&e)))
            .context("S3 conditional PutObject (If-None-Match + checksum_sha256) failed")?;
        Ok(())
    }

    /// HeadObject with `ChecksumMode::Enabled`: the object's length and its
    /// stored SHA-256 (base64). `Ok(None)` only when S3 says the key does not
    /// exist; any other failure is `Err`, so a caller can tell "absent" from
    /// "could not ask".
    pub(crate) async fn head(&self, key: &str) -> Result<Option<S3ObjectMeta>> {
        let head = match self
            .s3
            .head_object()
            .bucket(&self.bucket)
            .key(key)
            .checksum_mode(aws_sdk_s3::types::ChecksumMode::Enabled)
            .send()
            .await
        {
            Ok(head) => head,
            Err(err) => {
                if err.as_service_error().is_some_and(|e| e.is_not_found()) {
                    return Ok(None);
                }
                anyhow::bail!(
                    "S3 HeadObject failed: {}",
                    aws_sdk_s3::error::DisplayErrorContext(&err)
                );
            }
        };
        let len = head
            .content_length()
            .and_then(|n| u64::try_from(n).ok())
            .context("S3 HeadObject returned no content length")?;
        Ok(Some(S3ObjectMeta {
            len,
            checksum_sha256_b64: head
                .checksum_sha256()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string),
        }))
    }

    /// Default streamed download cap for [`Self::get_to_path`] (2 GiB).
    /// Callers with tighter limits use [`Self::get_to_path_capped`].
    pub(crate) const DEFAULT_MAX_GET_BYTES: u64 = 2 * 1024 * 1024 * 1024;

    /// GetObject streamed into a new local file with `ChecksumMode::Enabled`,
    /// `content_length` verification, SHA-256 verification (when returned by S3),
    /// unique PID+nanos temp staging, and a streamed byte cap (Wave-32 F14).
    /// Removes any partial temp file if streaming, verification, flushing, or
    /// syncing fails.
    // TEST-EXEMPT: one AWS SDK call; the download plan and chunk verification around it are tested
    pub(crate) async fn get_to_path(&self, key: &str, path: &Path) -> Result<u64> {
        self.get_to_path_capped(key, path, Self::DEFAULT_MAX_GET_BYTES)
            .await
    }

    /// [`Self::get_to_path`] with an explicit streamed byte cap `max_bytes`.
    // TEST-EXEMPT: one AWS SDK call; the download plan and chunk verification around it are tested
    pub(crate) async fn get_to_path_capped(
        &self,
        key: &str,
        path: &Path,
        max_bytes: u64,
    ) -> Result<u64> {
        let resp = self
            .s3
            .get_object()
            .bucket(&self.bucket)
            .key(key)
            .checksum_mode(aws_sdk_s3::types::ChecksumMode::Enabled)
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("{}", aws_sdk_s3::error::DisplayErrorContext(&e)))
            .with_context(|| format!("S3 GetObject {key}"))?;
        let expected_len = resp.content_length().and_then(|n| u64::try_from(n).ok());
        if let Some(len) = expected_len
            && len > max_bytes
        {
            anyhow::bail!("S3 GetObject {key} content_length {len} exceeds byte cap {max_bytes}");
        }
        let is_composite =
            resp.checksum_type() == Some(&aws_sdk_s3::types::ChecksumType::Composite);
        let expected_sha256_b64 = resolve_full_object_sha256(is_composite, resp.checksum_sha256());
        let mut body = resp.body;
        write_chunks_to_path_verified(
            key,
            path,
            &mut body,
            expected_len,
            expected_sha256_b64.as_deref(),
            max_bytes,
        )
        .await
    }

    /// GetObject into memory with `ChecksumMode::Enabled`, refusing more than
    /// `max_bytes`, a body of another length than announced, and a body that
    /// does not match the stored full-object SHA-256. Read only. Used to read
    /// a packed WAL segment back before its marker is written (Quote 68).
    // TEST-EXEMPT: driven against the stub S3 server by the two `#[tokio::test]`s test_get_bytes_capped_* in unsigned_payload_stub_tests.rs
    pub(crate) async fn get_bytes_capped(
        &self,
        key: &str,
        max_bytes: u64,
    ) -> Result<ColdObjectBody> {
        let sent = self
            .s3
            .get_object()
            .bucket(&self.bucket)
            .key(key)
            .checksum_mode(aws_sdk_s3::types::ChecksumMode::Enabled)
            .send()
            .await;
        let resp = match sent {
            Ok(resp) => resp,
            Err(err) => {
                if err
                    .as_service_error()
                    .is_some_and(|e| e.is_invalid_object_state())
                {
                    return Ok(ColdObjectBody::Archived);
                }
                anyhow::bail!(
                    "S3 GetObject {key}: {}",
                    aws_sdk_s3::error::DisplayErrorContext(&err)
                );
            }
        };
        let expected_len = resp.content_length().and_then(|n| u64::try_from(n).ok());
        let is_composite =
            resp.checksum_type() == Some(&aws_sdk_s3::types::ChecksumType::Composite);
        let expected_sha256_b64 = resolve_full_object_sha256(is_composite, resp.checksum_sha256());
        let mut body = resp.body;
        collect_chunks_verified(
            key,
            &mut body,
            expected_len,
            expected_sha256_b64.as_deref(),
            max_bytes,
        )
        .await
        .map(ColdObjectBody::Bytes)
    }

    /// Hard upper bound on total keys returned by [`Self::list_keys`] (Wave-33 M2).
    pub const MAX_LIST_KEYS: usize = 100_000;
    /// Hard upper bound on ListObjectsV2 pages walked by [`Self::list_keys`] (Wave-33 M2).
    pub const MAX_LIST_PAGES: usize = 200;

    /// Every key under `prefix` with its size (ListObjectsV2, bounded by
    /// [`Self::MAX_LIST_KEYS`] and [`Self::MAX_LIST_PAGES`]).
    /// Cold path: the read-only brutex strategy download
    /// (`strategy_recipe_fetch::fetch_strategy`).
    // TEST-EXEMPT: one paginated AWS SDK call; pagination bounds and cycle guard are tested via list_keys_paginated
    pub(crate) async fn list_keys(&self, prefix: &str) -> Result<Vec<(String, u64)>> {
        list_keys_paginated(
            prefix,
            Self::MAX_LIST_KEYS,
            Self::MAX_LIST_PAGES,
            |token| async move {
                let resp = self
                    .s3
                    .list_objects_v2()
                    .bucket(&self.bucket)
                    .prefix(prefix)
                    .set_continuation_token(token)
                    .send()
                    .await
                    .map_err(|e| anyhow::anyhow!("{}", aws_sdk_s3::error::DisplayErrorContext(&e)))
                    .with_context(|| format!("S3 ListObjectsV2 {prefix}"))?;
                let items: Vec<(String, u64)> = resp
                    .contents()
                    .iter()
                    .map(|obj| {
                        let size = obj.size().and_then(|n| u64::try_from(n).ok()).unwrap_or(0);
                        (obj.key().unwrap_or_default().to_string(), size)
                    })
                    .collect();
                let is_truncated = resp.is_truncated() == Some(true);
                let next_token = resp.next_continuation_token().map(str::to_string);
                Ok((items, is_truncated, next_token))
            },
        )
        .await
    }

    /// DeleteObject. Used only by the partition archiver for an object the
    /// same run uploaded (see `partition_archive`). The box role has no
    /// `s3:DeleteObject` grant, so on prod this fails and the object stays.
    pub(crate) async fn delete(&self, key: &str) -> Result<()> {
        self.s3
            .delete_object()
            .bucket(&self.bucket)
            .key(key)
            .send()
            .await
            .context("S3 DeleteObject for a stale post-mismatch archive object")?;
        Ok(())
    }
}

/// Bounded ListObjectsV2 pagination driver shared by [`S3Cold::list_keys`] and
/// deterministic unit tests (Wave-33 Attacker 2 M2).
///
/// Enforces:
/// - at most `max_pages` pages fetched;
/// - at most `max_keys` keys accumulated;
/// - a truncated response MUST provide a continuation token that differs from
///   the token just sent (guards against broken/looping S3 mocks or endpoints).
pub async fn list_keys_paginated<F, Fut>(
    prefix: &str,
    max_keys: usize,
    max_pages: usize,
    mut fetch_page: F,
) -> Result<Vec<(String, u64)>>
where
    F: FnMut(Option<String>) -> Fut,
    Fut: std::future::Future<Output = Result<(Vec<(String, u64)>, bool, Option<String>)>>,
{
    let mut out = Vec::new();
    let mut token: Option<String> = None;
    let mut pages: usize = 0;
    loop {
        if pages >= max_pages {
            anyhow::bail!("S3 listing under {prefix} exceeded page bound ({max_pages} pages)");
        }
        pages += 1;
        let (items, is_truncated, next_token) = fetch_page(token.clone()).await?;
        if out.len().saturating_add(items.len()) > max_keys {
            anyhow::bail!("S3 listing under {prefix} exceeded key bound ({max_keys} keys)");
        }
        out.extend(items);
        if !is_truncated {
            break;
        }
        let Some(next) = next_token else {
            anyhow::bail!("S3 listing under {prefix} was truncated with no continuation token");
        };
        if token.as_deref() == Some(next.as_str()) {
            anyhow::bail!(
                "S3 listing under {prefix} repeated continuation token {next:?} — aborting pagination loop"
            );
        }
        token = Some(next);
    }
    Ok(out)
}

trait ByteChunkSource {
    async fn next_chunk(&mut self) -> Result<Option<bytes::Bytes>>;
}

impl ByteChunkSource for aws_sdk_s3::primitives::ByteStream {
    async fn next_chunk(&mut self) -> Result<Option<bytes::Bytes>> {
        self.try_next().await.map_err(anyhow::Error::from)
    }
}

trait DurableFile {
    async fn write_all(&mut self, chunk: &[u8]) -> std::io::Result<()>;
    async fn flush(&mut self) -> std::io::Result<()>;
    async fn sync_all(&mut self) -> std::io::Result<()>;
}

impl DurableFile for tokio::fs::File {
    async fn write_all(&mut self, chunk: &[u8]) -> std::io::Result<()> {
        tokio::io::AsyncWriteExt::write_all(self, chunk).await
    }

    async fn flush(&mut self) -> std::io::Result<()> {
        tokio::io::AsyncWriteExt::flush(self).await
    }

    async fn sync_all(&mut self) -> std::io::Result<()> {
        tokio::fs::File::sync_all(self).await
    }
}

/// Returns the trimmed full-object SHA-256 base64 digest for `GetObject`
/// verification, or `None` when S3 returned a composite multipart checksum
/// (`ChecksumType::Composite` or `<base64>-<part_count>`, Wave-32 Hostile Review #3).
/// Standard RFC 4648 base64 never contains `'-'`, while composite multipart
/// checksums always carry `-<part_count>`.
fn resolve_full_object_sha256(is_composite: bool, raw: Option<&str>) -> Option<String> {
    if is_composite {
        return None;
    }
    raw.map(str::trim)
        .filter(|s| !s.is_empty() && !s.contains('-'))
        .map(ToString::to_string)
}

/// [`write_chunks_into_file`]'s checks for a body kept in memory. The length
/// is judged before anything is allocated for it.
async fn collect_chunks_verified<S: ByteChunkSource>(
    key: &str,
    source: &mut S,
    expected_len: Option<u64>,
    expected_sha256_b64: Option<&str>,
    max_bytes: u64,
) -> Result<Vec<u8>> {
    use sha2::Digest as _;
    if let Some(len) = expected_len
        && len > max_bytes
    {
        anyhow::bail!("S3 GetObject {key} content_length {len} exceeds byte cap {max_bytes}");
    }
    let presize = expected_len
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(0);
    let mut hasher = sha2::Sha256::new();
    let mut out: Vec<u8> = Vec::with_capacity(presize);
    while let Some(chunk) = source
        .next_chunk()
        .await
        .with_context(|| format!("S3 GetObject body {key}"))?
    {
        let len = (out.len() as u64).saturating_add(chunk.len() as u64);
        if len > max_bytes {
            anyhow::bail!("S3 GetObject {key} streamed bytes {len} exceed byte cap {max_bytes}");
        }
        hasher.update(&chunk);
        out.extend_from_slice(&chunk);
    }
    if let Some(expected) = expected_len
        && out.len() as u64 != expected
    {
        anyhow::bail!(
            "S3 GetObject {key} length mismatch: got {} bytes, expected content_length {expected}",
            out.len()
        );
    }
    if let Some(expected_b64) = expected_sha256_b64 {
        let digest: [u8; 32] = hasher.finalize().into();
        let actual_b64 = base64_encode(&digest);
        if actual_b64 != expected_b64 {
            anyhow::bail!(
                "S3 GetObject {key} SHA-256 checksum mismatch: got {actual_b64}, expected {expected_b64}"
            );
        }
    }
    Ok(out)
}

async fn write_chunks_into_file<S: ByteChunkSource, F: DurableFile>(
    key: &str,
    path: &Path,
    mut file: F,
    source: &mut S,
    expected_len: Option<u64>,
    expected_sha256_b64: Option<&str>,
    max_bytes: u64,
) -> Result<u64> {
    use sha2::Digest as _;
    let mut hasher = sha2::Sha256::new();
    let mut written: u64 = 0;
    while let Some(chunk) = source
        .next_chunk()
        .await
        .with_context(|| format!("S3 GetObject body {key}"))?
    {
        let next_written = written
            .checked_add(chunk.len() as u64)
            .ok_or_else(|| anyhow::anyhow!("S3 GetObject {key} byte count overflow"))?;
        if next_written > max_bytes {
            anyhow::bail!(
                "S3 GetObject {key} streamed bytes {next_written} exceed byte cap {max_bytes}"
            );
        }
        hasher.update(&chunk);
        file.write_all(&chunk)
            .await
            .with_context(|| format!("write {}", path.display()))?;
        written = next_written;
    }
    if let Some(expected) = expected_len
        && written != expected
    {
        anyhow::bail!(
            "S3 GetObject {key} length mismatch: wrote {written} bytes, expected content_length {expected}"
        );
    }
    if let Some(expected_b64) = expected_sha256_b64 {
        let digest: [u8; 32] = hasher.finalize().into();
        let actual_b64 = base64_encode(&digest);
        if actual_b64 != expected_b64 {
            anyhow::bail!(
                "S3 GetObject {key} SHA-256 checksum mismatch: got {actual_b64}, expected {expected_b64}"
            );
        }
    }
    file.flush()
        .await
        .with_context(|| format!("flush {}", path.display()))?;
    file.sync_all()
        .await
        .with_context(|| format!("fsync {}", path.display()))?;
    Ok(written)
}

async fn write_chunks_to_path_with<S: ByteChunkSource, F: DurableFile>(
    key: &str,
    path: &Path,
    file: F,
    source: &mut S,
    expected_len: Option<u64>,
    expected_sha256_b64: Option<&str>,
    max_bytes: u64,
) -> Result<u64> {
    let result = write_chunks_into_file(
        key,
        path,
        file,
        source,
        expected_len,
        expected_sha256_b64,
        max_bytes,
    )
    .await;
    if result.is_err()
        && let Err(rm_err) = tokio::fs::remove_file(path).await
        && rm_err.kind() != std::io::ErrorKind::NotFound
    {
        tracing::debug!(
            path = %path.display(),
            error = %rm_err,
            "failed to remove partial S3 download after error"
        );
    }
    result
}

#[cfg(test)]
async fn write_chunks_to_path<S: ByteChunkSource>(
    key: &str,
    path: &Path,
    source: &mut S,
) -> Result<u64> {
    write_chunks_to_path_verified(key, path, source, None, None, S3Cold::DEFAULT_MAX_GET_BYTES)
        .await
}

async fn write_chunks_to_path_verified<S: ByteChunkSource>(
    key: &str,
    path: &Path,
    source: &mut S,
    expected_len: Option<u64>,
    expected_sha256_b64: Option<&str>,
    max_bytes: u64,
) -> Result<u64> {
    static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        tokio::fs::create_dir_all(parent)
            .await
            .with_context(|| format!("create {}", parent.display()))?;
    }
    let base_name = path
        .file_name()
        .map(std::ffi::OsStr::to_os_string)
        .unwrap_or_else(|| std::ffi::OsString::from("download"));
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let mut opened = None;
    for _ in 0..64u32 {
        let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut tmp_name = base_name.clone();
        tmp_name.push(format!(".tmp-{pid}-{nanos}-{seq}"));
        let candidate = path.with_file_name(tmp_name);
        match tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
            .await
        {
            Ok(file) => {
                opened = Some((candidate, file));
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(err).with_context(|| format!("create {}", candidate.display()));
            }
        }
    }
    let (tmp, file) = opened.ok_or_else(|| {
        anyhow::anyhow!(
            "create unique temp file for {} (exhausted attempts)",
            path.display()
        )
    })?;
    let written = write_chunks_to_path_with(
        key,
        &tmp,
        file,
        source,
        expected_len,
        expected_sha256_b64,
        max_bytes,
    )
    .await?;
    if let Err(err) = tokio::fs::rename(&tmp, path).await {
        let _gone = tokio::fs::remove_file(&tmp).await;
        return Err(err).with_context(|| format!("rename {} -> {}", tmp.display(), path.display()));
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        let parent_owned = parent.to_path_buf();
        crate::off_worker::off_worker(move || crate::seal_spill::sync_directory(&parent_owned))
            .with_context(|| format!("sync parent dir {}", parent.display()))?;
    }
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_put_read_timeout_secs_grows_with_the_body_in_few_steps() {
        const MIB: u64 = 1_024 * 1_024;
        for (len, secs) in [
            (0, 60),
            (1, 120),
            (60 * MIB, 120),
            (64 * MIB, 240),
            (180 * MIB, 240),
            (3_100 * MIB, 600),
            (u64::MAX, 600),
        ] {
            assert_eq!(put_read_timeout_secs(len), secs, "{len} bytes");
        }
        const { assert!(PUT_READ_TIMEOUT_MIN_SECS > S3_READ_TIMEOUT_SECS) };
    }

    #[test]
    fn test_hex_encode_known_vectors() {
        assert_eq!(hex_encode(&[]), "");
        assert_eq!(hex_encode(&[0x00, 0x0f, 0xab, 0xff]), "000fabff");
    }

    #[test]
    fn classify_existing_needs_length_and_checksum_to_match() {
        let meta = |len, sum: Option<&str>| S3ObjectMeta {
            len,
            checksum_sha256_b64: sum.map(ToString::to_string),
        };
        assert_eq!(classify_existing(None, 10, "abc"), ExistingObject::Absent);
        assert_eq!(
            classify_existing(Some(&meta(10, Some("abc"))), 10, "abc"),
            ExistingObject::Identical
        );
        assert_eq!(
            classify_existing(Some(&meta(11, Some("abc"))), 10, "abc"),
            ExistingObject::Different,
            "a length mismatch is a different object"
        );
        assert_eq!(
            classify_existing(Some(&meta(10, Some("abd"))), 10, "abc"),
            ExistingObject::Different,
            "a checksum mismatch is a different object"
        );
        assert_eq!(
            classify_existing(Some(&meta(10, None)), 10, "abc"),
            ExistingObject::Different,
            "an object without a checksum proves nothing and is never reused"
        );
    }

    // ---- content identity: base64 / hex / Sha256Writer (review round 2) ----

    #[test]
    fn test_base64_encode_known_vectors() {
        // RFC 4648 vectors + the well-known sha256("abc") digest in the
        // exact wire format S3's x-amz-checksum-sha256 carries.
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
        assert_eq!(base64_encode(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        use sha2::Digest as _;
        let digest: [u8; 32] = sha2::Sha256::digest(b"abc").into();
        assert_eq!(
            base64_encode(&digest),
            "ungWv48Bz+pBQUDeXa4iI7ADYaOWF3qctBD/YfIAFa0=",
            "sha256(\"abc\") base64 known vector"
        );
        assert_eq!(
            hex_encode(&digest),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            "sha256(\"abc\") hex known vector"
        );
    }

    #[test]
    fn test_sha256_writer_digest_matches_oneshot_and_passes_bytes_through() {
        use sha2::Digest as _;
        let payload = b"the compressed archive bytes, split across writes";
        let mut w = Sha256Writer::new(Vec::new());
        w.write_all(&payload[..7]).expect("write 1");
        w.write_all(&payload[7..]).expect("write 2");
        w.flush().expect("flush");
        let (inner, digest) = w.finish();
        assert_eq!(
            inner, payload,
            "every byte must pass through to the inner writer"
        );
        let oneshot: [u8; 32] = sha2::Sha256::digest(payload).into();
        assert_eq!(digest, oneshot, "streamed digest == one-shot digest");
    }

    // ---- bucket / environment resolution ------------------------------------

    #[test]
    fn test_resolve_archive_bucket_explicit_wins() {
        assert_eq!(
            resolve_archive_bucket("my-bucket", Some("prod")).as_deref(),
            Some("my-bucket")
        );
        assert_eq!(
            resolve_archive_bucket("  my-bucket  ", None).as_deref(),
            Some("my-bucket"),
            "explicit config needs no env var"
        );
    }

    #[test]
    fn test_resolve_archive_bucket_derives_cold_bucket_only_with_explicit_env() {
        assert_eq!(
            resolve_archive_bucket("", Some("prod")).as_deref(),
            Some("tv-prod-cold")
        );
        assert_eq!(
            resolve_archive_bucket("   ", Some("staging")).as_deref(),
            Some("tv-staging-cold")
        );
        // F1b fail-closed: no explicit environment → NO bucket → archival
        // skipped. A dev box can never default onto the prod cold bucket.
        assert_eq!(resolve_archive_bucket("", None), None);
        assert_eq!(resolve_archive_bucket("   ", None), None);
    }

    #[test]
    fn test_runtime_environment_matches_the_pure_resolver_over_the_process_env() {
        // Read-only: compares the env-reading shim with the pure decision.
        assert_eq!(
            runtime_environment(),
            resolve_environment_from(
                std::env::var("TV_ENVIRONMENT").ok().as_deref(),
                std::env::var("ENVIRONMENT").ok().as_deref(),
            )
        );
    }

    #[test]
    fn test_resolve_environment_from_precedence_and_fail_closed() {
        assert_eq!(
            resolve_environment_from(Some("prod"), None).as_deref(),
            Some("prod")
        );
        assert_eq!(
            resolve_environment_from(Some("staging"), Some("prod")).as_deref(),
            Some("staging")
        );
        assert_eq!(
            resolve_environment_from(None, Some("dev-1")).as_deref(),
            Some("dev-1")
        );
        // F1b: NO default — unset env vars resolve to None (skip archival).
        assert_eq!(resolve_environment_from(None, None), None);
        assert_eq!(resolve_environment_from(Some(""), Some("  ")), None);
        // Bucket-hostile values also resolve None (fail-closed).
        assert_eq!(resolve_environment_from(Some("../etc"), None), None);
        assert_eq!(resolve_environment_from(Some("a b"), None), None);
    }

    struct ScriptedChunkSource {
        items: std::collections::VecDeque<Result<bytes::Bytes>>,
    }

    impl ByteChunkSource for ScriptedChunkSource {
        async fn next_chunk(&mut self) -> Result<Option<bytes::Bytes>> {
            match self.items.pop_front() {
                Some(Ok(chunk)) => Ok(Some(chunk)),
                Some(Err(err)) => Err(err),
                None => Ok(None),
            }
        }
    }

    struct RecordingFile {
        inner: Option<tokio::fs::File>,
        ops: std::sync::Arc<std::sync::Mutex<Vec<&'static str>>>,
        fail_flush: bool,
    }

    impl DurableFile for RecordingFile {
        async fn write_all(&mut self, chunk: &[u8]) -> std::io::Result<()> {
            self.ops.lock().expect("ops lock").push("write");
            if let Some(file) = self.inner.as_mut() {
                tokio::io::AsyncWriteExt::write_all(file, chunk).await?;
            }
            Ok(())
        }

        async fn flush(&mut self) -> std::io::Result<()> {
            self.ops.lock().expect("ops lock").push("flush");
            if self.fail_flush {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::StorageFull,
                    "simulated ENOSPC on final async write",
                ));
            }
            if let Some(file) = self.inner.as_mut() {
                tokio::io::AsyncWriteExt::flush(file).await?;
            }
            Ok(())
        }

        async fn sync_all(&mut self) -> std::io::Result<()> {
            self.ops.lock().expect("ops lock").push("sync_all");
            if let Some(file) = self.inner.as_mut() {
                file.sync_all().await?;
            }
            Ok(())
        }
    }

    fn temp_s3_dir(tag: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir =
            std::env::temp_dir().join(format!("tv-s3-cold-{tag}-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp s3 dir");
        dir
    }

    #[tokio::test]
    async fn test_get_to_path_streams_complete_file_and_removes_partial_file_on_stream_error() {
        let dir = temp_s3_dir("stream-cleanup");

        // 1. Happy path writes all chunks cleanly into nested directory.
        let ok_path = dir.join("nested").join("ok.bin");
        let mut ok_src = ScriptedChunkSource {
            items: std::collections::VecDeque::from([
                Ok(bytes::Bytes::from_static(b"hello ")),
                Ok(bytes::Bytes::from_static(b"world")),
            ]),
        };
        let written = write_chunks_to_path("k-ok", &ok_path, &mut ok_src)
            .await
            .expect("happy path succeeds");
        assert_eq!(written, 11);
        assert_eq!(std::fs::read(&ok_path).expect("read ok"), b"hello world");

        // 2. Mid-stream error removes the partial file at `path`.
        let partial_path = dir.join("nested").join("partial.bin");
        let mut fail_src = ScriptedChunkSource {
            items: std::collections::VecDeque::from([
                Ok(bytes::Bytes::from_static(b"truncated-prefix")),
                Err(anyhow::anyhow!("simulated TCP reset mid-body")),
            ]),
        };
        let err = write_chunks_to_path("k-fail", &partial_path, &mut fail_src)
            .await
            .expect_err("mid-stream error must propagate");
        assert!(
            err.to_string().contains("S3 GetObject body k-fail"),
            "unexpected error: {err}"
        );
        assert!(
            !partial_path.exists(),
            "partial file must be removed when streaming fails"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_get_to_path_flushes_before_sync_all_and_cleans_up_on_flush_error() {
        let dir = temp_s3_dir("flush-before-sync");

        // 1. Verify strict write -> flush -> sync_all ordering.
        let ok_path = dir.join("ordered.bin");
        let ok_file = tokio::fs::File::create(&ok_path).await.expect("create");
        let ops_ok = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut ok_src = ScriptedChunkSource {
            items: std::collections::VecDeque::from([
                Ok(bytes::Bytes::from_static(b"chunk-1")),
                Ok(bytes::Bytes::from_static(b"chunk-2")),
            ]),
        };
        let written = write_chunks_to_path_with(
            "k-order",
            &ok_path,
            RecordingFile {
                inner: Some(ok_file),
                ops: std::sync::Arc::clone(&ops_ok),
                fail_flush: false,
            },
            &mut ok_src,
            None,
            None,
            S3Cold::DEFAULT_MAX_GET_BYTES,
        )
        .await
        .expect("ordered write succeeds");
        assert_eq!(written, 14);
        assert_eq!(
            *ops_ok.lock().expect("ops"),
            vec!["write", "write", "flush", "sync_all"],
            "flush must execute immediately before sync_all"
        );
        assert_eq!(std::fs::read(&ok_path).expect("read"), b"chunk-1chunk-2");

        // 2. Verify a final-chunk flush error (ENOSPC) is surfaced, sync_all is
        //    never reached, and the partial file is deleted from disk.
        let enospc_path = dir.join("enospc.bin");
        let enospc_file = tokio::fs::File::create(&enospc_path).await.expect("create");
        let ops_err = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut enospc_src = ScriptedChunkSource {
            items: std::collections::VecDeque::from([Ok(bytes::Bytes::from_static(
                b"final-chunk",
            ))]),
        };
        let err = write_chunks_to_path_with(
            "k-enospc",
            &enospc_path,
            RecordingFile {
                inner: Some(enospc_file),
                ops: std::sync::Arc::clone(&ops_err),
                fail_flush: true,
            },
            &mut enospc_src,
            None,
            None,
            S3Cold::DEFAULT_MAX_GET_BYTES,
        )
        .await
        .expect_err("flush ENOSPC must propagate instead of being swallowed");
        assert!(
            err.to_string().contains("flush"),
            "error must report flush context: {err}"
        );
        assert_eq!(
            *ops_err.lock().expect("ops"),
            vec!["write", "flush"],
            "sync_all must not run after flush fails"
        );
        assert!(
            !enospc_path.exists(),
            "partial file must be removed when flush fails"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_wave32_f14_verified_download_length_sha256_cap_and_unique_tmp() {
        use sha2::Digest as _;
        let dir = temp_s3_dir("wave32-f14");
        let payload = b"verified-cold-object-payload-bytes";
        let digest: [u8; 32] = sha2::Sha256::digest(payload).into();
        let good_sha = base64_encode(&digest);

        // 1. Happy path: exact content_length + exact SHA-256 + within byte cap.
        let ok_path = dir.join("ok.bin");
        let mut ok_src = ScriptedChunkSource {
            items: std::collections::VecDeque::from([
                Ok(bytes::Bytes::from_static(&payload[..10])),
                Ok(bytes::Bytes::from_static(&payload[10..])),
            ]),
        };
        let n = write_chunks_to_path_verified(
            "k-good",
            &ok_path,
            &mut ok_src,
            Some(payload.len() as u64),
            Some(&good_sha),
            payload.len() as u64,
        )
        .await
        .expect("matching length + SHA-256 + cap succeeds");
        assert_eq!(n, payload.len() as u64);
        assert_eq!(std::fs::read(&ok_path).expect("read ok"), payload);

        // 2. Truncated stream (`written < expected_len`) fails closed and leaves no output/tmp.
        let trunc_path = dir.join("trunc.bin");
        let mut trunc_src = ScriptedChunkSource {
            items: std::collections::VecDeque::from([Ok(bytes::Bytes::from_static(&payload[..8]))]),
        };
        let err = write_chunks_to_path_verified(
            "k-trunc",
            &trunc_path,
            &mut trunc_src,
            Some(payload.len() as u64),
            Some(&good_sha),
            1024,
        )
        .await
        .expect_err("truncated stream must fail");
        assert!(err.to_string().contains("length mismatch"), "{err}");
        assert!(!trunc_path.exists());

        // 3. Corrupted byte (`actual_sha256 != expected_sha256_b64`) fails closed.
        let bad_sha_path = dir.join("bad-sha.bin");
        let mut flipped = payload.to_vec();
        flipped[0] ^= 0xFF;
        let mut bad_sha_src = ScriptedChunkSource {
            items: std::collections::VecDeque::from([Ok(bytes::Bytes::from(flipped))]),
        };
        let err = write_chunks_to_path_verified(
            "k-bad-sha",
            &bad_sha_path,
            &mut bad_sha_src,
            Some(payload.len() as u64),
            Some(&good_sha),
            1024,
        )
        .await
        .expect_err("SHA-256 mismatch must fail");
        assert!(
            err.to_string().contains("SHA-256 checksum mismatch"),
            "{err}"
        );
        assert!(!bad_sha_path.exists());

        // 4. Streamed byte cap exceeded rejects mid-stream and cleans up unique .tmp.
        let cap_path = dir.join("over-cap.bin");
        let mut cap_src = ScriptedChunkSource {
            items: std::collections::VecDeque::from([
                Ok(bytes::Bytes::from_static(&payload[..10])),
                Ok(bytes::Bytes::from_static(&payload[10..])),
            ]),
        };
        let err =
            write_chunks_to_path_verified("k-over-cap", &cap_path, &mut cap_src, None, None, 15)
                .await
                .expect_err("stream exceeding byte cap must fail");
        assert!(err.to_string().contains("exceed byte cap"), "{err}");
        assert!(!cap_path.exists());

        // 5. Concurrent downloads into the SAME target path use unique PID+nanos+seq
        //    temp files and both succeed without clobbering each other's .tmp.
        let shared_path = dir.join("concurrent.bin");
        let p1 = shared_path.clone();
        let p2 = shared_path.clone();
        let sha1 = good_sha.clone();
        let sha2 = good_sha.clone();
        let (r1, r2) = tokio::join!(
            async move {
                let mut s = ScriptedChunkSource {
                    items: std::collections::VecDeque::from([Ok(bytes::Bytes::from_static(
                        payload,
                    ))]),
                };
                write_chunks_to_path_verified(
                    "k-c1",
                    &p1,
                    &mut s,
                    Some(payload.len() as u64),
                    Some(&sha1),
                    1024,
                )
                .await
            },
            async move {
                let mut s = ScriptedChunkSource {
                    items: std::collections::VecDeque::from([Ok(bytes::Bytes::from_static(
                        payload,
                    ))]),
                };
                write_chunks_to_path_verified(
                    "k-c2",
                    &p2,
                    &mut s,
                    Some(payload.len() as u64),
                    Some(&sha2),
                    1024,
                )
                .await
            }
        );
        assert_eq!(r1.expect("concurrent writer 1"), payload.len() as u64);
        assert_eq!(r2.expect("concurrent writer 2"), payload.len() as u64);
        assert_eq!(std::fs::read(&shared_path).expect("read shared"), payload);

        // Zero leftover .tmp-* files in dir.
        let tmps: Vec<_> = std::fs::read_dir(&dir)
            .expect("read dir")
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
            .collect();
        assert!(tmps.is_empty(), "leftover tmp files: {tmps:?}");

        // Source-level proof that get_to_path_capped enables ChecksumMode::Enabled.
        let src = include_str!("s3_cold.rs");
        let prod = src.split("#[cfg(test)]").next().unwrap_or("");
        let get_body = prod
            .split("fn get_to_path_capped(")
            .nth(1)
            .expect("get_to_path_capped present");
        assert!(
            get_body.contains(".checksum_mode(aws_sdk_s3::types::ChecksumMode::Enabled)"),
            "F14: get_to_path_capped must enable ChecksumMode::Enabled"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Quote 68: the in-memory read a packed segment is judged on refuses a
    /// short, a changed and an over-long body.
    #[tokio::test]
    async fn test_collect_chunks_verified_checks_length_checksum_and_cap() {
        use sha2::Digest as _;
        let payload = b"a packed segment as S3 returns it";
        let digest: [u8; 32] = sha2::Sha256::digest(payload).into();
        let sha = base64_encode(&digest);
        let len = payload.len() as u64;
        let source = |parts: Vec<&'static [u8]>| ScriptedChunkSource {
            items: parts
                .into_iter()
                .map(|p| Ok(bytes::Bytes::from_static(p)))
                .collect(),
        };
        let mut good = source(vec![&payload[..5], &payload[5..]]);
        let got = collect_chunks_verified("k", &mut good, Some(len), Some(&sha), len)
            .await
            .expect("whole");
        assert_eq!(got, payload);

        let mut short = source(vec![&payload[..5]]);
        let e = collect_chunks_verified("k", &mut short, Some(len), Some(&sha), len)
            .await
            .expect_err("short");
        assert!(e.to_string().contains("length mismatch"), "{e}");

        let mut other = source(vec![b"A packed segment as S3 returns it"]);
        let e = collect_chunks_verified("k", &mut other, Some(len), Some(&sha), len)
            .await
            .expect_err("changed");
        assert!(e.to_string().contains("SHA-256 checksum mismatch"), "{e}");

        let mut announced = source(vec![payload]);
        let e = collect_chunks_verified("k", &mut announced, Some(len), None, len - 1)
            .await
            .expect_err("announced over the cap");
        assert!(e.to_string().contains("exceeds byte cap"), "{e}");
        let mut unannounced = source(vec![&payload[..9], &payload[9..]]);
        let e = collect_chunks_verified("k", &mut unannounced, None, None, len - 1)
            .await
            .expect_err("streamed over the cap");
        assert!(e.to_string().contains("exceed byte cap"), "{e}");
    }

    #[test]
    fn test_resolve_full_object_sha256_skips_composite_multipart_checksums() {
        // Full-object digest passes through trimmed.
        assert_eq!(
            resolve_full_object_sha256(
                false,
                Some("  47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU= ")
            ),
            Some("47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=".to_string())
        );
        // Composite ChecksumType::Composite is skipped even without `-N` suffix.
        assert_eq!(
            resolve_full_object_sha256(true, Some("47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=")),
            None
        );
        // Multipart `-<part_count>` suffix is skipped even if checksum_type was absent.
        assert_eq!(
            resolve_full_object_sha256(
                false,
                Some("47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=-4")
            ),
            None
        );
        assert_eq!(resolve_full_object_sha256(false, Some("   ")), None);
        assert_eq!(resolve_full_object_sha256(false, None), None);
    }
}
