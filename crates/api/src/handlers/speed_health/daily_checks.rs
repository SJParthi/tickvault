//! "Daily checks": one line for each check that runs after the close, with
//! the last day it answered for and what it said. One bounded row per table.
//!
//! The long-candle check saves one row for the run itself and one for each
//! thing it finds wrong. The run's row is read when the day has one; a day
//! without it (before 2026-12-24, or a row that could not be saved) is read
//! from its findings and the "day passed" marker file.
//! A check with no saved answer is grey, never green.

use std::path::Path;

use chrono::NaiveDate;
use serde_json::Value;

use super::{
    CONSERVATION_LOOKBACK_DAYS, CONSERVATION_STALE_DAYS, Light, QueryOutcome, SECS_PER_DAY,
    Section, Tile, column_value, group_digits, ist_literal, outcome_reason, query_rows, short_text,
};
use tickvault_storage::dhan_live_crossverify_persistence::DHAN_LIVE_XVERIFY_DAILY_TABLE;
use tickvault_storage::expiry_scope_audit_persistence::EXPIRY_SCOPE_AUDIT_TABLE;
use tickvault_storage::feed_scoreboard_persistence::FEED_SCOREBOARD_DAILY_TABLE;
use tickvault_storage::tf_consistency_audit_persistence::{
    RUN_SUMMARY_CATEGORY, TF_CONSISTENCY_AUDIT_TABLE,
};

/// Where the app keeps its "done for the day" marker files, and the long-candle
/// check's file name around the date. The app crate owns both;
/// `test_the_pass_marker_name_matches_the_app` fails when they move.
const DAILY_MARKER_DIR: &str = "data/state/daily";
const LONG_CANDLE_MARKER_PREFIX: &str = "tf-consistency-";
const MARKER_SUFFIX: &str = ".marker";

/// The `tf` of the 1-second sample's findings, which share the long-candle
/// check's table. A few a day are expected there, and none is about a long
/// candle. The app crate owns the name; the same test pins it.
const SECONDS_SAMPLE_TF: &str = "1s_to_1m";

/// Most marker files looked at: about 400 are kept.
const MARKER_SCAN_MAX: usize = 4_096;

/// What the four checks last saved.
pub(crate) struct DailyChecks {
    pub cross_verify: QueryOutcome,
    pub long_candles: QueryOutcome,
    /// The newest day the long-candle check passed.
    pub long_candles_passed: Option<NaiveDate>,
    pub option_month: QueryOutcome,
    pub report_card: QueryOutcome,
}

/// The newest day's price check against Dhan. A day can hold one row per
/// answer; a day that ever read `diverged` stays that way, so that row comes
/// first, then the newest attempt.
pub(crate) fn cross_verify_sql(ist_now: i64, lookback_days: i64) -> String {
    format!(
        "SELECT trading_date_ist, outcome, cells_diverged, minutes_compared, instruments, \
         missing_live_traded, attempt_at, \
         CASE WHEN outcome = 'diverged' THEN 1 ELSE 0 END differs \
         FROM {DHAN_LIVE_XVERIFY_DAILY_TABLE} WHERE ts >= '{}' AND feed = 'dhan' \
         ORDER BY trading_date_ist DESC, differs DESC, attempt_at DESC LIMIT 1",
        ist_literal(ist_now - lookback_days * SECS_PER_DAY),
    )
}

fn since(ist_now: i64) -> String {
    ist_literal(ist_now - CONSERVATION_LOOKBACK_DAYS * SECS_PER_DAY)
}

