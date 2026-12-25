# =============================================================================
# Loss-group pagers — 2026-10-05 (audit H1, N3)
# =============================================================================
# AUTHORITY: dhan-rest-only-noise-lock-2026-07-14.md §2.10 (the operator tapped
# "Turn on" on the 2026-10-05 card "Turn on the six extra phone alarms (H1) and
# the N3 counters?"). Cost recorded in aws-budget.md "COST NOTE 2026-10-05".
#
# WHY THIS FILE EXISTS. Fifty-five counters each count a refusal, a drop or a
# failed write on the box, and none reached CloudWatch. Some log a coded line
# no filter reads, one logs at warn!, some log nothing. They are grouped by
# what the operator DOES (the §2.9 / loss-and-retention-alarms.tf precedent):
# fifty-five counters, six pages.
#
# 2026-10-11 (§2.10-a, the owner tapped "Logs and alarms"): fourteen more
# counters joined the same six pages, no new page. Sixty-nine counters now.
# The ones left out, and why, are listed in §2.10-a.
#
# ROUTE (seal-drop-alarm.tf house pattern): no EMF name is added. Every 60 s
# scrape already ships each series as a plain JSON event, with $.host and each
# Prometheus label as a same-named field, into /tickvault/<env>/metrics. One
# log metric filter per counter extracts the per-scrape delta into ONE derived
# metric per group. Each group's metric has a DISTINCT tv_loss_* name, never a
# raw counter name, so a later EMF selection of a raw counter cannot be
# double-counted under these alarms. Filters are free; the group holds 75 of
# the 100 AWS allows per log group since 2026-10-11 (§2.10-a keeps it at or
# under 95).
#
# SLICES. A label clause narrows a counter to its loss values where some of
# its values are normal (each exclusion and its reason is in §2.10).
#
# Every counter is registered at 0 at boot for every label value its emit
# sites use (crates/app/src/main.rs, or beside the emit site where a seed runs
# before the first possible increment), so the agent's dropped first sample is
# the zero, not the incident. Ratchet:
# crates/app/tests/alarmed_counters_are_seeded_guard.rs
# (every_loss_group_filter_counter_is_registered_at_boot).
#
# Shared shape, all six:
#   treat_missing_data = notBreaching - the box is stopped outside its window
#     and these counters move only on a failure.
#   NO ok_actions - a delta returning to zero never brings a row back (Rule 11).
#   NOT market-hours gated - dials, audit writes and syncs run outside the
#     session too.
#   host dimension only.
#
# COUNTER SHAPE (house residual, seal-drop-alarm.tf): the agent turns COUNTER
# samples into per-scrape deltas, so Sum over a period = events in the period.
# If the field ever proved cumulative, Sum overcounts and pages too eagerly -
# loud, never silent.
# =============================================================================

