//! QuestDB partition lifecycle manager.
//!
//! Detaches partitions older than the configured retention window.
//! Runs daily at 16:30 IST (after market close) to keep hot data bounded.
//!
//! # Partition Strategy
//! - HOUR-partitioned tables (ticks, depth, OBI, greeks): detach hourly partitions > N days old
//! - DAY-partitioned tables (candles, instruments, calendar): detach daily partitions > N days old
//!
//! # SEBI Compliance
//! Detached partitions remain on disk until physically removed.
//! Phase B.7 (S3 archival) exports to S3 before removal for 5-year retention.

use std::time::Duration;

use anyhow::{Context, Result};
use reqwest::Client;
use tracing::{debug, info, warn};

use tickvault_common::config::QuestDbConfig;

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// HTTP timeout for partition management queries.
const PARTITION_DDL_TIMEOUT_SECS: u64 = 30;

/// Tables with HOUR partitioning (high-frequency data).
///
/// 2026-04-28 (Phase 8): added 22 `movers_{T}` tables for the movers
/// 22-timeframe redesign. Each table is `PARTITION BY DAY WAL` but is
/// listed here because it's high-frequency snapshot data subject to the
/// same retention rotation. The constant name predates the rotation-vs-
/// partition-period distinction.
// 2026-06-05: corrected to the live post-cleanup reality. The previous lists
// named DELETED tables (greeks / depth / movers / option_chain — modules gone)
// and OMITTED every live growing table, so the retention sweep visited nothing
// real → unbounded active-table growth (a storage/cost runaway). `ticks` is the
// only live HOUR-partitioned table.
// 2026-09-06: `top_volume_rank` joins the HOUR sweep (RENAMED to `top_volume`
// 2026-09-12 by operator directive; the legacy name is retention-exempt below
// so the coverage guard does not fail on a table the rename carries forward).
// It is snapshot data at
// the same order as the other two — ~13.4M rows and ~860 MB per session at
// the authorized 250-contract ceiling across both option families — so it
// belongs with `ticks` and `market_depth` rather than in the DAY list of
// small audit tables. Leaving it EXEMPT would have been the quiet mistake:
// an exempt table grows forever, and this one grows nearly a gigabyte a day.
// 2026-09-22: the four DIRECT per-cadence tables `top_volume_1s` / `_3s` /
// `_5s` / `_1m` replace the single `top_volume` table, and join the HOUR sweep
// for the same reason it did. `top_volume` itself STAYS listed: no boot writes
// it any more, but its already-captured partitions must still age out rather
// than sit on the volume forever.
// 2026-10-02 (item 45h): `feed_aux_packets` — the OI, previous-close,
// market-status, disconnect, out-of-window-tick and connect-snapshot rows the
// `ticks` table does not hold. HOUR-partitioned like `ticks`, on the
// market-data window, archived before any detach like every table here.
// 2026-10-22 (plan item 62, Quote 34): nothing writes `top_volume*` any more;
// the five names STAY so their partitions on the box are still archived to S3
// before any detach, and nothing drops them before that copy.
pub(crate) const HOUR_PARTITIONED_TABLES: &[&str] = &[
    "ticks",
    // 2026-10-27 (plan item M5, owner Quote 41): repeat quotes, stamped at
    // arrival. Same partitioning, retention class, archive and S3 copy as
    // `ticks` (`partition_archive::is_intraday_table`).
    "tick_quotes",
    "market_depth",
    // 2026-10-09 (plan item 49e step 3): the array-row depth table, swept on
    // the same depth window as `market_depth` (see `partition_archive`).
    "market_depth_book",
    // 2026-12-24: the volatility and Greeks of every option, once a minute.
    // About 1.2 GB a day, so it leaves the box as soon as `ticks` does.
    "option_greeks_1m",
    "top_volume",
    "top_volume_1s",
    "top_volume_3s",
    "top_volume_5s",
    "top_volume_1m",
    "feed_aux_packets",
    // (2026-12-24, owner: "greeks moneyness pcr") puts against calls, one row
    // an underlying and expiry a minute. Made from market data and possible to
    // make again from `candles_1m`, so it is kept the market-data window and
    // not as an audit table; copied to S3 before it leaves the server. About
    // 90,000 rows, 21 MB a day.
    "option_pcr_1m",
];

