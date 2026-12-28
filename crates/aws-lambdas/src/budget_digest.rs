//! Daily budget digest — Rust port of the `budget-guards.tf` inline legacy
//! heredoc (`tv-prod-daily-budget-digest`, phase 2b-1).
//!
//! Runs on an EventBridge cron Mon-Fri. Reads month-to-date spend from the
//! free AWS Budgets API (`budgets:DescribeBudget`,
//! `Budget.CalculatedSpend.ActualSpend`) and publishes the Telegram-formatted
//! digest to SNS `tv-prod-alerts`.
//!
//! **⚠ CHANGED 2026-10-22 (plan item 63, operator Quote 37: "free spend
//! lookups").** Until this change the digest made three paid Cost Explorer
//! `GetCostAndUsage` calls (yesterday, month-to-date, month-to-date by
//! service). `DescribeBudget` returns ONE month-to-date total, so the
//! "Yesterday" line and the "Where it goes" per-service lines are gone. The
//! Budgets figure is refreshed by AWS about every 8 to 12 hours (Assumed, AWS
//! docs) and carries no month stamp, so on UTC day 1 the digest may show the
//! month that just ended; the digest stops nothing, so it shows the figure
//! with that caveat line rather than hiding it (see `crate::budget_spend`).
//!
//! **2026-12-24:** each run also reads the state of AWS's own budget stop and
//! adds one line only when it is failed, missing or unreadable
//! (`crate::budget_native_stop`).
//!
//! Environment variables: `ALERTS_TOPIC_ARN`, `BUDGET_NAME`,
//! `BUDGET_ACCOUNT_ID`.
//!
//! Parity notes kept: constants, emoji thresholds, date math (UTC dates), the
//! single-`$` USD renders, and the `{'ok': True, 'mtd_usd': .., 'pct': ..}`
//! return shape (plus `source`).

use chrono::{DateTime, Datelike, Duration, NaiveDate, Utc};
use lambda_runtime::Error;
use serde_json::{Value, json};
use tracing::info;

/// Exchange rate for rupee estimates in operator messages (updated 2026-12-14, Quote 66: ₹92.19/USD).
/// Typed in by hand; change [`INR_RATE_SET_ON`] with it.
pub const INR_PER_USD: f64 = 92.19;
/// The day (year, month, day) [`INR_PER_USD`] was set.
pub const INR_RATE_SET_ON: (i32, u32, u32) = (2026, 12, 14);
/// Past this many days the daily message says the rate is old (2026-12-24).
/// The message says it, not a failing build: a dated build check would block
/// every code change on the day the rate aged out.
pub const INR_RATE_STALE_AFTER_DAYS: i64 = 60;
/// India GST 18%.
pub const GST_MULT: f64 = 1.18;
/// The REAL ceiling is the AWS Budget that auto-stops the box (budget.tf
/// limit_amount) and the hourly `hard_stop_guard` kill line.
///
/// 2026-09-23 (Quote 23, operator): **$225 for September 2026 ONLY**, so the
/// month is not stopped at the old $150 line with ~a week of trading left;
/// from October 2026 the standing ceiling is **$150** again. The one-month
/// allowance is enforced in CODE, not by remembering to revert: the digest
/// and the guard both read
/// `hard_stop_guard::effective_budget_kill_usd(BUDGET_USD, year, month)`,
/// which clamps every month except 2026-09 to
/// `hard_stop_guard::STANDING_BUDGET_KILL_USD` ($170 since operator Quote 30, 2026-10-13; $100 from
/// November 2026 per operator Quote 33, then $85 per operator Quote 36, then $75 (GST included) from November 2026 per operator Quote 37,
/// 2026-10-21, with October 2026 capped at $170, then $185 by operator Quote 45, 2026-10-28;
/// November 2026 is $90 by operator Quote 52 ($140 since Quote 59, 2026-11-14); December 2026 was $62 by
/// operator Quote 54 (2026-11-11) and lowered to $54 (GST included, <= ₹5,000/mo at ₹92.19/USD) by
/// operator Quote 66 (2026-12-14)).
///
/// History: $55 → $25 (2026-07-19) → $35 (2026-07-31) → $100 (2026-08-08)
/// → $130 (2026-08-19) → $150 (2026-08-25, Quote 19) → $225 September only
/// → $150 (2026-10-01, audit PR30b: the scheduled revert; the month clamp now
/// changes nothing for any month, and stays as the backstop) → $170
/// (2026-10-13, operator Quote 30: AWS at or under ₹15,000 a month) → $185
/// (2026-10-28, operator Quote 45: October 2026 only; November onward $75)
/// → $90 November 2026 only (Quote 52) → $140 November 2026 only (Quote 59)
/// → $62 from December 2026 (Quote 54) → $54 from 2026-12-14 (Quote 66)
/// → $66 December 2026 only (2026-12-24, Quote 67), $54 again from January 2027.
/// KEEP IN SYNC with budget.tf limit_amount + budget-guards.tf
/// BUDGET_KILL_USD + hard_stop_guard::DEFAULT_BUDGET_KILL_USD —
/// `budget_ceiling_lockstep_guard.rs` fails the build if they drift.
pub const BUDGET_USD: f64 = 185.0;

/// SNS subject — legacy parity: `'[BUDGET] daily AWS cost'`.
pub const DIGEST_SUBJECT: &str = "[BUDGET] daily AWS cost";

