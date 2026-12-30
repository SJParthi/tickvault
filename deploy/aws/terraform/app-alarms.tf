# App-level CloudWatch alarms — Z+ L2 VERIFY layer.
#
# The 5 alarms in alarms.tf cover infrastructure (EC2 status, CPU, EBS,
# network). The 20 alarms in THIS file (21 until the 2026-07-14 Dhan noise
# lock retired order_update_ws_inactive) cover application signals: WebSocket
# health, QuestDB connectivity, token lifecycle, tick freshness, order
# rejection, aggregator liveness, backpressure, clock drift, composite SLO
# score. 4 more silent-feed alarms live in silent-feed-alarms.tf
# (2026-07-06 incident hardening + scoreboard PR-C S4).
#
# Charter authority: operator-charter-forever.md §C row "100% monitoring"
# + §F "Severity::Critical → Telegram". Without these the operator only
# learns about app failures by tailing /opt/tickvault/logs/errors.jsonl
# via SSM — which is reactive, not proactive.
#
# Data path:
#   tickvault Rust binary -> :9091/metrics (Prometheus exporter)
#                         -> CloudWatch agent prometheus scrape (60s interval)
#                         -> EMF processor filter (only the selected metrics)
#                         -> CloudWatch namespace "Tickvault/Prod"
#                         -> CloudWatch alarm
#                         -> SNS tv_alerts
#                         -> Telegram webhook Lambda (PR #781)
#                         -> Operator's phone
#
# Filter is configured in user-data.sh.tftpl::amazon-cloudwatch-agent.json
# emf_processor block — keeps custom-metric cost capped (29 selected
# series × ~$0.30 ≈ $8.70/mo absolute, $5.70/mo above the 10-free-metric
# tier — vs. ~₹4500/mo for an unfiltered 150-metric scrape; the 27-name
# MAIN EMF list is pinned by cloudwatch_app_alarms_wiring.rs, and the two
# [host,feed] boundary-catchup declarations bring the series count to 29).
# 2026-07-06 groww feed-down alerting: +3 selected metrics
# (tv_groww_ws_active, tv_feed_last_tick_age_seconds,
# tv_feed_sidecar_stall_restart_total) ≈ +$0.90/mo, +2 alarms ≈ +$0.20/mo.
# 2026-07-17 (stage-3 dead-WS sweep): the 2 [host,feed] boundary-catchup
# declarations AND the tv_aggregator_seals_emitted_total +
# tv_aggregator_close_pct_nonzero_total main-list names are RETIRED — the
# tick aggregator (their writers' owner) is deleted. Main EMF list is now
# 17 names / no second declaration; the historical 27/29 figures below are
# retained as dated audit. See aws-budget.md COST NOTE 2026-07-17.
#
# Cost honesty:
#   - CloudWatch free tier: 10 alarms + 10 custom metrics + 5GB logs.
#   - Pre-PR (historical, original alarm PR):  6 alarms (alarms.tf=5,
#     telegram-webhook-lambda.tf=1). 0 custom metrics.
#   - Post-PR (historical): 18 alarms, 12 custom metrics.
#     Overage then: 8 alarms × $0.10 = $0.80/mo + 2 custom metrics × $0.30
#     = $0.60/mo ≈ ₹120/mo extra.
#   - Current (2026-07-14, Dhan noise lock: order_update_ws_inactive
#     retired, ~-$0.10/mo): 20 app alarms
#     in THIS file + 4 in silent-feed-alarms.tf; 29 selected custom-metric
#     series (27 main EMF names + the 2 [host,feed] boundary-catchup
#     declarations). Overage now: alarms ≈ $1.90/mo + metrics (29 − 10
#     free) × $0.30 = $5.70/mo ⇒ ~$7.60/mo ≈ ₹650/mo total (matches the
#     app_cloudwatch_alarms output below + aws-budget.md's 2026-07-06
#     note). Operator MUST acknowledge before terraform apply.
#   - +3 alarms (order-side-alarms.tf, 2026-07-14): orders-placed-storm
#     (armed) + daily-loss-breach (armed, dormant-silent in dry-run) +
#     order-fill-lag-high (disarmed) ≈ +$0.30/mo, +1 derived metric
#     series (tv_orders_placed_delta_total) ≈ +$0.30/mo; the 2 new EMF
#     names (tv_daily_pnl, tv_order_fill_lag_seconds) are DORMANT ($0
#     until cluster A / Phase-1 emits). THIS file's alarm RESOURCE count
#     stays 21 (the 3 new alarms live standalone in order-side-alarms.tf;
#     the "twenty_three" wiring test counts METRIC NAMES across
#     app-alarms.tf + silent-feed-alarms.tf — a different axis, no
#     conflict). See aws-budget.md COST NOTE 2026-07-14.
#     (Note 2026-12-24: tv_daily_pnl is no longer DORMANT, it has been
#     published since 2026-08-10; order-fill-lag-high was deleted 2026-10-22.)

