//! AWS SigV4 request signing for CloudWatch Logs `FilterLogEvents` —
//! faithful port of the retired reference implementation:897-991 (`_sigv4_signing_key` +
//! `build_cloudwatch_sigv4_request`) plus the pure CLI/portal parsers.
//!
//! HMAC-SHA256 is hand-rolled on top of the workspace-pinned `sha2`
//! (the only `hmac` crate in the lock is the digest-0.10-generation
//! 0.12.1, incompatible with sha2 0.11; a 15-line RFC 2104 implementation
//! avoids a new pin). Pinned by RFC 4231 vectors + legacy-derived goldens.

use sha2::{Digest, Sha256};

/// RFC 2104 HMAC-SHA256.
pub fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut key_block = [0u8; BLOCK];
    if key.len() > BLOCK {
        let digest = Sha256::digest(key);
        key_block[..32].copy_from_slice(&digest);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; BLOCK];
    let mut opad = [0x5cu8; BLOCK];
    for i in 0..BLOCK {
        ipad[i] ^= key_block[i];
        opad[i] ^= key_block[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(msg);
    let inner_digest = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_digest);
    outer.finalize().into()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn sha256_hex(data: &[u8]) -> String {
    hex(&Sha256::digest(data))
}

/// legacy `_sigv4_signing_key` — the AWS SigV4 HMAC derivation chain.
pub fn sigv4_signing_key(secret: &str, date_stamp: &str, region: &str, service: &str) -> [u8; 32] {
    let k_date = hmac_sha256(format!("AWS4{secret}").as_bytes(), date_stamp.as_bytes());
    let k_region = hmac_sha256(&k_date, region.as_bytes());
    let k_service = hmac_sha256(&k_region, service.as_bytes());
    hmac_sha256(&k_service, b"aws4_request")
}

/// Signing timestamp — passed in so the builder stays pure/testable
/// (mirror of the legacy `amz_now: datetime` parameter).
#[derive(Debug, Clone)]
pub struct AmzNow {
    /// `%Y%m%dT%H%M%SZ`
    pub amz_date: String,
    /// `%Y%m%d`
    pub date_stamp: String,
}

impl AmzNow {
    pub fn from_utc(now: chrono::DateTime<chrono::Utc>) -> Self {
        Self {
            amz_date: now.format("%Y%m%dT%H%M%SZ").to_string(),
            date_stamp: now.format("%Y%m%d").to_string(),
        }
    }
}

/// Pure builder for a SigV4-signed CloudWatch Logs `FilterLogEvents` POST.
/// Returns `(url, body_bytes, headers)` — byte-identical to the legacy
/// builder for identical inputs (the request BODY is constructed manually
/// in legacy dict-insertion order with compact separators, because the
/// body bytes feed the payload hash and therefore the signature).
// APPROVED: argument list mirrors the legacy builder positionally (golden-vector parity contract).
#[allow(clippy::too_many_arguments)]
pub fn build_cloudwatch_sigv4_request(
    region: &str,
    log_group: &str,
    start_ms: i64,
    limit: i64,
    filter_pattern: Option<&str>,
    access_key: &str,
    secret_key: &str,
    session_token: Option<&str>,
    amz_now: &AmzNow,
) -> (String, Vec<u8>, Vec<(String, String)>) {
    build_cloudwatch_sigv4_request_paged(
        region,
        log_group,
        start_ms,
        limit,
        filter_pattern,
        None,
        access_key,
        secret_key,
        session_token,
        amz_now,
    )
}

/// Paged builder for a SigV4-signed CloudWatch Logs `FilterLogEvents` POST
/// supporting optional `nextToken` pagination and trimming credential/header values.
// APPROVED: extends the positional legacy SigV4 builder with optional nextToken pagination.
#[allow(clippy::too_many_arguments)]
pub fn build_cloudwatch_sigv4_request_paged(
    region: &str,
    log_group: &str,
    start_ms: i64,
    limit: i64,
    filter_pattern: Option<&str>,
    next_token: Option<&str>,
    access_key: &str,
    secret_key: &str,
    session_token: Option<&str>,
    amz_now: &AmzNow,
) -> (String, Vec<u8>, Vec<(String, String)>) {
    let region = region.trim();
    let access_key = access_key.trim();
    let secret_key = secret_key.trim();
    let session_token = session_token.map(str::trim).filter(|t| !t.is_empty());

    let service = "logs";
    let host = format!("logs.{region}.amazonaws.com");
    let url = format!("https://{host}/");
    let amz_date = amz_now.amz_date.trim();
    let date_stamp = amz_now.date_stamp.trim();
    let target = "Logs_20140328.FilterLogEvents";
    let content_type = "application/x-amz-json-1.1";

    // legacy: json.dumps({logGroupName, startTime, limit[, filterPattern][, nextToken]},
    // separators=(",", ":")) — insertion order, compact.
    let clamped_limit = limit.clamp(1, 10_000);
    let group_json = serde_json::Value::String(log_group.to_string()).to_string();
    let mut body_str = format!(
        "{{\"logGroupName\":{group_json},\"startTime\":{start_ms},\"limit\":{clamped_limit}"
    );
    if let Some(fp) = filter_pattern
        && !fp.is_empty()
    {
        let fp_json = serde_json::Value::String(fp.to_string()).to_string();
        body_str.push_str(&format!(",\"filterPattern\":{fp_json}"));
    }
    if let Some(token) = next_token
        && !token.is_empty()
    {
        let token_json = serde_json::Value::String(token.to_string()).to_string();
        body_str.push_str(&format!(",\"nextToken\":{token_json}"));
    }
    body_str.push('}');
    let body = body_str.into_bytes();
    let payload_hash = sha256_hex(&body);

    // Canonical headers sorted by lowercase name (x-amz-security-token
    // slots BEFORE x-amz-target when present). Trim every header value so
    // canonical signing and outbound HTTP headers stay identical.
    let mut header_pairs: Vec<(String, String)> = vec![
        ("content-type".into(), content_type.trim().into()),
        ("host".into(), host.trim().into()),
        ("x-amz-content-sha256".into(), payload_hash.trim().into()),
        ("x-amz-date".into(), amz_date.into()),
        ("x-amz-target".into(), target.trim().into()),
    ];
    if let Some(token) = session_token {
        header_pairs.push(("x-amz-security-token".into(), token.to_string()));
    }
    header_pairs.sort_by(|a, b| a.0.cmp(&b.0));
    let canon_headers: String = header_pairs
        .iter()
        .map(|(name, value)| format!("{name}:{}\n", value.trim()))
        .collect();
    let signed_headers: String = header_pairs
        .iter()
        .map(|(name, _)| name.as_str())
        .collect::<Vec<_>>()
        .join(";");

    let canonical_request = format!("POST\n/\n\n{canon_headers}\n{signed_headers}\n{payload_hash}");
    let scope = format!("{date_stamp}/{region}/{service}/aws4_request");
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        sha256_hex(canonical_request.as_bytes())
    );
    let signing_key = sigv4_signing_key(secret_key, date_stamp, region, service);
    let signature = hex(&hmac_sha256(&signing_key, string_to_sign.as_bytes()));
    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={access_key}/{scope}, SignedHeaders={signed_headers}, Signature={signature}"
    );
    let mut headers: Vec<(String, String)> = vec![
        ("Content-Type".into(), content_type.trim().into()),
        ("X-Amz-Date".into(), amz_date.into()),
        ("X-Amz-Content-Sha256".into(), payload_hash),
        ("X-Amz-Target".into(), target.trim().into()),
        ("Authorization".into(), authorization.trim().into()),
    ];
    if let Some(token) = session_token {
        headers.push(("X-Amz-Security-Token".into(), token.to_string()));
    }
    (url, body, headers)
}