/// The caveat line shown on UTC days 1 and 2 (day 1 only until 2026-10-26),
/// and on day 3 for a figure at or above the stop line, when a Budgets figure
/// may still be last month's (a `DescribeBudget` reply carries no month stamp).
pub const FIRST_DAY_CAVEAT: &str = "_Note_: in a month's first days this figure may still be last month's (AWS refreshes it every 8-12 h)";

/// Estimate rupees for a pre-tax service price, including GST (waste alerts).
pub fn inr(pre_tax_usd: f64) -> f64 {
    estimated_inr(pre_tax_usd) * GST_MULT
}

/// Convert the supplied dollars at the display rate. The account budget
/// includes tax in its actual spend, so its digest needs only this conversion.
fn estimated_inr(usd: f64) -> f64 {
    usd * INR_PER_USD
}

/// The digest line naming the rate, the day it was set and, once it is old, a
/// request for a fresh one.
pub fn inr_rate_line(today: NaiveDate) -> String {
    let (year, month, day) = INR_RATE_SET_ON;
    let set_on = NaiveDate::from_ymd_opt(year, month, day);
    let dated = set_on
        .map(|d| format!(" (rate of {})", d.format("%-d %b %Y")))
        .unwrap_or_default();
    let mut line =
        format!("Rupee estimates use ₹{INR_PER_USD}/USD{dated}. AWS budget totals include tax.");
    if let Some(age_days) = set_on.map(|d| (today - d).num_days())
        && age_days > INR_RATE_STALE_AFTER_DAYS
    {
        line.push_str(&format!(
            " ⚠️ This rate is {age_days} days old: the rupee figures may read low. Set a fresh one."
        ));
    }
    line
}

/// Traffic-light emoji — legacy parity: 🟢 <50, 🟡 <80, 🟠 <100, 🔴 ≥100.
pub fn emoji_for_pct(pct: f64) -> &'static str {
    if pct < 50.0 {
        "🟢"
    } else if pct < 80.0 {
        "🟡"
    } else if pct < 100.0 {
        "🟠"
    } else {
        "🔴"
    }
}

/// Calendar math for the digest — legacy parity including the December
/// special case (`... if today_utc.month < 12 else 31`).
///
/// `forecast_usd` is `None` when the figure's daily rate is unknown
/// (`days_elapsed` is `None` or not positive).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MonthMath {
    pub days_in_month: u32,
    pub days_remaining: u32,
    pub forecast_usd: Option<f64>,
}

/// `days_elapsed` is how many days of the billing month `mtd_usd` covers.
/// Until 2026-12-24 this divided by today's date, so a figure AWS had last
/// refreshed two days ago gave a daily rate, and a month-end forecast, that
/// read too low.
pub fn month_math(today_utc: NaiveDate, mtd_usd: f64, days_elapsed: Option<f64>) -> MonthMath {
    let days_in_month = if today_utc.month() < 12 {
        NaiveDate::from_ymd_opt(today_utc.year(), today_utc.month() + 1, 1)
            .map(|first_of_next| (first_of_next - Duration::days(1)).day())
            .unwrap_or(31)
    } else {
        31
    };
    let days_remaining = days_in_month.saturating_sub(today_utc.day());
    let forecast_usd = days_elapsed
        .filter(|days| *days > 0.0)
        .map(|days| (mtd_usd / days) * f64::from(days_in_month));
    MonthMath {
        days_in_month,
        days_remaining,
        forecast_usd,
    }
}

/// How many days of the billing month the figure covers, for the forecast.
///
/// - Known `LastUpdatedTime`: the days from the first of the month to it.
/// - Unknown (missing, not finite or future-dated): today's day of the month,
///   the only count left.
/// - Refreshed on UTC day 1 or 2, or unknown on those two days: `None`,
///   because the figure may still be last month's total and a rate from it
///   would mean nothing.
pub fn forecast_days_elapsed(
    last_updated_unix_secs: Option<f64>,
    now_utc: DateTime<Utc>,
) -> Option<f64> {
    if crate::budget_spend::data_age_secs(last_updated_unix_secs, now_utc).is_none() {
        return (!crate::budget_spend::in_unstamped_month_start(now_utc))
            .then(|| f64::from(now_utc.day()));
    }
    crate::budget_spend::days_elapsed_at_update(last_updated_unix_secs, now_utc)
}

/// The estimated UTC date this month's spend reaches `ceiling_usd` at the
/// figure's daily rate, or `None` when that is not before the month ends,
/// there is no rate, or the reported figure is already at the line (the
/// percentage line says so). It can lie in the past when the figure is old.
pub fn stop_line_crossing_date(
    today_utc: NaiveDate,
    mtd_usd: f64,
    days_elapsed: Option<f64>,
    ceiling_usd: f64,
) -> Option<NaiveDate> {
    let days_elapsed = days_elapsed.filter(|days| *days > 0.0)?;
    if mtd_usd <= 0.0 || mtd_usd >= ceiling_usd {
        return None;
    }
    let days_to_line = ceiling_usd * days_elapsed / mtd_usd;
    let days_in_month = month_math(today_utc, mtd_usd, None).days_in_month;
    if days_to_line >= f64::from(days_in_month) {
        return None;
    }
    // APPROVED: 0 <= days_to_line < 31, checked just above.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let day = days_to_line as u32 + 1;
    NaiveDate::from_ymd_opt(today_utc.year(), today_utc.month(), day)
}

