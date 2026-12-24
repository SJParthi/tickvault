# =============================================================================
# Market-hours liveness alarm — page if the app is WEDGED or CRASH-LOOPING
# during trading hours (interaction-audit HIGH — the post-09:10 no-page gap).
# =============================================================================
# Authority: operator-charter-forever.md §C "100% monitoring" + §F
# "Severity::Critical → Telegram"; daily-universe-scope-expansion-2026-05-27.md
# §10 (08:30 IST start / 09:15 market open).
#
# THE GAP THIS CLOSES (from the interaction audit):
#   After 09:10 IST the app has NO liveness safety net:
#     (a) systemd: PR #1275 set TimeoutStartSec=infinity + Restart=always. Until
#         the StartLimit added alongside this PR, a wedged/crash-looping app got
#         NO hard failure. StartLimit now makes a *crash-loop* observable (unit →
#         `failed`, metrics go MISSING) — but a wedged/HUNG app (alive PID, no
#         work) still publishes nothing new and needs an alarm to page.
#     (b) The ONLY "breaching on missing" app alarm is boot-heartbeat, and its
#         actions are gated to 08:50–09:20 IST (boot-heartbeat-alarm.tf;
#         2026-07-09 — the close moved 09:10→09:20 so the boot window hands
#         over to THIS window with no [09:10, 09:20) seam over the open). EVERY
#         other alarm in app-alarms.tf is treat_missing_data="notBreaching" (so
#         they never stale-fire while the box is intentionally stopped) — which
#         means a post-09:10 wedge/crash-loop NEVER pages: the metric just goes
#         missing and every notBreaching alarm stays silently OK.
#   Net: between 09:10 IST and the 16:30 IST stop, an app that hangs / OOMs /
#   crash-loops sits SILENTLY. This alarm is the market-hours liveness page.
#
# HONEST SIGNAL CHOICE — tv_groww_exchange_lag_p99_seconds (2026-07-13):
#   SIGNAL MOVED 2026-07-13 (Phase A of the Dhan-live-feed removal). The
#   previous signal, tv_realtime_guarantee_score, is published ONLY by the
#   lane-owned SLO publisher (spawn_supervised_slo_publisher's sole call site
#   sits INSIDE start_dhan_lane) — and the Dhan live WS lane (the score's only
#   publisher) is retired per the 2026-07-13 operator directive ("now remove
#   this entire Dhan live websocket feed instruments subscription even entire
#   live websocket feed itself"; Dhan is REST-only, Groww is THE live feed).
#   On every Dhan-off market day the score is therefore MISSING all session →
#   this breaching-on-missing alarm would deterministically false-page ~09:25
#   IST daily (exactly the failure shape the pre-2026-07-13 caveat below
#   predicted for the feature-flag disable knob — same mechanism, different
#   disable knob).
#
#   New signal: tv_groww_exchange_lag_p99_seconds — published PROCESS-GLOBAL
#   (spawn_supervised_groww_lag_publisher runs from the boot prefix on every
#   boot, main.rs; NOT lane-owned) every 10s in-session once >= 50 trailing
#   samples exist; already in the CW-agent EMF allowlist + alarmed by
#   groww_exchange_lag_p99_high (silent-feed-alarms.tf S4, 2026-07-11), whose
#   `dimensions = local.app_dimensions` shape this alarm copies.
#   metrics-exporter-prometheus re-renders a gauge's last value on every
#   scrape, so once set the gauge keeps publishing while the process lives; a
#   WEDGED/DEAD/crash-looped app stops the scrape → the gauge goes MISSING.
#   Missing Groww lag inside the gated 09:20–15:35 IST window therefore means
#   process-dead OR Groww-feed-dead(-or-too-thin-to-ever-reach-50-samples) —
#   BOTH page-worthy now that Groww is the sole live feed.
#
#   Honest caveats: (a) the first publish of a session lands ~09:15+ (the
#   gauge is in-session-only until first set) — the 09:20 window open + OK
#   reset + 5-period evaluation give it headroom on a healthy day, same
#   timing budget the score signal had; (b) unlike the score, this gauge has
#   NO fallback log-metric-filter (metrics-log-metric-filters.tf covers
#   tv_boot_completed only since PR-C2 retired the score's filter) — a
#   degraded metrics-shipping leg (the 2026-07-06 collect_list class)
#   false-pages here, with app-log-ingestion-silent as the co-firing
#   diagnostic; (c) PR-C2 (2026-07-14) RETIRED the score surface entirely:
#   tv_realtime_guarantee_score left the CW allowlist and the
#   realtime-guarantee-critical/-degraded alarms were REMOVED (the SLO
#   publisher died with the Dhan lane — wave-3-d-error-codes.md banner);
#   (d) this alarm does NOT cover the Dhan REST-only stack: a stack wedged in
#   its lock/auth retry loops — or PARKED after the bounded AlreadyHeld
#   patience window (a live dual-instance peer) — is log-visible only
#   (coalesced error! lines); tv_dhan_rest_stack_up is not CW-shipped (not in
#   the EMF allowlist) and RESILIENCE-01 has no error_code_alerts entry, so
#   the entire retained Dhan REST surface (incl. the canary, which lives
#   inside the stack) can be absent all session without a page. Flagged
#   follow-up for Phase C.
#
#   So: treat_missing_data = "breaching" → MISSING data PAGES during the gated
#   window. Same inverse-of-other-alarms rationale as boot-heartbeat.
#
# PRE-2026-07-13 HISTORICAL RATIONALE (tv_realtime_guarantee_score era,
# retained for audit): the score was the SLO loop's own 10s heartbeat,
# published unconditionally while the loop ran, gated on
# config.features.realtime_guarantee_score — "If the flag is ever disabled,
# this alarm would false-page in the market-hours window — a follow-up could
# point it at an unconditional tick-freshness / ticks-processed metric once
# one is added to the CW filter." The 2026-07-13 signal move is that
# follow-up, forced by the lane retirement rather than the feature flag.
#
# AVOIDING THE OVERNIGHT/WEEKEND FALSE-PAGE:
#   The box is STOPPED outside 08:30–16:30 IST, so the metric is ALSO absent then
#   — a "breaching on missing" alarm left always-on would fire every night. So,
#   mirroring boot-heartbeat-alarm.tf, this alarm's ACTIONS are gated to MARKET
#   HOURS only: actions_enabled=false by default; a tiny window Lambda turns them
#   ON at ~09:20 IST (5 min after the 09:15 open, giving the SLO loop time to
#   publish its first score) and OFF at ~15:35 IST (5 min after the 15:30 close).
#   Outside that weekday window the alarm publishes nothing, so the nightly /
#   weekend stop can never page. Reuses the boot-heartbeat inline-Lambda pattern,
#   shifted to the market-hours window.
#
#   WEEKDAY NSE HOLIDAYS (2026-07-07 review fix): the open cron is holiday-blind
#   (plain MON-FRI), but the holiday gate SELF-STOPS the box on a definitive
#   NSE-holiday verdict at boot (~08:32 IST) — so a blind 09:20 enable + OK
#   reset would drive every breaching-on-missing member (this alarm +
#   app-log-ingestion-silent) OK→ALARM against an intentionally-stopped box:
#   a false page every weekday holiday. The gate Lambda's open mode therefore
#   verifies the tv-app instance is up (ec2:DescribeInstances) before enabling,
#   and FAILS OPEN on any EC2 API error so a real trading day never loses the
#   page. Ratchet: crates/app/tests/cloudwatch_agent_glob_guard.rs
#   (test_gate_lambda_open_is_holiday_safe).
#
#   ROUND-3 HARDENING (2026-07-07): the single 09:20 instance-state sample
#   alone was RACY — the box did NOT stay stopped on holidays. Two
#   holiday-blind self-healers kept restarting it all day (start-watchdog
#   mode=check @ 08:45 IST self-start; aws-autopilot start-instances every
#   15 min inside its 08:30-16:30 IST up-window, incl. the 03:45 UTC ≈ 09:15
#   IST slot + GH cron jitter), and the holiday gate re-stopped it ~2-3 min
#   after each boot — 1-3 min up-bursts that can bracket the 09:20 sample and
#   restore the false page. Fix: the holiday gate now stamps today's IST date
#   into the /tickvault/<env>/holiday-stop-date SSM param BEFORE the stop;
#   (a) BOTH restarters consult it and skip the self-start (the war ends at
#   the source — the box now genuinely stays stopped), and (b) this gate
#   Lambda's open mode checks the marker FIRST — marker == today is
#   authoritative for "intentionally stopped today" and cannot be raced by a
#   transiently-up box, making the instance-state sample a second line for
#   the marker-less manual-stop case. FAIL-OPEN on any SSM error (missing/
#   stale marker = trading day). Honest residual: if the marker put itself
#   fails AND a restarter races the 09:20 sample, the false page can still
#   occur — bounded to that double-failure, vs. every raced holiday before.
#   Ratchet: test_gate_lambda_open_checks_holiday_marker_first +
#   test_holiday_stop_marker_chain_is_wired (cloudwatch_agent_glob_guard.rs).
#
# Cost: 1 alarm (score metric already scraped, so 0 NEW custom metrics) + 1 tiny
# Lambda at 2 invokes/weekday plus one re-arm check every 10 min in session
# (~840/mo) — well within the Lambda free tier (₹0).
# Alarm count 23 → 24 (app-alarms.tf output note); overage above the 10 free-tier
# alarms is unchanged in kind (~$0.10/mo for this one) — inside the budget cap.
# =============================================================================

