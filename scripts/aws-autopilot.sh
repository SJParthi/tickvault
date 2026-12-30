#!/usr/bin/env bash
# =============================================================================
# aws-autopilot.sh — self-check + auto-heal the tickvault AWS deployment.
# =============================================================================
# Runs from GitHub Actions (aws-autopilot.yml) with AWS creds already
# configured. Checks every layer of the running deployment and AUTO-FIXES what
# it safely can, alerting (Telegram via SNS) only when human eyes are needed.
#
# Design rules:
#   - Idempotent: safe to run every 15 min. Each check is independent.
#   - Conservative healing: only actions that cannot lose data.
#   - Market-hours aware: a STOPPED box outside the trading window is EXPECTED
#     (EventBridge stop schedule) — not an error. We do NOT fight that schedule.
#   - Never silent: every run posts a one-line Telegram summary.
#
# Exit code: 0 when everything is healthy or was auto-healed; 1 when any issue
# is left UNHEALED — on every trigger, scheduled runs included.
#
# (`strict` is kept for existing dispatch inputs; it changes nothing.)
# =============================================================================
set -uo pipefail

REGION="${AWS_REGION:-ap-south-1}"
# Single real env (operator 2026-06-30): default prod. NO real orders —
# production.toml locks dry_run=true.
ENVIRONMENT="${TV_ENVIRONMENT:-prod}"
STRICT="${STRICT:-no}"

# --- instance identity: the TAG is the authority, the secret is a hint -------
# 2026-08-10. This script used to take EC2_INSTANCE_ID as gospel and abort when
# it was empty. That made a stale-or-unset repo secret able to disable the one
# lane whose entire job is noticing that the repo secret is stale — a watchdog
# switched off by the fault it watches for. It also meant a human had to rotate
# a secret before ANY self-healing could resume.
#
# Now the live box is discovered from its Name tag on every run and used
# directly, so autopilot keeps working through a secret rotation that never
# happened. The secret is compared, and a mismatch is reported as an issue
# (below, once note_issue exists) instead of being fatal.
SECRET_INSTANCE_ID="${EC2_INSTANCE_ID:-}"
INSTANCE_ID=""
SECRET_DRIFT_MSG=""

SECRET_DRIFT_SEVERITY=""
RESOLVED_IDS=$(aws ec2 describe-instances --region "$REGION" \
  --filters "Name=tag:Name,Values=tv-${ENVIRONMENT}-app" \
            "Name=instance-state-name,Values=pending,running,stopping,stopped" \
  --query 'Reservations[].Instances[].InstanceId' --output text 2>/dev/null) || { echo "::error::aws ec2 describe-instances failed in $REGION — aborting instead of falling back to secret"; exit 1; }
RESOLVED_COUNT=$(printf '%s\n' $RESOLVED_IDS | grep -c . || true)

if [ "$RESOLVED_COUNT" -gt 1 ]; then
  # Refuse to guess which box to heal. Two instances carrying the prod Name tag
  # is itself the emergency; picking one and running SSM against it could
  # restart the wrong machine.
  echo "::error::$RESOLVED_COUNT instances carry tag Name=tv-${ENVIRONMENT}-app — refusing to guess which one to operate on. Found: $RESOLVED_IDS"
  exit 1
elif [ "$RESOLVED_COUNT" -eq 1 ]; then
  INSTANCE_ID=$(printf '%s\n' $RESOLVED_IDS | head -1)
  if [ -n "$SECRET_INSTANCE_ID" ] && [ "$SECRET_INSTANCE_ID" != "$INSTANCE_ID" ]; then
    SECRET_DRIFT_SEVERITY="cosmetic"
    SECRET_DRIFT_MSG="EC2_INSTANCE_ID secret is STALE — it names ${SECRET_INSTANCE_ID}, but the live \
tv-${ENVIRONMENT}-app instance is ${INSTANCE_ID}. Autopilot healed itself by using the live id, so this \
run is valid. Rotating the secret to ${INSTANCE_ID} (Settings > Secrets and \
variables > Actions) is OPTIONAL TIDY-UP only: as of 2026-08-20 every lane (autopilot, deploy, resize, aws-control) tag-resolves the live box, so a stale secret can no longer misdirect anything."
  fi
