//! `option_contract_1m_rest` table — the per-contract 1m candle leg of the
//! Groww per-minute REST pipeline (operator grant 2026-07-13, PR-4 the
//! fill-model leg; plan `.claude/plans/active-plan-groww-rest-1m.md`;
//! authorization `groww-second-feed-scope-2026-06-19.md` §38 +
//! `no-rest-except-live-feed-2026-06-27.md` §9; runbook
//! `.claude/rules/project/rest-1m-pipeline-error-codes.md`).
//!
//! ONE row per `(minute, contract)` fetched by the per-minute Groww
//! `GET /v1/historical/candles` contract fetcher
//! (`crates/app/src/groww_contract_1m_boot.rs`, `segment=FNO`,
//! `groww_symbol` identity like `NSE-NIFTY-04Jan24-19200-CE`) for the
//! BOUNDED ATM-window contract selection of the 3 underlyings. The
//! designated `ts` is the candle's MINUTE-OPEN IST stamp — a re-fetch /
//! backfill of the same minute UPSERTs in place (DEDUP idempotency by
//! construction).
//!
//! ## Identity columns (the fill-model join keys)
//! - `security_id` — the contract's Groww `exchange_token` (the SAME id
//!   space the Groww live lane would use for the contract) — uniquely
//!   identifies the contract WITHIN its exchange; `exchange_segment`
//!   (`NSE_FNO`/`BSE_FNO`) completes the composite identity (I-P1-11).
//! - `groww_symbol` — the full per-contract identity string (STRING, not
//!   SYMBOL: strike × expiry churn would grow a symbol table unboundedly).
//! - `underlying_symbol` / `expiry` / `strike` / `leg` — the human
//!   contract decomposition (labels/columns, NOT in the DEDUP key — the
//!   token+segment pair already uniquely identifies the contract, and a
//!   float `strike` in a DEDUP key is the exact bit-pattern hazard the
//!   chain table's parse-only invariant exists to contain).
//!
//! ## Honesty columns
//! - `close_to_data_ms` — wall-clock ms from the minute CLOSE to the
//!   successful retrieval (the Quote-2 measured-never-asserted number; a
//!   backfilled minute carries its REAL > 60 s delay).
//! - `oi` — the candle tuple's `open_interest` element (tuple[6]) —
//!   production-grounded via bruteX's daily pulls; stored verbatim.
//! - `fetched_at` — the retrieval wall-clock instant (IST), forensic.
//!
//! ## Schema
//!
//! ```sql
//! CREATE TABLE IF NOT EXISTS option_contract_1m_rest (
//!     ts TIMESTAMP, trading_date_ist TIMESTAMP, security_id LONG,
//!     exchange_segment SYMBOL, feed SYMBOL, source SYMBOL,
//!     underlying_symbol SYMBOL, leg SYMBOL, groww_symbol STRING,
//!     expiry TIMESTAMP, strike DOUBLE,
//!     open DOUBLE, high DOUBLE, low DOUBLE, close DOUBLE,
//!     volume LONG, oi LONG, close_to_data_ms LONG, fetched_at TIMESTAMP,
//!     underlying_spot DOUBLE, moneyness SYMBOL
//! ) timestamp(ts) PARTITION BY DAY
//!   DEDUP UPSERT KEYS(ts, security_id, exchange_segment, feed);
//! ```

use anyhow::{Context, Result};
use questdb::ingress::{Buffer, ProtocolVersion, Sender, TimestampNanos};
use tracing::{error, warn};

use tickvault_common::config::QuestDbConfig;

/// QuestDB table name — one row per fetched `(minute, contract)`.
pub const OPTION_CONTRACT_1M_REST_TABLE: &str = "rest_option_contract_1m";

/// The pre-2026-08-14 name — boot-migration rename source only.
pub const LEGACY_OPTION_CONTRACT_1M_REST_TABLE: &str = "option_contract_1m_rest";

/// DEDUP key. Designated `ts` FIRST (2026-04-28 regression rule);
/// `exchange_segment` alongside `security_id` (I-P1-11 — Groww
/// exchange_tokens are only unique WITHIN an exchange, so NSE_FNO/BSE_FNO
/// must be in-key); `feed` in-key (operator override 2026-06-28 —
/// feed-in-key EVERYWHERE). A re-fetch/backfill of the same contract
/// minute UPSERTs in place, never duplicates.
pub const DEDUP_KEY_OPTION_CONTRACT_1M_REST: &str = "ts, security_id, exchange_segment, feed";

/// `feed` SYMBOL value — the source broker is Groww (the ONLY writer
/// today; a future Dhan contract leg would stamp `dhan` and never collide
/// — `feed` is in the DEDUP key).
pub const OPTION_CONTRACT_1M_REST_FEED_GROWW: &str = "groww";

/// `source` SYMBOL label — the rows come from Groww's
/// `GET /v1/historical/candles` endpoint (provenance label, NOT in-key).
pub const OPTION_CONTRACT_1M_REST_SOURCE_GROWW_CANDLES: &str = "rest_candles";

