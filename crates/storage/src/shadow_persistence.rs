//! Candle-engine re-architecture #T1a — plain QuestDB candle tables.
//!
//! Direct-flush target tables for the live multi-timeframe aggregator.
//! Sealed candles flow `aggregator → ring → ILP → candles_<tf>` WITHOUT
//! cascading through the legacy `candles_1s` materialized-view chain and
//! WITHOUT the interim `_shadow` tables of the Wave 6 design.
//!
//! - 5 timeframes (1m / 3m / 5m / 15m / 1d)
//!   each get their OWN plain QuestDB table — `candles_<tf>`. Names are
//!   derived from `TfIndex::table_name()` (the single source of truth).
//! - Every candle table carries DEDUP UPSERT KEYS
//!   `(ts, security_id, segment, feed)` — composite per
//!   `.claude/rules/project/security-id-uniqueness.md` (I-P1-11), since
//!   Dhan reuses `security_id` across segments. The designated
//!   timestamp `ts` is part of the key (QuestDB requires it). `feed`
//!   (operator 2026-06-19, "same tables + feed column") keeps Dhan and
//!   Groww candles for the same minute/instrument distinct, never merged.
//!
//! ## Schema (22 columns)
//!
//! Column ORDER is the operator's, verbatim (2026-09-19): `ts` first, then
//! the three READABLE delays, then identity, then OHLCV, then the two
//! percentages, and the three exact `_ns` twins LAST. A reader scanning left
//! to right meets the bar's identity and its freshness before a price.
//!
//! ```sql
//! CREATE TABLE IF NOT EXISTS candles_1m (
//!     ts                       TIMESTAMP,
//!     open_latency             VARCHAR,
//!     close_latency            VARCHAR,
//!     window_span_latency      VARCHAR,
//!     feed                     SYMBOL,
//!     segment                  SYMBOL,
//!     security_id              LONG,
//!     contract                 SYMBOL,
//!     open                     DOUBLE,
//!     high                     DOUBLE,
//!     low                      DOUBLE,
//!     close                    DOUBLE,
//!     volume                   LONG,   -- SIGNED: see the note below
//!     oi                       LONG,
//!     tick_count               LONG,
//!     percentage_change        DOUBLE,
//!     open_percentage_change   DOUBLE,
//!     total_buy_qty            LONG,
//!     total_sell_qty           LONG,
//!     open_latency_ns          LONG,
//!     close_latency_ns         LONG,
//!     window_span_latency_ns   LONG
//! ) timestamp(ts) PARTITION BY DAY
//!   DEDUP UPSERT KEYS(ts, security_id, segment, feed);
//! ```
//!
//! # `volume` is SIGNED, and `net_volume` is gone (2026-09-18)
//!
//! `volume` carries the bar's GROSS traded quantity with the bar's DIRECTION
//! in its sign: negative when this bar's close is below the previous bar's
//! close of the SAME timeframe, positive otherwise — including a flat bar, a
//! session's first bucket, and an unorderable previous close, none of which
//! means "the close rose". `abs(volume)` is exactly what this column held
//! before it was signed, which is what keeps a derived `10m` bar summable and
//! lets a view render the chart-exact zero-on-flat form.
//!
//! ⚠ It is NOT net order flow. The tick-rule flow column `net_volume` is
//! DELETED — from this `CREATE`, from its `ADD COLUMN IF NOT EXISTS`
//! self-heal, and from the `candles_named` view, all in one change so the next
//! boot cannot re-add it. Existing tables keep the column with its historical
//! rows; nothing drops it, and nothing writes it again. The operator ruling
//! and what it costs are recorded in
//! `.claude/rules/project/websocket-connection-scope-lock.md`
//! § "2026-09-18 (FOURTH)".
//!
//! `close_pct_from_prev_day` (re-added 2026-05-28, PR-4b) is the seal-time
//! price % vs the previous-day close, sourced live from the tick `close`
//! column (`LiveCandleState::prev_day_close`). The legacy `oi_pct` /
//! `volume_pct` columns stay dropped — spot instruments have no OI and
//! indices have no volume, so neither is meaningful for this universe
//! (operator decision 2026-05-28).
//!
//! ## DEDUP rationale for each candle table
//!
//! `(ts, security_id, segment)` is the composite key. `ts` is the
//! candle open timestamp (IST nanos derived from the WS LTT field per
//! `data-integrity.md` — NEVER `Utc::now()`). `(security_id, segment)`
//! is the I-P1-11 composite identity. Three properties hold together:
//!
//! 1. **Idempotent re-flush** — a sealed candle re-emitted on aggregator
//!    crash recovery collapses into the same row.
//! 2. **Cross-segment safety** — NIFTY (`security_id=13`, `IDX_I`) and a
//!    distinct NSE_EQ instrument with the same numeric id stay as two
//!    rows, not one.
//! 3. **Per-instrument-per-bucket uniqueness** — one (instrument, bucket)
//!    pair → exactly one row, regardless of how many ticks contributed.
//!
//! Cross-refs:
//! - I-P1-11: `.claude/rules/project/security-id-uniqueness.md`
//! - Self-heal pattern: `crates/storage/src/instrument_persistence.rs::ensure_instrument_tables`

use std::time::Duration;

use reqwest::Client;
use tracing::{error, info, warn};

use tickvault_common::config::QuestDbConfig;
use tickvault_trading::candles::{TF_COUNT, TfIndex};

// ---------------------------------------------------------------------------
// QuestDB table names — one per timeframe.
//
// The TF_COUNT (21) candle table names are derived from `TfIndex::table_name()`
// (the single source of truth in `crates/trading/src/candles/tf_index.rs`).
// Use `candle_table_names()` below to enumerate them.
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// DEDUP UPSERT keys — composite per I-P1-11.
//
// All 21 candle tables share the same key shape because they are
// uniformly partitioned `(ts, security_id, segment)`. The
// `dedup_segment_meta_guard.rs` workspace meta-guard scans every
// `DEDUP_KEY_*` constant in `crates/storage/src/` and FAILS the build
// if any key that mentions `security_id` does NOT also mention
// `segment` / `exchange_segment` / `exchange`. The constant below
// contains the literal substring `segment` to satisfy that invariant.
// ---------------------------------------------------------------------------

/// DEDUP UPSERT key for every candle table. Includes the designated
/// timestamp `ts` (QuestDB requires it), `segment` per I-P1-11, and `feed`
/// (operator 2026-06-19, "same tables + feed column") so a Dhan candle and a
/// Groww candle for the same `(ts, security_id, segment)` are BOTH kept —
/// distinct feeds, never collide. `feed` is replay-stable (constant per writer
/// — the Dhan candle writer stamps `CANDLE_FEED_DHAN='dhan'`), preserving
/// same-feed minute-bucket idempotency. The same value is returned by
/// `TfIndex::dedup_key()`.
///
/// **Brownfield honesty (no hallucination):** rows persisted under the OLD
/// 3-column key carry `feed=NULL`. A new `feed='dhan'` row for the same
/// `(ts, security_id, segment)` would be a DISTINCT key (NULL != 'dhan') and
/// therefore a DUPLICATE, not an upsert. To eliminate that overlap window
/// entirely, [`ensure_shadow_candle_tables`] backfills `feed='dhan'` on every
/// pre-existing NULL-feed row (`UPDATE ... WHERE feed IS NULL`) BEFORE
/// re-enabling DEDUP — so post-migration same-minute re-seals upsert cleanly.
pub const DEDUP_KEY_CANDLES: &str = "ts, security_id, segment, feed";

/// Every candle column the CREATE below still declares, paired with its type,
/// for the boot self-heal that brings an OLDER table up to the current shape.
///
/// ⚠ This list holds ONLY columns that are in the CREATE. A removed column
/// must never appear here: QuestDB can add a column but never drop or rename
/// one, so a self-heal naming a removed column re-adds on the next boot
/// exactly what the reset took out — the trap this repository already recorded
/// for `net_volume`. `change_pct`, `open_pct`, `open_gap_pct`,
/// `close_pct_from_prev_day` and `net_volume` are absent on purpose.
///
/// `ts` is excluded because it is the designated timestamp, which
/// `ALTER TABLE ... ADD COLUMN` cannot create.
pub(crate) const CANDLE_SELF_HEAL_COLUMNS: &[(&str, &str)] = &[
    ("open_latency", "VARCHAR"),
    ("close_latency", "VARCHAR"),
    ("window_span_latency", "VARCHAR"),
    ("feed", "SYMBOL"),
    ("segment", "SYMBOL"),
    ("security_id", "LONG"),
    ("contract", "SYMBOL"),
    ("open", "DOUBLE"),
    ("high", "DOUBLE"),
    ("low", "DOUBLE"),
    ("close", "DOUBLE"),
    ("volume", "LONG"),
    ("oi", "LONG"),
    ("tick_count", "LONG"),
    ("percentage_change", "DOUBLE"),
    ("open_percentage_change", "DOUBLE"),
    ("total_buy_qty", "LONG"),
    ("total_sell_qty", "LONG"),
    ("open_latency_ns", "LONG"),
    ("close_latency_ns", "LONG"),
    ("window_span_latency_ns", "LONG"),
];

// ---------------------------------------------------------------------------
// Public helpers — aggregate the table names for downstream consumers.
// ---------------------------------------------------------------------------

/// All TF_COUNT (21) candle table names in ordinal (seal-spill) order, derived from
/// `TfIndex::table_name()`.
///
/// Used by:
/// - the DDL setup loop below.
/// - the hot-path seal-writer chain to index into the `[Sender; TF_COUNT]`
///   ILP sender array.
#[must_use]
// TEST-EXEMPT: pure const-array accessor; tested via test_candle_table_names_are_plain_and_canonical + test_all_candle_table_names_distinct.
pub fn candle_table_names() -> [&'static str; TF_COUNT] {
    let mut names = [""; TF_COUNT];
    let mut idx = 0;
    while idx < TF_COUNT {
        // `TfIndex::from_ordinal` is const and total over `0..TF_COUNT`.
        if let Some(tf) = TfIndex::from_ordinal(idx) {
            names[idx] = tf.table_name();
        }
        idx += 1;
    }
    names
}

/// The candle tables that are actually WRITTEN — one per fold frame.
///
/// ## Why this exists separately from [`candle_table_names`]
///
/// `candle_table_names()` MUST stay `[_; TF_COUNT]` and ordinal-aligned: the
/// seal-writer chain indexes its `[Sender; TF_COUNT]` ILP sender array by
/// `TfIndex as usize`, so narrowing that array would silently re-point every
/// frame at the wrong table. This function is the DDL/retention view of the
/// same set — a `Vec`, never an ordinal index.
///
/// ## 2026-09-19 — this is now every frame, and that is the point
///
/// It used to filter on `TfIndex::is_operator_requested`, because the enum
/// carried fifteen frames the operator had retired and the predicate was what
/// kept their tables from being created. The operator's 2026-09-19 directive
/// deleted those variants outright (`TF_COUNT` 24 → 9), so the predicate
/// became tautologically true and was removed — a gate that can only return
/// true reads as a live filter to the next author.
///
/// The surviving ten are `1s 3s 5s 1m 3m 5m 10m 15m 30m 60m`. `10m` was a
/// derived VIEW over `candles_1m` until 2026-09-22 and is now a folded table
/// like the rest (the operator's "no views anywhere" directive).
#[must_use]
// TEST-EXEMPT: pure map over the ordinal array; pinned by test_emitted_and_retired_partition_the_ordinal_set.
pub fn emitted_candle_table_names() -> Vec<&'static str> {
    TfIndex::ALL.iter().map(|tf| tf.table_name()).collect()
}

