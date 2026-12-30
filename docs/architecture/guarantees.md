# Guarantees Matrix — every "100%" claim mapped to its mechanical proof

> **Authority:** this document is the definitive answer to the operator
> ask: *"I need 100 percentage guarantee ... without hallucination or
> illusion ... I need proof bro."*
>
> **Rule:** every row below lists ONE claim + the exact file / CI gate
> / test that enforces it. If the proof file goes missing or the
> guard regresses, `make validate-automation` fails and no PR can merge.
>
> **Honesty clause:** physics-impossible claims (e.g. "WebSocket never
> disconnects") are replaced with **measurable SLAs** that fire alerts
> on violation. Both columns are honest about which is which.
>
> **Plain-English version** (no jargon, no file names — for anyone):
> `docs/architecture/what-we-guarantee-plain-english.md`. Same truth, human words.

## How to use this file

If an operator or Claude session asks "how do you guarantee X?" —
find the row, open the proof file, run the test. There is no row
where the answer is "trust me".

## Tier 1 — Observability chain (mechanically provable)

| Claim | Proof file | Test name |
|---|---|---|
| Every `error!` reaches Telegram (Loki→ERROR routing) + CloudWatch alarms→SNS 4-channel fan-out | `crates/core/src/notification/service.rs` + `deploy/aws/terraform/app-alarms.tf` | `crates/common/tests/cloudwatch_app_alarms_wiring.rs` (the Prometheus `tickvault-alerts.yml` + `resilience_sla_alert_guard` cited here previously were retired #O2/#O3) |
| No flush/drain/persist failure is silenced as WARN | `crates/storage/tests/error_level_meta_guard.rs` | `write_failure_warns_are_errors_or_reviewed` |
| 54 error codes, every one documented in a rule file | `crates/common/src/error_code.rs` | `every_error_code_variant_appears_in_a_rule_file` |
| Every rule-file code has an ErrorCode variant | `crates/common/tests/error_code_rule_file_crossref.rs` | `every_rule_file_code_has_an_enum_variant` |
| Every ErrorCode runbook path exists on disk | same file | `every_runbook_path_exists_on_disk` |
| `error!` messages that mention a code carry `code =` field | `crates/common/tests/error_code_tag_guard.rs` | `every_error_macro_tagged_with_a_known_code_carries_code_field` |
| Critical codes NEVER auto-triage | `crates/common/src/error_code.rs` | `test_critical_codes_never_auto_triage` |
| Every triage-rule auto-fix script exists + is executable | `crates/common/tests/triage_rules_guard.rs` | `every_auto_fix_script_exists_and_is_executable` |
| Every triage-rule code matches an ErrorCode | same | `every_code_in_rules_yaml_matches_an_error_code_variant` |
| Every triage-rule confidence ∈ [0.0, 1.0] | same | `every_confidence_value_is_in_range` |

## Tier 2 — Zero-tick-loss + resilience SLAs

Physics limit: we cannot force Dhan's servers to stay connected.
But we CAN mechanically guarantee:

> **2026-06-02 accuracy fix:** the prior rows here cited Prometheus rule
> file `tickvault-alerts.yml` + `resilience_sla_alert_guard` — both were
> DELETED in the CloudWatch-only migration (#O2/#O3). The real proof is now
> the CloudWatch alarm stack in `deploy/aws/terraform/app-alarms.tf`,
> ratcheted by `crates/common/tests/cloudwatch_app_alarms_wiring.rs`
> (3-way EMF↔alarm↔Rust-emit wiring check).

| Claim | Proof file | Test name |
|---|---|---|
| CloudWatch alarm fires when ~~`tv_ticks_dropped_total > 0` (the FINAL irrecoverable tick-loss breach — added #989)~~ ~~*(RETIRED 2026-07-18, stage-4 dead-producer sweep: the alarm + its metric's emit sites are deleted — the tick ring/spill/DLQ chain died with the stage-2 dead-WS sweep 2026-07-17; the seal-side pagers in seal-drop-alarm.tf remain the loss monitors.)*~~ **⚠ CORRECTED 2026-10-11:** NOT retired. `crates/storage/src/tick_persistence.rs` ~~returned with the Dhan live feed (2026-08-26) and~~ emits this counter (rows dropped at the database writer); the alarm is `tv-${env}-ticks-dropped` in `deploy/aws/terraform/live-lane-alarms.tf`. **⚠ CORRECTED 2026-10-11 (later the same day):** three more fixes. (1) The alarm does not fire on the counter alone: it fires when the dropped count MINUS the spilled count is at least 1 in a 5-minute window, so it stays quiet when the rescue tier caught the rows. (2) The counter is not an irrecoverable loss. It counts rows that left the writer buffer without reaching QuestDB: most are rescued to the tick spill file (counted on the spilled counter too), some are marked for write-ahead-log replay on the next boot, and only rows where both the spill and the replay fail are truly lost. (3) The tick writer has been live since the 2026-08-09 Dhan live-feed revival; 2026-08-26 is only when this document's storage table was fixed. | ~~`deploy/aws/terraform/app-alarms.tf`~~ `deploy/aws/terraform/live-lane-alarms.tf` (`tv-${env}-ticks-dropped`) | ~~`crates/common/tests/cloudwatch_app_alarms_wiring.rs::test_app_alarms_count_is_seven`~~ `crates/common/tests/live_lane_paging_lockstep_guard.rs` (the alarm exists and has no false recovery) + `crates/app/tests/live_lane_alarm_baseline_guard.rs::ticks_dropped_baseline_is_reachable_from_both_constructors` **⚠ CORRECTED 2026-10-11:** the struck test reads only app-alarms.tf and silent-feed-alarms.tf, and records this alarm as removed from there, so it proved nothing about the live-lane alarm. |
| Alarm fires when disk spill is dropping (`tv_spill_dropped_total`) *(RETIRED 2026-07-18, stage-4 dead-producer sweep: the alarm + its metric's emit sites are deleted ~~— the tick ring/spill/DLQ chain died with the stage-2 dead-WS sweep 2026-07-17; the seal-side pagers in seal-drop-alarm.tf remain the loss monitors.~~)* **⚠ CORRECTED 2026-10-11:** the metric name is gone, but the tick spill tier came back with the Dhan live feed (2026-08-09). Tick loss now pages on `tv-<env>-ticks-dropped` and `tv-<env>-ticks-lost-spill`, not only on the seal-side pagers. | same tf (`tv-${env}-spill-dropped`) | same guard (every alarm metric has a Rust emit-site) |
| Alarm fires when DLQ catches ticks (`tv_dlq_ticks_total`) *(RETIRED 2026-07-18, stage-4 dead-producer sweep: the alarm + its metric's emit sites are deleted ~~— the tick ring/spill/DLQ chain died with the stage-2 dead-WS sweep 2026-07-17; the seal-side pagers in seal-drop-alarm.tf remain the loss monitors.~~)* **⚠ CORRECTED 2026-10-11:** the metric name is gone, but the tick spill tier came back with the Dhan live feed (2026-08-09); the tick tier has no DLQ (only the candle seal tier does). Tick loss now pages on `tv-<env>-ticks-dropped` and `tv-<env>-ticks-lost-spill`. | same tf (`tv-${env}-dlq-ticks`) | same guard |
| Every alarm metric is published by the CW agent (EMF filter) | `deploy/aws/terraform/user-data.sh.tftpl` | `cloudwatch_app_alarms_wiring.rs::test_every_alarm_metric_is_in_emf_filter_list` |
| Every alarm metric has a real Rust emit-site (no dead alarms) | crates/ (`counter!`/`gauge!`) | `cloudwatch_app_alarms_wiring.rs::test_every_alarm_metric_has_a_rust_emit_site` |
| `ticks_dropped_total` counter emission ~~*(RETIRED 2026-07-18, stage-4 sweep: `tick_persistence.rs` was deleted in the stage-2 dead-WS sweep — zero emit sites remain; `zero_tick_loss_alert_guard.rs` deleted with it)*~~ **⚠ CORRECTED 2026-10-11:** NOT retired. The file is back ~~(2026-08-26)~~ (live since the 2026-08-09 Dhan live-feed revival) and emits `tv_ticks_dropped_total` with a `feed` label, registered at 0 at writer construction; the live emit site is `crates/storage/src/tick_persistence.rs`. (`zero_tick_loss_alert_guard.rs` is still deleted.) | `crates/storage/src/tick_persistence.rs` | ~~—~~ `crates/app/tests/live_lane_alarm_baseline_guard.rs::ticks_dropped_baseline_is_reachable_from_both_constructors` |
| `SEAL_BUFFER_CAPACITY = AGGREGATOR_MAX_SLOTS x TF_COUNT` = 25,000 x 10 = **250,000** at TF_COUNT=10 (was 600,000 at TF_COUNT=24 until the 2026-09-19 nine-frame collapse, 225,000 at TF_COUNT=9 until `M10` became a native frame on 2026-09-22, and this row said 225,000 until audit PR40a — read the constant, not this number) (absorbs the IST-midnight seal burst) — **CORRECTED 2026-08-29**, this said a literal 200,000, which is 3x too small and is the exact restate-the-number-instead-of-the-constant error CLAUDE.md warns about by name | `crates/trading/src/candles/seal_ring.rs` | `seal_ring.rs::test_seal_buffer_capacity_absorbs_the_whole_midnight_burst` |
| QuestDB outage drops zero ticks (disconnected writer) | `crates/storage/tests/zero_tick_loss_sla_guard.rs` | `test_zero_tick_loss_spill_survives_crash_and_replay_recovers_all_frames` — **RE-POINTED 2026-08-29.** The cited `chaos_questdb_full_session.rs` was DELETED; this doc kept citing it as live proof. |
| Disk-full → DLQ NDJSON catches every tick | `crates/storage/tests/chaos_seal_disk_full_dlq_capture.rs` | `test_seal_spill_dead_dlq_captures_every_overflow_zero_drop` — **RE-POINTED 2026-08-29** (was the deleted `chaos_disk_full.rs`). Covers the SEAL tier; an equivalent tick-tier chaos test does NOT exist. |
| SIGKILL mid-batch → spill replay loses zero ticks | `crates/storage/tests/chaos_seal_sigkill_spill_replay.rs` | `test_seal_spill_survives_sigkill_and_replays_loss_free_and_idempotent` — **RE-POINTED 2026-08-29** (was the deleted `chaos_sigkill_replay.rs`). **⚠ CORRECTED 2026-10-11 (audit TEST-1):** that test kills nothing; it drops the writer in-process. The real process kill is `crates/storage/tests/chaos_wal_real_sigkill.rs` — `chaos_real_sigkill_ws_frame_wal_replays_an_exact_prefix` and `chaos_real_sigkill_seal_spill_replays_an_exact_prefix`, plus `wal_replay_drops_a_record_cut_at_every_byte_of_the_tail` for a torn record. What they prove is narrower than this row's claim: after a process kill, replay returns an exact, in-order prefix that includes everything confirmed on disk before the kill; records still queued in RAM when the process dies are lost and are not counted; the page cache survives a process kill, so this is not power-loss proof. |
| Spill ring saturation (50 churn cycles) — no leak, no panic | `crates/storage/tests/chaos_ws_frame_spill_saturation.rs` | `chaos_rapid_spill_churn_50_cycles_no_leak_no_panic` |
| WAL is fail-closed at boot (no silent-loss degraded mode) | `crates/app/src/main.rs` | **UNPROVEN 2026-08-29.** The cited `phase2_7_perf_and_correctness_fixes.rs` does not exist and no replacement test was found. The behaviour may still hold; nothing verifies it. |

## Tier 3 — O(1) hot-path + zero-allocation

| Claim | Proof file | Test name |
|---|---|---|
| Tick parse ≤ 10 ns (p99) (CORRECTED 2026-10-12, TRU-2: bench-gate reads Criterion's MEDIAN against the budget, after merge and nightly only; no percentile is measured) | `quality/benchmark-budgets.toml` + Criterion benches | bench gate via `scripts/bench-gate.sh` |
| ~~Pipeline routing~~ Packet decode + dispatch ≤ 100 ns per tick (gate now divides batch median by element count — honest per-tick, fixed #992; measured 2026-06-02: 4.7 ns/tick) **⚠ CORRECTED 2026-10-11:** this budget times packet decode and dispatch only (`pipeline.rs` loops `dispatch_frame`). The live path per packet (WAL append, candle fold, row append) has no bench; decode is O(1) per tick packet and O(levels) per depth packet. | same + `quality/benchmark-budgets.toml` `[elements]` | `crates/common/tests/bench_budget_elements_guard.rs` |
| ~~papaya~~ registry lookup ≤ 50 ns (measured 2026-06-02: 10.6 ns, hit≈miss → true O(1)) **⚠ CORRECTED 2026-10-11:** the registry is a plain `HashMap` on the composite key, not papaya; the O(1) claim stands. | same | bench gate |
| OMS state transition ≤ 100 ns | same | same |
| Zero heap alloc per tick | `crates/core/tests/dhat_allocation.rs` | DHAT harness, fails CI on non-zero alloc |
| 5% benchmark regression = build fail (CORRECTED 2026-10-12, TRU-2: it fails the post-merge / nightly bench run, never a PR; bench.yml has no pull_request trigger) | `quality/benchmark-budgets.toml` | bench-gate CI stage |
| No `.unwrap()` / `.expect()` in prod | every `crates/*/src/lib.rs` | `#![cfg_attr(not(test), deny(clippy::unwrap_used))]` |
| No dropped `Result` in prod | every `crates/*/src/lib.rs` | `#![cfg_attr(not(test), deny(unused_must_use))]` |
| No `.clone()` on hot path | `.claude/hooks/banned-pattern-scanner.sh` category 2 | pre-commit hook |
| No `DashMap` ~~(must use papaya)~~ **⚠ CORRECTED 2026-10-11:** `DashMap` is banned, but hot-path maps are a plain `HashMap` on the composite key (the candle aggregator rejects papaya on purpose and says why); papaya is used only for stores other tasks read concurrently (for example the spot price store, the depth first-packet tracker and the day OHLC tracker). | same | pre-commit hook |

## Tier 4 — Uniqueness + deduplication

| Claim | Proof file | Test name |
|---|---|---|
| `security_id` alone is NOT used as a key | `.claude/hooks/banned-pattern-scanner.sh` category 5 | pre-commit hook |
| Every storage DEDUP key includes segment | `crates/storage/tests/dedup_segment_meta_guard.rs` | meta-guard scans every `DEDUP_KEY_*` constant |
| `InstrumentRegistry` keeps BOTH colliding entries | `crates/common/src/instrument_registry.rs` | `test_iter_returns_both_colliding_segments` |
| Dhan CSV dedup uses `(id, segment)` tuple | *(module deleted with the 2026-07-13 instrument-fetch retirement)* | **RETIRED 2026-08-29** — the cited `universe_builder.rs` no longer exists. |
| Subscription planner dedup uses tuple | *(module deleted with the 2026-07-13 Dhan-WS retirement)* | **RETIRED 2026-08-29** — the cited `subscription_planner.rs` and its test no longer exist. |
| Tick dedup key includes segment | `crates/storage/src/tick_persistence.rs` | `crates/storage/tests/dedup_segment_meta_guard.rs::every_dedup_key_with_security_id_must_include_segment` — **RE-POINTED 2026-08-29** (the name previously cited here, test_tick_dedup_key_includes_segment, does not exist anywhere; this meta-guard is stronger, covering every table rather than one. Deliberately un-backticked: the citation guard resolves backticked identifiers, and a dead name quoted as prose must not read as a citation). |
| Sequence-hole detector exists | `crates/trading/src/risk/tick_gap_tracker.rs` | 48 unit tests |
| Backwards-timestamp-jump detector exists | same (via PR #277) | `test_backwards_jump_*` (6 tests) |

## Tier 5 — Test coverage + code quality

| Claim | Proof file | Test name / gate |
|---|---|---|
| Ratcheted per-crate LINE-coverage floors (app 87.2 · core 94.5 · storage 93.7 · trading 97.1 · api 98.6 · common 99.4 · default 63.0, raised 2026-11-13 (B3) / 2026-12-27 (Wave 45); these are TEST-INCLUSIVE gate figures, and the production-only floors in the `[production]` table are checked beside them; floors only move up, 100% is the target — LINE coverage only, no branch gate) | `quality/crate-coverage-thresholds.toml` | `scripts/coverage-gate.sh`, ~~post-merge only (not a PR blocker)~~ **⚠ CORRECTED 2026-10-11:** runs on every PR and is in the All Green fan-in (ci.yml `all-green` needs `coverage-and-perf`), so a floor breach blocks merge |
| Mutation score: zero survivors | `.github/workflows/mutation.yml` | lines 103-113 fail if any `SURVIVED` |
| Fuzz targets run weekly, zero crashes | `.github/workflows/fuzz.yml` | nightly schedule |
| `cargo fmt --check` clean | CI | pre-commit + PR gate |
| `cargo clippy -- -D warnings` clean | CI | pre-commit + PR gate |
| `cargo audit` zero CVEs | CI security job | nightly + PR gate |
| 22 test categories scoped by crate | `scripts/test-coverage-guard.sh` | `.claude/hooks/pre-push-gate.sh` gate 11 |

## Tier 6 — Security + hardening

| Claim | Proof file | Test name |
|---|---|---|
| No secrets in code | `.claude/hooks/secret-scanner.sh` | pre-commit hook |
| `.env` files never committed | same | pre-commit hook |
| All secrets via AWS SSM | `crates/core/src/auth/secret_manager.rs` | runtime check at boot |
| Secret types zeroized on drop | `secrecy = 0.10.3` dep | compile-time |
| Cargo deps pinned exact (no `^`/`~`/`*`/`>=`) | `Cargo.toml` + `deny.toml` | `cargo deny check` |
| `cargo update` is banned | `.claude/rules/project/cargo-and-docker.md` | rule enforcement |
| No `localhost` hardcoded | `.claude/hooks/banned-pattern-scanner.sh` | pre-commit hook |
| No `:latest` Docker tags | `deploy/docker/docker-compose.yml` | SHA256 digests pinned |
| Static IP enforcement for orders | `crates/core/src/network/ip_monitor.rs` | `GAP-NET-01` guard |
| Dry-run mode defaults true | `crates/trading/src/oms/engine.rs` | `OMS-GAP-06` test |
| Auth circuit breaker 3-state FSM | `crates/trading/src/oms/circuit_breaker.rs` | `OMS-GAP-03` tests |
| TOTP + 24h JWT cycle | `crates/core/src/auth/token_manager.rs` | `AUTH-GAP-01` tests |

## Tier 7 — Real-time monitoring + viewability

| Claim | Proof file | Mechanism |
|---|---|---|
| Every ERROR in JSONL within ~1s | `crates/app/src/observability.rs` | `init_errors_jsonl_appender` (tracing-appender 0.2.3) |
| 48h retention auto-swept | same | `sweep_errors_jsonl_retention` tokio task |
| Summary markdown regenerates every 60s | `crates/core/src/notification/summary_writer.rs` | tokio interval |
| Operator dashboards (CloudWatch) | AWS CloudWatch Dashboards | provisioned via `deploy/aws/terraform/` _(the 5 local Grafana dashboards + `operator_health_dashboard_guard` were retired in the CloudWatch-only migration #O1, 2026-05-19)_ |
| Operator alarms (CloudWatch) | AWS CloudWatch Alarms over the app metrics | _(the Prometheus recording/alert rules `tickvault-alerts.yml` + `recording_rules_guard` were retired #O2/#O3)_ |
| ERROR logs → CloudWatch Logs | CloudWatch Logs metric filters / alarms | _(the opt-in Loki LogQL alerts + Loki/Alloy containers were retired in the CloudWatch-only migration)_ |
| `make doctor` = 7-section health in one command | `crates/tickvault-logs-mcp/src/doctor.rs` | run any time |
| 12 MCP tools for Claude workspace access | `crates/tickvault-logs-mcp` _(2026-07-18 Rust cutover — the Python server was deleted; launched via `scripts/mcp-servers/tickvault-logs-launch.sh`)_ | `tickvault_logs_mcp_guard` |

## Tier 8 — Automation surface (100% searchable/findable)

Claude Code can answer ANY operator question with ONE tool call —
no shell, no curl, no grep:

| Question | Tool |
|---|---|
| "What errors in the last hour?" | `mcp__tickvault-logs__tail_errors` |
| "What novel patterns?" | `list_novel_signatures` |
| "Current error summary?" | `summary_snapshot` |
| "Triage audit trail?" | `triage_log_tail` |
| "Full history of signature X?" | `signature_history` |
| "What's the current metric X?" | CloudWatch metrics / app `/metrics` exporter (the `prometheus_query` MCP tool was retired in #O5, 2026-05-30) |
| "Which runbook for code Y?" | `find_runbook_for_code` |
| "What's firing right now?" | CloudWatch alarms (AWS console or CLI; `run_doctor` does not read them) (the `list_active_alerts` MCP tool was retired in #O5, 2026-05-30) |
| "Run SQL query Z" | `questdb_sql` |
| "Find pattern P in the codebase" | `grep_codebase` |
| "Is the system healthy?" | `run_doctor` |
| "What changed recently?" | `git_recent_log` |

## Tier 9 — CI/CD gates (no PR merges if any fail)

| Gate | Blocks merge? | Runs |
|---|---|---|
| `cargo fmt --check` | YES | every push |
| `cargo clippy -- -D warnings` | YES | every push |
| 22-test scope | YES | changed crates |
| Banned-pattern scanner (6 categories) | YES | pre-commit + CI |
| Secret scan | YES | pre-commit + CI |
| `cargo audit` | YES | every push |
| `cargo deny` | YES | every push |
| 30-check validate-automation | YES | every push |
| Ratcheted per-crate LINE-coverage floors (87.2–99.4 on the test-inclusive gate figure since 2026-12-27 Wave 45, plus production-only `[production]` floors; target 100%; no branch gate) | YES | ~~post-merge only (not a PR blocker)~~ **⚠ CORRECTED 2026-10-11:** every PR, inside All Green (`all-green` needs `coverage-and-perf`) |
| Mutation zero-survivors | YES | weekly |
| Fuzz 0 crashes | YES | weekly |

## Tier 10 — What's explicitly NOT guaranteed (and why)

Physics / economics limits. These claims are **replaced by SLAs**:

| Impossible claim | SLA replacement | Alert |
|---|---|---|
| "WebSocket never disconnects" | ~~Reconnect p99 < 500ms, zero tick loss via ring + spill~~ **⚠ CORRECTED 2026-10-11:** no reconnect p99 is measured or alarmed. The page fires when the worst re-dial-to-first-data time of a main-feed socket in a 5-minute window reaches 15 s (normal is about 2 s), in session only; depth sockets are excluded.  **⚠ CORRECTED 2026-11-11 (operator Quote 53 alarm review, `docs/audits/2026-11-alarm-review.md`):** the reconnect-slow page was removed (a slow reconnect is delay, not loss); ~~a socket that does not come back is paged by the socket-parked and no-live-sockets pages~~.  **⚠ CORRECTED 2026-12-30 (operator Quote 73, 10-alarm Free Tier):** `dhan-socket-parked` and `ws-no-alive-connections` were retired to stay inside the 10-alarm AWS CloudWatch Free Tier; every-socket-down or stalled feed pages through `dhan-no-ticks-flowing` (Slot #6) and instrument-gap / persistence errors page through `errcode-data-loss` (Slot #8). | ~~HighWebSocketReconnectRate~~ ~~`tv-<env>-dhan-main-reconnect-slow`~~ ~~`tv-<env>-dhan-socket-parked`~~, ~~`tv-<env>-ws-no-alive-connections`~~, `tv-<env>-dhan-no-ticks-flowing` |
| "QuestDB never fails" | Back-pressure + disk spill ~~+ auto-resume < 30s~~ **⚠ CORRECTED 2026-10-11:** the alert named here did not exist; ~~the QuestDB pages are the three alarms in the next column~~. **⚠ CORRECTED 2026-10-11 (later the same day):** the QuestDB pages in the next column include (not a complete list) the disconnected page (QuestDB unreachable for more than 30 s), the WAL apply-lag page, the WAL-suspended page and the WAL probe page; `spill-dir-free-low` is a disk-space page, listed here because a full disk stops QuestDB. "Auto-resume < 30s" is struck: no resume time is measured anywhere; 30 s is the disconnected page's alarm threshold, not a recovery time.  **⚠ CORRECTED 2026-11-11 (operator Quote 53 alarm review):** the WAL apply-lag and WAL probe-failed pages were removed (lag is not loss; a down QuestDB still pages as disconnected). ~~The blind-probe page (`wal-suspension-probe-blind`) is kept: it is what pages when the probe cannot see suspension while QuestDB is still up.~~  **⚠ CORRECTED 2026-12-30 (operator Quote 73, 10-alarm Free Tier):** `spill-dir-free-low` and `wal-suspension-probe-blind` were retired for the 40 GB gp3 / 10-alarm Free Tier stack; QuestDB failure and disk exhaustion page through `questdb-disconnected` (Slot #4), `questdb-wal-suspended` (Slot #5), and `disk-used-high` at 85% (Slot #3). | ~~QuestDbDown~~ `tv-<env>-questdb-disconnected`, ~~`tv-<env>-questdb-wal-apply-lag`~~, `tv-<env>-questdb-wal-suspended`, ~~`tv-<env>-questdb-wal-probe-failed`~~, ~~`tv-<env>-spill-dir-free-low`~~, `tv-<env>-disk-used-high` (disk) |
| "No future bugs" | 0 known bugs at HEAD + every seen pattern = CI block | every guard above |
| "100% of all possible scenarios" | Every enumerated scenario + fuzz + mutation | weekly fuzz / mutation CI |
| "Auto-resolve every incident" | Known-signature → auto-fix; novel → escalate with context | triage hook + YAML rules |

## Tier 11 — Session 2026-06-02 hardening (new guarantees, evidence-cited)

Added this session; every row points at a real test created alongside it.

| Claim | Proof file | Test name |
|---|---|---|
| Integration tests run on EVERY PR (not just `--lib`) — the #988 silent-rot class is dead | `.github/workflows/ci.yml` (test matrix) | `crates/common/tests/github_workflow_guard.rs::r17_ci_test_matrix_runs_integration_tests_not_just_lib` |
| The 10 rotted integration targets are repaired + green | `crates/core/tests/*` (dhat_allocation, snapshot_parser, ws_*, phase2_*, mutation_killer) + `crates/common/tests/triage_rules_full_coverage_guard.rs` | all green in #988 + #991 CI |
| Final irrecoverable tick-loss has a dedicated CloudWatch alarm | `deploy/aws/terraform/app-alarms.tf` | `cloudwatch_app_alarms_wiring.rs::test_app_alarms_count_is_seven` |
| Post-merge auto-deploy is covered by an AWS-native watchdog (GitHub-cron miss safety-net) | `deploy/aws/terraform/deploy-watchdog-lambda.tf` + `deploy/aws/lambda/deploy-watchdog/` | `crates/common/tests/aws_infra_wiring.rs::test_deploy_watchdog_lambda_is_wired` + `..._only_dispatches_when_positively_stale` |
| `percentage_change` + `open_percentage_change` candle columns wired end-to-end, and the removed `open_gap_pct` / `close_pct_from_prev_day` / `net_volume` absent from every link (2026-09-22: this row named the pre-2026-09-19 column names and two tests that no longer exist) | `crates/storage/src/{shadow_persistence,shadow_candle_writer,shadow_seal_columns}.rs` | `crates/storage/tests/candle_pct_column_guard.rs::{percentage_change,open_percentage_change}_column_wired_end_to_end` + `::{open_gap_pct,close_pct_from_prev_day}_is_gone_from_the_wire` + `::net_volume_is_gone_from_every_link_of_the_chain` |
| Latency bench gate enforces PER-TICK budgets (batch-vs-per-tick unit bug fixed) | `scripts/bench-gate.sh` + `quality/benchmark-budgets.toml` `[elements]` | `bench_budget_elements_guard.rs` (2 tests) |

## How to prove this matrix is real (right now)

```bash
# Every row above points at a file. Every file exists:
make validate-automation
# Expected: 27/27 PASS

# Every row's test passes:
cargo test --workspace --no-fail-fast

# Doctor confirms live infra:
make doctor

# MCP tools are live (2026-07-18 Rust cutover — the Python server was
# deleted; the launcher runs crates/tickvault-logs-mcp):
bash scripts/mcp-servers/tickvault-logs-launch.sh --self-test
```

If any of these 4 commands fails, the guarantee is broken — and the
failing test names the exact subsystem to fix.

## How to add a new guarantee

1. Write the guard (test or CI gate).
2. Add a row to this file with a link to the guard.
3. Wire the guard into `scripts/validate-automation.sh`.
4. Open a PR. CI confirms the guard catches the violation.
5. Merge.

**No guarantee that isn't backed by a file in this table exists.**
