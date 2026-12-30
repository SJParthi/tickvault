//! Build-failing ratchet pinning the **effective budget kill-ceiling lockstep**.
//!
//! The ceiling is not a display value — it is a KILL line. At 100% of
//! `budget.tf limit_amount`, the one native action stops the prod box; the
//! hard-stop-guard Lambda additionally disables the morning start cron.
//! The native line must equal the EFFECTIVE guard/digest line of the current
//! UTC month: $140 in November 2026 only (Quote 52, raised by Quote 59), $66 in December
//! 2026 only (Quote 67, 2026-12-24), $54 from January 2027 (Quote 66, 2026-12-14, strictly <= ₹5,000/mo at ₹92.19/USD; was $62 under Quote 54 and $75 under Quote 37).
//! Their configured $185 values preserve the October-only allowance and are
//! clamped by UTC billing month. Four places encode these two roles:
//!
//! | # | Site | Role |
//! |---|---|---|
//! | 1 | `deploy/aws/terraform/budget.tf` `limit_amount` | the REAL AWS ceiling |
//! | 2 | `deploy/aws/terraform/budget-guards.tf` `BUDGET_KILL_USD` | injected into the guard Lambda |
//! | 3 | `crates/aws-lambdas/src/budget_digest.rs` `BUDGET_USD` | the "% of stop-budget" the operator reads |
//! | 4 | `crates/aws-lambdas/src/hard_stop_guard.rs` `DEFAULT_BUDGET_KILL_USD` | env-missing FALLBACK |
//!
//! **Why this guard exists (a real defect, not a hypothetical).** Until
//! 2026-08-08 these were held together by `KEEP IN SYNC` COMMENTS ONLY, and
//! site 4 had already drifted: it sat at 55.0 across the $55 → $25 → $35
//! ceiling steps. That was tolerated as a "flagged follow-up" because 55 was
//! ABOVE the live ceiling, so a missing env var killed LATER than the real
//! line — the harmless direction, and the rule files said so explicitly.
//!
//! Raising the ceiling to $100 (operator Quote 13) SILENTLY INVERTED that
//! property. 55 became BELOW both the new ceiling and the expected ~$73.60
//! monthly bill, so a missing or fat-fingered `BUDGET_KILL_USD` would have
//! stopped the prod box mid-session at $55 — every month, with the documented
//! safety argument still reading "kills later, never earlier". A comment
//! cannot catch that. This test can.
//!
//! Authority: `docs/claude-rules-full/project/daily-universe-scope-expansion-2026-05-27.md`
//! §0 Quotes 13, 37, 45, 52, 54, 59 and 66 + §7; `.claude/rules/project/aws-budget.md`.

#![cfg(test)]

use std::path::{Path, PathBuf};

use tickvault_aws_lambdas::budget_digest::{BUDGET_USD, INR_PER_USD};
use tickvault_aws_lambdas::hard_stop_guard::{
    DECEMBER_2026_ALLOWANCE, DECEMBER_2026_KILL_USD, DEFAULT_BUDGET_KILL_USD,
    NOVEMBER_2026_ALLOWANCE, NOVEMBER_2026_KILL_USD, OCTOBER_2026_ALLOWANCE, OCTOBER_2026_KILL_USD,
    SEPTEMBER_2026_ALLOWANCE, STANDING_BUDGET_KILL_USD, effective_budget_kill_usd,
};

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/aws-lambdas parent")
        .parent()
        .expect("repo root")
        .to_path_buf()
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {} failed: {e}", path.display()))
}

/// Pull the value out of an assignment like `limit_amount      = "100"`,
/// ignoring commented-out lines so a dated audit comment can never satisfy it.
fn hcl_quoted_number(body: &str, key: &str) -> f64 {
    let mut found: Option<f64> = None;
    for line in body.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with('#') || trimmed.starts_with("//") {
            continue;
        }
        let Some(rest) = trimmed.strip_prefix(key) else {
            continue;
        };
        let Some(eq) = rest.find('=') else { continue };
        let after = &rest[eq + 1..];
        let Some(open) = after.find('"') else {
            continue;
        };
        let tail = &after[open + 1..];
        let Some(close) = tail.find('"') else {
            continue;
        };
        let raw = &tail[..close];
        let parsed = raw
            .parse::<f64>()
            .unwrap_or_else(|e| panic!("{key} value {raw:?} is not a number: {e}"));
        assert!(
            found.is_none() || found == Some(parsed),
            "{key} appears more than once with DIFFERENT values ({found:?} vs {parsed}) — \
             the lockstep is ambiguous; collapse it to one assignment"
        );
        found = Some(parsed);
    }
    found.unwrap_or_else(|| panic!("no uncommented `{key} = \"<number>\"` assignment found"))
}

