---
paths:
  - "crates/common/src/error_code.rs"
  - "crates/core/src/websocket/connection.rs"
  - "crates/core/src/websocket/connection_pool.rs"
  - "crates/core/src/pipeline/tick_gap_detector.rs"
  - "crates/core/src/websocket/rate_limit_cooldown.rs"
  - "crates/app/src/main.rs"
  - "crates/app/tests/ws_rate_limit_cooldown_wiring_guard.rs"
  - "crates/core/src/websocket/types.rs"
  - "crates/core/src/websocket/order_update_connection.rs"
  - "crates/core/src/auth/token_manager.rs"
  - "crates/app/src/infra.rs"
  - "crates/storage/src/phase2_audit_persistence.rs"
  - "crates/storage/src/depth_rebalance_audit_persistence.rs"
  - "crates/storage/src/ws_reconnect_audit_persistence.rs"
  - "crates/storage/src/boot_audit_persistence.rs"
  - "crates/storage/src/selftest_audit_persistence.rs"
  - "crates/storage/src/order_audit_persistence.rs"
  - "crates/app/src/order_observability.rs"
  - "crates/storage/src/pnl_audit_persistence.rs"
  - "crates/storage/src/s3_archive.rs"
  - "crates/storage/src/disk_health_watcher.rs"
---

# Wave 2 Error Codes

> **Authority:** This file is the runbook target for the new ErrorCode
> variants added in the Wave 2 hardening implementation. The cross-ref test
> `crates/common/tests/error_code_rule_file_crossref.rs` requires that
> every variant in `crates/common/src/error_code.rs::ErrorCode` is
> mentioned in at least one rule file under `.claude/rules/`.

## WS-GAP-04 — main-feed WebSocket entered post-close sleep

> **C4 sweep note (2026-07-15):** the `WsGap04PostCloseSleep` variant SURVIVES
> — it is still emitted by the retained-dormant `order_update_connection.rs`
> (scope-lock §A.1); only the main-feed emit sites described below died with
> the lane. Content retained for historical audit.

**Trigger:** the main-feed (or depth-20 / depth-200) WebSocket reached the
post-close gate (≥15:30 IST + ≥3 consecutive failures) and is now sleeping
until the next market open instead of giving up. Replaces the legacy
`return false` give-up path that required a process restart.

**Triage:**
1. This is informational (Severity::Low). The connection is dormant, not
   failed.
2. Verify `tv_ws_post_close_sleep_total{feed="main"}` increments in
   Prometheus.
3. At next market-open IST, expect a corresponding
   `WebSocketSleepResumed` event followed by normal connect.

**Source:** `crates/core/src/websocket/connection.rs::wait_with_backoff`

> **[ARCHIVED 2026-07-20]** WS-GAP-05, WS-GAP-06, WS-GAP-07, WS-GAP-08, WS-GAP-09 (variants RETIRED in the C4 sweep 2026-07-15 — Dhan live-WS lane deleted; crossref-allowlisted; retained for historical audit) — moved verbatim to `docs/rules-archive/wave-2-error-codes-archive.md` (context-size incident; content unchanged).
## WS-GAP-10 — order-update WebSocket in-market outage (in-loop HIGH page)

> **⚠ 2026-07-14 UPDATE (operator Dhan noise lock —
> `dhan-rest-only-noise-lock-2026-07-14.md` +
> `websocket-connection-scope-lock.md` §A.1):** the `dhan_rest_stack`
> Phase 5a order-update spawn is CUT — NO live caller of
> `run_order_update_connection` remains on a dhan-off boot (the legacy
> fast-arm/lane sites are Dhan-gated dead code deleted by the Phase C-2
> PR). The core module `order_update_connection.rs` is RETAINED DORMANT
> (unit tests stay) for the live-trading re-wire, so this section's
> WS-GAP-10 machinery is dormant code, not a live pager. The two
> CloudWatch alarms (`tv-<env>-order-update-ws-inactive`,
> `tv-<env>-order-update-reconnect-storm`) are DELETED with the spawn.
> Content below retained as historical audit + the re-wire reference.

> **⚠ 2026-12-24 UPDATE — the socket is LIVE and this code is LOG-ONLY.** The
> note above is out of date: since the 2026-07-21 activation
> (`[dhan_order_push] enabled = true`, paper mode) `dhan_rest_stack` runs
> `run_order_update_connection` every session. It is given no notifier (Dhan
> noise lock), and WS-GAP-10 has no CloudWatch alarm, so an outage pages
> NOBODY. The coded line says so, and `tv_order_update_outage_pages_total`
> counts only real pages, so it stays at 0 in production. Look instead at the
> coded `WS-GAP-10` line, the `ws_event_audit` rows with
> `ws_type = 'order_update'`, and the `order_update` row on `/health`. The
> two alarms named above are still deleted.

**Trigger:** ≥ `ORDER_UPDATE_OUTAGE_PAGE_FAILURE_THRESHOLD` (3) consecutive
in-market order-update reconnect failures → ONE
`error!(code = "WS-GAP-10", reason = "in_market_outage")` + ONE `[HIGH]`
`OrderUpdateDisconnected` Telegram per outage episode. The per-episode latch
re-arms ONLY after a reconnect survives
`ORDER_UPDATE_RECONNECT_STABILITY_SECS` (60s); the WS-GAP-04 post-close sleep
and a PR-E Dhan re-enable also start a fresh episode. Every 10th failure
re-logs `error!(reason = "threshold_streak")` — CloudWatch-visible, never a
re-page. An outage whose streak accumulated off-hours pages on the FIRST
in-market failure at/above the threshold (the `>=` latch). A third tagged
event, `reason = "task_exited_unreachable"`, is the defensive log at the
main.rs order-update spawn site — `run_order_update_connection` is an
infinite never-give-up loop and structurally cannot return; if that line ever
executes, a future refactor broke the loop contract.