/// The newest day's row about the run itself, or one of its findings when the
/// day has no such row. Rows are never counted: the run's own is one of them.
/// A trading day can hold both a Pass-1 (`15:45`) and a Pass-2 post-MCX
/// (`23:34`/`23:59`) run-summary row; worst-first severity ranks failures
/// (`mismatch` > `blind` > `degraded`) above `pass`, and `pass` above
/// `no_data`, so a Pass-2 MCX failure is never hidden behind Pass-1 `pass`
/// and a quiet Pass-2 `no_data` never hides a Pass-1 `pass`.
/// The 1-second sample's findings are left out.
fn long_candles_sql(ist_now: i64) -> String {
    format!(
        "SELECT trading_date_ist, run_status, findings, buckets_compared, ts, \
         CASE WHEN category = '{RUN_SUMMARY_CATEGORY}' THEN 1 ELSE 0 END is_run, \
         CASE run_status WHEN 'mismatch' THEN 4 WHEN 'blind' THEN 3 \
         WHEN 'degraded' THEN 2 WHEN 'pass' THEN 1 ELSE 0 END severity \
         FROM {TF_CONSISTENCY_AUDIT_TABLE} WHERE ts >= '{}' AND feed = 'dhan' \
         AND tf <> '{SECONDS_SAMPLE_TF}' \
         ORDER BY trading_date_ist DESC, is_run DESC, severity DESC, ts DESC LIMIT 1",
        since(ist_now)
    )
}

/// The newest day's option-month check. A restart after the close runs it
/// again, and a run that could not wait for the day's last candles saves
/// `partial`: it must not hide the day's finished answer, so a wrong option
/// comes first, then a clean day, then the newest of the rest.
fn option_month_sql(ist_now: i64) -> String {
    format!(
        "SELECT trading_date_ist, verdict, contracts_checked, off_expiry, expired, ts, \
         CASE WHEN verdict = 'violation' THEN 2 WHEN verdict = 'clean' THEN 1 ELSE 0 END said \
         FROM {EXPIRY_SCOPE_AUDIT_TABLE} WHERE ts >= '{}' AND feed = 'dhan' \
         ORDER BY trading_date_ist DESC, said DESC, ts DESC LIMIT 1",
        since(ist_now)
    )
}

fn report_card_sql(ist_now: i64) -> String {
    format!(
        "SELECT trading_date_ist, outcome, ticks_captured, disconnects_market \
         FROM {FEED_SCOREBOARD_DAILY_TABLE} WHERE ts >= '{}' AND feed = 'dhan' \
         ORDER BY ts DESC LIMIT 1",
        since(ist_now)
    )
}

/// The newest day in the marker folder's `<prefix><date>.marker` names.
/// O(files), at most [`MARKER_SCAN_MAX`].
fn newest_marker_day(dir: &Path, prefix: &str) -> Option<NaiveDate> {
    std::fs::read_dir(dir)
        .ok()?
        .take(MARKER_SCAN_MAX)
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name();
            let day = name
                .to_str()?
                .strip_prefix(prefix)?
                .strip_suffix(MARKER_SUFFIX)?;
            NaiveDate::parse_from_str(day, "%Y-%m-%d").ok()
        })
        .max()
}

/// Reads all four at once; the marker folder is listed off the async workers.
pub(super) async fn read_daily_checks(
    client: &reqwest::Client,
    base_url: &str,
    ist_now: i64,
) -> DailyChecks {
    let (cross, long, month, card) = (
        cross_verify_sql(ist_now, CONSERVATION_LOOKBACK_DAYS),
        long_candles_sql(ist_now),
        option_month_sql(ist_now),
        report_card_sql(ist_now),
    );
    let (cross_verify, long_candles, option_month, report_card, passed) = tokio::join!(
        query_rows(client, base_url, &cross),
        query_rows(client, base_url, &long),
        query_rows(client, base_url, &month),
        query_rows(client, base_url, &card),
        crate::response_cache::run_blocking_bounded(|| {
            newest_marker_day(Path::new(DAILY_MARKER_DIR), LONG_CANDLE_MARKER_PREFIX)
        }),
    );
    DailyChecks {
        cross_verify,
        long_candles,
        long_candles_passed: passed.flatten(),
        option_month,
        report_card,
    }
}

/// What a check said, in plain words.
struct Answer {
    words: String,
    light: Light,
    detail: String,
}

fn answer(words: &str, light: Light, detail: String) -> Answer {
    Answer {
        words: words.to_string(),
        light,
        detail,
    }
}

