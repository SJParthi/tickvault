//! Order records off the box, every evening (24 Dec 2026).
//!
//! The order tables stay in QuestDB for 90 days before the retention sweep
//! copies them to S3, and the daily Brutex export covers market data only.
//! Until that sweep the only copy of what was ordered and filled sat on one
//! disk. This module copies each day's rows of [`ORDER_RECORD_TABLES`] to
//! `order-records/<day>/` in the cold bucket the same evening, and writes a
//! seal (`seal-<n>.json`) naming every file with its row count and SHA-256.
//! It also keeps an off-box copy of the paper book's safety file
//! ([`OrderRecords::backup_state`]). The restore drill that reads the files
//! back is in [`super::order_records_drill`].
//!
//! ## What it never does
//!
//! * Never deletes or overwrites: every file name carries the SHA-256 of its
//!   bytes, every write is a conditional create, and a changed day gets the
//!   next seal number. The highest number is the day's current record; the
//!   older ones stay.
//! * Never drops or changes a row in QuestDB.
//! * Never replaces a fuller record with a thinner one. When QuestDB holds
//!   FEWER rows of a table than the day's seal (a new or wiped disk), nothing
//!   is written and [`SealOutcome::Shrunk`] says so: that is the moment the
//!   sealed copy is needed, not the moment to replace it.
//!
//! ## Honest limits
//!
//! * A day is sealed only while the box is up after 16:02 IST. Rows of the
//!   session in progress exist on the one disk until then.
//! * A row changed later with the same row count is caught only while the day
//!   is inside the caller's look-back (each look exports the day again and
//!   compares SHA-256).
//! * A table QuestDB does not report at all is listed under `no_table`, apart
//!   from `no_rows`: nothing is known about its rows of that day. It does not
//!   hold the seal back, because a table whose feature never ran is not there.
//! * A row QuestDB refused for good is in no table. The files holding such rows
//!   (`<spill>/<table>/quarantine/`) are copied as they are to
//!   `order-records/<day>/quarantine/` and listed under `quarantined`, and that
//!   seal is never `complete` (2026-12-24 audit). The day of such a file is the
//!   IST day its name says it was spilled on; a file with another name is not
//!   copied.
//! * Trade diary rows not sent yet wait in `data/state/trade-diary.json`, not
//!   in an audit spill folder, so a seal can read complete while they wait. The
//!   next look inside the caller's look-back picks them up.
//! * "No order that day" is proven by the day's candles, not by their start: a
//!   disk replaced in the middle of a session, with no order after it, seals
//!   the day without the morning's orders.
//! * There is no S3 object lock: an account administrator can still delete.
//!
//! ## Cost
//!
//! Cold path, after the close, on its own task. O(rows of the day) per order
//! table (tens to thousands), 24 small `/exp` requests per table and day, one
//! list, one HeadObject and at most one PutObject per file. Nothing here runs
//! per tick or per order.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use tracing::{error, info};

use tickvault_common::config::{PartitionRetentionConfig, QuestDbConfig};
use tickvault_common::error_code::ErrorCode;
use tickvault_common::sanitize::capture_rest_error_body;

use super::daily_export::partitions_of_day;
use super::sliced_export::ExportBusyBackoff;
use super::{
    ArchiveOutcome, PARTITION_ARCHIVE_AUDIT_TABLE, PartitionArchiveAuditRow, PartitionArchiver,
    WalApplyVerdict, now_ist_nanos, partition_archive_audit_create_ddl,
    partition_archive_audit_self_heal_ddl, partition_range_bounds, remove_temp_file,
    wal_apply_verdict,
};
use crate::off_worker::off_worker;
use crate::s3_cold::{base64_encode, hex_encode};

/// The order tables sealed every day, each with its DEDUP key (the order its
/// rows are written in, unique per row). `every_order_table_is_sealed` fails
/// the build when a new order, trade, position or P&L table is not decided on.
pub const ORDER_RECORD_TABLES: [(&str, &str); 7] = [
    (
        crate::order_audit_persistence::ORDER_AUDIT_TABLE,
        crate::order_audit_persistence::DEDUP_KEY_ORDER_AUDIT,
    ),
    (
        crate::pnl_audit_persistence::PNL_AUDIT_TABLE,
        crate::pnl_audit_persistence::DEDUP_KEY_PNL_AUDIT,
    ),
    (
        crate::order_leg_pnl_persistence::ORDER_LEG_PNL_TABLE,
        crate::order_leg_pnl_persistence::DEDUP_KEY_ORDER_LEG_PNL,
    ),
    (
        crate::order_update_events_persistence::ORDER_UPDATE_EVENTS_TABLE,
        crate::order_update_events_persistence::DEDUP_KEY_ORDER_UPDATE_EVENTS,
    ),
    (
        crate::position_update_events_persistence::POSITION_UPDATE_EVENTS_TABLE,
        crate::position_update_events_persistence::DEDUP_KEY_POSITION_UPDATE_EVENTS,
    ),
    (
        crate::live_order_events_persistence::LIVE_ORDER_EVENTS_TABLE,
        crate::live_order_events_persistence::DEDUP_KEY_LIVE_ORDER_EVENTS,
    ),
    (
        crate::strategy_diary_persistence::STRATEGY_TRADES_TABLE,
        crate::strategy_diary_persistence::DEDUP_KEY_STRATEGY_TRADES,
    ),
];

/// The cold-bucket folder the daily order records live under.
pub const ORDER_RECORDS_PREFIX: &str = "order-records";

/// The cold-bucket folder the copies of the paper book's safety file live
/// under, one sub-folder per IST day.
pub const STATE_BACKUP_PREFIX: &str = "state-backup/trading-safety";

/// This module's own scratch folder. Never the archiver's, which the archiver
/// empties at the start of each of its passes.
pub const ORDER_RECORDS_TEMP_DIR: &str = "data/tmp/order-records";

