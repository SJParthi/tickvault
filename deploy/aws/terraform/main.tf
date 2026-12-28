# ⚠ CORRECTED 2026-10-11: the header below is history. The live instance lock
# is r8g.xlarge (4 vCPU / 32 GiB), multi-AZ, per daily-universe-scope-expansion
# §7 Quote 13 (2026-08-08); var.instance_type's validation pins it. The
# t4g.medium envelope and bills below describe a superseded box.
# DLT AWS stack — t4g.medium budget envelope (INTERIM ~₹1,289/mo incl GST:
# 270 hrs, live 30 GB EBS [verified 2026-07-19 via describe-volumes — the
# 2026-07-13 approved grow to 50 never physically applied; the ~₹1,471 figure
# stated 2026-07-15→2026-07-19 assumed 50 GB], +EIP kept; operator-lock
# 2026-07-15 Quote 8 in
# daily-universe-scope-expansion-2026-05-27.md §7, which supersedes the
# 2026-06-30 r8g.large [~₹2,919/mo] + 2026-05-29 m8g.large + 2026-05-27
# t4g.large + 2026-05-18 t4g.medium locks). Header corrected 2026-07-15 —
# it previously described the superseded r8g.large envelope.
# 2026-07-19 RULING (daily-universe §0 Quote 9): 30 GB root ACCEPTED (the
# 30→50 grow CANCELLED), t4g.medium re-affirmed, and a NEW HARD TARGET of
# < ₹1,000/mo incl GST — the ~₹1,289/~₹1,077 recorded bills do NOT meet it;
# the itemized lever path lives in .claude/rules/project/aws-budget.md
# "OPERATOR RULING 2026-07-19" (budget kill ceiling stepped $55 → $25 there).
#
# Deployed resources:
#   - VPC with a single public subnet (no NAT to stay under budget)
#   - Security group: SSH only from operator_cidr when set (none by default), no inbound from market
#   - IAM role: SSM read+write+delete (instance lock) + CloudWatch write +
#     SNS publish + S3 cold-tier read/write
#   - EC2 t4g.medium (ARM Graviton2, 2 vCPU / 4 GiB — 2026-07-15 downsize lock;
#     was r8g.large) with a gp3 root volume (var default 20 GB = fresh-provision
#     intent only; the LIVE box keeps its 30 GB root [verified 2026-07-19;
#     the 2026-07-13 grow to 50 never applied] — gp3 cannot shrink)
#   - Elastic IP — kept while var.enable_eip, attached while var.attach_eip
#     (Quote 68 step 3, docs/runbooks/eip-release.md; real orders need a fixed
#     address registered with Dhan, 7-day modify cooldown)
#   - SSM parameters for Dhan credentials, Telegram tokens, QuestDB creds,
#     instance lock (dual-instance prevention — see crates/core/src/instance_lock.rs)
#   - SNS topic for CRITICAL alerts → 4-channel fan-out (SMS+Telegram+Email+Connect)
#   - EventBridge rules for daily 08:30 IST start / 16:30 IST stop (Mon-Fri;
#     stop moved 16:30 -> 17:30 on 2026-08-08 per operator Quote 14, and back
#     17:30 -> 16:30 on 2026-10-22 per operator Quote 37, plan item 64. The
#     START is unchanged both times, which is why no morning schedule moved.)
#     trading weekdays only per operator lock 2026-05-29 §7 Quote 5; weekends +
#     NSE holidays = OFF unless the operator manually starts the instance)
#   - CloudWatch log group + metric alarms (5 core infrastructure signals)
#
# IN-PLACE UPGRADE CONTRACT (operator lock 2026-06-30 §7 Quote 7): the running
# instance i-0b956d0209231a48b (tv-prod-app) is upgraded m8g.large → r8g.large by
# scripts/aws-upgrade-instance.sh (stop → modify-instance-attribute → start) at
# a controlled off-market time, NOT by `terraform apply`. Terraform therefore
# IGNORES instance_type + user_data on aws_instance.tv_app (lifecycle block
# below) so a merge-triggered apply can NEVER replace/wipe the box. Code deploys
# happen over SSM (git pull && docker compose up), never via instance replace.
# 2026-07-15 note (Quote 8): the SAME contract now runs in the DOWN direction —
# r8g.large → t4g.medium via the guarded .github/workflows/downsize-instance.yml
# (or the script as the manual fallback); terraform still never touches the
# live instance type.
#
# Stack components NOT deployed (CloudWatch-only migration #O1/#O2/#O3/#O4):
#   - Grafana / Prometheus / Alertmanager / Valkey — all retired.
#     Operator observability = QuestDB Console (local) + CloudWatch (prod).

# ---------------------------------------------------------------------------
# Networking
# ---------------------------------------------------------------------------

resource "aws_vpc" "dlt" {
  cidr_block           = "10.42.0.0/16"
  enable_dns_hostnames = true
  enable_dns_support   = true

  tags = {
    Name = "tv-${var.environment}-vpc"
  }
}

resource "aws_internet_gateway" "dlt" {
  vpc_id = aws_vpc.dlt.id

  tags = {
    Name = "tv-${var.environment}-igw"
  }
}

