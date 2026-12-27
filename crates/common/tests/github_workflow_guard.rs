//! Guard test — `.github/workflows/terraform-apply.yml` pins the contract
//! for fully-automated `terraform apply` per operator charter §C
//! ("100% no manual inputs").
//!
//! Per PR #771 (5-PR roadmap, post #770): GitHub Actions auto-fires
//! `terraform apply` on push to main when `deploy/aws/terraform/**`
//! changes. This source-scan ratchet pins the 8 must-haves of the
//! workflow so a future regression can't silently break the automation
//! chain:
//!
//!   1. workflow file exists
//!   2. triggers on push to main with `deploy/aws/terraform/**` path filter
//!   3. has both terraform-plan and terraform-apply jobs
//!   4. uses pinned `hashicorp/setup-terraform` v4 action
//!   5. uses pinned `aws-actions/configure-aws-credentials` v6 action
//!      (2026-10-09: both are pinned to a 40-character commit SHA with the
//!      tag as a trailing comment, not to the movable tag itself)
//!   6. has the market-hours guard job
//!   7. has `aws sns publish` for both success and failure notify paths
//!   8. injects S3 backend bucket name via `-backend-config="bucket=tv-terraform-state-`
//!
//! Plus 2 ratchets for the companion script and runbook:
//!
//!   9. `scripts/aws-bootstrap-state-backend.sh` exists, executable, idempotent (uses head-bucket guard)
//!  10. `deploy/aws/terraform/BOOTSTRAP-ONE-TIME.md` exists and names the
//!      access-key cleanup step (charter §C "100% security hardening")
//!
//! If any link breaks, this test fails the build first — preventing the
//! silent regression to "operator types terraform apply by hand".

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

fn repo_root() -> PathBuf {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest.parent().unwrap().parent().unwrap().to_path_buf()
}

fn read(path: &str) -> String {
    let p = repo_root().join(path);
    fs::read_to_string(&p).unwrap_or_else(|e| panic!("failed to read {}: {e}", p.display()))
}

fn assert_contains(haystack: &str, needle: &str, label: &str) {
    assert!(
        haystack.contains(needle),
        "{label}: expected to contain {needle:?}"
    );
}

const WORKFLOW: &str = ".github/workflows/terraform-apply.yml";
const DEPLOY_AWS_WORKFLOW: &str = ".github/workflows/deploy-aws.yml";
const BOOTSTRAP_SCRIPT: &str = "scripts/aws-bootstrap-state-backend.sh";
const BOOTSTRAP_RUNBOOK: &str = "deploy/aws/terraform/BOOTSTRAP-ONE-TIME.md";
const ONE_SHOT_SCRIPT: &str = "scripts/aws-one-shot-bootstrap.sh";

#[test]
fn r1_workflow_file_exists() {
    let p = repo_root().join(WORKFLOW);
    assert!(
        p.exists(),
        "{WORKFLOW} must exist — operator charter §C requires auto-fired terraform apply"
    );
}

#[test]
fn r2_triggers_on_main_push_with_terraform_path_filter() {
    let body = read(WORKFLOW);
    assert_contains(&body, "branches: [main]", "trigger branches");
    assert_contains(
        &body,
        "deploy/aws/terraform/**",
        "path filter for terraform changes",
    );
}

#[test]
fn r3_has_both_plan_and_apply_jobs() {
    let body = read(WORKFLOW);
    assert_contains(&body, "terraform-plan:", "terraform-plan job");
    assert_contains(&body, "terraform-apply:", "terraform-apply job");
}

#[test]
fn r3b_has_preflight_job_that_gates_downstream_on_bootstrap_secrets() {
    // Per the operator-charter, the workflow MUST skip cleanly (not fail)
    // when the one-time AWS bootstrap secrets are absent. Otherwise the
    // PR check goes red on every contributor's first push to the repo,
    // blocking merges. The preflight job sets `bootstrap_ready=true|false`
    // and ALL downstream jobs gate on it via `needs.preflight.outputs.bootstrap_ready == 'true'`.
    let body = read(WORKFLOW);
    assert_contains(&body, "preflight:", "preflight job exists");
    assert_contains(
        &body,
        "bootstrap_ready",
        "preflight emits bootstrap_ready output",
    );
    assert_contains(
        &body,
        "needs.preflight.outputs.bootstrap_ready == 'true'",
        "downstream jobs gated on preflight result",
    );
    // The 3 downstream jobs (terraform-plan, guard-market-hours, terraform-apply)
    // PLUS the notify job MUST all reference the gate. Count occurrences.
    let gate_refs = body
        .matches("needs.preflight.outputs.bootstrap_ready == 'true'")
        .count();
    assert!(
        gate_refs >= 4,
        "expected at least 4 jobs gated on preflight (plan, guard, apply, notify); found {gate_refs}"
    );
}

#[test]
fn r4_uses_pinned_setup_terraform_action() {
    let body = read(WORKFLOW);
    // 2026-10-09 (stress audit RO-5/SEC-2): was `assert_contains("…@v4")`. A tag
    // can be moved by whoever controls the action's repository, and this job
    // holds production credentials, so the pin is now a commit SHA with the
    // tag kept as a comment.
    assert_pinned_to_sha_with_tag(&body, "hashicorp/setup-terraform", "v4");
    assert_contains(
        &body,
        "terraform_version: 1.9.8",
        "terraform version pinned",
    );
}

#[test]
fn r5_uses_pinned_configure_aws_credentials_action() {
    let body = read(WORKFLOW);
    // 2026-10-09: SHA form, same reason as r4.
    // 2026-12-27 (Wave 45): match major tag prefix `v6` (mirrors r4's `v4`)
    // so patch bumps on SHA-pinned v6.x.y never trip a stale patch string.
    assert_pinned_to_sha_with_tag(&body, "aws-actions/configure-aws-credentials", "v6");
}

/// Every `uses: <action>@…` line in `body` names a 40-character commit SHA
/// and carries `# <tag>` as its trailing comment; at least one such line
/// exists.
fn assert_pinned_to_sha_with_tag(body: &str, action: &str, tag: &str) {
    let lines: Vec<&str> = body
        .lines()
        .filter(|l| uses_value(l).is_some_and(|v| v.starts_with(&format!("{action}@"))))
        .collect();
    assert!(!lines.is_empty(), "{action}: no `uses:` line found");
    for line in lines {
        let value = uses_value(line).unwrap_or_default();
        assert!(
            is_full_sha_ref(value),
            "{action}: must be pinned to a 40-character commit SHA: {line:?}"
        );
        assert!(
            line.contains(&format!("# {tag}")),
            "{action}: the pin must carry `# {tag}` so a reader sees the version: {line:?}"
        );
    }
}

#[test]
fn r6_has_market_hours_guard_job() {
    let body = read(WORKFLOW);
    assert_contains(&body, "guard-market-hours:", "guard-market-hours job");
    assert_contains(&body, "02:30-10:22 UTC", "IST no-apply band comment");
    assert_contains(&body, "confirm_market_hours", "override input present");
}

#[test]
fn r7_has_sns_publish_for_success_and_failure() {
    let body = read(WORKFLOW);
    assert_contains(&body, "Notify on success", "success notify step");
    assert_contains(&body, "Notify on failure", "failure notify step");
    let publish_count = body.matches("aws sns publish").count();
    assert!(
        publish_count >= 2,
        "expected at least 2 'aws sns publish' invocations (success + failure), got {publish_count}"
    );
}

#[test]
fn r8_injects_s3_backend_bucket_via_backend_config_flag() {
    let body = read(WORKFLOW);
    assert_contains(
        &body,
        r#"-backend-config="bucket=tv-terraform-state-"#,
        "dynamic S3 backend bucket injection at terraform init time",
    );
    assert_contains(
        &body,
        r#"-backend-config="dynamodb_table=tv-terraform-locks""#,
        "DynamoDB lock table backend config",
    );
}

#[test]
fn r9_bootstrap_script_exists_and_is_executable_and_idempotent() {
    let p = repo_root().join(BOOTSTRAP_SCRIPT);
    assert!(p.exists(), "{BOOTSTRAP_SCRIPT} must exist");
    let mode = fs::metadata(&p).unwrap().permissions().mode();
    assert!(
        mode & 0o111 != 0,
        "{BOOTSTRAP_SCRIPT} must be executable (chmod +x)"
    );
    let body = read(BOOTSTRAP_SCRIPT);
    // Idempotency = each create call is gated by a head/describe check.
    assert_contains(
        &body,
        "aws s3api head-bucket",
        "S3 bucket existence check before create (idempotency)",
    );
    assert_contains(
        &body,
        "aws dynamodb describe-table",
        "DynamoDB table existence check before create (idempotency)",
    );
}

#[test]
fn r10_bootstrap_runbook_exists_and_names_oidc_cleanup() {
    let p = repo_root().join(BOOTSTRAP_RUNBOOK);
    assert!(p.exists(), "{BOOTSTRAP_RUNBOOK} must exist");
    let body = read(BOOTSTRAP_RUNBOOK);
    assert_contains(
        &body,
        "AWS_TERRAFORM_ROLE_ARN",
        "post-bootstrap OIDC migration step (charter §C security hardening)",
    );
    assert_contains(
        &body,
        "Delete the access key",
        "explicit access-key cleanup step",
    );
    assert_contains(&body, "40 seconds", "honest envelope total time");
}

// ─────────────────────────────────────────────────────────────────
// PR #772 — deploy-aws.yml auto-trigger + preflight ratchets
// ─────────────────────────────────────────────────────────────────
//
// Per the 5-PR roadmap, deploy-aws.yml must auto-fire on push to main
// with Rust-relevant paths, AND skip cleanly when AWS bootstrap secrets
// are absent (same pattern as terraform-apply.yml). Tests below pin
// that contract.

