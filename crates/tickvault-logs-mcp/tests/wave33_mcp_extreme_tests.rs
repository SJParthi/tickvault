//! Wave-33 Lane 6 extreme property & chaos tests for `tickvault-logs-mcp`.
//!
//! Covers Attacker 3 H7(a)-(e):
//! - (a) `grep_walk` / `tool_grep_codebase` hard `max_matches` cap (never blows past 200)
//! - (b) `tool_app_log_tail` missing-hour `continue` across overnight 08:30 IST gaps
//! - (c) `paginate_cloudwatch_pages` repeated & cyclic `nextToken` break (5,000-case fuzz)
//! - (d) `scrub_aws_credentials` zero-leak guarantee across 5,000 fuzzed credential payloads
//! - (e) `iter_errors_jsonl_files` mtime-descending ordering with filename fallback

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use tickvault_logs_mcp::config::{Ctx, EndpointsConfig};
use tickvault_logs_mcp::tools::{
    iter_errors_jsonl_files, paginate_cloudwatch_pages, scrub_aws_credentials, tool_app_log_tail,
    tool_grep_codebase,
};

struct SplitMix64(u64);

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn range(&mut self, lo: u64, hi_inclusive: u64) -> u64 {
        let span = hi_inclusive - lo + 1;
        lo + (self.next_u64() % span)
    }
}

fn fresh_temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "tv-wave33-mcp-{tag}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_with_mtime(path: &Path, content: &str, epoch_secs: u64) {
    let mut f = std::fs::File::create(path).unwrap();
    std::io::Write::write_all(&mut f, content.as_bytes()).unwrap();
    f.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(epoch_secs))
        .unwrap();
}