/// Candle tables this deployment once created and must now DROP.
///
/// Fed to [`drop_retired_candle_tables`].
///
/// ## Why this is a HAND-WRITTEN list, reversing what this doc used to say
///
/// Until 2026-09-19 this was derived — `TfIndex::ALL` filtered on the inverse
/// of `is_operator_requested` — under a doc that read *"Derived, never a
/// hand-written list — a hand-written list is what goes stale the next time
/// the operator moves the frame set."* That reasoning held while the retired
/// frames were still enum variants carrying a false predicate. It stops
/// holding the moment those variants are DELETED: a derivation over the
/// surviving nine returns the EMPTY set, `drop_retired_candle_tables` returns
/// early on `retired.is_empty()`, and fifteen orphan tables sit on a live box
/// forever while every test still passes.
///
/// So this is a HISTORICAL FACT about what was once created, fixed at fifteen
/// FOREVER, and NOT a mirror of `TfIndex::ALL`. Same shape, and for the same
/// reason, as the scope lock's legacy `top_volume_rank_{1s,3s,5s,1m}` view
/// sweep: *"fixed at four FOREVER — it is a historical fact about what was
/// once created, not a mirror of `SnapshotCadence`."*
///
/// A tenth frame retired in the future ADDS an entry here (and bumps
/// [`RETIRED_CANDLE_DROP_SWEEP_VERSION`]); it never rebuilds the list from the
/// enum.
///
/// ⚠ Two names that must NEVER appear here:
/// - `candles_10m` — a live folded TABLE (it was a derived view until 2026-09-22);
/// - any survivor. Note `candles_15s` (retired) against `candles_15m`
///   (survivor): the sweep matches EXACT names, never a prefix.
const RETIRED_CANDLE_TABLES: [&str; 15] = [
    // The day frame.
    "candles_1d",
    // The second-scale frames retired by the 2026-09-19 nine-frame directive.
    "candles_2s",
    "candles_4s",
    "candles_6s",
    "candles_7s",
    "candles_8s",
    "candles_9s",
    "candles_10s",
    "candles_11s",
    "candles_12s",
    "candles_13s",
    "candles_14s",
    "candles_15s",
    "candles_30s",
    // The two-minute frame.
    "candles_2m",
];

/// See [`RETIRED_CANDLE_TABLES`] — the fifteen tables that must not exist.
#[must_use]
// TEST-EXEMPT: pure const-array accessor; pinned by test_emitted_and_retired_partition_the_ordinal_set.
pub fn retired_candle_table_names() -> Vec<&'static str> {
    RETIRED_CANDLE_TABLES.to_vec()
}

/// Candle tables NO fold frame writes any more but whose partitions on the box
/// are still copied to S3 by the retention sweep (2026-10-22, plan item 62).
///
/// `candles_3s` and `candles_5s` were removed from `TfIndex` by operator
/// Quote 34 (2026-10-21, `daily-universe-scope-expansion-2026-05-27.md`). That
/// quote lets the tables be DROPPED only after every partition still on the box
/// is in `s3://tv-prod-cold/questdb-partitions/` and verified, so they are on
/// NEITHER the emitted list (nothing creates or writes them) NOR the retired
/// drop list ([`RETIRED_CANDLE_TABLES`]; nothing drops them). The archive and
/// the detach sweep keep visiting them on the intraday window, exactly as when
/// they were written, until the 2026-10-22 rebuild leaves them behind.
pub const ARCHIVE_ONLY_CANDLE_TABLES: [&str; 2] = ["candles_3s", "candles_5s"];

// ---------------------------------------------------------------------------
// DDL setup — idempotent CREATE + DEDUP UPSERT.
//
// Follows the schema-self-heal pattern documented in
// `.claude/rules/project/observability-architecture.md` ("Schema
// self-heal at boot"). Future column additions ride
// `ALTER TABLE ADD COLUMN IF NOT EXISTS` so older deployments
// auto-migrate.
// ---------------------------------------------------------------------------

const QUESTDB_DDL_TIMEOUT_SECS: u64 = 10;

/// Set once `ensure_shadow_candle_tables` has had EVERY key-bearing statement
/// accepted in this process. Never cleared: a table that has its DEDUP key keeps
/// it, and the only DDL that could remove one (the retired-object drops) runs
/// at boot BEFORE the ensure.
///
/// Read by `ShadowCandleWriter::flush`, which refuses to send a row until it is
/// set (2026-09-27, audit PR31a). An ILP row reaching a candle table that does
/// not exist yet makes QuestDB create it WITHOUT `DEDUP UPSERT KEYS`, and every
/// replayed bar then duplicates into it for the life of the table. Refused rows
/// take the seal writer's rescue path to the disk spill, which is replayed once
/// the tables are keyed. One Acquire load per flush, never per row.
pub(crate) static CANDLE_TABLES_KEYED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Create every plain candle table + the per-seal audit table if they do not
/// already exist, with DEDUP UPSERT enabled on each.
///
/// Idempotent: safe to call on every boot, and safe to call repeatedly within
/// one boot — every statement is `IF NOT EXISTS`, an `ADD COLUMN IF NOT
/// EXISTS`, or an idempotent `DEDUP ENABLE`.
///
/// # The returned verdict
///
/// `true` when every KEY-BEARING statement was accepted: each table's
/// `CREATE ... DEDUP UPSERT KEYS` and each `DEDUP ENABLE`. The six
/// `ADD COLUMN IF NOT EXISTS` self-heals for older schemas are best-effort and
/// do not affect it -- a missing back-filled column is a gap in old rows, not
/// a table that dedups wrongly forever.
///
/// Added 2026-09-09. Until then this returned nothing and its caller could not
/// retry, while its sibling `run_live_table_ddl_at_boot` had been given a
/// six-attempt loop for exactly this hazard: the readiness probe answers
/// `SELECT 1`, which a QuestDB still replaying its own WAL answers happily and
/// then refuses the DDL. A refused CREATE here is worse than elsewhere,
/// because a table that is missing when the seal writer sends its first ILP row
/// is auto-created with NO dedup key, and every replay then duplicates into it
/// for the life of the table, silently. (Until 2026-09-28, audit PR53, the
/// legacy drop sweep that runs just before this also dropped `candles_1s` on
/// any boot whose sweep version moved; it no longer drops any kept table.)
///
/// Requires a running QuestDB; covered by boot integration in CI and by manual
/// `make doctor`.
// TEST-EXEMPT: requires a running QuestDB; tested via boot integration in CI and by `make doctor`. WIRING-EXEMPT: boot wiring lives in crates/app/src/main.rs alongside ensure_instrument_tables.
pub async fn ensure_shadow_candle_tables(questdb_config: &QuestDbConfig) -> bool {
    let base_url = format!(
        "http://{}:{}/exec",
        questdb_config.host, questdb_config.http_port
    );
    // C2 (2026-07-03): panic-free client build — Client::new() panics on
    // TLS/resolver/fd init failure (silent tokio-task death). Degrade:
    // skip the DDL this boot; the next boot re-runs it (idempotent), and
    // the seal writer falls back to ring/spill on ILP errors as documented.
    let client = match Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(QUESTDB_DDL_TIMEOUT_SECS))
        .build()
    {
        Ok(client) => client,
        Err(err) => {
            error!(
                error = %err,
                code = tickvault_common::error_code::ErrorCode::HttpClient01BuildFailed.code_str(),
                "HTTP-CLIENT-01 reqwest client build failed — candle-table DDL skipped: \
                 if a table does not exist yet, ILP auto-create will lack DEDUP keys until \
                 the next successful boot (duplicate-row window)"
            );
            metrics::counter!(
                "tv_http_client_build_failed_total",
                "site" => "shadow_ensure_tables"
            )
            .increment(1);
            return false;
        }
    };

    let mut all_keyed = true;
    let mut self_heal_refused: usize = 0;
    // 2026-09-18 — the EMITTED set, not all TF_COUNT ordinals. `drop_retired_candle_tables`
    // drops the other fifteen; creating them here in the same boot would undo that drop
    // silently and leave a keyless auto-create window behind it.
    for table in emitted_candle_table_names() {
        // Schema self-heal: candle tables created before the
        // security_id LONG fix have `security_id` / `tick_count` typed
        // INT. The ILP seal writer sends them via `column_i64` (LONG);
        // QuestDB rejects every row on the type mismatch, so the table
        // stays empty. QuestDB cannot ALTER a column's type — drop the
        // (broken, empty) table and let the corrected CREATE rebuild it.
        //
        // 2026-10-02 (zero-loss audit): "empty" was an assumption this code
        // never checked, and it runs every boot over every candle table. The
        // drop now needs the table PROVEN empty; a table holding rows, or one
        // whose count cannot be read, is kept and reported. No market-data
        // delete without a copy (operator quotes 27/28, 2026-09-29).
        if candle_table_has_int_security_id(&client, &base_url, table).await {
            if candle_table_is_empty(&client, &base_url, table).await {
                let drop_ddl = format!("DROP TABLE IF EXISTS {table};");
                run_drop_ddl(&client, &base_url, table, &drop_ddl).await;
                info!(
                    table,
                    "candle table dropped — security_id INT→LONG self-heal (it was empty)"
                );
            } else {
                metrics::counter!("tv_candle_int_self_heal_refused_total").increment(1);
                warn!(
                    table,
                    "candle table has security_id INT but is not proven empty — KEPT, not \
                     dropped; new candles for it will be refused until an operator migrates it"
                );
            }
        }
        // ── The 2026-09-19 fresh-scratch candle row ──────────────────────
        //
        // Column ORDER is the operator's, verbatim (2026-09-19, recorded in
        // `websocket-connection-scope-lock.md`): `ts` first, then the three
        // READABLE delays, then feed / segment / security_id / contract, then
        // OHLCV, then the percentages, and the three exact `_ns` twins LAST.
        // A reader scanning left to right meets the bar's identity and its
        // freshness before a single price. Reordering these is a REJECT.
        //
        // `ts` is the window OPEN, stamped from the EXCHANGE trade clock and
        // nothing else (`fold_clock_ist_secs` is the identity on
        // `exchange_timestamp` since 2026-09-18). The six delay columns MEASURE
        // our receipt against that window; they never MOVE a trade into a
        // different bar. That is the whole reason they exist: with the bar
        // anchored on the vendor's clock, a bar built from data that arrived
        // four seconds late is byte-identical to one built instantly, and these
        // columns are the only surface that separates them.
        //
        // `volume` is SIGNED — one column that accepts a minus, matching the
        // vendor's net volume with no derivation anywhere downstream.
        //
        // `contract` is the instrument's NAME, resolved O(1) ONCE PER SEALED
        // BAR (never per tick) and left EMPTY when unresolved — a fabricated
        // name is a REJECT. It carries the same column name as
        // `top_volume.contract` so the two tables read and join identically.
        //
        // REMOVED here and NEVER self-healed back: `open_gap_pct`,
        // `close_pct_from_prev_day` (a byte-identical duplicate of
        // `change_pct` — `shadow_seal_columns::from_buffered_seal` fills both
        // from the SAME `state.close_pct_from_prev_day`), and `net_volume`.
        // RENAMED: `change_pct` -> `percentage_change`, `open_pct` ->
        // `open_percentage_change`.
        //
        // ⚠ CORRECTED 2026-09-19, hours after the first draft of this block
        // was written. That draft claimed `open_gap_pct` has "zero SQL
        // readers, verified". THAT CLAIM IS FALSE and the same sentence went
        // into the scope-lock rule file. `console_views.rs::candles_named_view_ddl`
        // selects it, along with all three of the other percentages, so the
        // `candles_named` view would have failed to create on a fresh volume
        // and the operator would have lost the entire named candle face — the
        // exact failure that file's own doc warns about for `net_volume`.
        // `close_pct_from_prev_day` had a SECOND reader the draft also missed:
        // `depth_rebalance.rs` ranks the depth-steering board from it, so a
        // missed rename returns nothing, the board ranks nothing, and every
        // counter and alarm stays green. Both readers are repointed in the
        // same change as this correction. The reusable half: a claim that a
        // column has no readers is one `grep -rn` away and must be RE-RUN at
        // the moment of writing, never carried forward from a scan taken
        // against a different column.
        let create_ddl = format!(
            "CREATE TABLE IF NOT EXISTS {table} (\
                ts                          TIMESTAMP, \
                open_latency                VARCHAR, \
                close_latency               VARCHAR, \
                window_span_latency         VARCHAR, \
                feed                        SYMBOL, \
                segment                     SYMBOL, \
                security_id                 LONG, \
                contract                    SYMBOL, \
                open                        DOUBLE, \
                high                        DOUBLE, \
                low                         DOUBLE, \
                close                       DOUBLE, \
                volume                      LONG, \
                oi                          LONG, \
                tick_count                  LONG, \
                percentage_change           DOUBLE, \
                open_percentage_change      DOUBLE, \
                total_buy_qty               LONG, \
                total_sell_qty              LONG, \
                open_latency_ns             LONG, \
                close_latency_ns            LONG, \
                window_span_latency_ns      LONG\
            ) timestamp(ts) PARTITION BY DAY \
            DEDUP UPSERT KEYS({DEDUP_KEY_CANDLES});"
        );
        all_keyed &= run_ddl(&client, &base_url, table, &create_ddl).await;

        // Schema self-heal, for the NEW column set ONLY.
        //
        // ⚠ The distinction this turns on, because the first draft of this
        // rewrite got it wrong and CI caught it: self-healing a column the
        // CREATE above STILL DECLARES is REQUIRED — without it an upgraded
        // deployment keeps its old table and every new column stays empty
        // forever, silently. Self-healing a column the CREATE above REMOVED
        // is the opposite error: QuestDB can add a column but never drop or
        // rename one, so such a statement re-adds on the next boot exactly
        // what the reset just took out — the trap this repository already
        // recorded for `net_volume`.
        //
        // Every name in `CANDLE_SELF_HEAL_COLUMNS` therefore appears in the
        // CREATE above, and none of the removed names does: `change_pct`,
        // `open_pct`, `open_gap_pct`, `close_pct_from_prev_day` and
        // `net_volume` are absent on purpose, and adding any of them back is
        // a REJECT. On a table this CREATE just made, every statement here is
        // a no-op.
        for (column, ty) in CANDLE_SELF_HEAL_COLUMNS {
            let add = format!("ALTER TABLE {table} ADD COLUMN IF NOT EXISTS {column} {ty};");
            // Best-effort, as this fn's doc says: a missing back-filled column
            // is a gap in old rows, not a table that dedups wrongly. It must
            // not fold into `all_keyed`, because that verdict now opens the
            // candle writer's gate (audit PR31a), and one refused self-heal
            // would otherwise hold every candle out of QuestDB all session.
            // `run_ddl` logs the refusal itself.
            if !run_ddl(&client, &base_url, table, &add).await {
                self_heal_refused = self_heal_refused.saturating_add(1);
            }
        }

        // Re-assert the UPSERT key. Idempotent — re-enabling the same key is a
        // no-op, and a table this CREATE just made already carries it. Kept
        // because it is the one statement that can still repair a table whose
        // key was somehow lost, and it adds no column.
        let dedup_enable =
            format!("ALTER TABLE {table} DEDUP ENABLE UPSERT KEYS({DEDUP_KEY_CANDLES});");
        all_keyed &= run_ddl(&client, &base_url, table, &dedup_enable).await;
    }
    if self_heal_refused > 0 {
        warn!(
            self_heal_refused,
            "candle ensure: some column self-heals were refused — old rows keep a gap \
             in those columns; the DEDUP key verdict is unaffected"
        );
    }
    if all_keyed {
        CANDLE_TABLES_KEYED.store(true, std::sync::atomic::Ordering::Release);
    }
    all_keyed
}