#[test]
fn r11_deploy_aws_has_push_to_main_trigger_with_rust_paths() {
    let body = read(DEPLOY_AWS_WORKFLOW);
    // The original workflow only triggered on tag push + workflow_dispatch.
    // PR #772 added push to main with path filters so any merge to main
    // touching Rust code auto-deploys (outside market hours).
    assert_contains(&body, "branches: [main]", "main branch push trigger");
    assert_contains(&body, "'crates/**'", "Rust source path filter");
    assert_contains(&body, "'Cargo.toml'", "Cargo manifest path filter");
    assert_contains(&body, "'Cargo.lock'", "Cargo.lock path filter");
    assert_contains(
        &body,
        "'deploy/systemd/**'",
        "systemd unit path filter (binary integration)",
    );
    // Existing triggers must still be present
    assert_contains(&body, "'v*.*.*'", "existing tag trigger preserved");
    assert_contains(
        &body,
        "workflow_dispatch:",
        "existing manual dispatch preserved",
    );
}

#[test]
fn r12_deploy_aws_has_preflight_gate() {
    let body = read(DEPLOY_AWS_WORKFLOW);
    // Mirrors the terraform-apply.yml preflight pattern — gates downstream
    // jobs on bootstrap secret presence so pre-bootstrap PRs don't go red.
    assert_contains(&body, "preflight:", "deploy-aws preflight job");
    assert_contains(
        &body,
        "bootstrap_ready",
        "deploy-aws preflight emits bootstrap_ready",
    );
    // build, guard_market_hours, deploy must all gate on preflight
    let gate_refs = body
        .matches("needs.preflight.outputs.bootstrap_ready == 'true'")
        .count();
    assert!(
        gate_refs >= 3,
        "expected at least 3 jobs gated on preflight (build, guard, deploy); found {gate_refs}"
    );
}

#[test]
fn r13_deploy_aws_header_documents_push_trigger() {
    let body = read(DEPLOY_AWS_WORKFLOW);
    // The header comment must list all 3 triggers so future readers
    // can grep the file without needing to parse the YAML.
    assert_contains(
        &body,
        "Push to main with Rust",
        "header documents push-to-main trigger",
    );
    assert_contains(
        &body,
        "guard_market_hours",
        "header documents market-hours safety net",
    );
    assert_contains(&body, "preflight job", "header documents preflight gate");
}

// ─────────────────────────────────────────────────────────────────
// PR #773 — aws-one-shot-bootstrap.sh ratchets (Mac-side automation)
// ─────────────────────────────────────────────────────────────────
//
// The one-shot script collapses the 5-screen GitHub UI dance into a
// single command run from the operator's Mac. Tests below pin the
// contract so a future refactor can't silently break the automation.

#[test]
fn r14_one_shot_script_exists_and_is_executable() {
    let p = repo_root().join(ONE_SHOT_SCRIPT);
    assert!(p.exists(), "{ONE_SHOT_SCRIPT} must exist");
    let mode = fs::metadata(&p).unwrap().permissions().mode();
    assert!(
        mode & 0o111 != 0,
        "{ONE_SHOT_SCRIPT} must be executable (chmod +x)"
    );
}

#[test]
fn r15_one_shot_script_verifies_prereqs_and_aws_auth() {
    let body = read(ONE_SHOT_SCRIPT);
    // Pre-flight checks ensure the script never half-runs with bad inputs.
    assert_contains(&body, "require_cli aws", "aws CLI prereq check");
    assert_contains(&body, "require_cli gh", "gh CLI prereq check");
    assert_contains(&body, "aws sts get-caller-identity", "AWS auth probe");
    assert_contains(&body, "gh auth status", "GitHub auth probe");
    assert_contains(
        &body,
        "aws configure get aws_access_key_id",
        "reads key from ~/.aws/credentials (no prompts, no manual paste)",
    );
}

#[test]
fn r16_one_shot_script_sets_required_github_secrets() {
    let body = read(ONE_SHOT_SCRIPT);
    assert_contains(
        &body,
        "gh secret set AWS_ACCESS_KEY_ID",
        "pushes AWS_ACCESS_KEY_ID to GitHub Secrets",
    );
    assert_contains(
        &body,
        "gh secret set AWS_SECRET_ACCESS_KEY",
        "pushes AWS_SECRET_ACCESS_KEY to GitHub Secrets",
    );
    assert_contains(
        &body,
        r#"gh workflow run "${WORKFLOW_FILE}""#,
        "triggers the terraform-apply workflow",
    );
    assert_contains(&body, "gh run watch", "tails the run live");
}

#[test]
fn r17_one_shot_script_has_oidc_upgrade_mode() {
    let body = read(ONE_SHOT_SCRIPT);
    // Charter §C "100% security hardening" requires migrating off
    // long-lived keys within the first deploy week. The script must
    // automate this — operator runs `--upgrade-to-oidc` once.
    assert_contains(
        &body,
        "--upgrade-to-oidc",
        "OIDC migration mode is documented",
    );
    assert_contains(
        &body,
        "do_upgrade_to_oidc",
        "OIDC migration function exists",
    );
    assert_contains(
        &body,
        "AWS_TERRAFORM_ROLE_ARN",
        "sets the OIDC role ARN secret",
    );
    assert_contains(
        &body,
        "aws iam delete-access-key",
        "deletes the bootstrap keys",
    );
    assert_contains(
        &body,
        "gh secret delete AWS_ACCESS_KEY_ID",
        "removes the long-lived key from GitHub",
    );
}

