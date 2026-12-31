//! Wave 54 (`Quote 73 PR 2`, 2026-12-30) sub-₹2,500/month infrastructure guard.
//!
//! Pins the four Quote 73 PR 2 invariant groups across Terraform, CloudWatch
//! Agent EMF, GitHub workflows, operator scripts, Docker Compose, Rust
//! constants, and Lambda budget ceilings — while ensuring all sacred safety
//! locks remain untouched:
//!
//! 1. **10-alarm AWS Free Tier + 3 EMF gauges**: exact 9 `resource
//!    "aws_cloudwatch_metric_alarm"` blocks across `deploy/aws/terraform/*.tf`
//!    (8 singletons + 1 `for_each` over 2 `error_code_alarm_groups` = exact
//!    **10** live alarms, `$0.00/mo`), all 20 `error_code_alerts` + `hot_path_02`
//!    still routed, and exact **3** EMF gauges in `cloudwatch-agent.json`.
//! 2. **`t4g.large` + `40 GB gp3` + EIP release + `QDB_MEM_LIMIT=3g`**:
//!    `variables.tf` locks `t4g.large`, `ebs_gp3_size_gb` `10..=40` (default
//!    `40`), `3000` IOPS / `125` MiB/s, `enable_eip = false`, `attach_eip =
//!    false`; `outputs.tf` returns constant strings when `!enable_eip`;
//!    `grow-ebs-volume.yml` ceiling `40`; `downsize-instance.yml` &
//!    `aws-upgrade-instance.sh` `t4g.large` / `3g`; `docker-compose.yml` `3g`.
//! 3. **`16:30 IST` weekday stop + Day-30 `DEEP_ARCHIVE` + zero EIP pin**:
//!    `main.tf` `daily_start = cron(0 3 ? * MON-FRI *)`, `daily_stop =
//!    cron(0 11 ? * MON-FRI *)`, `raw-frames/` `id = "raw-frames-deep-archive"`
//!    with `days = 30` / `noncurrent_days = 30` `DEEP_ARCHIVE`, zero
//!    `GLACIER_IR` on `raw-frames/`, zero expiration, no `prevent_destroy` or
//!    `import` on EIP; `start-watchdog-lambda.tf` `16:45` stop_check and
//!    `16:55–17:55` sweeps with zero `:50` / `12:05` collisions.
//! 4. **`$27/mo` standing cap (Jan 2027+) + Dec 2026 `"80"` + sacred locks**:
//!    `STANDING_BUDGET_KILL_USD == 27.0` (`27.0 * 92.19 <= ₹2,500`),
//!    `DECEMBER_2026_KILL_USD == 80.0`, `budget.tf` still `"80"` through Dec
//!    31, 2026, `SCHEDULED_DAILY_STOP_SESSION_SECS_IST == 88_500`,
//!    `SCHEDULED_DAILY_STOP_NSE_SECS_IST == 59_400`, multi-AZ unpinned,
//!    `lifecycle.ignore_changes` & `disable_api_termination = true` on
//!    `aws_instance.tv_app`, `08:40–15:52 IST` deploy guard, and
//!    `dry_run = true` / `[live_fill] enabled = false` / `depth_sockets_enabled = false`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use tickvault_common::constants::{
    MAX_DAILY_UNIVERSE_SIZE, SCHEDULED_DAILY_STOP_NSE_SECS_IST,
    SCHEDULED_DAILY_STOP_SESSION_SECS_IST,
};

const EXPECTED_INR_PER_USD: f64 = 92.19;
const QUOTE73_MONTHLY_INR_CEILING: f64 = 2_500.0;
const AWS_FREE_TIER_MAX_ALARMS: usize = 10;
const AWS_FREE_TIER_MAX_CUSTOM_METRICS: usize = 10;

const EXPECTED_SINGLETON_ALARM_RESOURCES: &[(&str, &str, &str)] = &[
    (
        "alarms.tf",
        "instance_status_check",
        "tv-${var.environment}-instance-status-failed",
    ),
    (
        "alarms.tf",
        "system_status_check",
        "tv-${var.environment}-system-status-failed",
    ),
    (
        "app-alarms.tf",
        "disk_used_high",
        "tv-${var.environment}-disk-used-high",
    ),
    (
        "app-alarms.tf",
        "questdb_disconnected",
        "tv-${var.environment}-questdb-disconnected",
    ),
    (
        "app-alarms.tf",
        "questdb_wal_suspended",
        "tv-${var.environment}-questdb-wal-suspended",
    ),
    (
        "live-lane-alarms.tf",
        "dhan_no_ticks_flowing",
        "tv-${var.environment}-dhan-no-ticks-flowing",
    ),
    (
        "budget-guards.tf",
        "tv_hard_stop_guard_not_invoked",
        "tv-${var.environment}-hard-stop-guard-not-invoked",
    ),
    (
        "start-watchdog-lambda.tf",
        "start_watchdog_not_invoked",
        "tv-${var.environment}-start-watchdog-not-invoked",
    ),
];

const EXPECTED_EMF_GAUGES: &[&str] = &[
    "tv_dhan_feed_last_tick_age_secs",
    "tv_questdb_disconnected_seconds",
    "tv_questdb_wal_suspended_tables",
];

