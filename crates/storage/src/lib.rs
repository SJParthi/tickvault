// Compile-time lint enforcement — defense-in-depth with CLI clippy flags
#![cfg_attr(not(test), deny(unsafe_code))]
#![cfg_attr(not(test), deny(clippy::unwrap_used))]
#![cfg_attr(not(test), deny(clippy::expect_used))]
#![deny(clippy::print_stdout)]
#![deny(clippy::print_stderr)]
#![deny(clippy::dbg_macro)]
// Phase 0.2: no dropped Result/JoinHandle/must-use values (silent error swallowing).
#![cfg_attr(not(test), deny(unused_must_use))]
#![cfg_attr(not(test), warn(clippy::let_underscore_must_use))]
#![cfg_attr(test, allow(clippy::assertions_on_constants))]
#![allow(missing_docs)]
// TODO: enforce after adding docs to all public items
// APPROVED: clippy 1.95 tightened these doc-formatting lints; the codebase
// predates them. Allow rather than churn ~100 doc comments for a cosmetic
// markdown-rendering nicety with zero runtime/behavior impact.
#![allow(clippy::doc_lazy_continuation)]
#![allow(clippy::doc_overindented_list_items)]

//! Data persistence layer — QuestDB for time-series.
//!
//! # Modules
//! - `instrument_persistence` — daily instrument snapshot to QuestDB (Block 01.1)
// PR-E (2026-05-26): candle_persistence retired.
// Stage-2 dead-WS sweep (2026-07-17): `tick_persistence` (the live-tick ILP
// writer) retired with the deleted Dhan tick chain — zero production callers
// since PR-C2/C3 + the Groww live-feed retirement (2026-07-15). The `ticks`
// TABLE is retained in QuestDB (SEBI); nothing writes it anymore.
//!
//! # Boot Sequence Position
//! OMS -> **QuestDB** -> HTTP API
//!
//! Note: the legacy Valkey cache layer was deleted in #O4 (2026-05-24).
//! The dual-instance lock moved to AWS SSM Parameter Store in PR #764;
//! the file-based token cache (`crates/core/src/auth/token_cache.rs`)
//! covers crash-restart speed. No remaining production caller needs an
//! in-memory KV store.

/// Wave 2 — global QuestDB config handle so any module (e.g.,
/// `connection.rs` reconnect-success) can emit audit rows without
/// holding a reference. Set once at boot via
/// `set_global_questdb_config()`.
static GLOBAL_QUESTDB_CONFIG: std::sync::OnceLock<tickvault_common::config::QuestDbConfig> =
    std::sync::OnceLock::new();

/// Install the global QuestDB config. Idempotent. Returns `true` on
/// first install.
pub fn set_global_questdb_config(cfg: tickvault_common::config::QuestDbConfig) -> bool {
    GLOBAL_QUESTDB_CONFIG.set(cfg).is_ok()
}

/// Read-only accessor for the global QuestDB config.
#[must_use]
pub fn global_questdb_config() -> Option<&'static tickvault_common::config::QuestDbConfig> {
    GLOBAL_QUESTDB_CONFIG.get()
}

#[cfg(test)]
mod global_qcfg_tests {
    use super::*;
    use tickvault_common::config::QuestDbConfig;

    #[test]
    fn test_set_global_questdb_config_is_idempotent() {
        let cfg = QuestDbConfig {
            host: "127.0.0.1".to_string(),
            http_port: 9000,
            pg_port: 8812,
            ilp_port: 9009,
        };
        let first = set_global_questdb_config(cfg.clone());
        let second = set_global_questdb_config(cfg);
        assert!(
            !(first && second),
            "set_global_questdb_config must be idempotent"
        );
    }

    #[test]
    fn test_global_questdb_config_accessor_returns_option_no_panic() {
        let _: Option<&'static QuestDbConfig> = global_questdb_config();
    }
}

