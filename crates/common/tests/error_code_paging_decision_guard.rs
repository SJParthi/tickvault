//! ERROR-CODE PAGING DECISION GUARD (2026-10-12, deep audit OBS-7).
//!
//! 137 error codes exist and about a third are referenced by any terraform
//! alarm, metric filter or alarm description. The rest are log-only on
//! purpose (the Dhan noise lock keeps the page set small), but nothing made
//! that a DECISION: a new code landed log-only silently, visible only by
//! searching the cloud log within its retention.
//!
//! `every_error_code_is_filtered_or_decided` makes it one. Every
//! `ErrorCode::all()` variant's code string must be in exactly one place:
//! a CloudWatch filter `pattern` in `deploy/aws/terraform/*.tf`, or
//! `NAMED_NOT_FILTERED` below (terraform names the code somewhere, but no
//! filter reads it; each row says what pages instead, or why nothing does), or
//! `LOG_ONLY_CODES`. A new code in none fails the build, so its author
//! decides. A listed code that gets a filter, or is deleted, is stale and must
//! leave the list.
//!
//! Until 2026-12-24 a code named only in a comment or in another alarm's
//! description counted as decided; 30 codes had passed that way.
//!
//! This adds NO page and NO alarm; a digest page for unalarmed codes still
//! needs a dated noise-lock row first (dhan-rest-only-noise-lock §3). The
//! non-paging way to see these codes today is the logs MCP tool
//! `list_novel_signatures`.
//!
//! HONEST LIMITS: a filter counts when its pattern names the code; whether a
//! real line trips it is `crates/aws-lambdas/tests/alarm_end_to_end.rs`. A
//! `NAMED_NOT_FILTERED` row proves its alarm or phone message exists, not that
//! every line with that code reaches it. The seeded list below was recorded at guard
//! creation as the codes then unreferenced, not individually reviewed: each
//! is "log-only by the noise lock" until someone gives it a page.

use std::path::{Path, PathBuf};

use tickvault_common::error_code::ErrorCode;