// Synthetic fixtures live at module scope so no test body contains a column-0 `}`
// inside a raw string literal (required by `assertion_free_test_ratchet`).
const SYNTHETIC_TF_FIXTURE: &str = r#"
# resource "aws_cloudwatch_metric_alarm" "commented_decoy" {
#   alarm_name = "decoy"
# }
/*
resource "aws_cloudwatch_metric_alarm" "block_comment_decoy" {
  alarm_name = "decoy2"
}
*/
resource "aws_cloudwatch_metric_alarm" "alpha" {
  alarm_name = "tv-${var.environment}-alpha"
  threshold  = 85
}
resource "aws_cloudwatch_metric_alarm" "grouped" {
  for_each   = local.error_code_alarm_groups
  alarm_name = "tv-${var.environment}-errcode-${each.key}"
}
locals {
  error_code_alarm_groups = {
    "proc-01" = {
      metric = "m1"
    }
    "data-loss" = {
      metric = "m2"
    }
  }
}
"#;

const SYNTHETIC_TF_BREACH_FIXTURE: &str = r#"
resource "aws_cloudwatch_metric_alarm" "alpha" {
  alarm_name = "tv-${var.environment}-alpha"
}
resource "aws_cloudwatch_metric_alarm" "extra_eleventh" {
  alarm_name = "tv-${var.environment}-extra-eleventh"
}
resource "aws_cloudwatch_metric_alarm" "grouped" {
  for_each   = local.error_code_alarm_groups
  alarm_name = "tv-${var.environment}-errcode-${each.key}"
}
locals {
  error_code_alarm_groups = {
    "proc-01" = {
      metric = "m1"
    }
    "data-loss" = {
      metric = "m2"
    }
    "extra-group" = {
      metric = "m3"
    }
  }
}
"#;

const SYNTHETIC_AGENT_JSON: &str = r#"{
  "logs": {
    "metrics_collected": {
      "prometheus": {
        "emf_processor": {
          "metric_declaration": [
            {
              "metric_selectors": ["^(tv_alpha|tv_beta|tv_gamma)$"]
            }
          ]
        }
      }
    }
  }
}"#;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("wave54_quote73_infra_guard: canonicalize repo root")
}

fn read(rel: &str) -> String {
    let path = repo_root().join(rel);
    fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!(
            "wave54_quote73_infra_guard: cannot read {}: {e}",
            path.display()
        )
    })
}

/// Strip `#`, `//`, and `/* ... */` HCL comments outside double-quoted strings.
fn strip_hcl_comments(src: &str) -> String {
    let bytes = src.as_bytes();
    let mut out = String::with_capacity(src.len());
    let mut i = 0;
    let mut in_str = false;
    while i < bytes.len() {
        if in_str {
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                out.push(bytes[i] as char);
                out.push(bytes[i + 1] as char);
                i += 2;
                continue;
            }
            if bytes[i] == b'"' {
                in_str = false;
            }
            out.push(bytes[i] as char);
            i += 1;
            continue;
        }
        if bytes[i] == b'"' {
            in_str = true;
            out.push('"');
            i += 1;
        } else if bytes[i] == b'#'
            || (bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/')
        {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                if bytes[i] == b'\n' {
                    out.push('\n');
                }
                i += 1;
            }
            i = (i + 2).min(bytes.len());
        } else {
            out.push(bytes[i] as char);
            i += 1;
        }
    }
    out
}

/// Given an index pointing at `{` in comment-stripped HCL, return the slice
/// between the opening `{` and its matching `}` (exclusive).
fn extract_braced_body(src: &str, open_brace: usize) -> Option<&str> {
    let bytes = src.as_bytes();
    if bytes.get(open_brace) != Some(&b'{') {
        return None;
    }
    let mut depth = 0usize;
    let mut in_str = false;
    let mut i = open_brace;
    while i < bytes.len() {
        let b = bytes[i];
        if in_str {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&src[open_brace + 1..i]);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Extract a named HCL block starting at `header_prefix` (e.g.
/// `variable "instance_type"` or `resource "aws_eip" "tv_app"`).
fn extract_named_block<'a>(stripped: &'a str, header_prefix: &str) -> Option<&'a str> {
    let start = stripped.find(header_prefix)?;
    let brace_rel = stripped[start..].find('{')?;
    extract_braced_body(stripped, start + brace_rel)
}

#[derive(Debug, PartialEq, Eq)]
struct AlarmResource {
    label: String,
    alarm_name: Option<String>,
    for_each: Option<String>,
    body: String,
}

fn extract_quoted_attr(body: &str, attr: &str) -> Option<String> {
    for line in body.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix(attr) else {
            continue;
        };
        let rest = rest.trim_start();
        let Some(rhs) = rest.strip_prefix('=') else {
            continue;
        };
        let rhs = rhs.trim();
        if let Some(inner) = rhs.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
            return Some(inner.to_string());
        }
    }
    None
}