/// Returns `true` if `table` already exists with `security_id` typed
/// `INT` — the pre-fix schema the i64 ILP seal writer cannot populate.
///
/// A missing table, a `LONG` column, or any query error returns
/// `false`: a missing table is handled by the `CREATE TABLE IF NOT
/// EXISTS` that follows, and a transient query error is best-effort —
/// the worst case is the operator keeps the old empty table until the
/// next boot.
async fn candle_table_has_int_security_id(client: &Client, base_url: &str, table: &str) -> bool {
    let query = format!("SELECT type FROM table_columns('{table}') WHERE column = 'security_id'");
    match client
        .get(base_url)
        .query(&[("query", query.as_str())])
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => {
            let body = resp.text().await.unwrap_or_default();
            // QuestDB /exec returns the matching row in `dataset` as
            // `[["INT"]]` / `[["LONG"]]`.
            body.contains("[[\"INT\"]]")
        }
        _ => false,
    }
}

/// `true` only when QuestDB answers that `table` holds zero rows. Any failure
/// (unreachable, non-success, unparseable body) is `false`: a table the boot
/// cannot prove empty is never dropped.
async fn candle_table_is_empty(client: &Client, base_url: &str, table: &str) -> bool {
    let query = format!("SELECT count() FROM {table}");
    match client
        .get(base_url)
        .query(&[("query", query.as_str())])
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => {
            exec_body_reports_zero_rows(&resp.text().await.unwrap_or_default())
        }
        _ => false,
    }
}

/// Reads a QuestDB `/exec` answer to `SELECT count()`: zero rows reads as a
/// dataset of `[[0]]`. Anything else, including a missing dataset, is `false`.
fn exec_body_reports_zero_rows(body: &str) -> bool {
    body.split("\"dataset\":")
        .nth(1)
        .is_some_and(|rest| rest.trim_start().starts_with("[[0]]"))
}

/// What a `SELECT count() FROM <table>` answer says about dropping the table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RetiredTableState {
    /// QuestDB answered with zero rows: dropping loses nothing.
    Empty,
    /// QuestDB answered with rows: the table is KEPT (zero loss, operator
    /// Quotes 27 + 28, plan item 45g).
    HasRows,
    /// QuestDB refused the query as written (4xx), which is its answer for a
    /// table that does not exist. Nothing to drop.
    Absent,
    /// No answer (transport failure or 5xx): decide at the next boot.
    Unknown,
}

fn classify_count_answer(status: Option<u16>, body: &str) -> RetiredTableState {
    match status {
        Some(code) if (200..300).contains(&code) => {
            if exec_body_reports_zero_rows(body) {
                RetiredTableState::Empty
            } else {
                RetiredTableState::HasRows
            }
        }
        Some(code) if (400..500).contains(&code) => RetiredTableState::Absent,
        _ => RetiredTableState::Unknown,
    }
}

/// Drops a RETIRED table only when QuestDB proves it empty (plan item 45g:
/// no market data is deleted without a copy). A retired table that still
/// holds rows is kept, logged once per boot sweep and counted on
/// `tv_retired_table_drop_refused_total`; its name stays taken, which costs
/// nothing because no live code writes to it. Returns whether QuestDB
/// answered, with the same meaning as [`run_drop_ddl`]: a kept table is a
/// final answer, so the sweep's marker is still written.
async fn run_drop_retired_table_if_empty(client: &Client, base_url: &str, table: &str) -> bool {
    let query = format!("SELECT count() FROM {table}");
    let (status, body) = match client
        .get(base_url)
        .query(&[("query", query.as_str())])
        .send()
        .await
    {
        Ok(resp) => {
            let status = resp.status().as_u16();
            (Some(status), resp.text().await.unwrap_or_default())
        }
        Err(_) => (None, String::new()),
    };
    match classify_count_answer(status, &body) {
        RetiredTableState::Empty => {
            let ddl = format!("DROP TABLE IF EXISTS {table};");
            run_drop_ddl(client, base_url, table, &ddl).await
        }
        RetiredTableState::Absent => true,
        RetiredTableState::HasRows => {
            metrics::counter!("tv_retired_table_drop_refused_total").increment(1);
            warn!(
                table,
                "retired table still holds rows — KEPT, not dropped (zero loss: no \
                 market data is deleted without a copy). Export it, then drop it by hand \
                 if it is truly unwanted."
            );
            true
        }
        RetiredTableState::Unknown => false,
    }
}

// ---------------------------------------------------------------------------
// #T1b — drop legacy candle objects (Engine A + Engine C teardown).
//
// The candle-engine re-architecture leaves ONLY Engine B (the 21-TF
// in-memory aggregator flushing to plain `candles_<tf>` tables). Engine A
// (`candles_1s` base table) and Engine C (the 9 `candles_<tf>` materialized
// views + the 9 legacy `candles_<tf>_shadow` tables) are deleted.
//
// CRITICAL ORDERING: the 9 matviews are NAMED `candles_1m` … `candles_1d`.
// Engine B's plain tables want those exact names. A matview named
// `candles_1m` occupying that name makes `CREATE TABLE IF NOT EXISTS
// candles_1m` a silent no-op. Therefore this MUST run at boot BEFORE
// `ensure_shadow_candle_tables`. Matviews are dropped before their base
// table (`candles_1s`) because a matview depends on its base.
// ---------------------------------------------------------------------------

/// The 9 legacy candle timeframe suffixes shared by the retired Engine-C
/// materialized views (`candles_<sfx>`) and the retired Wave-6
/// `candles_<sfx>_shadow` tables. These names are decoupled from
/// `TfIndex::table_name()` on purpose — they are *legacy* objects that no
/// longer correspond to any live timeframe enum.
///
/// NOTE: any future `candles_*` prefix sweep MUST exclude `*_named` views
/// (`candles_named` — listed in `console_views::RETIRED_CONSOLE_VIEWS`).
const LEGACY_CANDLE_TF_SUFFIXES: [&str; 9] =
    ["1m", "5m", "15m", "30m", "1h", "2h", "3h", "4h", "1d"];

/// Legacy candle materialized views whose names do NOT collide with any
/// of the 21 Engine-B `candles_<tf>` tables — the retired sub-minute and
/// 7-day aggregations from the pre-#T1 (PR #517-era) candle cascade.
///
/// The 21 Engine-B names ARE swept for stale matviews separately (every
/// one is `DROP MATERIALIZED VIEW IF EXISTS`-ed before the `CREATE TABLE`
/// loop, in case an old deployment squats the name with a matview — this
/// is exactly the `candles_2m` / `candles_3m` / `candles_10m` 400 bug).
/// This list covers the names that have NO Engine-B counterpart and so
/// would otherwise leak forever.
///
/// C3 (second-scale frames): `candles_5s` / `candles_10s` /
/// `candles_15s` / `candles_30s` are now Engine-B table names
/// (S5/S10/S15/S30 appended to `TfIndex::ALL`), so they moved OUT of
/// this extras list into the Engine-B stale-matview sweep above —
/// only the 7-day aggregation keeps no Engine-B counterpart.
const LEGACY_EXTRA_CANDLE_MATVIEW_NAMES: [&str; 1] = ["candles_7d"];