else
  # Tag lookup found nothing. Fall back to the secret rather than giving up —
  # a missing tag is a weaker signal than a configured id.
  INSTANCE_ID="$SECRET_INSTANCE_ID"
  if [ -z "$INSTANCE_ID" ]; then
    echo "::error::no instance carries tag Name=tv-${ENVIRONMENT}-app in $REGION and EC2_INSTANCE_ID is unset — nothing to check."
    exit 1
  fi
  SECRET_DRIFT_SEVERITY="issue"
  SECRET_DRIFT_MSG="no instance carries tag Name=tv-${ENVIRONMENT}-app in ${REGION} — falling back to the \
EC2_INSTANCE_ID secret (${INSTANCE_ID}). Either the box was terminated without being recreated, or its \
Name tag is wrong. Every tag-discovery lane (deploy, resize) is blind until this is corrected."
fi

ISSUES=()       # human-action-needed
HEALED=()       # auto-fixed this run
OK=()           # already healthy

note_ok()     { OK+=("$1");     echo "OK    : $1"; }
note_heal()   { HEALED+=("$1"); echo "HEAL  : $1"; }
note_issue()  { ISSUES+=("$1"); echo "ISSUE : $1"; }

# Report instance-identity drift now that the note_* helpers exist.
#
# 2026-08-20 — SEVERITY SPLIT. This used to be an unconditional `note_issue`,
# which fails the run AND pages Telegram. After the 2026-08-12 instance
# recreate left `EC2_INSTANCE_ID` naming the old box, that meant a page and a
# red run EVERY 15 MINUTES of every trading day — 30 of 30 recent runs failed
# on this one cosmetic line. Alert fatigue on a self-healed condition is the
# audit Rule 10 "edge-triggered only" violation, and it buried the REAL
# 2026-08-20 outage (app down all morning) in identical-looking noise.
#
# The two drift cases are NOT the same severity:
#   cosmetic — tag resolved fine, the secret merely disagrees. Every lane
#              tag-resolves the live box now, so nothing can be misdirected.
#              Informational: no page, no red run.
#   issue    — the Name tag resolved NOTHING and we fell back to the secret.
#              Tag discovery is blind, so deploy/resize really are at risk.
#              Still a hard issue: page and fail.
if [ -n "$SECRET_DRIFT_MSG" ]; then
  if [ "$SECRET_DRIFT_SEVERITY" = "issue" ]; then
    note_issue "$SECRET_DRIFT_MSG"
  else
    note_ok "$SECRET_DRIFT_MSG"
  fi
fi
# --- helper: run a shell command ON the box via SSM, capture stdout ----------
ssm_run() {
  local cmd="$1" esc cid out status
  esc="${cmd//\\/\\\\}"; esc="${esc//\"/\\\"}"; esc="${esc//$'\n'/\\n}"; esc="${esc//$'\r'/\\r}"; esc="${esc//$'\t'/\\t}"
  cid=$(aws ssm send-command --region "$REGION" --instance-ids "$INSTANCE_ID" \
    --document-name "AWS-RunShellScript" --parameters "{\"commands\":[\"$esc\"]}" \
    --query 'Command.CommandId' --output text 2>/dev/null) || return 1
  # wait (bounded)
  for _ in $(seq 1 20); do
    status=$(aws ssm get-command-invocation --region "$REGION" \
      --command-id "$cid" --instance-id "$INSTANCE_ID" \
      --query 'Status' --output text 2>/dev/null || echo Pending)
    [ "$status" = "InProgress" ] || [ "$status" = "Pending" ] || break
    sleep 3
  done
  aws ssm get-command-invocation --region "$REGION" \
    --command-id "$cid" --instance-id "$INSTANCE_ID" \
    --query 'StandardOutputContent' --output text 2>/dev/null
}

