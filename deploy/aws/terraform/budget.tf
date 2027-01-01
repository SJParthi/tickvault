# Monthly cost budget alarm — fires at 80% forecasted + 100% actual.
#
# Charter authority: daily-universe-scope-expansion-2026-05-27.md §7 Quote 7
# (2026-06-30) — r8g.large weekday-only ~₹2,919/mo incl GST (supersedes the
# 2026-05-29 m8g.large + 2026-05-27 t4g.large + 2026-05-18 t4g.medium locks). The 80%
# forecasted alarm fires early enough that the operator can take action
# (e.g., terminate a rogue stress test) before the bill arrives. The 100%
# actual alarm is the hard "we crossed the budget" signal.
#
# ⚠ CORRECTED 2026-09-06 — the header paragraph immediately below is STALE in
# every figure, and it is written in the PRESENT TENSE, so it reads as current
# configuration rather than as history. The dated OPERATOR RULING entries
# further down are accurate and are kept verbatim per house convention; only
# this banner is added.
#
#   claim in the header below   |  live value (read 2026-09-06)
#   ----------------------------|--------------------------------------------
#   r8g.large                   |  r8g.xlarge (Quote 15, FINALISED)
#   30 GB EBS                   |  600 GB gp3, 6000 IOPS, 500 MiB/s
#   270-hr ceiling              |  08:30-17:30 IST weekdays (~198 hrs)
#   "Limit set to $55"          |  limit_amount = "150"  (line ~187 of this file)
#   "~$29.10 pre-GST"           |  September forecast $142.24
#
# The live EBS line alone is measured by usage type at
# $88.92/mo — 66% of the $135.00 automatic-stop line, before any compute. Full
# measured breakdown and the kill-switch state (both actions STANDBY and ARMED,
# not EXECUTION_FAILURE as several rule files still claim) are recorded in
# .claude/rules/project/dhan-rest-only-noise-lock-2026-07-14.md, same date.
#
# The lockstep this header describes is REAL and INTACT: budget.tf limit_amount,
# budget-guards.tf BUDGET_KILL_USD and budget_digest.rs BUDGET_USD are all 150,
# pinned by crates/aws-lambdas/tests/budget_ceiling_lockstep_guard.rs. Only the
# prose went stale — which is the same failure this repository has now recorded
# four times, and the reason the banner is here instead of a silent edit.
#
# USD vs INR: AWS Budgets uses USD internally (pre-GST). Config: r8g.large,
# 270-hr ceiling, 30 GB EBS, +EIP = ~$29.10 pre-GST (~₹2,919/mo incl. 18%
# GST). Limit set to $55 (raised 2026-06-30 from $25) for honest headroom over
# the real ~$35 total-account spend below — see the cost_filter note. Lambda/
# Telegram/monitoring fan-out are free-tier (₹0). If INR/USD swings >10%, EBS
# grows, or the hour ceiling changes, the operator updates limit_amount AND the
# BUDGET_USD env in budget-guards.tf (the two MUST stay in sync — the digest's
# "% used" reads BUDGET_USD, the kill happens at limit_amount).
#
# 2026-07-15 note (Quote 8 downsize — daily-universe §7): the instance lock is
# now t4g.medium — INTERIM ~$14.67 pre-GST (~₹1,471/mo incl GST at 270 hrs on
# the live 50 GB root). [2026-07-19 correction: live root verified 30 GiB via
# describe-volumes — the 2026-07-13 grow to 50 never physically applied, so the
# interim is ~$12.85 pre-GST (~₹1,289/mo incl GST); see daily-universe §7.]
# limit_amount stays $55 DELIBERATELY (the budget measures
# TOTAL account spend and $55 is honest headroom either way); lowering it toward
# ~$25 post-downsize is an optional follow-up with its own cost note in
# aws-budget.md — remember the BUDGET_USD lockstep above if taken.
#
# 2026-07-19 RULING STEP (daily-universe §0 Quote 9 — hard target < ₹1,000/mo
# incl GST): limit_amount stepped $55 -> $25. Arithmetic: the target ceiling is
# ₹1,000 / 1.18 GST = ₹847 pre-GST / ₹85 per $ ≈ $10/mo — but limit_amount is a
# KILL line (the 90%/100% ACTUAL actions below auto-STOP the box and the
# killswitch Lambda disables the morning start cron), and July 2026 is a MIXED
# month (r8g.large until the 2026-07-15 downsize): projected July EOM ≈ $19-20
# pre-GST (~88 r8g auto-hrs ≈ $7.3 + t4g remainder ≈ $1.5 + EIP $3.60 + EBS
# $2.74 + alarms <=$2.7 + S3/SMS $0.46 + rollback snapshot ≈ $1.1), so $10/$13/
# $18 NOW would cross the 90% kill line mid-July and stop the box. $25 keeps
# the 90% line ($22.5) above the July projection while cutting the ceiling
# 2.2x. Dated ratchet ladder (each step = its own PR + cost note in
# aws-budget.md, keeping the 3-way lockstep: this limit_amount +
# budget-guards.tf BUDGET_KILL_USD + budget_digest.rs BUDGET_USD):
#   $25 (2026-07-19) -> $18 (first full t4g.medium month, Aug 2026; covers the
#   270-hr all-in worst case ~$15.6 post-snapshot-deletion) -> $13 (once the
#   snapshot deletion + chosen alarm trims land) -> $10 (once an
#   operator-gated lever brings the actual bill under ₹1,000).
# Full lever table: aws-budget.md "OPERATOR RULING 2026-07-19".
#
# 2026-07-31 OPERATOR RULING — LIMIT RAISED $25 -> $35 (SUPERSEDES the
# 2026-07-19 downward ratchet ladder above for the CEILING; the sub-₹1,000
# TARGET and the lever table are UNCHANGED and still tracked).
# Operator verbatim (2026-07-31, typed directly in-session, typos preserved):
#   "Raise the limit bro olay?"
#   "Go ahead with recomemdnaetion bro okay?"
#   "nommanaul inptu full yauotmated mtoehrfucekr okay?"
# Incident this answers (live AWS evidence, read 2026-07-31 ~08:00 IST via
# DescribeBudgets + DescribeBudgetActionsForAccount on acct 208384284948):
#   ACTUAL $27.47 vs LIMIT $25.00 = 109.9% — BOTH budget actions (90% and
#   100%, ActionType RUN_SSM_DOCUMENTS / STOP_EC2_INSTANCES on
#   i-0b956d0209231a48b, ApprovalModel AUTOMATIC) were tripped and sitting in
#   status=EXECUTION_FAILURE — i.e. repeatedly trying to auto-stop the prod
#   box mid-session while failing to complete, so the operator got continuous
#   budget alerts and an unreliable box. FORECAST $28.72.
# Why $35 and not $30: the actions fire at 90% and 100% of the NEW limit. At
#   $30 the 90% line is $27.00 — ALREADY below the live $27.47 actual, so the
#   kill would re-trip immediately. At $35 the 90% line is $31.50 and the
#   $28.72 forecast lands at 82% — clear for the remainder of July 2026.
# Standing waste NOT addressed by this raise (~$8.31/mo, measured via Cost
#   Explorer 2026-07-31): Cost-Explorer API polling $2.38 (238 calls @ $0.01),
#   VPC/Elastic-IP $3.55 (release already operator-approved 2026-07-19 Quote
#   10), CloudWatch alarm spend $3.27, Secrets Manager $0.38 (repo standard is
#   free-tier SSM Parameter Store). Cutting those lands ~$19.43/mo, back under
#   even the OLD $25 ceiling — tracked as the follow-up that lets the downward
#   ladder resume.
#
# NO cost_filter (un-blinded 2026-06-30): the budget previously filtered on the
# `Project=tickvault` cost-allocation tag, but that tag was NEVER applied to the
# actual billed resources (EC2/EBS/EIP), so the budget measured ~$0 against the
# real ~$35.68 account spend → the 100%-ACTUAL kill-switch NEVER fired (the
# budget thought we were at 0%). Dropping the filter makes the budget measure
# TOTAL account spend. Safe because this AWS account hosts ONLY tickvault.
resource "aws_budgets_budget" "tv_monthly" {
  # FORCE-RECREATE (2026-06-30): the AWS provider does NOT reliably diff/apply
  # the REMOVAL of a `cost_filter` on an EXISTING budget. PR #1273 deleted the
  # cost_filter block here and was terraform-applied, but the LIVE budget still
  # filters on the inactive `Project=tickvault` cost-allocation tag → it reads
  # ActualSpend ~$0 vs the real ~$36/mo total, so it is frozen at 0% and the
  # 90%/100% STOP_EC2 kill actions can never fire (the killswitch is INERT).
  # A plain `terraform apply` shows NO budget diff and will NOT fix it.
  # The budget `name` is a ForceNew attribute, so renaming it makes terraform
  # DESTROY the stale filtered budget and CREATE a fresh one. Since this code
  # carries NO cost_filter block, the recreated budget measures TOTAL account
  # spend (safe — this AWS account hosts ONLY tickvault) and the kill-switch
  # reads real spend again. The 80/90/100% thresholds, the $55 limit, the
  # STOP_EC2 action targets, and every internal reference (which use the
  # `aws_budgets_budget.tv_monthly.name` attribute, not a hardcoded string)
  # are preserved exactly — the actions re-bind automatically to the new name.
  name        = "tv-${var.environment}-monthly-budget-v2"
  budget_type = "COST"
  # 2026-08-08 OPERATOR RULING (Quote 13) — LIMIT RAISED $35 -> $100.
  # Operator verbatim (typed directly in-session, typos preserved):
  #   "then can we go ahead with r8g x large dude"
  #   "yes dude go ahead but before that provide em tje rpecise detaield lsited plan dude okay?"
  #   "yes raise the ceilign ddue and make it as entirely acceptabel to oru newer requeirmeent dude okau?"
  # Why: the instance moves t4g.large -> r8g.xlarge (4 vCPU / 32 GiB) to serve the
  #   13-timeframe + current-day tick-retention requirement at ~25,000 instruments.
  #   The bill's HIGH estimate is $73.60/mo (see daily-universe-scope-expansion §7
  #   "Bill 2026-08-08"). The budget actions fire at 90% and 100% of the limit, so any
  #   ceiling below ~$82 would trip STOP_EC2_INSTANCES mid-session — exactly the
  #   2026-07-31 failure mode. $100 puts the 90% line at $90, clear of $73.60, while
  #   staying a real guard rather than a rubber stamp.
  # The sub-₹1,000/mo TARGET is formally BREACHED by this ruling (~6x) and the
  #   downward ratchet ladder stays PAUSED — recorded honestly, not silently dropped.
  # FLAGGED, UNRESOLVED: the 2026-07-31 incident above left BOTH actions in
  #   EXECUTION_FAILURE. The 2026-08-08 executing session could NOT verify their
  #   current state (describe-budget-actions-for-budget -> AccessDenied), so whether
  #   the kill switch works AT ALL is Unknown. Raising a ceiling does not repair a
  #   broken action. This needs a live check with budget-action read access before the
  #   safety net can be claimed to function.
  # 2026-08-19 OPERATOR RULING (Quote 17) — LIMIT RAISED $100 -> $130.
  # Operator verbatim (typed directly in-session, typos preserved):
  #   "sow hatevr is eneded raise the ceiling dude okay? just raise whatevr yous aid
  #    and reocmemnded raise it accoridnly diue okay?"
  # Why: the root gp3 volume's IOPS 3000 -> 6000 and throughput 125 -> 500 MiB/s
  #   (variables.tf, same change) cost $15.00 + $15.00 = $30.00/mo, so the bill's
  #   HIGH estimate moves $82.72 -> $112.72. The budget's AUTOMATIC action is
  #   STOP_EC2_INSTANCES at 90% and 100% of THIS limit, so leaving it at $100 would
  #   put the 90% line at $90 — BELOW the new bill — and the safety net would switch
  #   the trading box off mid-session. That is the 2026-07-31 failure mode, caused by
  #   the guard rather than the spend.
  # THE MARGIN IS THINNER THAN THE ONE THIS CHANGE FIXES, and that is stated rather
  #   than glossed: $130 x 0.90 = $117.00 against a $112.72 high estimate leaves
  #   $4.28 of room, where the raise this change was called in to make was worth
  #   $7.28. So the next cost increase of ANY size must raise this ceiling in the
  #   same change; there is no longer room to defer that to a follow-up.
  # The sub-₹1,000/mo TARGET is now breached ~10x (was ~7x) and the downward ratchet
  #   ladder stays PAUSED — recorded honestly, not silently dropped.
  # The FLAGGED, UNRESOLVED item above still stands and is NOT fixed by this raise:
  #   if both actions are still in EXECUTION_FAILURE then the kill switch does not
  #   fire at all, in which case this raise protects against a stop that cannot
  #   happen — safer short-term, worse long-term. Still needs an identity with
  #   budgets:DescribeBudgetActionsForBudget.
  # KEEP IN 4-WAY LOCKSTEP (the header of
  #   crates/aws-lambdas/tests/budget_ceiling_lockstep_guard.rs is authoritative;
  #   this comment previously said 3-way and undercounted site 4):
  #     1. THIS FILE          limit_amount                  (the REAL AWS ceiling)
  #     2. budget-guards.tf   BUDGET_KILL_USD               (injected into the guard Lambda)
  #     3. budget_digest.rs   BUDGET_USD                    (the "% of stop-budget" the operator reads)
  #     4. hard_stop_guard.rs DEFAULT_BUDGET_KILL_USD       (env-missing FALLBACK; must be >= this)
  # 2026-08-25 OPERATOR RULING (Quote 19) — LIMIT RAISED $130 -> $150.
  # Operator verbatim (typed directly in-session, typos preserved):
  #   "see evn if budget ened to be icnreased little bit extra also do it dude but i
  #    just need the O(1) workign solution always dude okay?"
  #   "even if we need to reach the max 150 usd also let su gfo ahead dude but ensure
  #    to achieve alwyas O(1) dude okay?"
  # Recorded in daily-universe-scope-expansion-2026-05-27.md as an authorization that
  #   was deliberately NOT SPENT at the time — the EBS throughput raise it was offered
  #   for was held pending a measurement. This change spends a different, much smaller
  #   part of it, and says so rather than quietly inheriting the headroom.
  #
  # WHY NOW: at $130 the AUTOMATIC STOP_EC2_INSTANCES action fires at 90% = $117.00,
  #   and a maximal month on the current configuration projects $118.28 (22 weekdays
  #   x $4.06 + 8 weekend days x $2.48, from the MEASURED daily series — Aug 21 was
  #   the first full weekday after the 300 GB grow). So the guard was already
  #   $1.28 BELOW a normal high-side month: on a busy month it would switch the
  #   trading box off mid-session, which is the 2026-07-31 failure mode caused by the
  #   guard rather than by the spend. The six `*-not-invoked` alarms added in this
  #   same change add ~$0.60/mo, taking the projection to ~$118.88 and making the
  #   overlap worse, not better.
  # At $150 the 90% line sits at $135.00 — $16.12 clear of the projection, and the
  #   widest real margin this account has had since the ceiling ladder began.
  # STILL A REAL GUARD, not a rubber stamp: $150 is the operator's stated HARD
  #   MAXIMUM, so the ceiling and the cap now coincide instead of the ceiling sitting
  #   ABOVE the cap (which is the gap Quote 18 recorded — a budget that would permit
  #   a month the operator had forbidden before it acted at all). That gap closes here.
  # The sub-₹1,000/mo TARGET is breached ~11x and the downward ratchet ladder stays
  #   PAUSED — recorded honestly, not silently dropped.
  #
  # WHAT THIS DOES NOT FIX, restated because four dated sections now carry it: the
  #   two AWS-NATIVE budget actions were last seen in EXECUTION_FAILURE (2026-07-31)
  #   and `budgets:DescribeBudgetActionsForBudget` is AccessDenied for the agent
  #   identity, so whether THEY fire is still Unknown. What IS now established, and
  #   what those sections overstated, is that this account has a SECOND, independent
  #   kill-switch that does not depend on them at all — `tv_hard_stop_guard`, hourly,
  #   in our own code, with ec2:StopInstances scoped to the prod box. See the dated
  #   correction block in budget-guards.tf. Raising a ceiling still does
  #   not repair a native action; it no longer follows that no switch fires.
  #
  # 2026-09-23 (operator Quote 23, daily-universe §0): $150 -> $225 for
  #   SEPTEMBER 2026 ONLY. Measured live: actual $141.36, forecast $188.45, so a
  #   $150 line would stop the box ~24-25 Sep and hard_stop_guard would disable
  #   the morning start for the rest of the month. 90% of $225 = $202.50 clears
  #   the forecast. From October the EFFECTIVE kill line is clamped back to $150
  #   in hard_stop_guard::effective_budget_kill_usd (UTC billing month), and a
  #   scheduled 1-Oct PR reverts this limit so the native 80%/100% notifications
  #   and the 90%/100% actions return to percentages of $150.
  #
  # 2026-10-01 (audit PR30b, the scheduled revert Quote 23 named): $225 -> $150.
  #   September is over, so the standing ceiling is back in all four lockstep
  #   sites. The native 90% STOP_EC2_INSTANCES line is $135.00 again, BELOW the
  #   code kill line of $150; aws-budget.md records the October projection
  #   (~$150 pre-tax) and that an operator lever is needed to stay under it.
  # 2026-10-13 (operator Quote 30, daily-universe §0): $150 -> $170 so AWS
  #   stays at or under ₹15,000 a month (≈$170 at an Assumed ~₹88/USD).
  #   Measured: October 1-12 = $71.80, projection ~$173-175 at the old
  #   config, so the old native 90% stop ($135) would have stopped the box
  #   around 23 Oct. The 90% early-stop action below is REMOVED in the same
  #   change: the one native stop is at 100% = $170, matching the hourly
  #   guard's line. Disk IOPS 6000 -> 3000 (variables.tf) brings the October
  #   projection to ~$165 (Assumed).
  # 2026-10-28 (operator Quote 45, daily-universe §0): $170 -> $185 for
  #   OCTOBER 2026 only (Budgets API: $157.18 spent, $175.88 forecast). The
  #   Lambda clamps November onward to $75 in code; this native stop moves
  #   to $75 on or after 1 November.
  # 2026-11-02 (operator Quotes 37 and 45, daily-universe §0): the
  # October-only allowance has expired. Apply the already-authorized $75
  # standing native line; the historical Lambda/digest settings remain $185
  # and their unchanged UTC-month clamp already enforces $75 from November
  # (superseded for November 2026 only by the 2026-11-11 entry below).
  # 2026-11-11 (operator Quote 52, daily-universe §0): $75 -> $90 for
  #   NOVEMBER 2026 only (about $21 of the month was two disks attached to
  #   nothing; the owner deletes them in the console). The Lambda clamps
  #   November 2026 to $90 and December onward to $75 in code; this native
  #   stop goes back to "75" on or after 1 December (the lockstep guard
  #   fails the build from December while it still reads 90).
  # 2026-11-11 (operator Quote 54, daily-universe §0, owner card "Cap ₹5,500"):
  #   from 1 December 2026 the standing line is $62 a month, GST included
  #   (about ₹5,500), replacing $75. The Lambda clamps December onward to $62
  #   in code now; this native stop stays "90" until the end of November and
  #   moves to "62" (not "75") in a follow-up change on or after 1 December,
  #   never before (the lockstep guard requires exactly "62" from December).
  # 2026-11-14 (operator Quote 59, daily-universe §0, owner card "$140
  #   (Recommended)"): November 2026 only, $90 -> $140, so the box keeps running
  #   ($60.83 spent by 14 Nov, AWS forecast $126). From 1 December this native
  #   stop moves to "62" exactly as Quote 54 set (follow-up on or after 1 Dec).
  # 2026-12-02 (Quote 54/59 scheduled cutover): November $140 allowance expired;
  #   standing native stop moves to $62 (incl. 18% GST) matching the guard Lambda.
  # 2026-12-14 (operator Quote 66, daily-universe §0): $62 -> $54 (incl. 18% GST)
  #   so AWS stays strictly <= ₹5,000/month at ₹92.19/USD ($54.00 * ₹92.19 = ₹4,978)
  #   without downgrading r8g.large / 150 GB gp3 / EIP or dropping any failure-mode
  #   monitoring (funded by CloudWatch sparse > 0 filters, EMF 23->9, and errcode
  #   alarm consolidation in the same change).
  # 2026-12-24 (operator Quote 67, daily-universe §0): December 2026 only, $54 -> $66,
  #   so the box records the last four trading days ($47.32 spent, about $63
  #   expected; the month passes $54 even with the box off). On or after
  #   1 January 2027 this returns to "54" (the lockstep guard fails every PR
  #   until it does; the guard Lambda clamps January to $54 by itself).
  # 2026-12-27 (operator Quote 71, daily-universe §0): standing ceiling raised
  #   to $80/mo (incl. 18% GST: $80.00 * ₹92.19 = ₹7,375.20 <= ₹7,500/mo) for
  #   MCX Choice B (daily EC2 stop moved 16:30 -> 00:35 IST Tue-Sat; +8h05m/day).
  #   Supersedes both the $54 standing line (Quote 66) and the $66 December-only
  #   allowance (Quote 67). Matches hard_stop_guard.rs STANDING_BUDGET_KILL_USD
  #   and DECEMBER_2026_KILL_USD (both 80.0); pinned by budget_ceiling_lockstep_guard.
  # 2027-01-01 (operator Quote 73, daily-universe §0): $80 -> $27, GST included, the
  #   January flip that quote orders. hard_stop_guard.rs clamps January to $27 already.
  limit_amount      = "27"
  limit_unit        = "USD"
  time_unit         = "MONTHLY"
  time_period_start = "2026-05-01_00:00"

  # 80% forecasted = early warning. GAP 2 fix (2026-07-03): the audit found
  # this was EMAIL-ONLY (and the live email subscription showed Deleted), so
  # the operator's earliest budget signal never reached Telegram. Publishing
  # to tv-prod-alerts routes it through the same SNS -> Telegram webhook as
  # every other alert. Email stays as belt-and-suspenders.
  notification {
    comparison_operator        = "GREATER_THAN"
    threshold                  = 80
    threshold_type             = "PERCENTAGE"
    notification_type          = "FORECASTED"
    subscriber_email_addresses = [var.operator_email]
    subscriber_sns_topic_arns  = [aws_sns_topic.tv_alerts.arn]
  }

  # 100% actual = hard crossing → BOTH email AND the kill-switch SNS
  # topic (so the dedicated Lambda in budget-killswitch-lambda.tf stops
  # the EC2 instance + pages operator via Telegram). Email stays as
  # belt-and-suspenders alongside the automated cooldown.
  notification {
    comparison_operator        = "GREATER_THAN"
    threshold                  = 100
    threshold_type             = "PERCENTAGE"
    notification_type          = "ACTUAL"
    subscriber_email_addresses = [var.operator_email]
    subscriber_sns_topic_arns  = [aws_sns_topic.tv_budget_kill.arn]
  }
}