locals {
  # Filter key -> group, source counter, optional label slice (an extra
  # `&& ...` clause inside the JSON pattern, or "" for every label value).
  loss_group_filters = {
    # ---- 1. market data refused, set aside or discarded --------------------
    "close-drain-discarded" = { group = "market_data_refused", counter = "tv_dhan_ws_close_drain_discarded_total", slice = "" }
    "feed-aux-refused"      = { group = "market_data_refused", counter = "tv_feed_aux_rows_refused_total", slice = "" }
    # Depth only: the tick tier writes blind (not loss), depth refuses.
    "depth-probe-blind"           = { group = "market_data_refused", counter = "tv_spill_free_probe_blind_total", slice = " && $.tier = \"depth\"" }
    "spill-replay-lines-rejected" = { group = "market_data_refused", counter = "tv_tick_spill_replay_lines_rejected_total", slice = "" }
    "candle-int-heal-refused"     = { group = "market_data_refused", counter = "tv_candle_int_self_heal_refused_total", slice = "" }
    # The three top-volume rows (rows discarded, append failed, snapshot
    # refused) were removed 2026-10-22 (plan item 62, operator Quote 34) with
    # the top_volume writer whose counters they read.
    # Oversize only: transport is every ordinary socket reset.
    "ws-frame-refused-oversize" = { group = "market_data_refused", counter = "tv_dhan_ws_frame_refused_total", slice = " && $.reason = \"oversize\"" }

    # ---- 2. subscription coverage lost -------------------------------------
    # spawn_skipped only: gave_up_outstanding_sockets can happen on a flat open.
    "dial-incomplete"           = { group = "subscription_gap", counter = "tv_dhan_dial_incomplete_total", slice = " && $.stage = \"spawn_skipped\"" }
    "subscribe-dispatch-failed" = { group = "subscription_gap", counter = "tv_dhan_ws_subscribe_dispatch_failed_total", slice = "" }
    "topup-failed"              = { group = "subscription_gap", counter = "tv_dhan_ws_topup_failed_total", slice = "" }
    "swap-failed"               = { group = "subscription_gap", counter = "tv_dhan_ws_swap_failed_total", slice = "" }
    "swap-timeout"              = { group = "subscription_gap", counter = "tv_dhan_ws_swap_timeout_total", slice = "" }
    # ack_pending / not_held retry next minute; rotation_halted follows an 805.
    "rebalance-swaps-refused" = { group = "subscription_gap", counter = "tv_depth_rebalance_swaps_refused_total", slice = " && ($.reason = \"no_socket\" || $.reason = \"channel_full\" || $.reason = \"channel_closed\")" }
    # empty_selection only: partial_selection is normal at a 09:00 attach.
    "depth-universe-failed" = { group = "subscription_gap", counter = "tv_dhan_depth_universe_failed_total", slice = " && $.reason = \"empty_selection\"" }
    # 2026-10-11 (§2.10-a): a planned socket refused by the connection
    # budget, and a redial refused because this process lost the lock.
    "pool-budget-refused"        = { group = "subscription_gap", counter = "tv_dhan_pool_budget_refused_total", slice = "" }
    "instance-lock-dial-refused" = { group = "subscription_gap", counter = "tv_instance_lock_dial_refused_total", slice = "" }

    # ---- 3. audit rows lost (N3: socket-audit write failures) --------------
    # 2026-12-25 (noise lock section 2.26 row 4): a replay round that could not
    # finish left the group, because its rows are still on disk, and so did a
    # socket-audit flush whose rows were saved on disk (the app counts it apart).
    # A backlog older than 30 minutes still pages: here for the tables outside
    # the order-side chain-loss page, once per backlog.
    "ws-audit-write-errors"       = { group = "audit_rows", counter = "tv_ws_event_audit_write_errors_total", slice = "" }
    "feed-gap-audit-write-errors" = { group = "audit_rows", counter = "tv_feed_gap_audit_write_errors_total", slice = "" }
    # live_feed_forward already pages through HOT-PATH-02.
    "ws-audit-dropped"               = { group = "audit_rows", counter = "tv_ws_event_audit_dropped_total", slice = " && $.reason != \"live_feed_forward\"" }
    "order-update-ws-audit-dropped"  = { group = "audit_rows", counter = "tv_order_update_ws_audit_dropped_total", slice = "" }
    "xverify-persist-errors"         = { group = "audit_rows", counter = "tv_dhan_feed_xverify_persist_errors_total", slice = "" }
    "xverify-audit-rows-discarded"   = { group = "audit_rows", counter = "tv_dhan_live_xverify_audit_rows_discarded_total", slice = "" }
    "tf-verify-audit-rows-discarded" = { group = "audit_rows", counter = "tv_tf_verify_audit_rows_discarded_total", slice = "" }
    "audit-spill-refused"            = { group = "audit_rows", counter = "tv_audit_spill_refused_rows_total", slice = "" }
    "audit-spill-quarantined"        = { group = "audit_rows", counter = "tv_audit_spill_quarantined_rows_total", slice = "" }
    "audit-spill-backlog-stuck"      = { group = "audit_rows", counter = "tv_audit_spill_backlog_stuck_total", slice = "" }
    "pnl-audit-persist-errors"       = { group = "audit_rows", counter = "tv_pnl_audit_persist_errors_total", slice = "" }
    "order-leg-pnl-persist-errors"   = { group = "audit_rows", counter = "tv_order_leg_pnl_persist_errors_total", slice = "" }
    "order-leg-pnl-dropped"          = { group = "audit_rows", counter = "tv_order_leg_pnl_dropped_total", slice = "" }
    "order-alert-dropped"            = { group = "audit_rows", counter = "tv_order_alert_dropped_total", slice = "" }

    # ---- 4. durability sync failing (N3: WAL and seal sync failures) -------
    "wal-fsync-errors"                 = { group = "durability_sync", counter = "tv_wal_fsync_errors_total", slice = "" }
    "seal-spill-sync-failed"           = { group = "durability_sync", counter = "tv_seal_spill_sync_failed_total", slice = "" }
    "seal-unwritten-mark-errors"       = { group = "durability_sync", counter = "tv_seal_unwritten_mark_errors_total", slice = "" }
    "deferred-depth-persist-failed"    = { group = "durability_sync", counter = "tv_wal_deferred_depth_persist_failed_total", slice = "" }
    "applied-watermark-persist-failed" = { group = "durability_sync", counter = "tv_wal_applied_watermark_persist_failed_total", slice = "" }
    # 2026-10-11 (§2.10-a): the candle dead-letter file sync.
    "seal-dlq-sync-failed" = { group = "durability_sync", counter = "tv_seal_dlq_sync_failed_total", slice = "" }

    # ---- 5. order path dropped (paper mode today) --------------------------
    "order-update-frames-dropped" = { group = "order_path", counter = "tv_order_update_frames_dropped_total", slice = "" }
    "order-update-hollow-decode"  = { group = "order_path", counter = "tv_order_update_hollow_decode_total", slice = "" }
    "order-update-lagged"         = { group = "order_path", counter = "tv_order_update_receiver_lagged_total", slice = "" }
    "mark-forward-dropped"        = { group = "order_path", counter = "tv_mark_forward_dropped_total", slice = "" }
    "mark-producer-lost"          = { group = "order_path", counter = "tv_order_runtime_mark_producer_lost_total", slice = "" }
    "unknown-segment-fills"       = { group = "order_path", counter = "tv_oms_unknown_segment_fills_refused_total", slice = "" }
    "risk-fill-rejected"          = { group = "order_path", counter = "tv_risk_fill_rejected_total", slice = "" }
    "oms-fill-price-rejected"     = { group = "order_path", counter = "tv_oms_fill_price_rejected_total", slice = "" }
    "oms-order-book-full"         = { group = "order_path", counter = "tv_oms_order_book_full_total", slice = "" }
    "order-runtime-sid-refused"   = { group = "order_path", counter = "tv_order_runtime_sid_refused_total", slice = "" }
    "oms-aliases-refused"         = { group = "order_path", counter = "tv_oms_order_aliases_refused_total", slice = "" }
    "oms-correlations-refused"    = { group = "order_path", counter = "tv_oms_correlations_refused_total", slice = "" }
    # 2026-10-11 (§2.10-a): orders refused (budget tier, DH-904 retries
    # spent, unknown segment, the 805 stop-all latch) and marks refused.
    "oms-order-budget-refused"  = { group = "order_path", counter = "tv_oms_order_budget_refused_total", slice = "" }
    "oms-dh904-exhausted"       = { group = "order_path", counter = "tv_oms_dh904_exhausted_total", slice = "" }
    "oms-unknown-order-segment" = { group = "order_path", counter = "tv_oms_unknown_order_segment_refused_total", slice = "" }
    "oms-stop-all-refusals"     = { group = "order_path", counter = "tv_oms_stop_all_refusals_total", slice = "" }
    "risk-mark-rejected"        = { group = "order_path", counter = "tv_risk_mark_rejected_total", slice = "" }

    # ---- 6. a safety bound reached, or a monitor blind ---------------------
    "spot-price-store-refused" = { group = "bound_or_blind", counter = "tv_spot_price_store_refused_total", slice = "" }
    "prev-close-store-refused" = { group = "bound_or_blind", counter = "tv_prev_close_store_refused_total", slice = "" }
    # The volume-leaderboard row was removed 2026-10-22 (plan item 62) with
    # the leaderboard.
    "depth-view-dropped-refused"    = { group = "bound_or_blind", counter = "tv_depth_view_dropped_refused_total", slice = "" }
    "depth-view-held-today-refused" = { group = "bound_or_blind", counter = "tv_depth_view_held_today_refused_total", slice = "" }
    "wal-lag-tracker-refused"       = { group = "bound_or_blind", counter = "tv_wal_lag_tracker_refused_total", slice = "" }
    "spill-dir-health-check-failed" = { group = "bound_or_blind", counter = "tv_spill_dir_health_check_failed_total", slice = "" }
    "resource-monitor-probe-failed" = { group = "bound_or_blind", counter = "tv_resource_monitor_probe_failed_total", slice = "" }
    "oom-monitor-probe-failed"      = { group = "bound_or_blind", counter = "tv_oom_monitor_probe_failed_total", slice = "" }
    "ws-activity-watchdog-panicked" = { group = "bound_or_blind", counter = "tv_ws_activity_watchdog_panicked_total", slice = "" }
    # 2026-10-11 (§2.10-a): two per-instrument trackers at their cap, the
    # day high/low reset task dying, and an HTTP client that could not be
    # built (that probe or write is skipped).
    "day-ohlc-tracker-refused" = { group = "bound_or_blind", counter = "tv_day_ohlc_tracker_refused_total", slice = "" }
    "tick-gap-tracker-refused" = { group = "bound_or_blind", counter = "tv_tick_gap_tracker_refused_total", slice = "" }
    "day-ohlc-reset-failures"  = { group = "bound_or_blind", counter = "tv_day_ohlc_reset_failures_total", slice = "" }
    "http-client-build-failed" = { group = "bound_or_blind", counter = "tv_http_client_build_failed_total", slice = "" }

    # 2026-12-03 (Quote-53 Tier-2 consolidation, operator authorization):
    # Ten standalone ungated 300s counters folded from live-lane-alarms.tf (9)
    # and data-at-risk-alarms.tf (1) with zero paging coverage lost (65 -> 75
    # loss-group filters; total /tickvault/prod/metrics filters = 93 <= 95 cap).
    # The four flapping ring/rescue/WAL counters keep 1-of-3 anti-flap on
    # `market_data_refused` below (first breach still pages immediately).
    "ws-ring-full"                       = { group = "market_data_refused", counter = "tv_dhan_ws_ring_full_total", slice = "" }
    "ws-ring-bytes-full"                 = { group = "market_data_refused", counter = "tv_dhan_ws_ring_bytes_full_total", slice = "" }
    "wal-frames-not-recovered"           = { group = "market_data_refused", counter = "tv_ws_frame_wal_reinjected_dropped_total", slice = "" }
    "wal-replay-unknown-magic"           = { group = "market_data_refused", counter = "tv_wal_replay_unknown_magic_total", slice = "" }
    "offload-writer-shutdown-incomplete" = { group = "market_data_refused", counter = "tv_offload_writer_shutdown_incomplete_total", slice = "" }
    "tick-rescue-abandoned"              = { group = "market_data_refused", counter = "tv_tick_rescue_abandoned_total", slice = "" }
    "wal-spill-shutdown-incomplete"      = { group = "market_data_refused", counter = "tv_wal_spill_shutdown_incomplete_total", slice = "" }
    "dhan-contract-universe-failed"      = { group = "subscription_gap", counter = "tv_dhan_contract_universe_failed_total", slice = "" }
    "aggregator-slots-exhausted"         = { group = "bound_or_blind", counter = "tv_aggregator_slot_exhausted_total", slice = "" }
    "order-update-broadcast-drops"       = { group = "order_path", counter = "tv_order_update_broadcast_drops_total", slice = "" }
  }

  # Quote 66 (2026-12-14): packed sparse `> 0` filters over `/tickvault/<env>/metrics`.
  # - The 69 unsliced counters above pack into 7 group-scoped `||` filters (<= 14
  #   counters each, max ~640 chars << 900-char guard cap << 1,024-char AWS
  #   PutMetricFilter limit), emitting `value = "1"` on any positive delta (every
  #   loss-group alarm has threshold = 1, so Sum >= 1 pages identically and healthy
  #   hours emit zero datapoints = $0/mo custom metric spend).
  # - Packing into 7 new keys (<= 9 free slots on a 91-filter log group) guarantees
  #   a single-shot `terraform apply` peaks at 91 + 7 = 98 <= 100 AWS hard cap even
  #   if every create fires before any delete; the 14 newly added filters in other
  #   files declare `depends_on = [aws_cloudwatch_log_metric_filter.loss_group]`.
  # - The 6 label-sliced counters keep their existing keys (in-place update, 0
  #   extra slots during apply) with `> 0 && <slice>` and exact `value = "$.<counter>"`.
  # - `local.loss_group_filters` above remains the 75-counter audited source of
  #   truth; `alarmed_counters_are_seeded_guard.rs` verifies 1:1 coverage between
  #   all 75 entries and `local.loss_group_packed_filters` (exact group, `> 0`,
  #   exact `||` syntax, exact slice, and <= 900-char pattern bound).
  loss_group_packed_filters = {
    # ---- 1. market_data_refused (11 unsliced packed into 1 + 2 sliced) -----
    "market-data-refused-pack-1" = {
      group   = "market_data_refused"
      pattern = "{ $.tv_dhan_ws_close_drain_discarded_total > 0 || $.tv_feed_aux_rows_refused_total > 0 || $.tv_tick_spill_replay_lines_rejected_total > 0 || $.tv_candle_int_self_heal_refused_total > 0 || $.tv_dhan_ws_ring_full_total > 0 || $.tv_dhan_ws_ring_bytes_full_total > 0 || $.tv_ws_frame_wal_reinjected_dropped_total > 0 || $.tv_wal_replay_unknown_magic_total > 0 || $.tv_offload_writer_shutdown_incomplete_total > 0 || $.tv_tick_rescue_abandoned_total > 0 || $.tv_wal_spill_shutdown_incomplete_total > 0 }"
      value   = "1"
    }
    "depth-probe-blind" = {
      group   = "market_data_refused"
      pattern = "{ $.tv_spill_free_probe_blind_total > 0 && $.tier = \"depth\" }"
      value   = "$.tv_spill_free_probe_blind_total"
    }
    "ws-frame-refused-oversize" = {
      group   = "market_data_refused"
      pattern = "{ $.tv_dhan_ws_frame_refused_total > 0 && $.reason = \"oversize\" }"
      value   = "$.tv_dhan_ws_frame_refused_total"
    }

    # ---- 2. subscription_gap (7 unsliced packed into 1 + 3 sliced) ---------
    "subscription-gap-pack-1" = {
      group   = "subscription_gap"
      pattern = "{ $.tv_dhan_ws_subscribe_dispatch_failed_total > 0 || $.tv_dhan_ws_topup_failed_total > 0 || $.tv_dhan_ws_swap_failed_total > 0 || $.tv_dhan_ws_swap_timeout_total > 0 || $.tv_dhan_pool_budget_refused_total > 0 || $.tv_instance_lock_dial_refused_total > 0 || $.tv_dhan_contract_universe_failed_total > 0 }"
      value   = "1"
    }
    "dial-incomplete" = {
      group   = "subscription_gap"
      pattern = "{ $.tv_dhan_dial_incomplete_total > 0 && $.stage = \"spawn_skipped\" }"
      value   = "$.tv_dhan_dial_incomplete_total"
    }
    "rebalance-swaps-refused" = {
      group   = "subscription_gap"
      pattern = "{ $.tv_depth_rebalance_swaps_refused_total > 0 && ($.reason = \"no_socket\" || $.reason = \"channel_full\" || $.reason = \"channel_closed\") }"
      value   = "$.tv_depth_rebalance_swaps_refused_total"
    }
    "depth-universe-failed" = {
      group   = "subscription_gap"
      pattern = "{ $.tv_dhan_depth_universe_failed_total > 0 && $.reason = \"empty_selection\" }"
      value   = "$.tv_dhan_depth_universe_failed_total"
    }

    # ---- 3. audit_rows (13 unsliced packed into 1 + 1 sliced) --------------
    "audit-rows-pack-1" = {
      group   = "audit_rows"
      pattern = "{ $.tv_ws_event_audit_write_errors_total > 0 || $.tv_feed_gap_audit_write_errors_total > 0 || $.tv_order_update_ws_audit_dropped_total > 0 || $.tv_dhan_feed_xverify_persist_errors_total > 0 || $.tv_dhan_live_xverify_audit_rows_discarded_total > 0 || $.tv_tf_verify_audit_rows_discarded_total > 0 || $.tv_audit_spill_refused_rows_total > 0 || $.tv_audit_spill_quarantined_rows_total > 0 || $.tv_audit_spill_backlog_stuck_total > 0 || $.tv_pnl_audit_persist_errors_total > 0 || $.tv_order_leg_pnl_persist_errors_total > 0 || $.tv_order_leg_pnl_dropped_total > 0 || $.tv_order_alert_dropped_total > 0 }"
      value   = "1"
    }
    "ws-audit-dropped" = {
      group   = "audit_rows"
      pattern = "{ $.tv_ws_event_audit_dropped_total > 0 && $.reason != \"live_feed_forward\" }"
      value   = "$.tv_ws_event_audit_dropped_total"
    }

    # ---- 4. durability_sync (6 unsliced packed into 1) ---------------------
    "durability-sync-pack-1" = {
      group   = "durability_sync"
      pattern = "{ $.tv_wal_fsync_errors_total > 0 || $.tv_seal_spill_sync_failed_total > 0 || $.tv_seal_unwritten_mark_errors_total > 0 || $.tv_wal_deferred_depth_persist_failed_total > 0 || $.tv_wal_applied_watermark_persist_failed_total > 0 || $.tv_seal_dlq_sync_failed_total > 0 }"
      value   = "1"
    }

    # ---- 5. order_path (18 unsliced packed into 2) -------------------------
    "order-path-pack-1" = {
      group   = "order_path"
      pattern = "{ $.tv_order_update_frames_dropped_total > 0 || $.tv_order_update_hollow_decode_total > 0 || $.tv_order_update_receiver_lagged_total > 0 || $.tv_mark_forward_dropped_total > 0 || $.tv_order_runtime_mark_producer_lost_total > 0 || $.tv_oms_unknown_segment_fills_refused_total > 0 || $.tv_risk_fill_rejected_total > 0 || $.tv_oms_fill_price_rejected_total > 0 || $.tv_oms_order_book_full_total > 0 }"
      value   = "1"
    }
    "order-path-pack-2" = {
      group   = "order_path"
      pattern = "{ $.tv_order_runtime_sid_refused_total > 0 || $.tv_oms_order_aliases_refused_total > 0 || $.tv_oms_correlations_refused_total > 0 || $.tv_oms_order_budget_refused_total > 0 || $.tv_oms_dh904_exhausted_total > 0 || $.tv_oms_unknown_order_segment_refused_total > 0 || $.tv_oms_stop_all_refusals_total > 0 || $.tv_risk_mark_rejected_total > 0 || $.tv_order_update_broadcast_drops_total > 0 }"
      value   = "1"
    }

    # ---- 6. bound_or_blind (14 unsliced packed into 1) ---------------------
    "bound-or-blind-pack-1" = {
      group   = "bound_or_blind"
      pattern = "{ $.tv_spot_price_store_refused_total > 0 || $.tv_prev_close_store_refused_total > 0 || $.tv_depth_view_dropped_refused_total > 0 || $.tv_depth_view_held_today_refused_total > 0 || $.tv_wal_lag_tracker_refused_total > 0 || $.tv_spill_dir_health_check_failed_total > 0 || $.tv_resource_monitor_probe_failed_total > 0 || $.tv_oom_monitor_probe_failed_total > 0 || $.tv_ws_activity_watchdog_panicked_total > 0 || $.tv_day_ohlc_tracker_refused_total > 0 || $.tv_tick_gap_tracker_refused_total > 0 || $.tv_day_ohlc_reset_failures_total > 0 || $.tv_http_client_build_failed_total > 0 || $.tv_aggregator_slot_exhausted_total > 0 }"
      value   = "1"
    }
  }
}