/// Whether the native `limit_amount` in `budget.tf` is allowed in the UTC
/// month `now_month`: from November 2026 exactly the line the hourly guard uses
/// that month ($140 in November 2026 only, Quote 52/59; $80 in December 2026
/// only, Quote 71; $27 from January 2027 onward under Quote 73, 2026-12-30,
/// NSE-only sub-₹2,500/mo incl. 18% GST @ ₹92.19/USD = ₹2,489.13 <= ₹2,500/mo).
/// The refusal names the one-line fix and says the apply is still needed
/// (2026-11-11 review 2). Pure.
fn native_limit_verdict(tf_limit: f64, now_month: (i32, u32)) -> Result<(), String> {
    // Before November 2026 (CI never runs then again) only the two lines this
    // guard knows are accepted. From November 2026 the native line must EQUAL
    // the line the hourly guard uses this month, so an early drop before a
    // month ends is refused as firmly as a stale high line in a new month.
    let expected = if now_month >= NOVEMBER_2026_ALLOWANCE {
        effective_budget_kill_usd(DEFAULT_BUDGET_KILL_USD, now_month.0, now_month.1)
    } else {
        STANDING_BUDGET_KILL_USD
    };
    if (tf_limit - expected).abs() < f64::EPSILON
        || (now_month < NOVEMBER_2026_ALLOWANCE
            && (tf_limit - NOVEMBER_2026_KILL_USD).abs() < f64::EPSILON)
    {
        return Ok(());
    }
    if now_month == NOVEMBER_2026_ALLOWANCE {
        return Err(format!(
            "the native limit (${tf_limit}) must be ${expected} for November 2026 (Quote 52/59): the \
             hourly guard allows up to $140 this month, so a lower native stop would stop the box \
             early. Set `limit_amount = \"140\"` in deploy/aws/terraform/budget.tf."
        ));
    }
    Err(format!(
        "the native limit (${tf_limit}) must be ${expected} in {now_month:?}: $80 in December 2026 \
         (Quote 71) and standing $27 from January 2027 onward (Quote 73, NSE-only, ~₹2,489/mo incl. \
         18% GST @ ₹92.19/USD). Fix, its own PR: set `limit_amount = \"{expected}\"` in \
         deploy/aws/terraform/budget.tf, then run the terraform apply; until the apply runs the \
         native AWS stop stays at ${tf_limit} and only the Lambda's code clamp enforces ${expected}."
    ))
}

/// Native limit ($80 in December 2026 under Quote 71; $27 from January 2027
/// under Quote 73) must match the effective lines, while the three configured
/// values retain the explicitly historical October $185 allowance.
#[test]
fn budget_ceiling_agrees_across_all_four_sites() {
    let root = repo_root();
    let tf_limit = hcl_quoted_number(
        &read(&root.join("deploy/aws/terraform/budget.tf")),
        "limit_amount",
    );
    let tf_kill = hcl_quoted_number(
        &read(&root.join("deploy/aws/terraform/budget-guards.tf")),
        "BUDGET_KILL_USD",
    );
    // The native line must equal the effective line for the current UTC month
    // ($80 in December 2026; $27 from 1 January 2027 under Quote 73). Reading
    // the wall clock on purpose ensures a one-month allowance cannot quietly
    // become the new normal once the next month begins.
    let now = chrono::Utc::now();
    let now_month = (chrono::Datelike::year(&now), chrono::Datelike::month(&now));
    let native_is_november = (tf_limit - NOVEMBER_2026_KILL_USD).abs() < f64::EPSILON;
    if let Err(message) = native_limit_verdict(tf_limit, now_month) {
        panic!("{message}");
    }
    for (site, configured) in [
        ("BUDGET_KILL_USD", tf_kill),
        ("budget_digest::BUDGET_USD", BUDGET_USD),
        ("DEFAULT_BUDGET_KILL_USD", DEFAULT_BUDGET_KILL_USD),
    ] {
        assert_eq!(
            configured, OCTOBER_2026_KILL_USD,
            "{site} must preserve the historical October configuration"
        );
        for year in 2026..=2028 {
            for month in 1..=12 {
                if (year, month) < (2026, 11) {
                    continue;
                }
                let expected = if (year, month) == NOVEMBER_2026_ALLOWANCE {
                    NOVEMBER_2026_KILL_USD
                } else if (year, month) == DECEMBER_2026_ALLOWANCE {
                    DECEMBER_2026_KILL_USD
                } else {
                    STANDING_BUDGET_KILL_USD
                };
                assert_eq!(
                    effective_budget_kill_usd(configured, year, month),
                    expected,
                    "{site} resolves to the wrong line in {year}-{month:02}"
                );
            }
        }
    }
    if native_is_november {
        assert_eq!(
            effective_budget_kill_usd(DEFAULT_BUDGET_KILL_USD, 2026, 11),
            tf_limit,
            "the November 2026 native line and the guard's November line disagree"
        );
    }
}

