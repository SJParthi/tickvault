//! WAL-SUSPEND-01 — QuestDB per-table WAL-suspension probe (W2 PR #6,
//! 2026-07-09 audit follow-up row 10).
//!
//! # The gap this closes
//!
//! A QuestDB table can enter **WAL-suspended** state (after a disk-full
//! episode or a WAL apply error): ILP ingestion keeps ACKing rows into the
//! table's WAL, but WAL APPLY is suspended — rows silently stop becoming
//! visible/durable-applied. Nothing else in tickvault sees this: the boot
//! probe + `make doctor` check reachability (`SELECT 1`), and
//! `questdb_health.rs` tracks the ILP writer's CONNECTION state — none of
//! them see per-table apply health. A suspended `ticks` or `candles_1m`
//! table = silent data-visibility loss until someone manually notices.
//!
//! # What this module does
//!
//! Every [`WAL_SUSPENSION_POLL_INTERVAL_SECS`] a supervised task issues
//! `select * from wal_tables()` against the QuestDB HTTP `/exec` endpoint
//! (via the SHARED [`crate::http_client::shared_probe_client`] — the
//! HTTP-CLIENT-01 contract: a client-build failure degrades the single
//! tick, never panics) and:
//!
//! - parses the response DEFENSIVELY BY COLUMN NAME (never position) —
//!   the column set (`name`, `suspended`, `writerTxn`, `bufferedTxnSize`,
//!   `sequencerTxn`, `errorTag`, `errorMessage`, `memoryPressure`) was
//!   verified against upstream QuestDB source
//!   (`WalTableListFunctionFactory.java`); the live 9.3.5 image's exact
//!   shape is honestly UNVERIFIED-LIVE from the dev sandbox, so any drift
//!   fails soft into `tv_wal_suspension_probe_failed_total{reason}` — a
//!   loud monitoring degradation, never a silent miss;
//! - feeds the rows into the pure edge-latched [`WalSuspensionTracker`]:
//!   ONE `error!(code = "WAL-SUSPEND-01")` per (table, suspension episode)
//!   on the rising edge (audit-findings Rule 4 — edge-triggered alerts
//!   only), a falling-edge `info!` on recovery/disappearance;
//! - sets the `tv_questdb_wal_suspended_tables` gauge on every SUCCESSFUL
//!   probe (including 0).
//!
//! # Down ≠ suspended (no double-page)
//!
//! Suspension is asserted ONLY from a SUCCESSFUL 2xx response whose parsed
//! rows show `suspended=true`. An unreachable/erroring QuestDB is
//! BOOT-01/02 + `tv_questdb_connected` territory — here it is a `debug!` +
//! probe-failed counter, and the episode latch is PRESERVED so the page
//! does not re-fire when the server comes back still-suspended.
//!
//! # Paging + triage
//!
//! The page is the gauge alarm `tv-<env>-questdb-wal-suspended` on
//! `tv_questdb_wal_suspended_tables` (`deploy/aws/terraform/app-alarms.tf`)
//! → SNS → Telegram, ≤~5 min. The `error!` is the record beside it; its own
//! log filter was removed on 2026-11-11 (Quote 53).
//! Recovery action (`ALTER TABLE <t> RESUME WAL`) was an OPERATOR decision,
//! because an auto-resume can replay into a still-broken disk.
//! Runbook: `docs/error-runbooks/wal-suspension-error-codes.md`.
//!
//! **AMENDED 2026-08-19 — resume IS now auto-executed, CONDITIONALLY.** The
//! paragraph above stands as the reasoning and is not withdrawn: replaying a
//! WAL into a still-broken disk is exactly the failure it warns about, and
//! nothing here does that. What changed is that the operator required the box
//! to run unattended, and "wait for a human" was the only remaining path out
//! of a suspended table — the terminal state in the whole self-management
//! chain.
//!
//! [`crate::wal_auto_resume`] issues the statement only when the disk that
//! caused the suspension has measurably recovered (a quarter of the volume
//! free, well clear of where the disk-pressure loop stops reclaiming), and it
//! refuses on a tight disk, refuses when free space cannot be read at all, and stops
//! after three attempts per episode — at which point the WAL-SUSPEND-01 page
//! stands and this paragraph's original advice applies again. The caution was
//! right; what it lacked was a condition.
//!
//! # When it runs
//!
//! On every boot. `main` has one boot path and starts this watcher in it, a
//! restart in market hours included. (Until 2026-07-13 a second, fast crash
//! recovery path returned before the monitors started; that path is deleted.)
//!
//! # What rings the phone (corrected 2026-12-24)
//!
//! Only two things: `tv_questdb_wal_suspended_tables` above zero (a table is
//! suspended) and that gauge at -1 (this probe is blind). The old
//! `wal-suspend-01` log filter and its alarm were removed on 2026-11-11 (operator Quote 53). A slow table that is not suspended is a
//! coded log line and a number on the screen, never a page.

pub mod apply_stall;
pub mod backlog_detail;

use std::collections::BTreeSet;
use std::time::Duration;

use serde_json::Value;
use tracing::{debug, error, info, warn};

use tickvault_common::config::QuestDbConfig;
use tickvault_common::error_code::ErrorCode;
use tickvault_common::sanitize::capture_rest_error_body;

/// Cadence of the WAL-suspension probe. 60s mirrors the sibling
/// process-global monitors (disk / OOM / resource) — a suspension pages
/// within one poll + the ≤5-min alarm evaluation, while one tiny SELECT
/// per minute burns negligible QuestDB + network budget.
/// Request timeout for the WAL-suspension probe, overriding the shared
/// probe client's 2 seconds for this one call.
///
/// The shared bound exists so a probe cannot stretch the 5 s pool-watchdog or
/// 10 s SLO scheduler ticks. This probe is on neither of those clocks -- it
/// runs once every [`WAL_SUSPENSION_POLL_INTERVAL_SECS`] on a cold path -- and
/// under that bound it recorded 13 self-inflicted failures in one live session
/// while the same query answered correctly by hand.
///
/// Ten seconds is 6x inside the poll cadence, so a slow probe can never
/// overlap the next tick, and it cannot mask a real suspension: a query that
/// genuinely cannot complete still returns a typed failure and is still
/// counted.
const WAL_PROBE_REQUEST_TIMEOUT_SECS: u64 = 10;

/// Hard bound on blocking disk I/O steps (`promote_settled_now`,
/// `probe_disk_free_bytes`) inside the 60 s WAL-suspension watcher so a wedged
/// filesystem never stalls watcher heartbeats or subsequent probes.
const WAL_WATCHER_BLOCKING_IO_TIMEOUT_SECS: u64 = 10;

/// Single-flight gate for `promote_settled_now` blocking tasks so a wedged
/// filesystem cannot leak unbounded Tokio blocking threads across 60 s ticks.
static PROMOTE_IN_FLIGHT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Single-flight gate for `attempt_auto_resume`'s `statvfs` blocking probe so a
/// wedged disk never accumulates duplicate blocking threads across polls.
static RESUME_PROBE_IN_FLIGHT: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// RAII drop guard moved into a `spawn_blocking` closure; clears the
/// single-flight flag when the blocking task finishes or unwinds.
struct BlockingInFlightGuard(&'static std::sync::atomic::AtomicBool);

impl BlockingInFlightGuard {
    fn try_acquire(flag: &'static std::sync::atomic::AtomicBool) -> Option<Self> {
        flag.compare_exchange(
            false,
            true,
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
        )
        .ok()
        .map(|_| Self(flag))
    }
}

impl Drop for BlockingInFlightGuard {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::Release);
    }
}

pub const WAL_SUSPENSION_POLL_INTERVAL_SECS: u64 = 60;

/// Backoff between a watcher death and its respawn (mirrors
/// DISK-WATCHER-01 / the resource-monitor supervisor): small so
/// suspension monitoring resumes within seconds, non-zero so an
/// instant-panic loop cannot busy-spin the CPU.
pub const WAL_WATCHER_RESPAWN_BACKOFF_SECS: u64 = 5;

/// The exact query the probe issues. `select * from wal_tables()` (not a
/// pinned projection) so a server-side RENAME of an optional diagnostic
/// column degrades to "diagnostic missing" instead of erroring the whole
/// query; the mandatory `name`/`suspended` columns are then resolved by
/// NAME from the response header.
pub const WAL_TABLES_QUERY_URLENCODED: &str = "select%20*%20from%20wal_tables()";

/// One row parsed from `wal_tables()`. Only `name` + `suspended` are
/// mandatory; the rest are best-effort diagnostics carried into the page.
#[derive(Debug, Clone, PartialEq)]
pub struct WalTableRow {
    /// Table name (`name` column).
    pub name: String,
    /// WAL apply suspended flag (`suspended` column).
    pub suspended: bool,
    /// Last txn applied by the table writer (`writerTxn`), if present.
    pub writer_txn: Option<i64>,
    /// Last txn committed to the sequencer (`sequencerTxn`), if present.
    pub sequencer_txn: Option<i64>,
    /// Server-side error tag for the suspension (`errorTag`), if present.
    pub error_tag: Option<String>,
    /// Server-side error message for the suspension (`errorMessage`), if
    /// present. Sanitized + truncated at the emit site before logging.
    pub error_message: Option<String>,
}

/// Why a probe attempt produced no usable row set. Stable static labels
/// for `tv_wal_suspension_probe_failed_total{reason}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WalProbeFailure {
    /// HTTP send failed (server down/unreachable/timeout) — BOOT-01/02 +
    /// `tv_questdb_connected` own the "DB down" page; never WAL-SUSPEND-01.
    Http,
    /// Reachable server returned non-2xx.
    Status,
    /// Body was not the expected `/exec` JSON shape.
    Parse,
    /// The `columns` header lacks `name` and/or `suspended` (schema drift).
    MissingColumn,
    /// The header resolved, rows arrived, and EVERY one was skipped -- the
    /// mandatory cells are present by name but not by TYPE. A QuestDB upgrade
    /// that renders `suspended` as the string `"true"` instead of a boolean
    /// produces exactly this, and until 2026-08-25 it returned `Ok(vec![])`:
    /// no error, no counter, and `emit_wal_delta` then set the gauge to a
    /// confident ZERO. The one detector for the one failure mode where every
    /// tick counter reports success and the rows are not there would have read
    /// green for as long as the drift lasted.
    AllRowsSkipped,
}

impl WalProbeFailure {
    /// Static metric label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Status => "status",
            Self::Parse => "parse",
            Self::MissingColumn => "missing_column",
            Self::AllRowsSkipped => "all_rows_skipped",
        }
    }
}

/// PURE: parse a QuestDB `/exec` JSON body for `wal_tables()` rows,
/// resolving cell indices BY COLUMN NAME from the `columns` header —
/// never by position (the task's defensive-parsing contract: the live
/// server's column ORDER and optional-column set must be free to drift
/// without corrupting the mandatory `name`/`suspended` reads).
///
/// # Errors
///
/// - [`WalProbeFailure::Parse`] — body is not an object with a `columns`
///   array (not the `/exec` shape at all);
/// - [`WalProbeFailure::MissingColumn`] — header lacks `name` or
///   `suspended` (server schema drift; fail-soft, loud counter upstream);
/// - [`WalProbeFailure::AllRowsSkipped`] — rows arrived and EVERY one was
///   skipped (mandatory cells present by NAME but not by TYPE).
///
/// Individual malformed ROWS (non-array, missing cells, wrong cell types
/// for the mandatory columns) are skipped defensively so one bad row
/// cannot blind the probe to the remaining tables — but ALL of them being
/// skipped is drift, not an empty answer, and is reported as such.
pub fn parse_wal_tables_response(
    body: &Value,
) -> Result<(Vec<WalTableRow>, usize), WalProbeFailure> {
    let columns = body
        .get("columns")
        .and_then(Value::as_array)
        .ok_or(WalProbeFailure::Parse)?;
    let col_index = |wanted: &str| -> Option<usize> {
        columns.iter().position(|c| {
            c.get("name")
                .and_then(Value::as_str)
                .is_some_and(|n| n == wanted)
        })
    };
    let (Some(name_idx), Some(suspended_idx)) = (col_index("name"), col_index("suspended")) else {
        return Err(WalProbeFailure::MissingColumn);
    };
    let writer_txn_idx = col_index("writerTxn");
    let sequencer_txn_idx = col_index("sequencerTxn");
    let error_tag_idx = col_index("errorTag");
    let error_message_idx = col_index("errorMessage");

    // An absent/empty dataset is a legitimate "no WAL tables" answer.
    let rows = match body.get("dataset").and_then(Value::as_array) {
        Some(rows) => rows,
        None => return Ok((Vec::new(), 0)),
    };
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let Some(cells) = row.as_array() else {
            continue; // malformed row — skip defensively
        };
        let (Some(name), Some(suspended)) = (
            cells.get(name_idx).and_then(Value::as_str),
            cells.get(suspended_idx).and_then(Value::as_bool),
        ) else {
            continue; // mandatory cells missing/wrong type — skip
        };
        let opt_i64 = |idx: Option<usize>| idx.and_then(|i| cells.get(i)).and_then(Value::as_i64);
        let opt_str = |idx: Option<usize>| {
            idx.and_then(|i| cells.get(i))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
        };
        out.push(WalTableRow {
            name: name.to_string(),
            suspended,
            writer_txn: opt_i64(writer_txn_idx),
            sequencer_txn: opt_i64(sequencer_txn_idx),
            error_tag: opt_str(error_tag_idx),
            error_message: opt_str(error_message_idx),
        });
    }
    // A dataset that arrived with rows and produced NOTHING is schema drift,
    // not an empty answer. Returning `Ok(vec![])` here let `emit_wal_delta`
    // set `tv_questdb_wal_suspended_tables` to a confident 0 while every row
    // was being silently skipped -- and WAL suspension is the one failure
    // where ILP keeps ACKing, `flush()` returns Ok, every loss counter reads
    // zero, and the rows are simply not there. A blind probe reporting health
    // is strictly worse than no probe at all.
    //
    // An EMPTY dataset stays a legitimate `Ok(vec![])`: no WAL tables is a
    // real answer, and the boot DDL means it is only true before any table
    // exists.
    if out.is_empty() && !rows.is_empty() {
        return Err(WalProbeFailure::AllRowsSkipped);
    }
    // SOME rows skipped is not the same answer as none skipped, and until
    // 2026-08-26 the difference was invisible. `observe` derives its FALLING
    // edge from ABSENCE -- a latched table missing from the row set is read as
    // "recovered" -- so one row failing to parse made a still-suspended table
    // emit a false recovery `info!`, clear its latch, and drop out of the
    // gauge, on the one failure mode where ILP keeps ACKing and every loss
    // counter reads zero. The defensive per-row skip stays (one bad row must
    // not blind the probe to the other tables); what changes is that the
    // caller now KNOWS the observation was partial and refuses to conclude
    // recovery from it.
    let skipped = rows.len().saturating_sub(out.len());
    Ok((out, skipped))
}

/// The query [`fetch_wal_tables`] sends.
const WAL_TABLES_PROBE_SQL: &str = "select * from wal_tables()";

/// Reads `wal_tables()` once through `/exec` and returns every row, parsed by
/// [`parse_wal_tables_response`].
///
/// Errors when the probe cannot produce a usable answer, INCLUDING a partial
/// one: a row that failed to parse is a table whose suspension and apply
/// state are unknown, and both callers must fail closed on that (the
/// partition archive keeps the partition; the 1-minute cross-check's
/// readiness wait reads `NotReported`). Moved here unchanged from
/// `partition_archive` (plan item 51d) so the two share one implementation.
///
/// # Complexity
/// One HTTP round trip, then O(tables) to parse. Cold.
pub async fn fetch_wal_tables(
    client: &reqwest::Client,
    exec_url: &str,
) -> anyhow::Result<Vec<WalTableRow>> {
    use anyhow::Context as _;
    let response = client
        .get(exec_url)
        .query(&[("query", WAL_TABLES_PROBE_SQL)])
        .send()
        .await
        .context("wal_tables() probe request failed")?;
    if !response.status().is_success() {
        anyhow::bail!("wal_tables() probe returned {}", response.status());
    }
    let body = crate::partition_archive::read_body_capped(response).await?;
    let value: Value =
        serde_json::from_str(&body).context("wal_tables() probe body is not JSON")?;
    let (rows, skipped) = parse_wal_tables_response(&value)
        .map_err(|f| anyhow::anyhow!("wal_tables() probe parse failed: {}", f.as_str()))?;
    // Fail CLOSED on a partial view. This set decides which tables the
    // archiver must leave alone; a row that failed to parse is a table
    // whose suspension state is UNKNOWN, and treating unknown as
    // not-suspended would let the archiver detach partitions from a table
    // that is silently not applying rows. Refusing the run is recoverable;
    // archiving a suspended table is not.
    if skipped > 0 {
        anyhow::bail!(
            "wal_tables() probe skipped {skipped} unparseable row(s) -- the \
             suspended-table set is incomplete, refusing to archive on it"
        );
    }
    Ok(rows)
}

/// Whether one table's WAL has applied every transaction up to a target, as
/// [`wal_applied_through`] reads it (plan item 51d).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppliedThrough {
    /// Not suspended, and `writerTxn` is at or past the target.
    Reached,
    /// Not suspended, and `writerTxn` is still below the target.
    Behind {
        /// The table's `writerTxn`.
        writer_txn: i64,
        /// The target it has not reached.
        target_txn: i64,
    },
    /// The table's WAL apply is suspended.
    Suspended,
    /// The table is absent from the rows.
    NotReported,
    /// The table is present but `writerTxn` is missing.
    TxnUnreadable,
}

/// Whether `table` has applied its WAL through `target_txn` (plan item 51d).
///
/// Applied THROUGH a target, not `writerTxn == sequencerTxn`: a reader takes
/// the target from one snapshot's `sequencerTxn` and then waits for the
/// writer to pass it, so new writes after the snapshot cannot keep it waiting
/// forever. The archive's exact-equality gate (`wal_apply_verdict`) is
/// unchanged. Pure.
///
/// # Complexity
/// O(tables). O(1) EXEMPT: a linear scan of the `wal_tables()` rows, about 30
/// in production, once per readiness poll (every 5 s at most), cold.
#[must_use]
pub fn wal_applied_through(rows: &[WalTableRow], table: &str, target_txn: i64) -> AppliedThrough {
    let Some(row) = rows.iter().find(|r| r.name == table) else {
        return AppliedThrough::NotReported;
    };
    if row.suspended {
        return AppliedThrough::Suspended;
    }
    match row.writer_txn {
        None => AppliedThrough::TxnUnreadable,
        Some(writer_txn) if writer_txn >= target_txn => AppliedThrough::Reached,
        Some(writer_txn) => AppliedThrough::Behind {
            writer_txn,
            target_txn,
        },
    }
}

/// What one observation of the current `wal_tables()` rows changed,
/// relative to the tracker's latched episode set.
#[derive(Debug, Clone, PartialEq)]
pub struct WalSuspensionDelta {
    /// Tables that just ENTERED suspension (rising edge — emit ONE
    /// WAL-SUSPEND-01 `error!` per entry).
    pub newly_suspended: Vec<WalTableRow>,
    /// Tables that just LEFT suspension — resumed, caught up, or no
    /// longer reported by `wal_tables()` (dropped). Falling edge —
    /// `info!` per entry.
    pub recovered: Vec<String>,
    /// Count of tables currently suspended (the gauge value).
    pub currently_suspended: usize,
}

/// PURE edge-latch state machine: per-table suspension episodes.
///
/// Mirrors the `QuestDbHealthPoller` house shape — no I/O, fed by the
/// owning task, deterministically unit-testable. The latch means a table
/// suspended for hours emits ONE `error!` (Rule 4: edge-triggered alerts
/// only); the CloudWatch alarm's `ok_recovery = false` + the falling-edge
/// `info!` + the gauge are the recovery signals.
#[derive(Debug, Default)]
pub struct WalSuspensionTracker {
    suspended: BTreeSet<String>,
}

impl WalSuspensionTracker {
    /// Fresh tracker with no latched episodes. NOTE (documented honest
    /// bound): after a watcher respawn or process restart, a
    /// still-suspended table re-fires its rising edge once — bounded
    /// re-page, and strictly better than a silent gap.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of currently-latched suspended tables.
    #[must_use]
    pub fn currently_suspended(&self) -> usize {
        self.suspended.len()
    }

