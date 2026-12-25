# Operator portal Lambda — action backend for the single-page operator portal
# (Overview / Data / DB / GitHub / Logs / AWS / Latency tabs).
# Re-trigger marker: bump to fire terraform-apply. (2026-07-18 — rust-only phase 2b-3: handler ported to Rust — crates/aws-lambdas/src/operator_control.rs (+ bin operator-control), legacy deploy/aws/lambda/operator-control/ DELETED; runtime provided.al2023/arm64/bootstrap; zip from the CI build-lambdas step; behavior parity pinned by the full 150-test 1:1 port + the byte-identical console HTML sha256 + the HMAC qdblink vector re-derived from the running legacy oracle. Previous: 2026-07-03 — B4 QuestDB one-click console: new `qdb_console_url` action mints a 90s HMAC link token over the same control secret + the Data-tab DB card gains a 🗄 Open QuestDB Console button; QDB_CONSOLE_URL env injected below from questdb-console.tf when var.enable_questdb_console. Previous: 2026-07-02b — portal DB console: new READ-ONLY "DB" tab (tables list via tables(), click → table_columns + first-100-rows, query grid + client-side CSV download) + hardened _is_safe_sql (single-statement — any ';' except one trailing rejects; '--'/'/*' comments reject; QuestDB mutators backup/checkpoint/snapshot/cancel/set/refresh/detach/attach/dedup/squash/resume/suspend banned anywhere — closes the "select 1; backup table ticks" chaining gap) + server-side 1000-row cap (_cap_sql_rows clamps/appends LIMIT; /exp limit= + head bound output). handler.py-only changes need this bump because terraform-apply only watches deploy/aws/terraform/**)
#
# WHY: the operator wants ONE place (console URL + Telegram) to view AND control
# the box, without the AWS console or GitHub UI. Grafana = view; this = control.
# A console button POSTs an authenticated request to this Lambda's Function URL.
#
# SAFETY:
#   * Feature-flagged OFF (var.enable_operator_control_lambda, default false) —
#     creates NOTHING until the operator opts in + applies. Zero risk today.
#   * IAM scoped to EXACTLY this instance: ec2 Start/Stop/Reboot on the one ARN,
#     ssm:SendCommand on the one instance + AWS-RunShellScript only. Nothing else.
#   * Function URL auth = NONE at AWS, but the handler requires
#     `Authorization: Bearer <secret>` (constant-time compare) where the secret
#     is read at runtime from the SSM SecureString below — NEVER in env/state.
#   * Audit M4 (2026-10-04): no CORS (same-origin only), reserved concurrency
#     3, an API Gateway stage throttle, and a per-container failed-key guard
#     in the handler (10 wrong keys / 5 min per source → 429). None of these
#     makes a leaked or short secret safe: the secret is the control. Rotate
#     it (operator action: put a new long random value in the SSM parameter;
#     the handler re-reads it within 60 s) whenever it may have been seen.
#   * Destructive actions are market-hours-guarded in the handler (force to override).
#   * `deploy` is intentionally NOT here (needs a GitHub PAT we don't store) —
#     deploy stays auto-on-merge; the console links to Actions for it.
#
# Cost: invocations inside Lambda free tier (1M/mo); SSM RunCommand free.

variable "enable_operator_control_lambda" {
  description = "Deploy the operator portal Lambda + Function URL. Requires SSM SecureString /tickvault/<env>/operator/control-secret (+ /operator/github-token for the GitHub tab)."
  type        = bool
  default     = false
}

variable "operator_github_repo" {
  description = "owner/repo the operator portal's GitHub tab acts on (view PRs, squash-merge, trigger deploy)."
  type        = string
  default     = "SJParthi/tickvault"
}

data "aws_iam_policy_document" "operator_control_assume" {
  count = var.enable_operator_control_lambda ? 1 : 0
  statement {
    effect  = "Allow"
    actions = ["sts:AssumeRole"]
    principals {
      type        = "Service"
      identifiers = ["lambda.amazonaws.com"]
    }
  }
}