# ---------------------------------------------------------------------------
# The market-hours liveness alarm — pages when the app's liveness signal is
# MISSING (app wedged / crash-looped / dead). Actions gated to market hours.
#
# SIGNAL MOVED THREE TIMES, and each move is recorded because each was forced
# by a producer dying rather than by a preference:
#   2026-07-13  off the retired SLO score
#   2026-07-15  off tv_groww_exchange_lag_p99_seconds (Groww live feed retired)
#   2026-09-16  off tv_rest_1m_fire_heartbeat  ← current
#
# HONEST SIGNAL CHOICE — tv_dhan_feed_last_tick_age_secs (2026-09-16):
#   The heartbeat's three producers (spot_1m_rest_boot.rs x2 and
#   dhan_cadence_executor.rs) were deleted under the operator's sockets-only
#   directive — "Bro just remove per minute price falls and 3.41 pm accuracy
#   check alone dude okay" (no-rest-except-live-feed-2026-06-27.md §12.10).
#
#   ⚠ RE-POINTING WAS NOT OPTIONAL. This alarm is treat_missing_data =
#   "breaching", so deleting the producers without acting would have paged
#   EVERY gated market window, forever, for a metric nothing writes. A
#   permanently-RED alarm is worse than a permanently-green one: green gets
#   ignored, red gets MUTED — and muting this one silently disables the
#   app-liveness signal, which is real.
#
#   ⚠ RETIRING IT WAS CONSIDERED AND REFUSED ON MEASUREMENT, not preference.
#   The obvious argument is that tv-<env>-dhan-no-ticks-flowing already covers
#   a dead app. Measured across the gated set:
#     market-hours-liveness-missing  60s  x 5  = ~5 min to page
#     dhan-no-ticks-flowing         300s  x 2  = ~10 min
#     dhan-live-lane-down           300s  x 2  = ~10 min
#     app-log-ingestion-silent      300s  x 3  = ~15 min
#   This is the ONLY 60-second-period alarm in the entire gated set. Retiring
#   it would have DOUBLED detection latency on the one failure class it exists
#   for. period and evaluation_periods are therefore UNCHANGED by this move.
#
#   New signal: tv_dhan_feed_last_tick_age_secs, a gauge published on the live
#   lane's 30-second silence timer, unconditionally and BEFORE the market-hours
#   gate — so the series is dense from the drain's first second whether or not
#   a frame ever arrives, which is precisely what a breaching-on-missing alarm
#   needs. It was already EMF-selected (2026-08-21), so this move costs no new
#   metric name and no user-data byte.
#
#   HONEST COVERAGE BOUND, carried forward unchanged in substance: this alarm
#   covers process/exporter DEATH. It does not cover a live process whose data
#   has gone stale — the exporter re-renders the last gauge value on every
#   scrape, so a lane that stops receiving keeps publishing a (climbing) age.
#   That class is owned by tv-<env>-dhan-no-ticks-flowing, which reads the same
#   gauge with a Maximum >= 300 threshold. The two are complementary by design:
#   this one is the ~5-minute MISSING-data detector, that one the ~10-minute
#   STALE-data detector.
#
#   Evaluation shape, treat_missing_data = "breaching", dimensions and the
#   09:20–15:35 IST window gate are UNCHANGED (metric_name-only swap).
# ---------------------------------------------------------------------------
resource "aws_cloudwatch_metric_alarm" "market_hours_liveness_missing" {
  alarm_name        = "tv-${var.environment}-market-hours-liveness-missing"
  alarm_description = "App liveness signal ABSENT during MARKET HOURS — tv_dhan_feed_last_tick_age_secs (published every 30s by the live lane's silence timer, unconditionally and before the market-hours gate) has not been published for ~5 min. MISSING here means the PROCESS is gone: wedged, crash-looping, OOM-killed or dead. It does NOT mean the feed went quiet — a live process with a stale feed keeps publishing a climbing age, and that class is owned by tv-${var.environment}-dhan-no-ticks-flowing (same gauge, Maximum >= 300). Signal moved 2026-09-16: the previous metric (tv_rest_1m_fire_heartbeat) lost all three producers when the per-minute REST legs were removed under the operator's sockets-only directive; this alarm is the only ~5-minute detector in the gated set, so it was re-pointed rather than retired. Check: SSM → the box → 'systemctl status tickvault' + 'systemctl is-failed tickvault' + 'docker ps' + tail /opt/tickvault/logs/errors.jsonl. See operator-charter-forever.md §C."

  # LessThanThreshold / threshold=0 / statistic=Maximum: the metric is an AGE
  # in seconds and is therefore >= 0, so a present value never satisfies <0
  # (present = OK); a MISSING metric is forced BREACHING below. Same math as
  # boot-heartbeat-alarm.tf, and it holds for the re-pointed gauge for the same
  # reason it held for the lag p99 and the heartbeat marker before it: all
  # three are non-negative, so only ABSENCE can trip this comparison.
  comparison_operator = "LessThanThreshold"
  evaluation_periods  = 5 # five missing 60s periods = ~5 min absent before paging
  # 2026-09-16 (sockets-only removal): was tv_rest_1m_fire_heartbeat, whose
  # THREE producers — the cadence executor and two sites in the spot-1m boot
  # module — were all deleted with the per-minute market-data REST legs under
  # the operator's directive recorded in
  # `no-rest-except-live-feed-2026-06-27.md` §12.10.
  #
  # ⚠ THIS RE-POINT IS NOT OPTIONAL, and it is the sharp edge of that removal.
  # This alarm is `treat_missing_data = "breaching"` (see below), so deleting
  # the producers WITHOUT moving the metric would have paged every gated
  # market window, every trading day, forever. A permanently-RED alarm is
  # WORSE than a permanently-green one: green gets ignored, red gets MUTED —
  # and muting this one silently disables the app-liveness signal it exists
  # to carry.
  #
  # RETIRING it was considered and REFUSED on measurement, not preference.
  # `dhan-no-ticks-flowing` reads the same gauge but at 2 x 300s = ~10 min;
  # this alarm is the ONLY 60-second-period alarm in the entire gated set, so
  # retiring it would have DOUBLED detection latency on the one failure class
  # it covers. `period` and `evaluation_periods` are therefore UNCHANGED: the
  # ~5-minute detection is the whole point of keeping it.
  #
  # The replacement is a like-for-like liveness signal: published on the
  # drain's 30-second silence timer, unconditionally and before the
  # market-hours gate, so it is DENSE from the drain's first second and
  # ABSENT exactly when the app is not running. Already EMF-selected, so this
  # is a metric_name swap and costs nothing.
  #
  # The two alarms are complementary rather than duplicative: this one is the
  # ~5-minute MISSING-data detector (the process or its exporter stopped
  # publishing at all); `dhan-no-ticks-flowing` stays the ~10-minute
  # STALE-data detector (the gauge is present and climbing).
  #
  # 2026-07-15 history (Groww live retirement): was
  # tv_groww_exchange_lag_p99_seconds — its only sample producer (the Groww
  # bridge) was deleted; see the 2026-07-15 HONEST SIGNAL CHOICE block above.
  # 2026-07-13 history: was tv_realtime_guarantee_score (lane-owned
  # publisher, retired with the lane).
  metric_name = "tv_dhan_feed_last_tick_age_secs"
  namespace   = local.app_namespace
  period      = 60
  statistic   = "Maximum"
  threshold   = 0
  # INTENTIONAL inverse of every other app alarm: during market hours a MISSING
  # liveness signal is the condition we MUST page on, so missing data BREACHES.
  treat_missing_data = "breaching"
  dimensions         = local.app_dimensions

  # Actions OFF by default; the window Lambda flips them ON 09:20–15:40 IST Mon-Fri
  # so the intentional nightly/weekend stop (metric absent) can never false-page.
  actions_enabled = false
  alarm_actions   = local.app_alarm_actions
  ok_actions      = local.app_alarm_ok
}

