---
paths:
  - "deploy/docker/docker-compose.yml"
  - "deploy/aws/**"
  - "scripts/aws-*"
  - "crates/app/src/infra.rs"
  - "crates/trading/src/candles/seal_ring.rs"
  - "crates/trading/src/indicator/**"
  - "crates/trading/src/strategy/**"
---

# AWS Budget Enforcement — t4g.large LOCKED (Quote 73, 2026-12-30, sub-₹2,500/mo stack; $27/mo cap from Jan 2027)

> **⚠ TITLE CHANGED 2026-12-30 (operator Quote 73 PR 2 / Wave 54, `daily-universe-scope-expansion-2026-05-27.md` §0 Quote 73).** With Wave 53 PR 1 pausing non-core tiers (`subscribe_mcx = false`, equities/stock-F&O/SENSEX-options paused; ALL ~121 `IDX_I` spots + all-expiries `NIFTY`/`BANKNIFTY` options & futures kept, zero code deleted), the lock moves from **r8g.large** (2 vCPU / 16 GiB, `150 GB gp3`, `00:35 IST` stop, `$80/mo` cap, Quote 71) to **t4g.large** (ARM Graviton2, 2 vCPU / 8 GiB, multi-AZ preserved), `40 GB gp3` ceiling (3,000 IOPS / 125 MiB/s), `QDB_MEM_LIMIT=3g`, Elastic IP released (`enable_eip = false`, `attach_eip = false`), weekday EC2 stop restored to `16:30 IST` (`cron(0 11 ? * MON-FRI *)`), `raw-frames/` direct `Standard -> DEEP_ARCHIVE` at 30 days, **exact 10 free-tier CloudWatch alarms (`$0.00/mo`)**, EMF pruned `9 -> 3` gauges, and a **`$27/mo` standing hard stop from 1 January 2027** (`₹2,489/mo` incl. 18% GST @ `₹92.19/USD`). December 2026 stays at `$80` in `deploy/aws/terraform/budget.tf` (`limit_amount = "80"`) through Dec 31, 2026 so Dec 30–31 does not trip an instant AWS Budgets kill; a 1-line PR on/after Jan 1, 2027 flips `limit_amount` `"80" -> "27"`. The sub-₹2,500/mo figure is an **estimate**, not a guarantee; the hard cap is `$27` from Jan 2027. All historical titles and banners below are retained verbatim as audit history.

> **⚠ TITLE CHANGED 2026-10-21 (operator Quotes 32/33, `daily-universe-scope-expansion-2026-05-27.md` §0).** The lock moves from **r8g.xlarge** (4 vCPU / 32 GiB, ~₹5,824–7,382/mo, Quote 13) to **r8g.large** (2 vCPU / 16 GiB), multi-AZ kept, with a fresh 150 GB root, on the 2026-10-22 rebuild. The owner's estimate is about $70–75 a month; it is an estimate from the 1–13 Oct bill, not a maximum. The only hard maximum is the budget stop (Quotes 36/37 below). The old title is kept in the banner below as history.