/// DAY-partitioned **audit + daily-data** tables the retention sweep DETACHes
/// past the hot window. The 5 live **candle** tables (`candles_1m` …
/// `candles_1d`) are NOT listed here — they are swept by iterating
/// [`crate::shadow_persistence::candle_table_names`] (the single source of
/// truth, `TfIndex::table_name()`) so the candle names can never drift.
///
/// **Honest boundary:** `detach_old_partitions` uses `ALTER TABLE … DETACH
/// PARTITION` — it moves old partitions to a local `detached/` dir (SEBI-safe,
/// never DROP). Actually freeing EBS requires S3-upload + local cleanup of the
/// detached partitions — a SEPARATE, AWS-dependent piece that is NOT yet
/// implemented. This list bounds the *active* table and is the prerequisite for
/// archival; it does not by itself reclaim disk.
pub(crate) const DAY_PARTITIONED_TABLES: &[&str] = &[
    // Audit + daily-data tables (SEBI 5y → detach to S3 cold when archival ships).
    "instrument_fetch_audit",
    "instrument_lifecycle_audit",
    "prev_day_ohlcv",
    "cross_verify_1m_audit",
    // Wave-19B (2026-12-08): DhanHQ v2.6 Closing Auction Session (CAS) stock &
    // index snapshots — DAY-partitioned, SEBI 5-year retention class.
    "cas_snapshots",
    // Wave-22 (2026-12-10): daily CAS session conservation & entitlement audit receipt.
    "cas_session_audit",
    // NOTE: `index_constituency` was moved to RETENTION_EXEMPT_TABLES (2026-06-28,
    // ts-pin fix). Its designated `ts` is now pinned to constant epoch 0, so ALL
    // rows land in the `1970-01-01` partition; if it stayed in the DAY sweep list
    // the retention pass would DETACH that >90d partition every run, silently
    // removing the live current-state master. It is now exempt, exactly like
    // `instrument_lifecycle` (also a pinned-ts current-state master).
    // TICK-CONSERVE-01 (2026-06-10): one row per daily conservation-audit
    // run — same SEBI-audit class + DAY partitioning as cross_verify_1m_audit.
    // (Audit RETIRED 2026-07-18 with its modules + ErrorCode — dead-WS sweep
    // follow-up; the TABLE stays retained/swept here per SEBI 5y, exactly
    // like cross_verify_1m_audit above whose writer also retired.)
    "tick_conservation_audit",
    // AUDIT-WS-01 (2026-06-12): one row per WebSocket lifecycle event —
    // same SEBI-audit class + DAY partitioning as the audit tables above.
    "ws_event_audit",
    // (2026-06-19 "same tables + feed column") Groww live ticks NO LONGER have a
    // separate table — Groww writes the SHARED `ticks` table tagged feed='groww',
    // which is already HOUR-partitioned + retention-swept above. So no
    // `groww_live_ticks` entry here.
    // (2026-06-19 Step 3b-ii) Groww 1-minute candles ALSO no longer have a
    // separate `groww_candles_1m` table — Groww writes the SHARED `candles_1m`
    // tagged feed='groww', which is already swept via `candle_table_names()` in
    // `detach_old_partitions` (the 5 plain candle tables). So no
    // `groww_candles_1m` entry here.
    // Groww second-feed live-vs-backtest 1m parity mismatches (operator lock §32):
    // one row per mismatched (instrument, minute, field) — same SEBI-audit class +
    // DAY partitioning as cross_verify_1m_audit. Isolated `groww_*` namespace.
    // RETAINED (NEVER dropped, SEBI 5y) even after SP5 unified the writer — these
    // two siloed tables hold pre-SP5 history (the Dhan one) / are empty (the Groww
    // one); new mismatches go to `feed_parity_1m_audit` below.
    "groww_cross_verify_1m_audit",
    // SP5 (parity plan): the ONE unified live-vs-backtest 1m parity audit table —
    // both feeds write here, `feed` is in the DEDUP key. Same SEBI-audit class +
    // DAY partitioning as the two siloed tables it merges.
    "feed_parity_1m_audit",
    // SCOREBOARD-01 (2026-07-10, dual-feed scoreboard PR-A): one row per
    // (trading day, feed) verdict / per (trading day, feed) coverage snapshot /
    // per outage episode — same SEBI-audit class + DAY partitioning as the
    // audit tables above; `feed` is in every DEDUP key.
    "feed_scoreboard_daily",
    "feed_coverage_daily",
    "feed_episode_audit",
    // (2026-08-29, operator directive on daily per-connection WebSocket
    // monitoring): one row per (trading day, feed, ws_type, connection_index)
    // — the per-CONNECTION daily verdict that `feed_scoreboard_daily` cannot
    // give because it sums all sixteen sockets into one row per feed. Same
    // SEBI-audit class + DAY partitioning as the scoreboard tables above;
    // `feed` is in the DEDUP key. Swept with them, never exempt: it is a
    // derived daily summary of two retained audit tables, so an aged-out
    // partition loses nothing that `ws_event_audit` and `feed_episode_audit`
    // do not still hold.
    "ws_connection_daily",
    // (2026-10-02) one row per live-feed reconnect gap, paired from the
    // `ws_event_audit` lifecycle rows by the app forwarder. Same SEBI-audit
    // class + DAY partitioning; `feed` is in the DEDUP key.
    "feed_gap_audit",
    // (2026-12-24) one row per live message that was not read to its end: its
    // number in the safe log and its connection. At most 5,000 rows a day from
    // one process. Same SEBI-audit class + DAY partitioning; `feed` is in the
    // DEDUP key.
    "feed_unreadable_frames",
    // (2026-10-28, owner: "go ahead and add the daily expiry check") one row
    // per (trading day, feed): did every option contract stored today sit on
    // its underlying's nearest real expiry. Same SEBI-audit class + DAY
    // partitioning; `feed` is in the DEDUP key.
    "expiry_scope_audit",
    // (2026-12-24) the daily coverage report's rows: per underlying, per index
    // list, and per instrument the app wanted and did not record. The only
    // record that a name was missed rather than quiet, so it ages out like the
    // audit tables (archived to S3 before detach). At most ~25,000 rows a day;
    // `feed` and `segment` are in the DEDUP key.
    "instrument_coverage_daily",
    // (2026-12-24) each instrument's daily data mark and its blind stretches.
    // The mark is what the next morning's paper entries are judged by, so both
    // age out like the audit tables (archived to S3 before detach). At most
    // 25,000 marks a day; `feed` and `segment` are in both DEDUP keys.
    "contract_quality_daily",
    "contract_holes",
    // (2026-12-24) one row per change of the market-wide halt state (index
    // level crossed, halted, reopening, open, the owner's command). A handful
    // of rows on a halt day, one or two on any other. Same SEBI-audit class +
    // DAY partitioning; `segment` and `feed` are in the DEDUP key.
    "market_halt_events",
    // (2026-10-30, owner: real-time proof that every in-memory step is under
    // 1 µs) one row per hot-path stage per minute, written by the
    // `tv-latency-minute` thread. Measurement, not SEBI audit: swept on the
    // same DAY window as the audit tables (archived to S3 before detach);
    // `feed` is in the DEDUP key.
    "hot_path_latency_minute",
    // (2026-10-30) the per-minute host capacity row and the daily "is the
    // 4-core box needed" verdict, same writer thread and window.
    "host_capacity_minute",
    "capacity_verdict_daily",
    // (2026-11-12, plan item LF-6a, Quote 57) TCP + TLS handshake times to the
    // Dhan hosts, 15 rows once per session. Measurement; same DAY window.
    "network_rtt_session",
    // (2026-12-24, owner: "oevrydya pre amrket check") what the morning check
    // said, about 14 rows a session day. Same DAY window as the audit tables;
    // `feed` is in the DEDUP key.
    "premarket_checks",
    // (2026-08-29, per-table disk-footprint measurement): one row per
    // (trading day, table) recording OBSERVED disk bytes. Same SEBI-audit
    // class + DAY partitioning as the scoreboard tables above. Swept with
    // them: it is a derived daily summary, and an aged-out partition loses a
    // historical size reading, never data.
    "table_storage_daily",
    // BRUTEX-XVERIFY-01/02 (2026-07-12, §37): one row per divergent cell /
    // one row per trading-day summary — same SEBI-audit class + DAY
    // partitioning as cross_verify_1m_audit / feed_scoreboard_daily.
    "brutex_crossverify_cell_audit",
    "brutex_crossverify_daily",
    // SPOT-XVERIFY-01/02 (2026-07-16, revival of the cross-broker OHLC parity
    // signal): one row per divergent/missing cell / one row per trading-day
    // summary — same SEBI-audit class + DAY partitioning as brutex_crossverify_*
    // above; `feed` is in both DEDUP keys (label `dhan_x_groww`: an inherently
    // cross-feed comparison row).
    "spot_crossverify_cell_audit",
    "spot_crossverify_daily",
    // Dhan live-WS vs Dhan REST 15:31 cross-verification (2026-08-09, the
    // 16-connection live-feed revival): one row per divergent/missing cell /
    // one row per trading-day summary. Same SEBI-audit class and DAY
    // partitioning as the two cross-verify pairs above.
    //
    // This comparison carries more weight than its siblings: the Dhan feed has
    // no sequence number and no snapshot-on-subscribe, so this is the ONLY
    // ground truth available for whether the live capture is complete. The
    // cell table is bounded by divergences, not by instruments, so it is
    // normally near-empty — a large day IS the signal.
    "dhan_live_crossverify_cell_audit",
    "dhan_live_crossverify_daily",
    // The vendor's own 1-minute tape, captured verbatim by the same 15:41
    // sweep that produces the two rows above (2026-08-26, Item 38). It is
    // the ONLY copy of what Dhan actually answered: without it a divergence
    // verdict can be read but never re-checked by hand, because the REST
    // side was judged and then discarded.
    //
    // DAY-partitioned and swept exactly like its two siblings, but it is NOT
    // near-empty like them: the cell table is bounded by divergences, this
    // one is bounded by INSTRUMENTS. One rotation third (~290 of ~865 spots)
    // x 375 session minutes ~= 108K rows/day at full success, ~30 MB/day at
    // the measured ~272 B/row, so ~2.7 GB across the 90-day hot window. At
    // today's measured 50-successful-fetches ceiling it is ~19K rows/day.
    // Stated as a number rather than "trivial" because it is the largest
    // per-day writer in this list and the volume is what the retention sweep
    // exists to bound.
    "dhan_rest_1m_tape",
    // SPOT1M-01/02 (2026-07-12, per-minute REST pipeline PR-2): one row per
    // fetched (minute, index) — ~1,125 rows/day (375 min × 3 IDX_I SIDs),
    // trivial disk; same DAY partitioning + retention class as the
    // daily-data tables above; `feed` is in the DEDUP key.
    "rest_spot_1m",
    // CHAIN-03 (2026-07-12, per-minute REST pipeline PR-3): one row per
    // fetched (minute, underlying, expiry, strike, leg) — ~1-3K rows/min
    // worst case (~70 MB/day at wide chains; disk envelope flagged as an
    // operator retention follow-up in option_chain_1m_persistence.rs);
    // same DAY partitioning + retention class; `feed` is in the DEDUP key.
    "rest_option_chain_1m",
    // Partition archive→verify→drop forensic chain (2026-07-13, disk-pressure
    // remediation): one row per archive attempt outcome — same SEBI-audit
    // class + DAY partitioning as the audit tables above; `feed` is in the
    // DEDUP key (label `all`: an archived partition contains EVERY feed's
    // rows). Tiny (≤ a few hundred rows/day) — the 90d standard class.
    "partition_archive_audit",
    // SPOT1M-01/02 leg=contract_1m (2026-07-13, Groww REST plan PR-4 — the
    // fill-model leg): one row per fetched (minute, contract) — bounded by
    // the per-minute selection cap (~30 contracts × 375 min ≈ ~11K rows/day,
    // trivial disk); same DAY partitioning + retention class; `feed` +
    // `exchange_segment` are in the DEDUP key.
    "rest_option_contract_1m",
    // SPOT1M-02 stages audit_ensure_* (2026-07-13, Groww spot-1m PR-2): one
    // row per REST fetch attempt outcome per (minute, symbol, feed, leg) —
    // ~1-2K rows/day for the Groww spot leg (375 min x 3 symbols x attempts),
    // trivial disk; same DAY partitioning + SEBI retention class as the audit
    // tables above; `feed` + `exchange_segment` are in the DEDUP key.
    "rest_fetch_audit",
    // TF-VERIFY-01/02 (2026-07-13, daily timeframe-consistency verifier):
    // one row per finding cell where a stored higher-TF candle disagrees
    // with its recompute-from-1m — bounded at 10K rows/run by
    // TF_VERIFY_MAX_AUDIT_ROWS_PER_RUN, normally ~0; same SEBI-audit class
    // + DAY partitioning as cross_verify_1m_audit; `feed` is in the DEDUP key.
    "tf_consistency_audit",
    // AUDIT-06 / STORAGE-GAP-03 (2026-07-14, cluster-C order-side): one row
    // per order lifecycle event / per P&L snapshot — the strict SEBI 5y
    // order-audit class (disaster-recovery.md: "order_audit is the strict
    // 5y SEBI-mandate table"): 90d hot in QuestDB, then the DAY sweep's
    // detach→S3-archive leg owns the cold path exactly like the audit
    // tables above. Tiny in dry-run (a handful of paper rows/day + 1 OnEod
    // pnl heartbeat row); `feed` is in both DEDUP keys.
    "order_audit",
    "pnl_audit",
    // ORDER-EVT-01 (2026-07-18, full-fidelity push-event capture): one row
    // per received broker order/position push event, BOTH feeds — the same
    // Standard 90d order-audit class as order_audit/pnl_audit above (90d hot
    // in QuestDB, then the DAY sweep's detach→S3-archive cold path). Tiny in
    // paper mode (a handful of rows/day); `feed` is in both DEDUP keys.
    "order_leg_pnl",
    "order_update_events",
    "position_update_events",
    // LF-5 (2026-11-12, owner Quote 57): one row per PAPER order event of the
    // live signal-timing work (decision, sent, ack, fill, ...). The same
    // order-audit class as order_audit above: 90d hot, then copied to S3 and
    // verified before the partition leaves the box; the S3 copy is never
    // deleted. A few dozen rows per signal, paper only today; `feed` is in
    // the DEDUP key.
    "live_order_events",
    // LF-7 (2026-11-12): one row per trading day, the daily live paper fill
    // calibration report's summary. Same order-audit class and DAY sweep as
    // live_order_events above; `feed` is in the DEDUP key.
    "live_fill_report_daily",
    // (2026-12-24) the strategies' trade diary: one row per opened and one per
    // finished PAPER trade plus one per strategy day, and one row per finished
    // candle a strategy was shown (at most `[trade_diary]
    // bar_rows_per_day_max` a day). Same order-audit class and DAY sweep;
    // `segment` and `feed` are in both DEDUP keys.
    "strategy_trades",
    "strategy_bar_values",
    // CADENCE-04) (2026-07-20, cross-fill visibility, operator directive):
    // one row per cadence cross-fill firing / Groww fallback launch — a
    // handful of rows/day by construction (one per degraded lane per
    // cycle); same DAY partitioning + SEBI audit retention class as the
    // audit tables above. `lane` is the per-feed identity in its DEDUP key.
];

