# S8 / Phase 8.2 follow-up: GitHub Actions OIDC role for deploy-aws.yml
#
# Creates an IAM role that GitHub Actions can assume via OIDC (no
# long-lived credentials stored as repository secrets).
#
# The deploy-aws workflow references this role via `secrets.AWS_ROLE_ARN`.
# After `terraform apply`, copy the `github_oidc_role_arn` output into
# the repo's GitHub Actions secrets (Settings > Secrets and variables >
# Actions > New repository secret > name: AWS_ROLE_ARN).
#
# How it works:
#   1. GitHub's OIDC provider issues a short-lived JWT for every workflow run
#   2. The JWT contains claims like `repo:SJParthi/tickvault:ref:...`
#   3. This role's trust policy says "assume me ONLY if the claim matches
#      our repo + the workflow is deploy-aws.yml"
#   4. The workflow uses aws-actions/configure-aws-credentials@v4 to swap
#      the JWT for temporary AWS credentials (max 1 hour)
#
# Security properties:
#   - Credentials expire within 1 hour
#   - Assumable by ANY workflow of this repository that runs on main, on a v*
#     tag, or in the `prod` environment (the subject carries no workflow name)
#
# CORRECTED 2026-12-24: this list also said that no long-lived AWS keys exist
# in GitHub secrets, that only deploy-aws can assume the role, and only on main
# or v* tags. None holds: the workflows still accept AWS_ACCESS_KEY_ID /
# AWS_SECRET_ACCESS_KEY repository secrets, and the `environment:prod` subject
# below matches a run from any branch. What limits that is the environment's
# deployment-branch rule, a GitHub setting only the owner can make (Settings >
# Environments > prod: main plus tags v*); deploy-aws.yml warns on every run
# while it is missing.

variable "github_repo_full_name" {
  description = "GitHub repo full name, e.g. SJParthi/tickvault"
  type        = string
  default     = "SJParthi/tickvault"
}

# ---------------------------------------------------------------------------
# OIDC identity provider (one per account, reused across all repos)
# ---------------------------------------------------------------------------
#
# Managed as a `resource` (not `data`) so the first `terraform apply` in a
# fresh AWS account creates it. If the account ALREADY has this provider
# from prior setup, the operator must `terraform import` it once:
#
#   terraform import aws_iam_openid_connect_provider.github \
#     arn:aws:iam::<ACCOUNT_ID>:oidc-provider/token.actions.githubusercontent.com
#
# AWS auto-validates the thumbprint against the real GitHub cert chain
# (since 2023), so the explicit thumbprint below is a stable well-known
# value but is not security-critical.

resource "aws_iam_openid_connect_provider" "github" {
  url             = "https://token.actions.githubusercontent.com"
  client_id_list  = ["sts.amazonaws.com"]
  thumbprint_list = ["6938fd4d98bab03faadb97b34396831e3780aea1"]
}

# ---------------------------------------------------------------------------
# IAM role assumable ONLY by the specific GitHub workflow on main / tags
# ---------------------------------------------------------------------------

resource "aws_iam_role" "github_deploy" {
  name = "tv-${var.environment}-github-deploy"

  assume_role_policy = jsonencode({
    Version = "2012-10-17"
    Statement = [{
      Effect = "Allow"
      Principal = {
        Federated = aws_iam_openid_connect_provider.github.arn
      }
      Action = "sts:AssumeRoleWithWebIdentity"
      Condition = {
        StringEquals = {
          "token.actions.githubusercontent.com:aud" = "sts.amazonaws.com"
        }
        StringLike = {
          # Restrict to our repo + main branch, v* release tags, or prod env.
          # Note: AWS STS AssumeRoleWithWebIdentity only exposes :aud, :sub,
          # :oaud, and :amr from external OIDC JWTs (custom GitHub claims like
          # :job_workflow_ref are never populated as IAM condition keys and
          # would reject 100% of OIDC assumptions).
          "token.actions.githubusercontent.com:sub" = [
            "repo:${var.github_repo_full_name}:ref:refs/heads/main",
            "repo:${var.github_repo_full_name}:ref:refs/tags/v*",
            "repo:${var.github_repo_full_name}:environment:prod"
          ]
        }
      }
    }]
  })
}

# ---------------------------------------------------------------------------
# Policy: only the exact actions the deploy workflow needs
# ---------------------------------------------------------------------------

