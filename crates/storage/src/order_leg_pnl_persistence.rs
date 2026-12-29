//! Cold-path QuestDB persistence for dry-run per-leg option P&L snapshots.
//!
//! Mirrors the `order_update_events_persistence` house pattern: idempotent DDL
//! over `/exec`, a lazy ILP-over-HTTP writer with non-finite clamping and the
//! poisoned-buffer discard defense. Rows are mark/fill snapshots emitted by the
//! paper order runtime (`dry_run` hard-true) — log-sink-only observability.
//!
//! DEDUP carries `feed` per the I-P1-11 extension plus the composite
//! `(security_id, segment)` identity, so a Dhan row and a Groww row for the
//! same contract second stay distinct and re-appends are idempotent.

use anyhow::{Context, Result};
use questdb::ingress::{Buffer, ProtocolVersion, Sender, TimestampNanos};
use tickvault_common::config::QuestDbConfig;

use crate::audit_spill::{AuditSpill, AuditSpillTable, spill_failed_batch};

/// This writer's disk-tier table (audit PR42b).
const SPILL_TABLE: AuditSpillTable = AuditSpillTable::OrderLegPnl;
use tickvault_common::error_code::ErrorCode;
use tickvault_common::sanitize::sanitize_ilp_symbol;
use tracing::{error, warn};

/// QuestDB table holding per-leg P&L snapshots (paper mode only).
pub const ORDER_LEG_PNL_TABLE: &str = "order_leg_pnl";

/// DEDUP UPSERT KEYS — `feed` per the I-P1-11 extension; `segment` beside
/// `security_id` per the composite-uniqueness rule; `event_seq` keeps
/// same-second bursts distinct while an ILP retry collapses idempotently.
pub const DEDUP_KEY_ORDER_LEG_PNL: &str =
    "ts, trading_date_ist, feed, security_id, segment, event_seq";

const QUESTDB_DDL_TIMEOUT_SECS: u64 = 10;
const NANOS_PER_DAY: i64 = 86_400 * 1_000_000_000;

/// Floor an IST wall-clock nanosecond timestamp to IST midnight.
fn ist_midnight_nanos(ts_ist_nanos: i64) -> i64 {
    ts_ist_nanos.saturating_sub(ts_ist_nanos.rem_euclid(NANOS_PER_DAY))
}

/// Column set (name, QuestDB type) — the designated `ts` column is separate.
const ORDER_LEG_PNL_COLUMNS: &[(&str, &str)] = &[
    ("trading_date_ist", "TIMESTAMP"),
    ("feed", "SYMBOL"),
    ("security_id", "LONG"),
    ("segment", "SYMBOL"),
    ("event_seq", "LONG"),
    ("event_kind", "SYMBOL"),
    ("underlying", "SYMBOL"),
    ("expiry", "SYMBOL"),
    ("strike_paise", "LONG"),
    ("option_type", "SYMBOL"),
    ("net_lots", "INT"),
    ("lot_size", "INT"),
    ("avg_entry_price", "DOUBLE"),
    ("mark_price", "DOUBLE"),
    ("realized_pnl", "DOUBLE"),
    ("unrealized_pnl", "DOUBLE"),
    ("mode", "SYMBOL"),
    // 2026-12-24 (feature item 31): fees of this row's fill, then the
    // contract's day. NULL = charges off or unknown, never zero.
    ("charges_status", "SYMBOL"),
    ("charges_paise", "LONG"),
    ("brokerage_paise", "LONG"),
    ("exchange_fee_paise", "LONG"),
    ("sebi_fee_paise", "LONG"),
    ("stt_paise", "LONG"),
    ("stamp_paise", "LONG"),
    ("gst_paise", "LONG"),
    ("charges_rate_version", "LONG"),
    ("charges_day_paise", "LONG"),
    ("exit_charges_est_paise", "LONG"),
    ("net_pnl", "DOUBLE"),
];