/// legacy `parse_cloudwatch_events` — `aws logs filter-log-events` JSON →
/// compact `{ts_ms, stream, message}` list (stable-sorted by ts_ms,
/// trimmed to the newest `limit`).
pub fn parse_cloudwatch_events(stdout: &str, limit: i64) -> Vec<serde_json::Value> {
    let payload: serde_json::Value = if stdout.trim().is_empty() {
        serde_json::json!({})
    } else {
        match serde_json::from_str(stdout) {
            Ok(v) => v,
            Err(_) => return Vec::new(),
        }
    };
    parse_cloudwatch_events_value(payload, limit)
}

/// Extract CloudWatch events from an already-parsed JSON `Value`, returning
/// `(ts_ms, formatted_event)` pairs without sorting or trimming so multi-page
/// callers can select the newest `limit` events in a single pass.
pub(crate) fn parse_cloudwatch_events_unsorted(
    payload: serde_json::Value,
) -> Vec<(f64, serde_json::Value)> {
    let events = match payload {
        serde_json::Value::Object(mut map) => match map.remove("events") {
            Some(serde_json::Value::Array(arr)) => arr,
            _ => Vec::new(),
        },
        _ => Vec::new(),
    };
    let mut out: Vec<(f64, serde_json::Value)> = Vec::with_capacity(events.len());
    for ev in events {
        let serde_json::Value::Object(mut obj) = ev else {
            continue;
        };
        let ts_val = obj.remove("timestamp").unwrap_or(serde_json::Value::Null);
        let ts_ms = ts_val.as_f64().unwrap_or(0.0);
        let message = match obj.remove("message") {
            Some(serde_json::Value::String(mut s)) => {
                let trimmed_len = s.trim_end_matches('\n').len();
                s.truncate(trimmed_len);
                s
            }
            _ => String::new(),
        };
        out.push((
            ts_ms,
            serde_json::json!({
                "ts_ms": ts_val,
                "stream": obj.remove("logStreamName").unwrap_or(serde_json::Value::Null),
                "message": message,
            }),
        ));
    }
    out
}