# MULTI-AZ (2026-08-08, operator Quote 13 — daily-universe-scope-expansion §7).
#
# This used to be ONE subnet hardcoded to `${var.aws_region}a`, and that single
# line is what kept the box dark 2026-08-06 -> 2026-08-08: ap-south-1a ran out of
# capacity, and because a stopped instance can only restart in its own AZ, every
# start attempt returned InsufficientInstanceCapacity. The 2026-08-07 attempt to
# escape by changing the INSTANCE TYPE (t4g.medium -> t4g.large, workflow run
# 31148235540) was refused for the SAME reason and rolled back — which is the
# proof that the constraint was the ZONE, not the size.
#
# `describe-instance-type-offerings` (run live 2026-08-08) confirms all 7 candidate
# types are offered in all three ap-south-1 AZs, so a subnet per AZ + a variable
# turns a multi-day outage into a one-variable re-apply.
#
# A subnet is free; there is no cost to holding all three.
#
# DO NOT collapse this back to a single AZ — that is a REJECT per §7 Mechanical
# Rule 1, independent of any instance-type change.
resource "aws_subnet" "public" {
  for_each = toset(["a", "b", "c"])

  vpc_id            = aws_vpc.dlt.id
  cidr_block        = "10.42.${index(["a", "b", "c"], each.key) + 1}.0/24"
  availability_zone = "${var.aws_region}${each.key}"

  # Auto-assign a public IP on launch so a FRESH instance is reachable without a
  # static EIP. Note this is a LAUNCH-TIME ENI attribute: it applies to newly
  # launched instances only. The server launched before it (replaced by
  # 2026-08-12) never got one; the current server does (its interface has
  # associatePublicIpAddress = True, read live 2026-12-24).
  map_public_ip_on_launch = true

  tags = {
    Name = "tv-${var.environment}-public-${each.key}"
  }
}

resource "aws_route_table" "public" {
  vpc_id = aws_vpc.dlt.id

  route {
    cidr_block = "0.0.0.0/0"
    gateway_id = aws_internet_gateway.dlt.id
  }

  tags = {
    Name = "tv-${var.environment}-public-rt"
  }
}

# One association per AZ subnet (2026-08-08 multi-AZ, Quote 13). All three
# share the single public route table — the IGW route is identical per AZ.
resource "aws_route_table_association" "public" {
  for_each = aws_subnet.public

  subnet_id      = each.value.id
  route_table_id = aws_route_table.public.id
}

# Free S3 Gateway VPC Endpoint ($0.00/mo) — routes all S3 traffic directly
# inside ap-south-1 over AWS private backbone instead of traversing IGW.
resource "aws_vpc_endpoint" "s3_gateway" {
  vpc_id            = aws_vpc.dlt.id
  service_name      = "com.amazonaws.${var.aws_region}.s3"
  vpc_endpoint_type = "Gateway"
  route_table_ids   = [aws_route_table.public.id]

  tags = {
    Name = "tv-${var.environment}-s3-gateway"
  }
}

# ---------------------------------------------------------------------------
# Security
# ---------------------------------------------------------------------------

resource "aws_security_group" "tv_app" {
  name        = "tv-${var.environment}-app"
  description = "DLT app: SSH from operator, egress to Dhan + AWS services"
  vpc_id      = aws_vpc.dlt.id

  # SSH only when operator_cidr is set (audit PR36c, 2026-10-03); empty by
  # default, so no port is open to the internet. See variables.tf.
  dynamic "ingress" {
    for_each = var.operator_cidr == "" ? [] : [var.operator_cidr]
    content {
      description = "SSH from operator"
      from_port   = 22
      to_port     = 22
      protocol    = "tcp"
      cidr_blocks = [ingress.value]
    }
  }

  # B4 QuestDB console (questdb-console.tf): the console's VPC back-Lambda
  # reaches QuestDB on the box's private IP. MECHANISM CHOICE: tv_app uses
  # INLINE ingress blocks, and with aws provider ~>5.80 mixing inline rules
  # with external aws_security_group_rule / aws_vpc_security_group_ingress_rule
  # resources on the SAME SG makes Terraform fight itself (the inline set
  # revokes the external rule on every plan → perpetual drift). So the 9000
  # rule lives HERE as a dynamic inline block, keyed on the same feature flag
  # as every other console resource — zero drift, destroys with the flag.
  # SG-to-SG only: source is the console Lambda's SG id, NEVER a CIDR —
  # port 9000 stays closed to the internet.
  dynamic "ingress" {
    for_each = var.enable_questdb_console ? [1] : []
    content {
      description     = "QuestDB console proxy Lambda (B4) - SG-to-SG only, never public"
      from_port       = 9000
      to_port         = 9000
      protocol        = "tcp"
      security_groups = [aws_security_group.qdb_console_lambda[0].id]
    }
  }

  egress {
    description = "All outbound (Dhan WS + REST + AWS services)"
    from_port   = 0
    to_port     = 0
    protocol    = "-1"
    cidr_blocks = ["0.0.0.0/0"]
  }

  tags = {
    Name = "tv-${var.environment}-app-sg"
  }
}

# ---------------------------------------------------------------------------
# IAM
# ---------------------------------------------------------------------------

# 2026-08-21: the read-only lookup of the customer-managed key
# alias/tickvault-groww was REMOVED with the Groww feed. It existed only so the
# instance role could decrypt /tickvault/<env>/groww/access-token, and nothing
# reads that parameter now. The alias is owned by another repository, so a dead
# lookup here would also fail `terraform plan` the day that repository retires it.

resource "aws_iam_role" "tv_instance" {
  name = "tv-${var.environment}-instance-role"

  assume_role_policy = jsonencode({
    Version = "2012-10-17"
    Statement = [{
      Effect = "Allow"
      Principal = {
        Service = "ec2.amazonaws.com"
      }
      Action = "sts:AssumeRole"
    }]
  })
}

