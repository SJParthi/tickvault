//! QuestDB console FRONT Lambda (B4) — auth + read-only gate, NON-VPC.
//!
//! 1:1 port of `deploy/aws/lambda/questdb-console-front/handler.py`
//! (rust-only phase 2b-3, 2026-07-18). The legacy runtime is the ORACLE — every test
//! vector below is derived by running the legacy runtime on the original handler
//! (`scratchpad/w3-oracle.json`, derived 2026-07-18), never invented.
//!
//! Browser → API-Gateway v2 ($default, payload v2) → THIS Lambda →
//! (lambda:Invoke) → the VPC-attached back Lambda (qdb-console-proxy) →
//! `http://<box>:9000`.
//!
//! WHY TWO LAMBDAS: a VPC Lambda in this VPC has NO internet/AWS-API path
//! (single public subnet, no NAT, no VPC endpoints), so it cannot read the
//! SSM device-key secret at runtime. THIS front Lambda stays outside the VPC
//! and handles ALL secret work (runtime SSM read, 60s cache, fail-closed,
//! never in env vars / TF state); the VPC back Lambda is a dumb, secret-free
//! HTTP relay.
//!
//! AUTH (stateless, HMAC over the SSM control secret, constant-time
//! compares):
//! * One-click link token (≤90s): minted by the operator portal's
//!   `qdb_console_url` action as `<exp>.<hexhmac(secret, "qdblink|<exp>")>`,
//!   consumed via `GET /open?tok=...` → 302 / + session cookie. The MINT
//!   side lives in operator-control (wave 4) — the wire contract here MUST
//!   byte-match it (oracle-pinned vectors below).
//! * Session cookie `qdb_sess = <exp>.<hexhmac(secret, "qdbsess|<exp>")>`
//!   (HttpOnly; Secure; SameSite=Lax; 12h).
//! * Fallback login page: paste the device key → POST /login →
//!   constant-time compare vs the SSM secret → cookie.
//! * `Authorization: Bearer <secret>` accepted directly on any request.
//!
//! The read-only SQL gate, the traversal reject, and the path classifier are
//! the SAME functions the back uses (`crate::qdb_console_proxy`) — the
//! Legacy sources carried two VERBATIM copies with a byte-parity test; the
//! Rust port makes that parity STRUCTURAL (one shared implementation), and
//! the ported parity tests pin the shared behavior against the
//! operator-control oracle verdicts.
//!
//! Never logs secrets, tokens, or cookie values (a session appears only as a
//! short one-way digest). Structured JSON log per request (tracing →
//! CloudWatch, replacing the legacy `print`).

use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde_json::{Map, Value, json};
use tracing::{info, warn};

use crate::operator_control::{
    AUTH_FAILURE_LIMIT, AUTH_FAILURE_MAX_SOURCES, AUTH_FAILURE_WINDOW_SECS, AuthFailureGuard,
    AuthFailureRecord, AuthGate, source_ip,
};
use crate::qdb_console_proxy::{self as back_gate, PathKind, bad_path, classify_path, is_safe_sql};

// ------------------------------------------------------------------ consts

/// Deployed-bytes proof marker — MUST equal the back's marker (the legacy
/// BuildMarker test asserted the same value in both handler sources; the
/// Rust test pins equality against `qdb_console_proxy::QDB_CONSOLE_BUILD`).
pub const QDB_CONSOLE_BUILD: &str = "b4-qdb-console-2026-07-06-r3";

/// Session cookie lifetime — legacy `12 * 3600`.
pub const SESSION_TTL_SECS: i128 = 12 * 3600;

/// One-click link token lifetime. The front only VERIFIES link tokens (the
/// portal mints them); the const is kept for wire-contract documentation
/// parity with the legacy source.
pub const LINK_TOKEN_TTL_SECS: i128 = 90;

/// Shared row cap (legacy `_SQL_MAX_ROWS`).
pub const SQL_MAX_ROWS: u64 = 1000;

pub use crate::qdb_console_proxy::{MAX_BODY_BYTES, MAX_SQL_LEN};

/// Query params forwarded on /exec + /exp (the console sends these; anything
/// else is dropped — deny-by-default).
pub const PASSTHROUGH_PARAMS: [&str; 7] = [
    "limit", "count", "nm", "timings", "explain", "src", "version",
];

/// Query params forwarded on STATIC / /chk / console paths. The raw
/// rawQueryString is NEVER forwarded on these paths (a `?query=drop...` on a
/// static path must not reach QuestDB) — only this whitelist passes.
pub const STATIC_ALLOWED_PARAMS: [&str; 6] = ["f", "j", "v", "version", "nm", "src"];

/// Legacy `_OFFLINE_MSG` — byte-exact (en dash + em dash included).
pub const OFFLINE_MSG: &str = "tickvault box is offline (auto-stopped outside 08:30–16:30 IST) — \
                               try during market hours";

/// Shown when the relay itself failed (throttled, crashed, timed out or
/// misconfigured), which says nothing about the box. Until 2026-12-24 this
/// read as [`OFFLINE_MSG`], even at 11:00 with the box running.
pub const RELAY_FAILED_MSG: &str = "the console's own relay failed — this says nothing about the \
                                    tickvault box — try again in a minute";

/// Shown when the device key could not be read, so no key was compared. Until
/// 2026-12-24 a correct key then read as "wrong key".
pub const KEY_STORE_MSG: &str =
    "cannot read the key store right now, so your key was not checked — try again in a minute";

// -------------------------------------------------------- legacy semantics

/// Legacy truthiness for JSON-decoded values (`or` chains, `if v:`).
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_none_or(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Legacy `str(v)` for JSON-decoded scalars. Deliberate documented
/// deviation for composites: the legacy runtime rendered dict/list via repr (single
/// quotes); here they render as their JSON text — no test or wire consumer
/// touches that arm (API-GW v2 query/header values are strings).
fn legacy_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Null => "None".to_string(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

/// Legacy `int(str)` — strips (unicode) whitespace, one optional sign,
/// ascii digits with single underscores BETWEEN digits. Deviations, both
/// fail-closed and documented: unicode digits are rejected (the legacy runtime accepted
/// them), and integers beyond i128 fail (the legacy runtime was arbitrary-precision) —
/// every caller maps `None` onto the legacy `ValueError` path.
fn legacy_int(s: &str) -> Option<i128> {
    let t = s.trim();
    let (neg, digits) = match t.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, t.strip_prefix('+').unwrap_or(t)),
    };
    if digits.is_empty() {
        return None;
    }
    let mut last_was_digit = false;
    for c in digits.chars() {
        if c.is_ascii_digit() {
            last_was_digit = true;
        } else if c == '_' {
            if !last_was_digit {
                return None;
            }
            last_was_digit = false;
        } else {
            return None;
        }
    }
    if !last_was_digit {
        return None; // trailing underscore
    }
    let cleaned: String = digits.chars().filter(|c| *c != '_').collect();
    let n: i128 = cleaned.parse().ok()?;
    Some(if neg { -n } else { n })
}

/// Legacy `urllib.parse.quote_plus` — percent-encode everything outside
/// `[A-Za-z0-9_.\-~]`, space → `+`, non-ASCII via UTF-8 %XX (uppercase hex).
fn legacy_quote_plus(s: &str) -> String {
    use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
    // NON_ALPHANUMERIC minus the legacy-safe chars, minus space (handled
    // by the literal `+` substitution below).
    const QUOTE_PLUS: &AsciiSet = &NON_ALPHANUMERIC
        .remove(b'_')
        .remove(b'.')
        .remove(b'-')
        .remove(b'~')
        .remove(b' ');
    utf8_percent_encode(s, QUOTE_PLUS)
        .to_string()
        .replace(' ', "+")
}

/// Legacy `urllib.parse.urlencode(dict)` — `k=v` pairs joined with `&`,
/// quote_plus on both sides, INSERTION order preserved (the callers build
/// their pair lists in the exact legacy dict-insertion order).
fn legacy_urlencode(pairs: &[(String, String)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", legacy_quote_plus(k), legacy_quote_plus(v)))
        .collect::<Vec<_>>()
        .join("&")
}

// ------------------------------------------------------- read-only SQL gate
// The gate itself (`is_safe_sql`, the banned/prefix/func constants) is the
// SHARED back implementation — see the module doc. Only the row-cap helpers
// live here (the back never caps; the front does, legacy parity).

/// Trailing-`LIMIT` clause match — legacy
/// `re.search(r"(?i)\blimit\s+(-?\d+)(\s*,\s*-?\d+)?\s*$", q)`.
/// Returns `(byte_start_of_limit, lo_digits, hi_digits_opt)`.
fn parse_trailing_limit(q: &str) -> Option<(usize, String, Option<String>)> {
    let chars: Vec<(usize, char)> = q.char_indices().collect();
    'outer: for (pos, &(byte_at, c)) in chars.iter().enumerate() {
        // Case-insensitive ascii "limit" window.
        if !c.eq_ignore_ascii_case(&'l') || pos + 5 > chars.len() {
            continue;
        }
        let word: String = chars[pos..pos + 5].iter().map(|&(_, ch)| ch).collect();
        if !word.eq_ignore_ascii_case("limit") {
            continue;
        }
        // \b before: start-of-string or a non-word char (see
        // `qdb_console_proxy::is_word_char` for the legacy `\w` mapping).
        if pos > 0 && back_gate::is_word_char(chars[pos - 1].1) {
            continue;
        }
        // \s+ after the keyword.
        let mut i = pos + 5;
        let ws_start = i;
        while i < chars.len() && chars[i].1.is_whitespace() {
            i += 1;
        }
        if i == ws_start {
            continue; // "limitx" — no whitespace, not this occurrence
        }
        // (-?\d+)
        let mut lo = String::new();
        if i < chars.len() && chars[i].1 == '-' {
            lo.push('-');
            i += 1;
        }
        let digit_start = i;
        while i < chars.len() && chars[i].1.is_ascii_digit() {
            lo.push(chars[i].1);
            i += 1;
        }
        if i == digit_start {
            continue;
        }
        // (\s*,\s*-?\d+)?
        let mut j = i;
        while j < chars.len() && chars[j].1.is_whitespace() {
            j += 1;
        }
        let mut hi_opt: Option<String> = None;
        if j < chars.len() && chars[j].1 == ',' {
            j += 1;
            while j < chars.len() && chars[j].1.is_whitespace() {
                j += 1;
            }
            let mut hi = String::new();
            if j < chars.len() && chars[j].1 == '-' {
                hi.push('-');
                j += 1;
            }
            let hi_start = j;
            while j < chars.len() && chars[j].1.is_ascii_digit() {
                hi.push(chars[j].1);
                j += 1;
            }
            if j > hi_start {
                hi_opt = Some(hi);
                i = j;
            }
            // A dangling "," with no digits: the optional group fails to
            // match; fall through with the lo-only parse (regex backtrack).
        }
        // \s*$
        let mut k = i;
        while k < chars.len() && chars[k].1.is_whitespace() {
            k += 1;
        }
        if k != chars.len() {
            continue 'outer;
        }
        return Some((byte_at, lo, hi_opt));
    }
    None
}

/// `lo > cap` for a non-negative digit string, with the legacy runtime's
/// arbitrary-precision semantics preserved fail-closed: an over-u128 value
/// is certainly above the cap.
fn limit_exceeds_cap(lo_digits: &str, cap: u64) -> bool {
    lo_digits
        .parse::<u128>()
        .map(|n| n > u128::from(cap))
        .unwrap_or(true)
}

/// Leading SQL identifier token of a lowercased query (letters, digits,
/// underscores) so `select_foo` / `select1` cannot match `select`.
fn first_token_lower(q: &str) -> String {
    q.to_lowercase()
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect()
}

/// Enforce a server-side row cap on an already-validated read-only query.
/// Positive, negative-tail (`LIMIT -n`), same-sign range (`LIMIT lo, hi`),
/// and mixed-sign range (`LIMIT 0, -1`) forms are all clamped fail-closed to
/// at most `SQL_MAX_ROWS`; SELECT/WITH without LIMIT get `LIMIT <cap>`.
pub fn cap_sql_rows(query: &str) -> String {
    let cap = SQL_MAX_ROWS;
    let cap_i128 = i128::from(cap);
    let stripped = query.trim();
    let q: String = if let Some(no_semi) = stripped.strip_suffix(';') {
        no_semi.trim_end().to_string()
    } else {
        stripped.to_string()
    };
    if let Some((start, lo, hi_opt)) = parse_trailing_limit(&q) {
        if let Some(hi_s) = hi_opt {
            return match (lo.parse::<i128>(), hi_s.parse::<i128>()) {
                (Ok(lo_n), Ok(hi_n))
                    if (lo_n >= 0) == (hi_n >= 0) && hi_n.saturating_sub(lo_n) <= cap_i128 =>
                {
                    q
                }
                (Ok(lo_n), Ok(hi_n)) if (lo_n >= 0) == (hi_n >= 0) => {
                    format!(
                        "{}LIMIT {lo_n}, {}",
                        &q[..start],
                        lo_n.saturating_add(cap_i128)
                    )
                }
                _ => format!("{}LIMIT {cap}", &q[..start]),
            };
        }
        if lo.starts_with('-') {
            let over = lo.parse::<i128>().map_or(true, |n| n < -cap_i128);
            if over {
                return format!("{}LIMIT -{cap}", &q[..start]);
            }
            return q;
        }
        if limit_exceeds_cap(&lo, cap) {
            return format!("{}LIMIT {cap}", &q[..start]);
        }
        return q;
    }
    let first = first_token_lower(&q);
    let lowered = q.to_lowercase();
    let is_bare_allowed_func = back_gate::leading_func_name(&lowered)
        .is_some_and(|name| back_gate::SQL_ALLOWED_FUNCS.contains(&name));
    if first == "select" || first == "with" || is_bare_allowed_func {
        format!("{q} LIMIT {cap}")
    } else {
        q
    }
}

/// Clamp the console's `limit` pagination param (`n` or `lo,hi`) so a
/// single page can never exceed the row cap. Malformed or mixed-sign ranges
/// (`0,-1`) → the cap.
pub fn clamp_limit_param(raw: &str) -> String {
    let cap = i128::from(SQL_MAX_ROWS);
    if let Some((lo_s, hi_s)) = raw.split_once(',') {
        return match (legacy_int(lo_s), legacy_int(hi_s)) {
            (Some(lo), Some(mut hi)) if (lo >= 0) == (hi >= 0) => {
                if hi.saturating_sub(lo) > cap {
                    hi = lo.saturating_add(cap);
                }
                format!("{lo},{hi}")
            }
            _ => cap.to_string(),
        };
    }
    match legacy_int(raw) {
        Some(n) if n >= 0 => n.min(cap).to_string(),
        Some(n) if n < -cap => (-cap).to_string(),
        Some(_) => raw.to_string(), // negative within [-cap, -1] preserved
        None => cap.to_string(),
    }
}

// ------------------------------------------------------------------- signing

/// Lowercase hex of a byte slice (legacy `hexdigest()`).
fn hex_lower(bytes: &[u8]) -> String {
    const TABLE: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(TABLE[usize::from(b >> 4)] as char);
        out.push(TABLE[usize::from(b & 0x0f)] as char);
    }
    out
}

/// Legacy `hmac.new(secret, msg, sha256).hexdigest()`.
fn hmac_hex(secret: &str, msg: &str) -> String {
    let key = aws_lc_rs::hmac::Key::new(aws_lc_rs::hmac::HMAC_SHA256, secret.as_bytes());
    let tag = aws_lc_rs::hmac::sign(&key, msg.as_bytes());
    hex_lower(tag.as_ref())
}

/// Constant-time equality (legacy `hmac.compare_digest`). Deliberate
/// documented deviation: the legacy runtime's str form RAISED TypeError on non-ascii
/// inputs (a 500); this byte compare fails closed to `false` instead.
fn ct_eq(a: &str, b: &str) -> bool {
    aws_lc_rs::constant_time::verify_slices_are_equal(a.as_bytes(), b.as_bytes()).is_ok()
}

/// `<exp>.<hexhmac(secret, "<prefix>|<exp>")>` — the shared token/cookie
/// shape. The portal's `qdb_console_url` action mints link tokens with
/// prefix="qdblink"; sessions here use prefix="qdbsess".
pub fn mint_signed(secret: &str, prefix: &str, exp_epoch: i128) -> String {
    format!(
        "{exp_epoch}.{}",
        hmac_hex(secret, &format!("{prefix}|{exp_epoch}"))
    )
}

/// Strictly parses a canonical unsigned ASCII-digit epoch timestamp (rejects
/// whitespace, `+`/`-` signs, underscores, leading zeros such as `00123`, and
/// non-ASCII digits) so signed tokens have a single canonical representation.
fn parse_strict_exp(exp_s: &str) -> Option<i128> {
    if exp_s.is_empty() || !exp_s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if exp_s.len() > 1 && exp_s.starts_with('0') {
        return None;
    }
    exp_s.parse::<i128>().ok()
}

/// Constant-time verify of an `<exp>.<hexhmac>` value. Fail-closed on any
/// malformation, non-canonical `exp`, or expiry. Never raises.
pub fn verify_signed(secret: &str, prefix: &str, value: &str, now_epoch: i128) -> bool {
    if secret.is_empty() || value.is_empty() || !value.contains('.') {
        return false;
    }
    let (exp_s, sig) = match value.split_once('.') {
        Some(parts) => parts,
        None => return false,
    };
    let exp = match parse_strict_exp(exp_s) {
        Some(e) => e,
        None => return false,
    };
    if exp <= now_epoch {
        return false;
    }
    let expected = hmac_hex(secret, &format!("{prefix}|{exp}"));
    ct_eq(sig, &expected)
}