/// Build the idempotent CREATE TABLE statement.
#[must_use]
// FINANCIAL-TEST-EXEMPT: DDL string assembly — no price/order arithmetic.
pub fn order_leg_pnl_create_ddl() -> String {
    let mut cols = String::new();
    for (name, ty) in ORDER_LEG_PNL_COLUMNS {
        cols.push_str(", ");
        cols.push_str(name);
        cols.push(' ');
        cols.push_str(ty);
    }
    format!(
        "CREATE TABLE IF NOT EXISTS {ORDER_LEG_PNL_TABLE} ( ts TIMESTAMP{cols} ) \
         timestamp(ts) PARTITION BY DAY DEDUP UPSERT KEYS({DEDUP_KEY_ORDER_LEG_PNL});"
    )
}

/// Per-column self-heal ALTERs + the final DEDUP re-enable.
fn order_leg_pnl_alter_ddls() -> Vec<String> {
    let mut ddls = Vec::with_capacity(ORDER_LEG_PNL_COLUMNS.len() + 1);
    for (name, ty) in ORDER_LEG_PNL_COLUMNS {
        ddls.push(format!(
            "ALTER TABLE {ORDER_LEG_PNL_TABLE} ADD COLUMN IF NOT EXISTS {name} {ty};"
        ));
    }
    ddls.push(format!(
        "ALTER TABLE {ORDER_LEG_PNL_TABLE} DEDUP ENABLE UPSERT KEYS({DEDUP_KEY_ORDER_LEG_PNL});"
    ));
    ddls
}

// TEST-EXEMPT: thin HTTP wrapper over the DDL builders, which are unit-tested;
// exercising it needs a live QuestDB (covered by the boot integration path).
/// Ensure the table + columns + DEDUP keys exist (best-effort, never fatal).
///
/// Returns `true` only when the closing `DEDUP ENABLE UPSERT KEYS` answered
/// 2xx, i.e. the table carries its key whatever created it (audit J3,
/// 2026-10-26). On `false` the caller re-runs this until it is keyed
/// (`candle_ddl_boot::DdlTables::OrderSideAudit`).
pub async fn ensure_order_leg_pnl_table(questdb_config: &QuestDbConfig) -> bool {
    let base_url = format!(
        "http://{}:{}/exec",
        questdb_config.host, questdb_config.http_port
    );
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(QUESTDB_DDL_TIMEOUT_SECS))
        .no_proxy()
        .build()
    {
        Ok(client) => client,
        Err(err) => {
            metrics::counter!("tv_order_leg_pnl_persist_errors_total", "stage" => "ensure_client_build")
                .increment(1);
            error!(
                code = ErrorCode::OrderPnl01PersistFailed.code_str(),
                stage = "ensure_client_build",
                error = %err,
                "order_leg_pnl: DDL client build failed — table ensure skipped this boot"
            );
            return false;
        }
    };
    let mut ddls = vec![order_leg_pnl_create_ddl()];
    ddls.extend(order_leg_pnl_alter_ddls());
    let mut all_ok = true;
    for ddl in &ddls {
        match client
            .get(&base_url)
            .query(&[("query", ddl.as_str())])
            .send()
            .await
        {
            Ok(response) => {
                if let Err(rej) = crate::http_client::check_questdb_ddl_response(response).await {
                    all_ok = false;
                    metrics::counter!("tv_order_leg_pnl_persist_errors_total", "stage" => "ensure_ddl")
                        .increment(1);
                    error!(
                        code = ErrorCode::OrderPnl01PersistFailed.code_str(),
                        stage = "ensure_ddl",
                        status = %rej.status,
                        error_envelope = rej.error_envelope,
                        body = %rej.body_snippet,
                        "order_leg_pnl: DDL refused — duplicate-row window until a later boot's ensure succeeds"
                    );
                }
            }
            Err(err) => {
                all_ok = false;
                metrics::counter!("tv_order_leg_pnl_persist_errors_total", "stage" => "ensure_ddl")
                    .increment(1);
                error!(
                    code = ErrorCode::OrderPnl01PersistFailed.code_str(),
                    stage = "ensure_ddl",
                    error = %err,
                    "order_leg_pnl: DDL unreachable — duplicate-row window until a later boot's ensure succeeds"
                );
            }
        }
    }
    all_ok
}

/// ILP-over-HTTP sender conf — HTTP port (9000), never the TCP ILP port.
fn order_leg_pnl_ilp_http_conf(host: &str, http_port: u16) -> String {
    format!(
        "http::addr={}:{};protocol_version=1;retry_timeout=0;request_timeout=5000;",
        host, http_port
    )
}