resource "aws_iam_role_policy" "tv_instance" {
  name = "tv-${var.environment}-instance-policy"
  role = aws_iam_role.tv_instance.id

  policy = jsonencode({
    Version = "2012-10-17"
    Statement = [
      {
        Effect = "Allow"
        Action = [
          "ssm:GetParameter",
          "ssm:GetParameters",
        ]
        Resource = [
          # Read-only access to /tickvault/<env>/* secrets & config.
          # Write/delete are split into dedicated least-privilege statements
          # below so a compromised host cannot overwrite operator/control-secret,
          # api/bearer-token, telegram/bot-token, or dhan/totp-secret.
          "arn:aws:ssm:${var.aws_region}:${data.aws_caller_identity.current.account_id}:parameter/tickvault/${var.environment}/*"
        ]
      },
      {
        # Explicit Deny: the EC2 trading app never reads operator portal
        # master auth or GitHub PAT parameters, so a compromised host cannot
        # escalate to the operator console or GitHub workflows.
        Effect = "Deny"
        Action = [
          "ssm:GetParameter",
          "ssm:GetParameters",
          "ssm:GetParametersByPath",
        ]
        Resource = "arn:aws:ssm:${var.aws_region}:${data.aws_caller_identity.current.account_id}:parameter/tickvault/${var.environment}/operator/*"
      },
      {
        Effect = "Allow"
        Action = [
          "ssm:PutParameter",
        ]
        Resource = [
          # Exact operational parameters written by the EC2 host:
          #   - instance-lock / instance-lock-* (dual-instance lock)
          #   - dhan/access-token & dhan-depth/access-token (sole token minter)
          #   - holiday-stop-date (holiday-gate intentional stop marker)
          #   - drain-hold (post-close drain hold heartbeat)
          #   - keep-alive-until (day-repair extension marker)
          #   - deploy/binary-git-sha (the running build, right after a put-back)
          #   - feed-address-status (Quote 68 step 3: whether Dhan accepts
          #     this server's public address; read by the start watchdog)
          "arn:aws:ssm:${var.aws_region}:${data.aws_caller_identity.current.account_id}:parameter/tickvault/${var.environment}/instance-lock",
          "arn:aws:ssm:${var.aws_region}:${data.aws_caller_identity.current.account_id}:parameter/tickvault/${var.environment}/instance-lock-*",
          "arn:aws:ssm:${var.aws_region}:${data.aws_caller_identity.current.account_id}:parameter/tickvault/${var.environment}/dhan/access-token",
          "arn:aws:ssm:${var.aws_region}:${data.aws_caller_identity.current.account_id}:parameter/tickvault/${var.environment}/dhan-depth/access-token",
          "arn:aws:ssm:${var.aws_region}:${data.aws_caller_identity.current.account_id}:parameter/tickvault/${var.environment}/holiday-stop-date",
          "arn:aws:ssm:${var.aws_region}:${data.aws_caller_identity.current.account_id}:parameter/tickvault/${var.environment}/drain-hold",
          "arn:aws:ssm:${var.aws_region}:${data.aws_caller_identity.current.account_id}:parameter/tickvault/${var.environment}/keep-alive-until",
          "arn:aws:ssm:${var.aws_region}:${data.aws_caller_identity.current.account_id}:parameter/tickvault/${var.environment}/deploy/binary-git-sha",
          "arn:aws:ssm:${var.aws_region}:${data.aws_caller_identity.current.account_id}:parameter/tickvault/${var.environment}/feed-address-status",
        ]
      },
      {
        Effect = "Allow"
        Action = [
          "ssm:DeleteParameter",
        ]
        Resource = [
          # Graceful release of dual-instance lock at shutdown only.
          "arn:aws:ssm:${var.aws_region}:${data.aws_caller_identity.current.account_id}:parameter/tickvault/${var.environment}/instance-lock",
          "arn:aws:ssm:${var.aws_region}:${data.aws_caller_identity.current.account_id}:parameter/tickvault/${var.environment}/instance-lock-*",
        ]
      },
      # 2026-08-21: a kms:Decrypt statement on alias/tickvault-groww lived here.
      # It existed for exactly one read -- the CMK-encrypted Groww access-token
      # parameter -- and that reader is gone with the Groww feed. Removed rather
      # than left in place: a standing decrypt grant on a key this role never
      # uses is privilege it no longer needs.
      {
        Effect = "Allow"
        Action = [
          "sns:Publish",
        ]
        Resource = aws_sns_topic.tv_alerts.arn
      },
      {
        Effect = "Allow"
        Action = [
          # CreateLogGroup + DescribeLogStreams added 2026-06-12: the agent
          # needs them to (re)create the /tickvault/prod/app group + stream and
          # to verify existing streams; without them PutLogEvents can be denied,
          # leaving the log group empty (the symptom this change fixes).
          "logs:CreateLogGroup",
          "logs:CreateLogStream",
          "logs:DescribeLogStreams",
          "logs:PutLogEvents",
          "cloudwatch:PutMetricData",
          # The amazon-cloudwatch-agent calls ec2:DescribeTags in `-m ec2` mode to
          # resolve instance metadata for metric dimensions. Without it the agent
          # retried a 403 UnauthorizedOperation for ~60s then failed config
          # validation, starving the tickvault restart in the deploy script
          # (incident 2026-06-09, deploy #228 — observability fault took the live
          # trading app down). DescribeTags has no resource-level scoping, so "*".
          "ec2:DescribeTags",
        ]
        Resource = "*"
      },
      {
        # S3 cold-bucket access for the box. Consumers (2026-07-13 audit):
        #   - partition manager S3 archival (partitions/* — the designed >90d
        #     cold-tier leg; STORAGE-GAP-04)
        #   (the BruteX cross-verify CSV read and the Groww NDJSON capture
        #    archival were the other two consumers; both left with the Groww
        #    feed on 2026-08-21. This grant is whole-bucket, so their departure
        #    narrows nothing by itself -- recorded so the next reader does not
        #    hunt for writers that no longer exist.)
        Effect = "Allow"
        Action = [
          "s3:GetObject",
          "s3:PutObject",
          "s3:ListBucket",
        ]
        Resource = [
          "arn:aws:s3:::tv-${var.environment}-cold/*",
          "arn:aws:s3:::tv-${var.environment}-cold"
        ]
      },
      {
        # Explicit Deny: only CI deploy-aws.yml may upload release artifacts
        # under deploys/*; the EC2 host must only read them, never overwrite.
        # Same for strategy-recipes/* (2026-12-24): brutex publishes there and
        # tickvault only lists and reads (brutex-strategy-host-2026-10-29.md
        # section 2); the whole-bucket grant above would allow a write.
        Effect = "Deny"
        Action = [
          "s3:PutObject",
          "s3:DeleteObject",
          "s3:DeleteObjectVersion",
        ]
        Resource = [
          "arn:aws:s3:::tv-${var.environment}-cold/deploys/*",
          "arn:aws:s3:::tv-${var.environment}-cold/strategy-recipes/*",
        ]
      },
      {
        # Plan item LF-7 (2026-11-12, owner Quote 57): the daily live paper fill
        # report copies its files to live-fill-logs/<date>/. The whole-bucket
        # grant above already covers that PutObject, so no new Allow is added
        # (it would narrow nothing). This explicit Deny is the real control: the
        # box can never delete a report copy, any version of it, whatever any
        # other statement allows. No lifecycle change (tv_cold only transitions).
        Effect = "Deny"
        Action = [
          "s3:DeleteObject",
          "s3:DeleteObjectVersion",
        ]
        Resource = "arn:aws:s3:::tv-${var.environment}-cold/live-fill-logs/*"
      },
      {
        # Plan PR MV (2026-11-06): the movers universe publisher writes ONE
        # object (live-view-bucket.tf). PutObject on that key only.
        Effect   = "Allow"
        Action   = ["s3:PutObject"]
        Resource = "arn:aws:s3:::tv-${var.environment}-live-view/movers/universe.json"
      },
      {
        # Plan PR MV review: the publisher builds only while a portal viewer
        # is active; it reads the Lambda's heartbeat. GetObject on that key only.
        Effect   = "Allow"
        Action   = ["s3:GetObject"]
        Resource = "arn:aws:s3:::tv-${var.environment}-live-view/movers/viewer.json"
      },
      {
        # NSE-holiday self-stop: the boot-time holiday gate
        # (`tickvault holiday-gate`) stops THIS instance on a non-trading
        # day so the Mon-Fri start cron never bills a full no-op day.
        # Scoped by the Name tag (NOT the instance ARN) on purpose — the
        # instance -> instance-profile -> role -> policy chain would create a
        # dependency cycle if this referenced aws_instance.tv_app directly.
        # The tag condition still limits the action to exactly the tv-app box.
        Effect = "Allow"
        Action = [
          "ec2:StopInstances",
        ]
        Resource = "arn:aws:ec2:${var.aws_region}:*:instance/*"
        Condition = {
          StringEquals = {
            "ec2:ResourceTag/Name" = "tv-${var.environment}-app"
          }
        }
      }
    ]
  })
}

