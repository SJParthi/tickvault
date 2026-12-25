//! Wave-33 Lane 6 extreme property & chaos tests for `tickvault-aws-lambdas`.
//!
//! Covers:
//! - `budget_stop_latch::latch_names_an_earlier_month` (5,000-case valid/invalid `YYYY-MM` fuzzing)
//! - `telegram_webhook::{chunk_telegram_message, fold_records, deliver, prune_alert_cache}`
//!   (5,000-case chunking & UTF-8 boundary fuzzing, oversized recovered-line batching,
//!   partial-2xx `AlertCache` commit invariants, and 512-entry O(1) memory bound)
//! - `budget_spend::is_from_earlier_utc_month`, `budget_digest::render_digest_for_reading`,
//!   and `operator_control::format_mtd_cost_reading` (5,000-case UTC day 3+ lag fuzzing)
//! - `operator_control_commands::VIEW_COMMANDS` & `operator_control_action_commands::LOGS_COMMANDS`
//!   (real `bash` execution against rotated `errors.jsonl.2*`, bare `errors.jsonl`,
//!   empty rotated files, `app.2*`, and `journalctl` crash/OOM fallback)

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use chrono::{Datelike, TimeZone, Utc};
use serde_json::{Value, json};

use tickvault_aws_lambdas::budget_digest::{
    BUDGET_USD, PRIOR_MONTH_LAG_NOTE, render_digest_for_reading,
};
use tickvault_aws_lambdas::budget_spend::{
    SpendReading, figure_date_ist, is_from_earlier_utc_month,
};
use tickvault_aws_lambdas::budget_stop_latch::{billing_month_utc, latch_names_an_earlier_month};
use tickvault_aws_lambdas::hard_stop_guard::effective_budget_kill_usd;
use tickvault_aws_lambdas::operator_control::format_mtd_cost_reading;
use tickvault_aws_lambdas::operator_control_action_commands::LOGS_COMMANDS;
use tickvault_aws_lambdas::operator_control_commands::VIEW_COMMANDS;
use tickvault_aws_lambdas::telegram_webhook::{
    AlertCache, MAX_LAST_SENT_ENTRIES, TELEGRAM_MAX_MESSAGE_CHARS, chunk_telegram_message, deliver,
    fold_records, prune_alert_cache,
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

fn alarm_record(name: &str, state: &str, when: &str) -> Value {
    let payload = json!({
        "AlarmName": name,
        "NewStateValue": state,
        "NewStateReason": "Threshold Crossed: forensic detail that must stay out of Telegram",
        "StateChangeTime": when,
    });
    json!({
        "Sns": {
            "Message": payload.to_string(),
        }
    })
}

fn days_in_utc_month(year: i32, month: u32) -> u32 {
    let next = if month == 12 {
        Utc.with_ymd_and_hms(year + 1, 1, 1, 0, 0, 0)
            .single()
            .unwrap()
    } else {
        Utc.with_ymd_and_hms(year, month + 1, 1, 0, 0, 0)
            .single()
            .unwrap()
    };
    (next - chrono::Duration::days(1)).day()
}

#[test]
fn prop_budget_stop_latch_5000_valid_invalid_months() {
    let mut rng = SplitMix64::new(0x0033_BEEF_1001_CAFE);
    let mut valid_earlier_hits = 0usize;
    let mut invalid_month_rejects = 0usize;

    for i in 0..5_000usize {
        // APPROVED: small bounded years fit in i32.
        #[allow(clippy::cast_possible_truncation)]
        let now_year = rng.range(2000, 2040) as i32;
        // APPROVED: small bounded month 1..=12 fits in u32.
        #[allow(clippy::cast_possible_truncation)]
        let now_month = rng.range(1, 12) as u32;
        // APPROVED: small bounded day 1..=28 fits in u32.
        #[allow(clippy::cast_possible_truncation)]
        let now_day = rng.range(1, 28) as u32;
        let now = Utc
            .with_ymd_and_hms(now_year, now_month, now_day, 12, 0, 0)
            .single()
            .unwrap();

        match i % 5 {
            0 | 1 => {
                // Valid months 01..=12 across earlier, equal, and future years/months.
                // APPROVED: small bounded year fits in i32.
                #[allow(clippy::cast_possible_truncation)]
                let y = rng.range(1990, 2050) as i32;
                // APPROVED: small bounded month fits in u32.
                #[allow(clippy::cast_possible_truncation)]
                let m = rng.range(1, 12) as u32;
                let pad_left = if rng.range(0, 1) == 1 { " \t" } else { "" };
                let pad_right = if rng.range(0, 1) == 1 { "\n " } else { "" };
                let raw = format!("{pad_left}{y:04}-{m:02}{pad_right}");
                let expected = (y, m) < (now_year, now_month);
                assert_eq!(
                    latch_names_an_earlier_month(Some(&raw), now),
                    expected,
                    "raw={raw:?} now={now}"
                );
                if expected {
                    valid_earlier_hits += 1;
                }
            }
            2 | 3 => {
                // Invalid months: 00 or 13..=99 — MUST always be rejected, even for earlier years!
                // APPROVED: small bounded year fits in i32.
                #[allow(clippy::cast_possible_truncation)]
                let y = rng.range(1990, now_year as u64) as i32;
                let m = if rng.range(0, 5) == 0 {
                    0
                } else {
                    rng.range(13, 99)
                };
                let raw = format!("{y:04}-{m:02}");
                assert!(
                    !latch_names_an_earlier_month(Some(&raw), now),
                    "invalid month {raw:?} MUST return false for now={now}"
                );
                invalid_month_rejects += 1;
            }
            _ => {
                // Malformed / sentinel / None inputs.
                let cur = billing_month_utc(now);
                let cases: [Option<String>; 8] = [
                    None,
                    Some(String::new()),
                    Some(format!("released-{cur}")),
                    Some(format!("{now_year:04}-1")),
                    Some(format!("{now_year:04}-01-01")),
                    Some("2025/09".to_string()),
                    Some("2025-ab".to_string()),
                    Some(cur),
                ];
                let idx = (rng.next_u64() as usize) % cases.len();
                assert!(
                    !latch_names_an_earlier_month(cases[idx].as_deref(), now),
                    "malformed/current {:?} MUST return false for now={now}",
                    cases[idx]
                );
            }
        }
    }

    assert!(valid_earlier_hits > 500);
    assert!(invalid_month_rejects > 1_500);
    // Explicit edge checks for Attacker 8 H4.
    let now = Utc.with_ymd_and_hms(2026, 10, 1, 0, 0, 0).single().unwrap();
    assert!(!latch_names_an_earlier_month(Some("2025-99"), now));
    assert!(!latch_names_an_earlier_month(Some("2026-00"), now));
    assert!(!latch_names_an_earlier_month(Some("2025-00"), now));
    assert!(!latch_names_an_earlier_month(Some("2025-13"), now));
    assert!(latch_names_an_earlier_month(Some("2025-12"), now));
    assert!(latch_names_an_earlier_month(Some("2026-01"), now));
}

#[test]
fn test_chunk_telegram_message_and_oversized_recovered_batches_5000_cases() {
    let mut rng = SplitMix64::new(0x0033_CAFE_2002_BEEF);
    let fragments = [
        "token ",
        "recovered-alarm; ",
        "line-break\n",
        "✅ ",
        "🆘 ",
        "₹5,000 ",
        "— ",
        "नमस्ते ",
        "0123456789abcdef",
        "\n\n",
    ];

    for case in 0..5_000usize {
        let frag_count = rng.range(0, 60) as usize;
        let mut msg = String::new();
        for _ in 0..frag_count {
            let f = fragments[(rng.next_u64() as usize) % fragments.len()];
            msg.push_str(f);
        }
        let cap = match case % 7 {
            0 => 0,
            1 => 1,
            2 => 5,
            3 => 17,
            4 => 64,
            5 => 256,
            _ => TELEGRAM_MAX_MESSAGE_CHARS,
        };
        let eff_cap = cap.max(1);
        let chunks = chunk_telegram_message(&msg, cap);
        assert!(!chunks.is_empty(), "case {case} produced zero chunks");
        for chunk in &chunks {
            let char_len = chunk.chars().count();
            assert!(
                char_len <= eff_cap,
                "case {case}: chunk len {char_len} > cap {eff_cap}: {chunk:?}"
            );
        }
    }

    // Multi-line message strictly > 3800 chars splits at newline boundaries without
    // losing any line.
    let multiline: String = (0..180)
        .map(|i| format!("Line #{i:03}: tickvault diagnostic payload abcdefghijklmnopqrstuvwxyz"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(multiline.chars().count() > TELEGRAM_MAX_MESSAGE_CHARS);
    let chunks = chunk_telegram_message(&multiline, TELEGRAM_MAX_MESSAGE_CHARS);
    assert!(chunks.len() >= 3);
    for c in &chunks {
        assert!(c.chars().count() <= TELEGRAM_MAX_MESSAGE_CHARS);
    }
    let rejoined: Vec<&str> = chunks.iter().flat_map(|c| c.lines()).collect();
    assert_eq!(rejoined.len(), 180);

    // Oversized lone-OK recovery batch (250 alarms -> >15,000 chars) packs into
    // multiple complete "✅ Recovered: ... — ... IST" messages each <= 3800 chars.
    let records: Vec<Value> = (0..250)
        .map(|i| {
            alarm_record(
                &format!("tv-prod-synthetic-long-alarm-name-for-recovery-batch-{i:03}"),
                "OK",
                "2026-12-20T04:15:00.000+0000",
            )
        })
        .collect();
    let mut cache: AlertCache = HashMap::new();
    let texts = fold_records(&records, 1_797_740_100.0, &mut cache);
    assert!(
        texts.len() >= 4,
        "250 long OK alarms must split into multiple messages, got {}",
        texts.len()
    );
    let mut all_joined = String::new();
    for text in &texts {
        let len = text.chars().count();
        assert!(
            len <= TELEGRAM_MAX_MESSAGE_CHARS,
            "recovered batch exceeded cap: {len} > {TELEGRAM_MAX_MESSAGE_CHARS}"
        );
        assert!(text.starts_with("✅ Recovered: "), "{text}");
        assert!(text.ends_with(" IST"), "{text}");
        all_joined.push_str(text);
        all_joined.push('\n');
    }
    for i in 0..250 {
        let needle = format!("recovery batch {i:03}");
        assert!(
            all_joined.contains(&needle),
            "missing alarm {i:03} across chunked recovery batches"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn test_prune_alert_cache_and_telegram_deliver_partial_2xx_commit_512_cap_chaos() {
    let mut rng = SplitMix64::new(0x0033_DEAD_3003_FACE);
    let mut cache: AlertCache = HashMap::new();

    // 1) Multi-chunk delivery where chunk 1 succeeds (200) and chunk 2 fails (500):
    //    NO alarm in that failed multi-chunk group may be committed to cache!
    let giant_ok_name = format!("tv-prod-{}", "x".repeat(4_500));
    let giant_recs = vec![alarm_record(
        &giant_ok_name,
        "OK",
        "2026-12-20T04:20:00.000+0000",
    )];
    let post_idx = Arc::new(AtomicUsize::new(0));
    let post_idx_c = Arc::clone(&post_idx);
    let res = deliver(&giant_recs, 1_000.0, &mut cache, move |text| {
        assert!(text.chars().count() <= TELEGRAM_MAX_MESSAGE_CHARS);
        let n = post_idx_c.fetch_add(1, Ordering::Relaxed);
        async move {
            if n == 0 {
                Ok((200, r#"{"ok":true}"#.to_string()))
            } else {
                Ok((500, "upstream failure".to_string()))
            }
        }
    })
    .await;
    assert!(post_idx.load(Ordering::Relaxed) >= 2);
    assert_eq!(res["sent"], json!(1));
    assert!(
        !cache.contains_key(&giant_ok_name),
        "partial multi-chunk failure MUST NOT commit alarm to AlertCache"
    );

    // 2) Randomized partial-2xx chaos over 300 batches (1,200 distinct alarm names):
    //    - Failed HTTP / transport sends NEVER commit to `cache`
    //    - Confirmed 2xx sends DO commit to `cache`
    //    - `cache.len()` NEVER exceeds `MAX_LAST_SENT_ENTRIES` (512)
    let mut now = 10_000.0;
    for batch in 0..300usize {
        now += 1.0;
        let a_ok = format!("tv-prod-ok-chaos-{batch:04}");
        let a_alarm = format!("tv-prod-alarm-chaos-{batch:04}");
        let b_alarm = format!("tv-prod-alarm2-chaos-{batch:04}");
        let recs = vec![
            alarm_record(&a_ok, "OK", "2026-12-20T04:20:00.000+0000"),
            alarm_record(&a_alarm, "ALARM", "2026-12-20T04:20:00.000+0000"),
            alarm_record(&b_alarm, "ALARM", "2026-12-20T04:20:00.000+0000"),
        ];
        // Deterministic per-delivery outcome mask: 0=200, 1=400, 2=429, 3=500, 4=transport Err.
        let modes: Vec<u64> = (0..8).map(|_| rng.range(0, 4)).collect();
        let idx = Arc::new(AtomicUsize::new(0));
        let idx_c = Arc::clone(&idx);
        let sent_texts = Arc::new(std::sync::Mutex::new(Vec::<(String, bool)>::new()));
        let sent_texts_c = Arc::clone(&sent_texts);

        let _ = deliver(&recs, now, &mut cache, move |text| {
            assert!(text.chars().count() <= TELEGRAM_MAX_MESSAGE_CHARS);
            let k = idx_c.fetch_add(1, Ordering::Relaxed);
            let mode = modes[k % modes.len()];
            let ok = mode == 0;
            sent_texts_c.lock().unwrap().push((text, ok));
            async move {
                match mode {
                    0 => Ok((200, r#"{"ok":true}"#.to_string())),
                    1 => Ok((400, "Bad Request: message is too long".to_string())),
                    2 => Ok((429, "Too Many Requests".to_string())),
                    3 => Ok((500, "Internal Server Error".to_string())),
                    _ => Err("connection reset".to_string()),
                }
            }
        })
        .await;

        assert!(
            cache.len() <= MAX_LAST_SENT_ENTRIES,
            "batch {batch}: cache.len()={} exceeded MAX_LAST_SENT_ENTRIES={MAX_LAST_SENT_ENTRIES}",
            cache.len()
        );

        let log = sent_texts.lock().unwrap();
        // Each single-chunk alarm delivery whose POST failed MUST NOT be in cache.
        for (text, ok) in log.iter() {
            if !ok {
                if text.contains(&format!("ok chaos {batch:04}")) {
                    assert!(
                        !cache.contains_key(&a_ok),
                        "failed OK delivery {a_ok} must not commit to cache"
                    );
                }
                if text.contains(&format!("alarm chaos {batch:04}")) {
                    assert!(
                        !cache.contains_key(&a_alarm),
                        "failed ALARM delivery {a_alarm} must not commit to cache"
                    );
                }
                if text.contains(&format!("alarm2 chaos {batch:04}")) {
                    assert!(
                        !cache.contains_key(&b_alarm),
                        "failed ALARM2 delivery {b_alarm} must not commit to cache"
                    );
                }
            }
        }
    }

    // 3) 1,000-case property fuzz of `prune_alert_cache` oldest-eviction invariant.
    for _ in 0..1_000 {
        let mut c: AlertCache = HashMap::new();
        let n = rng.range(0, 90) as usize;
        let cap = rng.range(0, 40) as usize;
        for k in 0..n {
            let ts = if k == 0 && rng.range(0, 4) == 0 {
                f64::NAN
            } else {
                // APPROVED: small test range fits exactly in f64.
                #[allow(clippy::cast_precision_loss)]
                {
                    rng.range(1, 10_000) as f64
                }
            };
            c.insert(format!("alarm-{k:03}"), ("ALARM".to_string(), ts, 1));
        }
        let before: HashMap<String, f64> = c.iter().map(|(k, v)| (k.clone(), v.1)).collect();
        prune_alert_cache(&mut c, cap);
        assert_eq!(c.len(), n.min(cap));
        let kept: HashSet<&String> = c.keys().collect();
        // Every evicted entry must have timestamp <= every kept entry (under total_cmp).
        for (ev_k, ev_ts) in &before {
            if kept.contains(ev_k) {
                continue;
            }
            for (kp_k, kp_v) in &c {
                assert!(
                    ev_ts
                        .total_cmp(&kp_v.1)
                        .then_with(|| ev_k.cmp(kp_k))
                        .is_le(),
                    "evicted ({ev_k}, {ev_ts}) was newer than kept ({kp_k}, {})",
                    kp_v.1
                );
            }
        }
    }
}

#[test]
fn test_is_from_earlier_utc_month_budget_spend_digest_and_portal_5000_cases() {
    let mut rng = SplitMix64::new(0x0033_FEED_4004_D00D);
    let mut lagged_count = 0usize;
    let mut current_count = 0usize;

    for i in 0..5_000usize {
        // APPROVED: small test years fit in i32.
        #[allow(clippy::cast_possible_truncation)]
        let now_y = rng.range(2026, 2032) as i32;
        // APPROVED: small test months fit in u32.
        #[allow(clippy::cast_possible_truncation)]
        let now_m = rng.range(1, 12) as u32;
        let max_d = days_in_utc_month(now_y, now_m);
        // APPROVED: day 1..=31 fits in u32.
        #[allow(clippy::cast_possible_truncation)]
        let now_d = rng.range(1, u64::from(max_d)) as u32;
        // APPROVED: hour 0..=23 fits in u32.
        #[allow(clippy::cast_possible_truncation)]
        let now_h = rng.range(0, 23) as u32;
        let now = Utc
            .with_ymd_and_hms(now_y, now_m, now_d, now_h, 0, 0)
            .single()
            .unwrap();

        // APPROVED: integer cents converted cleanly to f64 USD.
        #[allow(clippy::cast_precision_loss)]
        let actual_usd = (rng.range(0, 50_000) as f64) / 100.0;

        let (stamp, expected_earlier) = match i % 5 {
            0 | 1 => {
                // Prior UTC month (including Dec -> Jan year rollover!).
                let (py, pm) = if now_m == 1 {
                    (now_y - 1, 12)
                } else {
                    (now_y, now_m - 1)
                };
                let pd = days_in_utc_month(py, pm);
                // APPROVED: exact test timestamp in f64.
                #[allow(clippy::cast_precision_loss)]
                let ts = Utc
                    .with_ymd_and_hms(py, pm, pd, 23, 59, 0)
                    .single()
                    .unwrap()
                    .timestamp() as f64;
                (Some(ts), true)
            }
            2 | 3 => {
                // Current UTC month.
                // APPROVED: day 1..=now_d fits in u32.
                #[allow(clippy::cast_possible_truncation)]
                let cd = rng.range(1, u64::from(now_d)) as u32;
                // APPROVED: exact test timestamp in f64.
                #[allow(clippy::cast_precision_loss)]
                let ts = Utc
                    .with_ymd_and_hms(now_y, now_m, cd, 0, 0, 0)
                    .single()
                    .unwrap()
                    .timestamp() as f64;
                (Some(ts), false)
            }
            _ => {
                // Unstamped / non-finite / future UTC month — never trips prior-month lag.
                let (fy, fm) = if now_m == 12 {
                    (now_y + 1, 1)
                } else {
                    (now_y, now_m + 1)
                };
                // APPROVED: exact test timestamp in f64.
                #[allow(clippy::cast_precision_loss)]
                let future_ts = Utc
                    .with_ymd_and_hms(fy, fm, 1, 0, 0, 0)
                    .single()
                    .unwrap()
                    .timestamp() as f64;
                let opts = [
                    None,
                    Some(f64::NAN),
                    Some(f64::INFINITY),
                    Some(f64::NEG_INFINITY),
                    Some(1e30),
                    Some(future_ts),
                ];
                (opts[(rng.next_u64() as usize) % opts.len()], false)
            }
        };

        assert_eq!(
            is_from_earlier_utc_month(stamp, now),
            expected_earlier,
            "case {i}: stamp={stamp:?} now={now}"
        );

        let reading = SpendReading {
            actual_usd,
            last_updated_unix_secs: stamp,
        };
        let (digest, pct) = render_digest_for_reading(now, reading);
        let portal_mtd = format_mtd_cost_reading(reading, now);

        if expected_earlier {
            lagged_count += 1;
            assert_eq!(pct, 0.0, "lagged digest pct must be 0.0");
            assert!(digest.starts_with("⏳ *AWS Cost — tickvault*"), "{digest}");
            assert!(digest.contains(PRIOR_MONTH_LAG_NOTE), "{digest}");
            assert!(
                !digest.contains("🔴"),
                "lagged prior-month spend must NEVER emit bogus 🔴 alert: {digest}"
            );
            assert!(
                !digest.contains("100%"),
                "lagged prior-month spend must NEVER emit bogus 100%: {digest}"
            );
            assert!(
                digest.contains("_Forecast EOM_: pending"),
                "lagged prior-month spend must suppress bogus EOM forecast: {digest}"
            );
            assert_eq!(
                portal_mtd, "",
                "portal MTD cost must suppress lagged prior-month spend"
            );
        } else {
            current_count += 1;
            assert!(!digest.contains(PRIOR_MONTH_LAG_NOTE), "{digest}");
            let line = effective_budget_kill_usd(BUDGET_USD, now.year(), now.month());
            assert!(
                portal_mtd.starts_with(&format!("{actual_usd:.2} of ${line:.0} (")),
                "{portal_mtd}"
            );
            let expected_unknown_suffix = if now_d <= 3 {
                "(may be last month's, date unknown)"
            } else {
                "(date unknown)"
            };
            assert_eq!(
                portal_mtd.ends_with(expected_unknown_suffix),
                figure_date_ist(stamp, now).is_none(),
                "an undated figure must say so: {portal_mtd}"
            );
        }
    }

    assert!(lagged_count >= 1_900);
    assert!(current_count >= 2_900);
}

fn run_log_cmd_in_sandbox(cmd_template: &str, log_dir: &Path, bin_dir: &Path) -> String {
    let rewritten = cmd_template.replace(
        "/opt/tickvault/data/logs/machine",
        &log_dir.to_string_lossy(),
    );
    let path_env = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let out = Command::new("bash")
        .arg("-c")
        .arg(format!("set +e; {rewritten}"))
        .env("PATH", path_env)
        .output()
        .expect("bash must run log command template");
    assert!(
        out.status.success(),
        "command failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn write_with_mtime(path: &Path, content: &str, epoch_secs: u64) {
    let mut f = std::fs::File::create(path).unwrap();
    std::io::Write::write_all(&mut f, content.as_bytes()).unwrap();
    f.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(epoch_secs))
        .unwrap();
}

#[test]
fn test_operator_control_log_commands_tail_machine_files_and_fallback() {
    let view_err_cmd = VIEW_COMMANDS
        .iter()
        .find(|c| c.contains("errors.jsonl"))
        .expect("VIEW_COMMANDS must tail machine/errors.jsonl");
    let logs_err_cmd = LOGS_COMMANDS
        .iter()
        .find(|c| c.contains("errors.jsonl"))
        .expect("LOGS_COMMANDS must tail machine/errors.jsonl");
    let logs_app_cmd = LOGS_COMMANDS
        .iter()
        .find(|c| c.contains("machine/app"))
        .expect("LOGS_COMMANDS must tail machine/app.2*");

    let base = std::env::temp_dir().join(format!("tv-wave33-logcmds-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let log_dir = base.join("machine");
    let bin_dir = base.join("bin");
    std::fs::create_dir_all(&log_dir).unwrap();
    std::fs::create_dir_all(&bin_dir).unwrap();

    // Stub journalctl so crash/OOM fallback is deterministically observable.
    let jctl = bin_dir.join("journalctl");
    std::fs::write(&jctl, "#!/usr/bin/env bash\necho \"JCTL_FALLBACK:$*\"\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&jctl, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    // 1) Empty directory -> journalctl fallback fires for crash/OOM visibility.
    let out_empty_view = run_log_cmd_in_sandbox(view_err_cmd, &log_dir, &bin_dir);
    assert!(
        out_empty_view.contains("JCTL_FALLBACK:"),
        "{out_empty_view}"
    );
    let out_empty_logs = run_log_cmd_in_sandbox(logs_err_cmd, &log_dir, &bin_dir);
    assert!(
        out_empty_logs.contains("JCTL_FALLBACK:"),
        "{out_empty_logs}"
    );
    let out_empty_app = run_log_cmd_in_sandbox(logs_app_cmd, &log_dir, &bin_dir);
    assert!(out_empty_app.contains("JCTL_FALLBACK:"), "{out_empty_app}");

    // 2) Bare errors.jsonl only -> tails bare errors.jsonl AND still appends journalctl -p err
    //    so a stale errors.jsonl never masks a fresh systemd crash/OOM.
    write_with_mtime(
        &log_dir.join("errors.jsonl"),
        "{\"code\":\"BARE-1\",\"msg\":\"bare error\"}\n",
        1_700_000_100,
    );
    let out_bare = run_log_cmd_in_sandbox(view_err_cmd, &log_dir, &bin_dir);
    assert!(out_bare.contains("BARE-1"), "{out_bare}");
    assert!(out_bare.contains("JCTL_FALLBACK:"), "{out_bare}");

    // 3) Rotated errors.jsonl.2* (older + newer) plus empty newest rotated file:
    //    must skip the 0-byte file, tail the newest non-empty rotated file,
    //    AND still append journalctl -p err so OOM/crash is never masked!
    write_with_mtime(
        &log_dir.join("errors.jsonl.2026-12-20-04"),
        "{\"code\":\"OLD-04\"}\n",
        1_700_000_200,
    );
    let lines_05: String = (0..12)
        .map(|i| format!("{{\"code\":\"NEW-05-{i:02}\"}}\n"))
        .collect();
    write_with_mtime(
        &log_dir.join("errors.jsonl.2026-12-20-05"),
        &lines_05,
        1_700_000_300,
    );
    write_with_mtime(
        &log_dir.join("errors.jsonl.2026-12-20-06"),
        "",
        1_700_000_400,
    );
    let out_rot_view = run_log_cmd_in_sandbox(view_err_cmd, &log_dir, &bin_dir);
    assert!(out_rot_view.contains("NEW-05-11"), "{out_rot_view}");
    assert!(
        !out_rot_view.contains("NEW-05-00"),
        "view must tail last 5: {out_rot_view}"
    );
    assert!(!out_rot_view.contains("OLD-04"), "{out_rot_view}");
    assert!(out_rot_view.contains("JCTL_FALLBACK:"), "{out_rot_view}");

    let out_rot_logs = run_log_cmd_in_sandbox(logs_err_cmd, &log_dir, &bin_dir);
    assert!(out_rot_logs.contains("NEW-05-00"), "{out_rot_logs}");
    assert!(out_rot_logs.contains("NEW-05-11"), "{out_rot_logs}");
    assert!(out_rot_logs.contains("JCTL_FALLBACK:"), "{out_rot_logs}");

    // 4) Rotated app.2* files -> action: "logs" APP block tails newest non-empty app.2*.
    write_with_mtime(
        &log_dir.join("app.2026-12-20-04"),
        "app-old-04\n",
        1_700_000_200,
    );
    let app_05: String = (0..50).map(|i| format!("app-new-05-{i:02}\n")).collect();
    write_with_mtime(&log_dir.join("app.2026-12-20-05"), &app_05, 1_700_000_300);
    write_with_mtime(&log_dir.join("app.2026-12-20-06"), "", 1_700_000_400);
    let out_app = run_log_cmd_in_sandbox(logs_app_cmd, &log_dir, &bin_dir);
    assert!(out_app.contains("app-new-05-49"), "{out_app}");
    assert!(
        !out_app.contains("app-new-05-00"),
        "must tail last 40: {out_app}"
    );
    assert!(!out_app.contains("app-old-04"), "{out_app}");
    assert!(!out_app.contains("JCTL_FALLBACK"), "{out_app}");

    let _ = std::fs::remove_dir_all(&base);
}