# ---------------------------------------------------------------------------
# Market-hours window gate Lambda — enables the gated alarms' actions during
# trading hours and disables them otherwise. Pattern mirrors
# boot-heartbeat-alarm.tf.
#
# 2026-07-03 (5 AM false-SOS fix): generalized from a single ALARM_NAME to a
# comma-separated ALARM_NAMES list so the SAME window Lambda also gates the
# two value-based off-hours false-pagers in app-alarms.tf:
#   - tv-<env>-realtime-guarantee-critical (score legitimately 0 off-hours —
#     VERIFIED SOS page at 05:40 IST 2026-07-03 on a healthy pre-market box;
#     alarm RETIRED in PR-C2 2026-07-14 with the SLO publisher — historical)
#   - tv-<env>-aggregator-no-seals (zero seals off-hours is by design;
#     alarm RETIRED 2026-07-15 with the Groww live-feed retirement — the
#     seals metric lost its last live producer; historical)
# ---------------------------------------------------------------------------
# 2026-07-18 (rust-only phase 2b-1): the inline legacy heredoc was PORTED to
# Rust — crates/aws-lambdas/src/market_hours_gate.rs (lib logic + unit
# tests) + src/bin/market_hours_liveness_gate.rs (thin bootstrap bin).
# Behavior parity, unchanged env contract (ALARM_NAMES comma-list,
# EC2_INSTANCE_ID, HOLIDAY_STOP_PARAM):
#   mode="open"  (09:20 IST) → enable the gated alarms' actions, but ONLY if
#     (a) the holiday-stop marker != today (checked FIRST — round-3
#         race-proof; FAIL-OPEN on any SSM error: not a holiday) and
#     (b) the tv-app box is up ('running'/'pending'; FAIL-OPEN on any
#         DescribeInstances error — a real trading day must never lose the
#         liveness page), then reset each alarm to OK with the exact
#         'market-hours window opened (09:20 IST)' reason.
#   mode="close" (15:40 IST since 2026-10-26) → disable them again so the intentional
#     off-hours state never pages.
# The weekday-NSE-holiday safety chain (2026-07-07 rounds 1+3) lives on in
# the Rust port and is ratcheted by
# crates/app/tests/cloudwatch_agent_glob_guard.rs
# (test_gate_lambda_open_is_holiday_safe +
#  test_gate_lambda_open_checks_holiday_marker_first — repointed at the
# Rust source in the same PR as this heredoc removal).
# The zip is built in CI by the build-lambdas job (terraform-apply.yml) and
# downloaded into ${path.module}/.lambda-zips/ before plan/apply;
# source_code_hash is a digest of the Rust SOURCE (Rust builds are not
# bit-reproducible, so hashing the zip would churn every build).

resource "aws_iam_role" "tv_market_hours_liveness_gate" {
  name = "tv-${var.environment}-market-hours-liveness-gate-role"
  assume_role_policy = jsonencode({
    Version = "2012-10-17"
    Statement = [{
      Effect    = "Allow"
      Principal = { Service = "lambda.amazonaws.com" }
      Action    = "sts:AssumeRole"
    }]
  })
}

resource "aws_iam_role_policy" "tv_market_hours_liveness_gate" {
  name = "tv-${var.environment}-market-hours-liveness-gate-policy"
  role = aws_iam_role.tv_market_hours_liveness_gate.id
  policy = jsonencode({
    Version = "2012-10-17"
    Statement = [
      {
        # EnableAlarmActions / DisableAlarmActions / SetAlarmState have no
        # resource-level ARN scoping in IAM, so "*" is required; the Lambda
        # only ever names the single ALARM_NAME it is given.
        Effect   = "Allow"
        Action   = ["cloudwatch:EnableAlarmActions", "cloudwatch:DisableAlarmActions", "cloudwatch:SetAlarmState"]
        Resource = "*"
      },
      {
        # 2026-12-24: the re-arm check reads which of its own alarms are still
        # disarmed, so it never resets one that is armed. Read-only.
        Effect   = "Allow"
        Action   = ["cloudwatch:DescribeAlarms"]
        Resource = "*"
      },
      {
        # Weekday-NSE-holiday safety (2026-07-07): the open path checks the
        # tv-app instance state before enabling the breaching-on-missing
        # alarms (the holiday gate self-stops the box on holidays, so a blind
        # MON-FRI enable would false-page). DescribeInstances has no
        # resource-level scoping in IAM (AWS limitation), so "*" is required;
        # the Lambda only ever reads EC2_INSTANCE_ID. Same pattern as
        # start-watchdog-lambda.tf.
        Effect   = "Allow"
        Action   = ["ec2:DescribeInstances"]
        Resource = "*"
      },
      {
        # Round-3 holiday-race hardening (2026-07-07): the open path reads
        # the /tickvault/<env>/holiday-stop-date marker the holiday gate
        # stamps before its self-stop — marker == today is race-proof
        # (the single instance-state sample can be bracketed by a
        # restart-war up-burst). Read-only, scoped to that one parameter.
        Effect = "Allow"
        Action = ["ssm:GetParameter"]
        Resource = [
          "arn:aws:ssm:${var.aws_region}:*:parameter/tickvault/${var.environment}/holiday-stop-date",
          "arn:aws:ssm:${var.aws_region}:*:parameter/tickvault-guard/${var.environment}/budget-stop-month",
        ]
      },
      {
        Effect   = "Allow"
        Action   = ["logs:CreateLogGroup", "logs:CreateLogStream", "logs:PutLogEvents"]
        Resource = "arn:aws:logs:${var.aws_region}:*:*"
      },
    ]
  })
}