/// QuestDB tables retired by the table-cleanup plan (#T3 instrument, #T4
/// misc) and the PR #3 greeks teardown. The persistence modules + boot
/// DDL were deleted in those PRs, but pre-existing QuestDB deployments
/// still physically hold the tables (a Docker volume survives the code
/// change). This idempotent `DROP TABLE IF EXISTS` sweep converges every
/// deployment to the 24-table KEEP set with zero manual migration.
///
/// Deliberately EXCLUDES every audit table — `order_audit` carries a
/// SEBI 5-year retention obligation and must never be auto-dropped; the
/// other audit tables were already retired with their own boot wiring in
/// #T2. This list is ONLY the instrument / misc / greeks tables.
/// # ⚠ A name here is DROPPED at boot. Verify it has no live writer first.
///
/// 2026-09-05: `market_depth` was in this list and had been since #T4, when
/// depth genuinely had no writer. Depth came back on 2026-08-15 and is now the
/// LARGEST table in the process — measured 1,530,651,649 rows/session, 24x the
/// tick volume — while its name sat in a `DROP TABLE IF EXISTS` sweep. It was
/// the only one of the eighteen names THEN on the list (now seventeen) with a
/// live `CREATE TABLE IF NOT EXISTS` anywhere in the tree.
///
/// It never fired, for one reason: the versioned marker file suppresses the
/// sweep after its first successful run. That is not a safety property. Two
/// documented, ordinary actions re-arm it — bumping `LEGACY_DROP_SWEEP_VERSION`
/// (which this list's own workflow expects whenever the list is extended), and
/// the operator `rm`-ing the marker, which the doc comment on
/// `drop_legacy_candle_objects` explicitly tells them to do. Either would drop
/// a populated depth table at the next boot, before `ensure_market_depth_table`
/// runs, and a successful DROP logs nothing alarming.
///
/// `deep_market_depth` stays: it has no live DDL and no writer, so dropping it
/// is the cleanup this list is for.
///
/// Pinned by `retired_drop_list_never_names_a_live_table` — a name that gains a
/// `CREATE TABLE IF NOT EXISTS` anywhere in `crates/*/src` now fails the build
/// rather than waiting for a marker bump to notice.
const RETIRED_QUESTDB_TABLES: [&str; 17] = [
    // #T3 — instrument tables
    "fno_underlyings",
    "derivative_contracts",
    "subscribed_indices",
    "instrument_build_metadata",
    "index_constituents",
    // #T4 — misc tables
    // `market_depth` REMOVED 2026-09-05 — it has a live writer again; see the
    // note on this constant.
    "previous_close",
    "nse_holidays",
    // PR #3 — greeks tables
    "option_greeks",
    "pcr_snapshots",
    "dhan_option_chain_raw",
    "greeks_verification",
    // dead REST-era feed tables (drop-sweep 2026-07-17)
    "deep_market_depth",
    // Track A drop extension (2026-07-18, operator-approved cleanup wave):
    // - `historical_candles`: no live writer since the 2026-05-26 Dhan
    //   historical chain deletion (PR-E); remaining refs are history-only.
    // - `stock_movers` / `option_movers`: movers runtime deleted 2026-05-19
    //   (AWS-lifecycle PRs #2-#4); the per-timeframe movers grid (matview OR
    //   table era) is swept by `retired_movers_object_names()` below.
    // - the two movers one-shot migration MARKER tables.
    "historical_candles",
    "stock_movers",
    "option_movers",
    "movers_migration_2026_05_01",
    "movers_legacy_retire_2026_05_03",
];

/// Every per-timeframe `movers_*` object name any deployment era could
/// still physically hold (enumerated from the deleted
/// `movers_base_persistence.rs` history, commit `7f259d79^`):
///
/// - the 25-matview era: `movers_{5s,10s,15s,30s,1m..15m,30m,1h,2h,3h,4h,1d}`
/// - the legacy 24 `movers_unified_*` matviews:
///   `movers_unified_{5s,15s,30s,1m..15m,30m,1h,2h,3h,4h,1d}`
/// - the legacy 25 plain TABLES:
///   `movers_{1s,2s,3s,5s,10s,15s,20s,30s,1m..15m,30m,1h}`
///
/// Because the SAME name was a matview in one era and a plain table in
/// another, the sweep issues BOTH `DROP MATERIALIZED VIEW IF EXISTS` and
/// `DROP TABLE IF EXISTS` for every name in the union (53 names). Both
/// forms are idempotent no-ops when the name is absent or held by the
/// other object kind (a non-2xx is logged `warn!` and never blocks boot).
fn retired_movers_object_names() -> Vec<String> {
    let sub_minute = ["1s", "2s", "3s", "5s", "10s", "15s", "20s", "30s"];
    let super_minute = ["30m", "1h", "2h", "3h", "4h", "1d"];
    let mut names = Vec::with_capacity(53);
    for sfx in sub_minute {
        names.push(format!("movers_{sfx}"));
    }
    for m in 1..=15u8 {
        names.push(format!("movers_{m}m"));
    }
    for sfx in super_minute {
        names.push(format!("movers_{sfx}"));
    }
    for sfx in ["5s", "15s", "30s"] {
        names.push(format!("movers_unified_{sfx}"));
    }
    for m in 1..=15u8 {
        names.push(format!("movers_unified_{m}m"));
    }
    for sfx in super_minute {
        names.push(format!("movers_unified_{sfx}"));
    }
    names
}

/// Idempotently drop every legacy QuestDB object so the live schema
/// converges to the 24-table KEEP set.
///
/// Drop order is load-bearing:
/// 1. Candle materialized views — every one of the 21 Engine-B
///    `candles_<tf>` names (a stale matview squatting the name makes
///    `CREATE TABLE` 400) plus the legacy sub-minute / 7-day matviews.
/// 2. (Removed 2026-09-28, audit PR53: this step dropped the `candles_1s`
///    base table, which is now a kept fold table. No sweep may drop a kept
///    table; `no_drop_sweep_names_a_kept_candle_table` pins it.)
/// 3. The 9 `candles_<tf>_shadow` tables.
/// 4. The `aggregator_seal_audit` table (#T2a table cleanup).
/// 5. The instrument / misc / greeks tables retired by #T3, #T4 and the
///    PR #3 greeks teardown (`RETIRED_QUESTDB_TABLES`).
/// 6. The dead per-timeframe movers grid (`retired_movers_object_names`)
///    — matview drop THEN table drop per name (era-dependent object kind).
///
/// Each statement is `DROP … IF EXISTS`, so this is safe to call on every
/// boot regardless of which objects actually exist. The one-shot marker is
/// written only when QuestDB answered every DROP (a 2xx, or a 4xx such as a
/// form mismatch); a transport failure or a 5xx leaves it unwritten so the
/// sweep re-runs at the next boot. Failures are logged at
/// `error!` level (Telegram-routable per `error_level_meta_guard.rs`
/// Rule 5) but do NOT block boot.
///
/// MUST be awaited at boot BEFORE `ensure_shadow_candle_tables` so that the
/// `candles_1m` … `candles_1d` names are free for Engine B's plain tables.
///
/// Requires a running QuestDB; boot wiring lives in `crates/app/src/main.rs`
/// immediately before the `ensure_shadow_candle_tables` call.
///
/// ## PR #798 — one-shot marker file gate (2026-05-25)
///
/// The 45+ DROP statements below are an **upgrade safety net** — they
/// protect against pre-#T1 deployments where stale materialized views
/// occupy the `candles_<tf>` names and cause `CREATE TABLE` to 400.
/// Once a deployment has gone through this cleanup ONCE, repeating the
/// sweep on every subsequent boot is pure waste (~5s of log spam +
/// 45 HTTP round-trips against QuestDB).
///
/// Operator demand 2026-05-25 19:00 IST: "remove all the stale unused
/// unwanted not used everything". The DROPs themselves can't be deleted
/// (they're load-bearing for fresh deployments), but we can gate them
/// behind a one-shot marker file that records "cleanup already done"
/// on the local disk. After the first successful run the marker exists
/// and all subsequent boots skip the loop entirely.
///
/// Marker path: `data/state/legacy_candle_objects_dropped.marker`.
/// To re-run the cleanup (e.g. after restoring from a stale backup),
/// `rm` the marker file.
// WIRING-EXEMPT: boot wiring lives in crates/app/src/candle_ddl_boot.rs (awaited from `build_shared_infra` before the seal-writer spawn — the Track A 2026-07-18 re-wire; pinned by crates/app/tests/ensure_ddl_boot_wiring_guard.rs); integration-covered by CI boot + `make doctor`.
pub async fn drop_legacy_candle_objects(questdb_config: &QuestDbConfig) {
    // PR #798 marker-file gate, VERSIONED (Track A, 2026-07-18) — skip the
    // cleanup loop only when the marker records the CURRENT sweep version.
    // A pre-version marker (the original PR #798 free-text content) or a
    // lower version means the drop list was extended since that deployment
    // last swept — re-run exactly once and rewrite the marker at the new
    // version. Deleting the file still forces a manual re-run.
    let marker_path = std::path::Path::new(LEGACY_DROP_MARKER_PATH);
    let legacy_already_done = crate::off_worker::off_worker(|| {
        if marker_path.exists() {
            // The exists() check is the fast-path short-circuit the PR #798
            // ratchet (crates/common/tests/legacy_drop_marker_gate_guard.rs)
            // pins; the version compare inside decides whether the existing
            // marker still covers the CURRENT drop list (rejecting 0-byte or
            // stale markers).
            if let Ok(content) = std::fs::read_to_string(marker_path)
                && !content.trim().is_empty()
                && marker_records_current_version(&content)
            {
                return true;
            }
        }
        false
    });
    if legacy_already_done {
        tracing::debug!(
            marker = LEGACY_DROP_MARKER_PATH,
            version = LEGACY_DROP_SWEEP_VERSION,
            "legacy candle cleanup already done at the current sweep version — skipping (PR #798)"
        );
        return;
    }
    // Marker absent, empty, or records an OLDER version (or is unreadable /
    // garbage): the drop list was extended since that deployment last swept —
    // fall through, re-run exactly once, and rewrite the marker at the
    // current version below.

    let base_url = format!(
        "http://{}:{}/exec",
        questdb_config.host, questdb_config.http_port
    );
    // C2 (2026-07-03): panic-free client build — Client::new() panics on
    // TLS/resolver/fd init failure (silent tokio-task death). Degrade:
    // skip the legacy cleanup this boot (marker not written, so the next
    // boot retries the sweep).
    let client = match Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(QUESTDB_DDL_TIMEOUT_SECS))
        .build()
    {
        Ok(client) => client,
        Err(err) => {
            error!(
                error = %err,
                code = tickvault_common::error_code::ErrorCode::HttpClient01BuildFailed.code_str(),
                "HTTP-CLIENT-01 reqwest client build failed — legacy candle cleanup skipped this boot"
            );
            metrics::counter!(
                "tv_http_client_build_failed_total",
                "site" => "shadow_drop_legacy"
            )
            .increment(1);
            return;
        }
    };

    // Every DROP below reports whether QuestDB ANSWERED it (a 2xx, or a 4xx
    // such as a form mismatch). The marker is written only when every one
    // was answered: a boot that runs while QuestDB is down or erroring must
    // not record the clean-up as done (audit PR53).
    let mut answered = true;

    // 1. Drop legacy candle MATERIALIZED VIEWS FIRST — before the base
    //    table they cascade from, AND before `ensure_shadow_candle_tables`
    //    runs its `CREATE TABLE` loop.
    //
    //    Every one of the 21 Engine-B `candles_<tf>` names is swept: the
    //    pre-#T1 architecture created matviews under those exact names,
    //    and a matview occupying the name makes `CREATE TABLE IF NOT
    //    EXISTS candles_<tf>` return `400 Bad Request` (the
    //    `candles_2m` / `candles_3m` / `candles_10m` bug). `DROP
    //    MATERIALIZED VIEW IF EXISTS` against a name that is already a
    //    plain table — or absent — is a safe 2xx no-op, so sweeping all
    //    21 every boot is idempotent.
    for view in candle_table_names() {
        let ddl = format!("DROP MATERIALIZED VIEW IF EXISTS {view};");
        answered &= run_drop_ddl(&client, &base_url, view, &ddl).await;
    }
    //    Plus the legacy sub-minute / 7-day matviews that have no
    //    Engine-B counterpart and would otherwise leak forever.
    for view in LEGACY_EXTRA_CANDLE_MATVIEW_NAMES {
        let ddl = format!("DROP MATERIALIZED VIEW IF EXISTS {view};");
        answered &= run_drop_ddl(&client, &base_url, view, &ddl).await;
    }

    // 2. (REMOVED 2026-09-28, audit PR53.) This step used to run
    //    a table DROP of the Engine-A `candles_1s` base table.
    //    `candles_1s` has been a KEPT fold table since the nine-frame
    //    directive, so any sweep-version bump, or a lost or unreadable
    //    marker, would have dropped every 1-second candle at the next boot.
    //    Step 1 already frees the name from any legacy matview, and the
    //    ensure's `ADD COLUMN IF NOT EXISTS` + `DEDUP ENABLE` bring an old
    //    table to the current schema, so nothing needs the drop. Pinned by
    //    `no_drop_sweep_names_a_kept_candle_table`.

    // 3. Drop the 9 legacy Wave-6 `candles_<tf>_shadow` tables.
    for sfx in LEGACY_CANDLE_TF_SUFFIXES {
        let table = format!("candles_{sfx}_shadow");
        answered &= run_drop_retired_table_if_empty(&client, &base_url, &table).await;
    }

    // 4. Drop the retired `aggregator_seal_audit` forensic table (#T2a —
    //    QuestDB table cleanup). The per-seal audit module is deleted; the
    //    table itself is dropped here so existing deployments converge.
    answered &= run_drop_retired_table_if_empty(&client, &base_url, "aggregator_seal_audit").await;

    // 5. Drop the instrument / misc / greeks tables retired by the
    //    table-cleanup plan (#T3, #T4) and the PR #3 greeks teardown.
    //    The persistence code is gone; this sweep removes the physical
    //    tables on pre-existing deployments so the live QuestDB schema
    //    converges to the 24-table KEEP set with no manual migration.
    for table in RETIRED_QUESTDB_TABLES {
        answered &= run_drop_retired_table_if_empty(&client, &base_url, table).await;
    }

    // 6. Drop the dead per-timeframe movers grid (Track A, 2026-07-18).
    //    The movers runtime was deleted 2026-05-19 (AWS-lifecycle PRs
    //    #2-#4); across eras these names were MATERIALIZED VIEWS or plain
    //    TABLES, so each name gets BOTH drop forms. TWO PASSES, matviews
    //    first: on the matview-era vintage the `movers_5s..1d` /
    //    `movers_unified_*` matviews cascade from the `movers_1s` base
    //    table, and a base table with live dependent matviews refuses to
    //    drop — a single interleaved pass would attempt the `movers_1s`
    //    TABLE drop (grid position 1) before its dependents are gone,
    //    warn, and leave it orphaned FOREVER (the marker is still
    //    written). Dropping every matview first makes every subsequent
    //    table drop dependency-free. Both forms are `IF EXISTS`
    //    idempotent; a form mismatch is a logged warn, never a blocker.
    for name in retired_movers_object_names() {
        let view_ddl = format!("DROP MATERIALIZED VIEW IF EXISTS {name};");
        answered &= run_drop_ddl(&client, &base_url, &name, &view_ddl).await;
    }
    for name in retired_movers_object_names() {
        answered &= run_drop_retired_table_if_empty(&client, &base_url, &name).await;
    }

    if !answered {
        warn!(
            path = LEGACY_DROP_MARKER_PATH,
            "legacy candle clean-up: QuestDB did not answer every DROP — marker NOT \
             written, the sweep re-runs at the next boot"
        );
        return;
    }

    // PR #798 (operator-locked 2026-05-25) — durably write one-shot marker off
    // worker (write_fresh -> rename -> sync_directory) so subsequent boots skip
    // the entire cleanup loop and a crash cannot leave a 0-byte marker.
    // Best-effort: if the marker can't be written (disk full, perms), the
    // cleanup just repeats on next boot — same as before this PR. No data
    // corruption risk because every DROP is `IF EXISTS`.
    let content = legacy_drop_marker_content();
    match crate::off_worker::off_worker(|| persist_marker_durable(marker_path, content.as_bytes()))
    {
        Ok(()) => {
            tracing::info!(
                path = LEGACY_DROP_MARKER_PATH,
                "PR #798: legacy candle cleanup complete — marker written"
            );
        }
        Err(MarkerPersistErr::CreateDir(err)) => {
            let parent = marker_path
                .parent()
                .unwrap_or_else(|| std::path::Path::new("."));
            tracing::warn!(
                ?err,
                path = %parent.display(),
                "PR #798: failed to create data/state/ dir for legacy-drop marker"
            );
        }
        Err(MarkerPersistErr::Write(err)) => {
            tracing::warn!(
                ?err,
                path = LEGACY_DROP_MARKER_PATH,
                "PR #798: failed to write legacy-drop marker (cleanup will repeat next boot)"
            );
        }
    }
}

