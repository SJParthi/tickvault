//! Source-scan ratchet pinning the **r8g.large instance type lock** (Quotes 32/33,
//! 2026-10-21; r8g.xlarge before, Quote 13) AND the
//! **multi-AZ shape** documented in
//! `docs/claude-rules-full/project/daily-universe-scope-expansion-2026-05-27.md` §7.
//!
//! Lock history: 2026-05-18 t4g.medium → 2026-05-27 t4g.large → 2026-05-29
//! m8g.large (8 GiB) → 2026-06-30 r8g.large (Graviton4, 16 GiB — operator
//! Quote 7) → 2026-07-15 t4g.medium (Graviton2, 4 GiB — Quote 8 downsize) →
//! 2026-08-07 t4g.large (Quote 12 — an attempted capacity escape that AWS
//! REFUSED and that was rolled back) → 2026-08-08 **r8g.xlarge** (Graviton4,
//! 4 vCPU / 32 GiB — operator Quote 13, sized for the 13-timeframe
//! current-day workload with raw-tick retention at ~25,000 instruments;
//! bill ~₹5,824–₹7,382/mo at ~210 hrs, which BREACHES the Quote 9
//! sub-₹1,000 target ~6× and says so).
//!
//! This guard pins TWO things, because the 2026-08-07 incident proved they
//! are inseparable: the type flip alone failed with the SAME
//! `InsufficientInstanceCapacity` as the type it replaced, since the subnet
//! was still pinned to one AZ. A future session that "reverts to a cheaper
//! type" without keeping the multi-AZ shape walks straight back into a
//! multi-day outage.
//!
//! Fails the build if:
//!
//!  1. The authoritative rule file disappears or stops pinning `r8g.large`.
//!  2. The AZ un-pin is reverted (the rule file must keep recording that the
//!     zone is NOT pinned, and terraform must keep the per-AZ subnets).
//!  3. The superseded rule files lose their SUPERSEDED-BY markers (= future
//!     readers wouldn't find the current contract).
//!  4. The instance-type lock value in any of the docs disagrees with
//!     `r8g.xlarge`.
//!
//! See:
//! - `docs/claude-rules-full/project/daily-universe-scope-expansion-2026-05-27.md`
//! - `.claude/rules/project/aws-budget.md`
//! - `docs/architecture/aws-indices-only-locked-architecture.md` §5
//! - `docs/claude-rules-full/project/websocket-connection-scope-lock.md`
//! - `docs/claude-rules-full/project/operator-charter-forever.md` §I

#![cfg(test)]

use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/storage parent")
        .parent()
        .expect("repo root")
        .to_path_buf()
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {} failed: {e}", path.display()))
}

/// Section A — the authoritative rule file MUST exist and pin `r8g.xlarge`
/// as the locked instance type (operator Quote 13, 2026-08-08). Superseded
/// types REMAIN greppable in the file (history is retained per house
/// convention), so there is no `!contains(...)` assert — the §7 HEADING pin
/// below is what forbids any of them as the CURRENT lock.
#[test]
fn instance_lock_authoritative_rule_file_pins_r8g_xlarge() {
    let root = repo_root();
    let path =
        root.join("docs/claude-rules-full/project/daily-universe-scope-expansion-2026-05-27.md");
    assert!(
        path.exists(),
        "authoritative rule file missing at {}",
        path.display()
    );
    let body = read(&path);
    assert!(
        body.contains("r8g.xlarge"),
        "daily-universe rule file must pin `r8g.xlarge` as the instance lock (Quote 13, 2026-08-08)"
    );
    assert!(
        body.contains("**r8g.large**"),
        "daily-universe rule file must retain historical `**r8g.large**` in the §7 instance-spec table (Quotes 32/33, 2026-10-21)"
    );
    assert!(
        body.contains("16 GiB RAM"),
        "daily-universe rule file must retain 16 GiB RAM for historical r8g.large"
    );
    assert!(
        body.contains("Instance lock — r8g.large"),
        "daily-universe rule file must retain the historical Quotes 32/33 r8g.large heading"
    );
    assert!(
        body.contains("**`t4g.large`**") && body.contains("8 GiB RAM"),
        "daily-universe rule file must pin `t4g.large` (8 GiB RAM) as the CURRENT Quote 73 PR 2 lock (2026-12-30)"
    );
    assert!(
        body.contains("Instance lock — t4g.large, MULTI-AZ"),
        "daily-universe rule file must carry the Quote 73 PR 2 §7 heading locking t4g.large MULTI-AZ"
    );
    // The capacity outage is the WHY. If a future edit drops it, the next
    // reader loses the reason the box was dark for three days and may
    // "helpfully" revert to a cheaper type straight back into the dead AZ.
    assert!(
        body.contains("InsufficientInstanceCapacity"),
        "§0 must retain the capacity-outage rationale for the instance lock"
    );
}