resource "aws_lambda_function" "tv_market_hours_liveness_gate" {
  function_name    = "tv-${var.environment}-market-hours-liveness-gate"
  filename         = "${path.module}/.lambda-zips/market-hours-liveness-gate.zip"
  source_code_hash = chomp(file("${path.module}/.lambda-zips/source.digest"))
  role             = aws_iam_role.tv_market_hours_liveness_gate.arn
  handler          = "bootstrap"
  runtime          = "provided.al2023"
  architectures    = ["arm64"]
  timeout          = 30
  memory_size      = 128
  environment {
    variables = {
      # All market-hours-gated alarms (comma-separated). 2026-07-03: the two
      # app-alarms.tf value-based off-hours false-pagers joined the liveness
      # alarm under the same 09:20-15:35 IST Mon-Fri window. 2026-07-07: the
      # app-log-ingestion-silent alarm (log-retention.tf) joined — zero log
      # ingestion is by design while the box is intentionally stopped, so it
      # needs the same window gate to never false-page off-hours.
      # 2026-07-06 (silent-feed incident hardening): the retuned tick-gap
      # alarm (its gauge is only written in-session, so the last value goes
      # stale post-close) + the 3 new silent-feed alarms
      # (silent-feed-alarms.tf) joined the same window.
      # 2026-07-10 (pre-09:00 deferral false-page fix): the two ws-pool
      # alarms (ws-pool-all-dead + ws-failed-connections, app-alarms.tf)
      # joined — the pool watchdog writes their gauges 24/7 while the pool
      # deliberately opens zero Dhan sockets until 09:00 IST, so always-armed
      # actions paged "all connections down" every trading morning
      # ~08:34-09:00 and on overnight catch-up-deploy boots (observed
      # 2026-07-10 at 02:45, 03:42, 08:34 IST). The open path's
      # set_alarm_state(OK) below resets any stale pre-open ALARM at window
      # open (edge-triggered — no false-page carry-over into the armed
      # window).
      # PR-C2 (2026-07-13): realtime-guarantee-critical/-degraded +
      # ws-pool-all-dead + ws-failed-connections left this list — their
      # alarms were RETIRED with the Dhan live-WS lane (emitters deleted;
      # see app-alarms.tf / silent-feed-alarms.tf dated notes).
      # 2026-07-14 (operator Dhan noise lock, reconciled through the PR-C2
      # merge): order-update-reconnect-storm also retired (the order-update
      # WS spawn is deleted).
      # PR-C3 (2026-07-14): tick-gap-instruments-silent also retired — its
      # gauge producer (the per-SID tick-gap detector) was deleted with the
      # Dhan WS lane (operator Q4-ii 2026-07-13).
      # 2026-07-15 (Groww live-feed retirement): groww-exchange-lag-p99-high
      # retired — its gauge's only sample producer (the Groww bridge) was
      # deleted — AND aggregator-no-seals retired the same day (its seals
      # metric lost its last live producer; see app-alarms.tf section 9
      # note).
      # 2026-07-17 (stage-3 dead-WS sweep): boundary-catchup-storm-dhan
      # retired with the tick-aggregator deletion — see silent-feed-alarms.tf
      # S2 note.
      # 2026-07-17 (dashboard tidy): dhan-exchange-lag-p99-high retired —
      # its gauge's only publisher (run_dhan_lag_publisher, dormant since
      # the PR-C2 lane deletion) is deleted with the dead Dhan-lag chain.
      # Joined 2026-08-18. For HOW MANY alarms the gate arms, read ALARM_NAMES
      # above -- it is the authoritative list. A count written in prose here
      # goes stale the next time one is added, and six of them had (2026-09-08).
      ALARM_NAMES = join(",", [
        aws_cloudwatch_metric_alarm.market_hours_liveness_missing.alarm_name,
        # aggregator_no_seals retired 2026-07-15 (dead monitor — see
        # app-alarms.tf section 9 note).
        # order_update_reconnect_storm retired 2026-07-14 with the order-update
        # WS spawn (operator Dhan noise lock; the 4 Dhan-lane alarms left the
        # list 2026-07-13).
        aws_cloudwatch_metric_alarm.app_log_ingestion_silent.alarm_name,
        # 2026-08-29 -- hot_path_02 was ADDED HERE AND REVERTED BEFORE SHIPPING.
        # The finding is real; the obvious fix is wrong, and both are recorded
        # so the next session does not re-make the mistake.
        #
        # THE FINDING (real): one block in `tick_persistence.rs` increments
        # `tv_ticks_dropped_total` AND `tv_ticks_spilled_total` AND emits
        # `error!(code = HOT-PATH-02)`. The noise lock gated `ticks_spilling`
        # expressly so the 17:30 shutdown-flush rescue stops paging every
        # evening -- but `hot_path_02` fires on the IDENTICAL event and is NOT
        # gated. So the nightly false page survives the gate added to stop it,
        # and every in-session rescue pages TWICE.
        #
        # WHY GATING THE CODE IS THE WRONG FIX: HOT-PATH-02 has **33 emit
        # sites across four files** -- dhan_feed_stack (12), depth_persistence
        # (11), tick_persistence (9) and seal_writer_loop (1). The seal writer
        # is a different subsystem from the tick spill entirely. Adding this
        # alarm to the gate silences all 33 overnight to quiet one, which is
        # strictly worse than the double page it fixes.
        #
        # (An earlier draft of this very entry asserted "HOT-PATH-02 has one
        # emit site". It does not. The claim was checked with one grep and
        # reverted before it shipped -- recorded because a confident false
        # premise attached to an alarm-silencing change is the exact failure
        # this file keeps finding elsewhere.)
        #
        # THE RIGHT FIX, not taken here: scope the filter by `$.source` the way
        # the WS-GAP-03 alarms do, so only the spill-rescue emit is gated and
        # the other 32 sites keep paging. That needs a `source` field on that
        # one emit site plus its own filter -- a code change, its own unit of
        # work, and its own dated row in the noise lock.
        # 2026-08-18: dhan_live_lane_down JOINS the gate. It is not an
        # off-hours false-pager like the others here — it is the opposite
        # problem. Its treat_missing_data flipped notBreaching -> breaching in
        # live-lane-alarms.tf so that a CRASHED app (which publishes no
        # datapoint at all) actually pages, instead of its absence reading as
        # health. That flip is only safe while something disables the alarm's
        # actions overnight, and this list is that something. The two changes
        # are one change: separating them re-creates the nightly false page the
        # old comment correctly warned about.
        aws_cloudwatch_metric_alarm.dhan_live_lane_down.alarm_name,
        # 2026-08-21: dhan_no_ticks_flowing JOINS the gate, for the same reason
        # and under the same rule as dhan_live_lane_down directly above.
        #
        # It treats missing data as breaching because a lane that dials and
        # never receives a frame never REGISTERS its counter series at all —
        # the drain's counter handles are built lazily inside the frame arm —
        # so notBreaching would read a completely dark feed as health. That is
        # the same blindness the flip above was made to fix, arriving from a
        # different direction.
        #
        # `breaching` is only safe while something disables the actions
        # overnight, and this list is that something. Authorization and the
        # binding constraints are the dated §2.3b row in
        # dhan-rest-only-noise-lock-2026-07-14.md. Count: read ALARM_NAMES above.
        aws_cloudwatch_metric_alarm.dhan_no_ticks_flowing.alarm_name,
        # 2026-08-21: the two SPILL-TIER alarms JOIN the gate.
        #
        # Unlike the two directly above, these are notBreaching — a stopped box
        # publishes nothing and that is health, not a failing drain. So they do
        # not NEED the gate to avoid a missing-data page. They join it for the
        # other reason: both fire at threshold 1 on a cumulative Sum, and the
        # box's own shutdown flush is exactly when a last-moment spill is most
        # likely. Without the gate that lands as a 17:30 page every evening it
        # happens, on a box that is deliberately going away.
        #
        # Authorization and the binding constraints are the dated §2.3c row in
        # dhan-rest-only-noise-lock-2026-07-14.md. Count: read ALARM_NAMES above (it is authoritative).
        # 2026-10-22: depth_steering_stalled LEFT the gate with its alarm
        # (deleted by the alarm review under operator Quote 37, noise-lock
        # §2.14; depth is switched off). Restore both together if depth
        # returns.
        # 2026-09-08: aggregator_refusal_rate_high JOINS the gate, because it
        # was firing on windows that lie ENTIRELY BEFORE THE MARKET OPENS.
        #
        # THE INCIDENT. The operator was paged at 09:07 IST with "more than a
        # quarter of prices arrive with a bad time stamp -- normal is under
        # 10%". The alarm's period is 300 s with evaluation_periods = 2, so the
        # windows it judged spanned roughly 08:57-09:07 -- the pre-open, when
        # almost nothing has printed.
        #
        # WHY THAT PRODUCES A HIGH RATIO WITH NOTHING WRONG. The numerator
        # tv_aggregator_tick_refused_total folds SIX reason labels (the EMF
        # processor sums label values into one series). Three of them --
        # untraded_sentinel, untraded_timestamp, stale_trading_day -- are the
        # "this instrument has not traded today" population, which before the
        # bell is nearly every option strike in the universe. The ratio is
        # therefore structurally high pre-open and says nothing about the feed.
        # The 25% threshold was calibrated against SESSION-scale figures
        # (2.41% on 2026-08-27, 7.0% on 2026-08-28), never against a pre-open
        # window.
        #
        # WHY THE GATE IS THE RIGHT FIX AND NOT A NARROWED NUMERATOR. Splitting
        # the benign reasons out of the numerator is the better long-term
        # answer and is NOT taken here: the six reasons share one metric name
        # by construction, so separating them means a new EMF name -- ~$0.30/mo
        # against a September forecast of $142.24 and an automatic
        # STOP_EC2_INSTANCES line at $135.00. That needs an operator lever, not
        # a cost note. The gate costs nothing and removes the false page today.
        #
        # WHAT THE GATE DOES NOT FIX, stated so it is not mistaken for fixed:
        # in-session the ratio still folds benign reasons into a defect
        # threshold, so a genuine timestamp regression and a quiet market are
        # still not distinguishable by this alarm alone. The per-reason split
        # lives only in the 30-second AGGREGATOR-DROP-01 log line.
        # 2026-08-26: dhan_worst_socket_deaf JOINS the gate — OPERATOR-APPROVED
        # ("Yes, phone me", 2026-08-26).
        #
        # It is notBreaching, so unlike dhan_live_lane_down and
        # dhan_no_ticks_flowing it does not NEED the gate to avoid a
        # missing-data page. It needs the gate for the OTHER reason, and the
        # reason is daily rather than occasional: after the 15:30 close every
        # socket legitimately stops delivering, so the worst-connection age
        # climbs past its 600 s threshold within ten minutes and this alarm
        # would fire on a market that is simply shut — every single trading
        # day, at ~15:40. That is the fastest possible way to train an operator
        # to ignore an alarm, which is exactly what this file's own notes on
        # the two alarms above warn about.
        #
        # Authorization and the binding constraints are the dated §2.3i row in
        # dhan-rest-only-noise-lock-2026-07-14.md. Count: read ALARM_NAMES
        # alarms — this one and the depth-steering sibling added the same day.
        # 2026-09-01: the THREE "did it run?" alarms JOIN the gate.
        #
        # These are a different shape from everything above and the reason is
        # arithmetic, not judgement. Each watches a Lambda whose EventBridge
        # schedule is MON-FRI, with period = 86400, evaluation_periods = 1 and
        # treat_missing_data = "breaching". On Saturday and Sunday the watched
        # Lambda correctly does not run, so its Invocations datapoint is
        # ABSENT, so every one of them breaches -- roughly six pages every
        # weekend, on three checks that are working exactly as designed.
        #
        # treat_missing_data is deliberately NOT changed: ABSENCE IS THE
        # CONDITION these alarms detect (a dropped schedule produces no
        # invocation and therefore no error, which is why their sibling Errors
        # alarms are structurally blind to it). Flipping them to notBreaching
        # would silence the weekend noise by making the check itself blind --
        # trading a false page for a false OK, which is the worse of the two.
        #
        # The gate is the correct half to change: it disables their ACTIONS
        # from Friday 15:35 IST to Monday 09:20 IST, so the weekend ALARM
        # transition happens silently, and the open path's reset-to-OK (which
        # now runs BEFORE enable, corrected 2026-08-28) means Monday morning
        # brings no spurious "recovered" page either.
        #
        # Detection is not materially weakened: all three watched Lambdas fire
        # in the morning (08:45, 08:50, 08:50/09:20 IST), so a dropped weekday
        # schedule is already missing by the time the gate opens at 09:20 --
        # the reset to OK re-evaluates against a still-missing datapoint and
        # pages within a minute or two.
        #
        # HONEST RESIDUAL: the open path skips enabling when the box is down or
        # the holiday marker is today. So on a day the tv-app box fails to
        # start, a simultaneously-dropped Lambda schedule would not page. That
        # is accepted -- a box that did not start is itself already paged for
        # loudly by the start-watchdog, and these three are checks ON the
        # checks, not the primary signal.
        #
        # Count: read ALARM_NAMES above (it is authoritative).
        # 2026-11-11 (operator Quote 53 alarm review): the deploy-watchdog and
        # market-open-readiness did-it-run alarms were removed; the
        # boot-heartbeat-gate one is KEPT, because that gate arms the kept
        # boot-heartbeat-missing page. The Muhurat open below still skips it.
        aws_cloudwatch_metric_alarm.boot_heartbeat_gate_not_invoked.alarm_name,
        # Joined 2026-09-23 (dhan-rest-only-noise-lock-2026-07-14.md §2.3x).
        # The process publishes 0 for this gauge from its 08:30 boot until the
        # lane dials at 09:00, and again after the post-close stand-down, so
        # two legitimate-zero windows paged the operator before the open. It
        # ships actions_enabled = false and is armed here only in-session.
        aws_cloudwatch_metric_alarm.ws_no_alive_connections.alarm_name,
        # tick_gap_instruments_silent retired in PR-C3 (2026-07-14).
        # boundary_catchup_storm_dhan retired 2026-07-17 (stage-3 dead-WS
        # sweep — its metric's writer, the tick aggregator, is deleted).
        # dhan_exchange_lag_p99_high retired 2026-07-17 (dead Dhan-lag chain).
        # groww_exchange_lag_p99_high retired 2026-07-15 (Groww live feed removal).
      ])
      # Weekday-NSE-holiday safety: the open path skips enabling when this
      # instance is not up (the holiday gate self-stop). Referencing
      # aws_instance.tv_app.id from a Lambda env is cycle-free — the proven
      # pattern from start-watchdog-lambda.tf (the cycle concern in main.tf
      # applies only to the instance's OWN role policy).
      EC2_INSTANCE_ID = aws_instance.tv_app.id
      # Round-3 holiday-race hardening: the intentional-stop marker
      # the holiday gate writes before its self-stop. Checked FIRST on open —
      # cannot be raced by a restart-war up-burst at the 09:20 sample.
      HOLIDAY_STOP_PARAM = "/tickvault/${var.environment}/holiday-stop-date"
      BUDGET_STOP_PARAM  = "/tickvault-guard/${var.environment}/budget-stop-month"
    }
  }
}