resource "aws_iam_instance_profile" "tv_instance" {
  name = "tv-${var.environment}-instance-profile"
  role = aws_iam_role.tv_instance.name
}

# SSM Managed-Instance Core — REQUIRED for the deploy-aws.yml workflow to run
# `aws ssm send-command` against this box (download binary -> smoke test ->
# atomic swap -> restart). The inline policy above grants ssm:GetParameter etc.
# for the APP to read its secrets, but the SSM *agent* needs a separate set of
# permissions (ssm:UpdateInstanceInformation, ssmmessages:*, ec2messages:*) to
# register the instance as a "managed instance". Without this attachment,
# send-command fails with `InvalidInstanceId: Instances not in a valid state
# for account` (observed in deploy-aws run #98, 2026-05-30). This AWS-managed
# policy is the standard, least-privilege way to enable SSM management +
# Session Manager (the operator's tunnel access in
# docs/runbooks/aws-access-from-anywhere.md also depends on it).
resource "aws_iam_role_policy_attachment" "tv_instance_ssm_core" {
  role       = aws_iam_role.tv_instance.name
  policy_arn = "arn:aws:iam::aws:policy/AmazonSSMManagedInstanceCore"
}

# ---------------------------------------------------------------------------
# EC2 instance + EIP
# ---------------------------------------------------------------------------

