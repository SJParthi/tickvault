# Runbook: Post-market 1-minute cross-verification

> **What this answers:** "Where, as a human, do I SEE the historical
> cross-verification?" — and "is it even running?"
> **Authority:** `.claude/rules/project/live-feed-purity.md` rule 11,
> `docs/error-runbooks/cross-verify-1m-error-codes.md`.
> **⚠ RETIRED (PR-C3, 2026-07-14):** the 15:31 IST Dhan live-vs-historical
> cross-verify was retired with the Dhan live WS (operator 2026-07-13) and
> its module `cross_verify_1m_boot.rs` was DELETED — the forensic artifacts
> (day CSVs, `cross_verify_1m_audit` table, the read-only debug endpoint)
> are retained; nothing writes new ones. Content below is historical.
> **Code (historical):** `cross_verify_1m_boot.rs` (deleted),
> `feed_parity_1m_audit_persistence.rs` (storage crate — DELETED 2026-07-15).
> **⚠ 2026-10-30:** the make targets `cross-verify-show` and `cross-verify-now` and the shell script behind them are DELETED (rust-only audit): the feature is retired, nothing writes new files, and nothing reads `TICKVAULT_CROSS_VERIFY_NOW`. Read the kept CSVs by opening `data/cross-verify/` directly.
>
> **⚠ 2026-12-24:** `GET /api/debug/cross-verify/latest` no longer reads these files. It answers with the newest row of `dhan_live_crossverify_daily`, the check that runs now; where a line below sends you to that link for these CSVs, open the folder instead.

## TL;DR

| Question | Answer |
|---|---|
| Pre-market historical fetch? | **Removed on purpose** (operator directive 2026-05-26, spot-only). It does not run. |
| Post-market cross-verification? | **Runs at 15:31 IST every trading day** — 1-minute OHLCV, exact match, per subscribed spot SID. |
| Fastest way to see it? | ~~`make cross-verify-show`~~ (deleted 2026-10-30: `GET /api/debug/cross-verify/latest`) |
| See it without waiting for 15:31? | ~~`make cross-verify-now`~~ (deleted 2026-10-30; nothing read its switch) (needs a booted app: live auth + QuestDB) |

## What it does

At **15:31:00 IST** each trading day, for every subscribed **spot** instrument
(the ~243 daily-universe SIDs — indices + F&O underlyings) it fetches Dhan's
authoritative intraday **1-minute** candles (`POST /v2/charts/intraday`,
interval `"1"`) and compares OHLCV **timestamp-by-timestamp, EXACT match**
against our live `candles_1m`. The per-day **mismatch count** is the quality
signal — a stable low number is sampling noise (our feed is sampled; Dhan's
candles are built from their full tape), a sudden spike or sustained
open/close drift is a real problem.

It is **read-only** on `candles_1m`; it writes only to its own audit
table + CSV. It never writes to `ticks` (live-feed-purity stands).

## The 4 places a human can see it

| Surface | How | Note |
|---|---|---|
| 📄 **CSV** | ~~`make cross-verify-show`~~ (deleted 2026-10-30: `GET /api/debug/cross-verify/latest`) (or open `data/cross-verify/cross-verify-1m-YYYY-MM-DD.csv`) | Easiest. One row per mismatching `(SID, minute, field)`. |
| 📊 **QuestDB** | `make questdb` → `localhost:9000` → `SELECT * FROM cross_verify_1m_audit WHERE trading_date_ist = today()` | Full, queryable, trendable across days. |
| 📱 **Telegram** | per-day summary at ~15:31 IST: *compared / mismatches / missing* | Pushed to you. |
| 📝 **Logs** | `CROSS-VERIFY-1M-01` (mismatch) / `-02` (fetch degraded) in `data/logs/errors.jsonl.*`, plus a `"PROOF: cross_verify_1m fired"` info line | Forensic. |

## "I can't see anything" — why, and what to do

1. **It only fires at 15:31 IST on a trading day, with the app running.**
   If the app wasn't up through a trading-day close, there is no report — that
   is correct, not a bug. ~~`make cross-verify-show`~~ (deleted 2026-10-30: `GET /api/debug/cross-verify/latest`) says so plainly.
2. **Dev box without live Dhan + QuestDB candles** produces nothing real — and
   the tooling will not fabricate a sample. ~~`make cross-verify-now`~~ (deleted 2026-10-30; nothing read its switch) will boot
   and stop at auth if there are no live credentials; that is expected.
3. **Booted late (after 15:31)** → the scheduled run skips ("mid-evening
   boot"). Use ~~`make cross-verify-now`~~ (deleted 2026-10-30; nothing read its switch) to force it for today's data.

## On-demand run (prove it works)

~~`make cross-verify-now`~~ (deleted 2026-10-30; nothing read its switch) sets `TICKVAULT_CROSS_VERIFY_NOW=1`, which makes the
boot-time task run the verification **immediately** instead of sleeping to
15:31. It overrides the trading-day + schedule gates (so you can run it any
time) but **not** correctness: on a quiet day with no `candles_1m`, it
produces an empty/degraded report — never invented data.

The scheduling decision is a pure, unit-tested function
(`decide_cross_verify_start` in the deleted `cross_verify_1m_boot.rs`); the env var only
flips its `force_now` input.

## Cross-references

- `docs/error-runbooks/cross-verify-1m-error-codes.md` — CROSS-VERIFY-1M-01/02 triage
- `.claude/rules/project/live-feed-purity.md` rule 11 — the narrowed re-allow
- `docs/runbooks/phase-1-monitoring-rubric.md` — cross-verify match-rate target
