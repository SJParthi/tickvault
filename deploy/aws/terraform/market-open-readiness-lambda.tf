# =============================================================================
# Market-open readiness pager Lambda — daily-universe §19, implemented 2026-07-06
# =============================================================================
# THE GAP THIS CLOSES (zero-page incident leg 2): on 2026-07-06 the box
# launched at 10:04 IST (94 min late); BOTH liveness alarms were latched in
# ALARM from the weekend, so there was no OK->ALARM edge in the actionable
# window -> zero pages. This Lambda is a STATE-check, not an edge-check: at
# 08:45 IST it evaluates raw reality (EC2 state + tv_questdb_disconnected_seconds
# EMF presence) and publishes DIRECTLY to SNS on a bad answer — it cannot be
# defeated by alarm latch history. Implements daily-universe-scope-expansion-2026-05-27.md
# §19 (specified 08:40, never implemented) at the operator-directed 08:45 IST.
#
# DELIBERATE cron collision with start_watchdog_check (same
# first slot, 03:15 UTC MON-FRI, start-watchdog-lambda.tf): when EC2 is down at
# 08:45 BOTH page — the watchdog says "I started it myself" (it has
# StartInstances), readiness says "app will not be ready — watch for the
# started message". Two different actionable statements at T-30 min; on the
# common bad shape (box up late / app hung — the 10:04 case) only the
# readiness pager fires, which is the closed gap.
#
# SEPARATION OF DUTIES: NO ec2:StartInstances here — this Lambda PAGES; the
# start-watchdog HEALS.
# =============================================================================

# ---------------------------------------------------------------------------
# IAM — assume + least-privilege (describe EC2 + read metrics + publish + logs)
# ---------------------------------------------------------------------------

resource "aws_iam_role" "market_open_readiness" {
  name = "tv-${var.environment}-market-open-readiness-lambda"
  assume_role_policy = jsonencode({
    Version = "2012-10-17"
    Statement = [{
      Effect    = "Allow"
      Principal = { Service = "lambda.amazonaws.com" }
      Action    = "sts:AssumeRole"
    }]
  })
}

resource "aws_iam_role_policy" "market_open_readiness" {
  name = "tv-${var.environment}-market-open-readiness-policy"
  role = aws_iam_role.market_open_readiness.id
  policy = jsonencode({
    Version = "2012-10-17"
    Statement = [
      {
        # DescribeInstances has no resource-level scoping in IAM (AWS limitation),
        # so "*" is required. The Lambda only ever reads EC2_INSTANCE_ID.
        Effect   = "Allow"
        Action   = ["ec2:DescribeInstances"]
        Resource = "*"
      },
      {
        # GetMetricData supports NO resource scoping and NO namespace condition
        # key (that key exists only for PutMetricData), so "*" is required.
        # The Lambda only ever reads the single BOOT_METRIC_NAME query
        # (tv_questdb_disconnected_seconds under Quote 73's 3-gauge EMF cap).
        Effect   = "Allow"
        Action   = ["cloudwatch:GetMetricData"]
        Resource = "*"
      },
      {
        Effect   = "Allow"
        Action   = ["sns:Publish"]
        Resource = aws_sns_topic.tv_alerts.arn
      },
      {
        # Wave-26: read the budget-stop latch so a budget-stopped month stays
        # silent instead of paging "trading computer is NOT running" every
        # weekday morning for the rest of the month.
        Effect   = "Allow"
        Action   = ["ssm:GetParameter"]
        Resource = "arn:aws:ssm:${var.aws_region}:${data.aws_caller_identity.current.account_id}:parameter/tickvault-guard/${var.environment}/budget-stop-month"
      },
      {
        Effect = "Allow"
        Action = [
          "logs:CreateLogGroup",
          "logs:CreateLogStream",
          "logs:PutLogEvents",
        ]
        Resource = "arn:aws:logs:${var.aws_region}:*:*"
      }
    ]
  })
}

# ---------------------------------------------------------------------------
# Lambda source — Rust bin (rust-only phase 2b-2 wave 1, 2026-07-18).
#
# The legacy handler (deploy/aws/lambda/market-open-readiness/handler.py)
# was PORTED to Rust — crates/aws-lambdas/src/market_open_readiness.rs
# (lib logic; every legacy test ported to Rust unit tests) +
# src/bin/market_open_readiness.rs (thin bootstrap bin). Behavior parity:
# same classify_readiness verdicts (ready/holiday-silent, not-running /
# not-booted / verify-failed pages, drill page), same 08:25 IST holiday
# self-stop gate, EMF-shipped tv_questdb_disconnected_seconds SampleCount
# metric probe (Wave 58: tv_boot_completed left EMF under Quote 73's 3-gauge
# cap), same ASCII SNS subjects + emoji bodies. The zip is built in CI by the
# build-lambdas job (terraform-apply.yml) into ${path.module}/.lambda-zips/
# before plan/apply; source_code_hash is a digest of the Rust SOURCE (Rust
# builds are not bit-reproducible, so hashing the zip would churn every build
# with zero source change).
# ---------------------------------------------------------------------------