/// Codes deliberately log-only. Sorted, unique.
/// SHRINK FREELY; ADD only with a reason in the PR that adds the code.
/// Seeded 2026-10-12 from the then-unreferenced set (89 codes).
const LOG_ONLY_CODES: &[&str] = &[
    "AGGREGATOR-HB-01",
    "AGGREGATOR-LAG-01",
    "AGGREGATOR-LATE-01",
    "API-SERVER-01",
    "AUDIT-02",
    "AUDIT-03",
    "AUDIT-04",
    "AUDIT-05",
    "AUTH-GAP-02",
    "BAR-MISMATCH-01",
    "BAR-MISMATCH-02",
    "BAR-MISMATCH-03",
    // 2026-12-08 (Wave-19B): DhanHQ v2.6 CAS capture anomaly (804 safety latch,
    // fail-closed subscribe refusal, Tier-3 DLQ I/O, or conservation mismatch).
    // Log-only: 0 new CloudWatch metric filters / 0 new pages (noise lock §3).
    "CAS-CAPTURE-01",
    "DATA-800",
    "DATA-804",
    "DATA-806",
    "DATA-807",
    "DATA-808",
    "DATA-809",
    "DATA-810",
    "DATA-811",
    "DATA-812",
    "DATA-813",
    "DATA-814",
    "DH-902",
    "DH-903",
    "DH-907",
    "DH-908",
    "DH-909",
    "DH-910",
    "DHAN-LIVE-XVERIFY-01",
    // 2026-11-21 (scope lock 2026-11-20): the Dhan trade-time correction's own
    // lines. Never paged: noise lock §2.24 REJECT "paging the correction's own
    // coded warnings"; DHAN-FEED-TIME-01 is the page.
    "DHAN-LTT-01",
    "DHAN-LTT-02",
    // DISK-WATCHER-01: its alarm left 2026-11-11 (operator Quote 53 alarm review).
    "DISK-WATCHER-01",
    "DRAIN-HOLD-01",
    "EXIT-ORDER-01",
    "EXIT-VERIFY-01",
    // 2026-10-28: the daily expiry check; log only (Dhan noise lock §3).
    "EXPIRY-SCOPE-01",
    "FEED-GAP-01",
    "FEED-REJECT-01",
    "FEED-SUPERVISOR-01",
    "FOLD-01",
    "FUTIDX-01",
    "FUTIDX-02",
    "GAP-NET-01",
    "HOT-PATH-01",
    "HOT-PATH-03",
    // 2026-10-30 (plan ITEM 52f): the telemetry thread did not start. One
    // boot line; publisher-based stall detection is unavailable. Log only,
    // like HOT-PATH-03.
    "HOT-PATH-04",
    "HTTP-CLIENT-01",
    "I-P0-03",
    "I-P1-05",
    "I-P1-06",
    "I-P1-08",
    "I-P1-11",
    "I-P2-02",
    "INDEX-OHLC-02",
    "LAMBDA-AWS-01",
    "LAMBDA-AWS-02",
    "LAMBDA-CONFIG-01",
    "LAMBDA-MINT-01",
    "LAMBDA-NOTIFY-01",
    "LAMBDA-PORTAL-01",
    "LAMBDA-PROV-01",
    "LAMBDA-START-01",
    "LAMBDA-START-02",
    // 2026-11-12 (plan item LF-7): the daily live paper fill calibration
    // report. A report step failed (files kept, retried) or a paper fill sits
    // outside the re-priced worst case. Log only: noise lock §2.22 and its
    // 2026-11-12 note allow no new page without a dated row.
    "LIVE-FILL-01",
    "LIVE-FILL-02",
    // 2026-11-12 (plan item LF-6a): the once-per-session handshake timing
    // check failed an attempt or a write. A measurement, log only; the failed
    // attempt is itself a row in `network_rtt_session`.
    "NET-RTT-01",
    "OMS-GAP-01",
    "OMS-GAP-02",
    "OMS-GAP-04",
    "OMS-GAP-05",
    "ORDER-EVT-01",
    "ORDER-READY-01",
    "PIPELINE-LAG-01",
    "PREVCLOSE-01",
    "PREVCLOSE-02",
    "PREVCLOSE-03",
    "PREVCLOSE-04",
    "PREVOI-01",
    "PROC-03",
    "RAMSTORE-01",
    "RESOURCE-01",
    "RESOURCE-03",
    "RISK-GAP-02",
    "SELFTEST-01",
    "SELFTEST-02",
    "SPOT1M-02",
    "STORAGE-GAP-02",
    "TELEGRAM-02",
    "TELEGRAM-03",
    "TF-VERIFY-01",
    "TF-VERIFY-02",
    // TICK-FLUSH-01: its alarm left 2026-11-11 (operator Quote 53 alarm review).
    "TICK-FLUSH-01",
    "TICK-GAP-01",
    "WS-GAP-01",
    "WS-GAP-04",
    "WS-GAP-10",
    "WS-SPILL-03",
    "WS-SPILL-04",
];