/// Tables EXEMPT from retention sweeping — NEVER detached or dropped.
///
/// `instrument_lifecycle` is the SEBI point-in-time master: every instrument
/// EVER observed, never deleted (daily-universe §5/§25). It must stay whole for
/// point-in-time reconstruction, so it is never swept even though it is
/// `PARTITION BY DAY`. It is small (~219K rows) so it does not need sweeping.
///
/// `index_constituency` (added 2026-06-28, ts-pin fix) is a CURRENT-STATE
/// index→constituents master with its designated `ts` pinned to constant epoch
/// 0 — so EVERY row sits in the `1970-01-01` partition. If it were swept, that
/// (always >90d-old) partition would be detached every run, removing the live
/// master. It is small (~742 rows) + fully re-derivable from CSV each boot, so
/// it is exempt exactly like `instrument_lifecycle`.
///
/// The three `spot_1m_rest` / `option_chain_1m` / `option_contract_1m_rest`
/// entries (added 2026-08-14) are the PRE-RENAME names, and they are exempt for
/// a different reason than the two above: **they name a table that ceases to
/// exist.** The boot migration issues `RENAME TABLE '<old>' TO '<new>'`
/// (`spot_1m_rest_persistence.rs`, `option_chain_1m_persistence.rs`,
/// `option_contract_1m_rest_persistence.rs`), which carries every row forward
/// under the new name — so after the first boot on this build there is no old
/// table left to sweep. They are listed only because their `LEGACY_*_TABLE`
/// constants still exist to drive that rename, and
/// `partition_retention_coverage_guard` — correctly — demands a decision for
/// every table-name constant in the crate rather than letting one slip through
/// undeclared.
///
/// Putting them in a SWEEP list instead would be wrong twice over: the sweeper
/// would issue partition detaches against a name that no longer resolves, and
/// the real data would be swept anyway under its new name, which is already
/// covered above. Exempt is the honest answer, and it costs nothing — the row
/// data itself is retained and swept under the new name.
///
/// **CORRECTION, same day (2026-08-14).** The paragraph above named all three
/// modules as issuing the rename. That was true of two of them:
/// `option_contract_1m_rest_persistence.rs` had NO rename at all — its
/// `LEGACY_*` constant existed but nothing consumed it, so on any box that had
/// already written that table the CREATE would mint an empty table beside the
/// populated one, and this exemption would have shielded the resulting orphan
/// from ever being swept. The missing rename was added in the same change.
///
/// **SECOND CORRECTION, same day, and this one matters more.** Adding the
/// rename does NOT make the reasoning above hold — an earlier version of this
/// paragraph claimed it did, which repeated the exact error it was written to
/// record. A rename that is ISSUED is not a rename that SUCCEEDED. If the new
/// name already exists (a box that ran the CREATE-without-rename build, or a
/// rollback to a pre-rename build whose ILP writer re-creates the old name),
/// QuestDB refuses the rename and BOTH tables survive — at which point this
/// list exempts a populated, growing, SEBI-retained orphan from ever being
/// swept, silently, on a 100 GB root.
///
/// What actually discharges the exemption is DETECTION, not intent:
/// `try_rename_legacy_table` probes for the legacy table after any refusal and
/// returns `LegacyRenameOutcome::Split` when it is still there, and all three
/// call sites turn that into a coded `error!` plus a `*_persist_errors_total`
/// increment on EVERY boot until an operator resolves it. So the exemption is
/// safe in the only sense that can be verified at runtime: either the old table
/// is gone (nothing to sweep) or its continued existence is loud.
///
/// **Un-discharged today:** `option_contract_1m_rest`. Its `ensure_*` has one
/// caller, `groww_contract_1m_boot`, gated on `groww_contract_1m.enabled`,
/// which `config/base.toml` ships `false`. The rename and its split detection
/// therefore do not execute in the shipped configuration, so that third
/// exemption rests on nothing being written to the table either. Stated rather
/// than assumed — a retention exemption granted on a premise that does not hold
/// is the failure mode this list must never carry, and it has now been recorded
/// twice in one day for the same reason.
///
/// **CORRECTED 2026-09-03 — the paragraph above is stale in the direction that
/// matters, and the correction makes the exemption SAFER, not weaker.** The
/// 2026-08-21 Groww removal deleted `groww_contract_1m_boot` outright, so
/// `ensure_option_contract_1m_rest_table` now has **ZERO callers anywhere** —
/// not one caller behind a `false` flag. The table is therefore never CREATED,
/// which is stronger than never written: MEASURED on the box the same day,
/// `SELECT count() FROM rest_option_contract_1m` returns `table does not
/// exist`, and `tables()` lists no name containing "contract".
///
/// So the exemption is discharged by absence: there is no table to sweep and
/// none can appear while nothing calls the DDL. It stays on this list rather
/// than moving to a sweep list because `OPTION_CONTRACT_1M_REST_TABLE` still
/// exists as a constant and `partition_retention_coverage_guard` — correctly —
/// demands a decision for every table-name constant in the crate; pointing a
/// sweeper at a name that cannot resolve would be the worse answer.
///
/// The reusable half: a comment naming a caller is a claim with a date on it,
/// and this one outlived its caller by thirteen days. Cite the SYMBOL and let
/// grep settle it — which is exactly how this was caught.
pub(crate) const RETENTION_EXEMPT_TABLES: &[&str] = &[
    "instrument_lifecycle",
    "index_constituency",
    // Pre-2026-08-14 names, renamed forward at boot — see the doc comment above.
    "spot_1m_rest",
    "option_chain_1m",
    "option_contract_1m_rest",
    // Pre-2026-09-12 name of `top_volume`. Until 2026-09-22 a boot renamed it
    // forward; since then nothing writes or renames it, and the one-shot
    // fresh-start reset drops it. Exempt because the constant still exists, so
    // the coverage guard demands a decision, and a sweeper pointed at a name
    // with no writer would only ever find it absent.
    "top_volume_rank",
    // The one-shot fresh-start reset's own log (`fresh_start_reset.rs`). One
    // row per reset id, never partitioned, never swept: dropping a row would
    // let the one-shot wipe run a SECOND time on the next out-of-session boot.
    "schema_reset_log",
    // The one-off 20 Nov repair's own record (daily-universe Quote 63,
    // `day_repair_audit_persistence.rs`): a few hundred rows once, the only
    // record of a destructive repair, so kept and never swept.
    "day_repair_audit",
    // (2026-12-24) which company joined or left which index, and when. A
    // handful of rows a day after the first load, and a question about any past
    // day needs every row before it, so it is kept whole like
    // `index_constituency`.
    "index_membership_changes",
    // (2026-12-24) one row per thing that happened to our Dhan token. A
    // handful a day, so it is kept whole and never swept; `feed` is in the
    // DEDUP key (an account, not an instrument, so no segment).
    "token_event_audit",
];

/// Scratch tables: their owner creates them fresh for every run and drops them after, so
/// they never hold more than one run's rows and need no sweep. Not market
/// data and not audit records, so they are neither swept, exempt, nor
/// exported by the destructive operator actions.
///
/// - `contract_name_repair_map` (2026-10-10, plan item 56): the one-day name
///   list the after-close contract name repair joins against
///   (`contract_name_repair`), created fresh for each day and dropped after it.
///
/// (2026-10-29: the restore rehearsal's `rebuild_probe_` prefix left this
/// list with the one-off rebuild tool that created it.)
#[cfg(test)]
const SCRATCH_TABLES: &[&str] = &["contract_name_repair_map"];

/// Every table the retention system knows about, de-duplicated and sorted —
/// the measurement set for `table_storage_probe`.
///
/// Built from the retention lists themselves rather than a second hand-kept
/// list, so a table added to retention is measured automatically and the two
/// can never drift. Includes the retention-EXEMPT tables deliberately: they
/// are exempt from being SWEPT, not from occupying disk, and a current-state
/// master that quietly grows is exactly the sort of thing nobody notices
/// until a volume fills.
#[must_use]
pub fn all_managed_table_names() -> Vec<&'static str> {
    let mut names: Vec<&'static str> = HOUR_PARTITIONED_TABLES.to_vec();
    names.extend_from_slice(DAY_PARTITIONED_TABLES);
    // 2026-09-18 — the EMITTED set: a dropped table has no `table_storage()` row,
    // so measuring the retired fifteen would log a probe failure every cycle.
    names.extend_from_slice(&crate::shadow_persistence::emitted_candle_table_names());
    // 2026-10-22 (plan item 62): still on the box until copied (Quote 34).
    names.extend_from_slice(&crate::shadow_persistence::ARCHIVE_ONLY_CANDLE_TABLES);
    names.extend_from_slice(RETENTION_EXEMPT_TABLES);
    names.sort_unstable();
    names.dedup();
    names
}

// `rebuild_keep_tables` (the 2026-10-22 rebuild and Quote 35 wipe keep-list:
// every DAY-partitioned and retention-EXEMPT table) was DELETED 2026-10-29
// with the one-off rebuild and wipe tools, its only callers, after their
// 2026-10-28 runs (rust-only lock §§0.13/0.14).