/// A table with rows on every session day this database was running: its
/// partition of the day shows an empty order day was really watched.
const PROOF_OF_DAY: &str = "candles_1m";

/// Longest wait for the audit table to be ready before one record, seconds.
const AUDIT_READY_SECS: u64 = 15;

/// After one export waited in vain for a free QuestDB export slot, this
/// copier's next exports fail at once for this long, seconds. Shorter than the
/// caller's wait between two tries of a day, so every try waits for a slot
/// again instead of failing on the last one's verdict.
pub const BUSY_HOLD_SECS: u64 = 240;

/// Seal format version.
const SEAL_SCHEMA_VERSION: u32 = 1;

/// Largest seal this module reads back.
const MAX_SEAL_BYTES: u64 = 4 * 1024 * 1024;

/// One table's file in a day's seal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SealedTable {
    pub table: String,
    /// The order of the rows in the file.
    pub order_by: String,
    pub key: String,
    pub rows: u64,
    pub gzip_bytes: u64,
    pub sha256_hex: String,
}

/// One audit spill file with rows QuestDB refused for good, copied as it is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuarantinedFile {
    pub table: String,
    pub key: String,
    pub bytes: u64,
    pub sha256_hex: String,
}

/// `order-records/<day>/seal-<n>.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaySeal {
    pub schema_version: u32,
    pub day: String,
    pub sealed_at_ist: String,
    /// `false` when rows of the day may still be waiting on disk (`pending`)
    /// or are only in the refused files (`quarantined`).
    pub complete: bool,
    pub pending: Vec<String>,
    pub tables: Vec<SealedTable>,
    /// Tables with no row that day.
    pub no_rows: Vec<String>,
    /// Tables QuestDB did not report at all.
    #[serde(default)]
    pub no_table: Vec<String>,
    /// Files of rows QuestDB refused for good: `tables` does not hold them.
    #[serde(default)]
    pub quarantined: Vec<QuarantinedFile>,
}

/// How one [`OrderRecords::seal_day`] call ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SealOutcome {
    /// A new seal was written. `complete` is `false` when rows may still be
    /// waiting on disk, so another try can help; refused rows never land, so
    /// they make only the seal itself incomplete ([`DaySeal::quarantined`]).
    Sealed {
        key: String,
        rows: u64,
        complete: bool,
    },
    /// The day's current seal already names exactly these files. `complete`
    /// is `false` when rows may still be waiting on disk now.
    Unchanged { complete: bool },
    /// No order table holds a row of this day, and it was no session day.
    NothingToSeal,
    /// QuestDB holds fewer rows than the sealed copy; nothing was written.
    Shrunk {
        table: String,
        sealed_rows: u64,
        rows_now: u64,
    },
    /// The caller's window closed; try again later.
    Stopped,
}

/// Whether a [`OrderRecords::seal_day`] error only says that QuestDB's export
/// slots stayed taken (429) for as long as the export may wait: nothing is
/// wrong with the day. O(causes).
#[must_use]
pub fn exports_were_full(err: &anyhow::Error) -> bool {
    err.chain()
        .any(|cause| cause.to_string().starts_with("/exp export returned 429"))
}

/// The copier's wait for a free export slot: the archiver's, with the shorter
/// [`BUSY_HOLD_SECS`].
const fn busy_backoff() -> ExportBusyBackoff {
    let mut backoff = ExportBusyBackoff::PRODUCTION;
    backoff.hold_after_give_up = Duration::from_secs(BUSY_HOLD_SECS);
    backoff
}

/// `YYYY-MM-DD`.
fn day_text(day: NaiveDate) -> String {
    day.format("%Y-%m-%d").to_string()
}

/// `HHMMSS` of an IST second of day (`240000` for the day's end). Pure.
fn clock_text(secs_of_day: u32) -> String {
    format!(
        "{:02}{:02}{:02}",
        secs_of_day / 3_600,
        secs_of_day / 60 % 60,
        secs_of_day % 60
    )
}

/// `order-records/<day>/`. Pure.
fn day_prefix(day: NaiveDate) -> String {
    format!("{ORDER_RECORDS_PREFIX}/{}/", day_text(day))
}

/// The key of one table's file: content-addressed, so the same rows always
/// give the same key and different rows never meet at one. Pure.
fn records_key(day: NaiveDate, table: &str, sha256_hex: &str) -> String {
    format!("{}{table}.sha-{sha256_hex}.csv.gz", day_prefix(day))
}

/// The key of a day's `n`-th seal. Pure.
fn seal_key(day: NaiveDate, n: u32) -> String {
    format!("{}seal-{n}.json", day_prefix(day))
}

/// `n` of a `seal-<n>.json` file name. Pure.
fn seal_number(name: &str) -> Option<u32> {
    name.strip_prefix("seal-")?
        .strip_suffix(".json")?
        .parse()
        .ok()
}

/// The highest seal number of `day` in a key listing. O(keys).
fn latest_seal_number(keys: &[(String, u64)], day: NaiveDate) -> Option<u32> {
    let prefix = day_prefix(day);
    keys.iter()
        .filter_map(|(key, _)| seal_number(key.strip_prefix(prefix.as_str())?))
        .max()
}

/// Every day with at least one seal in a listing of the whole folder, oldest
/// first, once each. O(keys log keys).
fn days_with_a_seal(keys: &[(String, u64)]) -> Vec<NaiveDate> {
    let mut days: Vec<NaiveDate> = keys
        .iter()
        .filter_map(|(key, _)| {
            let rest = key.strip_prefix(ORDER_RECORDS_PREFIX)?.strip_prefix('/')?;
            let (day, name) = rest.split_once('/')?;
            seal_number(name)?;
            NaiveDate::parse_from_str(day, "%Y-%m-%d").ok()
        })
        .collect();
    days.sort_unstable();
    days.dedup();
    days
}

