# CAS Capture Error Codes

Log-only operational error codes for DhanHQ v2.6 Closing Auction Session (CAS) live capture on MainFeed Socket 0 (`15:30–15:40 IST` on regular sessions; dynamic calendar window on Muhurat days).

> **Paging policy:** `CAS-CAPTURE-01` is `Severity::Medium` and **log-only** (no CloudWatch metric filter, no SNS/Telegram page — respects the CloudWatch filter budget and Dhan noise lock). Operators monitor CAS capture via `GET /api/debug/speed-health`, `GET /api/debug/cas`, local Prometheus metrics (`tv_cas_*`), and Grafana Cloud QuestDB panels over `cas_snapshots`.

---

## `CAS-CAPTURE-01` — Closing Auction Session Capture Anomaly

- **Variant:** `ErrorCode::CasCapture01Anomaly`
- **Severity:** `Medium` (log-only)
- **Trigger conditions (`stage` field):**
  - `stage = "abort_804"` — Dhan returned disconnect code `804` (subscription cap exceeded) while the Socket-0 CAS overlay (`RequestCode: 23`) was armed or in flight. The 804 safety circuit-breaker latched `cas_aborted_for_session` for the IST trading day and cleared the CAS overlay BEFORE Socket 0's one-shot respawn, so continuous F&O and spot feeds recover uninterrupted without double-804 parking.
  - `stage = "subscribe_refused"` — Socket 0 refused `RequestCode: 23` fail-closed (e.g. `respawn_used` already spent, `ROTATION_HALTED` active from an 805 episode, or zero remaining spare capacity under the 5,000-instrument cap).
  - `stage = "wire_write_failed"` — A paced CAS subscribe (`23`) or unsubscribe (`24`) batch write timed out or failed on the wire.
  - `stage = "dlq_write_failed"` — Tier-3 `data/dlq/cas/cas_v1-*.ndjson` rescue write failed (disk full or I/O error).
  - `stage = "conservation_mismatch"` — End-of-window CAS conservation check detected packets decoded by the drain that did not match rows persisted/spilled/DLQ-rescued.
- **Investigation steps:**
  1. Query `GET /api/debug/cas` (bearer-gated) and `GET /api/debug/speed-health` ("Closing auction (CAS)" section) to inspect live packet counts, 804 abort latch status, and last-packet timestamp.
  2. Query QuestDB `SELECT kind, count() FROM cas_snapshots WHERE ts >= date_trunc('day', dateadd('m', 330, now())) GROUP BY kind;` to verify stock (`Code 9`) and index (`Code 10`/`11`) rows landed.
  3. Confirm DhanHQ Data API for Pro Traders (`₹999/mo`) subscription is active if `0` CAS packets arrive across `15:30–15:40 IST` with `cas_feed_enabled = true`.
  4. Verify raw `MainFeed` frames are intact in `data/ws_wal/` (TVW4 WAL captures all CAS binary frames transparently for deterministic replay).