#[test]
fn r18_one_shot_script_redacts_secret_values_from_logs() {
    let body = read(ONE_SHOT_SCRIPT);
    // Per charter + rust-code.md: secret VALUES must never be logged.
    // The script logs first-4-and-last-4 of the access key ID (safe —
    // public information) and the byte length of the secret (also safe).
    // It must NEVER `echo` or `log` the full secret value.
    assert_contains(
        &body,
        r#"(value hidden)"#,
        "secret access key value is hidden in log output",
    );
    assert_contains(
        &body,
        r#"printf '%s' "${AWS_SK_VAL}" | gh secret set"#,
        "secret value piped via printf to avoid argv exposure",
    );
    // Hard guard: no `echo "$AWS_SK_VAL` or `log "$AWS_SK_VAL` patterns
    // anywhere in the script that would print the raw secret. The
    // variable name is intentionally abbreviated so the case-insensitive
    // pre-commit secret scanner does not false-positive this file.
    assert!(
        !body.contains(r#"echo "${AWS_SK_VAL}""#),
        "MUST NOT echo the raw secret value"
    );
    assert!(
        !body.contains(r#"log "${AWS_SK_VAL}""#),
        "MUST NOT log the raw secret value"
    );
}

#[test]
fn r19_bootstrap_runbook_documents_one_shot_script_as_recommended_path() {
    // The 5-step manual procedure in BOOTSTRAP-ONE-TIME.md must point
    // at the new one-shot script as the recommended automation entry
    // point. The manual procedure stays as a fallback for operators
    // who don't have `gh` CLI configured.
    let body = read(BOOTSTRAP_RUNBOOK);
    assert_contains(
        &body,
        "aws-one-shot-bootstrap.sh",
        "runbook recommends the one-shot script as the automated path",
    );
}

// ---------------------------------------------------------------------------
// CI test-matrix gate (2026-06-02) — the PR `test` matrix MUST run the full
// per-crate suite (unit + integration), NOT just `--lib`. A `--lib`-only gate
// let integration targets rot silently until the post-merge Coverage & Perf
// job, which sat chronically RED for days (#988). Ratchet so it can't regress.
// ---------------------------------------------------------------------------

const CI_WORKFLOW: &str = ".github/workflows/ci.yml";

#[test]
fn r17_ci_test_matrix_runs_integration_tests_not_just_lib() {
    let ci = read(CI_WORKFLOW);
    // The per-crate nextest run line must exist...
    assert_contains(
        &ci,
        "cargo nextest run -p tickvault-${{ matrix.crate }}",
        "ci.yml test matrix",
    );
    // ...and it must NOT restrict to `--lib` (which would skip the
    // integration targets and let them rot — the #988 root cause).
    assert!(
        !ci.contains(
            "cargo nextest run -p tickvault-${{ matrix.crate }} ${{ matrix.features }} --lib"
        ),
        "ci.yml test matrix MUST NOT use `--lib` — that skips integration tests \
         in crates/*/tests/ and lets them rot silently until the post-merge \
         Coverage & Perf job (#988 root cause). Run the full per-crate suite."
    );
}

/// Audit PR36a (2026-09-27): the operator console key was published to the
/// alerts topic as `${URL}#key=${KEY}`, and that topic also delivers to email
/// and SMS, so the key sat in plaintext mail and text history. `add-mask`
/// only hides the Actions log. No workflow may put the key, or a `#key=`
/// link, into any published message, and the portal step must not read the
/// stored key at all.
#[test]
fn r20_no_workflow_publishes_the_operator_key() {
    let dir = repo_root().join(".github/workflows");
    let mut scanned = 0usize;
    for entry in fs::read_dir(&dir).expect("workflows dir readable") {
        let path = entry.expect("dir entry").path();
        let is_yaml = matches!(
            path.extension().and_then(|e| e.to_str()),
            Some("yml") | Some("yaml")
        );
        if !is_yaml {
            continue;
        }
        scanned += 1;
        let body = fs::read_to_string(&path).expect("workflow readable");
        let name = path.display();
        assert!(
            !body.contains("#key="),
            "{name}: builds a #key= link; the operator key must never be sent (audit PR36a)"
        );
        let hits = published_message_key_leaks(&body);
        assert!(
            hits.is_empty(),
            "{name}: published-message secret references: {hits:?}"
        );
    }
    assert!(scanned > 0, "no workflow files scanned");
    assert!(
        secret_holding_vars(&read(WORKFLOW)).contains(&"TOK".to_string()),
        "the alias scan must find the real control-secret reader, not pass vacuously"
    );

    let body = read(WORKFLOW);
    let start = body
        .find("- name: Send the operator-portal link to Telegram")
        .expect("portal link step present");
    let rest = &body[start + 1..];
    let step = &rest[..rest.find("\n      - name:").unwrap_or(rest.len())];
    assert!(
        !step.contains("--with-decryption"),
        "the portal step must not read the stored operator key"
    );
    assert_contains(
        step,
        "The key is never sent in a message.",
        "portal message tells the operator where the key is instead",
    );
    assert_contains(
        step,
        r#"PORTAL_ATTRIBUTES: '{"TickvaultEntry":{"DataType":"String","StringValue":"operator-portal"}}'"#,
        "the private Telegram bot button needs the publisher's explicit portal marker",
    );
    assert_contains(
        step,
        "tap Open Tickvault",
        "the portal announcement names its private-chat button",
    );
    let publish = step
        .find("set -e\n          MESSAGE_ID=$(aws sns publish")
        .expect("SNS rejection must stop the step");
    let markup = step
        .find(r#"--message-attributes "$PORTAL_ATTRIBUTES" --query MessageId --output text)"#)
        .expect("publish must request the SNS receipt and attach the typed marker");
    let valid_id = step
        .find(r#"[[ "$MESSAGE_ID" =~ ^[[:xdigit:]]{8}(-[[:xdigit:]]{4}){3}-[[:xdigit:]]{12}$ ]]"#)
        .expect("missing or malformed receipt must fail");
    let accepted = step
        .find("echo \"SNS accepted")
        .expect("success should name SNS acceptance");
    assert!(publish < markup && markup < valid_id && valid_id < accepted);
    // Rotation (owner chose "Rotate after fix", 2026-09-27): only the exact
    // word "rotate" overwrites the stored key, and a failed overwrite fails
    // the step instead of reporting success.
    assert_contains(step, "rotate_console_key", "rotation is a manual input");
    assert_contains(
        step,
        "[ \"$ROTATE_CONSOLE_KEY\" = \"rotate\" ]",
        "rotation needs the exact word",
    );
    assert_contains(step, "--overwrite", "rotation replaces the stored key");
    assert_contains(
        step,
        "console key rotation FAILED",
        "a failed rotation is loud",
    );
    // Security review (PR36a): the first-time save and the key itself are
    // checked too, so neither an empty key nor a failed save is reported as
    // a live portal.
    assert_contains(
        step,
        "[ ${#KEY} -ne 40 ]",
        "a key is stored only after its length is checked",
    );
    assert_contains(
        step,
        "console key generation FAILED",
        "an empty or short key is loud",
    );
    assert_contains(
        step,
        "console key creation FAILED",
        "a failed first-time save is loud",
    );
    assert_contains(
        step,
        "could not read the stored key; the old key is still in place",
        "a rotation that fell into the create branch is not reported as done",
    );
    let rotate_input = body
        .find("      rotate_console_key:")
        .expect("rotate_console_key dispatch input declared");
    assert!(
        body[rotate_input..].contains("default: ''"),
        "rotation defaults to off"
    );
}

/// 2026-12-24: `allow_write` off was only a sentence in the prompt; the token
/// kept push and workflow-dispatch rights. It now picks a job whose token has
/// neither.
#[test]
fn test_regression_mobile_command_without_write_gets_a_read_only_token() {
    let wf = read(".github/workflows/claude-mobile-command.yml");
    assert_contains(&wf, "\npermissions: {}\n", "no token by default");
    let (_, jobs) = wf.split_once("\njobs:\n").expect("jobs present");
    let (read_only, write) = jobs
        .split_once("\n  execute:\n")
        .expect("read-only job, then the write job");
    assert_contains(
        read_only,
        "  execute_read_only:\n",
        "the first job is read-only",
    );
    assert_contains(
        read_only,
        "\n    if: ${{ !inputs.allow_write }}\n",
        "runs when writes are off",
    );
    assert_contains(
        write,
        "\n    if: ${{ inputs.allow_write }}\n",
        "runs only when writes are on",
    );
    let granted: Vec<&str> = read_only
        .lines()
        .map(str::trim)
        .filter(|l| l.contains(": write"))
        .collect();
    assert_eq!(
        granted,
        ["issues: write   # answers and clarification issues"]
    );
    assert!(!read_only.contains("id-token"));
    for job in [read_only, write] {
        assert_contains(job, "prompt: ${{ env.MOBILE_PROMPT }}", "one shared prompt");
    }
}

/// 2026-12-24: a shared concurrency group kept only the newest waiting run, and
/// a bot merge fires no push run, so both lost the merge's mutation run.
#[test]
fn test_regression_every_merge_gets_its_own_mutation_run() {
    let wf = read(MUTATION_WORKFLOW);
    let changed = "(github.event_name == 'push' || inputs.changed_lines_only)";
    assert_contains(
        &wf,
        &format!("group: mutation-${{{{ {changed} && github.sha || 'sweep' }}}}"),
        "one group per commit, and one for the full sweep",
    );
    assert_contains(
        &wf,
        "if [ \"$CHANGED_LINES_ONLY\" = \"true\" ]; then",
        "a catch-up dispatch takes the changed-lines path, not the full sweep",
    );
    assert_contains(
        &wf,
        "CHANGED_LINES_ONLY: ${{ github.event_name == 'push' || inputs.changed_lines_only }}",
        "the script reads the same condition as the shard count",
    );
    let catchup = read(".github/workflows/postmerge-catchup.yml");
    for needle in [
        "terraform-apply.yml mutation.yml; do",
        "if [ \"${wf}\" = \"mutation.yml\" ] && [ \"${mut_touched}\" -eq 0 ]; then",
        "if [ \"$wf\" = mutation.yml ]; then dispatch_inputs=(-f changed_lines_only=true); fi",
        "grep -cE '^crates/(core|trading|common)/.*\\.rs$'",
    ] {
        assert_contains(&catchup, needle, "catch-up dispatches the mutation lane");
    }
}

/// 2026-12-24: a job killed at its time limit ends as cancelled, so an
/// `if: failure()` issue step never runs, and mutation and bench file none.
#[test]
fn test_regression_scheduled_lanes_that_end_red_open_an_issue() {
    let wf = read(".github/workflows/dep-freshness-nightly.yml");
    let (_, job) = wf
        .split_once("\n  report_red_lanes:\n")
        .expect("report job present");
    for lane in [
        "mutation",
        "bench",
        "full-test-nightly",
        "chaos-nightly",
        "fuzz",
        "safety",
        "security-audit",
        "secret-scan",
    ] {
        assert_contains(job, &format!(" {lane}"), "every scheduled lane is read");
        let file = read(&format!(".github/workflows/{lane}.yml"));
        assert_contains(&file, "\n  schedule:\n", "the lane is scheduled");
    }
    assert_contains(
        job,
        "(ne .conclusion \"success\")",
        "any end but success counts, a timeout included",
    );
    assert_contains(job, "issues: write", "the job may open an issue");
    assert!(
        !job.contains("    needs:"),
        "a failed dependency scan must not hide a red lane"
    );
}

/// Audit PR36b (2026-09-27): a manual deploy could be started from any
/// branch and reach the prod environment, shipping a commit that never
/// passed All Green. The deploy workflow's preflight refuses a manual run
/// that is not on main or whose commit has no successful All Green (its own,
/// or the head of the pull request squash-merged as it), fail-closed on any
/// API error, and reports whether the prod environment has a
/// deployment-branch rule (the barrier a branch cannot delete).
#[test]
fn r21_manual_deploy_needs_main_and_all_green() {
    let body = read(DEPLOY_AWS_WORKFLOW);
    let start = body
        .find("- name: Refuse a manual or tag deploy of a commit that did not pass All Green")
        .expect("manual-deploy gate step present");
    let pre = &body[..start];
    assert!(
        pre.rfind("\n  preflight:") > pre.rfind("\n  build:"),
        "the gate sits in the preflight job, before the build"
    );
    let rest = &body[start + 1..];
    let step = &rest[..rest.find("\n      - name:").unwrap_or(rest.len())];
    assert_contains(
        step,
        "if: github.event_name == 'workflow_dispatch'",
        "the gate runs on every manual run",
    );
    assert_contains(
        step,
        "[ \"$RUN_REF\" != \"refs/heads/main\" ]",
        "only main can be deployed by hand",
    );
    // Audit PR36c (2026-10-03): a pushed v*.*.* tag runs the same gate, and
    // its commit must already be on main.
    assert_contains(
        step,
        "if: github.event_name == 'workflow_dispatch' || startsWith(github.ref, 'refs/tags/')",
        "the gate runs on every manual run AND every tag run",
    );
    assert_contains(
        step,
        "compare/main...${RUN_SHA}",
        "a tag's commit is compared with main",
    );
    assert_contains(
        step,
        "identical|behind)",
        "only a commit already on main (main's head or an ancestor) passes",
    );
    assert_contains(step, "check_name=All%20Green", "reads the All Green check");
    assert_contains(
        step,
        ".app.slug == \"github-actions\"",
        "only an All Green posted by GitHub Actions counts",
    );
    assert_contains(
        step,
        ".merge_commit_sha == \\\"${RUN_SHA}\\\"",
        "the pull request must be the one merged as this commit",
    );
    assert_contains(step, "could not read", "an API failure refuses the deploy");
    assert!(
        !step.contains("continue-on-error"),
        "the gate must be able to fail the run"
    );
    let job = &body[pre.rfind("\n  preflight:").expect("preflight job")..];
    let job = &job[..job.find("\n  build:").expect("build job after preflight")];
    assert_contains(job, "checks: read", "preflight may read check runs");
    assert_contains(
        job,
        "pull-requests: read",
        "preflight may read pull requests",
    );
    assert_contains(
        job,
        "- name: Report whether the prod environment is limited to main",
        "the prod environment's branch rule is reported on every run",
    );
    assert_contains(
        job,
        "prod environment accepts runs from ANY branch",
        "a missing branch rule is a visible warning",
    );
}

// ---------------------------------------------------------------------------
// Mutation lane (audit H2, 2026-10-06). The weekly full sweep is ~18-hour
// class and the job was capped at 60 minutes, so it could never finish. The
// sweep is sharded and each shard gets GitHub's long job timeout; a push run
// mutates only the changed lines.
// ---------------------------------------------------------------------------

const MUTATION_WORKFLOW: &str = ".github/workflows/mutation.yml";

#[test]
fn mutation_weekly_sweep_is_sharded_with_a_timeout_it_can_finish_in() {
    let wf = read(MUTATION_WORKFLOW);
    assert_contains(
        &wf,
        &format!(
            "fromJSON('[{}]')",
            (0..96)
                .map(|k| k.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ),
        "mutation sweep shard matrix",
    );
    assert_contains(
        &wf,
        "fromJSON('[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]')",
        "mutation push/changed-lines 16-shard matrix",
    );
    assert_contains(
        &wf,
        "MUTATION_SHARDS: ${{ (github.event_name == 'push' || inputs.changed_lines_only) && 16 || 96 }}",
        "mutation shard count matches the matrix",
    );
    assert_contains(
        &wf,
        "CARGO_PROFILE_DEV_DEBUG: \"0\"",
        "mutation builds drop DWARF debug info to fit within shard timeout",
    );
    assert_contains(
        &wf,
        "--test-tool=nextest",
        "cargo mutants runs tests through nextest",
    );
    assert_contains(
        &wf,
        "--shard \"${{ matrix.shard }}/${MUTATION_SHARDS}\"",
        "cargo mutants runs one shard per job",
    );
    assert_contains(
        &wf,
        "timeout-minutes: ${{ (github.event_name == 'push' || inputs.changed_lines_only) && 90 || 350 }}",
        "scheduled shards get the long timeout",
    );
    assert_contains(
        &wf,
        "fail-fast: false",
        "one shard's result never cancels the others",
    );
    assert_contains(
        &wf,
        "max-parallel: 14",
        "the sweep leaves runners free for pull requests",
    );
    assert_contains(
        &wf,
        "name: mutation-results-shard-${{ matrix.shard }}",
        "each shard uploads its own results",
    );
    assert!(
        !wf.contains("    timeout-minutes: 60\n"),
        "a flat 60-minute cap on the mutation job is back; the weekly sweep cannot finish in it"
    );
}

#[test]
fn mutation_push_run_mutates_only_the_changed_lines() {
    let wf = read(MUTATION_WORKFLOW);
    for (needle, label) in [
        (
            "git diff \"$before\" HEAD -- crates/core crates/trading crates/common > mutants.diff",
            "push run diff is limited to the critical crates",
        ),
        (
            "echo \"in_diff=--in-diff mutants.diff\" >> \"$GITHUB_OUTPUT\"",
            "push run passes the diff to cargo mutants",
        ),
        (
            "${{ steps.changed.outputs.in_diff }}",
            "cargo mutants receives the in-diff argument",
        ),
        (
            "--in-place",
            "the unmutated baseline keeps .git (2026-10-04)",
        ),
    ] {
        assert!(
            wf.contains(needle),
            "{label}: expected to contain {needle:?}"
        );
    }
}

/// The weekly memory and thread checks need hours. A 45-minute limit set on
/// 2026-12-19 cancelled both sanitizer jobs in their next run, so they checked
/// nothing. Each limit must stay above the longest green run seen before that.
#[test]
fn weekly_sanitizer_jobs_have_a_timeout_they_can_finish_in() {
    let wf = read(".github/workflows/safety.yml");
    for (job, longest_green_run) in [
        ("cargo-careful test", 42),
        ("AddressSanitizer", 131),
        ("ThreadSanitizer", 174),
    ] {
        let minutes: u32 = wf
            .split(&format!("\n    name: \"{job}\"\n"))
            .nth(1)
            .and_then(|body| body.split("\n    timeout-minutes: ").nth(1))
            .and_then(|rest| rest.lines().next())
            .and_then(|value| value.trim().parse().ok())
            .unwrap_or_else(|| panic!("{job}: no timeout-minutes found"));
        assert!(
            (longest_green_run + 20..=360).contains(&minutes),
            "{job}: {minutes} minutes, but a green run has taken {longest_green_run}"
        );
    }
}

/// The frame log also runs on a Mac, and nothing tested it there until
/// 2026-12-24. Every filter of the macOS job must still match a test, or the
/// job would pass by running nothing.
#[test]
fn weekly_macos_job_runs_the_frame_log_tests() {
    let wf = read(".github/workflows/safety.yml");
    let job = wf
        .split("\n  wal-on-mac:\n")
        .nth(1)
        .expect("macOS job present");
    assert!(job.contains("runs-on: macos-"));
    let command = job
        .lines()
        .find_map(|l| {
            l.trim()
                .strip_prefix("run: cargo test -p tickvault-storage --lib ")
        })
        .expect("the macOS job runs the storage tests");
    let (targets, filters) = command.split_once(" -- ").expect("test filters");
    let mut sources = vec![
        read("crates/storage/src/ws_frame_spill.rs"),
        read("crates/storage/src/disk_health_watcher.rs"),
    ];
    let files: Vec<&str> = targets
        .split_whitespace()
        .filter(|word| *word != "--test")
        .collect();
    assert_eq!(
        files,
        ["chaos_wal_real_sigkill", "chaos_ws_frame_wal_replay"]
    );
    for file in files {
        sources.push(read(&format!("crates/storage/tests/{file}.rs")));
    }
    for filter in filters.split_whitespace() {
        assert!(
            sources.iter().any(|source| source
                .lines()
                .any(|l| l.trim_start().starts_with("fn ") && l.contains(filter))),
            "the macOS job's filter `{filter}` matches no test any more"
        );
    }
}

// ---------------------------------------------------------------------------
// cargo-careful runner disk (2026-10-06, the issue #1836 class). The weekly
// run and its re-run died linking with "Free space left: 0 MB" and an lld
// "Bus error". The job now carries the sanitizer jobs' three disk measures.
// ---------------------------------------------------------------------------

#[test]
fn careful_job_frees_runner_disk_and_drops_dependency_debug_info() {
    let wf = read(".github/workflows/safety.yml");
    let start = wf.find("\n  careful:\n").expect("careful job present");
    let end = wf[start..]
        .find("\n  sanitizer-asan:\n")
        .map(|i| start + i)
        .expect("asan job follows careful");
    let job = &wf[start..end];
    for (needle, label) in [
        (
            "Free runner disk space",
            "frees the preinstalled toolchains",
        ),
        (
            "sudo rm -rf /usr/share/dotnet",
            "the cleanup actually removes something",
        ),
        (
            "CARGO_PROFILE_DEV_DEBUG: line-tables-only",
            "line tables for our crates",
        ),
        (
            "CARGO_RESOLVER_FEATURE_UNIFICATION: workspace",
            "one feature set for every -p",
        ),
        (
            "Report runner disk (issue 1836)",
            "df after the build either way",
        ),
    ] {
        assert!(
            job.contains(needle),
            "careful job {label}: expected {needle:?}"
        );
    }
    let no_dep_debug = job
        .matches("--config 'profile.dev.package.\"*\".debug=false'")
        .count();
    assert_eq!(
        no_dep_debug, 2,
        "both careful cargo calls (build and test) must drop dependency debug info, else the test step relinks with full debug info"
    );
}

// ---------------------------------------------------------------------------
// Nightly full-workspace run (2026-10-11). The 2026-10-10 run had 3.25 GB
// free, below the seal spill's 4 GiB free-disk floor, so storage tests failed;
// then `gh issue create` failed because its labels did not exist, so the
// failure opened no issue.
// ---------------------------------------------------------------------------

#[test]
fn nightly_frees_disk_before_checkout_and_creates_its_issue_labels() {
    let wf = read(".github/workflows/full-test-nightly.yml");
    let free = wf
        .find("Free runner disk space")
        .expect("nightly frees the preinstalled toolchains");
    let checkout = wf.find("- name: Checkout").expect("checkout step present");
    assert!(
        free < checkout,
        "disk is freed before the checkout and build"
    );
    assert!(
        wf.contains("sudo rm -rf /usr/share/dotnet"),
        "the cleanup actually removes something"
    );
    for label in ["nightly-regression", "auto-triage"] {
        let create = wf
            .find(&format!("gh label create {label} --force"))
            .unwrap_or_else(|| panic!("label {label} is created before use"));
        let issue = wf.find("gh issue create").expect("issue step present");
        assert!(create < issue, "label {label} exists before the issue");
    }
}

/// 2026-11-06 (PR CI, CI-1/CI-2): eight nights failed on "No space left on
/// device" while linking test binaries with full debug info, the aarch64
/// runner was shut down mid-compile, and each failure opened a NEW issue
/// that never named the failing test.
#[test]
fn nightly_builds_without_debug_info_and_keeps_one_issue() {
    let wf = read(".github/workflows/full-test-nightly.yml");
    for var in [
        "CARGO_PROFILE_DEV_DEBUG: \"0\"",
        "CARGO_PROFILE_TEST_DEBUG: \"0\"",
    ] {
        assert_eq!(
            wf.matches(var).count(),
            2,
            "both nightly jobs (x86 and aarch64) set {var}"
        );
    }
    assert_eq!(
        wf.matches("trap 'echo \"=== df -h after the build ===\"; df -h /' EXIT")
            .count(),
        2,
        "both test steps print free disk after the build, even when it fails"
    );
    assert!(
        !wf.contains("run: cargo check"),
        "the duplicate check step is gone (cargo test builds the same targets)"
    );
    assert!(
        wf.contains("grep -m 60 -E 'FAILED|panicked|error\\[|No space left'"),
        "the issue body leads with the lines that name the failure"
    );
    let search = wf
        .find("in:title \"nightly regression: full-workspace\"")
        .expect("the x86 job looks for its open issue first");
    let comment = wf
        .find("gh issue comment \"$num\"")
        .expect("an open issue is commented on");
    let create = wf
        .find("--title \"nightly regression: full-workspace tests failing\"")
        .expect("one fixed title, no commit in it");
    assert!(
        search < comment && comment < create,
        "search, then comment, then create only when none is open"
    );
    assert!(
        !wf.contains("full-workspace test failed @"),
        "no per-commit title: each night would open a new issue"
    );
}

// ---------------------------------------------------------------------------
// Stress audit 2026-10-09: RO-5/SEC-2 (action pins), OPS-2 (reset-failed),
// RO-1 (no market-data deletion in a workflow).
// ---------------------------------------------------------------------------

/// Every workflow file under `.github/workflows/`, as `(path, text)`.
fn workflow_files() -> Vec<(String, String)> {
    let dir = repo_root().join(".github/workflows");
    let mut out: Vec<(String, String)> = fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("read_dir {} failed: {e}", dir.display()))
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "yml" || x == "yaml"))
        .map(|p| {
            let rel = format!(
                ".github/workflows/{}",
                p.file_name().unwrap_or_default().to_string_lossy()
            );
            let text = fs::read_to_string(&p).unwrap_or_else(|e| panic!("read {rel}: {e}"));
            (rel, text)
        })
        .collect();
    out.sort();
    out
}

/// The value of a `uses:` key on this line (`- uses: x` or `uses: x`), with
/// quotes and any trailing ` # comment` removed. `None` for every other line,
/// comment lines included.
fn uses_value(line: &str) -> Option<&str> {
    let t = line.trim_start();
    if t.starts_with('#') {
        return None;
    }
    let t = t.strip_prefix("- ").map_or(t, str::trim_start);
    let v = t.strip_prefix("uses:")?.trim();
    let v = v.split(" #").next().unwrap_or(v).trim();
    Some(v.trim_matches(|c| c == '"' || c == '\''))
}

/// `owner/repo[/path]@<40 lowercase hex>`.
fn is_full_sha_ref(value: &str) -> bool {
    let Some((name, git_ref)) = value.rsplit_once('@') else {
        return false;
    };
    !name.is_empty()
        && git_ref.len() == 40
        && git_ref
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Remote actions still allowed on a tag or branch, as `action@ref`.
///
/// SHRINK-ONLY: entries may be removed, never added, and
/// [`UNPINNED_ACTION_CEILING`] may only be lowered. Empty since 2026-10-09:
/// every remote action resolved to a commit with `git ls-remote`.
const UNPINNED_ACTION_ALLOWLIST: &[&str] = &[];

/// Upper bound on [`UNPINNED_ACTION_ALLOWLIST`]. May only go down.
const UNPINNED_ACTION_CEILING: usize = 0;

/// The `uses:` lines across `files` that name a remote action by anything
/// other than a full commit SHA (a `docker://` image needs an `@sha256:`
/// digest), minus the allowlist. Local `./` actions are ours and exempt.
fn unpinned_action_lines(files: &[(String, String)], allow: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    for (path, text) in files {
        for (i, line) in text.lines().enumerate() {
            let Some(v) = uses_value(line) else {
                continue;
            };
            if v.starts_with("./") || allow.contains(&v) {
                continue;
            }
            let pinned = match v.strip_prefix("docker://") {
                Some(image) => image.contains("@sha256:"),
                None => is_full_sha_ref(v),
            };
            if !pinned {
                out.push(format!("{path}:{}: {v}", i + 1));
            }
        }
    }
    out
}

// Regression: 2026-10-09 — actions holding production credentials (AWS keys,
// the GitHub token) were pinned to movable tags, so whoever could move the
// tag could run code with those credentials.
#[test]
#[allow(clippy::absurd_extreme_comparisons)] // APPROVED: the ceiling is 0 today, so `len() <= CEILING` reads as `is_empty()`; it is written against the constant so the check follows the ceiling it names.
fn test_regression_every_remote_action_is_pinned_to_a_commit_sha() {
    assert!(
        UNPINNED_ACTION_ALLOWLIST.len() <= UNPINNED_ACTION_CEILING,
        "the unpinned-action allowlist may only shrink"
    );
    let files = workflow_files();
    assert!(files.len() > 5, "found only {} workflows", files.len());
    let used: usize = files
        .iter()
        .map(|(_, t)| t.lines().filter(|l| uses_value(l).is_some()).count())
        .sum();
    assert!(
        used > 50,
        "found only {used} `uses:` lines; the scan is broken"
    );
    let bad = unpinned_action_lines(&files, UNPINNED_ACTION_ALLOWLIST);
    assert!(
        bad.is_empty(),
        "remote actions must be pinned to a 40-character commit SHA with the tag as \
         a trailing comment (resolve it with `git ls-remote <repo> refs/tags/<tag>` \
         and use the peeled `^{{}}` commit for an annotated tag):\n{}",
        bad.join("\n")
    );
    for entry in UNPINNED_ACTION_ALLOWLIST {
        assert!(
            files
                .iter()
                .any(|(_, t)| t.lines().any(|l| uses_value(l) == Some(*entry))),
            "allowlist entry {entry} is no longer used: remove it"
        );
    }
}

#[test]
fn unpinned_action_scan_bites() {
    let wf = |t: &str| vec![("w.yml".to_string(), t.to_string())];
    let sha = "3d3c42e5aac5ba805825da76410c181273ba90b1";
    assert_eq!(
        unpinned_action_lines(&wf("      - uses: actions/checkout@v7\n"), &[]).len(),
        1
    );
    assert_eq!(
        unpinned_action_lines(&wf("        uses: \"a/b@main\"  # note\n"), &[]).len(),
        1
    );
    assert_eq!(
        unpinned_action_lines(&wf("        uses: a/b@3d3c42e5aac5\n"), &[]).len(),
        1,
        "a short SHA is not a pin"
    );
    assert_eq!(
        unpinned_action_lines(&wf("        uses: docker://alpine:3\n"), &[]).len(),
        1
    );
    assert!(
        unpinned_action_lines(
            &wf(&format!(
                "      - uses: actions/checkout@{sha} # v7.0.1\n        uses: ./local\n      # uses: x/y@v1\n"
            )),
            &[]
        )
        .is_empty()
    );
    assert!(unpinned_action_lines(&wf("  uses: a/b@v1\n"), &["a/b@v1"]).is_empty());
}

// Regression: 2026-10-09 — the normal deploy swap restarted the app without
// `systemctl reset-failed` first, so a unit that had crash-looped into its
// start limit refused the restart and the FIX could not be deployed; the
// rollback then reinstalled the crashing binary.
#[test]
fn test_regression_deploy_swap_resets_a_failed_unit_before_restarting() {
    let wf = read(DEPLOY_AWS_WORKFLOW);
    let lines: Vec<&str> = wf.lines().collect();
    let restart = lines
        .iter()
        .position(|l| {
            !l.trim_start().starts_with('#')
                && l.contains("\"systemctl restart tickvault --no-block")
        })
        .expect("deploy-aws.yml must restart the app with --no-block");
    let from = restart.saturating_sub(DEPLOY_RESET_FAILED_WINDOW_LINES);
    let reset = lines[from..restart].iter().any(|l| {
        !l.trim_start().starts_with('#') && l.contains("systemctl reset-failed tickvault")
    });
    assert!(
        reset,
        "deploy-aws.yml must run `systemctl reset-failed tickvault` in the {} SSM \
         command(s) before `systemctl restart tickvault --no-block`",
        DEPLOY_RESET_FAILED_WINDOW_LINES
    );
}

// Regression: 2026-10-09 — the same missing `reset-failed` sat on the two
// other workflow paths that restart the app (the instance downsize and the
// operator restart / IP-change buttons in aws-control). A crash-locked unit
// refused each of those restarts too.
#[test]
fn test_regression_every_workflow_restart_resets_a_failed_unit_first() {
    let mut missing = Vec::new();
    let mut restarts = 0usize;
    for (rel, text) in workflow_files() {
        let lines: Vec<&str> = text.lines().collect();
        for (i, line) in lines.iter().enumerate() {
            if line.trim_start().starts_with('#') {
                continue;
            }
            // The app unit only: `tickvault-host-tuning` is a different unit.
            let Some(at) = line
                .match_indices("systemctl restart tickvault")
                .find_map(|(at, m)| {
                    let next = line[at + m.len()..].chars().next();
                    (!next.is_some_and(|c| c == '-' || c.is_ascii_alphanumeric())).then_some(at)
                })
            else {
                continue;
            };
            restarts += 1;
            let same_line = line[..at].contains("systemctl reset-failed tickvault");
            let from = i.saturating_sub(DEPLOY_RESET_FAILED_WINDOW_LINES);
            let before = lines[from..i].iter().any(|l| {
                !l.trim_start().starts_with('#') && l.contains("systemctl reset-failed tickvault")
            });
            if !same_line && !before {
                missing.push(format!("{rel}:{}", i + 1));
            }
        }
    }
    assert!(
        restarts >= WORKFLOW_APP_RESTART_FLOOR,
        "expected at least {WORKFLOW_APP_RESTART_FLOOR} workflow app restarts, found {restarts}"
    );
    assert!(
        missing.is_empty(),
        "every workflow `systemctl restart tickvault` must follow \
         `systemctl reset-failed tickvault` (same command or the {} before it): {missing:?}",
        DEPLOY_RESET_FAILED_WINDOW_LINES
    );
}

/// Workflow lines that restart the app today (deploy, downsize, two in
/// aws-control). A floor, so a rename that hides them fails loudly.
const WORKFLOW_APP_RESTART_FLOOR: usize = 4;

/// How many lines before the restart the reset may sit (the marker element
/// sits directly before it today).
const DEPLOY_RESET_FAILED_WINDOW_LINES: usize = 2;

/// Non-comment lines of `text` that delete raw capture, spill or dead-letter
/// data with `rm`, or drop or truncate a market-data table (named, or through
/// a shell variable).
fn market_data_deletions(text: &str) -> Vec<String> {
    const RAW_DIRS: &[&str] = &["ws_wal", "spill", "dlq"];
    const TABLES: &[&str] = &["ticks", "market_depth", "candles", "top_volume"];
    let mut out = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let t = line.trim_start();
        if t.starts_with('#') {
            continue;
        }
        let words: Vec<&str> = t.split_whitespace().collect();
        let rm_with_flags = words
            .windows(2)
            .any(|w| w[0] == "rm" && w[1].starts_with('-'));
        if rm_with_flags && RAW_DIRS.iter().any(|d| t.contains(d)) {
            out.push(format!("{}: {t}", i + 1));
            continue;
        }
        let upper = t.to_ascii_uppercase();
        let drops = upper.contains("DROP TABLE") || upper.contains("TRUNCATE TABLE");
        if drops && (TABLES.iter().any(|n| t.contains(n)) || t.contains('$')) {
            out.push(format!("{}: {t}", i + 1));
        }
    }
    out
}

// Regression: 2026-10-09 — emergency-fs-recover.yml ran `rm -rf` on ws_wal,
// spill and dlq and dropped ticks, market_depth and every candles_<tf> with
// no verified S3 copy. Quotes 21/22 are spent and Quote 28 (2026-09-29)
// forbids deleting captured market data without a verified copy.
#[test]
fn test_regression_no_workflow_deletes_market_data_without_a_verified_copy() {
    let mut bad = Vec::new();
    for (path, text) in workflow_files() {
        for hit in market_data_deletions(&text) {
            bad.push(format!("{path}:{hit}"));
        }
    }
    assert!(
        bad.is_empty(),
        "a workflow deletes captured market data. Quote 28 (2026-09-29) forbids it \
         without a verified copy; a deletion needs a fresh dated operator quote in \
         daily-universe-scope-expansion-2026-05-27.md first:\n{}",
        bad.join("\n")
    );
}

#[test]
fn market_data_deletion_scan_bites() {
    for line in [
        "sudo rm -rf /opt/tickvault/data/spill /opt/tickvault/data/dlq",
        "  sudo rm -rf /opt/tickvault/data/ws_wal",
        "sudo rm -f /opt/tickvault/data/spill-hold/*.ilp",
        r#"R=$(q "DROP TABLE IF EXISTS $t")"#,
        r#"curl ... "query=DROP TABLE ticks""#,
        r#"q "truncate table candles_1m""#,
    ] {
        assert_eq!(market_data_deletions(line).len(), 1, "{line}");
    }
    for line in [
        "# sudo rm -rf /opt/tickvault/data/ws_wal (history)",
        "rm -rf scripts/groww-sidecar",
        "- NEVER run `git reset --hard`, `rm -rf`, `DROP TABLE`, or",
        "sudo du -sBG /opt/tickvault/data/spill /opt/tickvault/data/ws_wal",
    ] {
        assert!(market_data_deletions(line).is_empty(), "{line}");
    }
}

// ---------------------------------------------------------------------------
// Deep audit SEC-7 (2026-10-12): no dispatch input pasted into a run script.
// ---------------------------------------------------------------------------

/// `(line number, text)` of every line that belongs to a `run:` script in a
/// workflow: the value of a one-line `run: x`, or every line of a `run: |` /
/// `run: >` block scalar (lines indented deeper than the key, blanks kept).
fn run_script_lines(text: &str) -> Vec<(usize, &str)> {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let indent = line.len() - line.trim_start().len();
        let t = line.trim_start();
        let t = t.strip_prefix("- ").map_or(t, str::trim_start);
        if let Some(value) = t.strip_prefix("run:") {
            let v = value.trim();
            if v.starts_with('|') || v.starts_with('>') {
                let mut j = i + 1;
                while j < lines.len() {
                    let l = lines[j];
                    let li = l.len() - l.trim_start().len();
                    if !l.trim().is_empty() && li <= indent {
                        break;
                    }
                    out.push((j + 1, l));
                    j += 1;
                }
                i = j;
                continue;
            }
            out.push((i + 1, line));
        }
        i += 1;
    }
    out
}

/// Lines across `files` where a run script pastes a dispatch input inline.
fn inputs_interpolated_into_run(files: &[(String, String)]) -> Vec<String> {
    let mut out = Vec::new();
    for (path, text) in files {
        for (n, line) in run_script_lines(text) {
            let squeezed: String = line.split_whitespace().collect();
            if squeezed.contains("${{github.event.inputs.") || squeezed.contains("${{inputs.") {
                out.push(format!("{path}:{n}: {}", line.trim()));
            }
        }
    }
    out
}

// Regression: 2026-10-12 (deep audit SEC-7) — `confirm_market_hours`, a free
// string, was written as `"${{ github.event.inputs.confirm_market_hours }}"`
// inside three run scripts. GitHub pastes the value into the script before
// bash parses it, so a value such as `yes"; curl ...; "` ran on a runner
// holding deploy credentials. Inputs reach a script through `env:` only.
#[test]
fn r_no_dispatch_input_interpolated_into_run_script() {
    let files = workflow_files();
    assert!(files.len() > 20, "only {} workflows found", files.len());
    let scanned: usize = files.iter().map(|(_, t)| run_script_lines(t).len()).sum();
    assert!(
        scanned > 1_000,
        "only {scanned} run lines found; the scan is broken"
    );
    let hits = inputs_interpolated_into_run(&files);
    assert!(
        hits.is_empty(),
        "a run script pastes a dispatch input inline (expression injection): {hits:?}. \
         Pass it through the step's `env:` and read the variable instead."
    );
}

#[test]
fn r_dispatch_input_scan_bites() {
    let bad = (
        "x.yml".to_string(),
        [
            "jobs:",
            "  a:",
            "    steps:",
            "      - name: s",
            "        env:",
            "          OK: ${{ github.event.inputs.confirm }}",
            "        with:",
            "          prompt: ${{ inputs.instruction }}",
            "        run: |",
            "          echo start",
            "",
            "          if [ \"${{ github.event.inputs.confirm_market_hours }}\" = \"yes\" ]; then",
            "            exit 0",
            "          fi",
            "      - run: echo ${{ inputs.x }}",
            "      - name: after",
            "        if: github.event.inputs.action == 'status'",
        ]
        .join("\n"),
    );
    let hits = inputs_interpolated_into_run(&[bad]);
    assert_eq!(
        hits.len(),
        2,
        "expected the block-scalar and one-line hits: {hits:?}"
    );
    assert!(hits[0].starts_with("x.yml:12:"), "{hits:?}");
    assert!(hits[1].starts_with("x.yml:15:"), "{hits:?}");
}

/// Runs the workflow's own line that turns the input into the word sent to the
/// box. No recovery command runs. Since 2026-12-24 the input is compared and
/// never pasted: before, `sed` wrote it into the script sent to the box.
#[cfg(target_os = "linux")]
#[test]
fn emergency_fs_recover_normalises_force_disk_input() {
    let workflow = read(".github/workflows/emergency-fs-recover.yml");
    let commands: Vec<&str> = run_script_lines(&workflow)
        .into_iter()
        .map(|(_, line)| line.trim())
        .filter(|line| line.contains("$FORCE_DISK"))
        .collect();
    assert_eq!(commands.len(), 1, "expected one use of FORCE_DISK");

    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "tv-force-disk-input-{}-{nonce}",
        std::process::id()
    ));
    fs::create_dir(&dir).unwrap();
    let cases = [
        ("$(touch force-input-executed)", "no"),
        ("yes", "yes"),
        ("no", "no"),
        ("", "no"),
        ("YES", "no"),
        (" yes", "no"),
        ("yes\n", "no"),
        ("`touch force-input-executed`", "no"),
        ("\"; touch force-input-executed; #", "no"),
        ("yes/; printf injected; #", "no"),
        ("yes&__FORCE_DISK__", "no"),
        ("yes\nFORCE_DISK=yes", "no"),
    ];
    let mut results = Vec::new();
    for (input, expected) in cases {
        let output = std::process::Command::new("bash")
            .args(["--noprofile", "--norc", "-euo", "pipefail", "-c"])
            .arg(format!("{}\nprintf %s \"$FORCE_ARG\"", commands[0]))
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("LC_ALL", "C")
            .env("FORCE_DISK", input)
            .current_dir(&dir)
            .output()
            .unwrap();
        let word = String::from_utf8(output.stdout).unwrap();
        results.push((input, expected, output.status.success(), word));
    }
    let executed = dir.join("force-input-executed").exists();
    fs::remove_dir_all(&dir).unwrap();
    assert!(!executed, "FORCE_DISK input must never execute a command");
    for (input, expected, success, word) in results {
        assert!(success, "normalization must succeed for {input:?}");
        assert_eq!(
            word,
            if expected == "yes" { " force" } else { "" },
            "only exact yes may enable the disk-check override: {input:?}"
        );
    }
}

