//! Library target for the tickvault application.
//!
//! Exposes infrastructure, observability, and trading pipeline modules
//! so that `cargo llvm-cov` can instrument them through the lib target.
//! The binary entry point (`main.rs`) re-exports these via `use crate::`.

#![cfg_attr(not(test), deny(unsafe_code))]
#![cfg_attr(not(test), deny(clippy::unwrap_used))]
#![cfg_attr(not(test), deny(clippy::expect_used))]
#![deny(clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro)]
// Phase 0.2: no dropped Result/JoinHandle/must-use values (silent error swallowing).
#![cfg_attr(not(test), deny(unused_must_use))]
#![cfg_attr(not(test), warn(clippy::let_underscore_must_use))]
#![cfg_attr(test, allow(clippy::assertions_on_constants))]
#![cfg_attr(test, allow(clippy::field_reassign_with_default))]
// APPROVED: clippy 1.95 tightened these doc-formatting lints; the codebase
// predates them. Allow rather than churn doc comments for a cosmetic
// markdown-rendering nicety with zero runtime/behavior impact.
#![allow(clippy::doc_lazy_continuation)]
#![allow(clippy::doc_overindented_list_items)]

// Dead live-WS sweep stage 1 (2026-07-17, operator directive via
// coordinator): `bar_cache_loader` module DELETED — zero production
// callers (its only reference was this declaration); it read the retired
// tick-fed candle shadow tables with a feed-blind union (feed-separation
// recon GAP-1), and its in-RAM `BarCache` consumer died with it.
// W2 PR#5 (2026-07-10, audit follow-up row 15): holiday-calendar
// coverage-horizon staleness watchdog - pages the operator BEFORE the
// calendar runs off its year-end cliff into un-listed holidays.
pub mod calendar_staleness;
pub mod operator_movers;
// PR-C3 (2026-07-14): `cross_verify_1m_boot` module DELETED — the 15:31 IST
// Dhan live-vs-historical 1m cross-verify retired with the Dhan live WS
// (operator 2026-07-13; cross-verify-1m-error-codes.md retirement banner).
// Its parser lives on in `dhan_intraday_parse` (relocated in C1).
// BruteX↔TickVault daily cross-verify (BRUTEX-XVERIFY, 2026-07-12): PURE
// comparison core — CSV parse, symbol mapping, day compare. No I/O; the
// boot/runner shell lives in brutex_crossverify_boot (Unit 5).
// BruteX↔TickVault daily cross-verify (BRUTEX-XVERIFY, 2026-07-12): the
// 15:50 IST I/O shell — S3 CSV fetch, QuestDB reads, compare orchestration,
// persistence, Telegram summary + supervised spawn (Unit 7).
/// Cross-fill visibility (operator 2026-07-20): audit-channel consumer +
// Boot-time candle-table DDL + retired-object sweep (Track A, 2026-07-18):
// re-homes the pre-#1522 drop-legacy → ensure-candles → named-views chain
// behind a bounded quiet probe; awaited from `build_shared_infra` BEFORE
// the seal-writer spawn (the fresh-volume no-DEDUP fix).
pub mod candle_ddl_boot;
// Phase 0 Item 20 (wired 2026-06-13): supervised 15:25 IST orphan-position
// watchdog — daily open-position safety gate (alert-only in sandbox/dry-run).
pub mod orphan_position_watchdog_boot;
// Operator task DHAN-REST-400 (2026-06-10): scheduled REST-health canary —
// GET /v2/profile at 09:05 / 12:00 / 15:25 IST, pages HIGH with the captured
// (bounded, secret-redacted) body + final URL on any non-2xx.
pub mod seal_loss_alarm;
// Owner Quote 68 step 3 (2026-12-24): proves whether Dhan accepts this
// server's public address, for the start watchdog's fixed-address fallback.
pub mod feed_address_proof;
// Dual-feed scoreboard PR-A (operator 2026-07-10): boot-time process-death
// reconciler + the 15:45 IST daily Dhan-vs-Groww aggregation + the Telegram
// scorecard summary (SCOREBOARD-01 family).
pub mod feed_scoreboard_boot;
pub mod fno_ban;
/// The exchange freeze quantity on the paper order path (`[freeze_limits]`,
/// off by default): daily limits, entry refusal, cutting a bigger exit.
pub(crate) mod freeze_limits;
// Daily timeframe-consistency verifier (operator 2026-07-13): at 15:40 IST,
// recompute every higher-TF candle (3m..15m) from the stored 1m rows and
// compare against the persisted TF tables — Dhan verifies TODAY, Groww
// verifies the PREVIOUS trading day (TF-VERIFY-01/02).
pub mod tf_consistency_boot;
pub mod tf_consistency_readiness;
pub mod tf_consistency_retry;
pub mod tf_consistency_run_row;
/// Daily look at the 1-second candles against the 1-minute ones.
pub mod tf_consistency_seconds;
// Tick-conservation retirement (2026-07-18, dead-WS sweep follow-up):
// `tick_conservation_boot` module DELETED — the 15:40 IST WAL-vs-DB daily
// audit's every input died with the live-WS retirements (Dhan 2026-07-13,
// Groww 2026-07-15) + the stage-2 tick-chain deletion (#1631); the shared
// `ws_wal_dir()` helper relocated to `boot_helpers`, `parse_questdb_count`
// to `feed_scoreboard_boot`. The `tick_conservation_audit` QuestDB table
// is RETAINED (SEBI, forensic).
// RESTORED in a new shape 2026-10-26 (plan item K4): the Dhan live lane writes
// `ticks` again. Daily rows-accepted-vs-rows-stored check after 15:40 IST, and
// the boot `feed_gap_audit` row for the downtime before a mid-session start.
pub mod tick_conservation;
// The expiry-scope guarantee (owner 2026-10-28): subscribe-time refusal +
// the 15:50 IST daily check into `expiry_scope_audit`.
pub mod expiry_scope_check;
// Plan item LF-6a (Quote 57, 2026-11-12): the clock-offset page (noise lock
// §2.22) and the once-per-session TCP + TLS handshake timing table.
pub mod clock_offset_page;
pub mod network_rtt;
// Plan item M5 (2026-10-27): routes a no-new-trade packet to `tick_quotes`.
pub mod tick_quote_route;
// PR #8a (2026-05-19) — Slice 1: 09:15:00 IST `DayOhlcTracker::arm_sid()`
// boot wiring per `index-day-ohlc-tracker-error-codes.md`. Closes the
// operator-locked pre-open equilibrium open-price gap.
pub mod day_ohlc_orchestrator;
// PR #6a (2026-05-19): bhavcopy_pipeline DELETED — 16:30 IST NSE bhavcopy
// cross-check retired under 4-IDX_I LOCKED_UNIVERSE (operator lock 2026-05-15).
// Bhavcopy is NSE_FNO-only; no F&O subscriptions remain to cross-check.
/// The archive copy work the drain hold counts (PR AA step 6, Quote 51).
pub mod archive_backlog;
/// The daily archive leg's free-space target and its session-size file
/// (PR AA step 5, owner Quote 51).
pub mod archive_free_target;
/// Ends a start that made no progress for 15 minutes, so systemd restarts it.
pub mod boot_deadline;
/// Fatal boot errors before logging is on: stderr and the error files.
pub mod boot_fatal;
pub mod boot_helpers;
/// Log lines written before logging is on, held and written once it is.
pub mod boot_log_capture;
/// STAGE-C: which boot replay outcomes may archive `replaying/` (2026-11-07).
pub mod boot_wal_confirm;
/// The running build in the first log line and the installed-version note.
pub mod build_note;
/// Settings no part of the app reads (a misspelt key), named once at start.
pub mod config_unknown_keys;
/// Today's closing time of every option contract, one answer for all readers.
pub mod contract_clock_book;
/// The evening check of those closing times against our own ticks.
pub mod contract_clock_check;
/// Warns when a paper position is still open near its contract's close.
pub mod contract_clock_watch;
/// After-close repair of `contract` names a boot wrote blank (2026-10-09).
pub mod contract_name_repair_boot;
/// Log lines a sink's file refused, counted with its dropped lines.
pub mod log_write_errors;
// Owner Quote 60: the daily Brutex export scheduler.
pub mod brutex_export_boot;
/// brutex's own Greeks and strike ladder, pinned to one commit (owner
/// 2026-12-24). Off by default; no tick path and no order uses it.
pub mod brutex_tools;
/// Each instrument's daily data mark, its blind stretches, and the paper-entry
/// gate over them (2026-12-24).
pub mod contract_quality;
/// The previous close per instrument, fed from the response-code-6 packets
/// the drain used to decode and discard. Without it the gainer-eligibility
/// filter has nothing to divide by.
/// Which underlying a contract belongs to — built from the chain leg the
/// lane already runs, published lock-free for the drain to read.
pub mod contract_underlying_map;
/// Once-per-trading-day delivery markers for daily scheduled tasks
/// (Telegram cleanliness overhaul, coordinator-relayed directive
/// 2026-07-15). Fail-open advisory files under `data/state/daily/` —
/// the 15:40 timeframe check's catch-up arm consults them so a
/// post-15:40 restart never re-fires an already-delivered daily card.
pub mod daily_archive_boot;
pub mod daily_task_marker;
/// One phone message a day while the Dhan data plan has 14 days or less left
/// (noise lock §2.25), at most one a day across restarts.
pub mod data_plan_message;
pub mod depth200_atm;
pub mod depth200_candidates;
/// The 2026-10-20 depth-200 minimum hold: a contract swapped onto a socket
/// stays at least 600 s (scope lock "DEPTH-200 HOLDS A SWAPPED-IN CONTRACT
/// FOR AT LEAST 10 MINUTES").
pub mod depth200_min_hold;
pub mod depth200_ranked_steer;
pub mod depth20_layout;
pub mod depth20_name_board;
pub mod depth20_ranked_steer;
pub mod depth20_static;
pub mod depth20_track;
pub mod depth_book_since;
pub mod depth_first_packet;
pub mod depth_rebalance;
pub mod depth_seed;
pub mod depth_subscription_view;
/// The operator-armed, one-shot, two-armed unsubscribe probe (scope lock,
/// 2026-09-12). DEFAULT OFF — see `DepthUnsubscribeProbeConfig`.
pub mod depth_unsubscribe_probe;
/// `[groww_universe]` process-global daily Groww watch-set + shared-master
/// rider (2026-07-15 live-feed retirement re-home of the activation daily
/// build loop + the sole persist_groww_instruments caller).
pub mod dhan_contract_universe;
pub mod dhan_depth_universe;
/// Dhan 16-connection live-feed stack — boot wiring, DEFAULT-OFF behind BOTH
/// `[feeds] dhan_enabled` and the `TICKVAULT_DHAN_LIVE_FEED=1` environment
/// opt-in. Authorized by the operator quote of 2026-08-09 in
/// `websocket-connection-scope-lock.md` ("16 CONNECTIONS + depth-20/depth-200
/// AUTHORIZED"). Plans the 5 main-feed / 5 depth-20 / 5 depth-200 pools,
/// reserves the connection budget, and hands the shape to
/// `tickvault_core::websocket::pool_supervisor`.
pub mod dhan_feed_stack;
/// Each day's order records off the box, and the monthly restore drill
/// (2026-12-24).
pub mod order_records_boot;
/// Shared Dhan `/v2/charts/intraday` 1m request/response primitives —
/// relocated from `cross_verify_1m_boot.rs` in Phase C1 of the 2026-07-13
/// Dhan live-WS retirement (the spot-1m legs must outlive the cross-verify
/// module the Phase C deletion PRs remove). Pure move, zero behavior change.
pub use tickvault_common::dhan_intraday_parse;
/// Daily coverage by name (2026-12-24): which contracts were chosen and sent,
/// the morning's index-list and name checks, and the after-close report.
pub mod contract_coverage;
pub mod coverage_names;
pub mod coverage_report;
pub mod coverage_report_boot;
/// Daily post-market 1-minute cross-verification: our `candles_1m`
/// (feed=dhan) against Dhan's own `charts/intraday` tape, integer paise
/// (no-rest-except-live-feed §12.15, 2026-09-24).
pub mod dhan_live_crossverify;
/// Boot wiring for the daily cross-verification: its own task, the S3
/// archive gate's marker, and restart catch-up (§12.15, 2026-09-24).
pub mod dhan_live_crossverify_boot;
pub mod dhan_live_universe;
/// 🔷 DHAN order-update PAPER-MODE push consumer (operator directive
/// 2026-07-16; governance on PR #1597): receive-only broadcast consumer
/// mapping order updates to `order_audit` rows `feed='dhan'`/`mode='paper'`.
/// Spawned by `dhan_rest_stack` Phase 5a under `[dhan_order_push] enabled`
/// (default OFF).
pub mod dhan_order_push_observability;
/// Dhan REST-only auth bootstrap (Phase A of the Dhan-live-feed removal,
/// operator directive 2026-07-13): with `feeds.dhan_enabled = false` this
/// brings up the RETAINED Dhan REST surface — dual-instance lock →
/// TokenManager → renewal + mid-session watchdog → REST canary +
/// spot_1m_rest + option_chain_1m — WITHOUT any WebSocket lane.
pub mod dhan_rest_stack;
pub mod dhan_universe;
/// Pressure-triggered partition archival (feed-hardening Item 5, 2026-08-19).
/// The disk-health watcher MEASURES a filling volume; this is the arm that
/// acts on it, mid-session, because the daily age-triggered archive cannot
/// fire in time at scale. Adds a TRIGGER, never a delete path — it calls the
/// unchanged verified archive→drop and REFUSES to delete anything further
/// when nothing reclaimable remains (STORAGE-GAP-05). DEFAULT-OFF via serde.
pub mod disk_pressure_boot;
/// Backup copies of the top contracts on a second main-feed socket, and the
/// drain-side dedup that folds one copy of each packet (scope lock 2026-10-02).
pub mod main_feed_backup;
/// RAM residency stores boot (operator directive 2026-07-16, PR-2):
/// installs the month-deep spot bar rings + current-day chain minute ring,
/// runs the bounded chain-day rehydrate, and publishes the depth gauges.
/// RAMSTORE-01 runbook: `.claude/rules/project/ram-store-error-codes.md`.
pub mod market_ram_store_boot;
pub mod movers;
/// The live option chain, put together in memory once a minute. Shows only.
pub mod option_chain;
/// Option-contract ranking types and pure helpers the depth planners read
/// (relocated from the deleted `volume_leaderboard`, 2026-10-22, plan item 62).
pub mod option_rank;
// What changed since the last session (splits, relabelled strikes, new lots,
// new or reused ids): the morning compare and its paper-entry gate.
pub mod overnight_changes;
/// The morning check's lines. Reports only.
pub mod premarket;
pub mod prev_close_store;
/// REST-era multi-TF candle derivation (operator directive 2026-07-16):
/// folds persist-confirmed `spot_1m_rest` 1m bars into all 21 `candles_*`
/// timeframes via the shared seal-writer channel + boot catch-up over the
/// stored month. FOLD-01 runbook:
/// `.claude/rules/project/rest-candle-fold-error-codes.md`.
pub mod reclaim_signal;
pub mod rest_candle_fold;
/// Pure shutdown classifier (Telegram cleanliness overhaul, 2026-07-15):
/// signal kind × runtime source × IST clock × trading calendar →
/// `ShutdownClass`. Fails toward ExternalStop (loud) on any doubt.
pub mod shutdown_class;
/// What a stop lost while closing, saved and added to the counters at the next
/// start, so the once-a-minute metrics reader sees it.
pub mod shutdown_loss_carryover;
/// What today is on the market calendar, and the after-close look at a
/// weekend, Muhurat or drill day.
pub mod special_day_report;
pub mod spot_price_store;
/// The day's subscribed main-feed spot set with each instrument's first
/// subscribe second, read by the 1-minute cross-check when it fires (plan item
/// 51e, no-rest-except-live-feed §12.15.13).
pub mod xverify_day_record;
// `top_volume_snapshot`, `top_volume_sweep` and `volume_leaderboard` DELETED
// 2026-10-22 (plan item 62, operator Quote 34): nothing writes `top_volume_*`
// and the ranking that only fed it is gone. The pieces the depth planners read
// moved to `option_rank`.
/// Settles what the Dhan WebSocket `volume` field actually MEANS (running day
/// total vs per-packet quantity) from data already on disk — the premise the
/// whole volume-ranked depth steering rests on, which no Dhan document states.
pub mod volume_semantics_probe;
// PR #4 (2026-05-19): depth-20 / depth-200 modules DELETED (operator-locked
// per websocket-connection-scope-lock.md — 4-IDX_I uses 1 main-feed conn
// + 1 order-update conn only).
// PR #3 (2026-05-19): `greeks_pipeline` module DELETED. Greeks
// pipeline retired alongside the indices-only universe. Option Chain
// REST overlay (PR #8) ships Dhan-computed greeks separately.
/// `tickvault day-repair`: the one-off repair of the held day 2026-11-20
/// (daily-universe Quote 63, rust-only §0.21); deleted after the run.
pub mod day_repair;
/// The depth-20 / depth-200 on-off switch (owner, 2026-10-21).
pub mod depth_switch;
/// The after-close drain hold (operator Quote 31, 2026-10-21): keeps the box
/// up after the close until the day's data is in the database.
pub mod drain_hold;
/// The p99 tail check the main-feed drain bench runs after Criterion's
/// median check (plan item K6, 2026-10-26).
pub mod drain_tail_gate;
/// Where the frame drain runs: the shared runtime (default) or its own
/// pinned thread (plan ITEM DT, 2026-10-30, off by default).
pub mod drain_thread;
/// `tickvault ensure-questdb`: bring the QuestDB container up (boot self-heal
/// and the console's restart actions; audit D6d, replaced
/// `scripts/ensure-questdb.sh`).
pub mod ensure_questdb;
/// Planned evening restarts that replay the WAL backlog (Quote 31, plan ITEM 60).
pub mod evening_drain;
/// Paper options still held on their expiry day: saved before the daily reset
/// wipes the book, then settled once the exchange's final price is typed into
/// `[expiry_settlement]`. Records only; no order.
pub mod expiry_settlement;
/// `tickvault holiday-gate`: the boot-time NSE-holiday self-stop gate the
/// holiday-gate systemd unit runs before the app (audit D6c; replaced
/// `deploy/aws/holiday-gate.sh`).
pub mod holiday_gate;
/// Boot-time verification of the kernel limits the market-data feed depends on
/// (2026-08-10). `deploy/aws/sysctl/99-tickvault-net.conf` raises the socket
/// receive buffer from the stock ~212 KB to 128 MB, but user-data applies it
/// exactly ONCE at first boot — an AMI predating the file, a hand-edited box, or
/// a partial `sysctl --system` all leave the app running untuned and silently
/// losing ticks under load. This reads what the kernel actually gave us and says
/// so. Reports, never halts: the runtime is useful without tuned buffers.
pub mod host_limits;
/// `tickvault host-tuning <bbr|verify|apply>`: the per-boot kernel and host tuning
/// the host-tuning systemd unit runs as root before the app (audit D6b; replaced
/// two shell scripts and an inline `/bin/sh -c`).
pub mod host_tuning;
/// Boot wiring for the per-minute hot-path latency proof tables and the main
/// runtime whose workers report their scheduling wait (2026-10-30, plan DT).
pub mod hot_path_proof_boot;
/// Hot-thread placement at boot: real-time priority, the drain placement and
/// the background core (plan ITEM DT, 2026-10-30, every switch off by default).
pub mod hot_thread_boot;
pub mod infra;
/// Cold 1 s sampler of the kernel receive queue on our Dhan :443 sockets
/// (`/proc/net/tcp` and `/proc/net/tcp6`), published as gauges with one
/// edge-triggered coded line when it stays past 4 MiB. Reads nothing and stays
/// quiet where `/proc` is absent.
pub mod kernel_rx_queue_sampler;
pub mod leg_identity;

