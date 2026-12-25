//! Month-to-date spend from the free AWS Budgets API.
//!
//! ADDED 2026-10-22 (plan item 63, operator Quote 37: "free spend lookups").
//! The hard-stop guard, the daily budget digest and the operator console read
//! month-to-date spend from `budgets:DescribeBudget`
//! (`Budget.CalculatedSpend.ActualSpend`) on the one tickvault budget
//! (`aws_budgets_budget.tv_monthly`). Until this change they called paid Cost
//! Explorer `GetCostAndUsage` (billed per request); `DescribeBudget` is free.
//!
//! # Latency (stated, not hidden)
//!
//! AWS refreshes a budget's calculated spend about every 8 to 12 hours (AWS
//! Budgets documentation; Assumed, not measured here). Cost Explorer lagged
//! too (about a day for most services), so the guard was never real-time, but
//! the Budgets figure can trail the bill by up to half a day more. The
//! budget's own native stop action (`aws_budgets_budget_action.stop_at_100` in
//! `budget.tf`) is the second, independent stop: it is evaluated by AWS on the
//! same figure and does not depend on any Lambda here.
//!
//! # No month stamp
//!
//! A `DescribeBudget` reply carries no timestamp on `CalculatedSpend`, so in
//! the first 24 hours (UTC) of a billing month the figure may still be the
//! month that just ended. `trusted_spend_for_line` therefore treats a reading
//! at or above the stop line during UTC day 1 as UNKNOWN (page, never stop).
//! Cost Explorer already returned unknown for the whole of day 1 (its
//! `[1st, 1st)` interval is empty and the request failed), so this is no
//! weaker than before. A reading below the line on day 1 is used as is: it
//! can only under-state the new month by at most last month's tail, and it can
//! never stop the box.
//!
//! **⚠ CHANGED 2026-10-26 (audit PR L4) — the distrust now covers the first
//! 48 hours (UTC days 1 AND 2), not day 1 only.** AWS refreshes the figure
//! about every 8 to 12 hours and has been seen to lag longer, so on day 2 a
//! reading at or above the line may still be the month that just ended (on
//! Monday 2 November October's total could stop the box). A distrusted reading
//! is unknown exactly as on day 1: it pages and never stops. The native budget
//! stop is unaffected. Cost: a genuine breach on day 2 pages instead of
//! stopping, and the next run (day 3) stops it.
//!
//! # Refusals
//!
//! A reply with no budget, no calculated spend or no actual spend, an amount
//! that does not parse, a NaN or infinite amount, a negative amount, or a unit
//! other than USD is an error. Every caller maps an error to "spend unknown":
//! the guard pages and never stops, the digest Lambda fails loudly (its Errors
//! metric fires), the console shows the figure as unavailable. Before this
//! change the guard parsed `"NaN"` as a valid amount, and every `spend >= line`
//! compare with NaN is false, so a NaN reply could never stop the box
//! (fail-open); it is now refused with a coded `LAMBDA-AWS-01` error.
//!
//! Cold path: one request per invoke (hourly guard, daily digest, console
//! refresh). No hot-path constraint applies.
//!
//! **⚠ CHANGED 2026-11-16 — the reply's `Budget.LastUpdatedTime` is now read
//! too ([`spend_reading_of`]).** Measured on 16 Nov 2026: the budget's
//! `LastUpdatedTime` was 14 Nov 06:29 UTC, so the figure trailed the bill by
//! about two days, not the 8 to 12 hours stated above (that figure stays
//! Assumed). The hard-stop guard now logs how old the figure is
//! ([`data_age_secs`]), warns once per run when it is over 48 hours old, and
//! logs a labelled ESTIMATE of spend now ([`estimated_spend_now_usd`]). None
//! of these change WHEN the guard stops the box: the stop still reads only
//! `ActualSpend`. A missing, non-finite or future-dated `LastUpdatedTime`
//! reads as unknown, never as a guess.
//!
//! **⚠ CORRECTED 2026-12-24 (night audit) — the 2026-11-16 note above misread
//! that field, and it is no longer read.** The AWS SDK documents
//! `last_updated_time` as "The last time that you updated this budget": the
//! last EDIT (the 14 Nov 06:29 UTC stamp was the terraform apply that changed
//! the limit), not a refresh of the spend. Read as a refresh, it made every
//! reading look like last month's in any month nobody edits the budget, so the
//! guard ignored the spend and could not stop the box. No field of the reply
//! says when AWS last recalculated the spend, so a live [`SpendReading`]
//! carries no such time, and the only distrust left is by today's date:
//! [`may_be_last_months_total`], UTC days 1 to 3 at or above the line.

use chrono::{DateTime, Datelike, TimeZone, Utc};
use tracing::{error, warn};

