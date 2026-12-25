//! `GET` and `POST /api/market-halt`: the market-wide halt state, and the
//! owner's command to it.
//!
//! ```text
//! GET  /api/market-halt
//! POST /api/market-halt  {"action":"halt","resume_at":"14:15"}
//!                        {"action":"close"}   trading is over for today
//!                        {"action":"clear"}   trading is on, or a false alarm
//! ```
//!
//! The command changes only the halt state the paper chain and the silence
//! checks read. It places, cancels or blocks no real order. Bearer token on
//! both. Cold: a few atomic loads, no database.

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};

use tickvault_common::constants::IST_UTC_OFFSET_SECONDS_I64;
use tickvault_common::market_halt::{
    HALT_WATCH_CLOSE_SOD, HaltCommand, HaltSwitch, SWITCH, parse_hhmm,
};

const SECS_PER_DAY: i64 = 86_400;

/// One stretch with no trading, `HH:MM:SS` IST.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HaltStretch {
    pub from: String,
    /// `null` while it lasts.
    pub to: Option<String>,
}

/// What the page or the command answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MarketHaltView {
    /// The look-out is running. `false` means the state cannot be known.
    pub watching: bool,
    pub state: &'static str,
    /// When normal trading is expected, for a timed halt.
    pub trading_from: Option<String>,
    pub halts_today: Vec<HaltStretch>,
    /// New paper entries are refused right now.
    pub entries_refused: bool,
    /// The silence-only feed checks stand down right now.
    pub silence_checks_paused: bool,
}

/// The owner's command.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarketHaltRequest {
    pub action: String,
    /// `HH:MM` IST, only with `halt`.
    #[serde(default)]
    pub resume_at: Option<String>,
}

fn now_ist_secs() -> i64 {
    chrono::Utc::now()
        .timestamp()
        .saturating_add(IST_UTC_OFFSET_SECONDS_I64)
}

fn clock(at: i64) -> String {
    let s = at.rem_euclid(SECS_PER_DAY);
    format!("{:02}:{:02}:{:02}", s / 3_600, s / 60 % 60, s % 60)
}

/// The view of `switch` at IST epoch second `now`.
#[must_use]
pub fn view_at(switch: &HaltSwitch, now: i64) -> MarketHaltView {
    let state = switch.state_at(now);
    MarketHaltView {
        watching: switch.is_fresh(now),
        state: state.label(),
        trading_from: switch.trading_from(now).map(clock),
        halts_today: switch
            .halt_windows(now.div_euclid(SECS_PER_DAY))
            .map(|w| HaltStretch {
                from: clock(w.from),
                to: w.to.map(clock),
            })
            .collect(),
        entries_refused: switch.guards_orders() && state.entry_refusal().is_some(),
        silence_checks_paused: switch.pauses_silence_checks(now),
    }
}

/// Resolves the session close cutoff for `resume_at` on the IST day of `now`.
/// On an ordinary day this is [`HALT_WATCH_CLOSE_SOD`] (15:30 IST). On a
/// Muhurat or special evening session it widens up to the configured session
/// end (capped at [`MUHURAT_PERSIST_END_SECS_OF_DAY_IST`], 19:30 IST).
fn session_close_sod(muhurat_window: Option<(u32, u32)>, is_muhurat_day: bool) -> i64 {
    let muhurat_cap = i64::from(tickvault_common::constants::MUHURAT_PERSIST_END_SECS_OF_DAY_IST);
    if let Some((_, end)) = muhurat_window {
        return i64::from(end).min(muhurat_cap).max(HALT_WATCH_CLOSE_SOD);
    }
    if is_muhurat_day {
        return muhurat_cap;
    }
    HALT_WATCH_CLOSE_SOD
}

/// Pure core of [`command_from`] taking explicit Muhurat session info so unit
/// tests can verify ordinary and Muhurat evening sessions without mutating
/// the global calendar.
// TEST-EXEMPT: tested by test_wave42_coverage_semaphore_and_market_halt_muhurat
pub(crate) fn command_from_with_muhurat(
    req: &MarketHaltRequest,
    now: i64,
    muhurat_window: Option<(u32, u32)>,
    is_muhurat_day: bool,
) -> Result<HaltCommand, &'static str> {
    let resume_at = match &req.resume_at {
        None => None,
        Some(_) if req.action != "halt" => {
            return Err("resume_at goes only with action halt");
        }
        Some(t) => {
            let sod = parse_hhmm(t).ok_or("resume_at must be HH:MM, IST")?;
            let close_sod = session_close_sod(muhurat_window, is_muhurat_day);
            if sod <= now.rem_euclid(SECS_PER_DAY) || sod >= close_sod {
                return Err(if close_sod == HALT_WATCH_CLOSE_SOD {
                    "resume_at must be later than now and before 15:30 IST"
                } else {
                    "resume_at must be later than now and before Muhurat session close IST"
                });
            }
            Some(now.div_euclid(SECS_PER_DAY) * SECS_PER_DAY + sod)
        }
    };
    match req.action.as_str() {
        "halt" => Ok(HaltCommand::Halt { resume_at }),
        "close" => Ok(HaltCommand::CloseForDay),
        "clear" => Ok(HaltCommand::Clear),
        _ => Err("action must be halt, close or clear"),
    }
}