resource "aws_cloudwatch_log_metric_filter" "loss_group" {
  for_each = local.loss_group_packed_filters

  name = "tv-${var.environment}-loss-${each.key}"
  # Agent-created group, referenced by name (metrics-log-metric-filters.tf
  # precedent; adopted into terraform by log-retention.tf).
  log_group_name = "/tickvault/${var.environment}/metrics"
  pattern        = each.value.pattern
  metric_transformation {
    # DERIVED group name tv_loss_<group>_total (see header). The six alarms
    # below name the same six metrics literally; the seeding guard checks the
    # two agree (the_loss_group_alarms_read_the_metrics_the_filters_write).
    name      = "tv_loss_${each.value.group}_total"
    namespace = local.app_namespace
    value     = each.value.value
    dimensions = {
      host = "$.host"
    }
    # No default_value: that knob emits datapoints for NON-matching events.
  }
}

# ---------------------------------------------------------------------------
# 1. MARKET DATA REFUSED
# ---------------------------------------------------------------------------
resource "aws_cloudwatch_metric_alarm" "market_data_refused" {
  alarm_name        = "tv-${var.environment}-market-data-refused"
  alarm_description = "RECEIVED MARKET DATA WAS REFUSED, SET ASIDE OR DISCARDED. Sums refused/quarantined market-data counters plus folded ring-full, WAL replay/unknown-magic, rescue-abandoned, and shutdown-incomplete counters. DO: (1) grep /tickvault/<env>/app for STORAGE-GAP-01/03, TICK-SPILL-01, STAGE-C.2b, or unknown WAL magic. (2) On unknown WAL magic: STOP rolling back and DO NOT clear /opt/tickvault/data/ws_wal. (3) Check QuestDB health, df -h /data, and re-ingest data/spill/quarantine/*.rejected-lines once fixed. Authority: noise-lock section 2.10 + Quote-53."
  # 1-of-3 (M-of-N): first breach still pages immediately with zero delay, while
  # preserving the 2026-08-28 anti-flap storm lock for folded ring/rescue/WAL
  # counters across interleaved zero windows.
  comparison_operator = "GreaterThanOrEqualToThreshold"
  threshold           = 1
  evaluation_periods  = 3
  datapoints_to_alarm = 1
  metric_name         = "tv_loss_market_data_refused_total"
  namespace           = local.app_namespace
  period              = 300
  statistic           = "Sum"
  dimensions          = local.app_dimensions
  treat_missing_data  = "notBreaching"
  alarm_actions       = local.app_alarm_actions
  ok_actions          = []
}

