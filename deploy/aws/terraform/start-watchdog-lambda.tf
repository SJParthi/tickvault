# Instance start-watchdog Lambda — answers "who monitors the 08:30 start?".
#
# 2026-06-02 incident: the EventBridge -> SSM-Automation 08:30 start silently
# failed and NOTHING alerted the operator until he noticed by hand.
# 2026-06-10 REPEAT: same silent start failure; the operator's manual 08:43
# start beat the 08:45 check, so detection alone stayed silent and the broken
# start path went unflagged. The Lambda therefore now (a) SELF-HEALS — issues
# ec2:StartInstances itself when the box is down at 08:45 — and (b) flags a
# running-but-launched-LATE box so a masked auto-start failure still pages.
# aws-autopilot (GitHub Actions, every 15 min) also covers it, but depends on
# the GH runner firing. This Lambda is the AWS-native belt-and-suspenders: it
# runs IN AWS, so it detects AND heals even if GitHub Actions is down.
#
# Two EventBridge schedules invoke the same Lambda with a `mode` input:
#   * ping  @ 03:00 UTC = 08:30 IST (fires with daily_start) -> positive
#     "start triggered" Telegram.
#   * check @ 03:15 UTC = 08:45 IST -> ec2:DescribeInstances; if NOT running,
#     ec2:StartInstances (self-heal) + Severity::Critical Telegram. If running
#     but LaunchTime is after 03:05 UTC, a "started late" warning. Silent only
#     when the box came up on time.
#     The same rule fires again every 5 minutes until 03:45 UTC = 09:15 IST
#     (2026-12-24): a box still down (AWS had no capacity, a throttled start)
#     is started again. A retry never pages; the 08:45 check already did.
#
# Cost: 8 invokes/weekday (~176/mo) — free tier (1M req/mo). Effectively ₹0.

# ---------------------------------------------------------------------------
# IAM — assume + least-privilege (describe EC2 + publish to tv_alerts + logs)
# ---------------------------------------------------------------------------

resource "aws_iam_role" "start_watchdog" {
  name = "tv-${var.environment}-start-watchdog-lambda"
  assume_role_policy = jsonencode({
    Version = "2012-10-17"
    Statement = [{
      Effect    = "Allow"
      Principal = { Service = "lambda.amazonaws.com" }
      Action    = "sts:AssumeRole"
    }]
  })
}