/// Reads the request as a command.
///
/// # Errors
/// What is wrong with it, in words.
pub fn command_from(req: &MarketHaltRequest, now: i64) -> Result<HaltCommand, &'static str> {
    let date = chrono::DateTime::from_timestamp(now, 0).map(|dt| dt.date_naive());
    let sod_u32 = u32::try_from(now.rem_euclid(SECS_PER_DAY)).unwrap_or(0);
    let muhurat_window = date.and_then(|d| {
        tickvault_common::market_hours::installed_special_window_in_force(d, sod_u32)
            .or_else(|| tickvault_common::market_hours::installed_muhurat_session_secs(d))
    });
    let is_muhurat_day = date.is_some_and(|d| {
        tickvault_common::market_hours::installed_calendar_says_muhurat(d) == Some(true)
    });
    command_from_with_muhurat(req, now, muhurat_window, is_muhurat_day)
}

fn answer(switch: &HaltSwitch, req: &MarketHaltRequest, now: i64) -> (StatusCode, &'static str) {
    match command_from(req, now) {
        Err(why) => (StatusCode::BAD_REQUEST, why),
        Ok(c) if switch.leave_command(c, now) => (
            StatusCode::ACCEPTED,
            "taken; the state changes within a second",
        ),
        Ok(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            "the market halt look-out is not running ([market_halt] enabled)",
        ),
    }
}

/// `GET /api/market-halt`.
pub async fn get_market_halt() -> Response {
    (
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        Json(view_at(&SWITCH, now_ist_secs())),
    )
        .into_response()
}

/// `POST /api/market-halt`.
pub async fn set_market_halt(Json(req): Json<MarketHaltRequest>) -> Response {
    let (code, message) = answer(&SWITCH, &req, now_ist_secs());
    (
        code,
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        Json(serde_json::json!({ "message": message })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tickvault_common::market_halt::{HaltDay, HaltState, HaltWindow};

    const DAY: i64 = 20_000;
    const NOW: i64 = DAY * SECS_PER_DAY + 40_000;

    fn req(action: &str, resume_at: Option<&str>) -> MarketHaltRequest {
        MarketHaltRequest {
            action: action.to_owned(),
            resume_at: resume_at.map(str::to_owned),
        }
    }

    #[test]
    fn test_command_from_reads_the_three_actions_and_refuses_the_rest() {
        assert_eq!(
            command_from(&req("halt", None), NOW),
            Ok(HaltCommand::Halt { resume_at: None })
        );
        assert_eq!(
            command_from(&req("halt", Some("14:15")), NOW),
            Ok(HaltCommand::Halt {
                resume_at: Some(DAY * SECS_PER_DAY + 51_300)
            })
        );
        assert_eq!(
            command_from(&req("close", None), NOW),
            Ok(HaltCommand::CloseForDay)
        );
        assert_eq!(
            command_from(&req("clear", None), NOW),
            Ok(HaltCommand::Clear)
        );
        for bad in [
            req("stop", None),
            req("", None),
            req("clear", Some("14:15")),
            req("halt", Some("2pm")),
            req("halt", Some("09:20")),
            req("halt", Some("15:30")),
        ] {
            assert!(command_from(&bad, NOW).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn test_answer_needs_a_running_look_out() {
        let s = HaltSwitch::new();
        let (code, _) = answer(&s, &req("clear", None), NOW);
        assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE);
        s.publish(&HaltDay::new(DAY), NOW);
        let (code, _) = answer(&s, &req("clear", None), NOW);
        assert_eq!(code, StatusCode::ACCEPTED);
        assert_eq!(s.take_command(), Some(HaltCommand::Clear));
        let (code, _) = answer(&s, &req("nope", None), NOW);
        assert_eq!(code, StatusCode::BAD_REQUEST);
    }

    #[test]
    fn test_view_at_shows_the_halt() {
        let s = HaltSwitch::new();
        let v = view_at(&s, NOW);
        assert!(!v.watching);
        assert_eq!((v.state, v.entries_refused), ("unknown", false));
        s.set_effects(true, true);
        s.publish(
            &HaltDay {
                state: HaltState::Halted,
                windows: vec![HaltWindow {
                    from: NOW - 60,
                    to: None,
                }],
                trading_from: Some(NOW + 3_600),
                ..HaltDay::new(DAY)
            },
            NOW,
        );
        let v = view_at(&s, NOW);
        assert_eq!(v.state, "halted");
        assert!(v.watching && v.entries_refused && v.silence_checks_paused);
        assert_eq!(v.trading_from.as_deref(), Some("12:06:40"));
        assert_eq!(
            v.halts_today,
            vec![HaltStretch {
                from: "11:05:40".to_owned(),
                to: None
            }]
        );
    }

    #[tokio::test]
    async fn test_get_market_halt_and_set_market_halt_with_no_look_out() {
        let get_resp = get_market_halt().await;
        assert_eq!(get_resp.status(), StatusCode::OK);
        assert_eq!(
            get_resp
                .headers()
                .get(axum::http::header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        let body = axum::body::to_bytes(get_resp.into_body(), 64 * 1024)
            .await
            .expect("body");
        let parsed: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(parsed["watching"], serde_json::json!(false));

        let r = set_market_halt(Json(req("close", None))).await;
        assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            r.headers()
                .get(axum::http::header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
    }
}