/// The sealed row count of `table` when QuestDB now holds fewer. Pure.
fn shrunk_from(prev: Option<&DaySeal>, table: &str, rows_now: u64) -> Option<u64> {
    let sealed = prev?.tables.iter().find(|t| t.table == table)?.rows;
    (sealed > rows_now).then_some(sealed)
}

/// Whether `now` says something the current seal does not: other files, or
/// the same files with nothing pending any more. Pure, O(tables).
fn needs_new_seal(prev: Option<&DaySeal>, now: &DaySeal) -> bool {
    prev.is_none_or(|p| {
        p.tables != now.tables
            || p.quarantined != now.quarantined
            || (now.complete && !p.complete)
            || (now.pending.is_empty() && !p.pending.is_empty())
    })
}

/// The IST day an audit spill file was written on, from the unix nanoseconds
/// its name starts with. Pure.
fn spilled_on(name: &str) -> Option<NaiveDate> {
    let nanos: i64 = name.split('-').next()?.parse().ok()?;
    let at = chrono::DateTime::from_timestamp(nanos.div_euclid(1_000_000_000), 0)?;
    let ist = at.with_timezone(&tickvault_common::trading_calendar::ist_offset());
    Some(ist.date_naive())
}

/// The files of `table` that QuestDB refused for good and that were spilled on
/// `day`, sorted, whole files and `.rejected-lines` alike. A folder that does
/// not exist holds none. Blocking, O(files log files).
fn quarantined_on(base: &Path, table: &str, day: NaiveDate) -> std::io::Result<Vec<PathBuf>> {
    let entries = match std::fs::read_dir(base.join(table).join("quarantine")) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry?;
        let of_day = entry.file_name().to_str().and_then(spilled_on) == Some(day);
        if of_day && entry.file_type()?.is_file() {
            files.push(entry.path());
        }
    }
    files.sort_unstable();
    Ok(files)
}

/// Whether a failed flush of `table` left rows in its audit spill folder that
/// the drain has not written to QuestDB yet. A folder that cannot be listed
/// reads as waiting (never a silent "complete"); one that does not exist holds
/// nothing. Quarantined rows sit in a sub-folder and are not waiting: no retry
/// lands them, and [`quarantined_on`] copies them.
/// Blocking, O(files).
fn audit_spill_waiting(base: &Path, table: &str) -> bool {
    match std::fs::read_dir(base.join(table)) {
        Ok(entries) => entries
            .flatten()
            .any(|e| e.file_type().is_ok_and(|t| t.is_file())),
        Err(err) => err.kind() != std::io::ErrorKind::NotFound,
    }
}

/// SHA-256 of `body` as `(hex, base64)`.
fn sha256_pair(body: &[u8]) -> (String, String) {
    use sha2::Digest as _;
    let digest: [u8; 32] = sha2::Sha256::digest(body).into();
    (hex_encode(&digest), base64_encode(&digest))
}

/// What became of one table's copy.
enum TableCopy {
    Placed(SealedTable),
    Shrunk { sealed_rows: u64, rows_now: u64 },
}

/// The daily order-record copy, on its own [`PartitionArchiver`] (its own
/// scratch folder and clients). It uses only the archiver's ordered export,
/// recount, HeadObject, create-only upload and audit steps.
pub struct OrderRecords {
    pub(super) archiver: PartitionArchiver,
    /// Where failed audit flushes wait (`crate::audit_spill::AUDIT_SPILL_BASE`).
    pub(super) spill_base: PathBuf,
    /// Whether QuestDB accepted every `partition_archive_audit` statement in
    /// this process. No row is sent before that: a row written to a missing
    /// table would make QuestDB create one with no DEDUP key, and a new box
    /// copies the paper book seconds after boot, before any archive pass.
    audit_table_ready: bool,
}

impl OrderRecords {
    /// Builds the copier; `Ok(None)` when no cold bucket resolves (a dev box).
    ///
    /// # Errors
    /// HTTP-client build failure.
    // TEST-EXEMPT: builds live AWS/HTTP clients; the steps are covered by order_records_stub_tests through from_archiver
    pub async fn new(
        questdb: &QuestDbConfig,
        cfg: &PartitionRetentionConfig,
    ) -> Result<Option<Self>> {
        let Some(mut archiver) = PartitionArchiver::new(questdb, cfg).await? else {
            return Ok(None);
        };
        archiver.temp_dir = PathBuf::from(ORDER_RECORDS_TEMP_DIR);
        archiver.export_busy_backoff = busy_backoff();
        Ok(Some(Self {
            archiver,
            spill_base: PathBuf::from(crate::audit_spill::AUDIT_SPILL_BASE),
            audit_table_ready: false,
        }))
    }

    /// Test constructor around a stub-backed archiver.
    #[cfg(test)]
    pub(crate) fn from_archiver(archiver: PartitionArchiver, spill_base: PathBuf) -> Self {
        Self {
            archiver,
            spill_base,
            audit_table_ready: false,
        }
    }