resource "aws_instance" "tv_app" {
  ami           = var.ami_id
  instance_type = var.instance_type
  # 2026-08-08 (Quote 13): the zone is now a VARIABLE, not a hardcoded "a".
  # Changing var.availability_zone re-places the instance in a zone that HAS
  # capacity — the whole point of the multi-AZ change. Note this forces a
  # REPLACEMENT (an instance cannot move zones), which is expected and is why
  # the migration is snapshot-based; see the plan's Phase 2.
  subnet_id              = aws_subnet.public[var.availability_zone].id
  vpc_security_group_ids = [aws_security_group.tv_app.id]
  key_name               = var.key_name
  iam_instance_profile   = aws_iam_instance_profile.tv_instance.name
  # Basic 5-minute EC2 monitoring is free; disabling paid 1-minute Detailed
  # Monitoring saves CloudWatch custom/detailed metric spend without replacing
  # the instance (CWAgent still ships host disk telemetry directly).
  monitoring = false

  # Terminate-protection ON (terminate destroys the EBS root volume + all
  # QuestDB data — the one truly irreversible action). To intentionally
  # `terraform destroy`, operator first runs:
  #   aws ec2 modify-instance-attribute --instance-id <id> --no-disable-api-termination
  # then re-applies with the flag false. Two-step destroy = the defense.
  #
  # Stop-protection OFF (operator lock 2026-05-29): the weekday 16:30 IST
  # EventBridge stop cron AND scripts/aws-upgrade-instance.sh BOTH need
  # ec2:StopInstances. `disable_api_stop = true` would silently block the
  # daily auto-stop → instance runs 24/7 → ~720 hrs/mo → a many-times-over bill
  # instead of the locked monthly figure (~₹2,919 under the 2026-06-30 r8g.large
  # lock; ~₹1,289 under the 2026-07-15 t4g.medium lock — corrected 2026-07-19
  # from the stated ~₹1,471 after the live 30 GB root verification; hard
  # TARGET < ₹1,000/mo per the 2026-07-19 ruling — see aws-budget.md), and would block the
  # in-place instance-type flips (up OR down).
  # Stop is reversible (EBS + data survive a stop) so it needs no guard.
  disable_api_termination = true
  disable_api_stop        = false

  metadata_options {
    http_endpoint               = "enabled"
    http_tokens                 = "required" # IMDSv2 mandatory
    http_put_response_hop_limit = 1
  }

  root_block_device {
    volume_type           = "gp3"
    volume_size           = var.ebs_gp3_size_gb
    iops                  = var.ebs_gp3_iops
    throughput            = var.ebs_gp3_throughput
    encrypted             = true
    delete_on_termination = false
    tags = {
      Name = "tv-${var.environment}-root"
    }
  }

  # user_data is the ONE-TIME bootstrap (installs Docker, clones repo, first
  # boot). After bootstrap, code deploys happen over SSM (git pull && docker
  # compose up) — NEVER by re-running user_data. So drift in this template must
  # NOT trigger an instance replace (replace = fresh root volume = QuestDB data
  # orphaned). false here + user_data in ignore_changes below = belt+suspenders.
  user_data_replace_on_change = false
  user_data = templatefile("${path.module}/user-data.sh.tftpl", {
    environment = var.environment
    region      = var.aws_region
  })

  tags = {
    Name = "tv-${var.environment}-app"
  }

  # NEVER let `terraform apply` replace or re-type the running box:
  #   - ami:           AMI refresh updates the default for NEW instances only;
  #                    existing instance keeps its AMI (no replace).
  #   - instance_type: instance-type flips (2026-06-30 m8g.large → r8g.large;
  #                    2026-07-15 r8g.large → t4g.medium downsize) are done
  #                    out-of-band by scripts/aws-upgrade-instance.sh or the
  #                    guarded downsize-instance.yml workflow at a controlled
  #                    off-market time. Terraform must not fight that or revert
  #                    it. The var.instance_type validation pins r8g.xlarge
  #                    for any fresh provision.
  #                    ⚠ CORRECTED 2026-10-11: this said the validation
  #                    documented t4g.medium as the desired type. It pins
  #                    r8g.xlarge (Quote 13, 2026-08-08); t4g.medium is history.
  #   - user_data:     bootstrap-only (see note above); deploys are over SSM.
  #   - root_block_device size/iops/throughput: scripts/aws-upgrade-instance.sh
  #                    bumps these ONLINE (aws ec2 modify-volume, no stop, no data
  #                    loss). gp3 can grow but NOT shrink, so a later `terraform
  #                    apply` must NOT revert a script-bumped value back to the var
  #                    default (that would degrade QuestDB I/O, and a size revert is
  #                    impossible anyway). Ignoring them keeps the var as the
  #                    intent-for-fresh-provision while the live volume is owned by
  #                    the upgrade script.
  lifecycle {
    ignore_changes = [
      ami,
      instance_type,
      user_data,
      root_block_device[0].volume_size,
      root_block_device[0].iops,
      root_block_device[0].throughput,
    ]
  }
}

# The one fixed public address (Elastic IP). Two switches (owner Quote 68
# step 3, 2026-12-24, docs/runbooks/eip-release.md):
#   enable_eip  keeps it allocated to this account; false releases it for good.
#   attach_eip  attaches it to the server; false leaves the server on the
#               random address AWS gives it at each start.
# The attachment is its own resource below. `instance` must never come back on
# aws_eip: removing it here does NOT detach the address (terraform reports "no
# changes"), so the setting would say one thing and AWS another.
resource "aws_eip" "tv_app" {
  count  = var.enable_eip ? 1 : 0
  domain = "vpc"

  tags = {
    Name = "tv-${var.environment}-eip"
  }

  lifecycle {
    prevent_destroy = true
  }
}

# The attachment. On a morning when Dhan refuses the random address the
# start-watchdog Lambda (mode address_check) attaches the kept one by itself;
# with attach_eip = false terraform does not know about that attachment and
# leaves it alone.
resource "aws_eip_association" "tv_app" {
  count               = var.enable_eip && var.attach_eip ? 1 : 0
  allocation_id       = aws_eip.tv_app[0].id
  instance_id         = aws_instance.tv_app.id
  allow_reassociation = true

  # AWS never reports allow_reassociation back, so an imported association
  # reads as changed and would be REPLACED (detached and attached again) on
  # the running server. prevent_destroy makes any other forced replace fail
  # the plan instead. REMOVE prevent_destroy in the change that sets
  # attach_eip = false, or that plan fails too. It does not stop a plain
  # revert: deleting this block deletes the guard with it (use the `removed`
  # block of docs/runbooks/eip-release.md §2).
  lifecycle {
    ignore_changes  = [allow_reassociation]
    prevent_destroy = true
  }
}