fn extract_raw_attr(body: &str, attr: &str) -> Option<String> {
    for line in body.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix(attr) else {
            continue;
        };
        let rest = rest.trim_start();
        let Some(rhs) = rest.strip_prefix('=') else {
            continue;
        };
        return Some(rhs.trim().to_string());
    }
    None
}

fn extract_alarm_resources(stripped: &str) -> Vec<AlarmResource> {
    let needle = r#"resource "aws_cloudwatch_metric_alarm" ""#;
    let mut out = Vec::new();
    let mut cursor = 0;
    while let Some(rel) = stripped[cursor..].find(needle) {
        let start = cursor + rel + needle.len();
        let Some(end_label) = stripped[start..].find('"') else {
            break;
        };
        let label = stripped[start..start + end_label].to_string();
        let after_label = start + end_label + 1;
        let Some(open_rel) = stripped[after_label..].find('{') else {
            break;
        };
        let open_pos = after_label + open_rel;
        let Some(body) = extract_braced_body(stripped, open_pos) else {
            panic!("unbalanced braces in alarm resource `{label}`");
        };
        out.push(AlarmResource {
            label,
            alarm_name: extract_quoted_attr(body, "alarm_name"),
            for_each: extract_raw_attr(body, "for_each"),
            body: body.to_string(),
        });
        cursor = open_pos + body.len() + 2;
    }
    out
}

/// Extract top-level keys of an HCL map block `<map_name> = { ... }`.
fn extract_top_level_map_keys(stripped: &str, map_name: &str) -> Vec<String> {
    let mut offset = 0usize;
    let mut open_abs = None;
    for line in stripped.split_inclusive('\n') {
        let trimmed = line.trim();
        if let Some(after_name) = trimmed.strip_prefix(map_name) {
            let after_name = after_name.trim_start();
            if let Some(after_eq) = after_name.strip_prefix('=')
                && after_eq.trim_start().starts_with('{')
                && let Some(brace_rel) = line.find('{')
            {
                open_abs = Some(offset + brace_rel);
                break;
            }
        }
        offset += line.len();
    }
    let Some(open_abs) = open_abs else {
        return Vec::new();
    };
    let Some(body) = extract_braced_body(stripped, open_abs) else {
        return Vec::new();
    };
    let mut keys = Vec::new();
    let mut depth = 0usize;
    for line in body.lines() {
        let trimmed = line.trim();
        if depth == 0
            && !trimmed.is_empty()
            && let Some((lhs, _)) = trimmed.split_once('=')
        {
            let key = lhs.trim().trim_matches('"');
            if !key.is_empty() {
                keys.push(key.to_string());
            }
        }
        let mut in_str = false;
        let bytes = trimmed.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if in_str {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'"' {
                    in_str = false;
                }
            } else {
                match bytes[i] {
                    b'"' => in_str = true,
                    b'{' => depth += 1,
                    b'}' => depth = depth.saturating_sub(1),
                    _ => {}
                }
            }
            i += 1;
        }
    }
    keys
}

/// Parse exact metric names from `cloudwatch-agent.json` EMF `metric_selectors`.
fn extract_emf_metric_names(agent_json: &str) -> BTreeSet<String> {
    let parsed: serde_json::Value =
        serde_json::from_str(agent_json).expect("valid cloudwatch-agent.json");
    let decls =
        parsed["logs"]["metrics_collected"]["prometheus"]["emf_processor"]["metric_declaration"]
            .as_array()
            .expect("emf_processor.metric_declaration must be an array");
    let mut names = BTreeSet::new();
    for decl in decls {
        let selectors = decl["metric_selectors"]
            .as_array()
            .expect("metric_selectors must be an array");
        for sel in selectors {
            let pat = sel.as_str().expect("selector must be a string");
            let inner = pat
                .strip_prefix("^(")
                .and_then(|s| s.strip_suffix(")$"))
                .unwrap_or_else(|| panic!("unexpected EMF selector shape: {pat}"));
            for item in inner.split('|') {
                let item = item.trim();
                assert!(!item.is_empty(), "empty metric name in selector `{pat}`");
                names.insert(item.to_string());
            }
        }
    }
    names
}