/// `exchange_segment` SYMBOL values — the contract legs are index-option
/// contracts on NSE (NIFTY/BANKNIFTY chains) or BSE (SENSEX chain).
pub const OPTION_CONTRACT_1M_REST_SEGMENT_NSE_FNO: &str = "NSE_FNO";
/// See [`OPTION_CONTRACT_1M_REST_SEGMENT_NSE_FNO`].
pub const OPTION_CONTRACT_1M_REST_SEGMENT_BSE_FNO: &str = "BSE_FNO";

/// `leg` SYMBOL values (`CE`/`PE`) — mirror the `option_chain_1m` leg
/// labels so the two tables join on the same wire strings.
pub const OPTION_CONTRACT_1M_REST_LEG_CE: &str = "CE";
/// See [`OPTION_CONTRACT_1M_REST_LEG_CE`].
pub const OPTION_CONTRACT_1M_REST_LEG_PE: &str = "PE";

const QUESTDB_DDL_TIMEOUT_SECS: u64 = 10;

/// One fetched per-contract 1m candle row, ready for ILP write.
#[derive(Clone, Debug, PartialEq)]
pub struct OptionContract1mRestRow {
    /// Designated timestamp — the candle's MINUTE-OPEN, IST nanoseconds.
    pub ts_ist_nanos: i64,
    /// The trading day — IST midnight nanoseconds.
    pub trading_date_ist_nanos: i64,
    /// The contract's Groww `exchange_token` (numeric) — the feed's own
    /// contract id space; composite-unique with `exchange_segment`.
    pub security_id: i64,
    /// `NSE_FNO` / `BSE_FNO`.
    pub exchange_segment: &'static str,
    /// Underlying's PLAIN symbol (`NIFTY` / `BANKNIFTY` / `SENSEX`).
    pub underlying_symbol: &'static str,
    /// `CE` / `PE`.
    pub leg: &'static str,
    /// The full per-contract identity (`NSE-NIFTY-04Jan24-19200-CE`) —
    /// exactly the `groww_symbol` the fetch request carried.
    pub groww_symbol: String,
    /// Contract expiry — IST midnight nanoseconds.
    pub expiry_ist_nanos: i64,
    /// Strike price — PARSE-ONLY provenance (the instruments master's
    /// `groww_symbol` segment), never computed (label column, not in-key).
    pub strike: f64,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    /// Groww-reported contract volume (zero-trade minutes may be absent
    /// entirely — absence is counted upstream, never fabricated).
    pub volume: i64,
    /// Groww-reported open interest (candle tuple element 6) — verbatim.
    pub oi: i64,
    /// Wall-clock ms from the minute CLOSE to the successful retrieval —
    /// the honest measured freshness number (backfilled rows carry their
    /// REAL > 60 s delay; the decision-freshness gate reads this column).
    pub close_to_data_ms: i64,
    /// Retrieval wall-clock instant, IST nanoseconds.
    pub fetched_at_ist_nanos: i64,
    /// The CHAIN leg's anchor LTP this row's moneyness was classified
    /// against (0.0 = no fresh anchor — moneyness is then UNKNOWN). The
    /// audit-recompute column: the contract table has no other spot field,
    /// so a moneyness label without the spot it used would be un-auditable.
    /// Anchor-relative (≤5-min staleness gate), NOT candle-minute-exact —
    /// stated honestly per the §38.8 decision-freshness discipline.
    pub underlying_spot: f64,
    /// Write-time moneyness classification (`"ITM"`/`"ATM"`/`"OTM"`/
    /// `"UNKNOWN"` — `tickvault_common::moneyness::Moneyness::as_str()`).
    /// AUDIT MIRROR ONLY (operator directive 2026-07-14); NOT in the
    /// DEDUP key (label column).
    pub moneyness: &'static str,
}

/// The idempotent `CREATE TABLE` DDL for `option_contract_1m_rest`. Pure.
#[must_use]
pub fn option_contract_1m_rest_create_ddl() -> String {
    format!(
        "CREATE TABLE IF NOT EXISTS {OPTION_CONTRACT_1M_REST_TABLE} (\
            ts                TIMESTAMP, \
            trading_date_ist  TIMESTAMP, \
            security_id       LONG, \
            exchange_segment  SYMBOL, \
            feed              SYMBOL, \
            source            SYMBOL, \
            underlying_symbol SYMBOL, \
            leg               SYMBOL, \
            groww_symbol      STRING, \
            expiry            TIMESTAMP, \
            strike            DOUBLE, \
            open              DOUBLE, \
            high              DOUBLE, \
            low               DOUBLE, \
            close             DOUBLE, \
            volume            LONG, \
            oi                LONG, \
            close_to_data_ms  LONG, \
            fetched_at        TIMESTAMP, \
            underlying_spot   DOUBLE, \
            moneyness         SYMBOL\
        ) timestamp(ts) PARTITION BY DAY \
        DEDUP UPSERT KEYS({DEDUP_KEY_OPTION_CONTRACT_1M_REST});"
    )
}

