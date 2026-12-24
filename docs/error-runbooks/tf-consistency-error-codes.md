---
paths:
  - "crates/common/src/error_code.rs"
  - "crates/app/src/tf_consistency_boot.rs"
  - "crates/storage/src/tf_consistency_audit_persistence.rs"
  - "crates/common/src/config.rs"
---

# Daily Timeframe-Consistency Verifier — Error Codes (TF-VERIFY-01 / TF-VERIFY-02)

> **Authority:** CLAUDE.md > `operator-charter-forever.md` §C/§F >
> `live-feed-purity.md` (read-only over `candles_*`; writes ONLY its own
> audit table) > this file.
> **Operator directive (2026-07-13, verbatim):** *"how will you guarantee
> that all our defined timeframes internally are correct — how do you
> identify whether any miscalculation or data issues"*.
> **Companion code:** `crates/app/src/tf_consistency_boot.rs`
> (grid + recompute + compare + scheduler + supervised dual-spawn),
> `crates/storage/src/tf_consistency_audit_persistence.rs`
> (the `tf_consistency_audit` table DDL + ILP-over-HTTP writer),
> `crates/common/src/error_code.rs::ErrorCode::{TfVerify01MismatchFound,
> TfVerify02RunDegraded}`.
> **Cross-ref:** `crates/common/tests/error_code_rule_file_crossref.rs`
> requires this file to mention every `TfVerify0*` variant verbatim —
> `TF-VERIFY-01`, `TF-VERIFY-02`, `TfVerify01MismatchFound` and
> `TfVerify02RunDegraded` appear below.

---

## §0. Why these codes exist (the internal-correctness answer)

The 21-TF aggregator seals every higher-timeframe candle from live ticks and
persists it to the per-TF `candles_<tf>` tables. Nothing previously proved,
after the fact, that a stored `candles_5m` row actually equals the aggregate
of its five stored `candles_1m` rows — an aggregator bug, a seal-boundary
regression, a late-tick refold miss, or a write-side corruption would be
invisible until a strategy consumed the wrong bar. The verifier closes that:
at **15:40 IST** each trading day it recomputes every higher-TF candle
(**19 TFs: 2m..4h** — M1 is the baseline itself; D1 is historical-only per
`live-feed-purity.md` rule 10) from the stored `candles_1m` rows and
compares field-by-field against the stored TF tables, per feed:

- **`feed='dhan'` verifies TODAY** — stable after the 15:30:05 IST
  close-time force-seal.
- **`feed='groww'` verifies the PREVIOUS trading day** — Groww has no
  close-time force-seal; its session-tail buckets would only seal at the
  IST-midnight force-seal, which **NEVER RUNS on the prod schedule**: the
  box auto-stops at 16:30 IST and the bridge resumes from a persisted
  NDJSON offset, so the tails are never rebuilt. The Groww catch-up seal
  additionally requires a window end E ≤ watermark − 60s
  (`CATCHUP_SEAL_LATENESS_MARGIN_SECS_GROWW`, mirrored as the verifier's
  `GROWW_CATCHUP_MARGIN_SECS` with an equality tripwire test) with a max
  pre-close watermark of 15:29:59 — so EVERY Groww window whose effective
  end lands within 60s of the 15:30:00 close is STRUCTURALLY absent
  (refuter round 2, 2026-07-13): every TF's FINAL session window
  (including the M30/H1–H4 finals whose natural bucket end falls at
  15:45–17:15) **plus e.g. the 2m PENULTIMATE `[15:27, 15:29)` window
  (E = 15:29:00)**. An ABSENT Groww row on such a window takes the
  NON-PAGING **`tail_unsealed`** carve-out
  (`tv_tf_verify_tail_unsealed_total` counter + the Telegram note "N
  Groww end-of-day buckets are not sealed by design — not verified"; no
  audit row, no page). A PRESENT Groww tail row is sealed data and is
  compared normally; earlier Groww windows keep full paging
  classification, and Dhan finals are never carved out (the close-time
  force-seal covers them). **Operator data-completeness insight (flagged):
  on the production schedule the Groww tail TF buckets NEVER persist —
  the last ~1–5 minutes of each session exist only in the 1m/live record
  for Groww higher TFs until the schedule or a close-time Groww seal
  changes that.**