> **⚠ TITLE CORRECTED 2026-08-12 (operator Quote 15 — "this is our finalsied
> instancue dude okay? just sue this evrywhere neitlrey").** This H1 read
> **"t4g.medium LOCKED ~₹1,022/mo"** until now — a figure from 2026-05-18, two
> instance locks and a 6× cost change out of date, sitting at the very top of
> the file whose entire job is to state the bill. Every dated banner below
> already carried the correct supersession chain, so a careful reader was
> served; a quick one read the title and got a number roughly **one sixth** of
> the real one. The live lock is **r8g.xlarge** (Quote 13, 2026-08-08 — the
> 13-timeframe + current-day tick-retention sizing), the bill is
> **~₹5,824–7,382/mo incl GST** at ~210 hrs, and the Quote 9 sub-₹1,000 target
> is **knowingly breached ~6×** with the downward ratchet ladder PAUSED. The
> ₹1,022 figure below is retained as 2026-05-18 historical audit — it describes
> a different instance, a different universe, and a different stack, and must
> never be quoted as current.

> **⚠ SUPERSEDED 2026-05-27 by [`daily-universe-scope-expansion-2026-05-27.md`](./daily-universe-scope-expansion-2026-05-27.md):** instance upgraded t4g.medium → t4g.large (8 GiB), bill ~₹1,022/mo → ~₹1,514/mo, cron 08:00 → 08:30 IST. Contents below retained as 2026-05-18 historical audit; current effective contract lives in the superseding file.
>
> **⚠ FURTHER SUPERSEDED → r8g.large 2026-06-30 (operator Quote 7 in [`daily-universe-scope-expansion-2026-05-27.md`](./daily-universe-scope-expansion-2026-05-27.md) §7):** instance upgraded m8g.large → **r8g.large** (Graviton4, 2 vCPU / 16 GiB), bill → ~₹2,919/mo incl GST (270 hrs, 30 GB EBS, +EIP kept). The current effective instance lock lives in that file's §7.
>
> **⚠ RE-SUPERSEDED AGAIN → t4g.large 2026-08-07 (operator Quote 12 in [`daily-universe-scope-expansion-2026-05-27.md`](./daily-universe-scope-expansion-2026-05-27.md) §0/§7):** instance UPGRADED t4g.medium → **t4g.large** (Graviton2, 2 vCPU / **8 GiB**, $0.0448/hr) — NOT for performance: AWS ran out of **t4g.medium capacity in ap-south-1a** and the box, pinned to that single AZ by `main.tf:77`, could not start at all (Aug 5 = 0h, Aug 7 = 0h; six manual start attempts refused with `InsufficientInstanceCapacity`). A different instance type draws from a different capacity pool. Bill → **~₹1,896/mo** incl GST at 270 hrs / **~₹1,473/mo** at ~176 hrs (live 30 GB root, EIP kept) — i.e. **+₹400–600/mo, and the Quote 9 sub-₹1,000 target is NOT met and moves further away**. The ₹0-extra alternative (multi-AZ so the SAME t4g.medium can start in 1b/1c) was presented and not chosen; it stays available and would permit reverting under its own dated quote. The current effective instance lock lives in that file's §7.
>
> **⚠ RE-SUPERSEDED → t4g.medium 2026-07-15 (operator Quote 8 in [`daily-universe-scope-expansion-2026-05-27.md`](./daily-universe-scope-expansion-2026-05-27.md) §7):** instance DOWNSIZED r8g.large → **t4g.medium** (Graviton2, 2 vCPU / 4 GiB), QuestDB QDB_MEM_LIMIT 4g → 1g. INTERIM bill → ~₹1,471/mo incl GST at 270 hrs with the live 50 GB root (gp3 cannot shrink; the 20 GB fresh-volume recreate — an executor pre-stage, NOT operator-quoted — drops it to ~₹1,197/mo; ~₹986/mo requires BOTH the ~176-hr auto-schedule basis AND the post-recreate 20 GB volume — on the live 50 GB root the ~176-hr figure is ~₹1,260, and ~₹986 is never the 270-hr one). EIP kept. The current effective instance lock lives in that file's §7. This file's original t4g.medium tables below remain 2026-05-18 historical audit (different universe/stack — do not reuse the ₹1,022 figure).
>
> **⚠ LIVE-VOLUME CORRECTION 2026-07-19:** the banner above's "live 50 GB root" premise was factually WRONG — `aws ec2 describe-volumes vol-073ccaa417a0f344b` (run live 2026-07-19 via the coordinator session) returned **30 GiB gp3 (3000 IOPS / 125 MiB/s), in-use**, attached to `i-0b956d0209231a48b` at `/dev/xvda` since 2026-05-24. The 2026-07-13 approved 30→50 GB grow (COST NOTE below) was RECORDED but **never physically applied**. Corrected interim bill: EBS $0.0912 × 30 = $2.74; subtotal $6.05 + $3.60 + $2.74 + $0.18 + $0.28 = $12.85 → ₹1,092 → ×1.18 GST = **~₹1,289/mo** at 270 hrs (was stated ~₹1,471/mo; the ~176-hr figure is ~₹1,077, was stated ~₹1,260). Post-recreate figures unchanged (~₹1,197 / ~₹986 — they assumed 20 GB). **FLAGGED FOLLOW-UP:** the disk-pressure remediation the grow was approved for is UNAPPLIED — the 82%-disk-pressure risk may recur; applying the grow (or formally accepting 30 GB) is an operator/infra decision, deliberately NOT taken in the docs-only PR carrying this note. *(RESOLVED same day by the 2026-07-19 OPERATOR RULING below: 30 GB is formally ACCEPTED and the 30→50 grow is CANCELLED.)* Full arithmetic + authority: `daily-universe-scope-expansion-2026-05-27.md` §7 (2026-07-19 correction note) + §0 (2026-07-19 approvals bullet).
>
> **⚠ OPERATOR RULING 2026-07-19 — 30 GB accepted, t4g.medium as-of-now, NEW HARD TARGET < ₹1,000/mo:** verbatim quote + the itemized sub-1K path live in the dedicated "OPERATOR RULING 2026-07-19" section below. The base bill alone (~₹1,077/mo at the ~176-hr auto-schedule basis) EXCEEDS the target — <₹1,000 is UNREACHABLE without at least one operator-gated lever; see the lever table.

## OPERATOR RULING 2026-12-30 — Quote 73 Sub-₹2,500/month Stack (PR 2 / Wave 54)

Owner, 2026-12-30 (verbatim, typos preserved — companion to Wave 53 PR 1 pause flags):
- **Quote 73A–D:** `"dude see as of now can ypou subscribe one and only enitrely nifty and banknift alone only now dude all other subscriptiosn and evryhtign put it on hild ro paused dude okay dotn dleete or remove the code dude okay?"` / `"but still keep all other indices spots as it is dude okay?"` / `"even includign indiz vix gift nifty as well also dude okay?"` / `"but we need all teh ocntarcts and all the expirires also ddude okay?"`
- **Quote 73E:** `"yes approve both PR 1 and PR 2"`

Full record and REJECT list: `docs/claude-rules-full/project/daily-universe-scope-expansion-2026-05-27.md` §0 Quote 73 (PR 2 / Wave 54) and `docs/claude-rules-full/project/websocket-connection-scope-lock.md` §2026-12-30 (SECOND).

| Lever | Before (Quote 71, 2026-12-27) | After (Quote 73 PR 2 / Wave 54, 2026-12-30) |
|---|---|---|
| Instance lock (multi-AZ preserved) | `r8g.large` (2 vCPU / 16 GiB Graviton4) | **`t4g.large`** (ARM Graviton2, 2 vCPU / **8 GiB RAM**, multi-AZ `ap-south-1{a,b,c}` preserved; `downsize-instance.yml` `FROM_TYPE: r8g.large` → `TO_TYPE: t4g.large`, `aws-upgrade-instance.sh` locked to `t4g.large`) |
| QuestDB container memory & host tuning | `QDB_MEM_LIMIT=6g` on 16 GiB host | **`QDB_MEM_LIMIT=3g`**, `mem_reservation: 1g` (`docker-compose.yml`); host-tuning retuned for 8 GiB `t4g.large` |
| Root EBS gp3 volume | `150 GB gp3` (3,000 IOPS / 125 MiB/s) | **`40 GB gp3` ceiling** (`variables.tf` default `40`, validation `10..=40`; `grow-ebs-volume.yml` & `aws-upgrade-instance.sh` capped at `40 GB`; IOPS `3,000` / throughput `125 MiB/s` untouched; live `150 → 40 GB` shrink requires operator-dispatched fresh-volume rebuild since gp3 cannot shrink in place) |
| Elastic IP | Kept & attached (`enable_eip = true`, `attach_eip = true`, `prevent_destroy = true`) | **Released** (`enable_eip = false`, `attach_eip = false`, both `prevent_destroy` blocks & EIP association `import` removed; `start_watchdog_address_check` `state = "DISABLED"`; `outputs.tf` returns constant strings so daily `terraform-apply.yml` has zero drift on dynamic public IP) |
| Weekday EC2 stop & post-close sweeps | `00:35 IST` Tue–Sat (`cron(5 19 ? * MON-FRI *)`) | **Restored to `16:30 IST` Mon–Fri** (`cron(0 11 ? * MON-FRI *)`), honoring Quote 31 `drain-hold` (never past `07:30 IST`); `stop_check` `16:45 IST` (`cron(15 11 ? * MON-FRI *)`); post-close sweeps `11:25,35,45,55` & `12:15,25` UTC; `deploy-aws.yml` & `aws-autopilot.sh` aligned |
| S3 `raw-frames/` lifecycle (`main.tf`) | Day-1 `GLACIER_IR` → `DEEP_ARCHIVE` | **Direct `Standard → DEEP_ARCHIVE` at `days = 30` / `noncurrent_days = 30`** (`id = "raw-frames-deep-archive"`, Day-1 `GLACIER_IR` removed because AWS rejects `<90d` Glacier IR → Deep Archive; zero expiration, versioning untouched) |
| CloudWatch alarms (`deploy/aws/terraform/*.tf`) | `63` live alarms (`$5.30+/mo`) | **EXACT `10` AWS Free-Tier alarms (`$0.00/mo`)**: `#1 instance-status-failed`, `#2 system-status-failed`, `#3 disk-used-high` (**threshold lowered `90% → 85%`** for 40 GB gp3 = ~6 GB runway), `#4 questdb-disconnected`, `#5 questdb-wal-suspended`, `#6 dhan-no-ticks-flowing`, `#7 errcode-data-loss` (unified over all 20 non-`PROC-01` free sparse log filters), `#8 errcode-proc-01`, `#9 hard-stop-guard-not-invoked`, `#10 start-watchdog-not-invoked`. All 53 removed alarms recorded `REMOVE` in `docs/audits/2026-11-alarm-review.md`; all free sparse log filters & local `/metrics` remain intact |
| CloudWatch Agent EMF (`cloudwatch-agent.json`) | `9` EMF gauges | **Pruned `9 → 3` gauges** (`tv_questdb_disconnected_seconds`, `tv_questdb_wal_suspended_tables`, `tv_dhan_feed_last_tick_age_secs` — exact gauges read by kept alarms) |
| Standing budget stop line (from 1 Jan 2027) | `$80/mo` (Quote 71) | **`$27/mo` standing hard cap from 1 January 2027** (`₹2,489.13/mo` incl. 18% GST @ `₹92.19/USD`, strictly `≤ ₹2,500/mo`; enforced by `STANDING_BUDGET_KILL_USD = 27.0`). Target sub-₹2,500/mo is an **estimate**, not a guarantee; the hard cap is `$27` |
| December 2026 native `budget.tf` `limit_amount` | `"80"` (Quote 71) | **UNCHANGED `"80"` through 31 December 2026** (so Dec 30–31 does NOT trip an instant AWS Budgets kill after Dec spend accrued under `r8g.large` + `150 GB`; `DECEMBER_2026_KILL_USD = 80.0` preserved; historical Oct `$185` Quote 45 & Nov `$140` Quote 59 unchanged). A **1-line PR on/after 1 January 2027** flips `budget.tf` `limit_amount` `"80" → "27"` |

**Honest limits (no false-OK):** Merging PR 2 updates Terraform, CloudWatch alarms/EMF, schedules, Docker defaults, workflows, scripts, and the Jan 2027 `$27` code clamp, while `aws_instance.tv_app` preserves `lifecycle.ignore_changes` (`instance_type`, `root_block_device[0].volume_size`) and `disable_api_termination = true` — so the live box remains `r8g.large` / `150 GB` until the operator dispatches the out-of-band downsize (`downsize-instance.yml`) and 40 GB fresh-volume rebuild outside market hours, and `budget.tf` stays `"80"` until the 1-line Jan 1, 2027 PR. The sub-₹2,500/mo monthly projection is an **estimate** (incl. 18% GST @ `₹92.19/USD`), not a guarantee; the hard ceiling from Jan 2027 is `$27/mo`. All sacred safety locks (`dry_run = true`, `sandbox_only_until = "2099-12-31"`, `[live_fill] enabled = false`, `depth_sockets_enabled = false`, `≤ 5 × 5,000` MainFeed sockets, zero stock/SENSEX/MCX code deleted, zero S3 expirations, frozen §28 `crates/trading/src/{indicator,strategy}/`) remain 100% intact.

## OPERATOR RULING 2026-12-27 — Choice B Full MCX Session (00:35 IST weekday stop) & $80/month hard stop incl. 18% GST (₹7,375/mo @ ₹92.19/USD) (Quote 71)

Owner, 2026-12-27 (verbatim, typos preserved):
- `"i beleive as of now till this its fine right dude am i right dude tell me dude okay?All 20 Major MCX Futures + All 10 MCX Options (current expiry, ATM ±25)	~1,100 – 1,125	YES — tight fit (~450 spare left for backups; on peak index-strike days backups trim toward 0)	ZERO"`
- `"ok now make it as max 80 dollar dude per month so can we expeat per motnh incldued gst around 7k inr right dide am i irght rbo tell me dude okay? i believe chocie b final 12.35 am closign roght dude am i right bro tell me dude okay?"`
- `"see whatver or whichever is recommended do all of tehm everythgn dude okay? btu ensure to ahvieve everyhtign dude okay?"`

Full record and REJECT list: `docs/claude-rules-full/project/daily-universe-scope-expansion-2026-05-27.md` §0 Quote 71 and `docs/claude-rules-full/project/websocket-connection-scope-lock.md` §2026-12-27 (SECOND).

| | Before (Quotes 37 / 66 / 67) | After (Quote 71, 2026-12-27) |
|---|---|---|
| Standing monthly stop line (`STANDING_BUDGET_KILL_USD` + native `limit_amount`) | `$54` from 1 January 2027 (Quote 66) | **`$80/mo`**, GST included (`IncludeTax = true`, **`₹7,375/mo` hard stop** @ `₹92.19/USD`) |
| December 2026 stop line (`DECEMBER_2026_KILL_USD` + native `limit_amount`) | `$66` December 2026 only (Quote 67) | **`$80/mo`** (all lockstep sites aligned to `"80"` / `80.0`; historical October `$185` Quote 45 and November `$140` Quote 59 unchanged) |
| Weekday EC2 stop schedule | `16:30 IST` (`cron(0 11 ? * MON-FRI *)`, Quote 37) | **`00:35 IST` (`12:35 AM IST` Tue–Sat = `cron(5 19 ? * MON-FRI *)`)**, honoring Quote 31 `drain-hold` (never past `07:30 IST`) |
| Choice B MCX session window | None (MCX excluded) | **`09:00–23:30 IST` summer (US DST)** / **`09:00–23:55 IST` winter** (`MCX_COMM`, 20 major `FUTCOM` + 10 major `OPTFUT` ATM `±25`, Tier 4); NSE/BSE `[09:00, 15:45)` / `09:15–15:30` UNTOUCHED |
| Expected monthly bill (estimate, not a guarantee) | `~₹4,600–₹5,810/mo` | **Around `~₹7,000/mo` incl. 18% GST** under Choice B ~16h/weekday runtime on `r8g.large`; the hard ceiling is **`$80` (`₹7,375/mo`)** |
| Compute / Disk / WebSockets / Alarms / Live orders | `r8g.large` (multi-AZ), `150 GB gp3` (3,000 IOPS / 125 MiB/s), `≤ 5` MainFeed sockets (`25,000` max), `depth_sockets_enabled = false`, `dry_run = true`, `[live_fill] enabled = false` | **UNCHANGED** — `0` extra WebSocket connections, `0` new CloudWatch alarms/metric filters/EMF names/phone pages, `0` live-order flips |

## OPERATOR RULING 2026-12-24 — December 2026 only: stop at $66 so the last four trading days are recorded; ₹5,000 from January 2027 (Quote 67)

Owner, 2026-12-24: "yes keep it dude atekast starting jan mon th 2027 can ti be alwyas inside with 5k inr that too alwyas after considerg all oru newre requiemenets fucntionlaities scenarios and evryhtign as well dude okay?" Full record and REJECT list: `docs/claude-rules-full/project/daily-universe-scope-expansion-2026-05-27.md` §0 Quote 67.

| | Before (Quote 66) | After (Quote 67) |
|---|---|---|
| December 2026 (`DECEMBER_2026_KILL_USD`, code clamp + native `limit_amount`) | $54 | **$66**, December 2026 (UTC month) only; expected bill about $63 (₹5,810) |
| From 1 January 2027 | $54, GST included | **unchanged: $54**; native `limit_amount` "66" -> "54" on or after 1 January |

Measured 24 December (Cost Explorer, before GST): r8g.large about $0.67 a trading day; disk $0.44, stored files about $0.30, alarms $0.21 and the fixed address $0.12 every day, server on or off.

## COST NOTE 2026-12-24 — the fixed public address (Quote 68 step 3): costs a little more until it is released (Estimate)

At $0.005 an hour per address, 18% GST, ₹92.19 a dollar (the rate is this repository's constant, not a bill):

| Stage | ₹ a month |
|---|---:|
| Today: fixed address attached all month | 397 |
| Detached but kept (AWS bills an idle address) plus the random one while the server is on, 176 to 270 h | 493 to 544 |
| Released: only the random one | 96 to 147 |
| **Saving, only after release** | **250 to 301** |

The address check adds about 2,900 short Lambda runs a month, expected inside the free tier. No alarm, metric, filter or EMF name added. The 2026-07-19 "VERIFIED-UNSAFE-STANDALONE" verdict was about the server of that time; the order now is `docs/runbooks/eip-release.md`.

## OPERATOR RULING 2026-12-14 — strict under-₹5,000/month incl. 18% GST (@ ₹92.19/USD): $54 standing stop line & zero-monitoring-loss CloudWatch consolidation (Quote 66)

Owner, 2026-12-14 (verbatim, typos preserved): `"see you shdou lrun 30 days also with buffer without missign any single ttradign day buffere runnign horus m anually or uaotmically also wihtout even stoppign anythgin ddue but still with in 5 k inr including gst tax other chanregs dude okay? not 5.5k only 5 k inr per motnhd dude okayu?"`, `"but not msisign any ticks or data or not even the single latency issues also dude okay?"`, `"jsut go ahea dwith whatver your reocmmendation dude okauy? jsut go ajea dide okay?"`. Full record and REJECT list: `docs/claude-rules-full/project/daily-universe-scope-expansion-2026-05-27.md` §0 Quote 66.

| | Before (Quotes 53/54 + Tier-1+2) | After (Quote 66, 2026-12-14) |
|---|---|---|
| Standing stop line (`STANDING_BUDGET_KILL_USD` + native `limit_amount`) | $62 from 1 December 2026 (Quote 54) | **$54 from 2026-12-14** (`₹4,978.26` incl. 18% GST @ `₹92.19/USD`, strictly ≤ ₹5,000/mo) |
| Display FX rate (`budget_digest::INR_PER_USD`) | `85.0` (stale) | **`92.19`** (live Dec 2026 USD/INR) |
| Compute / EBS / Elastic IP | `r8g.large` (`$0.0826/hr` Mumbai, verified Dec 5 2026) + `150 GB gp3` + EIP | **UNCHANGED** (zero tick loss, zero latency change) |
| Always-billed custom CW metrics | `38` (`23` EMF + `13` non-sparse `= *` log filters + disk + watchdog = `$8.40/mo`) | **`11`** (`9` live EMF gauges + disk + watchdog = `$0.30/mo`; saves **`$8.10/mo` pre-tax**) |
| CloudWatch alarm-metric units | `82` (`75` alarms + `7` math legs = `$7.20/mo`) | **`64`** (`60` prod alarms + `4` math legs = `$5.40/mo`; saves **`$1.80/mo` pre-tax**) |
| `/tickvault/prod/metrics` filter count | `91 / 95` (4 free) | **`43 / 95`** (52 free; 69 unsliced loss-group filters packed into **7** `> 0` OR filters + 6 sliced = 13 -> `91 + 7 = 98 <= 100` zero-race single-shot apply!) |
| Projected monthly bill (incl. 18% GST @ ₹92.19, baseline `$4.45` Other) | `₹5,648` (176h) / `₹5,792` (192h) / `₹6,151` (232h) | **`₹4,571` (176h) / `₹4,715` (192h) / `₹4,966` (220h = +28h buffer)** |
| Sensitivity w/ Nov Cost Explorer measured `$6.80` Other (incl. `~$2.60` `APS3-DataTransfer-Regional-Bytes`) | `₹5,903` (176h) / `₹6,047` (192h) | **`₹4,826` (176h) / `₹4,970` (192h)** — both `≤ $54` & `≤ ₹5,000` (verified 2026-12-15: single-AZ `ap-south-1b` deployment + free `aws_vpc_endpoint.s3_gateway` are already in place; `APS3-DataTransfer-Regional-Bytes` bills Mumbai public-IP market-data/egress with no zero-cost Terraform lever, and Interface VPC endpoints would add `$7.30/mo` each) |

**2026-12-25 (noise lock §2.26 row 3):** `PROC-01`, `CLOCK-SKEW-01` and `DHAN-FEED-TIME-01` have their own alarm again on their existing filters: 3 more alarms, about $0.30 a month before tax; no new filter (two log filters fewer, row 4).

All 20 `local.error_code_alerts` filters + `hot_path_02` filter remain intact (routed into **6** operator-triage family alarms — with `errcode-spill-deferral` isolated from `errcode-data-loss` so benign spill deferrals never mask `PROC-01`/`AGGREGATOR-DROP-01`/`HOT-PATH-02` — preserving exact `ok_recovery` & period/eval semantics), all 75 loss-group counters and all 6 persistence counters (including depth drop-minus-spilled) remain seeded and paged, and 100% of metrics remain live on local `/metrics`. **Mid-December note (2026-12-14):** Dec 1–14 already accrued ~14 days at the prior 38-metric / 82-alarm-unit rate (`~$5.50` incl. GST sunk); watch the daily Telegram budget digest (`INR_PER_USD = 92.19`) through late December.

## NOTE 2026-11-16 — the hard-stop guard now logs how old the Budgets figure is (no behaviour change)

Measured 16 Nov 2026: the budget's `LastUpdatedTime` read 14 Nov 06:29 UTC, so the month-to-date figure the hourly hard-stop guard compares with the stop line trailed the bill by about two days, and a stop at the December $62 line can fire days after spend crosses it. The guard now reads `Budget.LastUpdatedTime` from the same free `DescribeBudget` call and adds two fields to its decision log line and result: `budget_data_age_hours` and `estimated_spend_now_usd` (spend projected at the figure's own daily rate; an ESTIMATE, labelled as one; left empty when the figure is stamped on UTC day 1 or 2, when it may still be last month's total). The stopped-box path (holding a budget stop) gets the warning below but adds no field to its own line. When the figure is over 48 hours old it writes one `LAMBDA-AWS-01` warning per run. **Nothing about when the box stops changed:** the stop still compares only `ActualSpend` with the line, pinned by `test_mtd_reading_stop_decision_is_unchanged_by_the_freshness_fields`. No new page, alarm, metric filter or EMF name; no metric filter reads the guard's log group (Verified in `deploy/aws/terraform`, 2026-11-16). Cost $0 (same call, a few more log bytes). Code: `crates/aws-lambdas/src/budget_spend.rs`, `crates/aws-lambdas/src/hard_stop_guard.rs` (`mtd_reading`).

## COST NOTE 2026-11-14 — the daily Brutex export and its read-only role (Quote 60)

Owner, 2026-11-14: "yes build the daily export and read-only login dude"; cards "Everything daily, kept forever", "CSV.gz, same as now (Recommended)", "Role your Mac login switches into (Recommended)". Full record and REJECT list: `daily-universe-scope-expansion-2026-05-27.md` §0 Quote 60. The first card priced a second copy of every day (about $4.5 more each month, breaking the ₹5,500 cap within months); the build does NOT make a second copy: it writes each partition to the archive's own key and the archive later reuses it.

| Cost | Size | Basis |
|---|---|---|
| Manifest, counts file and DONE per day | about $0 (kilobytes a day) | Assumed |
| Partitions in S3 earlier than the archive would put them (ticks ~15 days, candles ~90) while still on the box | roughly $1–2 a month | Assumed, sizes not measured |
| PUT/HEAD/LIST requests | a few hundred a day, cents a month | Assumed |
| Content-addressed copies for partitions changed after the export | Unknown | depends on late rows after 15:45; the export now waits for the evening WAL replay and for the after-close depth pass while it can still write (2026-11-14 review), which removes the regular cases. *(2026-11-14 evening audit: until then only the session day waited for the evening replay; a catch-up day 2 or more days old ran anyway, so shed frames of it replayed later made a second copy. A forced catch-up day now waits for that replay too, except on its last chance (no later trading day keeps it inside the 7-day window, so a weekend or holiday counts), when it still runs so it never leaves the window with no DONE. A replay counts as pending while one runs on the box, and on the planned evening restart until the drain hold first reports. Replayed rows of a day on its last chance can still make a second copy.)* |
| **Largest hour export, unmeasured** (2026-11-14 evening audit): the sorted export of one `market_depth_book` hour (largest seen 607,945,897 B gzipped, 2026-11-12T09) must finish inside the 600 s export timeout | if it does not, that day gets no DONE after 3 attempts (no extra AWS cost, Brutex sees the day as not exported); QuestDB memory for the sort is Unknown | **Unknown, to be measured on the first live run (Mon 16 Nov)**. *(⚠ CHANGED 2026-11-15: the ordered export is now 10-minute `ts` slices of an hour (1 hour of a day), each its own request with its own 600 s timeout, the header written once, the same bytes as the single query (`partition_archive::sliced_export`, stub-tested for byte identity). The 600 s limit is now per slice (about a sixth of the hour's rows each), and a whole partition's export stops at 1,800 s. Whether one slice of that hour finishes in 600 s, and QuestDB's memory for it, are still Unknown until the first live run.)* |
| **Disk-pressure archiving during the session** (2026-11-14 review): inside 08:30 to 15:40 IST the archiver never sorts, so a pressure pass that moves an hour whose ordered export object already sits at the canonical key writes a full content-addressed second copy of it (counted on `tv_partition_archive_export_unordered_in_session_total`) | once the export has run about 15 days, every hour moved under pressure during the session is a full second copy (100% of the bytes moved in session that day) | **Open owner decision, NOT accepted by any quote** (third review, 2026-11-14: this row said "accepted trade") *(⚠ CHANGED 2026-11-16: ACCEPTED by the owner, Quote 62 in `daily-universe-scope-expansion-2026-05-27.md`: "Ok whatever is recommended do it dude okay?", option (1). A weekly read-only check reports the month's `.sha-` copy size; past 20 GB in a month the owner is asked again. The schema/QuestDB-change row below stays open.)*; Unknown size, read the counter. Outside pressure a failed ordered export now keeps the partition, and a failed HeadObject no longer causes a copy. *(⚠ CHANGED 2026-11-15: a pressure pass inside that window now asks one HeadObject per candidate of an export table BEFORE the per-run cap (200), fills the cap with the partitions that have NOTHING at their canonical key, and gives an already-exported one only a slot they left; once one not-yet-exported partition has been dropped in that pass, every further exported one is left for a later pass (this also covers the uncapped passes from 08:30 to 08:45 and before a weekend Muhurat gate). So the copy now happens only when no not-yet-exported candidate of that pass was dropped before it: every candidate was already exported, or the others were held, failed or had their table's WAL behind; still counted on the same counter. That is the case, for example, before any of today's hours is 4 hours old (today's hours are exported only after the close); how often is Assumed, not measured. Cost: one HeadObject per eligible partition of an export table on each such pass (a few hundred with a 15-day backlog; cents a month, Assumed). The owner decision stays open.)* |
| **Schema or QuestDB change** (third review): a column added to an export table, or a QuestDB upgrade that renders a value differently, makes every partition exported and not yet archived (about 15 days of hour tables, 90 days of candles) differ from its export object, so each goes up a second time, kept forever | one-time, up to about 15 days of tick and depth data plus 90 days of candles | **Open owner decision before any such change**; the manifest records each table's CSV header (`columns`) |
| Box held until 18:00 while the session day waits for its soft gates with nothing else moving (the one-hour stall rule no longer releases a due export; never past its 20:45 horizon) | at most about 1.5 hours on such a day | Assumed, about $0.30 on that day |
| **Box kept up after the close while the export runs** | **15 to 45 minutes a trading day at the r8g.large rate (the export waits for the hourly 15:15 candle, sealed about 16:19, so it runs about 16:20 to 16:45; the box stops after it, past 16:30)** | **Assumed, to be measured; this is the real added cost (about $0.05 to $0.15 a trading day, Assumed from the ~$0.19 per held hour figure)** |
| Brutex downloads to the Mac | about $0.11/GB beyond the 100 GB a month free transfer; Glacier IR reads of `raw-frames/` older than 30 days about $0.03/GB more | Assumed; the one line Brutex's own use can move |

December's $62 line (Quote 54) is unchanged.

## OPERATOR RULING 2026-11-14 — November 2026 only: stop at $140 so the box keeps running; December onward stays $62 with GST (Quote 59)

Owner, 2026-11-14: "dont sto pthis month dude let it run but by the srticter law stick to 5500 inr from decoemebr onwards with the strict estiamtion strict law taht to oafetr atx charegs dude okay?", then tapped "$140 (Recommended)" on the card "November: AWS has spent $60.83 so far and forecasts $126, so the current $90 stop would shut the server late this month." Full record and REJECT list: `daily-universe-scope-expansion-2026-05-27.md` §0 Quote 59.

| | Before (Quote 52) | After (Quote 59) |
|---|---|---|
| November 2026 (`NOVEMBER_2026_KILL_USD`, code clamp + native `limit_amount`) | $90 | **$140**, November 2026 (UTC month) only |
| From 1 December 2026 | $62, GST included (Quote 54) | **unchanged: $62 from 1 December**, GST included (about ₹5,500); native `limit_amount` "140" -> "62" on or after 1 December |

## OPERATOR RULING 2026-11-11 (later) — from 1 December 2026 the stop line is $62, GST included (Quote 54)

Owner, 2026-11-11, asked on a decision card "From December, should the AWS bill be hard-capped at ₹5,000 a month?", chose "Cap ₹5,500": "Stop line $62 (about ₹5,500 with GST). A bit of headroom above the expected bill, still close to ₹5,000." Full record and REJECT list: `daily-universe-scope-expansion-2026-05-27.md` §0 Quote 54. It supersedes Quote 53's "keep the $75 stop" row only; Quote 53's other rows (alarms, shipped metrics, dashboard, raw-frame storage class) stand.

| | Before (Quotes 37 and 52) | After (Quote 54) |
|---|---|---|
| `STANDING_BUDGET_KILL_USD` (code clamp) | $75 from 1 December | **$62 from 1 December 2026**, GST included (the live budget counts tax, Quote 36) |
| November 2026 (`NOVEMBER_2026_KILL_USD`, code clamp + native `limit_amount`) | $90 | **$90** (unchanged) |
| October 2026 | $185 | $185 (unchanged, history) |
| Native `limit_amount` (budget.tf) | "90" now, "75" on or after 1 December | "90" now, **"62"** in a follow-up on or after 1 December, never before; `budget_ceiling_lockstep_guard.rs` fails the build from 1 December unless it reads exactly 62 |
| Expected bill | ~$56 a month with tax (Quote 53 estimate, Assumed) | unchanged; ₹5,000 is that estimate, not a guarantee. The hard maximum is the $62 stop |

## OPERATOR RULING 2026-11-11 — November 2026 only: stop at $90; the owner deletes the leftover disks

Owner, 2026-11-11: tapped "Raise Nov to $90 only (Recommended)" and "Delete all (Recommended)" after a one-off Cost Explorer read showed 1–11 Nov at $46.11, of which about $21 (tax included) was two volumes attached to nothing (the 600 GB old root left from Quote 47 and a 30 GB May root) plus two old snapshots. Full record and REJECT list: `daily-universe-scope-expansion-2026-05-27.md` §0 Quote 52.

| | Before (Quote 37) | After (Quote 52) |
|---|---|---|
| November 2026 line (`NOVEMBER_2026_KILL_USD`, code clamp + native `limit_amount`) | $75 | **$90**, November 2026 (UTC month) only |
| `STANDING_BUDGET_KILL_USD` | $75 from 1 November | **$75 from 1 December 2026** onward (code clamp by itself; native `limit_amount` back to "75" in a follow-up on or after 1 December; `budget_ceiling_lockstep_guard.rs` fails the build from 1 December while it still reads 90) *(⚠ SUPERSEDED the same day by Quote 54 above: the standing line is $62 from 1 December, and the native `limit_amount` moves to "62", not "75".)* |
| Leftover volumes and snapshots | billed | deleted by the owner in the console; no repository role gets a volume or snapshot delete permission |

## OPERATOR RULING 2026-10-28 — October 2026 only: stop at $185 (supersedes "October 2026 stays capped at $170" below)

Owner, 2026-10-28: tapped "Raise Oct to $185 (Recommended)" after the Budgets API read $157.18 spent and $175.88 forecast against $170. Full record and REJECT list: `daily-universe-scope-expansion-2026-05-27.md` §0 Quote 45.

| | Before (Quote 37) | After (Quote 45) |
|---|---|---|
| October 2026 line (`OCTOBER_2026_KILL_USD`, four lockstep sites) | $170 | **$185**, October 2026 only |
| `STANDING_BUDGET_KILL_USD` | $75 from 1 November | **$75 from 1 November** (unchanged) *(⚠ superseded: $90 for November 2026 by Quote 52, $62 from 1 December 2026 by Quote 54)* |

## COST NOTE 2026-11-11 — Quote 53: fewer alarms, fewer shipped metrics, no CloudWatch dashboard, raw frames to Glacier Instant Retrieval ($75 stop unchanged)

Owner, 2026-11-11: ticked "Cut alarms 93 → ~30 (Recommended)", "Trim CloudWatch metrics (Recommended)", "Cheaper S3 class for old raw frames (Recommended)" and "Delete the CloudWatch dashboard"; kept the $75 stop. Full record and REJECT list: `daily-universe-scope-expansion-2026-05-27.md` §0 Quote 53. Per-alarm rows and the estimate: `docs/audits/2026-11-alarm-review.md`.

| | Before | After |
|---|---|---|
| CloudWatch alarms (prod) | 119 | 82 (the KEPT list in Quote 53 does not allow ~30) |
| EMF names shipped | 109 + 1 class series | 46 |
| CWAgent host metrics | disk, memory, CPU | disk |
| CloudWatch dashboard | 1 (the "dashboard kept" of Quote 37) | 0 |
| `raw-frames/` after 30 days | Deep Archive | Glacier Instant Retrieval |

Estimate (Assumed, never measured): about $11–14 a month less before tax. **Risk:** Glacier Instant Retrieval costs more per GB than the Deep Archive class it replaces for `raw-frames/` (about $0.50 a month more per month of raw frames kept, Assumed); it buys reads at once instead of a 12-hour restore. Read the December bill.

## OPERATOR RULING 2026-10-21 (latest) — stop at $75, GST included, from 1 November (supersedes the $85 and $100 lines below)

Owner, 2026-10-21 (verbatim, typos preserved): "so that the max alogn with 18 percnetage gst also it shdou lneve revr cross maximised price of 75 dudde okay?". Full record and REJECT list: `daily-universe-scope-expansion-2026-05-27.md` §0 Quote 37 (also: free Budgets API lookups, alarm squeeze, dashboard kept, 16:30 IST stop).

| | Before (Quote 36) | After (Quote 37) |
|---|---|---|
| `STANDING_BUDGET_KILL_USD` (the guard Lambda's line, in code) | $85 from 1 November | **$75 from 1 November 2026**, GST included; October 2026 stays capped at $170 *(⚠ superseded: $90 for November 2026 by Quote 52, $62 from 1 December 2026 by Quote 54)* |
| Four lockstep sites (terraform `limit_amount` = native 100% stop) | $170 until 1 November, then $85 | $170 until 1 November, then **$75** (a follow-up change on or after that date) |

## OPERATOR RULING 2026-10-21 (later) — stop at $85 from 1 November (supersedes the $100 line below)

Owner, 2026-10-21 (verbatim, typos preserved): "okay set it with maximum 85 udde but why it even crosses mroe than 85 dude thats my question dude okay?". Full record and REJECT list: `daily-universe-scope-expansion-2026-05-27.md` §0 Quote 36.

| | Before (Quote 33) | After (Quote 36) |
|---|---|---|
| `STANDING_BUDGET_KILL_USD` (the guard Lambda's line, in code) | $100 from 1 November | **$85 from 1 November 2026**; October 2026 stays capped at $170 |
| Four lockstep sites (terraform `limit_amount` = native 100% stop) | $170 until 1 November, then $100 | $170 until 1 November, then **$85** (a follow-up change on or after that date) |

Measured live the same evening: the budget `tv-prod-monthly-budget-v2` has `IncludeTax = true`, so the line is the bill paid, 18% GST included (the "pre-GST" wording in the older notes below and in `budget.tf` is stale). October: $120.31 spent on 1–21 Oct, AWS forecast $175.68 against the $170 line.

## OPERATOR RULING 2026-10-21 — stop at $100 from 1 November; disk speed 500 → 125 MiB/s tonight

Owner, 2026-10-21 (verbatim, typos preserved): "Do everything now dude not Saturday brro do it now okay?", then the decision cards "Cut tonight anyway" (disk speed) and, after a correction that a $100 line in October would stop the box at once ($119.20 spent by 20 Oct), "$100 from 1 November (Recommended)". Full record and REJECT list: `daily-universe-scope-expansion-2026-05-27.md` §0 Quote 33.

| | Before | After |
|---|---|---|
| `STANDING_BUDGET_KILL_USD` (the line the hard-stop guard applies in code) | $170 | **$100 from 1 November 2026**; October 2026 stays capped at $170 (`OCTOBER_2026_KILL_USD`) |
| Four lockstep sites (terraform `limit_amount` = native 100% stop) | $170 | $170 until 1 November; lowering `limit_amount` to $100 is a follow-up change on or after that date |
| Disk throughput (live `vol-0c6ab6e593e39d8c8`) | 500 MiB/s | **125 MiB/s**, applied 2026-10-21 17:04 IST by `grow-ebs-volume.yml` run 7; size 600 GB and IOPS 3,000 unchanged |

Honest limits: until the terraform line follows, November's native AWS stop is still at $170 and the $100 stop is the guard Lambda's alone. Depth stays on until the depth-off PR merges, and on 13 Oct the disk was measured at ~149 MiB/s for most of a session, so the 125 MiB/s cap can slow the feed until then.

Owner, 2026-10-13 (verbatim, typos preserved): "bro nto for claude dude im talkign about aws per month shdou leb inr 15 dude okay?", then two decision cards: "Stop at ₹15,000 + trim (Recommended)" and, after a correction naming the 90% early stop, "Stop at ₹15k + cut unused disk (Recommended)". Full record, measurements and REJECT list: `daily-universe-scope-expansion-2026-05-27.md` §0 Quote 30.

| | Before | After |
|---|---|---|
| Four lockstep sites + `STANDING_BUDGET_KILL_USD` | $150 | **$170** (≈₹15,000 at an Assumed ~₹88/USD) |
| Native `STOP_EC2_INSTANCES` actions | at 90% ($135) and 100% ($150) | **one, at 100% ($170)** |
| Disk IOPS | 6,000 | **3,000** (free baseline); throughput stays 500 MiB/s |
| October projection | ~$173–175, stopped ~23 Oct | ~$165 (Assumed), no stop |

Measured 13 Oct: IOPS ~1,000 average after 10:00 IST (peak 3,658 during start-up); the instance's EBS burst balance was 0% from about 10:00 IST and the disk was held at ~149 MiB/s for the rest of the session. Alarm trim was measured at ~$0.40/mo of truly unused alarms and is not taken here.

Honest limit: a stop does not stop the bill. The volume, alarms and IP keep billing (~$3.5/day), so a month that trips the $170 stop ends a little above it.

## OPERATOR RULING 2026-09-23 — September kill-ceiling $150 → $225; October clamped back to $150

Operator, 2026-09-23 (verbatim, typos preserved):

> "see as of now for this month alone accept this billing but from next mponth onwards try to keep it within 150 usd and monitor track cpature evruthign entirley dude okay?"

Full record, measured position and lever table: `daily-universe-scope-expansion-2026-05-27.md` §0 Quote 23.

| | Value |
|---|---|
| September actual / forecast (2026-09-23) | $141.36 / $188.45 |
| Four lockstep sites for September | **$225** (native 90% line $202.50) |
| Standing cap from October | **$150** — enforced in `hard_stop_guard::effective_budget_kill_usd` (UTC billing month), and the four sites revert to $150 by a scheduled 1-Oct PR |
| October projection at today's config | ~$150 pre-tax, ~$175–180 with tax — **over $150 unless an operator lever is taken** |

Honest limit: until the 1-Oct revert PR merges, the native budget notifications and actions sit at percentages of $225. The code clamp is what holds October at $150 in the meantime.

2026-10-01 (audit PR30b): the revert. All four sites read $150; the native 90% action line is $135.00 again.

## OPERATOR RULING 2026-08-19 — kill-ceiling RAISED $100 → $130 (gp3 IOPS 3000→6000 + throughput 125→500)

**The verbatim operator demand (2026-08-19 — typed directly in-session, preserve EXACTLY, typos included):**
> "sow hatevr is eneded raise the ceiling dude okay? just raise whatevr yous aid and reocmemnded raise it accoridnly diue okay?"

Full record + the tick-loss reasoning behind the disk raise: `daily-universe-scope-expansion-2026-05-27.md` §0 **Quote 17**.

**What this authorizes:** the root gp3 volume's **IOPS 3000 → 6000** and **throughput 125 → 500 MiB/s**, and the kill-ceiling **$100 → $130**. Nothing else — instance stays r8g.xlarge, AZ stays un-pinned, schedule stays 08:30–17:30 IST, size stays 200 GB (Quote 16).

**Honest cost.** gp3 charges $0.005 per provisioned IOPS above the free 3,000 baseline and $0.040 per provisioned MiB/s above the free 125: (6000−3000) × $0.005 = **$15.00** + (500−125) × $0.040 = **$15.00** = **$30.00/mo** (~₹3,043 incl GST). That is **higher than the ~$20 the recommendation quoted the operator**, because that figure predated the per-unit split — recorded rather than quietly absorbed. The envelope moves ~₹6,739–8,297 → **~₹9,782–11,340/mo**; the sub-₹1,000 target is now breached ~10× (was ~7×), knowingly, and the downward ratchet ladder stays PAUSED.

**Why $130 (the AUTOMATIC actions fire at 90%/100% of the limit):**

| Ceiling | 90% action line | vs the new $112.72 bill high estimate | Verdict |
|---|---|---|---|
| $100 (previous) | $90.00 | ❌ **below the bill** — `STOP_EC2_INSTANCES` mid-session | the 2026-07-31 failure mode |
| **$130** | **$117.00** | ✅ clears by **$4.28** | **chosen** |

**The margin is THINNER than the one this change was called in to fix** ($4.28 vs the $7.28 that triggered it), and that is stated plainly: the next cost increase of any size must raise this ceiling in the same change — there is no longer room to defer it.

**4-WAY LOCKSTEP** (the header of `crates/aws-lambdas/tests/budget_ceiling_lockstep_guard.rs` is authoritative): `budget.tf limit_amount` · `budget-guards.tf BUDGET_KILL_USD` · `budget_digest.rs BUDGET_USD` · `hard_stop_guard.rs DEFAULT_BUDGET_KILL_USD` (the env-missing fallback, which must never sit BELOW the real ceiling — the defect the $35 → $100 raise created and this raise must not recreate).

**⚠ STILL UNRESOLVED, and NOT fixed by this raise:** the 2026-07-31 ruling recorded BOTH `STOP_EC2_INSTANCES` actions in `EXECUTION_FAILURE`, and no session since has been able to re-check them (`budgets:DescribeBudgetActionsForBudget` → `AccessDeniedException` for `user/claude-code-agent`). Raising a ceiling does not repair a broken action. If they are still failing, the kill switch does not fire at all — safer short-term, worse long-term. Needs an identity with budgets read access.

## OPERATOR RULING 2026-08-08 — kill-ceiling RAISED $35 → $100 (r8g.xlarge + multi-AZ; TARGET formally BREACHED)

**The verbatim operator demands (2026-08-08 — typed directly in-session, preserve EXACTLY, typos included):**
> "then can we go ahead with r8g x large dude"
>
> "yes dude go ahead but before that provide em tje rpecise detaield lsited plan dude okay?"
>
> "yes raise the ceilign ddue and make it as entirely acceptabel to oru newer requeirmeent dude okau?"

**What this authorizes:** instance **t4g.large → r8g.xlarge** (Graviton4, 4 vCPU / 32 GiB), the **single-AZ subnet pin REMOVED** (subnets in ap-south-1a/b/c, zone by `var.availability_zone`), EBS fresh-provision **20 → 100 GB**, and the kill-ceiling **$35 → $100**. Full record + derivation: `daily-universe-scope-expansion-2026-05-27.md` §0 Quote 13 + §7 "Bill 2026-08-08".

**The requirement it serves:** current-day **13 timeframes** (1s/5s/10s/15s/30s + 1m/2m/3m/5m/15m/30m/60m + 1d) **plus raw-tick retention** at a target ~25,000 instruments.

**Why the AZ un-pin is the load-bearing half:** the 2026-08-07 t4g.large flip (the ruling below) was itself REFUSED by AWS with `InsufficientInstanceCapacity` (workflow run 31148235540) and rolled back — proving the constraint was the ZONE, not the instance size. `describe-instance-type-offerings` (live 2026-08-08) shows all 7 candidate types offered in all 3 AZs. CPU evidence: Aug 5 = 0h, Aug 7 = 0h, Aug 8 = 0h.

**Why $100 (the actions fire at 90%/100% of the limit):**

| Ceiling | 90% line | vs bill high estimate $73.60 | Verdict |
|---|---|---|---|
| $35 | $31.50 | ❌ far below | stops the box mid-session |
| $80 | $72.00 | ❌ below | trips almost immediately |
| **$100** | **$90.00** | ✅ clears with margin | **chosen** |
| $250 | $225.00 | ✅ | rubber stamp, not a guard |

**Bill: ~₹5,824–₹7,382/mo incl GST** (r8g.xlarge · 100 GB · ~210 hrs · EIP kept). EC2 rate DERIVED from the recorded r8g.large bill ($0.083/hr → $0.166/hr xlarge; AWS list may reach ~$0.24/hr, hence the range) — the method reproduces the t4g.medium ₹1,289 figure exactly.

**The sub-₹1,000/month TARGET is formally BREACHED by ~6× and knowingly accepted.** It stands as a target; the downward ratchet ladder stays PAUSED. Recorded plainly rather than quietly dropped.

**4-way lockstep applied (was 3-way + one drifted site):** `budget.tf limit_amount "100"` + `budget-guards.tf BUDGET_KILL_USD "100"` + `budget_digest.rs BUDGET_USD = 100.0` + **`hard_stop_guard.rs DEFAULT_BUDGET_KILL_USD = 100.0`**.

That fourth site was a **real defect this raise created**, not a tidy-up. It had sat at 55.0 across the $55 → $25 → $35 steps, tolerated as a flagged follow-up because 55 was ABOVE the live ceiling — a missing env var killed LATER than the real line, the harmless direction. Raising the ceiling to $100 **silently inverted that**: 55 became BELOW both the ceiling and the expected ~$73.60 bill, so a missing or fat-fingered `BUDGET_KILL_USD` would have stopped the prod box mid-session at $55 every month, while the documented safety argument still read "kills later, never earlier". Fixed in the same change, and the comments-only "KEEP IN SYNC" is now a build-failing ratchet: `crates/aws-lambdas/tests/budget_ceiling_lockstep_guard.rs` (4 tests — all-four-agree, fallback-never-below-ceiling, ceiling-brackets-the-bill, rule-files-record-it).

**FLAGGED, UNRESOLVED (Rule 11, no false-OK):** the 2026-07-31 ruling below recorded BOTH `STOP_EC2_INSTANCES` actions stuck in `EXECUTION_FAILURE`. The 2026-08-08 executing session could NOT verify their current state — `describe-budget-actions-for-budget` returned **AccessDenied** on the agent credentials. **Raising a ceiling does not repair a broken action: the kill switch may still not fire at all.** This needs its own live check with budget-action read access before the safety net can be claimed to work. Live budget read that DID succeed (2026-08-08): `tv-prod-monthly-budget-v2` limit $35, actual $3.78, forecast $15.79 — actual is low only because the box has barely run.

---

## OPERATOR RULING 2026-07-31 — kill-ceiling RAISED $25 → $35 (breach incident; ladder paused, TARGET unchanged)

**The verbatim operator demands (2026-07-31 — typed directly in-session, preserve EXACTLY, typos included):**
> "Raise the limit bro olay?"
>
> "Go ahead with recomemdnaetion bro okay?"
>
> "nommanaul inptu full yauotmated mtoehrfucekr okay?"

**The incident (live AWS evidence, read 2026-07-31 ~08:00 IST, acct `208384284948`):**

| Fact | Value |
|---|---|
| Budget | `tv-prod-monthly-budget-v2` |
| LIMIT | $25.00 |
| ACTUAL | **$27.47 = 109.9% — BREACHED** |
| FORECAST | $28.72 |
| Actions armed | **2** — `RUN_SSM_DOCUMENTS` / `STOP_EC2_INSTANCES` on `i-0b956d0209231a48b`, `ApprovalModel=AUTOMATIC`, thresholds **90%** and **100%** |
| Action status | **both `EXECUTION_FAILURE`** — repeatedly attempting to auto-stop the prod box mid-session while failing to complete |

Effect: continuous budget alerts + an unreliable prod box during trading hours. EventBridge rules were verified **all 17 ENABLED** (incl. `tv-prod-daily-start` `cron(0 3 ? * MON-FRI *)` = 08:30 IST and `tv-prod-daily-stop` `cron(0 11 ? * MON-FRI *)` = 16:30 IST) — the killswitch had **not** disabled the start cron, so the ceiling was the sole blocker.

**Why $35 (arithmetic — the actions fire at 90%/100% of the NEW limit):**

| New limit | 90% line | vs ACTUAL $27.47 | vs FORECAST $28.72 | Verdict |
|---|---|---|---|---|
| $30 | $27.00 | ❌ already below actual | ❌ | re-trips immediately |
| $32 | $28.80 | ✅ | ⚠️ 90% | tight |
| **$35** | **$31.50** | ✅ | ✅ (82%) | **chosen** |

**Status of the 2026-07-19 ruling:** the **< ₹1,000/mo TARGET stands unchanged** and the lever table below remains the plan of record. Only the **kill CEILING** is raised; the downward ratchet ladder ($25 → $18 → $13 → $10) is **PAUSED, not cancelled** — it resumes once the standing waste below is cut.

**Standing waste NOT addressed by this raise (~$8.31/mo, Cost Explorer, 2026-07-31):**

| Line | $/mo | Action |
|---|---|---|
| AWS Cost Explorer API | **2.38** | 238 calls @ $0.01 — something polls the bill; find + stop the caller |
| VPC / Elastic IP | **3.55** | release already approved (2026-07-19 SECOND ruling, bundled with the recreate) |
| CloudWatch alarms | **3.27** | trim menu below |
| Secrets Manager | **0.38** | repo standard is free-tier SSM Parameter Store — delete stale secrets |

Cutting those lands **~$19.43/mo — back under even the OLD $25 ceiling**, which is the precondition for resuming the ladder.

**3-way lockstep applied in this PR:** `budget.tf limit_amount "35"` + `budget-guards.tf BUDGET_KILL_USD "35"` + `budget_digest.rs BUDGET_USD = 35.0` (+ its two pinned render tests). `hard_stop_guard.rs DEFAULT_BUDGET_KILL_USD = 55.0` remains the env-missing FALLBACK only (the env var is always injected; fail direction = kills later, never earlier) — aligning it stays a flagged follow-up.

---

## OPERATOR RULING 2026-07-19 — sub-₹1,000/month hard budget target (30 GB accepted; grow CANCELLED)

**The verbatim operator demand (2026-07-19 — preserve EXACTLY, typos included):**

> "just 30 gn enough and onl yt4g medium as of now espeicall yentirkey it hsodul be kless than 1k per month dude oikay?"

**Meaning (recorded with the ruling):**
(a) the **30 GB root volume is formally ACCEPTED** — the 2026-07-13
approved-but-never-applied 30→50 GB grow is **CANCELLED** (the COST NOTE
2026-07-13 below and its 2026-07-19 correction are resolved by this ruling;
the 82%-disk-pressure class is now handled by code retention + S3 archival
on the accepted 30 GB, and any future grow needs a fresh dated quote);
(b) **t4g.medium stays locked as-of-now** (re-affirms the 2026-07-15
Quote 8 lock — no instance change);
(c) **NEW HARD BUDGET TARGET: total AWS bill < ₹1,000/month incl GST.**

### The itemized path to < ₹1,000 (evidence-backed arithmetic)

Recorded bases (daily-universe §7, 2026-07-19-corrected — Verified arithmetic):

- 270-hr ceiling basis: $12.85 → ₹1,092 → ×1.18 GST ≈ **₹1,289/mo**
- ~176-hr auto-schedule basis: EC2 $3.94 + EIP $3.60 + EBS-30GB $2.74 +
  S3 $0.18 + SMS $0.28 = **$10.74** → ₹913 → ×1.18 ≈ **₹1,077/mo**
- PLUS the un-itemised add-ons the §7 honest envelope already admits:
  the dated COST-NOTE alarm spend, recorded **~$2.7/mo ≈ ₹271/mo incl GST**
  (that recorded figure PREDATES the 2026-07-15→18 retirement notes below,
  ≈ −$2.5 in total — 0.50+0.10+0.70+0.10+0.40+0.70; with the 2026-07-14
  PR-C3 −$0.40 already netted inside the ~$2.7 record — so the LIVE number
  is likely materially lower — Unknown without Cost Explorer), and the
  2026-07-15 rollback snapshot
  `snap-090ed9c4f3df0ca61` at **~₹125/mo class** (Assumed magnitude —
  EBS snapshots bill on USED blocks at ~$0.05/GB-mo, so the 30 GB root
  bills its ~used-space ≈ $1.0–1.5 pre-GST ≈ ₹100–150 incl GST; a full
  30 GB would be $1.50 ≈ ₹150) until deleted.
- **Honest all-in today: ~₹1,473/mo at ~176 hrs (~₹1,685 at the 270-hr
  ceiling).** The base bill ALONE (₹1,077) already exceeds ₹1,000 — the
  target is NOT met by any amount of add-on trimming alone.

| # | Lever | Δ per month | Status |
|---|---|---|---|
| 1 | Delete rollback snapshot `snap-090ed9c4f3df0ca61` AFTER 2026-07-22 (its ~1-week rollback window ends Mon 2026-07-22) | −~₹125 (Assumed magnitude) | **SANCTIONED — schedule only, do NOT delete before 2026-07-22.** No auto-delete exists: the operator (or a dated follow-up session after Monday 2026-07-22) runs `aws ec2 delete-snapshot --snapshot-id snap-090ed9c4f3df0ca61` and records a dated note here. |
| 2 | Release the Elastic IP | −$3.60 → −₹306 pre-GST → **−~₹361 incl GST** | ~~**FLAGGED, OPERATOR-GATED — do NOT act.**~~ **2026-07-19 SECOND RULING (same day): release APPROVED for the no-real-orders period — but VERIFIED-UNSAFE-STANDALONE** (live describe evidence, coordinator session, 2026-07-19: the running instance's ENI eni-01fdeec2412f55587 has the ephemeral-public-IP attribute OFF — a launch-time ENI attribute AWS cannot enable post-launch — so releasing today = NO public IPv4 on the next stop/start = no SSM/feeds/deploys; the daily-universe §7 empirical claim CONFIRMED). Execution is therefore **BUNDLED with Lever 5** (the erase-window recreate — a FRESH launch in subnet subnet-00c8d06903d1482ea inherits `MapPublicIpOnLaunch=true` and gets an ephemeral public IP every start). Runbook: `docs/runbooks/eip-release.md` (verify-first order: recreate → prove ephemeral IP → release). Historical context of the old "do NOT act" status retained above via strikethrough — never deleted. |
| 3 | Trim the dated COST-NOTE alarm spend (menu below) | up to −~₹271 (recorded ceiling; live residual likely lower) | **FLAGGED, RULE-FILE-GOVERNED — change nothing here.** Each group landed under its own dated note; each trim needs its own dated retirement note. |
| 4a | SNS → SMS off (the bill table marks it optional) | −$0.28 → **−~₹28 incl GST** | Operator menu item — Telegram + Email fan-out remain (both free-tier). |
| 4b | S3 cold trim | −≤$0.18 → −≤₹18 | Effectively NOT a lever: SEBI 5y retention rules the archive; the line only grows. No real finding beyond the recorded $0.18. |
| 5 | 20 GB fresh-volume recreate (pre-staged 2026-07-15 executor decision; EBS $2.74 → $1.82) | −$0.92 → **−~₹92 incl GST** | **OPERATOR-GATED** (terminate-and-recreate in the erase window). NOTE: this ruling accepts **30 GB** as the live size; the 20 GB pre-stage remains a separate, un-quoted executor option — going below 30 needs its own operator go. **2026-07-19 SECOND RULING: the recreate is now the DELIVERY VEHICLE for Lever 2** — a fresh launch is the ONLY way this box gets ephemeral public IPs (the live ENI's launch-time attribute is off, verified 2026-07-19), so the EIP release and the 20 GB volume land together in ONE erase window (−₹361 − ₹92 in one action; runbook `docs/runbooks/eip-release.md`). |

**Lever-3 menu — the dated alarm groups (from the COST NOTES in this file):**

| Dated group | Recorded add | Trim caveat |
|---|---|---|
| Silent-feed hardening 2026-07-06 | +$1.50 (~₹150) | Several members ALREADY retired by the 2026-07-15/17 sweeps (dhan-lag alarm + 2 series, boundary-catchup-storm-dhan + 2 series) — the live residual of this group is far below $1.50. |
| Scoreboard PR-C 2026-07-11 | +$0.40 (~₹40) | Groww-lag alarm + series ALREADY retired (2026-07-15 Trap-A + 2026-07-17 dashboard tidy) — largely gone. |
| REST-audit gaps 2026-07-14 | +$0.60 (~₹60) | These page the ONLY remaining market-data pulls (spot-1m/chain legs + Telegram-drop) — trimming them blinds the REST legs. Not recommended. |
| Order-side cluster C 2026-07-14 | +$0.60 now (+$1.20 at Phase-1) (~₹60) | Order-path pagers (paper mode today). |
| Already-recorded retirements 2026-07-14→18 | −$0.40 −$0.50 −$0.10 −$0.70 −$0.10 −$0.40 −$0.70 ≈ **−$2.9** | Landed; they are why the live alarm spend is likely well under the recorded ~$2.7. |

**Which combinations reach < ₹1,000 (at the honest ~176-hr basis, all-in ~₹1,473):**

- Lever 1 alone: ~₹1,348 — **does NOT meet the target.**
- Lever 1 + full Lever 3 + 4a + 4b: 1,348 − 271 − 28 − 18 = **~₹1,031 — still misses** (and full Lever 3 is partly already spent by prior retirements).
- **Lever 1 + Lever 2 (EIP release): 1,348 − 361 = ~₹987 ✓** — meets the target while KEEPING all alarms + SMS.
- **Lever 1 + full Lever 3 + 4a + 4b + Lever 5 (20 GB recreate): 1,031 − 92 = ~₹939 ✓** — meets the target WITHOUT touching the EIP.
- At the 270-hr ceiling basis even Lever 1+2 misses (~₹1,199); every lever combined lands ~₹790 — but 270 hrs is the operator-set ceiling, not the auto-schedule actual; re-basing the recorded bill to ~176 hrs would itself need a §7 dated note.

**NO FALSE-OK — stated plainly:** the base bill (₹1,077 at ~176 hrs) exceeds
₹1,000 on its own, so **< ₹1,000/month is UNREACHABLE without at least one
operator-gated lever** (EIP release OR the 20-GB recreate combined with the
full alarm trim + SMS off). The sanctioned Lever 1 (snapshot deletion after
2026-07-22) is necessary in every combination but sufficient in none.
Operator decision list: (i) EIP release yes/no; (ii) which Lever-3 alarm
groups to retire; (iii) SMS off yes/no; (iv) 20 GB recreate go/no-go.

**Live Cost Explorer:** NOT consulted — the sandbox has no valid AWS
credentials (verified 2026-07-18: `UnrecognizedClientException`); the live
per-service split is the operator's daily budget digest / Cost Explorer
console. All ₹ figures above are the recorded list-rate arithmetic.

### OPERATOR RULING 2026-07-19 (SECOND, same day) — EIP release APPROVED for the no-real-orders period (verify-first, bundled with the recreate)

**The verbatim operator demand (2026-07-19 — preserve EXACTLY, typos included):**

> "until or unless we flip the real orders static ip is not needed due okay?"

**Meaning:** the Elastic IP is NOT needed until real orders flip on — its
release is APPROVED for the no-real-orders period, with the operator's
explicit safety order: **VERIFY outbound-without-EIP FIRST, release SECOND.**
This is the dated quote the Lever-2 row's old status ("requires its own dated
quote editing §7 first") demanded — daily-universe §7 carries the twin note
(Quote 10) in the same PR.

**Live verification verdict (live describe evidence, coordinator session,
2026-07-19 — supersedes tree-side prediction):**

| Fact | Evidence |
|---|---|
| Subnet IS auto-assign | `subnet-00c8d06903d1482ea` has `MapPublicIpOnLaunch=true` + explicit `0.0.0.0/0 → igw-00469f8a48d456a9c` route (genuinely public, no NAT) — matches `main.tf` lines 74–106 |
| BUT the LIVE ENI cannot use it | ephemeral-public-IP assignment is a LAUNCH-TIME ENI attribute; `eni-01fdeec2412f55587` (eth0 of `i-0b956d0209231a48b`, launched 2026-05-24 BEFORE the subnet flag landed ~2026-05-29) will NOT get a fresh ephemeral IP after EIP release, on stop/start or otherwise — AWS cannot enable the attribute post-launch |
| Current public IP | the EIP itself: `13.234.145.177` (`eipalloc-01d43d4debab9217b`, the account's ONLY EIP) |
| Verdict | **EIP release is NOT safe standalone** — releasing today bricks the box (no public IPv4 → no SSM, no REST pulls, no deploys). The 2026-05-31 `variables.tf` observation + daily-universe §7's "no public IP after stop/modify/start" claim are CONFIRMED live. |

**The sanctioned path (honors the verify-first order):** BUNDLE the release
with the erase-window instance RECREATE (Lever 5) — a fresh launch inherits
the subnet's auto-assign and gets an ephemeral public IP every start; only
the Dhan ORDER whitelist needs IP stability, and that is not needed until
live trading (the boot IP-verification code retired with the Dhan lane,
PR-C2 2026-07-13 — `ip_verifier` has zero production callers, Verified by
source scan 2026-07-19, so the app boots cleanly on an ephemeral IP with NO
code change). Full step-by-step: **`docs/runbooks/eip-release.md`**
(recreate → prove the fresh ENI mints an ephemeral IP → merge the
`enable_eip=false` terraform PR, whose path-filtered auto-apply lane
`.github/workflows/terraform-apply.yml` — plan on PR, apply on main push
outside market hours with 3 post-close cron retries — IS the release
mechanism; then `EC2_INSTANCE_ID` secret rotation + post-release checks +
the live-trading re-enable protocol: new EIP + Dhan setIP ≥7 days before
go-live).

**Bill recompute with the bundle sanctioned (all at the honest ~176-hr
all-in ~₹1,473 basis unless noted):**

- **Interim (now → the erase window; no EIP change yet):** Lever 1
  (−₹125) + Lever-3 trims (up to −₹271) + SMS off (−₹28) →
  1,473 − 125 − 271 − 28 = **~₹1,049** (full-trim floor; conservative
  trims that keep the REST-audit + order-side pagers land higher). Still
  over ₹1,000 — the interim does NOT meet the target; the window does.
- **Post-window (bundled L2 + L5 land):** 1,049 − 361 − 92 = **~₹596**
  (full trims) / 1,473 − 125 − 150 − 28 − 361 − 92 = **~₹717**
  (conservative trims, dead-group-only) — the **~₹600–720/mo class**,
  comfortably under the ₹1,000 target either way.
- **Even at the 270-hr ceiling basis (all-in ~₹1,685):** post-window
  1,685 − 125 − 271 − 28 − 361 − 92 = **~₹808** (full trims) /
  **~₹929** (conservative) — the target is met at BOTH bases once the
  bundle lands. The bundle therefore RESOLVES the "UNREACHABLE without at
  least one operator-gated lever" verdict above: the gated lever pair
  (L2+L5) is now approved and scheduled, pending only the erase-window
  execution + its in-window verification steps.
- The earlier "L1+L2 = ~₹987" line above assumed a standalone EIP release —
  superseded: L2 cannot land standalone (verified-unsafe); every
  target-meeting combination now routes through the bundle.

### Budget-alarm ceiling stepped down $55 → $25 (this PR) with a ratchet ladder to $10

The `budget.tf` `limit_amount` is a **KILL line**, not a mere alarm: 90%/100%
ACTUAL auto-STOP the box (native Budget Actions + the killswitch Lambda, which
also disables the morning start cron). Target arithmetic: ₹1,000 incl GST ÷
1.18 = ₹847 pre-GST ÷ ₹85/$ ≈ **$10/mo** — the eventual ceiling. But July 2026
is a MIXED month (r8g.large until the 2026-07-15 downsize): projected July
EOM ≈ $19–20 pre-GST (Assumed: ~88 r8g auto-hrs ≈ $7.3 + t4g remainder ≈ $1.5
+ EIP $3.60 + EBS $2.74 + alarms ≤$2.7 + S3/SMS $0.46 + snapshot ≈ $1.1), so
$10/$13/$18 NOW would cross the 90% kill line mid-July and stop the box.
Stepped value set in this PR: **$25** (90% line $22.5 stays above the ~$19–20
July projection; a 2.2× cut from $55). Dated ratchet ladder (each step = its
own PR editing `budget.tf limit_amount` + `budget-guards.tf BUDGET_KILL_USD`
+ `crates/aws-lambdas/src/budget_digest.rs BUDGET_USD` in lockstep, with a
dated cost note here):

- **$25 (2026-07-19, this PR)** — safe through the July mixed month.
- **→ $18** from the first full t4g.medium month (Aug 2026) — covers the
  270-hr all-in worst case (~$15.6 post-snapshot-deletion) with headroom.
- **→ $13** once Lever 1 + the chosen Lever-3 trims land (~₹1,300-class actual).
- **→ $10** once an operator-gated lever (EIP release, or recreate + trims)
  brings the actual bill under ₹1,000 (the ruling's line).

Residual (honest): `hard_stop_guard.rs` keeps `DEFAULT_BUDGET_KILL_USD = 55.0`
as its env-missing FALLBACK only — terraform always injects
`BUDGET_KILL_USD = "25"`, so the runtime kill line is $25; aligning the
fallback constant is a flagged follow-up (fail direction: a missing env var
kills later, never earlier).

## 2026-07-20 — capacity-incident emergency upsize + same-day revert (dated record)

On Mon 2026-07-20, 08:30–08:55 IST, the scheduled t4g.medium start of
`i-0b956d0209231a48b` failed with ap-south-1a `InsufficientInstanceCapacity`
across **9 attempts** (the 08:30 auto-start cron, the start-watchdog retries,
and manual starts). Emergency action: `ModifyInstanceAttribute` →
**t4g.large** at 03:26:43Z (08:56:43 IST) restored the start at
**08:59:27 IST** — ~15 minutes before market open. The session ran clean on
t4g.large; the box auto-stopped at 16:30:23 IST per the weekday schedule; the
instance was then **reverted to t4g.medium while stopped** (this record —
same evening, per the playbook below). EIP association
(`eipalloc-01d43d4debab9217b` → `13.234.145.177`) verified intact through
both type flips.

**Cost impact:** ≈ one session-day of the t4g.large-vs-t4g.medium delta
(~$0.20 pre-GST). The 2026-07-19 sub-₹1K posture above STANDS — this was a
bounded one-day emergency, not an instance-lock change; t4g.medium remains
the locked type (2026-07-15 Quote 8, re-affirmed by the 2026-07-19 ruling).

**Playbook (sanctioned rip-cord):** on an `InsufficientInstanceCapacity`
start failure of the locked type, a STOP-STATE type-flip to **t4g.large**
(same Graviton2 family, no AMI/volume/EIP change) is the sanctioned
emergency path to make the market open — then **revert to t4g.medium the
same evening** while the box is stopped, and land a dated record here. This
is a capacity-incident escape hatch only; any PERMANENT type change still
requires the full §7 dated-quote protocol in
`daily-universe-scope-expansion-2026-05-27.md`.

> **Authority:** Parthiban (architect). Non-negotiable.
> **Ground truth:** `docs/architecture/aws-indices-only-locked-architecture.md` §5 (instance lock 2026-05-18) and the 2026-05-20 CloudWatch-only decision below.
> **Scope:** Any file touching AWS deployment, infrastructure, Docker config, or cost-impacting changes.

## COST NOTE 2026-08-12 — PERSIST-side loss counters reach CloudWatch (+~$1.20/mo)

The 2026-08-11 note below instrumented the revived Dhan live lane at the
**socket** and left it blind at the **database**. Four counters on the path
between a received packet and a durable row published nowhere:

| Counter | What a non-zero value means |
|---|---|
| `tv_ticks_dropped_total` | buffered rows were DISCARDED on a flush failure — the largest single tick-loss window in the lane |
| `tv_tick_persist_errors_total` | the ILP client failed to build, connect, or apply DDL |
| `tv_tick_rows_refused_total` | a row was refused before it reached the buffer |
| `tv_ws_frame_spill_write_errors_total` | the capture-at-receipt durable floor failed to write |

The last one had been **deliberately excluded** on the recorded grounds that
"no WS frame producer exists (both live feeds retired 2026-07-13/15)". That
reason stopped holding on 2026-08-09/11 when the lane was revived, and the
exclusion silently survived it. It matters more than the others because
`ws_frame_spill::accept` returns `Spilled` even on a full disk — the writer
thread drains and discards — so this counter is the ONLY signal that the
durable floor has stopped holding.

**Cost:** +4 custom metric series ≈ **+$1.20/mo** (48 → 52 EMF-selected names;
~$14.40 → ~$15.60/mo) against the $100 kill-ceiling whose AUTOMATIC budget
actions fire `STOP_EC2_INSTANCES` at 90% ($90). Headroom unaffected. Added to
BOTH allowlist copies in lockstep (`user-data.sh.tftpl` + the reference
`cloudwatch-agent.json`), count ratchet bumped 48 → 52 with the rationale
in-place.

**NOT claimed:** that these names now PAGE. The allowlist makes the metric
exist in CloudWatch; alarms on top of them, and pre-registering each series at
0 at boot so the first alarm sample is not the outage itself, remain the same
flagged follow-up the 2026-08-11 note recorded. Stated here rather than left to
be discovered from a quiet dashboard.

## COST NOTE 2026-08-11 — Dhan live-lane loss counters reach CloudWatch (+~$2.10/mo)

The Dhan live WebSocket lane was switched ON the same day (operator quote,
`websocket-connection-scope-lock.md` "2026-08-11 — THE DEFAULT IS FLIPPED
ON"). Its **seven** loss counters were emitted by the binary and selected by
neither EMF allowlist, so every way the lane can lose data was counted
in-process and discarded at the agent:

| Counter | What its non-zero value means |
|---|---|
| `tv_dhan_ws_wal_dropped_total` | a frame was never durably captured |
| `tv_dhan_ws_ring_full_total` | the frame ring hit its COUNT bound |
| `tv_dhan_ws_ring_bytes_full_total` | the frame ring hit its BYTE bound (new same day) |
| `tv_dhan_ws_frame_refused_total` | a frame was refused before the ring |
| `tv_dhan_ws_subscribe_failed_total` | an instrument was never subscribed |
| `tv_dhan_feed_seals_dropped_total` | a computed candle was discarded |
| `tv_dhan_feed_seq_refused` | a sequence number could not be represented |

A lane whose drop paths are invisible reports healthy while losing ticks —
the false-OK class rule 11 forbids, and the reason this is a cost worth
paying rather than a nice-to-have.

**Cost:** +7 custom metric series ≈ **+$2.10/mo** (41 → 48 EMF-selected
names; ~$12.30 → ~$14.40/mo at CloudWatch's ~$0.30/custom-metric/month)
against the $100 kill-ceiling whose AUTOMATIC budget actions fire
`STOP_EC2_INSTANCES` at 90% ($90). Headroom is unaffected at this scale.
Added to BOTH allowlist copies (`user-data.sh.tftpl` + the reference
`cloudwatch-agent.json`) in lockstep; the count ratchet
(`cloudwatch_app_alarms_wiring::test_emf_metric_selectors_name_count_is_pinned`)
was bumped 41 → 48 with the rationale in-place, per its own instruction that
a count change be deliberate and dated, never a drive-by.

**NOT claimed:** these names now PAGE. The allowlist makes the metric exist
in CloudWatch; alarms on top of them, and pre-registering each series at 0
at boot so the first alarm sample is not the outage itself (the
first-sample-baseline lesson), are a **flagged follow-up** — stated here
rather than left to be discovered from a quiet dashboard.

**Also flagged, deliberately not taken:** the exclusion ledger in
`user-data.sh.tftpl` still excludes `tv_ws_frame_spill_write_errors_total`
because "no WS frame producer exists since the 2026-07-13/15 live-feed
retirements". The revived lane IS a WS frame producer, so that stated reason
no longer holds. Recorded rather than silently added — adding it is its own
cost decision and would make this note's +7 delta untrue.

## COST NOTE 2026-08-15 — the two unpaged failures that had no second signal (+~$0.20/mo)

Authority: `dhan-rest-only-noise-lock-2026-07-14.md` §2.3a (operator quote same
day). Two additions, chosen because in both cases **no other evidence of the
failure exists anywhere in the system** — not because they were the next names
on a list.

| Added | What it costs | What it watches |
|---|---|---|
| `tv-<env>-dhan-wal-dropped` (metric alarm) | ~$0.10/mo | a frame that never reached the durable floor |
| `errcode-risk-gap-03` (log filter + alarm) | ~$0.10/mo | connected but hearing nothing |

**Why the first one matters more than the alarm that already exists.** The
2026-08-14 family alarmed `tv_ticks_dropped_total` — a loss BETWEEN the
write-ahead log and QuestDB, where the bytes are still on disk. This one is the
loss BEFORE the log: capture-at-receipt did not hold, so nothing was written
anywhere and no replay, backfill or cross-verification can recover it. The pair
that shipped watched the recoverable half of the loss chain and left the
unrecoverable half silent.

**Why the second is a log filter and not a gauge threshold.** The gauges exist
(added 2026-08-12) but a threshold on them needs a baseline nobody has and a
market-hours gate to avoid paging through the legitimately-silent pre-open. The
app already does both — session-gated, edge-latched to one emit per episode — so
the coded error carries the gating for free. The derived metric is sparse and
dimensionless: billed only in hours the code actually fires, near-free at rest.

**Also recorded: one row of the 2026-08-14 family was WRONG and is withdrawn.**
It named `tv_dhan_feed_drain_respawn_total`, which has zero emit sites and is in
no allowlist, because the drain is not respawned at all — if it dies the lane
ends and the up-gauge falls. Building it would have created a filter that can
never match: a permanently-green dead monitor, the `ws-reinject-01` /
`tick-conserve-01` class this repo has already retired twice.

**Still visible-but-unpageable, deliberately:** `subscribe_failed`,
`ring_full`, `ring_bytes_full`, `tick_persist_errors`, `tick_rows_refused`,
`seals_dropped`. Each would add ~$0.10/mo, several are downstream symptoms the
two alarms above would already have fired for, and eleven pagers for one
subsystem trains an operator to ignore all of them. A stopping point on the
record, not an oversight.

## COST NOTE 2026-08-15 — host-sizing gauges (+~$0.60/mo)

The live lane's frame-ring byte budget stopped being a compile-time constant:
it is now derived at boot from the machine's own RAM (2% of `MemTotal`,
clamped to the previous constant as a floor and 2 GiB as a ceiling). That is
what makes "dynamic/scalable" true rather than aspirational — the same binary
sizes itself for a 4 GiB box and a 32 GiB one — but it also means **the answer
to "how big is the buffer?" is no longer readable from the source**.

Two gauges, published as a pair, restore that:

| Gauge | What it answers |
|---|---|
| `tv_host_total_ram_bytes` | what the process measured about its own machine |
| `tv_dhan_feed_ring_max_bytes` | what it decided as a result |

Publishing only the decision would leave a number nobody can check; only the
input would leave the decision invisible. Together, a mis-sized ring — the
fallback firing on an unreadable `/proc/meminfo`, or either clamp binding — is
visible as an arithmetic disagreement between two series, with no shell on the
box. That matters because every failure mode here is silent: a fallback to the
floor on a 32 GiB host is a correctly-running lane with 16× less headroom than
intended, and nothing else would ever say so.

**Cost:** +2 custom metric series ≈ **+$0.60/mo** (65 → 67 EMF-selected names)
against the $100 kill-ceiling whose AUTOMATIC budget actions fire
`STOP_EC2_INSTANCES` at 90% ($90). Added to both allowlist copies in lockstep;
the count ratchet bumped 65 → 67 with its rationale in place.

**NOT claimed:** that these page. They are gauges with no alarm — an alarm on a
capacity *decision* would need a baseline nobody has yet, and the operator
signal for the ring actually filling is `tv_dhan_ws_ring_bytes_full_total`,
which has been EMF-selected since 2026-08-11. Stated here rather than left to
be inferred from a dashboard.

## COST NOTE 2026-08-12 — silence read-out gauges (+~$0.60/mo)

The live lane seeded every subscribed instrument into a `TickGapDetector` and
called `observe()` on it for every tick — and never asked it a single
question. `scan_silence` had **zero production callers**: a fully wired sensor
with no read-out, which reads *greener* than dead code does, because every
part of it looks connected.

The scan now runs on its own 30s timer and publishes two gauges, both added to
the EMF selector:

| Gauge | What a non-zero value means |
|---|---|
| `tv_dhan_feed_instruments_silent` | instruments quiet beyond their OWN learned cadence (sparse ones excluded, §36.4 precedent) |
| `tv_dhan_feed_instruments_never_ticked` | instruments that produced **nothing** since being subscribed |

The second is the one that earns its cost. A subscribe that silently did not
take produces **no other signal at all** — there is no payload to count, no
parse to fail, and no error to log. Absence measured against a seeded key is
the only evidence that exists. Leaving it in a `/metrics` endpoint nothing on
this box scrapes would have repeated exactly the mistake the two notes below
correct.

**Cost:** +2 custom metric series ≈ **+$0.60/mo** (52 → 54 EMF-selected names;
~$15.60 → ~$16.20/mo). Added to both allowlist copies in lockstep; count
ratchet bumped with its rationale in place.

**NOT claimed:** that these now PAGE. They are visible, not pageable — an
alarm needs the market-hours window gate (its `ALARM_NAMES` list arms a named
set), which is its own terraform change. Flagged here rather than left to be
discovered from a quiet dashboard. The `error!` the scan emits (`RISK-GAP-03`,
edge-latched, two consecutive scans, market-hours gated) is log-sink-only.

## COST NOTE 2026-08-12 — WS-SPILL-01 alarm (+~$0.10/mo)

The 2026-08-11 sweep below was scoped to `Severity::Critical`. WS-SPILL-01 is
`High`, so it fell outside — and the result was that WS-SPILL-02 (the spill
channel full at the append instant) got an alarm while WS-SPILL-01 (the disk
refusing the write) did not. That is the wrong half to leave unpaged: a full
or unwritable data volume is the more common failure, and
`WsFrameSpill::append` returns `Spilled` the instant a record enters the
crossbeam channel, so on a bad disk every caller keeps being told the frame
was durably captured while `persist_record_resilient` counts the failure and
returns 0. The capture-at-receipt floor is gone with nothing upstream able to
tell.

**Cost:** +1 errcode log-filter alarm ≈ **+$0.10/mo** (15 → 16 map entries in
`error-code-alarms.tf`). The derived metric is sparse and dimensionless —
billed only in hours the code actually fires — so it is near-free at rest.
Zero new EMF allowlist names (`tv_ws_frame_spill_write_errors_total` was
already added earlier the same day), zero dashboards, zero Lambdas. Well
inside the $100 kill ceiling whose 90% line is $90.

**Not claimed:** that this makes the durable floor self-healing. It does not —
the writer thread deliberately stays alive and retries, and frames that
arrive while the disk is refusing writes are never written retroactively.
`ok_recovery = false` for exactly that reason: a recovering disk is not a
recovered dataset.

## COST NOTE 2026-08-11 — Critical-severity paging-gap sweep (+~$0.40/mo)

A mechanical sweep of all 167 `ErrorCode` variants found **29** at
`Severity::Critical` but only **4** with an `error_code_alerts` entry
(DH-901, AUTH-GAP-04, PROC-01, AGGREGATOR-DROP-01). A Critical that reaches
no human surface is a silent failure by definition — the 2026-07-06
zero-page class, inverted. Added, per `deploy/aws/terraform/error-code-alarms.tf`:

- **+4 errcode log-filter alarms ≈ $0.40/mo (Verified against the terraform
  diff — 11 → 15 map entries, each generating one filter + one alarm via the
  existing `for_each`):** `boot-02` (QuestDB boot-probe deadline — boot
  BLOCKS; also repairs a documented false-OK, since the `wal-suspend-01`
  description told the operator "BOOT-01/02 own that page" while BOOT-02
  owned no page at all), `boot-03` (clock skew — every IST timestamp wrong),
  `oms-gap-06` (dry-run order runtime died; paper book + day P&L silently
  zeroed), `ws-spill-02` (raw WS frame dropped at the capture-at-receipt WAL
  — the raw-frame twin of AGGREGATOR-DROP-01). Their log-derived metrics are
  sparse + dimensionless (billed only in hours a code fires — near-free); no
  `default_value`, so no always-billed series. Zero new EMF allowlist names,
  zero new dashboards, zero new Lambdas.

Total **≈ $0.40/mo pre-GST (~₹40/mo incl. 18% GST at ₹85/$)** — inside the
$100/mo pre-GST budget kill ceiling (2026-08-08 ruling).

**Deliberately NOT added (cost + lock discipline, no false-OK):** 14 Critical
codes have **no `error!` emit site at all** and were NOT alarmed — a filter
with no possible emit site is a dead monitor that reads permanently green
(the ws-reinject-01 / tick-conserve-01 precedent); they are enum-retirement
candidates instead, listed in `observability-architecture.md`. Four more
already reach a human via a typed `NotificationEvent` and are not duplicated
(≈ $0.40/mo avoided). Three are **BLOCKED pending a dated operator quote**:
AUTH-GAP-01 + DATA-805 are Dhan-scoped and
`dhan-rest-only-noise-lock-2026-07-14.md` §3 REJECTs any new Dhan-scoped page
outside its 4-item family without a fresh dated quote in THAT file first;
GROWW-OCO-02 is compiled out by the non-default `groww_orders` cargo feature.
Covering those three would add ≈ $0.30/mo once quoted.

Ratchet: `crates/storage/tests/critical_errcode_alarm_coverage_guard.rs`
(7 assertions + a shrinking allowlist) fails the build if a Critical code
with a real emit site is neither alarmed nor allowlisted.

## COST NOTE 2026-07-17 — dashboard tidy (−~$0.70/mo + 1 free-tier dashboard slot)

The dashboard-tidy PR (cleanup wave, Track B) retired the dead Dhan-lag
observability chain and the scoreboard dashboard (Verified against the
terraform diff in this PR; billing magnitudes Assumed at CloudWatch list
rates — active-series-hours were already $0-decaying since the producers
died with the live-WS retirements):

- **−1 alarm ≈ −$0.10/mo (Verified):** dhan-exchange-lag-p99-high
  (silent-feed-alarms.tf S3) — its only publisher
  (`run_dhan_lag_publisher`, feed_lag_monitor.rs) lost its spawn site +
  tick source with the Dhan live-WS lane deletion (PR-C2, 2026-07-13) and
  is deleted in this PR; a permanently-missing-data dead monitor (the
  groww-exchange-lag S4 precedent, 2026-07-15). Window-gate ALARM_NAMES
  trimmed 3 → 2 in lockstep (the same-day stage-3 sweep had already
  retired boundary-catchup-storm-dhan, 4 → 3).
- **−2 EMF allowlist series ≈ −$0.60/mo (names Verified; billing
  Assumed):** tv_dhan_exchange_lag_p99_seconds +
  tv_dhan_lag_samples_excluded_total (cloudwatch-agent.json +
  user-data.sh.tftpl, 17 → 15 names — the same-day stage-3 sweep had
  already removed the 2 dead aggregator names, 19 → 17).
- **−1 CloudWatch dashboard: ₹0 (Verified):** `tv-<env>-scoreboard`
  (dashboard.tf) — its Dhan-vs-Groww lag-trend widgets charted only the
  dead lag gauges; frees dashboard slot #2 of the 3-slot free tier.
- Dead-widget trim on the KEPT `tv-<env>-operator` dashboard (₹0):
  WebSocket-health / spill-dropped / DLQ-ticks widgets removed — their
  metrics have ZERO producers post live-WS retirements; their app-alarms.tf
  alarms are deliberately NOT touched here (flagged follow-up, dated notes
  in dashboard.tf).

Net ≈ **−$0.70/mo pre-GST (~−₹70/mo incl. 18% GST at ₹85/$)** — the real
gain is the freed dashboard slot + ~730 LoC of dead monitoring code.

## COST NOTE 2026-07-18 — tick-conservation retirement (−~$0.10/mo)

The tick-conservation retirement (dead-WS sweep follow-up, this PR) removed
the `tv-<env>-errcode-tick-conserve-01` log-filter alarm (−1 alarm ≈
−$0.10/mo, Verified against the terraform diff): its only emit site
(`crates/app/src/tick_conservation_boot.rs`, the 15:40 IST reconciler's
Leak arm) was deleted with the audit modules — every audit input died with
the dead tick chain in the stage-2 sweep (#1631), so the filter could never
match again (the ws-reinject-01 dead-filter precedent). No
`tv_tick_conservation_*` metric was ever in the EMF allowlist (grep-verified
— zero series delta). The `tick_conservation_audit` QuestDB TABLE is
retained (SEBI 5y). Dated notes in `error-code-alarms.tf` +
`observability-architecture.md`.

## COST NOTE 2026-07-18 — dead live-WS sweep stage 4 (−~$0.40/mo alarms; −4 EMF series)

The stage-4 dead-producer sweep (this PR) retired the 4 dead-tick alarm
chains whose emit sites died with the stage-2 tick-chain deletion
(2026-07-17 — `tick_persistence.rs` ring/spill/DLQ counters + the
`tick_processor.rs` post-close check); billing magnitudes Assumed at
CloudWatch list rates (active-series-hours decay to $0 once producers
stop publishing):

- **−4 alarms ≈ −$0.40/mo (Verified against the terraform diff):**
  `tv-<env>-spill-dropped`, `tv-<env>-dlq-ticks`, `tv-<env>-ticks-dropped`,
  `tv-<env>-late-tick-after-boundary` (app-alarms.tf; all ungated —
  no window-gate edit).
- **−4 EMF selector names ≈ −$1.20/mo at full density (Assumed; already
  $0 in practice — the producers stopped 2026-07-17):**
  `tv_spill_dropped_total`, `tv_dlq_ticks_total`, `tv_ticks_dropped_total`,
  `tv_late_tick_after_boundary_total` removed from both selector copies
  (cloudwatch-agent.json + user-data.sh.tftpl).

The seal-side loss pagers (seal-drop-alarm.tf + the AGGREGATOR-DROP-01
errcode alarm) are UNTOUCHED.

## COST NOTE 2026-07-17 — dead live-WS sweep stage 3 (−~$0.70/mo)

The stage-3 sweep (this PR) deleted the publisher-less 21-TF TICK aggregator
and its main.rs driver tasks — both live feeds are retired, so no tick
publisher exists and the aggregator's metrics lost their last possible
writers. Retired in lockstep (dated notes in `silent-feed-alarms.tf` S2 +
`app-alarms.tf` header + `market-hours-liveness-alarm.tf` +
`dashboard.tf`; billing magnitudes Assumed at CloudWatch list rates —
active-series-hours decay to $0 once producers stop publishing):

- **−1 alarm ≈ −$0.10/mo (Verified against the terraform diff):**
  `boundary_catchup_storm_dhan` (silent-feed-alarms.tf) — its metric
  `tv_boundary_catchup_total` was written only by the deleted aggregator's
  watermark catch-up sealer. Its window-gate ALARM_NAMES entry (gate now
  arms 3 alarms) and its dashboard widget + alarm-strip ARN left in the
  same PR.
- **−2 [host,feed] series ≈ −$0.60/mo (Assumed):** the second EMF
  `metric_declaration` (`^tv_boundary_catchup_total$` under [host,feed])
  deleted from `cloudwatch-agent.json` + `user-data.sh.tftpl`.
- **−2 main-list EMF names ≈ $0 marginal (dormant since PR-C2/stage-2):**
  `tv_aggregator_seals_emitted_total` + `tv_aggregator_close_pct_nonzero_total`
  removed from the host-only selector (17 names remain) — their emit sites
  (seal_routing.rs + the main.rs close-pct proof counter) died with the
  aggregator drivers.

Net ≈ **−$0.70/mo** — the seal-drop pagers (AGGREGATOR-DROP-01 errcode
alarm + `tv-<env>-seal-writer-dropped`, seal-drop-alarm.tf) are UNTOUCHED:
their subject, the storage seal-writer chain, survives with
`rest_candle_fold` as its sole producer.

## COST NOTE 2026-07-17 — dead live-WS sweep stage 1 (−~$0.10/mo)

The stage-1 zero-wiring dead-module sweep (operator directive 2026-07-17
via coordinator) removed the `ws-reinject-01` errcode log-filter alarm
(−1 alarm ≈ −$0.10/mo, Verified against the terraform diff in this PR):
its ONLY emit site (`crates/app/src/wal_reinject.rs`, retained un-consumed
since PR-C2 "pending the Phase C module cleanup") was deleted in that
cleanup, so the filter could never match again (the ws-gap-07 /
feed-stall-01 dead-filter precedent). Dated notes in
`error-code-alarms.tf` + `observability-architecture.md`. No other
alarm/metric/dashboard change in this sweep.

## COST NOTE 2026-07-15 — Groww live-feed retirement (Trap-A lockstep; net reduction)

The Groww live feed (sidecar + bridge + stall watchdog + lag publisher) is
retired (operator 2026-07-15: "remove the whole Groww live feed; keep only
spot 1m and option chain for both brokers; go"). Alarm/metric deltas
(Verified against the terraform diff in this PR; billing magnitudes Assumed
at CloudWatch list rates — active-series-hours decay to $0 once producers
stop publishing):

- **−3 alarms ≈ −$0.30/mo (Verified):** groww-ws-inactive +
  groww-stall-restart-storm (app-alarms.tf) + groww-exchange-lag-p99-high
  (silent-feed-alarms.tf S4).
- **−1 alarm ≈ −$0.10/mo (Verified, same-PR fix round):**
  aggregator-no-seals (app-alarms.tf section 9) — its metric lost its last
  live producer with the bridge deletion (Dhan broadcast publisher-less
  since PR-C2); a permanently-dead monitor the window gate kept arming
  (window-gate ALARM_NAMES trimmed 5 → 4 in the same edit).
- **−1 alarm + its fallback log metric filter ≈ −$0.10/mo + one sparse
  derived series (Verified):** the tv-<env>-feed-stall-restarts counter
  pager (feed-stall-restart-alarm.tf deleted whole).
- **−1 errcode alarm ≈ −$0.10/mo (Verified):** the "feed-stall-01"
  error_code_alerts entry (its ERROR-level emit site died with the stall
  watchdog; observability-architecture.md paging list updated in lockstep).
- **−4 EMF allowlist names ≈ −$1.20/mo at full in-session density (names
  Verified; billing Assumed):** tv_groww_ws_active,
  tv_feed_last_tick_age_seconds, tv_feed_sidecar_stall_restart_total,
  tv_groww_exchange_lag_p99_seconds.
- **+1 EMF name ≈ +$0.30/mo (Assumed):** tv_rest_1m_fire_heartbeat — the
  per-fire liveness gauge replacing the lag gauge **1:1 under the EXISTING
  tv-<env>-market-hours-liveness-missing alarm** (metric_name-only swap;
  0 new alarms; treat_missing_data="breaching" + the 09:20–15:35 IST window
  gate unchanged).

Net ≈ **−$0.50/mo alarms/filters + ≈ −$0.90/mo series (Assumed)** — inside
the $35/mo pre-GST budget alarm ceiling; the real saving is the ~30K-LoC
delete, not dollars. Honest residual (design Assumed sound, not
live-simulated): the heartbeat is deliberately NOT pre-registered at boot —
the first set at the 09:16:01 IST fire is the session-start signal; a day
where BOTH per-minute REST spot legs are disabled/dead pages the liveness
alarm ~09:25 IST — the designed loud outcome (zero in-session capture), not
a false page.

## COST NOTE 2026-07-14 — REST-audit alarm gaps (GAP-01/03/05, +~$0.60/mo)

The 2026-07-14 REST-pipeline adversarial audit
(`docs/audits/2026-07-14-rest-pipeline-adversarial-audit.md`) found the
REST-leg paging chain was app-emitted Telegram ONLY (GAP-01/GAP-03) with no
alarm on Telegram drops themselves (GAP-05). Added:

- **+5 errcode log-filter alarms ≈ $0.50/mo** (`error-code-alarms.tf`):
  `auth-gap-05-remint-failed` (mint-FAILURE arm only — `$.cooldown_skip
  IS FALSE` scoped; excludes the noise-lock H3 non-terminal
  cooldown-skip lines), `spot1m-01-escalation` + `chain-02-escalation`
  (`stage="escalation"` once-per-episode edges only), `chain-01`,
  `chain-04-warmup`. Their log-derived metrics are sparse/dimensionless
  (billed only in hours a code fires — near-free).
- **+1 counter-delta alarm ≈ $0.10/mo** (`telegram-drop-alarm.tf`):
  `tv-<env>-telegram-drops` on `tv_telegram_dropped_total` (Sum ≥ 3 per
  900s, metrics-log delta-extraction house pattern). The derived metric is
  sparse until the flagged crates-side pre-registration lands (near-free).

Total **≈ $0.60/mo pre-GST (~₹60/mo incl. 18% GST at ₹85/$)** — inside the
$35/mo pre-GST budget alarm ceiling and the ~₹3,101/mo envelope.

## COST NOTE 2026-07-06 — Silent-feed alerting hardening (+~$1.50/mo)

The 2026-07-06 incident (Dhan feed degraded ALL day — lag p99 46s/max 199s,
29-67 of 776 instruments silent every minute, 125 SLO crossings in the
0.94-0.95 band, 9k-11.5k BOUNDARY-01 catch-up seals/10min — with ZERO pages)
added, per `deploy/aws/terraform/silent-feed-alarms.tf` +
`deploy/aws/terraform/app-alarms.tf` (tick-gap retune 100 → 40 PROVISIONAL —
round-3 correction 2026-07-08: 25 sat below the documented ~33 always-silent
healthy floor and would have paged every healthy day):

- **+4 custom-metric series ≈ $1.20/mo:** 2× `tv_boundary_catchup_total`
  under `[host, feed]` (dhan + groww, second EMF declaration), 1×
  `tv_dhan_exchange_lag_p99_seconds`, 1× `tv_dhan_lag_samples_excluded_total`.
- **+3 alarms ≈ $0.30/mo:** realtime-guarantee-degraded (0.80-0.95 dead-band),
  boundary-catchup-storm-dhan (PROVISIONAL 2000/5m ×2 — re-ratchet after one
  observed trading week), dhan-exchange-lag-p99-high (>10s ×10min). All
  market-hours-gated (09:20-15:35 IST window Lambda), all
  `treat_missing_data = notBreaching`.

Total **≈ $1.50/mo pre-GST (~₹150/mo incl. 18% GST at ₹85/$)** — inside the
$35/mo pre-GST budget alarm ceiling and the ~₹2,919/mo envelope.

## COST NOTE 2026-07-11 — Groww exchange-lag visibility (scoreboard PR-C, +~$0.40/mo)

The dual-feed scoreboard PR-C added, per `deploy/aws/terraform/silent-feed-alarms.tf` S4:

- **+1 custom-metric series ≈ $0.30/mo:** `tv_groww_exchange_lag_p99_seconds`
  (the Groww mirror of the Dhan lag gauge — its OWN EMF name, the 27th
  allowlist entry; the Groww exclusion/clamp counters stay /metrics-only, ₹0).
- **+1 alarm ≈ $0.10/mo:** groww-exchange-lag-p99-high (>5s ×10min,
  window-gated 09:20-15:35 IST like the Dhan one; the window-gate Lambda now
  arms 12 alarms).
- **+1 CloudWatch dashboard: ₹0** (slot 2 of the 3 free dashboards —
  `tv-<env>-scoreboard`, Dhan-vs-Groww lag trends).

Total **≈ $0.40/mo pre-GST (~₹40/mo incl. 18% GST at ₹85/$)** — inside the
$35/mo pre-GST budget alarm ceiling and the ~₹2,919/mo envelope.

## COST NOTE 2026-07-14 — PR-C3 tick-gap retirement (−~$0.40/mo)

PR-C3 (tick-gap detector deletion, operator Q4-ii 2026-07-13) removed the
`tv-<env>-tick-gap-instruments-silent` alarm (−1 alarm ≈ −$0.10/mo) and the
`tv_tick_gap_instruments_silent` custom-metric series from the EMF allowlist
(−1 series ≈ −$0.30/mo) — the gauge producer was deleted with the Dhan WS
lane, so both would have been dead monitors. Dated notes in
`deploy/aws/terraform/app-alarms.tf` + `market-hours-liveness-alarm.tf`.

## COST NOTE 2026-07-13 — EBS 30→50 GB (+~₹170/mo incl GST)

Prod disk-pressure remediation (operator pre-approved 2026-07-13): the root fs
hit **82%** on 2026-07-13, growing ~2.5–3.6 GB/trading-day with ZERO
reclamation (partition manager `detached=0` every run; S3 archive leg never
fired) — the 50 GB gp3 grow is the pressure-relief backstop alongside the
code retention fixes. EBS line $2.74 → $4.56 ($0.0912 × 50), bill ~₹2,919 →
**~₹3,101/mo incl GST** — still under the $35/mo pre-GST budget alarm. The
box's S3 write for Groww-capture archival needed NO IAM change (the instance
role already has Put/Get/List on the whole `tv-<env>-cold` bucket). The
effective contract lives in `daily-universe-scope-expansion-2026-05-27.md` §7
(Mechanical Rule 3); the live grow is `scripts/aws-upgrade-instance.sh
--ebs-size 50` (online) — terraform's `ebs_gp3_size_gb=50` documents
fresh-provision intent only (`volume_size` is in `lifecycle.ignore_changes`).

**2026-07-19 correction — THIS GROW NEVER PHYSICALLY APPLIED:** live
`describe-volumes` (2026-07-19, coordinator session) shows the root volume
still **30 GiB gp3** — the approved `--ebs-size 50` command above was never
actually run against the box, so the +~₹170/mo EBS delta never materialized
and the pressure-relief backstop this note approved is **NOT in place**.
LOUD FLAGGED FOLLOW-UP: the 2026-07-13 disk-pressure class (root fs 82%,
~2.5–3.6 GB/trading-day growth) may recur on the 30 GB root — executing the
approved grow (or formally accepting 30 GB now that the Dhan WS lane +
Groww live feed retired and reduced the write load) is an operator/infra
decision, deliberately NOT taken in the 2026-07-19 docs-only correction PR.
**RESOLVED 2026-07-19 (same day, OPERATOR RULING above): 30 GB formally
ACCEPTED — this grow is CANCELLED** ("just 30 gn enough…"); any future grow
needs a fresh dated quote.
See the header banner correction + `daily-universe-scope-expansion-2026-05-27.md`
§7 for the corrected bill (~₹1,289/mo interim).

## COST NOTE 2026-07-14 — Order-side observability, cluster C (+~$0.60/mo now, ~$1.20/mo ceiling at Phase-1)

Order-side audit tables + alert-sink wiring + alarms (order_audit/pnl_audit rebuild, OMS→Telegram
bridge, orders-placed storm pager, arm-on-arrival fill-lag/daily-loss alarms), per
`deploy/aws/terraform/order-side-alarms.tf`:

- **+1 custom-metric series ≈ $0.30/mo:** `tv_orders_placed_delta_total` (derived, metrics-log
  filter on `/tickvault/<env>/metrics` — dense from the main.rs pre-registrations; the log filter
  itself is free). NO new EMF-published series bill today: the 2 new allowlist names
  (`tv_daily_pnl`, `tv_order_fill_lag_seconds`) are DORMANT — their emit sites ship with
  cluster A / Phase-1, so zero datapoints = $0.00 until then, then ≈ +$0.60/mo (noted here in
  advance so that PR needs no new cost note for them).
- **+3 alarms ≈ $0.30/mo:** orders-placed-storm (armed), daily-loss-breach (armed, structurally
  silent in dry-run — missing gauge + notBreaching), order-fill-lag-high (actions_enabled = false
  until Phase-1 arming). The pre-existing orders-rejected alarm is fixed at $0 (ok_actions
  removed + counter pre-registered — it was dead for single-rejection sessions).
- **Dashboard: ₹0** — one widget row appended to the EXISTING `tv-<env>-operator` dashboard;
  free-tier dashboard slot 3 deliberately NOT consumed.
- **Log-ingestion delta:** 3 newly-dense counter series ≈ a few hundred bytes/min into the
  metrics log group — noise inside the 5 GB free tier.

Total **≈ $0.60/mo pre-GST now (~₹51/mo incl. 18% GST at ₹85/$), ≈ $1.20/mo at Phase-1** —
inside the $35/mo pre-GST budget alarm ceiling and the ~₹3,101/mo envelope.

> **[ARCHIVED 2026-07-20]** 2026-05-18/2026-05-20 historical body (CloudWatch-only decision, t4g.medium lock narrative, ₹1,022 bill, schedule, mechanical rules, risks, RAM-first architecture, coverage table, automation charter — retained as 2026-05-18 historical audit per the top banner; current contract = daily-universe-scope-expansion §7 + the 2026-07-19 rulings above) — moved verbatim to `docs/rules-archive/aws-budget-archive.md` (context-size incident; content unchanged).

## COST NOTE 2026-08-19 — EBS 100 → 200 GB (+$9.12/mo ≈ ₹915 incl GST)

Authority: `daily-universe-scope-expansion-2026-05-27.md` **Quote 16** (2026-08-19,
verbatim: *"Grow gp3 100 → 200 GB yes even icnrease this also dude okay?"*), given in
direct response to the option table that compared it against r8gd.xlarge.

**What was rejected, and why it matters more than the raise.** The operator first
proposed **r8gd.xlarge**, believing it had more memory. It does not — r8gd.xlarge is
**32 GiB, identical to r8g.xlarge**; the `d` is a local NVMe instance store, not RAM.
That NVMe is **wiped on every instance stop**, and this box stops at 17:30 IST every
weekday, so the current day's data would be destroyed nightly. Choosing it would have
cost ~25% more per hour to *delete the day* — against a same-session directive that
nothing be missed or deleted. r8gd was already rejected on these grounds in Quote 13;
the EBS grow is the lever that actually serves the intent, because EBS survives the stop.

| Line | Before | After |
|---|---|---|
| EBS gp3 | 100 GB × $0.0912 = $9.12 | **200 GB × $0.0912 = $18.24** |
| Bill (low–high, ~210 hrs) | $58.06–$73.60 | **$67.18–$82.72** |
| ₹ incl 18% GST at ₹85/$ | ~₹5,824–7,382 | **~₹6,739–8,297** |

**The margin, stated plainly.** The $100 kill-ceiling's AUTOMATIC action is
`STOP_EC2_INSTANCES` on the prod box at the 90% line ($90). The high estimate moves
$73.60 → $82.72, so headroom narrows from **$16.40 to $7.28**. That is still real
margin, but it is no longer comfortable: **a further EBS grow, or any other material
add, must raise the ceiling in the same change** or a busy month will stop the box
mid-session. 200 GB is also now BOTH the `variables.tf` default and its validation
ceiling, so the next grow is gated on a validation edit too.

**The Quote 9 sub-₹1,000/month target moves from ~6× breached to ~7× breached**,
knowingly, and the downward ratchet ladder stays PAUSED.

**NOT claimed:** that this grows the live volume. `root_block_device[0].volume_size` is
in the instance's `lifecycle.ignore_changes`, so `terraform apply` never touches the
running root — the default records fresh-provision intent and the live grow is the
out-of-band online `aws ec2 modify-volume --size 200` (plus a filesystem grow), or
`scripts/aws-upgrade-instance.sh --ebs-size 200`. **NOT claimed:** that 200 GB makes a
full disk impossible — at the modelled depth load (~21 GB/day at one snapshot/second,
~104 GB/day at five) this buys roughly +4.8 days at the low estimate and +1 day at the
high one. It widens the runway; the pressure-triggered archival landing alongside it is
what bounds the disk, and even that escalates rather than deletes when two days of data
exceeds the volume. **One-way door:** gp3 grows online and can never shrink.

### 2026-08-21 — BOTH raises are APPLIED AND VERIFIED LIVE, and the first full-scale session measured the burn

Verified post-close (box stopped, 17:47 IST) against the live account, not inferred:

| Fact | Live reading |
|---|---|
| Root volume | **`vol-0c6ab6e593e39d8c8`** — 200 GiB gp3, **6000 IOPS**, **500 MiB/s**, in-use |
| Instance | `i-0c3fe906dad5492fc`, r8g.xlarge, ap-south-1b, stopped |
| IOPS modification | 3000 → 6000, state `completed`, started 2026-08-20T12:15:58Z |
| Filesystem followed? | **yes** — `tv_spill_dir_free_bytes` read **200.6 GB free** at 09:30 IST |

So Quote 16 (size) and Quote 17 (IOPS + throughput) are both LIVE, and the
+$9.12 + $30.00 = **$39.12/mo** they authorize is now actually being billed. The
$130 ceiling raised in the same change is what covers it.

**⚠ The volume id recorded in the rule files was the RETIRED box's.**
`vol-073ccaa417a0f344b` is gone with `i-0b956d0209231a48b`. Any volume operation
must re-describe first; a fail-closed `confirm_volume_id` guard fed from a rule
file would have targeted a volume that no longer exists.

**The measurement that matters more than the grow — the burn rate.**
`tv_spill_dir_free_bytes` across the first full-universe Full-mode session:

| 2026-08-21 IST | Free |
|---|---|
| 09:30 | 200.6 GB |
| 11:30 | 179.3 GB |
| 13:30 | 158.0 GB |
| 15:30 | 138.1 GB |

**~71 GB consumed in one session** (209.5 GB free at 00:00Z → 138.1 GB at 10:00Z),
against **~10–20 GB/day** for the whole week of 14–18 August. That is a **4–7×
step change**, and it is not a surprise: Full mode went live 2026-08-19 (162 B
packets replacing 50 B — the 3.24× this file predicted) and the ~24,600-contract
universe landed on top of it. The modelled range in the Quote 16 note was
21 GB/day at one depth snapshot per second and 104 GB/day at five; the measured
71 GB/day sits inside it, nearer the top.

**Runway, stated plainly.** Usable filesystem ≈ 210 GB. The `tv-prod-disk-used-high`
alarm fires at 75% ≈ 157.5 GB used, i.e. ~52.5 GB free. From Friday's close at
138.1 GB free, one more session of this size lands near that line. What is
supposed to prevent it is the STORAGE-GAP-05 pressure archival added 2026-08-19,
which frees partitions past its 2-day floor — at 71 GB/day that implies a steady
state near 142 GB resident, about 68% of usable, roughly **15 GB under the alarm**.
Thin, by design, and **UNMEASURED across a weekend**: free space did NOT visibly
reclaim between 20 and 21 August (209.5 → 209.5 GB), so whether the archival keeps
pace at this new rate is a Monday measurement, not a claim.

**NOT claimed:** that a further grow is needed, or authorized. Quote 17's own
warning binds here — the $130 ceiling clears the $112.72 bill by **$4.28**, so the
next cost increase of any size must raise the ceiling in the same change. If
Monday shows archival failing to keep pace, the choice between growing again
(one-way, and over the ceiling) and cutting ingest scope is the operator's.

## COST NOTE 2026-08-19 — STORAGE-GAP-05 pressure-archival alarm (+~$0.10/mo)

Authority: feed-hardening plan Item 5 design addendum. The Critical-severity
coverage guard (`critical_errcode_alarm_coverage_guard.rs`) REFUSED the new code
without an alarm, correctly — and the refusal is the interesting part: a filling
volume that the automation has deliberately stopped acting on is the textbook
silent failure, and the guard would not let it ship as one.

**+1 errcode log-filter alarm ≈ $0.10/mo** (`error-code-alarms.tf`, 16 → 17 map
entries). The derived metric is sparse and dimensionless — billed only in hours the
code actually fires — so it is near-free at rest. Zero new EMF allowlist names, zero
dashboards, zero Lambdas.

**Why it earns the dime.** A full volume is not a storage inconvenience. Every
QuestDB write blocks → the ILP flush backs up → the frame drain backs up → the
socket receive buffer overflows → and per Dhan's own published architecture a slow
consumer is *skipped forward to "the latest available state"*, with the intermediate
ticks dropped at **their** side, silently, with no sequence number for us to detect
it. So this alarm is a tick-loss pager wearing a storage label.

**`ok_recovery = true`, unlike its ws-spill siblings.** Those are marked
false because the frames they report are permanently gone and an auto-OK would be a
false recovery. Nothing is lost by STORAGE-GAP-05 — the volume genuinely can recover
(an operator grows it, or partitions age past the 2-day floor and the next pass frees
them), so "the disk is healthy again" is a true statement worth sending.

**NOT claimed:** that this prevents a full disk. It reports that the automation has
reached the end of what it is permitted to do. The remedy — grow the volume, or cut
ingest scope — is the operator's, deliberately.

## COST NOTE 2026-08-25 — cross-verify blind pages + 6 unwatched Lambdas (+~$0.80/mo)

Authority: operator 2026-08-25, *"Fix wbrytjonf dude oaku"*, recorded verbatim in
`dhan-rest-only-noise-lock-2026-07-14.md` §2.3f BEFORE this terraform, per the
rule-file-first law.

**+8 alarms ≈ $0.80/mo.** TWO errcode log-filter alarms
(`ws-gap-03-xverify-vacuous` + `-failed`, `error-code-alarms.tf`) plus six `AWS/Lambda` `Errors`
alarms. **Zero new EMF names and zero user-data bytes** — the errcode lane derives
its metric from a log stream that already exists, and the Lambda alarms read an AWS
namespace we do not publish.

**Measured against the live account the same day**, rather than against the planning
envelope: August MTD actual **$48.87**, AWS forecast **$61.51**, ceiling **$130**
with the 90% `STOP_EC2_INSTANCES` action line at **$117**. The Quote 19 hard maximum
is $150. Eighty cents is inside every one of those with room to spare, and it is
named here rather than absorbed because this file's own history shows round "it's
only a dime" additions accumulating into the ~$3.27/mo CloudWatch line that the
2026-07-31 ruling then had to account for.

**Why the cross-verify dime earns itself.** The 15:41 comparison is the only ground
truth the revived Dhan feed has — the one check that distinguishes a lane that is
capturing real ticks from one that is merely dialling. Both of its failure verdicts
reached nothing: the counter is in neither EMF selector copy, and the log line
carries `WS-GAP-03`, a code with ~50 emit sites. A vacuous run reporting "no
mismatches" is the false-OK class this repo has retired twice.

**Why the six Lambda dimes earn themselves.** They were not a decision. 13
`aws_lambda_function` resources, 7 alarmed, 6 not — each of the six created by a PR
that did not think to add one. Among them: the Lambda that STARTS the trading box
every morning, and the one that force-stops it when it runs out of window or over
budget. A throwing invocation writes to its own log group and stops there.

**The ratchet is the part that lasts.** Six alarms fix today's list;
`every_lambda_has_an_errors_alarm_or_a_declared_exemption` stops the seventh Lambda
arriving unwatched, which is how these six accumulated in the first place.

**NOT claimed:** an `Errors` alarm catches a Lambda that THROWS. A Lambda that
returns success having done nothing useful is invisible to it — `start_watchdog`'s
separate not-invoked alarm exists precisely because a dropped schedule produces no
error at all, and that class is unchanged.

## COST NOTE 2026-08-25 (SECOND, same day) — the two disk/WAL gauges that were shipping unwatched (+~$0.20/mo)

**Authorization:** `dhan-rest-only-noise-lock-2026-07-14.md` §2.3g (operator
2026-08-25, naming "disk rpessure ... ram wal disk spill" and ruling out human
monitoring). Recorded there before the terraform, per the rule-file-first law.

**What was added:** two CloudWatch alarms, `tv-prod-spill-dir-free-low`
(`tv_spill_dir_free_bytes` ≤ 20 GiB) and `tv-prod-questdb-wal-suspended`
(`tv_questdb_wal_suspended_tables` ≥ 1).

**Cost: +2 alarms × $0.10 = ~$0.20/mo. NO new EMF metric name and no
user-data byte** — both gauges were ALREADY EMF-selected and already reaching
CloudWatch. This is the cheapest class of fix available on this account, and
it is the only class available at all: the user-data template renders at
exactly its 15,872-byte budget with **zero** free (§2.3d-ii of the noise lock),
so an alarm needing a new EMF name cannot ship today.

**Why it was worth spending.** MEASURED from the live account, 2026-08-25:

| IST | free bytes | suspended tables |
|---|---:|---:|
| 08:30 | 38.8 GB | 0 |
| 09:30 | 14.5 GB | 0 |
| 10:30 | **20,480** | 3 |
| 11:30 | 20,480 | **15** |
| 13:30 | 58.6 GB | 0 |

The account was already paying to publish both series. Neither had an alarm,
so the hour of warning between 38.8 GB and 14.5 GB reached nobody, and a
three-hour full disk that suspended fifteen tables surfaced only when the
operator asked why a table was empty. Paying $0.30/mo to ship a number and
$0.00 to watch it is the worst of both.

**Bill impact.** The measured high-side month on the current configuration is
$118.28 (Quote 19 arithmetic: 22 weekdays × $4.06 + 8 weekend days × $2.48,
plus the 300 GB grow). This adds $0.20 → **$118.48**, still under the operator's
$125 hard cap (Quote 18) and still **$1.48 ABOVE** the budget's automatic
`STOP_EC2_INSTANCES` line at 90% of the $130 `limit_amount` = $117.00.

That last figure is unchanged in kind by this note but worth restating rather
than letting a fifth small addition hide it: **a maximal month now projects
above the line that switches the trading box off.** August itself is nowhere
near it (actual $49.90 / forecast $65.42, read live the same day), so nothing
fires today. The two levers remain what Quote 19 recorded — release the Elastic
IP (already approved in principle by Quote 10, −$3.60/mo) or align
`limit_amount` with the $125 cap, which cannot be done as written because 90%
of 125 is $112.50, below the projected bill.

**⚠ And the kill-switch state is still unverifiable, for the fifth time:**
`budgets:DescribeBudgetActionsForBudget` remains `AccessDenied` for
`user/claude-code-agent`, so whether the two `STOP_EC2_INSTANCES` actions
recorded in `EXECUTION_FAILURE` on 2026-07-31 still fail is **Unknown**. If
they are broken the $117 line is arithmetic about a switch that does not
throw; if they are fixed the box gets stopped mid-month. A broken safety net
is never a reason to cross a threshold.

## COST NOTE 2026-08-25 (THIRD, same day) — the byte budget that blocked three counters was already freed (+~$1.00/mo)

Authorization: `dhan-rest-only-noise-lock-2026-07-14.md` §2.3h, operator quote
2026-08-25 ("Yes go ahead fix and resolve everything"), recorded before the
change per the rule-file-first law.

| Item | Cost |
|---|---:|
| `tv_wal_suspension_probe_failed_total` EMF name | $0.30 |
| `tv_candle_session_high_recovered_total` EMF name | $0.30 |
| `tv_candle_session_low_recovered_total` EMF name | $0.30 |
| `tv-<env>-questdb-wal-probe-failed` alarm | $0.10 |
| **Total** | **~$1.00/mo** |

**Zero user-data bytes**, which is the part worth recording. Every prior note on
this surface priced an EMF name at 33 bytes against a template with none to
spare — §2.3d-ii measured it at exactly 15,872 of 15,872 on 2026-08-22. #1815
then moved the selector OUT of `user-data.sh.tftpl` into
`deploy/aws/cloudwatch-agent.json`, `cp`'d in after the Step 5 clone, and
`cw_agent_selector_lockstep_guard` now FORBIDS a second copy. The template
renders **13,869** today. The byte cost of an EMF name is now nil, and the
figure that said otherwise was repeated by citation four times after it stopped
being true.

**Two names deliberately NOT shipped**, saving $0.60/mo:
`tv_candle_day_high_adopted_total` and `day_low_adopted_total` fire on the first
bucket of a session only — 0 and 3 today against the session counters' 2,632 and
247. Same mechanism at ~1% of the resolution.

**Budget position, stated rather than absorbed.** The COST NOTE above (SECOND,
same day) put a maximal month at **$118.28** against the 90%
`STOP_EC2_INSTANCES` line of **$117.00** at the live `limit_amount` of $130 —
already $1.28 over. This takes it to **~$119.28**, about $2.28 over. The live
account is far below that (MTD **$48.87**, forecast **$61.51**, both measured
2026-08-25), so no stop is imminent, but the maximal-month arithmetic crosses
the automatic action line and widens with each addition. The levers are
unchanged and neither is taken here: the already-approved Quote 10 EIP release
(−$3.60/mo, bundled with an instance recreate), or an operator decision on
`limit_amount` — which Quote 18 forbids raising above 125, and which cannot be
set to 125 because 90% of that is $112.50, below the bill.

---

## ⚠ CORRECTED 2026-09-06 — the four `EXECUTION_FAILURE` flags in this file are STALE

The automatic budget actions are NOT failing. Read live 2026-09-06 with
`describe-budget-actions-for-budget` (a call this file records as permanently
`AccessDenied`): the read **succeeds**, and both actions are **`STANDBY`** —
armed and healthy — targeting `i-0c3fe906dad5492fc`, firing at 90% ($135.00) and
100% ($150.00) of the $150 limit.

The live September forecast is **$142.24**, i.e. **$7.24 past the line that
automatically stops the production trading box**.

Measured driver (Cost Explorer, Sep 1-6): **EBS $88.92/mo (rate-derived from live usage)** at the live
600 GB / 6000 IOPS / 500 MiB/s volume — 66% of the action line before compute.
The Elastic IP is **$3.60/mo** and does not close the gap alone.

Full record: `dhan-rest-only-noise-lock-2026-07-14.md`, same date. The four flags
below are retained verbatim per house convention; where they conflict with this
banner, the banner wins.

---

## RAM NOTE 2026-09-10 — tick-rule net volume (+~15 MB host RAM, +$0.00/mo)

**Why this note exists at all.** Two compile-time asserts in `crates/trading`
carry the instruction *"update aws-budget.md before raising"*, and both FIRED
on this change rather than being remembered afterwards. This is that update.
The guards did their job: an 8-byte field that looks free multiplies by
`AGGREGATOR_MAX_SLOTS × TF_COUNT`, and the number below is what that
multiplication actually comes to.

**The change.** `LiveCandleState` gains `net_volume_signed: i64` — the tick-rule
net-volume accumulator that replaced a seal-time derivation which had the WRONG
SIGN whenever a bar's flow and its close disagreed. Struct size **128 → 136
bytes**, MEASURED, not estimated.

| Budget | Was | Now | Fleet delta |
|---|---|---|---|
| `MAX_AGGREGATOR_CELL_BYTES` (`aggregator_cell.rs`) | `TF_COUNT × 128 × 2 + …` = 6,400 B/instrument | `TF_COUNT × 136 × 2 + …` = 6,784 B/instrument | ~160 MB → **~170 MB** at the 25,000-slot ceiling |
| `BufferedSeal` (`seal_ring.rs`) | ≤ 144 B | ≤ **152** B | ring is `SEAL_BUFFER_CAPACITY` (600,000) × this: 86.4 MB → **91.2 MB** |
| **Total** | | | **~+15 MB** |

> **⚠ CORRECTED 2026-09-19 — every figure in the table above fell by 2.67×,
> and the one that matters is the ring.** The 2026-09-18 governing directive's
> nine-frame collapse took `TF_COUNT` **24 → 9** on 2026-09-19, and both
> budgets are DERIVED from it:
>
> | Budget | as written 2026-09-10 | after the collapse |
> |---|---|---|
> | `SEAL_BUFFER_CAPACITY` = `AGGREGATOR_MAX_SLOTS × TF_COUNT` | 600,000 | **225,000** |
> | ring at ≤ 144 B | 86.4 MB | **32.4 MB** |
> | ring at ≤ 152 B | 91.2 MB | **34.2 MB** |
> | the raise's own fleet delta | +4.8 MB | **+1.8 MB** |
> | `MAX_AGGREGATOR_CELL_BYTES` at 136 B | 6,784 B/instrument *(see below)* | **2,797 B/instrument** |
> | aggregator table at the 25,000-slot ceiling | ~170 MB | **~70 MB** |
> | **Total delta of the 2026-09-10 raise** | ~+15 MB | **~+5.4 MB** |
>
> **The RAISE is unchanged in shape — it is the ring that shrank**, so nothing
> about the 2026-09-10 decision is revisited here; only its fleet arithmetic
> is re-derived. Dollar cost remains **ZERO**: no instance change, no EBS
> change, no new CloudWatch metric, no new alarm, no EMF name.
>
> Recorded as a dated correction rather than an edit in place because
> `seal_ring.rs`'s own module header carried this same product as a literal
> and went stale **twice in five weeks** (2026-08-14 at 21 → 24, and again
> today at 24 → 9). The three struct-size asserts that point here
> (`live_candle_state.rs`, `seal_ring.rs` ×2) each say *"update aws-budget.md
> before raising"*, so this file is the one that tracks it — and a figure in
> this file is a product of `TF_COUNT`, not a constant. **Verify against
> `TF_COUNT` rather than trusting these numbers if you are reading them long
> after 2026-09-19.**
>
> **⚠ A SECOND, INDEPENDENT staleness found while re-deriving, recorded
> because it is the more dangerous of the two.** The `6,784 B/instrument`
> above does not match the live formula at TF_COUNT=24 either — that formula,
> `TF_COUNT × 136 × 2 + TF_COUNT × 21 + 160`, gives **7,192** at 24. The
> per-frame scalar term widened (`× 4` → `× 21`) after 2026-09-10 and this
> table was never re-derived, so the row understated the per-instrument budget
> by ~6% on the day it was written and no one noticed for nine days. The
> "after the collapse" column is computed from the formula **as it stands
> today**, not by scaling the stale figure: 9 × 272 + 9 × 21 + 160 = **2,797**,
> and 2,797 × 25,000 = **~70 MB**. The 2026-09-10 raise's own delta likewise
> re-derives from the formula rather than from the old total: at TF_COUNT=9 the
> 128-byte form is 2,653 and the 136-byte form is 2,797, so **+144 B per
> instrument = +3.6 MB** at the ceiling, plus the ring's +1.8 MB = **+5.4 MB**.
>
> The lesson is narrower than "numbers go stale": this row is a product of
> **two** inputs that each moved independently, and scaling the recorded total
> by the one you noticed silently carries the other's error forward. Re-derive
> from the constants, never from the previous row.

Against the r8g.xlarge's 32 GiB (operator Quote 13) that is **0.046%** of the
host. The aggregator table moves 0.49% → 0.52% of the machine.

**Dollar cost: ZERO.** No instance change, no EBS change, no new CloudWatch
metric, no new alarm, no EMF name. The September position is unmoved: read live
2026-09-06, `limit_amount` **$150**, the 90% `STOP_EC2_INSTANCES` action line
**$135.00**, forecast **$142.24** — already $7.24 over that line, and this
change neither helps nor worsens it.

**Why both budgets keep a LITERAL rather than `size_of::<LiveCandleState>()`.**
Deriving a budget from the thing it bounds makes it unable to fail on exactly
the change it exists to catch — it would still catch a change to the CELL's own
layout while silently permitting unbounded growth of the state inside it. Both
asserts are stated at the sites; a budget that cannot fail is not a budget, and
these two are the reason this note has a measured number in it instead of a
guess.

**What is NOT claimed.** This is a RAM note, not a disk note. The `net_volume`
column already existed in the candle DDL and is written as before, so
`market_data` storage is unchanged. The 128-byte on-disk seal-spill record is
UNCHANGED and byte-full, so a spilled-and-replayed bar persists `net_volume =
NULL` rather than carrying the accumulator — recorded as outstanding in
`seal_spill.rs`, because a format bump plus a mixed-stride reader is not a
change to make beside a hot-path one.

## RAM NOTE 2026-09-11 — unattributed volume carry (+10.8 MB host RAM, +$0.00/mo)

**Why this note exists.** `MAX_AGGREGATOR_CELL_BYTES` in
`crates/trading/src/candles/aggregator_cell.rs` carries the instruction
*"update aws-budget.md before raising"*, and it FIRED on this change. This is
that update — the same discipline as the 2026-09-10 note above, and the second
time in two days that assert has turned an invisible per-field cost into a
measured fleet number before the change shipped rather than after.

**The change.** `AggregatorCell` gains a per-timeframe carry for volume a
frame was told about by a tick it could not fold — `[u64; TF_COUNT]` gross,
`[i64; TF_COUNT]` signed, `[bool; TF_COUNT]` unclassified — so a late tick's
units land in a bar instead of no bar at all. Plus one more
`[bool; TF_COUNT]`: a per-frame flag recording that a cumulative-counter
restart has broken that frame's right-endpoint chain, so the next bucket it
opens anchors on the live counter rather than on a number from the erased axis.

| Budget | Was | Now | Fleet delta |
|---|---|---|---|
| `MAX_AGGREGATOR_CELL_BYTES` | `TF_COUNT × 136 × 2 + TF_COUNT × 4 + 160` = 6,784 B allowed, **6,568 B actual** | `TF_COUNT × 136 × 2 + TF_COUNT × 21 + 160` = 7,192 B allowed, **7,000 B actual** | ~164 MB → **~175 MB** at `AGGREGATOR_MAX_SLOTS` (25,000) |

Both actuals are MEASURED with `size_of`, not estimated. Against the
r8g.xlarge's 32 GiB (operator Quote 13) the delta is **0.03%** of the host.
`BufferedSeal` and `SEAL_BUFFER_CAPACITY` are UNCHANGED — the carry lives on
the cell and never enters a sealed bar or the spill record.

**What it buys, measured rather than argued.** Security 68407, 2026-09-11:
`candles_1s` gross 1,068,340 against `candles_5s` and `candles_1m` 1,071,330 —
the seconds frame **2,990 units and 650 of net short** of the minute frame, on
the same ticks, because a frame that refused a late tick had nowhere to put its
volume. 10 MB for conservation across all 24 frames is the cheapest line in
this budget.

**Dollar cost: ZERO.** No instance change, no EBS change, no new alarm, no new
EMF name. `tv_candle_volume_carried_unattributed_total` is deliberately local
`/metrics` only: a rising value is NORMAL (~10% of live ticks arrive late) and
it measures the mechanism WORKING, so a series would chart ordinary behaviour
at ~$0.30/mo. The September position is unmoved and is restated rather than
inherited — read live 2026-09-06, `limit_amount` **$150**, the 90%
`STOP_EC2_INSTANCES` action line **$135.00**, forecast **$142.24**, already
$7.24 over that line. This change neither helps nor worsens it, and the noise
lock's standing rule (the next addition arrives with a LEVER, not a cost note)
is the reason no EMF name ships here.

**What is NOT claimed.** A RAM note, not a disk note: no candle column is added
and the on-disk seal-spill record is unchanged in size and format. The carry is
process state only — it never crosses the day boundary, and a counter restart
drops it deliberately, because it is a difference measured against a baseline
the restart erased.

---

## RAM NOTE 2026-09-19 — per-bucket receipt stamps for the three delay pairs (+10.8 MB host RAM, +$0.00/mo)

**Why this note exists.** `MAX_AGGREGATOR_CELL_BYTES` in
`crates/trading/src/candles/aggregator_cell.rs` carries the instruction
*"update aws-budget.md before raising"*, and it FIRED again. This is that
update — the third time in nine days that assert has turned an invisible
per-field cost into a measured fleet number before the change shipped. This
time `BufferedSeal`'s own bound in `crates/trading/src/candles/seal_ring.rs`
fired alongside it, so BOTH budgets move in one change.

**The change.** `LiveCandleState` gains exactly TWO `i64` fields —
`first_receipt_ist_nanos` and `last_receipt_ist_nanos` — so a sealed bar can
answer three questions the candles table now has columns for: how long after
the window opened the first trade in it reached us, how long before the window
closed the last one did, and how far apart those two arrivals were.

**Two, not three, and that is the point.** The three delays are DERIVED at seal
time from those two stamps plus the bucket's own start and its timeframe's
length. Storing the three answers per OPEN bucket would have paid for them
`× TF_COUNT × AGGREGATOR_MAX_SLOTS` — fleet RAM for arithmetic that costs
nothing once, at the one moment a bar is sealed.

| Budget | Was | Now | Fleet delta |
|---|---|---|---|
| `MAX_AGGREGATOR_CELL_BYTES` (`aggregator_cell.rs`) | `TF_COUNT × 136 × 2 + TF_COUNT × 21 + 160` = 2,797 B allowed, **2,632 B actual** | `TF_COUNT × 152 × 2 + TF_COUNT × 21 + 160` = 3,085 B allowed, **2,920 B actual** | 65.8 MB → **73.0 MB** at `AGGREGATOR_MAX_SLOTS` (25,000) |
| `BufferedSeal` (`seal_ring.rs`) | ≤ 152 B, **152 B actual** | ≤ 168 B, **168 B actual** | 34.2 MB → **37.8 MB** at `SEAL_BUFFER_CAPACITY` (225,000) |
| **Total** | | | **+10.8 MB**, 0.0314% of the 32 GiB host |

Every actual above is MEASURED with `size_of` on 2026-09-19, not estimated:
`LiveCandleState` 152 · `AggregatorCell` 2,920 · `BufferedSeal` 168 ·
`TF_COUNT` 9 · `AGGREGATOR_MAX_SLOTS` 25,000 · `SEAL_BUFFER_CAPACITY` 225,000.

> **⚠ 2026-09-27 (audit PR40a) — these are the 2026-09-19 figures, and one
> input has moved since.** `M10` became a native frame on 2026-09-22, so
> `TF_COUNT` is **10** and `SEAL_BUFFER_CAPACITY` is **250,000**: the ring at
> 168 B is **42.0 MB**, not 37.8 MB. The same capacity sizes the writer
> channel (lazy, up to ~42 MB) and the escalation queue (committed up front,
> ~36 MB), so up to **750,000** sealed candles can sit in memory at once
> across the three, and a crash loses whatever they hold. Audit PR40a counts
> that loss (`tv_seal_unwritten`, and a marker the next boot reports); it
> does not change any of these sizes.

**The figures are RE-DERIVED from those constants, never scaled from the row
above.** The 2026-09-11 note's fleet numbers (~164 MB → ~175 MB) were correct
when written at `TF_COUNT = 24` and are now arithmetically stale — the
operator's nine-frame collapse cut the cell array to nine entries the same
week. Scaling that row forward would have carried a second, independent error
into this one; that exact failure is what `aws-budget.md` already records
against itself, so this note starts from `TF_COUNT` and re-multiplies.

**⚠ `BufferedSeal` now sits EXACTLY on its bound with zero slack.** 168 allowed,
168 actual. The next field added to `LiveCandleState` fails the const-assert on
the first build, which is the assert working — but it means the next change in
this area is a budget decision, not an incidental one. The doc comment above
that struct still read *"Sized ≤ 128 bytes"* until today, two raises behind the
assert; it is corrected in the same change.

**Dollar cost: ZERO.** No instance change, no EBS change, no new CloudWatch
metric, no alarm, no EMF name — the three delays land as columns in a table the
operator already reads, which is why they cost nothing to observe. The
September position is restated rather than inherited: read live 2026-09-06,
`limit_amount` **$150**, the 90% `STOP_EC2_INSTANCES` action line **$135.00**,
forecast **$142.24** — already $7.24 over that line. This change neither helps
nor worsens it, and the noise lock's standing rule (the next addition arrives
with a LEVER, not a cost note) is the reason no EMF name ships here.

**What is NOT claimed.** A RAM note, not a disk note: the on-disk seal-spill
record is unchanged in SIZE (`SEAL_SPILL_RECORD_SIZE = 128`, byte-for-byte
full) and the two stamps are deliberately NOT carried in it — a spilled-and-
replayed seal arrives with both at `0`, which is already the documented
`WAL_RECEIPT_UNKNOWN_NANOS` convention, so all six delay columns render NULL
rather than claiming a zero delay. No format bump, no stride change, no new
flag. The candles table's own row width DOES grow by six columns; that is a
disk figure and it is not measured here.

---

## RAM NOTE 2026-10-01 — the open's trade second, `open_ts_ist_secs` (plan item R6) (+6.0 MB host RAM, +$0.00/mo)

**Why this note exists.** Both budget asserts fired again, as the 2026-09-19
note above predicted ("the next field added to `LiveCandleState` fails the
const-assert on the first build"): `MAX_AGGREGATOR_CELL_BYTES` in
`crates/trading/src/candles/aggregator_cell.rs` and `BufferedSeal`'s bound in
`crates/trading/src/candles/seal_ring.rs`. This is the update both ask for.

**The change.** `LiveCandleState` gains ONE `u32`, `open_ts_ist_secs`: the
exchange second of the trade that set the bar's `open`. With it, both fold
paths (the open bucket and the late amendment of the last sealed bar) give the
open to a STRICTLY earlier trade, as they already gave the close to the latest
one. Before it, the open was the first tick to ARRIVE, and the feed reorders
inside a bucket. `0` pins the exchange's official day open. The field is NOT
persisted: the seal-spill record keeps its 128 bytes.

**Why one `u32` costs eight bytes.** The payload was 149 bytes padded to 152,
so 3 bytes of slack. One more `u32` makes 153, padded to 160. The
`net_volume_classified` flag no longer sits in free padding on its own; the two
share the last 8-byte word (pinned by
`the_classified_marker_and_the_open_stamp_share_one_word`).

| Budget | Was | Now | Fleet delta |
|---|---|---|---|
| `LiveCandleState` | 152 B | **160 B** | per state |
| `MAX_AGGREGATOR_CELL_BYTES` | `TF_COUNT × 152 × 2 + TF_COUNT × 21 + 160` = 3,410 B allowed, **3,248 B actual** | `TF_COUNT × 160 × 2 + TF_COUNT × 21 + 160` = 3,570 B allowed, **3,408 B actual** | +160 B per instrument; 81.2 MB → **85.2 MB** at `AGGREGATOR_MAX_SLOTS` (25,000), **+4.0 MB** |
| `BufferedSeal` (`seal_ring.rs`) | ≤ 168 B, **168 B actual** | ≤ 176 B, **176 B actual** | 42.0 MB → **44.0 MB** at `SEAL_BUFFER_CAPACITY` (250,000), **+2.0 MB** |
| **Total** | | | **+6.0 MB**, 0.017% of the 32 GiB host |

Every "Now" actual is MEASURED with `size_of` on 2026-10-01:
`LiveCandleState` 160 · `AggregatorCell` 3,408 · `BufferedSeal` 176 ·
`TF_COUNT` 10 · `AGGREGATOR_MAX_SLOTS` 25,000 · `SEAL_BUFFER_CAPACITY` 250,000.
The "Was" cell actual is derived (3,408 − 10 × 8 × 2), not separately
measured. Re-derived from the constants at `TF_COUNT = 10`, not scaled from
the 2026-09-19 row (which was written at `TF_COUNT = 9`).

The same `SEAL_BUFFER_CAPACITY` also sizes the writer channel and the
escalation queue (see the 2026-09-27 box above). Each holds `BufferedSeal`s,
so each grows by the same 8 B per entry, up to a further ~2.0 MB apiece at
capacity. That is not counted in the total above.

**`BufferedSeal` is again EXACTLY on its bound with zero slack.** 176 allowed,
176 actual. The `AggregatorCell` bound keeps the 162 B of slack it had.

**Dollar cost: ZERO.** No instance change, no EBS change, no new metric, alarm
or EMF name. This is RAM on the existing host.

---

## COST NOTE 2026-09-24 — `tv_dhan_ws_lag_max_ms`, the worst feed delay per minute (+~$0.30/mo, NO alarm)

**Authorization:** operator, 2026-09-24, verbatim: *"i dont want any agps ir any
issues dude can you coevr all tehse dude okay?Always achieve O(1) everywhere."*
Given in direct response to the Feed Watchtower report, whose first open row was
*"Feed delay is not in CloudWatch — it is on the box only."* Recorded here before
the selector change, per the rule-file-first law.

| Item | Cost |
|---|---:|
| `tv_dhan_ws_lag_max_ms` EMF name | $0.30 |
| Alarm | **none** — $0.00 |
| **Total** | **~$0.30/mo** |

**Why one gauge, not the histogram.** The per-socket histogram
`tv_dhan_ws_lag_ms` has 16 connection labels; the EMF processor folds labels
to `{host}` by summing, so shipping it would publish a meaningless sum of
sixteen distributions. One window-maximum answers the question an operator asks
— "was any socket slow in the last minute?" — for one name.

**Budget position, read live 2026-09-24, not inherited.** September: actual
**$149.68**, forecast **$192.09**, limit **$225** (the one-month Quote 23
ceiling). October returns to **$150**, enforced in code by
`effective_budget_kill_usd`, and the October projection sits at about that
line. This note adds 0.2% of it.

**§2.3n's lever rule is NOT satisfied, and this note does not pretend
otherwise.** No lever is taken. That is also why NO alarm ships: an alarm is
the part that needs a lever, and the gauge alone is visible on the dashboard at
a third of the price. Paging on it is a separate decision.

**What is NOT claimed.** That the number is the network's delay: it is receipt
time minus the vendor's last-trade stamp, whole-second resolution, so it
includes the ±1 s truncation floor. For about the first minute after a restart
it can show a quiet contract's age rather than a delay — the first packet of a
contract never seen before carries its old trade time. Repeats are excluded
(2026-09-23 FIFTH), and WAL-replayed frames are excluded.

---

## COST NOTE 2026-09-25 — three delay pages: feed delay, main-feed reconnect time, blank new depth contracts (+~$1.30/mo)

**Authorization:** operator, 2026-09-25, verbatim: *"go ahead with all of these
dude okay?"*. Given in direct response to a list whose first row priced this
work at *"about ₹40 a month each"*. The full contract is in
`dhan-rest-only-noise-lock-2026-07-14.md` §2.6. It is recorded here before the
terraform, per the rule-file-first law.

| Item | Cost |
|---|---:|
| `tv_dhan_ws_main_reconnect_recovery_max_ms` EMF name | $0.30 |
| `tv_depth_first_packet_silent_total` EMF name | $0.30 |
| `tv_depth_first_packet_arrived_total` EMF name | $0.30 |
| `dhan-feed-delay-high` alarm (1 metric) | $0.10 |
| `dhan-main-reconnect-slow` alarm (1 metric) | $0.10 |
| `dhan-depth-new-contract-blank` alarm (metric math over 2 metrics) | $0.20 |
| **Total** | **~$1.30/mo** (the operator's figure was ~₹40 × 3 ≈ $1.40) |

**Budget position, read live 2026-09-25, not inherited.** September: actual
**$154.24**, forecast **$192.79**, limit **$225** (the one-month Quote 23
ceiling). October returns to **$150**, enforced in code by
`effective_budget_kill_usd`. The October projection is already about $150 before
tax, so this change adds about 0.9% to a month that is projected at the line
without it.

**§2.3n's lever rule is NOT satisfied.** No lever is taken here. The operator
authorized the spend knowing the price. The October overrun is a separate open
decision, and it existed before this change. The largest recorded lever is still
the gp3 IOPS/throughput revert (−$34.20/mo). That lever has a tick-loss
consequence, so it remains the operator's call.

**What is NOT claimed.** That the three thresholds are measured-optimal (see
§2.6). That these alarms reduce cost or risk; they only make delay visible.

## COST NOTE 2026-09-29 — raw WAL frames to S3, no expiry, versioning on (+$6–12/mo, Assumed)

**Authorization:** operator Quotes 27 + 28, 2026-09-29, recorded verbatim in
`docs/claude-rules-full/project/daily-universe-scope-expansion-2026-05-27.md`
("NOTHING IS EVER MISSED OR DELETED"). That section says this cost is "Recorded
in `aws-budget.md`"; it was not, until this note (added 2026-10-01, Item 48 of
`active-plan-feed-hardening.md`).

| Item | Basis | Cost |
|---|---|---:|
| Raw WAL segments in `s3://tv-prod-cold/raw-frames/` (ITEM 45e) | MEASURED input on the box 2026-09-29: 25.0 GB raw per session, gzip-1 ratio 0.46, so about 11.5 GB per session and about 250 GB per month, tiered to Deep Archive after 30 days | ~$6–12/mo in year one |
| S3 expiration removed, versioning enabled on `tv-prod-cold` (ITEM 45f) | existing objects stop expiring; overwritten or deleted objects keep a prior version | included above; grows each year |

**Status on 2026-10-01: NOT YET SPENT.** Neither 45e nor 45f has landed (no
`raw-frames/` uploader exists and `main.tf` still carries
`expiration { days = 1825 }`), so October pays nothing for this yet.

**UPDATED 2026-10-01 (later the same day) — 45f has landed.** `main.tf` now
carries no expiration on `tv-prod-cold`, versioning is `Enabled`, and
`raw-frames/` moves to Deep Archive after 30 days. Its own cost this month is
close to nothing: no object in the bucket is near five years old, and a
version is kept only when an object is overwritten or deleted, which today
happens only to per-commit deploy binaries under unique keys. The raw-frames
line above still costs nothing until the 45e uploader exists.

**What is NOT claimed.** The figure is Assumed until one month is billed, as the
full rule file requires. It does not fit inside the $150 October line, which
was already projected at about $150 before this (COST NOTE 2026-09-25); if the
forecast goes over, that is a separate dated quote, per Quote 27's own
"What this does NOT change" row.

## COST NOTE 2026-10-01 — one order-audit loss counter shipped (+$0.30/mo)

**Authorization:** the operator's standing go-ahead of 2026-10-01 ("don't block
anything, everything is good to go ahead") and the zero-missing-data
requirement of the same day, applied to plan item PR42 of
`active-plan-audit-fixes-2026-09-26.md`.

| Item | Cost |
|---|---:|
| `tv_order_audit_chain_lost_total` EMF name | $0.30 |
| Sixth leg on the existing `order-audit-chain-loss` metric-math alarm | ~$0.10 |
| **Total** | **~$0.40/mo** |

Three SEBI-row losses reached no alarm: P&L audit rows discarded, leg P&L rows
discarded, and order-push updates skipped by a consumer that fell behind. They
share ONE new counter, labelled by `source`, instead of three EMF names: the
agent folds the label into one summed series, the alarm needs only the sum,
and each arm's coded log line names the source. Three names would have cost
$0.90.

**§2.3n's lever rule is NOT met.** No lever is taken. October is projected at
about the $150 line before this (COST NOTE 2026-09-25); this adds about 0.3%.

## COST NOTE 2026-10-04 — five data-at-risk pages over ten counters (+$3.50–4.00/mo)

**Authorization:** the operator tapped "Page me" on the 2026-10-04 decision
card, which named these counters and priced them at about $3 to $4 a month.
Recorded in `dhan-rest-only-noise-lock-2026-07-14.md` §2.9 before the
terraform, per the rule-file-first law.

| Item | Cost |
|---|---:|
| 10 EMF names (3 cloud upload, 3 prune refused for no copy, order-update broadcast drops, log lines dropped, tick and depth inline fallback) | $3.00 |
| 5 alarms (two 3-leg composites, one 2-leg composite, two single) | $0.50, or $1.00 if billed per referenced metric |
| **Total** | **$3.50–4.00/mo** |

**Budget position: NOT read live.** The session that wrote this had no
read-only AWS key. The October ceiling is $150 (Quote 23) and the 2026-09-25
note projected October at about that line before this change, so this adds
about 2.5% to a month already projected at the line.

**§2.3n's lever rule is NOT met.** No lever is taken. The operator chose the
spend knowing the price.

## COST NOTE 2026-10-05 — six loss-group pages over 55 counters (+$2.40/mo)

**Authorization:** the operator tapped "Turn on" on the 2026-10-05 decision
card ("Turn on the six extra phone alarms (H1) and the N3 counters?"), whose
consequence priced the change at about $2.40 a month. Recorded in
`dhan-rest-only-noise-lock-2026-07-14.md` §2.10 before the terraform, per the
rule-file-first law.

| Item | Cost |
|---|---:|
| 6 derived metrics (one `tv_loss_*` per group, `host` dimension) | $1.80 |
| 6 alarms | $0.60 |
| 55 log metric filters on `/tickvault/<env>/metrics` | $0.00 |
| EMF names added | 0 |
| **Total** | **$2.40/mo (upper bound)** |

Derived metrics bill only for hours with datapoints; the seeded counters
publish a zero every scrape while the box runs, so the box's running hours set
the real figure, at or under the line above.

**Budget position: NOT read live.** The session that wrote this could not run
a CloudWatch or Cost Explorer read. The standing ceiling is $150 from October
(Quote 23); this adds about 1.6% of it. Against the operator's ₹15,000 cap,
$2.40 is about ₹205 at ~₹85/$ (Assumed rate).

**§2.3n's lever rule is NOT met.** No lever is taken. The operator chose the
spend knowing the price.

## COST NOTE 2026-10-10 — log-drop page narrowed to the shipped sinks (+$0.30/mo, net $0 after stage 3)

**Authorization:** `dhan-rest-only-noise-lock-2026-07-14.md` §2.9-i, recorded
before the terraform, per the rule-file-first law. It narrows the existing
`tv-<env>-log-lines-dropped` page (§2.9) to the two log files shipped to
CloudWatch; it adds no page.

| Item | Cost |
|---|---:|
| 1 filter-derived metric `tv_log_lines_dropped_shipped_total` (`host` dimension) | $0.30 |
| 1 log metric filter on `/tickvault/<env>/metrics` | $0.00 |
| Alarms added | 0 |
| **Stage 1 total** | **+$0.30/mo (upper bound)** |
| Stage 3: `tv_log_lines_dropped_total` leaves the EMF selector | −$0.30 |
| **Net after stage 3** | **$0** |

If stage 3 is skipped, the +$0.30 stays. Derived metrics bill only for hours
with datapoints; both sliced labels are seeded at 0 at boot, so the box's
running hours set the real figure. Metric filters on the metrics log group go
from 60 to 61 of the 100 AWS allows per log group.

**Budget position: NOT read live.** The session that wrote this had no AWS
read. The standing ceiling is $150 (Quote 23); +$0.30 is 0.2% of it, and the
net after stage 3 is zero.

**§2.3n's lever rule is NOT met.** No lever is taken; the change is net zero
once complete.

## COST NOTE 2026-10-11 — S3 log export and 14 more loss-page counters (Assumed, at most about $5/mo)

**Authorization:** the owner tapped "Logs and alarms" on the card "Prepare
which AWS cost changes from the audit as code?", option "I write the S3 log
export and fold the uncovered counters into the existing loss pages; no
standby." (2026-10-11 10:26 UTC). Recorded in
`dhan-rest-only-noise-lock-2026-07-14.md` §2.10-a before the terraform, per
the rule-file-first law. The export is a data copy, not a page.

| Item | Cost |
|---|---:|
| 14 more log metric filters on `/tickvault/<env>/metrics` (61 to 75 of 100) | $0.00 |
| Derived metrics, alarms and EMF names added | 0 |
| 2 Firehose streams, app and Lambda logs to `s3://tv-<env>-cold/logs/` | at most about $4.70 (Assumed) |
| S3 Standard storage for the copied logs, growing each month | about $0.40 more each month (Assumed) |
| 1 log group for Firehose delivery errors (14-day retention) | about $0 (written only on a failure) |
| **Total** | **at most about $5/mo in the first month (Assumed)** |

**How the Firehose figure is bounded (Assumed, not measured).** Firehose bills
per GB it receives, each record rounded up to 5 KB, at about $0.029/GB
(us-east-1 list price; the Mumbai price was not read). The account-wide
`logs-ingestion-runaway` alarm pages above 5 GiB a day, so the copied volume
stays under about 161 GB a month unless that alarm is already firing. 161 GB
at $0.029 is about $4.70. The real volume is far lower, because the metrics
scrape group (the biggest) is not exported and the records arrive gzipped.
No normal-day volume was read.

**How the S3 figure is bounded (Assumed).** The copies stay gzipped, assumed
about a tenth of the ingested bytes, so at most about 16 GB a month at about
$0.025/GB-month. Nothing is deleted (Quote 27), so this line grows by about
that much each month until a lifecycle transition is approved.

**Budget position: NOT read live.** The session that wrote this had no AWS
read. The standing ceiling is $150 (Quote 23); the upper bound above is about
3% of it.

**§2.3n's lever rule is NOT met.** No lever is taken. The owner chose the
change knowing it adds an S3 copy.

## COST NOTE 2026-10-21 — the box stays up after the close until the day's data is in the database (Quote 31, +$0–6/mo, Assumed)

**Authorization:** operator Quote 31 (2026-10-21), recorded in
`daily-universe-scope-expansion-2026-05-27.md` §0 before any code: *"until or
unelss movign all tehse dtaa to db never evr shut down"*. The schedule
08:30–17:30 IST becomes 08:30 until the drain hold is released, never past
07:30 IST the next morning. Disk throughput is NOT raised (the owner declined
it: *"why raisign budget limit spee"*).

| Item | Cost |
|---|---:|
| Extra r8g.xlarge hours after 17:30 (about $0.19/h, from the 13 Oct record) | $0 on an evening with nothing left; ~$0.40 an evening at 2 h (Assumed) |
| SSM writes of the hold (Standard parameter, one every 5 min while held) | $0.00 |
| Lambda invocations (the 17:30 stop now runs through the start watchdog) | $0.00 |
| Alarms, metrics, filters, EMF names added | 0 |
| **Total** | **$0 to ~$6/mo (Assumed: 0–3 h on ~22 trading evenings)** |

**Budget position, read live 2026-10-21 (Cost Explorer, Verified):** October
1–20 is **$119.20** (estimated). Daily cost 13–20 Oct: $6.06, $5.52, $5.49,
$5.53, $3.27 (Sat), $3.30 (Sun), $5.52, $4.89 (the holiday morning stop).
Projection at that rate with NO extra hours: 8 more weekdays × ~$5.5 + 3
weekend days × ~$3.3 ≈ $54, so **October lands near $173, above the $170 stop
(Assumed; the tax line may be trued up at month end).** The longer evenings add
about $0.19 per held hour on top. The $170 budget stop is NOT gated by the hold
(Quote 31), so if October crosses it the box stops for the rest of the month,
hold or no hold. This is reported to the owner, not acted on: raising the kill
line needs its own dated quote.

**§2.3n's lever rule is NOT met.** No lever is taken.