# Takes over the attachment AWS already has, without touching it. Read the id
# live just before the merge (aws ec2 describe-addresses, AssociationId): a
# stale id makes every plan fail. DELETE this block in the change that sets
# attach_eip = false: with the association gone, every later plan would fail.
import {
  to = aws_eip_association.tv_app[0]
  id = "eipassoc-018c7b6e85a05be27"
}

# ---------------------------------------------------------------------------
# SNS topic for CRITICAL alerts
# ---------------------------------------------------------------------------

resource "aws_sns_topic" "tv_alerts" {
  name = "tv-${var.environment}-alerts"
}

# ---------------------------------------------------------------------------
# CloudWatch log group
# ---------------------------------------------------------------------------

resource "aws_cloudwatch_log_group" "tv_app" {
  name              = "/tickvault/${var.environment}/app"
  retention_in_days = 7 # 14 days hot, S3 lifecycle handles cold
}

# ---------------------------------------------------------------------------
# EventBridge weekday start/stop schedule. Operator NARROWED the window back to
# 08:30-16:30 IST on 2026-06-05 (verbatim: "make the aws instance start and stop
# from 8.30 am till 4.30 pm") — supersedes the 2026-06-02 08:00-17:00 widening.
# Trading WEEKDAYS only (Mon-Fri); weekends + NSE holidays = instance OFF unless
# the operator manually starts it. Rules call SSM Automation to start/stop.
#
# Cost: -1 hr/day vs the 08:00-17:00 window (~-₹120/mo). The 08:30 start still
# gives the documented boot budget (§10) before the 09:00 pre-open.
#
# IST offset is UTC+5:30, so:
#   Weekday start 08:30 IST = 03:00 UTC (Mon-Fri)
#   Weekday stop  16:30 IST = 11:00 UTC (Mon-Fri)  [2026-10-22 Quote 37; was
#                 17:30 IST = 12:00 UTC from 2026-08-08, Quote 14]
# ---------------------------------------------------------------------------

resource "aws_cloudwatch_event_rule" "daily_start" {
  name                = "tv-${var.environment}-daily-start"
  description         = "Start tickvault instance at 08:30 IST on trading weekdays (Mon-Fri)"
  schedule_expression = "cron(0 3 ? * MON-FRI *)"
  # RESUME 2026-07-06 per operator GO (moved up from Thu Jul 9): explicit state
  # so terraform re-enables this rule. The Jul 4 pause set state = "DISABLED";
  # the #1404 revert REMOVED the attribute, and with `state` absent the AWS
  # provider stops managing rule state - the rule stayed DISABLED on AWS.
  # Audit PR30 (2026-09-27): DISABLED while the budget-stop latch holds, so
  # an apply never re-enables the rule the hard-stop guard disabled on a
  # budget breach (variables.tf daily_start_enabled; terraform-apply.yml).
  state = var.daily_start_enabled ? "ENABLED" : "DISABLED"
}

# 2026-08-08 (operator Quote 14): stop moved 16:30 -> 17:30 IST for the 9-hour
# window (08:30-17:30). 12:00 UTC = 17:30 IST.
#
# The START is deliberately UNCHANGED at 08:30. That is what makes this change
# cheap: five Lambda/alarm schedules are timed as offsets from the 08:30 start
# (start-watchdog arm + retry, market-open-readiness, boot-heartbeat window
# open, deploy-watchdog) and every one of them stays correct. Only the two
# stop-side schedules move.
#
# 2026-10-22 (operator Quote 37, plan item 64): stop moved back 17:30 -> 16:30
# IST (11:00 UTC). Start stays 08:30.
#
# 2026-12-27 (operator Quote 71, MCX Choice B): stop moved 16:30 -> 00:35 IST
# Tue-Sat (19:05 UTC Mon-Fri) so MCX evening sessions through 23:55 IST plus
# post-close drains finish before shutdown. Start stays 08:30 IST (03:00 UTC).
#
# KEEP IN LOCKSTEP (each force-stops or false-alarms if it disagrees):
#   - start-watchdog-lambda.tf stop_check cron -> 00:50 IST, cron(20 19 ? * MON-FRI *)
#   - start_watchdog.rs STOP_TRIGGER_UTC_HOUR = 19, STOP_TRIGGER_UTC_MINUTE = 5
#   - start_watchdog.rs OPERATING_CLOSE_IST_MINUTES = 24*60+35 (curfew; inclusive through 19:05 UTC)
#   - hard_stop_guard.rs in_up_window upper bound = 19:05 UTC (00:35 IST, inclusive)
#   - shutdown_class.rs SCHEDULED_DAILY_STOP_SECS_OF_DAY_IST = 2,100 (00:35 IST)
#     and tickvault_common::constants::SCHEDULED_DAILY_STOP_SESSION_SECS_IST = 88,500
# Pinned by crates/aws-lambdas/tests/stop_window_lockstep_guard.rs and
# shutdown_class::test_scheduled_daily_stop_matches_the_main_tf_daily_stop_cron.
#
# Operator Quote 31 (2026-10-21): this rule now fires the start-watchdog
# Lambda (mode "daily_stop", target in start-watchdog-lambda.tf), which skips
# the stop while the app's drain hold says the day's data is still going into
# the database. The hold can never keep the box past 07:30 IST.
resource "aws_cloudwatch_event_rule" "daily_stop" {
  name                = "tv-${var.environment}-daily-stop"
  description         = "Stop tickvault instance at 00:35 IST Tue-Sat (19:05 UTC Mon-Fri) after trading weekdays"
  schedule_expression = "cron(5 19 ? * MON-FRI *)"
  state               = "ENABLED"
}

