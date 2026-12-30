# =============================================================================
# Order-side observability alarms (cluster C) — 2026-07-14
# =============================================================================
# THE GAP THIS CLOSES (2026-07-14 order-side audit): the order path had ONE
# alarm (app-alarms.tf #10 orders-rejected — dead for single-rejection
# sessions until this PR's main.rs pre-registration, and paging a bogus OK
# on every off-hours transition until its ok_actions strip) and ZERO
# placement-side / P&L-side / fill-side coverage. This file adds:
#   1. orders-placed-storm  — ARMED TODAY (valid in paper AND live mode; a
#      runaway strategy loop places paper orders at the same rate).
#   2. daily-loss-breach    — ARMED AND LIVE since 2026-08-10 (tv_daily_pnl
#      gained its emit site; see the block below).
#   3. order-fill-lag-high  — SHIPS DISARMED (actions_enabled = false; the
#      arming contract is in its description).
#
# ⚠ CHANGED 2026-10-22: #3 order-fill-lag-high is DELETED (the alarm review
# under operator Quote 37, dhan-rest-only-noise-lock-2026-07-14.md §2.14,
# docs/audits/2026-10-alarm-review.md). tv_order_fill_lag_seconds still has no
# emit site, and the alarm shipped with actions_enabled = false, so it could
# page nobody and measured nothing. A fill-lag alarm returns with its emitter
# at Phase-1. The ledger text below is kept as history.
#
# COST (see aws-budget.md COST NOTE 2026-07-14): +3 alarms ≈ $0.30/mo;
# +1 derived custom-metric series (tv_orders_placed_delta_total) ≈ $0.30/mo;
# of the 2 new EMF allowlist names, tv_daily_pnl went LIVE 2026-08-10 (its
# emit site landed) so its ≈ +$0.30/mo is now real; tv_order_fill_lag_seconds
# stays DORMANT at $0.00 until Phase-1 ships its emitter.
#
# EMIT-SITE OWNERSHIP: tv_daily_pnl's emitter LANDED 2026-08-10 —
# RiskEngine::daily_loss_state publishes the gauge (the shared helper both
# the order gate and the standalone halt evaluation call, so the published
# value is by construction the value the halt decided on).
# tv_order_fill_lag_seconds still has NO Rust emit site — Phase-1 owns it.
#
# ⚠ CHANGED 2026-08-21: "its alarm arms on data arrival with zero further tf
# changes" is NO LONGER TRUE, and the arming PR must know why. The name was
# REMOVED from the EMF `metric_selectors` allowlist (both copies) on that date
# to free bytes in the EC2 user-data budget, which is a hard 16,384-byte AWS
# limit that terraform refuses a PLAN above. It was the only selector entry in
# the whole allowlist with zero emit sites anywhere in `crates/*/src`, so it
# was shipping a name nothing could ever publish while three live counters —
# depth row drops, depth persist errors, and the new ILP overflow bound — had
# no CloudWatch presence at all.
#
# Nothing observable changed: a selector entry for a metric with no emitter
# publishes nothing either way. What changed is the arming contract. The
# Phase-1 arming PR MUST now restore `tv_order_fill_lag_seconds` to BOTH
# selector copies (`deploy/aws/cloudwatch-agent.json` and
# `deploy/aws/terraform/user-data.sh.tftpl`, pinned byte-identical by
# cw_agent_selector_lockstep_guard.rs) in the same change as the emit site —
# and must re-check the user-data byte budget, since restoring it costs those
# bytes back. Arming the alarm without the selector entry produces a
# permanently-INSUFFICIENT_DATA pager: the exact dead-monitor shape this
# alarm's own dormancy note was written to avoid.
#
# The emit-site guard (cloudwatch_app_alarms_wiring.rs
# test_every_alarm_metric_has_a_rust_emit_site) deliberately does NOT scan
# this file — the dormant names would fail it; the shape guard
# crates/app/tests/order_side_paging_wiring_guard.rs covers this file
# instead.
#
# COUNTER SHAPE (house residual, seal-drop-alarm.tf verbatim): the CW
# agent's prometheus pipeline converts COUNTER samples to PER-SCRAPE
# DELTAS, so `Sum` over the window = orders placed in the window. Not
# live-verified from this sandbox; if the field ever proved CUMULATIVE,
# Sum overcounts and the storm alarm pages too eagerly (fail-loud, never a
# silent miss) and must be reworked to DIFF(Maximum).
#
# SHIPPING-LEG CAVEAT (the 2026-07-06 collect_list incident class): the
# storm alarm rides the /tickvault/<env>/metrics log group. If that
# shipping leg is degraded, this alarm is blind with it — the order-side
# sink's Telegram events (OrderRejected / RateLimitExhausted / circuit
# transitions / Critical RiskHalt) are the independent fallback route.
#
# FIRST-SAMPLE BASELINE (the feed-stall round-5 lesson): the delta
# pipeline drops each counter series' first sample as its baseline.
# tv_orders_placed_total{mode} and tv_orders_rejected_total are therefore
# PRE-REGISTERED at 0 in main.rs immediately after the metrics recorder
# installs (next to the tv_seal_writer_drain_total registration), so the
# dropped baseline is the harmless 0 and both series are dense from boot.
# Ratchet: crates/app/tests/order_side_paging_wiring_guard.rs.
#
# =============================================================================
# ⚠ DORMANT-ALARM LEDGER — 2026-08-09 (observability-blind-spot audit)
# =============================================================================
# ⚠ SUPERSEDED, HISTORY ONLY (note 2026-12-24). Neither row below is true
# today: tv_daily_pnl has been published since 2026-08-10
# (RiskEngine::daily_loss_state), so daily-loss-breach is LIVE and a green
# state means a measured figure; order-fill-lag-high was deleted 2026-10-22.
# cloudwatch_dormant_alarms_guard.rs dropped its rows for both.
#
# TWO of the three alarms in this file watch metrics with ZERO production
# emit sites anywhere in crates/*/src (only #[cfg(test)] fixtures mention
# them). Verified 2026-08-09 by source scan:
#
#   | alarm                        | metric                     | emit sites |
#   |------------------------------|----------------------------|------------|
#   | tv-<env>-daily-loss-breach   | tv_daily_pnl               | 0 (prod)   |
#   | tv-<env>-order-fill-lag-high | tv_order_fill_lag_seconds  | 0 (prod)   |
#
# This is INTENTIONAL pre-wiring (arm-on-arrival, see the per-alarm blocks) —
# it is NOT a defect and these resources MUST NOT be deleted. What follows is
# the honest statement of what that costs today, so no future reader mistakes
# their console state for a health signal:
#
# ⚠ THE FALSE-GREEN: `treat_missing_data = "notBreaching"` means a metric that
#   NEVER publishes evaluates as **OK**. On the CloudWatch console, in an alarm
#   strip, and in any "are we green?" sweep, these two alarms are visually
#   INDISTINGUISHABLE from two genuinely-healthy alarms. In particular
#   **the daily-loss kill signal does not exist today**: there is no
#   tv_daily_pnl datapoint, so a real daily-loss breach would page NOTHING
#   from this route. The live protections are the risk engine's own halt
#   (RISK-GAP-01) + the Critical RiskHalt Telegram event; this alarm is the
#   REDUNDANT counter-side route that is currently absent, not the primary.
#
# WHY treat_missing_data IS NOT CHANGED HERE (deliberate, not an oversight):
#   - "breaching" is REJECTED — it would page continuously for the entire
#     dry-run period, i.e. trade a silent gap for permanent alert fatigue.
#   - "missing" is the technically-honest value (it holds the alarm in
#     INSUFFICIENT_DATA — visibly NOT green — and still fires no action,
#     because insufficient_data_actions is unset). It is NOT applied in this
#     change because `treat_missing_data="notBreaching"` on daily_loss_breach
#     is PINNED by crates/app/tests/order_side_paging_wiring_guard.rs
#     (test_daily_loss_alarm_is_armed_with_no_ok_actions_and_not_breaching),
#     so flipping it requires editing that app-crate guard in the same PR.
#     FLAGGED FOLLOW-UP for whoever owns crates/app next: flip both alarms to
#     treat_missing_data = "missing" + update that guard, and the dormancy
#     becomes self-evident in the console instead of only in this comment.
#
# The dormancy claim above is not a promise — it is RATCHETED by
# crates/storage/tests/cloudwatch_dormant_alarms_guard.rs, which fails the
# build in BOTH directions: if the DORMANT markers vanish from the two
# alarm_descriptions while the metrics still have no emitter, and (more
# importantly) the moment either metric GAINS a production emit site, so the
# arming PR is forced to revisit this ledger rather than inherit a stale one.
# =============================================================================
#
# FUTURE EMF-ALLOWLISTING: if tv_orders_placed_total is ever added to the
# EMF metric_selectors allowlist, the DERIVED filter name
# (tv_orders_placed_delta_total) keeps the identities separate (no
# double-count) — but re-point the storm alarm at the EMF-published metric
# and REMOVE the log filter in the same PR to avoid paying for both.
# =============================================================================

