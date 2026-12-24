# Tick Spill Replay — Error Codes (TICK-SPILL-01)

> **Authority:** CLAUDE.md > `operator-charter-forever.md` §F >
> `zero-loss-guarantee-charter.md` §1 > this file.
> **Companion code:** `crates/storage/src/tick_spill_replay.rs`.
> **Related:** `HOT-PATH-02` (the rescue that created the file),
> `WS-GAP-03` (the flush failure that triggered the rescue).

---

## §0. What the spill tier is for, and the half nobody had exercised

When an ILP flush to QuestDB fails, the writer rescues the buffered rows to a
spill file rather than dropping them. That is the guarantee: **a failed flush
costs disk, not data.**

It has a second half. The file has to be *replayable*. A malformed file is
refused with an HTTP 4xx, and no amount of retrying changes a malformed byte —
so the drain, which stopped the whole round on any failure, retried it forever
and never reached anything behind it.

## §1. TICK-SPILL-01 — a spill file was permanently refused and quarantined

`ErrorCode::TickSpill01FileQuarantined` (`code_str() == "TICK-SPILL-01"`).
**Severity:** High. **Auto-triage safe:** YES — the file is already set aside
and the queue is already moving; the operator decides what to salvage.
**Delivery:** the coded line is log-sink-only, but the same event pages through
its counters (§3).

**Trigger.** QuestDB answered a replay chunk with a permanent refusal: HTTP
400, 413 or 422 only (`is_permanent_refusal`; corrected 2026-12-24, this used
to say any 4xx except 408 and 429). Any other status, 401, 403 and 404 from a
misconfigured endpoint included, takes the retry path: the file STAYS in the
spill folder and the round stops, to be tried again next round. When earlier
chunks of the file were accepted in the same round, or are not confirmed yet,
the move waits until they are confirmed. The file is MOVED to `<spill_dir>/quarantine/` and
the drain continues to the next file.

**The incident that created this code (2026-08-25).** After a disk-full halt,
two tick spill files sat on disk:

| File | Size | Contents |
|---|---:|---|
| `ticks-dhan-496566.ilp` | 401 KB | 1,293 lines, **one** of them torn |
| `ticks-dhan-496567.ilp` | 512 MB | **1,662,318 lines, every one intact** |

`tv_tick_spill_replayed_bytes_total` read **0**. `tv_tick_spill_replay_failed_total`
climbed by one every five minutes. The 512 MB file was **never once attempted**,
because the 401 KB file ahead of it was refused every round and the round
stopped there.

Manual recovery filtered the small file to well-formed lines (1,292 of 1,293
survived) and posted both: **all 1,662,318 ticks went in, 9 of 9 chunks
accepted.** Nothing in the big file had ever been wrong.

**Where the tear came from — and it is the uncomfortable part.** The spill
file is appended to. During the disk-full window one append was PARTIAL: a
line was cut mid-field and the next buffer's first line ran into it, producing
the token `lasticks` (a truncated `last_trade_qty` fused to the next
`ticks,segment=`). So the rescue path corrupted its own output under exactly
the condition it exists to survive. **That writer-side defect is NOT fixed by
this code** — this code stops one torn file from taking the backlog with it.
Repairing the append itself is separate and still open.

### §1.1 Since 2026-10-04 (PR17): one bad LINE no longer costs the file

When QuestDB permanently refuses a chunk, the replay first looks for the
refused lines: it splits the chunk at line boundaries and re-POSTs each half,
down to single lines (`isolate_refused_lines`, at most 64 refused lines per
chunk and `replay_max_isolation_posts` POSTs: 2 × 65 × the bisection depth,
2,210 for a full chunk; it was a fixed 1,024 before 2026-10-26). Every accepted half is in the database. The lines
still refused on their own are appended to
`<spill_dir>/quarantine/<file>.rejected-lines` (synced, never deleted by the
replay, uploaded to the cold bucket like every quarantined file) and the file
keeps draining. A torn tail after good rows (the crash shape) is handled the
same way, with a newline added in the kept file.

The same `TICK-SPILL-01` line is logged, naming the line count instead of a
moved file. The whole file is still quarantined, exactly as above, when no
row of the file was accepted (the refusal is likely about the table, not a
line) or when either cap is reached. Triage of a `.rejected-lines` file is
§2 step 2 on that file; it holds only the refused lines.

Two more kinds of file are NOT refusals:

- `held-<table>-*.ilp` in the spill folder: rows of a table this process has
  not ensured yet. They wait there and replay once it is
  (`tv_spill_replay_held_total`).
- `quarantine/<file>.below-floor-lines`: rows older than the market-data
  floor. They are kept and never posted.

## §2. Triage