# ---------------------------------------------------------------------------
# EventBridge → SSM Automation → EC2 start/stop targets
#
# Without targets the schedule rules above are dormant — they fire on cron
# but nothing happens. These resources wire each rule to AWS-managed SSM
# Automation documents that actually call ec2:StartInstances /
# ec2:StopInstances on our specific instance.
#
# IAM flow:
#   EventBridge (events.amazonaws.com)
#     → assumes `eventbridge_ec2_scheduler` role
#     → starts SSM Automation document `AWS-StartEC2Instance`
#     → SSM Automation uses the same role to call ec2:StartInstances
#
# The 2 rules (daily start + daily stop, Mon-Fri) share the same role —
# scoped to this one instance ARN.
# ---------------------------------------------------------------------------

data "aws_region" "current" {}
data "aws_caller_identity" "current" {}

resource "aws_iam_role" "eventbridge_ec2_scheduler" {
  name = "tv-${var.environment}-eventbridge-ec2-scheduler"

  assume_role_policy = jsonencode({
    Version = "2012-10-17"
    Statement = [
      {
        Effect = "Allow"
        Principal = {
          Service = ["events.amazonaws.com", "ssm.amazonaws.com"]
        }
        Action = "sts:AssumeRole"
        Condition = {
          StringEquals = {
            "aws:SourceAccount" = data.aws_caller_identity.current.account_id
          }
        }
      }
    ]
  })
}

resource "aws_iam_role_policy" "eventbridge_ec2_scheduler" {
  name = "tv-${var.environment}-eventbridge-ec2-scheduler"
  role = aws_iam_role.eventbridge_ec2_scheduler.id

  policy = jsonencode({
    Version = "2012-10-17"
    Statement = [
      {
        # 2026-08-10 (security review): the two Describe* actions have no
        # resource-level condition in IAM and must stay "*". Start/Stop do,
        # and previously rode along on the same "*" — giving the daily
        # start/stop cron authority over every instance in the account. Split
        # so the schedule can only touch the box it schedules.
        Effect = "Allow"
        Action = [
          "ec2:DescribeInstances",
          "ec2:DescribeInstanceStatus"
        ]
        Resource = "*"
      },
      {
        Effect = "Allow"
        Action = [
          "ec2:StartInstances",
          "ec2:StopInstances"
        ]
        Resource = "arn:aws:ec2:${var.aws_region}:*:instance/*"
        Condition = {
          StringEquals = {
            "ec2:ResourceTag/Name" = "tv-${var.environment}-app"
          }
        }
      },
      {
        Effect = "Allow"
        Action = [
          "ssm:StartAutomationExecution"
        ]
        Resource = [
          # IAM evaluates StartAutomationExecution for AWS-owned documents
          # against the document/ ARN (empty account field) — verified via
          # CloudTrail AccessDenied on 2026-07-02: the denied resource is
          # arn:aws:ssm:ap-south-1::document/AWS-StartEC2Instance. Keep the
          # automation-definition/ form too (EventBridge target ARN shape).
          "arn:aws:ssm:${data.aws_region.current.name}::document/AWS-StartEC2Instance",
          "arn:aws:ssm:${data.aws_region.current.name}::document/AWS-StopEC2Instance",
          "arn:aws:ssm:${data.aws_region.current.name}::automation-definition/AWS-StartEC2Instance:*",
          "arn:aws:ssm:${data.aws_region.current.name}::automation-definition/AWS-StopEC2Instance:*",
          # Layer 2 (CloudTrail 2026-07-03 03:00:23Z): after the document/ ARN
          # layer (#1323) passed, IAM ALSO evaluates the EventBridge->SSM
          # Automation invoke against the account-scoped execution ARN being
          # created (arn:aws:ssm:ap-south-1:<acct>:automation-execution/*).
          # Without this entry every fire is AccessDenied -> 5 retries -> DLQ.
          "arn:aws:ssm:${data.aws_region.current.name}:${data.aws_caller_identity.current.account_id}:automation-execution/*"
        ]
      },
      {
        # The daily start target passes only this role as AutomationAssumeRole.
        Effect   = "Allow"
        Action   = "iam:PassRole"
        Resource = aws_iam_role.eventbridge_ec2_scheduler.arn
        Condition = {
          StringEquals = {
            "iam:PassedToService" = "ssm.amazonaws.com"
          }
        }
      }
    ]
  })
}

locals {
  ssm_start_arn = "arn:aws:ssm:${data.aws_region.current.name}::automation-definition/AWS-StartEC2Instance:$DEFAULT"
}

resource "aws_cloudwatch_event_target" "daily_start" {
  rule      = aws_cloudwatch_event_rule.daily_start.name
  target_id = "start-instance"
  arn       = local.ssm_start_arn
  role_arn  = aws_iam_role.eventbridge_ec2_scheduler.arn

  input = jsonencode({
    InstanceId           = [aws_instance.tv_app.id]
    AutomationAssumeRole = [aws_iam_role.eventbridge_ec2_scheduler.arn]
  })

  # Self-heal a transient SSM/EC2 throttle at 08:30 IST instead of silently
  # dropping the start (the recurring "08:30 auto-start FAILED" incidents).
  # Retries within a 10-min window keep the box-up attempt going until well
  # before the 08:45 watchdog; an exhausted ladder dead-letters + alarms.
  retry_policy {
    maximum_retry_attempts       = 5
    maximum_event_age_in_seconds = 600
  }

  dead_letter_config {
    arn = aws_sqs_queue.eventbridge_dlq.arn
  }
}

# The daily_stop TARGET lives in start-watchdog-lambda.tf since operator
# Quote 31 (2026-10-21): the daily stop (16:30 since 2026-10-22) now invokes the start-watchdog Lambda
# (mode "daily_stop"), which honours the app's drain hold, instead of the SSM
# stop automation, which could not. The rule above is unchanged.