/// Environment variable naming the budget (`aws_budgets_budget.tv_monthly.name`).
pub const BUDGET_NAME_ENV: &str = "BUDGET_NAME";
/// Environment variable naming the account that owns the budget
/// (`data.aws_caller_identity.current.account_id`).
pub const BUDGET_ACCOUNT_ID_ENV: &str = "BUDGET_ACCOUNT_ID";
/// The only spend unit accepted. The budget is created with `limit_unit = "USD"`.
pub const SPEND_UNIT_USD: &str = "USD";
/// The spend source named in logs and return values.
pub const SPEND_SOURCE: &str = "budgets";
/// The first UTC day of a billing month on which a Budgets figure may still be
/// the previous month's (see the module header).
pub const UNSTAMPED_FIRST_DAY_OF_MONTH: u32 = 1;
/// The last UTC day of that window (2026-10-26, audit PR L4: was day 1 only).
pub const UNSTAMPED_LAST_DAY_OF_MONTH: u32 = 2;
/// A Budgets figure strictly older than this (seconds) is logged as stale
/// with one coded warning per guard run (2026-11-16). Logging only: the stop
/// decision does not read it.
pub const BUDGET_DATA_STALE_WARN_SECS: f64 = 48.0 * 3600.0;
const SECS_PER_DAY: f64 = 86_400.0;
/// The last UTC day of a month on which a reading at or above the line may
/// still be last month's total. Day 3 keeps the margin for a slow refresh that
/// the misread `LastUpdatedTime` used to give (2026-12-24); a real breach on
/// day 3 stops the box on day 4.
pub const LAST_MONTHS_TOTAL_LAST_DAY: u32 = 3;

/// True when a reading taken on UTC day `utc_day` of a month is at or above
/// `line_usd` and may still be the total of the month that just ended.
pub fn may_be_last_months_total(spend_usd: f64, line_usd: f64, utc_day: u32) -> bool {
    utc_day <= LAST_MONTHS_TOTAL_LAST_DAY && spend_usd >= line_usd
}

/// One month-to-date spend reading.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpendReading {
    /// `Budget.CalculatedSpend.ActualSpend`, USD, validated by
    /// [`parse_spend_amount`].
    pub actual_usd: f64,
    /// When AWS last recalculated the figure, Unix seconds. The Budgets API
    /// does not say, so a live reading is always `None` (2026-12-24;
    /// `Budget.LastUpdatedTime` is the last EDIT of the budget).
    pub last_updated_unix_secs: Option<f64>,
}

/// Which budget to read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BudgetCoordinates {
    pub account_id: String,
    pub budget_name: String,
}

/// Build the coordinates from the two raw values. Both must be present and
/// non-blank; a missing one is an error, never a guess.
pub fn budget_coordinates_from(
    account_id: Option<String>,
    budget_name: Option<String>,
) -> Result<BudgetCoordinates, String> {
    let account_id = account_id.map(|v| v.trim().to_string()).unwrap_or_default();
    let budget_name = budget_name
        .map(|v| v.trim().to_string())
        .unwrap_or_default();
    if account_id.is_empty() {
        return Err(format!(
            "{BUDGET_ACCOUNT_ID_ENV} env var is missing or empty"
        ));
    }
    if budget_name.is_empty() {
        return Err(format!("{BUDGET_NAME_ENV} env var is missing or empty"));
    }
    Ok(BudgetCoordinates {
        account_id,
        budget_name,
    })
}

// TEST-EXEMPT: thin env read over budget_coordinates_from, which is tested.
pub fn budget_coordinates_from_env() -> Result<BudgetCoordinates, String> {
    budget_coordinates_from(
        std::env::var(BUDGET_ACCOUNT_ID_ENV).ok(),
        std::env::var(BUDGET_NAME_ENV).ok(),
    )
}

/// Parse one `Spend { Amount, Unit }`. Refuses a unit other than USD, an
/// amount that does not parse, a NaN or infinite amount (coded
/// `LAMBDA-AWS-01`: it would make every stop compare false) and a negative
/// amount.
pub fn parse_spend_amount(amount: &str, unit: &str) -> Result<f64, String> {
    if unit.trim() != SPEND_UNIT_USD {
        return Err(format!(
            "Budgets spend unit {unit:?} is not {SPEND_UNIT_USD}"
        ));
    }
    let value = amount
        .trim()
        .parse::<f64>()
        .map_err(|e| format!("bad Budgets spend amount {amount:?}: {e}"))?;
    if !value.is_finite() {
        error!(
            code = "LAMBDA-AWS-01",
            amount = %amount,
            "budgets:DescribeBudget returned a non-finite spend amount; refused as unknown spend"
        );
        return Err(format!("non-finite Budgets spend amount {amount:?}"));
    }
    if value < 0.0 {
        return Err(format!("negative Budgets spend amount {amount:?}"));
    }
    Ok(value)
}

/// Month-to-date actual spend (USD) from one `DescribeBudget` reply. A reply
/// missing the budget, its calculated spend or its actual spend is an error
/// (unknown spend), never a silent $0.
pub fn actual_spend_of(
    out: &aws_sdk_budgets::operation::describe_budget::DescribeBudgetOutput,
) -> Result<f64, String> {
    let budget = out
        .budget()
        .ok_or_else(|| "DescribeBudget reply has no Budget".to_string())?;
    let calculated = budget
        .calculated_spend()
        .ok_or_else(|| "DescribeBudget reply has no Budget.CalculatedSpend".to_string())?;
    let actual = calculated.actual_spend().ok_or_else(|| {
        "DescribeBudget reply has no Budget.CalculatedSpend.ActualSpend".to_string()
    })?;
    parse_spend_amount(actual.amount(), actual.unit())
}

/// The spend from one `DescribeBudget` reply, refused exactly as
/// [`actual_spend_of`] refuses it. `Budget.LastUpdatedTime` is deliberately not
/// carried: it is the time of the last budget edit (see the module header).
pub fn spend_reading_of(
    out: &aws_sdk_budgets::operation::describe_budget::DescribeBudgetOutput,
) -> Result<SpendReading, String> {
    Ok(SpendReading {
        actual_usd: actual_spend_of(out)?,
        last_updated_unix_secs: None,
    })
}

