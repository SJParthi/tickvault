# =============================================================================
# Error-code log-filter alarms — the error! -> page route, RESTORED 2026-07-06
# =============================================================================
# THE GAP THIS CLOSES (zero-page incident, 2026-07-06):
#   The CloudWatch-only migration (#O1/#O2/#O3) retired the
#   Loki -> Alertmanager -> Telegram route with NO replacement, so an `error!`
#   reached only the log sinks. On 2026-07-06 the 12:00 IST REST-CANARY-01
#   probe failure produced ZERO pages. These 11 log metric filters + alarms
#   (8 on 2026-07-06; +AGGREGATOR-DROP-01 on 2026-07-09; +WAL-SUSPEND-01 on
#   2026-07-10; -REST-CANARY-01 retired + CROSS-VERIFY-1M-01/-02 +
#   TICK-CONSERVE-01 added, then the two CROSS-VERIFY-1M entries RETIRED
#   the same day by PR-C3 with their emit module, + the 5 REST-audit
#   entries, all on 2026-07-14; -WS-GAP-07 on 2026-07-13 (PR-C2, #1522);
#   -FEED-STALL-01 on 2026-07-15 (#1581); -WS-REINJECT-01 on 2026-07-17;
#   -TICK-CONSERVE-01 on 2026-07-18) on
#   the /tickvault/<env>/app log group (the errors.jsonl stream) restore the
#   route: error! -> errors.jsonl -> CloudWatch Logs -> filter -> tv_errcode_*
#   metric -> alarm (<=5 min) -> SNS tv-alerts -> Telegram webhook Lambda.
#
# CODES WITH NO ALARM (2026-10-12, deep audit OBS-7): most error codes have
#   no filter here ON PURPOSE (the Dhan noise lock keeps the page set small).
#   That is now a recorded decision: crates/common/tests/
#   error_code_paging_decision_guard.rs fails the build when a code is
#   neither referenced by terraform nor listed as log-only. The non-paging
#   way to see the log-only codes is the logs MCP tool list_novel_signatures.
#   A digest page for them needs a dated noise-lock row first.
#
# HONEST ALARM COUNT: this file takes the REAL total from 33 -> 41 alarms
# (45 with the reconnect-storm + feed-stall-restarts [pager retired
# 2026-07-15 with the Groww live feed] + readiness-lambda-errors
# + market-hours-gate-errors alarms landing in the same PR). Overage above the
# 10 free-tier alarms moves $2.30 -> $3.50/mo. The rule-file "10 alarms free
# tier" claims were already stale pre-PR. (2026-07-09: +2 more alarms —
# errcode-aggregator-drop-01 here + seal-writer-dropped in seal-drop-alarm.tf,
# ~+$0.20/mo.) (+3 (order-side-alarms.tf, 2026-07-14): orders-placed-storm +
# daily-loss-breach + order-fill-lag-high (disarmed), ~+$0.30/mo — see
# aws-budget.md COST NOTE 2026-07-14.)
#
# DIMENSIONLESS BY DESIGN: errors.jsonl events carry NO `host` field (the host
# label is added by the Prometheus scrape, not the tracing layer), and metric
# filter transformations can only EXTRACT dimensions from event JSON — they
# cannot emit constant dimensions. So the tv_errcode_* metrics and their
# alarms are dimensionless; the filter and alarm match each other exactly.
#
# NO default_value ANYWHERE: a default_value emits a datapoint for every
# NON-matching event in the group, making every metric always-billed. Sparse
# metrics (billed only in hours a code fires) + treat_missing_data=notBreaching
# is correct and near-free.
#
# ADDING A FUTURE PAGED CODE = ONE map entry below (filter + alarm generated).
#
# 2026-07-09 UPDATE: +1 entry (AGGREGATOR-DROP-01) -> 9 filters + 9 alarms.
# The 2026-07-09 audit confirmed the Severity::Critical sealed-candle-drop
# code (the ONLY silent-data-loss path for sealed candles) paged nobody.
# Companion counter-side pager: seal-drop-alarm.tf.
#
# 2026-07-10 UPDATE (W2 PR#6): +1 entry (WAL-SUSPEND-01) -> 10 filters +
# 10 alarms (~+$0.10/mo). Audit follow-up row 10: a WAL-suspended QuestDB
# table silently stopped applying ILP-ACKed writes with zero signal — the
# new 60s wal_tables() probe pages it here.
#
# 2026-07-14 UPDATE (operator Dhan noise lock): -1 entry (REST-CANARY-01
# retired with the canary module) -> 9 filters + 9 alarms (~-$0.10/mo).
#
# 2026-07-14 UPDATE (automation-gaps PR-3): +3 entries (CROSS-VERIFY-1M-01,
# CROSS-VERIFY-1M-02, TICK-CONSERVE-01) -> 12 filters + 12 alarms
# (~+$0.30/mo). The 2026-07-10 automation audit found all three High
# post-market audit codes emitted error! but were log-sink-only — a 15:31
# IST OHLCV mismatch / degraded cross-verify run and a 15:40 IST
# tick-conservation residual paged NOBODY.
#
# 2026-07-14 UPDATE (PR-C3 — Dhan instrument-chain deletion, operator
# retirement directive 2026-07-13): -2 entries (CROSS-VERIFY-1M-01 +
# CROSS-VERIFY-1M-02, ~-$0.20/mo) -> the two same-day automation-gaps
# entries retired WITH their emit module `cross_verify_1m_boot.rs` (the
# 15:31 IST Dhan live-vs-historical cross-verify has no live side to
# compare — cross-verify-1m-error-codes.md retirement banner). Final
# same-day total: 15 filters + 15 alarms. TICK-CONSERVE-01 stays (the
# 15:40 conservation audit survives).
#
# 2026-07-17 UPDATE (dead live-WS sweep stage 1): -1 entry (WS-REINJECT-01,
# ~-$0.10/mo) -> its ONLY emit site (crates/app/src/wal_reinject.rs,
# retained un-consumed since PR-C2 "pending the Phase C module cleanup")
# was deleted in that cleanup — a filter with no possible emit site is a
# dead filter per the paging drift guard. New total: 14 filters + 14
# alarms. FEED-STALL-01's earlier retirement pattern followed.
#
# 2026-07-18 UPDATE (tick-conservation retirement — dead-WS sweep
# follow-up): -1 entry (TICK-CONSERVE-01, ~-$0.10/mo) -> its ONLY emit
# site (crates/app/src/tick_conservation_boot.rs, the 15:40 IST
# reconciler's Leak arm) was deleted with the audit modules — every audit
# input died with the dead tick chain in the stage-2 sweep #1631 (no live
# WAL frame writer, no processor outcome counters, nothing writes
# `ticks`), so every run could only record `partial` and the filter could
# never match again (a filter with no possible emit site is a dead filter
# per the paging drift guard — the ws-reinject-01 / feed-stall-01
# precedent). The `tick_conservation_audit` QuestDB TABLE is retained
# (SEBI 5y, never dropped). New total: 11 filters + 11 alarms —
# mechanically RECOUNTED against the live error_code_alerts map at the
# 2026-07-18 merge of origin/main: the prior running-total chain had
# drifted +2 because the -WS-GAP-07 (PR-C2 #1522, 2026-07-13) and
# -FEED-STALL-01 (#1581, 2026-07-15) retirements decremented the map
# without updating this chain (PR-C3's "15" and ws-reinject's "14"
# inherited the drift; actual counts were 14 and 12).
#
# 2026-07-14 UPDATE (REST-pipeline adversarial audit, GAP-01 + GAP-03 —
# docs/audits/2026-07-14-rest-pipeline-adversarial-audit.md): +5 entries ->
# 17 filters + 17 alarms (~+$0.50/mo; on top of the same-day REST-CANARY-01
# retirement and the automation-gaps +3 above; 15 + 15 after the same-day
# PR-C3 cross-verify retirement).
#
#   MEASURED 2026-09-17 — the running-total chain above is the AUDIT TRAIL of
#   what each dated change added or retired, and it is kept for that. It is NOT
#   the current shape, and has not been since 2026-09-16. Counted in the file
#   rather than carried forward: 4 standalone `aws_cloudwatch_log_metric_filter`
#   resources, 2 standalone `aws_cloudwatch_metric_alarm` resources (hot_path_02
#   alarm folded into the `errcode-data-loss` family alarm on 2026-12-14 under
#   Quote 66; its filter stays), and 20 live
#   `error_code_alerts` map entries (5 filters, 4 alarms and 22 entries until
#   2026-11-11, when the operator Quote 53 alarm review,
#   docs/audits/2026-11-alarm-review.md, removed the preopen-ready pair and
#   four map entries; stream-silent and its two schema filters were removed in
#   its first draft and put back after review, noise-lock §2.3s;
#   was 18 on 2026-09-17; +3 on 2026-09-24,
#   when the three `ws-gap-03-xverify-*` verdicts came back with the restored
#   1-minute cross-verification — noise-lock §2.5; +1 on 2026-09-27,
#   `aggregator-stall-01`, audit PR40d — noise-lock §2.7; +1 on 2026-10-02,
#   `hot-path-stall-01`, noise-lock §2.8; -1 on 2026-10-22, the depth
#   swap-emptied entry, Quote 37 alarm review — noise-lock §2.14; +1 on
#   2026-11-12, `clock-skew-01`, Quote 57 — noise-lock §2.22; +1 on
#   2026-11-21, `dhan-feed-time-01`, owner cards 2026-11-20 — noise-lock
#   §2.24). Re-count with:
#     grep -c '^resource "aws_cloudwatch_log_metric_filter"' <this file>
#     grep -c '^resource "aws_cloudwatch_metric_alarm"'      <this file>
#   A count in a comment is a claim, and a claim carries a date — this repo has
#   now recorded four constraints that expired while still being quoted, so the
#   command is written down beside the number.
#
# The audit's single biggest systemic
# weakness: REST-leg paging was app-emitted Telegram ONLY — a dead app
# notifier (or Telegram bot) silenced AUTH-GAP-05 + SPOT1M/CHAIN entirely.
# SCOPED sub-filters (a 2026-07-14 extension of the pinned coded shape —
# error_code_paging_filter_drift_guard.rs accepts one extra $.field clause):
#   - auth-gap-05-remint-failed matches ONLY the mint-FAILURE arm (the
#     $.cooldown_skip bool field exists only on that emission; IS FALSE
#     additionally excludes the same-day noise-lock H3 mint-cooldown-skip
#     lines, which are non-terminal) — the trigger arm fires on every
#     forced re-mint INCLUDING successful self-heals, and the operator
#     ruled those pages noise ("silent-when-healing,
#     loud-only-when-unobtainable").
#   - ⚠ RETIRED 2026-09-16, annotated 2026-09-17 — the four bullets below
#     describe filters that NO LONGER EXIST. They are `spot1m-01-escalation`,
#     `chain-02-escalation`, `chain-04-warmup` and `chain-01`, deleted with the
#     per-minute Dhan REST legs under the operator's sockets-only directive; the
#     full tombstone with its reasoning sits beside the map entries below, and a
#     grep for any of the four names returns ZERO in this file.
#
#     The text is KEPT rather than deleted because it is the only record of WHY
#     the scoped-sub-filter shape exists at all, and that shape is still LIVE for
#     `auth-gap-05-remint-failed` one bullet above — the drift guard
#     (error_code_paging_filter_drift_guard.rs) accepts exactly one extra
#     $.field clause, and this is where that allowance is justified. Deleting
#     the paragraph would leave the surviving exception unexplained.
#
#     Read every verb below in the PAST tense:
#
#     - spot1m-01-escalation / chain-02-escalation matched ONLY the
#       once-per-episode stage="escalation" edge lines — the per-minute
#       stage="minute_failed" lines were sub-edge by design (the 3-minute
#       escalation edge was the page; a plain code filter would have over-paged
#       every failed minute).
#     - chain-04-warmup matched ONLY the down-for-the-day stage="warmup"
#       arm — the probe_* / warmup_no_token stages were log-only-by-design
#       respawn-retry arms (rest-1m-pipeline-error-codes.md §2e).
#     - chain-01 was a plain coded filter (both its stages — warmup +
#       mid_session — were once-per-episode page-worthy).
#
# 2026-09-02 UPDATE (second-sweep finding 5 — dhan-rest-only-noise-lock
# section 2.3p): +1 entry (RESOURCE-02, ~+$0.10/mo). The process's own memory
# early warning was log-sink-only, and until the same change it could not
# even reach its threshold: the systemd unit set no memory directive, the
# cgroup reported `max`, and the resolver fell back to MemTotal (~31 GiB), so
# its 80% line sat above anything the kernel would tolerate. The unit now
# sets MemoryHigh=20G (raised from 15G; see the unit file) (a throttle, never a kill) and OOMScoreAdjust=-900,
# so the page and the throttle share one real ceiling. Coded filter, eval
# 3 / dta 1, ok_recovery = true: a repeat-emitter whose OK genuinely tracks
# the RSS falling back under the line.
# =============================================================================

