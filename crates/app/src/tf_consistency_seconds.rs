//! Daily look at the 1-second candles.
//!
//! The timeframe check compares every longer candle with the 1-minute one.
//! Nothing compared the 1-second candles with anything, although the paper
//! fill report prices from them. After the daily check this adds up the
//! seconds of each minute for a small group of contracts and compares open,
//! high, low, close and volume with the stored minute, by the same rule
//! ([`compare_tf`]).
//!
//! Findings go to `tf_consistency_audit` with `tf` = [`SECONDS_TF_LABEL`] and
//! one log line. No page: a price more than a second late is in the minute
//! candle and, by design, not always in its second, so a few differences a
//! day are expected.
//!
//! Honest limits: a sample ([`SAMPLE_CONTRACTS`] busiest contracts of the
//! day), not every contract; one 1-second read scans that day's whole table on
//! the database, so the reads are spaced [`READ_SPACING_SECS`] apart.

use std::collections::BTreeMap;
use std::time::Duration;

use chrono::NaiveDate;
use tickvault_common::config::QuestDbConfig;
use tickvault_storage::tf_consistency_audit_persistence::{
    TfConsistencyAuditWriter, TfConsistencyFinding,
};
use tickvault_trading::candles::TfIndex;
use tracing::{info, warn};

use crate::tf_consistency_boot::{
    CandleRow, FindingDraft, TF_VERIFY_1M_ROW_LIMIT, TfCompareCounts, compare_tf,
    dedup_sorted_rows, deterministic_run_ts_nanos, http_get_text, is_allowlisted_segment,
    ist_day_start_nanos, parse_1m_dataset, parse_instruments_dataset, select_1m_sql,
};
use crate::tf_consistency_readiness::{
    snapshot_sequencer_txns, tables_applied, wait_for_sealed_candles,
};

/// `tf_consistency_audit.tf` of a finding of this check.
pub const SECONDS_TF_LABEL: &str = "1s_to_1m";

/// Contracts looked at each day: the day's busiest.
pub const SAMPLE_CONTRACTS: usize = 10;

/// Pause between two contracts' reads.
const READ_SPACING_SECS: u64 = 5;

/// How long one read may take on the database.
const READ_TIMEOUT_SECS: u64 = 60;

/// More seconds than a session holds (23,400), so a longer reply is refused.
const SECONDS_ROW_LIMIT: usize = 24_000;

/// Up to 10 minutes for the database to apply the day's last seconds.
const APPLIED_POLL_SECS: u64 = 30;
const APPLIED_POLLS: u32 = 20;

/// Findings stored per contract; the rest are counted in the log line only.
const MAX_FINDINGS_PER_CONTRACT: usize = 200;

const MICROS_PER_DAY: i64 = 86_400 * 1_000_000;
const NANOS_PER_SEC: i64 = 1_000_000_000;

/// The day's busiest contracts, most packets first. Pure.
fn busiest_sql(day_start_ist_nanos: i64) -> String {
    let start = day_start_ist_nanos / 1_000;
    let end = start.saturating_add(MICROS_PER_DAY);
    format!(
        "SELECT security_id, segment, sum(tick_count) AS packets FROM candles_1m \
         WHERE feed = 'dhan' AND ts >= {start} AND ts < {end} \
         GROUP BY security_id, segment \
         ORDER BY packets DESC, security_id, segment LIMIT {SAMPLE_CONTRACTS}"
    )
}

/// One contract's 1-second candles of the day, in the column order of
/// [`select_1m_sql`]. Pure.
fn seconds_sql(security_id: i64, segment: &str, day_start_ist_nanos: i64) -> String {
    let start = day_start_ist_nanos / 1_000;
    let end = start.saturating_add(MICROS_PER_DAY);
    let fetch_limit = SECONDS_ROW_LIMIT.saturating_add(1);
    format!(
        "SELECT (ts / 1) * 1000 AS ts_nanos, open, high, low, close, volume, tick_count \
         FROM candles_1s \
         WHERE security_id = {security_id} AND segment = '{segment}' AND feed = 'dhan' \
         AND ts >= {start} AND ts < {end} ORDER BY ts ASC LIMIT {fetch_limit}"
    )
}

