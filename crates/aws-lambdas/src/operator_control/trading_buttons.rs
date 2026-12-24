//! The console's half of the owner's trading buttons (practice trading
//! only): reads a press, and says whether the app accepted it. The app's
//! `POST /api/trading/{op}` decides everything; its answer passes through.

use serde_json::{Value, json};

/// Longest request id or strategy name; the app accepts the same.
const TOKEN_MAX_BYTES: usize = 64;

/// 1 to 64 characters of `A-Z a-z 0-9 . _ -`: safe inside a quoted shell
/// argument and a URL.
fn token<'a>(payload: &'a Value, key: &str) -> Result<&'a str, String> {
    let ok = |s: &&str| {
        (1..=TOKEN_MAX_BYTES).contains(&s.len())
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    };
    payload
        .get(key)
        .and_then(Value::as_str)
        // A phone keyboard adds a space after a typed word.
        .map(str::trim)
        .filter(ok)
        .ok_or_else(|| {
            format!("{key} must be 1 to 64 letters, digits, dots, dashes or underscores")
        })
}

/// The app path (after `/api/`) and JSON body of a press, or why it is not
/// one. Everything in both is charset-checked or a number.
pub(super) fn request(payload: &Value) -> Result<(String, String), String> {
    let op = token(payload, "op")?;
    let one_strategy = matches!(op, "pause" | "unpause");
    let allows_trades = matches!(op, "resume" | "unpause");
    if !(one_strategy || allows_trades || matches!(op, "status" | "stop" | "close-all")) {
        return Err("unknown trading action".to_owned());
    }
    let mut body = json!({"request_id": token(payload, "request_id")?});
    if one_strategy {
        body["recipe"] = json!(token(payload, "recipe")?);
    }
    if allows_trades {
        if payload.get("confirm").and_then(Value::as_str) != Some("RESUME") {
            return Err("type RESUME to allow practice trades again".to_owned());
        }
        body["confirm"] = json!("RESUME");
        body["seq"] = json!(
            payload
                .get("seq")
                .and_then(Value::as_u64)
                .ok_or("seq must be a whole number")?
        );
    }
    Ok((format!("trading/{op}"), body.to_string()))
}

/// Whether the app itself said the press was accepted. No answer, an error
/// status and an answer without `ok: true` are all "no".
pub(super) fn accepted(reply: &Value) -> bool {
    reply.get("app_status").and_then(Value::as_i64) == Some(200)
        && reply
            .pointer("/app_response/ok")
            .and_then(Value::as_bool)
            .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::super::{CONSOLE_HTML, DESTRUCTIVE, app_post_commands, parse_feed_toggle};
    use super::*;

    #[test]
    fn test_request_accepts_each_button_and_refuses_anything_a_shell_could_read() {
        for op in ["status", "stop", "close-all"] {
            let (path, body) = request(&json!({"op": op, "request_id": "a-1"})).unwrap();
            assert_eq!(path, format!("trading/{op}"));
            assert_eq!(body, r#"{"request_id":"a-1"}"#);
        }
        let full = json!({"op": "unpause", "request_id": "a", "recipe": "toy.v2",
                          "seq": 7, "confirm": "RESUME"});
        let (path, body) = request(&full).unwrap();
        assert_eq!(path, "trading/unpause");
        let body: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            (&body["recipe"], &body["seq"]),
            (&json!("toy.v2"), &json!(7))
        );

        let mut spaced = full.clone();
        spaced["recipe"] = json!("toy.v2 ");
        assert_eq!(request(&spaced), request(&full));

        for (key, bad) in [
            ("op", json!("sell")),
            ("op", json!("stop; reboot")),
            ("request_id", json!("a'b")),
            ("request_id", json!("")),
            ("request_id", json!("x".repeat(65))),
            ("recipe", json!("$(reboot)")),
            ("recipe", Value::Null),
            ("seq", json!("7")),
            ("seq", json!(-1)),
            ("confirm", json!("resume")),
        ] {
            let mut p = full.clone();
            p[key] = bad.clone();
            assert!(request(&p).is_err(), "{key}={bad}");
        }
    }

    #[test]
    fn test_accepted_is_never_true_without_the_apps_own_yes() {
        let answer = |status: &str, body: &str| {
            parse_feed_toggle(&format!(
                "FEED_TOGGLE_STATUS={status}\nFEED_TOGGLE_BODY_BEGIN\n{body}\nFEED_TOGGLE_BODY_END\n"
            ))
        };
        assert!(accepted(&answer("200", r#"{"ok":true}"#)));
        assert!(!accepted(&answer("200", "")));
        assert!(!accepted(&answer("200", r#"{"ok":false}"#)));
        assert!(!accepted(&answer("409", r#"{"ok":true}"#)));
        assert!(!accepted(&answer("000", "")));
        assert!(!accepted(&parse_feed_toggle("")));
    }

    #[test]
    fn test_app_post_commands_send_one_keyed_post() {
        let joined = app_post_commands("trading/stop", r#"{"request_id":"a"}"#).join("\n");
        assert!(joined.contains("http://127.0.0.1:3001/api/trading/stop "));
        assert!(joined.contains(r#"-d '{"request_id":"a"}'"#));
        assert!(joined.contains("-K \"$HDR\""));
    }

    /// A stop must work while the market is open, and the page never calls
    /// silence a success.
    #[test]
    fn test_the_stop_button_is_on_the_page_and_never_blocked_in_market_hours() {
        assert!(!DESTRUCTIVE.contains(&"trading-control"));
        for op in ["stop", "close-all", "status", "resume", "pause", "unpause"] {
            assert!(CONSOLE_HTML.contains(&format!("data-op=\"{op}\"")), "{op}");
        }
        assert!(CONSOLE_HTML.contains("call('trading-control',x)"));
        assert!(CONSOLE_HTML.contains("UNKNOWN: no answer from the app"));
        // The answer says when it was read, and a slow Check that an answered
        // STOP overtook never paints "not stopped" over it.
        assert!(CONSOLE_HTML.contains("Press Check.')+' · '+clock(); }"));
        assert!(CONSOLE_HTML.contains("if(s.seq<tradeSeq&&x.seq!==tradeSeq)return;"));
        // A STOP counts once it is confirmed. A reply to an earlier press then
        // paints nothing, even when the STOP's own answer had no status.
        assert!(CONSOLE_HTML.contains("k=/stop|close/.test(op);"));
        assert!(CONSOLE_HTML.contains("const n=stops+=k,r=(await call('trading-control',x))"));
        assert!(CONSOLE_HTML.contains("if(n<stops)return; if(s){"));
        // A phone keyboard adds a space after RESUME. Any other word sends
        // nothing and says so.
        assert!(CONSOLE_HTML.contains(
            "(x.confirm=prompt('Type RESUME')?.trim())!=='RESUME')return x.confirm&&toast('Not resumed: type RESUME');"
        ));
        assert!(CONSOLE_HTML.contains(r#"data-operator-only id="trade""#));
    }
}
