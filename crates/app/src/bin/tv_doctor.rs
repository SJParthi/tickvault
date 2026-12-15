//! S7-Step8 / Phase 8: tv-doctor CLI — auto-triage bundle for CRITICAL alerts.
//!
//! Called automatically by systemd / CloudWatch alarm handlers when a
//! CRITICAL alert fires. Collects:
//!
//!   1. Last 200 lines of tickvault journal logs
//!   2. Ring buffer + spill + DLQ state (from Prometheus /metrics)
//!   3. systemd service state (active / inactive / failed)
//!   4. Disk usage for /opt/tickvault/data/spill
//!   5. Docker service states (tv-questdb, tv-valkey)
//!   6. Recent errors grouped by component
//!
//! Output: a single markdown bundle to stdout that the caller
//! (systemd `ExecStopPost=` or CloudWatch alarm handler) sends to
//! Telegram / SNS / operator mailbox.
//!
//! This is the "automated auto-triage" step Parthiban asked for — so
//! instead of just seeing 'QuestDB disconnected > 30s' on Telegram,
//! the operator sees the alert + a diagnostic snapshot together.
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
/// The app's Prometheus exporter: `config/base.toml` `metrics_port = 9091`.
/// Until 2026-10-06 this said 9090, so the default report always read
/// "metrics-unreachable" (audit 2026-10-06). Pinned against the config by
/// `default_metrics_url_uses_the_configured_exporter_port`.
const DEFAULT_METRICS_URL: &str = "http://127.0.0.1:9091/metrics";
const DEFAULT_SPILL_DIR: &str = "/opt/tickvault/data/spill";

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let format = parse_flag(&args, "--format").unwrap_or_else(|| "markdown".to_string());
    let metrics_url =
        parse_flag(&args, "--metrics-url").unwrap_or_else(|| DEFAULT_METRICS_URL.to_string());
    let journal_lines: usize = parse_flag(&args, "--journal-lines")
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_JOURNAL_LINES);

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
    run_cmd(&[
        "journalctl",
        "-u",
        "tickvault",
        "-n",
        &lines.to_string(),
        "--no-pager",
    ])
    .unwrap_or_else(|_| "journalctl-not-available".to_string())
}

fn collect_metrics_snapshot(url: &str) -> String {
    // Uses curl instead of reqwest to keep the binary small and
    // avoid pulling a tokio runtime for a one-shot probe.
    match run_cmd(&["curl", "-s", "--max-time", "3", url]) {
        Ok(body) => {
            // Filter to just the DLT metrics — ignore process_* / go_*
            body.lines()
                .filter(|l| l.starts_with("tv_"))
                .take(60)
                .collect::<Vec<_>>()
                .join("\n")
        }
        Err(_) => "metrics-unreachable".to_string(),
    }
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
    use super::{DEFAULT_METRICS_URL, Report, parse_systemd_state_output, render_json};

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