# ---------------------------------------------------------------------------
# tv_alerts topic policy — AWS Budgets must be ALLOWED to publish (GAP 2).
# ---------------------------------------------------------------------------
# AWS Budgets validates it can publish to any subscriber_sns_topic_arns; the
# tv_budget_kill topic already carries such a policy (budget-killswitch-
# lambda.tf) — tv_alerts had only the implicit default. Attaching a custom
# policy REPLACES the default, so the default owner statement + an explicit
# CloudWatch-alarms statement are preserved alongside the budgets grant
# (every CloudWatch alarm in this stack publishes to tv_alerts).
data "aws_iam_policy_document" "tv_alerts_topic_policy" {
  # Mirror of the AWS default topic policy (account-owner access) so nothing
  # that worked under the implicit default breaks.
  statement {
    sid    = "DefaultOwnerAccess"
    effect = "Allow"
    actions = [
      "SNS:GetTopicAttributes",
      "SNS:SetTopicAttributes",
      "SNS:AddPermission",
      "SNS:RemovePermission",
      "SNS:DeleteTopic",
      "SNS:Subscribe",
      "SNS:ListSubscriptionsByTopic",
      "SNS:Publish",
    ]
    principals {
      type        = "AWS"
      identifiers = ["*"]
    }
    condition {
      test     = "StringEquals"
      variable = "AWS:SourceOwner"
      values   = [data.aws_caller_identity.current.account_id]
    }
    resources = [aws_sns_topic.tv_alerts.arn]
  }

  # GAP 2: the 80% FORECASTED early-warning notification above publishes here.
  statement {
    sid     = "AllowBudgetsPublish"
    effect  = "Allow"
    actions = ["sns:Publish"]
    principals {
      type        = "Service"
      identifiers = ["budgets.amazonaws.com"]
    }
    condition {
      test     = "StringEquals"
      variable = "aws:SourceAccount"
      values   = [data.aws_caller_identity.current.account_id]
    }
    resources = [aws_sns_topic.tv_alerts.arn]
  }

  # Explicit CloudWatch-alarms grant — kept alongside the owner statement so
  # alarm -> tv_alerts publishes are unambiguous under the custom policy.
  statement {
    sid     = "AllowCloudWatchAlarmsPublish"
    effect  = "Allow"
    actions = ["sns:Publish"]
    principals {
      type        = "Service"
      identifiers = ["cloudwatch.amazonaws.com"]
    }
    condition {
      test     = "StringEquals"
      variable = "aws:SourceAccount"
      values   = [data.aws_caller_identity.current.account_id]
    }
    resources = [aws_sns_topic.tv_alerts.arn]
  }
}