# ---------------------------------------------------------------------------
# 1. Derived placed-orders delta (metrics-log filter — the house pattern)
# ---------------------------------------------------------------------------
# Mode-agnostic pattern: matches BOTH mode="paper" and mode="live" series
# events; their per-scrape deltas SUM under the one derived name — correct
# for a storm alarm (a runaway loop is a runaway loop in either mode).
resource "aws_cloudwatch_log_metric_filter" "orders_placed_delta" {
  name = "tv-${var.environment}-orders-placed-delta"
  # Agent-created group, referenced by name (house precedent:
  # metrics-log-metric-filters.tf; adopted into terraform by log-retention.tf).
  log_group_name = "/tickvault/${var.environment}/metrics"
  # Quote 66 (2026-12-14): sparse `> 0` emits datapoints only on positive deltas ($0/mo idle; Sum >= 50 unchanged).
  pattern = "{ $.tv_orders_placed_total > 0 }"
  metric_transformation {
    name      = "tv_orders_placed_delta_total" # DERIVED name — see header
    namespace = "Tickvault/Prod"
    value     = "$.tv_orders_placed_total"
    dimensions = {
      host = "$.host" # /metrics events DO carry host (prometheus scrape label)
    }
    # Deliberately no default_value (that knob emits datapoints for
    # NON-matching events — never wanted). The /metrics log stream is dense
    # while the app runs thanks to main.rs pre-registrations; the extracted
    # CloudWatch series is sparse (`> 0`) so quiet hours incur $0 spend.
  }
}