/// Extract, sort by `ts_ms`, and trim CloudWatch events from an already-parsed
/// JSON `Value` (avoids re-parsing up-to-8 MiB replies after shape validation).
pub(crate) fn parse_cloudwatch_events_value(
    payload: serde_json::Value,
    limit: i64,
) -> Vec<serde_json::Value> {
    let mut keyed = parse_cloudwatch_events_unsorted(payload);
    keyed.sort_by(|a, b| a.0.total_cmp(&b.0));
    let out: Vec<serde_json::Value> = keyed.into_iter().map(|(_, ev)| ev).collect();
    tail_limit(out, limit)
}

/// legacy `out[-int(limit):] if limit > 0 else out`.
pub fn tail_limit(mut v: Vec<serde_json::Value>, limit: i64) -> Vec<serde_json::Value> {
    if limit > 0 {
        let len = v.len();
        let keep = (limit as usize).min(len);
        v.drain(..len - keep);
    }
    v
}

/// legacy `parse_portal_logs_raw` — ERR_BEGIN/ERR_END + APP_BEGIN/APP_END
/// marker-delimited journalctl tail → `[{section, message}]`.
pub fn parse_portal_logs_raw(raw: &str) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    let mut section: Option<&str> = None;
    for line in crate::legacy_compat::legacy_splitlines(raw) {
        let stripped = line.trim();
        match stripped {
            "ERR_BEGIN" => {
                section = Some("err");
                continue;
            }
            "APP_BEGIN" => {
                section = Some("app");
                continue;
            }
            "ERR_END" | "APP_END" => {
                section = None;
                continue;
            }
            _ => {}
        }
        let Some(sec) = section else { continue };
        out.push(serde_json::json!({
            "section": sec,
            "message": line.trim_end_matches('\n'),
        }));
    }
    out
}