// ------------------------------------------------------------- event helpers

/// Legacy `_http_method` — `requestContext.http.method` upper-cased, else
/// `event.get("httpMethod", "POST")`.
fn http_method(event: &Value) -> String {
    let nested = event
        .get("requestContext")
        .and_then(|rc| rc.get("http"))
        .and_then(|h| h.get("method"));
    match nested {
        Some(m) => legacy_str(m).to_uppercase(),
        None => match event.get("httpMethod") {
            Some(m) => legacy_str(m).to_uppercase(),
            None => "POST".to_string(),
        },
    }
}

/// Legacy `_path` — `event.get("rawPath") or event.get("path") or "/"`
/// (falsy chain), then `str()`.
fn path_of(event: &Value) -> String {
    for key in ["rawPath", "path"] {
        if let Some(v) = event.get(key)
            && truthy(v)
        {
            return legacy_str(v);
        }
    }
    "/".to_string()
}

/// Legacy `_cookies(event).get(name, "")` — API-GW v2 delivers cookies as a
/// list of `k=v` strings; keys are `.strip()`ed; later duplicates overwrite
/// (last occurrence wins).
fn cookie_get(event: &Value, name: &str) -> String {
    let mut out = String::new();
    if let Some(Value::Array(cookies)) = event.get("cookies") {
        for c in cookies {
            let s = legacy_str(c);
            let (k, v) = s.split_once('=').unwrap_or((s.as_str(), ""));
            if !k.is_empty() && k.trim() == name {
                out = v.to_string();
            }
        }
    }
    out
}

/// Expected lowercase hex length of an HMAC-SHA256 signature (`32 * 2`).
const HMAC_SHA256_HEX_LEN: usize = 64;