/// The IST day a stored `trading_date_ist` cell names.
fn cell_day(columns: &[String], row: &[Value]) -> Option<NaiveDate> {
    let text = column_value(columns, row, "trading_date_ist")?.as_str()?;
    NaiveDate::parse_from_str(text.get(..10)?, "%Y-%m-%d").ok()
}

fn cell_text<'a>(columns: &[String], row: &'a [Value], name: &str) -> &'a str {
    column_value(columns, row, name)
        .and_then(Value::as_str)
        .unwrap_or("")
}

/// A stored count, or "unknown".
fn cell_count(columns: &[String], row: &[Value], name: &str) -> String {
    column_value(columns, row, name)
        .and_then(Value::as_u64)
        .map_or_else(|| "unknown".to_string(), group_digits)
}

fn no_answer_tile(label: &str) -> Tile {
    Tile::new(label, "no answer saved", Light::Grey).with_detail("nothing in the last 14 days")
}

/// Puts the day in front of the answer. A good answer that is too old turns
/// amber: it says nothing about the days after it.
fn dated_tile(label: &str, day: Option<NaiveDate>, answer: Answer, ist_now: i64) -> Tile {
    let today = chrono::DateTime::from_timestamp(ist_now, 0).map(|t| t.date_naive());
    let (Some(day), Some(today)) = (day, today) else {
        return Tile::new(label, "unknown day", Light::Grey);
    };
    let age_days = today.signed_duration_since(day).num_days();
    let value = format!("{day}: {}", answer.words);
    if answer.light == Light::Green && !(0..=CONSERVATION_STALE_DAYS).contains(&age_days) {
        return Tile::new(label, value, Light::Amber)
            .with_detail("a newer check may be missing; a long holiday stretch can also do this");
    }
    Tile::new(label, value, answer.light).with_detail(answer.detail)
}

/// One check's tile from its newest row.
fn row_tile(
    label: &str,
    outcome: &QueryOutcome,
    ist_now: i64,
    judge: fn(&[String], &[Value]) -> Answer,
) -> Tile {
    match outcome {
        QueryOutcome::Rows { columns, rows } => rows.first().map_or_else(
            || no_answer_tile(label),
            |row| dated_tile(label, cell_day(columns, row), judge(columns, row), ist_now),
        ),
        other => Tile::new(label, "could not read", Light::Grey).with_detail(outcome_reason(other)),
    }
}

fn judge_cross_verify(columns: &[String], row: &[Value]) -> Answer {
    let count = |name| cell_count(columns, row, name);
    let detail = format!(
        "{} differences · {} minutes compared · {} traded minutes missing",
        count("cells_diverged"),
        count("minutes_compared"),
        count("missing_live_traded"),
    );
    match cell_text(columns, row, "outcome") {
        "clean" => answer("same prices as Dhan", Light::Green, detail),
        "diverged" => answer("differences found", Light::Red, detail),
        "partial" => answer("only part was compared", Light::Amber, detail),
        "blind" => answer("nothing could be compared", Light::Amber, detail),
        "degraded" => answer("the check did not finish", Light::Amber, detail),
        "no_data" => answer("no prices to compare", Light::Grey, detail),
        other => answer(&short_text(other), Light::Grey, detail),
    }
}

fn judge_option_month(columns: &[String], row: &[Value]) -> Answer {
    let count = |name| cell_count(columns, row, name);
    let detail = format!(
        "{} options checked · {} in another month · {} expired",
        count("contracts_checked"),
        count("off_expiry"),
        count("expired"),
    );
    match cell_text(columns, row, "verdict") {
        "clean" => answer("all in the right month", Light::Green, detail),
        "violation" => answer("wrong options found", Light::Red, detail),
        "partial" => answer("only part was checked", Light::Amber, detail),
        other => answer(&short_text(other), Light::Grey, detail),
    }
}

fn judge_report_card(columns: &[String], row: &[Value]) -> Answer {
    let count = |name| cell_count(columns, row, name);
    let detail = format!(
        "{} price messages · {} drops in market hours",
        count("ticks_captured"),
        count("disconnects_market"),
    );
    match cell_text(columns, row, "outcome") {
        "complete" => answer("complete", Light::Green, detail),
        "partial" => answer("part of the day is missing", Light::Amber, detail),
        "degraded" => answer("some figures could not be read", Light::Amber, detail),
        "feed_off" => answer("the feed was off", Light::Grey, detail),
        other => answer(&short_text(other), Light::Grey, detail),
    }
}