# ---------------------------------------------------------------------------
# 2. Orders-placed storm — runaway strategy pager (ARMED, paper AND live)
# ---------------------------------------------------------------------------
# NOT window-gated: an off-hours placement storm indicates a session-gate
# bug in the strategy/OMS chain — gating this alarm would blind exactly
# that failure mode.
# alarm "orders_placed_storm" REMOVED 2026-12-30 (operator Quote 73 — Wave 54
# sub-₹2,500/mo 10-alarm free-tier cap; sparse log filter above stays intact).

# alarm "daily_loss_breach" REMOVED 2026-12-30 (operator Quote 73 — Wave 54
# sub-₹2,500/mo 10-alarm free-tier cap; risk-engine halt RISK-GAP-01 and Critical
# RiskHalt Telegram dispatch remain active).

# ---------------------------------------------------------------------------
# 4. Order fill lag — DELETED 2026-10-22 (see the CHANGED note in the header).
#    The three steps recorded here on 2026-08-25 were done together: the
#    resource, test_fill_lag_alarm_ships_disarmed_with_arming_description and
#    the dormancy rows in cloudwatch_dormant_alarms_guard,
#    alarm_metric_has_a_route_guard and cloudwatch_app_alarms_wiring.
# ---------------------------------------------------------------------------