resource "aws_sns_topic_policy" "tv_alerts" {
  arn    = aws_sns_topic.tv_alerts.arn
  policy = data.aws_iam_policy_document.tv_alerts_topic_policy.json
}

output "monthly_budget_name" {
  description = "AWS Budget name — visible at Billing > Budgets"
  value       = aws_budgets_budget.tv_monthly.name
}

# ---------------------------------------------------------------------------
# Native AWS Budget Action — RUN_SSM_DOCUMENTS AWS-StopEC2Instance
# ---------------------------------------------------------------------------
# Belt-and-suspenders to the budget-killswitch Lambda (budget-killswitch-lambda.tf).
# AWS Budgets itself executes the AWS-managed SSM Automation document
# `AWS-StopEC2Instance` against the tv-app box when the budget crosses its
# threshold — a native AWS guarantee that does NOT depend on the SNS→Lambda
# path staying healthy. Two actions: a 90% ACTUAL early stop and a 100% ACTUAL
# hard stop. Both AUTOMATIC (no operator approval) so the box can NEVER cross
# the ceiling and keep billing.

# IAM role AWS Budgets + SSM Automation assume to run AWS-StopEC2Instance.
# AWS Budgets assumes this role to call ssm:StartAutomationExecution and passes
# the same role to SSM Automation via AutomationAssumeRole, so BOTH
# budgets.amazonaws.com and ssm.amazonaws.com must be trusted (missing
# ssm.amazonaws.com caused RUN_SSM_DOCUMENTS EXECUTION_FAILURE).
data "aws_iam_policy_document" "budget_action_assume" {
  statement {
    effect  = "Allow"
    actions = ["sts:AssumeRole"]
    principals {
      type        = "Service"
      identifiers = ["budgets.amazonaws.com", "ssm.amazonaws.com"]
    }
    condition {
      test     = "StringEquals"
      variable = "aws:SourceAccount"
      values   = [data.aws_caller_identity.current.account_id]
    }
  }
}