/// The fee lines of one fill, whole paise.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LegFillCharge {
    pub total_paise: i64,
    pub brokerage_paise: i64,
    pub exchange_fee_paise: i64,
    pub sebi_fee_paise: i64,
    pub stt_paise: i64,
    pub stamp_paise: i64,
    pub gst_paise: i64,
    /// The price list used: `YYYYMMDD` of its first day, then its revision.
    pub rate_version: i64,
}

/// The fee columns of one row (feature item 31). An absent number is written
/// as NULL (unknown), never as zero.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LegChargeColumns {
    /// `priced`, or why there is no charge (`no_rate`, `rate_expired`, ...).
    pub status: &'static str,
    /// This fill's own fees (fill rows only).
    pub fill: Option<LegFillCharge>,
    /// The contract's fees so far today.
    pub day_paise: Option<i64>,
    /// What closing the rest now would add.
    pub exit_estimate_paise: Option<i64>,
    /// Realized + unrealized less both, rupees.
    pub net_pnl: Option<f64>,
}

impl LegChargeColumns {
    /// Writes the numbers that are known. O(1).
    fn append_to(&self, buffer: &mut Buffer) -> Result<()> {
        let f = self.fill;
        let longs = [
            ("charges_paise", f.map(|c| c.total_paise)),
            ("brokerage_paise", f.map(|c| c.brokerage_paise)),
            ("exchange_fee_paise", f.map(|c| c.exchange_fee_paise)),
            ("sebi_fee_paise", f.map(|c| c.sebi_fee_paise)),
            ("stt_paise", f.map(|c| c.stt_paise)),
            ("stamp_paise", f.map(|c| c.stamp_paise)),
            ("gst_paise", f.map(|c| c.gst_paise)),
            ("charges_rate_version", f.map(|c| c.rate_version)),
            ("charges_day_paise", self.day_paise),
            ("exit_charges_est_paise", self.exit_estimate_paise),
        ];
        for (name, value) in longs {
            if let Some(v) = value {
                buffer
                    .column_i64(name, v)
                    .with_context(|| format!("order_leg_pnl: {name}"))?;
            }
        }
        if let Some(net) = self.net_pnl.filter(|n| n.is_finite()) {
            buffer
                .column_f64("net_pnl", net)
                .context("order_leg_pnl: net_pnl")?;
        }
        Ok(())
    }
}

/// One per-leg P&L snapshot row (mark or fill event).
#[derive(Debug)]
pub struct OrderLegPnlRecord {
    /// IST wall-clock nanoseconds — the designated timestamp.
    pub ts_ist_nanos: i64,
    /// Feed tag (`Feed::as_str()` — "dhan" today).
    pub feed: &'static str,
    /// Contract security id (exchange token domain).
    pub security_id: i64,
    /// Exchange segment slug ("NSE_FNO" / "BSE_FNO").
    pub segment: &'static str,
    /// Process-global receipt sequence (consumer-stamped).
    pub event_seq: i64,
    /// "mark" or "fill".
    pub event_kind: &'static str,
    /// Underlying symbol ("NIFTY" / "BANKNIFTY" / a stock / "unresolved").
    pub underlying: String,
    /// ISO expiry date, or "n/a" when identity is unresolved.
    pub expiry: String,
    /// Strike in paise (0 when unresolved).
    pub strike_paise: i64,
    /// "CE" / "PE" / "n/a".
    pub option_type: &'static str,
    /// Signed net position in lots.
    pub net_lots: i32,
    /// Contract lot size.
    pub lot_size: u32,
    /// Average entry price (rupees).
    pub avg_entry_price: f64,
    /// Latest mark price (rupees).
    pub mark_price: f64,
    /// Realized P&L (rupees).
    pub realized_pnl: f64,
    /// Unrealized P&L at the mark (rupees).
    pub unrealized_pnl: f64,
    /// Fees and profit after fees; `None` when charges are off or unknown.
    pub charges: Option<LegChargeColumns>,
}

/// Lazy ILP writer with pending-count tracking + poisoned-buffer discard.
pub struct OrderLegPnlWriter {
    sender: Option<Sender>,
    buffer: Buffer,
    pending: usize,
    /// Buffer length after the last whole row (audit PR42b).
    committed_len: usize,
    /// Disk tier for a failed flush (audit PR42b); `None` in `for_test`.
    spill: Option<AuditSpill>,
}