# ---------------------------------------------------------------------------
# 5. SEBI FORENSIC CHAIN LOSING ROWS — ONE composite alarm over FIVE counters
#    (2026-08-19, operator Quote 17)
# ---------------------------------------------------------------------------
# The order/position audit tables are the SEBI five-year forensic chain. Five
# counters report a row failing to reach them, and until now every one of them
# was EMF-shipped to CloudWatch, billed, and consumed by NOTHING — not an
# alarm, not a dashboard widget. A regulator-facing record was being lost with
# no signal at all.
#
# WHY ONE ALARM AND NOT FIVE. The five counters are five MECHANISMS for one
# CONDITION: "an order/position audit row did not make it into the chain".
# The operator's response is the same in every case — go look at the coded
# lines and find out which rows were lost — so five separate pagers would
# deliver five different names for one incident and, per
# dhan-rest-only-noise-lock-2026-07-14.md §2.3a, "a family of eleven pagers
# for one subsystem trains an operator to ignore all of them". A metric-math
# SUM pages ONCE and the description says how to tell the mechanisms apart.
# It is also cheaper: one alarm, not five.
#
# EMIT SITES VERIFIED IN SOURCE 2026-08-19 (this repo forbids alarms on
# metrics nothing emits — a filter that can never match is a permanently-green
# dead monitor):
#   tv_order_audit_rows_discarded_total          -> crates/storage/src/order_audit_persistence.rs:479
#   tv_order_audit_persist_errors_total          -> crates/app/src/order_observability.rs:564,575
#                                                   crates/app/src/dhan_order_push_observability.rs:195,206
#                                                   crates/storage/src/audit_spill.rs (run_drain_loop, stage=spill_backlog: rows waiting on disk for 30 min, once per backlog episode; ADDED 2026-10-01, audit PR42b)
#   tv_order_update_events_dropped_total         -> crates/app/src/dhan_order_push_observability.rs:257
#                                                   crates/trading/src/oms/groww/push/order_events.rs:384
#   tv_order_update_events_persist_errors_total  -> crates/app/src/order_update_events_boot.rs:344,358,381,395
#   tv_order_update_events_rows_discarded_total  -> crates/storage/src/order_update_events_persistence.rs:588
#                                                   crates/storage/src/position_update_events_persistence.rs:473
# All five are already in the EMF metric_selectors list in
# user-data.sh.tftpl, so this adds NO new metric name and no new EMF cost —
# it consumes five series we were already paying to ship.
#
# ADDED 2026-10-01 (audit PR42a) — a sixth leg, one counter for three losses
# that no alarm saw:
#   tv_order_audit_chain_lost_total{source}      -> crates/storage/src/pnl_audit_persistence.rs (discard_pending, source=pnl_audit_discarded)
#                                                   crates/storage/src/order_leg_pnl_persistence.rs (discard_pending, source=order_leg_pnl_discarded)
#                                                   crates/app/src/dhan_order_push_observability.rs (RecvError::Lagged, source=order_push_lagged)
# ONE new EMF name rather than three (~$0.30/mo, not $0.90; aws-budget.md COST
# NOTE 2026-10-01): the agent folds `source` into one summed series per host,
# and the coded log line on each arm names which one it was. The per-writer
# counters (tv_pnl_audit_rows_discarded_total,
# tv_order_leg_pnl_rows_discarded_total, tv_dhan_order_push_lagged_total)
# stay local on /metrics for the split.
#
# HONEST SCOPE: the order push channels run in PAPER mode today
# (`[dhan_order_push] enabled`, `[groww_orders] order_push_enabled`, both
# receive-only; GROWW_ORDER_LIVE_FIRE is false). So a breach today means the
# PAPER forensic chain lost a row — which is exactly the rehearsal you want to
# have working before live orders, not a reason to leave it unwatched.
# 2026-12-03 (Quote-53 Tier-1 consolidation, operator authorization):
# Replaced the 6-metric EMF math alarm with 6 free `/tickvault/<env>/metrics`
# log metric filters feeding one derived metric `tv_order_audit_chain_loss_total`.
# Same 6 SEBI forensic counters, same 1-period 300s paging semantics, 1 alarm-metric
# instead of 6, and zero EMF custom-metric charge on the 6 raw counters.
locals {
  order_audit_chain_loss_filters = {
    "order-audit-rows-discarded"  = { counter = "tv_order_audit_rows_discarded_total", slice = "" }
    "order-audit-persist-errors"  = { counter = "tv_order_audit_persist_errors_total", slice = "" }
    "order-update-events-dropped" = { counter = "tv_order_update_events_dropped_total", slice = "" }
    "order-update-persist-errors" = { counter = "tv_order_update_events_persist_errors_total", slice = "" }
    "order-update-rows-discarded" = { counter = "tv_order_update_events_rows_discarded_total", slice = "" }
    "order-audit-chain-lost"      = { counter = "tv_order_audit_chain_lost_total", slice = "" }
  }
}

resource "aws_cloudwatch_log_metric_filter" "order_audit_chain_loss" {
  for_each = local.order_audit_chain_loss_filters

  name           = "tv-${var.environment}-order-audit-chain-${each.key}"
  log_group_name = "/tickvault/${var.environment}/metrics"
  # Quote 66 (2026-12-14): sparse `> 0` emits datapoints only on positive deltas ($0/mo idle; Sum >= 1 unchanged).
  pattern = "{ $.${each.value.counter} > 0${each.value.slice} }"
  metric_transformation {
    name      = "tv_order_audit_chain_loss_total"
    namespace = local.app_namespace
    value     = "$.${each.value.counter}"
    dimensions = {
      host = "$.host"
    }
  }
}

# alarm "order_audit_chain_loss" REMOVED 2026-12-30 (operator Quote 73 — Wave 54
# sub-₹2,500/mo 10-alarm free-tier cap; free sparse log filters above remain intact).