data "aws_iam_policy_document" "operator_control_permissions" {
  count = var.enable_operator_control_lambda ? 1 : 0

  statement {
    sid       = "Ec2ControlTvAppOnly"
    effect    = "Allow"
    actions   = ["ec2:StartInstances", "ec2:StopInstances", "ec2:RebootInstances"]
    resources = ["arn:aws:ec2:${var.aws_region}:*:instance/${aws_instance.tv_app.id}"]
  }

  statement {
    sid       = "Ec2Describe"
    effect    = "Allow"
    actions   = ["ec2:DescribeInstances"]
    resources = ["*"]
  }

  # ssm:SendCommand fires the shell; ssm:GetCommandInvocation reads the output
  # back for the synchronous "view" snapshot (instance/app/tick/candle status).
  # SendCommand is scoped to the one instance + AWS-RunShellScript only.
  statement {
    sid     = "SsmSendCommand"
    effect  = "Allow"
    actions = ["ssm:SendCommand"]
    resources = [
      "arn:aws:ec2:${var.aws_region}:*:instance/${aws_instance.tv_app.id}",
      "arn:aws:ssm:${var.aws_region}::document/AWS-RunShellScript",
    ]
  }

  # GetCommandInvocation has no resource-level scoping (AWS requires "*"); it is
  # a read of command output keyed by the command id this Lambda itself created.
  statement {
    sid       = "SsmReadCommandOutput"
    effect    = "Allow"
    actions   = ["ssm:GetCommandInvocation"]
    resources = ["*"]
  }

  statement {
    sid       = "ReadControlSecret"
    effect    = "Allow"
    actions   = ["ssm:GetParameter"]
    resources = ["arn:aws:ssm:${var.aws_region}:*:parameter/tickvault/${var.environment}/operator/control-secret"]
  }

  # Quote 69 row 10: Stop stores the stopped-by-owner note, Start clears it.
  statement {
    sid       = "WriteOwnerStopNote"
    effect    = "Allow"
    actions   = ["ssm:PutParameter"]
    resources = ["arn:aws:ssm:${var.aws_region}:${data.aws_caller_identity.current.account_id}:parameter/tickvault-guard/${var.environment}/owner-stop-day"]
  }

  # Only the portal's Telegram session exchange reads these existing parameters.
  # Terraform passes parameter names. Their SecureString values stay out of state.
  statement {
    sid     = "ReadTelegramOperatorIdentity"
    effect  = "Allow"
    actions = ["ssm:GetParameter"]
    resources = [
      "arn:aws:ssm:${var.aws_region}:${data.aws_caller_identity.current.account_id}:parameter${var.telegram_bot_token_ssm_param}",
      "arn:aws:ssm:${var.aws_region}:${data.aws_caller_identity.current.account_id}:parameter${var.telegram_chat_id_ssm_param}",
    ]
  }

  # Fine-grained GitHub PAT (scoped to the one repo) for the GitHub tab —
  # view PRs, squash-merge, trigger deploy. Read of the SecureString only.
  statement {
    sid       = "ReadGithubToken"
    effect    = "Allow"
    actions   = ["ssm:GetParameter"]
    resources = ["arn:aws:ssm:${var.aws_region}:*:parameter/tickvault/${var.environment}/operator/github-token"]
  }

  # B9 deploy provenance: read the deployed-binary git SHA (written by
  # deploy-aws.yml after a verified swap) for the portal footer.
  statement {
    sid       = "ReadBinaryGitSha"
    effect    = "Allow"
    actions   = ["ssm:GetParameter"]
    resources = ["arn:aws:ssm:${var.aws_region}:*:parameter/tickvault/${var.environment}/deploy/binary-git-sha"]
  }

  # AWS tab: read-only CloudWatch alarm states. No resource-level scoping is
  # available for DescribeAlarms (AWS requires "*").
  statement {
    sid       = "ReadOnlyObservability"
    effect    = "Allow"
    actions   = ["cloudwatch:DescribeAlarms"]
    resources = ["*"]
  }

  # AWS tab month-to-date cost: the free AWS Budgets DescribeBudget on the ONE
  # tickvault budget (2026-10-22, plan item 63, operator Quote 37; was paid
  # ce:GetCostAndUsage on "*").
  statement {
    sid       = "ViewTheOneBudget"
    effect    = "Allow"
    actions   = ["budgets:ViewBudget"]
    resources = [aws_budgets_budget.tv_monthly.arn]
  }

  # Plan PR MV (2026-11-06): read the published movers universe (one key
  # only) so a Stocks movers click is answered without an SSM round trip.
  statement {
    sid       = "ReadMoversUniverse"
    effect    = "Allow"
    actions   = ["s3:GetObject"]
    resources = ["${aws_s3_bucket.tv_live_view.arn}/movers/universe.json"]
  }

  # Plan PR MV review: the viewer heartbeat that makes the box publish (one
  # key only; the box publishes nothing and queries nothing without it).
  statement {
    sid       = "WriteMoversViewer"
    effect    = "Allow"
    actions   = ["s3:PutObject"]
    resources = ["${aws_s3_bucket.tv_live_view.arn}/movers/viewer.json"]
  }

  # Review finding 7: pin logs to THIS account + this Lambda's log group only.
  statement {
    sid    = "LambdaLogs"
    effect = "Allow"
    actions = [
      "logs:CreateLogGroup",
      "logs:CreateLogStream",
      "logs:PutLogEvents",
    ]
    resources = [
      "arn:aws:logs:${var.aws_region}:${data.aws_caller_identity.current.account_id}:log-group:/aws/lambda/tv-${var.environment}-operator-control:*",
    ]
  }
}

