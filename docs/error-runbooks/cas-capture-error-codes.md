# CAS Capture Error Codes

Log-only operational error codes for DhanHQ v2.6 Closing Auction Session (CAS) live capture on MainFeed Socket 0 (`15:30–15:40 IST` on regular sessions; dynamic calendar window on Muhurat days).

> **Paging policy:** `CAS-CAPTURE-01` is `Severity::Medium` and **log-only** (no CloudWatch metric filter, no SNS/Telegram page — respects the CloudWatch filter budget and Dhan noise lock). Operators monitor CAS capture via `GET /api/debug/speed-health`, `GET /api/debug/cas`, local Prometheus metrics (`tv_cas_*`), and Grafana Cloud QuestDB panels over `cas_snapshots`.

---

## `CAS-CAPTURE-01` — Closing Auction Session Capture Anomaly

- **Variant:** `ErrorCode::CasCapture01Anomaly`
- **Severity:** `Medium` (log-only; emitted at `ERROR` level so every event lands in `errors.jsonl`, `errors.summary.md`, MCP `tail_errors` / `list_novel_signatures`, and `.claude/triage/error-rules.yaml`, with zero CloudWatch metric filters and zero SNS/Telegram pages)
- **Trigger conditions (`stage` field — exact source strings):**
  - `stage = "breaker_804"` — Dhan returned disconnect code `804` (subscription cap exceeded) while the Socket-0 CAS overlay (`RequestCode: 23`) was armed or in flight. The 804 safety circuit-breaker latched `CAS_ABORTED_SESSION_DAY` for the IST trading day and cleared the CAS overlay BEFORE Socket 0's one-shot respawn, so continuous F&O and spot feeds recover uninterrupted without double-804 parking.
  - `stage = "disconnect_805"` / `stage = "disconnect_806"` — Socket 0 received disconnect `805` (connection cap) or `806` (Data API not subscribed / entitlement lapse) while the CAS overlay was armed/active; overlay cleared and abort disconnect code recorded on `GET /api/debug/cas` and `/dashboard`.
  - `stage = "refused_respawn_used"` / `stage = "above_cap"` / `stage = "invalid_segment"` — Socket 0 refused `RequestCode: 23` fail-closed before putting any bytes on the wire.
  - `stage = "cas_subscribe_wire_failed"` / `stage = "cas_unsubscribe_wire_failed"` / `stage = "cas_replay_wire_failed"` / `stage = "cas_payload_build_failed"` — Paced CAS wire write (`23`, `24`, or overlapping `IDX_I` `18 -> 17` restore) or JSON payload build failed/timed out. On an `IDX_I` `17` restore failure, Socket 0 triggers `ConnEvent::SubscribeFailed` to redial and restore live index quotes through `15:45 IST`.
  - `stage = "cas_subscribe_outcome"` / `stage = "cas_subscribe_ack_timeout"` / `stage = "cas_subscribe_send_timeout"` / `stage = "cas_unsubscribe_outcome"` / `stage = "cas_unsubscribe_ack_timeout"` / `stage = "cas_unsubscribe_send_timeout"` / `stage = "cas_mid_boot_skipped"` / `stage = "socket0_closed_mid_window"` — Scheduler orchestration anomaly on Socket 0.
  - `stage = "zero_packets_session"` — End-of-window (`15:41:00 IST`) daily audit observed `0` CAS packets across the full window despite successful `RequestCode: 23` subscribe and no `804` breaker trip (indicates silent Data API Pro Traders entitlement lapse or upstream feed blackout).
  - `stage = "conservation_mismatch"` — End-of-window (`15:41:00 IST`) daily audit detected `delta_rows_staged > delta_rows_encoded + delta_rows_spilled + delta_dlq_rescued`.
  - `stage = "cas_row_dropped"` — Malformed CAS row rejected before ILP staging (`reason = "non_finite" | "security_id_width" | "non_positive_ts"`), power-of-two throttled.
  - `stage = "cas_dlq_write_failed"` — Tier-3 `data/dlq/cas/cas_v1-YYYY-MM-DD.ndjson` rescue write failed (disk full or I/O error).
  - `stage = "cas_ensure_client_build"` / `stage = "cas_ensure_ddl"` — Boot DDL ensure for `cas_snapshots` failed; live CAS rows are held safely in `data/spill/ticks/held-cas_snapshots-*.ilp` until the table is keyed.
- **Investigation steps:**
  1. Query `GET /api/debug/cas` (bearer-gated) and `GET /api/debug/speed-health` ("Closing auction (CAS)" section) to inspect live packet counts, 804/805/806 abort status, last-packet age, and unsaved/DLQ counters.
  2. Query QuestDB `SELECT kind, count() FROM cas_snapshots WHERE ts >= date_trunc('day', dateadd('m', 330, now())) GROUP BY kind;` (or via MCP `questdb_sql`) to verify stock (`Code 9`) and index (`Code 10`/`11`) rows landed.
  3. Confirm DhanHQ Data API for Pro Traders (`₹999/mo`) subscription is active if `stage = "zero_packets_session"` or `stage = "disconnect_806"` fires.
  4. Verify raw `MainFeed` frames are intact in `data/ws_wal/` (TVW4 WAL captures all CAS binary frames transparently for deterministic replay) and inspect `data/dlq/cas/cas_v1-*.ndjson` if `dlq_rescued > 0`.