// ---------------------------------------------------------------------------
// Partition Manager
// ---------------------------------------------------------------------------

/// Manages QuestDB partition lifecycle (detach old partitions).
pub struct PartitionManager {
    base_url: String,
    client: Client,
    retention_days: u32,
}

impl PartitionManager {
    /// Creates a new partition manager.
    ///
    /// # Arguments
    /// * `config` — QuestDB connection config.
    /// * `retention_days` — Hot partition retention in days (0 = disabled).
    // TEST-EXEMPT: HTTP client creation — requires live QuestDB
    pub fn new(config: &QuestDbConfig, retention_days: u32) -> Result<Self> {
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(PARTITION_DDL_TIMEOUT_SECS))
            .build()
            .context("failed to create HTTP client for partition manager")?;

        Ok(Self {
            base_url: format!("http://{}:{}/exec", config.host, config.http_port),
            client,
            retention_days,
        })
    }

    /// Detaches all partitions older than the retention window.
    ///
    /// Iterates over all known tables and detaches partitions where
    /// the partition timestamp is older than `now - retention_days`.
    ///
    /// Returns the total count of partitions detached.
    // TEST-EXEMPT: requires live QuestDB with populated tables
    pub async fn detach_old_partitions(&self) -> Result<u32> {
        if self.retention_days == 0 {
            info!("partition detach disabled (retention_days=0)");
            return Ok(0);
        }

        let cutoff_days = self.retention_days;
        let mut total_detached: u32 = 0;

        info!(
            retention_days = cutoff_days,
            hour_tables = HOUR_PARTITIONED_TABLES.len(),
            day_tables = DAY_PARTITIONED_TABLES.len(),
            "starting partition detach cycle"
        );

        // HOUR-partitioned tables. Defense-in-depth: never sweep an exempt
        // (SEBI point-in-time, never-delete) table even if one is mistakenly
        // added to a sweep list — the exempt set is the final guard.
        for table in HOUR_PARTITIONED_TABLES {
            if RETENTION_EXEMPT_TABLES.contains(table) {
                continue;
            }
            match self
                .detach_partitions_for_table(table, cutoff_days, "HOUR")
                .await
            {
                Ok(count) => {
                    total_detached = total_detached.saturating_add(count);
                    if count > 0 {
                        info!(table, detached = count, "partitions detached");
                    }
                }
                Err(err) => {
                    warn!(?err, table, "failed to detach partitions");
                }
            }
        }

        // DAY-partitioned audit/data tables (same exempt guard as the HOUR loop).
        for table in DAY_PARTITIONED_TABLES {
            if RETENTION_EXEMPT_TABLES.contains(table) {
                continue;
            }
            match self
                .detach_partitions_for_table(table, cutoff_days, "DAY")
                .await
            {
                Ok(count) => {
                    total_detached = total_detached.saturating_add(count);
                    if count > 0 {
                        info!(table, detached = count, "partitions detached");
                    }
                }
                Err(err) => {
                    warn!(?err, table, "failed to detach partitions");
                }
            }
        }

        // The 5 live candle tables (`candles_1m` … `candles_1d`), DAY-partitioned.
        // Derived from `candle_table_names()` (the single source of truth,
        // `TfIndex::table_name()`) so the swept names can NEVER drift from what is
        // actually created/written. This is the dominant disk-growth source —
        // #1022 named phantom `candles_*_shadow` tables and missed it.
        // 2026-09-18 — the EMITTED set. Keeping all TF_COUNT names here would ask
        // QuestDB about fifteen tables this boot has just dropped, once per retention
        // cycle, forever: each returns an error the loop logs as a warn, which trains
        // an operator to discount a real one.
        // 2026-10-22 (plan item 62): plus the two archive-only tables
        // (`candles_3s`, `candles_5s`), which nothing writes now but whose
        // partitions still age out through the same archive-then-detach path.
        for table in crate::shadow_persistence::emitted_candle_table_names()
            .into_iter()
            .chain(crate::shadow_persistence::ARCHIVE_ONLY_CANDLE_TABLES)
        {
            if RETENTION_EXEMPT_TABLES.contains(&table) {
                continue;
            }
            match self
                .detach_partitions_for_table(table, cutoff_days, "DAY")
                .await
            {
                Ok(count) => {
                    total_detached = total_detached.saturating_add(count);
                    if count > 0 {
                        info!(table, detached = count, "partitions detached");
                    }
                }
                Err(err) => {
                    warn!(?err, table, "failed to detach partitions");
                }
            }
        }

        info!(total_detached, "partition detach cycle complete");

        Ok(total_detached)
    }

    /// Detaches old partitions for a single table.
    ///
    /// Lists partitions via QuestDB's `table_partitions()` (filtered to those
    /// older than the retention cutoff), then `ALTER TABLE DETACH PARTITION`
    /// for the INACTIVE ones — the active (currently-written) partition is
    /// never selected (QuestDB forbids detaching it, and it may hold
    /// current-day data).
    async fn detach_partitions_for_table(
        &self,
        table: &str,
        cutoff_days: u32,
        _partition_by: &str,
    ) -> Result<u32> {
        // Query partitions older than the retention cutoff. The cutoff/lookback
        // filter stays server-side (unchanged) to preserve the exact retention
        // semantics and avoid re-deriving an IST cutoff in Rust (the +5:30
        // timestamp landmine in data-integrity.md). We project `active` so the
        // active-partition EXCLUSION can be done by the pure, unit-testable
        // `select_partitions_to_detach` below.
        let list_sql = build_detach_list_sql(table, cutoff_days);

        let response = self
            .client
            .get(&self.base_url)
            .query(&[("query", &list_sql)])
            .send()
            .await
            .context("partition list query failed")?;

        if !response.status().is_success() {
            let status = response.status();
            let body = response
                .text()
                .await
                .unwrap_or_default()
                .chars()
                .take(200)
                .collect::<String>(); // O(1) EXEMPT: error logging
            // Wave-33 Attacker 2 M4: only a genuine QuestDB HTTP 400
            // "table does not exist" is benign; 5xx, 401/403, and unexpected
            // 4xx MUST surface as `Err` so retention failures are never masked.
            if is_table_does_not_exist_error(status.as_u16(), &body) {
                debug!(
                    %status,
                    body,
                    table,
                    "partition list query returned table-does-not-exist (skipping)"
                );
                return Ok(0);
            }
            anyhow::bail!(
                "partition list query failed for table {table} with HTTP {status}: {body}"
            );
        }

        let body = response
            .text()
            .await
            .context("failed to read partition list response")?;

        let rows = parse_partition_rows(&body).ok_or_else(|| {
            anyhow::anyhow!("malformed or error partition list response for table {table}")
        })?;
        // Fix (2026-07-09): detach the aged-out INACTIVE partitions, NEVER the
        // active one. The previous predicate selected only `active = true`,
        // which is contradictory with the cutoff filter (the active partition
        // is the newest, never older than the cutoff), so the sweep detached
        // ZERO partitions — a silent no-op.
        let partition_names = select_partitions_to_detach(&rows);

        if partition_names.is_empty() {
            return Ok(0);
        }

        // Proof the fixed predicate is non-vacuous: how many partitions were
        // SELECTED for detach this sweep (intent). Effect is
        // `tv_partition_detach_total` below (successful detaches only); a
        // sustained `selected > detached` gap signals detach DDLs failing.
        // Cold once-daily path, no labels (zero cardinality risk).
        metrics::counter!("tv_partition_detach_selected_total")
            .increment(partition_names.len() as u64);

        let mut detached: u32 = 0;
        for name in &partition_names {
            let detach_sql = format!("ALTER TABLE {} DETACH PARTITION LIST '{}'", table, name);

            match self
                .client
                .get(&self.base_url)
                .query(&[("query", &detach_sql)])
                .send()
                .await
            {
                Ok(resp) if resp.status().is_success() => {
                    detached = detached.saturating_add(1);
                    metrics::counter!("tv_partition_detach_total").increment(1);
                    debug!(table, partition = name, "partition detached");
                }
                Ok(resp) => {
                    let status = resp.status();
                    let body = resp
                        .text()
                        .await
                        .unwrap_or_default()
                        .chars()
                        .take(200)
                        .collect::<String>(); // O(1) EXEMPT: error logging
                    warn!(%status, body, table, partition = name, "partition detach failed");
                }
                Err(err) => {
                    warn!(
                        ?err,
                        table,
                        partition = name,
                        "partition detach request failed"
                    );
                }
            }
        }

        Ok(detached)
    }
}

/// Returns `true` ONLY when QuestDB returned HTTP 400 indicating the queried
/// table does not exist yet (case-insensitive `"table does not exist"`).
/// 5xx, 401/403, and unexpected 4xx responses return `false` so callers
/// propagate an error instead of silently returning `Ok(0)` (Wave-33 M4).
#[must_use]
pub fn is_table_does_not_exist_error(status_code: u16, body: &str) -> bool {
    status_code == 400 && body.to_ascii_lowercase().contains("table does not exist")
}

/// A single row from QuestDB's `table_partitions('<table>')` result that the
/// retention sweep needs to decide whether to detach.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PartitionRow {
    /// Partition name (e.g. `2026-04-01` for DAY, `2026-04-01T09` for HOUR).
    pub(crate) name: String,
    /// `true` for the single currently-written partition. QuestDB refuses to
    /// detach the active partition, so it is NEVER selected for detach.
    pub(crate) active: bool,
}

