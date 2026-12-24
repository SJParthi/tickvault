//! S7-Step8 / Phase 8: tv-doctor CLI — one-command diagnostic snapshot.
//!
//! **Run by hand only.** Nothing calls it: no systemd unit, no alarm handler,
//! no workflow, and the deploy does not install it on the server (corrected
//! 2026-12-24; this header said it ran automatically on a CRITICAL alert).
//! Copy the binary over first if you want it on the box. Collects:
//!
//!   1. systemd service state (active / inactive / failed)
//!   2. Docker service states (every `tv-` container)
//!   3. Disk usage for /opt/tickvault/data/spill
//!   4. Spill, dead-letter, ring, WAL, loss and feed metrics that are not zero
//!      (from Prometheus /metrics), with a line saying how many were left out
//!   5. Last 200 lines of tickvault journal logs
//!
//! Output: a single markdown bundle to stdout.
//!
//! # Invocation
//!
//! ```bash
//! tv-doctor                         # plain text report
//! tv-doctor --format markdown       # markdown-formatted (default)
//! tv-doctor --format json           # machine-readable
//! tv-doctor --metrics-url http://127.0.0.1:9091/metrics   # override
//! ```
//!
//! Exit codes:
//!   0 — report generated
//!   1 — fatal error collecting data (shouldn't happen — all
//!        probes are fail-safe)

#![cfg_attr(not(test), deny(unsafe_code))]
// 2026-10-12 (deep audit CR-7): deny, not allow. No production unwrap/expect
// exists here; a future one now fails clippy instead of aborting (exit 134).
#![cfg_attr(not(test), deny(clippy::unwrap_used))]
#![cfg_attr(not(test), deny(clippy::expect_used))]

use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

const DEFAULT_JOURNAL_LINES: usize = 200;
const MIN_JOURNAL_LINES: usize = 1;
const MAX_JOURNAL_LINES: usize = 5_000;
/// Cap the Prometheus scrape body at 4 MiB so a rogue/broken exporter cannot
/// exhaust memory during an incident triage capture.
const MAX_METRICS_FILESIZE_BYTES: &str = "4194304";
/// The app's Prometheus exporter: `config/base.toml` `metrics_port = 9091`.
/// Until 2026-10-06 this said 9090, so the default report always read
/// "metrics-unreachable" (audit 2026-10-06). Pinned against the config by
/// `default_metrics_url_uses_the_configured_exporter_port`.
const DEFAULT_METRICS_URL: &str = "http://127.0.0.1:9091/metrics";
const DEFAULT_SPILL_DIR: &str = "/opt/tickvault/data/spill";
/// Parts of a metric name that put it in the report: spill, dead-letter, ring,
/// WAL, loss, database and feed series.
const REPORTED_METRIC_PARTS: [&str; 9] = [
    "_spill", "_dlq", "_ring", "_wal_", "_lost", "_dropped", "questdb", "_feed_", "_ws_",
];
/// Most metric lines in one report.
const MAX_REPORTED_METRICS: usize = 200;

fn clamp_journal_lines(lines: usize) -> usize {
    lines.clamp(MIN_JOURNAL_LINES, MAX_JOURNAL_LINES)
}

/// Validates that `--metrics-url` targets an explicit loopback port
/// (`http://127.0.0.1:<port>[/...]` or `http://[::1]:<port>[/...]`), rejecting
/// leading `-` (curl option injection), control/whitespace characters,
/// curl URL globbing metacharacters (`{`, `}`, `[`, `]`) in the path/query,
/// `file://`, userinfo (`@`), backslashes, and any non-loopback host.
fn is_valid_loopback_metrics_url(url: &str) -> bool {
    if url.is_empty()
        || url.starts_with('-')
        || url.contains('\\')
        || url.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return false;
    }
    let Some(rest) = url
        .strip_prefix("http://127.0.0.1:")
        .or_else(|| url.strip_prefix("http://[::1]:"))
    else {
        return false;
    };
    let (port_str, tail) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    if tail.bytes().any(|b| matches!(b, b'{' | b'}' | b'[' | b']')) {
        return false;
    }
    !port_str.is_empty()
        && port_str.bytes().all(|b| b.is_ascii_digit())
        && port_str.parse::<u16>().is_ok_and(|port| port > 0)
}