# ---------------------------------------------------------------------------
# 2. SUBSCRIPTION COVERAGE LOST
# ---------------------------------------------------------------------------
resource "aws_cloudwatch_metric_alarm" "subscription_coverage_lost" {
  alarm_name          = "tv-${var.environment}-subscription-coverage-lost"
  alarm_description   = "SOME PLANNED CONTRACTS ARE GETTING NO DATA. Sums ten counters: planned sockets the dial never spawned, subscribe dispatches that stopped part-way, top-up subscribes that failed, depth swaps that failed or timed out, decided depth swaps that never reached a socket, a depth selection that came back empty, a socket the connection budget refused, a redial refused because this server lost its single-instance lock, and contract universe fetch/build failures. DO: (1) grep /tickvault/<env>/app for WS-GAP-02 and WS-GAP-03 lines; they name the socket, endpoint and how many instruments are uncovered. (2) if a socket is short and no 805 was reported, restart the lane in a quiet window. Authority: dhan-rest-only-noise-lock-2026-07-14.md section 2.10."
  comparison_operator = "GreaterThanOrEqualToThreshold"
  threshold           = 1
  evaluation_periods  = 1
  datapoints_to_alarm = 1
  metric_name         = "tv_loss_subscription_gap_total"
  namespace           = local.app_namespace
  period              = 300
  statistic           = "Sum"
  dimensions          = local.app_dimensions
  treat_missing_data  = "notBreaching"
  alarm_actions       = local.app_alarm_actions
  ok_actions          = []
}