impl OrderLegPnlWriter {
    // TEST-EXEMPT: needs a reachable ILP endpoint to construct a real sender;
    // the sender-less path is covered via `for_test`.
    /// Build the writer; a failed sender build degrades to buffer-only.
    #[must_use]
    pub fn new(config: &QuestDbConfig) -> Self {
        // Seed the discard series at zero BEFORE the first row can be dropped.
        //
        // Two readers depend on this. The local exporter shows an ABSENT series
        // for a counter never incremented, and an absent series reads as "no
        // data" -- which a reader takes for health, when it may mean the first
        // discard is the only sample there will ever be. And if this name is
        // ever EMF-selected, the CloudWatch agent computes counters as deltas
        // and DROPS the first sample of a series it has never seen, so the one
        // episode that matters would publish nothing at all. Seeding here makes
        // the harmless zero that baseline. Same discipline as
        // `OrderAuditWriter::new` and `SpillDropCounters::new`; the counter is
        // BARE at its only emit site in `discard_pending`, so this creates the
        // identical series rather than a phantom sibling.
        metrics::counter!("tv_order_leg_pnl_rows_discarded_total").increment(0);
        // The shipped twin (audit PR42a): this writer's discards also count on
        // the one order-audit chain counter the CloudWatch alarm sums.
        metrics::counter!(
            "tv_order_audit_chain_lost_total",
            "source" => "order_leg_pnl_discarded"
        )
        .increment(0);
        let conf = order_leg_pnl_ilp_http_conf(&config.host, config.http_port);
        match Sender::from_conf(&conf) {
            Ok(sender) => {
                let buffer = sender.new_buffer();
                Self {
                    sender: Some(sender),
                    buffer,
                    pending: 0,
                    committed_len: 0,
                    spill: Some(AuditSpill::for_table(SPILL_TABLE)),
                }
            }
            Err(err) => {
                warn!(
                    error = %err,
                    "order_leg_pnl: ILP sender build failed — rows go to the disk spill at flush \
                     and are replayed later; they are discarded only if the spill refuses them"
                );
                Self {
                    sender: None,
                    buffer: Buffer::new(ProtocolVersion::V1),
                    pending: 0,
                    committed_len: 0,
                    spill: Some(AuditSpill::for_table(SPILL_TABLE)),
                }
            }
        }
    }

    /// Sender-less writer for tests.
    #[must_use]
    pub fn for_test() -> Self {
        Self {
            sender: None,
            buffer: Buffer::new(ProtocolVersion::V1),
            pending: 0,
            committed_len: 0,
            spill: None,
        }
    }

    /// Rows appended since the last successful flush/discard.
    #[must_use]
    pub fn pending(&self) -> usize {
        self.pending
    }

    #[cfg(test)]
    fn buffer_utf8(&self) -> String {
        String::from_utf8_lossy(self.buffer.as_bytes()).into_owned()
    }