#[test]
fn test_wave54_quote73_exact_10_free_tier_cloudwatch_alarms_and_3_emf_gauges() {
    let tf_dir = repo_root().join("deploy/aws/terraform");
    let mut tf_files: Vec<PathBuf> = fs::read_dir(&tf_dir)
        .expect("read deploy/aws/terraform")
        .filter_map(|e| {
            let p = e.ok()?.path();
            (p.extension().and_then(|s| s.to_str()) == Some("tf")).then_some(p)
        })
        .collect();
    tf_files.sort();
    assert!(
        !tf_files.is_empty(),
        "no .tf files found in {}",
        tf_dir.display()
    );

    let mut all_alarms: BTreeMap<(String, String), AlarmResource> = BTreeMap::new();
    for path in &tf_files {
        let fname = path
            .file_name()
            .and_then(|s| s.to_str())
            .expect("utf-8 tf filename")
            .to_string();
        let raw = fs::read_to_string(path).expect("read tf file");
        let stripped = strip_hcl_comments(&raw);
        for alarm in extract_alarm_resources(&stripped) {
            let prev = all_alarms.insert((fname.clone(), alarm.label.clone()), alarm);
            assert!(prev.is_none(), "duplicate alarm resource in {fname}");
        }
    }

    assert_eq!(
        all_alarms.len(),
        9,
        "Quote 73 PR 2 locks exact 9 aws_cloudwatch_metric_alarm resource blocks \
         (8 singletons + 1 for_each of 2 = 10 live alarms); found: {:?}",
        all_alarms.keys().collect::<Vec<_>>()
    );

    // Verify every singleton alarm resource and its alarm_name.
    for &(file, label, expected_name) in EXPECTED_SINGLETON_ALARM_RESOURCES {
        let alarm = all_alarms
            .get(&(file.to_string(), label.to_string()))
            .unwrap_or_else(|| {
                panic!("missing kept Free-Tier alarm resource {file}::{label}");
            });
        assert!(
            alarm.for_each.is_none(),
            "singleton alarm {file}::{label} must not use for_each"
        );
        assert_eq!(
            alarm.alarm_name.as_deref(),
            Some(expected_name),
            "alarm_name drifted on {file}::{label}"
        );
    }

    // Slot #3: disk_used_high threshold lowered 90 -> 85 for 40 GB gp3 (~6 GB runway).
    let disk_alarm = all_alarms
        .get(&("app-alarms.tf".to_string(), "disk_used_high".to_string()))
        .expect("disk_used_high present");
    assert_eq!(
        extract_raw_attr(&disk_alarm.body, "threshold").as_deref(),
        Some("85"),
        "Quote 73 lowers disk_used_high threshold from 90 -> 85 for 40 GB gp3"
    );

    // Slots #7 & #8: error_code for_each over exact 2 groups (proc-01 & data-loss).
    let err_alarm = all_alarms
        .get(&("error-code-alarms.tf".to_string(), "error_code".to_string()))
        .expect("error_code alarm present");
    assert_eq!(
        err_alarm.for_each.as_deref(),
        Some("local.error_code_alarm_groups")
    );
    assert_eq!(
        err_alarm.alarm_name.as_deref(),
        Some("tv-${var.environment}-errcode-${each.key}")
    );

    let err_tf = strip_hcl_comments(&read("deploy/aws/terraform/error-code-alarms.tf"));
    let group_keys: BTreeSet<String> =
        extract_top_level_map_keys(&err_tf, "error_code_alarm_groups")
            .into_iter()
            .collect();
    let expected_groups: BTreeSet<String> = ["proc-01", "data-loss"]
        .into_iter()
        .map(String::from)
        .collect();
    assert_eq!(
        group_keys, expected_groups,
        "Quote 73 locks error_code_alarm_groups to exact 2 groups (proc-01 & data-loss)"
    );

    // Total live CloudWatch alarms = 8 singletons + 2 grouped = 10 (AWS Free Tier cap).
    let live_alarm_count = EXPECTED_SINGLETON_ALARM_RESOURCES.len() + group_keys.len();
    assert_eq!(live_alarm_count, AWS_FREE_TIER_MAX_ALARMS);

    // All 20 coded-error alerts + hot_path_02 sparse log filter remain wired to the 2 groups.
    let alert_keys = extract_top_level_map_keys(&err_tf, "error_code_alerts");
    assert_eq!(
        alert_keys.len(),
        20,
        "all 20 coded-error free sparse log filters must stay wired into proc-01 / data-loss"
    );
    assert!(
        err_tf.contains(r#"resource "aws_cloudwatch_log_metric_filter" "hot_path_02""#),
        "HOT-PATH-02 free sparse log filter must remain wired into errcode-data-loss"
    );

    // CloudWatch Agent EMF: exact 3 gauges (<= 10 AWS Free Tier custom metrics).
    let emf = extract_emf_metric_names(&read("deploy/aws/cloudwatch-agent.json"));
    let expected_emf: BTreeSet<String> = EXPECTED_EMF_GAUGES
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    assert_eq!(
        emf, expected_emf,
        "Quote 73 locks cloudwatch-agent.json EMF selectors to exact 3 gauges"
    );
    assert!(emf.len() <= AWS_FREE_TIER_MAX_CUSTOM_METRICS);
}

#[test]
fn test_wave54_quote73_t4g_large_40gb_gp3_eip_release_and_qdb_3g_locks() {
    let vars = strip_hcl_comments(&read("deploy/aws/terraform/variables.tf"));

    let inst_block =
        extract_named_block(&vars, r#"variable "instance_type""#).expect("instance_type var");
    assert_eq!(
        extract_quoted_attr(inst_block, "default").as_deref(),
        Some("t4g.large")
    );
    assert!(
        inst_block.contains(r#"var.instance_type == "t4g.large""#),
        "variables.tf must validate instance_type == t4g.large"
    );

    let ebs_block =
        extract_named_block(&vars, r#"variable "ebs_gp3_size_gb""#).expect("ebs_gp3_size_gb var");
    assert_eq!(
        extract_raw_attr(ebs_block, "default").as_deref(),
        Some("40")
    );
    assert!(
        ebs_block.contains("var.ebs_gp3_size_gb >= 10 && var.ebs_gp3_size_gb <= 40"),
        "variables.tf must cap ebs_gp3_size_gb at 10..=40 GB"
    );

    let iops_block =
        extract_named_block(&vars, r#"variable "ebs_gp3_iops""#).expect("ebs_gp3_iops var");
    assert_eq!(
        extract_raw_attr(iops_block, "default").as_deref(),
        Some("3000")
    );
    assert!(iops_block.contains("var.ebs_gp3_iops >= 3000 && var.ebs_gp3_iops <= 3000"));

    let tput_block = extract_named_block(&vars, r#"variable "ebs_gp3_throughput""#)
        .expect("ebs_gp3_throughput var");
    assert_eq!(
        extract_raw_attr(tput_block, "default").as_deref(),
        Some("125")
    );
    assert!(tput_block.contains("var.ebs_gp3_throughput >= 125 && var.ebs_gp3_throughput <= 125"));

    let enable_eip =
        extract_named_block(&vars, r#"variable "enable_eip""#).expect("enable_eip var");
    assert_eq!(
        extract_raw_attr(enable_eip, "default").as_deref(),
        Some("false")
    );

    let attach_eip =
        extract_named_block(&vars, r#"variable "attach_eip""#).expect("attach_eip var");
    assert_eq!(
        extract_raw_attr(attach_eip, "default").as_deref(),
        Some("false")
    );

    // outputs.tf must return constant strings when !var.enable_eip (zero daily plan drift).
    let outputs = strip_hcl_comments(&read("deploy/aws/terraform/outputs.tf"));
    assert!(
        !outputs.contains("aws_instance.tv_app.public_ip"),
        "outputs.tf must not reference dynamic aws_instance.tv_app.public_ip"
    );
    let eip_out = extract_named_block(&outputs, r#"output "elastic_ip""#).expect("elastic_ip out");
    assert!(
        eip_out.contains("var.enable_eip ?") && eip_out.contains("Quote 73"),
        "elastic_ip output must return a constant string when !var.enable_eip"
    );
    let ssh_out =
        extract_named_block(&outputs, r#"output "ssh_command""#).expect("ssh_command out");
    assert!(
        ssh_out.contains("var.enable_eip ?") && ssh_out.contains("ssm_session_command"),
        "ssh_command output must return a constant string when !var.enable_eip"
    );

    // Workflows, scripts & Docker Compose aligned to t4g.large / 40 GB / 3g.
    let grow_wf = read(".github/workflows/grow-ebs-volume.yml");
    assert!(grow_wf.contains("default: '40'"));
    assert!(grow_wf.contains(r#"if [ "$TARGET" -gt 40 ]; then"#));

    let downsize_wf = read(".github/workflows/downsize-instance.yml");
    assert!(downsize_wf.contains("FROM_TYPE: r8g.large"));
    assert!(downsize_wf.contains("TO_TYPE: t4g.large"));
    assert!(downsize_wf.contains("QDB_MEM: 3g"));
    assert!(downsize_wf.contains(r#"EXPECTED_EIP: """#));

    let upgrade_sh = read("scripts/aws-upgrade-instance.sh");
    assert!(upgrade_sh.contains(r#"TO_TYPE="${TO_TYPE:-t4g.large}""#));
    assert!(upgrade_sh.contains(r#"[ "$EBS_SIZE" -le 40 ]"#));
    assert!(upgrade_sh.contains(r#"t4g.large) QDB_MEM="3g""#));

    let compose = read("deploy/docker/docker-compose.yml");
    assert!(compose.contains("mem_limit: ${QDB_MEM_LIMIT:-3g}"));
    assert!(compose.contains("mem_reservation: 1g"));
}

#[test]
fn test_wave54_quote73_1630_ist_schedule_s3_day30_deep_archive_and_eip_lifecycle() {
    let main_tf = strip_hcl_comments(&read("deploy/aws/terraform/main.tf"));

    let daily_start = extract_named_block(
        &main_tf,
        r#"resource "aws_cloudwatch_event_rule" "daily_start""#,
    )
    .expect("daily_start rule");
    assert_eq!(
        extract_quoted_attr(daily_start, "schedule_expression").as_deref(),
        Some("cron(0 3 ? * MON-FRI *)")
    );
    assert_eq!(
        extract_raw_attr(daily_start, "state").as_deref(),
        Some(r#"var.daily_start_enabled ? "ENABLED" : "DISABLED""#)
    );

    let daily_stop = extract_named_block(
        &main_tf,
        r#"resource "aws_cloudwatch_event_rule" "daily_stop""#,
    )
    .expect("daily_stop rule");
    assert_eq!(
        extract_quoted_attr(daily_stop, "schedule_expression").as_deref(),
        Some("cron(0 11 ? * MON-FRI *)")
    );
    assert_eq!(
        extract_quoted_attr(daily_stop, "state").as_deref(),
        Some("ENABLED")
    );

    // S3 raw-frames/: direct Standard -> DEEP_ARCHIVE at 30 days, ZERO GLACIER_IR, ZERO expiration.
    let s3_lc = extract_named_block(
        &main_tf,
        r#"resource "aws_s3_bucket_lifecycle_configuration" "tv_cold""#,
    )
    .expect("tv_cold lifecycle");
    assert!(
        !s3_lc.contains("expiration") && !s3_lc.contains("noncurrent_version_expiration"),
        "zero S3 expiration or deletion is ever allowed on tv_cold"
    );
    let raw_rule_pos = s3_lc
        .find(r#"id     = "raw-frames-deep-archive""#)
        .or_else(|| s3_lc.find(r#"id = "raw-frames-deep-archive""#))
        .expect("raw-frames-deep-archive rule missing");
    let raw_rule_open = s3_lc[..raw_rule_pos]
        .rfind('{')
        .expect("opening brace for raw-frames-deep-archive rule");
    let raw_rule =
        extract_braced_body(s3_lc, raw_rule_open).expect("raw-frames-deep-archive rule body");
    assert!(raw_rule.contains(r#"prefix = "raw-frames/""#));
    assert!(raw_rule.contains(r#"status = "Enabled""#));
    assert_eq!(extract_raw_attr(raw_rule, "days").as_deref(), Some("30"));
    assert_eq!(
        extract_raw_attr(raw_rule, "noncurrent_days").as_deref(),
        Some("30")
    );
    assert!(raw_rule.contains(r#"storage_class = "DEEP_ARCHIVE""#));
    assert!(
        !raw_rule.contains("GLACIER_IR"),
        "raw-frames-deep-archive must NOT use GLACIER_IR (AWS rejects <90d Glacier IR -> Deep Archive)"
    );

    // EIP release: no prevent_destroy on aws_eip / aws_eip_association, no import block.
    let eip_block =
        extract_named_block(&main_tf, r#"resource "aws_eip" "tv_app""#).expect("aws_eip.tv_app");
    assert!(!eip_block.contains("prevent_destroy"));
    let assoc_block = extract_named_block(&main_tf, r#"resource "aws_eip_association" "tv_app""#)
        .expect("aws_eip_association.tv_app");
    assert!(!assoc_block.contains("prevent_destroy"));
    assert!(
        !main_tf.contains("to = aws_eip_association.tv_app"),
        "main.tf must not retain the old aws_eip_association import block"
    );

    // start-watchdog-lambda.tf: 16:45 stop_check, 16:55-17:55 sweeps, zero :50 collision, address_check disabled.
    let sw_tf = strip_hcl_comments(&read("deploy/aws/terraform/start-watchdog-lambda.tf"));
    let stop_check = extract_named_block(
        &sw_tf,
        r#"resource "aws_cloudwatch_event_rule" "start_watchdog_stop_check""#,
    )
    .expect("start_watchdog_stop_check");
    assert_eq!(
        extract_quoted_attr(stop_check, "schedule_expression").as_deref(),
        Some("cron(15 11 ? * MON-FRI *)")
    );

    let sweep_11 = extract_named_block(
        &sw_tf,
        r#"resource "aws_cloudwatch_event_rule" "start_watchdog_post_close_sweep_11""#,
    )
    .expect("start_watchdog_post_close_sweep_11");
    let sweep_11_cron =
        extract_quoted_attr(sweep_11, "schedule_expression").expect("sweep_11 cron");
    assert_eq!(sweep_11_cron, "cron(25,35,45,55 11 ? * MON-FRI *)");
    assert!(
        !sweep_11_cron.contains("50"),
        "sweep_11 must never collide with tv_hard_stop_guard at :50 UTC"
    );

    let sweep_12 = extract_named_block(
        &sw_tf,
        r#"resource "aws_cloudwatch_event_rule" "start_watchdog_post_close_sweep_12""#,
    )
    .expect("start_watchdog_post_close_sweep_12");
    assert_eq!(
        extract_quoted_attr(sweep_12, "schedule_expression").as_deref(),
        Some("cron(15,25 12 ? * MON-FRI *)")
    );

    let addr_check = extract_named_block(
        &sw_tf,
        r#"resource "aws_cloudwatch_event_rule" "start_watchdog_address_check""#,
    )
    .expect("start_watchdog_address_check");
    assert_eq!(
        extract_quoted_attr(addr_check, "state").as_deref(),
        Some("DISABLED")
    );
}

#[test]
fn test_wave54_quote73_budget_27_usd_dec80_guard_and_sacred_locks() {
    // 1. $27/mo standing hard stop from Jan 2027 (<= ₹2,500 @ ₹92.19/USD); Dec 2026 stays $80.
    let guard_src = read("crates/aws-lambdas/src/hard_stop_guard.rs");
    assert!(guard_src.contains("pub const STANDING_BUDGET_KILL_USD: f64 = 27.0;"));
    assert!(guard_src.contains("pub const DECEMBER_2026_KILL_USD: f64 = 80.0;"));
    const {
        assert!(27.0 * EXPECTED_INR_PER_USD <= QUOTE73_MONTHLY_INR_CEILING);
    }

    // budget.tf MUST remain "80" through Dec 31, 2026 so Dec spend does not trip an instant
    // kill, then flip to "27" on Jan 1, 2027 (mirroring budget_ceiling_lockstep_guard.rs).
    let budget_tf = strip_hcl_comments(&read("deploy/aws/terraform/budget.tf"));
    let budget_block =
        extract_named_block(&budget_tf, r#"resource "aws_budgets_budget" "tv_monthly""#)
            .expect("tv_monthly budget");
    let now_utc = chrono::Utc::now();
    let expected_budget_limit = if (
        chrono::Datelike::year(&now_utc),
        chrono::Datelike::month(&now_utc),
    ) == (2026, 12)
    {
        "80"
    } else {
        "27"
    };
    assert_eq!(
        extract_quoted_attr(budget_block, "limit_amount").as_deref(),
        Some(expected_budget_limit),
        "budget.tf limit_amount must be \"{expected_budget_limit}\" for {:04}-{:02}",
        chrono::Datelike::year(&now_utc),
        chrono::Datelike::month(&now_utc)
    );

    // 2. Schedule & universe constants intact (Quote 71 session constant untouched!).
    const { assert!(SCHEDULED_DAILY_STOP_SESSION_SECS_IST == 88_500) };
    const { assert!(SCHEDULED_DAILY_STOP_NSE_SECS_IST == 59_400) };
    const { assert!(MAX_DAILY_UNIVERSE_SIZE == 25_000) };

    // 3. Multi-AZ unpinned + aws_instance.tv_app lifecycle.ignore_changes + termination protection.
    let main_tf = strip_hcl_comments(&read("deploy/aws/terraform/main.tf"));
    assert!(main_tf.contains(r#"for_each = toset(["a", "b", "c"])"#));
    assert!(main_tf.contains("aws_subnet.public[var.availability_zone].id"));
    let inst =
        extract_named_block(&main_tf, r#"resource "aws_instance" "tv_app""#).expect("tv_app");
    assert!(inst.contains("disable_api_termination = true"));
    assert!(
        inst.contains("ignore_changes")
            && inst.contains("instance_type")
            && inst.contains("root_block_device[0].volume_size"),
        "aws_instance.tv_app must preserve lifecycle.ignore_changes for instance_type & volume_size"
    );

    // 4. Sacred 08:40-15:52 IST market-hours deploy guard & 08:30-16:30 up-window intact.
    let deploy_wf = read(".github/workflows/deploy-aws.yml");
    assert!(
        deploy_wf.contains(r#"[ "$DOW" -le 5 ] && [ "$HHMM" -ge 840 ] && [ "$HHMM" -lt 1552 ]"#),
        "sacred 08:40-15:52 IST weekday market-hours deploy guard must remain intact"
    );
    assert!(
        deploy_wf.contains(r#"[ "$DOW" -le 5 ] && [ "$HHMM" -ge 830 ] && [ "$HHMM" -lt 1630 ]"#),
        "deploy-aws.yml up-window must match Quote 73 08:30-16:30 IST"
    );

    // 5. Sacred trading safety locks in config/base.toml & config/production.toml.
    for rel in ["config/base.toml", "config/production.toml"] {
        let tbl: toml::Table = read(rel).parse().expect("valid TOML");
        assert_eq!(
            tbl.get("strategy")
                .and_then(toml::Value::as_table)
                .and_then(|t| t.get("dry_run"))
                .and_then(toml::Value::as_bool),
            Some(true),
            "{rel}: strategy.dry_run must remain true"
        );
        assert_eq!(
            tbl.get("strategy")
                .and_then(toml::Value::as_table)
                .and_then(|t| t.get("sandbox_only_until"))
                .and_then(toml::Value::as_str),
            Some("2099-12-31"),
            "{rel}: strategy.sandbox_only_until must remain 2099-12-31"
        );
        assert_ne!(
            tbl.get("live_fill")
                .and_then(toml::Value::as_table)
                .and_then(|t| t.get("enabled"))
                .and_then(toml::Value::as_bool),
            Some(true),
            "{rel}: live_fill.enabled must never be true"
        );
        assert_ne!(
            tbl.get("dhan_universe")
                .and_then(toml::Value::as_table)
                .and_then(|t| t.get("depth_sockets_enabled"))
                .and_then(toml::Value::as_bool),
            Some(true),
            "{rel}: dhan_universe.depth_sockets_enabled must never be true"
        );
    }
}

#[test]
fn test_wave54_quote73_parsers_and_detectors_are_bite_tested() {
    let stripped = strip_hcl_comments(SYNTHETIC_TF_FIXTURE);
    let alarms = extract_alarm_resources(&stripped);
    assert_eq!(
        alarms.len(),
        2,
        "commented-out decoys must be ignored; real blocks must be counted"
    );
    assert_eq!(alarms[0].label, "alpha");
    assert_eq!(
        alarms[0].alarm_name.as_deref(),
        Some("tv-${var.environment}-alpha")
    );
    assert_eq!(
        extract_raw_attr(&alarms[0].body, "threshold").as_deref(),
        Some("85")
    );
    assert_eq!(alarms[1].label, "grouped");
    assert_eq!(
        alarms[1].for_each.as_deref(),
        Some("local.error_code_alarm_groups")
    );

    let keys = extract_top_level_map_keys(&stripped, "error_code_alarm_groups");
    assert_eq!(keys, vec!["proc-01".to_string(), "data-loss".to_string()]);

    let emf = extract_emf_metric_names(SYNTHETIC_AGENT_JSON);
    let expected: BTreeSet<String> = ["tv_alpha", "tv_beta", "tv_gamma"]
        .into_iter()
        .map(String::from)
        .collect();
    assert_eq!(emf, expected);

    // Negative bite cases: missing blocks and unbalanced/invalid braces return None.
    assert_eq!(
        extract_named_block(&stripped, r#"resource "aws_eip" "missing""#),
        None
    );
    assert_eq!(extract_braced_body("{ unclosed = 1", 0), None);
    assert_eq!(extract_braced_body("not_a_brace", 0), None);

    // Breach bite case: adding an extra alarm resource and a 3rd group key is detected.
    let breach_stripped = strip_hcl_comments(SYNTHETIC_TF_BREACH_FIXTURE);
    let breach_alarms = extract_alarm_resources(&breach_stripped);
    assert_eq!(
        breach_alarms.len(),
        3,
        "extra alarm resource must increase detected alarm count"
    );
    assert!(breach_alarms.iter().any(|a| a.label == "extra_eleventh"));
    let breach_groups = extract_top_level_map_keys(&breach_stripped, "error_code_alarm_groups");
    assert_eq!(
        breach_groups,
        vec![
            "proc-01".to_string(),
            "data-loss".to_string(),
            "extra-group".to_string(),
        ]
    );
    assert!(
        EXPECTED_SINGLETON_ALARM_RESOURCES.len() + breach_groups.len() > AWS_FREE_TIER_MAX_ALARMS,
        "a 3rd alarm group would push total live alarms over the 10-alarm Free Tier cap"
    );

    // Quoted strings containing `#` and `//` must survive comment stripping intact.
    let quoted_hcl = concat!(
        "url  = \"https://example.com/path#frag\" # trailing hash comment\n",
        "note = \"keep // slashes and # hashes\" // trailing slash comment\n",
    );
    let stripped_quoted = strip_hcl_comments(quoted_hcl);
    assert!(stripped_quoted.contains("\"https://example.com/path#frag\""));
    assert!(stripped_quoted.contains("\"keep // slashes and # hashes\""));
    assert!(!stripped_quoted.contains("trailing hash comment"));
    assert!(!stripped_quoted.contains("trailing slash comment"));
}

#[test]
fn test_wave58_market_open_readiness_boot_metric_is_shipped_by_emf() {
    let tf = strip_hcl_comments(&read(
        "deploy/aws/terraform/market-open-readiness-lambda.tf",
    ));
    let lambda_block = extract_named_block(
        &tf,
        r#"resource "aws_lambda_function" "market_open_readiness""#,
    )
    .expect("aws_lambda_function.market_open_readiness present");
    let boot_metric = extract_quoted_attr(lambda_block, "BOOT_METRIC_NAME")
        .expect("market_open_readiness must set BOOT_METRIC_NAME");

    let emf = extract_emf_metric_names(&read("deploy/aws/cloudwatch-agent.json"));
    assert!(
        emf.contains(&boot_metric),
        "Wave 58 lockstep guard: market-open-readiness-lambda.tf BOOT_METRIC_NAME (`{boot_metric}`) \
         must be present in deploy/aws/cloudwatch-agent.json metric_selectors ({emf:?}), \
         otherwise the 08:45 IST readiness check gets 0 datapoints and false-SOS pages every morning"
    );
    assert!(
        !emf.contains("tv_boot_completed"),
        "Quote 73 3-gauge EMF cap keeps tv_boot_completed off cloudwatch-agent.json"
    );

    // Rust fallback, statistic selection, and datapoint health check must stay in lockstep with Terraform.
    let rs = read("crates/aws-lambdas/src/market_open_readiness.rs");
    assert!(
        rs.contains(&format!(
            "pub const DEFAULT_BOOT_METRIC_NAME: &str = \"{boot_metric}\";"
        )),
        "market_open_readiness.rs DEFAULT_BOOT_METRIC_NAME must match Terraform BOOT_METRIC_NAME (`{boot_metric}`)"
    );
    assert!(
        rs.contains(".stat(boot_metric_stat(metric_name))"),
        "market_open_readiness.rs boot_metric_seen must select CloudWatch stat via boot_metric_stat(metric_name)"
    );
    assert!(
        rs.contains("pub fn boot_metric_stat(") && rs.contains("\"Minimum\""),
        "market_open_readiness.rs boot_metric_stat must query Minimum for health gauges (catches unbooted app AND persistently disconnected QuestDB)"
    );
    assert!(
        rs.contains("pub fn boot_metric_healthy(")
            && rs.contains("boot_metric_healthy(metric_name, result.values())"),
        "market_open_readiness.rs boot_metric_seen must evaluate datapoints via boot_metric_healthy(metric_name, result.values())"
    );
    assert!(
        !rs.contains(".stat(\"Maximum\")"),
        "market_open_readiness.rs must not hardcode .stat(\"Maximum\"), which false-pages on 0.0 health gauges"
    );
}