/// The digest line for [`stop_line_crossing_date`].
fn stop_line_note(today_utc: NaiveDate, crossing: NaiveDate, ceiling_usd: f64) -> String {
    let day = crossing.format("%-d %b");
    if crossing < today_utc {
        format!(
            "_Stop line_:   ${ceiling_usd:.0} est. already crossed (about {day}); the server stops once AWS reports it"
        )
    } else {
        format!(
            "_Stop line_:   ${ceiling_usd:.0} est. crossed on {day}, before month end; the server stops once AWS reports it"
        )
    }
}

/// Render the Telegram digest body + the `% of budget`.
///
/// Since 2026-10-22 (plan item 63) the body has one spend line (this month,
/// from AWS Budgets); the "Yesterday" and per-service lines went with Cost
/// Explorer. On UTC day 1 a caveat line says the figure may be last month's.
///
/// `days_elapsed` is [`forecast_days_elapsed`]. Since 2026-12-24 a line names
/// the estimated date the stop line is crossed, when that is before month end.
pub fn render_digest(
    today_utc: NaiveDate,
    mtd_usd: f64,
    days_elapsed: Option<f64>,
) -> (String, f64) {
    // The ceiling THIS month — the same function the hourly guard uses, so
    // the digest and the kill line can never name different numbers.
    // `today_utc` is the UTC billing day (AWS billing's own calendar).
    let ceiling = crate::hard_stop_guard::effective_budget_kill_usd(
        BUDGET_USD,
        today_utc.year(),
        today_utc.month(),
    );
    let pct = if ceiling != 0.0 {
        (mtd_usd / ceiling) * 100.0
    } else {
        0.0
    };
    // The same days (UTC 1–3) the hourly guard will not act on such a figure.
    let last_month =
        crate::budget_spend::may_be_last_months_total(mtd_usd, ceiling, today_utc.day());
    let emoji = if last_month {
        "ℹ️"
    } else {
        emoji_for_pct(pct)
    };
    let days_elapsed = days_elapsed.filter(|_| !last_month);
    let m = month_math(today_utc, mtd_usd, days_elapsed);
    let forecast = match m.forecast_usd {
        Some(usd) => format!("₹{:.0}   (${usd:.2})", estimated_inr(usd)),
        None => "pending (this figure may still be last month's)".to_string(),
    };
    let budget_line = if last_month {
        format!("_Of ${ceiling:.0} stop-budget_: pending (may still be last month's total)")
    } else {
        format!("_Of ${ceiling:.0} stop-budget_: {pct:.0}%")
    };

    let mut lines = vec![
        format!("{emoji} *AWS Cost — tickvault*"),
        format!(
            "_This month_:  ₹{:.0}   (${:.2})",
            estimated_inr(mtd_usd),
            mtd_usd
        ),
        // Derived from the EFFECTIVE ceiling for this UTC month.
        budget_line,
        format!("_Forecast EOM_: {forecast}"),
    ];
    if let Some(crossing) = stop_line_crossing_date(today_utc, mtd_usd, days_elapsed, ceiling) {
        lines.push(stop_line_note(today_utc, crossing, ceiling));
    }
    lines.push(format!("_Days left_:   {}", m.days_remaining));
    lines.push(inr_rate_line(today_utc));
    // 2026-10-26 (audit PR L4): days 1 and 2, plus day 3 when over the line.
    if (crate::budget_spend::UNSTAMPED_FIRST_DAY_OF_MONTH
        ..=crate::budget_spend::UNSTAMPED_LAST_DAY_OF_MONTH)
        .contains(&today_utc.day())
        || last_month
    {
        lines.push(FIRST_DAY_CAVEAT.to_string());
    }
    (lines.join("\n"), pct)
}

/// Shown instead of bogus `🔴 100%` / `10×` EOM projections when AWS Budgets
/// `LastUpdatedTime` still points at an earlier UTC billing month (e.g. >48 h
/// lag extending onto UTC day 3+).
pub const PRIOR_MONTH_LAG_NOTE: &str = "_Note_: AWS Budgets has not refreshed for this UTC billing month yet; MTD and EOM forecast are pending";

/// Render the Telegram digest body + `% of budget` from a full
/// [`crate::budget_spend::SpendReading`].
///
/// When `reading.last_updated_unix_secs` proves the figure still belongs to an
/// earlier UTC billing month ([`crate::budget_spend::is_from_earlier_utc_month`]),
/// renders a neutral pending notice instead of mislabeling last month's final
/// total as this month's MTD spend (which would otherwise emit bogus
/// `🔴 100%` / `10×` EOM forecasts on UTC day 3+ during AWS Budgets lag).
pub fn render_digest_for_reading(
    now_utc: DateTime<Utc>,
    reading: crate::budget_spend::SpendReading,
) -> (String, f64) {
    let today_utc = now_utc.date_naive();
    if crate::budget_spend::is_from_earlier_utc_month(reading.last_updated_unix_secs, now_utc) {
        let ceiling = crate::hard_stop_guard::effective_budget_kill_usd(
            BUDGET_USD,
            today_utc.year(),
            today_utc.month(),
        );
        let m = month_math(today_utc, 0.0, None);
        let lines = [
            "⏳ *AWS Cost — tickvault*".to_string(),
            "_This month_:  pending (AWS Budgets still showing prior UTC month)".to_string(),
            format!("_Of ${ceiling:.0} stop-budget_: pending"),
            "_Forecast EOM_: pending".to_string(),
            format!("_Days left_:   {}", m.days_remaining),
            inr_rate_line(today_utc),
            PRIOR_MONTH_LAG_NOTE.to_string(),
        ];
        return (lines.join("\n"), 0.0);
    }
    let (mut message, pct) = render_digest(
        today_utc,
        reading.actual_usd,
        forecast_days_elapsed(reading.last_updated_unix_secs, now_utc),
    );
    if let Some(line) = figure_age_line(reading.last_updated_unix_secs, now_utc) {
        message.push('\n');
        message.push_str(&line);
    }
    (message, pct)
}