/// The minutes whose seconds do not add up to them. Pure, O(rows log rows).
fn compare_seconds(
    seconds: Vec<CandleRow>,
    minutes: &[CandleRow],
    day_start_ist_nanos: i64,
    sealed_through_secs_of_day: Option<i64>,
) -> (Vec<FindingDraft>, TfCompareCounts) {
    let (seconds, _) = dedup_sorted_rows(seconds);
    let (mut findings, counts) = compare_tf(
        TfIndex::M1,
        &seconds,
        minutes,
        day_start_ist_nanos,
        sealed_through_secs_of_day,
    );
    for finding in &mut findings {
        finding.tf = SECONDS_TF_LABEL;
    }
    (findings, counts)
}

/// A candle reply, refused when it hit its row limit.
fn whole_dataset(body: &str, limit: usize) -> Result<Vec<CandleRow>, String> {
    match parse_1m_dataset(body, limit)? {
        (rows, false) => Ok(rows),
        (_, true) => Err(format!("more than {limit} rows")),
    }
}

/// Runs the check for `date` and logs one line. Cold, once a day, after the
/// timeframe check; a failure never touches that check's result.
pub async fn run_seconds_sample(questdb: &QuestDbConfig, date: NaiveDate) {
    match check_sample(questdb, date).await {
        Ok(checked) => info!(
            %date,
            contracts = checked.contracts,
            contracts_not_read = checked.not_read,
            minutes_compared = checked.minutes,
            minutes_not_explained = checked.findings,
            by_design = checked.by_design,
            not_stored = checked.not_stored,
            examples = %checked.examples.join(" | "),
            "1-second candles compared with the 1-minute ones for the day's busiest contracts"
        ),
        Err(reason) => warn!(
            %date,
            %reason,
            "the 1-second candles were not checked today"
        ),
    }
}

#[derive(Default)]
struct Checked {
    contracts: usize,
    not_read: usize,
    minutes: u64,
    findings: usize,
    by_design: u64,
    not_stored: usize,
    examples: Vec<String>,
}

async fn check_sample(questdb: &QuestDbConfig, date: NaiveDate) -> Result<Checked, String> {
    let exec_url = format!("http://{}:{}/exec", questdb.host, questdb.http_port);
    let client = tickvault_storage::http_client::build_probe_client(READ_TIMEOUT_SECS)
        .map_err(|err| err.to_string())?;
    let day_start = ist_day_start_nanos(date);
    let ready = wait_for_sealed_candles(&client, &exec_url, date, day_start).await;
    if let Err(reason) = ready.verdict {
        return Err(format!("the candles were not final: {}", reason.as_str()));
    }
    wait_until_applied(&client, &exec_url).await?;

    let sample = read(&client, &exec_url, &busiest_sql(day_start)).await?;
    let (sample, _) = parse_instruments_dataset(&sample, SAMPLE_CONTRACTS)?;
    let mut writer = TfConsistencyAuditWriter::new(questdb);
    let mut checked = Checked::default();
    let mut per_field: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut last_reason = "no 1-minute candle is stored for the day".to_string();
    for (security_id, segment) in sample {
        // The segment goes back into the next query.
        if !is_allowlisted_segment(&segment) {
            continue;
        }
        // One contract that cannot be read never costs the others' findings.
        let (seconds, minutes) =
            match read_contract(&client, &exec_url, security_id, &segment, day_start).await {
                Ok(rows) => rows,
                Err(reason) => {
                    checked.not_read = checked.not_read.saturating_add(1);
                    last_reason = reason;
                    continue;
                }
            };
        let (findings, counts) = compare_seconds(
            seconds,
            &minutes,
            day_start,
            ready.sealed_through_secs_of_day,
        );
        checked.contracts += 1;
        checked.minutes = checked.minutes.saturating_add(counts.buckets_compared);
        checked.by_design = checked
            .by_design
            .saturating_add(counts.attributed_extreme)
            .saturating_add(counts.attributed_first_trade);
        checked.findings = checked.findings.saturating_add(findings.len());
        for finding in &findings {
            let seen = per_field.entry(finding.field).or_default();
            *seen = seen.saturating_add(1);
        }
        for finding in findings.iter().take(MAX_FINDINGS_PER_CONTRACT) {
            let row = audit_row(finding, security_id, &segment, day_start);
            if writer.append_finding(&row).is_err() {
                checked.not_stored = checked.not_stored.saturating_add(1);
            }
        }
        tokio::time::sleep(Duration::from_secs(READ_SPACING_SECS)).await;
    }
    checked.examples = per_field
        .iter()
        .map(|(field, count)| format!("{field}={count}"))
        .collect();
    if checked.findings > 0 {
        tickvault_storage::off_worker::off_worker(|| writer.flush())
            .map_err(|err| format!("{} finding(s) not stored: {err:#}", checked.findings))?;
    }
    // Nothing read is not a clean day.
    if checked.contracts == 0 {
        return Err(last_reason);
    }
    Ok(checked)
}

