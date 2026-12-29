//! Wave 50 unit tests for `token_manager::validate_dhan_token_response` error
//! branches, extracted to a sibling file so `token_manager.rs` stays below the
//! 10,000-line source-size ceiling.

use super::{DhanGenerateTokenResponse, validate_dhan_token_response};

fn encode_b64url(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let mut i = 0;
    while i < input.len() {
        let b0 = input[i];
        let b1 = if i + 1 < input.len() { input[i + 1] } else { 0 };
        let b2 = if i + 2 < input.len() { input[i + 2] } else { 0 };
        let n = (u32::from(b0) << 16) | (u32::from(b1) << 8) | u32::from(b2);
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        if i + 1 < input.len() {
            out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
        }
        if i + 2 < input.len() {
            out.push(TABLE[(n & 0x3F) as usize] as char);
        }
        i += 3;
    }
    out
}

fn make_resp(client_id: &str, token: String) -> DhanGenerateTokenResponse {
    DhanGenerateTokenResponse {
        dhan_client_id: client_id.to_string(),
        access_token: token,
        expiry_time: serde_json::json!(""),
    }
}

#[test]
fn test_wave50_validate_dhan_token_response_error_branches() {
    let ist = tickvault_common::trading_calendar::ist_offset();
    let now_secs: i64 = 1_760_000_000;
    let now_ist = chrono::DateTime::from_timestamp(now_secs, 0)
        .expect("valid fixed timestamp")
        .with_timezone(&ist);
    let valid_exp = now_secs + 3_600;
    let valid_hdr = encode_b64url(br#"{"alg":"HS256","typ":"JWT"}"#);
    let valid_payload =
        encode_b64url(format!(r#"{{"exp":{valid_exp},"dhanClientId":"1106656882"}}"#).as_bytes());

    // 1. Empty / blank accessToken and surrounding whitespace.
    for empty in ["", "   \t\n"] {
        let err = validate_dhan_token_response(
            &make_resp("1106656882", empty.to_string()),
            "1106656882",
            now_ist,
            "generateAccessToken",
        )
        .expect_err("empty accessToken must be rejected");
        assert!(err.contains("empty accessToken"), "{err}");
    }
    let padded = format!(" {valid_hdr}.{valid_payload}.sig");
    let err = validate_dhan_token_response(
        &make_resp("1106656882", padded),
        "1106656882",
        now_ist,
        "generateAccessToken",
    )
    .expect_err("padded accessToken must be rejected");
    assert!(err.contains("surrounding whitespace"), "{err}");

    // 2. Empty expected client ID or response dhanClientId mismatch.
    let valid_jwt = format!("{valid_hdr}.{valid_payload}.sig");
    let err = validate_dhan_token_response(
        &make_resp("1106656882", valid_jwt.clone()),
        "   ",
        now_ist,
        "generateAccessToken",
    )
    .expect_err("blank expected_client_id must be rejected");
    assert!(
        err.contains("dhanClientId does not match configured credentials"),
        "{err}"
    );
    let err = validate_dhan_token_response(
        &make_resp("9999999999", valid_jwt.clone()),
        "1106656882",
        now_ist,
        "RenewToken",
    )
    .expect_err("mismatched response dhanClientId must be rejected");
    assert!(
        err.contains("dhanClientId does not match configured credentials"),
        "{err}"
    );

    // 3. Malformed compact JWT shape.
    for bad_shape in ["not-a-jwt", "only.two", "a.b.c.d", "a..c", "a+.b.c"] {
        let err = validate_dhan_token_response(
            &make_resp("1106656882", bad_shape.to_string()),
            "1106656882",
            now_ist,
            "generateAccessToken",
        )
        .expect_err("malformed JWT shape must be rejected");
        assert!(
            err.contains("malformed JWT accessToken"),
            "{bad_shape}: {err}"
        );
    }

    // 4. Invalid base64 / invalid JSON / non-object JWT header.
    for bad_hdr in [
        "abcde".to_string(),          // base64url len % 4 == 1
        encode_b64url(b"{not-json"),  // invalid JSON
        encode_b64url(b"[1,2,3]"),    // JSON array, not object
        encode_b64url(b"\"string\""), // JSON string, not object
    ] {
        let jwt = format!("{bad_hdr}.{valid_payload}.sig");
        let err = validate_dhan_token_response(
            &make_resp("1106656882", jwt),
            "1106656882",
            now_ist,
            "generateAccessToken",
        )
        .expect_err("invalid JWT header must be rejected");
        assert!(err.contains("invalid header"), "{bad_hdr}: {err}");
    }

    // 5. Invalid base64 / invalid JSON / non-object JWT payload.
    for bad_payload in [
        "abcde".to_string(),       // base64url len % 4 == 1
        encode_b64url(b"{broken"), // invalid JSON
        encode_b64url(b"[1,2]"),   // JSON array, not object
        encode_b64url(b"42"),      // JSON number, not object
    ] {
        let jwt = format!("{valid_hdr}.{bad_payload}.sig");
        let err = validate_dhan_token_response(
            &make_resp("1106656882", jwt),
            "1106656882",
            now_ist,
            "RenewToken",
        )
        .expect_err("invalid JWT payload must be rejected");
        assert!(err.contains("invalid payload"), "{bad_payload}: {err}");
    }

    // 6. Missing or non-numeric `exp` claim.
    for no_exp in [
        r#"{"dhanClientId":"1106656882"}"#,
        r#"{"exp":"1760003600","dhanClientId":"1106656882"}"#,
        r#"{"exp":null,"dhanClientId":"1106656882"}"#,
    ] {
        let jwt = format!("{valid_hdr}.{}.sig", encode_b64url(no_exp.as_bytes()));
        let err = validate_dhan_token_response(
            &make_resp("1106656882", jwt),
            "1106656882",
            now_ist,
            "generateAccessToken",
        )
        .expect_err("missing/non-numeric exp must be rejected");
        assert!(err.contains("missing numeric exp claim"), "{no_exp}: {err}");
    }

    // 7. Unrepresentable `exp` claim (`i64::MAX` and `i64::MIN`).
    for huge_exp in [i64::MAX, i64::MIN] {
        let payload = format!(r#"{{"exp":{huge_exp},"dhanClientId":"1106656882"}}"#);
        let jwt = format!("{valid_hdr}.{}.sig", encode_b64url(payload.as_bytes()));
        let err = validate_dhan_token_response(
            &make_resp("1106656882", jwt),
            "1106656882",
            now_ist,
            "generateAccessToken",
        )
        .expect_err("unrepresentable exp must be rejected");
        assert!(
            err.contains("unrepresentable exp claim"),
            "{huge_exp}: {err}"
        );
    }

    // 8. `exp` outside `(now, now + 48h]`.
    for bad_exp in [now_secs - 60, now_secs, now_secs + 48 * 3_600 + 1] {
        let payload = format!(r#"{{"exp":{bad_exp},"dhanClientId":"1106656882"}}"#);
        let jwt = format!("{valid_hdr}.{}.sig", encode_b64url(payload.as_bytes()));
        let err = validate_dhan_token_response(
            &make_resp("1106656882", jwt),
            "1106656882",
            now_ist,
            "RenewToken",
        )
        .expect_err("out-of-window exp must be rejected");
        assert!(
            err.contains("exp outside (now, now + 48h]"),
            "{bad_exp}: {err}"
        );
    }

    // 9. Numeric and string `dhanClientId` / `clientId` claim mismatches.
    for (claim_key, payload) in [
        (
            "dhanClientId",
            format!(r#"{{"exp":{valid_exp},"dhanClientId":9999999999}}"#),
        ),
        (
            "clientId",
            format!(r#"{{"exp":{valid_exp},"clientId":8888888888}}"#),
        ),
        (
            "dhanClientId",
            format!(r#"{{"exp":{valid_exp},"dhanClientId":"9999999999"}}"#),
        ),
        (
            "clientId",
            format!(r#"{{"exp":{valid_exp},"clientId":"8888888888"}}"#),
        ),
    ] {
        let jwt = format!("{valid_hdr}.{}.sig", encode_b64url(payload.as_bytes()));
        let err = validate_dhan_token_response(
            &make_resp("1106656882", jwt),
            "1106656882",
            now_ist,
            "generateAccessToken",
        )
        .expect_err("mismatched JWT client ID claim must be rejected");
        assert!(
            err.contains(&format!(
                "JWT {claim_key} claim does not match configured credentials"
            )),
            "{payload}: {err}"
        );
    }

    // 10. Positive boundary controls: exact `(now + 1s)` and `(now + 48h)` + matching numeric/empty/null claims.
    for ok_payload in [
        format!(r#"{{"exp":{},"dhanClientId":1106656882}}"#, now_secs + 1),
        format!(
            r#"{{"exp":{},"clientId":1106656882}}"#,
            now_secs + 48 * 3_600
        ),
        format!(r#"{{"exp":{valid_exp},"dhanClientId":"","clientId":null}}"#),
    ] {
        let jwt = format!("{valid_hdr}.{}.sig", encode_b64url(ok_payload.as_bytes()));
        assert!(
            validate_dhan_token_response(
                &make_resp("1106656882", jwt),
                "1106656882",
                now_ist,
                "generateAccessToken",
            )
            .is_ok(),
            "valid payload must pass: {ok_payload}"
        );
    }
}