locals {
  # All alarms publish to the same SNS topic. Single source of truth so
  # the operator can swap actions topic-wide in one place.
  app_alarm_actions = [aws_sns_topic.tv_alerts.arn]
  app_alarm_ok      = [aws_sns_topic.tv_alerts.arn]
  app_namespace     = "Tickvault/Prod"
  app_dimensions    = { host = "tickvault-prod" }
}

# ---------------------------------------------------------------------------
# RETIRED (PR-C2, 2026-07-13 — Dhan live-WS lane deletion, operator
# retirement directive per websocket-connection-scope-lock.md "2026-07-13
# Amendment" §B): the alarms `ws_pool_all_dead` (tv_websocket_pool_all_dead)
# + `ws_failed_connections` (tv_websocket_failed_connections_count) watched
# the deleted main-feed pool watchdog's gauges — no emit site exists, so the
# alarms could never fire again (permanent missing-data). Removed with their
# window-gate entries. 2026-07-15 (Groww live-feed retirement):
# groww_ws_inactive + groww_stall_restart_storm ALSO retired — their
# gauge/counter producers (the Groww bridge + sidecar stall watchdog) were
# deleted; in-session process liveness is owned by the market-hours liveness
# alarm, re-pointed to tv_rest_1m_fire_heartbeat (and again, 2026-09-16, to
# tv_dhan_feed_last_tick_age_secs when the per-minute REST legs were removed).
# ---------------------------------------------------------------------------
# ---------------------------------------------------------------------------
# 3. Order-update WebSocket down — RETIRED 2026-07-14 (operator Dhan noise
# lock, dhan-rest-only-noise-lock-2026-07-14.md): the order-update WS spawn
# itself is retired (no process opens the socket until live trading), and
# the alarm was already blind on dhan-off boots — tv_order_update_ws_active
# was written ONLY by the dead lane spawn sites (missing-data-silent both
# ways). Deleted together with order-update-reconnect-storm-alarm.tf.
# ---------------------------------------------------------------------------

# ---------------------------------------------------------------------------
# 3b. Groww feed inactive — RETIRED 2026-07-15 (Groww live-feed retirement):
# `tv_groww_ws_active` was written ONLY by the deleted Groww bridge loop, so
# the alarm could never fire again (permanent missing-data;
# treat_missing_data=notBreaching made it silently dead, not stuck-FIRING).
# Process liveness in-session is owned by the market-hours liveness alarm,
# re-pointed to tv_rest_1m_fire_heartbeat in the same PR (and again, 2026-09-16,
# to tv_dhan_feed_last_tick_age_secs with the sockets-only REST removal).
# ---------------------------------------------------------------------------

# ---------------------------------------------------------------------------
# 4. QuestDB disconnected — persistence backed up to retry buffers + spill
# ---------------------------------------------------------------------------
resource "aws_cloudwatch_metric_alarm" "questdb_disconnected" {
  # ⚠ CORRECTED 2026-10-11 (audit QDB-10): the description named a "100K
  # rescue ring" that no longer exists. Text only; the alarm is unchanged.
  alarm_name          = "tv-${var.environment}-questdb-disconnected"
  alarm_description   = "QuestDB has been disconnected for > 30 seconds in at least 3 of the last 5 minutes. Rows are held in writer retry buffers and disk spill (finite reserve). See BOOT-01/BOOT-02 runbook."
  comparison_operator = "GreaterThanThreshold"
  # 2026-11-06 (noise lock dated row, owner card "Yes, quieter
  # (Recommended)"): 3 bad minutes out of 5 instead of any single minute.
  # One-minute stalls were paging and clearing all session.
  evaluation_periods  = 5
  datapoints_to_alarm = 3
  metric_name         = "tv_questdb_disconnected_seconds"
  namespace           = local.app_namespace
  period              = 60
  statistic           = "Maximum"
  threshold           = 30
  treat_missing_data  = "notBreaching"
  dimensions          = local.app_dimensions
  alarm_actions       = local.app_alarm_actions
  ok_actions          = local.app_alarm_ok
}