resource "aws_iam_role" "budget_action" {
  name               = "tv-${var.environment}-budget-action"
  assume_role_policy = data.aws_iam_policy_document.budget_action_assume.json
}

data "aws_iam_policy_document" "budget_action_permissions" {
  # Run the AWS-managed Stop automation document. IAM evaluates
  # ssm:StartAutomationExecution against the automation-definition, document,
  # and automation-execution ARNs (see main.tf CloudTrail note).
  statement {
    sid     = "RunStopEc2Automation"
    effect  = "Allow"
    actions = ["ssm:StartAutomationExecution"]
    resources = [
      "arn:aws:ssm:${var.aws_region}::automation-definition/AWS-StopEC2Instance:*",
      "arn:aws:ssm:${var.aws_region}::document/AWS-StopEC2Instance",
      "arn:aws:ssm:${var.aws_region}:${data.aws_caller_identity.current.account_id}:automation-execution/*",
    ]
  }
  # Poll execution progress of the automation started above.
  statement {
    sid       = "PollStopEc2Automation"
    effect    = "Allow"
    actions   = ["ssm:GetAutomationExecution"]
    resources = ["arn:aws:ssm:${var.aws_region}:${data.aws_caller_identity.current.account_id}:automation-execution/*"]
  }
  # Stop the tv-app box ONLY (ARN-scoped, like the killswitch Lambda).
  # Until 2026-10-04 this statement carried resources = ["*"] beside this
  # same comment, so the role could stop ANY instance in the account. The
  # stop is now pinned to the tv-app ARN with the account ID included.
  statement {
    sid       = "StopTvAppOnly"
    effect    = "Allow"
    actions   = ["ec2:StopInstances"]
    resources = ["arn:aws:ec2:${var.aws_region}:${data.aws_caller_identity.current.account_id}:instance/${aws_instance.tv_app.id}"]
  }
  # The automation polls the instance state while it stops. EC2 Describe
  # calls do not support resource-level permissions, so they stay on "*";
  # they are read-only.
  statement {
    sid       = "DescribeForStopAutomation"
    effect    = "Allow"
    actions   = ["ec2:DescribeInstances", "ec2:DescribeInstanceStatus"]
    resources = ["*"]
  }
  # SSM Automation passes this same role onward (restricted to ssm.amazonaws.com).
  statement {
    sid       = "PassRoleToSsm"
    effect    = "Allow"
    actions   = ["iam:PassRole"]
    resources = [aws_iam_role.budget_action.arn]
    condition {
      test     = "StringEquals"
      variable = "iam:PassedToService"
      values   = ["ssm.amazonaws.com"]
    }
  }
}