/// Builds the partition-list SQL for a single table.
///
/// The cutoff/lookback filter is server-side (`minTimestamp < dateadd('d',
/// -N, now())`) to preserve the existing retention semantics exactly. `active`
/// is projected so the active-partition exclusion is done by
/// [`select_partitions_to_detach`] (pure + unit-testable), NOT in SQL — the
/// previous `AND active = true` predicate was the bug (it selected only the
/// active partition, which is contradictory with the cutoff and which QuestDB
/// refuses to detach, so ZERO partitions were ever detached).
///
/// `table` is ALWAYS a trusted compile-time / derived constant (one of
/// `HOUR_PARTITIONED_TABLES`, `DAY_PARTITIONED_TABLES`, or
/// `candle_table_names()`) — never external input — so it is not
/// injection-validated here; the untrusted `name` values are validated by
/// [`is_valid_partition_name`] before they reach a DETACH statement.
// TEST-EXEMPT: covered by test_eligibility_boundary_hot_days_minus_one_stays_hot
pub(crate) fn build_detach_list_sql(table: &str, cutoff_days: u32) -> String {
    format!(
        "SELECT name, active FROM table_partitions('{}') \
         WHERE minTimestamp < dateadd('d', -{}, now())",
        table, cutoff_days
    )
}

/// Hour-granular twin of [`build_detach_list_sql`], judged by each hour's END.
///
/// The same query as the day builder but for the unit (`'h'`), the IST shift
/// of `now()` (below) and the window: it selects
/// `minTimestamp < now_ist − (N + 1) h`. An hour partition starts at or
/// before its `minTimestamp` and ends one hour after its start, so every
/// partition selected ENDED at least `N` hours ago. Kept as a separate
/// function rather than a unit parameter so the two call paths are visibly
/// different at every call site: the day path is safe for every table, the
/// hour path only for the closed list `partition_archive::HOUR_PATH_TABLES`.
///
/// ⚠ CHANGED 2026-11-07 (PR AA step 3, owner Quote 51 "more than 4 hours
/// old"): this used `now_ist − N h` on `minTimestamp`, which judged an hour
/// by its START, so an hour that ended only `N − 1` hours ago was selected
/// (the 11:00 hour at 15:00 with `N = 4`). Judging by the end keeps one more
/// hour on the box and makes the 4-hour floor a floor on the hour's end.
///
/// `table` is the same trusted-constant class as the day builder: it comes
/// from `partition_archive::HOUR_PATH_TABLES`, never from external input.
// TEST-EXEMPT: covered by the_hour_query_differs_from_the_day_query_only_in_its_unit
pub(crate) fn build_closed_hour_list_sql(table: &str, cutoff_hours: u32) -> String {
    // `now()` is UTC. `minTimestamp` on these tables is IST-SHIFTED — the
    // stamping sites add IST_UTC_OFFSET_NANOS, which `depth_persistence`'s own
    // header records as a deliberate 2026-08-19 correction. Comparing the two
    // frames directly makes the real cutoff N + 5.5 hours.
    //
    // At the shipped `depth_hot_hours = 4` that is 9.5 hours, so an hour of
    // depth written at 09:00 IST first becomes eligible at 18:30 IST — an hour
    // AFTER the box stops. The mid-session reclaim this function exists for
    // could never fire once, and a pressure episode at 14:00 selected ZERO
    // partitions while the disk filled.
    //
    // Shifting `now()` into the same IST frame as the data is the whole fix.
    // The DAY twin above carries the identical bias and absorbs it — 5.5 hours
    // against a 1-day unit is noise — which is exactly why it went unnoticed
    // until the unit shrank to hours and the bias became larger than the
    // window itself.
    //
    // `+ 1`: the window is measured from the hour's END (see the doc above).
    format!(
        "SELECT name, active FROM table_partitions('{}') \
         WHERE minTimestamp < dateadd('h', -{}, dateadd('s', {}, now()))",
        table,
        cutoff_hours.saturating_add(1),
        tickvault_common::constants::IST_UTC_OFFSET_SECONDS
    )
}

/// Day-granular ARCHIVE list for a table whose `ts` is IST stored as Z.
///
/// Added 2026-11-15 (audit live-4). The same query as
/// [`build_detach_list_sql`] with `now()` shifted into the IST frame, as
/// [`build_closed_hour_list_sql`] does: `minTimestamp < now_ist − N d`. The
/// UTC form compared IST stamps with UTC `now()`, so for `ticks` (N = 1) the
/// hours from 11:00 IST of day D became eligible only at about 16:30 IST of
/// D+1, the box stop, and reached S3 on D+2.
///
/// Safe at N = 1: today's partitions have `minTimestamp` at or after today
/// 00:00 IST, which is always later than `now_ist − 24 h`, so they are never
/// selected. Used ONLY by the archive worklist for the IST-stamped market-data
/// classes (`Intraday`, `Depth`); the retention detach keeps
/// [`build_detach_list_sql`] unchanged.
///
/// `table` is the same trusted-constant class as the day builder.
pub(crate) fn build_ist_day_list_sql(table: &str, cutoff_days: u32) -> String {
    format!(
        "SELECT name, active FROM table_partitions('{}') \
         WHERE minTimestamp < dateadd('d', -{}, dateadd('s', {}, now()))",
        table,
        cutoff_days,
        tickvault_common::constants::IST_UTC_OFFSET_SECONDS
    )
}

/// Validates a QuestDB partition name before it is interpolated into a
/// `DETACH PARTITION LIST '<name>'` DDL statement.
///
/// QuestDB partition names are either `YYYY-MM-DD` (DAY) or `YYYY-MM-DDTHH`
/// (HOUR). QuestDB's `/exec` endpoint has NO parameterized-query mechanism, so
/// the name is string-interpolated; a name carrying a quote or DDL keyword
/// (only possible from a corrupt / MITM'd QuestDB response, since the value is
/// second-order data we did not author) would break out of the string literal.
/// This fail-closed allowlist — digits, `-`, and a single `T` only — makes such
/// a name impossible to inject: it is rejected here and never selected for
/// detach.
pub(crate) fn is_valid_partition_name(name: &str) -> bool {
    // DAY: "2026-04-01" (10) or HOUR: "2026-04-01T09" (13). Allow the small
    // range rather than a strict length so future QuestDB partition-by widths
    // still pass, while a quote / space / DDL keyword can never appear.
    !name.is_empty()
        && name.len() <= 20
        && name
            .chars()
            .all(|c| c.is_ascii_digit() || c == '-' || c == 'T')
}

/// Selects the partition NAMES to DETACH from the parsed `table_partitions`
/// rows: every partition that is NOT active AND whose name is a
/// well-formed partition name (see [`is_valid_partition_name`]). The rows are
/// already restricted to those older than the retention cutoff by
/// [`build_detach_list_sql`], so the remaining decision is "exclude the active
/// (current-day) partition" plus the fail-closed name allowlist.
///
/// This is the fix for the retention no-op bug: the previous SQL predicate
/// selected `active = true` (only the active partition, which QuestDB refuses
/// to detach and which is never older than the cutoff), so the sweep detached
/// nothing. Detaching only INACTIVE partitions can never touch the active /
/// current-day partition, in the common case AND in the edge case where a table
/// has not been written for more than `retention_days` (its active partition
/// would pass the SQL cutoff but is still excluded here).
pub(crate) fn select_partitions_to_detach(rows: &[PartitionRow]) -> Vec<String> {
    rows.iter()
        .filter(|row| !row.active && is_valid_partition_name(&row.name))
        .map(|row| row.name.clone())
        .collect()
}

/// Parses partition rows (`name`, `active`) from QuestDB's JSON response.
///
/// Expected format:
/// `{"columns":[{"name":"name",...},{"name":"active",...}],"dataset":[["2026-04-01",false],...],...}`
///
/// Columns are located BY NAME (robust to projection reordering). Fails CLOSED
/// (Wave-32 F09): returns `None` on invalid JSON, an `"error"` envelope,
/// missing `columns`/`dataset`/`name`/`active`, or ANY malformed row so
/// callers never mistake a broken response for an empty table.
pub(crate) fn parse_partition_rows(json: &str) -> Option<Vec<PartitionRow>> {
    // O(1) EXEMPT: begin — JSON parsing for DDL response (cold path, not hot)
    let parsed: serde_json::Value = serde_json::from_str(json).ok()?;
    if parsed.get("error").is_some() {
        return None;
    }

    // Map column name -> index so we do not rely on projection order.
    let columns = parsed.get("columns")?.as_array()?;
    let mut name_idx: Option<usize> = None;
    let mut active_idx: Option<usize> = None;
    for (idx, col) in columns.iter().enumerate() {
        match col.get("name").and_then(|n| n.as_str()) {
            Some("name") => name_idx = Some(idx),
            Some("active") => active_idx = Some(idx),
            _ => {}
        }
    }
    let (name_idx, active_idx) = (name_idx?, active_idx?);

    let dataset = parsed.get("dataset")?.as_array()?;
    let mut rows = Vec::with_capacity(dataset.len());
    for row in dataset {
        let cols = row.as_array()?;
        let name = cols.get(name_idx)?.as_str()?.to_string();
        let active = cols.get(active_idx)?.as_bool()?;
        rows.push(PartitionRow { name, active });
    }
    Some(rows)
    // O(1) EXEMPT: end
}

/// The SQL that lists every partition of `table` with its size on disk
/// (PR AA step 5, owner Quote 51): `name` and `diskSize` (bytes) from
/// QuestDB's `table_partitions`. The daily leg sums one session day's
/// partitions to size its free-space target.
///
/// No filter in SQL: the day is matched on the partition NAME in Rust
/// ([`sum_partition_bytes_on_day`]), which needs no knowledge of how each
/// table stamps `ts`. `table` is a trusted constant from
/// `partition_archive::HOUR_PATH_TABLES`, never external input.
pub(crate) fn build_partition_size_sql(table: &str) -> String {
    format!("SELECT name, diskSize FROM table_partitions('{table}')")
}