# ---------------------------------------------------------------------------
# 5. RETIRED in PR-C3 (2026-07-14): tick-gap-instruments-silent
#
# The `tv-<env>-tick-gap-instruments-silent` alarm was DELETED with its
# gauge producer — the per-SID tick-gap detector retired per the operator's
# 2026-07-13 Q4-ii ruling (websocket-connection-scope-lock.md "2026-07-13
# Amendment" §B item 4: the detector was fed only by the retired Dhan WS
# lane, so `tv_tick_gap_instruments_silent` would never be written again —
# keeping the alarm would orphan a dead monitor). Per-SID silence
# visibility is now the scoreboard presence/coverage columns (15:45 IST);
# FEED-level stall detection retired 2026-07-15 with the Groww live feed.
# The 2026-07-06/07-08 retune history (threshold 100 -> 40 PROVISIONAL,
# pre-open pin, ~33 always-silent floor) is retained in git history.
# ---------------------------------------------------------------------------


# ---------------------------------------------------------------------------
# 6. JWT token expiring within 4h — alarm "token_remaining_low" REMOVED
# 2026-12-30 (operator Quote 73, 10-alarm free-tier stack;
# docs/audits/2026-11-alarm-review.md). Token failures still page via
# errcode-data-loss (DH-901 / AUTH-GAP-04 / AUTH-GAP-05).
# ---------------------------------------------------------------------------

# ---------------------------------------------------------------------------
# 7/8/8b. Tick backpressure-chain alarms — RETIRED 2026-07-18 (stage-4
# dead-producer sweep). The three alarms (tv-${env}-spill-dropped,
# tv-${env}-dlq-ticks, tv-${env}-ticks-dropped) monitored the tick
# ring->spill->DLQ chain in tick_persistence.rs, which was DELETED in the
# stage-2 dead-WS sweep (2026-07-17) — the runtime is REST-only and nothing
# writes the ticks table anymore, so tv_spill_dropped_total /
# tv_dlq_ticks_total / tv_ticks_dropped_total have ZERO emit sites and the
# alarms (treat_missing_data = notBreaching) were permanently-dead monitors.
# The candle-side seal chain keeps its own pagers (seal-drop-alarm.tf +
# the AGGREGATOR-DROP-01 errcode alarm).
#
# 2026-08-14 CORRECTION — the tv_ticks_dropped_total half of the paragraph
# above is now STALE. It was TRUE when written: tick_persistence.rs had just
# been deleted in the stage-2 dead-WS sweep. The 2026-08-09 Dhan live-lane
# revival REBUILT that module, and it emits tv_ticks_dropped_total again today
# (tick_persistence.rs:784, verified in source). The retirement was correct at
# its date and the metric is live again at this one; both statements are true,
# which is exactly why a re-added alarm must re-verify the emit site rather
# than trust this comment. A replacement alarm lives in live-lane-alarms.tf.
# tv_dlq_ticks_total and tv_spill_dropped_total are UNCHANGED — still no emit
# sites, still correctly un-alarmed.
# ---------------------------------------------------------------------------

# ---------------------------------------------------------------------------
# 9. Aggregator no-seals alarm — RETIRED 2026-07-15 (Groww live-feed
# retirement). The alarm's metric, tv_aggregator_seals_emitted_total, lost
# its LAST live producer with this PR: the Groww bridge's aggregator drain
# was deleted, and the Dhan broadcast instance has been publisher-less since
# the 2026-07-13 Dhan live-WS retirement — so the metric can never emit a
# datapoint again and the alarm (treat_missing_data = notBreaching) was a
# permanently-dead monitor that the window gate kept arming daily. The
# dormant seal_routing emit site + the EMF selector row survived that PR;
# BOTH are now RETIRED (2026-07-17, stage-3 dead-WS sweep — seal_routing
# deleted with the tick aggregator; the selector rows left the EMF list
# the same day).
# ---------------------------------------------------------------------------

# ---------------------------------------------------------------------------
# 10. Order rejections — OMS or Dhan-side issue
# ---------------------------------------------------------------------------
# alarm "orders_rejected" REMOVED 2026-11-11 (operator Quote 53, alarm review
# docs/audits/2026-11-alarm-review.md).

# ---------------------------------------------------------------------------
# RETIRED (PR-C2, 2026-07-13): `realtime_guarantee_critical`
# ---------------------------------------------------------------------------
# ---------------------------------------------------------------------------
# 12. Wall-clock skew > 1s — IST timestamp math at risk
# ---------------------------------------------------------------------------
# alarm "clock_skew_high" REMOVED 2026-11-11 (operator Quote 53, alarm review
# docs/audits/2026-11-alarm-review.md).

