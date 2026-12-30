# =============================================================================
# Dhan access-token minter Lambda — the box-independent daily mint
# (operator directive 2026-08-08: "build the lambda")
# =============================================================================
# THE INCIDENT THIS CLOSES: Dhan permits exactly ONE active access token per
# account. Until now the ONLY thing that minted a Dhan token was the tickvault
# app on the prod EC2 box, which coupled token freshness to the box being UP.
#
# On 2026-08-06 the box stopped starting (ap-south-1a InsufficientInstanceCapacity
# — see daily-universe-scope-expansion-2026-05-27.md §0 Quote 12; Aug 5 = 0h,
# Aug 7 = 0h). With the box down nothing minted, so
# /tickvault/<env>/dhan/access-token went stale (last write 25 July) and every
# consumer reading it got HTTP 401 / DH-901 "invalid or expired" on every call.
#
# Groww never had this failure mode — its minter is a Lambda, which runs whether
# or not the box does. That asymmetry is exactly why the Groww parameter
# refreshed on schedule while the Dhan one sat frozen for two weeks. This is the
# Dhan mirror of that design.
#
# ONE MINTER PER BROKER is the invariant. This Lambda is the Dhan minter; every
# consumer READS. Contract: groww-shared-token-minter-2026-07-02.md §10.
#
# SEPARATION OF DUTIES: this Lambda mints and publishes. It does NOT start, stop
# or touch EC2, and it holds no EC2 permission at all.
# =============================================================================

# ---------------------------------------------------------------------------
# IAM — least privilege: read the 3 credential params, write the 1 token param
# ---------------------------------------------------------------------------

resource "aws_iam_role" "dhan_token_minter" {
  name = "tv-${var.environment}-dhan-token-minter-lambda"
  assume_role_policy = jsonencode({
    Version = "2012-10-17"
    Statement = [{
      Effect    = "Allow"
      Principal = { Service = "lambda.amazonaws.com" }
      Action    = "sts:AssumeRole"
    }]
  })
}