# ---------------------------------------------------------------------------
# 3. AUDIT ROWS LOST
# ---------------------------------------------------------------------------
resource "aws_cloudwatch_metric_alarm" "audit_rows_lost" {
  alarm_name          = "tv-${var.environment}-audit-rows-lost"
  alarm_description   = "AUDIT HISTORY ROWS WERE LOST. Sums fourteen counters: socket-lifecycle and feed-gap audit rows that failed to write, audit rows dropped at a full channel, cross-verification and timeframe-check audit rows discarded, audit rows the disk spill refused or quarantined, audit rows kept on this disk for over 30 minutes because the database does not take them (not lost), P&L and order-leg rows that failed to write or were dropped, and order-side events dropped at a full channel. DO: (1) grep /tickvault/<env>/app for AUDIT-WS-01, AUDIT-06, STORAGE-GAP-03 and ORDER-PNL-01 lines; they name the table. (2) check QuestDB health and ls data/audit-spill/quarantine. (3) record the window as an audit gap. Authority: dhan-rest-only-noise-lock-2026-07-14.md section 2.10."
  comparison_operator = "GreaterThanOrEqualToThreshold"
  threshold           = 1
  evaluation_periods  = 1
  datapoints_to_alarm = 1
  metric_name         = "tv_loss_audit_rows_total"
  namespace           = local.app_namespace
  period              = 300
  statistic           = "Sum"
  dimensions          = local.app_dimensions
  treat_missing_data  = "notBreaching"
  alarm_actions       = local.app_alarm_actions
  ok_actions          = []
}