    /// A scratch file name no other call of this process uses.
    pub(super) fn temp_path(&self, stem: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        self.archiver.temp_dir.join(format!(
            "{stem}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ))
    }

    /// One small object, whole, at most `cap` bytes.
    pub(super) async fn get_bytes(&self, key: &str, cap: u64) -> Result<Vec<u8>> {
        let path = self.temp_path("get");
        self.archiver
            .cold
            .get_to_path_capped(key, &path, cap)
            .await?;
        let body = off_worker(|| read_regular_file_capped(&path, cap));
        remove_temp_file(&path);
        body.with_context(|| format!("read the downloaded {key}"))
    }

    /// Whether `key` holds exactly these bytes. Different bytes are an error:
    /// nothing is ever written over them.
    async fn holds(&self, key: &str, len: u64, sha256_b64: &str) -> Result<bool> {
        match self.archiver.cold.head(key).await? {
            None => Ok(false),
            Some(meta)
                if meta.len == len && meta.checksum_sha256_b64.as_deref() == Some(sha256_b64) =>
            {
                Ok(true)
            }
            Some(_) => anyhow::bail!("{key} already holds different bytes; it is not touched"),
        }
    }

    /// Creates `key` from a small body and reads its stored checksum back.
    async fn put_small(&self, key: &str, body: Vec<u8>, sha256_b64: &str) -> Result<()> {
        let len = u64::try_from(body.len()).unwrap_or(u64::MAX);
        if self.holds(key, len, sha256_b64).await? {
            return Ok(());
        }
        self.archiver
            .cold
            .put_if_absent_bytes(key, body, sha256_b64, &[])
            .await?;
        anyhow::ensure!(
            self.holds(key, len, sha256_b64).await?,
            "{key} is not there after its upload"
        );
        Ok(())
    }

    /// Creates and keys `partition_archive_audit` once; every statement must
    /// be accepted, else the next call asks again.
    async fn ensure_audit(&mut self) -> Result<()> {
        if self.audit_table_ready {
            return Ok(());
        }
        let mut statements = vec![partition_archive_audit_create_ddl()];
        statements.extend(partition_archive_audit_self_heal_ddl());
        for sql in statements {
            self.exec(&sql).await?;
        }
        self.audit_table_ready = true;
        Ok(())
    }

    /// Writes audit rows to `partition_archive_audit` and waits for the ACK.
    /// Best effort: the seal and the files in S3 are the record.
    pub(super) async fn record(&mut self, rows: &[PartitionArchiveAuditRow]) {
        if rows.is_empty() {
            return;
        }
        // Bounded: a hung QuestDB must not make a copy that is already in S3
        // look like a failed one to a caller with a time limit.
        let ready =
            tokio::time::timeout(Duration::from_secs(AUDIT_READY_SECS), self.ensure_audit())
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("QuestDB did not answer in time")));
        if let Err(err) = ready {
            error!(
                code = ErrorCode::StorageGap04S3ArchiveFailed.code_str(),
                source = "order_records_audit",
                error = %format!("{err:#}"),
                "order records: the audit table is not ready, so its rows were not saved \
                 (the S3 files are the record)"
            );
            return;
        }
        let mut written = Ok(());
        for row in rows {
            written = self.archiver.audit.append_row(row);
            if written.is_err() {
                break;
            }
        }
        if let Err(err) = written.and_then(|()| self.archiver.audit.flush()) {
            self.archiver.audit.discard_pending();
            error!(
                code = ErrorCode::StorageGap04S3ArchiveFailed.code_str(),
                source = "order_records_audit",
                error = %format!("{err:#}"),
                "order records: the audit rows were not saved (the S3 files are the record)"
            );
        }
    }

    /// The day's current seal and its number.
    pub(super) async fn latest_seal(&self, day: NaiveDate) -> Result<Option<(u32, DaySeal)>> {
        let keys = self.archiver.cold.list_keys(&day_prefix(day)).await?;
        let Some(n) = latest_seal_number(&keys, day) else {
            return Ok(None);
        };
        let key = seal_key(day, n);
        let body = self.get_bytes(&key, MAX_SEAL_BYTES).await?;
        let seal: DaySeal =
            serde_json::from_slice(&body).with_context(|| format!("{key} is unreadable"))?;
        anyhow::ensure!(
            seal.day == day_text(day),
            "{key} names another day ({})",
            seal.day
        );
        Ok(Some((n, seal)))
    }

    /// Every day that has a seal, oldest first. One listing, O(keys).
    ///
    /// # Errors
    /// The listing failed.
    pub async fn sealed_days(&self) -> Result<Vec<NaiveDate>> {
        let keys = self
            .archiver
            .cold
            .list_keys(&format!("{ORDER_RECORDS_PREFIX}/"))
            .await?;
        Ok(days_with_a_seal(&keys))
    }