    /// Feed one SUCCESSFUL probe's rows; returns the edge delta. Callers
    /// MUST NOT call this for failed probes (the latch must survive an
    /// outage window untouched — down ≠ recovered).
    ///
    /// A duplicate table NAME in one response (unreachable in practice —
    /// `wal_tables()` keys by table) contributes ONE `newly_suspended`
    /// entry (first row wins), never N pages per poll (2026-07-10
    /// hostile-review LOW).
    pub fn observe(&mut self, rows: &[WalTableRow]) -> WalSuspensionDelta {
        let now_suspended: BTreeSet<String> = rows
            .iter()
            .filter(|r| r.suspended)
            .map(|r| r.name.clone())
            .collect();
        let mut emitted: BTreeSet<&str> = BTreeSet::new();
        let newly_suspended: Vec<WalTableRow> = rows
            .iter()
            .filter(|r| {
                r.suspended && !self.suspended.contains(&r.name) && emitted.insert(r.name.as_str())
            })
            .cloned()
            .collect();
        let recovered: Vec<String> = self
            .suspended
            .iter()
            .filter(|name| !now_suspended.contains(*name))
            .cloned()
            .collect();
        self.suspended = now_suspended;
        WalSuspensionDelta {
            newly_suspended,
            recovered,
            currently_suspended: self.suspended.len(),
        }
    }

    /// Feed one SUCCESSFUL but possibly PARTIAL probe's rows.
    ///
    /// `complete` is false when the parse skipped one or more malformed rows.
    /// A partial observation may ADD knowledge (a table it did see suspended
    /// is really suspended, so the rising edge still fires) but must never
    /// SUBTRACT it on SILENCE: the falling edge is derived from ABSENCE, and a
    /// table absent because its row failed to parse is not a table that
    /// recovered. A table that IS in `rows` saying `suspended: false` is a
    /// first-hand recovery report and IS honoured, partial view or not.
    ///
    /// Before 2026-08-26 there was only the complete form, so a single
    /// malformed row for a latched table produced a false "recovered" `info!`,
    /// cleared the latch, and dropped the table out of
    /// `tv_questdb_wal_suspended_tables` -- on the one failure mode where ILP
    /// keeps ACKing, `flush()` returns `Ok`, every loss counter reads zero and
    /// the rows are simply not there. The alarm this module exists to feed
    /// would have read green while the table stayed suspended.
    pub fn observe_with_completeness(
        &mut self,
        rows: &[WalTableRow],
        complete: bool,
    ) -> WalSuspensionDelta {
        let delta = self.observe(rows);
        if complete {
            return delta;
        }
        // Restore ONLY the names this view could not SEE.
        //
        // `delta.recovered` mixes two different things: a table absent because
        // its row failed to parse, and a table PRESENT in `rows` saying
        // `suspended: false`. The second is a real, first-hand recovery report
        // and must be honoured; the first is silence and must not be read as
        // one.
        //
        // CORRECTED 2026-08-26, hours after the first version shipped: that
        // version restored every name in `delta.recovered` without checking,
        // so a table that explicitly reported HEALTHY on a partial poll was
        // re-latched. With drift that makes every poll partial -- exactly the
        // `AllRowsSkipped` shape this module already has a variant for -- the
        // falling edge became unreachable and the gauge stuck above zero
        // forever, turning the alarm into a permanent page for a healthy
        // table. Strictly worse than the false recovery it replaced: a false
        // alarm that can never clear trains an operator to ignore the one
        // detector for silent WAL loss.
        let present: std::collections::HashSet<&str> =
            rows.iter().map(|r| r.name.as_str()).collect();
        for name in &delta.recovered {
            if !present.contains(name.as_str()) {
                self.suspended.insert(name.clone());
            }
        }
        let recovered: Vec<String> = delta
            .recovered
            .iter()
            .filter(|name| present.contains(name.as_str()))
            .cloned()
            .collect();
        WalSuspensionDelta {
            newly_suspended: delta.newly_suspended,
            recovered,
            currently_suspended: self.suspended.len(),
        }
    }

    /// 2026-07-10 hostile-review LOW guard: a 2xx response whose dataset
    /// is EMPTY while the latch holds suspended tables is treated as
    /// SUSPICIOUS (server mid-start, tables not yet registered) rather
    /// than as a mass recovery — clearing the latch on it would emit a
    /// false-recovery `info!` and a bounded re-page on the next honest
    /// poll. The `ticks`/`candles_*` WAL tables always exist in this
    /// product, so a legitimately-empty `wal_tables()` with a non-empty
    /// latch does not occur; if it ever did, the latch clears on the
    /// first non-empty poll.
    #[must_use]
    pub fn is_suspicious_empty(&self, rows: &[WalTableRow]) -> bool {
        rows.is_empty() && !self.suspended.is_empty()
    }
}

/// Minimum txn lag before a table is even considered for the growing-lag
/// signal.
///
/// A busy table is ALWAYS a little behind — that is what asynchronous WAL
/// apply means — so an absolute threshold alone would either page on healthy
/// load or miss a real stall, depending on which number was guessed. The
/// floor exists only to keep tiny oscillations out of the growth test below;
/// it is NOT the alert condition on its own.
pub const WAL_APPLY_LAG_MIN_TXN: i64 = 1_000;

/// Consecutive polls of NON-DECREASING lag (above the floor) before the
/// growing-lag signal fires. At the 60s poll interval this is five minutes.
pub const WAL_APPLY_LAG_GROWING_POLLS: u32 = 5;

/// Hard ceiling on distinct table names the lag tracker will follow.
///
/// This product has ~41 QuestDB tables; 256 leaves an order of magnitude of
/// room while making the map's memory a fixed, known quantity rather than a
/// function of whatever strings the server returns.
pub const MAX_LAG_TRACKED_TABLES: usize = 256;

/// Refusal count for the power-of-two log throttle on the cap above.
static LAG_REFUSED_SEEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Consecutive failed probes before the watcher declares itself BLIND.
///
/// At the 60s poll interval this is five minutes of not knowing.
pub const WAL_PROBE_BLIND_AFTER_FAILURES: u32 = 5;

/// Gauge sentinel meaning "the probe has been failing long enough that the
/// last reading is not trustworthy".
///
/// Negative deliberately: the gauge's honest values are `0..=n`, so no real
/// reading can collide with it, and an alarm on `< 0` cannot be confused
/// with an alarm on "some tables are suspended".
pub const WAL_SUSPENDED_TABLES_GAUGE_BLIND: f64 = -1.0;

/// Tracks per-table WAL-apply lag and reports which tables have been falling
/// further behind for [`WAL_APPLY_LAG_GROWING_POLLS`] consecutive polls.
///
/// # Why lag, when there is already a `suspended` flag
///
/// On 2026-08-25 fourteen QuestDB tables stopped applying rows during a
/// disk-full episode. The recorded evidence is a txn table: `market_depth`
/// sat **29,908** transactions behind, `candles_1s` 5,073, `ticks` 4,511 —
/// while `ws_event_audit`, the one healthy table, was exactly 0 behind. The
/// operator discovered it by asking why an order was missing, not from a
/// page.
///
/// The `suspended` flag is set by QuestDB only once apply gives up. A table
/// that is retrying — or simply never able to drain because the volume is
/// full — reads `suspended = false` and falls further behind every minute.
/// That state is operationally identical to suspension (ILP keeps ACKing;
/// rows stop becoming visible) and had no detector at all.
///
/// # Why "not falling", not "large"
///
/// This repository has never measured what a normal session's peak lag looks
/// like, and picking an absolute number without that measurement is the
/// exact failure this detector exists to correct. A relative test needs no
/// baseline: a healthy busy table's lag OSCILLATES as apply catches up, so a
/// fall clears the count; a stuck one's never falls. The floor suppresses
/// noise; the absence of a fall is the signal.
///
/// CORRECTED 2026-09-08 by a hostile re-read: this paragraph said "a stuck
/// one's only rises", which reads as a test for STRICT growth. The code has
/// always tested NON-DECREASING (`if lag < entry.last_lag` resets, so
/// `lag == last_lag` counts), and that is the behaviour worth keeping rather
/// than the sentence: a lag pinned FLAT at 27,000 txns above the floor is a
/// backlog that never drains, and every row inside it is un-queryable for as
/// long as it holds. For the thing this signal feeds -- shedding order-book
/// writes so apply can catch up -- flat and rising call for the identical
/// response, and treating flat as healthy would have withheld it exactly when
/// the backlog had stopped moving. Only the wording was wrong, and it was
/// wrong in the direction that would have prompted someone to "fix" the code
/// toward less protection.
///
/// Pure and allocation-free per observation apart from the map itself, which
/// is bounded by the table count (~30 in this product). Edge-latched: a
/// table that stays stuck emits once, not once per minute.
#[derive(Debug, Default)]
pub struct WalLagTracker {
    /// Per table: the last lag seen, how many consecutive polls it has been
    /// non-decreasing above the floor, and whether it has already been
    /// reported for this episode.
    state: std::collections::BTreeMap<String, LagState>,
    /// Plan item W4 review (2026-10-30): set when a table still untrusted
    /// (latched, or held by `watermark_hold`) was dropped from the map by a
    /// complete-view eviction, a partial-view absence streak or a row with no
    /// lag columns. Forgetting a table is not evidence that its lag cleared,
    /// so the watcher reports that probe to the applied watermark as
    /// `Unsafe` ([`Self::take_forgot_untrusted`]).
    forgot_untrusted: bool,
}

/// Per-table lag bookkeeping. Private — the tracker's API is the contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LagState {
    last_lag: i64,
    growing_polls: u32,
    /// Consecutive polls on which the lag FELL (above the floor). The
    /// report latch releases only after [`WAL_APPLY_LAG_RELEASE_POLLS`] of
    /// them — see the constant for why one is not enough.
    falling_polls: u32,
    /// Non-falling polls since the last fall. A counted fall expires after
    /// [`WAL_APPLY_LAG_RELEASE_WINDOW_POLLS`] of them (2026-10-20).
    flat_since_fall: u32,
    /// Consecutive PARTIAL polls on which this table was absent. A complete
    /// poll evicts an absentee at once; a partial one cannot tell absence from
    /// a parse skip, so it waits for [`WAL_LAG_ABSENT_POLLS_TO_EVICT`].
    absent_polls: u32,
    reported: bool,
    /// Consecutive STRICT falls (any non-fall resets): the pre-2026-10-20
    /// release rule, kept for the applied watermark only. See
    /// [`WalLagTracker::untrusted_count`].
    strict_falls: u32,
    /// Set whenever the latch fires; cleared only below the floor or after
    /// [`WAL_APPLY_LAG_RELEASE_POLLS`] strict falls in a row.
    watermark_hold: bool,
    /// Polls since this episode's last page; `None` until it pages, and again
    /// once the lag drops below the floor. See [`WAL_APPLY_LAG_REPAGE_POLLS`].
    polls_since_page: Option<u32>,
}

/// Polls between two pages for the same table inside one episode (one hour at
/// [`WAL_SUSPENSION_POLL_INTERVAL_SECS`]).
///
/// Added 2026-10-20 (second hostile review of the staircase change): uneven
/// steps (a short gap then a gap of six or more polls) release and re-arm on an
/// 8-11 poll period, and every re-arm wrote a WAL-SUSPEND-01 ERROR. The latch
/// still re-arms (the shed and the after-close pass follow it); only the page
/// waits. A table that drops below the floor ends the episode and pages at once
/// next time.
pub const WAL_APPLY_LAG_REPAGE_POLLS: u32 = 60;

/// Consecutive FALLING polls (above the floor) before a latched table is
/// released.
///
/// One fall was the release condition until 2026-09-08, and a hostile review
/// of that showed why it is wrong for a signal that now arms a shed: arming
/// needs five non-decreasing polls, releasing needed one fall of one txn, so
/// ordinary apply jitter — a backlog that oscillates around a plateau —
/// released and re-armed on a ~six-minute period. Each release handed the
/// inline-depth rung back and each re-arm took it again: periodic holes in
/// the order-book capture, on a database that was stuck the whole time.
///
/// Two consecutive falls is the smallest release that jitter cannot produce
/// (up-down-up-down never strings two falls together), while a backlog that
/// is genuinely draining passes it in two minutes. Below the floor still
/// releases at once — that is a recovery, not a fall.
///
/// **⚠ CHANGED 2026-10-20:** "consecutive" now means with no RISE between
/// them; a flat poll neither counts nor resets. Measured in production on
/// 14, 15 and 16 Oct: `market_depth` drained its backlog in 12-txn steps with
/// flat polls between, so two strict falls in a row never happened, the latch
/// held from late morning to 17:15, and the after-close depth pass (which
/// pauses on this latch) wrote nothing on three evenings while the WAL disk
/// filled. Pinned by `a_staircase_drain_with_flat_polls_releases_the_latch`.
pub const WAL_APPLY_LAG_RELEASE_POLLS: u32 = 2;

/// Non-falling polls after which a counted fall no longer counts toward a
/// release (2026-10-20, hostile review of the staircase change).
///
/// Without it, "two falls with no rise between" would release a table that
/// fell once, sat flat for an hour and fell once more: nearly stuck, not
/// draining. Equal to [`WAL_APPLY_LAG_GROWING_POLLS`] on purpose: a staircase
/// whose steps are far enough apart to RE-ARM (five non-decreasing polls) has
/// steps far enough apart that its falls expire, so it stays latched instead
/// of releasing and re-arming in a sawtooth, the 2026-09-08 failure. Live
/// 14-16 Oct the steps came every 3-4 polls, well inside the window.
pub const WAL_APPLY_LAG_RELEASE_WINDOW_POLLS: u32 = WAL_APPLY_LAG_GROWING_POLLS;

/// Consecutive PARTIAL polls a tracked table may be absent from before it is
/// evicted.
///
/// A COMPLETE poll is first-hand evidence about every table the server has,
/// so absence from one evicts immediately. A partial poll — one where the
/// parser skipped a malformed row — cannot distinguish "gone" from "skipped",
/// which is why the first draft of the eviction (same day) refused to evict
/// on a partial view at all. That left a hole its own review found: ONE
/// permanently-malformed row (the 2026-08-26 class) makes EVERY poll partial,
/// and a latched table that was then dropped or renamed could never be evicted
/// — so the eviction did not work on exactly the drift it was written for.
///
/// Symmetric with the arming window: a table missing from as many consecutive
/// polls as it took to latch it is not being skipped by a flaky row, it is
/// gone.
pub const WAL_LAG_ABSENT_POLLS_TO_EVICT: u32 = WAL_APPLY_LAG_GROWING_POLLS;

impl WalLagTracker {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed one poll's rows. Returns the tables that crossed into the
    /// growing-lag condition ON THIS POLL, each with its current lag.
    ///
    /// A table already reported stays silent until its lag actually falls,
    /// which clears the latch (Rule 4: edge-triggered alerts).
    ///
    /// This is the COMPLETE-view form. A partial parse must go through
    /// [`Self::observe_with_completeness`] instead, or a table that vanished
    /// only because its row failed to parse stays latched forever -- see the
    /// note there.
    pub fn observe(&mut self, rows: &[WalTableRow]) -> Vec<(String, i64)> {
        self.observe_with_completeness(rows, true)
    }

    /// Feed one SUCCESSFUL but possibly PARTIAL poll's rows.
    ///
    /// `complete` is false when the parse skipped one or more malformed rows.
    ///
    /// # Why absence must evict on a COMPLETE view
    ///
    /// Before 2026-09-08 this map had no removal site at all -- `grep` for
    /// `.remove` / `.retain` / `.clear` across this file returned zero. A
    /// table latched `reported = true` that then stopped appearing in `rows`
    /// (dropped, renamed, or lost to the parse-skip path this module already
    /// documents happening on 2026-08-26) kept [`Self::reported_count`] at
    /// one or more for the PROCESS LIFETIME. That count is now the input to
    /// the ingest shed, so a single stale name pinned depth shedding on for
    /// the rest of the session with nothing anywhere saying why -- a shed
    /// that cannot be handed back is strictly worse than one that never
    /// armed, because it silently costs order-book capture on a healthy box.
    ///
    /// The sibling [`WalSuspensionTracker`] never had this problem: it
    /// rebuilds its whole set every poll, so absence clears itself. This
    /// tracker accumulates instead, which is what makes an explicit eviction
    /// necessary.
    ///
    /// # Why it must NOT evict on a PARTIAL view
    ///
    /// Identical reasoning to the sibling's falling edge: on a partial poll,
    /// absence is SILENCE, not a report. Evicting there would clear the latch
    /// of a genuinely-stuck table on the very drift that made the view
    /// partial, and the next poll would re-arm it from zero -- turning a
    /// latched episode into a five-minute sawtooth that never reaches the
    /// shed it was built to trigger.
    pub fn observe_with_completeness(
        &mut self,
        rows: &[WalTableRow],
        complete: bool,
    ) -> Vec<(String, i64)> {
        let present: std::collections::HashSet<&str> =
            rows.iter().map(|r| r.name.as_str()).collect();
        if complete {
            // A complete view is first-hand evidence about every table the
            // server has. A tracked name missing from it no longer exists,
            // so its latch is stale by construction.
            let mut forgot = false;
            self.state.retain(|name, entry| {
                let keep = present.contains(name.as_str());
                forgot |= !keep && (entry.reported || entry.watermark_hold);
                keep
            });
            self.forgot_untrusted |= forgot;
        } else {
            let mut forgot = false;
            // A partial view cannot tell "gone" from "skipped". Count the
            // absence instead of acting on it, and evict only once it has
            // outlasted the arming window — see WAL_LAG_ABSENT_POLLS_TO_EVICT.
            self.state.retain(|name, entry| {
                if present.contains(name.as_str()) {
                    return true;
                }
                entry.absent_polls = entry.absent_polls.saturating_add(1);
                let keep = entry.absent_polls < WAL_LAG_ABSENT_POLLS_TO_EVICT;
                forgot |= !keep && (entry.reported || entry.watermark_hold);
                keep
            });
            self.forgot_untrusted |= forgot;
        }
        self.observe_inner(rows)
    }

    /// True when a 2xx poll came back with ZERO rows while at least one table
    /// is latched as stuck OR still holds `watermark_hold` (`untrusted_count() > 0`).
    ///
    /// The lag-tracker twin of [`WalSuspensionTracker::is_suspicious_empty`],
    /// and it was missing until 2026-09-08: an empty dataset is a legitimate
    /// answer before any table exists, but a server that is mid-restart also
    /// answers 2xx with nothing — and with eviction on a complete view, that
    /// one poll would evict every latch (and every `watermark_hold`), publish
    /// zero stuck tables, hand the shed back, and let the applied watermark
    /// trust acks prematurely. The caller skips the poll instead, so both
    /// `reported` and `watermark_hold` survive until a poll that actually names
    /// the tables.
    #[must_use]
    pub fn is_suspicious_empty(&self, rows: &[WalTableRow]) -> bool {
        rows.is_empty() && self.untrusted_count() > 0
    }