fn metrics_curl_args(url: &str) -> Result<[&str; 9], &'static str> {
    if !is_valid_loopback_metrics_url(url) {
        return Err("metrics-url-rejected");
    }
    Ok([
        "curl",
        "-s",
        "-g",
        "--max-time",
        "3",
        "--max-filesize",
        MAX_METRICS_FILESIZE_BYTES,
        "--",
        url,
    ])
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let format = parse_flag(&args, "--format").unwrap_or_else(|| "markdown".to_string());
    let metrics_url =
        parse_flag(&args, "--metrics-url").unwrap_or_else(|| DEFAULT_METRICS_URL.to_string());
    if !is_valid_loopback_metrics_url(&metrics_url) {
        eprintln!(
            "tv-doctor: invalid --metrics-url (must start with http://127.0.0.1:<port> or http://[::1]:<port>)"
        );
        std::process::exit(1);
    }
    let journal_lines: usize = clamp_journal_lines(
        parse_flag(&args, "--journal-lines")
            .and_then(|s| s.parse().ok())
            .unwrap_or(DEFAULT_JOURNAL_LINES),
    );

    let report = Report {
        generated_at: now_utc_iso(),
        systemd_state: collect_systemd_state(),
        docker_state: collect_docker_state(),
        disk_usage: collect_disk_usage(),
        journal_tail: collect_journal_tail(journal_lines),
        metrics_snapshot: collect_metrics_snapshot(&metrics_url),
    };

    match format.as_str() {
        "markdown" => print_markdown(&report),
        "json" => print_json(&report),
        _ => print_plain(&report),
    }
}

fn parse_flag(args: &[String], name: &str) -> Option<String> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == name {
            return iter.next().cloned();
        }
        if let Some(rest) = arg.strip_prefix(&format!("{name}=")) {
            return Some(rest.to_string());
        }
    }
    None
}

fn now_utc_iso() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // Minimal ISO8601 without pulling chrono — report is informational.
    format!("unix_secs={now}")
}

// ---------------------------------------------------------------------------
// Probe fns — each returns a String with the result. All probes are fail-safe:
// a missing binary / file / service returns a descriptive "not-available"
// string rather than panicking or erroring.
// ---------------------------------------------------------------------------