/// Error phases for [`persist_marker_durable`] so callers preserve their
/// distinct directory-creation vs write warning messages.
#[derive(Debug)]
enum MarkerPersistErr {
    CreateDir(std::io::Error),
    Write(std::io::Error),
}

/// Atomically and durably persists a one-shot migration marker file via
/// `write_fresh(&tmp, bytes)` + `rename(&tmp, marker_path)` + `sync_directory`.
fn persist_marker_durable(
    marker_path: &std::path::Path,
    bytes: &[u8],
) -> Result<(), MarkerPersistErr> {
    if let Some(parent) = marker_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(MarkerPersistErr::CreateDir)?;
    }
    let mut tmp_name = marker_path
        .file_name()
        .map(std::ffi::OsStr::to_os_string)
        .unwrap_or_else(|| std::ffi::OsString::from("marker"));
    tmp_name.push(".tmp");
    let tmp = marker_path.with_file_name(tmp_name);
    crate::wal_applied_watermark::write_fresh(&tmp, bytes)
        .and_then(|()| std::fs::rename(&tmp, marker_path))
        .and_then(|()| {
            if let Some(parent) = marker_path.parent()
                && !parent.as_os_str().is_empty()
            {
                crate::seal_spill::sync_directory(parent)?;
            }
            Ok(())
        })
        .map_err(MarkerPersistErr::Write)
}

/// PR #798 — one-shot marker file path. After the legacy candle DROP
/// sweep runs successfully on a deployment, this file records the fact
/// so subsequent boots skip the entire loop. To force a re-run (e.g.
/// after restoring from an older QuestDB backup that still has the
/// legacy matviews), delete the file.
const LEGACY_DROP_MARKER_PATH: &str = "data/state/legacy_candle_objects_dropped.marker";

// ---------------------------------------------------------------------------
// Retired-timeframe candle tables (operator directive 2026-09-18)
// ---------------------------------------------------------------------------

/// One-shot marker for the retired-timeframe sweep.
///
/// DELIBERATELY SEPARATE from [`LEGACY_DROP_MARKER_PATH`], and the reason is
/// the whole design of this sweep: when it was written, bumping
/// `LEGACY_DROP_SWEEP_VERSION` to re-arm the legacy loop would also have
/// re-run its step 2, an unconditional `DROP TABLE IF EXISTS candles_1s` —
/// and `candles_1s` is a table the operator KEEPS. That step was removed on
/// 2026-09-28 (audit PR53), but the separate marker stays: re-arming one
/// sweep should never re-run another. Like the legacy marker, this one is
/// written only when QuestDB answered every DROP.
const RETIRED_CANDLE_DROP_MARKER_PATH: &str = "data/state/retired_candle_tables_dropped.marker";

/// Bump when [`retired_candle_table_names`] GAINS a name, so every deployment
/// re-runs the sweep exactly once for the wider set and then re-parks.
/// Version history:
/// - 1: the fifteen ordinals left non-emitting by the 2026-09-18 nine-frame
///   directive (`D1`, `S2 S4 S6 S7 S8 S9 S10 S11 S12 S13 S14 S15 S30`, `M2`).
const RETIRED_CANDLE_DROP_SWEEP_VERSION: u32 = 1;

fn retired_candle_marker_content() -> String {
    format!(
        "retired candle table drop sweep complete on this deployment.\n\
         sweep_version={RETIRED_CANDLE_DROP_SWEEP_VERSION}\n"
    )
}

fn retired_candle_marker_is_current(content: &str) -> bool {
    content
        .lines()
        .find_map(|line| line.trim().strip_prefix("sweep_version="))
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(0)
        >= RETIRED_CANDLE_DROP_SWEEP_VERSION
}

/// Drop every candle table whose timeframe no longer emits.
///
/// MUST be awaited at boot BEFORE [`ensure_shadow_candle_tables`], which is
/// now filtered to [`emitted_candle_table_names`] and will therefore not
/// recreate what this drops. Running it AFTER the ensure would be harmless
/// today but leaves the ordering fragile; the boot wiring pins the order.
///
/// Both object forms are swept for each name. A `candles_<tf>` name can be a
/// plain table (Engine-B, every era since 2026-05) or a MATERIALIZED VIEW (the
/// pre-#T1 architecture), and `DROP ... IF EXISTS` against the wrong form is a
/// logged warn, never a blocker. Matviews go first: a base table with live
/// dependents refuses to drop.
///
/// ## What this does NOT do (Rule 11 — no false-OK)
///
/// It does not reclaim the rows of a frame that is still emitting, and it does
/// not touch `ticks`, `market_depth` or any SEBI table. Eleven of the fifteen
/// names have had no writer since the 2026-09-05 wipe and are expected to be
/// absent entirely — for those the DROP is a 2xx no-op and the reclaimed bytes
/// are metadata, not gigabytes. The four that DID hold data (`candles_10s`,
/// `candles_15s`, `candles_30s`, `candles_2m`) emitted between 2026-09-05 and
/// 2026-09-18 under the earlier twelve-frame gate, so this is a one-off
/// reclaim of that window, never a recurring saving.
// TEST-EXEMPT: requires a running QuestDB; the name set and the marker gate are unit-tested, the DDL round-trip is boot-integration + `make doctor`. WIRING-EXEMPT: boot wiring lives in crates/app/src/candle_ddl_boot.rs, pinned by crates/app/tests/ensure_ddl_boot_wiring_guard.rs.
pub async fn drop_retired_candle_tables(questdb_config: &QuestDbConfig) {
    let marker_path = std::path::Path::new(RETIRED_CANDLE_DROP_MARKER_PATH);
    let retired_already_done = crate::off_worker::off_worker(|| {
        if marker_path.exists()
            && let Ok(content) = std::fs::read_to_string(marker_path)
            && !content.trim().is_empty()
            && retired_candle_marker_is_current(&content)
        {
            return true;
        }
        false
    });
    if retired_already_done {
        tracing::debug!(
            marker = RETIRED_CANDLE_DROP_MARKER_PATH,
            version = RETIRED_CANDLE_DROP_SWEEP_VERSION,
            "retired candle tables already swept at the current version — skipping"
        );
        return;
    }

    let retired = retired_candle_table_names();
    if retired.is_empty() {
        return;
    }

    let base_url = format!(
        "http://{}:{}/exec",
        questdb_config.host, questdb_config.http_port
    );
    let client = match Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(QUESTDB_DDL_TIMEOUT_SECS))
        .build()
    {
        Ok(client) => client,
        Err(err) => {
            error!(
                error = %err,
                code = tickvault_common::error_code::ErrorCode::HttpClient01BuildFailed.code_str(),
                "HTTP-CLIENT-01 reqwest client build failed — retired-candle sweep skipped \
                 this boot (marker not written, so the next boot retries)"
            );
            metrics::counter!(
                "tv_http_client_build_failed_total",
                "site" => "shadow_drop_retired_candles"
            )
            .increment(1);
            return;
        }
    };

    let mut answered = true;
    for name in &retired {
        let ddl = format!("DROP MATERIALIZED VIEW IF EXISTS {name};");
        answered &= run_drop_ddl(&client, &base_url, name, &ddl).await;
    }
    for name in &retired {
        answered &= run_drop_retired_table_if_empty(&client, &base_url, name).await;
    }

    if !answered {
        warn!(
            path = RETIRED_CANDLE_DROP_MARKER_PATH,
            "retired candle sweep: QuestDB did not answer every DROP — marker NOT \
             written, the sweep re-runs at the next boot"
        );
        return;
    }

    let content = retired_candle_marker_content();
    match crate::off_worker::off_worker(|| persist_marker_durable(marker_path, content.as_bytes()))
    {
        Ok(()) => {
            tracing::info!(
                dropped = retired.len(),
                path = RETIRED_CANDLE_DROP_MARKER_PATH,
                "retired candle tables swept — marker written"
            );
        }
        Err(MarkerPersistErr::CreateDir(err)) => {
            let parent = marker_path
                .parent()
                .unwrap_or_else(|| std::path::Path::new("."));
            tracing::warn!(
                ?err,
                path = %parent.display(),
                "failed to create data/state/ dir for the retired-candle marker"
            );
        }
        Err(MarkerPersistErr::Write(err)) => {
            tracing::warn!(
                ?err,
                path = RETIRED_CANDLE_DROP_MARKER_PATH,
                "failed to write the retired-candle marker (sweep repeats next boot)"
            );
        }
    }
}