/// The effective fallback for the active UTC billing month (where `budget.tf`
/// `limit_amount` applies) may never sit below the native line.
/// Compare after the month clamp: the historical raw $185 default is not the
/// amount that the running guard actually uses, and a lower future standing
/// ceiling (Quote 73's $27 starting 1 Jan 2027) is allowed while December 2026
/// finishes on its $80 native line.
#[test]
fn fallback_kill_line_is_never_below_the_real_ceiling() {
    let root = repo_root();
    let tf_limit = hcl_quoted_number(
        &read(&root.join("deploy/aws/terraform/budget.tf")),
        "limit_amount",
    );
    let now = chrono::Utc::now();
    let now_month = (chrono::Datelike::year(&now), chrono::Datelike::month(&now));
    let effective = effective_budget_kill_usd(DEFAULT_BUDGET_KILL_USD, now_month.0, now_month.1);
    assert!(
        effective >= tf_limit,
        "effective {:04}-{:02} fallback ({effective}) is below the native ceiling ({tf_limit})",
        now_month.0,
        now_month.1
    );
}

/// The recorded October bill estimate belongs to October's allowance,
/// never to the standing native line authorized by later quotes.
#[test]
fn october_allowance_brackets_the_recorded_bill_high_estimate() {
    let october_line = effective_budget_kill_usd(DEFAULT_BUDGET_KILL_USD, 2026, 10);
    // 2026-10-13 (Quote 30): the IOPS reduction made the October projection
    // about $165 (Assumed). Retain that historical check without imposing
    // October's bill on the separately authorized later lines ($140 November, Quote 59; $80 December, Quote 71; $27 from Jan 2027, Quote 73).
    const BILL_HIGH_USD: f64 = 165.0;
    assert!(
        october_line > BILL_HIGH_USD,
        "October's stop line (${october_line:.2}) must clear its recorded estimate \
         (${BILL_HIGH_USD:.2}); this is not the standing native limit"
    );
    assert!(
        october_line <= 3.0 * BILL_HIGH_USD,
        "October's line (${october_line}) is more than 3x its recorded estimate \
         (${BILL_HIGH_USD:.2})"
    );
}

/// Quote 30 (2026-10-13): exactly ONE native budget stop, at 100%. A second
/// action below 100% would stop the box under the owner's ₹15,000 line
/// (at $170, a 90% action fires at $153 ≈ ₹13,500).
#[test]
fn native_stop_is_one_action_at_100_percent() {
    let body = read(&repo_root().join("deploy/aws/terraform/budget.tf"));
    let live: String = body
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(
        live.matches("resource \"aws_budgets_budget_action\"")
            .count(),
        1,
        "budget.tf must declare exactly one aws_budgets_budget_action (Quote 30)"
    );
    assert!(
        live.contains("action_threshold_value = 100"),
        "the one native stop must fire at 100% of limit_amount"
    );
    assert!(
        !live.contains("stop_at_90"),
        "the 90% early stop was removed by Quote 30; re-adding it needs a dated quote"
    );
}

/// The rule files must keep RECORDING the ceiling, so the authority chain and
/// the code cannot silently disagree.
#[test]
fn rule_files_record_the_current_ceiling() {
    let root = repo_root();
    let tf_limit = hcl_quoted_number(
        &read(&root.join("deploy/aws/terraform/budget.tf")),
        "limit_amount",
    );
    let dollars = format!("${}", tf_limit as i64);

    let daily = read(
        &root.join("docs/claude-rules-full/project/daily-universe-scope-expansion-2026-05-27.md"),
    );
    assert!(
        daily.contains(&dollars),
        "daily-universe §7 must record the current kill ceiling ({dollars})"
    );
    let budget_rules = read(&root.join(".claude/rules/project/aws-budget.md"));
    assert!(
        budget_rules.contains(&dollars),
        "aws-budget.md must record the current kill ceiling ({dollars})"
    );
}

