# ===========================================================================
# Dhan LIVE-LANE integrity alarms (2026-08-14)
# ===========================================================================
#
# Authority: `.claude/rules/project/dhan-rest-only-noise-lock-2026-07-14.md`
# §2.3 — the dated operator quote that admits the LIVE-LANE family into the
# allowed Dhan alert set. That file's §3 makes any new Dhan-scoped page a
# REJECT without such a row, and the row was recorded BEFORE this file.
#
# ---------------------------------------------------------------------------
# WHY THIS FILE EXISTS
# ---------------------------------------------------------------------------
# The Dhan 16-socket live lane was revived on 2026-08-09 and, until today,
# carried **zero CloudWatch alarms and zero Telegram events**: a grep for
# `NotificationEvent` across the whole feed stack returns empty, and no
# `tv_dhan_*` metric appeared in any alarm in this directory. Every one of its
# failure modes — the lane not coming up, a socket parking permanently, ticks
# being dropped under backpressure — was discoverable only by opening the
# operator console, which (until the same day) reported a hardcoded constant.
#
# All three metrics below were ALREADY being published to CloudWatch by the
# EMF selector in `cloudwatch-agent.json` / `user-data.sh.tftpl`. We were
# paying to ship them and watching none of them. This file adds no new metric
# and no new EMF name — deliberately, because the rendered user-data template
# runs close to EC2's 16,384-byte cap and every added name eats that headroom.
#
# ---------------------------------------------------------------------------
# EMIT SITES VERIFIED 2026-08-14 (no dead monitors)
# ---------------------------------------------------------------------------
# This repo forbids alarms on metrics nothing emits — a filter that can never
# match reads as a permanently-green alarm forever. Each was checked in source:
#
#   tv_dhan_feed_stack_up   -> crates/app/src/dhan_feed_stack.rs (FEED_STACK_UP_GAUGE)
#   tv_dhan_ws_park_total   -> crates/core/src/websocket/pool_supervisor.rs (PARK_METRIC)
#   tv_ticks_dropped_total  -> crates/storage/src/tick_persistence.rs:784
#
# NOTE on the third: `app-alarms.tf` section 7/8/8b carries a 2026-07-18
# comment stating tv_ticks_dropped_total has "ZERO emit sites". That comment
# was TRUE when written — `tick_persistence.rs` had been deleted in the
# stage-2 dead-WS sweep — and is STALE now: the 2026-08-09 lane revival
# rebuilt that module, and it emits today. The old alarm was correctly retired
# then; this one is correctly added now. Both facts are true at their dates,
# which is exactly why the emit site is re-verified here rather than inherited
# from a comment.
# ===========================================================================

# Quote 66 (2026-12-14): the 7 live-lane counters moved off EMF
# (`deploy/aws/cloudwatch-agent.json`) onto sparse `> 0` `/metrics` log metric
# filters ($0/mo custom metric billing during healthy hours; identical `{host}`
# Sum folding and exact delta extraction for `ticks_dropped` math). The 3 live
# gauges (`tv_dhan_feed_stack_up`, `tv_dhan_ws_alive_connections`,
# `tv_dhan_feed_last_tick_age_secs`) remain on EMF.
locals {
  live_lane_counter_filters = {
    "dhan-ws-park"                = { suffix = "dhan_ws_park_total" }
    "dhan-ws-wal-dropped"         = { suffix = "dhan_ws_wal_dropped_total" }
    "ticks-lost"                  = { suffix = "ticks_lost_total" }
    "dhan-live-universe-fallback" = { suffix = "dhan_live_universe_fallback_total" }
    "tick-spill-quarantined"      = { suffix = "tick_spill_replay_quarantined_total" }
    "ticks-dropped"               = { suffix = "ticks_dropped_total" }
    "ticks-spilled"               = { suffix = "ticks_spilled_total" }
  }
}

