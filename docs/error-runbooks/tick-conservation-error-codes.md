# Daily Tick Conservation Check — Error Code (TICK-CONSERVE-01)

> **Authority:** CLAUDE.md > `operator-charter-forever.md` > this file.
> **Plan item:** K4 in `.claude/plans/active-plan-audit-2026-10-20.md` (PR K, APPROVED).
> **Companion code:** `crates/app/src/tick_conservation.rs` (the check and the
> boot crash-gap row), `crates/storage/src/tick_conservation_ledger.rs` (the
> process-side counts), `crates/storage/src/tick_conservation_audit_persistence.rs`
> (the `tick_conservation_audit` writer), `crates/storage/src/wal_last_receipt.rs`
> (the previous process's last WAL receipt), and
> `crates/common/src/error_code.rs::TickConserve01DailyMismatch`.
> **History:** the 2026-06-10 audit and its code were retired on 2026-07-18
> because nothing wrote `ticks` then; the retired runbook is
> `docs/rules-archive/tick-conservation-audit-error-codes.md`. The Dhan live lane
> writes `ticks` again, so the check is back in a smaller shape.

## What the check does

Once per trading day at **15:50 IST** (five minutes after the `ticks` persist
window closes at 15:45; both were five minutes earlier before 2026-12-07), on its own task, it compares:

| Input | Source |
|---|---|
| accepted | Dhan `ticks` and `tick_quotes` rows appended for today (one relaxed add per row, in process) |
| database | Sum of today's Dhan row counts from `ticks` and `tick_quotes` (30 s timeout per query). Both must be readable. |
| not landed | rows counted as spilled, failed or handed to the WAL replay (the sites that increment `tv_ticks_dropped_total`) |

and writes one row to `tick_conservation_audit` (DEDUP `ts, trading_date_ist, feed`).

| verdict | reason | meaning |
|---|---|---|
| `match` | `exact` | the positive accepted and database counts agree for the full day |
| `unverified` | `within_counted_losses` | fewer rows are visible than accepted. The process-wide spill, failure and deferral count could cover the difference. Earlier versions stored this reason with verdict `match`. |
| `mismatch` | `unexplained_shortfall` | accepted buffer writes exceed stored rows by more than the spill, failure and deferral counter explains |
| `mismatch` | `extra_db_rows` | the table holds more of today's Dhan rows than this process accepted |
| `unverified` | `count_unreadable` | the count query failed, timed out or returned a bad body; never a mismatch |
| `unverified` | `no_rows` | nothing accepted and nothing stored; a zero baseline proves nothing |
| `partial` | `process_started_mid_day` | this process started at or after 09:00 IST (or on another day); it knows only its own rows, so no mismatch is claimed |

For a mismatch, an unreadable count or a shortfall within counted losses, the
check makes at most three reads in total, 120 s apart. QuestDB counts a row
after its WAL is applied. A `no_rows` baseline settles immediately.

When those reads end with no answer from the database (`count_unreadable`,
`destination_wal_unverified`, `admissions_changed`, `archive_coverage_unknown`),
the row is written as it stands and the same three reads are made again every
10 minutes until they answer or 23:00 IST passes (since 2026-12-24). The answer
is a second row for that day: the newest row (`order by ts desc`) is the day's
verdict. A process that stops before the database answers leaves the first row.

A server that died after the close and came back the next day gets the lost
day's row at its first start, marked `partial`.

## TICK-CONSERVE-01 — the day did not reconcile

**Severity:** High. **Auto-triage:** No (a data verdict the operator judges).
**Delivery:** log only. No CloudWatch filter, no EMF name, no alarm, no
Telegram (`dhan-rest-only-noise-lock-2026-07-14.md`).

**Triage:**
1. `select * from tick_conservation_audit order by ts desc limit 5` — the
   numbers behind the verdict (`accepted_rows`, `db_tick_rows`,
   `not_landed_rows`, `shortfall`, `count_reads`).
2. For `unexplained_shortfall`, check `wal_tables()` for suspended tables or
   outstanding transactions. Repeat the dated, feed-filtered count on both
   `ticks` and `tick_quotes` after apply catches up. Record both counts and
   the read time alongside the original receipt. Check `tv_ticks_lost_total`,
   `tv_wal_shed_frames_lost_total` and the day's `HOT-PATH-02` lines.
   Compare eligible captured keys with stored keys in the same interval to
   identify missing records. Both tables deduplicate by timestamp, feed,
   segment, security ID and capture sequence. Offering an existing key again
   increases accepted writes while the database can still hold one row.
   Replay telemetry counts frames, each of which can contain several packets.
3. `extra_db_rows`: another writer stamped `feed='dhan'` on today's rows (a
   second process, or a WAL replay of a frame this process also wrote). Check
   for `RESILIENCE-01` and the boot's replay log line.

