//! The owner's trading buttons — `POST /api/trading/{action}` (practice
//! trading only): `status`, `stop`, `close-all`, `resume`, `pause`,
//! `unpause`. The state and its rules are `tickvault_common::owner_control`.
//!
//! Behind `require_configured_bearer_auth`, so with no key configured the
//! route refuses instead of opening.
//!
//! What the answer promises:
//! - `ok` is true only for a press that is recorded. `confirmed` is true only
//!   when the order engine reported, after the press, that it acted on it.
//! - "closed" is said only when the paper book was read as flat.
//! - No answer in time is a 503 with the word UNKNOWN, never success.
//!
//! Every press that reaches the state, refused ones included, writes one
//! `order_audit` row in the background; an unknown action or a resume without
//! the typed word is only logged. Cold path; at most [`APPLY_WAIT_SECS`] twice
//! (the press, then the state read back) + [`CONFIRM_WAIT_SECS`], inside the
//! console's 8 s limit.

use std::time::Duration;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use serde::Deserialize;
use serde_json::{Value, json};
use tickvault_common::owner_control::{
    Action, Applied, CloseOutcome, CloseRecord, MAX_RECIPE_NAME_BYTES, MAX_REQUEST_ID_BYTES, OWNER,
    OwnerControl, Refusal, RuntimeHalt, RuntimeReport, Snapshot, valid_token,
};
use tickvault_storage::owner_action_audit::{
    OwnerActionNote, owner_action_event, record_owner_action,
};

use super::feeds::now_ist_nanos;
use crate::state::SharedAppState;

/// Longest wait for a press to be recorded (one small file write).
const APPLY_WAIT_SECS: u64 = 2;
/// Longest wait for the order engine to say it acted. It reports once a
/// second.
const CONFIRM_WAIT_SECS: u64 = 3;
const CONFIRM_POLL_MILLIS: u64 = 100;
/// A close-everything still open after this long is said so.
const CLOSE_SLOW_SECS: i64 = 60;
const NANOS_PER_SEC: i64 = 1_000_000_000;
/// The word the owner types to allow trades again.
const RESUME_WORD: &str = "RESUME";

/// `POST /api/trading/{action}` body. Every field may be absent.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct TradingControlRequest {
    /// Made by the page, once per press: the same id twice acts once.
    #[serde(default)]
    pub request_id: String,
    /// The state the owner was looking at (resume, unpause).
    #[serde(default)]
    pub seq: u64,
    /// The strategy (pause, unpause).
    #[serde(default)]
    pub recipe: String,
    /// The typed word (resume, unpause).
    #[serde(default)]
    pub confirm: String,
}

/// What a request asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Asked {
    Status,
    Press(Action),
}

/// Reads the action, or the plain reason it is not one.
fn asked(op: &str, req: &TradingControlRequest) -> Result<Asked, &'static str> {
    let action = match op {
        "status" => return Ok(Asked::Status),
        "stop" => Action::Stop,
        "close-all" => Action::CloseAll,
        "resume" => Action::Resume { seq: req.seq },
        "pause" => Action::Pause {
            recipe: req.recipe.clone(),
        },
        "unpause" => Action::Unpause {
            recipe: req.recipe.clone(),
            seq: req.seq,
        },
        _ => return Err("Unknown trading action."),
    };
    let allows_trades = matches!(action, Action::Resume { .. } | Action::Unpause { .. });
    if allows_trades && req.confirm != RESUME_WORD {
        return Err("Not resumed: type RESUME to allow trades again.");
    }
    Ok(Asked::Press(action))
}

const fn refusal_status(r: Refusal) -> StatusCode {
    match r {
        Refusal::SwitchedOff | Refusal::NotReady => StatusCode::SERVICE_UNAVAILABLE,
        Refusal::BadRequestId | Refusal::BadStrategyName => StatusCode::BAD_REQUEST,
        _ => StatusCode::CONFLICT,
    }
}

/// Where a close-everything stands, in plain words. Never "closed" unless
/// the book was read as flat.
fn close_text(c: &CloseRecord, runtime: Option<RuntimeReport>, now_ist_ns: i64) -> String {
    match c.outcome {
        Some(CloseOutcome::Flat) => {
            // The close stays on the page until a resume. A restart can bring
            // a position back into the book, so the engine's word since then
            // decides what is said about now.
            let open_now = runtime
                .filter(|r| c.finished_ist_ns.is_none_or(|ended| r.at_ist_ns >= ended))
                .map_or(0, |r| r.open_positions);
            if open_now > 0 {
                return format!(
                    "Close everything ended earlier, but {open_now} practice position(s) are \
                     open now. Press Close everything again."
                );
            }
            return "Close everything: DONE. No practice position was left open.".to_owned();
        }
        Some(CloseOutcome::ClearedByDailyReset) => {
            return "Close everything: NOT finished. The daily reset cleared the practice book \
                    first."
                .to_owned();
        }
        None => {}
    }
    let Some(r) = runtime else {
        return "Close everything: UNKNOWN, the order engine is not answering.".to_owned();
    };
    let open = r.open_positions;
    let progress = match c.open_at_request {
        Some(asked) if asked >= open => format!("closed {} of {asked}", asked - open),
        _ => format!("{open} still open"),
    };
    let slow = now_ist_ns.saturating_sub(c.requested_ist_ns) / NANOS_PER_SEC >= CLOSE_SLOW_SECS;
    let tail = if slow && open > 0 {
        " STILL OPEN after 60 seconds."
    } else {
        ""
    };
    format!("Close everything: {progress}.{tail}")
}