resource "aws_cloudwatch_log_metric_filter" "live_lane_counter_sparse" {
  for_each   = local.live_lane_counter_filters
  depends_on = [aws_cloudwatch_log_metric_filter.loss_group]

  name           = "tv-${var.environment}-live-lane-${each.key}-sparse"
  log_group_name = "/tickvault/${var.environment}/metrics"
  pattern        = "{ $.tv_${each.value.suffix} > 0 }"
  metric_transformation {
    name      = "tv_${each.value.suffix}"
    namespace = local.app_namespace
    value     = "$.tv_${each.value.suffix}"
    dimensions = {
      host = "$.host"
    }
  }
}

# ---------------------------------------------------------------------------
# Alarms 1-10 REMOVED 2026-12-30 (operator Quote 73, 10-alarm free-tier stack;
# docs/audits/2026-11-alarm-review.md):
#   - dhan_live_lane_down         (covered by dhan_no_ticks_flowing)
#   - dhan_socket_parked          (covered by dhan_no_ticks_flowing / RISK-GAP-03)
#   - ticks_dropped               (covered by HOT-PATH-02 in errcode-data-loss)
#   - live_universe_fallback      (covered by WS-GAP-03 in errcode-data-loss)
#   - ws_no_alive_connections     (covered by dhan_no_ticks_flowing)
#   - dhan_wal_dropped            (covered by WS-SPILL-01/02 in errcode-data-loss)
#   - ticks_lost_spill            (covered by WS-SPILL-01/02 in errcode-data-loss)
# The free sparse `/metrics` log metric filters above stay intact ($0/mo idle).
# ---------------------------------------------------------------------------

# ---------------------------------------------------------------------------
# 11. NO TICKS ARE FLOWING — KEPT Slot #6 under Quote 73 (gated 09:20-15:45 IST)
# ---------------------------------------------------------------------------
resource "aws_cloudwatch_metric_alarm" "dhan_no_ticks_flowing" {
  alarm_name        = "tv-${var.environment}-dhan-no-ticks-flowing"
  alarm_description = "The Dhan live lane has not PERSISTED a tick for ~10 minutes DURING MARKET HOURS. This is the 'is it actually working' signal: sockets can be connected, the lane-up gauge can read 1, every loss counter can read zero, and still no market data reaches QuestDB - that is what the 2026-08-12 session looked like. Before the session's first tick the gauge reports the drain's own uptime, so a lane that dials and never receives anything pages instead of reassuring. Missing data breaches deliberately: a dead app publishes nothing at all. Triage: (1) tv_dhan_ws_alive_connections and tv_dhan_ws_dial_failed_total - are the sockets up. (2) tv_dhan_feed_drain_frames_total and tv_dhan_feed_ingest_ticks_total - if frames arrive but ticks do not, read tv_dhan_feed_ingest_refused_total whose reason label names why. (3) Is QuestDB accepting writes - this gauge is stamped on a flush that PERSISTED rows, so an ILP outage decays it while the socket is busy. (4) journalctl -u tickvault for WS-GAP-03 and the subscribe lines."

  comparison_operator = "GreaterThanOrEqualToThreshold"
  threshold           = 300
  evaluation_periods  = 2
  metric_name         = "tv_dhan_feed_last_tick_age_secs"
  namespace           = local.app_namespace
  period              = 300
  statistic           = "Maximum"
  dimensions          = local.app_dimensions

  treat_missing_data = "breaching"

  # Actions OFF by default; the market-hours gate Lambda flips them ON
  # 09:20-15:45 IST Mon-Fri. WITHOUT THIS LINE THIS ALARM PAGES EVERY EVENING.
  actions_enabled = false
  alarm_actions   = local.app_alarm_actions
  ok_actions      = local.app_alarm_ok
}

# alarm "dhan_contract_universe_failed" CONSOLIDATED 2026-12-03 (Quote-53 Tier-2).
# alarm "tick_spill_replay_failing" REMOVED 2026-11-11 (operator Quote 53).
# alarm "ticks_spilling" REMOVED 2026-11-11 (operator Quote 53).
# alarm "depth_steering_stalled" REMOVED 2026-10-22 (operator Quote 37).
# alarm "dhan_worst_socket_deaf" REMOVED 2026-11-11 (operator Quote 53).
# alarm "wal_replay_unknown_magic" CONSOLIDATED 2026-12-03 (Quote-53 Tier-2).
# alarm "seal_writer_rescued" REMOVED 2026-11-11 (operator Quote 53).
# alarm "aggregator_slots_exhausted" CONSOLIDATED 2026-12-03 (Quote-53 Tier-2).
# alarm "tick_spill_quarantined" REMOVED 2026-12-30 (operator Quote 73,
# 10-alarm free-tier stack; docs/audits/2026-11-alarm-review.md). Covered via
# errcode-data-loss (HOT-PATH-02) and local /metrics.