locals {
  # eval/dta 3/1: identical first-page latency to 1/1, but holds ALARM across
  # <=15-min repeat gaps (2026-07-06 DH-901 shape: 2 messages per episode --
  # one ALARM + one OK -- instead of ~32 flapping pairs).
  #
  # ok_recovery (round-1 review fix, 2026-07-06; widened round-4): for
  # repeat-emitters (DH-901 every 15 min, WS-GAP-07 storms, the FEED-STALL-01
  # storm detector) the eval-3/dta-1 OK transition genuinely tracks recovery
  # (the code stopped firing) -> ok_actions ON. For ONE-SHOT / DISCRETE
  # emitters the same sparse-metric + notBreaching mechanics AUTO-transition
  # to OK ~15 min after the single datapoint ages out of the lookback -- and
  # the telegram-webhook Lambda forwards OK states as a green "recovered"
  # page -- while the underlying condition still persists (a Rule-11
  # false-recovery). ok_recovery = false suppresses that misleading OK for:
  #   (rest-canary-01 was in this list until its 2026-07-14 retirement
  #   with the canary module - operator Dhan noise lock.)
  #   (ws-reinject-01 was in this list until its 2026-07-17 retirement
  #   with the wal_reinject module - dead live-WS sweep stage 1.)
  #   - proc-01: a discrete kernel OOM-kill event; the memory pressure that
  #     caused it is not fixed by the episode aging out.
  #   - dh-906: a discrete per-order reject; OK = aged out, never "orders
  #     working again".
  #   (tick-conserve-01 was in this list from 2026-07-14 until its
  #   2026-07-18 retirement with the tick-conservation audit modules —
  #   dead-WS sweep follow-up; see the header note. Its two same-day
  #   siblings cross-verify-1m-01/-02 had already retired in PR-C3.)
  # auth-gap-04 stays ok_recovery = true with a stated ambiguity (round-4):
  # its emit site returns Err from the boot mint path, systemd Restart=always
  # re-boots and re-emits roughly every failing boot cycle (each cycle spans
  # TOTP_MAX_RETRIES x 30s windows) -- a repeat-emitter whose OK ~= "stopped
  # firing" (secret reconciled, or the unit stopped). Caveat: if systemd's
  # StartLimitBurst (5/3600s since 2026-09-03; was 8/600s) ever halts the
  # restart loop while the secret is still wrong, emissions stop and the OK
  # would be an aged-out false recovery.
  #
  # ⚠ THAT RESIDUAL GOT LARGER on 2026-09-03 and the caveat text had not
  # moved with it. At 8/600s the trip point was 600/8 = 75s, and a failing
  # TOTP boot cycle spans TOTP_MAX_RETRIES x 30s -- well above it -- so the
  # limit essentially NEVER halted this loop and the false-recovery case was
  # close to theoretical. At 5/3600s the trip point is 720s, which a failing
  # boot cycle CAN reach, so the halt is now a normal outcome rather than an
  # unlikely one. Kept ON, because the alarm firing at all is the signal that
  # matters; the OK is what must be read with the caveat, and the caveat is
  # now the common case. The desc below tells the operator to verify the app
  # is up before treating an OK as recovery, which is the right instruction
  # under either pair.
  # rest-canary-01 entry RETIRED 2026-07-14 with the REST canary module
  # (operator Dhan noise lock - dhan-rest-only-noise-lock-2026-07-14.md):
  # the retained spot-1m + option-chain legs self-detect a dead Dhan REST
  # surface within ~3-4 min via their own escalation edges.
  error_code_alerts = {
    "dh-901" = {
      group       = "recoverable"
      pattern     = "{ $.code = \"DH-901\" && $.level = \"ERROR\" }"
      period      = 300
      threshold   = 1
      eval        = 3
      dta         = 1
      ok_recovery = true
      desc        = "DH-901: Dhan auth failing - token invalid/expired or profile checks failing. Check tv_token_remaining_seconds + SSM TOTP secret. Runbook: .claude/rules/dhan/annexure-enums.md rule 11 + wave-4-error-codes.md"
    }
    # DH-906 is a plain TERM filter, not a coded JSON filter: zero coded emit
    # sites exist in the codebase (verified 2026-07-06 - tests, one doc
    # comment, one cfg(test) counter only). At runtime the literal arrives
    # only inside Dhan's response text via OmsError free text, in an unknown
    # field at an unknown level - the delimiter-based term filter matches both
    # streams at all levels. Honest boundary: an UNLOGGED reject is invisible;
    # dormant while dry_run=true. Flagged follow-up (NOT this PR): a 3-line
    # error!(code = ErrorCode::Dh906OrderError.code_str(), ...) at the
    # OmsError classification site converts this to a coded filter.
    # "dh-906" REMOVED 2026-11-11 (operator Quote 53, alarm review
    # docs/audits/2026-11-alarm-review.md): its filter and alarm go together.
    "auth-gap-04" = {
      group       = "recoverable"
      pattern     = "{ $.code = \"AUTH-GAP-04\" && $.level = \"ERROR\" }"
      period      = 300
      threshold   = 1
      eval        = 3
      dta         = 1
      ok_recovery = true # round-4 documented ambiguity: repeat-emits per failing boot cycle under systemd Restart=always, so OK ~= stopped firing; if StartLimitBurst (5/3600s since 2026-09-03) halts the loop, the OK would be aged-out - now the COMMON case, not a remote one (see locals header)
      desc        = "AUTH-GAP-04: TOTP secret likely rotated externally - auth is DEAD until the SSM totp-secret is reconciled with dhan.co. CAVEAT on the recovered/OK page: it is trustworthy while the systemd restart loop keeps re-emitting; if systemd's StartLimitBurst halted the unit, the OK only means emissions stopped - verify the app is actually up before treating it as recovery. Runbook: .claude/rules/project/wave-4-error-codes.md"
    }
    # RETIRED (PR-C2, 2026-07-13 — Dhan live-WS lane deletion): the
    # "ws-gap-07" entry — its ONLY error!-level emit site (the main-feed
    # frame-channel Closed arm in crates/core/src/websocket/connection.rs)
    # was deleted with the lane, so the filter could never match again
    # (dead paging filter). The WsGap07 variant retirement is Phase C
    # variant cleanup.
    # RETIRED (2026-07-15 — Groww live-feed retirement): the "feed-stall-01"
    # entry — its ONLY ERROR-level emit site (the sidecar stall watchdog's
    # storm escalation in the deleted groww_sidecar_supervisor.rs) died with
    # the Groww live feed, so the filter could never match again (dead
    # paging filter; the ws-gap-07 precedent above). The companion
    # >=3-restarts-per-15-min counter pager was deleted whole in the same PR
    # (feed-stall-restart-alarm.tf). Variant retirement is the post-C4 sweep.
    # RETIRED (2026-07-17 — dead live-WS sweep stage 1): the "ws-reinject-01"
    # entry — its ONLY emit site (crates/app/src/wal_reinject.rs, retained
    # un-consumed since PR-C2 "pending the Phase C module cleanup") was
    # deleted in that cleanup, so the filter could never match again (dead
    # paging filter; the ws-gap-07 / feed-stall-01 precedent above). The
    # WsReinject01Aborted variant retirement is the post-sibling-merge
    # variant sweep.
    "proc-01" = {
      group       = "proc_01"
      pattern     = "{ $.code = \"PROC-01\" && $.level = \"ERROR\" }"
      period      = 300
      threshold   = 1
      eval        = 3
      dta         = 1
      ok_recovery = false # round-4: discrete OOM-kill event - auto-OK means the episode aged out, not that the memory pressure is resolved (Rule-11 false-recovery)
      desc        = "PROC-01: kernel OOM kill detected in this cgroup (Severity Critical). NO recovered/OK page: an OOM kill is a discrete event, so the auto-OK ~15 min later only means the episode aged out - the leak/pressure behind it is not thereby fixed; watch tv_process_rss_bytes + host memory alarms for the real recovery. Runbook: .claude/rules/project/wave-4-error-codes.md"
    }
    # ADDED 2026-09-02 (second-sweep finding 5; noise-lock section 2.3p).
    # RESOURCE-02 is the process's OWN memory early warning — the one signal
    # meant to fire BEFORE the OOM killer — and it was log-sink-only. Worse,
    # it was unreachable: the systemd unit set no memory directive, so the
    # cgroup reported `max`, the resolver fell back to MemTotal (~31 GiB), and
    # 80% of the whole machine is a line the kernel acts before. The unit now
    # carries MemoryHigh=20G (a THROTTLE — deliberately no MemoryMax, which
    # would turn a spike into a kill of the only tick-capture process) and
    # OOMScoreAdjust=-900 (killed AFTER QuestDB, whose loss the spill tier
    # absorbs). This alarm is the page that pairs with that throttle.
    #
    # Two emit sites share the code: resource_monitor.rs (the RSS-vs-ceiling
    # arm, the intended one) and subsystem_memory.rs (the sampler-died
    # respawn arm). Both are genuine memory-observability failures and both
    # warrant the same triage, so a plain coded filter is correct here.
    #
    # ok_recovery = true: the monitor re-evaluates every cycle and re-emits
    # while RSS stays over the line, so an OK genuinely means the RSS fell
    # back under it (or the operator restarted the app) — the DH-901 shape,
    # not the discrete-event proc-01 shape.
    # "resource-02" REMOVED 2026-11-11 (operator Quote 53, alarm review
    # docs/audits/2026-11-alarm-review.md): its filter and alarm go together.
    # AGGREGATOR-DROP-01 (added 2026-07-09 — audit finding): the ONLY
    # silent-data-loss path for a sealed candle (ring + spill + DLQ all
    # failed), Severity::Critical, previously paged NOBODY. Emit site:
    # crates/storage/src/seal_writer_loop.rs::record_cycle_observability —
    # error!(code = ErrorCode::AggregatorDrop01.code_str(), dropped = N)
    # fires once per drain cycle with a non-zero truly-dropped count, so a
    # persistent catastrophic host state repeat-emits per cycle and
    # eval-3/dta-1 holds ALARM across <=15-min gaps. ok_recovery = false:
    # a drop is a discrete PERMANENT data-loss event (the dropped seals are
    # gone from the durable chain) — the auto-OK ~15 min after the episode
    # ages out can never mean "the candles came back" (Rule-11
    # false-recovery; the PROC-01 precedent). The counter-side pager on
    # tv_seal_writer_drain_total{kind="dropped"} lives in seal-drop-alarm.tf.
    #
    # ⚠ DESCRIPTION CORRECTED 2026-08-25 — the code has THREE emit sites, not
    # one, and the old description named only the first. Two of them are the
    # sealed-candle family this entry was written for
    # (seal_writer_loop.rs::record_cycle_observability, the consumer side; and
    # seal_loss_alarm.rs::record_lost_seal, the producer side added 2026-08-19
    # for the case where the writer never spawned and the drain counter reads a
    # flat healthy zero). The THIRD is a different failure entirely:
    # dhan_feed_stack.rs's 30-second silence-timer arm reports the per-window
    # DELTAS of aggregator TICK REFUSALS under the same code. An operator paged
    # by that arm was being handed a runbook about ring/spill/DLQ and disk
    # space, for an incident about packet sanity checks and instrument-slot
    # exhaustion. The threshold, period and eval are deliberately UNCHANGED —
    # only the text an operator reads at 2am.
    #
    # That arm also EXCLUDES the by-design `out_of_session` refusal reason at
    # the emit site, which is why the raw counter
    # tv_dhan_feed_ingest_refused_total is deliberately NOT alarmed on the
    # metric side: EMF folds its `reason` label by summing, so a metric alarm
    # would page on normal pre-open traffic. Recorded in full in
    # loss-and-retention-alarms.tf.
    "aggregator-drop-01" = {
      group       = "data_loss"
      pattern     = "{ $.code = \"AGGREGATOR-DROP-01\" && $.level = \"ERROR\" }"
      period      = 300
      threshold   = 1
      eval        = 3
      dta         = 1
      ok_recovery = false # 2026-07-09: discrete permanent data loss - the dropped sealed candles do not come back when the episode ages out (Rule-11 false-recovery; PROC-01 precedent)
      desc        = "AGGREGATOR-DROP-01 = permanent sealed-candle loss; read source and fields. (a) security_id/timeframe/cause: ring, spill and DLQ all failed (throttled). Check df -h /data, data/spill/, data/dlq/. (b) refused_price/refused_timestamp/refused_slot_exhausted, every 30s: ticks never folded into a candle. (c) source=crash_unwritten, at boot: the last process died holding seals_unwritten; find why. (d) source=seal_unrecovered: boot drain or replay gave up on seals (undecodable, refused); bytes in data/spill/archive/ for 7 days. (e) source=spill_retention: seal files over 7 days old were deleted unreplayed. (f) source=slot_exhausted: slot table full, same refusal as (b); raise AGGREGATOR_MAX_SLOTS, not disk. NO recovered/OK page. Counter pager: tv-<env>-seal-writer-dropped. Runbook: docs/error-runbooks/wave-6-error-codes.md"
    }
    # AGGREGATOR-STALL-01 (added 2026-09-27, audit PR40d, noise-lock §2.7 —
    # the operator chose "Accept the wait" over a second disk or an in-memory
    # overflow, and asked for it to be loud). Emit site:
    # crates/storage/src/seal_writer_runner.rs::report_inline_stall, reached
    # only when the frame drain itself waited >= SEAL_INLINE_WAIT_PAGE_MS
    # (1,000 ms) writing a refused candle to disk, at most once a minute.
    # Ungated: the drain only runs in session, so the line cannot fire off
    # hours. ok_recovery = false: a wait that has ended is not a repair, and
    # the ticks the exchange skipped during it do not come back.
    "aggregator-stall-01" = {
      group       = "live_feed"
      pattern     = "{ $.code = \"AGGREGATOR-STALL-01\" && $.level = \"ERROR\" }"
      period      = 300
      threshold   = 1
      eval        = 1
      dta         = 1
      ok_recovery = false # 2026-09-27: the wait already ended when the line was written; an auto-OK would read as a repair nobody made
      desc        = "AGGREGATOR-STALL-01 = the live feed stopped reading the socket for waited_ms (>= 1 s) while it wrote a refused candle to a stalled disk itself; the escalation queue was full or its thread had died. The candle reached disk unless outcome=Lost (that also fires AGGREGATOR-DROP-01). Ticks during the wait may have been skipped by the exchange. Fields: waited_ms, max_waited_ms, stalls since the last line (one line a minute at most). Check df -h /data, the EBS volume health and data/spill/. NO recovered/OK page. Runbook: docs/error-runbooks/wave-6-error-codes.md"
    }
    # HOT-PATH-STALL-01 (added 2026-10-02, noise-lock §2.8 — owner-approved
    # "approve stall alarm"). Emit site:
    # crates/storage/src/hot_path_telemetry.rs::report_stall, on the
    # tv-telemetry OS thread: in session (09:00-15:40 IST) a watched heartbeat
    # (main runtime, reader runtime, frame drain) at least 2 s old, or one
    # hot-path stage sample at least 2 s long. Edge-triggered per signal,
    # re-armed on recovery, at most one line a minute. ok_recovery = false: a
    # stall that ended is not a repair, and ticks skipped meanwhile do not
    # come back.
    "hot-path-stall-01" = {
      group       = "live_feed"
      pattern     = "{ $.code = \"HOT-PATH-STALL-01\" && $.level = \"ERROR\" }"
      period      = 300
      threshold   = 1
      eval        = 1
      dta         = 1
      ok_recovery = false # 2026-10-02: the stall already ended or is latched; an auto-OK would read as a repair nobody made
      desc        = "HOT-PATH-STALL-01 = in session, a step on the Dhan live path stalled for at least 2 s: a tokio runtime or the frame drain made no progress (kind=heartbeat), or one socket hand-off, ring wait or runtime wake took that long (kind=stage). Socket reads may have waited and Dhan may have skipped ticks. Fields: signal, kind, stalled_secs, signals, missed_episodes (one line a minute at most). Check host CPU, disk, QuestDB, and the tv_task_heartbeat_age_seconds / tv_hot_path_stage_max_ns gauges. NO recovered/OK page. Runbook: docs/error-runbooks/hot-path-stall-error-codes.md"
    }
    # CLOCK-SKEW-01 (added 2026-11-12, noise-lock §2.22, Quote 57 — owner
    # tapped "Page if 5 min in a row (Recommended)"). Emit site:
    # crates/app/src/infra.rs::run_clock_skew_loop via
    # crates/app/src/clock_offset_page.rs::ClockOffsetEpisode: chrony's
    # offset over 1 ms for 5 consecutive minute samples inside 09:00-15:40
    # IST, once per episode. A failed sample is a warn! with this code and is
    # excluded by the level clause. ok_recovery = false: the rule forbids a
    # recovery page.
    "clock-skew-01" = {
      group       = "clock_skew_01"
      pattern     = "{ $.code = \"CLOCK-SKEW-01\" && $.level = \"ERROR\" }"
      period      = 300
      threshold   = 1
      eval        = 1
      dta         = 1
      ok_recovery = false # 2026-11-12: §2.22 forbids a recovery page; the episode ends silently
      desc        = "CLOCK-SKEW-01 = chrony's clock offset was over 1 ms for 5 consecutive minute samples inside 09:00-15:45 IST. Signal, order and fill times read from this clock are off by about offset_ns (positive = clock ahead). Fields: offset_ns, consecutive_minutes, threshold_ns. Check chronyc tracking and chronyc sources on the box; host_capacity_minute.clock_offset_ns has the minute series. Once per episode. NO recovered/OK page. Runbook: docs/error-runbooks/clock-offset-and-network-rtt-error-codes.md"
    }
    # DHAN-FEED-TIME-01 (added 2026-11-21, owner cards 2026-11-20 "Yes, page
    # me (Recommended)" / "After correction (Recommended)", noise-lock §2.24):
    # the live main feed's trade times still look wrong after the Dhan
    # trade-time correction, or no candle formed for 10 minutes while prices
    # arrive, inside the session. At most once per cause per IST day (the
    # latch is saved off the drain); the day is auto-held from the archive and
    # the export. ok_recovery = false: §2.24 forbids a recovery page.
    # 2026-11-21 (noise lock §2.24-a, owner card "Yes, always UTC
    # (Recommended)"; daily-universe Quote 63): a THIRD reason pages through
    # the same filter, source = "dhan_time_format_reverted" (Dhan went back to
    # IST epoch): once per segment per IST day per process, 09:00-15:40 IST,
    # and its day is auto-held too (the drain's feed-time scan hands it to the
    # latch thread within 30 s). No terraform change was needed.
    "dhan-feed-time-01" = {
      group       = "dhan_feed_time_01"
      pattern     = "{ $.code = \"DHAN-FEED-TIME-01\" && $.level = \"ERROR\" }"
      period      = 300
      threshold   = 1
      eval        = 1
      dta         = 1
      ok_recovery = false # 2026-11-21: §2.24 forbids a recovery page
      desc        = "DHAN-FEED-TIME-01 = Dhan's live trade times look wrong during the session even after the 5 h 30 min correction (cause=prices_outside_session), or no candle formed for 10 minutes while prices arrive (cause=no_candles), or Dhan switched its trade times back to the old IST format (source=dhan_time_format_reverted; prints older than about 5.5 h are then shifted wrongly). In every case today is auto-held out of the archive and the export (within 30 s for the format reason); raw frames are kept. Once per cause per day (format reason: once per segment per day per process), no recovery page. Runbook: docs/error-runbooks/dhan-feed-time-error-codes.md"
    }
    # WAL-SUSPEND-01 (added 2026-07-10, W2 PR#6 — audit follow-up row 10):
    # a QuestDB table's WAL apply is SUSPENDED (post disk-full / apply
    # error) — ILP keeps ACKing rows into the table's WAL while they
    # silently stop becoming visible/applied. Emit site:
    # crates/storage/src/wal_suspension_watcher.rs::emit_wal_delta —
    # error!(code = ErrorCode::WalSuspend01TableSuspended.code_str(),
    # table = ...) fires ONCE per (table, suspension episode) on the
    # rising edge of the 60s wal_tables() probe (Rule-4 edge latch; a
    # merely-DOWN QuestDB never fires it — BOOT-01/02 own that page).
    # ok_recovery = false: once-per-episode emitter (the ws-reinject-01
    # precedent) — the auto-OK ~15 min after the single datapoint ages
    # out would be a Rule-11 false recovery while the table is still
    # suspended; the real recovery signals are the falling-edge info!
    # line + tv_questdb_wal_suspended_tables returning to 0.
    # "wal-suspend-01" REMOVED 2026-11-11 (operator Quote 53, alarm review
    # docs/audits/2026-11-alarm-review.md): its filter and alarm go together.
    # TICK-CONSERVE-01 (added 2026-07-14 — automation-gaps PR-3; RETIRED
    # 2026-07-18 — tick-conservation retirement, dead-WS sweep follow-up):
    # its ONLY emit site (crates/app/src/tick_conservation_boot.rs, the
    # 15:40 IST reconciler's Leak arm) was deleted with the audit modules
    # — every audit input died with the dead tick chain (stage-2 sweep
    # #1631), so the filter could never match again (a filter with no
    # possible emit site is a dead filter per
    # error_code_paging_filter_drift_guard.rs — the ws-reinject-01 /
    # cross-verify-1m-01/-02 precedent). The `tick_conservation_audit`
    # QuestDB TABLE is retained (SEBI 5y, never dropped). Runbook
    # retirement banner:
    # .claude/rules/project/tick-conservation-audit-error-codes.md.
    # AUTH-GAP-05 (added 2026-07-14 — REST-audit GAP-01): the mid-session
    # forced token re-mint previously paged via app Telegram ONLY (no CW
    # backstop — a dead notifier silenced the token-death page entirely).
    # SCOPED to the mint-FAILURE arm via $.cooldown_skip IS FALSE: the
    # cooldown_skip boolean field exists ONLY on the "forced re-mint
    # failed" emission (crates/core/src/auth/mid_session_watchdog.rs —
    # alongside `permanent`: permanent=true is the RESILIENCE-03 in-flight
    # lock refusal, permanent=false every other mint failure; both are the
    # session-dead state per the audit's GAP-02/GAP-04: the retry-once
    # latch holds and the token stays dead for the rest of the session).
    # cooldown_skip=true lines are EXCLUDED (the 2026-07-14 Dhan-noise-lock
    # H3 arm: a TokenManager mint-cooldown skip is NOT terminal — the next
    # re-arm window retries, and the app Telegram is equally gated
    # !permanent && !cooldown_skip; matching it here would page a
    # self-retrying non-failure). The TRIGGER arm ("forcing re-mint")
    # fires on every episode INCLUDING successful ~30-min self-heals and
    # carries NO cooldown_skip/permanent fields — operator-ruled noise
    # ("silent-when-healing, loud-only-when-unobtainable"), deliberately
    # NOT matched. ok_recovery = false: once-per-episode emitter (the
    # ws-reinject-01 precedent) — the token does not come back when the
    # datapoint ages out; real recovery = tv_token_valid returning to 1 /
    # the next clean watchdog cycle.
    "auth-gap-05-remint-failed" = {
      group       = "boot_auth_oms"
      pattern     = "{ $.code = \"AUTH-GAP-05\" && $.level = \"ERROR\" && $.cooldown_skip IS FALSE }"
      period      = 300
      threshold   = 1
      eval        = 3
      dta         = 1
      ok_recovery = false # 2026-07-14: once-per-episode mint failure - the retry-once latch holds, so the token stays dead for the session; auto-OK ~15 min later would be a Rule-11 false recovery
      desc        = "AUTH-GAP-05 forced re-mint FAILED: the mid-session watchdog detected a sustained dead Dhan token, issued its ONE forced re-mint for the episode, and the mint FAILED (permanent=true = a peer holds the dual-instance lock in-flight; permanent=false = mint HTTP/TOTP failure) - the token stays DEAD for the rest of the session (the retry-once latch holds; the 4h sweep backstop is lane-only per audit GAP-02). Successful self-heal re-mints deliberately do NOT page (trigger arm unmatched - silent-when-healing), and cooldown_skip=true mint-cooldown skips are excluded (non-terminal; the next re-arm window retries). NO recovered/OK page: recovery signal = tv_token_valid back to 1 / the next clean profile cycle. Runbook: .claude/rules/project/wave-4-error-codes.md (AUTH-GAP-05)"
    }
    # ── RETIRED 2026-09-16: the four per-minute REST-leg filters ──────────
    #
    # `spot1m-01-escalation`, `chain-02-escalation`, `chain-01` and
    # `chain-04-warmup` lived here. Each was the CloudWatch backstop for a
    # coded error emitted by the per-minute Dhan spot-1m / option-chain REST
    # pulls (`spot_1m_rest_boot.rs`, `option_chain_1m_boot.rs`, and the
    # cadence executor that later re-fired the same HTTP).
    #
    # Those legs were REMOVED on 2026-09-16 under the operator's sockets-only
    # directive — "Bro just remove per minute price falls and 3.41 pm accuracy
    # check alone dude okay" (`no-rest-except-live-feed-2026-06-27.md` §12.10).
    # SPOT1M-01, CHAIN-01, CHAIN-02 and CHAIN-04 now have ZERO emit sites
    # anywhere in `crates/*/src`, so all four filters could only ever match
    # nothing.
    #
    # ⚠ THEY GO IN THE SAME CHANGE AS THEIR EMIT SITES. A filter whose producer
    # is gone reads PERMANENTLY GREEN, which is the dead-monitor class this
    # repository retired twice before (`ws-reinject-01` 2026-07-17,
    # `tick-conserve-01` 2026-07-18) and the reason §12.6 of the rule file makes
    # "removes a leg's HTTP while leaving its ALARM in place" an explicit REJECT.
    #
    # ⚠ A stale claim these descriptions carried, corrected on the way out: two
    # of them told the operator to "cross-check DH-901 + the WS feed (the REST
    # canary was retired 2026-07-14)". That retirement's own rationale was that
    # "the legs self-detect REST death in ~3-4 min via their own escalation
    # edges" — the legs are gone, so that reasoning is void. The Dhan REST
    # surface's health is now covered by the AUTH family above (DH-901,
    # AUTH-GAP-05) and by the token-health gauge, which is what the auth phases
    # in `dhan_rest_stack` exist to keep alive: a socket cannot dial without the
    # JWT those phases produce. Recorded here so the next reader does not chase
    # a canary that was deleted on a premise that no longer holds.
    #
    # Cost: −4 alarms ≈ −$0.40/mo. Their derived metrics were sparse
    # (dimensionless, billed only in hours a code fired), so the saving is
    # small and the point is the four green tiles that can no longer mislead.
    #
    # The AUTH-GAP-05 entry directly above is UNTOUCHED — its emit site is the
    # mid-session token watchdog, which `dhan_rest_stack` still spawns.
    # =====================================================================
    # 2026-08-11 — CRITICAL-SEVERITY PAGING GAP (+4 entries -> 15 filters +
    # 15 alarms, ~+$0.40/mo; see aws-budget.md COST NOTE 2026-08-11).
    #
    # THE GAP: a Severity::Critical code that reaches NO human surface is a
    # silent failure by definition. A mechanical sweep of all 167 ErrorCode
    # variants found 29 Critical; only 4 of them had an entry in this map
    # (dh-901, auth-gap-04, proc-01, aggregator-drop-01). Of the remaining
    # 25, fourteen have NO error!-level emit site at all (dead enum entries
    # — listed for retirement, NEVER alarmed here: a filter with no possible
    # emit site is a dead filter per error_code_paging_filter_drift_guard.rs
    # — the ws-reinject-01 / tick-conserve-01 precedent), and eleven have a
    # real emit. Of those eleven, four already reach a human through a typed
    # NotificationEvent dispatch at the emit site (ORPHAN-POSITION-01 ->
    # OrphanPositionDetected, RESILIENCE-01 -> DualInstanceDetected,
    # RESILIENCE-03 -> AuthenticationFailed, OMS-GAP-03 ->
    # CircuitBreakerOpened per dhan-rest-only-noise-lock §2a) and are NOT
    # duplicated here on cost discipline; two are BLOCKED pending a dated
    # operator quote (AUTH-GAP-01 / DATA-805 are Dhan-scoped, and
    # dhan-rest-only-noise-lock-2026-07-14.md §3 REJECTs any new Dhan-scoped
    # page outside its 4-item family; GROWW-OCO-02 was DELETED 2026-08-21 with the
    # Groww order-side (its emit site is gone, so its ErrorCode variant is
    # retired) — an alarm for it would have had no producer. The FOUR below
    # are the genuinely silent, genuinely reachable, genuinely unblocked
    # remainder. Ratchet: crates/storage/tests/
    # critical_errcode_alarm_coverage_guard.rs re-derives this whole
    # classification on every build and FAILS if a Critical code with a real
    # emit site is neither alarmed nor allowlisted.
    # =====================================================================
    # CORRECTED 2026-12-24: the only BOOT-02 lines written today are a frozen
    # app and a watchdog thread that did not start (`source` on the line); the
    # QuestDB probe named below has no production caller. Text only; the
    # filter, group and threshold are unchanged.
    # BOOT-02: the QuestDB boot-probe deadline (Severity Critical — boot
    # BLOCKS). This entry also repairs a documented FALSE-OK: the
    # wal-suspend-01 desc above tells the operator "a merely-DOWN QuestDB
    # never fires it — BOOT-01/02 own that page", but BOOT-02 owned no page
    # at all until this entry existed. ok_recovery = false: boot-blocking is
    # terminal for that boot — the process does not proceed, so the auto-OK
    # ~15 min after the datapoint ages out can only mean the app stopped
    # emitting (it exited), never "QuestDB came back" (Rule-11
    # false-recovery; the proc-01 precedent).
    "boot-02" = {
      group       = "boot_auth_oms"
      pattern     = "{ $.code = \"BOOT-02\" && $.level = \"ERROR\" }"
      period      = 300
      threshold   = 1
      eval        = 3
      dta         = 1
      ok_recovery = false # 2026-08-11: boot-blocking terminal event - the auto-OK ~15 min later means the app stopped emitting (it exited), never that QuestDB recovered (Rule-11 false-recovery; proc-01 precedent)
      desc        = "BOOT-02: the APP froze (its runtime made no progress for over 120 s, source=tokio_runtime_stalled) or its watchdog thread did not start (source=watchdog_beacon_not_started); systemd kills and restarts it. Not a QuestDB fault. Triage: read $.source, then the lines just before it, and host memory. NO recovered/OK page: the auto-OK only means the process stopped emitting - confirm the app is actually UP (health endpoint + tv_boot_completed) before treating it as recovery. Runbook: docs/error-runbooks/wave-2-error-codes.md"
    }
    # BOOT-03: clock skew beyond the boot tolerance (Severity Critical). A
    # skewed clock silently corrupts EVERY IST timestamp the system writes -
    # candle bucket boundaries, dedup keys, the SEBI audit trail - so it is
    # a data-integrity event, not a nuisance. ok_recovery = false: same
    # boot-blocking terminal shape as boot-02.
    "boot-03" = {
      group       = "boot_auth_oms"
      pattern     = "{ $.code = \"BOOT-03\" && $.level = \"ERROR\" }"
      period      = 300
      threshold   = 1
      eval        = 3
      dta         = 1
      ok_recovery = false # 2026-08-11: boot-blocking terminal event - same shape as boot-02; the auto-OK means emissions stopped, not that the clock was corrected
      desc        = "BOOT-03: host CLOCK SKEW exceeded the boot tolerance - every IST timestamp this host writes would be wrong (candle bucket boundaries, dedup keys, the SEBI audit trail), so boot is BLOCKED rather than writing corrupt history. Triage: timedatectl / chrony-ntp sync status on the box, then restart the app. NO recovered/OK page: confirm the clock is actually synced before treating the auto-OK as recovery. Runbook: docs/error-runbooks/wave-2-c-error-codes.md"
    }
    # OMS-GAP-06: the dry-run/paper order runtime task DIED and was
    # respawned with a FRESH paper book (Severity Critical). Per the emit
    # site's own honesty note, PAPER positions + day P&L are in-RAM only and
    # are SILENTLY ZEROED by the respawn - nothing replays in the
    # socket-free shape. Order-execution family, NOT a Dhan REST page:
    # dhan-rest-only-noise-lock-2026-07-14.md §2a states the order-execution
    # family is a separate landed family outside the §2 4-item Dhan set, so
    # this entry does not touch that lock. ok_recovery = false: a discrete
    # book-loss event - the zeroed paper positions do not come back when the
    # datapoint ages out (the aggregator-drop-01 precedent).
    #
    # NARROWED 2026-09-23 (dhan-rest-only-noise-lock-2026-07-14.md §2.3x):
    # OMS-GAP-06 has FOUR error! sites in order_runtime.rs and three of them
    # (paper self-test failed, dangling self-test position, non-PAPER id at
    # the paper filler) are self-test diagnostics that paged every morning the
    # paper self-test tripped, under this "book SILENTLY ZEROED" description,
    # which none of them is. The page now matches only the respawn arm, which
    # carries source = "runtime_respawn". The other three stay in errors.jsonl.
    "oms-gap-06" = {
      group       = "boot_auth_oms"
      pattern     = "{ $.code = \"OMS-GAP-06\" && $.level = \"ERROR\" && $.source = \"runtime_respawn\" }"
      period      = 300
      threshold   = 1
      eval        = 3
      dta         = 1
      ok_recovery = false # 2026-08-11: discrete book-loss event - the silently-zeroed paper positions + day P&L do not come back when the episode ages out (Rule-11 false-recovery; aggregator-drop-01 precedent)
      desc        = "OMS-GAP-06: the dry-run order runtime task DIED and respawned with a FRESH paper book - paper positions and day P&L are in-RAM only and were SILENTLY ZEROED (nothing replays in the socket-free shape). Any P&L or position number read after this point is measured from zero, not from the real session. Triage: read the reason + consecutive_abnormal_exits fields in the errors-jsonl stream; repeated respawns mean a real defect in the runtime, not a blip. NO recovered/OK page: the lost book does not return when the episode ages out. Runbook: .claude/rules/project/order-runtime-dryrun.md"
    }
    # WS-SPILL-02: a raw WS frame was DROPPED at the capture-at-receipt WAL
    # because the writer was dead at the append instant (Severity Critical).
    # This is the durable floor's own failure - the frame is gone BEFORE
    # parse/broadcast, so no downstream tier can recover it. Exactly the
    # silent-data-loss class that earned aggregator-drop-01 its alarm on
    # 2026-07-09 (that one is the sealed-candle side; this is the raw-frame
    # side). ok_recovery = false: permanent loss.
    # WS-SPILL-01: the WAL spill WRITER hit an I/O error - it could not open
    # a segment, or a write_record failed (Severity High). 2026-08-12: added
    # after noticing WS-SPILL-02 was alarmed and its SIBLING was not, which
    # left the more common disk failure mode unpaged.
    #
    # Why this matters as much as -02: `WsFrameSpill::append` returns
    # `Spilled` the instant a record enters the crossbeam channel, and the
    # disk write happens LATER on the writer thread. So when the disk is
    # full or the WAL dir is unwritable, every caller keeps being told the
    # frame was durably captured while `persist_record_resilient` quietly
    # returns 0 and moves on (deliberately - it must not kill the writer
    # thread). The capture-at-receipt durable floor is GONE and nothing
    # upstream can tell. This alarm is the only thing that says so.
    #
    # Distinct from -02 by cause, not by severity of consequence: -02 is
    # "the channel was full at the append instant" (frame never entered the
    # WAL); -01 is "the frame entered the WAL and the disk refused it".
    # Both end with the raw frame absent from the durable chain.
    #
    # eval = 3 x 300s deliberately matches -02: a single transient I/O blip
    # self-heals on the next record (the writer reopens the segment), and
    # this file's own convention is that a real failure sustains. A flapping
    # writer is the documented "disk dying" signal.
    #
    # ok_recovery = false: while the writer is down, the frames that arrived
    # are not written anywhere retroactively. The disk recovering does not
    # bring them back, so an OK page would read as "we got the data back".
    "ws-spill-01" = {
      group       = "spill_deferral"
      pattern     = "{ $.code = \"WS-SPILL-01\" && $.level = \"ERROR\" }"
      period      = 300
      threshold   = 1
      eval        = 3
      dta         = 1
      ok_recovery = false # 2026-08-12: the frames that arrived while the writer was down were never written - a recovering disk does not restore them (Rule-11 false-recovery; ws-spill-02 precedent)
      desc        = "WS-SPILL-01: the capture-at-receipt WAL writer hit a disk I/O error and could not persist frames (could not open a segment, or a record write failed). The writer thread deliberately stays alive and retries, so the app looks healthy and append() still reports frames as spilled - but the durable floor is NOT holding while this fires. Triage: df -h on the data volume FIRST (disk full is the usual cause), then ls -la /opt/tickvault/data/ws_wal for permissions/mount, then dmesg for device errors. Read the stage field in errors-jsonl to tell open_segment / no_segment / write_record apart. NO recovered/OK page: frames that arrived during the outage were never written and do not come back. Runbook: docs/error-runbooks/ws-frame-spill-error-codes.md"
    }
    "ws-spill-02" = {
      group       = "spill_deferral"
      pattern     = "{ $.code = \"WS-SPILL-02\" && $.level = \"ERROR\" }"
      period      = 300
      threshold   = 1
      eval        = 3
      dta         = 1
      ok_recovery = false # 2026-08-11: discrete PERMANENT data loss - the dropped raw frames are gone from the durable chain and do not come back when the episode ages out (Rule-11 false-recovery; aggregator-drop-01 precedent)
      desc        = "WS-SPILL-02: a raw WebSocket frame was DROPPED at the capture-at-receipt WAL (the spill writer was dead at the append instant) - the frame is lost BEFORE parse and broadcast, so no downstream tier can recover it. This is the raw-frame twin of AGGREGATOR-DROP-01 (sealed candles) and is the durable floor's own failure mode. Triage: df -h /opt/tickvault/data, ls -la /opt/tickvault/data/ws_wal, host + container health; if the host is healthy and the dir writable, restart the app. NO recovered/OK page: the loss is permanent - the auto-OK only means the episode aged out. Runbook: docs/error-runbooks/ws-frame-spill-error-codes.md"
    }
    # STORAGE-GAP-05: pressure-triggered archival ran and could NOT relieve
    # the volume (feed-hardening Item 5, 2026-08-19). Severity Critical.
    #
    # Why this pages rather than sitting in the log: the next state is a FULL
    # volume, and a full volume does not merely stop retention - every QuestDB
    # write blocks, so the ILP flush backs up, so the frame drain backs up, so
    # the socket receive buffer overflows, and Dhan's published architecture
    # skips a slow consumer forward to "the latest available state". A disk
    # problem becomes a TICK-LOSS problem, upstream, at the vendor, silently.
    #
    # Why the automation stops here rather than deleting more: the only
    # partitions left are younger than the hard MIN_HOT_DAYS=2 floor (still
    # being written, so a drop can swallow an arriving tick) or have no
    # verified S3 copy. Both are data-loss trades and belong to the operator.
    #
    # eval = 3 like its BOOT/WS-SPILL siblings: the emit is already
    # edge-latched to ONCE per episode in the app, so this is about ride-out,
    # not de-duplication. ok_recovery = TRUE, unlike ws-spill: nothing was
    # lost here - the volume genuinely can recover (an operator grows it, or a
    # later pass frees space once partitions age past the floor), and "the
    # disk is healthy again" is a real state worth telling.
    "storage-gap-05" = {
      group       = "recoverable"
      pattern     = "{ $.code = \"STORAGE-GAP-05\" && $.level = \"ERROR\" }"
      period      = 300
      threshold   = 1
      eval        = 3
      dta         = 1
      ok_recovery = true # 2026-08-19: no data was lost by this code - the volume can genuinely recover (grown, or partitions age past the floor), so an OK is honest here where it would be false for ws-spill
      desc        = "STORAGE-GAP-05: the data volume is above high water and pressure archival has nothing left it is ALLOWED to reclaim. NOTHING further will be auto-deleted. A full volume does not just stop retention - it blocks every QuestDB write, backs up the drain, and Dhan then skips us forward as a slow consumer, dropping ticks at their side. Triage: df -h on the data volume; read partitions_dropped in the log payload. If 0 dropped, check S3: aws s3 ls s3://tv-<env>-cold/questdb-partitions/ and partition_archive_audit - a verify failure keeps partitions BY DESIGN. Remedy is yours: grow the gp3 volume (online, one command, NEVER shrinkable) or cut ingest scope (depth is the heaviest writer). Do NOT lower MIN_HOT_DAYS or hand-drop an unverified partition. Runbook: docs/error-runbooks/wave-2-error-codes.md"
    }
    # 2026-08-15 (authority: dhan-rest-only-noise-lock-2026-07-14.md §2.3a,
    # operator quote same day) - the CONNECTED-BUT-SILENT page.
    #
    # This condition has NO other evidence anywhere in the system. A subscribe
    # that silently did not take produces no payload to count, no parse to
    # fail, and no error of its own; the socket is open, the lane gauge reads
    # 1, and every loss counter sits at a healthy flat zero. Absence measured
    # against a seeded key is the only thing that can ever report it, which is
    # why scan_silence exists - and why leaving its verdict log-sink-only (as
    # it was from 2026-08-12 to 2026-08-15) meant the one detector for an
    # invisible failure was itself invisible.
    #
    # A LOG FILTER rather than a threshold on the gauges, deliberately: the
    # app already gates the emit to the CONTINUOUS session (never the
    # legitimately-silent pre-open) and edge-latches it to one per episode, so
    # the coded error carries the market-hours gating and the de-duplication
    # that a raw gauge alarm would need a window Lambda and an unknown
    # baseline to reproduce. The derived metric is sparse and dimensionless -
    # billed only in hours the code actually fires.
    #
    # eval = 1, unlike the ws-spill pair above: the emit is ALREADY latched to
    # two consecutive 30s scans by the app, so the sustain requirement has been
    # met before the line is ever written. Requiring three CloudWatch windows
    # on top would delay the page by 10 minutes for a condition the detector
    # has already confirmed.
    #
    # ok_recovery = true, ALSO unlike the ws-spill pair: silence is not a
    # permanent loss of a specific frame. Instruments genuinely start ticking
    # again - after a resubscribe, or when a thin contract simply trades - and
    # "the feed is being heard again" is a real, self-explanatory recovery an
    # operator wants told.
    # 2026-08-15, SAME DAY as this entry was added: period 300 -> 3600 and
    # ok_recovery true -> false, after checking what the emit ACTUALLY does in
    # production rather than what its edge-latch was designed to do.
    #
    # Friday 2026-08-14 produced 25 distinct RISK-GAP-03 emits in one session.
    # The silent count oscillated the whole day -- 4, 9, 1, 2, 1, 3, 208, 10 --
    # clearing between episodes and re-arming the per-episode latch each time,
    # entirely legitimately: sparse-cadence instruments go quiet and come back.
    # The latch worked as designed and still produced 25 pages, because the
    # world produced 25 episodes. At period 300 with an OK page that is ~50
    # operator messages in a day, which is how a pager gets ignored.
    #
    # (An earlier draft of this comment said the condition "never changed --
    # never_ticked=4 of 4, all day". That was wrong: never_ticked was 4 on the
    # 09:15 emit and 0 on every one after it, so the feed WAS delivering. The
    # correction matters because it changes which fix works -- gating on
    # never-ticked alone would have suppressed almost none of these.)
    #
    # The emit side gained a 30-minute cooldown between pages in the same
    # change. This is the second half: an hour-long window collapses whatever
    # still gets through into one alarm state, and the alarm returns to OK
    # silently via notBreaching once the emits stop.
    #
    # ok_recovery = false, reversing the note this entry shipped with. Silence
    # ending is a real recovery for the INSTRUMENT, but the alarm cannot tell
    # "the feed is healthy again" from "one sparse contract happened to trade".
    # An OK page that means the second while reading as the first is worse than
    # no page at all.
    #
    # 2026-11-06 (noise lock dated row, owner card "Yes, quieter
    # (Recommended)"): period 3600 -> 300. With an hour-long window one
    # emit held the alarm in ALARM for up to an hour after the condition
    # ended, so it read as a live problem long after silence cleared. At
    # 300 s the alarm clears 5 minutes after the last emit. The emit side's
    # 30-minute cooldown between pages is unchanged, so a 300 s window does
    # not bring back the 2026-08-14 burst of ~50 messages; ok_recovery stays
    # false (no OK page).
    #
    # 2026-12-25 (noise lock section 2.26 row 2): the same filter also pages
    # source = "socket_deaf": one main-feed socket that holds instruments and
    # delivered no frame for 600 s inside the session, once per outage
    # (dhan_feed_stack/silence_sweep/deaf_socket.rs). No terraform changed.
    "risk-gap-03" = {
      group       = "live_feed"
      pattern     = "{ $.code = \"RISK-GAP-03\" && $.level = \"ERROR\" }"
      period      = 300
      threshold   = 1
      eval        = 1
      dta         = 1
      ok_recovery = false # 2026-08-15: an OK here cannot distinguish a recovered feed from one sparse instrument trading once
      # Kept under the 1024-char alarm_description ceiling INCLUDING the
      # suffix the resource appends (~162 chars) - see the length guard in
      # crates/common/tests/error_code_paging_filter_drift_guard.rs.
      desc = "RISK-GAP-03: the live feed is CONNECTED BUT HEARING NOTHING from instruments it subscribed. The 30s silence scan found instruments quiet beyond their own learned cadence, or that never ticked at all - the second is the serious one, because a subscribe that silently did not take leaves NO other trace: no payload, no parse failure, no error, and every loss counter reads a healthy zero. Once per episode, session-gated so the legitimately-silent pre-open never pages. Triage on the dashboard live-lane row: never_ticked climbing means subscriptions are not taking (check tv_dhan_ws_subscribe_failed_total and the subscribe batches in the app log); silent climbing while never_ticked stays 0 is usually a thin universe on a quiet day, not a fault. Runbook: .claude/rules/project/gap-enforcement.md"
    }

    # 2026-08-22 (operator: "Fix and resolve wvrytni fdude okay", given in direct
    # response to a message naming this fix, its cost and that it needed his go —
    # the §2.3d dated authorization).
    #
    # The pattern carries THREE conditions, not the usual two, and that is the
    # whole design. WS-GAP-03 is the WebSocket connection-state code with ~50
    # emit sites — every dial failure, reconnect and pool event uses it — so a
    # bare `$.code = "WS-GAP-03"` filter would page on ordinary connection
    # churn. That is the RISK-GAP-03 noise trap (25 pages in one session) with
    # 50x the surface. `$.source = "fell_back_to_indices"` appears on exactly
    # one ERROR emit: the universe-collapse arm in dhan_live_universe.rs. The
    # sibling emits on that path are `info!`, so `$.level = "ERROR"` already
    # excludes them; the source condition excludes the other 49 sites.
    #
    # ok_recovery = false, matching the discrete-event precedent above: the
    # universe is chosen ONCE per boot, so an auto-OK an hour later means the
    # datapoint aged out, never that the next session widened correctly.
    "ws-gap-03-universe-collapse" = {
      group       = "universe_xverify"
      pattern     = "{ $.code = \"WS-GAP-03\" && $.level = \"ERROR\" && $.source = \"fell_back_to_indices\" }"
      period      = 3600
      threshold   = 1
      eval        = 1
      dta         = 1
      ok_recovery = false # chosen once per boot - an auto-OK means the datapoint aged out, not that the next session widened
      desc        = "WS-GAP-03 universe collapse: the DHAN live feed fell back to the 4-instrument index universe. Either today's master exceeded the authorized capacity envelope, or it produced no usable widening (artifact unreadable, absent or empty). The session is running 4 instruments instead of the authorized ~24,600 and nothing else reports it: the 4 indices still tick, so the no-ticks alarm stays green and every loss counter reads a healthy zero. Triage from the same log line: capacity vs master_entries at/over the cap means the universe outgrew 25,000 (a vendor option-chain expansion is the usual cause); master_entries 0 means the artifact did not load. The running session adds today's list when it lands; restart only if it never does. Runbook: .claude/rules/project/dhan-rest-only-noise-lock-2026-07-14.md"
    }

    # ── RESTORED 2026-09-24: the three cross-verify filters ───────────────
    #
    # Retired 2026-09-16 with the comparator (sockets-only narrowing,
    # `no-rest-except-live-feed-2026-06-27.md` §12.10). RESTORED 2026-09-24
    # with it, on the operator's instruction recorded verbatim in §12.15:
    # "Bro use the 1 min cross verification alone ... then go ahead with this
    # S3 also dude okay?". The dated noise-lock row is
    # `dhan-rest-only-noise-lock-2026-07-14.md` §2.5.
    #
    # Emit sites: `crates/app/src/dhan_live_crossverify_boot.rs`, one per
    # `$.source` value. Shape, thresholds and `ok_recovery = false` are the
    # removed entries unchanged — nothing new is invented.
    #
    # What is new is the consequence: the day marker the S3 daily archive
    # waits for is written ONLY on a measured verdict, so a vacuous or failed
    # run also HOLDS that day's S3 archive (bounded at
    # MAX_CROSSVERIFY_HOLD_DAYS). These two alarms are how the operator learns
    # the archive is waiting.
    #
    # Cost: +3 alarms ≈ $0.30/mo. The same removal deleted four REST-leg
    # filters (spot1m-01-escalation, chain-02-escalation, chain-01,
    # chain-04-warmup, ≈ $0.40/mo) whose producers stay deleted, so the bill is
    # $0.10/mo lower than before 2026-09-16. No new EMF metric name.
    "ws-gap-03-xverify-vacuous" = {
      group       = "universe_xverify"
      pattern     = "{ $.code = \"WS-GAP-03\" && $.level = \"ERROR\" && $.source = \"xverify_vacuous\" }"
      period      = 3600
      threshold   = 1
      eval        = 1
      dta         = 1
      ok_recovery = false # runs once per session - an auto-OK means the datapoint aged out, not that the next run compared
      desc        = "WS-GAP-03 cross-verify VACUOUS: the 15:46 IST comparison of our 1-minute candles against Dhan's own 1-minute record RAN and compared ZERO minutes. This is not a pass - it is no measurement at all. Today's S3 archive is HELD until a measured run lands (at most 3 days, then it archives anyway with a loud error). Triage from the same log line: missing_live high means the live lane produced no candles (check tv_dhan_feed_last_tick_age_secs and the no-ticks alarm); missing_rest high means Dhan's historical API did not serve the day. Runbook: .claude/rules/project/no-rest-except-live-feed-2026-06-27.md"
    }

    "ws-gap-03-xverify-failed" = {
      group       = "universe_xverify"
      pattern     = "{ $.code = \"WS-GAP-03\" && $.level = \"ERROR\" && $.source = \"xverify_failed\" }"
      period      = 3600
      threshold   = 1
      eval        = 1
      dta         = 1
      ok_recovery = false # runs once per session - an auto-OK means the datapoint aged out, not that the next run ran
      desc        = "WS-GAP-03 cross-verify FAILED TO RUN: the 15:46 IST comparison of our 1-minute candles against Dhan's own 1-minute record errored out, so the day's candles are UNVERIFIED and today's S3 archive is HELD (at most 3 days). A restart re-runs today's check only before about 16:15 IST, and never after a coverage refusal (reason coverage_* or fallback_universe). Triage: the same log line carries the underlying error in its err field; a token or QuestDB failure is the usual cause. Runbook: .claude/rules/project/no-rest-except-live-feed-2026-06-27.md"
    }

    "ws-gap-03-xverify-diverged" = {
      group       = "universe_xverify"
      pattern     = "{ $.code = \"WS-GAP-03\" && $.level = \"ERROR\" && $.source = \"xverify_diverged\" }"
      period      = 3600
      threshold   = 1
      eval        = 1
      dta         = 1
      ok_recovery = false # runs once per session - an auto-OK means the datapoint aged out, not that the next run agreed
      desc        = "WS-GAP-03 cross-verify MASS DIVERGENCE: the 15:46 IST comparison ran and found MORE THAN HALF of the compared open/high/low/close prices disagreeing with Dhan's own 1-minute record. That is not sampling noise - the two records are not describing the same market, so treat the day's candles as untrustworthy until explained. The day counts as measured, so the S3 archive proceeds. Triage from the same log line: minutes_compared is the denominator, cells_diverged the numerator, noise_p95_paise / noise_max_paise say whether it is a small systematic offset or wholesale (wrong instruments, clock fault). Runbook: .claude/rules/project/no-rest-except-live-feed-2026-06-27.md"
    }

    # REMOVED 2026-10-22: the depth-socket swap-emptied entry (noise-lock
    # section 2.3m) was deleted by the alarm review under operator Quote 37
    # (noise-lock section 2.14, docs/audits/2026-10-alarm-review.md). The swap
    # runs only on depth sockets, which are switched off since 2026-10-21, so
    # the filter could not match. Turning depth back on must restore it.
    # SCOREBOARD-01 — 2026-09-02. Authorized by the operator's reaffirmation
    # that day; the dated quote is in
    # dhan-rest-only-noise-lock-2026-07-14.md section 2.3q, recorded BEFORE
    # this entry per the rule-file-first law.
    #
    # WHY IT WAS INVISIBLE. A 2026-09-02 sweep of every write path found
    # ws_connection_rollup.rs is the ONE file whose flush-failure arm has no
    # counter at all — and SCOREBOARD-01 is Severity::Medium, so
    # error_code_alarm_coverage_guard never required it to be alarmed either.
    # Between the two it was log-sink-only by accident, not by decision: a
    # failed flush loses the WHOLE per-connection day summary and nothing
    # anywhere reports it.
    #
    # WHY THIS IS A SAFE PAGE, NOT NOISE. The rollup runs ONCE per day, after
    # close. A failure is a single discrete event on a cold path, so this can
    # fire at most once a day and cannot flap — unlike risk-gap-03, which
    # produced 25 pages in one session and is the noise case this file
    # records. eval 1 / dta 1 because a once-daily emitter has no second
    # datapoint to wait for.
    #
    # ok_recovery = false: the rollup does not retry within the day, so an OK
    # an hour later is the datapoint ageing out, never the summary arriving.
    # The underlying ws_event_audit and feed_episode_audit rows are unaffected
    # and the day can be re-rolled by hand.
    # "scoreboard-01" REMOVED 2026-11-11 (operator Quote 53, alarm review
    # docs/audits/2026-11-alarm-review.md): its filter and alarm go together.
  }

  # Quote 66 (2026-12-14): consolidate the 21 individual error-code alarms (20
  # `error_code_alerts` + `hot_path_02`) into 6 operator-triage family alarms
  # while keeping EVERY ONE of the 21 log metric filters intact. Every error
  # code keeps its exact period, eval/dta, threshold=1, and ok_recovery policy.
  # Splitting `spill-deferral` (`WS-SPILL-01`/`WS-SPILL-02`) out of `data-loss`
  # ensures benign disk-queue deferrals can NEVER mask `PROC-01`,
  # `AGGREGATOR-DROP-01`, or `HOT-PATH-02` inside a 15-min ALARM window.
  #
  # 2026-12-25 (noise lock section 2.26 row 3): three codes that log once per
  # episode have their own alarm again on their existing filter. An alarm sends
  # one message per change to red, so inside a family that was already red
  # their only line sent nothing. Three alarms, no new filter; 9 alarms here.
  error_code_alarm_groups = {
    "recoverable" = {
      group       = "recoverable"
      period      = 300
      threshold   = 1
      eval        = 3
      dta         = 1
      ok_recovery = true
      desc        = "Coded recoverable error fired in /tickvault/<env>/app: DH-901 (Dhan auth/profile check failing; do not rotate key on 5xx), AUTH-GAP-04 (TOTP secret rotated - CAVEAT: verify app is up before trusting OK if systemd StartLimitBurst halted restarts), or STORAGE-GAP-05 (data volume above high water, nothing left allowed to reclaim). Read $.code in errors-jsonl to see which fired. Runbooks: docs/error-runbooks/wave-2-error-codes.md, wave-4-error-codes.md"
    }
    "data-loss" = {
      group       = "data_loss"
      period      = 300
      threshold   = 1
      eval        = 3
      dta         = 1
      ok_recovery = false
      desc        = "Coded permanent data-loss error fired in /tickvault/<env>/app: AGGREGATOR-DROP-01 (sealed candle dropped or tick refused) or HOT-PATH-02 (persistence lost/refused rows or ensure_ddl; rescued_to_spill excluded). Read $.code and fields in errors-jsonl immediately. NO recovered/OK page. Runbooks: docs/error-runbooks/wave-1-error-codes.md, wave-6-error-codes.md"
    }
    "proc-01" = {
      group       = "proc_01"
      period      = 300
      threshold   = 1
      eval        = 3
      dta         = 1
      ok_recovery = false
      desc        = "PROC-01 fired in /tickvault/<env>/app: the kernel killed a process of this service because memory ran out. Fields: new_kills, total_kills. NO recovered/OK page: the pressure behind the kill is not fixed by the alarm ageing out. Runbook: docs/error-runbooks/wave-4-error-codes.md"
    }
    "spill-deferral" = {
      group       = "spill_deferral"
      period      = 300
      threshold   = 1
      eval        = 3
      dta         = 1
      ok_recovery = false
      desc        = "Coded WAL spill or replay deferral error fired in /tickvault/<env>/app: WS-SPILL-01 (WAL I/O, writer restart or memory stand-down) or WS-SPILL-02 (WAL drop OR replay deferral - read log before assuming loss: deferred frames stay safe on disk and replay automatically). Folder: /opt/tickvault/data/ws_wal; check its free space first. Read $.code and fields in errors-jsonl. NO recovered/OK page. Runbook: docs/error-runbooks/ws-frame-spill-error-codes.md"
    }
    "live-feed" = {
      group       = "live_feed"
      period      = 300
      threshold   = 1
      eval        = 1
      dta         = 1
      ok_recovery = false
      desc        = "Coded live-feed stall or silence error fired in /tickvault/<env>/app: AGGREGATOR-STALL-01 (drain waited >=1s on disk), HOT-PATH-STALL-01 (live path stalled >=2s), or RISK-GAP-03 (subscribed instruments silent/never ticked; source=socket_deaf: one main-feed connection delivered nothing for 10 minutes). Read $.code and $.source in errors-jsonl. NO recovered/OK page. Runbooks: docs/error-runbooks/ & gap-enforcement.md"
    }
    "clock-skew-01" = {
      group       = "clock_skew_01"
      period      = 300
      threshold   = 1
      eval        = 1
      dta         = 1
      ok_recovery = false
      desc        = "CLOCK-SKEW-01 fired in /tickvault/<env>/app: chrony's offset was over 1 ms for 5 consecutive minute samples inside the session. Fields: offset_ns, consecutive_minutes. Check chronyc tracking on the box. Once per episode, NO recovered/OK page. Runbook: docs/error-runbooks/clock-offset-and-network-rtt-error-codes.md"
    }
    "dhan-feed-time-01" = {
      group       = "dhan_feed_time_01"
      period      = 300
      threshold   = 1
      eval        = 1
      dta         = 1
      ok_recovery = false
      desc        = "DHAN-FEED-TIME-01 fired in /tickvault/<env>/app: live trade times still look wrong after the correction, no candle formed for 10 minutes while prices arrive, or Dhan went back to the old time format. Read $.cause and $.source in errors-jsonl. Today is auto-held out of the archive and the export; raw frames are kept. NO recovered/OK page. Runbook: docs/error-runbooks/dhan-feed-time-error-codes.md"
    }
    "boot-auth-oms" = {
      group       = "boot_auth_oms"
      period      = 300
      threshold   = 1
      eval        = 3
      dta         = 1
      ok_recovery = false
      desc        = "Coded boot, token-remint or order-runtime error fired in /tickvault/<env>/app: AUTH-GAP-05 (forced token re-mint failed; cooldown skips excluded), BOOT-02 (the APP froze over 2 min or its watchdog thread did not start; systemd restarts it; not QuestDB), BOOT-03 (clock skew blocked boot), or OMS-GAP-06 (paper order runtime respawned, book zeroed). Read $.code in errors-jsonl. NO recovered/OK page. Runbooks: docs/error-runbooks/wave-2/4-error-codes.md & order-runtime-dryrun.md"
    }
    "universe-xverify" = {
      group       = "universe_xverify"
      period      = 3600
      threshold   = 1
      eval        = 1
      dta         = 1
      ok_recovery = false
      desc        = "Coded universe or end-of-day cross-verify error fired in /tickvault/<env>/app (WS-GAP-03): source=fell_back_to_indices (fell back to 4 indices), xverify_vacuous (compared 0 minutes; S3 archive held), xverify_failed (cross-check errored; S3 archive held), or xverify_diverged (>50% prices disagree with Dhan 1m record). Read $.source in errors-jsonl. NO recovered/OK page. Runbook: no-rest-except-live-feed-2026-06-27.md"
    }
  }
}