/// Create the `option_contract_1m_rest` table if absent (idempotent
/// schema-self-heal order: CREATE → per-column `ALTER ADD COLUMN IF NOT
/// EXISTS` → DEDUP ENABLE, so a table created by an earlier build
/// auto-migrates; never a table drop — SEBI retention).
///
/// Failures log at `error!` (code SPOT1M-02 — the contract leg REUSES the
/// spot persist-failure taxonomy with a `leg` field per the runbook) but
/// never block — NOTE the HTTP-CLIENT-01-class consequence: a failed
/// ensure leaves the table to be auto-created by the first ILP write
/// WITHOUT DEDUP UPSERT KEYS — a duplicate-row window until a later
/// ensure succeeds.
// TEST-EXEMPT: live-QuestDB DDL runner (DDL strings unit-tested via the create_ddl tests; the 200/500/unreachable arms exercised via the mock-HTTP tokio tests below)
pub async fn ensure_option_contract_1m_rest_table(questdb_config: &QuestDbConfig) {
    let base_url = format!(
        "http://{}:{}/exec",
        questdb_config.host, questdb_config.http_port
    );
    let client = match reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(QUESTDB_DDL_TIMEOUT_SECS))
        .build()
    {
        Ok(c) => c,
        Err(err) => {
            metrics::counter!(
                "tv_groww_contract1m_persist_errors_total", "stage" => "ensure_client_build"
            )
            .increment(1);
            error!(
                code = "SPOT1M-02",
                stage = "ensure_client_build",
                leg = "contract_1m",
                ?err,
                "SPOT1M-02: HTTP client build failed — option_contract_1m_rest \
                 table not ensured (first ILP write may auto-create it WITHOUT \
                 dedup — duplicate-row window until the next successful boot)"
            );
            return;
        }
    };
    // RENAME-FIRST migration — this table was MISSING it (2026-08-14 fix).
    //
    // The rename to the `rest_` prefix landed for the spot and chain tables
    // but not this one, even though `LEGACY_OPTION_CONTRACT_1M_REST_TABLE`
    // was defined alongside them. Consequence on any box that had already
    // written this table: the CREATE below mints an EMPTY table under the new
    // name beside the populated old one, and the history silently splits in
    // two — the exact failure the RENAME-FIRST ordering exists to prevent.
    // Worse, the legacy name was simultaneously added to the partition
    // manager's retention-exempt list on the reasoning that a rename makes
    // the old table cease to exist; with no rename, that orphan was exempted
    // from ever being swept.
    // The ONE refusal that is not routine: both tables present means the
    // history is split and only an operator can decide how to merge it. This
    // leg is the likeliest to hit it, because it shipped the CREATE without a
    // rename — any box that ran that build already has the empty new table.
    if crate::http_client::try_rename_legacy_table(
        &client,
        &base_url,
        LEGACY_OPTION_CONTRACT_1M_REST_TABLE,
        OPTION_CONTRACT_1M_REST_TABLE,
    )
    .await
        == crate::http_client::LegacyRenameOutcome::Split
    {
        metrics::counter!(
            "tv_groww_contract1m_persist_errors_total",
            "stage" => "legacy_table_split"
        )
        .increment(1);
        error!(
            code = "SPOT1M-02",
            stage = "legacy_table_split",
            leg = "contract_1m",
            legacy_table = LEGACY_OPTION_CONTRACT_1M_REST_TABLE,
            current_table = OPTION_CONTRACT_1M_REST_TABLE,
            "SPOT1M-02: both the legacy and current option_contract_1m_rest \
             tables exist — the history is SPLIT across two SEBI-retained \
             tables. New rows land in the current name; everything written \
             before the rename stays in the legacy one. Neither is dropped; \
             merging is an operator decision"
        );
    }
    let mut statements = vec![option_contract_1m_rest_create_ddl()];
    // Per-column self-heal for tables created by earlier builds
    // (observability-architecture.md schema-self-heal pattern). QuestDB
    // ignores ADDs that already exist, so running every boot is free.
    for (col, ty) in [
        ("trading_date_ist", "TIMESTAMP"),
        ("security_id", "LONG"),
        ("exchange_segment", "SYMBOL"),
        ("feed", "SYMBOL"),
        ("source", "SYMBOL"),
        ("underlying_symbol", "SYMBOL"),
        ("leg", "SYMBOL"),
        ("groww_symbol", "STRING"),
        ("expiry", "TIMESTAMP"),
        ("strike", "DOUBLE"),
        ("open", "DOUBLE"),
        ("high", "DOUBLE"),
        ("low", "DOUBLE"),
        ("close", "DOUBLE"),
        ("volume", "LONG"),
        ("oi", "LONG"),
        ("close_to_data_ms", "LONG"),
        ("fetched_at", "TIMESTAMP"),
        // Moneyness classification (2026-07-14, operator directive relayed
        // via the coordinator session): `underlying_spot` = the chain-leg
        // anchor LTP the classification used (≤5-min staleness gate —
        // anchor-relative, not candle-minute-exact, stated honestly);
        // `moneyness` ∈ ITM/ATM/OTM/UNKNOWN. Both additive + nullable;
        // earlier builds' rows stay NULL forever. NEITHER is in the DEDUP
        // key (label columns).
        ("underlying_spot", "DOUBLE"),
        ("moneyness", "SYMBOL"),
    ] {
        statements.push(format!(
            "ALTER TABLE {OPTION_CONTRACT_1M_REST_TABLE} ADD COLUMN IF NOT EXISTS {col} {ty};"
        ));
    }
    statements.push(format!(
        "ALTER TABLE {OPTION_CONTRACT_1M_REST_TABLE} DEDUP ENABLE \
         UPSERT KEYS({DEDUP_KEY_OPTION_CONTRACT_1M_REST});"
    ));
    for ddl in &statements {
        match client
            .get(&base_url)
            .query(&[("query", ddl.as_str())])
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => {}
            Ok(resp) => {
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                metrics::counter!(
                    "tv_groww_contract1m_persist_errors_total", "stage" => "ensure_ddl"
                )
                .increment(1);
                error!(code = "SPOT1M-02", stage = "ensure_ddl", leg = "contract_1m",
                    %status, ddl = ddl.as_str(),
                    body = %body.chars().take(200).collect::<String>(),
                    "SPOT1M-02: option_contract_1m_rest DDL returned non-2xx \
                     (dedup may be missing — duplicate-row window until a \
                     later ensure succeeds)");
            }
            Err(err) => {
                metrics::counter!(
                    "tv_groww_contract1m_persist_errors_total", "stage" => "ensure_ddl"
                )
                .increment(1);
                error!(
                    code = "SPOT1M-02",
                    stage = "ensure_ddl",
                    leg = "contract_1m",
                    ?err,
                    ddl = ddl.as_str(),
                    "SPOT1M-02: option_contract_1m_rest DDL request failed"
                );
            }
        }
    }
}