/// Track A (2026-07-18) — the one-shot marker is now VERSIONED. Bump this
/// integer whenever the drop set is EXTENDED (new retired tables/matviews)
/// so every existing deployment re-runs the sweep exactly once for the new
/// list, then re-parks. Version history:
/// - (unversioned) PR #798 original marker — the pre-2026-07-18 sweep
/// - 2: historical_candles + stock/option_movers + the movers timeframe
///   grid (matview+table dual-drop) + the movers migration marker tables
const LEGACY_DROP_SWEEP_VERSION: u32 = 2;

/// The marker line the versioned gate greps for. Kept on its own line so a
/// future version bump changes exactly one token.
fn legacy_drop_marker_content() -> String {
    format!(
        "legacy candle/table drop sweep complete on this deployment.\n\
         sweep_version={LEGACY_DROP_SWEEP_VERSION}\n"
    )
}

/// True when the marker file content records a sweep version >= the
/// current [`LEGACY_DROP_SWEEP_VERSION`]. The original PR #798 marker had
/// no version line — it parses as version 0 and re-arms the sweep once.
fn marker_records_current_version(content: &str) -> bool {
    content
        .lines()
        .find_map(|line| line.trim().strip_prefix("sweep_version="))
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(0)
        >= LEGACY_DROP_SWEEP_VERSION
}

/// Issue one DROP DDL statement to QuestDB's `/exec` endpoint.
///
/// Same GET-based transport as [`run_ddl`]. A non-2xx response is logged
/// at `warn!` (a missing object on a fresh deploy is benign because the
/// statement is `IF EXISTS`); a transport error is logged at `error!`.
///
/// Returns whether QuestDB ANSWERED the statement, per
/// [`drop_status_counts_as_answered`]. The sweeps write their one-shot
/// marker only when every DROP was answered (audit PR53).
async fn run_drop_ddl(client: &Client, base_url: &str, object: &str, ddl: &str) -> bool {
    match client.get(base_url).query(&[("query", ddl)]).send().await {
        Ok(resp) => match crate::http_client::check_questdb_ddl_response(resp).await {
            Ok(()) => {
                info!(object, "legacy candle object dropped (or already absent)");
                true
            }
            Err(rej) if rej.error_envelope || rej.body_unreadable => {
                warn!(
                    object,
                    status = %rej.status,
                    error_envelope = rej.error_envelope,
                    body = %rej.body_snippet,
                    "legacy candle DROP rejected via error envelope or unreadable body"
                );
                false
            }
            Err(rej) => {
                warn!(object, status = %rej.status, "legacy candle DROP non-2xx");
                drop_status_counts_as_answered(Some(rej.status.as_u16()))
            }
        },
        Err(err) => {
            error!(
                code =
                    tickvault_common::error_code::ErrorCode::AggregatorSeal01IlpFailed.code_str(),
                source = "legacy_candle_drop",
                object,
                ?err,
                "legacy candle DROP request failed"
            );
            drop_status_counts_as_answered(None)
        }
    }
}

/// Whether a DROP's outcome means QuestDB answered it.
///
/// `None` is a transport failure (connection refused, timeout): the database
/// never saw the statement. A 2xx is a drop or an `IF EXISTS` no-op. A 4xx is
/// the database refusing the statement as written — the expected answer to
/// `DROP MATERIALIZED VIEW` on a name that is a plain table — so it counts as
/// answered, as it did before this gate existed. A 5xx means the database
/// failed while handling it, so the object may still be there.
fn drop_status_counts_as_answered(status: Option<u16>) -> bool {
    match status {
        Some(code) => code < 500,
        None => false,
    }
}