**Why it exists (2026-07-06 incident):** 14:05:49 IST — dead token → Dhan
TCP-RST ~10ms after the MsgCode-42 login, 39+ consecutive failures at ~1/min;
the operator saw ONLY false `[LOW] OrderUpdateReconnected x8`-style batches
because the recovery event fired on the CONNECT edge (10ms before each socket
died) and the only High emit site was dead code behind a never-returning
function (the WS-GAP-04 rewrite removed the legacy `return`).

**Triage:**
1. `mcp__tickvault-logs__tail_errors` — find `WS-GAP-10`; the payload carries
   `consecutive_failures` + `cause` (the classified disconnect source).
2. Dead-token signature: "Connection reset without closing handshake" ~10ms
   after login + DH-901/"Invalid Token" from the 15-min profile watchdog →
   restart / force re-auth (token re-mint automation is a LATER PR).
3. Cross-check the `order_update` row on `/health`, the
   `tv_order_update_ws_active` gauge and the `ws_event_audit` rows
   (`ws_type = 'order_update'`). The CloudWatch alarm this step used to name
   was deleted 2026-07-14.
4. Counters: `tv_order_update_outage_pages_total` (one per HIGH page sent; 0 in
   production, where no notifier is attached) /
   `tv_order_update_stable_reconnects_total` (one per survived recovery).

**Honest envelope:** the recovery Telegram means "survived 60s connected",
NOT "an order frame arrived" — the order-update stream is legitimately
silent for hours on idle days (watchdog threshold history
660s → 1800s → 14400s), so first-frame gating would never fire; time-survival
is the honest gate, with the 14400s activity watchdog as the dead-socket
backstop. Clean-close flaps (server Close frame / stream end — Dhan's OTHER
documented auth-rejection delivery mode) COUNT toward the same 3-failure
page since the 2026-07-06 hostile-review fix: any session that ends BEFORE
the 60s stability window increments the streak regardless of delivery mode
(`streak_after_clean_close`), the page decision is evaluated in BOTH
reconnect-loop arms via the shared `emit_in_market_outage_page` helper, and
a mixed regime (≤2 errors then one clean close, repeating) can no longer
perpetually defeat the threshold. Only a stability-window survival resets
the streak, so normal idle-day clean closes (sessions living minutes/hours)
never count. Off-hours clean-close flaps enter the same WS-GAP-04
sleep-until-open after the attempt budget as the error regime. A
pathological connect → survive-60s → die metronome re-pages at most ~1 HIGH
per ~61s worst case (stability window + 3-failure ladder) — bounded, and
each cycle is a genuine outage + recovery. An
outage shorter than 3 failures pages nothing (absorbed by the 0/0/500ms
backoff ladder).

**Auto-triage safe:** YES (the loop self-retries; triage inspects — the page
is the visibility, not an action request).

**Source:** `crates/core/src/websocket/order_update_connection.rs::{run_order_update_connection, should_page_outage, streak_after_clean_close, should_emit_stable_recovery, emit_in_market_outage_page}`
(`ErrorCode::WsGap10OrderUpdateOutage`); defensive unreachable-return log in
`crates/app/src/main.rs` (order-update spawn site).

## AUTH-GAP-03 — token force-renewed on WebSocket wake

**Trigger:** Item 5's wake-from-sleep path observed
`TokenManager::next_renewal_at()` was within 4h of expiry and called
`force_renewal()` BEFORE attempting the post-sleep reconnect.

**Triage:**
1. This is informational (Severity::Low). It prevents the legacy
   "wake-up with stale token → DH-901 → halt" path.
2. Verify `tv_token_force_renewal_total{trigger="ws_wake"}` increments
   in Prometheus.

**Source:** `crates/core/src/auth/token_manager.rs::TokenManager::force_renewal_if_stale`

## BOOT-01 — slow-boot QuestDB readiness deadline approaching

**Trigger:** Item 7's `wait_for_questdb_ready` exceeded 30 seconds before
QuestDB confirmed readiness. Severity::High. The rescue ring is buffering
ticks; emergency action not yet required, but operator should investigate
Docker health (`docker ps` + `make doctor`).

**Triage:**
1. `docker ps` — is `tv-questdb` still starting? Cold ILP-server start
   can be 20–40s on first run.
2. `make doctor` runs the 7-section health check; if section 4 (QuestDB)
   is RED, follow that runbook.
3. Wait until +60s; if not green by then, BOOT-02 fires and the app halts.

**Source:** `crates/app/src/infra.rs::wait_for_questdb_ready`

## BOOT-02 — boot deadline exceeded — HALTING

**Trigger:** Item 7's `wait_for_questdb_ready` exceeded 60 seconds.
Severity::Critical. The app HALTS rather than start a tick-processing
pipeline that cannot persist. Operator action required.

**Triage:**
1. Confirm QuestDB is reachable: `nc -z 127.0.0.1 9009`.
2. Inspect `data/logs/auto-up.YYYY-MM-DD-HHMM.log` for the
   `docker compose up -d` background log.
3. After QuestDB is up, restart the app — boot will succeed within 10s.

**Source:** `crates/app/src/infra.rs::wait_for_questdb_ready`

**⚠ CORRECTED 2026-12-24 — read `source` on the line first.** The trigger above
no longer happens: `wait_for_questdb_ready` (now in
`crates/storage/src/boot_probe.rs`) has no production caller, and a QuestDB that
is down at boot does not stop the app. It is logged as BOOT-01, capture goes on
into the frame log, and the `questdb-disconnected` alarm pages. Every BOOT-02
line written today is about the app itself:

| `source` | Meaning | Do |
|---|---|---|
| `tokio_runtime_stalled` | The app froze: its async runtime made no progress for over 120 s. The systemd watchdog ping is withheld, so systemd kills and restarts it. | Wait for the restart, check that `tv_boot_completed` comes back, then read the lines just before the stall (`HOT-PATH-STALL-01`, `HOT-PATH-02`) for the cause. |
| `watchdog_beacon_not_started` | The thread that sends the watchdog ping could not start (thread or memory limit), so systemd restarts the app within `WatchdogSec`. | Check host memory and the thread limit. |

## AUDIT-01 — Phase 2 audit row write failed

**Trigger:** `Phase2AuditWriter::append` ILP write failed. Audit tables
are SEBI-relevant — write failures must surface immediately.

**Triage:** check QuestDB ILP TCP port + disk-full state.
**Source:** `crates/storage/src/phase2_audit_persistence.rs`

## AUDIT-02 — depth-rebalance audit row write failed

**Trigger:** `DepthRebalanceAuditWriter::append` failed.
**Source:** `crates/storage/src/depth_rebalance_audit_persistence.rs`

## AUDIT-03 — WS reconnect audit row write failed

**Trigger:** `WsReconnectAuditWriter::append` failed.
**Source:** `crates/storage/src/ws_reconnect_audit_persistence.rs`

## AUDIT-04 — boot audit row write failed

**Trigger:** `BootAuditWriter::append` failed.
**Source:** `crates/storage/src/boot_audit_persistence.rs`

## AUDIT-05 — selftest audit row write failed

**Trigger:** `SelftestAuditWriter::append` failed.
**Source:** `crates/storage/src/selftest_audit_persistence.rs`

## AUDIT-06 — order audit row write failed

**Trigger:** `OrderAuditWriter::append` failed. SEBI 5-year retention
applies to this table.
**Source:** `crates/storage/src/order_audit_persistence.rs`

### 2026-07-14 rebuild (cluster-C order-side observability)

The `order_audit` module was REBUILT on the modern
`rest_fetch_audit_persistence.rs` template (the pre-deletion source is
history only):

- **DEDUP key (verbatim):** `ts, trading_date_ist, order_id, leg, event, feed`
  — `order_id` is the identity (NOT `security_id`; the I-P1-11 pair does
  not apply to order events — one order has one instrument, and two
  lifecycle events for the same order at the same instant must BOTH
  survive, hence `event` in-key). `feed` per the feed-in-key override.
- **Transport:** ILP-over-HTTP with per-flush server ACK (the 2026-07-05
  fire-and-forget lesson); failed flush → `discard_pending`
  (poisoned-buffer defense, `tv_order_audit_rows_discarded_total`).
- **Stages on the `error!` (`code = AUDIT-06`):** `ensure_client_build` /
  `ensure_ddl` (HTTP-CLIENT-01-class duplicate-row window until a later
  ensure succeeds) / `append` / `flush` / `sink_drop` (the bounded
  order-side channel refused a message — the row AND its Telegram page
  are lost for that one event; best-effort forensics, the order path is
  unaffected).
- **Delivery boundary (honest):** AUDIT-06 is **log-sink-only** — no
  `error_code_alerts` map entry; the operator signals are the order-side
  sink's typed Telegram events + the daily OMS-GAP-02 reconcile verdict.
  Adding a CW log filter is a flagged follow-up.
- **Counters:** `tv_order_audit_rows_total{event}`,
  `tv_order_audit_persist_errors_total{stage}`,
  `tv_order_audit_nonfinite_clamped_total`,
  `tv_order_alert_dropped_total{reason}`.
- Consumer: `crates/app/src/order_observability.rs` (paper rows TODAY —
  `mode = "paper"` while `dry_run = true`).
- **Rejection-class split (C4, 2026-07-14 hostile review):** place-time
  API rejections (the `place_order` Err arm — OrderRejected Telegram +
  `rejected` audit row + since the C4 fix `tv_orders_rejected_total`) and
  WS-reported REJECTED transitions (`process_order_update` — counter/alarm
  only, NO Telegram/row; a `fire_alert` at that transition is a Phase-1
  follow-up) are DISJOINT classes — the orders-rejected alarm and the
  OrderRejected Telegram are two routes, not one signal chain.

### 2026-10-01 note — the order push consumer fell behind (audit PR42a)

`crates/app/src/dhan_order_push_observability.rs` logs AUDIT-06 with
`source = "order_push_lagged"` when the paper order-push consumer falls more
than `DHAN_ORDER_PUSH_CHANNEL_CAPACITY` (1,024) updates behind the broadcast.
The skipped updates are never written to `order_audit` or
`order_update_events`, and the broker does not replay them. This was an
uncoded `warn!` until 2026-10-01.

- **Counters:** `tv_dhan_order_push_lagged_total` (count of skipped updates,
  local on `/metrics`) and the shipped
  `tv_order_audit_chain_lost_total{source="order_push_lagged"}`, both seeded
  at 0 when the consumer is spawned.
- **Paging:** `tv_order_audit_chain_lost_total` is summed into the
  `tv-<env>-order-audit-chain-loss` alarm. The same counter also carries
  `source="pnl_audit_discarded"` and `source="order_leg_pnl_discarded"`
  (P&L and leg P&L rows discarded by their writers), which reached no alarm
  before the same change. CloudWatch sees only the sum; the coded log line
  names the source.
- **DO:** record the window from the log line; the rows are gone. The
  usual cause is the QuestDB flush stalling the consumer, which flushes once
  per update: check the ILP flush latency and the WAL-suspended gauge.
- **Honest limit:** nothing reconciles the skipped updates. The consumer
  holds no copy of the paper OMS order map, and fetching the broker order
  book is REST outside the allowed classes. That reconcile is plan item
  PR42c and needs an owner decision.

### 2026-11-12 note — the paper order event log (plan item LF-5)