/// Historical ladder pinned + Quote 73 (2026-12-30): standing ceiling lowered
/// from $80 (Quote 71) to **$27/mo** (incl. 18% GST @ ₹92.19/USD = ₹2,489.13/mo
/// <= ₹2,500/mo) from 1 January 2027 for NSE-only 08:30–16:30 IST infra, while
/// December 2026 stays at $80 (`DECEMBER_2026_KILL_USD`). Pinned so an
/// allowance can never quietly become the new normal, and so the clamp can
/// never sit ABOVE the configured ceiling.
#[test]
fn standing_cap_is_54_quote66_and_each_allowance_is_one_month() {
    assert!(
        (STANDING_BUDGET_KILL_USD - 27.0).abs() < f64::EPSILON,
        "the standing ceiling moved off $27 without a dated operator quote (Quote 73)"
    );
    // "The clamp never sits above the configured ceiling" is a compile-time
    // assert in hard_stop_guard.rs, next to the two constants.
    assert_eq!(SEPTEMBER_2026_ALLOWANCE, (2026, 9));
    assert_eq!(OCTOBER_2026_ALLOWANCE, (2026, 10));
    // Operator Quote 45 (2026-10-28): October 2026 only, $170 -> $185.
    assert!((OCTOBER_2026_KILL_USD - 185.0).abs() < f64::EPSILON);
    // Operator Quote 52 (2026-11-11): November 2026 only, $75 -> $90.
    assert_eq!(NOVEMBER_2026_ALLOWANCE, (2026, 11));
    // Quote 59 (2026-11-14): November 2026 only, $90 -> $140.
    assert!((NOVEMBER_2026_KILL_USD - 140.0).abs() < f64::EPSILON);

    // Operator Quote 71 (2026-12-27): December 2026 stays $80 under Quote 73.
    assert_eq!(DECEMBER_2026_ALLOWANCE, (2026, 12));
    assert!((DECEMBER_2026_KILL_USD - 80.0).abs() < f64::EPSILON);

    // Every month of the next three years EXCEPT 2026-09..2026-12
    // resolves to $27 (Quote 73).
    for year in 2026..=2028 {
        for month in 1..=12 {
            let effective = effective_budget_kill_usd(DEFAULT_BUDGET_KILL_USD, year, month);
            if (year, month) == SEPTEMBER_2026_ALLOWANCE {
                assert!((effective - DEFAULT_BUDGET_KILL_USD).abs() < f64::EPSILON);
            } else if (year, month) == OCTOBER_2026_ALLOWANCE {
                assert!((effective - OCTOBER_2026_KILL_USD).abs() < f64::EPSILON);
            } else if (year, month) == NOVEMBER_2026_ALLOWANCE {
                assert!((effective - NOVEMBER_2026_KILL_USD).abs() < f64::EPSILON);
            } else if (year, month) == DECEMBER_2026_ALLOWANCE {
                assert!((effective - DECEMBER_2026_KILL_USD).abs() < f64::EPSILON);
            } else {
                assert!(
                    (effective - STANDING_BUDGET_KILL_USD).abs() < f64::EPSILON,
                    "{year}-{month:02} resolved to ${effective}, not the standing $27"
                );
            }
        }
    }

    // Both rule files record the full historical ladder + Quote 71 ($80) + Quote 73 ($27).
    let root = repo_root();
    for rel in [
        "docs/claude-rules-full/project/daily-universe-scope-expansion-2026-05-27.md",
        ".claude/rules/project/aws-budget.md",
    ] {
        let body = read(&root.join(rel));
        assert!(
            body.contains("$150")
                && body.contains("$225")
                && body.contains("$170")
                && body.contains("$185")
                && body.contains("$75 from 1 November")
                && body.contains("$62 from 1 December")
                && body.contains("$66")
                && body.contains("$54")
                && body.contains("$80")
                && body.contains("$27"),
            "{rel} must record $150, $225, $170, $185, $75 from 1 November, \
             $62 from 1 December, $66 (Quote 67), $54 (Quote 66), $80 (Quote 71) and $27 (Quote 73)"
        );
    }
}