/// How old a Budgets figure is at `now_utc`, in seconds (2026-11-16).
/// `None` when `LastUpdatedTime` is unknown or lies in the future (a clock or
/// API fault: the age is then unknown, not zero).
pub fn data_age_secs(last_updated_unix_secs: Option<f64>, now_utc: DateTime<Utc>) -> Option<f64> {
    let updated = last_updated_unix_secs.filter(|v| v.is_finite())?;
    // APPROVED: i64 seconds → f64 is exact for any date this guard sees.
    #[allow(clippy::cast_precision_loss)]
    let now = now_utc.timestamp() as f64 + f64::from(now_utc.timestamp_subsec_millis()) / 1000.0;
    let age = now - updated;
    (age >= 0.0).then_some(age)
}

/// The IST date AWS last refreshed a Budgets figure; `None` when the time is
/// unknown or in the future ([`data_age_secs`]).
pub fn figure_date_ist(
    last_updated_unix_secs: Option<f64>,
    now_utc: DateTime<Utc>,
) -> Option<chrono::NaiveDate> {
    data_age_secs(last_updated_unix_secs, now_utc)?;
    // APPROVED: finite and not after `now_utc`, checked just above.
    #[allow(clippy::cast_possible_truncation)]
    let updated = Utc
        .timestamp_opt(last_updated_unix_secs?.floor() as i64, 0)
        .single()?;
    let ist = chrono::FixedOffset::east_opt(crate::time::IST_OFFSET_SECS)?;
    Some(updated.with_timezone(&ist).date_naive())
}

/// True when the figure is strictly older than
/// [`BUDGET_DATA_STALE_WARN_SECS`]; an unknown age is not stale (it is
/// logged as unknown instead).
pub fn data_is_stale(age_secs: Option<f64>) -> bool {
    age_secs.is_some_and(|a| a > BUDGET_DATA_STALE_WARN_SECS)
}

/// Billing days (UTC, fractional) a Budgets figure covers: from 00:00 UTC on
/// the first of its month to `LastUpdatedTime`. Dividing the figure by this,
/// not by today's date, gives its daily rate (2026-12-24).
///
/// `None` when the age is unknown, the figure is from another UTC month than
/// `now_utc`, or `LastUpdatedTime` falls on UTC day 1 or 2 of its month
/// ([`in_unstamped_month_start`]: it may still be last month's total).
pub fn days_elapsed_at_update(
    last_updated_unix_secs: Option<f64>,
    now_utc: DateTime<Utc>,
) -> Option<f64> {
    data_age_secs(last_updated_unix_secs, now_utc)?;
    let updated = last_updated_unix_secs?;
    // Truncation to whole seconds is only used to find the UTC month.
    // APPROVED: a finite epoch-seconds value, floored before the cast.
    #[allow(clippy::cast_possible_truncation)]
    let updated_utc = Utc.timestamp_opt(updated.floor() as i64, 0).single()?;
    if (updated_utc.year(), updated_utc.month()) != (now_utc.year(), now_utc.month()) {
        return None;
    }
    if in_unstamped_month_start(updated_utc) {
        return None;
    }
    let month_start = Utc
        .with_ymd_and_hms(updated_utc.year(), updated_utc.month(), 1, 0, 0, 0)
        .single()?;
    // APPROVED: i64 seconds → f64 is exact for any date this guard sees.
    #[allow(clippy::cast_precision_loss)]
    let days_elapsed = (updated - month_start.timestamp() as f64) / SECS_PER_DAY;
    (days_elapsed > 0.0).then_some(days_elapsed)
}

/// A labelled ESTIMATE of month-to-date spend now, projected from a stale
/// figure at the rate it shows (2026-11-16): `actual + days_stale ×
/// (actual / days_elapsed_at_LastUpdated)`, where days elapsed are counted
/// from 00:00 UTC on the first of `LastUpdatedTime`'s billing month.
///
/// Exposed in the log only; never read by the stop decision. `None` when the
/// age is unknown, the figure is from an earlier UTC month than `now_utc`
/// (last month's rate says nothing about this month), no time had elapsed in
/// its month, the spend is negative or not finite, or the result is not
/// finite. It assumes spend accrues evenly, which an upfront monthly charge
/// breaks: it is an estimate, not a reading.
///
/// Also `None` when `LastUpdatedTime` falls on UTC day 1 or 2 of its month
/// ([`in_unstamped_month_start`], review fix 2026-11-16): the figure may then
/// still be last month's total, and dividing it by a fraction of a day
/// (a stamp at 1 Dec 06:00 has 0.25 days elapsed) would log a projection
/// many times the real bill.
pub fn estimated_spend_now_usd(
    actual_usd: f64,
    last_updated_unix_secs: Option<f64>,
    now_utc: DateTime<Utc>,
) -> Option<f64> {
    let age = data_age_secs(last_updated_unix_secs, now_utc)?;
    let days_elapsed = days_elapsed_at_update(last_updated_unix_secs, now_utc)?;
    if !actual_usd.is_finite() || actual_usd < 0.0 {
        return None;
    }
    let estimate = actual_usd + (age / SECS_PER_DAY) * (actual_usd / days_elapsed);
    estimate.is_finite().then_some(estimate)
}

/// True during the first 48 hours (UTC days 1 and 2) of a billing month, when
/// a Budgets figure may still be the previous month's.
pub fn in_unstamped_month_start(now_utc: DateTime<Utc>) -> bool {
    (UNSTAMPED_FIRST_DAY_OF_MONTH..=UNSTAMPED_LAST_DAY_OF_MONTH).contains(&now_utc.day())
}