/// Strike, call/put, expiry, lot and days left of every contract, once a day
/// from the contract file: for the strategy, every paper order and its records.
pub mod contract_facts;
/// Its daily task and the strategy's contract sheet.
pub mod contract_facts_boot;
/// The live PAPER fill chain (plan item LF-6b): tap → strategy candles →
/// approved brutex engine → held order with its worst-case fill → paper OMS.
/// Off by default; idles until an approved strategy crate exists.
pub mod live_fill;
/// The daily live paper fill calibration report (plan item LF-7): re-prices
/// each paper order from the stored 1 s candles, writes five files per day and
/// copies them to the cold bucket. Paper only, log-only codes.
pub mod live_fill_report;
/// The `live_order_events` writer task (ensure, disk-tier drain, ILP writer).
pub mod live_order_events_boot;
pub mod log_coalescer;
/// After the close: does each lot size fit the volumes that really traded?
pub mod lot_trade_check;
/// Market-wide halt, live: what the drain hands over and the once-a-second
/// watcher (`[market_halt]`). Paper entries and feed checks only.
pub mod market_halt;
/// The exchange's price rules on paper orders: daily bands, distance from
/// recent trades, a stock near its own band (`[price_bands]`, checks OFF).
pub mod price_bands;
/// Quote 68 step 5 at boot: the per-table "kept in the raw recording only"
/// switch, and the copy-decisions upload.
pub mod raw_only_boot;
/// The offline check that `market_depth_book` and `tick_quotes` rebuild
/// exactly from the raw recording (Quote 68 step 5, `tv-raw-rebuild-check`).
pub mod raw_rebuild;
/// `tickvault strategy-dry-run`: load, verify and replay published brutex strategy folders (no order, no live change).
pub mod strategy_dry_run;
/// The day's strike lists: for paper orders that name a contract by rule, and a read-only morning check.
pub mod strike_rules_boot;
/// Expected-vs-first-seen main-feed subscription reconcile with an in-place
/// resend through `LiveSubscriptionCommand::Resubscribe` (plan item 3b). Off by
/// default (`[dhan_universe] subscribe_reconcile_auto_resubscribe`).
pub mod subscribe_reconcile;
// The one-off 2026-10-22 rebuild (plan item 66, Quotes 32/33/34): its pure
// module, box subcommand and SSM shell were DELETED 2026-10-29 after the
// 2026-10-28 run, per rust-only lock §0.13 (`shell_budget_guard.rs`
// `retired_one_off_tools_stay_deleted` keeps them out).
// The one-off market-data wipe (plan item 67, Quotes 35/42/43): its pure
// module, box subcommand and SSM shell were DELETED 2026-10-29 after the
// 2026-10-28 run, per rust-only lock §0.14 (`shell_budget_guard.rs`
// `retired_one_off_tools_stay_deleted` keeps them out).
// 2026-05-09 PR 5c.5-final (Bug 3 — movers retirement): the
// `movers_pipeline` orchestrator is DELETED. Operator directive:
// "only ticks and our 9 needed candle timeframes are available".
// The 25 `movers_*` matviews + `movers_1s` base table are dropped at
// boot by `materialized_views::drop_bug3_retired_views`.
// PR-C3 (2026-07-14): `prev_day_ohlcv_boot` module DELETED — the boot-time
// previous-day OHLCV REST fetch retired with the Dhan live-WS lane (operator
// 2026-07-13; prev-day-ohlcv-error-codes.md retirement banner). The
// `prev_day_ohlcv` QuestDB table is retained (forensic).
// Dead-code cleanup — BATCH-5 (2026-07-19): the F2 boot-time `PrevDayCache`
// loader stub is gone — `PrevDayCache` + the seal-time pct-stamping path were
// removed (their sole feeder retired with the live-WS feeds). The PREVCLOSE-04
// ErrorCode variant is retained (documented in wave-1-error-codes.md).
pub mod metrics_catalog;
// PR-C3 (2026-07-14, operator retirement directive 2026-07-13 — scope-lock
// amendment §B): the Dhan lifecycle-reconcile + fetch-audit chain is
// DELETED with the instrument-download chain and the
// `daily_universe_fetcher` feature itself: `instr_fetch_audit_writer`,
// `lifecycle_cache_loader`, `lifecycle_reconcile_plan`, `today_instrument`,
// `lifecycle_apply`, `apply_reconcile_plan`,
// `lifecycle_reconcile_orchestrator`, `daily_universe_boot`. The SEBI
// tables they wrote (`instrument_lifecycle` / `instrument_lifecycle_audit`
// / `instrument_fetch_audit` / `index_constituency`) are RETAINED
// (never-delete) and keep their now-ungated storage persistence modules;
// the Groww shared-master writer remains their live producer.
// `index_constituency_boot` is KEPT (ungated) TRIMMED to its process-global
// ts-pin migration half — load-bearing for the Groww append MigrationGate.
/// The web API's own low-priority thread (2026-12-24).
pub mod api_runtime;
/// W2#7 (2026-07-10): supervised SSM re-read loop so the operator can
/// rotate the API bearer token (/tickvault/<env>/api/bearer-token) without
/// an app restart — closes audit row 13.
pub mod api_token_rotation;
/// 🔷 DHAN exit-order execution dispatcher (Cluster B, 2026-07-14) — the
/// S6-G1 call-site hub for every engine exit method + LOCK #2's runtime
/// `!cfg.enabled` gate. Future entry-side (Cluster A) work constructs
/// `ExitCommand`s; only this module executes them (never the engine
/// methods directly).
pub mod exit_execution;
pub mod index_constituency_boot;
/// Daily instrument snapshot files copied to the cold bucket, verified and
/// kept forever (owner Quote 44, 2026-10-28); the sweep deletes a local
/// dated file only after its verified copy exists.
pub mod instrument_snapshot_upload;
/// Plan PR MV (2026-11-06): publishes the Stocks movers universe to S3 for
/// the operator Lambda.
pub mod movers_universe_publisher;
pub mod observability;
/// Shared OMS wiring (TokenHandle→TokenProvider adapter + pinned-timeout
/// HTTP client builder) — extracted from `trading_pipeline` 2026-07-14 so
/// the two OMS construction sites can never drift.
pub mod oms_wiring;
/// Charges on every paper fill (`[charges]`, 2026-12-24): arms the price list
/// and books each fill's fees beside the risk book.
pub mod order_charges;
/// Order-leg option P&L capture boot (ORDER-PNL-01, default-OFF).
pub mod order_leg_pnl_boot;
/// Cluster-C order-side observability (2026-07-14): OmsAlertSink /
/// RiskAlertSink bridges → Telegram + the rebuilt SEBI order_audit /
/// pnl_audit tables via one bounded mpsc(1024) consumer task; daily
/// OnEod heartbeat + counters-vs-rows reconcile (OMS-GAP-02 on mismatch).
pub mod order_observability;
/// Connect-only TLS pre-warm of the order REST host at 09:14 IST (owner card
/// 2026-11-13, no-rest rule §12.16). Default OFF.
pub mod order_prewarm;
/// Order runtime (dry-run) — cluster A, operator directive 2026-07-14
/// (`.claude/plans/active-plan-order-runtime-dryrun.md`): the single-owner
/// supervised task owning the paper OMS + RiskEngine on the dhan-off prod
/// profile, spawned ONLY from `dhan_rest_stack` Phase 5b (2026-07-17
/// correction — Phase 5a is the RETIRED order-update WS spawn slot).
pub mod order_runtime;
/// Full-fidelity order/position PUSH-event capture consumer
/// (ORDER-EVT-01, 2026-07-18 — `order_update_events` /
/// `position_update_events`): config-gated (`[order_update_events]`)
/// supervised drain of the two capture channels into the storage writers.
/// ADDITIVE forensic lane beside the lossy `order_audit` lane.
pub mod order_update_events_boot;
/// Restarting while a paper trade is open: the book is handed to the paper
/// chain and checked against today's order rows (`[live_fill] restart_safe`).
pub mod restart_holding;
pub mod subsystem_memory;
/// Plan item 4 (2026-10-30): boot wiring for the background-task heartbeats
/// and the memory action ladder (`tv-task-watch`).
pub mod task_watch_boot;
/// The strategies' trade diary: one row per paper trade and strategy day, and
/// what a strategy saw on each candle. Writes only; never touches an order.
pub mod trade_diary;
/// Plan item UTC-SAFETY (daily-universe §28.7, 2026-11-21): while today's
/// feed-time alarm is on, the paper path opens no new entries; exits pass.
pub mod trade_safety;
// The owner's trading buttons (stop all, pause one strategy, close all).
pub mod owner_trading;
pub mod trading_pipeline;
// Dead live-WS sweep stage 1 (2026-07-17, operator directive via
// coordinator): `wal_reinject` module DELETED — its own PR-C2 comments
// recorded it "retained un-consumed pending the Phase C module cleanup";
// both STAGE-C.2b re-injection call sites died with the Dhan live-WS lane
// (2026-07-13), and main.rs drains residual LiveFeed WAL frames loudly at
// boot instead. The WS-REINJECT-01 paging filter was retired in lockstep
// (error-code-alarms.tf dated note); the `WsReinject01Aborted` variant is
// retained pending the post-sibling-merge variant sweep.
/// Shared `ws_event_audit` channel + consumer helper — relocated from the
/// main.rs binary in Phase C1 (2026-07-13) so the lib-side `dhan_rest_stack`
/// (which owns the functional-dormant order-update WS per operator ruling
/// Q4-i) can create its own audit consumer. Pure move, zero behavior change.
pub mod table_storage_rollup;
pub mod ws_audit_consumer;
pub mod ws_connection_rollup;

pub mod operator_stock_movers;