/// What reaches the owner for a code no filter reads.
enum Pages {
    /// The alarm `tv-<env>-<slug>`, which reads a counter, not the code.
    Alarm(&'static str),
    /// A `NotificationEvent` the app sends to the phone itself.
    Message(&'static str),
    /// Nothing: the line is in the log only.
    No,
}

/// Codes terraform names in a comment or a description but no filter reads.
/// Sorted, unique. Reviewed one by one 2026-12-24.
const NAMED_NOT_FILTERED: &[(&str, Pages, &str)] = &[
    (
        "AGGREGATOR-SEAL-01",
        Pages::No,
        "failed candle spill and dead-letter syncs are counted on local /metrics; durability-sync-failing alarm retired under Quote 73 (10-alarm Free Tier)",
    ),
    (
        "AUDIT-06",
        Pages::No,
        "discarded and unwritten order audit rows are counted on local /metrics; order-audit-chain-loss alarm retired under Quote 73 (10-alarm Free Tier)",
    ),
    (
        "AUDIT-WS-01",
        Pages::No,
        "failed socket and feed-gap audit writes are counted on local /metrics; audit-rows-lost alarm retired under Quote 73 (10-alarm Free Tier)",
    ),
    (
        "AUTH-GAP-01",
        Pages::Message("TokenRenewalFailed"),
        "the token manager sends it when renewal gives up; publish failures are log only",
    ),
    (
        "AUTH-GAP-03",
        Pages::No,
        "a renewal on wake is the fix; token-remaining-low alarm retired under Quote 73 (10-alarm Free Tier) while AUTH-GAP-05 stays paged via errcode-data-loss",
    ),
    (
        "BOOT-01",
        Pages::Alarm("questdb-disconnected"),
        "a slow database start; the kept Slot #4 alarm fires if it stays unreachable",
    ),
    (
        "BOUNDARY-01",
        Pages::No,
        "its emitter was deleted 2026-07-17; the name is kept for old rows",
    ),
    (
        "DATA-805",
        Pages::No,
        "order side only: orders refused during the 805 pause are counted on local /metrics; order-path-dropped alarm retired under Quote 73 (10-alarm Free Tier)",
    ),
    (
        "DH-904",
        Pages::No,
        "orders given up after the DH-904 retries are counted on local /metrics; order-path-dropped alarm retired under Quote 73 (10-alarm Free Tier)",
    ),
    (
        "DH-905",
        Pages::No,
        "one refused order; on paper no order reaches the broker",
    ),
    (
        "DH-906",
        Pages::No,
        "one refused order; on paper no order reaches the broker",
    ),
    (
        "FEED-STALL-01",
        Pages::No,
        "its emitter was deleted with the Groww feed; the name is kept for old rows",
    ),
    (
        "GAP-SEC-01",
        Pages::No,
        "refused logins are counted on local /metrics; api-auth-failed alarm retired under Quote 73 (10-alarm Free Tier)",
    ),
    (
        "OMS-GAP-03",
        Pages::Message("CircuitBreakerOpened"),
        "the order runtime sends it when the breaker opens",
    ),
    (
        "ORDER-EVT-02",
        Pages::No,
        "hollow order updates are counted on local /metrics; order-path-dropped alarm retired under Quote 73 (10-alarm Free Tier)",
    ),
    (
        "ORDER-PNL-01",
        Pages::No,
        "order-leg rows not written or dropped are counted on local /metrics; audit-rows-lost alarm retired under Quote 73 (10-alarm Free Tier)",
    ),
    (
        "ORPHAN-POSITION-01",
        Pages::Message("OrphanPositionDetected"),
        "the 15:40 position watchdog sends it",
    ),
    (
        "RESILIENCE-01",
        Pages::Message("DualInstanceDetected"),
        "sent at boot when another copy holds the lock",
    ),
    (
        "RESILIENCE-03",
        Pages::Message("AuthenticationFailed"),
        "a refused mint ends as the failed-login message",
    ),
    (
        "RESOURCE-02",
        Pages::No,
        "an early memory warning; its alarm left 2026-11-11 (operator Quote 53), \
         and the kill itself pages through PROC-01",
    ),
    (
        "RISK-GAP-01",
        Pages::Message("RiskHalt"),
        "a risk halt is sent; a single refused order is log only",
    ),
    (
        "SCOREBOARD-01",
        Pages::No,
        "a summary table; its alarm left 2026-11-11 (operator Quote 53), and rows are tracked on local /metrics under Quote 73",
    ),
    (
        "STORAGE-GAP-01",
        Pages::No,
        "refused market-data rows are counted on local /metrics; market-data-refused alarm retired under Quote 73 (10-alarm Free Tier)",
    ),
    (
        "STORAGE-GAP-03",
        Pages::No,
        "refused, quarantined and unreplayed audit rows are counted on local /metrics; audit-rows-lost alarm retired under Quote 73 (10-alarm Free Tier)",
    ),
    (
        "STORAGE-GAP-04",
        Pages::No,
        "failed uploads are counted on local /metrics; cold-backup-failing alarm retired under Quote 73 (10-alarm Free Tier)",
    ),
    (
        "TELEGRAM-01",
        Pages::No,
        "dropped Telegram messages are counted on local /metrics; telegram-drops alarm retired under Quote 73 (10-alarm Free Tier)",
    ),
    (
        "TICK-CONSERVE-01",
        Pages::No,
        "the daily count check; the losses it can show are counted on local /metrics",
    ),
    (
        "TICK-SPILL-01",
        Pages::No,
        "each quarantined spill file is counted on local /metrics; tick-spill-quarantined alarm retired under Quote 73 (10-alarm Free Tier)",
    ),
    (
        "WAL-SUSPEND-01",
        Pages::Alarm("questdb-wal-suspended"),
        "the kept Slot #5 alarm reads the number of stuck tables",
    ),
    (
        "WS-GAP-02",
        Pages::No,
        "failed or short subscribes are counted on local /metrics; subscription-coverage-lost alarm retired under Quote 73 (10-alarm Free Tier)",
    ),
];

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("error_code_paging_decision_guard: cannot canonicalize repo root")
}

fn is_code_byte(b: u8) -> bool {
    b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'-'
}

/// True when `code` appears in `text` as a whole code (not inside a longer one).
fn text_references_code(text: &str, code: &str) -> bool {
    let bytes = text.as_bytes();
    let mut from = 0;
    while let Some(rel) = text[from..].find(code) {
        let start = from + rel;
        let end = start + code.len();
        let left_ok = start == 0 || !is_code_byte(bytes[start - 1]);
        let right_ok = end >= bytes.len() || !is_code_byte(bytes[end]);
        if left_ok && right_ok {
            return true;
        }
        from = end;
    }
    false
}

/// `line` without its comment. A `#` or `//` inside a quoted string is text.
fn without_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let (mut quoted, mut escaped) = (false, false);
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            _ if escaped => escaped = false,
            b'\\' if quoted => escaped = true,
            b'"' => quoted = !quoted,
            b'#' if !quoted => return &line[..i],
            b'/' if !quoted && bytes.get(i + 1) == Some(&b'/') => return &line[..i],
            _ => {}
        }
    }
    line
}