/// The whole state in one plain line.
fn status_text(s: &Snapshot, runtime: Option<RuntimeReport>, now_ist_ns: i64) -> String {
    if !s.enabled {
        return Refusal::SwitchedOff.plain().to_owned();
    }
    let stopped = s.doc.stop.is_some();
    let halt = runtime.map(|r| r.halt);
    // "Allowed" is never said while the order engine is halted or silent.
    let mut out = String::from(match (stopped, halt) {
        (true, _) => "STOPPED: no new practice trades.",
        (false, Some(RuntimeHalt::Other)) => {
            "HALTED for a safety reason: no new practice trades. Not by this button."
        }
        (false, Some(RuntimeHalt::Owner)) => {
            "HALTED: the order engine still holds an earlier stop. Press STOP all, then Resume, \
             to clear it."
        }
        (false, Some(RuntimeHalt::None)) => {
            "Not stopped: new practice trades may go out, unless a safety check refuses them."
        }
        (false, None) => "Not stopped by this button.",
    });
    match s.doc.stop.as_ref().map(|stop| stop.cause.as_str()) {
        None | Some("owner") => {}
        Some("too_many_paused_strategies") => out.push_str(
            " It started stopped because more strategies are paused than it can tell apart.",
        ),
        Some(_) => out.push_str(
            " It started stopped because the saved state could not be trusted; pause again any \
             strategy you had paused.",
        ),
    }
    if halt.is_none() {
        out.push_str(" The order engine is not answering: UNKNOWN.");
    }
    if stopped && halt == Some(RuntimeHalt::Other) {
        out.push_str(" Trading is also halted for a safety reason.");
    }
    if runtime.is_some_and(|r| r.loss_limit_broken) {
        out.push_str(" Today's loss is over the limit.");
    }
    if !s.doc.paused.is_empty() {
        let names: Vec<&str> = s.doc.paused.iter().map(|p| p.recipe.as_str()).collect();
        out.push_str(&format!(" Paused: {}.", names.join(", ")));
    }
    if let Some(c) = &s.doc.close {
        out.push(' ');
        out.push_str(&close_text(c, runtime, now_ist_ns));
    }
    if !s.saved {
        out.push_str(" NOT SAVED yet: a restart now could lose it.");
    }
    out
}

/// The status half of an answer. Off the runtime workers: the read may wait
/// for a save.
async fn status_json(control: &'static OwnerControl) -> Option<Value> {
    let read = tokio::task::spawn_blocking(move || control.snapshot());
    let snap = tokio::time::timeout(Duration::from_secs(APPLY_WAIT_SECS), read)
        .await
        .ok()?
        .ok()?;
    let now = now_ist_nanos();
    let runtime = control.runtime(now);
    Some(json!({
        "text": status_text(&snap, runtime, now),
        "enabled": snap.enabled,
        "ready": snap.ready,
        "saved": snap.saved,
        "seq": snap.doc.seq,
        "stop": snap.doc.stop,
        "close": snap.doc.close,
        "paused": snap.doc.paused,
        "engine": runtime.map(|r| json!({
            "seq": r.seq,
            "halt": match r.halt {
                RuntimeHalt::None => "none",
                RuntimeHalt::Owner => "owner",
                RuntimeHalt::Other => "other",
            },
            "loss_limit_broken": r.loss_limit_broken,
            "open_positions": r.open_positions,
        })),
    }))
}

/// Waits until the order engine reports that it acted on press `seq`.
async fn engine_acted(control: &OwnerControl, seq: u64) -> bool {
    let wait = Duration::from_secs(CONFIRM_WAIT_SECS);
    let acted = async {
        while control.runtime(now_ist_nanos()).is_none_or(|r| r.seq < seq) {
            tokio::time::sleep(Duration::from_millis(CONFIRM_POLL_MILLIS)).await;
        }
    };
    tokio::time::timeout(wait, acted).await.is_ok()
}

/// The plain line for a recorded press. `known`: a strategy of the paused
/// name runs in this process.
fn done_text(action: &Action, applied: &Applied, confirmed: bool, known: bool) -> String {
    let mut out: String = match action {
        Action::Stop => "Stop recorded: new practice trades are refused, exits still pass.".into(),
        Action::CloseAll => {
            "Stop recorded, and closing every practice position has started.".into()
        }
        Action::Resume { .. } => {
            "Resumed: new practice trades are allowed. Older signals are ignored.".into()
        }
        Action::Pause { recipe } => {
            format!("{recipe} is paused: no new practice trades from it, exits still pass.")
        }
        Action::Unpause { recipe, .. } => {
            format!("{recipe} is running again. Older signals are ignored.")
        }
    };
    if matches!(action, Action::Pause { .. }) && !known {
        out.push_str(" No strategy of that name is running now: check the spelling.");
    }
    if applied.close_dropped {
        out.push_str(" Close everything had NOT finished and is now cancelled.");
    }
    if applied.repeated {
        out.insert_str(0, "Already done. ");
    }
    if !confirmed {
        out.push_str(" The order engine has NOT confirmed it yet: press Check.");
    }
    if !applied.saved {
        out.push_str(" It is NOT SAVED yet: a restart now could lose it.");
    }
    out
}