/// ILP-over-HTTP conf for the per-minute writer — per-flush server ACK (the
/// 2026-07-05 fire-and-forget lesson) with the shadow-candle-writer knobs:
/// `retry_timeout=0` (the questdb-rs internal 10s sleep-and-resend loop is
/// disabled — the fetch loop owns retry cadence) + `request_timeout=5000` ms
/// (bounds a hung flush).
fn option_contract_1m_rest_ilp_http_conf(config: &QuestDbConfig) -> String {
    format!(
        "http::addr={}:{};protocol_version=1;retry_timeout=0;request_timeout=5000;",
        config.host, config.http_port
    )
}

/// Lazy ILP-over-HTTP writer for `option_contract_1m_rest`. Mirrors
/// `Spot1mRestWriter`: unreachable QuestDB at construction still builds
/// (rows buffer locally); `flush` returns `Err` — incl. server-side rejects
/// via the HTTP ACK — and a failed flush DISCARDS pending (poisoned-buffer
/// defense; rows are re-fetchable + DEDUP-idempotent), never silently lost.
pub struct OptionContract1mRestWriter {
    sender: Option<Sender>,
    buffer: Buffer,
    pending: usize,
}

impl OptionContract1mRestWriter {
    /// Production constructor — ILP-over-HTTP sender, lazy on failure.
    #[must_use]
    // TEST-EXEMPT: production ILP-connect constructor (lazy-build contract exercised via test_contract1m_writer_new_is_lazy...); append/flush paths covered via for_test()
    pub fn new(config: &QuestDbConfig) -> Self {
        let conf = option_contract_1m_rest_ilp_http_conf(config);
        match Sender::from_conf(&conf) {
            Ok(s) => {
                let b = s.new_buffer();
                Self {
                    sender: Some(s),
                    buffer: b,
                    pending: 0,
                }
            }
            Err(err) => {
                warn!(
                    ?err,
                    "option_contract_1m_rest writer: QuestDB unreachable — buffering locally"
                );
                Self {
                    sender: None,
                    buffer: Buffer::new(ProtocolVersion::V1),
                    pending: 0,
                }
            }
        }
    }

    /// Test constructor — disconnected writer, empty buffer.
    #[must_use]
    // TEST-EXEMPT: test-only helper used by the append/flush unit tests below.
    pub fn for_test() -> Self {
        Self {
            sender: None,
            buffer: Buffer::new(ProtocolVersion::V1),
            pending: 0,
        }
    }

    /// Rows appended but not yet flushed.
    #[must_use]
    // TEST-EXEMPT: observability accessor, exercised by the append tests below.
    pub fn pending(&self) -> usize {
        self.pending
    }

    /// Test-only view of the ILP buffer bytes (shape assertions).
    #[cfg(test)]
    fn buffer_utf8(&self) -> String {
        String::from_utf8(self.buffer.as_bytes().to_vec()).unwrap_or_default()
    }

