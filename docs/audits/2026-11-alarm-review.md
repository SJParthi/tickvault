# CloudWatch alarm and metric review — 2026-11-11 (operator Quote 53)

> **⚠ UPDATED 2026-12-30 (operator Quote 73 PR 2 / Wave 54 — 10-alarm AWS Free Tier, `$0.00/mo`):** With Wave 53 PR 1 pausing non-core tiers (`subscribe_mcx = false`, equities/stock-F&O/SENSEX-options paused) and Quote 73E approving the sub-₹2,500/mo stack (`$27/mo` cap from Jan 2027), Terraform now declares **EXACTLY 10 AWS Free-Tier CloudWatch alarms** (9 resource blocks = 8 singletons + 1 `for_each` of size 2 = **`$0.00/mo`**): `#1 instance-status-failed`, `#2 system-status-failed`, `#3 disk-used-high` (**threshold lowered `90% → 85%`** for 40 GB gp3 = ~6 GB runway), `#4 questdb-disconnected`, `#5 questdb-wal-suspended`, `#6 dhan-no-ticks-flowing`, `#7 errcode-data-loss` (unified over all 20 non-`PROC-01` free sparse coded-error log filters), `#8 errcode-proc-01`, `#9 hard-stop-guard-not-invoked`, and `#10 start-watchdog-not-invoked`. The other 53 alarms previously kept under Quotes 53/66 are retired in Terraform and marked `REMOVE` below (with Quote 73 rationale); all 21 free sparse coded-error log filters, 75 loss-group counters, and local `/metrics` remain intact. `deploy/aws/cloudwatch-agent.json` EMF is pruned `9 → 3` gauges (`tv_questdb_disconnected_seconds`, `tv_questdb_wal_suspended_tables`, `tv_dhan_feed_last_tick_age_secs`), and `raw-frames/` transitions directly `Standard → DEEP_ARCHIVE` at 30 days (`id = "raw-frames-deep-archive"`, Day-1 `GLACIER_IR` removed, zero expiration). Historical Quote 53/66 sections below are retained as dated audit history.

> **⚠ CORRECTED 2026-12-24:** "zero paging lost" in the Quote 66 `errcode-*` rows below is not exact. The filters of one group write one metric read by one alarm, and an alarm sends a message only when it changes state. While a group is already red, a code that logs once (`DHAN-FEED-TIME-01`, `CLOCK-SKEW-01`, `PROC-01`) sends nothing; its log line is still there. Not seen to happen as of this date. Giving those codes their own alarm again needed an owner decision; the owner approved it on 2026-12-25 (noise lock §2.26 row 3), and each of the three has its own alarm again on its existing filter.