resource "aws_iam_role_policy" "dhan_token_minter" {
  name = "tv-${var.environment}-dhan-token-minter-policy"
  role = aws_iam_role.dhan_token_minter.id
  policy = jsonencode({
    Version = "2012-10-17"
    Statement = [
      {
        # READ the three credential parameters — enumerated individually, NOT
        # a /dhan/* wildcard, so this role can never read the token it writes
        # back (it has no reason to) nor any future Dhan parameter.
        Effect = "Allow"
        Action = ["ssm:GetParameter"]
        Resource = [
          "arn:aws:ssm:${var.aws_region}:*:parameter/tickvault/${var.environment}/dhan/client-id",
          "arn:aws:ssm:${var.aws_region}:*:parameter/tickvault/${var.environment}/dhan/client-secret",
          "arn:aws:ssm:${var.aws_region}:*:parameter/tickvault/${var.environment}/dhan/totp-secret",
        ]
      },
      {
        # WRITE exactly one parameter — the shared token. Scoped to that single
        # ARN so a bug here can never overwrite the GROWW token (same secret
        # name, different service segment) or any other parameter.
        Effect   = "Allow"
        Action   = ["ssm:PutParameter"]
        Resource = "arn:aws:ssm:${var.aws_region}:*:parameter/tickvault/${var.environment}/dhan/access-token"
      },
      {
        # The credential params are SecureString. They use the DEFAULT aws/ssm
        # key, whose key policy grants use to the account via SSM — no explicit
        # kms:Decrypt statement is needed here (contrast the instance role,
        # which needs one only for the Groww param's customer-managed CMK).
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
# Lambda — Rust bin, built by the build-lambdas job in terraform-apply.yml
# (cargo lambda build -p tickvault-aws-lambdas builds every [[bin]], so this
# one is picked up with no workflow change).
# ---------------------------------------------------------------------------

resource "aws_lambda_function" "dhan_token_minter" {
  function_name = "tv-${var.environment}-dhan-token-minter"
  role          = aws_iam_role.dhan_token_minter.arn
  handler       = "bootstrap"
  runtime       = "provided.al2023"
  architectures = ["arm64"]
  # 120s (raised from 60 on 2026-09-10): the mint is up to TWO HTTP POSTs
  # (each bounded to 20s by MINT_TIMEOUT_SECS) separated by a wait for the
  # next 30s TOTP step (MAX_TOTP_ATTEMPTS = 2 — one in-invocation retry on a
  # TOTP rejection), behind a 12s freshness floor: 12 + 20 + 30 + 20 = 82s
  # worst case, plus 3 concurrent SSM reads and 1 SSM write. Headroom for a
  # cold start without letting a hung call burn minutes.
  timeout          = 120
  memory_size      = 128
  filename         = "${path.module}/.lambda-zips/dhan-token-minter.zip"
  source_code_hash = chomp(file("${path.module}/.lambda-zips/source.digest"))

  environment {
    variables = {
      TV_ENVIRONMENT = var.environment
      # Terraform is the config source of truth for this host. The Rust module
      # deliberately carries NO in-code default (the house banned-pattern
      # scanner forbids hardcoded URLs in production source), so an absent
      # value fails the mint loudly instead of guessing a host.
      DHAN_AUTH_BASE_URL = "https://auth.dhan.co"
      # The PRIMARY account (§10.9: one minter per account). The depth
      # account has its own function in dhan-depth-token-minter-lambda.tf.
      SSM_SERVICE = "dhan"
      LOG_LEVEL   = "INFO"
    }
  }

  tags = {
    Name    = "tv-${var.environment}-dhan-token-minter"
    Project = "tickvault"
    Layer   = "L4-PREVENT"
  }
}

resource "aws_cloudwatch_log_group" "dhan_token_minter" {
  name              = "/aws/lambda/tv-${var.environment}-dhan-token-minter"
  retention_in_days = 7
  tags = {
    Project = "tickvault"
    Layer   = "L4-PREVENT"
  }
}

# ---------------------------------------------------------------------------
# EventBridge schedule — 06:05 IST (00:35 UTC), EVERY day
#
# Mirrors the Groww minter's slot deliberately: Dhan's token day rolls over in
# the early morning, so minting at 06:05 IST gives a fresh token ~2.5 hours
# before the 08:30 IST box start and ~3 hours before market open.
#
# EVERY day, not MON-FRI: consumers (brutex backtests, our own REST legs) read
# this parameter on weekends too, and a Saturday with a Friday-expired token is
# the exact stale-parameter failure this Lambda exists to prevent.
# ---------------------------------------------------------------------------

resource "aws_cloudwatch_event_rule" "dhan_token_minter" {
  name                = "tv-${var.environment}-dhan-token-minter"
  description         = "06:05 IST daily Dhan access-token mint - box-independent (the 2026-08-06 capacity outage froze this parameter for two weeks; groww-shared-token-minter-2026-07-02.md §10)"
  schedule_expression = "cron(35 0 * * ? *)"
  # Explicit state so terraform manages it (the Jul-4 pause/#1404 incident
  # class — a rule WITHOUT the attribute is not state-managed by the provider).
  state = "ENABLED"
}

resource "aws_cloudwatch_event_target" "dhan_token_minter" {
  rule      = aws_cloudwatch_event_rule.dhan_token_minter.name
  target_id = "tv-dhan-token-minter"
  arn       = aws_lambda_function.dhan_token_minter.arn
  input     = jsonencode({ mode = "scheduled_mint" })
}

resource "aws_lambda_permission" "dhan_token_minter" {
  statement_id  = "AllowExecutionFromEventBridgeDhanTokenMinter"
  action        = "lambda:InvokeFunction"
  function_name = aws_lambda_function.dhan_token_minter.function_name
  principal     = "events.amazonaws.com"
  source_arn    = aws_cloudwatch_event_rule.dhan_token_minter.arn
}

# ---------------------------------------------------------------------------
# Watch the watchman — a silently-failing minter recreates the exact incident
# ---------------------------------------------------------------------------

# alarms "dhan_token_minter_errors" and "dhan_token_minter_not_invoked" REMOVED 2026-12-30
# (operator Quote 73 — Wave 54 sub-₹2,500/mo 10-alarm free-tier cap). The daily 06:05 IST
# minter Lambda and schedule remain active; token failures page via DH-901 / AUTH-GAP-04/05
# routed through errcode-data-loss and dhan-no-ticks-flowing.