# --- up-window (UTC trading day): 03:00-10:50 UTC = 08:30-16:20 IST ----------
# Stops 10m before 16:30 IST daily_stop; stop tail is 10:50-11:20 UTC (16:20-16:50 IST).
is_box_up_window() {
  local h m dow t
  h=$(date -u +%H); m=$(date -u +%M)
  dow=$(date -u +%u)   # 1=Mon..7=Sun (UTC trading day; avoids Sat/Mon IST wrap)
  t=$((10#$h * 100 + 10#$m))
  [ "$dow" -le 5 ] && [ "$t" -ge 300 ] && [ "$t" -lt 1050 ]
}
is_stop_tail() { local h m dow t; h=$(date -u +%H); m=$(date -u +%M); dow=$(date -u +%u); t=$((10#$h * 100 + 10#$m)); [ "$dow" -le 5 ] && [ "$t" -ge 1050 ] && [ "$t" -le 1120 ]; }

# --- did the owner stop the box himself? (Quote 69 row 10) Also run by deploy-aws.yml
# The note names the operating day (from 08:30 IST = 03:00 UTC) of his stop. An
# older day counts while the 08:30 start is off and nothing launched the box since.
owner_keeps_it_off() {
  local day ran; day=$(aws ssm get-parameter --region "$REGION" --name "/tickvault-guard/${ENVIRONMENT}/owner-stop-day" --query 'Parameter.Value' --output text 2>/dev/null) || return 1
  [ "$day" = "$(date -u -d '-3 hours' +%F)" ] || { [[ "$day" =~ ^20[0-9]{2}-[0-9]{2}-[0-9]{2}$ ]] && ran=$(aws ec2 describe-instances --region "$REGION" --instance-ids "$INSTANCE_ID" --query 'Reservations[0].Instances[0].LaunchTime' --output text 2>/dev/null) && [[ "$ran" == 20* && "$ran" < "$(date -u -d "$day +1 day" +%F)T03" ]] && [ "$(aws events describe-rule --region "$REGION" --name "tv-${ENVIRONMENT}-daily-start" --query State --output text 2>/dev/null)" = DISABLED ]; }
}

# --- diagnostic: is the EventBridge daily-start rule healthy? ----------------
# Called when the box is found stopped DURING the up-window, i.e. the 08:30
# start should have run but didn't. Says WHICH layer failed.
diagnose_eventbridge_start() {
  local rule="tv-prod-daily-start" state today execs
  state=$(aws events describe-rule --region "$REGION" --name "$rule" \
    --query 'State' --output text 2>/dev/null || echo MISSING)
  if [ "$state" = "MISSING" ]; then
    note_issue "EventBridge rule '$rule' is MISSING — run terraform-apply (the 08:30 auto-start does not exist)"
    return
  fi
  if [ "$state" != "ENABLED" ]; then
    note_issue "EventBridge rule '$rule' state=$state (not ENABLED) — re-enable it; the box will not auto-start until then"
    return
  fi
  # Rule exists + enabled, but the box is still stopped in the up-window =>
  # the rule fired but the SSM AWS-StartEC2Instance automation failed (IAM /
  # PassRole / capacity). Surface the most recent start-automation outcome.
  today=$(TZ='Asia/Kolkata' date +%F)
  execs=$(aws ssm describe-automation-executions --region "$REGION" \
    --filters "Key=DocumentNamePrefix,Values=AWS-StartEC2Instance" \
    --query 'AutomationExecutionMetadataList[0].[AutomationExecutionStatus,ExecutionStartTime]' \
    --output text 2>/dev/null || echo "none")
  note_issue "EventBridge rule '$rule' ENABLED but box stopped in up-window — start-automation likely failed (last AWS-StartEC2Instance: ${execs}). Autopilot is starting the box now; check the rule target IAM (PassRole) if this repeats daily."
}

echo "===== tickvault AWS autopilot — $(date -u +%FT%TZ) ====="
echo "instance=$INSTANCE_ID region=$REGION env=$ENVIRONMENT strict=$STRICT"

# ---------------------------------------------------------------------------
# 1. Instance state
# ---------------------------------------------------------------------------
STATE=$(aws ec2 describe-instances --region "$REGION" --instance-ids "$INSTANCE_ID" \
  --query 'Reservations[0].Instances[0].State.Name' --output text 2>/dev/null || echo unknown)
if [ "$STATE" = "running" ]; then
  note_ok "EC2 instance running"
elif [ "$STATE" = "stopped" ]; then
  if is_box_up_window; then
    # Holiday-stop marker (2026-07-07): the holiday gate stops the box on a
    # weekday NSE holiday and stamps today's IST date here; never fight it.
    HOLIDAY_MARKER=$(aws ssm get-parameter --region "$REGION" \
      --name "/tickvault/${ENVIRONMENT}/holiday-stop-date" \
      --query 'Parameter.Value' --output text 2>/dev/null || echo "")
    # Budget-stop latch (audit PR30): fail closed on non-ParameterNotFound errors.
    BUDGET_ERR=$(mktemp); BUDGET_LATCH=""; BUDGET_UNREADABLE=0
    if ! BUDGET_LATCH=$(aws ssm get-parameter --region "$REGION" --name "/tickvault-guard/${ENVIRONMENT}/budget-stop-month" --query 'Parameter.Value' --output text 2>"$BUDGET_ERR"); then
      grep -q 'ParameterNotFound' "$BUDGET_ERR" || BUDGET_UNREADABLE=1; BUDGET_LATCH=""
    fi; rm -f "$BUDGET_ERR"
    CAL=config/base.toml; SESSION_DAY=$(date -u -d '-3 hours' +%F); TODAY_IST="$SESSION_DAY"; NOW_HM=$(TZ='Asia/Kolkata' date +%H%M); if [ "$((10#$NOW_HM))" -lt 35 ]; then NOW_HM=$((2400 + 10#$NOW_HM)); fi
    if [ -n "$HOLIDAY_MARKER" ] && [ "$HOLIDAY_MARKER" = "$TODAY_IST" ]; then
      note_ok "EC2 instance stopped (expected — NSE-holiday self-stop marker for today)"
    elif owner_keeps_it_off; then
      note_ok "EC2 instance stopped (expected — the owner stopped it; it stays off until the owner starts it)"
    elif [ "$BUDGET_UNREADABLE" -eq 1 ]; then
      note_issue "EC2 instance stopped and budget-stop latch unreadable (non-ParameterNotFound) — failing closed; not auto-starting"
    elif [ -n "$BUDGET_LATCH" ] && [ "$BUDGET_LATCH" = "$(date -u +%Y-%m)" ]; then
      note_ok "EC2 instance stopped (expected — budget-stop latch holds for ${BUDGET_LATCH}; delete /tickvault-guard/${ENVIRONMENT}/budget-stop-month to allow a restart)"
    elif grep -A1 -xF '[[trading.nse_holidays]]' "$CAL" 2>/dev/null | grep -qxF "date = \"$TODAY_IST\""; then
      note_ok "EC2 instance stopped (expected — ${TODAY_IST} is an NSE holiday in ${CAL}; never started on a holiday)"
    elif ! grep -qxF '[[trading.nse_holidays]]' "$CAL" 2>/dev/null && [ "$((10#$NOW_HM))" -ge 900 ]; then
      note_issue "EC2 instance stopped and the trading calendar ${CAL} is unreadable — not starting it after 09:00 IST (today could be a holiday)"
    else
      LAUNCHED=$(aws ec2 describe-instances --region "$REGION" --instance-ids "$INSTANCE_ID" --query 'Reservations[0].Instances[0].LaunchTime' --output text 2>/dev/null || echo "")
      if [ -n "$LAUNCHED" ] && [ "$(date -u -d "$LAUNCHED - 3 hours" +%F 2>/dev/null)" = "$TODAY_IST" ]; then note_issue "EC2 instance started today at $(TZ='Asia/Kolkata' date -d "$LAUNCHED" +%H:%M) IST and was stopped before 16:30 IST (a person or a guard; the 08:30 auto-start is not at fault). Autopilot is starting it again now"; else diagnose_eventbridge_start; fi
      if aws ec2 start-instances --region "$REGION" --instance-ids "$INSTANCE_ID" >/dev/null 2>&1; then
        note_heal "started EC2 instance (was stopped during the 08:30-16:30 IST up-window)"
      else
        note_issue "EC2 instance stopped during up-window and start-instances failed"
      fi
    fi
  else
    note_ok "EC2 instance stopped (expected — outside the 08:30-16:30 IST up-window)"
  fi
  STATE="stopped"
elif [ "$STATE" = "None" ] || [ -z "$STATE" ]; then
  # Resolve the live instance by Name tag if EC2_INSTANCE_ID is stale.
  LIVE_ID=$(aws ec2 describe-instances --region "$REGION" \
    --filters "Name=tag:Name,Values=tv-${ENVIRONMENT}-app" \
              "Name=instance-state-name,Values=running,stopped,stopping,pending" \
    --query 'Reservations[0].Instances[0].InstanceId' --output text 2>/dev/null || echo "")
  if [ -n "$LIVE_ID" ] && [ "$LIVE_ID" != "None" ]; then
    # ACTUALLY ADOPT THE LIVE ID (2026-08-11).
    #
    # Until today this branch resolved `LIVE_ID`, reported it, and then threw
    # it away — `INSTANCE_ID` kept the dead value and `STATE` stayed "None", so
    # the `if [ "$STATE" = "running" ]` gate below skipped EVERY remaining
    # check: EIP, SSM ping, app health, QuestDB, disk, feed. Autopilot became
    # blind on precisely the day it was most needed, while its Telegram text
    # told the operator it "healed itself by using the live id, so this run is
    # valid". That sentence was false — nothing downstream used the id. A
    # monitor that reports one problem while silently skipping eight checks is
    # worse than one that fails loudly (audit Rule 11, no false-OK).
    #
    # Adopting the id makes the claim true: the rest of this script now runs
    # against the real box. The secret is still stale and that is still
    # reported — but as a DEPLOY-lane problem, which is what it is.
    INSTANCE_ID="$LIVE_ID"
    STATE=$(aws ec2 describe-instances --region "$REGION" --instance-ids "$INSTANCE_ID" \
      --query 'Reservations[0].Instances[0].State.Name' --output text 2>/dev/null || echo None)
    note_ok "adopted the live instance id ${LIVE_ID} by tag — this is now the NORMAL resolution path, not a heal; every check below \
ran against the real box, not the dead id in the secret"
    note_ok "EC2_INSTANCE_ID secret names an instance that no longer exists. \
The live tv-${ENVIRONMENT}-app instance is ${LIVE_ID}, adopted for this run. Rotating the secret \
to ${LIVE_ID} (Settings > Secrets and variables > Actions) is OPTIONAL: as of 2026-08-20 deploy-aws, \
resize, aws-control and autopilot all tag-resolve the live box, so a stale secret misdirects nothing."
    # Fall through to the running-box checks below with the healed id. If the
    # live box is stopped, `STATE` now says so honestly instead of "None".
  else
    note_issue "EC2 instance state=$STATE — the id in EC2_INSTANCE_ID does not exist, and no \
tv-${ENVIRONMENT}-app instance was found to suggest as its replacement. Check the region and \
whether the box was terminated without being recreated."
  fi
elif [ "$STATE" = "pending" ]; then
  note_ok "EC2 instance starting (state=pending — boot in progress; re-checking on next run)"
elif [ "$STATE" = "stopping" ]; then
  if ! is_box_up_window || owner_keeps_it_off || grep -A1 -xF '[[trading.nse_holidays]]' config/base.toml 2>/dev/null | grep -qxF "date = \"$(date -u -d '-3 hours' +%F)\""; then
    note_ok "EC2 instance stopping (expected — schedule boundary or NSE holiday)"
  else
    note_issue "EC2 instance state=stopping during the 08:30-16:30 IST up-window"
  fi
else
  note_issue "EC2 instance state=$STATE (not running/stopped)"
fi

# ---------------------------------------------------------------------------
# The remaining checks only make sense on a RUNNING box.
# ---------------------------------------------------------------------------
if [ "$STATE" = "running" ]; then

  # 2. Elastic IP associated?
  EIP=$(aws ec2 describe-instances --region "$REGION" --instance-ids "$INSTANCE_ID" \
    --query 'Reservations[0].Instances[0].PublicIpAddress' --output text 2>/dev/null || echo None)
  if [ -n "$EIP" ] && [ "$EIP" != "None" ]; then
    note_ok "public IP present ($EIP)"
  else
    # Try to find an allocated-but-unassociated tv EIP and associate it.
    ALLOC=$(aws ec2 describe-addresses --region "$REGION" \
      --filters "Name=tag:Name,Values=tv-${ENVIRONMENT}-eip,tv-prod-eip" \
      --query 'Addresses[?AssociationId==null]|[0].AllocationId' --output text 2>/dev/null || echo None)
    if [ -n "$ALLOC" ] && [ "$ALLOC" != "None" ]; then
      if aws ec2 associate-address --region "$REGION" \
        --instance-id "$INSTANCE_ID" --allocation-id "$ALLOC" >/dev/null 2>&1; then
        note_heal "re-associated Elastic IP ($ALLOC)"
      else
        note_issue "no public IP and EIP re-association failed"
      fi
    else
      note_issue "no public IP and no free tv EIP to associate (run terraform-apply)"
    fi
  fi

  # 3. SSM managed node online?
  PING=$(aws ssm describe-instance-information --region "$REGION" \
    --filters "Key=InstanceIds,Values=$INSTANCE_ID" \
    --query 'InstanceInformationList[0].PingStatus' --output text 2>/dev/null || echo None)
  if [ "$PING" = "Online" ]; then
    note_ok "SSM managed node Online"
  else
    note_issue "SSM managed node not Online (ping=$PING) — check instance role + internet path"
  fi

  # Below here we need SSM to reach the box. Skip if not Online.
  if [ "$PING" = "Online" ]; then

    # 4. App systemd unit active?
    APP=$(ssm_run "systemctl is-active tickvault 2>/dev/null || true" | tr -d '[:space:]') && APP=${APP:-inactive} || true
    if [ "$APP" = "active" ]; then
      note_ok "app (tickvault) active"
    elif [ "$APP" = "activating" ]; then
      note_ok "app (tickvault) starting (state=activating — boot/restart in progress; not interfering)"
    elif { [ "$APP" = "deactivating" ] && ! is_box_up_window; } || { [ "$APP" = "inactive" ] && is_stop_tail; }; then
      note_ok "app (tickvault) stopped/stopping (state=$APP outside up-window — scheduled shutdown in progress)"
    else
      # Respect the operator kill-switch. `stop-app` (AWS Control) runs
      # `systemctl disable tickvault`, so a DISABLED unit means the app was
      # stopped ON PURPOSE — e.g. to let a Dhan feed rate-limit (HTTP 429 /
      # DATA-805) cool down. Auto-restarting it would re-open the feed
      # connection and keep the 429 alive forever (every restart = a fresh
      # connect attempt). So: NEVER auto-restart a disabled unit — surface it
      # as an intentional stop. Only an ENABLED-but-inactive unit (a genuine
      # crash) gets the auto-restart.
      ENABLED=$(ssm_run "systemctl is-enabled tickvault 2>/dev/null || true" | tr -d '[:space:]') && ENABLED=${ENABLED:-disabled} || true
      if [ "$ENABLED" = "disabled" ]; then
        note_ok "app (tickvault) intentionally stopped (kill-switch — unit disabled); not auto-restarting (re-enable via AWS Control deploy/start when ready)"
      elif [ "$ENABLED" = "enabled" ] && [ -n "$APP" ]; then
        # BP-09: a bare `systemctl restart` is a NO-OP on a StartLimit-`failed`
        # unit. tickvault.service sets StartLimitBurst=8 / StartLimitIntervalSec=600,
        # so after > 8 restarts in 10 min systemd flips the unit to `failed` and
        # `restart`/`start` returns "Start request repeated too quickly" and does
        # nothing until `reset-failed` clears the start-limit counter. A
        # Dhan-RST-driven crash-loop (see the 2026-06-30 feed-reset incident) trips
        # exactly this. So: ALWAYS `reset-failed` first (a harmless no-op on a
        # non-failed unit — it just clears any latched failed/limit state), THEN
        # `start`. This recovers BOTH a plain enabled-but-inactive unit AND a stuck
        # `failed` crash-loop with one path, without a human running reset-failed.
        #
        # HONEST WORDING (audit fix #2, 2026-07-03): autopilot only OBSERVES
        # "unit inactive/failed" — it CANNOT tell a crash-loop from an external
        # stop or an operator action (the 2026-07-02 mid-market wipe was
        # misread as a crash by the deploy monitor). The heal message states
        # the observation + what was done, never an assumed cause.
        echo "  app inactive ($APP), unit enabled — reset-failed + start via SSM"
        ssm_run "systemctl reset-failed tickvault 2>/dev/null; systemctl start tickvault --no-block 2>/dev/null; sleep 5" >/dev/null
        APP2=$(ssm_run "systemctl is-active tickvault 2>/dev/null || true" | tr -d '[:space:]') && APP2=${APP2:-inactive} || true
        if [ "$APP2" = "active" ] || [ "$APP2" = "activating" ]; then
          note_heal "restarted app (tickvault) — unit was $APP (now $APP2; cause unknown to autopilot); cleared any reset-failed state and started it"
        else
          note_issue "app (tickvault) not active after restart ($APP2) — check journalctl"
        fi
      else
        echo "  WARNING: SSM returned indeterminate app state (active='${APP:-empty}', enabled='${ENABLED:-empty}') — failing closed, refusing auto-restart"
        note_issue "app (tickvault) state indeterminate via SSM (active='${APP:-empty}', enabled='${ENABLED:-empty}') — refused auto-restart (fail-closed)"
      fi
    fi

    # 5. QuestDB container up?
    QDB=$(ssm_run "docker ps --filter name=tv-questdb --filter status=running -q 2>/dev/null | head -c1" | tr -d '[:space:]')
    if [ -n "$QDB" ]; then
      note_ok "QuestDB container running"
    else
      echo "  QuestDB not running — invoking tickvault-host ensure-questdb via SSM"
      ssm_run "/opt/tickvault/bin/tickvault-host ensure-questdb 2>/dev/null; sleep 5" >/dev/null
      QDB2=$(ssm_run "docker ps --filter name=tv-questdb --filter status=running -q 2>/dev/null | head -c1" | tr -d '[:space:]')
      if [ -n "$QDB2" ]; then
        note_heal "started QuestDB container via tickvault-host ensure-questdb"
      else
        note_issue "QuestDB container not running after tickvault-host ensure-questdb"
      fi
    fi
  fi

  # 6. Required SSM secrets present? Metadata-only DescribeParameters (never reads values).
  NEED=("dhan/client-id" "dhan/totp-secret" "questdb/pg-password" "telegram/bot-token" "api/bearer-token")
  MISSING=(); DENIED=()
  for k in "${NEED[@]}"; do
    NAME="/tickvault/${ENVIRONMENT}/${k}"
    if FOUND=$(aws ssm describe-parameters --region "$REGION" --parameter-filters "Key=Name,Option=Equals,Values=${NAME}" --query 'Parameters[0].Name' --output text 2>/dev/null); then
      [ "$FOUND" = "$NAME" ] || MISSING+=("$k")
    else
      DENIED+=("$k")
    fi
  done
  if [ "${#MISSING[@]}" -eq 0 ] && [ "${#DENIED[@]}" -eq 0 ]; then
    note_ok "all required SSM secrets present (/tickvault/${ENVIRONMENT}/*)"
  else
    [ "${#MISSING[@]}" -eq 0 ] || note_issue "missing SSM secrets: ${MISSING[*]} (populate /tickvault/${ENVIRONMENT}/* manually via aws ssm put-parameter)"
    [ "${#DENIED[@]}" -eq 0 ] || note_issue "unreadable SSM secrets (IAM/AccessDenied or error): ${DENIED[*]}"
  fi
fi

# ---------------------------------------------------------------------------
# Summary + Telegram (via SNS) — always.
# ---------------------------------------------------------------------------
echo ""
echo "===== SUMMARY ====="
printf 'OK     : %s\n' "${#OK[@]}"
printf 'HEALED : %s\n' "${#HEALED[@]}"
printf 'ISSUES : %s\n' "${#ISSUES[@]}"

{
  echo "## AWS autopilot — $(TZ='Asia/Kolkata' date '+%d %b %Y %I:%M %p IST')"
  echo ""
  echo "- ✅ healthy: ${#OK[@]}"
  echo "- 🔧 auto-fixed: ${#HEALED[@]}"
  echo "- 🆘 needs attention: ${#ISSUES[@]}"
  [ "${#HEALED[@]}" -gt 0 ] && { echo ""; echo "**Auto-fixed:**"; printf '  - %s\n' "${HEALED[@]}"; }
  [ "${#ISSUES[@]}" -gt 0 ] && { echo ""; echo "**Needs attention:**"; printf '  - %s\n' "${ISSUES[@]}"; }
} >> "${GITHUB_STEP_SUMMARY:-/dev/stdout}"

# Telegram via SNS — only fire if something was healed or is broken (avoid spam
# on all-green runs). Account id derived at runtime (no AWS_ACCOUNT_ID secret).
if [ "${#HEALED[@]}" -gt 0 ] || [ "${#ISSUES[@]}" -gt 0 ]; then
  ACCT=$(aws sts get-caller-identity --query Account --output text 2>/dev/null || echo "")
  if [ -n "$ACCT" ]; then
    EMOJI="🔧"; [ "${#ISSUES[@]}" -gt 0 ] && EMOJI="🆘"
    MSG="$EMOJI AWS autopilot: ${#HEALED[@]} auto-fixed, ${#ISSUES[@]} need attention."
    [ "${#HEALED[@]}" -gt 0 ] && MSG="$MSG Fixed: ${HEALED[*]}."
    [ "${#ISSUES[@]}" -gt 0 ] && MSG="$MSG ACTION: ${ISSUES[*]}."
    aws sns publish --region "$REGION" \
      --topic-arn "arn:aws:sns:${REGION}:${ACCT}:tv-prod-alerts" \
      --subject "AWS autopilot" --message "$MSG" >/dev/null 2>&1 || true
  fi
fi

# Unhealed issues ALWAYS exit non-zero — scheduled runs included.
#
# This used to be gated on $STRICT (manual dispatch only), so the scheduled
# lane always exited 0 and every run showed a green checkmark in the Actions
# tab regardless of what it found. 30 of 30 recent runs reported success —
# including 2026-08-05, when the box never booted at all, and 2026-08-07,
# when it failed to start on InsufficientInstanceCapacity. The operator was
# reading green ticks over a dead box for a week.
#
# A green run must mean "the box is healthy", not "the script finished".
# This is audit Rule 11: no false-OK signals. The SNS page above still fires
# either way; this makes the RUN STATUS agree with it.
if [ "${#ISSUES[@]}" -gt 0 ]; then
  echo "aws-autopilot: ${#ISSUES[@]} unhealed issue(s) — failing the run so it is visible: ${ISSUES[*]}" >&2
  exit 1
fi
exit 0
