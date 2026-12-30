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
# alarm "market_hours_liveness_missing" REMOVED 2026-12-30 (operator Quote 73 — Wave 54
# sub-₹2,500/mo 10-alarm free-tier cap; dhan_no_ticks_flowing in live-lane-alarms.tf
# watches the exact same tv_dhan_feed_last_tick_age_secs gauge with treat_missing_data =
# "breaching" under this market-hours gate Lambda).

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
        # Quote 73 (2026-12-30): only dhan_no_ticks_flowing remains in the market-hours
        # gated set under the 10-alarm free-tier cap (market_hours_liveness_missing,
        # app_log_ingestion_silent, dhan_live_lane_down, boot_heartbeat_gate_not_invoked,
        # and ws_no_alive_connections were removed).
        aws_cloudwatch_metric_alarm.dhan_no_ticks_flowing.alarm_name,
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
# alarm "market_hours_gate_lambda_errors" REMOVED 2026-12-30 (operator Quote 73 — Wave 54
# sub-₹2,500/mo 10-alarm free-tier cap; the market-hours gate Lambda + open/close/rearm
# EventBridge rules remain active for dhan_no_ticks_flowing).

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
  # Quote 73 (2026-12-30): boot_heartbeat_gate_not_invoked was removed under the
  # 10-alarm free-tier cap; only dhan_no_ticks_flowing remains in ALARM_NAMES, so
  # Muhurat open arms it with no alarms to skip.
  input = jsonencode({
    mode        = "open"
    skip_alarms = []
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
  description = "Market-hours gated liveness alarm (Quote 73: dhan_no_ticks_flowing in live-lane-alarms.tf watches tv_dhan_feed_last_tick_age_secs with treat_missing_data=breaching under this 09:20-15:45 IST gate Lambda)."
  value       = aws_cloudwatch_metric_alarm.dhan_no_ticks_flowing.alarm_name
}

# alarm "market_hours_liveness_gate_not_invoked" REMOVED 2026-12-30 (operator Quote 73 —
# Wave 54 sub-₹2,500/mo 10-alarm free-tier cap; the gate Lambda and its EventBridge
# open/close/rearm/Muhurat schedules remain active for dhan_no_ticks_flowing).

