# Telegram webhook Lambda — Z+ L1 DETECT layer.
#
# Subscribes to the tv_alerts SNS topic. Every CloudWatch alarm fire
# (and every direct `aws sns publish` from deploy-aws etc.) lands in
# this Lambda, which fetches the bot token + chat ID from SSM and
# POSTs to the Telegram Bot API.
#
# Charter authority: operator-charter-forever.md §C row "100% alerting"
# + §F "Severity::Critical → Telegram". Without this Lambda the
# operator gets email-only delivery, which is unacceptable during
# market hours (09:15–15:30 IST).
#
# Cost: invocations well inside AWS Lambda free tier (1M/mo free),
# Telegram bot API is free, SSM GetParameter is free for SecureString
# at our volume. Net: ₹0/mo additional spend.
#
# Operator prerequisites BEFORE this is useful:
#   1. Create a Telegram bot via @BotFather → get the bot token.
#   2. Start a chat with the bot, /start → grab the numeric chat ID
#      via https://api.telegram.org/bot<TOKEN>/getUpdates
#   3. Push both to SSM via `tv_secrets seed` (crates/app/src/bin/tv_secrets.rs):
#        /tickvault/prod/telegram/bot-token   (SecureString)
#        /tickvault/prod/telegram/chat-id     (SecureString)
#
# When credentials are missing the Lambda raises an exception and the
# Errors metric records it (alarm below, delivered by email).
#
# CORRECTED 2026-12-24: this said SNS retries and "there is no silent drop".
# SNS hands the message over once; AWS then runs the function at most three
# times (at about 0, 1 and 3 minutes) and discards it. Each run now keeps
# re-sending for 60 seconds (telegram_webhook/resend.rs), so a Telegram fault
# of up to about 6 minutes is ridden out. After that the page is gone from
# Telegram, with no dead-letter queue; the topic's email (and SMS, if set)
# subscriptions still carry it.

# ---------------------------------------------------------------------------
# IAM role — minimum permissions (SSM GetParameter + KMS Decrypt + logs)
# ---------------------------------------------------------------------------

data "aws_iam_policy_document" "telegram_webhook_assume" {
  statement {
    effect  = "Allow"
    actions = ["sts:AssumeRole"]
    principals {
      type        = "Service"
      identifiers = ["lambda.amazonaws.com"]
    }
  }
}

data "aws_iam_policy_document" "telegram_webhook_permissions" {
  # Read the two SecureString secrets out of SSM.
  statement {
    sid     = "SsmReadTelegramSecrets"
    effect  = "Allow"
    actions = ["ssm:GetParameter"]
    resources = [
      "arn:aws:ssm:${var.aws_region}:*:parameter${var.telegram_bot_token_ssm_param}",
      "arn:aws:ssm:${var.aws_region}:*:parameter${var.telegram_chat_id_ssm_param}",
    ]
  }

  # SecureString uses the AWS-managed KMS key by default; this allows
  # the Lambda to call Decrypt against it.
  statement {
    sid       = "KmsDecryptSsmSecureString"
    effect    = "Allow"
    actions   = ["kms:Decrypt"]
    resources = ["*"]
    condition {
      test     = "StringEquals"
      variable = "kms:ViaService"
      values   = ["ssm.${var.aws_region}.amazonaws.com"]
    }
  }

  # Lambda's own CloudWatch Log stream.
  statement {
    sid    = "LambdaLogs"
    effect = "Allow"
    actions = [
      "logs:CreateLogGroup",
      "logs:CreateLogStream",
      "logs:PutLogEvents",
    ]
    resources = ["arn:aws:logs:${var.aws_region}:*:*"]
  }
}

resource "aws_iam_role" "telegram_webhook" {
  name               = "tv-${var.environment}-telegram-webhook-lambda"
  assume_role_policy = data.aws_iam_policy_document.telegram_webhook_assume.json
}

resource "aws_iam_role_policy" "telegram_webhook" {
  name   = "tv-${var.environment}-telegram-webhook-policy"
  role   = aws_iam_role.telegram_webhook.id
  policy = data.aws_iam_policy_document.telegram_webhook_permissions.json
}

# ---------------------------------------------------------------------------
# Lambda source — Rust bin (rust-only phase 2b-2 wave 1, 2026-07-18).
#
# The legacy handler (deploy/aws/lambda/telegram-webhook/handler.py) was
# PORTED to Rust — crates/aws-lambdas/src/telegram_webhook.rs (lib logic;
# every legacy test ported to Rust unit tests) + src/bin/telegram_webhook.rs
# (thin bootstrap bin). Behavior parity: same SNS Records parse, same
# house-style plain-English lines + IST 12-hour timestamps, same
# ALARM/OK batch fold + lone-OK recovered line + warm-container OK
# suppression, same plain-text (no parse_mode) sendMessage POST via the
# SSM-read bot token + chat id. The house-style judge contract stays
# ratcheted by crates/core/tests/telegram_lambda_house_style_guard.rs
# (repointed at the Rust module in the same PR).
# The zip is built in CI by the build-lambdas job (terraform-apply.yml)
# into ${path.module}/.lambda-zips/ before plan/apply; source_code_hash is
# a digest of the Rust SOURCE (Rust builds are not bit-reproducible, so
# hashing the zip would churn every build with zero source change).
# Post-apply canary is MANDATORY for this lambda (make test-telegram path).
# ---------------------------------------------------------------------------