/// True iff `value` has the exact syntactic `<strict_exp>.<hex>` shape emitted
/// by [`mint_signed`]: canonical unsigned ASCII-digit epoch + `.` + 64
/// lowercase ASCII hex characters.
fn has_signed_token_shape(value: &str) -> bool {
    let Some((exp_s, sig)) = value.split_once('.') else {
        return false;
    };
    parse_strict_exp(exp_s).is_some()
        && sig.len() == HMAC_SHA256_HEX_LEN
        && sig
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// True when `event.headers` or `event.multiValueHeaders` contains duplicate,
/// malformed, or conflicting `Authorization` headers (e.g. >=2 case-variant
/// keys, a `multiValueHeaders` `"authorization"` array with `len() > 1` or
/// non-array non-null value, or conflicting values between `headers` and
/// `multiValueHeaders`), which must fail closed to prevent HTTP header
/// smuggling across proxies.
fn has_duplicate_authorization_header(event: &Value) -> bool {
    let mut header_auth: Option<&Value> = None;
    if let Some(Value::Object(o)) = event.get("headers") {
        for (k, v) in o {
            if k.eq_ignore_ascii_case("authorization") {
                if header_auth.is_some() {
                    return true;
                }
                header_auth = Some(v);
            }
        }
    }

    if let Some(Value::Object(mvh)) = event.get("multiValueHeaders") {
        let mut mvh_entry: Option<&Value> = None;
        for (k, v) in mvh {
            if k.eq_ignore_ascii_case("authorization") {
                if mvh_entry.is_some() {
                    return true;
                }
                mvh_entry = Some(v);
            }
        }
        if let Some(v) = mvh_entry {
            match v {
                Value::Null => {}
                Value::Array(items) => {
                    if items.len() > 1 {
                        return true;
                    }
                    match items.first() {
                        Some(mvh_val) => {
                            if header_auth != Some(mvh_val) {
                                return true;
                            }
                        }
                        None => {
                            if header_auth.is_some_and(|hv| !hv.is_null()) {
                                return true;
                            }
                        }
                    }
                }
                _ => return true,
            }
        }
    }

    false
}

/// The event's `headers` object with ASCII-lowercased keys so direct Lambda
/// invokes or proxies sending mixed-case headers (`Authorization`,
/// `Content-Type`) resolve identically to API Gateway v2. Duplicate
/// case-variant `Authorization` headers fail closed to `Value::Null`.
fn headers_of(event: &Value) -> Map<String, Value> {
    let Some(Value::Object(o)) = event.get("headers") else {
        return Map::new();
    };
    let mut out = Map::new();
    for (k, v) in o {
        let lower = k.to_ascii_lowercase();
        if lower == "authorization" && out.contains_key("authorization") {
            out.insert(lower, Value::Null);
        } else {
            out.insert(lower, v.clone());
        }
    }
    out
}

/// True when `value` carries a valid HMAC signature for `(secret, prefix)`
/// regardless of expiry — used to distinguish an operator's legitimately
/// expired browser session cookie from a forged brute-force guess.
fn has_valid_signature(secret: &str, prefix: &str, value: &str) -> bool {
    if secret.is_empty() || value.is_empty() {
        return false;
    }
    let Some((exp_s, sig)) = value.split_once('.') else {
        return false;
    };
    let Some(exp) = parse_strict_exp(exp_s) else {
        return false;
    };
    let expected = hmac_hex(secret, &format!("{prefix}|{exp}"));
    ct_eq(sig, &expected)
}

/// True only when `event` presents a syntactically valid credential that could
/// succeed after a secret rotation: either a single strict `"Bearer <non-blank>"`
/// string `Authorization` header (via `Value::as_str`, never `Value::Null` ->
/// `"None"`) OR a `qdb_sess` cookie matching `<strict_exp>.<hex>`. Fails closed
/// on duplicate/conflicting `Authorization` headers across `headers` and
/// `multiValueHeaders`.
fn has_rotatable_credential(event: &Value) -> bool {
    if has_duplicate_authorization_header(event) {
        return false;
    }
    let headers = headers_of(event);
    if headers
        .get("authorization")
        .and_then(Value::as_str)
        .and_then(|s| s.strip_prefix("Bearer "))
        .is_some_and(|tok| !tok.trim().is_empty())
    {
        return true;
    }
    let sess = cookie_get(event, "qdb_sess");
    has_signed_token_shape(&sess)
}

/// True only when an unauthenticated request actually presented a credential
/// attempt (a non-empty string `Authorization` header or a forged/malformed
/// `qdb_sess` cookie). Plain unauthenticated `GET /` / favicon visits and
/// legitimately expired browser cookies return `false` so operators never
/// self-lockout. A cookie signed with a key that was since rotated cannot be
/// told from a forgery, so it does count; the 401 then deletes it
/// ([`login_page_deleting_stale_cookie`]) so the tab stops sending it.
fn presented_invalid_credential(event: &Value, secret: &str) -> bool {
    if has_duplicate_authorization_header(event) {
        return true;
    }
    let headers = headers_of(event);
    if headers
        .get("authorization")
        .and_then(Value::as_str)
        .is_some_and(|auth| !auth.trim().is_empty())
    {
        return true;
    }
    let sess = cookie_get(event, "qdb_sess");
    !sess.is_empty() && !has_valid_signature(secret, "qdbsess", &sess)
}

/// Legacy `_authenticated` — Bearer header (constant-time) OR a valid
/// `qdb_sess` cookie. Structural deviation, documented: the legacy version
/// re-read `_control_secret()` itself; here the caller passes the secret it
/// already fetched (same cached value — the cache TTL is 60s and both reads
/// happen inside one invoke). Fails closed on duplicate case-variant
/// `Authorization` headers across `headers` and `multiValueHeaders`.
fn authenticated(event: &Value, now_epoch: i128, secret: &str) -> bool {
    if secret.is_empty() || has_duplicate_authorization_header(event) {
        return false; // fail closed — no secret or smuggled duplicate header => nobody gets in
    }
    let headers = headers_of(event);
    if let Some(rest) = headers
        .get("authorization")
        .and_then(Value::as_str)
        .and_then(|auth| auth.strip_prefix("Bearer "))
        && ct_eq(rest, secret)
    {
        return true;
    }
    verify_signed(secret, "qdbsess", &cookie_get(event, "qdb_sess"), now_epoch)
}

// ------------------------------------------------------------------ responses

/// Legacy `_json_resp` — API-GW v2 response with a dumped-JSON string body.
/// Documented deviations (no assertion or consumer reads either): serde
/// serializes object keys alphabetically (the legacy runtime kept insertion order) and
/// compactly (legacy `json.dumps` used `", "` / `": "` separators).
fn json_resp(status: i64, body: &Value) -> Value {
    json!({
        "statusCode": status,
        "headers": {
            "content-type": "application/json",
            "cache-control": "no-store",
            "x-content-type-options": "nosniff",
        },
        "body": serde_json::to_string(body).unwrap_or_default(),
    })
}

/// Mimic QuestDB's /exec error JSON so the console UI renders the message
/// in its own error surface instead of a blank grid.
fn sql_reject_resp(query: &str, msg: &str) -> Value {
    json_resp(400, &json!({"query": query, "error": msg, "position": 0}))
}

/// Strict Content-Security-Policy for the standalone login page (inline CSS
/// only, zero scripts, same-origin form submission, same-origin framing).
pub const LOGIN_CSP: &str = "default-src 'none'; style-src 'unsafe-inline'; \
     form-action 'self'; frame-ancestors 'self'; base-uri 'none'";

/// The legacy `_LOGIN_HTML` template, byte-identical (oracle sha256
/// `0277780b…` pinned in the tests).
const LOGIN_HTML: &str = r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>tickvault · QuestDB console</title>
<style>
body{margin:0;min-height:100vh;display:flex;align-items:center;justify-content:center;
background:#0b0f14;color:#dbe6ee;font:15px/1.5 -apple-system,system-ui,sans-serif}
.card{background:#121821;border:1px solid #1f2a36;border-radius:12px;padding:28px;max-width:360px;width:90%}
h1{font-size:17px;margin:0 0 6px}p{color:#7d8b98;font-size:13px;margin:0 0 16px}
input{width:100%;box-sizing:border-box;background:#0b0f14;border:1px solid #2a3947;color:#dbe6ee;
border-radius:8px;padding:10px;font-size:14px}
button{margin-top:12px;width:100%;background:#1667d9;border:0;color:#fff;border-radius:8px;
padding:10px;font-size:14px;cursor:pointer}
.err{color:#ff7a7a;font-size:13px;margin-top:10px}
</style></head><body>
<div class="card"><h1>🗄 QuestDB console</h1>
<p>Read-only. Paste your operator device key to unlock this browser for 12 hours.</p>
<form method="POST" action="/login">
<input type="password" name="key" placeholder="device key" autofocus autocomplete="off">
<button type="submit">Unlock</button></form>
__ERR__
</div></body></html>"#;

/// Legacy `_login_page` — the login shell with an optional error line. The
/// `err` values are FIXED internal literals (never user input), exactly as
/// in the legacy runtime — no HTML escaping, parity-preserved.
fn login_page(status: i64, err: &str) -> Value {
    let err_html = if err.is_empty() {
        String::new()
    } else {
        format!(r#"<div class="err">{err}</div>"#)
    };
    let body = LOGIN_HTML.replace("__ERR__", &err_html);
    json!({
        "statusCode": status,
        "headers": {
            "content-type": "text/html; charset=utf-8",
            "cache-control": "no-store",
            "referrer-policy": "no-referrer",
            "content-security-policy": LOGIN_CSP,
            "x-content-type-options": "nosniff",
            "x-frame-options": "SAMEORIGIN",
        },
        "body": body,
    })
}

/// The bare login page for a refused request, which also tells the browser to
/// delete a session cookie whose signature does not verify.
///
/// 2026-12-24: after a key rotation a tab left open kept sending its old
/// cookie; each request counted as a wrong key, and ten in five minutes shut
/// the operator out even with the new key. Deleted on the first refusal, the
/// tab's later requests carry no credential and are not counted. Requests
/// already in flight at that moment still count.
fn login_page_deleting_stale_cookie(event: &Value, secret: &str) -> Value {
    let mut resp = login_page(401, "");
    let sess = cookie_get(event, "qdb_sess");
    if !sess.is_empty() && !has_valid_signature(secret, "qdbsess", &sess) {
        resp["cookies"] = json!(["qdb_sess=; HttpOnly; Secure; SameSite=Lax; Path=/; Max-Age=0"]);
    }
    resp
}

/// Legacy `_session_redirect` — 302 / with the fresh `qdb_sess` cookie.
fn session_redirect(secret: &str, now_epoch: i128) -> Value {
    let exp = now_epoch + SESSION_TTL_SECS;
    let cookie = format!(
        "qdb_sess={}; HttpOnly; Secure; SameSite=Lax; Path=/; Max-Age={SESSION_TTL_SECS}",
        mint_signed(secret, "qdbsess", exp)
    );
    json!({
        "statusCode": 302,
        "headers": {
            "location": "/",
            "cache-control": "no-store",
            "referrer-policy": "no-referrer",
        },
        "cookies": [cookie],
        "body": "",
    })
}

// --------------------------------------------------------------- path gating
// `bad_path` + `classify_path` (Deny/Method/Sql/Static) are the SHARED back
// implementations — the legacy runtime carried verbatim copies in both handlers.

/// Validate + rebuild the query string for /exec | /exp — legacy
/// `_build_sql_raw_query`. `Ok((capped_query, raw_query_string))` on
/// success, `Err(api-gw response)` on rejection.
pub fn build_sql_raw_query(
    path: &str,
    params: &Map<String, Value>,
) -> Result<(String, String), Value> {
    // API-GW v2 already URL-decodes queryStringParameters values.
    let q = match params.get("query") {
        Some(v) if truthy(v) => legacy_str(v),
        _ => String::new(),
    };
    if q.trim().is_empty() {
        return Err(sql_reject_resp("", "missing query parameter"));
    }
    // Legacy `len(q)` counts CHARACTERS (and `q[:200]` slices them).
    if q.chars().count() > MAX_SQL_LEN {
        return Err(sql_reject_resp(
            &q.chars().take(200).collect::<String>(),
            &format!("query too long (max {MAX_SQL_LEN} chars)"),
        ));
    }
    if !is_safe_sql(&q) {
        return Err(sql_reject_resp(
            &q,
            "read-only console: only single-statement SELECT/SHOW/EXPLAIN/WITH",
        ));
    }
    let capped = cap_sql_rows(&q);
    let mut fwd: Vec<(String, String)> = vec![("query".to_string(), capped.clone())];
    for k in PASSTHROUGH_PARAMS {
        // Legacy `if k in params and params[k] is not None` — ONLY null is
        // excluded (empty strings forward as `k=`).
        if let Some(v) = params.get(k)
            && !v.is_null()
        {
            let s = legacy_str(v);
            let s = if k == "limit" {
                clamp_limit_param(&s)
            } else {
                s
            };
            fwd.push((k.to_string(), s));
        }
    }
    if (path == "/exec" || path == "/exp") && !fwd.iter().any(|(k, _)| k == "limit") {
        // Belt-and-braces row cap on both /exec and /exp when caller omitted `limit`.
        fwd.push(("limit".to_string(), SQL_MAX_ROWS.to_string()));
    }
    Ok((capped, legacy_urlencode(&fwd)))
}

/// Forward ONLY a whitelisted param set on static / /chk / console paths —
/// NEVER the raw rawQueryString (legacy `_build_static_query`).
pub fn build_static_query(params: &Map<String, Value>) -> String {
    let fwd: Vec<(String, String)> = STATIC_ALLOWED_PARAMS
        .iter()
        .filter_map(|&k| {
            params
                .get(k)
                .filter(|v| !v.is_null())
                .map(|v| (k.to_string(), legacy_str(v)))
        })
        .collect();
    legacy_urlencode(&fwd)
}

// ------------------------------------------------------------------ back relay

/// Injected dependencies — the legacy monkeypatch seams (`_control_secret`
/// and `_invoke_back`) made explicit. The live impl is [`LiveDeps`];
/// tests inject fakes.
#[allow(async_fn_in_trait)] // APPROVED: handler is generic over the trait (no dyn); futures awaited inline, so Send-ness resolves at the concrete call sites.
pub trait FrontDeps {
    /// Legacy `_control_secret()` — SSM runtime read, 60s cache,
    /// fail-closed to `""` on any error.
    async fn control_secret(&mut self) -> String;
    /// The key re-read after a credential failed against `used`, when it is a
    /// different one: the key was replaced while this container still held
    /// the old copy. `None` keeps `used`.
    async fn newer_control_secret(&mut self, _used: &str) -> Option<String> {
        None
    }
    /// Legacy `_invoke_back(payload)` — lambda:InvokeFunction
    /// (RequestResponse) to the VPC back Lambda; `{"err": "..."}` on any
    /// invoke failure.
    async fn invoke_back(&mut self, payload: Value) -> Value;
    /// Per-container failed-authentication throttle shared with
    /// `operator_control::AuthFailureGuard`.
    fn auth_failures(&self) -> &AuthFailureGuard;
}

/// Legacy `_relay` — forward to the back, translate its typed errors,
/// pass the base64 body through. Returns the response and the back's (or the
/// invoke's) error code, `""` when there was none, for the request log.
async fn relay<D: FrontDeps>(
    deps: &mut D,
    method: &str,
    path: &str,
    raw_query: &str,
    headers: &Map<String, Value>,
) -> (Value, String) {
    let mut fwd_headers = Map::new();
    for (k, v) in headers {
        let lower = k.to_ascii_lowercase();
        if !back_gate::is_forbidden_relay_header(&lower)
            && matches!(
                lower.as_str(),
                "accept" | "accept-encoding" | "content-type"
            )
            && let Some(s) = v.as_str()
            && back_gate::is_safe_header_value(s)
        {
            fwd_headers.insert(lower, Value::String(s.to_string()));
        }
    }
    let back = deps
        .invoke_back(json!({
            "method": method,
            "path": path,
            "rawQuery": raw_query,
            "headers": fwd_headers,
        }))
        .await;
    let err = back.get("err").cloned().unwrap_or(Value::Null);
    let err_code = if truthy(&err) {
        legacy_str(&err)
    } else {
        String::new()
    };
    if err_code == "too_large" {
        return (too_large_resp(), err_code);
    }
    if err_code == "upstream_timeout" {
        // B4 r2 diagnostic honesty: the box was reachable but the request
        // timed out (slow QuestDB or an unframed response) — a 504 gateway
        // timeout, NOT the 503 "box offline" path (which is reserved for a
        // genuine connection refusal / stopped box).
        let resp = json_resp(
            504,
            &json!({"error": "tickvault box is slow to respond — try again in a moment"}),
        );
        return (resp, err_code);
    }
    if !err_code.is_empty() {
        let msg = if err_code == "box_unreachable" {
            OFFLINE_MSG
        } else {
            RELAY_FAILED_MSG
        };
        return (json_resp(503, &json!({"error": msg})), err_code);
    }
    let mut resp_headers = Map::new();
    resp_headers.insert("cache-control".to_string(), json!("no-store"));
    resp_headers.insert("x-content-type-options".to_string(), json!("nosniff"));
    resp_headers.insert("x-frame-options".to_string(), json!("SAMEORIGIN"));
    resp_headers.insert("referrer-policy".to_string(), json!("no-referrer"));
    let back_headers: Map<String, Value> = match back.get("headers") {
        Some(Value::Object(o)) => o
            .iter()
            .map(|(k, v)| (k.to_ascii_lowercase(), v.clone()))
            .collect(),
        _ => Map::new(),
    };
    let is_html = back_headers
        .get("content-type")
        .and_then(Value::as_str)
        .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/html"));
    let trimmed_path = path.trim_end();
    let force_no_store = trimmed_path == "/exec" || trimmed_path == "/exp" || is_html;
    for k in [
        "content-type",
        "content-encoding",
        "cache-control",
        "location",
    ] {
        if back_gate::is_forbidden_relay_header(k) {
            continue;
        }
        if k == "cache-control" && force_no_store {
            continue;
        }
        if let Some(v) = back_headers.get(k)
            && let Some(s) = v.as_str()
            && back_gate::is_safe_header_value(s)
        {
            if k == "location" {
                if back_gate::is_safe_relative_location(s) {
                    resp_headers.insert(k.to_string(), Value::String(s.to_string()));
                }
            } else {
                resp_headers.insert(k.to_string(), Value::String(s.to_string()));
            }
        }
    }
    let body_b64 = match back.get("body_b64") {
        Some(v) if truthy(v) => legacy_str(v),
        _ => String::new(),
    };
    if body_b64.len() > MAX_BODY_BYTES * 4 / 3 + 8 {
        return (too_large_resp(), "too_large".to_string());
    }
    // Legacy `int(back.get("status", 200))` — numbers truncate toward zero,
    // numeric strings parse; a non-numeric value would have RAISED in
    // Legacy (a 500) — documented deviation: default 200 (the back's typed
    // envelope always carries an int).
    let status = match back.get("status") {
        None => 200,
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(200),
        Some(Value::String(s)) => legacy_int(s).map(|n| n as i64).unwrap_or(200),
        Some(_) => 200,
    };
    let resp = json!({
        "statusCode": status,
        "headers": resp_headers,
        "body": body_b64,
        "isBase64Encoded": true,
    });
    (resp, err_code)
}

/// The 502 for an answer over the size cap.
fn too_large_resp() -> Value {
    json_resp(
        502,
        &json!({"error": "response too large (>4.1MB) — narrow the query"}),
    )
}

// ---------------------------------------------------------------------- log

/// Hex characters kept of a digest in the log: enough to match lines, never
/// enough to be used as a credential.
const LOG_DIGEST_HEX_CHARS: usize = 16;

/// The start of the SHA-256 of `text`, `""` for an empty text.
fn log_digest(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, text.as_bytes());
    let mut hex = hex_lower(digest.as_ref());
    hex.truncate(LOG_DIGEST_HEX_CHARS);
    hex
}

/// Decoded size of a response body, in bytes (within 2 for base64 padding).
fn response_bytes(resp: &Value) -> usize {
    let len = resp.get("body").and_then(Value::as_str).map_or(0, str::len);
    if resp.get("isBase64Encoded").is_some_and(truthy) {
        len / 4 * 3
    } else {
        len
    }
}

/// Legacy `_log` — one structured JSON line per request. NEVER logs
/// secrets, tokens, or cookies: `session` is a truncated one-way digest of
/// the cookie. (`print` → `tracing::info!`; the bin's JSON subscriber renders
/// the same CloudWatch-ingestable shape.)
///
/// 2026-12-24: the line also says who asked (`source_ip`, `session`), how long
/// it took (`elapsed_ms`), how much came back, the relay's error code, and the
/// whole query's length and digest beside its first 200 characters.
struct RequestLog {
    path: String,
    method: String,
    source: String,
    session: String,
    started: Instant,
}

impl RequestLog {
    fn new(event: &Value, path: &str, method: &str, source: &str) -> Self {
        Self {
            path: path.to_string(),
            method: method.to_string(),
            source: source.to_string(),
            session: log_digest(&cookie_get(event, "qdb_sess")),
            started: Instant::now(),
        }
    }

    /// A request answered here, without the relay.
    fn write(&self, outcome: &str, status: i64, sql: &str) {
        self.write_relayed(outcome, status, sql, 0, "");
    }

    fn write_relayed(
        &self,
        outcome: &str,
        status: i64,
        sql: &str,
        relayed_bytes: usize,
        back_err: &str,
    ) {
        let head: String = sql.chars().take(200).collect();
        info!(
            evt = "qdb_console",
            path = %self.path,
            method = %self.method,
            outcome,
            sql_head = %head,
            sql_chars = sql.chars().count(),
            sql_digest = %log_digest(sql),
            status,
            back_err,
            source_ip = %self.source,
            session = %self.session,
            elapsed_ms = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX),
            relayed_bytes,
            "qdb_console request"
        );
    }
}

// ------------------------------------------------------------------- handler

/// Maximum raw pre-decode body length on unauthenticated `POST /login`
/// (4 KiB raw / ~5.5 KiB base64) so oversized payloads cannot trigger
/// multi-megabyte base64 + JSON decode CPU/RAM DoS (Wave-28 AWS-H3).
const MAX_LOGIN_RAW_BODY_BYTES: usize = 6_144;

/// Legacy `_body_text` — raw body, base64-decoded (UTF-8 with replacement)
/// when flagged. Documented deviation: the legacy runtime's `b64decode` silently
/// DISCARDED non-alphabet characters before the padding check; the strict
/// Rust decoder rejects them — both land on the same fail-closed `""`.
fn body_text(event: &Value) -> String {
    let raw = match event.get("body") {
        Some(v) if truthy(v) => legacy_str(v),
        _ => String::new(),
    };
    let is_b64 = event.get("isBase64Encoded").map(truthy).unwrap_or(false);
    if is_b64 {
        match base64::engine::general_purpose::STANDARD.decode(raw.as_bytes()) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(_) => String::new(), // malformed body → empty (fail closed)
        }
    } else {
        raw
    }
}

/// Extract the login key from a POST /login body — legacy inline logic.
fn login_key(body: &str, ctype: &str) -> String {
    if ctype.contains("json") {
        let text = if body.is_empty() { "{}" } else { body };
        match serde_json::from_str::<Value>(text) {
            // Legacy `.get("key", "")` then `str(...)`: a missing key is
            // `""`; a present non-string renders via `str` (null → "None").
            Ok(Value::Object(o)) => o.get("key").map(legacy_str).unwrap_or_default(),
            // Non-object JSON RAISED in the legacy runtime (a 500) — documented
            // deviation: fail closed to "" (a 401, never a crash).
            Ok(_) => String::new(),
            Err(_) => String::new(),
        }
    } else {
        // The login <form> posts x-www-form-urlencoded — legacy
        // `parse_qs(body).get("key", [""])[0]` (first NON-BLANK value).
        back_gate::query_param(body, "key")
    }
}

/// The full handler core — legacy `lambda_handler` parity, with the SSM
/// secret + back-invoke seams injected.
pub async fn handle_core<D: FrontDeps>(event: &Value, now_epoch: i128, deps: &mut D) -> Value {
    let method = http_method(event);
    let path = path_of(event);
    let params = match event.get("queryStringParameters") {
        Some(Value::Object(o)) => o.clone(),
        _ => Map::new(),
    };
    let source = source_ip(event);
    let req = RequestLog::new(event, &path, &method, &source);

    // ---- path-confusion / traversal reject FIRST (before /open, /login,
    // auth, and any classification) — deny-by-default, leaks nothing.
    if bad_path(&path) {
        req.write("denied_path", 403, "");
        return json_resp(
            403,
            &json!({"error": "path not allowed on the read-only console"}),
        );
    }

    // ---- brute-force rate limit parity with operator_control::AuthFailureGuard
    // Checked BEFORE reading the SSM secret so locked-out sources never incur
    // SSM calls.
    let now_secs = i64::try_from(now_epoch).unwrap_or(i64::MAX);
    if let AuthGate::Refused { retry_after_secs } = deps.auth_failures().check(&source, now_secs) {
        req.write("denied_rate_limit", 429, "");
        let mut resp = json_resp(
            429,
            &json!({
                "error": "too many wrong keys from this address — try again later",
                "retry_after_secs": retry_after_secs,
            }),
        );
        if let Some(headers) = resp.get_mut("headers").and_then(Value::as_object_mut) {
            headers.insert(
                "retry-after".to_string(),
                Value::String(retry_after_secs.to_string()),
            );
        }
        return resp;
    }

    let mut secret = deps.control_secret().await;
    if secret.is_empty() {
        // Fail closed: with no key to compare against nobody gets in, and
        // nothing is counted as a wrong key.
        req.write("key_store_unreadable", 401, "");
        return login_page(401, KEY_STORE_MSG);
    }

    let record_auth_failure = |guard: &AuthFailureGuard, src: &str, now: i64| match guard
        .record_failure(src, now)
    {
        AuthFailureRecord::LockedOut => {
            tracing::error!(
                code = "LAMBDA-PORTAL-01",
                source = %src,
                failures = AUTH_FAILURE_LIMIT,
                window_secs = AUTH_FAILURE_WINDOW_SECS,
                "qdb-console-front: source refused after repeated wrong keys (per-container count)"
            );
        }
        AuthFailureRecord::Untracked { untracked_total } if untracked_total.is_power_of_two() => {
            tracing::error!(
                code = "LAMBDA-PORTAL-01",
                source = %src,
                untracked_total,
                max_sources = AUTH_FAILURE_MAX_SOURCES,
                "qdb-console-front: failed-key table full, wrong key not counted"
            );
        }
        AuthFailureRecord::Counted(_) | AuthFailureRecord::Untracked { .. } => {}
    };

    // ---- unauthenticated endpoints: /open (link token) + /login (paste key)
    if method == "GET" && path == "/open" {
        let tok = match params.get("tok") {
            Some(v) if truthy(v) => legacy_str(v),
            _ => String::new(),
        };
        let mut linked = verify_signed(&secret, "qdblink", &tok, now_epoch);
        if !linked
            && has_signed_token_shape(&tok)
            && let Some(newer) = deps.newer_control_secret(&secret).await
        {
            linked = verify_signed(&newer, "qdblink", &tok, now_epoch);
            secret = newer;
        }
        if linked {
            deps.auth_failures().record_success(&source);
            req.write("ok", 302, "");
            return session_redirect(&secret, now_epoch);
        }
        record_auth_failure(deps.auth_failures(), &source, now_secs);
        req.write("denied_auth", 401, "");
        return login_page(401, "link expired — paste your device key instead");
    }

    if method == "POST" && path == "/login" {
        if let Some(raw_body) = event.get("body")
            && !raw_body.is_null()
            && !raw_body.is_string()
        {
            req.write("denied_invalid_body", 400, "");
            return login_page(400, "invalid request body");
        }
        let raw_len = event
            .get("body")
            .and_then(Value::as_str)
            .map_or(0, str::len);
        if raw_len > MAX_LOGIN_RAW_BODY_BYTES {
            req.write("denied_body_too_large", 413, "");
            return login_page(413, "request body too large");
        }
        let body = body_text(event);
        if body.len() > 4_096 {
            req.write("denied_body_too_large", 413, "");
            return login_page(413, "request body too large");
        }
        let ctype = headers_of(event)
            .get("content-type")
            .filter(|v| truthy(v))
            .map(legacy_str)
            .unwrap_or_default()
            .to_lowercase();
        let key = login_key(&body, &ctype);
        if !key.is_empty()
            && !ct_eq(&key, &secret)
            && let Some(newer) = deps.newer_control_secret(&secret).await
        {
            secret = newer;
        }
        if !key.is_empty() && ct_eq(&key, &secret) {
            deps.auth_failures().record_success(&source);
            req.write("ok", 302, "");
            return session_redirect(&secret, now_epoch);
        }
        record_auth_failure(deps.auth_failures(), &source, now_secs);
        req.write("denied_auth", 401, "");
        return login_page(401, "wrong key");
    }

    // ---- everything else requires auth (cookie or Bearer) — fail closed
    // 2026-12-24: right after a key rotation this container can hold the old
    // key for a minute; look again before a good cookie is deleted.
    if !authenticated(event, now_epoch, &secret)
        && presented_invalid_credential(event, &secret)
        && has_rotatable_credential(event)
        && let Some(newer) = deps.newer_control_secret(&secret).await
    {
        secret = newer;
    }
    if !authenticated(event, now_epoch, &secret) {
        if presented_invalid_credential(event, &secret) {
            record_auth_failure(deps.auth_failures(), &source, now_secs);
        }
        req.write("denied_auth", 401, "");
        return login_page_deleting_stale_cookie(event, &secret);
    }
    deps.auth_failures().record_success(&source);

    let kind = classify_path(&method, &path);
    if kind == PathKind::Deny {
        req.write("denied_path", 403, "");
        return json_resp(
            403,
            &json!({"error": "path not allowed on the read-only console"}),
        );
    }
    if kind == PathKind::Method {
        req.write("denied_path", 405, "");
        return json_resp(405, &json!({"error": "read-only console: GET/HEAD only"}));
    }

    let headers = headers_of(event);
    if kind == PathKind::Sql {
        let (capped_query, raw_query) = match build_sql_raw_query(&path, &params) {
            Ok(pair) => pair,
            Err(rejection) => {
                let status = rejection
                    .get("statusCode")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                // Legacy `str(params.get("query", ""))[:200]` — a present
                // null renders "None" (legacy_str), a missing key "".
                let head = params.get("query").map(legacy_str).unwrap_or_default();
                req.write("denied_sql", status, &head);
                return rejection;
            }
        };
        let (resp, back_err) = relay(deps, &method, &path, &raw_query, &headers).await;
        let status = resp.get("statusCode").and_then(Value::as_i64).unwrap_or(0);
        let outcome = if status >= 502 { "back_error" } else { "ok" };
        req.write_relayed(
            outcome,
            status,
            &capped_query,
            response_bytes(&resp),
            &back_err,
        );
        return resp;
    }

    // static shell/assets/chk/settings(read) passthrough — forward ONLY a
    // whitelisted param set, NEVER the raw rawQueryString (so
    // `?query=drop...` smuggled onto a static path cannot reach QuestDB).
    let raw_query = build_static_query(&params);
    let (resp, back_err) = relay(deps, &method, &path, &raw_query, &headers).await;
    let status = resp.get("statusCode").and_then(Value::as_i64).unwrap_or(0);
    let outcome = if status >= 502 { "back_error" } else { "ok" };
    req.write_relayed(outcome, status, "", response_bytes(&resp), &back_err);
    resp
}

// ----------------------------------------------------------------- live deps

/// SSM secret cache — legacy module-global `_cache` parity (persists across
/// warm invokes; `time.monotonic` → `Instant`). Failures (empty values)
/// are never cached: the next read retries.
static SECRET_CACHE: Mutex<Option<(String, Instant)>> = Mutex::new(None);

/// Legacy `_SECRET_TTL_SECS = 60.0`.
const SECRET_TTL_SECS: u64 = 60;
const SECRET_TTL: Duration = Duration::from_secs(SECRET_TTL_SECS);

/// The live dependency set — real SSM + Lambda clients. UNPROVEN until
/// deploy: both legs run only in a live Lambda invoke; the pure logic they
/// feed is what the unit tests cover.
#[derive(Clone)]
pub struct LiveDeps {
    ssm: aws_sdk_ssm::Client,
    lambda: aws_sdk_lambda::Client,
    back_fn_arn: String,
    control_secret_param: String,
}

impl LiveDeps {
    pub async fn new() -> Self {
        let config = crate::clients::sdk_config().await;
        Self {
            ssm: crate::clients::ssm(&config),
            lambda: crate::clients::lambda(&config),
            back_fn_arn: std::env::var("BACK_FN_ARN").unwrap_or_default(),
            control_secret_param: std::env::var("CONTROL_SECRET_PARAM")
                .unwrap_or_else(|_| "/tickvault/prod/operator/control-secret".to_string()),
        }
    }

    /// Legacy `_load_param` — missing/any-error => `""` (fail closed).
    async fn load_param(&self) -> String {
        if self.control_secret_param.is_empty() {
            return String::new();
        }
        match self
            .ssm
            .get_parameter()
            .name(&self.control_secret_param)
            .with_decryption(true)
            .send()
            .await
        {
            Ok(out) => out
                .parameter()
                .and_then(|p| p.value())
                .map(|v| v.trim().to_string())
                .unwrap_or_default(),
            Err(err) => {
                let error = crate::waste_check::sdk_err(err);
                warn!(
                    param = %self.control_secret_param,
                    %error,
                    "qdb-console-front: could not read the device key; refusing every request"
                );
                String::new()
            }
        }
    }
}

impl FrontDeps for LiveDeps {
    async fn control_secret(&mut self) -> String {
        {
            let guard = SECRET_CACHE
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some((value, at)) = guard.as_ref()
                && !value.is_empty()
                && at.elapsed() <= SECRET_TTL
            {
                return value.clone();
            }
        }
        let fresh = self.load_param().await;
        let mut guard = SECRET_CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = Some((fresh.clone(), Instant::now()));
        fresh
    }

    async fn newer_control_secret(&mut self, used: &str) -> Option<String> {
        {
            let guard = SECRET_CACHE
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some((value, at)) = guard.as_ref()
                && value == used
                && at.elapsed().as_secs_f64() < crate::operator_control::SECRET_REREAD_MIN_AGE_SECS
            {
                return None;
            }
        }
        let fresh = self.load_param().await;
        if fresh.is_empty() {
            return None;
        }
        let mut guard = SECRET_CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = Some((fresh.clone(), Instant::now()));
        (fresh != used).then_some(fresh)
    }

    async fn invoke_back(&mut self, payload: Value) -> Value {
        if self.back_fn_arn.is_empty() {
            return json!({"err": "back_not_configured"});
        }
        let bytes = match serde_json::to_vec(&payload) {
            Ok(b) => b,
            Err(_) => return json!({"err": "back_invoke_failed"}),
        };
        let out = match self
            .lambda
            .invoke()
            .function_name(&self.back_fn_arn)
            .invocation_type(aws_sdk_lambda::types::InvocationType::RequestResponse)
            .payload(aws_sdk_lambda::primitives::Blob::new(bytes))
            .send()
            .await
        {
            Ok(o) => o,
            Err(err) => {
                let error = crate::waste_check::sdk_err(err);
                warn!(
                    %error,
                    "qdb-console-front: could not invoke the relay"
                );
                return json!({"err": "back_invoke_failed"});
            }
        };
        if let Some(function_error) = out.function_error() {
            // A crash or a timeout; the relay's own log group has the detail.
            warn!(
                function_error,
                "qdb-console-front: the relay ended with an error"
            );
            return json!({"err": "back_function_error"});
        }
        let body = out
            .payload()
            .map(|b| b.as_ref().to_vec())
            .unwrap_or_default();
        match serde_json::from_slice::<Value>(&body) {
            Ok(v) => v,
            Err(_) => json!({"err": "back_invoke_failed"}),
        }
    }

    fn auth_failures(&self) -> &AuthFailureGuard {
        static AUTH_FAILURES: OnceLock<AuthFailureGuard> = OnceLock::new();
        AUTH_FAILURES.get_or_init(AuthFailureGuard::new)
    }
}

/// Live entrypoint for the bin. Legacy `lambda_handler` used
/// `int(time.time())` for `now`.
pub async fn handle(event: Value) -> Result<Value, lambda_runtime::Error> {
    static LIVE_DEPS: tokio::sync::OnceCell<LiveDeps> = tokio::sync::OnceCell::const_new();
    let now_epoch = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i128::from(d.as_secs()));
    let mut deps = LIVE_DEPS.get_or_init(LiveDeps::new).await.clone();
    Ok(handle_core(&event, now_epoch, &mut deps).await)
}

// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::qdb_console_proxy as back;

    const SECRET: &str = "test-device-key-0123456789";

    fn now_epoch() -> i128 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| i128::from(d.as_secs()))
    }

    // ---- fakes (the legacy WithSecret monkeypatch seam)

    struct FakeDeps {
        secret: String,
        /// The key after a rotation, returned by the second look.
        newer_secret: Option<String>,
        newer_secret_calls: usize,
        back_calls: Vec<Value>,
        back: Box<dyn FnMut(&Value) -> Value + Send>,
        auth_failures: AuthFailureGuard,
    }

    impl FakeDeps {
        fn new() -> Self {
            Self {
                secret: SECRET.to_string(),
                newer_secret: None,
                newer_secret_calls: 0,
                back_calls: Vec::new(),
                back: Box::new(|_payload| {
                    json!({
                        "status": 200,
                        "headers": {"content-type": "text/html"},
                        "body_b64": base64::engine::general_purpose::STANDARD.encode(b"ok"),
                    })
                }),
                auth_failures: AuthFailureGuard::new(),
            }
        }

        fn with_back(back: impl FnMut(&Value) -> Value + Send + 'static) -> Self {
            let mut d = Self::new();
            d.back = Box::new(back);
            d
        }
    }

    impl FrontDeps for FakeDeps {
        async fn control_secret(&mut self) -> String {
            self.secret.clone()
        }

        async fn newer_control_secret(&mut self, used: &str) -> Option<String> {
            self.newer_secret_calls += 1;
            self.newer_secret.clone().filter(|s| s != used)
        }

        async fn invoke_back(&mut self, payload: Value) -> Value {
            self.back_calls.push(payload.clone());
            (self.back)(&payload)
        }

        fn auth_failures(&self) -> &AuthFailureGuard {
            &self.auth_failures
        }
    }

    // ---- the legacy `_event` builder

    #[allow(clippy::too_many_arguments)]
    fn event_full(
        method: &str,
        path: &str,
        qs: Option<&[(&str, &str)]>,
        headers: Option<&[(&str, &str)]>,
        cookies: Option<&[&str]>,
        body: Option<&str>,
        b64: bool,
    ) -> Value {
        let qs_pairs: Vec<(String, String)> = qs
            .unwrap_or(&[])
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let qsp: Value = match qs {
            Some(pairs) => {
                let mut m = Map::new();
                for (k, v) in pairs {
                    m.insert(k.to_string(), json!(v));
                }
                Value::Object(m)
            }
            None => Value::Null,
        };
        let hdrs: Map<String, Value> = headers
            .unwrap_or(&[])
            .iter()
            .map(|(k, v)| (k.to_string(), json!(v)))
            .collect();
        json!({
            "requestContext": {"http": {"method": method}},
            "rawPath": path,
            "rawQueryString": legacy_urlencode(&qs_pairs),
            "queryStringParameters": qsp,
            "headers": hdrs,
            "cookies": cookies.unwrap_or(&[]),
            "body": body,
            "isBase64Encoded": b64,
        })
    }

    fn event(method: &str, path: &str, qs: Option<&[(&str, &str)]>) -> Value {
        event_full(method, path, qs, None, None, None, false)
    }

    fn bearer() -> Vec<(&'static str, &'static str)> {
        vec![("authorization", "Bearer test-device-key-0123456789")]
    }

    fn body_str(resp: &Value) -> String {
        resp.get("body")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    }

    fn status_of(resp: &Value) -> i64 {
        resp.get("statusCode").and_then(Value::as_i64).unwrap_or(-1)
    }

    async fn run(event: &Value, deps: &mut FakeDeps) -> Value {
        handle_core(event, now_epoch(), deps).await
    }

    // The adversarial corpus — the legacy `_SQL_CORPUS` base entries, with
    // the operator-control gate's verdict per entry DERIVED FROM THE LEGACY
    // ORACLE (scratchpad/w3-oracle.json run of
    // deploy/aws/lambda/operator-control/handler.py, 2026-07-18). On the
    // base corpus front == opctl on every entry (the introspection-func
    // superset diverges only on entries outside this list).
    const SQL_CORPUS_BASE: [(&str, bool); 23] = [
        // multi-statement / chaining
        ("select 1; drop table ticks", false),
        ("select 1;;", false),
        ("select 1 ; select 2", false),
        ("select 1;", true), // single trailing ';' is OK
        ("select 1 ;", true),
        // comments
        ("select 1 -- drop table ticks", false),
        ("select /* drop */ 1", false),
        ("--select 1", false),
        // first-word gate
        ("selector 1", false),
        ("explainx select 1", false),
        ("(select 1)", false),
        ("insert into t values(1)", false),
        // banned words embedded, any case/position
        ("select * from t where x = 'UPDATE'", false),
        ("SELECT INSERT", false),
        ("with x as (delete from t) select 1", false),
        ("select 1 union all select 2", true), // allowed — no mutator
        ("WITH x AS (SELECT 1) SELECT * FROM x", true),
        // leading whitespace / newlines / tabs / uppercase
        ("  \n\t SELECT 1", true),
        ("\nshow tables", true),
        ("explain select * from ticks", true),
        // empty / whitespace-only
        ("", false),
        ("   ", false),
        (";", false),
    ];

    /// The full corpus: base entries + every banned keyword exercised
    /// individually (the legacy `_SQL_CORPUS +=` loops; oracle verdict for
    /// every generated entry is `false`).
    fn sql_corpus() -> Vec<(String, bool)> {
        let mut corpus: Vec<(String, bool)> = SQL_CORPUS_BASE
            .iter()
            .map(|(q, ok)| (q.to_string(), *ok))
            .collect();
        for kw in back::SQL_BANNED {
            corpus.push((format!("select {kw} from t"), false));
            corpus.push((
                format!("select * from t where a = {}", kw.to_uppercase()),
                false,
            ));
        }
        corpus
    }

    // ---- SqlGateParity (legacy: 8 tests) ----

    #[test]
    fn test_sql_gate_parity_with_operator_control() {
        // The mirrored constants must be IDENTICAL tuples — the
        // operator-control values here are the ORACLE dump of its
        // _SQL_ALLOWED_PREFIXES / _SQL_BANNED (w3-oracle.json:
        // prefixes_equal=true, banned_equal=true).
        assert_eq!(
            back::SQL_ALLOWED_PREFIXES,
            ["select", "show", "explain", "with"]
        );
        assert_eq!(back::SQL_BANNED.len(), 31);
        for (q, opctl_verdict) in sql_corpus() {
            assert_eq!(
                is_safe_sql(&q),
                opctl_verdict,
                "gate parity broken for query: {q:?}"
            );
        }
    }

    #[test]
    fn test_cap_sql_rows_parity_with_operator_control() {
        // Expected outputs are the ORACLE run of operator-control's
        // _cap_sql_rows (w3-oracle.json `cap`, front == opctl on all 8).
        for (q, expected) in [
            ("select * from ticks", "select * from ticks LIMIT 1000"),
            (
                "select * from ticks LIMIT 5000",
                "select * from ticks LIMIT 1000",
            ),
            (
                "select * from ticks limit 10",
                "select * from ticks limit 10",
            ),
            (
                "select * from ticks limit 0,5000",
                "select * from ticks LIMIT 0, 1000",
            ),
            (
                "select * from ticks limit -5",
                "select * from ticks limit -5",
            ),
            (
                "select * from ticks limit -999999999",
                "select * from ticks LIMIT -1000",
            ),
            (
                "select * from ticks limit 0,-1",
                "select * from ticks LIMIT 1000",
            ),
            ("show tables", "show tables"),
            ("explain select 1", "explain select 1"),
            (
                "with x as (select 1) select * from x;",
                "with x as (select 1) select * from x LIMIT 1000",
            ),
        ] {
            assert_eq!(cap_sql_rows(q), expected, "{q}");
        }
    }

    #[test]
    fn test_multi_statement_rejected() {
        assert!(!is_safe_sql("select 1; drop table ticks"));
        assert!(!is_safe_sql("select 1; select 2"));
        assert!(is_safe_sql("select 1;")); // one trailing ';' OK
    }

    #[test]
    fn test_comment_smuggling_rejected() {
        assert!(!is_safe_sql("select 1 -- drop table ticks"));
        assert!(!is_safe_sql("select /* hidden */ 1"));
    }

    #[test]
    fn test_banned_words_rejected_any_case() {
        for kw in back::SQL_BANNED {
            assert!(!is_safe_sql(&format!("select {kw} from t")), "{kw}");
            assert!(
                !is_safe_sql(&format!("select * from t where {}=1", kw.to_uppercase())),
                "{kw}"
            );
        }
    }

    #[test]
    fn test_cte_hiding_mutator_rejected() {
        assert!(!is_safe_sql("with x as (insert into t values(1)) select 1"));
        assert!(is_safe_sql("WITH x AS (SELECT 1) SELECT * FROM x"));
    }

    #[test]
    fn test_empty_whitespace_and_leading_ws() {
        assert!(!is_safe_sql(""));
        assert!(!is_safe_sql("   "));
        assert!(!is_safe_sql(";"));
        assert!(is_safe_sql("  \n\t SELECT 1"));
    }

    #[test]
    fn test_parenthesised_select_rejected_like_operator_control() {
        // The first-word split sees a leading non-letter → "" → reject.
        // Oracle: opctl._is_safe_sql("(select 1)") == False — fail-closed
        // parity.
        assert!(!is_safe_sql("(select 1)"));
    }

    // ---- SqlIntrospectionSuperset (legacy: 6 tests) ----

    #[test]
    fn test_each_allowed_func_passes_bare_and_with_args() {
        for fun in back::SQL_ALLOWED_FUNCS {
            assert!(is_safe_sql(&format!("{fun}()")), "{fun}");
            assert!(is_safe_sql(&format!("{}()", fun.to_uppercase())), "{fun}");
        }
        assert!(is_safe_sql("columns('ticks')"));
        assert!(is_safe_sql("table_columns('ticks')"));
        assert!(is_safe_sql("  tables()  "));
    }

    #[test]
    fn test_unknown_func_still_rejected() {
        assert!(!is_safe_sql("evil_func()"));
        assert!(!is_safe_sql("pg_sleep(10)"));
    }

    #[test]
    fn test_func_chaining_rejected() {
        assert!(!is_safe_sql("tables(); drop table ticks"));
        assert!(!is_safe_sql("tables() ; select 1"));
    }

    #[test]
    fn test_func_with_banned_word_rejected() {
        // A banned mutator after an allowed func still trips the whole-word
        // scan.
        assert!(!is_safe_sql("tables() delete"));
        assert!(!is_safe_sql("columns('t') drop"));
    }

    #[test]
    fn test_insert_still_rejected() {
        assert!(!is_safe_sql("insert into t values(1)"));
    }

    #[test]
    fn test_front_back_gate_byte_identical() {
        // The Rust port makes the legacy front/back byte-parity STRUCTURAL:
        // the front calls the back's `is_safe_sql` directly. This ported
        // test keeps the corpus exercised through both call paths and pins
        // the shared verdicts against the oracle (front == back on ALL 89
        // oracle corpus entries, w3-oracle.json).
        assert_eq!(back::SQL_ALLOWED_FUNCS.len(), 11);
        let mut corpus: Vec<(String, bool)> = sql_corpus();
        for fun in back::SQL_ALLOWED_FUNCS {
            corpus.push((format!("{fun}()"), true));
        }
        corpus.push(("columns('ticks')".to_string(), true));
        corpus.push(("tables(); drop table ticks".to_string(), false));
        corpus.push(("evil_func()".to_string(), false));
        corpus.push(("tables() delete".to_string(), false));
        // Wave-28 (OBS-H8/API-H4): dangerous QuestDB functions banned everywhere.
        corpus.push(("flush_query_cache()".to_string(), false));
        corpus.push(("select flush_query_cache()".to_string(), false));
        corpus.push(("select * from long_sequence(1000000)".to_string(), false));
        corpus.push((
            "select * from read_parquet('/etc/passwd')".to_string(),
            false,
        ));
        corpus.push(("select * from parquet_metadata('x')".to_string(), false));
        corpus.push((
            r#"SELECT 1 AS "'", flush_query_cache(), 1 AS "'""#.to_string(),
            false,
        ));
        corpus.push(("select touch(select * from ticks)".to_string(), false));
        for (q, expected) in corpus {
            assert_eq!(is_safe_sql(&q), back::is_safe_sql(&q), "{q}");
            assert_eq!(is_safe_sql(&q), expected, "{q}");
        }
    }

    // ---- Signing (legacy: 7 tests) ----

    #[test]
    fn test_mint_verify_roundtrip() {
        let now = now_epoch();
        let tok = mint_signed(SECRET, "qdblink", now + 90);
        assert!(verify_signed(SECRET, "qdblink", &tok, now));
        // Wire-contract vectors DERIVED FROM THE LEGACY ORACLE
        // (w3-oracle.json `hmac`, the legacy runtime run of the original handler —
        // the operator-control MINT side must byte-match these).
        assert_eq!(
            mint_signed(SECRET, "qdblink", 1_780_000_090),
            "1780000090.1423f6c5aaf7e2cda2d63d92fd2562294af392c19d9f641f2217ad3dd43b1bf4"
        );
        assert_eq!(
            mint_signed(SECRET, "qdbsess", 1_780_000_090),
            "1780000090.171b2270b189ea49c7b193770a29e53060875890913811aa5d478ebc2506c77e"
        );
        assert_eq!(
            mint_signed("s3cret-token", "qdblink", 1_780_000_090),
            "1780000090.643a1010a7594e457633d6a2ba7f0e31dd84efbb8b0bf4191a1b5bed07caa163"
        );
    }

    #[test]
    fn test_expired_token_rejected() {
        let now = now_epoch();
        let tok = mint_signed(SECRET, "qdblink", now - 1);
        assert!(!verify_signed(SECRET, "qdblink", &tok, now));
    }

    #[test]
    fn test_forged_hmac_rejected() {
        let now = now_epoch();
        let tok = mint_signed("some-other-secret", "qdblink", now + 90);
        assert!(!verify_signed(SECRET, "qdblink", &tok, now));
    }

    #[test]
    fn test_wrong_prefix_rejected() {
        // A session cookie can never be replayed as a link token (domain
        // separation).
        let now = now_epoch();
        let tok = mint_signed(SECRET, "qdbsess", now + 90);
        assert!(!verify_signed(SECRET, "qdblink", &tok, now));
    }

    #[test]
    fn test_garbage_and_empty_rejected() {
        let now = now_epoch();
        for bad in [
            "",
            "garbage",
            "abc.def",
            "12345",
            "99999999999999999999.x",
            ".",
            "1e9.aa",
        ] {
            assert!(!verify_signed(SECRET, "qdblink", bad, now), "{bad}");
        }
    }

    #[test]
    fn test_no_secret_rejects_everything() {
        let now = now_epoch();
        let tok = mint_signed(SECRET, "qdblink", now + 90);
        assert!(!verify_signed("", "qdblink", &tok, now));
    }

    #[test]
    fn test_constant_time_compare_used() {
        // The ratchet the brief demands: every secret compare goes through
        // the constant-time helper — token/cookie verify AND the two direct
        // key compares (Bearer + login POST). The legacy runtime asserted
        // `hmac.compare_digest` in the source of _verify_signed /
        // _authenticated / lambda_handler; here the source-scan pins
        // `ct_eq(` at all three sites (production region only) and the
        // helper's constant-time core.
        let src = include_str!("qdb_console_front.rs");
        let prod = src.split("#[cfg(test)]").next().unwrap_or("");
        assert!(prod.contains("verify_slices_are_equal"), "ct core missing");
        let ct_call_sites = prod.matches("ct_eq(").count();
        // 1 definition + verify_signed + authenticated + login POST.
        assert!(
            ct_call_sites >= 4,
            "expected >=4 ct_eq occurrences in production region, got {ct_call_sites}"
        );
    }

    // ---- AuthFlow (legacy: 14 tests) ----

    #[tokio::test]
    async fn test_unauthenticated_get_returns_login_page() {
        let mut deps = FakeDeps::new();
        let r = run(&event("GET", "/", None), &mut deps).await;
        assert_eq!(status_of(&r), 401);
        assert!(body_str(&r).contains("device key"));
        assert!(!body_str(&r).contains(SECRET)); // never echo the secret
    }

    #[tokio::test]
    async fn test_open_with_valid_token_sets_cookie_and_redirects() {
        let mut deps = FakeDeps::new();
        let tok = mint_signed(SECRET, "qdblink", now_epoch() + 90);
        let r = run(
            &event("GET", "/open", Some(&[("tok", tok.as_str())])),
            &mut deps,
        )
        .await;
        assert_eq!(status_of(&r), 302);
        assert_eq!(r["headers"]["location"], json!("/"));
        let cookie = r["cookies"][0].as_str().unwrap_or("");
        assert!(cookie.contains("qdb_sess="));
        assert!(cookie.contains("HttpOnly"));
        assert!(cookie.contains("Secure"));
        assert!(cookie.contains("SameSite=Lax"));
        assert!(cookie.contains(&format!("Max-Age={SESSION_TTL_SECS}")));
    }

    #[tokio::test]
    async fn test_open_with_expired_token_401() {
        let mut deps = FakeDeps::new();
        let tok = mint_signed(SECRET, "qdblink", now_epoch() - 5);
        let r = run(
            &event("GET", "/open", Some(&[("tok", tok.as_str())])),
            &mut deps,
        )
        .await;
        assert_eq!(status_of(&r), 401);
    }

    #[tokio::test]
    async fn test_open_with_forged_token_401() {
        let mut deps = FakeDeps::new();
        let tok = mint_signed("attacker-secret", "qdblink", now_epoch() + 90);
        let r = run(
            &event("GET", "/open", Some(&[("tok", tok.as_str())])),
            &mut deps,
        )
        .await;
        assert_eq!(status_of(&r), 401);
    }

    #[tokio::test]
    async fn test_open_with_garbage_token_401() {
        let mut deps = FakeDeps::new();
        let r = run(&event("GET", "/open", Some(&[("tok", "zzz")])), &mut deps).await;
        assert_eq!(status_of(&r), 401);
    }

    #[tokio::test]
    async fn test_valid_session_cookie_authenticates() {
        let mut deps = FakeDeps::new();
        let sess = mint_signed(SECRET, "qdbsess", now_epoch() + 3600);
        let cookie = format!("qdb_sess={sess}");
        let ev = event_full(
            "GET",
            "/",
            None,
            None,
            Some(&[cookie.as_str()]),
            None,
            false,
        );
        let r = run(&ev, &mut deps).await;
        assert_eq!(status_of(&r), 200); // forwarded to (fake) back
    }

    #[tokio::test]
    async fn test_expired_cookie_rejected() {
        let mut deps = FakeDeps::new();
        let sess = mint_signed(SECRET, "qdbsess", now_epoch() - 5);
        let cookie = format!("qdb_sess={sess}");
        let ev = event_full(
            "GET",
            "/",
            None,
            None,
            Some(&[cookie.as_str()]),
            None,
            false,
        );
        let r = run(&ev, &mut deps).await;
        assert_eq!(status_of(&r), 401);
    }

    #[tokio::test]
    async fn test_forged_cookie_rejected() {
        let mut deps = FakeDeps::new();
        let sess = mint_signed("attacker", "qdbsess", now_epoch() + 3600);
        let cookie = format!("qdb_sess={sess}");
        let ev = event_full(
            "GET",
            "/",
            None,
            None,
            Some(&[cookie.as_str()]),
            None,
            false,
        );
        let r = run(&ev, &mut deps).await;
        assert_eq!(status_of(&r), 401);
    }

    #[tokio::test]
    async fn test_bearer_right_key_authorized() {
        let mut deps = FakeDeps::new();
        let ev = event_full("GET", "/", None, Some(&bearer()), None, None, false);
        let r = run(&ev, &mut deps).await;
        assert_eq!(status_of(&r), 200);
    }

    #[tokio::test]
    async fn test_bearer_wrong_key_rejected() {
        let mut deps = FakeDeps::new();
        let ev = event_full(
            "GET",
            "/",
            None,
            Some(&[("authorization", "Bearer nope")]),
            None,
            None,
            false,
        );
        let r = run(&ev, &mut deps).await;
        assert_eq!(status_of(&r), 401);
    }

    #[tokio::test]
    async fn test_login_post_right_key_sets_cookie() {
        let mut deps = FakeDeps::new();
        let body = legacy_urlencode(&[("key".to_string(), SECRET.to_string())]);
        let ev = event_full(
            "POST",
            "/login",
            None,
            Some(&[("content-type", "application/x-www-form-urlencoded")]),
            None,
            Some(&body),
            false,
        );
        let r = run(&ev, &mut deps).await;
        assert_eq!(status_of(&r), 302);
        assert!(r["cookies"][0].as_str().unwrap_or("").contains("qdb_sess="));
    }

    #[tokio::test]
    async fn test_login_post_wrong_key_401() {
        let mut deps = FakeDeps::new();
        let body = legacy_urlencode(&[("key".to_string(), "wrong".to_string())]);
        let ev = event_full("POST", "/login", None, None, None, Some(&body), false);
        let r = run(&ev, &mut deps).await;
        assert_eq!(status_of(&r), 401);
        assert!(body_str(&r).contains("wrong key"));
    }

    #[tokio::test]
    async fn test_login_post_base64_body_json() {
        let mut deps = FakeDeps::new();
        let json_body = serde_json::to_string(&json!({"key": SECRET})).unwrap_or_default();
        let b64 = base64::engine::general_purpose::STANDARD.encode(json_body.as_bytes());
        let ev = event_full(
            "POST",
            "/login",
            None,
            Some(&[("content-type", "application/json")]),
            None,
            Some(&b64),
            true,
        );
        let r = run(&ev, &mut deps).await;
        assert_eq!(status_of(&r), 302);
    }

    #[tokio::test]
    async fn test_no_secret_configured_denies_all() {
        let mut deps = FakeDeps::new();
        deps.secret = String::new();
        let ev = event_full("GET", "/", None, Some(&bearer()), None, None, false);
        let r = run(&ev, &mut deps).await;
        assert_eq!(status_of(&r), 401);
        // Even a "valid-looking" open link dies without a secret
        // (fail closed).
        let r = run(&event("GET", "/open", Some(&[("tok", "1.a")])), &mut deps).await;
        assert_eq!(status_of(&r), 401);
    }

    // ---- PathMethodGate (legacy: 16 tests) ----

    #[tokio::test]
    async fn test_imp_path_403() {
        let mut deps = FakeDeps::new();
        let ev = event_full("GET", "/imp", None, Some(&bearer()), None, None, false);
        let r = run(&ev, &mut deps).await;
        assert_eq!(status_of(&r), 403);
        assert!(deps.back_calls.is_empty()); // never forwarded
    }

    #[tokio::test]
    async fn test_path_traversal_confusion_denied() {
        // FIX 1: none of these may reach the classifier / SQL gate / back.
        type Case<'a> = (&'a str, Option<&'a [(&'a str, &'a str)]>);
        let cases: [Case<'_>; 5] = [
            ("/assets/../exec", Some(&[("query", "drop table ticks")])),
            ("/exec/../imp", None),
            ("/index.html/../exec", Some(&[("query", "select 1")])),
            ("/assets//app.js", None),
            ("/assets/\\..\\exec", None),
        ];
        for (path, qs) in cases {
            let mut deps = FakeDeps::new();
            let ev = event_full("GET", path, qs, Some(&bearer()), None, None, false);
            let r = run(&ev, &mut deps).await;
            assert_eq!(status_of(&r), 403, "{path}");
            assert!(deps.back_calls.is_empty(), "{path}");
        }
    }

    #[tokio::test]
    async fn test_encoded_traversal_denied() {
        // %2e%2e%2fexec, %2f, %5c encoded separators — rejected on the raw
        // form.
        for path in [
            "/%2e%2e%2fexec",
            "/assets/%2e%2e/exec",
            "/%2fexec",
            "/a%5c..%5cexec",
        ] {
            let mut deps = FakeDeps::new();
            let ev = event_full(
                "GET",
                path,
                Some(&[("query", "drop table ticks")]),
                Some(&bearer()),
                None,
                None,
                false,
            );
            let r = run(&ev, &mut deps).await;
            assert_eq!(status_of(&r), 403, "{path}");
            assert!(deps.back_calls.is_empty(), "{path}");
        }
    }

    #[tokio::test]
    async fn test_static_path_does_not_execute_sql() {
        // FIX 1: `?query=...` on a static path must NOT be forwarded to
        // QuestDB.
        let mut deps = FakeDeps::new();
        let ev = event_full(
            "GET",
            "/index.html",
            Some(&[("query", "drop table ticks"), ("v", "9")]),
            Some(&bearer()),
            None,
            None,
            false,
        );
        let r = run(&ev, &mut deps).await;
        assert_eq!(status_of(&r), 200);
        assert_eq!(deps.back_calls[0]["path"], json!("/index.html"));
        let raw = deps.back_calls[0]["rawQuery"].as_str().unwrap_or("");
        let fwd: Vec<(String, String)> = form_urlencoded::parse(raw.as_bytes())
            .into_owned()
            .collect();
        assert!(!fwd.iter().any(|(k, _)| k == "query")); // never smuggled
        assert!(fwd.contains(&("v".to_string(), "9".to_string()))); // whitelisted survives
    }

    #[tokio::test]
    async fn test_chk_forwards_only_whitelisted_params() {
        let mut deps = FakeDeps::new();
        let ev = event_full(
            "GET",
            "/chk",
            Some(&[("f", "json"), ("j", "ticks"), ("query", "drop table ticks")]),
            Some(&bearer()),
            None,
            None,
            false,
        );
        let r = run(&ev, &mut deps).await;
        assert_eq!(status_of(&r), 200);
        let raw = deps.back_calls[0]["rawQuery"]
            .as_str()
            .unwrap_or("")
            .to_string();
        let fwd: Vec<(String, String)> = form_urlencoded::parse(raw.as_bytes())
            .into_owned()
            .collect();
        assert!(fwd.contains(&("f".to_string(), "json".to_string())));
        assert!(fwd.contains(&("j".to_string(), "ticks".to_string())));
        assert!(!fwd.iter().any(|(k, _)| k == "query"));
        // Oracle byte-vector for this exact whitelist forward
        // (w3-oracle.json `static_q`).
        assert_eq!(
            build_static_query(&{
                let mut m = Map::new();
                m.insert("f".to_string(), json!("json"));
                m.insert("j".to_string(), json!("ticks"));
                m.insert("v".to_string(), json!("9"));
                m.insert("query".to_string(), json!("drop table ticks"));
                m
            }),
            "f=json&j=ticks&v=9"
        );
    }

    #[tokio::test]
    async fn test_post_exec_405() {
        let mut deps = FakeDeps::new();
        let ev = event_full(
            "POST",
            "/exec",
            Some(&[("query", "select 1")]),
            Some(&bearer()),
            None,
            None,
            false,
        );
        let r = run(&ev, &mut deps).await;
        assert_eq!(status_of(&r), 405);
        assert!(deps.back_calls.is_empty());
    }

    #[tokio::test]
    async fn test_unknown_path_403() {
        let mut deps = FakeDeps::new();
        let ev = event_full(
            "GET",
            "/api/thing",
            None,
            Some(&bearer()),
            None,
            None,
            false,
        );
        let r = run(&ev, &mut deps).await;
        assert_eq!(status_of(&r), 403);
    }

    #[tokio::test]
    async fn test_settings_write_405() {
        let mut deps = FakeDeps::new();
        let ev = event_full("PUT", "/settings", None, Some(&bearer()), None, None, false);
        let r = run(&ev, &mut deps).await;
        assert_eq!(status_of(&r), 405);
    }

    #[tokio::test]
    async fn test_assets_forwarded() {
        let mut deps = FakeDeps::new();
        let ev = event_full(
            "GET",
            "/assets/app.js",
            None,
            Some(&bearer()),
            None,
            None,
            false,
        );
        let r = run(&ev, &mut deps).await;
        assert_eq!(status_of(&r), 200);
        assert_eq!(deps.back_calls[0]["path"], json!("/assets/app.js"));
    }

    #[tokio::test]
    async fn test_chk_forwarded() {
        let mut deps = FakeDeps::new();
        let ev = event_full(
            "GET",
            "/chk",
            Some(&[("f", "json"), ("j", "ticks")]),
            Some(&bearer()),
            None,
            None,
            false,
        );
        let r = run(&ev, &mut deps).await;
        assert_eq!(status_of(&r), 200);
        assert_eq!(deps.back_calls[0]["path"], json!("/chk"));
    }

    #[tokio::test]
    async fn test_exec_without_query_400() {
        let mut deps = FakeDeps::new();
        let ev = event_full("GET", "/exec", None, Some(&bearer()), None, None, false);
        let r = run(&ev, &mut deps).await;
        assert_eq!(status_of(&r), 400);
        assert!(body_str(&r).contains("missing query"));
    }

    #[tokio::test]
    async fn test_exec_mutator_400_questdb_shaped() {
        let mut deps = FakeDeps::new();
        let ev = event_full(
            "GET",
            "/exec",
            Some(&[("query", "drop table ticks")]),
            Some(&bearer()),
            None,
            None,
            false,
        );
        let r = run(&ev, &mut deps).await;
        assert_eq!(status_of(&r), 400);
        let body: Value = serde_json::from_str(&body_str(&r)).unwrap_or_default();
        // QuestDB /exec error JSON shape so the console UI renders it.
        let obj = body.as_object().cloned().unwrap_or_default();
        let mut keys: Vec<&str> = obj.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["error", "position", "query"]);
        assert!(
            obj["error"]
                .as_str()
                .unwrap_or("")
                .contains("read-only console")
        );
        assert!(deps.back_calls.is_empty());
    }

    #[tokio::test]
    async fn test_exec_overlength_query_400() {
        let mut deps = FakeDeps::new();
        let q = format!("select {}", "1,".repeat(MAX_SQL_LEN));
        let ev = event_full(
            "GET",
            "/exec",
            Some(&[("query", q.as_str())]),
            Some(&bearer()),
            None,
            None,
            false,
        );
        let r = run(&ev, &mut deps).await;
        assert_eq!(status_of(&r), 400);
        let body: Value = serde_json::from_str(&body_str(&r)).unwrap_or_default();
        assert!(body["error"].as_str().unwrap_or("").contains("too long"));
    }

    #[tokio::test]
    async fn test_exec_forwards_capped_query_and_whitelisted_params_only() {
        let mut deps = FakeDeps::new();
        let ev = event_full(
            "GET",
            "/exec",
            Some(&[
                ("query", "select * from ticks"),
                ("count", "true"),
                ("evil", "1"),
            ]),
            Some(&bearer()),
            None,
            None,
            false,
        );
        let r = run(&ev, &mut deps).await;
        assert_eq!(status_of(&r), 200);
        let raw = deps.back_calls[0]["rawQuery"]
            .as_str()
            .unwrap_or("")
            .to_string();
        let fwd: Vec<(String, String)> = form_urlencoded::parse(raw.as_bytes())
            .into_owned()
            .collect();
        assert!(fwd.contains(&(
            "query".to_string(),
            "select * from ticks LIMIT 1000".to_string()
        )));
        assert!(fwd.contains(&("count".to_string(), "true".to_string())));
        assert!(fwd.contains(&("limit".to_string(), SQL_MAX_ROWS.to_string())));
        assert!(!fwd.iter().any(|(k, _)| k == "evil"));
        // Wave-32 W32-A5-02: /exec without an explicit limit injects &limit=1000
        // alongside the SQL LIMIT clause for belt-and-braces row capping.
        assert_eq!(
            raw,
            "query=select+%2A+from+ticks+LIMIT+1000&count=true&limit=1000"
        );
    }

    #[tokio::test]
    async fn test_exec_limit_param_clamped() {
        let mut deps = FakeDeps::new();
        let ev = event_full(
            "GET",
            "/exec",
            Some(&[("query", "show tables"), ("limit", "0,999999")]),
            Some(&bearer()),
            None,
            None,
            false,
        );
        run(&ev, &mut deps).await;
        let raw = deps.back_calls[0]["rawQuery"]
            .as_str()
            .unwrap_or("")
            .to_string();
        let fwd: Vec<(String, String)> = form_urlencoded::parse(raw.as_bytes())
            .into_owned()
            .collect();
        assert!(fwd.contains(&("limit".to_string(), "0,1000".to_string())));
        // Oracle byte-vector (w3-oracle.json `build_sql.exec_clamped`).
        assert_eq!(raw, "query=show+tables&limit=0%2C1000");
    }

    #[tokio::test]
    async fn test_exp_gets_belt_and_braces_limit() {
        let mut deps = FakeDeps::new();
        let ev = event_full(
            "GET",
            "/exp",
            Some(&[("query", "show tables")]),
            Some(&bearer()),
            None,
            None,
            false,
        );
        run(&ev, &mut deps).await;
        let raw = deps.back_calls[0]["rawQuery"]
            .as_str()
            .unwrap_or("")
            .to_string();
        let fwd: Vec<(String, String)> = form_urlencoded::parse(raw.as_bytes())
            .into_owned()
            .collect();
        assert!(fwd.contains(&("limit".to_string(), "1000".to_string())));
        // Oracle byte-vector (w3-oracle.json `build_sql.exp_default_limit`).
        assert_eq!(raw, "query=show+tables&limit=1000");
    }

    // ---- RelayPlumbing (legacy: 9 tests) ----

    #[tokio::test]
    async fn test_binary_base64_passthrough_preserves_headers() {
        let blob = base64::engine::general_purpose::STANDARD.encode(b"\x1f\x8b\x00binary");
        let blob_out = blob.clone();
        let mut deps = FakeDeps::with_back(move |_p| {
            json!({
                "status": 200,
                "headers": {
                    "content-type": "font/woff2",
                    "content-encoding": "gzip",
                    "cache-control": "max-age=60",
                },
                "body_b64": blob_out,
            })
        });
        let ev = event_full(
            "GET",
            "/assets/font.woff2",
            None,
            Some(&bearer()),
            None,
            None,
            false,
        );
        let r = run(&ev, &mut deps).await;
        assert_eq!(status_of(&r), 200);
        assert_eq!(r["isBase64Encoded"], json!(true));
        assert_eq!(r["body"], json!(blob));
        assert_eq!(r["headers"]["content-type"], json!("font/woff2"));
        assert_eq!(r["headers"]["content-encoding"], json!("gzip"));
        assert_eq!(r["headers"]["cache-control"], json!("max-age=60"));
    }

    #[tokio::test]
    async fn test_oversize_body_502() {
        let mut deps = FakeDeps::with_back(|_p| json!({"err": "too_large"}));
        let ev = event_full("GET", "/", None, Some(&bearer()), None, None, false);
        let r = run(&ev, &mut deps).await;
        assert_eq!(status_of(&r), 502);
        let body: Value = serde_json::from_str(&body_str(&r)).unwrap_or_default();
        assert!(body["error"].as_str().unwrap_or("").contains("too large"));
    }

    #[tokio::test]
    async fn test_box_unreachable_503_honest_offline_message() {
        let mut deps = FakeDeps::with_back(|_p| json!({"err": "box_unreachable"}));
        let ev = event_full("GET", "/", None, Some(&bearer()), None, None, false);
        let r = run(&ev, &mut deps).await;
        assert_eq!(status_of(&r), 503);
        let body: Value = serde_json::from_str(&body_str(&r)).unwrap_or_default();
        let msg = body["error"].as_str().unwrap_or("");
        assert!(msg.contains("offline"));
        assert!(msg.contains("08:30"));
        // Stronger than the legacy substring asserts: the full oracle
        // message (w3-oracle.json `offline_msg`, en/em dashes included).
        assert_eq!(msg, OFFLINE_MSG);
    }

    #[tokio::test]
    async fn test_regression_relay_failure_is_not_reported_as_box_offline() {
        for code in [
            "back_not_configured",
            "back_invoke_failed",
            "back_function_error",
            "denied",
        ] {
            let mut deps = FakeDeps::with_back(move |_p| json!({"err": code}));
            let ev = event_full("GET", "/", None, Some(&bearer()), None, None, false);
            let r = run(&ev, &mut deps).await;
            assert_eq!(status_of(&r), 503, "{code}");
            let body: Value = serde_json::from_str(&body_str(&r)).unwrap_or_default();
            assert_eq!(body["error"], json!(RELAY_FAILED_MSG), "{code}");
        }
        assert!(!RELAY_FAILED_MSG.contains("offline"));
    }

    #[tokio::test]
    async fn test_regression_unreadable_key_store_is_not_reported_as_a_wrong_key() {
        let mut deps = FakeDeps::new();
        deps.secret.clear();
        let body = legacy_urlencode(&[("key".to_string(), SECRET.to_string())]);
        for ev in [
            event_full("POST", "/login", None, None, None, Some(&body), false),
            event("GET", "/open", Some(&[("tok", "1.a")])),
            event("GET", "/", None),
        ] {
            let r = run(&ev, &mut deps).await;
            assert_eq!(status_of(&r), 401); // still nobody gets in
            assert!(body_str(&r).contains(KEY_STORE_MSG));
            assert!(!body_str(&r).contains("wrong key"));
        }
        assert!(deps.back_calls.is_empty());
        assert_eq!(deps.auth_failures.tracked_sources(), 0);
    }

    /// After a key rotation an open tab still sends the cookie the old key
    /// signed. The first refusal deletes it, so the tab cannot reach the limit
    /// that would also refuse the new key.
    #[tokio::test]
    async fn test_regression_stale_cookie_after_a_key_rotation_is_deleted_on_the_first_401() {
        let mut deps = FakeDeps::new();
        let old = mint_signed("the-key-before-rotation", "qdbsess", now_epoch() + 3600);
        let cookie = format!("qdb_sess={old}");
        let with_cookies = |c: &[&str]| event_full("GET", "/chk", None, None, Some(c), None, false);

        let r = run(&with_cookies(&[cookie.as_str()]), &mut deps).await;
        assert_eq!(status_of(&r), 401);
        let cleared = r["cookies"][0].as_str().unwrap_or("").to_string();
        assert!(cleared.starts_with("qdb_sess=;"), "{cleared}");
        assert!(cleared.contains("Max-Age=0"), "{cleared}");
        assert!(cleared.contains("Path=/;"), "{cleared}");

        // The browser drops it: the tab's later requests carry no credential.
        for _ in 0..(AUTH_FAILURE_LIMIT * 2) {
            let r = run(&with_cookies(&[]), &mut deps).await;
            assert_eq!(status_of(&r), 401);
            assert!(r.get("cookies").is_none());
        }
        let body = legacy_urlencode(&[("key".to_string(), SECRET.to_string())]);
        let login = event_full("POST", "/login", None, None, None, Some(&body), false);
        assert_eq!(status_of(&run(&login, &mut deps).await), 302);

        // An expired cookie of the current key is left to the browser.
        let expired = mint_signed(SECRET, "qdbsess", now_epoch() - 5);
        let cookie = format!("qdb_sess={expired}");
        let r = run(&with_cookies(&[cookie.as_str()]), &mut deps).await;
        assert!(r.get("cookies").is_none());
    }

    /// 2026-12-24: for up to a minute after a rotation a container holding the
    /// old key refused the new one on every route and deleted a good cookie.
    #[tokio::test]
    async fn test_regression_the_new_key_works_at_once_after_a_rotation() {
        let mut deps = FakeDeps::new();
        deps.secret = "the-key-before-rotation".to_string();
        deps.newer_secret = Some(SECRET.to_string());

        let body = legacy_urlencode(&[("key".to_string(), SECRET.to_string())]);
        let login = event_full("POST", "/login", None, None, None, Some(&body), false);
        let r = run(&login, &mut deps).await;
        assert_eq!(status_of(&r), 302);
        // The cookie it hands out is signed with the new key.
        let set = r["cookies"][0].as_str().unwrap_or("").to_string();
        let value = set["qdb_sess=".len()..].split(';').next().unwrap_or("");
        assert!(verify_signed(SECRET, "qdbsess", value, now_epoch()));

        let tok = mint_signed(SECRET, "qdblink", now_epoch() + 60);
        let open = event("GET", "/open", Some(&[("tok", tok.as_str())]));
        assert_eq!(status_of(&run(&open, &mut deps).await), 302);

        let cookie = format!(
            "qdb_sess={}",
            mint_signed(SECRET, "qdbsess", now_epoch() + 3600)
        );
        let chk = event_full(
            "GET",
            "/chk",
            None,
            None,
            Some(&[cookie.as_str()]),
            None,
            false,
        );
        let r = run(&chk, &mut deps).await;
        assert_eq!(status_of(&r), 200);
        assert!(r.get("cookies").is_none());
        assert_eq!(deps.auth_failures.tracked_sources(), 0);

        // A key that matches neither is still refused and still counted.
        let body = legacy_urlencode(&[("key".to_string(), "a-guess".to_string())]);
        let login = event_full("POST", "/login", None, None, None, Some(&body), false);
        assert_eq!(status_of(&run(&login, &mut deps).await), 401);
        assert_eq!(deps.auth_failures.tracked_sources(), 1);
    }

    #[tokio::test]
    async fn test_regression_request_log_says_who_asked_how_long_and_what_came_back() {
        let captured = crate::test_support::Captured::default();
        let writer = captured.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .with_writer(move || writer.clone())
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);

        let sess = mint_signed(SECRET, "qdbsess", now_epoch() + 3600);
        let cookie = format!("qdb_sess={sess}");
        let query = format!("SELECT {} FROM ticks LIMIT 5", "a,".repeat(150) + "b");
        let mut ev = event_full(
            "GET",
            "/exec",
            Some(&[("query", query.as_str())]),
            None,
            Some(&[cookie.as_str()]),
            None,
            false,
        );
        ev["requestContext"]["http"]["sourceIp"] = json!("203.0.113.7");
        let mut deps = FakeDeps::new();
        assert_eq!(status_of(&run(&ev, &mut deps).await), 200);

        let log = captured.text();
        for want in [
            "source_ip=203.0.113.7".to_string(),
            format!("session={}", log_digest(&sess)),
            "elapsed_ms=".to_string(),
            "relayed_bytes=3".to_string(), // "ok", base64 padded
            "sql_digest=".to_string(),
        ] {
            assert!(log.contains(&want), "{want} missing: {log}");
        }
        let chars = log
            .split("sql_chars=")
            .nth(1)
            .and_then(|t| t.split_whitespace().next())
            .and_then(|t| t.parse::<usize>().ok())
            .unwrap_or(0);
        assert!(chars >= query.chars().count(), "{log}");
        assert!(!log.contains(&sess), "the cookie itself must not be logged");
        assert!(!log.contains(SECRET));

        // A relay failure names its code; a wrong key names its address.
        let mut deps = FakeDeps::with_back(|_p| json!({"err": "back_invoke_failed"}));
        assert_eq!(status_of(&run(&ev, &mut deps).await), 503);
        let mut wrong = event_full("POST", "/login", None, None, None, Some("key=no"), false);
        wrong["requestContext"]["http"]["sourceIp"] = json!("203.0.113.8");
        assert_eq!(status_of(&run(&wrong, &mut deps).await), 401);
        let log = captured.text();
        assert!(log.contains("back_err=\"back_invoke_failed\""), "{log}");
        assert!(log.contains("source_ip=203.0.113.8"), "{log}");
    }

    #[tokio::test]
    async fn test_shell_get_authed_forwards_to_back_root() {
        // B4: the console SHELL (GET /) reaches the back with path "/" so
        // the back can apply the identity + Connection:close framing fix.
        let mut deps = FakeDeps::new();
        let ev = event_full("GET", "/", None, Some(&bearer()), None, None, false);
        let r = run(&ev, &mut deps).await;
        assert_eq!(status_of(&r), 200);
        assert_eq!(deps.back_calls[0]["path"], json!("/"));
    }

    #[tokio::test]
    async fn test_upstream_timeout_maps_to_504_not_503() {
        // B4 r2 diagnostic honesty: a reachable-but-slow box is a 504
        // gateway timeout, distinct from the 503 offline path (genuine
        // refusal).
        let mut deps = FakeDeps::with_back(|_p| json!({"err": "upstream_timeout"}));
        let ev = event_full("GET", "/", None, Some(&bearer()), None, None, false);
        let r = run(&ev, &mut deps).await;
        assert_eq!(status_of(&r), 504);
        let body: Value = serde_json::from_str(&body_str(&r)).unwrap_or_default();
        let msg = body["error"].as_str().unwrap_or("");
        assert!(msg.contains("slow"));
        assert!(!msg.contains("offline"));
    }

    #[test]
    // The legacy test pins the CONSTANT itself — a constant assertion is
    // the point (ratchet on the cap value), so the lint is waived here.
    #[allow(clippy::assertions_on_constants)]
    fn test_body_cap_constant_within_6mib_envelope() {
        // FIX 2: base64(cap) + JSON must stay under Lambda's 6 MiB
        // response.
        assert!(MAX_BODY_BYTES <= 4_100_000);
    }

    #[tokio::test]
    async fn test_over_cap_back_body_maps_to_502_not_503() {
        // A too_large from the back is a 502, never the 503 offline path.
        let mut deps = FakeDeps::with_back(|_p| json!({"err": "too_large"}));
        let ev = event_full("GET", "/", None, Some(&bearer()), None, None, false);
        let r = run(&ev, &mut deps).await;
        assert_eq!(status_of(&r), 502);
        // And an over-sized base64 body_b64 from a (mis)reporting back →
        // 502.
        let big = "A".repeat(MAX_BODY_BYTES * 4 / 3 + 100);
        let mut deps =
            FakeDeps::with_back(move |_p| json!({"status": 200, "headers": {}, "body_b64": big}));
        let ev = event_full("GET", "/", None, Some(&bearer()), None, None, false);
        let r = run(&ev, &mut deps).await;
        assert_eq!(status_of(&r), 502);
    }

    #[tokio::test]
    async fn test_relay_forwards_location_on_3xx() {
        // B4 r3 defense-in-depth: the back relays a 3xx BODY-LESS (status +
        // Location) — the front must forward `location` so the browser can
        // follow to /index.html. FAILED on the legacy r2 bytes (the _relay
        // header tuple dropped `location`).
        let mut deps = FakeDeps::with_back(|_p| {
            json!({
                "status": 301,
                "headers": {"location": "/index.html"},
                "body_b64": "",
            })
        });
        let ev = event_full("GET", "/", None, Some(&bearer()), None, None, false);
        let r = run(&ev, &mut deps).await;
        assert_eq!(status_of(&r), 301);
        assert_eq!(r["headers"]["location"], json!("/index.html"));
        assert_eq!(r["isBase64Encoded"], json!(true));
    }

    #[tokio::test]
    async fn test_back_status_relayed() {
        let mut deps = FakeDeps::with_back(|_p| {
            json!({
                "status": 400,
                "headers": {"content-type": "application/json"},
                "body_b64": base64::engine::general_purpose::STANDARD.encode(b"{\"error\":\"x\"}"),
            })
        });
        let ev = event_full(
            "GET",
            "/exec",
            Some(&[("query", "select bad_col from ticks")]),
            Some(&bearer()),
            None,
            None,
            false,
        );
        let r = run(&ev, &mut deps).await;
        assert_eq!(status_of(&r), 400);
    }

    // ---- BuildMarker (legacy: 1 test) ----

    #[test]
    fn test_build_marker_present() {
        // Proof-3 ratchet: the deployed-bytes marker exists in BOTH halves
        // of the console pair with the SAME value (the legacy runtime asserted the
        // front marker appears in the back source).
        assert!(QDB_CONSOLE_BUILD.starts_with("b4-qdb-console-"));
        assert_eq!(QDB_CONSOLE_BUILD, back::QDB_CONSOLE_BUILD);
    }

    // ---- Extra (beyond the 61 legacy tests): oracle byte-vectors ----

    #[test]
    fn test_legacy_oracle_vectors() {
        // Byte-equivalence law: every value below was produced by running
        // the legacy runtime on the original handler.py (w3-oracle.json, 2026-07-18).
        fn sha256_hex(s: &str) -> String {
            hex_lower(aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, s.as_bytes()).as_ref())
        }
        // The login template + its three rendered forms.
        assert_eq!(
            sha256_hex(LOGIN_HTML),
            "0277780beac0244207435450edcc62185bfef614c6854e1b256fd08b62478830"
        );
        assert_eq!(
            sha256_hex(
                login_page(401, "")
                    .get("body")
                    .and_then(Value::as_str)
                    .unwrap_or("")
            ),
            "39ec167960b713f43ad83f43228fdd0c68fd939b10590ecf8a0453a214932767"
        );
        assert_eq!(
            sha256_hex(
                login_page(401, "wrong key")
                    .get("body")
                    .and_then(Value::as_str)
                    .unwrap_or("")
            ),
            "69c9b48730a2dfa72cbd1e1cbd1bb072de8f8d35881e43691f17083a37094bbe"
        );
        assert_eq!(
            sha256_hex(
                login_page(401, "link expired — paste your device key instead")
                    .get("body")
                    .and_then(Value::as_str)
                    .unwrap_or("")
            ),
            "63360429ed7592528dcc8733799df59f408ce9c281ca0f1ceff13f4469f109a0"
        );
        // The session cookie wire string at exp = 1780000090.
        let redirect = session_redirect(SECRET, 1_780_000_090 - SESSION_TTL_SECS);
        assert_eq!(
            redirect["cookies"][0],
            json!(
                "qdb_sess=1780000090.171b2270b189ea49c7b193770a29e53060875890913811aa5d478ebc2506c77e; \
                 HttpOnly; Secure; SameSite=Lax; Path=/; Max-Age=43200"
            )
        );
        // The limit-clamp vectors (w3-oracle.json `clamp`).
        for (raw, expected) in [
            ("0,999999", "0,1000"),
            ("5000", "1000"),
            ("10", "10"),
            ("-5", "-5"),
            ("-100000000", "-1000"),
            ("-170141183460469231731687303715884105727,1", "1000"),
            (
                "-170141183460469231731687303715884105727,-1",
                "-170141183460469231731687303715884105727,-170141183460469231731687303715884104727",
            ),
            ("0,-1", "1000"),
            ("abc", "1000"),
            ("3,7", "3,7"),
            ("", "1000"),
        ] {
            assert_eq!(clamp_limit_param(raw), expected, "{raw:?}");
        }
    }

    #[tokio::test]
    async fn auth_failure_guard_throttles_brute_force_and_resets_on_success() {
        let mut deps = FakeDeps::new();
        let t0: i128 = 1_780_000_000;
        let bad_login = |ip: &str| {
            let mut ev = event_full(
                "POST",
                "/login",
                None,
                Some(&[("content-type", "application/json")]),
                None,
                Some(r#"{"key":"wrong-key"}"#),
                false,
            );
            ev["requestContext"] = json!({"http": {"sourceIp": ip}});
            ev
        };

        // 10 bad attempts return 401 and trip lockout.
        for i in 0..AUTH_FAILURE_LIMIT {
            let r = handle_core(&bad_login("203.0.113.9"), t0 + i128::from(i), &mut deps).await;
            assert_eq!(r["statusCode"], json!(401), "attempt {i}");
        }
        // 11th attempt from the same IP is refused with 429 before checking the key.
        let throttled = handle_core(&bad_login("203.0.113.9"), t0 + 20, &mut deps).await;
        assert_eq!(throttled["statusCode"], json!(429));
        assert!(throttled["headers"]["retry-after"].as_str().is_some());

        // Another IP with fewer failures resets cleanly upon a valid login.
        for _ in 0..(AUTH_FAILURE_LIMIT - 1) {
            let r = handle_core(&bad_login("203.0.113.10"), t0, &mut deps).await;
            assert_eq!(r["statusCode"], json!(401));
        }
        let mut ok_login = event_full(
            "POST",
            "/login",
            None,
            Some(&[("content-type", "application/json")]),
            None,
            Some(&format!(r#"{{"key":"{SECRET}"}}"#)),
            false,
        );
        ok_login["requestContext"] = json!({"http": {"sourceIp": "203.0.113.10"}});
        let ok_resp = handle_core(&ok_login, t0 + 1, &mut deps).await;
        assert_eq!(ok_resp["statusCode"], json!(302));
        assert_eq!(
            deps.auth_failures.check("203.0.113.10", (t0 + 2) as i64),
            AuthGate::Allowed
        );

        // Unreadable SSM secret (empty) never locks out an operator IP.
        let mut outage_deps = FakeDeps::new();
        outage_deps.secret.clear();
        for _ in 0..(AUTH_FAILURE_LIMIT + 2) {
            let r = handle_core(&bad_login("203.0.113.11"), t0, &mut outage_deps).await;
            assert_eq!(r["statusCode"], json!(401));
        }
        assert_eq!(outage_deps.auth_failures.tracked_sources(), 0);
    }

    #[tokio::test]
    async fn test_wave28_login_body_cap_and_exec_forces_no_store() {
        let mut deps = FakeDeps::new();
        let t0: i128 = 1_780_000_000;
        let big = "A".repeat(MAX_LOGIN_RAW_BODY_BYTES + 128);
        let ev = event_full(
            "POST",
            "/login",
            None,
            Some(&[("content-type", "application/x-www-form-urlencoded")]),
            None,
            Some(&big),
            false,
        );
        let resp = handle_core(&ev, t0, &mut deps).await;
        assert_eq!(
            resp["statusCode"],
            json!(413),
            "oversized unauthenticated /login body must be refused with 413 pre-decode"
        );

        // Upstream Cache-Control: public on /exec must NEVER overwrite no-store.
        let mut deps2 = FakeDeps::new();
        deps2.back = Box::new(|_| {
            json!({
                "status": 200,
                "headers": {
                    "content-type": "application/json",
                    "cache-control": "public, max-age=86400"
                },
                "body_b64": "e30="
            })
        });
        let exec_ev = event_full(
            "GET",
            "/exec",
            Some(&[("query", "select 1")]),
            Some(&[("authorization", &format!("Bearer {SECRET}"))]),
            None,
            None,
            false,
        );
        let exec_resp = handle_core(&exec_ev, t0, &mut deps2).await;
        assert_eq!(exec_resp["statusCode"], json!(200));
        assert_eq!(
            exec_resp["headers"]["cache-control"],
            json!("no-store"),
            "/exec responses must always retain Cache-Control: no-store"
        );
    }

    #[test]
    fn test_build_sql_raw_query_comprehensive() {
        let make_params = |pairs: &[(&str, Value)]| -> serde_json::Map<String, Value> {
            pairs
                .iter()
                .map(|(k, v)| ((*k).to_string(), v.clone()))
                .collect()
        };

        // 1) Valid query on /exec appends LIMIT, forwards whitelisted params, drops unknown/null.
        let params = make_params(&[
            ("query", json!("SELECT * FROM ticks")),
            ("count", json!("true")),
            ("timings", json!("true")),
            ("nm", json!("")),
            ("explain", Value::Null),
            ("evil_param", json!("injected")),
        ]);
        let (capped, raw) = build_sql_raw_query("/exec", &params).unwrap();
        assert_eq!(capped, "SELECT * FROM ticks LIMIT 1000");
        assert!(
            raw.contains("query=SELECT+%2A+FROM+ticks+LIMIT+1000"),
            "{raw}"
        );
        assert!(raw.contains("&count=true"), "{raw}");
        assert!(raw.contains("&timings=true"), "{raw}");
        assert!(raw.contains("&nm="), "{raw}");
        assert!(
            !raw.contains("explain="),
            "null param must be omitted: {raw}"
        );
        assert!(
            !raw.contains("evil_param"),
            "unknown param must be dropped: {raw}"
        );
        assert!(
            raw.ends_with(&format!("&limit={SQL_MAX_ROWS}")),
            "/exec without limit param must append limit={SQL_MAX_ROWS}: {raw}"
        );

        // 2) Missing limit param on /exp injects limit=SQL_MAX_ROWS.
        let exp_params = make_params(&[("query", json!("SELECT 1"))]);
        let (capped_exp, raw_exp) = build_sql_raw_query("/exp", &exp_params).unwrap();
        assert_eq!(capped_exp, "SELECT 1 LIMIT 1000");
        assert!(
            raw_exp.ends_with(&format!("&limit={SQL_MAX_ROWS}")),
            "/exp without limit must append limit={SQL_MAX_ROWS}: {raw_exp}"
        );

        // 3) Explicit limit param is clamped when oversized and preserved when within cap.
        let small_limit = make_params(&[("query", json!("SELECT 1")), ("limit", json!("25"))]);
        let (_, raw_small) = build_sql_raw_query("/exp", &small_limit).unwrap();
        assert!(raw_small.contains("&limit=25"), "{raw_small}");

        let huge_limit = make_params(&[
            ("query", json!("SELECT 1 LIMIT 999999")),
            ("limit", json!("999999")),
        ]);
        let (capped_huge, raw_huge) = build_sql_raw_query("/exec", &huge_limit).unwrap();
        assert_eq!(capped_huge, "SELECT 1 LIMIT 1000");
        assert!(raw_huge.contains("&limit=1000"), "{raw_huge}");

        // 4) Missing / whitespace-only query returns 400.
        for empty_params in [
            make_params(&[]),
            make_params(&[("query", json!("   "))]),
            make_params(&[("query", Value::Null)]),
        ] {
            let err = build_sql_raw_query("/exec", &empty_params).unwrap_err();
            assert_eq!(err["statusCode"], json!(400));
            let body: Value = serde_json::from_str(err["body"].as_str().unwrap()).unwrap();
            assert_eq!(body["error"], "missing query parameter");
        }

        // 5) Oversized query (> MAX_SQL_LEN chars) returns 400 with 200-char truncated echo.
        let over_q = format!("SELECT '{}'", "a".repeat(MAX_SQL_LEN));
        assert!(over_q.chars().count() > MAX_SQL_LEN);
        let err =
            build_sql_raw_query("/exec", &make_params(&[("query", json!(over_q))])).unwrap_err();
        assert_eq!(err["statusCode"], json!(400));
        let body: Value = serde_json::from_str(err["body"].as_str().unwrap()).unwrap();
        assert!(body["error"].as_str().unwrap().contains("query too long"));
        assert_eq!(body["query"].as_str().unwrap().chars().count(), 200);

        // 6) Mutating / chained / commented queries are rejected with 400.
        for bad in [
            "DROP TABLE ticks",
            "SELECT 1; SELECT 2",
            "SELECT 1 -- comment",
        ] {
            let err =
                build_sql_raw_query("/exec", &make_params(&[("query", json!(bad))])).unwrap_err();
            assert_eq!(err["statusCode"], json!(400), "{bad}");
            let body: Value = serde_json::from_str(err["body"].as_str().unwrap()).unwrap();
            assert!(
                body["error"]
                    .as_str()
                    .unwrap()
                    .contains("read-only console")
            );
        }

        // 7) Special characters (&, +, %, quotes, Unicode) are URL-encoded safely.
        let special_q = "SELECT 'a&b+c%20₹' LIMIT 5";
        let (capped_sp, raw_sp) =
            build_sql_raw_query("/exec", &make_params(&[("query", json!(special_q))])).unwrap();
        assert_eq!(capped_sp, special_q);
        assert!(
            raw_sp.contains("%26"),
            "ampersand must be encoded: {raw_sp}"
        );
        assert!(raw_sp.contains("%2B"), "plus must be encoded: {raw_sp}");
        assert!(
            raw_sp.contains("%2520"),
            "percent must be encoded: {raw_sp}"
        );
        assert!(
            raw_sp.contains("%E2%82%B9"),
            "UTF-8 rupee sign must be encoded: {raw_sp}"
        );
    }

    #[test]
    fn test_clamp_limit_param_caps_range_and_single_value() {
        assert_eq!(clamp_limit_param("0,500000"), format!("0,{SQL_MAX_ROWS}"));
        assert_eq!(clamp_limit_param("500000"), SQL_MAX_ROWS.to_string());
        assert_eq!(clamp_limit_param("10,25"), "10,25");
        assert_eq!(clamp_limit_param("garbage"), SQL_MAX_ROWS.to_string());
        assert_eq!(clamp_limit_param("0,-1"), SQL_MAX_ROWS.to_string());
    }

    #[test]
    fn test_mint_signed_produces_exp_and_hex_hmac() {
        let tok = mint_signed("top-secret", "sess", 1_900_000_000);
        let (exp, sig) = tok.split_once('.').expect("dotted token");
        assert_eq!(exp, "1900000000");
        assert_eq!(sig.len(), 64);
        assert!(sig.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn test_verify_signed_accepts_valid_and_rejects_expired_or_tampered() {
        let tok = mint_signed("top-secret", "sess", 2_000);
        assert!(verify_signed("top-secret", "sess", &tok, 1_999));
        assert!(!verify_signed("top-secret", "sess", &tok, 2_001));
        assert!(!verify_signed("wrong-secret", "sess", &tok, 1_999));
        assert!(!verify_signed("top-secret", "other", &tok, 1_999));
        assert!(!verify_signed("top-secret", "sess", "malformed", 1_999));
    }

    #[test]
    fn test_build_static_query_forwards_only_allowlisted_params() {
        let mut params = Map::new();
        params.insert("v".to_string(), json!("123"));
        params.insert("ignored_evil".to_string(), json!("drop"));
        let q = build_static_query(&params);
        assert!(!q.contains("ignored_evil"));
    }

    #[tokio::test]
    async fn test_handle_core_rejects_traversal_and_serves_login_unauthenticated() {
        let mut deps = FakeDeps::new();
        let traversal = event_full("GET", "/../etc/passwd", None, None, None, None, false);
        let r_trav = handle_core(&traversal, 1_700_000_000, &mut deps).await;
        assert_eq!(r_trav["statusCode"], json!(403));

        let root = event_full("GET", "/", None, None, None, None, false);
        let r_login = handle_core(&root, 1_700_000_000, &mut deps).await;
        assert_eq!(r_login["statusCode"], json!(401));
    }

    #[test]
    fn test_w32_a5_02_exec_default_limit_and_bare_func_row_cap_close_bypass() {
        // 1) cap_sql_rows caps bare SQL_ALLOWED_FUNCS when no LIMIT is present and clamps oversized LIMITs.
        assert_eq!(cap_sql_rows("tables()"), "tables() LIMIT 1000");
        assert_eq!(cap_sql_rows("TABLES();"), "TABLES() LIMIT 1000");
        assert_eq!(cap_sql_rows("wal_tables()"), "wal_tables() LIMIT 1000");
        assert_eq!(
            cap_sql_rows("table_partitions('ticks')"),
            "table_partitions('ticks') LIMIT 1000"
        );
        assert_eq!(cap_sql_rows("tables() LIMIT 5000"), "tables() LIMIT 1000");
        assert_eq!(cap_sql_rows("tables() LIMIT 25"), "tables() LIMIT 25");

        // 2) Valid bare introspection funcs build capped /exec and /exp queries that pass the VPC back gate.
        for path in ["/exec", "/exp"] {
            for q in ["tables()", "wal_tables()", "table_partitions('ticks')"] {
                let mut params = Map::new();
                params.insert("query".to_string(), json!(q));
                let (capped, raw) = build_sql_raw_query(path, &params)
                    .unwrap_or_else(|e| panic!("valid bare func {q} on {path} rejected: {e}"));
                assert_eq!(capped, format!("{q} LIMIT {SQL_MAX_ROWS}"));
                assert!(
                    raw.ends_with(&format!("&limit={SQL_MAX_ROWS}")),
                    "{path} {q}: missing default limit in {raw}"
                );
                assert_eq!(
                    back_gate::gate("GET", path, &raw),
                    None,
                    "front-capped query for {q} must pass back proxy gate: {raw}"
                );
            }
        }

        // 3) Compound table expressions riding on bare SQL_ALLOWED_FUNCS are rejected on /exec and /exp.
        for path in ["/exec", "/exp"] {
            for bypass in [
                "tables() UNION ALL SELECT * FROM ticks",
                "tables() UNION SELECT * FROM ticks",
                "wal_tables() JOIN ticks ON true",
                "table_partitions('ticks') CROSS JOIN ticks",
                "tables(), ticks",
                "tables() EXCEPT SELECT * FROM ticks",
                "tables() INTERSECT SELECT * FROM ticks",
                "columns((SELECT * FROM ticks))",
            ] {
                let mut params = Map::new();
                params.insert("query".to_string(), json!(bypass));
                let err = build_sql_raw_query(path, &params)
                    .expect_err(&format!("bypass {bypass:?} on {path} must be rejected"));
                assert_eq!(err["statusCode"], json!(400), "{bypass}");
            }
        }
    }

    #[tokio::test]
    async fn test_wave43_open_empty_tok_skips_newer_control_secret_ssm_reread() {
        let now = now_epoch();
        for ev in [
            event("GET", "/open", None),
            event("GET", "/open", Some(&[("tok", "")])),
            event("GET", "/open", Some(&[("tok", "   \t  ")])),
        ] {
            let mut deps = FakeDeps::new();
            deps.newer_secret = Some("test_rotated_secret_value".to_string());
            let r = handle_core(&ev, now, &mut deps).await;
            assert_eq!(status_of(&r), 401);
            assert_eq!(
                deps.newer_secret_calls, 0,
                "unauthenticated /open with empty tok must not trigger SSM reread"
            );
        }

        // Non-empty rotated token still triggers exactly one reread and authenticates.
        let mut deps = FakeDeps::new();
        let rotated = "test_rotated_secret_value";
        deps.newer_secret = Some(rotated.to_string());
        let tok = mint_signed(rotated, "qdblink", now + 60);
        let r = handle_core(
            &event("GET", "/open", Some(&[("tok", tok.as_str())])),
            now,
            &mut deps,
        )
        .await;
        assert_eq!(status_of(&r), 302);
        assert_eq!(deps.newer_secret_calls, 1);
    }

    #[tokio::test]
    async fn test_wave43_duplicate_authorization_headers_fail_closed() {
        let now = now_epoch();
        let valid_bearer = format!("Bearer {SECRET}");
        let valid_sess = format!("qdb_sess={}", mint_signed(SECRET, "qdbsess", now + 3600));

        // 1) Mixed-case duplicate Authorization headers (valid + invalid) must fail closed.
        let ev_mixed = event_full(
            "GET",
            "/chk",
            None,
            Some(&[
                ("authorization", valid_bearer.as_str()),
                ("Authorization", "Bearer test_wrong_key"),
            ]),
            None,
            None,
            false,
        );
        let mut deps = FakeDeps::new();
        deps.newer_secret = Some("test_rotated_secret_value".to_string());
        let r = handle_core(&ev_mixed, now, &mut deps).await;
        assert_eq!(status_of(&r), 401);
        assert!(deps.back_calls.is_empty());
        assert_eq!(
            deps.newer_secret_calls, 0,
            "duplicate Authorization headers must not trigger SSM reread"
        );

        // 2) Even two identical valid case-variant Authorization headers + a valid cookie fail closed.
        let ev_both_valid = event_full(
            "GET",
            "/chk",
            None,
            Some(&[
                ("authorization", valid_bearer.as_str()),
                ("AUTHORIZATION", valid_bearer.as_str()),
            ]),
            Some(&[valid_sess.as_str()]),
            None,
            false,
        );
        let mut deps2 = FakeDeps::new();
        let r2 = handle_core(&ev_both_valid, now, &mut deps2).await;
        assert_eq!(status_of(&r2), 401);
        assert!(deps2.back_calls.is_empty());
        assert_eq!(deps2.newer_secret_calls, 0);
    }

    #[test]
    fn test_wave43_verify_signed_enforces_strict_ascii_digit_exp() {
        let now: i128 = 1_780_000_000;
        let exp: i128 = now + 300;
        let canonical = mint_signed(SECRET, "qdblink", exp);
        assert!(verify_signed(SECRET, "qdblink", &canonical, now));
        assert!(has_valid_signature(SECRET, "qdblink", &canonical));

        let canonical_sig = canonical.split_once('.').map(|(_, s)| s).unwrap_or("");
        for non_canonical in [
            format!("+{exp}"),
            format!("0{exp}"),
            format!("00{exp}"),
            format!(" {exp}"),
            format!("{exp} "),
            format!("-{exp}"),
            "1_780_000_300".to_string(),
            "١٧٨٠٠٠٠٣٠٠".to_string(), // Arabic-Indic Unicode digits
        ] {
            let with_canonical_sig = format!("{non_canonical}.{canonical_sig}");
            let with_raw_sig = format!(
                "{non_canonical}.{}",
                hmac_hex(SECRET, &format!("qdblink|{non_canonical}"))
            );
            for candidate in [with_canonical_sig, with_raw_sig] {
                assert!(
                    !verify_signed(SECRET, "qdblink", &candidate, now),
                    "non-canonical exp must be rejected: {candidate:?}"
                );
                assert!(
                    !has_valid_signature(SECRET, "qdblink", &candidate),
                    "has_valid_signature must also reject non-canonical exp: {candidate:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn test_wave43_login_page_emits_csp_and_security_headers() {
        let mut deps = FakeDeps::new();
        let r = handle_core(&event("GET", "/", None), now_epoch(), &mut deps).await;
        assert_eq!(status_of(&r), 401);
        assert_eq!(r["headers"]["content-security-policy"], json!(LOGIN_CSP));
        assert_eq!(r["headers"]["x-content-type-options"], json!("nosniff"));
        assert_eq!(r["headers"]["x-frame-options"], json!("SAMEORIGIN"));
        assert_eq!(r["headers"]["referrer-policy"], json!("no-referrer"));
        assert_eq!(deps.newer_secret_calls, 0);
    }

    #[tokio::test]
    async fn test_wave43_relay_security_headers_and_relative_only_location() {
        // 1) Safe relative Location is preserved alongside hardening headers.
        let mut deps = FakeDeps::with_back(|_p| {
            json!({
                "status": 302,
                "headers": {"location": "/index.html?tab=tables"},
                "body_b64": "",
            })
        });
        let ev = event_full("GET", "/", None, Some(&bearer()), None, None, false);
        let r = run(&ev, &mut deps).await;
        assert_eq!(status_of(&r), 302);
        assert_eq!(r["headers"]["location"], json!("/index.html?tab=tables"));
        assert_eq!(r["headers"]["x-content-type-options"], json!("nosniff"));
        assert_eq!(r["headers"]["x-frame-options"], json!("SAMEORIGIN"));

        // 2) Absolute, protocol-relative, backslash, whitespace-prefixed, and CRLF Locations are dropped.
        for bad_loc in [
            "https://evil.example/phish",
            "http://evil.example/phish",
            "//evil.example/phish",
            "/\\evil.example/phish",
            " //evil.example",
            "/index.html\r\nSet-Cookie: evil=1",
            "/index.html\nX-Injected: 1",
            concat!("java", "script:alert(1)"),
        ] {
            let loc_owned = bad_loc.to_string();
            let mut deps_bad = FakeDeps::with_back(move |_p| {
                json!({
                    "status": 302,
                    "headers": {"location": loc_owned},
                    "body_b64": "",
                })
            });
            let r_bad = run(&ev, &mut deps_bad).await;
            assert_eq!(status_of(&r_bad), 302, "{bad_loc:?}");
            assert!(
                r_bad["headers"].get("location").is_none(),
                "unsafe Location {bad_loc:?} must not be forwarded"
            );
            assert_eq!(r_bad["headers"]["x-content-type-options"], json!("nosniff"));
            assert_eq!(r_bad["headers"]["x-frame-options"], json!("SAMEORIGIN"));
        }
    }

    #[tokio::test]
    async fn test_wave43_rotatable_credential_gating_prevents_unauth_ssm_amplification() {
        let now = now_epoch();
        let rotated = "test_rotated_secret_value";

        // 1) Garbage / non-canonical /open?tok=... skips SSM reread.
        let valid_sig = mint_signed(rotated, "qdblink", now + 60)
            .split_once('.')
            .map(|(_, s)| s.to_string())
            .unwrap();
        for bad_tok in [
            "garbage",
            "12345.short",
            &format!("+{}.{valid_sig}", now + 60),
            &format!("0{}.{valid_sig}", now + 60),
            &format!("{}.{}", now + 60, valid_sig.to_ascii_uppercase()),
            &format!("{}.{valid_sig}.extra", now + 60),
        ] {
            let mut deps = FakeDeps::new();
            deps.newer_secret = Some(rotated.to_string());
            let r = handle_core(
                &event("GET", "/open", Some(&[("tok", bad_tok)])),
                now,
                &mut deps,
            )
            .await;
            assert_eq!(status_of(&r), 401, "bad /open tok {bad_tok:?}");
            assert_eq!(
                deps.newer_secret_calls, 0,
                "malformed /open tok {bad_tok:?} must not trigger SSM reread"
            );
        }

        // 2) Null/non-Bearer/blank-Bearer headers and garbage qdb_sess cookies skip SSM reread.
        let non_rotatable_events = [
            json!({
                "requestContext": {"http": {"method": "GET", "sourceIp": "198.51.100.31"}},
                "rawPath": "/chk",
                "headers": {"authorization": Value::Null},
            }),
            json!({
                "requestContext": {"http": {"method": "GET", "sourceIp": "198.51.100.32"}},
                "rawPath": "/chk",
                "headers": {"authorization": "Basic dGVzdDp0ZXN0"},
            }),
            json!({
                "requestContext": {"http": {"method": "GET", "sourceIp": "198.51.100.33"}},
                "rawPath": "/chk",
                "headers": {"authorization": "Bearer   "},
            }),
            json!({
                "requestContext": {"http": {"method": "GET", "sourceIp": "198.51.100.34"}},
                "rawPath": "/chk",
                "headers": {},
                "cookies": ["qdb_sess=not_a_valid_cookie"],
            }),
            json!({
                "requestContext": {"http": {"method": "GET", "sourceIp": "198.51.100.35"}},
                "rawPath": "/chk",
                "headers": {},
                "cookies": [format!("qdb_sess=+{}.{valid_sig}", now + 3600)],
            }),
        ];
        for ev in &non_rotatable_events {
            assert!(!has_rotatable_credential(ev), "must not be rotatable: {ev}");
            let mut deps = FakeDeps::new();
            deps.newer_secret = Some(rotated.to_string());
            let r = handle_core(ev, now, &mut deps).await;
            assert_eq!(status_of(&r), 401);
            assert_eq!(
                deps.newer_secret_calls, 0,
                "non-rotatable credential must not trigger SSM reread: {ev}"
            );
        }

        // 3) Valid rotated Bearer header triggers SSM reread ONCE and succeeds.
        let rotated_bearer_ev = json!({
            "requestContext": {"http": {"method": "GET", "sourceIp": "198.51.100.36"}},
            "rawPath": "/chk",
            "headers": {"Authorization": format!("Bearer {rotated}")},
        });
        assert!(has_rotatable_credential(&rotated_bearer_ev));
        let mut deps_b = FakeDeps::new();
        deps_b.newer_secret = Some(rotated.to_string());
        let rb = handle_core(&rotated_bearer_ev, now, &mut deps_b).await;
        assert_eq!(status_of(&rb), 200);
        assert_eq!(deps_b.newer_secret_calls, 1);

        // 4) Valid rotated <strict_exp>.<hex> qdb_sess cookie triggers SSM reread ONCE and succeeds.
        let rotated_sess = format!("qdb_sess={}", mint_signed(rotated, "qdbsess", now + 3600));
        let rotated_cookie_ev = json!({
            "requestContext": {"http": {"method": "GET", "sourceIp": "198.51.100.37"}},
            "rawPath": "/chk",
            "headers": {},
            "cookies": [rotated_sess],
        });
        assert!(has_rotatable_credential(&rotated_cookie_ev));
        let mut deps_c = FakeDeps::new();
        deps_c.newer_secret = Some(rotated.to_string());
        let rc = handle_core(&rotated_cookie_ev, now, &mut deps_c).await;
        assert_eq!(status_of(&rc), 200);
        assert_eq!(deps_c.newer_secret_calls, 1);
    }

    #[tokio::test]
    async fn test_wave43_multivalue_authorization_headers_fail_closed() {
        let now = now_epoch();
        let valid_bearer = format!("Bearer {SECRET}");
        let valid_sess = format!("qdb_sess={}", mint_signed(SECRET, "qdbsess", now + 3600));

        // 1) Matching single-element multiValueHeaders + headers succeeds (API-GW v1 / ALB parity).
        let consistent = json!({
            "requestContext": {"http": {"method": "GET", "sourceIp": "198.51.100.40"}},
            "rawPath": "/chk",
            "headers": {"Authorization": valid_bearer},
            "multiValueHeaders": {"authorization": [valid_bearer]},
        });
        assert!(!has_duplicate_authorization_header(&consistent));
        let mut deps_ok = FakeDeps::new();
        assert_eq!(
            status_of(&handle_core(&consistent, now, &mut deps_ok).await),
            200
        );

        // 2) Smuggled / malformed / conflicting multiValueHeaders all fail closed (401, 0 SSM rereads).
        let smuggled_cases = [
            // >= 2 case-variant keys in multiValueHeaders
            json!({
                "requestContext": {"http": {"method": "GET", "sourceIp": "198.51.100.41"}},
                "rawPath": "/chk",
                "headers": {"authorization": valid_bearer},
                "multiValueHeaders": {
                    "authorization": [valid_bearer],
                    "Authorization": [valid_bearer],
                },
                "cookies": [valid_sess],
            }),
            // array len() > 1 in multiValueHeaders
            json!({
                "requestContext": {"http": {"method": "GET", "sourceIp": "198.51.100.42"}},
                "rawPath": "/chk",
                "headers": {"authorization": valid_bearer},
                "multiValueHeaders": {
                    "Authorization": ["Bearer test_wrong", valid_bearer],
                },
                "cookies": [valid_sess],
            }),
            // non-array non-null value in multiValueHeaders
            json!({
                "requestContext": {"http": {"method": "GET", "sourceIp": "198.51.100.43"}},
                "rawPath": "/chk",
                "headers": {"authorization": valid_bearer},
                "multiValueHeaders": {"Authorization": valid_bearer},
            }),
            // conflicting value between headers and multiValueHeaders
            json!({
                "requestContext": {"http": {"method": "GET", "sourceIp": "198.51.100.44"}},
                "rawPath": "/chk",
                "headers": {"authorization": valid_bearer},
                "multiValueHeaders": {"Authorization": ["Bearer test_other"]},
            }),
            // multiValueHeaders has auth while headers omits it
            json!({
                "requestContext": {"http": {"method": "GET", "sourceIp": "198.51.100.45"}},
                "rawPath": "/chk",
                "headers": {},
                "multiValueHeaders": {"Authorization": [valid_bearer]},
                "cookies": [valid_sess],
            }),
            // headers has auth while multiValueHeaders has empty array
            json!({
                "requestContext": {"http": {"method": "GET", "sourceIp": "198.51.100.46"}},
                "rawPath": "/chk",
                "headers": {"authorization": valid_bearer},
                "multiValueHeaders": {"Authorization": []},
            }),
        ];
        for ev in &smuggled_cases {
            assert!(
                has_duplicate_authorization_header(ev),
                "must detect smuggled/conflicting multiValueHeaders: {ev}"
            );
            assert!(!has_rotatable_credential(ev));
            let mut deps = FakeDeps::new();
            deps.newer_secret = Some("test_rotated_secret_value".to_string());
            let r = handle_core(ev, now, &mut deps).await;
            assert_eq!(status_of(&r), 401, "must reject {ev}");
            assert!(deps.back_calls.is_empty());
            assert_eq!(deps.newer_secret_calls, 0);
        }
    }

    #[tokio::test]
    async fn test_wave44_session_redirect_and_json_resp_emit_defensive_headers() {
        let now = now_epoch();

        // 1. Direct helper checks.
        let redir = session_redirect(SECRET, now);
        assert_eq!(redir["statusCode"], json!(302));
        assert_eq!(redir["headers"]["location"], json!("/"));
        assert_eq!(redir["headers"]["cache-control"], json!("no-store"));
        assert_eq!(redir["headers"]["referrer-policy"], json!("no-referrer"));

        let j = json_resp(400, &json!({"error": "bad query"}));
        assert_eq!(j["statusCode"], json!(400));
        assert_eq!(j["headers"]["content-type"], json!("application/json"));
        assert_eq!(j["headers"]["cache-control"], json!("no-store"));
        assert_eq!(j["headers"]["x-content-type-options"], json!("nosniff"));

        // 2. End-to-end through handle_core: /open?tok=... (session_redirect) and 405 (json_resp).
        let tok = mint_signed(SECRET, "qdblink", now + 60);
        let mut deps = FakeDeps::new();
        let open_ev = event_full(
            "GET",
            "/open",
            Some(&[("tok", tok.as_str())]),
            None,
            None,
            None,
            false,
        );
        let open_resp = handle_core(&open_ev, now, &mut deps).await;
        assert_eq!(status_of(&open_resp), 302);
        assert_eq!(
            open_resp["headers"]["referrer-policy"],
            json!("no-referrer")
        );

        let method_ev = event_full("DELETE", "/exec", None, Some(&bearer()), None, None, false);
        let method_resp = handle_core(&method_ev, now, &mut deps).await;
        assert_eq!(status_of(&method_resp), 405);
        assert_eq!(
            method_resp["headers"]["x-content-type-options"],
            json!("nosniff")
        );

        // 3. Relayed response carries referrer-policy: no-referrer alongside nosniff/SAMEORIGIN.
        let relay_ev = event_full("GET", "/chk", None, Some(&bearer()), None, None, false);
        let relay_resp = handle_core(&relay_ev, now, &mut deps).await;
        assert_eq!(status_of(&relay_resp), 200);
        assert_eq!(
            relay_resp["headers"]["referrer-policy"],
            json!("no-referrer")
        );
        assert_eq!(
            relay_resp["headers"]["x-content-type-options"],
            json!("nosniff")
        );
        assert_eq!(
            relay_resp["headers"]["x-frame-options"],
            json!("SAMEORIGIN")
        );

        // 4. 429 lockout response built via json_resp carries nosniff, no-store, AND retry-after.
        let mut lock_deps = FakeDeps::new();
        let bad_ev = json!({
            "requestContext": {"http": {"method": "GET", "sourceIp": "198.51.100.77"}},
            "rawPath": "/chk",
            "headers": {"authorization": "Bearer wrong-key-test"},
        });
        for _ in 0..AUTH_FAILURE_LIMIT {
            let r = handle_core(&bad_ev, now, &mut lock_deps).await;
            assert_eq!(status_of(&r), 401);
        }
        let locked = handle_core(&bad_ev, now, &mut lock_deps).await;
        assert_eq!(status_of(&locked), 429);
        assert_eq!(
            locked["headers"]["x-content-type-options"],
            json!("nosniff")
        );
        assert_eq!(locked["headers"]["cache-control"], json!("no-store"));
        assert_eq!(locked["headers"]["content-type"], json!("application/json"));
        assert!(locked["headers"]["retry-after"].as_str().is_some());
    }
}