# ---------------------------------------------------------------------------
# Family (5) alarm 19 — the boot catch-up drain ran out of budget.
#
# Authorized 2026-08-28 by dhan-rest-only-noise-lock-2026-07-14.md §2.3l.
#
# The catch-up drain replays WAL segments left over from a previous process,
# bounded by WAL_CATCHUP_BUDGET_SECS / WAL_CATCHUP_MAX_ROUNDS so a large backlog
# cannot hold the boot open forever. Exhausting it is SAFE for the segments
# themselves — they stay on disk and survive to the next boot.
#
# What it is not safe for is TIME: those leftovers are then subject to the
# age-and-byte prune, which the prune's own comment admits can delete the last
# copy of a shed frame. A backlog that never drains eventually gets pruned
# instead of replayed, and nothing said so.
# ---------------------------------------------------------------------------
# alarm "wal_catchup_budget_exhausted" REMOVED 2026-11-11 (operator Quote 53, alarm review
# docs/audits/2026-11-alarm-review.md). The comments above are kept as history.

# ---------------------------------------------------------------------------
# Family (5) alarm 19 — a writer shutdown that abandoned its queue.
#
# Authorized 2026-08-28 by dhan-rest-only-noise-lock-2026-07-14.md §2.3n.
#
# The lane joins two writer threads at shutdown. Either join can time out, and
# when it does the thread is deliberately detached rather than joined - joining
# after a timeout is the unbounded wait the grace exists to avoid. The batches
# that thread held then die with the process: up to the queue depth plus the one
# in flight, which at the depth writer's row threshold is roughly 50,000 rows.
#
# Until this alarm, no counter moved. The two alarmed loss series on this path
# are incremented by the writer thread on rows it actually refused, and a thread
# that never ran its drain increments neither - so the largest loss the shutdown
# path can produce was reported by free text in a log and by nothing else.
#
# An EPISODE counter, not a row count: the queue belongs to a thread we have
# just given up on and the batch row counts were consumed when they were sent,
# so any number here would be invented. It counts "a writer shutdown was
# abandoned", once, per writer.
# ---------------------------------------------------------------------------
# alarm "offload_writer_shutdown_incomplete" CONSOLIDATED 2026-12-03 (Quote-53 Tier-2): routed via loss-group-alarms.tf (market_data_refused).

# ---------------------------------------------------------------------------
# 2026-09-02 — the four loss counters that had emit sites and no route
#
# Authorized by dhan-rest-only-noise-lock-2026-07-14.md §2.3r (operator
# "whatevr is needed and recommended go ahead dude okay? i just need the
# workign finalsied solution dude okay?"). All four already had real emit
# sites in crates/*/src and were EMF-selected in the same change; none had an
# alarm, so each could fire in production and reach nobody.
#
# All four are ZERO on a healthy lane by construction, so the threshold is 1
# rather than a rate: there is no baseline to calibrate against and any
# non-zero reading IS the event. All four take ok_actions = [] — the loss has
# already happened when they fire, and a counter aging out of its window is
# not a repair.
#
# M-of-N (3/1) matches the ticks_spilling precedent above: the FIRST breach
# still pages immediately, but the alarm stays in ALARM through interleaved
# zero windows instead of resolving and re-firing on a flapping condition.
# ---------------------------------------------------------------------------

# alarm "tick_rescue_abandoned" CONSOLIDATED 2026-12-03 (Quote-53 Tier-2): routed via loss-group-alarms.tf (market_data_refused).