resource "aws_lambda_function" "telegram_webhook" {
  function_name    = "tv-${var.environment}-telegram-webhook"
  role             = aws_iam_role.telegram_webhook.arn
  handler          = "bootstrap"
  runtime          = "provided.al2023"
  architectures    = ["arm64"]
  timeout          = 90 # above the 60 s re-send window plus the posts around it
  memory_size      = 128
  filename         = "${path.module}/.lambda-zips/telegram-webhook.zip"
  source_code_hash = chomp(file("${path.module}/.lambda-zips/source.digest"))

  environment {
    variables = {
      TELEGRAM_BOT_TOKEN_SSM_PARAM = var.telegram_bot_token_ssm_param
      TELEGRAM_CHAT_ID_SSM_PARAM   = var.telegram_chat_id_ssm_param
      OPERATOR_PORTAL_URL          = var.enable_operator_control_lambda ? aws_apigatewayv2_stage.operator_control[0].invoke_url : ""
      LOG_LEVEL                    = "INFO"
    }
  }

  tags = {
    Name    = "tv-${var.environment}-telegram-webhook"
    Project = "tickvault"
    Layer   = "L1-DETECT"
  }
}

# ---------------------------------------------------------------------------
# CloudWatch Log Group — explicit so we control retention + delete on destroy
# ---------------------------------------------------------------------------

resource "aws_cloudwatch_log_group" "telegram_webhook" {
  name              = "/aws/lambda/tv-${var.environment}-telegram-webhook"
  retention_in_days = 7
  tags = {
    Project = "tickvault"
    Layer   = "L1-DETECT"
  }
}

# ---------------------------------------------------------------------------
# SNS subscription — fan tv_alerts into the Lambda
# ---------------------------------------------------------------------------

resource "aws_lambda_permission" "telegram_webhook_sns" {
  statement_id  = "AllowExecutionFromSnsTvAlerts"
  action        = "lambda:InvokeFunction"
  function_name = aws_lambda_function.telegram_webhook.function_name
  principal     = "sns.amazonaws.com"
  source_arn    = aws_sns_topic.tv_alerts.arn
}

resource "aws_sns_topic_subscription" "telegram_webhook" {
  topic_arn = aws_sns_topic.tv_alerts.arn
  protocol  = "lambda"
  endpoint  = aws_lambda_function.telegram_webhook.arn
}

# ---------------------------------------------------------------------------
# Alarm on Lambda errors — so a broken webhook does NOT go silent.
# If the Lambda itself errors > 0 times in a 5-min window, the operator
# learns about it through the email subscription (which IS already wired).
# This is the L1 DETECT layer's self-defense per charter §C.
# ---------------------------------------------------------------------------

resource "aws_cloudwatch_metric_alarm" "telegram_webhook_errors" {
  alarm_name          = "tv-${var.environment}-telegram-webhook-errors"
  alarm_description   = "Telegram webhook Lambda is failing — Telegram alerts may be silently dropped. Check CloudWatch logs at /aws/lambda/tv-${var.environment}-telegram-webhook."
  comparison_operator = "GreaterThanThreshold"
  evaluation_periods  = 1
  metric_name         = "Errors"
  namespace           = "AWS/Lambda"
  period              = 300
  statistic           = "Sum"
  threshold           = 0
  treat_missing_data  = "notBreaching"

  dimensions = {
    FunctionName = aws_lambda_function.telegram_webhook.function_name
  }

  alarm_actions = [aws_sns_topic.tv_alerts.arn]
  # Wave-33 H2: no ok_actions — notBreaching over 5-min Sum(Errors) would
  # otherwise auto-clear to OK after 5 quiet minutes and fire a false recovery
  # page (or loop ALARM<->OK whenever the webhook itself is broken).
  ok_actions = []
}

# ---------------------------------------------------------------------------
# Outputs
# ---------------------------------------------------------------------------

output "telegram_webhook_lambda_name" {
  description = "Name of the Telegram webhook Lambda function."
  value       = aws_lambda_function.telegram_webhook.function_name
}

output "telegram_webhook_lambda_arn" {
  description = "ARN of the Telegram webhook Lambda function."
  value       = aws_lambda_function.telegram_webhook.arn
}
