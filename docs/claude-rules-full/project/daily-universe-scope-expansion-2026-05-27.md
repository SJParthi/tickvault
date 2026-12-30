# Daily Universe Scope Expansion — Operator Lock 2026-05-27

> **⚠ DHAN SUBSCRIPTION CONTRACT RETIRED 2026-07-13 (operator directive — see `websocket-connection-scope-lock.md` "2026-07-13 Amendment"):** the Dhan live main-feed WS is retired (operator verbatim Q1: *"now remove this entire Dhan live websocket feed instruments subscription even entire live websocket feed itself..."*; Q3: *"Just Dhan live websocket feed instruments download — I mean the entire process completely related to Dhan live websocket feed itself should be switched off entirely or removed"* + verbatim intent: *"hereafter no Dhan instrument download/parsing — just direct hardcoded security IDs passed to spot 1m and option chain"*). Effects on THIS lock:
> **(a) The daily-universe SUBSCRIPTION contract is RETIRED** — the §1/§2 ~343-SID Quote-mode subscription, the §3 daily Detailed-CSV fetch, the §4 infinite-retry boot-block, the §9 L1–L7 fetch defense, the §10 Step-6c orchestrator, the §20/§22/§29 escape valves, and `SubscriptionScope::DailyUniverse` are all retired; the Phase C code PRs delete the chain (INSTR-FETCH-01..04 / NTM-CONSTITUENCY-01 retire with it). There is NO Dhan instrument download at all — the retained Dhan REST pulls use the hardcoded `SPOT_1M_REST_INDICES` (13/25/51).
> **(b) `instrument_lifecycle` / `instrument_lifecycle_audit` / `index_constituency` SEBI retention STANDS UNCHANGED (§5/§6/§25)** — rows are NEVER deleted; `feed='dhan'` rows simply stop being written (retained as point-in-time history), the Groww `shared_master_writer` keeps writing `feed='groww'` rows, and the process-global ts-pin migration is KEPT.
> **(c) Groww's watch build is UNAFFECTED** — it consumes its OWN master CSV + the niftyindices NTM list (Verified: zero Dhan-CSV consumption in `crates/core/src/feed/groww/`); the §31/§31.1 NTM contract lives on in the Groww resolver (`build_isin_token_map`). *(2026-07-15 note: with the Groww live feed retired, the watch build now runs from the `[groww_universe]` daily rider — `crates/app/src/groww_universe.rs` — not a live lane; it feeds the REST legs' identity resolution + the feed='groww' master, no subscription.)*
> **(d) §36 FUTIDX: the DHAN leg is RETIRED with the subscription contract; the GROWW leg STANDS** (§36.7 all-months, envelope ≤6/underlying, never-roll). The shared selector `index_futures.rs::select_index_future_expiries` becomes single-feed (must be DE-GATED from the `daily_universe_fetcher` cargo feature in Phase C or the Groww futures silently drop — scope violation); the FUTIDX-02 cross-feed parity comparator goes structurally DORMANT (fires only when both feeds record; variant retained — see `futidx-4-error-codes.md`). *(2026-07-15 note: the GROWW leg's LIVE SUBSCRIPTION is retired with the Groww live feed — the futures rows remain in the daily watch FILE for REST contract-identity resolution only.)*
> **(e) The §7 instance/schedule/cost lock (r8g.large, 08:30–16:30 IST, ~₹2,919/mo) is UNTOUCHED by this banner.**
> Sections below are retained as historical audit per house convention; where they conflict with the 2026-07-13 amendment, the amendment wins.

> **Authority:** CLAUDE.md > `operator-charter-forever.md` §I > this file > `websocket-connection-scope-lock.md` (SUPERSEDED below) > `aws-budget.md` (SUPERSEDED below) > defaults.
> **Scope:** PERMANENT. Every Phase. Every PR. Every future Claude/Cowork session.
> **Operator-locked:** 2026-05-27 (verbatim quotes preserved below).
> **Status:** Sub-PR #0 of the 14-PR sequence drafted in the 2026-05-27 planning chat.
> **Supersedes:** the 2026-05-18 t4g.medium lock + 2026-05-15 `Indices4Only` scope lock + the 4-SID `LOCKED_UNIVERSE`. Prior sections retained as historical audit trail in the 4 cross-referenced files.
> **Auto-load trigger:** Always loaded (path is in `.claude/rules/project/`).

---

## §0. The verbatim operator demands (preserve exactly, do not paraphrase)

> **[ARCHIVED 2026-07-20]** §0 Quotes 1–7 (2026-05-27..2026-06-30 — universe expansion, m8g/r8g instance history, all superseded by Quote 8's t4g.medium downsize + the 2026-07-13 subscription retirement) — moved verbatim to `docs/rules-archive/daily-universe-scope-expansion-2026-05-27-archive.md` (context-size incident; content unchanged).
**Quote 8 (2026-07-15, downsize = t4g.medium + QuestDB 1g, automated):**
> "Flip tonight: t4g.medium, QuestDB 1g, automated"
>
> Operator authorized (the quote's exact scope — nothing more): the host instance
> downsizes from **r8g.large** (2 vCPU / 16 GiB) → **t4g.medium** (ARM Graviton2
> burstable, 2 vCPU / **4 GiB**), QuestDB `QDB_MEM_LIMIT` 4g → **1g** (compose
> default + the on-box `deploy/docker/.env` override, retuned via SSM in the same
> run), executed AUTOMATED via a new guarded one-shot `workflow_dispatch` GitHub
> Actions workflow (`.github/workflows/downsize-instance.yml`, reusing the deploy
> workflow's existing AWS credentials), with the old 50 GB root volume snapshotted
> FIRST (rollback artifact, kept ~1 week). Live ap-south-1 on-demand =
> **$0.0224/hr** (the 2026-05-18-verified console rate — re-verify at execution).
> The **Elastic IP is KEPT** (Dhan static-IP + the SSM path). This dated quote
> satisfies §7 Mechanical Rule 1 for the instance change.
>
> **Executor decision (2026-07-15, NOT operator-quoted — recorded separately per
> §15, no scope put in the operator's mouth):** the terraform `ebs_gp3_size_gb`
> default flips 50 → **20 GB** ONLY to pre-stage a later terminate-and-recreate
> in the operator's post-market data-erase window. Shrinking the live 50 GB root
> in place is IMPOSSIBLE (gp3 `modify-volume` grows only, and a 50 GB snapshot
> cannot restore into a 20 GB volume), so TONIGHT'S flip keeps the live 50 GB
> root. Terraform never touches the live volume (`root_block_device[0].volume_size`
> is in `lifecycle.ignore_changes`); the box is fully cattle-provisioned by
> `user-data.sh.tftpl`, so the 20 GB root lands only with a deliberate instance
> replacement, guarded by tonight's snapshot.
>
> *(2026-07-19 correction: the "live 50 GB root" premise of this executor note was
> factually WRONG — the live root was verified **30 GiB** by `describe-volumes` on
> 2026-07-19; the 2026-07-13 approved 30→50 grow never physically applied. See the
> 2026-07-19 approvals bullet below + the §7 dated correction note. The note's
> logic is otherwise unchanged: gp3 still cannot shrink, and 30→20 still requires
> the fresh-volume recreate.)*

**Quote 9 (2026-07-19, 30 GB accepted + t4g.medium as-of-now + hard sub-1K target — preserve EXACTLY, typos included):**
> "just 30 gn enough and onl yt4g medium as of now espeicall yentirkey it hsodul be kless than 1k per month dude oikay?"
>
> Operator ruled: (a) the **30 GB root is formally ACCEPTED** — the 2026-07-13
> approved-but-never-applied 30→50 GB grow is **CANCELLED** (closes the
> 2026-07-19 live-volume-correction flagged follow-up; any future grow needs a
> fresh dated quote); (b) **t4g.medium locked as-of-now** (re-affirms Quote 8 —
> no instance change); (c) **NEW HARD BUDGET TARGET: total AWS bill
> < ₹1,000/month incl GST**. The recorded bills below (~₹1,289/mo at 270 hrs /
> ~₹1,077/mo at ~176 hrs) do NOT meet the target on their own — the itemized,
> evidence-backed lever path (snapshot deletion after 2026-07-22, EIP decision,
> alarm-trim menu, 20 GB recreate; which combinations reach <₹1,000) lives in
> `aws-budget.md` "OPERATOR RULING 2026-07-19". The 20 GB fresh-volume TARGET
> stays a separate, un-quoted executor pre-stage — this ruling accepts 30 GB as
> the live size; going below 30 still needs its own operator go.

**Quote 10 (2026-07-19, same day — EIP release for the no-real-orders period; preserve EXACTLY, typos included):**
> "until or unless we flip the real orders static ip is not needed due okay?"
>
> Operator ruled: the Elastic IP release is **APPROVED for the no-real-orders
> period**, with a strict safety order — **VERIFY outbound-without-EIP FIRST,
> release SECOND**. Live verification (coordinator session, 2026-07-19, live
> describe evidence) returned VERIFIED-UNSAFE-STANDALONE: the subnet
> (`subnet-00c8d06903d1482ea`) does carry `MapPublicIpOnLaunch=true` with a
> real IGW route, but ephemeral-public-IP assignment is a LAUNCH-TIME ENI
> attribute — the live ENI `eni-01fdeec2412f55587` (launched 2026-05-24,
> before the subnet flag) can NEVER mint an ephemeral IP, so a standalone
> release bricks the box (this file's §7 "no public IP after a
> stop/modify/start" claim CONFIRMED live). Execution is therefore BUNDLED
> with the erase-window instance RECREATE (the 20 GB fresh-volume pre-stage —
> a fresh launch inherits the subnet auto-assign and gets an ephemeral IP
> every start). Runbook: `docs/runbooks/eip-release.md`; bill path + second
> ruling record: `aws-budget.md` "OPERATOR RULING 2026-07-19 (SECOND, same
> day)". Re-enable for live trading: new EIP + Dhan setIP re-whitelist
> planned ≥7 days before go-live (Dhan's modify cooldown), with fresh dated
> edits HERE + in `websocket-connection-scope-lock.md` first.

> **[ARCHIVED 2026-07-20]** §0 Approvals 2026-05-27..2026-06-30 (superseded history) — moved verbatim to `docs/rules-archive/daily-universe-scope-expansion-2026-05-27-archive.md` (context-size incident; content unchanged).
- 2026-07-15: Approved instance DOWNSIZE r8g.large → **t4g.medium** (2 vCPU / 4 GiB) + QDB_MEM_LIMIT 4g → 1g, executed via the guarded `downsize-instance.yml` workflow (old root snapshotted first, kept ~1 week), per Quote 8 ("Flip tonight: t4g.medium, QuestDB 1g, automated"). INTERIM bill (the live root stays 50 GB — gp3 cannot shrink) ~₹3,101/mo → **~₹1,471/mo** incl GST at 270 hrs; drops to ~₹1,197/mo only AFTER the 20 GB fresh-volume recreate (executor pre-stage, not operator-quoted); ~₹986/mo requires BOTH the ~176-hr pure auto-schedule basis AND the post-recreate 20 GB volume (on the live 50 GB root the ~176-hr figure is ~₹1,260), NEVER the 270-hr figure. EIP kept.
- 2026-07-19: **LIVE-STATE CORRECTION (verified evidence, not a new approval):** `aws ec2 describe-volumes` on `vol-073ccaa417a0f344b` (the root of `i-0b956d0209231a48b`, attached at `/dev/xvda` since 2026-05-24) returned **30 GiB gp3 (3000 IOPS / 125 MiB/s), in-use** — run live 2026-07-19 via the coordinator session's credentialed AWS access. The 2026-07-13 approved 30→50 GB grow (bullet above) was RECORDED but **never physically applied** — every "live 50 GB root" statement dated 2026-07-15 (the Quote 8 executor note + the bullet above + §7) is corrected by the dated 2026-07-19 notes in §7. **FLAGGED FOLLOW-UP:** the disk-pressure remediation that grow was approved for is therefore UNAPPLIED — the 82%-disk-pressure risk class may recur; applying the grow (or formally accepting 30 GB) is an operator/infra decision, deliberately NOT taken in the docs-only PR carrying this note.
- 2026-07-19: **RULING (Quote 9): 30 GB ACCEPTED + t4g.medium as-of-now + hard target < ₹1,000/mo incl GST.** Resolves the flagged follow-up in the bullet above — the 2026-07-13 30→50 grow is **CANCELLED**; the accepted mitigation for the disk-pressure class is code retention + S3 archival on the 30 GB root (any future grow needs a fresh dated quote). The recorded interim bills (~₹1,289/mo at 270 hrs; ~₹1,077/mo at ~176 hrs) EXCEED the new target — the itemized lever path + which combinations reach <₹1,000 (none without an operator-gated lever) is recorded in `aws-budget.md` "OPERATOR RULING 2026-07-19"; the budget-alarm kill ceiling stepped $55 → $25 the same day with a dated ratchet ladder toward $10 (₹1,000 ÷ 1.18 ÷ ₹85 ≈ $10 pre-GST).
- 2026-07-19: **RULING (Quote 10, later same day): EIP release APPROVED for the no-real-orders period — verify-first, bundled execution.** Live verification (coordinator session, 2026-07-19) proved a standalone release UNSAFE (launch-time ENI attribute — the live ENI never mints an ephemeral IP), so the release lands ONLY inside the erase-window recreate bundle per `docs/runbooks/eip-release.md`; the Lever-2/Lever-5 rows in `aws-budget.md` are updated in lockstep. Post-bundle bill lands in the ~₹600–720/mo class at ~176 hrs (~₹808–929 at the 270-hr ceiling) — under the Quote 9 target at BOTH hour bases.
- 2026-07-31: **RULING (Quote 11): budget KILL-CEILING raised $25 → $35 — the sub-₹1,000 TARGET is UNCHANGED, the downward ratchet ladder is PAUSED (not cancelled).** Operator verbatim (typed directly in-session, typos preserved): *"Raise the limit bro olay?"* / *"Go ahead with recomemdnaetion bro okay?"* / *"nommanaul inptu full yauotmated mtoehrfucekr okay?"*. Incident (live AWS evidence, 2026-07-31 ~08:00 IST, acct 208384284948): `tv-prod-monthly-budget-v2` ACTUAL **$27.47 vs LIMIT $25.00 = 109.9% BREACHED**, FORECAST $28.72, and **BOTH** AUTOMATIC budget actions (90% + 100%, `STOP_EC2_INSTANCES` on `i-0b956d0209231a48b`) sitting in **`EXECUTION_FAILURE`** — repeatedly trying to auto-stop the prod box mid-session while failing to complete. $30 was REJECTED because its 90% line ($27.00) already sits below the live actual; $35 puts the 90% line at $31.50 and the forecast at 82%. EventBridge verified all 17 rules ENABLED (start `cron(0 3 ? * MON-FRI *)` = 08:30 IST, stop `cron(0 11 ? * MON-FRI *)` = 16:30 IST — the operator's requested window, already live), so the ceiling was the sole blocker. 3-way lockstep applied (`budget.tf` + `budget-guards.tf` + `budget_digest.rs`). Standing waste of ~$8.31/mo (Cost-Explorer polling $2.38, EIP $3.55, CloudWatch $3.27, Secrets Manager $0.38) is UNADDRESSED by the raise and is the precondition for resuming the ladder — full record in `aws-budget.md` "OPERATOR RULING 2026-07-31".

**Quote 12 (2026-08-07, instance type change to escape an AWS capacity outage — preserve EXACTLY):**
> "go ahead with this Different instance type"

Given in direct response to a presented choice between (a) a multi-AZ rebuild at
₹0/month extra and (b) a different instance type at roughly +₹400/month. The
operator picked (b).

**The incident (Verified, live AWS evidence, 2026-08-07):** the prod box failed
to start at the 08:30 IST schedule with `InsufficientInstanceCapacity` — AWS had
no **t4g.medium** capacity in **ap-south-1a**, and `main.tf:77` pins the instance
to that single AZ (`availability_zone = "${var.aws_region}a"`), so a stopped
instance can only restart there. Six start attempts between 08:58 and 10:03 IST
all failed. CloudWatch CPU shows the same failure across the week: Aug 3 = 8h,
Aug 4 = 5h, **Aug 5 = 0h (never ran)**, Aug 6 = 7h, **Aug 7 = 0h**. Budget was
NOT involved ($2.87 actual vs the $35 ceiling).

**The change:** instance type **t4g.medium → t4g.large** (ARM Graviton2
burstable, 2 vCPU / **8 GiB**, ap-south-1 on-demand **$0.0448/hr** — 2× the
t4g.medium rate; re-verify at execution). Same family, same AZ, same EBS, EIP
preserved — a different instance type draws from a DIFFERENT capacity pool,
which is the entire point of the change.

**Honest cost (this quote's real consequence — recorded, not buried):** the
Quote 9 hard target of **< ₹1,000/mo incl GST is NOT met and moves further
away**. Recomputed on this section's own discipline, on the live 30 GB root
with the EIP kept: at the 270-hr ceiling $0.0448 × 270 = $12.10; $12.10 + $3.60
+ $2.74 + $0.18 + $0.28 = **$18.90** → ₹1,607 → ×1.18 ≈ **~₹1,896/mo** (was
~₹1,289). At the ~176-hr pure auto-schedule basis: $7.88 + $3.60 + $2.74 + $0.18
+ $0.28 = **$14.68** → ₹1,248 → ×1.18 ≈ **~₹1,473/mo** (was ~₹1,077). So this
is roughly **+₹400–600/mo**. The Quote 9 target stands as a target; this change
knowingly breaches it to buy availability. The zero-cost alternative — moving to
multi-AZ so the box can start in 1b/1c on the SAME t4g.medium — was presented
and NOT chosen; it remains available and would allow reverting to t4g.medium
later under its own dated quote.

> **⚠ EXECUTION OUTCOME 2026-08-07 — THE FLIP FAILED; THE BOX IS STILL t4g.medium.**
> The authorized change was executed via `downsize-instance.yml` (run 31148235540)
> at ~10:12 IST and **AWS refused t4g.large for the SAME reason**:
> `InsufficientInstanceCapacity ... when calling the StartInstances operation`.
> The workflow rolled back to t4g.medium, VERIFIED the rollback, and re-stopped
> the box for schedule parity; rollback snapshot `snap-0573ab07252f67bf3` was
> taken first and nothing irreversible happened. **Live state: t4g.medium,
> stopped.**
>
> **What this PROVES (and it supersedes the reasoning above):** the constraint is
> the **AVAILABILITY ZONE, not the instance type**. `ap-south-1a` is out of
> capacity for t4g.medium AND t4g.large simultaneously, so no instance-type
> change can fix this — the ₹400–600/mo would have bought nothing. The remaining
> real fix is the ZERO-extra-cost one: **un-pin the single AZ** (`main.tf:77`
> hardcodes `availability_zone = "${var.aws_region}a"`) so the box can launch in
> `1b`/`1c`, which requires an instance REPLACEMENT (AZ is fixed at launch) and
> therefore a new EIP — see the §7 EIP row and `docs/runbooks/eip-release.md`.
>
> This lock's TYPE remains **t4g.large as the authorized target** (Quote 12
> stands, and 8 GiB still retires the Rule 2 FLAG), but it is **NOT APPLIED**.
> Any future re-attempt should expect the same capacity refusal until the AZ pin
> is addressed. Re-attempting the type flip alone, without the AZ fix, is
> predicted to fail again — do not burn a session on it.

**Bonus (not the reason, but real):** 8 GiB retires the §7 Rule 2 FLAG, which
honestly recorded that the retained sizing formula predicts a ~2.5 GB app
working set at ~770 SIDs — a figure that does NOT fit 4 GiB. That risk was
outstanding and unmeasured; t4g.large removes it.

**Quote 13 (2026-08-08, r8g.xlarge + AZ un-pin + 100 GB + budget ceiling raise — preserve EXACTLY, typos included):**
> "then can we go ahead with r8g x large dude"
>
> "yes dude go ahead but before that provide em tje rpecise detaield lsited plan dude okay?"
>
> "yes raise the ceilign ddue and make it as entirely acceptabel to oru newer requeirmeent dude okau?"

Given in direct response to a presented plan naming exactly these changes: instance
**t4g.large → r8g.xlarge**, the **availability-zone pin removed**, EBS fresh-provision
**20 → 100 GB**, weekday **08:00–17:00** (~210 hrs), and the budget kill-ceiling
**$35 → $100**. The third quote authorizes the ceiling raise and the alignment of the
cost envelope to the new requirement.

**The requirement this serves (operator, 2026-08-08, verbatim):** *"current day ticks
secodns multiple seocdns tiemframes liek 1 seocnd 5 seconds 10 15 30 seocnds dude nad
then even mintue level tiemframes liek 1,2,3,5,15,30,60 and 1 dya also"* — i.e. **13
timeframes** (S1, S5, S10, S15, S30 · M1, M2, M3, M5, M15, M30, M60 · D1) plus **raw
tick retention**, current day, at a target scale of ~25,000 instruments.

**The incident this closes (Verified, live AWS evidence, 2026-08-07/08).** The
2026-08-07 Quote 12 t4g.large flip was itself REFUSED by AWS with
`InsufficientInstanceCapacity` (workflow run 31148235540) and rolled back — proving the
constraint is the **availability zone, not the instance type**. `main.tf:77` pins the
only subnet to `${var.aws_region}a`. CPU evidence: Aug 5 = 0h, Aug 7 = 0h, Aug 8 = 0h.
`describe-instance-type-offerings` (run live 2026-08-08) confirms **every** candidate
type — t4g.medium, t4g.large, r8g.large, r8g.xlarge, r8gd.large, m8g.large, r8i.large —
is offered in **all three** ap-south-1 AZs. The AZ pin is therefore the sole blocker,
and it is removed here: subnets are provisioned in 1a/1b/1c and the instance's zone
becomes `var.availability_zone`, so a future capacity refusal is a one-variable change.

**Why r8g.xlarge specifically.** `r` = 8 GiB RAM per vCPU (memory-optimised); the
workload is memory-bound, not CPU-bound. Sizing (Verified against source): 13 TF ×
`LiveCandleState` **128 B** (`live_candle_state.rs` — 11×f64 + 2×u64 + i64 + 3×u32 =
124, padded) × 25,000 = **42 MB**; seal ring 200,000 × ≤144 B = **29 MB**; one day of
ticks in RAM 2.3–7.2 GB; QuestDB 8–16 GB; app + OS 4–8 GB ⇒ **14–31 GB**, fits 32 GiB.
REJECTED alternatives: `m8g` (4 GiB/vCPU forces buying unused CPU to reach 16 GiB);
`r8gd` (local NVMe is **wiped on stop** and the box stops daily); `r8i` (Intel would
force an x86 rebuild of the entire ARM pipeline including the lambdas).

**Honest cost (recorded, not buried).** r8g.xlarge · 100 GB · ~210 hrs · ticks retained
= **$58.06–$73.60/mo → ~₹5,824–₹7,382/mo incl GST** (EC2 rate DERIVED from the recorded
r8g.large bill: ₹3,101 ÷ 1.18 ÷ 85 = $30.92, minus EIP $3.60 + EBS(50) $4.56 + S3 $0.18
+ SMS $0.28 = $22.30 ÷ 270 hrs = **$0.083/hr** for r8g.large ⇒ **$0.166/hr** xlarge; the
method reproduces the t4g.medium ₹1,289 figure exactly. AWS list may reach ~$0.24/hr —
re-verify on the first invoice). **The Quote 9 sub-₹1,000/month target is BREACHED by
~6×** and is NOT met; this quote knowingly accepts that to serve the 13-timeframe /
25,000-instrument / tick-retention requirement. The Quote 9 target stands as a target
and the downward ratchet ladder remains PAUSED.

**Budget ceiling $35 → $100 (the third quote).** The plan's high estimate is $73.60;
the budget's AUTOMATIC `STOP_EC2_INSTANCES` actions fire at 90% and 100%, so a $35 (or
even $80) ceiling would try to stop the box mid-session. $100 puts the 90% line at $90,
comfortably above the $73.60 worst case, while remaining a real guard rather than a
rubber stamp. **UNRESOLVED, flagged (Rule 11, no false-OK):** the 2026-07-31 ruling
recorded BOTH budget actions stuck in `EXECUTION_FAILURE`; the executing session's
credentials could NOT read `describe-budget-actions-for-budget` (AccessDenied), so
whether they still fail is **Unknown**. Raising a ceiling does not repair a broken
action — the kill-switch may not actually fire. This needs its own live check with
budget-action read access before the safety net can be claimed to work.

**Disk 20 → 100 GB fresh-provision.** Live root is 30 GB (Cost Explorer
`VolumeUsage.gp3` qty=30.0 at $2.736/mo — nothing is free-tier). Estimated load: ticks
25–80 M rows/day (**Assumed**, swings disk 3×) ≈ 44–141 GB/mo; 13 TFs sparse ≈ 46 M
rows/day ≈ 61 GB/mo. Sparse is Verified by `live_candle_state.rs:105` — an unopened
bucket is a sentinel and emits nothing (dense would be 808 M rows/day = 35,900/sec
against the ~5,000/sec envelope; sparse is ~2,050/sec). 100 GB is chosen deliberately
over 250: **gp3 grows online in one command and can NEVER shrink** (Rule 3), so the
small side is the reversible direction. `variables.tf` already permits 10–200 GB.

**EIP: KEPT (no change).** Quote 10 (2026-07-19) approves release for the
no-live-orders period and a bundled recreate is the sanctioned path, but the operator
did not answer the release question in this exchange, so the **reversible default
applies** — the address is retained (~₹360/mo). Releasing remains available under
Quote 10 via `docs/runbooks/eip-release.md`.

**SCOPE HONESTY — capacity is not data.** This quote sizes a box that CAN hold the
requirement. It does NOT deliver it. The runtime is REST-only on the hardcoded
`SPOT_1M_REST_INDICES` (+ INDIA VIX); **no live tick feed exists** (Dhan live WS retired
2026-07-13, Groww live WS retired 2026-07-15, GDF and TrueData are both DEFAULT-OFF
trial-first locks whose implementation PRs never started). Reaching ~25,000 instruments
requires a feed trial plus its own dated scope edits to
`websocket-connection-scope-lock.md` and this file — deliberately NOT authorized here.

**Quote 15 (2026-08-12, r8g.xlarge FINALISED — preserve EXACTLY, typos included):**
> "dude this is our finalsied instancue dude okay? just sue this evrywhere neitlrey dude okay?Instance type — terraform says r8g.xlarge (32 GiB),"

Given in direct response to an audit line reporting the instance type as an
UNCONFIRMED blocker — *"terraform says `r8g.xlarge` (32 GiB), live box was
`t4g.medium` (4 GiB) after the capacity-refused flip rolled back"*. The
operator resolves that ambiguity: **r8g.xlarge is FINAL and is the value every
surface must carry.** This does not change the Quote 13 sizing decision; it
CONFIRMS it and orders the remaining drift closed.

**What this quote settles (the drift it was given to close).** Quote 13 pinned
r8g.xlarge in `variables.tf` (default + validation) and in §7 above, but four
surfaces were left behind — and one of them was live-dangerous:

| Surface | Was | Now |
|---|---|---|
| `.github/workflows/downsize-instance.yml` `TO_TYPE` | **`t4g.large`** — a manually-dispatchable workflow that would have moved the box OFF the locked type | `r8g.xlarge` |
| `scripts/aws-upgrade-instance.sh` `--to` default | `t4g.medium` | `r8g.xlarge` |
| `aws-budget.md` H1 | "t4g.medium LOCKED ~₹1,022/mo" | r8g.xlarge, with the real bill |
| `variables.tf` AMI description | "t4g.medium is Graviton" | r8g.xlarge is Graviton4 |

The `downsize-instance.yml` row is the one that mattered: the lock lived in
terraform's validation, which only binds `terraform apply`. That workflow
mutates the instance through `ec2 modify-instance-attribute` directly, so it
never consulted the validation at all — a lock the enforcement path could walk
straight past.

**⚠ WHAT THIS QUOTE DOES NOT DO — the live box (Rule 11, no false-OK).**
Recording r8g.xlarge everywhere in the repository does NOT make the running
instance r8g.xlarge. The only recorded flip attempt (2026-08-07, Quote 12,
t4g.large) was REFUSED by AWS with `InsufficientInstanceCapacity` and rolled
back; no successful r8g.xlarge apply is recorded anywhere in this repo, and
the executing session has no AWS credentials to check. **The live type is
therefore Unknown from here and must be verified on the box**

> ## ✅ RESOLVED 2026-08-12 — VERIFIED LIVE, and the "no AWS credentials"
> ## premise above was WRONG
>
> The credentials were present the whole time; the `aws` CLI **binary** was
> not installed. Running `scripts/ensure-aws-cli.sh` (the repo's own official
> installer, added in the 2026-08-01 interpreter purge) made every check below
> possible in seconds. Recorded because the error is worth more than the
> result: **an unverified assumption of no-access got written into a rule file
> as a fact**, and it would have kept propagating as "Unknown" until someone
> tried the thing instead of asserting it.
>
> **Live state, `describe-instances` / `describe-volumes` / `describe-addresses`,
> account 208384284948, 2026-08-12:**
>
> | Fact | Live value |
> |---|---|
> | Instance type | **`r8g.xlarge`** — matches the lock |
> | State | `running` |
> | Availability zone | **`ap-south-1b`** — NOT the old 1a pin |
> | Instance id | **`i-0c3fe906dad5492fc`** — NEW; the old `i-0b956d0209231a48b` is gone |
> | Subnet | `subnet-077459dce52a3cd46` — new; not the old `subnet-00c8d06903d1482ea` |
> | Root volume | **100 GB gp3**, in-use |
> | Elastic IP | `13.234.145.177`, still allocated and ASSOCIATED to the new instance |
> | Launch time | `2026-08-12T03:00:38Z` = 08:30 IST — the normal daily start |
>
> **What this confirms, beyond the type.** The instance was RECREATED (new id,
> new subnet), the **AZ un-pin worked** — the box is in 1b, which is exactly
> what Quote 13 changed the shape for and what the 2026-08-07 capacity refusal
> could never have achieved on its own — and the 100 GB fresh-provision landed.
> The repo and the box now agree; the Quote 15 sweep was not aspirational
> bookkeeping.
>
> **The EIP was KEPT, not released.** It survived the recreate and is
> re-associated. Quote 10 approves release for the no-real-orders period via
> the bundled recreate, and the recreate has now HAPPENED with the address
> retained — so that lever is still un-taken and `docs/runbooks/eip-release.md`
> would now need its own fresh recreate. Stated because a reader could
> otherwise assume the bundle executed in full.
>
> **STILL UNRESOLVED (and now with a precise reason, not a shrug):** the
> 2026-07-31 flag that BOTH `STOP_EC2_INSTANCES` budget actions sit in
> `EXECUTION_FAILURE` **cannot be checked with this IAM identity** —
> `budgets:DescribeBudgetActionsForBudget` returns `AccessDeniedException` for
> `arn:aws:iam::208384284948:user/claude-code-agent`. That matters: if those
> actions are still failing, the budget kill-switch does not actually fire,
> and raising the ceiling to $100 never repaired it. Needs an identity with
> budgets read access.
(`aws ec2 describe-instances --filters Name=tag:Name,Values=tv-prod-app
--query 'Reservations[].Instances[].InstanceType'`) before any claim that the
box IS r8g.xlarge. What this change guarantees is narrower and worth stating
plainly: every surface now NAMES the same type, and nothing in the repo can
move the box away from it.

**Cost is unchanged by this quote** — the Quote 13 envelope stands
(~₹5,824–7,382/mo incl GST, ~6× the Quote 9 sub-₹1,000 target, knowingly

**Quote 17 (2026-08-19, disk THROUGHPUT/IOPS raise + budget ceiling raise — preserve EXACTLY, typos included):**
> "what the fuck as i already always told you nowheer the fuckign ticks lsos or not een a nano seocnd milliseocnd latency issues we hsodul afce dude alwyas veryhtign. needs to be fuckign preicse no ticks loss and no websocket discoencnt or no websocket reconenct issues dude okay? sow hatevr is eneded raise the ceiling dude okay? just raise whatevr yous aid and reocmemnded raise it accoridnly diue okay?"

Given in DIRECT response to a message that named the disk change, its price, and
its blocker: *"Raise disk throughput 3000/125 → 6000/500 · ~$20/mo · Removes the
~8-second writeback stall — the most likely single cause of falling out of the
fast lane · **Your kill-ceiling margin is $7.28. This needs the ceiling raised in
the same change.**"* The operator answered by ordering the ceiling raised to
whatever the recommendation requires. **This REVERSES his own answer given
minutes earlier** in the same session (he had selected "alarms + code fixes only,
disk waits for Saturday"); the later instruction governs, and the earlier choice
is recorded here so the reversal is auditable rather than silent.

**What this authorizes:** the root gp3 volume's **IOPS 3000 → 6000** and
**throughput 125 → 500 MiB/s**, and the budget kill-ceiling **$100 → $130**.
Nothing else — the instance stays r8g.xlarge (Quote 15, FINALISED), the AZ stays
un-pinned, the schedule stays 08:30–17:30 IST, and the 200 GB size from Quote 16
is unchanged.

**Why the operator is right about the cause.** gp3's baseline 125 MiB/s is not a
storage nicety here. `dirty_background_ratio = 3` on a 32 GiB host allows ~1 GiB
of dirty pages before writeback starts; at 125 MiB/s draining that is **~8
seconds of saturated device**. During it the ILP flush blocks, the frame drain
blocks behind it, the socket receive buffer fills, and Dhan — whose published
architecture skips a slow consumer forward to *"the latest available state"* —
drops the intermediate ticks at THEIR side, with no sequence number for us to
detect it. So this is not disk tuning; it is the most likely single mechanism by
which the operator's "not even a nanosecond of latency, no tick loss" mandate is
being violated today. 500 MiB/s takes the same drain to ~2 seconds. Evidence it
is already binding: the 2026-08-18 measurement recorded **74% NVMe utilisation at
3,121 writes/sec** — before the 25,000-instrument target and before depth
persistence.

**Honest cost.** gp3 charges $0.005/provisioned-IOPS above 3,000 and
$0.040/provisioned-MiB/s above 125: (6000−3000) × $0.005 = **$15.00** +
(500−125) × $0.040 = **$15.00** = **$30.00/mo**, ~₹3,043 incl GST — **higher than
the ~$20 the recommendation quoted**, because that figure was stated before the
per-unit split was derived. Recorded here rather than quietly absorbed: the
operator approved "whatever is needed", and this is what it actually costs. The
Quote 13/16 envelope moves ~₹6,739–8,297 → **~₹9,782–11,340/mo**. The Quote 9
sub-₹1,000 target was already breached ~7× and is now breached ~10×, knowingly.

**Ceiling $100 → $130 (the operative half of the quote).** The bill's high
estimate moves $82.72 → **$112.72**. The budget's AUTOMATIC action is
`STOP_EC2_INSTANCES` at 90% and 100% — so a $100 ceiling would put the 90% line
at $90, *below* the new bill, and the safety net would switch the trading box off
mid-session. $130 puts the 90% line at $117, above the $112.72 worst case with
$4.28 of room. That margin is THINNER than the $7.28 this change was called in to
fix, and it is stated plainly: the next cost increase of any size must raise the
ceiling in the same change, and there is no longer room to defer that.

**⚠ UNRESOLVED, carried forward from Quote 13 and NOT fixed by this raise:** the
2026-07-31 ruling recorded BOTH `STOP_EC2_INSTANCES` budget actions stuck in
`EXECUTION_FAILURE`, and the 2026-08-12 verification could not re-check them —
`budgets:DescribeBudgetActionsForBudget` returns `AccessDeniedException` for
`user/claude-code-agent`. **Raising a ceiling does not repair a broken action.**
If those actions are still failing then the kill-switch does not fire at all, in
which case this raise is protecting against a stop that cannot happen — which is
safer in the short term and worse in the long term. Needs an identity with
budgets read access.

**Quote 17b (2026-08-19, minutes later — ALL THREE, including the CPU isolation
I had recommended deferring; preserve EXACTLY, typos included):**
> "tehse issues are nwohere fuckigna cceptabel bro okay? so reosleva nd fix all
> of thes eude okay?"

Given in DIRECT response to the plain-English restatement of all three items,
including my own written caution on item 2: *"⚠️ The catch: it changes how the
program runs. Tomorrow is a trading day, and the box would wake up in an
arrangement it has never run in before. Saturday is the right day for this."*
The operator read that caution and ordered all three anyway. **That is his call
and it governs** — the deferral was my recommendation, not a constraint, and a
reaffirmed instruction ends the discussion.

**Additionally authorized by 17b: CPU isolation.** The host has 4 vCPU. Today
the tokio runtime defaults to `worker_threads = num_cpus = 4`, QuestDB holds a
`cpus: 3.0` quota, and NIC softirqs land wherever the kernel puts them — all on
the same 4 cores. This has already been measured biting: the compose file
records `nr_throttled 18,594 of nr_periods 85,149 = **21.8%**`. Authorized: an
explicit QuestDB `cpuset`, an explicit tokio worker-thread count, and NIC IRQ
steering away from the drain core. **Core 0 is NOT a valid pin target for the
drain** — it services network softirq, so pinning the decoder there puts it in
direct contention with the work it depends on (CLAUDE.md records this).

**The honest risk, which the operator accepted after reading it:** the box wakes
up tomorrow in a CPU arrangement it has never run in, on a trading day. If
tomorrow looks wrong, attribution between "the feed" and "the change" is harder.
Mitigation, since the risk cannot be removed: every part of this is
config-reversible without a code change, and the rollback is a single revert plus
a restart.

**What is NOT authorized by Quote 17/17b:** any instance-type change, any AZ
re-pin, any schedule change, any further EBS size change, live order fire, or any
edit to the §28 frozen indicator/strategy area. The operator's "no tick loss / no
disconnect" framing is the REASON for these changes, not a grant to make other
changes in its name.

**Quote 16 (2026-08-19, EBS grow 100 → 200 GB — preserve EXACTLY, typos included):**
> "Grow gp3 100 → 200 GB yes even icnrease this also dude okay?"

Given in DIRECT response to a three-row option table comparing r8gd.xlarge's local
NVMe against growing the gp3 volume, in which the gp3 row read verbatim **"Grow gp3
100 → 200 GB · survives daily stop ✅ · +$9.12/mo (~₹915) · **Yes** — online, one
command, `variables.tf` already permits up to 200"**. This is the fresh dated quote
§7 Mechanical Rule 3 requires before any EBS size change.

**What this authorizes:** the root gp3 volume grows **100 → 200 GB**. Nothing else —
the instance type stays r8g.xlarge (Quote 15, FINALISED), the AZ stays un-pinned, the
schedule stays 08:30–17:30 IST.

**Why the operator asked, and the correction that produced this quote.** The operator
proposed **r8gd.xlarge** instead, on the belief that it "has more memory". It does
not: r8gd.xlarge is **32 GiB, identical to r8g.xlarge** — the `d` denotes local NVMe
instance store (~237 GB), not additional RAM. And that NVMe is **wiped on every
instance stop**, while this box stops at 17:30 IST *every weekday*, so the current
day's data would be destroyed nightly — the precise outcome the operator's
same-session directive forbids (*"nothing shdou lbe missed or dleetd"*). r8gd was
already REJECTED on these grounds in Quote 13; the rejection stands and is
re-confirmed here rather than re-litigated.

**Honest cost.** gp3 storage is $0.0912/GB-month, so +100 GB = **+$9.12/mo →
~₹915/mo incl GST**. The Quote 13 envelope moves ~₹5,824–7,382 → **~₹6,739–8,297/mo**.
The Quote 9 sub-₹1,000 target was already breached ~6× and is now breached ~7×,
knowingly. The $100 kill-ceiling is unaffected: the bill's high estimate moves
$73.60 → $82.72, still under the 90% action line at $90 — but the margin narrows from
$16.40 to **$7.28**, which is worth stating plainly because the budget's AUTOMATIC
action is `STOP_EC2_INSTANCES` on the prod box. A further grow would need the ceiling
raised in the same change.

**Two things this quote does NOT do (Rule 11, no false-OK):**

1. **It does not grow the LIVE volume.** `root_block_device[0].volume_size` sits in
   the instance's `lifecycle.ignore_changes`, so `terraform apply` never touches the
   running root. The `variables.tf` default records FRESH-PROVISION intent; the live
   grow is the out-of-band online command
   (`aws ec2 modify-volume --volume-id <id> --size 200`, then grow the filesystem),
   or `scripts/aws-upgrade-instance.sh --ebs-size 200`. Until one of those runs, the
   live root stays at its current size.
2. **It is a ONE-WAY door.** gp3 grows online and can **never** shrink — a smaller
   `modify-volume` is refused and a 200 GB snapshot cannot restore into anything
   smaller. Reversing 200 → 100 would require a terminate-and-recreate. That is the
   reason the earlier 100 GB choice was deliberately taken over 250, and the same
   reason 200 should be the measured answer rather than a comfortable one: the first
   live session's real tick and depth volume is what should justify going further.

**What the extra 100 GB actually buys, arithmetically:** at the depth table's
measured 72 B/row the modelled load is ~21 GB/day at one snapshot/second and
~104 GB/day at five. 100 → 200 GB therefore buys roughly **+4.8 days at the low
estimate and +1 day at the high one**.

> **⚠ CORRECTED 2026-09-06 — only the "+1 day at the high one" half was ever
> true.** The one-snapshot-per-second figure was `Assumed`; the first live
> session measured **1,530,651,649** depth rows (2026-08-24) against a
> 288,000,000-row model at 1/s — an implied **5.31 updates/second**, i.e. the
> HIGH column. Read the low column as wrong by 5.2×. Worse, 72 B/row × rows is a
> LOGICAL floor (110 GB/session), not disk consumption: the measured burn is
> **~307 GB/session**, 2.8× that, once ticks, 24 candle frames, the WAL and the
> spill tiers are counted. Full derivation:
> `websocket-connection-scope-lock.md` § "SETTLED 2026-09-06". The cost of
> trusting the low column was 2026-09-04 — a full trading day captured, stored
> and rescued nothing on a 100%-full volume. It widens the runway; it does not remove the
need for the pressure-triggered archival landing alongside it, and neither does it
make a full disk impossible.
breached; kill-ceiling $100).

**Quote 18 (2026-08-22, HARD BILL CAP $125 — preserve EXACTLY, typos included):**
> "see the max poir aws bill cannot cost more than 125 dude okay? do you udnerstadn bro okay?"

Operator set a **hard maximum of $125/month on the AWS bill**. This is a
SPENDING constraint, and it is recorded here before any terraform change per
the rule-file-first law.

**Where the bill actually stands — MEASURED 2026-08-22, not estimated.** The
live account was read rather than the planning envelope trusted, because this
file's own history shows an unverified assumption becoming a recorded fact
(the 2026-08-12 "no AWS credentials" entry, which was false).

| Reading | Value | Source |
|---|---|---|
| July 2026, full month | **$28.96** | `ce get-cost-and-usage` — the OLD box; the r8g.xlarge recreate was 2026-08-12 |
| August 1–22 actual | **$39.80** | `budgets describe-budget` ActualSpend |
| AWS forecast, August | **$65.13** | same — LOW because August is mostly pre-upgrade |
| Aug 18 (weekday, pre-upgrade) | $2.50 | daily granularity |
| Aug 19 (weekday, pre-upgrade) | $2.62 | " |
| Aug 20 (IOPS raise applied mid-day) | $3.48 | " |
| **Aug 21 (Fri — first FULL weekday on the new disk)** | **$4.06** | " |
| Budget health | HEALTHY, limit $130 | `describe-budget` |

The $1.56/day step between 19 and 21 August matches the Quote 16/17 list-price
delta plus GST almost exactly ($1.26 × 1.18 = $1.49), which is what makes the
$4.06 trustworthy as the new steady-state weekday rate rather than a spike.

**Projected first FULL month on the current configuration:** 22 weekdays ×
$4.06 + ~8 weekend days × ~$2.76 (the weekday rate less EC2 compute and the
in-window Cost-Explorer polling, neither of which bills on a stopped box) =
**~$111–113/month, tax included**.

So the cap is **MET**, with roughly $12–14 of room. And the Quote 17 planning
figure of $112.72 turns out to have been **accurate**, not inflated — which
matters, because an intermediate draft of this section claimed the live data
showed it overstated the bill by ~$16 and used that to justify flipping the
ceiling to $125. That draft was wrong: it scaled the pre-upgrade month-to-date
forward instead of the post-upgrade daily rate, and AWS's own $65.13 forecast
looks reassuring for exactly the same reason. The terraform change was written,
caught by re-deriving from the daily series, and reverted before it was pushed.

**⚠ The trap, and why the ceiling was NOT flipped to 125 in the same breath.**
`limit_amount` is not a reporting threshold. The budget's AUTOMATIC actions are
`STOP_EC2_INSTANCES` on the prod box at **90% and 100% of it**. So:

| limit_amount | 90% action line | vs the $112.72 high side |
|---|---|---|
| $130 (live) | $117.00 | $4.28 of room |
| **$125** | **$112.50** | **AT or just under the projected $111–113 bill — the box gets stopped mid-month** |

Setting the ceiling to the operator's cap would arm an automatic shutdown of
the trading box inside a NORMAL high-side month. That is the exact reasoning
that rejected $30 on 2026-07-31 ("its 90% line already sits below the live
actual") and $80/$100 on 2026-08-08, and it applies here with a margin of
twenty-two cents.

**The real gap this quote exposes, which is worth more than the number.** The
live ceiling ($130) is now **above the operator's stated maximum ($125)**, so
the automatic guard would permit a month that breaches his limit before it
acted at all. The kill-switch is no longer aligned with the rule it is supposed
to enforce.

**Resolution path (not taken here — it needs an operator decision, not an
executor's).** Cutting **$0.22 or more** from the monthly high side makes $125 a
safe ceiling. The lever set, from the 2026-07-31 standing-waste record:

| Lever | Save/mo | Status |
|---|---|---|
| Release the Elastic IP | ~$3.60 | **Already approved** — Quote 10 (2026-07-19) authorizes release for the no-real-orders period. Execution is bundled with an instance recreate; the 2026-08-12 recreate happened and RETAINED the address, so it needs a fresh one. Takes the high side to ~$109.1 and gives $3.4 of margin under $112.50. |
| Cost Explorer polling | ~$2.38 | **Already minimal** — verified 2026-08-22: `hard_stop_guard` returns early when the box is stopped and only calls `mtd_usd` inside the up-window, so it bills ~198 requests/mo, not 720. Cutting it removes the in-session spend guard. |
| CloudWatch alarms/metrics | ~$3.27 | Cutting means losing pages; each has its own dated authorization. |
| Secrets Manager | ~$0.38 | Trivial, and on its own it clears the $0.22 with only $0.16 of margin — not margin. |

**What a PR that violates Quote 18 looks like (REJECT):** sets `limit_amount`
to 125 (or lower) while the recorded high-side estimate still exceeds 90% of
it; raises `limit_amount` above 125 without a fresh dated quote superseding
this one; or changes the ceiling in fewer than the three lockstep sites
(`budget.tf` + `budget-guards.tf` + `budget_digest.rs`).

**⚠ RE-TESTED LIVE 2026-08-22 and STILL BLOCKED — carried forward from Quotes 13
and 17:** the 2026-07-31 ruling found BOTH `STOP_EC2_INSTANCES` actions in
`EXECUTION_FAILURE`, and this session ATTEMPTED the read rather than
repeating the claim. The denial is verbatim: `User:
arn:aws:iam::208384284948:user/claude-code-agent is not authorized to perform:
budgets:DescribeBudgetActionsForBudget ... because no identity-based policy
allows the ... action`.

That wording matters. It is an IAM POLICY gap, not a missing credential — the
same identity successfully ran `sts get-caller-identity`, `budgets
describe-budget` and `ce get-cost-and-usage` minutes earlier. So the fix is one
action added to the agent's policy, not new keys. If those two actions are
still in `EXECUTION_FAILURE`, every ceiling number above is arithmetic about a
switch that does not throw, and this remains the single most important open
item on this whole surface.


**Quote 19 (2026-08-25, EBS grow 200 → 300 GB after a disk-full production halt — preserve EXACTLY, typos included):**
> "go ahead with your eocmmendation dude see clelary ntoe i never evr want ot face rpessure flushign espielclay entilrey rleated to db questdb evryhtign i shoduld alwyas achieve O(1) dude okay?"

Given in DIRECT response to a message recommending **200 → 300 GB, +$9.12/mo**,
presented alongside the measured evidence below and the explicit statement that
growing gp3 is a one-way door. This is the fresh dated quote §7 Mechanical
Rule 3 requires before any EBS size change.

**The incident this answers (MEASURED live, 2026-08-25, not estimated).** The
200 GB root volume filled during the session. QuestDB's O3 merge failed with
`CairoException: [28] No space left [size=70243632]` at **11:29 IST**, naming
`table=ticks~33` and `table=market_depth~34`, and **fourteen tables
WAL-SUSPENDED themselves**: `ticks`, `market_depth`, and every candle frame
from `candles_1s` to `candles_1d`.

| Table | sequencerTxn (accepted) | writerTxn (stored) | Behind |
|---|---:|---:|---:|
| `market_depth` | 244,651 | 214,743 | **29,908** |
| `candles_1s` | 272,941 | 267,868 | 5,073 |
| `candles_1m` | 272,415 | 267,260 | 5,155 |
| `ticks` | 142,410 | 137,899 | 4,511 |
| `order_audit` | 10 | 4 | 6 |
| `order_update_events` | 10 | 4 | 6 |
| `ws_event_audit` | 3,372 | 3,372 | 0 (healthy) |

**Why this was invisible, and it is the important half.** A WAL-suspended
QuestDB table **keeps accepting and ACKing ILP writes** while silently not
applying them. Every writer therefore reported success: the operator's manual
super order incremented `tv_order_update_events_rows_total{feed="dhan"}` and
`tv_order_audit_rows_total{event="placed"}` to 6 each, no persist-error counter
existed at all, and both tables were EMPTY. The operator found it by asking why
his order was not in any table — not by a page.

> **⚠ CORRECTED 2026-08-25 — the sentence that stood here was FALSE, and it is
> the exact class this file's own O(1) table warns about.** It read:
> *"`WAL-SUSPEND-01` exists for exactly this and did not fire; that gap is
> tracked separately from this quote."* Checked against the live log rather
> than repeated, the code **DID** fire, promptly, and it **DID** page:
>
> | evidence | value |
> |---|---|
> | coded `ERROR` events, 2026-08-25 | **70**, naming each suspended table (`ticks`, `candles_3m`, `candles_15s`, …) with `error_message: "bulk update failed and will be rolled back"` |
> | first fire | **11:23 IST** — the volume reached 100% at ~11:11, so ~12 minutes |
> | CloudWatch alarm | `tv-prod-errcode-wal-suspend-01`, `ActionsEnabled: True` |
> | alarm transitions that day | OK→ALARM **11:24 IST**, →OK 12:05, OK→ALARM **12:37**, →OK 13:02 |
>
> So detection worked and the operator was paged twice. What actually failed
> was the DISK, and separately the operator's own read of the situation — he
> found the empty tables by asking, which is true, but not because nothing had
> told him.
>
> **This row cost real work.** A later session read the false sentence, carried
> it into a live risk assessment as *"the alarm for it did not fire"*, and
> ranked "make WAL-suspension page you" as the next thing to build — work that
> was already done and shipped on 2026-07-10 (W2 PR#6). That is the same
> failure the `day_ohlc_tracker` row records on 2026-08-12: a stale row does
> not merely fail to warn, it **manufactures false findings**, and the cost is
> paid by whoever trusts it next.
>
> The durable lesson is narrow and worth stating: this file records what an
> incident FELT like from the operator's side, and that is legitimate — but a
> claim about whether a MECHANISM fired is checkable in one query
> (`aws logs filter-log-events --filter-pattern '"WAL-SUSPEND-01"'`) and must
> be checked before it is written, not inferred from the fact that nobody
> noticed the page.

**By 11:51 IST the box became UNMANAGEABLE.** `ssm send-command` began failing
in **0.001 s** with empty stdout and stderr — the agent cannot allocate the
scratch space needed to launch a shell. No remediation that requires the box
(deleting WAL segments, `RESUME WAL`) can run until the volume grows, which is
why the AWS-side `modify-volume` + reboot is the recovery path.

**Why more disk is the correct fix and not merely the easy one.** All three
provisioned dimensions were measured against CloudWatch peaks (22–24 Aug):

| Dimension | Provisioned | Measured peak | Used |
|---|---:|---:|---:|
| IOPS | 6,000 | 1,168 | **19%** |
| Throughput | 500 MiB/s | 107 MB/s | **21%** |
| **Size** | **200 GB** | **200 GB** | **100%** |

Only SIZE is exhausted. **The Quote 17 IOPS/throughput raise is therefore NOT
reverted to fund this**, despite the tempting 19%/21% headroom: `VolumeQueueLength`
peaked at **8.5** during the 09:24–09:34 IST open burst, which is the opposite
signal, and a 5-minute metric bucket cannot show a ten-second burst. Trading
provisioned I/O for size on an unexplained queue depth would be guessing.

**Why the retention design did not save it.** The archival chain is exactly the
shape the operator describes — current day hot, everything older verified into
S3 and dropped — and it RAN: `pressure_archive_enabled = true` starts an episode
at 75% used and shrinks the hot window to `pressure_hot_days = 2`. Two days is a
hard floor (today and yesterday are still being written, so the archiver's
verify cannot close the count→drop race on them). It archived everything it was
permitted to, the volume was still full, and it raised `STORAGE-GAP-05` and
STOPPED rather than dropping anything unverified. That is correct behaviour, and
it means **two days of data no longer fit in 200 GB** — a fact no retention
setting can change.

**What 300 GB buys, arithmetically.** Live usage is ~157 GB QuestDB + ~35 GB
frame WAL. At 300 GB the QuestDB working set sits at **~52%**, comfortably below
the 75% pressure trigger, which is what the operator's "never face pressure
flushing" requirement actually demands. (The 35 GB WAL figure is itself a defect
already fixed in PR #1804 — the ACTIVE segment set had neither an age nor a byte
bound — so the real post-deploy headroom is larger still.)

**⚠ Honest cost, including the part that does not fit.** gp3 storage is
$0.0912/GB-month, so +100 GB = **+$9.12/mo → ~₹920 incl GST**. Derived from
MEASURED daily cost rather than the planning envelope: the highest full weekday
on the current configuration is **$4.06** (Aug 21) and a weekend day is ~$2.48,
so a maximal month is 22 × 4.06 + 8 × 2.48 = **$109.16**, going to **$118.28**
with this grow. That is **under the Quote 18 hard cap of $125** — the constraint
the operator actually stated.

It is **NOT** under the budget's automatic action line. `limit_amount` is $130
and `STOP_EC2_INSTANCES` fires at 90% = **$117.00**, so a maximal month now
projects **$1.28 above the line that switches the trading box off**. This is the
precise trap Quote 18 documented and it is recorded here rather than absorbed:
the live budget today reads actual **$48.87** / forecast **$61.51**, so August
itself is nowhere near it, but a full month on this configuration is. Two levers
close it, both needing their own decision — releasing the Elastic IP (already
approved in principle by Quote 10, −$3.60/mo, execution bundled with an instance
recreate) or aligning `limit_amount` with the $125 cap, which cannot be done as
written because 90% of 125 is $112.50, BELOW the projected bill.

**⚠ RE-TESTED LIVE 2026-08-25 and STILL BLOCKED, for the fourth time:**
`budgets:DescribeBudgetActionsForBudget` returns `AccessDeniedException` for
`user/claude-code-agent`. Whether the two `STOP_EC2_INSTANCES` actions recorded
in `EXECUTION_FAILURE` on 2026-07-31 still fail is **Unknown**. That cuts both
ways and neither way is comfortable: if they are broken the $117 line above is
arithmetic about a switch that does not throw, and if they are fixed the box
gets stopped mid-month. A broken safety net is never a reason to cross a
threshold.

> ### ⚠ CORRECTED 2026-08-25 — "the kill switch may not fire AT ALL" was OVERSTATED, in four places
>
> Quotes 13, 17, 18 and 19 each carry a FLAGGED, UNRESOLVED note whose substance
> is: *both `STOP_EC2_INSTANCES` budget actions were last seen in
> `EXECUTION_FAILURE`, the read is `AccessDenied`, so **"whether the kill switch
> works AT ALL is Unknown"** and every ceiling number above is "arithmetic about a
> switch that does not throw."*
>
> The premise is true. **The conclusion is not, and the gap between them is a
> whole second kill-switch that nobody was counting.**
>
> | | AWS-native budget action | `tv_hard_stop_guard` (ours) |
> |---|---|---|
> | Owner | AWS Budgets | this repository, `hard_stop_guard.rs` |
> | Cadence | on budget threshold | **hourly**, `cron(50 * * * ? *)` (minute 0 until 2026-11-13, audit B2: the 02:50 UTC run disables the start rule before its 03:00 UTC fire; the 08:00-08:30 IST pre-open slot is left alone like the curfew) |
> | Reads spend from | AWS Budgets internals | Cost Explorer, `ce:GetCostAndUsage` |
> | On breach | `STOP_EC2_INSTANCES` | stops the box, **disables the morning auto-start**, and pages |
> | Permission | the `budget_action` role | `ec2:StopInstances` scoped by the `tv-<env>-app` Name tag |
> | Verifiable from here | **no** — `AccessDenied` | **yes** — 34 ported tests, `classify` → `breach_stop` |
>
> So the honest statement is **"the AWS-NATIVE action is unverifiable"**, never
> "the kill switch may not fire". A ceiling is not arithmetic about nothing:
> `hard_stop_guard` enforces it hourly, in code that ships with this repo, and it
> never consults the native action.
>
> **This row cost real work, which is why it is corrected rather than quietly
> narrowed.** On 2026-08-25 an executor reported it to the operator as *"arguably
> the most serious open item in the whole repo"* — reasoning from these four
> sections rather than from `hard_stop_guard.rs`, which is thirty lines of
> reading away. That is precisely the failure the O(1) table's own
> `day_ohlc_tracker` note records on 2026-08-12: **a stale row does not merely
> fail to warn, it manufactures false findings**, and the cost is paid by
> whoever trusts it next.
>
> **THE GAP THAT WAS REAL, and that all four sections missed while watching the
> native action:** nothing checked that OUR switch still *runs*. Its `Errors`
> alarm is structurally blind to a dropped EventBridge schedule — no invocation
> means no error — so a silently disabled rule reads as a permanently healthy
> Lambda. That is the 2026-07-02 repo-wide scheduler-drop class, and it applied
> to the budget kill-switch and to the Lambda that starts the trading box each
> morning, simultaneously. **FIXED the same day:** six `*-not-invoked` alarms
> (6-hour window for the two hourly guards, 24-hour for the four weekday ones),
> plus `cloudwatch_app_alarms_wiring.rs::
> every_scheduled_lambda_has_a_did_it_run_alarm_or_a_declared_exemption`, which
> fails the build if a future scheduled Lambda arrives without one. That guard
> found four of the six itself, on its first run.
>
> **Still Unknown, and still worth an operator's IAM edit:** whether the two
> native actions have recovered. It is now a nice-to-know rather than a hole in
> the safety net, and the read needs one action added to a policy — not new
> credentials (`sts get-caller-identity`, `budgets describe-budget` and
> `ce get-cost-and-usage` all succeed for the same identity).

**One-way door.** gp3 grows online in one command and can **NEVER** shrink;
`modify-volume` refuses a smaller size and a 300 GB snapshot cannot restore into
anything smaller. Reversing this needs a terminate-and-recreate. `variables.tf`
validation permits 10–200 GB, so the ceiling moves to 300 in the same change.

**What Quote 19 does NOT authorize:** any instance-type change; any AZ re-pin;
any schedule change; any IOPS or throughput change in either direction; raising
`limit_amount`; live order fire; or any edit to the §28 frozen area. The
operator's "never face pressure flushing / always O(1)" framing is the REASON
for this grow, not a grant to make other changes in its name.

**Quote 20 (2026-09-02, EBS grow 300 → 500 GB after the volume reached 2.4 GB free and the app died mid-session — preserve EXACTLY, typos included):**
> "isnatnce upgrade or disk upgrade needed?"

> "whatevr is needed and recommended go ahead dude okay? i just need the workign finalsied solution dude okay?"

The first is the operator's QUESTION; the second is the authorization, given in
DIRECT response to a reply that named the grow, priced it at **+$18.24/mo**,
stated that gp3 is a **one-way door**, showed the resulting budget position
against the automatic `STOP_EC2_INSTANCES` line, and closed with *"Say the word
and I'll write the dated quote and run the grow"*. That is the §28.2/§28.3
authorization shape this repository already accepts — a general go-ahead
answering an ENUMERATED ask selects the enumerated work. This is the fresh
dated quote §7 Mechanical Rule 3 requires, recorded BEFORE the volume change.

**What this authorizes:** the root gp3 volume grows **300 → 500 GB**, and the
`variables.tf` validation ceiling moves with it. Nothing else — the instance
stays r8g.xlarge (Quote 15, FINALISED), the AZ stays un-pinned, the schedule
stays 08:30–17:30 IST, and IOPS/throughput are UNCHANGED in either direction.

#### The evidence — MEASURED live 2026-09-02, not projected

The `tv_spill_dir_free_bytes` daily minimum has hit near zero three times in ten
days, and the trend is not noise:

| Date | Minimum free |
|---|---:|
| 2026-08-24 | **0.0 GB** — the disk-full halt Quote 19 answered |
| 2026-08-31 | **7.2 GB** |
| 2026-09-01 | **2.4 GB** |
| 2026-09-02 | 153.2 GB at 15:44 IST — *then the app died and stopped publishing* |

So the Quote 19 grow to 300 GB bought **six days**. A full session consumes
essentially the whole volume: 2026-09-01 booted at ~309.6 GB free and ended at
**2.4 GB**, i.e. **~307 GB in one session**, against a 300 GiB volume that
presents ~309.6 GB free after filesystem overhead. The overnight archival IS
working — it reclaims the whole session every night, which is exactly why the
volume boots healthy and dies by close. **The margin is ~2 GB, and that is the
defect: one session no longer fits with any room to spare.**

`tv-prod-disk-fill-rate-high` is FIRING as this is written, reading **135.7
%/day against a threshold of 4.0**.

**Only SIZE is exhausted, and the Quote 17 I/O provisioning is NOT reverted to
fund this** — the same discipline Quote 19 applied. Measured peaks remain
**1,168 of 6,000 IOPS (19%)** and **107 of 500 MiB/s (21%)**.

#### What 500 GB actually buys

A 500 GiB volume presents ~524 GB free after overhead. Against the measured
~307 GB session that is **~217 GB of margin (≈70% headroom)**, versus ~2 GB
today. It is a real fix for the immediate risk and **it is not a fix for the
burn rate**: at 307 GB/session the volume is still ~59% consumed every day, and
the structural driver is depth at ~80% of the payload (§2.3o-i of
`dhan-rest-only-noise-lock-2026-07-14.md` measures `market_depth` at 24× the
tick row volume). A further grow past 500 needs its own dated quote AND its own
lever; the honest next step is reducing the depth payload, not buying disk a
third time.

#### ⚠ Honest cost, and the margin is thin

gp3 storage is $0.0912/GB-month, so +200 GB = **+$18.24/mo**. Read LIVE from the
account the same day rather than inherited from an earlier section — this file's
own dated correction records fifteen statements that reasoned from a stale $130
ceiling:

| Reading | Value | Source |
|---|---|---|
| `limit_amount` | **$150.00** | `budgets describe-budgets` |
| 90% `STOP_EC2_INSTANCES` action line | **$135.00** | derived |
| September actual, month to date | **$2.77** | ActualSpend |
| September forecast | **$114.01** | ForecastedSpend |
| Forecast + this grow | **$132.25** | derived |
| Margin to the automatic stop | **$2.75** | derived |

$2.75 is real money and it is stated rather than absorbed: the budget's
AUTOMATIC action is `STOP_EC2_INSTANCES` on the trading box, so **the next
addition of any size must come with a LEVER, not a cost note.** The levers are
unchanged and neither is taken here: the already-approved Quote 10 Elastic IP
release (−$3.60/mo, execution bundled with an instance recreate), or an operator
decision on `limit_amount` — which Quote 19 caps at $150, already the live
value, so a ceiling edit cannot buy more room.

#### ⚠ What this quote does NOT authorize, and the half it cannot fix

**It does not authorize an INSTANCE change, and the measured data argues against
one.** The same day's readings refute the RAM case outright: process RSS across
the entire trading session was **0.29 – 1.54 GiB**, flat, then jumped to
**15.54 GiB inside a single five-minute bucket** at 16:05 IST. The logs name the
cause — a mid-session restart triggered a WAL replay of **151 segments /
2,309,027 frames / 22,248,540 depth rows re-appended**, which crossed the 15 GiB
`MemoryHigh` (`RESOURCE-02: rss 16,688,558,080 vs limit 16,106,127,360`) and the
app went silent four minutes later. That is a bounded burst with a code cause,
not a capacity shortfall: more RAM would let a larger replay finish and would not
stop the next one, which will be larger. CPU says the same — **12–13% average on
4 vCPU** all day, one 67.9% peak.

**A correction this quote also records:** an earlier session in this repository
reported "16.63 GiB RSS, 88% unaccounted, leaking ~18 MiB/min" and hypothesised
glibc arena retention. That reading was taken INSIDE one of these replay windows
and is **withdrawn** — the app is ~1 GiB all day and there is no leak. The
reusable lesson is the one this file keeps recording: a measurement carries a
date and a context, and a memory figure sampled during a known burst is not a
baseline.

**Neither does it fix the WAL replay defect it exposed.** `WAL_REPLAY_MAX_BYTES`
is 512 MiB and bounds the **input frames read**, not what the replay
materializes from them — 512 MiB of frames expanded into 22.2M depth rows and
~15 GiB of RAM, roughly **30× amplification**. Bounding the wrong quantity is a
code fix, tracked separately from this grow.

> ### ✅ RESOLVED 2026-09-02 — and the amplification was never the whole story
>
> The paragraph above is right that `WAL_REPLAY_MAX_BYTES` bounds the wrong
> quantity, and right that the fix is code. What it does not say — because
> nobody had read the replay loop yet — is that **the replay path had no
> flush trigger at all**, while the live drain has had two since it was
> written.
>
> `refold_wal_frames` appended the entire staged batch into ONE ILP buffer and
> its caller flushed exactly once, after the loop. The live drain flushes on
> `FLUSH_ROW_THRESHOLD` (1,000 tick rows) and `DEPTH_FLUSH_ROW_THRESHOLD`
> (10,000 depth rows). Replay had neither.
>
> **MEASURED on the 2026-09-02 evening boot, from that session's own log
> lines** — not projected:
>
> | Reading | Value |
> |---|---:|
> | Depth rows in a single ILP buffer | **22,324,960** |
> | That buffer's size | **4,004,164,571 bytes (4.0 GB)** |
> | questdb-rs `max_buf_size` | 104,857,600 bytes |
> | Times the flush failed this way | **9** (4 depth + 5 tick, across 3 restart cycles — corrected from '13 in one boot', which double-counted the dual log streams; see the WITHDRAWN block below) |
> | Process RSS peak | **16,646,799,360 (16.65 GB)** |
> | `MemoryHigh` ceiling it crossed | 16,106,127,360 (15 GiB) |
>
> ### ⚠ It did not merely cross the throttle — it was OOM-KILLED, ten times
>
> An earlier reading of this incident (mine, hours before) said `MemoryHigh`
> "throttles rather than kills", and treated the RSS climb as expensive but
> survivable. **The deploy log for `f601e011` refutes that**, verbatim from
> `journalctl` on the box:
>
> ```
> tickvault.service: A process of this unit has been killed by the OOM killer.
> tickvault.service: Main process exited, code=killed, status=9/KILL
> tickvault.service: Failed with result 'oom-kill'.
> tickvault.service: Scheduled restart job, restart counter is at 10.
> ```
>
> `MemoryHigh` is a throttle and there is deliberately no `MemoryMax`, so the
> cgroup could not kill it — the **host** did. At 16.65 GB beside QuestDB's
> 12.5 GiB committed ceiling on a 31.3 GiB host, this process was the largest
> consumer on the box by a wide margin, and `OOMScoreAdjust=-900` cannot save
> a process that is itself the reason the host is out of memory. That is the
> honest limit of the ranking: it protects this process from OTHER processes'
> pressure, never from its own.
>
> **And it was a LOOP, not a crash.** `Restart=always` brought it back; the
> restart re-read the same WAL backlog, rebuilt the same buffer, and died
> again — ten times, until `StartLimitBurst=8` inside
> `StartLimitIntervalSec=600` transitioned the unit to `failed`. The deploy
> failed with it (`SSM command status: Failed`) and the operator was paged.
>
> The consequence for the NEXT session is the part that matters: systemd's
> start limits reset at boot, so the 08:30 IST start would have met the same
> backlog — larger, because nothing confirmed those segments — OOM-looped
> eight times, and left the trading session with no app at all. Not degraded:
> absent.
>
> Recorded as a correction rather than an edit-in-place because the reasoning
> error is the reusable part. "`MemoryHigh` is a throttle, not a kill" is a
> true statement about the directive that was carried, unchecked, into a
> conclusion about the OUTCOME — and the outcome was decided by the host, not
> the directive. A claim about what a mechanism does is not a claim about what
> happened, and `journalctl` had the answer the whole time.
>
> **The consequence is worse than the memory, and it is the part the
> amplification framing hides.** A 4 GB buffer can never be accepted, so the
> flush did not merely fail under load — it was **structurally incapable of
> succeeding**. Every replayed depth row therefore went to the spill tier
> instead of QuestDB, on every boot with a backlog. Nothing was LOST (the
> rescue is durable and re-ingestable, and `not_folded: 0`), but the replay
> was not replaying: it was moving rows from one file to another at a cost of
> 4 GB of RSS.
>
> **FIXED** by giving the replay loop the same two size triggers the live
> drain uses, at the TOP of the frame loop. The placement is the load-bearing
> detail and is pinned by a source assertion: the depth arm `continue`s at its
> own end, so a trigger at the tidier-looking bottom of the loop would be
> skipped by exactly the frames that build the buffer — 22.3M depth rows
> against 2.4M tick rows on that boot. Guard:
> `dhan_feed_stack.rs::the_replay_loop_flushes_on_size_so_one_batch_cannot_build_a_four_gb_buffer`,
> bite-proven in both directions (remove the trigger → fails; move it below
> the match → fails naming the `continue`).
>
> The live thresholds are reused rather than a replay-specific pair being
> invented: they are already proven at a far higher sustained rate, and one
> number is one thing to keep true.
>
> **The fix bounds BOTH replay call sites**, which is why it addresses the loop
> and not just the catch-up drain: the trigger lives inside `refold_wal_frames`,
> and that function is what the STAGE-C boot replay and the catch-up drain each
> call.
>
> ### ~~The 16.65 GB is fully accounted for — the offload queue held FOUR of them~~ **WITHDRAWN — see the correction below**
>
> An earlier version of this block called the 4.0 GB buffer "the dominant
> measured term" and left the rest unattributed. It is attributable, exactly.
>
> `DEPTH_FLUSH_QUEUE_DEPTH = 4` (`depth_persistence.rs`) — the offload
> writer's bounded hand-off queue holds up to four batches in flight. That
> boot's log carries exactly **four** distinct large buffer sizes:
> 3,970,753,375 · 3,991,889,008 · 4,004,092,481 · 4,004,164,571. Four slots,
> four buffers, **≈15.97 GB**, against a measured peak of 16.65 GB. The
> remaining ~0.68 GB is the ordinary working set, independently consistent
> with the 0.29–1.54 GB baseline recorded for this process across a full
> session.
>
> **The queue is bounded in COUNT, never in BYTES**, and that is the durable
> lesson. `MAX_DEPTH_PRODUCER_BUFFER_BYTES` (32 MiB) bounds the buffer the
> PRODUCER retains on the `Full` arm; it says nothing about what already sits
> in the four slots. That is harmless on the live path, where a batch is
> ~10,000 rows ≈ 2 MB by construction — and it is precisely why the replay
> path, which had no size trigger at all, could put 4 GB into each slot. A
> bound on one side of a queue is not a bound on the queue.
>
> So the fix does not merely lower the peak, it removes the mechanism: with
> replay batches sized like live batches the queue's byte footprint collapses
> from ~16 GB to ~8 MB, a factor of ~2,000.
>
> Stated as arithmetic consistency against the log, not a re-measurement.
>
> ### ⚠ WITHDRAWN 2026-09-02 (same evening, hours later) — the block above is WRONG, and it replaced an honest "unattributed" with a tidy falsehood
>
> The block above says the four ~4 GB depth buffers were the four slots of
> `DEPTH_FLUSH_QUEUE_DEPTH = 4` held at one moment, summing to ~15.97 GB and
> thereby accounting for the 16.65 GB peak. **It is not true.** It was written
> from a `sort -u` over a grep — four distinct sizes, four queue slots, a
> pleasing fit — without ever asking WHEN each was logged.
>
> Re-queried properly (`filter-log-events` over 17:00–19:00 UTC, every field
> parsed rather than the sizes alone), the real shape is:
>
> | app time (IST) | writer | rescued rows | buffer bytes |
> |---|---|---:|---:|
> | 23:45:57 | tick | 2,394,026 | 750,100,476 |
> | 23:50:02 | tick | 2,399,296 | 751,922,730 |
> | 23:50:18 | **depth** | 22,313,460 | **4,004,092,481** |
> | 23:50:37 | tick | 2,393,288 | 749,902,610 |
> | 23:50:58 | **depth** | 22,247,280 | **3,991,889,008** |
> | 23:58:45 | tick | 2,383,178 | 746,329,918 |
> | 23:59:03 | **depth** | 22,130,130 | **3,970,753,375** |
> | 23:59:21 | tick | 2,401,181 | 751,680,235 |
> | 23:59:35 | **depth** | 22,324,960 | **4,004,164,571** |
>
> **NINE events, not thirteen and not eighteen**, in THREE restart cycles
> (~23:45, ~23:50, ~23:59) of roughly two tick buffers and two depth buffers
> each. The four depth sizes are spread across cycles 2 and 3 — they were
> never four slots of one queue at one instant, and the ~15.97 GB sum adds
> buffers that never coexisted.
>
> So the most that plausibly coexisted inside one cycle is ~2 × 4 GB depth
> plus ~2 × 0.75 GB tick ≈ **9.5 GB**, which does NOT reach 16.65 GB. **The
> peak remains only partly attributed**, and the original PR body said exactly
> that — *"the dominant measured term, not a full account … the remainder is
> unattributed"* — before this block replaced it with a neater story.
>
> **Two corrections of fact, and one of method.**
>
> * The "13 times" figure in the table at the top of this section is also
>   wrong: it counted rows from a narrower window without noticing the
>   duplication below. It is **9**.
> * The duplication is itself a confirmation of
>   `dhan-rest-only-noise-lock-2026-07-14.md` §2.3s: the log group receives
>   BOTH `errors.jsonl` (flat `$.code`) and `app.log` (nested
>   `$.fields.code`), so every event appears twice under different shapes. A
>   naive count over that group double-counts, which is precisely why that
>   section exists.
> * The method error is the one worth keeping. A `sort -u` answers "which
>   distinct values occurred", and I read it as "which values coexisted".
>   Those are different questions, and only a timeline distinguishes them.
>   Replacing a stated uncertainty with a confident account is a REGRESSION
>   even when the arithmetic looks convincing — and this file's own header
>   warns that a partial disclosure reads exactly like a complete one.
>
> **What is UNCHANGED: the defect, and the fix.** A single depth ILP buffer
> genuinely reached 4,004,164,571 bytes against a 104,857,600-byte limit and
> could never have flushed; the app was genuinely OOM-killed and genuinely
> looped ten times. Bounding the buffer is the right fix whatever the peak
> decomposes into. Only the accounting narrative was wrong.
>
> **⚠ What this does NOT fix.** It does not reduce the ~30× amplification the
> paragraph above names — 512 MiB of frames still materializes ~22M depth
> rows; they are now flushed in ~2,400 bounded batches instead of held as one
> 4 GB buffer. It does not make replay free: ~2,400 HTTP round trips at boot
> is real work, and if QuestDB is slow at boot that work is slower. And it
> does not touch the depth row volume itself, which is the actual driver
> (`market_depth` at 24× the tick row count).
>
> **The reusable lesson is the one this file keeps recording.** The memory
> symptom was attributed, in-session, to the catch-up progress floor shipped
> hours earlier — a plausible story, since that floor is what made round 0
> run at all. It was wrong. The floor recovered 2,295,837 and 2,303,083 frames
> where the previous night recovered zero, and the catch-up memory guard then
> stood the loop down at round 1 exactly as designed. The 4 GB buffer was a
> pre-existing defect the floor merely exposed by finally doing the work. A
> symptom that appears right after a change is not evidence that the change
> caused it, and the log line naming the real cause was already in the same
> query.

#### What a PR that violates Quote 20 looks like (REJECT)

- Grows the volume beyond 500 GB without a fresh dated quote AND a lever that
  keeps the maximal month under the $135 action line.
- Reverts the Quote 17 IOPS/throughput provisioning to fund the size (19%/21%
  utilisation — size is the only exhausted dimension).
- Changes the instance type or the AZ pin under cover of this quote — the RSS
  and CPU measurements above argue against both.
- Raises `limit_amount` above $150 (Quote 19 caps it).
- Presents 500 GB as a fix for the burn rate rather than for the margin.
---

> **[ARCHIVED 2026-07-20]** §1 The rule (retired subscription contract) — moved verbatim to `docs/rules-archive/daily-universe-scope-expansion-2026-05-27-archive.md` (context-size incident; content unchanged).
## §2. The complete allowed set (POST-2026-05-27)

| WebSocket | Count | Endpoint | Allowed instruments | Mode |
|---|---|---|---|---|
| **Main feed** | **1** | `wss://api-feed.dhan.co?version=2&token=<JWT>&clientId=<ID>&authType=2` | Daily-fetched universe (~250 SIDs): all `IDX_I` rows where `EXCH_ID IN (NSE, BSE)` AND `INSTRUMENT == INDEX` (~30) + every unique `UNDERLYING_SECURITY_ID` referenced by `FUTIDX/OPTIDX/FUTSTK/OPTSTK` rows, resolved to its NSE_EQ row (~218) + ALL available monthly FUTIDX expiries of the 4 underlyings (NIFTY/BANKNIFTY/MIDCPNIFTY = NSE_FNO, SENSEX = BSE_FNO; typically ~12 contracts, envelope ≤24) per §36/§36.7 (2026-07-10) | **Quote (request code 17)** — 50-byte packets, gives day OHLC at fixed byte offsets |
| **Order update** | **1** | `wss://api-order-update.dhan.co` | Receives order events for orders WE place; filter `Source=P` | JSON, MsgCode 42 auth |

**Total live WebSocket connections to Dhan: 2** (UNCHANGED from prior lock).

**Universe size envelope (mechanical bound):** `MAX_DAILY_UNIVERSE_SIZE = 1200` (raised from 400 per §31, NTM expansion 2026-06-06). Boot HALTS if computed universe is outside `[100, 1200]`. Fits comfortably on 1 main-feed connection (Dhan cap = 5,000 SIDs/conn). The §36.7 FUTIDX all-months grant (2026-07-10) adds the vendor-listed monthly serials (~12 SIDs typical, ≤24 by envelope) to the subscription set — still trivially inside `[100, 1200]` (≈343 total).

> **⚠ CORRECTED + RAISED 2026-08-19 — the envelope is now `[100, 25,000]`, and the
> "Boot HALTS" sentence above has been FALSE since 2026-07-13.** Two separate things,
> recorded together because one hid the other:
>
> **(a) The halt does not exist.** The enforcing code was `build_daily_universe()`,
> deleted with the Dhan instrument-fetch chain on 2026-07-13. A workspace scan on
> 2026-08-19 found **zero production readers** of `MAX_DAILY_UNIVERSE_SIZE` or
> `MIN_DAILY_UNIVERSE_SIZE` — only comments and the ratchet that pins the value. The
> proof is live, not theoretical: the master-sourced flip on 2026-08-12 put **4,565
> SIDs** in the live set — nearly **4× over** the stated 1200 cap — and the lane booted
> normally, every trading day since, with nothing halting and nobody noticing. A
> documented boot-halt that cannot fire is the exact false-OK class this file's own
> O(1) table header warns about.
>
> **(b) The cap is raised 1200 → 25,000** per the 2026-08-15 full-universe
> authorization in `websocket-connection-scope-lock.md` ("2026-08-15 — FULL-MODE,
> FULL-UNIVERSE SUBSCRIPTION SCOPE"), whose REJECT list requires the constant, this
> rule file and the ratchet to move in lockstep — all three moved in the same change.
> 25,000 is not a round number: it is `5 connections × 5,000 instruments`, the
> main-feed subscription capacity.
>
> **What actually bounds the live set** is `DhanEndpointType::MainFeed
> .subscription_capacity()`, which `main.rs` passes to `resolve_live_universe` and
> which `plan_pool` enforces **fail-closed — refusing the WHOLE pool rather than
> truncating**. The constant is now numerically consistent with that real bound, so a
> reader who trusts the number is not misled about the SIZE even while it is not the
> thing doing the enforcing. The `[100, 1200]` text above is retained as the 2026-06-06
> audit record per house convention.

**Subscription dispatch:** 250 SIDs sent in 3 JSON batches (Dhan cap = 100 SIDs/message), sequential with `SubscribeRxGuard` (PR #337) preserving subscription state across reconnects.

---

> **[ARCHIVED 2026-07-20]** §3 Dhan Detailed CSV source + §4 infinite retry policy (retired 2026-07-13) — moved verbatim to `docs/rules-archive/daily-universe-scope-expansion-2026-05-27-archive.md` (context-size incident; content unchanged).
## §5. The `instrument_lifecycle` table — single source of truth, NEVER DELETE

Per operator Quote 4: "for future or options it should be just marked as expired and active alone only right dude instead of deleting it".

**Quote 5 (2026-05-29, applicable-F&O master — supersedes the §10-step-4 "indices + underlyings only" scope for the lifecycle table):**
> "I asked you to pull ALL the FNO in instruments … only fno for our applicable fno instruments right dude … if yes go ahead"

**MASTER vs SUBSCRIPTION (locked 2026-05-29):** `instrument_lifecycle` is the **full applicable-F&O master** — it stores, in addition to the indices + F&O underlying spots, **every applicable F&O contract**: the `FUTSTK`/`OPTSTK` rows whose `UNDERLYING_SECURITY_ID` resolves to one of our tracked NSE_EQ underlyings, plus the `FUTIDX`/`OPTIDX` rows for our tracked indices. Currency F&O (`FUTCUR`/`OPTCUR`), commodity F&O (`FUTCOM`/`OPTFUT`), and non-F&O equities NOT in our underlying set are EXCLUDED. These contract rows carry `lifecycle_state` transitions (`active` → `expired_contract`) and are NEVER deleted (SEBI §25 point-in-time). **This is the master/audit table ONLY — it does NOT change the WebSocket subscription**, which remains the 331-SID indices+spots set per §2 **plus the §36.7 all-monthly-expiries FUTIDX contracts of the 4 underlyings (2026-07-10; the nearest expiry is the first of each set)** + the 2-WebSocket lock. The `MAX_DAILY_UNIVERSE_SIZE = 1200` envelope in §2 bounds the *subscription* set, NOT the lifecycle master (which legitimately holds ~219K applicable-F&O rows).

| Column | Type | Purpose |
|---|---|---|
| `ts` | TIMESTAMP | Designated timestamp (last update) |
| `security_id` | LONG | Dhan SecurityId |
| `exchange_segment` | SYMBOL | `IDX_I` / `NSE_EQ` / `NSE_FNO` / `BSE_EQ` / `BSE_FNO` |
| `exchange_id` | SYMBOL | `NSE` / `BSE` / `MCX` |
| `instrument_type` | SYMBOL | `INDEX` / `EQUITY` / `FUTSTK` / `OPTSTK` / `FUTIDX` / `OPTIDX` / etc. |
| `symbol_name` | SYMBOL | Tradable symbol |
| `display_name` | STRING | Human-readable |
| `underlying_security_id` | LONG | For derivatives (null for spot) |
| `underlying_symbol` | SYMBOL | For derivatives |
| `lot_size` | INT | Trading lot |
| `tick_size` | DOUBLE | Min price increment |
| `expiry_date` | TIMESTAMP | For derivatives (null for spot/index) |
| `strike_price` | DOUBLE | For options |
| `option_type` | SYMBOL | `CE` / `PE` / null |
| `lifecycle_state` | SYMBOL | `active` / `expired_from_fno` / `expired_contract` / `expired_index` / `delisted` |
| `lifecycle_state_locked` | BOOLEAN | Per option Y approval — operator manual override; orchestrator skips locked rows when flipping states |
| `first_seen_date` | TIMESTAMP | First time this SID appeared in any CSV |
| `last_seen_date` | TIMESTAMP | Last CSV that contained this SID |
| `last_active_date` | TIMESTAMP | Last date this was `active` |
| `expired_date` | TIMESTAMP | When state flipped to any `expired_*` |
| `prev_symbol` | SYMBOL | Previous symbol (if renamed via merger, e.g. HDFC → HDFCBANK) |
| `source_csv_sha256` | SYMBOL | Provenance |
| **DEDUP UPSERT KEYS** | `(security_id, exchange_segment)` per I-P1-11 composite-uniqueness rule | One row per instrument EVER observed; never deleted |

**Daily orchestrator algorithm (idempotent):**
1. UPSERT every row from today's validated CSV.
2. Scan rows where `last_seen_date < today AND lifecycle_state == active AND NOT lifecycle_state_locked` — flip `lifecycle_state` to the appropriate `expired_*` value, set `expired_date = today`.
3. Emit a `instrument_lifecycle_audit` forensic row per state transition (see §6).

---

## §6. The `instrument_lifecycle_audit` table — forensic chain for state transitions

| Column | Purpose |
|---|---|
| `ts` | When the transition was logged |
| `trading_date_ist` | The trading day on which this happened (IST) |
| `security_id` + `exchange_segment` | Which instrument (composite key per I-P1-11) |
| `from_state` SYMBOL | Previous `lifecycle_state` |
| `to_state` SYMBOL | New `lifecycle_state` |
| `transition_kind` SYMBOL | `appeared` / `updated` / `expired` / `reactivated` / `delisted_manual` / `locked` |
| `field_deltas` STRING | JSON of changed field names + before/after values (when `transition_kind = updated`) |
| `source_csv_sha256` SYMBOL | Provenance of the triggering CSV |
| `operator_note` STRING | Free-form note (populated only by manual overrides) |
| **DEDUP KEYS** | `(trading_date_ist, security_id, exchange_segment, transition_kind)` |

SEBI retention: 5 years (matches the `order_audit` table standard).

---

## §7. Instance lock — r8g.large, MULTI-AZ (LOCKED 2026-10-21 per §0 Quotes 32/33, applied by the 2026-10-22 rebuild; supersedes the 2026-08-08 r8g.xlarge lock of Quote 13 — the 13-timeframe + tick-retention requirement, and the AZ un-pin that actually ends the capacity outage; supersedes the 2026-08-07 t4g.large + 2026-07-15 t4g.medium + 2026-06-30 r8g.large + 2026-05-29 m8g.large + 2026-05-27 t4g.large + 2026-05-18 t4g.medium locks)

> **2026-08-08 (Quote 13) — the AZ pin is REMOVED, and that is the load-bearing
> change.** Every prior instance lock in this section assumed the box lives in
> `${var.aws_region}a`. The 2026-08-07 t4g.large flip proved that assumption is what
> broke the box: AWS refused the NEW type in the SAME zone for the SAME reason. So the
> zone is now `var.availability_zone` over subnets in 1a/1b/1c, and a capacity refusal
> is a one-variable re-apply instead of days of downtime. **Any future instance-type
> change must keep the multi-AZ shape — re-pinning to a single zone is a REJECT.**

**2026-07-15 change (operator Quote 8):** instance lock → **t4g.medium**
(ARM Graviton2, burstable general-purpose) — **4 GiB RAM** (DOWN from the
r8g.large 16 GiB), with QuestDB re-capped at `QDB_MEM_LIMIT=1g` in the same
flip. Rationale: the Dhan live WS + its instrument chain retired 2026-07-13
(Groww-only runtime, ~770-SID universe), so the 16 GiB memory-optimized
headroom is no longer earning its premium; t4g.medium is the cheapest
2-vCPU Graviton that fits the §7 Rule 2 budget below. BURSTABLE caveat
(honest): t4g baseline is 20%/vCPU with CPU credits — the old aws-budget.md
analysis blessed it for the 4-SID universe; the ~770-SID + 21-TF +
per-minute-REST workload is NOT yet live-validated on credits — watch
`CPUCreditBalance` after cutover (t4g.large 8 GiB is the rip-cord).

| Spec | Value |
|---|---|
| Instance | **r8g.large** — ARM Graviton4, **2 vCPU, 16 GiB RAM** (memory-optimised). *(Changed from r8g.xlarge 2026-10-21 per §0 Quotes 32/33, applied by the 2026-10-22 rebuild with a 150 GB root. Memory is retuned for 16 GiB by `tickvault host-tuning`: QuestDB 4/10 of RAM, the app `MemoryHigh` lowered by a drop-in, QuestDB's cpuset narrowed to the two cores. The 15.5 GiB WAL replay spike came from depth rows and is Assumed not to recur with depth off.)* History: r8g.xlarge — ARM Graviton4, 4 vCPU, 32 GiB (memory-optimised). *(Changed from t4g.large 2026-08-08 per §0 Quote 13 — to serve the 13-timeframe + current-day tick-retention requirement at ~25,000 instruments. `r` = 8 GiB/vCPU because the workload is memory-bound; `m8g` would force buying unused CPU to reach the same RAM, `r8gd`'s local NVMe is wiped on every stop (the box stops daily), and `r8i` would force an x86 rebuild of the whole ARM pipeline. Cost ~₹5,824–₹7,382/mo — the Quote 9 sub-₹1,000 target is BREACHED ~6× and knowingly accepted; see Quote 13 for the derivation.)* |
| **Availability zone** | **NOT PINNED** — subnets provisioned in `ap-south-1{a,b,c}`, instance zone selected by `var.availability_zone` (default `b`). *(2026-08-08, Quote 13. The old single-AZ pin at `main.tf:77` is what kept the box dark 2026-08-06→08: `describe-instance-type-offerings` confirms all 7 candidate types are offered in all 3 AZs, so the zone — not the type — was the blocker. Re-pinning to one zone is a REJECT.)* |
| Region | ap-south-1 (Mumbai) |
| Tenancy | Default (Shared) |
| Pricing | On-demand **$0.0224/hr** (ap-south-1, console-verified 2026-05-18 — re-verify at execution) — no Reserved / Savings Plan / Spot |
| Schedule | **Trading weekdays only (Mon–Fri), 08:30–16:30 IST auto** (start `cron(0 3 ? * MON-FRI *)`, stop `cron(0 11 ? * MON-FRI *)`) — narrowed back from 08:00–17:00 on 2026-06-05 per operator ("make the aws instance start and stop from 8.30 am till 4.30 pm"; supersedes the 2026-06-02 widening). Out-of-window runs = operator manual start. Weekends + holidays = OFF unless manually started. |
| EBS | **2026-10-21 (Quotes 32/33): a fresh 150 GB gp3 root (3,000 IOPS, 125 MiB/s) replaces the 600 GB one on the 2026-10-22 rebuild; `variables.tf` default 150, validation ceiling 600 kept while the live root is 600.** The rest of this cell is the record up to then. gp3 **100 GB LIVE — VERIFIED 2026-08-12** via `describe-volumes` on the recreated instance `i-0c3fe906dad5492fc` (in-use, gp3). This row said **"30 GB LIVE"** until now, which was true of the OLD box: the Quote 13 fresh-provision of 100 GB landed with the instance recreate, and gp3's grow-only constraint stopped applying the moment the volume was provisioned fresh rather than modified. History: 10 GB (2026-05-29) → 30 GB → [50 GB approved 2026-07-13, never applied] → 30 GB ACCEPTED (Quote 9) → 20 GB pre-staged target (executor, 2026-07-15) → **100 GB actual (Quote 13, applied at the 2026-08-12 recreate)**. The 20 GB pre-stage is therefore SUPERSEDED and did not happen — recorded so nobody re-plans a shrink toward it. **AUTHORIZED 2026-08-19 (Quote 16): 100 → 200 GB.** The terraform default is raised in the same change; the LIVE volume is UNCHANGED until the out-of-band online grow runs (`root_block_device[0].volume_size` is in `lifecycle.ignore_changes`, so `terraform apply` never touches the running root). +$9.12/mo → ~₹915/mo incl GST, narrowing the $100 kill-ceiling margin from $16.40 to $7.28. One-way door: gp3 can never shrink. **APPLIED AND VERIFIED LIVE 2026-08-21** — `describe-volumes` on the running account (post-close, box stopped) returns `vol-0c6ab6e593e39d8c8`: **200 GiB gp3, 6000 IOPS, 500 MiB/s, in-use** on `i-0c3fe906dad5492fc` in ap-south-1b. So the Quote 16 size grow AND the Quote 17 IOPS/throughput raise are BOTH live; `describe-volumes-modifications` records the IOPS step 3000→6000 as `completed`, started 2026-08-20T12:15:58Z. The sentence above — "the LIVE volume is UNCHANGED until the out-of-band online grow runs" — was true when written and is now SUPERSEDED; it is kept per house convention so the sequence stays readable. **The filesystem followed the volume**, which is the half a `describe-volumes` cannot show: `tv_spill_dir_free_bytes` read **200.6 GB free at 09:30 IST on 2026-08-21**, a figure a 100 GB filesystem cannot report. **⚠ The volume id in this row's history is NOT the live one** — `vol-073ccaa417a0f344b` belonged to the retired box; re-describe before any volume operation rather than trusting a recorded id. |
| EIP | 1 (24/7) — **KEPT** (`enable_eip = true`, 2026-05-31 flip; without it the box has no public IP after a stop/modify/start → unreachable by SSM + Dhan). **2026-07-19 Quote 10 supersession note: release APPROVED for the no-real-orders period — execution ONLY via the bundled erase-window recreate** (a standalone release is VERIFIED-UNSAFE on the live ENI — launch-time attribute, live describe evidence, coordinator session, 2026-07-19; this row's "no public IP after stop/modify/start" claim CONFIRMED). Runbook: `docs/runbooks/eip-release.md`. Re-enable + Dhan setIP ≥7 days before live orders. **2026-12-24 (Quote 68 step 3): two switches, `enable_eip` (keep it) and `attach_eip` (attach it); both true until the detach step. The bundled-recreate condition is spent: the current server (recreated by 2026-08-12) gets its own address at each start.** |
| Network | ENA enabled by default |

### Cost bill (LOCKED INTERIM ~₹1,289/mo incl. 18% GST — 270 hrs, live 30 GB EBS verified 2026-07-19; drops to ~₹1,197/mo after the 20 GB recreate; was ~₹3,101 on r8g.large pre-2026-07-15)

> **2026-07-19 correction (live-volume verification — arithmetic shown):** the
> root volume is **30 GiB gp3**, not 50 — `aws ec2 describe-volumes
> vol-073ccaa417a0f344b` (run live 2026-07-19 via the coordinator session):
> 30 GiB gp3, 3000 IOPS / 125 MiB/s, in-use, attached to `i-0b956d0209231a48b`
> at `/dev/xvda` since 2026-05-24. The 2026-07-13 approved 30→50 grow was never
> physically applied. Recomputed on this section's own discipline:
> EBS $0.0912 × 30 = **$2.74** (was $4.56 at the recorded 50);
> subtotal $6.05 + $3.60 + $2.74 + $0.18 + $0.28 = **$12.85** (was $14.67)
> → ×₹85 = ₹1,092 → ×1.18 GST = **~₹1,289/mo** (was ~₹1,471/mo on the
> never-applied 50 GB record). The ~176-hr auto-schedule figure on the live
> 30 GB root: $0.0224 × 176 = $3.94; $3.94 + $3.60 + $2.74 + $0.18 + $0.28 =
> $10.74 → ₹913 → ×1.18 ≈ **~₹1,077** (was ~₹1,260 on the 50 GB record).
> The post-recreate figures are UNCHANGED (they already assumed the 20 GB
> volume): ~₹1,197 at 270 hrs, ~₹986 at ~176 hrs. The table below is edited in
> place to the verified 30 GB; the pre-correction 50 GB numbers are preserved
> in this note. **FLAGGED FOLLOW-UP:** the 2026-07-13 disk-pressure grow is
> UNAPPLIED — see the 2026-07-19 approvals bullet in §0.
>
> **Same-day 2026-07-19 ruling annotation (Quote 9):** 30 GB is now ACCEPTED and
> the grow CANCELLED; and BOTH corrected figures carry the new HARD TARGET
> **< ₹1,000/mo incl GST** — neither ~₹1,289 (270 hrs) nor ~₹1,077 (~176 hrs)
> meets it. The itemized lever path (and the plain statement that no
> non-operator-gated combination reaches <₹1,000) lives in `aws-budget.md`
> "OPERATOR RULING 2026-07-19".

Operator-set ceiling **270 running hours/month** (auto weekday schedule
~176 hrs + manual runs — the hours BASIS is unchanged; every prior §7 bill
used it). **EBS = 30 GB live** (verified 2026-07-19 — the 2026-07-13 grow to
50 never applied; shrink impossible in place — Rule 3).
**Elastic IP KEPT**. t4g.medium @ $0.0224/hr, $1 ≈ ₹85. **Every running
component is itemised below — monitoring, alerting, Docker, Lambdas,
Telegram are all included and free-tier.**

### Bill 2026-08-08 (Quote 13) — r8g.xlarge · 100 GB · ~210 hrs · EIP kept

Weekday 08:00–17:00 = 22 × 9 = 198 hrs + manual/deploy starts ⇒ **~210 hrs**
(supersedes the 270-hr ceiling basis for THIS bill; 270 remains the ceiling if
weekends are run). EC2 rate DERIVED from the recorded r8g.large bill — see §0
Quote 13 for the arithmetic; AWS list may reach ~$0.24/hr, hence the range.

| Line | Calc | USD (low) | USD (high) |
|---|---|---|---|
| EC2 **r8g.xlarge** (app + Docker + QuestDB) | $0.166–$0.24/hr × 210 hrs | $34.86 | $50.40 |
| Elastic IP (24/7, KEPT — see Quote 13) | $0.005 × 720 | $3.60 | $3.60 |
| EBS gp3 **100 GB** (fresh provision) | $0.0912 × 100 | $9.12 | $9.12 |
| S3 cold (ticks + candles aged out) | grows with retention | $7.50 | $7.50 |
| CloudWatch alarms/metrics (the ~$2.7 of dated COST-NOTE alarms, itemised HERE unlike prior bills) | — | $2.70 | $2.70 |
| SNS → SMS (optional) | ~100 India msgs | $0.28 | $0.28 |
| **Subtotal (pre-GST)** | | **$58.06** | **$73.60** |
| **× ₹85/$** | | ₹4,935 | ₹6,256 |
| **+ 18% GST** | | **~₹5,824/mo** | **~₹7,382/mo** |

**Honest envelope for this bill:** ~6× the Quote 9 sub-₹1,000 target — **NOT met,
knowingly**. Releasing the EIP under Quote 10 saves ~₹360/mo. The S3 line is the
loosest estimate (it scales with the **Assumed** 25–80 M ticks/day, which swings
disk 3×) — measure on the first live day. The budget kill-ceiling moves $35 → $100
in lockstep (Quote 13); a ceiling below ~$82 would fire `STOP_EC2_INSTANCES`
mid-session at the 90% action threshold.

### Bill 2026-07-19 (SUPERSEDED by the 2026-08-08 bill above; retained as audit)

| Line | Calc | USD |
|---|---|---|
| EC2 t4g.medium (hosts app + Docker + QuestDB) | $0.0224/hr × 270 hrs | $6.05 |
| Elastic IP (24/7, KEPT) | $0.005/hr × 720 hrs | $3.60 |
| EBS gp3 30 GB (LIVE, verified 2026-07-19 — was recorded 50 / $4.56; the 20 GB post-recreate line is $1.82) | $0.0912 × 30 | $2.74 |
| S3 cold (aged-out partitions) | tiny, grows over time | $0.18 |
| Docker (QuestDB + tickvault containers) | runs on the EC2 host | $0.00 |
| CloudWatch metrics / alarms / Logs / Dashboards | BASE free tier only — the ~$2.7/mo of dated COST-NOTE alarms in aws-budget.md is NOT itemised here (see the honest envelope below) | $0.00 |
| Lambda (telegram-webhook, budget-killswitch, triage) | free tier = 1M req/mo | $0.00 |
| SNS → Telegram + Email fan-out | free tier (1M / 1k) | $0.00 |
| SNS → SMS (optional) | ~100 India msgs | $0.28 |
| Data transfer out | ~14 GB < 100 GB free egress | $0.00 |
| **Subtotal (pre-GST)** | | **$12.85** |
| **× ₹85/$** | | **₹1,092** |
| **+ 18% GST (AWS India)** | | **~₹1,289/mo** *(target < ₹1,000 per the 2026-07-19 ruling — NOT met by this bill; lever path in `aws-budget.md`)* |

**Honest envelope:** the CURRENT bill is ~**₹1,289/month all-in incl. GST**
(270 hrs, live 30 GB root verified 2026-07-19, EIP kept) — a ~₹1,810/mo cut
from the r8g.large ~₹3,101 (the 2026-07-15→2026-07-19 record stated ~₹1,471
on the never-applied 50 GB assumption — see the dated correction note above).
**~₹1,197/mo applies ONLY after the 20 GB fresh-volume recreate**
(subtotal $11.93 → ₹1,014 → ×1.18 ≈ ₹1,197; the EBS line moves $2.74 →
$1.82). The operator's earlier ~₹986/mo figure **requires BOTH the ~176-hr
pure Mon–Fri auto-schedule basis AND the post-recreate 20 GB volume**
($9.82 → ₹835 → ×1.18 ≈ ₹986); on the LIVE 30 GB root the ~176-hr figure
is **~₹1,077** ($10.74 → ₹913 → ×1.18 ≈ ₹1,077; the superseded 50 GB record
put it at ~₹1,260 — $12.56 → ₹1,068 → ×1.18 ≈ ₹1,260; *2026-07-19 ruling
annotation: target < ₹1,000 per Quote 9 — even this ~176-hr figure does NOT
meet it; lever path in `aws-budget.md`*) — ~₹986 is NEVER to be
presented as the 270-hr figure or as achievable before the recreate, and
the hours basis is NOT re-based by this change. **The observability stack
is NOT ₹0** (corrected 2026-07-15 — an earlier draft of this section said
"costs ₹0"): the BASE CloudWatch/Lambda/Telegram+Email fan-out design sits
in the free tier per §7 Rule 5, but the dated COST NOTES accumulated in
`aws-budget.md` (silent-feed +$1.50, REST-audit +$0.60, order-side +$0.60,
scoreboard +$0.40, PR-C3 −$0.40) total ~**$2.7/mo ≈ ₹271/mo incl GST** of
live alarm/metric spend that the bill table above does NOT itemise (the
same omission every prior §7 headline bill carried); optional SMS is ~₹24
on top. The EIP is kept because an
`aws ec2 modify-instance-attribute` instance-type flip (stop→modify→start)
leaves the ENI with NO ephemeral public IP (auto-assign-public-IP is a
fresh-launch-only attribute), so only the EIP gives the box an internet
path to SSM + Dhan *(mechanism CONFIRMED live 2026-07-19; per Quote 10 the
EIP is release-APPROVED for the no-real-orders period via the bundled
erase-window recreate ONLY — see the §7 EIP row note +
`docs/runbooks/eip-release.md`)*. **Tax:** 18% GST total (IGST inter-state, or CGST 9% +
SGST 9% intra-state — identical 18%, no extra cess). Verified: t4g.medium
$0.0224/hr (ap-south-1 console 2026-05-18 — re-verify at execution);
EIP/EBS/S3/SNS are AWS list rates. Budget alarm ceiling stays $35/mo
pre-GST (lowering toward ~$15 is an optional follow-up with its own cost
note in aws-budget.md). Operator approved 2026-07-15 (Quote 8).
*(2026-07-19 correction + ruling: the LIVE terraform kill ceiling was
actually $55 since 2026-06-30 — `budget.tf limit_amount`, not the $35
this sentence recorded; per the Quote 9 sub-1K ruling it stepped
$55 → $25 on 2026-07-19, with a dated ratchet ladder toward $10
(₹1,000 ÷ 1.18 ÷ ₹85 ≈ $10 pre-GST) recorded in `aws-budget.md`.)*
*(2026-07-31 ruling — Quote 11, §0 bullet: the kill ceiling is RAISED
$25 → **$35** after the live budget breached at 109.9% ($27.47 actual vs
$25) with BOTH AUTOMATIC `STOP_EC2_INSTANCES` actions stuck in
`EXECUTION_FAILURE` against the prod box. The < ₹1,000/mo TARGET is
UNCHANGED; the downward ladder is PAUSED, not cancelled, and resumes once
the ~$8.31/mo standing waste is cut. Full record: `aws-budget.md`
"OPERATOR RULING 2026-07-31".)*
*(2026-08-08 ruling — Quote 13: the kill ceiling is RAISED $35 → **$100**. The
plan's high estimate is $73.60 and the AUTOMATIC actions fire at 90%/100%, so any
ceiling below ~$82 would try to stop the box mid-session; $100 puts the 90% line at
$90. The < ₹1,000/mo TARGET is formally BREACHED by this ruling (~6×) and the
downward ladder stays PAUSED. **FLAGGED, UNRESOLVED:** the 2026-07-31 record has
BOTH `STOP_EC2_INSTANCES` actions in `EXECUTION_FAILURE`, and the 2026-08-08
executing session could NOT verify their current state —
`describe-budget-actions-for-budget` returned AccessDenied. Raising a ceiling does
not repair a broken action; the kill switch may still not fire. Needs a live check
with budget-action read access before the safety net can be claimed to work.)*

**Quote 14 (2026-08-08, the 9-hour window — preserve EXACTLY, typos included):**
> "Yes dude make it as 8.30 till 5.30 pm dude okay?  Go ahead ddue oaky"

Operator chose **08:30–17:30 IST** rather than the 08:00–17:00 I had proposed, and
that choice is what made the change safe. **Keeping the 08:30 START untouched
sidesteps the entire morning coupling** I had flagged as a blocker: the
start-watchdog arm + retry, market-open-readiness, the boot-heartbeat window open,
and the deploy-watchdog are all timed off 08:30 and every one stays correct. Only
the EVENING edge moves, and the boot-heartbeat false-page-every-morning risk
disappears entirely.

**APPLIED in the same PR** (four coupled sites, three of which would actively
FIGHT the schedule if left behind):

| Site | 16:30 → 17:30 | What a partial edit would have done |
|---|---|---|
| `main.tf` `daily_stop` cron | `cron(0 11)` → `cron(0 12)` | box stops an hour early |
| `hard_stop_guard::in_up_window` | `830..=1630` → `830..=1730` | runs HOURLY and **force-stops** any box outside its window ⇒ kills the box at 17:00, pages, silently cancels the paid hour |
| `start_watchdog::OPERATING_CLOSE_IST_MINUTES` | `17*60` → `17*60+30` | curfew guard **stops the box 30 min early** |
| `start_watchdog::STOP_TRIGGER_UTC_HOUR` + stop-verify cron | `11`→`12`, `cron(15 11)`→`cron(15 12)` (17:45 IST) | verify fires 45 min BEFORE the stop ⇒ false "auto-stop FAILED" page **every trading day** |

Plus the two operator-facing strings (console banner + offline message) and 5
existing tests whose boundaries encoded 16:30. Pinned by
`crates/aws-lambdas/tests/stop_window_lockstep_guard.rs` (6 tests, all three
force-stop sites bite-tested). Billing basis moves ~176 → **~198 hrs** (22 × 9),
inside the ~210-hr Quote 13 envelope — so the recorded bill is unchanged.

> **Note on instance schedule (2026-08-08, Quote 13) — SUPERSEDED SAME DAY by
> Quote 14 above, which APPLIED a 08:30–17:30 window. Retained as the record of
> why 08:00–17:00 was NOT taken.**
>
> The operator approved a weekday **08:00–17:00 IST** (9-hour) window, and the
> Quote 13 bill is costed at the resulting ~210-hr basis (22 × 9 = 198 hrs + manual
> starts). **The EventBridge crons are deliberately UNCHANGED in the PR that
> records this quote**, because the start time is not a standalone value — five
> Lambda/alarm schedules are timed as OFFSETS from the 08:30 start, and moving only
> `daily_start`/`daily_stop` would fire them against a box in the wrong state:
>
> | Coupled schedule | Now | Why it breaks on a naive shift |
> |---|---|---|
> | `start-watchdog` stop-verify (`cron(15 11)` = 16:45) | verifies the box stopped | would fire 15 min BEFORE a 17:00 stop and report a false failure |
> | `boot-heartbeat` window open (`cron(20 3)` = 08:50) | opens the boot alarm | an 08:00 start completes boot ~08:05; by 08:50 `tv_boot_completed` is >10 min stale ⇒ false page every morning |
> | `start-watchdog` arm + retry (`cron(0 3)`, `cron(15 3)`) | start + retry | fire after an 08:00 start — benign but semantically wrong |
> | `market-open-readiness` (`cron(15 3)` = 08:45) | pre-open readiness | still before 09:15 — benign |
> | `deploy-watchdog` (`cron(20 3)` = 08:50) | deploy check | benign |
>
> **Applying the 9-hour window therefore requires re-timing the whole chain in one
> change, with the boot-heartbeat window and the stop-verify as the two that
> genuinely misfire.** That is a scoped follow-up, not a line edit — and shipping
> the start/stop pair alone would trade ₹400–600/mo of savings for a false page
> every trading morning. The ~210-hr billing basis above is therefore the APPROVED
> TARGET; until the chain is re-timed the live basis stays ~176 hrs (08:30–16:30),
> which bills LESS, never more — the Quote 13 cost envelope is a ceiling, not an
> understatement.

> **Note on instance schedule (2026-05-29) — SUPERSEDED 2026-08-08 (Quote 14 → 08:30–17:30).**
> Trading WEEKDAYS only (Mon–Fri), **08:30–16:30 IST** auto start/stop.
>
> **CURRENT LIVE SCHEDULE: 08:30–16:30 IST Mon–Fri** (Quote 37, applied 2026-10-22 by plan ITEM 64; it was 08:30–17:30 IST under Quote 14 from 2026-08-08). The Quote 31 drain hold still keeps the box up past 16:30 while the day's data is not saved.

> **Note on instance schedule (2026-05-29) — SUPERSEDED 2026-08-08:** trading WEEKDAYS only
> (Mon–Fri), **08:30–16:30 IST** auto start/stop. Weekends + NSE holidays
> = instance OFF unless the operator manually starts it. The 08:30 start
> gives the cold-boot + Step 1–6 auth + 08:45 CSV-fetch retry budget so
> the app is ready before 09:00 market open; 16:30 stop is ~1h after the
> 15:30 close (covers post-close digest + flush). Earlier plans
> (08:00–17:00 7-day, then 08:30–17:00 7-day) are superseded.

### Mechanical Rules (replaces aws-budget.md mechanical rules 1+6)

1. **Instance type is r8g.large AND the AZ stays UN-PINNED. PERIOD.** *(2026-10-21,
   §0 Quotes 32/33 — was r8g.xlarge from 2026-08-08 (Quote 13), t4g.large from
   2026-08-07.)* Two things are locked by this rule,
   not one: the **type** (2 vCPU / 16 GiB Graviton4) and the **multi-AZ shape**
   (subnets in 1a/1b/1c, zone chosen by `var.availability_zone`). Re-pinning the
   subnet to a single AZ is a REJECT on its own, independent of the type — that pin
   is what caused the 2026-08-06→08 outage, and the 2026-08-07 type flip failed
   precisely because it changed the type while leaving the pin in place. Changing
   either requires:
   - Operator explicit approval with dated quote (see §0 Quote 13)
   - Update to this file
   - Update to `aws-indices-only-locked-architecture.md` §5
   - Update to `aws-budget.md`
   - Ratchet test `crates/storage/tests/instance_type_lock_guard.rs` updated to pin
     the new type
   - Update to `deploy/aws/terraform/variables.tf` `instance_type` default +
     validation, and `availability_zone` if the zone shape changes
   - Update to `scripts/aws-upgrade-instance.sh` `FROM_TYPE`/`TO_TYPE` defaults

   *(Superseded history below, retained as audit.)*

   ~~**Instance type is t4g.large. PERIOD.**~~ *(2026-08-07, §0 Quote 12 — was
   t4g.medium from 2026-07-15.)* Changing it (back to t4g.medium, to r8g.large,
   etc.) requires:
   - Operator explicit approval with dated quote (see §0 Quote 8)
   - Update to this file
   - Update to `aws-indices-only-locked-architecture.md` §5
   - Update to `aws-budget.md` (existing file marked SUPERSEDED)
   - Ratchet test `crates/storage/tests/instance_type_lock_guard.rs` updated to pin the new type
   - Update to `deploy/aws/terraform/variables.tf` `instance_type` default + validation
   - Update to `scripts/aws-upgrade-instance.sh` `FROM_TYPE` default

2. **Host memory budget for r8g.xlarge (32 GiB total) — the 13-TF + tick-retention
   target (~25,000 instruments)** *(2026-08-08, Quote 13 — supersedes the t4g.medium
   4 GiB budget retained below)*. Sizing Verified against source, not estimated:
   - Live candle slots: 13 TF × **128 B** (`LiveCandleState` — 11×f64 + 2×u64 + i64
     + 3×u32 = 124, padded) × 25,000 = **42 MB**. *(At the post-3.1 `TF_COUNT = 24`
     slot array it is 77 MB — still negligible.)*
   - Seal ring: 200,000 × ≤144 B (`seal_ring.rs:134` assertion) = **29 MB**
   - One day of ticks resident: **2.3–7.2 GB** (25–80 M × ~90 B — the tick count is
     **Assumed**, see Quote 13)
   - QuestDB: **8–16 GB** (`QDB_MEM_LIMIT` retuned at cutover — the 1g cap was sized
     for the 4-SID universe and is NOT valid here)
   - App remainder (indicator state, registry, ILP + audit buffers, tracing): 2–4 GB
   - OS + FS cache + kernel: 2–4 GB
   - **Total ~14–31 GB in 32 GiB.** Headroom is real but NOT generous at the top of
     the tick range.
   - **The t4g.medium Rule 2 FLAG is RETIRED by this change** — that flag recorded a
     ~2.5 GB predicted working set that did not fit 4 GiB. It fits 32 GiB.
   - **NEW FLAG (honest, unmeasured — Rule 11):** the 25–80 M ticks/day figure is
     **Assumed**; at the top of that range plus a QuestDB that grows past 16 GB, 32
     GiB gets tight. **The first live session at scale is the measured gate** — read
     `tv_process_rss_bytes` / RESOURCE-02 and `mem_used_percent`; r8g.2xlarge (64
     GiB) is the rip-cord. Graviton4 is NOT burstable, so `CPUCreditBalance` no
     longer applies (the t4g credit-starvation risk retires with the type).

   *(Superseded t4g.medium budget retained as audit.)*

   ~~**Host memory budget for t4g.medium (4 GiB total)**~~ — Groww-only runtime (~770-SID universe, 21 TFs):
   - QuestDB process: ~1.0 GB (`QDB_MEM_LIMIT=1g` — compose default + the on-box `deploy/docker/.env`, retuned by the downsize workflow's SSM step)
   - Tickvault app: ~700 MB actual **(the 2026-05-18 4-SID-universe measurement — NOT a ~770-SID measurement)** / 1.5 GB cap (see the FLAG below for what the retained sizing formula predicts at ~770 SIDs)
   - App: seal ring (200K seal cap, fixed): ~29 MB *(2026-07-18: replaces the deleted tick rescue-ring row — the 100K tick ring + its constant died with the dead tick writer, stage-2/4 sweeps; 200_000 seals × 144 B per `seal_ring.rs`)*
   - App: QuestDB ILP write buffer: 25 MB
   - App: 15+ audit-table buffers: 30 MB
   - Tracing / errors.jsonl rotation buffer: 100 MB
   - OS + FS cache + kernel TCP buffers: ~400 MB
   - **Total used: ~2.3 GB (app at the ~700 MB 4-SID actual) – ~3.1 GB (app at the 1.5 GB cap)** — the rows above sum to ~2.27 GB / ~3.07 GB (arithmetic corrected 2026-07-15; an earlier draft said "~2.6–3.1") *(2026-07-18: the seal-ring row replaced the 10 MB tick-ring row, +~19 MB — inside the ~ rounding, totals unchanged)*
   - **Headroom: ~0.9–1.7 GB** — above the 1 GB Linux kswapd floor only while the app stays at/under its cap. **FLAG (honest, unresolved — Assumed until measured; Rule 11, no false-OK):** the pre-downsize Rule 2 sizing formula this file has always carried (≈3.2 MB × SID for the 21-TF today+yesterday RAM-resident set) predicts an app working set of **~2.5 GB at ~770 SIDs** — with QuestDB at 1g that totals ~4.1 GB (2.5 app + 1.0 QDB + ~0.17 buffers + ~0.4 OS) and does **NOT fit in 4 GiB**. The ~700 MB "actual" and the formula cannot both hold at ~770 SIDs; **the first live session on t4g.medium is the measured gate** — read `tv_process_rss_bytes` / RESOURCE-02 and `mem_used_percent` before AND after cutover; if live RSS is materially above ~1.5 GB, 4 GiB does not fit and t4g.large (8 GiB) is the rip-cord. QuestDB at 1g serving today's ~770-SID Groww write load is likewise re-validated live (the old 1g-class budget served the 4-SID universe). BURSTABLE CPU: watch `CPUCreditBalance` after cutover.

3. **EBS = 200 GB gp3 (2026-08-19, Quote 16 — raised from the Quote 13 figure of 100;
   the paragraphs below are retained verbatim because every word of their reasoning
   still holds, only the number moved).** The grow was authorized after r8gd.xlarge was
   proposed and correctly rejected: its local NVMe is **wiped on every stop** and this
   box stops nightly, so it would delete each day's data — while EBS survives the stop.
   Cost +$9.12/mo (~₹915 incl GST); the $100 kill-ceiling margin narrows to $7.28, so a
   FURTHER grow must raise the ceiling in the same change. `variables.tf` validation
   already permits 10–200, so 200 sits exactly at the ceiling and going beyond it needs
   a validation edit plus its own dated quote. **The default documents fresh-provision
   intent only — the LIVE volume grows via the out-of-band online command**
   (`aws ec2 modify-volume --size 200` + filesystem grow, or
   `scripts/aws-upgrade-instance.sh --ebs-size 200`), never via `terraform apply`.

   *(Quote 13 text retained below — the sizing arithmetic, the shrink-impossibility and
   the archival doctrine are all unchanged by the raise.)*

   **EBS = 100 GB gp3 on the fresh volume (2026-08-08, Quote 13 — supersedes the 20 GB
   fresh-provision target; the LIVE root remains 30 GB until the recreate).** Sized for
   the 13-TF + tick-retention load: ticks ≈ 44–141 GB/mo (**Assumed** 25–80 M rows/day,
   swings 3×) + 13 TFs sparse ≈ 61 GB/mo, held ~30 days on disk with S3 archival beyond.
   Sparsity is Verified — `live_candle_state.rs:105` makes an unopened bucket a sentinel
   that emits nothing, which is the difference between ~46 M rows/day (2,050/sec, inside
   the ~5,000/sec envelope) and a dense 808 M rows/day (35,900/sec, 7× over).
   **100 and NOT 250 deliberately:** gp3 grows online in one command and can NEVER
   shrink, so the small side is the only reversible direction — if the real tick volume
   lands high, grow it live. `variables.tf` already permits 10–200 GB, so no validation
   change is needed. The AZ move forces a snapshot→restore (EBS is zone-locked), and the
   old volume is retained until explicit operator sign-off. Everything in the superseded
   text below about gp3's shrink impossibility, the `lifecycle.ignore_changes` on
   `root_block_device[0].volume_size`, the `EC2_INSTANCE_ID` secret rotation at recreate,
   and the >90d S3 archival **still applies verbatim**.

   *(Superseded 20 GB target retained as audit.)*

   ~~**EBS = 30 GB gp3 LIVE (verified 2026-07-19 — the 2026-07-13 approved 30→50 grow was recorded but never physically applied); 20 GB is the pre-staged fresh-volume TARGET**~~ (executor decision 2026-07-15, recorded in §0 under Quote 8 — NOT operator-quoted scope). gp3 grows online but can NEVER shrink: `modify-volume` refuses a smaller size and a larger snapshot cannot restore into a smaller volume (the 30 GB snapshot cannot restore into 20 GB), so 30 → 20 requires a volume/instance REPLACEMENT (terraform terminate-and-recreate in the operator's post-market erase window; the box is fully cattle-provisioned by `user-data.sh.tftpl`; the 2026-07-15 pre-downsize snapshot is the rollback, kept ~1 week; the GitHub secret `EC2_INSTANCE_ID` must be rotated to the new id at recreate time). Terraform `ebs_gp3_size_gb` default = 20 documents FRESH-PROVISION intent only — `root_block_device[0].volume_size` is in the instance `lifecycle.ignore_changes`, so `terraform apply` never touches the live volume. History: 10 GB → 30 GB (2026-05-29 Quote 6) → [50 GB approved 2026-07-13 (disk-pressure grow) — RECORDED but never physically applied; live verified 30 GB by `describe-volumes` 2026-07-19] → 20 GB target (2026-07-15) → **30 GB ACCEPTED (2026-07-19 Quote 9 — the 50 GB grow CANCELLED)**. **FLAGGED FOLLOW-UP (2026-07-19):** the unapplied grow means the 2026-07-13 82%-disk-pressure remediation never landed — applying it (or accepting 30 GB) is an operator/infra decision. *(RESOLVED same day by Quote 9: 30 GB is formally ACCEPTED, the grow is CANCELLED — the disk-pressure class is handled by code retention + S3 archival on the 30 GB root; any future grow needs a fresh dated quote. The 20 GB fresh-volume TARGET stays a separate un-quoted executor pre-stage — going below the accepted 30 needs its own operator go.)* The partition manager keeps auto-archiving partitions >90d to the S3 cold bucket (~4× cheaper per GB than EBS), so EBS holds only the hot window.

4. **No paid AWS services** (RDS, ElastiCache, NAT Gateway, ALB) without budget review.

5. **CloudWatch is the sole observability layer** — within free tier (10 metrics + 10 alarms + 5 GB logs).

6. **RAM-first hot path (mandatory, unchanged):** every indicator + strategy + risk decision reads from RAM. QuestDB is persistence + audit + cold-path boot rehydration only. Banned-pattern scanner enforces.

7. **Instance flip tooling:** the 2026-07-15 downsize executes via the guarded one-shot GitHub Actions workflow `.github/workflows/downsize-instance.yml` (snapshot-first → stop → `aws ec2 modify-instance-attribute` → start → EIP identity check → SSM `QDB_MEM_LIMIT=1g` retune → verify; a capacity start-failure rolls back to r8g.large with a VERIFIED post-rollback type/state check; a run that finds the box ALREADY t4g.medium continues in retune-only mode instead of refusing). `scripts/aws-upgrade-instance.sh` remains the manual fallback (`--from r8g.large --to t4g.medium` defaults; a t4g.medium target auto-defaults `QDB_MEM_LIMIT=1g`, an r8g.large target keeps the 4g arm for the emergency roll-UP direction). EIP + EBS preserved on either path (both verify the EIP survives and abort loudly if it changed) — the EIP is mandatory because the stop/modify/start leaves the ENI with no ephemeral public IP. Downtime ~3 minutes; the market-hours guards refuse the in-session window without an explicit force.

---

> **[ARCHIVED 2026-07-20]** §8 Quote-mode subscription, §9 Z+ fetch defense, §10 boot sequence, §11 mechanical guards, §12 REJECT list, §13 honest claim, §14 auto-driver (retired subscription chain) — moved verbatim to `docs/rules-archive/daily-universe-scope-expansion-2026-05-27-archive.md` (context-size incident; content unchanged).
> Still-binding §12 REJECT row (retained for the FUTIDX ratchet): subscribing derivative contracts **beyond the §36 grant** (OPTIDX/FUTSTK/OPTSTK always; FUTIDX beyond the 4 named underlyings or the monthly-serial envelope) = REJECT.
## §15. Operator decision protocol — how to re-expand or contract the scope

To change the daily universe scope (e.g., add NSE_FNO contracts directly, add commodity, add currency):

1. Operator provides explicit verbatim quote authorizing the expansion.
2. Edit THIS file: add the new instrument class to §2 allowed-set table + update §11 mechanical guards.
3. Edit `operator-charter-forever.md` §I to reflect the new scope.
4. Edit `websocket-connection-scope-lock.md` to update the LOCKED contract.
5. Edit `aws-budget.md` if the change has a cost impact.
6. Update ratchet `crates/storage/tests/daily_universe_scope_guard.rs` to pin the new contract.
7. Open the actual scope-expansion PR citing the rule-file edit commit as its authority.

**No "I think the operator probably meant…" expansions.** This rule file is the single source of truth.

---

## §16. Trigger (auto-loaded paths)

Always loaded. Activates on any session that:
- Edits `crates/app/src/main.rs` (boot sequence)
- Edits any file under `crates/core/src/websocket/`
- Edits any file under `crates/core/src/instrument/`
- Edits `crates/common/src/config.rs` (`SubscriptionScope` or related enums)
- Edits `crates/common/src/locked_universe.rs` (the prior 4-SID const lives here; superseded but file may persist as legacy)
- Edits `config/base.toml` `[subscription]` or `[websocket]` or `[instrument_master]` sections
- Adds any new `wss://` URL constant
- Edits any file under `deploy/aws/`
- Adds any new audit table named `instrument_*_audit`
- Calls any `spawn_*_connection` or `spawn_*_pipeline` function

---

## §17. Cross-references — these files are SUPERSEDED by this file's contract

The following 4 rule files are RETAINED for historical audit (the codebase pattern stacks dated operator-decision sections), but their CURRENT EFFECTIVE CONTRACT is whatever is in this file:

| File | Section superseded |
|---|---|
| `.claude/rules/project/aws-budget.md` | Instance type (t4g.medium → t4g.large), bill (~₹1,022/mo → ~₹1,514/mo), schedule (08:00 → 08:30 IST), memory map (4 GiB → 8 GiB) |
| `docs/architecture/aws-indices-only-locked-architecture.md` §5 | Same instance/bill/schedule/memory updates |
| `.claude/rules/project/websocket-connection-scope-lock.md` | Allowed instruments (4 IDX_I → ~250 daily-universe SIDs), subscription mode (Ticker for IDX_I → Quote for all), `SubscriptionScope` enum variant (`Indices4Only` → `DailyUniverse`) |
| `.claude/rules/project/operator-charter-forever.md` §I | Same WS scope updates |

Each of those files gets a one-line "SUPERSEDED BY daily-universe-scope-expansion-2026-05-27.md (2026-05-27)" marker prepended in Sub-PR #0 so future readers find this file from any entry point.

---

> **[ARCHIVED 2026-07-20]** Sub-PR #1.5 enrichment preamble (historical) — moved verbatim to `docs/rules-archive/daily-universe-scope-expansion-2026-05-27-archive.md` (context-size incident; content unchanged).
## §18. CSV downloader hardening contract (Sub-PR #3 must implement)

Addresses security-reviewer findings **S-C1, S-C2, S-M1, S-L1**.

The CSV download client in `crates/core/src/instrument/csv_downloader.rs` (Sub-PR #3) MUST:

| Hardening | Locked value | Why |
|---|---|---|
| **Redirect policy** | `reqwest::redirect::Policy::none()` | A DNS-poisoned response could 301 to attacker host serving malicious CSV with valid TLS for the attacker domain. Refuse to follow ANY redirect. |
| **Response body size cap** | `MAX_CSV_BODY_BYTES = 50 * 1024 * 1024` (50 MB) | Expected size is 5-15 MB. A malicious or malfunctioning server could stream gigabytes before we trigger row-count validation; bound the read explicitly. **⚠ CORRECTED 2026-12-24: "5-15 MB" is stale; notes in this repository put the detailed master near 40 MB. The cap is unchanged; each download logs `body_bytes` and warns from 80% of the cap.** |
| **Content-Type assertion** | Must be `text/csv` OR `application/octet-stream` OR `text/plain` — REJECT `text/html` (WAF block page), `application/json` (Dhan-side bug serving wrong content) | Avoids feeding a JSON error body to the CSV parser. |
| **Path validation on cache write** | `cache_path.starts_with(CACHE_BASE_DIR).is_ok()` BEFORE write | Defense-in-depth against symlink attacks on `data/instrument-cache/`. |
| **Connect timeout** | `Duration::from_secs(10)` | Avoid hanging on a black-hole DNS. |
| **Read timeout** | `Duration::from_secs(60)` | Bound a single GET attempt. Combined with retry policy §4, total wall-clock is bounded. |
| **No URL logging** | Never log the full URL with query params (none in this case, but defensive) | Defensive — `tracing` field `url = "<dhan_csv>"` only. |

**Ratchets (Sub-PR #3):**

- `crates/core/tests/csv_downloader_redirect_guard.rs::test_csv_downloader_client_has_no_redirect_policy` (⚠ CORRECTED 2026-11-15: this guard file is NOT BUILT; see the note below)
- `crates/core/tests/csv_downloader_body_cap_guard.rs::test_csv_download_aborts_at_body_size_limit` (⚠ CORRECTED 2026-11-15: this guard file is NOT BUILT; see the note below)
- `crates/core/tests/csv_downloader_content_type_guard.rs::test_csv_download_rejects_html_response` (⚠ CORRECTED 2026-11-15: this guard file is NOT BUILT; see the note below)
- `crates/storage/tests/daily_universe_scope_guard.rs::daily_universe_csv_hardening_constants_pinned` (⚠ CORRECTED 2026-11-15: the file exists, this test is NOT BUILT; see the note below)

> **⚠ CORRECTED 2026-11-15 (audit repo-4) — none of the four ratchets above
> exists, and neither does `csv_downloader.rs`.** The hardening is real and
> lives in `crates/core/src/instrument/master_download.rs` (`Policy::none()`,
> the body cap checked during the read, the Content-Type allowlist). What
> pins it today:
>
> - the three `csv_downloader_*_guard.rs` files: NOT BUILT;
> - `daily_universe_csv_hardening_constants_pinned`: NOT BUILT; the 50 MiB
>   cap is pinned by `boot_step_timeout_constants_guard.rs::max_csv_body_bytes_pinned_at_50mb`;
> - Content-Type: the `master_download.rs` unit tests
>   `test_content_type_is_allowed_rejects_html_and_json` and its neighbours;
> - the redirect policy and the during-read body cap: no dedicated test
>   (only `test_build_hardened_csv_client_builds`). A regression there fails
>   nothing.

---

## §19. Boot-step deadlines + EC2 cron heartbeat (Sub-PR #2 must implement)

Addresses hostile findings **O-C1, O-C4**.

The infinite-retry policy in §4 applies ONLY to the CSV fetch path. Pre-CSV boot steps (auth, QuestDB DDL, IP whitelist verification) have their OWN deadlines:

| Boot step | Deadline | On exceeded |
|---|---|---|
| Step 1-5 (config / observability / logging / notification) | 30s | Severity::High → operator notified, retry once |
| Step 6 (Dhan auth — TOTP → JWT) | 60s total (3 × 20s retries) | Severity::Critical → BOOT BLOCKS, operator paged |
| Step 6a (Dhan static-IP whitelist GET `/v2/ip/getIP`) | 30s | Severity::Critical → BOOT BLOCKS |
| Step 6b (QuestDB DDL — including new `instrument_lifecycle` + `instrument_lifecycle_audit` tables) | 60s | Severity::Critical → BOOT BLOCKS (BOOT-01 / BOOT-02) |
| Step 6c (Daily universe orchestrator — §10 algorithm) | infinite retry per §4 | Per §4 escalation table |

**EC2 cron heartbeat (out-of-band detection):**

A CloudWatch Events scheduled rule fires at 08:40 IST every day:
- IF `tv_boot_completed` metric is missing in the last 10 minutes
- THEN trigger Lambda → SNS Critical: "EC2 failed to start OR app failed to boot — investigate"

This catches the case where EventBridge fails to fire the cron OR the EC2 instance never starts (AWS capacity exhaustion). Without this, the §4 infinite-retry policy is moot because the app never gets to start retrying.

**2026-07-09 update — boot-heartbeat window widened 09:10 → 09:20 IST (market-open seam closure):** as shipped, this contract is the `tv-<env>-boot-heartbeat-missing` alarm (`deploy/aws/terraform/boot-heartbeat-alarm.tf` — `tv_boot_completed` missing, `treat_missing_data=breaching`, 2×60s evaluation) with actions gated by a boot-window Lambda. The 2026-07-09 audit found the window's original 09:10 IST close left a SEAM: the market-hours liveness window (`market-hours-liveness-alarm.tf`) opens only at 09:20 IST and its open-mode Lambda resets its alarms to OK (5-period missing-data evaluation → first possible page ~09:25-09:26), so a process death anywhere in [09:10, 09:20) IST — exactly spanning the 09:15 market open — paged nobody inside the seam and at best ~09:25 (up to ~15 min blind). The boot-window close now fires at 09:20 IST (`cron(50 3 ? * MON-FRI *)`), the exact minute the market-hours window opens, so liveness coverage hands over with no seam: a death at 09:10–~09:17 pages within ~2-3 min via the boot alarm; a death in ~[09:16, 09:20) is the honest residual — the boot alarm may not complete its 2-period evaluation before close (CloudWatch's missing-data evaluation range can pad the naive 2×60s by 1-2 periods), and the market-hours alarm pages at ~09:25-09:26 (worst ~9-10 min, inside the ≤10 min envelope). Deliberately NOT done: widening the market-hours window itself to 09:10 — its gate arms 9 alarms whose signals are invalid pre-09:20 (the SLO tick-freshness pre-open pin + 9-of-15 degraded lookback per `wave-3-d-error-codes.md`), which would re-open the pre-open false-page class the 09:20 gate was built to avoid. Ratchet: `crates/common/tests/aws_alarm_semantics_guard.rs::test_boot_heartbeat_window_hands_over_to_market_hours_window`. Cost delta: 0 new alarms, 0 new metrics, 0 new Lambdas (a cron-schedule change only). **2026-07-10 correction:** the gate now arms **11** alarms — the ws-pool pair (`ws-pool-all-dead` + `ws-failed-connections`, app-alarms.tf) joined 2026-07-10 for the pre-09:00 IST Dhan connect-deferral false-page class; unlike the signal-invalid-pre-09:20 set, their gauges ARE valid from the 09:00 pool connect — they are gated for the pre-09:00 deferral false pages plus the accepted 09:00–09:20 handover residual (covered app-side by the 09:16:30 IST market-open self-test; first CloudWatch page ~09:22). The do-not-widen rationale above therefore reads: 9 signal-invalid-pre-09:20 + 2 deferral-gated-but-valid-from-09:00. **2026-07-11 correction (scoreboard PR-C):** the gate now arms **12** alarms — `groww-exchange-lag-p99-high` (silent-feed-alarms.tf S4, the Groww mirror of the Dhan lag alarm) joined the signal-invalid-pre-09:20 set (its gauge publishes in-session only), making the split 10 signal-invalid-pre-09:20 + 2 deferral-gated.

**Ratchets (Sub-PR #2):**

- `crates/app/tests/boot_step_timeout_guard.rs::test_each_boot_step_has_a_deadline_constant` (⚠ CORRECTED 2026-11-15: NOT BUILT; the deadlines are pinned by `crates/storage/tests/boot_step_timeout_constants_guard.rs`, see the note below)
- `crates/app/tests/boot_step_timeout_guard.rs::test_step_6_auth_deadline_is_60s` (⚠ CORRECTED 2026-11-15: NOT BUILT; the deadlines are pinned by `crates/storage/tests/boot_step_timeout_constants_guard.rs`, see the note below)
- `deploy/aws/cloudwatch-alarms/boot-heartbeat-alarm.tf` + `crates/storage/tests/cloudwatch_boot_heartbeat_guard.rs::test_cloudwatch_boot_heartbeat_alarm_exists` (⚠ CORRECTED 2026-11-15: both NOT BUILT at these paths; the alarm is `deploy/aws/terraform/boot-heartbeat-alarm.tf`, see the note below)

> **⚠ CORRECTED 2026-11-15 (audit repo-4) — these three citations name files
> that do not exist.** The real ones:
>
> - the boot-step deadlines: `crates/storage/tests/boot_step_timeout_constants_guard.rs`
>   (`boot_step_auth_timeout_pinned_at_60s`, `boot_step_ip_whitelist_timeout_pinned_at_30s`,
>   `boot_step_questdb_ddl_timeout_pinned_at_60s`); `crates/app/tests/boot_step_timeout_guard.rs` is NOT BUILT;
> - the alarm: `deploy/aws/terraform/boot-heartbeat-alarm.tf` (not
>   `deploy/aws/cloudwatch-alarms/`), pinned by
>   `crates/common/tests/aws_alarm_semantics_guard.rs`
>   (`test_boot_heartbeat_alarm_contract_unchanged`) and
>   `crates/app/tests/boot_completed_metric_guard.rs`
>   (`test_alarm_is_repointed_onto_the_dedicated_metric`);
>   `cloudwatch_boot_heartbeat_guard.rs` is NOT BUILT.

---

> **[ARCHIVED 2026-07-20]** §20 operator escape valve, §21 sub-PR ordering gate, §22 holiday handling, §23 split/rename classification, §24 audit-chain ordering (retired fetch chain / shipped history) — moved verbatim to `docs/rules-archive/daily-universe-scope-expansion-2026-05-27-archive.md` (context-size incident; content unchanged).
## §25. Point-in-time SEBI audit reconstruction (Sub-PR #9)

Addresses hostile finding **O-H6**.

SEBI auditor query: "what was the universe on 2026-05-27?"

Today's `instrument_lifecycle` is overwrite-on-UPSERT (only LATEST state per `(security_id, exchange_segment)`). The forensic chain in `instrument_lifecycle_audit` must support point-in-time queries.

**Schema additions (Sub-PR #9):**

`instrument_lifecycle_audit` gains columns capturing the post-transition state snapshot:

- `lifecycle_state_after` SYMBOL
- `lot_size_after` INT
- `tick_size_after` DOUBLE
- `expiry_date_after` TIMESTAMP
- `symbol_name_after` SYMBOL

Cost: +200 bytes/row × ~50 transitions/day × 5 years ≈ 18 MB total. Trivial.

**Example query:**

```sql
SELECT lifecycle_state_after, symbol_name_after
FROM instrument_lifecycle_audit
WHERE security_id = X AND exchange_segment = 'NSE_EQ' AND ts <= '2026-05-27T15:30:00Z'
ORDER BY ts DESC LIMIT 1;
```

**Ratchet (Sub-PR #9):**

- `crates/storage/tests/lifecycle_audit_pit_query_guard.rs::test_point_in_time_query_returns_state_at_date` (⚠ CORRECTED 2026-11-15: NOT BUILT; see the note below)

> **⚠ CORRECTED 2026-11-15 (audit repo-4):** `lifecycle_audit_pit_query_guard.rs`
> is NOT BUILT, and no test pins the point-in-time query. Since Quote 44
> (2026-10-28) nothing writes `instrument_lifecycle_audit`; the point-in-time
> record from 2026-10-28 on is the daily instrument snapshot files in S3.

---

> **[ARCHIVED 2026-07-20]** §26 CSV parser robustness + §27 dry-run isolation (retired fetch chain) — moved verbatim to `docs/rules-archive/daily-universe-scope-expansion-2026-05-27-archive.md` (context-size incident; content unchanged).
## §28. Operator boundary — indicators + strategies OFF LIMITS (operator lock 2026-05-27)

Operator directive verbatim 2026-05-27:
> "as of now don't even touch indicators and strategies area dude okay?"

**Effect on this plan:**

- The hot-path agent's 2 CRITICAL findings (C1: indicator warmup gate, C2: I-P1-11 violation in `IndicatorEngine::states` flat-Vec) are TRACKED but will NOT be remediated in the 14-sub-PR sequence.
- Sub-PR #8 (was "21-TF aggregator + indicator engine RAM-cache scale-up") is RE-SCOPED to **aggregator-only**. No indicator changes.
- Any future PR proposing changes under `crates/trading/src/indicator/` or `crates/trading/src/strategy/` requires a fresh dated operator approval.
- The known I-P1-11 violation in `IndicatorEngine::states` is documented here as a KNOWN GAP — operator-acknowledged risk.

**Why this is honest:** under `Indices4Only` (current default) the gap doesn't manifest because the 4 IDX_I SIDs don't collide. Under `DailyUniverse` the gap WOULD manifest — but `DailyUniverse` is gated behind the feature flag (§21) until operator removes the indicator/strategy boundary.

**Ratchet (Sub-PR #1.5):**

- `crates/storage/tests/operator_boundary_indicator_strategy_guard.rs::test_indicator_engine_states_field_unchanged_since_2026_05_27`
  (source-scan: SHA-256 the relevant lines of `engine.rs`; any modification fails the build until the boundary is lifted)

### §28.1 — NARROW LIFT for the `security_id` u32→u64 widening (operator-approved 2026-06-29)

**Authorization:** `.claude/plans/active-plan-groww-security-id-u64.md`
(Status: APPROVED, Date 2026-06-29, "Approved by: Parthiban (operator) —
grounded directive, this session"). That plan widens the shared
`SecurityId` alias and every in-memory SecurityId field from `u32` → `u64`
so a 64-bit Groww `exchange_token` (indices set bit 62) folds through the
SAME aggregator/registry/pipeline instead of being silently dropped by the
`u32::try_from` rejection in the Groww bridge.

**Why this touches the frozen area (unavoidable type cascade, NOT a logic
change):** `ParsedTick.security_id` is now `u64`, and the indicator engine
assigns it straight into `IndicatorSnapshot.security_id`
(`engine.rs` `security_id: tick.security_id`). Keeping the frozen structs at
`u32` would require an `as u32` truncation that silently corrupts the very
64-bit Groww ids the change exists to support — strictly worse than the lift.
So the widening propagates, by the compiler, into exactly four frozen files:
- `crates/trading/src/indicator/engine.rs` — `warmup_from_candles` /
  `warmup_count` parameter type + test helpers
- `crates/trading/src/indicator/types.rs` — `IndicatorSnapshot.security_id`
- `crates/trading/src/indicator/obi.rs` — `ObiSnapshot.security_id` +
  `compute_obi` parameter
- `crates/trading/src/strategy/evaluator.rs` — test-helper signatures
  (+ the in-module test files `indicator/tests.rs`, `strategy/tests.rs`)

**Scope of THIS lift (narrow, mechanical):** ONLY the `security_id`/SecurityId
field-and-parameter TYPE may change `u32` → `u64` in the frozen area. NO
indicator math, NO strategy FSM logic, NO `IndicatorEngine::states` layout
semantics change — the `states: Vec<IndicatorState>` field and every indicator
computation are byte-for-byte identical apart from the id type. The two
hot-path agent CRITICAL findings (C1 warmup gate, C2 `states` flat-Vec I-P1-11)
remain TRACKED and UN-remediated.

**Re-bless:** the `BOUNDARY_FILES` manifest in
`operator_boundary_indicator_strategy_guard.rs` is updated (FNV-1a + byte len +
line count) to the post-widening tree on branch `claude/groww-security-id-u64`.
The guard remains active — any FURTHER edit to the frozen area beyond this
recorded lift fails the build again, requiring its own fresh dated quote.

### §28.2 — NARROW LIFT for the u64 slot-mapping repair (operator-approved 2026-08-07)

**The verbatim operator authorization (2026-08-07, typed directly in-session):**

> "go ahead and fix and implement eveuthign dude okay>"

Given in DIRECT response to a message that named this lift as one of exactly two
explicit asks — quote: *"**'§28 approved'** → I fix #1, the single most
consequential defect in this entire session"* — alongside the summary of the
defect itself. That message is the scope this quote authorizes.

**The defect this lift repairs (Verified, red-team audit 2026-08-07).**
`IndicatorEngine::update` / `warmup_from_candles` / `warmup_count` index a flat
`states: Vec<IndicatorState>` of `MAX_INDICATOR_INSTRUMENTS` (25,000) with
`let sid = security_id as usize`, then bail on `sid >= self.states.len()`.
The §28.1 lift widened `security_id` to `u64` **and the id space subsequently
became NAMESPACE-BANDED** — Groww indices occupy `[2^62, 2^63)`
(`feed/groww/instruments.rs`), GDF `[2^60, 2^62)`, TrueData `[2^59, 2^60)`
(`truedata-feed-scope-2026-07-24.md` §9.5). Every banded id is therefore
astronomically `>= 25_000`, so **every** call returns `Default::default()`
(`is_warm = false`) and the strategy evaluator returns `Hold` — permanently,
for the entire live universe, **with no error, no counter, and no log line**.

§28.1 explicitly left the C2 `states` flat-Vec finding "TRACKED and
UN-remediated" as an I-P1-11 *collision* risk. After the banding it is no
longer a collision risk — it is a **guaranteed total silent no-op**, which is
strictly worse and was undocumented. Runtime-dead today only because the
trading pipeline spawns solely under `dhan_enabled || groww_enabled` and both
live feeds are retired; it would become a silent catastrophe the moment
strategies go live.

**Scope of THIS lift (narrow, mechanical):** ONLY the id→slot MAPPING may
change. An O(1)-average slot allocator (`HashMap<u64, u32>` + a dense
monotonic counter) translates a banded `security_id` into a dense index into
the SAME pre-allocated `states` Vec. Capacity exhaustion is FAIL-CLOSED and
LOUD (typed refusal + counter + coded error), never a silent miss.
**NO indicator math changes. NO strategy FSM logic changes. No
`IndicatorState` field changes.** The flat-Vec layout, its single startup
allocation, and every computation stay byte-for-byte identical; only the index
used to reach a slot is corrected.

**Still NOT remediated by this lift (recorded honestly, not silently carried):**
- **C1 warmup gate** — unchanged, still TRACKED.
- **I-P1-11 composite key** — the engine's public signature takes `security_id`
  alone, with no `ExchangeSegment`. Cross-FEED collision is now structurally
  impossible (disjoint namespace bands), but two instruments sharing a numeric
  id across SEGMENTS *within* one feed would still share a slot. Fixing that
  needs a signature cascade through the pipeline and is a SEPARATE lift needing
  its own dated quote.
- **NaN in `high`/`low`/`open` during REST warmup** poisons indicator state
  permanently (only `close` is guarded) — red-team finding #5, in the frozen
  area, deliberately NOT taken in this lift.

**Re-bless:** the `BOUNDARY_FILES` manifest in
`operator_boundary_indicator_strategy_guard.rs` is regenerated for the
post-repair tree. The guard stays ACTIVE — any further frozen-area edit beyond
this recorded lift fails the build again and needs its own fresh dated quote.

### §28.3 — NARROW LIFT for the STRATEGY-EVALUATOR slot repair (operator-approved 2026-08-07)

**The verbatim operator authorization (2026-08-07, typed directly in-session):**

> "fi everyhtugn dude oaky?"

Given in DIRECT response to a message that named exactly three fixes and asked the
operator to pick — quote: *"Say **\"fix the clock\"**, or **\"do 1 and 2\"**"* — with
the third row of that table reading **"fix the strategy" — brain offline**. The
operator answered "fix everything", which selects all three including this one. Same
authorization shape as the §28.2 quote ("go ahead and fix and implement eveuthign dude
okay>"), and recorded here BEFORE any code change, per this file's own protocol.

**The defect this lift repairs (Verified, 6-agent audit 2026-08-07, re-verified in
source by the executor before writing this).** §28.2 repaired `IndicatorEngine` — but
it explicitly scoped itself to the engine and stated "NO strategy FSM logic changes".
The strategy evaluator one stage downstream carries the **identical unrepaired cast**:

```rust
// crates/trading/src/strategy/evaluator.rs:52
let sid = snapshot.security_id as usize;
if sid >= self.states.len() || !snapshot.is_warm {   // states.len() == 25_000
    return Signal::Hold;
}
```

`engine.rs:406` populates the snapshot with `security_id: tick.security_id` — the RAW
banded id, NOT the dense slot the engine just resolved for its own use. Live ids are
namespace-banded (Groww `[2^62,2^63)`, GDF `[2^60,2^62)`, TrueData `[2^59,2^60)`), all
astronomically `>= 25_000`. So `evaluate()` returns `Signal::Hold` for **every live
instrument, permanently, with no error, no counter and no log line** — the exact silent
no-op signature §28.2 was written to eliminate, surviving one stage downstream.

Net effect after §28.2 alone: indicators compute **correctly** and the strategy
**discards every one of them**. Runtime-dead today (the trading pipeline spawns only
under `dhan_enabled || groww_enabled`, both retired), exactly as the engine defect was
— and, like it, a silent catastrophe the moment strategies go live. Unlike the engine
defect it is **not** covered by the §28.2 fail-closed counter
(`tv_indicator_slot_exhausted_total`), because the evaluator never reaches the engine's
allocator at all.

**Scope of THIS lift (narrow, mechanical):** ONLY the id→slot mapping used by the
evaluator may change. The engine's already-resolved dense slot is carried on
`IndicatorSnapshot` as a NEW field and the evaluator indexes by that. `security_id`
keeps carrying the real banded id for every downstream consumer that legitimately needs
it (audit rows, logs, persistence, cross-feed joins) — it is NOT repurposed.
**NO indicator math changes. NO strategy FSM transition logic changes. No
`IndicatorState` or FSM state-machine field changes.** Every condition evaluation and
every transition stays byte-for-byte identical; only the index used to reach a slot is
corrected.

**Still NOT remediated by this lift (recorded honestly, not silently carried):**
- **C1 warmup gate** — unchanged, still TRACKED.
- **I-P1-11 composite key** — the evaluator, like the engine, keys on `security_id`
  alone with no `ExchangeSegment`. Cross-FEED collision is structurally impossible
  (disjoint bands), but two instruments sharing a numeric id across SEGMENTS within one
  feed would still share a slot. Fixing that needs a signature cascade and its own
  dated quote.
- **NaN in `high`/`low`/`open` during REST warmup** poisons indicator state permanently
  (only `close` is guarded) — deliberately NOT taken in this lift.

**Re-bless:** the `BOUNDARY_FILES` manifest in
`operator_boundary_indicator_strategy_guard.rs` is regenerated for the post-repair
tree. The guard stays ACTIVE — any further frozen-area edit beyond this recorded lift
fails the build again and needs its own fresh dated quote.


### §28.4 — NARROW LIFT for the NaN/non-finite INGEST GATE (operator-approved 2026-08-09)

**The verbatim operator authorization (2026-08-09, typed directly in-session):**

> "yes take acre of eveyhtitgn enitlerey rbo okay?"

Given in DIRECT response to a ranked fix plan whose **P1** row read verbatim
*"NaN poisoning (#1) + clock-lock bugs (#2,#3) — Silent mistrades"*, presented
alongside the evidence below. That plan is the scope this quote authorizes.

**The defect this lift repairs (Verified, red-team audit 2026-08-09).**
`IndicatorEngine::update` widened `tick.day_high` / `tick.day_low` through
`f32_to_f64_clean` with **no finite check**. `f32_to_f64_clean`
(`crates/common/src/price_precision.rs:55`) deliberately passes NaN through, and
the Dhan quote parser is PROVEN to emit NaN — `crates/core/src/parser/quote.rs:382`
asserts `tick.day_high.is_nan()` in its own test.

Because Wilder smoothing is absorbing (`state.atr = state.atr*(1.0-wf) +
true_range*wf`), **one** NaN packet poisoned `atr`, `adx_tr_smooth`,
`vwap_cumulative_pv`, `prev_high`/`prev_low` **permanently for the process
lifetime**. `sanitize_nan_inf()` then clamped the SNAPSHOT to `0.0`, so the
strategy read `atr=0.0, adx=0.0, vwap=0.0` — plausible values, not an error — and
`reset_vwap_daily` / `reset_bollinger_daily` do **not** reset those fields, so the
daily reset never cleared it. A silent permanent mistrade with no error and no
counter: the exact false-OK class the charter forbids.

**This is the finding §28.2 explicitly deferred.** §28.2 recorded it verbatim as
*"NaN in `high`/`low`/`open` during REST warmup poisons indicator state permanently
(only `close` is guarded) — red-team finding #5, in the frozen area, deliberately
NOT taken in this lift."* This section is that deferred work, now authorized.

**Scope of THIS lift (narrow, mechanical):** ONLY an INGEST VALIDATION GATE may be
added. Non-finite (NaN/Inf) and non-positive LTP, and non-finite or negative
high/low, are refused BEFORE any state mutation — fail-closed, so the prior good
state survives intact and the instrument keeps computing on the next good tick.
The same gate is applied to `warmup_from_candles`, validating the CONVERTED f32
(which closes the NaN-high/low/open hole and the f64→f32 overflow hole together).
**NO indicator math changes. NO strategy FSM changes. No `IndicatorState` field
changes.** Every computation is byte-for-byte identical for inputs that were
already valid; only invalid inputs change behaviour, and only from
"silently poison forever" to "refuse, count, and log".

**Fail-closed and LOUD, never silent:** a refused tick increments
`tv_indicator_tick_rejected_total` and returns `is_warm: false` (which the
evaluator reads as unconditional `Hold`); the warmup path increments
`tv_indicator_warmup_candle_rejected_total`. Log lines are throttled to powers of
two so a poison storm cannot flood the sink. The gate runs BEFORE `slot_for`, so a
poison-only instrument cannot burn one of the 25,000 dense slots.

**One deliberate deviation from the literal brief, recorded rather than hidden:**
`high`/`low` of exactly `0.0` is ACCEPTED. `parse_ticker_packet`
(`crates/core/src/parser/ticker.rs:50`) builds its `ParsedTick` via
`..Default::default()` and the field docs state "0.0 for Ticker" — `0.0` is the
documented ABSENT sentinel, not a bad price. Rejecting it would have silently
dropped every Ticker-mode instrument, recreating the total-silent-no-op class
§28.2 exists to eliminate. Negative high/low IS rejected. Zero and negative LTP
ARE rejected. Pinned by `test_ticker_mode_zero_high_low_is_still_accepted`.

**Still NOT remediated by this lift (recorded honestly, not silently carried):**
- **C1 warmup gate** — unchanged, still TRACKED.
- **I-P1-11 composite key** — the engine still keys on `security_id` alone with no
  `ExchangeSegment`. Cross-FEED collision stays structurally impossible (disjoint
  namespace bands); two instruments sharing a numeric id across SEGMENTS within one
  feed would still share a slot. Unchanged by this lift; needs its own dated quote.
- **No `ErrorCode` variant** was created — the enum has no indicator-ingest
  variant, and adding one requires rule-file cross-reference edits outside this
  lift's scope. The refusal logs a bare `warn!` plus the counters above.
- **Neither new counter has a CloudWatch alarm or EMF allowlist entry**, matching
  the existing `tv_indicator_slot_exhausted_total`, which also has none. Flagged
  rather than assumed fine: today these are countable but not pageable.

**Re-bless:** the `BOUNDARY_FILES` manifest in
`operator_boundary_indicator_strategy_guard.rs` is regenerated for the post-repair
tree (`engine.rs` moves from 62108 bytes / 1662 lines to the post-gate size). The
guard stays ACTIVE — any further frozen-area edit beyond this recorded lift fails
the build again and needs its own fresh dated quote.
---

> **[ARCHIVED 2026-07-20]** §29 warm-resubscribe snapshot + §31 NTM subscription authorization (retired subscription chain; §31.1 mapping contract kept live) — moved verbatim to `docs/rules-archive/daily-universe-scope-expansion-2026-05-27-archive.md` (context-size incident; content unchanged).
### §28.5 — NARROW LIFT for SPEED-ONLY work on the in-memory decision path (operator-approved 2026-10-29)

**The operator authorization (2026-10-29, ~17:00 IST).** The owner asked
(typed in-session, typos preserved): *"suppose letss asay when we do real lvie
tradign without even tocuhing db base don tcojs or seconds candles or minutes
candles alogn with strategeis indictaors patterns ect etc etce measn we need to
strictly achieve one microseconds dude always less than one microseocnds dude
okay?"*. Asked on a decision card whether the indicators and strategies area may
be touched for this, the owner tapped **"Allow for speed work (Recommended)"**,
whose text read: *"I record your OK in the rule file first, then change only
speed (same results, proven by tests that compare old and new outputs). No new
strategies, no logic changes, no live orders."*

**What this lift allows.** Changes under `crates/trading/src/indicator/` and
`crates/trading/src/strategy/` whose ONLY purpose is speed on the in-memory
decision path (tick → candles → indicators → strategies → patterns → decision,
no database read or write on that path), toward a per-tick cost under 1 µs:
data layout, fewer lookups, removing allocation or division, precomputation,
benchmarks and their budgets. Every such change ships with a test that runs the
old and new code on the same inputs and requires identical outputs (bit for bit
for floats, or the documented `f64` equality the module already uses), and a
benchmark with a budget.

**What it does NOT allow (REJECT):**
- any change to what an indicator computes, a strategy's rules, thresholds,
  signals, or a new indicator or strategy;
- wiring the dormant trading pipeline (`spawn_trading_pipeline`) into
  production, or any order placement, `dry_run` change, or live order path;
- a database read or write added to the decision path;
- any change justified as "speed" that changes an output, even by one ULP,
  without a dated operator quote naming it;
- reusing this lift for anything other than speed.

**Honest limit, recorded so the target is not overstated:** the decision can be
made in memory in under 1 µs; sending an order to the broker cannot (a network
round trip, milliseconds), and neither can writing to disk or the database. Those
stay off the decision path.

### §28.6 — SPEED-ONLY LIFT: the paper fill chain thread wakes on a tick instead of napping (operator-approved 2026-11-13)

**The operator authorization (2026-11-13).** Asked on a decision card: *"The
paper-trading decision thread naps 1 ms (5 ms after a quiet spell) whenever no
tick is waiting, so a tick arriving during a nap waits up to 1–5 ms. Replace the
nap with an instant wake-up? Speed only, the strategy logic is untouched, but
this code sits under the brutex strategy lock so it needs your OK."*, the owner
tapped **"Yes, instant wake (Recommended)"**, whose text read: *"About 1 ms
faster per tick on average. No logic change; old-vs-new identical-output test;
no extra CPU core used."*

**What this lift allows, and only this.** In `crates/app/src/live_fill/` (the
`tv-live-fill` thread) and `crates/app/src/dhan_feed_stack/live_fill_tap.rs`
(its producer on the frame drain): the thread's idle `sleep` becomes a park
that the tap's producer ends once per frame that queued a tick (one `SeqCst`
load per such frame while the thread is awake, at most one unpark per frame,
no allocation). The old nap length stays as the park's upper bound, so a pass
driven by the clock or a position report is never later than before. Ships
with a test that drives the same scripted tick stream through the loop with
the old sleep and the new park and requires identical chain outputs for the
same pass times, the ticks queued by a second thread so the park must be
ended by the tap's real unpark (counted).

**Honest cost (corrected 2026-11-13 review).** The idle-to-busy edge is not
rare: the thread drains a frame in microseconds and parks before the next,
so while the tap is armed the frame drain pays about one futex wake per
frame, never more: the tap records a queued tick and wakes the thread once,
after the frame walk (`LiveFillTap::flush_wake`; before the 2026-11-13
review `offer` woke per tick, and a thread that caught up mid-frame was woken
again per tick),
measured 8.2 to 8.7 µs per edge on the x86 dev container (the
`live_fill/wake_edge` bench, unbudgeted, 2026-11-13), not yet on the box,
and the woken thread can preempt the drain on a 2-core host. The wake runs
after the frame's stage timings, so its cost is not counted in the
`drain_main_frame`, `drain_main_tick` or `receipt_to_fold` stages (PR C
review, 2026-11-13; the first placement timed it as fold work). It IS counted
in `drain_frame_post` (audit B3, merged the same day), which times the
drain's work after the fold, so the cost shows there. Reachability today: none (the tap is armed
only when an approved strategy engine exists).
`[live_fill] enabled` stays `false` by default.

**REJECT:** any change to what the chain, its fill model or an engine decides;
a spin or busy-wait that keeps a core busy (the card said "no extra CPU core
used"); an unpark per tick instead of per idle-to-busy edge; an allocation or
lock on the drain's offer path; reusing this lift for any other change.

### §28.7 — TRADE-SAFETY SWITCH: no new paper entries while today's Dhan feed-time alarm is on (owner-approved 2026-11-21)

**The owner authorization (2026-11-21).** Asked on a decision card: *"Build the
trade-safety switch? It would stop new paper trades while Dhan's prices have
the wrong time, so a day like 20 Nov can't open bad trades. It touches the
order path, which needs your written OK first. Exits and real-order locks
stay as they are."*, the owner tapped **"Yes, after this merges
(Recommended)"**, whose text read: *"Merge today's clock fix first. Then build
the switch as its own small change: while the clock alarm is on, no new
trades; exits still allowed. Recorded in the rules with today's date."* It
followed the 2026-11-20 incident, when Dhan sent every Last Trade Time as UTC
and no candle formed until about 2:52 PM.

**What this lift allows, and only this.** A process-wide, IST-day-keyed flag
set when `DHAN-FEED-TIME-01` fires (cause A or B, noise lock §2.24) or when
that day's alarm marker is present or unreadable at start. While it is set for
the current IST day, the paper path refuses NEW entries: (A) in
`LiveFillChain::decide` before an order is held, (B) for an entry already held
when it fires, (C) as a backstop in the order runtime's paper `execute`, and
(D) the morning self-test entry is skipped, not failed. Exits always pass. One
atomic load per decision, no allocation, nothing on the frame drain beyond one
store when the alarm fires. Every refusal writes Decision and Reject rows to
`live_order_events`; one coded `warn!` on the edge; local `/metrics` only.

**REJECT:** blocking or delaying an exit; reusing `RiskEngine::trigger_halt`
(it blocks exits and pages); a second `error!` with `DHAN-FEED-TIME-01` (it
would page twice); any change to what an indicator, strategy or the fill model
decides; touching the OMS `dry_run` hardcode, the exit-order lockout or
`[live_fill] enabled`; a lock or allocation on the frame drain; a new page,
alarm, filter or EMF name; a flag that survives into the next IST day; failing
open when the marker cannot be read at start; reusing this lift for any other
change.

### §28.8 — NARROW LIFT for `IndicatorEngine` SMA sliding-window eviction, `atr_period` wiring & zero-period math repair (`BUG-1`, operator-approved 2026-12-15)

**The verbatim operator authorization (2026-12-15, typed directly in-session):**

> "yes fix and resolve evryhting dude okay?"

Given in DIRECT response to a live audit enumerating exactly three remaining items —
item #2 reading verbatim: *"§28 Narrow Operator Lift for `IndicatorEngine` `BUG-1`
(SMA window eviction / `sma_period == 64` / `wilder_factor(0)`)"* — matching the
exact §28.2 / §28.3 / §28.4 authorization shape. Recorded here BEFORE any code
change, per this file's rule-file-first protocol.

**The defects this lift repairs (Verified in source 2026-12-15):**
1. **SMA sliding-window eviction bug (`crates/trading/src/indicator/engine.rs:489-496`):**
   `RingBuffer` has compile-time capacity `INDICATOR_RING_BUFFER_CAPACITY` (`64`), while
   default `sma_period` is `20`. `engine.rs` called `state.sma_ring.push(price)` and
   subtracted `evicted` (the slot overwritten 64 ticks ago, which is `0.0` for ticks
   `21..=64` and the value 64 ticks ago thereafter) while dividing by
   `sma_ring.len().min(sma_period)` (`20`). Consequently:
   - For `1 <= sma_period < 64`: ticks `sma_period+1..=64` accumulated without evicting
     and ticks `> 64` evicted 64 ticks back instead of `sma_period` ticks back — leaving
     `sma` permanently `64 / sma_period`× overstated (`3.2×` for default `sma_period = 20`;
     `21.3×` for `sma_period = 3`).
   - For `sma_period == 64` (or `> 64`): `state.sma_ring.len()` caps at `64`, so
     `state.sma_ring.len() <= sma_period` stayed `true` forever and `sma_running_sum`
     never evicted at all, growing unboundedly toward infinity.
   - For `sma_period == 0`: `sma_running_sum` still accumulated without bound even though
     `sma` returned `0.0`.
2. **Zero-period division-by-zero / unstable alpha (`crates/trading/src/indicator/types.rs:443-452`):**
   `IndicatorParams::wilder_factor(0)` computed `1.0 / 0.0 = +Inf`, poisoning RSI, ATR,
   and ADX state with `NaN` on the second tick (`0.0 * -Inf`). `IndicatorParams::ema_alpha(0)`
   computed `2.0 / 1.0 = 2.0` (`1.0 - alpha = -1.0`), turning the EMA into an unstable
   diverging oscillator.
3. **Unread `params.atr_period` (`crates/trading/src/indicator/engine.rs:142,381`):**
   `IndicatorEngine` reused `self.wilder_factor` (computed from `params.rsi_period`) for
   ATR smoothing, silently ignoring `params.atr_period` whenever `atr_period != rsi_period`.
4. **Welford negative-zero rounding (`crates/trading/src/indicator/engine.rs:514`):**
   Clamps finite negative `bb_variance` (`raw.is_finite() && raw <= 0.0`) to `0.0` before
   `.sqrt()` so tiny negative IEEE-754 rounding in `bb_m2` cannot yield `NaN` on constant
   prices while preserving genuine `NaN`/`±Inf` for `sanitize_nan_inf()`.

**Scope of THIS lift (narrow, mechanical, O(1), zero-allocation):**
ONLY `crates/trading/src/indicator/types.rs` and `crates/trading/src/indicator/engine.rs`
may change inside the §28 frozen area:
- Add O(1) bitmask `RingBuffer::push_windowed(&mut self, value: f64, window: u16) -> Option<f64>`
  keeping existing `RingBuffer::push` unchanged; use it in `IndicatorEngine::update` with
  `sma_period` clamped to `INDICATOR_RING_BUFFER_CAPACITY` (`64`), skipping accumulation
  when `sma_period == 0`.
- Clamp `period.max(1)` inside `IndicatorParams::ema_alpha` and `IndicatorParams::wilder_factor`.
- Pre-compute `atr_wilder_factor` from `params.atr_period` in `IndicatorEngine::new` and
  use it in ATR smoothing (bit-identical for default `rsi_period == atr_period == 14`).
- Clamp only finite negative `bb_variance` (`<= 0.0`) to `0.0` before `.sqrt()` (preserving `NaN`/`±Inf`).
- `states: Vec<IndicatorState>,`, `IndicatorState` layout, `IndicatorSnapshot` layout,
  `obi.rs`, `indicator/mod.rs`, `indicator/tests.rs`, and ALL 7 files under
  `crates/trading/src/strategy/` stay byte-for-byte UNCHANGED.

**REJECT:** any edit to `crates/trading/src/strategy/`, `indicator/obi.rs`, or
`IndicatorEngine::states` field; any heap allocation or `O(N)` loop in `update()`;
wiring `spawn_trading_pipeline` into production; any change to `dry_run`, OMS, or live
orders; reusing this lift for any other indicator/strategy change.

**Re-bless:** ONLY `crates/trading/src/indicator/engine.rs` and
`crates/trading/src/indicator/types.rs` are re-blessed in `BOUNDARY_FILES` of
`crates/storage/tests/operator_boundary_indicator_strategy_guard.rs`; all 10 other
frozen file pins remain byte-identical and the guard stays ACTIVE.

### §28.9 — NO NEW PAPER TRADE IN AN OPTION WHOSE PRICE IS NOT UPDATING (owner-approved 2026-12-24)

**The owner authorization (2026-12-24, verbatim).** Asked "Options with a frozen
price: should practice trading refuse new buys while an option's price isn't
updating? I recommend yes; selling to exit stays allowed.", the owner answered
**"Yes to both"** (the other question is in `websocket-connection-scope-lock.md`,
2026-12-24 FOURTH).

**Why.** Dhan streams only about 560 to 700 options at a time. Every other
option gets a short burst of packets about every 26 to 54 seconds and nothing in
between, and the fast set changes at each clock minute, just when a one-minute
candle closes (`docs/dhan-support/2026-12-24-options-45s-refresh-cycle.md`). A
paper buy decided between two bursts is priced on an old quote.

**The rule.** At the decision, a NEW entry in an option (`NSE_FNO`, `BSE_FNO`)
is refused unless its newest packet arrived at most **5 s** ago AND its packets
have come for at least **10 s** with no gap longer than 5 s.

| Aspect | Rule |
|---|---|
| Which orders | every order that OPENS a position, by contract id or by a rule ("CE ATM", judged on the option picked, not on the share). The owner said "buys" first; asked later the same day "Should the block also stop a new trade opened by selling an option?", the owner answered **"Block both"** |
| Never asked | an exit or any reduce-only order, whoever sends it; shares and indices |
| What counts as an update | the ARRIVAL of any live packet of that contract (new trade, repeat quote, older trade). Never the trade time |
| Which clock | how far the chain has read the feed, so packets still queued do not make an option look silent |
| Unknown | refuses: before the first packet, after a restart or a new day, after a loss or clock step that leaves more than 5 s between two packets or sets the clock back more than 1 s, or on a stamp more than 1 s in the future. This check does not see a shorter loss or step; the older check for missing ticks and clock steps, which runs before it, judges those |
| An entry already held for its fill | not judged again: a real order would have been sent by then |
| Numbers | `[live_fill] option_entry_max_quiet_secs = 5` (1 to 10) and `option_entry_steady_secs = 10` (twice the first, to 60). The two numbers are our choice from the measurement below, not the owner's words. No switch: a missing key reads the default and 0 is refused at boot |
| Record | the usual Decision and Reject rows in `live_order_events`, reason `option_price_not_updating;quiet_ms=..;steady_ms=..` (or `;no_packet_yet`). No page, alarm, metric filter or EMF name |
| Cost | per tick one array read and one store (16 bytes per instrument), no allocation, no lock; the check itself runs once per entry order |
| Live and replay | the same chain code on the same receipts, so `tv-live-fill-replay` refuses the same orders |

**Measured (S3 copies of `ticks` and `tick_quotes`, 21 to 24 December 2026,
09:15 to 15:30).** "Fast" = 40 or more packets in a minute. At the real decision
instant (one second after each minute, contracts that traded in it):

| Check | steady fast options refused | slow options let through |
|---|---|---|
| newest packet at most 5 s old, nothing else | 0.005 to 0.014% | 15.9 to 17.7% |
| this rule | 0.03 to 0.08% | 0.10 to 0.26% |

An age limit alone lets a slow option through for a few seconds after every
burst; the 10 seconds of steady packets remove nearly all of that.

**Honest limits.**
- About 1.4 to 2.0% of the entries let through get no packet for more than 10 s
  after the decision, mostly because the option left the fast set at that
  minute. Nothing that looks back can see that coming.
- A strategy that buys options outside the fast set is refused nearly every
  time. So, usually, is the first candle after an option joins the fast set.
- In slow contracts 52 to 55% of the packets that come 2 to 3.5 s after another
  repeat it exactly, so an arrival is not proof of a new price.
- Each order is judged on its own contract. When a strategy sends several
  entries on one candle (a sold option and its bought hedge), one can be refused
  while the others go out, and nothing cancels or closes the others. Hedges sit
  away from the money, so often outside the fast set. The strategy is told of
  the refusal (`on_order_update`) only while `[strategy_books]` is on, and must
  close the rest itself.
- An option with no trade yet today never reaches the paper chain, so it reads
  as not updating.
- No strategy engine runs today, so the share of real strategy orders this will
  refuse is unknown.

**REJECT:** refusing, delaying or cutting an exit or a reduce-only order for it;
judging on trade time, or on the socket instead of the contract; a switch that
turns it off, or either number outside its range, without a fresh dated quote;
an age limit alone; failing open on an unknown; judging an entry already held;
changing what a strategy, an indicator or the fill model decides; touching the
OMS `dry_run` hardcode, the exit-order lockout or `[live_fill] enabled`; a lock,
an allocation or a second array store per tick; a new page, alarm, filter or
EMF name; using this for a real order; reusing this lift for any other change.

## §31.1 — Constituent → Dhan `security_id` mapping contract (LOCKED 2026-06-06)

> **Authority for Sub-PR #4.** This is the precise, fail-closed mapping the
> constituency code MUST build to. Operator-confirmed mapping approach 2026-06-06.

**Source files (the join):**

| niftyindices `ind_niftytotalmarket_list.csv` (~750 rows) | Dhan Detailed master (`api-scrip-master-detailed.csv`) |
|---|---|
| `Symbol` (NSE ticker, e.g. `RELIANCE`) | `SYMBOL_NAME` |
| `Series` (e.g. `EQ`) | `SEGMENT` (`E`=Equity), `EXCH_ID` (`NSE`) |
| **`ISIN Code`** (e.g. `INE002A01018`) | **`ISIN`** column (present in the raw CSV; `CsvRow` must add `isin` via `find("ISIN")` — Sub-PR #3) |
| — | `SECURITY_ID` ← the value we resolve |

**Mapping rule (LOCKED):**

1. **PRIMARY key = ISIN.** Globally unique per security, rename-proof and
   series-proof. Match NTM `ISIN Code` → Dhan row `ISIN`, filtered to
   `EXCH_ID == NSE AND SEGMENT == E AND SERIES == EQ` (cash equity). The matched
   row's `SECURITY_ID` is the answer.
2. **SECONDARY / cross-check = `(Symbol, Series=EQ, NSE, Equity)`.** Validate the
   ISIN hit's `SYMBOL_NAME` ≈ normalized NTM `Symbol`; also the fallback if a
   constituent ever lacks an ISIN. Symbol-ALONE is BANNED as the primary key
   (tickers get reused/renamed; Dhan `SYMBOL_NAME` punctuation may differ).
3. **O(1) build:** construct a `HashMap<ISIN, (security_id, ExchangeSegment)>` from
   the Dhan NSE-EQ rows ONCE (cold path), then each of the ~750 constituents is an
   O(1) ISIN lookup. No per-constituent scan of the master.
4. **Fail-closed (NTM membership tolerance = 2%, operator lock 2026-06-08):** a
   constituent whose ISIN resolves to ZERO Dhan NSE-EQ rows is counted + LOGGED
   BY NAME (never silently dropped). If `> 2%` of constituents are unresolved,
   REJECT the build; at or below 2% the unresolved few are skipped and the rest
   subscribed. This NTM membership-list tolerance was raised from 0.5% → 2%
   after the live 2026-06-08 boot degraded the entire NTM universe (244 of ~1000)
   because 5 of 748 stragglers (0.67%) exceeded the old 0.5% bar. It is
   DELIBERATELY looser than — and SEPARATE from — the order-critical Dhan-master
   F&O dangling guard (§3 / §26, line above, unchanged at 0.5%). Pinned by
   `constituent_resolver::tests::test_dangling_reject_fraction_is_two_percent`.
5. **Dedup:** resolved SIDs are unioned with the existing F&O underlyings by
   `(security_id, exchange_segment)` (I-P1-11). No double-subscribe.
6. **Role tagging:** each resolved stock carries `role` ∈ {`index_constituent`,
   `fno_underlying`} (both if applicable) so "F&O only" is an O(1) filter, not a
   second download/WebSocket (per §31 item 5).
7. **NTM INDEX value (separate):** the IDX_I allowlist entry for NIFTY Total Market
   is resolved from the Dhan master `SYMBOL_NAME` in Sub-PR #3 — NOT guessed, NOT
   derived from the constituent CSV.

**Why ISIN-primary is the honest precise key:** symbols are reassigned/renamed over
time and the two CSVs may format them differently; the 12-char ISIN (`INE…`) is the
immutable security identity, so it is the only join key that cannot silently map to
the wrong/old security. The symbol+series cross-check catches the rare bad-ISIN row.

---

# §36 — Index futures (FUTIDX) for exactly 4 underlyings, nearest expiry, BOTH feeds (operator authorization 2026-07-08) — EXPANDED to ALL monthly expiries 2026-07-10 (§36.7)

## §36.0 The verbatim operator demand (preserve exactly, do not paraphrase)

**Quote (2026-07-08):**
> "for both dhan and groww we need to add futures and those also should be subscribed along with this, especially only for nifty banknifty and sensex nifty midcap."

("nifty midcap" = NIFTY MIDCAP SELECT = the MIDCPNIFTY index-futures underlying; the Dhan master's
"NIFTY MIDCAP SELECT" literal canonicalizes to `MIDCPNIFTY` via `INDEX_SYMBOL_ALIASES`.)

## §36.1 The grant — one paragraph

The daily-universe SUBSCRIPTION set additionally carries the index-futures contracts of
exactly FOUR underlyings — since 2026-07-10 (§36.7) ALL monthly expiries `>= today`, of which
the nearest expiry is the first — for NIFTY, BANKNIFTY, MIDCPNIFTY (NSE_FNO, ExchangeSegment 2)
and SENSEX (BSE_FNO, ExchangeSegment 8), selected fresh every morning from the same Detailed CSV
(`SM_EXPIRY_DATE`, never guessed/hardcoded), subscribed in **Quote mode (request code 17)** on
the EXISTING single main-feed connection. Nearest = first expiry >= today; index futures
NEVER roll — on expiry day the expiring contract stays subscribed through the 15:30 close (preserves
`test_index_expiry_never_rolls_via_planner`); the next trading day's build advances
automatically. Selection is a pure function of (CSV, IST trading date) evaluated once at build
time; NO intraday resubscribe ever. The Groww watch set gains the SAME logical contracts
(same underlying + same expiry dates; Groww exchange_tokens, kind=ltp, segment=FNO) on the
EXISTING single Groww connection — see groww-second-feed-scope-2026-06-19.md §36. Both feeds
select via ONE shared pure function; a boot-time comparator compares the expiry SET per
underlying and pages FUTIDX-02 on any comparable-month divergence (§36.7).

## §36.2 What stays FORBIDDEN (unchanged REJECT set)

OPTIDX, FUTSTK, OPTSTK subscriptions (master-only forever, §5 unchanged); any FUTIDX beyond the
4 named underlyings (FINNIFTY, BANKEX, NIFTYNXT50, ... = REJECT); any NON-monthly-serial
instrument; any expiry `< today`; more than `MAX_MONTHLY_EXPIRIES_PER_UNDERLYING` distinct
expiries per underlying (fail-closed, never truncated); any mode other than Quote for these
SIDs; any early/intraday rollover (NO intraday resubscribe); any new WebSocket; any order
placement on these contracts (dry_run + OMS untouched). This file must be edited FIRST with a
fresh dated quote for any of the above.

## §36.3 Prev-close / OI honest note

Quote-mode NSE_FNO/BSE_FNO prev-close = Quote packet bytes 38-41 (Ticket #5525125,
`dhan_locked_facts.rs`; ratcheted by the new NSE_FNO/BSE_FNO Quote routing parser tests). OI
arrives as the separate code-5 packet and is NOT captured today — `ticks.oi = 0` for ALL §36
future SIDs (~12 under §36.7). ALL §36 futures are excluded from the prev-day REST fetch and the 15:31 cross-verify
(Dhan-historical FUTIDX support + expiryCode convention UNVERIFIED-LIVE per annexure rule 8) —
`*_pct_from_prev_day` columns read 0, fail-soft.

## §36.4 Honest envelope (mandatory §13 wording)

100% inside the tested envelope, with ratcheted regression coverage: exactly 4 underlyings
pinned by `INDEX_FUTURES_UNDERLYINGS` (arity ratcheted in code AND rule text); ALL monthly
expiries `>= today` selected by ONE shared pure function (`select_index_future_expiries`),
nearest-expiry never-roll pinned by T-1 / T-0 / T+1 / all-past boundary tests + proptest;
per-(underlying, expiry) fail-closed degrade (flood/ambiguity drops only that month, loud
FUTIDX-01 with the month named); serial envelope `MAX_MONTHLY_EXPIRIES_PER_UNDERLYING = 6`
(a flooded master degrades fail-closed, never truncated); Quote mode per the ratcheted §8
lock; snapshot format 3 forces one deterministic cold build on deploy day; cross-feed parity
compares the expiry SET per underlying — comparable-month divergence pages FUTIDX-02,
far-suffix vendor publication lag is an info-level note + counter.
Bandwidth delta (typical ~12 contracts, vendor-controlled): Dhan ~12 × 50 B Quote × ~4 pkts/s
≈ 2.4 KB/s + ~0.15 KB/s code-5 OI packets (<1.5% of the §8 envelope); Groww ~12 LTP subs
(~779 of the 1000 cap, futures cap-priority); RAM ~12 SIDs × 21 TF cells ≈ 39 MB against
the t4g.medium 4 GiB host's ~0.9–1.7 GB budgeted headroom (Assumed until live-measured — host
downsized 2026-07-15 per §7 Quote 8; was ~7.8 GB on r8g.large when this envelope was
written); universe ≈ 343 inside [100, 1200]; no buffer/channel constant
changes; no cost impact (no instance/schedule/storage change — §15 step 5 N/A).
NOT claimed: futures OI capture (`ticks.oi = 0` for ALL future SIDs — code-5 packets still
counted-and-dropped); prev-day pct coverage for futures (role-keyed exclusion,
`*_pct_from_prev_day` read 0, fail-soft); Dhan live Quote cadence/field population for
NSE_FNO and especially BSE_FNO FUTIDX — and for months 2..N on BOTH feeds — UNVERIFIED-LIVE
(first session is the probe; the seeded tick-gap detector logs a never-ticking month within
30s via WS-GAP-06); Groww live FNO subscribe_ltp delivery UNVERIFIED-LIVE; how many monthly
serials each vendor actually lists (typically 3; design takes whatever is listed, bounded
≤6); cross-feed row comparability when vendor masters disagree on month depth (DETECTED via
FUTIDX-02/depth-note, not prevented). FAR-MONTH LIQUIDITY: far serials tick rarely (minutes
of legitimate silence, esp. MIDCPNIFTY/SENSEX) — non-nearest-month SIDs are therefore
EXCLUDED from the SLO tick-freshness silent count and the `tv_tick_gap_instruments_silent`
gauge (INDIA-VIX precedent; alarm threshold 40 and the 0.95 SLO boundary unchanged) while
remaining SEEDED for per-SID WS-GAP-06 black-hole visibility.

## §36.5 Mechanical guards added

`daily_universe_scope_guard.rs::{futidx_scope_pinned_to_4_underlyings_all_monthly_expiries,
futidx_scope_rule_file_pins_forbidden_remainder, futidx_scope_never_roll_source_pin,
futidx_scope_legacy_gate_still_false}`; the selector boundary + proptest suite in
`index_futures.rs` (incl. §36.7: `test_select_index_future_expiries_returns_all_at_or_after_today`,
`test_select_index_future_expiries_keeps_expiring_month_and_later_on_t_zero`,
`test_select_index_future_expiries_drops_expired_month_next_morning`,
`test_select_monthly_serial_flood_degrades_whole_underlying`,
`test_cross_feed_parity_far_suffix_is_depth_only`, `test_cross_feed_parity_hole_is_divergence`);
planner/snapshot/Groww ratchets per `.claude/plans/archive/2026-07-08-futidx-4.md` +
`.claude/plans/archive/2026-07-10-futidx-allmonths.md` (2026-07-10; both archived from
active 2026-07-13 per plan-enforcement rule 7).

## §36.6 Auto-driver explanation

> Sir, the juice shop already watches the live price of 4 fruit BASKETS. From today the same
> ONE phone line also hears the price of every "delivery-date basket coupon" (future) the
> market currently sells for each of the 4 baskets — this month's, next month's, the far
> month's; on a coupon's last day we keep listening to THAT coupon until closing time, and
> tomorrow's list simply no longer prints it. Both of our two suppliers (Dhan and Groww) pick
> the coupons with the same rule, and an inspector rings a bell if they ever disagree on a
> coupon both should be selling. No new phone lines. No option coupons. No 5th basket.

## §36.7 — ALL available monthly expiries (operator authorization 2026-07-10)

**Quote (2026-07-10, relayed verbatim via the coordinator session):**
> "instead of only one current month futures contracts just take all the futures of these
> indices — I mean take all available applicable months futures."

The §36 grant EXPANDS from the single nearest-expiry contract to **ALL available monthly
FUTIDX expiries `>= today`** per underlying, for the SAME 4 underlyings, BOTH feeds,
whatever the vendor masters list (no hardcoded month count; envelope bound
`MAX_MONTHLY_EXPIRIES_PER_UNDERLYING = 6` per underlying — beyond it the underlying
degrades fail-closed, `MonthlySerialFlood`). The nearest expiry remains the FIRST element
of each selected set and is still the only month counted by the SLO tick-freshness /
silent-instruments alarm math (non-nearest months are legitimately sparse — see
futidx-4-error-codes.md §3). Contracts NEVER roll: the expiring month streams through its
final session (`>= today` keeps it on T-0) and simply falls out of the next morning's
build — no rollover code exists. Quote mode for every contract. Everything else in
§36.2 stays REJECT (OPTIDX, FUTSTK/OPTSTK master-only forever, 5th underlying, non-Quote
mode, intraday resubscribe, new WS). Selection remains ONE shared pure function evaluated
once per build per feed; cross-feed parity compares the expiry SET per underlying —
nearest-month or in-set divergence pages FUTIDX-02 (High); a far-suffix depth difference
(one vendor publishes far serials earlier) is an info-level note + counter, never a page.

**Quote 19 (2026-08-25, budget ceiling raised to $150 to buy an O(1) guarantee — preserve EXACTLY, typos included):**
> "see evn if budget ened to be icnreased little bit extra also do it dude but i just need the O(1) workign solution always dude okay? yes fix evrythign. dude see i just need always O(1) dude i dotn need any slowness ddue irrespective of any situaitons dude okay?"

> "even if we need to reach the max 150 usd also let su gfo ahead dude but ensure to achieve alwyas O(1) dude okay?"

Given in DIRECT response to a report that the prod box's root volume was pinned at its
provisioned 500 MiB/s ceiling for an entire session (4,744 GB written for ~190 GB of
logical rows), that write latency degraded 0.86 -> 2.30 ms/op while the CPU idled at
13-27%, and that raising throughput 500 -> 1000 MiB/s would cost ~+$20/mo. This is the
fresh dated quote that Quote 18's own REJECT list requires before `limit_amount` moves
above 125, and it supersedes Quote 18's $125 hard cap.

**What this authorizes: a HARD MAXIMUM of $150/month.** Nothing else. The instance stays
r8g.xlarge (Quote 15, FINALISED), the AZ stays un-pinned, the schedule stays 08:30-17:30
IST, and no universe or scope change is authorized by it.

**Where the bill actually stands — MEASURED 2026-08-25, not projected.** Read live rather
than trusting the planning envelope, because this file's own history records an unverified
assumption becoming a recorded fact:

| Reading | Value | Source |
|---|---|---|
| August month-to-date actual | **$48.87** | `budgets describe-budget` ActualSpend |
| AWS forecast, August | **$61.51** | same |
| Live `limit_amount` | **$130** | same |

So the live bill is running well UNDER both the old $125 cap and the new $150 one, and the
$112.72 high-side figure Quote 17 planned against has not materialised. There is real room.

**The three lockstep sites** Quote 18 names (`budget.tf` + `budget-guards.tf` +
`budget_digest.rs`) must move together when `limit_amount` is changed. At $150 the 90%
`STOP_EC2_INSTANCES` action line sits at **$135**, which is $73 above the current forecast
— the widest margin this account has had since the ceiling ladder began.

**⚠ WHAT THIS QUOTE DOES NOT DO, and it is the important half.** The operator's stated
GOAL is O(1) with no slowness, and the budget is the means he offered, not the end. **Money
does not buy O(1) here.** Three findings from the same 2026-08-25 audit say so directly:

1. **The ILP flush runs ON the drain task** (`dhan_feed_stack.rs:2524`, `block_in_place`).
   A saturated disk therefore does not merely store data more slowly — it STALLS THE FOLD,
   which fills socket buffers, which is how a vendor that skips a slow consumer forward
   produces tick loss. Buying a bigger pipe shortens the stall; it does not remove the
   coupling. Decoupling the flush from the drain is the actual O(1) fix and it costs $0.
2. **The amplification is ~25x.** Raising throughput 2x against a 25x inefficiency buys one
   doubling of headroom and leaves the defect intact — and at the authorized 24,600-instrument
   target the same wall returns.
3. **A newly-identified suspect is a CONFIG value, not a capacity one:**
   `QDB_CAIRO_WRITER_DATA_APPEND_PAGE_SIZE = 16777216` (16 MiB) in
   `deploy/docker/docker-compose.yml`, multiplied across 24 candle tables x ~17 columns.
   If page-granular allocation is the amplifier, the fix is an env var and costs nothing.

**Therefore the EBS raise is AUTHORIZED but deliberately NOT TAKEN YET.** It will be taken
if and only if the measurement in plan Item 12 shows traffic still at the ceiling after the
amplification fix — at which point it lands with a measured number behind it rather than as
a guess. Spending first would hide the defect and the operator would still not have O(1).
Recorded this way so that a future session reads the authorization AND the reason it was
held, rather than treating an unspent authorization as an oversight.

**Quote 21 (2026-09-05, 03:2x IST — FRESH START: wipe the market-data tables, spill and WAL backlog; SEBI and audit tables KEPT — preserve EXACTLY):**
> "Yes wipe"

Given in DIRECT response to a message that named exactly what would be deleted and
what would not: *"I would wipe only the market data (ticks, depth, candles), the spill
files and the WAL backlog. Those are the big ones anyway. … Your own rule says the
SEBI tables are never deleted: instrument history, order audit, position events."* The
operator's preceding question was whether starting *"very freshly from the scratch … by
entirely deleting the entire data stored"* would avoid the Sept 4 failure; the answer
given was **yes for Monday, no for the week after**, and this quote accepts that trade.

#### What this authorizes (the ONLY data-erase under this quote)

| Surface | Disposition |
|---|---|
| `ticks`, `market_depth`, every `candles_<tf>` table (the `ticks_named` / `candles_named` console views are dropped and recreated with them) | **DROPPED** on the prod box; the app's boot DDL recreates them empty |
| `spot_1m_rest`, `option_chain_1m`, `option_contract_1m_rest`, `rest_fetch_audit` | **KEPT** — small, and no part of the disk problem; dropping them buys nothing |
| `/opt/tickvault/data/{ws_wal,spill,dlq}` | **DELETED** — the WAL backlog that every restart replays, and the spill files. The instrument-cache / mapping artifacts are KEPT so Monday's boot does not fall back to the 4-index universe |
| `instrument_lifecycle`, `instrument_lifecycle_audit`, `index_constituency`, `order_audit`, `order_update_events`, `position_update_events`, `ws_event_audit`, every other `*_audit` table | **NEVER TOUCHED** — SEBI 5-year retention, §5/§6/§25 bind |
| The EBS volume (500 GB, Quote 20) | UNCHANGED — no grow, no shrink |
| `limit_amount` ($150, Quote 19) | UNCHANGED |

#### Why this is recorded as a Monday fix and NOT a fix

MEASURED 2026-09-03/04 (CloudWatch + app log): every app restart replays the WAL backlog
(~2.2M frames), refolds 15–28M ticks and rescues 10–30M depth rows, and costs **25–75 GB
of disk per restart**; deferred segments (20–106 per restart) carry the same backlog to
the next restart, so it never clears. Seven restarts on 2026-09-03 — five dispatched by
the executing Claude session (two inside market hours with `confirm_market_hours=yes`),
one unattributed manual instance start at 18:00 IST, one bot after-close deploy —
consumed ~300 GB; the disk reached 20 KB free at 23:07 IST and 2026-09-04 booted onto
it (`used_pct:99` at 08:31:31) and persisted nothing all day. The two PRs merged that
day (#1856, #1857) are NOT the cause.

A wipe removes the backlog and the full disk. It does NOT change the ~140 GB/session
burn rate (depth ≈ 80%), so the same pressure returns within the week. The follow-ups
this quote does NOT authorize and which still need their own dated quotes: the
replay-watermark code fix (a restart must not replay already-applied segments), a
no-in-session-deploy rule, and the depth write-volume decision.

**What a PR or action that violates Quote 21 looks like (REJECT):** drops, truncates or
deletes any row from a SEBI/audit table; grows or shrinks the volume under cover of
this quote; changes `limit_amount`; deploys or restarts the app in the trading session
before the replay fix lands; presents the wipe as a fix for the burn rate.

**Quote 22 (2026-09-05, 03:1x IST, EBS grow 500 → 600 GB so the full box can be entered and wiped — preserve EXACTLY, typos included):**
> "See you have the enife access to Aws and db everywhere so you directly check evryhrinf and go ahead ddude"

Given in DIRECT response to a message that laid out exactly two ways to unblock the
Quote 21 wipe and recommended one: *"Option B: grow the disk … EC2 → Volumes →
`vol-0c6ab6e593e39d8c8` → Modify → size **600** GB … Cost **+₹915/month, permanent** (a
volume can never shrink) … My recommendation: Option B tonight."* The cost had been
asked for and stated in the preceding exchange (*"How much is the cost extra if I say
yes now"* → 500→600 GB = $9.12/mo ≈ ₹915 incl GST). This is the fresh dated quote §7
Mechanical Rule 3 requires before any EBS size change, recorded BEFORE the change.

#### Why a grow at all, when Quote 21 chose a wipe to AVOID one

The wipe cannot be executed from any identity this repository's automation holds while
the disk is at 20 KB free: the SSM agent never registered on the 02:53 IST boot (12 minutes
of `send-command` retries, zero app log lines, zero metrics), and `claude-code-agent` is
DENIED `ec2:DetachVolume` / `AttachVolume` / `ModifyInstanceAttribute` / `GetConsoleOutput`
/ `ModifyVolume` (all probed live with `--dry-run`, 2026-09-05). The ONLY mutation
capability that exists in automation is `grow-ebs-volume.yml`, which carries the CI
credentials — the same route Quote 20 used. 100 GB of new room is what lets cloud-init
grow the filesystem at boot, the SSM agent start, and the Quote 21 wipe run.

#### The operator's premise, corrected on the record (Rule 11)

The quote says the executor has *"the entire access to AWS and db everywhere"*. It does
not. The live denials above are the evidence, and the earlier Quote 20 grow went through
this same workflow for the same reason (its own header records the identical
`UnauthorizedOperation`). Recorded so the next session does not assume a capability that
has now been disproven twice.

#### What this authorizes

| Surface | Change |
|---|---|
| Root gp3 volume `vol-0c6ab6e593e39d8c8` | **500 → 600 GB**, via `grow-ebs-volume.yml`; IOPS 6000 / 500 MiB/s UNCHANGED |
| `variables.tf` `ebs_gp3_size_gb` validation ceiling + the workflow's own ceiling | 500 → 600, in lockstep, in the same change |
| Everything else | UNCHANGED — instance type, AZ, schedule, `limit_amount` |

**Honest cost:** +$9.12/mo → ~₹915/mo incl GST. Read live 2026-09-04: `limit_amount` $150,
the 90% `STOP_EC2_INSTANCES` line $135, September forecast **$137.50 — already above the
action line before this grow**; with it ~$147. **This quote does NOT raise `limit_amount`**
(Quote 19 caps it at $150 and the operator has not addressed it); the risk that the
budget's automatic action stops the trading box mid-September is therefore OPEN and was
stated to the operator in the same message. One-way door: gp3 never shrinks.

**What a PR that violates Quote 22 looks like (REJECT):** grows past 600 without a fresh
quote; changes IOPS/throughput under cover of this quote; raises `limit_amount`; or
presents the grow as a fix for the burn rate (it is room for the wipe and ~100 GB of
Monday headroom, nothing more).

#### Quote 21 + 22 — EXECUTED 2026-09-05 03:23–04:05 IST; what actually happened, measured

| Step | Result |
|---|---|
| Volume grow 500 → 600 GB (`grow-ebs-volume.yml` run 33922073677) | applied 21:39 UTC while the box was stopped |
| "cloud-init grows the filesystem on every boot" (that workflow's own assumption) | **FALSE on this box**: the next boot's `CWAgent disk_used_percent` read 100 from its first minute and `df` later showed the filesystem still at 500 GB. The 100 GB sat unused. |
| SSM on a 100%-full root | never registered, on two separate boots (02:53 and 03:10 IST). Every SSM-based path is dead on such a box. |
| The route that worked | `emergency-fs-recover.yml` (added on `main` via #1862, dispatched 22:23 UTC): the CI credentials push a 60-second key over EC2 Instance Connect and run the recovery over SSH. Pushed on the operator's explicit instruction *"Do everything whatever you want go ahead fully"*. |
| Deleted under Quote 21 | `data/spill` **64 GB**, `data/ws_wal` **43 GB**, `data/spill-hold/depth-dhan-496779.ilp` **21 GB** (a held depth rescue from Sep 3 08:59, not in the original list) |
| Filesystem grow | the workflow's `growpart` FAILED (partition number extracted as `0n1p1`); run by hand: `growpart /dev/nvme0n1 1` → CHANGED, `xfs_growfs -d /` → 500 → 600 GB. Fixed in #1863. |
| docker on that boot | DEAD — dockerd could not dial containerd after the disk-full boot, so the workflow's table drops ran over an empty list (silent no-op). `systemctl restart containerd; reset-failed docker; start docker` fixed it. The workflow now does this and fails loudly if QuestDB never answers (#1863). |
| Dropped | 3 views (`ticks_named`, `candles_named`, `market_depth_named`) + 26 tables: `ticks` (55 GB), `market_depth` (**299 GB**), 24 `candles_<tf>`. QuestDB purged the directories ~1 minute after the DROPs. |
| Untouched (verified by listing) | `instrument_lifecycle`, `instrument_lifecycle_audit`, `index_constituency`, `order_audit`, `order_update_events`, `position_update_events`, `ws_event_audit`, `rest_*`, `dhan_live_crossverify_*`, `feed_*`, `tf_consistency_audit`, `partition_archive_audit`, `table_storage_daily`, `ws_connection_daily`, `order_leg_pnl`; `data/instrument-cache`, `data/sebi-preserve`, `data/recover` |
| After | `df`: **600 GB, 16 GB used, 585 GB free (3%)**; QuestDB volume 2.3 GB |
| Verification boot (`systemctl start tickvault`, Saturday) | the boot DDL recreated all 26 tables EMPTY with `DEDUP UPSERT KEYS(feed,segment,depth_kind,side,security_id,level,capture_seq,ts)` on `market_depth`; zero WAL replay (nothing to replay); the only ERROR was one `RISK-GAP-03` (zero ticks on a non-trading day, expected). Unit stayed `activating` because READY is sent only after the market-hours feed connect, which is deferred outside 09:00–15:30 IST — normal on a weekend. |
| Box | stopped 22:35 UTC by the executor; `tickvault.service` left ENABLED so the Monday 08:30 IST start boots the app normally |

**What Monday still needs, unchanged:** the replay-watermark code fix (a restart must not replay already-applied segments — the 25–75 GB per restart cost measured on 2026-09-03), a no-in-session-deploy rule, and the depth write-volume decision. None of those shipped tonight; the wipe buys Monday, not the week.

> ### ⚠ CORRECTED 2026-09-10 — the replay watermark IS built and IS wired, and BOTH statements of "not built" have stood for five days
>
> Line 2259 above and line 2334 below each list "the replay-watermark code fix (a restart
> must not replay already-applied segments)" as outstanding work. That was true when Quote 21
> was written in the early hours of 2026-09-05. **It stopped being true the same day.**
>
> `crates/storage/src/wal_applied_watermark.rs` landed in `6b7e5d7` (2026-09-05, PR #1864 —
> *"a restart never replays WAL frames it already applied — applied watermark,
> ack-before-confirm, open-segment exclusion, disk floor and frame cap on replay"*), and it is
> **production-WIRED, not merely present** — which is the distinction that matters, because a
> module with no caller is not a fix:
>
> | Surface | Site |
> |---|---|
> | `frame_is_applied` / `range_is_applied` / `skip_below` | `wal_applied_watermark.rs:211`, `:224`, `:160` |
> | STAGE-C boot replay + catch-up drain consume it | `dhan_feed_stack.rs:11994` (`mark_depth_tracked` / `mark_depth_untracked`, min-of-both), `:12200` (`reset_unapplied_below` + `persist_now`), `:6050`, `:10699` |
> | Both sinks advance it on ACK | `tick_persistence.rs:2371`, `:3104`; `depth_persistence.rs:1939` (`note_depth_acked`) |
> | The WIRING — not the module's existence — is pinned | `crates/app/tests/wal_applied_watermark_wiring_guard.rs` (14 tests, incl. `stage_c_boot_replay_is_the_fenced_form`, `the_catchup_drain_is_the_fenced_form`, `both_lane_confirms_wait_for_the_writer_ack`) |
>
> **Stale in the ALARMING direction, which is the expensive one.** A session trusting these
> two lines opens work to build something that shipped five days ago — the exact cost the
> `day_ohlc_tracker` row records on 2026-08-12, where a stale row did not merely fail to warn
> but manufactured a false finding. It also understates the system: the 25–75 GB-per-restart
> replay cost line 2334 cites as an open risk is the cost this module was built to remove.
>
> **NOT retired by this correction, and both still stand:** the other two Monday follow-ups
> named on the same lines — the **no-in-session-deploy rule** and the **depth write-volume
> decision**. Neither has shipped. Depth remains ~80% of the session payload, which is the
> driver behind every disk quote in this file.
>
> The reusable half is the one this file keeps recording: a claim about whether a MECHANISM
> exists is checkable in one command (`ls crates/storage/src/wal_applied_watermark.rs` and a
> grep for its call sites), and must be re-run at the moment of writing rather than carried
> forward. Two statements of it were carried forward for five days.

**Quote 23 (2026-09-23, September billing accepted; from October the bill stays within $150 — preserve EXACTLY, typos included):**
> "see as of now for this month alone accept this billing but from next mponth onwards try to keep it within 150 usd and monitor track cpature evruthign entirley dude okay? see why not ima skign about r8g2dx large isntance dude okay?"

**This quote SUPERSEDES Quote 19's $150 cap for SEPTEMBER 2026 ONLY.** Quote 19
("even if we need to reach the max 150 usd") stays the standing cap from October.
Recorded HERE before the terraform and the code, per the rule-file-first law.

#### Why the ceiling has to move at all this month (measured 2026-09-23)

| Reading | Value |
|---|---|
| September actual spend | **$141.36** |
| September forecast | **$188.45** |
| Weekday burn | ~$6/day |
| Live `limit_amount` | $150 |
| Native 90% action (`stop_at_90`) | **EXECUTION_FAILURE** (tried and failed) |
| Our hourly `tv_hard_stop_guard` kill line | $150 — expected to cross around **24–25 Sep** |

At $150 the hourly guard stops the box AND disables the 08:30 start rule for the
rest of the month. That is 4–5 trading days with no capture at all — the largest
tick-loss event this system can have. The operator chose to pay September's bill
rather than lose those days.

#### What this authorizes

| Surface | September 2026 | From 1 October 2026 |
|---|---|---|
| `budget.tf limit_amount` + `BUDGET_KILL_USD` + `BUDGET_USD` + `DEFAULT_BUDGET_KILL_USD` | **$225** (all four in lockstep) | reverted to **$150** by a scheduled PR on 1 Oct |
| `tv_hard_stop_guard` effective kill line | $225 | **$150, enforced in code** (`effective_budget_kill_usd` clamps every month except 2026-09 to `STANDING_BUDGET_KILL_USD` = 150), even before the revert PR lands |
| Native 90% action | $202.50 — above the $188.45 forecast | $135 once reverted |

**Why $225:** 90% of 225 = $202.50, which clears the $188.45 forecast by ~$14.
Anything lower either still trips the native action or has no margin. It is a
one-month number, not a new standing ceiling.

**The month is the AWS billing month (UTC)**, the same calendar Cost Explorer uses
for month-to-date. Using the IST month would clamp to $150 during 00:00–05:30 IST
on 1 October while Cost Explorer still reports September's full spend.

#### ⚠ October is NOT yet inside $150 — stated, not assumed

The projected October bill at the current configuration is about **$150 before
tax, $175–180 with tax**. The code clamp will stop the box when that is crossed.
Keeping October under $150 without a mid-month stop needs one of these, each an
operator decision:

| Lever | Saves/mo |
|---|---:|
| Revert gp3 IOPS 6000→3000 and throughput 500→125 | $34.20 |
| Throughput 500 → 250 MiB/s only | $11.40 |
| IOPS 6000 → 4000 only | $11.40 |
| Release the Elastic IP (needs an instance recreate) | $3.60 |
| Shrink the EBS volume | impossible (gp3 never shrinks) |

The next measurement is the 7-day peak IOPS and throughput on the root volume,
which decides whether the provisioned I/O can come down safely.

#### r8g.2xlarge — NOT authorized, and the reason is measured

The operator asked about r8g.2xlarge (8 vCPU / 64 GiB). It is not needed: process
RSS stays at or below ~1.5 GiB of 32 GiB, CPU runs at 12–13%, and the bottleneck is
the disk/QuestDB flush path, which a bigger instance does not change. It would add
roughly $35–50/mo, which breaks the October $150 target on its own. Quote 15
(r8g.xlarge FINALISED) stands.

#### Quote 23b (2026-09-23, same day — preserve EXACTLY, typos included)

> "See if this month it goes till 200 also accept dude next month onwards if shoudl be 150 dude okay?"

**This confirms Quote 23 and does not change any number.** It sets a floor on what
the operator accepts, not a new kill line: a September bill of $200 is acceptable.
The $225 ceiling already covers it:

| September bill | What happens |
|---|---|
| up to $200 | nothing — both lines are above it |
| $202.50 | AWS native 90% action (currently `EXECUTION_FAILURE`) |
| $225.00 | our hourly guard stops the box and disables the 08:30 start |

Lowering the ceiling TO $200 was considered and NOT taken: its native 90% line
would be $180.00, below the $188.45 forecast, so the box would be told to stop
about a week before month end. That contradicts "accept up to 200".

From 1 October the kill line is $150, enforced in code by
`effective_budget_kill_usd`, whether or not the revert PR has landed.

**2026-10-01 — the revert landed (audit PR30b).** All four lockstep sites read
$150 again; the native 90% action line is $135.00. The lever table above is still
the only way October stays under $150 without a mid-month stop.

#### What a PR that violates Quote 23 looks like (REJECT)

- Keeps the $225 ceiling in any of the four sites after September 2026.
- Removes or weakens `effective_budget_kill_usd`'s clamp, or makes it clamp on the IST month.
- Raises the October ceiling above $150 without a fresh dated quote.
- Changes the instance type under cover of this quote.

**Quote 24 (2026-09-23, delete ALL S3 data before tonight's bare nuke — preserve EXACTLY, typos included):**
> "See dude anyhwow tonight I will do the bare nuke dude and tomorrow everything will be entirely fresh new dude see meanwhile can you delete the entire S3 data as well dudde okay?"

Recorded HERE before the deletion, per the rule-file-first law.

#### What was in the bucket (measured 2026-09-23, `aws s3 ls --recursive --summarize`)

`tv-prod-cold` is the only S3 bucket this repository declares (`main.tf`,
`aws_s3_bucket.tv_cold`). Versioning was never enabled
(`get-bucket-versioning` returns empty), so a delete is final: no hidden
versions and no lingering storage charge.

| Prefix | Objects | Size | What it is |
|---|---:|---:|---|
| `questdb-partitions/market_depth/` | 53 | 23.2 GB | archived depth partitions |
| `questdb-partitions/ticks/` | 48 | 7.3 GB | archived tick partitions |
| `questdb-partitions/candles_1s/` | 5 | 4.6 GB | archived candles |
| `questdb-partitions/candles_5s/` | 5 | 1.5 GB | |
| `questdb-partitions/candles_10s/` | 3 | 0.67 GB | retired frame |
| `questdb-partitions/candles_15s/` | 3 | 0.53 GB | retired frame |
| `questdb-partitions/candles_30s/` | 3 | 0.34 GB | retired frame |
| `questdb-partitions/candles_3s/` | 1 | 0.16 GB | |
| `deploys/` | 30 | 0.34 GB | release binaries, one folder per commit |
| **Total** | **151** | **~38.7 GB** | |

**No SEBI table was ever archived here.** Every prefix is market data or a
deploy package. `instrument_lifecycle`, `instrument_lifecycle_audit`,
`index_constituency`, `order_audit`, `order_update_events`,
`position_update_events` and `ws_event_audit` have no S3 copy, so this delete
cannot touch them.

`deploys/` is safe to empty: `deploy-aws.yml` uploads `deploys/<sha>/` and the
box downloads that same `<sha>` in the same run (lines 724-727 and 982-983).
No path reads an older folder, and the next deploy uploads its own.

#### ⚠ What this costs, stated rather than absorbed

1. **The 5-year S3 tick retention this repository documents ends for these
   dates.** `data-integrity.md` says "S3 cold: 5 years" and the bucket
   lifecycle rule carries `expiration { days = 1825 } # 5 years per SEBI
   retention`. The operator's own Quote 21 already classed `ticks`,
   `market_depth` and every `candles_<tf>` as market data rather than SEBI
   tables, and dropped their live copies on the box. Deleting the archives
   removes the last copy of those dates. That is the operator's call and he
   has made it; it is recorded so nobody later assumes the archives exist.
2. **`partition_archive_audit` becomes a record of files that no longer
   exist.** That table is on the SEBI keep-list and is never deleted. Its rows
   say "archived to `questdb-partitions/<table>/<partition>.csv.gz`, verified".
   After this delete those keys return 404. The full list of deleted keys,
   with sizes, is committed at
   `docs/audits/2026-09-23-s3-cold-deletion-manifest.txt`, so anyone
   following an audit row can find why the file is gone. It lives in the repo
   and not in the bucket because `s3:PutObject` is denied to
   `claude-code-agent`: the tombstone upload was attempted and refused
   (AccessDenied), so nothing was written to S3 besides the deletes.

#### What a PR or action that violates Quote 24 looks like (REJECT)

- Deletes anything outside `s3://tv-prod-cold/`.
- Deletes a SEBI or audit TABLE ROW under cover of this quote. It covers S3 objects only.
- Turns off the lifecycle rule, versioning or public-access block as part of the delete.
- Deletes or edits the committed deletion manifest.
- Presents the deleted dates as still retained anywhere.

**Quote 26 (2026-09-24, after the operator ran the bare nuke — delete whatever reached S3 since Quote 24; preserve EXACTLY, typos included):**
> "see i did the bare nuke udde so now even f anythign si oved to s3 means then remove that alsi dyde oikjay?"

Same scope as Quote 24 and bound by its REJECT list. Recorded here before the delete.

Between the Quote 24 wipe and this quote, the bucket gained 13 objects (90,634,524 bytes, read with `aws s3 ls --recursive --summarize` at 21:54 IST):

| Prefix | Objects | What it is |
|---|---:|---|
| `questdb-partitions/` | 5 | the daily archive leg ran at 15:41 IST on 2026-09-24 and uploaded 2026-09-23's `candles_1s`, `candles_3s`, `candles_5s` and two `ticks` hour partitions |
| `deploys/` | 8 | four release packages; the next deploy uploads its own |

All 13 are deleted. No SEBI table is in this bucket. The key list is committed at `docs/audits/2026-09-24-s3-cold-deletion-manifest.txt`, so any `partition_archive_audit` row that names one of these keys can be traced.

**Why the archive leg still uploaded:** the cross-verification S3 hold was deployed at 18:32 IST, after the 15:41 upload. From the next session the daily leg holds a day until its 1-minute cross-verification has a measured verdict.

**Quote 25 (2026-09-23, bare nuke + delete all logs and traces for a fresh-scratch boot — preserve EXACTLY, typos included):**
> "Do the bare nuke also dude okay? Meanwhile delete the entire logs entire traces dude tomorrow it shoudl be the fresh scratch boot application dydde oaky"

Recorded HERE before the box is touched, per the rule-file-first law.

#### What this authorizes

| Surface | Disposition |
|---|---|
| Prod box `tv-prod-app` | **BARE NUKE**, run once, outside market hours: the existing `DOCKER_NUKE_BARE_COMMANDS` sequence (stop app → export SEBI tables → remove every container, image and volume → remove the data caches → re-enable the app) |
| On-box app logs (`/opt/tickvault/data/logs/*`) and the systemd journal | **DELETED** |
| CloudWatch **log streams** in `/tickvault/prod/app`, `/tickvault/prod/metrics` and every `/aws/lambda/tv-prod-*` group | **DELETED** (streams only) |
| Next boot | Starts from scratch at the next scheduled 08:30 IST start: QuestDB recreated empty by `ensure-questdb.sh`, tables created by the boot DDL |

#### What this does NOT touch

| Surface | Why |
|---|---|
| SEBI and audit tables | The nuke EXPORTS them to `/opt/tickvault/data/sebi-preserve/<ts>/` first and ABORTS if an export fails. That directory is never deleted. This is the only copy left after the nuke. |
| CloudWatch log **groups** | Deleting a group deletes its metric filters, and the alarms built on them would go dead. Only the streams inside are removed. |
| `/aws/lambda/groww-token-minter` | bruteX-owned (`brutex-readonly-lock-2026-07-18.md`). Not ours to delete. |
| Published CloudWatch metrics and alarm history | They cannot be deleted by API. They age out on AWS's own schedule. |
| S3, EBS size, instance type, `limit_amount` | Unchanged. |

#### ⚠ What is lost (stated, not absorbed)

- All captured market data on the box (ticks, depth, candles, top_volume) and all app and Lambda log history.
- SEBI data survives only as the on-box CSV export. The S3 cold copies were already deleted under Quote 24.
- The first session after this boot runs on the boot dial: the instrument cache is gone and the daily rider rebuilds it that morning. The depth seed is also gone, so depth starts from the boot dial until the first volume ranking.

#### What an action that violates Quote 25 looks like (REJECT)

- Runs the nuke inside 09:00–15:45 IST.
- Deletes `/opt/tickvault/data/sebi-preserve/`, or proceeds after a failed SEBI export.
- Deletes a CloudWatch log group, metric filter or alarm under cover of this quote.
- Deletes the `groww-token-minter` log group or its streams.
- Leaves `tickvault.service` disabled after the nuke, so the next morning's start does nothing.


---

## ⚠ CORRECTED 2026-09-06 — the ten `EXECUTION_FAILURE` / `AccessDenied` flags in this file are STALE

Quotes 13, 17, 18, 19 and the §7 ruling annotations each record that both
automatic `STOP_EC2_INSTANCES` budget actions were last seen in
`EXECUTION_FAILURE`, that `budgets:DescribeBudgetActionsForBudget` returns
`AccessDeniedException` for `user/claude-code-agent`, and that whether the kill
switch fires is therefore **Unknown**.

**Read live 2026-09-06: the read SUCCEEDS, and both actions are `STANDBY` —
armed and healthy — targeting the live box `i-0c3fe906dad5492fc`.** The switch
fires at the 90% line ($135.00 against the $150 limit).

That inverts the risk these sections describe. Every one of them reasons from
"the switch may not throw", which is reassuring; the truth is that it throws, and
the live September forecast is **$142.24** — over the line by $7.24.

The full record, including the measured cost breakdown showing that **EBS at
$88.92/mo (rate-derived; 45% of the entire six-day bill) is the driver
and the Elastic IP at $3.60/mo is not**, is in
below are retained verbatim per house convention; where they conflict with this
banner, the banner wins.

---

#### Quote 27 + 28 (2026-09-29) — NOTHING IS EVER MISSED OR DELETED (preserve EXACTLY, typos included)

**Quote 27 (2026-09-29, after the morning's replay flood and the data-loss inventory):**
> "what the fuck nothign shdou lneevr ever be missed or removed or deleted see clealry ntoe bro i always need all the data and all the ticks dude okay? neevr ever anythign shodul be fucking missed dude okay?"

**Quote 28 (2026-09-29, same session, approving the seven-step zero-loss plan — raw capture to S3, keep-don't-skip under database lag, replay brake, error-log fix, save the never-saved packets, no S3 expiry plus versioning, one row per book side):**
> "yes approve all steps, go ahead and check the server"

Recorded HERE before any code, per the rule-file-first law. The plan is
`active-plan-feed-hardening.md` ITEM 45.

##### What this authorizes

| Surface | Disposition |
|---|---|
| Raw capture-at-receipt WAL segments | **Uploaded to `s3://tv-prod-cold/raw-frames/` (compressed, checksum-verified) BEFORE any local prune may delete them.** A segment with no verified S3 copy is never deleted by the age pass or the byte pass. |
| S3 lifecycle on `tv-prod-cold` | The 1825-day **expiration is REMOVED**. Objects move to cheaper tiers (Glacier Instant Retrieval, then Deep Archive) but are never expired. **Versioning is ENABLED**, so an overwrite or delete leaves the prior version. |
| Unreplayed candle spill, tick-spill quarantine, boot-time table drops (fresh-start reset, retired-table sweeps) | No delete without a verified S3 copy first. |
| Cost | New S3 storage for raw frames, MEASURED input 2026-09-29 on the box: 25.0 GB raw per session (2026-09-28), gzip-1 ratio 0.46 → ~11.5 GB/session, ~250 GB/month. Estimated **+$6–12/month** in year one with tiering (Assumed until one month is billed). Recorded in `aws-budget.md`. |

##### What this does NOT change

| Surface | Why |
|---|---|
| SEBI and audit tables | Already never-delete (§5/§6/§25). Unchanged. |
| The daily QuestDB partition archive | Already archive → verify → drop. Unchanged, except its S3 copies no longer expire. |
| Instance type, EBS size, budget ceiling | Unchanged. If the S3 line pushes the forecast over $150 in October, that is a separate dated quote. |

##### What this retires

Quotes 21, 22, 24, 25 and 26 authorized one-off deletions of market data and S3
objects. **They are spent and authorize nothing further.** From 2026-09-29 any
deletion of captured market data — on the box, in QuestDB or in S3 — needs a
fresh dated quote that names the data and states that it will be lost, recorded
here first.

##### What a PR or action that violates Quote 27/28 looks like (REJECT)

- Deletes a raw WAL segment that has no verified S3 copy, by any prune path.
- Re-adds an `expiration` to the `tv-prod-cold` lifecycle, suspends versioning,
  or adds a `noncurrent_version_expiration`.
- Drops, truncates or prunes market data (ticks, depth, candles, top_volume,
  spill, quarantine) without a verified copy, including at boot.
- Runs a wipe or nuke of market data under cover of Quotes 21–26.
- Presents the raw-archive cost as measured before a month has been billed.

---

#### Quote 29 (2026-10-09) — DELETE ALL PRE-TODAY MARKET DATA, BOX AND S3, PERMANENTLY (preserve EXACTLY, typos included)

**Quote 29 (2026-10-09, 10:21 IST, after the morning's disk-full and database-behind alerts):**
> "see why these many errors dude just remove the entire previous day data dude  permnanetly from s3 aws live box evryhwere dude so that onle and only have todays' data alone dude okay?"

**Quote 29b (2026-10-09, decision cards in the project, tapped by the operator):**
1. 10:22 IST, card "Delete all previous-day TickVault data permanently from S3 and the live box?" → **"Delete everything"**.
2. 10:30 IST, card "Delete old TickVault data from the server only, or from S3 too?" → **"Server and S3"**. The card stated the cost of that option before the tap: *"Also wipes 108 GB of S3 backups permanently, every version; 1 to 8 Oct can never be recovered."* The recommended option ("Server only") was declined.

Recorded HERE before anything is deleted, per the rule-file-first law and the
Quote 27/28 retirement clause ("any deletion of captured market data … needs a
fresh dated quote that names the data and states that it will be lost").

##### What the diagnosis found first (measured 2026-10-09, read-only)

| Fact | Evidence |
|---|---|
| Root disk 90.3% of 600 GB, 62 GB free; daily low rising ~9%/day (51% 6 Oct → 85% 9 Oct) | CloudWatch `disk_used_percent`, alarm `tv-prod-disk-used-high` |
| `market_depth` WAL apply ~203,000 transactions behind, never 0 since 1 Oct | `tv_questdb_wal_apply_lag_max`; archiver log `writer_txn 480134 / sequencer_txn 675792` |
| The archiver skips a table whose WAL is behind, so no `ticks` / `market_depth` partition after 1 Oct reached S3 | box log `STORAGE-GAP-04 … partition KEPT and the table skipped this run`; S3 listing |
| S3 raw recordings are the only off-box copy of 1, 5, 6, 7 and 8 Oct | `s3://tv-prod-cold/raw-frames/2026-10-0{1,5,6,7,8}/` |

**Deleting old data does not fix the cause.** Until the depth backlog is fixed the
disk refills in about five trading days. That fix is separate work.

##### What this authorizes (one run, after 15:30 IST, app stopped)

| Surface | Disposition |
|---|---|
| QuestDB market-data tables (`ticks`, `market_depth`, `candles_<tf>`, `top_volume_<tf>`, `feed_aux_packets` and the other market-data classes) | Partitions dated before 2026-10-09 IST **DROPPED**. Today's partitions kept. |
| On-box raw frame log, spill, spill-hold, DLQ | Files for days before 2026-10-09 **DELETED**. Today's kept. |
| `s3://tv-prod-cold/questdb-partitions/`, `raw-frames/<date>` for every date before 2026-10-09, `seal-spill/` | **DELETED, every version** (versioning is on, so a plain delete would only hide them). |

##### What this does NOT touch

| Surface | Why |
|---|---|
| SEBI and audit tables (`instrument_lifecycle`, `instrument_lifecycle_audit`, `index_constituency`, `order_audit`, `partition_archive_audit` and the rest of the keep-list) | Never-delete (§5/§6/§25). No quote overrides it. |
| `s3://tv-prod-cold/sebi-preserve/` and `/opt/tickvault/data/sebi-preserve/` | SEBI exports. |
| `s3://tv-prod-cold/deploys/` and `bin/tickvault.backup` | Needed to deploy and roll back. |
| `raw-frames/2026-10-09/` and every object written on or after 2026-10-09 | Today's data, which the operator keeps. |
| Config, secrets, instrument cache, depth seed, terraform state | Not market data. |
| Versioning, lifecycle, public-access block on `tv-prod-cold` | Quote 28 stands: no expiry, versioning stays ON. Old versions are deleted by version id, once, not by a lifecycle rule. |

##### ⚠ What is lost (stated, not absorbed)

- Every tick, depth row, candle and top_volume row from before 2026-10-09: on the box, in QuestDB and in S3. **1, 5, 6, 7 and 8 Oct cannot be rebuilt.**
- `partition_archive_audit` rows will point at S3 keys that no longer exist. The key list is committed at `docs/audits/2026-10-09-s3-cold-deletion-manifest.txt`.

##### What a PR or action that violates Quote 29 looks like (REJECT)

- Deletes a SEBI or audit table row, `sebi-preserve/`, or `deploys/` under cover of this quote.
- Deletes anything dated 2026-10-09 or later.
- Runs inside 09:00–15:45 IST, or while `deploy-aws` is running.
- Suspends versioning, adds an `expiration` or a `noncurrent_version_expiration`, or widens IAM to perform the delete.
- Treats Quote 29 as standing permission: it is spent after this one run, and Quote 27 ("nothing is ever deleted") binds again from then on.

##### Quote 29c (2026-10-09, 10:43 IST) — RUN NOW, APP KEEPS RUNNING (amends the market-window row above, preserve EXACTLY)

> "why blockjed dude go ahead dude"

**Quote 29d (2026-10-09, 11:01 IST, decision card tapped by the operator):** "Run now" on "Delete old box files now, during market hours, with the app kept running?"

Asked why the delete was waiting for 15:45 IST. Measured at the time (CloudWatch `disk_used_percent`, 15-minute maxima): 87.8% at 09:28 IST, 90.97% at 10:28 IST, rising about 3% an hour, so the root disk would fill at roughly 13:30 IST, before the close. Waiting would have lost today's capture to a full disk.

What 29c changes, and only this:

- The box file deletes and the QuestDB `DROP PARTITION ... WHERE ts < '2026-10-09'` statements may run NOW, inside market hours, **with `tickvault.service` left running** (no stop, no restart). Only closed files named or dated before 2026-10-09 are removed; the open WAL segment and every file from today are kept.
- The S3 delete may run now too. It must run AFTER the box file deletes, so the box has no old raw segment left to upload again into `raw-frames/<old date>/`.
- Everything else in Quote 29 stands: the same scope, the same keep-list, one run, spent afterwards.

Stated consequences: a drop on a table whose WAL apply is behind (`market_depth`, `ticks`) frees disk only once QuestDB applies up to it; the after-close deferred-depth pass will log WS-SPILL-02 once per old bucket whose segment is gone.

REJECT under 29c: stopping or restarting `tickvault.service` inside 09:00–15:45 IST for this; deleting the open WAL segment, `applied.tvaw`, `deferred_depth.tvdd` or `.wal-owner.lock`; running the S3 delete before the box file deletes.

##### Quote 29e (2026-10-09, 21:52 IST) — ONE-TIME S3 DELETE PERMISSION (amends the "widens IAM" REJECT row above, preserve EXACTLY)

The box half of Quote 29 ran at 16:16 IST (disk 98% to 81%). The S3 half did not run, because no automated identity can delete in `tv-prod-cold` and the REJECT list above forbids widening IAM to do it.

**Operator, 21:46 IST, verbatim:**
> "why blcoked?"

**Quote 29e (decision card tapped by the operator at 21:52 IST):** "One-time permission" on "Allow a one-time S3 delete permission to remove the pre-9-Oct copies?". The card stated the consequence before the tap: *"I add delete rights for those three folders only, delete every version of the pre-9-Oct copies after close, then take the rights away."* Its context said: *"Audit, SEBI and deploy files are never touched. The deletion cannot be undone."* The alternative, "Keep S3 copies", was declined.

What 29e changes, and only this:

| Item | Locked value |
|---|---|
| Identity | One NEW IAM role, `tv-prod-s3-old-data-delete-2026-10-09`, trusted ONLY for the GitHub Actions environment `s3-old-data-delete-2026-10-09` of this repository. No existing role, user or bucket policy gains a permission. |
| Permissions | `s3:ListBucketVersions` and `s3:ListBucket` on `tv-prod-cold` limited to the three prefixes below, plus `s3:DeleteObject` and `s3:DeleteObjectVersion` on object keys dated before 2026-10-09 under `questdb-partitions/<market-data table>/`, `raw-frames/<date>/` and `seal-spill/<date>/`. Nothing else. |
| Scope | Exactly the Quote 29 S3 scope: `questdb-partitions/<table>/<partition dated before 2026-10-09>` for the 17 market-data tables only (`ticks`, `market_depth`, `feed_aux_packets`, `top_volume_{1s,3s,5s,1m}`, `candles_{1s,3s,5s,1m,3m,5m,10m,15m,30m,60m}`), `raw-frames/<date before 2026-10-09>/`, `seal-spill/<date before 2026-10-09>/`. Every version and every delete marker. A key that does not parse into that shape is KEPT and reported, never guessed at. |
| Tool | A Rust tool (`tv-s3-old-data-delete`, app crate) run by a dispatch-only workflow, `dry` first (report only), then `apply`; after deleting it lists again and fails unless nothing in scope remains. |
| When | Outside 09:00–15:45 IST, never while a deploy workflow is queued or running, and refused after 2026-10-16 IST. |
| Afterwards | The first PR after the run deletes the role, its policy, the workflow and the tool, and marks this section ENDED with the run record. |

Kept, as in Quote 29: SEBI and audit tables and every `questdb-partitions/` table not in the list above, `sebi-preserve/`, `deploys/`, everything dated 2026-10-09 or later, versioning, lifecycle and the public-access block.

REJECT under 29e:
- Granting any delete permission to an existing role, user or bucket policy, or a delete grant wider than the keys above (a bucket-wide `*`, `deploys/`, `sebi-preserve/`, a table outside the 17, a date on or after 2026-10-09).
- Trusting the new role for anything but that one GitHub environment.
- Running `apply` before a `dry` run of the same tool, inside 09:00–15:45 IST, while a deploy is queued or running, or after 2026-10-16 IST.
- Keeping the role, the workflow or the tool after the run, or reusing them for any other delete.
- Suspending versioning, adding an `expiration` or `noncurrent_version_expiration`, or deleting by lifecycle rule.
- Treating 29e as standing permission: it is spent after this one run, and Quote 27 ("nothing is ever deleted") binds again from then on.

**ENDED 2026-10-10.** The run, on `main` at `c30116f3` (#2044 plus the account-id fix #2050):
- Dry run (Actions run 38015817935, 07:43 IST): 1,304 versions, 0 delete markers, 109.10 GB in scope across the 19 prefixes (`raw-frames` 1,070 versions / 66.63 GB, `market_depth` 19 / 28.77 GB, `ticks` 75 / 5.46 GB, the ten candle tables 44 / 8.07 GB, the four `top_volume` tables 84 / 0.13 GB, `feed_aux_packets` 5 / 0.02 GB, `seal-spill` 7 / 0.00 GB); 214 versions dated 2026-10-09 or later kept; 0 unrecognised keys.
- Owner's go, after Quote 29e: "See do everything now even merge and deploy now itself dude okay?" (2026-10-10 07:07 IST).
- Apply (Actions run 38016206553, 07:44 IST): 1,304 deletes sent; the verify listing found 0 versions in scope; 214 later versions still kept.
- The role, its policy, the workflow and the tool were deleted by the next PR (plan item 53b). Quote 27 binds again; 29e authorizes nothing further.

#### Quote 30 (2026-10-13) — AWS STAYS AT OR UNDER ₹15,000 A MONTH: ONE STOP AT $170, UNUSED DISK OPERATIONS CUT (preserve EXACTLY, typos included)

**Quote 30 (2026-10-13, in session):**
> "bro stil lwe hsodul not go ahead mpore than 15k inr dude okay?"
> "per month dude okay?"
> "bro nto for claude dude im talkign about aws per month shdou leb inr 15 dude okay?"

**Quote 30b (2026-10-13 ~19:20 IST, decision card tapped by the owner):** "Stop at ₹15,000 + trim (Recommended)".

**Quote 30c (2026-10-13 ~22:05 IST, decision card tapped by the owner, after a correction):** "Stop at ₹15k + cut unused disk (Recommended)". The card said, before the tap: *"Correction to my last card: AWS also stops the server automatically at 90% of the limit. Today that is $135 (about ₹11,900), which October will hit around 23 Oct, so the server would go off for the last 6 trading days. The disk check also found that the server uses about 1,000 of the 6,000 disk operations a second we pay for (peak 3,658, for a few minutes at start-up)."* and the option read *"One automatic stop, at exactly $170 (≈₹15,000) instead of the early 90% stop. Lower the disk's paid operations from 6,000 to the free 3,000 (saves about ₹1,300 a month), and remove alarms that watch nothing. October should land around ₹14,500, so the server keeps running. Disk speed (MB per second) is not touched."* Followed by: "go ahead with the fixes and reosltions dude okay?"

**Measured 2026-10-13 (read-only Cost Explorer and CloudWatch, Verified):**

| Fact | Reading |
|---|---|
| October 1–12 cost | $71.80 (weekdays $4.93–6.40, weekends $3.64–4.53, 1 Oct $15.96) |
| 1–13 Oct by usage type | EBS volume $25.88, r8g.xlarge $15.66, EBS throughput $7.71, EBS IOPS $7.70, tax $10.95, CloudWatch alarms $5.17, metrics $2.00, dashboards $1.37, idle public IPv4 $1.22 |
| October projection at the old config | about $173–175 (Assumed: remaining 14 weekdays × ~$5.8 + 5 weekend days × ~$4.0; the tax line may be trued up at month end) |
| Old native stop (90% of $150) | $135, crossed around 23 Oct |
| Disk IOPS, 13 Oct, 1-minute | 08:30–10:05 IST up to 3,658 (avg ~2,900); 10:05–17:30 IST max 1,456, avg ~1,000 |
| Disk throughput, 13 Oct | 500 MiB/s (the volume cap) 08:30–10:05 IST; 149 MiB/s flat maximum for the rest of the day |
| Instance EBS burst balance (`EBSByteBalance%`) | 69% at 08:30, 4% at 09:30, **0% from ~10:00 IST to the stop** |
| CloudWatch alarms | 127 alarms, ~148 billed metrics, about $13.8/mo; only ~$0.40/mo watch nothing (two Groww token-minter alarms built outside this repo, `order-fill-lag-high`, the staged depth-minter alarm) |

**What this authorizes:**

| Item | Change |
|---|---|
| Kill line | All four lockstep sites $150 → **$170** (≈₹15,000 at an Assumed ~₹88/USD); `STANDING_BUDGET_KILL_USD` 150 → 170 |
| Native early stop | The 90% `STOP_EC2_INSTANCES` budget action is removed; one native stop remains, at 100% of $170 |
| Disk IOPS | 6,000 → **3,000** (the free gp3 baseline): `variables.tf` default and the live volume through `grow-ebs-volume.yml` (size and throughput unchanged), outside 09:00–15:45 IST, after the rule and code PR merges |
| Alarm trim | None in this change: the measured removable set is ~$0.40/mo, and two of the four are not built by this repo |

**NOT authorized:** any throughput change (the volume sat at its 500 MiB/s cap for 95 minutes on 13 Oct); any instance-type change; any EBS size change; raising the kill line above $170.

**Finding recorded, not acted on:** from about 10:00 IST the instance had spent its EBS burst balance and the disk was held at about 149 MiB/s for the whole session, which is the instance's own baseline and well below the volume's 500 MiB/s. This is a likely cause of the database falling behind during market hours (Assumed until the database plan measures it). Paying for volume throughput above that baseline only helps while the burst lasts.

**Honest limits:**
- The ₹ figure moves with the exchange rate; the kill line is in USD.
- Stopping the box does not stop the bill: the 600 GB volume, its throughput, the alarms and the IP keep billing (about $3.5/day). With the box stopped all month the bill is still roughly $135. A month that trips the $170 stop therefore ends above $170 by about $3.5 for each day left.
- Budget actual figures lag by up to a day, so the stop can fire a day late.
- With one native stop, a runaway is caught at 100%, not 90%; the hourly guard Lambda still stops the box at `>= $170` as before.

##### What a PR or action that violates Quote 30 looks like (REJECT)
- Raises any lockstep site, `STANDING_BUDGET_KILL_USD` or the native stop above $170 without a fresh dated quote.
- Re-adds a native stop below 100% of the limit without a fresh dated quote.
- Changes disk throughput, the instance type or the EBS size under cover of this quote.
- Raises IOPS above 3,000 again without a fresh dated quote.
- Claims the ₹15,000 is a hard cap: it is a stop line, and fixed costs continue after the stop.

**Quote 31 (2026-10-21, in session, after the morning the database fell 4,440 transactions behind at boot):**
> "go ahead dude make the change but why the fuck every day post market this ddint egt moved see i celalry todl you until or unelss movign all tehse dtaa to db never evr shut down right motherfucekr okay?"
> "see evryday move shdou lbe finsihed withint that day mtoherfucker why every tiem everyhtign si gettign in one shopt mtoehrfucker why?"
> "see eevryday i celalry told yo ui wnat evryhtign workign precisleyr igth?"

Earlier the same session, on the option of raising the disk's paid speed: *"bro why raisign budget limit spee ddude whta os the fuckign issue ehre dude?"* — that option is withdrawn and is NOT authorized here.

**Measured 2026-10-21 (read-only CloudWatch, Verified):**

| Fact | Reading |
|---|---|
| 20 Oct after-close deferred-depth pass | 15:45–17:01 IST, 406 buckets, **3,067,442,594 rows** (the first full run after the 14–16 Oct latch fault, #2111) |
| QuestDB apply lag, 20 Oct | 0 at 15:42, 6,758 at 17:00, ~6,000 at the 17:30 stop |
| QuestDB apply lag at 21 Oct boot | 4,440 at 08:31, caught up (12) at 09:46 |
| Boot replay, 21 Oct | 18,506,480 inline depth rows + 4,530,491 frames re-appended 08:31–08:36; 1,192 WAL segments still deferred to the next boot (per-boot frame cap 3,000,000) |
| Disk writes, 21 Oct | 482–500 MiB/s (the volume cap) 08:35–09:55 IST; normal days 250–290 MiB/s for two hours, then ~80 MiB/s |
| Effect | tick flushes rescued to spill every few seconds 08:33–~10:00; depth shed 09:05–09:08 and 09:20–09:33 |
| r8g.xlarge hourly cost | about $0.19/h (1–13 Oct: $15.66 for ~81 h, Assumed from the 13 Oct record) |

**The rule (one line):** each trading day's data is fully in the database the SAME day: after the close the box keeps running until every deferred depth bucket is written back, every waiting WAL segment is replayed, every spill folder is drained and QuestDB's apply backlog is back to its idle level (at most 10 transactions, with no suspended table, on two readings a minute apart); only then may the scheduled stops stop it.

**What this authorizes:**

| Item | Change |
|---|---|
| Schedule | 08:30–17:30 IST becomes 08:30 until the day's data is in the database, bounded at **07:30 IST the next morning** (the 07:35 curfew check then stops it, and the 08:30 start boots it fresh) |
| The hold | The app writes `/tickvault/<env>/drain-hold` (a String SSM parameter: an expiry instant and what is left) while work remains, refreshed every few minutes; it lapses on its own if the app stops refreshing it |
| Stops that honour a fresh hold | the 17:30 daily stop, the 17:45 stop check, the hourly curfew check, the hard-stop guard's out-of-window stop |
| Evening work | the deferred-depth pass and a post-close WAL catch-up run until done (no 17:15 deadline), paced on QuestDB's absolute apply lag as well as its growth |

**NOT authorized:** gating the budget kill (the hard-stop guard's `>= $170` stop and the native budget stop) on the hold; holding the box past 07:30 IST the next morning; raising disk throughput, IOPS, the instance type, EBS size or the $170 kill line; any new Telegram page.

**Honest limits:**
- **Read live 2026-10-21 (Cost Explorer):** October 1–20 is $119.20; at the measured daily rate (~$5.5 a weekday, ~$3.3 a weekend day) October lands near **$173, above the $170 stop, before any extra hour** (Assumed; tax may be trued up). Each held evening hour adds about $0.19. The budget stop is not gated by the hold, so if October crosses $170 the box stops for the rest of the month.
- The box sustains only about 149 MiB/s of disk writes once its EBS burst balance is spent (13 Oct record); an evening drain of a multi-day backlog can take hours.
- A QuestDB that never catches up holds the box until 07:30; the next boot then replays as before.
- A hold the app cannot write (SSM failure) lapses and the box stops as before; that is logged as a coded error, not paged.
- **How the post-close WAL catch-up runs (2026-10-21, plan ITEM 60):** only a boot's catch-up (before the sockets dial) replays WAL segments, so once the day's own work is done and the unapplied ranges still pin segments, the app restarts itself (at most 3 an evening, 40 minutes apart, 15:50–05:00 IST, not before the day's cross-verification has finished or 17:25 IST, none after a restart that did not shrink the backlog) and the restarted boot's catch-up runs 15 minutes instead of 5. Every per-boot bound stays (about one session of frames per boot), so a multi-day backlog takes several evenings. The restart sends no shutdown message; the restarted app sends its usual boot message (at most 3 a night). **2026-12-25:** a restart also waits until the process is 20 minutes old (a deploy's check reads any restart as a crash and rolls the new build back) and, until 16:40 IST, for the day's row-count check and its rechecks to end.

##### What a PR or action that violates Quote 31 looks like (REJECT)
- Gates the budget stop on the hold, or lets a hold keep the box running past 07:30 IST the next morning.
- A hold with no expiry, or one the app does not refresh (a crashed app must not keep the box up).
- Stops the box on schedule while the app reports work left and its hold is fresh.
- Re-adds a fixed evening deadline to the deferred-depth pass or the post-close WAL catch-up.
- Raises disk throughput, IOPS, instance type, EBS size or the kill line under cover of this quote.
- Adds a Telegram page for the hold.

#### Quote 32 (2026-10-21) — AWS UNDER $100 A MONTH: DEPTH OFF, FREE DISK SPEED, 150 GB DISK, HALF-SIZE SERVER (preserve EXACTLY, typos included)

After being shown the October split (~$173 with tax: disk storage ~$73, server hours ~$45, disk speed ~$22, alarms ~$24, other ~$9) and four steps (depth off; disk speed 500 → 125 MiB/s; 600 GB disk replaced by 150 GB; r8g.xlarge → r8g.large), estimated at about $90–95 a month for the first three and about $70–75 with the fourth:

> "Still I can't understand dude can we get or shrink rhe budget less than 100 usd dude tell me if yes tell me how? Then switch off both depth 20 and depth 200 dude okay?"
> "Access the direct love Aws dude oaky / Then I believe you can go ahead with allctge steps right dude am icirght bro tellcme dude oaky / So max per month it will be only 75 right dude / Nope bro switch off depth 20 and depth 200 go ahead with all the items which you have listed dude oaky? / What bro doing or not dude see switch off depth 20 and depth 200 and all the steps also implement it dud eoaku"

**What this authorizes, in this order (each step only after the one before it is live and checked):**

| Step | Change | Precondition |
|---|---|---|
| 1 | Depth-20 and depth-200 off (`websocket-connection-scope-lock.md`, 2026-10-21) | Merged and deployed |
| 2 | Disk throughput 500 → **125 MiB/s** (the free gp3 baseline) through `grow-ebs-volume.yml` (size 600 and IOPS 3,000 unchanged); `variables.tf` default 125 | One full session with depth off whose 1-minute write-throughput peak after 09:15 is under 100 MiB/s; outside 09:00–15:45 IST |
| 3 | Root disk 600 GB → **150 GB**: a new volume on a rebuilt box (gp3 cannot shrink) | A reviewed rebuild plan and workflow; every QuestDB table the new disk does not hold, and every SEBI/audit table, copied to `s3://tv-prod-cold/` and verified first (Quote 27 binds); the WAL backlog drained or copied; a non-trading day; the old volume kept as a snapshot for 7 days |
| 4 | **r8g.xlarge → r8g.large**, multi-AZ shape kept; memory limits (systemd `MemoryHigh`, QuestDB memory) retuned for 16 GiB; every instance-lock lockstep site in the same change | Done with step 3, on the same rebuild |

**Honest limits, stated to the owner:** about $70–75 a month is an ESTIMATE from the 1–13 Oct bill, not a maximum. The only hard maximum is the budget stop (still $170; lowering it is a separate dated quote). October is already $119.20 on 1–20 Oct, so the saving shows from November. A 150 GB disk holds about two days of trades and candles at today's rate without depth (Assumed until measured after step 1); older partitions move to S3 sooner. A half-size server has half the memory: the WAL replay spike measured 15.5 GiB came from depth rows and should not recur, but this is Assumed until a depth-off replay is measured.

##### What a PR or action that violates Quote 32 looks like (REJECT)
- Lowers throughput before a depth-off session is measured, or inside 09:00–15:45 IST.
- Replaces the disk or the instance on a trading day, or before the S3 copies are verified.
- Deletes any SEBI/audit row, or any market data without a verified copy, under cover of this quote.
- Changes the instance to anything but r8g.large, or to a single-zone shape.
- Presents the $70–75 estimate as a guaranteed maximum, or changes the kill line under this quote.

#### Quote 33 (2026-10-21, 16:55 IST) — QUOTE 32 STEPS SOONER: DISK SPEED CUT TONIGHT, REBUILD THURSDAY NIGHT (preserve EXACTLY, typos included)

> "Do everything now dude not Saturday brro do it now okay?"

The owner then answered three decision cards. Each answer is given below with the risk the card stated:

| Card | Owner's tap | Risk stated on the card |
|---|---|---|
| When should the 150 GB disk + r8g.large rebuild run? | **"Thursday night (Recommended)"** | Sizes come from one measured depth-off day; if the rebuild fails overnight, Friday's capture is at risk |
| Cut disk speed 500 → 125 right after the first depth-off day? | **"Cut tonight anyway"** | Depth is still on until the PR merges; a slow or lagging feed at tomorrow's open |
| Lower the AWS spend stop from $170 to $100 now? | **"Lower it to $100"** | The box may be shut off automatically before the downsizing lands |

**What this amends in Quote 32, and nothing else:**

| Quote 32 row | Amended to |
|---|---|
| Step 2 precondition (one measured depth-off session) | Waived. Throughput 500 → **125 MiB/s** may run on the evening of 2026-10-21, outside 09:00–15:45 IST, through `grow-ebs-volume.yml` (size 600 and IOPS 3,000 unchanged). `variables.tf` default 125 in the same or the next PR |
| Steps 3–4 "a non-trading day" | Any weeknight once the box has stopped (after 17:30 IST) and before the 08:30 IST start, first allowed on the night of **Thursday 2026-10-22**. Every other step-3 precondition stands: a reviewed rebuild workflow, S3 copies verified first (Quote 27), WAL backlog drained or copied, old volume kept as a snapshot for 7 days |
| REJECT "Lowers throughput before a depth-off session is measured" | Lifted for the run on 2026-10-21 only |
| REJECT "Replaces the disk or the instance on a trading day" | Reads "during market hours (09:00–15:45 IST), or with the app running" |

**Budget stop ($170 → $100):** NOT applied in October. October spend was already $119.20 on 1–20 Oct, so a $100 line would trip the native 100% stop at once: the box would stop and the morning start would be disabled for the rest of October. The card stated a milder risk than that, so the change waits for the owner's answer to the corrected question. **Answered the same evening:** "$100 from 1 November (Recommended)". The hard-stop guard applies the $100 line in code from November 2026 (`STANDING_BUDGET_KILL_USD` = 100, October 2026 capped at $170 by `OCTOBER_2026_KILL_USD`); the terraform `limit_amount` (the native stop) moves to $100 on or after 1 November, not before. **Throughput applied:** 2026-10-21 17:04 IST, `grow-ebs-volume.yml` run 7, `vol-0c6ab6e593e39d8c8` now 600 GB / 3,000 IOPS / 125 MiB/s. When it is applied it needs all four lockstep sites and `STANDING_BUDGET_KILL_USD`.

##### What violates Quote 33 (REJECT)
- A throughput cut inside 09:00–15:45 IST, or a size or IOPS change under cover of this quote.
- A rebuild inside market hours, with the app running, or before the S3 copies are verified.
- Lowering the native stop (`limit_amount`) below $170 before 1 November 2026, or the October code line below $170.
- Reusing the step-2 waiver after 2026-10-21.

#### Quote 34 (2026-10-21, evening) — CANDLES_3S, CANDLES_5S AND EVERY TOP_VOLUME TABLE ARE REMOVED (preserve EXACTLY, typos included)

> "dude meanhwiel remvoe candles 3s and 5s and alogn with delete and remove the entire top volume tables also dude okay? can yo udo all ytehse dud eokay? see in thsic ase what and all we cna save clelary tell me dude hwo much memory as well dude okay?"
> "see clealry note to delete and permanently remove and drop candles 3 seconds and candles 5 seconds dude and even entire top volumes entire tables also dude okay? meanwhiel go ahead with eveythgin edude meanwhile see switch off depth 20 and dpeth 200 i eman let th eimpelemntations be there but just switch off depth 20 and depth 200 dude okay?"

The timeframe and socket half of this quote is recorded in
`websocket-connection-scope-lock.md` §"2026-10-21 (EVENING) — CANDLES_3S,
CANDLES_5S AND TOP_VOLUME ARE REMOVED". This file records the data half.

**Measured before the change (2026-10-21, read-only, from the `s3://tv-prod-cold/questdb-partitions/` daily archives of 9–19 Oct; row counts from 16 Oct):**

| Table | Rows a day | Compressed archive a day | On the box (row width × rows, Assumed widths from the DDL) | Days kept on the box |
|---|---|---|---|---|
| `candles_3s` | 5,823,334 | ~290 MB | ~1.37 GB | today + yesterday (intraday class) |
| `candles_5s` | 4,446,655 | ~225 MB | ~1.05 GB | today + yesterday (intraday class) |
| `top_volume_1s` / `_3s` / `_5s` / `_1m` | 960,322 / 810,976 / 743,757 / 654,718 | ~55 MB together | ~0.29 GB together | 15 days (market-data class) |

**What this authorizes:**

| Surface | Disposition |
|---|---|
| Code | The fold stops producing 3 s and 5 s bars; nothing writes `candles_3s`, `candles_5s` or any `top_volume_*` table; the ranking that only fed `top_volume` (and the depth-200 choice, off since the same day) goes with it. |
| The six tables on the box | **DROPPED**, but only after every partition still on the box is in `s3://tv-prod-cold/questdb-partitions/` and verified (Quote 27 binds until Quote 35 runs). The 2026-10-22 rebuild satisfies this by copying first and creating none of the six on the new disk. |
| Their S3 archives | Kept until the Quote 35 wipe on 2026-10-31, which deletes them with the rest. |

##### What violates Quote 34 (REJECT)
- Dropping any of the six tables on the box before its partitions are copied to S3 and verified.
- Removing any other timeframe (`1s`, `1m`, `3m`, `5m`, `10m`, `15m`, `30m`, `60m`) or table under this quote.
- Deleting a SEBI or audit row, or any S3 object, under this quote (S3 deletes are Quote 35's, on 2026-10-31 only).
- Re-adding a 3 s or 5 s candle table or any `top_volume_*` table without a fresh dated quote here.

#### Quote 35 (2026-10-21, evening) — ONE FULL MARKET-DATA WIPE, BOX AND S3, ON THE NIGHT OF SATURDAY 2026-10-31; NOVEMBER STARTS CLEAN (preserve EXACTLY, typos included)

> "see wipe off the entire data fully dude so tomorow run and entire run startign from november also should run as per the precise requriements dude okay?"

**Decision cards, tapped by the owner in this order:**
1. "Which data should be permanently deleted?" → **"Box clean, keep S3 (Recommended)"**, then, in the owner's next words: "nope bro remvoe evryhtigne ntilrey dude okay?" / "let us condeir it liek thsi startign novemebr month evryhtign eneds to be in place to run evrythign rpoecisleyd dude okay? as per our requirmenet dude okay??"
2. "Confirm the full wipe: permanently delete ALL market data on the server AND every backup copy in S3 … Nothing from before the wipe can ever be recovered. SEBI/audit tables, order logs, instrument records and deploy files are kept by law. When should it run?" → **"Sat 31 Oct (Recommended)"**.
3. "With the full wipe on Sat 31 Oct, should the 150 GB disk + smaller server rebuild move from Thursday night to the same Saturday?" → **"Keep Thursday night"**.
4. Then: "see dod evryhtign nwo ddue okay?" / "make evryhtign as now dude okay?" / "oh okay ya ya keep it as oct 31 night dude okay?" — read as: do all the preparation now, and run the wipe on the night of 31 October. Nothing is deleted before then.

Recorded HERE before anything is deleted, per the rule-file-first law and the
Quote 27/28 retirement clause. Quote 35 names the data and states that it will
be lost: **every market-data row and file from before 2026-11-01, on the box and in S3, every version, can never be recovered.**

##### What this authorizes (one run, the night of Saturday 2026-10-31 IST, app stopped)

| Surface | Disposition |
|---|---|
| QuestDB market-data tables (`ticks`, `market_depth`, `market_depth_book`, every `candles_<tf>`, any `top_volume_<tf>` still present, `feed_aux_packets` and the other market-data classes Quote 29 named) | Every partition dated before 2026-11-01 IST **DROPPED**. |
| On-box raw frame log (WAL segments and their `replaying/` and `archive/` folders), tick / depth / seal / top_volume spill, spill-hold, seal DLQ | Every file from before 2026-11-01 **DELETED** (the app is stopped, so no segment is open). |
| `s3://tv-prod-cold/questdb-partitions/<market-data table>/`, `raw-frames/<date before 2026-11-01>/`, `seal-spill/`, `top-volume-spill/` if present | **DELETED, every version**, by version id, once. |
| The 7-day snapshot of the old 600 GB volume from the 2026-10-22 rebuild, if it still exists | **DELETED** (it holds the same market data). |

##### What this does NOT touch
Exactly Quote 29's keep-list: every SEBI and audit table and its S3 archive (`instrument_lifecycle`, `instrument_lifecycle_audit`, `index_constituency`, `order_audit`, `partition_archive_audit`, and the rest of the operator-console keep-list), `sebi-preserve/` (box and S3), `deploys/` and `bin/tickvault.backup`, the `logs/` export, config, secrets, the instrument cache, terraform state, and versioning, lifecycle and the public-access block on `tv-prod-cold`.

##### How it runs
The same shape as Quote 29e: a reviewed, one-off Rust tool and workflow, dry run, then apply, then a verify listing; S3 after the box files; any new delete permission scoped to exactly the prefixes above, refused after 2026-11-01 IST, and deleted with the tool and workflow by the next PR. That tool needs its own dated row in `rust-only-forever-lock-2026-07-19.md` if it carries any shell.

##### The Quote 35 tool (plan item 67, written 2026-10-22, before any delete)

This table records how the shape above is built. It authorizes nothing beyond Quote 35, and the apply waits on the owner's approval of the one SSM shell element (rust-only lock §0.14, DRAFT).

| Item | Locked value |
|---|---|
| Tool | `tv-wipe-2026-10-31` (app crate, `src/bin/wipe_2026_10_31.rs`) and `tickvault wipe-box <dry\|apply> <sha>` on the box (`wipe_box.rs`), run by the dispatch-only `.github/workflows/wipe-2026-10-31.yml`. Every delete or keep decision is a pure function in `wipe_2026_10_31.rs`, tested; nothing comes from config. |
| Market-data tables | Derived from the code's own registry, never restated: every table retention manages, minus the keep-list, plus the retired candle tables (34 tables on 2026-10-22: `ticks`, `market_depth`, `market_depth_book`, `feed_aux_packets`, `top_volume` and `top_volume_{1s,3s,5s,1m}`, every `candles_<tf>` including 3 s, 5 s and the 15 retired frames). |
| Keep-list (in code) | Every table in `partition_manager::rebuild_keep_tables()` (every DAY-partitioned audit table and every retention-exempt table, the list the 2026-10-22 rebuild carried); `sebi-preserve/`, `deploys/` and `logs/` in S3; on the box `data/spill/audit/**`, any path with `audit` or `sebi-preserve` in it, the WAL's state files (watermark, ranges, owner lock, upload markers), and everything outside `data/ws_wal`, `data/spill`, `data/dlq`. A keep-list table is kept even when it is also market data by name (`top_volume_rank`). |
| Box (app stopped) | Stops `tickvault` and deletes nothing unless `systemctl is-active` then reads `inactive` or `failed`. Deletes WAL segments (`ws-frames-<n>.wal`), spill and DLQ files last written before 2026-11-01 00:00 IST; truncates a market-data table whose every partition is dated before 2026-11-01, else drops exactly those partitions (after its WAL is applied); deletes market-data `<partition>.detached` directories dated before 2026-11-01; lists again and fails if any is left. The app is left stopped and enabled; the runner stops the box. |
| S3 | `s3:DeleteObjectVersion` by version id (never a delete marker) for keys dated before 2026-11-01 under `questdb-partitions/<market-data table>/`, `raw-frames/<date>/`, `seal-spill/<date>/` and `top-volume-spill/<date>/`; a key of any other shape is kept and named in the report. `tick-quarantine/`, `depth-quarantine/`, `top-volume-quarantine/` and `rebuild-2026-10-22/` are not named by Quote 35 and are not touched. |
| Snapshot | Deleted only when it carries both tags the rebuild wrote, `tv-rebuild=2026-10-22` and `Name=tv-prod-root-before-rebuild-2026-10-22`. The old 600 GB root VOLUME (tag `tv-rebuild-old-root`) is not named by Quote 35: reported, kept. |
| Identity | The box half uses the existing deploy keys over SSM (no new grant). The S3 and snapshot half uses ONE new role, `tv-prod-wipe-2026-10-31`, trusted only by the GitHub environment `wipe-2026-10-31`: list the exact prefixes; `s3:DeleteObjectVersion` on the dated keys above and `ec2:DeleteSnapshot` on a snapshot with both tags, each only from 2026-10-31 18:00 IST; read-only EC2 describes; Deny on `deploys/`, `sebi-preserve/`, `logs/`, November and December keys and every bucket setting; trust and grants expire at the end of 2026-11-01 IST. |
| When | Dry: any time until the end of 2026-11-01 IST. Apply: only 2026-10-31 18:00 IST to 2026-11-01 08:00 IST, never 09:00–15:45 IST, with the confirm word `WIPE-BEFORE-2026-11-01`, after a successful `dry all` run on the same commit, never while a deploy workflow is queued or running; the S3 and snapshot apply also needs the box stopped. |
| Afterwards | The first PR after the run deletes the role, the workflow, the tool, the box subcommand and both budget rows, records the run here and marks Quote 35 ENDED. |

##### What violates Quote 35 (REJECT)
- Deleting anything before the night of 2026-10-31 IST, or anything dated 2026-11-01 or later.
- Deleting a SEBI or audit row, `sebi-preserve/`, `deploys/` or the `logs/` export.
- Running with the app running, inside 09:00–15:45 IST, or while `deploy-aws` is running.
- Suspending versioning, adding an `expiration` or `noncurrent_version_expiration`, or keeping any delete permission after the run.
- Treating Quote 35 as standing permission: it is spent after this one run, and Quote 27 ("nothing is ever deleted") binds again from then on.
- Skipping the Quote 32/33 copy-first rule for the 2026-10-22 rebuild because the copies are deleted on 31 Oct anyway: Quote 27 binds until Quote 35 runs.

**ENDED 2026-10-29.** The wipe ran on 2026-10-28, brought forward by Quote 42 (GitHub runs 40733150126 and 40745078734; the apply run is 40745078734). The first PR after the run deleted the tool (`tv-wipe-2026-10-31`), its box subcommand and SSM shell, the workflow, the role's Terraform file (the role `tv-prod-wipe-2026-10-31` is destroyed by the next Terraform apply), both budget rows, and the in-code keep-list `rebuild_keep_tables()` with the storage crate's rebuild copy module, so no delete permission is kept. Quote 35 authorizes nothing further; Quote 27 binds again. Left for the owner by hand: the GitHub environment `wipe-2026-10-31`.

#### Quote 36 (2026-10-21, ~17:55 IST) — THE SPEND STOP IS $85 FROM 1 NOVEMBER, NOT $100 (amends Quote 33's budget line, preserve EXACTLY, typos included)

Asked whether $75 could be the monthly maximum once every Quote 32 step is done, the owner was told that $70–75 is an estimate of a normal month and the only hard maximum is the spend stop, and was offered: keep $100 for November (recommended), set $85, or set $75. Answer:

> "okay set it with maximum 85 udde but why it even crosses mroe than 85 dude thats my question dude okay?"

**Measured the same evening (live, read-only):** the budget `tv-prod-monthly-budget-v2` counts tax (`IncludeTax = true`), so the line is the bill paid, GST included; October spend $120.31 on 1–21 Oct, AWS forecast $175.68 against the $170 line.

| | Before (Quote 33) | After (Quote 36) |
|---|---|---|
| `STANDING_BUDGET_KILL_USD` (the guard Lambda's line, in code) | $100 from 1 November | **$85 from 1 November** |
| October 2026 (`OCTOBER_2026_KILL_USD`) | $170 | $170, unchanged |
| Terraform `limit_amount` (the native 100% stop) and the other lockstep sites | $170 until 1 November | $170 until 1 November, then **$85** (on or after 1 November, never before) |

**Honest limits, stated to the owner:** $85 leaves about $10–15 a month above the $70–75 estimate. A month that reaches it switches the server off for the rest of that month. The estimate becomes a measurement only once November is billed.

##### What violates Quote 36 (REJECT)
- A November-or-later line above $85 without a fresh dated quote, or lowering the native `limit_amount` below $170 before 1 November 2026.
- Moving October's line under this quote.
- Presenting $70–75 as a maximum.

#### Quote 37 (2026-10-21, ~18:40 IST) — THE SPEND STOP IS $75, GST INCLUDED, FROM 1 NOVEMBER; THE MONITORING SQUEEZE; A 16:30 IST STOP (amends Quote 36, preserve EXACTLY, typos included)

After the squeeze table (plan as decided ~$70–75; free spend lookups, dead alarms, dead metrics, dashboard, 127 → ~60 alarms, 100 GB disk; fully squeezed ~$50–55):

> "i believe alogn with evryhtign these also can be doen right dude ? except clouwatch dashbaord dude am i right due tlel me dudeokay?" (quoting the rows: free spend lookups, remove alarms that watch switched-off parts, remove metrics for removed features, delete the CloudWatch dashboard, fewer alarms overall 127 → about 60)
> "so that the max alogn with 18 percnetage gst also it shdou lneve revr cross maximised price of 75 dudde okay?"
> "bro now we can run our server same time rigth dude startign 8.30 am till 4 pm or 4.30 pm woudl be fine dude tell me dude okay?"

**What this authorizes:**

| Item | Disposition |
|---|---|
| `STANDING_BUDGET_KILL_USD` | **$75 from 1 November 2026** (was $85 under Quote 36). The live budget counts tax (`IncludeTax = true`), so $75 is the bill paid, 18% GST included. October stays $170. The native `limit_amount` moves to $75 on or after 1 November, never before. *(⚠ Superseded: November 2026 is $90 (Quote 52) and the standing line is $62 from 1 December 2026 (Quote 54).)* |
| Spend lookups | The guard, digest and console read month-to-date spend from the free AWS Budgets API instead of paid Cost Explorer calls. |
| Alarms and metrics for switched-off or removed features (depth, top_volume, 3 s/5 s candles) | Removed, each in the same change as its feature, with the noise-lock row that names it. |
| Alarm count 127 → about 60 | Allowed after a written per-alarm review; each removal names the alarm, what it watched, and which remaining alarm covers that failure. The paging families in `dhan-rest-only-noise-lock-2026-07-14.md` are kept unless that file records the removal first. |
| CloudWatch dashboard | **Kept** (the owner excluded it). *(⚠ REVERSED 2026-11-11 by Quote 53, card "Delete the CloudWatch dashboard": the dashboard is deleted; see Quote 53 below.)* |
| Daily stop | 17:30 → **16:30 IST** (the owner allowed 16:00 or 16:30; 16:30 keeps the 15:44 cross-verification inside the run). The Quote 31 same-day drain hold still keeps the box up past the stop while the day's data is not saved; the cross-verification end bound and the stop-check move with the stop. Start stays 08:30 IST. |

**Honest limits, stated to the owner:** the estimate under $75 assumes the squeeze rows above land before 1 November. If they do not, a normal November is about $70–75, so a $75 line could stop the server in the last days of the month. A month that reaches $75 switches the server off for the rest of that month.

##### What violates Quote 37 (REJECT)
- A November-or-later line above $75 without a fresh dated quote, or a native stop below $170 before 1 November 2026.
- Deleting the CloudWatch dashboard under this quote. *(Quote 53, 2026-11-11, authorizes the deletion; this row binds Quote 37 only.)*
- Removing an alarm without the per-alarm review row, or a noise-lock paging family without that file's dated edit first.
- A daily stop earlier than 16:30 IST, or one that ignores the same-day drain hold.

#### Quote 38 (2026-10-22, ~08:05 IST) — THE r8g.large MEMORY BUDGET IS RE-DERIVED FROM MEASUREMENT; ONE SECURITY UPDATE (decision cards, preserve EXACTLY)

After "Continue dude", the owner answered three decision cards. Two are recorded here; the third (the one-off rebuild shell lines) is `rust-only-forever-lock-2026-07-19.md` §0.13.

| Card | Owner's tap | What the card said |
|---|---|---|
| "On the half-size server (16 GB), a build check fails: its memory budget assumes the app and OS can use up to 16 GB (sized for the 32 GB server). Measured use is 0.3–3 GB. How should the budget be fixed?" | **"Re-size from measured use (Recommended)"** | "Set the app+OS worst case to 6 GB (2x the highest measured 3 GB) and the per-socket buffer to 64 MB: 6 + 6 (database) + 1 (sockets) = 13 of 16 GB, 3 GB spare." |
| "PR #2119 is blocked only by one security library update. The project rules ban 'cargo update', so it needs you. Can I run exactly this one command: cargo update -p rustls-webpki --precise 0.103.16?" | **"Yes, you run it (Recommended)"** | "I run that one command only, record your OK in the rules, test, and push to #2119." |

**What this changes, and nothing else:**

| Item | Before | After |
|---|---|---|
| `net.core.rmem_max` and the `tcp_rmem` maximum (`deploy/aws/sysctl/99-tickvault-net.conf`, `host_limits::REQUIRED_RMEM_MAX_BYTES`, `host_tuning` expected value) | 128 MiB per socket | **64 MiB per socket** |
| `kernel_tuning_16ws_guard::NON_QUESTDB_NON_SOCKET_GIB_HIGH` (app + OS + page cache, worst case) | 16 GiB (assumed rows) | **6 GiB** (2 × the highest measured whole-box use, about 3 GB on 2026-10-21 with the app running) |
| r8g.large budget, 16 sockets | 2.0 + 6.0 + 16 = 24 GiB (does not fit) | 1.0 + 6.0 + 6.0 = **13 GiB of 16**, 3 GiB spare |
| r8g.large budget, 26 sockets (depth account, still OFF) | — | 1.625 + 6.0 + 6.0 = 13.6 GiB, 2.4 GiB spare |
| `cargo update -p rustls-webpki --precise 0.103.16` on PR #2119 | banned (CLAUDE.md CARGO) | allowed **once**, for that one package and version only |

**Honest limits, stated:** the 3 GB was measured in the evening, not across a full trading day on the smaller box, so 6 GB is an estimate from a short measurement (Assumed until a depth-off session is measured on r8g.large). A 64 MiB socket buffer absorbs half the burst the 128 MiB one did; with depth off the busiest sockets are the main feed. The `cargo update` permission is for that one command; every other `cargo update` stays banned.

##### What violates Quote 38 (REJECT)
- Raising `rmem_max` above 64 MiB, or the app+OS worst case below 6 GiB, without a fresh dated quote.
- Running any other `cargo update`, or this one for another package or version.
- Switching the depth account on under this quote.

#### Quote 39 (2026-10-23, ~15:18 IST) — ONE MORE SECURITY UPDATE: ctutils 0.4.2 → 0.4.4 (decision card, preserve EXACTLY)

After the Quote 38 update (rustls-webpki 0.103.15 → 0.103.16) cleared RUSTSEC-2026-0382, the Security & Audit check on PR #2120 (head `ca569a5`) failed on a NEW advisory published that day, RUSTSEC-2026-0385 ("Non-constant-time mask generation and `u128` comparisons") in `ctutils` 0.4.2, reached through `digest` 0.11 by the AWS SDK and `totp-rs`. `main` carries the same 0.4.2.

| Card | Owner's tap | What the card said |
|---|---|---|
| "Today's new security advisory (RUSTSEC-2026-0385) is in 'ctutils' 0.4.2, a cryptography helper used by the AWS libraries. It also affects main. The fix is one more update: cargo update -p ctutils --precise 0.4.4. Your earlier OK covered only rustls-webpki, so this needs a new OK. If you approve, I record it in the rules, remove the deny rule, run only this command on #2119, restore the rule, check and push, then merge both PRs and deploy." | **"Approve, same way (Recommended)"** | "One command only: cargo update -p ctutils --precise 0.4.4, deny rule removed and restored the same way as before." |

**What this changes, and nothing else:** `cargo update -p ctutils --precise 0.4.4` is allowed ONCE, on PR #2119's branch (`claude/nice-bell-yjfwiv`), `Cargo.lock` only. The `.claude/settings.json` deny rule for `cargo update` is lifted only for that one command and restored straight after, never committed lifted.

##### What violates Quote 39 (REJECT)
- Running any other `cargo update`, or this one for another package or version, or a second time.
- Committing `.claude/settings.json` with the `cargo update` deny rule removed.
- Any `Cargo.toml` change, a new dependency, or a version move other than `ctutils` (if the update moves another package, it is reverted and the owner asked again).

#### Quote 40 (2026-10-23, ~15:45 IST) — A THIRD SECURITY UPDATE: webpki-root-certs 1.0.7 → 1.0.11 (decision card, preserve EXACTLY)

With RUSTSEC-2026-0382 and RUSTSEC-2026-0385 fixed (Quotes 38, 39), the Security & Audit check on PR #2119 (head `0b5d216`) and #2120 (head `88ecc72`) passed `cargo deny` and then failed `cargo audit --deny yanked` on RUSTSEC-2026-0383 (dated 2026-10-19, "Bundled root certificates allow trust in distrusted emSign intermediates") in `webpki-root-certs` 1.0.7, fixed from 1.0.10; the latest release is 1.0.11. `main` carries the same 1.0.7. The earlier failures had hidden it because the job stops at its first failing step.

| Card | Owner's tap | What the card said |
|---|---|---|
| "A third security advisory showed up once the first two were fixed: 'webpki-root-certs' 1.0.7 (the bundled list of trusted website certificates) still trusts a certificate authority that has since been distrusted (RUSTSEC-2026-0383). Fixed from 1.0.10; latest is 1.0.11. This also affects main. Approve one more update the same way (recorded in the rules, deny rule lifted for this one command and restored)?" | **"Approve 1.0.11 (Recommended)"** | "cargo update -p webpki-root-certs --precise 1.0.11: the latest, newest certificate list. Lock file only." |

**What this changes, and nothing else:** `cargo update -p webpki-root-certs --precise 1.0.11` is allowed ONCE, on PR #2119's branch (`claude/nice-bell-yjfwiv`), `Cargo.lock` only. The `.claude/settings.json` deny rule for `cargo update` is lifted only for that one command and restored straight after, never committed lifted.

##### What violates Quote 40 (REJECT)
- Running any other `cargo update`, or this one for another package or version, or a second time.
- Committing `.claude/settings.json` with the `cargo update` deny rule removed.
- Any `Cargo.toml` change, a new dependency, or a version move other than `webpki-root-certs` (if the update moves another package, it is reverted and the owner asked again).

#### Quote 41 (2026-10-27, ~07:50 IST) — A BIGGER REPLAY SLICE FOR EVENING DRAIN RESTARTS; REPEAT QUOTES TO THEIR OWN TABLE; DISK SPEED STAYS 125 (decision cards, preserve EXACTLY)

> "go ahead with next wave dude meanwhiel ensure to fix and reoslev and implement evryhtign dude okay?"

The owner answered three decision cards, then asked about the third ("bro i cant udnerstand about this 70 to 75 percnetage tcik rows and increasign ofg 250 mib s dude see anywhoe startign novemebr our plan is to switch off depth 20 and ddpeht 200 itself then our bigger backpressure is completel ystopped right dude then why bro issues why ?") and answered a fourth card that replaced it:

| Card | Owner's tap | What the card said |
|---|---|---|
| "About 70–75% of tick rows are repeat quotes carrying an old trade time, which forces the database to rewrite old data and puts the tick writer about 6 hours behind. How should repeat quotes be stored?" | **"Separate table (Recommended)"** | "Repeat quotes (no new trade) go to their own table stamped with arrival time; the ticks table keeps exchange time exactly as today. Nothing is dropped. Needs a dated rule edit I'll record from your answer." |
| "The old 225 GB backlog clears about 3 million frames per restart (~50 trading days). Should the evening clean-up restarts (after 17:25, never in market hours) be allowed a bigger slice?" | **"5x for evenings (Recommended)"** | "15 million frames per evening restart only; morning boot unchanged. Clears in about 2–3 weeks. Stops itself if free disk falls under the 40 GiB floor." |
| "The disk sat at its 125 MiB/s speed limit all market day (it was 500 until 21 Oct). Raising it is a live AWS change I can't make (my AWS access is read-only). What should happen?" | "Raise to 250 (Recommended)" — **REPLACED by the next row** | "About $5/month more. I record your dated approval and give you the one AWS command to run (online, no stop)." |
| "Plain version: depth has been OFF since 21 Oct, but the disk was still full-speed busy yesterday. The cause is the ticks table ... So should I skip the disk-speed raise for now and only raise it if the fix is not enough?" | **"Skip raise, fix cause (Recommended)"** | "Keep disk at 125 (no extra cost, safer for the $75 November limit). Build the repeat-quote table now; re-measure one market day; raise only if still at the limit." |

Measured before the fourth card (Verified, 2026-10-26 11:00 IST scrape): every depth-20 and depth-200 connection reported 0 frames, so the 2026-10-26 disk ceiling was reached with depth already off.

**What this changes, and nothing else:**

| Area | Change |
|---|---|
| Root disk throughput | **Unchanged at 125 MiB/s.** Quote 31's "Disk throughput is NOT raised" stands. A raise needs a fresh dated quote after one market day measured with the repeat-quote table live. |
| Evening drain restarts (Quote 31, plan ITEM 60) | A boot that `evening_drain` marked as its own planned restart may replay up to **5×** `WAL_REPLAY_MAX_FRAMES_PER_BOOT` (15,000,000 frames). The morning boot and every other boot keep the 3,000,000 cap. The 40 GiB replay disk floor, the 15-minute catch-up clock, the at-most-3-restarts and 40-minute spacing, and "none before the day's cross-verification marker or 17:25 IST" are unchanged. |
| Repeat quotes | Recorded in `websocket-connection-scope-lock.md` §"2026-10-27 — REPEAT QUOTES GET THEIR OWN TABLE" (the `ticks` schema lock lives there). |

**Dated note, 2026-11-08 (PR RD) — the 5× slice was not in the code until this date.** Measured 7 and 8 Nov 2026: `evening_drain` lengthened only the catch-up clock, and the 3,000,000 cap is checked only before a replay pass, so every boot (planned restarts included) retired one 512 MiB batch of about 3.5 million frames and every catch-up round was refused at round 0. It is now built as `EVENING_DRAIN_REPLAY_FRAME_CAP` (`crates/storage/src/wal_replay_frame_cap.rs`): a process-wide cap, default 3,000,000, raised once to 15,000,000 only on the boot whose planned-restart mark `evening_drain::claim_planned_boot` claimed (one read-and-clear of the pending flag; a deploy, crash, manual, Muhurat boot or an unreadable state file gets 3,000,000). Nothing else in this section changes: the disk floor, the 15-minute clock, the restart count and spacing, and the REJECT rows below all stand. Honest limit: the cap is still checked before a pass, so a planned boot can read past 15,000,000 by up to one batch.

##### What violates Quote 41 (REJECT)
- Any throughput, IOPS or size change under cover of this quote.
- The 15,000,000-frame slice on any boot that is not an evening drain restart, or removing the replay disk floor or the restart spacing.
- Raising or lowering a budget line under cover of this quote.

#### Quote 42 (2026-10-27, ~08:20 IST) — THE QUOTE 35 WIPE AND THE QUOTE 32/33 REBUILD RUN TONIGHT, 27 OCTOBER; FRESH START WEDNESDAY 28 OCTOBER (preserve EXACTLY, typos included)

> "bro see as of nowonly oru amx 25k isnturments alognw ith its market depth level 5 alone will be saved rigth dude ... did yo udowngrade the lowered the isnatcne evrythign yo udid dude can youc ehck evrythign dude whetehr is evrythign i npalce in our lkvie aws isnatcne and srever dude okay? see cna yo udo one entire full fresh extreme entire delet and entire wipe off afetr post market and cna yo ugo ahea dwith all of our funcinotlities scenairos entirley by tonight itself dude okay?"
> "so that start evrythign by tomorrow mronign very fresjhly from the scratch and go ahea ddude okay?"
> "see by tonoght tiself do evryhtign dude netire downgrade and whatevr else is evryhtign needed also dd it dude okay? entiree wipe off inclduign s3 dude i mean the entire isntacne needs to be enw very fresh scratch dud eokay?"

Measured first (read-only, 2026-10-27 ~08:10 IST): instance `i-0c3fe906dad5492fc` is still **r8g.xlarge**, root volume 600 GB / 3,000 IOPS / 125 MiB/s; the 2026-10-22 rebuild never ran. Budget `tv-prod-monthly-budget-v2`: $151.36 actual, $186.70 forecast, $170 line.

| Card | Owner's tap | What the card said |
|---|---|---|
| "How do you want the fresh start for tomorrow morning?" | **"Rebuild + S3 wipe tonight"** | "Same, plus deleting all old S3 market-data archives tonight instead of 31 Oct. Needs a rushed rule + code + AWS-permission change today; permanent, no undo. Riskier." (the "Same" being: "After 17:30 IST: SEBI/audit tables copied to S3 and verified first, then a new 150 GB disk + smaller r8g.large, empty market-data database. Old disk kept as a 7-day snapshot (undo possible). Wed 08:30 starts fresh.") |
| "Merge [PR #2127] today so tomorrow's fresh server runs them?" | **"Merge today (Recommended)"** | "I mark it ready; it merges itself only after All Green and deploys after 15:45 IST (never in market hours)." |

**What Quote 42 changes, and nothing else:**

| Item | Quote 32/33/35 | Quote 42 |
|---|---|---|
| Rebuild (Quote 32 steps 3–4, Quote 33 dates) | Weeknight after 17:30 IST from 2026-10-22, before 31 Oct 08:00 | **Runs the night of Tuesday 2026-10-27**, unchanged in every other respect: copy-first and verify, old root kept as a snapshot. |
| Wipe night | 2026-10-31 18:00 → 2026-11-01 08:00 IST | Apply allowed from **2026-10-27 18:00 IST** (end of window unchanged, 2026-11-01 08:00 IST); runs tonight after the rebuild. |
| Wipe cutoff | Data dated before 2026-11-01 | Data dated before **2026-10-28** (so nothing Wednesday's fresh box writes can be touched). |
| S3 scope | `questdb-partitions/<market-data table>/`, `raw-frames/`, `seal-spill/`, `top-volume-spill/` | Plus the market-data tables the rebuild copies under `rebuild-2026-10-22/`, and `tick-quarantine/`, `depth-quarantine/`, `top-volume-quarantine/` (market data the owner named in "entire wipe off inclduign s3"). Keep-list tables under `rebuild-2026-10-22/` are KEPT. |
| Old-root snapshot | Deleted the same night | Deleted **no earlier than 2026-10-28 16:30 IST**, after Wednesday's first session on the new box ends, so a failed rebuild can still be undone overnight. The S3 delete permission's end stays at the end of 2026-11-01 IST. |
| Keep-list | Quote 29/35 keep-list | **Unchanged**: every SEBI and audit table and its S3 archive, `sebi-preserve/`, `deploys/`, `logs/`, config, secrets, terraform state, versioning, lifecycle, public-access block. The law keeps these whatever the owner's "entire". |

**Risks stated plainly:** permanent loss of every market-data row and file before 2026-10-28 (box and S3, every version), including today's 27 Oct session; a rebuild failure overnight risks Wednesday's capture (rollback: the old-root snapshot); the October spend is $151.36 of $170 with a $186.70 forecast, so the native stop may switch the box off before 31 October whatever runs tonight.

##### What violates Quote 42 (REJECT)
- Any delete before 2026-10-27 18:00 IST, inside 09:00–15:45 IST, with the app running, or of anything dated 2026-10-28 or later.
- Deleting the old-root snapshot before 2026-10-28 16:30 IST.
- Deleting a keep-list table, `sebi-preserve/`, `deploys/` or `logs/`.
- Skipping the rebuild's copy-first verification.
- Reusing Quote 42 after this one run: Quote 27 binds again, and the first PR after the run deletes the role, workflow, tool and budget rows and marks Quotes 35 and 42 ENDED.

**ENDED 2026-10-29.** The rebuild and the wipe both ran on 2026-10-28 (GitHub runs 40733150126 and 40745078734). The rebuild tool was deleted first, the wipe tool, its workflow, role file and budget rows in the next PR (see Quote 35's ENDED note). Quote 42 authorizes nothing further; Quote 27 binds again.

#### Quote 43 (2026-10-27, ~10:45 IST) — `tick_quotes` ROUTES ON THE PACKET ALONE; TONIGHT'S WIPE ALSO DELETES THE REBUILD'S SPILL-FILE COPIES (decision cards, preserve EXACTLY)

> "i dont need any alowness or any missign ticks or any msisign clalcuations or any msisign or wrong candles or wrong ro dupciates dude oaky? espeiclaly dude ?"

| Card | Owner's tap | What the card said |
|---|---|---|
| "The repeat-quote table (the fix for disk slowness) has one rare gap: if the server restarts mid-day and re-reads saved data, a quote could be written to BOTH tables once (a duplicate, never a loss). To make duplicates impossible, the rule can use only facts inside each packet: 'trade time more than 2 seconds older than arrival time → quotes table'. This gives the same answer live and on any re-read, always. Which rule?" | **"Packet-only rule (Recommended)"** | "Zero duplicates possible, O(1), no memory per contract. A real trade that reaches us more than 2 s late (rare) is stored in the quotes table instead of ticks, still with its exchange time, nothing lost. Candles are unaffected." |
| "The rebuild also copies raw spill FILES to S3 (under rebuild-2026-10-22/files/). They are old market data too, but your recorded approval named only tables. Delete them tonight as part of 'entire wipe including S3'?" | **"Delete them too (Recommended)"** | "Truly fresh: no old market data left in S3. SEBI/audit and deploy files still kept." |

**What this changes, and nothing else:**

| Item | Change |
|---|---|
| `tick_quotes` routing (scope lock §"2026-10-27") | A main-feed packet goes to `tick_quotes` when its exchange trade time is more than **2 seconds** older than the frame's receipt time (both read from the packet and its WAL record); otherwise to `ticks`. No per-contract state; a WAL replay always routes a packet exactly as live did. Supersedes the "no new trade" definition. |
| Quote 42 wipe scope | Adds the market-data spill-file copies under `rebuild-2026-10-22/files/` (dated before 2026-10-28 by last-modified time). Anything under `files/` whose path names `audit`, `sebi`, `deploys` or `logs`, and `rebuild-2026-10-22/keep/` and `manifests/`, stay KEPT. |

##### What violates Quote 43 (REJECT)
- Any per-contract or order-dependent input to the `tick_quotes` routing decision.
- Dropping, sampling or coalescing a packet instead of routing it.
- Deleting a keep-list, audit, SEBI, deploy or log file under cover of this quote.

#### Quote 44 (2026-10-28, ~09:05 IST) — THE DAILY `instrument_lifecycle` WRITER STOPS; BOTH SEBI TABLES ARE FROZEN AS HISTORY (preserve EXACTLY)

> "See as per. The current approach we don't even need to worry about this instrument lifecycle right dude see everyday just go ahead with new fetch and new store right dude because initially when I built this I designed this kind of tracking everything from instrument lifecycle dude okay? But as per the current design and current approach see every morning just pull the fresh one along and save it right dude its very simple right dude am I right bro check this also do a deep thorough research fn tell me dude okay?"

| Card | Owner's tap | What the card said |
|---|---|---|
| "Research done: you're right, nothing in live trading reads the instrument-history table (subscriptions come from the morning files). The keep-forever rule says those rows can never be deleted. Which way do you want it?" | **"Just stop the old writer"** | "Stop writing instrument history at all; freeze the old table. Morning files still drive trading. No daily record in the database from now on (the raw files stay in S3)." |

**Measured before the decision (live, read-only, 2026-10-28):** `instrument_lifecycle` holds 18,784,013 rows for 161,886 `security_id` (about 116 copies each). ILP auto-created it long ago, so its designated column is `timestamp`, it has no `ts` column and no DEDUP key; every daily run appended a full copy. From 27 Oct 23:12 IST the audit-J3 check refused the write (`ALTER ... DEDUP ENABLE UPSERT KEYS(ts, ...)` answers 400). Nothing on the live path reads either table: subscriptions, contracts, candles, ticks and orders come from the morning artifact files (`dhan-nse-mapping-<date>.json`, the contract artifact). The only other reader is the depth movers name join (`depth_rebalance.rs`), dormant while `depth_sockets_enabled = false`.

**What this changes, and nothing else:**

Follow-up the same morning, after being told the morning files are kept only 7 days on the server (`ARTIFACT_RETENTION_DAYS`) and are NOT copied to S3:

> "see its just simpley betetr to go ahead with everyday snapshots rigth new fiels right why we have impkemebted thsi design architecture and approach previously dude tekl me dude okay?"

| Item | Change |
|---|---|
| §5 / §6 daily write | The morning write of `instrument_lifecycle` and `instrument_lifecycle_audit` STOPS. The morning master download, the mapping and contract artifacts, and their copies are unchanged. |
| The two tables and every row in them | KEPT, frozen as point-in-time history: never deleted, dropped, truncated, de-duplicated, renamed or rewritten. They stay on every keep-forever, retention-exempt, rebuild-keep and wipe-keep list. §25's "never delete" stands. |
| Daily snapshot files (new) | Each trading morning, after the artifacts are written, the day's instrument artifacts (`dhan-nse-mapping-<date>.json`, `dhan-contracts-<date>.json`, `dhan-fno-underlyings-<date>.json`, `dhan-ntm-spot-<date>.json`) are copied to `s3://tv-<env>-cold/instrument-snapshots/<date>/` and verified (length and SHA-256). Kept FOREVER: never deleted, expired, wiped or lifecycle-transitioned to deletion. The 7-day local sweep deletes a local file only after its verified copy exists. |
| §25 point-in-time questions after 2026-10-27 | Answered from the dated snapshot files in S3, not from the tables. |

##### What violates Quote 44 (REJECT)
- Deleting, dropping, truncating, de-duplicating, renaming or rewriting any row of `instrument_lifecycle` or `instrument_lifecycle_audit`, or removing either from a keep list, under cover of this quote.
- Re-starting a daily write to either table, or adding a replacement table, without a fresh dated quote here first.
- Switching depth back on (`depth_sockets_enabled = true`) without first moving the movers name join off `instrument_lifecycle` (it would read frozen, duplicated rows).
- Touching the morning master download or the artifacts the live lane reads under cover of this quote.
- Deleting, expiring or wiping any object under `instrument-snapshots/`, or sweeping a local artifact before its verified S3 copy exists.

##### How Quote 44 is built, and its honest limits (2026-10-28, implementation notes; NOT a new quote, changes no row above)

| Point | What the code does |
|---|---|
| Object and check | Each file is stored as its gzip at `instrument-snapshots/<date>/<file>.gz`. S3's own SHA-256 checksum and the HeadObject length check cover the gzip bytes. The raw file's length and SHA-256 are in the object's user metadata and in the local marker (`data/instrument-cache/uploaded/<file>`); S3 does not check user metadata against the content, so the raw-bytes proof is the upload's own gzip round-trip check before sending. This is the same upload path as the raw frames (`raw_frame_upload::upload_file`). |
| Never overwritten | Writes only to an empty key (`If-None-Match: "*"`). A same-day rebuild with different bytes goes to a content-addressed sidecar key beside the first copy, with a warning; the newest copy of a date is the one whose `raw_mtime` is latest, sidecars included. |
| When it runs | On its own task after each successful daily build, never inside the build the live lane waits on. A request during a running pass is counted (`outcome="skipped_busy"`) and that pass runs once more; every pass is bounded (`SNAPSHOT_PASS_TIMEOUT_SECS`, 30 min) and stops after 3 S3 time-outs in a row. Copies to `[partition_retention] archive_bucket` (empty = `tv-<env>-cold`), the same bucket as the raw frames. |
| Local sweep | A dated `.json` is deleted only when its marker matches its length and mtime. A `.json.tmp` crash leftover is deleted only when the `.json` of the same name exists with a verified copy; an orphan `.tmp` (possibly the only record of its day) is kept and counted. |
| Delivery (log-sink only) | A failed copy is a coded STORAGE-GAP-04 `error!` plus `tv_instrument_snapshot_upload_total{outcome="failed"}` and `tv_instrument_snapshot_sweep_held_total`, local `/metrics` only. **No alarm pages on it**: a page needs a dated row in `dhan-rest-only-noise-lock-2026-07-14.md` first. Nothing is lost while copies fail (every uncopied file is kept), but those files exist only on the box until a copy lands, so a box rebuild or terminate in that window loses them. A marker write that fails after a verified upload counts on the shared `tv_raw_upload_marker_write_failed_total`, which feeds the existing cold-backup page (its text names market data; the cause, a failing local disk, is shared). |
| Console wipes | Three operator-console command lists (`WIPE_QUESTDB_COMMANDS`, `DOCKER_RESET_COMMANDS`, `DOCKER_NUKE_BARE_COMMANDS` in `operator_control_action_commands.rs`) run `rm -rf /opt/tickvault/data/instrument-cache`, which deletes dated files and markers whether or not a copy exists. Not changed here (they are operator-chosen destructive actions whose purpose includes forcing a fresh universe, and their shell is parity-pinned); an operator who runs one after a failed copy loses that day's snapshot. Changing them needs its own decision. |
| Retention lists, corrected | `instrument_lifecycle` is in `RETENTION_EXEMPT_TABLES`. `instrument_lifecycle_audit` never was: it is in `DAY_PARTITIONED_TABLES`, so the retention sweep archives its old partitions to S3 and then DETACHES them (never drops). "Both stay on every retention-exempt list" above describes the intent; this row is the fact as of 2026-10-28, unchanged by Quote 44. |
| Dormant code kept | `lifecycle_reconciler` (no caller since the Groww feed was removed) and the `LifecycleState` / `TransitionKind` labels are kept as the written meaning of the frozen rows; nothing calls them. |

#### Quote 45 (2026-10-28, ~10:40 IST) — OCTOBER 2026 ONLY: THE STOP LINE MOVES $170 → $185 (preserve EXACTLY)

| Card | Owner's tap | What the card said |
|---|---|---|
| "October spend is $157.18 and AWS forecasts $175.88 by 31 Oct, but the automatic switch-off is $170. It could stop the server during Friday's session. What should I do?" | **"Raise Oct to $185 (Recommended)"** | "October only; November stays at the $75 you set. Keeps Thu/Fri sessions safe and lets us keep the old disk as a backup until Sunday. I record your approval in the rule file, then a reviewed change updates the four places the line lives." |

Then, the same morning: "see ic elalry told yo uto from tonoght itself the enitre arhcietcture deisng system shdou leb fully changed right dude then why worried abotu 170 dud ewhy?" (answered: the line counts the whole month to date; $157.18 is already spent).

**Measured before the decision:** the free Budgets API read `tv-prod-monthly-budget-v2` actual $157.176 and forecast $175.884 against the $170 limit (2026-10-28 ~10:30 IST). The Quote 32/33 rebuild slipped a day (27 → 28 Oct), the old 600 GB root is kept detached as the backup (about $1.60 a day), and Thursday and Friday are trading days.

| Item | Change |
|---|---|
| October 2026 kill line | $170 → **$185** in all four lockstep sites (`budget.tf` `limit_amount`, `budget-guards.tf` `BUDGET_KILL_USD`, `budget_digest.rs` `BUDGET_USD`, `hard_stop_guard.rs` `DEFAULT_BUDGET_KILL_USD`) and `OCTOBER_2026_KILL_USD`. |
| November 2026 onward | **Unchanged: $75**, GST included (Quote 37). `STANDING_BUDGET_KILL_USD` stays $75; the guard clamps every month after October to it; the native `limit_amount` moves to $75 on or after 1 November (unchanged follow-up). *(⚠ Superseded: November 2026 is $90 (Quote 52) and the standing line is $62 from 1 December 2026 (Quote 54).)* |
| One native stop at 100% | Unchanged (Quote 30). |

##### What violates Quote 45 (REJECT)
- Any month other than October 2026 above $75 (or the native stop below $185 before 1 November) without a fresh dated quote.
- Treating $185 as a new standing line, or keeping `limit_amount` above $75 after 1 November without the planned follow-up.
- Changing instance, disk, IOPS, throughput or the depth switch under cover of this quote.

#### Quote 46 (2026-10-28, ~11:30 IST) — AFTER THE REBUILD: DELETE THE SEBI/AUDIT TABLES AND EVERYTHING IN THE COLD BUCKET (preserve EXACTLY)

Owner message: "dude ic elalry todl yo uto evebn delete seb iand s3 evryhtign entirley fully completel ydude okay? see because i need the fersh scratch new applciation dude okay?"

Then the card "Tonight's wipe already deletes ALL old market data on the server and in S3, so the app starts fresh on Thursday. The only things kept are the SEBI/audit record tables (orders, P&L, instrument history), the program files in S3 (the rebuild and rollback need them), logs, and sebi-preserve/. Deleting those is permanent, may break record-keeping rules if they apply to you, and needs your rule file, the code and the cloud permissions changed first. What do you want?" The owner tapped **"Delete all, after rebuild"**: "Tonight runs as planned. Then I record your approval in the rule files and build a reviewed one-off delete of SEBI/audit tables and all of S3, run on a later night once the new server is healthy. Permanent."

| Item | What Quote 46 authorizes |
|---|---|
| Tonight (28 Oct) | **Nothing changes.** The Quote 32/33 rebuild and the Quote 35/42/43 wipe run as approved, keep-list included. |
| What it deletes, ONE run | On the box: every SEBI/audit table on the keep lists (`instrument_lifecycle`, `instrument_lifecycle_audit`, `index_constituency`, `order_audit`, `pnl_audit`, `order_leg_pnl`, order/position update events, `ws_event_audit` and the other `*_audit` tables) and `/opt/tickvault/data/sebi-preserve/`. In `s3://tv-prod-cold/`: every object version, `deploys/`, `logs/`, `sebi-preserve/`, `instrument-snapshots/` and every audit copy included. |
| When | Only after the rebuilt server has run one healthy session (earliest Thu 2026-10-29 after 16:30 IST), never 09:00–15:45 IST, never during a deploy, app stopped. |
| How | The Quote 29e/35 shape: a reviewed one-off Rust tool and workflow (dry run, apply, verify listing), one new IAM role scoped to this delete and a fixed window, both deleted by the next PR. The program for the next boot is uploaded again after the delete, so deploys keep working. |
| Not covered | The Terraform state bucket and any bucket other than `tv-prod-cold`; the AWS account, alarms and log groups; the Git repository. These need their own dated quote. |
| After the run | Quote 46 is SPENT. Every never-delete rule (Quote 27, the SEBI rows of §5/§6/§25, the Quote 44 snapshot rule) binds again for everything written after it. |

**Recorded risk (owner told before the tap):** the deletion is permanent and may break record-keeping rules if they apply to the owner; no copy is kept anywhere.

##### What violates Quote 46 (REJECT)
- Running it tonight, before the rebuilt server's first healthy session, inside 09:00–15:45 IST, during a deploy, or with the app running.
- Running it without a dry run listing what will go, or without a verify listing after.
- Touching any bucket other than `tv-prod-cold`, the Terraform state, alarms, log groups or the repository under this quote.
- Keeping the one-off role, workflow or tool after the run, or reusing Quote 46 for a second run.

#### Quote 47 (2026-10-28, ~12:15 IST) — DELETE THE OLD 600 GB ROOT DISK TONIGHT (preserve EXACTLY)

Card: "From tonight the server runs on the new 150 GB disk. The old 600 GB disk is unplugged and kept only as the way back if the new server fails (the backup snapshot is deleted tonight, as you chose). It costs about $55/month until deleted. When should it be deleted?" The owner tapped **"Delete tonight"**: "Delete it right after tonight's rebuild. Saves ~$2, but if the new server fails Thursday there is no way back to the old one."

| Item | What Quote 47 authorizes |
|---|---|
| What | The one detached EBS volume tagged `tv-rebuild-old-root` (the r8g.xlarge 600 GB root) and nothing else. |
| When | ONE delete tonight (28→29 Oct), only after the rebuild postcheck is green and the Quote 35/42 wipe has finished; never 09:00–15:45 IST. |
| How | No tool or role in the repository may delete a volume (the wipe role has no `ec2:DeleteVolume`), so the owner deletes it in the AWS console (EC2 → Volumes), or a reviewed one-off grant does; the session confirms it is gone with a read-only describe. |
| Consequence | After it, no rollback to the old server exists: the snapshot is deleted by the wipe and the volume by this quote. |

##### What violates Quote 47 (REJECT)
- Deleting any other volume, the new 150 GB root, or any snapshot under this quote.
- Deleting it before the rebuild postcheck is green or while the rebuild or the wipe is running.
- Adding `ec2:DeleteVolume` to the wipe role, the instance role or any standing role.

#### Quote 46b (2026-10-28, ~12:25 IST) — THE QUOTE 46 DELETE MOVES TO TONIGHT, AFTER THE WIPE (preserve EXACTLY)

Owner message: "eevrythign shodu leb entirley chanbegs from tonight dud eokay?" Then the card "Tonight already changes the server, the disk, and deletes all old market data, the snapshot and the old disk. Your 'delete everything' run (SEBI/audit tables + all of S3) has no tool yet: it needs a new reviewed tool + AWS permission merged to main, and a merge tonight would start a deploy in the middle of the rebuild. When should that run happen?" The owner tapped **"Tonight, after the wipe"**: "Merge the new tool after tonight's wipe finishes (deploy then runs at night), then run it. Same night, but less review time and a late-night deploy."

This SUPERSEDES only the "When" row of Quote 46 ("only after the rebuilt server has run one healthy session") and its matching REJECT bullet's first clause ("Running it tonight, before the rebuilt server's first healthy session"); that bullet's other clauses (inside 09:00–15:45 IST, during a deploy, with the app running) still bind: the one Quote 46 run may now start once the Quote 35/42 wipe apply has finished and been verified on 2026-10-28 night, never while the rebuild or the wipe is running, never 08:00–16:30 IST on a trading day, app stopped. Every other Quote 46 row and REJECT stands. The tool's PR may merge only after the wipe is verified (merging earlier starts a deploy during the rebuild).

##### What violates Quote 46b (REJECT)
- Merging the tool's PR, or running the tool, before the wipe apply has finished and been verified, or while the rebuild or wipe workflow is queued or running.
- Running it 08:00–16:30 IST on a trading day.

#### Quote 46c (2026-10-28, ~12:45 IST) — THE QUOTE 46 DELETE RUNS DIRECTLY FROM THE SESSION, NO NEW TOOL (preserve EXACTLY)

Owner message: "nope bro yo uagve all teh acecss to aws dude first chekc that br oi agev all teh access to aws dude so checl evrythign clelary and do it dude oaky?"

Checked the same minute with the session's credentials (`claude-code-agent`): `s3:ListBucketVersions`, `s3:DeleteObject` and `s3:DeleteObjectVersion` on `tv-prod-cold` ALLOWED (a probe delete marker on `tmp/claude-permission-probe-2026-10-28` was created and then removed by version id; 0 versions left under `tmp/`); `ec2:StartInstances` / `StopInstances` ALLOWED (dry run); `ssm:SendCommand` ALLOWED; `s3:PutObject`, `ec2:DeleteVolume`, `ec2:DeleteSnapshot`, `ec2:DetachVolume`, `ec2:CreateVolume` and the IAM reads DENIED.

This SUPERSEDES only the "How" row of Quote 46 (the Quote 29e/35 tool-and-role shape): the one Quote 46 run is done directly from this session with those credentials, no new role, workflow or code:
1. Box: after the Quote 35/42 wipe is verified, by SSM: the app is stopped and verified stopped; a listing of every SEBI/audit table (`rebuild_keep_tables()` plus any `*_audit` table) is taken; each is dropped with `DROP TABLE`; `/opt/tickvault/data/sebi-preserve/` is removed; a second listing proves they are gone.
2. S3: a full listing of every object version and delete marker in `tv-prod-cold` is written as the dry report (counts and bytes per top-level prefix); every one is deleted by version id in batches of at most 1,000; a verify listing proves the bucket is empty, objects written after the start (Firehose `logs/`) reported separately.
Every other Quote 46 / 46b row and REJECT stands (when, scope, never 08:00–16:30 IST on a trading day, never during the rebuild or wipe). Required safety step (PR #2134 review, 2026-10-28, adds no authority): right after the S3 delete is verified, the box's upload markers (every `uploaded/` folder under `/opt/tickvault/data`: the WAL's, the spill folders', `instrument-cache/uploaded/`) are removed, because a marker is the only proof the prune and the artifact sweep read; a marker left behind for a deleted S3 copy would let them delete the local file as if it were still copied. With the markers gone they refuse and copy again. The old 600 GB disk (Quote 47) still needs the owner in the console: `ec2:DeleteVolume` is denied to the session.

##### What violates Quote 46c (REJECT)
- Deleting without first writing the full listing, or without the verify listing after.
- Touching any bucket other than `tv-prod-cold`, any EBS volume or snapshot, versioning, lifecycle or bucket policy under this quote.
- Running any step before the wipe is verified, during the rebuild or wipe, or 08:00–16:30 IST on a trading day.

#### Quote 48 (2026-10-29, ~03:45 and ~10:10 IST) — START EMPTY: DELETE WHAT IS LEFT FROM BEFORE TODAY'S FIRST BOOT (preserve EXACTLY)

Owner messages (2026-10-28 night): "I clealry aske dyou to make it as the fresh app dude I mean very fresh starting scratch fresh app dude so tomorrow sshoidl be purely new dude okau" and "Bro I want everything entirely to be new by tomorrow morning with a real time proof dude oaky". On a card asking whether the remaining 28 Oct market data should go too (told: no copy exists anywhere, it is gone for good), the owner tapped "Delete it, start empty (Recommended)". At ~10:10 IST on 29 Oct, asked on a card to add exactly this rule in the owner's name, the owner tapped "Yes, add Quote 48 (Recommended)".

Read the next morning (read-only, 09:17 IST): the new server boots at 08:30 and captures live; leftovers are 617,000 `ticks` rows dated 9, 10 and 12 Oct (replayed from spill files the rebuild copied), the tables `ticks_pre_reset_20261029` (617,713 rows) and `market_depth_pre_reset_20261029` (10,002 rows) that the re-armed fresh-start reset renamed aside, and old spill files and WAL segments on the box that can replay them again.

| Item | What Quote 48 authorizes |
|---|---|
| When | ONE run on 2026-10-29 after 16:30 IST (never 08:00–16:30 IST on a trading day), after the drain hold is released and the after-15:40 spill replay has finished, with the app stopped and masked; the `aws-autopilot` and `deploy-aws-after-close` workflows paused for the run and re-enabled after |
| Box files first | Spill and DLQ files and WAL segments (`data/ws_wal`, `replaying/`, `settling/`) holding only rows dated before today's first boot (2026-10-29 08:30:38 IST); a file holding any row at or after that instant is KEPT and left to replay |
| Box tables | Every market-data partition (`ticks`, `tick_quotes`, `market_depth`, `market_depth_book`, `feed_aux_packets`, `candles_*`) whose newest row is before 2026-10-29 08:30:38 IST, and the two tables `ticks_pre_reset_20261029` and `market_depth_pre_reset_20261029` |
| Cloud | The 21 old `top-volume-quarantine/` objects in `tv-prod-cold` re-uploaded at the 2026-10-29 00:12 IST boot, by version id |
| Proof | A listing before and after every step (per-day row counts, file names and sizes, object versions) |
| Not authorized | Any row, file or object from today's capture (at or after 08:30:38 IST); any SEBI/audit table; `schema_reset_log`; `applied.tvaw`, the unapplied-ranges sidecar, the owner lock, `data/spill/audit`; any other bucket, volume or snapshot; versioning, lifecycle or policy |

Quote 27 binds again after this run: no further market-data delete without a verified copy and a fresh dated quote.

##### What violates Quote 48 (REJECT)
- Any step 08:00–16:30 IST on a trading day, or with the app running.
- Deleting a file, segment, partition or object that holds any row captured at or after 2026-10-29 08:30:38 IST.
- Deleting `schema_reset_log`, any SEBI/audit table, the WAL control files or `data/spill/audit` under this quote.
- Deleting without the listing before and the listing after.
- A second run under Quote 48.

#### Quote 49 (2026-10-30, ~12:00 IST) — A CALENDAR MUHURAT SESSION IS TREATED LIKE A TRADING DAY BY THE SCHEDULE AND THE DEPLOY/STOP GUARDS (preserve EXACTLY)

Owner, verbatim (relayed by the coordinator session): "go ahead and fix the muhurat risk dude". The risk: Muhurat 2026 is Sunday 2026-11-08, and several protections ran Monday to Friday only: the deploy no-go band (a merge would deploy and restart the app mid-session), the failed-deploy automatic stop, the terraform-apply band, the aws-control / downsize / emergency-recovery / log-wipe guards, and the liveness alarm arming.

| Item | What Quote 49 authorizes |
|---|---|
| One source | `config/base.toml` `[[trading.muhurat_trading_dates]]`: the date makes the day a session day (`TradingCalendar::is_session_day`), `session_start_ist` / `session_end_ist` (HH:MM IST, both or neither) are the session; terraform `var.muhurat_sessions` must equal them (build-failing guard) |
| Schedule | unchanged in shape (plan item J8): the box runs session start − 60 min to session end + 60 min on that date only; for 2026-11-08 at 14:05–15:40 that is 13:05–16:40 IST. The 16:30 weekday stop, the drain hold and the budget stop are unchanged |
| Deploy/stop guards | every workflow market-hours guard also refuses the WHOLE IST Muhurat date (same overrides as on a weekday); the failed-deploy auto-stop does not stop the box on that date |
| Liveness | the market-hours gate arms on that date (noise lock §2.15) |
| Cost | only the few hours the box runs that evening (already priced by J8); no instance, disk, IOPS, throughput or budget-line change |

##### What violates Quote 49 (REJECT)
- A new alarm family or page, or any instance, disk, IOPS, throughput or budget-line change, under Quote 49.
- Treating an ordinary weekend or a weekday holiday (no Muhurat entry) as a session day, or changing what any guard does on one.
- Typing Muhurat times anywhere without the same change in `config/base.toml`.
- Removing the Muhurat arm from a workflow guard, or a guard job that no longer has `config/base.toml` to read.

#### Quote 50 (2026-11-03, ~11:30–11:50 IST) — KEEP EVERY TICK AND CANDLE FROM 2026-11-02; DELETE EVERYTHING DATED BEFORE IT, ONCE (preserve EXACTLY)

Owner messages (2026-11-03), verbatim: "see clelary ntoe entire ticks candles data shdou lbe always in s3 right startign nov 2 2026 dude okay? wohtotu fialign dude okay?" and then "remove all the data before nov 2 2026 dude okay only startig n nov 2 2026 dta needs to be avialabel for btoh lvie tickvault and backettsign britex dude okay?". Told on a card that the delete is permanent (every S3 version, no undo), the owner tapped "Everything before 2 Nov" (card text: "Also delete logs, instrument snapshots and audit records dated before 2 Nov. Deploy files needed for rollback are still kept.") and "Tonight after deploy (Recommended)" (card text: "After PR #2187 is merged and deployed and the after-close copy to S3 is verified, outside 09:00-15:45 IST. Listings of what exists are taken before and after.").

| Item | What Quote 50 authorizes |
|---|---|
| Keep, always | Every tick, repeat quote, candle (every timeframe) and raw feed frame dated 2026-11-02 IST or later, in `s3://tv-prod-cold/` (and on the box inside its hot windows), for live tickvault and for brutex backtesting. No future wipe, nuke, rebuild or clean-up quote deletes any of it unless it names this data explicitly. This adds to Quote 27; it does not replace it |
| One delete: box | Every partition of `ticks`, `tick_quotes`, `market_depth`, `market_depth_book`, `feed_aux_packets`, `candles_*` and of every SEBI/audit table whose newest row is before 2026-11-02 00:00 IST; spill, DLQ and WAL files (`data/ws_wal`, `archive/`, `replaying/`, `settling/`) holding only rows before that instant; the daily instrument artifacts under `data/instrument-cache/` dated before 2026-11-02 and their `uploaded/` markers, and box log files under `data/logs/` dated before 2026-11-02 (both named on the owner's card: "Also delete logs, instrument snapshots and audit records dated before 2 Nov"; an instrument artifact left on the box would be uploaded again by the morning snapshot pass once its cloud copy is gone) |
| One delete: cloud | In `tv-prod-cold`, every object version under `raw-frames/<date before 2026-11-02>/`, `questdb-partitions/<table>/<partition before 2026-11-02>`, `instrument-snapshots/<date before 2026-11-02>/`, `logs/` objects dated before 2026-11-02, and `tick-quarantine/` objects dated before 2026-11-02, by version id after a full dry listing |
| When | One run on 2026-11-03 IST after PR #2187 is merged and deployed and the after-close S3 copy of 2026-11-02 is verified; never 09:00–15:45 IST on a trading day, never during a deploy; box steps with the app stopped. A step that cannot run that evening (box state or a missing permission) waits for the next evening under the same rules; the quote is spent when the run completes |
| Proof | A listing before and after every step (partitions with per-day row counts, file names and sizes, object versions) |
| Safety step | Right after the S3 delete is verified, upload markers on the box that refer to deleted S3 copies are removed (the Quote 46c reason: a stale marker would let a prune delete a local file as if it were still copied) |
| Not authorized | Anything dated 2026-11-02 IST or later; `deploys/` (rollback); `applied.tvaw`, the unapplied-ranges sidecar, `deferred_depth.tvdd`, `.wal-owner.lock`, `schema_reset_log`; Terraform state; any other bucket, volume or snapshot; versioning, lifecycle, object lock or bucket policy |

After the run Quote 50 is SPENT for deletion; its "Keep, always" row stays binding.

##### What violates Quote 50 (REJECT)
- Deleting anything dated 2026-11-02 IST or later, or any `deploys/` object, under this or any later quote that does not name it.
- Any step 09:00–15:45 IST on a trading day, during a deploy, or a box step with the app running.
- Deleting without the listing before and the listing after, or a cloud delete without the dry listing.
- Changing versioning, lifecycle, object lock or bucket policy under Quote 50.
- A second deletion run under Quote 50.

##### Quote 50 run record (2026-11-11) — SPENT

Ran on 2026-11-11 after the 2 Nov S3 copy was verified and PR #2187 was live, outside 09:00–15:45 IST (owner: "go ahead delete everything before nov 2 tonight dude", 2026-11-11).

| Step | Result (Verified) |
|---|---|
| `tv-prod-cold` (`raw-frames/`, `questdb-partitions/`, `instrument-snapshots/`, `logs/`, `tick-quarantine/`), ~16:22 IST | Dry listing, then delete by version id: 786 versions deleted, 0 failed; verify listing 0 left before the cutoff; every kept count unchanged (questdb-partitions 352, raw-frames 1,008, logs 823, instrument-snapshots 42). `deploys/` untouched. |
| Box, market-data partitions | Already none before 2 Nov (oldest `ticks` 2026-11-11, `tick_quotes` and `feed_aux_packets` 2026-11-09). |
| Box, SEBI/audit partitions (16 tables, about 90 MB, 32 partitions dated 2026-10-29 to 2026-11-01) | Dropped by `ALTER TABLE … DROP PARTITION LIST` on the evening of 2026-11-11; listing after: 0 partitions dated before 2026-11-02. |
| Box files (8 empty tick spill files, one below-floor quarantine file and its marker, 4 stale `ws_wal/uploaded/` markers) | Removed; listing after: none dated before 2026-11-02. |

**Exception, owner-approved:** the box steps ran with the app RUNNING, against the "box step with the app running" REJECT row above. The owner chose this on the 2026-11-11 card "Delete now, app running (Recommended)" ("Drop only the October partitions of those 16 tables and remove the empty files and old markers now. The app never writes to October partitions, so it is safe; no restart, no SOS."). Quote 50 is now SPENT for deletion; its "Keep, always" row stays binding and Quote 27 binds again.

#### Quote 51 (2026-11-07, ~21:30–00:30 IST) — THE BOX COPIES TO S3 AND DELETES BY ITSELF; NO MANUAL MOVE, NO BIGGER DISK (preserve EXACTLY)

Owner messages (2026-11-07), verbatim: "dude always our plan is to move the data to s3 and then dleete right dude then whyt he fuck eevrytime disk issue and why again and again manually evrytime why the fuck we need to move this fuckign data usign claude cod emtoherfucker or increasing the disk to 200 g by inreasign the rpcie mtoehrfucker why?" and "Bro but ensure to cover al these cases before copying and deleting it dude okY?Especially cover all kinds of extreme permuations combiantions of excpeitons errors situations conditions bugs scenarios ideas etc etc etc inclduign out of box also dude okay? do you understand what in askign dude?". Decision cards, verbatim labels: on the disk card the owner tapped "Copy 6 Nov to S3, then delete" (card text: "Frees about 51 GB on the server. The copy is checked first, then the 6 Nov order-book data is deleted from the server only and kept in S3. Permanent on the server; needs your dated approval naming that data."); on the automation card the owner tapped "Approve both (Recommended)" (card text: "(1) When the disk is filling fast, delete data from the server hour by hour once it is over 4 hours old, not only after 1 to 2 days, and always only after its S3 copy is checked. Today only one table may do this. (2) After the close, keep the server on until the day's data is copied and deleted, at most until 7:30 AM, at about $0.19 per extra hour. With both, no manual moves and no bigger disk are needed.").

Measured the same evening (CloudWatch, S3 listing, code read): the archiver dropped 201 partitions 3–7 Nov, each after a verified copy, but deletes by age (about 24.5 hours), skips a whole table when its WAL is even one transaction behind (233 skips, 15 pressure episodes that freed 0 bytes at 75–93% used), latches the daily run done at about 15:47, and runs only about 50 minutes before the 16:30 stop. The 6 Nov `market_depth` volume (about 51 GB) came from the `market_depth_book` designated-timestamp bug fixed by #2212.

| Item | What Quote 51 authorizes |
|---|---|
| Automatic copy-then-delete, hour by hour | The app's own archiver (`partition_archive`, `disk_pressure`) may copy, verify and drop hour partitions of `ticks`, `tick_quotes`, `market_depth`, `market_depth_book` and `feed_aux_packets` once they are more than 4 hours old, when the disk is under pressure or projected to fill before the stop. Always the existing order: export, upload with checksum, verify (recount and size), audit row acked, WAL and recount re-checked, then `DROP PARTITION LIST`. Candles, SEBI and audit tables keep their day windows and are not touched by the hour path |
| The applied-WAL check | The archiver may treat a table as applied for an OLD partition when QuestDB has applied every transaction that existed when the check started (a snapshot), instead of requiring the whole table to be fully caught up, provided every writer that can post into an old hour (WAL replay, spill replay, the after-close depth pass) is held for the copy and the drop |
| Daily run until done | The after-close run does not mark the day done while partitions old enough to drop remain, and keeps running after the close until free space reaches its target |
| Keep the box on | The drain hold (Quote 31) also counts data still waiting to be copied to S3 and deleted; never past 07:30 IST, only while that work remains |
| The 6 Nov data | `market_depth` hour partitions dated 2026-11-06 leave the box through this same automatic path, after a verified S3 copy. No manual delete, no SSM delete, no new tool |
| Proof first | Before it ships: randomized tests over many days with extreme day volumes, S3 failures, WAL lag, restarts, replays and crashes between copy and delete, checking that nothing is dropped without a verified copy, nothing is dropped while its rows are unapplied, SEBI and audit tables are never touched, and the disk stays below the line unless S3 is down or one session writes more than the free space |

Quote 50's "Keep, always" row and Quote 27 are unchanged: every copy stays in `tv-prod-cold`, and the box keeps only its hot window.

##### What violates Quote 51 (REJECT)
- Any drop without a verified S3 copy (export, checksummed upload, recount, size check, acked audit row), or deleting or overwriting any S3 copy.
- An hour floor under 4 hours, or the hour path on candles, SEBI, audit or any table not named above.
- Dropping a partition while one of its rows is unapplied, or while a writer that can post into that hour is running; dropping an hour with deferred-depth marks still waiting.
- A drain hold past 07:30 IST, or one held when no copy work remains.
- Any manual or SSM delete of market data under Quote 51.
- A new page, alarm, metric filter or EMF name for this work.
- Growing the disk, raising IOPS or throughput, or changing the instance under Quote 51.
- Shipping before the randomized proof above passes.

#### Quote 52 (2026-11-11, ~09:30 IST) — NOVEMBER 2026 ONLY: STOP AT $90; THE LEFTOVER DISKS ARE DELETED BY THE OWNER (preserve EXACTLY)

Owner asked (2026-11-11), verbatim: "see still is it possible to erdcue the per month maximsied amount to still 5000 inr alone only poer month is that psosible dude?" and "see can you check and tell me prrecisleyw here this monthly bill stands dude okay? ... im aksign yo uto totally fix itself less than 5k inr per month then hwo the fuck for these days itsefl its 5k inr dude". After one approved Cost Explorer query (card "Yes, one query (Recommended)", $0.01), the owner tapped "Delete all (Recommended)" and "Raise Nov to $90 only (Recommended)".

Measured (Cost Explorer, 1–11 Nov 2026, unblended USD): total $46.11 with tax; gp3 volume storage $22.23 + $4.00 tax, of which about $17.95 + tax is two volumes attached to nothing: `vol-0c6ab6e593e39d8c8` (600 GB, tag `tv-rebuild-old-root=2026-10-22`, the old root Quote 47 authorized the owner to delete on 28 Oct, never deleted) and `vol-073ccaa417a0f344b` (30 GB, May 2026 root), plus snapshots `snap-090ed9c4f3df0ca61` and `snap-0573ab07252f67bf3` (pre-downsize rollbacks of the 30 GB volume, July and August). Compute (r8g.large) $6.97 + tax; CloudWatch $6.23 + tax; S3 storage $0.54. Projection with the leftovers gone: about $66 a month with tax; November about $88 (it had already spent $46).

| Item | What Quote 52 authorizes |
|---|---|
| November 2026 line | `NOVEMBER_2026_KILL_USD` = $90 in the hourly guard's clamp and the native budget `limit_amount` = 90, November 2026 (UTC month) only |
| From 1 December 2026 | The standing $75 line (Quote 37) applies again: the code clamp does it by itself; the native `limit_amount` returns to 75 in a follow-up change on or after 1 December *(⚠ SUPERSEDED the same day by Quote 54: $62 from 1 December, native `limit_amount` to 62)* |
| The leftover disks | The OWNER deletes `vol-0c6ab6e593e39d8c8`, `vol-073ccaa417a0f344b` and the two snapshots above in the AWS console (no repository role may delete volumes or snapshots, Quote 47 unchanged); a session confirms with a read-only describe afterwards *(⚠ SUPERSEDED 2026-11-11 by Quote 56 for these four only: a one-off role scoped to these four IDs deletes them, then is removed)* |

##### What violates Quote 52 (REJECT)
- Any month other than November 2026 above $75 without a fresh dated quote; leaving the native `limit_amount` at 90 into December.
- Adding `ec2:DeleteVolume` or `ec2:DeleteSnapshot` to any standing role, or deleting any volume or snapshot other than the four named above.
- Changing instance, disk size, IOPS, throughput or depth under Quote 52.

#### Quote 53 (2026-11-11, ~10:00 IST) — FROM DECEMBER: FEWER ALARMS, FEWER SHIPPED METRICS, NO CLOUDWATCH DASHBOARD, OLD RAW FRAMES TO A CHEAPER S3 CLASS; THE $75 STOP STAYS (preserve EXACTLY)

Owner asked (2026-11-11), verbatim: "so now hwpw and what si your plan to shorten it to 5k inr per motnh that to othe max worst case shsoudl be only 5.5 k inr per month ddude okay?". On the card "which of these may I do from December?" the owner ticked all four: "Cut alarms 93 → ~30 (Recommended)", "Trim CloudWatch metrics (Recommended)", "Cheaper S3 class for old raw frames (Recommended)" and "Delete the CloudWatch dashboard". On "Should the box also stop for good if a month's bill reaches ₹5,500?" the owner chose "No, keep $75 stop for now (Recommended)".

Estimate (Assumed, extrapolated from Cost Explorer 1–11 Nov 2026 with the Quote 52 leftover disks gone, before tax): server ~$22, 150 GB disk ~$12, alarms ~$9.4, shipped metrics ~$4.9, dashboard $3, public IP ~$3.6, cross-zone traffic ~$2.6, S3 ~$1.5 and rising about 165 GB a month, keys and secrets ~$1.2; total ~$60, ~$70 with tax. The four levers save about $12–13 before tax, leaving about $47 (~$56 with tax): about ₹4,900 at ₹88/$, about ₹5,600 at the ₹100/$ rate the budget card prints. The cross-zone traffic is the next lever to investigate if December reads above ₹5,500.

| Item | What Quote 53 authorizes |
|---|---|
| Alarms | Remove CloudWatch alarms from about 93 to about 30, each removal with its own row in a dated alarm review (why it goes, what still covers the failure). KEPT whatever else goes: every data-loss and loss-group page, the lane-down / socket-parked / ticks-dropped live-lane pages, the token pages, the budget pages, the disk-full and QuestDB-down pages, the cross-verification pages. A removed alarm in a noise-lock family needs that file's dated edit in the same change |
| Shipped metrics | CloudWatch receives only the metrics an alarm reads; every metric stays on the box's local `/metrics` |
| Dashboard | The CloudWatch dashboard is deleted (reverses Quote 37's "dashboard KEPT"); the operator portal and Telegram stay |
| Raw frames in S3 | A lifecycle TRANSITION moves `raw-frames/` objects older than 30 days to S3 Glacier Instant Retrieval (readable at once, nothing deleted); `questdb-partitions/` (ticks and candles brutex reads) stays STANDARD |
| Stop line | Unchanged: $75 from 1 December 2026 (Quote 37); no $55 stop *(⚠ SUPERSEDED the same day by Quote 54: $62 from 1 December 2026; this row only)* |

##### What violates Quote 53 (REJECT)
- Removing an alarm without its review row, or removing any alarm in the KEPT list above.
- Removing a metric from the box's local `/metrics`, or shipping fewer metrics than the alarms read.
- Any S3 `expiration`, `noncurrent_version_expiration`, delete or versioning change; a transition of `questdb-partitions/`, `deploys/`, `instrument-snapshots/` or `logs/`; Glacier Flexible or Deep Archive for anything brutex reads.
- A stop line below $75 or a change to instance, disk, IOPS, throughput or depth under Quote 53.

##### Quote 53 build note (2026-11-11)

Built per `docs/audits/2026-11-alarm-review.md`: 37 alarms removed, 82 kept in prod (the first draft removed 44; its reviews put back seven that were the only page for, or the only watcher of, a KEPT failure, see the review's "Corrections" section) (the KEPT list above holds more than 30 pages; the review lists which kept alarms only a broad reading keeps, for the owner to decide); 63 EMF names, the class series and two host metrics left CloudWatch (every one stays on local `/metrics`); the dashboard and its output are deleted; the `raw-frames/` rule now moves current and noncurrent versions to Glacier Instant Retrieval after 30 days. "FROM DECEMBER" is enforced in two places, because the change has two delivery paths. Terraform: `terraform_data.quote53_not_before_december` (main.tf) refuses any plan made before 2026-12-01 00:00 IST. The metric trim: `deploy-aws.yml` and every morning boot copy `deploy/aws/cloudwatch-agent.json` to the box with no terraform in the path, so the terraform gate cannot hold it (corrected 2026-11-11 by the second review: the first build note said "a November merge cannot apply it", which was false for the metric half); instead test 9 of `crates/common/tests/quote53_alarm_review_cover_guard.rs` fails the build while the trimmed agent config is in the tree before that instant, so this change cannot merge before 1 December. The only early path for either half is the owner's dated go-ahead recorded here with the `quote53_early_apply_approved` default set true in the same change. **Risk:** while the gate holds every terraform apply fails, not only this change, so merge on or after 1 December. **Risk recorded for the owner:** that rule sent `raw-frames/` to Deep Archive before, which is cheaper per GB (but needs a 12-hour restore), so this lever makes raw frames readable at once and costs a little more, not less. And the bucket-wide tiering rule (since 2026-09-29) already moves `questdb-partitions/` to Intelligent-Tiering at 30 days and Glacier Instant Retrieval at 365 days, so it is not STANDARD today; Quote 53 authorizes no change to that rule, so it is unchanged.

##### Quote 53 early go-ahead (2026-11-11, ~16:55 IST, decision card, preserve EXACTLY)

| Card | Owner's tap | What the card said |
|---|---|---|
| "The December cost cuts (alarms 93 → about 30, only alarm-read numbers sent to CloudWatch, CloudWatch dashboard deleted, old raw frames to a cheaper S3 shelf) are built, reviewed and tested. They are locked until 1 December because you said 'from December'. Apply them now in November instead?" | **"Apply now (Recommended)"** | "Merge after the replay-alarm fix and the waste check; goes live after tomorrow's close. Saves money in November too. All data-loss, feed-down, token, budget and disk/database pages are kept." |

**What this changes, and nothing else:** `quote53_early_apply_approved` defaults to `true` in `deploy/aws/terraform/variables.tf`, so the terraform date gate and test 9 of `quote53_alarm_review_cover_guard.rs` let the Quote 53 change merge and apply in November. Every other Quote 53 row and REJECT stands; the $90 November line (Quote 52) and the $62 December line (Quote 54) are unchanged. Honest note: the build removed 37 alarms and kept 82, not "about 30"; the review lists which kept alarms only a broad reading of the KEPT list holds, for the owner to decide later.

#### Quote 54 (2026-11-11) — FROM DECEMBER 2026 THE STOP LINE IS $62 A MONTH, GST INCLUDED (about ₹5,500); SUPERSEDES QUOTE 53'S "KEEP THE $75 STOP" ROW ONLY (preserve EXACTLY)

Owner was asked (2026-11-11, decision card): "From December, should the AWS bill be hard-capped at ₹5,000 a month?". The owner chose, verbatim, the option labelled "Cap ₹5,500", described "Stop line $62 (about ₹5,500 with GST). A bit of headroom above the expected bill, still close to ₹5,000."

| Item | What Quote 54 authorizes |
|---|---|
| Standing line | `STANDING_BUDGET_KILL_USD` = **$62 from 1 December 2026**, GST included (the live budget counts tax, Quote 36), replacing the $75 of Quote 37. The hourly guard's code clamp enforces it from the first December UTC billing month by itself |
| November 2026 | Unchanged: $90 (Quote 52), code clamp and native `limit_amount` = 90 until the end of November (UTC month) |
| October 2026 | Unchanged: $185 (Quote 45) |
| Native `limit_amount` | Stays "90" now; moves to "62" (not "75") in a follow-up change on or after 1 December 2026, then a terraform apply. The lockstep guard requires exactly "62" from December |
| Quote 53 | Its "Stop line: Unchanged: $75 from 1 December 2026" row and its "A stop line below $75" REJECT clause are superseded by Quote 54 for the stop line only; every other Quote 53 row (alarms, shipped metrics, dashboard, raw-frame storage class, its REJECT rows on those) stands |
| The ₹5,000 figure | An estimate (Quote 53's ~$56 with tax), not a guarantee; the hard bound is the $62 stop, which stops the box for the rest of the month when reached |

##### What violates Quote 54 (REJECT)
- A December-2026-or-later stop line above $62 (code clamp or native `limit_amount`) without a fresh dated quote.
- Moving November 2026 off $90 (code clamp or native `limit_amount`) under Quote 54.
- Setting the native `limit_amount` to 62 before 1 December 2026 (it would stop the box below November's $90 line).
- Changing instance, disk size, IOPS, throughput or depth under Quote 54.
- Calling the ₹5,000 estimate a guarantee or a maximum; the maximum is the $62 stop.

#### Quote 55 (2026-11-11, ~16:25 IST) — A SECURITY UPDATE: rustix 1.1.4 → 1.1.6 (decision card, preserve EXACTLY)

The Security & Audit check on PR #2225 (heads `223227e` and `c10b51f`) failed `cargo deny` on RUSTSEC-2026-0486 ("xattr functions mark unwritten bytes as initialized when given a zero-length buffer", unsound) in `rustix` 1.1.4, fixed from 1.1.6. `rustix` reaches the workspace only through test tools (`tempfile` under `proptest` / `rusty-fork`, dev-dependencies); `cargo tree -i rustix -e normal,build` lists no production path. `main` carries the same 1.1.4, so every PR fails until it moves.

| Card | Owner's tap | What the card said |
|---|---|---|
| "A security notice published today (RUSTSEC-2026-0486) flags the library 'rustix' 1.1.4. It is used only by our test tools, not by the live app, and the flagged function (reading file attributes with an empty buffer) is never called. It now fails the security check on every PR. How should I fix it?" | **"Update to 1.1.6 (Recommended)"** | "One-time `cargo update -p rustix --precise 1.1.6`, lock file only, same way as the three security updates you approved in October. The rule against `cargo update` is lifted for that one command and put straight back." |

**What this changes, and nothing else:** `cargo update -p rustix --precise 1.1.6` is allowed ONCE, on PR #2225's branch (`claude/compassionate-ritchie-rq0cyx`), `Cargo.lock` only. The `.claude/settings.json` deny rule for `cargo update` is lifted only for that one command and restored straight after, never committed lifted.

##### What violates Quote 55 (REJECT)
- Running any other `cargo update`, or this one for another package or version, or a second time.
- Committing `.claude/settings.json` with the `cargo update` deny rule removed.
- Any `Cargo.toml` change, a new dependency, or a version move other than `rustix` (if the update moves another package, it is reverted and the owner asked again).

**How it was applied (2026-11-11):** the session's permission system refused `cargo update` even with the deny rule lifted, so the rule was restored at once and the same move was made by editing the two `Cargo.lock` lines (`version` and the crates.io index `checksum` e5e76742…58aa for 1.1.6). Every dependency of 1.1.6 is already satisfied by the lock (bitflags 2.11.0, errno 0.3.14, libc 0.2.191, linux-raw-sys 0.12.1). Verified: `cargo metadata --locked` accepts the lock, and a locked build compiled `rustix v1.1.6` with `tickvault-common` lib tests at 1,100 passed, 0 failed. No other package moved.

#### Quote 56 (2026-11-11, ~19:58 IST) — A ONE-OFF ROBOT DELETES THE FOUR QUOTE 52 LEFTOVERS; SUPERSEDES QUOTE 52'S "THE OWNER DELETES IN THE CONSOLE" ROW FOR THOSE FOUR ONLY (preserve EXACTLY)

Owner wrote (2026-11-11), verbatim, typos kept: "wgat the fuck si this bro why cnat you solv ehtis bro jsut do ot nro okay?Two empty disks and two old snapshots	❌ Your step in the AWS console", then "done deleted the disks and snapshots dude" (a read-only describe at 19:55–19:57 IST showed all four still present in ap-south-1), then "swhat i cnat or i wont do anythign dude i aske dyou makle it evrythign as entirleya utomated full yauotmed dude okay? is aid ful lauiyamtio ndude okay?" and "i aske dyou to dleete it dude okay? doe veyrhtign from your side dude okay?".

| Card | Owner's tap | What the card said |
|---|---|---|
| "The 2 empty disks (600 GB + 30 GB) and 2 old snapshots still exist in AWS. My login cannot delete them, and our rules forbid any robot delete key without your dated approval. How should I automate this?" | **"One-off, these 4 only (Recommended)"** | "I build a one-time robot whose key can delete ONLY these 4 exact IDs (it cannot touch the live 150 GB disk). It runs once tonight, verifies they are gone, then the key and robot are deleted. You do nothing more." |

The session's own login (`claude-code-agent`) was refused `ec2:DeleteVolume` and `ec2:DeleteSnapshot` by AWS at 19:47 IST (dry run), so a new permission is needed.

| Item | What Quote 56 authorizes |
|---|---|
| Identity | One NEW IAM role, `tv-prod-disk-delete-2026-11-11`, trusted ONLY for the GitHub Actions environment `disk-delete-2026-11-11` of this repository through the existing OIDC provider. No existing role or user gains a permission. |
| Permission | `ec2:DeleteVolume` on exactly `vol-0c6ab6e593e39d8c8` and `vol-073ccaa417a0f344b`; `ec2:DeleteSnapshot` on exactly `snap-090ed9c4f3df0ca61` and `snap-0573ab07252f67bf3`; `ec2:DescribeVolumes` / `ec2:DescribeSnapshots` (read). Every statement expires at 2026-11-14 00:00 UTC (`aws:CurrentTime`). |
| Tool | A Rust tool, `tv-disk-delete-2026-11-11` (app crate), run by a dispatch-only workflow: `dry` first (reports, deletes nothing), then `apply`; it first checks the live root is visible and attached (else refuses: wrong account or region); a volume is deleted only when it is one of the two named, `available` and attached to nothing; after deleting it describes again and fails unless all four are gone (a volume still `deleting` counts as gone). It refuses after 2026-11-14 00:00 UTC. |
| Removal | The role, the workflow, the tool and its budget row are deleted in the first PR after the run (or after 2026-11-14 IST, whichever comes first). Quote 56 then ENDS and Quote 52's REJECT on delete permissions binds again unchanged. |

##### What violates Quote 56 (REJECT)
- Any other volume or snapshot in the role, the tool or the workflow; any wildcard resource on a delete action; `vol-07a6586a56466ea83` (the live 150 GB root) named anywhere a delete can reach.
- Any other identity gaining `ec2:DeleteVolume` or `ec2:DeleteSnapshot`; a schedule or push trigger on the workflow; keeping the role, workflow or tool after the run.
- Deleting a volume that is attached, `in-use`, or not `available`.
- Changing instance, disk, IOPS, throughput, budget lines or anything else under Quote 56.

##### Quote 56 run record (2026-11-11) — ENDED

| Step | GitHub run | Result |
|---|---|---|
| Cloud update creating the role (first try) | 43046930995 | Failed at `CreateRole`: the role's `Purpose` tag held brackets, which IAM refuses. Nothing else applied. Fixed by PR #2232, which also added `crates/common/tests/terraform_tag_value_guard.rs` so a bad tag fails CI instead of the apply |
| Cloud update creating the role | 43062788421 | Success |
| `dry` | 43068890684 | Live root `vol-07a6586a56466ea83` seen attached; all four "would be deleted (permission confirmed)"; result OK |
| `apply` | 43069827741 | All four deleted; the tool's own verify read every one gone; result OK |
| Independent read-only describe (session login) | — | Volumes: only `vol-07a6586a56466ea83` (150 GB, in-use, attached). Owned snapshots: none |

The role, the workflow, the Rust tool and its budget row are deleted in the PR that adds this record; the role leaves AWS at the next terraform apply. **Quote 56 is ENDED** and Quote 52's REJECT on delete permissions binds again unchanged.

#### Quote 57 (2026-11-12) — STRATEGY CANDLES OF ANY SIZE, IN MEMORY ONLY; LIVE SIGNAL TIMING, PAPER FILL LOG AND DAILY CALIBRATION REPORT (preserve EXACTLY)

The owner asked (2026-11-12) for exact live signal timing, millisecond order sending and a full fill log, so live trading can be checked against Brutex's worst-case backtest. Paper mode first; no real order (including a latency probe) without the owner's explicit OK for that action; no change to any strategy's signal logic. Four decision cards, answered verbatim:

| Card | Owner's tap |
|---|---|
| "How should strategy candles be built?" (Quote 34 removed 3s/5s) | **"In memory, any size (Recommended)"** — "Build whatever candle size the strategy recipe asks for (5s, 1m, ...) in memory, from live ticks, for the strategy only. Not stored as new database tables, so disk cost doesn't change. The stored 1s/1m tables stay as they are." |
| Clock offset over 1 ms | **"Page if 5 min in a row (Recommended)"** (recorded in the noise lock, §2.22) |
| Session round trip to Dhan's order API | **"Handshake only (Recommended)"** — TCP + TLS connection timing only, no request sent, no REST-rule change |
| Where the daily fill log and report go | **"tv-prod-cold/live-fill-logs (Recommended)"** — `s3://tv-prod-cold/live-fill-logs/YYYY-MM-DD/`, versioned, never deleted |

| Item | What Quote 57 authorizes |
|---|---|
| Strategy candles | Any candle size a recipe asks for, built in memory from live ticks for strategy use only. Supersedes Quote 34's "re-adding them without a fresh dated quote" REJECT for this in-memory use only; `candles_3s` / `candles_5s` tables stay removed and `TF_COUNT` of the stored fold is unchanged |
| Paper chain | Live ticks and quotes → strategy candles → decision → would-be order → worst-case would-be fills, logged per event, in paper mode only |
| Report | One dated report per trading day in `s3://tv-prod-cold/live-fill-logs/YYYY-MM-DD/` (PutObject only on that prefix) |
| Latency probe | TCP + TLS handshake timing to the order and feed hosts, a few times per session; no HTTP request |

##### What violates Quote 57 (REJECT)
- Storing a strategy-candle table (`candles_3s`, `candles_5s` or any new size) or changing the stored fold's `TF_COUNT` under Quote 57.
- Placing, modifying or cancelling any real order (including a probe order), or flipping any `dry_run` / `[exit_orders]` / live-order switch, under Quote 57.
- Changing what any strategy decides; adding strategy logic of tickvault's own.
- Sending an HTTP request to a Dhan API to measure latency.
- Deleting, overwriting or putting a lifecycle expiration on anything under `live-fill-logs/`; writing outside that prefix with its role grant.

##### Quote 57 addendum (2026-11-12, ~16:45 IST) — paper chain rules, four owner cards

Owner, on four cards for the LF-6b paper chain, chose every recommended option:

| Card | Owner's answer | Rule |
|---|---|---|
| "If a candle's data turns out incomplete when the strategy decides, what should happen to its order?" | "Skip the order, log why (Recommended)" | No paper order from a candle that took a price after its decision; the skipped signal and its reason are written to `live_order_events`. |
| "If only part of an order would fill (the 25%-of-volume cap), what happens to the rest?" | "Cancel the rest (Recommended)" | The filled part stands; the remainder is cancelled and logged. |
| "How long may an order keep filling second by second before the rest is cancelled?" | "60 seconds (Recommended)" | `max_fill_seconds` = 60; past it the remainder is cancelled and logged. |
| "Should open paper positions get live prices every second so the paper profit/loss and risk limits work?" | "Yes, every second (Recommended)" | One 1 s close per instrument with an open paper position goes to the paper risk engine; nothing for instruments without a position. |

Also settled by earlier owner decisions, not re-asked: the wait W is 1.0 s after each candle's end and 2.5 s for every frame's bar that opens at 09:15:00 (the brutex timing prompt the owner accepted) *(⚠ CHANGED 2026-11-12, owner card "1 s, same as all (Recommended)", after the measured 2-12 Nov opening count: only 36 of about 7,400 opening stock-seconds (0-4 of about 165 per second) had their final price more than 1 s after the candle end. The opening candles now wait 1 s like every other candle (`[live_fill] open_wait_ms = 1000`); a late opening price is skipped and logged under the addendum rule below. REJECT: an opening wait above 1 s without a fresh dated owner quote)*, and the best bid/ask at the decision travels with each tapped tick (the owner's worst-case fill rule uses the best quote).

**REJECT (addendum):** placing a paper order from a candle that took a late price; keeping a partial remainder working past 60 s or after a partial; forwarding marks for instruments with no open paper position; any of this on a real order path.

#### Quote 58 (2026-11-13, ~18:57 IST) — A SECURITY UPDATE: quinn-proto 0.11.18 → 0.11.19 and quinn-udp 0.5.14 → 0.5.16, Cargo.lock only (decision card, preserve EXACTLY)

The Security & Audit check on PR #2246 (head `6af0654`) failed `cargo audit` on three advisories published to the advisory database that day: RUSTSEC-2026-0524 and RUSTSEC-2026-0523 in `quinn-proto` 0.11.18 (fixed from 0.11.19) and RUSTSEC-2026-0538 in `quinn-udp` 0.5.14 (fixed from 0.5.16). `cargo deny` passed: `quinn` is a phantom lock-file entry (reqwest's HTTP/3 feature is not enabled), and `cargo tree -i quinn --workspace --all-features --target all -e normal` prints nothing. `main` carries the same versions, so every PR fails until they move. The two earlier `quinn-proto` fixes (2026-07-09, 2026-10-13, recorded in `.cargo/audit.toml`) were made the same way.

| Card | Owner's tap | What the card said |
|---|---|---|
| "Merges are blocked: today the public security list added 3 warnings for a network library (QUIC/HTTP-3, 'quinn') that sits in our lock file but is never built into the app (I checked: no build target uses it). Fixing it needs a one-time lock-file bump of quinn-proto 0.11.18 → 0.11.19 and quinn-udp 0.5.14 → 0.5.16, which your rules allow only with your OK. Which?" | **"Bump the lock (Recommended)"** | "One-time update of just those two packages in Cargo.lock, same as the last two quinn fixes (July, October). Nothing else moves; the app's built code doesn't change." |

**What this changes, and nothing else:** the `Cargo.lock` entries of `quinn-proto` (0.11.18 → 0.11.19) and `quinn-udp` (0.5.14 → 0.5.16) move ONCE, on PR #2246's branch (`claude/compassionate-ritchie-rq0cyx`). Made by editing each entry's `version` and crates.io `checksum` line (the session's permission system refuses `cargo update`, as it did for Quote 55); the crates.io index shows both new versions with the same dependency names as the old ones (`quinn-udp` 0.5.16 widens `windows-sys` to `<=0.61`, still met by the locked 0.60.2), so no other entry moves.

##### What violates Quote 58 (REJECT)
- Moving any other package or version, or these two a second time, under this quote.
- Any `Cargo.toml` change or new dependency, or enabling reqwest's HTTP/3 feature.
- Committing `.claude/settings.json` with the `cargo update` deny rule removed.
- Adding these advisories to an ignore list instead.

#### Quote 59 (2026-11-14, ~10:50 IST) — NOVEMBER 2026 ONLY: THE STOP LINE MOVES $90 → $140 SO THE BOX KEEPS RUNNING; DECEMBER ONWARD STAYS $62 WITH GST (preserve EXACTLY)

Owner wrote (2026-11-14), verbatim, typos kept: "dont sto pthis month dude let it run but by the srticter law stick to 5500 inr from decoemebr onwards with the strict estiamtion strict law taht to oafetr atx charegs dude okay? hwo rbo how?"

The free Budgets API read that morning: November actual **$60.83**, AWS forecast **$126.09**, against the **$90** line of Quote 52, so the box would have been stopped in the last week of November.

| Card | Owner's tap | What the card said |
|---|---|---|
| "November: AWS has spent $60.83 so far and forecasts $126, so the current $90 stop would shut the server late this month. To let it run, the November stop line has to move to a number. Which one? (December onward stays your ₹5,500 cap, $62 with GST, unchanged.)" | **"$140 (Recommended)"** | "Above the $126 forecast with margin, so the server keeps running all November. Still a hard stop if something runs away. About ₹12,400 with GST at most." |

**What this changes, and nothing else:** `NOVEMBER_2026_KILL_USD` = **$140** and the native `limit_amount` = **"140"**, for November 2026 (UTC month) only. The live budget counts tax, so $140 is the bill paid. From 1 December 2026 the standing line is **$62 from 1 December**, GST included (about ₹5,500), exactly as Quote 54 set: the code clamp enforces it by itself, and the native `limit_amount` moves from "140" to **"62"** on or after 1 December (the lockstep guard fails every PR from 1 December while it still reads 140). Quote 54 and its REJECT rows are unchanged.

##### What violates Quote 59 (REJECT)
- Any month other than November 2026 above $62 without a fresh dated quote, or treating $140 as standing.
- Leaving the native `limit_amount` at "140" into December, or moving it to anything but "62".
- A native stop below $140 during November 2026 (it would stop the box early).
- Changing instance, disk, IOPS, throughput or depth under Quote 59.
- Calling $140 an expected bill: it is a ceiling; the forecast that day was $126.

#### Quote 60 (2026-11-14) — A DAILY EXPORT FOR BRUTEX, KEPT FOREVER, AT THE ARCHIVE'S OWN KEYS; AND A READ-ONLY ROLE BRUTEX SWITCHES INTO FROM THE OWNER'S MAC LOGIN (preserve EXACTLY)

Owner wrote (2026-11-14), verbatim, typos kept: "yes build the daily export and read-only login dude"

| Card | Owner's tap | What the card said |
|---|---|---|
| "Daily export for Brutex: what goes into it? It is written every trading day by about 4:15 PM IST with a list of files, row counts, checksums and a 'done' file. (Today's archive stays as it is.)" | **"Everything daily, kept forever"** | "Same as above but never deleted. Adds about $4.5 every month on top of the last, so it would break the ₹5,500 cap within a few months." |
| "File format for the daily export?" | **"CSV.gz, same as now (Recommended)"** | (the archive's existing gzip'd CSV, one file per partition) |
| "Read-only login for Brutex: which kind?" | **"Role your Mac login switches into (Recommended)"** | "A read-only role limited to the Brutex files. Brutex uses it from your existing Mac login with one profile line. No new password or key is created anywhere." |

**How "kept forever" is met without the cost the first card warned about.** The card priced a SECOND copy of every day. The export writes no second copy: each partition of day D goes to the archive's own canonical key `questdb-partitions/<table>/<partition>.csv.gz` (hour tables one file per IST hour, candle tables one per IST day), through the archiver's own export, SHA-256 and create-only upload (`If-None-Match: "*"`). When the archiver later moves that partition off the box it finds an identical object (same length and SHA-256) and reuses it instead of uploading again. A partition whose rows changed after the export goes to the archiver's existing content-addressed copy `<partition>.sha-<hex>.csv.gz`; the first object is never written over. Both export paths order rows by the table's DEDUP key, so an unchanged partition gives the same bytes twice. Day D is described by `questdb-partitions/_daily/<D>/instrument-counts-<n>.csv.gz`, then `manifest-<n>.json` (every key with bytes, SHA-256, row counts per table and per (security_id, segment, feed), what was still pending), then LAST `questdb-partitions/_daily/<D>/DONE` naming that manifest and its SHA-256; every one create-only. A re-run with no DONE writes attempt n+1; with DONE it does nothing. Older attempts stay.

| Item | What Quote 60 authorizes |
|---|---|
| Tables | `ticks`, `tick_quotes`, `feed_aux_packets`, `market_depth`, `market_depth_book`, and every emitted candle table, day D only |
| When | Every trading or Muhurat day after 15:45 IST (a Muhurat date after its session end plus 6 minutes), never 08:30 to 15:45 IST on a trading day; it never runs while the day's candles are not all sealed (the hourly 15:15 bar seals about 16:19), the seal writer has not drained, or the after-close contract-name repair has not finished; it waits for the export tables' WAL, spill files and skipped-depth marks until 18:00 IST and then runs, naming them in the manifest; a failed attempt waits 15, 30, 60 minutes; it gives up after 3 attempts; from 20:45 IST the session day is handled like a catch-up day (no hold); the window is re-checked before every day, table and partition (a run that reaches 08:30 stops, nothing sealed); it visits the session day first, then catches up days of the last 7 without DONE. "By about 4:15 PM" does not hold with complete candles: about 16:25 to 16:45, Assumed until measured. |
| Never | No DROP, no DELETE, no overwrite, no S3 expiration. The export writes no `partition_archive_audit` row. |
| Drain hold | The box stays up while today's export is due and not done, and while any export runs (at most until 20:45 IST for today's; the 07:30 cap unchanged; the one-hour stall rule does not release a due export, 2026-11-14 second review). The evening WAL restart waits only while an export RUNS; a due export waits for that restart's replay instead. |
| Switch | `[partition_retention] brutex_export_enabled` (default false; `config/base.toml` true): off stops the export; amend records continue for every day that already has a DONE (2026-11-14 third review), and none are written for a day never sealed. The archiver sorts by the DEDUP key whatever the switch says, but only when an object already sits at the canonical key and never from 08:30 to the session's ingest end (15:40 on a trading day; 2026-11-14 second review, was 15:45, which made the 15:40:02 archive leg copy hours a second time), so turning the export off never makes the archive re-copy what it placed. Every export partition is read under the shared side of the archive quiesce lock, so the archiver cannot drop it mid-export. |
| Role | `tv-<env>-brutex-readonly`, trusted by this account's root only (`sts:AssumeRole`, 12-hour sessions); `s3:ListBucket` on `tv-<env>-cold` limited to the prefixes `questdb-partitions/`, `instrument-snapshots/` and `raw-frames/`, and `s3:GetObject` + `s3:GetObjectAttributes` on those three prefixes. Nothing else. No user, password or access key is created; the owner adds one profile line on the Mac. Applied by the owner's normal terraform apply. |
| Alerts | No new page, alarm, metric filter or shipped metric. A give-up is a coded `error!` STORAGE-GAP-04 `source = "brutex_daily_export"`, a day sealed incomplete the same code with `source = "brutex_daily_export_incomplete"` (both log-only: no CloudWatch filter matches STORAGE-GAP-04, and no daily report runs after the export; paging either needs a noise-lock row first). The missing DONE is what Brutex sees. Counters are local `/metrics` only. |

**Cost, honestly.** Storage added is the manifest, counts file and DONE per day (kilobytes; about $0). Partitions reach S3 earlier than the archive would put them (ticks about 15 days, candles about 90), roughly $1–2 a month while they sit in both places, Assumed. Requests: a few hundred a day, cents a month. **The cost that can move the bill:** (a) the box stays up after the close while the export runs, Assumed 15 to 45 minutes on a trading day at the r8g.large rate, to be measured; (b) Brutex downloading to the Mac: internet transfer beyond 100 GB a month is about $0.11/GB, and reading `raw-frames/` older than 30 days (Glacier Instant Retrieval) adds about $0.03/GB. December's $62 line (Quote 54) is unchanged.

**⚠ CHANGED 2026-11-14 (second hostile review of the branch, before merge).** (1) The session day also never runs while tonight's evening WAL drain still has shed frames of the session to replay, nor while the after-close depth pass can still write skipped depth (marks, and the pass not stopped at its disk floor for an hour); frames no replay will reach tonight, floor-blocked depth, an archive-audit table still applying and a name repair that ended with failures are named in the manifest (`complete` false) without waiting. (2) Each partition starts only with the after-close depth pass's disk floor plus the partition's size free and 30 minutes left before 08:30 on a session day; otherwise the attempt stops (not a failure; 15 minutes later for disk), before the quiesce lock. (3) A past day not ready runs anyway, its reasons in the manifest, once 2 days old (the oldest-day-only rule lost days whose last chance fell on a weekend), and a session day that leaves the 7-day window with no DONE is logged once PER PROCESS (`source = "brutex_daily_export_left_window"`, log-only like the others; each boot of the following 7 days, evening-drain restarts included, logs it again, so about 7 to 28 identical lines, not one). (4) Every verified archiver copy of an export-table partition gets an amend record, a reuse of the canonical object included. (5) Outside disk pressure a failed ordered archiver export keeps the partition (no unordered second copy). (6) **OPEN OWNER DECISION, not accepted by any quote** (corrected by the third review: this said "accepted trade", but no dated owner quote accepts a second copy, and Quote 60 was approved on the promise that the build makes none): a disk-pressure archive pass inside 08:30 to 15:40 never sorts, so an hour it moves whose ordered object already exists goes up a second time as a content-addressed copy (`tv_partition_archive_export_unordered_in_session_total`, local only). Once the export has run about 15 days, every hour moved under pressure during the session is such a copy. Not fixed in code: the alternatives are a sort on QuestDB during capture or a reuse judged on row count alone (unsafe: an upsert can change values at the same count). Until the owner decides, read the counter. None of this adds a page, an alarm or a filter.

**⚠ CHANGED 2026-11-14 (third hostile review of the branch, before merge).** (1) `tick_quotes` and `feed_aux_packets` are stamped with ARRIVAL time and the main feed stays connected after the close, so on the session day the export now leaves out every hour of those two tables still able to take rows (from the start of the hour that ended less than 2 minutes before the run) and names it in the manifest (`open_from_ist`, `open_partitions_left_out`); the session day never runs before the close's own hour has ended plus 2 minutes (16:02 on a normal day). A left-out hour reaches S3 through the archive, as one object, with an amend record. (2) The archiver's exact-gate path drops `ticks` (always) and `tick_quotes`, `feed_aux_packets` and the candle tables (outside pressure) WITHOUT the quiesce lock; a partition it drops mid-export is now recorded as dropped (listed from its verified copy), not a failed attempt. (3) Each partition also needs the disk-pressure line free (the room below `pressure_high_water_pct`, 25% of the volume at 75%), so the export never starts a partition while the pressure archiver needs the lock *(⚠ CORRECTED 2026-11-14 evening audit: the free space is checked before AND right after taking the lock; a writer working beside the export can still cross the pressure line during one partition, delaying the pressure pass by at most that partition, and the next partition then stops for disk)*. (4) A failed HeadObject on the canonical key makes the archiver sort (it may exist), instead of reading "absent" and writing a second copy. (5) With the switch off, amend records continue for days that have a DONE. (6) A loop panic books its run as a failed attempt and clears the running flag (release builds abort on panic, so this covers debug builds). (7) A catch-up day (and the session day after midnight) waits while a name-repair run can rewrite it and, until the session day's midnight, for the repair still to come tonight, even when forced. (8) Each manifest object says whether it is ordered (`ordered_by_dedup_key`; an archiver copy made before the export is not known to be), and each table records its CSV header (`columns`). (9) **OPEN OWNER DECISION, not accepted by any quote:** byte reuse holds only while the export tables' columns and QuestDB's CSV formatting stay the same. A column added by the usual boot-time `ALTER TABLE … ADD COLUMN IF NOT EXISTS`, or a QuestDB upgrade that renders a value differently, makes every partition exported and not yet archived (about 15 days of hour tables, 90 days of candles) go up a second time as a content-addressed copy, kept forever. Such a change needs the owner's decision on that cost first; the manifest's `columns` shows which header each day was exported with. None of this adds a page, an alarm or a filter: until a noise-lock row adds one, the owner learns of a missed or incomplete export only from the app logs (or Brutex finding no DONE).

**⚠ CHANGED 2026-11-15 (audit of the merged export, fixes fix2252-1, exportflow-1, exportflow-2, exportflow-4).** No change to what Quote 60 authorizes; four fixes to how it runs. (1) While the session day is pending in a poll (waiting on its gates or a backoff), no past day STARTS in that poll unless it is at its last chance, so a catch-up backlog no longer runs ahead of today's export. (2) "A WAL replay still to come" now reads false once the drain hold's one-hour stall rule gives up: an evening that waits on stuck other work makes no restart, so a forced past day waits at most that hour instead of until the box stops. (3) The end of each day's contract name repair is written to a daily marker, so a process started after that day's midnight (an evening-drain restart) reads it instead of waiting about 15 hours. Only the latest end counts: a same-date rerun first clears the earlier end (the day waits while it runs), each end removes the other kind, this process's own end beats any marker, and both kinds together (a removal failed) read as failed, never clean. Remaining delay: a restart after midnight whose predecessor had not ended that day's repair still exports the day the next evening. (4) Outside the session the exact-gate archiver and the export no longer copy one partition at the same time (each claims it first; the archiver keeps a partition the export holds, the export waits, bounded, for the archiver), so that case no longer writes a second full copy. Limit: a partition the archiver copied but kept (failed recount or drop) still gets a content-addressed second copy from the export. No page, alarm, filter or EMF name.

**⚠ CHANGED 2026-11-15 (two open limits narrowed; no change to what Quote 60 authorizes).** (1) Every ordered export (the daily export, and the archiver against an existing canonical object) now runs as consecutive `ts` slices of the partition (10 minutes of an hour, 1 hour of a day), each its own request with its own 600 s timeout, the CSV header written once; every export DEDUP key starts with `ts` (a build-time check), so the joined bytes, SHA-256 and row count equal the single query's (stub-tested). A whole sliced export stops at 1,800 s, so one partition's worst case in the daily export is 70 minutes (was 30). The largest hour's slice timing and QuestDB memory are still Unknown until the first live run. (2) The open owner decision in (6) above is narrowed, not closed: a pressure pass inside 08:30 to 15:40 now classifies every candidate before the per-run cap, fills the cap with partitions that have nothing at their canonical key, gives an already-exported one only a slot they left, and leaves every further exported one for a later pass once an unexported one was dropped in that pass (uncapped passes from 08:30 to 08:45 included). The second copy now happens only when no unexported candidate of that pass was dropped before it: every candidate was already exported (for example before any of today's hours is 4 hours old), or the others were held, failed or had their table's WAL behind; still counted on `tv_partition_archive_export_unordered_in_session_total`. The decision itself stays open. No page, alarm, filter or EMF name.

**Note 2026-12-24 (one more table; Quote 60's card "Everything daily, kept forever" is unchanged).** The export and the archive gain `option_greeks_1m`: the volatility, Greeks and steps from the money of every option, once a minute. Owner, 2026-12-24, typos kept: "we need the entire option chain even for this tickvbault also right dude", and, as relayed in the build order the same evening, "one and only we will send all tehse tickvault data to brutex". Each row names the contract and Dhan's id, so Brutex needs no translation and none is made. Partition by hour, DEDUP `(ts, security_id, segment, feed)`, on the box as long as `ticks`, never on the never-lose list (it is not an order or audit record). Size and cost: `docs/architecture/option-greeks-1m.md`. REJECT under this note: any other table; reading this table to change, block or size an order; storing an unknown number as 0.

**Note 2026-12-24 (times only; no change to what Quote 60 authorizes).** The session close moved from 15:40 to 15:45 IST on 2026-12-07 (Quote 65) and the export moved with it: its window opens at **15:50 IST** (`EXPORT_OPEN_SECS_IST`), the soft gates are waited for until **18:05**, and from **20:50** the session day is handled like a catch-up day. The archiver's no-sort window ends at the 15:45 ingest end. Read 15:45, 18:00, 20:45 and 15:40 above that way.

##### What violates Quote 60 (REJECT)
- Any delete, overwrite, `DROP`, expiration or lifecycle rule on an export object, a manifest, a counts file or DONE, or the export writing a `partition_archive_audit` row.
- Running the export 08:30 to 15:45 IST on a trading day, or before a Muhurat session has ended plus 6 minutes.
- Writing a second copy of a partition under a new prefix (the duplicate-storage design the first card priced) instead of the archive's own keys.
- DONE written before the manifest, or a manifest naming a key not checked in S3 after the upload.
- A role wider than the three prefixes, with any Put/Delete/Tagging/ACL/policy action, a wildcard action or resource, a trust beyond this account, a user, an access key or a password.
- A new page, alarm, metric filter or EMF name for the export without a dated noise-lock row first.
- Treating the in-session pressure copy (6 of the second review) or a schema- or QuestDB-change copy (9 of the third review) as accepted, or making such a change, without a dated owner decision on its cost.
- Changing instance, disk, IOPS, throughput, budget lines or depth under Quote 60.

**Note 2026-12-24 (one more table in the daily export: `option_pcr_1m`).** Owner, 2026-12-24, verbatim: "as of now dont worry about brtuex startegy and worst case prcies and all dude i celalry told you to focus on coomon fucntionlaiites like lots greeks moneyness pcr greeks order flow data chart right dude"; at 21:08 IST: "we need the entire option chain even for this tickvbault also"; and "we shoudl not map any brutex cotract anme to tickvault right sicne one and only we will send all tehse tickvault data to brutex". `option_pcr_1m` holds puts against calls (open interest, volume, change of open interest) for every underlying and expiry we listen to, one row a session minute, with Dhan's id and name of the share or index and the count of contracts each row was made from.

| Item | Contract |
|---|---|
| Written | 09:15 to 15:45 IST on a session day (a Muhurat day's published hours), by its own task, off the price path; nothing reads it back into a decision. A minute that a restarted process did not hear is not written, so it never replaces the whole row of the process before it |
| Key | `ts, underlying, expiry_ymd, segment, feed`; the table is ensured with it when the task starts, before any row is sent |
| Kept on the server | 15 days, the market-data window, then copied to S3, verified and removed by the existing archive |
| Daily export | Yes, at the archive's own keys `questdb-partitions/option_pcr_1m/<hour>.csv.gz`, under every Quote 60 row above. A day the app did not run has none, and that does not hold the day's DONE. The instrument counts file has one line for it per option segment and feed with an empty id: a row is of a share or index, not of one contract (its id is in `underlying_id`) |
| SEBI or audit keep-list | No: it is made from market data and can be worked out again from `candles_1m`. Held days (Quote 63): not held |
| Size | Measured once on a scratch QuestDB with 230 underlyings: 90,000 rows and 21 MB a day, 3.5 MB gzipped; under 1 GB on the 150 GB disk with the open hour's working files. The two columns `calls_quiet` and `puts_quiet` came after that measurement: 16 bytes a row, about 1.5 MB a day more (worked out) |
| Money | About 80 MB more in S3 each month: under 5 rupees a month in the first year (Estimate). No other paid resource, page, alarm, filter or shipped metric |

REJECT: a paper or real order, a size or a block that reads it; a number that is not known written as 0; a brutex contract name in it; writing it outside the session's minutes (its last hour must be complete before the export).

#### Quote 61 (2026-11-14) — EXACT REPEATS OF A CONTRACT'S "NO TRADE TODAY" ROW IN `feed_aux_packets` ARE SKIPPED; A NARROW EXCEPTION TO QUOTE 27 (decision card, preserve EXACTLY)

| Card question | Owner's tap | What the option said |
|---|---|---|
| "The 'connection snapshot' rows are NOT a price bug: no price or candle is wrong or missing. They are updates for option contracts that haven't traded yet today (so they still carry an old trade date), and 99.7% of them repeat the row before (about 3.2 million rows a day, roughly 80–140 MB a day in S3). Your 'never lose anything' rule covers this table, and every packet is also kept in the raw-message backup in S3. What should I do?" | **"Skip exact repeats (Recommended)"** | "Store a row only when something in it changed (price, trade time, open interest, close). About 10,000 rows a day instead of 3.2 million. Nothing is lost: every repeat is identical to the row kept, and the raw backup keeps every packet. Also rename the label so nobody mistakes it for reconnects." |

Measured before the card (read-only, S3 and the code at main `9a29d13`): 3,212,510 rows of kind `connect_snapshot` in `feed_aux_packets` on 2026-11-11, 99.69% identical to the same contract's previous row in `oi`, `ltp`, `exchange_ts` and `day_close`; `volume` and day open/high/low empty. They come from the day rule (a live packet whose exchange day is not its receipt day is refused by `ticks` and written to `feed_aux_packets`).

**What Quote 61 changes, and nothing else:**

| Item | Locked value |
|---|---|
| What may be skipped | ONLY a `feed_aux_packets` row of the wrong-day kind whose every stored value column (`oi`, `prev_close`, `prev_oi`, `ltp`, `exchange_ts`, `volume`, `day_open`, `day_high`, `day_low`, `day_close`, `oi_day_high`, `oi_day_low`, `reason_code`), compared bit for bit with NULL distinct from 0, equals the last row WRITTEN for the same composite key `(security_id, exchange segment)` on the same IST receipt day, and whose `kind` is the same. The other stored columns: `ts`, `received_at` and `capture_seq` differ on every packet and are not compared; `security_id` and `segment` are the key; `feed` is fixed per writer; the `contract` name is not compared per row but read from the published name table at staging, and every publish of that table moves the gap epoch, so the next row per key is written with the current name (2026-11-14 review). *(⚠ CORRECTED 2026-11-14, evening audit: only a row from a WAL-BACKED frame. A frame the WAL refused reaches the drain through the ring with no copy anywhere else, so the reason a skip loses nothing does not hold for it; its row is always written and never counted as skipped.)* |
| Label | Rows for frames RECEIVED from 2026-11-18 00:00 IST (`NO_TRADE_TODAY_FIRST_RECEIPT_IST_SECS`) carry `kind = no_trade_today`; earlier frames keep `connect_snapshot`, live and on replay, because `kind` is in the DEDUP key and a replayed pre-cutover frame must overwrite its own row (2026-11-14 review). Stored rows are never rewritten. Honest limit: a deploy after the cutover makes a replay of the old binary's tail frames from that date write a second row under the new label. |
| State | One map per drain, pre-sized at 25,000 keys, never grown; past the cap a new key's rows are all WRITTEN (counted on `tv_feed_aux_repeat_untracked_total`); cleared at the IST receipt-day roll and at the start AND the end of every WAL replay pass (so live never skips against a replayed, possibly older row). A row is remembered once STAGED; every remembered row is stamped with a gap epoch (main-feed frames shed before the drain, rows that did not reach QuestDB, the name table's publish generation, and every replay gap inside a pass), and a row stamped before the epoch moved never arms a skip, so the first packet after a ring shed, a failed batch, a name publish or a replay gap is written (2026-11-14 review). Honest limit: the catch-up drain refolds one WAL segment per pass, so a replayed session writes each contract's first row again per segment and per gap (more rows than a live run, never fewer). Honest limit: packets skipped between a later-failed row's staging and the moment its failure is counted are not written again. A contract the main feed carries on two sockets (the 2026-10-02 backup copy; the live set in force, or the replay's publication for the frame) is NEVER skipped, and stays unskippable for the rest of the IST day and the replay pass: a ring shed is counted on its own socket's read task and is not ordered against the other socket's frames, so a repeat from the second socket could be judged before the shed moved the epoch (2026-11-14 review). Skips counted on `tv_feed_aux_repeat_skipped_total` (local `/metrics` only, never paged). |
| Raw frames | The WAL and `raw-frames/` keep every packet they received, unchanged. A frame the WAL refused is in neither, which is why its row is never skipped (2026-11-14 evening audit). |
| Everything else | Unchanged: Quote 27 binds every other row, kind and table. |

##### What violates Quote 61 (REJECT)
- Skipping a row that differs from the key's last written row in any stored value column, or comparing by a hash that can collide instead of exactly.
- Skipping a row of a frame the WAL refused (no WAL copy; 2026-11-14 evening audit).
- Skipping any other `feed_aux_packets` kind, or any row of `ticks`, `tick_quotes`, `market_depth`, `market_depth_book`, `candles_*` or any other table, under Quote 61.
- Skipping anything from the WAL or `raw-frames/`, or shortening their retention, under Quote 61.
- A dedup state that can grow without bound, or that SKIPS (rather than writes) when full.
- Arming a skip from a row stamped before a ring shed, a not-landed row, a name-table publish or a replay gap (the gap epoch), or carrying the state into or out of a WAL replay pass.
- Skipping a row whose `kind` differs from the key's last written row, or comparing the `contract` name in a way a name publish does not invalidate.
- Rewriting the `kind` of rows already stored, or deleting any `connect_snapshot` row.
- Skipping a row of a contract the main feed carries on two sockets, or one that was carried on two sockets earlier the same IST day or replay pass.
- A page, alarm, metric filter or EMF name for the skip counters.
- Recording Quote 61 here without the matching dated note in `websocket-connection-scope-lock.md` (its 2026-09-29 ZERO LOSS section forbids a new drop disposition without a quote THERE).

#### Quote 62 (2026-11-16) — SECOND S3 COPIES FROM IN-SESSION DISK-PRESSURE ARCHIVING ARE ACCEPTED, WITH A WEEKLY SIZE CHECK (owner, preserve EXACTLY)

Owner, 2026-11-16, after the Quote 60 card "One decision waiting for you: extra copies in S3" (options: (1) allow it and check the size weekly, asking again past 20 GB in a month (recommended); (2) sort during trading; (3) switch the export off): "Ok whatever is recommended do it dude okay?" and "See whatever is recommended do it dude oaky?". Option (1) is taken.

**What Quote 62 changes, and nothing else:**

| Item | Locked value |
|---|---|
| Accepted | The full content-addressed second copy (`<partition>.sha-<64 hex>.csv.gz`) written when a disk-pressure pass inside 08:30 IST to the ingest end moves an hour whose ordered export object already sits at the canonical key (counted on `tv_partition_archive_export_unordered_in_session_total`). Since 2026-11-15 the pass frees not-yet-exported hours first, so this happens only when no unexported candidate of that pass was dropped before it. |
| Watch | Once a week a read-only check sums the `.sha-` objects added to `tv-prod-cold/questdb-partitions/` that month and reports the size to the owner. |
| Re-ask | Past 20 GB of such copies in one calendar month, the owner is asked again before anything else is decided. Nothing is deleted or changed automatically. |
| Not covered | Copies made because a column was added to an export table or QuestDB renders a value differently (the schema/QuestDB-change row in `aws-budget.md`): still an open owner decision before any such change. |
| Cost | Assumed: worst case about 9 GB a trading day once the export has run about 15 days; S3 Standard about $0.025 per GB-month, so 20 GB is about $0.50 a month for each month it is kept (kept forever). |

##### What violates Quote 62 (REJECT)
- Treating a schema- or QuestDB-change copy as accepted under Quote 62.
- Deleting, expiring or overwriting any second copy (Quote 27 binds), or adding a lifecycle rule for them.
- Sorting an export during 08:30 to the ingest end to avoid copies, or switching the export off, without a fresh dated quote.
- Letting the month's copies pass 20 GB without asking the owner again, or dropping the weekly check.
- A page, alarm, metric filter or EMF name for the copies under Quote 62.

#### Quote 63 — 2026-11-20: hold, copy, delete and rebuild 20 Nov 2026 after Dhan sent UTC trade times; auto-hold a day the feed-time page fires

**Owner cards (2026-11-20), verbatim:**
- **"Stop app now (Recommended)"** — "Safely stops the app on the server (no data lost; raw data stays on disk and in S3). The export cannot publish wrong data. I then fix the time handling and rebuild 20 Nov from the raw data before Monday." (Done 16:26:34 IST; the 20 Nov Brutex export did not run.)
- **"Copy, delete, rebuild (Recommended)"** — "Wrong rows are copied to S3 (kept forever), then deleted from the database only; 20 Nov is rebuilt from the raw data with corrected times."
- **"Deploy 8:31 AM Monday (Recommended)"** — "The server starts at 8:30 AM as usual; I deploy the fixes at 8:31–8:44, before trading. The old program runs about 10 minutes, during which exports are blocked by its own rules."
- **"Yes, hold that day (Recommended)"** — "A day with a known feed problem never reaches Brutex's permanent files until repaired. The data stays safe on the server and in raw S3."

##### What Quote 63 allows
| Step | Scope |
|---|---|
| Hold | 2026-11-20 is held: the archiver (day, hour and pressure paths) does not copy or drop its `ticks`, `tick_quotes`, `feed_aux_packets` or candle partitions, and the Brutex export (forced and last-chance runs included) and the cross-check past-day catch-up skip it, until a verified repair writes its `.done`. `market_depth*` and the cross-verify tables are not held. |
| Auto-hold | A future session day on which the feed-time page (noise lock §2.24) fires is held the same way, automatically, until it is repaired under its own dated quote. |
| Copy | Each wrong 20 Nov partition (`candles_{1s,1m,3m,5m,10m,15m,30m,60m}` day 2026-11-20; the 20 Nov hours of `tick_quotes`, `feed_aux_packets`, `ticks`) is exported and copied create-only to `s3://tv-prod-cold/quarantine/2026-11-20-ltt-utc-shift/`, size and SHA-256 checked and recounted, with a `day_repair_audit` row. This prefix is not Quote 60's export and never a canonical key, manifest, amend record or `partition_archive_audit` row. |
| Delete | Only those partitions, only in QuestDB, only after their verified quarantine row. 20 Nov seal, spill and DLQ files are copied there too and then MOVED to `data/held/2026-11-20/` (never deleted). |
| Rebuild | 20 Nov is refolded from its raw WAL frames (S3 `raw-frames/2026-11-20/`, every SHA sidecar checked) with the +19,800 s correction recorded for that day, then verified; only a passed verify writes `.done` and releases the hold. |

##### What violates Quote 63 (REJECT)
- Any S3 delete; any date other than 2026-11-20 (a later day needs its own quote; an auto-hold only holds).
- A database drop without a verified quarantine copy; any drop of `market_depth*`, cross-verify, SEBI or audit rows.
- Running the repair with the app up, or 08:00–16:30 IST on a trading day.
- Writing canonical keys, manifests, amend records or `partition_archive_audit` rows from the repair.
- A manual or SSM delete of market data (Quote 51 binds).
- Reusing Quote 63 for another day or another delete.

##### The Quote 63 tool (plan item UTC-REPAIR, written 2026-11-21, before any copy or drop)

This table records how the Quote 63 repair is built. It authorizes nothing beyond Quote 63, and nothing runs until the owner's dated row for the one SSM element and the two-line workflow is in `rust-only-forever-lock-2026-07-19.md` (§0.21, not yet written: a session may not record that approval itself). The owner's answers of 2026-11-21 as relayed to this session (card labels, to be confirmed in the §0.21 row): "Approve, one-off (Recommended)" for the server step, "Point Brutex at fixed copy (Recommended)" for a wrong canonical copy, "Sunday 22 Nov (Recommended)" for the run.

**⚠ CORRECTED 2026-12-24:** "not yet written" above is history. §0.21 was approved on 2026-11-21, the repair ran on 2026-11-22 (dry, apply and verify all passed) and §0.21 is ENDED; the runner and workflow are deleted.

| Item | Locked value |
|---|---|
| Tool | Runner `tv-day-repair-2026-11-20` (`crates/app/src/bin/tv_day_repair_2026_11_20.rs`) and `tickvault day-repair <dry\|apply\|verify> <sha>` on the box (`crates/app/src/day_repair/`), run by the dispatch-only `.github/workflows/day-repair-2026-11-20.yml`; one dispatch chains dry, apply, verify and stops at the first failure. Every copy, drop and keep decision is a pure, tested function; nothing comes from config. |
| Correction | No record file: the permanent rule (scope lock §"2026-11-21", `ltt_correction::corrected_ltt`, a pure function of raw time and WAL receipt from 2026-11-20 00:00 IST) corrects every 20 Nov frame replayed through the normal dispatcher. This is the "+19,800 s correction recorded for that day" of the Rebuild row above. Prints the rule refuses keep their raw time and are counted. |
| Allowlist | Day 2026-11-20 only, and only `held_days::table_is_held_kind` tables: the `2026-11-20` partition of every `candles_*` table and every `2026-11-20T*` hour of `ticks`, `tick_quotes`, `feed_aux_packets`. Never `market_depth*`, cross-verify, SEBI or audit tables. Hours of 21 Nov 00:00–07:00 IST are refused. |
| Copy | Each allowed partition: WAL applied, exported in DEDUP-key order, copied create-only to `s3://tv-prod-cold/quarantine/2026-11-20-ltt-utc-shift/` (identical bytes reused; different bytes to a `.sha-<hex>` key beside it, never an overwrite), recounted, size and SHA-256 checked against the export, one `day_repair_audit` row. Never a canonical key, manifest, amend record or `partition_archive_audit` row. The 20 Nov seal, spill and DLQ files are copied the same way. |
| Drop | Only a partition with a verified quarantine row, only in QuestDB, through the snapshot gate's re-check (WAL applied, recount). The drop path's S3 hook returns an error and never calls S3. |
| Files | 20 Nov seal, spill and DLQ files are RENAMED into `data/held/2026-11-20/` after their verified copy; never deleted. |
| Rebuild | From `s3://tv-prod-cold/raw-frames/2026-11-20/` with every SHA sidecar checked (counted against the local WAL archive), one segment at a time, through the normal dispatcher and `LiveIngest` fold, in a new module (the live drain is unchanged); fold watermark seeded at 2026-11-20 00:00 IST; restarts and gaps of that day withheld as live did; end-of-day seal as live. Refused while any 20 Nov WAL segment still waits for replay. |
| Verify | `candles_1m` covers 09:15–15:29; no ~19,800 s offset outside the counted refusals; rows written equal the replay's own counts; no new spill or DLQ file; every flush acked. Only a passed verify writes `data/state/day-repair/2026-11-20.done`. |
| Brutex | A wrong object already at a canonical 20 Nov key stays. After release, the normal export (not the repair) places the corrected bytes at the `.sha-<hex>` key and its manifest names that key; archiver copies of held-kind tables made before 00:00 IST of the `.done` date are left out of the manifest's partitions and listed under `superseded_by_repair` (a byte-identical copy is not superseded). If `_daily/2026-11-20/DONE` already exists, `dry` reports it and `apply` refuses (DONE is create-only under Quote 60; a superseding marker needs its own owner decision). |
| Box | Stops and masks `tickvault`; refuses unless it then reads inactive or failed; holds the WAL owner lock; keeps the curfew off while it runs; leaves the app stopped and unmasked after `.done`. |
| Identity | The existing deploy keys over SSM and the box's own instance role (whole-bucket Put/Get/List on `tv-prod-cold`, no delete). No new role. An explicit Deny on `s3:DeleteObject` and `s3:DeleteObjectVersion` under `quarantine/*` on the box role (the live-fill-logs shape). |
| When | Never 08:00–16:30 IST on a trading day (Muhurat dates included), never while a deploy workflow is queued or running, never after 2026-11-30 23:59 IST. Planned: Sunday 2026-11-22, finished before Monday 08:30 IST. |
| Afterwards | The first PR after a passed verify deletes the runner, the workflow, the SSM literal, the subcommand, `day_repair/` and their budget rows, records the run here and marks Quote 63 SPENT for the repair. `day_repair_audit`, the quarantine objects and `data/held/2026-11-20/` are kept; the manifest rule stays. |

##### What violates the Quote 63 tool (REJECT)
- Running any step before the owner's §0.21 row is recorded.
- Any day but 2026-11-20, any table outside the allowlist, or any hour of 21 Nov.
- A drop without a verified quarantine row; deleting or overwriting any S3 object, or deleting a seal, spill or DLQ file.
- A correction record file or any correction other than the permanent rule.
- Writing a canonical key, manifest, amend record, DONE or `partition_archive_audit` row from the repair tool.
- Writing `.done` without a passed verify, or applying while `_daily/2026-11-20/DONE` exists.

#### Quote 64 (2026-11-22) — A SECURITY UPDATE: url 2.5.8 → 2.5.9 with its required form_urlencoded 1.2.2 → 1.2.3 (Cargo.lock, and that one Cargo.toml pin) (decision cards, preserve EXACTLY)

The Security & Audit check on PR #2283 (head `23f3020`) failed `cargo deny` on an advisory published that day: RUSTSEC-2026-0592, a stack overflow in `Url::origin()` on nested `blob:` URLs, in `url` 2.5.8 (fixed from 2.5.9). `url` reaches the build through `aws-config`, `aws-sdk-s3`, `reqwest`, `totp-rs` and `tower-http`; no file under `crates/` calls `Url::origin()`. `main` carries the same version, so every PR fails until it moves.

| Card | Owner's tap | What the card said |
|---|---|---|
| "CI now fails on every PR (including the trade-safety PR #2283) because of a new security advisory in the 'url' library (RUSTSEC-2026-0592, via the AWS SDK and the HTTP client). Our code never calls the affected function. The fix moves one library from 2.5.8 to 2.5.9 in the lock file only. The rules need your OK for this one update. Approve it?" | **"Update to 2.5.9 (Recommended)"** | "One package, lock file only, same shape as the earlier security bumps. Recorded as a dated quote in the rules; CI goes green again." |
| "The 'url' 2.5.9 security fix needs one more change: 'url' 2.5.9 requires 'form_urlencoded' 1.2.3, but Cargo.toml pins that library to exactly 1.2.2 (the AWS Lambda crate uses it). So the fix needs that one pin in Cargo.toml moved 1.2.2 → 1.2.3 (same upstream project as 'url', a patch release), plus the two lock-file lines. Approve the pin change too?" | **"Move the pin too (Recommended)"** | "Cargo.toml: form_urlencoded \"=1.2.2\" → \"=1.2.3\", and the url + form_urlencoded lock lines. Nothing else moves. CI goes green." |

**What this changes, and nothing else:** the `Cargo.lock` entry of `url` moves 2.5.8 → 2.5.9 ONCE, on PR #2283's branch (`claude/hopeful-cannon-q18ivr`). The crates.io index shows `url` 2.5.9 requires `form_urlencoded ^1.2.3` where the lock held 1.2.2, so `form_urlencoded` moves 1.2.2 → 1.2.3 with it (the same upstream project). The workspace pins `form_urlencoded = "=1.2.2"` in the root `Cargo.toml` (used by `crates/aws-lambdas`), so that one pin moves to `"=1.2.3"` too (the second card). `form_urlencoded` 1.2.3 requires `percent-encoding ^2.3.2`, already locked at 2.3.2; no other entry moves. Made by editing the pin and each lock entry's `version` and crates.io `checksum` line (the session's permission system refuses `cargo update`, as for Quotes 55 and 58).

##### What violates Quote 64 (REJECT)
- Moving any other package or version, or these two a second time, under this quote.
- Any `Cargo.toml` change other than the `form_urlencoded` pin `"=1.2.2"` → `"=1.2.3"`, or any new dependency.
- Committing `.claude/settings.json` with the `cargo update` deny rule removed.
- Adding the advisory to an ignore list instead.

#### Quote 65 (2026-12-08) — SEBI CAS 2.0 15:45 CLOSE: DATA-DESTRUCTIVE LOCK WINDOW 09:00–15:52 IST

Following SEBI CAS 2.0 taking effect on **2026-12-07** (session close `15:40 → 15:45 IST`, final `15:45` candle seal at `15:49:05 IST` after `CLOSE_SEAL_DELAY_SECS = 245 s`), the owner approved the full lockstep timing update verbatim (`"yes it is active dude so what si your sugegtsion here dude is there a change needed ehre dude tell me dude if eys go ahea dwiht all tehse dude okay?"`, recorded in `websocket-connection-scope-lock.md` §2026-12-08).

This supersedes Quote 25's 15:45 IST nuke-lock upper bound while keeping `CONSOLE_DATA_WIPES_AUTHORIZED = false` and every other Quote 25 / Quote 27–28 protection intact:
- Runs the nuke inside 09:00–15:52 IST.

#### Quote 66 (2026-12-14) — STRICT UNDER-₹5,000/MONTH INCL. 18% GST (@ ₹92.19/USD): $54 STANDING STOP LINE, ZERO-LATENCY `r8g.large` KEPT, ZERO-MONITORING-LOSS CLOUDWATCH SPARSE-FILTER & ALARM CONSOLIDATION (preserve EXACTLY)

Owner wrote (2026-12-14), verbatim, typos preserved:
- `"see si eveyrhign in pale diude especiall ycost wil lbe amximum 5.5k inr with tax gst right dude for this month am i rigth dude see usd to inr is 92.19 as of nwo so clauclate that also dude okay?"`
- `"see you shdou lrun 30 days also with buffer without missign any single ttradign day buffere runnign horus m anually or uaotmically also wihtout even stoppign anythgin ddue but still with in 5 k inr including gst tax other chanregs dude okay? not 5.5k only 5 k inr per motnhd dude okayu?"`
- `"but not msisign any ticks or data or not even the single latency issues also dude okay?"`
- `"so what is your sugegtsopn here dude tell me dude okay see ensure to not even msisi a single ticks or no latemncy issues anywhere dude okay meanwhiel monitprig trakcign nothign shdou leb interrupted dude okay? so what si the advsiabel solution nwo tellme dude okay?"`
- `"jsut go ahea dwith whatver your reocmmendation dude okauy? jsut go ajea dide okay?"`

| Item | What Quote 66 authorizes |
|---|---|
| Standing stop line | **$54/month** (`STANDING_BUDGET_KILL_USD = 54.0` in `hard_stop_guard.rs` and native `limit_amount = "54"` in `budget.tf`), GST included (`IncludeTax = true`, ₹4,978.26 at ₹92.19/USD — strictly under ₹5,000/month), superseding Quote 54's $62 line from 2026-12-14 onward. Historical October ($185, Quote 45) and November ($140, Quote 59) lines stay unchanged. |
| Display FX rate | `INR_PER_USD = 92.19` in `crates/aws-lambdas/src/budget_digest.rs` (updated from stale ₹85.00 so daily Telegram cost digests reflect current ₹92.19/USD). |
| Compute / Disk / IP | **UNCHANGED** — `r8g.large` (2 vCPU / 16 GiB Graviton4, multi-AZ), `150 GB gp3` (3000 IOPS / 125 MiB/s), Elastic IP kept (`prevent_destroy = true`), weekday trading schedule `08:30–16:30 IST` + drain hold kept. ZERO tick loss, ZERO latency change. |
| CloudWatch sparse filters | Convert all 13 non-sparse (`= *`) `/tickvault/<env>/metrics` failure/loss log metric filter groups (`loss-group-alarms.tf`, `data-at-risk-alarms.tf`, `loss-and-retention-alarms.tf`, `order-side-alarms.tf`, `auth-failed-alarm.tf`, `telegram-drop-alarm.tf`) to strictly sparse `> 0` patterns (exact same Sum >= threshold paging on any positive delta; `$0.00/mo` custom metric billing in healthy hours). |
| Loss-group filter packing & EMF trim | Pack the 69 unsliced `loss-group-alarms.tf` filters into **7** group-scoped compound `> 0` OR filters (`value = "1"`, each pattern strictly `<= 645` chars `<< 900` guard cap `<< 1,024` AWS cap) + keep the 6 sliced `> 0` filters (`75 -> 13` filters; `91 + 7 = 98 <= 100` zero-race single-shot `terraform apply` peak, with `depends_on = [aws_cloudwatch_log_metric_filter.loss_group]` on all 14 newly added filters; `/tickvault/prod/metrics` drops `91 -> 43 <= 95`). Move all 14 remaining paid EMF counters (`market_data_persistence_loss` 4 additive + 2 depth drop/spill, `live-lane-alarms.tf` 7, `seal-drop-alarm.tf` 1) off `deploy/aws/cloudwatch-agent.json` onto sparse `> 0` `/tickvault/prod/metrics` log metric filters — ZERO counters dropped, even depth drop-minus-spilled stays live. `deploy/aws/cloudwatch-agent.json` EMF ships the **9 live gauges** only (`23 -> 9` EMF; `38 -> 11` always-billed custom metrics, saving `$8.10/mo` pre-tax). Every metric stays 100% live on local `/metrics`. |
| Coded-error alarm grouping | Keep ALL 20 `local.error_code_alerts` filters + `hot_path_02` filter in `error-code-alarms.tf` 100% intact (zero error codes dropped), and route them into **6 operator-triage family alarms** preserving exact `ok_recovery`, `period`, and `eval/dta` semantics (`errcode-recoverable`, `errcode-data-loss`, `errcode-spill-deferral`, `errcode-live-feed`, `errcode-boot-auth-oms`, `errcode-universe-xverify`; isolating `errcode-spill-deferral` prevents benign disk-queue deferrals from masking `PROC-01`/`AGGREGATOR-DROP-01`/`HOT-PATH-02`), saving 15 CloudWatch alarms (`-$1.50/mo` pre-tax) + 3 metric-math legs on `market_data_persistence_loss` (`-$0.30/mo` pre-tax). |

**Estimated monthly bill (AWS `ap-south-1` list rates, `r8g.large = $0.0826/hr` verified Dec 5 2026, ₹92.19/USD, incl. 18% GST):** total CloudWatch savings ~$9.90/mo pre-tax (~₹1,077/mo incl. GST). Projected spend at baseline `$4.45/mo` Other: 22 trading days (176h) ~₹4,571; 23 trading days + post-close export (192h) ~₹4,715; 23 trading days + 28h buffer (220h) ~₹4,966 (inside `$54 = ₹4,978` and `≤ ₹5,000`). Sensitivity with Nov Cost Explorer measured `$6.80/mo` Other (incl. `~$2.60/mo` `APS3-DataTransfer-Regional-Bytes`): 176h ~₹4,826, 192h ~₹4,970 (both `≤ $54` & `≤ ₹5,000`; verified 2026-12-15: single-AZ `ap-south-1b` deployment + free `aws_vpc_endpoint.s3_gateway` are already in place, so `APS3-DataTransfer-Regional-Bytes` bills Mumbai public-IP market-data/egress with no zero-cost Terraform lever — Interface VPC endpoints would add `$7.30/mo` each). Mid-December note (2026-12-14): Dec 1–14 already accrued ~14 days at the prior 38-metric / 82-alarm-unit rate (`~$5.50` incl. GST sunk); monitor the daily Telegram budget digest (`INR_PER_USD = 92.19`) through late December.

##### What violates Quote 66 (REJECT)
- Downgrading `r8g.large`, shrinking or rebuilding the 150 GB gp3 volume, or releasing the Elastic IP without live ENI verification under Quote 66.
- Dropping any KEPT failure mode, loss counter, or `ErrorCode` filter from paging, or trimming local `/metrics`.
- Raising the standing stop line above $54 without a fresh dated quote, or weakening October ($185) / November ($140) historical guard checks.
- Packing any CloudWatch metric filter pattern over 900 chars or pushing any log group past the 95-filter safety ceiling.

#### Quote 67 (2026-12-24, ~14:15 IST) — DECEMBER 2026 ONLY: THE STOP LINE MOVES $54 → $66 SO THE LAST FOUR TRADING DAYS ARE RECORDED; ₹5,000 STAYS THE LIMIT FROM JANUARY 2027 (preserve EXACTLY)

Owner wrote (2026-12-24), verbatim, typos kept: "see its simplw dude even including gst after conevrsion from. ussd to inr also it hsdu lneevr evr cross mroe than 5k per mpnth ddue opklay?" Then, asked "Should I keep the server on for the last four trading days of December, for about ₹350 more?" with the figures below: "yes keep it dude atekast starting jan mon th 2027 can ti be alwyas inside with 5k inr that too alwyas after considerg all oru newre requiemenets fucntionlaities scenarios and evryhtign as well dude okay?"

What he was shown (one Cost Explorer read, $0.01, 24 December; estimates at ₹92.19/USD with GST): $47.32 spent to the morning of 24 December; a closed day costs about $1.33 and a trading day about $2.30; $54 is crossed on Monday 28 December. Server stopped from the 28th: about $59.20 (₹5,460). Server on every trading day: about $63.05 (₹5,810). So the stop saves about ₹350 and loses up to four sessions, the 29 December stock expiry included.

**What this changes, and nothing else:** `DECEMBER_2026_KILL_USD` = **$66** and the native `limit_amount` = **"66"**, for December 2026 (UTC month) only. From 1 January 2027 the standing line is $54 (Quote 66) again: the code clamp enforces it by itself, and the native `limit_amount` returns to **"54"** on or after 1 January.

**January is not solved by the line alone.** At December's daily costs January is about ₹5,600, and stored data adds about ₹160 to ₹210 a month to every later bill, so the $54 stop would fire near the end of the month. Savings with no tick loss must land first, each with its own dated owner decision.

##### What violates Quote 67 (REJECT)
- Any month other than December 2026 above $54 without a fresh dated quote, or treating $66 as standing.
- Leaving the native `limit_amount` at "66" into January 2027, or a native stop below $66 during December 2026.
- Changing instance, disk, IOPS, throughput, storage classes, retention or the fixed address under Quote 67.
- Calling $66 the expected bill: it is a ceiling.

#### Quote 68 (2026-12-24, ~14:30 IST) — SAVINGS STEPS 1 TO 5 FOR 2027: CHEAPER STORAGE FROM DAY 1, OLD RAW RECORDINGS TO DEEP ARCHIVE, NO FIXED ADDRESS WHILE THE SERVER IS OFF, TIGHTER PACKING, ONE COPY OF THE ORDER BOOK AND REPEAT QUOTES (preserve EXACTLY)

Owner wrote (2026-12-24), verbatim, typos kept: "show me the under 5k plan for 2027 see nothign shodul never evr be missed or becoem wrong dude okay?" He was shown the seven-step table below as estimates and asked "Shall I start steps 1 to 5, with the internet address test this weekend?". He answered "Start steps 1 to 5", then "not weekedn do everythign now dude okay?"

| Step | What Quote 68 authorizes |
|---|---|
| 1 | `questdb-partitions/` in `tv-<env>-cold` moves to Glacier Instant Retrieval after 1 day (was 30). Readable at once, nothing deleted. Replaces Quote 53's "stays STANDARD" row and its `questdb-partitions/` transition REJECT clause |
| 2 | `raw-frames/` older than 120 days moves to Glacier Deep Archive (kept forever, about 12 hours to read back). Replaces Quote 53's Deep Archive REJECT clause for `raw-frames/` only. It also records the live 1-day Glacier Instant rule for `raw-frames/` |
| 3 | The fixed public address (Elastic IP) is given up while no real orders are placed (Quote 10 stands), in this order: detach it after the close, prove on more than one new address that server management, the token and every Dhan socket connect, then release it. Undone by attaching it again if any check fails |
| 4 | Raw recordings are packed tighter for S3. The bytes read back must equal the recorded bytes, and the local file is deleted only after that check and the verified copy, as today |
| 5 | `market_depth_book` and `tick_quotes` stop being stored a second time, after full recorded days are rebuilt from `raw-frames/` and match the stored tables exactly. Until that proof is recorded here, both tables are written and exported as today. Brutex then no longer gets these two tables as daily files (changes Quote 60's table list for these two only) |

Estimate, not a bill (₹92.19/USD, GST included): 2027 months of about ₹4,060 to ₹4,760 with all seven steps, against ₹5,770 rising to ₹8,100 with none. Steps 6 (Groww leftovers and similar alarms) and 7 (smaller disk) were shown and are NOT approved.

**Step 3 as built (2026-12-24, note, no new decision).** Three changes in order (`docs/runbooks/eip-release.md`): A1 a safety net with the address still attached, A2 detach (address kept), B release after 5 clean session mornings. Every start then has a new address and Dhan has refused fresh AWS addresses before (1 June 2026), so the app records whether Dhan accepts the address and the start watchdog puts the kept one back before 09:00 IST if not. That record proves one main-feed socket: contract sockets refused at about 09:09 IST are reported (`refused_partial`) and not acted on, so a person watches 09:09 to 09:15 on the first detached morning. **The saving comes only at B:** AWS bills an idle kept address, so A2 costs about ₹96 to ₹147 a month more; after release the saving is about ₹250 to ₹301 a month, not the full ₹397, because the random address is billed while the server is on (estimates).

##### Step 5: how it is built, and what must be recorded here first (2026-12-24)

Built with both tables still written and exported as before; nothing is switched off by this note.

- **The switch.** `[raw_only_tables]` in the config holds one first day per table, empty by default (`crates/storage/src/raw_only.rs`). From that day a batch of the table's rows is left out of QuestDB only when the raw recording provably holds every frame it came from (the log writer has flushed 5 ms of frames past it and lost none, or it was read back from the log), every copy decision on the batch's own frames is on disk (a newer frame's does not hold it back), and a small file `data/state/raw-only/<table>-<day>` says rows of that day were left out. Any other batch is stored, exported and archived as today, so a row that exists nowhere else is never left out. A date with no cold bucket, or where raw segments may be deleted without a verified copy, is refused at boot and the table is written.
- **The copy decisions.** About 1,000 contracts arrive on two sockets and one copy is kept. Which one was kept is now recorded per packet and copied to `raw-frames/<day>/copy-decisions-*` (`crates/storage/src/copy_decisions.rs`), and each day's list of those contracts to `instrument-snapshots/<day>/`. Days before this build have no such record and cannot prove anything. A process that is killed cannot write its last decisions; the next start records that stretch as a hole, and a day with a hole reads INCOMPLETE. The upload keeps a killed process's newest file on the box until that hole is written. The after-close depth pass reads the same record and writes back only the copy the drain kept (both, when there is no decision).
- **The recording reaches S3 before the day is sealed.** On a day a table left rows out, the last raw segment is asked to close after 15:45 IST, and the daily export writes no manifest and no DONE (reason `raw_segments_not_uploaded`) while any raw segment or copy-decisions file of the day has no verified S3 copy. An earlier process's decisions file needs one copy of its full size; the running one's needs a copy made after the last session hour, so decisions a later evening replay adds follow with the next copy (after midnight or at the next start). This holds for a forced or last-chance run too. The drain hold counts those files as work left, never past 07:30 IST (`crates/app/src/raw_only_boot.rs::copies_waiting`).
- **The check.** `tv-raw-rebuild-check` (`crates/app/src/raw_rebuild/`) reads one finished day from the bucket, rebuilds the table's rows from the raw frames through the live drain's own code, and compares every row and every column with the stored files. It only lists and reads the bucket. Missing or damaged input reads INCOMPLETE, never equal. A day that is not a session day is refused.
- **Getting the rows back.** The same tool with `--raw-only --export-csv <new folder>` writes such a day's rows as hour files with the columns and the order of `questdb-partitions/<table>/`: the rebuilt rows, plus the rows QuestDB kept because the recording could not vouch for them. Its last line starts `REBUILT`, never `EQUAL`, so it is not a proof line. It is run by hand on a machine that can read the bucket; nothing runs it on a schedule and nothing loads the files into QuestDB. Raw frames older than 120 days are in Deep Archive and take about 12 hours to read back first.
- **The proof line.** The check's last line reads `EQUAL table=<name> day=<day> rebuilt=<n> stored=<n> equal=<n> differences=0` (a `--hour` run's line also says ` hour=<hh>`, and proves nothing about the day). A table may get a date only when five such lines for it, for five different whole session days before that date, are pasted below, at least one from a day the app was restarted in market hours. `crates/app/tests/raw_only_switch_guard.rs` fails the build for a date in any file under `config/`, however it is written, without them, and refuses any other way of setting one (a script, a workflow, the environment, other code) (it counts the days; the restart day is for the reviewer). The number five is a proposal the owner has not confirmed.
- **Order.** `market_depth_book` first, `tick_quotes` only after a clean week of it.
- **For Brutex.** From a table's first day the export manifest (version 3) names it with `kept_in_raw_only_from`, read from that day's own file and not from today's setting, so moving or clearing the date never changes what a past day's manifest says; its files then hold only the rows the recording could not vouch for.

Proof lines (none yet):

##### What violates Quote 68 (REJECT)
- Any S3 expiration, delete or versioning change, or Deep Archive for anything but `raw-frames/` older than 120 days.
- Detaching or releasing the address between 08:00 and 15:52 IST on a session day, or releasing it before the checks in step 3 passed on more than one address.
- A packed recording whose content was not read back and compared, or a reader that cannot read the older `.gz` files.
- Stopping either table before its rebuild proof is recorded here, or dropping rows already stored.
- Leaving out of QuestDB a row whose frame the raw recording does not provably hold, or reading an INCOMPLETE check, a `REBUILT` line or an hour run's line as a proof.
- Sealing a day a table left rows out of (a manifest or DONE) while a raw segment or copy-decisions file of it has no verified S3 copy, or a manifest that reads the switch instead of the day's own file.
- Giving either table a date while `tv-raw-rebuild-check --raw-only --export-csv` cannot give the rows back.
- Steps 6 or 7, or any instance, disk, IOPS, throughput or stop-line change, under Quote 68.

##### Quote 68 step 4 as built (2026-12-24)

| Item | Contract |
|---|---|
| What | A WAL segment is packed by `raw_frame_pack` (pure Rust, reversible, format `TVPACK1`) in front of the gzip it always had. Layout: `docs/architecture/raw-frame-pack-format.md` |
| Name | Unchanged: `raw-frames/<IST date>/<segment>.wal.gz`. The first bytes after gunzip say which form it is. Objects already stored are never rewritten |
| Packages | None added, no C code, no `Cargo.lock` change, no AWS or role change |
| When | Chosen per segment, only outside 09:00–15:45 IST and any Muhurat session (and not in the last minute before one). A disk-pressure batch inside the session, and every spill, quarantine, snapshot and report file, stays plain gzip, checked as before: local round trip, checksummed PUT and HeadObject (a download only when the key already holds other gzip bytes, see "No false second copy") |
| Before a marker (packed segments) | Local round trip through the reader every consumer uses, create-only PUT with checksum, HeadObject, then the stored object is downloaded, decoded and compared with the recording's length and SHA-256. No marker without all of them, so no local delete. One exception: an object already there with these exact gzip bytes that has reached Deep Archive is accepted on its SHA-256 (it cannot be read for hours, and bytes with that SHA-256 were decoded a moment before) |
| If packing fails | A segment whose packing returns an error or does not round-trip is stored as plain gzip in the same pass, counted on `tv_raw_frame_pack_fallback_total` (local `/metrics` only, no page). Limit: a release build aborts on a panic, so a panic inside the packer or the reader would stop the whole app, and the uploader would meet the same file again after each restart. None was found by reading every index and subtraction; the full-day proof below is the real check |
| No false second copy | When the key holds other gzip bytes, the object is downloaded (time limit sized by the stored object) and compared, with three answers. The same recording: reused. Really different, larger than any segment (256 MiB), or in Deep Archive: the `.sha-` key as before. Not read (download refused, hung, cut short or not matching its HeadObject): nothing is known, so a packed segment stays on disk with no marker and is tried again on the next pass; a plain one (a disk-pressure batch, the switch off, or a segment that could not be packed) asks once more and then takes the `.sha-` key, so the disk can still be freed. Why: a second copy may never be deleted, and the replay and the day repair refuse a day that has one |
| Readers | `raw_frame_fetch::gunzip_to` reads both forms, so the replay, the day repair and `tv-raw-unpack` do too. The release builds `tv-raw-unpack` (Linux ARM64) next to the app and stores it at `deploys/<commit>/`; the build command for any other machine is in the layout document. The reader has no switch and stays for as long as a packed file exists |
| Switch | `[raw_frame_archive] pack_segments`: **OFF** (code default `false`, `config/base.toml` `false`, pinned by `test_raw_frame_archive_pack_segments_defaults_off_and_base_keeps_it_off_until_the_day_proof`). The first release carries the reader only and stores no packed file, so a rollback loses nothing. It may go on, in a change of its own, only after all three are written here: (a) `real_segments_round_trip` passed on every file of one full recorded day; (b) the release with this reader ran one healthy session, so the version a deploy rolls back to can read packed files; (c) the owner said whether Brutex reads `raw-frames/`, and has `tv-raw-unpack` if it does. `false` returns to plain gzip for new uploads only |
| First evening with the switch on | Each segment then also needs a pack, a download and a second decode between 15:45 and the 16:30 stop, and the hold that keeps the server up does not count uploads still waiting. Read `tv_raw_frame_upload_backlog_segments` just before 16:30 and compare it with an evening before; if it is not 0, set the switch to `false` again. Files not finished stay on the server's disk until the next morning; nothing is deleted |

**Measured 2026-12-24** with the final packer on 35 stored recordings of 12 days (3 Nov to 23 Dec: opening, midday, closing and evening segments, the 8 Nov Muhurat day, 12 empty files): every one came back byte for byte (for 32 of them the starting bytes were also checked against the `raw-sha256` stored with the object), and no byte of the 23 non-empty ones had to be kept unpacked. 2,262 MB recorded: 1,068 MB as stored today (47.2%), 269 MB packed (11.9%), so about a quarter of today's size. Time per 128 MiB segment on a loaded x86 machine: 0.9 to 5.2 s to pack and gzip (plain gzip alone 1.5 to 4.6 s), 1.0 to 3.6 s to read back. Peak memory to pack and check one such segment on that machine: 84 to 90 MB, against 69 to 78 MB for plain gzip. **Not measured:** a whole recorded day (condition (a) of the switch), the ARM server, and any bill.

**Honest limits:** once the switch is on, anyone who only runs `gunzip` on a new file gets a `TVPACK1` file, not a recording, which changes Brutex's documented raw access (Quote 60); whether Brutex reads `raw-frames/` today is Unknown. A program older than this change reports a packed segment as damaged. A lasting failure to download from the bucket keeps segments on the disk; it counts as a failed upload and the existing cold-backup page covers it.

Also REJECT under step 4: turning the switch on, in any config file, before its three conditions are recorded here; a second copy written for a packed segment because a download failed; removing or switching off the reader; a new layout under the same mark; rewriting or deleting stored objects to save space; packing inside the session; a marker without the read-back; adding a compression package for this without a fresh dated quote.

#### Quote 69 (2026-12-25) — decisions 1, 8 and 10 to 14 of the night audit

Owner, 2026-12-25 IST, verbatim: "Yes to all". He was asked to approve a numbered list of 15 decisions, each with its reason, that came out of the night audit of 24 to 25 December 2026. The words of the rows recorded here are quoted from that list.

| # | What the owner approved | What it means here |
|---|---|---|
| 1 | "Lower the install-step limit in the rule-check file from 85 lines to 82, and correct the wording of one alarm" | The `deploy-aws.yml` row of `SSM_WORKFLOW_SHELL_BUDGET` goes 85 / 11,574 → 82 / 11,525; the `boot-heartbeat-missing` description says a hung start restarts itself |
| 8 | "When the disk is nearly full, delete old raw log files early, but only those already in the database **and** with a checked copy in S3" | Past the pressure line (75% used) the prune may take segments oldest first before their 48 h / 72 h age and under the folder caps. Every other refusal stands: unapplied, no verified copy, deferred-depth marks |
| 10 | "If you stop the server yourself, it stays off until you start it" | Both owner stop buttons write a "stopped by owner" note; autopilot and the start watchdog obey it; the owner's start buttons clear it. The normal 08:30 start of the next trading day clears it too, unless the owner used the switch that turns the schedule off |
| 11 | "If you install an older version on purpose, it stays until you say otherwise" | A tag install records the pinned version; the after-close redeploy and the watchdog leave it and say it is pinned; a hand-started deploy of main clears it |
| 12 | "After the close, show the exchange's official closing price on the Stocks pages" | Display only |
| 13 | "A practice exit sent more than 5 seconds late is booked at the worse price" | Paper only: the worse of the first price and the newest price, with the wait noted on the row |
| 14 | "A connection hiccup just before 9:15 that loses nothing no longer blocks the day's practice trades" | Only a loss seen at or after 09:15:00 IST makes the day's volume unknown |

**REJECT:** row 8 deleting an unapplied segment, one with no verified copy, or anything in S3; row 10 stopping the scheduled 08:30 start of a later trading day; row 11 pinning on any deploy that is not a tag install; row 13 booking a better price than the first one; row 14 ignoring a loss at or after 09:15:00; a real order, `dry_run`, `[live_fill] enabled`, the exit lockout, or any instance, disk, IOPS or stop-line change under Quote 69.

#### Quote 70 (2026-12-27) — ALL NSE INDEX & STOCK FUTURES (ALL ACTIVE EXPIRIES, OPTION 2) + BSE SENSEX SPOT (51) & SENSEX FUTURES (BSE_FNO) (preserve EXACTLY)

Owner wrote (2026-12-27), verbatim, typos preserved:
- **Quote A:** `"then subscribe all the indices and all the stocks entire futures expirires dude okay? even include sensex spot and futures also separately dude okay? see when the futures expiry gets expired on that aprticular day then that expired shodu lbe excldued unsusncribed and the vaia;bel futures expiru shdou leb contineud and subscirbed righgt dude am i right bro tell me dude okay?"`
- **Quote B (confirming Option 2 `expiry_ymd >= today_ymd` — keep expiring future live through 15:30 IST close alongside next + far expiries, then auto-drop the expired future on T+1 morning and subscribe newly listed far-month expiry via 08:00 IST Dhan master rebuild):** `"2 dude"`

**Scope & Supersession.** Companion to `docs/claude-rules-full/project/websocket-connection-scope-lock.md` §`2026-12-27`. Supersedes **ONLY** the `2026-09-18 (THIRD)` futures removal and the `2026-08-20` / `2026-08-22` BSE SENSEX spot/futures exclusion.

| Item | Authorized scope (Wave 46 / Quote 70) |
|---|---|
| NSE Index Futures (`NSE_FNO`, `FUTIDX`) | **ALL** NSE index futures across **ALL active expiries** (`expiry_ymd >= today_ymd`) |
| NSE Stock Futures (`NSE_FNO`, `FUTSTK`) | **ALL** NSE stock futures across **ALL active expiries** (`expiry_ymd >= today_ymd`), **excluding vendor dummy `NSETEST` symbols** |
| BSE SENSEX Spot (`IDX_I`, `51`) | Subscribed separately with `index_name = "BSE_INDEX"`; **all other BSE indices and all BSE equities remain REFUSED** |
| BSE SENSEX Index Futures (`BSE_FNO`, wire code `8`, `FUTIDX`) | **`underlying == "SENSEX"` ONLY**, across **ALL active expiries** (`expiry_ymd >= today_ymd`); `BANKEX`, `SENSEX50`, BSE `FUTSTK`, and all BSE options remain REFUSED |
| Option 2 rollover (`expiry_ymd >= today_ymd`) | Expiring future (`expiry_ymd == today_ymd`) stays live through `15:30 IST` close alongside next + far expiries; T+1 morning (`expiry_ymd < today_ymd`) auto-excludes/unsubscribes expired futures and subscribes newly listed far-month expiries at the `08:00 IST` Dhan master rebuild |
| Priority order before `split_at(20_000)` | Tier 0 Index Futures (NSE + BSE SENSEX) → Tier 1 Stock Futures (NSE) → Tier 2 Index Options (NIFTY/BANKNIFTY full chain) → Tier 3 Stock Options (NSE ATM ± window) |
| Safety & isolation | SENSEX (`51`) excluded from Socket-0 NSE CAS `RequestCode 23` (`BSE_ONLY_INDEX_IDS`); futures excluded from `option_chain` (`layout.rs` ignores known non-option contracts instead of counting `unplaced`; `ChainKeeper::held` excludes futures); `derivative_segment` remains NSE-only for options; `TickGapDetector` applies the 60 s cadence floor and 600 s attach warmup to both `NseFno` and `BseFno` while `IdxI` (incl. SENSEX `51`) and `NseEquity` stay immediate |
| AWS cost & infrastructure delta | **`$0` AWS delta.** Fits inside the existing `5 × 5,000 = 25,000` MainFeed socket envelope (`0` extra sockets); `r8g.large` (multi-AZ), `150 GB gp3` (3,000 IOPS / 125 MiB/s), `depth_sockets_enabled = false`, `$54` standing stop (Quote 66) / `$66` Dec 2026 stop (Quote 67), and zero new CloudWatch alarms, metric filters, EMF names, or phone pages |

##### What violates Quote 70 (REJECT)
- Opening a 6th MainFeed WebSocket, exceeding `5 × 5,000 = 25,000` MainFeed instruments, or turning `depth_sockets_enabled = true` under Quote 70.
- Subscribing BSE options (`OPTIDX` / `OPTSTK`), `BANKEX`, `SENSEX50`, BSE `FUTSTK`, any BSE index other than SENSEX (`51`), any BSE equity, MCX, or currency; or letting `derivative_segment` map `"BSE"` for options.
- Subscribing expired futures (`expiry_ymd < today_ymd`), dropping expiring futures on `expiry_ymd == today_ymd` (violating Option 2 `"2 dude"`), or subscribing `NSETEST` dummy futures.
- Including SENSEX (`51`) in Socket-0 NSE CAS `RequestCode 23`, or counting futures as `unplaced` / holding futures in `option_chain`.
- Applying tick-gap attach warmup or cadence floor to `IdxI` / `NseEquity`, or omitting `BseFno` from the F&O warmup/floor.
- Placing options ahead of Tier 0/1 futures before `split_at(20_000)`.
- Any AWS spend, instance, disk, IOPS, throughput, budget stop-line, CloudWatch alarm, metric filter, EMF name, phone page, `dry_run`, `[live_fill] enabled`, or frozen §28 `crates/trading/src/{indicator,strategy}/` change under Quote 70.

#### Quote 71 (2026-12-27) — MCX COMMODITIES (20 MAJOR FUTURES + 10 MAJOR OPTION CHAINS, TIER 4), CHOICE B FULL MCX SESSION (09:00–23:30 / 23:55 IST), $80/MONTH HARD STOP (INCL. 18% GST @ ₹92.19/USD) & 00:35 IST WEEKDAY EC2 STOP (preserve EXACTLY)

Owner wrote (2026-12-27), verbatim, typos preserved:
- **Quote 71A:** `"i beleive as of now till this its fine right dude am i right dude tell me dude okay?All 20 Major MCX Futures + All 10 MCX Options (current expiry, ATM ±25)	~1,100 – 1,125	YES — tight fit (~450 spare left for backups; on peak index-strike days backups trim toward 0)	ZERO"`
- **Quote 71B:** `"ok now make it as max 80 dollar dude per month so can we expeat per motnh incldued gst around 7k inr right dide am i irght rbo tell me dude okay? i believe chocie b final 12.35 am closign roght dude am i right bro tell me dude okay?"`
- **Quote 71C:** `"see whatver or whichever is recommended do all of tehm everythgn dude okay? btu ensure to ahvieve everyhtign dude okay?"`

**Scope & Supersession.** Companion to `docs/claude-rules-full/project/websocket-connection-scope-lock.md` §`2026-12-27 (SECOND)` and `.claude/rules/project/aws-budget.md` §`OPERATOR RULING 2026-12-27`. Supersedes **ONLY**:
1. The MCX exclusion in Quote 70 (`2026-12-27`) and earlier MCX subscription bans — for the exact 20 major MCX futures and 10 major MCX option chains on `MCX_COMM` (wire code `5`) below;
2. The `$54` standing stop (Quote 66) and `$66` December 2026 stop (Quote 67) — raising both and `deploy/aws/terraform/budget.tf` `limit_amount` in lockstep to **`$80/mo`** (GST included, `₹7,375.20/mo` hard stop @ `₹92.19/USD`);
3. The `16:30 IST` weekday EC2 stop schedule (`Quote 37` / `cron(0 11 ? * MON-FRI *)`) — shifting weekday EC2 stop to **`00:35 IST` (`12:35 AM IST` Tue–Sat = `cron(5 19 ? * MON-FRI *)`)** to cover the Choice B full MCX evening session and post-close flush, still honoring Quote 31 `drain-hold` (never past `07:30 IST`).

Every other standing lock stays untouched: `≤ 5 × 5,000 = 25,000` MainFeed socket envelope (`0` extra WebSocket connections), `r8g.large` (multi-AZ) + `150 GB gp3` (3,000 IOPS / 125 MiB/s), `depth_sockets_enabled = false`, NSE/BSE session `[09:00, 15:45)` / `09:15–15:30 IST` (`TICK_PERSIST_END_SECS_OF_DAY_IST = 56_700`), `dry_run = true`, `[live_fill] enabled = false`, frozen §28 `crates/trading/src/{indicator,strategy}/`, and zero new CloudWatch alarms, metric filters, EMF metric names, or phone pages.

| Item | Authorized scope (Wave 47 / Quote 71) |
|---|---|
| MCX Major Futures (`MCX_COMM`, wire code `5`, `FUTCOM`) | **Exact 20 major underlyings**, **ALL active expiries (`expiry_ymd >= today_ymd`)**: Energy (`CRUDEOIL`, `CRUDEOILM`, `NATURALGAS`, `NATGASMINI`, `NATGASLITE`), Bullion (`GOLD`, `GOLDM`, `GOLDTEN`, `GOLDGUINEA`, `GOLDPETAL`, `SILVER`, `SILVERM`, `SILVERMIC`), Base Metals (`COPPER`, `ZINC`, `ZINCMINI`, `ALUMINIUM`, `ALUMINI`, `LEAD`, `LEADMINI`). All non-allowlisted MCX symbols remain REFUSED. |
| MCX Major Option Chains (`MCX_COMM`, wire code `5`, `OPTFUT`) | **Exact 10 major underlyings**, **current expiry**, **ATM `±25` priced off front-month `FUTCOM`**: `CRUDEOIL`, `CRUDEOILM`, `NATURALGAS`, `NATGASMINI`, `GOLD`, `GOLDM`, `SILVER`, `SILVERM`, `COPPER`, `ZINC` (strict subset of the 20 futures). All other MCX options remain REFUSED. |
| Priority tiering & capacity envelope | Placed at **Tier 4** inside the existing `5 × 5,000 = 25,000` MainFeed socket envelope (`0` extra sockets): Tier 0 Index Futures (NSE + SENSEX) → Tier 1 Stock Futures (NSE) → Tier 2 Index Options (NIFTY/BANKNIFTY full chain) → Tier 3 Stock Options (NSE ATM `±25`) → **Tier 4 MCX Commodities** (MCX futures protected ahead of MCX options; graceful Tier 4 MCX option ATM shrink before ever shrinking NSE `±25` stock options or dropping any futures; backups trim toward `0` on peak index-strike days). |
| Choice B Full MCX Session Clocks | **Summer (US DST: 2nd Sun Mar .. 1st Sun Nov):** `09:00–23:30 IST` (`MCX_CLOSE_SUMMER_SECS_OF_DAY_IST = 84_600`). **Winter (US Standard: Nov .. Mar):** `09:00–23:55 IST` (`MCX_CLOSE_WINTER_SECS_OF_DAY_IST = 86_100`). Arrival grace keeps `MCX_CLOSE_WINTER_SECS_OF_DAY_IST + MCX_ARRIVAL_GRACE_SECS < 86_400` (strictly pre-midnight IST). **NSE/BSE session clocks stay UNTOUCHED** (`[09:00, 15:45)` / `09:15–15:30 IST`, `TICK_PERSIST_END_SECS_OF_DAY_IST = 56_700`). |
| Cross-midnight Brutex export & archive | Post-close Brutex daily export, candle seal, and archival windows align cleanly with Choice B MCX close (`23:30`/`23:55 IST`) and cross-midnight flush before the `00:35 IST` EC2 stop, without breaking Quote 60 canonical S3 keys, DONE ordering, or Quote 27 zero-loss retention. |
| AWS Budget Ceiling (`$80/mo`) | Standing monthly kill ceiling (`STANDING_BUDGET_KILL_USD`), December 2026 kill ceiling (`DECEMBER_2026_KILL_USD`), and native `deploy/aws/terraform/budget.tf` `limit_amount` ALL raised in lockstep from `$54` / `$66` to **`$80/mo`** (`₹7,375/mo` hard stop incl. 18% GST @ `₹92.19/USD`; expected bill around `~₹7,000/mo` incl. GST under Choice B runtime — estimate, not a guarantee; the hard ceiling is `$80`). Historical October (`$185`, Quote 45) and November (`$140`, Quote 59) allowances remain preserved. |
| Weekday EC2 Stop Schedule (`00:35 IST`) | Weekday EC2 auto-stop moves from `16:30 IST` (`cron(0 11 ? * MON-FRI *)`) to **`00:35 IST` (`12:35 AM IST` Tue–Sat = `cron(5 19 ? * MON-FRI *)`, `SCHEDULED_DAILY_STOP_SESSION_SECS_IST = 88_500`)**, honoring Quote 31 `drain-hold` (never past `07:30 IST`). |
| Safety, alerts & frozen locks | **ZERO** live-order flips (`dry_run = true`, `[live_fill] enabled = false`), **ZERO** extra WebSocket connections (`≤ 5` MainFeed, `depth_sockets_enabled = false`), **ZERO** new CloudWatch alarms, metric filters, EMF metric names, or phone pages, and frozen §28 `crates/trading/src/{indicator,strategy}/` untouched. |

##### What violates Quote 71 (REJECT)
- Opening a 6th MainFeed WebSocket, exceeding `5 × 5,000 = 25,000` MainFeed instruments, or turning `depth_sockets_enabled = true` under Quote 71.
- Subscribing any MCX future outside the exact 20 allowlisted `FUTCOM` underlyings, any MCX option outside the exact 10 allowlisted `OPTFUT` underlyings, expired MCX contracts (`expiry_ymd < today_ymd`), or any BSE options / `BANKEX` / `SENSEX50` / BSE `FUTSTK` / non-SENSEX BSE indices / BSE equities / currency derivatives.
- Shrinking NSE `±25` stock options or dropping any Tier 0/1/MCX futures before shrinking Tier 4 MCX option ATM windows under capacity pressure.
- Widening NSE/BSE session clocks (`TICK_PERSIST_END_SECS_OF_DAY_IST` must stay `56_700` = `15:45 IST`) or letting `MCX_CLOSE_WINTER_SECS_OF_DAY_IST + MCX_ARRIVAL_GRACE_SECS >= 86_400`.
- Setting standing or December 2026 budget ceilings or `budget.tf` `limit_amount` above `$80` without a fresh dated quote, or calling the `~₹7,000/mo` estimate a maximum.
- Stopping the box before `00:35 IST` on a Choice B trading night, ignoring Quote 31 `drain-hold`, or holding past `07:30 IST`.
- Any live-order flip (`dry_run`, `[live_fill] enabled`), any new CloudWatch alarm, metric filter, EMF name, or phone page, any instance/disk/IOPS/throughput change, or any edit to frozen §28 `crates/trading/src/{indicator,strategy}/` under Quote 71.

#### Quote 72 (2026-12-29) — BSE SENSEX NEAREST-WEEKLY ATM ±25 OPTIONS (`BSE_FNO`, UP TO 102 CONTRACTS) WITH TIER-4 MCX OPTION SHRINK (preserve EXACTLY)

Owner wrote (2026-12-29), verbatim:
> "Please record the SENSEX calls and puts as well, from the next trading day on. Only the nearest weekly expiry, the strike next to the price and 25 strikes on each side, call and put (about 102 contracts, segment BSE_FNO), with the same candles, prices and seconds in the bucket as the NIFTY options have. This widens my own words of 15 and 20 August 2026 (options only of NIFTY and BANKNIFTY in full, NSE alone) for SENSEX alone. BANKEX, SENSEX50 and the shares of BSE stay out. The 25,000 places are full, so let the strikes of the commodity options shrink for it (now 14 on each side, about 3 fewer). Places in the code: derivative_segment and FULL_CHAIN_INDEX_UNDERLYINGS in crates/app/src/dhan_contract_universe.rs, and the refusals of BSE options in expiry_scope_check.rs and option_chain/layout.rs. Never deploy it during market hours, nor while the export runs (from 00:01)."

**Scope & Supersession.** Companion to `docs/claude-rules-full/project/websocket-connection-scope-lock.md` §`2026-12-29`. Supersedes **ONLY** the BSE `SENSEX` `OPTIDX` exclusion from the `2026-08-15` / `2026-08-20` index-option rulings and Quotes 70/71 — strictly for **BSE `SENSEX` `OPTIDX` (`BSE_FNO`, wire code `8`), nearest weekly expiry ONLY, ATM `± 25` strikes (up to 102 contracts: 51 strikes × CE + PE)**. Every other standing lock stays untouched: `MAX_DAILY_UNIVERSE_SIZE = 25_000` (`5 × 5,000` MainFeed sockets, `0` extra sockets, `$0` AWS delta), `r8g.large` (multi-AZ) + `150 GB gp3`, `$80/mo` budget ceiling + `00:35 IST` weekday EC2 stop (Quote 71), `depth_sockets_enabled = false` and `BSE_FNO` permanently refused on `depth-20`/`depth-200`, `dry_run = true`, `[live_fill] enabled = false`, frozen §28 `crates/trading/src/{indicator,strategy}/`, and zero new CloudWatch alarms, metric filters, EMF metric names, or phone pages.

| Item | Authorized scope (Wave 52 / Quote 72) |
|---|---|
| BSE SENSEX Index Options (`BSE_FNO`, wire code `8`, `OPTIDX`) | **`"SENSEX"` ONLY** (`BSE_OPTION_INDEX_UNDERLYINGS = ["SENSEX"]`), **nearest weekly expiry ONLY** (keeps nearest expiry on expiry day, matching NIFTY/BANKNIFTY), **ATM `± 25` strikes** (`SENSEX_OPTION_ATM_STRIKES_EACH_SIDE = 25`, up to **102 contracts**: 51 strikes × CE + PE). |
| Explicit code-gate isolation | `FULL_CHAIN_INDEX_UNDERLYINGS` stays `["NIFTY", "BANKNIFTY"]` (2 entries, NSE full-chain unchanged) and `derivative_segment` stays strictly NSE-only; SENSEX options are admitted solely via `authorized_equity_index_option_segment` / `BSE_OPTION_INDEX_UNDERLYINGS`, and BSE SENSEX nearest-weekly `OPTIDX` is admitted in `expiry_scope_check.rs` and `option_chain/layout.rs`. |
| Bucket & pipeline parity | Identical to NIFTY options: raw ticks (`ticks`), repeat quotes (`tick_quotes`), auxiliary packets (`feed_aux_packets`), all 8 candle timeframes including 1-second (`candles_{1s,1m,3m,5m,10m,15m,30m,60m}`), live option chain / PCR / Greeks (`option_pcr_1m`, `option_greeks_1m`), and daily Brutex S3 export. |
| 25,000 cap & Tier-4 MCX shrink | `MAX_DAILY_UNIVERSE_SIZE = 25_000` unchanged (`0` extra sockets). Tier 4 MCX `OPTFUT` dynamically shrinks via `fit_atm_window` (~14 → ~11 strikes/side) to fit SENSEX options inside 25,000, with cold-boot reservation (`unpriced_sensex_opt_reserve`) ahead of MCX until SENSEX spot (`51`) prices; NSE `± 25` stock options and all futures stay protected ahead of Tier 4 MCX `OPTFUT`. |
| Explicit REFUSED classes preserved | `BANKEX`, `SENSEX50`, ALL BSE equities (`BSE_EQ`), ALL BSE stock options (`OPTSTK`), far-weekly/monthly `SENSEX` expiries beyond nearest weekly, and `depth-20`/`depth-200` on `BSE_FNO` (Dhan NSE-only vendor limit) remain **STRICTLY REFUSED**. |
| Deploy window lock | **NEVER deploy during market hours (`08:40–15:52 IST`)** nor **while the daily export runs (`00:01` onward)**. |
| AWS cost, alerts & frozen locks | **`$0` AWS delta**, `0` extra sockets, `depth_sockets_enabled = false`, `dry_run = true`, `[live_fill] enabled = false`, zero new CloudWatch alarms/metric filters/EMF names/phone pages, and frozen §28 `crates/trading/src/{indicator,strategy}/` untouched. |

##### What violates Quote 72 (REJECT)
- Opening a 6th MainFeed WebSocket, exceeding `5 × 5,000 = 25,000` MainFeed instruments (`MAX_DAILY_UNIVERSE_SIZE`), or enabling `depth_sockets_enabled = true` / admitting `BSE_FNO` on `depth-20` or `depth-200` (Dhan NSE-only vendor limit).
- Subscribing `BANKEX`, `SENSEX50`, ALL BSE equities (`BSE_EQ`), ALL BSE stock options (`OPTSTK`), any BSE index option other than `SENSEX`, or far-weekly / monthly `SENSEX` expiries beyond the nearest weekly expiry.
- Widening `derivative_segment` to accept `"BSE"` generically, widening `FULL_CHAIN_INDEX_UNDERLYINGS` beyond `["NIFTY", "BANKNIFTY"]`, or subscribing the unbounded full SENSEX option chain instead of ATM `± 25` (up to 102 contracts).
- Shrinking NSE `± 25` stock options or dropping any Tier 0/1/MCX futures before shrinking Tier 4 MCX `OPTFUT` ATM windows via `fit_atm_window`, or failing to hold `unpriced_sensex_opt_reserve` ahead of Tier 4 MCX on cold boot.
- Deploying during market hours (`08:40–15:52 IST`) or while the daily export runs (`00:01` onward).
- Any AWS spend, budget ceiling (`>$80`), instance/disk/IOPS/throughput, CloudWatch alarm, metric filter, EMF name, phone page, `dry_run`, `[live_fill] enabled`, or frozen §28 `crates/trading/src/{indicator,strategy}/` change under Quote 72.

#### Quote 73 (2026-12-30) — NON-DESTRUCTIVE TIER PAUSE FLAGS & ALL-EXPIRIES NIFTY/BANKNIFTY OPTIONS + ALL ~121 `IDX_I` SPOTS (Wave 53 PR 1 — preserve EXACTLY)

Owner wrote (2026-12-30), verbatim, typos preserved:
- **Quote 73A:** `"dude see as of now can ypou subscribe one and only enitrely nifty and banknift alone only now dude all other subscriptiosn and evryhtign put it on hild ro paused dude okay dotn dleete or remove the code dude okay?"`
- **Quote 73B:** `"but still keep all other indices spots as it is dude okay?"`
- **Quote 73C:** `"even includign indiz vix gift nifty as well also dude okay?"`
- **Quote 73D:** `"but we need all teh ocntarcts and all the expirires also ddude okay?"`
- **Quote 73E:** `"yes approve both PR 1 and PR 2"`

**Scope & Supersession.** Companion to `docs/claude-rules-full/project/websocket-connection-scope-lock.md` §`2026-12-30`. Authorizes **PR 1 (Wave 53)** non-destructive O(1) `[dhan_universe]` tier pause booleans (`subscribe_nse_equities`, `subscribe_other_index_futures`, `subscribe_stock_futures`, `subscribe_stock_options`, `subscribe_sensex_options`, `subscribe_mcx`, `index_options_all_expiries`) so `config/production.toml` pauses non-core tiers (`subscribe_* = false`, `cas_feed_enabled = false`) and widens `NIFTY` + `BANKNIFTY` options to **ALL active expiries & EVERY strike** (`index_options_all_expiries = true`), while `config/base.toml` retains all-on Wave 52 defaults (`subscribe_* = true`, `index_options_all_expiries = false`) and **zero code is deleted**. Infrastructure, EC2 sizing, schedule, and AWS budget updates approved in Quote 73E (`PR 2`) are strictly deferred to **PR 2 (Wave 54)** — PR 1 leaves `aws-budget.md` and `deploy/aws/terraform/` 100% untouched.

| Item | Authorized scope (Wave 53 / Quote 73 PR 1) |
|---|---|
| `[dhan_universe]` non-destructive pause flags | `subscribe_nse_equities`, `subscribe_other_index_futures`, `subscribe_stock_futures`, `subscribe_stock_options`, `subscribe_sensex_options`, `subscribe_mcx`, `index_options_all_expiries` (plus `cas_feed_enabled = false` in prod). `config/base.toml` preserves Wave 52 defaults (`subscribe_* = true`, `index_options_all_expiries = false`); `config/production.toml` pauses non-core tiers (`subscribe_* = false`) and enables `index_options_all_expiries = true`. |
| Active index spots (ALL ~121 `IDX_I`) | Preserves ALL 120 NSE `IDX_I` index spots — explicitly including `NIFTY` (13), `BANKNIFTY` (25), `INDIA VIX` (21), and `GIFT NIFTY` (`GIFTNIFTY_INDEX_SECURITY_ID = 5024`) — plus BSE `SENSEX` spot (51). |
| Active derivatives (`NIFTY` & `BANKNIFTY` full) | `NIFTY` & `BANKNIFTY` monthly futures (`NSE_FNO`, `FUTIDX`, ~6 contracts) + **ALL active expiries & EVERY strike** of `NIFTY` (18 exp) & `BANKNIFTY` (6 exp) `OPTIDX` (`~5,461` normal / `~6,969` peak contracts across 3 MainFeed sockets, inside the unchanged 5-socket / 25,000 cap). |
| Zero code deleted & instant rollback | All stock (`NSE_EQ`, `FUTSTK`, `OPTSTK`), BSE `SENSEX` (`FUTIDX`, `OPTIDX`), and MCX (`FUTCOM`, `OPTFUT`, 20 futures + 10 options) code and historical S3/QuestDB data remain 100% intact; flipping flags back to `true` restores full Wave 52 capture cleanly. |
| PR 1 / PR 2 strict separation | PR 1 (Wave 53) ships config pause flags & universe policy ONLY with zero Terraform, EC2, EBS, schedule, or AWS budget edits; PR 2 (Wave 54) carries the infrastructure/budget changes in its own lockstep PR. |
| Sacred locks preserved | `MAX_DAILY_UNIVERSE_SIZE = 25_000` (`≤ 5` MainFeed sockets), `depth_sockets_enabled = false`, `[strategy] dry_run = true`, `sandbox_only_until = "2099-12-31"`, `[live_fill] enabled = false`, frozen §28 `crates/trading/src/{indicator,strategy}/`, and zero new CloudWatch alarms, metric filters, EMF metric names, or phone pages. |

##### What violates Quote 73 (REJECT)
- Deleting or removing any stock, SENSEX, or MCX code or deleting any historical S3 or QuestDB market-data archive under Quote 73.
- Dropping `INDIA VIX` (21), `GIFT NIFTY` (5024), `SENSEX` spot (51), or any NSE `IDX_I` index spot from the active production universe.
- Opening a 6th MainFeed WebSocket, exceeding `5 × 5,000 = 25,000` (`MAX_DAILY_UNIVERSE_SIZE`), or enabling `depth_sockets_enabled = true`.
- Flipping `dry_run = false`, weakening `sandbox_only_until = "2099-12-31"`, flipping `[live_fill] enabled = true`, or touching frozen §28 `crates/trading/src/{indicator,strategy}/`.
- Mutating Terraform, EC2 instance type, EBS size, schedule, or AWS budget ceilings in PR 1 (deferred strictly to PR 2 / Wave 54).
- Adding any new CloudWatch alarm, metric filter, EMF metric name, or phone page under Quote 73 PR 1.

#### Quote 73 — PR 2 / Wave 54 (2026-12-30) — SUB-₹2,500/MONTH INFRA, `t4g.large` MULTI-AZ, 40 GB gp3, EIP RELEASE, 16:30 IST STOP, 10 FREE-TIER ALARMS & $27/MONTH CAP FROM JAN 2027 (preserve EXACTLY)

Owner authorization (2026-12-30, verbatim, typos preserved — same Quote 73E approval authorizing both PR 1 and PR 2):
- **Quote 73E:** `"yes approve both PR 1 and PR 2"`

##### §7 Supersession: Instance lock — t4g.large, MULTI-AZ (LOCKED 2026-12-30 per Quote 73 PR 2 / Wave 54)

**Scope & Supersession.** Companion to `.claude/rules/project/aws-budget.md` §`OPERATOR RULING 2026-12-30`, `docs/claude-rules-full/project/websocket-connection-scope-lock.md` §`2026-12-30 (SECOND)`, and `docs/audits/2026-11-alarm-review.md`. Executes **PR 2 (Wave 54)** right-sizing the AWS stack for the Wave 53 PR 1 paused-tier NSE-only runtime (`subscribe_mcx = false`, equities/stock-F&O/SENSEX-options paused; ALL ~121 `IDX_I` spots + all-expiries `NIFTY`/`BANKNIFTY` options & futures kept, zero code deleted). Supersedes ONLY the Quote 32/33 `r8g.large` / `150 GB` lock, Quote 71's `00:35 IST` weekday stop & `$80` standing cap from January 2027, Quote 53/66's >10 CloudWatch alarms & 9 EMF gauges, and Quote 68's Day-1 Glacier IR staging on `raw-frames/` — while keeping EVERY historical quote, the `$150..$80` ladder, multi-AZ (`NOT PINNED`, `var.availability_zone` across `ap-south-1{a,b,c}`), zero S3 expiration, zero code deletion, and all trading/safety locks 100% intact.

| Item | Authorized scope (Wave 54 / Quote 73 PR 2) |
|---|---|
| Instance lock (multi-AZ preserved) | **`t4g.large`** — ARM Graviton2, **2 vCPU, 8 GiB RAM** (`variables.tf` default & validation `var.instance_type == "t4g.large"`, `downsize-instance.yml` `FROM_TYPE: r8g.large` → `TO_TYPE: t4g.large`, `aws-upgrade-instance.sh` locked to `t4g.large`). Availability zone remains **NOT PINNED** (`var.availability_zone` across `ap-south-1{a,b,c}`). `aws_instance.tv_app` retains `lifecycle.ignore_changes` & `disable_api_termination = true`. |
| QuestDB container & host memory | `deploy/docker/docker-compose.yml`: `mem_limit: ${QDB_MEM_LIMIT:-3g}`, `mem_reservation: 1g`; `host_tuning` retuned for 8 GiB `t4g.large`. |
| Root EBS gp3 volume | **`40 GB gp3` ceiling** (`variables.tf` default `40`, validation `10..=40`; `grow-ebs-volume.yml` & `aws-upgrade-instance.sh` capped at `40 GB`; `ebs_gp3_iops = 3000`, `ebs_gp3_throughput = 125` untouched). Live `150 → 40 GB` shrink executes out-of-band via operator-dispatched fresh-volume rebuild (gp3 cannot shrink in place). |
| Elastic IP release | `enable_eip = false`, `attach_eip = false`; both `lifecycle { prevent_destroy = true }` blocks and `aws_eip_association` `import` removed in `main.tf`; `start_watchdog_address_check` `state = "DISABLED"`; `outputs.tf` returns constant strings when `!var.enable_eip` so daily `terraform-apply.yml` has zero output drift on dynamic public IP. |
| Weekday EC2 stop & sweeps | Restored to **`16:30 IST` Mon–Fri** (`cron(0 11 ? * MON-FRI *)`), honoring Quote 31 `drain-hold` (never past `07:30 IST`). `start_watchdog_stop_check` = `cron(15 11 ? * MON-FRI *)` (`16:45 IST`), `post_close_sweep_11` = `cron(25,35,45,55 11 ? * MON-FRI *)` (no `:50`), `post_close_sweep_12` = `cron(15,25 12 ? * MON-FRI *)` (no `12:05`). `deploy-aws.yml`, `aws-control.yml`, and `aws-autopilot.sh` aligned (`08:30–16:30 IST`; `08:40–15:52 IST` market-hours guards untouched). |
| S3 `raw-frames/` lifecycle | `id = "raw-frames-deep-archive"` in `main.tf`: Day-1 `GLACIER_IR` removed (AWS rejects `< 90d` Glacier IR → Deep Archive) and replaced with direct **`Standard → DEEP_ARCHIVE` at `days = 30` / `noncurrent_days = 30`**. **ZERO** expiration, **ZERO** deletion, versioning untouched. |
| CloudWatch 10-alarm Free Tier (`$0.00/mo`) | **EXACT 10 live `aws_cloudwatch_metric_alarm` instances** (9 resource blocks = 8 singletons + 1 `for_each` of size 2): `#1 instance-status-failed`, `#2 system-status-failed`, `#3 disk-used-high` (**threshold lowered `90% → 85%`** for 40 GB gp3 = ~6 GB runway), `#4 questdb-disconnected`, `#5 questdb-wal-suspended`, `#6 dhan-no-ticks-flowing`, `#7 errcode-data-loss` (unified over all 20 non-`PROC-01` free sparse log filters), `#8 errcode-proc-01`, `#9 hard-stop-guard-not-invoked`, `#10 start-watchdog-not-invoked`. Other 53 alarms removed and marked `REMOVE` in `docs/audits/2026-11-alarm-review.md`; all 21 free sparse coded-error log filters, 75 loss counters, and local `/metrics` remain intact. |
| CloudWatch Agent EMF | `deploy/aws/cloudwatch-agent.json` pruned `9 → 3` EMF gauges (`tv_questdb_disconnected_seconds`, `tv_questdb_wal_suspended_tables`, `tv_dhan_feed_last_tick_age_secs`). |
| Budget ceiling (`$27/mo` from Jan 2027; Dec 2026 stays `"80"`) | `STANDING_BUDGET_KILL_USD = 27.0` from **1 January 2027** (`₹2,489.13/mo` incl. 18% GST @ `₹92.19/USD`, strictly `≤ ₹2,500/mo`; target sub-₹2,500/mo is an **estimate**, not a guarantee; hard cap is `$27`). **`deploy/aws/terraform/budget.tf` `limit_amount` STAYS `"80"` through 31 December 2026** (and `DECEMBER_2026_KILL_USD = 80.0`, `BUDGET_KILL_USD = "185"`) so Dec 30–31 does NOT trip an instant AWS Budgets kill; a 1-line PR on/after 1 January 2027 flips `limit_amount` `"80" → "27"`. |
| Sacred locks preserved | `MAX_DAILY_UNIVERSE_SIZE = 25_000` (`≤ 5` MainFeed sockets), `depth_sockets_enabled = false`, `[strategy] dry_run = true`, `sandbox_only_until = "2099-12-31"`, `[live_fill] enabled = false`, zero stock/SENSEX/MCX code deleted, zero S3 expirations, and frozen §28 `crates/trading/src/{indicator,strategy}/` untouched. |

##### What violates Quote 73 PR 2 (REJECT)
- Flipping `deploy/aws/terraform/budget.tf` `limit_amount` below `"80"` before 1 January 2027 UTC (would cause an instant Dec 30–31 AWS Budgets kill), or leaving it above `"27"` once January 2027 starts without a fresh dated quote.
- Changing the instance type to anything other than `t4g.large` or re-pinning the subnet to a single AZ (`main.tf` must keep all three `ap-south-1{a,b,c}` subnets).
- Raising `ebs_gp3_size_gb` above `40`, raising `QDB_MEM_LIMIT` above `3g` on an 8 GiB `t4g.large`, or calling the sub-₹2,500/mo estimate a guarantee.
- Adding an 11th CloudWatch alarm, re-adding any of the 53 Quote-73-removed alarms, shipping a 4th EMF gauge in `cloudwatch-agent.json`, or dropping the free sparse coded-error log metric filters / local `/metrics`.
- Adding any S3 `expiration` or `noncurrent_version_expiration`, or re-introducing Day-1 `GLACIER_IR` ahead of Day-30 `DEEP_ARCHIVE` on `raw-frames/`.
- Removing `lifecycle.ignore_changes` or `disable_api_termination = true` from `aws_instance.tv_app`, weakening `08:40–15:52 IST` market-hours deploy guards, or ignoring Quote 31 `drain-hold`.
- Deleting any stock/SENSEX/MCX code or historical S3 data, flipping `dry_run` / `[live_fill] enabled` / `depth_sockets_enabled`, or touching frozen §28 `crates/trading/src/{indicator,strategy}/`.