/// Resolve a finite `LastUpdatedTime` Unix timestamp to its UTC `(year, month)`.
fn updated_utc_month(last_updated_unix_secs: Option<f64>) -> Option<(i32, u32)> {
    let updated = last_updated_unix_secs.filter(|v| v.is_finite())?;
    let floored = updated.floor();
    // Guard i64 conversion range before truncating cast.
    // APPROVED: bounds-checked finite floored seconds.
    #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
    if floored < (i64::MIN as f64) || floored >= (i64::MAX as f64) {
        return None;
    }
    // APPROVED: bounds-checked finite floored seconds.
    #[allow(clippy::cast_possible_truncation)]
    let updated_utc = Utc.timestamp_opt(floored as i64, 0).single()?;
    Some((updated_utc.year(), updated_utc.month()))
}

/// True when `last_updated_unix_secs` resolves to a UTC `(year, month)`
/// strictly earlier than `(now_utc.year(), now_utc.month())` (AWS Budgets
/// lagged past the month boundary, e.g. >48 h lag onto UTC day 3+).
///
/// Returns `false` when `last_updated_unix_secs` is `None`, non-finite, out of
/// range, or falls in the current (or a future) UTC month.
pub fn is_from_earlier_utc_month(
    last_updated_unix_secs: Option<f64>,
    now_utc: DateTime<Utc>,
) -> bool {
    updated_utc_month(last_updated_unix_secs)
        .is_some_and(|updated| updated < (now_utc.year(), now_utc.month()))
}

/// The spend a stop decision may use.
///
/// Treated as unknown (`None`: page, never stop/latch) when:
/// - `last_updated_unix_secs` resolves to a UTC `(year, month)` strictly
///   earlier than `(now_utc.year(), now_utc.month())` (AWS Budgets lagged past
///   the month boundary, e.g. >48 h lag onto UTC day 3+, regardless of
///   day-of-month or spend magnitude), OR
/// - during UTC days 1 to 3, a reading at or above `line_usd`
///   ([`may_be_last_months_total`]).
///
/// Every other reading passes through unchanged.
pub fn trusted_spend_for_line(
    spend: Option<f64>,
    last_updated_unix_secs: Option<f64>,
    line_usd: f64,
    now_utc: DateTime<Utc>,
) -> Option<f64> {
    let v = spend?;
    if let Some((updated_year, updated_month)) = updated_utc_month(last_updated_unix_secs)
        && (updated_year, updated_month) < (now_utc.year(), now_utc.month())
    {
        warn!(
            spend_usd = v,
            line_usd,
            updated_year,
            updated_month,
            now_year = now_utc.year(),
            now_month = now_utc.month(),
            source = SPEND_SOURCE,
            "Budgets LastUpdatedTime is from an earlier UTC billing month; treated as unknown"
        );
        return None;
    }
    if may_be_last_months_total(v, line_usd, now_utc.day()) {
        warn!(
            spend_usd = v,
            line_usd,
            source = SPEND_SOURCE,
            "UTC days 1 to 3 of the month: a Budgets reading at or above the line may be last month's; treated as unknown"
        );
        return None;
    }
    Some(v)
}

// TEST-EXEMPT: live AWS call; its decision points are actual_spend_of + parse_spend_amount, both tested.
pub async fn describe_actual_spend(
    client: &aws_sdk_budgets::Client,
    coords: &BudgetCoordinates,
) -> Result<f64, String> {
    describe_spend_reading(client, coords)
        .await
        .map(|r| r.actual_usd)
}

