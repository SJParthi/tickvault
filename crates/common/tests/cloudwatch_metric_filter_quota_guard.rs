//! Pure-Rust CloudWatch Logs Metric Filter per-log-group quota guard (Wave-12).
//!
//! AWS CloudWatch Logs enforces a hard, non-adjustable quota of **100 metric
//! filters per log group** (`LimitExceededException` mid-`terraform apply` if
//! exceeded). Today `/tickvault/${var.environment}/metrics` sits at **93/100**!
//!
//! This guard parses EVERY `resource "aws_cloudwatch_log_metric_filter"` block
//! and EVERY `for_each = local.<map>` definition across `deploy/aws/terraform/*.tf`
//! and fails CI BEFORE a PR can merge if ANY log group exceeds the safety
//! ceiling (`MAX_FILTERS_PER_LOG_GROUP = 95`, leaving a 5-filter headroom buffer
//! below AWS's hard 100 ceiling).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// AWS CloudWatch Logs hard non-adjustable limit per log group.
const AWS_HARD_LIMIT_PER_LOG_GROUP: usize = 100;

/// Safety ceiling enforced by CI (leaves 5-filter headroom before AWS rejects
/// `PutMetricFilter` mid-`terraform apply`).
const MAX_FILTERS_PER_LOG_GROUP: usize = 95;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crates/common must sit two levels below workspace root")
        .to_path_buf()
}

/// Strip `#` or `//` comments outside double-quoted HCL strings.
fn strip_hcl_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_str = false;
    let mut escaped = false;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if in_str {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_str = false;
            }
        } else if b == b'"' {
            in_str = true;
        } else if b == b'#' || (b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/') {
            return &line[..i];
        }
        i += 1;
    }
    line
}

/// Count unquoted `{` minus `}` delta on one comment-stripped HCL line.
fn brace_delta(code: &str) -> i32 {
    let mut in_str = false;
    let mut escaped = false;
    let mut delta = 0_i32;
    for b in code.bytes() {
        if in_str {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_str = false;
            }
        } else {
            match b {
                b'"' => in_str = true,
                b'{' => delta += 1,
                b'}' => delta -= 1,
                _ => {}
            }
        }
    }
    delta
}

/// Parse all `locals { <name> = { ... } }` top-level HCL maps across `sources`
/// and return `map_name -> entry_count`.
fn parse_local_map_sizes(sources: &[(String, String)]) -> BTreeMap<String, usize> {
    let mut sizes: BTreeMap<String, usize> = BTreeMap::new();
    for (_path, content) in sources {
        let lines: Vec<&str> = content.lines().collect();
        let mut i = 0;
        while i < lines.len() {
            let trimmed = strip_hcl_comment(lines[i]).trim();
            // Look for `<ident> = {` (map assignment inside a `locals { ... }` block).
            if let Some((lhs, rhs)) = trimmed.split_once('=') {
                let name = lhs.trim();
                let rhs = rhs.trim();
                let is_ident = !name.is_empty()
                    && !name.starts_with('"')
                    && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
                if is_ident && rhs == "{" {
                    let mut depth = 1_i32;
                    let mut entries = 0_usize;
                    let mut j = i + 1;
                    while j < lines.len() && depth > 0 {
                        let code = strip_hcl_comment(lines[j]).trim();
                        if !code.is_empty() && depth == 1 && !code.starts_with('}') {
                            // Top-level key in this map (`"key" = ...` or `key = ...`).
                            if code.contains('=') {
                                entries += 1;
                            }
                        }
                        depth += brace_delta(code);
                        j += 1;
                    }
                    if depth == 0 && entries > 0 {
                        sizes.insert(name.to_string(), entries);
                    }
                    i = j;
                    continue;
                }
            }
            i += 1;
        }
    }
    sizes
}