    /// Append one snapshot row to the ILP buffer.
    pub fn append(&mut self, record: &OrderLegPnlRecord) -> Result<()> {
        let clamp = |value: f64, field: &'static str| -> f64 {
            if value.is_finite() {
                value
            } else {
                metrics::counter!("tv_order_leg_pnl_nonfinite_clamped_total").increment(1);
                warn!(field, "order_leg_pnl: non-finite value clamped to 0.0");
                0.0
            }
        };
        fn symbol_or_na(raw: &str) -> std::borrow::Cow<'_, str> {
            let cleaned = sanitize_ilp_symbol(raw);
            if cleaned.is_empty() {
                std::borrow::Cow::Borrowed("n/a")
            } else {
                cleaned
            }
        }
        self.buffer
            .set_marker()
            .context("order_leg_pnl: set_marker")?;
        let append_res: Result<()> = (|| {
            self.buffer
                .table(ORDER_LEG_PNL_TABLE)
                .context("order_leg_pnl: table")?;
            self.buffer
                .symbol("feed", record.feed)
                .context("order_leg_pnl: feed")?;
            self.buffer
                .symbol("segment", record.segment)
                .context("order_leg_pnl: segment")?;
            self.buffer
                .symbol("event_kind", record.event_kind)
                .context("order_leg_pnl: event_kind")?;
            self.buffer
                .symbol(
                    "underlying",
                    symbol_or_na(record.underlying.as_str()).as_ref(),
                )
                .context("order_leg_pnl: underlying")?;
            self.buffer
                .symbol("expiry", symbol_or_na(&record.expiry).as_ref())
                .context("order_leg_pnl: expiry")?;
            self.buffer
                .symbol("option_type", record.option_type)
                .context("order_leg_pnl: option_type")?;
            self.buffer
                .symbol("mode", "paper")
                .context("order_leg_pnl: mode")?;
            if let Some(charges) = record.charges {
                self.buffer
                    .symbol("charges_status", charges.status)
                    .context("order_leg_pnl: charges_status")?;
            }
            self.buffer
                .column_ts(
                    "trading_date_ist",
                    TimestampNanos::new(ist_midnight_nanos(record.ts_ist_nanos)),
                )
                .context("order_leg_pnl: trading_date_ist")?;
            self.buffer
                .column_i64("security_id", record.security_id)
                .context("order_leg_pnl: security_id")?;
            self.buffer
                .column_i64("event_seq", record.event_seq)
                .context("order_leg_pnl: event_seq")?;
            self.buffer
                .column_i64("strike_paise", record.strike_paise)
                .context("order_leg_pnl: strike_paise")?;
            self.buffer
                .column_i64("net_lots", i64::from(record.net_lots))
                .context("order_leg_pnl: net_lots")?;
            self.buffer
                .column_i64("lot_size", i64::from(record.lot_size))
                .context("order_leg_pnl: lot_size")?;
            self.buffer
                .column_f64(
                    "avg_entry_price",
                    clamp(record.avg_entry_price, "avg_entry_price"),
                )
                .context("order_leg_pnl: avg_entry_price")?;
            self.buffer
                .column_f64("mark_price", clamp(record.mark_price, "mark_price"))
                .context("order_leg_pnl: mark_price")?;
            self.buffer
                .column_f64("realized_pnl", clamp(record.realized_pnl, "realized_pnl"))
                .context("order_leg_pnl: realized_pnl")?;
            self.buffer
                .column_f64(
                    "unrealized_pnl",
                    clamp(record.unrealized_pnl, "unrealized_pnl"),
                )
                .context("order_leg_pnl: unrealized_pnl")?;
            if let Some(charges) = record.charges {
                charges.append_to(&mut self.buffer)?;
            }
            self.buffer
                .at(TimestampNanos::new(record.ts_ist_nanos))
                .context("order_leg_pnl: designated timestamp")?;
            Ok(())
        })();
        if let Err(err) = append_res {
            crate::audit_spill::rewind_ilp_buffer_after_error(
                &mut self.buffer,
                &mut self.pending,
                Some(&mut self.committed_len),
            );
            return Err(err);
        }
        self.pending = self.pending.saturating_add(1);
        self.committed_len = self.buffer.len();
        // COUNTED AT APPEND, NOT AT ACK -- and the name does not say so.
        //
        // This increments when the row enters the BUFFER, before any flush. A
        // failed flush discards the batch, so on a bad day this reads a number
        // of rows the table does not contain. That is not hypothetical: on
        // 2026-08-25 a disk-full session left this at 6 with the table EMPTY,
        // and the operator found out by asking why his order was missing.
        //
        // The truth is derivable and the arithmetic is the point:
        //   acked = <this> - <the *_rows_discarded_total sibling>
        // Every failure path routes through `discard_pending`, which counts
        // what it drops (pinned for every writer in the crate by
        // `ilp_overflow_bound_guard::every_flushing_writer_declares_its_failure_treatment`),
        // so the subtraction always closes.
        //
        // Deliberately NOT moved to the flush-success arm: this counter carries
        // a per-row LABEL that a batch-sized increment at ack time cannot
        // preserve, and re-pointing a live series at a different quantity makes
        // its history incomparable across the change. Recording what it means
        // is the honest fix; a second acked series is an operator decision with
        // its own CloudWatch cost line.
        metrics::counter!("tv_order_leg_pnl_rows_total", "feed" => record.feed).increment(1);
        Ok(())
    }

    /// Flush pending rows. A refused flush goes to the disk tier (audit PR42b)
    /// and reports `Ok`; only when the disk tier also refuses are the rows
    /// discarded (poisoned-buffer defense, counted).
    pub fn flush(&mut self) -> Result<()> {
        if self.pending == 0 {
            return Ok(());
        }
        let wm = crate::wal_applied_watermark::applied_watermark();
        let pre_episode = wm.suspect_episode_count();
        let rows = self.pending;
        let len = self.committed_len.min(self.buffer.len());
        let saved_bytes = self
            .buffer
            .as_bytes()
            .get(..len)
            .unwrap_or_default()
            .to_vec();
        let flushed = if wm.is_sink_suspect() {
            None
        } else {
            self.sender
                .as_mut()
                .map(|sender| sender.flush(&mut self.buffer))
        };
        match flushed {
            Some(Ok(())) => match crate::audit_spill::confirm_or_rescue_post_flush(
                self.spill.as_ref(),
                pre_episode,
                &saved_bytes,
                rows,
            ) {
                Ok(_) => {
                    self.pending = 0;
                    self.committed_len = 0;
                    Ok(())
                }
                Err(()) => {
                    let dropped = self.discard_pending();
                    anyhow::bail!(
                        "order_leg_pnl: QuestDB WAL turned suspect mid-flush and the disk tier refused the batch — {dropped} row(s) discarded"
                    );
                }
            },
            Some(Err(err)) => match self.spill_or_discard() {
                Ok(_spilled) => Ok(()),
                Err(dropped) => Err(anyhow::Error::new(err).context(format!(
                    "order_leg_pnl: ILP flush rejected and the disk tier refused the batch — {dropped} row(s) discarded (poisoned-buffer defense)"
                ))),
            },
            None => match self.spill_or_discard() {
                Ok(_spilled) => Ok(()),
                Err(dropped) => {
                    anyhow::bail!("order_leg_pnl: no ILP sender and the disk tier refused the batch — {dropped} row(s) discarded")
                }
            },
        }
    }

    /// Drop buffered rows (counted); returns how many were discarded.
    pub fn discard_pending(&mut self) -> usize {
        let dropped = self.pending;
        if dropped > 0 {
            metrics::counter!("tv_order_leg_pnl_rows_discarded_total").increment(dropped as u64);
            metrics::counter!(
                "tv_order_audit_chain_lost_total",
                "source" => "order_leg_pnl_discarded"
            )
            .increment(dropped as u64);
        }
        self.buffer.clear();
        self.pending = 0;
        self.committed_len = 0;
        dropped
    }

    /// Writes the pending rows to the disk tier (audit PR42b) and returns how
    /// many were spilled, or discards them (counted) and returns `Err` with
    /// how many were dropped when there is no spill target or it refused.
    ///
    /// Only the bytes of whole rows are written: `committed_len` is the buffer
    /// length after the last fully appended row, so a row whose append failed
    /// half-way never reaches the disk tier.
    fn spill_or_discard(&mut self) -> std::result::Result<usize, usize> {
        let rows = self.pending;
        let len = self.committed_len.min(self.buffer.len());
        let bytes = self.buffer.as_bytes().get(..len).unwrap_or_default();
        if spill_failed_batch(self.spill.as_ref(), bytes, rows) {
            self.buffer.clear();
            self.pending = 0;
            self.committed_len = 0;
            return Ok(rows);
        }
        Err(self.discard_pending())
    }

    /// Points this writer's disk tier at `dir` (tests).
    #[cfg(test)]
    pub(crate) fn with_spill_dir(mut self, dir: std::path::PathBuf) -> Self {
        self.spill = Some(AuditSpill::in_dir(SPILL_TABLE, dir));
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_record() -> OrderLegPnlRecord {
        OrderLegPnlRecord {
            ts_ist_nanos: 1_770_000_900_000_000_000,
            feed: "dhan",
            security_id: 12_345,
            segment: "NSE_FNO",
            event_seq: 7,
            event_kind: "mark",
            underlying: "NIFTY".to_string(),
            expiry: "2026-07-30".to_string(),
            strike_paise: 2_450_000,
            option_type: "CE",
            net_lots: -2,
            lot_size: 75,
            avg_entry_price: 123.45,
            mark_price: 120.10,
            realized_pnl: 0.0,
            unrealized_pnl: 502.5,
            charges: None,
        }
    }

    /// Feature item 31: known fees are written, unknown ones leave the column
    /// out (NULL), and a row without fees is what it always was.
    #[test]
    fn test_order_leg_pnl_charge_columns_known_and_unknown() {
        let line = |charges| {
            let mut writer = OrderLegPnlWriter::for_test();
            let record = OrderLegPnlRecord {
                charges,
                ..sample_record()
            };
            writer.append(&record).expect("append succeeds");
            writer.buffer_utf8()
        };
        let priced = line(Some(LegChargeColumns {
            status: "priced",
            fill: Some(LegFillCharge {
                total_paise: 6_266,
                brokerage_paise: 4_000,
                exchange_fee_paise: 462,
                sebi_fee_paise: 1,
                stt_paise: 1_000,
                stamp_paise: 0,
                gst_paise: 803,
                rate_version: 2_026_040_101,
            }),
            day_paise: Some(6_266),
            exit_estimate_paise: Some(0),
            net_pnl: Some(-62.66),
        }));
        for token in [
            "charges_status=priced",
            "charges_paise=6266i",
            "brokerage_paise=4000i",
            "exchange_fee_paise=462i",
            "sebi_fee_paise=1i",
            "stt_paise=1000i",
            "stamp_paise=0i",
            "gst_paise=803i",
            "charges_rate_version=2026040101i",
            "charges_day_paise=6266i",
            "exit_charges_est_paise=0i",
            "net_pnl=",
        ] {
            assert!(priced.contains(token), "missing {token} in {priced}");
        }
        let unknown = line(Some(LegChargeColumns {
            status: "no_rate",
            fill: None,
            day_paise: None,
            exit_estimate_paise: None,
            net_pnl: Some(f64::NAN),
        }));
        assert!(unknown.contains("charges_status=no_rate"));
        assert!(!unknown.contains("_paise=0") && !unknown.contains("net_pnl"));
        assert!(!unknown.contains("charges_paise"));
        assert!(!line(None).contains("charges"));
    }

    #[test]
    fn test_order_leg_pnl_ddl_idempotent() {
        let create = order_leg_pnl_create_ddl();
        assert!(create.starts_with("CREATE TABLE IF NOT EXISTS order_leg_pnl"));
        assert!(create.contains("timestamp(ts) PARTITION BY DAY"));
        assert!(create.contains(&format!("DEDUP UPSERT KEYS({DEDUP_KEY_ORDER_LEG_PNL})")));
        for (name, _ty) in ORDER_LEG_PNL_COLUMNS {
            assert!(create.contains(name), "create DDL missing column {name}");
        }
        let alters = order_leg_pnl_alter_ddls();
        assert_eq!(alters.len(), ORDER_LEG_PNL_COLUMNS.len() + 1);
        for (ddl, (name, ty)) in alters.iter().zip(ORDER_LEG_PNL_COLUMNS) {
            assert!(ddl.contains("ADD COLUMN IF NOT EXISTS"));
            assert!(ddl.contains(name));
            assert!(ddl.contains(ty));
        }
        assert!(
            alters
                .last()
                .expect("alter list non-empty")
                .contains("DEDUP ENABLE UPSERT KEYS")
        );
    }

    #[test]
    fn test_order_leg_pnl_dedup_key_has_feed_and_segment() {
        assert_eq!(
            DEDUP_KEY_ORDER_LEG_PNL,
            "ts, trading_date_ist, feed, security_id, segment, event_seq"
        );
        assert!(DEDUP_KEY_ORDER_LEG_PNL.starts_with("ts,"));
        assert!(DEDUP_KEY_ORDER_LEG_PNL.contains("feed"));
        assert!(DEDUP_KEY_ORDER_LEG_PNL.contains("security_id"));
        assert!(DEDUP_KEY_ORDER_LEG_PNL.contains("segment"));
    }

    #[test]
    fn test_order_leg_pnl_flush_failure_discards() {
        let mut writer = OrderLegPnlWriter::for_test();
        writer.append(&sample_record()).expect("append succeeds");
        assert_eq!(writer.pending(), 1);
        let err = writer.flush().expect_err("sender-less flush fails");
        assert!(format!("{err:#}").contains("discarded"));
        assert_eq!(writer.pending(), 0);
        writer.flush().expect("empty flush is Ok");
    }

    #[test]
    fn test_order_leg_pnl_nonfinite_clamp() {
        let mut writer = OrderLegPnlWriter::for_test();
        let mut record = sample_record();
        record.mark_price = f64::NAN;
        record.unrealized_pnl = f64::INFINITY;
        record.avg_entry_price = f64::NEG_INFINITY;
        writer.append(&record).expect("append clamps, never fails");
        let buf = writer.buffer_utf8();
        assert!(!buf.contains("NaN"));
        assert!(!buf.contains("Infinity"));
        assert!(buf.contains("mark_price"));
        assert!(buf.contains("realized_pnl"));
    }

    #[test]
    fn test_order_leg_pnl_append_symbols_and_columns() {
        let mut writer = OrderLegPnlWriter::for_test();
        writer.append(&sample_record()).expect("append succeeds");
        let buf = writer.buffer_utf8();
        assert!(buf.starts_with(ORDER_LEG_PNL_TABLE));
        for token in [
            "feed=dhan",
            "segment=NSE_FNO",
            "event_kind=mark",
            "underlying=NIFTY",
            "option_type=CE",
            "mode=paper",
            "security_id=",
            "event_seq=",
            "strike_paise=",
            "net_lots=",
            "lot_size=",
            "trading_date_ist=",
        ] {
            assert!(buf.contains(token), "ILP buffer missing token {token}");
        }
    }

    #[test]
    fn test_order_leg_pnl_ilp_conf_targets_http_port() {
        let conf = order_leg_pnl_ilp_http_conf("tv-questdb", 9000);
        assert_eq!(
            conf,
            "http::addr=tv-questdb:9000;protocol_version=1;retry_timeout=0;request_timeout=5000;"
        );
        assert!(!conf.contains("9009"));
    }

    #[test]
    fn test_order_leg_pnl_ist_midnight_floors() {
        assert_eq!(ist_midnight_nanos(0), 0);
        assert_eq!(ist_midnight_nanos(NANOS_PER_DAY - 1), 0);
        assert_eq!(ist_midnight_nanos(NANOS_PER_DAY), NANOS_PER_DAY);
        let ts = sample_record().ts_ist_nanos;
        let floored = ist_midnight_nanos(ts);
        assert_eq!(floored % NANOS_PER_DAY, 0);
        assert!(ts - floored < NANOS_PER_DAY);
    }

    // Audit PR42b: a failed flush goes to the disk tier, not the bin.

    #[test]
    fn test_order_leg_pnl_failed_flush_spills_and_reports_ok() {
        let dir = crate::audit_spill::test_support::TestDir::new();
        let mut w = OrderLegPnlWriter::for_test().with_spill_dir(dir.path().to_path_buf());
        w.append(&sample_record()).expect("append");
        let expected = w.buffer.as_bytes().to_vec();
        w.flush().expect("a spilled batch is not an error");
        assert_eq!(w.pending(), 0);
        let files = crate::tick_spill_replay::list_spill_files(dir.path());
        assert_eq!(files.len(), 1);
        assert_eq!(std::fs::read(&files[0]).expect("read"), expected);
    }

    #[test]
    fn test_order_leg_pnl_refused_spill_still_discards_and_errors() {
        let dir = crate::audit_spill::test_support::TestDir::new();
        let blocker = dir.path().join("not-a-dir");
        std::fs::write(&blocker, b"x").expect("write");
        let mut w = OrderLegPnlWriter::for_test().with_spill_dir(blocker);
        w.append(&sample_record()).expect("append");
        let err = w.flush().expect_err("a refused spill is a loss");
        assert!(err.to_string().contains("discarded"));
        assert_eq!(w.pending(), 0);
    }

    #[test]
    fn test_order_leg_pnl_writer_new_spills_to_the_production_dir() {
        let cfg = QuestDbConfig {
            host: "127.0.0.1".to_string(),
            http_port: 1,
            pg_port: 1,
            ilp_port: 1,
        };
        let w = OrderLegPnlWriter::new(&cfg);
        assert_eq!(
            w.spill.as_ref().map(|s| s.dir().to_path_buf()),
            Some(std::path::PathBuf::from("data/spill/audit/order_leg_pnl"))
        );
        assert!(OrderLegPnlWriter::for_test().spill.is_none());
    }
}