/// IST minus UTC, in minutes.
const IST_OFFSET_MINUTES: i64 = 330;
const SECS_PER_HOUR: f64 = 3_600.0;
/// Below this age the line counts hours, above it days.
const FIGURE_AGE_IN_HOURS_UP_TO: f64 = 48.0;

/// The digest line saying when AWS last refreshed the figure, or `None` when
/// that time is unknown or in the future. AWS can be two days behind
/// (measured 2026-11-16), and the message did not say so.
fn figure_age_line(last_updated_unix_secs: Option<f64>, now_utc: DateTime<Utc>) -> Option<String> {
    let age_hours =
        crate::budget_spend::data_age_secs(last_updated_unix_secs, now_utc)? / SECS_PER_HOUR;
    // APPROVED: whole seconds of a finite, past epoch stamp (checked just above).
    #[allow(clippy::cast_possible_truncation)]
    let updated = DateTime::from_timestamp(last_updated_unix_secs? as i64, 0)?;
    let when = (updated + Duration::minutes(IST_OFFSET_MINUTES)).format("%-d %b, %-I:%M %p IST");
    let age = if age_hours < FIGURE_AGE_IN_HOURS_UP_TO {
        format!("{age_hours:.0} hours old")
    } else {
        format!("{:.1} days old", age_hours / 24.0)
    };
    Some(format!("_Figure as of_: {when} ({age})"))
}

/// The success return — legacy parity: `{'ok': True, 'mtd_usd': .., 'pct': ..}`,
/// plus the spend source (`budgets`).
pub fn success_result(mtd_usd: f64, pct: f64) -> Value {
    json!({
        "ok": true,
        "mtd_usd": mtd_usd,
        "pct": pct,
        "source": crate::budget_spend::SPEND_SOURCE,
    })
}

/// Entry point — EventBridge cron invoke (payload unused, like the legacy runtime).
///
/// UNPROVEN until deploy: the live Budgets + SNS legs run only in a real
/// Lambda invoke. A failed or refused Budgets read (missing reply pieces,
/// NaN, negative, non-USD) is an `Err`: the Lambda errors and its Errors
/// metric fires, never a silent ₹0 digest.
pub async fn handle(_event: Value) -> Result<Value, Error> {
    let topic_arn = std::env::var("ALERTS_TOPIC_ARN")
        .map_err(|_| Error::from("ALERTS_TOPIC_ARN env var is missing"))?;
    let coords = crate::budget_spend::budget_coordinates_from_env().map_err(Error::from)?;

    let budgets = crate::clients::budgets_us_east_1().await;
    let sns = crate::clients::sns(&crate::clients::sdk_config().await);
    publish_digest(&budgets, &sns, &coords, &topic_arn, Utc::now()).await
}