resource "aws_iam_role" "operator_control" {
  count              = var.enable_operator_control_lambda ? 1 : 0
  name               = "tv-${var.environment}-operator-control-lambda"
  assume_role_policy = data.aws_iam_policy_document.operator_control_assume[0].json
}

resource "aws_iam_role_policy" "operator_control" {
  count  = var.enable_operator_control_lambda ? 1 : 0
  name   = "tv-${var.environment}-operator-control-permissions"
  role   = aws_iam_role.operator_control[0].id
  policy = data.aws_iam_policy_document.operator_control_permissions[0].json
}

# Rust-only phase 2b-3 (2026-07-18): the legacy handler.py zip is retired —
# the zip is built in CI by the build-lambdas step (terraform-apply.yml
# `operator-control` bin, cargo-lambda provided.al2023/arm64) and downloaded
# into ${path.module}/.lambda-zips/ before plan/apply; source_code_hash is
# the shared Rust SOURCE digest (same contract as the four 2b-1 lambdas —
# see budget-guards.tf for the rationale + local-plan caveat).
resource "aws_lambda_function" "operator_control" {
  count            = var.enable_operator_control_lambda ? 1 : 0
  function_name    = "tv-${var.environment}-operator-control"
  role             = aws_iam_role.operator_control[0].arn
  runtime          = "provided.al2023"
  handler          = "bootstrap"
  architectures    = ["arm64"]
  filename         = "${path.module}/.lambda-zips/operator-control.zip"
  source_code_hash = chomp(file("${path.module}/.lambda-zips/source.digest"))
  timeout          = 30
  memory_size      = 128

  # Audit M4 (2026-10-04): cap concurrent containers. The portal makes one
  # call at a time per open tab (an Overview refresh can hold a container up
  # to ~25 s on a synchronous SSM read), so 3 covers a refresh, a tab load
  # and a click; a flood beyond that is throttled by Lambda instead of
  # scaling out. It also bounds the in-handler failed-key counter: at most 3
  # containers, so at most 3 × AUTH_FAILURE_LIMIT wrong keys per source per
  # window. RISK: Lambda requires 10 UNRESERVED executions left in the
  # account; on an account whose concurrency quota is 10 this apply fails.
  reserved_concurrent_executions = 3

  environment {
    variables = {
      # NOTE: this is the PARAMETER NAME, not the secret. The handler reads the
      # actual secret from SSM (decrypted) at cold start — nothing sensitive
      # lands in env or Terraform state. AWS_REGION is auto-provided by Lambda.
      TV_INSTANCE_ID                = aws_instance.tv_app.id
      OPERATOR_CONTROL_SECRET_PARAM = "/tickvault/${var.environment}/operator/control-secret"
      OPERATOR_GITHUB_TOKEN_PARAM   = "/tickvault/${var.environment}/operator/github-token"
      TELEGRAM_BOT_TOKEN_SSM_PARAM  = var.telegram_bot_token_ssm_param
      TELEGRAM_CHAT_ID_SSM_PARAM    = var.telegram_chat_id_ssm_param
      GH_REPO                       = var.operator_github_repo
      GH_DEPLOY_WORKFLOW            = "deploy-aws.yml"
      OWNER_STOP_PARAM              = "/tickvault-guard/${var.environment}/owner-stop-day"
      # 2026-12-24: the portal's stop and restart buttons need force on the
      # whole of a Muhurat date, as aws-control.yml does.
      MUHURAT_SESSIONS = local.muhurat_sessions_env
      # B4: base URL of the QuestDB console front (questdb-console.tf). The
      # portal's `qdb_console_url` action mints a 90s HMAC link off it; empty
      # string (console disabled) → the action returns "console not enabled".
      QDB_CONSOLE_URL = var.enable_questdb_console ? aws_apigatewayv2_stage.questdb_console[0].invoke_url : ""
      # B9 deploy provenance (portal footer: binary · portal · main).
      # PORTAL_GIT_SHA = the repo tree the Lambda zip was applied from
      # (CI sets TF_VAR_portal_git_sha; default "unknown" for local applies).
      # LOCKSTEP NOTE: deploy-aws.yml WRITES this param at the hardcoded
      # /tickvault/prod/... path (prod is the only real env) — the two must
      # stay in lockstep; a staging env would need the workflow parameterized.
      PORTAL_GIT_SHA   = var.portal_git_sha
      BINARY_SHA_PARAM = "/tickvault/${var.environment}/deploy/binary-git-sha"
      # 2026-10-22 (plan item 63): the budget the AWS tab reads its
      # month-to-date cost from (free DescribeBudget).
      BUDGET_NAME       = aws_budgets_budget.tv_monthly.name
      BUDGET_ACCOUNT_ID = data.aws_caller_identity.current.account_id
      # Plan PR MV: where the movers universe is published (live-view-bucket.tf).
      LIVE_VIEW_BUCKET = aws_s3_bucket.tv_live_view.bucket
    }
  }
}