resource "aws_cloudwatch_log_group" "tv_market_hours_liveness_gate" {
  name              = "/aws/lambda/tv-${var.environment}-market-hours-liveness-gate"
  retention_in_days = 7
}

# ---------------------------------------------------------------------------
# Watch the watchman (round-13, 2026-07-06): the gate Lambda's 09:20 IST open
# invocation was, until the 2026-12-24 re-arm rule below, the ONLY path that
# arms the gated alarms (the ALARM_NAMES
# env list above — the surviving 2026-07-06 silent-feed set; count 12 → 8 in
# PR-C2 2026-07-14: realtime-guarantee-critical/-degraded + ws-pool-all-dead
# + ws-failed-connections retired with the Dhan lane; → 7 same day via the
# merged Dhan noise lock (→ 6 in PR-C3 2026-07-14: tick-gap-instruments-
# silent retired with its deleted gauge producer; → 4 on 2026-07-15:
# groww-exchange-lag-p99-high + aggregator-no-seals retired with the Groww
# live-feed retirement; → 2 on 2026-07-17: boundary-catchup-storm-dhan
# retired with the stage-3 tick-aggregator deletion + dhan-exchange-lag-p99-
# high retired with the dead Dhan-lag publisher chain): the leg-3
# order-update reconnect-storm pager
# retired with the order-update WS spawn). A gate failure
# previously re-opened
# the 2026-07-06 zero-page gap SILENTLY — the gated alarms simply stayed
# disarmed all session with nothing watching the gate itself. Same shape as
# the readiness watchman (market-open-readiness-lambda.tf): AWS/Lambda
# Errors, Sum >= 1 per 300s, notBreaching. Residual: a rule that never
# INVOKES the Lambda (scheduler drop / disabled rule) produces no Errors
# datapoint at all (notBreaching -> silent) — the explicit state = "ENABLED"
# pins + the liveness alarms are the backstop.
# (2026-09-23: the count history above stopped being maintained after
# 2026-07-17 — it still read 2 while the live list held 12, and the list is
# now 13 with ws-no-alive-connections. Count ALARM_NAMES; never quote a
# number from this comment.)
# ---------------------------------------------------------------------------
resource "aws_cloudwatch_metric_alarm" "market_hours_gate_lambda_errors" {
  alarm_name = "tv-${var.environment}-market-hours-gate-errors"
  # CloudWatch caps alarm_description at 1024 chars — the count history
  # (12 -> 8 PR-C2, -> 7 Dhan noise lock, -> 6 PR-C3 2026-07-14 with
  # tick-gap-instruments-silent retired alongside its deleted gauge
  # producer, -> 4 on 2026-07-15: groww-exchange-lag-p99-high +
  # aggregator-no-seals retired with the Groww live feed, -> 2 on
  # 2026-07-17: boundary-catchup-storm-dhan retired with the stage-3
  # tick-aggregator deletion + dhan-exchange-lag-p99-high retired with the
  # dead Dhan-lag publisher chain) lives HERE in
  # the comment; the description keeps only the operator-actionable core.
  alarm_description   = "The market-hours gate Lambda FAILED. Its 09:20 IST open arms the gated alarms, a check every 10 min until 15:20 IST retries any still off, and the Lambda's ALARM_NAMES env is the authoritative list - the ONLY place to read the current set. Do not trust any count or list written here or in a runbook: this description carried a hand-copied count until 2026-09-08 and it was wrong by 4x. A failed OPEN can leave gated alarms disarmed (the 2026-07-06 leg-3 zero-page class); a failed CLOSE leaves them armed overnight (false-page risk). NO green OK page follows this alarm - ok_actions are suppressed, because an auto-OK is an aged-out datapoint, never a fix. Read the gate Lambda log group, then manually re-arm or verify EVERY alarm named in ALARM_NAMES REGARDLESS."
  comparison_operator = "GreaterThanOrEqualToThreshold"
  evaluation_periods  = 1
  metric_name         = "Errors"
  namespace           = "AWS/Lambda"
  period              = 300
  statistic           = "Sum"
  threshold           = 1
  treat_missing_data  = "notBreaching"
  dimensions = {
    FunctionName = aws_lambda_function.tv_market_hours_liveness_gate.function_name
  }
  alarm_actions = [aws_sns_topic.tv_alerts.arn]
  # NO ok_actions (round-14): this Lambda ran 2x/day (09:20 open / 15:35
  # close; plus the re-arm checks since 2026-12-24), so the post-ALARM auto-OK is always AGED-OUT, never a fix — a
  # recurring Rule-11 false-recovery green per failure episode. Worse, for
  # THIS watchman the green also invited skipping the manual re-arm of the
  # gated alarms named in ALARM_NAMES (the leg-3 reconnect-storm pager + PR-C3's tick-gap alarm
  # retired 2026-07-14; groww-exchange-lag-p99-high + aggregator-no-seals
  # retired 2026-07-15 with the Groww live feed; boundary-catchup-storm-dhan
  # retired 2026-07-17 with the stage-3 tick-aggregator deletion;
  # dhan-exchange-lag-p99-high
  # retired 2026-07-17 with the dead Dhan-lag chain) — the description above
  # says: re-arm manually
  # REGARDLESS.
  ok_actions = []
}