The bucket grid is REIMPLEMENTED independently in the verifier (windows
`[09:15:00 + k·S, min(+S, 15:30:00))`, final partial buckets truncated at
close) and tripwire-tested against `TfIndex::bucket_start` + hand-typed
literals — so a shared-bug in the aggregator's own grid cannot vacuously
self-verify. Comparison is exact: OHLC via integer paise, volume exact i64
(checked-add overflow → degraded), `tick_count` divergence is SOFT
(counter only). D1 and always-on/GIFT-Nifty cells are excluded and counted
(`tv_tf_verify_excluded_total{reason="d1"|"always_on"|"out_of_session"}`).
The always-on exclusion is **state-independent** (H2 fix): an instrument
is excluded when it is in the process-global `always_on::current()` set
(reason `always_on`) OR when its parsed 1m rows for the target day carry
ANY timestamp outside [09:15:00, 15:30:00) IST (the DATA-derived rule —
its own reason `out_of_session`, refuter round 2, so the two arms are
never conflated) — only always-on instruments can have out-of-session 1m
rows (the aggregator session gate blocks everyone else), so the exclusion
holds even on FAST crash-recovery boots where the registration set is
never initialized. It is applied BEFORE any classification (including
`off_grid_ts`) **and BEFORE the Query-A truncation tripwire (refuter
round 3)**: GIFT Nifty's ~21h day (~1,260 1m rows) exceeds the 500-row
1m LIMIT, so classifying truncation first would have made every FAST-arm
boot a guaranteed daily Degraded page. The exclusion is still sound on a
TRUNCATED row set — the session window holds at most 375 1m rows (< the
500 LIMIT, test-pinned), so a truncated (≥ LIMIT-row) response
necessarily contains out-of-session rows, and under the query's
`ORDER BY ts ASC` the pre-open rows sort into the returned prefix (even
a purely post-close overflow lands inside the LIMIT because in-session
rows fill at most 375 of its slots). Only a NON-excluded instrument's
LIMIT hit classifies the `truncated` degrade. A data-derived exclusion
of an instrument absent from the
registry set additionally emits ONE coalesced `warn!` per pass naming ≤5
sample `security_id segment` pairs (self-disarm visibility — expected
only on FAST-arm boots).

Everything is COLD-PATH (one scheduled run/day, read-only SELECTs +
audit-table writes) — the tick hot path, the aggregator, the seal writer,
and trading are never touched.

## §1. TF-VERIFY-01 — stored TF candle disagrees with its 1m recompute

**Severity:** High. **Auto-triage safe:** **No** — severity-independent
override in `is_auto_triage_safe()` (the FUTIDX-02 precedent): a
data-integrity divergence between two of our own stores is never
auto-actioned; the operator decides whether the aggregator, the writer, or
the 1m baseline is wrong.

**Trigger:** a (feed, date) pass found ≥1 PAGING finding. ONE coalesced
`error!(code = ErrorCode::TfVerify01MismatchFound.code_str(), feed, date,
mismatches, missing_tf_rows, no_coverage, off_grid, duplicates, samples)`
fires per (feed, date) pass — never per finding (audit Rule 4 discipline);
`samples` carries ≤10 named finding lines. The paging categories (each also
a `tf_consistency_audit` row + `tv_tf_verify_findings_total{category}`):

| Category | Meaning |
|---|---|
| `mismatch` | a stored TF field (open/high/low/close paise, or volume i64) differs from the 1m recompute — one row PER differing field |
| `missing_tf_row` | 1m rows cover a bucket window but the TF table has NO row for it (a lost seal). EXCEPTION: an absent Groww row on an un-catch-up-able TAIL window (effective end within 60s of the close — every final window plus e.g. the 2m penultimate `[15:27, 15:29)`) is the non-paging `tail_unsealed` carve-out (structurally unsealed on the prod schedule — see §0) |
| `no_1m_coverage` | a stored TF row exists but ZERO 1m rows cover its window (baseline hole — the recompute cannot vouch) |
| `off_grid_ts` | a stored TF row's `ts` is not on the session bucket grid (bucket-boundary corruption) |
| `duplicate_key` | two stored rows share `(ts, security_id, segment, tf)` for one feed — DEDUP failed; compared on the FIRST row. Fires for the higher-TF tables AND for the 1m BASELINE itself (rows carry tf label `1m` — a duplicated `candles_1m` key poisons every recompute built on it) |

SOFT (never pages, no audit row beyond counters): `tick_count` divergence
(`tv_tf_verify_soft_divergence_total{field="tick_count"}`), 1m-baseline
gaps between buckets (`tv_tf_verify_bucket_gap_total`), and the Groww
un-catch-up-able-tail carve-out (`tv_tf_verify_tail_unsealed_total` —
named in the Telegram summary, incl. the BLIND wording, never a finding).