# ---------------------------------------------------------------------------
# 4. DURABILITY SYNC FAILING — 2 of 3 periods
# ---------------------------------------------------------------------------
# A sync is retried on the next attempt, so one transient device error is not
# the page; a device that keeps failing is.
resource "aws_cloudwatch_metric_alarm" "durability_sync_failing" {
  alarm_name          = "tv-${var.environment}-durability-sync-failing"
  alarm_description   = "THE SERVER COULD NOT CONFIRM SAVED DATA TO DISK. Sums six counters: frame log syncs that failed, candle spill and dead-letter file syncs that failed, crash-marker writes that failed, and the deferred-depth marks and applied-watermark files that could not be saved. A power cut now could lose the newest data. DO: (1) check the disk: dmesg for I/O errors, df -h /data, the EBS volume status. (2) grep /tickvault/<env>/app for WS-SPILL-01 and AGGREGATOR-SEAL-01 lines. Authority: dhan-rest-only-noise-lock-2026-07-14.md section 2.10."
  comparison_operator = "GreaterThanOrEqualToThreshold"
  threshold           = 1
  evaluation_periods  = 3
  datapoints_to_alarm = 2
  metric_name         = "tv_loss_durability_sync_total"
  namespace           = local.app_namespace
  period              = 300
  statistic           = "Sum"
  dimensions          = local.app_dimensions
  treat_missing_data  = "notBreaching"
  alarm_actions       = local.app_alarm_actions
  ok_actions          = []
}