/// Count CloudWatch Logs metric filters per `log_group_name` expression across
/// all Terraform `sources`.
fn count_metric_filters_by_log_group(
    sources: &[(String, String)],
) -> Result<BTreeMap<String, usize>, String> {
    let local_maps = parse_local_map_sizes(sources);
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();

    for (path, content) in sources {
        let lines: Vec<&str> = content.lines().collect();
        let mut i = 0;
        while i < lines.len() {
            let code = strip_hcl_comment(lines[i]).trim();
            if code.starts_with("resource \"aws_cloudwatch_log_metric_filter\"") {
                let mut depth = brace_delta(code);
                let mut for_each_local: Option<String> = None;
                let mut log_group: Option<String> = None;
                let mut j = i + 1;
                while j < lines.len() && depth > 0 {
                    let line = strip_hcl_comment(lines[j]).trim();
                    if depth == 1
                        && let Some((k, v)) = line.split_once('=')
                    {
                        let key = k.trim();
                        let val = v.trim();
                        if key == "for_each" {
                            if let Some(local_name) = val.strip_prefix("local.") {
                                for_each_local = Some(local_name.trim().to_string());
                            } else {
                                return Err(format!(
                                    "{path}: unsupported for_each expression `{val}` on aws_cloudwatch_log_metric_filter — update cloudwatch_metric_filter_quota_guard"
                                ));
                            }
                        } else if key == "log_group_name" {
                            log_group = Some(val.to_string());
                        }
                    }
                    depth += brace_delta(line);
                    j += 1;
                }
                let group = log_group.ok_or_else(|| {
                    format!("{path}: aws_cloudwatch_log_metric_filter missing log_group_name")
                })?;
                let multiplicity = match for_each_local {
                    Some(map_name) => *local_maps.get(&map_name).ok_or_else(|| {
                        format!(
                            "{path}: for_each references local.{map_name}, which could not be parsed"
                        )
                    })?,
                    None => 1,
                };
                *counts.entry(group).or_insert(0) += multiplicity;
                i = j;
                continue;
            }
            i += 1;
        }
    }
    Ok(counts)
}

fn load_terraform_sources() -> Vec<(String, String)> {
    let tf_dir = repo_root().join("deploy/aws/terraform");
    let mut paths: Vec<PathBuf> = std::fs::read_dir(&tf_dir)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", tf_dir.display()))
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "tf"))
        .collect();
    paths.sort();
    paths
        .into_iter()
        .map(|p| {
            let text = std::fs::read_to_string(&p)
                .unwrap_or_else(|e| panic!("cannot read {}: {e}", p.display()));
            (p.display().to_string(), text)
        })
        .collect()
}

#[test]
fn every_cloudwatch_log_group_stays_within_metric_filter_quota() {
    const { assert!(MAX_FILTERS_PER_LOG_GROUP < AWS_HARD_LIMIT_PER_LOG_GROUP) };
    let sources = load_terraform_sources();
    assert!(!sources.is_empty(), "found zero .tf files");
    let counts = count_metric_filters_by_log_group(&sources)
        .expect("all aws_cloudwatch_log_metric_filter blocks must parse cleanly");

    // Anti-vacuity pins: verify both primary log groups are actually parsed.
    let metrics_count = counts
        .get("\"/tickvault/${var.environment}/metrics\"")
        .copied()
        .expect("missing /tickvault/${var.environment}/metrics log group in parsed counts");
    // Quote 66 (2026-12-14): packed 69 unsliced loss-group filters into 11
    // compound `> 0` OR filters (+ 6 sliced = 17) while adding 14 sparse `> 0`
    // filters for counters moved off EMF: total `/metrics` filters = 47 <= 95.
    assert!(
        metrics_count >= 40,
        "expected >= 40 metric filters on /metrics (anti-vacuity; Quote 66 = 47), got {metrics_count}"
    );
    let app_count = counts
        .get("aws_cloudwatch_log_group.tv_app.name")
        .copied()
        .expect("missing aws_cloudwatch_log_group.tv_app.name in parsed counts");
    assert!(
        app_count >= 20,
        "expected >= 20 metric filters on tv_app (anti-vacuity), got {app_count}"
    );

    for (group, count) in &counts {
        assert!(
            *count <= MAX_FILTERS_PER_LOG_GROUP,
            "CloudWatch log group {group} defines {count} metric filters, exceeding \
             safety ceiling {MAX_FILTERS_PER_LOG_GROUP} (AWS hard limit is \
             {AWS_HARD_LIMIT_PER_LOG_GROUP}; exceeding 100 aborts terraform apply \
             with LimitExceededException). Consolidate filters or route new metrics \
             to a separate log group."
        );
    }
}

#[test]
fn quota_guard_bites_when_synthetic_filters_push_group_over_ceiling() {
    let mut sources = load_terraform_sources();
    let baseline = count_metric_filters_by_log_group(&sources).expect("baseline parses");
    let current = baseline["\"/tickvault/${var.environment}/metrics\""];
    let overflow_needed = (MAX_FILTERS_PER_LOG_GROUP - current) + 1;
    let mut synthetic = String::new();
    for idx in 0..overflow_needed {
        synthetic.push_str(&format!(
            "resource \"aws_cloudwatch_log_metric_filter\" \"synthetic_overflow_{idx}\" {{\n  log_group_name = \"/tickvault/${{var.environment}}/metrics\"\n}}\n"
        ));
    }
    sources.push(("synthetic.tf".to_string(), synthetic));
    let inflated = count_metric_filters_by_log_group(&sources).expect("synthetic parses");
    assert_eq!(
        inflated["\"/tickvault/${var.environment}/metrics\""],
        MAX_FILTERS_PER_LOG_GROUP + 1,
        "synthetic filters must push count strictly above MAX_FILTERS_PER_LOG_GROUP"
    );
}
