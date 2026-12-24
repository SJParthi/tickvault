//! `--check-window`: may this server be touched right now?
//!
//! The deploy workflow reads the clock on GitHub before it sends the command,
//! and the steps before the restart can take tens of minutes. The server
//! therefore asks again, on its own India clock, before the files are swapped,
//! before the database is re-created and right before the app is restarted.
//!
//! Refused: 08:55 to 15:52 IST on a weekday or a day with a dated session,
//! and a whole Muhurat date, as the workflow does. A weekday holiday is refused
//! too, also as the workflow does. Settings that cannot be read are refused.
//! The owner's override allows everything. Cold path, O(1).
use chrono::{Datelike, NaiveDateTime, Timelike, Weekday};
use tickvault_common::config::ApplicationConfig;
use tickvault_common::constants::IST_UTC_OFFSET_SECONDS_I64;
use tickvault_common::trading_calendar::TradingCalendar;

/// 08:55:00, twenty minutes before the open.
const REFUSED_FROM_SECS: u32 = 32_100;
/// 15:52:00, when the workflow allows installs again.
const REFUSED_UNTIL_SECS: u32 = 57_120;

fn failure(reason: &str) -> String {
    format!("DEPLOY_WINDOW: {reason}")
}

/// Why nothing may be installed or restarted at `now` (IST).
fn refusal(now: NaiveDateTime, calendar: &TradingCalendar) -> Option<String> {
    let day = now.date();
    if calendar.is_muhurat_trading_day(day) {
        return Some(failure("today is a Muhurat date; nothing is installed"));
    }
    let weekday = !matches!(day.weekday(), Weekday::Sat | Weekday::Sun);
    let session = weekday || calendar.dated_box_session_secs(day).is_some();
    let secs = now.time().num_seconds_from_midnight();
    (session && (REFUSED_FROM_SECS..REFUSED_UNTIL_SECS).contains(&secs)).then(|| {
        failure(&format!(
            "it is {} IST; nothing is installed or restarted from 08:55 to 15:52",
            now.format("%H:%M")
        ))
    })
}

/// `forced` is the owner's `confirm_market_hours=yes`, passed as yes or no.
fn decide(
    forced: &str,
    now: NaiveDateTime,
    calendar: impl FnOnce() -> Result<TradingCalendar, String>,
) -> Result<(), String> {
    match forced {
        "yes" => return Ok(()),
        "no" => (),
        _ => return Err(failure("the override must be yes or no")),
    }
    refusal(now, &calendar()?).map_or(Ok(()), Err)
}

/// Runs in `/opt/tickvault`, on the settings this deploy installed.
pub(super) fn check(forced: &str, environment: &str) -> Result<(), String> {
    let now = chrono::Utc::now() + chrono::TimeDelta::seconds(IST_UTC_OFFSET_SECONDS_I64);
    decide(forced, now.naive_utc(), || {
        tickvault_app::boot_helpers::layered_config_figment(environment)
            .extract::<ApplicationConfig>()
            .map_err(|_| failure("the settings cannot be read"))
            .and_then(|config| {
                TradingCalendar::from_app_config(&config)
                    .map_err(|_| failure("the holiday list cannot be read"))
            })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shipped `config/base.toml`: Muhurat dates, holidays, special days.
    fn calendar() -> TradingCalendar {
        use figment::providers::{Format, Toml};
        let config: ApplicationConfig = figment::Figment::new()
            .merge(Toml::string(include_str!(
                "../../../../../config/base.toml"
            )))
            .extract()
            .expect("the shipped settings");
        TradingCalendar::from_app_config(&config).expect("the shipped calendar")
    }

    fn at(text: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S").expect("a time")
    }

    #[test]
    fn test_refusal_covers_the_session_and_nothing_else() {
        let calendar = calendar();
        for (now, refused) in [
            // Thursday.
            ("2026-12-24 08:39:00", false),
            ("2026-12-24 08:54:59", false),
            ("2026-12-24 08:55:00", true),
            ("2026-12-24 09:16:00", true),
            ("2026-12-24 15:51:59", true),
            ("2026-12-24 15:52:00", false),
            ("2026-12-24 23:59:59", false),
            // Christmas, a weekday holiday: refused like the workflow does.
            ("2026-12-25 11:00:00", true),
            // An ordinary Saturday.
            ("2026-12-26 11:00:00", false),
        ] {
            assert_eq!(refusal(at(now), &calendar).is_some(), refused, "{now}");
        }
    }

    #[test]
    fn test_refusal_covers_every_muhurat_date_whole() {
        let calendar = calendar();
        let mut day = at("2026-01-01 00:00:00").date();
        let mut found = 0;
        while day < at("2028-01-01 00:00:00").date() {
            if calendar.is_muhurat_trading_day(day) {
                found += 1;
                for hour in [0, 7, 18, 23] {
                    let now = day.and_hms_opt(hour, 0, 0).expect("a time");
                    assert!(refusal(now, &calendar).is_some(), "{now}");
                }
            }
            day = day.succ_opt().expect("a next day");
        }
        assert!(found > 0, "the shipped settings list a Muhurat date");
    }

    #[test]
    fn test_decide_override_and_unreadable_settings() {
        let open = at("2026-12-24 10:00:00");
        let night = at("2026-12-24 20:00:00");
        let broken = || Err(failure("broken"));
        assert_eq!(decide("yes", open, broken), Ok(()));
        assert!(decide("no", open, || Ok(calendar())).is_err());
        assert_eq!(decide("no", night, || Ok(calendar())), Ok(()));
        // Unreadable settings, or no answer at all, never mean "go on".
        assert!(decide("no", night, broken).is_err());
        assert!(decide("", night, || Ok(calendar())).is_err());
    }

    /// The entry point, on the real clock.
    #[test]
    fn test_check_takes_only_yes_or_no() {
        assert_eq!(check("yes", "prod"), Ok(()));
        assert!(check("maybe", "prod").is_err());
    }
}