/// The audit note of one press.
fn note(
    action: &Action,
    request_id: &str,
    result: &Result<Applied, Refusal>,
    now_ist_ns: i64,
) -> OwnerActionNote {
    let (ok, what) = match result {
        Ok(a) => (
            true,
            format!("seq={} saved={} repeated={}", a.seq, a.saved, a.repeated),
        ),
        Err(r) => (false, format!("{r:?}")),
    };
    // A bad id or name is the caller's raw text: say so, never store it.
    let id_ok = valid_token(request_id, MAX_REQUEST_ID_BYTES);
    let scope = match action.scope() {
        s if valid_token(s, MAX_RECIPE_NAME_BYTES) => s,
        _ => "invalid",
    };
    OwnerActionNote {
        at_ist_nanos: now_ist_ns,
        event: owner_action_event(action),
        request_id: if id_ok { request_id } else { "invalid" }.to_owned(),
        ok,
        detail: format!("source=api scope={scope} {what}"),
    }
}

fn refused(code: StatusCode, action: &str, message: &str) -> (StatusCode, Value) {
    (
        code,
        json!({"ok": false, "action": action, "confirmed": false, "message": message}),
    )
}

/// The answer to one request, and the audit note through `audit`.
async fn answer(
    control: &'static OwnerControl,
    op: &str,
    req: TradingControlRequest,
    audit: impl FnOnce(OwnerActionNote) + Send + 'static,
) -> (StatusCode, Value) {
    let action = match asked(op, &req) {
        Ok(Asked::Press(a)) => a,
        Ok(Asked::Status) => {
            return match status_json(control).await {
                Some(s) => (
                    StatusCode::OK,
                    json!({"ok": true, "action": "status", "confirmed": true,
                           "message": s["text"], "status": s}),
                ),
                None => refused(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "status",
                    "UNKNOWN: the app did not answer in time.",
                ),
            };
        }
        Err(why) => {
            tracing::warn!(why, "trading button: not carried out");
            return refused(StatusCode::BAD_REQUEST, "invalid", why);
        }
    };
    let name = action.as_str();
    let pressed = action.clone();
    let work = tokio::task::spawn_blocking(move || {
        let now = now_ist_nanos();
        let result = control.apply(&pressed, &req.request_id, now);
        // Here, so a press that outlives this request still leaves its row.
        // Switched off, a press can do nothing and leaves none.
        if result != Err(Refusal::SwitchedOff) {
            audit(note(&pressed, &req.request_id, &result, now));
        }
        result
    });
    let result = match tokio::time::timeout(Duration::from_secs(APPLY_WAIT_SECS), work).await {
        Ok(Ok(r)) => r,
        _ => {
            let stopped = control.is_stopped();
            let message = if stopped {
                "UNKNOWN: new practice trades are refused now, but the press is not saved yet. \
                 Press Check."
            } else {
                "UNKNOWN: the app did not finish in time. Press Check."
            };
            return refused(StatusCode::SERVICE_UNAVAILABLE, name, message);
        }
    };
    let applied = match result {
        Ok(a) => a,
        Err(r) => {
            let (code, mut body) = refused(refusal_status(r), name, r.plain());
            body["status"] = json!(status_json(control).await);
            return (code, body);
        }
    };
    let confirmed = engine_acted(control, applied.seq).await;
    let known = control.is_running(action.scope());
    let mut message = done_text(&action, &applied, confirmed, known);
    let status = status_json(control).await;
    if action == Action::CloseAll
        && let Some(text) = status.as_ref().and_then(|s| s["text"].as_str())
    {
        message = format!("{message} {text}");
    }
    (
        StatusCode::OK,
        json!({"ok": true, "action": name, "confirmed": confirmed, "message": message,
               "status": status}),
    )
}

/// `POST /api/trading/{action}` — see the module doc.
// WIRING-EXEMPT: wired in crates/api/src/lib.rs as `post(handlers::trading_control::trading_control)`; an axum handler is passed by reference, which the `name(` matcher cannot see.
pub async fn trading_control(
    State(state): State<SharedAppState>,
    Path(op): Path<String>,
    Json(req): Json<TradingControlRequest>,
) -> (StatusCode, Json<Value>) {
    let questdb = state.questdb_config().clone();
    let runtime = tokio::runtime::Handle::current();
    let audit = move |note: OwnerActionNote| {
        let _row = runtime.spawn(async move { record_owner_action(&questdb, note).await });
    };
    let (code, body) = answer(&OWNER, &op, req, audit).await;
    (code, Json(body))
}

#[cfg(test)]
#[path = "trading_control_tests.rs"]
mod tests;