/// Join the conventional backslash continuations used by these workflows.
/// This is a source-pattern guard, not a shell parser or complete dataflow analysis.
fn joined_shell_lines(body: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut current = String::new();
    for line in body.lines() {
        let trimmed = line.trim_end();
        if trimmed.trim_start().starts_with('#') {
            continue;
        }
        if let Some(head) = trimmed.strip_suffix('\\') {
            current.push_str(head);
            current.push(' ');
        } else {
            current.push_str(trimmed);
            lines.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

/// Names directly assigned from the literal control-secret SSM read. This
/// intentionally does not claim to trace aliases through arbitrary commands.
fn secret_holding_vars(body: &str) -> Vec<String> {
    let mut names = Vec::new();
    for line in joined_shell_lines(body) {
        if !(line.contains("aws ssm get-parameter") && line.contains("control-secret")) {
            continue;
        }
        let Some(at) = ["=$(", "=\"$("]
            .iter()
            .filter_map(|pattern| line.find(pattern))
            .min()
        else {
            continue;
        };
        let head = &line[..at];
        let start = head
            .rfind(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .map_or(0, |i| i + 1);
        let name = &head[start..];
        if name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && !names.iter().any(|existing| existing == name)
        {
            names.push(name.to_string());
        }
    }
    names
}

/// Conservative lexical reference detection: quoting/escaping can produce a
/// false positive, but a longer variable name does not count as this name.
fn references_shell_variable(line: &str, name: &str) -> bool {
    [format!("${name}"), format!("${{{name}")]
        .iter()
        .any(|needle| {
            line.match_indices(needle).any(|(i, _)| {
                line[i + needle.len()..]
                    .chars()
                    .next()
                    .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_'))
            })
        })
}

/// Preserve the existing KEY/LINK rule and additionally reject direct
/// control-secret reader names in conventional, possibly continued messages.
fn published_message_key_leaks(body: &str) -> Vec<String> {
    let is_message = |line: &str| line.contains("--message") || line.contains("MESSAGE=");
    let mut hits = Vec::new();
    for (i, line) in body.lines().enumerate() {
        if is_message(line)
            && (line.contains("KEY}") || line.contains("$KEY") || line.contains("LINK}"))
        {
            hits.push(format!("{}: {line}", i + 1));
        }
    }
    let names = secret_holding_vars(body);
    for line in joined_shell_lines(body) {
        if is_message(&line)
            && names
                .iter()
                .any(|name| references_shell_variable(&line, name))
        {
            hits.push(format!("direct control-secret reader in a message: {line}"));
        }
    }
    hits
}

#[test]
fn published_secret_alias_guard_catches_renamed_and_continued_readers() {
    for name in ["TOK", "SESSION_CONSOLE", "_console9"] {
        let read = format!(
            "if ! {name}=$(aws ssm get-parameter \\\n  --name /tickvault/prod/operator/control-secret --with-decryption); then exit 1; fi\n"
        );
        assert_eq!(secret_holding_vars(&read), [name]);
        for reference in [
            format!("${name}"),
            format!("${{{name}}}"),
            format!("${{{name}:-fallback}}"),
            format!("${{{name}:0:8}}"),
            format!("${{{name}//x/y}}"),
        ] {
            let source = format!("{read}aws sns publish \\\n --message \"{reference}\"\n");
            assert_eq!(
                published_message_key_leaks(&source).len(),
                1,
                "alias={name}"
            );
            let assignment = format!("{read}MESSAGE=\"{reference}\"\n");
            assert_eq!(
                published_message_key_leaks(&assignment).len(),
                1,
                "alias={name}"
            );
        }
    }
}

#[test]
fn published_secret_alias_guard_accepts_safe_references_and_ignores_longer_names() {
    let assignment_source = "TOK=$(aws ssm get-parameter --name /tickvault/prod/operator/control-secret --with-decryption)\n";
    for safe in [
        "aws sns publish --message \"$TOKEN_COUNT\"",
        "MESSAGE=\"${TOK_COUNT}\"",
        "MESSAGE=\"$TOK_COUNT\"",
        "printf 'Authorization: Bearer %s' \"$TOK\" > header",
        "# MESSAGE=\"$TOK\"",
        "aws sns publish --message \"paste your device key from Parameter Store\"",
    ] {
        assert!(published_message_key_leaks(&format!("{assignment_source}{safe}\n")).is_empty());
    }
    assert!(
        secret_holding_vars("# TOK=$(aws ssm get-parameter --name control-secret)\n").is_empty()
    );
    let quoted = "TOK=\"$(aws ssm get-parameter --name /tickvault/prod/operator/control-secret --with-decryption)\"\n";
    assert_eq!(secret_holding_vars(quoted), ["TOK"]);
    assert!(published_message_key_leaks(&format!("{quoted}MESSAGE=\"$TOKEN_COUNT\"\n")).is_empty());
    let real = read(WORKFLOW);
    assert!(secret_holding_vars(&real).contains(&"TOK".to_string()));
    assert!(published_message_key_leaks(&real).is_empty());
}

#[test]
fn published_secret_alias_guard_catches_double_quoted_command_substitutions() {
    for name in ["TOK", "SESSION_CONSOLE", "_console9"] {
        let source = format!(
            "{name}=\"$(aws ssm get-parameter \\\n+              --name /tickvault/prod/operator/control-secret --with-decryption)\"\n"
        );
        assert_eq!(secret_holding_vars(&source), [name]);
        for reference in [format!("${name}"), format!("${{{name}}}")] {
            assert_eq!(
                published_message_key_leaks(&format!(
                    "{source}aws sns publish --message \"{reference}\"\n"
                ))
                .len(),
                1
            );
        }
    }
}

#[test]
fn published_secret_alias_guard_retains_legacy_key_and_link_rejections() {
    for body in [
        "aws sns publish --message \"$KEY\"",
        "MESSAGE=\"${KEY}\"",
        "aws sns publish --message \"${LINK}\"",
    ] {
        assert_eq!(published_message_key_leaks(body).len(), 1);
    }
}

/// Returns `(total_jobs, missing)` where each entry in `missing` is
/// `<path>:<line> (<job>)` for any top-level job under `jobs:` that lacks a
/// non-empty `timeout-minutes:` key.
fn workflow_jobs_missing_timeout(files: &[(String, String)]) -> (usize, Vec<String>) {
    let mut total_jobs = 0usize;
    let mut missing = Vec::new();
    for (path, text) in files {
        let mut in_jobs = false;
        let mut current: Option<(usize, String)> = None;
        let mut has_timeout = false;
        let flush = |total: &mut usize,
                     miss: &mut Vec<String>,
                     cur: &mut Option<(usize, String)>,
                     ok: bool| {
            if let Some((line_no, job)) = cur.take() {
                *total += 1;
                if !ok {
                    miss.push(format!("{path}:{line_no} ({job})"));
                }
            }
        };
        for (idx, line) in text.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if !line.starts_with(char::is_whitespace) {
                flush(&mut total_jobs, &mut missing, &mut current, has_timeout);
                in_jobs = trimmed == "jobs:" || trimmed.starts_with("jobs: #");
                continue;
            }
            if !in_jobs {
                continue;
            }
            let indent = line.len() - line.trim_start().len();
            if indent == 2 {
                let head = trimmed.split('#').next().unwrap_or("").trim();
                if let Some(job) = head.strip_suffix(':')
                    && !job.is_empty()
                    && job
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
                {
                    flush(&mut total_jobs, &mut missing, &mut current, has_timeout);
                    current = Some((idx + 1, job.to_string()));
                    has_timeout = false;
                }
            } else if indent == 4
                && current.is_some()
                && let Some(val) = trimmed.strip_prefix("timeout-minutes:")
                && !val.split('#').next().unwrap_or("").trim().is_empty()
            {
                has_timeout = true;
            }
        }
        flush(&mut total_jobs, &mut missing, &mut current, has_timeout);
    }
    (total_jobs, missing)
}

// Regression (Wave-32 G-06): 22 workflow jobs omitted `timeout-minutes:`,
// inheriting GitHub Actions' 360-minute (6h) default so a hung SSM poll,
// Terraform lock wait, or sanitizer run could stall a runner for 6 hours.
#[test]
fn every_workflow_job_sets_timeout_minutes() {
    let files = workflow_files();
    let (total_jobs, missing) = workflow_jobs_missing_timeout(&files);
    assert!(
        total_jobs >= 40,
        "expected at least 40 workflow jobs, scanned only {total_jobs}; parser may be broken"
    );
    assert!(
        missing.is_empty(),
        "workflow job(s) missing explicit `timeout-minutes:` (inherits 360m default):\n  {}",
        missing.join("\n  ")
    );
}

#[test]
fn workflow_timeout_guard_bites() {
    let sample = vec![(
        "sample.yml".to_string(),
        concat!(
            "name: Sample\n",
            "jobs:\n",
            "  good:\n",
            "    runs-on: ubuntu-latest\n",
            "    timeout-minutes: 15\n",
            "    steps:\n",
            "      - run: echo ok\n",
            "  expr-good:\n",
            "    runs-on: ubuntu-latest\n",
            "    timeout-minutes: ${{ github.event_name == 'push' && 15 || 60 }}\n",
            "  missing:\n",
            "    runs-on: ubuntu-latest\n",
            "    steps:\n",
            "      - run: echo hung\n",
        )
        .to_string(),
    )];
    let (total, missing) = workflow_jobs_missing_timeout(&sample);
    assert_eq!(total, 3);
    assert_eq!(missing, vec!["sample.yml:11 (missing)"]);
}

// Regression (2026-12-22): terraform-plan timed out 4x in a row at 20 minutes
// (runs 50640961391, 50884915793, 50886121789, 50891081213) while cold-building
// 14 Rust arm64 Lambdas because only ~/.cargo/bin/cargo-lambda was cached.
#[test]
fn terraform_plan_has_headroom_timeout_and_caches_lambda_cargo_target() {
    let wf = read(WORKFLOW);
    let plan_start = wf
        .find("\n  terraform-plan:\n")
        .expect("terraform-plan job present");
    let guard_start = wf[plan_start..]
        .find("\n  guard-market-hours:\n")
        .map(|i| plan_start + i)
        .expect("guard-market-hours follows terraform-plan");
    let plan_job = &wf[plan_start..guard_start];

    let timeout_line = plan_job
        .lines()
        .find(|l| l.trim_start().starts_with("timeout-minutes:"))
        .expect("terraform-plan declares timeout-minutes");
    let timeout_mins: u32 = timeout_line
        .split(':')
        .nth(1)
        .expect("timeout value")
        .split('#')
        .next()
        .unwrap_or("")
        .trim()
        .parse()
        .expect("numeric timeout-minutes for terraform-plan");
    assert!(
        timeout_mins >= 40,
        "terraform-plan timeout-minutes ({timeout_mins}) must be >= 40 so cold arm64 Lambda builds never SIGKILL mid-compile"
    );

    let cache_step = plan_job
        .find("- name: Cache Rust lambda cargo registry + target")
        .expect("terraform-plan caches Cargo registry + arm64 target");
    let build_step = plan_job
        .find("- name: Build Rust lambda zips")
        .expect("Build Rust lambda zips step present");
    assert!(
        cache_step < build_step,
        "Cargo/target cache must restore before Build Rust lambda zips"
    );
    let cache_block = &plan_job[cache_step..build_step];
    for needle in [
        "actions/cache@55cc8345863c7cc4c66a329aec7e433d2d1c52a9",
        "~/.cargo/registry/cache",
        "target/aarch64-unknown-linux-gnu",
        "target/release",
        "restore-keys:",
    ] {
        assert_contains(cache_block, needle, "terraform-plan lambda cargo cache");
    }
    assert!(
        !cache_block.contains("target/lambda"),
        "do not cache target/lambda zips; regenerate fresh bootstrap.zip files on every build"
    );
}

// Regression (2026-12-22): multi-hour GitHub Actions cron lag stranded
// deploy-aws-after-close runs outside the old [15:52, 16:30) gate (which also
// dead-coded the 11:31 UTC / 17:01 IST retry slot).
#[test]
fn deploy_aws_after_close_absorbs_cron_lag_without_weakening_safety_guards() {
    let wf = read(".github/workflows/deploy-aws-after-close.yml");
    assert_contains(
        &wf,
        r#"[ "$ist_dow" -le 5 ] && [ "$ist_num" -ge 1030 ] && [ "$ist_num" -lt 1730 ]"#,
        "trading-day [10:30, 17:30) IST window activates the 17:01 slot; an early run waits",
    );
    // 2026-12-24: the window opens at 10:30 (was 15:52) only because a run
    // that starts early sleeps until 15:35 before it reads main or dispatches;
    // deploy-aws.yml's own guard keeps the install out of 08:40-15:52 IST.
    assert_contains(
        &wf,
        r#"while [ "$((10#$(TZ=Asia/Kolkata date +%H%M)))" -lt 1535 ]; do sleep 60; done"#,
        "an early run waits for 15:35 IST",
    );
    assert_contains(
        &wf,
        "-e '[[trading.nse_holidays]]' -e '[[trading.muhurat_trading_dates]]'",
        "NSE holidays and Muhurat dates remain blocked",
    );
    for cron in [
        "23 1 * * 1-5",
        "23 4 * * 1-5",
        "23 7 * * 1-5",
        "23 9 * * 1-5",
    ] {
        assert_contains(&wf, cron, "anti-lag weekday pre-slot");
    }
    let inflight = wf
        .find("DEPLOY_IN_FLIGHT=")
        .expect("in-flight deploy-aws dedup check present");
    let dispatch = wf
        .find("gh workflow run deploy-aws.yml")
        .expect("deploy-aws dispatch present");
    assert!(
        inflight < dispatch,
        "in-flight deploy-aws dedup must run before dispatching a duplicate deploy"
    );
}

/// Extracts `(package, test_target)` pairs from `run_loom <pkg> <count> --test <t>...`
/// lines in `ci.yml`'s `loom-concurrency` job or `cargo test -p <pkg> --features loom --test <t>...`
/// lines in `full-test-nightly.yml`'s `Loom models (native aarch64)` step.
fn extract_loom_targets(text: &str, mode: &str) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    for raw in text.lines() {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let tokens: Vec<&str> = trimmed.split_whitespace().collect();
        let pkg = match mode {
            "ci" if tokens.first() == Some(&"run_loom") => {
                // Skip function definition `run_loom() {` (handled because first token is `run_loom()`).
                tokens.get(1).copied()
            }
            "nightly"
                if tokens.len() >= 5
                    && tokens[0] == "cargo"
                    && tokens[1] == "test"
                    && tokens[2] == "-p"
                    && tokens.contains(&"loom") =>
            {
                tokens.get(3).copied()
            }
            _ => None,
        };
        let Some(pkg) = pkg else {
            continue;
        };
        let mut idx = 0;
        while idx + 1 < tokens.len() {
            if tokens[idx] == "--test" {
                pairs.push((pkg.to_owned(), tokens[idx + 1].to_owned()));
                idx += 2;
            } else {
                idx += 1;
            }
        }
    }
    pairs.sort();
    pairs
}

// Regression (Wave 44): `ci.yml` already checks `crates/*/tests/loom_*.rs` on
// disk against its `run_loom` invocations, but `full-test-nightly.yml`'s native
// aarch64 `Loom models` step had no lockstep check and could silently drift when
// new Loom models are added.
#[test]
fn aarch64_nightly_loom_models_stay_in_lockstep_with_ci_yml() {
    let ci = read(CI_WORKFLOW);
    let nightly = read(".github/workflows/full-test-nightly.yml");
    let (_, arm_loom) = nightly
        .split_once("- name: Loom models (native aarch64)")
        .expect("full-test-nightly.yml must carry `Loom models (native aarch64)` step");
    let arm_step = arm_loom
        .split_once("\n      - name:")
        .map_or(arm_loom, |(step, _)| step);

    let ci_targets = extract_loom_targets(&ci, "ci");
    let nightly_targets = extract_loom_targets(arm_step, "nightly");

    assert!(
        ci_targets.len() >= 10,
        "expected >= 10 Loom targets in ci.yml, parsed {ci_targets:?}"
    );
    assert_eq!(
        nightly_targets, ci_targets,
        "full-test-nightly.yml native aarch64 `Loom models` drifted from ci.yml `loom-concurrency`!\n  ci.yml:                {ci_targets:?}\n  full-test-nightly.yml: {nightly_targets:?}"
    );

    // Self-test: dropping one model from nightly breaks lockstep.
    let dropped = arm_step.replacen(" --test loom_circuit_breaker", "", 1);
    assert_ne!(dropped, arm_step);
    assert_ne!(
        extract_loom_targets(&dropped, "nightly"),
        ci_targets,
        "lockstep guard must catch a dropped aarch64 Loom target"
    );
}

// ---------------------------------------------------------------------------
// Wave 45 workflow hardening (2026-12-27):
//   - chaos-nightly.yml: Issue #2411 — Ubuntu 24.04 `sudo -E` strips
//     `GITHUB_ACTIONS=true` under env_reset; pass `sudo env GITHUB_ACTIONS=true`.
//   - secret-scan.yml: move `${{ github.base_ref }}` and
//     `${{ github.event.before }}` out of `run:` into step `env:` to eliminate
//     script injection risk, and declare top-level `concurrency:`.
//   - ci.yml: install `cargo-llvm-cov@0.9.1` via SHA-pinned
//     `taiki-e/install-action` instead of compiling from source.
//   - claude-code-review.yml, fuzz.yml, safety.yml, security-audit.yml: declare
//     top-level `concurrency:` blocks (and top-level `permissions: {}` on
//     `claude-code-review.yml`).
// ---------------------------------------------------------------------------

#[test]
fn wave45_chaos_nightly_passes_github_actions_through_sudo_env() {
    let wf = read(".github/workflows/chaos-nightly.yml");
    assert_contains(
        &wf,
        "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER: sudo env GITHUB_ACTIONS=true",
        "chaos-nightly.yml must pass GITHUB_ACTIONS=true explicitly through sudo env (Issue #2411)",
    );
    assert!(
        !wf.contains("CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER: sudo -E"),
        "chaos-nightly.yml must NOT use `sudo -E` — Ubuntu 24.04 sudo strips GITHUB_ACTIONS=true under env_reset"
    );
}

#[test]
fn wave45_secret_scan_uses_env_base_ref_and_top_level_concurrency() {
    let wf = read(".github/workflows/secret-scan.yml");
    assert_contains(
        &wf,
        "\nconcurrency:\n",
        "secret-scan.yml must declare top-level concurrency",
    );
    assert_contains(
        &wf,
        "BASE_REF: ${{ github.base_ref }}",
        "secret-scan.yml must bind github.base_ref through step env",
    );
    assert_contains(
        &wf,
        "BEFORE_SHA: ${{ github.event.before }}",
        "secret-scan.yml must bind github.event.before through step env",
    );
    let (_, run_part) = wf
        .split_once("run: |")
        .expect("secret-scan.yml must have a run: | block");
    assert!(
        !run_part.contains("${{ github.base_ref }}")
            && !run_part.contains("${{ github.event.pull_request.base.ref }}")
            && !run_part.contains("${{ github.event.before }}"),
        "secret-scan.yml run: block must NOT interpolate GitHub event expressions directly"
    );
}

#[test]
fn wave45_ci_installs_cargo_llvm_cov_via_sha_pinned_taiki_e_install_action() {
    let ci = read(CI_WORKFLOW);
    let (_, cov_step) = ci
        .split_once("- name: Install cargo-llvm-cov")
        .expect("ci.yml must have Install cargo-llvm-cov step");
    let step = cov_step
        .split_once("\n      - name:")
        .map_or(cov_step, |(s, _)| s);
    assert_pinned_to_sha_with_tag(step, "taiki-e/install-action", "v2");
    assert_contains(
        step,
        "tool: cargo-llvm-cov@0.9.1",
        "ci.yml must install pinned cargo-llvm-cov@0.9.1 via taiki-e/install-action",
    );
    assert!(
        !step.contains("cargo install"),
        "ci.yml must not compile cargo-llvm-cov from source via cargo install"
    );
}

#[test]
fn wave45_workflows_declare_top_level_concurrency_and_claude_review_minimal_permissions() {
    for rel in [
        ".github/workflows/secret-scan.yml",
        ".github/workflows/claude-code-review.yml",
        ".github/workflows/fuzz.yml",
        ".github/workflows/safety.yml",
        ".github/workflows/security-audit.yml",
    ] {
        let wf = read(rel);
        let (before_jobs, _) = wf
            .split_once("\njobs:\n")
            .unwrap_or_else(|| panic!("{rel}: missing top-level jobs:"));
        assert!(
            before_jobs.contains("\nconcurrency:\n"),
            "{rel}: must declare top-level `concurrency:` before `jobs:`"
        );
        assert!(
            before_jobs.contains("  group:") && before_jobs.contains("  cancel-in-progress:"),
            "{rel}: top-level concurrency must specify both `group:` and `cancel-in-progress:`"
        );
    }

    let review = read(".github/workflows/claude-code-review.yml");
    let (before_jobs, _) = review
        .split_once("\njobs:\n")
        .expect("claude-code-review.yml jobs:");
    assert!(
        before_jobs.contains("\npermissions: {}\n"),
        "claude-code-review.yml must declare top-level `permissions: {{}}` before `jobs:`"
    );
}