# Open the liveness window at 09:20 IST (03:50 UTC) Mon-Fri — 5 min after the
# 09:15 IST market open. The 09:20 minute is LOAD-BEARING for a reason that has
# nothing to do with which metric this alarm reads: it is the exact minute the
# boot-heartbeat window CLOSES, so the two hand over with no seam across the
# market open (2026-07-09, boot-heartbeat-alarm.tf). Do not move it to suit a
# signal.
#
# What the 5 minutes were originally FOR was giving the reading metric time to
# produce its first sample on a healthy session — the REST legs' first fire at
# 09:16:01 IST (2026-07-15 swap), the Groww lag publisher's >= 50-sample budget
# before that, the SLO score's budget pre-2026-07-13.
#
# After the 2026-09-16 re-point that budget is no longer the binding
# consideration: tv_dhan_feed_last_tick_age_secs is published on the lane's 30s
# silence timer from the drain's first second — well before 09:15, let alone
# 09:20 — so a healthy session has a dense series long before the window opens.
# The handover is now the only reason this minute is what it is, and it is
# sufficient on its own.
resource "aws_cloudwatch_event_rule" "tv_market_hours_liveness_open" {
  name                = "tv-${var.environment}-market-hours-liveness-open"
  description         = "Enable market-hours liveness alarm actions at 09:20 IST (Mon-Fri)"
  schedule_expression = "cron(50 3 ? * MON-FRI *)"
  # RESUME 2026-07-06 per operator GO (moved up from Thu Jul 9): explicit state
  # so terraform re-enables this rule. The Jul 4 pause set state = "DISABLED";
  # the #1404 revert REMOVED the attribute, and with `state` absent the AWS
  # provider stops managing rule state - the rule stayed DISABLED on AWS.
  state = "ENABLED"
}