resource "aws_lambda_function" "market_open_readiness" {
  function_name    = "tv-${var.environment}-market-open-readiness"
  role             = aws_iam_role.market_open_readiness.arn
  handler          = "bootstrap"
  runtime          = "provided.al2023"
  architectures    = ["arm64"]
  timeout          = 30
  memory_size      = 128
  filename         = "${path.module}/.lambda-zips/market-open-readiness.zip"
  source_code_hash = chomp(file("${path.module}/.lambda-zips/source.digest"))

  environment {
    variables = {
      EC2_INSTANCE_ID       = aws_instance.tv_app.id
      ALERTS_TOPIC_ARN      = aws_sns_topic.tv_alerts.arn
      METRIC_NAMESPACE      = "Tickvault/Prod"
      BOOT_METRIC_NAME      = "tv_questdb_disconnected_seconds"
      METRIC_HOST           = "tickvault-prod"
      BOOT_LOOKBACK_MINUTES = "10"
      BUDGET_STOP_PARAM     = "/tickvault-guard/${var.environment}/budget-stop-month"
      LOG_LEVEL             = "INFO"
    }
  }

  tags = {
    Name    = "tv-${var.environment}-market-open-readiness"
    Project = "tickvault"
    Layer   = "L1-DETECT"
  }
}

resource "aws_cloudwatch_log_group" "market_open_readiness" {
  name              = "/aws/lambda/tv-${var.environment}-market-open-readiness"
  retention_in_days = 7
  tags = {
    Project = "tickvault"
    Layer   = "L1-DETECT"
  }
}

# ---------------------------------------------------------------------------
# EventBridge schedule — 08:45 IST (03:15 UTC) Mon-Fri
# ---------------------------------------------------------------------------

resource "aws_cloudwatch_event_rule" "market_open_readiness" {
  name                = "tv-${var.environment}-market-open-readiness"
  description         = "08:45 IST (Mon-Fri) market-open readiness pager - daily-universe-scope-expansion §19 (state-check; immune to latched alarms - 2026-07-06 incident)"
  schedule_expression = "cron(15 3 ? * MON-FRI *)"
  # 2026-07-06: explicit state so terraform manages rule state (the Jul-4
  # pause/#1404 incident class - a rule WITHOUT the attribute is not
  # state-managed by the provider).
  state = "ENABLED"
}

resource "aws_cloudwatch_event_target" "market_open_readiness" {
  rule      = aws_cloudwatch_event_rule.market_open_readiness.name
  target_id = "tv-market-open-readiness"
  arn       = aws_lambda_function.market_open_readiness.arn
  input     = jsonencode({ mode = "readiness" })
}

resource "aws_lambda_permission" "market_open_readiness" {
  statement_id  = "AllowExecutionFromEventBridgeReadiness"
  action        = "lambda:InvokeFunction"
  function_name = aws_lambda_function.market_open_readiness.function_name
  principal     = "events.amazonaws.com"
  source_arn    = aws_cloudwatch_event_rule.market_open_readiness.arn
}

# ---------------------------------------------------------------------------
# Watch the watchman — the readiness pager itself failing must page.
# ---------------------------------------------------------------------------

# alarm "market_open_readiness_lambda_errors" REMOVED 2026-11-11 (operator Quote 53, alarm review
# docs/audits/2026-11-alarm-review.md). The comments above are kept as history.


# ---------------------------------------------------------------------------
# 2026-08-25 - "did the readiness check RUN?" (found by the new guard)
#
# The failure mode this closes is specifically a false-OK: this check pages
# when the system is NOT ready, so its silence is the SAME observable as a
# clean pass. An operator who sees nothing before the open cannot tell "checked,
# all good" from "never checked". That ambiguity is the whole reason a
# did-it-run alarm belongs on a check whose success is silent.
#
# 24h window: MON-FRI pre-open cron, so a shorter window breaches every
# weekend.
#
# ok_actions = [] - recovery here means "a datapoint appeared again", which is
# worth seeing in the console and is not worth a second page.
# ---------------------------------------------------------------------------

# alarm "market_open_readiness_not_invoked" REMOVED 2026-11-11 (operator Quote 53, alarm review
# docs/audits/2026-11-alarm-review.md). The comments above are kept as history.