    /// Appends one per-contract 1m candle row (cold path, ≤ the per-minute
    /// contract cap rows/minute).
    ///
    /// # Errors
    /// Propagates ILP buffer errors (table/column append failure).
    pub fn append_row(&mut self, r: &OptionContract1mRestRow) -> Result<()> {
        self.buffer.set_marker().context("set_marker")?;
        let append_res: Result<()> = (|| {
            fn clean_sym(raw: &str) -> std::borrow::Cow<'_, str> {
                let s = tickvault_common::sanitize::sanitize_ilp_symbol(raw);
                if s.is_empty() {
                    std::borrow::Cow::Borrowed("n/a")
                } else {
                    s
                }
            }
            let exchange_segment = clean_sym(r.exchange_segment);
            let underlying_symbol = clean_sym(r.underlying_symbol);
            let leg = clean_sym(r.leg);
            let moneyness = clean_sym(r.moneyness);
            let groww_symbol =
                tickvault_common::sanitize::sanitize_ilp_string(r.groww_symbol.as_str());
            let mut row = self
                .buffer
                .table(OPTION_CONTRACT_1M_REST_TABLE)
                .context("table")?
                // Symbols BEFORE columns (ILP tags-before-fields rule).
                .symbol("exchange_segment", exchange_segment.as_ref())
                .context("exchange_segment")?
                .symbol("feed", OPTION_CONTRACT_1M_REST_FEED_GROWW)
                .context("feed")?
                .symbol("source", OPTION_CONTRACT_1M_REST_SOURCE_GROWW_CANDLES)
                .context("source")?
                .symbol("underlying_symbol", underlying_symbol.as_ref())
                .context("underlying_symbol")?
                .symbol("leg", leg.as_ref())
                .context("leg")?
                // Moneyness audit-mirror stamp (2026-07-14) — a SYMBOL tag,
                // before every `.column_*` (ILP tags-before-fields rule).
                .symbol("moneyness", moneyness.as_ref())
                .context("moneyness")?
                .column_str("groww_symbol", groww_symbol.as_str())
                .context("groww_symbol")?
                .column_ts(
                    "trading_date_ist",
                    TimestampNanos::new(r.trading_date_ist_nanos),
                )
                .context("trading_date_ist")?
                .column_i64("security_id", r.security_id)
                .context("security_id")?
                .column_ts("expiry", TimestampNanos::new(r.expiry_ist_nanos))
                .context("expiry")?;
            if r.strike.is_finite() {
                row = row.column_f64("strike", r.strike).context("strike")?;
            }
            if r.open.is_finite() {
                row = row.column_f64("open", r.open).context("open")?;
            }
            if r.high.is_finite() {
                row = row.column_f64("high", r.high).context("high")?;
            }
            if r.low.is_finite() {
                row = row.column_f64("low", r.low).context("low")?;
            }
            if r.close.is_finite() {
                row = row.column_f64("close", r.close).context("close")?;
            }
            row = row
                .column_i64("volume", r.volume)
                .context("volume")?
                .column_i64("oi", r.oi)
                .context("oi")?
                .column_i64("close_to_data_ms", r.close_to_data_ms)
                .context("close_to_data_ms")?
                .column_ts("fetched_at", TimestampNanos::new(r.fetched_at_ist_nanos))
                .context("fetched_at")?;
            // The anchor spot the moneyness was classified against (0.0 =
            // no fresh anchor → moneyness UNKNOWN) — audit recompute.
            if r.underlying_spot.is_finite() {
                row = row
                    .column_f64("underlying_spot", r.underlying_spot)
                    .context("underlying_spot")?;
            }
            row.at(TimestampNanos::new(r.ts_ist_nanos))
                .context("designated timestamp")?;
            Ok(())
        })();
        if let Err(err) = append_res {
            crate::audit_spill::rewind_ilp_buffer_after_error(
                &mut self.buffer,
                &mut self.pending,
                None,
            );
            return Err(err);
        }
        self.pending = self.pending.saturating_add(1);
        Ok(())
    }

    /// Flushes buffered rows over ILP-HTTP (per-flush server ACK).
    ///
    /// On ANY failed flush the pending buffer is DISCARDED (the 2026-07-06
    /// shadow-writer `discard_pending` precedent): a server-REJECTED row
    /// retained across flushes would be re-sent every minute forever and
    /// block ALL later rows for the session. The rows are re-fetchable and
    /// DEDUP-idempotent, and the miss is LOUD (SPOT1M-02 error at the call
    /// site + `tv_groww_contract1m_rows_discarded_total` + the minute
    /// feeds the failure edge).
    ///
    /// # Errors
    /// `Err` when disconnected or the HTTP flush fails (pending discarded).
    pub fn flush(&mut self) -> Result<()> {
        if self.pending == 0 {
            return Ok(());
        }
        if self.sender.is_none() {
            let dropped = self.discard_pending();
            anyhow::bail!(
                "option_contract_1m_rest: no ILP sender (QuestDB unreachable) — \
                 {dropped} pending row(s) discarded (re-fetchable, DEDUP-idempotent)"
            );
        }
        let flushed = self
            .sender
            .as_mut()
            .map(|sender| sender.flush(&mut self.buffer));
        match flushed {
            Some(Ok(())) => {
                self.pending = 0;
                Ok(())
            }
            Some(Err(err)) => {
                let dropped = self.discard_pending();
                Err(anyhow::Error::new(err).context(format!(
                    "option_contract_1m_rest ILP flush failed — {dropped} pending \
                     row(s) discarded (poisoned-buffer defense; rows are re-fetchable)"
                )))
            }
            // Unreachable (checked above) — treated as the no-sender arm.
            None => {
                let dropped = self.discard_pending();
                anyhow::bail!(
                    "option_contract_1m_rest: ILP sender vanished — {dropped} row(s) discarded"
                );
            }
        }
    }

    /// Drop every buffered-but-unflushed row (poisoned-buffer defense).
    /// Returns the discarded row count; counted by
    /// `tv_groww_contract1m_rows_discarded_total` so a discard is never
    /// silent.
    pub fn discard_pending(&mut self) -> usize {
        if self.pending == 0 && self.buffer.is_empty() {
            return 0;
        }
        let dropped = self.pending;
        if dropped > 0 {
            metrics::counter!("tv_groww_contract1m_rows_discarded_total").increment(dropped as u64);
        }
        self.buffer.clear();
        self.pending = 0;
        dropped
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// Retention-registration pin (round-1 review LOW): the partition
    /// manager MUST carry `option_contract_1m_rest` in its managed set —
    /// deleting the registration would let the hot window grow unbounded
    /// on the 50 GB EBS. Source-scan ratchet (the
    /// partition_retention_coverage_guard covers the table-constant side;
    /// this pins the manager side by name).
    #[test]
    fn test_partition_manager_registers_option_contract_1m_rest() {
        let src = include_str!("partition_manager.rs");
        assert!(
            src.contains("\"rest_option_contract_1m\""),
            "partition_manager.rs must register rest_option_contract_1m for retention"
        );
    }

    fn sample_row() -> OptionContract1mRestRow {
        OptionContract1mRestRow {
            // 2026-07-10 09:15:00 IST-as-epoch minute-open (illustrative).
            ts_ist_nanos: 1_770_000_900_000_000_000,
            trading_date_ist_nanos: 1_769_990_400_000_000_000,
            security_id: 66_825,
            exchange_segment: OPTION_CONTRACT_1M_REST_SEGMENT_NSE_FNO,
            underlying_symbol: "NIFTY",
            leg: OPTION_CONTRACT_1M_REST_LEG_CE,
            groww_symbol: "NSE-NIFTY-30Jul26-25500-CE".to_string(),
            expiry_ist_nanos: 1_784_918_400_000_000_000,
            strike: 25_500.0,
            open: 181.3,
            high: 190.85,
            low: 178.0,
            close: 188.2,
            volume: 125_450,
            oi: 3_412_500,
            close_to_data_ms: 1_842,
            fetched_at_ist_nanos: 1_770_000_961_842_000_000,
            underlying_spot: 25_642.8,
            // 25500 CE with the anchor spot above (strike < spot) — ITM.
            moneyness: "ITM",
        }
    }

    #[test]
    fn test_option_contract_1m_rest_create_ddl_contains_expected_columns() {
        let ddl = option_contract_1m_rest_create_ddl();
        for col in [
            "ts ",
            "trading_date_ist",
            "security_id",
            "exchange_segment",
            "feed",
            "source",
            "underlying_symbol",
            "leg",
            "groww_symbol",
            "expiry",
            "strike",
            "open",
            "high",
            "low",
            "close",
            "volume",
            "oi",
            "close_to_data_ms",
            "fetched_at",
            "underlying_spot",
            "moneyness",
        ] {
            assert!(ddl.contains(col), "DDL missing column {col:?}: {ddl}");
        }
        assert!(ddl.contains("CREATE TABLE IF NOT EXISTS"));
        assert!(ddl.contains("PARTITION BY DAY"));
        assert!(ddl.contains(&format!(
            "DEDUP UPSERT KEYS({DEDUP_KEY_OPTION_CONTRACT_1M_REST})"
        )));
        // The per-contract identity string is STRING (not SYMBOL): strike ×
        // expiry churn would grow a symbol table unboundedly.
        assert!(ddl.contains("groww_symbol      STRING"));
    }

    /// DEDUP-key discipline: designated `ts` FIRST (2026-04-28 regression
    /// rule); `exchange_segment` with `security_id` (I-P1-11 — Groww
    /// tokens are only exchange-unique); `feed` in-key (operator override
    /// 2026-06-28) — whole-token matches. The float `strike` is
    /// deliberately NOT in the key (bit-pattern hazard; token+segment
    /// already uniquely identify the contract).
    #[test]
    fn test_option_contract_1m_rest_dedup_key_ts_first_segment_and_feed_in_key() {
        assert!(
            DEDUP_KEY_OPTION_CONTRACT_1M_REST
                .trim_start()
                .starts_with("ts,")
        );
        let has_token = |t: &str| {
            DEDUP_KEY_OPTION_CONTRACT_1M_REST
                .split([',', ' '])
                .map(str::trim)
                .any(|tok| tok == t)
        };
        assert!(has_token("security_id"));
        assert!(has_token("exchange_segment"));
        assert!(has_token("feed"));
        assert!(!has_token("strike"), "float strike must never be in-key");
        // Exactly (ts, security_id, exchange_segment, feed).
        assert_eq!(
            DEDUP_KEY_OPTION_CONTRACT_1M_REST.matches(',').count() + 1,
            4
        );
    }

    #[test]
    fn test_option_contract_1m_rest_symbol_labels_stable() {
        assert_eq!(OPTION_CONTRACT_1M_REST_TABLE, "rest_option_contract_1m");
        assert_eq!(
            LEGACY_OPTION_CONTRACT_1M_REST_TABLE,
            "option_contract_1m_rest"
        );
        assert_eq!(OPTION_CONTRACT_1M_REST_FEED_GROWW, "groww");
        assert_eq!(OPTION_CONTRACT_1M_REST_SOURCE_GROWW_CANDLES, "rest_candles");
        assert_eq!(OPTION_CONTRACT_1M_REST_SEGMENT_NSE_FNO, "NSE_FNO");
        assert_eq!(OPTION_CONTRACT_1M_REST_SEGMENT_BSE_FNO, "BSE_FNO");
        assert_eq!(OPTION_CONTRACT_1M_REST_LEG_CE, "CE");
        assert_eq!(OPTION_CONTRACT_1M_REST_LEG_PE, "PE");
    }

    #[test]
    fn test_append_row_writes_symbols_and_columns() {
        let mut w = OptionContract1mRestWriter::for_test();
        w.append_row(&sample_row()).expect("append must succeed");
        assert_eq!(w.pending(), 1);
        let line = w.buffer_utf8();
        assert!(line.starts_with(OPTION_CONTRACT_1M_REST_TABLE));
        assert!(
            line.contains(",exchange_segment=NSE_FNO"),
            "segment tag missing: {line}"
        );
        assert!(line.contains(",feed=groww"), "feed tag missing: {line}");
        assert!(
            line.contains(",source=rest_candles"),
            "source tag missing: {line}"
        );
        assert!(
            line.contains(",underlying_symbol=NIFTY"),
            "underlying tag missing: {line}"
        );
        assert!(line.contains(",leg=CE"), "leg tag missing: {line}");
        assert!(
            line.contains("groww_symbol=\"NSE-NIFTY-30Jul26-25500-CE\""),
            "groww_symbol string column missing: {line}"
        );
        assert!(line.contains("security_id=66825i"), "token missing: {line}");
        assert!(line.contains("oi=3412500i"), "oi column missing: {line}");
        assert!(
            line.contains("close_to_data_ms=1842i"),
            "latency column missing: {line}"
        );
        assert!(line.contains("volume=125450i"), "volume missing: {line}");
    }

    /// The 2026-07-14 moneyness audit-mirror stamp: `moneyness` is a
    /// SYMBOL TAG (before the first field) and `underlying_spot` (the
    /// anchor LTP the classification used) is a DOUBLE field — the
    /// audit-recompute pair.
    #[test]
    fn test_contract1m_append_row_stamps_moneyness_and_underlying_spot() {
        let mut w = OptionContract1mRestWriter::for_test();
        w.append_row(&sample_row()).expect("append must succeed");
        let line = w.buffer_utf8();
        let tags = line.split(' ').next().unwrap_or_default();
        assert!(
            tags.contains(",moneyness=ITM"),
            "moneyness must be an ILP TAG (before the first field): {line}"
        );
        assert!(
            line.contains("underlying_spot=25642.8"),
            "the anchor spot must land as a DOUBLE field: {line}"
        );
        // NEVER in the DEDUP key (label columns).
        let has_token = |t: &str| {
            DEDUP_KEY_OPTION_CONTRACT_1M_REST
                .split([',', ' '])
                .map(str::trim)
                .any(|tok| tok == t)
        };
        assert!(!has_token("moneyness"));
        assert!(!has_token("underlying_spot"));
    }

    #[test]
    fn test_contract1m_flush_when_disconnected_errors_and_discards_pending() {
        // Poisoned-buffer defense (shadow-writer precedent): a failed flush
        // DISCARDS the pending buffer — one rejected row can never wedge
        // the rest of the session; rows are re-fetchable + DEDUP-idempotent.
        let mut w = OptionContract1mRestWriter::for_test();
        w.append_row(&sample_row()).expect("append must succeed");
        let err = w.flush().expect_err("disconnected flush must error");
        assert!(err.to_string().contains("no ILP sender"));
        assert!(err.to_string().contains("discarded"));
        assert_eq!(w.pending(), 0, "failed flush discards pending");
        assert!(w.buffer_utf8().is_empty(), "ILP buffer cleared on discard");
        // Empty flush is a no-op Ok.
        let mut empty = OptionContract1mRestWriter::for_test();
        assert!(empty.flush().is_ok());
    }

    /// `discard_pending` clears BOTH the row count and the ILP buffer so
    /// the next fire starts from a clean slate (shadow-writer precedent).
    #[test]
    fn test_contract1m_discard_pending_clears_buffer_and_count() {
        let mut w = OptionContract1mRestWriter::for_test();
        w.append_row(&sample_row()).expect("append must succeed");
        w.append_row(&sample_row()).expect("append must succeed");
        assert_eq!(w.pending(), 2);
        assert!(!w.buffer_utf8().is_empty());
        assert_eq!(w.discard_pending(), 2, "returns the discarded count");
        assert_eq!(w.pending(), 0);
        assert!(w.buffer_utf8().is_empty());
        // Idempotent: a second discard drops nothing.
        assert_eq!(w.discard_pending(), 0);
    }

    /// Transport ratchet (2026-07-05 fire-and-forget lesson): ILP-over-HTTP
    /// with the shadow-candle-writer knobs — never ILP TCP 9009.
    #[test]
    fn test_contract1m_writer_uses_ilp_http_conf_with_bounded_knobs() {
        let cfg = QuestDbConfig {
            host: "tv-questdb".to_string(),
            http_port: 9000,
            pg_port: 8812,
            ilp_port: 9009,
        };
        let conf = option_contract_1m_rest_ilp_http_conf(&cfg);
        assert_eq!(
            conf,
            "http::addr=tv-questdb:9000;protocol_version=1;retry_timeout=0;request_timeout=5000;"
        );
        assert!(!conf.contains("9009"), "must not target ILP TCP: {conf}");
    }

    // ========================================================================
    // Persistence-helper tests — mock QuestDB /exec HTTP server + unreachable
    // host (the spot_1m_rest_persistence pattern). These exercise the real
    // ensure/constructor code paths: success (200), non-2xx (500) and
    // transport-error arms.
    // ========================================================================

    const MOCK_HTTP_200: &str =
        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 2\r\n\r\n{}";
    const MOCK_HTTP_500: &str = "HTTP/1.1 500 Internal Server Error\r\nConnection: close\r\nContent-Length: 13\r\n\r\n{\"error\":\"x\"}";

    async fn spawn_counting_mock_http(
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

    fn mock_cfg(http_port: u16) -> QuestDbConfig {
        QuestDbConfig {
            host: "127.0.0.1".to_string(),
            http_port,
            pg_port: 1,
            ilp_port: 1,
        }
    }

    fn unreachable_cfg() -> QuestDbConfig {
        // Port 1 is reserved and never listening; guarantees a real HTTP
        // transport failure without touching any live service.
        mock_cfg(1)
    }

    #[tokio::test]
    async fn test_ensure_option_contract_1m_rest_table_mock_200_completes() {
        // Success path: RENAME + CREATE + 20 ADD COLUMN self-heals + DEDUP
        // ENABLE all take the Ok(2xx) arm.
        let (port, seen) = spawn_counting_mock_http(MOCK_HTTP_200).await;
        ensure_option_contract_1m_rest_table(&mock_cfg(port)).await;
        let reqs = seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert_eq!(
            reqs.len(),
            23,
            "expected RENAME + CREATE + 20 ALTER + DEDUP: {reqs:?}"
        );
        assert!(reqs.iter().any(|r| r.contains("RENAME")), "{reqs:?}");
        assert!(reqs.iter().any(|r| r.contains("CREATE")), "{reqs:?}");
        assert!(reqs.iter().any(|r| r.contains("DEDUP")), "{reqs:?}");
    }

    #[tokio::test]
    async fn test_ensure_option_contract_1m_rest_table_mock_500_degrades_without_panic() {
        // Non-2xx path: RENAME 500 triggers the follow-up `SELECT count()`
        // split-history probe inside `try_rename_legacy_table`, then CREATE +
        // 20 ALTER + DEDUP ENABLE all take the log-and-continue arm.
        let (port, seen) = spawn_counting_mock_http(MOCK_HTTP_500).await;
        ensure_option_contract_1m_rest_table(&mock_cfg(port)).await;
        let reqs = seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert_eq!(
            reqs.len(),
            24,
            "expected RENAME + SELECT split probe + CREATE + 20 ALTER + DEDUP on 500"
        );
        assert!(
            reqs.iter().any(|r| r.contains("SELECT")),
            "failed RENAME must issue legacy-table existence probe: {reqs:?}"
        );
    }

    #[tokio::test]
    async fn test_ensure_option_contract_1m_rest_table_unreachable_degrades_without_panic() {
        // Transport-error path: every DDL send Err arm logs and continues.
        ensure_option_contract_1m_rest_table(&unreachable_cfg()).await;
    }

    #[tokio::test]
    async fn test_contract1m_writer_new_is_lazy_and_buffers_without_network() {
        // `Sender::from_conf` with `http::` does not dial at construction
        // (the ws_event_audit precedent), so new() against an unreachable
        // host still builds a sender-backed writer whose appends land in
        // the local buffer — the lazy-construction contract.
        let mut w = OptionContract1mRestWriter::new(&unreachable_cfg());
        assert_eq!(w.pending(), 0, "fresh writer has nothing pending");
        w.append_row(&sample_row())
            .expect("append must succeed without network");
        assert_eq!(w.pending(), 1, "row buffered locally");
    }
}