resource "aws_cloudwatch_log_metric_filter" "error_code" {
  for_each       = local.error_code_alerts
  name           = "tv-${var.environment}-errcode-${each.key}"
  log_group_name = aws_cloudwatch_log_group.tv_app.name # terraform-managed group (main.tf)
  pattern        = each.value.pattern
  metric_transformation {
    name      = "tv_errcode_group_${each.value.group}"
    namespace = "Tickvault/Prod"
    value     = "1"
    unit      = "Count"
    # NO dimensions: errors.jsonl events carry no host field and metric filters
    # cannot emit constant dimensions. Dimensionless by design; alarm matches.
    # NO default_value: sparse metric = billed only in hours with datapoints;
    # treat_missing_data=notBreaching makes sparseness correct.
  }
}

resource "aws_cloudwatch_metric_alarm" "error_code" {
  for_each            = local.error_code_alarm_groups
  alarm_name          = "tv-${var.environment}-errcode-${each.key}"
  alarm_description   = "${each.value.desc} (log-derived from /tickvault/${var.environment}/app; added 2026-07-06 after the zero-page incident - the error! -> Telegram route was severed by the CloudWatch-only migration)"
  comparison_operator = "GreaterThanOrEqualToThreshold"
  evaluation_periods  = each.value.eval
  datapoints_to_alarm = each.value.dta
  metric_name         = "tv_errcode_group_${each.value.group}"
  namespace           = local.app_namespace
  period              = each.value.period
  statistic           = "Sum"
  threshold           = each.value.threshold
  treat_missing_data  = "notBreaching"
  # deliberately NO dimensions (see filter comment)
  alarm_actions = local.app_alarm_actions
  # ok_recovery = false (ws-reinject-01, proc-01, dh-906,
  # aggregator-drop-01 [2026-07-09], wal-suspend-01 [2026-07-10],
  # cross-verify-1m-01/-02 + tick-conserve-01 [2026-07-14;
  # tick-conserve-01 retired 2026-07-18 with the audit modules];
  # rest-canary-01 retired 2026-07-14 -
  # the one-shot/discrete emitters) suppresses the OK page: their auto-OK
  # ~15 min after the datapoint ages out would be a Rule-11 false
  # "recovered" message while the condition persists (see the locals
  # comment above for the per-code rationale).
  #
  # ONE-TIME apply-evening noise (round-8, accepted + pre-briefed in the PR
  # body): every NEW alarm is created in INSUFFICIENT_DATA and - with
  # treat_missing_data=notBreaching on sparse/absent metrics - transitions
  # INSUFFICIENT_DATA -> OK on its first evaluation. CloudWatch invokes
  # ok_actions on ANY transition into OK, and the telegram-webhook Lambda
  # formats every OK as a green message (it reads only NewStateValue - no
  # OldStateValue filter). Expect up to ~5 one-time green "recovered" pages
  # the apply evening (canonical count, round-14): the 4 ok_recovery=true
  # codes here (dh-901, auth-gap-04; ws-gap-07 retired PR-C2 2026-07-13;
  # feed-stall-01 + the feed-stall-restarts counter pager retired
  # 2026-07-15 with the Groww live feed). Exempt: the reconnect-storm alarm via
  # actions_enabled=false, and BOTH AWS/Lambda Errors watchman alarms
  # (readiness-errors + market-hours-gate-errors) via ok_actions=[]
  # (round-14 — their auto-OK is aged-out, never a fix).
  # Creation settling, NOT recoveries. Flagged
  # follow-up (not this PR): an OldStateValue == INSUFFICIENT_DATA
  # suppression branch in the telegram-webhook Lambda - benefits every
  # future alarm PR.
  ok_actions = each.value.ok_recovery ? local.app_alarm_ok : []
}