/// Parses `(name, diskSize)` rows from QuestDB's `/exec` JSON.
///
/// Columns are found by name. Fails CLOSED: `None` when the body is not
/// JSON, a column is missing, or any row has a missing, negative or
/// non-integer size, so a half-read answer is never summed as if it were
/// whole. An empty dataset is `Some(vec![])`. O(rows), cold path.
pub(crate) fn parse_partition_sizes(json: &str) -> Option<Vec<(String, u64)>> {
    // O(1) EXEMPT: begin — JSON parsing of a once-a-day size listing (cold path)
    let parsed: serde_json::Value = serde_json::from_str(json).ok()?;
    let columns = parsed.get("columns")?.as_array()?;
    let mut name_idx: Option<usize> = None;
    let mut size_idx: Option<usize> = None;
    for (idx, col) in columns.iter().enumerate() {
        match col.get("name").and_then(|n| n.as_str()) {
            Some("name") => name_idx = Some(idx),
            Some("diskSize") => size_idx = Some(idx),
            _ => {}
        }
    }
    let (name_idx, size_idx) = (name_idx?, size_idx?);
    let dataset = parsed.get("dataset")?.as_array()?;
    let mut rows = Vec::with_capacity(dataset.len());
    for row in dataset {
        let cols = row.as_array()?;
        let name = cols.get(name_idx)?.as_str()?.to_string();
        let size = cols.get(size_idx)?.as_u64()?;
        rows.push((name, size));
    }
    Some(rows)
    // O(1) EXEMPT: end
}