**Triage:**
1. `mcp__tickvault-logs__tail_errors` — find `TF-VERIFY-01`; the payload
   names the feed, the verified date, per-category counts, and ≤10 sample
   finding lines (symbol-free: security_id + segment + tf + bucket + field
   + stored vs recomputed).
   *(2026-12-24: every run also saves one row, `category = 'run_summary'`,
   with `run_status`, `instruments`, `buckets_compared` and `findings`. "Was
   this day checked, and was it clean?" is `select trading_date_ist,
   run_status, buckets_compared, findings from tf_consistency_audit where
   category = 'run_summary' order by 1 desc`; no such row for a trading day
   from that date on means nobody checked it.)*
2. `mcp__tickvault-logs__questdb_sql "select category, tf, count(*) from
   tf_consistency_audit where trading_date_ist = '<date>' and feed =
   '<feed>' group by category, tf order by 3 desc"` — which TF/category
   dominates. All-TF `mismatch` on one SID = bad 1m baseline for that SID;
   one-TF `mismatch` across SIDs = that TF's seal path; `missing_tf_row`
   clusters = cross-check AGGREGATOR-DROP-01 / AGGREGATOR-SEAL-01 /
   BOUNDARY-01 for the same day.
3. `high`/`low`-only mismatches on the Dhan side can be legitimate
   late-tick refold artifacts (Option B amends the 1m row; the TF row is
   only amended while it is the most-recently-sealed bucket) — a small
   stable count is a known envelope; a spike or open/close drift is a real
   aggregator/seal bug.
4. The audit table is the trend store — compare today's counts against
   prior days before escalating (the CROSS-VERIFY-1M-01 discipline: track
   the trend, not the absolute).

**Honest envelope:** the verifier proves INTERNAL consistency (stored TF ==
aggregate of stored 1m). It does NOT prove either store matches the
exchange — that is the 15:31 cross-verify's job (Dhan REST vs `candles_1m`)
— and a bug that corrupts the 1m rows AND their TF rows identically is
invisible to it by construction. `oi` and the `*_pct_from_prev_day` columns
are not compared (OI arrives on a separate packet; pct columns are derived).

### 2026-10-26 update (plan item M3) — what TF-VERIFY-01 no longer counts

Two findings that were never fold bugs no longer reach TF-VERIFY-01:

- **Rows read before they sealed.** The run waits (until 16:00 IST at most;
  this said 15:55 until 2026-12-24)
  for the live side to seal past 15:45, the seal writer to drain, no seal
  spill file to be staged and the candle tables to apply their WAL. A bucket
  still unsealed at the read is skipped and counted in `unsealed_at_read`
  (`tv_tf_verify_unsealed_at_read_total`); the hourly 15:15 bar is always
  among them (it seals about 16:19). Before this, 27,680 "missing" rows on
  2026-10-26 were the write tail; later same-day runs read 0.
- **A longer bar that knows more.** A wider high/low with open, close and
  volume exact (`extreme_straddle`), or the 09:15 bar of a contract whose
  first packet came after 09:16 holding the day's first volume and open
  (`first_trade`). Counted in `tv_tf_verify_attributed_wider_total{shape}`
  and on the run's log line. On 2026-10-23 they were 38,850 of 38,850
  mismatches.

**2026-12-24:** a restart after the close no longer skips this wait. The run
waits for the new process's first candle sweep (to 16:00 IST, and at least
five minutes). If none finishes and saved frames, spilled candles or unapplied
rows may still be waiting, the run is reported `degraded` (`reason =
"no_sweep"` on its `warn!` line), never `pass`, so a later restart checks the
day again. An evening restart with nothing left to save judges every bucket at
once after the five minutes, as before.

**2026-12-24 (second change):** the same is true of every other unfinished
wait (`seals_pending`, `seal_spill_staged`, `not_applied`, `not_sealed`): a
difference or an absent row read then is counted in `unjudged_unsettled` on
the run's log line, is no finding, and the run is `degraded` (`blind` when no
candle row could be read at all and the day's candles wait on disk). A contract whose
stored values differ is read a second time after three seconds (at most 20
contracts a run) and only what both reads show is a finding; the rest is
`cleared_on_recheck`. An official closing price rewrites a stock's last bars
after the close, and used to be able to land between the two reads. A `blind`
or `degraded` answer is tried again every five minutes, at most four attempts,
never past 16:24 IST, and only the last answer is sent. A session day with no
pass file and no saved `pass` or `mismatch` is checked again at the next start
before the session, or after that day's own check.

What still pages: any other difference (a narrower longer bar, a close or
volume disagreement outside the 09:15 first-trade case), a missing row for
a bucket that had sealed, no coverage, off-grid, duplicates. A sudden rise in
`attributed_wider` with no rise in trading is worth a look: a fold bug of
exactly those shapes would be counted there instead of paging.