# S3 cold-storage bucket for tick data > 14 days old.
resource "aws_s3_bucket" "tv_cold" {
  bucket = "tv-${var.environment}-cold"
}

# Versioning ON (operator Quotes 27 + 28, 2026-09-29, ITEM 45f): an overwrite
# or a delete leaves the prior version in place. Suspending it is a REJECT in
# docs/claude-rules-full/project/daily-universe-scope-expansion-2026-05-27.md.
resource "aws_s3_bucket_versioning" "tv_cold" {
  bucket = aws_s3_bucket.tv_cold.id

  versioning_configuration {
    status = "Enabled"
  }
}

# Objects move to cheaper tiers and are NEVER expired (Quotes 27 + 28,
# 2026-09-29, ITEM 45f). The 5-year expiry this block used to carry was
# removed: SEBI's five years is a floor, not a ceiling, and the operator
# ordered that nothing captured is ever deleted. No rule here may expire a
# current or a noncurrent version; crates/common/tests/aws_infra_wiring.rs
# fails the build if one is added.
resource "aws_s3_bucket_lifecycle_configuration" "tv_cold" {
  bucket = aws_s3_bucket.tv_cold.id

  # A lifecycle configuration on a versioned bucket must be applied after
  # versioning is enabled.
  depends_on = [aws_s3_bucket_versioning.tv_cold]

  rule {
    id     = "tick-cold-tiering"
    status = "Enabled"

    filter {}

    transition {
      days          = 0
      storage_class = "INTELLIGENT_TIERING"
    }

    transition {
      days          = 30
      storage_class = "GLACIER_IR"
    }

    # A version replaced or deleted is kept, on a cheaper tier.
    noncurrent_version_transition {
      noncurrent_days = 7
      storage_class   = "GLACIER_IR"
    }
  }

  # Raw capture-at-receipt WAL segments (ITEM 45e uploads them here). They are
  # read back only to rebuild a day. Operator Quote 53 (2026-11-11) + 2026-12-02
  # sub-₹5,000 cost-cut mandate: move raw-frames/ to Glacier Instant Retrieval
  # after 1 day (current and noncurrent alike; ~80% cheaper than Standard,
  # readable at once, nothing deleted or expired).
  rule {
    id     = "raw-frames-glacier-ir"
    status = "Enabled"

    filter {
      prefix = "raw-frames/"
    }

    transition {
      days          = 1
      storage_class = "GLACIER_IR"
    }

    # Operator Quote 68 (2026-12-24): older than 120 days, on to Deep Archive.
    # 120 keeps the 90-day Glacier Instant minimum. Kept forever; reading one
    # back needs a restore first (about 12 hours).
    transition {
      days          = 120
      storage_class = "DEEP_ARCHIVE"
    }

    noncurrent_version_transition {
      noncurrent_days = 1
      storage_class   = "GLACIER_IR"
    }

    noncurrent_version_transition {
      noncurrent_days = 120
      storage_class   = "DEEP_ARCHIVE"
    }
  }

  # Operator Quote 68 (2026-12-24): the saved tables (ticks, quotes, order
  # book, candles) move to Glacier Instant Retrieval after 1 day instead of
  # 30. Readable at once, never Deep Archive, nothing deleted.
  rule {
    id     = "questdb-partitions-glacier-ir"
    status = "Enabled"

    filter {
      prefix = "questdb-partitions/"
    }

    transition {
      days          = 1
      storage_class = "GLACIER_IR"
    }

    noncurrent_version_transition {
      noncurrent_days = 1
      storage_class   = "GLACIER_IR"
    }
  }
}

resource "aws_s3_bucket_public_access_block" "tv_cold" {
  bucket                  = aws_s3_bucket.tv_cold.id
  block_public_acls       = true
  block_public_policy     = true
  ignore_public_acls      = true
  restrict_public_buckets = true
}

# ---------------------------------------------------------------------------
# Quote 53 date gate (2026-11-11). The owner authorized the alarm review
# (docs/audits/2026-11-alarm-review.md), the metric trim and the dashboard
# delete "FROM DECEMBER". terraform-apply.yml applies on every push to main
# that touches this directory and again on its weekday retries, so merging
# this change in November would apply it in November. This precondition
# refuses any plan made before 2026-12-01 00:00 IST (2026-11-30 18:30 UTC):
# the apply job fails with the message below and nothing changes in AWS.
#
# plantimestamp() is the time the plan was made (known at plan time, Terraform
# 1.5+); `terraform validate` sees it as unknown, so validation still passes.
# Honest cost: while the gate holds, EVERY terraform apply fails, not only the
# Quote 53 part, and each failed run reports itself. Merge on or after
# 1 December to avoid that. Delete this block in the first change after
# 2026-12-01. Pinned by crates/common/tests/quote53_alarm_review_cover_guard.rs.
#
# This gate covers ONLY the terraform half. The metric trim in
# deploy/aws/cloudwatch-agent.json reaches the box through deploy-aws.yml and
# the morning boot copy, with no terraform in the path; test 9 of the same
# guard fails the build while that trimmed file is in the tree before
# 2026-12-01 00:00 IST (same quote53_early_apply_approved switch).
# ---------------------------------------------------------------------------
resource "terraform_data" "quote53_not_before_december" {
  lifecycle {
    precondition {
      condition     = var.quote53_early_apply_approved || timecmp(plantimestamp(), "2026-11-30T18:30:00Z") >= 0
      error_message = "Quote 53 (alarm cuts, metric trim, dashboard delete) may be applied only on or after 1 December 2026 IST. Wait until then, or record the owner's dated go-ahead under Quote 53 and set the quote53_early_apply_approved default to true in the same change."
    }
  }
}