resource "aws_iam_role_policy" "start_watchdog" {
  name = "tv-${var.environment}-start-watchdog-policy"
  role = aws_iam_role.start_watchdog.id
  policy = jsonencode({
    Version = "2012-10-17"
    Statement = [
      {
        # DescribeInstances has no resource-level scoping in IAM (AWS limitation),
        # so "*" is required. The Lambda only ever reads EC2_INSTANCE_ID.
        # DescribeAddresses (Quote 68 step 3) has none either.
        Effect   = "Allow"
        Action   = ["ec2:DescribeInstances", "ec2:DescribeAddresses"]
        Resource = "*"
      },
      {
        # Self-heal (2026-06-10 incident, repeat of 2026-06-02): when the
        # 08:45 IST check finds the box not running, the watchdog issues
        # StartInstances itself instead of only paging. Same evening, the
        # 16:30 stop ALSO silently failed (box still running at 18:18 IST),
        # so the 16:45 stop_check gained StopInstances on the same terms.
        # Scoped to the one tv-app instance — this Lambda can touch
        # nothing else.
        Effect   = "Allow"
        Action   = ["ec2:StartInstances", "ec2:StopInstances"]
        Resource = "arn:aws:ec2:${var.aws_region}:${data.aws_caller_identity.current.account_id}:instance/${aws_instance.tv_app.id}"
      },
      {
        # Quote 68 step 3 (mode address_check): put the kept fixed address
        # back on the server when Dhan refuses the random one. Exactly that
        # address, this server and its one network interface. No allocate,
        # release or disassociate: it can only attach.
        Effect = "Allow"
        Action = ["ec2:AssociateAddress"]
        Resource = concat(
          aws_eip.tv_app[*].arn,
          [
            "arn:aws:ec2:${var.aws_region}:${data.aws_caller_identity.current.account_id}:instance/${aws_instance.tv_app.id}",
            "arn:aws:ec2:${var.aws_region}:${data.aws_caller_identity.current.account_id}:network-interface/${aws_instance.tv_app.primary_network_interface_id}",
          ],
        )
      },
      {
        # Quote 69 row 10: is the 08:30 start switched off? Read-only.
        Effect   = "Allow"
        Action   = ["events:DescribeRule"]
        Resource = aws_cloudwatch_event_rule.daily_start.arn
      },
      {
        Effect   = "Allow"
        Action   = ["sns:Publish"]
        Resource = aws_sns_topic.tv_alerts.arn
      },
      {
        # Curfew guard keep-alive override (2026-07-03 operator directive):
        # the hourly curfew_check reads /tickvault/<env>/keep-alive-until to
        # decide whether an out-of-hours running box is deliberate.
        # NSE-holiday intentional-stop marker (2026-07-07 round-3 review
        # fix): the 08:45 check reads /tickvault/<env>/holiday-stop-date
        # (stamped by the holiday gate before its holiday
        # self-stop) so it never "heals" an intentional holiday stop — that
        # self-start both false-paged every holiday and fed the restart war
        # racing the 09:20 IST alarm-gate sample. Read-only, scoped to
        # exactly the parameters listed here.
        Effect = "Allow"
        Action = ["ssm:GetParameter"]
        Resource = [
          "arn:aws:ssm:${var.aws_region}:${data.aws_caller_identity.current.account_id}:parameter/tickvault/${var.environment}/keep-alive-until",
          "arn:aws:ssm:${var.aws_region}:${data.aws_caller_identity.current.account_id}:parameter/tickvault/${var.environment}/holiday-stop-date",
          # Audit PR30: the budget-stop latch (read-only here).
          "arn:aws:ssm:${var.aws_region}:${data.aws_caller_identity.current.account_id}:parameter/tickvault-guard/${var.environment}/budget-stop-month",
          # Quote 69 row 10: the stopped-by-owner note (read-only here).
          "arn:aws:ssm:${var.aws_region}:${data.aws_caller_identity.current.account_id}:parameter/tickvault-guard/${var.environment}/owner-stop-day",
          # Operator Quote 31 (2026-10-21): the app's drain hold (read-only
          # here). The 16:30 daily_stop, 16:45 stop_check and hourly curfew
          # leave the box up while it is fresh; never past 07:30 IST.
          "arn:aws:ssm:${var.aws_region}:${data.aws_caller_identity.current.account_id}:parameter/tickvault/${var.environment}/drain-hold",
          # Quote 68 step 3: the app's proof that Dhan accepts the server's
          # public address (read-only here).
          "arn:aws:ssm:${var.aws_region}:${data.aws_caller_identity.current.account_id}:parameter/tickvault/${var.environment}/feed-address-status",
        ]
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
# Lambda source — Rust bin (rust-only phase 2b-2 wave 2, 2026-07-18).
#
# The legacy handler (deploy/aws/lambda/start-watchdog/handler.py) was
# PORTED to Rust — crates/aws-lambdas/src/start_watchdog.rs (lib logic;
# all 31 legacy tests ported 1:1 to Rust unit tests) +
# src/bin/start_watchdog.rs (thin bootstrap bin). Behavior parity: same
# mode dispatch (ping/check/stop_check/curfew_check), same SNS
# Subject/Message strings, same IST curfew math (08:00-17:00 Mon-Fri),
# same keep-alive/holiday-stop SSM semantics, same 45-min launch grace.
# The zip is built in CI by the build-lambdas job (terraform-apply.yml)
# into ${path.module}/.lambda-zips/ before plan/apply; source_code_hash is
# a digest of the Rust SOURCE (Rust builds are not bit-reproducible, so
# hashing the zip would churn every build with zero source change).
# ---------------------------------------------------------------------------

resource "aws_lambda_function" "start_watchdog" {
  function_name    = "tv-${var.environment}-start-watchdog"
  role             = aws_iam_role.start_watchdog.arn
  handler          = "bootstrap"
  runtime          = "provided.al2023"
  architectures    = ["arm64"]
  timeout          = 60
  memory_size      = 128
  filename         = "${path.module}/.lambda-zips/start-watchdog.zip"
  source_code_hash = chomp(file("${path.module}/.lambda-zips/source.digest"))

  environment {
    variables = {
      EC2_INSTANCE_ID  = aws_instance.tv_app.id
      ALERTS_TOPIC_ARN = aws_sns_topic.tv_alerts.arn
      # The morning notification opens the same portal as deployment announcements.
      OPERATOR_PORTAL_URL = var.enable_operator_control_lambda ? aws_apigatewayv2_stage.operator_control[0].invoke_url : ""
      LOG_LEVEL           = "INFO"
      # Curfew keep-alive override param (ISO timestamp; operator/portal sets
      # it to run the box out of hours without the curfew guard stopping it).
      KEEP_ALIVE_PARAM = "/tickvault/${var.environment}/keep-alive-until"
      # NSE-holiday intentional-stop marker (2026-07-07 round-3 review fix):
      # the holiday gate stamps today's IST date here before its self-stop;
      # the 08:45 check skips the self-start + Critical page when it matches.
      HOLIDAY_STOP_PARAM = "/tickvault/${var.environment}/holiday-stop-date"
      # Audit PR30: the budget-stop latch — the 08:45 check skips the
      # self-start while it names the current UTC billing month.
      BUDGET_STOP_PARAM = "/tickvault-guard/${var.environment}/budget-stop-month"
      # Quote 69 row 10: the owner's own stop, and the rule whose DISABLED
      # state keeps that stop past the next 08:30.
      OWNER_STOP_PARAM = "/tickvault-guard/${var.environment}/owner-stop-day"
      DAILY_START_RULE = aws_cloudwatch_event_rule.daily_start.name
      # Operator Quote 31 (2026-10-21): the app's drain hold (JSON, written
      # by the box while the day's data is still going into the database).
      DRAIN_HOLD_PARAM = "/tickvault/${var.environment}/drain-hold"
      # Plan item J8: the NSE Muhurat sessions (var.muhurat_sessions), read by
      # the muhurat_check mode and the curfew.
      MUHURAT_SESSIONS = local.muhurat_sessions_env
      # Quote 68 step 3 (mode address_check): the kept fixed address, empty
      # when none is kept (the check then does nothing), and the app's proof.
      KEPT_EIP_ALLOCATION_ID = var.enable_eip ? aws_eip.tv_app[0].id : ""
      FEED_ADDRESS_PARAM     = "/tickvault/${var.environment}/feed-address-status"
    }
  }

  tags = {
    Name    = "tv-${var.environment}-start-watchdog"
    Project = "tickvault"
    Layer   = "L1-DETECT"
  }
}

resource "aws_cloudwatch_log_group" "start_watchdog" {
  name              = "/aws/lambda/tv-${var.environment}-start-watchdog"
  retention_in_days = 7
  tags = {
    Project = "tickvault"
    Layer   = "L1-DETECT"
  }
}

# ---------------------------------------------------------------------------
# EventBridge schedules — ping (08:30 IST) + check (08:45 IST, retries to 09:15 IST), weekdays
# ---------------------------------------------------------------------------

resource "aws_cloudwatch_event_rule" "start_watchdog_ping" {
  name                = "tv-${var.environment}-start-watchdog-ping"
  description         = "08:30 IST (Mon-Fri) positive 'instance start triggered' Telegram"
  schedule_expression = "cron(0 3 ? * MON-FRI *)"
  # RESUME 2026-07-06 per operator GO (moved up from Thu Jul 9): explicit state
  # so terraform re-enables this rule. The Jul 4 pause set state = "DISABLED";
  # the #1404 revert REMOVED the attribute, and with `state` absent the AWS
  # provider stops managing rule state - the rule stayed DISABLED on AWS.
  state = "ENABLED"
}

resource "aws_cloudwatch_event_rule" "start_watchdog_check" {
  # KEEP IN LOCKSTEP with start_watchdog.rs START_CHECK_UTC_MINUTE,
  # START_RETRY_INTERVAL_MINUTES and START_RETRY_LAST_UTC_MINUTE: only the
  # first slot pages (stop_window_lockstep_guard.rs pins the list).
  name                = "tv-${var.environment}-start-watchdog-check"
  description         = "08:45 IST (Mon-Fri) verify the box actually started, page if not; retry the start every 5 min until 09:15 IST"
  schedule_expression = "cron(15,20,25,30,35,40,45 3 ? * MON-FRI *)"
  # RESUME 2026-07-06 per operator GO (moved up from Thu Jul 9): explicit state
  # so terraform re-enables this rule. The Jul 4 pause set state = "DISABLED";
  # the #1404 revert REMOVED the attribute, and with `state` absent the AWS
  # provider stops managing rule state - the rule stayed DISABLED on AWS.
  state = "ENABLED"
}

resource "aws_cloudwatch_event_target" "start_watchdog_ping" {
  rule      = aws_cloudwatch_event_rule.start_watchdog_ping.name
  target_id = "start-watchdog-ping"
  arn       = aws_lambda_function.start_watchdog.arn
  input     = jsonencode({ mode = "ping" })
}

resource "aws_cloudwatch_event_target" "start_watchdog_check" {
  rule      = aws_cloudwatch_event_rule.start_watchdog_check.name
  target_id = "start-watchdog-check"
  arn       = aws_lambda_function.start_watchdog.arn
  input     = jsonencode({ mode = "check" })
}

resource "aws_lambda_permission" "start_watchdog_ping" {
  statement_id  = "AllowExecutionFromEventBridgePing"
  action        = "lambda:InvokeFunction"
  function_name = aws_lambda_function.start_watchdog.function_name
  principal     = "events.amazonaws.com"
  source_arn    = aws_cloudwatch_event_rule.start_watchdog_ping.arn
}

resource "aws_lambda_permission" "start_watchdog_check" {
  statement_id  = "AllowExecutionFromEventBridgeCheck"
  action        = "lambda:InvokeFunction"
  function_name = aws_lambda_function.start_watchdog.function_name
  principal     = "events.amazonaws.com"
  source_arn    = aws_cloudwatch_event_rule.start_watchdog_check.arn
}

# 00:35 IST Tue-Sat daily stop (19:05 UTC Mon-Fri; moved from 16:30 IST on
# 2026-12-27 per operator Quote 71, MCX Choice B) — operator Quote 31
# (2026-10-21). The RULE stays in main.tf
# (aws_cloudwatch_event_rule.daily_stop, cron(5 19 ? * MON-FRI *));
# its target moved here from the SSM stop automation, which could not see the
# app's drain hold. mode "daily_stop" stops the box unless a fresh hold says
# the day's data is still going into the database (never past 07:30 IST).
# Same retry ladder and dead-letter queue as before.
resource "aws_cloudwatch_event_target" "daily_stop" {
  rule      = aws_cloudwatch_event_rule.daily_stop.name
  target_id = "stop-instance"
  arn       = aws_lambda_function.start_watchdog.arn
  input     = jsonencode({ mode = "daily_stop" })

  retry_policy {
    maximum_retry_attempts       = 5
    maximum_event_age_in_seconds = 600
  }

  dead_letter_config {
    arn = aws_sqs_queue.eventbridge_dlq.arn
  }
}

resource "aws_lambda_permission" "start_watchdog_daily_stop" {
  statement_id  = "AllowExecutionFromEventBridgeDailyStop"
  action        = "lambda:InvokeFunction"
  function_name = aws_lambda_function.start_watchdog.function_name
  principal     = "events.amazonaws.com"
  source_arn    = aws_cloudwatch_event_rule.daily_stop.arn
}

# 16:45 IST stop-check (11:15 UTC Mon-Fri) — restored 2026-12-30 per operator
# Quote 73 (was 00:50 IST under Quote 71 MCX). Verifies the 16:30 daily_stop
# actually stopped the box; self-heals (stop) ONLY when the box has been running
# since before 16:30 — a manual post-stop start is never touched.
resource "aws_cloudwatch_event_rule" "start_watchdog_stop_check" {
  name        = "tv-${var.environment}-start-watchdog-stop-check"
  description = "16:45 IST (11:15 UTC Mon-Fri) verify the box actually stopped; self-heal + page if not"
  # 2026-08-08 (operator Quote 14): 16:45 -> 17:45 IST.
  # 2026-10-22 (operator Quote 37, plan item 64): back to 16:45 IST.
  # 2026-12-27 (operator Quote 71, MCX Choice B): 16:45 -> 00:50 IST Tue-Sat.
  # 2026-12-30 (operator Quote 73, sub-₹2,500/mo stack): back to 16:45 IST
  # (11:15 UTC Mon-Fri), pinned to shutdown_class.rs stop + 900 s.
  schedule_expression = "cron(15 11 ? * MON-FRI *)"
  state               = "ENABLED"
}

resource "aws_cloudwatch_event_target" "start_watchdog_stop_check" {
  rule      = aws_cloudwatch_event_rule.start_watchdog_stop_check.name
  target_id = "start-watchdog-stop-check"
  arn       = aws_lambda_function.start_watchdog.arn
  input     = jsonencode({ mode = "stop_check" })
}

resource "aws_lambda_permission" "start_watchdog_stop_check" {
  statement_id  = "AllowExecutionFromEventBridgeStopCheck"
  action        = "lambda:InvokeFunction"
  function_name = aws_lambda_function.start_watchdog.function_name
  principal     = "events.amazonaws.com"
  source_arn    = aws_cloudwatch_event_rule.start_watchdog_stop_check.arn
}

# Hourly out-of-hours CURFEW guard — operator directive 2026-07-03. Fires every
# hour; the HANDLER gates itself so it NEVER acts inside 08:00-16:30 IST
# (02:30-11:00 UTC inclusive, trading weekdays Mon-Fri UTC — restored from
# 00:35 IST on 2026-12-30 per Quote 73). Outside it a running box with no
# keep-alive override and past the 45-min launch grace is stopped + paged.
resource "aws_cloudwatch_event_rule" "start_watchdog_curfew_check" {
  name                = "tv-${var.environment}-start-watchdog-curfew-check"
  description         = "Hourly out-of-hours curfew: stop a forgotten manually-started box (keep-alive override honored)"
  schedule_expression = "cron(5 * * * ? *)"
  state               = "ENABLED"
}

resource "aws_cloudwatch_event_target" "start_watchdog_curfew_check" {
  rule      = aws_cloudwatch_event_rule.start_watchdog_curfew_check.name
  target_id = "start-watchdog-curfew-check"
  arn       = aws_lambda_function.start_watchdog.arn
  input     = jsonencode({ mode = "curfew_check" })
}

resource "aws_lambda_permission" "start_watchdog_curfew_check" {
  statement_id  = "AllowExecutionFromEventBridgeCurfewCheck"
  action        = "lambda:InvokeFunction"
  function_name = aws_lambda_function.start_watchdog.function_name
  principal     = "events.amazonaws.com"
  source_arn    = aws_cloudwatch_event_rule.start_watchdog_curfew_check.arn
}

# Post-close 10-minute drain-hold sweep (16:55-17:55 IST = 11:25-12:25 UTC
# Mon-Fri; restored from 01:00-01:55 IST on 2026-12-30 per Quote 73).
# :50 UTC is omitted to avoid exact collision with tv_hard_stop_guard; 12:05 UTC
# is omitted so it never overlaps the hourly cron(5 * * * ? *) curfew rule.
resource "aws_cloudwatch_event_rule" "start_watchdog_post_close_sweep_11" {
  name                = "tv-${var.environment}-start-watchdog-post-close-sweep-11"
  description         = "16:55-17:25 IST (11:25,11:35,11:45,11:55 UTC Mon-Fri; avoids :50 collision with tv_hard_stop_guard) stop box promptly once drain-hold ends"
  schedule_expression = "cron(25,35,45,55 11 ? * MON-FRI *)"
  state               = "ENABLED"
}

resource "aws_cloudwatch_event_target" "start_watchdog_post_close_sweep_11" {
  rule      = aws_cloudwatch_event_rule.start_watchdog_post_close_sweep_11.name
  target_id = "start-watchdog-post-close-sweep-11"
  arn       = aws_lambda_function.start_watchdog.arn
  input     = jsonencode({ mode = "curfew_check" })
}

resource "aws_lambda_permission" "start_watchdog_post_close_sweep_11" {
  statement_id  = "AllowExecutionFromEventBridgePostCloseSweep11"
  action        = "lambda:InvokeFunction"
  function_name = aws_lambda_function.start_watchdog.function_name
  principal     = "events.amazonaws.com"
  source_arn    = aws_cloudwatch_event_rule.start_watchdog_post_close_sweep_11.arn
}

resource "aws_cloudwatch_event_rule" "start_watchdog_post_close_sweep_12" {
  name                = "tv-${var.environment}-start-watchdog-post-close-sweep-12"
  description         = "17:45-17:55 IST (12:15,12:25 UTC Mon-Fri; avoids 12:05 hourly curfew overlap) stop box promptly once late drain-hold ends"
  schedule_expression = "cron(15,25 12 ? * MON-FRI *)"
  state               = "ENABLED"
}

resource "aws_cloudwatch_event_target" "start_watchdog_post_close_sweep_12" {
  rule      = aws_cloudwatch_event_rule.start_watchdog_post_close_sweep_12.name
  target_id = "start-watchdog-post-close-sweep-12"
  arn       = aws_lambda_function.start_watchdog.arn
  input     = jsonencode({ mode = "curfew_check" })
}

resource "aws_lambda_permission" "start_watchdog_post_close_sweep_12" {
  statement_id  = "AllowExecutionFromEventBridgePostCloseSweep12"
  action        = "lambda:InvokeFunction"
  function_name = aws_lambda_function.start_watchdog.function_name
  principal     = "events.amazonaws.com"
  source_arn    = aws_cloudwatch_event_rule.start_watchdog_post_close_sweep_12.arn
}

# NSE Muhurat sessions — plan item J8 (owner 2026-10-26: "yes capture
# muhurat"). The weekday 08:30 start and 16:30 stop never run on a weekend
# Muhurat date (2026: Sunday 2026-11-08), so each configured date gets ONE
# dated rule (day, month and year in the cron, never a weekly weekend cron):
# every 15 minutes from 00:00 to 18:45 UTC (05:30 IST to 00:15 IST the next
# day). The handler starts the box 60 minutes before the session, stops the
# box it started 60 minutes after it, and does nothing outside that window.
# While the session times are empty it logs a coded config error and does not
# start the box. Cost: 76 invokes per Muhurat date, free tier.
locals {
  muhurat_sessions_env = join(";", [
    for s in var.muhurat_sessions : "${s.date}@${s.session_start_ist}-${s.session_end_ist}"
  ])
  muhurat_dates = { for s in var.muhurat_sessions : s.date => s }
}

resource "aws_cloudwatch_event_rule" "start_watchdog_muhurat_check" {
  for_each    = local.muhurat_dates
  name        = "tv-${var.environment}-start-watchdog-muhurat-${each.key}"
  description = "NSE Muhurat ${each.key}: start the box before the session and stop it after (every 15 min that day)"
  schedule_expression = format(
    "cron(0/15 0-18 %d %d ? %s)",
    tonumber(split("-", each.key)[2]),
    tonumber(split("-", each.key)[1]),
    split("-", each.key)[0],
  )
  state = "ENABLED"
}

resource "aws_cloudwatch_event_target" "start_watchdog_muhurat_check" {
  for_each  = local.muhurat_dates
  rule      = aws_cloudwatch_event_rule.start_watchdog_muhurat_check[each.key].name
  target_id = "start-watchdog-muhurat-check"
  arn       = aws_lambda_function.start_watchdog.arn
  input     = jsonencode({ mode = "muhurat_check" })
}

resource "aws_lambda_permission" "start_watchdog_muhurat_check" {
  for_each      = local.muhurat_dates
  statement_id  = "AllowExecutionFromEventBridgeMuhurat${replace(each.key, "-", "")}"
  action        = "lambda:InvokeFunction"
  function_name = aws_lambda_function.start_watchdog.function_name
  principal     = "events.amazonaws.com"
  source_arn    = aws_cloudwatch_event_rule.start_watchdog_muhurat_check[each.key].arn
}

# Public address check — owner Quote 68 step 3 (2026-12-24). DISABLED on
# 2026-12-30 under Quote 73 because the fixed Elastic IP is released
# (enable_eip=false, attach_eip=false) so there is no kept EIP to attach.
resource "aws_cloudwatch_event_rule" "start_watchdog_address_check" {
  name                = "tv-${var.environment}-start-watchdog-address-check"
  description         = "DISABLED (Quote 73, 2026-12-30: fixed EIP released) — attach the kept fixed address if Dhan refuses the random one"
  schedule_expression = "cron(1/5 3-18 ? * MON-FRI *)"
  state               = "DISABLED"
}

resource "aws_cloudwatch_event_target" "start_watchdog_address_check" {
  rule      = aws_cloudwatch_event_rule.start_watchdog_address_check.name
  target_id = "start-watchdog-address-check"
  arn       = aws_lambda_function.start_watchdog.arn
  input     = jsonencode({ mode = "address_check" })
}

resource "aws_lambda_permission" "start_watchdog_address_check" {
  statement_id  = "AllowExecutionFromEventBridgeAddressCheck"
  action        = "lambda:InvokeFunction"
  function_name = aws_lambda_function.start_watchdog.function_name
  principal     = "events.amazonaws.com"
  source_arn    = aws_cloudwatch_event_rule.start_watchdog_address_check.arn
}

output "start_watchdog_function_name" {
  description = "Instance start-watchdog Lambda name"
  value       = aws_lambda_function.start_watchdog.function_name
}

# alarm "start_watchdog_errors" REMOVED 2026-12-30 (operator Quote 73, 10-alarm
# free-tier stack; docs/audits/2026-11-alarm-review.md). Scheduler liveness
# remains covered by `start_watchdog_not_invoked` below (Slot #10).

# ---------------------------------------------------------------------------
# 2026-08-25 — "did the box-starter RUN?" (KEPT Slot #10 under Quote 73)
# ---------------------------------------------------------------------------

resource "aws_cloudwatch_metric_alarm" "start_watchdog_not_invoked" {
  alarm_name          = "tv-${var.environment}-start-watchdog-not-invoked"
  alarm_description   = "The start-watchdog did NOT RUN in the last 6h - its EventBridge schedule was dropped or disabled (the 2026-07-02 scheduler-drop class). This is the component that starts the trading box each morning and verifies the evening stop; while it is not running a missed start looks exactly like a quiet day (no invocation = no error)."
  comparison_operator = "LessThanThreshold"
  evaluation_periods  = 1
  metric_name         = "Invocations"
  namespace           = "AWS/Lambda"
  period              = 21600
  statistic           = "Sum"
  threshold           = 1
  # breaching: a missing Invocations datapoint IS the condition being detected.
  treat_missing_data = "breaching"
  dimensions = {
    FunctionName = aws_lambda_function.start_watchdog.function_name
  }
  alarm_actions = [aws_sns_topic.tv_alerts.arn]
  ok_actions    = []
}