# 2026-10-22: `depth_rescue_abandoned` was REMOVED by the alarm review under
# operator Quote 37 (noise-lock §2.14): with depth switched off no depth row is
# written. The three alarms above and below stay.
# CORRECTED 2026-12-24: the depth SOCKETS write nothing, but the inline 5-level
# books of the main feed are still written. Rescue rows lost with no raw-log copy
# page through `ticks_lost_spill` below (source = depth_rescue_abandoned).

# alarm "wal_spill_shutdown_incomplete" CONSOLIDATED 2026-12-03 (Quote-53 Tier-2): routed via loss-group-alarms.tf (market_data_refused).

# alarm "wal_replay_restore_failed" REMOVED 2026-11-11 (operator Quote 53, alarm review
# docs/audits/2026-11-alarm-review.md). The comments above are kept as history.

# ---------------------------------------------------------------------------
# Candle-fold refusal RATE (§2.3t of dhan-rest-only-noise-lock-2026-07-14.md,
# operator-authorized 2026-09-03)
# ---------------------------------------------------------------------------
#
# ⚠ THIS IS NOT A TICK-LOSS ALARM, and the description must never say it is.
# A refused tick IS persisted -- only its candle contribution is skipped. The
# emitting log line states it verbatim: "The ROWS ARE STILL WRITTEN -- this is
# not tick loss." This file has already had to withdraw that claim once today;
# it is not being reintroduced through an alarm description.
#
# ⚠ A RATIO, NOT A COUNT, and that is the load-bearing choice. The raw counter
# scales with market activity -- far higher in the opening burst than at midday
# -- so any absolute threshold either pages every morning or is invisible at
# lunch. `100 * refused / ingested` is scale-invariant.
#
# Threshold 25% is ~3x the highest share ever measured here (2.41% on
# 2026-08-27, 7.0% on 2026-08-28, ~8.5% on 2026-09-03). Below that the reading
# sits inside a range this system has run at for a week; above it, a quarter of
# all ticks carry timestamps the fold rejects, which is a vendor feed degrading.
# alarm "aggregator_refusal_rate_high" REMOVED 2026-11-11 (operator Quote 53, alarm review
# docs/audits/2026-11-alarm-review.md). The comments above are kept as history.

# ---------------------------------------------------------------------------
# Ring dwell -- the EARLY WARNING for every loss mechanism on our side of the
# socket. Authorized 2026-09-05, dhan-rest-only-noise-lock-2026-07-14.md §2.3u.
#
# The gauge was emitted, EMF-shipped and charted (dashboard.tf) with no alarm
# reading it -- the most valuable unwatched signal in the lane, because it
# measures the APPROACH to a loss rather than a loss that already happened.
# ---------------------------------------------------------------------------
# alarm "dhan_ring_dwell_high" REMOVED 2026-11-11 (operator Quote 53, alarm review
# docs/audits/2026-11-alarm-review.md). The comments above are kept as history.

# ---------------------------------------------------------------------------
# DELAY pages -- authorized 2026-09-25, dhan-rest-only-noise-lock-2026-07-14.md
# §2.6 (+ §2.6-i). Every alarm above answers "did something break or get
# lost". None answered "is the data arriving LATE", so a lane whose ticks
# arrive a minute late read fully green. Cost: aws-budget.md "COST NOTE
# 2026-09-25" -- the §2.3n lever requirement is NOT met, and that note says so.
# ---------------------------------------------------------------------------

# alarm "dhan_feed_delay_high" REMOVED 2026-11-11 (operator Quote 53, alarm review
# docs/audits/2026-11-alarm-review.md). The comments above are kept as history.

# alarm "dhan_main_reconnect_slow" REMOVED 2026-11-11 (operator Quote 53, alarm review
# docs/audits/2026-11-alarm-review.md). The comments above are kept as history.

# 2026-10-22: `dhan_depth_new_contract_blank` (§2.6) was REMOVED by the alarm
# review under operator Quote 37 (dhan-rest-only-noise-lock-2026-07-14.md
# §2.14, docs/audits/2026-10-alarm-review.md): depth-20 and depth-200 are
# switched off, so no depth contract is subscribed. Turning depth back on must
# restore it, with its two selector names, in the same change.
