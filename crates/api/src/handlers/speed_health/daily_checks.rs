//! "Daily checks": one line for each check that runs after the close, with
//! the last day it answered for and what it said. One bounded row per table.
//!
//! The long-candle check saves a row only for what it finds wrong, so its
//! clean days are read from the "day passed" marker file it writes instead.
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

/// Most marker files looked at: about 400 are kept.
const MARKER_SCAN_MAX: usize = 4_096;

/// What the four checks last saved.
pub(crate) struct DailyChecks {
    pub cross_verify: QueryOutcome,
    pub long_candles: QueryOutcome,
    /// The newest day the long-candle check passed.
    pub long_candles_passed: Option<NaiveDate>,
    /// The row the newest long-candle run wrote about itself.
    pub long_candles_run: QueryOutcome,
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

/// The app's 1-second sample writes its findings under this `tf`. It is
/// another check, with a few differences a day by design.
const SECONDS_SAMPLE_TF: &str = "1s_to_1m";

/// The newest day with a long-candle finding. The row every run writes about
/// itself is not a finding, so a clean day has none.
fn long_candles_sql(ist_now: i64) -> String {
    format!(
        "SELECT trading_date_ist, count() findings FROM {TF_CONSISTENCY_AUDIT_TABLE} \
         WHERE ts >= '{}' AND feed = 'dhan' AND category != '{RUN_SUMMARY_CATEGORY}' \
         AND tf != '{SECONDS_SAMPLE_TF}' GROUP BY trading_date_ist \
         ORDER BY trading_date_ist DESC LIMIT 1",
        since(ist_now)
    )
}

/// What the newest long-candle run said about itself.
fn long_candles_run_sql(ist_now: i64) -> String {
    format!(
        "SELECT trading_date_ist, run_status, buckets_compared, findings \
         FROM {TF_CONSISTENCY_AUDIT_TABLE} WHERE ts >= '{}' AND feed = 'dhan' \
         AND category = '{RUN_SUMMARY_CATEGORY}' ORDER BY ts DESC LIMIT 1",
        since(ist_now)
    )
}

fn option_month_sql(ist_now: i64) -> String {
    format!(
        "SELECT trading_date_ist, verdict, contracts_checked, off_expiry, expired \
         FROM {EXPIRY_SCOPE_AUDIT_TABLE} WHERE ts >= '{}' AND feed = 'dhan' \
         ORDER BY ts DESC LIMIT 1",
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

/// Reads all of them at once; the marker folder is listed off the async workers.
pub(super) async fn read_daily_checks(
    client: &reqwest::Client,
    base_url: &str,
    ist_now: i64,
) -> DailyChecks {
    let (cross, long, long_run, month, card) = (
        cross_verify_sql(ist_now, CONSERVATION_LOOKBACK_DAYS),
        long_candles_sql(ist_now),
        long_candles_run_sql(ist_now),
        option_month_sql(ist_now),
        report_card_sql(ist_now),
    );
    let (cross_verify, long_candles, long_candles_run, option_month, report_card, passed) = tokio::join!(
        query_rows(client, base_url, &cross),
        query_rows(client, base_url, &long),
        query_rows(client, base_url, &long_run),
        query_rows(client, base_url, &month),
        query_rows(client, base_url, &card),
        tokio::task::spawn_blocking(|| {
            newest_marker_day(Path::new(DAILY_MARKER_DIR), LONG_CANDLE_MARKER_PREFIX)
        }),
    );
    DailyChecks {
        cross_verify,
        long_candles,
        long_candles_passed: passed.ok().flatten(),
        long_candles_run,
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

/// What the newest long-candle run said, for a day with no finding row and no
/// pass marker: a run that could not answer leaves neither, and nor does one
/// whose finding rows the database refused. Without this an older good day
/// would still read green. `None` for an unknown answer, and when the run row
/// cannot be read (the table gains the column with the first run).
fn newest_run(run: &QueryOutcome) -> Option<(NaiveDate, Answer)> {
    let QueryOutcome::Rows { columns, rows } = run else {
        return None;
    };
    let row = rows.first()?;
    let (words, light) = match cell_text(columns, row, "run_status") {
        "pass" => ("all match", Light::Green),
        "mismatch" => ("differences found", Light::Red),
        "blind" => ("nothing could be compared", Light::Amber),
        "degraded" => ("the check did not finish", Light::Amber),
        "no_data" => ("no candles to compare", Light::Grey),
        _ => return None,
    };
    let detail = format!(
        "{} candles compared · {} differences",
        cell_count(columns, row, "buckets_compared"),
        cell_count(columns, row, "findings"),
    );
    Some((cell_day(columns, row)?, answer(words, light, detail)))
}

/// The long-candle check: the newest of "a day with findings" (rows), "a day
/// that passed" (marker) and "a day with neither" (the run's own row). A day
/// with findings and a marker passed on a later run.
fn long_candles_tile(checks: &DailyChecks, ist_now: i64) -> Tile {
    const LABEL: &str = "Long candles match the 1-minute ones";
    let QueryOutcome::Rows { columns, rows } = &checks.long_candles else {
        return row_tile(LABEL, &checks.long_candles, ist_now, judge_long_candles);
    };
    let found = rows.first().and_then(|row| cell_day(columns, row));
    if let Some((day, answer)) = newest_run(&checks.long_candles_run)
        && found
            .max(checks.long_candles_passed)
            .is_none_or(|known| day > known)
    {
        return dated_tile(LABEL, Some(day), answer, ist_now);
    }
    match checks.long_candles_passed {
        Some(passed) if found.is_none_or(|day| passed >= day) => dated_tile(
            LABEL,
            Some(passed),
            answer("all match", Light::Green, String::new()),
            ist_now,
        ),
        _ => row_tile(LABEL, &checks.long_candles, ist_now, judge_long_candles),
    }
}

fn judge_long_candles(columns: &[String], row: &[Value]) -> Answer {
    answer(
        &format!("{} differences found", cell_count(columns, row, "findings")),
        Light::Red,
        String::new(),
    )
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
            long_candles_run: QueryOutcome::Unreachable,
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

    fn run_row(d: &str, status: &str) -> QueryOutcome {
        one_row(&[
            ("trading_date_ist", day(d)),
            ("run_status", json!(status)),
            ("buckets_compared", json!(0)),
        ])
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
            long_candles_run: run_row("2026-10-30", "pass"),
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
            long_candles_run: no_rows(),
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
        let found = |d: &str| one_row(&[("trading_date_ist", day(d)), ("findings", json!(1_500))]);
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
        assert_eq!(tile.value, "2026-10-30: 1,500 differences found");
    }

    /// A run that could compare nothing leaves no finding and no marker, so
    /// the day before it stayed on the page in green.
    #[test]
    fn test_regression_a_run_that_could_not_answer_is_not_hidden_by_an_older_pass() {
        let mut checks = good_day();
        checks.long_candles_passed = Some(date("2026-10-29"));
        for (status, light, words) in [
            ("blind", Light::Amber, "nothing could be compared"),
            ("degraded", Light::Amber, "the check did not finish"),
            ("no_data", Light::Grey, "no candles to compare"),
            // The database refused the finding rows, then took the run's row.
            ("mismatch", Light::Red, "differences found"),
            // The marker file could not be written.
            ("pass", Light::Green, "all match"),
        ] {
            checks.long_candles_run = run_row("2026-10-30", status);
            let tile = long_candles_tile(&checks, NOW);
            assert_eq!(tile.value, format!("2026-10-30: {words}"));
            assert_eq!(tile.status, light, "{status}");
        }
        // A finding or a pass of the same day says more than its run row.
        checks.long_candles_run = run_row("2026-10-30", "blind");
        checks.long_candles_passed = Some(date("2026-10-30"));
        assert_eq!(long_candles_tile(&checks, NOW).status, Light::Green);
        checks.long_candles_passed = None;
        checks.long_candles = one_row(&[
            ("trading_date_ist", day("2026-10-30")),
            ("findings", json!(3)),
        ]);
        assert_eq!(long_candles_tile(&checks, NOW).status, Light::Red);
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
            long_candles_run_sql(NOW),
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
    }

    /// Every run writes a row about itself, and the 1-second sample shares the
    /// table: counted as findings, a day whose check could not finish read
    /// "1 differences found".
    #[test]
    fn test_regression_long_candles_sql_counts_only_long_candle_findings() {
        let sql = long_candles_sql(NOW);
        assert!(sql.contains("AND category != 'run_summary'"), "{sql}");
        assert!(sql.contains("AND tf != '1s_to_1m'"), "{sql}");
        let path = format!(
            "{}/../app/src/tf_consistency_seconds.rs",
            env!("CARGO_MANIFEST_DIR")
        );
        let app = std::fs::read_to_string(&path).unwrap_or_else(|err| panic!("{path}: {err}"));
        assert!(app.contains(&format!("SECONDS_TF_LABEL: &str = \"{SECONDS_SAMPLE_TF}\"")));
    }

    #[test]
    fn test_ist_now_secs_is_five_and_a_half_hours_ahead_of_utc() {
        let ahead = super::super::ist_now_secs() - chrono::Utc::now().timestamp();
        assert!((19_795..=19_800).contains(&ahead), "{ahead}");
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
        let task = LONG_CANDLE_MARKER_PREFIX.trim_end_matches('-');
        assert!(
            read("tf_consistency_boot.rs")
                .contains(&format!("TF_CONSISTENCY_MARKER_TASK: &str = \"{task}\""))
        );
    }
}