# ---------------------------------------------------------------------------
# Pre-open readiness — did the attach finish by 09:12 IST?
# (operator 2026-08-22, recorded in dhan-rest-only-noise-lock-2026-07-14.md
#  §2.3e BEFORE this terraform, per the rule-file-first law)
#
# A SEPARATE pair rather than another `local.error_code_alerts` entry, because
# that map's shared metric_transformation hardcodes `value = "1"` — a COUNT.
# This one needs the NUMBER: `value = "$.ready_at_ist_secs"` extracts the field
# itself, so the metric IS the readiness second.
#
# Why that matters beyond tidiness: it costs ZERO user-data bytes, and the
# log-filter lane is already in place and already carries the value.
#
# CORRECTED TWICE, 2026-08-25 — both the original claim and the first
# correction were wrong, in opposite directions, and the measured numbers are
# recorded here so there is no third time.
#
#   * This comment used to say the gauge "cannot ship — the user-data
#     template renders at exactly its 15,872-byte budget with nothing free".
#     STALE: the Groww removal and a metric rename freed space.
#     `user_data_size_guard` measures the render at 15,841 bytes = 31 FREE.
#   * The first correction then claimed the name was 31 bytes and so still
#     did not fit. ALSO WRONG — that is the length of a DIFFERENT metric.
#     `tv_dhan_preopen_ready_secs` is 26 bytes; with its separating pipe, 27.
#     It WOULD fit in the 31 free bytes today.
#
# So the honest position is: the EMF route is no longer BLOCKED for this
# gauge, and the log-filter route is kept anyway — because it already works,
# costs nothing, and does not spend the last of a budget whose exhaustion is
# what forced this design in the first place. That is a choice with a reason,
# not a constraint. (For scale: `tv_dhan_feed_xverify_runs_total` is 31 bytes,
# so with its pipe it needs 32 and genuinely does NOT fit — one byte over.)
#
# Filtered on the INFO completion line, NOT the ERROR line that fires on a
# miss. The ERROR line would only ever produce a datapoint on a BAD morning —
# alarmable, but it could never answer "how early were we today?", which is the
# question that re-tunes STOCK_OPTION_PRICING_QUORUM_PERCENT from evidence
# instead of defending it.
# metric filter "preopen_ready" REMOVED 2026-11-11 (operator Quote 53, alarm review
# docs/audits/2026-11-alarm-review.md). The comments above are kept as history.

