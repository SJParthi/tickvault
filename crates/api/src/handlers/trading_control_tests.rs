//! Tests of the owner's trading buttons on the API.

use super::*;
use std::sync::mpsc;

/// A private state, switched on, with its file in a fresh folder.
fn control(tag: &str) -> (&'static OwnerControl, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("tv-owner-api-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let c: &'static OwnerControl = Box::leak(Box::new(OwnerControl::new()));
    c.load(&dir.join("s.json"), now_ist_nanos());
    (c, dir)
}

/// Stands in for the order engine: reports the newest press, ten times a
/// second.
fn engine(c: &'static OwnerControl, halt: RuntimeHalt, open: u32) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            c.note_runtime(RuntimeReport {
                at_ist_ns: now_ist_nanos(),
                seq: c.seq(),
                halt,
                loss_limit_broken: false,
                open_positions: open,
            });
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
}

fn req(id: &str, seq: u64) -> TradingControlRequest {
    TradingControlRequest {
        request_id: id.to_owned(),
        seq,
        recipe: "toy".to_owned(),
        confirm: RESUME_WORD.to_owned(),
    }
}

async fn press(
    c: &'static OwnerControl,
    op: &str,
    r: TradingControlRequest,
) -> (StatusCode, Value, Option<OwnerActionNote>) {
    let (tx, rx) = mpsc::channel();
    let (code, body) = answer(c, op, r, move |n| {
        let _ = tx.send(n);
    })
    .await;
    (code, body, rx.try_recv().ok())
}