# ---------------------------------------------------------------------------
# 5. ORDER PATH DROPPED
# ---------------------------------------------------------------------------
resource "aws_cloudwatch_metric_alarm" "order_path_dropped" {
  alarm_name          = "tv-${var.environment}-order-path-dropped"
  alarm_description   = "AN ORDER UPDATE, FILL OR PRICE FOR THE ORDER SYSTEM WAS DROPPED OR REFUSED. Sums eighteen counters: order-update frames dropped, decoded hollow or broadcast-dropped, order updates skipped by a lagging receiver, prices dropped, refused as invalid or their producer lost, fills refused (unknown segment, bad price, risk engine), orders, aliases, correlations or instruments refused at a size limit, and orders refused by the order budget, after DH-904 retries ran out, for an unknown segment or during the 805 stop-all pause. DO: (1) reconcile the named orders against the Dhan order book. (2) grep /tickvault/<env>/app for ORDER-EVT-02, OMS-GAP and RISK-GAP lines. Paper mode today. Authority: dhan-rest-only-noise-lock-2026-07-14.md section 2.10."
  comparison_operator = "GreaterThanOrEqualToThreshold"
  threshold           = 1
  evaluation_periods  = 1
  datapoints_to_alarm = 1
  metric_name         = "tv_loss_order_path_total"
  namespace           = local.app_namespace
  period              = 300
  statistic           = "Sum"
  dimensions          = local.app_dimensions
  treat_missing_data  = "notBreaching"
  alarm_actions       = local.app_alarm_actions
  ok_actions          = []
}