    fn observe_inner(&mut self, rows: &[WalTableRow]) -> Vec<(String, i64)> {
        let mut fired = Vec::new();
        for row in rows {
            let (Some(seq), Some(writer)) = (row.sequencer_txn, row.writer_txn) else {
                // The diagnostic columns are optional by design (the query is
                // `select *` precisely so a server rename degrades rather than
                // errors). No lag reading means no lag verdict — never a
                // fabricated zero.
                //
                // And never a fabricated STUCK either. Until 2026-09-08 this
                // arm left the table's existing entry untouched, so a table
                // that had latched and then lost its lag columns to a server
                // rename stayed `reported = true` for the process lifetime:
                // present on every poll (so never evicted), unreadable on
                // every poll (so never released), and holding the ingest shed
                // armed with nothing anywhere saying why. Unknown is not
                // stuck. The entry is dropped and rebuilt from the next poll
                // that carries a reading.
                if self
                    .state
                    .remove(&row.name)
                    .is_some_and(|gone| gone.reported || gone.watermark_hold)
                {
                    self.forgot_untrusted = true;
                }
                continue;
            };
            let lag = seq.saturating_sub(writer);
            // A CAP, because "bounded by the table count" is caller convention,
            // not a bound — the exact wording class CLAUDE.md's own table
            // records as insufficient for `oms/engine` and `order_runtime`.
            // `row.name` is server-supplied, so a QuestDB that starts reporting
            // per-partition or per-WAL-segment names would grow this map for
            // the process lifetime with nothing to stop it.
            //
            // Refusal is the right shape here, unlike the position map: a table
            // this tracker never admits simply has no lag verdict, which the
            // `continue` above already treats as "no reading, never a
            // fabricated zero". Nothing is lost that was ever held.
            if !self.state.contains_key(&row.name) && self.state.len() >= MAX_LAG_TRACKED_TABLES {
                metrics::counter!("tv_wal_lag_tracker_refused_total").increment(1);
                let n = LAG_REFUSED_SEEN
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                    .saturating_add(1);
                if n.is_power_of_two() {
                    warn!(
                        table = %row.name,
                        tracked = self.state.len(),
                        max = MAX_LAG_TRACKED_TABLES,
                        occurrences = n,
                        "WAL lag tracker is FULL — refusing a new table; it gets no \
                         growing-lag verdict. Already-tracked tables are unaffected."
                    );
                }
                continue;
            }
            let entry = self.state.entry(row.name.clone()).or_insert(LagState {
                last_lag: lag,
                growing_polls: 0,
                falling_polls: 0,
                flat_since_fall: 0,
                absent_polls: 0,
                reported: false,
                strict_falls: 0,
                watermark_hold: false,
                polls_since_page: None,
            });
            // Named on this poll, so any partial-view absence streak ends.
            entry.absent_polls = 0;

            if lag < WAL_APPLY_LAG_MIN_TXN {
                // Below the floor is the healthy state: reset everything,
                // including the report latch, so a genuine second episode
                // pages again.
                entry.growing_polls = 0;
                entry.falling_polls = 0;
                entry.flat_since_fall = 0;
                entry.reported = false;
                entry.strict_falls = 0;
                entry.watermark_hold = false;
                entry.polls_since_page = None;
                entry.last_lag = lag;
                continue;
            }

            if let Some(polls) = entry.polls_since_page.as_mut() {
                *polls = polls.saturating_add(1);
            }
            if lag < entry.last_lag {
                entry.strict_falls = entry.strict_falls.saturating_add(1);
                if entry.strict_falls >= WAL_APPLY_LAG_RELEASE_POLLS {
                    entry.watermark_hold = false;
                }
            } else {
                entry.strict_falls = 0;
            }

            if lag < entry.last_lag {
                // Apply is catching up. Not the condition — but ONE fall is
                // not a release either, see WAL_APPLY_LAG_RELEASE_POLLS.
                entry.growing_polls = 0;
                entry.flat_since_fall = 0;
                entry.falling_polls = entry.falling_polls.saturating_add(1);
                if entry.falling_polls >= WAL_APPLY_LAG_RELEASE_POLLS {
                    entry.reported = false;
                    // A release starts the count over, so a later re-arm needs
                    // two fresh falls of its own (hostile review 2026-10-20).
                    entry.falling_polls = 0;
                }
            } else {
                // Only a RISE ends a drain. A flat poll is not a fall, but it
                // is not a rise either (2026-10-20): QuestDB applies a deep
                // backlog in steps (live 14-16 Oct: down 12 txn, flat, flat,
                // down 12 txn), and resetting on every flat kept a draining
                // table latched from 11:15 to 17:15, which paused the
                // after-close depth pass all evening. Jitter (down, up, down,
                // up) still never releases, and a flat poll still counts
                // toward ARMING, so a table stuck flat stays latched.
                if lag > entry.last_lag {
                    entry.falling_polls = 0;
                    entry.flat_since_fall = 0;
                } else {
                    entry.flat_since_fall = entry.flat_since_fall.saturating_add(1);
                    if entry.flat_since_fall >= WAL_APPLY_LAG_RELEASE_WINDOW_POLLS {
                        // A fall that long ago says nothing about draining now.
                        entry.falling_polls = 0;
                    }
                }
                entry.growing_polls = entry.growing_polls.saturating_add(1);
            }
            entry.last_lag = lag;

            if entry.growing_polls >= WAL_APPLY_LAG_GROWING_POLLS && !entry.reported {
                entry.reported = true;
                // Falls counted before the latch fired do not count toward
                // releasing it (hostile review 2026-10-20).
                entry.falling_polls = 0;
                entry.watermark_hold = true;
                let page_due = entry
                    .polls_since_page
                    .is_none_or(|polls| polls >= WAL_APPLY_LAG_REPAGE_POLLS);
                if page_due {
                    entry.polls_since_page = Some(0);
                    fired.push((row.name.clone(), lag));
                }
            }
        }
        fired
    }

    /// Tables currently latched as growing — exposed for tests and for the
    /// startup log line.
    /// How many distinct tables the lag map currently holds. Exists so the
    /// cap above is assertable — a ceiling nothing can observe is a promise,
    /// not a bound.
    #[must_use]
    pub fn tracked_len(&self) -> usize {
        self.state.len()
    }

    /// The table names the lag map currently holds.
    ///
    /// Exists so the cap's REFUSAL is assertable by identity and not only by
    /// count: a map that evicted an incumbent to admit a newcomer has the
    /// same `tracked_len` as one that refused the newcomer, and those are
    /// opposite behaviours.
    pub fn tracked_names(&self) -> impl Iterator<Item = &str> {
        self.state.keys().map(String::as_str)
    }

    #[must_use]
    pub fn reported_count(&self) -> usize {
        self.state.values().filter(|s| s.reported).count()
    }

    /// Tables whose ILP acks the applied watermark must not trust yet: latched,
    /// or released by the 2026-10-20 staircase rule but not yet by the older,
    /// stricter one (two falls in a row, or below the floor).
    ///
    /// Added 2026-10-20 (second hostile review): the staircase rule releases a
    /// table that still has thousands of transactions unapplied, which is right
    /// for the shed and the after-close pass (they must run for the backlog to
    /// drain) and wrong for the watermark, which would treat those acks as
    /// applied and let the replay settle step archive segments early. So the
    /// watermark keeps exactly the release rule it had before.
    #[must_use]
    pub fn untrusted_count(&self) -> usize {
        self.state
            .values()
            .filter(|s| s.reported || s.watermark_hold)
            .count()
    }

    /// [`Self::untrusted_count`] over the candle tables alone.
    fn untrusted_candle_count(&self) -> usize {
        self.state
            .iter()
            .filter(|(name, s)| is_candle_table(name) && (s.reported || s.watermark_hold))
            .count()
    }

    /// Whether a still-untrusted table was dropped from the map since the
    /// last call, clearing the flag (plan item W4 review, 2026-10-30). The
    /// watcher calls it once per parsed poll, after `observe_with_completeness`.
    /// O(1).
    pub fn take_forgot_untrusted(&mut self) -> bool {
        std::mem::take(&mut self.forgot_untrusted)
    }
}

/// One probe attempt: GET `/exec?query=select * from wal_tables()` via the
/// shared probe client, parse defensively, return rows or a typed failure.
///
/// Client-build failure (HTTP-CLIENT-01) is handled INSIDE: it logs the
/// typed `error!` + increments the site counter and maps to
/// [`WalProbeFailure::Http`] so the caller's skip-tick semantics are
/// uniform. Never panics.
// TEST-EXEMPT: thin I/O shell — the pure parse core (`parse_wal_tables_response`) and the edge machine (`WalSuspensionTracker`) are fully unit-tested; this fn needs a live QuestDB to exercise and is covered by the first live boot (honest live-unverified note in the plan).
async fn probe_wal_tables(base_url: &str) -> Result<(Vec<WalTableRow>, usize), WalProbeFailure> {
    let client = match crate::http_client::shared_probe_client() {
        Ok(client) => client,
        Err(err) => {
            error!(
                error = %err,
                code = ErrorCode::HttpClient01BuildFailed.code_str(),
                "HTTP-CLIENT-01 reqwest client build failed — WAL-suspension probe skipped this tick"
            );
            metrics::counter!("tv_http_client_build_failed_total", "site" => "wal_suspension_probe")
                .increment(1);
            return Err(WalProbeFailure::Http);
        }
    };
    // PER-REQUEST timeout override, not the shared client's 2 seconds.
    //
    // MEASURED on the live box 2026-08-28, mid-session:
    // `tv_wal_suspension_probe_failed_total{reason="http"} = 13` while the
    // identical query answered correctly when issued by hand with a longer
    // allowance, and `tv_questdb_wal_apply_lag_max` read 1,014 -- QuestDB was
    // busy, not broken.
    //
    // The shared client's 2 s is right for what it was sized against, and its
    // own doc says so: "a single probe must never stretch the 5s
    // pool-watchdog / 10s SLO scheduler ticks". This probe is neither. It runs
    // once every 60 seconds on a cold path, so a 2 s bound converts "the
    // database is under load" into "we do not know whether any table is
    // suspended" -- and that fires an alarm about OUR impatience rather than
    // about the database.
    //
    // That matters more than an ordinary false page, because of what the
    // gauge means: a WAL-suspended table keeps ACKing ILP writes and silently
    // does not apply them, so every writer reports success while the rows are
    // not there. This probe is the ONLY thing that can see it. A probe that
    // gives up early does not fail safe -- it goes blind exactly when the
    // database is loaded, which is precisely when a table is most likely to
    // suspend.
    //
    // Raising the bound hides nothing: the probe still returns a typed
    // failure and still counts it if the query genuinely cannot complete. It
    // removes only the failures we caused ourselves. Ten seconds is still 6x
    // inside the 60 s cadence, so a slow probe can never overlap the next one.
    let timeout_secs = if cfg!(test) {
        60
    } else {
        WAL_PROBE_REQUEST_TIMEOUT_SECS
    };
    let resp = match client
        .get(base_url)
        .timeout(Duration::from_secs(timeout_secs))
        .send()
        .await
    {
        Ok(resp) => resp,
        Err(err) => {
            // Server down/unreachable — BOOT-01/02 + tv_questdb_connected
            // own that page; here it is only a probe-failed count.
            debug!(?err, "WAL-suspension probe network error — skipping tick");
            return Err(WalProbeFailure::Http);
        }
    };
    if !resp.status().is_success() {
        debug!(status = %resp.status(), "WAL-suspension probe non-2xx — skipping tick");
        return Err(WalProbeFailure::Status);
    }
    // Honest boundary (2026-07-10 security-review LOW, accepted): no
    // explicit body-size cap — QuestDB is operator-controlled internal
    // infra on the Docker network (not a vendor endpoint like the CSV
    // downloader's 50 MB-capped fetch), wal_tables() returns ~30 tiny
    // rows, and the shared client's 2s timeout bounds the wall clock.
    let body: Value = match resp.json().await {
        Ok(body) => body,
        Err(err) => {
            debug!(?err, "WAL-suspension probe body was not JSON");
            return Err(WalProbeFailure::Parse);
        }
    };
    parse_wal_tables_response(&body)
}

/// The applied watermark's verdict on one parsed poll (plan item W4,
/// 2026-10-30): `Clean` when every row parsed, none is suspended and no table
/// is latched untrusted; `LagOnly` when the only fault is a table latched
/// untrusted for apply lag; `Unsafe` for any unparsed row or suspended table,
/// and for a poll on which the lag tracker dropped a table it still did not
/// trust (`forgot_untrusted`, review 2026-10-30): an empty or partial reply
/// from a restarting QuestDB evicts the latch without the lag having cleared,
/// and a confirmation built on that would trim a stretch still unapplied.
/// O(1).
#[must_use]
pub(crate) const fn probe_verdict(
    skipped_rows: usize,
    currently_suspended: usize,
    untrusted_tables: usize,
    forgot_untrusted: bool,
) -> crate::wal_applied_watermark::ProbeVerdict {
    use crate::wal_applied_watermark::ProbeVerdict;
    if skipped_rows != 0 || currently_suspended != 0 || forgot_untrusted {
        ProbeVerdict::Unsafe
    } else if untrusted_tables != 0 {
        ProbeVerdict::LagOnly
    } else {
        ProbeVerdict::Clean
    }
}

/// Whether `name` is one of the sealed-candle tables.
fn is_candle_table(name: &str) -> bool {
    name.starts_with("candles_")
}

/// [`probe_verdict`] for the candle tables alone (2026-12-24): a table of
/// another kind that lags, is suspended or has no numbers does not count. A
/// row that did not parse still does (it may be a candle table), and so does
/// an empty reply. O(tables).
fn candle_probe_verdict(
    rows: &[WalTableRow],
    skipped_rows: usize,
    untrusted_candle_tables: usize,
    forgot_untrusted: bool,
) -> crate::wal_applied_watermark::ProbeVerdict {
    if rows.is_empty() {
        return crate::wal_applied_watermark::ProbeVerdict::Unsafe;
    }
    let candles = || rows.iter().filter(|r| is_candle_table(&r.name));
    let unreadable = candles()
        .filter(|r| r.writer_txn.is_none() || r.sequencer_txn.is_none())
        .count();
    probe_verdict(
        skipped_rows.saturating_add(unreadable),
        candles().filter(|r| r.suspended).count(),
        untrusted_candle_tables,
        forgot_untrusted,
    )
}

/// Emit the growing-lag lines. One `error!` per table per episode.
///
/// Reuses `WAL-SUSPEND-01` deliberately rather than minting a new code: the
/// operator-facing condition is identical ("rows are being ACKed and are not
/// becoming visible") and the remediation starts at the same place (`df -h`,
/// then the QuestDB logs). The `source` field is what separates the two on
/// triage.
///
/// CORRECTED 2026-12-24: this said the existing metric filter pages on it. The
/// `wal-suspend-01` filter was removed on 2026-11-11 (Quote 53), so this line
/// reaches the log only.
// TEST-EXEMPT: pure log/metric side effects over the fully-tested WalLagTracker output; no branch here is reachable without a verdict the tracker tests already pin.
fn emit_wal_lag(fired: &[(String, i64)]) {
    for (name, lag) in fired {
        let table = capture_rest_error_body(name);
        error!(
            code = ErrorCode::WalSuspend01TableSuspended.code_str(),
            source = "apply_lag_growing",
            table = %table,
            txn_lag = *lag,
            growing_polls = WAL_APPLY_LAG_GROWING_POLLS,
            "WAL-SUSPEND-01: QuestDB table WAL apply has fallen {lag} transactions \
             behind and has NOT caught up for {WAL_APPLY_LAG_GROWING_POLLS} consecutive \
             polls. The table is NOT flagged `suspended` — ingestion keeps ACKing rows \
             while they stop becoming visible, which is the same operator-visible \
             failure with none of the same warning. Typical cause is a full or saturated \
             volume: check `df -h /data` FIRST, then the QuestDB logs. Do NOT resume or \
             restart into a still-full disk. Runbook: docs/error-runbooks/wal-suspension-error-codes.md"
        );
    }
}

/// Emit the metrics + logs implied by one observation delta. Separated
/// from the tracker so the state machine stays pure.
// TEST-EXEMPT: pure metric/log side effects over the fully-tested WalSuspensionDelta; no branch here is reachable without a delta the tracker tests already pin.
fn emit_wal_delta(delta: &WalSuspensionDelta) {
    metrics::gauge!("tv_questdb_wal_suspended_tables").set(delta.currently_suspended as f64);
    for row in &delta.newly_suspended {
        let lag = match (row.sequencer_txn, row.writer_txn) {
            (Some(seq), Some(writer)) => seq.saturating_sub(writer),
            _ => -1, // unknown
        };
        // Server-controlled text: sanitize + truncate (≤300 chars,
        // control-chars stripped, credential/JWT-redacted) before it
        // reaches a log line. `capture_rest_error_body` is reused here
        // beyond its Dhan-REST origin — its control-char strip + bound is
        // exactly the log-injection defense these fields need. The table
        // NAME is sanitized too (2026-07-10 security-review MEDIUM): a
        // crafted table name with newlines/ANSI escapes must not forge
        // lines in the text-formatted sinks.
        let table = capture_rest_error_body(&row.name);
        let error_tag = capture_rest_error_body(row.error_tag.as_deref().unwrap_or(""));
        let error_message = capture_rest_error_body(row.error_message.as_deref().unwrap_or(""));
        error!(
            code = ErrorCode::WalSuspend01TableSuspended.code_str(),
            table = %table,
            error_tag = %error_tag,
            error_message = %error_message,
            writer_txn = row.writer_txn.unwrap_or(-1),
            sequencer_txn = row.sequencer_txn.unwrap_or(-1),
            txn_lag = lag,
            "WAL-SUSPEND-01: QuestDB table WAL apply is SUSPENDED — ILP keeps \
             ACKing rows but they silently stop becoming visible/applied. \
             The app sends `ALTER TABLE <table> RESUME WAL` itself, at most 3 \
             times, and only once the disk is roomy again (a resume into a \
             still-broken disk replays the failure). If the table stays \
             suspended: find the cause (disk full? apply error?), then run it \
             by hand. Runbook: docs/error-runbooks/wal-suspension-error-codes.md"
        );
    }
    for name in &delta.recovered {
        info!(
            table = %capture_rest_error_body(name),
            "WAL-SUSPEND-01 recovery: table WAL apply is no longer suspended \
             (resumed, caught up, or no longer reported by wal_tables())"
        );
    }
}