**Authority:** operator Quote 53 (2026-11-11), recorded in
`docs/claude-rules-full/project/daily-universe-scope-expansion-2026-05-27.md`.
The owner ticked "Cut alarms 93 → ~30 (Recommended)", "Trim CloudWatch metrics
(Recommended)", "Cheaper S3 class for old raw frames (Recommended)" and "Delete
the CloudWatch dashboard", and chose "No, keep $75 stop for now (Recommended)".
Quote 53 is headed "FROM DECEMBER": apply this change on or after 1 December
2026 (or earlier only with the owner's go-ahead).

**KEPT list (binding, Quote 53):** every data-loss and loss-group page, the
lane-down / socket-parked / ticks-dropped live-lane pages, the token pages, the
budget pages, the disk-full and QuestDB-down pages, the cross-verification
pages. Every REMOVE row below says what still covers the failure.

## Result

| | Before | After |
|---|---|---|
| Alarm resources in terraform (prod, count-gated depth minter alarms excluded) | 119 | 82 |
| Coded-error (`errcode-*`) map entries | 22 | 18 |
| EMF metric names shipped to CloudWatch | 109 + 1 class series | 46 |
| CloudWatch agent host metrics (disk, memory, CPU) | 3 | 1 (disk) |
| Metric filters removed with their alarm | — | 1 (`preopen_ready`) |
| CloudWatch dashboard | 1 | 0 |

**Honest gap against the owner's "~30":** 82 alarms remain. Reaching about 30
would mean removing alarms on the KEPT list (for example the twelve separate
data-loss pages in `live-lane-alarms.tf`), which Quote 53 forbids. The second
table at the end lists the alarms kept only by a broad reading of "data loss"
and "live lane"; the owner can approve removing any of them with a fresh dated
quote.

## Corrections after the first draft's review (2026-11-11)

The first draft removed 44 alarms. Its review found five of them were the only
page for a failure on the KEPT list, and one stated date was not enforced. A
second review found two more (the boot-heartbeat gate), one wrong cover, and
that the date gate did not cover the metric half:

| Item | Finding | Now |
|---|---|---|
| `errcode-stream-silent` (+ its two schema filters) | errors.jsonl and app.log ship to the same log group, so `app-log-ingestion-silent` cannot see errors.jsonl alone stop; every KEPT `$.code` page would go dark with no page (noise lock §2.3s REJECTs this exact removal) | KEPT |
| `live-universe-fallback` | Also counts `truncated_to_capacity`, `artifact_unreadable`, `artifact_unparseable`, `no_usable_widening`; the universe-collapse filter matches only `fell_back_to_indices` | KEPT |
| `tick-spill-quarantined` | A whole quarantined tick file is missing from QuestDB; no other page counts whole files | KEPT |
| `wal-suspension-probe-blind` | The only blind detector left for the kept `questdb-wal-suspended` | KEPT (`questdb-wal-probe-failed` and the WAL-SUSPEND-01 filter stay removed) |
| `deploy-provenance-blind` | Without it the kept `binary-sha-stale` reads OK when it does not know | KEPT |
| `disk-used-high`, `spill-dir-free-low` descriptions | Pointed at the removed `disk-fill-rate-high` as the early warning | Reworded: no trend alarm warns days ahead |
| "From December" | `terraform-apply.yml` applies on every push to main, so a November merge applied in November | `terraform_data.quote53_not_before_december` in `main.tf` refuses any plan before 2026-12-01 00:00 IST unless `quote53_early_apply_approved` is set true with the owner's dated go-ahead. Risk: while it holds, every terraform apply fails, not only this one; merge on or after 1 December. |
| "From December", the metric half (second review) | `deploy-aws.yml` copies `deploy/aws/cloudwatch-agent.json` to the box on every merge that touches it, and every morning boot copies the repo copy, with no terraform in either path. A November merge would have stopped shipping the trimmed metrics in November while the terraform gate kept every alarm that reads them, so about 18 of them would sit green on missing data all month (`notBreaching`), the deaf-socket page among them | Test 9 of the guard fails the build while the trimmed agent config is in the tree before 2026-12-01 00:00 IST, unless the same `quote53_early_apply_approved` switch is set true. So this change cannot merge before 1 December (All Green), and a November merge cannot apply either half. |
| `boot-heartbeat-gate-errors`, `boot-heartbeat-gate-not-invoked` (second review) | The kept `boot-heartbeat-missing` ships disarmed and only this gate arms it; with both removed, a failing or dropped gate left it off unseen, and the first page was the liveness page after 09:20 IST | KEPT (both back in terraform, the gate list and the Muhurat skip list) |
| `wal-replay-restore-failed` cover (second review) | The row said "nothing deleted"; the November 11 code could archive a segment unread after a failed restore | Still removed: its page is the coded `WS-SPILL-02` ERROR at the same site, matched by the kept `errcode-ws-spill-02`. Test 10 pins that link. |
| `dhan-worst-socket-deaf` cover (audit, 2026-12-24) | The row says a deaf socket silences its instruments and `RISK-GAP-03` pages at 1%. False for a socket carrying only options: an option that has ticked never counts toward that page | Still removed, so such a socket has NO page today, only a log line (`source = "socket_deaf"`). Paging it was an open owner decision. **Since 2026-12-25** (noise lock §2.26 row 2) a main-feed connection silent for 600 s in the session pages once per outage through `RISK-GAP-03` (`errcode-live-feed`); a depth-20 one is still only a log line |

Pinned by `crates/common/tests/quote53_alarm_review_cover_guard.rs`.

Re-count with:

```
grep -c '^resource "aws_cloudwatch_metric_alarm"' deploy/aws/terraform/*.tf
```

## Every alarm, one row each

Coded-error alarms (`errcode-*`) come from the `error_code_alerts` map in
`error-code-alarms.tf`; removing a map entry removes its metric filter and its
alarm together.

| Alarm | File | What it watches | Decision | Plain reason |
|---|---|---|---|---|
| `tv-<env>-instance-status-failed` | alarms.tf | EC2 instance status check | KEEP | **Quote 73 Slot #1 (Free Tier):** carries the EC2 `reboot` action that restarts a hung instance; not just a page. |
| `tv-<env>-system-status-failed` | alarms.tf | EC2 system (host) status check | KEEP | **Quote 73 Slot #2 (Free Tier):** carries the EC2 `recover` action that moves the box off failed hardware; not just a page. |
| `tv-<env>-cpu-high-5min` | alarms.tf | CPU above 90% for 5 min | REMOVE | Capacity signal, not loss. A stalled hot path is still paged by `tv-<env>-errcode-data-loss` (`HOT-PATH-STALL-01`). |
| `tv-<env>-ebs-write-latency-high` | alarms.tf | Disk write latency above 50 ms | REMOVE | Performance signal, not loss. A disk that stalls the feed still shows via `tv-<env>-errcode-data-loss` (`HOT-PATH-STALL-01`). |
| `tv-<env>-network-out-runaway` | alarms.tf | Outbound network bytes | REMOVE | Cost signal; the budget stop (`$80` Dec 2026 / `$27` from Jan 2027) bounds any runaway, and `hard-stop-guard-not-invoked` is kept. |
| `tv-<env>-questdb-disconnected` | app-alarms.tf | QuestDB unreachable | KEEP | **Quote 73 Slot #4 (Free Tier):** QuestDB-down page (reads kept EMF gauge `tv_questdb_disconnected_seconds`). |
| `tv-<env>-token-remaining-low` | app-alarms.tf | Dhan token under 4 h left | REMOVE | Removed 2026-12-30 (Quote 73, 10-alarm Free Tier): token invalidation and remint failure still page through `tv-<env>-errcode-data-loss` (`DH-901`, `AUTH-GAP-04`, `AUTH-GAP-05`) and `dhan-no-ticks-flowing`. |
| `tv-<env>-orders-rejected` | app-alarms.tf | Order rejections | REMOVE | No real orders are placed (paper mode, `dry_run`). |
| `tv-<env>-clock-skew-high` | app-alarms.tf | Clock skew above 1 s | REMOVE | Boot refuses to start on skew above 2 s (`BOOT-03`), which still pages via `tv-<env>-errcode-data-loss` (along with `CLOCK-SKEW-01`). |
| `tv-<env>-disk-used-high` | app-alarms.tf | Root disk above 85% | KEEP | **Quote 73 Slot #3 (Free Tier):** disk-full page; threshold lowered `90% → 85%` on 2026-12-30 for 40 GB gp3 (~6 GB runway). |
| `tv-<env>-disk-fill-rate-high` | app-alarms.tf | Disk filling faster than 4 points a day | REMOVE | Early warning only; `disk-used-high` (85%) and `errcode-data-loss` (`STORAGE-GAP-05`) stay. |
| `tv-<env>-disk-watcher-respawn` | app-alarms.tf | Disk watcher task restarting | REMOVE | Supervised respawn, nothing lost; `disk-used-high` stays. |
| `tv-<env>-mem-used-high` | app-alarms.tf | Host memory above 80% | REMOVE | Capacity signal; an out-of-memory kill is still paged by `tv-<env>-errcode-proc-01` (Slot #8). Its host metric is no longer shipped. |
| `tv-<env>-spill-dir-free-low` | app-alarms.tf | Free disk at or under 20 GiB | REMOVE | Removed 2026-12-30 (Quote 73, 10-alarm Free Tier): redundant on a 40 GB gp3 volume where `disk-used-high` (lowered `90% → 85%`, Slot #3) and `STORAGE-GAP-05` (via `errcode-data-loss`) cover disk exhaustion. |
| `tv-<env>-questdb-wal-suspended` | app-alarms.tf | QuestDB tables not applying their WAL | KEEP | **Quote 73 Slot #5 (Free Tier):** QuestDB WAL-suspended page (reads kept EMF gauge `tv_questdb_wal_suspended_tables`). |
| `tv-<env>-questdb-wal-apply-lag` | app-alarms.tf | QuestDB apply backlog | REMOVE | Lag, not loss; rows catch up on their own. A suspended table is still paged by `questdb-wal-suspended` (Slot #5). |
| `tv-<env>-questdb-wal-probe-failed` | app-alarms.tf | The WAL probe itself failing | REMOVE | A QuestDB that is down is paged by `questdb-disconnected` (Slot #4); WAL suspension by `questdb-wal-suspended` (Slot #5). |
| `tv-<env>-api-auth-failed` | auth-failed-alarm.tf | 25+ bad API passwords in 5 min | REMOVE | Removed 2026-12-30 (Quote 73, 10-alarm Free Tier): free sparse metric filter kept intact; local logs & rate-limiting remain active. |
| `tv-<env>-boot-heartbeat-missing` | boot-heartbeat-alarm.tf | App did not finish booting by the morning | REMOVE | Removed 2026-12-30 (Quote 73, 10-alarm Free Tier): a dead morning boot is caught by `dhan-no-ticks-flowing` (Slot #6, `missing = breaching` during market hours) and `BOOT-02`/`BOOT-03` via `errcode-data-loss` (Slot #7). |
| `tv-<env>-boot-heartbeat-gate-errors` | boot-heartbeat-alarm.tf | The boot-heartbeat gate Lambda failing | REMOVE | Removed 2026-12-30 (Quote 73, 10-alarm Free Tier) together with `boot-heartbeat-missing`; `tv_boot_heartbeat_open`/`close` crons disabled and `ALARM_NAME = ""`. |
| `tv-<env>-boot-heartbeat-gate-not-invoked` | boot-heartbeat-alarm.tf | The boot-heartbeat gate not running | REMOVE | Removed 2026-12-30 (Quote 73, 10-alarm Free Tier) together with `boot-heartbeat-missing` and its disabled gate crons. |
| `tv-<env>-hard-stop-guard-errors` | budget-guards.tf | The hourly hard-stop guard failing | REMOVE | Removed 2026-12-30 (Quote 73, 10-alarm Free Tier): `hard-stop-guard-not-invoked` (Slot #9) stays live plus the native AWS Budgets 100% EC2 stop action. |
| `tv-<env>-daily-budget-digest-errors` | budget-guards.tf | The daily spend digest failing | REMOVE | Removed 2026-12-30 (Quote 73, 10-alarm Free Tier): a missing daily Telegram digest is immediately visible to the operator; `hard-stop-guard-not-invoked` (Slot #9) protects spend enforcement. |
| `tv-<env>-hard-stop-guard-not-invoked` | budget-guards.tf | The hard-stop guard not running | KEEP | **Quote 73 Slot #9 (Free Tier):** budget kill-switch did-it-run page (detects dropped EventBridge schedule on the hourly spend guard). |
| `tv-<env>-daily-budget-digest-not-invoked` | budget-guards.tf | The daily spend digest not running | REMOVE | Removed 2026-12-30 (Quote 73, 10-alarm Free Tier): a missing daily Telegram spend digest is self-evident; `hard-stop-guard-not-invoked` (Slot #9) guards the hard stop. |
| `tv-<env>-budget-killswitch-errors` | budget-killswitch-lambda.tf | The budget kill-switch failing | REMOVE | Removed 2026-12-30 (Quote 73, 10-alarm Free Tier): the hourly `hard-stop-guard` (protected by Slot #9) and native AWS Budgets EC2 stop provide redundant kill protection. |
| `tv-<env>-cold-backup-failing` | data-at-risk-alarms.tf | Raw frames not reaching S3 | REMOVE | Removed 2026-12-30 (Quote 73, 10-alarm Free Tier): free sparse filter & local counter kept intact; uncopied local files are never pruned and trigger `disk-used-high` (85%, Slot #3) + `STORAGE-GAP-05` (`errcode-data-loss`). |
| `tv-<env>-disk-kept-not-backed-up` | data-at-risk-alarms.tf | Old files kept because they have no S3 copy | REMOVE | Nothing is lost (files are kept); disk growth is paged by `disk-used-high` (85%, Slot #3) and `STORAGE-GAP-05` (`errcode-data-loss`). |
| `tv-<env>-order-update-dropped` | data-at-risk-alarms.tf | Order updates reaching no consumer | REMOVE | Consolidated 2026-12-03 (Quote-53 Tier-2) into `loss-group-alarms.tf`; `order-path-dropped` subsequently retired under Quote 73 (paper mode `dry_run = true`). |
| `tv-<env>-log-lines-dropped` | data-at-risk-alarms.tf | Log lines dropped | REMOVE | Removed 2026-12-30 (Quote 73, 10-alarm Free Tier): free sparse filter & local counter kept intact on `/metrics`. |
| `tv-<env>-feed-thread-wrote-to-disk` | data-at-risk-alarms.tf | Feed thread writing a rescue file itself | REMOVE | Nothing is lost (rows written); a stall it causes is paged by `errcode-data-loss` (`HOT-PATH-STALL-01`). |
| `tv-<env>-binary-sha-stale` | deploy-watchdog-lambda.tf | Running binary a day behind main | REMOVE | Removed 2026-12-30 (Quote 73, 10-alarm Free Tier): watchdog Lambda still logs SHA mismatches without billing a paid CloudWatch alarm. |
| `tv-<env>-deploy-watchdog-errors` | deploy-watchdog-lambda.tf | The deploy watchdog failing | REMOVE | Not on the trading or money path; `binary-sha-stale` also retired under Quote 73. |
| `tv-<env>-deploy-watchdog-not-invoked` | deploy-watchdog-lambda.tf | The deploy watchdog not running | REMOVE | Same as the row above. |
| `tv-<env>-deploy-provenance-blind` | deploy-watchdog-lambda.tf | Watchdog could not compare binaries | REMOVE | Removed 2026-12-30 (Quote 73, 10-alarm Free Tier) together with `binary-sha-stale` (free sparse filter kept intact). |
| `tv-<env>-dhan-depth-token-minter-errors` | dhan-depth-token-minter-lambda.tf | Depth-account token mint failing | REMOVE | Removed 2026-12-30 (Quote 73, 10-alarm Free Tier): depth sockets are OFF (`depth_sockets_enabled = false`). |
| `tv-<env>-dhan-depth-token-minter-not-invoked` | dhan-depth-token-minter-lambda.tf | Depth-account token mint not running | REMOVE | Removed 2026-12-30 (Quote 73, 10-alarm Free Tier): depth sockets are OFF (`depth_sockets_enabled = false`). |
| `tv-<env>-dhan-token-minter-errors` | dhan-token-minter-lambda.tf | Daily Dhan token mint failing | REMOVE | Removed 2026-12-30 (Quote 73, 10-alarm Free Tier): failed mints still page via `errcode-data-loss` (`DH-901`, `AUTH-GAP-04`, `AUTH-GAP-05`) and `dhan-no-ticks-flowing` (Slot #6). |
| `tv-<env>-dhan-token-minter-not-invoked` | dhan-token-minter-lambda.tf | Daily Dhan token mint not running | REMOVE | Removed 2026-12-30 (Quote 73, 10-alarm Free Tier): an expired token surfaces immediately via `errcode-data-loss` (`DH-901`/`AUTH-GAP-05`) and `dhan-no-ticks-flowing` (Slot #6). |
| `tv-<env>-eventbridge-dlq-depth` | eventbridge-dlq.tf | Daily start or stop schedule dead-lettered | REMOVE | A missed start is paged by `start-watchdog-not-invoked` (Slot #10) and `dhan-no-ticks-flowing` (Slot #6); a missed stop by `hard-stop-guard-not-invoked` (Slot #9). |
| `tv-<env>-errcode-stream-silent` | error-code-alarms.tf | Coded ERROR stream gone flat | REMOVE | Removed 2026-12-30 (Quote 73, 10-alarm Free Tier): both free sparse schema metric filters (`log_schema_flat_errors`, `log_schema_nested_errors`) stay intact while paid alarm is retired to fit the 10-alarm Free Tier. |
| `tv-<env>-preopen-ready-late` | error-code-alarms.tf | Pre-open subscription finished late | REMOVE | Late, not lost; a lane that never comes up is paged by `dhan-no-ticks-flowing` (Slot #6). |
| `tv-<env>-errcode-recoverable` | error-code-alarms.tf | Recoverable coded errors (DH-901, AUTH-GAP-04, STORAGE-GAP-05) | REMOVE | Consolidated 2026-12-30 (Quote 73, 10-alarm Free Tier) into `tv-<env>-errcode-data-loss` (Slot #7; all 3 free sparse log filters kept intact). |
| `tv-<env>-errcode-data-loss` | error-code-alarms.tf | Unified coded errors (all 20 non-PROC-01 free sparse log filters) | KEEP | **Quote 73 Slot #7 (Free Tier):** unified coded-error alarm (`300s`, `3/1`, `ok_recovery=false`) aggregating all 20 non-`PROC-01` free sparse log filters (`AGGREGATOR-DROP/STALL-01`, `HOT-PATH-02/STALL-01`, `WS-SPILL-01/02`, `STORAGE-GAP-05`, `DH-901`, `AUTH-GAP-04/05`, `BOOT-02/03`, `OMS-GAP-06`, `RISK-GAP-03`, `CLOCK-SKEW-01`, `DHAN-FEED-TIME-01`, and `WS-GAP-03` universe/xverify). |
| `tv-<env>-errcode-spill-deferral` | error-code-alarms.tf | WAL spill / replay-deferral coded errors (WS-SPILL-01, WS-SPILL-02) | REMOVE | Consolidated 2026-12-30 (Quote 73, 10-alarm Free Tier) into `tv-<env>-errcode-data-loss` (Slot #7; both free sparse filters `ws-spill-01`/`ws-spill-02` kept intact and unnarrowed). |
| `tv-<env>-errcode-live-feed` | error-code-alarms.tf | Live-feed stall / silence coded errors (AGGREGATOR-STALL-01, HOT-PATH-STALL-01, RISK-GAP-03) | REMOVE | Consolidated 2026-12-30 (Quote 73, 10-alarm Free Tier) into `tv-<env>-errcode-data-loss` (Slot #7; all 3 free sparse filters kept intact). |
| `tv-<env>-errcode-boot-auth-oms` | error-code-alarms.tf | Boot / remint / OMS coded errors (AUTH-GAP-05, BOOT-02, BOOT-03, OMS-GAP-06) | REMOVE | Consolidated 2026-12-30 (Quote 73, 10-alarm Free Tier) into `tv-<env>-errcode-data-loss` (Slot #7; all 4 free sparse filters kept intact). |
| `tv-<env>-errcode-universe-xverify` | error-code-alarms.tf | Universe collapse & EOD cross-verify coded errors (WS-GAP-03 collapse + xverify vacuous/failed/diverged) | REMOVE | Consolidated 2026-12-30 (Quote 73, 10-alarm Free Tier) into `tv-<env>-errcode-data-loss` (Slot #7; all 4 free sparse filters kept intact). |
| `tv-<env>-errcode-hot-path-02` | error-code-alarms.tf | HOT-PATH-02 (rows dropped or table without DEDUP) | REMOVE | Consolidated 2026-12-14 (Quote 66) and kept under Quote 73 in `tv-<env>-errcode-data-loss` (filter `hot_path_02` kept intact). |
| `tv-<env>-errcode-dh-901` | error-code-alarms.tf | DH-901 token invalid | REMOVE | Consolidated into `tv-<env>-errcode-data-loss` under Quote 73 (was `errcode-recoverable` under Quote 66; filter `dh-901` kept intact). |
| `tv-<env>-errcode-dh-906` | error-code-alarms.tf | DH-906 order error | REMOVE | No real orders are placed (paper mode). |
| `tv-<env>-errcode-auth-gap-04` | error-code-alarms.tf | AUTH-GAP-04 TOTP secret rotated | REMOVE | Consolidated into `tv-<env>-errcode-data-loss` under Quote 73 (was `errcode-recoverable` under Quote 66; filter `auth-gap-04` kept intact). |
| `tv-<env>-errcode-proc-01` | error-code-alarms.tf | PROC-01 out-of-memory kill | KEEP | **Quote 73 Slot #8 (Free Tier):** dedicated OOM-kill alarm (`300s`, `3/1`, `ok_recovery=false`) kept separate from `errcode-data-loss` so kernel OOM kills on 8 GiB `t4g.large` always page distinctly. |
| `tv-<env>-errcode-resource-02` | error-code-alarms.tf | RESOURCE-02 memory at 80% of its ceiling | REMOVE | Early warning; the kill itself is paged by `errcode-proc-01` (Slot #8). |
| `tv-<env>-errcode-aggregator-drop-01` | error-code-alarms.tf | AGGREGATOR-DROP-01 candle permanently lost | REMOVE | Consolidated 2026-12-14 (Quote 66) and kept under Quote 73 in `tv-<env>-errcode-data-loss` (filter `aggregator-drop-01` kept intact). |
| `tv-<env>-errcode-aggregator-stall-01` | error-code-alarms.tf | AGGREGATOR-STALL-01 feed waited on a slow disk | REMOVE | Consolidated into `tv-<env>-errcode-data-loss` under Quote 73 (was `errcode-live-feed` under Quote 66; filter `aggregator-stall-01` kept intact). |
| `tv-<env>-errcode-hot-path-stall-01` | error-code-alarms.tf | HOT-PATH-STALL-01 live path stalled 2 s | REMOVE | Consolidated into `tv-<env>-errcode-data-loss` under Quote 73 (was `errcode-live-feed` under Quote 66; filter `hot-path-stall-01` kept intact). |
| `tv-<env>-errcode-clock-skew-01` | error-code-alarms.tf | CLOCK-SKEW-01 chrony offset > 1 ms for 5 min | REMOVE | Consolidated 2026-12-30 (Quote 73, 10-alarm Free Tier) into `tv-<env>-errcode-data-loss` (Slot #7; free sparse filter `clock-skew-01` kept intact). |
| `tv-<env>-errcode-dhan-feed-time-01` | error-code-alarms.tf | DHAN-FEED-TIME-01 trade times wrong / format reverted / no candles | REMOVE | Consolidated 2026-12-30 (Quote 73, 10-alarm Free Tier) into `tv-<env>-errcode-data-loss` (Slot #7; free sparse filter `dhan-feed-time-01` kept intact). |
| `tv-<env>-errcode-wal-suspend-01` | error-code-alarms.tf | WAL-SUSPEND-01 apply lag or suspension | REMOVE | A suspended table is paged by `questdb-wal-suspended` (Slot #5, kept). |
| `tv-<env>-errcode-auth-gap-05-remint-failed` | error-code-alarms.tf | Forced token re-mint failed | REMOVE | Consolidated into `tv-<env>-errcode-data-loss` under Quote 73 (was `errcode-boot-auth-oms` under Quote 66; filter `auth-gap-05-remint-failed` kept intact). |
| `tv-<env>-errcode-boot-02` | error-code-alarms.tf | BOOT-02 QuestDB boot probe timed out | REMOVE | Consolidated into `tv-<env>-errcode-data-loss` under Quote 73 (was `errcode-boot-auth-oms` under Quote 66; filter `boot-02` kept intact). |
| `tv-<env>-errcode-boot-03` | error-code-alarms.tf | BOOT-03 clock skew blocked boot | REMOVE | Consolidated into `tv-<env>-errcode-data-loss` under Quote 73 (was `errcode-boot-auth-oms` under Quote 66; filter `boot-03` kept intact). |
| `tv-<env>-errcode-oms-gap-06` | error-code-alarms.tf | OMS-GAP-06 paper order runtime respawned | REMOVE | Consolidated into `tv-<env>-errcode-data-loss` under Quote 73 (was `errcode-boot-auth-oms` under Quote 66; filter `oms-gap-06` kept intact). |
| `tv-<env>-errcode-ws-spill-01` | error-code-alarms.tf | WS-SPILL-01 WAL writer disk error | REMOVE | Consolidated into `tv-<env>-errcode-data-loss` under Quote 73 (was `errcode-spill-deferral` under Quote 66; filter `ws-spill-01` kept intact). |
| `tv-<env>-errcode-ws-spill-02` | error-code-alarms.tf | WS-SPILL-02 frame dropped at the WAL | REMOVE | Consolidated into `tv-<env>-errcode-data-loss` under Quote 73 (was `errcode-spill-deferral` under Quote 66; filter `ws-spill-02` kept intact). |
| `tv-<env>-errcode-storage-gap-05` | error-code-alarms.tf | STORAGE-GAP-05 nothing left to reclaim | REMOVE | Consolidated into `tv-<env>-errcode-data-loss` under Quote 73 (was `errcode-recoverable` under Quote 66; filter `storage-gap-05` kept intact). |
| `tv-<env>-errcode-risk-gap-03` | error-code-alarms.tf | RISK-GAP-03 subscribed instruments silent | REMOVE | Consolidated into `tv-<env>-errcode-data-loss` under Quote 73 (was `errcode-live-feed` under Quote 66; filter `risk-gap-03` kept intact). |
| `tv-<env>-errcode-ws-gap-03-universe-collapse` | error-code-alarms.tf | Live feed fell back to 4 indices | REMOVE | Consolidated into `tv-<env>-errcode-data-loss` under Quote 73 (was `errcode-universe-xverify` under Quote 66; filter `ws-gap-03-universe-collapse` kept intact). |
| `tv-<env>-errcode-ws-gap-03-xverify-vacuous` | error-code-alarms.tf | Cross-verification compared nothing | REMOVE | Consolidated into `tv-<env>-errcode-data-loss` under Quote 73 (was `errcode-universe-xverify` under Quote 66; filter `ws-gap-03-xverify-vacuous` kept intact). |
| `tv-<env>-errcode-ws-gap-03-xverify-failed` | error-code-alarms.tf | Cross-verification did not run | REMOVE | Consolidated into `tv-<env>-errcode-data-loss` under Quote 73 (was `errcode-universe-xverify` under Quote 66; filter `ws-gap-03-xverify-failed` kept intact). |
| `tv-<env>-errcode-ws-gap-03-xverify-diverged` | error-code-alarms.tf | Cross-verification found mass divergence | REMOVE | Consolidated into `tv-<env>-errcode-data-loss` under Quote 73 (was `errcode-universe-xverify` under Quote 66; filter `ws-gap-03-xverify-diverged` kept intact). |
| `tv-<env>-errcode-scoreboard-01` | error-code-alarms.tf | SCOREBOARD-01 daily rollup not written | REMOVE | A summary table; raw audit rows stay intact. |
| `tv-<env>-dhan-live-lane-down` | live-lane-alarms.tf | Live lane not carrying data | REMOVE | Removed 2026-12-30 (Quote 73, 10-alarm Free Tier): `dhan-no-ticks-flowing` (Slot #6, `missing = breaching`) pages whenever no tick persists during market hours. |
| `tv-<env>-dhan-socket-parked` | live-lane-alarms.tf | A socket parked for the session | REMOVE | Removed 2026-12-30 (Quote 73, 10-alarm Free Tier): free sparse filter & local counter kept intact; resulting instrument silence or tick halt still pages via `RISK-GAP-03` (`errcode-data-loss`) and `dhan-no-ticks-flowing` (Slot #6). |
| `tv-<env>-ticks-dropped` | live-lane-alarms.tf | Ticks lost before QuestDB | REMOVE | Removed 2026-12-30 (Quote 73, 10-alarm Free Tier): free sparse filter & local counter kept intact; `HOT-PATH-02`/`WS-SPILL-02` still page via `errcode-data-loss` (Slot #7). |
| `tv-<env>-ws-ring-full` | live-lane-alarms.tf | Frame ring refused frames (slots) | REMOVE | Consolidated 2026-12-03 (Quote-53 Tier-2) into `loss-group-alarms.tf`; loss-group alarm retired under Quote 73 while free sparse filter stays intact. |
| `tv-<env>-ws-ring-bytes-full` | live-lane-alarms.tf | Frame ring refused frames (bytes) | REMOVE | Consolidated 2026-12-03 (Quote-53 Tier-2) into `loss-group-alarms.tf`; loss-group alarm retired under Quote 73 while free sparse filter stays intact. |
| `tv-<env>-live-universe-fallback` | live-lane-alarms.tf | Lane not using today's list | REMOVE | Removed 2026-12-30 (Quote 73, 10-alarm Free Tier): free sparse `/metrics` filter and Rust counter stay intact; `WS-GAP-03` universe collapse still pages via `errcode-data-loss` (Slot #7). |
| `tv-<env>-ws-no-alive-connections` | live-lane-alarms.tf | Every socket gone | REMOVE | Removed 2026-12-30 (Quote 73, 10-alarm Free Tier): every-socket-down stops tick persistence and pages via `dhan-no-ticks-flowing` (Slot #6). |
| `tv-<env>-wal-frames-not-recovered` | live-lane-alarms.tf | Replayed frames not recovered | REMOVE | Consolidated 2026-12-03 (Quote-53 Tier-2) into `loss-group-alarms.tf`; loss-group alarm retired under Quote 73 while free sparse filter stays intact. |
| `tv-<env>-dhan-wal-dropped` | live-lane-alarms.tf | Frame missed the WAL | REMOVE | Removed 2026-12-30 (Quote 73, 10-alarm Free Tier): free sparse filter & local counter kept intact; `WS-SPILL-01`/`WS-SPILL-02` still page via `errcode-data-loss` (Slot #7). |
| `tv-<env>-ticks-lost-spill` | live-lane-alarms.tf | Ticks lost after the rescue spill | REMOVE | Removed 2026-12-30 (Quote 73, 10-alarm Free Tier): free sparse filter & local counter kept intact; `HOT-PATH-02`/`WS-SPILL-02` still page via `errcode-data-loss` (Slot #7). |
| `tv-<env>-dhan-no-ticks-flowing` | live-lane-alarms.tf | No tick persisted for 10 min in session | KEEP | **Quote 73 Slot #6 (Free Tier):** primary market-hours live-lane & dead-box page (reads kept EMF gauge `tv_dhan_feed_last_tick_age_secs`, `missing = breaching`, armed/disarmed by market-hours gate). |
| `tv-<env>-dhan-contract-universe-failed` | live-lane-alarms.tf | Option contracts not subscribed | REMOVE | Consolidated 2026-12-03 (Quote-53 Tier-2) into `loss-group-alarms.tf`; loss-group alarm retired under Quote 73 while free sparse filter stays intact. |
| `tv-<env>-tick-spill-replay-failing` | live-lane-alarms.tf | Rescued ticks not draining back | REMOVE | Rows are kept on disk, not lost; disk pressure is paged by `disk-used-high` (85%, Slot #3). |
| `tv-<env>-ticks-spilling` | live-lane-alarms.tf | A tick flush rescued to disk | REMOVE | Nothing lost (the rescue worked); permanent loss pages via `errcode-data-loss` (Slot #7). |
| `tv-<env>-dhan-worst-socket-deaf` | live-lane-alarms.tf | One socket silent for 10 min | REMOVE | A deaf main-feed socket (600 s silent in session) pages once per outage through `RISK-GAP-03` (`source = "socket_deaf"`) via `errcode-data-loss` (Slot #7). |
| `tv-<env>-wal-replay-unknown-magic` | live-lane-alarms.tf | WAL record format unreadable | REMOVE | Consolidated 2026-12-03 (Quote-53 Tier-2) into `loss-group-alarms.tf`; loss-group alarm retired under Quote 73 while free sparse filter stays intact. |
| `tv-<env>-seal-writer-rescued` | live-lane-alarms.tf | Candles escalated to disk | REMOVE | Nothing lost; a real candle loss is paged by `errcode-data-loss` (`AGGREGATOR-DROP-01`, Slot #7). |
| `tv-<env>-aggregator-slots-exhausted` | live-lane-alarms.tf | An instrument refused a candle slot | REMOVE | Consolidated 2026-12-03 (Quote-53 Tier-2) into `loss-group-alarms.tf`; loss-group alarm retired under Quote 73 while free sparse filter stays intact. |
| `tv-<env>-tick-spill-quarantined` | live-lane-alarms.tf | A rescued tick file set aside | REMOVE | Removed 2026-12-30 (Quote 73, 10-alarm Free Tier): free sparse `/metrics` filter and Rust counter stay intact; `HOT-PATH-02` still pages via `errcode-data-loss` (Slot #7). |
| `tv-<env>-wal-catchup-budget-exhausted` | live-lane-alarms.tf | Boot catch-up ran out of time | REMOVE | Nothing lost; segments stay on disk for the next boot. |
| `tv-<env>-offload-writer-shutdown-incomplete` | live-lane-alarms.tf | Writer died with batches at shutdown | REMOVE | Consolidated 2026-12-03 (Quote-53 Tier-2) into `loss-group-alarms.tf`; loss-group alarm retired under Quote 73 while free sparse filter stays intact. |
| `tv-<env>-tick-rescue-abandoned` | live-lane-alarms.tf | Rescue thread missed the shutdown budget | REMOVE | Consolidated 2026-12-03 (Quote-53 Tier-2) into `loss-group-alarms.tf`; loss-group alarm retired under Quote 73 while free sparse filter stays intact. |
| `tv-<env>-wal-spill-shutdown-incomplete` | live-lane-alarms.tf | WAL writer abandoned with frames queued | REMOVE | Consolidated 2026-12-03 (Quote-53 Tier-2) into `loss-group-alarms.tf`; loss-group alarm retired under Quote 73 while free sparse filter stays intact. |
| `tv-<env>-wal-replay-restore-failed` | live-lane-alarms.tf | Deferred WAL segment not moved back | REMOVE | The November 25 replay fix holds the failed pass. The segment stays in `replaying/` until a later pass can recover it. Repeated failures delay replay and need operator attention. The page is kept: the same site logs a coded `WS-SPILL-02` ERROR, which `tv-<env>-errcode-data-loss` (KEPT Slot #7 — `ws-spill-02` filter; was `errcode-spill-deferral` under Quote 66) matches with no source filter. That filter must stay unnarrowed; test 10 of `quote53_alarm_review_cover_guard.rs` pins the site, the filter and this row. |
| `tv-<env>-aggregator-refusal-rate-high` | live-lane-alarms.tf | A quarter of ticks refused a candle bucket | REMOVE | Rows are still written; not loss. |
| `tv-<env>-dhan-ring-dwell-high` | live-lane-alarms.tf | Frames waiting long in the ring | REMOVE | Early warning; stalls page via `errcode-data-loss` (`HOT-PATH-STALL-01`). |
| `tv-<env>-dhan-feed-delay-high` | live-lane-alarms.tf | Index prices arriving a minute late | REMOVE | Delay, not loss (noise lock §2.6 family; note added). |
| `tv-<env>-dhan-main-reconnect-slow` | live-lane-alarms.tf | Main-feed reconnect took 15 s or more | REMOVE | Delay, not loss (noise lock §2.6 family; note added). A dead feed pages via `dhan-no-ticks-flowing` (Slot #6). |
| `tv-<env>-logs-ingestion-runaway` | log-retention.tf | Over 5 GB of logs in a day | REMOVE | Cost signal; the budget stop (`$80` Dec 2026 / `$27` from Jan 2027) and `hard-stop-guard-not-invoked` (Slot #9) bound it. |
| `tv-<env>-app-log-ingestion-silent` | log-retention.tf | App log shipping silent in session | REMOVE | Removed 2026-12-30 (Quote 73, 10-alarm Free Tier): box-down/agent-down during session still pages via `dhan-no-ticks-flowing` (Slot #6, `missing = breaching`) and EC2 status checks (Slots #1–#2). |
| `tv-<env>-partition-archive-failed` | loss-and-retention-alarms.tf | QuestDB partition copy to S3 failing | REMOVE | Nothing is dropped without a verified copy, so data is kept; `disk-used-high` (85%, Slot #3) catches the growth. |
| `tv-<env>-market-data-persistence-loss` | loss-and-retention-alarms.tf | Tick or depth rows did not reach QuestDB | REMOVE | Removed 2026-12-30 (Quote 73, 10-alarm Free Tier): free sparse filter kept intact; permanent data loss still pages via `errcode-data-loss` (`HOT-PATH-02`, `AGGREGATOR-DROP-01`, `WS-SPILL-02`, Slot #7). |
| `tv-<env>-durable-floor-breach` | loss-and-retention-alarms.tf | The WAL itself failed | REMOVE | Removed 2026-12-30 (Quote 73, 10-alarm Free Tier): free sparse filter kept intact; WAL failures still page via `errcode-data-loss` (`WS-SPILL-01`/`WS-SPILL-02`, Slot #7). |
| `tv-<env>-wal-suspension-probe-blind` | loss-and-retention-alarms.tf | WAL probe blind for several polls | REMOVE | Removed 2026-12-30 (Quote 73, 10-alarm Free Tier): `questdb-wal-suspended` (Slot #5) and `questdb-disconnected` (Slot #4) stay live; free sparse filter kept intact. |
| `tv-<env>-market-data-refused` | loss-group-alarms.tf | Loss group: market data refused | REMOVE | Removed 2026-12-30 (Quote 73, 10-alarm Free Tier): all 75 loss-group counters and packed free sparse filters remain live on `/metrics` and CloudWatch Logs; coded loss still pages via `errcode-data-loss` (Slot #7). |
| `tv-<env>-subscription-coverage-lost` | loss-group-alarms.tf | Loss group: contracts with no data | REMOVE | Removed 2026-12-30 (Quote 73, 10-alarm Free Tier): packed free sparse filters & local `/metrics` stay intact; universe collapse and instrument silence still page via `errcode-data-loss` (`WS-GAP-03`, `RISK-GAP-03`). |
| `tv-<env>-audit-rows-lost` | loss-group-alarms.tf | Loss group: audit rows lost | REMOVE | Removed 2026-12-30 (Quote 73, 10-alarm Free Tier): packed free sparse filters & local `/metrics` stay intact. |
| `tv-<env>-durability-sync-failing` | loss-group-alarms.tf | Loss group: disk syncs failing | REMOVE | Removed 2026-12-30 (Quote 73, 10-alarm Free Tier): packed free sparse filters & local `/metrics` stay intact; WAL write errors still page via `errcode-data-loss` (`WS-SPILL-01`). |
| `tv-<env>-order-path-dropped` | loss-group-alarms.tf | Loss group: order path drops | REMOVE | Removed 2026-12-30 (Quote 73, 10-alarm Free Tier): paper mode (`dry_run = true`, `[live_fill] enabled = false`); packed free sparse filters & local `/metrics` stay intact. |
| `tv-<env>-safety-bound-or-monitor-blind` | loss-group-alarms.tf | Loss group: full tables or blind checks | REMOVE | Removed 2026-12-30 (Quote 73, 10-alarm Free Tier): packed free sparse filters & local `/metrics` stay intact. |
| `tv-<env>-market-hours-liveness-missing` | market-hours-liveness-alarm.tf | No tick-age reading in session (dead box) | REMOVE | Removed 2026-12-30 (Quote 73, 10-alarm Free Tier): `dhan-no-ticks-flowing` (Slot #6, `missing = breaching`, armed by the market-hours gate) directly pages on missing tick-age readings during session. |
| `tv-<env>-market-hours-gate-errors` | market-hours-liveness-alarm.tf | The market-hours gate failing | REMOVE | Removed 2026-12-30 (Quote 73, 10-alarm Free Tier): gate Lambda remains active arming `dhan-no-ticks-flowing` (Slot #6) without billing extra gate-meta alarms. |
| `tv-<env>-market-hours-gate-not-invoked` | market-hours-liveness-alarm.tf | The market-hours gate not running | REMOVE | Removed 2026-12-30 (Quote 73, 10-alarm Free Tier): same as the row above. |
| `tv-<env>-market-open-readiness-errors` | market-open-readiness-lambda.tf | The 08:45 readiness pager failing | REMOVE | Early warning; an app that is not up is paged by `dhan-no-ticks-flowing` (Slot #6). |
| `tv-<env>-market-open-readiness-not-invoked` | market-open-readiness-lambda.tf | The 08:45 readiness pager not running | REMOVE | Same as the row above. |
| `tv-<env>-operator-control-errors` | operator-control-lambda.tf | Operator control Lambda failing | REMOVE | It paged nobody (no alarm actions); a failing button shows itself to the operator. |
| `tv-<env>-orders-placed-storm` | order-side-alarms.tf | Order placement storm | REMOVE | Removed 2026-12-30 (Quote 73, 10-alarm Free Tier): no real orders are placed (`dry_run = true`, `sandbox_only_until = "2099-12-31"`, `[live_fill] enabled = false`); free sparse filter kept intact. Must return before any real-money order. |
| `tv-<env>-daily-loss-breach` | order-side-alarms.tf | Daily P&L past the loss limit | REMOVE | Removed 2026-12-30 (Quote 73, 10-alarm Free Tier): paper mode only (`dry_run = true`); free sparse filter kept intact. Must return before any real-money order. |
| `tv-<env>-order-audit-chain-loss` | order-side-alarms.tf | Order audit rows lost | REMOVE | Removed 2026-12-30 (Quote 73, 10-alarm Free Tier): paper mode only (`dry_run = true`); free sparse filter kept intact. Must return before any real-money order. |
| `tv-<env>-questdb-console-front-errors` | questdb-console.tf | QuestDB console front Lambda failing | REMOVE | It paged nobody (no alarm actions); a failing console shows itself to its user. |
| `tv-<env>-questdb-console-proxy-errors` | questdb-console.tf | QuestDB console proxy Lambda failing | REMOVE | Same as the row above. |
| `tv-<env>-seal-writer-dropped` | seal-drop-alarm.tf | Finished candles thrown away | REMOVE | Removed 2026-12-30 (Quote 73, 10-alarm Free Tier): free sparse filter kept intact; permanent candle drops still page via `errcode-data-loss` (`AGGREGATOR-DROP-01`, Slot #7). |
| `tv-<env>-start-watchdog-errors` | start-watchdog-lambda.tf | The start watchdog failing | REMOVE | Removed 2026-12-30 (Quote 73, 10-alarm Free Tier): `start-watchdog-not-invoked` (Slot #10) stays live, and missed morning boot / evening stop are covered by `dhan-no-ticks-flowing` (Slot #6) and `hard-stop-guard-not-invoked` (Slot #9). |
| `tv-<env>-start-watchdog-not-invoked` | start-watchdog-lambda.tf | The start watchdog not running | KEEP | **Quote 73 Slot #10 (Free Tier):** start-watchdog did-it-run page (detects dropped EventBridge schedules on the box starter / stop-checker). |
| `tv-<env>-telegram-drops` | telegram-drop-alarm.tf | Typed Telegram pages dropped | REMOVE | Removed 2026-12-30 (Quote 73, 10-alarm Free Tier): free sparse filter kept intact; all 10 CloudWatch alarms route via SNS independently of in-app typed Telegram drops. |
| `tv-<env>-telegram-webhook-errors` | telegram-webhook-lambda.tf | The Lambda that sends every alarm to Telegram failing | REMOVE | Removed 2026-12-30 (Quote 73, 10-alarm Free Tier): fits inside the 10-alarm Free Tier; webhook errors remain visible in Lambda CloudWatch Logs and missed daily digests are visible to the operator. |
| `tv-<env>-aws-waste-check-not-invoked` | waste-check-lambda.tf | Weekly AWS waste check did not run | REMOVE | Removed 2026-12-30 (Quote 73, 10-alarm Free Tier): weekly Lambda still runs on schedule; spend cap enforced by `hard-stop-guard-not-invoked` (Slot #9) and native AWS Budgets. |

## Metrics shipped to CloudWatch (Quote 53 "Trim CloudWatch metrics")

Rule: CloudWatch receives only the metrics an alarm reads. Every metric stays on
the box's local `/metrics`, and the metrics log group still receives every
scrape, so the loss-group metric filters (which read that log group) are not
touched.

**Delivery, and why this change merges only on or after 1 December:** the agent
config reaches the box with no terraform in the path (`deploy-aws.yml` copies it
on every merge that touches it, and every morning boot copies the repo copy), so
the terraform date gate cannot hold it back. Merged in November, it would stop
shipping these metrics while the gated terraform kept every alarm that reads
them, and those alarms (`notBreaching`) would sit green on missing data.
Test 9 of `quote53_alarm_review_cover_guard.rs` fails the build while the
trimmed config is in the tree before 2026-12-01 00:00 IST.

| Item | Decision | Plain reason |
|---|---|---|
| 63 EMF names in `deploy/aws/cloudwatch-agent.json` (listed below) | REMOVE | No kept alarm reads them (most were read only by the deleted dashboard or a removed alarm). |
| The `class`-dimensioned series `tv_dhan_ws_lag_max_ms_by_class` (second EMF declaration) | REMOVE | Its only reader, `dhan-feed-delay-high`, is removed. |
| Host metrics `mem_used_percent` and `cpu_usage_active` (agent `metrics_collected`, and the boot fallback in `user-data.sh.tftpl`) | REMOVE | Their only reader, `mem-used-high`, is removed; `cpu-high-5min` read the free EC2 metric. `disk used_percent` stays (read by `disk-used-high`). |
| Metric filter `deploy_provenance_blind` | KEEP | Read by the kept `deploy-provenance-blind`. |
| Metric filter `preopen_ready` (`tv_dhan_preopen_ready_secs`) | REMOVE | Its alarm is removed. |
| Metric filters `log_schema_flat_errors` and `log_schema_nested_errors` | KEEP | Read by the kept `errcode-stream-silent`. |
| Metric filter `log_lines_dropped_shipped` (`tv_log_lines_dropped_shipped_total`) | KEEP, flagged | No alarm reads it yet: it is the measurement noise lock §2.9-i lands before switching `log-lines-dropped` to it. One metric, about $0.30 a month. The owner decides: switch the alarm, or remove the filter. |
| Metric `tv_binary_main_sha_mismatch` (published by the deploy watchdog Lambda itself) | KEEP | Read by the kept `binary-sha-stale`. |

The 46 names kept are pinned by
`crates/common/tests/cloudwatch_app_alarms_wiring.rs::test_emf_metric_selectors_name_count_is_pinned`,
and `crates/common/tests/dashboard_live_lane_visibility_guard.rs` fails the build
if any shipped name has no alarm reading it.

EMF names removed (63; `tv_dhan_live_universe_fallback_total` and `tv_tick_spill_replay_quarantined_total` stay, read by the kept fallback and quarantine pages):

`tv_orders_rejected_total`, `tv_clock_skew_seconds`, `tv_disk_watcher_respawn_total`, `tv_process_rss_bytes`, `tv_questdb_wal_apply_lag_max`, `tv_questdb_reconnects_total`, `tv_partition_archive_failed_total`, `tv_dhan_order_push_respawn_total`, `tv_open_fds`, `tv_oom_kills_total`, `tv_ram_store_dropped_total`, `tv_ram_store_errors_total`, `tv_mid_session_profile_rest_degraded_total`, `tv_boot_deadline_exceeded_total`, `tv_dhan_ws_frame_refused_total`, `tv_dhan_ws_subscribe_failed_total`, `tv_dhan_feed_seals_dropped_total`, `tv_dhan_feed_seals_emitted_total`, `tv_dhan_feed_seq_refused`, `tv_dhan_feed_instruments_silent`, `tv_dhan_feed_instruments_never_ticked`, `tv_dhan_feed_drain_frames_total`, `tv_dhan_feed_ingest_ticks_total`, `tv_dhan_feed_ingest_refused_total`, `tv_dhan_ws_reconnect_total`, `tv_dhan_ws_dial_failed_total`, `tv_dhan_feed_stack_connections`, `tv_dhan_ws_lag_excluded_total`, `tv_dhan_feed_ring_max_bytes`, `tv_host_total_ram_bytes`, `tv_dhan_feed_depth_total`, `tv_tick_spill_replay_failed_total`, `tv_wal_suspension_probe_failed_total`, `tv_candle_session_high_recovered_total`, `tv_candle_session_low_recovered_total`, `tv_dhan_feed_ring_dwell_max_ms`, `tv_dhan_ws_lag_max_ms`, `tv_dhan_ws_worst_conn_tick_age_secs`, `tv_dhan_feed_ring_resident_pct`, `tv_wal_replay_recovered_total`, `tv_wal_replay_deferred_segments_total`, `tv_dhan_wal_refolded_total`, `tv_aggregator_tick_refused_total`, `tv_candle_tick_discarded_late_total`, `tv_dhan_feed_abandoned_bytes_total`, `tv_depth_spill_write_errors_total`, `tv_dhan_feed_seals_rescued_total`, `tv_wal_catchup_budget_exhausted_total`, `tv_seal_escalation_queued_total`, `tv_seal_escalation_inline_fallback_total`, `tv_seal_escalation_lost_total`, `tv_seal_escalation_abandoned_total`, `tv_seal_spill_write_errors_total`, `tv_tick_spill_over_soft_ceiling_total`, `tv_depth_spill_over_soft_cap_total`, `tv_tick_optional_price_dropped_total`, `tv_wal_replay_restore_failed_total`, `tv_dhan_ws_main_reconnect_recovery_max_ms`, `tv_wal_prune_refused_not_uploaded_total`, `tv_seal_spill_prune_refused_not_uploaded_total`, `tv_quarantine_prune_refused_not_uploaded_total`, `tv_tick_rescue_inline_fallback_total`, `tv_depth_rescue_inline_fallback_total`

## The CloudWatch dashboard (Quote 53 "Delete the CloudWatch dashboard")

`deploy/aws/terraform/dashboard.tf` and its `dashboard_url` output are deleted.
This reverses Quote 37's "dashboard KEPT" (dated notes added where the rules said
it is kept). The operator portal and Telegram stay.

## Raw frames in S3 (Quote 53 "Cheaper S3 class for old raw frames")

The `tv_cold` lifecycle rule for `raw-frames/` now moves current and noncurrent
versions to S3 Glacier Instant Retrieval after 30 days (rule
`raw-frames-glacier-ir`, in `deploy/aws/terraform/main.tf`). Nothing is deleted
or expired; versioning is unchanged; no new rule touches `questdb-partitions/`,
`deploys/`, `instrument-snapshots/` or `logs/`.

**Risk, for the owner:** before this change the same rule sent `raw-frames/` to
Deep Archive after 30 days, which costs less per GB than Glacier Instant
Retrieval (AWS list prices, Mumbai, Assumed: about $0.002 against $0.005 per
GB-month), but needs a restore of about 12 hours before a read. So this
transition makes raw frames readable at once and costs more than the rule it
replaces, not less: at about 165 GB of new raw frames a month, about $0.50 more
per month for each month of data kept (Assumed). An object already in Deep
Archive stays there (lifecycle cannot move it back up). If the owner meant
"cheaper than today", the old Deep Archive rule was cheaper.

**Second risk, unchanged by this PR:** the bucket-wide `tick-cold-tiering` rule
(no prefix) has moved every object, `questdb-partitions/` included, to
Intelligent-Tiering after 30 days and Glacier Instant Retrieval after 365 days
since 2026-09-29. Quote 53 says `questdb-partitions/` "stays STANDARD"; it is not
STANDARD today. Both classes are readable at once. This PR does not change that
rule, because Quote 53 authorizes no change to it; the owner decides.

## Cost estimate (Assumed, never measured)

At AWS list prices (Assumed): a standard alarm about $0.10 a month (a metric-math
alarm is billed per metric it reads), a custom metric about $0.30 a month, a
dashboard $3 a month. Removing 37 alarms saves about $4.50 to $5 a month (more for
the removed metric-math alarms); removing 63 EMF names, the class series, two
host metrics and one filter metric saves up to about $21 a month if each was
publishing every month (many publish only when they change, so the real figure
is lower; Quote 53's own estimate for all shipped metrics was about $4.90); the
dashboard saves $3. Against Quote 53's estimate (alarms about $9.40, shipped
metrics about $4.90, dashboard $3), the total saving is about $11 to $14 a month
before tax, and the raw-frame class change adds about $0.50 a month per month
of data kept. None of this is measured; read the December bill.

## Alarms kept only by a broad reading (owner may approve removing them)

| Alarm | Why kept |
|---|---|
| `tv-<env>-api-auth-failed` | The only page for a password-guessing sweep on the operator API (security). |
| `tv-<env>-binary-sha-stale` | Removing it needs the deploy watchdog Lambda to stop publishing its metric (code change). |
| `tv-<env>-instance-status-failed`, `tv-<env>-system-status-failed` | Each carries an EC2 self-heal action (reboot, recover). |
| `tv-<env>-errcode-aggregator-stall-01`, `tv-<env>-errcode-boot-03`, `tv-<env>-errcode-oms-gap-06` | Severity Critical codes; a guard requires every Critical code with an emit site to page. |
| `tv-<env>-errcode-proc-01` | Out-of-memory kill; read as data loss (queued WAL records die with the process). |
| `tv-<env>-errcode-hot-path-stall-01` | Stall; read as data loss (the vendor skips ticks during it). |
| `tv-<env>-errcode-risk-gap-03` | Silent instruments; read as a live-lane data gap. |
| `tv-<env>-dhan-contract-universe-failed` | No options subscribed; read as a live-lane data gap. |
| `tv-<env>-aggregator-slots-exhausted` | One instrument loses its candles; read as data loss. |
| `tv-<env>-log-lines-dropped`, `tv-<env>-order-update-dropped` | Data-at-risk family; read as data loss. |
| `tv-<env>-daily-budget-digest-errors`, `tv-<env>-daily-budget-digest-not-invoked` | Read as budget pages. |
| `tv-<env>-telegram-drops`, `tv-<env>-telegram-webhook-errors`, `tv-<env>-app-log-ingestion-silent` | They carry every other page; without them a kept page can go silent. |
| `tv-<env>-market-hours-gate-errors`, `tv-<env>-market-hours-gate-not-invoked` | They arm the lane-down pages. |
| `tv-<env>-start-watchdog-errors`, `tv-<env>-start-watchdog-not-invoked` | Budget (daily stop) and box start; a guard pins the did-it-run alarm by name. |

## Before any real-money order

`tv-<env>-orders-rejected` and `tv-<env>-errcode-dh-906` were removed because no
real order is placed (paper mode, `dry_run`). They must come back, with a fresh
dated quote, in the same change that allows a real-money order. The daily-loss
and order-storm pages are kept.