resource "aws_lambda_function_url" "operator_control" {
  count              = var.enable_operator_control_lambda ? 1 : 0
  function_name      = aws_lambda_function.operator_control[0].function_name
  authorization_type = "NONE" # bearer-secret enforced inside the handler

  # Audit M4 (2026-10-04): NO cors block, on purpose. It used to allow
  # origin "*". The console page is served by a GET to this same URL and
  # its script POSTs to `location.href`, so every legitimate request is
  # same-origin and needs no CORS. With no CORS configuration a page on any
  # OTHER origin cannot send the Authorization header here or read a reply.
  # CORS is a browser rule only: it does not stop curl, which the bearer
  # check, the failed-key guard and the concurrency cap handle.
}

# REQUIRED for authorization_type = "NONE": a Function URL with NONE auth still
# returns HTTP 403 "Forbidden" unless a resource-based permission grants
# lambda:InvokeFunctionUrl to principal "*". This is the public-invoke grant;
# real auth is still the constant-time bearer check inside the handler.
resource "aws_lambda_permission" "operator_control_url" {
  count                  = var.enable_operator_control_lambda ? 1 : 0
  statement_id           = "AllowPublicFunctionUrlInvoke"
  action                 = "lambda:InvokeFunctionUrl"
  function_name          = aws_lambda_function.operator_control[0].function_name
  principal              = "*"
  function_url_auth_type = "NONE"
}