# Close the window at 15:40 IST (10:10 UTC) Mon-Fri, so post-close idle (and the
# 16:30 IST nightly stop) never pages.
#
# 2026-10-26 (audit PR L4): was 15:35 IST (10:05 UTC), "5 min after the 15:30
# IST market close". Since the NSE closing-auction change of 2026-08-03 the
# session and the app's capture both end at 15:40 IST
# (TICK_PERSIST_END_SECS_OF_DAY_IST), so the last five minutes of capture had
# no app-death page. The feed still delivers equity packets in the closing
# auction, so the tick-age alarms in ALARM_NAMES stay fed until 15:40
# (Assumed from the session change; not measured on the box).
resource "aws_cloudwatch_event_rule" "tv_market_hours_liveness_close" {
  name                = "tv-${var.environment}-market-hours-liveness-close"
  description         = "Disable market-hours liveness alarm actions at 15:45 IST (Mon-Fri)"
  schedule_expression = "cron(15 10 ? * MON-FRI *)"
  state               = "ENABLED"
}

resource "aws_cloudwatch_event_target" "tv_market_hours_liveness_open" {
  rule      = aws_cloudwatch_event_rule.tv_market_hours_liveness_open.name
  target_id = "tv-market-hours-liveness-open"
  arn       = aws_lambda_function.tv_market_hours_liveness_gate.arn
  input     = jsonencode({ mode = "open" })
}

resource "aws_cloudwatch_event_target" "tv_market_hours_liveness_close" {
  rule      = aws_cloudwatch_event_rule.tv_market_hours_liveness_close.name
  target_id = "tv-market-hours-liveness-close"
  arn       = aws_lambda_function.tv_market_hours_liveness_gate.arn
  input     = jsonencode({ mode = "close" })
}

# Late-start re-arm — 2026-12-24. The 09:20 open samples the box ONCE and
# leaves every gated alarm disarmed when it is down, so a box that came up at
# 09:25 ran the whole session with its app-death pages off. Every 10 minutes
# from 09:30 to 15:20 IST (04:00 to 09:50 UTC) the SAME gate Lambda runs the same
# open checks (budget stop, NSE calendar, holiday marker, instance state) and
# then arms only the alarms whose actions are still off, once the box has been
# up 20 minutes (market_hours_gate/rearm.rs). A normal day is one read and no
# write. A weekday holiday or Muhurat date is refused by the calendar check. No
# new alarm, no new page.
resource "aws_cloudwatch_event_rule" "tv_market_hours_liveness_rearm" {
  name                = "tv-${var.environment}-market-hours-liveness-rearm"
  description         = "Arm market-hours liveness alarms still off after a late box start, every 10 min 09:30-15:20 IST (Mon-Fri)"
  schedule_expression = "cron(0/10 4-9 ? * MON-FRI *)"
  state               = "ENABLED"
}

resource "aws_cloudwatch_event_target" "tv_market_hours_liveness_rearm" {
  rule      = aws_cloudwatch_event_rule.tv_market_hours_liveness_rearm.name
  target_id = "tv-market-hours-liveness-rearm"
  arn       = aws_lambda_function.tv_market_hours_liveness_gate.arn
  input     = jsonencode({ mode = "open", rearm = true })
}

resource "aws_lambda_permission" "tv_market_hours_liveness_rearm" {
  statement_id  = "AllowExecutionFromEventBridgeRearm"
  action        = "lambda:InvokeFunction"
  function_name = aws_lambda_function.tv_market_hours_liveness_gate.function_name
  principal     = "events.amazonaws.com"
  source_arn    = aws_cloudwatch_event_rule.tv_market_hours_liveness_rearm.arn
}

# NSE Muhurat session arming — 2026-10-30 (owner: "go ahead and fix the
# muhurat risk dude"; dated record in dhan-rest-only-noise-lock-2026-07-14.md
# full text §2.15). The open/close crons above are MON-FRI, so on a weekend
# Muhurat date (2026: Sunday 2026-11-08) the gated alarms stayed disarmed and a
# dead app during the session reached nobody. Each Muhurat date with published
# times (config/base.toml [[trading.muhurat_trading_dates]], mirrored in
# var.muhurat_sessions and pinned equal by
# crates/aws-lambdas/tests/muhurat_window_wiring_guard.rs) gets ONE dated open
# and ONE dated close rule on the SAME gate Lambda, same ALARM_NAMES, same
# holiday-marker and instance-state checks. No new alarm, no new page.
#
# Why session start + 20 minutes: the regular day opens at 09:20 for a 09:00
# capture start; the same offset after the Muhurat pre-open start keeps the
# no-ticks alarm from reading the app's uptime before the first tick (the
# 2026-10-26 L4 reason arming at the old 13:30 placeholder was skipped as
# unsafe: the reported pre-open is 14:05). Close at the configured session end.
# Times stay on the same UTC date because var.muhurat_sessions refuses a
# session outside 06:00-23:00 IST. Cost: 2 invokes per Muhurat date, free tier.
locals {
  muhurat_liveness_open_offset_minutes = 20
  muhurat_liveness_windows = {
    for s in var.muhurat_sessions : s.date => {
      open_utc_minutes = (
        tonumber(substr(s.session_start_ist, 0, 2)) * 60
        + tonumber(substr(s.session_start_ist, 3, 2))
        + local.muhurat_liveness_open_offset_minutes - 330
      )
      close_utc_minutes = (
        tonumber(substr(s.session_end_ist, 0, 2)) * 60
        + tonumber(substr(s.session_end_ist, 3, 2)) - 330
      )
      day   = tonumber(split("-", s.date)[2])
      month = tonumber(split("-", s.date)[1])
      year  = split("-", s.date)[0]
    } if s.session_start_ist != ""
  }
}

resource "aws_cloudwatch_event_rule" "tv_market_hours_liveness_muhurat_open" {
  for_each    = local.muhurat_liveness_windows
  name        = "tv-${var.environment}-market-hours-liveness-muhurat-open-${each.key}"
  description = "NSE Muhurat ${each.key}: enable market-hours liveness alarm actions 20 min after the session start"
  schedule_expression = format(
    "cron(%d %d %d %d ? %s)",
    each.value.open_utc_minutes % 60,
    floor(each.value.open_utc_minutes / 60),
    each.value.day,
    each.value.month,
    each.value.year,
  )
  state = "ENABLED"
}

resource "aws_cloudwatch_event_rule" "tv_market_hours_liveness_muhurat_close" {
  for_each    = local.muhurat_liveness_windows
  name        = "tv-${var.environment}-market-hours-liveness-muhurat-close-${each.key}"
  description = "NSE Muhurat ${each.key}: disable market-hours liveness alarm actions at the session end"
  schedule_expression = format(
    "cron(%d %d %d %d ? %s)",
    each.value.close_utc_minutes % 60,
    floor(each.value.close_utc_minutes / 60),
    each.value.day,
    each.value.month,
    each.value.year,
  )
  state = "ENABLED"
}