1. `mcp__tickvault-logs__tail_errors` — find `TICK-SPILL-01`. It names the
   quarantined path, the HTTP status and the byte count.
2. Find the actual bad line. Post a slice and read QuestDB's own error, which
   names the line number and the column:
   ```
   curl --data-binary @<quarantined-file> http://127.0.0.1:9000/write
   ```
   A genuine cast error (`FLOAT to column type: LONG`) usually means a torn
   line, not a wrong writer — check whether the line is truncated before
   concluding the schema is wrong.
3. Salvage the rest. Keep only well-formed lines, then re-post. Safe to
   repeat: the `ticks` dedup key carries `capture_seq`, so duplicates collapse.
   ```
   awk '{ n=gsub(/ticks,segment=/,"&");
          if (n==1 && index($0,"ticks,segment=")==1 && $0 ~ / [0-9]{15,}$/) print }' \
     <quarantined-file> > clean.ilp
   split -l 200000 -d clean.ilp part-
   for p in part-*; do curl --data-binary @"$p" http://127.0.0.1:9000/write; done
   ```
   The `n==1` test matters: a fused line starts correctly and ends correctly
   and is still malformed in the middle, so a naive prefix/suffix filter
   passes it through.
4. Confirm: `select count() from ticks` should rise by the kept-line count.

### §2.1 Depth files (`.dspl`) are framed: never post them by hand (2026-12-24)

Everything above is about TEXT files (`.ilp`). Since 2026-10-09 the depth spill
writes `data/spill/depth/depth-<feed>-<hour>.dspl`: each batch behind a 16-byte
binary header, and the batch itself can be binary too. `curl` and `awk` cannot
read it.

| File | What it is | What to do |
|---|---|---|
| `data/spill/depth/*.dspl` | rescued depth rows, not in the database yet | Nothing. The app replays them every five minutes, outside 08:00–15:45 IST |
| `quarantine/<file>.rejected-records` | whole batches the database refused, still framed | Fix the cause named in the log line first (usually the table), then put the batches back as below |
| `quarantine/<file>.corrupt-bytes` | bytes that form no valid batch (a torn write or a damaged disk block) | Keep the file. There is no tool that reads it; the same packets are in the frame log (`raw-frames/`) |

To put refused batches back, copy the file into the spill folder under a new
name that ends in `-<hour>.dspl`, with the same hour number:

```
cd /opt/tickvault/data/spill/depth
cp -n quarantine/depth-dhan-<hour>.dspl.rejected-records depth-dhan-again-<hour>.dspl
```

The next replay round reads it like any other depth file. Sending a row twice
is safe: the depth keys carry `capture_seq`. A batch refused again goes back to
`quarantine/` with a new `TICK-SPILL-01` line, so the cause is not fixed.

## §3. What this does NOT do

- It does not repair the file. Quarantine MOVES, never deletes — the surviving
  lines are the point, and a rescue tier that destroys what it cannot parse is
  worse than the loss it exists to prevent.
- It does not fix the partial-append tear (§1).
- The `TICK-SPILL-01` line itself does not page (the exemption in
  `error_code_alarm_coverage_guard.rs` records that as a choice). The event
  DOES page through its counters: a quarantined file through
  `tv-<env>-tick-spill-quarantined`
  (`tv_tick_spill_replay_quarantined_total`), a refused line through the
  `market-data-refused` loss-group alarm
  (`tv_tick_spill_replay_lines_rejected_total`).
- A 5xx or a transport error still stops the round, unchanged. That rule is
  correct for a struggling server — pushing a backlog at one is how a bounded
  tick loss becomes an unbounded outage. The fix is only that a *payload*
  problem no longer borrows the *server* problem's behaviour.

## §4. Counters

| Counter | Meaning |
|---|---|
| `tv_tick_spill_replay_quarantined_total` | files permanently refused and set aside |
| `tv_tick_spill_replay_failed_total` | transient failures; the round stopped, file retried |
| `tv_tick_spill_replayed_bytes_total` | bytes QuestDB accepted |
| `tv_tick_spill_replay_lines_rejected_total{dir}` | single lines refused inside an otherwise accepted chunk, kept in `<file>.rejected-lines` (PR17) |

A steady `failed` with a flat `replayed_bytes` was the live signature of the
blocked queue. After this change that shape means a genuinely unhealthy
database; a poison file shows up as `quarantined` instead.

2026-12-24: after three whole files of one table are refused in a row with the
same status, no more files of that table are set aside, in that round or any
later one. They wait in the spill folder (`source = "spill_table_still_refused"`,
one line a round, `failed` +1) and drain once QuestDB takes a row of that table
again. Fix the table or the endpoint; a restart sets up to three more aside.