    /// Copies `day`'s rows of every order table and seals the day. Safe to
    /// repeat: unchanged rows upload nothing and write no seal. `must_seal`
    /// is `true` on a day with a session: a session day with no order at all
    /// is sealed as "no rows", so a missing seal always means a missed copy.
    ///
    /// # Errors
    /// A table's WAL is not applied, an export or recount failed or
    /// disagreed, S3 could not be asked or written, or a session day has no
    /// order row in a database that may be newer than the day. No seal is
    /// written.
    pub async fn seal_day(
        &mut self,
        day: NaiveDate,
        must_seal: bool,
        keep_going: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<SealOutcome> {
        let current = self.latest_seal(day).await?;
        let prev = current.as_ref().map(|(_, seal)| seal);
        let mut now = DaySeal {
            schema_version: SEAL_SCHEMA_VERSION,
            day: day_text(day),
            sealed_at_ist: String::new(),
            complete: true,
            pending: Vec::new(),
            tables: Vec::new(),
            no_rows: Vec::new(),
            no_table: Vec::new(),
            // Kept from seal to seal: refused rows stay refused, and a new
            // disk no longer has the folder they came from.
            quarantined: prev.map_or_else(Vec::new, |p| p.quarantined.clone()),
        };
        for (table, order_by) in ORDER_RECORD_TABLES {
            if !keep_going() {
                return Ok(SealOutcome::Stopped);
            }
            if off_worker(|| audit_spill_waiting(&self.spill_base, table)) {
                now.pending.push(format!("spill_waiting:{table}"));
            }
            // Also read after the spill folder: a file leaves that one only
            // once its rows landed or its refused rows are set aside.
            match off_worker(|| quarantined_on(&self.spill_base, table, day)) {
                Ok(files) => {
                    for path in files {
                        let copied = self.copy_quarantined(day, table, &path).await?;
                        if !now.quarantined.contains(&copied) {
                            now.quarantined.push(copied);
                        }
                    }
                }
                Err(_) => now.pending.push(format!("quarantine_unreadable:{table}")),
            }
            // Read after the spill folder: a file the drain has just posted is
            // gone from the folder, and its rows then show here as not applied.
            let wal = self
                .archiver
                .fetch_wal_tables()
                .await
                .context("wal_tables() unreadable")?;
            let verdict = wal_apply_verdict(&wal, table);
            let no_table = verdict == WalApplyVerdict::NotReported;
            let holds_day = match verdict {
                WalApplyVerdict::NotReported => false,
                WalApplyVerdict::Applied => {
                    let listed = self.archiver.partition_sizes(table).await?;
                    !partitions_of_day(listed.iter().map(|(n, _)| n.as_str()), day).is_empty()
                }
                other => anyhow::bail!("{table}: its WAL is not applied ({})", other.as_str()),
            };
            let copy = if holds_day {
                self.copy_table(day, table, order_by, prev).await?
            } else if let Some(sealed_rows) = shrunk_from(prev, table, 0) {
                TableCopy::Shrunk {
                    sealed_rows,
                    rows_now: 0,
                }
            } else if no_table {
                now.no_table.push(table.to_string());
                continue;
            } else {
                now.no_rows.push(table.to_string());
                continue;
            };
            match copy {
                TableCopy::Placed(sealed) => now.tables.push(sealed),
                TableCopy::Shrunk {
                    sealed_rows,
                    rows_now,
                } => {
                    return Ok(SealOutcome::Shrunk {
                        table: table.to_string(),
                        sealed_rows,
                        rows_now,
                    });
                }
            }
        }
        let settled = now.pending.is_empty();
        now.complete = settled && now.quarantined.is_empty();
        if now.tables.is_empty() && now.quarantined.is_empty() && prev.is_none() {
            if !must_seal {
                return Ok(SealOutcome::NothingToSeal);
            }
            // "No order that day" is a claim about the day, not about this
            // disk: a new box has no rows of any earlier day either. The
            // day's candles prove it, here or moved to S3 from here.
            let candles = self.archiver.partition_sizes(PROOF_OF_DAY).await?;
            anyhow::ensure!(
                !partitions_of_day(candles.iter().map(|(n, _)| n.as_str()), day).is_empty()
                    || self.archived_without_orders(day).await?,
                "no order row and no candle of {day} here: this database may be newer than \
                 the day, so it is not sealed as a day without orders"
            );
        }
        if !needs_new_seal(prev, &now) {
            // Never "complete" while rows may wait on disk, even when the
            // seal was complete before they arrived.
            return Ok(SealOutcome::Unchanged { complete: settled });
        }
        let n = current.as_ref().map_or(1, |(n, _)| n.saturating_add(1));
        self.write_seal(day, n, now).await
    }

    /// Whether this database's own `partition_archive_audit` proves it held
    /// `day` and no order of it: its candles were copied to S3 from here (they
    /// leave after about two days; 2026-12-25: such days could not be sealed
    /// and were reported every evening), and no order table's rows were. A new
    /// box has no such record. One bounded query.
    async fn archived_without_orders(&self, day: NaiveDate) -> Result<bool> {
        let day = day_text(day);
        let tables: String = ORDER_RECORD_TABLES
            .iter()
            .map(|(table, _)| format!(", '{table}'"))
            .collect();
        let body = self
            .exec(&format!(
                "SELECT DISTINCT table_name FROM {PARTITION_ARCHIVE_AUDIT_TABLE} \
                 WHERE outcome = 'verified' AND ts >= '{day}T00:00:00.000000Z' \
                 AND partition_name = '{day}' AND table_name IN ('{PROOF_OF_DAY}'{tables})"
            ))
            .await?;
        let answer: serde_json::Value =
            serde_json::from_str(&body).context("archive audit answer unreadable")?;
        let rows = answer
            .get("dataset")
            .and_then(|d| d.as_array())
            .context("archive audit answer has no rows field")?;
        Ok(!rows.is_empty()
            && rows
                .iter()
                .all(|r| r.get(0).and_then(|t| t.as_str()) == Some(PROOF_OF_DAY)))
    }

    /// Writes seal `n` and its audit rows.
    async fn write_seal(
        &mut self,
        day: NaiveDate,
        n: u32,
        mut seal: DaySeal,
    ) -> Result<SealOutcome> {
        seal.sealed_at_ist = chrono::Utc::now()
            .with_timezone(&tickvault_common::trading_calendar::ist_offset())
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, false);
        let body = serde_json::to_vec_pretty(&seal).context("render the seal")?;
        let (_, sha_b64) = sha256_pair(&body);
        let key = seal_key(day, n);
        self.put_small(&key, body, &sha_b64).await?;
        let rows: u64 = seal.tables.iter().map(|t| t.rows).sum();
        let ts = now_ist_nanos();
        let audit: Vec<PartitionArchiveAuditRow> = seal
            .tables
            .iter()
            .map(|t| PartitionArchiveAuditRow {
                ts_ist_nanos: ts,
                table_name: t.table.clone(),
                partition_name: seal.day.clone(),
                outcome: ArchiveOutcome::OrderRecordsSealed,
                rows_archived: i64::try_from(t.rows).unwrap_or(i64::MAX),
                csv_bytes: 0,
                gzip_bytes: i64::try_from(t.gzip_bytes).unwrap_or(i64::MAX),
                gzip_sha256: t.sha256_hex.clone(),
                s3_key: t.key.clone(),
                detail: key.clone(),
            })
            .collect();
        self.record(&audit).await;
        info!(
            %day, seal = %key, rows, complete = seal.complete, pending = ?seal.pending,
            quarantined_files = seal.quarantined.len(),
            "order records: the day is sealed in S3"
        );
        Ok(SealOutcome::Sealed {
            key,
            rows,
            complete: seal.pending.is_empty(),
        })
    }