`crates/storage/src/live_order_events_persistence.rs` also logs AUDIT-06,
always with `table = "live_order_events"`. Stages: `ensure_client_build` /
`ensure_ddl` (the table's boot DDL), `append` (a row refused before the
buffer because a price, quantity, charge, identity or timestamp column is
negative, or an ILP append error) and `flush` (rows discarded after a failed
flush AND a refused disk-tier write). A failed flush normally goes to
`data/spill/audit/live_order_events/` and is replayed, like `order_audit`.

- **Counters (local `/metrics` only):** `tv_live_order_events_rows_total{event}`,
  `tv_live_order_events_rows_refused_total{column}`,
  `tv_live_order_events_rows_discarded_total`,
  `tv_live_order_events_persist_errors_total{stage}`. The disk tier's
  generic `tv_audit_spill_*{table="live_order_events"}` counters and the
  chain counter source `live_order_events_spill_lost` are shared with the
  other audit tables.
- **DO:** a `column` refusal is a bug in the paper chain that built the row
  (a negative money or quantity value); the row is not written. A discard
  means the rows are gone; record the window.

### 2026-12-24 note — the strategies' trade diary

`crates/app/src/trade_diary/` also logs AUDIT-06, log only, always with a
`source` that starts with `trade_diary_`. It never affects an order: orders
and `live_order_events` go on without it.

| `source` | What happened | What to do |
|---|---|---|
| `trade_diary_message_dropped` | the diary's queue was full | rows of the trades open then say `records_lost`; check them against `live_order_events` |
| `trade_diary_write` / `trade_diary_candle_write` | the database did not take rows; they wait and are tried again | check QuestDB; nothing is lost yet |
| `trade_diary_row_refused` / `trade_diary_candle_refused` | the database refused one row while it took others | the row is in the log line; usually a column with another type |
| `trade_diary_rows_lost` | the database stayed away past 5,000 waiting rows | rebuild those trades from `live_order_events` |
| `trade_diary_candle_dropped` / `trade_diary_candle_columns` | candle values not saved | only `strategy_bar_values` is short |
| `trade_diary_file_damaged` / `trade_diary_file_save` | `data/state/trade-diary.json` unreadable or not saved | check the disk; the bad file is kept as `trade-diary.json.bad` |
| `trade_diary_file_ahead` | the file was for a later day than today (a clock ran ahead) | check the clock; today's rows say `records_lost` |
| `trade_diary_gap_skipped` / `trade_diary_calendar` | the app was away over 31 days / the calendar did not load | the days between have no row / the diary is off this process |

## STORAGE-GAP-03 — audit-table write failure (any table)

**Trigger:** any audit-table writer hit an unrecoverable error after the
ring + spill backoff exhausted. Coalesces AUDIT-01..06.

**Triage:** see specific AUDIT-NN code emitted alongside.
**Source:** `crates/storage/src/{phase2,depth_rebalance,ws_reconnect,boot,selftest,order}_audit_persistence.rs`

### 2026-12-24 note: the token events

`token_event_audit` holds one row per thing that happened to our Dhan token:
taken over at start, renewed, logged in, put off, failed. A row the database did
not take waits in `data/spill/audit/token_event_audit` and is replayed. The
token itself is in no row. A line naming this table is log only; check QuestDB,
then:

`SELECT ts, trigger, method, outcome, expires_at, generation FROM token_event_audit WHERE ts IN today() ORDER BY ts`

A row the disk also refused counts on the existing `audit-rows-lost` page.

### 2026-12-24 note: rows given up on are counted

When the last try to save a day's rows fails, the rows are also counted on
`tv_daily_rows_given_up_total{table}` (local `/metrics` only, no
page): `instrument_coverage_daily`, `contract_quality_daily`,
`expiry_scope_audit`, `tick_conservation_audit`, and `feed_gap_audit` (this
boot's downtime row). The index diary below loses no row, so it counts only on
the box, as `tv_index_diary_runs_failed_total`.

### 2026-12-24 note: the index joined/left diary

`index_membership_changes` records which company joined or left which NSE
index. Three `source` values, log only, no page:

| `source` | Meaning | What to do |
|---|---|---|
| `index_membership_ensure` | QuestDB refused a table statement; nothing was written | check QuestDB; the next build writes the missing days under their own dates |
| `index_diary` | all three tries of the day failed; `reason` says why | the same; the daily files stay on disk for a week |
| `index_diary_state_unreadable` | `data/state/index-diary/last-lists.json` is damaged | no stock is marked as left until it is fixed. Move the file away: the next build rebuilds the diary from the daily files in the cold bucket and writes the same rows again |

A `list_missing` or `list_held` row in the table names an index list that did
not arrive, or came back too short to believe, that day.

Until the diary holds an earlier copy of a list, nobody on it is marked as left
in `index_constituency`. So while `index_diary` fails before its first day is
saved (for example the cold bucket cannot be read), no stock is marked as left.

### 2026-10-11 note — SEBI lifecycle and constituency writes (audit OBS-2)

Three failed writes to the SEBI never-delete tables were coded WS-GAP-03 (a
socket state code) until 2026-10-11, so a search for STORAGE-GAP-03 missed
them. They now carry STORAGE-GAP-03 with these `source` values:

| `source` | Table | Counter (local `/metrics` only) |
|---|---|---|
| `lifecycle_persist_failed` | `instrument_lifecycle` | `tv_instrument_lifecycle_persist_failed_total` |
| `lifecycle_audit_persist_failed` | `instrument_lifecycle_audit` | `tv_instrument_lifecycle_audit_failed_total` |
| `rider_constituency_persist_failed` | `index_constituency` | `tv_index_constituency_persist_failed_total` |

Each runs once a day. Nothing is deleted; the next day's write is
DEDUP-idempotent and re-writes what did not land. **What to do:** check
QuestDB health, then read the `err` field on the line. Since the same date
(audit QDB-2) these writers use acknowledged HTTP ILP, so a line QuestDB
refused fails here instead of being reported as written. The three counters
are not in any loss-group alarm; adding them is an owner decision that needs
a dated row in the noise lock first. No page, no new alarm.

**⚠ CORRECTED 2026-10-11 (review of QDB-2, same day).** "The next day's
write is DEDUP-idempotent and re-writes what did not land" was true of
`instrument_lifecycle` only:

- `instrument_lifecycle_audit` rows are derived by comparing today's rows
  with what the table held before. When the lifecycle rows were written
  first and the audit rows after, a failed audit chunk was lost for good: the
  next run read the new state and found nothing to record. The writer is now
  audit-first: a lifecycle row whose audit row did not land is held back, so
  the table keeps yesterday's state for it and the next run (a restart the
  same day, or the next day) records the same transition again, stamped with
  that run's date. A refused lifecycle chunk no longer stops the chunks after
  it; the pass stops only after 2 failed chunks in a row (a database that is
  down). `lifecycle_persist_failed` now carries the counts: audit rows not
  written, lifecycle rows held back, lifecycle rows not written.