# ---------------------------------------------------------------------------
# 6. A SAFETY BOUND REACHED, OR A MONITOR BLIND
# ---------------------------------------------------------------------------
resource "aws_cloudwatch_metric_alarm" "safety_bound_or_monitor_blind" {
  alarm_name          = "tv-${var.environment}-safety-bound-or-monitor-blind"
  alarm_description   = "A FIXED-SIZE TABLE IS FULL OR A HEALTH CHECK IS BLIND. Sums fourteen counters: spot-price, previous-close, day high/low, tick-gap and aggregator-slot entries refused at their caps, depth-view tracking refused at its cap, the WAL lag tracker full, the spill-disk, memory and OOM probes failing, the order-update activity watchdog panicking, the day high/low reset task dying, and an HTTP client that could not be built. DO: read the log line naming the table or probe in /tickvault/<env>/app. A cap hit means the universe outgrew it; a failing probe means that monitor is not watching. Authority: dhan-rest-only-noise-lock-2026-07-14.md section 2.10."
  comparison_operator = "GreaterThanOrEqualToThreshold"
  threshold           = 1
  evaluation_periods  = 1
  datapoints_to_alarm = 1
  metric_name         = "tv_loss_bound_or_blind_total"
  namespace           = local.app_namespace
  period              = 300
  statistic           = "Sum"
  dimensions          = local.app_dimensions
  treat_missing_data  = "notBreaching"
  alarm_actions       = local.app_alarm_actions
  ok_actions          = []
}