/// One `DescribeBudget` call returning the spend. Exercised through the real
/// SDK deserializer by the hard-stop guard's loopback tests.
pub async fn describe_spend_reading(
    client: &aws_sdk_budgets::Client,
    coords: &BudgetCoordinates,
) -> Result<SpendReading, String> {
    let out = client
        .describe_budget()
        .account_id(&coords.account_id)
        .budget_name(&coords.budget_name)
        .send()
        .await
        .map_err(|e| {
            format!(
                "budgets:DescribeBudget failed: {}",
                crate::clients::aws_error_text(&e)
            )
        })?;
    spend_reading_of(&out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_sdk_budgets::operation::describe_budget::DescribeBudgetOutput;
    use aws_sdk_budgets::types::{Budget, BudgetType, CalculatedSpend, Spend, TimeUnit};
    use chrono::TimeZone;

    fn utc(y: i32, mo: u32, d: u32, h: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, mo, d, h, 0, 0)
            .single()
            .expect("valid test timestamp")
    }

    /// A recorded `DescribeBudget` body (shape from the AWS Budgets API
    /// reference, values from the tickvault budget), read field by field the
    /// way the SDK deserializer fills the output.
    const RECORDED_BODY: &str = r#"{
      "Budget": {
        "BudgetName": "tv-prod-monthly",
        "BudgetLimit": {"Amount": "170.0", "Unit": "USD"},
        "TimeUnit": "MONTHLY",
        "BudgetType": "COST",
        "CalculatedSpend": {
          "ActualSpend": {"Amount": "57.312", "Unit": "USD"},
          "ForecastedSpend": {"Amount": "121.4", "Unit": "USD"}
        },
        "LastUpdatedTime": 1794637740.25
      }
    }"#;

    /// 2026-11-14 06:29:00.25 UTC, the `LastUpdatedTime` in [`RECORDED_BODY`]
    /// (the stamp read live on 16 Nov 2026).
    const RECORDED_LAST_UPDATED: f64 = 1_794_637_740.25;

    fn output_with_spend(spend: Option<(&str, &str)>) -> DescribeBudgetOutput {
        output_with_spend_and_stamp(spend, None)
    }

    fn output_with_spend_and_stamp(
        spend: Option<(&str, &str)>,
        last_updated_unix_secs: Option<f64>,
    ) -> DescribeBudgetOutput {
        let mut calculated = CalculatedSpend::builder();
        if let Some((amount, unit)) = spend {
            calculated = calculated.actual_spend(
                Spend::builder()
                    .amount(amount)
                    .unit(unit)
                    .build()
                    .expect("spend builds"),
            );
        }
        let mut budget = Budget::builder()
            .budget_name("tv-prod-monthly")
            .time_unit(TimeUnit::Monthly)
            .budget_type(BudgetType::Cost)
            .calculated_spend(calculated.build());
        if let Some(secs) = last_updated_unix_secs {
            budget = budget
                .last_updated_time(aws_sdk_budgets::primitives::DateTime::from_secs_f64(secs));
        }
        DescribeBudgetOutput::builder()
            .budget(budget.build().expect("budget builds"))
            .build()
    }

    fn output_from_recorded_body(body: &str) -> DescribeBudgetOutput {
        let v: serde_json::Value = serde_json::from_str(body).expect("recorded body is JSON");
        let actual = &v["Budget"]["CalculatedSpend"]["ActualSpend"];
        output_with_spend_and_stamp(
            Some((
                actual["Amount"].as_str().expect("Amount"),
                actual["Unit"].as_str().expect("Unit"),
            )),
            v["Budget"]["LastUpdatedTime"].as_f64(),
        )
    }

    #[test]
    fn test_days_elapsed_at_update_counts_from_the_month_start_to_the_stamp() {
        let now = utc(2026, 11, 16, 12);
        // 14 Nov 06:29:00.25 UTC is 13 days and 6.4834 hours into November.
        let days = days_elapsed_at_update(Some(RECORDED_LAST_UPDATED), now).expect("known stamp");
        assert!(
            (days - (13.0 + 23_340.25 / 86_400.0)).abs() < 1e-6,
            "{days}"
        );
        // Unknown, future, earlier-month and first-48-hours stamps: no rate.
        assert_eq!(days_elapsed_at_update(None, now), None);
        assert_eq!(days_elapsed_at_update(Some(f64::NAN), now), None);
        assert_eq!(
            days_elapsed_at_update(Some(RECORDED_LAST_UPDATED), utc(2026, 11, 14, 6)),
            None
        );
        assert_eq!(
            days_elapsed_at_update(Some(RECORDED_LAST_UPDATED), utc(2026, 12, 5, 0)),
            None
        );
        // APPROVED: exact test epoch timestamp in f64.
        #[allow(clippy::cast_precision_loss)]
        let day_two = utc(2026, 11, 2, 23).timestamp() as f64;
        assert_eq!(days_elapsed_at_update(Some(day_two), now), None);
    }

    #[test]
    fn test_actual_spend_of_reads_the_recorded_describe_budget_body() {
        let out = output_from_recorded_body(RECORDED_BODY);
        let got = actual_spend_of(&out).expect("spend");
        assert!((got - 57.312).abs() < 1e-9, "{got}");
        let reading = spend_reading_of(&out).expect("reading");
        assert!((reading.actual_usd - 57.312).abs() < 1e-9);
        // 2026-12-24: the body carries LastUpdatedTime, the last budget EDIT;
        // it is never handed on as the time the spend was refreshed.
        assert!(out.budget().expect("budget").last_updated_time().is_some());
        assert_eq!(reading.last_updated_unix_secs, None);
    }

    #[test]
    fn test_spend_reading_of_missing_stamp_is_none_and_a_bad_spend_is_refused() {
        let out = output_with_spend(Some(("10", "USD")));
        let reading = spend_reading_of(&out).expect("spend still read");
        assert_eq!(reading.actual_usd, 10.0);
        assert_eq!(reading.last_updated_unix_secs, None);
        // A refused spend is still refused when the stamp is present.
        let bad = output_with_spend_and_stamp(Some(("NaN", "USD")), Some(RECORDED_LAST_UPDATED));
        assert!(spend_reading_of(&bad).is_err());
    }

    /// 2026-12-24: with no budget edit in February the reply still carries a
    /// January `LastUpdatedTime`; it read as last month's total all month.
    #[test]
    fn test_regression_a_budget_not_edited_this_month_still_counts() {
        // APPROVED: exact test epoch timestamp in f64.
        #[allow(clippy::cast_precision_loss)]
        let edited = utc(2027, 1, 4, 6).timestamp() as f64;
        let out = output_with_spend_and_stamp(Some(("60.5", "USD")), Some(edited));
        let reading = spend_reading_of(&out).expect("reading");
        let feb_20 = utc(2027, 2, 20, 4);
        assert_eq!(
            trusted_spend_for_line(
                Some(reading.actual_usd),
                reading.last_updated_unix_secs,
                54.0,
                feb_20
            ),
            Some(60.5)
        );
        assert!(!is_from_earlier_utc_month(
            reading.last_updated_unix_secs,
            feb_20
        ));
    }

    #[test]
    fn test_may_be_last_months_total_is_days_one_to_three_at_or_above_the_line() {
        for day in 1..=3 {
            assert!(may_be_last_months_total(54.0, 54.0, day), "day {day}");
            assert!(!may_be_last_months_total(53.99, 54.0, day), "day {day}");
        }
        assert!(!may_be_last_months_total(500.0, 54.0, 4));
        assert!(!may_be_last_months_total(500.0, 54.0, 31));
    }

    #[test]
    fn test_data_age_secs_missing_future_and_known() {
        let now = utc(2026, 11, 16, 6);
        assert_eq!(data_age_secs(None, now), None);
        assert_eq!(data_age_secs(Some(f64::NAN), now), None);
        assert_eq!(data_age_secs(Some(f64::INFINITY), now), None);
        // Future-dated: unknown, never a negative or zero age.
        // APPROVED: test timestamps are small exact i64 values.
        #[allow(clippy::cast_precision_loss)]
        let now_secs = now.timestamp() as f64;
        assert_eq!(data_age_secs(Some(now_secs + 1.0), now), None);
        assert_eq!(data_age_secs(Some(now_secs), now), Some(0.0));
        let age = data_age_secs(Some(RECORDED_LAST_UPDATED), now).expect("age");
        // 14 Nov 06:29:00.25 → 16 Nov 06:00:00 = 47 h 30 m 59.75 s.
        assert!(
            (age - (47.0 * 3600.0 + 30.0 * 60.0 + 59.75)).abs() < 1e-3,
            "{age}"
        );
    }

    #[test]
    fn test_data_is_stale_is_strictly_over_48_hours() {
        assert!(!data_is_stale(None));
        assert!(!data_is_stale(Some(0.0)));
        assert!(!data_is_stale(Some(BUDGET_DATA_STALE_WARN_SECS)));
        assert!(data_is_stale(Some(BUDGET_DATA_STALE_WARN_SECS + 0.001)));
        // Exactly 48 h through data_age_secs.
        let now = utc(2026, 11, 16, 6);
        #[allow(clippy::cast_precision_loss)]
        let now_secs = now.timestamp() as f64;
        let exactly = data_age_secs(Some(now_secs - 48.0 * 3600.0), now);
        assert_eq!(exactly, Some(BUDGET_DATA_STALE_WARN_SECS));
        assert!(!data_is_stale(exactly));
        assert!(data_is_stale(data_age_secs(
            Some(now_secs - 48.0 * 3600.0 - 1.0),
            now
        )));
    }

    #[test]
    fn test_estimated_spend_now_usd_projects_at_the_stale_rate() {
        // Updated at 00:00 UTC on day 11 (10 days elapsed) showing $50, read 2
        // days later: 50 + 2 × 5 = $60.
        let updated = utc(2026, 11, 11, 0);
        let now = utc(2026, 11, 13, 0);
        #[allow(clippy::cast_precision_loss)]
        let stamp = updated.timestamp() as f64;
        let est = estimated_spend_now_usd(50.0, Some(stamp), now).expect("estimate");
        assert!((est - 60.0).abs() < 1e-9, "{est}");
        // Fresh figure: the estimate is the reading.
        let same = estimated_spend_now_usd(50.0, Some(stamp), updated).expect("estimate");
        assert!((same - 50.0).abs() < 1e-9);
        // Unknown, future-dated, last month's figure, or day-start stamp: no estimate.
        assert_eq!(estimated_spend_now_usd(50.0, None, now), None);
        assert_eq!(estimated_spend_now_usd(50.0, Some(stamp + 9e6), now), None);
        let october = utc(2026, 10, 30, 0);
        #[allow(clippy::cast_precision_loss)]
        let oct_stamp = october.timestamp() as f64;
        assert_eq!(estimated_spend_now_usd(50.0, Some(oct_stamp), now), None);
        let month_start = utc(2026, 11, 1, 0);
        #[allow(clippy::cast_precision_loss)]
        let start_stamp = month_start.timestamp() as f64;
        assert_eq!(estimated_spend_now_usd(5.0, Some(start_stamp), now), None);
        assert_eq!(estimated_spend_now_usd(f64::NAN, Some(stamp), now), None);
        // Zero spend projects to zero.
        assert_eq!(estimated_spend_now_usd(0.0, Some(stamp), now), Some(0.0));
        // A negative spend is never projected.
        assert_eq!(estimated_spend_now_usd(-1.0, Some(stamp), now), None);
        // Review fix 2026-11-16: a stamp on UTC day 1 or 2 may carry last
        // month's total; no projection (60 / 0.25 days would read ~$540).
        let day3 = utc(2026, 11, 3, 6);
        #[allow(clippy::cast_precision_loss)]
        let day1_stamp = utc(2026, 11, 1, 6).timestamp() as f64;
        assert_eq!(estimated_spend_now_usd(60.0, Some(day1_stamp), day3), None);
        #[allow(clippy::cast_precision_loss)]
        let day2_stamp = utc(2026, 11, 2, 23).timestamp() as f64;
        assert_eq!(estimated_spend_now_usd(60.0, Some(day2_stamp), day3), None);
        // From day 3 the projection is back: 2 days elapsed, 6 h stale.
        #[allow(clippy::cast_precision_loss)]
        let day3_stamp = utc(2026, 11, 3, 0).timestamp() as f64;
        let est = estimated_spend_now_usd(4.0, Some(day3_stamp), day3).expect("estimate");
        assert!((est - (4.0 + 0.25 * 2.0)).abs() < 1e-9, "{est}");
    }

    #[test]
    fn test_actual_spend_of_zero_spend_reads_zero_not_a_failure() {
        // First hours of a month: AWS reports "0" — that is a reading.
        let out = output_with_spend(Some(("0", "USD")));
        assert_eq!(actual_spend_of(&out).expect("spend"), 0.0);
    }

    #[test]
    fn test_actual_spend_of_missing_pieces_are_errors() {
        assert!(actual_spend_of(&DescribeBudgetOutput::builder().build()).is_err());
        let no_actual = output_with_spend(None);
        let err = actual_spend_of(&no_actual).expect_err("missing ActualSpend");
        assert!(err.contains("ActualSpend"), "{err}");
        let budget_no_calc = Budget::builder()
            .budget_name("tv-prod-monthly")
            .time_unit(TimeUnit::Monthly)
            .budget_type(BudgetType::Cost)
            .build()
            .expect("budget builds");
        let out = DescribeBudgetOutput::builder()
            .budget(budget_no_calc)
            .build();
        let err = actual_spend_of(&out).expect_err("missing CalculatedSpend");
        assert!(err.contains("CalculatedSpend"), "{err}");
    }

    #[test]
    fn test_parse_spend_amount_refuses_nan_infinite_negative_garbage_and_other_units() {
        for bad in ["NaN", "nan", "inf", "-inf", "infinity", "", "abc", "-0.01"] {
            assert!(
                parse_spend_amount(bad, "USD").is_err(),
                "{bad:?} must be refused"
            );
        }
        assert!(parse_spend_amount("10", "INR").is_err());
        assert!(parse_spend_amount("10", "").is_err());
        assert!((parse_spend_amount(" 12.5 ", "USD").expect("ok") - 12.5).abs() < 1e-9);
        assert_eq!(parse_spend_amount("0", "USD").expect("ok"), 0.0);
    }

    #[test]
    fn test_actual_spend_of_nan_reply_is_refused() {
        // The old Cost Explorer parse accepted "NaN" (fail-open).
        assert!(actual_spend_of(&output_with_spend(Some(("NaN", "USD")))).is_err());
    }

    #[test]
    fn test_budget_coordinates_from_requires_both_values() {
        let ok = budget_coordinates_from(Some(" 123 ".into()), Some("tv-prod-monthly".into()))
            .expect("ok");
        assert_eq!(ok.account_id, "123");
        assert_eq!(ok.budget_name, "tv-prod-monthly");
        assert!(budget_coordinates_from(None, Some("b".into())).is_err());
        assert!(budget_coordinates_from(Some("1".into()), None).is_err());
        assert!(budget_coordinates_from(Some(" ".into()), Some("b".into())).is_err());
        assert!(budget_coordinates_from(Some("1".into()), Some("".into())).is_err());
    }

    #[test]
    fn test_in_unstamped_month_start_is_utc_days_one_and_two() {
        assert!(in_unstamped_month_start(utc(2026, 11, 1, 0)));
        assert!(in_unstamped_month_start(utc(2026, 11, 1, 23)));
        assert!(in_unstamped_month_start(utc(2026, 11, 2, 0)));
        assert!(in_unstamped_month_start(utc(2026, 11, 2, 23)));
        assert!(!in_unstamped_month_start(utc(2026, 11, 3, 0)));
        assert!(!in_unstamped_month_start(utc(2026, 10, 31, 23)));
    }

    #[test]
    fn test_trusted_spend_for_line_day_one_at_or_above_line_is_unknown() {
        let day1 = utc(2026, 11, 1, 4);
        assert_eq!(trusted_spend_for_line(Some(75.0), None, 75.0, day1), None);
        assert_eq!(trusted_spend_for_line(Some(160.0), None, 75.0, day1), None);
        // Below the line on day 1 passes through: it can never stop the box.
        assert_eq!(
            trusted_spend_for_line(Some(3.0), None, 75.0, day1),
            Some(3.0)
        );
        assert_eq!(trusted_spend_for_line(None, None, 75.0, day1), None);
        // 2026-12-24: day 3 too, now that no field of the reply can prove the
        // month. From day 4 a breach reading is trusted.
        let day3 = utc(2026, 11, 3, 23);
        assert_eq!(trusted_spend_for_line(Some(80.0), None, 75.0, day3), None);
        assert_eq!(
            trusted_spend_for_line(Some(3.0), None, 75.0, day3),
            Some(3.0)
        );
        let day4 = utc(2026, 11, 4, 0);
        assert_eq!(
            trusted_spend_for_line(Some(80.0), None, 75.0, day4),
            Some(80.0)
        );
    }

    // Regression: 2026-10-26 (audit PR L4) — only UTC day 1 was distrusted, so
    // on Monday 2 November a Budgets figure still showing October's total at
    // or above the line could stop the box.
    #[test]
    fn test_regression_day_two_reading_at_or_above_line_is_unknown() {
        let day2 = utc(2026, 11, 2, 4);
        assert_eq!(trusted_spend_for_line(Some(160.0), None, 75.0, day2), None);
        assert_eq!(trusted_spend_for_line(Some(75.0), None, 75.0, day2), None);
        assert_eq!(
            trusted_spend_for_line(Some(3.0), None, 75.0, day2),
            Some(3.0)
        );
    }

    #[test]
    fn test_w32_a5_03_prior_utc_month_last_updated_is_always_unknown_on_any_day() {
        // UTC day 3 (Nov 3 04:00) with LastUpdatedTime on Oct 31 23:59 -> prior month => None!
        let nov_3 = utc(2026, 11, 3, 4);
        #[allow(clippy::cast_precision_loss)]
        let oct_31_end = Utc
            .with_ymd_and_hms(2026, 10, 31, 23, 59, 59)
            .single()
            .unwrap()
            .timestamp() as f64;
        assert_eq!(
            trusted_spend_for_line(Some(160.0), Some(oct_31_end), 54.0, nov_3),
            None
        );
        // Even below-line prior-month spend is treated as unknown (not this month's figure).
        assert_eq!(
            trusted_spend_for_line(Some(3.0), Some(oct_31_end), 54.0, nov_3),
            None
        );

        // Year rollover: Jan 5 2027 with LastUpdatedTime on Dec 31 2026 -> (2026, 12) < (2027, 1) => None!
        let jan_5_2027 = utc(2027, 1, 5, 10);
        #[allow(clippy::cast_precision_loss)]
        let dec_31_2026 = utc(2026, 12, 31, 23).timestamp() as f64;
        assert_eq!(
            trusted_spend_for_line(Some(60.0), Some(dec_31_2026), 54.0, jan_5_2027),
            None
        );

        // Exact UTC month boundary: Nov 1 00:00:00 is same month (still subject to day 1-3 guard on breach,
        // and trusted on day 4+ even if >48h stale within the same month!).
        let nov_4 = utc(2026, 11, 4, 4);
        #[allow(clippy::cast_precision_loss)]
        let nov_1_start = utc(2026, 11, 1, 0).timestamp() as f64;
        assert_eq!(
            trusted_spend_for_line(Some(60.0), Some(nov_1_start), 54.0, nov_4),
            Some(60.0)
        );
        // Same-month >48h stale on Nov 17 (Nov 14 stamp) stays trusted!
        let nov_17 = utc(2026, 11, 17, 6);
        #[allow(clippy::cast_precision_loss)]
        let nov_14 = utc(2026, 11, 14, 6).timestamp() as f64;
        assert_eq!(
            trusted_spend_for_line(Some(60.0), Some(nov_14), 54.0, nov_17),
            Some(60.0)
        );

        // Non-finite, out-of-range, or future stamps do NOT trip prior-month distrust.
        #[allow(clippy::cast_precision_loss)]
        let dec_1 = utc(2026, 12, 1, 0).timestamp() as f64;
        for stamp in [
            None,
            Some(f64::NAN),
            Some(f64::INFINITY),
            Some(f64::NEG_INFINITY),
            Some(1e30),
            Some(-1e30),
            Some(dec_1),
        ] {
            assert_eq!(
                trusted_spend_for_line(Some(60.0), stamp, 54.0, nov_4),
                Some(60.0),
                "stamp={stamp:?}"
            );
            assert!(!is_from_earlier_utc_month(stamp, nov_4), "stamp={stamp:?}");
        }
        assert!(is_from_earlier_utc_month(Some(oct_31_end), nov_3));
        assert!(is_from_earlier_utc_month(Some(dec_31_2026), jan_5_2027));
        assert!(!is_from_earlier_utc_month(Some(nov_1_start), nov_3));
        assert!(!is_from_earlier_utc_month(Some(nov_14), nov_17));
    }
}