// Regression: 2026-11-11 — review 2 (updated Quote 73, 2026-12-30). A stale
// native limit fails every PR: anything but "80" in December 2026 or "27" from
// January 2027 onward; the refusal must name the one-line fix and say the
// terraform apply is still needed, so an unrelated hotfix author can act on it.
#[test]
fn native_limit_verdict_names_the_fix_for_the_month() {
    assert!(native_limit_verdict(DECEMBER_2026_KILL_USD, (2026, 12)).is_ok());
    assert!(native_limit_verdict(STANDING_BUDGET_KILL_USD, (2027, 1)).is_ok());
    // Stale $54 (Quote 66) and $66 (Quote 67) are refused in Dec 2026 and Jan 2027+.
    for stale in [54.0, 66.0] {
        let dec = native_limit_verdict(stale, (2026, 12))
            .expect_err("stale ceiling is refused in December 2026");
        assert!(dec.contains("limit_amount = \"80\""), "{dec}");
        let jan = native_limit_verdict(stale, (2027, 1))
            .expect_err("stale ceiling is refused from January 2027");
        assert!(jan.contains("limit_amount = \"27\""), "{jan}");
    }
    assert!(native_limit_verdict(NOVEMBER_2026_KILL_USD, (2026, 11)).is_ok());
    assert!(native_limit_verdict(NOVEMBER_2026_KILL_USD, (2026, 10)).is_ok());
    let refusal = native_limit_verdict(NOVEMBER_2026_KILL_USD, (2027, 1))
        .expect_err("$140 is refused from January 2027");
    assert!(refusal.contains("limit_amount = \"27\""), "{refusal}");
    // Stale $80 (Quote 71), $75 and $62 are all refused from January 2027.
    for stale in [80.0, 75.0, 62.0] {
        let err = native_limit_verdict(stale, (2027, 1))
            .expect_err(&format!("${stale} is refused from January 2027"));
        assert!(err.contains("limit_amount = \"27\""), "{err}");
    }
    assert!(native_limit_verdict(27.0, (2027, 1)).is_ok());
    assert!(
        refusal.contains("deploy/aws/terraform/budget.tf"),
        "{refusal}"
    );
    assert!(refusal.contains("terraform apply"), "{refusal}");
    assert!(native_limit_verdict(100.0, (2026, 11)).is_err());
    // An early drop in November or December is refused too: the native stop
    // would sit below the guard's active month allowance and stop the box early.
    let early_nov = native_limit_verdict(STANDING_BUDGET_KILL_USD, (2026, 11))
        .expect_err("$27 is refused in November 2026");
    assert!(early_nov.contains("limit_amount = \"140\""), "{early_nov}");
    let early_dec = native_limit_verdict(STANDING_BUDGET_KILL_USD, (2026, 12))
        .expect_err("$27 is refused in December 2026");
    assert!(early_dec.contains("limit_amount = \"80\""), "{early_dec}");
}

/// Wave-54 / Quote 73 hard invariant: the standing USD kill line ($27/mo from
/// 1 January 2027) multiplied by `budget_digest::INR_PER_USD` (92.19) must stay
/// at or below ₹2,500/mo (~₹2,489.13/mo incl. 18% GST). Supersedes Wave-47
/// Quote 71 ($80 <= ₹7,500) and Wave-32 Quote 66 ($54 <= ₹5,000).
#[test]
fn standing_budget_kill_usd_stays_within_quote66_5000_inr_cap() {
    let monthly_inr = STANDING_BUDGET_KILL_USD * INR_PER_USD;
    assert!(
        monthly_inr <= 2500.0,
        "Quote 73 hard invariant violated: STANDING_BUDGET_KILL_USD (${STANDING_BUDGET_KILL_USD}) \
         * INR_PER_USD ({INR_PER_USD}) = ₹{monthly_inr:.2} > ₹2,500.00/mo"
    );
    assert!(
        (monthly_inr - 2489.13).abs() < 0.05,
        "Quote 73 sanity check: $27 * ₹{INR_PER_USD}/USD must be ~₹2,489.13/mo, got ₹{monthly_inr:.2}"
    );
}

/// 2026-12-24: the daily digest reads the state of AWS's own stop
/// (`budget_native_stop`); without this grant every digest would say it could
/// not be checked. Read-only, and only in the digest's own policy.
#[test]
fn the_digest_may_read_the_budgets_actions_and_nothing_may_change_them() {
    let body = read(&repo_root().join("deploy/aws/terraform/budget-guards.tf"));
    let digest_policy = body
        .split_once("resource \"aws_iam_role_policy\" \"tv_daily_budget_digest\"")
        .and_then(|(_, rest)| rest.split_once("\nresource \""))
        .expect("the digest policy block")
        .0;
    assert!(
        digest_policy.contains("[\"budgets:DescribeBudgetActionsForBudget\"]"),
        "the digest role cannot read the budget's actions"
    );
    for change in [
        "ExecuteBudgetAction",
        "UpdateBudgetAction",
        "DeleteBudgetAction",
    ] {
        assert!(
            !body.contains(change),
            "budget-guards.tf must not grant {change}"
        );
    }
}