resource "aws_cloudwatch_event_target" "tv_market_hours_liveness_muhurat_open" {
  for_each  = local.muhurat_liveness_windows
  rule      = aws_cloudwatch_event_rule.tv_market_hours_liveness_muhurat_open[each.key].name
  target_id = "tv-market-hours-liveness-muhurat-open"
  arn       = aws_lambda_function.tv_market_hours_liveness_gate.arn
  # The did-it-run alarms watch MON-FRI Lambdas (Invocations < 1 over a
  # day, breaching): armed on a weekend Muhurat date they would page for a
  # check that correctly did not run, so the gate leaves them disarmed
  # (market_hours_gate::alarms_to_open, a subset only). 2026-11-11 (operator
  # Quote 53, docs/audits/2026-11-alarm-review.md): the deploy-watchdog and
  # market-open-readiness ones were removed, so one is left to skip.
  input = jsonencode({
    mode = "open"
    skip_alarms = [
      aws_cloudwatch_metric_alarm.boot_heartbeat_gate_not_invoked.alarm_name,
    ]
  })
}

resource "aws_cloudwatch_event_target" "tv_market_hours_liveness_muhurat_close" {
  for_each  = local.muhurat_liveness_windows
  rule      = aws_cloudwatch_event_rule.tv_market_hours_liveness_muhurat_close[each.key].name
  target_id = "tv-market-hours-liveness-muhurat-close"
  arn       = aws_lambda_function.tv_market_hours_liveness_gate.arn
  input     = jsonencode({ mode = "close" })
}

resource "aws_lambda_permission" "tv_market_hours_liveness_muhurat_open" {
  for_each      = local.muhurat_liveness_windows
  statement_id  = "AllowExecutionFromEventBridgeMuhuratOpen${replace(each.key, "-", "")}"
  action        = "lambda:InvokeFunction"
  function_name = aws_lambda_function.tv_market_hours_liveness_gate.function_name
  principal     = "events.amazonaws.com"
  source_arn    = aws_cloudwatch_event_rule.tv_market_hours_liveness_muhurat_open[each.key].arn
}

resource "aws_lambda_permission" "tv_market_hours_liveness_muhurat_close" {
  for_each      = local.muhurat_liveness_windows
  statement_id  = "AllowExecutionFromEventBridgeMuhuratClose${replace(each.key, "-", "")}"
  action        = "lambda:InvokeFunction"
  function_name = aws_lambda_function.tv_market_hours_liveness_gate.function_name
  principal     = "events.amazonaws.com"
  source_arn    = aws_cloudwatch_event_rule.tv_market_hours_liveness_muhurat_close[each.key].arn
}

resource "aws_lambda_permission" "tv_market_hours_liveness_open" {
  statement_id  = "AllowExecutionFromEventBridgeOpen"
  action        = "lambda:InvokeFunction"
  function_name = aws_lambda_function.tv_market_hours_liveness_gate.function_name
  principal     = "events.amazonaws.com"
  source_arn    = aws_cloudwatch_event_rule.tv_market_hours_liveness_open.arn
}

resource "aws_lambda_permission" "tv_market_hours_liveness_close" {
  statement_id  = "AllowExecutionFromEventBridgeClose"
  action        = "lambda:InvokeFunction"
  function_name = aws_lambda_function.tv_market_hours_liveness_gate.function_name
  principal     = "events.amazonaws.com"
  source_arn    = aws_cloudwatch_event_rule.tv_market_hours_liveness_close.arn
}

output "market_hours_liveness_alarm_name" {
  description = "Market-hours liveness alarm (pages on a wedged/crash-looped/dead app in the 09:20-15:45 IST window). Signal: the tv_dhan_feed_last_tick_age_secs gauge MISSING (treat_missing_data=breaching) — published every 30s by the live lane's silence timer, in the CW-agent EMF selector (deploy/aws/cloudwatch-agent.json). Signal moved off tv_rest_1m_fire_heartbeat on 2026-09-16 (the per-minute REST legs were removed under the operator's sockets-only directive, taking all three of that gauge's producers with them; re-pointed rather than retired because at 60s x 5 this is the only ~5-minute detector in the gated set), off tv_groww_exchange_lag_p99_seconds on 2026-07-15 (Groww live-feed retirement) and off tv_realtime_guarantee_score on 2026-07-13 (PR-C2). Takes over from the boot-heartbeat window at exactly 09:20 IST (2026-07-09 — no seam over the 09:15 open). The same gate Lambda also window-gates the other ALARM_NAMES entries."
  value       = aws_cloudwatch_metric_alarm.market_hours_liveness_missing.alarm_name
}

# =============================================================================
# 2026-08-10 — "DID THE GATE ACTUALLY RUN?" alarm
# =============================================================================
# THE GAP THIS CLOSES. The market-hours liveness alarm above is deliberately
# actions_enabled=false and is ARMED each weekday morning by the gate Lambda.
# That makes the gate a single point of failure for app-death detection, and
# nothing watched whether it ran. Its own Errors alarm cannot see this: a Lambda
# that is NEVER INVOKED produces no error, so the Errors alarm sits permanently
# OK on notBreaching.
#
# Consequence if one EventBridge firing is dropped — a class this repo has
# ALREADY suffered (the 2026-07-02 repo-wide scheduler drop, which is why
# postmerge-catchup.yml exists): the liveness alarms stay disarmed for the whole
# session, the app's own Telegram path is dead by definition (it dies with the
# process), the EC2 alarms stay green because the INSTANCE is healthy and only
# the PROCESS is dead, and the operator dashboards render empty because the app
# is what serves them. The app can be dead an entire trading day and reach
# nobody, with every console surface showing OK.
#
# Pattern copied from dhan_token_minter_not_invoked, which already proves it.
#
# WHY 3 PERIODS AND NOT 1 — the honest trade-off. The token minter runs DAILY,
# so a 1-day window works there. This gate runs WEEKDAYS ONLY
# (cron(50 3 ? * MON-FRI *)), so a 1-day breaching window would false-page every
# Saturday and Sunday. A weekend produces at most TWO consecutive missing days,
# so requiring THREE consecutive breaching periods is the smallest window that
# is quiet on weekends.
#
# The cost of that choice, stated rather than buried: detection takes up to ~3
# days, so a firing dropped on Monday is not reported until Wednesday. That is
# strictly better than the current state (never reported) but it is NOT
# same-day. Making it same-day needs either a weekday-aware evaluator or a
# heartbeat the gate itself publishes — a larger change, deliberately not taken
# here.
resource "aws_cloudwatch_metric_alarm" "market_hours_liveness_gate_not_invoked" {
  alarm_name          = "tv-${var.environment}-market-hours-gate-not-invoked"
  alarm_description   = "The market-hours liveness GATE Lambda has not run for ~3 days - its EventBridge schedule was dropped or disabled. While it does not run, the app-death liveness alarms stay DISARMED (actions_enabled=false) and a dead app reaches nobody. The gate's Errors alarm cannot detect this: no invocation means no error."
  comparison_operator = "LessThanThreshold"
  evaluation_periods  = 3
  datapoints_to_alarm = 3
  metric_name         = "Invocations"
  namespace           = "AWS/Lambda"
  period              = 86400
  statistic           = "Sum"
  threshold           = 1
  # breaching: a MISSING Invocations datapoint is precisely the condition being
  # detected, so missing data must count as bad, not be ignored.
  treat_missing_data = "breaching"
  dimensions = {
    FunctionName = aws_lambda_function.tv_market_hours_liveness_gate.function_name
  }
  alarm_actions = [aws_sns_topic.tv_alerts.arn]
  ok_actions    = []
}
