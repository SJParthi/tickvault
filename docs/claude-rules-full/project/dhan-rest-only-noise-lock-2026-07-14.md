# Dhan REST-Only Noise Lock — Operator Lock 2026-07-14

> **Authority:** CLAUDE.md > `operator-charter-forever.md` §D/§F >
> `websocket-connection-scope-lock.md` "2026-07-13 Amendment" §A.1 (the
> 2026-07-14 subsection recording the same quote) >
> `no-rest-except-live-feed-2026-06-27.md` §8 (the retained spot-1m +
> option-chain grant) > this file > defaults.
> **Scope:** PERMANENT. Every PR, every branch, every future Claude/Cowork
> session.
> **Operator-locked:** 2026-07-14 (verbatim quote below).
> **Auto-load trigger:** Always loaded (path is in `.claude/rules/project/`).

---

## §0. The verbatim operator demand (preserve exactly, do not paraphrase — expletives included)

**Quote (2026-07-14, relayed verbatim via the coordinator session):**

> "for Dhan except spot 1m and option chain nothing else should work… these
> fucking issues of mid profile and all other fucking issues of Dhan should be
> entirely removed… always make the telegram messages/notifications cleaner,
> always mention precisely which broker."

---

## §1. The rule (one line)

**The ONLY Dhan-scoped Telegram alerts that can ever fire are: (1) the DHAN
spot-1m pull failing/recovered, (2) the DHAN option-chain pull
failing/recovered, (3) the DHAN token-unobtainable Critical, (4) the
CloudWatch 4h token-remaining early-warning, and (5 — added 2026-07-16 per
the §2.2 dated row) the cadence expiry cross-broker DISAGREEMENT page (a
cross-broker data-integrity page naming BOTH brokers, not a Dhan-failure
family) — every other Dhan-era page, probe, watchdog
Telegram, and dead alarm is deleted or silenced; the token machinery
self-heals SILENTLY.**

---

## §2. The contract table (the final 4-item Dhan alert set + the §2.2 2026-07-16 cross-broker addition)

| # | Allowed Dhan alert | Variant(s) / route | Fires when |
|---|---|---|---|
| 1 ⚠RETIRED 2026-09-17 (§2.4) | Spot-1m pull failing / recovered | `Spot1mFetchDegraded` (High) / `Spot1mFetchRecovered` (Info) / `Spot1mSidNotServed` (High) / `Spot1mSidServedRecovered` (Info) | the per-minute spot leg's persist-gated 3-minute escalation edge (`rest-1m-pipeline-error-codes.md`) |
| 2 ⚠RETIRED 2026-09-17 (§2.4) | Option-chain pull failing / recovered | `ChainFetchDegraded` (High) / `ChainFetchRecovered` (Info) / `ChainEntitlementAbsent`/`Confirmed` / `ChainExpirylistFailed` (High) / **`Chain1mUnderlyingNotServed` (High) / `Chain1mUnderlyingServedRecovered` (Info) — added 2026-07-14 per the §2.1 dated directive (the Dhan mirror of the Groww #1537 per-underlying detector)** | the chain leg's own edges (`rest-1m-pipeline-error-codes.md`) |
| 3 | Token could not be obtained | `AuthenticationFailed` / `TokenRenewalFailed` (both Critical; reworded 2026-07-14 to plain English naming DHAN + the consequence; consequence line re-worded 2026-10-01 to "the Dhan live price feed cannot connect or reconnect until this is fixed", see §2.4 "2026-10-01") | mint/renewal is TERMINALLY dead — the mid-session watchdog pages **ONCE PER FAILING EPISODE** (H1a latch, 2026-07-14 fix round — never the pre-fix ~30-min repeat) on EITHER (a) a forced re-mint failing terminally OR (b) the H1b attempt cap: `REMINT_MAX_ATTEMPTS_PER_EPISODE` (= 3) re-mints all "succeeded" yet the profile stayed REAL-invalid (dead-dataPlan/segment class — the body names the N re-logins + that the spot-1m/chain pulls are blocked). The latch resets on a clean profile cycle. (Its terminal arm emits `AuthenticationFailed` directly, since `force_renewal` -> `acquire_token` pages nothing on a non-RESILIENCE-03 permanent failure; the Telegram body is redacted + truncated via the house sanitizer — M2.) |
| 4 | Token expires soon (4h early warning) | CloudWatch alarm `tv-<env>-token-remaining-low` on `tv_token_remaining_seconds` → SNS → Telegram Lambda | the renewal loop stopped renewing (the watchdog-of-the-renewal-loop). The Lambda's wording is ANOTHER session's scope. |

> **⚠ ROWS 1 AND 2 ARE RETIRED (2026-09-17) — the surviving Dhan Telegram set is
> rows 3 and 4 plus the family-(5) live-lane signals.** Their producers (the
> per-minute spot-1m and option-chain REST legs) were deleted by the operator's
> SOCKETS-ONLY narrowing, so the eleven variants they carried have no production
> constructor and are deleted rather than allowlisted. Full record, including what
> is LOST and the family-3 body-wording follow-up: **§2.4** at the end of this file.
> The rows stay in place per house convention (annotate, never rewrite).

**§2.1 — 2026-07-14 (same day, second directive): the family-(2) row gains the per-underlying
not-served pair.** Coordinator-relayed operator directive (verbatim intent, labeled as such —
the §38.0-Context-3 convention): *"make the Dhan option-chain capture complete and precise,
cross-cover the Groww gaps, and be loud on any empty or partial chain — never a silent gap."*
The motivating incident is the 2026-07-14 Groww NIFTY expiry-day cutoff (14:54 IST, 2xx/zero
strikes, `ok=2/empty=1` all afternoon, ZERO pages — PR #1537); the Dhan chain leg carries the
IDENTICAL blind spot (`chain_minute_fully_failed` requires `ok == 0`). Per this directive the
family-(2) row is extended with `Chain1mUnderlyingNotServed` (High, one page per underlying per
episode, edge-latched, ~10-minute detection latency) + `Chain1mUnderlyingServedRecovered` (Info,
falling edge). This is a variant EXTENSION of family (2), not a 5th family: it still means
"the Dhan option-chain pull is failing" — scoped to one index. Everything else in §2 stands;
the deleted/silenced table is untouched.

**§2.2 — 2026-07-16: the cadence expiry cross-broker DISAGREEMENT page joins the allowed
set.** Authority: the OPERATOR's 2026-07-16 cadence/expiry-disagreement directive, relayed
via the coordinator session (verbatim intent, labeled as such per the house §38.0-Context-3
convention — this dated row is the rule-file edit §3 demands before any new Dhan-scoped
page): a cross-broker expiry split must page the operator as a real Telegram alert, never a
log-only line. The coordinator's implementation ruling relaying it (verbatim): *"R6 —
expiry cross-broker disagreement must be a REAL typed
NotificationEvent Telegram page (not log-only) + a dated 2026-07-16 row in
dhan-rest-only-noise-lock-2026-07-14.md §2."* The cadence scheduler's pre-market expiry
resolution (`cadence-error-codes.md` §0) can find Dhan's and Groww's contract lists
DISAGREEING on today's policy expiry for one underlying — Dhan's exchange-sourced date WINS
and keys BOTH lanes. The new page is `NotificationEvent::CadenceExpiryDisagreement` (High):
edge-latched ONCE per underlying per day (the day-locked store's `newly_disagreeing` latch),
body names BOTH brokers + both dates + that the Dhan date now keys both lanes (plain English
per the 10 commandments). This is a CROSS-BROKER data-integrity page, not a Dhan-failure
family: it fires only when both brokers resolved and their answers split — never per wave,
never on a single-broker outage (those stay the log-only `expiry_unresolved` stage + the
pre-market deadline page). Emit site: the `newly_disagreeing` arm in
`crates/core/src/cadence/runner.rs`; sink threaded from boot via `cadence_boot.rs`.

> **RETIRED 2026-08-21 -- this page can no longer fire, and the row stays as the
> dated record of why.** The 2026-08-21 directive removed the second broker
> entirely (authorization in `websocket-connection-scope-lock.md`, "2026-08-21
> (THIRD quote of the day)"). A cross-broker disagreement needs two brokers to
> resolve and disagree; with one, `newly_disagreeing` is unreachable. The
> `CadenceExpiryDisagreement` variant, its emit arm and the `notifier` the boot
> threaded to reach it are all deleted -- leaving them would have meant a
> declared Telegram family that nothing can send, which is exactly the
> permanently quiet surface this table's deleted rows exist to prevent. The
> four-item Dhan family is UNCHANGED by this retirement: this was a
> cross-broker data-integrity page, never a Dhan-failure family, so nothing in
> the count moves. Re-introducing a cross-vendor parity page needs a second
> live vendor AND a fresh dated quote here first.

| Component | Disposition |
|---|---|
| Mid-session profile watchdog Telegram pages (`MidSessionProfileInvalidated` Critical + `TokenForcedRemintTriggered` High) | **Variants DELETED.** The 900s `/v2/profile` probe + the AUTH-GAP-05 forced re-mint machinery are KEPT and run SILENTLY (coded `error!` + counters only); a terminal re-mint failure routes to the family-(3) Critical. |
| AUTH-GAP-05 latch re-arm (GAP-04, 2026-07-14 backstop) | **ADDED, silent:** while a failing episode persists, `decide_remint` re-arms the retry-once latch every 2nd failing 900s cycle (~30 min retry cadence), still honoring the ~125s mint cooldown + the RESILIENCE-03 lock refusals — **BOUNDED (H1b, fix round) at `REMINT_MAX_ATTEMPTS_PER_EPISODE` (= 3) mints per episode**; the cap fires the once-per-episode family-(3) Critical when the profile is still invalid, closing the silent dead-dataPlan loop (~48 silent mints/day pre-fix). A persisting LOCK-LOST episode re-logs the RESILIENCE-01 refusal at the same ~30-min cadence (log-only, no mint, no Telegram from that arm). No routine Telegram from this path. |
| REST-stack stale-token sweep (GAP-02, 2026-07-14 backstop) | **ADDED, silent:** `dhan_rest_stack` Phase 3 runs `force_renewal_if_stale(14400)` every 900s (`DHAN_REST_STACK_TOKEN_SWEEP_INTERVAL_SECS`) — the renewal-loop-halt backstop the lane's 4h sweep used to be. Not market-hours-gated. Terminal failure pages via family-(3). SUPERVISED (fix round: the house respawn pattern — a silent sweep death would re-open the audited gap; unwind-build self-heal only, release panics abort). Honest wording note (fix round): the ~23h renewal loop is NOT an independent retry — it HALTS PERMANENTLY after its circuit-breaker cycles; this sweep + the AUTH-GAP-05 watchdog are the retries. |
| Shared mint-cooldown gate (H3, 2026-07-14 fix round) | **ADDED, silent:** `TokenManager::renew_with_fallback` — the ONE shared re-mint entry (watchdog + GAP-02 sweep + renewal loop + `force_renewal*`) — SKIPS the `generateAccessToken` fallback with a coded warn + typed refusal (`mint-cooldown` prefix; never a page, never burns the episode latch) while a previous mint ATTEMPT is younger than the ~125s Dhan cooldown. Closes the AG5-R2-1 flagged residual the 900s sweep had tightened 16x. The boot-time `initialize` retry loop is deliberately UNGATED (calls `acquire_token` directly; owns its own >=130s floor — no boot deadlock; source-scan pinned). |
| Token-health gauge poller supervision + pre-#1522 residual (GAP-06 + M6, fix round) | The re-homed poller is SUPERVISED like the sweep. **ACCEPTED residual (M6):** on a hypothetical `dhan_enabled=true` boot BEFORE #1522 merges, the LANE path no longer spawns the poller (its main.rs spawn sites are deleted) and the stack does not run — so `tv_token_valid` would go unpublished for that boot shape. Accepted because prod is dhan-OFF (config + the Phase-A 409 refusal) and #1522 (which deletes the lane's fast arm) merges FIRST; this PR rebases after. |
| REST canary (`rest_canary_boot.rs`, REST-CANARY-01 probes 09:05/12:00/15:25 IST) | **Module + both spawn sites + the `rest-canary-01` CloudWatch filter/alarm DELETED.** The legs self-detect REST death in ~3-4 min via their own escalation edges — strictly better than 3 fixed slots. `ErrorCode::RestCanary01ProbeFailed` variant retained until C4 — **DELETED in the C4 sweep (2026-07-15)**. |
| No-tick watchdog (`no_tick_watchdog.rs`, `NoLiveTicksDuringMarketHours` Critical) | **Module + variant + both spawn sites DELETED.** Its heartbeat was fed ONLY by the retired Dhan tick pipeline; Groww stall detection is FEED-STALL-01 + the market-hours-liveness alarm. |
| Fast-boot cached-token validation (`fast_boot_validation.rs`, AUTH-GAP-06) | **Module + sole call site DELETED** (the Dhan-gated fast arm is dead with `dhan_enabled=false` and dies in #1522). `ErrorCode::AuthGap06…` variant retained until C4 — **DELETED in the C4 sweep (2026-07-15)**. |
| Token-health gauge poller (`token_health_gauge.rs`, `tv_token_valid` + live `tv_token_remaining_seconds`) | **RE-HOMED (GAP-06, 2026-07-14 — supersedes the same-day delete ruling):** the module is KEPT; the lane/fast-arm spawn sites in main.rs are DELETED; `dhan_rest_stack` Phase 3 spawns it, so the gauges stay alive on dhan-off boots even after a renewal-loop circuit-breaker halt (which kills the 30s in-loop gauge writer) — keeping alarm #4 sighted. |
| Order-update WS spawn (`dhan_rest_stack` Phase 5a) + its 2 alarms (`tv-<env>-order-update-ws-inactive`, `tv-<env>-order-update-reconnect-storm`) | **Spawn + alarms DELETED** per `websocket-connection-scope-lock.md` §A.1. The core module `order_update_connection.rs` is RETAINED DORMANT (unit tests stay) for the live-trading re-wire — re-spawn or module deletion needs a fresh dated quote in the scope-lock file first. |
| `observability-architecture.md` paging list | REST-CANARY-01 removed from the Filtered+alarmed set (dated note; the paging drift guard pins tf↔doc↔emit). |

### §2a. Order-execution family (cluster C, PR #1554 — a SEPARATE landed family, NOT a Dhan REST alert)

The §2 4-item set is the **Dhan REST-only surface** (spot-1m / option-chain /
token). Distinct from it, the **order-execution family** — the cluster-C
order-side observability that landed on `main` in **PR #1554** — dispatches its
OWN typed Telegram events from `crates/app/src/order_observability.rs`
(the order-side consumer's `OmsAlertBridge` / `RiskAlertBridge` sinks):
`NotificationEvent::OrderRejected`, `NotificationEvent::CircuitBreakerOpened`,
and `NotificationEvent::RiskHalt`. These fire on the OMS order path (order
rejects, circuit-breaker transitions, risk halts) in the paper/dry-run layer —
NOT on the Dhan REST data-pull surface — so they are **outside** the §2 count
and are NOT governed by the §3 "new Dhan-scoped REST Telegram page" REJECT.

**This subsection is a rebase-reconciliation note (2026-07-14):** it DOCUMENTS
the pre-existing, landed #1554 dispatch sites so the exit-order lockout guard
(`dhan_exit_order_lockout_guard::exit_layer_emits_no_telegram_dispatch`) — which
requires this file to carry an `order execution` family row once any order-path
`NotificationEvent` dispatch site exists — reconciles cleanly with `main`. It
introduces NO new emit. **The 🔷 DHAN exit-order layer itself stays
Telegram-free** (engine exit region + `exit_rules.rs` + `exit_execution.rs` are
sink-free; EXIT-ORDER-01 / EXIT-VERIFY-01 remain log-sink-only) — the guard's
part (a) still enforces that verbatim. Any FUTURE change that routes the exit
layer's own signals to Telegram remains a REJECT under §3 until an operator
dated quote lands here.

---

## §3. What a PR that violates this lock looks like (REJECT)

- Adds ANY new Dhan-scoped Telegram page outside the §2 4-item set without a
  fresh dated operator quote HERE first.
- Re-introduces the mid-session profile / forced-re-mint Telegram pages, the
  REST canary, the no-tick watchdog, the fast-boot validation call, or the
  order-update spawn (each needs a fresh dated quote; the order-update
  re-wire additionally needs the scope-lock §A.1 edit).
- Removes the SILENT self-heal machinery this lock deliberately KEEPS: the
  900s profile probe, the AUTH-GAP-05 forced re-mint + its GAP-04 latch
  re-arm, the GAP-02 REST-stack token sweep, the re-homed token-health gauge
  poller, or the `tv-<env>-token-remaining-low` alarm.
- Downgrades / removes the family-(3) Critical on a terminally-dead token
  (silent terminal failure = Rule-11 false-OK).
- Makes a Dhan-scoped Telegram body stop naming the broker (the operator's
  "always mention precisely which broker" — the 🔷 DHAN badge and/or the word
  Dhan in the body).

Any such PR MUST be rejected in review even if the operator approves verbally
— the operator must update this rule file FIRST with a dated quote.

---

## §4. Honest envelope (mandatory per operator-charter §F)

> "100% inside the tested envelope, with ratcheted regression coverage: a dead
> Dhan token is detected within minutes by the legs' own persist-gated
> escalation edges (SPOT1M-01 / CHAIN-02 → the family-(1)/(2) High pages), and
> a SINGLE-underlying vendor cutoff (the 2026-07-14 class) pages within ~10
> counted minutes via the family-(2) `Chain1mUnderlyingNotServed` edge (a
> mid-day task respawn restarts the streak — worst case ~doubles that
> latency), and it
> self-heals SILENTLY via three retained mechanisms (the 900s profile probe's
> AUTH-GAP-05 forced re-mint with the GAP-04 ~30-min latch re-arm, the GAP-02
> 900s `force_renewal_if_stale(4h)` stack sweep, and the ~23h renewal loop);
> a TERMINALLY-unobtainable token pages ONE family-(3) Critical PER FAILING
> EPISODE naming Dhan + the consequence (H1a latch; re-armed only by a clean
> profile cycle), and a token whose re-mints "succeed" while the profile
> stays invalid (dead dataPlan/segment) pages the SAME once-per-episode
> Critical after `REMINT_MAX_ATTEMPTS_PER_EPISODE` (= 3) re-logins (H1b cap)
> instead of re-minting silently forever. NOT claimed: (a) same-day heal of a Dhan-side-KILLED but
> locally-fresh token AFTER market close — the profile probe is
> market-hours-gated and the 4h sweep only re-mints on <4h local headroom, so
> the post-close 15:33:30 spot sweep can still fail on such a token until the
> next boot's init re-mints (bounded to one post-close window; the in-session
> surface is covered); (b) detection latency below the legs' 3-minute edges —
> the deleted REST canary's 3 fixed probe slots were strictly slower, not
> faster, than the always-on edges; (c) any order-update capture — the socket
> is deliberately closed until live trading (dry_run=true, events were
> counted-then-discarded); (d) `tv_token_valid`/`tv_token_remaining_seconds`
> publication on a dhan-ON lane boot BEFORE #1522 merges — the lane's poller
> spawn sites are deleted and the stack does not run on that boot shape
> (M6 ACCEPTED residual: prod is dhan-off and #1522 merges first)."

---

## §5. Auto-driver / Insta-reel explanation

> Sir, the Dhan supplier now does exactly TWO jobs for the juice shop: once a
> minute he phones in the official price card (spot 1m) and the option-coupon
> sheet (option chain). So the phone should ring about Dhan for exactly FOUR
> reasons: the price card stopped coming, the coupon sheet stopped coming, the
> shop KEY could not be cut at all, or the key expires in 4 hours. Everything
> else — the old "checking his pulse three times a day", the "no fruit prices
> heard" siren from the removed live board, the confirmation line that kept
> ringing about a phone nobody uses — is ripped out. If the key jams, the boy
> quietly re-cuts it himself every half hour; you only hear about it if the
> key genuinely cannot be cut. And every message now says WHICH supplier it is
> about — Dhan or Groww — right at the top.

---

## §6. Trigger (auto-loaded paths)

Always loaded. Reinforced on any session editing:
- `crates/app/src/dhan_rest_stack.rs`
- `crates/core/src/auth/mid_session_watchdog.rs`
- `crates/core/src/auth/token_health_gauge.rs`
- `crates/core/src/notification/events.rs` (any Dhan-scoped variant)
- `deploy/aws/terraform/error-code-alarms.tf` / `app-alarms.tf`
- Any file containing `MidSessionProfileInvalidated`,
  `TokenForcedRemintTriggered`, `NoLiveTicksDuringMarketHours`,
  `rest_canary`, `fast_boot_validation`, `run_order_update_connection`, or
  `DHAN_REST_STACK_TOKEN_SWEEP_INTERVAL_SECS`
(2026-07-16, operator directive events 38df2073 + 157f7cd0) The paper-mode, receive-only order-update re-spawn is AUTHORIZED (config `[dhan_order_push] enabled = false`, default OFF). The channel is Telegram-SILENT (`notifier: None`) — the 4-item Dhan Telegram family is UNCHANGED and the 2 deleted CloudWatch alarms STAY deleted. Observability is coded logs + counters (`tv_dhan_order_updates_total`, `tv_dhan_order_push_respawn_total`) + ws_event_audit + order_audit rows only. Live order fire remains locked.

### 2026-07-21 — [dhan_order_push] PAPER ACTIVATION prep (DRAFT PR; operator-go pending)

Prep lane (coordinator-routed, 2026-07-21): `config/base.toml [dhan_order_push]
enabled` flips to `true` so the authorized (2026-07-16, events 38df2073 + 157f7cd0)
receive-only paper order-update re-spawn from `dhan_rest_stack` begins capturing.
The channel stays Telegram-SILENT (`notifier: None`) — the 4-item Dhan alert family is
UNCHANGED and the 2 deleted CloudWatch alarms STAY deleted; observability remains coded
logs + `tv_dhan_order_updates_total` / `tv_dhan_order_push_respawn_total` +
ws_event_audit + order_audit mode='paper' rows. Serde default stays OFF; live order
fire remains locked. The operator's go for the merge lands here verbatim:
<OPERATOR-GO-HERE>

---

## §2.3 — 2026-08-14: the REVIVED LIVE-LANE alert family joins the allowed set

**The verbatim operator authorization (2026-08-14, typed directly in-session — preserve
EXACTLY, typos included):**

> "Go ahead with the entire fixes dude okay? Not per Sid cloudwatch right per websocket
> connections or entire webscoket connections right dude ami right dude"

Given in DIRECT response to a message whose priority table listed, as item 3 of eight,
*"Stop the console lying + wire alarms"* — for a lane the same message had just shown to
have **zero CloudWatch alarms and zero Telegram events**. This dated row is the rule-file
edit §3 demands before any new Dhan-scoped page, and it is recorded BEFORE the terraform
lands.

**Why this file, when its §1 governs the REST-only surface.** When this lock was written
on 2026-07-14 the Dhan live WebSocket had been retired for a day, so "Dhan-scoped alert"
and "Dhan REST alert" were the same set. The 2026-08-09 revival re-created a Dhan surface
this lock never contemplated. Rather than let a whole live lane page the operator through
a gap in an unrelated file's wording, the family is declared HERE, under the same
discipline as the other four.

**The new family (5) — LIVE-LANE INTEGRITY.** Four alarms, all on metrics that **already
exist and are already shipped to CloudWatch today with nothing consuming them**:

| Metric | Alarm fires when | Why it is not noise |
|---|---|---|
| `tv_dhan_feed_stack_up` | `< 1` | The lane is down. Today this can only be discovered by opening a console that reports a hardcoded constant. |
| `tv_ticks_dropped_total` | non-zero over a window | The repo's own EMF notes call this "the single largest tick-loss window". It is billed and shipped today with **no alarm** — paying to publish a number nobody watches. |
| `tv_dhan_ws_park_total` | non-zero | A socket has parked PERMANENTLY on a fatal disconnect and will never dial again. Silent today. |
| `tv_dhan_feed_drain_respawn_total` | exceeds its restart cap | The drain died repeatedly; the lane is carrying nothing. |

**Deliberately NOT alarmed, and the reason recorded so it is not "fixed" later:**
per-instrument latency and per-instrument silence. Latency alarms on a per-instrument
basis would page constantly, because Dhan's LTT is last-TRADE time and a thin option is
legitimately minutes stale — that is the instrument being quiet, not the feed being
broken. Silence is already owned by `scan_silence` → `RISK-GAP-03`. Adding a second
signal for the same condition would produce two contradicting pages for one event.

**Cardinality is bounded by design (the operator's own correction, second sentence of the
quote above):** latency is dimensioned **per WebSocket connection — 16 fixed slots** —
never per instrument. Per-instrument figures live in RAM and are served over the existing
API. This is not a preference: 4,565 per-instrument CloudWatch metrics ≈ $1,369/mo
against a budget whose AUTOMATIC action is `STOP_EC2_INSTANCES`, i.e. the observability
feature would stop the trading box. 16 dimensions ≈ $4.80/mo.

**Cost:** +4 alarms + the per-connection latency dimensions ≈ **$6–7/mo**. This is
inside the operator's ₹7,500/mo ceiling ONLY alongside the Elastic-IP release he already
approved on 2026-07-19 (−₹361/mo); without that lever the high-side envelope sits ~₹118
under the ceiling, which is not real margin. Stated plainly rather than absorbed
silently.

**The §2 four-item REST family is UNCHANGED.** This family covers the LIVE lane only.
Every "deleted or silenced" row in §2's second table stays deleted and silenced — the
mid-session profile pages, the REST canary, the no-tick watchdog, and the two
order-update alarms are NOT revived by this row.

**What a PR that violates §2.3 looks like (REJECT):** adds a per-INSTRUMENT CloudWatch
dimension for latency or any other live-lane signal; adds a live-lane page outside the
four metrics above without its own dated row here; re-introduces any of the §2 deleted
alarms under cover of this family; or claims sub-second latency accuracy anywhere in an
operator-facing surface (the ±1 s floor is structural — Dhan's LTT is whole seconds).

### §2.3a — 2026-08-15 amendment: the DURABLE FLOOR joins family (5), and one row of §2.3 was wrong

**The verbatim operator authorization (2026-08-15, typed directly in-session):**

> "fix evryhtign dude okay?"

Given in DIRECT response to a table whose top open row read **"No loss counter pages
you — High — alarms need the market-hours gate's named list"**. That row is the scope
this quote authorizes, and this dated edit lands BEFORE the terraform, per §3.

**First, a correction to my own §2.3 (Rule 11 — a stale row manufactures false work).**
§2.3 lists four metrics, and the fourth is **`tv_dhan_feed_drain_respawn_total` "exceeds
its restart cap"**. That metric **has ZERO emit sites** — verified by source scan
2026-08-15 — and is not in the EMF allowlist, because **the drain is not respawned at
all**. If it dies the lane is over, and `tv_dhan_feed_stack_up` falls to 0, which
family-(5) alarm #1 already pages on. Building the fourth alarm as written would have
created a filter that can never match: a permanently-green dead monitor, which is the
`ws-reinject-01` / `tick-conserve-01` precedent this repo has retired twice before.
**That row is WITHDRAWN.** The correct signal for a dead drain is alarm #1.

**Second, the metric §2.3 should have named instead — `tv_dhan_ws_wal_dropped_total`.**
It is the most serious counter in the lane and it is unalarmed today:

| | `tv_ticks_dropped_total` (alarmed 2026-08-14) | `tv_dhan_ws_wal_dropped_total` (this row) |
|---|---|---|
| Where the loss happens | between the WAL and QuestDB | **before the WAL** |
| Is the frame on disk? | yes | **no** |
| Recoverable in principle | yes — the bytes exist | **no — they were never written** |

So the alarm that shipped watches the *recoverable* half of the loss chain while the
*unrecoverable* half watches nothing. `WalRingSink` counts a drop when the durable
floor — the capture-at-receipt guarantee this entire architecture is built on — did not
hold, and there is no other signal for it: the frame is simply gone, with no payload to
count downstream and no error anywhere later.

**Third, RISK-GAP-03 (`instruments never ticked / gone silent`) joins as log-filter.**
The 2026-08-12 note that wired `scan_silence` recorded plainly that its `error!` is
**log-sink-only**, and that alarming the gauges "needs the market-hours window gate". It
does not: the app already gates the emit to the CONTINUOUS session and edge-latches it
to one per episode, so a **coded-error log filter** carries the same signal with no gate
Lambda change, no threshold baseline, and a sparse near-free derived metric. A
silently-failed subscribe has **no other evidence in the entire system** — no payload,
no parse failure, no log line of its own — so absence measured against a seeded key is
the only thing that can ever report it.

> **⚠ CORRECTED 2026-09-10 — "the app already gates the emit to the CONTINUOUS
> session" was true of the per-instrument silence page and FALSE of the
> dead-CLASS report that carries the same code.** `report_dead_classes`
> ("instrument class produced NOTHING since subscribe") runs inside the scan,
> ABOVE the 30-second arm's market-hours gate, and it fired `RISK-GAP-03` for
> `NSE_FNO` at **08:33 IST and 09:00 IST on 2026-09-10**: ~22,000 option
> contracts seeded at the 08:31 boot, warmup elapsed, and — because nothing
> trades before the 09:15 bell — every one of them still never-ticked. Dead by
> construction, on every trading morning, into the log-filter alarm this row
> created. FIXED the same day: the class verdict is judged only when the scan's
> own wall clock is inside the continuous session (`ist_secs_of_day_from_millis`
> → `is_within_market_hours_ist`), and the latch stands down outside it so the
> first in-session sweep raises a genuine edge. The alarm, its threshold and
> its cost are unchanged; only the false morning page is gone. Pinned by
> `the_dead_class_verdict_is_deferred_until_the_continuous_session`.
>
> > **AMENDED 2026-09-10 (same day, hours later, by an adversarial re-read of
> > this very fix) — "only the false morning page is gone" was WRONG, and the
> > half it missed is the one this file already had a rule for.** The gate
> > shipped with the WALL CLOCK alone. The SIBLING per-instrument silence page,
> > on the SAME 30-second arm, has required `silence_page_allowed_today()` — the
> > TRADING CALENDAR — since **2026-08-14**, added for exactly this shape: the
> > EventBridge start rule is `MON-FRI`, which INCLUDES NSE holidays, so on a
> > weekday holiday the lane seeds the whole universe, receives nothing —
> > correctly, the market is shut — and every seeded instrument crosses the
> > floor at once. The class report inherited the market-hours half and NOT the
> > calendar half, so on a holiday the box would have paged `RISK-GAP-03` for
> > EVERY seeded segment at 09:15: the same regression the 2026-08-14 note
> > closed, re-created one function up, inside the change that closed its
> > sibling.
> >
> > FIXED in the same PR: the gate is now
> > `dead_class_verdict_is_due(in_session, trading_day)` — a named pure function
> > so the holiday case has a real test instead of a process-global `OnceLock`
> > fixture — fed by `is_within_market_hours_ist(...)` AND
> > `silence_page_allowed_today()`. Pinned by
> > `a_weekday_holiday_never_judges_a_class_dead` (the logic) and
> > `the_dead_class_gate_consults_both_the_clock_and_the_calendar` (the wiring,
> > because a pure function nothing calls with both halves is worth nothing).
> >
> > **Still NOT claimed, and it is a REAL residual:** the first in-session sweep
> > can land at 09:15:00.x, before any option contract has printed. At that
> > instant ~22,000 contracts seeded at 08:31 are past warmup and have never
> > ticked, so a whole class can still read dead in the first sub-second of a
> > genuine trading day. There is no post-bell grace; the sibling page has one
> > (`SILENCE_SCANS_BEFORE_ALERT`) and the class report does not. Recorded
> > rather than fixed here: adding a grace changes WHEN a real dead class is
> > reported, which is its own decision.
> >
> > > **RESOLVED 2026-09-10 (same day, hours later) — the grace now exists, and
> > > it is DERIVED from the sibling rather than restated.** The paragraph above
> > > closes with *"Recorded rather than fixed here: adding a grace changes WHEN
> > > a real dead class is reported, which is its own decision."* That decision
> > > was put to the operator with this item enumerated and answered *"Fix and
> > > resolve everything I don't want any open items dude okay?"* — the
> > > §28.2/§28.3 authorization shape this repository already accepts.
> > >
> > > `DEAD_CLASS_SCANS_BEFORE_REPORT` is a `const` block that CASTS
> > > `SILENCE_SCANS_BEFORE_ALERT`, with a compile-time `assert!` on the range —
> > > so the two can never drift to different numbers, and raising the sibling
> > > past a `u8` fails the build rather than silently clamping to 255 scans
> > > (two hours). `dead_class_dead_scans: [AtomicU8; SEGMENT_CLASS_COUNT]`
> > > counts CONSECUTIVE in-session dead sweeps per class; a class that ticks
> > > again resets its own counter to zero, and the out-of-session stand-down
> > > clears the whole array beside the latch.
> > >
> > > **The load-bearing detail, stated because it is the way this fix could
> > > have been silently wrong:** below the threshold the class's bit is CLEARED
> > > from the value that becomes the latch. `current` IS the next sweep's
> > > `previous`, and a latched bit reads as *"already reported this episode"* —
> > > so holding the bit during the grace would have consumed the episode
> > > without ever emitting, turning a grace into permanent silence. The gauge
> > > still counts the class as dead throughout, so a dashboard shows the live
> > > state while the log waits for evidence.
> > >
> > > Bite-proven in both directions: deleting the three-line gate fails
> > > `the_dead_class_rollup_is_wired_into_the_live_silence_sweep`,
> > > `the_dead_class_verdict_is_deferred_until_the_continuous_session` and
> > > `a_class_that_ticks_again_restarts_the_dead_class_grace`; restoring it
> > > passes all six. The deferred-until-session test now asserts BOTH halves —
> > > that the pre-open sweeps contribute NOTHING to the in-session run, which
> > > is what stops the gate merely postponing the false report to the bell.
> > >
> > > **What this costs, honestly:** a genuinely dead class is now reported ~30
> > > seconds later than before (one extra sweep at `SILENCE_SCAN_INTERVAL_SECS`).
> > > That is the trade the paragraph above said needed deciding, and it is the
> > > same trade the per-instrument page has been making since it was written.
> > > No alarm, no metric and no EMF name changes — this is a log-emit gate on
> > > an existing coded error.
> >
> > The reusable half is the one this file keeps recording: **the fix for a
> > false page is the place to check whether the sibling leg already solved a
> > harder version of the same problem.** The calendar gate was eleven lines
> > away, with a comment naming this exact failure, and the fix walked past it.

**Family (5) is therefore SIX signals, not four:** lane down · socket parked · ticks
dropped · **durable floor breached (new)** · **connected-but-silent (new)** · [the
withdrawn drain-respawn row]. Cost: **+1 metric alarm ≈ $0.10/mo** and **+1 errcode
log-filter alarm ≈ $0.10/mo** (sparse, dimensionless, billed only in hours the code
fires) — **~$0.20/mo total** against the $100 kill-ceiling whose 90% line is $90.

**Still NOT claimed:** `tv_dhan_ws_subscribe_failed_total`, `tv_dhan_ws_ring_full_total`,
`tv_dhan_ws_ring_bytes_full_total`, `tv_tick_persist_errors_total`,
`tv_tick_rows_refused_total` and `tv_dhan_feed_seals_dropped_total` remain **visible but
unpageable** — charted on the operator dashboard since 2026-08-15, alarmed by nothing.
That is a deliberate stopping point rather than an oversight: each would add ~$0.10/mo,
several are downstream symptoms that the two alarms above would already have fired for,
and a family of eleven pagers for one subsystem trains an operator to ignore all of
them. Listed here so the gap is a decision on the record, not something to be discovered
from a quiet dashboard.

### §2.3b — 2026-08-21: the lane can carry ZERO ticks and page nobody; and the contract path has no counters at all

**The verbatim operator authorization (2026-08-21, typed directly in-session — preserve
EXACTLY, expletives and typos included):**

> "fix evrythgin entiley dude okay i cannot miss even a single ticks and neevr eevr due to ebs iops volume mibs or because of any fucking issues like codes configruatiosn aws instance kernel memory pressure or confirguation or it can be any issues or any extreme worst case permutations an dcombiantions of entire worst cases also this should never ever fuckign happen bro okay? so whatevr is needed or reocmmeneded go ahead with the entire fixes and solutions dude oaky?"

Given in DIRECT response to a plan whose Phase 2 named exactly these two items and
stated plainly that both were **blocked on a dated row in this file** — this file's §3
makes any new Dhan-scoped page a REJECT without one. This row is that authorization,
recorded HERE first, before the terraform, per the rule-file-first law.

**Why the first one matters more than any alarm already in family (5).** Every one of
the ten live-lane alarms answers *"did something break"*. Not one answers *"is the feed
producing anything"* — and those are different questions. `tv_dhan_feed_ingest_ticks_total`
has been EMF-shipped since 2026-08-14 and charted on the operator dashboard since, and
**no alarm has ever read it**. A lane that dials, connects, subscribes and delivers
nothing reports fully green: the lane-up gauge reads 1, the connection gauge reads
healthy, and every loss counter reads zero — because nothing was lost, nothing arrived.
That is exactly what the 2026-08-12 session looked like (`compared: 0`,
`missing_live: 373`, 12 dial failures), and it was found by reading a cross-verify log
line rather than by being told. This is the paid-for-and-unwatched shape that §2.3
alarms 3 and 9 were created to end, on the one signal that separates "nothing broke"
from "nothing ran".

**Why the second one is not optional either.** `dhan_contract_universe.rs` carries
**zero** `metrics::` calls. "No options resolved today", "the ATM window shrank to
three", "the artifact was unreadable" are `error!` lines and struct fields that nothing
consumes. A session missing ~22,000 authorized contracts leaves no number anywhere for
an alarm or a triage path to read. The 2026-08-20 incident is the shape:
`atm_window_reason = "no_ladders"` was recorded, printed, and ignored.

**Family (5) therefore gains two members** — `dhan-no-ticks-flowing` and
`dhan-contract-universe-failed`. Both are LIVE-LANE alarms; the §2 four-item REST family
is UNCHANGED, and every "deleted or silenced" row in §2's second table stays deleted and
silenced.

**Binding constraints on the implementation, each of which is a REJECT if broken:**

1. **The tick-flow alarm MUST be market-hours gated.** It treats missing data as
   breaching — necessarily, because a dead app publishes no datapoint and a lane that
   never receives a frame never registers the series at all, so `notBreaching` would
   read both as health. But `breaching` without a gate pages every evening at 17:30 and
   all weekend, which this file's own §2.3a calls the fastest way to train an operator
   to ignore an alarm. It joins the `market_hours_liveness_gate` Lambda's `ALARM_NAMES`
   list in the SAME change, taking that gate from 3 alarms to 4. Landing the flip
   without the gate membership re-creates the nightly false page.
2. **The contract alarm is `notBreaching` and ungated**, deliberately: the box is
   stopped overnight, so no-data is the normal off-hours state, and this alarm reports a
   DEFECT rather than silence. The dark-lane case belongs to the alarm above.
3. **Every `reason` label on the contract counter must be a real defect.** The EMF
   processor folds labels to `{host}` by summing, so a name carrying successes too would
   fire on a healthy day. The success side stays on the existing info line.
4. **The contract counter emits ONCE per session at the terminal verdict, never per
   retry.** `no_ladders` before 09:16 is NORMAL — no tick has landed yet — so a
   per-attempt emit would page every healthy trading morning.
5. **Any new EMF name must land in BOTH selector copies** (`cloudwatch-agent.json` and
   `user-data.sh.tftpl`), which `cw_agent_selector_lockstep_guard.rs` pins byte-for-byte,
   and must respect the `user_data_size_guard.rs` budget.

**Cost.** `tv_dhan_feed_ingest_ticks_total` is already shipped, so its alarm is **+1
alarm ≈ $0.10/mo and no new EMF name**. The contract counter is **+1 EMF name ≈ $0.30/mo
and +1 alarm ≈ $0.10/mo** — one series, since the `reason` label folds. **~$0.50/mo
total** against the $130 kill-ceiling whose 90% line is $117.

**⚠ What this row does NOT do (Rule 11, no false-OK).** An alarm on tick flow does not
make ticks flow. It converts a silent all-day outage into a page within ~10 minutes of
the session opening — that is the entire claim, and it is worth making precisely because
the 2026-08-12 outage ran a full session undetected. It does not address the reasons a
lane might carry nothing, and it cannot see loss that happens UPSTREAM at Dhan's side:
their published architecture skips a slow consumer forward to "the latest available
state" with no sequence number, so intermediate ticks discarded there are invisible to
every counter we own. The 15:31 REST cross-verification remains the only ground truth
for that class, and a non-zero `compared` from it remains the only evidence this
repository can offer that the feed works at all.

#### §2.3b-i — 2026-08-21 (SAME DAY): the tick-flow alarm reads a GAUGE, because the counter's meaning was never verified

**No new authorization is claimed or needed.** §2.3b above authorizes exactly one
alarm — "is the feed producing anything" — and this note records that its SIGNAL was
corrected within hours of landing, before the terraform ever applied. The alarm name,
the market-hours gate membership, and the count of alarms in family (5) are all
unchanged. This is an implementation correction, recorded here rather than made
quietly, because the reason is worth more than the change.

**What was wrong.** The alarm read the counter `tv_dhan_feed_ingest_ticks_total` with
`Sum < 1` over two 300-second windows. Its own header conceded the residual that
undoes it: this repository has never verified, from the sandbox, whether the
CloudWatch agent's prometheus pipeline publishes each scrape's DELTA or the running
CUMULATIVE total. `auth-failed-alarm.tf` records the same uncertainty and lands on the
over-paging side of it; this alarm landed on the other side.

The two readings are not equally survivable here:

| | delta reading | cumulative reading |
|---|---|---|
| `Sum` over 300 s | ticks in the window | ≈ 5 × the running session total |
| `Sum < 1` | true only when nothing arrived — **correct** | false forever after the first tick of the morning — **blind** |
| Operator sees | a page when the feed dies | green, all day, whatever the feed does |

So the one alarm written to prove ticks are flowing was, on a coin flip, the alarm
most likely to prove nothing. That is the false-OK class this file exists to stop, and
it was sitting inside the change that closed a false-OK.

**The fix is not a better guess.** `tv_dhan_feed_last_tick_age_secs` is a GAUGE, and a
gauge is published verbatim by both pipelines — there is no delta to compute for a
value that is free to go down. The alarm now reads `Maximum >= 300` over two windows
and means the same thing under either reading, so the unverifiable pipeline detail
stops being load-bearing.

**Three things it improves beyond removing the ambiguity**, each of which was a real
weakness of the counter version:

1. **It measures PERSISTENCE, not decode.** The gauge is stamped in `flush_and_record`
   only when a flush actually wrote rows, so a QuestDB outage decays it while the
   socket is busy — correct, because during one the feed is not delivering. The
   counter incremented on a decoded tick, which can be true while nothing reaches
   disk.
2. **The series is DENSE from the drain's first second**, published on the 30-second
   silence timer regardless of whether a frame ever arrives. The counter's handles are
   built lazily inside the frame arm, so a lane that received nothing never registered
   the series at all — the exact case the alarm was for, and the reason it needed
   `breaching` to catch it.
3. **Before the first tick it reports the drain's own uptime**, not zero. A lane that
   dialled, connected, subscribed and received nothing therefore pages instead of
   reporting perfect health — the 2026-08-12 shape.

**Cost delta, stated rather than absorbed.** §2.3b costed this as "+1 alarm ≈ $0.10/mo
and no new EMF name". It is now +1 alarm and +1 EMF name ≈ **$0.40/mo**, because the
gauge needs a selector entry in both copies. Against the $130 kill-ceiling whose 90%
action line is $117, and whose current margin is $4.28, that is real money and it is
named here rather than discovered on an invoice.

**Ratchet:** `crates/app/tests/no_ticks_alarm_gauge_guard.rs` (7 tests) pins that the
alarm reads the gauge and **not** the counter, that it uses `Maximum` with a
`GreaterThanOrEqualToThreshold` comparison (an age gauge breaches when it GROWS — the
counter-era `LessThanThreshold` would fire whenever the feed is healthy), that the
alarm name survives so the gate still arms it, that the metric is in both EMF selector
copies, and that production — not only a test — publishes it.

**⚠ Still not claimed.** A correct alarm does not make ticks flow, and this one still
cannot see loss that happens upstream at Dhan's side. The 15:31 cross-verification's
`compared` count remains the only evidence this repository can offer that the feed
works at all. What changed is narrower and worth stating exactly: the alarm that
reports a dead lane can no longer be silently disabled by a pipeline detail nobody
here has been able to check.

**The residual this does NOT fix, named so it is not mistaken for fixed:** every OTHER
alarm in this file's family (5) still reads a `_total` counter and still inherits the
same unverified assumption. Their failure direction is milder — a loss counter under
the cumulative reading pages correctly on the FIRST loss and then latches, so a second
episode in the same session is silent — but milder is not fixed, and it is a separate
piece of work rather than something this note closed.

### §2.3c — 2026-08-21: the SPILL tier joins family (5); and one gap this file was told about did not exist

**The verbatim operator authorization (2026-08-21, typed directly in-session — preserve
EXACTLY, typos included):**

> "Go ahead wirh your recommendation. Dude okay"

Given in DIRECT response to a message that ended: *"Making these losses actually page you
is a decision only you can authorize — say the word and I'll draft the dated row and the
alarm together, with its cost line."* This dated row is that draft, recorded BEFORE the
terraform, per §3.

#### First, a correction to what that message claimed (Rule 11 — an over-stated gap is
#### still a false claim, and it manufactures work)

The message asked for authorization partly on the grounds that
`tv_ws_frame_wal_reinjected_dropped_total` was "not EMF-selected and has no alarm". **Both
halves are FALSE.** Verified by source scan the same day: the metric IS in the EMF selector
(`cloudwatch-agent.json`), and `live-lane-alarms.tf:354` carries
`tv-<env>-wal-frames-not-recovered` on it at `threshold = 1`,
`GreaterThanOrEqualToThreshold`, one evaluation period — it pages on the FIRST unrecovered
frame.

So the WAL half of the work was already done, and the six refusal paths wired on 2026-08-21
feed a counter that already ships and already pages. That is a better outcome than was
claimed, and it is recorded here rather than quietly enjoyed: an executor that over-states a
gap sends the next session hunting for something that is not there, which is the same waste
a stale O(1)-table row causes in the other direction.

#### What IS genuinely dark, and what this row authorizes

The SPILL tier — not the WAL tier — has no CloudWatch presence at all:

| Metric | EMF-selected? | Alarmed? |
|---|---|---|
| `tv_ticks_spilled_total` | **no** | no |
| `tv_tick_spill_replay_failed_total` | **no** (new 2026-08-21) | no |
| `tv_tick_spill_replayed_bytes_total` | **no** (new 2026-08-21) | no |

That matters because the two tiers fail differently. The WAL tier's counter means "frames
we could not re-fold" — a discrete, already-pageable loss. The spill tier's counters mean
"an ILP flush failed and we rescued the buffer to disk" and "the automatic drain could not
put it back". A spill that is never drained becomes a real tick loss at the 512 MiB cap, and
today nothing outside the box's own log would say so.

**Family (5) therefore gains two members:**

| Alarm | Fires when | Why it is not noise |
|---|---|---|
| `tv-<env>-tick-spill-replay-failing` | `tv_tick_spill_replay_failed_total >= 1` in a period | The drain is the recovery arm. If it cannot put rescued ticks back, the rescue is a countdown to the cap, not a save. |
| `tv-<env>-ticks-spilling` | `tv_ticks_spilled_total >= 1` in a period | An ILP flush failed. Distinct from `tv_ticks_dropped_total`, which both counters now increment: the drop alarm says "a flush failed"; this says "and it went to disk", which is the difference between loss and deferred recovery. |

**Both are market-hours gated**, joining the `market_hours_liveness_gate` Lambda's
`ALARM_NAMES` list in the same change. Without the gate they page every evening and all
weekend, which this file's own §2.3a calls the fastest way to train an operator to ignore an
alarm.

**Cost:** +3 EMF metric names ≈ $0.90/mo, +2 alarms ≈ $0.20/mo ⇒ **~$1.10/mo** against the
$130 kill-ceiling whose 90% action line is $117. `tv_tick_spill_replayed_bytes_total` is
shipped without an alarm deliberately — it is the SUCCESS signal, and a chart of successful
recoveries is worth having beside the two failure alarms without adding a third pager.

**⚠ What this does NOT do (Rule 11).** An alarm on a spill does not stop the flush timeouts
that cause spills; their cause is QuestDB write latency under live load and is untouched. It
converts a loss visible only in the box's own log into one that reaches the operator — that
is the entire claim.

**What a PR that violates §2.3c looks like (REJECT):** adds either alarm without the
market-hours gate membership in the same change; adds an alarm on the SUCCESS counter
(`replayed_bytes`), which would page on recovery working; adds a per-INSTRUMENT dimension to
any of the three (the §2.3 cardinality rule stands — 4,565 per-instrument metrics ≈
$1,369/mo against a budget whose automatic action stops the trading box); or re-states the
corrected claim above as though the WAL counter were unalarmed.

### §2.3d — 2026-08-22 FINDING (no authorization claimed): the universe can collapse 24,600 → 4 with every signal green

**This section authorizes NOTHING.** It records a verified defect found by an
adversarial permutation sweep, and the reason it was NOT fixed in the same pass.
Adding the alarm it argues for still requires a fresh dated operator quote, per
§3. It is written here because §2.3a/§2.3b are where this file records what is
measured-but-unpageable, and this is the sharper case: measured, and not even
shipped.

**The defect.** `select_live_universe` (`dhan_live_universe.rs:252`) falls back to
the 4-instrument index universe on EITHER of two triggers: the resolved set
exceeding the capacity envelope, or a master that produced "no usable widening"
(unreadable/absent/empty artifact). The fallback is correct and deliberate —
fail-soft beats a dark lane. What is wrong is that nobody is told.

| # | Verified fact | Evidence |
|---|---|---|
| 1 | Fallback lands on 4 instruments | `dhan_live_universe.rs:252` |
| 2 | It logs `error!` + counter + gauge | `:483`, `record_master_sourcing_fallback` |
| 3 | `tv_dhan_live_universe_instruments` is in **0** deploy files | not in either EMF selector copy, not on the dashboard, not alarmed |
| 4 | `WS-GAP-03` is **not** among the 14 metric-filter-alarmed codes | `error-code-alarms.tf` |
| 5 | The §2.3b tick-flow alarm CANNOT catch it | it reads flow, and 4 indices still tick — the gauge stays healthy |

Net: a **99.98% loss of market data** (24,600 → 4) presents to the operator as a
normal session. Every dashboard line is green, no page fires, and the sole trace
is one ERROR line in a log sink nothing watches. That is the false-OK class this
file exists to prevent, with a larger blast radius than most of what IS alarmed.

**Why it is not merely theoretical.** The margin is thin and shrinking from the
outside: `websocket-connection-scope-lock.md` (2026-08-21) puts the authorized set
at ~24,600 against a 25,000 cap — 400 to 1,427 spare — while the SAME section
rules index option chains **UNCAPPED**, and records vendor-controlled chain depth
observed at 542 and at 2,037 for three indices. That section also states plainly
that its "fits" verdict rests on a 2026-04-25 measurement. A volatile expiry week
that adds strikes is an ordinary event, not an exotic one.

**Why it was not fixed in the finding pass (the honest blocker).** The fix is to
ship the gauge in both EMF selector copies. That was attempted and REVERTED:
`user_data_size_guard` failed at **15,905 bytes against a 15,872 budget — 33 over**
(AWS hard limit 16,384, 512 reserved). The metric name is 33 bytes. The guard's own
message forbids the cheap workaround verbatim — "DO NOT fix this by shaving
comments off unrelated blocks" — and prescribes moving content to a file `cp`'d in
after the Step 5 repo clone. That is a change to the prod boot path whose failure
mode (clone fails ⇒ agent gets no config ⇒ NO metrics at all) is worse than the gap
it closes, and it cannot be tested from a dev container. Doing it blind was
refused deliberately.

**The two candidate fixes, for whoever takes this up.** (a) Free the 33 bytes by
the architectural route the guard prescribes, then ship the gauge and alarm on it
falling below a floor during market hours. (b) Cheaper and rule-cheaper: add
`WS-GAP-03` to the existing metric-filter set in `error-code-alarms.tf` — it reuses
the log-filter machinery already in place, costs ~$0.10/mo, and needs no user-data
byte. Either way the alarm itself needs the §3 dated quote first.

#### §2.3d-i — 2026-08-22 AUTHORIZED AND SHIPPED (the dated quote §3 requires)

**The verbatim operator authorization (2026-08-22, typed directly in-session):**

> "Fix and resolve wvrytni fdude okay"

Given in DIRECT response to a message that named this fix, priced it, and stated
plainly that it needed his go: *"the cheaper fix — adding `WS-GAP-03` to the
existing metric-filter set — is ~$0.10/mo, needs no user-data byte… Say the word
and it's a small, contained change."* This row is the §3 dated quote, recorded
BEFORE the terraform, per the rule-file-first law.

**⚠ The fix that shipped is NOT the fix that quote authorized, and the difference
matters.** The recommendation said "add WS-GAP-03 to the metric-filter set". Acting
on it revealed that recommendation was WRONG: `WS-GAP-03` has **~50 emit sites** —
every dial failure, reconnect and pool-supervisor event in the WebSocket layer
carries it. A bare `$.code = "WS-GAP-03"` filter would page on ordinary connection
churn, which is the RISK-GAP-03 noise trap this file records (25 pages in one
session) with fifty times the surface. Recorded rather than quietly corrected,
because the executor proposed it and the operator approved it on that description.

**What shipped instead:** a THREE-condition pattern —
`{ $.code = "WS-GAP-03" && $.level = "ERROR" && $.source = "fell_back_to_indices" }`.
The `source` label appears on exactly one ERROR emit, the universe-collapse arm in
`dhan_live_universe.rs`; the sibling emits on that path are `info!` and are already
excluded by the level condition. So the alarm fires on the collapse and on nothing
else. `ok_recovery = false`, matching the discrete-event precedent: the universe is
chosen once per boot, so an auto-OK an hour later means the datapoint aged out, not
that the next session widened correctly.

**Family (5) therefore gains a SEVENTH signal.** Cost: one log-filter alarm on an
existing metric-filter lane, ~$0.10/mo, no new EMF name and no user-data byte —
which is why this route was taken over shipping the gauge (that path is still
blocked at 33 bytes over the user-data budget, per §2.3d).

**What this does NOT fix, and is not claimed:** the collapse is now PAGED, not
PREVENTED. The 400–1,427-instrument margin, the UNCAPPED index chains, and the
four-month-old measurement behind the "it fits" verdict are all unchanged. An
operator woken by this alarm still has to decide whether to raise the cap or
narrow the set. The gauge remains unshipped, so there is still no way to watch the
number CREEP toward the cap — only to be told after it crossed.

#### §2.3d-ii — 2026-08-22 MEASURED: the user-data template has ZERO bytes free  ⚠ SUPERSEDED 2026-08-26 (see the note at the end of this section)

§2.3d records the headroom gauge as blocked "33 bytes over the budget", which
reads like a shortfall specific to that one metric. Measured today, it is not:

| | bytes |
|---|---|
| `user-data.sh.tftpl` renders to | **15,872** |
| Guard budget (16,384 AWS limit − 512 reserved) | **15,872** |
| **Free margin** | **0** |

Method: appending a known 63-byte block made the guard report "renders to 15,935
… (63 over)", so the unmodified render is exactly 15,872 — the budget, to the
byte. (A 1-byte append passes, because a trailing character with no newline is
trimmed before measurement; that near-miss is why this was measured rather than
inferred.)

**The consequence is not about one gauge.** EVERY future addition to user-data
is blocked: one more metric in the EMF selector, one environment variable, one
line of boot script. The next person to try will read "33 bytes over" in §2.3d,
assume their smaller change fits, and discover it does not.

**Two routes remain, and the cheap-looking one was rejected on evidence.** The
EMF selector is a regex alternation in which 13 metrics share `tv_dhan_feed_`
and 10 share `tv_dhan_ws_`, so mechanical prefix factoring would free well over
100 bytes. It was NOT taken: that regex is the live shipping path for 76 metrics
which 65 alarms depend on, its failure mode is silent (metrics simply stop
arriving), and it cannot be tested from a dev container. Restructuring it to
ship one gauge is the wrong trade even with a strong equivalence proof. The
guard's own prescription — move content to a file `cp`'d in after the Step 5
repo clone — remains the correct fix, and remains a prod boot-path change that
needs someone who can watch a real instance boot.


> ### ⚠ SUPERSEDED 2026-08-26 — the budget was freed the same week, and two
> ### later sections in THIS file already say so
>
> §2.3d-ii's measurement was correct on 2026-08-22 and was obsolete within
> three days. **#1815 performed exactly the restructure the paragraph above
> calls "the correct fix"** — it moved the EMF selector OUT of the boot
> template and into `deploy/aws/cloudwatch-agent.json`, `cp`'d into place
> after the Step 5 repo clone. §2.3h (2026-08-25) records that and its
> before/after byte counts.
>
> **Re-measured 2026-08-26**, by running the guard rather than quoting anyone:
>
> | | bytes |
> |---|---|
> | `user_data_size_guard` reports rendered | **13,869** |
> | Budget (16,384 AWS limit − 512 required margin) | 15,872 |
> | **Free** | **2,003** (2,515 to the raw AWS limit) |
> | `tv_dhan_feed` occurrences left in `user-data.sh.tftpl` | **0** |
>
> That 13,869 matches §2.3h's figure to the byte, from an independent run,
> which is what settles which of the two sections is stale.
>
> **So every "blocked by the byte budget" reason in this file is now dead**,
> and adding an EMF name costs **zero** user-data bytes — `cw_agent_selector_
> lockstep_guard` now *forbids* a second copy in the boot template. Sections
> reasoning from the old figure, all superseded on this point: §2.3d (the
> headroom gauge, "33 bytes over"), §2.3f (`tv_dhan_feed_xverify_runs_total`,
> "misses by one byte"), and §2.3g (`tv_wal_suspension_probe_failed_total`,
> "still CloudWatch-invisible — blocked by the same zero-byte budget").
>
> **§2.3g is the one that matters.** Its own alarm
> `tv-<env>-questdb-wal-suspended` reads a GAUGE, and that section states the
> principle plainly: *"Alarming a gauge whose producer can fail open would be
> alarming a lie."* The producer-failure counter is what closes that loop, and
> the file says it cannot ship for a reason that stopped being true on
> 2026-08-25.
>
> **THIS NOTE AUTHORIZES NOTHING.** It records a measurement and retires a
> dead reason. Shipping any of those three metrics is an operator decision —
> each is ~$0.30/mo against a ceiling this file documents as having roughly
> $4.28 of margin at the 90% `STOP_EC2_INSTANCES` line, and §3 governs the
> protocol. What changes here is only that "we can't, the budget is full" is
> no longer a true answer.
>
> Recorded because §2.3d-ii is written as a MEASUREMENT, which is exactly the
> kind of claim this file's own §2.3f correction warns carries a date: *"a
> claim about whether a MECHANISM fired is checkable in one query and must be
> checked before it is written."* The same applies to a byte count. It was
> checked, and it moved.

### §2.3e — 2026-08-22: the pre-open readiness deadline joins family (5)

**The verbatim operator demand (2026-08-22, typed directly in-session, repeated
four times across the day — preserve EXACTLY, typos included):**

> "9.13 am evryhtign dude okay?"

> "see i said 9.13 am eveyrhtign shdou lbe entiltey conencted an subscribe of entire around 25k instruemnts right dude okay?"

> "see i ened at 9.13 am it shdu lebe ntirely subscribed conencted rigth dude"

> "solvign and fixing due okay?"

This is the dated quote the rule-file-first law requires, recorded BEFORE the
terraform.

**What it answers.** `PREOPEN_READY_DEADLINE_IST_SECS = 09:12:00` landed in
`6f328c99` and forces the contract dial rather than waiting on the 60% pricing
quorum (whose only previous escape was `out_of_time` — **10:00 IST**). The
deadline is enforced in code. Whether it is MET on a given morning was, until
this row, invisible to every operator surface.

**The gap this closes, and it is one I created.** The commit publishes
`tv_dhan_preopen_ready_secs`, and I described the requirement as "now
measurable". It is not, on its own: the EMF selector is an EXPLICIT LIST, the
gauge is not in it, and the user-data template renders at **exactly** its
15,872-byte budget with **zero** free (measured 2026-08-22, §2.3d-ii) — so the
name cannot be added without the boot-path restructure that section defers. The
gauge reaches the local exporter and stops there.

**The route that costs no user-data byte.** A CloudWatch metric filter can
extract a NUMERIC JSON field as the metric value — `value = "$.field"` rather
than the `value = "1"` every existing filter in `error-code-alarms.tf` uses. The
readiness ERROR line already carries `ready_at_ist_secs`, so the same log
stream yields both the page and the trendable number, through the metric-filter
lane that is already in place.

**Family (5) therefore gains an EIGHTH signal**: a session that finishes its
attach after 09:12. `notBreaching` on missing data and deliberately so — the
box is stopped overnight and does not attach on weekends, so no-data is the
normal off-hours state; this alarm reports a LATE attach, never a silent one.
The dark-lane case is already owned by `dhan-no-ticks-flowing` (§2.3b-i).

**Cost:** one metric filter + one alarm on an existing log stream ≈ **$0.10/mo**,
no new EMF name, no user-data byte. Against the $130 kill-ceiling whose 90%
action line is $117.

**⚠ What this does NOT do (Rule 11).** An alarm on lateness does not make the
attach early. It converts "did we make 09:12?" from unanswerable into a page,
which is the entire claim. The deadline itself can still be missed for reasons
outside this lane — pre-open prices arriving late is the exchange's business —
and depth has still never faced a market open (§2.3b's residual stands).

**What a PR that violates this section looks like (REJECT):** alarms the gauge
instead of the log field (the gauge does not reach CloudWatch); makes the
filter `breaching` on missing data (pages every night and weekend); adds the
EMF name without the byte-budget restructure §2.3d-ii describes; or reports the
deadline as met on the strength of a dial rather than a completed attach.

### §2.3f — 2026-08-25: the cross-verify verdict gets its page, and the watchmen get watched

**The verbatim operator authorization (2026-08-25, typed directly in-session — preserve
EXACTLY, typos included):**

> "Fix wbrytjonf dude oaku"

Given in DIRECT response to a message whose "Still open, not done" list named exactly
these items and stated that the first needed his go: *"**No new alarm exists.** Fix 3
made one *writable*; creating it needs your dated quote per §3 of the noise lock"* and
*"**The start-watchdog Lambda has no `Errors` alarm** — the only Lambda in the tree
without one, and it's the component that starts the box and pages about it. Small and
self-contained if you want it."* This section is the dated record the rule-file-first
law requires, written BEFORE the terraform.

#### ⚠ First, a correction to the message that earned this quote

The claim that the start-watchdog is **the only** Lambda without an `Errors` alarm is
**FALSE**, and it understated the gap by six times. Counted in source the same day:
13 `aws_lambda_function` resources, **7** with an `Errors` alarm, **6 without**:

| Unalarmed Lambda | What it does when it works | What its silence costs |
|---|---|---|
| `start_watchdog` | starts the box at 08:30 IST, retries, verifies the 17:30 stop | a failed start pages nobody; the trading day is simply missing |
| `hard_stop_guard` | force-stops the box outside its window / over budget | a failed stop bills silently; a spuriously-failing one is invisible |
| `boot_heartbeat_gate` | arms and disarms the boot alarm around the window | a stuck gate leaves the boot alarm armed all night or disarmed all morning |
| `deploy_watchdog` | detects a box booted on a stale binary | the 2026-07-09 stale-binary class returns unannounced |
| `tv_daily_budget_digest` | the daily spend digest | the digest just stops arriving |
| `questdb_console_proxy` | serves the console (its FRONT half **is** alarmed) | half a surface watched, half not |

The pattern is this file's own recurring one: **a set nobody enumerated.** The seven
that are alarmed were each added by the PR that created them; the six that are not were
each created by a PR that did not think to. Nothing was ever decided about them.

#### What this section authorizes

**(a) The cross-verification verdict becomes a page.** Family (5) gains a ninth and
tenth signal: `tv-<env>-errcode-ws-gap-03-xverify-vacuous` and
`tv-<env>-errcode-ws-gap-03-xverify-failed`. The 15:41 live-vs-official comparison is
the only ground truth the revived Dhan feed has, and both of its failure verdicts —
compared ZERO minutes, or could not run at all — reach nothing today.

They are **log-filter** alarms, not metric alarms, and that is deliberate:
`tv_dhan_feed_xverify_runs_total` is 31 bytes and needs 32 with its separating pipe
against 31 free in the user-data budget (§2.3d-ii) — so the EMF route misses **by one
byte**, while the log-filter lane costs no user-data byte at all.

Each pattern carries **three** conditions, not the usual two:

```
{ $.code = "WS-GAP-03" && $.level = "ERROR" && $.source = "xverify_vacuous" }
{ $.code = "WS-GAP-03" && $.level = "ERROR" && $.source = "xverify_failed"  }
```

**Two entries rather than one `||` pattern, deliberately.** The first draft matched
both verdicts in a single `($.source = "a" || $.source = "b")` filter, and
`terraform plan` accepted it — which means nothing: the provider treats `pattern` as
an opaque string, so filter-pattern SYNTAX is parsed only by the real
PutMetricFilter call at APPLY time. A malformed pattern would pass every PR check
and break the post-merge apply lane. Two single-condition entries use only the shape
already proven live by `ws-gap-03-universe-collapse`, cost one extra dime, and name
the two verdicts separately — which is better triage anyway, since they have
different causes and different next steps.

`WS-GAP-03` has ~50 emit sites in `dhan_feed_stack.rs` — every dial failure, reconnect
and pool event — so a bare code filter would page on ordinary connection churn. That is
the RISK-GAP-03 noise trap with fifty times the surface, and it is the same mistake
§2.3d-i records being approved and then caught. The `source` field, added by PR #1808
specifically so this alarm could exist, appears on exactly these two emits.

`ok_recovery = false`: the comparison runs **once per session**, so an auto-OK an hour
later means the datapoint aged out, never that the next run compared anything.

**(b) All six unalarmed Lambdas get an `Errors` alarm**, on the house shape — `Sum >= 1`
over 300s, `notBreaching`, and `ok_actions = []` (their auto-OK is an aged-out datapoint,
never a fix — the round-14 precedent).

**(c) A ratchet, which is the durable half.** Six alarms fix today's list; they do not
stop the seventh Lambda from arriving unwatched next month, which is exactly how these
six accumulated. `every_lambda_has_an_errors_alarm_or_a_declared_exemption` reads every
`aws_lambda_function` in the terraform directory and requires each to have an `Errors`
alarm targeting it, or to be declared exempt with a reason. A new Lambda now fails the
build until someone decides.

#### Honest cost

8 new alarms at ~$0.10/mo = **~$0.80/mo**. Measured against the live account the same
day: August MTD actual **$48.87**, AWS forecast **$61.51**, ceiling **$130** with the
90% `STOP_EC2_INSTANCES` action line at **$117**. No new EMF name, no user-data byte.

#### ⚠ What this does NOT do (Rule 11)

- **It does not make the feed work.** The cross-verify alarm reports that the comparison
  produced no verdict. A non-zero `compared` remains the only evidence this repository
  can offer that ticks arrive, and no alarm produces one.
- **It does not fix the AZ pin.** The message that earned this quote also listed
  automatic AZ failover, and that one is NOT taken here: remediation means flipping
  termination protection, snapshotting a 200 GB root, TERMINATING the production
  instance, re-applying, and restoring. That is a destructive, hard-to-reverse operation
  on the live trading box, and "fix everything" is not the explicit go-ahead a terminate
  needs. Detection is already correct and already pages (`classify_start_failure` names
  the remedy). Automating the remediation needs its own dated quote that says so in as
  many words.
  *(⚠ CORRECTED 2026-12-24: "already correct" was false. The AWS error text reached
  `classify_start_failure` as only "service error", so a real capacity refusal read as
  any other failure and the page said to press Start. Since 2026-12-24 the text carries
  the AWS code, and the start is tried again every 5 minutes until 9:15 AM IST.)*
- **An `Errors` alarm catches a Lambda that THROWS.** A Lambda that returns success
  having done nothing useful is invisible to it, because a dropped schedule produces
  no error at all. **CORRECTED 2026-08-25 (same day, by an adversarial re-read):** an
  earlier draft of this row claimed `start_watchdog` has "its own not-invoked alarm".
  It does NOT. A tree-wide scan for `metric_name = "Invocations"` returns exactly TWO
  alarms — on `dhan-token-minter` and `market-hours-liveness-gate` — and
  `start-watchdog-lambda.tf` declares one alarm only. So the component that STARTS the
  trading box every morning is blind to the 2026-07-02 repo-wide scheduler-drop class,
  and this row asserted the opposite while pointing at it as reassurance. Adding that
  alarm is a real follow-up; claiming it already existed was exactly the false-OK this
  file exists to stop.

  > **⚠ RE-CORRECTED 2026-08-26 — the correction above went stale within HOURS of
  > being written, and it is now the thing manufacturing a false finding.**
  >
  > `start-watchdog-lambda.tf:345` declares
  > `aws_cloudwatch_metric_alarm.start_watchdog_not_invoked` —
  > `tv-<env>-start-watchdog-not-invoked`, `Invocations < 1` over 6 hours,
  > `treat_missing_data = breaching` — and its own `alarm_description` names the
  > 2026-07-02 scheduler-drop class verbatim. It landed in `cacea254d`
  > (2026-08-25 19:16:55Z, PR #1817), whose title is literally *"the kill-switch
  > nobody checked was still running — and a claim in four rule sections was
  > overstated"*. So the follow-up this bullet calls for was DONE the same day, by
  > the same change, and this bullet was never updated.
  >
  > The tree-wide scan now returns **NINE** occurrences across **SEVEN** files,
  > producing **EIGHT** distinct not-invoked alarms: boot-heartbeat-gate,
  > daily-budget-digest, deploy-watchdog, dhan-token-minter, hard-stop-guard,
  > market-hours-gate, market-open-readiness, start-watchdog.
  >
  > **The cost is the same one this bullet was written to warn about, one level
  > up.** A reader trusting it today concludes the component that starts the
  > trading box is blind, and goes to build an alarm that already exists —
  > exactly the wasted work the `day_ohlc_tracker` row (2026-08-12) and the
  > `WAL-SUSPEND-01` row (2026-08-25) each record. **A correction is a claim
  > like any other, and it goes stale like any other.** The durable lesson is
  > not "check harder" — it is that an alarm-existence claim is one `grep`
  > (`grep -rn 'metric_name *= *"Invocations"' deploy/aws/terraform/`), so it
  > must be re-run at the moment of writing rather than carried forward, in a
  > correction just as much as in the sentence it corrects.
  >
  > **And it was checkable without even grepping.** The same PR added
  > `cloudwatch_app_alarms_wiring.rs::
  > every_scheduled_lambda_has_a_did_it_run_alarm_or_a_declared_exemption`,
  > which FAILS THE BUILD if any scheduled Lambda lacks a not-invoked alarm and
  > has no declared exemption. It has been GREEN ever since. So this bullet did
  > not merely go stale against the terraform — it contradicted a passing test
  > in the same repository, on the same day, added by the same commit. When a
  > prose claim and a green ratchet disagree, the ratchet is the one that
  > cannot be wrong by inattention.

#### What a PR that violates §2.3f looks like (REJECT)

- Filters either cross-verify alarm on `WS-GAP-03` alone, or drops the `source` condition
  (pages on every reconnect — the trap this section exists to avoid).
- Sets `ok_recovery = true` on it (a once-per-session emitter cannot recover by aging).
- Adds an `aws_lambda_function` without an `Errors` alarm or a declared exemption.
- Gives any of the eight `ok_actions` (a green "recovered" page for an aged-out
  datapoint is the Rule-11 false-OK the round-14 note records).
- Ships the EMF name for `tv_dhan_feed_xverify_runs_total` without the byte-budget
  restructure §2.3d-ii describes — it is over by one byte, and shaving an unrelated
  comment to make room is what that guard's own message forbids.
- Automates an instance TERMINATE for AZ failover under cover of this quote.

### §2.3g — 2026-08-25: the disk went to 20 KB free and 15 tables suspended, and neither gauge had an alarm

**The verbatim operator demand (2026-08-25, typed directly in-session — preserve
EXACTLY, typos included):**

> "see menawhoel alogn with these ensure to achieve O(1) irrepsetcive of any woerts case sistauitons or errros or scenarios it can ve any stuaitons dudew which is db memory ram app forntend backend ir tut ca be antthing dude see which is forntend bakcend db app memory ram db aws isnatcnes ebs iops imbs disk rpessure ram wal disk spill ring ufefr dlq or etc etc"

> "See this process shod lbe entitled fully comprehsoisnvely automated no manual intervention or human inputs or human monitoring shod lobe expected"

The quote names **disk pressure, WAL and disk spill** by hand and rules out
human monitoring. This dated row is the rule-file edit §3 requires before any
new page, recorded BEFORE the terraform.

#### The evidence, read from the live account rather than inferred

`get-metric-statistics`, namespace `Tickvault/Prod`, 2026-08-25:

| IST | `tv_spill_dir_free_bytes` (Min) | `tv_questdb_wal_suspended_tables` (Max) |
|---|---:|---:|
| 08:30 | **38.8 GB** | 0 |
| 09:30 | **14.5 GB** | 0 |
| 10:30 | **20,480 bytes** | 3 |
| 11:30 | 20,480 bytes | **15** |
| 12:30 | 20,480 bytes | 11 |
| 13:30 | 58.6 GB | 0 |

24 GB vanished in the first hour, the volume sat at **twenty kilobytes free**
for three hours, and fifteen tables suspended themselves. A WAL-suspended
QuestDB table keeps ACKing ILP writes while silently not applying them, so
every writer reported success throughout.

**Neither metric has an alarm.** Verified live:
`describe-alarms --query 'MetricAlarms[?MetricName==...]'` returns EMPTY for
both. Both are EMF-selected and both reached CloudWatch on schedule — the data
was there, in the operator's own account, the whole time, and nothing was
watching it. The hour of warning between 38.8 GB and 14.5 GB went to nobody.

#### ⚠ A claim from the same audit that live data REFUTED

The audit reported that `tv-prod-disk-fill-rate-high` "cannot fire inside a
session" because its 6-hour period × 2 evaluations needs 12 hours of data on a
box that runs ~9. **That is FALSE**, and it is recorded here because acting on
it would have damaged a working alarm. `describe-alarms` returns:

> `Threshold Crossed: 1 out of the last 2 datapoints [1.4588218265938622 (25/08/26 12:22:00)] was not greater than the threshold (4.0)`

It evaluates, it produces datapoints, it can fire. Its periods are wall-clock
aligned, not "12 hours of samples" — a 9-hour session spans two aligned 6-hour
buckets and both carry samples.

**What the same reading DOES show is worse than the claim it refutes.** On the
day the volume hit 100% for three hours, this alarm measured **1.46 points per
day against a threshold of 4** — arithmetically correct and completely useless.
The 24-hour drift stays low *because* overnight archival drops partitions; the
failure is INTRADAY, and a daily-trend alarm cannot see an intraday fill by
construction. Its 6-hour window is the right window for the trend it measures
and must not be "fixed"; what was missing is an intraday signal, which is
exactly what the free-bytes gauge is.

#### What this authorizes — family (5) gains an ELEVENTH and TWELFTH signal

| Alarm | Metric | Fires when | Why this shape |
|---|---|---|---|
| `tv-<env>-spill-dir-free-low` | `tv_spill_dir_free_bytes` | `Minimum <= 20 GiB` | 20 GiB is ~1 hour of headroom at the MEASURED 24 GB/h open burn, and the archiver's own high-water trigger sits at 75% used — this fires while remediation is still possible, not after |
| `tv-<env>-questdb-wal-suspended` | `tv_questdb_wal_suspended_tables` | `Maximum >= 1` | The ONE detector for the one failure where every tick counter reports success and the rows are not there. Threshold 1, not 3: a single suspended table is already silent loss for that table |

Both `treat_missing_data = notBreaching` and ungated: the box is stopped
overnight, so no-data is the normal off-hours state, and each reports a DEFECT
rather than silence. The dark-lane case is already owned by
`dhan-no-ticks-flowing` (§2.3b-i). Neither takes `ok_actions` — a gauge falling
back is an aged-out datapoint or a recovery the operator performed, never proof
the space came back (the round-14 precedent).

**Cost:** 2 alarms ≈ **$0.20/mo**, no new EMF name and no user-data byte —
which matters, because the user-data template renders at exactly its
15,872-byte budget with **zero** free (§2.3d-ii), so an EMF-route alarm is
currently impossible.

#### ⚠ What this does NOT do (Rule 11)

An alarm on free bytes does not create free bytes. The volume filled because a
session's ingest exceeds what 300 GB holds with a 2-day archival floor, and
that arithmetic is untouched here. This converts a three-hour full disk that
reached the operator only when he asked why a table was empty into a page an
hour before it happens — that is the entire claim.

It also does not fix the probe that FEEDS the WAL gauge. Until 2026-08-25 a
QuestDB schema drift that changed the `suspended` cell's TYPE made
`parse_wal_tables_response` skip every row and return `Ok(vec![])`, which set
the gauge to a confident **0**. Alarming a gauge whose producer can fail open
would be alarming a lie; the probe now returns `AllRowsSkipped` instead, so the
alarm has something honest to read. `tv_wal_suspension_probe_failed_total` is
still NOT EMF-selected and so is still CloudWatch-invisible — blocked by the
same zero-byte budget, recorded rather than papered over.

#### What a PR that violates §2.3g looks like (REJECT)

- Changes `disk_fill_rate_high`'s 6-hour period on the strength of the refuted
  "cannot fire" claim.
- Gives either alarm `ok_actions` (a green "recovered" for an aged-out
  datapoint is the Rule-11 false recovery).
- Makes either `breaching` on missing data (pages every night and weekend).
- Alarms the WAL gauge while leaving the probe able to fail open.
- Adds a per-INSTRUMENT dimension to either (the §2.3 cardinality rule stands).

### §2.3h — 2026-08-25: the byte budget that blocked three counters was already freed, and one of them guards an alarm shipped hours earlier

**The verbatim operator authorization (2026-08-25, typed directly in-session):**

> "Yes go ahead fix and resolve everything"

Given in DIRECT response to a message that named exactly this work, its cost, and
the correction that unblocked it: *"the follow-up is now genuinely available, and
it's small: EMF-select the four counters — the three that make your per-minute
high/low recovery visible (firing 2,632 times a session today, currently with no
way to alarm if it stops) and `tv_wal_suspension_probe_failed_total`."* This
dated row is recorded BEFORE the terraform and the selector edit, per the
rule-file-first law.

#### ⚠ First, the correction that makes this possible — I said this was blocked, four times

§2.3d-ii records the user-data template rendering at **exactly 15,872 of 15,872
bytes, zero free**, and names that as the reason `tv_wal_suspension_probe_failed_total`
could not be EMF-selected. §2.3g repeats it. I repeated it again in three separate
session check-ins, each time citing the one before rather than re-measuring.

**It stopped being true on 2026-08-25**, when #1815 performed the exact
restructure the guard's own message prescribes — moving the EMF selector OUT of
the boot template and into `deploy/aws/cloudwatch-agent.json`, `cp`'d into place
after the Step 5 repo clone. Measured across commits:

| commit | rendered user-data |
|---|---:|
| `18aebcfb1~1` (before #1815) | **15,841** — 31 bytes free |
| `18aebcfb1` (#1815) | **13,869** |
| `cacea254d` (#1817) | 13,869 |

So ~2,000 bytes were freed, and better than that: `cw_agent_selector_lockstep_guard`
now **forbids** a second copy in the boot template, so adding an EMF name costs
**zero** user-data bytes rather than 33. The blocker is not merely relieved, it is
structurally gone.

**The reusable lesson is the one this file keeps re-learning:** a measurement
carries a date, and a measurement quoted from a quote is not a measurement. The
byte figure was correct when first taken and stale within three days, and it was
propagated by citation four times without anyone re-running the one command that
settles it.

#### What this authorizes

| Metric | Why | Alarm? |
|---|---|---|
| `tv_wal_suspension_probe_failed_total` | The §2.3g `questdb-wal-suspended` alarm reads a GAUGE whose producer can fail. Before #1816 that producer could fail OPEN — return a confident 0 while tables were suspended. #1816 made it fail loud, but the counter that says so reached nothing. Without this, an alarm shipped hours earlier can be silently blind. | **YES** — `>= 1` |
| `tv_candle_session_high_recovered_total` | The operator asked about per-minute high/low specifically. This is the count of minute-highs widened to the exchange's own running day high — prints we never received a tick for. 2,632 today. | no — see below |
| `tv_candle_session_low_recovered_total` | Same, for lows. 247 today. | no |

#### Deliberately NOT shipped, and why the omission is the judgment

**`tv_candle_day_high_adopted_total` and `day_low_adopted_total` are LEFT OUT.**
They fire on the first bucket of a session only — today they read **0 and 3**
against the session counters' 2,632 and 247. They are a subset signal of the same
mechanism at ~1% of the resolution, and each EMF name is ~$0.30/mo. Shipping five
names to carry three names' worth of signal is the "paid for and unwatched" shape
§2.3b was written to end.

**The two session counters are shipped as METRICS but deliberately NOT ALARMED.**
An alarm on "recovery stopped" would fire on a quiet market: a flat session
legitimately sets no new day highs, so zero recoveries is a NORMAL reading, not a
broken fold. That is precisely the noise trap this file records repeatedly — a
pager that cries on an ordinary day teaches the operator to ignore it. They are
charted so the mechanism is observable, and the thing that would actually indicate
breakage (the fold refusing input) is already covered by
`tv_indicator_tick_rejected_total`.

> ### ⚠ CORRECTED 2026-08-26 — "They are charted" was FALSE
>
> The two counters were shipped to CloudWatch and charted **nowhere**.
> `grep tv_candle_session_high_recovered_total deploy/aws/terraform/dashboard.tf`
> returned **0**; the names appeared only in the EMF selector. So they were paid
> for (~$0.60/mo), alarmed by nothing *by design*, and visible on no surface at
> all — the "measured but unwatched" class §2.3b was written to end, sitting
> inside the very section that reports closing it.
>
> This is worse than an ordinary gap, and the reason is worth stating: anyone
> auditing the claim **by reading** would have found it satisfied. A wrong
> sentence in this file does not merely fail to warn — it certifies. That is the
> same cost the `day_ohlc_tracker` row records on 2026-08-12 and the
> `WAL-SUSPEND-01` row records on 2026-08-25, arriving a third time.
>
> **FIXED the same day.** Both counters are charted in `dashboard.tf` Row 13,
> deliberately NOT under that row's "every line should sit flat at zero"
> heading — a quiet market legitimately sets no new day highs, so zero here is
> normal and a rising line is the fold working. The paragraph's reasoning about
> not alarming them stands unchanged and is re-verified; only the claim that
> they were charted was false.
>
> **The durable half is not the widget.** The same sweep found **ten** shipped
> metrics that were on no dashboard and in no alarm, and the guard meant to
> prevent exactly this — `dashboard_live_lane_visibility_guard.rs` — could not
> have caught any of them: it filtered to `tv_dhan_*`, so it held for one prefix
> and drifted silently for the other eight. Its scope is now **every** selected
> name, bite-proven against a metric that could not have failed the old version.
> Eight of the ten are charted; the two left off are recorded there with reasons,
> one of them sharpened (`tv_dhan_feed_depth_total` folds its success and failure
> arms into a single summed line, so a plain chart could not show a failure spike
> at all — charting it would close the entry while creating the false comfort the
> entry exists to prevent).


#### Honest cost

3 EMF names ≈ **$0.90/mo**, 1 alarm ≈ **$0.10/mo** ⇒ **~$1.00/mo**, zero
user-data bytes.

**Against the budget, stated rather than absorbed:** §2.3c put a maximal month at
**$118.28** against a 90% `STOP_EC2_INSTANCES` line of **$117.00** at the live
`limit_amount` of $130 — already **$1.28 over**, and this takes it to ~$2.28 over.
The live account is nowhere near it (MTD **$48.87**, forecast **$61.51**, measured
2026-08-25), so no stop is imminent — but the maximal-month arithmetic crosses the
automatic action line and that gap widens with every addition. The levers remain
the already-approved Quote 10 EIP release (−$3.60/mo, execution bundled with an
instance recreate) or an operator decision on `limit_amount`, which Quote 18
forbids raising above 125 and which cannot be set to 125 because 90% of that is
$112.50, below the bill. Neither is taken here.

#### What a PR that violates §2.3h looks like (REJECT)

- Alarms `tv_candle_session_high_recovered_total` or `session_low_recovered_total`
  (fires on a quiet market — the noise trap named above).
- Re-adds a second copy of the EMF selector to `user-data.sh.tftpl` (the guard
  forbids it, and it is what consumed the 2,000 bytes in the first place).
- Cites the "15,872 with zero free" figure without re-measuring it.
- Adds an EMF name whose producer does not exist (`emf_selector_producer_guard`).
- Gives the probe-failed alarm `ok_actions` — a counter aging out of its window is
  not a repair.

### §2.3i — 2026-08-26: the deaf socket gets its page

**The verbatim operator authorization (2026-08-26, answering a presented
choice):**

> "Yes, phone me"

Given in DIRECT response to a question that named the alarm, its threshold,
its price, and the reason it had NOT been added unilaterally: *"Adding the
phone call costs about 10 cents a month, and I did NOT add it on my own
because your worst-case month already lands just above the line where AWS
automatically switches the trading box OFF."* This dated row is the rule-file
edit §3 demands before any new Dhan-scoped page, recorded BEFORE the
terraform.

**The failure it covers, and why nothing else can.** A socket that keeps
answering pings but stops delivering data defeats every existing mechanism,
each for a structural reason rather than an oversight:

| Mechanism | Why it is blind to this |
|---|---|
| Idle watchdog (27 s) | governs SILENCE on the wire; a ponging socket is not silent |
| Reconnect family | stays flat — the defining property of a deaf socket is that **nothing about it is retrying**. This is why "alarm the reconnect counters", the recommendation on record, cannot work |
| `dhan-no-ticks-flowing` (§2.3b) | reads the LANE. With fifteen of sixteen sockets delivering, the lane's last tick is always ~1 s old |
| `tv_dhan_ws_alive_connections` | counts sockets DIALED, not DELIVERING |

**Family (5) therefore gains a THIRTEENTH signal:**
`tv-<env>-dhan-worst-socket-deaf` on `tv_dhan_ws_worst_conn_tick_age_secs`,
`Maximum >= 600` over one 300 s period.

**The threshold is not invented.** `dhan-no-ticks-flowing` pages at 300 s × 2
periods = ten minutes of lane silence. This is the same question scoped to one
socket, so it takes the same ten minutes — expressed as one 600 s crossing
rather than two 300 s ones, because this gauge is a per-socket age that only
climbs.

**`notBreaching`, and that differs from its two siblings deliberately.**
`dhan_live_lane_down` and `dhan_no_ticks_flowing` are `breaching` because a
DEAD APP publishes nothing and that absence must page. Those two already cover
that case; a third alarm firing on the same absence buys nothing and triples
the noise of one outage. This one answers a narrower question that only has
meaning while the lane is alive: *of the sockets that ARE running, is one of
them deaf?*

**⚠ It joins the market-hours gate in the SAME change, and that is not
optional.** Without it this pages **every single trading day at ~15:40**:
after the 15:30 close every socket legitimately stops delivering, the gauge
crosses 600 within ten minutes, and the alarm fires on a market that is simply
shut. The gate now arms **7** alarms. Landing the alarm without the gate
membership re-creates the exact noise trap §2.3a records.

**Cost:** 1 alarm ≈ **$0.10/mo**, no new EMF name — the gauge was selected the
same day (82 names, ~$0.30/mo, priced in the count ratchet).

**⚠ What this does NOT do (Rule 11).** It reports that a socket has gone
quiet; it cannot distinguish "the socket is deaf" from "every instrument on
that socket genuinely stopped trading". The alarm text says so and points at
the lane gauge and the never-ticked count for that comparison. It also does
not prevent a socket going deaf, and detection latency is the 30 s publish
cadence plus the 600 s threshold.

**What a PR that violates §2.3i looks like (REJECT):** lands the alarm without
the gate membership (the daily 15:40 false page); flips it to `breaching`
(duplicates the two absence alarms and pages three times for one outage);
adds a per-CONNECTION dimension (the §2.3 cardinality rule stands — sixteen
dimensions ≈ $4.80/mo to answer a yes/no question one series answers);
or lowers the threshold below the lane alarm's ten minutes without a measured
baseline.

### §2.3j — 2026-08-28: the durable floor's recovery path becomes visible, and the one way it loses ticks silently becomes pageable

**The verbatim operator demand (2026-08-28, typed directly in-session — preserve
EXACTLY, typos included):**

> "I dont need any hallucination or illusion I just need the working guaranteed assurance solution"

> "Irrespective of any situations i need clearly note frontend backend db or it cna be anyhtign always i need ultra fast extreme speed ... by covering all worst cases situations scenarios errors exceptions bugs issues causes shoudl be always comprehensively fully extremely automated alogn with real time checks"

Given as a standing constraint across the session in which the write-ahead
log's record format gained a receipt field (`TVW3`). This dated row is the
rule-file edit §3 demands before any new Dhan-scoped page, recorded BEFORE
the terraform.

#### What became visible

Four counters on the WAL replay path joined the EMF selector (84 → 88 names):

| Metric | What a non-zero value means |
|---|---|
| `tv_wal_replay_recovered_total` | frames staged at boot were successfully given back — the durable floor doing its job |
| `tv_wal_replay_deferred_segments_total` | a segment was left for a later pass |
| `tv_dhan_wal_refolded_total` | recovered frames were re-folded into candles |
| **`tv_wal_replay_unknown_magic_total`** | **a segment carried a record format this binary cannot read** |

#### Why the fourth one gets an alarm and the others do not

The first three describe recovery WORKING. The fourth describes recovery
being **impossible**, and its failure mode is the exact class this file
exists to stop.

A binary that meets an unreadable segment magic has, until 2026-08-27,
returned `Ok(vec![])` — an empty replay, indistinguishable from a clean one.
The segment is then STAGED AND ARCHIVED as successfully replayed. Every
frame in it is gone, permanently, and nothing anywhere reports a loss:
there is no payload left to count, no parse to fail, and no downstream
consumer that knows those frames were ever captured.

**The concrete way this happens is a deploy rollback.** A `TVW3` segment
written this morning, read by a rolled-back binary that only knows `TVW1`
and `TVW2`, is silently destroyed. That is capture-at-receipt — the floor
the whole zero-tick-loss claim rests on — failing in the one direction no
other signal can see.

Family (5) therefore gains a **FOURTEENTH** signal:
`tv-<env>-wal-replay-unknown-magic` on `tv_wal_replay_unknown_magic_total`,
`Sum >= 1` over one 300 s period, `treat_missing_data = notBreaching`,
`ok_actions = []` (a counter aging out of its window is not a repair —
the frames do not come back).

**Ungated, deliberately.** WAL replay runs at BOOT, and the box boots at
08:30 — before the market-hours gate opens. Gating this alarm would make it
structurally incapable of firing on the one path it exists to watch. It is
also the correct shape for an out-of-hours deploy, which is exactly when a
rollback happens.

#### ⚠ Honest cost, and it crosses a line this file has been tracking

4 EMF names × $0.30 + 1 alarm × $0.10 = **~$1.30/mo**.

The COST NOTE of 2026-08-25 (THIRD) put a maximal month at **~$119.28**
against the budget's automatic `STOP_EC2_INSTANCES` line of **$117.00**
(90% of the $130 `limit_amount`). This takes it to **~$120.58** — about
**$3.58 above the line that switches the trading box off** in a maximal
month. The live account is nowhere near it (August MTD $48.87, forecast
$61.51), so nothing fires today, but the gap widens with every addition and
is now the largest it has been.

This is stated rather than absorbed because the alternative was to ship the
three diagnostic names unalarmed — the "paid for and unwatched" shape this
very list has twice refused — or to ship nothing and leave the durable
floor's recovery invisible while the operator's hardest stated requirement
is that not one tick is lost. Shipping four names and pricing them honestly
is the defensible middle; pretending the budget position did not move would
not be.

The levers are unchanged and neither is taken here: the already-approved
Quote 10 Elastic IP release (−$3.60/mo, bundled with an instance recreate,
which alone would put the maximal month back UNDER the line), or an
operator decision on `limit_amount` — which Quote 18 forbids raising above
125, and which cannot be set to 125 because 90% of that is $112.50, below
the bill.

#### What a PR that violates §2.3j looks like (REJECT)

- Alarms `tv_wal_replay_recovered_total` or `tv_dhan_wal_refolded_total` —
  both rise on NORMAL recovery, so an alarm on either pages on the system
  working.
- Market-hours-gates the unknown-magic alarm (WAL replay runs at boot,
  before the gate opens — gating it makes it unable to fire).
- Gives it `ok_actions` (the frames are permanently gone; a counter aging
  out is not a recovery).
- Adds a per-SEGMENT or per-FEED dimension (the §2.3 cardinality rule
  stands).
- Bumps the EMF name count without a dated cost note — the ratchet's own
  instruction, and the reason this section exists.

### §2.3k — 2026-08-28: the cross-verification can say "these two records disagree" and page nobody

**The verbatim operator authorization (2026-08-28, typed directly in-session — preserve
EXACTLY, typos included):**

> "dude snure to fix and resoleve evryhtyehing entilrey whaevr you have highlighted dude okay?"

Given in DIRECT response to a ranked list in which this item appeared as a CRITICAL row
reading *"A failed cross-verification pages nobody — the revived feed's only ground truth
can report mass divergence and nothing alerts. Only 'didn't run' and 'ran on nothing'
page."* That list is the scope this quote authorizes; it is the same general-go-ahead
shape `daily-universe-scope-expansion-2026-05-27.md` §28.2 and §28.3 already accept, where
a broad instruction selects the work the preceding message enumerated. Recorded HERE
before the terraform, per the rule-file-first law.

Earlier the same session the operator asked what the cross-verification writes and whether
it notifies — *"where will you save those results ... telegram notification"* — which is
the question this row answers: it wrote three tables and told nobody when the answer was
bad.

#### The gap

Three verdicts can end the 15:41 run. Until now only two were reachable by an alarm:

| Verdict | Meaning | Carried a `source` field | Paged |
|---|---|---|---|
| `xverify_failed` | the check could not run | yes | yes |
| `xverify_vacuous` | it ran and compared ZERO minutes | yes | yes |
| **diverged** | **it ran, it measured, and the two records disagree** | **no** | **no** |

The third is the only one that is an actual finding about the feed. It logged at `info!`
among forty other fields on the same line. So the single check that exists to say whether
the revived Dhan feed is trustworthy could answer **"no"** in a form nothing was listening
for — while the two "we couldn't tell you" outcomes both paged.

#### Family (5) gains a FIFTEENTH signal

`tv-<env>-errcode-ws-gap-03-xverify-diverged`, a **log-filter** alarm on the same
three-condition shape §2.3f settled on:

```
{ $.code = "WS-GAP-03" && $.level = "ERROR" && $.source = "xverify_diverged" }
```

Three conditions, not one: `WS-GAP-03` has ~50 emit sites — every dial failure and
reconnect carries it — so a bare-code filter pages on ordinary connection churn. That is
the trap §2.3d-i records being approved and then caught, and the `source` field is what
makes this filter possible at all.

`ok_recovery = false`: the comparison runs ONCE per session, so an auto-OK an hour later
means the datapoint aged out, never that the next run agreed.

#### ⚠ Why the threshold is HALF, and why that is not a number picked out of the air

A non-zero divergence count is **EXPECTED and is not a defect**.
`cross-verify-1m-error-codes.md` §1 records that a sampled live stream and the vendor's
full tape legitimately differ, and says to *"track the trend, not the absolute count"*.
Paging on any divergence would page every trading day, which this file repeatedly names as
the fastest way to teach an operator to ignore an alarm.

**No baseline exists for what a normal rate looks like.** So a 1% or 5% threshold would be
a number invented and then presented as a measurement — the exact class this file's own
corrections keep retiring. What CAN be asserted with no baseline is narrower and holds at
any baseline: if **more than half** the compared price fields disagree beyond the
configured tolerance, the two records are not describing the same market. No sampling-noise
argument survives that.

So the bar sits where it is *defensible today* rather than where it might be *optimal after
a month of data*. The `outcome="diverged"` counter added beside it is what will eventually
supply that data, and tightening the threshold later needs its own dated row.

#### ⚠ Honest cost, and it moves further past the automatic action line

One log-filter alarm ≈ **$0.10/mo**. No new EMF name, no user-data byte.

§2.3j put a maximal month at **~$120.58** against the budget's automatic
`STOP_EC2_INSTANCES` line of **$117.00** (90% of the $130 `limit_amount`). This takes it to
**~$120.68 — about $3.68 above the line that switches the trading box off** in a maximal
month. The live account is nowhere near it (August MTD $48.87, forecast $61.51, measured
2026-08-25), so nothing fires today, but the gap widens with every addition and is now the
largest it has been. The levers are unchanged and neither is taken here: the
already-approved Quote 10 Elastic IP release (−$3.60/mo, which alone would put the maximal
month back under the line), or an operator decision on `limit_amount`.

#### ⚠ A stale claim corrected in the same change (Rule 11)

The comment at the vacuous emit site asserted the metric route was *"blocked by ONE BYTE"*,
because the EMF selector lived in a user-data template rendering 15,841 of a 15,872-byte
budget. That was true when measured on **2026-08-25** and stopped being true the **same
day** — #1815 moved the selector into `deploy/aws/cloudwatch-agent.json`. Re-measured
2026-08-28 by running the guard: the template renders **13,823 bytes, 2,049 free**, and
`tv_dhan_feed` appears **zero** times in it. The byte blocker is gone; what remains is the
cost decision above. Recorded because a stale measurement quoted as a live blocker is how
this repository has manufactured false findings before, and a byte count carries a date
like any other claim.

#### What a PR that violates §2.3k looks like (REJECT)

- Filters the alarm on `WS-GAP-03` alone, or drops the `source` condition (pages on every
  reconnect — the trap this shape exists to avoid).
- Sets `ok_recovery = true` on a once-per-session emitter.
- Lowers the divergence threshold below half without a MEASURED baseline and its own dated
  row — an unbaselined tightening is the false page this section refused to ship.
- Pages on any non-zero `cells_diverged` (fires every trading day).
- Adds a per-INSTRUMENT dimension (the §2.3 cardinality rule stands).
- Claims the feed is verified on the strength of this alarm being quiet: a quiet alarm here
  means "not catastrophically diverged", never "correct". A non-zero `compared` remains the
  only evidence that the check ran at all.


## COST NOTE 2026-08-28 — the refusal family had never been visible, and it was hiding 2.4% tick loss (+~$0.30/mo)

**Authorization:** operator, 2026-08-28, verbatim: *"Always ensure saving into db
and auditing logging tracking capturing debugging finding searching monitoring
dashboard vislualisign extremeims analyzing easil yaccessibel eveyrhtign also by
covering entirely each and every nook and corner but always ensure to achieve
O(1) always"*. Recorded here before the selector change, per the rule-file-first
law.

**What was added:** `tv_aggregator_tick_refused_total` to the EMF selector.
**+1 metric name ≈ $0.30/mo, no new alarm, no user-data byte** (the selector
moved out of the boot template in #1815, so an EMF name is now free of the byte
budget that blocked three earlier additions).

**Why it earns the money, measured rather than argued.** The candle fold has
FIVE refusal reasons — six as of today — and **not one of them has ever reached
CloudWatch**. `aws cloudwatch list-metrics --metric-name
tv_aggregator_tick_refused_total` returned `{"Metrics": []}`.

The consequence, read from the live account for 2026-08-27:

| Reading | Value |
|---|---|
| Ticks decoded (`tv_dhan_feed_ingest_ticks_total`) | **83,446,729** |
| Ticks HARD-refused on timestamp, no row written | **2,008,916** |
| Share of the session | **2.41%** |
| Where this was visible | one 30-second log line, and nowhere else |

A loss of that size ran every session and could not be charted, alarmed, or
trended. That is the "paid for and unwatched" shape inverted: not paid for and
not watched.

**⚠ HONEST LIMIT.** The EMF processor folds label values into one summed series
per host, so this publishes the TOTAL refusal rate and NOT the per-reason split.
The split stays in the `AGGREGATOR-DROP-01` line, which already carries
`refused_price` / `refused_timestamp` / `refused_slot_exhausted` as separate
fields. A total is what was missing — the reason a 2.4% loss went unnoticed is
that nobody could see a number at all, not that they saw the wrong breakdown.

**NOT claimed:** that this alarms. It is charted, not paged. A threshold needs a
baseline nobody has yet — the honest baseline is being established by this very
change, and the loss it was hiding is FIXED in the same commit (the out-of-band
class becomes candle-only, so the row is written). An alarm on a number that is
about to change by 2.4% would be calibrated against the defect rather than
against health.

**Budget position.** The COST NOTE of 2026-08-25 (THIRD) put a maximal month at
~$119.28 against the 90% `STOP_EC2_INSTANCES` line of $117.00. This takes it to
~$119.58, about $2.58 over that automatic action line, against the operator's
$125 hard cap (Quote 18). The live account is far below it (MTD $48.87, forecast
$61.51, measured 2026-08-25), so nothing fires today — but the maximal-month
arithmetic crosses the line and widens with each addition. Unchanged levers,
neither taken here: the already-approved Quote 10 Elastic IP release
(−$3.60/mo), or an operator decision on `limit_amount`.

### §2.3k — 2026-08-28: the gates paged five "recovered" messages every trading morning, for alarms that were never broken

**The operator demand this answers (2026-08-27/28, typed directly in-session —
preserve EXACTLY, expletives and typos included):**

> "why and how the fuck this fuckign issues or rerros rot elgram issues telegram ntoifications occurign always"

Repeated the following day. This dated row records a change that REMOVES
pages; §3's REJECT list governs ADDING them, so no new authorization is
claimed — but an alerting-behaviour change gets recorded either way, because
the next reader needs to know why a "recovered" message they used to see every
morning stopped arriving.

#### The mechanism, verified in source

Both window gates do the same two things in the same wrong order.
`market_hours_gate.rs` (`OpenDecision::Enable`) and `alarm_gate.rs`
(`GateMode::Open`) each call:

1. `enable_alarm_actions()`
2. `set_alarm_state(OK)` — "so a stale ALARM from a prior window does not
   immediately re-fire on the first enabled evaluation"

AWS executes an alarm's actions on `SetAlarmState` **when the new state
differs from the previous one**. So the sequence every trading day is:

| When | What | Result |
|---|---|---|
| 17:30 | box stops; no data all night | — |
| overnight | `treat_missing_data = "breaching"` → alarm enters ALARM | no page (actions disabled — correct) |
| 09:20 | gate ENABLES actions | stale ALARM now has live actions |
| 09:20 | gate resets to OK — state DIFFERS | **`ok_actions` fires → Telegram** |

Five gated alarms are both `breaching` and carry `ok_actions`, verified per
alarm: `dhan_live_lane_down`, `dhan_no_ticks_flowing`, `depth_steering_stalled`
(all `live-lane-alarms.tf`), `market_hours_liveness_missing`
(`market-hours-liveness-alarm.tf`), `app_log_ingestion_silent`
(`log-retention.tf`). That is **five "✅ recovered" messages at the same minute
every trading morning** — roughly 110 a month — reporting recovery from a
condition that was the box being switched off overnight, exactly as scheduled.

#### The fix, and why it is the ordering rather than the `ok_actions`

The obvious fix is to drop `ok_actions` on those five. It is the WRONG fix: it
would also silence the genuine case, where one of these alarms fires
mid-session and then really does recover — which is a signal the operator
wants.

The gates now **reset to OK first, then enable actions**. The state change
happens while actions are still disabled, so it pages nobody, and the alarm
begins its enabled life already in OK — which is what the original comment
says it wanted. Every alarm keeps its `ok_actions` and every real in-session
recovery still pages.

This also closes a second, quieter hole in the same two statements: enabling
first leaves a window in which a stale ALARM has LIVE actions, so the old
order could fire a spurious ALARM page as well as the spurious OK. Resetting
first removes both.

#### What this does NOT do (Rule 11)

- It does not reduce the page count of a REAL incident. The five alarms above
  still fire, and still send their recovery.
- It does not touch the larger finding from the same sweep: **ALARM records are
  never deduplicated anywhere between CloudWatch and Telegram.** The Lambda's
  `should_suppress_ok` cache covers OK only, by an explicit never-drop law, so
  one flapping alarm still pages once per flap — `risk-gap-03` produced 25
  pages in a single session, recorded verbatim in `error-code-alarms.tf`.
  Changing that means editing a law written in capitals and belongs in its own
  change with its own row.
- It does not remove the four dead monitors found by the same sweep
  (`seal_writer_dropped`, `order_fill_lag_high`, `orders_placed_storm`,
  `api_auth_failed` — each alarms a metric with no producer or no EMF entry, so
  none can ever fire). They cost no pages; they cost false confidence.

  > **⚠ CORRECTED 2026-09-02 — "four dead monitors" is wrong; only ONE is dead,
  > and the other three have live producers.** Checked against the live account
  > and the source rather than carried forward:
  >
  > | Named above | Metric it reads | Rust emit sites | EMF-selected | Verdict |
  > |---|---|---:|---:|---|
  > | `order_fill_lag_high` | `tv_order_fill_lag_seconds` | **0** | **no** | **DEAD — confirmed** |
  > | `seal_writer_dropped` | `tv_seal_writer_drain_dropped_total` | 2 | yes | ALIVE |
  > | `api_auth_failed` | `tv_api_auth_failed_total` | 4 | log-filter | ALIVE |
  > | `orders_placed_storm` | `tv_orders_placed_delta_total` | derived from `tv_orders_placed_total` (live emits) | log-filter | ALIVE |
  >
  > The three "alive" rows are log-metric-filter alarms or EMF-selected
  > counters with real producers. The mistake is a specific and repeatable
  > one: a `grep` for `metrics::counter!` on the same LINE as the metric name
  > misses every counter built from a `const` identifier, which is the house
  > style here — the same trap caught `tv_dhan_feed_depth_total` and
  > `tv_dhan_ws_lag_excluded_total` in the 2026-09-02 sweep before they became
  > false findings too.
  >
  > **Cost of believing the stale row:** it names three monitors as unable to
  > fire, so a reader budgets work to rebuild watchdogs that already work —
  > the exact `day_ohlc_tracker` (2026-08-12) failure mode, on an
  > observability claim instead of a complexity one.
  >
  > `order_fill_lag_high` genuinely is dead and stays flagged:
  > `cloudwatch_app_alarms_wiring.rs` calls it "the ONLY entry in this whole
  > list with zero emit sites in crates/*/src", and
  > `cloudwatch_dormant_alarms_guard.rs` records it as dormant pending its
  > emitter. Live confirmation: it is absent from
  > `list-metrics --namespace Tickvault/Prod` entirely.

**What a PR that violates §2.3k looks like (REJECT):** restores
`enable_alarm_actions` before `set_alarm_state` in either gate; drops
`ok_actions` from the five alarms above as an alternative fix (it silences the
real recovery too); or removes the guard pinning the order.

### §2.3l — 2026-08-28: two counters that report permanent loss, one of them from inside the task whose death it reports

**The verbatim operator demand (2026-08-28, typed directly in-session — preserve
EXACTLY, typos included):**

> "hwo will youa cheiev always O(1) alogn with nto even a signel ticks loss across the entire codebase and workspace even Especially cover all kinds of extreme permuations combiantions of excpeitons errors situations conditions bugs scenarios ideas etc etc etc inclduign out of box also dude okay?"

> "esnire to fix and reosleve evrythgin entirley dude okay?"

Given while an adversarial permutation sweep of the aggregator and seal path was
running. Both findings below came out of that sweep and neither was known when
the session started. This dated row is the rule-file edit §3 requires before any
new Dhan-scoped page, recorded BEFORE the terraform.

#### Finding 1 — the seal-writer death signal is published from inside the dead task

`tv_dhan_feed_seals_rescued_total` has **zero occurrences anywhere under
`deploy/`**: not EMF-selected, not charted, not alarmed. It is the counter that
increments when a seal cannot be handed to the seal writer and is escalated to
disk instead — which is precisely what happens when that writer is dead or its
channel is saturated.

What *is* alarmed is `tv_seal_writer_drain_total{kind="dropped"}`
(`seal-drop-alarm.tf`). That counter is incremented **inside the seal writer's
own drain loop**. So if the loop exits, the alarm's input stops moving and the
alarm reads a flat, healthy zero — the failure silences its own detector. A
whole session running on disk-spill instead of the writer is invisible.

A panic is loud (`panic = "abort"`), so the dangerous case is the quiet one: a
clean exit of the task, or a persistently full channel. Neither aborts, and
neither moves the alarmed counter.

#### Finding 2 — slot exhaustion is permanent, latched, and unalarmed

`AGGREGATOR_MAX_SLOTS` is 25,000 against an authorized universe of ~24,600, and
slots are **never released** — a workspace scan for `remove` / `swap_remove` /
`release` / `reclaim` across the aggregator returns zero. The per-minute ATM
re-fit is additive by design, so the count only climbs through the session.

Past the cap, `slot_index` returns `None` and that instrument **derives no
candles for the process lifetime**. Ticks are still persisted — only the candle
is lost — so nothing else reports it.

Detection today is one latched log line (`exhausted_logged` means only the FIRST
instrument ever logs, so instruments 2..N are silent) plus
`tv_aggregator_slot_exhausted_total`, which is EMF-selected and on the dashboard
but in **no alarm**. There is also no gauge of slots-in-use, so the approach to
the cap is unobservable: an operator can see the crash after it happened, on a
chart, and never see it coming.

#### What this authorizes — family (5) gains a SIXTEENTH and SEVENTEENTH signal

| Alarm | Metric | Fires when | Why it is not noise |
|---|---|---|---|
| `tv-<env>-seal-writer-rescued` | `tv_dhan_feed_seals_rescued_total` | `Sum >= 1` in a period | A seal that could not reach the writer went to disk. On a healthy lane this is exactly zero; non-zero means the writer is dead, saturated, or the disk tier is carrying the session. |
| `tv-<env>-aggregator-slots-exhausted` | `tv_aggregator_slot_exhausted_total` | `Sum >= 1` in a period | An instrument was permanently refused a candle slot. Zero on a healthy lane by construction — the cap is above the authorized universe, so any non-zero means the universe outgrew it. |

Both `treat_missing_data = notBreaching` and ungated: the box is stopped
overnight so no-data is the normal off-hours state, and each reports a DEFECT
rather than silence. The dark-lane case is already owned by
`dhan-no-ticks-flowing` (§2.3b-i). Neither takes `ok_actions` — a counter aging
out of its window is not a repair, and in both cases the loss already happened.

**Threshold 1, not a rate.** Both are zero-on-a-healthy-lane by construction,
so there is no baseline to calibrate against and any non-zero reading is the
event itself. A rate threshold here would be a number invented and then
presented as a measurement.

#### Honest cost

`tv_aggregator_slot_exhausted_total` is already EMF-selected, so it is +1 alarm
≈ $0.10/mo. `tv_dhan_feed_seals_rescued_total` is +1 EMF name ≈ $0.30 and +1
alarm ≈ $0.10. **~$0.50/mo total.**

§2.3k put a maximal month at ~$120.68 and the depth-discriminator change earlier
today took it to ~$122.38; this takes it to **~$122.88** against the automatic
`STOP_EC2_INSTANCES` line at **$117.00**. The live account is far below it
(August MTD $48.87, forecast $61.51, measured 2026-08-25), so nothing fires
today, but the maximal-month arithmetic is now ~$5.88 past that line and widens
with each addition. Unchanged levers, neither taken here: the already-approved
Quote 10 Elastic IP release (−$3.60/mo), or an operator decision on
`limit_amount`.

#### ⚠ What this does NOT do (Rule 11)

An alarm on slot exhaustion does not create slots, and an alarm on rescued seals
does not restart the writer. Neither changes the ~400 slots of headroom, and
neither adds the slots-in-use gauge that would let an operator see the cap
approaching rather than being told it was crossed. Both convert a permanent loss
visible only on a chart into one that reaches the operator — that is the entire
claim.

The seal writer still has **no respawn**. This makes its death detectable; it
does not make it survivable.

#### What a PR that violates §2.3l looks like (REJECT)

- Alarms either counter on a RATE rather than `>= 1` — both are zero on a
  healthy lane, so a rate threshold invents a baseline that does not exist.
- Gives either `ok_actions` (the loss already happened; a counter aging out is
  not a repair).
- Makes either `breaching` on missing data (pages every night and weekend).
- Adds a per-INSTRUMENT dimension to either (the §2.3 cardinality rule stands).
- Claims the seal writer is now resilient — it is detectable, not respawned.

### §2.3m — 2026-08-28: the socket that carries nothing, and the flush that stalls the drain

**The verbatim operator demand (2026-08-28, typed directly in-session — preserve
EXACTLY, expletives and typos included):**

> "see aagin why this amrket depth stuck and why the fuck it failed see ebcasue of all tehse issues evenw e will face websocket disocennct wbesocket reocnenct right mtoehrfucekr am i irght how will you provid eme the rela tiem rpoven gauarnteed assured solution mtoehrfucke rokay?"

> "I dont need any hallucination or illusion I just need the working guaranteed assurance solution"

This dated row is written BEFORE the terraform, per the rule-file-first law.

#### The operator is right about the mechanism, and the source says so in its own words

He asserted that the depth stall is what produces the WebSocket disconnects and
reconnects. Traced end to end, that is exactly what the code does — and
`dhan_feed_stack.rs` had already written the sentence down:

> "Called bare on this task it pins a tokio worker; on a 2-worker host that is
> HALF the runtime, and the worker it pins is shared with the WS read loops —
> which stop pumping pongs and get the socket dropped. Worse, the drain stops
> draining, so the 65,536-frame ring fills in ~13 s at 5,000 fps and every frame
> after that is refused."

`tick_persistence.rs` carries the other half:

> "A slow database therefore stalled the fold, filled the receive buffer, and
> Dhan — which skips a slow consumer forward to 'the latest available state'
> with no sequence number — discarded the intermediate ticks at THEIR side,
> invisibly."

**The tick writer was taken off the drain on 2026-08-25. The depth writer was
not** — verified by source scan: `DepthWriter` had no `offload` field and
`split_for_offload` returned zero occurrences in that file. And depth is the
writer that needed it more:

| | ticks | depth |
|---|---:|---:|
| rows per session (MEASURED 2026-08-24) | 64,349,753 | **1,530,651,649** |
| modelled rows/sec | — | **~63,800** |
| ILP `request_timeout` | 5,000 ms | 5,000 ms |
| flush on the frame-drain task | no, since 2026-08-25 | **yes, until today** |

So the largest payload in the process ran a synchronous 5-second-timeout flush
on the tick fold's own task, up to ~5 times a second. That is the coupling, and
no amount of provisioned disk throughput removes it, because it is structural
rather than a matter of speed.

#### What was done about it

`DepthWriter::split_for_offload` — the same split, applied to the bigger writer,
with the same bounds and the same names so the two paths cannot drift into
different failure semantics: a `DEPTH_FLUSH_QUEUE_DEPTH` of 4, a
`MAX_DEPTH_RETAINED_FLUSH_SPANS` of 2, a `MAX_DEPTH_PRODUCER_BUFFER_BYTES`
const-asserted at or below half the questdb-rs wedge, and a `QueueFull` arm that
reports `Ok` because the rows are still held. Nine tests pin the semantics; the
one that matters most is that backpressure is never reported as loss.

#### The alarm this section authorizes — family (5) gains a SIXTEENTH signal

`tv-<env>-errcode-ws-gap-02-swap-emptied-socket`. An at-the-money depth swap
that unsubscribed the old contract and then failed to subscribe the new one
leaves that socket **carrying nothing** — and it stays transport-healthy: it
keeps ponging, `tv_dhan_ws_alive_connections` counts it, and
`dhan-no-ticks-flowing` reads the WHOLE lane, where fifteen other sockets are
flowing and the last tick is always ~1 s old. Every alarm in family (5) reads
green through it.

**Scoped by `$.source`, never by the bare code**, and that is the load-bearing
detail: `WS-GAP-02` is also emitted by the per-minute ATM top-up path, which
stops at its wire budget without emptying anything and is an ordinary,
non-paging outcome. A bare-code filter would page on routine top-up exhaustion
every minute — the RISK-GAP-03 noise trap, on a hotter path. Two conditions plus
the level, matching the shape §2.3f settled on after finding that filter-pattern
syntax is validated only by the real `PutMetricFilter` call at apply time.

`ok_recovery = true`, unlike the xverify entries: the same code arm schedules a
redial and the retained set already names the NEW contract, so a return to OK is
the remediation working and is worth telling.

**A second, quieter fix in the same arm.** The emptied-socket condition was
computed as `unsubscribe_succeeded && subscribe.is_some()` — which misses the
case where the unsubscribe **timed out**. A budget elapsing does not mean the
frame was never written; a slow flush that lands afterwards leaves Dhan holding
nothing, which is precisely the case the remediation exists for. Worse, the new
counter would have read **zero while a socket was empty** — a false-OK on the
very signal added to make this visible. A timed-out unsubscribe is now treated
as possibly-landed, because the two errors are not symmetric: a redial is
idempotent and costs a backoff, while an empty socket delivers nothing for the
rest of the session.

#### ⚠ Honest cost, and it crosses the automatic action line further

One log-filter alarm on an existing metric-filter lane ≈ **$0.10/mo**. No new
EMF name, no user-data byte — the two other new safety counters were
deliberately NOT shipped as EMF names, because their emit sites already carry
`WS-SPILL-01` and `HOT-PATH-02`, both of which are already filtered and alarmed.
Three names' worth of coverage for one name's cost.

§2.3k put a maximal month at **~$120.68** against the budget's automatic
`STOP_EC2_INSTANCES` line of **$117.00** (90% of the $130 `limit_amount`). This
takes it to **~$120.78 — about $3.78 above the line that switches the trading
box off** in a maximal month. The live account is nowhere near it (August MTD
$48.87, forecast $61.51, measured 2026-08-25), so nothing fires today, but the
gap widens with every addition. The levers are unchanged and neither is taken
here: the already-approved Quote 10 Elastic IP release (−$3.60/mo, which alone
would put the maximal month back under the line), or an operator decision on
`limit_amount`.

#### ⚠ What this does NOT do (Rule 11)

- **Taking the depth flush off the drain does not make QuestDB faster.** It
  removes the drain from the flush's critical path, so a database stall stops
  becoming upstream tick loss. The stall itself is untouched, and the 24×
  row volume that causes it is untouched.
- **The bounded queue is a shock absorber, not storage.** Four batches absorb
  roughly 600 ms of stall at the modelled depth flush cadence. A longer stall
  surfaces as backpressure, and past two retained spans the producer rescues to
  the depth spill tier — durable and re-ingestable, but not in QuestDB.
- **The alarm reports an emptied socket; it does not prevent one.** Detection
  latency is the CloudWatch window.
- **None of this has run against a live market open.** The depth lane has never
  faced one, and that residual stands from §2.3b.

#### What a PR that violates §2.3m looks like (REJECT)

- Filters the emptied-socket alarm on `WS-GAP-02` alone, or drops the `$.source`
  condition — it pages on every routine top-up budget exhaustion.
- Re-couples the depth flush to the frame-drain task, or removes
  `split_for_offload` from either writer.
- Makes the depth `QueueFull` arm report a failure — backpressure is not loss,
  and reporting it as loss decays feed health for rows that are still held.
- Removes either producer bound (`MAX_DEPTH_RETAINED_FLUSH_SPANS`,
  `MAX_DEPTH_PRODUCER_BUFFER_BYTES`) — "keep appending while the writer is
  behind" without a bound is an unbounded memory path in a costume.
- Uses a blocking `send` on the hand-off queue, which re-creates the exact
  coupling one queue further out.

### §2.3n — 2026-08-28: the shutdown that abandons a writer's queue was reported by a log line and nothing else

**The verbatim operator demand (2026-08-28, typed directly in-session — preserve
EXACTLY, typos included):**

> "hwo will youa cheiev always O(1) alogn with nto even a signel ticks loss across the entire codebase and workspace"

> "Always ensure auditing logging dashboard vislualisign extremeims analyzing easil yaccessibel eveyrhtign also"

> "I dont need any hallucination or illusion I just need the working guaranteed assurance solution"

Given while an adversarial sweep of the writer-offload path was running. The
finding below came out of that sweep and was not known when the session
started. This dated row is the rule-file edit §3 requires before any new
Dhan-scoped page, recorded BEFORE the terraform.

#### The gap

The lane joins two writer threads at shutdown — ticks and depth. Either join
can time out, and when it does the thread is deliberately detached rather than
joined (joining after a timeout is the unbounded wait the grace exists to
avoid). The batches that thread was holding — up to `FLUSH_QUEUE_DEPTH` plus
the one in flight, at the depth writer's 10,000-row threshold roughly **50,000
rows** — then die with the process.

**No counter moved.** `tv_ticks_dropped_total` and `tv_depth_rows_dropped_total`
are the only alarmed loss series on this path, and both are incremented by the
WRITER THREAD on rows it actually refused. A thread that never got to run its
drain increments neither. So the single largest loss the shutdown path can
produce was reported by free text in a log and by nothing an alarm can read.

The depth side was worse in a second way: its join arm ended in `drop(handle)`,
which detaches unconditionally, so a depth writer that finished-but-PANICKED
looked identical to a clean one. The tick path has always joined and checked.
Depth carries 24x the row volume and had the weaker check.

#### What this authorizes — family (5) gains an EIGHTEENTH signal

`tv-<env>-offload-writer-shutdown-incomplete` on
`tv_offload_writer_shutdown_incomplete_total`, `Sum >= 1` in a period,
`treat_missing_data = notBreaching`, `ok_actions = []`.

**An EPISODE counter, not a row count, and that is deliberate.** When the join
times out we do not know how many rows were in flight: the queue belongs to a
thread we have just given up on, and the batches are ILP buffers whose row
counts were consumed when they were sent. Publishing a guessed number into a
loss counter would be a fabricated figure inside the one metric whose purpose
is to stop fabrication. So it counts EPISODES — "a writer shutdown was
abandoned" — once, per writer.

`notBreaching` because the box is stopped overnight and no-data is the normal
off-hours state; the dark-lane case is already owned by `dhan-no-ticks-flowing`
(§2.3b-i). `ok_actions = []` because this fires once at process exit — a return
to OK is the datapoint aging out, never a repair. The rows do not come back.

The `writer` label separates ticks from depth. The EMF processor folds label
values into one summed series per host, so the alarm sees the total — the right
shape here, because either writer abandoning its queue calls for the same
operator action: check the spill directory before the next session.

#### Also fixed in the same change, and not alarmed

- **The lane shutdown budget was arithmetically wrong in the spawn-failure
  fallback.** Both offload spawns are allowed to fail and fall back to the
  synchronous writer. In that mode the tail flushes depth and then ticks, each
  able to block one full ILP request timeout, BEFORE the join deadline starts:
  5 + 5 + 12 = 22 inside a 20 s budget, so the outer timer won and abandoned the
  lane task mid-join — the exact failure the compile-time assert exists to
  prevent, arriving through the door it was not watching. The budget is now 30 s
  (still far inside the unit's `TimeoutStopSec=120`) and the margin is DERIVED
  from `ILP_REQUEST_TIMEOUT_SECS` rather than being a hardcoded 5 that happened
  to equal it.
- **A false loss claim in the depth-flush log.** It read "those depth rows are
  lost" on every error. Under the offload writer the only errors reachable are
  the two that RESCUED the rows to the depth spill tier. An operator triaging
  that line was told data was gone while a re-ingestable file existed.

#### ⚠ Honest cost, and it moves further past the automatic action line

+1 EMF name ≈ $0.30/mo, +1 alarm ≈ $0.10/mo ⇒ **~$0.40/mo**, no user-data byte.

§2.3l put a maximal month at **~$122.88** against the budget's automatic
`STOP_EC2_INSTANCES` line of **$117.00** (90% of the $130 `limit_amount`). This
takes it to **~$123.28 — about $6.28 above the line that switches the trading
box off** in a maximal month, and against the operator's $125 hard cap
(Quote 18) it now has under $2 of room. The live account is far below it
(August MTD $48.87, forecast $61.51, measured 2026-08-25), so nothing fires
today, but the maximal-month arithmetic is now the tightest it has been and
**the next addition of any size must come with a lever, not just a cost note.**
The levers are unchanged and neither is taken here: the already-approved
Quote 10 Elastic IP release (−$3.60/mo, which alone would put the maximal month
back under both lines), or an operator decision on `limit_amount`.

#### ⚠ What this does NOT do (Rule 11)

An alarm on an abandoned shutdown does not save the queue. It converts the
largest silent loss on the shutdown path into one the operator is told about —
that is the entire claim. It does not shorten the drain, does not add a respawn,
and does not make the rows recoverable: an abandoned queue is gone, and the
alarm's job is only to stop that being invisible.

It also does not address the finding that `discard_pending` performs a
synchronous spill write of up to 32 MiB ON the frame-drain task in the
`WidthCapped` and `SinkGone` arms. Moving the ILP flush off the drain removed a
5 s network round trip and left a filesystem write in its place, on the same
volume QuestDB is stalling. Smaller constant, same mechanism. Recorded here as
a known open item rather than quietly fixed, because the safe shape for it is a
design decision, not an edit.

#### What a PR that violates §2.3n looks like (REJECT)

- Turns the episode counter into a guessed ROW count (a fabricated figure in a
  loss metric is the thing the counter exists to avoid).
- Gives the alarm `ok_actions` (the rows do not come back; an aged-out
  datapoint is not a repair).
- Makes it `breaching` on missing data (pages every night and weekend).
- Restores `drop(handle)` on the depth join, hiding a panicking depth writer.
- Re-hardcodes `SHUTDOWN_GRACE_MARGIN_SECS` instead of deriving it from the ILP
  timeout.
- Raises `DHAN_LANE_SHUTDOWN_FLUSH_BUDGET_SECS` without re-checking it against
  the unit's `TimeoutStopSec` by hand — a `.service` file is invisible to the
  compile-time assert, which is that guard's honest limit.

### §2.3o — 2026-08-28 INCIDENT: five pagers, one cascade, and a discriminator that could not discriminate

**The operator's report (2026-08-28, a Telegram screenshot, typed verbatim):**

> "See why these Many errors bro can you fix and resolev all of these dude okay?"

The screenshot shows the same five alerts repeating on a ~7-minute cycle from
15:23 IST: *Market data persistence loss · Ticks dropped · Questdb wal probe
failed · Ticks spilling · Ws ring full.*

#### What actually happened — MEASURED from CloudWatch, not inferred

| Series | Session total (09:00–17:30 IST) |
|---|---:|
| `tv_dhan_feed_ingest_ticks_total` | **82,254,468** |
| `tv_ticks_dropped_total` | 308,818 |
| `tv_ticks_spilled_total` | **308,818 — identical** |
| `tv_dhan_ws_wal_dropped_total` | **0** |
| `tv_dhan_ws_ring_full_total` | 508,598 |
| `tv_questdb_wal_suspended_tables` | 0 (max) |
| `tv_wal_suspension_probe_failed_total` | 44 |
| `tv_depth_rows_dropped_total` | 104,540 |
| `tv_depth_rows_spilled_total` | **no series at all** |
| `tv_aggregator_tick_refused_total` | **5,748,026 (7.0% of ingest)** |
| `tv_spill_dir_free_bytes` | 314 GB → **176 GB** (−138 GB in one session) |

**On the TICK path nothing was permanently lost.** `dropped` and `spilled` are
equal to the row, which is the documented proof that every dropped tick was
rescued to the spill tier and is re-ingestable. `tv_dhan_ws_wal_dropped_total`
= 0 means the durable floor held for the entire session: no frame was ever
un-captured. So five alarms fired repeatedly, and the tick loss they implied
was **zero**.

#### The real defect the incident exposed

**`tv_depth_rows_spilled_total` published NO SERIES while its sibling counted
104,540 drops.** The CloudWatch agent computes a counter as the delta between
consecutive samples and drops the first sample of a series it has never seen,
so a counter that is never incremented is never registered — and an ABSENT
series is indistinguishable from a healthy zero one.

The tick side seeds both names at construction, which is exactly why the tick
verdict above is provable. The depth side seeded only `dropped`. So for depth
the answer is **Unknown**: 104,540 rows either all rescued or all permanently
gone, and the instrument built to tell those apart was silent in the one case
it exists for. That is the false-OK class, arriving inside the fix that was
supposed to end it — the discriminators were ADDED on 2026-08-28 (the FOURTH
count bump in `cloudwatch_app_alarms_wiring`) and shipped unseeded.

**FIXED the same day:** `register_depth_drop_baseline` now seeds
`tv_depth_rows_spilled_total`, both `stage` values of
`tv_depth_spill_write_errors_total`, and both of
`tv_depth_persist_errors_total`; `register_drop_baseline` gains
`tv_tick_persist_errors_total`. Pinned by
`crates/storage/tests/loss_series_seeding_guard.rs` (4 tests), including one
that asserts a drop counter is never seeded without its rescue discriminator,
and one that bite-proves the extractor cannot mistake a real `increment(n)`
for a seed. Verified by reverting the fix: 2 tests fail, restored: 4 pass.

#### ⚠ What is NOT fixed, and is the actual cause of the storm

1. **Disk burn.** 138 GB consumed in one session. That is the engine of the
   whole cascade: as free space falls, QuestDB's merges slow, ILP flushes reach
   their timeout, the frame ring fills (508,598 times today), rows spill — and
   spilling writes MORE to the same disk. It is a positive feedback loop, and
   no alarm added here slows it.
2. **Five pagers for one cascade, on a ~7-minute repeat.** Each alarm is
   individually correct and they describe one event. This file already records
   that ALARM records are never deduplicated between CloudWatch and Telegram
   (only OK is), so a repeating condition pages once per evaluation. Fixing it
   means editing a law written in capitals in the Lambda and belongs in its own
   change with its own row.
3. **`tv_aggregator_tick_refused_total` = 5,748,026 — 7.0% of the session.**
   The 2026-08-28 note recording this family's first EMF selection measured
   2.41% on 2026-08-27 and reported the out-of-band class fixed. It is now
   roughly three times higher. Unexplained, and recorded rather than guessed at.
4. **`tv_wal_suspension_probe_failed_total` = 44.** The gauge the
   `questdb-wal-suspended` alarm reads showed 0 all session while its producer
   failed 44 times. §2.3g states the principle: alarming a gauge whose producer
   can fail is alarming a lie. The probe now fails loud rather than open, so
   the 44 are visible — but a zero on that gauge today is worth less than it
   looks.

#### What a PR that violates §2.3o looks like (REJECT)

- Ships a drop counter without seeding its rescue discriminator in the same
  change (the guard fails the build; do not weaken it to pass).
- Reads an absent CloudWatch series as a zero anywhere — in an alarm, a
  dashboard, a runbook or a report.
- Reports the 104,540 depth rows of 2026-08-28 as either lost or rescued. The
  data to decide does not exist for that session and never will; the fix makes
  the NEXT session answerable, not this one.
- Claims the tick path lost data on 2026-08-28. It did not: dropped equals
  spilled, and the WAL drop count is zero.

#### §2.3o-i — 2026-08-28, SAME DAY: two claims in §2.3o above are WRONG, and both were mine

Written hours after §2.3o, from three parallel adversarial investigations that
were commissioned to check it. Recorded as corrections rather than edits,
because in both cases the reasoning that produced the wrong claim is the
reusable part.

**CORRECTION 1 — "the aggregator refusal rate is now roughly three times
higher" is FALSE. It is not a regression; it is a first reading.**

§2.3o records `tv_aggregator_tick_refused_total` = 5,748,026 (7.0% of ingest)
and compares it to "2.41% measured yesterday". Those are **two different
metrics**. The 2.41% figure comes from this file's own COST NOTE of
2026-08-28, which states in the same breath that
`list-metrics --metric-name tv_aggregator_tick_refused_total` returned
`{"Metrics": []}` — the family had NEVER reached CloudWatch — and reports
2,008,916 as ticks hard-refused **on timestamp**, read from a log line. That
is one reason of a DIFFERENT counter (`tv_dhan_feed_ingest_refused_total`).

The family was EMF-selected in that same change, so **6.99% is its
first-ever CloudWatch reading — a baseline, not a jump.** The arithmetic
agrees: `untraded_timestamp` (825,783, measured 2026-08-26) plus
`out_of_band_timestamp` (2,008,916, measured 2026-08-27) is already 3.4% of
the prior session, above 2.41%, and both predate today.

The lesson is specific: **a first measurement is not a trend.** Comparing a
new series' opening value against a differently-scoped number from a log line
manufactures a regression out of nothing, and that is what §2.3o did.

**CORRECTION 2 — the feedback loop in §2.3o has a false leg. Spilling does
NOT meaningfully accelerate the disk fill.**

§2.3o says rows spill to disk "which writes MORE to the same disk — a positive
feedback loop". Measured: the tick spill for the whole session is
308,818 rows × ~140 B ≈ **43 MB**, against a 138 GB fill. Three orders of
magnitude apart. The rescue tier is not the problem; it is the part that
worked, cheaply.

**Where the 138 GB actually goes** (derived from the DDL row widths and the
module headers; the depth row count is Assumed at the 2026-08-24 measured
order):

| Writer | Bytes/session | Share |
|---|---:|---:|
| `market_depth` (1.53 e9 rows × 72 B) | ~110 GB | ~80% |
| 24 candle tables (112 B/row) | ~35–55 GB upper-bounded | — |
| `ticks` (82.25 M × 144 B) | ~11.8 GB | ~9% |
| raw frame WAL | bounded ~40 GB active / 50 GB archive | — |
| tick + depth spill | ~43 MB + capped | ~0.03% |

**Depth is 80% of the burn, one row per level per snapshot.** No complexity
change and no alarm touches it.

**Three structural findings from the same investigation, none of them fixed:**

1. **The archiver cannot win, by construction.** `retention_class` puts
   `market_depth` and `ticks` in classes whose floor is ONE DAY, and the SQL is
   `minTimestamp < dateadd('d', -1, now())` — so today's partitions are
   unreachable while today is being written. `pressure_config` only ever
   `min()`s windows DOWN and cannot go below that floor. The maximum a
   mid-session pressure episode can reclaim is yesterday's data, which the
   post-market daily leg already dropped. On any day whose predecessor was
   archived, a pressure episode reclaims **zero**, burns its passes and fires
   `STORAGE-GAP-05`. The floor is one session; the inflow is one session. The
   partitions are already `PARTITION BY HOUR`, so an hour-granular floor would
   turn "never wins" into "runs six times a session".
2. **There is no backpressure from disk pressure to the subscription set.**
   `ShedLevel::allows_ticks()` is `const { true }` — no shed level reduces
   ticks, and nothing reduces the subscribed universe. Both safety nets are
   FRACTIONAL (`SHED_INLINE_DEPTH_BELOW_FREE = 0.15`, `pressure_high_water_pct
   = 75`), i.e. 48 GB and 81 GB free on this volume. The session closed at
   **176 GB free — 55%** — so neither armed, and neither can arm for about
   another 0.9 of a session. Growing the disk moves both further away in GB at
   a constant burn rate: **runway measured in sessions is free ÷ 138 GB, and it
   is 1.3.** A fractional threshold on a growing disk is a threshold that
   quietly stops meaning anything.
3. **No per-table byte metric exists anywhere.** A scan for a QuestDB
   `diskSize`/partition-size gauge returns nothing, so every attribution above
   is derived rather than observed. Nobody can say from telemetry where the
   138 GB went.

**What a PR that violates §2.3o-i looks like (REJECT):** compares a metric's
first CloudWatch reading against a differently-scoped figure and calls the
difference a regression; describes the tick spill tier as a driver of disk
growth; raises the volume size as a fix for the burn without also making the
shed thresholds absolute (a bigger disk makes a fractional net arm later, not
sooner); or claims the pressure archiver protects a session while its floor
remains one day.

### §2.3p — 2026-09-02: the app process had no memory ceiling, and its own early warning could not reach the line it watched

**The verbatim operator authorization (2026-09-02, typed directly in-session —
preserve EXACTLY, typos included):**

> "go ahead and fix the remaining open findings dude okay?"

> "Once fixed finished and resolved merge and deploy it also dude okay?"

Given in DIRECT response to the Second Sweep Ledger, whose row for this item
read verbatim **"No memory ceiling on the app process … infra + $0.10/mo"** —
a list of fourteen open findings each carrying a cost or a decision. That is
the §28.2-shape general go-ahead selecting an enumerated list, and the $0.10
was on the row he approved. This dated section is the rule-file edit §3
demands before any new Dhan-scoped page, recorded BEFORE the terraform.

#### What was measured in source, not inferred

| Claim | Evidence |
|---|---|
| The unit set NO memory directive | `grep -n 'Memory\|OOMScore' deploy/systemd/tickvault.service` → **0 lines** before this change; only `LimitNOFILE` / `LimitNPROC` |
| QuestDB is ranked safer than the app under OOM | `deploy/docker/docker-compose.yml:196` `oom_score_adj: -500`; the app's cgroup carried the kernel default `0`, so the kernel would kill the **app first** |
| QuestDB's committed ceiling | `mem_limit: ${QDB_MEM_LIMIT:-12g}` + `shm_size: 512m` = **12.5 GiB** |
| Sidecar ceilings | `tv-alloy` `mem_limit: 384m` + `tv-loki` `mem_limit: 256m` ≈ **0.64 GiB** |
| What RESOURCE-02 compared against | `resource_monitor.rs::resolve_memory_ceiling`: cgroup `memory.max` first, `/proc/meminfo` `MemTotal` as fallback; with no directive the cgroup reads `max`, so the denominator was **~31.3 GiB** and its 80% line (~25 GiB) sat above anything the kernel tolerates with QuestDB resident |
| RESOURCE-02 reached a page | `LOG_SINK_ONLY_EXEMPT` in `error_code_alarm_coverage_guard.rs` listed it; `error-code-alarms.tf` had no entry — **log-sink-only** |
| Emit sites | two: `resource_monitor.rs` (the RSS-vs-ceiling arm) and `subsystem_memory.rs` (the sampler-died respawn arm); both are memory-observability failures, so a plain coded filter is correct |
| The unit has ONE copy | `user-data.sh.tftpl:243` is a plain `cp` from the repo checkout — not templated, so nothing can drift from the file in git |

**Why the kill order was backwards.** The app is the ONLY tick-capture path.
An upstream tick that arrives while it is dead is never resent — Dhan's feed
carries no sequence number and skips a slow consumer forward. QuestDB is
recoverable: a stalled or restarted database is absorbed by the tick and
depth spill tiers and re-ingested. Under host exhaustion the kernel picks the
largest unprotected RSS, which after QuestDB's `-500` was this process.

#### What is authorized

1. **`OOMScoreAdjust=-900` + `MemoryHigh=15G` on `deploy/systemd/tickvault.service`, and explicitly NO `MemoryMax=`.** `MemoryHigh` is a THROTTLE — past it the kernel reclaims aggressively and slows allocation. A `MemoryMax` would turn a spike into an OOM kill of the one process whose death loses ticks, which is the outcome the ranking exists to prevent. Arithmetic for 15G: host usable ~31.3 GiB − QuestDB 12.5 − sidecars 0.64 − OS/page-cache floor 2–4 = **~14.2–16.2 GiB** for the app; its measured envelope is 4.3–11.2 GB, so 15 GiB sits above the envelope and below exhaustion. AL2023 runs no swap, so "before swap" and "before OOM" are the same line. Rollback is a two-line drop-in recorded in the unit itself.

2. **ONE new alarm — family (5) gains a NINETEENTH signal:** `tv-<env>-errcode-resource-02`, a plain coded log-filter on `error-code-alarms.tf`, `eval 3 / dta 1 / period 300`, `ok_recovery = true` (the monitor re-evaluates every cycle and re-emits while RSS stays over the line, so an OK genuinely tracks recovery — the DH-901 shape, not the discrete proc-01 shape). `RESOURCE-02` leaves `LOG_SINK_ONLY_EXEMPT` in the same change, which that guard's stale-entry test requires. The Telegram phrase: *"The trading app's memory is close to its ceiling — it will be slowed, not killed, but check what is growing."*

#### ⚠ Honest limit (Rule 11)

The alarm pages on a line that, before this change, could not be reached. What
makes it reachable is the resolver preferring a REAL ceiling: until this
batch, `resolve_memory_ceiling` read `memory.max` → `MemTotal`, and
`MemoryHigh` writes `memory.high`, not `memory.max` — so with only this unit
change the resolver would STILL see `max` and fall back to ~31 GiB. **Another
agent is changing the resolver to prefer `memory.high` in the same batch**;
this row records the alarm and the unit half, and the two must land together
or the page keeps measuring against the whole machine. Until the first live
session on the new unit, "RESOURCE-02 fires at 12 GiB" is what the code must
do, not what the box has reported.

The throttle does not stop growth either. A queue that grows without bound
under `MemoryHigh` is a slowed process that still loses ticks upstream; the
alarm converts that from invisible to a page, and the operator's action is a
restart in the next quiet window, not a wait.

#### ⚠ Honest cost, and the budget position

One log-filter alarm ≈ **+$0.10/mo**, no new EMF name, no user-data byte.

§2.3n put a maximal month at **~$123.28** against the budget's automatic
`STOP_EC2_INSTANCES` line of **$117.00** (90% of the $130 `limit_amount`).
This takes it to **~$123.38 — about $6.38 above the line that switches the
trading box off** in a maximal month, and under $2 of room against the
operator's $125 hard cap (Quote 18). The live account is far below it (August
MTD $48.87, forecast $61.51, measured 2026-08-25), so nothing fires today.
§2.3n said the next addition "must come with a lever, not just a cost note".
**The lever is NOT taken here** — the already-approved Quote 10 Elastic IP
release (−$3.60/mo) and the `limit_amount` decision both remain the
operator's, and this row does not pretend a ten-cent alarm changed that. It
is stated rather than absorbed.

#### What a PR that violates §2.3p looks like (REJECT)

- Adds `MemoryMax=` to the unit (turns a spike into a kill of the only
  tick-capture process).
- Removes `OOMScoreAdjust=-900`, or sets it at or above QuestDB's `-500`
  (restores the backwards kill order).
- Ships the alarm without this dated row, or re-adds `RESOURCE-02` to
  `LOG_SINK_ONLY_EXEMPT` while the terraform entry stands.
- Gives the alarm `ok_recovery = false` on the strength of the proc-01
  precedent — this emitter repeats while the condition persists, so its OK
  is real.
- Claims the page fires at 15 GiB before the resolver reads `memory.high`.

---

### §2.3t — 2026-09-03: the candle-fold refusal rate is charted and unalarmed

**The verbatim operator demand (2026-09-03, typed directly in-session, repeated
FIVE times — preserve EXACTLY, typos included):**

> "see i want you ti fix and evrythgin resilveign evryhtignd due okay?"

Given each time in DIRECT response to a message whose open-items list named this
item and stated it needed his authorization: *"An alarm on the refusal rate — it
is charted but nothing pages you if it doubles. That one needs your say-so: this
repo requires a dated authorization from you before any new alert is added."*
That is the §28.2/§28.3 authorization shape this repository already accepts — a
general go-ahead answering an ENUMERATED ask selects the enumerated work.
Recorded HERE before the terraform, per the rule-file-first law.

#### What is unwatched

`tv_aggregator_tick_refused_total` is EMF-selected and on the dashboard, and
**no alarm reads it**. It counts ticks the candle fold would not place in a
bucket, across six reasons.

**It is NOT tick loss, and the alarm text must not imply it is.** The emitting
log line says so verbatim: *"The ROWS ARE STILL WRITTEN -- this is not tick
loss."* A refused tick is persisted; only its candle contribution is skipped.
What a rise means is that Dhan's timestamps are degrading — the vendor stamping
ticks for another trading day, or outside a plausible band.

#### ⚠ Why a RATIO and not a count

An absolute threshold on this counter is unusable and would have been the easy
wrong answer. The count scales with market activity: it is far higher in the
opening burst than at midday, so any fixed number either pages every morning or
is invisible at lunch. The alarm therefore uses metric math —
`100 * refused / ingested` — which is scale-invariant.

#### ⚠ Why 25%, stated as reasoning rather than a round number

MEASURED baselines from this repository's own record:

| Date | Refusal share of ingest |
|---|---|
| 2026-08-27 | 2.41% |
| 2026-08-28 | 7.0% |
| 2026-09-03 | ~8.5% (176,661 of 2,079,365 in one 10-min window) |

25% is ~3x the highest figure ever observed here. Below that the reading is
inside a range this system has already run at for a week without harm; above it,
a quarter of all ticks carry timestamps the fold rejects, which is a vendor feed
degrading rather than normal variance. A tighter threshold would page on an
ordinary busy open — the failure this file records repeatedly as the fastest way
to train an operator to ignore an alarm.

`treat_missing_data = notBreaching`: no ticks at all is not this alarm's
question, and `dhan-no-ticks-flowing` (§2.3b-i) already owns it. Division by a
zero ingest yields no datapoint, which that setting handles correctly.
`ok_actions = []` — a ratio falling back is the vendor recovering or the window
ageing out, neither of which is a repair anyone performed.

#### Honest cost

**Zero new EMF names** — both inputs are already selected and were read live from
CloudWatch today. **+1 alarm = $0.10/mo.** Against the ceiling as MEASURED on
2026-09-02: `limit_amount` **$150**, the 90% `STOP_EC2_INSTANCES` line
**$135.00**, September forecast **$114.01**. This sits ~$21 under the action
line. (Every cost note in §2.3j-§2.3p that reasons from a $130 ceiling is stale —
see the dated correction at the end of this file.)

#### ⚠ What this does NOT do

It does not reduce the refusal rate, and it does not recover a candle. It
converts a signal that is charted-and-unwatched into one that pages when it
triples. The refusals themselves originate at Dhan and no code here can fix a
vendor's timestamp.

#### What a PR that violates §2.3t looks like (REJECT)

- Alarms on the raw COUNT rather than the ratio (fires every market open).
- Lowers the threshold below the highest measured baseline without a new
  measurement to justify it.
- Describes the refusals as tick loss in the alarm text — the rows are written,
  and this file has already had to withdraw that claim once today.
- Gives it `ok_actions`.
- Adds a per-INSTRUMENT dimension (the §2.3 cardinality rule stands).


## ⚠ CORRECTED 2026-09-02 — every cost note above reasons from a $130 ceiling. The live limit is $150, and the arithmetic has been wrong in the ALARMING direction for eight days.

**No authorization is claimed or needed here.** This records a live
measurement and retires a dead constraint; it changes no alarm, adds no
metric, and spends no money.

**Read live from the account, 2026-09-02:**

| Reading | Value | Source |
|---|---|---|
| `limit_amount` | **$150.00** | `budgets describe-budgets` |
| 90% `STOP_EC2_INSTANCES` action line | **$135.00** | derived |
| Actual spend, month to date | **$2.77** | ActualSpend (2 days in) |
| AWS forecast, September | **$114.01** | ForecastedSpend |

**What the sections above say instead.** Fifteen separate statements in
this file reason from `$130` / a `$117.00` action line, and each new cost
note inherited the figure from the one before it rather than re-reading
the budget:

| Section | Claim | Against the real $135 line |
|---|---|---|
| §2.3j | "~$120.58 — about $3.58 above the line" | **$14.42 UNDER** |
| §2.3l | "~$122.88 … ~$5.88 past that line" | **$12.12 UNDER** |
| §2.3m | "~$120.78 — about $3.78 above" | **$14.22 UNDER** |
| §2.3n | "~$123.28 … under $2 of room" against the $125 cap | the cap is **$150** (Quote 19) |
| §2.3p | "~$123.38 … about $6.38 above" | **$11.62 UNDER** |

The ceiling moved to $150 on **2026-08-25** — the same day, and in the same
`daily-universe-scope-expansion-2026-05-27.md` Quote 19, that authorized
the EBS grow. The operator's words were *"even if we need to reach the max
150 usd also let su gfo ahead dude but ensure to achieve alwyas O(1)"*.
Every cost note written after that date still costed against $130.

**Why this is worth a correction rather than an edit-in-place.** These are
stale in the REASSURING direction's opposite — they overstate the danger —
and this file's own header warns that a partial or stale disclosure reads
exactly like a current one. §2.3n went further and set a policy from the
wrong number: *"the next addition of any size must come with a lever, not
just a cost note."* That policy was adopted against a margin that did not
exist. Real observability gaps have been left open on it — §2.3g's
`tv_wal_suspension_probe_failed_total`, §2.3d's headroom gauge, §2.3f's
`tv_dhan_feed_xverify_runs_total` — each costing about $0.30/mo against a
forecast that is **$21 below** the action line.

**This is the second constraint in this file to expire and keep being
quoted.** The first was the user-data byte budget: §2.3d-ii measured
"zero bytes free", the boot template was restructured three days later,
and §2.3d / §2.3f / §2.3g each went on citing the dead figure as a live
blocker until the 2026-08-26 note retired it. The pattern is identical and
so is the lesson that note recorded: **a measurement carries a date, and a
measurement quoted from a quote is not a measurement.** A budget limit is
one `budgets describe-budgets` call; a byte count is one guard run. Both
must be re-run at the moment of writing, not inherited from the section
above.

**Not claimed:** that any of the deferred metrics should now be shipped.
Each is still an operator decision with its own cost line — what changes
is only that "we cannot afford it, we are past the shutdown line" has
stopped being a true reason. The recorded per-section arithmetic is left
in place as the audit trail; this row is the correction to all of it.

### §2.3q — 2026-09-02: the deploy-provenance check had never been able to fire, and one daily rollup could fail in silence

**The verbatim operator authorization (2026-09-02, typed directly in-session — preserve EXACTLY, typos included):**

> "i ceallry told yo uto fix and resovlev evrytign dude okay?"

Given in DIRECT response to a message that named exactly these two items and
stated plainly that each needed his go: *"`SCOREBOARD-01` (a daily rollup flush
failure) is genuinely invisible — not in the alarmed code set, no counters in
that file. And the watchdog could be made to shout when it self-disables.
**Both need a dated operator quote in the rule file first** — that's this
repo's own law."* That is the §28.2/§28.3 authorization shape this repository
already accepts: a general go-ahead answering an ENUMERATED list selects the
enumerated work. Recorded HERE before the terraform, per the rule-file-first
law.

#### Finding 1 — a watchdog that runs, publishes nothing, and reads as healthy

`tv-<env>-binary-sha-stale` is the check that tells you the box is running old
code. Measured live against the account:

| Reading | Value |
|---|---|
| Alarm state | **OK**, `treat_missing_data = notBreaching` |
| `tv_binary_main_sha_mismatch` datapoints, 3 days | **0** |
| deploy-watchdog Lambda invocations, 3 days | **12** (3–5/day) |
| Consecutive fires logging *"mismatch metric skipped — a sha is unknown"* | **4 of 4** examined |

The producer runs and declines to produce. The alarm treats no-data as health.
So the two compose into a monitor that **has never been able to fire**, and
nothing anywhere said so.

**Root cause, and it is not a code defect:** `/tickvault/<env>/operator/github-token`
**does not exist** (`describe-parameters` under that path returns only
`control-secret`). Without it the Lambda cannot ask GitHub for main HEAD, so
`desired_sha` is None, so the mismatch value is None, so it skips. The BINARY
sha is fine — `/tickvault/prod/deploy/binary-git-sha` was written by
`deploy-aws.yml` the day before. Only the COMPARISON is dead.

**This is the class the §2.3f note already warned about one level up:** an
`Errors` alarm catches a Lambda that THROWS, and this one returns `Ok` having
done nothing. The 2026-08-25 `*-not-invoked` family closed "did it run"; this
closes **"did it produce"**, which is a different question and was open.

**Two fixes, and the operator owns the one that matters.** The alarm
(`tv-<env>-deploy-provenance-blind`) converts silence into a page. It does not
create the missing parameter — that needs a real GitHub token, which is an
operator action. Until that lands, this alarm will fire, and **that is the
correct outcome**: it is reporting a real, current blindness rather than
manufacturing calm.

#### Finding 2 — SCOREBOARD-01 was log-sink-only by accident

A sweep of every storage write path found `ws_connection_rollup.rs` is the one
file whose flush-failure arm pairs `error!` with **no counter at all**. And
`Scoreboard01AggregationDegraded` is `Severity::Medium`, so
`error_code_alarm_coverage_guard::every_high_or_critical_code_is_alarmed_or_explicitly_exempt`
never required it to be alarmed and it is not on the exempt list either. It
fell between the two rules rather than being decided.

A failed flush loses the ENTIRE per-connection day summary — the table you read
to answer "which connection misbehaved yesterday". The raw `ws_event_audit` and
`feed_episode_audit` rows it folds from are unaffected, so nothing is lost and
the day is re-rollable by hand; what is lost until then is the view.

**Why this is a safe page rather than noise:** the rollup runs ONCE per day
after close, so this can fire at most once a day and structurally cannot flap —
unlike `risk-gap-03`, whose 25 pages in one session are the noise case this
file records. `ok_recovery = false` because the rollup does not retry within
the day; an OK an hour later is the datapoint ageing out, never the summary
arriving.

#### ⚠ Honest cost

Two log-filter alarms on existing log groups ≈ **$0.20/mo**, plus one new
log-derived metric name (`tv_deploy_provenance_blind_total`, sparse — billed
only in hours it fires) ≈ **$0.30/mo**. **~$0.50/mo total**, no EMF selector
entry, no user-data byte.

Against the budget as MEASURED the same day — `limit_amount` **$150**, the 90%
`STOP_EC2_INSTANCES` line **$135**, September forecast **$114.01** — this sits
**$21 under** the action line. The per-section arithmetic in §2.3j–§2.3p that
costs against a $130 ceiling is stale; see the dated correction at the end of
this file.

#### ⚠ What this does NOT do (Rule 11)

- **It does not make the deploy check work.** It makes its failure visible. The
  missing parameter is still missing and the comparison is still dead until an
  operator places a token.
- **It does not stop a rollup failing.** It stops one failing quietly.
- **Neither alarm has ever fired**, so their wording and thresholds are
  unverified in practice. The provenance one is expected to fire on its first
  evaluation — by design, because the condition is real today.

#### What a PR that violates §2.3q looks like (REJECT)

- Rewords the emit-site message *"mismatch metric skipped — a sha is unknown"*
  without updating the term filter — the alarm matches that substring, so a
  reword silences it. The emit site carries a comment saying so.
- Lowers `deploy_provenance_blind`'s threshold below 3 (a single transient skip
  is not a blind watchdog) or its period below 86400 (the watchdog only fires
  2–3×/day, so a shorter window cannot see "every fire").
- Sets `treat_missing_data = "breaching"` on `deploy_provenance_blind` — this
  metric is emitted only on FAILURE, so no data genuinely means no skips, and
  breaching would page on every healthy weekend.
- Gives `scoreboard-01` `ok_recovery = true` (a once-daily emitter cannot
  recover by ageing out), or shortens its period below 86400.
- Reverts the emit site to `info!`, restoring the silence this section exists
  to end.
- Claims `binary-sha-stale` is trustworthy while `deploy-provenance-blind` is
  in ALARM — that is precisely the state in which it is not.

### §2.3r — 2026-09-02: four loss counters had emit sites and no route to CloudWatch at all

**The verbatim operator authorization (2026-09-02, typed directly in-session — preserve
EXACTLY, typos included):**

> "see build wire design integrate implement audit log vsialuise debug monitor logging capturing trackign montioring fix and resolve evrythign entirley dude see sicn eyou have access to aws isntance enitlrey even start stop also do evrythign whatevr is needed dude okay ocne evryhtign is enitlrey doen fix and reosleve na dmerge and dpeloy ti dude okay?"

> "whatevr is needed and recommended go ahead dude okay? i just need the workign finalsied solution dude okay?"

The second was given in DIRECT response to a reply that named this work and its
price. This dated row is the rule-file edit §3 demands before any new
Dhan-scoped page, recorded BEFORE the terraform.

#### The gap

A producer→route sweep found four counters with **real emit sites in
`crates/*/src`** and `emf=0 dash=0 alarmfiles=0` — no path to CloudWatch by any
route. They are not new counters that nobody wired; they are counters that
have been able to fire in production and reach nobody.

| Metric | What a non-zero value means |
|---|---|
| **`tv_tick_rescue_abandoned_total`** | the tick RESCUE thread did not finish within the shutdown budget — a payload counted as rescued may never have reached the spill file |
| **`tv_depth_rescue_abandoned_total`** | the same, on the writer carrying ~24× the row volume |
| `tv_wal_spill_shutdown_incomplete_total` | the frame-spill writer was abandoned at shutdown with frames queued — capture-at-receipt did not close |
| `tv_wal_replay_restore_failed_total` | a staged segment could not be moved back to the live directory, so this pass is held for a later replay |

**The first one is the one that matters, and its emit site says why in its own
words:** it fires exactly when `dropped == spilled` — the equality this
repository cites as proof that a session lost nothing — **stops being true.**
The proof had no alarm behind it.

#### Seeding, not just selecting

All four are **seeded with `increment(0)` at construction** in the same change.
This is not tidiness: the CloudWatch agent computes counter deltas and **drops
the first sample of a series it has never seen**, so an unseeded counter whose
first increment IS the event publishes nothing on the one day it matters. That
is the same first-sample rule that hid `tv_depth_rows_spilled_total` on
2026-08-28 (§2.3o) and made 104,540 depth rows permanently unclassifiable.
Pinned by `loss_series_seeding_guard.rs`, which already forbids seeding a drop
counter without its rescue discriminator.

#### ⚠ Honest cost — and this one crosses the automatic stop line

4 EMF names × $0.30 + 4 alarms × $0.10 = **+$1.60/mo**. But this change ships
alongside the Quote 20 EBS grow (+$18.24/mo), and the two must be costed
together because they land in the same PR:

| Basis | Figure |
|---|---|
| September forecast, read live 2026-09-02 | $114.01 |
| `limit_amount`, read live | $150.00 |
| 90% `STOP_EC2_INSTANCES` action line | **$135.00** |
| Forecast + EBS grow + this change | **$133.85** — $1.15 under |
| **Maximal-month basis** (§2.3n's ~$123.28 + $19.84) | **~$143.12 — $8.12 OVER** |

**The two bases disagree and the pessimistic one breaches.** That is stated
rather than resolved by picking the friendlier number: §2.3n's standing rule is
that *"the next addition of any size must come with a LEVER, not just a cost
note"*, and **this change does not carry one.** The lever exists and is already
approved — the Quote 10 Elastic IP release, −$3.60/mo — but its execution is
bundled with an instance recreate and is not taken here.

So the honest position is: **on the forecast basis this fits with $1.15 to
spare; on the maximal-month basis the automatic stop fires and switches the
trading box off.** An operator decision on the EIP release, or on
`limit_amount` (which Quote 19 caps at $150, already the live value, so a
ceiling edit cannot help), is now the blocking item on this surface — not a
future nicety.

#### ⚠ What this does NOT do (Rule 11)

Alarming a rescue-abandonment does not make the rescue finish. It converts the
one event that invalidates the loss proof from invisible into a page — that is
the entire claim. It does not shorten the shutdown budget, does not add a
retry, and does not recover the frames, which are gone when the WAL pair fires.

#### What a PR that violates §2.3r looks like (REJECT)

- Ships any of the four counters without its `increment(0)` seed (the agent's
  first-sample rule swallows the event).
- Gives any of the four `ok_actions` (the loss already happened).
- Uses a RATE threshold rather than `>= 1` — all four are zero on a healthy
  lane, so a rate threshold invents a baseline that does not exist.
- Market-hours-gates the two WAL alarms: WAL work runs at BOOT and at SHUTDOWN,
  outside the gate window, so gating them makes them structurally unable to
  fire on the paths they exist for.
- Adds a per-INSTRUMENT or per-SEGMENT dimension (the §2.3 cardinality rule
  stands).
- Adds the next EMF name or alarm without a LEVER, per §2.3n and the table
  above.

### §2.3s — 2026-09-02: all 27 coded-error alarms depend on ONE log file, and the guard for that class cannot see it

**The verbatim operator authorization (2026-09-02, typed directly in-session — preserve EXACTLY, typos included):**

> "do evryhtig dont tell me nay reason dud efix it bro okay?"

Given in DIRECT response to a report that named this gap, verified it three ways,
and said explicitly that it was being left unpatched as an operator decision
rather than a midnight edit. The operator overruled that and ordered the fix.
This dated row is the rule-file-first record, written BEFORE the terraform.

#### The gap, verified three ways

| # | Fact | How checked |
|---|---|---|
| 1 | The agent ships **two files into ONE log group**: `errors.jsonl.2*` (flat — `$.code`) and `app.2*` (nested — `$.fields.code`) | `deploy/aws/cloudwatch-agent.json` `collect_list`, 2 entries, same `log_group_name` |
| 2 | **All 27** metric filters on that group read `$.code`. **Zero** read `$.fields.code` | `describe-metric-filters` = 27; `grep -c 'fields\.code' deploy/aws/terraform/*.tf` = 0 |
| 3 | `app_log_ingestion_silent` watches `AWS/Logs IncomingLogEvents` dimensioned on the **LOG GROUP** | `log-retention.tf:97-102` |

So if the `errors.jsonl` glob stops matching, **27 coded-error alarms go
permanently silent** while `app.log` keeps the group full and the ingestion
alarm green. That is a false OK on the alerting path itself — the guard that
reports "your alarms died" is structurally blind to the only way they
realistically die.

It is not hypothetical. That alarm's OWN description names the incident class:
the 2026-07-06 `data/logs/machine/` reorg that left the agent tailing globs
which no longer matched. It even lists both globs — the alarm covers their
UNION, never each one.

#### What was NOT done, and why the cheap fixes are worse

- **Match both schemas in the 27 filters** — every error exists in both files,
  so every threshold silently doubles. Twenty-seven alarms mis-calibrated at
  once is worse than the gap.
- **Split into two log groups** — gives per-group `IncomingLogEvents` for each,
  and invalidates every runbook, saved query and triage step that names
  `/tickvault/<env>/app`.
- **Alarm on the flat count being zero** — a session with no errors is HEALTHY.
  That pages on good news, which this file records as the fastest way to train
  an operator to ignore an alarm.

#### What shipped

Two metric filters that count the SAME errors in each schema, and one
metric-math alarm on the **divergence only**:

```
IF(nested >= 5 AND flat < 1, 1, 0)
```

That is the exact failure signature and nothing else: the app is demonstrably
still emitting errors, and the file the alarms read is producing none. Either
count alone is meaningless — a quiet session is zero in both and must not page,
which is why `treat_missing_data = notBreaching`.

`nested >= 5` rather than `>= 1` deliberately: at a 5-minute period boundary the
two files can legitimately land one or two events in different windows. Five in
one schema and zero in the other is not a boundary artifact.

`ok_actions = []` — recovery means an operator repaired the agent or the glob. A
datapoint ageing out of the window is not that, and a green "recovered" page for
an aged-out datapoint is the Rule-11 false recovery this file records repeatedly.

#### ⚠ Honest cost

2 log-derived metric names ≈ **$0.60/mo** + 1 alarm ≈ **$0.10/mo** ⇒
**~$0.70/mo**. No EMF selector entry, no user-data byte.

Measured live the same day: `limit_amount` **$150**, the 90%
`STOP_EC2_INSTANCES` action line **$135.00**, September forecast **$114.01**.
This sits **~$21 under** the action line. The per-section arithmetic in
§2.3j–§2.3p that costs against a $130 ceiling is stale — see the dated
correction at the end of this file.

#### ⚠ What this does NOT do (Rule 11)

It does not stop the stream failing, and it does not make the 27 filters
schema-agnostic — they still read `$.code` only. It converts a silent,
total failure of the coded-error alerting path into a page. That is the
entire claim.

It also cannot fire if BOTH streams stop, because then `nested` is zero too.
That case is already owned by `app_log_ingestion_silent`, which is exactly the
alarm this one complements rather than replaces.

#### What a PR that violates §2.3s looks like (REJECT)

- Alarms on `tv_log_errors_flat_total` being zero on its own — pages on a quiet
  session.
- Drops the `nested >= 5` guard to `>= 1` without a measured boundary study.
- Adds `ok_actions` (an aged-out datapoint is not a repaired agent).
- Makes any of the 27 coded-error filters match both schemas — that
  double-counts every error and breaks all 27 thresholds at once.
- Removes this alarm on the grounds that `app_log_ingestion_silent` covers it:
  it does not, and the whole reason this section exists is that it cannot.

#### ⚠ The `FILL` residual, recorded rather than assumed away

The alarm's expression is `IF(nested >= 5 AND FILL(flat, 0) < 1, 1, 0)`, and
the `FILL` is the difference between an alarm and a decoration.

A log metric filter emits a datapoint ONLY when a matching line arrives. In
the exact failure this alarm exists for — `errors.jsonl` not reaching
CloudWatch — `flat` therefore has **no datapoints at all**, and CloudWatch
metric math drops every period where an input is missing. A bare `flat < 1`
would evaluate to nothing, produce no datapoint, fall through to
`treat_missing_data = notBreaching`, and stay green through the whole outage.
An alarm that is structurally blind in its own target case is worse than no
alarm, because it also reports that the case is covered.

`FILL(m, 0)` is AWS's documented tool for a metric that only reports when the
value is non-zero, which is precisely what a metric filter is, and `nested` is
deliberately left unfilled so it supplies the timestamp grid — in the failure
case it is the series that HAS data.

**What is NOT claimed:** that this has been observed firing. The construction
is right on the documented semantics, but no session in this repository has
yet produced the divergence, and CloudWatch's behaviour when an input series
is empty across an entire evaluation range is not something this repository
has measured. **The honest verification is a deliberate probe** — stop the
agent's `errors.jsonl` glob from matching on a session with live errors and
confirm the alarm goes red within two periods — or the first real occurrence.
Until one of those happens this is a well-reasoned detector, not a proven one,
and it must not be cited as proof that the coded-error path is now watched.

#### ⚠ CORRECTED 2026-09-02 (same day, hours later) — "all 27" is 25 of 27, and one of the survivors is an alarm this same session shipped

§2.3s above says "all 27 coded-error alarms read `$.code`" in four places, and
the terraform comment and the alarm description said it too. MEASURED against
the live account with `aws logs describe-metric-filters --log-group-name
/tickvault/prod/app`:

| Filter pattern | Count | Survives an `errors.jsonl` outage? |
|---|---:|---|
| reads `$.code` (flat) | **25** | no |
| bare term filter `"DH-906"` | 1 | yes — a term filter matches either schema |
| `$.fields.ready_at_ist_secs` (nested) | 1 | yes |
| **total on the log group** | **27** | |

So the number was quoted, not counted. The load-bearing half is unchanged and
is if anything sharper: **zero** filters read the nested schema for a CODED
error, so an `errors.jsonl` outage still blinds 25 of 27 and the divergence
alarm is still the only thing that would say so.

**Two things make this worth a dated correction rather than a silent edit.**

First, one of the two survivors is `tv-<env>-preopen-ready-secs` — an alarm
**§2.3e of this same file shipped hours earlier**, deliberately reading the
NESTED schema because that was the only route that cost no user-data byte.
So the session that wrote "all 27 read `$.code`" had itself created a filter
that does not, and did not notice. A count taken from memory of one's own work
is not a measurement.

**⚠ And that specific one is not merely a counting error — it means §2.3e's
alarm has a dependency §2.3e never states.** `tv-<env>-preopen-ready-secs`
reads `$.fields.ready_at_ist_secs`, which exists only in `app.log`. §2.3e
presents it as costing "no new EMF name, no user-data byte" and says nothing
about which of the two shipped files carries it. If the **app.log** glob is the
one that stops matching, that alarm goes silent — and the divergence alarm
above cannot report it, because the divergence alarm's own `nested` leg reads
the same file and would go to zero with it. The `flat < 1` condition would then
be false, so it stays green. **The 09:12 readiness deadline is therefore
watched by exactly one filter on the one stream this file's newest alarm cannot
see fail.** Recorded, not fixed: closing it means either a second filter on the
flat stream or an inverted divergence alarm, and both need their own dated
authorization and their own cost line.

Second, this is the second quoted-not-measured number in one evening — the
first was a CloudWatch alarm count read through an un-paginated
`--query 'length(MetricAlarms)'`, which truncates at 50 and reported 50 when
the real figure is 111. Both were published before being checked. The durable
rule this file keeps re-learning, now on an operator-facing alarm description:
**a count is a measurement, and a measurement quoted from one's own prose is
not one.** The terraform comment and the alarm description are corrected in
place because an operator triaging at 3am should read the true number; this
section is annotated rather than rewritten because the trail is the point.

### §2.3q addendum — 2026-09-02: the deploy-provenance check gets a source that needs no credential

§2.3q shipped `tv-<env>-deploy-provenance-blind` and closed with: *"It does not
create the missing parameter — that needs a real GitHub token, which is an
operator action."* That framing was right about the token and wrong about the
options: the comparison does not actually need GitHub, it needs **main HEAD**,
and main HEAD is obtainable without a credential this repository does not have.

The alarm has been in ALARM with actions enabled since 15:11 IST, correctly
reporting a real blindness. This closes it.

#### The design, and the trap that was avoided

The watchdog compares the on-box binary sha against main HEAD.
`/tickvault/<env>/operator/github-token` does not exist, so `desired_sha`
returns `None`, so `binary_mismatch_value` declines, so the metric has never
had a datapoint and `tv-<env>-binary-sha-stale` (`treat_missing_data =
notBreaching`) has read OK for its entire life.

**The obvious fix is wrong and was caught before it was built.** Writing the
mirror from `deploy-aws.yml` looks natural — it already writes
`binary-git-sha` there. But that workflow writes `GITHUB_SHA`, which **is**
main HEAD at deploy time, so the mirror would always equal `binary-git-sha`,
`binary_is_stale` would be permanently false, and the repair would have
produced a signal that can never go red: a false OK replacing an honest blind
spot, which is worse than what it replaced.

The mirror must advance when **main** advances, deploy or no deploy. The writer
is therefore `postmerge-catchup.yml`, which already runs every 30 minutes and
already resolves `repos/:repo/commits/main` for its own purposes.

| | writer | advances when |
|---|---|---|
| `/tickvault/prod/deploy/binary-git-sha` | `deploy-aws.yml`, after a VERIFIED swap | the box's binary changes |
| `/tickvault/prod/deploy/desired-git-sha` | **`postmerge-catchup.yml`, every 30 min** | **main changes** |

GitHub stays the PREFERRED source (`resolve_desired_sha` tries it first), so
placing a token later upgrades the check automatically with no further change.

#### ⚠ What this does NOT restore (Rule 11)

The watchdog OR-s two independent staleness signals. This repairs one of them.

- **`binary_stale`** (on-box binary vs main HEAD) — **restored.** The module's
  own comment calls this the GROUND TRUTH signal, because a green off-hours
  no-op skip run can never advance `binary-git-sha`. It is the more valuable
  of the two.
- **`github_stale`** (main HEAD vs the last successful `deploy-aws` run's
  head_sha) — **still dead without a token**, because `deployed_sha` also needs
  GitHub. Its own comment already records that it can be FOOLED by a skip run,
  so the surviving signal is the one worth having; but "the watchdog works
  again" would be an overstatement and is not claimed.

Detection latency is up to 30 minutes stale on the mirror plus the watchdog's
own schedule. The write is non-fatal in both directions: a failed mirror write
leaves the previous value and the next firing retries; an absent mirror leaves
the watchdog exactly as blind as it is today, and still saying so.

#### Cost

Zero new alarms, zero new metrics, zero user-data bytes. One SSM String
parameter (free tier) and one extra `PutParameter` per 30 minutes.

#### What a PR that violates this addendum looks like (REJECT)

- Moves the mirror write into `deploy-aws.yml` (or any deploy-time step) —
  that makes the signal permanently green, which is the trap above.
- Makes the mirror the PREFERRED source over GitHub, so a later token stops
  upgrading the check.
- Accepts `"unknown"` or a non-40-hex value as a sha from either source — the
  comparison would then manufacture a mismatch out of an absence.
- Makes the mirror write fatal to `postmerge-catchup.yml`, whose actual job is
  backfilling missing runs.
- Claims the deploy watchdog is fully restored: `github_stale` remains dead
  until an operator places `/tickvault/prod/operator/github-token`.

#### ⚠ 2026-09-02 (same evening) — VERIFIED LIVE, and it opens a false-positive class I did not anticipate

**Verified end-to-end**, not inferred from a step conclusion. The dispatched
`postmerge-catchup` run's own log:

```
{ "Version": 1, "Tier": "Standard" }
mirrored main HEAD f601e011... to /tickvault/prod/deploy/desired-git-sha
```

`Version: 1` means the parameter was CREATED. So the mirror exists, the
repaired Lambda is deployed (terraform-apply for `f601e011` succeeded
18:41 UTC), and `resolve_desired_sha` will return `("…", "ssm-mirror")` at
its next fire. `tv-prod-deploy-provenance-blind` was in ALARM all evening,
correctly — no watchdog run had yet cleared it.

**The consequence this addendum did NOT state, and should have.** Before the
mirror, `desired_sha` was ALWAYS `None` (the GitHub token does not exist), so
`binary_mismatch_value` returned `None`, `tv_binary_main_sha_mismatch` was
never published, and `tv-<env>-binary-sha-stale` sat permanently OK on
`treat_missing_data = notBreaching` — the dead monitor §2.3q was written to
expose. **Repairing the source makes that alarm live for the first time, and
`binary_is_stale` is a plain sha inequality with no notion of what the diff
touched.**

`deploy-aws.yml` is PATH-FILTERED (`crates/**`, `Cargo.toml`, …), so a
docs-only merge never deploys and main HEAD legitimately runs ahead of the
deployed binary. Measured tonight: main went to `57d03993` (a docs-only PR)
while the box runs `3002b3fb`. Once the next catchup mirrors `57d03993`,
every watchdog fire reports a mismatch that reflects **no operational
difference at all**.

**Why this is a slow bleed rather than an immediate page**, which is why it
is recorded rather than hot-fixed: the alarm is `statistic = "Minimum"`,
`period = 86400`, `evaluation_periods = 1`. It fires only when EVERY fire in
a 24-hour window reports a mismatch — so a docs merge followed by any code
deploy that day produces a `0` and the Minimum stays 0. It pages only after a
full day with a docs-only delta and no code deploy, e.g. a Friday docs merge
over a weekend.

**The fix, when someone takes it — NOT taken here.** Make the mirror advance
only for deploy-relevant HEADs, mirroring `deploy-aws.yml`'s own path filter,
so `desired-git-sha` means *"the sha the box SHOULD be running"* rather than
*"main HEAD"*. `postmerge-catchup.yml` already does exactly this shape of
commit-files path test for `terraform-apply`, so the precedent is in the same
file. That preserves every real signal — a FAILED code deploy still leaves
binary behind the mirror and still pages — while removing the docs-only case.

Not done tonight deliberately: it is a third change to a watchdog repaired
hours earlier, under time pressure, on an alarm that cannot fire for at least
24 hours. Recording it so the next session decides rather than rediscovers.

#### 2026-09-08 — the mirror now carries the newest DEPLOY-RELEVANT sha, closing the docs-only false mismatch

**No new authorization is claimed.** This is the fix the 2026-09-02 evening
note above named and deliberately did not take ("NOT taken here… Recording it
so the next session decides rather than rediscovers"). Nothing is added to
CloudWatch, nothing is spent.

**The defect, restated in one line:** `deploy-aws.yml` is path-filtered, so a
docs-only merge advances main HEAD without a deploy; a mirror of bare HEAD
therefore made `tv-<env>-binary-sha-stale` report a mismatch that reflected no
operational difference — a page after any Friday docs merge left over a
weekend.

**The fix (`postmerge-catchup.yml`, probe step):** the mirror value is now the
NEWEST commit on main that touched one of `deploy-aws.yml`'s own
`on.push.paths` — `crates/**`, `Cargo.toml`, `Cargo.lock`,
`deploy/systemd/**`, `deploy/docker/**`, `config/**`,
`deploy/aws/cloudwatch-agent.json`, `deploy/aws/prometheus.yaml`,
`.github/workflows/deploy-aws.yml` — resolved with one
`repos/:repo/commits?sha=main&path=<p>&per_page=1` call per path and the
newest committer date winning. That is exactly the shape the same workflow
already uses to decide whether `terraform-apply.yml` needs a dispatch
(`tf_touched`), so the precedent is in the same file. `desired-git-sha` now
means *"the sha the box SHOULD be running"*, which is the question the
watchdog asks.

**What survives, deliberately:** a FAILED code deploy still leaves
`binary-git-sha` behind the mirror and still pages — the mirror advances on
every code merge whether or not the deploy that followed it succeeded, which
is the whole value of the signal. Only the docs-only case stops manufacturing
a mismatch.

**Fail direction:** any API failure in the path walk falls back to bare HEAD
with a `::warning::`, i.e. to the pre-2026-09-08 behaviour — a possibly-false
mismatch, never a missed real one. The path list is a hand-kept copy of
`deploy-aws.yml`'s trigger; a path added there and not here means a change
of that class deploys without moving the mirror, so the watchdog would read
the box as UP TO DATE while it is one commit behind for that class only. That
is the honest limit, and it is stated at the site.

**What a PR that violates this note looks like (REJECT):** moves the mirror
write into `deploy-aws.yml` (permanently green — the trap the 2026-09-02
addendum records); drops the HEAD fallback so an API blip mirrors nothing;
or adds a trigger path to `deploy-aws.yml` without adding it to the walk.

## ⚠ MEASURED 2026-09-05 — the September forecast is $130.39 against an automatic shutdown at $135.00. Every cost note above is stale AGAIN, and this time in the dangerous direction.

**This section authorizes NOTHING.** It records a live reading and withdraws a
figure this file has been quoting for three days. No alarm is added, no metric
is selected, no money is spent by writing it down.

**Read live from the account, 2026-09-05** (`budgets describe-budgets`,
account 208384284948):

| Reading | Value |
|---|---:|
| `limit_amount` | **$150.00** |
| Automatic `STOP_EC2_INSTANCES` action line (90%) | **$135.00** |
| Second automatic action line (100%) | $150.00 |
| September actual, 5 days in | $22.01 |
| **September forecast** | **$130.39** |
| **Margin to the automatic shutdown of the trading box** | **$4.61** |

Both action thresholds re-confirmed in `budget.tf` (`action_threshold_value`
90 and 100, `PERCENTAGE`), so the $135.00 line is derived from the live limit,
not carried forward.

#### What moved, and why it matters more than the number

The dated correction above this one recorded a September forecast of
**$114.01** on 2026-09-02 and used it to retire the "we cannot afford it"
reason, correctly, at the time. **Three days later the forecast is $16.38
higher** — consistent with the Quote 22 grow to 600 GB (+$9.12/mo) and the
disk activity that followed it feeding into the projection.

So the correction that retired a stale-and-alarming figure has itself gone
stale in the **reassuring** direction, which is the worse one. A reader
trusting it today believes there is $21 of room and would add alarms freely;
there is $4.61, and the thing on the other side of it is an AUTOMATIC stop of
the production trading box mid-month.

**This is the third time a constraint in this file has expired while still
being quoted** — after the user-data byte budget (measured "zero free",
restructured three days later, quoted as a live blocker four times) and the
$130 ceiling (raised to $150 on 2026-08-25, costed against $130 in fifteen
statements). The lesson the 2026-09-02 note wrote down is now demonstrated on
that note itself: **a measurement carries a date, and a measurement quoted
from a quote is not a measurement.** A budget limit is one
`budgets describe-budgets` call. Re-run it at the moment of writing.

#### The consequence for §2.3n's standing rule

§2.3n requires that "the next addition of any size must come with a LEVER, not
just a cost note." At $4.61 of margin that rule is now binding in practice
rather than in principle: five alarms at ~$0.10/mo each would consume roughly
11% of the remaining room before the box switches itself off.

The levers are unchanged and **none is an executor's to take**:

| Lever | Save | Why it is not taken here |
|---|---:|---|
| Release the Elastic IP (Quote 10, approved in principle 2026-07-19) | ~$3.60/mo | Execution is bundled with an instance recreate — an operator action on the live trading box |
| Raise `limit_amount` | — | Quote 19 caps it at $150 and it is already there; going above needs a fresh dated quote |
| Trim CloudWatch alarms | varies | Each has its own dated authorization; removing one is a page the operator chose to have |
| Cut Cost Explorer polling | ~$2.38/mo | Verified minimal 2026-08-22 (~198 requests/mo, in-window only); cutting it removes the in-session spend guard |

#### ⚠ And the standing caveat that makes the $135 line uncertain in BOTH directions

`budgets:DescribeBudgetActionsForBudget` has returned `AccessDenied` for
`user/claude-code-agent` on every attempt since 2026-08-08, and the last
successful read (2026-07-31) found BOTH `STOP_EC2_INSTANCES` actions in
`EXECUTION_FAILURE`. So whether the $135 line throws at all is **Unknown**,
and neither answer is comfortable: if the actions are broken the box bills
past the cap unchecked, and if they were repaired the box stops mid-September.
`tv_hard_stop_guard` — this repository's own hourly guard — enforces the
ceiling independently and IS verifiable, so the ceiling is not arithmetic
about nothing; but the native action's state is a one-IAM-statement read that
nobody has been able to perform for four weeks.

#### What a PR that violates this section looks like (REJECT)

- Quotes the $114.01 forecast, or any figure above, without re-running
  `budgets describe-budgets` at the moment of writing.
- Adds an EMF name or an alarm while the live forecast is within ~$5 of the
  automatic action line, without a lever taken in the same change.
- Reads this section as authorization to raise `limit_amount` — it is not, and
  Quote 19 caps it at $150.

### §2.3u — 2026-09-05: the one gauge that predicts every loss we can actually control was watched by nobody

**The verbatim operator authorization (2026-09-05, typed directly in-session):**

> "go ahead with 1, 2 and 3 dude"

Given in DIRECT response to a message that named exactly three items with their
costs, of which the third read verbatim: *"**Alarm the ring-backlog gauge** —
already measured, already charted, watched by nobody. The one signal that
predicts every loss we can control. ~₹9/month."* That is the §28.2/§28.3
authorization shape this repository already accepts — a general go-ahead
answering an ENUMERATED ask selects the enumerated work. Recorded HERE before
the terraform, per the rule-file-first law.

#### The gap

`tv_dhan_feed_ring_dwell_max_ms` is the worst time any frame waited in the
frame ring before the fold picked it up. It is **emitted** (`dhan_feed_stack.rs`
`RING_DWELL_MAX_MS_GAUGE`), **EMF-selected** (`cloudwatch-agent.json`), and
**charted** (`dashboard.tf:530`, `stat = "Maximum"`). No alarm reads it.

That makes it the most valuable unwatched signal in the lane, because of what
it measures: not a failure that has already happened, but the **approach** to
one. Every loss mechanism on our side of the socket — a stalled ILP flush, a
saturated disk, a fold falling behind a burst — shows up here first, as rising
dwell, before it shows up anywhere else as an actual drop.

#### The threshold, and why there is no clean band

Three numbers bound the choice, and two of them overlap:

| Quantity | Value | Source |
|---|---:|---|
| Normal dwell | milliseconds | the fold is a fixed-offset decode |
| Inline depth ILP flush ceiling | **5,000 ms** | `request_timeout` on the blocking flush |
| Ring capacity at the 5,000/sec envelope | ~13,100 ms | `FRAME_RING_CAPACITY` 65,536 |
| Ring capacity at the 12,500/sec **open burst** | **~5,200 ms** | same, at 12,500 fps |

So at the open, the ring overflows at ~5.2 s — and a *known, bounded, legitimate*
pause reaches 5.0 s. There is no gap between "normal" and "dangerous" to put a
threshold in.

**2,000 ms** is therefore chosen as an EARLY WARNING, deliberately below both:
far above normal, and comfortably before either the flush ceiling or the
open-burst overflow point. If the inline flush routinely exceeds 2 s that is
itself the finding — it is a known open item, and an alarm reporting it is
reporting a real actionable condition, not noise.

**This alarm's job is to fire BEFORE `ws_ring_full`**, which is already alarmed.
A dwell alarm that fired at the same time as the overflow alarm would be a
second page for one event, which this file's own §2.3i rejects.

`evaluation_periods = 2` over 300 s: the gauge is a per-window maximum that
**resets after each publish** (deliberate — a sticky max reads alarming forever
after one stall), so a single spike in one window is not a page; the condition
recurring in two consecutive windows is.

`treat_missing_data = notBreaching` and **ungated**: the gauge publishes only
while the drain runs, and the box is stopped overnight, so no-data is the
normal off-hours state. The dark-lane case is already owned by
`dhan-no-ticks-flowing` (§2.3b-i) — a second alarm on the same absence would
page twice for one outage.

`ok_actions` ARE enabled here, unlike the §2.3g gauges. The difference is real:
those recover only when an operator frees disk or the datapoint ages out,
whereas a falling dwell is self-evidently the drain catching up — a genuine
recovery worth telling.

#### ⚠ Honest cost, and §2.3n's lever rule is NOT satisfied

**+1 alarm ≈ $0.10/mo.** No new EMF name (already selected), no user-data byte.

Read from the repository's own dated **2026-09-05** measurement: `limit_amount`
**$150**, the 90% `STOP_EC2_INSTANCES` action line **$135.00**, September
forecast **$130.39** — margin **$4.61**.

§2.3n set a standing rule that *"the next addition of any size must come with a
LEVER, not just a cost note."* **This change does not carry one**, and that is
stated rather than absorbed: the operator authorized the spend knowing the
figure, but the levers remain untaken — the already-approved Quote 10 Elastic IP
release (−$3.60/mo, execution bundled with an instance recreate) and the
`limit_amount` decision, which Quote 19 caps at $150, already the live value.
$0.10 against $4.61 fits; the *rule* still says bring a lever, and no lever was
brought.

#### ⚠ What this does NOT do (Rule 11)

An alarm on ring dwell does not make the fold faster, and it cannot see the
loss that matters most: a **read-task** stall is structurally invisible to it,
because dwell measures the queue BETWEEN the reader and the fold. If the reader
itself stops polling — the vendor-skip mechanism — frames never enter the ring
and dwell stays flat. This alarm covers the half of the lane after the ring,
which is the half we can control; the half before it remains undetectable.

#### What a PR that violates §2.3u looks like (REJECT)

- Raises the threshold above the 5,000 ms inline-flush ceiling — that makes the
  alarm fire only after the ring has already overflowed at the open, i.e. after
  `ws_ring_full` has paged, which is a duplicate page and not an early warning.
- Market-hours-gates it: the gauge is absent off-hours by construction, so a
  gate adds a Lambda dependency and buys nothing.
- Sets `treat_missing_data = "breaching"` — pages every night and weekend.
- Adds a per-CONNECTION or per-INSTRUMENT dimension (the §2.3 cardinality rule
  stands).
- Presents it as detection of upstream tick loss. It is not, and cannot be.

#### §2.3u addendum — 2026-09-24: the alarm could see about one second in every sixty

**The verbatim operator demand (2026-09-24, typed directly in-session — preserve
EXACTLY, typos included):**

> "i dont want any agps ir any issues dude can you coevr all tehse dude okay?Always achieve O(1) everywhere."

Given in direct response to the Feed Watchtower report. **No new alarm, no
threshold change.** This records a sensitivity fix to the alarm above and one
unalarmed gauge beside it, per the rule-file-first law.

**The defect, verified in source.** `take_ring_dwell_max_ms` does `swap(0)` on
every publish, and `publish_fold_depth` runs on the 500 ms flush timer
(`FLUSH_INTERVAL_MILLIS`) and every 1,024 frames. The CloudWatch agent scrapes
once a minute (`metrics_collection_interval: 60`, `scrape_interval: 60s`). So
each scrape saw only the maximum of the LAST publish window — at most ~500 ms
of the 60 s. A 3-second stall that ended 10 seconds before the scrape was
reset away before anyone read it. The alarm above could only fire if a stall
happened to straddle a scrape. The "23.7 ms worst ring wait" reported on
2026-09-24 was that sample, not the day's worst.

**The fix — a completed-window peak hold.** The published value is now the
maximum over the last COMPLETED 60-second window (the first window publishes
its in-progress maximum). The window length equals the agent interval, so each
minute's peak is read about once and never counted into two alarm periods. At
most ~60 s of added latency, against an alarm that already needs 2 × 300 s.
Per publish: two atomic loads, one compare, one store — O(1), no allocation,
single writer (the drain task).

**`tv_dhan_ws_lag_max_ms` ships UNALARMED** beside it, through the same peak
hold: the worst `receipt − last-trade` delay of any NEW trade in the window
(repeats and WAL replays excluded). Cost and the not-claimed list are in
`aws-budget.md` "COST NOTE 2026-09-24". No alarm because §2.3n's lever rule is
not satisfied.

**⚠ Honest consequence.** The ring-dwell alarm will now see stalls it was blind
to. If it starts paging where it never did, that is the alarm working — the
threshold (2,000 ms, 2 × 300 s, `Maximum`) is unchanged.

**What a PR that violates this addendum looks like (REJECT):** restores a
reset-on-read publish without the peak hold; sets the window to anything but
the agent's collection interval; adds an alarm on `tv_dhan_ws_lag_max_ms`
without a lever; records a replayed or repeated tick into the lag maximum.

## ⚠ CORRECTED 2026-09-06 — the budget kill-switch is ARMED AND HEALTHY. Fifteen statements across three rule files say it may be broken, and the read they call impossible now works.

**This section authorizes NOTHING.** It records a live measurement and retires a
standing flag that has been carried, unchecked, since 2026-07-31.

### What the rule files say

`daily-universe-scope-expansion-2026-05-27.md` (10 occurrences), `aws-budget.md`
(4) and this file (1) all carry a variant of: *both `STOP_EC2_INSTANCES` budget
actions were last seen in `EXECUTION_FAILURE`, the read is `AccessDenied` for
`user/claude-code-agent`, so whether the kill switch fires at all is Unknown.*
Quotes 13, 17, 18 and 19 each repeat it. It was re-tested and still blocked on
**2026-08-08**, **2026-08-22** and **2026-08-25**.

### What is live TODAY (read 2026-09-06, `describe-budget-actions-for-budget`)

| | Live value |
|---|---|
| The read itself | **SUCCEEDS** — no longer `AccessDenied`. The IAM gap closed at some point and nobody re-checked. |
| Action 1 | threshold **90%**, `AUTOMATIC`, status **`STANDBY`** |
| Action 2 | threshold **100%**, `AUTOMATIC`, status **`STANDBY`** |
| Target | `i-0c3fe906dad5492fc` — the live prod box |
| Region | `ap-south-1` |

`STANDBY` is the healthy armed state. **The switch fires.**

### ⚠ A discrepancy I nearly reported as a finding, and did not, because I looked one level deeper

The API returns `ActionType: RUN_SSM_DOCUMENTS`, while **52** occurrences across
the rules say `STOP_EC2_INSTANCES`. That looks like a documentation error and is
NOT one: `terraform/budget.tf:364` sets `action_type = "RUN_SSM_DOCUMENTS"` and
`:376` sets `action_sub_type = "STOP_EC2_INSTANCES"`. The sub-type is the
behaviour. **The rules' shorthand is correct in substance** and must not be
"fixed". Recorded because a one-level-shallow read of the same API call would
have manufactured a 52-site false finding.

### Why the stale flag is dangerous rather than merely untidy

It is stale in the direction that produces complacency. A reader who believes the
switch is broken sees a forecast above the action line and reasonably concludes
nothing will happen. The opposite is true, and the margin is negative:

| Reading, live 2026-09-06 | Value |
|---|---|
| `limit_amount` | $150.00 |
| 90% automatic action line | **$135.00** |
| September actual, 6 days in | $28.43 |
| **September forecast** | **$142.24** |
| **Margin** | **-$7.24 — the box gets stopped mid-month** |

### Where the money actually goes (MEASURED by USAGE TYPE, Cost Explorer, Sep 1-6)

⚠ An earlier draft of this section had EC2 compute and EBS SWAPPED. AWS bills EBS
under the service name **"EC2 - Other"**, not under "Elastic Compute Cloud -
Compute", and a first pass read the two lines the wrong way round. Corrected here
before it landed, by re-querying grouped on USAGE_TYPE rather than SERVICE — which
is the only grouping that names the components unambiguously:

| Usage type (ap-south-1) | 6-day | note |
|---|---:|---|
| `EBS:VolumeUsage.gp3` | **$7.23** | 600 GB storage |
| `EBS:VolumeP-IOPS.gp3` | **$2.78** | the 3,000 IOPS above baseline |
| `EBS:VolumeP-Throughput.gp3` | **$2.78** | the 375 MiB/s above baseline |
| `DataTransfer-Regional-Bytes` | $1.25 | ~$6.2/mo — not trivial, previously unnoticed |
| `EBS:SnapshotUsage` | $0.24 | |
| **EC2 - Other, total** | **$14.29** | |
| Elastic Compute Cloud - **Compute** | $6.71 | the instance itself |
| Tax | $4.33 | |
| CloudWatch | $1.59 | |
| VPC (the Elastic IP) | $0.60 | |
| AWS Cost Explorer (the hourly spend guard's own polling) | $0.50 | ~$2.5/mo, matching the recorded ~$2.38 |
| KMS · S3 · Secrets · SSM | $0.40 combined | |

**The conclusion survives the correction and is now measured rather than assumed:
EBS is the single largest cost, and the Elastic IP is not.** EBS components total
**$12.79 of the $28.43 six-day spend — 45% of the entire bill.**

The per-unit rates DERIVED from those actuals (ap-south-1, not the us-east-1
figures an earlier draft used from memory):

```
storage      = $0.0912 per GB-month     (remembered rate was correct)
prov. IOPS   = $0.0057 per IOPS-month   (remembered $0.005 — 14% low)
prov. thrpt  = $0.0456 per MiBps-month  (remembered $0.040 — 12% low)
```

Scaling the observed six days to a full month at the CURRENT configuration
(`vol-0c6ab6e593e39d8c8`, 600 GB gp3, 6000 IOPS, 500 MiB/s — `describe-volumes`,
same day) gives **EBS = $88.92/month**, about **66% of the $135.00 action line before
a single hour of compute**. It also explains the $130.39 -> $142.24 forecast jump
in one day: the Quote 22 grow to 600 GB landed 2026-09-05.

The already-approved Quote 10 Elastic IP release is **$3.60/mo** — measured at
$0.60 per 6 days, so that recorded figure is correct — and it does **not** close a
$7.24 gap on its own. Whoever takes a lever should know that before spending an
instance recreate on it.

### NOT recommended here, and the reason is on the record

Reverting the Quote 17 IOPS/throughput provisioning would save **$30.00/mo** and
close the gap outright. It is **not** recommended: Quotes 19 and 20 both refused
it on measured evidence (peaks of 1,168 of 6,000 IOPS and 107 of 500 MiB/s), and
the operator's standing mandate is no tick loss irrespective of cost. Those
measurements predate the 2026-08-28 depth offload, so they may now understate the
headroom — but re-deciding that is an operator call with a tick-loss consequence,
not an executor's, and it is recorded as an option rather than taken.

### The reusable rule, now demonstrated on itself for the fourth time

A constraint quoted from a quote is not a measurement. This repository has now
carried four: the user-data byte budget (freed, cited as blocking four times), the
$130 ceiling (raised to $150, costed against for fifteen statements), the
September forecast (stale within a day), and this one — a capability recorded as
permanently denied that had quietly started working. Every one of the four is a
single command. **Re-run it at the moment of writing.**

```
aws budgets describe-budgets --account-id 208384284948
aws budgets describe-budget-actions-for-budget --account-id 208384284948 --budget-name tv-prod-monthly-budget-v2
aws ec2 describe-volumes --filters Name=attachment.instance-id,Values=<instance>
```

### ⚠ $135 is a BLIP. $150 is the CLIFF. They are different mechanisms and only one loses the month.

Every cost note in this repository treats the 90% line as *the* consequence.
That framing is wrong, and the difference decides how urgent this is. Verified in
`budget.tf` and `budget-guards.tf`, cross-checked against the live EventBridge
rules:

| | **$135.00** (90%, AWS budget action) | **$150.00** (the repo's own `hard_stop_guard`) |
|---|---|---|
| Mechanism | AWS Budgets `RUN_SSM_DOCUMENTS` / `STOP_EC2_INSTANCES` | our hourly Lambda, `BUDGET_KILL_USD = "150"` (`budget-guards.tf:262`) |
| What it does | stops the instance | stops the instance **AND calls `events:DisableRule` on `tv-prod-daily-start`** |
| Next morning | **the box comes back** — `tv-prod-daily-start` `cron(0 3 ? * MON-FRI)` is ENABLED, and `start-watchdog-ping`/`-check` call `start_instances` as self-heal | **the box does NOT come back.** The start rule is disabled until an operator re-enables it |
| Cost of a fire | the remainder of one session (CE refresh lags ~8-12 h, so a mid-session stop is possible but not certain) | **every remaining trading day of the month** |

**So the deadline that matters is $150, not $135.** Crossing $135 costs part of a
day and self-heals; crossing $150 ends the month unless a human intervenes.

### The forecast is not naive, and it may be LOW

AWS's $142.24 already discounts weekends — a naive linear extrapolation of the
Sep 1-5 daily series (8.784, 4.791, 5.151, 6.098, 3.586) would give ~$170.

Modelled independently from the real shape (Sep 1 was a Monday: 22 weekdays,
8 weekend days; the volume reached 600 GB on Sep 5; weekend ~$4.25/day since EBS
and the EIP bill while the box is stopped; weekday ~$6.00/day):

```
28.41 already spent + 17 x 6.00 + 8 x 4.25  =  ~$164 for September
```

August closed at **$85.33** on a 300-500 GB volume, so the jump is real and is
mostly the disk growing 300 -> 500 -> 600 GB within one month.

At ~$164: **$135 lands around Sep 25** (a blip) and **$150 around Sep 28** (the
cliff, ~2 trading days lost). At AWS's more conservative $142.24 the cliff is not
reached at all. Both are projections; the honest statement is that the cliff is
*plausible this month and not certain*, and that it is the one worth acting on.

### The levers, priced against the real gap

To keep September under $150 from a ~$164 projection, ~$14 must come out — or
~$1 against AWS's own $142.24 forecast.

| Lever | Saves | Status |
|---|---:|---|
| Revert Quote 17 IOPS+throughput (6000->3000, 500->125 MiB/s) | **$34.20/mo** | Quotes 19/20 refused it on measured 19%/21% utilisation. Closes the gap alone. Operator call with a tick-loss consequence. |
| Release the Elastic IP (Quote 10, approved in principle) | $3.60/mo | needs an instance recreate; does NOT close a $14 gap alone |
| Shrink the volume | — | **IMPOSSIBLE**: gp3 never shrinks. Only a terminate-and-recreate. |
| Raise `limit_amount` | — | Quote 19 caps it at $150, already the live value |

Recorded, not taken. Every one is the operator's.

### §2.3v — 2026-09-08: fourteen alerts in fifty minutes, nine of them saying "nothing is lost"

**The operator's report (2026-09-08, a Telegram screenshot, verbatim):**

> "Then what the fuck is this issues bro"

Not a request for a new alert. A complaint that the existing ones are unreadable. This
section RETIRES noise; §3 governs ADDING pages, so no new authorization is claimed — but
an alerting-behaviour change gets a dated row either way, because the next reader needs
to know why a message they used to see as red now arrives amber.

#### What the operator actually received, 08:32–09:21 IST

Fourteen alerts. **Nine contained the words "nothing is lost" / "they are replayed" /
"check it before assuming loss" in their own bodies.** Three were the SAME message
re-sent at 08:34, 09:04 and 09:21. Every single one rendered as a red 🆘.

The measured truth for that session, read from CloudWatch the same morning:

| counter | value | meaning |
|---|---:|---|
| `tv_ticks_dropped_total` | 5,287 | flushes that failed |
| `tv_ticks_spilled_total` | **5,287** | **every one rescued — identical, which is the proof** |
| `tv_depth_rows_dropped_total` | 298,920 | depth flushes that failed |
| `tv_depth_rows_spilled_total` | **298,920** | **every one rescued** |
| `tv_dhan_ws_wal_dropped_total` | 0 | the durable floor held |
| `tv_dhan_ws_park_total` | 0 | no socket parked |
| `tv_questdb_wal_suspended_tables` | 0 | no table suspended |

**Nothing was lost.** The one alert that mattered — the contract universe failing at
09:13 — sat ELEVENTH of fourteen, wearing the same emoji as the nine that said nothing
was wrong.

#### The defect: declared severity never reached the phone

`telegram_webhook.rs::severity_emoji` returned `🆘` for `state == "ALARM"`,
unconditionally. The `Severity` declared in `error_code.rs` was never consulted.
`HOT-PATH-02` is declared **`Severity::Low`** and arrived looking identical to a
Critical.

**FIXED** by `DEGRADE_NOT_EMERGENCY` — an explicit, four-entry list of alarms whose
CONDITION is a self-healing degrade, which now render `⚠️`:

| alarm fragment | why it is a degrade |
|---|---|
| `errcode-hot-path-02` | rows a failed flush rescued to spill; declared `Low` |
| `ticks-spilling` | the tick spill tier engaging; `dropped == spilled` is the proof it worked |
| `errcode-ws-spill-02` | one code covers "dropped" AND "deferred to replay", so it cannot honestly claim loss |
| `aggregator-refusal-rate-high` | the ROWS ARE WRITTEN; only the per-minute candle is skipped |

**FAIL-LOUD BY DEFAULT.** An alarm not named stays `🆘`. The downgrade applies only in
the `ALARM` state, and only to conditions whose own text says nothing is lost. The
ordering is the safety property and is bite-proven: moving the check below the emergency
return makes it unreachable and fails the build.

#### The pre-open false pager, fixed separately

`aggregator-refusal-rate-high` fired at 09:07 with *"more than a quarter of prices arrive
with a bad time stamp — normal is under 10%"*. Its period is 300 s with
`evaluation_periods = 2`, so the windows it judged span roughly **08:57–09:07 — entirely
before the bell**.

Its numerator `tv_aggregator_tick_refused_total` folds **six** `reason` labels into one
summed series, and three of them — `untraded_sentinel`, `untraded_timestamp`,
`stale_trading_day` — are the *"this instrument has not traded today"* population, which
before the open is nearly every option strike in the universe. The 25% threshold was
calibrated against SESSION-scale figures (2.41% on 2026-08-27, 7.0% on 2026-08-28), never
against a pre-open window. **It was measuring a quiet market and reporting a vendor
regression.**

**FIXED** by adding it to the market-hours gate's `ALARM_NAMES`, which now arms **12**
alarms. Cost: zero.

**What the gate does NOT fix, stated so it is not mistaken for fixed:** in-session the
ratio still folds benign reasons into a defect threshold, so a genuine timestamp
regression and a quiet market remain indistinguishable by this alarm alone. Splitting the
reasons apart needs a new EMF name — ~$0.30/mo against a September forecast of $142.24
and an automatic `STOP_EC2_INSTANCES` line at $135.00 — so it needs an operator lever,
not a cost note. The per-reason split lives only in the 30-second `AGGREGATOR-DROP-01`
log line.

#### Two alerts that were CONSEQUENCES, not independent faults

- **09:13, "could not work out today's contract list"** — the real one. Root-caused the
  same day: the contract selector asked QuestDB for spot prices while its WAL apply lag
  ran 11,503 → 27,089, so it was blind for thirty minutes after the open while the
  process held every price in RAM. Fixed by `SpotPriceStore`.
- **09:21, "the order-book tracker has stopped following the market"** — depth steering
  never started, because `spawn_depth_rebalance` is called only inside the
  `contracts_done && depth_done` branch. With contracts unresolved until 09:45 that
  branch never ran, the heartbeat gauge published nothing, and
  `treat_missing_data = "breaching"` turned that absence into an ALARM. **One fault, two
  pages.** The same fix addresses both.

#### Also corrected: a stale count on the surface an operator reads at 3am

`market_hours_gate_failed`'s `alarm_description` said *"the ONLY path that arms the 3
gated alarms"* and named three by hand. The list had grown to twelve. It now names the
count and points at `ALARM_NAMES` as the authoritative list, because a hand-copied count
in a triage message is a claim that goes stale silently — this one was wrong by 4×.

#### What a PR that violates §2.3v looks like (REJECT)

- Adds an alarm to `DEGRADE_NOT_EMERGENCY` whose condition can lose data. The list is for
  conditions whose own text says nothing is lost, not for alarms that are inconvenient.
- Moves the degrade check below the emergency return, or applies it outside the `ALARM`
  state (both bite-proven; both silently restore the flood).
- Removes `aggregator-refusal-rate-high` from the market-hours gate without splitting the
  benign reasons out of its numerator first.
- Re-adds a hand-copied alarm count to any `alarm_description`.
- Reads "nothing was lost on 2026-09-08" as "the loss counters were zero". They were
  5,287 and 298,920; what makes it a clean session is that each EQUALS its rescue
  counter.

### §2.3v — 2026-09-08: the RAM spot store's capacity refusal is LOG-ONLY by design, and the WS-GAP-03 page cannot hear it

**This section authorizes NOTHING and adds no page.** It records a new
`WS-GAP-03` emit site so the next reader does not mistake it for a gap in the
alert set.

`crates/app/src/spot_price_store.rs` refuses a NEW instrument past
`MAX_TRACKED_INSTRUMENTS` (25,000) with `error!(code = "WS-GAP-03",
source = "spot_price_store_full")`, throttled to powers of two so a storm of
refusals cannot flood the sink. The only `WS-GAP-03` CloudWatch filter is
§2.3d-i's THREE-condition pattern, scoped to `$.source =
"fell_back_to_indices"`, so this new source is **structurally invisible to
it** — which is correct: `WS-GAP-03` has ~50 emit sites and a bare-code filter
is the RISK-GAP-03 noise trap this file records. The refusal is COUNTED
(`tv_spot_price_store_refused_total`) and the count is what an operator reads.

**Why it earns no page today:** the live universe is ~869 spot instruments
against a 25,000 cap; reaching the cap means the universe grew ~29× first,
which pages through `dhan-contract-universe-failed` and the collapse alarm
long before this store fills. A page here would be a fourth pager for a
condition three others already report. If the cap is ever lowered toward the
live count, this row is the one that says the refusal needs its own filter —
on `$.source = "spot_price_store_full"`, never on the bare code.

### §2.3w — 2026-09-08: the ghost-instrument redial is LOG-ONLY by design

**This section authorizes NOTHING and adds no page.** Two new `WS-GAP-02`
emit sites arrive with the ghost-instrument detector
(`websocket-connection-scope-lock.md` "2026-09-08 (THIRD)"): `source =
"ghost_instrument"` (core, `warn!`, the connection task scheduling the redial)
and `source = "unsubscribe_ignored"` (app, `error!`, the drain arming it).
The only `WS-GAP-02` CloudWatch filter is §2.3m's three-condition pattern
scoped to `swap_emptied_socket`, so both new sources are structurally
invisible to it — correct, because the condition SELF-HEALS: the socket
redials within the 180 s cooldown and the counter
`tv_dhan_feed_depth_total{outcome="ghost_redial"}` is the read-out. A page
for a condition the code repairs on its own is the false-alarm class this
file records repeatedly. If the ghost count is non-zero session after
session, that is the unsubscribe RequestCode being wrong, and the fix is the
code — not a pager.

**Addendum (same evening):** the depth view's dropped-map cap refusal
(`source = "dropped_map_full"`, `tv_depth_view_dropped_refused_total`) is a
third `WS-GAP-02` source and is likewise log-only: it fires only when more than
4,096 contracts leave the depth pools inside ten minutes, which is a steering
storm the swap-cap counters already report, and it is fail-closed in the safe
direction (a forgotten drop can never read as a ghost, so it never causes a
redial). The three-condition filter on `swap_emptied_socket` does not see it,
and must not.

**Second addendum (2026-09-08, after the hostile sweep) — six more
`WS-GAP-02` sources, all log-only, and the two the observability audit said
were "recorded in the wrong file" are accepted here explicitly.** Every one is
invisible to the three-condition `swap_emptied_socket` filter by construction,
and must stay so:

| `source` | Where | Why it earns no page |
|---|---|---|
| `gainer_verdicts_all_unknown` | `dhan_feed_stack.rs`, once per session | Both depth pools hold the boot dial while every gainer verdict is `Unknown`. The consequence — no ranked steering — is the shape `depth_steering_stalled` (family 5) and `dhan-contract-universe-failed` already page on when it is a defect; on a morning the code-6 previous close simply has not arrived yet it is NORMAL for a few minutes. Log-only by the scope lock's own words ("2026-09-08 (SECOND)"); this row is the §2 record the observability audit asked for. |
| `no_ranking_by_0920` | `depth_rebalance.rs`, once per session | Same reasoning, and it fires on every NSE holiday boot by design (nothing trades, nothing ranks) — a pager here pages on every holiday. |
| `gainer_board_empty_by_1000` | `depth_rebalance.rs`, once per session | A ranking IS published but admits no stock option at 10:00 IST: every underlying is down on the day, so the gainer filter the operator locked on 2026-09-06 selects nothing and both pools hold their set. That is the filter working, not a fault — audit row 29 of 2026-09-08 found the stillness was SILENT, so it is now said once. Paging on it would page on every broad down-day. |
| `depth_seed_refused` / `depth_seed_unreadable` / `depth_seed_stale` / `depth_seed_artifact_missing` | `depth_seed.rs`, `dhan_feed_stack.rs` | A refused or absent seed means the boot dial runs as it did before the seed existed — the pre-2026-09-08 behaviour, never a loss. An expiry rollover refuses a whole seed legitimately every Friday. Counted on `tv_depth_seed_rows_total{outcome}` and the new `tv_depth_seed_file_total{outcome}` (local `/metrics` only). |
| `ghost_redial_exhausted` | `dhan_feed_stack.rs`, once per socket per session | A socket redialled `GHOST_REDIAL_SESSION_CEILING` (8) times still delivers the ghost: the vendor is not honouring the unsubscribe code. The socket keeps its WORKING set — nothing is lost, the ghost's rows are still written — and the session-long read-out is `tv_dhan_feed_depth_total{outcome="ghost_exhausted"}`. The fix for it is the code, not a pager. |

Also bounded the same day, with no pager: ghost redials are now spaced
pool-wide (`GHOST_REDIAL_POOL_SPACING_SECS` = 20 s, so sixteen ghosting
sockets cannot fan out into an 805) and capped per socket per session, and a
contract dropped by BOTH pools takes its grace from the NEWER drop so a
legitimate depth-200 unsubscribe of a contract depth-20 dropped earlier no
longer reads as a ghost and redials a healthy socket.

**Third addendum (2026-09-08, evening — the compound/identity/operator sweeps).**
Every item below is LOG-ONLY or COUNTER-ONLY on the local `/metrics` exporter:
no CloudWatch alarm, no EMF name, no budget lever, no page. The September
forecast is $142.24 against a $135.00 automatic-stop line, so a new pager needs
an operator lever first; these are the numbers an operator reads AFTER a page
from an existing family, never a new page.

| Surface | Shape | Why it earns no page |
|---|---|---|
| `tv_prev_close_store_tick_disagreement_total` | counter, per tick on the stock-option underlying segment | A later Full/Quote packet whose `day_close` CONTRADICTS the held previous close is counted and never applied (first write wins). The field is constant through a session by the vendor's own definition, so a non-zero reading is a corrupt packet — a fact for the identity audit, not an action. |
| `tv_spot_price_store_future_day_total` | counter | A trade time stamped for a FUTURE trading day is refused at the RAM spot store, symmetric with the stale-day refusal. One clock-fault packet used to pin the slot for the session (later-time-wins); now it cannot. |
| `WS-GAP-03` + `source = "symbol_map_collision"` | `warn!`, once per artifact parse | A symbol in the mapping artifact resolving to two different `(security_id, segment)` pairs — the I-P1-11 class through the ISIN join. Last row wins deterministically; the count (`tv_dhan_contract_symbol_collisions_total`) says look at the join. Invisible to the three-condition `fell_back_to_indices` filter by construction. |
| `tv_dhan_feed_drain_frames_total{outcome="length_mismatch"}` | counter, per main-feed packet | The vendor's own `message_length` stamp disagreed with the fixed size the walk decodes on. Counted, never acted on — the depth path has had the same counter since 2026-08-15. UNVERIFIED-LIVE whether Dhan's stamp equals the packet size for every code; a constant non-zero rate means the stamp semantics differ, not that packets are wrong. **⚠ MEASURED 2026-12-24:** about 20,000 packets disagreed in one session (19,757 at 09:08 IST, 102 at 09:12, 150 at 09:15 to 09:16), all non-tick, none unparseable or truncated, so a stamp is not always the size. The app now logs each code and stamp once per process at `warn!`; still no page. |
| `tv_depth_seed_rows_total{outcome="refused_identity_changed"}` | counter, once per boot | A seeded contract id that names a DIFFERENT (expiry, strike, leg) today than at the close it was captured — Dhan documents derivative ids as unstable. Refused per row; the boot dial fills the slot. Joins the `depth_seed_refused` `warn!` fields. |
| `tv_spill_dir_free_inodes` / `tv_spill_dir_total_inodes` | gauges, every disk-health poll | The spill and WAL tiers write many small files; a volume can exhaust inodes with hundreds of GB free while the byte gauge and its alarm read healthy. The number now exists; alarming it needs a lever. |
| `GAP-SEC-01` `error!` (empty bearer token, paper mode) | coded log, once at boot | LIVE mode now REFUSES to boot on an empty API bearer token (the feed toggle sits on a publicly funnelled port); paper mode keeps the documented dev passthrough and says so once. Not a page: it is a boot-time configuration fact, and the operator is the one who seeded the value. |
| `LAMBDA-NOTIFY-01` total-delivery failure | Lambda invocation ERROR | `telegram_webhook::handle` now returns `Err` when NOT ONE message of a batch reached Telegram. This is not a new alarm: the function's EXISTING `Errors` alarm fires, and its email fan-out is the leg that survives a dead bot token. A partial failure stays `Ok` (SNS would redeliver and re-page the ones that landed). |
| `holiday-gate.sh` self-stop page | one SNS publish to the existing `tv-<env>-alerts` topic | Not a new alarm or family: the same topic and Lambda the autopilot uses, one plain-English line when the box switches itself off for an NSE holiday, so a wrong holiday verdict on a trading day is noticed at 08:31 IST instead of at the 09:20 alarm gate. |

**Fourth addendum (2026-09-09) — one new counter, log-sink/local only, no page.**
`tv_top_volume_rank_append_failed_total` (`dhan_feed_stack.rs`) counts snapshot
rows the ILP buffer REFUSED at append time. Until 2026-09-09 that arm was
`if writer.append_row(row).is_ok()` with no else — a per-row append error
produced fewer rows with nothing anywhere reporting it, so a short snapshot read
exactly like a quiet minute (the writer's own discard counter covers the FLUSH
arms, never this one). Local `/metrics` only: **no EMF name and no alarm**, per
the September budget position (forecast $142.24 against the $135.00 automatic
`STOP_EC2_INSTANCES` line — a new EMF name is ~$0.30/mo and §2.3n's standing rule
requires a LEVER, not a cost note). Zero on a healthy session, so any non-zero
reading is the whole signal; it is the number an operator reads AFTER an existing
family-(5) page, never a new page.

⚠ CORRECTED the same day: "local `/metrics` only" was the whole plan and it was
not enough. `loss_counter_visibility_guard` refused it — a counter that measures
loss and reaches NO operator surface is worse than no counter, because the loss
is measured, the measurement is discarded, and the dashboard stays green. The
guard offers three ways out and the budget rules out the expensive one, so the
arm now also carries a **throttled `warn!`** (powers of two, so one bad sweep
refusing up to 500 rows logs the 1st/2nd/4th and reports onset AND magnitude
without flooding), carrying `code = WS-GAP-03`, `source = "top_volume_append_failed"`
and the counter NAME as a field so a grep for the counter lands on the line.
**Still no page and still no EMF name:** the single WS-GAP-03 filter requires
`$.level = "ERROR"` AND `$.source = "fell_back_to_indices"`, and this is a WARN
with a different source, so it is invisible to it by construction. Recorded
because the original plan read as complete and was not — free visibility existed
and was simply not taken.

**Fifth addendum (2026-09-09) — three counters and one log-field, all
LOG-SINK/COUNTER-ONLY.** No CloudWatch alarm, no EMF name, no budget lever.
The September forecast is $142.24 against a $135.00 automatic-stop line
(measured 2026-09-06), so a new pager needs an operator lever first; these are
numbers an operator reads AFTER a page from an existing family, never a new
page.

| Surface | Shape | Why it earns no page |
|---|---|---|
| `tv_aggregator_tick_refused_total{reason="future_trading_day"}` | counter, per tick | The vendor stamped a tick for a LATER IST day than our own receipt clock. It joins the CANDLE-ONLY set — the row is written, only the bucket is skipped — so it is not tick loss, and reaching it needs a ≥9 h clock skew that has never been observed. Its 30 s read-out is the existing `AGGREGATOR-DROP-01` sibling `warn!`, which now carries `refused_future_trading_day` beside the stale and out-of-band fields. Paging on it would page for a condition whose whole point is that it is rare. |
| `tv_depth_rebalance_swaps_refused_total{reason="ack_pending"}` | counter, per refused swap | A socket whose previous swap has not been acknowledged refuses a second one for that minute. Self-healing by construction: the ack lands and the next minute plans again. A sustained non-zero rate means the connection task is not answering, which the socket's own idle watchdog and the ghost-redial counter already report. |
| `tv_spot_backstop_total{outcome="failed"}` | counter, per backstop call | The QuestDB spot read did not happen — client build, non-2xx, unreadable body, send error, or an unparseable response. Until today all five returned an empty map that the wrapper counted as `answered`, so the one surface for "the database is not answering" asserted success on four of its five failure paths. The consequence is already visible as `without_spot` ladders and, when total, as the `WS-GAP-03 / fell_back_to_indices` alarm; this makes the CAUSE readable rather than adding a second pager for the same event. All five outcomes are now seeded at zero on first use, so the first failure episode is not swallowed by the agent's dropped-first-sample rule. |

Also added, and likewise log-only: five `WS-GAP-03` emit sites in
`dhan_contract_universe::fetch_spot_prices` (`source` = `spot_backstop_client_build`
/ `_unreadable` / `_non_2xx` / `_send_failed` / `_unparseable`). They were
UNCODED `error!` lines, so none of the 27 coded metric filters could match
them; they are now coded and therefore greppable and triage-able. They remain
invisible to the §2.3d-i `WS-GAP-03` alarm by construction — that filter is
scoped to `$.source = "fell_back_to_indices"`, and widening it to the bare
code would page on ordinary connection churn across ~50 emit sites.

**Sixth addendum (2026-09-13) — three reconnect/swap latency histograms, LOCAL
`/metrics` ONLY.** No CloudWatch alarm, no EMF name, no budget lever, no page.
The September forecast is **$142.24** against a **$135.00** automatic
`STOP_EC2_INSTANCES` line (measured 2026-09-06), so §2.3n's standing rule binds:
a new EMF name is ~$0.30/mo and needs a LEVER, not a cost note. These are
numbers an operator reads AFTER a page from an existing family.

| Metric | Measures | Why it earns no page |
|---|---|---|
| `tv_dhan_ws_dial_ms` | `BeginDial` → `DialSucceeded`, labels `endpoint` | `tv_dhan_ws_reconnect_total` has always counted how MANY re-dials a socket made and never how LONG one took. A slow dial is not a fault on its own — the idle watchdog and the flap damper already page on the shapes that are. |
| `tv_dhan_ws_reconnect_recovery_ms` | `BeginDial` → the FIRST frame on the new socket, labels `endpoint` | The true blind window: it spans the subscribe dispatch AND Dhan's no-snapshot-on-subscribe dark period, so a freshly subscribed instrument is BLANK until its book next changes. **Nothing in this workspace had ever measured it.** Recorded once per dial, on the first-frame transition only — never on the per-frame arm, which is the `record_ws_lag` defect (~36M allocations/hour) it would otherwise reproduce. |
| `tv_dhan_ws_swap_wire_ms` | one leg of a depth swap on the wire, labels `endpoint`, `leg` (`unsubscribe` \| `subscribe`) | `SWAP_WIRE_BUDGET` (1 s) is a `timeout` CEILING and was the only thing this repository had; `depth_first_packet.rs`'s own header says so verbatim. Recorded on BOTH outcomes — a leg that ELAPSES its budget is the most interesting sample there is, and recording only the `Ok` path would report a healthy median while every slow swap vanished. ≤ 25 swaps/minute, so cold. |

**Why these were absent until now, recorded because it is the reusable half:**
each was BOUNDED and the bound was mistaken for a measurement. A `timeout` says
what we will WAIT; it says nothing about what happened. The three constants
that bounded these paths were all correct and all silent.

**NOT claimed:** that any of this makes a reconnect faster, or that Tuesday's
session will page on a slow one. It makes three durations readable that were
previously unknowable. Alarming any of them needs an operator lever in the same
change, per §2.3n.

**What a PR that violates this addendum looks like (REJECT):** adds an EMF name
or alarm for any of the three without a lever; moves the recovery record off the
first-frame transition onto the per-frame arm; records a swap leg on the `Ok`
path only (reports a healthy median while slow swaps vanish); takes the dial
stamp in `DialSucceeded` rather than reading it (the recovery measurement then
has nothing to measure from); or adds a per-INSTRUMENT dimension to any of them
— the §2.3 cardinality rule stands.

---

### §2.3x-i — 2026-09-23: the universe-collapse page is RESCOPED to boots that should have widened

> **Numbering note (2026-09-23):** this section was first written as a second
> `§2.3x`, colliding with the nine-false-pages section below that every code
> comment cites as `§2.3x`. It is renumbered `§2.3x-i` so that citation stays
> unambiguous; nothing in the code cites this section by number.

**The verbatim operator demand (2026-09-23, typed directly in-session — preserve
EXACTLY, typos included):**

> "meanwhile check so many errors false telegram ntofications dude fix and resolve evryhtign dude okaay?"

**No new page is added and no alarm is changed.** This row records a
RESCOPING of an existing family-(5) page, per §3.

#### What was measured (CloudWatch alarm history + the app log, 2026-09-23)

`tv-<env>-errcode-ws-gap-03-universe-collapse` fired on every boot outside the
session: 2026-09-23 05:08 IST (Wed), Sun 2026-09-20 (twice), Sat 2026-09-19,
2026-09-17 early morning, Sun 2026-09-13, Sat 2026-09-12, and 2026-09-11. The
app log for each shows the same two lines: "not waiting... the daily rider's
build hour is further away" and then "mapping artifact is unusable — falling
back". Today's mapping artifact cannot exist before the 08:00 IST rider runs,
or on a day with no session. **The 08:30 boot of every one of those trading
days widened correctly (863/864 instruments).** Not one page was a real
collapse.

#### The change

`dhan_live_universe::collapse_is_expected_for_this_boot(trading_day, now,
rider_target)` is `!trading_day || now < rider_target`. `main.rs` computes it
ONCE and passes the same value to `await_mapping_artifact` and
`resolve_live_universe`. When it is true:

| | Before | After |
|---|---|---|
| Fallback line | `error!`, `source = fell_back_to_indices` (paged) | `warn!`, `source = pre_rider_boot` (no filter matches it) |
| `tv_dhan_live_universe_fallback_total` (alarmed) | incremented | **not** incremented |
| `tv_dhan_live_universe_instruments` gauge | set | set |
| `producer_too_far` prediction line | `error!` | `info!` |

A trading-day boot at or after the rider hour is unchanged. That covers the
scheduled 08:30 start and every mid-session restart, and it still pages exactly
as before.

#### ⚠ Honest residual

A trading-day boot BEFORE 08:00 IST that stays up into the session would stay on
4 instruments without a page. For that to happen the box has to start before
08:00 and not be restarted. The start-watchdog curfew stops the box outside the
operating window, and the 08:30 schedule starts a fresh boot that is judged on
its own clock. The dark-lane case is also still owned by
`dhan-no-ticks-flowing`, but 4 indices do tick, so that alarm cannot see a
collapse. The residual is therefore real and bounded by the curfew; it is not
covered by another alarm.

#### Also recorded (same sweep): `OMS-GAP-06` was a filter that could not match

The `oms-gap-06` filter requires `$.source = "runtime_respawn"`, but the order
runtime's respawn `error!` did not carry that field. It carries it now, and the
field is pinned by `test_respawn_error_carries_the_paged_source_field`. The paper
self-test also no longer reports a FAILURE when no mark ever arrived: that
outcome is now a counted SKIP. A session with no mark producer cannot place a
paper order, so failing it measured the feed, not the order path.

#### What a PR that violates §2.3x-i looks like (REJECT)

- Makes the expected arm increment `tv_dhan_live_universe_fallback_total`, or
  gives it `source = fell_back_to_indices`. Either one restores the off-hours
  page.
- Computes the verdict separately for the wait and the resolve. They could
  then disagree.
- Widens "expected" beyond a non-trading day or a pre-rider-hour boot. A
  trading-day boot after 08:00 that collapses is the event this alarm exists
  for.
- Adds a CloudWatch filter on `pre_rider_boot`.

### §2.3x — 2026-09-23: nine false pages on one morning, and each one's mechanism

**The verbatim operator demand (2026-09-23, typed directly in-session — preserve
EXACTLY, typos included):**

> "meanwhile check so many errors false telegram ntofications dude fix and resolve evryhtign dude okaay?"

**No authorization is claimed, and none is needed.** Every change below REMOVES
or RESCOPES a page, or corrects wording. None adds an alarm, an EMF metric name,
or a Telegram family. §3 governs ADDING pages. This row records the removals so
the next reader knows why a message they used to get has stopped. The section
above covers the universe-collapse page and the `OMS-GAP-06` source field; this
one covers the rest of the same sweep.

| # | False page | Mechanism | Fix | Pinned by |
|---|---|---|---|---|
| 1 | `ws-no-alive-connections` before the open | The process boots at 08:30 and publishes `0` for the gauge until the lane dials at 09:00. It publishes `0` again after the post-close stand-down. `notBreaching` covers an ABSENT gauge, not a present zero. | Joins the market-hours gate's `ALARM_NAMES`, and ships `actions_enabled = false` | `breaching_alarms_are_gated_guard.rs` |
| 2 | Gate-listed alarms re-armed after every `terraform apply` | Terraform's default is `actions_enabled = true`. Every apply re-armed `tick-spill-replay-failing`, `ticks-spilling` and `aggregator-refusal-rate-high` outside the window the gate Lambda owns. | All three ship `actions_enabled = false`. The gate is the only thing that arms them. | same guard: every gate-listed alarm must ship disarmed |
| 3 | Log-filter alarms firing on the wrong minute | Neither `collect_list` entry had a `timestamp_format`, so the agent stamped each event with its READ time. `app.log` writes naive IST, so a naive parse puts events 5 h 30 m off. | Both entries get `timestamp_format = "%Y-%m-%dT%H:%M:%S.%f"`. `errors.jsonl` stays `UTC`; `app.log` becomes `Local`. | `cw_agent_selector_lockstep_guard.rs` |
| 4 | `HOT-PATH-02` for rows that were RESCUED | A failed flush whose rows went to the spill file is on disk and re-ingestable, but it paged under "lost or could not write rows". | Those emit sites carry `source = "rescued_to_spill"` (`RESCUED_TO_SPILL_SOURCE`), and the filter excludes that one value. Every loss arm still pages. | `hot_path_02_rescued_filter_guard.rs` |
| 5 | "Unexpected stop" on every deploy restart | The deploy's SIGTERM lands outside the 17:25–17:45 quiet window. Nothing in-process can tell a deploy SIGTERM from a manual one. | The workflow writes `/opt/tickvault/data/planned-restart.marker` immediately before each stop it CHOOSES: the release restart, and the out-of-window instance stop (via SSM, 60 s bounded). `shutdown_class` reads a fresh marker (age −60…900 s) and classifies the stop as `PlannedDeployRestart`, then consumes the marker. | `planned_deploy_marker_guard.rs` (3 tests, bite-proven) + `shutdown_class` unit tests |
| 6 | Stop-window text said 4:30 PM | The window moved to 17:30 IST on 2026-08-08. The Telegram text never followed. | `events.rs` now says 5:30 PM. | `stop_window_lockstep_guard.rs` |
| 7 | "Containers healthy: 0/0" at boot | `deploy/docker/docker-compose.yml` has `${VAR:?}` required interpolations. `docker compose ps` without those variables FAILS, and the failure was reported as zero containers. | `ps` gets the same environment `up` gets, built by the same function (`fetch_compose_env`). A failed read is `None`, and the boot message renders "Container health: UNKNOWN", never `0/0`. | `infra.rs` tests (the ps/up shared-builder test + the required-interpolation scan) + `events.rs` zero-total test |

#### ⚠ Honest residuals (Rule 11)

- **Row 4's filter syntax is UNVERIFIED live.** It is
  `($.source NOT EXISTS || $.source != "rescued_to_spill")`. The OR is correct
  whether or not a bare `!=` matches an event with no `source` field. But
  `logs:TestMetricFilter` is denied to the agent, so the first `terraform apply`
  is the parse check. A rejected update leaves the OLD filter in place: noisier,
  never silent.
- **Row 3 assumes the box timezone is `Asia/Kolkata`.** `"Local"` reads the
  host's zone. If the host runs UTC, `app.log` stamps shift 5 h 30 m the other
  way. `errors.jsonl` is unaffected either way, and 25 of the 27 coded filters
  read that file.
- **Row 5 has a quiet window of up to 900 s.** An ABORTED deploy that wrote the
  marker and then did not restart leaves the next unrelated stop within 900 s
  classified as planned. The failure-path `systemctl stop` in the workflow
  writes NO marker by design, so a failed deploy still pages. The marker is
  consumed on read, so it cannot quiet two stops.
- **Row 7 may also render UNKNOWN** after a `ps` that succeeds but lists zero
  containers. That output is indistinguishable from the failure it replaced,
  and UNKNOWN is the honest reading of it.
- **Nothing here has been observed live.** Each fix is checked against source,
  terraform and fixtures only. The next trading morning is the measurement.
- **Gating `ws-no-alive-connections` opens a 09:00–09:20 IST seam** (security
  review, same day). The lane dials at 09:00. The gate arms at 09:20. If every
  socket dies in between, this alarm cannot page. The whole gated family has
  this seam; the 2026-07-09 handover note in
  `daily-universe-scope-expansion-2026-05-27.md` §19 already records it. Inside
  the seam, the 09:16:30 app-side market-open self-test is the only signal.
  The trade was taken knowingly: an ungated alarm paged every trading morning
  on a legitimate zero from 08:30.
- **A gated discrete-event alarm's pre-09:20 ALARM is erased, not delayed.**
  The gate resets state to OK BEFORE enabling actions (§2.3k), so a
  `tick-spill-replay-failing` or `ticks-spilling` breach during boot never
  pages. That erasure is NOT new. Both alarms were already in `ALARM_NAMES`,
  and this change only stops terraform re-arming them outside the window. The
  boot-time evidence survives as the coded `error!` lines and the cumulative
  counters, which `tail_errors` and the dashboard still read. Un-gating them is
  its own decision: both would then page on every off-hours replay.

#### What a PR that violates this section looks like (REJECT)

- Gate-lists an alarm without `actions_enabled = false`, or removes it from a
  gate-listed alarm. Every apply then re-arms it outside the window.
- Drops `timestamp_format` from either `collect_list` entry, or sets `app.log`
  to `UTC` while it writes naive IST.
- Filters `HOT-PATH-02` with a bare `$.source != …` and no `NOT EXISTS` arm, or
  tags a LOSS arm `rescued_to_spill`.
- Writes the planned-restart marker from the failure path, or on any stop the
  workflow did not choose. Widening the freshness window past 900 s is also a
  REJECT.
- Renders a failed container read as a number.

## §2.4 — 2026-09-17: FAMILIES 1 AND 2 ARE RETIRED — their producers were removed by the SOCKETS-ONLY narrowing, and eleven variants could no longer be sent

**No new authorization is claimed, and none is needed.** §3's REJECT list
governs **ADDING** a Dhan-scoped page; this section RECORDS the removal of two
families whose EMIT SITES the operator already authorized deleting, under
`no-rest-except-live-feed-2026-06-27.md` §12.10:

> "Bro just remove per minute price falls and 3.41 pm accuracy check alone dude okay"

Recorded here BEFORE the variants are deleted, per the rule-file-first law,
because §2's contract table is the surface a future session reads to learn what
Dhan is allowed to page about — and leaving it naming two families that cannot
fire is the stale-in-the-reassuring-direction class this file has corrected
repeatedly.

### What is retired, and why it is a consequence rather than a decision

| §2 row | Families | Producer | Status |
|---|---|---|---|
| 1 | spot-1m pull failing / recovered | `spot_1m_rest_boot.rs`, `cadence_escalation.rs`, `dhan_cadence_executor.rs` | **all three DELETED** |
| 2 | option-chain pull failing / recovered (incl. the §2.1 per-underlying pair) | `option_chain_1m_boot.rs`, the same two | **all DELETED** |
| 3 | token could not be obtained | `mid_session_watchdog.rs`, `token_manager.rs` | **UNCHANGED — stands** |
| 4 | token expires soon (4h) | CloudWatch alarm on `tv_token_remaining_seconds` | **UNCHANGED — stands** |

The eleven `NotificationEvent` variants that carried families 1 and 2 —
`Spot1mFetchDegraded`, `Spot1mFetchRecovered`, `Spot1mSidNotServed`,
`Spot1mSidServedRecovered`, `ChainFetchDegraded`, `ChainFetchRecovered`,
`ChainEntitlementAbsent`, `ChainEntitlementConfirmed`, `ChainExpirylistFailed`,
`Chain1mUnderlyingNotServed`, `Chain1mUnderlyingServedRecovered` — therefore
have **ZERO production constructors**. The tree already says so in its own
words: `crates/core/tests/notification_variant_dispatch_guard.rs::
the_set_of_unsendable_telegram_variants_only_shrinks` fails the build naming all
eleven —

> "these NotificationEvent variants have NO production constructor -- they
> render, carry severity logic and tests, and can never be sent: … Wire a
> dispatch site, or argue the entry onto NO_PRODUCTION_DISPATCHER in review."

**So this is not a choice between keeping and removing a page.** The page cannot
be sent. The choice is between DELETING the variants and allowlisting them onto
`NO_PRODUCTION_DISPATCHER` — and the second is refused below.

### Why the variants are DELETED rather than allowlisted

`NO_PRODUCTION_DISPATCHER` exists for a variant that is *between* producers — a
dispatch site that is coming, or one gated behind a flag. These eleven are
neither: their legs are gone by operator directive and nothing will construct
them again without a new REST leg, which §12 of the REST lock makes a REJECT on
its own.

Allowlisting them would leave eleven rendered-but-unsendable events in the enum,
each with `topic()`, `severity()`, body-format and test coverage — a Telegram
family that reads as live in every surface a reader consults (the enum, the
severity table, the body-format guard) and can never fire. That is the
dead-monitor shape this file records at §2.3f, one layer up: a permanently-quiet
surface is not neutral, it certifies that the case is covered.

**The sanctioned precedent is the Groww retirement (2026-08-21)**, recorded at
§2.2 of this file: when the operator removed that feed, `CadenceExpiryDisagreement`
was **RETIRED — variant, emit arm and the `notifier` threading deleted** — with
the reasoning stated verbatim there: *"leaving them would have meant a declared
Telegram family that nothing can send, which is exactly the permanently quiet
surface this table's deleted rows exist to prevent."* Same shape, same answer.

### The §2 contract table is now a TWO-item Dhan Telegram set

Families 3 and 4 survive and are untouched. Every "deleted or silenced" row in
§2's second table stays deleted and silenced, and the family-(5) LIVE-LANE set
(§2.3 onward, nineteen signals) is **entirely unaffected** — it watches the
socket lane, which is the surface the operator KEPT.

### ⚠ What is LOST (Rule 11 — no false-OK)

**The two REST legs no longer page, because the two REST legs no longer exist.**
That is the whole of it, and it is worth stating plainly rather than implying
these families were redundant: while the legs ran, family 1 was the ONLY signal
that the per-minute spot pull had stopped, and family 2 the only signal for the
option chain. Nothing replaces them, because there is nothing left to watch.

What is NOT lost: the ability to detect a dead Dhan token. Family 3 fires from
the mid-session watchdog and the renewal path, both of which serve the SOCKET
lane's auth (the socket URL embeds the JWT — `no-rest-except-live-feed-2026-06-27.md`
§12.1), so a terminally-dead token still pages. Its body text says "the Dhan
spot-1m and option-chain pulls will stop until this is fixed", which is now
wrong in the reassuring direction — **that wording is a follow-up, not fixed
here**, and it is recorded rather than quietly left: the consequence to state is
that the sixteen live sockets stop, which is larger than what the sentence says.
*(Wording fixed 2026-10-01, see §2.4 "2026-10-01 — the family-3 and family-4 wording follow-up is CLOSED". Reality-check item R3, the same day, adds a family-(3) `AuthenticationFailed` page when a renewal after an 807 fails, once per token generation; no new family.)*

### ⚠ NOT claimed

- That any alarm changes. The seven CloudWatch alarm phrases for these families
  were already deleted with their metric filters (`telegram_webhook.rs`
  `ALARM_PHRASES` 112 → 105, and `alarm_phrase_coverage_guard`'s floor
  re-derived 20 → 18 by the measured drop of exactly 7). This section removes
  the typed events; the alarm side was closed in the same removal.
- That the guard's floor is a coverage target. `notification_variant_dispatch_guard`
  asserts the unsendable SET only shrinks — an anti-vacuity direction, not a
  count to hit.
- That family 3's body wording is corrected. It is not (above).

### 2026-10-01 — the family-3 and family-4 wording follow-up is CLOSED

**Authorization:** operator, 2026-10-01, verbatim: *"check the recent commits
requirments discussions which have been missign and not completed elt us try to
fix evrythign ddue okay?"*. This follow-up was on the list that request
produced. Recorded here before the code, per the rule-file-first law.

The consequence line now names what actually stops. Every body still names
DHAN, and nothing else about either family changes: no new page, no new
variant, no new alarm, same severities, same once-per-episode latch.

| Where | Was | Now |
|---|---|---|
| `AuthenticationFailed` body | "The Dhan spot-1m and option-chain pulls will stop until this is fixed." | "The Dhan live price feed cannot connect or reconnect until this is fixed." |
| `TokenRenewalFailed` body | "If this keeps failing the Dhan spot-1m and option-chain pulls will stop." | "If this keeps failing, the Dhan live price feed stops when the current login expires." |
| The two mid-session watchdog reasons that feed `AuthenticationFailed` | "… spot-1m + option-chain pulls are blocked …" | "… live price feed cannot reconnect …" |
| `token-remaining-low` alarm phrase (family 4) | "🔷 DHAN: access token expires soon — spot-1m + option-chain pulls will stop" | "🔷 DHAN: access token expires soon — the live price feed stops if it is not renewed" |

The family-4 phrase was "coordinator-ruled EXACT (2026-07-14)". This replaces
it; the ratchet `test_broker_scoped_alarm_phrases_carry_dhan_tag` pins the new
phrase exactly, so the EXACT property is kept and only the words moved.

**Why "cannot connect or reconnect" and not "stops":** a socket that is already
open when the token dies is not cut by our side at that instant; what fails is
the next dial, and every socket redials at least once a day.

### What a PR that violates §2.4 looks like (REJECT)

- Re-adds any of the eleven variants without a REST leg to construct it — a
  variant with no producer is the shape this section exists to remove.
- Adds any of the eleven to `NO_PRODUCTION_DISPATCHER` instead of deleting it
  (the allowlist is for a variant between producers, not one whose producer was
  removed by directive).
- Adds a NEW Dhan-scoped Telegram family outside the surviving §2 set (3 and 4)
  plus the family-(5) live-lane signals, without its own fresh dated quote — §3
  is unchanged and still binds.
- Reads the two-item table as authorization to STOP watching Dhan: the
  live-lane family (5) is the Dhan surface now, and it is nineteen signals, not
  two.
- Claims the REST legs are monitored. They are gone.

---

## §2.5 — 2026-09-24: the three cross-verification alarms are RESTORED with the check

**Authority:** the operator's 2026-09-24 quotes recorded verbatim in
`no-rest-except-live-feed-2026-06-27.md` §12.15.0 ("Bro use the 1 min cross
verification alone … Fix and resoleve everything dude and then merge and deploy
it dude okay?"). This dated row is the §3 record required before any page
returns. Recorded BEFORE the terraform.

| Alarm | Pattern | Why |
|---|---|---|
| `tv-<env>-errcode-ws-gap-03-xverify-vacuous` | `{ $.code = "WS-GAP-03" && $.level = "ERROR" && $.source = "xverify_vacuous" }` | the check compared zero minutes; today's S3 archive is now also held |
| `tv-<env>-errcode-ws-gap-03-xverify-failed` | same shape, `xverify_failed` | the check could not run; S3 is held |
| `tv-<env>-errcode-ws-gap-03-xverify-diverged` | same shape, `xverify_diverged` | more than half the compared price fields disagree |

Shape, thresholds and `ok_recovery = false` are exactly the §2.3f / §2.3k
entries removed on 2026-09-17. Nothing new is invented.

**Cost and lever.** 3 alarms ≈ $0.30/mo. The same 2026-09-17 removal deleted
four REST-leg alarms (`spot1m-01-escalation`, `chain-02-escalation`, `chain-01`,
`chain-04-warmup`, ≈ $0.40/mo) whose producers stay deleted. Net change against
the pre-removal bill is −$0.10/mo. No new EMF metric name.

**What a PR that violates §2.5 looks like (REJECT):** filters on `WS-GAP-03`
alone; sets `ok_recovery = true`; adds a fourth xverify alarm without its own
dated row.

**2026-10-06 note — two new `reason` values on `xverify_failed`, no new page.**
Owner approvals, verbatim: "Go ahead with whatever you want dude" and "See do
everything whatever is recommended dude okay?" (plan ITEM 51a;
`no-rest-except-live-feed-2026-06-27.md` §12.15.7). Recorded BEFORE the code.

- **NO** new alarm, metric filter, `source`, Telegram phrase, EMF name,
  dimension or `ok_actions`. No terraform change.
- `xverify_failed` keeps its documented meaning: the check did not record
  today after every same-day attempt. Its `reason` field gains two values,
  `marker_not_written` (the comparison finished and every row was accepted,
  but the day marker could not be saved to disk) and `audit_rows_lost` (some
  audit rows were discarded or refused). Both used to log "recorded" and
  release the S3 hold falsely; they now fail the attempt and page only after
  the last one, as every other `reason` does. The filter matches `code`,
  `level` and `source` only, so it already covers them.
- Three per-attempt `warn!` sources are added, none of them filtered:
  `xverify_attempt_marker_write_failed`, `xverify_marker_dir_sync_failed` and
  `xverify_marker_keep_short`.
- **Double page, accepted:** a mid-run audit discard already pages through the
  §2.10 `audit_rows` group (`tv_dhan_live_xverify_audit_rows_discarded_total`
  and `tv_dhan_feed_xverify_persist_errors_total` are members), and if every
  attempt then loses rows the final `xverify_failed` (`reason =
  audit_rows_lost`) pages again. The two say different things (rows lost; the
  day not recorded), so both stay.

**2026-10-06 note (51b review) — `xverify_failed` gains `reason =
"skipped_no_time"` and pages once per day across processes; a deliberate
persist stop leaves the §2.10 group.** Same owner approvals as the note above
(plan ITEM 51b; `no-rest-except-live-feed-2026-06-27.md` §12.15.8, its Evening
attempt and Page rows). Recorded BEFORE the code.

- **NO** new alarm, metric filter, EMF name, dimension or `ok_actions`. No
  terraform change.
- `xverify_failed` gains one emit condition and keeps its meaning (today's
  check did not record; S3 is held): a day whose only attempt in this process
  was skipped for time pages it at the skip, `reason = "skipped_no_time"`,
  unless today's paged marker (task `dhan_live_crossverify_paged`) shows a page
  already went out. Before the review the code only logged that day, on the
  unchecked belief that an earlier process had paged; when that process died
  before its last attempt, or none ran, the day was unverified and nobody was
  told.
- Fewer pages, never more per day: every final-failure page writes the paged
  marker, and while it exists a later final failure the same day is a coded
  `warn!` (`xverify_already_paged_today`) instead of a second page. The
  divergence page (`xverify_diverged`) is unaffected. `xverify_vacuous` IS
  affected, and this is stated rather than changed (third 51b review): after
  any same-day page (for example `skipped_no_time` at a 17:20 restart), a
  final failure that compared zero minutes logs `xverify_already_paged_today`
  with `reason = "vacuous"` and does not page; the page already sent says
  today is unverified and S3 is held, and exempting it would make two pages
  in one day.
- A persist the code stops on purpose at its deadline (`xverify_persist_stopped_at_deadline`,
  `xverify_options_persist_stopped_at_deadline`) no longer adds to
  `tv_dhan_feed_xverify_persist_errors_total` or
  `tv_dhan_live_xverify_audit_rows_discarded_total`: those are §2.10
  `audit_rows` members, so each stop paged `tv-<env>-audit-rows-lost` per
  attempt, against §12.15.5 (page once, after the last attempt) and §12.15.6
  (the option pass never pages). The rows are recomputable and the day's last
  attempt still pages `xverify_failed` (`reason = "not_persisted"`). The stop
  is counted on the local-only `tv_dhan_xverify_persist_deadline_stops_total`
  and `tv_dhan_live_xverify_audit_rows_abandoned_total`. A flush that FAILS
  still counts on both §2.10 members and still pages, unchanged. This narrows
  what reaches the group; it adds no counter to it and widens no slice.
- New log-sink-only coded `warn!` sources: `xverify_already_paged_today`,
  `xverify_paged_marker_write_failed`.

**2026-10-06 note (51d) — four retry reasons and two warning sources for the
readiness wait, no new page.** Same owner approvals as the notes above (plan
ITEM 51d; `no-rest-except-live-feed-2026-06-27.md` §12.15.10). Recorded BEFORE
the code ships.

- **NO** new alarm, metric filter, EMF name, dimension or `ok_actions`. No
  terraform change.
- `xverify_failed` keeps its meaning and gains four `reason` values for a day
  whose every attempt found our candles not yet sealed and saved:
  `live_not_final`, `live_not_applied`, `seals_pending`, `seal_spill_parked`.
  It still pages once, after the last attempt, as every other `reason` does.
  The day's last attempt never ends with one of these (it reads, with
  missing-minute judging off); one reaches the page only when an earlier
  attempt retried with it and the next attempt was then skipped for time.
- Two new log-sink-only coded `warn!` sources, neither filtered:
  `xverify_attempt_not_ready` (an attempt waited and retries) and
  `xverify_unsettled_final` (the last attempt read with missing-minute judging
  off). The option pass logs its skip at `info!`.

**2026-10-30 note (51e/51f/51g) — four coverage `reason` values on the existing
`xverify_failed` page, no new page.** The owner answered, in the coordinator
session on 2026-10-30 about 12:10 IST, the decision card "The 1-minute
cross-check session (it compares our candles with Dhan's after close) wants 4
new reasons to trigger the EXISTING 'cross-check failed' Telegram alert. They
fire when: the check covered fewer stocks than we subscribed, coverage can't be
told, the stock list fell back to the 4 indices only, or the check worker never
reported. This means more pages on bad days, and no new alarm type. Allow it?"
with **"Yes, add the 4 reasons (Recommended)"** ("I record your OK in the alert
rule file. On a day the check didn't really cover the market, you get the
existing 'cross-check failed' message, at most once per day, instead of a
silent pass."). Recorded BEFORE the code ships (plan items 51e, 51f, 51g;
`no-rest-except-live-feed-2026-06-27.md` §12.15).

- **NO** new alarm, metric filter, EMF name, dimension or `ok_actions`. No
  terraform change.
- `xverify_failed` keeps its meaning and gains four `reason` values:
  `coverage_short` (the check compared fewer instruments than the day's
  subscribed spot/index set), `coverage_unknown` (the subscribed set could not
  be read, so coverage cannot be told), `fallback_universe` (the live universe
  fell back to the four index ids) and `worker_never_reported` (the check
  worker ended without a verdict). It still pages at most once per day, after
  the last attempt, through the same paged-marker rule as every other `reason`.
- REJECT under this note: a separate page, alarm, filter or EMF name for any of
  the four; paging more than once per day; downgrading a real `diverged` day
  to `xverify_failed`; using this note for any other `reason`.

---

## §2.6 — 2026-09-25: three live-lane pages for DELAY, not only for loss — feed delay, main-feed reconnect time, blank new depth contracts

**The verbatim operator authorization (2026-09-25, typed directly in-session — preserve EXACTLY):**

> "go ahead with all of these dude okay?"

Given in DIRECT response to a four-item list whose first item read verbatim:
*"Paging alarms for feed delay, reconnect time and blank new contracts, at about
₹40 a month each."* That is the §28.2/§28.3 authorization shape this repository
accepts: a general go-ahead that answers an ENUMERATED ask selects the enumerated
work. This dated row is the §3 record required before any new Dhan-scoped page,
and it is written BEFORE the terraform. It also SUPERSEDES the §2.3u addendum's
REJECT row *"adds an alarm on `tv_dhan_ws_lag_max_ms` without a lever"* for the
ONE alarm below. The lever gap it names is priced in `aws-budget.md` "COST NOTE
2026-09-25". It is not hidden.

**Why these three.** Every family-(5) alarm answers "did something break or get
lost". None answers "is the data arriving LATE". A lane whose ticks arrive 60
seconds late reads fully green today.

| Alarm | Metric | Fires when | Why this shape |
|---|---|---|---|
| `tv-<env>-dhan-feed-delay-high` | `tv_dhan_ws_lag_max_ms` (already shipped 2026-09-24) | `Minimum >= 60000` over 300 s, for 2 of 2 periods | The gauge is each minute's WORST new-trade delay. **Minimum** over the period means every minute in 5 minutes had a trade at least 60 s late, and 2 periods means 10 minutes. One late print after a reconnect, which is a known first-minute artefact, cannot page. |
| `tv-<env>-dhan-main-reconnect-slow` | `tv_dhan_ws_main_reconnect_recovery_max_ms` (NEW gauge) | `Maximum >= 15000` in one 300 s period | Time from a MAIN-FEED dial to its first frame. Normal is about 2 s. 15 s means the main feed was blind for 15 s on one reconnect. **Main feed only, on purpose:** a depth-200 socket re-dials about once a minute by design (`RankedRotation`), and its first frame waits for a thin book to change, so including depth would page on the design working. |
| `tv-<env>-dhan-depth-new-contract-blank` | ratio of `tv_depth_first_packet_silent_total` to (silent + `tv_depth_first_packet_arrived_total`) (TWO new counters) | at least 5 samples in 1800 s AND at least 80% silent | A freshly subscribed depth contract that delivers no packet in 120 s. A single one is normal, because the contract may just not have traded. Most of them going blank means the vendor is not serving new subscriptions. |

All three are `treat_missing_data = notBreaching` and ungated. Each is absent or
zero off-hours by construction, and the dark-lane case is already owned by
`dhan-no-ticks-flowing`. None takes `ok_actions`: a peak or a ratio falling back
is the window ageing out, not a repair anyone performed.

**The labelled series cannot be used.** `tv_depth_first_packet_total{outcome}` and
the `tv_dhan_ws_reconnect_recovery_ms{endpoint}` histogram both fold to one summed
`{host}` series in the EMF processor. So an alarm needs its own unlabelled series,
which is why two counters and one gauge are new.

**What a PR that violates §2.6 looks like (REJECT):**
- Alarms the feed-delay gauge on `Maximum`. One stale first packet after a
  restart would then page.
- Includes depth endpoints in the reconnect gauge. It would page on every
  planned rotation.
- Pages on a single `silent_window`.
- Adds `ok_actions` to any of the three.
- Adds a per-connection or per-instrument dimension. The §2.3 cardinality rule
  stands.

**NOT claimed:**
- That 60 s, 15 s and 80% are measured-optimal. `tv_dhan_ws_lag_max_ms` has no
  full session of data yet, since it shipped on 2026-09-24 evening, and the
  first-packet counters have never reached CloudWatch. Each threshold is set
  where the condition is unambiguously bad. Tightening one needs a measured
  baseline and its own dated row.
- That the feed-delay alarm sees loss upstream at Dhan. It measures the delay
  of trades that DID arrive.

### §2.6-i — 2026-09-25 (same day): two gates on the reconnect gauge, and one residual on the delay alarm

Recorded before the code, because both gates change WHICH dials the gauge sees.

**Gate 1: RE-dials only.** The first dial of the day waits for the 09:15 open
before its first frame arrives. Timing that dial would put roughly 3 minutes
into the gauge every morning, and the alarm would page daily. The supervisor
now keeps a never-reset `ever_delivered` flag per socket. The gauge records
only a dial on a socket that has delivered at least once before.

**Gate 2: the continuous session only.** Both the dial start and the first
frame must fall inside 09:15–15:30 IST. A reconnect at 15:29 whose first
frame lands after the close measures a shut market, not a slow reconnect.

**Residual, not fixed:** a mid-session restart dials a NEW process whose
sockets have never delivered, so that dial is excluded by gate 1. A slow
reconnect after a restart is therefore not seen by this alarm. It is still
seen by `dhan-no-ticks-flowing` and `dhan-live-lane-down`.

**Residual on the delay alarm:** after a mid-session restart, the first packet
of a quiet contract can carry a last-trade time from much earlier in the day,
and it counts as a new trade. This alarm uses `Minimum` over two 5-minute
periods, so one such minute cannot page. A restart that brings many quiet
contracts back at once could hold the minimum up for one period, never two
in a row, unless the contracts stay quiet.

### §2.6-ii — 2026-09-25 (same day): the reconnect gauge timed only the LAST dial of an outage

**No new authorization is claimed.** A hostile review of §2.6 found that the
gauge could not see the case it was built for, and it is fixed before the
alarm has ever run.

**The defect.** Recovery time was measured from the per-dial stamp, and every
`BeginDial` overwrote it. An outage made of four fast-failing dials and one
good one, 40 s in total, reported only the last dial's ~2 s. So
`tv-<env>-dhan-main-reconnect-slow` could never fire on a slow recovery built
from failed retries, which is the common shape of a real outage.

**The fix.** A separate `outage_started_at` stamp in the connection
supervisor:

| Event | Per-dial stamp | Outage stamp |
|---|---|---|
| redial scheduled (`enter_backoff`) | unchanged | set, only if empty |
| `BeginDial` | overwritten | set, only if empty (covers the day's first dial) |
| `DialSucceeded` | read, for transport time | unchanged |
| first frame | cleared | taken, for recovery time |

So recovery now runs from the LOSS, backoff sleep included, to the first
frame. Transport time is unchanged. Pinned by
`recovery_is_timed_from_the_loss_across_failed_redials`, and the source-scan
markers moved to the new stamp.

**Honest effect.** Reported recovery times will be LONGER than before, because
they now include the backoff and every failed dial. That is the true blind
window. The 15 s threshold is unchanged; if it pages more often, that is the
gauge finally seeing what it was meant to see.

**What a PR that violates §2.6-ii looks like (REJECT):** measures recovery from
the per-dial stamp again; resets the outage stamp on `BeginDial` or on a failed
dial; or clears it anywhere but the first frame.

### §2.6-iii — 2026-09-25 (same day): a swap no longer leaves the OLD contract's stamp to age into "blank"

**No new authorization is claimed.** A second hostile read of §2.6 found one
more way the blank-contract ratio could be inflated by our own bookkeeping, and
two stale texts. All three are fixed before any of the three alarms has run.

| # | Finding | Fix |
|---|---|---|
| 1 | A swap stamped the ARRIVING contract, and the DEPARTING contract's own stamp (if it had not yet delivered) stayed pending. It then aged into `silent_window` 120 s later, counting as a "new contract that went blank" for a contract we had already dropped. On a busy steering minute that inflates `dhan-depth-new-contract-blank` by our own swaps. | Both swap arms call `DepthFirstPacketTracker::forget(departing, pool)` BEFORE `record_subscribe_at(arriving)`: `depth20_track.rs` (release) and `depth_rebalance.rs` `send_swap` (the `before` contract). Pinned by `the_departing_contract_is_forgotten_just_before_the_arrival_is_stamped` in `depth_first_packet_wiring_guard.rs`. |
| 2 | The `dhan-main-reconnect-slow` alarm description still said recovery was timed per dial. After §2.6-ii it is timed from the LOSS. | Description corrected: "after the connection was lost, counting every failed re-dial and the waits between them". |
| 3 | The 805 (PoolOverflow) error line did not say that it also halts depth-200 rotation for the rest of the process. | The line now carries `rotation_halted = true` and says so in its text. |

**Cost:** zero. No alarm, EMF name or threshold changes.

**What a PR that violates §2.6-iii looks like (REJECT):** stamps the arrival
before forgetting the departure; forgets on a REFUSED swap (the old contract is
still held); or describes the reconnect alarm as timing one dial.

### §2.6-iv — 2026-11-06: the feed-delay page reads the INDEX/SPOT class only, and counts new trades only

**The owner's decision (2026-11-06 decision card, option label verbatim):**

> **"Index feed only (Recommended)"**

Approved by Parthiban, 2026-11-06 ("go ahead fix everything dude approved"),
plan PR AL items AL-1 and AL-4 (`.claude/plans/active-plan-audit-2026-10-20.md`).
Recorded here BEFORE the terraform, per the rule-file-first law.

**Measured that day (Verified):** `tv_dhan_ws_lag_max_ms_by_class{class="fno"}`
read **4,038,655 ms** (67 minutes) while `{class="index_spot"}` read
**1,923 ms**, and the hand-off timings were microseconds. An illiquid
option's old last-trade time was being counted as delivery lag, so
`dhan-feed-delay-high` sat in ALARM all session.

| Item | Before | After (2026-11-06) |
|---|---|---|
| Alarm metric | `tv_dhan_ws_lag_max_ms` (every segment) | `tv_dhan_ws_lag_max_ms_by_class`, dimensions `host` + `class = "index_spot"` |
| Which packets are lag samples | every folded non-repeat packet | only NEW trades: the contract was already seeded (never the first packet after a subscribe) and its day volume rose, or, for a zero-volume index, its trade second moved forward. Stale cumulative regressions and backup copies accepted late are excluded too |
| Shipping | the by-class gauge was local `/metrics` only | a second EMF declaration ships ONE series, `class = "index_spot"` (label matcher), never per instrument, never per connection |
| Stock options (`class = "fno"`) | paged through the all-segment gauge | dashboard-only (local `/metrics`), no page |
| Statistic, threshold, periods, `notBreaching`, no `ok_actions` | `Minimum`, 60,000 ms, 2 of 2 × 300 s | unchanged |

**Cost:** one more EMF series, about $0.30/mo. No new alarm, page, filter or
error code. The all-segment gauge stays EMF-selected for the dashboard.

**What a PR that violates §2.6-iv looks like (REJECT):**
- Pages on the `fno` class, or ships the `fno` class to CloudWatch, without a
  further dated row.
- Counts the first packet after a subscribe, a stale cumulative regression or
  a repeat quote as a lag sample.
- Adds a per-instrument or per-connection dimension to the shipped series.
- Changes the statistic, threshold, periods or `ok_actions` under cover of
  this row.

**NOT claimed:** that a cash stock's new trade can never carry an old trade
second (a sparse cash stock can still look late), or that this detects ticks
the vendor never sent.

### §2.3w addendum — 2026-09-25: the held-today refusal is a LOG-ONLY `WS-GAP-02` source

`depth_subscription_view.rs` keeps the day's set of contracts held by either
depth pool, for the §12.15.6 after-close option cross-check. It is capped at
`MAX_DEPTH_HELD_TODAY`. Past the cap a new contract is refused, counted on
`tv_depth_view_held_today_refused_total`, and logged ONCE per IST day as
`warn!(code = WS-GAP-02, source = "held_today_full")`.

No page, no EMF name, no alarm. The cost of a refusal is that the refused
contract is not cross-checked that evening; capture itself is untouched. The
§2.3m filter is scoped to `swap_emptied_socket` and cannot see this source,
by design. The `warn!` exists so the counter reaches an operator surface, as
`loss_counter_visibility_guard` requires.

### §2.3w addendum — 2026-09-25 (same day): the held-today persistence failure is a LOG-ONLY `WS-GAP-02` source

The held-today set is now saved to `data/instrument-cache/depth-held-today.json`
so a mid-session restart does not forget the contracts the depth pools held
before it. The file is written only when the set grows. The write is tmp +
rename, with no fsync.

If a write fails, the set in memory is unchanged and the next growth retries.
The first failure of each IST day logs
`warn!(code = WS-GAP-02, source = "held_today_persist_failed")`. Later failures
that day are silent.

No page, no EMF name, no alarm. The cost of a failed write is narrow: after a
restart, contracts held only before the restart are not checked that evening.
Capture itself is untouched. The §2.3m filter is scoped to
`swap_emptied_socket` and cannot see this source, by design.

## §2.7 — 2026-09-27: a stalled disk that makes the live feed WAIT gets a critical page (`AGGREGATOR-STALL-01`)

**The operator's words, and exactly what kind of words they are.** Two records,
stated separately so neither is dressed up as the other:

1. **Typed, 2026-09-26 09:03 UTC, in the fix-plan thread** — the standing mandate
   over the audit-fix plan, whose PR40 row this section serves:

   > "Yes to all ensure to fix and resolve everything dude okay?"

2. **A decision card, answered 2026-09-27 23:26 UTC.** The question, verbatim:
   *"Accept a stalled disk briefly pausing the live feed, instead of a third backup
   store for candles?"* The operator picked option A, **"Accept the wait"**, whose
   consequence line read, verbatim: *"Nothing lost; add a counter and a critical
   page for how long the feed waited, so a stalled disk is loud."* The other two
   options were a second disk and an in-memory overflow.

Record 2 is a TAP on an enumerated option, not typed words. It is accepted here in
the same shape §2.6 accepts "go ahead with all of these dude okay?": a go-ahead
that answers an ENUMERATED ask selects the enumerated work, and the enumerated work
names this page. It authorizes this ONE page and nothing wider. This dated row is
the §3 record, written BEFORE the terraform.

**The condition.** A refused sealed candle goes to a queue that writes it to disk
on its own thread. The queue holds one full market-close burst. When that thread is
behind (the disk has stopped writing) AND the queue is full, the frame-drain task —
the one thread that empties the Dhan socket — writes the next candle to disk ITSELF
and waits until the disk answers. Nothing is lost while it waits. What stalls is
the socket read, and Dhan skips a slow reader forward with no sequence number.
Before this row that wait was counted (`tv_seal_escalation_inline_fallback_total`)
but never TIMED and never paged.

| Alarm | Signal | Fires when | Why this shape |
|---|---|---|---|
| `tv-<env>-errcode-aggregator-stall-01` | log filter `{ $.code = "AGGREGATOR-STALL-01" && $.level = "ERROR" }` | one line in one 300 s period | The line is written when ONE inline wait lasted at least `SEAL_INLINE_WAIT_PAGE_MS` (1,000 ms). At most one line a minute; it carries the longest wait and the count of such waits since the last line. |

Ungated, `treat_missing_data = notBreaching`, NO `ok_actions`: a wait that has
ended is not a repair anyone performed, and the ticks Dhan skipped during it do not
come back. No EMF name is added: the new counters stay on the local metrics
endpoint, and the log line carries the numbers the page needs.

**Honest cost:** +1 log metric filter (free) and +1 alarm, about **$0.10/mo**.

**NOT claimed:**
- That the page fires DURING the wait. The line is written when the wait ENDS. A
  disk that never answers keeps the drain waiting and also stops every file-based
  log, so this page cannot see it. That case falls to the lane liveness alarms that
  treat MISSING data as breaching (`live-lane-alarms.tf`, the market-hours
  liveness alarm).
- That 1,000 ms is measured-optimal. No session has ever reached the inline arm
  with the queue sized to a full burst. It is set where a paused socket read is
  unambiguously bad. Tightening it needs a measured baseline and its own dated row.
- That this prevents the wait. It makes it LOUD, which is what was chosen.

**What a PR that violates §2.7 looks like (REJECT):**
- Adds `ok_actions` to the stall alarm.
- Emits the stall line on every wait instead of at most once a minute.
- Reads the clock on the normal queued path (the timing belongs to the refused
  inline arm only; the queued arm stays a channel send plus one atomic add).
- Drops the seal, or grows memory without bound, to avoid the wait. The operator
  chose the wait over both.
- Routes this condition through `AGGREGATOR-DROP-01`. A wait is not a loss, and
  that page's text says candles were dropped.

## §2.8 — 2026-10-02: a STALLED hot step on the Dhan live path gets a phone page (`HOT-PATH-STALL-01`)

**The operator's words, verbatim (typos included), and what each answered:**

1. Parthi, 2026-10-02 11:51:46Z, project chat: *"go ahea ddude"* — replying to a
   post that listed five pending decisions, one of them "a phone (Telegram)
   alert when a hot step stalls" with a recommended option.
2. Parthi, 2026-10-02 11:51:57Z, the work thread: *"dont b;ock go ahea ddude"*.
3. Parthi, 2026-10-02 12:40:54Z, project chat: *"go ahead approved everyhtign
   dude okay?"* — a direct reply to a post that said "The phone alert and core
   pinning still wait for you to reply there with \"approve stall alarm and
   libc dependency\"."

Quote 3 answers an ENUMERATED ask that names this page, so it is accepted in
the same shape §2.6 and §2.7 accept a go-ahead on an enumerated option. It
authorizes this ONE page and nothing wider. This dated row is the §3 record,
written in the same change as the terraform and before it can deploy.

**The condition.** The `tv-telemetry` OS thread (2026-10-02, Prometheus-only
until now) already publishes per-task heartbeat ages and per-stage latency once
a second. In session (09:00–15:40 IST) it now also checks seven signals: the
heartbeat of the main tokio runtime, of the socket-reader runtime and of the
frame drain, and the window's longest sample of the four hot-path stages
(socket → WAL hand-off, ring dwell, main and reader runtime wake lag). A
heartbeat at least `STALL_PAGE_SECS` (2 s) old, or a stage sample that long,
starts an episode. The first stalled signal writes ONE coded line; it stays
silent until it clears and then re-arms. At most one line per minute;
episodes that start and end while the line is held back are counted into the
next line. The socket reader's own heartbeat and the two ILP writer threads
are NOT watched: the first ages whenever no frame arrives, the second run
behind a queue off the socket path.

| Alarm | Signal | Fires when | Why this shape |
|---|---|---|---|
| `tv-<env>-errcode-hot-path-stall-01` | log filter `{ $.code = "HOT-PATH-STALL-01" && $.level = "ERROR" }` | one line in one 300 s period | A 2 s stall is 20 missed probe beats and four missed drain flush ticks, yet far inside the 40 s Dhan waits before closing a socket that stopped answering pings. |

`treat_missing_data = notBreaching`, NO `ok_actions`, no dimension (no
per-connection, no per-instrument). The Telegram line names the broker:
"🔷 DHAN: the live market data path stalled for 2 seconds or more — some
prices may have been skipped; check the server". No EMF name is added.

**Honest cost (AWS list price, ap-south-1):** +1 log metric filter (no charge
for the filter) and +1 standard alarm at **$0.10 per alarm per month**. The
filter's custom metric is **$0.30 per metric per month, prorated by the hour
and charged only in hours it receives data**, so about $0 in a month with no
stall. Total about **$0.10/mo**, at most **$0.40/mo** in a month where it
fires every hour.

**NOT claimed:**
- That the page fires DURING a total freeze. If the whole process stops, this
  thread stops too; the liveness alarms that treat missing data as breaching
  cover that.
- That 2 s is measured-optimal. No session has a baseline of these signals
  yet. Changing it needs a measured baseline and its own dated row.
- That a page proves ticks were lost. It proves the wait.
- Coverage before 09:00 or after 15:40 IST: boot-time stalls and post-close
  work never page.

**What a PR that violates §2.8 looks like (REJECT):**
- Adds `ok_actions` to the stall alarm, or a per-connection or per-instrument
  dimension.
- Emits the line level-triggered (every second while stalled) or more than
  once a minute.
- Pages on the 100 µs / 100 ms / 10 ms stage budgets; those count small
  stalls for the dashboard and would page all day.
- Watches the socket reader heartbeat or the ILP writer heartbeats without a
  dated row here first.
- Runs the check on a tokio runtime instead of the dedicated OS thread (a
  wedged runtime would then hide its own stall).
- Removes the 09:00–15:40 IST gate, or drops the broker name from the
  Telegram line.

## §2.9 — 2026-10-04: five DATA-AT-RISK pages — cloud backup failing, disk kept for want of a backup, order updates dropped, log lines dropped, the feed thread writing to disk itself

**The operator's answer, as recorded by the platform:** Parthi, 2026-10-04
08:18:24Z, the audit thread, tapped option A **"Page me"** on a decision card
whose question read *"Phone you when data is at risk: failed cloud backups,
dropped order updates, dropped log lines?"*. The card's context named about
nine counters (cloud backup upload failures, backup marker write failures,
files kept because they could not be backed up, order updates dropped, log
lines dropped, saves that fell back to writing on the feed's own thread) and
priced them at about $3 to $4 a month. Option A's consequence read *"Counters
go to CloudWatch and each one phones you once when it starts going up,
off-hours quiet where it makes sense."*

The tap answers an ENUMERATED ask that names these counters and their price,
so it is accepted in the same shape §2.6–§2.8 accept a go-ahead on an
enumerated option. It authorizes the pages below and nothing wider. This dated
row is the §3 record, written in the same change as the terraform and before
it can deploy. Source: the 2026-10-04 workspace audit (counters counted on
the box that reached no one).

**Why these.** Each counter is already counted on the box and none reached
CloudWatch, so each failure was visible only to someone reading `/metrics` on
the host. Grouped by what the operator DOES, not by counter (the
`market-data-persistence-loss` / `durable-floor-breach` precedent), so ten
counters become five pages.

| Alarm | Counters (summed) | Fires when | Telegram line |
|---|---|---|---|
| `tv-<env>-cold-backup-failing` | `tv_raw_frame_upload_failed_total`, `tv_cold_file_upload_failed_total`, `tv_raw_upload_marker_write_failed_total` | ≥ 1 in 2 of 3 consecutive 900 s periods | "Copies of captured market data are not reaching cloud storage — the files are kept on the server, but the disk will fill" |
| `tv-<env>-disk-kept-not-backed-up` | `tv_wal_prune_refused_not_uploaded_total`, `tv_seal_spill_prune_refused_not_uploaded_total`, `tv_quarantine_prune_refused_not_uploaded_total` | ≥ 1 in one 900 s period | "Old market data files are due to be cleared but have no cloud copy, so they are kept — the disk will fill" |
| `tv-<env>-order-update-dropped` | `tv_order_update_broadcast_drops_total` | ≥ 1 in one 300 s period | "🔷 DHAN: an order update from the broker reached nothing in the app — that update is missing" |
| `tv-<env>-log-lines-dropped` | `tv_log_lines_dropped_total` *(⚠ narrowed by §2.9-i, 2026-10-10: the page is to read `tv_log_lines_dropped_shipped_total`, a metrics-log filter over `tv_log_lines_dropped_total` with `sink` = `app_log` or `errors_jsonl`, the two log files shipped to CloudWatch. Stage 1 adds only the filter; until stage 2 switches the alarm after a measured match, the alarm still reads the raw sum written in this cell.)* | ≥ 1 in one 300 s period | "Log lines were dropped because the log writer fell behind — part of the record is missing" |
| `tv-<env>-feed-thread-wrote-to-disk` | `tv_tick_rescue_inline_fallback_total`, `tv_depth_rescue_inline_fallback_total` | ≥ 1 in one 300 s period | "🔷 DHAN: the live price thread had to save to disk itself because the save helper was full or gone — prices may have been skipped while it waited" |

All five: `treat_missing_data = notBreaching` (the box is stopped outside the
trading window and these counters only move on a failure), NO `ok_actions`
(a delta returning to zero never means the files were uploaded, the update
arrived, or the lines came back), no dimension beyond `host`, NOT
market-hours gated (uploads and prunes run mostly outside the session). The
upload alarm alone waits for 2 of 3 periods, because one failed upload is
retried on the next pass two minutes later; a failure that persists for half
an hour is the page.

Every counter is registered at 0 at boot (`main.rs`), so the CloudWatch
agent's dropped first sample is the harmless zero, not the incident.

**Honest cost (AWS list price, ap-south-1):** +10 EMF names at **$0.30 per
metric per month** = $3.00, and +5 alarms at **$0.10 per alarm per month** =
$0.50 on the house convention that a metric-math alarm bills as one alarm, or
$1.00 if AWS bills per referenced metric (10). Total **$3.50 to $4.00/mo**.
The budget was NOT read live on 2026-10-04 (no read-only key in the session
that wrote this); the October ceiling is $150 per Quote 23, and the 2026-09-25
note projected October at about that line before this change.

**NOT claimed:**
- That a page means data was LOST in every row. The two disk rows mean data is
  KEPT and the disk is at risk; the order-update and log rows mean records are
  gone; the feed-thread row means a wait, not proven loss.
- That the thresholds are measured-optimal. No CloudWatch baseline exists for
  any of the ten counters; changing a threshold needs one and its own dated
  row.
- That `tv_log_lines_dropped_total` never moves on a healthy day. Its buffer
  is 128,000 lines and no drop has been observed, but that is Assumed, not
  measured on the production host.

**What a PR that violates §2.9 looks like (REJECT):**
- Adds `ok_actions` to any of the five, or a per-connection, per-instrument or
  per-file dimension.
- Splits a group back into one alarm per counter without a dated row here.
- Lowers the cold-backup alarm to a single period (one transient S3 failure
  would page).
- Drops the boot-time zero registration of any of the ten counters.
- Adds a sixth counter to any group without a dated row here first.

## §2.9-i — 2026-10-10: the log-lines-dropped page reads only the two log files shipped to CloudWatch

**This is a NARROWING, not a new page.** One existing alarm,
`tv-<env>-log-lines-dropped` (§2.9), keeps its name, threshold (≥ 1), period
(300 s, one period), `treat_missing_data = notBreaching`, empty `ok_actions`,
`host`-only dimension and Telegram line. Only its INPUT shrinks: from the sum
of `tv_log_lines_dropped_total` over every sink to the two sinks whose files
CloudWatch receives. It never adds a page. Reverting is one field
(`metric_name`).

**The owner's words.** Owner, 2026-10-06: "Go ahead with whatever you want
dude", and on the recommended-fixes list, "See do everything whatever is
recommended dude okay?". Owner, 2026-10-10: "Why idle go ahead fully". These
are general go-aheads and do not name this change; §2.10 records that a
general go-ahead did not by itself carry a new page. They are accepted here
ONLY because this row narrows an existing page and adds none, which is the
shape §2.11 accepted the same 2026-10-06 words for. A reviewer may still ask
for a decision card.

**What was wrong (Verified from code and config, 2026-10-10).**
`tv_log_lines_dropped_total` is published per sink by
`publish_log_drop_counters` (`crates/app/src/observability.rs`) under the label
each writer registered with: `app_log` and `errors_jsonl` (`main.rs`, next to
`init_app_log_appender` and `init_errors_jsonl_appender`), `errors_log`
(`init_lossy_non_blocking`), `candles` and `live_ticks` (the category
appenders), and `stdout` only when `log_to_stdout` is on (it is `false` in
`config/base.toml` and nothing in `config/` or `deploy/` overrides it). The
CloudWatch agent's `collect_list` (`deploy/aws/cloudwatch-agent.json`) ships
exactly two files: `data/logs/machine/errors.jsonl.2*` and
`data/logs/machine/app.2*`; the category files sit in subdirectories the
`app.2*` glob does not reach. The alarm read the EMF host-sum over every sink,
so a drop in a file no one reads in CloudWatch (the TRACE-level category files
above all) paged the same as a drop that hid a coded ERROR from its log
filter, which is the one case the page exists for. errors.log is also lossy by
design: it is reset to empty at its size cap (`cap_errors_log_size`,
`ERRORS_LOG_MAX_BYTES`).

**What changes, in three serial stages (each merged and verified first):**

1. **Stage 1 (this row's first change): the filter only.** One log metric
   filter on `/tickvault/<env>/metrics`,
   `tv-<env>-log-lines-dropped-shipped`, pattern
   `{ $.tv_log_lines_dropped_total = * && ($.sink = "app_log" || $.sink = "errors_jsonl") }`,
   writes the DERIVED metric `tv_log_lines_dropped_shipped_total` (value
   `$.tv_log_lines_dropped_total`, `host` dimension, no `default_value`). A
   distinct derived name, as in `seal-drop-alarm.tf`, so a later EMF selection
   of the raw name can never be counted twice. No alarm changes.
2. **Gate before stage 2 (measured, not assumed).** With AWS credentials:
   Logs Insights on `/tickvault/prod/metrics`,
   `filter ispresent(tv_log_lines_dropped_total) | stats count(*) by sink`,
   must show rows for `app_log` and `errors_jsonl`; and SampleCount of
   `tv_log_lines_dropped_shipped_total` over a window while the box runs must
   be > 0 (the boot-zero seeds publish a 0 every scrape, so a nonzero count
   proves the slice matches). If the first query shows no `sink` field, stop:
   the fallback is a second counter in Rust, with its own plan.
3. **Stage 2: the alarm switches** `metric_name` to
   `tv_log_lines_dropped_shipped_total` and nothing else (applied outside
   09:00–15:40 IST). **Stage 3 (optional):** the raw name leaves the EMF
   selector, only after stage 2 is applied.

**Drops on box-local files still surface.** Every new drop logs one `warn!`
naming the sink into the shipped app log (unless `app_log` itself is the sink
dropping, which still pages), and the raw per-sink series stays in
`/tickvault/<env>/metrics` for Logs Insights.

**Guards (stage 1).** `crates/app/tests/log_drop_alarm_shipped_sinks_guard.rs`
pins the slice equal to the files the agent ships, keeps the unshipped sinks
out, ties each sliced label to the writer that registers it, pins the filter
shape, and requires both labels seeded at 0 at boot.
`crates/app/tests/alarmed_counters_are_seeded_guard.rs` carries the derived
name in `DERIVED_SLICE_FILTER_METRICS` and checks its source is seeded for
each sliced label.

**Honest cost (AWS list price):** stage 1 adds one filter-derived custom
metric, **+$0.30/month**; filters are free. Stage 3 removes one EMF name
(−$0.30), so the net is **$0** after stage 3, and +$0.30 stays if stage 3 is
skipped. Metric filters on `/tickvault/<env>/metrics` go from 60 to 61
(55 loss-group plus five single filters; the AWS limit is 100 per log group).
Recorded in `aws-budget.md` "COST NOTE 2026-10-10".

**NOT claimed:**
- That the CloudWatch agent writes the Prometheus label as a top-level `sink`
  field in the metrics log. No house slice (seal-drop `$.kind`, loss-group
  `$.reason`) has been live-verified on that point. If it does not, the filter
  never matches and, once stage 2 lands, a `notBreaching` alarm would stay
  green forever. That is why stage 2 waits on the measured gate above.
- That counters reach the metrics log as per-scrape deltas (the §2.10
  residual). If they were cumulative, the page would repeat each period after
  the first real drop until restart: loud, not silent.

**Residual, not a regression:** drops before the agent's first scrape at boot
(the most log-heavy minute) become the dropped baseline sample and never page;
that was already true of the raw sum.

**What a PR that violates §2.9-i looks like (REJECT):**
- Widens the slice to a sink whose file is not shipped to CloudWatch, without
  a dated row here first.
- Points the alarm back at the raw all-sink sum `tv_log_lines_dropped_total`.
- Adds a `sink` dimension, or splits the page into per-sink alarms.
- Adds `ok_actions`.
- Drops the boot-zero seed for `app_log` or `errors_jsonl`.
- Filters the drop `warn!` line instead of the scrape (that line rides the same
  lossy sinks it reports on).
- Seeds the derived name `tv_log_lines_dropped_shipped_total` in Rust.
- Removes the raw name from the EMF selector before the alarm reads the
  derived metric and a match has been measured.
- Switches the alarm in the same change that adds the filter.

## §2.10 — 2026-10-05: six LOSS-GROUP pages over counters that were counted and reached no one (audit H1, N3)

**The operator's answer, as recorded by the platform:** Parthi, 2026-10-05
04:00:50Z, tapped option A **"Turn on"** on a decision card in the project
chat whose question read *"Turn on the six extra phone alarms (H1) and the N3
counters?"*. Option A's consequence read *"The audit thread adds them to PR
#2022, which costs about $2.40 a month and stays well under the 15k INR cap."*
The card was posted because a general "go ahead" did not name this change;
the tap does.

The six alarms are the six groups the 2026-10-04 audit's H1 inventory
proposed, and N3 (socket-audit write failures, WAL and seal sync failures) is
carried by groups 3 and 4. The tap answers an ENUMERATED, priced ask, so it is
accepted in the same shape as §2.9. It authorizes the pages below and nothing
wider. This dated row is the §3 record, written in the same change as the
terraform (`deploy/aws/terraform/loss-group-alarms.tf`) and before it can
deploy.

**Why these.** Every counter below already counts a refusal, a drop or a
failure on the box, and before this change none reached CloudWatch: some log a
coded line that no filter reads (AUDIT-WS-01, STORAGE-GAP-03, AUDIT-06,
AGGREGATOR-SEAL-01), some log at `warn!` (the WAL sync failure), some log
nothing. Grouped by what the operator DOES, as in §2.9.

**Route, and why it is cheaper than §2.9.** No EMF name is added. Each
counter already ships as a plain JSON event to `/tickvault/<env>/metrics`
every 60 s scrape; one log metric filter per counter extracts its per-scrape
delta into ONE derived metric per group (a distinct `tv_loss_*` name, never a
raw counter name, per the seal-drop naming rule). 55 filters (filters are
free; the log group holds about 60 of its 100), 6 derived metrics, 6 alarms.

| Alarm | Derived metric | Counters (summed) | Fires when | Telegram line |
|---|---|---|---|---|
| `tv-<env>-market-data-refused` | `tv_loss_market_data_refused_total` | `tv_dhan_ws_close_drain_discarded_total`, `tv_feed_aux_rows_refused_total`, `tv_spill_free_probe_blind_total` (`tier = "depth"` only; the tick tier writes blind, which is not loss), `tv_tick_spill_replay_lines_rejected_total`, `tv_candle_int_self_heal_refused_total`, `tv_top_volume_rank_rows_discarded_total`, `tv_top_volume_rank_append_failed_total` | ≥ 1 in one 300 s period | "🔷 DHAN: some received market data could not be saved and was set aside or refused — part of the record is missing" |
| `tv-<env>-subscription-coverage-lost` | `tv_loss_subscription_gap_total` | `tv_dhan_dial_incomplete_total` (`stage = "spawn_skipped"` only), `tv_dhan_ws_subscribe_dispatch_failed_total`, `tv_dhan_ws_topup_failed_total`, `tv_dhan_ws_swap_failed_total`, `tv_dhan_ws_swap_timeout_total`, `tv_depth_rebalance_swaps_refused_total` (`reason` = `no_socket`, `channel_full` or `channel_closed` only), `tv_dhan_depth_universe_failed_total` (`reason = "empty_selection"` only) | ≥ 1 in one 300 s period | "🔷 DHAN: some planned price or depth connections did not start or did not take their contracts — those contracts are getting no data" |
| `tv-<env>-audit-rows-lost` | `tv_loss_audit_rows_total` | `tv_ws_event_audit_write_errors_total`, `tv_feed_gap_audit_write_errors_total`, `tv_ws_event_audit_dropped_total` (every `reason` except `live_feed_forward`, which already pages through HOT-PATH-02), `tv_order_update_ws_audit_dropped_total`, `tv_dhan_feed_xverify_persist_errors_total`, `tv_dhan_live_xverify_audit_rows_discarded_total`, `tv_tf_verify_audit_rows_discarded_total`, `tv_audit_spill_refused_rows_total`, `tv_audit_spill_quarantined_rows_total`, `tv_audit_spill_replay_failed_total`, `tv_pnl_audit_persist_errors_total`, `tv_order_leg_pnl_persist_errors_total`, `tv_order_leg_pnl_dropped_total`, `tv_order_alert_dropped_total` | ≥ 1 in one 300 s period | "Some audit history rows could not be saved — there is a gap in the record" |
| `tv-<env>-durability-sync-failing` | `tv_loss_durability_sync_total` | `tv_wal_fsync_errors_total`, `tv_seal_spill_sync_failed_total`, `tv_seal_unwritten_mark_errors_total`, `tv_wal_deferred_depth_persist_failed_total`, `tv_wal_applied_watermark_persist_failed_total` | ≥ 1 in 2 of 3 consecutive 300 s periods | "The server could not confirm saved data to disk — a power cut now could lose the newest data" |
| `tv-<env>-order-path-dropped` | `tv_loss_order_path_total` | `tv_order_update_frames_dropped_total`, `tv_order_update_hollow_decode_total`, `tv_order_update_receiver_lagged_total`, `tv_mark_forward_dropped_total`, `tv_order_runtime_mark_producer_lost_total`, `tv_oms_unknown_segment_fills_refused_total`, `tv_risk_fill_rejected_total`, `tv_oms_fill_price_rejected_total`, `tv_oms_order_book_full_total`, `tv_order_runtime_sid_refused_total`, `tv_oms_order_aliases_refused_total`, `tv_oms_correlations_refused_total` | ≥ 1 in one 300 s period | "🔷 DHAN: an order update, fill or price meant for the order system was dropped or refused — check the order book" |
| `tv-<env>-safety-bound-or-monitor-blind` | `tv_loss_bound_or_blind_total` | `tv_spot_price_store_refused_total`, `tv_prev_close_store_refused_total`, `tv_volume_leaderboard_refused_total` (`reason` = `capacity` or `window_bar_missing` only), `tv_depth_view_dropped_refused_total`, `tv_depth_view_held_today_refused_total`, `tv_wal_lag_tracker_refused_total`, `tv_spill_dir_health_check_failed_total`, `tv_resource_monitor_probe_failed_total`, `tv_oom_monitor_probe_failed_total`, `tv_ws_activity_watchdog_panicked_total` | ≥ 1 in one 300 s period | "A size limit was reached or a health check could not read the server — something may be going unwatched" |

All six: `treat_missing_data = notBreaching`, NO `ok_actions` (a delta
returning to zero never brings a row back), `host` dimension only, NOT
market-hours gated (dials, audit writes and syncs all run outside the
session too, and a dial that fails at 08:55 costs the session that follows).
The durability alarm alone waits for 2 of 3 periods, because a sync is
retried on the next attempt and one transient device error is not the page;
a device that keeps failing is.

**Left out on purpose, with the reason (each was in the H1 inventory):**
- `tv_wal_fsync_inline_fallback_total` — every clean shutdown increments it
  (the syncer is stopping, so the closing segment is synced inline). It is a
  wait, not a failed sync.
- `tv_depth_rebalance_swaps_refused_total` reasons `ack_pending`, `not_held`
  and `rotation_halted` — the first two are retried the next minute by
  design, the third follows an 805, which already pages.
- `tv_dhan_dial_incomplete_total` stage `gave_up_outstanding_sockets` and
  `tv_dhan_depth_universe_failed_total` reason `partial_selection` — both can
  happen on a normal morning (a depth-200 mover that never resolves on a flat
  open; a 09:00 attach with no traded stock option yet).
- `tv_risk_mark_capacity_refused_total` — refused only for an instrument with
  no position, whose mark is never read.
- `tv_orphan_position_watchdog_fetch_failures_total` — that path already sends
  its own Telegram line.
- The two merges into existing alarms and the two optional alarms on
  already-selected metrics (about $0.80 more) — not on the card.

Every counter in a group is registered at 0 at boot for every label value its
emit sites use (`main.rs`, or beside the emit site where a seed already ran
before the first possible increment), so the CloudWatch agent's dropped first
sample is the zero, not the incident. Ratchet:
`crates/app/tests/alarmed_counters_are_seeded_guard.rs`
(`every_loss_group_filter_counter_is_registered_at_boot`).

**Honest cost (AWS list price, ap-south-1):** 6 derived metrics at **$0.30
per metric per month** = $1.80, and 6 alarms at **$0.10** = $0.60. Metric
filters are free. Total **$2.40/mo**, the figure on the card; derived metrics
bill only for hours with datapoints, so this is an upper bound. The budget was
NOT read live (the session that wrote this could not run a CloudWatch query);
the standing ceiling is $150 per Quote 23.

**NOT claimed:**
- That every page means data was lost. The bound-or-blind and coverage rows
  can mean a contract or a monitor went unwatched; the durability row means a
  power cut COULD lose data, not that it did.
- That none of these counters moves on a healthy production day. No
  CloudWatch baseline was read for any of the 55. A counter that turns out to
  tick daily is itself a finding (a probe that is always blind, a cap that is
  always hit) and needs its own dated row to slice out.
- That the delta model is live-verified for the metrics log group. It is the
  same residual `seal-drop-alarm.tf` records: if the field ever proved
  cumulative, Sum overcounts and pages too eagerly (loud, never silent).

**What a PR that violates §2.10 looks like (REJECT):**
- Adds `ok_actions` to any of the six, or a dimension beyond `host`.
- Publishes a group under a raw counter name instead of its `tv_loss_*` name.
- Splits a group into one alarm per counter without a dated row here.
- Lowers the durability alarm to a single period.
- Drops the boot-time zero registration of any counter in a group.
- Adds a counter to a group, or widens a slice, without a dated row here.

## §2.10-a — 2026-10-11: more counters join the six loss-group pages (no new page)

**The owner's answer, as recorded by the platform:** 2026-10-11 10:26 UTC, the
owner tapped **"Logs and alarms"** on the card *"Prepare which AWS cost changes
from the audit as code?"*. The option text read: *"I write the S3 log export
and fold the uncovered counters into the existing loss pages; no standby."*
This dated row is the §3 record, written in the same change as the terraform
(`deploy/aws/terraform/loss-group-alarms.tf`, `deploy/aws/terraform/log-export.tf`).

**What changed in the pages.** Fourteen more counters feed the six §2.10
pages. No new alarm, no new derived metric, no new dimension, no `ok_actions`,
no EMF name. Each counter gets one log metric filter on
`/tickvault/<env>/metrics`, into its group's existing `tv_loss_*` metric. The
pages now sum 69 counters (55 before). Filters on that log group go from 61 to
75 of the 100 AWS allows per log group.

| Page | Counters added |
|---|---|
| `tv-<env>-market-data-refused` | `tv_top_volume_snapshot_refused_total` (every `reason` except `label_unavailable`, which keeps the row with a blank display name), `tv_dhan_ws_frame_refused_total` (`reason = "oversize"` only; `transport` is every ordinary socket reset) |
| `tv-<env>-subscription-coverage-lost` | `tv_dhan_pool_budget_refused_total`, `tv_instance_lock_dial_refused_total` |
| `tv-<env>-durability-sync-failing` | `tv_seal_dlq_sync_failed_total` |
| `tv-<env>-order-path-dropped` | `tv_oms_order_budget_refused_total`, `tv_oms_dh904_exhausted_total`, `tv_oms_unknown_order_segment_refused_total`, `tv_oms_stop_all_refusals_total`, `tv_risk_mark_rejected_total` |
| `tv-<env>-safety-bound-or-monitor-blind` | `tv_day_ohlc_tracker_refused_total`, `tv_tick_gap_tracker_refused_total`, `tv_day_ohlc_reset_failures_total`, `tv_http_client_build_failed_total` |

Each added counter is registered at 0 at boot for every label value its emit
sites use, in `crates/app/src/main.rs` beside the §2.10 seeds. Ratchet:
`crates/app/tests/alarmed_counters_are_seeded_guard.rs`
(`LOSS_GROUP_FILTER_COUNT` = 69).

**Left out, with the reason:**
- `tv_dhan_ws_topup_budget_exhausted_total`: a top-up that stops at its wire
  budget is routine; the cut contracts are re-offered at the next top-up
  (`error-code-alarms.tf` records it as ordinary and non-paging).
- `tv_dhan_ws_topup_refused_total`: refused contracts are un-marked and
  offered to a socket with room on the next attempt, and the backup subscribe
  is refused at its cap by design.
- `tv_instance_lock_renew_failed_total`: one failed renewal is retried every
  30 s and escalates only on consecutive failures; a lost lock shows up as
  `tv_instance_lock_dial_refused_total`, which is folded.
- `tv_instance_lock_clock_skew_refused_total`: the refusal returns "already
  held", and the existing `DualInstanceDetected` Telegram line already pages
  that after the patience window.
- `tv_disk_pressure_probe_failed_total`: one failed poll is retried; a probe
  blind for the full window already pages through `STORAGE-GAP-05`
  (`source = "pressure_probe_failing"`).
- `tv_stall_detector_starved_total`: it increments on every boot with the live
  lane on (its input is always empty), so it would page every morning.
- `tv_oms_reconcile_corrections_skipped_total`: a terminal local order that
  ignores a later broker status is the state machine working; not known to be
  zero on a normal day.
- `tv_oms_orphan_fill_updates_total`: an order placed outside tickvault on the
  same account produces it; not known to be zero on a normal day.
- `tv_errors_summary_refresh_failed_total`: a local helper file, retried each
  minute; its read can race the hourly log rotation. Not a loss.
- `tv_tf_verify_query_failures_total`: `budget_exceeded` adds the count of
  unchecked instruments and can fire on a large universe; not known to be zero
  on a normal day.
- Already paged by another alarm (not folded, never double-paged):
  `tv_wal_shed_frames_lost_total`, `tv_ws_frame_spill_unflushed_lost_total`,
  `tv_wal_replay_truncated_segments_total`, `tv_wal_replay_abandoned_bytes_total`,
  `tv_wal_lost_fate_unknown_total`, `tv_wal_prune_refused_unapplied_total`,
  `tv_wal_replay_ack_wait_timeouts_total`, `tv_feed_gap_audit_dropped_total`,
  `tv_depth_dial_refused_after_805_total`, `tv_seal_escalation_inline_stall_total`.
- Forbidden here: `tv_dhan_live_xverify_audit_rows_abandoned_total`
  (no-REST lock §12.15.8: a deliberate stop at the deadline never counts as a
  loss) and `tv_exit_commands_dropped_total` (the exit-order lockout keeps that
  layer log-sink-only).
- Excluded by §2.10 already: `tv_risk_mark_capacity_refused_total`,
  `tv_orphan_position_watchdog_fetch_failures_total`.
- Not checked in this change, so not folded: the remaining counters of the
  2026-10-04 audit inventory (normal or not a loss, dead or frozen, or not yet
  verified). Each needs its own check and a dated row here.

**The S3 log export is a data copy, not a page.** The same tap covers
`deploy/aws/terraform/log-export.tf`: CloudWatch Logs subscription filters send
every event of `/tickvault/<env>/app` and the 12 terraform-managed Lambda log
groups through two Kinesis Firehose streams into `s3://tv-<env>-cold/logs/app/`
and `logs/lambda/`. It adds no alarm, no metric and no Telegram line. The
metrics log group is not exported. Nothing is deleted: the Firehose role has no
Delete, lifecycle or versioning action, and `logs/` falls under the bucket's
existing never-expire tiering rule. Ratchet:
`crates/common/tests/log_export_wiring_guard.rs`.

**Honest cost:** the pages cost **$0**: filters are free, and no metric, alarm
or EMF name is added. The export is priced in `aws-budget.md` "COST NOTE
2026-10-11" (Assumed, not read live).

**NOT claimed:**
- That no added counter moves on a healthy day. No CloudWatch baseline was
  read for any of the fourteen.
- That the live account has room for the subscription filters (AWS allows two
  per log group; none was read).
- That Firehose delivery is watched. A delivery failure goes to its error log
  and `logs-errors/` and pages no one; a page needs its own dated row.

**What a PR that violates §2.10-a looks like (REJECT):**
- Changes any §2.10 rule (every §2.10 REJECT row stands unchanged).
- Folds a counter that another alarm already pages.
- Folds `tv_dhan_live_xverify_audit_rows_abandoned_total` or
  `tv_exit_commands_dropped_total`.
- Takes the metric filters on `/tickvault/<env>/metrics` past 95.
- Adds a page, an alarm or `ok_actions` for the S3 log export, or gives the
  Firehose role a Delete, lifecycle or versioning action, without a dated row
  here.

**2026-10-22 note (plan item 62, operator Quote 34; a removal, not a new page):**
four loss-group filter rows left `deploy/aws/terraform/loss-group-alarms.tf`
with the code whose counters they read, because the `top_volume` writer, its
snapshot projection and the volume leaderboard were deleted:
`top-volume-rows-discarded`, `top-volume-append-failed`,
`top-volume-snapshot-refused` (group `market_data_refused`) and
`volume-leaderboard-refused` (group `bound_or_blind`). Their boot seeds in
`main.rs` went in the same change, as did the `tier="top_volume"` label of
`tv_spill_free_probe_blind_total` and the `writer="top_volume"` label of the
offload-shutdown counter. No page, alarm, group or slice was added or widened;
the two group descriptions now count six and thirteen counters.

## §2.11 — 2026-10-06: `RISK-GAP-03` re-arms after each silence episode (no new page)

Owner, 2026-10-06: "Go ahead with whatever you want dude", and on the
recommended-fixes list, "See do everything whatever is recommended dude okay?".

**What was wrong (Verified from code, `crates/app/src/dhan_feed_stack.rs`):** the
30-second silence arm counted never-ticked contracts inside "silent". Far
option strikes that never trade keep that count above zero all day, so after
the first page the episode never ended, the latch never cleared, and a
contract that went quiet later in the session never paged. The page this file
already allows (one per episode, `RISK-GAP-03` log filter) had quietly become
one per day.

**What changed:** the arm pages when a contract that HAD ticked goes quiet
(`silent − never`), and reports never-ticked contracts once per session.
`silence_scan_pending` holds the rule; the existing 30-minute cooldown,
continuous-session gate, holiday gate and the dead-class report are
unchanged. Pinned by
`a_contract_going_quiet_mid_session_pages_although_far_strikes_never_ticked`
and `silence_scan_pending_truth_table`.

**Allowed set unchanged:** no new code, alarm, filter, metric, dimension or
`ok_actions`. The page can now fire more than once a day, at most once per 30
minutes, which is what §2.3's "one per episode" always said. Cost unchanged.

**What a PR that violates §2.11 looks like (REJECT):**
- Counts never-ticked contracts toward re-arming the page again, so far
  strikes latch it for the day.
- Removes the 30-minute cooldown or pages never-ticked contracts every scan.

## §2.12 — 2026-10-06: an 808 refreshes the token once before it parks (no new page)

Owner, 2026-10-06: "Go ahead with whatever you want dude", and on the
recommended-fixes list, "See do everything whatever is recommended dude okay?".
Owner, 2026-10-10: "Why idle go ahead fully". *(Numbered §2.12 because §2.11
was taken the same day by the `RISK-GAP-03` re-arm; the spec that ordered this
section called it §2.11.)*

The policy lives in the scope lock, section "2026-10-06 — 808 REFRESHES THE
TOKEN ONCE BEFORE IT PARKS". What it changes for pages and alarms:

- **(i)** `dhan-socket-parked` fires on an 808 only at the TERMINAL park (the
  refreshed token was rejected too, or a cap tripped), no longer on the first
  808. Its alarm definition, its `host`-only dimension and its lack of
  `ok_actions` are unchanged; only its description text changes, and the same
  for the every-socket-gone alarm's description (806/810, or an 808 that a
  refreshed token did not cure).
- **(ii)** The family-(3) `AuthenticationFailed` body sent from
  `force_renewal_unless_replaced` changes from "(code 807)" to wording that
  covers 807, 808 and 809 and still names Dhan. Same site, same once-per-token
  latch.
- **(iii)** A self-healing main-feed 808 inside 09:15–15:30 can still push
  `tv_dhan_ws_main_reconnect_recovery_max_ms` past the threshold of the
  existing `dhan-main-reconnect-slow` alarm, exactly as an 807 can today.
- **(i) note, 2026-12-24:** the socket-parked alarm's description and its
  Telegram sentence said a parked socket returns only on a process restart.
  That is false for a 805 on a market-data socket: since 2026-10-02 (scope
  lock, "DEPTH SOCKETS RECOVER ON THEIR OWN AFTER 805" and the main-feed probe)
  the app tests it again by itself. Both texts now say so. Wording only: same
  alarm, metric, threshold, dimension and no `ok_actions`; the body still names
  Dhan.
- **(iv)** No new alarm, page, EMF name or metric filter. `reason="auth_rejected"`
  rides the existing reconnect counter, and the new
  `tv_token_renew_failure_reused_total` is a plain Prometheus counter that is
  NOT EMF-selected.

**What a PR that violates §2.12 looks like (REJECT):**
- Adds `ok_actions`, or any dimension beyond `host`, to `dhan-socket-parked`.
- Adds a separate page for a first (self-healing) 808.
- EMF-selects `tv_dhan_ws_reconnect_total{reason="auth_rejected"}` as its own
  series or `tv_token_renew_failure_reused_total`.

## §2.13 — 2026-10-10: per-kind frame-silence redials (no new page; how they meet the deaf and reconnect-slow pages)

Owner, verbatim, each with its own date:

- 2026-10-06: "Go ahead with whatever you want dude"
- 2026-10-06: "See do everything whatever is recommended dude okay?"
- 2026-10-10: "Why idle go ahead fully"

(§2.12 is reserved by a parallel branch; this row takes the next free number.)

**What changed (full rule: `websocket-connection-scope-lock.md` "2026-10-10 —
PER-KIND FRAME-SILENCE THRESHOLDS"):** a main-feed or depth-20 socket can be
redialled after 60 / 90 s of silence when two same-kind siblings are live, and
a depth-200 socket is redialled on a 900 s backstop (was 300 s) or a cross-feed
check. The fast paths ship in SHADOW mode (count only).

**Allowed set unchanged.** No new code, alarm, filter, EMF name, dimension or
`ok_actions`:

- `dhan-worst-socket-deaf` stays at 600 s, period 300 s, `Maximum`,
  evaluation 1.
- `dhan-main-reconnect-slow` stays at 15,000 ms.
- `tv_dhan_ws_frame_silence_redial_total`,
  `tv_dhan_ws_frame_silence_would_redial_total`,
  `tv_dhan_ws_data_silence_request_stale_total` and
  `tv_dhan_ws_conn_frame_gap_max_secs` are local `/metrics` only, seeded at 0,
  and in no EMF selector.

**Recorded interactions (no change made for them):**

- Once the fast path is flipped to `act`, a fast redial feeds main-feed
  reconnect-recovery samples earlier. A healthy socket gets a frame pushed on
  subscribe, so its sample is about 2 s. A sample of 15 s or more means the
  redial did not cure the socket, which is what the reconnect-slow page is
  for.
- Pre-existing, not fixed here: while the drain sheds all depth
  (`ShedLevel::AllDepth`), the depth-20 last-tick stamps the deaf gauge reads
  stop moving, so `dhan-worst-socket-deaf` can page on healthy depth-20
  sockets. Fixing that changes a page and needs its own dated row.
- A deaf depth-200 socket whose contract the main feed does not track now
  waits 900 s, and depth-200 is not on the deaf gauge, so nothing pages for
  it (the same as before for depth-200; only the redial is later).

**What a PR that violates §2.13 looks like (REJECT):**
- Lowers `dhan-worst-socket-deaf` below 600 s, or edits either alarm's
  `alarm_description`, without a further dated row here.
- Ships any of the four new series to CloudWatch (EMF selector, filter or
  alarm) without a dated row here.

## §2.14 — 2026-10-22: the alarm review under Quote 37 removes five pages and gates one (depth switched off; one alarm that watched nothing)

Owner, 2026-10-21, verbatim (full record and REJECT list:
`daily-universe-scope-expansion-2026-05-27.md` §0 Quote 37): *"i believe alogn
with evryhtign these also can be doen right dude ? except clouwatch dashbaord
dude am i right due tlel me dudeokay?"*, quoting the rows "remove alarms that
watch switched-off parts, remove metrics for removed features, fewer alarms
overall 127 → about 60". Quote 37 keeps every paging family in this file
unless this file records the removal first. This is that record. The per-alarm
review, one row per alarm, is `docs/audits/2026-10-alarm-review.md` (plan item
65).

| Alarm | Family / section | What it watched | Why it goes | What still covers the failure |
|---|---|---|---|---|
| `tv-<env>-depth-steering-stalled` | (5), §2.3 2026-08-26 | the depth steering loop's heartbeat age (`tv_depth_rebalance_age_secs`, `breaching`, in the market-hours gate) | depth-20 and depth-200 are switched off (`websocket-connection-scope-lock.md` "2026-10-21 — DEPTH-20 AND DEPTH-200 ARE SWITCHED OFF"); the loop never starts, and the app publishes a fake 0 only to keep this alarm quiet | nothing is needed while depth is off; the main feed has `dhan-no-ticks-flowing`, `market-hours-liveness-missing` and `dhan-worst-socket-deaf` |
| `tv-<env>-depth-rescue-abandoned` | (5), §2.3n | depth rescue rows abandoned at shutdown | no depth row is written while depth is off | `tick-rescue-abandoned`, `offload-writer-shutdown-incomplete`, `wal-spill-shutdown-incomplete` for the live writers |
| `tv-<env>-dhan-depth-new-contract-blank` | (5), §2.6 | share of new depth subscriptions silent after 2 minutes | no depth contract is subscribed while depth is off | nothing is needed while depth is off |
| `tv-<env>-errcode-ws-gap-02-swap-emptied-socket` | (5), §2.3m | a depth swap that unsubscribed the old contract and failed to subscribe the new one (`WS-GAP-02`, `source = "swap_emptied_socket"`) | the swap runs only on depth sockets, which are switched off, so the filter cannot match | nothing is needed while depth is off; the main feed's `Resubscribe` has no production sender |
| `tv-<env>-order-fill-lag-high` | §2a order side | `tv_order_fill_lag_seconds`, which has NO emit site anywhere and ships with `actions_enabled = false` | it could page nobody and measured nothing (recorded dead since 2026-08-25; the deletion recipe was written at the alarm) | `orders-rejected`, `order-path-dropped`, `order-audit-chain-loss`; a fill-lag alarm returns with its emitter at Phase-1 |
| `tv-<env>-dhan-depth-token-minter-errors` | §10.9 depth account (not a §2 family) | errors of the depth-account token minter | GATED, not deleted: `count = var.dhan_depth_account_enabled ? 1 : 0`, the same switch as its schedule and its not-invoked alarm; the depth account is off, so the function never runs | the alarm comes back with the flag |

**⚠ CORRECTED 2026-12-24 — two reasons in the table above are not true as
written; no row, alarm or page changes.**

- `depth-rescue-abandoned`: "no depth row is written while depth is off" is
  false. The dedicated depth sockets write nothing, but the 5-level books inside
  the main feed's Full packets are still written, tens of millions of rows a day
  (16,536,128 in one hour, `market_depth_book` 2026-12-23T11). Real loss there
  still pages: since 2026-11-07 the rows with no raw-log copy are counted on
  `tv_ticks_lost_total{source="depth_rescue_abandoned"}`, which the existing
  `ticks-lost-spill` alarm reads, and the rest replay from the raw log.
- `errcode-ws-gap-02-swap-emptied-socket`: "`Resubscribe` has no production
  sender" is out of date. The reconcile executor (`subscribe_reconcile.rs`) can
  send it, off by default (`subscribe_reconcile_auto_resubscribe = false`).

Metrics that leave the EMF selector with them (their only reader was a
removed alarm): `tv_depth_rebalance_age_secs`, `tv_depth_rescue_abandoned_total`,
`tv_depth_first_packet_arrived_total`, `tv_depth_first_packet_silent_total`
(about $1.20/mo). The counters stay in the app's local `/metrics`.

**Kept, deliberately:** every alarm on tick loss, feed down, token failure,
disk filling, the spend stop, and the SEBI/audit loss groups. Turning depth
back on (`[dhan_universe] depth_sockets_enabled = true`) must restore the four
depth pages and the four selector names in the same change.

**What a PR that violates §2.14 looks like (REJECT):**
- Turns depth on without restoring the four depth pages and their four
  selector names in the same change.
- Uses this row to remove any alarm not in the table above (each further
  removal needs its own review row and, for a paging family here, its own
  dated row).
- Re-adds `order-fill-lag-high` without a production emitter for its metric.
- Deletes the depth-account minter's errors alarm instead of gating it.

## §2.15 — 2026-10-30: the market-hours gate also arms on a calendar Muhurat date (no new page)

Owner, Fri 2026-10-30 ~12:00 IST, verbatim (relayed by the coordinator
session): *"go ahead and fix the muhurat risk dude"*. The risk named: the
2026-11-08 Muhurat session is a SUNDAY, and the market-hours gate's open
(09:20 IST) and close (15:40 IST) crons are MON-FRI, so every gated alarm
(`ALARM_NAMES`, including `market-hours-liveness-missing` and
`dhan-no-ticks-flowing`) stayed disarmed through the session: a dead app
reached nobody.

| Item | What §2.15 does |
|---|---|
| Source of the session | `config/base.toml` `[[trading.muhurat_trading_dates]]` `session_start_ist` / `session_end_ist` (the one source); terraform `var.muhurat_sessions` must equal it (`muhurat_window_wiring_guard.rs`) |
| Arming | per Muhurat date with published times: ONE dated EventBridge open at session start + 20 min (the regular day's 09:00 → 09:20 offset, so the no-ticks alarm never reads the app's uptime before the first tick, the reason the 2026-10-26 L4 pass left this undone) and ONE dated close at the session end, on the SAME gate Lambda, same holiday-marker and instance-state checks |
| What the Muhurat open arms | `ALARM_NAMES` less the three weekday-only did-it-run alarms (`deploy-watchdog-not-invoked`, `market-open-readiness-not-invoked`, `boot-heartbeat-gate-not-invoked`), passed as the event's `skip_alarms` (`market_hours_gate::alarms_to_open`, a subset only, never a widening): their Lambdas run MON-FRI, so on a Sunday their `Invocations < 1`, breaching, would page for a check that correctly did not run |
| Pages | none new: the same alarms, the same Telegram path, the same wording |
| Cost | 2 Lambda invokes per Muhurat date (free tier); no alarm, metric, filter or EMF name added |

2026-11-08 (times Assumed from press reports of NSE/CMTR/76941): session
14:05–15:40 IST, so the gate arms at 14:25 IST and disarms at 15:40 IST.

**What a PR that violates §2.15 looks like (REJECT):**
- Adds an alarm family, a page, an `ok_actions`, a metric filter or an EMF
  name under cover of the Muhurat arming.
- Arms on an ordinary weekend or a weekday holiday (only a date listed in
  `[[trading.muhurat_trading_dates]]` with published times), or by a weekly
  weekend cron instead of a dated rule.
- Arms the three weekday-only did-it-run alarms on a Muhurat date, or lets
  `skip_alarms` add a name that is not in `ALARM_NAMES`.
- Opens earlier than session start + 20 minutes, or types the session times in
  terraform without the same change in `config/base.toml`.

**Note (2026-11-11, operator Quote 53 alarm review, §2.21):** two of the three did-it-run alarms named above (`deploy-watchdog-not-invoked`, `market-open-readiness-not-invoked`) were removed, so they are no longer in `ALARM_NAMES` and the Muhurat open skips only `boot-heartbeat-gate-not-invoked`, which the review KEPT (it watches the gate that arms the kept `boot-heartbeat-missing`). The rows above still bind: every did-it-run alarm in `ALARM_NAMES` must be in the open's `skip_alarms`, and a skip list naming a removed alarm is a terraform error, not a fix.

## §2.16 — 2026-11-06: two pages made quieter (`questdb-disconnected`, `RISK-GAP-03`; no new page)

**The owner's decision (2026-11-06 decision card, option label verbatim):**

> **"Yes, quieter (Recommended)"**

The card read: questdb-disconnected fires on 3 bad minutes out of 5;
RISK-GAP-03 clears 5 minutes after the condition ends. Approved by Parthiban,
2026-11-06 ("go ahead fix everything dude approved"), plan PR AL item AL-3.
Recorded here BEFORE the terraform, per the rule-file-first law.

| Alarm | Before | After (2026-11-06) |
|---|---|---|
| `tv-<env>-questdb-disconnected` (`app-alarms.tf`) | `Maximum > 30` s in any single 60 s period (`evaluation_periods = 1`) | `evaluation_periods = 5`, `datapoints_to_alarm = 3`, period 60 s: 3 bad minutes out of 5 |
| `tv-<env>-errcode-risk-gap-03` (`error-code-alarms.tf`) | period 3600 s: one emit held ALARM for up to an hour | period **300 s**: the alarm clears 5 minutes after the last emit |

Unchanged: the threshold, statistic and `ok_actions` of `questdb-disconnected`;
the `RISK-GAP-03` filter pattern, threshold 1, `ok_recovery = false`, the
emit side's 30-minute `SILENCE_PAGE_COOLDOWN_SECS` between pages, and §2.11.

**Cost:** zero. No alarm, metric, filter or EMF name added.

**Honest limit (review, 2026-11-06).** The 30-minute cooldown covers only the
per-instrument silence page. Two other coded `RISK-GAP-03` lines share the
filter and can page on their own, each already bounded: the dead-class report
(edge-latched once per class per episode, inside the continuous session) and
the detector-blind line (once per process, when the silence detector's slot
table refuses an instrument). So with the 300 s window the alarm can enter
ALARM more than once in 30 minutes when those coincide with a silence page.
They are deliberately NOT put behind the silence cooldown: a dead index class
must never wait 30 minutes behind an unrelated silence page.

**What a PR that violates §2.16 looks like (REJECT):**
- Lowers `questdb-disconnected` back to a single bad minute, or below 3 of 5,
  without a further dated row.
- Raises the `RISK-GAP-03` period above 300 s, adds an OK page to it, or removes
  the emit side's 30-minute cooldown (which is what keeps a 300 s window from
  bringing back the 2026-08-14 burst).

## §2.17 — 2026-11-08: the replay frame-cap line is quiet only on a planned evening restart; a lost replay row gets its own page source (no new page)

**The owner's decision (2026-11-08 decision card, option label verbatim):**

> **"Quiet on planned restarts (Recommended)"**

The card read, verbatim: *"Only the planned evening restart logs it quietly
(still counted and visible in logs). Any other start that hits the limit still
pages you, and a real data problem always pages."* Recorded here BEFORE the
code, per the rule-file-first law. Plan: `active-plan-audit-2026-10-20.md`,
item PR RD.

**Why (Verified from the CloudWatch log group `/tickvault/prod/app`, 7–8 Nov
2026, and the code at `origin/main` 7205ad002):** every boot replays ONE
512 MiB batch (about 3.5 million frames, 5 segments) and the per-boot frame cap
(`WAL_REPLAY_MAX_FRAMES_PER_BOOT`, 3,000,000) is checked only before a pass,
so every catch-up round after the boot pass is refused at round 0 with an
ERROR `WS-SPILL-01` `source = "replay_frame_cap"`. That ERROR matches the
`ws-spill-01` filter (`$.code = "WS-SPILL-01" && $.level = "ERROR"`, one line
pages), whose description says "disk I/O error", which is wrong for this case.
On a restart the evening drain planned on purpose (Quote 41's longer catch-up
clock, and the 5x frame cap PR RD builds), reaching the cap is the expected
end of that boot's slice, not a fault. Separately, the ack check refuses at
once when any replayed row landed nowhere (a full depth spill on 7 Nov and at
the 8 Nov Muhurat boot), but the line says `replay_ack_wait_timeout`,
`wait_secs 30`, although no wait ran.

| Line | Before | After (2026-11-08) |
|---|---|---|
| `WS-SPILL-01` `source = "replay_frame_cap"` on a boot the evening drain marked as planned | `error!`, pages through `ws-spill-01` | coded `warn!`, `source = "replay_frame_cap_planned"`; `tv_wal_replay_frame_cap_stops_total` still counted; not paged (the filter matches `ERROR` only) |
| `WS-SPILL-01` `source = "replay_frame_cap"` on any other boot | `error!`, pages | unchanged: `error!`, pages |
| A replayed row that landed in neither QuestDB nor a spill (the ack refuses at once) | `error!` `source = "replay_ack_wait_timeout"`, pages | `error!` `source = "replay_rows_lost"`, pages (same code, same filter) |
| The ack wait really ran out of time | `error!` `source = "replay_ack_wait_timeout"`, pages | unchanged |
| A replayed ORDER-BOOK row that landed nowhere, marked for the after-close pass (`LandedDepthDeferred`, PR RD review 2026-11-08) | (RD-3 draft: coded `warn!` `replay_depth_deferred`, not paged) | `error!` `source = "replay_rows_lost"`, `confirmed = true`, pages; the batch is confirmed and the marks keep its segments for the after-close pass |

"Planned" means only the boot the evening drain itself recorded as its own
restart in `data/state/evening-drain.state` (the one-boot pending flag, read and
cleared by `evening_drain::claim_planned_boot` before the boot replay starts, and handed out only when the clearing write succeeds); a deploy restart, a crash restart, a
manual start, a Muhurat boot, or a boot whose state file cannot be read is NOT
planned and keeps the ERROR.

**Cost:** zero. No alarm, metric filter, EMF name, `ok_actions` or Telegram
family added; the `ws-spill-01` alarm definition and description are
unchanged.

**Honest limits (Rule 11).** A planned restart that hits the cap because the
backlog is still large is silent on the phone; it stays visible on the counter,
in the app log (the `warn!` line), and in the evening drain's own progress
check, which stops further restarts when the backlog does not shrink. A
mistaken "planned" mark would hide a real capacity signal on that one boot, so
the mark is one boot only and fails closed (unreadable state = not planned).

**PR RD review addendum (2026-11-08, no new page, the owner card above).**
(1) The planned mark is claimed in `main` before the WAL directory is locked
and replayed, and the verdict is kept in memory, so a planned boot that dies
in its replay (OOM, deploy, crash) leaves no mark for the next boot; a failed
clearing write gives the standard allowance. Honest limit: a process killed
between its start and the claim (before any replay) leaves the mark for the
next boot within 15 minutes. (2) A replayed order-book row deferred to the
after-close pass pages as `replay_rows_lost` (`confirmed = true`), per the
card's "a real data problem always pages". Honest limit, unchanged from item
45a: once confirmed, the segments sit in `archive/`, and below the 5% disk
floor the archive prune may delete a marked segment that has a verified S3
copy (counted, `deferred_depth_deleted_under_disk_floor_copy_in_s3`); before
RD-3 they stayed in `replaying/` and were re-folded every boot. Ticks keep
priority over depth at the floor; nothing re-reads the S3 copy yet (45e-2).
(3) An uncertain bucket older than three days is written back from its
readable segments before the unreadable neighbour's share is released.

**What a PR that violates §2.17 looks like (REJECT):**
- Logs `replay_frame_cap` below ERROR on any boot the evening drain did not
  mark as its own planned restart (deploy, crash, manual, Muhurat, or an
  unreadable state file), or keeps the planned mark for more than one boot.
- Quiets `replay_rows_lost` (lower than ERROR, a different code, or a source the
  `ws-spill-01` filter does not match), or folds it back into
  `replay_ack_wait_timeout`.
- Drops the `tv_wal_replay_frame_cap_stops_total` increment on the planned path.
- Adds a page, alarm, `ok_actions`, metric filter or EMF name under cover of
  this section, or edits the `ws-spill-01` alarm to exclude these sources.

**§2.17 note — 2026-11-11: the two replay DEFERRAL lines are quiet on the
same planned boot (no new page; same owner card).** Recorded BEFORE the code,
per the rule-file-first law, under the owner's 2026-11-08 card
**"Quiet on planned restarts (Recommended)"** quoted above ("Only the planned
evening restart logs it quietly (still counted and visible in logs). Any other
start that hits the limit still pages you, and a real data problem always
pages.").

**Why (Verified on the production box, 2026-11-09):** every PLANNED
evening-drain restart (3:54, 4:34 and 5:14 PM IST) sent two false pages,
because the catch-up replay reports the segments it leaves for the next boot
at ERROR: the once-per-boot `WS-SPILL-01` `source = "replay_deferred"` line
("WAL replay DEFERRED segments past its RAM budget", `dhan_feed_stack`) and
the `WS-SPILL-02` line "WAL replay DEFERRED the remaining segments to the next
boot" (`ws_frame_spill::replay_all_with_report_at`). The `ws-spill-01` and
`ws-spill-02` filters match `level = "ERROR"` only. Nothing is lost on these
lines: a deferred segment stays a `*.wal` file and is replayed by a later boot.
On a planned restart the per-boot slice ending with segments left is the
expected end of that boot, the same case as `replay_frame_cap_planned`.

| Line | Before | After (2026-11-11) |
|---|---|---|
| `WS-SPILL-01` `source = "replay_deferred"` on a planned evening-drain boot | `error!`, pages | coded `warn!`, `source = "replay_deferred_planned"`, same code, every counter kept |
| `WS-SPILL-02` replay budget deferral on a planned evening-drain boot, BYTE-budget stop | `error!`, pages | coded `warn!`, `source = "replay_budget_deferred_planned"`, same code, every counter kept |
| `WS-SPILL-02` replay deferral on ANY boot, MEMORY-guard stop (`stopped_for_memory = true`) | `error!`, pages | unchanged (review 2, 2026-11-11: a different remedy, the host cannot hold the frames; it keeps paging on the planned boot too) |
| Either line on any other boot | `error!`, pages | same fields and text; only the log `target` moved to `tickvault_storage::wal_replay_frame_cap` (no alarm filter keys on it) |

"Planned" is exactly the §2.17 test, read by
`wal_replay_frame_cap::planned_evening_drain_boot`: the boot's replay frame cap
is the evening-drain allowance (`cap_is_planned_evening_drain(
replay_frame_cap_this_boot())`), or `claim_planned_boot` recorded this
process's claim as planned (`note_planned_evening_drain_claim`). The second arm
exists because the boot's STAGE-C replay runs before the catch-up drain raises
the cap; both arms come from the same one read-and-clear of the planned mark,
so a deploy, crash, manual, Muhurat or unreadable-state boot is never
planned. Cost: zero (no alarm, filter, EMF name, `ok_actions` or Telegram
family).

**Honest limit (Rule 11):** a planned boot that defers because the backlog is
large is silent on the phone; it stays on the counters, in the app log, and in
the evening drain's progress check, which stops the restarts when the backlog
does not shrink. A memory-guard stop is NOT quieted (row above).

**Authority, CONFIRMED by the owner 2026-11-11:** review 2 flagged that the
card text above names the frame-cap line only. Asked directly on the card
"Should these two lines also be quiet on planned evening restarts only?", the
owner chose **"Yes, quiet them too (Recommended)"** ("On the planned evening
restart only, they become quiet log lines (still counted). Any other start
still pages, a memory-limit stop always pages, and real data loss always
pages."). This note covers exactly these two deferral lines; it is not a
precedent for quieting any other line.

**REJECT (2026-11-11 note):** quieting either deferral line on a boot that is
not the planned evening-drain boot; quieting `replay_rows_lost`; dropping any
counter on the planned path; any new page, alarm, metric filter or EMF name, or
editing `ws-spill-01` / `ws-spill-02` to exclude these sources.

## §2.18 — 2026-11-11: one daily AWS WASTE page (a new page family, owner-approved)

**Owner, 2026-11-11 (verbatim, typos preserved):** "see ypou never told me whu this fuckign billing issue arised dude why?" and "is this always already fully 24/7 monitored automated dude thats my main question". On the card "Should I add a daily automatic \"waste check\" that sends one Telegram message naming what is wasting money and what to delete?" the owner chose **"Yes, daily waste check (Recommended)"** ("Once a day, read-only: lists disks attached to nothing for over 2 days, snapshots older than 30 days, unused IPs, and the top 5 costs this month. One message per new finding, never repeated. Results also saved to S3 as an audit file. ... It can only look, never delete.").

**Why (Verified 2026-11-11):** the hourly guard reads month-to-date spend only while the box runs; the native budget pages only at 80% forecast and acts at 100% actual; the 17:30 IST cost card shows totals. Nothing in the repository listed unattached volumes, snapshots or idle addresses (`grep DescribeVolumes` hits only `downsize-instance.yml`), so a 600 GB and a 30 GB volume attached to nothing billed about $21 (1–11 Nov) with no message naming them.

| Item | What §2.18 authorizes |
|---|---|
| Family | ONE new Telegram page family, "AWS waste", from a Rust Lambda run once a day (all days, outside 09:00–15:40 IST) |
| Inputs | Read-only: `ec2:DescribeVolumes`, `ec2:DescribeSnapshots` (owner self), `ec2:DescribeAddresses`, and ONE Cost Explorer `GetCostAndUsage` grouped by service per run ($0.01 each, ~$0.30 a month; the owner's card said "top 5 costs"; corrected cost told to the owner the same day) |
| Findings | A volume `available` for over 48 h; an owned snapshot older than 30 days; an Elastic IP with no association; the top 5 services by month-to-date cost (context, not a finding) |
| Delivery | Edge-triggered: a message only when the set of findings gains an item not in the previous run's set (kept in one SSM parameter or S3 object); a resolved finding sends nothing; at most one message a day; plain English, names each item, its size and its estimated monthly cost, and the console action to delete it |
| Audit | Each run writes one JSON file to `s3://tv-<env>-cold/cost-audit/<date>.json` (kept, never expired) |
| Power | Read-only: no Delete, Release, Modify or Stop action in its role; no `ok_actions`, no CloudWatch alarm beyond its own not-invoked check |

**What a PR that violates §2.18 looks like (REJECT):**
- Gives the waste Lambda (or any role) a delete, release, modify or stop permission, or makes it act on a finding.
- Sends more than one waste message a day, or repeats an unchanged finding set, or pages on a resolved finding.
- Runs more than one Cost Explorer query per run, or runs it more than once a day.
- Adds per-resource CloudWatch metrics or alarms for the findings.
- Uses any language but Rust for the Lambda.

**Built 2026-11-11 (implementation note, no new decision):** `tv-<env>-aws-waste-check` (`crates/aws-lambdas/src/waste_check.rs`, `deploy/aws/terraform/waste-check-lambda.tf`), cron `37 12 * * ? *` (18:07 IST, every day), automatic retries 0, and the not-invoked alarm only (§2.18 Power row: no other CloudWatch alarm, so a failed run shows only in its log group and as a missing audit file). The one Cost Explorer call needs the Cost Explorer client crate back (`aws-sdk-costexplorer` =1.138.0, removed 2026-10-22 by plan item 63); this note reads the owner card above as covering that call. **Owner approved the crate itself 2026-11-11** on the card "Yes, add it (Recommended)" ("Add Amazon's Cost Explorer library at one exact pinned version, used only by the waste-check Lambda for its one daily lookup."). A role with any delete, release, modify, stop, bare `*` or `NotAction` action, a `*` resource beyond the Describe reads and the cost query, or a second policy on the role fails `crates/aws-lambdas/tests/waste_check_wiring_guard.rs`.

**Corrected 2026-11-11, same day (review of the first build, no new decision; each change brings the build in line with the table above):** (1) the state moved from one SSM parameter to one S3 object `waste-check/state.json` in the cold bucket (the table allows either); the SSM value's 4,096-byte cap had forced a digest past about 150 ids, after which one resolved or one new item re-sent every item, which the REJECT rows forbid. The role may list only that one key (an `s3:prefix` condition) and read only that key. (2) "A volume `available` for over 48 h" is now measured by this check: the state keeps the IST date each volume was first seen unattached, and a volume is reported once seen unattached in runs 2 IST days apart (it was the volume's creation time, so an old root detached minutes earlier was paged the same evening). (3) At most one message a day and at most one Cost Explorer query a day are held by create-only S3 claim objects (`waste-check/claims/<date>-message` and `-cost-query`, PutObject with If-None-Match), so a duplicate EventBridge delivery, a re-run or a test invoke cannot send twice or query twice; the Cost Explorer client has SDK retries off, so one call is one billed request. (4) The state is written as "sent today" BEFORE the message, and put back if the send fails, so a failure can miss a message but never repeat one. (5) A Cost Explorer failure no longer stops the run: the message carries "Top costs this month: not available today." (6) The errors alarm built first is REMOVED: §2.18 allows no alarm beyond the not-invoked check. (7) Names in the message keep only ASCII letters, digits, spaces and a few punctuation marks, so a `Name` tag cannot reorder the line with bidirectional characters. (8) A message stays under the relay's 3,500-character cap: item lines stop early and the remaining count, the totals and the closing line are always kept. **Honest limit added:** the not-invoked alarm fires once by itself right after it is first created (no run yet; Assumed from CloudWatch's missing-data rules), and needs no action.

**Corrected 2026-11-11, second review (no new decision; each change brings the build in line with the REJECT rows "repeating an unchanged set" and "more than one message a day"):** (9) note (4) above was not true as built: the SNS client kept the SDK's standard retry (3 attempts), so a publish SNS accepted but whose reply was lost could be sent twice in one run, and any failed publish put the old state back, so a send SNS had in fact delivered was repeated the next day. The SNS client and the day-claim client now make ONE attempt (SDK retries off), and the old state is put back only when SNS certainly refused the send (a 4xx answer, or a request that was never sent); on a timeout, a network error, a 5xx or an unreadable reply the "sent" state is kept, so the worst case is a missed message, never a repeat. A claim whose reply is lost is now a failed run (a missed message or top-5 line, visible in the log and as a missing audit file), never a retry that reads its own claim back as "already taken". (10) Names also lose `:` `/` `.` `@` and `#`, so a `Name` tag cannot put a link Telegram makes clickable (a URL, a bare domain, an email, a mention or a hashtag) inside the message. (11) The role may write logs only to its own log group (no `logs:CreateLogGroup`; was every log group in the region, which would have let it write coded ERROR lines into the app log groups). (12) `crates/common/tests/cloudwatch_app_alarms_wiring.rs` lists `aws_waste_check` in `LAMBDA_ERRORS_ALARM_EXEMPT` with this section as its reason (note (6): no Errors alarm by decision); that guard otherwise fails on a Lambda with no routed Errors alarm.

## §2.19 — 2026-11-11: the silent-instrument page (`RISK-GAP-03`) pages only real feed trouble (no new page)

**Owner, 2026-11-11 (screenshot of seven SOS pages "DHAN: some instruments have gone quiet or never sent a price today", 09:42 to 12:16 IST, one every 30 minutes):** on the card "When should it page you instead?" the owner chose **"Only real feed trouble (Recommended)"** ("Page when at least 1% of subscribed instruments (about 200) go quiet together, or any instrument never sent a single price since subscribing. A few slow stocks are only logged and counted, never paged.").

**Why (Verified 2026-11-11 from the live app log):** every page that day named 1 to 3 of 19,868 tracked instruments, all `NSE_EQ` stocks, quiet 31 to 68 s against a learned cadence of 30 to 66 s, with `never_ticked = 0` throughout; slow stocks between trades, not a feed fault. The 30-minute cooldown (§2.16) only spaced them out.

| Item | What §2.19 changes |
|---|---|
| Page (coded `error!`, the `errcode-risk-gap-03` filter) | Only when the instruments that TICKED and then went quiet (`silent - never`; the never-ticked set is judged on its own) reach 1% of the tracked instruments (`ceil(tracked / 100)`, at least 1), or an instrument that never ticked is new this session (`never > 0` and not yet reported) |
| Below that | One coded `warn!` per episode with the same fields plus the floor, and the named instruments at `warn!`; the alarm filter matches `level = ERROR` only, so it never pages |
| Unchanged | The scan, both gauges (`tv_dhan_feed_instruments_silent`, `..._never_ticked`), the 2-scan confirmation, the 30-minute page cooldown, the session gate, the dead-class and detector-blind reports, the alarm itself |

**REJECT (§2.19):** a page for fewer quiet instruments than the 1% floor; dropping the never-ticked page; removing or narrowing the gauges or the `warn!` record; a new page, alarm, filter or EMF name; changing the floor without a fresh dated owner quote.

**Note (2026-11-15, 15 Nov audit finding live-1, a fix that only narrows a false page; no new page):** the session gate for this page (and the dead-class report beside it) ended at the 15:40 IST capture end, not the 15:30 continuous close. Every trading day at about 15:31 the option contracts stop together, about 525 instruments read quiet with `never_ticked = 0`, they clear the 1% floor, and the page fired for a market that closed normally. The gate now ends at 15:30:00 IST (`CONTINUOUS_SESSION_END_SECS_OF_DAY_IST`, checked at compile time to be no later than the capture end); capture, both gauges, the floor, the cooldown and the alarm are unchanged. Honest limit: an instrument that goes quiet in the last 60 to 90 s before 15:30 is not paged that day (it is still on the gauges). The Muhurat evening gate still ends at its capture end (unchanged). REJECT: ending the gate after 15:30 on a regular day, or using this note to narrow any other page.

**Note (2026-12-24, audit fix; no rule change, no new page):** the page's latch was cleared only when NO instrument was quiet, so after one page a single slow stock held it, and a later outage over the 1% floor neither paged nor logged. §2.11 fixed the same fault for never-ticked contracts only. The latch now clears when fewer instruments are quiet than the floor. The 2 sweeps that confirm a page are now counted over the floor, so slow stocks quiet all day do not stand in for the first of them. The floor, the 30-minute cooldown, the gate, the gauges and the alarm are unchanged. REJECT: a latch that waits for zero quiet instruments again.

## §2.21 — 2026-11-11: the Quote 53 alarm review removes pages from these families (no new page)

**Owner, 2026-11-11 (operator Quote 53, recorded in `daily-universe-scope-expansion-2026-05-27.md`):** on the card "which of these may I do from December?" the owner ticked "Cut alarms 93 → ~30 (Recommended)", "Trim CloudWatch metrics (Recommended)", "Cheaper S3 class for old raw frames (Recommended)" and "Delete the CloudWatch dashboard". Quote 53 requires a removed alarm in a family recorded here to have this file's dated edit in the same change; this section is that edit. Every removal has its row (what it watched, what still covers it) in `docs/audits/2026-11-alarm-review.md`.

| Family (this file) | Alarms removed | Still covered by |
|---|---|---|
| §2.3 live-lane integrity | `dhan-ring-dwell-high`, `tick-spill-replay-failing`, `ticks-spilling`, `seal-writer-rescued`, `wal-catchup-budget-exhausted`, `wal-replay-restore-failed`, `aggregator-refusal-rate-high`, `preopen-ready-late` | The lane-down, socket-parked, ticks-dropped, ring-full and other data-loss pages, all kept |
| §2.3f / §2.3g / §2.3h watchers and QuestDB | `deploy-watchdog-errors`, `deploy-watchdog-not-invoked`, `market-open-readiness-errors`, `market-open-readiness-not-invoked`, `questdb-wal-apply-lag`, `questdb-wal-probe-failed`, `disk-fill-rate-high`, `disk-watcher-respawn` | `boot-heartbeat-missing` (its gate keeps both its alarms: `boot-heartbeat-gate-errors` and `boot-heartbeat-gate-not-invoked`, not removed), `market-hours-liveness-missing` (its gate keeps both its alarms), `questdb-disconnected`, `questdb-wal-suspended` with its blind detector `wal-suspension-probe-blind` (kept), `disk-used-high`, `spill-dir-free-low` |
| §2.3p / §2.3q | `errcode-resource-02`, `errcode-scoreboard-01` | `errcode-proc-01` (the kill itself); `audit-rows-lost` for the raw audit rows |
| §2.6 | `dhan-feed-delay-high`, `dhan-main-reconnect-slow` | Delay is not loss; a socket that does not come back is paged by `dhan-socket-parked` and `ws-no-alive-connections` |
| §2.9 | `disk-kept-not-backed-up`, `feed-thread-wrote-to-disk` | `cold-backup-failing` and the disk-full pages; `errcode-hot-path-stall-01` |
| §2.13 | `dhan-worst-socket-deaf` | `errcode-risk-gap-03` (1% floor, §2.19) |

**Not removed (2026-11-11, review of the first draft):** the first draft also removed five alarms that are the only page for a failure on the Quote 53 KEPT list; they stay: `errcode-stream-silent` with its two schema filters (§2.3s: `app-log-ingestion-silent` cannot see errors.jsonl alone stop, so every KEPT `$.code` page would go dark), `live-universe-fallback` (it also counts `truncated_to_capacity`, `artifact_unreadable`, `artifact_unparseable` and `no_usable_widening`, which the universe-collapse filter does not match), `tick-spill-quarantined` (a whole quarantined tick file is missing from QuestDB), `wal-suspension-probe-blind` (the only blind detector left for `questdb-wal-suspended`) and `deploy-provenance-blind` (without it `binary-sha-stale` reads OK when it does not know, §2.3q). Each has its KEEP row in the review. A second review the same day put back two more: `boot-heartbeat-gate-errors` and `boot-heartbeat-gate-not-invoked` (the kept `boot-heartbeat-missing` ships disarmed and only that gate arms it, so without them a failing or dropped gate leaves it off unseen until the liveness page after 09:20 IST), and corrected one cover: `wal-replay-restore-failed` stays removed, but the old replay logic could archive the segment unread (the November 25 fix holds the failed pass); the page is the coded `WS-SPILL-02` ERROR at the same site and the kept `errcode-ws-spill-02`, so that filter must not be narrowed by `source`.

**Correction (2026-12-24, audit; no rule change):** the §2.13 row above is wrong for a socket that carries only options. An option that has ticked never counts toward `RISK-GAP-03` through silence (`LIVE_FNO_CADENCE_FLOOR_MILLIS`), so such a socket can go deaf with no page. It is now named once per episode in the log (`RISK-GAP-03`, `source = "socket_deaf"`, `warn!`, main feed and depth-20, 600 s), which the `level = ERROR` filter does not match. Whether it should page was an open owner decision, made on 2026-12-25 (§2.26 row 2): a main-feed socket is now logged at `error!` and pages once per outage; a depth-20 one stays at `warn!`.

The coded log lines, counters and local `/metrics` of every removed alarm are unchanged; only the CloudWatch filter and alarm go. The §2.6, §2.9 and §2.13 rows that constrain these alarms stay in force for any future alarm of the same name.

**REJECT (§2.21):** re-adding any alarm named above without a fresh dated owner quote recorded here first; removing any page this table names as the remaining cover; removing any of the seven alarms listed under "Not removed"; narrowing the `errcode-ws-spill-02` filter (for example by `source`) while `wal-replay-restore-failed` stays removed; using §2.20 to remove any other alarm.

## §2.20 — 2026-11-11: the WAL replay limit and deferral lines page only when the backlog is stuck (no new page)

**The owner's decision (2026-11-11 decision card, after the 8:33 AM IST SOS "safety capture hit a limit"; option label verbatim):**

> **"Page only if stuck (Recommended)"**

The card read: the replay-limit line is quiet on EVERY boot (not only the
planned evening restart); it pages only if the waiting backlog of WAL segments
does not shrink between two starts; real data loss (`replay_rows_lost`,
memory-guard stops) always pages. Recorded here BEFORE the code, per the
rule-file-first law. Plan: `active-plan-audit-2026-10-20.md`, item PR RS.

**Why:** the per-boot frame cap and the byte budget end almost every boot's
replay with segments left while a large backlog drains a slice per start
(§2.17). Nothing is lost on these lines (a deferred segment stays a `*.wal`
file and is replayed by a later start). §2.17 quieted them on the planned
evening restart only, so the 8:33 AM morning start paged although the backlog
had shrunk overnight. The question the owner wants paged is "is the backlog
stuck", not "did this start leave some for the next one".

| Line | Before (§2.17) | After (2026-11-11, §2.20) |
|---|---|---|
| `WS-SPILL-01` `replay_frame_cap`, `WS-SPILL-01` `replay_deferred`, `WS-SPILL-02` byte-budget deferral, on a start whose waiting backlog is STRICTLY lower than the previous start's | `error!`, pages (unless the planned evening restart) | coded `warn!`, same code, `source` with the suffix `_shrinking` (`replay_frame_cap_shrinking`, `replay_deferred_shrinking`, `replay_budget_deferred_shrinking`); every counter kept; not paged (the filters match `ERROR` only) |
| The same lines on the planned evening restart | coded `warn!` `*_planned` | unchanged (planned wins over shrinking) |
| The same lines on a start with no previous record, an unreadable record, a record dated after today, an unknown count now or then, or an equal or higher count | `error!`, pages | unchanged: `error!`, pages |
| `WS-SPILL-02` MEMORY-guard stop (`stopped_for_memory = true`) | `error!`, pages | unchanged on every start |
| `replay_rows_lost`, `replay_ack_wait_timeout` | `error!`, pages | unchanged |

**How "shrinking" is measured:** once per start, after the WAL folder is
claimed and before the boot replay reads anything, the app counts the waiting
segments the replay would still read (every segment in the live folder,
`replaying/` and `settling/` that the applied watermark saved on disk does not
cover; every waiting segment when no watermark loads) and compares it with the
count the previous start saved in `data/state/wal-backlog-trend.state` (one
line: version, IST date, count or `unknown`; written with a temp file, sync,
rename and a folder sync). Every start overwrites the record with its own
count (or `unknown`), so the next start compares against the start just
before it. A record that cannot be written is removed, so the next start
pages. The verdict is decided once per process and never changes inside it.

**⚠ CHANGED 2026-11-11 (same-day review fix, within the owner's card: it only
narrows when a line is quiet).** Three points of the paragraph above were
wrong:
- *"Every start overwrites the record ... the start just before it."* The
  planned evening-drain restart no longer saves its count. It is quiet anyway
  (§2.17 wins), and its count is taken after the trading day's growth and
  before its own replay; saving it let the next morning compare only against
  the evening's progress, so a backlog growing a few segments every day read
  "shrinking" every morning and never paged. Every other start now compares
  with the previous start that was NOT a planned evening restart (normally the
  previous morning, so the comparison covers one whole day: the session's
  growth and the evening's drain together).
- *"A record that cannot be written is removed, so the next start pages."*
  When `data/state` itself cannot be written (permissions, a read-only
  remount), the old record cannot be removed either, and every later start
  compared against that frozen count. Now a start that cannot save its record
  pages its own lines (verdict `state_not_saved`) whatever it compared, so a
  folder that stays unwritable pages on every start. The old record is still
  removed when it can be.
- The record now carries a CRC-32 (version `v2`); a line whose checksum does
  not match is unreadable and pages, so a corrupted digit cannot read as a
  higher previous count.
Honest limit kept: when the folder becomes writable again, the first start
after it can still compare once against a record left by an earlier failed
start (one quiet start at most, then it saves its own count).

*Second review note (2026-11-11, same owner card, a narrowing toward MORE
paging, no new page).* A start whose applied watermark (`applied.tvaw`) was
absent, rejected, or loaded as an overflow of unknown height counted every
waiting segment, applied ones waiting only for the S3 copy included, and
saved that inflated number as a known count; the next start with a clean
watermark then read `Shrinking` and stayed quiet on a stuck backlog. Such a
start now counts `unknown` while segments wait (it pages, `current_unknown`,
and saves `unknown`, so the next start pages, `previous_unknown`). A failed
save now logs which record it removed (`removed_record`: the previous
start's, or this start's when only the folder sync after the rename failed)
and whether that removal was synced (`removal_synced`), replacing
`old_record_removed`.

**Cost:** zero. No alarm, metric filter, EMF name, `ok_actions` or Telegram
family added; `ws-spill-01` and `ws-spill-02` are unchanged.

**Honest limits (Rule 11):** a backlog that shrinks by one segment per start
is quiet on the phone even if it would take weeks to drain; it stays on the
counters (`tv_wal_replay_frame_cap_stops_total`, `tv_wal_replay_deferred_segments_total`),
in the app log, on `tv_wal_unapplied_pinned_segments` and in the evening
drain's progress check. The count is the replay's view from the saved
watermark (an approximation of what the replay reads, the same each start, so
a trend is fair); it excludes segments this start's own boot fold will pin.

**REJECT (§2.20):**
- Quieting `replay_rows_lost`, `replay_ack_wait_timeout` or a MEMORY-guard stop on any start.
- Quieting a line on a start whose count is equal to or higher than the previous start's, or when either count is unknown, the record is missing, unreadable or dated after today.
- (2026-11-11 review fix) Saving the planned evening restart's count as the comparison point; quieting a start whose own record save failed; reading a record without checking its checksum.
- (2026-11-11 second review fix) Saving a known count taken while segments wait without a trusted, bounded applied watermark.
- Dropping any counter on the quiet path.
- Any new page, alarm, metric filter or EMF name, or editing `ws-spill-01` / `ws-spill-02` to exclude these sources.

## §2.22 — 2026-11-12: clock offset page, five minutes in a row over 1 ms (ONE new page)

**Owner, 2026-11-12 (Quote 57, daily-universe file):** on the card "Your task asks to alert if the clock is off by more than 1 ms. A Telegram page for that needs your OK under the alert-noise rule. What should happen?" the owner tapped **"Page if 5 min in a row (Recommended)"**: "Log the offset every minute (database + dashboard). Page you once only if it stays over 1 ms for 5 minutes in a row during market hours, and once when it recovers is NOT sent. Avoids pages for a single blip."

| Item | Contract |
|---|---|
| Sample | chrony's offset from the Amazon Time Sync Service, once a minute, written to the database |
| Page | one coded ERROR when the absolute offset is over 1 ms for 5 consecutive minute samples inside 09:00–15:40 IST; edge-triggered once per episode, no recovery page, no `ok_actions` |
| Not a page | a single reading over 1 ms, a failed sample (coded warn only), anything outside 09:00–15:40 IST |

**REJECT (§2.22):** paging on fewer than 5 consecutive readings or outside 09:00–15:40 IST; a recovery page or `ok_actions`; paging more than once per episode; a per-instrument or per-connection dimension; using §2.22 for any other page.

### §2.22-a — 2026-11-12: the paper-order log rides the existing audit-rows-lost and order-audit-chain-loss pages (NO new page)

**Owner, 2026-11-12**, asked "If rows ever get stuck on disk or have to be set aside [in the new paper-order log table `live_order_events`], should that page you on Telegram, using the existing 'audit rows lost' page (no new alarm)?" (Recommended: "Yes, use existing page"), answered: "Monitor log track capture db save audit log visualised dashboard alrm ring do everything sud eokay?".

`live_order_events` joins the audit disk tier as `AuditSpillTable::LiveOrderEvents`. What pages, as the code does it (checked against `crates/storage/src/audit_spill.rs` and `deploy/aws/terraform/{loss-group-alarms,order-side-alarms}.tf`, 2026-11-12):

- a batch the disk tier refuses, a file QuestDB permanently refuses (quarantined) and a failed replay move the generic `tv_audit_spill_refused_rows_total`, `tv_audit_spill_quarantined_rows_total` and `tv_audit_spill_replay_failed_total` (label `table=live_order_events`), which are legs of the §2.10 `audit-rows-lost` group (since 2026-12-25 a failed replay no longer pages, §2.26 row 4);
- rows lost from the chain (a quarantined file's rows, or a crashed half-written spill file) move `tv_order_audit_chain_lost_total{source="live_order_events_spill_lost"}`, and a backlog whose oldest file has waited 30 minutes counts `tv_order_audit_persist_errors_total{stage="spill_backlog"}` once per episode; both are legs of the existing `order-audit-chain-loss` alarm (`order-side-alarms.tf`, m6 and m2).

No new alarm, page, metric filter, EMF name or `ok_actions`. The writer's own counters (`tv_live_order_events_*`) stay on the box's local `/metrics`.

**REJECT (§2.22-a):** a separate page, alarm, filter or EMF name for this table; paging a refused (validated-out) row; moving this table out of the audit spill tier without a fresh dated quote.

## §2.23 — 2026-11-15: below 90% the disk-pressure stall page (`STORAGE-GAP-05`) needs a pass that freed nothing, and a stall pages only at or above high water (no new page)

**Why (audit 2026-11-15, finding live-2).** The disk-pressure episode paged the
Critical `STORAGE-GAP-05` after five limited in-session passes that did not move
the whole-number used%. Each of those passes freed one partition. On 12 Nov the
episode started at 15:34 at 75% and paged at 15:40:58; it ended by itself at
16:01 at 57%. On 13 Nov it paged at 14:18:52 at 72%, below the 75% high water;
at 16:06 the post-close pass freed 18 partitions. The page says "nothing further
will be deleted" and "grow the gp3 volume". Both were false here, and Quote 51
forbids growing the volume. This only narrows a false page.

| Case | Before | After (2026-11-15) |
|---|---|---|
| A limited pass that freed at least one partition, used below 90% | counted toward the five-pass stall | progress: resets the stall |
| A limited pass that freed at least one partition, used 90% or more | counted | counted (unchanged, PR DP review M1) |
| A stand-aside at 90%+ in session | counted | counted (unchanged) |
| Stall set, used below high water (75%) | page | no page; the episode keeps passing |
| Stall set, used at or above high water | page | page (unchanged) |
| A pass that freed nothing outside the session, or passes used up | page | page (unchanged) |

Unchanged: the page text, `apply_action`, the one-page-per-episode latch, the
re-arm, and every other `STORAGE-GAP-05` path. No alarm, filter, EMF name or
`ok_actions` added. Code: `disk_pressure::decide_pressure_action` and
`disk_pressure_boot::gated_stall_after_pass`; tests
`test_regression_live2_gated_stall_below_high_water_does_not_escalate` and
`test_regression_live2_gated_stall_after_pass_counts_progress_only_at_emergency`.

**Honest limit.** Between high water (75%) and 90%, in session, a limited pass
that frees one partition a minute while the disk fills faster does not page
through the stall. What still covers it: the stall page itself once used reaches
90% (gated passes count again there, as PR DP review M1 set), the CloudWatch
`disk-used-high` alarm (over 90%), `spill-dir-free-low` (20 GiB or less), and
the after-close unlimited pass at 15:40. This narrows only the false page seen on
12 and 13 Nov (75% and 72%).

*Corrected 2026-11-15 (review of this section, same day):* the first draft of
§2.23 reset the stall on every pass that freed a partition, at any used%. That
removed the 90%+ page PR DP review M1 added, not only the false one, so the
90% floor above was restored before merge.

**REJECT (§2.23):** counting a pass that freed a partition toward the stall
below 90% used; not counting it at 90% or more; paging a stall below high water; removing the page for a pass that freed
nothing; changing the page text under §2.23.

### §2.24 — 2026-11-20: Dhan feed-time page (prices outside the session, or no candles for 10 minutes), and one notice a day when the time correction switches on

Owner cards (2026-11-20), verbatim: **"Yes, page me (Recommended)"** — "One Telegram page per day per cause during 9:15 AM–3:30 PM. Today it would have fired at about 9:25 AM." **"After correction (Recommended)"** — "Pages only if prices are still wrong after our fix, i.e. a real problem remains. A corrected day does not page." **"Yes, one a day (Recommended)"** — "You know the same morning that Dhan changed format and that it was handled. At most one message a day."

Why: on 20 Nov 2026 Dhan sent trade times as UTC (see `websocket-connection-scope-lock.md`, 2026-11-20). No candle was sealed from 08:32 to 14:52 and nothing paged until the 15:50 cross-check.

| Cause | Fires when | At most |
|---|---|---|
| A: prices outside the session | During 09:15–15:30 IST (or the published Muhurat window), in two 30 s scans in a row, at least 20 live index ticks and at least half of them carry a trade time (after the correction) outside 09:00–15:40 or more than 5 minutes from receipt | once per IST day |
| B: no candles | 20 scans in a row (10 minutes) in the same window with main-feed frames arriving in each and no candle sealed by the live drain (replay not counted) | once per IST day |
| Notice | The time correction arms on a day ("Dhan sent trade times 5 h 30 min early; correcting from <time>, raw data kept") | once per IST day |

Code `DHAN-FEED-TIME-01` for both page causes (one `error_code_alerts` entry, period 300 s, threshold 1, no `ok_actions`). The latch is per cause per IST day and is persisted off the drain. When a cause fires, that day is auto-held (daily-universe Quote 63).

**REJECT (§2.24):** firing outside the session gate or from replay; judging cause A on Dhan's raw time; more than once per cause per IST day; `ok_actions` or a recovery page; fewer than 20 ticks or 2 scans for A, or under 10 minutes for B; a per-instrument or per-connection dimension; persisting the latch on the drain; more than one notice a day; paging the correction's own coded warnings.

### §2.24-a — 2026-11-21: the daily notice is retired; a third reason pages if Dhan goes back to IST epoch

Dhan confirmed the Live Market Feed trade time is UTC epoch permanently from 20 Nov 2026 (ticket #6684672; `websocket-connection-scope-lock.md` §"2026-11-21"). Owner card (2026-11-21), verbatim: **"Yes, always UTC (Recommended)"** — the correction is always on from 20 Nov and "the detector only as a reversion guard that pages".

- The daily "time correction switched on" notice of §2.24 is retired: the correction no longer arms, so there is nothing to announce.
- A third reason on `DHAN-FEED-TIME-01`, `source = "dhan_time_format_reverted"`: the reversion guard sees an IST-epoch (`Normal`) verdict on raw, live, WAL-stamped prints. At most once per segment per IST day, live drain only, 09:00–15:40 IST (or the published Muhurat window), broker named. Same `error_code_alerts` entry and filter (`$.code = "DHAN-FEED-TIME-01" && $.level = "ERROR"`), no `ok_actions`, no new alarm, filter or EMF name. With `[dhan_feed] ltt_utc_autocorrect = "shadow"` it is a coded `warn!` only; with `off` there is no guard.
- Causes A and B of §2.24 are unchanged.
- **The day is auto-held**, as §2.24 and daily-universe Quote 63 ("A future day on which the feed-time page fires is auto-held", owner card "Yes, hold that day (Recommended)") require: in `act` mode the drain's 30 s feed-time scan reads the guard's page count and hands that day to the same `tv-feed-time-latch` writer thread, which writes `data/state/held-days/<date>.hold` off the drain (one `try_send` on the scan, no allocation). The guard's own `error!` is the only page; the hand-off logs nothing unless the hold cannot be handed off or written (`DHAN-LTT-02`, log only). `shadow` and `off` never hold.

**§2.24 rows that do NOT apply to `dhan_time_format_reverted`** (corrected 2026-11-21, review; basis: the owner card "Yes, always UTC (Recommended)" of 2026-11-21, which approved "the detector only as a reversion guard that pages" with this design, and Quote 63 for the hold). Every other §2.24 row binds it:

| §2.24 row | For this reason instead |
|---|---|
| The session gate 09:15–15:30 IST (REJECT "firing outside the session gate") | 09:00–15:40 IST, or the Muhurat window (a reversion is visible from the first packet, and the capture window is where wrong rows are stored) |
| "The latch is per cause per IST day and is persisted off the drain"; REJECT "more than once per cause per IST day" | One latch per SEGMENT (index, NSE stock) per IST day, held in RAM: at most once per segment per IST day **per process**; a restart can page again that day (the second hold is a no-op) |
| REJECT "judging cause A on Dhan's raw time" | This reason judges Dhan's RAW trade time by design (it must see the format Dhan sent); causes A and B still judge the corrected time |

Limitation: the per-segment latch is in RAM, so a restart can page a second time that day. The hold is written up to 30 s after the page (one scan); a process that dies inside those 30 s writes no hold, and the next start pages and holds again only if the reversion is still visible.

**Note (2026-11-21, review fix, no rule change):** "the Muhurat window" in this section is the PUBLISHED session of a calendar Muhurat date, from 15 minutes before its start to 10 minutes after its end (the same widening the feed-time page uses for causes A and B); only a Muhurat date with no published times falls back to 18:00–19:30 IST. The first code judged a fixed 18:00–19:30, which missed an afternoon or late session. A hold the scan cannot hand off (writer thread missing, queue full) logs one `DHAN-LTT-02` line per cause per day, is not counted as held, and is tried again at every 30 s scan; a writer thread that never started logs `DHAN-LTT-02` (`feed_time_writer_missing`) at the drain's start.

**Note 2026-12-24 (times only, no rule change):** the capture window this section calls "09:00–15:40 IST" ends at **15:45 IST** since the session close moved on 2026-12-07 (`websocket-connection-scope-lock.md` §2026-12-08). The guard reads the window constants, so a reversion page can come until 15:45.

**REJECT (§2.24-a):** more than once per segment per IST day per process; firing outside the 09:00–15:40 IST window (or the Muhurat window) or from replay; a page on a `Utc` verdict; a reversion page in `act` mode that does not hand its day to the hold writer; a second `DHAN-FEED-TIME-01` line from the hold hand-off (its failures log `DHAN-LTT-02` only); writing the hold on the drain's per-frame or per-tick path; a new alarm, filter, `ok_actions` or EMF name for it; bringing back the daily notice without a fresh dated quote.

### §2.25 — ONE message a day when the Dhan data plan has 14 days or less left (2026-12-24)

Owner, 2026-12-24 (~15:03 IST), asked with a table of three decisions ending "Do you say yes to all three?", answered: "Yes to all three". The row read: "One phone message a day when 14 days or less are left on the Dhan plan", because "Today it would only go into a log".

| Aspect | Locked value |
|---|---|
| When | the plan end Dhan returns in the profile (`dataValidity`) is 14 days or less away, or has passed |
| How often | at most one a day (IST), kept across restarts by the daily marker folder |
| Severity | High from 3 days left or fewer, else Medium; names Dhan, the end date and the days left, and says to renew |
| How | the app's own notification path. No CloudWatch alarm, metric filter or EMF name |
| Unreadable date | log line only (no page): an unknown date is not a deadline |

REJECT: more than one a day; paging from an unreadable date; a message with no broker name or no date; an alarm or filter for it.

### §2.18-a — 2026-12-24: the kept fixed address is not reported until 2027-01-31; no new page for the address check

Owner Quote 68 step 3 (daily-universe §0). Once the fixed public address is detached it is kept, idle on purpose, for some days. Without this note the 18:07 IST waste message would tell the owner to release the address the fallback needs.

- The waste check leaves out exactly ONE Elastic IP, the allocation id Terraform keeps, up to and including the IST date `kept_eip_quiet_until` (2027-01-31). Every other idle address is reported as before, and that one too from the next day. A date that cannot be read hides nothing.
- The start watchdog's new mode `address_check` sends no message of its own. A needed attach that failed returns an error, which the existing `start-watchdog-errors` alarm reports. A permission AWS refuses, or the address held by something else, returns an error only in the day's first run (08:31 IST; on a Muhurat date also the 08:30 `muhurat_check`, inside the same alarm period), so it pages once a day and is a coded log line in the other runs: an error in every run would hold that alarm red from 08:31 to 19:26 and hide a server that did not start at 08:45. Dhan refusing only some main-feed sockets (`refused_partial`) is a log line, not a page. The alarm's description now also names this cause; its Telegram text does not change. No new alarm, filter or EMF name.

**REJECT (§2.18-a):** hiding more than that one address, or without an end date; moving the date past 2027-01-31 without a fresh dated quote; a new page, alarm, filter or EMF name for the address check; returning a standing problem (refused permission, address held elsewhere) as an error in more than the day's first run; a message when the address is put back (it is in the log).

---

## §2.26 — 2026-12-25: decisions 2 to 7 of the night audit (one new page, three alarms split out of a shared one, fewer false and repeated messages)

Owner, 2026-12-25 IST, verbatim: "Yes to all". He was asked to approve a numbered list of 15 decisions, each with its reason, that came out of the night audit of 24 to 25 December 2026. The words of the rows recorded here are quoted from that list.

| # | What the owner approved | What it means here |
|---|---|---|
| 2 | "Ring once if one price connection sends nothing for 10 minutes in market hours" | ONE new page: a main-feed socket that holds instruments and delivers no frame for 600 s in a row inside 09:15 to 15:30 IST (or the Muhurat session) pages once per outage, on the existing quiet-instruments alarm; no recovery page, no per-connection dimension, nothing on a non-session day |
| 3 | "Give the wrong-trade-time, out-of-memory and clock errors their own alarms (about ₹30 a month in total)" | `DHAN-FEED-TIME-01`, the out-of-memory code and `CLOCK-SKEW-01` each get their own alarm on their existing metric filter; the shared family alarm keeps the rest |
| 4 | "Don't ring \"prices were LOST\" or \"audit rows LOST\" when every row is safe on disk" | The two table-setup error counters leave the market-data-lost group. `tv_audit_spill_replay_failed_total` and a flush whose rows were kept on disk leave the audit-rows-lost group. Refused rows, quarantined rows and a backlog older than 30 minutes still page: the backlog now for all eleven audit tables: six through `tv_audit_spill_backlog_stuck_total`, which takes the place of the removed counter in the same filter, and the five on the order-audit chain-loss alarm (`order_audit`, `pnl_audit`, `order_leg_pnl`, `live_order_events`, `tick_conservation_audit`) as before, through `tv_order_audit_persist_errors_total{stage="spill_backlog"}` |
| 5 | "Stop repeating urgent messages for one event: a wrong login, a first refused login code, a failed safety-file save, your own STOP the next morning" | One Critical per login that Dhan refuses for good, then no login until a saved detail changes or an hour passes; a first refused login code is Low with no SMS while a retry is left; one Critical per failed-save episode, re-armed after 5 minutes of good saves; a STOP kept overnight is re-applied with a log line only |
| 6 | "Correct two messages: after a refused token, the app says it needs a restart; a new error says \"another error\" instead of \"still down\"" | Wording only |
| 7 | "One damaged log file stops setting off the \"not reaching cloud storage\" alarm; it is named in the error log instead" | A segment this box cannot read is named once per start in a coded `error!` line that no paging filter matches, and is left out of the cold-backup counter |

**REJECT (§2.26):** row 2 below 600 s, outside the session, more than once per outage, with `ok_actions` or a per-connection dimension; row 3 for any other code, or removing a code from the shared alarm without its own; row 4 leaving out a counter that counts a lost row, or removing the refused, quarantined or backlog cover; row 5 dropping the first Critical message of an event or the last one when every login retry failed, or a STOP or halt that stops acting; row 7 leaving out a file that can be read, or an S3 failure; more than 95 metric filters on one log group; any other page, alarm or filter under §2.26.