# ---------------------------------------------------------------------------
# 13. Root volume filling — KEPT Slot #3 under Quote 73 (threshold lowered
#     90 -> 85 on 2026-12-30 for 40 GB gp3 = 6 GB runway).
# ---------------------------------------------------------------------------
resource "aws_cloudwatch_metric_alarm" "disk_used_high" {
  alarm_name          = "tv-${var.environment}-disk-used-high"
  alarm_description   = "Root volume > 85% full (~6 GB runway on 40 GB gp3 under Quote 73). Lowered 90->85 on 2026-12-30 (Quote 73; was 90% on 150 GB). There is NO early-warning trend alarm (disk-fill-rate-high removed Quote 53, spill-dir-free-low removed Quote 73). Check retention first: SELECT outcome, count() FROM partition_archive_audit. If growth is genuinely needed, follow scripts/aws-upgrade-instance.sh --ebs-size N (capped at 40 GB without a fresh dated owner quote), then sudo growpart /dev/nvme0n1 1 && sudo xfs_growfs /. See may31-inplace-upgrade-and-access.md §2.1."
  comparison_operator = "GreaterThanThreshold"
  evaluation_periods  = 1
  threshold           = 85
  treat_missing_data  = "notBreaching"
  alarm_actions       = local.app_alarm_actions
  ok_actions          = local.app_alarm_ok

  metric_query {
    id          = "disk_used"
    period      = 300
    return_data = true
    expression  = "SELECT MAX(disk_used_percent) FROM \"CWAgent\" WHERE InstanceId = '${aws_instance.tv_app.id}' AND path = '/'"
  }
}

# alarm "disk_fill_rate_high" REMOVED 2026-11-11 (operator Quote 53, alarm review
# docs/audits/2026-11-alarm-review.md).
# alarm "disk_watcher_respawn" REMOVED 2026-11-11 (operator Quote 53, alarm review
# docs/audits/2026-11-alarm-review.md).
# alarm "mem_used_high" REMOVED 2026-11-11 (operator Quote 53, alarm review
# docs/audits/2026-11-alarm-review.md).

# ---------------------------------------------------------------------------
# 20. Spill-directory free bytes — alarm "spill_dir_free_low" REMOVED
# 2026-12-30 (operator Quote 73, 10-alarm free-tier stack;
# docs/audits/2026-11-alarm-review.md). Covered by `disk_used_high` (>85% on
# 40 GB gp3) and `STORAGE-GAP-05` via `errcode-data-loss`.
# ---------------------------------------------------------------------------

# ---------------------------------------------------------------------------
# 21. QuestDB WAL-suspended tables — KEPT Slot #5 under Quote 73.
# ---------------------------------------------------------------------------
resource "aws_cloudwatch_metric_alarm" "questdb_wal_suspended" {
  alarm_name          = "tv-${var.environment}-questdb-wal-suspended"
  alarm_description   = "One or more QuestDB tables are WAL-SUSPENDED. A suspended table keeps ACKing ILP writes and silently does not apply them, so every tick counter reads healthy while new rows stay invisible - this is the ONLY alarm that can see it. TABLE NAME: the table field of the WAL-SUSPEND-01 line in /tickvault/<env>/app, or on the database web page: SELECT name, writerTxn, sequencerTxn, errorTag, errorMessage FROM wal_tables() WHERE suspended = true. The app retries RESUME WAL itself, up to 3 times, once a quarter of the volume is free. The usual cause is a full volume; free space FIRST, because RESUME WAL on a full disk re-suspends. If the retries run out, ALTER TABLE <name> RESUME WAL needs direct server access: the web page is read-only. Resuming applies the waiting backlog (sequencerTxn minus writerTxn transactions)."
  comparison_operator = "GreaterThanOrEqualToThreshold"
  evaluation_periods  = 1
  metric_name         = "tv_questdb_wal_suspended_tables"
  namespace           = local.app_namespace
  period              = 300
  statistic           = "Maximum"
  threshold           = 1
  treat_missing_data  = "notBreaching"
  dimensions          = local.app_dimensions
  alarm_actions       = local.app_alarm_actions
  ok_actions          = []
}

# alarm "questdb_wal_apply_lag" REMOVED 2026-11-11 (operator Quote 53, alarm review
# docs/audits/2026-11-alarm-review.md).
# alarm "questdb_wal_probe_failed" REMOVED 2026-11-11 (operator Quote 53, alarm review
# docs/audits/2026-11-alarm-review.md).

output "app_cloudwatch_alarms" {
  description = "The 3 application-level alarms declared in THIS file under operator Quote 73 (2026-12-30, 10-alarm free-tier stack; was 5 under Quote 53, 12 before Quote 53). Pinned by cloudwatch_app_alarms_wiring.rs."
  value = [
    aws_cloudwatch_metric_alarm.disk_used_high.alarm_name,
    aws_cloudwatch_metric_alarm.questdb_disconnected.alarm_name,
    aws_cloudwatch_metric_alarm.questdb_wal_suspended.alarm_name,
  ]
}