/// Every terraform file, comments removed.
fn terraform_code() -> String {
    let dir = repo_root().join("deploy/aws/terraform");
    let mut out = String::new();
    let mut n = 0;
    for entry in std::fs::read_dir(&dir).expect("terraform dir").flatten() {
        let p = entry.path();
        if p.extension().is_some_and(|e| e == "tf") {
            for line in std::fs::read_to_string(&p).expect("tf readable").lines() {
                out.push_str(without_comment(line));
                out.push('\n');
            }
            n += 1;
        }
    }
    assert!(n > 20, "only {n} terraform files read");
    out
}

/// The `pattern = "..."` lines: the only text that makes a log line page.
fn filter_patterns(code: &str) -> String {
    code.lines()
        .map(str::trim)
        .filter(|l| {
            l.strip_prefix("pattern")
                .is_some_and(|rest| rest.trim_start().starts_with('='))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn every_error_code_is_filtered_or_decided() {
    let mut sorted = LOG_ONLY_CODES.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(
        sorted, LOG_ONLY_CODES,
        "LOG_ONLY_CODES must be sorted and unique"
    );
    let named: Vec<&str> = NAMED_NOT_FILTERED.iter().map(|(c, ..)| *c).collect();
    let mut sorted = named.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(
        sorted, named,
        "NAMED_NOT_FILTERED must be sorted and unique"
    );

    let patterns = filter_patterns(&terraform_code());
    let all: Vec<&str> = ErrorCode::all().iter().map(|c| c.code_str()).collect();
    assert!(all.len() > 100, "only {} error codes", all.len());
    let filtered: Vec<&str> = all
        .iter()
        .copied()
        .filter(|c| text_references_code(&patterns, c))
        .collect();
    // Anti-vacuity: the filtered set is real.
    assert!(
        filtered.len() >= 18,
        "only {} codes have a filter; the matcher is broken or a page was removed",
        filtered.len()
    );

    for code in &all {
        let places = usize::from(filtered.contains(code))
            + usize::from(LOG_ONLY_CODES.contains(code))
            + usize::from(named.contains(code));
        assert_eq!(
            places, 1,
            "error code {code} must be in exactly one place: a filter pattern, \
             NAMED_NOT_FILTERED or LOG_ONLY_CODES (found in {places}). A new code \
             goes to LOG_ONLY_CODES (the noise-lock default), or gets a filter after \
             a dated noise-lock row; a listed code that got a filter leaves its list."
        );
    }
    let stale: Vec<&&str> = LOG_ONLY_CODES
        .iter()
        .chain(&named)
        .filter(|c| !all.contains(c))
        .collect();
    assert!(
        stale.is_empty(),
        "listed code(s) that no longer exist: {stale:?}"
    );
}

/// A `NAMED_NOT_FILTERED` row must point at a page that is really there.
#[test]
fn every_named_code_points_at_a_page_that_exists() {
    let tf = terraform_code();
    let mut sources = String::new();
    for file in [
        "crates/app/src/dhan_rest_stack.rs",
        "crates/app/src/order_observability.rs",
        "crates/app/src/orphan_position_watchdog_boot.rs",
        "crates/core/src/auth/token_manager.rs",
    ] {
        sources.push_str(&std::fs::read_to_string(repo_root().join(file)).expect("source"));
    }
    for (code, pages, why) in NAMED_NOT_FILTERED {
        assert!(why.len() > 20, "{code}: say why");
        match pages {
            Pages::Alarm(slug) => assert!(
                tf.contains(&format!("\"tv-${{var.environment}}-{slug}\"")),
                "{code}: no alarm tv-<env>-{slug}"
            ),
            Pages::Message(event) => assert!(
                sources.contains(&format!("NotificationEvent::{event}")),
                "{code}: nothing sends NotificationEvent::{event}"
            ),
            Pages::No => {}
        }
    }
}

/// Only a pattern decides: not a comment, not a description, not a name that
/// merely starts with `pattern`.
#[test]
fn only_a_filter_pattern_counts() {
    let tf = concat!(
        "# WS-GAP-01 is named in a comment\n",
        "alarm_description = \"see WS-GAP-02 # not a comment\"\n",
        "pattern_note = \"WS-GAP-03\"\n",
        "pattern = \"{ $.code = \\\"WS-GAP-04\\\" }\" # and WS-GAP-05\n",
    );
    let code: String = tf
        .lines()
        .map(|l| format!("{}\n", without_comment(l)))
        .collect();
    assert!(code.contains("WS-GAP-02 # not a comment"));
    let patterns = filter_patterns(&code);
    for (code, want) in [
        ("WS-GAP-01", false),
        ("WS-GAP-02", false),
        ("WS-GAP-03", false),
        ("WS-GAP-04", true),
        ("WS-GAP-05", false),
    ] {
        assert_eq!(text_references_code(&patterns, code), want, "{code}");
    }
}

#[test]
fn code_reference_matcher_bites() {
    let tf = "pattern = \"{ $.code = \\\"HOT-PATH-02\\\" }\" # see WS-GAP-03 and AUDIT-06X";
    assert!(text_references_code(tf, "HOT-PATH-02"));
    assert!(text_references_code(tf, "WS-GAP-03"));
    assert!(
        !text_references_code(tf, "AUDIT-06"),
        "a longer code must not match"
    );
    assert!(
        !text_references_code(tf, "PATH-02"),
        "a suffix must not match"
    );
    assert!(
        !text_references_code(tf, "WS-GAP-0"),
        "a prefix must not match"
    );
}