/// One contract's 1-second and 1-minute candles of the day.
async fn read_contract(
    client: &reqwest::Client,
    exec_url: &str,
    security_id: i64,
    segment: &str,
    day_start_ist_nanos: i64,
) -> Result<(Vec<CandleRow>, Vec<CandleRow>), String> {
    let sql = seconds_sql(security_id, segment, day_start_ist_nanos);
    let seconds = whole_dataset(&read(client, exec_url, &sql).await?, SECONDS_ROW_LIMIT)?;
    let sql = select_1m_sql("dhan", security_id, segment, day_start_ist_nanos);
    let minutes = whole_dataset(&read(client, exec_url, &sql).await?, TF_VERIFY_1M_ROW_LIMIT)?;
    Ok((seconds, minutes))
}

async fn read(client: &reqwest::Client, exec_url: &str, sql: &str) -> Result<String, String> {
    http_get_text(client, exec_url, sql)
        .await
        .map_err(|(reason, _)| reason)
}

/// Waits until both tables have applied every write they were given.
async fn wait_until_applied(client: &reqwest::Client, exec_url: &str) -> Result<(), String> {
    let tables = [TfIndex::S1.table_name(), TfIndex::M1.table_name()];
    for _ in 0..APPLIED_POLLS {
        let rows =
            tickvault_storage::wal_suspension_watcher::fetch_wal_tables(client, exec_url).await;
        if rows.is_ok_and(|rows| tables_applied(&snapshot_sequencer_txns(&tables, &rows), &rows)) {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_secs(APPLIED_POLL_SECS)).await;
    }
    Err("the database had not applied the day's candles".to_string())
}