/// Read the spend and the state of AWS's own stop, then send the one message.
async fn publish_digest(
    budgets: &aws_sdk_budgets::Client,
    sns: &aws_sdk_sns::Client,
    coords: &crate::budget_spend::BudgetCoordinates,
    topic_arn: &str,
    now_utc: DateTime<Utc>,
) -> Result<Value, Error> {
    let reading = crate::budget_spend::describe_spend_reading(budgets, coords)
        .await
        .map_err(Error::from)?;
    let stale_prior_month =
        crate::budget_spend::is_from_earlier_utc_month(reading.last_updated_unix_secs, now_utc);

    let (mut message, pct) = render_digest_for_reading(now_utc, reading);
    // 2026-12-24: one more line only when AWS's own stop is not ready.
    let native_stop = crate::budget_native_stop::read_native_stop(budgets, coords).await;
    if let Some(note) = crate::budget_native_stop::native_stop_note(native_stop) {
        message.push('\n');
        message.push_str(note);
    }

    sns.publish()
        .topic_arn(topic_arn)
        .subject(DIGEST_SUBJECT)
        .message(&message)
        .send()
        .await?;
    info!(
        mtd_usd = reading.actual_usd,
        pct,
        stale_prior_month,
        ?native_stop,
        source = crate::budget_spend::SPEND_SOURCE,
        "daily budget digest published"
    );

    if stale_prior_month {
        Ok(json!({
            "ok": true,
            "mtd_usd": Value::Null,
            "pct": pct,
            "stale_prior_month": true,
            "source": crate::budget_spend::SPEND_SOURCE,
        }))
    } else {
        Ok(success_result(reading.actual_usd, pct))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The fixtures below are dated July 2026, so the digest names the
    /// STANDING ceiling, never the September-only allowance.
    fn july_ceiling() -> f64 {
        crate::hard_stop_guard::effective_budget_kill_usd(BUDGET_USD, 2026, 7)
    }

    #[test]
    fn test_digest_names_the_standing_line_in_every_month_since_the_revert() {
        // Operator Quote 45 (2026-10-28): the configured ceiling is $185, so
        // even a September-2026 date (the old one-month allowance) reads $185.
        let sept = NaiveDate::from_ymd_opt(2026, 9, 23).unwrap();
        let (msg, pct) = render_digest(sept, 92.5, Some(23.0));
        assert!(msg.contains("_Of $185 stop-budget_: 50%"), "{msg}");
        assert!((pct - 50.0).abs() < 1e-9);

        // October: $185 of spend is 100% of the October $185 line — red.
        let oct = NaiveDate::from_ymd_opt(2026, 10, 5).unwrap();
        let (msg, pct) = render_digest(oct, 185.0, Some(5.0));
        assert!(msg.contains("_Of $185 stop-budget_: 100%"), "{msg}");
        assert!(msg.starts_with("🔴"), "{msg}");
        assert!((pct - 100.0).abs() < 1e-9);
    }

    #[test]
    fn test_inr_for_pre_tax_prices_applies_rate_and_gst() {
        assert!((inr(1.0) - (92.19 * 1.18)).abs() < 1e-9); // 92.19 * 1.18
        assert_eq!(inr(0.0), 0.0);
    }

    #[test]
    fn test_inr_rate_line_dates_the_rate_and_flags_an_old_one() {
        // A new rate must bring its own date: change both here together.
        assert_eq!(
            (INR_PER_USD, INR_RATE_SET_ON),
            (92.19, (2026, 12, 14)),
            "the rupee rate and the day it was set change together"
        );
        let set_on = NaiveDate::from_ymd_opt(2026, 12, 14).unwrap();
        let fresh = inr_rate_line(set_on + Duration::days(INR_RATE_STALE_AFTER_DAYS));
        assert!(
            fresh.contains("₹92.19/USD (rate of 14 Dec 2026)"),
            "{fresh}"
        );
        assert!(!fresh.contains("days old"), "{fresh}");
        let old = inr_rate_line(set_on + Duration::days(INR_RATE_STALE_AFTER_DAYS + 1));
        assert!(old.contains("This rate is 61 days old"), "{old}");
        // Both shapes of the daily message carry the line.
        let (msg, _) = render_digest(set_on, 10.0, Some(14.0));
        assert!(msg.contains(&inr_rate_line(set_on)), "{msg}");
    }

    /// Runs the digest against a loopback AWS account whose budget actions
    /// are `actions`, and returns the one published message.
    async fn published_with(actions: &'static str) -> String {
        use crate::test_support::{
            Fleet, LoopbackResponse, loopback_sdk_config, recorded, start_loopback_aws,
        };
        let fleet = Fleet::default();
        let (endpoint, requests) = start_loopback_aws(move |req| {
            if req.target.ends_with(".DescribeBudgetActionsForBudget") {
                LoopbackResponse::json(200, actions)
            } else {
                fleet.respond(req)
            }
        })
        .await;
        let config = loopback_sdk_config(&endpoint).await;
        let out = publish_digest(
            &aws_sdk_budgets::Client::new(&config),
            &crate::clients::sns(&config),
            &crate::budget_spend::BudgetCoordinates {
                account_id: "123456789012".to_string(),
                budget_name: "tv".to_string(),
            },
            "arn:aws:sns:ap-south-1:111:tv_alerts",
            at(2026, 12, 25, 12),
        )
        .await
        .expect("published");
        assert_eq!(out["ok"], serde_json::json!(true));
        let messages: Vec<String> = recorded(&requests)
            .iter()
            .filter_map(|r| r.form_value("Message"))
            .collect();
        assert_eq!(messages.len(), 1, "one message a run");
        messages.concat()
    }

    #[tokio::test]
    async fn test_digest_adds_one_line_only_when_the_aws_stop_is_not_ready() {
        const READY: &str = r#"{"Actions":[{"ActionId":"a","BudgetName":"tv","NotificationType":"ACTUAL","ActionType":"RUN_SSM_DOCUMENTS","ExecutionRoleArn":"r","ApprovalModel":"AUTOMATIC","Status":"STANDBY","Subscribers":[]}]}"#;
        const FAILED: &str = r#"{"Actions":[{"ActionId":"a","BudgetName":"tv","NotificationType":"ACTUAL","ActionType":"RUN_SSM_DOCUMENTS","ExecutionRoleArn":"r","ApprovalModel":"AUTOMATIC","Status":"EXECUTION_FAILURE","Subscribers":[]}]}"#;
        let ready = published_with(READY).await;
        assert!(ready.contains("($12.34)"), "{ready}");
        assert!(!ready.contains("AWS's own stop"), "{ready}");
        let failed = published_with(FAILED).await;
        assert!(failed.contains("AWS's own stop_: FAILED"), "{failed}");
        let missing = published_with(r#"{"Actions":[]}"#).await;
        assert!(missing.contains("AWS's own stop_: MISSING"), "{missing}");
    }

    #[test]
    fn test_emoji_thresholds_match_legacy() {
        assert_eq!(emoji_for_pct(0.0), "🟢");
        assert_eq!(emoji_for_pct(49.999), "🟢");
        assert_eq!(emoji_for_pct(50.0), "🟡");
        assert_eq!(emoji_for_pct(79.999), "🟡");
        assert_eq!(emoji_for_pct(80.0), "🟠");
        assert_eq!(emoji_for_pct(99.999), "🟠");
        assert_eq!(emoji_for_pct(100.0), "🔴");
        assert_eq!(emoji_for_pct(250.0), "🔴");
    }

    #[test]
    fn test_month_math_mid_month() {
        let d = NaiveDate::from_ymd_opt(2026, 7, 18).unwrap();
        let m = month_math(d, 20.0, Some(18.0));
        assert_eq!(m.days_in_month, 31);
        assert_eq!(m.days_remaining, 13);
        // (20 / 18) * 31
        let forecast = m.forecast_usd.unwrap();
        assert!((forecast - (20.0 / 18.0) * 31.0).abs() < 1e-9);
        // No day count, or a zero one: no forecast, never a division by zero.
        assert_eq!(month_math(d, 20.0, None).forecast_usd, None);
        assert_eq!(month_math(d, 20.0, Some(0.0)).forecast_usd, None);
    }

    #[test]
    fn test_month_math_february_and_leap() {
        let feb = NaiveDate::from_ymd_opt(2026, 2, 10).unwrap();
        assert_eq!(month_math(feb, 1.0, Some(10.0)).days_in_month, 28);
        let leap = NaiveDate::from_ymd_opt(2028, 2, 10).unwrap();
        assert_eq!(month_math(leap, 1.0, Some(10.0)).days_in_month, 29);
    }

    #[test]
    fn test_month_math_december_legacy_special_case() {
        // legacy: `... if today_utc.month < 12 else 31`.
        let dec = NaiveDate::from_ymd_opt(2026, 12, 5).unwrap();
        let m = month_math(dec, 5.0, Some(5.0));
        assert_eq!(m.days_in_month, 31);
        assert_eq!(m.days_remaining, 26);
    }

    #[test]
    fn test_render_digest_full_message_shape() {
        let today = NaiveDate::from_ymd_opt(2026, 7, 18).unwrap();
        let (msg, pct) = render_digest(today, 10.0, Some(18.0));
        let ceiling = july_ceiling();
        assert!((pct - (10.0 / ceiling) * 100.0).abs() < 1e-9);
        assert!(msg.starts_with("🟢 *AWS Cost — tickvault*"));
        assert!(msg.contains("_This month_:  ₹922   ($10.00)"), "{msg}");
        // Both halves derived: the ceiling AND the percentage of it, so an
        // authorized budget change never turns into a spurious failure.
        let expected_pct = 10.00_f64 / ceiling * 100.0;
        assert!(
            msg.contains(&format!(
                "_Of ${ceiling:.0} stop-budget_: {expected_pct:.0}%"
            )),
            "{msg}"
        );
        assert!(msg.contains("_Days left_:   13"), "{msg}");
        assert!(!msg.contains(FIRST_DAY_CAVEAT), "{msg}");
    }

    #[test]
    fn test_digest_converts_tax_inclusive_actual_and_forecast_once() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 25).unwrap();
        let (msg, pct) = render_digest(today, 41.537, Some(25.0));
        assert!(msg.contains("_This month_:  ₹3829   ($41.54)"), "{msg}");
        assert!(msg.contains("_Forecast EOM_: ₹4748   ($51.51)"), "{msg}");
        assert!(msg.contains("₹92.19/USD"), "{msg}");
        assert!((pct - 41.537 / 80.0 * 100.0).abs() < 1e-9);
    }

    #[test]
    fn test_render_digest_has_no_yesterday_or_per_service_lines() {
        // 2026-10-22 (plan item 63): DescribeBudget gives one total; the
        // lines that needed Cost Explorer are gone, never rendered as ₹0.
        let today = NaiveDate::from_ymd_opt(2026, 7, 18).unwrap();
        let (msg, _) = render_digest(today, 10.0, Some(18.0));
        assert!(!msg.contains("Yesterday"), "{msg}");
        assert!(!msg.contains("Where it goes"), "{msg}");
    }

    #[test]
    fn test_render_digest_first_utc_day_carries_the_caveat() {
        let day1 = NaiveDate::from_ymd_opt(2026, 11, 1).unwrap();
        let (msg, _) = render_digest(day1, 160.0, Some(1.0));
        assert!(msg.contains(FIRST_DAY_CAVEAT), "{msg}");
        let day2 = NaiveDate::from_ymd_opt(2026, 11, 2).unwrap();
        let (msg, _) = render_digest(day2, 3.0, Some(2.0));
        assert!(msg.contains(FIRST_DAY_CAVEAT), "{msg}");
        let day3 = NaiveDate::from_ymd_opt(2026, 11, 3).unwrap();
        let (msg, _) = render_digest(day3, 3.0, Some(3.0));
        assert!(!msg.contains(FIRST_DAY_CAVEAT), "{msg}");
    }

    /// 2026-12-24 (updated 2026-12-27 Quote 71 $80 ceiling): December's $83
    /// carryover read on 3 January must not become a January forecast; the
    /// same figure on 5 January is this month's.
    #[test]
    fn test_regression_day_three_figure_over_the_line_is_not_forecast() {
        let on = |day| NaiveDate::from_ymd_opt(2027, 1, day).unwrap();
        let (msg, _) = render_digest(on(3), 83.0, Some(3.0));
        assert!(msg.starts_with("ℹ️ *AWS Cost — tickvault*"), "{msg}");
        assert!(
            !msg.contains("🔴"),
            "day 3 carryover must not be red: {msg}"
        );
        assert!(
            msg.contains("stop-budget_: pending (may still be last month's total)"),
            "{msg}"
        );
        assert!(msg.contains(FIRST_DAY_CAVEAT), "{msg}");
        assert!(msg.contains("_Forecast EOM_: pending"), "{msg}");
        let (msg, _) = render_digest(on(5), 83.0, Some(5.0));
        assert!(msg.starts_with("🔴 *AWS Cost — tickvault*"), "{msg}");
        assert!(!msg.contains(FIRST_DAY_CAVEAT), "{msg}");
        assert!(!msg.contains("pending"), "{msg}");
    }

    #[test]
    fn test_render_digest_empty_month() {
        let today = NaiveDate::from_ymd_opt(2026, 7, 2).unwrap();
        let (msg, pct) = render_digest(today, 0.0, Some(2.0));
        assert_eq!(pct, 0.0);
        assert!(msg.contains(&format!("_Of ${:.0} stop-budget_: 0%", july_ceiling())));
    }

    #[test]
    fn test_render_digest_over_budget_is_red() {
        let today = NaiveDate::from_ymd_opt(2026, 7, 18).unwrap();
        // Derived from the const so a future ceiling change can never
        // silently turn this into an under-budget case.
        let (msg, pct) = render_digest(today, july_ceiling() * 1.2, Some(18.0));
        assert!(pct > 100.0);
        assert!(msg.starts_with("🔴"));
    }

    #[test]
    fn test_success_result_shape() {
        let v = success_result(12.5, 22.7);
        assert_eq!(v["ok"], serde_json::json!(true));
        assert_eq!(v["mtd_usd"], serde_json::json!(12.5));
        assert_eq!(v["pct"], serde_json::json!(22.7));
        assert_eq!(v["source"], serde_json::json!("budgets"));
    }

    #[test]
    fn test_digest_subject_is_legacy_literal() {
        assert_eq!(DIGEST_SUBJECT, "[BUDGET] daily AWS cost");
    }

    #[test]
    fn test_emoji_for_pct_boundaries_and_negative() {
        assert_eq!(emoji_for_pct(-5.0), "🟢");
        assert_eq!(emoji_for_pct(49.9), "🟢");
        assert_eq!(emoji_for_pct(50.0), "🟡");
        assert_eq!(emoji_for_pct(80.0), "🟠");
        assert_eq!(emoji_for_pct(100.0), "🔴");
    }

    #[test]
    fn test_render_digest_for_reading_suppresses_prior_month_lag_on_day_3_plus() {
        use chrono::TimeZone;
        let jan_3 = Utc.with_ymd_and_hms(2027, 1, 3, 4, 0, 0).single().unwrap();
        // APPROVED: exact test epoch timestamp in f64.
        #[allow(clippy::cast_precision_loss)]
        let dec_31_stamp = Utc
            .with_ymd_and_hms(2026, 12, 31, 23, 30, 0)
            .single()
            .unwrap()
            .timestamp() as f64;
        let reading = crate::budget_spend::SpendReading {
            actual_usd: 80.0,
            last_updated_unix_secs: Some(dec_31_stamp),
        };
        let (msg, pct) = render_digest_for_reading(jan_3, reading);
        assert_eq!(pct, 0.0);
        assert!(msg.starts_with("⏳ *AWS Cost — tickvault*"), "{msg}");
        assert!(!msg.contains("🔴"), "must not emit bogus red alert: {msg}");
        assert!(!msg.contains("100%"), "must not emit bogus 100%: {msg}");
        assert!(msg.contains(PRIOR_MONTH_LAG_NOTE), "{msg}");
        assert!(msg.contains("_Forecast EOM_: pending"), "{msg}");

        // Current-month timestamp renders normally.
        // APPROVED: exact test epoch timestamp in f64.
        #[allow(clippy::cast_precision_loss)]
        let jan_3_stamp = Utc
            .with_ymd_and_hms(2027, 1, 3, 2, 0, 0)
            .single()
            .unwrap()
            .timestamp() as f64;
        let current = crate::budget_spend::SpendReading {
            actual_usd: 8.0,
            last_updated_unix_secs: Some(jan_3_stamp),
        };
        let (msg_cur, pct_cur) = render_digest_for_reading(jan_3, current);
        assert!(
            msg_cur.starts_with("🟢 *AWS Cost — tickvault*"),
            "{msg_cur}"
        );
        assert!((pct_cur - 10.0).abs() < 1e-9);
        assert!(!msg_cur.contains(PRIOR_MONTH_LAG_NOTE), "{msg_cur}");
    }

    /// An exact epoch stamp as the API sends it.
    fn stamp(y: i32, mo: u32, d: u32, h: u32) -> f64 {
        use chrono::TimeZone;
        // APPROVED: exact test epoch timestamp in f64.
        #[allow(clippy::cast_precision_loss)]
        let secs = Utc
            .with_ymd_and_hms(y, mo, d, h, 0, 0)
            .single()
            .unwrap()
            .timestamp() as f64;
        secs
    }

    fn at(y: i32, mo: u32, d: u32, h: u32) -> DateTime<Utc> {
        use chrono::TimeZone;
        Utc.with_ymd_and_hms(y, mo, d, h, 0, 0).single().unwrap()
    }

    #[test]
    fn test_regression_forecast_divides_by_the_age_of_the_figure_not_todays_date() {
        // $61.60 as of 23 Dec 00:00 UTC (22 days of spend), read on 25 Dec.
        // $2.80/day -> 31-day forecast = $86.80 (above the $80 line).
        // The old code divided by 25 and forecast $76.38, under the $80 line.
        let reading = crate::budget_spend::SpendReading {
            actual_usd: 61.6,
            last_updated_unix_secs: Some(stamp(2026, 12, 23, 0)),
        };
        let (msg, _) = render_digest_for_reading(at(2026, 12, 25, 12), reading);
        assert!(msg.contains("($86.80)"), "{msg}");
        assert!(!msg.contains("($76.38)"), "{msg}");
        // $2.80 a day reaches $80 after 28.57 days: 29 December.
        assert!(
            msg.contains("_Stop line_:   $80 est. crossed on 29 Dec, before month end"),
            "{msg}"
        );
    }

    #[test]
    fn test_regression_digest_says_how_old_the_figure_is() {
        // Refreshed 3 Jan 06:00 UTC, read on 5 Jan 13:00 UTC.
        let reading = crate::budget_spend::SpendReading {
            actual_usd: 4.0,
            last_updated_unix_secs: Some(stamp(2027, 1, 3, 6)),
        };
        let (msg, _) = render_digest_for_reading(at(2027, 1, 5, 13), reading);
        assert!(
            msg.ends_with("\n_Figure as of_: 3 Jan, 11:30 AM IST (2.3 days old)"),
            "{msg}"
        );
    }

    #[test]
    fn test_figure_age_line_hours_unknown_and_future() {
        let now = at(2027, 1, 5, 12);
        assert_eq!(
            figure_age_line(Some(stamp(2027, 1, 5, 2)), now).as_deref(),
            Some("_Figure as of_: 5 Jan, 7:30 AM IST (10 hours old)")
        );
        for unknown in [None, Some(f64::NAN), Some(stamp(2027, 1, 6, 0))] {
            assert_eq!(figure_age_line(unknown, now), None);
        }
    }

    #[test]
    fn test_forecast_days_elapsed_known_unknown_and_month_start() {
        let now = at(2026, 12, 25, 12);
        assert_eq!(
            forecast_days_elapsed(Some(stamp(2026, 12, 23, 12)), now),
            Some(22.5)
        );
        // Unknown or future-dated: today's date is the only count left.
        assert_eq!(forecast_days_elapsed(None, now), Some(25.0));
        assert_eq!(forecast_days_elapsed(Some(f64::NAN), now), Some(25.0));
        assert_eq!(
            forecast_days_elapsed(Some(stamp(2026, 12, 26, 0)), now),
            Some(25.0)
        );
        // No refresh time on the 1st or 2nd: it may be last month's total.
        assert_eq!(forecast_days_elapsed(None, at(2026, 12, 2, 23)), None);
        assert_eq!(forecast_days_elapsed(None, at(2026, 12, 3, 0)), Some(3.0));
        // Refreshed in the first 48 hours: no rate, so the forecast is pending.
        let early = Some(stamp(2026, 12, 2, 6));
        assert_eq!(forecast_days_elapsed(early, now), None);
        let (msg, _) = render_digest_for_reading(
            at(2026, 12, 3, 12),
            crate::budget_spend::SpendReading {
                actual_usd: 60.0,
                last_updated_unix_secs: early,
            },
        );
        assert!(msg.contains("_Forecast EOM_: pending"), "{msg}");
        assert!(!msg.contains("_Stop line_"), "{msg}");
    }

    #[test]
    fn test_stop_line_crossing_date_only_before_month_end() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 25).unwrap();
        let on = |day| NaiveDate::from_ymd_opt(2026, 12, day);
        // $1 a day: $30.50 is crossed during the 31st, $31 only as January starts.
        let date = |line| stop_line_crossing_date(today, 20.0, Some(20.0), line);
        assert_eq!(date(30.5), on(31));
        assert_eq!(date(31.0), None);
        // An old figure can put the crossing in the past.
        assert_eq!(date(21.0), on(22));
        // Already reported at or over the line: the percentage line says it.
        assert_eq!(date(20.0), None);
        assert_eq!(date(19.0), None);
        assert_eq!(stop_line_crossing_date(today, 0.0, Some(20.0), 80.0), None);
        assert_eq!(stop_line_crossing_date(today, 20.0, None, 80.0), None);
        assert_eq!(stop_line_crossing_date(today, 20.0, Some(0.0), 80.0), None);
    }

    #[test]
    fn test_digest_stop_line_wording_past_future_and_absent() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 25).unwrap();
        // $3.60 a day from a figure 20 days in ($72): $80 after 22.22 days, 23 December.
        let (msg, _) = render_digest(today, 72.0, Some(20.0));
        assert!(msg.contains("est. already crossed (about 23 Dec)"), "{msg}");
        // $2 a day ends December at $62, under the $80 line: no such line.
        let (msg, _) = render_digest(today, 50.0, Some(25.0));
        assert!(!msg.contains("_Stop line_"), "{msg}");
    }
}