- `index_constituency` is a per-date point-in-time row. Tomorrow's run writes
  tomorrow's date; today's row stays missing. Nothing re-writes it.

All three writers now retry a transport failure or a 5xx answer for 10 s
before giving up on a chunk (they shipped with no retry). A 4xx refusal (a
bad row) is never retried. The counters are seeded at 0 at boot.

**⚠ CHANGED 2026-10-28 (owner Quote 44).** The daily `instrument_lifecycle`
and `instrument_lifecycle_audit` write is stopped and its code deleted, so
the `lifecycle_persist_failed` and `lifecycle_audit_persist_failed` sources
and their two counters no longer exist. Both tables are kept, frozen as
history. Only `rider_constituency_persist_failed` remains in the table above.

### 2026-10-28 note — daily instrument snapshot copies (owner Quote 44)

Each trading morning, after a successful daily build, the dated artifact
files in `data/instrument-cache` (`dhan-nse-mapping-`, `dhan-contracts-`,
`dhan-fno-underlyings-`, `dhan-ntm-spot-<date>.json`) are gzipped and copied
to `s3://tv-<env>-cold/instrument-snapshots/<date>/<file>.gz`, verified by
length and SHA-256, and recorded by a marker in
`data/instrument-cache/uploaded/`. Kept forever. A failed copy logs
STORAGE-GAP-04 with `source = "instrument_snapshot_upload"` (or
`instrument_snapshot_no_bucket` when no cold bucket resolves) and counts on
`tv_instrument_snapshot_upload_total{outcome="failed"|"no_bucket"}` (local
`/metrics` only, no page). The 7-day local sweep keeps any dated file without
a verified copy and counts it on `tv_instrument_snapshot_sweep_held_total`.
A pass is bounded at 30 minutes and stops after 3 S3 time-outs in a row
(each logged as above, `file = "pass"`). A request that finds a pass still
running is counted on `outcome="skipped_busy"` and the running pass runs once
more; two such requests in a row log a coded STORAGE-GAP-04 `warn!` with
`source = "instrument_snapshot_pass_busy"`. A folder entry that cannot be read
is skipped and counted on `outcome="entry_unreadable"`.
**What to do:** check S3 reachability from the box
(`aws s3 ls s3://tv-prod-cold/instrument-snapshots/`); the next day's pass
retries every date still missing. Never delete a local artifact by hand
before its copy exists. Since the 2026-10-28 review the console's QuestDB wipe
and Docker reset/nuke actions keep `data/instrument-cache` (they used to remove
it whole). The local sweep now runs inside the copy task, after a pass that
re-checked every marked file's copy with a HeadObject: a copy the bucket no
longer holds (a bucket-wide delete) drops its marker, counts on
`outcome="copy_gone"`, logs a coded STORAGE-GAP-04 `warn!` with
`source = "instrument_snapshot_copy_gone"`, and is copied again; a re-check the
bucket does not answer counts on `outcome="recheck_failed"`, logs
`source = "instrument_snapshot_recheck_failed"`, and that pass sweeps nothing.

### 2026-09-22 note — the one-shot fresh-start reset emits this code

`crates/storage/src/fresh_start_reset.rs` logs STORAGE-GAP-03 with
`source = "fresh_start_reset"` on four arms. None of them drops a SEBI table;
those are unreachable by a build-time assertion.

| Message starts | Meaning | What to do |
|---|---|---|
| `fresh-start reset REFUSED: the reset log could not be created or read` | QuestDB did not answer the log read within 6 tries 5 s apart. Nothing was dropped; the session runs on the OLD schema. | Nothing today. The next boot outside 08:55–15:45 IST runs the reset and drops today's rows with it. |
| `fresh-start reset DEFERRED` | Boot was inside 08:55–15:45 IST on a volume that still holds reset tables. Nothing was dropped. | Same as above. A bare-nuked volume does NOT defer: it logs `nothing to wipe` at INFO and records the id. |
| `these objects could NOT be dropped` | Named objects kept refusing their DROP after 2 retry rounds. They keep the old schema; the id is written anyway so the wipe never repeats. | Outside market hours: `DROP TABLE IF EXISTS <name>;` for each one named, then restart. The boot recreates it. |
| `the reset id could NOT be written and read back` | The drops ran but 3 attempts to write the id failed. The NEXT out-of-session boot re-runs the whole wipe. | Before that boot: `INSERT INTO schema_reset_log (reset_id, ts) VALUES ('2026-09-19-fresh-start', now());` then check with `SELECT * FROM schema_reset_log;`. |

Counter: `tv_fresh_start_reset_total{outcome}` (local `/metrics` only; no
alarm). This path is log-sink-only, like the other STORAGE-GAP-03 emitters.

### 2026-07-14 note — pnl_audit rebuild emits this code (cluster-C)