/// legacy `filter_and_trim_portal_events` — client-side substring filter +
/// newest-`limit` trim.
pub fn filter_and_trim_portal_events(
    events: Vec<serde_json::Value>,
    filter_pattern: Option<&str>,
    limit: i64,
) -> Vec<serde_json::Value> {
    let filtered = match filter_pattern {
        Some(fp) if !fp.is_empty() => {
            let needle = fp.trim().to_string();
            events
                .into_iter()
                .filter(|e| {
                    e.get("message")
                        .and_then(|m| m.as_str())
                        .unwrap_or("")
                        .contains(&needle)
                })
                .collect()
        }
        _ => events,
    };
    tail_limit(filtered, limit)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 4231 test case 2 (key "Jefe").
    #[test]
    fn hmac_sha256_rfc4231_case2() {
        let out = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(
            hex(&out),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    /// RFC 4231 test case 6 (key longer than the block size).
    #[test]
    fn hmac_sha256_rfc4231_case6_long_key() {
        let key = vec![0xaau8; 131];
        let out = hmac_sha256(
            &key,
            b"Test Using Larger Than Block-Size Key - Hash Key First",
        );
        assert_eq!(
            hex(&out),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
    }

    /// Golden derived from the LIVE the retired reference implementation `_sigv4_signing_key`
    /// (2026-07-18).
    #[test]
    fn signing_key_matches_legacy_golden() {
        let key = sigv4_signing_key(
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
            "20150830",
            "us-east-1",
            "iam",
        );
        assert_eq!(
            hex(&key),
            "2c94c0cf5378ada6887f09bb697df8fc0affdb34ba1cdd5bda32b664bd55b73c"
        );
    }

    /// Goldens generated from the LIVE the retired reference implementation
    /// `build_cloudwatch_sigv4_request` (2026-07-18) — url, body bytes and
    /// every header must be byte-identical, signature included.
    #[test]
    fn sigv4_request_matches_legacy_golden_no_token() {
        let amz = AmzNow {
            amz_date: "20260718T053000Z".into(),
            date_stamp: "20260718".into(),
        };
        let (url, body, headers) = build_cloudwatch_sigv4_request(
            "ap-south-1",
            "/tickvault/prod/app",
            1_752_800_000_000,
            100,
            Some("ERROR"),
            "AKIDEXAMPLE",
            "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
            None,
            &amz,
        );
        assert_eq!(url, "https://logs.ap-south-1.amazonaws.com/");
        assert_eq!(
            String::from_utf8(body).unwrap(),
            "{\"logGroupName\":\"/tickvault/prod/app\",\"startTime\":1752800000000,\"limit\":100,\"filterPattern\":\"ERROR\"}"
        );
        let h: std::collections::BTreeMap<_, _> = headers.into_iter().collect();
        assert_eq!(h["X-Amz-Date"], "20260718T053000Z");
        assert_eq!(
            h["X-Amz-Content-Sha256"],
            "8d9dde8eb62fe6a9a325413ccfdb714530e95b9526d2483a0a1bb6e6997a367b"
        );
        assert_eq!(h["Content-Type"], "application/x-amz-json-1.1");
        assert_eq!(h["X-Amz-Target"], "Logs_20140328.FilterLogEvents");
        assert_eq!(
            h["Authorization"],
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20260718/ap-south-1/logs/aws4_request, \
             SignedHeaders=content-type;host;x-amz-content-sha256;x-amz-date;x-amz-target, \
             Signature=336601fbfddd34ad24fc7a84f5b24c6a53f0ade26a3db9123840f2b2b060ae4c"
        );
        assert!(!h.contains_key("X-Amz-Security-Token"));
    }

    #[test]
    fn sigv4_request_matches_legacy_golden_with_session_token() {
        let amz = AmzNow {
            amz_date: "20300102T030405Z".into(),
            date_stamp: "20300102".into(),
        };
        let (url, body, headers) = build_cloudwatch_sigv4_request(
            "us-east-1",
            "/g",
            5,
            20_000, // clamps to 10000
            None,
            "AK",
            "SK",
            Some("TOKEN123"),
            &amz,
        );
        assert_eq!(url, "https://logs.us-east-1.amazonaws.com/");
        assert_eq!(
            String::from_utf8(body).unwrap(),
            "{\"logGroupName\":\"/g\",\"startTime\":5,\"limit\":10000}"
        );
        let h: std::collections::BTreeMap<_, _> = headers.into_iter().collect();
        assert_eq!(h["X-Amz-Security-Token"], "TOKEN123");
        assert_eq!(
            h["Authorization"],
            "AWS4-HMAC-SHA256 Credential=AK/20300102/us-east-1/logs/aws4_request, \
             SignedHeaders=content-type;host;x-amz-content-sha256;x-amz-date;x-amz-security-token;x-amz-target, \
             Signature=a525b3da1a9fdd6e19c5e7698be138596a1601297687faa21058bdd473c544a2"
        );
    }

    #[test]
    fn parse_events_sorts_and_trims() {
        let stdout = r#"{"events":[
            {"timestamp": 300, "logStreamName": "s1", "message": "c\n"},
            {"timestamp": 100, "logStreamName": "s2", "message": "a"},
            {"timestamp": 200, "logStreamName": "s3", "message": "b"},
            "not-a-dict"
        ]}"#;
        let out = parse_cloudwatch_events(stdout, 2);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0]["message"], "b");
        assert_eq!(out[1]["message"], "c"); // trailing \n stripped
        assert!(parse_cloudwatch_events("not json", 5).is_empty());
        assert!(parse_cloudwatch_events("", 5).is_empty());
    }

    #[test]
    fn portal_raw_parser_sections() {
        let raw = "junk\nERR_BEGIN\ne1\ne2\nERR_END\nbetween\nAPP_BEGIN\na1\nAPP_END\n";
        let out = parse_portal_logs_raw(raw);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0]["section"], "err");
        assert_eq!(out[0]["message"], "e1");
        assert_eq!(out[2]["section"], "app");
        assert_eq!(out[2]["message"], "a1");
    }

    #[test]
    fn portal_filter_and_trim() {
        let events =
            parse_portal_logs_raw("ERR_BEGIN\nfoo ERROR one\nplain\nfoo ERROR two\nERR_END");
        let out = filter_and_trim_portal_events(events, Some("ERROR"), 1);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["message"], "foo ERROR two");
    }

    #[test]
    fn test_sigv4_signing_key_derives_deterministic_key_per_scope() {
        let k1 = sigv4_signing_key("secret", "20261216", "ap-south-1", "logs");
        let k2 = sigv4_signing_key("secret", "20261216", "us-east-1", "logs");
        assert_eq!(
            k1,
            sigv4_signing_key("secret", "20261216", "ap-south-1", "logs")
        );
        assert_ne!(k1, k2);
    }

    #[test]
    fn test_from_utc_formats_amz_date_and_stamp() {
        let dt = chrono::DateTime::parse_from_rfc3339("2026-12-16T07:08:09Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let amz = AmzNow::from_utc(dt);
        assert_eq!(amz.amz_date, "20261216T070809Z");
        assert_eq!(amz.date_stamp, "20261216");
    }

    #[test]
    fn test_build_cloudwatch_sigv4_request_trims_credentials_and_session_token() {
        let amz = AmzNow {
            amz_date: " 20261216T070809Z \n".into(),
            date_stamp: " 20261216 ".into(),
        };
        let (url_dirty, body_dirty, headers_dirty) = build_cloudwatch_sigv4_request(
            " ap-south-1\n",
            "/tickvault/prod/app",
            1000,
            50,
            Some("ERR"),
            " AKID123\r\n",
            "\tSECRET456 ",
            Some("  TOK789\n"),
            &amz,
        );
        let clean_amz = AmzNow {
            amz_date: "20261216T070809Z".into(),
            date_stamp: "20261216".into(),
        };
        let (url_clean, body_clean, headers_clean) = build_cloudwatch_sigv4_request(
            "ap-south-1",
            "/tickvault/prod/app",
            1000,
            50,
            Some("ERR"),
            "AKID123",
            "SECRET456",
            Some("TOK789"),
            &clean_amz,
        );
        assert_eq!(url_dirty, url_clean);
        assert_eq!(body_dirty, body_clean);
        assert_eq!(headers_dirty, headers_clean);
        // Whitespace-only session token must be omitted completely.
        let (_, _, no_tok_headers) = build_cloudwatch_sigv4_request(
            "ap-south-1",
            "/tickvault/prod/app",
            1000,
            50,
            None,
            "AKID123",
            "SECRET456",
            Some("   \n\t "),
            &clean_amz,
        );
        assert!(
            no_tok_headers
                .iter()
                .all(|(k, _)| k != "X-Amz-Security-Token")
        );
    }

    #[test]
    fn test_build_cloudwatch_sigv4_request_paged_includes_next_token_and_signs_body() {
        let amz = AmzNow {
            amz_date: "20261216T070809Z".into(),
            date_stamp: "20261216".into(),
        };
        let (_, body_page1, headers_page1) = build_cloudwatch_sigv4_request_paged(
            "ap-south-1",
            "/tickvault/prod/app",
            1000,
            50,
            Some("ERROR"),
            None,
            "AKID",
            "SECRET",
            None,
            &amz,
        );
        let (_, body_page2, headers_page2) = build_cloudwatch_sigv4_request_paged(
            "ap-south-1",
            "/tickvault/prod/app",
            1000,
            50,
            Some("ERROR"),
            Some("tok-page-2"),
            "AKID",
            "SECRET",
            None,
            &amz,
        );
        let s1 = String::from_utf8(body_page1).unwrap();
        let s2 = String::from_utf8(body_page2).unwrap();
        assert!(!s1.contains("nextToken"));
        assert!(s2.contains("\"nextToken\":\"tok-page-2\""));
        assert_ne!(headers_page1, headers_page2);
        // Empty next_token behaves identically to None.
        let (_, body_empty, _) = build_cloudwatch_sigv4_request_paged(
            "ap-south-1",
            "/tickvault/prod/app",
            1000,
            50,
            Some("ERROR"),
            Some(""),
            "AKID",
            "SECRET",
            None,
            &amz,
        );
        assert_eq!(String::from_utf8(body_empty).unwrap(), s1);
    }

    #[test]
    fn test_parse_cloudwatch_events_value_sorts_and_caps_limit() {
        let payload = serde_json::json!({
            "events": [
                {"timestamp": 300, "logStreamName": "s3", "message": "third\n\n"},
                {"timestamp": 100, "logStreamName": "s1", "message": "first"},
                {"timestamp": 200, "logStreamName": "s2", "message": "second\n"}
            ]
        });
        let out = parse_cloudwatch_events_value(payload, 2);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0]["ts_ms"], 200);
        assert_eq!(out[0]["message"], "second");
        assert_eq!(out[1]["ts_ms"], 300);
        assert_eq!(out[1]["message"], "third");
    }

    #[test]
    fn test_parse_portal_logs_raw_ignores_outside_markers() {
        let out =
            parse_portal_logs_raw("ignore\nERR_BEGIN\nerr1\nERR_END\nAPP_BEGIN\napp1\nAPP_END");
        assert_eq!(out.len(), 2);
        assert_eq!(out[0]["section"], "err");
        assert_eq!(out[0]["message"], "err1");
        assert_eq!(out[1]["section"], "app");
        assert_eq!(out[1]["message"], "app1");
    }

    #[test]
    fn test_filter_and_trim_portal_events_handles_empty_filter_and_limit() {
        let events = parse_portal_logs_raw("APP_BEGIN\none\ntwo ERR\nthree ERR\nAPP_END");
        let filtered = filter_and_trim_portal_events(events.clone(), Some(" ERR "), 1);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0]["message"], "three ERR");
        let unfiltered = filter_and_trim_portal_events(events, None, 2);
        assert_eq!(unfiltered.len(), 2);
        assert_eq!(unfiltered[0]["message"], "two ERR");
    }

    #[test]
    fn test_wave50_parse_cloudwatch_events_unsorted_preserves_order_and_trims_newlines() {
        let payload = serde_json::json!({
            "events": [
                {"timestamp": 300, "logStreamName": "s3", "message": "third\n\n"},
                "not-an-object",
                {"timestamp": 100, "logStreamName": "s1", "message": "first\n"},
                {"message": 42}
            ]
        });
        let out = parse_cloudwatch_events_unsorted(payload);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].0, 300.0);
        assert_eq!(out[0].1["message"], "third");
        assert_eq!(out[0].1["stream"], "s3");
        assert_eq!(out[1].0, 100.0);
        assert_eq!(out[1].1["message"], "first");
        assert_eq!(out[2].0, 0.0);
        assert_eq!(out[2].1["message"], "");
        assert!(out[2].1["stream"].is_null());

        assert!(parse_cloudwatch_events_unsorted(serde_json::json!(null)).is_empty());
        assert!(parse_cloudwatch_events_unsorted(serde_json::json!({"events": "bad"})).is_empty());
    }
}