    /// Copies one file of refused rows, byte for byte, to
    /// `order-records/<day>/quarantine/`. The local file stays. The key holds
    /// the SHA-256, so a file that grew later is copied again beside the first.
    async fn copy_quarantined(
        &self,
        day: NaiveDate,
        table: &str,
        path: &Path,
    ) -> Result<QuarantinedFile> {
        let (bytes, (sha256_hex, sha_b64)) = off_worker(|| {
            read_regular_file_capped(path, MAX_QUARANTINED_ORDER_FILE_BYTES).map(|body| {
                let len = u64::try_from(body.len()).unwrap_or(u64::MAX);
                (len, sha256_pair(&body))
            })
        })
        .with_context(|| format!("{table}: read a quarantined file"))?;
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .context("a quarantined file has no readable name")?;
        let key = format!(
            "{}quarantine/{table}/{name}.sha-{sha256_hex}",
            day_prefix(day)
        );
        self.place_file(path, &key, bytes, &sha_b64)
            .await
            .with_context(|| format!("{table}: upload a quarantined file"))?;
        Ok(QuarantinedFile {
            table: table.to_string(),
            key,
            bytes,
            sha256_hex,
        })
    }

    /// Exports, counts, uploads and re-checks one table's rows of `day`.
    async fn copy_table(
        &self,
        day: NaiveDate,
        table: &str,
        order_by: &str,
        prev: Option<&DaySeal>,
    ) -> Result<TableCopy> {
        let day_name = day_text(day);
        let (start, end) = partition_range_bounds(&day_name).context("unreadable day")?;
        let path = self.temp_path(table);
        let exported = self
            .archiver
            .export_ordered_csv(table, &day_name, order_by, path)
            .await
            .with_context(|| format!("{table}: export"))?;
        if let Some(sealed_rows) = shrunk_from(prev, table, exported.rows) {
            remove_temp_file(&exported.path);
            return Ok(TableCopy::Shrunk {
                sealed_rows,
                rows_now: exported.rows,
            });
        }
        let key = records_key(day, table, &exported.gzip_sha256_hex);
        let uploaded = self
            .place_file(
                &exported.path,
                &key,
                exported.gzip_bytes,
                &exported.gzip_sha256_b64,
            )
            .await;
        remove_temp_file(&exported.path);
        uploaded.with_context(|| format!("{table}: upload"))?;
        // Counted AFTER the upload: a row that landed meanwhile makes the
        // counts differ, no seal is written, and the next try copies it.
        let recount = self.archiver.recount_rows(table, &start, &end).await;
        anyhow::ensure!(
            recount.as_ref().map(|t| t.rows) == Some(exported.rows),
            "{table}: exported {} rows, QuestDB now counts {:?}",
            exported.rows,
            recount.map(|t| t.rows)
        );
        // Re-check WAL apply AFTER upload & recount: unapplied WAL arrivals
        // mid-export would not yet show up in `recount`, and a WAL suspension
        // mid-export leaves the day incomplete.
        let post_wal = self
            .archiver
            .fetch_wal_tables()
            .await
            .context("wal_tables() unreadable after upload")?;
        let post_verdict = wal_apply_verdict(&post_wal, table);
        anyhow::ensure!(
            post_verdict == WalApplyVerdict::Applied,
            "{table}: its WAL is not applied after upload ({})",
            post_verdict.as_str()
        );
        Ok(TableCopy::Placed(SealedTable {
            table: table.to_string(),
            order_by: order_by.to_string(),
            key,
            rows: exported.rows,
            gzip_bytes: exported.gzip_bytes,
            sha256_hex: exported.gzip_sha256_hex,
        }))
    }

    /// Creates `key` from a file unless it already holds these bytes, then
    /// reads its stored checksum back.
    async fn place_file(&self, path: &Path, key: &str, len: u64, sha256_b64: &str) -> Result<()> {
        if self.holds(key, len, sha256_b64).await? {
            return Ok(());
        }
        self.archiver
            .cold
            .put_if_absent_path(path, key, sha256_b64)
            .await?;
        anyhow::ensure!(
            self.holds(key, len, sha256_b64).await?,
            "{key} is not there after its upload"
        );
        Ok(())
    }

    /// Copies one version of the paper book's safety file, byte for byte, to
    /// `state-backup/trading-safety/<day>/<HHMMSS>-<sha>.json` and records
    /// it. The file carries its own SHA-256 header, so a copy put back under
    /// its old name is checked again when the app loads it.
    ///
    /// # Errors
    /// S3 could not be asked or written.
    pub async fn backup_state(
        &mut self,
        day: NaiveDate,
        secs_of_day: u32,
        body: Vec<u8>,
    ) -> Result<String> {
        let (sha_hex, sha_b64) = sha256_pair(&body);
        let short: String = sha_hex.chars().take(12).collect();
        let key = format!(
            "{STATE_BACKUP_PREFIX}/{}/{}-{short}.json",
            day_text(day),
            clock_text(secs_of_day)
        );
        let bytes = i64::try_from(body.len()).unwrap_or(i64::MAX);
        self.put_small(&key, body, &sha_b64).await?;
        self.record(&[PartitionArchiveAuditRow {
            ts_ist_nanos: now_ist_nanos(),
            table_name: "trading_safety_state".to_string(),
            partition_name: day_text(day),
            outcome: ArchiveOutcome::StateBackedUp,
            rows_archived: 0,
            csv_bytes: bytes,
            gzip_bytes: 0,
            gzip_sha256: sha_hex,
            s3_key: key.clone(),
            detail: String::new(),
        }])
        .await;
        Ok(key)
    }