resource "aws_iam_role_policy" "github_deploy" {
  name = "tv-${var.environment}-github-deploy-policy"
  role = aws_iam_role.github_deploy.id

  policy = jsonencode({
    Version = "2012-10-17"
    Statement = [
      {
        # SSM RunCommand on the specific instance (no interactive StartSession)
        Effect = "Allow"
        Action = [
          "ssm:SendCommand",
        ]
        Resource = [
          aws_instance.tv_app.arn,
          "arn:aws:ssm:${var.aws_region}::document/AWS-RunShellScript",
        ]
      },
      {
        # Read-only SSM polling actions that do not support resource-level ARN
        # scoping in AWS IAM (used by deploy-aws.yml, aws-autopilot.yml, and
        # aws-control.yml to poll RunCommand output and agent/automation health).
        Effect = "Allow"
        Action = [
          "ssm:GetCommandInvocation",
          "ssm:DescribeInstanceInformation",
          "ssm:DescribeAutomationExecutions",
        ]
        Resource = "*"
      },
      {
        # S3 upload of the binary artifact
        Effect = "Allow"
        Action = [
          "s3:PutObject",
          "s3:GetObject",
          "s3:ListBucket",
        ]
        Resource = [
          aws_s3_bucket.tv_cold.arn,
          "${aws_s3_bucket.tv_cold.arn}/deploys/*"
        ]
      },
      {
        # SNS publish for success/failure notifications
        Effect = "Allow"
        Action = [
          "sns:Publish",
        ]
        Resource = aws_sns_topic.tv_alerts.arn
      },
      {
        # B9 deploy provenance: after a VERIFIED swap, deploy-aws.yml
        # records the deployed binary's git SHA to this one parameter.
        # Read back by the operator-portal footer + the deploy-watchdog
        # binary-vs-main mismatch metric. Scoped to exactly this ARN.
        Effect = "Allow"
        Action = ["ssm:PutParameter"]
        # Quote 69: plus the commit a tag install pins (row 11), and the
        # stopped-by-owner note aws-control.yml stores and clears (row 10).
        Resource = [
          "arn:aws:ssm:${var.aws_region}:${data.aws_caller_identity.current.account_id}:parameter/tickvault/${var.environment}/deploy/binary-git-sha",
          "arn:aws:ssm:${var.aws_region}:${data.aws_caller_identity.current.account_id}:parameter/tickvault/${var.environment}/deploy/pinned-git-sha",
          "arn:aws:ssm:${var.aws_region}:${data.aws_caller_identity.current.account_id}:parameter/tickvault-guard/${var.environment}/owner-stop-day",
        ]
      },
      {
        # 2026-09-02: the SSM MIRROR of main HEAD, written every 30 minutes by
        # postmerge-catchup.yml so the deploy-watchdog's provenance comparison
        # survives the absence of /tickvault/<env>/operator/github-token.
        #
        # Deliberately a SEPARATE statement from the binary-git-sha grant
        # above, and deliberately NOT written by deploy-aws.yml: that workflow
        # writes GITHUB_SHA, which IS main HEAD at deploy time, so a mirror
        # written there would always equal binary-git-sha and the staleness
        # signal could never go red. The mirror must advance when MAIN
        # advances, deploy or no deploy.
        Effect   = "Allow"
        Action   = ["ssm:PutParameter"]
        Resource = "arn:aws:ssm:${var.aws_region}:${data.aws_caller_identity.current.account_id}:parameter/tickvault/${var.environment}/deploy/desired-git-sha"
      },
      {
        # NSE-holiday intentional-stop marker (2026-07-07 round-3 review
        # fix): aws-autopilot.sh reads /tickvault/<env>/holiday-stop-date
        # (stamped by the holiday gate before its holiday
        # self-stop) so its every-15-min up-window self-start never fights
        # the intentional holiday stop — the pre-fix boot/stop war could
        # bracket the 09:20 IST alarm-gate sample and restore the holiday
        # false page. Read-only, scoped to exactly that one parameter.
        # Audit PR30 (2026-09-27): plus the budget-stop latch, read the same
        # way so the self-start never undoes a budget stop.
        # 2026-12-24: plus the drain hold and the keep-alive, read before
        # deploy-aws stops a box it started, as every stop Lambda reads them.
        Effect = "Allow"
        Action = ["ssm:GetParameter"]
        Resource = [
          "arn:aws:ssm:${var.aws_region}:${data.aws_caller_identity.current.account_id}:parameter/tickvault/${var.environment}/holiday-stop-date",
          "arn:aws:ssm:${var.aws_region}:${data.aws_caller_identity.current.account_id}:parameter/tickvault-guard/${var.environment}/budget-stop-month",
          "arn:aws:ssm:${var.aws_region}:${data.aws_caller_identity.current.account_id}:parameter/tickvault/${var.environment}/drain-hold",
          "arn:aws:ssm:${var.aws_region}:${data.aws_caller_identity.current.account_id}:parameter/tickvault/${var.environment}/keep-alive-until",
          # Quote 69 rows 10 and 11: read by the autopilot and by deploy-aws.
          "arn:aws:ssm:${var.aws_region}:${data.aws_caller_identity.current.account_id}:parameter/tickvault-guard/${var.environment}/owner-stop-day",
          "arn:aws:ssm:${var.aws_region}:${data.aws_caller_identity.current.account_id}:parameter/tickvault/${var.environment}/deploy/pinned-git-sha",
        ]
      },
      {
        # Wave-33 H3: metadata-only SSM parameter existence checks (used by
        # deploy-aws.yml and aws-autopilot.sh; DescribeParameters does not
        # support resource-level ARN scoping in IAM and never returns values).
        Effect   = "Allow"
        Action   = ["ssm:DescribeParameters"]
        Resource = "*"
      },
      {
        # LOG-INGESTION-SMOKE (deploy-aws.yml): after the verified swap, the
        # workflow polls filter-log-events on the app log group to prove the
        # CloudWatch agent is actually shipping fresh log events (incident
        # 2026-07-06: app healthy, shipper silently dead after the
        # data/logs/machine/ reorg). Non-fatal check; least privilege —
        # scoped to the app log group + its streams only.
        Effect   = "Allow"
        Action   = ["logs:FilterLogEvents"]
        Resource = "${aws_cloudwatch_log_group.tv_app.arn}:*"
      },
      {
        # EventBridge read-only schedule check (used by aws-autopilot.sh to
        # verify tv-<env>-daily-start/daily-stop rule state).
        Effect   = "Allow"
        Action   = ["events:DescribeRule"]
        Resource = "arn:aws:events:${var.aws_region}:${data.aws_caller_identity.current.account_id}:rule/tv-${var.environment}-*"
      },
      {
        # EC2 lifecycle control scoped strictly to the single tv-app instance
        # (used by aws-autopilot.yml, aws-control.yml, and deploy-aws.yml
        # post-deploy stop).
        Effect = "Allow"
        Action = [
          "ec2:StartInstances",
          "ec2:StopInstances",
          "ec2:RebootInstances",
          "ec2:AssociateAddress",
        ]
        Resource = concat(
          [aws_instance.tv_app.arn],
          aws_eip.tv_app[*].arn,
        )
      },
      {
        # EC2 describe — read-only, used by workflows to fetch instance/EIP
        # state during deploy monitoring and autopilot health checks.
        Effect = "Allow"
        Action = [
          "ec2:DescribeInstances",
          "ec2:DescribeInstanceStatus",
          "ec2:DescribeAddresses",
        ]
        Resource = "*"
      }
    ]
  })
}

# ---------------------------------------------------------------------------
# Outputs — copy these into GitHub repository secrets
# ---------------------------------------------------------------------------

output "github_oidc_role_arn" {
  description = "Copy this into GitHub repo secret AWS_ROLE_ARN"
  value       = aws_iam_role.github_deploy.arn
}

output "github_oidc_setup_instructions" {
  description = "Paste these commands into the repo secrets UI"
  value       = <<-EOT
    1. Open https://github.com/${var.github_repo_full_name}/settings/secrets/actions
    2. Click 'New repository secret'
    3. Create 3 secrets:
       AWS_ROLE_ARN    = ${aws_iam_role.github_deploy.arn}
       AWS_ACCOUNT_ID  = <run 'aws sts get-caller-identity --query Account --output text'>
       EC2_INSTANCE_ID = ${aws_instance.tv_app.id}
    4. Open 'Variables' tab, create:
       AWS_REGION      = ${var.aws_region}
  EOT
}