# alarm "preopen_ready_late" REMOVED 2026-11-11 (operator Quote 53, alarm review
# docs/audits/2026-11-alarm-review.md). The comments above are kept as history.

# ---------------------------------------------------------------------------
# HOT-PATH-02 — the persistence layer's own loss code (2026-08-25)
#
# THE GAP: HOT-PATH-02 has TEN `error!` emit sites — five in
# `tick_persistence.rs`, five in `depth_persistence.rs` — and had no filter in
# this file. It is the code every persistence-side loss line carries: a tick
# flush that failed and was rescued to a spill file, a flush whose rescue ALSO
# failed (permanently lost), a depth flush with no QuestDB connection, a depth
# flush that failed and discarded its buffer, and the table-ensure failures
# that can leave `ticks` auto-created WITHOUT its 5-key DEDUP — which silently
# collapses intra-second ticks. For the DEPTH path it is the only remaining
# loss signal at all: depth has no spill tier, so a discarded buffer is gone.
#
# WHY A STANDALONE PAIR, NOT A `local.error_code_alerts` ENTRY. That map is
# lockstepped to the documented paging list in
# `.claude/rules/project/observability-architecture.md` by
# `error_code_paging_filter_drift_guard.rs::tf_map_and_doc_paging_list_agree_bidirectionally`,
# so a map entry must land in the same change as its doc line. This change owns
# terraform only. The standalone form is the same shape the `preopen_ready`
# pair above uses and behaves identically at runtime. FLAGGED FOLLOW-UP for
# whoever owns the rules tree next: move this into the map and add the doc
# line, so "which codes page?" stays answerable from one place.
#
# SEVERITY NOTE: HOT-PATH-02 is `Severity::Low` in the enum, so
# `error_code_alarm_coverage_guard.rs` never required a decision here — which
# is precisely how ten emit sites on the tick and depth write paths ended up
# with no pager. The severity is arguably wrong; changing it is a Rust-side
# call and is deliberately not made from terraform.
#
# ALWAYS ARMED, no market-hours gate: the table-ensure arms fire at BOOT
# (08:30 IST, before the gate opens at 09:20), and a discarded row is a
# permanently missing row at any hour.
#
# eval 3 / dta 1 mirrors the coded entries above: a persistent condition
# repeat-emits and holds ALARM across <=15-minute gaps, while a single
# discarded buffer still pages on its own datapoint.
resource "aws_cloudwatch_log_metric_filter" "hot_path_02" {
  name           = "tv-${var.environment}-errcode-hot-path-02"
  log_group_name = aws_cloudwatch_log_group.tv_app.name
  # 2026-09-23 (dhan-rest-only-noise-lock-2026-07-14.md §2.3x): a RESCUED flush
  # (rows written to the spill file, re-ingestable) is a degrade, not a loss,
  # and paged the operator anyway. Those emit sites now carry
  # `source = "rescued_to_spill"` and are excluded here. Every LOSS arm carries
  # no such source and still pages.
  #
  # WHY `NOT EXISTS || !=` AND NOT A BARE `!=`: most HOT-PATH-02 emit sites
  # (dhan_feed_stack, main, candle_ddl_boot, seal_writer_loop, ws_audit_consumer
  # and the storage ensure arms) carry NO `source` field at all. Whether a bare
  # `$.source != "x"` MATCHES an event with no `source` is UNVERIFIED from this
  # repo (docs host blocked, logs:TestMetricFilter denied to the agent). The OR
  # is correct under EITHER reading, so a missing field can never silence a
  # loss. If the provider rejects the syntax at apply, the old filter survives
  # the failed update — noisier, never silent.
  pattern = "{ $.code = \"HOT-PATH-02\" && $.level = \"ERROR\" && ($.source NOT EXISTS || $.source != \"rescued_to_spill\") }"
  metric_transformation {
    # Quote 66 (2026-12-14): folded into the `errcode-data-loss` family alarm
    # (exact same 300s, 3/1, ok_recovery=false semantics; filter kept intact).
    name      = "tv_errcode_group_data_loss"
    namespace = "Tickvault/Prod"
    value     = "1"
    unit      = "Count"
    # NO dimensions (errors.jsonl carries no host field and filters cannot emit
    # constant ones) and NO default_value (that emits a datapoint for every
    # NON-matching event, making the metric always-billed). Sparse metric +
    # treat_missing_data = notBreaching is the correct, near-free pairing.
  }
}