    /// The newest copy of the safety file made before `secs_of_day` on `day`,
    /// or on one of the `look_back` days before it. The time of day keeps out
    /// the copies a new box makes of its own empty book. O(copies of those
    /// days).
    ///
    /// # Errors
    /// A listing failed.
    pub async fn latest_state_backup(
        &self,
        day: NaiveDate,
        secs_of_day: u32,
        look_back: u32,
    ) -> Result<Option<String>> {
        // A copy's name starts with its time (`backup_state`), so names compare
        // as times.
        let before = format!(
            "{STATE_BACKUP_PREFIX}/{}/{}",
            day_text(day),
            clock_text(secs_of_day)
        );
        let mut at = Some(day);
        for _ in 0..=look_back {
            let Some(d) = at else { break };
            let prefix = format!("{STATE_BACKUP_PREFIX}/{}/", day_text(d));
            let keys = self.archiver.cold.list_keys(&prefix).await?;
            let newest = keys.into_iter().map(|(key, _)| key);
            if let Some(newest) = newest.filter(|key| *key < before).max() {
                return Ok(Some(newest));
            }
            at = d.pred_opt();
        }
        Ok(None)
    }

    /// One `/exec` statement; its JSON answer. Any non-2xx is an error.
    pub(super) async fn exec(&self, sql: &str) -> Result<String> {
        let response = self
            .archiver
            .ddl_client
            .get(&self.archiver.exec_url)
            .query(&[("query", sql)])
            .send()
            .await
            // The URL holds the whole statement: never into a log line.
            .map_err(reqwest::Error::without_url)
            .context("QuestDB request failed")?;
        let status = response.status();
        let body = super::read_body_capped(response).await?;
        anyhow::ensure!(
            status.is_success()
                && crate::depth_persistence::questdb_http_200_error_envelope(&body).is_none(),
            "QuestDB returned {status}: {}",
            capture_rest_error_body(&body)
        );
        Ok(body)
    }
}