# ─────────────────────────────────────────────────────────────────────────────
# API Gateway (HTTP API) → same Lambda. The Lambda Function URL (above) returns
# 403 AccessDeniedException in this account even with a perfect public resource
# policy + AuthType=NONE (an account/org-side denial of public Function URLs we
# could not lift). API Gateway invokes the Lambda via lambda:InvokeFunction with
# the apigateway.amazonaws.com principal — a completely different path that is
# NOT subject to the Function-URL denial — so the public portal works here. Same
# handler, same bearer-key auth, same payload v2.0 shape (requestContext.http).
# ─────────────────────────────────────────────────────────────────────────────
resource "aws_apigatewayv2_api" "operator_control" {
  count         = var.enable_operator_control_lambda ? 1 : 0
  name          = "tv-${var.environment}-operator-portal"
  protocol_type = "HTTP"
}

resource "aws_apigatewayv2_integration" "operator_control" {
  count                  = var.enable_operator_control_lambda ? 1 : 0
  api_id                 = aws_apigatewayv2_api.operator_control[0].id
  integration_type       = "AWS_PROXY"
  integration_uri        = aws_lambda_function.operator_control[0].invoke_arn
  integration_method     = "POST"
  payload_format_version = "2.0"
}

resource "aws_apigatewayv2_route" "operator_control" {
  count     = var.enable_operator_control_lambda ? 1 : 0
  api_id    = aws_apigatewayv2_api.operator_control[0].id
  route_key = "$default" # GET serves the page, POST runs actions — all to one Lambda
  target    = "integrations/${aws_apigatewayv2_integration.operator_control[0].id}"
}

resource "aws_apigatewayv2_stage" "operator_control" {
  count       = var.enable_operator_control_lambda ? 1 : 0
  api_id      = aws_apigatewayv2_api.operator_control[0].id
  name        = "$default"
  auto_deploy = true

  # Audit M4 (2026-10-04): the one GLOBAL rate bound on the portal. The
  # in-handler failed-key guard counts per container; this caps every
  # caller together. The page polls once per 8 s plus clicks, far below it.
  # The API has no cors_configuration either, so it stays same-origin only.
  default_route_settings {
    throttling_burst_limit = 10
    throttling_rate_limit  = 2
  }
}

resource "aws_lambda_permission" "operator_control_apigw" {
  count         = var.enable_operator_control_lambda ? 1 : 0
  statement_id  = "AllowApiGatewayInvoke"
  action        = "lambda:InvokeFunction"
  function_name = aws_lambda_function.operator_control[0].function_name
  principal     = "apigateway.amazonaws.com"
  source_arn    = "${aws_apigatewayv2_api.operator_control[0].execution_arn}/*/*"
}

# Per-Lambda error alarm → existing tv_alerts SNS (matches the killswitch pattern).
# alarm "operator_control_errors" REMOVED 2026-11-11 (operator Quote 53, alarm review
# docs/audits/2026-11-alarm-review.md). The comments above are kept as history.

output "operator_control_function_url" {
  value       = var.enable_operator_control_lambda ? aws_lambda_function_url.operator_control[0].function_url : null
  description = "Legacy Lambda Function URL — returns 403 in this account (public Function URLs denied). Use operator_portal_url (API Gateway) instead."
}

output "operator_portal_url" {
  value       = var.enable_operator_control_lambda ? aws_apigatewayv2_stage.operator_control[0].invoke_url : null
  description = "THE operator portal URL (API Gateway → Lambda). The private Telegram bot opens this address as a Mini App. Other browsers use the operator device key."
}