/// The long-candle check: the newest of the saved row and "a day that passed"
/// (marker). For the same day the run's own row decides; a day with only
/// findings and a marker passed on a later run.
fn long_candles_tile(checks: &DailyChecks, ist_now: i64) -> Tile {
    const LABEL: &str = "Long candles match the 1-minute ones";
    let QueryOutcome::Rows { columns, rows } = &checks.long_candles else {
        return row_tile(LABEL, &checks.long_candles, ist_now, judge_long_candles);
    };
    let found = rows.first().and_then(|row| cell_day(columns, row));
    let run_row = rows
        .first()
        .is_some_and(|row| !cell_text(columns, row, "run_status").is_empty());
    match checks.long_candles_passed {
        Some(passed) if found.is_none_or(|day| passed > day || (passed == day && !run_row)) => {
            dated_tile(
                LABEL,
                Some(passed),
                answer("all match", Light::Green, String::new()),
                ist_now,
            )
        }
        _ => row_tile(LABEL, &checks.long_candles, ist_now, judge_long_candles),
    }
}

fn judge_long_candles(columns: &[String], row: &[Value]) -> Answer {
    let count = |name| cell_count(columns, row, name);
    let detail = format!("{} candles compared", count("buckets_compared"));
    match cell_text(columns, row, "run_status") {
        "pass" => answer("all match", Light::Green, detail),
        "mismatch" => answer(
            &format!("{} differences found", count("findings")),
            Light::Red,
            detail,
        ),
        "degraded" => answer("the check did not finish", Light::Amber, detail),
        "blind" => answer("nothing could be compared", Light::Amber, detail),
        "no_data" => answer("no candles to compare", Light::Grey, detail),
        // A finding without the run's own row.
        "" => answer("differences found", Light::Red, String::new()),
        other => answer(&short_text(other), Light::Grey, detail),
    }
}

/// One line per check.
pub(super) fn daily_checks_section(checks: &DailyChecks, ist_now: i64) -> Section {
    Section {
        title: "Daily checks",
        note: "The last day each check after the close saved an answer for, and what it said."
            .to_string(),
        tiles: vec![
            row_tile(
                "Prices match Dhan's own record",
                &checks.cross_verify,
                ist_now,
                judge_cross_verify,
            ),
            long_candles_tile(checks, ist_now),
            row_tile(
                "Options are in the right month",
                &checks.option_month,
                ist_now,
                judge_option_month,
            ),
            row_tile(
                "Daily report card",
                &checks.report_card,
                ist_now,
                judge_report_card,
            ),
        ],
    }
}