/// Maximum quarantined order-record file size read whole into memory (64 MiB).
const MAX_QUARANTINED_ORDER_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// Reads a regular file safely (`O_NOFOLLOW | O_NONBLOCK`, `is_file()`, bounded byte cap).
fn read_regular_file_capped(path: &Path, cap: u64) -> std::io::Result<Vec<u8>> {
    use std::io::Read as _;
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = opts.open(path)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("refusing to read non-regular file {}", path.display()),
        ));
    }
    if meta.len() > cap {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "file {} size {} exceeds cap {cap}",
                path.display(),
                meta.len()
            ),
        ));
    }
    let mut body = Vec::new();
    file.take(cap.saturating_add(1)).read_to_end(&mut body)?;
    if u64::try_from(body.len()).unwrap_or(u64::MAX) > cap {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("file {} grew past read cap {cap}", path.display()),
        ));
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, day).expect("date")
    }

    fn table(name: &str, rows: u64, sha: &str) -> SealedTable {
        SealedTable {
            table: name.to_string(),
            order_by: "ts".to_string(),
            key: format!("k/{sha}"),
            rows,
            gzip_bytes: 10,
            sha256_hex: sha.to_string(),
        }
    }

    fn seal(complete: bool, tables: Vec<SealedTable>) -> DaySeal {
        DaySeal {
            schema_version: SEAL_SCHEMA_VERSION,
            day: "2026-12-24".to_string(),
            sealed_at_ist: "x".to_string(),
            complete,
            pending: Vec::new(),
            tables,
            no_rows: Vec::new(),
            no_table: Vec::new(),
            quarantined: Vec::new(),
        }
    }

    /// A new order, trade, position or P&L table must be sealed or excluded here on
    /// purpose, never forgotten.
    #[test]
    fn every_order_table_is_sealed() {
        /// Holds no order row: one calibration line a day about paper fills,
        /// whose files already go to `live-fill-logs/`.
        const NOT_ORDER_RECORDS: &[&str] = &["live_fill_report_daily"];
        for t in crate::partition_manager::DAY_PARTITIONED_TABLES {
            let looks_like_orders = t.contains("order")
                || t.contains("position")
                || t.contains("pnl")
                || t.contains("fill")
                || t.contains("trade");
            let sealed = ORDER_RECORD_TABLES.iter().any(|(name, _)| name == t);
            assert!(
                !looks_like_orders || sealed || NOT_ORDER_RECORDS.contains(t),
                "{t} looks like an order table and is not copied off the box every evening: \
                 add it to ORDER_RECORD_TABLES, or to NOT_ORDER_RECORDS with the reason"
            );
        }
        for (t, key) in ORDER_RECORD_TABLES {
            assert!(
                crate::partition_manager::DAY_PARTITIONED_TABLES.contains(&t),
                "{t} must be day partitioned"
            );
            assert!(key.starts_with("ts,"), "{t}: the export is sliced by ts");
            assert!(key.contains("feed"), "{t}: feed stays in the key");
        }
    }

    /// A spent wait for an export slot must be over before the next try.
    #[test]
    fn busy_backoff_waits_as_long_and_holds_shorter() {
        let ours = busy_backoff();
        let theirs = ExportBusyBackoff::PRODUCTION;
        assert_eq!(ours.total, theirs.total);
        assert_eq!(ours.hold_after_give_up, Duration::from_secs(BUSY_HOLD_SECS));
        assert!(ours.hold_after_give_up < theirs.hold_after_give_up);
    }

    #[test]
    fn keys_are_content_addressed_and_seal_numbers_round_trip() {
        assert_eq!(
            records_key(d(24), "order_audit", "ab"),
            "order-records/2026-12-24/order_audit.sha-ab.csv.gz"
        );
        assert_eq!(seal_key(d(24), 3), "order-records/2026-12-24/seal-3.json");
        assert_eq!(seal_number("seal-12.json"), Some(12));
        for bad in ["seal-.json", "seal-1.json.tmp", "order_audit.csv.gz", ""] {
            assert_eq!(seal_number(bad), None, "{bad}");
        }
    }

    #[test]
    fn latest_seal_number_and_sealed_days_read_only_seals() {
        let keys: Vec<(String, u64)> = [
            seal_key(d(24), 2),
            seal_key(d(24), 10),
            seal_key(d(23), 1),
            records_key(d(22), "order_audit", "ab"),
            "order-records/not-a-day/seal-1.json".to_string(),
        ]
        .into_iter()
        .map(|k| (k, 1))
        .collect();
        assert_eq!(latest_seal_number(&keys, d(24)), Some(10), "numeric order");
        assert_eq!(latest_seal_number(&keys, d(22)), None, "files, no seal");
        assert_eq!(days_with_a_seal(&keys), vec![d(23), d(24)]);
    }

    #[test]
    fn a_thinner_day_never_replaces_a_fuller_seal() {
        let prev = seal(true, vec![table("order_audit", 5, "a")]);
        assert_eq!(shrunk_from(Some(&prev), "order_audit", 4), Some(5));
        assert_eq!(shrunk_from(Some(&prev), "order_audit", 0), Some(5));
        assert_eq!(shrunk_from(Some(&prev), "order_audit", 5), None);
        assert_eq!(shrunk_from(Some(&prev), "order_audit", 6), None);
        assert_eq!(shrunk_from(Some(&prev), "pnl_audit", 0), None);
        assert_eq!(shrunk_from(None, "order_audit", 0), None);
    }

    #[test]
    fn a_new_seal_is_written_only_when_it_says_something_new() {
        let one = seal(true, vec![table("order_audit", 5, "a")]);
        assert!(needs_new_seal(None, &one));
        assert!(!needs_new_seal(Some(&one), &one));
        let changed = seal(true, vec![table("order_audit", 5, "b")]);
        assert!(needs_new_seal(Some(&one), &changed), "same count, new rows");
        let pending = seal(false, one.tables.clone());
        assert!(needs_new_seal(Some(&pending), &one), "nothing pending now");
        assert!(!needs_new_seal(Some(&one), &pending), "never back to less");
        let mut refused = seal(false, one.tables.clone());
        refused.quarantined.push(QuarantinedFile {
            table: "order_audit".to_string(),
            key: "k".to_string(),
            bytes: 1,
            sha256_hex: "c".to_string(),
        });
        assert!(
            needs_new_seal(Some(&one), &refused),
            "refused rows are news"
        );
        assert!(!needs_new_seal(Some(&refused), &refused), "and not twice");
        let mut waiting = refused.clone();
        waiting
            .pending
            .push("spill_waiting:order_audit".to_string());
        assert!(
            needs_new_seal(Some(&waiting), &refused),
            "nothing waits now"
        );
    }

    /// The day filter: one old refused file must not mark every later day.
    #[test]
    fn a_quarantined_file_belongs_to_the_ist_day_of_its_name() {
        // 2026-12-24 00:00:00 IST is 18:30 UTC of the 23rd.
        const START: i64 = 1_798_050_600;
        let name = |secs: i64| format!("{:020}-7-0000000001-2.ilp", secs * 1_000_000_000);
        assert_eq!(spilled_on(&name(START)), Some(d(24)));
        assert_eq!(spilled_on(&name(START - 1)), Some(d(23)));
        assert_eq!(spilled_on("unnamed.ilp"), None);

        let base = std::env::temp_dir().join(format!("tv-order-refused-{}", std::process::id()));
        let found = |table| quarantined_on(&base, table, d(24));
        assert!(found("order_audit").expect("no folder").is_empty());
        let dir = base.join("order_audit").join("quarantine");
        std::fs::create_dir_all(dir.join(name(START + 9))).expect("dirs");
        let lines = dir.join(format!("{}.rejected-lines", name(START + 60)));
        for path in [&lines, &dir.join(name(START - 1)), &dir.join("x.ilp")] {
            std::fs::write(path, b"x").expect("file");
        }
        assert_eq!(found("order_audit").expect("list"), vec![lines]);
        // A path that cannot be listed is an error, never "none".
        std::fs::create_dir_all(base.join("pnl_audit")).expect("dir");
        std::fs::write(base.join("pnl_audit/quarantine"), b"x").expect("file");
        assert!(found("pnl_audit").is_err());
        std::fs::remove_dir_all(&base).expect("clean");
    }

    #[test]
    fn a_waiting_spill_file_is_seen_and_a_quarantine_folder_is_not() {
        let base = std::env::temp_dir().join(format!("tv-order-spill-{}", std::process::id()));
        let dir = base.join("order_audit");
        std::fs::create_dir_all(dir.join("quarantine")).expect("dirs");
        assert!(!audit_spill_waiting(&base, "order_audit"));
        assert!(!audit_spill_waiting(&base, "pnl_audit"), "no folder");
        std::fs::write(dir.join("a.ilp"), b"x").expect("file");
        assert!(audit_spill_waiting(&base, "order_audit"));
        // A path that is not a folder cannot be listed: read as waiting.
        std::fs::write(base.join("live_order_events"), b"x").expect("file");
        assert!(audit_spill_waiting(&base, "live_order_events"));
        std::fs::remove_dir_all(&base).expect("clean");
    }

    #[test]
    fn a_seal_reads_back_as_written() {
        let s = seal(false, vec![table("order_audit", 5, "a")]);
        let body = serde_json::to_vec_pretty(&s).expect("json");
        let back: DaySeal = serde_json::from_slice(&body).expect("parse");
        assert_eq!(back, s);
        // A seal written before `no_table` and `quarantined` still reads.
        let mut old = serde_json::to_value(&s).expect("json");
        old.as_object_mut().expect("object").remove("no_table");
        old.as_object_mut().expect("object").remove("quarantined");
        assert_eq!(serde_json::from_value::<DaySeal>(old).expect("old"), s);
    }
}
