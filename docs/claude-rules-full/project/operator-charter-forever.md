# Operator Charter — FOREVER (auto-loaded every session)

> **Authority:** CLAUDE.md > this file > defaults.
> **Scope:** Every Claude Code session, every Claude Cowork task, every git branch, every PR, every plan item, every task file, every commit — FOREVER.
> **Status:** PERMANENT. Cannot be superseded. Operator's verbatim demand 2026-05-11.
> **Auto-load trigger:** Always loaded. (This file's path puts it in the auto-load set for `.claude/rules/project/`.)

---

## The verbatim operator charter (preserved exactly, do not paraphrase)

> "I need extreme complete comprehensive extensive automation 100 percentage especially where my every new or existing Claude code session or every new Claude Cowork task or existing should automatically do everything as an automated process always. Especially it should access logs queries dbs project product everything should be entirely accessible as an automated process either in local or AWS as a common runtime dynamic scalable automated extreme automation approach.
>
> See always achieve guaranteed 100 percentage code coverage 100 percentage audit coverage 100 percentage testing coverage 100 percentage code checks 100 percentage code performance 100 percentage monitoring 100 percentage logging 100 percentage alerting 100 percentage security 100 percentage security hardening 100 percentage bugs fixing 100 percentage scenarios covering 100 percentage functionalities covering 100 percentage code review 100 percentage extreme check as well.
>
> I need 100 percentage guarantee (extensive, comprehensive, intensive, deep thorough code coverage, code scanning, code duplication, functionality missing, scenario missing, bug fixing, issues finding, testing types, testing coverage, extensive comprehensive real time testing, code performance, uniqueness, deduplication, O(1) latency always) — inside these brackets whatever is mentioned I need 100 percentage.
>
> Zero ticks loss and nowhere WebSocket should get disconnected or reconnect, not even a single tick should be missed. Meanwhile our entire WebSockets and connections should never ever become slow or locked or hanged or stuck. QuestDB should never ever fail or always disconnect. I need guarantee for both of these always.
>
> Always extreme comprehensive automation monitoring alerting notifying on Telegram capturing tracking auditing debugging detailing visualizing checking everything.
>
> Always activate and use all the agents and all subagents as well to do a deep thorough research.
>
> Always it should be common runtime dynamic scalable incremental approach.
>
> Always ensure to maintain O(1) latency and uniqueness guarantee and deduplication. Provide all these with real-time checks and guarantee and assurance and proof.
>
> Always provide the explanation in a table comparison easy viewable readable understandable format where anyone can easily understand.
>
> Explain everything like explaining to a lazy dumb non-technical kid where the kid or auto-driver or some technical or non-technical person can't understand anything even if he is lazy to read — so explain using diagrams + animations + easily-understood format, looking like an Insta reel where if 1 million people see it they all understand."

---

## What this means MECHANICALLY (the binding contract)

### A. Every new Claude Code session at START

Auto-fired by `.claude/settings.json` SessionStart hooks (already wired):

| Step | Tool | What it does |
|---|---|---|
| 1 | `mcp__tickvault-logs__run_doctor` | 7-section health snapshot |
| 2 | `mcp__tickvault-logs__summary_snapshot` | Last-hour error signatures |
| 3 | `mcp__tickvault-logs__run_doctor` (CloudWatch alarms) | Currently-firing alerts |
| 4 | `bash .claude/hooks/session-auto-health.sh` | doctor + validate-automation in bg |
| 5 | `bash .claude/hooks/session-context-brief.sh` | Active plans + open PR + errors-last-hour |
| 6 | `bash .claude/hooks/session-sanity.sh` | Branch + auto-save check |

**If ANY step fails:** fix the underlying issue. Do NOT bypass with skip-flags.

> **⚠ CORRECTED 2026-12-24:** row 3 is wrong: `run_doctor` runs the health check of `make doctor`, which has no CloudWatch call, so it never shows a firing alarm. Read alarms in the AWS console or with the AWS CLI. It runs the script's `--runtime` sections (services, app `/health`, logs); `make doctor` also compiles and runs the guard suite.

### B. Every new Claude Cowork task

The `.mcp.json` `tickvault-logs` entry is loaded automatically — same MCP tools surface as `mcp__tickvault-logs__*`. Therefore:

- Logs ✅ accessible via `mcp__tickvault-logs__app_log_tail` / `tail_errors`
- Queries ✅ accessible via `mcp__tickvault-logs__questdb_sql` (live metrics via CloudWatch / the `/metrics` exporter)
- DBs ✅ accessible (QuestDB via above)
- Project / product ✅ accessible (entire repo + grep + read)
- Local / AWS ✅ both supported (same MCP server)
- Common runtime ✅ same docker-compose Mac dev = AWS prod
- Dynamic / scalable ✅ same tool surface regardless of env
- Automated ✅ no manual setup needed

### C. Every plan item / task file MUST carry the 15-row + 7-row guarantee matrix

(Mechanically enforced by `.claude/hooks/per-item-guarantee-check.sh` + `make wave-guarantee-check`.)

#### 15-row "100% everything" matrix

| Demand | Mechanical proof artefact | Real-time check tool |
|---|---|---|
| 100% code coverage | `quality/crate-coverage-thresholds.toml` ratcheted per-crate floors (86.4–99.4 on the test-inclusive gate figure since 2026-11-13, plus production-only `[production]` floors; target 100%), floors only move up | `scripts/coverage-gate.sh` in CI |
| 100% audit coverage | `<event>_audit` table with DEDUP UPSERT KEYS | `mcp__tickvault-logs__questdb_sql` |
| 100% testing coverage | 22 test categories per `testing.md` (unit/integration/property/loom/dhat/fuzz/mutation/sanitizer/coverage/etc.) | `cargo test --workspace` green |
| 100% code checks | banned-pattern + pub-fn-test + pub-fn-wiring + plan-verify + secret-scan + 8 pre-commit gates | pre-push mandatory |
| 100% code performance | DHAT zero-alloc + Criterion p99 (CORRECTED 2026-10-12, TRU-2: bench-gate reads Criterion's MEDIAN against the budget, after merge and nightly only; no percentile is measured) budgets + bench-gate ≤5% regression | `cargo bench` + `scripts/bench-gate.sh` |
| 100% monitoring | 7-layer telemetry (Prom counter + gauge + tracing span + Loki log + Telegram event + Grafana panel + audit table) | `mcp__tickvault-logs__run_doctor` |
| 100% logging | tracing macros mandatory; ERROR → Telegram via Loki/Alertmanager | hourly `errors.jsonl` rotation |
| 100% alerting | `alerts.yml` Prom rule + `resilience_sla_alert_guard.rs` ratchet | `mcp__tickvault-logs__run_doctor` (CloudWatch alarms) **⚠ CORRECTED 2026-10-12 (deep audit TRU-8): `resilience_sla_alert_guard.rs` does not exist in the tree; NOT ENFORCED.** |
| 100% security | banned-pattern + secret-scan + `Secret<T>` enforcement + security-reviewer agent | `cargo audit` post-deploy |
| 100% security hardening | static IP enforcement + secret scan + `unused_must_use` lint | post-deploy IP verify |
| 100% bug fixing | adversarial 3-agent review (proven 4-bug catch rate per 30-commit PR) | pre-PR + post-impl agent pass |
| 100% scenarios covering | 9-box + chaos test for every new failure mode | `crates/storage/tests/chaos_*.rs` (16 today) |
| 100% functionalities covering | every pub fn has call site + matching test | pre-push gates 6+11 |
| 100% code review | adversarial 3-agent on diff BEFORE and AFTER impl | per-PR |
| 100% extreme check | all of above + ratchet test fails build on regression | every commit |

#### 7-row "Resilience demand" matrix

| Demand | Honest envelope (the truth) | Per-item proof |
|---|---|---|
| Zero data loss | Bounded zero loss inside chaos envelope: the derived seal-ring capacity `AGGREGATOR_MAX_SLOTS × TF_COUNT` (`SEAL_BUFFER_CAPACITY`, ratcheted by `seal_ring.rs`) → NDJSON spill → DLQ *(2026-07-18: the tick rescue ring + its capacity constant were deleted with the dead tick writer — the seal chain is the live absorption tier)* | item must not introduce new seal-drop path |
| WS never disconnects | SEBI 24h JWT forces ≥1 reconnect/day BY LAW. DETECT ≤5s, reconnect with `SubscribeRxGuard`, sleep-until-open post-close. | item must not break `SubscribeRxGuard` or pool watchdog |
| Never slow/locked/hanged | DHAT ≤4 alloc blocks/8KB across 10K calls; Criterion p99 (CORRECTED 2026-10-12, TRU-2: bench-gate reads Criterion's MEDIAN against the budget, after merge and nightly only; no percentile is measured) ≤100ns enqueue; tick-gap >30s coalesced Telegram; ~~core_affinity Core 0~~ **(CORRECTED 2026-08-10 — see note below)** | item must not add hot-path allocation |

> **⚠ CORRECTION 2026-08-10 — the "core_affinity Core 0" cell above was FALSE and is
> withdrawn.** A workspace audit found `core_affinity` declared in both the root
> `Cargo.toml` and `crates/app/Cargo.toml` since Wave 5 (2026-05-01) with **ZERO call
> sites in any `.rs` file** — the only occurrence in source was a comment. No thread was
> ever pinned to any core. The dependency is REMOVED in the same change as this note, so
> the matrix no longer advertises a guarantee that nothing implements.
>
> Two reasons it was removed rather than wired: (1) the live box is **t4g.medium, 2 vCPU**
> — and "Core 0" is the worst available choice, because core 0 services network
> interrupts, so pinning the decoder there puts it in direct contention with the softirq
> work it depends on; (2) the tick decode thread **does not currently exist** (the Dhan
> feed transport was deleted 2026-07-17 and is not rebuilt), so wiring a pin today would
> pin a thread that processes nothing — making the claim technically true while delivering
> nothing, which is the exact false-OK class rule 11 forbids.
>
> Re-introducing it requires a real call site in the SAME PR, enforced by
> `crates/common/tests/core_affinity_claim_guard.rs`, plus a measurement showing the pin
> helps on the instance class actually in use. Until then this row's other three
> mechanisms (DHAT, Criterion, tick-gap) stand unchanged and remain enforced.
>
> **2026-10-02 — pinning is back, through `libc`, NOT `core_affinity`, and NOT core 0.**
> Owner-approved (quotes in `rust-only-forever-lock-2026-07-19.md` §0.11). The socket
> reader threads (`tv-ws-reader`, their own runtime since 2026-10-02) pin to core 1 by
> default, `TICKVAULT_WS_READER_CORE` overrides, core 0 is refused, and a refused pin runs
> unpinned with one coded `HOT-PATH-03` line. Real call site:
> `crates/core/src/websocket/reader_runtime.rs`; `tv_ws_reader_pinned_core` reports it.
> **Still NOT done:** the measurement this note asks for. Nothing has shown the pin helps
> on the r8g.xlarge; the cell above stays withdrawn until that number exists.
| QuestDB never fails | ABSORB via 3-tier rescue→spill→DLQ + schema self-heal via `ALTER ADD COLUMN IF NOT EXISTS` | item must not break self-heal |
| O(1) latency | `from_le_bytes` + ~~`papaya` + `Arc<HashMap>` + SPSC bounded~~; bench-gate ≤5% regression on hot path. **⚠ CORRECTED 2026-10-11:** hot-path lookups are a plain `HashMap` on the composite key (the aggregator rejects papaya on purpose); papaya is used only where other tasks read concurrently. The frame ring is a bounded channel with many producers (one per socket read task), capped by `FRAME_RING_CAPACITY` and `FRAME_RING_MAX_BYTES`, not single-producer. A depth packet is O(levels), a tick packet O(1). | item adds Criterion bench if hot path |
| Uniqueness + dedup | Composite `(security_id, exchange_segment)` per I-P1-11 + DEDUP UPSERT KEYS on every storage table | item DEDUP key includes segment |
| Real-time proof | 7-layer telemetry + SLO score every 10s + market-open self-test at 09:16:30 IST | item ratchet pins all 7 layers |

---

## D. Every Telegram message MUST follow the 10 commandments

(See `.claude/plans/friday-may-15-mega/topic-telegram-message-style-rules.md` for full detail.)

| # | Rule |
|---|---|
| 1 | Plain English ONLY — auto-driver level |
| 2 | NO library names (rkyv / papaya / DEDUP / arc-swap / mpsc / GCRA banned) |
| 3 | NO file paths |
| 4 | NO version numbers in body |
| 5 | YES emoji for status (✅ ⚠️ 🆘 🚀 🔔 🟢) |
| 6 | YES specific numbers ("11,034 instruments", "5/5 connections") |
| 7 | YES action verbs in degraded ("What you need to do RIGHT NOW: 1...2...3...") |
| 8 | One Telegram = one decision |
| 9 | Time stamps IST 12-hour ("9:13 AM", not "0913" or "09:13:00.000Z") |
| 10 | Severity emoji at START of subject |

**Litmus test for every NEW NotificationEvent:** Could a 60-year-old auto-driver read it on a phone in 5 seconds and know "OK or not OK + what to do"? If no → REWRITE.

---

## E. Every NEW design / PR / task MUST run adversarial 3-agent review

For any change touching > 3 crates or > 1,000 LoC: spawn THREE specialist agents IN PARALLEL:

| Agent | Mandate | Output |
|---|---|---|
| **hot-path-reviewer** | No `.clone()` / `Vec::new()` / `.collect()` / `format!()` / `Box` / `dyn` on hot path | Report ≤ 400 words |
| **security-reviewer** | Secret exposure, ILP injection, path traversal, unsafe blocks, missing sanitization | Report ≤ 400 words |
| **general-purpose (hostile)** | Race conditions, daily-reset collisions, missing market-hours gate, missing edge-trigger, false-OK class bugs | Report ≤ 600 words |

Wait for ALL THREE. Synthesize into CRITICAL/HIGH/MEDIUM/LOW table. Fix every CRITICAL/HIGH inline BEFORE opening the PR. After implementation lands green → run same 3 agents on the diff (proven pattern: 4-bug catch rate per 30-commit PR).

---

## F. The HONEST 100% claim (mandated PR-body wording)

When ANY PR body / commit message / Telegram message / docs writes "100% guarantee", it MUST be qualified exactly:

> "100% inside the tested envelope, with ratcheted regression coverage:
> ≤60s QuestDB outage absorbed by rescue→spill→DLQ;
> the derived seal-ring capacity `AGGREGATOR_MAX_SLOTS × TF_COUNT` (never restate this as a number: the docs quoted 200,000, then 525,000, 600,000 and 225,000 as `TF_COUNT` moved, and each went stale. Read the constant) (constant `SEAL_BUFFER_CAPACITY`, ratcheted by `seal_ring.rs`) → NDJSON spill → DLQ;
> bench-gated O(1) hot path;
> composite-key uniqueness;
> calendar-tested 65h Fri 16:00 IST → Mon 09:00 IST weekend sleep-until-open schedule (date arithmetic only; no socket is held open across it).
> Beyond the envelope, DLQ NDJSON catches every payload as recoverable text."

**Anything stronger ("WebSocket never disconnects" / "QuestDB never fails" without envelope) = REJECT IN REVIEW.**

---

## G. Every artefact MUST include kid-friendly + table explanation

For every plan item / new feature / Telegram message / docs:

- Table-comparison format ✅ (operator-mandated)
- Auto-driver / dumb-kid analogy ✅ ("Sir, imagine your juice shop register breaks...")
- Diagrams / ASCII visualizations ✅
- Tight bullet lists, not paragraphs
- If a 1-million-view Insta reel must explain it → simplify until it can

---

## The 11 ALWAYS-ON rules (cheat sheet for any session)

| # | Rule | Source |
|---|---|---|
| 1 | Common-runtime: same docker-compose Mac dev = AWS prod | `aws-budget.md` rule 10 |
| 2 | RAM-first hot path — no DB queries from indicator/strategy/risk paths | `aws-budget.md` rule 12 |
| 3 | Composite-key uniqueness `(security_id, exchange_segment)` everywhere | `security-id-uniqueness.md` |
| 4 | DEDUP UPSERT KEYS on every QuestDB table + `ALTER ADD COLUMN IF NOT EXISTS` | `stream-resilience.md` B10 |
| 5 | Every `error!` carries `code = ErrorCode::X.code_str()` field | `error_code_tag_guard.rs` |
| 6 | flush/persist/drain failures use `error!`, never `warn!` | `error_level_meta_guard.rs` |
| 7 | Every counter panel wraps in `increase()` or `rate()` (per audit-findings Rule 12) | `audit-findings-2026-04-17.md` |
| 8 | Every new pub fn has a call site | `pub-fn-wiring-guard.sh` |
| 9 | Market-hours-aware tokio tasks (audit-findings Rule 3) | `audit-findings-2026-04-17.md` |
| 10 | Edge-triggered alerts only (audit-findings Rule 4) | `audit-findings-2026-04-17.md` |
| 11 | NO false-OK signals — gate success notifications on positive progress (audit-findings Rule 11) | `audit-findings-2026-04-17.md` |
| 12 | One PR open at a time — finish + merge current before starting next (operator lock 2026-05-15) | `.claude/rules/project/pr-completion-protocol.md` |
| 13 | Only 2 WebSocket connections EVER — 1 main-feed + 1 order-update; never depth-20, depth-200, or any 2nd main-feed conn (operator lock 2026-05-15) | `.claude/rules/project/websocket-connection-scope-lock.md` |

---

## H. PR Completion Protocol (MANDATORY, every PR — operator lock 2026-05-15)

> Operator verbatim 2026-05-15:
> "always ensure to make it ready for merge once branch pr is created and finished and even always monitor the current PR until it gets merged successfully to main after doing this alone only go ahead with the remaining process always dude okay? always save this bro okay?"

**The serial-completion rule:** Claude MUST finish + merge the current PR to `main` BEFORE starting the next item. No parallel branches. No "stack 3 PRs in flight". One PR at a time, monitored to merge.

### The 10-step loop (every PR)

| Step | Mandatory action | Tool |
|---|---|---|
| 1 | Code complete + local verify (`cargo test`, banned-pattern, pub-fn guards, plan-verify) | Bash |
| 2 | Push branch (`git push -u origin <branch>` with retry on network err) | Bash |
| 3 | Open PR as **draft**; body contains 9-box + 15-row + 7-row matrices + honest 100% claim | `mcp__github__create_pull_request` |
| 4 | Tick the plan checkbox `[ ]` → `[x]` for every item this PR completes — INSIDE this PR's diff, same commit | Edit |
| 5 | Mark PR **ready for review** once CI starts green | `mcp__github__update_pull_request` |
| 6 | Enable **auto-merge** (squash) so merge fires the moment branch protection signals pass | `mcp__github__enable_pr_auto_merge` |
| 7 | **Subscribe** to PR activity (CI status + review comments) | `mcp__github__subscribe_pr_activity` |
| 8 | On CI red → diagnose → push fix → re-monitor. On reviewer comment → fix or reply with grep evidence. | event-driven |
| 9 | Verify merge to `main`: `pull_request_read` returns `state=closed, merged=true` | `mcp__github__pull_request_read` |
| 10 | Unsubscribe; ONLY THEN start the next item (next PR) | `mcp__github__unsubscribe_pr_activity` |

### What this rule FORBIDS

| Banned pattern | Why |
|---|---|
| Opening PR #2 before PR #1 is merged to main | Violates serial completion |
| Marking plan checkbox `[x]` BEFORE PR merges | The merge IS the completion signal |
| Closing the session while a PR is mid-flight without subscribing | Operator loses visibility |
| Manual merge skipping CI | Branch protection blocks; auto-merge respects gates |
| Bypassing `--no-verify` on push or `--no-gpg-sign` | Operator never authorized this |

### Auto-driver one-liner

> "Sir, one juice at a time. Make the orange juice → squeeze it → pour it → hand it to customer → wait until they pay → only then start the next mango juice. No making three juices at once."

### Mechanical ratchet (to be wired)

- New hook `.claude/hooks/serial-pr-guard.sh` runs at session start; refuses code commits if an open PR authored by this branch exists on the operator's repo without merge. **⚠ CORRECTED 2026-10-12 (deep audit TRU-8): NOT BUILT; no such hook exists.**
- Tag-guard meta-test `crates/storage/tests/serial_pr_protocol_guard.rs` greps for the canonical phrases in this section so the rule cannot be silently deleted.

---

## I. WebSocket connection scope lock (MANDATORY, FOREVER — operator lock 2026-05-15)

> **⚠ DHAN LIVE WS RETIRED 2026-07-13 — new locked state (full amendment: `websocket-connection-scope-lock.md` "2026-07-13 Amendment" §-section):** operator verbatim: *"now remove this entire Dhan live websocket feed instruments subscription even entire live websocket feed itself... As of now only Groww and Dhan historical api pull as we discussed last night along with option chain."* The locked state is now: **(1) Groww = the SOLE live market-data feed** (1 native connection, full WAL/ring/spill/DLQ chain, `feed='groww'`); **(2) Dhan main-feed live WS = RETIRED, deletion authorized** — with it the `SubscriptionScope` enum, the instrument CSV download/parse chain, and the tick-gap detector/WS-GAP-06 (operator "agreed dude" rulings, 2026-07-13); **(3) Dhan order-update WS = KEPT functional-dormant, rewired into `dhan_rest_stack`** (JWT + client-id only; no market data); **(4) Dhan REST surface = the §8 per-minute spot-1m + option-chain pulls on HARDCODED SIDs (13/25/51) + historical**, lock semantics per `dual-instance-lock-2026-07-04.md` §3.5; **(5) GDF feed #3 = a separate default-OFF lock** (`gdf-third-feed-scope-2026-07-13.md`) — the pluggable seam (FeedsConfig, feed-in-key tables, WAL/aggregator) must stay clean for it. Re-introducing any Dhan market-data WS requires a fresh dated quote in the scope-lock file first. The two tables below ("only WebSocket connections this product will EVER open" + "Forbidden FOREVER") are retained as historical audit; the scope-lock amendment's §A table is the effective contract.
>
> **2026-07-15:** the GROWW live WS is ALSO retired (operator Q1, received directly in this session: *"remove the whole Groww live feed; keep only spot 1m and option chain for both brokers; go."*) — the market-data runtime is REST-only for both brokers, live market-data WS count = 0; see `websocket-connection-scope-lock.md` "2026-07-15 Amendment".
>
> **⚠ 2026-07-14 — Groww ORDER-SIDE build authorized, live fire LOCKED (pointer):** the operator authorized BUILDING + INTEGRATING the Groww order-side (orders / smart orders / portfolio / margin / user) **entirely behind a 4-gate live-fire lattice** — `.claude/rules/project/groww-second-feed-scope-2026-06-19.md` §39 + `.claude/rules/project/no-rest-except-live-feed-2026-06-27.md` §10 (each gate build-failure-ratcheted by `crates/common/tests/groww_order_lattice_guard.rs`). NO Groww order fires until a separate future dated live-orders enable; `dry_run` stays `true` and the §28 strategy/indicator boundary stays frozen. This is a market-data-WS-neutral change — it adds NO WebSocket connection. (⚠ CORRECTED 2026-11-15: `groww_order_lattice_guard.rs` was deleted 2026-08-21 with the Groww order side; NOT ENFORCED.)
>
> **⚠ ALLOWED-INSTRUMENTS SUPERSEDED 2026-05-27 by [`daily-universe-scope-expansion-2026-05-27.md`](./daily-universe-scope-expansion-2026-05-27.md):** main-feed expanded from 4 IDX_I SIDs to ~250 daily-fetched SIDs (all NSE indices + 1 BSE SENSEX + unique F&O underlyings, all Quote mode). The 2-WebSocket lock (1 main-feed + 1 order-update FOREVER) is UNCHANGED — only the instrument set on the single main-feed conn expanded per operator approval 2026-05-27. The 2026-05-15 verbatim quote below still binds the 2-WS architecture.
>
> Operator verbatim 2026-05-15:
> "except [for] this 1 connection main feed websocket and order update websocket we will never ever use anything else"
>
> **⚠ SECOND-FEED EXTENSION 2026-06-19 by [`groww-second-feed-scope-2026-06-19.md`](./groww-second-feed-scope-2026-06-19.md):** the Dhan 2-WS lock (1 main-feed + 1 order-update) below is UNCHANGED. The operator authorized **GROWW** as an independent, **default-OFF**, per-feed-toggleable second market-data feed (feed #2), implemented in **native tickvault Rust** (brutex = reference only, no code pulled), reusing the same WAL/ring/spill/DLQ/aggregator chain. It adds NO Dhan connection. See that file for the verbatim authorization + contract.
> **⚠ FUTIDX-4 EXTENSION 2026-07-08 by [`daily-universe-scope-expansion-2026-05-27.md`](./daily-universe-scope-expansion-2026-05-27.md) §36:** the single Dhan main-feed conn additionally subscribes ALL available monthly-expiry index-futures contracts of the 4 underlyings (§36.7, 2026-07-10; nearest first; NIFTY/BANKNIFTY/MIDCPNIFTY = NSE_FNO, SENSEX = BSE_FNO; Quote mode; NEVER rolls intraday), and the Groww watch set gains the SAME logical contracts on its existing single connection. The 2-WS lock is UNCHANGED. The "NSE_EQ / NSE_FNO / BSE_FNO / MCX / currency subscriptions" forbidden row below is carved down to "…except the §36/§36.7 FUTIDX contracts (NSE_FNO ×3 + BSE_FNO SENSEX futures)". Operator verbatim 2026-07-08: *"for both dhan and groww we need to add futures and those also should be subscribed along with this, especially only for nifty banknifty and sensex nifty midcap."* Operator verbatim 2026-07-10 (relayed via the coordinator session): *"instead of only one current month futures contracts just take all the futures of these indices — I mean take all available applicable months futures."*
> **⚠ 2026-12-27 WAVE 46 FUTURES + BSE SENSEX SPOT/FUTURES EXTENSION:** per [`websocket-connection-scope-lock.md`](./websocket-connection-scope-lock.md) (2026-12-27) and [`daily-universe-scope-expansion-2026-05-27.md`](./daily-universe-scope-expansion-2026-05-27.md) **Quote 70**, the existing 5 × 5,000 = 25,000 MainFeed envelope (0 extra sockets, `$0` AWS delta) authorizes: (1) ALL NSE Index Futures (`NSE_FNO`, `FUTIDX`, all active expiries `expiry_ymd >= today_ymd`); (2) ALL NSE Stock Futures (`NSE_FNO`, `FUTSTK`, excluding `NSETEST`, all active expiries); (3) BSE SENSEX Spot (`IDX_I`, `51`, `index_name = "BSE_INDEX"`, excluded from Socket-0 NSE CAS `RequestCode 23`); and (4) BSE SENSEX Index Futures (`BSE_FNO` code `8`, `FUTIDX`, `underlying == "SENSEX"` ONLY, all active expiries), using Option 2 rollover (expiring future stays live through 15:30 IST close alongside next + far expiries; T+1 08:00 IST master rebuild drops expired and subscribes new far-month expiries) and Tier 0–3 priority ordering before `split_at(20_000)`. All BSE options, `BANKEX`, `SENSEX50`, BSE `FUTSTK`, other BSE indices/equities, MCX, and currency remain REFUSED. Operator verbatim 2026-12-27: *"then subscribe all the indices and all the stocks entire futures expirires dude okay? even include sensex spot and futures also separately dude okay? see when the futures expiry gets expired on that aprticular day then that expired shodu lbe excldued unsusncribed and the vaia;bel futures expiru shdou leb contineud and subscirbed righgt dude am i right bro tell me dude okay?"* / Option 2 confirmation: *"2 dude"*.
> **⚠ 2026-12-27 WAVE 47 MCX COMMODITIES (20 MAJOR FUTURES + 10 MAJOR OPTIONS, TIER 4) + CHOICE B FULL SESSION (`09:00–23:30/23:55 IST`) + `$80/MO` & `00:35 IST` STOP EXTENSION:** per [`websocket-connection-scope-lock.md`](./websocket-connection-scope-lock.md) (2026-12-27 SECOND), [`daily-universe-scope-expansion-2026-05-27.md`](./daily-universe-scope-expansion-2026-05-27.md) **Quote 71**, and `.claude/rules/project/aws-budget.md` §`OPERATOR RULING 2026-12-27`, the existing `5 × 5,000 = 25,000` MainFeed envelope (`0` extra sockets) authorizes Tier 4 `MCX_COMM` (wire code `5`): all 20 major MCX `FUTCOM` futures (all active expiries `expiry_ymd >= today_ymd`) + all 10 major MCX `OPTFUT` option chains (current expiry, ATM `±25` priced off front-month `FUTCOM`, graceful Tier 4 option ATM shrink before shrinking NSE `±25` or dropping any futures). Choice B MCX session runs `09:00–23:30 IST` summer (US DST) / `09:00–23:55 IST` winter (`+ grace < 86_400`) while NSE/BSE `[09:00, 15:45)` / `09:15–15:30` remain untouched; standing + Dec 2026 + `budget.tf` `limit_amount` move in lockstep to `$80/mo` (`₹7,375/mo` hard stop incl. 18% GST @ `₹92.19/USD`); weekday EC2 stop moves `16:30 → 00:35 IST` Tue–Sat (`cron(5 19 ? * MON-FRI *)`) honoring Quote 31 `drain-hold`. Still ZERO live-order flips (`dry_run = true`, `[live_fill] enabled = false`), ZERO extra sockets, ZERO new CW alarms/metric filters/EMF names/phone pages, and frozen §28 untouched; non-allowlisted MCX, BSE options, `BANKEX`, `SENSEX50`, BSE `FUTSTK`, other BSE indices/equities, and currency remain REFUSED. Operator verbatim 2026-12-27: *"i beleive as of now till this its fine right dude am i right dude tell me dude okay?All 20 Major MCX Futures + All 10 MCX Options (current expiry, ATM ±25)	~1,100 – 1,125	YES — tight fit (~450 spare left for backups; on peak index-strike days backups trim toward 0)	ZERO"* / *"ok now make it as max 80 dollar dude per month so can we expeat per motnh incldued gst around 7k inr right dide am i irght rbo tell me dude okay? i believe chocie b final 12.35 am closign roght dude am i right bro tell me dude okay?"* / *"see whatver or whichever is recommended do all of tehm everythgn dude okay? btu ensure to ahvieve everyhtign dude okay?"*.
> **⚠ 2026-12-29 WAVE 52 BSE SENSEX NEAREST-WEEKLY ATM ±25 OPTIONS (`BSE_FNO`, QUOTE 72) EXTENSION:** per [`websocket-connection-scope-lock.md`](./websocket-connection-scope-lock.md) (2026-12-29) and [`daily-universe-scope-expansion-2026-05-27.md`](./daily-universe-scope-expansion-2026-05-27.md) **Quote 72**, the existing `5 × 5,000 = 25,000` MainFeed envelope (`MAX_DAILY_UNIVERSE_SIZE = 25_000`, `0` extra sockets, `$0` AWS delta) additionally authorizes BSE `SENSEX` `OPTIDX` (`BSE_FNO`, wire code `8`, `BSE_OPTION_INDEX_UNDERLYINGS = ["SENSEX"]`), **nearest weekly expiry ONLY**, **ATM `± 25` strikes** (up to 102 contracts: 51 strikes × CE + PE), with full bucket parity (candles, ticks, seconds, `option_chain`/PCR/Greeks, daily export, `expiry_scope_check`) identical to NIFTY options. `FULL_CHAIN_INDEX_UNDERLYINGS` stays `["NIFTY", "BANKNIFTY"]` and `derivative_segment` stays strictly NSE-only; Tier 4 MCX `OPTFUT` dynamically trims via `fit_atm_window` (~14 → ~11 strikes/side) with cold-boot `unpriced_sensex_opt_reserve` ahead of MCX. `BANKEX`, `SENSEX50`, ALL BSE equities (`BSE_EQ`), ALL BSE stock options (`OPTSTK`), far-weekly/monthly SENSEX expiries beyond nearest weekly, and `depth-20`/`depth-200` on `BSE_FNO` (Dhan NSE-only vendor limit) remain **STRICTLY REFUSED**. Deploy constraint preserved: NEVER deploy during market hours (`08:40–15:52 IST`) nor while the daily export runs (`00:01` onward). Still ZERO live-order flips (`dry_run = true`, `[live_fill] enabled = false`), ZERO extra sockets, ZERO new CW alarms/metric filters/EMF names/phone pages, and frozen §28 untouched. Operator verbatim 2026-12-29: *"Please record the SENSEX calls and puts as well, from the next trading day on. Only the nearest weekly expiry, the strike next to the price and 25 strikes on each side, call and put (about 102 contracts, segment BSE_FNO), with the same candles, prices and seconds in the bucket as the NIFTY options have. This widens my own words of 15 and 20 August 2026 (options only of NIFTY and BANKNIFTY in full, NSE alone) for SENSEX alone. BANKEX, SENSEX50 and the shares of BSE stay out. The 25,000 places are full, so let the strikes of the commodity options shrink for it (now 14 on each side, about 3 fewer). Places in the code: derivative_segment and FULL_CHAIN_INDEX_UNDERLYINGS in crates/app/src/dhan_contract_universe.rs, and the refusals of BSE options in expiry_scope_check.rs and option_chain/layout.rs. Never deploy it during market hours, nor while the export runs (from 00:01)."*
> **⚠ 2026-12-30 WAVE 53 (PR 1, QUOTE 73) NON-DESTRUCTIVE TIER PAUSE FLAGS & ALL-EXPIRIES NIFTY/BANKNIFTY OPTIONS + ALL ~121 `IDX_I` SPOTS EXTENSION:** per [`websocket-connection-scope-lock.md`](./websocket-connection-scope-lock.md) (2026-12-30) and [`daily-universe-scope-expansion-2026-05-27.md`](./daily-universe-scope-expansion-2026-05-27.md) **Quote 73**, PR 1 adds non-destructive O(1) `[dhan_universe]` booleans (`subscribe_nse_equities`, `subscribe_other_index_futures`, `subscribe_stock_futures`, `subscribe_stock_options`, `subscribe_sensex_options`, `subscribe_mcx`, `index_options_all_expiries`) keeping all-on Wave 52 defaults in `config/base.toml` while `config/production.toml` pauses non-core tiers (`subscribe_* = false`, `cas_feed_enabled = false`) and enables `index_options_all_expiries = true` (**ZERO code deleted**). Active production universe keeps ALL ~121 `IDX_I` index spots (all 120 NSE `IDX_I` spots incl. `NIFTY`, `BANKNIFTY`, `INDIA VIX` 21, `GIFT NIFTY` 5024 + BSE `SENSEX` spot 51) + `NIFTY`/`BANKNIFTY` futures (6) + ALL active expiries & EVERY strike of `NIFTY` (18 exp) & `BANKNIFTY` (6 exp) (`~5,461` normal / `~6,969` peak contracts across 3 MainFeed sockets within the 5-socket / 25,000 cap). PR 1 touches ZERO Terraform, EC2, EBS, schedule, or AWS budget files (deferred strictly to PR 2 / Wave 54). Still ZERO live-order flips (`dry_run = true`, `sandbox_only_until = "2099-12-31"`, `[live_fill] enabled = false`), `depth_sockets_enabled = false`, ZERO extra sockets, ZERO new CW alarms/metric filters/EMF names/phone pages, and frozen §28 untouched; REJECT deleting stock/SENSEX/MCX code or S3 history, dropping `INDIA VIX`/`GIFT NIFTY`/`SENSEX`/NSE `IDX_I` spots, or mutating Terraform/EC2/budget in PR 1. Operator verbatim 2026-12-30: **Quote 73A:** *"dude see as of now can ypou subscribe one and only enitrely nifty and banknift alone only now dude all other subscriptiosn and evryhtign put it on hild ro paused dude okay dotn dleete or remove the code dude okay?"* / **Quote 73B:** *"but still keep all other indices spots as it is dude okay?"* / **Quote 73C:** *"even includign indiz vix gift nifty as well also dude okay?"* / **Quote 73D:** *"but we need all teh ocntarcts and all the expirires also ddude okay?"* / **Quote 73E:** *"yes approve both PR 1 and PR 2"*.
> **⚠ 2026-12-30 WAVE 54 (PR 2, QUOTE 73) SUB-₹2,500/MONTH INFRA, `t4g.large` MULTI-AZ, 40 GB gp3, EIP RELEASE, 16:30 IST STOP, 10-ALARM FREE TIER & `$27/MO` CAP FROM JAN 2027 (WEBSOCKET SCOPE UNCHANGED):** per [`websocket-connection-scope-lock.md`](./websocket-connection-scope-lock.md) (2026-12-30 SECOND), [`daily-universe-scope-expansion-2026-05-27.md`](./daily-universe-scope-expansion-2026-05-27.md) **Quote 73 PR 2**, `.claude/rules/project/aws-budget.md` §`OPERATOR RULING 2026-12-30`, and `docs/audits/2026-11-alarm-review.md`, Wave 54 executes the Quote 73E-approved PR 2 infrastructure right-sizing while leaving WebSocket connection/subscription scope and Wave 53 PR 1 pause flags 100% untouched (`≤ 5 × 5,000 = 25,000` MainFeed sockets, `0` extra sockets, `depth_sockets_enabled = false`, zero code deleted): instance lock `r8g.large → t4g.large` (8 GiB, multi-AZ preserved), `QDB_MEM_LIMIT=3g` / `mem_reservation: 1g`, `40 GB gp3` ceiling (3,000 IOPS / 125 MiB/s untouched; live downsize/rebuild operator-dispatched out-of-band), Elastic IP released (`enable_eip = false`, `attach_eip = false`, `address_check` disabled, constant drift-free outputs), weekday EC2 stop restored `00:35 → 16:30 IST` Mon–Fri (`cron(0 11 ? * MON-FRI *)`, `stop_check` `16:45 IST`, sweeps `11:25,35,45,55` & `12:15,25` UTC, honoring Quote 31 `drain-hold`), S3 `raw-frames/` direct `Standard → DEEP_ARCHIVE` at 30 days (Day-1 `GLACIER_IR` removed, zero expiration), **EXACT 10 AWS Free-Tier CloudWatch alarms (`$0.00/mo`: `instance-status-failed`, `system-status-failed`, `disk-used-high` lowered `90% → 85%`, `questdb-disconnected`, `questdb-wal-suspended`, `dhan-no-ticks-flowing`, `errcode-data-loss` over all 20 non-`PROC-01` free sparse log filters, `errcode-proc-01`, `hard-stop-guard-not-invoked`, `start-watchdog-not-invoked`; 53 removed alarms marked `REMOVE` in `docs/audits/2026-11-alarm-review.md`)**, EMF pruned `9 → 3` gauges, and `STANDING_BUDGET_KILL_USD = $27/mo` from 1 Jan 2027 (`₹2,489/mo` incl. 18% GST @ `₹92.19/USD`; sub-₹2,500/mo is an estimate, hard cap is `$27`, while `budget.tf` `limit_amount` stays `"80"` through 31 Dec 2026 pending the 1-line Jan 1, 2027 PR). Still ZERO live-order flips (`dry_run = true`, `sandbox_only_until = "2099-12-31"`, `[live_fill] enabled = false`), ZERO S3 expirations, `08:40–15:52 IST` market-hours deploy freeze unchanged, and frozen §28 `crates/trading/src/{indicator,strategy}/` untouched. Operator verbatim 2026-12-30: **Quote 73E:** *"yes approve both PR 1 and PR 2"*.

**The only WebSocket connections this product will EVER open:** (Dhan; the Groww second feed is governed separately per the 2026-06-19 extension above)

| WS type | Count | Allowed instruments | Mode |
|---|---|---|---|
| **Main feed** (`wss://api-feed.dhan.co`) | **1 conn** | 4 IDX_I SIDs ONLY: NIFTY=13, BANKNIFTY=25, SENSEX=51, INDIA VIX=21 (per `LOCKED_UNIVERSE` in `crates/common/src/locked_universe.rs`) | Ticker for IDX_I (16-byte packets) |
| **Order update** (`wss://api-order-update.dhan.co`) | **1 conn** | n/a (receives order events for orders we place) | JSON, MsgCode 42, filter `Source=P` |

**AWS-lifecycle PR #7 (2026-05-19) update:** the 218 NSE_EQ F&O underlying stocks dropped from the live universe. `SubscriptionScope` collapsed to a single-variant enum (`Indices4Only`). Compile-time prevention of any scope expansion. See `.claude/rules/project/websocket-connection-scope-lock.md` for the full LOCKED contract.

**Forbidden FOREVER (until operator explicitly re-approves):**

| ❌ Banned WS type | Why |
|---|---|
| Depth-20 (`depth-api-feed.dhan.co/twentydepth`) | Operator lock — not in scope for any phase |
| Depth-200 (`full-depth-api.dhan.co/?token=...`) | Same |
| Any 2nd/3rd/4th/5th main-feed conn | 4 SIDs fit on 1 conn (Dhan cap = 5,000/conn). More conns = wasted token + IP budget |
| Any new WS endpoint Dhan ships in future | Not in scope without operator re-approval |
| NSE_EQ / NSE_FNO / BSE_FNO / MCX / currency subscriptions — **except the §36/§36.7 FUTIDX contracts** (all monthly serials; NSE_FNO ×3 underlyings: NIFTY/BANKNIFTY/MIDCPNIFTY + BSE_FNO: SENSEX futures; operator quotes 2026-07-08 + 2026-07-10 in the banner above) | `SubscriptionScope` stays a single-variant enum; the ONLY runtime path that can emit an NSE_FNO/BSE_FNO subscription is the `IndexFuture` role (underlying-arity-4 + per-underlying serial envelope, ratcheted by `daily_universe_scope_guard.rs`) — everything else in this row remains impossible (hostile-review round 2, 2026-07-08: the pre-§36 "compile-time impossible" blanket rationale was stale for those two segments and is corrected here inline, matching the banner) |

**Reconnect parity (both allowed WS types):**

- First reconnect attempt: **0 ms (instant)** on both. Main feed via `compute_reconnect_base_delay_ms(0, _, _) → 0` (`connection.rs:1666`); order-update via `compute_reconnect_backoff_ms(1) → 0` (`order_update_connection.rs:639`, Phase 0 Item 4 fix 2026-05-15).
- Subsequent attempts: exponential backoff capped at `*_MAX_MS`.

**Mechanical guards (post-PR #7b):**

- `SubscriptionScope` is a single-variant enum (`Indices4Only`) in `crates/common/src/config.rs`. Adding a new variant requires a rule-file edit + ratchet update.
- `effective_main_feed_pool_size(_, _) → PHASE_0_MAIN_FEED_CONNECTION_COUNT = 1` (constant) in `crates/common/src/config.rs`. No path increases this.
- Source-scan ratchet `crates/core/tests/indices4only_scope_lock_guard.rs` (3 tests) blocks reappearance of the retired `FullUniverse` / `IndicesOnlyAllExpiries` / `IndicesUnderlyingsOnly` variants and the 3 retired `subscribe_*` flags anywhere in `crates/`.
- Depth-20 / depth-200 / Phase 2 / movers / greeks pipelines: all deleted from the codebase in earlier AWS-lifecycle PRs (#2, #3, #4, #5, #6a, #6b).

**Auto-driver one-liner:**

> "Sir, only 2 phone lines to Dhan EVER. Line 1: live price feed for 4 fruits (NIFTY, BANKNIFTY, SENSEX, INDIA VIX). Line 2: order confirmation notifications. NOTHING else. No phone for vegetable prices. No phone for 200 individual fruit stalls. EVER. If anyone tries to add a 3rd phone, this rule file + the compiler both reject the PR — the enum has only 1 variant; there is no place to put a 3rd phone line."

---

## Mechanical enforcement chain (the gates that fail-the-build)

| Gate | Where | What it catches |
|---|---|---|
| `pre-commit-fast-gate.sh` | every `git commit` | fmt + banned-pattern + secret-scan + version pin + 9 invariants |
| `pre-push-gate.sh` | every `git push` | 12 fast gates (~35s total) |
| `per-item-guarantee-check.sh` | pre-PR + `make wave-guarantee-check` | 15-row + 7-row matrix presence |
| `banned-pattern-scanner.sh` | pre-commit | `HashSet<u32>` / `.clone()` on hot path / etc. |
| `pub-fn-test-guard.sh` | pre-push | every pub fn has test or TEST-EXEMPT comment |
| `pub-fn-wiring-guard.sh` | pre-push | every pub fn has a call site |
| `plan-verify.sh` | pre-push | active plan items checked |
| `error_code_tag_guard.rs` | `cargo test` | every error code mentioned in a log has `code =` field |
| `error_code_rule_file_crossref.rs` | `cargo test` | every ErrorCode variant has rule-file mention |
| `dedup_segment_meta_guard.rs` | `cargo test` | every DEDUP key includes segment |
| `operator_health_dashboard_guard.rs` | `cargo test` | every counter has a Grafana panel **⚠ CORRECTED 2026-10-12 (deep audit TRU-8): `operator_health_dashboard_guard.rs` does not exist in the tree; NOT ENFORCED.** |
| `resilience_sla_alert_guard.rs` | `cargo test` | every counter has an alert rule **⚠ CORRECTED 2026-10-12 (deep audit TRU-8): `resilience_sla_alert_guard.rs` does not exist in the tree; NOT ENFORCED.** |
| `error_level_meta_guard.rs` | `cargo test` | flush/persist failures use `error!` not `warn!` |
| `scripts/bench-gate.sh` | post-merge | 5% regression budget on hot-path benches |
| `scripts/coverage-gate.sh` | post-merge | ratcheted per-crate floors (86.4–99.4 on the test-inclusive gate figure since 2026-11-13, plus production-only `[production]` floors; target 100%) per crate |
| `block-bypass.sh` (wired via `pre-tool-dispatch.sh`) | pre-bash | `--no-verify`, `git stash push/pop/apply/save`, `--dangerously-skip-permissions`, `gh pr merge --admin`, force-push to main/master |
| GitHub Actions CI | every PR | full 22-test battery + mutation + fuzz |

**Anything that needs to be true must be machine-checked. Hand-wave = REJECT.**

## Advisory automation (NOT gates — opt-in helpers)

Distinct from the build-failing chain above. These do NOT block commits/pushes/merges — they are slash-command tools or model-invoked skills that augment reasoning. Listed here so future sessions know they exist.

| Tool | Invocation | What it does |
|---|---|---|
| `/nse-fact-checker` skill (`.claude/skills/nse-fact-checker/`) | manual slash-command | Verifies NSE/Dhan/SEBI/Income-Tax rates against authoritative sources; recommends 5-line citation metadata for NEW rate/cost/regulatory constants. Trigger surface limited to external regulatory facts; pure protocol constants are covered by the gates above. |
| `/quality` skill | manual slash-command | Runs the 8-check quality pipeline locally (fmt/clippy/test/docs/banned-patterns/test-count/audit/deny) |
| `/health` skill | manual slash-command | Runs `make doctor` + `make validate-automation` for the 30-check observability sweep |

---

## Read-this-first protocol for ANY new session

Any new Claude Code session (CLI or web Cowork) opening this repo MUST:

```bash
# 1. Sync
git fetch origin
git pull <current-branch>

# 2. Mandatory reads (in order)
cat CLAUDE.md                                                            # project charter
cat .claude/rules/project/operator-charter-forever.md                    # this file (the forever rules)
cat .claude/rules/project/zero-loss-guarantee-charter.md                 # the per-PR/task/session GUARANTEE CHECK (2026-05-29)
cat .claude/rules/project/wave-4-shared-preamble.md                      # wave-4 specifics (still applies)
cat .claude/plans/friday-may-15-mega/INDEX.md                            # current state
cat .claude/plans/friday-may-15-mega/step-1-honest-envelope.md           # canonical reference
tail -50 .claude/plans/friday-may-15-mega/00-decisions-log.md            # recent locks

# 3. Auto-fire (handled by SessionStart hook — already wired)
# - run_doctor / summary_snapshot (CloudWatch alarms surfaced via run_doctor)

# 4. Ask operator: "I've read the charter. Current state is <X>. Continuing with <Y>?"
```

---

## Templates that MUST exist (so every artefact carries the charter)

| Template | Path | Purpose |
|---|---|---|
| PR template | `.github/pull_request_template.md` | every PR auto-asks for 15-row + 7-row matrix check |
| Task template | `.claude/plans/friday-may-15-mega/tasks/T00-example-template.md` | every Friday task carries the matrix |
| Plan-item template | (inline in plan files) | every plan item carries 9-box minimum |

---

## Summary (auto-driver one-liner)

> "Sir, this is the FOREVER contract. Every new chat I open, every PR I write, every task I claim — this file is the FIRST thing I read. Same rules: plain Telegram messages, 100% in 15 dimensions, honest envelope (no 'never disconnects' lies), kid-friendly explanations, 3-agent adversarial review on every PR. Mac dev = AWS prod identical. NEVER paraphrase the 100% claim without the envelope qualifier. NEVER use library jargon in operator-facing text. Mechanical gates catch every shortcut. This is the standard for tickvault forever."