# alarm "hot_path_02" CONSOLIDATED 2026-12-14 (Quote 66): filter `hot_path_02`
# above stays intact and writes `tv_errcode_group_data_loss`, paged by
# `tv-${var.environment}-errcode-data-loss` (identical 300s, 3/1, ok_recovery=false).

# ---------------------------------------------------------------------------
# THE WATCHER OF THE WATCHERS (2026-09-02)
#
# Every one of the coded-error filters above reads `$.code` -- the FLAT schema.
# The agent ships TWO files into this one log group, and only one of them
# carries that shape:
#
#   data/logs/machine/errors.jsonl.2*  ->  {"level":"ERROR","code":"X",...}
#   data/logs/machine/app.2*           ->  {"level":"ERROR","fields":{"code":"X"}}
#
# TIMESTAMPS DIFFER TOO (2026-10-12, deep audit OBS-15): errors.jsonl stamps
# UTC, the app log stamps IST. A Logs Insights query over both must convert.
#
# So 25 of the 27 filters on this log group depend on ONE file reaching
# CloudWatch (MEASURED live 2026-09-02, not counted from source: one is a bare
# "DH-906" term filter that matches either schema, and tv-<env>-preopen-ready-
# secs reads $.fields.ready_at_ist_secs and would survive). If that file's
# glob stops matching -- exactly the 2026-07-06 incident signature, a
# data/logs/machine/ reorg that left the agent tailing paths that no longer
# existed -- every one of them goes permanently silent.
#
# And the guard that exists for that class cannot see it:
# `app_log_ingestion_silent` (log-retention.tf) watches AWS/Logs
# IncomingLogEvents dimensioned on the LOG GROUP, so it fires only if the
# WHOLE group goes quiet. With app.log still flowing the group looks perfectly
# healthy while the alarms it feeds are dead. That is a false OK on the
# alerting path itself: the thing that tells you your alarms died is blind to
# the only way they realistically die.
#
# The fix is a DETECTOR for the exact signature rather than a restructure.
# Splitting the two files into separate log groups would give per-group
# IncomingLogEvents for each, but it invalidates every runbook and saved query
# that names /tickvault/<env>/app. Making those filters match both schemas
# would double-count every error and silently break all 25 thresholds. Both
# "fixes" cost more than the gap. Counting each schema separately costs two
# metric filters and answers the question directly.
# ---------------------------------------------------------------------------