// PR AA (owner Quote 51, 2026-11-07): the lock every writer that can post into
// an old hour shares, and the partition archiver holds alone while it copies
// and drops one partition. Cold path, O(1) per call.
pub mod archive_quiesce;
pub(crate) mod boot_log_defer;
pub mod boot_probe;
/// Signs of life while the app starts, read by the app's `boot_deadline`.
pub mod boot_progress;
pub(crate) mod sync;
// 2026-09-22 ("no views anywhere"): `console_views` no longer creates any
// view. It DROPS every retired console view name at boot, before any table
// DDL, so a leftover `candles_10m` VIEW cannot squat the name of the real
// `candles_10m` table. Cold path, one statement per retired name.
// 2026-09-22: the day's option-contract names, published by the app and
// read once per sealed bar to fill `candles_<tf>.contract`.
pub mod candle_contract_labels;
// Strategy warm-up: reads one past day of one-minute candles from the cold
// bucket (List + Get only).
pub mod candle_history_fetch;
pub mod cas_dlq;
pub mod cas_persistence;
pub mod cas_session_audit_persistence;
pub mod console_views;
// 2026-10-10 (item 53): puts the `contract` name back on rows a boot rewrote
// blank on 9 Oct. Cold path, once a day after the close.
pub mod contract_name_repair;
// C2 (2026-07-03): HTTP-CLIENT-01 — panic-free reqwest client construction.
// Shared OnceLock probe client for the repeating QuestDB readiness probes
// (boot + every-5s pool watchdog + every-10s SLO scheduler); typed
// HttpClientBuildError replaces the `unwrap_or_else(|_| Client::new())`
// panic fallback (Client::new() panics on TLS/resolver/fd init failure —
// a silent tokio-task death).
pub mod http_client;
pub mod ilp_flush_reconnect;
pub mod ilp_overflow;
// SP5 (parity plan, operator directive 2026-06-02 narrowed cross-verify): ONE
// unified post-market live-vs-backtest 1m parity audit table + writer + CSV
// (`feed` IN the DEDUP key). Merges the two former siloed modules
// (`cross_verify_1m_audit_persistence` Dhan + `groww_cross_verify_audit_persistence`
// Groww — both DELETED in SP5). Both feeds write here. See live-feed-purity.md
// rule 11 + docs/design/sp5-unified-parity-audit-design.md. The two old physical
// QuestDB tables are RETAINED on disk (SEBI 5y) but no longer written.
/// Daily post-market Dhan LIVE-vs-REST 1-minute cross-verification audit.
/// Deleted 2026-09-16, RESTORED 2026-09-24 (`no-rest-except-live-feed-2026-06-27.md`
/// §12.15): the only external check on the captured candles, and the gate the
/// daily S3 archive waits on.
pub mod dhan_live_crossverify_persistence;
/// Dual-feed scoreboard (operator 2026-07-10): one classified row per feed
/// EPISODE (disconnect / stall / process death) with the blame verdict
/// persisted — the month-end "who caused it" system-of-record.
pub mod feed_episode_audit_persistence;
// 2026-10-02: one row per live-feed reconnect gap (gap start, end, code).
pub mod feed_gap_audit_persistence;
/// Dual-feed scoreboard (operator 2026-07-10): the per-day per-feed
/// scoreboard row + the per-instrument coverage detail table.
pub mod feed_scoreboard_persistence;
/// One row per live message that was not read to its end: which one, and on
/// which connection.
pub mod feed_unreadable_frames_persistence;
/// Daily timeframe-consistency verifier (operator 2026-07-13): one row per
/// finding cell where a stored higher-TF candle disagrees with its
/// recomputed-from-1m value (TF-VERIFY-01/02).
pub mod tf_consistency_audit_persistence;
// Top-volume ranking snapshots: `top_volume_rank_persistence` DELETED
// 2026-10-22 (plan item 62, operator Quote 34). Nothing writes the four
// `top_volume_<tf>` tables now; their partitions on the box stay on the
// retention sweep (archive, then detach) until copied. The delay renderer the
// candle writer shares moved to `delay_render`.
/// How long after its end each candle reached the database, in fixed boxes.
pub mod candle_save_delay;
/// Human-readable delay strings for the candle delay columns (relocated from
/// the deleted top-volume writer, 2026-10-22).
pub mod delay_render;
// Tick-conservation retirement (2026-07-18, dead-WS sweep follow-up):
// `tick_conservation_audit_persistence` module DELETED — the Rust WRITER
// only; the `tick_conservation_audit` QuestDB TABLE is RETAINED on disk
// per SEBI 5y retention (no DDL drop anywhere). The 15:40 IST audit's
// inputs all died with the live-WS retirements + the stage-2 tick-chain
// deletion (#1631).
// RESTORED 2026-10-26 (plan item K4): the Dhan live lane writes `ticks`
// again, so the daily conservation check writes new rows into the retained
// table. `tick_conservation_ledger` is the process-side count it reads.
/// Each instrument's daily data mark and the times it was blind.
pub mod contract_quality_persistence;
/// The one-off 20 Nov repair's own audit table (daily-universe Quote 63).
pub mod day_repair_audit_persistence;
pub mod day_repair_coverage;
/// The daily expiry-scope check's audit table (owner 2026-10-28).
pub mod expiry_scope_audit_persistence;
/// The daily coverage report's rows: wanted, recorded and missed, by name.
pub mod instrument_coverage_persistence;
/// The daily live paper fill calibration report's summary row (plan item LF-7).
pub mod live_fill_report_persistence;
/// One row per change of the market-wide halt state.
pub mod market_halt_events_persistence;
/// The once-per-session TCP + TLS handshake timing table (plan item LF-6a).
pub mod network_rtt_session_persistence;
/// The volatility and Greeks of every option, once a minute (owner 2026-12-24).
pub mod option_greeks_persistence;
pub mod table_storage_probe;
pub mod tick_conservation_audit_persistence;
pub mod tick_conservation_ledger;
pub mod ws_connection_daily_persistence;
pub mod ws_event_audit_persistence;
// PR-E (2026-05-26): `candle_persistence` module deleted alongside the
// `historical_candles` QuestDB table. The module had no live consumers
// after PR-D removed candle_fetcher.rs; LiveCandleWriter had been
// superseded by `shadow_candle_writer` long ago.
// PR #4 (2026-05-19): deep_depth_persistence + depth_dynamic_diff_audit
// + depth_rebalance_audit modules DELETED. Audit tables stay on disk
// per SEBI 5y retention.
pub mod disk_health_watcher;
pub mod disk_pressure;
// BP-07 (2026-07-01): PROC-01 OOM-kill monitor — reads cgroup-v2
// `memory.events` `oom_kill` vs boot baseline; mirrors disk_health_watcher.
pub mod oom_monitor;
// BP-08 (2026-07-01): RESOURCE-01/02/03 fd / RSS / spill-free early-warning
// monitors — supervised poll mirroring oom_monitor + disk_health_watcher.
pub mod resource_monitor;
// Plan item 4 (2026-10-30): heartbeats for the long-lived background tasks the
// hot-path telemetry does not watch, and the memory action ladder that
// publishes them on the `tv-task-watch` thread.
pub mod memory_watchdog;
pub mod task_heartbeat;
// W2 PR#6 (2026-07-10, audit follow-up row 10): WAL-SUSPEND-01 per-table
// QuestDB WAL-apply suspension probe — supervised 60s wal_tables() poll
// mirroring disk_health_watcher / oom_monitor / resource_monitor. A
// suspended table (post disk-full / apply error) silently stops applying
// ILP-ACKed rows; this is the ONLY probe that sees it (boot probe +
// questdb_health check reachability/connection, not per-table apply).
pub mod wal_auto_resume;
pub mod wal_suspension_watcher;
// Groww second-feed 1-minute candle persistence (operator lock §32).
// (SP5) The Groww live-vs-backtest 1m parity audit writer was merged into a
// unified `feed_parity_1m_audit_persistence` module, then DELETED 2026-07-15
// with the Groww live feed (parity track cancelled §33.2; zero callers).
// The `feed_parity_1m_audit` + `groww_cross_verify_1m_audit` TABLES are
// retained on disk (SEBI history; partition_manager DAY rows keep them).
// Dead-code sweep batch 1 (2026-07-18): `instrument_fetch_audit_persistence`
// DELETED — zero callers since its Phase-C feeders died (PR-C3, 2026-07-14).
// The `instrument_fetch_audit` TABLE stays (SEBI forensic — retained via the
// partition_manager sweep-list string, per the retirement banner in
// daily-universe-instr-fetch-error-codes.md).
// Lifecycle table contracts (§5/§6 SEBI never-delete) — schema constants
// + DEDUP keys + LifecycleState/TransitionKind enums. PR-C3 (2026-07-14):
// compiles unconditionally (feature gate deleted). 2026-10-28 (owner Quote
// 44): NO writer. The DDL/Row/append helpers were deleted with the daily
// write; both tables are frozen history, kept on every keep list.
pub mod instrument_lifecycle_persistence;
// §31 item 2 (NTM Map-A, 2026-06-06): full index→constituents mapping table —
// queryable both directions. Map-only (does NOT change the subscription).
// PR-C3 (2026-07-14): compiles unconditionally (feature gate deleted).
pub mod index_constituency_persistence;
/// Joined/left diary of every NSE index, and the read-only fetch of its past days.
pub mod index_membership_changes_persistence;
pub mod instrument_snapshot_fetch;
// Daily lifecycle reconciler — PURE decision logic (§5/§6/§23). PR-C3
// (2026-07-14): compiles unconditionally (feature gate deleted). DORMANT:
// its only consumer, the Groww shared master writer, was deleted with the
// Groww feed (2026-08-21), and the daily lifecycle write it would feed
// stopped under owner Quote 44 (2026-10-28). No production caller; kept as
// the documented decision rules for reading the frozen rows. Restarting a
// caller needs a fresh dated quote (Quote 44 REJECT list).
pub mod lifecycle_reconciler;
// PR #3 (2026-05-19): `greeks_persistence` module DELETED. greeks
// pipeline retired alongside the indices-only universe. The
// option_greeks / pcr_snapshots / dhan_option_chain_raw / greeks_verification
// QuestDB tables are dropped by scripts/migrate-drop-greeks-tables.sql.
// PR-D (2026-05-26): `historical_fetch_marker` module DELETED. The
// idempotency-marker file was only consumed by candle_fetcher.rs, which
// is gone alongside the Dhan historical fetch chain.
// Candle-engine re-architecture #T1b: `materialized_views` (Engine C —
// `candles_1s` + the 9 `candles_<tf>` matviews) DELETED. The 21 plain
// `candles_<tf>` tables are created by
// `shadow_persistence::ensure_shadow_candle_tables`; legacy candle
// objects are dropped at boot by
// `shadow_persistence::drop_legacy_candle_objects`. The 25 retired
// `movers_*` matviews + `movers_1s` base table are no longer recreated
// either (the old `drop_bug3_retired_views` lived in this module).
pub mod partition_manager;
// 2026-07-13 disk-pressure remediation: partition archive→verify→drop —
// the S3-archival leg partition_manager's honest boundary documented as
// missing. Fail-closed: a partition is dropped ONLY after its S3 copy is
// row-count- and size-verified; gated on [partition_retention]
// archive_enabled (serde default false).
pub mod partition_archive;
// Daily-universe Quote 63 (2026-11-20): days held out of the archiver, the
// Brutex export and the cross-check catch-up until a verified repair.
pub mod held_days;
// Scope lock 2026-11-20: Dhan sent trade times as UTC; the armed per-day
// correction table, record, detector and controller.
pub mod ltt_correction;
pub mod s3_cold;
/// Read-only fetch of a published brutex strategy (rule brutex-strategy-host-2026-10-29.md).
pub mod strategy_recipe_fetch;
// Plan item 45e-1 (2026-10-02): raw WAL segments uploaded to the cold bucket,
// verified, and marked, before any WAL prune may delete them.
pub mod raw_frame_upload;
// 2026-12-24: one database row per raw segment copied to S3 or removed.
pub mod raw_frame_receipt;
/// Counts a copy failure when the uploader goes quiet (2026-12-24).
pub mod raw_upload_watch;
// Quote 68 step 4 (2026-12-24): the reversible packer in front of the gzip of
// a raw segment, and the one reader of both stored forms.
pub mod raw_frame_pack;
// Plan item LF-8 (2026-11-12): read-only fetch of one day of raw segments
// for the offline live-fill replay (List + Get only).
pub mod raw_frame_fetch;
// Plan item 66 (2026-10-21, Quotes 32/33/34): the one-off 2026-10-22
// rebuild's file-copy and restore primitives were DELETED 2026-10-29 with
// the rebuild and wipe tools that used them (rust-only lock §§0.13/0.14).
// Cluster-C order-side observability (2026-07-14): SEBI 5y order-lifecycle
// audit — rebuild of the table deleted in #T4 (2026-05-20) on the modern
// ILP-over-HTTP template with event-in-key DEDUP (AUDIT-06).
pub mod order_audit_persistence;
// One `order_audit` row per press of the owner's trading buttons.
pub mod owner_action_audit;
// Plan item LF-5 (2026-11-12, owner Quote 57): the paper order event log of
// the live signal-timing work. One row per event; treated like order_audit
// (never deleted, audit disk tier on a failed flush).
pub mod live_order_events_persistence;
/// The strategies' trade diary: `strategy_trades` and `strategy_bar_values`.
pub mod strategy_diary_persistence;
/// One row per thing that happened to our Dhan token (used, renewed, failed).
pub mod token_event_audit_persistence;
// Audit PR42b (2026-10-01): disk tier for the four order-side audit writers
// (order_audit, pnl_audit, order_leg_pnl, and live_order_events since
// 2026-11-12, plan item LF-5) — a failed flush is written to
// data/spill/audit/<table>/ and replayed by one drain task per table.
pub mod audit_spill;
// Full-fidelity order/position push-event capture (design 2026-07-18;
// ORDER-EVT-01): one row per received broker push event, BOTH feeds —
// the capture companions of the lossy 11-field BrokerOrderEvent seam.
pub mod order_leg_pnl_persistence;
pub mod order_update_events_persistence;
pub mod position_update_events_persistence;
// `premarket_checks`: the morning check, one row per check and session day.
pub mod premarket_checks_persistence;
// Cluster-C order-side observability (2026-07-14): daily P&L snapshot
// audit — rebuild of the Phase-0 Item-25 table deleted in #T4 (2026-05-20);
// the OnEod row is the daily heartbeat/denominator (STORAGE-GAP-03).
pub mod pnl_audit_persistence;
/// One `pnl_audit` row written on its own, kept on disk while the database is
/// down.
pub mod pnl_day_record;
// Dead-code sweep batch 1 (2026-07-18): `prev_day_ohlcv_persistence` DELETED
// — zero callers since its sole feeder `prev_day_ohlcv_boot.rs` died in
// PR-C3 (2026-07-14). The `prev_day_ohlcv` TABLE stays read-only (forensic;
// partition_manager sweep string retains it).
// One-shot `2026-09-19-fresh-start` schema reset (scope lock: "THIS TIME ALONE").
#[cfg(test)]
#[path = "faulty_questdb_tests.rs"]
mod faulty_questdb;
pub mod fresh_start_reset;
pub mod questdb_health;
pub mod seal_absorption;
pub mod seal_dlq;
// 2026-12-24: the newest committed candles, kept against a power cut.
pub mod seal_recent;
pub mod seal_spill;
pub(crate) mod seal_spill_ledger;
pub mod seal_writer_loop;
pub mod seal_writer_runner;
pub mod seal_writer_task;
// Dead-code sweep batch 1 (2026-07-18): the SP4 feed-parameterized candle
// writer facade (`generic_candle_writer`) DELETED — the parity plan SP5–SP7
// was cancelled (groww-second-feed-scope §33.2) and the facade never gained
// a caller.
pub mod shadow_candle_writer;
pub mod shadow_persistence;
pub mod shadow_seal_columns;
// Per-contract 1m candle leg of the Groww per-minute REST pipeline
// (operator grant 2026-07-13, PR-4 — the fill-model leg): the
// `option_contract_1m_rest` table DDL + ILP-over-HTTP writer (feed in the
// DEDUP key; retention registered in partition_manager.rs).
pub mod option_contract_1m_rest_persistence;
// Puts against calls per underlying and expiry, one row a minute (2026-12-24).
pub mod option_pcr_persistence;
// Stage-2 dead-WS sweep (2026-07-17): `tick_flush_worker` / `tick_persistence`
// / `tick_row_builder` / `tick_spill_drain` were DELETED with the dead Dhan
// tick chain (`run_tick_processor` died in PR-C2/C3; the Groww live feed
// retired 2026-07-15) — zero production callers at the time. The
// TICK-FLUSH-01 / HOT-PATH-01/02 ErrorCode variants were RETAINED (crossref).
// `ws_frame_spill` (the WAL durable floor) was KEPT throughout — a separate,
// live surface.
//
// REBUILD 2026-08-09: the Dhan live main-feed WS was re-authorized by a dated
// operator quote (`websocket-connection-scope-lock.md`), and that revival
// names `tick_persistence.rs` + a `DEDUP_KEY_TICKS` **const** as required
// deliverables — the const specifically so the `ticks` key stays inside the
// `dedup_segment_meta_guard.rs` scan (an inline literal would evade it). The
// `ticks` TABLE was never dropped and its schema is UNCHANGED here; the module
// only reproduces it idempotently and writes rows, with `capture_seq`
// populated per received frame (the intra-second dedup tiebreaker — without it
// second-granular Dhan timestamps collapse every tick but the last in each
// second).
pub mod depth_persistence;
// Length-framed depth spill tier (plan item 49e, 2026-10-09): records carry
// their own length and CRC, so a binary ILP v2 batch is never cut at a
// newline on replay. Step 1 of the depth array-row switch.
pub mod depth_spill_frame;
// 24 December 2026: the book writer's per-instrument name length, so the frame
// drain does not probe the whole day's name table for every packet.
mod depth_name_len;
// Plan item PF-4b (2026-11-06): the depth book writer's staged rows; the frame
// drain stages typed `market_depth_book` rows and the writer and rescue
// threads write the ILP text.
pub mod depth_stage;
// Plan item 45h (2026-10-02): the feed packets the parser decodes and the fold
// does not use (open interest, previous close, market status, disconnect, the
// no-trade-today packet, out-of-window ticks). Rows ride the `ticks` writer's
// buffer, offload thread and spill tier.
pub mod feed_aux_persistence;
// Operator Quote 61 (2026-11-14): exact repeats of a contract's
// `no_trade_today` row are skipped; O(1) per packet, 25,000 keys, cleared daily.
pub mod feed_aux_repeat;
// Real-time proof that the live path is not waiting (2026-10-02): per-stage
// latency buckets, stall counters and task heartbeats, Prometheus only.
pub mod hot_path_telemetry;