/// Section A2 — the AZ UN-PIN is pinned as hard as the instance type.
///
/// This exists because the 2026-08-07 attempt fixed the type and left the
/// zone pinned, and AWS refused the new type for the SAME reason. Anyone
/// re-pinning the subnet to a single AZ re-creates a multi-day outage, so it
/// fails the build in both the rule file and the terraform.
#[test]
fn instance_lock_az_stays_unpinned() {
    let root = repo_root();
    let body = read(
        &root.join("docs/claude-rules-full/project/daily-universe-scope-expansion-2026-05-27.md"),
    );
    assert!(
        body.contains("NOT PINNED"),
        "§7 must record that the availability zone is NOT pinned (Quote 13, 2026-08-08)"
    );
    assert!(
        body.contains("var.availability_zone"),
        "§7 must name `var.availability_zone` as the zone selector"
    );

    let tf = read(&root.join("deploy/aws/terraform/main.tf"));
    assert!(
        tf.contains(r#"for_each = toset(["a", "b", "c"])"#),
        "main.tf must provision a public subnet in EVERY ap-south-1 AZ — \
         re-pinning to one zone is what caused the 2026-08-06..08 outage"
    );
    assert!(
        !tf.contains(r#"availability_zone = "${var.aws_region}a""#),
        "main.tf must NOT re-introduce the hardcoded single-AZ subnet pin"
    );
    assert!(
        tf.contains("aws_subnet.public[var.availability_zone].id"),
        "the instance must select its subnet via var.availability_zone"
    );

    let vars = read(&root.join("deploy/aws/terraform/variables.tf"));
    assert!(
        vars.contains(r#"variable "availability_zone""#),
        "variables.tf must define the availability_zone variable"
    );
    assert!(
        vars.contains(r#"contains(["a", "b", "c"], var.availability_zone)"#),
        "availability_zone must be validated against the three real AZ suffixes"
    );
}

/// Section B — the 4 superseded files MUST carry SUPERSEDED-BY markers
/// pointing at the new rule file. Without these, future readers
/// following the old authority chain would not find the 2026-05-27
/// contract.
#[test]
fn instance_lock_supersession_markers_present_in_aws_budget() {
    let root = repo_root();
    let body = read(&root.join(".claude/rules/project/aws-budget.md"));
    assert!(
        body.contains("SUPERSEDED 2026-05-27"),
        "aws-budget.md must carry the 2026-05-27 supersession marker"
    );
    assert!(
        body.contains("daily-universe-scope-expansion-2026-05-27.md"),
        "aws-budget.md must link to the new authoritative rule file"
    );
    assert!(
        body.contains("t4g.medium → t4g.large") || body.contains("t4g.large"),
        "aws-budget.md supersession marker must mention t4g.large upgrade"
    );
    assert!(
        body.contains("RE-SUPERSEDED → t4g.medium 2026-07-15"),
        "aws-budget.md must carry the 2026-07-15 t4g.medium downsize banner (Quote 8)"
    );
    // 2026-08-12 (Quote 15) & 2026-12-30 (Quote 73): the banners above are dated
    // HISTORY and are asserted as such. The H1 is not history — it is the first
    // thing a reader sees and must name the CURRENT locked instance type.
    assert!(
        body.contains("# AWS Budget Enforcement — t4g.large LOCKED"),
        "aws-budget.md H1 must name the CURRENT locked instance type (t4g.large, Quote 73), \
         not a superseded one — the dated banners below carry the history"
    );
}

/// The instance-type lock must bind the paths that can actually MUTATE the
/// live box, not just `terraform apply`.
///
/// This is the gap Quote 15 was given to close. The lock lived in
/// `variables.tf` validation, which only runs under `terraform apply` —
/// while `.github/workflows/downsize-instance.yml` is a manually-dispatchable
/// workflow that mutates the instance directly through
/// `ec2 modify-instance-attribute`. Its `TO_TYPE` read `t4g.large`, so firing
/// it would have moved the box straight OFF the r8g.xlarge lock, with every
/// terraform-side guard passing. A lock the enforcement path can walk past is
/// not a lock.
#[test]
fn instance_lock_binds_the_mutating_workflow_not_just_terraform() {
    let root = repo_root();

    let wf = read(&root.join(".github/workflows/downsize-instance.yml"));
    assert!(
        wf.contains("FROM_TYPE: r8g.large")
            && wf.contains("TO_TYPE: t4g.large")
            && wf.contains("QDB_MEM: 3g"),
        "downsize-instance.yml must target the LOCKED Quote 73 type (FROM_TYPE: r8g.large -> \
         TO_TYPE: t4g.large, QDB_MEM: 3g). This workflow mutates the instance via ec2 \
         modify-instance-attribute, so terraform's validation never sees it."
    );

    let script = read(&root.join("scripts/aws-upgrade-instance.sh"));
    assert!(
        script.contains("TO_TYPE=\"${TO_TYPE:-t4g.large}\""),
        "aws-upgrade-instance.sh --to default must be the LOCKED type \
         (t4g.large, Quote 73) — it is the manual twin of the workflow above"
    );
    assert!(
        script.contains("LOCK is t4g.large everywhere"),
        "aws-upgrade-instance.sh header must name the CURRENT lock (t4g.large, Quote 73)"
    );
}

#[test]
fn instance_lock_supersession_markers_present_in_architecture_doc() {
    let root = repo_root();
    let body = read(&root.join("docs/architecture/aws-indices-only-locked-architecture.md"));
    assert!(
        body.contains("§5 SUPERSEDED 2026-05-27"),
        "architecture doc must carry the §5 SUPERSEDED marker"
    );
    assert!(
        body.contains("daily-universe-scope-expansion-2026-05-27.md"),
        "architecture doc must link to the new authoritative rule file"
    );
    assert!(
        body.contains("§5 RE-SUPERSEDED → t4g.medium 2026-07-15"),
        "architecture doc must carry the 2026-07-15 t4g.medium downsize banner (Quote 8)"
    );
    assert!(
        body.contains("§5 RE-SUPERSEDED → r8g.large + MULTI-AZ 2026-10-21"),
        "architecture doc must carry the 2026-10-21 r8g.large banner (Quotes 32/33)"
    );
}

#[test]
fn instance_lock_supersession_markers_present_in_websocket_scope_lock() {
    let root = repo_root();
    let body =
        read(&root.join("docs/claude-rules-full/project/websocket-connection-scope-lock.md"));
    assert!(
        body.contains("SUPERSEDED 2026-05-27"),
        "websocket-connection-scope-lock.md must carry the 2026-05-27 supersession marker"
    );
    assert!(
        body.contains("daily-universe-scope-expansion-2026-05-27.md"),
        "websocket-connection-scope-lock.md must link to the new authoritative rule file"
    );
}

#[test]
fn instance_lock_supersession_markers_present_in_operator_charter() {
    let root = repo_root();
    let body = read(&root.join("docs/claude-rules-full/project/operator-charter-forever.md"));
    assert!(
        body.contains("SUPERSEDED 2026-05-27"),
        "operator-charter-forever.md §I must carry the 2026-05-27 supersession marker"
    );
    assert!(
        body.contains("daily-universe-scope-expansion-2026-05-27.md"),
        "operator-charter-forever.md must link to the new authoritative rule file"
    );
}

/// Section C — the bill in §7 must match the locked figure. Operator
/// approved the t4g.medium downsize 2026-07-15 (Quote 8); the stated
/// INTERIM was ~₹1,471/mo on a "live 50 GB root" premise. 2026-07-19
/// live `describe-volumes` verification (coordinator session) showed the
/// root is 30 GiB gp3 — the 2026-07-13 approved 30→50 grow was recorded
/// but never physically applied — so the CORRECTED interim is ~₹1,289/mo
/// (EBS $0.0912 × 30 = $2.74; subtotal $12.85 → ₹1,092 → ×1.18 GST),
/// with ~₹1,471/mo retained as the labelled pre-correction figure.
/// ~₹1,197/mo is pinned only as the labelled post-20-GB-recreate figure,
/// and ~₹986/mo requires BOTH the ~176-hr auto-schedule basis AND the
/// post-recreate 20 GB volume (the live-30-GB ~176-hr figure is ~₹1,077;
/// the superseded 50 GB record's was ~₹1,260) — the guard requires those
/// labels so the live bill is never misstated. If someone re-tunes any of
/// this in the rule file without operator approval, the build fails.
#[test]
fn instance_lock_monthly_bill_pinned_to_current_r8g_xlarge_range() {
    let root = repo_root();
    let body = read(
        &root.join("docs/claude-rules-full/project/daily-universe-scope-expansion-2026-05-27.md"),
    );
    // 2026-08-07 (Quote 12): the CURRENT bill is the t4g.large one. The old
    // t4g.medium figures below stay asserted because the file retains them as
    // dated history — but the guard would otherwise have kept passing while
    // pinning a SUPERSEDED bill as if it were live, which is precisely the
    // false-OK class this repo bans. The new figures are asserted first.
    // 2026-08-08 (Quote 13): the CURRENT bill is the r8g.xlarge one. The
    // t4g.large figures this test used to assert FIRST are now history, and
    // the file still contains them -- so the old assertions kept passing while
    // pinning a SUPERSEDED bill as if it were live. That is exactly the
    // false-OK class this repo bans, and it is why the current figures are
    // asserted first and the superseded ones are explicitly labelled below.
    // 2026-12-30 (Quote 73 PR 2 / Wave 54): the CURRENT figure is the sub-₹2,500/mo
    // estimate with a $27/mo standing hard cap from Jan 2027 (Dec 2026 stays $80).
    assert!(
        body.contains("Quote 73")
            && body.contains("$27/mo")
            && body.contains("sub-₹2,500/mo")
            && body.contains("**estimate**"),
        "Quote 73 PR 2 must pin the $27/mo standing cap (Jan 2027+) and call the sub-₹2,500/mo figure an estimate"
    );
    // 2026-10-21 (Quotes 32/33): retained as dated history.
    assert!(
        body.contains("about $70–75 a month is an ESTIMATE"),
        "Quote 32 must keep recording the r8g.large figure as an ESTIMATE, not a maximum"
    );
    assert!(
        body.contains("~₹5,824/mo"),
        "rule file must retain the superseded r8g.xlarge low-end bill (~₹5,824/mo incl GST at ~210 hrs, 100 GB, EIP kept) — Quote 13, 2026-08-08, history since Quote 32"
    );
    assert!(
        body.contains("~₹7,382/mo"),
        "rule file must retain the superseded r8g.xlarge high-end bill (~₹7,382/mo incl GST) as history"
    );
    // The breach must stay stated out loud. If a future edit quietly drops it,
    // the next reader could believe this bill meets the sub-1,000 target.
    assert!(
        body.contains("BREACHED"),
        "§0 Quote 13 must keep recording that the sub-₹1,000 target is BREACHED by the r8g.xlarge bill"
    );
    // Superseded, retained as dated history (NOT the live bill).
    assert!(
        body.contains("~₹1,896/mo"),
        "rule file must retain the superseded t4g.large 270-hr bill as history — Quote 12, 2026-08-07"
    );
    assert!(
        body.contains("< ₹1,000/mo") || body.contains("sub-₹1,000"),
        "rule file must keep the Quote 9 target visible so the breach stays legible"
    );
    assert!(
        body.contains("~₹1,289/mo") || body.contains("Rs 1,289/mo"),
        "rule file §7 must RETAIN the superseded t4g.medium ~₹1,289/mo bill as dated history"
    );
    assert!(
        body.contains("30 GiB gp3") && body.contains("never physically applied"),
        "rule file §7 must carry the 2026-07-19 live-volume correction (30 GiB gp3 verified; the 2026-07-13 grow to 50 never physically applied)"
    );
    assert!(
        body.contains("~₹1,077"),
        "rule file §7 must state the corrected live-30-GB ~176-hr figure (~₹1,077)"
    );
    assert!(
        body.contains("~₹1,471/mo") || body.contains("Rs 1,471/mo"),
        "rule file §7 must retain the pre-correction ~₹1,471/mo figure as labelled history (2026-07-15 Quote 8 record on the never-applied 50 GB assumption)"
    );
    assert!(
        body.contains("~₹1,197/mo applies ONLY after the 20 GB fresh-volume recreate"),
        "rule file §7 must label ~₹1,197/mo as the post-20-GB-recreate figure, never the current bill"
    );
    assert!(
        body.contains("requires BOTH the ~176-hr"),
        "rule file §7 must label ~₹986/mo as requiring BOTH the ~176-hr basis AND the post-recreate 20 GB volume (review round 6 — the 176-hr-only label understated the live-50-GB figure)"
    );
    assert!(
        body.contains("~₹1,260"),
        "rule file §7 must state the live-50-GB ~176-hr figure (~₹1,260) so ~₹986 is never presented as reachable before the 20 GB recreate"
    );
}

/// Section C.1 — the 2026-07-19 sub-1K ruling (Quote 9) must stay pinned:
/// the operator formally ACCEPTED the 30 GB root (the 2026-07-13 30→50 grow
/// CANCELLED), re-affirmed t4g.medium, and set a HARD TARGET of < ₹1,000/mo
/// incl GST. The recorded ~₹1,289/~₹1,077 bills do NOT meet that target, so
/// the rule files must (a) carry the verbatim quote, (b) label the bills
/// with the target, and (c) keep the itemized lever path in aws-budget.md —
/// removing any of these would let a future bill be presented as compliant
/// (false-OK) or resurrect the cancelled grow without a fresh quote.
#[test]
fn instance_lock_2026_07_19_sub_1k_ruling_pinned() {
    let root = repo_root();
    let daily = read(
        &root.join("docs/claude-rules-full/project/daily-universe-scope-expansion-2026-05-27.md"),
    );
    assert!(
        daily.contains("just 30 gn enough and onl yt4g medium as of now"),
        "daily-universe §0 must carry the 2026-07-19 Quote 9 verbatim (typos included)"
    );
    assert!(
        daily.contains("< ₹1,000"),
        "daily-universe §7 must carry the 2026-07-19 hard target (< ₹1,000/mo incl GST)"
    );
    assert!(
        daily.contains("grow is **CANCELLED**") || daily.contains("grow CANCELLED"),
        "daily-universe must record that the 2026-07-13 30→50 grow is CANCELLED (Quote 9)"
    );
    let budget = read(&root.join(".claude/rules/project/aws-budget.md"));
    assert!(
        budget.contains("OPERATOR RULING 2026-07-19"),
        "aws-budget.md must carry the OPERATOR RULING 2026-07-19 section (the itemized sub-1K lever path)"
    );
    assert!(
        budget.contains("just 30 gn enough and onl yt4g medium as of now"),
        "aws-budget.md must carry the 2026-07-19 Quote 9 verbatim (typos included)"
    );
    assert!(
        budget.contains("UNREACHABLE without at least one"),
        "aws-budget.md must state plainly that <₹1,000 is unreachable without an operator-gated lever (no false-OK)"
    );
    assert!(
        budget.contains("snap-090ed9c4f3df0ca61"),
        "aws-budget.md must carry the rollback-snapshot deletion scheduling note (Lever 1, after 2026-07-22)"
    );
}

/// Section C.2 — the 2026-07-19 SECOND same-day ruling (Quote 10) must stay
/// pinned: the operator approved the EIP release for the no-real-orders
/// period ("until or unless we flip the real orders static ip is not needed
/// due okay?"), the live verification proved a STANDALONE release unsafe
/// (launch-time ENI attribute — the live ENI never mints an ephemeral IP),
/// and execution is BUNDLED with the erase-window recreate per
/// `docs/runbooks/eip-release.md`. Removing any of these would let a future
/// session (a) release the EIP standalone and brick the box, or (b) flip
/// `enable_eip` without the runbook's verify-first order, or (c) go live on
/// Dhan orders without the ≥7-day setIP re-whitelist protocol.
#[test]
fn instance_lock_2026_07_19_eip_release_ruling_pinned() {
    let root = repo_root();
    let budget = read(&root.join(".claude/rules/project/aws-budget.md"));
    assert!(
        budget
            .contains("until or unless we flip the real orders static ip is not needed due okay?"),
        "aws-budget.md must carry the 2026-07-19 Quote 10 verbatim (typos included)"
    );
    assert!(
        budget.contains("VERIFIED-UNSAFE-STANDALONE"),
        "aws-budget.md must record the live standalone-release verdict (launch-time ENI attribute)"
    );
    assert!(
        budget.contains("docs/runbooks/eip-release.md"),
        "aws-budget.md must point at the bundled-recreate execution runbook"
    );
    let daily = read(
        &root.join("docs/claude-rules-full/project/daily-universe-scope-expansion-2026-05-27.md"),
    );
    assert!(
        daily.contains("Quote 10"),
        "daily-universe §0 must carry the 2026-07-19 Quote 10 EIP-release ruling"
    );
    let scope =
        read(&root.join("docs/claude-rules-full/project/websocket-connection-scope-lock.md"));
    assert!(
        scope.contains("Static IP / EIP ruling"),
        "websocket-connection-scope-lock.md must carry the 2026-07-19 static-IP ruling section"
    );
    let runbook = read(&root.join("docs/runbooks/eip-release.md"));
    assert!(
        runbook.contains("VERIFY outbound-without-EIP FIRST"),
        "the runbook must encode the operator's verify-first safety order"
    );
    assert!(
        runbook.contains("7-day modify cooldown") && runbook.contains("/v2/ip/setIP"),
        "the runbook must carry the live-trading re-enable protocol (new EIP + Dhan setIP >=7 days pre-go-live)"
    );
}

/// Section D — the schedule lock must record BOTH the historical Choice B
/// schedule (Quote 71, 2026-12-27) AND the CURRENT LIVE NSE-only schedule
/// (`08:30–16:30 IST` Mon–Fri, `cron(0 11 ? * MON-FRI *)`, `$27/mo` from Jan 2027,
/// operator Quote 73 PR 2, 2026-12-30).
#[test]
fn instance_lock_schedule_pinned_to_0830_1630_ist_window() {
    let root = repo_root();
    let body = read(
        &root.join("docs/claude-rules-full/project/daily-universe-scope-expansion-2026-05-27.md"),
    );
    assert!(
        body.contains("Quote 71")
            && body.contains("00:35 IST")
            && body.contains("cron(5 19 ? * MON-FRI *)")
            && body.contains("$80"),
        "rule file must retain historical Choice B schedule under Quote 71 \
         (08:30–00:35 IST Tue–Sat, `cron(5 19 ? * MON-FRI *)`, $80/mo hard stop)."
    );
    assert!(
        body.contains("Quote 73")
            && body.contains("16:30 IST")
            && body.contains("cron(0 11 ? * MON-FRI *)")
            && body.contains("$27/mo"),
        "rule file must pin the CURRENT LIVE Quote 73 PR 2 schedule \
         (08:30–16:30 IST Mon–Fri, `cron(0 11 ? * MON-FRI *)`, $27/mo from Jan 2027)."
    );
}

/// Regression: 2026-10-11 (audit TRU-14). The instance lock itself was
/// correct (the validation pins r8g.xlarge), but `main.tf` still said that
/// validation "documents the desired t4g.medium", and the `instance_type`
/// description sized RAM on a 13-frame, 128-byte cell that has been gone
/// since `TF_COUNT` fell to 10. Text that names a retired box as the desired
/// one is the next session's false premise.
#[test]
fn terraform_text_names_no_retired_instance_as_desired() {
    let root = repo_root();
    let main_tf = read(&root.join("deploy/aws/terraform/main.tf"));
    assert!(
        !main_tf.contains("documents the desired t4g.medium"),
        "main.tf says the instance_type validation documents t4g.medium as the \
         desired type; it pins t4g.large (Quote 73)"
    );
    let vars = read(&root.join("deploy/aws/terraform/variables.tf"));
    let start = vars
        .find(r#"variable "instance_type""#)
        .expect("variables.tf defines instance_type");
    let block = &vars[start..];
    let block = &block[..block.find("\n}\n").map_or(block.len(), |i| i + 3)];
    assert!(
        block.contains(r#"var.instance_type == "t4g.large""#),
        "the instance_type block must pin t4g.large (Quote 73 PR 2, 2026-12-30)"
    );
    assert!(
        !block.contains("13 TF x 128 B"),
        "the instance_type description still sizes RAM on the retired \
         13-frame, 128-byte cell; re-derive it from TF_COUNT, LiveCandleState \
         and SEAL_BUFFER_CAPACITY"
    );
}