# Errors visible in the FLAT schema -- the population those 25 filters can see.
resource "aws_cloudwatch_log_metric_filter" "log_schema_flat_errors" {
  name           = "tv-${var.environment}-log-schema-flat-errors"
  log_group_name = aws_cloudwatch_log_group.tv_app.name
  # `= *` is CloudWatch's EXISTENCE test (unquoted), the same form the
  # preopen_ready filter above uses. Anchored on the FIELD rather than on any
  # message text: prose gets reworded, a field name is the contract.
  pattern = "{ $.level = \"ERROR\" && $.code = * }"
  metric_transformation {
    name      = "tv_log_errors_flat_total"
    namespace = "Tickvault/Prod"
    value     = "1"
    unit      = "Count"
    # Sparse by design, like every filter above: billed only in hours that
    # actually produce datapoints.
  }
}

# The same errors as seen in the NESTED schema -- app.log's shape. This is the
# control. It is what proves the app is still producing errors when the flat
# count is zero, which is the difference between "a quiet session" and "the
# stream that feeds 21 coded-error filters (of 23 on tv_app) has stopped arriving".
resource "aws_cloudwatch_log_metric_filter" "log_schema_nested_errors" {
  name           = "tv-${var.environment}-log-schema-nested-errors"
  log_group_name = aws_cloudwatch_log_group.tv_app.name
  pattern        = "{ $.level = \"ERROR\" && $.fields.code = * }"
  metric_transformation {
    name      = "tv_log_errors_nested_total"
    namespace = "Tickvault/Prod"
    value     = "1"
    unit      = "Count"
  }
}