fn parse_systemd_state_output(stdout: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(stdout);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn collect_systemd_state() -> String {
    // `systemctl is-active` returns exit code 3 for `inactive`/`failed` while
    // printing the real state on stdout — read stdout regardless of exit code
    // and only fall back when `systemctl` cannot spawn or produced no output.
    match Command::new("systemctl")
        .args(["is-active", "tickvault"])
        .output()
    {
        Ok(output) => parse_systemd_state_output(&output.stdout)
            .unwrap_or_else(|| "systemctl-not-available".to_string()),
        Err(_) => "systemctl-not-available".to_string(),
    }
}

fn collect_docker_state() -> String {
    run_cmd(&[
        "docker",
        "ps",
        "--filter",
        "name=tv-",
        "--format",
        "{{.Names}}\t{{.Status}}",
    ])
    .unwrap_or_else(|_| "docker-not-available".to_string())
}

fn collect_disk_usage() -> String {
    run_cmd(&["df", "-h", DEFAULT_SPILL_DIR])
        .unwrap_or_else(|_| "df-not-available-or-path-missing".to_string())
}

fn collect_journal_tail(lines: usize) -> String {
    let clamped = clamp_journal_lines(lines);
    run_cmd(&[
        "journalctl",
        "-u",
        "tickvault",
        "-n",
        &clamped.to_string(),
        "--no-pager",
    ])
    .unwrap_or_else(|_| "journalctl-not-available".to_string())
}

fn collect_metrics_snapshot(url: &str) -> String {
    let Ok(argv) = metrics_curl_args(url) else {
        return "metrics-url-rejected".to_string();
    };
    // Uses curl instead of reqwest to keep the binary small and
    // avoid pulling a tokio runtime for a one-shot probe.
    match run_cmd(&argv) {
        Ok(body) => select_metrics(&body),
        Err(_) => "metrics-unreachable".to_string(),
    }
}

/// Picks the report's metric lines out of a scrape and ends with a line that
/// says what was left out. The app exports over 1,000 `tv_` samples, so the
/// report keeps the series named by [`REPORTED_METRIC_PARTS`] that are not
/// zero, never histogram buckets, and at most [`MAX_REPORTED_METRICS`].
fn select_metrics(body: &str) -> String {
    let mut kept: Vec<String> = Vec::new();
    let (mut total, mut zero, mut cut) = (0_usize, 0_usize, 0_usize);
    for line in body.lines().filter(|l| l.starts_with("tv_")) {
        total += 1;
        let name = line.split(['{', ' ']).next().unwrap_or(line);
        if name.ends_with("_bucket") || !REPORTED_METRIC_PARTS.iter().any(|p| name.contains(p)) {
            continue;
        }
        let is_zero = line
            .rsplit(' ')
            .next()
            .and_then(|v| v.parse::<f64>().ok())
            .is_some_and(|v| v == 0.0);
        if is_zero {
            zero += 1;
        } else if kept.len() >= MAX_REPORTED_METRICS {
            cut += 1;
        } else {
            kept.push(line.to_string());
        }
    }
    let shown = kept.len();
    let other = total - shown - zero - cut;
    kept.push(format!(
        "# {shown} of {total} tv_ samples shown; left out: {zero} that read 0, \
         {cut} past the {MAX_REPORTED_METRICS}-line limit, {other} of other kinds"
    ));
    kept.join("\n")
}

fn run_cmd(args: &[&str]) -> Result<String, String> {
    if args.is_empty() {
        return Err("empty command".to_string());
    }
    let output = Command::new(args[0])
        .args(&args[1..])
        .output()
        .map_err(|e| format!("spawn failed: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "exit={} stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

// ---------------------------------------------------------------------------
// Report structure + renderers
// ---------------------------------------------------------------------------

struct Report {
    generated_at: String,
    systemd_state: String,
    docker_state: String,
    disk_usage: String,
    journal_tail: String,
    metrics_snapshot: String,
}

fn print_markdown(r: &Report) {
    println!("## tv-doctor report");
    println!();
    println!("_Generated: {}_", r.generated_at);
    println!();
    println!("### 1. systemd state");
    println!("```");
    println!("{}", r.systemd_state.trim());
    println!("```");
    println!();
    println!("### 2. Docker services");
    println!("```");
    println!("{}", r.docker_state.trim());
    println!("```");
    println!();
    println!("### 3. Spill disk usage");
    println!("```");
    println!("{}", r.disk_usage.trim());
    println!("```");
    println!();
    println!("### 4. Metrics snapshot (tv_*)");
    println!("```");
    println!("{}", r.metrics_snapshot.trim());
    println!("```");
    println!();
    println!("### 5. Recent journal (last lines)");
    println!("```");
    println!("{}", r.journal_tail.trim());
    println!("```");
}

fn print_plain(r: &Report) {
    println!("tv-doctor report ({})", r.generated_at);
    println!("---");
    println!("systemd: {}", r.systemd_state.trim());
    println!("docker:  {}", r.docker_state.trim());
    println!("disk:    {}", r.disk_usage.trim());
    println!("---");
    println!("metrics:");
    println!("{}", r.metrics_snapshot.trim());
    println!("---");
    println!("journal tail:");
    println!("{}", r.journal_tail.trim());
}

fn escape_json_str(s: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c < '\x20' => {
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out
}

fn render_json(r: &Report) -> String {
    // Minimal RFC 8259 JSON encoder — avoids pulling serde derive for this binary
    // while escaping every control byte `c < '\x20'` (including ANSI ESC `\x1b`).
    format!(
        "{{\n  \"generated_at\": \"{}\",\n  \"systemd_state\": \"{}\",\n  \"docker_state\": \"{}\",\n  \"disk_usage\": \"{}\",\n  \"metrics_snapshot\": \"{}\",\n  \"journal_tail\": \"{}\"\n}}",
        escape_json_str(&r.generated_at),
        escape_json_str(&r.systemd_state),
        escape_json_str(&r.docker_state),
        escape_json_str(&r.disk_usage),
        escape_json_str(&r.metrics_snapshot),
        escape_json_str(&r.journal_tail),
    )
}

fn print_json(r: &Report) {
    println!("{}", render_json(r));
}

#[cfg(test)]
mod tests {
    use super::{
        DEFAULT_METRICS_URL, MAX_JOURNAL_LINES, MAX_METRICS_FILESIZE_BYTES, MAX_REPORTED_METRICS,
        MIN_JOURNAL_LINES, Report, clamp_journal_lines, collect_metrics_snapshot,
        is_valid_loopback_metrics_url, metrics_curl_args, parse_systemd_state_output, render_json,
        select_metrics,
    };

    /// The default must follow the exporter port the app actually binds,
    /// read from the shipped config rather than restated here.
    #[test]
    fn default_metrics_url_uses_the_configured_exporter_port() {
        let base = include_str!("../../../../config/base.toml");
        let port = base
            .lines()
            .find_map(|l| l.trim().strip_prefix("metrics_port"))
            .and_then(|rest| rest.split('=').nth(1))
            .map(|v| v.trim().to_string())
            .expect("config/base.toml must set metrics_port");
        assert!(
            DEFAULT_METRICS_URL.contains(&format!(":{port}/metrics")),
            "tv-doctor default {DEFAULT_METRICS_URL} does not use metrics_port = {port}"
        );
        assert!(is_valid_loopback_metrics_url(DEFAULT_METRICS_URL));
    }

    #[test]
    fn select_metrics_keeps_nonzero_loss_series_wherever_they_are_and_counts_the_rest() {
        // Regression 2026-12-24: the report kept the first 60 `tv_` lines, so a
        // loss counter further down was missing and nothing said so.
        let mut body = String::from("# TYPE tv_a counter\nprocess_cpu 1\n");
        for i in 0..100 {
            body.push_str(&format!("tv_calendar_day_{i} 1\n"));
        }
        body.push_str("tv_hot_path_ring_ns_bucket{le=\"1\"} 5\n");
        body.push_str("tv_seal_dlq_total 0\n");
        body.push_str("tv_ticks_lost_total{source=\"a b\"} 3\n");
        assert_eq!(
            select_metrics(&body),
            "tv_ticks_lost_total{source=\"a b\"} 3\n\
             # 1 of 103 tv_ samples shown; left out: 1 that read 0, \
             0 past the 200-line limit, 101 of other kinds"
        );
    }

    #[test]
    fn select_metrics_says_how_many_lines_the_limit_cut() {
        let body: String = (0..MAX_REPORTED_METRICS + 7)
            .map(|i| format!("tv_ws_frame_spill_x{i} 1\n"))
            .collect();
        let report = select_metrics(&body);
        assert_eq!(report.lines().count(), MAX_REPORTED_METRICS + 1);
        assert!(
            report.ends_with(
                "# 200 of 207 tv_ samples shown; left out: 0 that read 0, \
                 7 past the 200-line limit, 0 of other kinds"
            ),
            "{report}"
        );
    }

    #[test]
    fn metrics_url_validation_accepts_loopback_and_rejects_option_injection_and_non_loopback() {
        assert!(is_valid_loopback_metrics_url(
            "http://127.0.0.1:9091/metrics"
        ));
        assert!(is_valid_loopback_metrics_url("http://[::1]:9091/metrics"));
        assert!(is_valid_loopback_metrics_url("http://127.0.0.1:8080"));
        assert!(is_valid_loopback_metrics_url("http://[::1]:65535/metrics"));

        for bad in [
            "",
            "--config=/etc/passwd",
            "-o/tmp/pwn",
            "file:///etc/passwd",
            "http://169.254.169.254:80/latest/meta-data/",
            "https://127.0.0.1:9091/metrics",
            "http://localhost:9091/metrics",
            "http://127.0.0.1:9091@evil.example/metrics",
            "http://127.0.0.1:9091/metrics\n-o /tmp/x",
            "http://127.0.0.1:9091/metrics\r\n",
            "http://127.0.0.1:9091/metrics --output /tmp/x",
            "http://127.0.0.1:0/metrics",
            "http://127.0.0.1:70000/metrics",
            "http://127.0.0.1:/metrics",
            "http://127.0.0.1:9091\\@evil/metrics",
        ] {
            assert!(
                !is_valid_loopback_metrics_url(bad),
                "URL must be rejected: {bad:?}"
            );
            assert_eq!(collect_metrics_snapshot(bad), "metrics-url-rejected");
        }
    }

    #[test]
    fn metrics_curl_args_includes_max_filesize_and_option_terminator() {
        let argv = metrics_curl_args("http://127.0.0.1:9091/metrics").expect("valid URL");
        assert_eq!(
            argv,
            [
                "curl",
                "-s",
                "-g",
                "--max-time",
                "3",
                "--max-filesize",
                MAX_METRICS_FILESIZE_BYTES,
                "--",
                "http://127.0.0.1:9091/metrics",
            ]
        );
        assert!(metrics_curl_args("--config=/etc/passwd").is_err());
    }

    #[test]
    fn metrics_url_rejects_curl_globbing_and_curl_args_passes_globoff() {
        for glob_url in [
            "http://127.0.0.1:9091/metrics?[1-100000]",
            "http://[::1]:9091/metrics?[1-100000]",
            "http://127.0.0.1:9091/{metrics,health}",
            "http://127.0.0.1:9091/metrics?a={1,2}",
            "http://127.0.0.1:9091/metrics?x=[",
            "http://127.0.0.1:9091/metrics?x=]",
            "http://127.0.0.1:9091/metrics?x={",
            "http://127.0.0.1:9091/metrics?x=}",
        ] {
            assert!(
                !is_valid_loopback_metrics_url(glob_url),
                "curl globbing URL must be rejected: {glob_url:?}"
            );
            assert!(
                metrics_curl_args(glob_url).is_err(),
                "metrics_curl_args must reject globbing URL: {glob_url:?}"
            );
            assert_eq!(collect_metrics_snapshot(glob_url), "metrics-url-rejected");
        }

        // Valid IPv4 and IPv6 loopback URLs must still be accepted, and `-g`
        // (`--globoff`) must be present in the curl invocation.
        for ok_url in ["http://127.0.0.1:9091/metrics", "http://[::1]:9091/metrics"] {
            assert!(
                is_valid_loopback_metrics_url(ok_url),
                "valid loopback URL must be accepted: {ok_url:?}"
            );
            let argv = metrics_curl_args(ok_url).expect("valid loopback URL");
            assert!(
                argv.contains(&"-g"),
                "metrics_curl_args must pass -g (--globoff) to disable curl URL globbing: {argv:?}"
            );
        }
    }

    #[test]
    fn clamp_journal_lines_bounds_to_one_through_five_thousand() {
        assert_eq!(clamp_journal_lines(0), MIN_JOURNAL_LINES);
        assert_eq!(clamp_journal_lines(1), 1);
        assert_eq!(clamp_journal_lines(200), 200);
        assert_eq!(clamp_journal_lines(5_000), MAX_JOURNAL_LINES);
        assert_eq!(clamp_journal_lines(5_001), MAX_JOURNAL_LINES);
        assert_eq!(clamp_journal_lines(usize::MAX), MAX_JOURNAL_LINES);
    }

    #[test]
    fn parse_systemd_state_output_preserves_inactive_failed_and_active_states() {
        assert_eq!(
            parse_systemd_state_output(b"active\n"),
            Some("active".to_string())
        );
        assert_eq!(
            parse_systemd_state_output(b"inactive\n"),
            Some("inactive".to_string())
        );
        assert_eq!(
            parse_systemd_state_output(b"  failed \r\n"),
            Some("failed".to_string())
        );
        assert_eq!(parse_systemd_state_output(b""), None);
        assert_eq!(parse_systemd_state_output(b"   \n\t "), None);
    }

    #[test]
    fn render_json_escapes_ansi_esc_and_all_control_bytes_into_valid_json() {
        let report = Report {
            generated_at: "unix_secs=1700000000".to_string(),
            systemd_state: "failed".to_string(),
            docker_state: "tv-questdb\tUp 2 hours".to_string(),
            disk_usage: "/dev/nvme0n1 10% \"ok\" \\path".to_string(),
            metrics_snapshot: "tv_x 1\n\x00\x08\x0c".to_string(),
            journal_tail: "\x1b[31mERROR\x1b[0m: fatal\r\nline2".to_string(),
        };
        let rendered = render_json(&report);
        assert!(
            rendered.contains("\\u001b[31mERROR\\u001b[0m"),
            "ANSI ESC must be escaped as \\u001b: {rendered}"
        );
        assert!(rendered.contains("\\u0000"));
        assert!(rendered.contains("\\u0008"));
        assert!(rendered.contains("\\u000c"));
        let parsed: serde_json::Value =
            serde_json::from_str(&rendered).expect("rendered tv-doctor report must be valid JSON");
        assert_eq!(parsed["generated_at"], "unix_secs=1700000000");
        assert_eq!(parsed["systemd_state"], "failed");
        assert_eq!(parsed["docker_state"], "tv-questdb\tUp 2 hours");
        assert_eq!(parsed["disk_usage"], "/dev/nvme0n1 10% \"ok\" \\path");
        assert_eq!(parsed["metrics_snapshot"], "tv_x 1\n\x00\x08\x0c");
        assert_eq!(
            parsed["journal_tail"],
            "\x1b[31mERROR\x1b[0m: fatal\r\nline2"
        );
    }
}