/// One gzipped text file, whole, with its SHA-256 (NSE's contract file).
pub mod gz_text;
// 2026-11-07: which spilled tables this process may POST over ILP. The spill
// replay holds a file until its table was ensured here, so QuestDB can never
// auto-create one of them with the wrong designated timestamp.
pub mod ilp_table_gate;
// Live audit F2/F5/F6 (2026-10-29): the durable market-data floor. Spill
// replay sets aside rows older than the last reset instead of posting them.
pub mod market_data_floor;
// Plan item DT0 (2026-10-29): per-hot-thread scheduling-wait evidence,
// read once a second on the `tv-telemetry` thread.
pub mod hot_thread_sched;
// 2026-12-24: messages and packets the frame drain read, or could not read,
// per IST day; stored on the daily `tick_conservation_audit` row.
pub mod decode_day_tally;
// Saves that tally about once a minute, so a restart keeps the whole day.
pub mod decode_day_file;
// Owner 2026-10-30: per-minute host evidence (CPU wait, CPU, disk, QuestDB
// backlog, ticks) and the daily "is the 4-core box needed" verdict.
pub mod host_capacity_minute;
// Owner 2026-10-30: one row per hot-path stage per minute (p50/p99/p99.9,
// max, samples over 1,024 ns), the live proof table, written off the hot path.
pub mod hot_path_latency_minute;
// Moves the current tokio worker aside for one blocking step (sweep S1/S5).
// Public since S5 so the app's cold loops share the one helper.
pub mod off_worker;
/// Our own ILP encoder and sender for the tick writer (plan ITEM DT).
pub mod tick_ilp;
pub mod tick_persistence;
// Plan item PF-4 (2026-11-06): the tick writer's staged rows; the frame drain
// stages typed rows and the writer and rescue threads write the ILP text.
pub mod tick_stage;
// Plan item M5 (2026-10-27, owner Quote 41): repeat quotes (no new trade) go
// to `tick_quotes`, stamped at arrival; same tick writer and buffer.
pub mod tick_quotes_persistence;
// Plan item M1 (2026-10-26): counts where each `ticks` row lands against the
// newest row written (append, late in its hour, older hour partition).
pub mod tick_ts_placement;
// Automatic drain for the live-tick spill tier (2026-08-21): posts spilled
// ILP bodies back to QuestDB's /write endpoint and truncates on success, so
// the ITEM 24 rescue recovers without a human running curl. Reinstates the
// `tick_spill_drain` deleted in the 2026-07-17 stage-2 sweep (see above).
pub mod tick_spill_replay;
// `valkey_cache` module DELETED in #O4 (2026-05-24) — no production caller
// remained after PR #764 migrated the dual-instance lock to SSM.
pub mod ws_frame_spill;
// K4 (2026-10-26): the previous process's last WAL receipt, read at boot.
pub mod wal_last_receipt;
// Quote 31 (2026-10-21): seal the WAL writer's open segment on request.
pub mod wal_idle_seal;
// PR M / M4 (2026-10-26): the WAL writer polls while frames flow, so the
// socket read task never pays a futex wake to hand it a frame.
pub mod wal_writer_wait;
// 2026-12-24: the two WAL helper threads, watched from the telemetry thread.
pub mod wal_worker_watch;
// PR W review round 7: count a WAL record written past the reorder slack.
pub mod wal_reorder_guard;
// PR RD-1 (2026-11-08, Quote 41): the per-boot replay frame cap in force,
// raised once to 5x for a planned evening-drain boot.
pub mod wal_replay_frame_cap;
// Noise lock §2.20 (2026-11-11): is the WAL replay backlog shrinking between
// two starts? A replay-limit line pages only when it is not.
pub mod wal_backlog_trend;
// Applied-watermark for the frame WAL (2026-09-05): a restart must never replay
// frames whose rows already reached the database. Sibling of `ws_frame_spill`.
pub mod wal_applied_watermark;
// The watcher's verdict on the candle tables alone (2026-12-24).
pub(crate) mod candle_sink_view;
// Deferred-depth marks (2026-09-29, plan item 45a): frames whose depth rows the
// ingest shed skipped are kept from the WAL prunes until written back.
pub mod wal_deferred_depth;
// Frame fate (2026-10-04, audit M1): a shed frame whose WAL record the writer
// then loses is counted as a lost frame, not a WAL hiccup.
pub mod wal_frame_fate;
// Quote 68 step 5 (2026-12-24): the per-table "kept in the raw recording only"
// switch of `market_depth_book` and `tick_quotes`, off until proven.
pub mod raw_only;
// Quote 68 step 5: which copy of a twice-subscribed packet the drain kept,
// recorded so the raw recording can rebuild the stored rows exactly.
pub mod copy_decisions;
// Quote 68 step 5: the typed rows of a capture writer (the offline rebuild).
pub mod captured_rows;
// Wall-clock steps seen by this process (PR AA review, finding 2): the archive
// holds an hour whose frame sequences a step moved away from its receipt hour.
pub(crate) mod wal_clock_step;
// WAL replay settle step (2026-10-13, DA-13c): an acked replay batch is archived
// only after the durability lag and two clean QuestDB probes.
pub mod wal_replay_settle;
mod wal_segment_move;
// When the raw message log last reached the disk, for the health page.
pub mod wal_sync_health;
// Bounded WAL unapplied ranges (2026-10-20, plan item PR W): the backlog guard,
// the boot fold and an inherited overflow become at most 32 ranges in a sidecar,
// so the WAL stops growing behind an unbounded overflow bit.
pub mod wal_unapplied_ranges;

// Stage-2 dead-WS sweep (2026-07-17): the `tick_persistence_testing` shim and
// `spill_dir_test_lock` (both consumed only by the deleted tick benches/DHAT
// tests) retired with the tick chain.
#[cfg(test)]
mod test_fifo;
#[cfg(test)]
pub(crate) mod test_questdb;
#[cfg(test)]
mod wave29_internal_boundary_test;