resource "aws_iam_role_policy" "budget_action" {
  name   = "tv-${var.environment}-budget-action-policy"
  role   = aws_iam_role.budget_action.id
  policy = data.aws_iam_policy_document.budget_action_permissions.json
}

# 100% ACTUAL — hard stop the box (the never-cross floor).
resource "aws_budgets_budget_action" "stop_at_100" {
  budget_name        = aws_budgets_budget.tv_monthly.name
  action_type        = "RUN_SSM_DOCUMENTS"
  approval_model     = "AUTOMATIC"
  execution_role_arn = aws_iam_role.budget_action.arn
  notification_type  = "ACTUAL"

  action_threshold {
    action_threshold_type  = "PERCENTAGE"
    action_threshold_value = 100
  }

  definition {
    ssm_action_definition {
      action_sub_type = "STOP_EC2_INSTANCES"
      region          = var.aws_region
      instance_ids    = [aws_instance.tv_app.id]
    }
  }

  subscriber {
    address           = var.operator_email
    subscription_type = "EMAIL"
  }
}

# 2026-10-13 (operator Quote 30): the 90% ACTUAL early-stop action
# (`stop_at_90`) is REMOVED. At $170 it would stop the box at $153, about
# ₹13,500, below the owner's ₹15,000 line. The one native stop is
# `stop_at_100` above. Re-adding a native stop below 100% needs a fresh dated
# quote (Quote 30 REJECT list).