#[cfg(test)]
impl DailyChecks {
    /// Every read failed.
    pub(super) fn unreachable() -> Self {
        Self {
            cross_verify: QueryOutcome::Unreachable,
            long_candles: QueryOutcome::Unreachable,
            long_candles_passed: None,
            option_month: QueryOutcome::Unreachable,
            report_card: QueryOutcome::Unreachable,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// 2026-10-30 (Friday) 18:00:00 IST, stored as if UTC.
    const NOW: i64 = 1_793_383_200;

    fn one_row(cells: &[(&str, Value)]) -> QueryOutcome {
        QueryOutcome::Rows {
            columns: cells.iter().map(|(name, _)| (*name).to_string()).collect(),
            rows: vec![cells.iter().map(|(_, v)| v.clone()).collect()],
        }
    }

    fn no_rows() -> QueryOutcome {
        QueryOutcome::Rows {
            columns: Vec::new(),
            rows: Vec::new(),
        }
    }

    fn day(text: &str) -> Value {
        json!(format!("{text}T00:00:00.000000Z"))
    }

    fn date(text: &str) -> NaiveDate {
        NaiveDate::parse_from_str(text, "%Y-%m-%d").expect("date")
    }

    fn good_day() -> DailyChecks {
        DailyChecks {
            cross_verify: one_row(&[
                ("trading_date_ist", day("2026-10-30")),
                ("outcome", json!("clean")),
                ("cells_diverged", json!(0)),
                ("minutes_compared", json!(80_000)),
                ("missing_live_traded", json!(0)),
            ]),
            long_candles: no_rows(),
            long_candles_passed: Some(date("2026-10-30")),
            option_month: one_row(&[
                ("trading_date_ist", day("2026-10-30")),
                ("verdict", json!("clean")),
                ("contracts_checked", json!(21_000)),
                ("off_expiry", json!(0)),
                ("expired", json!(0)),
            ]),
            report_card: one_row(&[
                ("trading_date_ist", day("2026-10-30")),
                ("outcome", json!("complete")),
                ("ticks_captured", json!(64_000_000)),
                ("disconnects_market", json!(2)),
            ]),
        }
    }

    #[test]
    fn test_a_good_day_reads_green_on_all_four_checks() {
        let section = daily_checks_section(&good_day(), NOW);
        assert_eq!(section.tiles.len(), 4);
        for tile in &section.tiles {
            assert_eq!(tile.status, Light::Green, "{}: {}", tile.label, tile.value);
            assert!(tile.value.starts_with("2026-10-30: "), "{}", tile.value);
        }
        assert_eq!(section.tiles[0].value, "2026-10-30: same prices as Dhan");
        assert!(
            section.tiles[0]
                .detail
                .starts_with("0 differences · 80,000 minutes compared")
        );
    }

    #[test]
    fn test_no_saved_answer_and_no_database_are_grey_never_green() {
        let empty = DailyChecks {
            cross_verify: no_rows(),
            long_candles: no_rows(),
            long_candles_passed: None,
            option_month: no_rows(),
            report_card: no_rows(),
        };
        for tile in daily_checks_section(&empty, NOW).tiles {
            assert_eq!(
                (tile.value.as_str(), tile.status),
                ("no answer saved", Light::Grey)
            );
        }
        for tile in daily_checks_section(&DailyChecks::unreachable(), NOW).tiles {
            assert_eq!(
                (tile.value.as_str(), tile.status),
                ("could not read", Light::Grey)
            );
        }
        // A pass marker alone never covers a findings table nobody could read.
        let mut unread = DailyChecks::unreachable();
        unread.long_candles_passed = Some(date("2026-10-30"));
        assert_eq!(long_candles_tile(&unread, NOW).status, Light::Grey);
    }

    #[test]
    fn test_bad_answers_are_red_and_an_old_good_answer_is_amber() {
        let mut checks = good_day();
        checks.cross_verify = one_row(&[
            ("trading_date_ist", day("2026-10-30")),
            ("outcome", json!("diverged")),
            ("cells_diverged", json!(1_234)),
        ]);
        checks.option_month = one_row(&[
            ("trading_date_ist", day("2026-10-20")),
            ("verdict", json!("clean")),
        ]);
        let tiles = daily_checks_section(&checks, NOW).tiles;
        assert_eq!(tiles[0].status, Light::Red);
        assert!(tiles[0].detail.starts_with("1,234 differences"));
        assert_eq!(tiles[2].status, Light::Amber);
        assert!(tiles[2].detail.contains("may be missing"));
    }

    /// Every answer a check can save has its own words and light. Only the
    /// clean one is green, and an answer this page does not know is shown grey.
    #[test]
    fn test_every_saved_answer_has_its_own_words_and_light() {
        type Judge = fn(&[String], &[Value]) -> Answer;
        let cross: (&str, Judge, &[(&str, Light, &str)]) = (
            "outcome",
            judge_cross_verify,
            &[
                ("clean", Light::Green, "same prices as Dhan"),
                ("diverged", Light::Red, "differences found"),
                ("partial", Light::Amber, "only part was compared"),
                ("blind", Light::Amber, "nothing could be compared"),
                ("degraded", Light::Amber, "the check did not finish"),
                ("no_data", Light::Grey, "no prices to compare"),
                ("later_word", Light::Grey, "later_word"),
            ],
        );
        let month: (&str, Judge, &[(&str, Light, &str)]) = (
            "verdict",
            judge_option_month,
            &[
                ("clean", Light::Green, "all in the right month"),
                ("violation", Light::Red, "wrong options found"),
                ("partial", Light::Amber, "only part was checked"),
                ("later_word", Light::Grey, "later_word"),
            ],
        );
        let card: (&str, Judge, &[(&str, Light, &str)]) = (
            "outcome",
            judge_report_card,
            &[
                ("complete", Light::Green, "complete"),
                ("partial", Light::Amber, "part of the day is missing"),
                ("degraded", Light::Amber, "some figures could not be read"),
                ("feed_off", Light::Grey, "the feed was off"),
                ("later_word", Light::Grey, "later_word"),
            ],
        );
        for (column, judge, answers) in [cross, month, card] {
            for &(saved, light, words) in answers {
                let row = one_row(&[
                    ("trading_date_ist", day("2026-10-30")),
                    (column, json!(saved)),
                ]);
                let tile = row_tile("check", &row, NOW, judge);
                assert_eq!(tile.value, format!("2026-10-30: {words}"));
                assert_eq!(tile.status, light, "{saved}");
                assert!(tile.detail.contains("unknown"), "{}", tile.detail);
            }
            // A row that names no day is not an answer for today.
            let undated = one_row(&[(column, json!("clean"))]);
            let tile = row_tile("check", &undated, NOW, judge);
            assert_eq!(
                (tile.value.as_str(), tile.status),
                ("unknown day", Light::Grey)
            );
        }
    }

    #[test]
    fn test_long_candles_use_the_newer_of_findings_and_pass() {
        // A finding row of a day with no row about the run itself.
        let found = |d: &str| one_row(&[("trading_date_ist", day(d)), ("run_status", Value::Null)]);
        let mut checks = good_day();
        checks.long_candles = found("2026-10-29");
        assert_eq!(long_candles_tile(&checks, NOW).status, Light::Green);
        checks.long_candles = found("2026-10-30");
        assert_eq!(
            long_candles_tile(&checks, NOW).status,
            Light::Green,
            "a later run of the same day passed"
        );
        checks.long_candles_passed = Some(date("2026-10-29"));
        let tile = long_candles_tile(&checks, NOW);
        assert_eq!(tile.status, Light::Red);
        assert_eq!(tile.value, "2026-10-30: differences found");
    }

    /// The check also saves one row per run. Counted as a finding, it made a
    /// day that could not be checked read "1 differences found".
    #[test]
    fn test_regression_the_run_row_is_an_answer_and_never_counted_as_a_finding() {
        let run = |status: &str, findings: u64| {
            one_row(&[
                ("trading_date_ist", day("2026-10-30")),
                ("run_status", json!(status)),
                ("findings", json!(findings)),
                ("buckets_compared", json!(90_000)),
            ])
        };
        let mut checks = good_day();
        checks.long_candles_passed = Some(date("2026-10-29"));
        for (status, findings, value, light) in [
            ("pass", 0, "all match", Light::Green),
            ("mismatch", 1_500, "1,500 differences found", Light::Red),
            ("degraded", 0, "the check did not finish", Light::Amber),
            ("blind", 0, "nothing could be compared", Light::Amber),
            ("no_data", 0, "no candles to compare", Light::Grey),
        ] {
            checks.long_candles = run(status, findings);
            let tile = long_candles_tile(&checks, NOW);
            assert_eq!(tile.value, format!("2026-10-30: {value}"));
            assert_eq!(tile.status, light, "{status}");
        }
        // The same day's pass file never covers a run that found something.
        checks.long_candles_passed = Some(date("2026-10-30"));
        checks.long_candles = run("mismatch", 2);
        assert_eq!(long_candles_tile(&checks, NOW).status, Light::Red);
        let sql = long_candles_sql(NOW);
        assert!(!sql.contains("count("), "{sql}");
        assert!(sql.contains("category = 'run_summary'") && sql.contains("is_run DESC"));
        // The 1-second sample saves its expected few differences in the same
        // table; on a day with no run row one of them read as a red long candle.
        assert!(sql.contains("AND tf <> '1s_to_1m'"), "{sql}");
    }

    #[test]
    fn test_newest_marker_day_reads_only_this_checks_markers() {
        let dir = std::env::temp_dir().join(format!("tv-daily-checks-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        for name in [
            "tf-consistency-2026-10-28.marker",
            "tf-consistency-2026-10-29.marker",
            "tf-consistency-2026-10-30.marker.tmp",
            "dhan-live-crossverify-2026-10-30.marker",
        ] {
            std::fs::write(dir.join(name), "x").expect("marker");
        }
        assert_eq!(
            newest_marker_day(&dir, LONG_CANDLE_MARKER_PREFIX),
            Some(date("2026-10-29"))
        );
        std::fs::remove_dir_all(&dir).expect("clean up");
        assert_eq!(newest_marker_day(&dir, LONG_CANDLE_MARKER_PREFIX), None);
    }

    #[test]
    fn test_cross_verify_sql_and_the_other_queries_are_one_bounded_row() {
        for sql in [
            cross_verify_sql(NOW, CONSERVATION_LOOKBACK_DAYS),
            long_candles_sql(NOW),
            option_month_sql(NOW),
            report_card_sql(NOW),
        ] {
            assert!(sql.starts_with("SELECT trading_date_ist, "), "{sql}");
            assert!(sql.contains(" WHERE ts >= '2026-10-16T18:00:00.000000Z' AND feed = 'dhan'"));
            assert!(sql.ends_with(" DESC LIMIT 1"), "{sql}");
        }
        assert!(
            cross_verify_sql(NOW, 1)
                .contains("ORDER BY trading_date_ist DESC, differs DESC, attempt_at DESC")
        );
        // Regression (2026-12-24): a `partial` re-run hid a finished answer.
        let month = option_month_sql(NOW);
        for part in [
            "CASE WHEN verdict = 'violation' THEN 2 WHEN verdict = 'clean' THEN 1 ELSE 0 END said",
            "ORDER BY trading_date_ist DESC, said DESC, ts DESC LIMIT 1",
        ] {
            assert!(month.contains(part), "{month}");
        }
    }

    #[test]
    fn test_ist_now_secs_is_five_and_a_half_hours_ahead_of_utc() {
        let ahead = super::super::ist_now_secs() - chrono::Utc::now().timestamp();
        assert!((19_795..=19_801).contains(&ahead), "{ahead}");
    }

    #[tokio::test]
    async fn test_query_rows_reads_a_closed_port_as_unreachable() {
        let client = reqwest::Client::new();
        let outcome = query_rows(&client, "http://127.0.0.1:1", "SELECT 1").await;
        assert_eq!(outcome, QueryOutcome::Unreachable);
    }

    #[test]
    fn test_the_pass_marker_name_matches_the_app() {
        let read = |file: &str| {
            let path = format!("{}/../app/src/{file}", env!("CARGO_MANIFEST_DIR"));
            std::fs::read_to_string(&path).unwrap_or_else(|err| panic!("{path}: {err}"))
        };
        let markers = read("daily_task_marker.rs");
        assert!(markers.contains(&format!("DAILY_MARKER_DIR: &str = \"{DAILY_MARKER_DIR}\"")));
        assert!(markers.contains(&format!("MARKER_SUFFIX: &str = \"{MARKER_SUFFIX}\"")));
        assert!(
            read("tf_consistency_seconds.rs")
                .contains(&format!("SECONDS_TF_LABEL: &str = \"{SECONDS_SAMPLE_TF}\""))
        );
        let task = LONG_CANDLE_MARKER_PREFIX.trim_end_matches('-');
        assert!(
            read("tf_consistency_boot.rs")
                .contains(&format!("TF_CONSISTENCY_MARKER_TASK: &str = \"{task}\""))
        );
    }

    /// RT-4 P1-2: a trading day can hold both a Pass-1 (`15:45`) and a Pass-2
    /// post-MCX (`23:34`/`23:59`) `run_summary` row. Worst-first severity must
    /// rank Pass-2 `mismatch`/`blind`/`degraded` ahead of Pass-1 `pass`, keep
    /// Pass-1 `pass` ahead of a quiet Pass-2 `no_data`, and ignore the extra
    /// trailing `ts`/`is_run`/`severity` columns cleanly in the row parser.
    #[test]
    fn test_long_candles_sql_worst_first_severity_ordering_and_extra_columns() {
        let sql = long_candles_sql(NOW);
        for part in [
            "SELECT trading_date_ist, run_status, findings, buckets_compared, ts, ",
            "CASE run_status WHEN 'mismatch' THEN 4 WHEN 'blind' THEN 3 WHEN 'degraded' THEN 2 WHEN 'pass' THEN 1 ELSE 0 END severity",
            "ORDER BY trading_date_ist DESC, is_run DESC, severity DESC, ts DESC LIMIT 1",
        ] {
            assert!(sql.contains(part), "missing `{part}` in SQL: {sql}");
        }

        // Mirror the exact SQL sort key `(trading_date_ist DESC, is_run DESC, severity DESC, ts DESC)`.
        let severity_of = |status: &str| -> u8 {
            match status {
                "mismatch" => 4,
                "blind" => 3,
                "degraded" => 2,
                "pass" => 1,
                _ => 0,
            }
        };
        let pick_winner = |mut rows: Vec<(&str, u8, &str, u64, &str)>| {
            rows.sort_by(|a, b| {
                b.0.cmp(a.0)
                    .then_with(|| b.1.cmp(&a.1))
                    .then_with(|| severity_of(b.2).cmp(&severity_of(a.2)))
                    .then_with(|| b.4.cmp(a.4))
            });
            let (d, is_run, status, findings, ts) = rows[0];
            one_row(&[
                ("trading_date_ist", day(d)),
                ("run_status", json!(status)),
                ("findings", json!(findings)),
                ("buckets_compared", json!(90_000)),
                ("ts", json!(ts)),
                ("is_run", json!(is_run)),
                ("severity", json!(severity_of(status))),
            ])
        };

        let pass1 = (
            "2026-10-30",
            1_u8,
            "pass",
            0_u64,
            "2026-10-30T15:45:00.000000Z",
        );

        // Pass-1 `pass` + Pass-2 `mismatch` -> ranks `mismatch` first (Red, even with Pass-1 marker!).
        let mut checks = good_day();
        checks.long_candles_passed = Some(date("2026-10-30"));
        checks.long_candles = pick_winner(vec![
            pass1,
            (
                "2026-10-30",
                1,
                "mismatch",
                7,
                "2026-10-30T23:34:00.000000Z",
            ),
        ]);
        let tile = long_candles_tile(&checks, NOW);
        assert_eq!(tile.status, Light::Red);
        assert_eq!(tile.value, "2026-10-30: 7 differences found");
        assert_eq!(tile.detail, "90,000 candles compared");

        // Pass-1 `pass` + Pass-2 `blind` / `degraded` -> ranks failure first (Amber).
        for (status, expected_words) in [
            ("blind", "nothing could be compared"),
            ("degraded", "the check did not finish"),
        ] {
            checks.long_candles = pick_winner(vec![
                pass1,
                ("2026-10-30", 1, status, 0, "2026-10-30T23:34:00.000000Z"),
            ]);
            let tile = long_candles_tile(&checks, NOW);
            assert_eq!(tile.status, Light::Amber, "{status}");
            assert_eq!(tile.value, format!("2026-10-30: {expected_words}"));
        }

        // Pass-1 `pass` + Pass-2 `no_data` -> keeps Pass-1 `pass` (Green)!
        checks.long_candles_passed = Some(date("2026-10-29"));
        checks.long_candles = pick_winner(vec![
            pass1,
            ("2026-10-30", 1, "no_data", 0, "2026-10-30T23:34:00.000000Z"),
        ]);
        let tile = long_candles_tile(&checks, NOW);
        assert_eq!(tile.status, Light::Green);
        assert_eq!(tile.value, "2026-10-30: all match");
    }
}