## The boot crash-gap row (`feed_gap_audit`, `reason = process_down`)

At boot inside the session (09:15 to 15:45 IST) on a trading day, the downtime
since the previous process's last WAL receipt is written as one
`feed_gap_audit` row: `ws_type = main_feed`, `connection_index = -1` (the
whole process, never a socket slot), `dhan_code = -1`. A previous frame from
before today's 09:15 open starts the gap at the open. Nothing is written
outside the window, with no previous frame on disk (every segment pruned, or
only pre-v3 records), or for a gap of 5 s or less. A failed write is a coded
`STORAGE-GAP-03` line.

## Was every message readable that day? (2026-12-24)

The same daily row carries what the live drain read and could not read:
`decode_messages`, `decode_packets`, `decode_unreadable`, `decode_cut_short`,
`decode_skipped`, `decode_bytes_lost`, `decode_size_mismatch`, and for ticks
read whole that left no row `decode_bad_price`, `decode_bad_time`,
`decode_not_saved`. Reading was perfect when all but the first two are 0:

`select trading_date_ist, verdict, decode_messages, decode_packets,
decode_unreadable, decode_cut_short, decode_skipped, decode_bytes_lost,
decode_size_mismatch, decode_bad_price, decode_bad_time, decode_not_saved
from tick_conservation_audit order by ts desc`

They count the day up to the check. A restart keeps them: the counts are saved
about once a minute to `data/state/decode-day.counts` and read back at start, so
a crash loses at most the last minute's counts (a failed save logs
`STORAGE-GAP-03`, stage `decode_day_save`). Messages re-read from the raw
recording are not counted. Rows from before that date are NULL.

## Honest limits

The daily task writes the complete original ILP row to
`data/spill/audit/tick_conservation_audit/` before attempting database
delivery. It confirms the schema and DEDUP key, then sends the row. A database
acknowledgement permits removal of the journal file. A refused schema or a
lost write acknowledgement leaves the file available after a restart. Every
minute, the drain checks the schema before each file and submits its original
timestamp, day and feed. QuestDB uses those keys to collapse repeat submissions.

`STORAGE-GAP-03` at `tick_conservation_audit_queued` means the receipt is
on disk and database delivery is unconfirmed. At `tick_conservation_audit_write`,
check the database and spill directory using the logged row identity. If both
destinations fail, the daily task keeps the original receipt in memory and
waits a minute after each failed write before trying again. New attempts stop at
IST midnight on the audited date. An in-flight write can finish after midnight.
If both destinations still refuse the receipt, the task logs `tick_conservation_audit_retry_expired` with
the original fields so the next day can run. A process exit before either
destination accepts the receipt also ends the in-memory retry. The
table-labelled spill, replay, refusal and quarantine counters track the outcome.
The shared audit drain uses `AUDIT-06` and the existing order-audit alarms
for a stale backlog or permanent refusal. Check the table and source labels
to identify conservation receipts.

A crash before journal publication can still leave no receipt. Full storage,
quota or an I/O error can prevent journaling. In that case the task attempts a
direct write if the database confirms its schema. Directory sync failure
after rename weakens power-loss durability. Schema confirmation and the
subsequent ILP request are separate operations, so coordinate database
restores or manual schema changes with the writer. Permanent rejections use
the audit quarantine. Preserve outstanding files across restarts and
rollbacks. These records describe daily counts. Use the tick and WAL checks
for individual price updates.

- The not-landed total spans the life of the process and can include
  `feed_aux_packets` from a rescued batch. It cannot identify which of today's
  rows are missing. Check WAL apply and replay progress when a shortfall
  remains after the last read. Even equal counts do not verify row identities.
- Frames lost before the drain folded them (`tv_ticks_lost_total`) were never
  accepted, so this check cannot see them; the WAL and its own counters do.
- The previous process's last receipt is the receipt of the record with the
  highest sequence, which can differ from the latest receipt by the
  cross-socket reorder slack (under a second).
- `process_down` measures the gap between processes only; a socket gap inside
  a running process is its own `feed_gap_audit` row from the lifecycle stream.