fn audit_row(
    finding: &FindingDraft,
    security_id: i64,
    segment: &str,
    day_start_ist_nanos: i64,
) -> TfConsistencyFinding {
    TfConsistencyFinding {
        run_ts_ist_nanos: deterministic_run_ts_nanos(day_start_ist_nanos),
        trading_date_ist_nanos: day_start_ist_nanos,
        feed: "dhan",
        security_id,
        segment: segment.to_string(),
        tf: finding.tf,
        bucket_ts_ist_nanos: day_start_ist_nanos
            .saturating_add(finding.bucket_secs_of_day.saturating_mul(NANOS_PER_SEC)),
        category: finding.category,
        field: finding.field,
        stored_value: finding.stored_value,
        recomputed_value: finding.recomputed_value,
        stored_volume: finding.stored_volume,
        recomputed_volume: finding.recomputed_volume,
        one_m_rows: finding.one_m_rows,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: i64 = 20_811 * 86_400 * NANOS_PER_SEC;
    /// 10:00:00 IST.
    const TEN: i64 = 36_000;

    fn candle(secs_of_day: i64, prices: [f64; 4], volume: i64) -> CandleRow {
        let [open, high, low, close] = prices;
        CandleRow {
            ts_nanos: DAY + secs_of_day * NANOS_PER_SEC,
            open,
            high,
            low,
            close,
            volume,
            tick_count: 1,
        }
    }

    #[test]
    fn test_compare_seconds_finds_a_minute_its_seconds_do_not_add_up_to() {
        let seconds = vec![
            candle(TEN + 30, [101.0, 103.0, 101.0, 102.0], 20),
            candle(TEN, [100.0, 101.0, 99.0, 101.0], 10),
            candle(TEN + 60, [102.0, 102.0, 102.0, 102.0], 5),
        ];
        let first = candle(TEN, [100.0, 103.0, 99.0, 102.0], 30);
        let good = [first, candle(TEN + 60, [102.0, 102.0, 102.0, 102.0], 5)];
        let (findings, counts) = compare_seconds(seconds.clone(), &good, DAY, None);
        assert!(findings.is_empty(), "{findings:?}");
        assert_eq!(counts.buckets_compared, 2);

        // The minute's volume is one trade short of its seconds.
        let short = [
            CandleRow {
                volume: 29,
                ..first
            },
            good[1],
        ];
        let (findings, _) = compare_seconds(seconds.clone(), &short, DAY, None);
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!(
            (findings[0].field, findings[0].tf),
            ("volume", SECONDS_TF_LABEL)
        );
        assert_eq!(findings[0].recomputed_volume, 30);
        let row = audit_row(&findings[0], 13, "IDX_I", DAY);
        assert_eq!((row.tf, row.security_id), (SECONDS_TF_LABEL, 13));
        assert_eq!(row.bucket_ts_ist_nanos, first.ts_nanos);

        // Seconds with no minute at all are a finding too.
        let (findings, _) = compare_seconds(seconds.clone(), &good[..1], DAY, None);
        assert_eq!(findings.len(), 1, "{findings:?}");

        // A minute that had not closed when it was read is not judged.
        let (findings, counts) = compare_seconds(seconds, &short, DAY, Some(TEN));
        assert!(findings.is_empty());
        assert_eq!(counts.unsealed_at_read, 2);
    }

    #[test]
    fn test_seconds_sql_and_busiest_sql_read_one_bounded_day() {
        let (start, end) = (DAY / 1_000, DAY / 1_000 + MICROS_PER_DAY);
        for sql in [busiest_sql(DAY), seconds_sql(13, "IDX_I", DAY)] {
            assert!(
                sql.contains(&format!("ts >= {start} AND ts < {end}")),
                "{sql}"
            );
            assert!(sql.contains("feed = 'dhan'"), "{sql}");
        }
        assert!(busiest_sql(DAY).ends_with("LIMIT 10"));
        let sql = seconds_sql(13, "IDX_I", DAY);
        assert!(sql.contains("FROM candles_1s WHERE security_id = 13 AND segment = 'IDX_I'"));
        assert!(sql.ends_with("LIMIT 24001"));
    }

    /// Nothing listens on port 1: `http_get_text` reports it, and the check
    /// gives up with a reason instead of reading as clean.
    #[tokio::test(start_paused = true)]
    async fn test_run_seconds_sample_gives_up_when_http_get_text_finds_no_database() {
        let questdb = QuestDbConfig {
            host: "127.0.0.1".to_string(),
            http_port: 1,
            pg_port: 1,
            ilp_port: 1,
        };
        let client =
            tickvault_storage::http_client::build_probe_client(READ_TIMEOUT_SECS).expect("client");
        assert!(
            http_get_text(&client, "http://127.0.0.1:1/exec", "select 1")
                .await
                .is_err()
        );
        let day = NaiveDate::from_ymd_opt(2026, 1, 5).expect("a past day");
        let result = check_sample(&questdb, day).await;
        assert!(result.is_err_and(|reason| reason.contains("had not applied")));
        run_seconds_sample(&questdb, day).await;
    }

    #[test]
    fn test_whole_dataset_refuses_a_cut_reply() {
        let body = r#"{"dataset":[[1000,1.0,1.0,1.0,1.0,1,1],[2000,1.0,1.0,1.0,1.0,1,1]]}"#;
        assert_eq!(whole_dataset(body, 2).map(|rows| rows.len()), Ok(2));
        assert!(whole_dataset(body, 1).is_err());
        assert!(whole_dataset("not json", 2).is_err());
    }
}