`crates/storage/src/pnl_audit_persistence.rs` (rebuilt on the same
ILP-over-HTTP template as order_audit above) emits STORAGE-GAP-03 with
stages `ensure_client_build` / `ensure_ddl` / `append` / `flush`. DEDUP
key: `ts, trading_date_ist, security_id, exchange_segment, snapshot_kind,
feed` (I-P1-11 pair + `snapshot_kind` + `feed` in-key). **OnEod heartbeat
contract (honest envelope — C1 truth-sync, 2026-07-14):** WHILE the
order-side consumer runs, it writes ≥1 `snapshot_kind = "on_eod"` row per
trading day (aggregate sentinels `security_id = 0`, `exchange_segment =
"ALL"`) at the market-close message — the positive "the pnl audit leg is
alive" signal (audit Rule 11) and the daily reconcile denominator. The
consumer + close signal are spawned by the trading pipeline, whose BOTH
spawn sites are Dhan-lane-gated — the subsystem is code-ready but DORMANT
while `feeds.dhan_enabled = false` (today's prod default): on a dhan-off
boot no row lands and nothing false-pages (nothing runs); the contract
activates whenever the Dhan lane / live trading runs. `on_fill` /
`on_minute` are Phase-1 emits (documented, dormant). Log-sink-only
delivery boundary, same as AUDIT-06.

**2026-12-24:** the paper order runtime now writes the `on_eod` row itself, at
its daily reset (16:00 IST) and before it clears the book, with
`open_positions` = how many positions were still open. It does not need the
trading pipeline. `stage = "order_runtime_day_pnl"` means neither the database
nor the disk tier (`data/spill/audit/pnl_audit`) took the row; the line carries
its figures. A day the app was off at its reset has no row. Query:
`SELECT * FROM pnl_audit ORDER BY ts DESC LIMIT 10`.

## STORAGE-GAP-04 — S3 archive failure

**Trigger:** the partition manager attempted to archive a detached
QuestDB partition to S3 and the upload failed. Idempotency-key
`(table, partition_date)` in `s3_archive_log` ensures retry-safety.

**Triage:**
1. AWS credentials valid? `aws sts get-caller-identity`.
2. S3 bucket reachable? `aws s3 ls s3://<bucket>/`.
3. Check Glacier 90-day minimum was honored — partition not re-archived.

**Source:** `crates/storage/src/s3_archive.rs` (Wave 2 Item 9.4)

**`source = "upload_file_unreadable"` (2026-12-25, noise lock §2.26 row 7).**
One raw segment, spill or quarantine file on this box cannot be read (`file`,
`reason`), so it has no copy in S3. Named once per start; counted every pass on
the local `tv_raw_upload_unreadable_files_total{set}`. Log only: it is left out
of the counters behind `cold-backup-failing`, which now means the copy itself
fails. The file is never deleted. Check the disk (`dmesg`, SMART or EBS volume
status) and the file's owner and mode; if every file is named, the folder or the
disk is the problem and nothing new is being backed up.

**`source = "order_..."` (order records off the box, 2026-12-24).** From
16:02 IST the day's order tables go to `order-records/<day>/` in the cold
bucket, a changed paper book goes to `state-backup/trading-safety/<day>/`, and
once in 28 days an old day is read back. Log only: no CloudWatch filter matches
STORAGE-GAP-04, so nothing here pages. Each step also leaves a row in
`partition_archive_audit` (`outcome` = `order_records_sealed`,
`state_backed_up`, `restore_drill_passed`, `restore_drill_failed`).

| `source` | Meaning | What to do |
|---|---|---|
| `order_records_day_not_sealed` | Four tries, no complete copy of that day. Its order rows are on one disk | Read the `order_records_attempt` lines before it for the reason. Leave the box up; the next evening tries again for 7 days |
| `order_records_database_lost_rows` | QuestDB holds fewer order rows than S3. The S3 copy was not touched | `docs/runbooks/aws-disaster-recovery.md` §5b step 7 |
| `order_records_restore_failed`, `order_records_restore_day_unreadable` | A day in `restore_order_days` was not put back | Fix what the line names; rows already sent are safe to send again |
| `order_state_missing_here` | This box has no paper book while S3 has one. The book started empty | §5b step 6. Compare with the broker first |
| `order_state_not_copied`, `order_state_unusable` | The newest book has no copy off the box, or cannot be read | S3 reachability, or the order runtime's own `RISK-GAP-01` line |
| `order_records_drill_failed` | A saved day does not read back as recorded; `problems` names each file | Do not delete anything. Compare the file's SHA-256 with its seal |
| `order_records_drill_overdue` | No drill passed for more than 35 days | Same, plus `order_records_drill_not_run` lines |

Switch: `[partition_retention] order_records_enabled = false` stops all of it.
`order_restore_load_enabled` (off) lets the drill also load a sample into
scratch tables `restore_drill_<table>`, which it drops again.

**`source = "brutex_daily_export"` (owner Quote 60, 2026-11-14).** The daily
Brutex export gave up on a day (3 attempts with a 15/30/60-minute backoff;
from 20:50 IST the session day is retried as a catch-up day, without a hold)
and wrote no `DONE`, so Brutex sees the day as not exported. Nothing was
deleted or overwritten. Log-only: no CloudWatch filter matches STORAGE-GAP-04,
and the export adds no page. Each failed attempt is a coded `warn!` with the
same code and the reason (recount mismatch while rows still landed, the
scratch volume under 2 GiB free, S3 unreachable, a content-addressed key
already holding other bytes).
1. Look in S3: `questdb-partitions/_daily/<D>/` lists every attempt's
   `manifest-<n>.json`; a `DONE` there means the day is sealed after all.
2. A later poll or process retries the day as a catch-up day: a past day
   runs once nothing delays it, and anyway (sealed `complete = false`,
   the manifest naming what was pending) once it is 2 days old, so a
   weekend never hides it. A day that still leaves the 7-day window with no
   `DONE` logs `source = "brutex_daily_export_left_window"` (below).
3. Turn it off with `[partition_retention] brutex_export_enabled = false`
   (the archiver keeps sorting only against an existing object, or one it
   cannot rule out, and only outside 08:30-15:45 IST, so it still reuses
   what the export placed; amend records continue for every day that already
   has a `DONE`).

**`source = "brutex_daily_export_left_window"`.** A session day left the
7-day catch-up window with no `DONE`. Logged ONCE PER PROCESS for every
session day up to a week past the window (from 2026-11-14 on), so each boot
and evening-drain restart of that week logs it again (about 7 to 28 identical
lines for one missed day). Brutex never gets that day from the export; its
partitions still reach S3 through the archive and appear as amend records.
Log-only: until a noise-lock row adds a page, the app logs (or Brutex finding
no `DONE`) are the only way the owner learns of a missed export.

**`source = "brutex_daily_export_incomplete"`.** The day was sealed with
`complete = false`; the manifest's `incomplete_reasons` name what was still
pending. On the session day the manifest also names, per arrival-time
table, the hours left out because they could still take rows
(`open_from_ist`, `open_partitions_left_out`; not a reason, `complete` is
unchanged) and, per object, whether its rows are sorted
(`ordered_by_dedup_key`). The possible reasons: `wal_not_applied:<t>` including `partition_archive_audit`,
`spill_pending:<t>`, `wal_backlog:<n>` or `wal_backlog_unreadable` (frames
shed during the session that no replay reached tonight),
`deferred_depth_marks_floor_blocked`, `contract_names_repair_failed`,
`contract_names_repair_pending` (a forced catch-up day after the session
day's midnight, before a repair run reached it), a hard gate on a forced
catch-up day,
`archived_copy_unconfirmed:<t>/<p>`, or `no_ticks_captured` on a forced
catch-up day. DONE is final; later copies appear only as amend records
`_daily/<D>/amend-*.json` (every verified archiver copy of an export-table
partition gets one, a reuse included). Log-only, like the line above.

**Stopped, not failed.** An attempt stops (not counted, nothing sealed)
when the window would close before the next partition could finish (70
minutes, `EXPORT_PARTITION_WORST_SECS`, before 08:30 IST on a session day) or when the scratch volume is
under the after-close depth pass's floor or the disk-pressure line
(`pressure_high_water_pct`, whichever is larger) plus the partition's size (retried
15 minutes later, so the export never pushes the disk toward the 5% line
where pinned WAL segments are deleted, and never holds the quiesce lock a
pressure archive pass needs).
Source: `crates/storage/src/partition_archive/daily_export.rs`,
`crates/app/src/brutex_export_boot.rs`.

## STORAGE-GAP-05 — disk pressure could not be relieved

**Severity: Critical.** Fires ONCE per pressure episode (edge-latched).

**Trigger:** the data volume is at or above `pressure_high_water_pct` and the
pressure-archival loop has run out of things it is ALLOWED to reclaim — either
every partition older than the hard `MIN_HOT_DAYS = 2` floor has already been
archived and dropped, or the remaining ones could not be verified into S3 and
were therefore correctly KEPT.

**What this code means, precisely:** the automated response has stopped on
purpose. It is not a step in a retry — it is the end of what a process is
permitted to decide. The only partitions left are (a) today's and yesterday's,
which are still being written to, so exporting-then-dropping them has a window
in which an arriving tick is lost, or (b) partitions with no verified S3 copy.
Both are data-loss trades. The operator makes those, not the process.

**Why this is Critical and not High:** the next state is a FULL volume, and a
full volume stops every writer — ticks, candles, depth and audit alike. The
failure is not "old data lingers", it is "today's capture stops".

**Triage:**
1. `mcp__tickvault-logs__tail_errors` — the payload names used-%, the
   high-water mark, passes used, and partitions dropped this episode.
2. Partitions dropped > 0 but still above high water ⇒ ingest exceeds what a
   2-day window fits. This is a SIZING problem, not a retention problem.
3. Partitions dropped == 0 ⇒ check S3 first: `aws s3 ls s3://tv-<env>-cold/questdb-partitions/`
   and the `partition_archive_audit` table. A verify failure keeps partitions by
   design, so an S3 outage presents as unrelievable pressure.
4. `SELECT count() FROM partition_archive_audit WHERE ts > dateadd('h', -24, now())`
   — the forensic trail of what was verified and dropped.

**Remedy (operator decision — deliberately NOT automated):**
- **Grow the volume.** gp3 grows ONLINE in one command
  (`aws ec2 modify-volume --volume-id <id> --size <GB>`, then grow the
  filesystem). `variables.tf` permits up to 200 GB today. It can NEVER shrink,
  so growing is the one-way door — size to the measurement, not the fear.
- **Reduce ingest scope** — the depth pools are the heaviest writers by an
  order of magnitude (`depth_hot_days`, and the instrument sets themselves).

**What you must NOT do:** lower `MIN_HOT_DAYS` below 2, or hand-drop a
partition that has no verified S3 copy. The first re-opens the count→drop race
on a partition that is still being written; the second is the deletion this
whole chain exists to prevent.

**Source:** `crates/storage/src/disk_pressure.rs` (decision function),
`crates/app/src/disk_pressure_boot.rs` (the supervised loop),
`crates/storage/src/partition_archive.rs` (the unchanged verified drop path).

**2026-11-06 incident (archiver export blocked writes) — regression check.**
On 2026-11-06 the pressure pass's `/exp` exports held QuestDB's one HTTP
thread for minutes, and ILP writes and `/exec` probes waited behind them
(BOOT-01 lines, reconnects, tick rows rescued to spill). PR DP gave QuestDB
its own HTTP workers (3, export limit 2) and gated the in-session pass. The
weekly chaos lane re-checks the worker side against a real QuestDB started
from the compose file (plan item TG-4): it exports a seeded `market_depth`
hour while writing ticks and probing `/exec`, and fails if a write takes over
5 s or a probe over 2 s. A red run means exports are blocking writes again:
check `QDB_HTTP_WORKER_COUNT` and `QDB_HTTP_EXPORT_CONNECTION_LIMIT` in
`deploy/docker/docker-compose.yml` (workers must stay above the export
limit). Run it by hand with:

```text
docker compose -f deploy/docker/docker-compose.yml up -d tv-questdb
TV_QDB_REAL_HTTP=127.0.0.1:9000 TV_QDB_REAL_REQUIRED=1 cargo test -p tickvault-storage \
    --lib tg4_archiver_export_contention -- --ignored --nocapture
```

Starting QuestDB with `TV_QDB_HTTP_WORKERS=0` (the pre-fix setting) should
make it fail; that has not been tried yet.

## DISK-WATCHER-01 — spill disk-health watcher respawned (zero-tick-loss PR-5, G3)

**Trigger:** the spill disk-health watcher task
(`spawn_spill_disk_health_watcher`) exited — panic or external cancel — and
the supervisor (`spawn_supervised_spill_disk_health_watcher`) caught the
death, logged it, incremented `tv_disk_watcher_respawn_total{reason}`, and
respawned the watcher after a short backoff so disk-free monitoring
continues. The watcher is the early-warning for the single highest-risk
gap in the zero-loss chain ("disk full **and** QuestDB down at once"), so
losing it silently — the pre-PR-5 behaviour, where the handle was bound to
`_` in `main.rs` — meant the operator could lose `tv_spill_dir_free_bytes`
visibility with no signal. Severity::Low (the respawn self-heals); the
CloudWatch alarm `tv-<env>-disk-watcher-respawn` pages only on a *flapping*
watcher (Sum > 0 over 5m), not on a benign one-off.

**Why mirror WS-GAP-05 and not just restart the app:** the watcher is
stateless and cheap to respawn, and monitoring MUST keep running — a single
panic should not take disk visibility offline until the next manual restart.
This is the same supervisor pattern as the WS-GAP-05 pool supervisor.

**Triage:**
1. `mcp__tickvault-logs__tail_errors` — search for `DISK-WATCHER-01`; the
   event carries `reason` (`panic` / `cancelled` / `clean_exit` / `unknown`)
   and the spill `path`.
2. `reason="panic"` repeating → a real bug in `probe_disk_free_bytes` or the
   watcher loop (it has no `unwrap`/`expect`, so investigate the `df`
   shell-out path + parse). Inspect `data/logs/errors.jsonl.*` for the panic
   backtrace immediately preceding the DISK-WATCHER-01 line.
3. `reason="cancelled"` at shutdown → benign (the runtime is tearing down).
4. A sustained non-zero `tv_disk_watcher_respawn_total` rate (the CloudWatch
   alarm fired) with no obvious bug → restart the app to reset the watcher
   from a clean state.

**Auto-triage safe:** YES (Severity::Low; respawn already restored
monitoring — the operator inspects the `reason` + backtrace at leisure).

**Source:** `crates/storage/src/disk_health_watcher.rs::spawn_supervised_spill_disk_health_watcher`,
`crates/common/src/error_code.rs::DiskWatcher01Respawned`. Boot wiring:
`crates/app/src/main.rs` (the `_disk_health_watcher_supervisor` spawn).

### 2026-10-01 note — order and P&L audit rows go to disk when QuestDB is down (audit PR42b)

A failed flush of `order_audit`, `pnl_audit` or `order_leg_pnl` no longer throws the rows
away. They are written to `data/spill/audit/<table>/` and one drain task per table sends them
to QuestDB once it answers (at once, then every 60 s). Each step logs AUDIT-06:

- "written to the disk tier, not lost" — the rows are on disk and will be replayed. Nothing to do.
- "QuestDB is not accepting the <table> spill backlog" — logged once per episode while the
  replay keeps failing. DO: check QuestDB health (`make doctor`); the rows wait on disk.
- "rows have waited on local disk for at least 1800s" — the oldest waiting file is 30 minutes
  old (a file left from before the last start counts from that start). This pages once per
  backlog episode: the order-audit chain-loss alarm for the order-side tables
  (`tv_order_audit_persist_errors_total{stage="spill_backlog"}`), and since 2026-12-25
  `audit-rows-lost` for every other table (`tv_audit_spill_backlog_stuck_total{table}`; noise lock
  §2.26 row 4). A replay round that could not finish no longer pages by itself. The rows are kept,
  not lost.
  DO: check QuestDB health and whether `/write` accepts rows for that table.
- "the disk tier refused the batch" — the waiting files reached 64 MiB or 50,000 (quarantine
  is not counted), or the write failed. These rows ARE lost and reach the order-audit
  chain-loss alarm (`tv_order_audit_rows_discarded_total` for `order_audit`,
  `tv_order_audit_chain_lost_total` for the two P&L tables). DO: check disk space and why the
  backlog is not draining.
- "QuestDB permanently refused an audit spill file" — the file moved to `quarantine/` and its
  rows count as lost. DO: read the file by hand; it is kept, never deleted.
- "never finished (crash between write and rename)" — a `.tmp` file older than one hour was set
  aside in `quarantine/` and its rows count as lost. DO: read it by hand.

Counters (box only, not shipped): `tv_audit_spill_rows_total{table}`,
`tv_audit_spill_replayed_rows_total{table}`, `tv_audit_spill_refused_rows_total{table}`,
`tv_audit_spill_quarantined_rows_total{table}`, `tv_audit_spill_replay_failed_total{table}`.
Before replaying a backlog the drain re-runs the table's own create-and-DEDUP step, so a boot
whose first attempt failed cannot let the replay create the table without its DEDUP key.
Honest limit: the daily reconcile counts a spilled row as appended while it is still on disk;
the 30-minute backlog page is what covers that window.