#[tokio::test]
async fn test_trading_control_stop_then_resume_round_trip() {
    let (c, dir) = control("round");
    let engine = engine(c, RuntimeHalt::Owner, 2);
    let (code, body, row) = press(c, "stop", req("a", 0)).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(
        (&body["ok"], &body["confirmed"]),
        (&json!(true), &json!(true))
    );
    assert!(c.is_stopped());
    assert!(row.is_some_and(|n| n.ok && n.request_id == "a"));
    let seq = body["status"]["seq"].as_u64().unwrap_or_default();

    // The word must be typed, and the page must have seen this very state.
    let mut unsure = req("b", seq);
    unsure.confirm = "resume".to_owned();
    let (code, body, _) = press(c, "resume", unsure).await;
    assert_eq!(
        (code, &body["ok"]),
        (StatusCode::BAD_REQUEST, &json!(false))
    );
    let (code, _, row) = press(c, "resume", req("c", seq + 9)).await;
    assert_eq!(code, StatusCode::CONFLICT);
    assert!(row.is_some_and(|n| !n.ok), "a refused press leaves a row");
    assert!(c.is_stopped());

    let (code, body, _) = press(c, "resume", req("d", seq)).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert!(!c.is_stopped());
    engine.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

/// With no order engine the stop still holds, and nothing is called
/// confirmed; a resume is refused.
#[tokio::test]
async fn test_trading_control_a_silent_engine_is_never_confirmed() {
    let (c, dir) = control("silent");
    let (code, body, _) = press(c, "stop", req("a", 0)).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body["confirmed"], json!(false));
    assert!(
        body["message"]
            .as_str()
            .is_some_and(|m| m.contains("NOT confirmed"))
    );
    assert!(
        body["status"]["text"]
            .as_str()
            .is_some_and(|m| m.contains("UNKNOWN"))
    );
    assert!(c.is_stopped());
    let seq = c.seq();
    let (code, _, _) = press(c, "resume", req("b", seq)).await;
    assert_eq!(code, StatusCode::CONFLICT);
    assert!(c.is_stopped());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn test_trading_control_switched_off_bad_action_and_bad_id_change_nothing() {
    let off: &'static OwnerControl = Box::leak(Box::new(OwnerControl::new()));
    let (code, body, _) = press(off, "stop", req("a", 0)).await;
    assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(!off.is_stopped());
    let (code, body, _) = press(off, "status", req("", 0)).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body["message"], json!(Refusal::SwitchedOff.plain()));

    let (c, dir) = control("bad");
    let (code, _, row) = press(c, "sell-everything", req("a", 0)).await;
    assert_eq!((code, row), (StatusCode::BAD_REQUEST, None));
    let (code, _, row) = press(c, "pause", req("a b; c", 0)).await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
    assert!(row.is_some_and(|n| n.request_id == "invalid"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// A bad id and a bad name in one press: neither raw text reaches the audit
/// row. And a paused name nobody runs is told, not called done.
#[tokio::test]
async fn test_trading_control_raw_text_is_not_stored_and_a_mistyped_name_is_told() {
    let (c, dir) = control("raw");
    let engine = engine(c, RuntimeHalt::None, 0);
    let mut bad = req("a b", 0);
    bad.recipe = "x\ny'; drop".to_owned();
    let (code, _, row) = press(c, "pause", bad).await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
    assert!(row.is_some_and(|n| n.request_id == "invalid"
        && n.detail.contains("scope=invalid")
        && !n.detail.contains("drop")));
    c.register_strategy("toy");
    let told = |b: &Value| {
        b["message"]
            .as_str()
            .is_some_and(|m| m.contains("check the spelling"))
    };
    let (_, body, _) = press(c, "pause", req("b", 0)).await;
    assert!(!told(&body), "{body}");
    let mut typo = req("c", 0);
    typo.recipe = "tyo".to_owned();
    let (_, body, _) = press(c, "pause", typo).await;
    assert!(told(&body), "{body}");
    engine.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

/// "May go out" is said only when neither the button nor the order engine
/// holds new trades back.
#[test]
fn test_status_text_never_says_allowed_while_halted_or_silent() {
    let now = 1_000 * NANOS_PER_SEC;
    let snap = Snapshot {
        enabled: true,
        ready: true,
        saved: true,
        doc: tickvault_common::owner_control::ControlDoc::default(),
    };
    let engine = |halt| {
        Some(RuntimeReport {
            at_ist_ns: now,
            seq: 1,
            halt,
            loss_limit_broken: false,
            open_positions: 0,
        })
    };
    assert!(status_text(&snap, engine(RuntimeHalt::None), now).contains("may go out"));
    for r in [engine(RuntimeHalt::Other), engine(RuntimeHalt::Owner), None] {
        let text = status_text(&snap, r, now);
        assert!(!text.contains("may go out"), "{text}");
    }
}

/// A start that was stopped says the true reason.
#[test]
fn test_status_text_names_why_it_started_stopped() {
    let said = |cause: &str| {
        let doc = tickvault_common::owner_control::ControlDoc {
            stop: Some(tickvault_common::owner_control::StopRecord {
                since_ist_ns: 1,
                cause: cause.to_owned(),
                untold_seq: None,
            }),
            ..Default::default()
        };
        let snap = Snapshot {
            enabled: true,
            ready: true,
            saved: true,
            doc,
        };
        status_text(&snap, None, 2)
    };
    assert!(!said("owner").contains("started stopped"));
    assert!(said("state_file_unreadable").contains("could not be trusted"));
    let many = said("too_many_paused_strategies");
    assert!(
        many.contains("more strategies are paused") && !many.contains("trusted"),
        "{many}"
    );
}

#[test]
fn test_close_text_says_closed_only_when_flat() {
    let at = 1_000 * NANOS_PER_SEC;
    let mut c = CloseRecord {
        requested_ist_ns: at,
        open_at_request: Some(5),
        outcome: None,
        finished_ist_ns: None,
    };
    let engine = |open| {
        Some(RuntimeReport {
            at_ist_ns: at,
            seq: 1,
            halt: RuntimeHalt::Owner,
            loss_limit_broken: false,
            open_positions: open,
        })
    };
    assert!(close_text(&c, None, at).contains("UNKNOWN"));
    assert!(close_text(&c, engine(2), at).contains("closed 3 of 5"));
    // Even with nothing open: not done until the engine ended it.
    assert!(!close_text(&c, engine(0), at).contains("DONE"));
    let late = at + 61 * NANOS_PER_SEC;
    assert!(close_text(&c, engine(2), late).contains("STILL OPEN after 60 seconds"));
    assert!(!close_text(&c, engine(0), late).contains("STILL OPEN"));
    // More open than at the press, or unknown then: no "closed X of Y".
    assert!(close_text(&c, engine(6), at).contains("6 still open"));
    c.open_at_request = None;
    assert!(close_text(&c, engine(2), at).contains("2 still open"));
    c.outcome = Some(CloseOutcome::ClearedByDailyReset);
    assert!(close_text(&c, engine(0), at).contains("NOT finished"));
    c.outcome = Some(CloseOutcome::Flat);
    assert!(close_text(&c, engine(0), at).contains("DONE"));
    // Positions a restart brought back: never "none open".
    c.finished_ist_ns = Some(at);
    let again = close_text(&c, engine(2), at);
    assert!(
        again.contains("2 practice position(s) are open now") && !again.contains("DONE"),
        "{again}"
    );
    // The engine's last report before the close ended says nothing about now.
    c.finished_ist_ns = Some(at + 1);
    assert!(close_text(&c, engine(2), at).contains("DONE"));
}

/// Every caveat is said beside the state it belongs to.
#[test]
fn test_status_text_adds_halt_loss_pauses_and_an_unsaved_state() {
    use tickvault_common::owner_control::{ControlDoc, PauseRecord, StopRecord};
    let now = 1_000 * NANOS_PER_SEC;
    let snap = Snapshot {
        enabled: true,
        ready: true,
        saved: false,
        doc: ControlDoc {
            stop: Some(StopRecord {
                since_ist_ns: 1,
                cause: "owner".to_owned(),
                untold_seq: None,
            }),
            close: Some(CloseRecord {
                requested_ist_ns: now,
                open_at_request: Some(1),
                outcome: None,
                finished_ist_ns: None,
            }),
            paused: ["toy", "other"]
                .map(|recipe| PauseRecord {
                    recipe: recipe.to_owned(),
                    since_ist_ns: 1,
                })
                .to_vec(),
            ..Default::default()
        },
    };
    let text = status_text(
        &snap,
        Some(RuntimeReport {
            at_ist_ns: now,
            seq: 1,
            halt: RuntimeHalt::Other,
            loss_limit_broken: true,
            open_positions: 1,
        }),
        now,
    );
    for want in [
        "STOPPED",
        "also halted for a safety reason",
        "loss is over the limit",
        "Paused: toy, other.",
        "closed 0 of 1",
        "NOT SAVED yet",
    ] {
        assert!(text.contains(want), "{want}: {text}");
    }
}

/// Each press has its own words, and nothing doubtful is left out.
#[test]
fn test_done_text_has_words_for_every_press_and_every_doubt() {
    let toy = || "toy".to_owned();
    let sure = Applied {
        repeated: false,
        seq: 1,
        saved: true,
        close_dropped: false,
    };
    for (action, want) in [
        (
            Action::Stop,
            "Stop recorded: new practice trades are refused",
        ),
        (
            Action::CloseAll,
            "closing every practice position has started",
        ),
        (
            Action::Resume { seq: 1 },
            "Resumed: new practice trades are allowed",
        ),
        (Action::Pause { recipe: toy() }, "toy is paused"),
        (
            Action::Unpause {
                recipe: toy(),
                seq: 1,
            },
            "toy is running again",
        ),
    ] {
        let text = done_text(&action, &sure, true, true);
        assert!(text.contains(want), "{text}");
        assert!(!text.contains("NOT"), "{text}");
    }
    let doubtful = Applied {
        repeated: true,
        seq: 1,
        saved: false,
        close_dropped: true,
    };
    let text = done_text(&Action::Resume { seq: 1 }, &doubtful, false, true);
    assert!(text.starts_with("Already done. "), "{text}");
    for want in [
        "had NOT finished and is now cancelled",
        "has NOT confirmed it yet",
        "NOT SAVED yet",
    ] {
        assert!(text.contains(want), "{want}: {text}");
    }
}

/// Close everything answers with where the close stands, and a paused
/// strategy comes back only by its own press.
#[tokio::test]
async fn test_trading_control_close_all_and_unpause_answer_with_the_state() {
    let (c, dir) = control("close");
    let engine = engine(c, RuntimeHalt::Owner, 2);
    c.register_strategy("toy");
    let (code, body, row) = press(c, "pause", req("a", 0)).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert!(row.is_some_and(|n| n.ok && n.detail.contains("scope=toy")));
    let (code, body, _) = press(c, "unpause", req("b", c.seq())).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert!(
        body["message"]
            .as_str()
            .is_some_and(|m| m.contains("toy is running again")),
        "{body}"
    );
    let (code, body, _) = press(c, "close-all", req("c", 0)).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert!(
        body["message"]
            .as_str()
            .is_some_and(|m| m.contains("has started") && m.contains("Close everything:")),
        "{body}"
    );
    engine.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

/// The route itself: switched off as shipped, it changes nothing and says so.
#[tokio::test]
async fn test_trading_control_route_is_switched_off_as_shipped() {
    let state = crate::handlers::fno_stocks::tests::mock_state(1);
    let (code, Json(body)) =
        trading_control(State(state), Path("stop".to_owned()), Json(req("a", 0))).await;
    assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["message"], json!(Refusal::SwitchedOff.plain()));
    assert!(!OWNER.is_stopped());
}