#[test]
fn test_grep_walk_hard_cap_never_exceeds_200_in_wide_dir_and_subdirs() {
    let base = fresh_temp_dir("grep-cap");
    let wide = base.join("wide");
    let nested = wide.join("nested");
    std::fs::create_dir_all(&nested).unwrap();

    // 450 files x 5 matches in a SINGLE directory = 2,250 matches (reproduces
    // the pre-fix 2,199-match blowup where remaining files in the same dir
    // kept appending 1 match each after crossing 200).
    let body = "MATCH_NEEDLE 1\nMATCH_NEEDLE 2\nMATCH_NEEDLE 3\nMATCH_NEEDLE 4\nMATCH_NEEDLE 5\n";
    for i in 0..450usize {
        std::fs::write(wide.join(format!("f_{i:04}.rs")), body).unwrap();
    }
    for i in 0..100usize {
        std::fs::write(nested.join(format!("n_{i:04}.rs")), body).unwrap();
    }

    let ctx = Ctx {
        repo_root: base.clone(),
        cfg: EndpointsConfig::default(),
    };
    let out = tool_grep_codebase(&ctx, "MATCH_NEEDLE", None, None).unwrap();
    assert_eq!(out["ok"], json!(true), "{out}");
    assert_eq!(out["match_count"], json!(200), "{out}");
    assert_eq!(out["matches"].as_array().unwrap().len(), 200);
    assert_eq!(out["truncated"], json!(true), "{out}");

    // Deterministic randomized shapes (varying files/dir and matches/file).
    let mut rng = SplitMix64::new(0x0033_A110_C001_0001);
    for trial in 0..20usize {
        let sub = base.join(format!("trial_{trial:02}"));
        std::fs::create_dir_all(&sub).unwrap();
        let files = rng.range(1, 260) as usize;
        let per_file = rng.range(1, 4) as usize;
        let expected_total = files * per_file;
        let content: String = (0..per_file)
            .map(|k| format!("TRIAL_TOK_{trial}_{k}\n"))
            .collect();
        for f in 0..files {
            std::fs::write(sub.join(format!("x_{f:04}.txt")), &content).unwrap();
        }
        let pat = format!("TRIAL_TOK_{trial}_");
        let res = tool_grep_codebase(&ctx, &pat, Some(&format!("trial_{trial:02}")), None).unwrap();
        let got = res["match_count"].as_u64().unwrap() as usize;
        assert!(got <= 200, "trial {trial}: exceeded 200 cap (got {got})");
        assert_eq!(got, expected_total.min(200), "trial {trial}: {res}");
        assert_eq!(res["truncated"], json!(expected_total >= 200));
    }

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn test_app_log_tail_crosses_overnight_0830_ist_missing_hour_gap() {
    let base = fresh_temp_dir("app-gap");
    let machine = base.join("data").join("logs").join("machine");
    std::fs::create_dir_all(&machine).unwrap();

    // Yesterday's market close hour (16:30 IST = 11:00 UTC on 2026-12-14)
    let close_body: String = (0..30)
        .map(|i| format!("close-14-11-line-{i:02}\n"))
        .collect();
    std::fs::write(machine.join("app.2026-12-14-11"), close_body).unwrap();
    // 15 overnight hours (14-12..23, 15-00..02) are MISSING because EC2 was stopped!
    // Today's 08:30 IST = 03:00 UTC on 2026-12-15 has only 3 boot lines.
    std::fs::write(
        machine.join("app.2026-12-15-03"),
        "boot-15-03-a\nboot-15-03-b\nboot-15-03-c\n",
    )
    .unwrap();

    let ctx = Ctx {
        repo_root: base.clone(),
        cfg: EndpointsConfig::default(),
    };
    let out = tool_app_log_tail(&ctx, 20, Some("2026-12-15"));
    assert_eq!(out["ok"], json!(true), "{out}");
    assert_eq!(out["returned"], json!(20), "{out}");
    assert_eq!(out["truncated"], json!(false), "{out}");
    let lines = out["lines"].as_array().unwrap();
    assert_eq!(lines.len(), 20);
    assert_eq!(lines[0], json!("close-14-11-line-13"));
    assert_eq!(lines[16], json!("close-14-11-line-29"));
    assert_eq!(lines[17], json!("boot-15-03-a"));
    assert_eq!(lines[19], json!("boot-15-03-c"));

    // Multi-gap sparse hours inside the 24-hour window all stitch in chronological order,
    // while a file >24 hours old is NOT pulled.
    let base2 = fresh_temp_dir("app-gap-24h");
    let machine2 = base2.join("data").join("logs").join("machine");
    std::fs::create_dir_all(&machine2).unwrap();
    // 25 hours before 2026-12-16-10 is 2026-12-15-09 (outside 24h cap -> ignored).
    std::fs::write(machine2.join("app.2026-12-15-09"), "too-old-25h\n").unwrap();
    // 24 hours before 2026-12-16-10 is 2026-12-15-10 (at 24h edge -> included).
    std::fs::write(machine2.join("app.2026-12-15-10"), "edge-24h\n").unwrap();
    // 8 hours before is 2026-12-16-02.
    std::fs::write(machine2.join("app.2026-12-16-02"), "mid-gap\n").unwrap();
    // Primary newest file.
    std::fs::write(machine2.join("app.2026-12-16-10"), "newest-10\n").unwrap();

    let ctx2 = Ctx {
        repo_root: base2.clone(),
        cfg: EndpointsConfig::default(),
    };
    let out2 = tool_app_log_tail(&ctx2, 10, Some("2026-12-16"));
    assert_eq!(out2["ok"], json!(true), "{out2}");
    assert_eq!(
        out2["lines"],
        json!(["edge-24h", "mid-gap", "newest-10"]),
        "{out2}"
    );

    let _ = std::fs::remove_dir_all(&base);
    let _ = std::fs::remove_dir_all(&base2);
}

#[test]
fn test_paginate_cloudwatch_pages_5000_cases_breaks_on_repeated_and_cyclic_tokens() {
    let mut rng = SplitMix64::new(0x0033_C10D_5005_A00A);
    let mut immediate_repeats = 0usize;
    let mut cyclic_repeats = 0usize;
    let mut clean_eofs = 0usize;
    let mut cap_truncations = 0usize;

    for case in 0..5_000usize {
        // APPROVED: small bounded limit 1..=20 fits in i64.
        #[allow(clippy::cast_possible_wrap)]
        let limit = rng.range(1, 20) as i64;
        let limit_usize = usize::try_from(limit).unwrap();

        match case % 4 {
            0 => {
                // Immediate repeated nextToken after 1..=5 distinct pages.
                let stall_at = rng.range(1, 5) as usize;
                let mut calls = 0usize;
                let mut local_rng = SplitMix64::new(rng.next_u64());
                let (events, truncated) = paginate_cloudwatch_pages(limit, |_| {
                    calls += 1;
                    let tok_id = calls.min(stall_at);
                    let ev_n = local_rng.range(0, 4) as usize;
                    let evs: Vec<Value> = (0..ev_n)
                        .map(|_| {
                            json!({
                                "timestamp": local_rng.range(1, 100_000),
                                "logStreamName": "s",
                                "message": "m"
                            })
                        })
                        .collect();
                    Ok(json!({
                        "events": evs,
                        "nextToken": format!("tok-{tok_id}")
                    }))
                })
                .unwrap();
                assert_eq!(
                    calls,
                    stall_at + 1,
                    "case {case}: must stop immediately on first repeated token"
                );
                assert!(truncated);
                assert!(events.len() <= limit_usize);
                assert_monotone_ts(&events);
                immediate_repeats += 1;
            }
            1 => {
                // Multi-step token cycle: tok-1 -> tok-2 -> ... -> tok-K -> tok-1.
                let cycle_len = rng.range(2, 6) as usize;
                let mut calls = 0usize;
                let (events, truncated) = paginate_cloudwatch_pages(limit, |_| {
                    calls += 1;
                    let tok_id = if calls <= cycle_len { calls } else { 1 };
                    Ok(json!({
                        "events": [{
                            "timestamp": (calls as i64) * 100,
                            "logStreamName": "s",
                            "message": format!("c{calls}")
                        }],
                        "nextToken": format!("cyc-{tok_id}")
                    }))
                })
                .unwrap();
                assert_eq!(
                    calls,
                    cycle_len + 1,
                    "case {case}: must break on first cyclic token reuse"
                );
                assert!(truncated);
                assert!(events.len() <= limit_usize);
                assert_monotone_ts(&events);
                cyclic_repeats += 1;
            }
            2 => {
                // Clean EOF within 1..=8 pages (null or empty nextToken).
                let total_pages = rng.range(1, 8) as usize;
                let use_empty_str = rng.range(0, 1) == 1;
                let mut calls = 0usize;
                let (events, truncated) = paginate_cloudwatch_pages(limit, |_| {
                    calls += 1;
                    let mut obj = json!({
                        "events": [{
                            "timestamp": (calls as i64) * 50,
                            "logStreamName": "s",
                            "message": format!("p{calls}")
                        }]
                    });
                    if calls < total_pages {
                        obj["nextToken"] = json!(format!("u-{calls}"));
                    } else if use_empty_str {
                        obj["nextToken"] = json!("");
                    }
                    Ok(obj)
                })
                .unwrap();
                assert_eq!(calls, total_pages);
                assert!(!truncated);
                assert_eq!(events.len(), total_pages.min(limit_usize));
                assert_monotone_ts(&events);
                clean_eofs += 1;
            }
            _ => {
                // Unbounded unique tokens hit MAX_CW_PAGES = 10 cap.
                let mut calls = 0usize;
                let (events, truncated) = paginate_cloudwatch_pages(limit, |_| {
                    calls += 1;
                    Ok(json!({
                        "events": [{
                            "timestamp": (calls as i64) * 10,
                            "logStreamName": "s",
                            "message": format!("cap{calls}")
                        }],
                        "nextToken": format!("uniq-{calls}")
                    }))
                })
                .unwrap();
                assert_eq!(calls, 10);
                assert!(truncated);
                assert_eq!(events.len(), 10usize.min(limit_usize));
                assert_monotone_ts(&events);
                cap_truncations += 1;
            }
        }
    }

    assert_eq!(immediate_repeats, 1_250);
    assert_eq!(cyclic_repeats, 1_250);
    assert_eq!(clean_eofs, 1_250);
    assert_eq!(cap_truncations, 1_250);
}

fn assert_monotone_ts(events: &[Value]) {
    for pair in events.windows(2) {
        let a = pair[0]["ts_ms"].as_f64().unwrap_or(0.0);
        let b = pair[1]["ts_ms"].as_f64().unwrap_or(0.0);
        assert!(a <= b, "events not sorted by ts_ms: {a} > {b}");
    }
}

#[test]
fn prop_iter_errors_jsonl_files_mtime_descending_with_filename_fallback() {
    let base = fresh_temp_dir("iter-mtime");
    let machine = base.join("machine");
    std::fs::create_dir_all(&machine).unwrap();

    // 1) Active bare `errors.jsonl` with newer mtime MUST sort FIRST (ahead of rotated files!).
    write_with_mtime(
        &machine.join("errors.jsonl.2026-12-20-08"),
        "r8",
        1_700_000_100,
    );
    write_with_mtime(
        &machine.join("errors.jsonl.2026-12-20-09"),
        "r9",
        1_700_000_200,
    );
    write_with_mtime(&machine.join("errors.jsonl"), "active-bare", 1_700_000_300);

    let names: Vec<String> = iter_errors_jsonl_files(&machine)
        .into_iter()
        .map(|(n, _)| n)
        .collect();
    assert_eq!(
        names,
        vec![
            "errors.jsonl",
            "errors.jsonl.2026-12-20-09",
            "errors.jsonl.2026-12-20-08",
        ]
    );

    std::fs::remove_file(machine.join("errors.jsonl.2026-12-20-08")).unwrap();
    std::fs::remove_file(machine.join("errors.jsonl.2026-12-20-09")).unwrap();

    // 2) Randomized mtime & tie-breaking oracle over 200 permutations.
    let mut rng = SplitMix64::new(0x0033_FA57_6006_BEEF);
    let file_names = [
        "errors.jsonl",
        "errors.jsonl.2026-12-20-01",
        "errors.jsonl.2026-12-20-02",
        "errors.jsonl.2026-12-20-03",
        "errors.jsonl.2026-12-20-04",
        "errors.jsonl.2026-12-20-05",
    ];
    for trial in 0..200usize {
        let mut expected: Vec<(u64, String)> = Vec::with_capacity(file_names.len());
        // Deliberately use a small timestamp pool (0..=3) on half the trials to
        // heavily exercise equal-mtime filename-descending fallback!
        let ts_max = if trial % 2 == 0 { 3 } else { 10_000 };
        for fname in file_names {
            let ts = 1_700_000_000 + rng.range(0, ts_max);
            write_with_mtime(&machine.join(fname), fname, ts);
            expected.push((ts, fname.to_string()));
        }
        expected.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
        let expected_names: Vec<String> = expected.into_iter().map(|(_, n)| n).collect();
        let got_names: Vec<String> = iter_errors_jsonl_files(&machine)
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        assert_eq!(got_names, expected_names, "trial {trial}");
    }

    let _ = std::fs::remove_dir_all(&base);
}

fn random_alnum(rng: &mut SplitMix64, alphabet: &[u8], len: usize) -> String {
    (0..len)
        .map(|_| alphabet[(rng.next_u64() as usize) % alphabet.len()] as char)
        .collect()
}

#[test]
fn prop_scrub_aws_credentials_5000_fuzzed_payloads() {
    let mut rng = SplitMix64::new(0x0033_5EC7_7007_CAFE);
    let upper = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let hex = b"0123456789abcdef";
    let b64 = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/_-";
    let key_prefixes = ["AKIA", "ASIA", "AROA", "AIDA", "AGPA", "ANPA"];

    for case in 0..5_000usize {
        let prefix = key_prefixes[(rng.next_u64() as usize) % key_prefixes.len()];
        let access_key = format!("{prefix}{}", random_alnum(&mut rng, upper, 16));
        let sig = random_alnum(&mut rng, hex, 64);
        let sess_tok = format!("FwoG{}", random_alnum(&mut rng, b64, 48));
        let secret_key = random_alnum(&mut rng, b64, 40);
        let bearer = format!("tok_{}", random_alnum(&mut rng, b64, 24));

        let mut secrets = HashSet::new();
        let raw = match case % 5 {
            0 => {
                secrets.insert(access_key.clone());
                secrets.insert(sig.clone());
                format!(
                    "Authorization: AWS4-HMAC-SHA256 Credential={access_key}/20261220/ap-south-1/logs/aws4_request, SignedHeaders=host;x-amz-date, Signature={sig}\nThrottlingException: Rate exceeded"
                )
            }
            1 => {
                secrets.insert(sess_tok.clone());
                secrets.insert(access_key.clone());
                format!(
                    "ExpiredTokenException: X-Amz-Security-Token={sess_tok}&X-Amz-Credential={access_key}%2F20261220"
                )
            }
            2 => {
                secrets.insert(secret_key.clone());
                secrets.insert(sess_tok.clone());
                format!(
                    r#"{{"error":"UnrecognizedClientException","aws_secret_access_key":"{secret_key}","session_token": "{sess_tok}"}}"#
                )
            }
            3 => {
                secrets.insert(bearer.clone());
                secrets.insert(access_key.clone());
                format!("HTTP 403 Forbidden for {access_key} header Bearer {bearer}")
            }
            _ => {
                secrets.insert(sig.clone());
                secrets.insert(sess_tok.clone());
                format!(
                    "InvalidSignatureException: X-Amz-Signature: {sig}; security_token={sess_tok}; ok-context"
                )
            }
        };

        let scrubbed = scrub_aws_credentials(&raw);
        for leaked in &secrets {
            assert!(
                !scrubbed.contains(leaked.as_str()),
                "case {case}: credential `{leaked}` leaked in scrubbed output: {scrubbed}"
            );
        }
        if case % 5 == 0 {
            assert!(
                scrubbed.contains("ThrottlingException: Rate exceeded"),
                "case {case}: non-secret error message should remain readable: {scrubbed}"
            );
        }
    }
}