/// Spawn the 60s WAL-suspension probe loop. Callers use the SUPERVISED
/// wrapper [`spawn_supervised_wal_suspension_watcher`]; this inner fn is
/// separate so the supervisor can respawn it (house DISK-WATCHER-01 /
/// resource-monitor shape).
// TEST-EXEMPT: tokio task spawn — the pure parse + tracker cores are fully unit-tested; the supervisor keep-running guard below exercises the spawn chain.
pub fn spawn_wal_suspension_watcher(questdb: QuestDbConfig) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let base_url = format!(
            "http://{}:{}/exec?query={}",
            questdb.host, questdb.http_port, WAL_TABLES_QUERY_URLENCODED
        );
        // Seed every probe-failure reason before the first poll.
        //
        // This watcher feeds `tv_questdb_wal_suspended_tables`, which HAS a
        // live alarm. Rule §2.3h shipped this counter specifically so that
        // alarm is not "alarming a lie" — a gauge reading a confident 0 while
        // its producer fails open. A 2026-08-29 sweep found the counter itself
        // had never published: the agent drops the first sample of an unseen
        // series, so the first probe failure — the one that makes the gauge
        // untrustworthy — was guaranteed invisible.
        //
        // All five reasons, because the delta is computed per LABEL SET.
        for reason in [
            "http",
            "status",
            "parse",
            "missing_column",
            "all_rows_skipped",
        ] {
            metrics::counter!("tv_wal_suspension_probe_failed_total", "reason" => reason)
                .increment(0);
        }
        metrics::counter!(apply_stall::WAL_APPLY_STALLED_COUNTER).increment(0);
        info!(
            interval_secs = WAL_SUSPENSION_POLL_INTERVAL_SECS,
            "WAL-suspension watcher started (per-table wal_tables() probe)"
        );
        let mut tracker = WalSuspensionTracker::new();
        let mut lag_tracker = WalLagTracker::new();
        let mut stall_tracker = apply_stall::WalApplyStallTracker::new();
        let mut resume_ledger = crate::wal_auto_resume::ResumeLedger::new();
        // Edge-latch for parse/schema failures so a server-version drift
        // is loud ONCE per contiguous failure run, not every 60s forever.
        let mut schema_warned = false;
        // The same latch for polls whose tables carry no apply numbers.
        let mut numbers_warned = false;
        // Consecutive failed probes, and whether the BLIND state has already
        // been announced for this run of failures.
        let mut consecutive_probe_failures: u32 = 0;
        let mut blind_announced = false;
        let mut ticker =
            tokio::time::interval(Duration::from_secs(WAL_SUSPENSION_POLL_INTERVAL_SECS));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            // Plan item 4: one beat per pass; a pass stuck past three cadences
            // reads as missed on tv_task_heartbeat_missed_total.
            crate::task_heartbeat::beat(crate::task_heartbeat::WatchedTask::WalSuspensionWatcher);
            // PR W review round 7: the marks a clean reply vouches for are
            // the ones before the query left, not after it came back.
            let probe_basis = crate::wal_applied_watermark::applied_watermark().probe_basis();
            match probe_wal_tables(&base_url).await {
                Ok((rows, skipped)) => {
                    schema_warned = false;
                    if blind_announced {
                        info!(
                            failures = consecutive_probe_failures,
                            "WAL-suspension probe recovered — suspension monitoring is \
                             sighted again and the gauge is a live reading once more"
                        );
                    }
                    consecutive_probe_failures = 0;
                    blind_announced = false;
                    if tracker.is_suspicious_empty(&rows) {
                        // 2xx with an EMPTY dataset while tables are
                        // latched suspended = server mid-start, not a
                        // mass recovery — skip so the latch survives
                        // (2026-07-10 hostile-review LOW: clearing here
                        // would fake a recovery info! + re-page later).
                        // Wave-27: still inform applied_watermark of Unsafe so
                        // W4 ParkedConfirm cannot treat an empty restart poll
                        // as a clean LagOnly episode.
                        crate::wal_applied_watermark::applied_watermark()
                            .note_questdb_probe_verdict(
                                crate::wal_applied_watermark::ProbeVerdict::Unsafe,
                                probe_basis,
                            );
                        // An empty reply says nothing about the backlog
                        // either (2026-12-24): unknown, not the last number.
                        emit_wal_apply_lag_gauge(None);
                        backlog_detail::publish_slowest_table(None);
                        tickvault_common::ingest_shed::publish_wal_apply_lag_unknown();
                        debug!(
                            latched = tracker.currently_suspended(),
                            "wal_tables() returned zero rows while tables \
                             are latched suspended — treating as a \
                             suspicious transient, latch preserved"
                        );
                        continue;
                    }
                    if skipped > 0 {
                        // Loud, and NOT a probe failure: the rows that DID
                        // parse are real and their rising edges must still
                        // fire. What the count buys is the refusal to read a
                        // table missing from a partial view as recovered.
                        warn!(
                            skipped,
                            parsed = rows.len(),
                            "wal_tables() rows failed to parse -- this poll is a \
                             PARTIAL view, so no table will be reported \
                             recovered from it"
                        );
                    }
                    let delta = tracker.observe_with_completeness(&rows, skipped == 0);
                    emit_wal_delta(&delta);
                    // The 2026-08-25 gap: a table can stop applying rows
                    // WITHOUT the `suspended` flag ever being set, and that
                    // is the state that actually happened. See
                    // `WalLagTracker` for why the signal is relative (a lag
                    // that will not fall) rather than absolute magnitude.
                    // The GAUGE fires every poll (the number an operator asks for
                    // mid-incident); the latch below fires only after a sustained
                    // non-falling window and so cannot answer "how far behind now".
                    // 2026-12-24: unknown whenever this poll could not read
                    // both numbers of every table, never a zero.
                    let lag_reading = apply_lag_reading(&rows, skipped == 0);
                    emit_wal_apply_lag_gauge(lag_reading);
                    backlog_detail::publish_slowest_table(
                        lag_reading.and_then(|_| backlog_detail::slowest_table(&rows)),
                    );
                    if !rows.is_empty() {
                        apply_stall::log_stall_delta(&stall_tracker.observe(&rows, skipped == 0));
                    }
                    // Quote 31: the after-close work reads the backlog SIZE.
                    // Only a complete view is a measurement; a partial poll
                    // could hide the worst table, so it reads as unknown.
                    // An empty reply (QuestDB mid-restart) names no table, so it
                    // is not a reading of zero either.
                    if let Some(max_lag) = lag_reading {
                        tickvault_common::ingest_shed::publish_wal_apply_lag_max(
                            max_lag,
                            delta.currently_suspended,
                        );
                    } else {
                        tickvault_common::ingest_shed::publish_wal_apply_lag_unknown();
                    }
                    let unreadable = tables_without_apply_numbers(&rows);
                    if unreadable > 0 && !numbers_warned {
                        warn!(
                            code = ErrorCode::WalSuspend01TableSuspended.code_str(),
                            source = "apply_numbers_missing",
                            tables = unreadable,
                            "QuestDB did not report writerTxn / sequencerTxn for \
                             {unreadable} table(s), so how far behind the database is \
                             reads UNKNOWN, and no write is trusted as applied until \
                             the numbers come back. Did a QuestDB upgrade rename them?"
                        );
                    }
                    numbers_warned = unreadable > 0;
                    if lag_tracker.is_suspicious_empty(&rows) {
                        // The lag twin of the suspension check above: an
                        // empty 2xx while tables are latched stuck is a
                        // server mid-restart, not a mass recovery. Skipping
                        // keeps the latch AND the published count standing,
                        // so the shed is not handed back on a poll that saw
                        // nothing.
                        // Wave-27: downgrade episode_lag_only via Unsafe so W4
                        // ParkedConfirm cannot advance HWM across a restart.
                        crate::wal_applied_watermark::applied_watermark()
                            .note_questdb_probe_verdict(
                                crate::wal_applied_watermark::ProbeVerdict::Unsafe,
                                probe_basis,
                            );
                        debug!(
                            latched = lag_tracker.reported_count(),
                            untrusted = lag_tracker.untrusted_count(),
                            "wal_tables() returned zero rows while tables are latched \
                             as lagging or untrusted — treating as a suspicious transient, \
                             latch preserved"
                        );
                        continue;
                    }
                    let growing = lag_tracker.observe_with_completeness(&rows, skipped == 0);
                    // The join to the ingest shed gate.
                    //
                    // Published on EVERY parsed poll, not only when a table
                    // fires: the shed loop needs the LEVEL (how many tables
                    // are stuck right now), and `observe` returns the EDGE
                    // (which crossed on this poll). Reading the edge would
                    // report zero on every poll of a sustained backlog, which
                    // is precisely the state the gate exists to act on.
                    //
                    // Deliberately NOT published on a failed probe: the
                    // `continue` arms above leave the previous value standing
                    // rather than writing a fabricated zero, so a database we
                    // cannot reach never reads as a database that is healthy
                    // — until the probe goes BLIND, at which point the Err arm
                    // below publishes zero, because five minutes of no
                    // evidence is not evidence of a backlog either.
                    tickvault_common::ingest_shed::publish_wal_apply_lag_growing(
                        lag_tracker.reported_count(),
                    );
                    emit_wal_lag(&growing);
                    // The applied watermark must not trust an ILP ack from a
                    // table that is suspended, lagging, or invisible: such an
                    // ack is the 2026-08-25 lie (rows ACKed, never applied),
                    // and a watermark that believed it would archive WAL
                    // segments unread. Clean = every row parsed, none
                    // suspended, no table LATCHED as lagging, nor released by
                    // the 2026-10-20 staircase rule alone (`untrusted_count`).
                    //
                    // The LEVEL, not the edge. Until 2026-09-08 this read
                    // `growing.is_empty()` — the tables that crossed on THIS
                    // poll — so on every poll after the one that latched, the
                    // watermark was told the database was clean while the
                    // backlog stood exactly where it was. An ack trusted on
                    // such a poll archives frames that were never applied.
                    //
                    // W4 (2026-10-30): the verdict also says whether the only
                    // fault is apply lag, so an episode that never saw worse
                    // can have its parked acks confirmed once the lag clears.
                    let forgot = lag_tracker.take_forgot_untrusted();
                    let verdict = if rows.is_empty() {
                        crate::wal_applied_watermark::ProbeVerdict::Unsafe
                    } else {
                        probe_verdict(
                            // A table with no numbers is as unknown as a row
                            // that did not parse (2026-12-24).
                            skipped.saturating_add(unreadable),
                            delta.currently_suspended,
                            lag_tracker.untrusted_count(),
                            forgot,
                        )
                    };
                    let candles = candle_probe_verdict(
                        &rows,
                        skipped,
                        lag_tracker.untrusted_candle_count(),
                        forgot,
                    );
                    crate::wal_applied_watermark::applied_watermark().note_questdb_probe_verdicts(
                        verdict,
                        candles,
                        probe_basis,
                    );
                    // DA-13c: archive acked replay segments once they are past
                    // the durability lag and two clean probes. A few renames at
                    // most, off the runtime worker and bounded by a hard timeout
                    // so wedged disk I/O never stalls watcher heartbeats; a join
                    // or timeout error only defers. Never settle on an empty
                    // `wal_tables()` poll (QuestDB mid-restart): no table was
                    // observed healthy.
                    if !rows.is_empty() {
                        if let Some(guard) = BlockingInFlightGuard::try_acquire(&PROMOTE_IN_FLIGHT)
                        {
                            match tokio::time::timeout(
                                Duration::from_secs(WAL_WATCHER_BLOCKING_IO_TIMEOUT_SECS),
                                tokio::task::spawn_blocking(move || {
                                    let _guard = guard;
                                    crate::wal_replay_settle::promote_settled_now()
                                }),
                            )
                            .await
                            {
                                Ok(Ok(_)) => {}
                                Ok(Err(err)) => {
                                    warn!(
                                        error = %err,
                                        "WAL replay settle step did not run this probe"
                                    );
                                }
                                Err(_) => {
                                    warn!(
                                        timeout_secs = WAL_WATCHER_BLOCKING_IO_TIMEOUT_SECS,
                                        "WAL replay settle step timed out on slow/wedged disk — deferring to next probe"
                                    );
                                }
                            }
                        } else {
                            warn!(
                                "WAL replay settle step still in flight from a prior probe — skipping duplicate blocking task"
                            );
                        }
                    }
                    // Attempt recovery, CONDITIONALLY. The module header
                    // above says a resume is an operator decision because it
                    // "can replay into a still-broken disk" — which is right,
                    // and is exactly what `attempt_auto_resume` checks before
                    // issuing anything. It refuses on a tight disk, refuses on
                    // an unmeasurable one, and hands back to the operator
                    // after a bounded number of tries.
                    for table in &delta.recovered {
                        resume_ledger.clear(table);
                    }
                    attempt_auto_resume(&questdb, &rows, &mut resume_ledger).await;
                }
                Err(failure) => {
                    // A probe that cannot see is not a clean probe: park the
                    // watermark's acks until it can (see the Ok arm).
                    crate::wal_applied_watermark::applied_watermark().note_questdb_probe(false);
                    // A failed probe leaves the gauge holding its last value.
                    // That is right for one tick and WRONG for an outage: a
                    // stale `0` reads as "no tables suspended" while the
                    // watcher can no longer see anything, which is the
                    // false-OK class this whole module exists to prevent. Past
                    // the threshold the gauge says UNKNOWN instead of lying.
                    //
                    // This is not hypothetical. During the 2026-08-25
                    // disk-full episode QuestDB was under heavy distress; any
                    // probe that failed then left a stale reading behind, and
                    // the only trace was a `debug!` line production logging
                    // does not carry.
                    metrics::counter!(
                        "tv_wal_suspension_probe_failed_total",
                        "reason" => failure.as_str()
                    )
                    .increment(1);
                    consecutive_probe_failures = consecutive_probe_failures.saturating_add(1);
                    if consecutive_probe_failures >= WAL_PROBE_BLIND_AFTER_FAILURES
                        && !blind_announced
                    {
                        blind_announced = true;
                        metrics::gauge!("tv_questdb_wal_suspended_tables")
                            .set(WAL_SUSPENDED_TABLES_GAUGE_BLIND);
                        // The lag gauge went blind with it (2026-12-24): it
                        // used to keep its last number for the whole outage.
                        emit_wal_apply_lag_gauge(None);
                        backlog_detail::publish_slowest_table(None);
                        // The shed gate's count is withdrawn along with the
                        // gauge. A single failed poll leaves the last count
                        // standing (a database we cannot reach is not a
                        // healthy one), but a BLIND probe holding a stale
                        // `>= 1` would pin the inline-depth shed for the
                        // rest of the session on evidence five minutes old
                        // and getting older — a shed nothing can hand back.
                        // `ingest_shed` documents zero as "not measured", and
                        // that is exactly what this is.
                        tickvault_common::ingest_shed::publish_wal_apply_lag_growing(0);
                        tickvault_common::ingest_shed::publish_wal_apply_lag_unknown();
                        error!(
                            code = ErrorCode::WalSuspend01TableSuspended.code_str(),
                            source = "probe_blind",
                            reason = failure.as_str(),
                            consecutive_failures = consecutive_probe_failures,
                            "WAL-SUSPEND-01: the WAL-suspension probe has failed \
                             {consecutive_probe_failures} times in a row — suspension \
                             monitoring is BLIND and the suspended-tables gauge is now \
                             reporting UNKNOWN rather than a stale reading. Tables may be \
                             suspended right now with nothing able to say so. Check that \
                             QuestDB is answering /exec (df -h /data first — a full volume \
                             is the cause that produces both this and real suspensions)."
                        );
                    }
                    if matches!(
                        failure,
                        WalProbeFailure::Parse | WalProbeFailure::MissingColumn
                    ) && !schema_warned
                    {
                        schema_warned = true;
                        warn!(
                            reason = failure.as_str(),
                            "WAL-suspension probe cannot parse wal_tables() — \
                             QuestDB schema drift? Suspension monitoring is \
                             DEGRADED until the parser matches the server \
                             (gauge holds its last value; probe-failed counter \
                             is rising). Down-server errors stay at debug — \
                             BOOT-01/02 own that page."
                        );
                    }
                    // Latch + gauge deliberately untouched: a failed probe
                    // proves nothing about suspension state either way.
                }
            }
        }
    })
}

/// Directory the disk-evidence probe measures.
///
/// The same relative path the disk-pressure loop watches, so the two agree
/// about which volume they are talking about. Measuring a different
/// filesystem than the one that suspended the table would make the resume
/// decision confidently wrong.
const RESUME_DISK_PROBE_PATH: &str = "data";

/// Whether [`RESUME_DISK_PROBE_PATH`] is on the disk QuestDB writes to
/// (2026-12-24).
///
/// On the Linux host the app folder and Docker's volumes share the one root
/// disk. On a Mac, Docker keeps its volumes inside its own virtual disk, so
/// the Mac's free space says nothing about the database's.
const APP_FOLDER_SHARES_THE_DB_DISK: bool = cfg!(not(target_os = "macos"));

/// Pure: what the resume decision may believe about the database's disk. A
/// probe of some other disk is no evidence at all, so the resume waits.
fn resume_disk_evidence(
    probe: &crate::disk_health_watcher::DiskHealthOutcome,
    probe_reads_the_db_disk: bool,
) -> crate::wal_auto_resume::DiskEvidence {
    use crate::disk_health_watcher::DiskHealthOutcome;
    use crate::wal_auto_resume::DiskEvidence;
    match probe {
        DiskHealthOutcome::Ok {
            free_bytes,
            total_bytes,
        } if probe_reads_the_db_disk => DiskEvidence::from_measurement(*free_bytes, *total_bytes),
        _ => DiskEvidence::Unknown,
    }
}

/// Issues `ALTER TABLE … RESUME WAL` for suspended tables whose cause has
/// demonstrably cleared.
///
/// Every refusal is logged with its reason, because "nothing happened" and
/// "we decided not to" are different states and only one of them means the
/// operator should look.
// TEST-EXEMPT: the `statvfs` probe over `resume_suspended_tables`, which the mock-database tests below drive.
async fn attempt_auto_resume(
    questdb: &QuestDbConfig,
    rows: &[WalTableRow],
    ledger: &mut crate::wal_auto_resume::ResumeLedger,
) {
    let suspended: Vec<&WalTableRow> = rows.iter().filter(|r| r.suspended).collect();
    if suspended.is_empty() {
        return;
    }

    // Measured ONCE per poll, not per table: the answer cannot differ between
    // two tables on the same volume.
    // On the blocking pool with a hard timeout: a `statvfs` call can hang on
    // the very volume whose fullness suspended the table (O(1) sweep,
    // 2026-10-03; bounded timeout matches `disk_pressure_boot.rs`).
    let probe = if let Some(guard) = BlockingInFlightGuard::try_acquire(&RESUME_PROBE_IN_FLIGHT) {
        match tokio::time::timeout(
            Duration::from_secs(WAL_WATCHER_BLOCKING_IO_TIMEOUT_SECS),
            tokio::task::spawn_blocking(move || {
                let _guard = guard;
                crate::disk_health_watcher::probe_disk_free_bytes(std::path::Path::new(
                    RESUME_DISK_PROBE_PATH,
                ))
            }),
        )
        .await
        {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(_)) => crate::disk_health_watcher::DiskHealthOutcome::ProbeFailed {
                reason: "probe_task_failed",
            },
            Err(_) => {
                warn!(
                    timeout_secs = WAL_WATCHER_BLOCKING_IO_TIMEOUT_SECS,
                    "WAL auto-resume disk probe timed out on wedged filesystem — treating as unknown"
                );
                crate::disk_health_watcher::DiskHealthOutcome::ProbeFailed {
                    reason: "probe_timed_out",
                }
            }
        }
    } else {
        warn!(
            "WAL auto-resume disk probe still in flight from a prior poll — skipping duplicate blocking task"
        );
        crate::disk_health_watcher::DiskHealthOutcome::ProbeFailed {
            reason: "probe_in_flight",
        }
    };
    let disk = resume_disk_evidence(&probe, APP_FOLDER_SHARES_THE_DB_DISK);
    resume_suspended_tables(questdb, &suspended, disk, ledger).await;
}

/// Acts on each suspended table once, given what the disk looks like.
async fn resume_suspended_tables(
    questdb: &QuestDbConfig,
    suspended: &[&WalTableRow],
    disk: crate::wal_auto_resume::DiskEvidence,
    ledger: &mut crate::wal_auto_resume::ResumeLedger,
) {
    use crate::wal_auto_resume::{ResumeDecision, build_resume_sql};

    for row in suspended {
        match ledger.decide(&row.name, disk) {
            ResumeDecision::Resume { attempt } => {
                let Some(sql) = build_resume_sql(&row.name) else {
                    error!(
                        code = ErrorCode::WalSuspend01TableSuspended.code_str(),
                        table = %row.name,
                        "auto-resume REFUSED: the table name is not a plain identifier, so no \
                         statement was built. Resume it manually and check where that name \
                         came from — wal_tables() should never emit one."
                    );
                    continue;
                };
                let answer = exec_resume(questdb, &sql).await;
                if was_sent(&answer) {
                    backlog_detail::note_resume_attempt();
                }
                match answer {
                    Ok(()) => {
                        metrics::counter!("tv_wal_auto_resume_total", "outcome" => "issued")
                            .increment(1);
                        info!(
                            table = %row.name,
                            attempt,
                            "WAL auto-resume issued — the disk has recovered, so the replay \
                             has somewhere to go. If the table re-suspends this will retry, \
                             then stop and say so."
                        );
                    }
                    Err(failure) => {
                        metrics::counter!("tv_wal_auto_resume_total", "outcome" => "failed")
                            .increment(1);
                        if failure.never_sent {
                            ledger.refund_unsent(&row.name);
                        }
                        warn!(
                            table = %row.name,
                            attempt,
                            attempt_spent = !failure.never_sent,
                            err = %failure.reason,
                            "WAL auto-resume statement failed — the table stays suspended."
                        );
                    }
                }
            }
            ResumeDecision::WaitForDisk => {
                metrics::counter!("tv_wal_auto_resume_total", "outcome" => "waiting_disk")
                    .increment(1);
                debug!(
                    table = %row.name,
                    "WAL auto-resume held: the disk is still too tight to replay into"
                );
            }
            ResumeDecision::WaitForEvidence => {
                metrics::counter!("tv_wal_auto_resume_total", "outcome" => "waiting_evidence")
                    .increment(1);
                debug!(
                    table = %row.name,
                    "WAL auto-resume held: free space could not be measured, and an \
                     unmeasurable volume is treated exactly like a full one"
                );
            }
            ResumeDecision::GiveUp => {
                metrics::counter!("tv_wal_auto_resume_total", "outcome" => "gave_up").increment(1);
                if ledger.first_give_up(&row.name) {
                    // Log only: no alarm filters on this code since 2026-11-11.
                    // The suspended-tables alarm is the page, and it is still
                    // firing at this point.
                    error!(
                        code = ErrorCode::WalSuspend01TableSuspended.code_str(),
                        source = "auto_resume_gave_up",
                        table = %row.name,
                        attempts = crate::wal_auto_resume::MAX_RESUME_ATTEMPTS_PER_EPISODE,
                        "WAL auto-resume used all its attempts and has stopped trying — this \
                         table stays suspended until ALTER TABLE <table> RESUME WAL is run by \
                         hand"
                    );
                }
            }
        }
    }
}

/// Why a resume statement did not succeed.
#[derive(Debug)]
struct ResumeFailure {
    reason: String,
    /// The statement certainly never reached the database.
    never_sent: bool,
}

/// Whether the statement may have reached the database, so the minute row
/// counts it: the same rule that spends an attempt.
fn was_sent(answer: &Result<(), ResumeFailure>) -> bool {
    !matches!(
        answer,
        Err(ResumeFailure {
            never_sent: true,
            ..
        })
    )
}

/// Executes one resume statement over `/exec`, under the probe's own time
/// bound: the shared client's 2 s default is below what a loaded database
/// takes, and three time-outs in a row used the whole budget up in three
/// polls (2026-12-24).
async fn exec_resume(questdb: &QuestDbConfig, sql: &str) -> Result<(), ResumeFailure> {
    let url = format!("http://{}:{}/exec", questdb.host, questdb.http_port);
    let client = crate::http_client::shared_probe_client().map_err(|e| ResumeFailure {
        reason: format!("probe client unavailable: {e}"),
        never_sent: true,
    })?;
    let resp = client
        .get(&url)
        .query(&[("query", sql)])
        .timeout(Duration::from_secs(WAL_PROBE_REQUEST_TIMEOUT_SECS))
        .send()
        .await
        .map_err(|e| ResumeFailure {
            never_sent: e.is_connect(),
            reason: format!("request failed: {e}"),
        })?;
    if resp.status().is_success() {
        Ok(())
    } else {
        Err(ResumeFailure {
            reason: format!("non-2xx: {}", resp.status()),
            never_sent: false,
        })
    }
}