# Fires ONLY on the divergence, never on either count alone.
#
# A quiet session with zero errors of either shape is HEALTHY and must not
# page -- which is why this cannot be an alarm on the flat count being zero.
# The signature of the real failure is asymmetric: the app is demonstrably
# still emitting errors (nested > 0) while the file the alarms read produces
# none (flat == 0). Only that combination is a defect, so only that
# combination alarms.
#
# The nested threshold is 5 rather than 1 deliberately. At the boundary of a
# 5-minute period the two files can legitimately land in different windows for
# one or two events; five errors present in one schema and none at all in the
# other is not a boundary artifact.
resource "aws_cloudwatch_metric_alarm" "errcode_stream_silent" {
  alarm_name        = "tv-${var.environment}-errcode-stream-silent"
  alarm_description = <<-EOT
    The log stream that every coded-error alarm depends on has STOPPED arriving,
    while the app is still producing errors.

    21 of the 23 metric filters on this log group read $.code, which only
    exists in data/logs/machine/errors.jsonl. This alarm fires when the app.log
    stream shows errors ($.fields.code) and errors.jsonl shows none -- meaning
    those 21 filters are silent and CANNOT fire, whatever breaks next.

    The log group still looks healthy, so app-log-ingestion-silent will NOT
    catch this. That is why this alarm exists.

    Triage on the box via SSM:
      sudo /opt/aws/amazon-cloudwatch-agent/bin/amazon-cloudwatch-agent-ctl -a status
      sudo tail -n 40 /opt/aws/amazon-cloudwatch-agent/logs/amazon-cloudwatch-agent.log
      ls -la /opt/tickvault/data/logs/machine/
    The agent's collect_list globs must match deploy/aws/cloudwatch-agent.json
    (machine/errors.jsonl.2* + machine/app.2*). The 2026-07-06 signature is a
    glob that no longer matches after a log-directory reorg.
  EOT

  comparison_operator = "GreaterThanOrEqualToThreshold"
  threshold           = 1
  evaluation_periods  = 2
  datapoints_to_alarm = 2

  # No data at all = a session with no errors in EITHER schema = healthy.
  treat_missing_data = "notBreaching"

  metric_query {
    id = "verdict"
    # FILL(flat, 0) is load-bearing, not decoration. A metric filter emits a
    # datapoint ONLY when a matching line arrives, so in the exact failure this
    # alarm exists for -- errors.jsonl not arriving -- `flat` has NO datapoints
    # at all. CloudWatch metric math drops any period where an input is
    # missing, so a bare `flat < 1` would silently evaluate to nothing and the
    # alarm would be blind in its own target case. FILL is AWS's documented
    # tool for "a metric that only reports when the value is non-zero", which
    # is precisely what a log metric filter is.
    #
    # `nested` is deliberately NOT filled: it supplies the timestamp grid, and
    # in the failure case it is the series that HAS data. A period where
    # neither file reports anything therefore yields no datapoint at all and
    # falls through to treat_missing_data below -- a quiet session stays quiet.
    expression  = "IF(nested >= 5 AND FILL(flat, 0) < 1, 1, 0)"
    label       = "errors.jsonl stream silent while app.log still has errors"
    return_data = true
  }

  metric_query {
    id = "flat"
    metric {
      metric_name = "tv_log_errors_flat_total"
      namespace   = "Tickvault/Prod"
      period      = 300
      stat        = "Sum"
    }
  }

  metric_query {
    id = "nested"
    metric {
      metric_name = "tv_log_errors_nested_total"
      namespace   = "Tickvault/Prod"
      period      = 300
      stat        = "Sum"
    }
  }

  # `local.app_alarm_actions`, the same indirection every alarm in this repo
  # uses -- NOT a direct topic reference. A direct `aws_sns_topic.tv_alerts.arn`
  # resolves to the same topic today and silently stops matching the moment
  # that local gains a second target; the comment on the preopen-ready alarm
  # above records the same lesson from its own first draft.
  alarm_actions = local.app_alarm_actions

  # No ok_actions. Recovery here means an operator repaired the agent or the
  # glob; a datapoint ageing out of the window is not that, and a green
  # "recovered" page for an aged-out datapoint is the false-OK class this file
  # records repeatedly.
  ok_actions = []

  tags = {
    Environment = var.environment
    ManagedBy   = "terraform"
    Purpose     = "watch-the-watchers"
  }
}