## §2. TF-VERIFY-02 — verifier run degraded

**Severity:** High. **Auto-triage safe:** Yes (the degrade already
happened; the audit table is DEDUP-idempotent, so a backfill re-run —
`TICKVAULT_TF_VERIFY_NOW=1` + `TICKVAULT_TF_VERIFY_DATE=YYYY-MM-DD` —
repairs the day once the cause is fixed; the operator inspects first).

**Trigger:** one of the run's legs failed
(`ErrorCode::TfVerify02RunDegraded`, distinguished by the `stage` field):

| stage | Meaning |
|---|---|
| `client_build` | the reqwest client could not be built (HTTP-CLIENT-01 class — host fd/TLS/resolver pressure); the run emits a BLIND summary |
| `ensure_client_build` / `ensure_ddl` | boot-time table-ensure failed — NOTE the duplicate-row window: the first ILP write may auto-create `tf_consistency_audit` WITHOUT DEDUP UPSERT KEYS until a later ensure succeeds |
| `discovery` | the per-(feed,date) instrument-discovery query failed |
| `query_failed` | a per-SID 1m / TF-union query or parse failed (that SID skipped; also folds a volume checked-add overflow) |
| `questdb_unreachable` | the /exec transport leg failed outright |
| `bad_segment` | a DISCOVERED segment string is outside the exact known-segment allowlist (the 8 strings `segment_code_to_str` can produce; `UNKNOWN` excluded) — second-order injection defense: the instrument is skipped, the poisoned value NEVER reaches a follow-up query and is never logged; ONE coalesced error per pass |
| `oversize` | an /exec response exceeded the 8 MiB `TF_VERIFY_MAX_RESPONSE_BYTES` cap — refused on the DECLARED Content-Length BEFORE the body is read at all (refuter round 2), and again post-read BEFORE the JSON parse |
| `truncated` | a query returned MORE rows than its cap (500 1m / 2,000 TF-union / 3,000 discovery — each query fetches cap + 1 rows per the 2026-07-18 LIMIT+1 probe convention, so an exactly-cap dataset is a legitimately COMPLETE result and only `len > cap` flags) — a truncated compare is NEVER trusted; the SID/pass reads degraded. *(2026-07-18 note: previously the queries fetched exactly `LIMIT cap` and refused at `len >= cap` — a zero-headroom false-PARTIAL on any legitimate exactly-cap day; unified to the #1630 spot_crossverify / market_ram_store probe shape, ratcheted by `crates/app/tests/truncation_probe_convention_guard.rs`.)* |
| `flush_failed` | the audit ILP-over-HTTP flush was refused by the per-request server ACK — pending rows DISCARDED (poisoned-buffer defense, `tv_tf_verify_audit_rows_discarded_total`) |
| `previous_day_marker` | (2026-12-24) the previous day's check passed but its pass file was not saved; its saved row still says so |
| `run_row_failed` | (2026-12-24) the run finished but its own `run_summary` row was refused three times; the verdict stands, the table cannot say the day was checked |
| `source_without_candles` | (2026-07-16, HIGH-3) candle discovery came back EMPTY for a (feed, day) while `spot_1m_rest` carries rows for the SAME window — the bar-fold (the sole candles_* author) derived nothing; the pass classifies Blind, never NoData. Triage: check the fold's `tv_rest_candle_fold_heartbeat_total` liveness + FOLD-01 lines (`rest-candle-fold-error-codes.md`) |
| `budget_exceeded` | the 900s run budget elapsed between SIDs — remaining instruments skipped, ONE coalesced error |

**RunStatus honesty (audit Rule 11):** `compared == 0` while candle rows
EXISTED classifies **Blind** — the Telegram says BLIND, never PASS.
`compared == 0` with NO rows on either side is **NoData** (Info — an
off-day, not a failure). **2026-07-16 note (dead-fold false-OK closed —
the REST candle-fold hostile review HIGH-3):** with the REST-era bar-fold
(`rest_candle_fold.rs`) as the SOLE `candles_*` author, "no candle rows"
alone no longer proves an off-day — a silently-dead fold leaves candles
empty while `spot_1m_rest` keeps filling. The empty-discovery arm now
runs ONE bounded `SELECT count(*) FROM spot_1m_rest` for the (feed, day)
window (`select_spot_1m_count_sql` / `parse_count_dataset` /
`empty_candles_with_spot_rows_is_blind`): source rows WITHOUT candles ⇒
the pass marks the source seen and classifies **Blind** (High Telegram,
`stage="source_without_candles"` TF-VERIFY-02 error), NEVER NoData; a
failed count read degrades the pass (which also classifies Blind at zero
compared); only zero-candles + zero-spot-rows still reads NoData. Any paging finding → MismatchFound; any degrade →
Degraded; else Pass. `tv_tf_verify_runs_total{status}` records the verdict
AFTER the final audit flush (L5 fix — a failed flush can never record
`status="pass"` for a run that reports degraded), and the Telegram
wording/severity derive from that same flush-adjusted `status_label`
(L6 fix — never re-derived from the counts).

**Triage:**
1. `mcp__tickvault-logs__tail_errors` — find `TF-VERIFY-02`; the `stage`
   names the failing leg. `tv_tf_verify_query_failures_total{stage}` rates
   name the dominant class.
2. `make doctor` / `mcp__tickvault-logs__run_doctor` — a failed /exec or
   ILP leg at 15:40 almost always means QuestDB was down (cross-check
   BOOT-01/BOOT-02, WAL-SUSPEND-01, and the sibling 15:31/15:40/15:45
   post-market tasks, which share the target).
3. Backfill once healthy: restart with `TICKVAULT_TF_VERIFY_NOW=1` (+
   `TICKVAULT_TF_VERIFY_DATE` for a specific PAST trading day). NOW
   without DATE is REFUSED with an info log on a non-trading day AND on a
   trading day BEFORE the 15:40 IST trigger (today's candles are still
   unsealed — L7a); `DATE=today` BEFORE the trigger is refused the same
   way (the round-1 bypass, closed refuter round 2 — L7-completion);
   `DATE=today` after the trigger and any past DATE stay allowed; DATE
   without NOW is IGNORED with one warn line (L7b). Re-runs
   UPSERT in place (DEDUP key includes the deterministic run `ts` =
   target day 15:40:00 IST). **Rerun stale-row residual (L7c):** the
   audit is KEY-idempotent, NOT value-idempotent — a finding that
   vanishes on a rerun (e.g. data repaired between runs) remains in the
   table as a forensic row for its original run key; the LATEST Telegram
   summary is the verdict (the scoreboard envelope discipline).
4. Sustained `truncated` on real instruments means the day's row counts
   outgrew the LIMIT envelope — raise the named cap constants in a
   reviewed PR, never silently.

**Honest envelope:** the verifier is best-effort forensic — a degraded or
lost run loses ONE day's verification signal, never any market data. The
audit-row cap (`TF_VERIFY_MAX_AUDIT_ROWS_PER_RUN` = 10,000) bounds a
pathological day: beyond it findings are counted-only and the summary says
truncated. Release-build panics abort the process (`panic = "abort"`); the
supervised outer task's Aborted page covers the unwind-build/cancel arms.
Oversize residual: a chunked-transfer /exec response (no Content-Length
header) is still fully buffered in memory before the post-read cap check
fires — the pre-read refusal only covers declared lengths; bounded in
practice by the per-request timeout against the local QuestDB. The wrapped
`SELECT * FROM (…) LIMIT` union shape and the whole /exec read path are
UNVERIFIED-LIVE on QuestDB 9.3.5 — a rejected shape or read failure is
LOUD (stage `query_failed` / a Blind verdict), never silent.

## §3. Delivery boundary (honest — no false-OK)

Both codes are **log-sink-only today**: NO `error_code_alerts` map entry in
`deploy/aws/terraform/error-code-alarms.tf` and NO mention in
`observability-architecture.md`'s paging list. The operator page is the
typed **`TfConsistencySummary`** Telegram (ONE per run — Info only when
clean WITH coverage or pure no-data; High on any paging finding, degrade,
or blind run) plus the **`TfConsistencyAborted`** High page if the run task
dies. The coded `error!` lines are the forensic WHY. Adding a CloudWatch
log-filter alarm is a **flagged follow-up** (one map entry + the doc
paragraph + a cost note — the SCOREBOARD-01 / FEED-REJECT-01 precedent).

## §4. Trigger / auto-load

This rule activates when editing:
- `crates/common/src/error_code.rs` (any `TfVerify0*` variant)
- `crates/app/src/tf_consistency_boot.rs`
- `crates/storage/src/tf_consistency_audit_persistence.rs`
- `crates/common/src/config.rs` (`TfConsistencyConfig`)
- Any file containing `TF-VERIFY-01`, `TF-VERIFY-02`,
  `TfVerify01MismatchFound`, `TfVerify02RunDegraded`,
  `tf_consistency_audit`, `spawn_tf_consistency_tasks`, or
  `tv_tf_verify_`