#[cfg(test)]
mod figure_date_tests {
    use super::*;

    #[test]
    fn test_figure_date_ist_is_the_india_date_and_unknown_is_none() {
        let now = Utc
            .with_ymd_and_hms(2026, 12, 24, 9, 0, 0)
            .single()
            .unwrap();
        // One second before midnight in India.
        let before_midnight = Utc
            .with_ymd_and_hms(2026, 12, 21, 18, 29, 59)
            .single()
            .unwrap()
            .timestamp();
        // APPROVED: exact test epoch timestamps in f64.
        #[allow(clippy::cast_precision_loss)]
        let secs = before_midnight as f64;
        let day = |d| chrono::NaiveDate::from_ymd_opt(2026, 12, d);
        assert_eq!(figure_date_ist(Some(secs), now), day(21));
        assert_eq!(figure_date_ist(Some(secs + 1.0), now), day(22));
        assert_eq!(figure_date_ist(None, now), None);
        assert_eq!(figure_date_ist(Some(f64::NAN), now), None);
        assert_eq!(figure_date_ist(Some(secs + 10.0 * 86_400.0), now), None);
    }
}

#[cfg(test)]
mod env_tests {
    use super::*;
    use crate::test_support::{EnvVarGuard, env_lock};

    #[test]
    fn test_budget_coordinates_from_env_reads_both_variables() {
        let _lock = env_lock();
        let _acct = EnvVarGuard::set(BUDGET_ACCOUNT_ID_ENV, Some(" 123456789012 "));
        let _name = EnvVarGuard::set(BUDGET_NAME_ENV, Some("tv-prod-monthly"));
        assert_eq!(
            budget_coordinates_from_env(),
            Ok(BudgetCoordinates {
                account_id: "123456789012".to_string(),
                budget_name: "tv-prod-monthly".to_string(),
            })
        );
    }

    #[test]
    fn test_budget_coordinates_from_env_refuses_a_missing_variable() {
        let _lock = env_lock();
        let _acct = EnvVarGuard::set(BUDGET_ACCOUNT_ID_ENV, Some("123456789012"));
        let _name = EnvVarGuard::set(BUDGET_NAME_ENV, None);
        assert_eq!(
            budget_coordinates_from_env(),
            Err(format!("{BUDGET_NAME_ENV} env var is missing or empty"))
        );
    }
}