/// Bytes of the partitions that belong to IST day `day`: a DAY partition
/// named `YYYY-MM-DD` or an HOUR partition named `YYYY-MM-DDTHH`.
/// Saturating, so a hostile size can never wrap. O(rows), pure.
pub(crate) fn sum_partition_bytes_on_day(rows: &[(String, u64)], day: chrono::NaiveDate) -> u64 {
    let prefix = day.format("%Y-%m-%d").to_string();
    rows.iter()
        .filter(|(name, _)| {
            name.strip_prefix(prefix.as_str())
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('T'))
        })
        .fold(0_u64, |sum, (_, bytes)| sum.saturating_add(*bytes))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hour_partitioned_tables_not_empty() {
        assert!(!HOUR_PARTITIONED_TABLES.is_empty());
    }

    #[test]
    fn test_day_partitioned_tables_not_empty() {
        assert!(!DAY_PARTITIONED_TABLES.is_empty());
    }

    #[test]
    fn test_all_table_names_lowercase() {
        for table in HOUR_PARTITIONED_TABLES {
            assert_eq!(
                *table,
                table.to_ascii_lowercase(),
                "table name must be lowercase: {}",
                table
            );
        }
        for table in DAY_PARTITIONED_TABLES {
            assert_eq!(
                *table,
                table.to_ascii_lowercase(),
                "table name must be lowercase: {}",
                table
            );
        }
    }

    #[test]
    fn test_no_duplicate_tables() {
        let mut all_tables: Vec<&str> =
            Vec::with_capacity(HOUR_PARTITIONED_TABLES.len() + DAY_PARTITIONED_TABLES.len());
        all_tables.extend_from_slice(HOUR_PARTITIONED_TABLES);
        all_tables.extend_from_slice(DAY_PARTITIONED_TABLES);
        all_tables.sort();
        let before = all_tables.len();
        all_tables.dedup();
        assert_eq!(
            before,
            all_tables.len(),
            "duplicate table in partition lists"
        );
    }

    /// Renamed from `test_ticks_is_the_only_hour_table` on 2026-08-15, when
    /// `market_depth` joined the list. A test whose NAME asserts one thing
    /// while its body asserts another is worse than no test: the next reader
    /// greps the name, believes it, and never opens the body.
    ///
    /// Both entries are HOUR-partitioned for the same reason — they are the
    /// two highest-volume tables on the box, and an hourly partition is what
    /// makes archive→verify→drop possible without dropping a partition that
    /// is still being written. They do NOT share a retention window:
    /// `market_depth` is its own `RetentionClass::Depth` (see
    /// `partition_archive::retention_class`), because at ~21 GB/day the
    /// 35-day market-data window would commit 735 GB on a 100 GB root.
    /// Renamed again on 2026-09-06 when `top_volume_rank` joined, for the
    /// same reason the 2026-08-15 rename happened: a test whose name asserts
    /// two entries while its body asserts three teaches the next reader
    /// something false without them ever opening it.
    ///
    /// `top_volume_rank` earns the HOUR list on volume, not on kind.
    ///
    /// ⚠ CORRECTED 2026-09-12 — this read "~13.4M rows and ~860 MB per
    /// session at the authorized 250-contract ceiling across both option
    /// families", and BOTH halves of that basis are gone. The operator's
    /// 2026-09-12 directive removed the 250-per-family cut (every traded
    /// option contract is persisted) and took the cadence count from two to
    /// four (1s, 3s, 5s, 1m). The figure is therefore withdrawn rather than
    /// rescaled: the new bound is market-dependent, is derived in
    /// `top_volume_rank_persistence`'s own header, and is ASSUMED there
    /// pending the measuring query that header names. What is unchanged, and
    /// is the only thing this row needs, is the DIRECTION: the new figure is
    /// larger, so the HOUR-list placement is more right than before, not less.
    ///
    /// The quiet mistake
    /// available here was `RETENTION_EXEMPT_TABLES` — exempt means never
    /// swept, and a never-swept table that grows most of a gigabyte a day is
    /// the disk-fill class that cost 2026-09-04 an entire trading session.
    #[test]
    fn test_hour_partitioned_list_is_ticks_depth_and_top_volume() {
        assert_eq!(
            HOUR_PARTITIONED_TABLES,
            &[
                "ticks",
                "tick_quotes",
                "market_depth",
                "market_depth_book",
                "option_greeks_1m",
                "top_volume",
                "top_volume_1s",
                "top_volume_3s",
                "top_volume_5s",
                "top_volume_1m",
                "feed_aux_packets",
                crate::option_pcr_persistence::OPTION_PCR_1M_TABLE,
            ]
        );
        assert!(
            HOUR_PARTITIONED_TABLES.contains(&crate::feed_aux_persistence::FEED_AUX_PACKETS_TABLE)
        );
        // Plan item 49e step 3: the array-row depth table is HOUR-partitioned
        // like the level table, pinned against its own name.
        assert!(
            HOUR_PARTITIONED_TABLES.contains(&crate::depth_persistence::MARKET_DEPTH_BOOK_TABLE)
        );
        // 2026-10-22 (plan item 62, Quote 34): nothing writes the four
        // top_volume tables now, but their partitions on the box must keep
        // aging out through the archive-then-detach sweep until copied, so
        // they STAY here (the literal list above pins them).
    }

    #[test]
    fn test_day_list_holds_the_audit_data_tables() {
        // The DAY const holds ONLY the audit/data tables; candle tables are
        // swept via candle_table_names() in detach_old_partitions (see
        // test_candle_tables_are_real_plain_names).
        // NOTE: `index_constituency` was MOVED out of this list to
        // RETENTION_EXEMPT_TABLES (2026-06-28, ts-pin fix) — see
        // test_index_constituency_is_exempt_never_swept below.
        for live in [
            "instrument_fetch_audit",
            "instrument_lifecycle_audit",
            "prev_day_ohlcv",
            "cross_verify_1m_audit",
        ] {
            assert!(
                DAY_PARTITIONED_TABLES.contains(&live),
                "audit/data table not covered by retention sweep: {live}"
            );
        }
        // index_constituency must NOT be in the DAY sweep list anymore — its
        // pinned-ts rows all sit in the 1970 partition, which the sweep would
        // detach every run.
        assert!(
            !DAY_PARTITIONED_TABLES.contains(&"index_constituency"),
            "index_constituency must be RETENTION_EXEMPT, not DAY-swept (ts pinned to epoch 0)"
        );
    }

    #[test]
    fn test_index_constituency_is_exempt_never_swept() {
        // ts-pin fix (2026-06-28): `index_constituency` is a CURRENT-STATE master
        // with its designated ts pinned to epoch 0 → all rows in the 1970
        // partition. It must be exempt (like instrument_lifecycle) so the
        // retention sweep never detaches that >90d partition.
        assert!(
            RETENTION_EXEMPT_TABLES.contains(&"index_constituency"),
            "index_constituency must be retention-exempt (pinned-ts current-state master)"
        );
        assert!(
            !DAY_PARTITIONED_TABLES.contains(&"index_constituency"),
            "index_constituency must NOT be DAY-swept"
        );
        assert!(
            !HOUR_PARTITIONED_TABLES.contains(&"index_constituency"),
            "index_constituency must NOT be HOUR-swept"
        );
    }

    #[test]
    fn test_candle_tables_are_real_plain_names_not_shadow() {
        // The candle tables swept by detach_old_partitions come from the
        // single source of truth. They MUST be plain `candles_<TF>` with no
        // `_shadow` — the exact bug #1022 had (phantom `_shadow` names).
        //
        // The COUNT is deliberately not asserted. It read `21` in the comment
        // and `24` in the assertion for long enough that the two disagreed in
        // the same test, and the 2026-09-19 collapse to 9 frames made both
        // wrong at once. `candle_table_names()` returns `[&str; TF_COUNT]`, so
        // a length assertion is a type-level tautology anyway: it can only
        // ever restate the constant, never check anything.
        //
        // Distinctness IS a real property and nothing else here checked it: a
        // duplicated arm in `TfIndex::table_name` would silently fold two
        // frames into one table, and the sweep would then sweep that table on
        // whichever class won the classifier.
        let names = crate::shadow_persistence::candle_table_names();
        assert!(
            !names.is_empty(),
            "no candle tables — the source of truth has drifted and this \
             guard is vacuous"
        );
        let mut seen: Vec<&str> = Vec::new();
        for name in names {
            assert!(
                name.starts_with("candles_"),
                "candle table name not canonical: {name}"
            );
            assert!(
                !name.contains("_shadow"),
                "candle table must be plain (no _shadow): {name}"
            );
            assert!(
                !seen.contains(&name),
                "two fold frames share the table name {name} — one frame's \
                 bars would land in the other's table"
            );
            seen.push(name);
        }
    }

    #[test]
    fn test_instrument_lifecycle_is_exempt_never_swept() {
        // SEBI point-in-time master — never detached/dropped (daily-universe §5/§25).
        assert!(RETENTION_EXEMPT_TABLES.contains(&"instrument_lifecycle"));
        assert!(
            !HOUR_PARTITIONED_TABLES.contains(&"instrument_lifecycle"),
            "instrument_lifecycle must NEVER be swept (SEBI)"
        );
        assert!(
            !DAY_PARTITIONED_TABLES.contains(&"instrument_lifecycle"),
            "instrument_lifecycle must NEVER be swept (SEBI)"
        );
    }

    #[test]
    fn test_exempt_tables_never_appear_in_a_sweep_list() {
        for ex in RETENTION_EXEMPT_TABLES {
            assert!(!HOUR_PARTITIONED_TABLES.contains(ex));
            assert!(!DAY_PARTITIONED_TABLES.contains(ex));
        }
    }

    // ---- pure selection-predicate tests (the retention no-op fix) ----------

    fn row(name: &str, active: bool) -> PartitionRow {
        PartitionRow {
            name: name.to_string(),
            active,
        }
    }

    #[test]
    fn test_select_partitions_to_detach_excludes_active_selects_inactive() {
        // Fixture already restricted to <cutoff by the SQL: two aged inactive
        // partitions + the active current-day partition.
        let rows = vec![
            row("2026-01-01", false),
            row("2026-01-02", false),
            row("2026-07-09", true), // active current-day partition
        ];
        let selected = select_partitions_to_detach(&rows);
        assert_eq!(selected, vec!["2026-01-01", "2026-01-02"]);
        // The active partition must NEVER be selected for detach.
        assert!(
            !selected.contains(&"2026-07-09".to_string()),
            "active partition must never be detached"
        );
    }

    #[test]
    fn test_regression_old_active_true_predicate_would_detach_wrong_set() {
        // Regression: 2026-07-09 — the OLD `active = true` predicate selected
        // the active partition (the one QuestDB refuses to detach) while the
        // FIXED predicate selects the aged inactive partitions and excludes the
        // active one. Proves the fix is NON-VACUOUS (the two disagree).
        let rows = vec![
            row("2026-01-01", false),
            row("2026-01-02", false),
            row("2026-07-09", true),
        ];
        // Mimic the OLD buggy selection (`active == true`).
        let old_buggy: Vec<String> = rows
            .iter()
            .filter(|r| r.active)
            .map(|r| r.name.clone())
            .collect();
        assert_eq!(
            old_buggy,
            vec!["2026-07-09"],
            "old predicate picked the active partition"
        );
        let fixed = select_partitions_to_detach(&rows);
        assert_ne!(fixed, old_buggy, "fix must diverge from the old predicate");
        assert!(!fixed.contains(&"2026-07-09".to_string()));
        assert_eq!(fixed, vec!["2026-01-01", "2026-01-02"]);
    }

    #[test]
    fn test_select_partitions_to_detach_empty_when_all_active() {
        // A table whose only partition is the active one → detach nothing.
        let rows = vec![row("2026-07-09", true)];
        assert!(select_partitions_to_detach(&rows).is_empty());
    }

    #[test]
    fn test_select_partitions_to_detach_empty_input() {
        assert!(select_partitions_to_detach(&[]).is_empty());
    }

    #[test]
    fn test_is_valid_partition_name_accepts_day_and_hour() {
        assert!(is_valid_partition_name("2026-04-01")); // DAY
        assert!(is_valid_partition_name("2026-04-01T09")); // HOUR
    }

    #[test]
    fn test_is_valid_partition_name_rejects_injection_and_garbage() {
        // A quote / space / DDL keyword can never reach the DETACH statement.
        assert!(!is_valid_partition_name("2026-04-01'; DROP TABLE ticks--"));
        assert!(!is_valid_partition_name("2026-04-01 09"));
        assert!(!is_valid_partition_name("'; DELETE"));
        assert!(!is_valid_partition_name(""));
        assert!(!is_valid_partition_name(
            "2026-04-01T09-with-a-very-long-suffix"
        ));
    }

    #[test]
    fn test_select_partitions_to_detach_skips_injection_name() {
        // A hostile / corrupt partition name is inactive but must NOT be
        // selected for detach (fail-closed allowlist).
        let rows = vec![
            row("2026-01-01", false),
            row("2026-01-02'; DROP TABLE ticks--", false),
        ];
        assert_eq!(select_partitions_to_detach(&rows), vec!["2026-01-01"]);
    }

    // Audit 2026-11-15 (live-4): the archive-only IST day list differs from
    // the retention detach list ONLY by the IST shift of now(); the detach
    // list itself stays UTC.
    #[test]
    fn test_build_ist_day_list_sql_differs_from_the_detach_list_only_by_the_ist_shift() {
        let ist = build_ist_day_list_sql("ticks", 1);
        let utc = build_detach_list_sql("ticks", 1);
        let shift = format!(
            "dateadd('s', {}, now())",
            tickvault_common::constants::IST_UTC_OFFSET_SECONDS
        );
        assert!(ist.contains(&format!("dateadd('d', -1, {shift})")), "{ist}");
        assert_eq!(ist.replace(&shift, "now()"), utc);
        assert!(
            !utc.contains("dateadd('s'"),
            "retention detach stays UTC: {utc}"
        );
    }

    #[test]
    fn test_detach_list_sql_uses_inactive_not_active() {
        // Extreme-check ratchet: the selection must not reintroduce the buggy
        // `active = true` predicate, and must project `active` for the pure
        // Rust exclusion.
        let sql = build_detach_list_sql("ticks", 90);
        assert!(
            !sql.contains("active = true"),
            "must not resurrect the no-op `active = true` predicate: {sql}"
        );
        assert!(
            sql.contains("SELECT name, active"),
            "must project active: {sql}"
        );
        assert!(
            sql.contains("minTimestamp < dateadd('d', -90, now())"),
            "cutoff filter must stay server-side: {sql}"
        );
    }

    // ---- parse_partition_rows tests ---------------------------------------

    #[test]
    fn test_parse_partition_rows_valid() {
        let json = r#"{"columns":[{"name":"name","type":"VARCHAR"},{"name":"active","type":"BOOLEAN"}],"dataset":[["2026-04-01",false],["2026-04-02",true]],"count":2}"#;
        let rows = parse_partition_rows(json).expect("valid JSON must parse");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0], row("2026-04-01", false));
        assert_eq!(rows[1], row("2026-04-02", true));
    }

    #[test]
    fn test_parse_partition_rows_column_order_independent() {
        // active projected BEFORE name — parser locates columns by name.
        let json = r#"{"columns":[{"name":"active","type":"BOOLEAN"},{"name":"name","type":"VARCHAR"}],"dataset":[[false,"2026-04-01"]],"count":1}"#;
        let rows = parse_partition_rows(json).expect("reordered columns must parse");
        assert_eq!(rows, vec![row("2026-04-01", false)]);
    }

    #[test]
    fn test_parse_partition_rows_empty_dataset() {
        let json = r#"{"columns":[{"name":"name","type":"VARCHAR"},{"name":"active","type":"BOOLEAN"}],"dataset":[],"count":0}"#;
        assert_eq!(parse_partition_rows(json), Some(Vec::new()));
    }

    #[test]
    fn test_parse_partition_rows_invalid_json() {
        assert_eq!(parse_partition_rows("not json"), None);
    }

    #[test]
    fn test_parse_partition_rows_missing_dataset() {
        let json =
            r#"{"columns":[{"name":"name","type":"VARCHAR"},{"name":"active","type":"BOOLEAN"}]}"#;
        assert_eq!(parse_partition_rows(json), None);
    }

    #[test]
    fn test_parse_partition_rows_missing_active_column() {
        // Without an `active` column we cannot safely decide — fail closed.
        let json = r#"{"columns":[{"name":"name","type":"VARCHAR"}],"dataset":[["2026-04-01"]],"count":1}"#;
        assert_eq!(parse_partition_rows(json), None);
    }

    #[test]
    fn test_parse_partition_rows_hour_format() {
        let json = r#"{"columns":[{"name":"name","type":"VARCHAR"},{"name":"active","type":"BOOLEAN"}],"dataset":[["2026-04-01T09",false],["2026-04-01T10",true]],"count":2}"#;
        let rows = parse_partition_rows(json).expect("hour format must parse");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0], row("2026-04-01T09", false));
    }

    #[test]
    fn test_parse_partition_rows_panic_safety_malformed_row() {
        // Wave-32 F09: any malformed row fails closed with None instead of
        // silently dropping rows or pretending the table is empty.
        let json = r#"{"columns":[{"name":"name","type":"VARCHAR"},{"name":"active","type":"BOOLEAN"}],"dataset":[["2026-04-01"],["2026-04-02",false]],"count":2}"#;
        assert_eq!(parse_partition_rows(json), None);
        // QuestDB 200 error envelope must also fail closed with None.
        let err_env = r#"{"query":"SELECT ...","error":"unexpected error","position":0}"#;
        assert_eq!(parse_partition_rows(err_env), None);
    }

    // (removed test_obi_in_hour_partitioned_tables — `obi_snapshots` is a
    // deleted table; the 2026-06-05 retention fix dropped it from the list.)

    #[test]
    fn test_ticks_in_hour_partitioned_tables() {
        assert!(
            HOUR_PARTITIONED_TABLES.contains(&"ticks"),
            "ticks must be in HOUR-partitioned list"
        );
    }

    #[test]
    fn test_default_retention_config() {
        use tickvault_common::config::PartitionRetentionConfig;
        let config = PartitionRetentionConfig::default();
        assert_eq!(config.retention_days, 90);
    }

    #[test]
    fn test_all_managed_table_names_covers_every_retention_list_without_duplicates() {
        let names = all_managed_table_names();

        // Every source list must be represented. Building this set FROM the
        // retention lists is the whole point — a table added to retention is
        // measured automatically, and the two cannot drift.
        for t in HOUR_PARTITIONED_TABLES {
            assert!(names.contains(t), "hour-partitioned `{t}` is not measured");
        }
        for t in DAY_PARTITIONED_TABLES {
            assert!(names.contains(t), "day-partitioned `{t}` is not measured");
        }
        for t in RETENTION_EXEMPT_TABLES {
            assert!(
                names.contains(t),
                "retention-EXEMPT `{t}` is not measured — exempt from being \
                 SWEPT is not exempt from occupying disk"
            );
        }
        // 2026-09-18 — the EMITTED nine, not all TF_COUNT ordinals. The other
        // fifteen are DROPPED at boot by `drop_retired_candle_tables`, so they
        // have no `table_storage()` row: measuring them would log a probe
        // failure every cycle, forever, for a table we deliberately removed.
        for t in crate::shadow_persistence::emitted_candle_table_names() {
            assert!(names.contains(&t), "candle table `{t}` is not measured");
        }
        for t in crate::shadow_persistence::retired_candle_table_names() {
            assert!(
                !names.contains(&t),
                "retired candle table `{t}` must NOT be measured — it is \
                 dropped at boot, so a probe for it can only ever fail"
            );
        }

        // Sorted and deduplicated: a table appearing in two lists must be
        // probed once, or its bytes are counted twice in any total.
        let mut sorted = names.clone();
        sorted.sort_unstable();
        assert_eq!(names, sorted, "the list must be sorted");
        let mut deduped = names.clone();
        deduped.dedup();
        assert_eq!(names, deduped, "the list must contain no duplicates");

        // Non-vacuity: an empty list would satisfy every "contains" above
        // only if the source lists were empty too, but assert the floor
        // anyway — a measurement set of nothing measures nothing.
        assert!(
            names.len() > 10,
            "only {} managed tables — the retention lists look empty",
            names.len()
        );
    }

    #[test]
    fn test_scratch_tables_are_in_no_retention_list() {
        // Regression (2026-10-10): the contract name map was first listed as
        // a DAY-partitioned audit table, which made the operator console's
        // volume reset treat it as a 5-year regulatory table to export.
        for t in SCRATCH_TABLES {
            assert!(!HOUR_PARTITIONED_TABLES.contains(t), "{t}");
            assert!(!DAY_PARTITIONED_TABLES.contains(t), "{t}");
            assert!(!RETENTION_EXEMPT_TABLES.contains(t), "{t}");
            assert!(!all_managed_table_names().contains(t), "{t}");
        }
        assert!(
            SCRATCH_TABLES.contains(&crate::contract_name_repair::CONTRACT_NAME_REPAIR_MAP_TABLE)
        );
    }

    // ---- PR AA step 5: session bytes for the daily free target ----------

    #[test]
    fn test_build_partition_size_sql_lists_name_and_disk_size() {
        assert_eq!(
            build_partition_size_sql("tick_quotes"),
            "SELECT name, diskSize FROM table_partitions('tick_quotes')"
        );
    }

    /// `diskSize` is a real `table_partitions` column (QuestDB 9.x; Assumed,
    /// checked here on the documented response shape), found by NAME.
    #[test]
    fn test_disk_size_column_parsed() {
        let json = r#"{"query":"x","columns":[{"name":"index","type":"INT"},
            {"name":"name","type":"STRING"},{"name":"diskSize","type":"LONG"},
            {"name":"active","type":"BOOLEAN"}],
            "dataset":[[0,"2026-11-06T09",1024,false],[1,"2026-11-07T09",4096,true]],
            "count":2}"#;
        let rows = parse_partition_sizes(json).expect("parses");
        assert_eq!(
            rows,
            vec![
                ("2026-11-06T09".to_string(), 1024),
                ("2026-11-07T09".to_string(), 4096)
            ]
        );
        // Column order does not matter.
        let swapped = r#"{"columns":[{"name":"diskSize"},{"name":"name"}],
            "dataset":[[7,"2026-11-07"]]}"#;
        assert_eq!(
            parse_partition_sizes(swapped),
            Some(vec![("2026-11-07".to_string(), 7)])
        );
        assert_eq!(
            parse_partition_sizes(
                r#"{"columns":[{"name":"name"},{"name":"diskSize"}],"dataset":[]}"#
            ),
            Some(vec![])
        );
    }

    /// Fails closed: a half-read answer must never be summed as whole.
    #[test]
    fn test_parse_partition_sizes_refuses_partial_answers() {
        for bad in [
            "not json",
            r#"{"columns":[{"name":"name"}],"dataset":[["2026-11-07"]]}"#,
            r#"{"columns":[{"name":"name"},{"name":"diskSize"}]}"#,
            r#"{"columns":[{"name":"name"},{"name":"diskSize"}],"dataset":[["2026-11-07",null]]}"#,
            r#"{"columns":[{"name":"name"},{"name":"diskSize"}],"dataset":[["2026-11-07",-5]]}"#,
            r#"{"columns":[{"name":"name"},{"name":"diskSize"}],"dataset":[["2026-11-07",1.5]]}"#,
            r#"{"columns":[{"name":"name"},{"name":"diskSize"}],"dataset":[["2026-11-07"]]}"#,
        ] {
            assert_eq!(parse_partition_sizes(bad), None, "{bad}");
        }
    }

    #[test]
    fn test_sum_partition_bytes_on_day_matches_day_and_hour_names_only() {
        let day = chrono::NaiveDate::from_ymd_opt(2026, 11, 7).expect("date");
        let rows = vec![
            ("2026-11-07".to_string(), 10),
            ("2026-11-07T09".to_string(), 20),
            ("2026-11-07T15".to_string(), 30),
            ("2026-11-06T15".to_string(), 1_000),
            ("2026-11-08".to_string(), 1_000),
            ("2026-11-070".to_string(), 1_000),
            ("2026-11-07X".to_string(), 1_000),
        ];
        assert_eq!(sum_partition_bytes_on_day(&rows, day), 60);
        assert_eq!(
            sum_partition_bytes_on_day(
                &[
                    ("2026-11-07".to_string(), u64::MAX),
                    ("2026-11-07T09".to_string(), 5)
                ],
                day
            ),
            u64::MAX,
            "saturates, never wraps"
        );
        assert_eq!(sum_partition_bytes_on_day(&[], day), 0);
    }

    #[tokio::test]
    async fn test_wave32_partition_manager_detach_old_partitions_mock_http() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let req_count = Arc::new(AtomicUsize::new(0));
        let req_count_srv = Arc::clone(&req_count);

        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let counter = Arc::clone(&req_count_srv);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let seq = counter.fetch_add(1, Ordering::Relaxed);
                    let (status, body) = if req.contains("DETACH") {
                        if seq.is_multiple_of(2) {
                            ("200 OK", r#"{"ddl":"OK"}"#)
                        } else {
                            ("500 Internal Server Error", r#"{"error":"detach refused"}"#)
                        }
                    } else {
                        match seq % 4 {
                            0 => (
                                "200 OK",
                                r#"{"columns":[{"name":"name"},{"name":"active"}],"dataset":[["2026-01-01",false],["2026-01-02",false],["2026-12-19",true]]}"#,
                            ),
                            1 => ("400 Bad Request", r#"{"error":"table does not exist"}"#),
                            2 => ("200 OK", r#"{"error":"malformed sql"}"#),
                            _ => (
                                "200 OK",
                                r#"{"columns":[{"name":"name"},{"name":"active"}],"dataset":[["2026-12-19",true]]}"#,
                            ),
                        }
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let cfg = QuestDbConfig {
            host: "127.0.0.1".to_string(),
            http_port: addr.port(),
            pg_port: 8812,
            ilp_port: 9009,
        };

        // retention_days = 0 short-circuits without hitting QuestDB.
        let disabled = PartitionManager::new(&cfg, 0).expect("new disabled");
        assert_eq!(
            disabled.detach_old_partitions().await.expect("disabled ok"),
            0
        );
        assert_eq!(req_count.load(Ordering::Relaxed), 0);

        // retention_days = 7 sweeps HOUR, DAY, and candle tables across ok/400/err/empty/detach arms.
        let pm = PartitionManager::new(&cfg, 7).expect("new active");
        let detached = pm.detach_old_partitions().await.expect("detach sweep ok");
        assert!(detached >= 1, "at least one inactive partition must detach");
        assert!(req_count.load(Ordering::Relaxed) > 4);
        srv.abort();
    }
}