/// Supervise the WAL-suspension watcher: on task death (panic/cancel)
/// log + increment `tv_wal_suspension_watcher_respawn_total{reason}` and
/// respawn after [`WAL_WATCHER_RESPAWN_BACKOFF_SECS`] — mirrors
/// `spawn_supervised_resource_monitor` / DISK-WATCHER-01 so per-table WAL
/// monitoring can never vanish silently (the respawned watcher re-sets
/// the gauge on its first successful probe, covering gauge staleness
/// across a death; a still-suspended table re-fires one bounded page).
// O(1) EXEMPT: cold-path supervisor — one task per session, fires only on watcher death.
// TEST-EXEMPT: covered by `test_spawn_supervised_wal_suspension_watcher_keeps_running` (different name pattern; exercises the spawn chain + never-resolves contract).
pub fn spawn_supervised_wal_suspension_watcher(
    questdb: QuestDbConfig,
) -> tokio::task::JoinHandle<()> {
    // Wave-26: spawn idempotent audit-spill drains for every AuditSpillTable
    // unconditionally at boot so orphaned `.ilp` files from features disabled
    // on this host still drain and never hold evening EC2 shutdown for an hour.
    for table in crate::audit_spill::AuditSpillTable::ALL {
        let _ignored = crate::audit_spill::spawn_audit_spill_drain_once(table, &questdb);
    }
    let _started = crate::raw_frame_receipt::spawn_raw_frame_receipt_writer_once(&questdb);
    tokio::spawn(async move {
        loop {
            let handle = spawn_wal_suspension_watcher(questdb.clone());
            // Plan item 4: also watches the heartbeat; with
            // respawn_on_missed_beats on, a stuck task is aborted here.
            let exit = crate::task_heartbeat::await_watched(
                crate::task_heartbeat::WatchedTask::WalSuspensionWatcher,
                handle,
            )
            .await;
            let reason = exit.reason();
            crate::task_heartbeat::note_respawn(
                crate::task_heartbeat::WatchedTask::WalSuspensionWatcher,
                reason,
            );
            warn!(
                reason,
                backoff_secs = WAL_WATCHER_RESPAWN_BACKOFF_SECS,
                "WAL-suspension watcher exited — respawning so per-table \
                 QuestDB WAL-apply monitoring continues"
            );
            metrics::counter!("tv_wal_suspension_watcher_respawn_total", "reason" => reason)
                .increment(1);
            tokio::time::sleep(Duration::from_secs(WAL_WATCHER_RESPAWN_BACKOFF_SECS)).await;
        }
    })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// The worst apply lag across every table in one poll's view. Pure, so the
/// arithmetic is testable without a metrics recorder.
///
/// Rows missing either diagnostic column contribute NOTHING — the columns are
/// `Option` by design (the probe tolerates a QuestDB that omits them), and a
/// missing column must never read as an enormous lag. A `writerTxn` somehow
/// ahead of the sequencer saturates to zero rather than wrapping.
fn max_apply_lag(rows: &[WalTableRow]) -> i64 {
    let mut max_lag: i64 = 0;
    for row in rows {
        if let (Some(seq), Some(writer)) = (row.sequencer_txn, row.writer_txn) {
            max_lag = max_lag.max(seq.saturating_sub(writer).max(0));
        }
    }
    max_lag
}

/// Publish the CURRENT apply lag as a gauge, every poll, unconditionally.
///
/// WHY THIS EXISTS — 2026-08-26, live incident. `market_depth` reached
/// **48,454 transactions behind** and stayed there ~95 minutes: rows accepted
/// and ACKed by ILP, written to the WAL, and never becoming queryable.
/// `max(ts)` froze at 11:44:46 while the depth sockets stayed connected and
/// Dhan kept acking subscriptions. Every dashboard read green, because the
/// only WAL signal reaching CloudWatch is `tv_questdb_wal_suspended_tables`
/// and `suspended` was FALSE throughout. The cliff was watched; the slope was
/// not.
///
/// `emit_wal_lag` DID detect it and DID page, but ~85 minutes after the
/// freeze: its condition is five CONSECUTIVE polls of non-decreasing lag, and
/// a real backlog oscillates — one poll where apply gains a little resets the
/// counter to zero. That signal is still worth having; it separates "busy"
/// from "losing ground". What it cannot answer is "how far behind are we RIGHT
/// NOW", which is the question an operator actually asks, and which no chart
/// could answer because the number was never published.
///
/// O(1) per poll and no added cardinality: ONE gauge carrying the maximum
/// across all tables, not a series per table. At ~41 tables a per-table gauge
/// would be 41 CloudWatch series for a number whose only operative value is
/// the worst one.
///
/// `None` (the poll could not tell, or the probe is blind) publishes
/// [`WAL_APPLY_LAG_GAUGE_UNKNOWN`], never 0 (2026-12-24).
// TEST-EXEMPT: one metric side effect over the fully-tested `apply_lag_gauge_value`.
fn emit_wal_apply_lag_gauge(reading: Option<i64>) {
    metrics::gauge!("tv_questdb_wal_apply_lag_max").set(apply_lag_gauge_value(reading));
}

/// What `tv_questdb_wal_apply_lag_max` shows when the lag is not known. Same
/// meaning as [`WAL_SUSPENDED_TABLES_GAUGE_BLIND`]: a real lag is never
/// negative.
pub const WAL_APPLY_LAG_GAUGE_UNKNOWN: f64 = -1.0;

/// Pure: the gauge value for one reading.
fn apply_lag_gauge_value(reading: Option<i64>) -> f64 {
    // APPROVED: cast — a txn lag is bounded by the sequencer counter and is
    // rendered for a gauge; f64 carries every i64 an operator will ever see.
    reading.map_or(WAL_APPLY_LAG_GAUGE_UNKNOWN, |lag| lag as f64)
}

/// The largest apply lag of one poll, or `None` when the poll cannot say:
/// a row failed to parse (`complete` false), the reply was empty (QuestDB
/// mid-restart), or any table lacks `writerTxn` or `sequencerTxn`. O(tables).
fn apply_lag_reading(rows: &[WalTableRow], complete: bool) -> Option<i64> {
    (complete && !rows.is_empty() && tables_without_apply_numbers(rows) == 0)
        .then(|| max_apply_lag(rows))
}

/// Tables in `rows` that carry no `writerTxn` or no `sequencerTxn`. O(tables).
fn tables_without_apply_numbers(rows: &[WalTableRow]) -> usize {
    rows.iter()
        .filter(|r| r.writer_txn.is_none() || r.sequencer_txn.is_none())
        .count()
}

#[cfg(test)]
mod tests {

    /// The gauge must report the WORST table, every poll, whatever the growth
    /// detector is doing. This is the number the operator asks for during an
    /// incident ("how far behind are we RIGHT NOW"), and on 2026-08-26 there
    /// was no way to answer it: `market_depth` sat 48,454 transactions behind
    /// for ~95 minutes with `suspended = false` and every dashboard green.
    #[test]
    fn the_lag_gauge_reports_the_worst_table_not_the_first() {
        // Shape taken from the live box at 13:31 IST on 2026-08-26.
        let rows = vec![
            lag_row("ticks", 60_714, 60_051),         // 663 behind — healthy
            lag_row("market_depth", 115_503, 67_049), // 48,454 behind
            lag_row("candles_1m", 1_000, 1_000),      // level
        ];
        assert_eq!(
            max_apply_lag(&rows),
            48_454,
            "the gauge must carry the WORST lag"
        );
    }

    /// A row missing either diagnostic column contributes nothing rather than
    /// poisoning the maximum. The columns are `Option` by design — the probe
    /// tolerates a QuestDB that does not return them — and a missing column
    /// must never read as an enormous lag.
    #[test]
    fn a_row_without_txn_columns_cannot_inflate_the_gauge() {
        let mut partial = lag_row("mystery", 0, 0);
        partial.sequencer_txn = None;
        partial.writer_txn = None;
        let rows = vec![partial, lag_row("ticks", 5_000, 4_000)];
        assert_eq!(max_apply_lag(&rows), 1_000);
    }

    /// An empty or fully-healthy view reports zero, not a stale previous
    /// value — the gauge is recomputed from the rows on every poll.
    #[test]
    fn a_healthy_view_reports_zero_lag() {
        assert_eq!(max_apply_lag(&[]), 0);
        assert_eq!(max_apply_lag(&[lag_row("ticks", 42, 42)]), 0);
    }

    /// writerTxn ahead of sequencerTxn is nonsense QuestDB should never
    /// produce, but if it does the gauge must saturate at zero rather than
    /// wrap into a huge positive via an underflow.
    #[test]
    fn a_negative_lag_saturates_to_zero_rather_than_wrapping() {
        assert_eq!(max_apply_lag(&[lag_row("odd", 100, 500)]), 0);
    }
    use super::*;
    use serde_json::json;

    fn header(names: &[&str]) -> Value {
        Value::Array(
            names
                .iter()
                .map(|n| json!({ "name": n, "type": "X" }))
                .collect(),
        )
    }

    #[test]
    fn test_parse_wal_tables_by_column_name_any_order() {
        // Canonical order (upstream WalTableListFunctionFactory).
        let body = json!({
            "query": "select * from wal_tables()",
            "columns": header(&[
                "name", "suspended", "writerTxn", "bufferedTxnSize",
                "sequencerTxn", "errorTag", "errorMessage", "memoryPressure"
            ]),
            "dataset": [
                ["ticks", false, 10, 0, 10, null, null, 0],
                ["candles_1m", true, 5, 0, 42, "DISK FULL", "could not open read-write", 0],
            ],
            "count": 2
        });
        let (rows, skipped) = parse_wal_tables_response(&body).expect("canonical shape parses");
        assert_eq!(skipped, 0, "a clean body skips nothing");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].name, "ticks");
        assert!(!rows[0].suspended);
        assert_eq!(rows[1].name, "candles_1m");
        assert!(rows[1].suspended);
        assert_eq!(rows[1].writer_txn, Some(5));
        assert_eq!(rows[1].sequencer_txn, Some(42));
        assert_eq!(rows[1].error_tag.as_deref(), Some("DISK FULL"));
        assert_eq!(
            rows[1].error_message.as_deref(),
            Some("could not open read-write")
        );

        // SHUFFLED column order — by-name resolution must not care.
        let shuffled = json!({
            "columns": header(&["suspended", "errorMessage", "name", "sequencerTxn"]),
            "dataset": [[true, "boom", "ticks", 7]],
        });
        let (rows, _skipped) = parse_wal_tables_response(&shuffled).expect("shuffled shape parses");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "ticks");
        assert!(rows[0].suspended);
        assert_eq!(rows[0].sequencer_txn, Some(7));
        assert_eq!(rows[0].writer_txn, None, "absent optional column is None");
        assert_eq!(rows[0].error_message.as_deref(), Some("boom"));
    }

    #[test]
    fn test_parse_missing_suspended_column_fails_soft() {
        let body = json!({
            "columns": header(&["name", "writerTxn"]),
            "dataset": [["ticks", 1]],
        });
        assert_eq!(
            parse_wal_tables_response(&body),
            Err(WalProbeFailure::MissingColumn)
        );
        // Missing `name` likewise.
        let body = json!({
            "columns": header(&["suspended"]),
            "dataset": [[true]],
        });
        assert_eq!(
            parse_wal_tables_response(&body),
            Err(WalProbeFailure::MissingColumn)
        );
    }

    #[test]
    fn test_parse_missing_columns_header_fails_soft() {
        for body in [
            json!({}),
            json!([]),
            json!({"columns": "nope"}),
            json!(null),
        ] {
            assert_eq!(
                parse_wal_tables_response(&body),
                Err(WalProbeFailure::Parse),
                "non-/exec shape must be Parse failure: {body}"
            );
        }
        // Absent dataset with a valid header = legitimately zero rows.
        let no_dataset = json!({ "columns": header(&["name", "suspended"]) });
        assert_eq!(parse_wal_tables_response(&no_dataset), Ok((Vec::new(), 0)));
    }

    #[test]
    fn test_parse_skips_malformed_rows() {
        let body = json!({
            "columns": header(&["name", "suspended"]),
            "dataset": [
                "not-an-array",
                ["missing_suspended_cell"],
                [42, true],            // name has wrong type
                ["ticks", "yes"],      // suspended has wrong type
                ["good_table", true],  // valid — must survive
            ],
        });
        let (rows, skipped) =
            parse_wal_tables_response(&body).expect("valid rows must survive bad ones");
        assert!(
            skipped > 0,
            "the bad rows must be COUNTED, not silently gone"
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "good_table");
        assert!(rows[0].suspended);
    }

    #[test]
    fn a_dataset_whose_every_row_is_skipped_is_drift_not_an_empty_answer() {
        // THE 2026-08-25 fail-open. A QuestDB upgrade that renders `suspended`
        // as the STRING "true" leaves the header intact -- `MissingColumn`
        // never fires -- while `Value::as_bool` returns None for every row. The
        // old code returned `Ok(vec![])`, `emit_wal_delta` then set
        // `tv_questdb_wal_suspended_tables` to a confident 0, and the ONE
        // detector for the one failure where ILP keeps ACKing rows that are
        // never applied read green for as long as the drift lasted.
        let string_booleans = json!({
            "columns": header(&["name", "suspended"]),
            "dataset": [
                ["ticks", "false"],
                ["market_depth", "true"],
                ["candles_1m", "true"],
            ],
        });
        assert_eq!(
            parse_wal_tables_response(&string_booleans),
            Err(WalProbeFailure::AllRowsSkipped),
            "schema drift must fail LOUD, never report zero suspended tables"
        );
    }

    #[test]
    fn an_empty_dataset_is_still_a_legitimate_zero() {
        // Non-vacuity in the other direction: "no WAL tables" is a real
        // answer and must not be turned into a probe failure, or the counter
        // would fire on every pre-DDL boot.
        let empty = json!({
            "columns": header(&["name", "suspended"]),
            "dataset": [],
        });
        assert_eq!(parse_wal_tables_response(&empty), Ok((Vec::new(), 0)));
    }

    #[test]
    fn one_bad_row_among_good_ones_is_still_skipped_not_failed() {
        // The defensive per-row skip is UNCHANGED. Only ALL rows failing is
        // drift; a single malformed row must never blind the probe to the
        // tables that did parse -- which is what this fix could easily have
        // broken by over-reaching.
        let mixed = json!({
            "columns": header(&["name", "suspended"]),
            "dataset": [
                ["ticks", "not-a-bool"],
                ["market_depth", true],
            ],
        });
        let (rows, skipped) = parse_wal_tables_response(&mixed).expect("one good row survives");
        assert!(skipped > 0, "the skipped row must be counted");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "market_depth");
        assert!(rows[0].suspended);
    }

    #[test]
    fn the_all_rows_skipped_label_is_distinct_and_stable() {
        // The label is the metric dimension the operator greps for; two
        // failures sharing one label would be indistinguishable in CloudWatch.
        let labels: Vec<&str> = [
            WalProbeFailure::Http,
            WalProbeFailure::Status,
            WalProbeFailure::Parse,
            WalProbeFailure::MissingColumn,
            WalProbeFailure::AllRowsSkipped,
        ]
        .iter()
        .map(|f| f.as_str())
        .collect();
        assert_eq!(WalProbeFailure::AllRowsSkipped.as_str(), "all_rows_skipped");
        let mut sorted = labels.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(
            sorted.len(),
            labels.len(),
            "every failure label is distinct"
        );
    }

    #[test]
    fn test_parse_empty_string_diagnostics_become_none() {
        let body = json!({
            "columns": header(&["name", "suspended", "errorTag", "errorMessage"]),
            "dataset": [["ticks", true, "", ""]],
        });
        let (rows, _skipped) = parse_wal_tables_response(&body).expect("parses");
        assert_eq!(rows[0].error_tag, None);
        assert_eq!(rows[0].error_message, None);
    }

    fn row(name: &str, suspended: bool) -> WalTableRow {
        WalTableRow {
            name: name.to_string(),
            suspended,
            writer_txn: None,
            sequencer_txn: None,
            error_tag: None,
            error_message: None,
        }
    }

    /// A row with real txn numbers, for the lag tracker.
    fn lag_row(name: &str, seq: i64, writer: i64) -> WalTableRow {
        WalTableRow {
            name: name.to_string(),
            suspended: false,
            writer_txn: Some(writer),
            sequencer_txn: Some(seq),
            error_tag: None,
            error_message: None,
        }
    }

    /// The 2026-08-25 shape, replayed: `market_depth` fell 29,908 txns
    /// behind while `suspended` stayed FALSE, and nothing paged.
    ///
    /// This asserts the detector fires on that shape and — the half that
    /// matters more — that it does NOT fire on a busy table whose apply is
    /// keeping up.
    #[test]
    fn growing_lag_fires_on_a_stuck_table_and_stays_quiet_on_a_busy_one() {
        let mut t = WalLagTracker::new();

        // Five polls of a table falling further behind every time, exactly
        // as the recorded evidence describes. Nothing fires until the
        // growth has persisted for the full window — a single bad poll is
        // not a stall.
        let mut fired_at = None;
        for (poll, lag) in [
            (1_u32, 2_000_i64),
            (2, 6_000),
            (3, 12_000),
            (4, 20_000),
            (5, 29_908),
        ] {
            let fired = t.observe(&[lag_row("market_depth", 100_000 + lag, 100_000)]);
            if !fired.is_empty() {
                assert_eq!(fired.len(), 1);
                assert_eq!(fired[0].0, "market_depth");
                assert_eq!(fired[0].1, lag);
                fired_at = Some(poll);
                break;
            }
        }
        assert_eq!(
            fired_at,
            Some(WAL_APPLY_LAG_GROWING_POLLS),
            "the growing-lag signal must fire on exactly the {WAL_APPLY_LAG_GROWING_POLLS}th \
             consecutive non-decreasing poll — earlier is noise, later is a missed stall"
        );

        // Edge-latched: still stuck, still growing, but already reported.
        assert!(
            t.observe(&[lag_row("market_depth", 200_000, 100_000)])
                .is_empty(),
            "a table already reported for this episode must not page every minute"
        );

        // A BUSY but healthy table: lag well above the floor, oscillating as
        // apply catches up. This is the false-positive case, and it is the
        // one that decides whether an operator keeps trusting the alarm.
        let mut b = WalLagTracker::new();
        for lag in [
            5_000_i64, 7_000, 4_000, 9_000, 3_000, 8_000, 2_000, 6_000, 1_500, 5_500,
        ] {
            assert!(
                b.observe(&[lag_row("ticks", 500_000 + lag, 500_000)])
                    .is_empty(),
                "a table whose apply catches up must never page (lag {lag})"
            );
        }

        // `ws_event_audit` on 2026-08-25: exactly zero behind, the one
        // healthy table. Below the floor, so it is not even a candidate.
        let mut h = WalLagTracker::new();
        for _ in 0..(WAL_APPLY_LAG_GROWING_POLLS * 3) {
            assert!(
                h.observe(&[lag_row("ws_event_audit", 3_372, 3_372)])
                    .is_empty(),
                "a table that is fully caught up must never page"
            );
        }

        // Missing diagnostic columns produce NO verdict rather than a
        // fabricated zero — the query is `select *` precisely so a server
        // rename degrades instead of erroring.
        let mut m = WalLagTracker::new();
        for _ in 0..(WAL_APPLY_LAG_GROWING_POLLS * 2) {
            assert!(
                m.observe(&[row("candles_1m", false)]).is_empty(),
                "a row with no txn columns cannot yield a lag verdict"
            );
        }
        assert_eq!(m.reported_count(), 0);
    }

    /// A lag pinned PERFECTLY FLAT above the floor still latches.
    ///
    /// Pins DEFECT 3 of the 2026-09-08 hostile pass, which read the tracker's
    /// prose ("a stuck one's only rises") as a promise of a STRICT-growth
    /// test and found the code testing NON-DECREASING instead. The prose was
    /// corrected rather than the code: a backlog that never moves is one
    /// whose rows never become queryable, which is the harm this signal
    /// exists to trigger a shed for. Written as a test so a future reader
    /// cannot "restore" strict growth and quietly withdraw the protection.
    #[test]
    fn a_lag_pinned_perfectly_flat_above_the_floor_still_latches() {
        let mut t = WalLagTracker::new();
        let mut fired_at = None;
        for poll in 1..=WAL_APPLY_LAG_GROWING_POLLS {
            // Byte-identical lag every single poll: 27,089 behind, the live
            // reading recorded on 2026-09-08 when it stopped climbing.
            let fired = t.observe(&[lag_row("market_depth", 127_089, 100_000)]);
            if !fired.is_empty() {
                assert_eq!(fired[0].1, 27_089);
                fired_at = Some(poll);
                break;
            }
        }
        assert_eq!(
            fired_at,
            Some(WAL_APPLY_LAG_GROWING_POLLS),
            "a lag that is flat above the floor never drains and must latch on \
             the same poll a rising one does — flat and rising call for the \
             identical response from the shed this feeds"
        );
    }

    /// A COMPLETE poll that no longer names a latched table evicts it.
    ///
    /// Pins DEFECT 2 of the 2026-09-08 hostile pass. Before that fix this map
    /// had no removal site anywhere, so `reported_count()` — now the ingest
    /// shed's input — could never fall back to zero once a name latched and
    /// then vanished. The shed would have stayed armed for the process
    /// lifetime with nothing saying why.
    #[test]
    fn observe_with_completeness_evicts_a_latched_table_a_complete_poll_no_longer_names() {
        let mut t = WalLagTracker::new();
        for _ in 1..=WAL_APPLY_LAG_GROWING_POLLS {
            t.observe(&[lag_row("market_depth", 200_000, 100_000)]);
        }
        assert_eq!(
            t.reported_count(),
            1,
            "precondition: the table must actually be latched"
        );

        // The table is gone from a COMPLETE view — dropped, renamed, or the
        // 2026-09-05 wipe. Another healthy table keeps the poll non-empty so
        // this is not the suspicious-empty shape.
        let fired = t.observe(&[lag_row("ticks", 100_100, 100_000)]);
        assert!(
            fired.is_empty(),
            "a healthy table below the floor fires nothing"
        );
        assert_eq!(
            t.reported_count(),
            0,
            "a name absent from a COMPLETE view is stale and must be evicted, \
             or the shed it feeds can never be handed back"
        );
        assert_eq!(
            t.tracked_len(),
            1,
            "only the table the server named is kept"
        );
    }

    /// A PARTIAL poll must NOT evict — absence there is silence, not a report.
    ///
    /// The mirror of the sibling tracker's 2026-08-26 correction. Evicting on
    /// a partial view would clear a genuinely-stuck table's latch on exactly
    /// the drift that made the view partial, and it would re-arm from zero
    /// next poll: a five-minute sawtooth that never reaches the shed.
    #[test]
    fn observe_with_completeness_never_evicts_a_table_a_partial_poll_could_not_see() {
        let mut t = WalLagTracker::new();
        for _ in 1..=WAL_APPLY_LAG_GROWING_POLLS {
            t.observe(&[lag_row("market_depth", 200_000, 100_000)]);
        }
        assert_eq!(t.reported_count(), 1, "precondition: latched");

        // Same rows as the eviction test above, but the parse skipped some.
        t.observe_with_completeness(&[lag_row("ticks", 100_100, 100_000)], false);
        assert_eq!(
            t.reported_count(),
            1,
            "on a PARTIAL view the missing table is unobserved, not recovered"
        );
        assert_eq!(t.tracked_len(), 2, "the latched table is still tracked");

        // And the eviction still happens the moment a complete view arrives.
        t.observe_with_completeness(&[lag_row("ticks", 100_100, 100_000)], true);
        assert_eq!(
            t.reported_count(),
            0,
            "the first COMPLETE view after the drift clears the stale latch"
        );
    }

    /// A latched table that is absent from PARTIAL polls is evicted once the
    /// absence has outlasted the arming window — never on the first one.
    ///
    /// Pins the hole the first eviction left: one permanently-malformed row
    /// makes EVERY poll partial, and a dropped or renamed latched table could
    /// then never be evicted at all.
    #[test]
    fn a_table_absent_from_enough_partial_polls_is_evicted() {
        let mut t = WalLagTracker::new();
        for _ in 1..=WAL_APPLY_LAG_GROWING_POLLS {
            t.observe(&[lag_row("market_depth", 200_000, 100_000)]);
        }
        assert_eq!(t.reported_count(), 1, "precondition: latched");
        for poll in 1..WAL_LAG_ABSENT_POLLS_TO_EVICT {
            t.observe_with_completeness(&[lag_row("ticks", 100_100, 100_000)], false);
            assert_eq!(
                t.reported_count(),
                1,
                "absent for {poll} partial poll(s) is still 'unseen', not 'gone'"
            );
        }
        t.observe_with_completeness(&[lag_row("ticks", 100_100, 100_000)], false);
        assert_eq!(
            t.reported_count(),
            0,
            "absent from as many partial polls as it took to latch: gone"
        );
        assert_eq!(t.tracked_len(), 1);

        // And a single reappearance resets the streak — a table that is
        // skipped on alternate polls is flaky, not gone.
        let mut u = WalLagTracker::new();
        for _ in 1..=WAL_APPLY_LAG_GROWING_POLLS {
            u.observe(&[lag_row("market_depth", 200_000, 100_000)]);
        }
        for _ in 0..3 {
            u.observe_with_completeness(&[lag_row("ticks", 100_100, 100_000)], false);
            u.observe_with_completeness(&[lag_row("market_depth", 200_000, 100_000)], false);
        }
        assert_eq!(
            u.reported_count(),
            1,
            "the streak reset on every reappearance"
        );
    }

    /// A PRESENT row that has lost its lag columns is UNKNOWN, not stuck.
    ///
    /// Pins the HIGH finding of the 2026-09-08 second hostile pass: a latched
    /// table whose `writerTxn`/`sequencerTxn` cells went absent (the server
    /// rename `select *` is written to tolerate) stayed present on every poll
    /// (so was never evicted) and unreadable on every poll (so was never
    /// released) — holding the ingest shed armed for the process lifetime.
    #[test]
    fn a_present_row_without_lag_columns_releases_a_stale_latch() {
        let mut t = WalLagTracker::new();
        for _ in 1..=WAL_APPLY_LAG_GROWING_POLLS {
            t.observe(&[lag_row("market_depth", 200_000, 100_000)]);
        }
        assert_eq!(t.reported_count(), 1, "precondition: latched");
        t.observe(&[row("market_depth", false)]);
        assert_eq!(
            t.reported_count(),
            0,
            "no reading is no verdict — a latch cannot outlive the evidence it was built on"
        );
        assert_eq!(
            t.tracked_len(),
            0,
            "the entry is rebuilt from the next reading"
        );
        // A fresh reading starts a fresh window, not a resumed one.
        let fired = t.observe(&[lag_row("market_depth", 200_000, 100_000)]);
        assert!(fired.is_empty());
        assert_eq!(t.reported_count(), 0);
    }

    /// One fall of one txn is jitter, not a release.
    ///
    /// Pins the hysteresis finding: arming needs five non-decreasing polls,
    /// release needed ONE fall, so a backlog oscillating on a plateau released
    /// and re-armed on a ~six-minute period — periodic holes in order-book
    /// capture on a database that was stuck throughout.
    #[test]
    fn one_falling_poll_does_not_release_the_latch_but_two_do() {
        let mut t = WalLagTracker::new();
        for _ in 1..=WAL_APPLY_LAG_GROWING_POLLS {
            t.observe(&[lag_row("market_depth", 200_000, 100_000)]);
        }
        assert_eq!(t.reported_count(), 1);

        // Jitter: down one txn, up one txn, forever. Never releases.
        for _ in 0..6 {
            t.observe(&[lag_row("market_depth", 199_999, 100_000)]);
            assert_eq!(t.reported_count(), 1, "one fall is jitter");
            t.observe(&[lag_row("market_depth", 200_000, 100_000)]);
            assert_eq!(
                t.reported_count(),
                1,
                "and it must not re-arm from zero either"
            );
        }

        // A genuine drain: two consecutive falls, still above the floor.
        t.observe(&[lag_row("market_depth", 180_000, 100_000)]);
        assert_eq!(t.reported_count(), 1);
        t.observe(&[lag_row("market_depth", 160_000, 100_000)]);
        assert_eq!(
            t.reported_count(),
            0,
            "{WAL_APPLY_LAG_RELEASE_POLLS} consecutive falls is a backlog draining"
        );
    }

    /// Regression, 2026-10-20: the live 14 Oct pattern. `market_depth` drained
    /// a ~10k-txn backlog 12 txn at a time with flat polls between; the old
    /// rule reset the fall count on every flat poll, so the latch never
    /// released and the after-close depth pass waited all evening.
    #[test]
    fn a_staircase_drain_with_flat_polls_releases_the_latch() {
        let mut t = WalLagTracker::new();
        for _ in 1..=WAL_APPLY_LAG_GROWING_POLLS {
            t.observe(&[lag_row("market_depth", 109_993, 100_000)]);
        }
        assert_eq!(
            t.reported_count(),
            1,
            "a flat backlog above the floor latches"
        );

        // Down 12, flat, flat, flat: one step is not yet a drain.
        t.observe(&[lag_row("market_depth", 109_981, 100_000)]);
        for _ in 0..3 {
            t.observe(&[lag_row("market_depth", 109_981, 100_000)]);
            assert_eq!(
                t.reported_count(),
                1,
                "one step down and a pause is not a release"
            );
        }
        // The second step down, with no rise since the first: released.
        t.observe(&[lag_row("market_depth", 109_969, 100_000)]);
        assert_eq!(
            t.reported_count(),
            0,
            "two steps down with only flat polls between is a backlog draining"
        );

        // The live staircase (a step every 3-4 polls) never re-arms: each
        // step resets the growing count before it reaches
        // WAL_APPLY_LAG_GROWING_POLLS. Many steps, to be sure.
        let mut lag = 109_969;
        for _ in 0..20 {
            for _ in 0..3 {
                t.observe(&[lag_row("market_depth", lag, 100_000)]);
            }
            lag -= 12;
            t.observe(&[lag_row("market_depth", lag, 100_000)]);
            assert_eq!(
                t.reported_count(),
                0,
                "a step-every-4-polls staircase never re-arms"
            );
        }
    }

    /// Hostile review 2026-10-20 (HIGH): after a release, the fall count must
    /// start over, or a re-arm is released by a single fall and a slow
    /// staircase sawtooths.
    #[test]
    fn a_re_arm_after_a_release_needs_two_fresh_falls() {
        let mut t = WalLagTracker::new();
        for _ in 1..=WAL_APPLY_LAG_GROWING_POLLS {
            t.observe(&[lag_row("market_depth", 200_000, 100_000)]);
        }
        t.observe(&[lag_row("market_depth", 199_990, 100_000)]);
        t.observe(&[lag_row("market_depth", 199_980, 100_000)]);
        assert_eq!(t.reported_count(), 0, "released");
        // Flat long enough to re-arm.
        let fired: usize = (0..WAL_APPLY_LAG_GROWING_POLLS)
            .map(|_| {
                t.observe(&[lag_row("market_depth", 199_980, 100_000)])
                    .len()
            })
            .sum();
        assert_eq!(fired, 0, "re-armed, but the episode already paged");
        assert_eq!(t.reported_count(), 1, "re-armed");
        t.observe(&[lag_row("market_depth", 199_970, 100_000)]);
        assert_eq!(t.reported_count(), 1, "one fall does not release a re-arm");
        t.observe(&[lag_row("market_depth", 199_960, 100_000)]);
        assert_eq!(t.reported_count(), 0, "two fresh falls do");
    }

    /// Falls counted before the latch fires do not count toward releasing it.
    #[test]
    fn falls_before_the_latch_fires_do_not_count_toward_its_release() {
        let mut t = WalLagTracker::new();
        t.observe(&[lag_row("market_depth", 200_020, 100_000)]);
        t.observe(&[lag_row("market_depth", 200_010, 100_000)]); // fall
        t.observe(&[lag_row("market_depth", 200_000, 100_000)]); // fall
        for _ in 0..WAL_APPLY_LAG_GROWING_POLLS {
            t.observe(&[lag_row("market_depth", 200_000, 100_000)]);
        }
        assert_eq!(t.reported_count(), 1);
        t.observe(&[lag_row("market_depth", 199_990, 100_000)]);
        assert_eq!(
            t.reported_count(),
            1,
            "one fall after the latch is not a release"
        );
    }

    /// A fall that long ago says nothing: fall, an hour flat, fall is a table
    /// nearly stuck, not draining (hostile review 2026-10-20, MEDIUM).
    #[test]
    fn two_falls_an_hour_apart_do_not_release_the_latch() {
        let mut t = WalLagTracker::new();
        for _ in 1..=WAL_APPLY_LAG_GROWING_POLLS {
            t.observe(&[lag_row("market_depth", 200_000, 100_000)]);
        }
        t.observe(&[lag_row("market_depth", 199_988, 100_000)]);
        for _ in 0..60 {
            t.observe(&[lag_row("market_depth", 199_988, 100_000)]);
        }
        t.observe(&[lag_row("market_depth", 199_976, 100_000)]);
        assert_eq!(t.reported_count(), 1, "the first fall expired");
    }

    /// Second hostile review 2026-10-20 (MEDIUM): uneven steps (a gap of 2,
    /// then 6) release and re-arm every 8 polls. The latch follows that, but
    /// the page waits WAL_APPLY_LAG_REPAGE_POLLS, so it is one page an hour.
    #[test]
    fn an_uneven_staircase_re_arms_but_pages_at_most_once_an_hour() {
        let mut t = WalLagTracker::new();
        let mut lag = 200_000;
        let mut fired = 0usize;
        let mut polls = 0u32;
        let mut re_arms = 0usize;
        let observe = |t: &mut WalLagTracker, lag: i64, fired: &mut usize, polls: &mut u32| {
            *fired += t.observe(&[lag_row("market_depth", lag, 100_000)]).len();
            *polls += 1;
        };
        for _ in 1..=WAL_APPLY_LAG_GROWING_POLLS {
            observe(&mut t, lag, &mut fired, &mut polls);
        }
        assert_eq!(fired, 1, "the episode pages once");
        // Cycle: fall, flat, fall (released), then 5 flats (re-armed).
        while polls < WAL_APPLY_LAG_REPAGE_POLLS - 10 {
            lag -= 12;
            observe(&mut t, lag, &mut fired, &mut polls);
            observe(&mut t, lag, &mut fired, &mut polls);
            lag -= 12;
            observe(&mut t, lag, &mut fired, &mut polls);
            assert_eq!(t.reported_count(), 0, "released");
            for _ in 0..WAL_APPLY_LAG_GROWING_POLLS {
                observe(&mut t, lag, &mut fired, &mut polls);
            }
            assert_eq!(t.reported_count(), 1, "re-armed");
            re_arms += 1;
        }
        assert!(re_arms >= 5, "the pattern really sawtooths: {re_arms}");
        assert_eq!(fired, 1, "no page inside the hour");
        // Keep cycling past the hour: exactly one more page.
        while polls < 2 * WAL_APPLY_LAG_REPAGE_POLLS - 10 {
            lag -= 12;
            observe(&mut t, lag, &mut fired, &mut polls);
            observe(&mut t, lag, &mut fired, &mut polls);
            lag -= 12;
            observe(&mut t, lag, &mut fired, &mut polls);
            for _ in 0..WAL_APPLY_LAG_GROWING_POLLS {
                observe(&mut t, lag, &mut fired, &mut polls);
            }
        }
        assert_eq!(fired, 2, "one page per hour of the same episode");
    }

    /// Below the floor ends the episode: the next latch pages at once.
    #[test]
    fn a_new_episode_after_the_floor_pages_at_once() {
        let mut t = WalLagTracker::new();
        for _ in 1..=WAL_APPLY_LAG_GROWING_POLLS {
            t.observe(&[lag_row("market_depth", 200_000, 100_000)]);
        }
        t.observe(&[lag_row("market_depth", 100_500, 100_000)]); // below floor
        assert_eq!(t.reported_count(), 0);
        assert_eq!(t.untrusted_count(), 0);
        let fired: usize = (1..=WAL_APPLY_LAG_GROWING_POLLS)
            .map(|_| {
                t.observe(&[lag_row("market_depth", 150_000, 100_000)])
                    .len()
            })
            .sum();
        assert_eq!(fired, 1, "a second episode pages");
    }

    #[test]
    fn test_probe_verdict_every_combination() {
        use crate::wal_applied_watermark::ProbeVerdict;
        for skipped in [0usize, 1] {
            for suspended in [0usize, 1] {
                for untrusted in [0usize, 1, 3] {
                    for forgot in [false, true] {
                        let expected = if skipped != 0 || suspended != 0 || forgot {
                            ProbeVerdict::Unsafe
                        } else if untrusted != 0 {
                            ProbeVerdict::LagOnly
                        } else {
                            ProbeVerdict::Clean
                        };
                        assert_eq!(
                            probe_verdict(skipped, suspended, untrusted, forgot),
                            expected,
                            "skipped={skipped} suspended={suspended} untrusted={untrusted} forgot={forgot}"
                        );
                    }
                }
            }
        }
    }

    /// The edges of the candle view: nothing probed yet, a long run of bad
    /// probes is one episode, and only a pure lag episode reads as lag.
    #[test]
    fn test_candle_sink_from_zero_through_one_long_episode_and_a_second() {
        use crate::wal_applied_watermark::{AppliedWatermark, ProbeVerdict};
        let wm = AppliedWatermark::new();
        let view = || {
            let r = wm.candle_sink();
            (r.suspect, r.lag_only, r.episodes, r.clean_probes)
        };
        let note = |candles| wm.note_questdb_probe_verdicts(ProbeVerdict::Clean, candles, (0, 0));
        assert_eq!(view(), (false, false, 0, 0), "never probed");
        for _ in 0..1_000 {
            note(ProbeVerdict::LagOnly);
        }
        assert_eq!(view(), (true, true, 1, 0), "one episode, all lag");
        note(ProbeVerdict::Unsafe);
        note(ProbeVerdict::LagOnly);
        assert_eq!(view(), (true, false, 1, 0), "no longer only lag");
        note(ProbeVerdict::Clean);
        assert_eq!(view(), (false, false, 1, 1), "over, still remembered");
        note(ProbeVerdict::LagOnly);
        assert_eq!(view(), (true, true, 2, 1), "a second one, judged anew");
    }

    /// 2026-12-24: one lagging depth table held every candle back. The candle
    /// verdict reads the candle tables only; the whole-database one is
    /// unchanged. Bite: judge the candles with `probe_verdict` over all rows.
    #[test]
    fn test_regression_note_questdb_probe_verdicts_and_candle_sink_ignore_other_tables() {
        use crate::wal_applied_watermark::{AppliedWatermark, ProbeVerdict};
        let mut t = latched_tracker("market_depth_book");
        let mut rows = vec![
            lag_row("market_depth_book", 10_000, 0),
            lag_row("candles_1s", 7, 7),
        ];
        assert_eq!((t.untrusted_count(), t.untrusted_candle_count()), (1, 0));
        let all = probe_verdict(0, 0, t.untrusted_count(), false);
        let candles = candle_probe_verdict(&rows, 0, t.untrusted_candle_count(), false);
        assert_eq!((all, candles), (ProbeVerdict::LagOnly, ProbeVerdict::Clean));

        let wm = AppliedWatermark::new();
        wm.note_questdb_probe_verdicts(all, candles, (0, 0));
        assert!(wm.is_sink_suspect(), "the frame log still waits");
        assert!(!wm.candle_sink().suspect, "the candles do not");
        wm.note_questdb_probe(false);
        assert!(wm.candle_sink().suspect, "a blind probe covers every table");

        // Suspended or numberless: only a candle table counts.
        rows[0].suspended = true;
        rows[0].writer_txn = None;
        assert_eq!(
            candle_probe_verdict(&rows, 0, 0, false),
            ProbeVerdict::Clean
        );
        rows[1].suspended = true;
        assert_eq!(
            candle_probe_verdict(&rows, 0, 0, false),
            ProbeVerdict::Unsafe
        );
        rows[1].suspended = false;
        rows[1].sequencer_txn = None;
        assert_eq!(
            candle_probe_verdict(&rows, 0, 0, false),
            ProbeVerdict::Unsafe
        );
        rows[1].sequencer_txn = Some(7);
        for (skipped, forgot) in [(1, false), (0, true)] {
            assert_eq!(
                candle_probe_verdict(&rows, skipped, 0, forgot),
                ProbeVerdict::Unsafe
            );
        }
        assert_eq!(candle_probe_verdict(&[], 0, 0, false), ProbeVerdict::Unsafe);

        t = latched_tracker("candles_1m");
        assert_eq!(t.untrusted_candle_count(), 1);
        assert_eq!(
            candle_probe_verdict(&rows, 0, t.untrusted_candle_count(), false),
            ProbeVerdict::LagOnly
        );
    }

    /// Latches `name` (five non-decreasing polls above the floor).
    fn latched_tracker(name: &str) -> WalLagTracker {
        let mut t = WalLagTracker::new();
        for i in 0..WAL_APPLY_LAG_GROWING_POLLS {
            t.observe(&[lag_row(name, 10_000 + i64::from(i), 0)]);
        }
        assert_eq!(t.untrusted_count(), 1, "precondition: latched");
        assert!(!t.take_forgot_untrusted(), "nothing forgotten yet");
        t
    }

    #[test]
    fn test_take_forgot_untrusted_reads_once_and_clears() {
        let mut t = latched_tracker("ticks");
        t.observe_with_completeness(&[], true);
        assert!(t.take_forgot_untrusted());
        assert!(!t.take_forgot_untrusted(), "cleared by the first read");
    }

    /// W4 review (2026-10-30, HIGH): forgetting an untrusted table is not
    /// evidence its lag cleared. Every removal path sets the flag once.
    #[test]
    fn test_forgetting_an_untrusted_table_is_reported_on_every_removal_path() {
        // A complete view that no longer names it (an empty reply included).
        let mut t = latched_tracker("candles_1m");
        t.observe_with_completeness(&[], true);
        assert_eq!(t.untrusted_count(), 0);
        assert!(t.take_forgot_untrusted(), "complete-view eviction");
        assert!(!t.take_forgot_untrusted(), "taken once");
        // A partial-view absence streak that outlasts the window.
        let mut t = latched_tracker("candles_1m");
        for _ in 0..WAL_LAG_ABSENT_POLLS_TO_EVICT {
            t.observe_with_completeness(&[lag_row("ticks", 0, 0)], false);
        }
        assert_eq!(t.untrusted_count(), 0);
        assert!(t.take_forgot_untrusted(), "partial-view eviction");
        // A row that lost its lag columns.
        let mut t = latched_tracker("candles_1m");
        let mut row = lag_row("candles_1m", 0, 0);
        row.sequencer_txn = None;
        t.observe(&[row]);
        assert_eq!(t.untrusted_count(), 0);
        assert!(t.take_forgot_untrusted(), "no-lag-column removal");
        // A healthy table dropped is not a forgotten untrusted one.
        let mut t = WalLagTracker::new();
        t.observe(&[lag_row("ticks", 10, 0)]);
        t.observe_with_completeness(&[], true);
        assert!(
            !t.take_forgot_untrusted(),
            "a trusted table forgotten is fine"
        );
        // A table released below the floor is trusted, so dropping it is fine.
        let mut t = latched_tracker("candles_1m");
        t.observe(&[lag_row("candles_1m", 10, 0)]);
        assert_eq!(t.untrusted_count(), 0);
        t.observe_with_completeness(&[], true);
        assert!(!t.take_forgot_untrusted(), "released below the floor first");
    }

    /// Second hostile review 2026-10-20 (MEDIUM): a staircase release still has
    /// thousands of transactions unapplied, so the applied watermark keeps
    /// distrusting the table until the older rule (two falls in a row) or the
    /// floor releases it.
    #[test]
    fn test_untrusted_count_holds_a_staircase_release_for_the_watermark() {
        let mut t = WalLagTracker::new();
        for _ in 1..=WAL_APPLY_LAG_GROWING_POLLS {
            t.observe(&[lag_row("market_depth", 109_993, 100_000)]);
        }
        assert_eq!(t.untrusted_count(), 1);
        t.observe(&[lag_row("market_depth", 109_981, 100_000)]);
        t.observe(&[lag_row("market_depth", 109_981, 100_000)]);
        t.observe(&[lag_row("market_depth", 109_969, 100_000)]);
        assert_eq!(t.reported_count(), 0, "the staircase rule released it");
        assert_eq!(
            t.untrusted_count(),
            1,
            "the watermark still does not trust it"
        );
        // The staircase goes on: a flat poll breaks the strict run.
        t.observe(&[lag_row("market_depth", 109_969, 100_000)]);
        t.observe(&[lag_row("market_depth", 109_957, 100_000)]);
        assert_eq!(t.untrusted_count(), 1, "one strict fall is not enough");
        t.observe(&[lag_row("market_depth", 109_945, 100_000)]);
        assert_eq!(t.untrusted_count(), 0, "two falls in a row: trusted again");
    }

    /// A staircase slow enough to re-arm (a step every 6 polls) must stay
    /// latched, not release and re-arm in a sawtooth that pages every cycle.
    #[test]
    fn a_slow_staircase_stays_latched_instead_of_sawtoothing() {
        let mut t = WalLagTracker::new();
        let mut fired = 0usize;
        let mut lag = 200_000;
        for _ in 1..=WAL_APPLY_LAG_GROWING_POLLS {
            fired += t.observe(&[lag_row("market_depth", lag, 100_000)]).len();
        }
        for _ in 0..30 {
            lag -= 12;
            fired += t.observe(&[lag_row("market_depth", lag, 100_000)]).len();
            for _ in 0..WAL_APPLY_LAG_RELEASE_WINDOW_POLLS {
                fired += t.observe(&[lag_row("market_depth", lag, 100_000)]).len();
            }
            assert_eq!(t.reported_count(), 1, "never released");
        }
        assert_eq!(fired, 1, "one page for the whole episode, no sawtooth");
    }

    /// A rise between two falls still resets the drain: the jitter guard holds
    /// with flat polls mixed in.
    #[test]
    fn a_rise_between_two_falls_keeps_the_latch_even_with_flat_polls() {
        let mut t = WalLagTracker::new();
        for _ in 1..=WAL_APPLY_LAG_GROWING_POLLS {
            t.observe(&[lag_row("market_depth", 200_000, 100_000)]);
        }
        t.observe(&[lag_row("market_depth", 199_990, 100_000)]); // fall
        t.observe(&[lag_row("market_depth", 199_990, 100_000)]); // flat
        t.observe(&[lag_row("market_depth", 199_995, 100_000)]); // rise
        t.observe(&[lag_row("market_depth", 199_995, 100_000)]); // flat
        t.observe(&[lag_row("market_depth", 199_985, 100_000)]); // fall
        assert_eq!(t.reported_count(), 1, "the rise ended the first drain");
        t.observe(&[lag_row("market_depth", 199_985, 100_000)]); // flat
        t.observe(&[lag_row("market_depth", 199_975, 100_000)]); // fall
        assert_eq!(t.reported_count(), 0, "two falls with no rise between");
    }

    /// An empty 2xx while tables are latched is a server mid-restart, and the
    /// caller must skip it rather than evict everything.
    #[test]
    fn is_suspicious_empty_flags_an_empty_poll_while_latched_not_a_mass_recovery() {
        let mut t = WalLagTracker::new();
        assert!(
            !t.is_suspicious_empty(&[]),
            "nothing latched: empty is a real answer"
        );
        for _ in 1..=WAL_APPLY_LAG_GROWING_POLLS {
            t.observe(&[lag_row("market_depth", 200_000, 100_000)]);
        }
        assert!(t.is_suspicious_empty(&[]));
        assert!(!t.is_suspicious_empty(&[lag_row("ticks", 100, 100)]));
    }

    /// The name accessor reports exactly what the map holds.
    ///
    /// Exists because the cap test asserts a REFUSAL by identity, and an
    /// accessor that quietly disagreed with the map would make that
    /// assertion pass while the opposite behaviour shipped.
    #[test]
    fn tracked_names_reports_exactly_what_the_map_holds() {
        let mut t = WalLagTracker::new();
        assert_eq!(
            t.tracked_names().count(),
            0,
            "a fresh tracker holds nothing"
        );

        t.observe(&[
            lag_row("ticks", 100, 100),
            lag_row("market_depth", 100, 100),
        ]);
        let mut names: Vec<&str> = t.tracked_names().collect();
        names.sort_unstable();
        assert_eq!(names, vec!["market_depth", "ticks"]);
        assert_eq!(
            names.len(),
            t.tracked_len(),
            "the accessor and the count must never disagree — the cap test \
             asserts a refusal through both"
        );
    }

    /// Recovery clears the latch, so a SECOND genuine episode pages again.
    /// Without this the first stall of the day would be the only one ever
    /// reported.
    #[test]
    fn a_recovered_table_can_page_again_on_a_second_episode() {
        let mut t = WalLagTracker::new();
        let grow = |t: &mut WalLagTracker, base: i64| {
            let mut fired = Vec::new();
            for i in 1..=WAL_APPLY_LAG_GROWING_POLLS {
                fired = t.observe(&[lag_row(
                    "candles_1s",
                    base + i64::from(i) * 2_000,
                    base - WAL_APPLY_LAG_MIN_TXN,
                )]);
            }
            fired
        };
        assert_eq!(grow(&mut t, 100_000).len(), 1, "first episode must page");

        // Apply catches up completely — below the floor clears everything.
        assert!(
            t.observe(&[lag_row("candles_1s", 500_000, 500_000)])
                .is_empty()
        );
        assert_eq!(
            t.reported_count(),
            0,
            "recovery must clear the report latch"
        );

        assert_eq!(
            grow(&mut t, 600_000).len(),
            1,
            "second episode must page too"
        );
    }

    /// The blind sentinel is a value no honest reading can produce, which is
    /// what lets an alarm distinguish "nothing is suspended" from "I cannot
    /// see". A positive or zero sentinel would be indistinguishable from
    /// health — the exact defect being fixed.
    #[test]
    fn the_blind_gauge_sentinel_can_never_collide_with_a_real_reading() {
        assert!(
            WAL_SUSPENDED_TABLES_GAUGE_BLIND < 0.0,
            "a real suspended-table count is always >= 0, so the blind sentinel must be \
             negative or an alarm cannot tell UNKNOWN from HEALTHY"
        );
        assert!(
            WAL_PROBE_BLIND_AFTER_FAILURES >= 2,
            "declaring blindness on a single failed probe would page on ordinary transients"
        );
    }

    #[test]
    fn test_tracker_rising_edge_fires_once_per_episode() {
        let mut t = WalSuspensionTracker::new();
        // Poll 1: ticks suspends → rising edge.
        let d1 = t.observe(&[row("ticks", true), row("candles_1m", false)]);
        assert_eq!(d1.newly_suspended.len(), 1);
        assert_eq!(d1.newly_suspended[0].name, "ticks");
        assert!(d1.recovered.is_empty());
        assert_eq!(d1.currently_suspended, 1);
        // Polls 2..10: still suspended → NO re-fire (Rule 4 edge latch).
        for _ in 0..9 {
            let d = t.observe(&[row("ticks", true), row("candles_1m", false)]);
            assert!(
                d.newly_suspended.is_empty(),
                "persistent suspension must not re-fire the rising edge"
            );
            assert!(d.recovered.is_empty());
            assert_eq!(d.currently_suspended, 1);
        }
    }

    /// BITE (2026-08-26, second round): a table that SAYS it is healthy on a
    /// partial poll must be believed.
    ///
    /// The first version of `observe_with_completeness` restored every name in
    /// `delta.recovered` without asking whether the table had actually been
    /// ABSENT. So a table present in `rows` with `suspended: false` — a
    /// first-hand recovery report — was re-latched. With drift that makes every
    /// poll partial (the `AllRowsSkipped` shape this module already has a
    /// variant for), the falling edge became unreachable and the gauge stuck
    /// above zero forever: a permanent page for a healthy table, which is
    /// strictly worse than the false recovery it replaced.
    #[test]
    fn a_partial_view_still_believes_a_table_that_reports_itself_healthy() {
        let mut t = WalSuspensionTracker::new();
        t.observe(&[row("ticks", true), row("market_depth", true)]);
        assert_eq!(t.currently_suspended(), 2);

        // Partial poll: `ticks` is PRESENT and says healthy; `market_depth`'s
        // row failed to parse and is simply absent.
        let d = t.observe_with_completeness(&[row("ticks", false)], false);
        assert_eq!(
            d.recovered,
            vec!["ticks".to_string()],
            "a table that reported itself healthy recovered, partial view or not"
        );
        assert_eq!(
            d.currently_suspended, 1,
            "only the table the view could not SEE stays latched"
        );
        assert_eq!(t.currently_suspended(), 1);
    }

    /// And the leak: permanent drift must not make the latch permanent.
    #[test]
    fn persistent_drift_does_not_strand_a_healthy_table_in_the_latch_forever() {
        let mut t = WalSuspensionTracker::new();
        t.observe(&[row("ticks", true)]);
        assert_eq!(t.currently_suspended(), 1);
        // 500 consecutive PARTIAL polls, every one of them reporting `ticks`
        // healthy. The gauge must reach zero and stay there.
        for i in 0..500 {
            let d = t.observe_with_completeness(&[row("ticks", false)], false);
            assert_eq!(
                d.currently_suspended, 0,
                "poll {i}: ticks reported healthy and must not be re-latched"
            );
        }
        assert_eq!(t.currently_suspended(), 0);
    }

    /// The lag map's own doc claimed it was "bounded by the table count
    /// (~30 in this product)" — caller convention, not a bound. `row.name` is
    /// server-supplied, so a QuestDB that starts reporting per-partition names
    /// would grow it for the process lifetime.
    ///
    /// REWRITTEN 2026-09-08 with the eviction fix. The original built its
    /// scenario by sending the over-cap name in a poll of its OWN — which,
    /// once absence on a COMPLETE view evicts, legitimately means "the server
    /// now has exactly one table", so the map empties and the newcomer is
    /// admitted with room to spare. The old shape was never the real one
    /// either: `wal_tables()` returns EVERY table on EVERY poll, so the cap
    /// can only ever be reached by a single poll carrying more names than the
    /// ceiling. Testing it that way exercises the refusal for real instead of
    /// through an arrangement the server cannot produce.
    #[test]
    fn the_lag_tracker_refuses_a_new_table_past_its_ceiling() {
        let mut t = WalLagTracker::new();
        let full: Vec<WalTableRow> = (0..MAX_LAG_TRACKED_TABLES)
            .map(|i| lag_row(&format!("t{i}"), 100, 100))
            .collect();
        t.observe(&full);
        assert_eq!(t.tracked_len(), MAX_LAG_TRACKED_TABLES);

        // The real shape: one poll naming every existing table PLUS a new one.
        let mut over_cap = full.clone();
        over_cap.push(lag_row("one_too_many", 100, 100));
        t.observe(&over_cap);
        assert_eq!(
            t.tracked_len(),
            MAX_LAG_TRACKED_TABLES,
            "past the ceiling a NEW table is refused; the map is a fixed size"
        );
        assert!(
            !t.tracked_names().any(|n| n == "one_too_many"),
            "the refused name must not be the one that got in"
        );

        // An ALREADY-tracked table keeps working — refusal must not blind the
        // detector to what it was already watching.
        let mut climbing = over_cap.clone();
        climbing[0] = lag_row("t0", 500_000, 100);
        let fired = t.observe(&climbing);
        assert!(
            fired.is_empty(),
            "one poll is not yet the growing condition"
        );
        assert_eq!(t.tracked_len(), MAX_LAG_TRACKED_TABLES);
    }
    /// BITE (2026-08-26): a PARTIAL view must never report a recovery.
    ///
    /// The falling edge is derived from ABSENCE, and `parse_wal_tables_response`
    /// skips a malformed row defensively — so before this fix, one row failing
    /// to parse made a still-suspended table emit a false "recovered" `info!`,
    /// clear its latch and drop out of `tv_questdb_wal_suspended_tables`. On
    /// the one failure mode where ILP keeps ACKing and every loss counter reads
    /// zero, the alarm would have gone green while the table stayed suspended.
    #[test]
    fn a_partial_observation_never_reports_a_recovery() {
        let mut t = WalSuspensionTracker::new();
        t.observe(&[row("ticks", true), row("market_depth", true)]);
        assert_eq!(t.currently_suspended(), 2);

        // `market_depth`'s row failed to parse, so it is simply absent.
        let d = t.observe_with_completeness(&[row("ticks", true)], false);
        assert!(
            d.recovered.is_empty(),
            "a table absent from a PARTIAL view has not recovered — it was not seen"
        );
        assert_eq!(
            d.currently_suspended, 2,
            "the gauge must keep counting the table the partial view could not see"
        );
        assert_eq!(t.currently_suspended(), 2, "and the latch must survive");

        // The very same absence on a COMPLETE view IS a recovery — the
        // distinction is the whole point, not a blanket refusal to ever fall.
        let d = t.observe_with_completeness(&[row("ticks", true)], true);
        assert_eq!(d.recovered, vec!["market_depth".to_string()]);
        assert_eq!(d.currently_suspended, 1);
    }

    /// A partial view may still ADD knowledge: a table it DID see suspended is
    /// really suspended, so the rising edge fires as normal. Refusing to page
    /// on a partial poll would trade a false recovery for a missed detection,
    /// which is the same class of error in the other direction.
    #[test]
    fn a_partial_observation_still_fires_the_rising_edge() {
        let mut t = WalSuspensionTracker::new();
        let d = t.observe_with_completeness(&[row("ticks", true)], false);
        assert_eq!(d.newly_suspended.len(), 1);
        assert_eq!(d.newly_suspended[0].name, "ticks");
        assert_eq!(d.currently_suspended, 1);
    }

    /// The count itself: `skipped` must be the number of rows that arrived and
    /// did not become a `WalTableRow`, because that count is what decides
    /// whether the poll is treated as complete.
    #[test]
    fn the_skipped_count_is_the_rows_that_did_not_parse() {
        let body = serde_json::json!({
            "columns": [{"name": "name"}, {"name": "suspended"}],
            "dataset": [
                ["ticks", true],
                ["market_depth", "true"],   // string, not bool — skipped
                "not-an-array",             // not a row at all — skipped
                ["candles_1m", false],
            ],
        });
        let (rows, skipped) = parse_wal_tables_response(&body).expect("two rows survive");
        assert_eq!(rows.len(), 2);
        assert_eq!(skipped, 2);
    }

    #[test]
    fn test_tracker_falling_edge_on_recovery_and_disappearance() {
        let mut t = WalSuspensionTracker::new();
        t.observe(&[row("ticks", true), row("candles_1m", true)]);
        assert_eq!(t.currently_suspended(), 2);
        // ticks resumes (suspended=false); candles_1m DISAPPEARS entirely
        // (dropped table) — BOTH are falling edges.
        let d = t.observe(&[row("ticks", false)]);
        assert!(d.newly_suspended.is_empty());
        let mut recovered = d.recovered.clone();
        recovered.sort();
        assert_eq!(recovered, vec!["candles_1m", "ticks"]);
        assert_eq!(d.currently_suspended, 0);
    }

    #[test]
    fn test_tracker_flapping_refires_per_new_episode() {
        let mut t = WalSuspensionTracker::new();
        assert_eq!(t.observe(&[row("ticks", true)]).newly_suspended.len(), 1);
        assert_eq!(t.observe(&[row("ticks", false)]).recovered.len(), 1);
        // A NEW suspension episode is a genuine new incident → re-fire.
        let d = t.observe(&[row("ticks", true)]);
        assert_eq!(
            d.newly_suspended.len(),
            1,
            "a new episode after recovery must re-fire"
        );
    }

    #[test]
    fn test_tracker_multi_table_single_poll() {
        let mut t = WalSuspensionTracker::new();
        let d = t.observe(&[row("a", true), row("b", true), row("c", false)]);
        assert_eq!(d.newly_suspended.len(), 2);
        assert_eq!(d.currently_suspended, 2);
    }

    #[test]
    fn test_tracker_duplicate_names_emit_once_per_poll() {
        // 2026-07-10 hostile-review LOW: two rows with the SAME name in
        // one response (unreachable in practice) must produce ONE
        // newly_suspended entry, never N pages per poll.
        let mut t = WalSuspensionTracker::new();
        let d = t.observe(&[row("ticks", true), row("ticks", true)]);
        assert_eq!(d.newly_suspended.len(), 1);
        assert_eq!(d.currently_suspended, 1);
    }

    #[test]
    fn test_tracker_suspicious_empty_guard() {
        // 2026-07-10 hostile-review LOW: an empty dataset while tables
        // are latched suspended is SUSPICIOUS (server mid-start), not a
        // mass recovery — the task loop skips observe() on it.
        let mut t = WalSuspensionTracker::new();
        assert!(
            !t.is_suspicious_empty(&[]),
            "empty rows with an EMPTY latch is a legitimate no-WAL-tables answer"
        );
        t.observe(&[row("ticks", true)]);
        assert!(
            t.is_suspicious_empty(&[]),
            "empty rows with a NON-EMPTY latch must be suspicious"
        );
        assert!(
            !t.is_suspicious_empty(&[row("ticks", false)]),
            "a non-empty response is never suspicious — normal observe path"
        );
        // The latch survives the skipped poll: the next honest poll with
        // the table still suspended must NOT re-fire the rising edge.
        let d = t.observe(&[row("ticks", true)]);
        assert!(
            d.newly_suspended.is_empty(),
            "latch preserved across the suspicious-empty skip"
        );
    }

    #[test]
    fn test_probe_failure_labels_are_static_and_distinct() {
        let labels = [
            WalProbeFailure::Http.as_str(),
            WalProbeFailure::Status.as_str(),
            WalProbeFailure::Parse.as_str(),
            WalProbeFailure::MissingColumn.as_str(),
        ];
        let set: std::collections::HashSet<_> = labels.iter().collect();
        assert_eq!(set.len(), labels.len(), "labels must be distinct");
    }

    #[test]
    fn test_poll_interval_and_backoff_sane() {
        // Too short = wasted QuestDB budget; too long = slow detection.
        assert!(WAL_SUSPENSION_POLL_INTERVAL_SECS >= 30);
        assert!(WAL_SUSPENSION_POLL_INTERVAL_SECS <= 300);
        assert!(WAL_WATCHER_RESPAWN_BACKOFF_SECS >= 1);
        assert!(WAL_WATCHER_RESPAWN_BACKOFF_SECS <= 30);
        // The query constant must stay URL-safe (no raw spaces) and target
        // wal_tables() with a * projection (rename-tolerant).
        assert!(!WAL_TABLES_QUERY_URLENCODED.contains(' '));
        assert!(WAL_TABLES_QUERY_URLENCODED.contains("wal_tables()"));
        assert!(WAL_TABLES_QUERY_URLENCODED.contains("select%20*%20from"));
    }

    /// A refused connection never reached the database, so its attempt is
    /// given back; an answer, even an error one, did.
    #[tokio::test]
    async fn test_exec_resume_tells_a_refused_connection_from_an_answer() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let config = |http_port| QuestDbConfig {
            host: "127.0.0.1".to_string(),
            http_port,
            pg_port: 8812,
            ilp_port: 9009,
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut request = [0u8; 4096];
            let _read = socket.read(&mut request).await.expect("request");
            socket
                .write_all(b"HTTP/1.1 500 x\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
                .await
                .expect("reply");
        });
        let answered = exec_resume(&config(port), "ALTER TABLE t RESUME WAL;")
            .await
            .expect_err("a 500 is a failure");
        assert!(!answered.never_sent, "{}", answered.reason);
        server.await.expect("server");
        // The listener is gone with its task.
        let refused = exec_resume(&config(port), "ALTER TABLE t RESUME WAL;")
            .await
            .expect_err("nobody listens");
        assert!(refused.never_sent, "{}", refused.reason);
    }

    #[tokio::test]
    async fn test_spawn_supervised_wal_suspension_watcher_keeps_running() {
        // The supervisor is an infinite loop — its JoinHandle must NOT
        // resolve in normal operation (the inner watcher parks on its 60s
        // ticker; port 1 probes fail soft). Mirrors the disk-watcher guard.
        let cfg = QuestDbConfig {
            host: "127.0.0.1".to_string(),
            http_port: 1,
            pg_port: 8812,
            ilp_port: 9009,
        };
        let handle = spawn_supervised_wal_suspension_watcher(cfg);
        tokio::task::yield_now().await;
        assert!(
            !handle.is_finished(),
            "supervisor must keep running, not exit after spawning the watcher"
        );
        handle.abort();
    }

    /// Plan item 51d: applied THROUGH a target, not equal to the sequencer.
    #[test]
    fn test_wal_applied_through_reads_the_writer_against_a_target() {
        let rows = vec![lag_row("candles_1m", 20, 12), row("ticks", true)];
        assert_eq!(
            wal_applied_through(&rows, "candles_1m", 12),
            AppliedThrough::Reached
        );
        assert_eq!(
            wal_applied_through(&rows, "candles_1m", 11),
            AppliedThrough::Reached
        );
        assert_eq!(
            wal_applied_through(&rows, "candles_1m", 13),
            AppliedThrough::Behind {
                writer_txn: 12,
                target_txn: 13
            }
        );
        assert_eq!(
            wal_applied_through(&rows, "ticks", 0),
            AppliedThrough::Suspended
        );
        assert_eq!(
            wal_applied_through(&rows, "candles_5m", 0),
            AppliedThrough::NotReported
        );
        let unreadable = vec![row("candles_1m", false)];
        assert_eq!(
            wal_applied_through(&unreadable, "candles_1m", 0),
            AppliedThrough::TxnUnreadable
        );
        assert_eq!(
            wal_applied_through(&[], "candles_1m", 0),
            AppliedThrough::NotReported
        );
    }

    /// Plan item 51d: the archiver and the readiness wait share one probe,
    /// and it still fails closed on a row it could not parse.
    #[test]
    fn test_fetch_wal_tables_is_shared_and_fails_closed_on_a_skipped_row() {
        let src = include_str!("wal_suspension_watcher.rs");
        let prod = src.split("#[cfg(test)]").next().unwrap_or("");
        let body = prod
            .split("pub async fn fetch_wal_tables(")
            .nth(1)
            .and_then(|s| s.split("\n}\n").next())
            .unwrap_or("");
        assert!(body.contains("if skipped > 0 {"));
        assert!(body.contains("anyhow::bail!("));
        assert!(body.contains("read_body_capped(response)"));
        let archive = include_str!("partition_archive.rs");
        assert!(archive.contains("wal_suspension_watcher::fetch_wal_tables("));
    }

    // -- 2026-12-24: unknown is never zero ---------------------------------

    #[test]
    fn test_apply_lag_reading_is_unknown_when_any_number_is_missing() {
        let full = vec![lag_row("ticks", 10, 7), lag_row("order_audit", 5, 5)];
        assert_eq!(apply_lag_reading(&full, true), Some(3));
        assert_eq!(apply_lag_reading(&full, false), None, "partial poll");
        assert_eq!(apply_lag_reading(&[], true), None, "empty reply");
        for drop_writer in [true, false] {
            let mut rows = full.clone();
            if drop_writer {
                rows[1].writer_txn = None;
            } else {
                rows[1].sequencer_txn = None;
            }
            assert_eq!(tables_without_apply_numbers(&rows), 1);
            assert_eq!(apply_lag_reading(&rows, true), None);
        }
        assert_eq!(tables_without_apply_numbers(&full), 0);
    }

    #[test]
    fn test_apply_lag_gauge_value_shows_minus_one_when_unknown() {
        assert!((apply_lag_gauge_value(None) - WAL_APPLY_LAG_GAUGE_UNKNOWN).abs() < f64::EPSILON);
        assert!(apply_lag_gauge_value(None) < 0.0);
        assert!((apply_lag_gauge_value(Some(0)) - 0.0).abs() < f64::EPSILON);
        assert!((apply_lag_gauge_value(Some(8)) - 8.0).abs() < f64::EPSILON);
    }

    /// A reply whose lag columns were renamed: every row parses, no number is
    /// there, and the poll must not count as clean.
    #[test]
    fn a_reply_without_the_two_numbers_is_unknown_and_not_clean() {
        let body = json!({
            "columns": header(&["name", "suspended", "writerTransaction", "sequencerTransaction"]),
            "dataset": [["ticks", false, 10, 10], ["order_audit", false, 4, 4]],
        });
        let (rows, skipped) = parse_wal_tables_response(&body).expect("rows parse");
        assert_eq!(skipped, 0);
        assert_eq!(apply_lag_reading(&rows, true), None);
        assert_eq!(
            probe_verdict(skipped + tables_without_apply_numbers(&rows), 0, 0, false),
            crate::wal_applied_watermark::ProbeVerdict::Unsafe
        );
    }

    // -- 2026-12-24: the disk the resume decision reads ---------------------

    #[test]
    fn test_resume_disk_evidence_waits_when_the_probe_reads_another_disk() {
        use crate::disk_health_watcher::DiskHealthOutcome;
        use crate::wal_auto_resume::DiskEvidence;
        let roomy = DiskHealthOutcome::Ok {
            free_bytes: 90,
            total_bytes: 100,
        };
        assert_eq!(resume_disk_evidence(&roomy, true), DiskEvidence::Healthy);
        assert_eq!(resume_disk_evidence(&roomy, false), DiskEvidence::Unknown);
        let failed = DiskHealthOutcome::ProbeFailed { reason: "x" };
        assert_eq!(resume_disk_evidence(&failed, true), DiskEvidence::Unknown);
    }

    // -- 2026-12-24: the resume itself, against a pretend QuestDB -----------

    /// Answers every request with `reply`, or never answers when it is
    /// `None`, and records each request line.
    async fn mock_questdb(
        reply: Option<&'static str>,
    ) -> (QuestDbConfig, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = std::sync::Arc::clone(&seen);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let log = std::sync::Arc::clone(&log);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let text = String::from_utf8_lossy(&buf[..n]).into_owned();
                    log.lock()
                        .expect("log")
                        .push(text.lines().next().unwrap_or("").to_string());
                    match reply {
                        Some(reply) => {
                            let _ = stream.write_all(reply.as_bytes()).await;
                        }
                        None => tokio::time::sleep(Duration::from_secs(60)).await,
                    }
                });
            }
        });
        let cfg = QuestDbConfig {
            host: "127.0.0.1".to_string(),
            http_port: port,
            pg_port: 1,
            ilp_port: 1,
        };
        (cfg, seen)
    }

    const REPLY_OK: &str = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
    const REPLY_REFUSED: &str =
        "HTTP/1.1 400 Bad Request\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";

    #[tokio::test]
    async fn test_exec_resume_reads_yes_no_slow_and_gone() {
        let (yes, seen) = mock_questdb(Some(REPLY_OK)).await;
        exec_resume(&yes, "ALTER TABLE ticks RESUME WAL;")
            .await
            .expect("a 200 is a resume");
        let line = seen.lock().expect("log")[0].clone();
        assert!(line.starts_with("GET /exec?query=ALTER"), "{line}");
        assert!(line.contains("ticks") && line.contains("RESUME"), "{line}");

        let (no, _) = mock_questdb(Some(REPLY_REFUSED)).await;
        let err = exec_resume(&no, "ALTER TABLE ticks RESUME WAL;")
            .await
            .expect_err("a 400 is not a resume");
        assert!(err.reason.contains("400") && !err.never_sent, "{err:?}");

        // The statement was sent and may still run, so the attempt is spent.
        let (slow, _) = mock_questdb(None).await;
        let err = exec_resume(&slow, "ALTER TABLE ticks RESUME WAL;")
            .await
            .expect_err("no answer is not a resume");
        assert!(
            err.reason.contains("request failed") && !err.never_sent,
            "{err:?}"
        );

        let gone = QuestDbConfig {
            http_port: 1,
            ..slow
        };
        let err = exec_resume(&gone, "X").await.expect_err("nobody listens");
        assert!(err.never_sent, "{err:?}");
    }

    /// The minute row's `questdb_resume_attempts` counts statements SENT: a
    /// refused connection sent none, and the ledger gives that try back.
    #[test]
    fn test_was_sent_leaves_out_a_statement_that_never_left() {
        let failed = |never_sent| {
            Err(ResumeFailure {
                reason: "x".to_string(),
                never_sent,
            })
        };
        assert!(was_sent(&Ok(())));
        assert!(was_sent(&failed(false)), "no answer: it may still run");
        assert!(!was_sent(&failed(true)));
        let src = include_str!("wal_suspension_watcher.rs");
        let body = src
            .split_once("async fn resume_suspended_tables(")
            .and_then(|(_, rest)| rest.split_once("\n}\n"))
            .expect("the resume step")
            .0;
        let guard = body.find("if was_sent(&answer) {").expect("guarded");
        let note = body.find("note_resume_attempt()").expect("counted");
        assert!(guard < note, "{body}");
    }

    /// A table that stays stopped is retried up to the budget and then left
    /// alone; a tight or unreadable disk sends nothing at all.
    #[tokio::test]
    async fn test_resume_suspended_tables_stops_after_its_budget() {
        use crate::wal_auto_resume::{DiskEvidence, MAX_RESUME_ATTEMPTS_PER_EPISODE, ResumeLedger};
        for reply in [REPLY_OK, REPLY_REFUSED] {
            let (cfg, seen) = mock_questdb(Some(reply)).await;
            let mut ledger = ResumeLedger::new();
            let stuck = row("ticks", true);
            for disk in [DiskEvidence::Tight, DiskEvidence::Unknown] {
                resume_suspended_tables(&cfg, &[&stuck], disk, &mut ledger).await;
            }
            assert!(seen.lock().expect("log").is_empty(), "no room, no resume");
            for _ in 0..10 {
                resume_suspended_tables(&cfg, &[&stuck], DiskEvidence::Healthy, &mut ledger).await;
            }
            assert_eq!(
                seen.lock().expect("log").len(),
                MAX_RESUME_ATTEMPTS_PER_EPISODE as usize
            );
            // The table came back and stopped again: a fresh budget.
            ledger.clear("ticks");
            resume_suspended_tables(&cfg, &[&stuck], DiskEvidence::Healthy, &mut ledger).await;
            assert_eq!(
                seen.lock().expect("log").len(),
                MAX_RESUME_ATTEMPTS_PER_EPISODE as usize + 1
            );
        }
    }

    #[tokio::test]
    async fn an_unsafe_table_name_is_never_sent() {
        use crate::wal_auto_resume::{DiskEvidence, ResumeLedger};
        let (cfg, seen) = mock_questdb(Some(REPLY_OK)).await;
        let bad = row("ticks; DROP TABLE ticks", true);
        resume_suspended_tables(
            &cfg,
            &[&bad],
            DiskEvidence::Healthy,
            &mut ResumeLedger::new(),
        )
        .await;
        assert!(seen.lock().expect("log").is_empty());
    }

    #[test]
    fn test_blocking_in_flight_guard_single_flight_and_drop_release() {
        static TEST_FLAG: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        let first = BlockingInFlightGuard::try_acquire(&TEST_FLAG);
        assert!(first.is_some(), "first acquire succeeds");
        assert!(
            BlockingInFlightGuard::try_acquire(&TEST_FLAG).is_none(),
            "second acquire must fail while first guard is held"
        );
        drop(first);
        // Also verify release on unwind/panic inside a moved closure.
        let second = BlockingInFlightGuard::try_acquire(&TEST_FLAG).expect("re-acquire after drop");
        let panicked = std::panic::catch_unwind(move || {
            let _guard = second;
            panic!("simulated blocking task panic");
        });
        assert!(panicked.is_err());
        assert!(
            BlockingInFlightGuard::try_acquire(&TEST_FLAG).is_some(),
            "RAII drop guard must release flag even after panic"
        );
    }

    async fn spawn_raw_http_responder(response: String) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let port = listener.local_addr().expect("local addr").port();
        let handle = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let resp = response.clone();
                tokio::spawn(async move {
                    let mut raw = Vec::new();
                    let mut tmp = [0u8; 4096];
                    while raw.len() < 16 * 1024 {
                        match stream.read(&mut tmp).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                let take = n.min(16 * 1024 - raw.len());
                                raw.extend_from_slice(&tmp[..take]);
                                if raw.windows(4).any(|w| w == b"\r\n\r\n") {
                                    break;
                                }
                            }
                        }
                    }
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        (format!("http://127.0.0.1:{port}/exec"), handle)
    }

    #[tokio::test]
    async fn test_wave49_probe_wal_tables_covers_200_status_parse_and_http_error() {
        // 1. HTTP 200 valid QuestDB JSON -> Ok((rows, 0)).
        let valid_body = r#"{"columns":[{"name":"name"},{"name":"suspended"},{"name":"writerTxn"},{"name":"sequencerTxn"},{"name":"errorTag"},{"name":"errorMessage"}],"dataset":[["ticks",false,10,10,"",""],["market_depth",true,5,9,"IO","disk full"]]}"#;
        let ok_resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{valid_body}",
            valid_body.len()
        );
        let (ok_url, ok_srv) = spawn_raw_http_responder(ok_resp).await;
        let (rows, skipped) = probe_wal_tables(&format!("{ok_url}?query=select+1"))
            .await
            .expect("200 valid JSON must parse");
        assert_eq!(skipped, 0);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].name, "ticks");
        assert!(!rows[0].suspended);
        assert_eq!(rows[1].name, "market_depth");
        assert!(rows[1].suspended);
        assert_eq!(rows[1].writer_txn, Some(5));
        assert_eq!(rows[1].sequencer_txn, Some(9));
        assert_eq!(rows[1].error_tag.as_deref(), Some("IO"));
        assert_eq!(rows[1].error_message.as_deref(), Some("disk full"));

        // Also exercise shared `fetch_wal_tables` on the same healthy stub.
        let client = crate::http_client::build_probe_client(60).expect("probe client");
        let fetched = fetch_wal_tables(&client, &ok_url)
            .await
            .expect("fetch_wal_tables valid 200");
        assert_eq!(fetched.len(), 2);
        ok_srv.abort();

        // 2. Non-2xx status -> WalProbeFailure::Status.
        let status_resp =
            "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 4\r\nConnection: close\r\n\r\nbusy"
                .to_string();
        let (status_url, status_srv) = spawn_raw_http_responder(status_resp).await;
        assert_eq!(
            probe_wal_tables(&status_url).await,
            Err(WalProbeFailure::Status)
        );
        assert!(
            fetch_wal_tables(&client, &status_url)
                .await
                .expect_err("fetch_wal_tables non-2xx")
                .to_string()
                .contains("503")
        );
        status_srv.abort();

        // 3. HTTP 200 malformed non-JSON body -> WalProbeFailure::Parse.
        let bad_json_resp =
            "HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\nnot-json{{"
                .to_string();
        let (bad_json_url, bad_json_srv) = spawn_raw_http_responder(bad_json_resp).await;
        assert_eq!(
            probe_wal_tables(&bad_json_url).await,
            Err(WalProbeFailure::Parse)
        );
        assert!(
            fetch_wal_tables(&client, &bad_json_url)
                .await
                .expect_err("fetch_wal_tables malformed JSON")
                .to_string()
                .contains("not JSON")
        );
        bad_json_srv.abort();

        // 4. HTTP 200 JSON with partial/unparseable row: `fetch_wal_tables` fails closed.
        let partial_body = r#"{"columns":[{"name":"name"},{"name":"suspended"}],"dataset":[["ticks",false],["bad_row","not_a_bool"]]}"#;
        let partial_resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{partial_body}",
            partial_body.len()
        );
        let (partial_url, partial_srv) = spawn_raw_http_responder(partial_resp).await;
        let (partial_rows, partial_skipped) = probe_wal_tables(&partial_url)
            .await
            .expect("probe_wal_tables keeps good rows and reports skipped count");
        assert_eq!(partial_rows.len(), 1);
        assert_eq!(partial_skipped, 1);
        assert!(
            fetch_wal_tables(&client, &partial_url)
                .await
                .expect_err("fetch_wal_tables must fail closed on skipped rows")
                .to_string()
                .contains("skipped 1 unparseable")
        );
        partial_srv.abort();

        // 5. Closed-port network failure -> WalProbeFailure::Http.
        let closed_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral closed port");
        let closed_port = closed_listener.local_addr().expect("addr").port();
        drop(closed_listener);
        let closed_url = format!("http://127.0.0.1:{closed_port}/exec?query=select+1");
        assert_eq!(
            probe_wal_tables(&closed_url).await,
            Err(WalProbeFailure::Http)
        );
        assert!(fetch_wal_tables(&client, &closed_url).await.is_err());
    }

    #[test]
    fn test_wave49_wal_emitters_and_ws_frame_spill_queue_budget_ceiling_clamp() {
        emit_wal_apply_lag_gauge(Some(42));
        emit_wal_apply_lag_gauge(None);
        emit_wal_lag(&[("ticks".to_string(), 150)]);
        emit_wal_delta(&WalSuspensionDelta {
            newly_suspended: vec![
                WalTableRow {
                    name: "ticks".to_string(),
                    suspended: true,
                    writer_txn: Some(5),
                    sequencer_txn: Some(12),
                    error_tag: Some("IO".to_string()),
                    error_message: Some("no space".to_string()),
                },
                WalTableRow {
                    name: "candles_1m".to_string(),
                    suspended: true,
                    writer_txn: None,
                    sequencer_txn: None,
                    error_tag: None,
                    error_message: None,
                },
            ],
            recovered: vec!["market_depth".to_string()],
            currently_suspended: 2,
        });

        // Cover `ws_frame_spill::wal_queue_budget_from_ceiling` upper ceiling clamp
        // (`share > WAL_QUEUE_MAX_BYTES_CEILING` -> 2 GiB) without modifying `ws_frame_spill.rs`.
        const TWO_GIB: u64 = 2 * 1024 * 1024 * 1024;
        assert_eq!(
            crate::ws_frame_spill::wal_queue_budget_from_ceiling(Some(64 * 1024 * 1024 * 1024)),
            TWO_GIB
        );
        assert_eq!(
            crate::ws_frame_spill::wal_queue_budget_from_ceiling(Some(u64::MAX)),
            TWO_GIB
        );
    }

    #[tokio::test]
    async fn test_wave50_attempt_auto_resume_empty_in_flight_and_loopback_stub() {
        use crate::wal_auto_resume::ResumeLedger;

        let (cfg, seen) = mock_questdb(Some(REPLY_OK)).await;
        let mut ledger = ResumeLedger::new();

        // 1. Empty / healthy-only rows return immediately with zero HTTP calls.
        attempt_auto_resume(&cfg, &[], &mut ledger).await;
        attempt_auto_resume(&cfg, &[row("ticks", false)], &mut ledger).await;
        assert!(seen.lock().expect("log").is_empty());

        // 2. While `RESUME_PROBE_IN_FLIGHT` is held, `attempt_auto_resume` skips
        //    spawning a duplicate blocking probe and treats disk evidence as Unknown.
        {
            let _in_flight = BlockingInFlightGuard::try_acquire(&RESUME_PROBE_IN_FLIGHT)
                .expect("acquire RESUME_PROBE_IN_FLIGHT");
            attempt_auto_resume(&cfg, &[row("ticks", true)], &mut ledger).await;
        }
        assert!(
            seen.lock().expect("log").is_empty(),
            "probe_in_flight must yield DiskEvidence::Unknown and send no RESUME WAL"
        );

        // 3. With the gate released, `attempt_auto_resume` runs the real blocking
        //    `statvfs` probe and routes through `resume_suspended_tables` against the
        //    loopback mock stub cleanly without panicking.
        attempt_auto_resume(&cfg, &[row("ticks", true)], &mut ledger).await;
    }
}