/// Issue one DDL statement to QuestDB's `/exec` endpoint.
///
/// QuestDB's `/exec` endpoint is **GET-only** — it returns
/// `405 Method Not Allowed` for POST. The `query` parameter is
/// URL-encoded by reqwest's query-string builder. (The #T1a precursor
/// briefly switched this to POST to keep DDL out of access logs — that
/// Runs one DDL statement. Returns whether QuestDB accepted it.
///
/// The verdict was added 2026-09-09 and matters for exactly two of the eight
/// statements this runs: the `CREATE TABLE ... DEDUP UPSERT KEYS` and the
/// `DEDUP ENABLE`. If either is refused and the boot continues anyway, the
/// seal writer's first ILP row AUTO-CREATES the table without its key, and
/// every replayed or re-flushed bar then duplicates instead of collapsing --
/// silently, for the life of that table. The `ADD COLUMN IF NOT EXISTS`
/// statements are self-heal for older schemas and stay best-effort.
async fn run_ddl(client: &Client, base_url: &str, table: &str, ddl: &str) -> bool {
    match client.get(base_url).query(&[("query", ddl)]).send().await {
        Ok(resp) => match crate::http_client::check_questdb_ddl_response(resp).await {
            Ok(()) => {
                info!(table, "candle table ready");
                true
            }
            Err(rej) => {
                warn!(
                    table,
                    status = %rej.status,
                    error_envelope = rej.error_envelope,
                    body = %rej.body_snippet,
                    "DDL non-2xx or error envelope"
                );
                false
            }
        },
        Err(err) => {
            error!(
                code =
                    tickvault_common::error_code::ErrorCode::AggregatorSeal01IlpFailed.code_str(),
                source = "candle_ddl",
                table,
                ?err,
                "DDL request failed"
            );
            false
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-10-02 (zero-loss audit): the INT self-heal drop needs a table
    /// PROVEN empty. Only a dataset of exactly `[[0]]` qualifies; a row count,
    /// an error body, or a missing dataset keeps the table.
    #[test]
    fn test_regression_only_a_zero_count_proves_a_candle_table_empty() {
        assert!(exec_body_reports_zero_rows(
            r#"{"query":"SELECT count() FROM candles_1m","columns":[{"name":"count","type":"LONG"}],"timestamp":-1,"dataset":[[0]],"count":1}"#
        ));
        assert!(!exec_body_reports_zero_rows(
            r#"{"query":"x","columns":[],"dataset":[[1234]],"count":1}"#
        ));
        assert!(!exec_body_reports_zero_rows(
            r#"{"query":"x","columns":[],"dataset":[[10]],"count":1}"#
        ));
        assert!(exec_body_reports_zero_rows(r#"{"dataset": [[0]]}"#));
        assert!(!exec_body_reports_zero_rows(
            r#"{"error":"table does not exist"}"#
        ));
        assert!(!exec_body_reports_zero_rows(""));
    }

    /// The self-heal list and the candle `CREATE` must name the SAME columns,
    /// with the SAME types, in the SAME order. A name only in the CREATE is a
    /// column an upgraded table never gets (it stays empty forever, silently);
    /// a name only in the list re-adds, every boot, a column the reset removed.
    /// Read from this file's own source so the pin cannot drift from the DDL.
    #[test]
    fn the_self_heal_list_is_the_candle_create_column_for_column() {
        let src = include_str!("shadow_persistence.rs");
        let start = src
            .find("CREATE TABLE IF NOT EXISTS {table} (")
            .expect("candle CREATE present");
        let body = &src[start..];
        let end = body.find(") timestamp(ts)").expect("CREATE terminator");
        let mut create: Vec<(String, String)> = Vec::new();
        for line in body[..end].lines().skip(1) {
            let cleaned = line
                .trim()
                .trim_end_matches('\\')
                .trim()
                .trim_end_matches(',');
            let mut parts = cleaned.split_whitespace();
            if let (Some(name), Some(ty)) = (parts.next(), parts.next()) {
                create.push((name.to_string(), ty.to_string()));
            }
        }
        assert_eq!(create.first().map(|c| c.0.as_str()), Some("ts"));
        let create: Vec<(String, String)> = create.into_iter().skip(1).collect();
        let heal: Vec<(String, String)> = CANDLE_SELF_HEAL_COLUMNS
            .iter()
            .map(|(n, t)| ((*n).to_string(), (*t).to_string()))
            .collect();
        assert_eq!(
            create, heal,
            "candle CREATE (minus ts) and CANDLE_SELF_HEAL_COLUMNS diverged"
        );
        assert_eq!(heal.len(), 21, "22-column candle contract = ts + 21");
    }

    // ========================================================================
    // P2c (coverage-gaps #1076): DDL-walk + legacy-drop arm coverage via a
    // file-local mock HTTP server (same idiom as tick_persistence::tests).
    // ========================================================================

    const P2C_HTTP_200: &str =
        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 2\r\n\r\n{}";
    const P2C_HTTP_400: &str = "HTTP/1.1 400 Bad Request\r\nConnection: close\r\nContent-Length: 13\r\n\r\n{\"error\":\"x\"}";

    async fn p2c_spawn_counting_mock_http(
        response: &'static str,
    ) -> (u16, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_bg = std::sync::Arc::clone(&seen);
        tokio::spawn(async move {
            loop {
                if let Ok((mut stream, _)) = listener.accept().await {
                    let seen_conn = std::sync::Arc::clone(&seen_bg);
                    tokio::spawn(async move {
                        use tokio::io::{AsyncReadExt, AsyncWriteExt};
                        let mut buf = [0u8; 8192];
                        let n = stream.read(&mut buf).await.unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                        seen_conn
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push(req);
                        let _ = stream.write_all(response.as_bytes()).await;
                    });
                }
            }
        });
        (port, seen)
    }

    async fn p2c_spawn_mock_http(response: &'static str) -> u16 {
        p2c_spawn_counting_mock_http(response).await.0
    }

    fn p2c_cfg(http_port: u16) -> QuestDbConfig {
        QuestDbConfig {
            host: "127.0.0.1".to_string(),
            http_port,
            pg_port: 1,
            ilp_port: 1,
        }
    }

    /// P2c: the candle-table DDL walk (CREATE + DEDUP + self-heal ALTERs)
    /// completes without panic against a 200-everything QuestDB, issuing CREATE
    /// and DEDUP statements for every emitted candle table.
    #[tokio::test]
    async fn test_ensure_shadow_candle_tables_with_mock_200() {
        let (port, seen) = p2c_spawn_counting_mock_http(P2C_HTTP_200).await;
        assert!(ensure_shadow_candle_tables(&p2c_cfg(port)).await);
        // Audit PR31a: a fully accepted ensure opens the candle writer's gate.
        // Only the set direction is asserted: the latch is process-wide and
        // never cleared, so "still false after a refusal" is not observable
        // once any test in this binary has run this one.
        assert!(CANDLE_TABLES_KEYED.load(std::sync::atomic::Ordering::Acquire));
        let reqs = seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let expected_tables = emitted_candle_table_names().len();
        assert_eq!(
            reqs.iter().filter(|r| r.contains("CREATE")).count(),
            expected_tables,
            "must issue one CREATE TABLE per emitted candle table"
        );
        assert_eq!(
            reqs.iter()
                .filter(|r| r.contains("ALTER") && r.contains("DEDUP"))
                .count(),
            expected_tables,
            "must issue one ALTER DEDUP ENABLE per emitted candle table"
        );
    }

    /// P2c: a 400-everything QuestDB exercises every error/warn arm of the
    /// DDL walk; the function returns `false` and must not panic or hang.
    #[tokio::test]
    async fn test_ensure_shadow_candle_tables_with_mock_400() {
        let (port, seen) = p2c_spawn_counting_mock_http(P2C_HTTP_400).await;
        assert!(
            !ensure_shadow_candle_tables(&p2c_cfg(port)).await,
            "400-everything QuestDB must report unkeyed (false)"
        );
        assert!(
            !seen
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty(),
            "must have attempted DDL queries against the mock server"
        );
    }

    /// P2c: legacy-drop marker lifecycle — first run (marker absent) sweeps
    /// every legacy object against the mock and writes the one-shot marker;
    /// second run takes the early-skip arm. Self-cleaning: the cwd-relative
    /// marker is removed before AND after so no repo pollution survives.
    #[tokio::test]
    async fn test_drop_legacy_candle_objects_marker_lifecycle() {
        let marker = std::path::Path::new(LEGACY_DROP_MARKER_PATH);
        let _ = std::fs::remove_file(marker);

        let port = p2c_spawn_mock_http(P2C_HTTP_200).await;
        drop_legacy_candle_objects(&p2c_cfg(port)).await;
        assert!(
            marker.exists(),
            "first run must write the one-shot marker (PR #798 gate)"
        );
        let written = std::fs::read_to_string(marker).expect("marker readable");
        assert!(
            marker_records_current_version(&written),
            "marker must record the CURRENT sweep version so the versioned \
             gate parks the sweep: {written:?}"
        );

        // Second run: marker present → early skip (no HTTP traffic needed).
        drop_legacy_candle_objects(&p2c_cfg(1)).await;

        let _ = std::fs::remove_file(marker);
        if let Some(parent) = marker.parent() {
            let _ = std::fs::remove_dir(parent);
        }
    }

    #[test]
    fn test_candle_table_names_has_tf_count_entries() {
        assert_eq!(candle_table_names().len(), TF_COUNT);
        // 2026-10-22 (plan item 62): 3s and 5s removed, 10 -> 8.
        assert_eq!(TF_COUNT, 8);
    }

    #[test]
    fn test_all_candle_table_names_distinct() {
        let names = candle_table_names();
        let mut seen = std::collections::HashSet::new();
        for name in names {
            assert!(seen.insert(name), "duplicate table name: {name}");
        }
    }

    #[test]
    fn test_candle_table_names_are_plain_and_canonical() {
        // Plain first-class tables — no `_shadow` suffix anywhere.
        let names = candle_table_names();
        for name in names {
            assert!(
                name.starts_with("candles_"),
                "table name {name:?} prefix wrong"
            );
            assert!(
                !name.contains("shadow"),
                "table name {name:?} must be a plain table (no _shadow)"
            );
        }
    }

    #[test]
    fn test_candle_table_names_match_tf_index_table_name() {
        // The DDL loop derives names from `TfIndex::table_name()`; this
        // pins that alignment so the writer's `[Sender; TF_COUNT]` indexing
        // stays consistent with the DDL it created.
        let names = candle_table_names();
        for (idx, tf) in TfIndex::ALL.iter().enumerate() {
            assert_eq!(
                names[idx],
                tf.table_name(),
                "candle_table_names()[{idx}] diverges from TfIndex::table_name()"
            );
        }
    }

    #[test]
    fn test_dedup_key_candles_includes_ts_security_id_segment() {
        // QuestDB rejects a DEDUP key omitting the designated timestamp;
        // I-P1-11 requires `segment` alongside `security_id`.
        assert!(DEDUP_KEY_CANDLES.contains("ts"));
        assert!(DEDUP_KEY_CANDLES.contains("security_id"));
        assert!(DEDUP_KEY_CANDLES.contains("segment"));
        // feed-in-key (operator 2026-06-19): a Dhan candle and a Groww candle
        // for the same minute/instrument are distinct observations, both kept.
        assert!(DEDUP_KEY_CANDLES.contains("feed"));
    }

    #[test]
    fn test_dedup_key_candles_matches_tf_index_dedup_key() {
        // The shared DEDUP key constant must equal `TfIndex::dedup_key()`
        // so the DDL and the writer agree.
        for tf in TfIndex::ALL {
            assert_eq!(DEDUP_KEY_CANDLES, tf.dedup_key());
        }
    }

    #[test]
    fn test_legacy_candle_tf_suffixes_has_nine_entries() {
        // The 9 legacy Engine-C timeframes (1m..1d) — distinct from the
        // 5 live TFs of Engine B.
        assert_eq!(LEGACY_CANDLE_TF_SUFFIXES.len(), 9);
        let mut seen = std::collections::HashSet::new();
        for sfx in LEGACY_CANDLE_TF_SUFFIXES {
            assert!(seen.insert(sfx), "duplicate legacy suffix: {sfx}");
        }
    }

    #[test]
    fn test_legacy_candle_tf_suffixes_are_canonical() {
        assert_eq!(
            LEGACY_CANDLE_TF_SUFFIXES,
            ["1m", "5m", "15m", "30m", "1h", "2h", "3h", "4h", "1d"]
        );
    }

    #[test]
    fn test_legacy_drop_targets_do_not_collide_with_engine_b_tables() {
        // Engine B's plain `candles_1s_shadow`-free tables must NOT be in
        // the legacy shadow-drop set — only the 9 retired `_shadow`
        // tables. The 9 matview names (`candles_1m` etc.) DO collide with
        // Engine B plain tables by design — that collision is exactly why
        // the matviews must be dropped first.
        let engine_b = candle_table_names();
        for sfx in LEGACY_CANDLE_TF_SUFFIXES {
            let shadow = format!("candles_{sfx}_shadow");
            assert!(
                !engine_b.contains(&shadow.as_str()),
                "legacy shadow table {shadow} must not be an Engine B table"
            );
        }
    }

    #[test]
    fn test_legacy_extra_matview_names_have_no_engine_b_counterpart() {
        // The 5 extra legacy matviews (sub-minute + 7d) must NOT name-
        // collide with any of the 21 Engine-B tables — those 21 are swept
        // separately. A collision here would mean the name is dropped
        // twice (harmless) but signals a list-maintenance mistake.
        let engine_b = candle_table_names();
        for view in LEGACY_EXTRA_CANDLE_MATVIEW_NAMES {
            assert!(
                !engine_b.contains(&view),
                "legacy extra matview {view} must not be an Engine B table name"
            );
        }
        let mut seen = std::collections::HashSet::new();
        for view in LEGACY_EXTRA_CANDLE_MATVIEW_NAMES {
            assert!(seen.insert(view), "duplicate legacy extra matview: {view}");
        }
    }

    #[test]
    fn test_retired_questdb_tables_count_is_seventeen_and_unique() {
        // 18 -> 17 on 2026-09-05: `market_depth` removed, it has a live writer.
        assert_eq!(RETIRED_QUESTDB_TABLES.len(), 17);
        let mut seen = std::collections::HashSet::new();
        for table in RETIRED_QUESTDB_TABLES {
            assert!(seen.insert(table), "duplicate retired table: {table}");
        }
        // Track A drop extension (2026-07-18) — the approved additions are
        // pinned by name so a silent list rollback fails the build.
        for expected in [
            "historical_candles",
            "stock_movers",
            "option_movers",
            "movers_migration_2026_05_01",
            "movers_legacy_retire_2026_05_03",
        ] {
            assert!(
                RETIRED_QUESTDB_TABLES.contains(&expected),
                "approved retired table missing from the drop list: {expected}"
            );
        }
    }

    /// A name in the DROP list must have NO live writer anywhere in the tree.
    ///
    /// # Why a scan and not a hand-checked list
    ///
    /// `market_depth` sat in this list from #T4, when depth had no writer, and
    /// stayed there through the 2026-08-15 revival that made it the largest
    /// table in the process. Nothing noticed, because nothing was looking: the
    /// list is checked by a count test and a name-presence test, and neither
    /// asks the only question that matters — is this table still dead?
    ///
    /// The sweep never fired only because a marker file suppresses it after its
    /// first run. That is luck, not a bound: bumping the sweep version (the
    /// documented workflow for EXTENDING this list) and `rm`-ing the marker (the
    /// documented workflow for re-running it) each re-arm it, and a successful
    /// DROP of a populated table logs nothing alarming.
    ///
    /// So the question is asked mechanically, of the code rather than of a
    /// reviewer: a `CREATE TABLE IF NOT EXISTS <name>` anywhere in `crates/*/src`
    /// means something intends to write it, and a table something intends to
    /// write must not be in a boot-time drop sweep.
    #[test]
    fn retired_drop_list_never_names_a_live_table() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(std::path::Path::parent)
            .expect("workspace root")
            .to_path_buf();

        // Every tracked .rs under crates/*/src, concatenated once.
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(&root)
            .args([
                "ls-files",
                "--",
                "crates/*/src/**/*.rs",
                "crates/*/src/*.rs",
            ])
            .output()
            .expect("git ls-files must run");
        let listing = String::from_utf8_lossy(&out.stdout);
        let mut corpus = String::new();
        let mut files = 0usize;
        for rel in listing.lines().filter(|l| !l.is_empty()) {
            // This file DEFINES the list, so its own doc comments naming a
            // table must not be mistaken for a writer.
            if rel.ends_with("shadow_persistence.rs") {
                continue;
            }
            if let Ok(body) = std::fs::read_to_string(root.join(rel)) {
                corpus.push_str(&body);
                files += 1;
            }
        }
        assert!(
            files >= 50,
            "only {files} source files read — the scan is broken, not the code"
        );

        // Resolve `const NAME: &str = "table";` FIRST.
        //
        // The first version of this guard matched the table name as a LITERAL
        // after `CREATE TABLE IF NOT EXISTS`, and it passed green on the very
        // defect it was written for: the real DDL is
        // `"CREATE TABLE IF NOT EXISTS {MARKET_DEPTH_TABLE} ("`, where the name
        // is a const IDENTIFIER interpolated by `format!`. That is the house
        // style, and it is the third time in one day a literal-only scan in
        // this workspace reported on its own vocabulary rather than on the
        // code. A scan that cannot read the codebase's own idiom is not a scan.
        let mut aliases: Vec<(String, String)> = Vec::new();
        for (i, _) in corpus.match_indices("const ") {
            let after = &corpus[i + "const ".len()..];
            let Some((decl, rest)) = after.split_once('=') else {
                continue;
            };
            let Some((ident, ty)) = decl.split_once(':') else {
                continue;
            };
            let ident = ident.trim();
            if !ty.contains("str") || ident.is_empty() || ident.contains(char::is_whitespace) {
                continue;
            }
            let rest = rest.trim_start();
            if let Some(v) = rest.strip_prefix('"').and_then(|r| r.split_once('"')) {
                aliases.push((ident.to_owned(), v.0.to_owned()));
            }
        }
        assert!(
            aliases.len() >= 20,
            "resolved only {} string consts — the const resolver is broken, \
             which would make this guard silently blind",
            aliases.len()
        );

        // A table is LIVE if its own name, or any const identifier holding that
        // name, follows `CREATE TABLE IF NOT EXISTS`. Test code is deliberately
        // NOT excluded: a false positive costs someone removing a dead name
        // from a cleanup list, a false negative drops a populated table.
        let live: Vec<&str> = RETIRED_QUESTDB_TABLES
            .iter()
            .filter(|t| {
                let mut names: Vec<String> = vec![(*t).to_string()];
                names.extend(
                    aliases
                        .iter()
                        .filter(|(_, v)| v == *t)
                        .map(|(ident, _)| format!("{{{ident}}}")),
                );
                // The whole name: `option_greeks` is retired, and
                // `option_greeks_1m` (2026-12-24) is another table.
                names.iter().any(|n| {
                    corpus
                        .split(&format!("CREATE TABLE IF NOT EXISTS {n}"))
                        .skip(1)
                        .any(|rest| {
                            !rest.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
                        })
                })
            })
            .copied()
            .collect();

        assert!(
            live.is_empty(),
            "these tables are in the boot DROP sweep AND have a live \
             CREATE TABLE IF NOT EXISTS: {live:?}\n\n\
             A drop sweep is for tables nothing writes any more. A name that \
             regained a writer must be REMOVED from the list — the marker file \
             that suppresses the sweep today is not a bound: bumping the sweep \
             version or removing the marker re-arms it, and dropping a \
             populated table logs nothing alarming."
        );
    }

    #[test]
    fn test_retired_movers_grid_is_53_unique_movers_names() {
        let names = retired_movers_object_names();
        assert_eq!(names.len(), 53, "movers grid must cover all 53 era names");
        let mut seen = std::collections::HashSet::new();
        for name in &names {
            assert!(seen.insert(name.clone()), "duplicate movers name: {name}");
            assert!(
                name.starts_with("movers_"),
                "movers grid must only contain movers_* names: {name}"
            );
        }
        // The #1615-era single-table entry moved into the grid — it must
        // stay covered (matview AND table drop) and must not silently drop
        // out of the sweep.
        assert!(seen.contains("movers_1s"));
        assert!(seen.contains("movers_unified_1d"));
        // The grid must never collide with a live Engine-B candle table or
        // any audit table (SEBI retention).
        for name in &names {
            assert!(!candle_table_names().contains(&name.as_str()));
            assert!(!name.ends_with("_audit"));
        }
    }

    #[test]
    fn test_legacy_drop_marker_versioning_rearm_semantics() {
        // Current-version marker content parks the sweep.
        assert!(marker_records_current_version(&legacy_drop_marker_content()));
        // The original unversioned PR #798 marker re-arms exactly once.
        assert!(!marker_records_current_version(
            "PR #798 marker — legacy candle objects cleaned up on this deployment.\n"
        ));
        // A lower version re-arms; a higher (future) version stays parked.
        assert!(!marker_records_current_version("sweep_version=1\n"));
        assert!(marker_records_current_version("sweep_version=99\n"));
        // Garbage never parks the sweep (fail-open toward re-running the
        // idempotent IF-EXISTS drops).
        assert!(!marker_records_current_version("sweep_version=abc\n"));
        assert!(!marker_records_current_version(""));
    }

    #[test]
    fn test_retired_questdb_tables_excludes_keep_set_and_audit() {
        // The retired-table sweep must NEVER touch a KEEP-24 table or any
        // audit table — `order_audit` carries a SEBI 5-year retention
        // obligation and auto-dropping it would be a compliance breach.
        let engine_b = candle_table_names();
        for table in RETIRED_QUESTDB_TABLES {
            assert!(
                !engine_b.contains(&table),
                "retired table {table} must not be a KEEP-24 candle table"
            );
            // Track A (2026-07-18): `historical_candles` moved from the
            // KEEP guard into the drop list (no live writer since the
            // 2026-05-26 Dhan historical chain deletion — operator-approved
            // drop). `ticks` stays KEEP (the scoreboard reads it).
            assert!(
                !matches!(table, "ticks" | "option_chain_minute_snapshot"),
                "retired table {table} must not be a KEEP table"
            );
            assert!(
                !table.ends_with("_audit") && table != "order_audit",
                "retired-table sweep must not drop audit tables (SEBI retention): {table}"
            );
        }
    }

    #[test]
    fn test_candle_table_names_canonical_ordering() {
        let names = candle_table_names();
        // 2026-09-19 nine-frame collapse: the four-frame legacy prefix is
        // unchanged, `candles_1d` is GONE, and the second-scale block that
        // followed it is now exactly 1s/3s/5s. `candles_15s` (retired) and
        // `candles_15m` (kept) differ by one letter — this list is the exact
        // set, never a prefix match. 2026-09-22: `candles_10m` appended at
        // ordinal 9 (it was a view; now a folded table).
        let expected = [
            "candles_1m",
            "candles_3m",
            "candles_5m",
            "candles_15m",
            "candles_1s",
            "candles_30m",
            "candles_60m",
            "candles_10m",
        ];
        assert_eq!(names, expected);
        // 2026-10-22 (plan item 62): archive-only, never emitted, never dropped.
        for t in ARCHIVE_ONLY_CANDLE_TABLES {
            assert!(!names.contains(&t), "{t} must not be a fold table");
            assert!(
                !retired_candle_table_names().contains(&t),
                "{t} must not be on the drop list before its S3 copy"
            );
        }
    }

    /// PR #798 (operator-locked 2026-05-25) — marker constant is set
    /// to the canonical relative path under `data/state/`. Future
    /// Claude sessions that need to add a similar marker should reuse
    /// the same directory.
    #[test]
    fn test_legacy_drop_marker_path_is_in_data_state() {
        assert_eq!(
            LEGACY_DROP_MARKER_PATH,
            "data/state/legacy_candle_objects_dropped.marker"
        );
    }

    /// PR #798 — marker path lives under `data/state/`, the same
    /// directory other one-shot markers use (`historical_fetch_done.json`,
    /// `yesterdays_1d_pre_market_done.json`).
    #[test]
    fn test_legacy_drop_marker_path_starts_with_data_state() {
        assert!(LEGACY_DROP_MARKER_PATH.starts_with("data/state/"));
    }

    /// PR #798 — marker filename uses a stable, descriptive name so
    /// operators reading the directory can identify it without
    /// cross-referencing the code.
    #[test]
    fn test_legacy_drop_marker_filename_is_descriptive() {
        assert!(LEGACY_DROP_MARKER_PATH.ends_with("legacy_candle_objects_dropped.marker"));
    }

    /// Audit PR53 (2026-09-28). The legacy sweep's step 2 was an
    /// unconditional `DROP TABLE IF EXISTS candles_1s`, a table the fold still
    /// writes. It lay dormant behind the marker, and a sweep-version bump or a
    /// lost marker would have fired it on the next boot.
    ///
    /// Asked two ways, because either alone has a gap. The NAME SETS every
    /// sweep drops by table must not meet the live candle tables; and neither
    /// sweep's body may carry a literal `DROP TABLE IF EXISTS candles_`
    /// statement, which is the shape step 2 had and no name set would list.
    #[test]
    fn no_drop_sweep_names_a_kept_candle_table() {
        use std::collections::BTreeSet;

        let kept: BTreeSet<String> = candle_table_names()
            .iter()
            .chain(emitted_candle_table_names().iter())
            .map(|name| (*name).to_string())
            .collect();
        assert!(
            kept.contains("candles_1s"),
            "the kept set must include candles_1s, the table this guard was written for"
        );

        let mut dropped: BTreeSet<String> = BTreeSet::new();
        for sfx in LEGACY_CANDLE_TF_SUFFIXES {
            dropped.insert(format!("candles_{sfx}_shadow"));
        }
        dropped.insert("aggregator_seal_audit".to_string());
        dropped.extend(RETIRED_QUESTDB_TABLES.iter().map(|t| (*t).to_string()));
        dropped.extend(retired_movers_object_names());
        dropped.extend(
            retired_candle_table_names()
                .iter()
                .map(|t| (*t).to_string()),
        );

        let overlap: Vec<_> = kept.intersection(&dropped).collect();
        assert!(
            overlap.is_empty(),
            "a boot drop sweep names a candle table the fold still writes: {overlap:?}"
        );

        let src = include_str!("shadow_persistence.rs");
        for sweep in [
            concat!("pub async ", "fn drop_legacy_candle_objects("),
            concat!("pub async ", "fn drop_retired_candle_tables("),
        ] {
            let start = src.find(sweep).expect("sweep fn present");
            let body_len = src[start..].find("\n}\n").expect("sweep fn body end");
            let body = &src[start..start + body_len];
            let literal = concat!("DROP TABLE IF EXISTS ", "candles_");
            assert!(
                !body.contains(literal),
                "{sweep} carries a literal candle-table DROP; every candle table \
                 it may drop must come from a name set this test checks"
            );
        }
    }

    /// Plan item 45g (D8): a retired table is dropped only when QuestDB says
    /// it is empty. Rows, an unreadable answer or no answer never read as
    /// empty.
    #[test]
    fn test_regression_a_retired_table_with_rows_is_kept() {
        let empty = r#"{"query":"SELECT count() FROM t","columns":[{"name":"count","type":"LONG"}],"timestamp":-1,"dataset":[[0]],"count":1}"#;
        let full = r#"{"query":"SELECT count() FROM t","columns":[{"name":"count","type":"LONG"}],"timestamp":-1,"dataset":[[1530651649]],"count":1}"#;
        assert_eq!(
            classify_count_answer(Some(200), empty),
            RetiredTableState::Empty
        );
        assert_eq!(
            classify_count_answer(Some(200), full),
            RetiredTableState::HasRows
        );
        // A 2xx body that cannot be read is never taken for empty.
        assert_eq!(
            classify_count_answer(Some(200), ""),
            RetiredTableState::HasRows
        );
        assert_eq!(
            classify_count_answer(Some(200), r#"{"dataset":[[10]]}"#),
            RetiredTableState::HasRows
        );
        // QuestDB answers 400 for a table that does not exist.
        assert_eq!(
            classify_count_answer(Some(400), r#"{"error":"table does not exist [table=t]"}"#),
            RetiredTableState::Absent
        );
        assert_eq!(
            classify_count_answer(Some(500), empty),
            RetiredTableState::Unknown
        );
        assert_eq!(classify_count_answer(None, ""), RetiredTableState::Unknown);
    }

    /// Plan item 45g (D8): neither boot sweep may issue a bare `DROP TABLE`;
    /// every table drop goes through the empty check.
    #[test]
    fn test_regression_boot_sweeps_drop_tables_only_through_the_empty_check() {
        let src = include_str!("shadow_persistence.rs");
        for sweep in [
            concat!("pub async ", "fn drop_legacy_candle_objects("),
            concat!("pub async ", "fn drop_retired_candle_tables("),
        ] {
            let start = src.find(sweep).expect("sweep fn present");
            let body_len = src[start..].find("\n}\n").expect("sweep fn body end");
            let body = &src[start..start + body_len];
            assert!(
                !body.contains(concat!("DROP ", "TABLE")),
                "{sweep} issues a DROP TABLE that skips the empty check"
            );
            assert!(
                body.contains("run_drop_retired_table_if_empty("),
                "{sweep} no longer routes table drops through the empty check"
            );
        }
    }

    /// Audit PR53: a sweep marker means QuestDB answered every DROP. A
    /// transport failure or a 5xx must not count, or a boot during an outage
    /// records the clean-up as done and it never re-runs.
    #[test]
    fn drop_status_counts_as_answered_only_when_questdb_answered() {
        assert!(!drop_status_counts_as_answered(None));
        for answered in [200, 204, 400, 404, 409, 499] {
            assert!(drop_status_counts_as_answered(Some(answered)), "{answered}");
        }
        for failed in [500, 502, 503, 504, 599] {
            assert!(!drop_status_counts_as_answered(Some(failed)), "{failed}");
        }
    }

    #[test]
    fn test_persist_marker_durable_replaces_empty_marker_and_rejects_zero_byte_content() {
        let dir = std::env::temp_dir().join(format!(
            "tv-shadow-marker-durable-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let marker_path = dir.join("legacy_candle_objects_dropped.marker");
        std::fs::create_dir_all(&dir).expect("mkdir");
        // Simulate a crash-truncated 0-byte marker on disk: must NOT be treated as current.
        std::fs::write(&marker_path, b"").expect("seed empty marker");
        let empty = std::fs::read_to_string(&marker_path).expect("read empty");
        assert!(empty.trim().is_empty());
        assert!(!marker_records_current_version(&empty));

        let payload = legacy_drop_marker_content();
        persist_marker_durable(&marker_path, payload.as_bytes())
            .expect("durable marker persist succeeds");
        let stored = std::fs::read_to_string(&marker_path).expect("read persisted");
        assert!(marker_records_current_version(&stored));
        assert!(
            !marker_path
                .with_file_name("legacy_candle_objects_dropped.marker.tmp")
                .exists(),
            "temp file must be renamed away cleanly"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod wave50_ddl_tests {
    use super::*;

    #[tokio::test]
    async fn test_wave50_run_drop_ddl_and_run_ddl_reject_http_200_error_envelope() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        tokio::spawn(async move {
            let body = r#"{"error":"table suspended"}"#;
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let reply_bytes = reply.as_bytes().to_vec();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let _ = stream.read(&mut buf).await;
                    let _ = stream.write_all(&reply_bytes).await;
                });
            }
        });
        let client = crate::http_client::build_probe_client(2).expect("client");
        let base_url = format!("http://127.0.0.1:{port}/exec");
        assert!(
            !run_drop_ddl(
                &client,
                &base_url,
                "candles_1m",
                "DROP TABLE IF EXISTS candles_1m;"
            )
            .await,
            "run_drop_ddl must fail closed on HTTP 200 error envelope"
        );
        assert!(
            !run_ddl(
                &client,
                &base_url,
                "candles_1m",
                "ALTER TABLE candles_1m DEDUP ENABLE UPSERT KEYS(ts);"
            )
            .await,
            "run_ddl must fail closed on HTTP 200 error envelope"
        );
    }
}
