//! Credential redaction for error messages and notifications.
//!
//! Prevents accidental leakage of secrets (client IDs, PINs, TOTP codes)
//! in log files, Telegram notifications, and SNS messages.
//!
//! # How It Works
//!
//! `redact_url_params` strips URL query parameters and known credential
//! patterns from arbitrary strings. It is regex-free — uses only
//! `str::find` and character scanning.
//!
//! `sanitize_audit_string` (Wave-2-D Item 9 hardening) is the single
//! choke-point used by every audit-table writer. It (a) caps length at
//! `MAX_AUDIT_STR_LEN`, (b) strips control characters (NUL / CR / LF) so
//! a hostile diagnostic cannot inject newlines into a SQL string literal
//! or break HTTP framing, and (c) doubles single quotes per QuestDB SQL
//! escape rules.
//!
//! # Usage
//!
//! Apply at error-creation sites (token_manager.rs) and at notification
//! boundaries (events.rs) for defense-in-depth.

/// Hard cap on any free-text column written to audit tables. 1 KiB is
/// well above the longest legitimate diagnostic (typically ≤ 256 chars)
/// and well below QuestDB's 32 KiB STRING limit.
pub const MAX_AUDIT_STR_LEN: usize = 1024;

/// Hard cap on any SYMBOL value written via QuestDB ILP. Audit-2026-05-03
/// H3: every legitimate symbol/category/segment/phase value is ≤ ~32
/// bytes today; 256 bytes is generous and well below QuestDB ILP's
/// implicit limits. Caps prevent an unbounded upstream label (e.g. a
/// malformed CSV row, hostile payload) from producing an oversized ILP
/// row that the server accepts as garbage or rejects entirely.
pub const ILP_SYMBOL_MAX_BYTES: usize = 256;

/// Is this character forbidden inside an ILP SYMBOL value?
///
/// Extracted 2026-08-26 because the predicate existed TWICE — once in the
/// `needs_strip` fast-path check and once in the `filter` that does the
/// stripping — and two copies of a strip-set is exactly how a widening gets
/// applied to one and not the other. Then the fast path says "clean, borrow
/// it" while the filter would have removed something, or the reverse: an
/// allocation whose output is identical to its input. One list, two callers.
///
/// Four classes, and the last is the 2026-08-26 addition:
///
/// 1. `,` and `=` — the ILP line-protocol TAG delimiters. A raw one splits
///    the row into fields the server never meant to see.
/// 2. `\n` / `\r` — ILP line terminators.
/// 3. Every Unicode `Cc` control (`char::is_control`), which covers ASCII
///    C0, DEL, and the C1 block U+0080..U+009F.
/// 4. **BiDi overrides / isolates, zero-width characters and the BOM.**
///
/// Class 4 is what [`sanitize_ilp_string`] has stripped since the Wave-2-D
/// audit, for two stated reasons: display-spoofing (U+202E reverses the
/// rendering of everything after it — the "Trojan Source" shape) and
/// grep/jq breakage on the audit logs. Both reasons apply to a SYMBOL, and
/// a SYMBOL has a third that a STRING does not:
///
/// **QuestDB SYMBOL is the interned, `GROUP BY`, `WHERE`-clause column
/// type.** `"NIFTY"` and `"NIF\u{200b}TY"` render identically in the console
/// and are two DISTINCT symbols. So a single zero-width character in a
/// vendor CSV silently splits one instrument into two: `WHERE symbol_name =
/// 'NIFTY'` misses those rows and returns a confidently wrong answer, with
/// no error anywhere. That is worse than a corrupted STRING, which at least
/// looks corrupted.
///
/// Reachable, not theoretical — the SYMBOL values reaching this function
/// include `symbol_name` / `underlying_symbol` / `isin` from the Dhan master
/// and niftyindices CSVs (`instrument_lifecycle_persistence`,
/// `index_constituency_persistence`, `feed_scoreboard_persistence`) and
/// broker push-payload values (`order_update_events_persistence`,
/// `position_update_events_persistence`). A UTF-8 BOM leading a CSV is
/// ordinary, and one that survives header parsing lands in the first field
/// of the first row.
#[must_use]
fn symbol_char_is_banned(c: char) -> bool {
    matches!(c, '\n' | '\r' | ',' | '=')
        || c.is_control()
        || matches!(c,
            '\u{202a}'..='\u{202e}'   // BiDi embeddings + overrides
            | '\u{2066}'..='\u{2069}' // BiDi isolates
            | '\u{200b}'..='\u{200f}' // zero-widths + LRM/RLM
            | '\u{feff}'              // BOM / zero-width no-break space
        )
}

/// Canonical ILP SYMBOL sanitiser — single source of truth for every
/// movers/audit/persistence writer that calls `Buffer::symbol(...)` or
/// `Buffer::column_str(...)` on potentially untrusted input.
///
/// Three guarantees:
///
/// 1. **Strip everything [`symbol_char_is_banned`] rejects**: the ILP
///    delimiters `,` and `=`, the line terminators `\n` / `\r`, every
///    Unicode control character, and (since 2026-08-26) the BiDi /
///    zero-width / BOM class that can silently split one SYMBOL into two
///    identical-looking values. The upstream `questdb-rs` crate rejects
///    some of these but the precise rejected-character set has drifted
///    across library versions; strip defensively before they reach the
///    buffer.
///
/// 2. **UTF-8-safe length cap** at `ILP_SYMBOL_MAX_BYTES`. Truncates at
///    the last char boundary ≤ the cap so multi-byte UTF-8 sequences
///    (e.g. `é`, `😀`) are never split mid-codepoint.
///
/// 3. **Borrow-friendly**: returns `Cow::Borrowed(input)` on the common
///    clean+within-cap path (zero allocation). `Cow::Owned(_)` only when
///    sanitisation actually happened.
///
/// Legitimate non-ASCII is PRESERVED — an em dash, `é`, `₹`, an emoji all
/// pass through. This is deliberately weaker than
/// [`ilp_symbol_is_clean`], which refuses every non-ASCII byte: that one
/// answers "is this constant provably safe at compile time", and refusing
/// what it cannot cheaply reason about is the right answer THERE. Here the
/// input is real vendor data and discarding every accented character in it
/// would be data loss, not safety. So `ilp_symbol_is_clean(sanitize_ilp_symbol(x))`
/// is NOT an invariant and must not be asserted as one.
///
/// Pure function, O(n) over input length, runs at the cold ILP-build
/// cadence (typically ≤ a few dozen rows/second) so allocation on the
/// dirty path is acceptable.
///
/// # Examples
///
/// ```
/// use tickvault_common::sanitize::sanitize_ilp_symbol;
///
/// // Clean input is borrowed (zero alloc).
/// let clean = "NIFTY";
/// match sanitize_ilp_symbol(clean) {
///     std::borrow::Cow::Borrowed(s) => assert_eq!(s, "NIFTY"),
///     std::borrow::Cow::Owned(_) => panic!("clean input should not allocate"),
/// }
///
/// // Embedded comma is stripped.
/// let dirty = "RELIANCE,INDUSTRIES";
/// let out = sanitize_ilp_symbol(dirty);
/// assert_eq!(out, "RELIANCEINDUSTRIES");
///
/// // A zero-width space would otherwise make a SECOND, identical-looking
/// // symbol that `WHERE symbol_name = 'NIFTY'` never matches.
/// assert_eq!(sanitize_ilp_symbol("NIF\u{200b}TY"), "NIFTY");
/// ```
#[must_use]
pub fn sanitize_ilp_symbol(input: &str) -> std::borrow::Cow<'_, str> {
    let needs_strip = input.chars().any(symbol_char_is_banned);
    let needs_truncate = input.len() > ILP_SYMBOL_MAX_BYTES;
    if !needs_strip && !needs_truncate {
        return std::borrow::Cow::Borrowed(input);
    }
    let cleaned: String = input
        .chars()
        .filter(|c| !symbol_char_is_banned(*c))
        .collect();
    // Truncate to ILP_SYMBOL_MAX_BYTES respecting UTF-8 char boundaries.
    let bounded = if cleaned.len() > ILP_SYMBOL_MAX_BYTES {
        let mut end = ILP_SYMBOL_MAX_BYTES;
        while end > 0 && !cleaned.is_char_boundary(end) {
            end -= 1;
        }
        cleaned[..end].to_string()
    } else {
        cleaned
    };
    std::borrow::Cow::Owned(bounded)
}

/// Sanitiser for a value bound to a QuestDB **ILP STRING column**
/// (`Buffer::column_str`), as opposed to a SYMBOL tag.
///
/// Why a third sanitiser:
/// * [`sanitize_audit_string`] targets SQL string literals — it strips `;`/`--`
///   and DOUBLES single quotes. Both are WRONG for ILP (no SQL quoting; the
///   `questdb-rs` encoder escapes the value itself), and quote-doubling would
///   corrupt the stored text.
/// * [`sanitize_ilp_symbol`] strips the ILP TAG delimiters `,` and `=`. That is
///   correct for a SYMBOL (tag) but WRONG for a STRING field: commas/equals are
///   literal-safe inside an ILP quoted string, and stripping them corrupts JSON
///   payloads (e.g. the audit `field_deltas` `{"lot_size":[1000,200]}`).
///
/// This helper preserves `,` `=` `'` `;` `-` `"` verbatim — `questdb-rs`
/// `column_str` escapes the genuinely ILP-special `"` / `\` / newline itself —
/// while still stripping ASCII/C1 control chars and Unicode BiDi-override /
/// zero-width / BOM characters (display-spoofing + grep/jq breakage, per the
/// Wave-2-D audit), and caps length at [`MAX_AUDIT_STR_LEN`].
#[must_use]
pub fn sanitize_ilp_string(input: &str) -> String {
    if input.is_empty() {
        return String::new();
    }
    input
        .chars()
        .take(MAX_AUDIT_STR_LEN)
        .filter(|ch| {
            let cp = *ch as u32;
            // Keep everything EXCEPT control / C1 / BiDi / zero-width / BOM.
            !(cp < 0x20
                || cp == 0x7f
                || (0x80..=0x9f).contains(&cp)
                || ('\u{202a}'..='\u{202e}').contains(ch)
                || ('\u{2066}'..='\u{2069}').contains(ch)
                || ('\u{200b}'..='\u{200f}').contains(ch)
                || *ch == '\u{feff}')
        })
        .collect()
}

/// Centralised audit-string sanitiser. Every audit-table writer
/// (`*_audit_persistence.rs`) MUST funnel free-text columns through this
/// helper before SQL interpolation.
///
/// Four guarantees:
/// 1. Output is bounded by `MAX_AUDIT_STR_LEN` (UTF-8 safe truncation).
/// 2. Control characters (`\0`, `\r`, `\n`, ASCII < 0x20 except space)
///    are removed — protects against SQL-string-literal newline
///    injection and HTTP framing breakage.
/// 3. Single quotes are doubled per QuestDB SQL escape rule.
/// 4. **Wave 3-C adversarial review (security-reviewer, 2026-04-28):**
///    Belt-and-suspenders strip of `;` and `--` so QuestDB's `/exec`
///    endpoint (which accepts multiple semicolon-separated statements
///    in one `query=` parameter) cannot be coerced into multi-statement
///    execution even if the single-quote doubling were ever bypassed
///    by a future bug. Defense in depth: single-quote doubling already
///    contains the practical attack today, but stripping the structural
///    SQL tokens means the function is safe by construction even if a
///    caller forgets to pass through it.
///
/// Input is treated as untrusted (may originate from a Dhan error body
/// or a raw WebSocket disconnect reason). Output is safe for direct
/// `'{escaped}'` interpolation in QuestDB SQL.
#[must_use]
pub fn sanitize_audit_string(input: &str) -> String {
    if input.is_empty() {
        return String::new();
    }
    // UTF-8 safe truncation by char (NOT byte) to avoid splitting
    // multi-byte sequences.
    let truncated: String = input.chars().take(MAX_AUDIT_STR_LEN).collect();
    let mut out = String::with_capacity(truncated.len());
    for ch in truncated.chars() {
        let cp = ch as u32;
        match ch {
            // Strip ALL ASCII control chars except plain space —
            // newlines, tabs, NUL, etc. They have no place in a
            // one-line audit diagnostic and break SQL string literals.
            _ if cp < 0x20 => continue,
            // ASCII DELETE.
            _ if cp == 0x7f => continue,
            // C1 control characters (U+0080..U+009F).
            _ if (0x80..=0x9f).contains(&cp) => continue,
            // Wave-2-D adversarial review (MEDIUM): strip Unicode
            // direction-override and zero-width characters that
            // (a) can reverse-render Telegram text in a way that
            // conceals malicious payload (U+202E RIGHT-TO-LEFT
            // OVERRIDE), and (b) break grep/jq parsing of audit
            // logs (zero-width spaces, BOM).
            '\u{202a}'..='\u{202e}' => continue, // bidi overrides
            '\u{2066}'..='\u{2069}' => continue, // bidi isolates
            '\u{200b}'..='\u{200f}' => continue, // zero-widths + LRM/RLM
            '\u{feff}' => continue,              // BOM
            // Wave 3-C: defense-in-depth strip of SQL-structural
            // tokens. `;` ends a statement; `--` opens a line
            // comment. QuestDB `/exec` accepts multi-statement
            // `query=`, so stripping `;` removes the multi-statement
            // attack class entirely. Checking `out.ends_with('-')`
            // ensures stripped characters (`-;-`, `-\n-`, `-\0-`,
            // `-\u{200b}-`) can never coalesce into `--`.
            ';' => continue,
            '-' if out.ends_with('-') => {
                // Two dashes adjacent in the emitted output: drop both.
                let _ = out.pop();
                continue;
            }
            '-' => {
                out.push('-');
            }
            // Single-quote doubling per QuestDB SQL escape.
            '\'' => {
                out.push_str("''");
            }
            // Standard char.
            c => {
                out.push(c);
            }
        }
    }
    out
}

/// Hard cap on a captured REST error-response body (DHAN-REST-400,
/// 2026-06-10). Dhan's error envelope (`errorType` / `errorCode` /
/// `errorMessage`) fits comfortably in 300 chars; a WAF HTML block page is
/// truncated to its identifying prefix.
pub const REST_BODY_CAPTURE_MAX_CHARS: usize = 300;

/// Widened cap for the once-per-day RAW-BODY SAMPLE of a 2xx-but-empty
/// Dhan charts response (2026-07-14 — the account-condition vs
/// envelope-drift discriminator: ≥14 days of 2xx responses carrying zero
/// parseable candles for every SID while option-chain + WS work, and no
/// 2xx body was ever logged anywhere). 600 chars shows the full columnar
/// envelope shape (or its absence / an HTML shell prefix) while staying a
/// bounded one-line log field. Same redaction pipeline as the 300-char
/// error capture.
pub const REST_RAW_BODY_SAMPLE_MAX_CHARS: usize = 600;

/// Minimum run length of JWT-alphabet characters after `eyJ` for a substring
/// to be treated as a JWT and redacted. Real Dhan JWTs are hundreds of chars;
/// 20 keeps false positives (e.g. the literal word "eyJ" in prose) implausible
/// while never letting a real token through.
const JWT_MIN_TAIL_LEN: usize = 20;

/// Replaces any JWT-shaped substring (`eyJ` followed by ≥ 20 chars of the
/// base64url/JWT alphabet `[A-Za-z0-9._-]`) with `[REDACTED-JWT]`.
///
/// Defence for REST error bodies that echo the `access-token` header back
/// (some gateways/WAFs do). Regex-free char scan, cold path.
#[must_use]
pub fn redact_jwt_like(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find("eyJ") {
        let (before, candidate) = rest.split_at(pos);
        out.push_str(before);
        let tail = &candidate[3..];
        // `%` included so a (partially) percent-encoded token cannot split
        // the run and leak a fragment (security review 2026-06-10, MEDIUM).
        let run_len = tail
            .find(|c: char| {
                !(c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' || c == '%')
            })
            .unwrap_or(tail.len());
        if run_len >= JWT_MIN_TAIL_LEN {
            out.push_str("[REDACTED-JWT]");
            rest = &tail[run_len..];
        } else {
            out.push_str("eyJ");
            rest = tail;
        }
    }
    out.push_str(rest);
    out
}

/// Bounded, secret-redacted capture of a REST error-response body for error
/// logs (DHAN-REST-400 root-cause visibility, 2026-06-10).
///
/// Pipeline: URL-param / credential redaction ([`redact_url_params`]) →
/// JWT redaction ([`redact_jwt_like`]) → control-char strip (one-line log
/// field; no newline injection) → UTF-8-safe truncation to
/// [`REST_BODY_CAPTURE_MAX_CHARS`].
///
/// Guarantee (ratchet-tested): no access-token substring can survive into the
/// output. Dhan's `errorType` / `errorCode` / `errorMessage` fields DO survive
/// — they are the entire point of the capture.
#[must_use]
pub fn capture_rest_error_body(body: &str) -> String {
    capture_rest_body_bounded(body, REST_BODY_CAPTURE_MAX_CHARS)
}

/// Sibling of [`capture_rest_error_body`] with the WIDENED
/// [`REST_RAW_BODY_SAMPLE_MAX_CHARS`] bound — the once-per-day raw-body
/// sample of a 2xx-but-empty Dhan charts response (Dhan-support evidence;
/// see the constant's doc for the 2026-07-14 rationale). IDENTICAL
/// redaction pipeline: no access-token substring can survive.
#[must_use]
pub fn capture_rest_raw_body_sample(body: &str) -> String {
    capture_rest_body_bounded(body, REST_RAW_BODY_SAMPLE_MAX_CHARS)
}

/// Exact ASCII case-insensitive match for credential/header keys whose values
/// must never reach logs or audit sinks (Wave-33: adds hyphenated/underscore
/// Dhan & AWS header/JSON variants alongside existing keys).
fn is_secret_key(key: &str) -> bool {
    const SECRET_KEYS: &[&str] = &[
        "accesstoken",
        "access_token",
        "access-token",
        "refreshtoken",
        "refresh_token",
        "refresh-token",
        "app_secret",
        "app-secret",
        "appsecret",
        "auth_token",
        "auth-token",
        "authtoken",
        "authorization",
        "proxy-authorization",
        "proxy_authorization",
        "api_key",
        "api-key",
        "apikey",
        "x-amz-security-token",
        "x_amz_security_token",
        "x-amz-credential",
        "x_amz_credential",
        "x-amz-signature",
        "x_amz_signature",
        "x-api-key",
        "x_api_key",
        "secret",
        "token",
        "password",
        "client_secret",
        "client-secret",
        "clientsecret",
        "dhanclientid",
        "dhan_client_id",
        "dhan-client-id",
        "clientid",
        "client_id",
        "client-id",
        "pin",
        "dhan_pin",
        "dhan-pin",
        "totp",
        "totp_secret",
        "totp-secret",
        "cookie",
        "set-cookie",
        "x-telegram-bot-api-secret-token",
        "x-control-key",
    ];
    SECRET_KEYS.iter().any(|k| key.eq_ignore_ascii_case(k))
}

/// True when `c` terminates an unquoted credential token (`Bearer <tok>` or
/// plain HTTP header value) without eating surrounding JSON/text structure.
#[inline]
fn is_token_delimiter(c: char) -> bool {
    c.is_whitespace() || matches!(c, '"' | '\'' | ')' | ']' | '}' | '<' | '>' | ',' | ';')
}

/// Returns the byte length of a leading `[REDACTED-JWT]` or `[REDACTED]`
/// prefix regardless of what follows.
#[inline]
fn redaction_marker_prefix_len(s: &str) -> Option<usize> {
    if s.starts_with("[REDACTED-JWT]") {
        Some("[REDACTED-JWT]".len())
    } else if s.starts_with("[REDACTED]") {
        Some("[REDACTED]".len())
    } else {
        None
    }
}

/// Returns the byte length of a standalone leading redaction sentinel
/// (`[REDACTED]` or `[REDACTED-JWT]`), if present AND immediately followed by
/// EOF or a token delimiter, so redaction passes stay idempotent without
/// skipping smuggled secrets like `[REDACTED]real_secret`.
#[inline]
fn redaction_marker_len(s: &str) -> Option<usize> {
    let marker_len = redaction_marker_prefix_len(s)?;
    let next_ok = s[marker_len..]
        .chars()
        .next()
        .is_none_or(is_token_delimiter);
    next_ok.then_some(marker_len)
}

/// Finds the byte end (relative to `input`) of an unquoted credential token
/// starting at `start`. Skips any non-standalone leading `[REDACTED]` /
/// `[REDACTED-JWT]` prefix(es) so their own closing `]` cannot terminate
/// redaction prematurely on `[REDACTED]real_secret` or control-char-split
/// `[REDACTED]ret`.
#[inline]
fn find_unquoted_token_end(input: &str, start: usize) -> usize {
    let mut scan_from = start;
    while let Some(prefix_len) = redaction_marker_prefix_len(&input[scan_from..]) {
        scan_from += prefix_len;
    }
    input[scan_from..]
        .find(is_token_delimiter)
        .map_or(input.len(), |off| scan_from + off)
}

/// True when `tok` names an HTTP `Authorization` / `Proxy-Authorization` scheme
/// whose following token(s) carry the credential (e.g. `Basic <b64>`,
/// `Bearer <tok>`, `Digest ...`, `AWS4-HMAC-SHA256 ...`).
#[inline]
fn is_auth_scheme(tok: &str) -> bool {
    const AUTH_SCHEMES: &[&str] = &[
        "bearer",
        "basic",
        "token",
        "apikey",
        "digest",
        "aws4-hmac-sha256",
    ];
    AUTH_SCHEMES.iter().any(|s| tok.eq_ignore_ascii_case(s))
}

/// True when `key` is an HTTP authentication header (`Authorization` or
/// `Proxy-Authorization`).
#[inline]
fn is_auth_header_key(key: &str) -> bool {
    key.eq_ignore_ascii_case("authorization")
        || key.eq_ignore_ascii_case("proxy-authorization")
        || key.eq_ignore_ascii_case("proxy_authorization")
}

/// Returns the byte index of the first continuation-line byte after `\r\n`,
/// `\n`, or `\r` at `idx` when the next line starts with ASCII space or tab
/// (RFC 7230 obs-fold multiline HTTP header continuation), else `None`.
#[inline]
fn header_continuation_after(bytes: &[u8], idx: usize) -> Option<usize> {
    let after_nl = if bytes[idx] == b'\r' && idx + 1 < bytes.len() && bytes[idx + 1] == b'\n' {
        idx + 2
    } else {
        idx + 1
    };
    (after_nl < bytes.len() && matches!(bytes[after_nl], b' ' | b'\t')).then_some(after_nl)
}

/// Extends a single-token header credential end across any trailing HTTP
/// obs-fold continuation lines (`(\r?\n)[ \t]+...`), stopping before the next
/// non-indented header line or enclosing delimiter.
fn extend_header_continuations(input: &str, mut end: usize) -> usize {
    let bytes = input.as_bytes();
    loop {
        let mut probe = end;
        while probe < bytes.len() && matches!(bytes[probe], b' ' | b'\t') {
            probe += 1;
        }
        if probe < bytes.len()
            && matches!(bytes[probe], b'\r' | b'\n')
            && let Some(cont) = header_continuation_after(bytes, probe)
        {
            end = find_header_line_end(input, cont);
        } else {
            break;
        }
    }
    end
}

/// Scans `bytes[start..]` for the first unescaped ASCII `quote` byte,
/// respecting `\` escape sequences (`\"`, `\'`, `\\`). Returns `bytes.len()`
/// if unclosed.
fn find_unescaped_byte(bytes: &[u8], start: usize, quote: u8) -> usize {
    let mut idx = start;
    let mut escaped = false;
    while idx < bytes.len() {
        let b = bytes[idx];
        if escaped {
            escaped = false;
        } else if b == b'\\' {
            escaped = true;
        } else if b == quote {
            break;
        }
        idx += 1;
    }
    idx
}

/// Scans `bytes[start..]` inside a JSON-escaped string (`\"...\"`) for its
/// closing `\"` delimiter, skipping nested escaped quotes (`\\\"`) and escape
/// pairs (`\\`, `\n`) while stopping safely at an unescaped outer `"` or EOF.
fn find_inner_escaped_quote(bytes: &[u8], start: usize) -> usize {
    let mut idx = start;
    while idx < bytes.len() {
        let b = bytes[idx];
        if b == b'"' {
            break;
        }
        if b == b'\\' {
            if idx + 1 >= bytes.len() {
                idx += 1;
                break;
            }
            if bytes[idx + 1] == b'"' {
                break;
            }
            if bytes[idx + 1] == b'\\'
                && idx + 3 < bytes.len()
                && bytes[idx + 2] == b'\\'
                && bytes[idx + 3] == b'"'
            {
                idx += 4;
                continue;
            }
            idx += 2;
            continue;
        }
        idx += 1;
    }
    idx
}

/// Scans `bytes[start..]` for the first unescaped ASCII `"` byte, respecting
/// JSON `\` escape sequences (`\"`, `\\`). Returns `bytes.len()` if unclosed.
fn find_unescaped_quote(bytes: &[u8], start: usize) -> usize {
    find_unescaped_byte(bytes, start, b'"')
}

/// Shared bounded pipeline behind [`capture_rest_error_body`] (300) and
/// [`capture_rest_raw_body_sample`] (600). Redaction order is
/// load-bearing — see the ORDER MATTERS comment below.
fn capture_rest_body_bounded(body: &str, max_chars: usize) -> String {
    if body.is_empty() {
        return String::new();
    }
    // ORDER MATTERS:
    // 1. Redact HTTP header secrets and AWS SigV4 payloads BEFORE stripping
    //    control chars so `\r`/`\n` header boundaries and obs-fold continuation
    //    lines remain intact (preventing multi-line headers like
    //    `Host: api.dhan.co\r\naccess-token: ...` from fusing onto the previous
    //    header value and evading key matching).
    // 2. Strip control chars so a token split by an embedded control char
    //    ("eyJab\ncdef…", "access-token: sec\nret") cannot evade detection when
    //    re-joined into a single log line.
    // 3. Run URL, Telegram bot path, SigV4, JWT, escaped/raw JSON, and a
    //    post-strip header redaction pass so any control-char-split header
    //    secret (`[REDACTED]ret`) or split key is completely collapsed to
    //    `[REDACTED]`.
    // 4. Truncation runs LAST so a token can never be half-cut into an
    //    unredacted prefix.
    let pre_redacted = redact_header_secret_fields(body);
    let pre_redacted = redact_aws_sigv4(&pre_redacted);
    let pre_redacted = redact_escaped_json_fields(&pre_redacted, is_secret_key);
    let stripped: String = pre_redacted.chars().filter(|c| !c.is_control()).collect();
    let redacted = redact_jwt_like(&redact_url_params(&stripped));
    // Non-JWT credential shapes (security review 2026-06-10, HIGH + Wave-33):
    // a server echoing an opaque (non-`eyJ`) credential inside a JSON field or
    // HTTP header (Dhan `access-token`, AWS `x-amz-security-token`, `Authorization`,
    // `Proxy-Authorization`, `api-key`, `x-api-key`, `client-secret`, `secret`,
    // `token`, `password`, NATS `auth_token`) must still be caught in a single
    // O(n) pass.
    let redacted = redact_json_fields_matching(&redacted, is_secret_key);
    let redacted = redact_header_secret_fields(&redacted);
    redacted.chars().take(max_chars).collect()
}

/// Single-pass O(n) JSON secret-field redactor. Replaces the string or numeric
/// VALUE of every `"<key>" : "<value>"` or `"<key>" : <number>` whose key
/// satisfies `matches_key` with `[REDACTED]`. Tolerates whitespace around `:`,
/// escaped quotes/backslashes inside string values, and stray unmatched quotes
/// before valid JSON fields. Non-scalar values (`null`, booleans, objects,
/// arrays) are left untouched.
fn redact_json_fields_matching(input: &str, matches_key: impl Fn(&str) -> bool) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut copy_from = 0;
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] != b'"' {
            i += 1;
            continue;
        }
        let close_key = find_unescaped_quote(bytes, i + 1);
        if close_key >= bytes.len() {
            break;
        }
        let key = &input[i + 1..close_key];
        if matches_key(key) {
            let mut j = close_key + 1;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b':' {
                j += 1;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == b'"' {
                    let value_start = j + 1;
                    out.push_str(&input[copy_from..value_start]);
                    out.push_str("[REDACTED]");
                    let value_end = find_unescaped_quote(bytes, value_start);
                    copy_from = value_end;
                    i = if value_end < bytes.len() {
                        value_end + 1
                    } else {
                        bytes.len()
                    };
                    continue;
                } else if j < bytes.len() && (bytes[j].is_ascii_digit() || bytes[j] == b'-') {
                    let value_end = input[j..]
                        .find(is_token_delimiter)
                        .map_or(input.len(), |off| j + off);
                    out.push_str(&input[copy_from..j]);
                    out.push_str("[REDACTED]");
                    copy_from = value_end;
                    i = value_end;
                    continue;
                }
            }
        }
        // Advance to `close_key` (not `close_key + 1`) so an unmatched stray
        // quote earlier in free-form text cannot pair with and hide a later
        // real `"<secret-key>": "..."` field. Strictly O(n).
        i = close_key;
    }

    out.push_str(&input[copy_from..]);
    out
}

/// Replaces the string or numeric VALUE of every `"<key>" : <value>`
/// occurrence with `[REDACTED]` (ASCII case-insensitive on `key`). Kept for
/// unit tests.
#[cfg(test)]
fn redact_json_string_field(input: &str, key: &str) -> String {
    redact_json_fields_matching(input, |candidate| candidate.eq_ignore_ascii_case(key))
}

/// Scans a quoted (`"..."`, `'...'`) or JSON-escaped-quoted (`\"...\"`)
/// auth-scheme credential starting at `start`, returning its byte end
/// (including the closing quote, or stopping at CR/LF/EOF if unclosed).
/// Returns `None` when `bytes[start]` does not open a quoted credential
/// (including closing quotes of enclosing JSON strings).
fn find_quoted_credential_end(bytes: &[u8], start: usize) -> Option<usize> {
    let b = *bytes.get(start)?;
    if matches!(b, b'"' | b'\'') {
        if bytes
            .get(start + 1)
            .is_none_or(|&n| matches!(n, b',' | b'}' | b']' | b'\r' | b'\n'))
        {
            return None;
        }
        let mut idx = start + 1;
        let mut escaped = false;
        while idx < bytes.len() {
            let cur = bytes[idx];
            if matches!(cur, b'\r' | b'\n') {
                return Some(idx);
            }
            if escaped {
                escaped = false;
            } else if cur == b'\\' {
                escaped = true;
            } else if cur == b {
                return Some(idx + 1);
            }
            idx += 1;
        }
        return Some(idx);
    }
    if bytes[start..].starts_with(b"\\\"") {
        let inner_end = find_inner_escaped_quote(bytes, start + 2);
        return Some(if bytes[inner_end..].starts_with(b"\\\"") {
            inner_end + 2
        } else {
            inner_end
        });
    }
    None
}

/// Finds the byte end (relative to `input`) of a multi-pair HTTP header value
/// (`Cookie`, `Set-Cookie`, `Authorization: Digest`) starting at `start`.
///
/// Always stops at `\r` or `\n` (HTTP header line boundary). In non-newline
/// snippets (e.g. a header embedded inside a JSON string or Rust `Debug`
/// output), stops at an unquoted, unbalanced structural `}`, `]`, or `"` while
/// preserving quoted parameter values (`param="value"`), quoted cookie names
/// or values (`"a"=1; sid=SECRET`, `"sid=SECRET"`), JSON-escaped `\"`,
/// and balanced `{...}` / `[...]` inside the value. Skips leading `[REDACTED]`
/// / `[REDACTED-JWT]` prefixes so smuggling or control-char-split suffixes
/// cannot hide behind `]`.
fn find_header_line_end(input: &str, start: usize) -> usize {
    let bytes = input.as_bytes();
    let mut scan_from = start;
    while let Some(prefix_len) = redaction_marker_prefix_len(&input[scan_from..]) {
        scan_from += prefix_len;
    }

    let mut idx = scan_from;
    let mut escaped = false;
    let mut in_quote = false;
    let mut brace_depth: usize = 0;
    let mut bracket_depth: usize = 0;

    while idx < bytes.len() {
        let b = bytes[idx];
        if matches!(b, b'\r' | b'\n') {
            if let Some(cont) = header_continuation_after(bytes, idx) {
                idx = cont;
                continue;
            }
            break;
        }
        if escaped {
            escaped = false;
            idx += 1;
            continue;
        }
        if b == b'\\' {
            escaped = true;
            idx += 1;
            continue;
        }
        if in_quote {
            if b == b'"' {
                in_quote = false;
            }
            idx += 1;
            continue;
        }
        match b {
            b'"' => {
                // Inside Digest / Cookie headers, quoted values may start the
                // header (`Cookie: "a"=1; sid=SECRET`, `Cookie: "sid=SECRET"`),
                // follow `=` (`username="u", response="SECRET"`), `;`, or an
                // obs-fold newline. An unescaped `"` at an enclosing JSON
                // structural boundary (`{"err":"Cookie: a=1; b=2","ok":true}`)
                // terminates the header value.
                let mut prev = idx;
                while prev > start && matches!(bytes[prev - 1], b' ' | b'\t') {
                    prev -= 1;
                }
                let after_quote_is_struct = bytes
                    .get(idx + 1)
                    .is_none_or(|&n| matches!(n, b',' | b'}' | b']' | b'\r' | b'\n'));
                if !after_quote_is_struct
                    && (prev == start || matches!(bytes[prev - 1], b'=' | b';' | b'\r' | b'\n'))
                {
                    in_quote = true;
                } else {
                    break;
                }
            }
            b'{' => brace_depth += 1,
            b'}' => {
                if brace_depth == 0 {
                    break;
                }
                brace_depth -= 1;
            }
            b'[' => bracket_depth += 1,
            b']' => {
                if bracket_depth == 0 {
                    break;
                }
                bracket_depth -= 1;
            }
            _ => {}
        }
        idx += 1;
    }
    idx
}

/// Single-pass O(n) redactor for unquoted HTTP header / `key: value` secret
/// lines (e.g. `Authorization: Basic ...`, `Authorization: Digest ...`,
/// `Cookie: ...`, `Set-Cookie: ...`, `access-token: ...`,
/// `x-amz-security-token: ...`, `x-api-key: ...`). Skips JSON-quoted keys
/// (handled by [`redact_json_fields_matching`]) and URL scheme separators.
fn redact_header_secret_fields(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut copy_from = 0;
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] != b':' {
            i += 1;
            continue;
        }
        // Skip URL scheme separator (`://`).
        if i + 2 < bytes.len() && bytes[i + 1] == b'/' && bytes[i + 2] == b'/' {
            i += 3;
            continue;
        }
        // Walk back over optional horizontal whitespace, then the ASCII header key.
        let mut key_end = i;
        while key_end > copy_from && matches!(bytes[key_end - 1], b' ' | b'\t') {
            key_end -= 1;
        }
        if key_end == 0 || bytes[key_end - 1] == b'"' {
            i += 1;
            continue;
        }
        let mut key_start = key_end;
        while key_start > 0
            && (bytes[key_start - 1].is_ascii_alphanumeric()
                || bytes[key_start - 1] == b'-'
                || bytes[key_start - 1] == b'_')
        {
            key_start -= 1;
        }
        let key = &input[key_start..key_end];
        let left_ok = key_start == 0 || !matches!(bytes[key_start - 1], b'.' | b'/');
        if !left_ok || !is_secret_key(key) {
            i += 1;
            continue;
        }

        let mut val_start = i + 1;
        while val_start < bytes.len() && matches!(bytes[val_start], b' ' | b'\t') {
            val_start += 1;
        }
        if val_start >= bytes.len() {
            break;
        }
        // Multi-pair `Cookie:` and `Set-Cookie:` headers carry `;`-separated
        // pairs where the session secret is often not the first pair and may
        // start with a quoted name/value (`Cookie: "a"=1; qdb_session=SECRET`).
        // Run before the single-quoted-value arm so the entire header line +
        // obs-fold continuations are scrubbed.
        if key.eq_ignore_ascii_case("cookie") || key.eq_ignore_ascii_case("set-cookie") {
            let val_end = find_header_line_end(input, val_start);
            if let Some(marker_len) = redaction_marker_prefix_len(&input[val_start..])
                && val_start + marker_len == val_end
            {
                i = val_end;
                continue;
            }
            if val_end > val_start {
                out.push_str(&input[copy_from..val_start]);
                out.push_str("[REDACTED]");
                copy_from = val_end;
                i = val_end;
                continue;
            }
            i = val_start;
            continue;
        }
        if matches!(bytes[val_start], b'"' | b'\'') {
            let quote = bytes[val_start];
            let inner_start = val_start + 1;
            let inner_end = find_unescaped_byte(bytes, inner_start, quote);
            out.push_str(&input[copy_from..inner_start]);
            out.push_str("[REDACTED]");
            if inner_end < bytes.len() {
                let ext_end = extend_header_continuations(input, inner_end + 1);
                out.push(quote as char);
                copy_from = ext_end;
                i = ext_end;
            } else {
                copy_from = bytes.len();
                i = bytes.len();
            }
            continue;
        }
        if bytes[val_start..].starts_with(b"\\\"") {
            let inner_start = val_start + 2;
            let inner_end = find_inner_escaped_quote(bytes, inner_start);
            out.push_str(&input[copy_from..inner_start]);
            out.push_str("[REDACTED]");
            if bytes[inner_end..].starts_with(b"\\\"") {
                let ext_end = extend_header_continuations(input, inner_end + 2);
                out.push_str("\\\"");
                copy_from = ext_end;
                i = ext_end;
            } else {
                copy_from = inner_end;
                i = inner_end;
            }
            continue;
        }
        if let Some(marker_len) = redaction_marker_len(&input[val_start..]) {
            let next_pos = val_start + marker_len;
            let ext_end = extend_header_continuations(input, next_pos);
            if ext_end > next_pos {
                out.push_str(&input[copy_from..val_start]);
                out.push_str("[REDACTED]");
                copy_from = ext_end;
                i = ext_end;
            } else {
                i = next_pos;
            }
            continue;
        }
        let first_end = find_unquoted_token_end(input, val_start);
        if first_end == val_start {
            let cont_end = extend_header_continuations(input, val_start);
            if cont_end > val_start {
                out.push_str(&input[copy_from..val_start]);
                out.push_str("[REDACTED]");
                copy_from = cont_end;
                i = cont_end;
            } else {
                i = val_start;
            }
            continue;
        }
        let first_tok = &input[val_start..first_end];

        if is_auth_header_key(key) && is_auth_scheme(first_tok) {
            let mut cred_start = first_end;
            while cred_start < bytes.len() && matches!(bytes[cred_start], b' ' | b'\t') {
                cred_start += 1;
            }
            if cred_start == bytes.len() {
                break;
            }
            if first_tok.eq_ignore_ascii_case("digest")
                || first_tok.eq_ignore_ascii_case("aws4-hmac-sha256")
            {
                let cred_end = find_header_line_end(input, cred_start);
                if let Some(marker_len) = redaction_marker_prefix_len(&input[cred_start..])
                    && cred_start + marker_len == cred_end
                {
                    i = cred_end;
                    continue;
                }
                if cred_end > cred_start {
                    out.push_str(&input[copy_from..cred_start]);
                    out.push_str("[REDACTED]");
                    copy_from = cred_end;
                    i = cred_end;
                    continue;
                }
            } else {
                if let Some(marker_len) = redaction_marker_len(&input[cred_start..]) {
                    let next_pos = cred_start + marker_len;
                    let ext_end = extend_header_continuations(input, next_pos);
                    if ext_end > next_pos {
                        out.push_str(&input[copy_from..cred_start]);
                        out.push_str("[REDACTED]");
                        copy_from = ext_end;
                        i = ext_end;
                    } else {
                        i = next_pos;
                    }
                    continue;
                }
                let base_end = find_quoted_credential_end(bytes, cred_start)
                    .unwrap_or_else(|| find_unquoted_token_end(input, cred_start));
                let cred_end = extend_header_continuations(input, base_end);
                if cred_end > cred_start {
                    out.push_str(&input[copy_from..cred_start]);
                    out.push_str("[REDACTED]");
                    copy_from = cred_end;
                    i = cred_end;
                    continue;
                }
            }
            i = cred_start;
            continue;
        }

        let full_end = extend_header_continuations(input, first_end);
        out.push_str(&input[copy_from..val_start]);
        out.push_str("[REDACTED]");
        copy_from = full_end;
        i = full_end;
    }

    out.push_str(&input[copy_from..]);
    out
}

/// Single-pass O(n) redactor for JSON-escaped nested secret fields
/// (`\"access_token\":\"...\"`, `\"token\": \"...\"`, `\"pin\": 123456`).
fn redact_escaped_json_fields(input: &str, matches_key: impl Fn(&str) -> bool) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut copy_from = 0;
    let mut i = 0;

    while i + 1 < bytes.len() {
        if bytes[i] != b'\\' || bytes[i + 1] != b'"' {
            i += 1;
            continue;
        }
        let key_start = i + 2;
        let close_key = find_inner_escaped_quote(bytes, key_start);
        if !bytes[close_key..].starts_with(b"\\\"") {
            i = close_key;
            continue;
        }
        let key = &input[key_start..close_key];
        if matches_key(key) {
            let mut j = close_key + 2;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b':' {
                j += 1;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if bytes[j..].starts_with(b"\\\"") {
                    let value_start = j + 2;
                    let value_end = find_inner_escaped_quote(bytes, value_start);
                    out.push_str(&input[copy_from..value_start]);
                    out.push_str("[REDACTED]");
                    copy_from = value_end;
                    i = if bytes[value_end..].starts_with(b"\\\"") {
                        value_end + 2
                    } else {
                        value_end
                    };
                    continue;
                } else if j < bytes.len() && (bytes[j].is_ascii_digit() || bytes[j] == b'-') {
                    let value_end = input[j..]
                        .find(|c: char| is_token_delimiter(c) || c == '\\')
                        .map_or(input.len(), |off| j + off);
                    out.push_str(&input[copy_from..j]);
                    out.push_str("[REDACTED]");
                    copy_from = value_end;
                    i = value_end;
                    continue;
                }
            }
        }
        i = close_key;
    }

    out.push_str(&input[copy_from..]);
    out
}

/// Single-pass O(n) redactor for Telegram Bot API token paths
/// (`/bot<digits>:<token>/...` or `/bot<digits>:<token>`), matched ASCII
/// case-insensitively on `/bot`.
fn redact_telegram_bot_paths(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut copy_from = 0;
    let mut i = 0;

    while i + 7 <= bytes.len() {
        if bytes[i] == b'/'
            && bytes[i + 1..i + 4].eq_ignore_ascii_case(b"bot")
            && bytes[i + 4].is_ascii_digit()
        {
            let mut d = i + 4;
            while d < bytes.len() && bytes[d].is_ascii_digit() {
                d += 1;
            }
            if d < bytes.len() && bytes[d] == b':' {
                let tok_start = d + 1;
                let tok_end = input[tok_start..]
                    .find(|c: char| {
                        !c.is_ascii()
                            || c.is_ascii_whitespace()
                            || matches!(
                                c,
                                '/' | '?'
                                    | '#'
                                    | '"'
                                    | '\''
                                    | ')'
                                    | ']'
                                    | '}'
                                    | '<'
                                    | '>'
                                    | ','
                                    | ';'
                                    | '&'
                                    | '\\'
                            )
                    })
                    .map_or(input.len(), |off| tok_start + off);
                if tok_end > tok_start {
                    out.push_str(&input[copy_from..i]);
                    out.push_str("/[REDACTED-BOT]");
                    copy_from = tok_end;
                    i = tok_end;
                    continue;
                }
            }
        }
        i += 1;
    }

    out.push_str(&input[copy_from..]);
    out
}

/// Single-pass O(n) redactor for AWS Signature Version 4 payloads
/// (`AWS4-HMAC-SHA256 Credential=... Signature=...`), including HTTP obs-fold
/// multiline continuation lines.
fn redact_aws_sigv4(input: &str) -> String {
    const PREFIX: &[u8] = b"aws4-hmac-sha256";
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut copy_from = 0;
    let mut i = 0;

    while i + PREFIX.len() < bytes.len() {
        if matches!(bytes[i], b'a' | b'A')
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
            && bytes[i..i + PREFIX.len()].eq_ignore_ascii_case(PREFIX)
            && matches!(bytes[i + PREFIX.len()], b' ' | b'\t')
        {
            let mut cred_start = i + PREFIX.len();
            while cred_start < bytes.len() && matches!(bytes[cred_start], b' ' | b'\t') {
                cred_start += 1;
            }
            let cred_end = find_header_line_end(input, cred_start);
            if let Some(marker_len) = redaction_marker_prefix_len(&input[cred_start..])
                && cred_start + marker_len == cred_end
            {
                i = cred_end;
                continue;
            }
            if cred_end > cred_start {
                out.push_str(&input[copy_from..cred_start]);
                out.push_str("[REDACTED]");
                copy_from = cred_end;
                i = cred_end;
                continue;
            }
            i = cred_start;
            continue;
        }
        i += 1;
    }

    out.push_str(&input[copy_from..]);
    out
}

/// Single-pass O(n) redactor for opaque `Bearer <token>` credentials (ASCII
/// case-insensitive `bearer ` followed by non-whitespace/non-delimiter token
/// bytes), even when the token is not JWT-shaped.
fn redact_bearer_tokens(input: &str) -> String {
    const BEARER_LEN: usize = 6; // "bearer"
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut copy_from = 0;
    let mut i = 0;

    while i + BEARER_LEN < bytes.len() {
        if matches!(bytes[i], b'b' | b'B')
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
            && bytes[i..i + BEARER_LEN].eq_ignore_ascii_case(b"bearer")
            && matches!(bytes[i + BEARER_LEN], b' ' | b'\t')
        {
            let mut tok_start = i + BEARER_LEN + 1;
            while tok_start < bytes.len() && matches!(bytes[tok_start], b' ' | b'\t') {
                tok_start += 1;
            }
            if let Some(marker_len) = redaction_marker_len(&input[tok_start..]) {
                i = tok_start + marker_len;
                continue;
            }
            let tok_end = find_quoted_credential_end(bytes, tok_start)
                .unwrap_or_else(|| find_unquoted_token_end(input, tok_start));
            if tok_end > tok_start {
                out.push_str(&input[copy_from..tok_start]);
                out.push_str("[REDACTED]");
                copy_from = tok_end;
                i = tok_end;
                continue;
            }
            i = tok_start;
            continue;
        }
        i += 1;
    }

    out.push_str(&input[copy_from..]);
    out
}

/// Redacts URL query parameters and known credential patterns from a string.
///
/// Replaces URL `userinfo@` credentials and query parameters (`?key=val&...`)
/// with `[REDACTED]` / `?[REDACTED]` for every scheme in [`REDACT_URL_SCHEMES`]
/// (http/https AND ws/wss, matched ASCII case-insensitively — the live feed URL
/// is `wss://`). Also redacts opaque `Bearer <token>` values and standalone
/// credential params (`token=`, `clientId=`, `dhanClientId=`, `pin=`, `totp=`,
/// `authType=`) outside of URLs as defense-in-depth.
///
/// # Performance
///
/// Auth is cold path. String allocation is acceptable.
///
/// # Examples
///
/// ```
/// use tickvault_common::sanitize::redact_url_params;
///
/// let raw = "error for url (https://auth.dhan.co/app/gen?dhanClientId=123&pin=456)";
/// let safe = redact_url_params(raw);
/// assert!(!safe.contains("123"));
/// assert!(!safe.contains("456"));
/// assert!(safe.contains("?[REDACTED]"));
///
/// // wss:// feed URL with the 24h JWT must also be fully redacted.
/// let ws = "TLS error: wss://api-feed.dhan.co?version=2&token=eyJabc&clientId=99&authType=2";
/// let safe_ws = redact_url_params(ws);
/// assert!(!safe_ws.contains("eyJabc"));
/// assert!(!safe_ws.contains("clientId=99"));
/// ```
pub fn redact_url_params(input: &str) -> String {
    if input.is_empty() {
        return String::new();
    }

    let result = redact_header_secret_fields(input);
    let result = redact_urls(&result);
    let result = redact_telegram_bot_paths(&result);
    let result = redact_aws_sigv4(&result);
    let result = redact_bearer_tokens(&result);
    let result = redact_escaped_json_fields(&result, is_secret_key);
    let result = redact_json_fields_matching(&result, is_secret_key);
    // Standalone (non-URL) credential params — defense-in-depth for log lines
    // that print bare or quoted/spaced `key = "value"` secret assignments.
    redact_secret_params(&result)
}

/// Every URL scheme whose query string may carry a secret. `wss://`/`ws://`
/// are CRITICAL: the Dhan live-feed URL is
/// `wss://api-feed.dhan.co?version=2&token=<JWT>&clientId=<ID>&authType=2`,
/// and a TLS/handshake error string embeds that full URL — without `wss://`
/// here, the 24h JWT would pass through unredacted into CloudWatch/app.log.
const REDACT_URL_SCHEMES: [&str; 4] = ["https://", "http://", "wss://", "ws://"];

/// Returns the byte start of the matched scheme in [`REDACT_URL_SCHEMES`]
/// immediately preceding `"://"` at `sep_pos`, matched ASCII
/// case-insensitively with a non-alphanumeric left boundary so prefixes like
/// `aws://` or `news://` are not misread as `ws://`.
fn match_url_scheme_before(bytes: &[u8], sep_pos: usize) -> Option<usize> {
    for scheme in REDACT_URL_SCHEMES {
        let name = &scheme.as_bytes()[..scheme.len() - 3];
        if sep_pos >= name.len() {
            let start = sep_pos - name.len();
            let left_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
            if left_ok && bytes[start..sep_pos].eq_ignore_ascii_case(name) {
                return Some(start);
            }
        }
    }
    None
}

/// Replaces URL `userinfo@` credentials and query parameters with `[REDACTED]`.
///
/// Scans ASCII case-insensitively for any scheme in [`REDACT_URL_SCHEMES`],
/// terminates the URL at whitespace or delimiter characters `)`, `"`, `'`, `<`,
/// `>` (preserving surrounding JSON/HTML/markup), strips any `userinfo@` in the
/// authority component, and replaces everything from `?` to the URL end with
/// `?[REDACTED]`. Single-pass O(n), UTF-8–safe, regex-free.
fn redact_urls(input: &str) -> String {
    let mut result = String::with_capacity(input.len());
    let mut remaining = input;

    while let Some(sep_pos) = remaining.find("://") {
        let Some(url_start) = match_url_scheme_before(remaining.as_bytes(), sep_pos) else {
            result.push_str(&remaining[..sep_pos + 3]);
            remaining = &remaining[sep_pos + 3..];
            continue;
        };

        // Copy everything before the URL.
        result.push_str(&remaining[..url_start]);
        let scheme_end = (sep_pos - url_start) + 3;
        remaining = &remaining[url_start..];

        // Find the end of the URL (whitespace, closing/quoting delimiters, or end-of-string).
        let url_end = remaining
            .find(|c: char| c.is_whitespace() || matches!(c, ')' | '"' | '\'' | '<' | '>'))
            .unwrap_or(remaining.len());

        let url = &remaining[..url_end];
        let scheme_prefix = &url[..scheme_end];
        let after_scheme = &url[scheme_end..];

        // RFC 3986 authority ends at the first `/`, `?`, or `#`.
        let authority_end = after_scheme
            .find(['/', '?', '#'])
            .unwrap_or(after_scheme.len());
        let authority = &after_scheme[..authority_end];
        let rest_of_url = &after_scheme[authority_end..];

        result.push_str(scheme_prefix);
        if let Some(at_pos) = authority.rfind('@') {
            result.push_str("[REDACTED]@");
            result.push_str(&authority[at_pos + 1..]);
        } else {
            result.push_str(authority);
        }

        // Check if URL has query params.
        if let Some(q_pos) = rest_of_url.find('?') {
            result.push_str(&rest_of_url[..q_pos]);
            result.push_str("?[REDACTED]");
        } else {
            result.push_str(rest_of_url);
        }

        remaining = &remaining[url_end..];
    }

    result.push_str(remaining);
    result
}

/// True when `key` is a standalone `key=value` credential parameter name.
/// Covers every key in [`is_secret_key`] plus Dhan's `authType` feed param.
#[inline]
fn is_secret_param_key(key: &str) -> bool {
    is_secret_key(key) || key.eq_ignore_ascii_case("authtype")
}

/// True when `c` terminates a standalone `key=value` query/form parameter.
#[inline]
fn is_param_delimiter(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '&' | ')' | '"' | '\'' | '<' | '>' | ';' | ',' | '}' | ']'
        )
}

/// Single-pass O(n) redactor for standalone `key=value` credential parameters
/// (ASCII case-insensitive on `key`, matched against [`is_secret_param_key`]).
///
/// Walks backward from each `=` across the full ASCII identifier
/// (`[A-Za-z0-9_-]`) so `PIN=`/`TOTP=`/`client_secret=`/`api_key=`/
/// `x-control-key=`/`totp_secret=` are scrubbed without corrupting unrelated
/// keys like `spin=`. Replaces `key=<value>` with `key=[REDACTED]` while
/// keeping existing `[REDACTED]` / `[REDACTED-JWT]` markers idempotent and
/// blocking marker-prefix smuggling (`token=[REDACTED]real_secret`).
fn redact_secret_params(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut result = String::with_capacity(input.len());
    let mut copy_from = 0;
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] != b'=' {
            i += 1;
            continue;
        }
        let mut key_end = i;
        while key_end > copy_from && matches!(bytes[key_end - 1], b' ' | b'\t') {
            key_end -= 1;
        }
        let mut key_start = key_end;
        while key_start > copy_from
            && (bytes[key_start - 1].is_ascii_alphanumeric()
                || matches!(bytes[key_start - 1], b'-' | b'_'))
        {
            key_start -= 1;
        }
        let key = input[key_start..key_end].trim_start_matches('-');
        if key.is_empty() || !is_secret_param_key(key) {
            i += 1;
            continue;
        }

        let mut value_start = i + 1;
        while value_start < bytes.len() && matches!(bytes[value_start], b' ' | b'\t') {
            value_start += 1;
        }
        if value_start >= bytes.len() {
            break;
        }
        if matches!(bytes[value_start], b'"' | b'\'') {
            let quote = bytes[value_start];
            let inner_start = value_start + 1;
            let inner_end = find_unescaped_byte(bytes, inner_start, quote);
            let inner = &input[inner_start..inner_end];
            if !inner.is_empty() && !matches!(inner, "[REDACTED]" | "[REDACTED-JWT]") {
                result.push_str(&input[copy_from..inner_start]);
                result.push_str("[REDACTED]");
                copy_from = inner_end;
            }
            i = inner_end;
            continue;
        }
        if bytes[value_start..].starts_with(b"\\\"") {
            let inner_start = value_start + 2;
            let inner_end = find_inner_escaped_quote(bytes, inner_start);
            let inner = &input[inner_start..inner_end];
            if !inner.is_empty() && !matches!(inner, "[REDACTED]" | "[REDACTED-JWT]") {
                result.push_str(&input[copy_from..inner_start]);
                result.push_str("[REDACTED]");
                copy_from = inner_end;
            }
            i = inner_end;
            continue;
        }

        let mut scan_from = value_start;
        while let Some(prefix_len) = redaction_marker_prefix_len(&input[scan_from..]) {
            scan_from += prefix_len;
        }
        let value_end = input[scan_from..]
            .find(is_param_delimiter)
            .map_or(input.len(), |off| scan_from + off);
        if value_end == value_start {
            i = value_start;
            continue;
        }
        if let Some(marker_len) = redaction_marker_prefix_len(&input[value_start..])
            && value_start + marker_len == value_end
        {
            i = value_end;
            continue;
        }

        result.push_str(&input[copy_from..value_start]);
        result.push_str("[REDACTED]");
        copy_from = value_end;
        i = value_end;
    }

    result.push_str(&input[copy_from..]);
    result
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// Is this string already an ILP-safe SYMBOL value, needing no sanitising?
///
/// # Why a `const fn` and not just calling [`sanitize_ilp_symbol`]
///
/// The ILP write paths pass CLOSED SETS of `&'static str` labels — the eight
/// segment names, `d20`/`d200`/`d5`, `bid`/`ask`, the feed names. Running the
/// sanitiser on them re-derives, at runtime, an answer that was fixed when the
/// constant was written. `sanitize_ilp_symbol` returns `Cow::Borrowed` for
/// clean input, so it ALLOCATES NOTHING and DHAT cannot see it — which is
/// exactly why it went unnoticed: the depth writer calls it FOUR times per row
/// and the tick writer twice, on a path whose own measured volume is
/// ~1.53e9 depth rows per session. That is billions of character scans a
/// session to re-confirm that the literal `"bid"` contains no comma.
///
/// This function answers the same question at COMPILE time, so a
/// `const _: () = assert!(ilp_symbol_is_clean(X));` beside each constant makes
/// a dirty label a BUILD FAILURE and the runtime scan unnecessary. That is
/// principle 2 in its literal form: O(1) — in fact zero — or fail at compile
/// time.
///
/// # Deliberately STRICTER than the sanitiser
///
/// Any byte outside printable ASCII is rejected, where `sanitize_ilp_symbol`
/// strips only the specific offenders. A byte scan cannot cheaply decide
/// `char::is_control` for the U+0080..U+009F range, and getting that wrong in
/// the permissive direction would emit malformed ILP. So this refuses
/// everything it is not certain about: a `true` result is a guarantee, a
/// `false` result only means "use the sanitiser". Every label in this
/// workspace is printable ASCII.
#[must_use]
pub const fn ilp_symbol_is_clean(input: &str) -> bool {
    if input.len() > ILP_SYMBOL_MAX_BYTES {
        return false;
    }
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        // Below 0x20 is ASCII control; 0x7F is DEL and above it is non-ASCII,
        // both refused rather than reasoned about. Comma and equals are the
        // ILP line-protocol delimiters.
        if b < 0x20 || b >= 0x7F || b == b',' || b == b'=' {
            return false;
        }
        i += 1;
    }
    true
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_empty_string() {
        assert_eq!(redact_url_params(""), "");
    }

    /// Regression: 2026-06-12 — `redact_urls` only matched `http(s)://`, so a
    /// TLS/handshake error embedding the live-feed `wss://...?token=<JWT>` URL
    /// leaked the 24h Dhan JWT verbatim into CloudWatch/app.log via the new WS
    /// disconnect/reconnect tracing logs. Both the scheme gap AND the missing
    /// `token=`/`clientId=` param fallbacks are covered here.
    #[test]
    fn test_redact_url_params_redacts_wss_feed_url_with_jwt() {
        let jwt = fake_jwt();
        let raw = format!(
            "Tls(HandshakeFailure) for wss://api-feed.dhan.co?version=2&token={jwt}&clientId=1106656882&authType=2"
        );
        let safe = redact_url_params(&raw);
        // The whole JWT must be gone.
        assert!(!safe.contains(&jwt), "JWT leaked: {safe}");
        // No 20-char window of the JWT survives.
        let jwt_bytes = jwt.as_bytes();
        for window in jwt_bytes.windows(20) {
            let frag = std::str::from_utf8(window).unwrap();
            assert!(
                !safe.contains(frag),
                "JWT fragment leaked: {frag} in {safe}"
            );
        }
        // The client id value must be gone too.
        assert!(!safe.contains("1106656882"), "clientId leaked: {safe}");
        // And the redaction marker must be present (the query string was hit).
        assert!(safe.contains("[REDACTED]"), "no redaction marker: {safe}");
    }

    /// `ws://` (non-TLS) scheme is also covered.
    #[test]
    fn test_redact_url_params_redacts_plain_ws_scheme() {
        let safe = redact_url_params("dial ws://host?token=eyJsecret&authType=2 failed");
        assert!(!safe.contains("eyJsecret"), "token leaked: {safe}");
        assert!(safe.contains("?[REDACTED]"), "query not redacted: {safe}");
    }

    /// Standalone (non-URL) `token=` / `clientId=` are redacted by the param
    /// fallback even with no recognized URL scheme present.
    #[test]
    fn test_redact_url_params_redacts_standalone_token_and_client_id() {
        let safe = redact_url_params("auth failed token=eyJraw clientId=42 done");
        assert!(!safe.contains("eyJraw"), "standalone token leaked: {safe}");
        assert!(
            !safe.contains("clientId=42"),
            "standalone clientId leaked: {safe}"
        );
    }

    /// Existing http(s):// redaction must STILL work (no regression).
    #[test]
    fn test_redact_url_params_still_redacts_https() {
        let safe = redact_url_params(
            "error for url (https://auth.dhan.co/app/gen?dhanClientId=123&pin=456)",
        );
        assert!(!safe.contains("123"));
        assert!(!safe.contains("456"));
        assert!(safe.contains("?[REDACTED]"));
    }

    // -----------------------------------------------------------------
    // capture_rest_error_body + redact_jwt_like (DHAN-REST-400, 2026-06-10)
    // -----------------------------------------------------------------

    /// A realistic JWT shape (3 base64url segments) for the redaction ratchet.
    fn fake_jwt() -> String {
        format!(
            "eyJ{}.eyJ{}.{}",
            "hbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9",
            "zdWIiOiIxMTA2NjU2ODgyIiwiZXhwIjoxNzgwMDAwMDAwfQ",
            "SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c"
        )
    }

    /// RATCHET (task DHAN-REST-400 item 1): no token substring may EVER
    /// appear in a captured body. Feeds a body that echoes the full JWT and
    /// asserts neither the token nor any 20-char window of it survives.
    #[test]
    fn test_capture_rest_error_body_redacts_jwt() {
        let jwt = fake_jwt();
        let body = format!(
            r#"{{"errorType":"Invalid_Authentication","errorCode":"DH-901","errorMessage":"token {jwt} rejected"}}"#
        );
        let out = capture_rest_error_body(&body);
        assert!(!out.contains(&jwt), "full JWT leaked: {out}");
        for start in 0..jwt.len().saturating_sub(20) {
            let window = &jwt[start..start + 20];
            assert!(
                !out.contains(window),
                "JWT window leaked: {window} in {out}"
            );
        }
        assert!(out.contains("[REDACTED-JWT]"), "marker missing: {out}");
    }

    #[test]
    fn test_capture_rest_error_body_preserves_dhan_error_fields() {
        let body = r#"{"errorType":"Invalid_Request","errorCode":"DH-905","errorMessage":"Missing required fields"}"#;
        let out = capture_rest_error_body(body);
        assert!(out.contains("Invalid_Request"));
        assert!(out.contains("DH-905"));
        assert!(out.contains("Missing required fields"));
    }

    #[test]
    fn test_capture_rest_error_body_truncates_to_300_chars() {
        let waf_page = "<html>blocked</html>".repeat(100);
        let out = capture_rest_error_body(&waf_page);
        assert_eq!(out.chars().count(), REST_BODY_CAPTURE_MAX_CHARS);
        assert!(out.starts_with("<html>blocked"));
    }

    #[test]
    fn test_capture_rest_raw_body_sample_truncates_to_600_chars() {
        let big = "0123456789".repeat(200);
        let out = capture_rest_raw_body_sample(&big);
        assert_eq!(out.chars().count(), REST_RAW_BODY_SAMPLE_MAX_CHARS);
        assert!(out.starts_with("0123456789"));
    }

    /// The widened sample runs the SAME redaction pipeline: a JWT echoed in
    /// a 2xx body can never survive into the 600-char sample.
    #[test]
    fn test_capture_rest_raw_body_sample_redacts_jwt() {
        let jwt = fake_jwt();
        let body = format!(r#"{{"open":[],"note":"token {jwt} echoed"}}"#);
        let out = capture_rest_raw_body_sample(&body);
        assert!(!out.contains(&jwt), "full JWT leaked: {out}");
        assert!(out.contains("[REDACTED-JWT]"), "marker missing: {out}");
    }

    /// A short benign columnar body passes through unmodified (the whole
    /// point of the sample — the envelope shape must survive).
    #[test]
    fn test_capture_rest_raw_body_sample_passes_columnar_envelope_through() {
        let body = r#"{"open":[],"high":[],"low":[],"close":[],"volume":[],"timestamp":[]}"#;
        assert_eq!(capture_rest_raw_body_sample(body), body);
    }

    #[test]
    fn test_capture_rest_error_body_utf8_boundary_safe() {
        let body = "😀".repeat(REST_BODY_CAPTURE_MAX_CHARS * 2);
        let out = capture_rest_error_body(&body);
        assert_eq!(out.chars().count(), REST_BODY_CAPTURE_MAX_CHARS);
        assert!(out.chars().all(|c| c == '😀'));
    }

    #[test]
    fn test_capture_rest_error_body_strips_control_chars() {
        let out = capture_rest_error_body("line1\nline2\r\tline3\0end");
        assert!(!out.contains('\n'));
        assert!(!out.contains('\r'));
        assert!(!out.contains('\t'));
        assert!(!out.contains('\0'));
        assert_eq!(out, "line1line2line3end");
    }

    #[test]
    fn test_capture_rest_error_body_composes_url_param_redaction() {
        let body =
            "retry url https://auth.dhan.co/app/gen?dhanClientId=1106656882&pin=785478 failed";
        let out = capture_rest_error_body(body);
        assert!(!out.contains("1106656882"), "client ID leaked: {out}");
        assert!(!out.contains("785478"), "PIN leaked: {out}");
        assert!(out.contains("?[REDACTED]"));
    }

    #[test]
    fn test_capture_rest_error_body_empty_is_empty() {
        assert_eq!(capture_rest_error_body(""), "");
    }

    /// RATCHET (order-of-operations hole, found in self-review 2026-06-10):
    /// a token split by an embedded control char must NOT be re-joined into
    /// a leakable contiguous string. Control-strip runs BEFORE redaction.
    #[test]
    fn test_capture_rest_error_body_redacts_control_char_split_jwt() {
        let jwt = fake_jwt();
        let (head, tail) = jwt.split_at(8);
        let body = format!("token {head}\n{tail} rejected");
        let out = capture_rest_error_body(&body);
        assert!(!out.contains(&jwt), "re-joined JWT leaked: {out}");
        for start in 0..jwt.len().saturating_sub(20) {
            let window = &jwt[start..start + 20];
            assert!(
                !out.contains(window),
                "JWT window leaked: {window} in {out}"
            );
        }
    }

    #[test]
    fn test_redact_jwt_like_replaces_token() {
        let jwt = fake_jwt();
        let out = redact_jwt_like(&format!("token={jwt} end"));
        assert!(!out.contains(&jwt));
        assert!(out.contains("[REDACTED-JWT]"));
        assert!(out.ends_with(" end"));
    }

    /// RATCHET (security review 2026-06-10, HIGH): an OPAQUE (non-`eyJ`)
    /// credential echoed in a known JSON token field must still be redacted.
    #[test]
    fn test_capture_rest_error_body_redacts_opaque_token_json_fields() {
        let body = r#"{"errorCode":"DH-901","accessToken":"opaque-key-9f8e7d6c5b4a3210","access_token": "another-opaque-value-123456","refreshToken":"rt-aabbccddeeff00112233","app_secret":"shh-secret-value-998877"}"#;
        let out = capture_rest_error_body(body);
        for leaked in [
            "opaque-key-9f8e7d6c5b4a3210",
            "another-opaque-value-123456",
            "rt-aabbccddeeff00112233",
            "shh-secret-value-998877",
        ] {
            assert!(
                !out.contains(leaked),
                "credential leaked: {leaked} in {out}"
            );
        }
        assert!(out.contains("DH-901"), "error field must survive: {out}");
        assert!(out.contains("[REDACTED]"));
    }

    /// RATCHET (security review 2026-06-10, MEDIUM): a percent-encoded JWT
    /// fragment must not split the redaction run and leak.
    #[test]
    fn test_redact_jwt_like_handles_percent_encoded_run() {
        let body = "token eyJhbGciOiJIUzI1%2BNiIsInR5cCI6IkpXVCJ9 end";
        let out = redact_jwt_like(body);
        assert!(!out.contains("hbGciOiJIUzI1"), "encoded JWT leaked: {out}");
        assert!(out.contains("[REDACTED-JWT]"));
    }

    #[test]
    fn test_redact_jwt_like_keeps_short_eyj_prose() {
        // "eyJ" with a short tail is not a token — must survive verbatim.
        let input = "the prefix eyJabc is not a token";
        assert_eq!(redact_jwt_like(input), input);
    }

    #[test]
    fn test_redact_jwt_like_multiple_tokens_all_redacted() {
        let jwt = fake_jwt();
        let out = redact_jwt_like(&format!("a {jwt} b {jwt} c"));
        assert!(!out.contains(&jwt));
        assert_eq!(out.matches("[REDACTED-JWT]").count(), 2);
    }

    #[test]
    fn test_rest_body_capture_max_chars_is_300() {
        // Pin the constant (task: bounded ≤300 chars).
        assert_eq!(REST_BODY_CAPTURE_MAX_CHARS, 300);
    }

    #[test]
    fn test_no_url_no_params() {
        let input = "some plain error message";
        assert_eq!(redact_url_params(input), input);
    }

    #[test]
    fn test_url_without_query_params() {
        let input = "error for url (https://auth.dhan.co/app/generateAccessToken)";
        assert_eq!(redact_url_params(input), input);
    }

    #[test]
    fn test_url_with_query_params_redacted() {
        let input = "error sending request for url (https://auth.dhan.co/app/generateAccessToken?dhanClientId=1106656882&pin=785478&totp=782561)";
        let output = redact_url_params(input);
        assert!(
            !output.contains("1106656882"),
            "client ID must not appear: {output}"
        );
        assert!(!output.contains("785478"), "PIN must not appear: {output}");
        assert!(!output.contains("782561"), "TOTP must not appear: {output}");
        assert!(
            output.contains("?[REDACTED]"),
            "must contain redaction marker: {output}"
        );
        assert!(
            output.contains("generateAccessToken"),
            "URL path must be preserved: {output}"
        );
    }

    #[test]
    fn test_exact_reqwest_error_format() {
        // This is the exact format from the Telegram screenshot
        let input = "generateAccessToken request failed: error sending request for url (https://auth.dhan.co/app/generateAccessToken?dhanClientId=1106656882&pin=785478&totp=772509)";
        let output = redact_url_params(input);
        assert!(!output.contains("1106656882"));
        assert!(!output.contains("785478"));
        assert!(!output.contains("772509"));
        assert!(output.contains("generateAccessToken request failed"));
        assert!(output.contains("?[REDACTED]"));
    }

    #[test]
    fn test_multiple_urls_all_redacted() {
        let input = "tried https://a.com/x?secret=123 then https://b.com/y?key=456";
        let output = redact_url_params(input);
        assert!(!output.contains("123"), "first URL param leaked: {output}");
        assert!(!output.contains("456"), "second URL param leaked: {output}");
    }

    #[test]
    fn test_url_at_end_of_string() {
        let input = "error at https://api.com/path?token=secret123";
        let output = redact_url_params(input);
        assert!(
            !output.contains("secret123"),
            "param at end leaked: {output}"
        );
        assert!(output.contains("?[REDACTED]"));
    }

    #[test]
    fn test_http_url_also_redacted() {
        let input = "url (http://insecure.com/api?key=abc123)";
        let output = redact_url_params(input);
        assert!(
            !output.contains("abc123"),
            "http URL param leaked: {output}"
        );
    }

    #[test]
    fn test_standalone_dhan_client_id_redacted() {
        let input = "response contained dhanClientId=1106656882 in body";
        let output = redact_url_params(input);
        assert!(
            !output.contains("1106656882"),
            "standalone client ID leaked: {output}"
        );
        assert!(output.contains("dhanClientId=[REDACTED]"));
    }

    #[test]
    fn test_standalone_pin_redacted() {
        let input = "error: pin=785478 was invalid";
        let output = redact_url_params(input);
        assert!(
            !output.contains("785478"),
            "standalone PIN leaked: {output}"
        );
        assert!(output.contains("pin=[REDACTED]"));
    }

    #[test]
    fn test_standalone_totp_redacted() {
        let input = "TOTP rejected: totp=772509";
        let output = redact_url_params(input);
        assert!(
            !output.contains("772509"),
            "standalone TOTP leaked: {output}"
        );
        assert!(output.contains("totp=[REDACTED]"));
    }

    #[test]
    fn test_preserves_url_path() {
        let input = "error for url (https://auth.dhan.co/app/generateAccessToken?dhanClientId=123)";
        let output = redact_url_params(input);
        assert!(
            output.contains("/app/generateAccessToken"),
            "URL path lost: {output}"
        );
    }

    #[test]
    fn test_preserves_surrounding_text() {
        let input = "prefix https://x.com/a?b=c suffix";
        let output = redact_url_params(input);
        assert!(output.starts_with("prefix "), "prefix lost: {output}");
        assert!(output.ends_with(" suffix"), "suffix lost: {output}");
    }

    #[test]
    fn test_multibyte_utf8_em_dash_does_not_panic() {
        // Exact format from NotificationEvent — contains `—` (em dash, 3 bytes).
        let input = "attempt 1: Dhan authentication failed: generateAccessToken request failed: error sending request for url (https://auth.dhan.co/app/generateAccessToken?[REDACTED]) — retrying in 0s";
        let output = redact_url_params(input);
        assert!(output.contains("—"), "em dash must be preserved: {output}");
        assert!(
            output.contains("?[REDACTED]"),
            "URL must still be redacted: {output}"
        );
    }

    #[test]
    fn test_multibyte_utf8_around_url() {
        // Non-ASCII characters before and after a URL
        let input = "errör at https://x.com/api?key=secret — done";
        let output = redact_url_params(input);
        assert!(!output.contains("secret"), "param leaked: {output}");
        assert!(output.contains("errör"), "leading UTF-8 lost: {output}");
        assert!(output.contains("— done"), "trailing UTF-8 lost: {output}");
    }

    #[test]
    fn test_dhan_auth_full_error_with_body() {
        let input = "Dhan authentication failed: generateAccessToken request failed: error sending request for url (https://auth.dhan.co/app/generateAccessToken?dhanClientId=1106656882&pin=785478&totp=772509)";
        let output = redact_url_params(input);
        assert!(!output.contains("1106656882"));
        assert!(!output.contains("785478"));
        assert!(!output.contains("772509"));
        assert!(output.contains("Dhan authentication failed"));
    }

    #[test]
    fn test_both_http_and_https_urls_in_same_string() {
        // Exercises the (Some(h), Some(hs)) branch at line 64 where
        // both http:// and https:// are found in the remaining string.
        let input =
            "tried http://example.com/api?secret=abc then https://auth.dhan.co/app?token=xyz";
        let output = redact_url_params(input);
        assert!(
            !output.contains("secret=abc"),
            "http params leaked: {output}"
        );
        assert!(
            !output.contains("token=xyz"),
            "https params leaked: {output}"
        );
        assert!(output.contains("tried"), "prefix lost: {output}");
        assert!(output.contains("then"), "middle text lost: {output}");
    }

    #[test]
    fn test_http_before_https_redacts_both() {
        // http:// appears first — the min(h, hs) path picks it
        let input = "see http://a.com?k=v and https://b.com?s=t end";
        let output = redact_url_params(input);
        assert!(!output.contains("k=v"), "http param leaked: {output}");
        assert!(!output.contains("s=t"), "https param leaked: {output}");
    }

    #[test]
    fn test_https_before_http_redacts_both() {
        // https:// appears first — the min(h, hs) path picks it
        let input = "see https://b.com?s=t and http://a.com?k=v end";
        let output = redact_url_params(input);
        assert!(!output.contains("s=t"), "https param leaked: {output}");
        assert!(!output.contains("k=v"), "http param leaked: {output}");
    }

    // -----------------------------------------------------------------
    // sanitize_audit_string (Wave-2-D Item 9 hardening)
    // -----------------------------------------------------------------

    #[test]
    fn test_sanitize_audit_string_empty_returns_empty() {
        assert_eq!(sanitize_audit_string(""), "");
    }

    #[test]
    fn test_sanitize_ilp_string_empty_returns_empty() {
        assert_eq!(sanitize_ilp_string(""), "");
    }

    #[test]
    fn test_sanitize_ilp_string_preserves_json_commas_and_punctuation() {
        // The audit `field_deltas` JSON MUST survive intact — commas/colons/
        // brackets/quotes are literal-safe inside an ILP STRING field. (The
        // SYMBOL sanitiser would strip the commas and corrupt the JSON.)
        let json = r#"{"lot_size":[1000,200],"tick_size":[0.05,0.01]}"#;
        assert_eq!(sanitize_ilp_string(json), json);
        // Single quotes are NOT doubled (that's the SQL sanitiser's job).
        assert_eq!(sanitize_ilp_string("O'Brien & Co"), "O'Brien & Co");
        // Equals + semicolons preserved (literal-safe in a quoted string).
        assert_eq!(sanitize_ilp_string("a=b; c-d"), "a=b; c-d");
    }

    #[test]
    fn test_sanitize_ilp_string_strips_control_and_bidi() {
        // Control chars, BiDi override, zero-width, BOM are stripped.
        let dirty = "ABC\n\t\u{202e}DEF\u{200b}\u{feff}";
        assert_eq!(sanitize_ilp_string(dirty), "ABCDEF");
    }

    #[test]
    fn test_sanitize_ilp_string_truncates_to_max_len() {
        let long = "x".repeat(MAX_AUDIT_STR_LEN + 50);
        assert_eq!(
            sanitize_ilp_string(&long).chars().count(),
            MAX_AUDIT_STR_LEN
        );
    }

    #[test]
    fn test_sanitize_audit_string_doubles_single_quote() {
        let out = sanitize_audit_string("RELIANCE's pre-open close was missing");
        assert!(out.contains("''"));
        assert!(!out.contains("RELIANCE's"));
    }

    #[test]
    fn test_sanitize_audit_string_strips_newlines() {
        let out = sanitize_audit_string("line1\nline2\rline3\0end");
        assert!(!out.contains('\n'));
        assert!(!out.contains('\r'));
        assert!(!out.contains('\0'));
        assert_eq!(out, "line1line2line3end");
    }

    #[test]
    fn test_sanitize_audit_string_strips_control_chars() {
        // ASCII bell (0x07) and tab (0x09) — both removed.
        let out = sanitize_audit_string("a\x07b\tc");
        assert_eq!(out, "abc");
    }

    #[test]
    fn test_sanitize_audit_string_preserves_space() {
        let out = sanitize_audit_string("hello world");
        assert_eq!(out, "hello world");
    }

    #[test]
    fn test_sanitize_audit_string_preserves_utf8() {
        let out = sanitize_audit_string("errör — done");
        assert!(out.contains("errör"));
        assert!(out.contains("—"));
    }

    #[test]
    fn test_sanitize_audit_string_truncates_to_max_len() {
        let huge = "x".repeat(MAX_AUDIT_STR_LEN * 2);
        let out = sanitize_audit_string(&huge);
        assert_eq!(out.chars().count(), MAX_AUDIT_STR_LEN);
    }

    #[test]
    fn test_sanitize_audit_string_truncation_is_utf8_char_boundary() {
        // 4-byte char (😀 = U+1F600). Build input where truncation
        // cap would fall mid-multi-byte if byte-wise.
        let mut huge = String::new();
        for _ in 0..(MAX_AUDIT_STR_LEN * 2) {
            huge.push('😀');
        }
        let out = sanitize_audit_string(&huge);
        // Truncation done by char count, so result is still valid UTF-8
        // and all chars are 😀.
        assert_eq!(out.chars().count(), MAX_AUDIT_STR_LEN);
        for ch in out.chars() {
            assert_eq!(ch, '😀');
        }
    }

    #[test]
    fn test_sanitize_audit_string_strips_ascii_delete() {
        let out = sanitize_audit_string("a\x7fb");
        assert_eq!(out, "ab");
    }

    #[test]
    fn test_sanitize_audit_string_strips_c1_controls() {
        // U+0080..U+009F C1 controls — invisible in many fonts but
        // breakable in some terminals.
        let mut input = String::from("hello");
        input.push('\u{0080}');
        input.push('\u{0085}'); // NEL — newline-equivalent in some renderers
        input.push('\u{009F}');
        input.push('w');
        input.push('o');
        input.push('r');
        input.push('l');
        input.push('d');
        let out = sanitize_audit_string(&input);
        assert_eq!(out, "helloworld");
    }

    #[test]
    fn test_sanitize_audit_string_strips_bidi_override() {
        // Wave-2-D adversarial review (MEDIUM) — U+202E RIGHT-TO-LEFT
        // OVERRIDE is the classic "Trojan Source" attack vector.
        let evil = "innocent\u{202e} -- malicious";
        let out = sanitize_audit_string(evil);
        assert!(!out.contains('\u{202e}'), "bidi override must be stripped");
        // Surrounding text preserved.
        assert!(out.contains("innocent"));
        assert!(out.contains("malicious"));
    }

    #[test]
    fn test_sanitize_audit_string_strips_zero_width_chars() {
        // ZWSP (U+200B), ZWNJ (U+200C), ZWJ (U+200D), LRM (U+200E), RLM (U+200F)
        let mut input = String::from("a");
        input.push('\u{200b}');
        input.push('\u{200c}');
        input.push('\u{200d}');
        input.push('\u{200e}');
        input.push('\u{200f}');
        input.push('b');
        let out = sanitize_audit_string(&input);
        assert_eq!(out, "ab");
    }

    #[test]
    fn test_sanitize_audit_string_strips_bom() {
        let input = "\u{feff}hello";
        let out = sanitize_audit_string(input);
        assert_eq!(out, "hello");
    }

    #[test]
    fn test_sanitize_audit_string_blocks_sql_newline_injection() {
        // Adversarial: attacker-controlled diagnostic with embedded SQL.
        let evil = "innocent\n', 0); DROP TABLE order_audit; --";
        let out = sanitize_audit_string(evil);
        assert!(!out.contains('\n'), "newline must be stripped");
        // Single quotes are doubled, breaking the injected literal.
        assert!(out.contains("''"));
        // The attempt to break out of the SQL string literal therefore
        // yields a still-quoted (and quote-doubled) literal — safe.
    }

    #[test]
    fn test_max_audit_str_len_is_1024() {
        // Pin the constant so a future "let's bump to 64KB" PR is
        // forced to update tests + dashboards together.
        assert_eq!(MAX_AUDIT_STR_LEN, 1024);
    }

    #[test]
    fn test_sanitize_audit_string_strips_semicolon_strict() {
        // Wave 3-C adversarial review (security-reviewer, 2026-04-28):
        // belt-and-suspenders SQL-structural strip.
        let out = sanitize_audit_string("a;b;c");
        assert_eq!(out, "abc");
    }

    #[test]
    fn test_sanitize_audit_string_strips_double_dash_strict() {
        let out = sanitize_audit_string("a--b");
        assert_eq!(out, "ab", "both dashes of `--` must be removed");
    }

    #[test]
    fn test_sanitize_audit_string_preserves_single_dash() {
        let out = sanitize_audit_string("ATM-strike-25");
        assert_eq!(
            out, "ATM-strike-25",
            "single dash legitimately appears in symbol/strike strings"
        );
    }

    #[test]
    fn test_sanitize_audit_string_strips_triple_dash_first_pair() {
        // `---` reads as `--` then `-`. The pair is stripped, the
        // trailing single dash is preserved.
        let out = sanitize_audit_string("a---b");
        assert_eq!(
            out, "a-b",
            "first two dashes form `--`, stripped; trailing dash retained"
        );
    }

    #[test]
    fn test_sanitize_audit_string_combined_quote_semicolon_dash_attack() {
        // Wave 3-C: quote-escape AND structural-strip both close the
        // door on a triple-vector payload.
        let evil = "ok'); DROP TABLE x; --";
        let out = sanitize_audit_string(evil);
        assert!(out.contains("''"), "quote doubled");
        assert!(!out.contains(';'), "semicolons stripped");
        assert!(!out.contains("--"), "comment markers stripped");
    }

    // -----------------------------------------------------------------
    // sanitize_ilp_symbol (Audit-2026-05-03 H3 — canonical ILP sanitiser)
    // -----------------------------------------------------------------

    #[test]
    fn test_sanitize_ilp_symbol_clean_input_borrows_zero_alloc() {
        let out = sanitize_ilp_symbol("NIFTY");
        assert_eq!(out, "NIFTY");
        let borrowed = matches!(out, std::borrow::Cow::Borrowed(_));
        assert!(borrowed, "clean input must not allocate");
    }

    #[test]
    fn test_sanitize_ilp_symbol_strips_newline() {
        let out = sanitize_ilp_symbol("NIFTY\n50");
        assert_eq!(out, "NIFTY50");
    }

    #[test]
    fn test_sanitize_ilp_symbol_strips_carriage_return() {
        let out = sanitize_ilp_symbol("BANK\rNIFTY");
        assert_eq!(out, "BANKNIFTY");
    }

    #[test]
    fn test_sanitize_ilp_symbol_strips_comma() {
        let out = sanitize_ilp_symbol("RELIANCE,INDUSTRIES");
        assert_eq!(out, "RELIANCEINDUSTRIES");
    }

    #[test]
    fn test_sanitize_ilp_symbol_strips_equals() {
        let out = sanitize_ilp_symbol("a=b=c");
        assert_eq!(out, "abc");
    }

    #[test]
    fn test_sanitize_ilp_symbol_strips_control_chars() {
        let out = sanitize_ilp_symbol("a\x00b\x07c\x1fd");
        assert_eq!(out, "abcd");
    }

    #[test]
    fn test_sanitize_ilp_symbol_preserves_unicode() {
        let clean = "ETF—NIFTY50";
        let out = sanitize_ilp_symbol(clean);
        assert_eq!(out, "ETF—NIFTY50");
    }

    #[test]
    fn test_sanitize_ilp_symbol_empty_string_borrowed() {
        let out = sanitize_ilp_symbol("");
        assert_eq!(out, "");
        let borrowed = matches!(out, std::borrow::Cow::Borrowed(_));
        assert!(borrowed, "empty input must not allocate");
    }

    #[test]
    fn test_sanitize_ilp_symbol_caps_at_max_bytes() {
        let huge = "x".repeat(ILP_SYMBOL_MAX_BYTES * 2);
        let out = sanitize_ilp_symbol(&huge);
        assert_eq!(out.len(), ILP_SYMBOL_MAX_BYTES);
    }

    #[test]
    fn test_sanitize_ilp_symbol_cap_truncation_respects_utf8_boundary() {
        // Build a string of 4-byte characters (😀 = U+1F600). If the
        // truncation cap fell mid-multi-byte sequence, the resulting
        // String would panic on UTF-8 validation. Verify it doesn't.
        let mut input = String::new();
        for _ in 0..(ILP_SYMBOL_MAX_BYTES * 2 / 4) {
            input.push('😀');
        }
        let out = sanitize_ilp_symbol(&input);
        // Output is valid UTF-8 (no panic), and bytes ≤ cap.
        assert!(out.len() <= ILP_SYMBOL_MAX_BYTES);
        // Every char must still be 😀 (4 bytes each).
        for ch in out.chars() {
            assert_eq!(ch, '😀');
        }
    }

    #[test]
    fn test_sanitize_ilp_symbol_cap_walks_back_to_char_boundary() {
        // 3-byte chars ('₹' = U+20B9): 256 % 3 == 1, so the byte cap lands
        // MID-character and the boundary walk must step `end` back — the
        // complement of the 4-byte test above where 256 % 4 == 0 lands
        // exactly on a boundary and the walk never runs.
        let input = "₹".repeat(100); // 300 bytes > ILP_SYMBOL_MAX_BYTES
        let out = sanitize_ilp_symbol(&input);
        assert_eq!(out.len(), ILP_SYMBOL_MAX_BYTES - 1); // 255 = 85 chars × 3 B
        assert!(out.chars().all(|c| c == '₹'));
    }

    #[test]
    fn test_sanitize_audit_string_strips_bidi_isolates() {
        // U+2066 LRI ..= U+2069 PDI (bidi ISOLATES — distinct from the
        // U+202A..U+202E override range) must be stripped: they can
        // reverse-render Telegram text and break grep/jq on audit logs.
        let out = sanitize_audit_string("a\u{2066}b\u{2067}c\u{2068}d\u{2069}e");
        assert_eq!(out, "abcde");
    }

    #[test]
    fn test_redact_json_field_key_without_colon_left_untouched() {
        // The key token appearing WITHOUT a following colon is not a JSON
        // field assignment — nothing may be redacted and nothing dropped.
        let input = "{\"accessToken\" \"abc\"}";
        let out = redact_json_string_field(input, "accessToken");
        assert_eq!(out, input);
    }

    #[test]
    fn test_redact_json_field_non_string_value_left_untouched() {
        // Non-scalar values (null, booleans, objects, arrays) are left untouched;
        // numeric secret values (e.g. PIN, TOTP, dhanClientId) ARE redacted.
        for untouched in [
            r#"{"accessToken": null}"#,
            r#"{"accessToken": true}"#,
            r#"{"accessToken": {}}"#,
        ] {
            let out = redact_json_string_field(untouched, "accessToken");
            assert_eq!(out, untouched);
        }
        assert_eq!(
            redact_json_string_field(r#"{"accessToken": 12345}"#, "accessToken"),
            r#"{"accessToken": [REDACTED]}"#
        );
    }

    #[test]
    fn test_ilp_symbol_max_bytes_is_256() {
        // Pin the constant so a future "let's bump to 1KB" PR is
        // forced to update tests + dashboards together.
        assert_eq!(ILP_SYMBOL_MAX_BYTES, 256);
    }

    // -----------------------------------------------------------------
    // 2026-08-26: the BiDi / zero-width / BOM class in a SYMBOL value.
    //
    // Found by asking whether `ilp_symbol_is_clean(sanitize_ilp_symbol(x))`
    // holds. It does NOT, and it should not — the const predicate refuses
    // every non-ASCII byte on purpose. But probing it surfaced a REAL
    // asymmetry underneath: `sanitize_ilp_string` has stripped this class
    // since the Wave-2-D audit and `sanitize_ilp_symbol` never did, while
    // the vendor CSV fields that reach it (`symbol_name`,
    // `underlying_symbol`, `isin`) are SYMBOL columns — the interned,
    // GROUP-BY, WHERE-clause type where a lookalike is worse than a
    // corruption, because it is invisible.
    // -----------------------------------------------------------------

    /// The consequence, stated as the thing an operator would actually hit:
    /// two byte-DIFFERENT inputs that render identically must become the
    /// SAME symbol, so `WHERE symbol_name = 'NIFTY'` cannot silently miss
    /// rows.
    #[test]
    fn test_sanitize_ilp_symbol_lookalikes_collapse_to_one_symbol() {
        let plain = sanitize_ilp_symbol("NIFTY").into_owned();
        for lookalike in [
            "NIF\u{200b}TY",         // zero-width space
            "\u{feff}NIFTY",         // leading BOM, the ordinary CSV shape
            "NIFTY\u{200d}",         // zero-width joiner
            "NIF\u{202e}TY",         // right-to-left override
            "\u{2066}NIFTY\u{2069}", // BiDi isolate pair
        ] {
            assert_eq!(
                sanitize_ilp_symbol(lookalike).as_ref(),
                plain,
                "{lookalike:?} must not become a second, identical-looking symbol"
            );
        }
    }

    /// The over-stripping guard, and it is the half that matters: the fix
    /// must not become "discard every non-ASCII character", which would be
    /// data loss dressed as safety. Legitimate non-ASCII survives.
    #[test]
    fn test_sanitize_ilp_symbol_preserves_legitimate_non_ascii() {
        for keep in ["ETF—NIFTY50", "CAFÉ", "₹500CE", "NIFTY😀"] {
            assert_eq!(
                sanitize_ilp_symbol(keep).as_ref(),
                keep,
                "{keep:?} is legitimate vendor text and must pass through"
            );
        }
    }

    /// Drift guard for the reason the predicate was extracted at all: the
    /// fast path (`needs_strip` → borrow) and the filter (which actually
    /// strips) are two readers of one list. If they ever disagree, either a
    /// borrow returns unsanitised input, or an allocation returns something
    /// byte-identical to what it was given. Borrowed MUST mean unchanged.
    #[test]
    fn test_sanitize_ilp_symbol_borrowed_iff_unchanged() {
        for input in [
            "NIFTY",
            "",
            "IDX_I",
            "ETF—NIFTY50",
            "a,b",
            "a=b",
            "a\nb",
            "a\u{200b}b",
            "\u{feff}a",
            "a\u{202e}b",
            "a\u{0080}b",
            "NIFTY😀",
        ] {
            let out = sanitize_ilp_symbol(input);
            let borrowed = matches!(out, std::borrow::Cow::Borrowed(_));
            assert_eq!(
                borrowed,
                out.as_ref() == input,
                "borrow/strip disagreement on {input:?}: borrowed={borrowed}, \
                 output={:?}",
                out.as_ref()
            );
        }
    }

    /// Sanitising twice must equal sanitising once. A sanitiser that is not
    /// idempotent means the value that reaches the database depends on how
    /// many writers it passed through.
    #[test]
    fn test_sanitize_ilp_symbol_is_idempotent() {
        for input in [
            "NIFTY",
            "NIF\u{200b}TY",
            "\u{feff}a,b=c\nd",
            &"x".repeat(ILP_SYMBOL_MAX_BYTES + 7),
            &"₹".repeat(120),
        ] {
            let once = sanitize_ilp_symbol(input).into_owned();
            let twice = sanitize_ilp_symbol(&once).into_owned();
            assert_eq!(once, twice, "not idempotent for {input:?}");
        }
    }

    /// The output can never carry an ILP-structural character, whatever the
    /// input — the guarantee the ILP encoder is entitled to assume.
    #[test]
    fn test_sanitize_ilp_symbol_output_is_never_ilp_structural() {
        for input in [
            "a,b=c\nd\re",
            "\u{feff}\u{200b}\u{202e}",
            "\u{0000}\u{001f}\u{007f}\u{0085}\u{009f}",
            "normal",
        ] {
            let out = sanitize_ilp_symbol(input);
            assert!(
                !out.chars().any(super::symbol_char_is_banned),
                "banned char survived from {input:?} into {:?}",
                out.as_ref()
            );
            assert!(out.len() <= ILP_SYMBOL_MAX_BYTES);
        }
    }

    /// The two functions are NOT round-trip partners, and this pins that on
    /// purpose so nobody later "fixes" the sanitiser to satisfy an
    /// invariant that was never the contract. `ilp_symbol_is_clean` answers
    /// a compile-time question about `&'static str` constants and refuses
    /// everything it cannot cheaply reason about; the sanitiser handles
    /// real vendor data and keeps it.
    #[test]
    fn test_is_clean_is_deliberately_stricter_than_the_sanitiser() {
        let sanitised = sanitize_ilp_symbol("CAFÉ");
        assert_eq!(sanitised.as_ref(), "CAFÉ", "non-ASCII must survive");
        assert!(
            !ilp_symbol_is_clean(sanitised.as_ref()),
            "if this ever passes, the const predicate started reasoning about \
             non-ASCII — re-read both docs before assuming that is an \
             improvement"
        );
        // ASCII output, however, always satisfies both.
        assert!(ilp_symbol_is_clean(
            sanitize_ilp_symbol("NIF\u{200b}TY").as_ref()
        ));
    }

    #[test]
    fn test_redact_json_string_field_handles_escaped_quotes_and_backslashes() {
        let escaped_quote = r#"{"accessToken":"secret\"part_two\"tail","status":"ok"}"#;
        let out = capture_rest_error_body(escaped_quote);
        assert!(!out.contains("secret"), "prefix leaked: {out}");
        assert!(
            !out.contains("part_two"),
            "escaped-quote suffix leaked: {out}"
        );
        assert!(!out.contains("tail"), "post-escape tail leaked: {out}");
        assert!(
            out.contains("\"accessToken\":\"[REDACTED]\""),
            "missing marker: {out}"
        );
        assert!(
            out.contains("\"status\":\"ok\""),
            "sibling field corrupted: {out}"
        );

        let escaped_backslash = r#"{"accessToken":"secret\\","status":"visible"}"#;
        let out2 = capture_rest_error_body(escaped_backslash);
        assert!(!out2.contains("secret"), "secret leaked: {out2}");
        assert!(
            out2.contains("\"status\":\"visible\""),
            "escaped trailing backslash swallowed sibling field: {out2}"
        );
    }

    #[test]
    fn test_sanitize_audit_string_blocks_stripped_char_dash_bypass() {
        for payload in [
            "a-;-b",
            "a-\n-b",
            "a-\0-b",
            "a-\u{200b}-b",
            "a-\u{202e}-b",
            "a-\u{feff}-b",
            "a-\u{0085}-b",
        ] {
            let out = sanitize_audit_string(payload);
            assert!(
                !out.contains("--"),
                "SQL double-dash survived from {payload:?} -> {out:?}"
            );
            assert_eq!(
                out, "ab",
                "bypass payload {payload:?} must drop both dashes"
            );
        }
    }

    #[test]
    fn test_wave33_url_scrubbing_case_insensitive_userinfo_and_json_delimiters() {
        // 1. ASCII case-insensitive schemes (`HTTP://`, `HTTPS://`, `WS://`, `WSS://`, mixed).
        for scheme in [
            "HTTP://", "HTTPS://", "WS://", "WSS://", "HtTpS://", "WsS://",
        ] {
            let raw = format!("err {scheme}api.dhan.co/v2?token=secret123&pin=9999 ok");
            let out = redact_url_params(&raw);
            assert!(!out.contains("secret123"), "{scheme} leaked token: {out}");
            assert!(!out.contains("9999"), "{scheme} leaked pin: {out}");
            assert!(
                out.contains(&format!("{scheme}api.dhan.co/v2?[REDACTED] ok")),
                "{scheme} structure corrupted: {out}"
            );
        }

        // 2. Non-URL schemes (`aws://`, `news://`, `s3://`, `ftp://`) are NOT misread as `ws://`.
        assert_eq!(
            redact_url_params("bucket s3://my-bucket/path and aws://role/name"),
            "bucket s3://my-bucket/path and aws://role/name"
        );

        // 3. URL userinfo@ stripping (including `@` inside password, and `@` inside path preserved).
        let with_userinfo =
            "proxy HTTPS://alice:p@ssword123@api.dhan.co:8443/v2/orders?api-key=leak99 done";
        let safe_userinfo = redact_url_params(with_userinfo);
        assert!(!safe_userinfo.contains("alice"), "{safe_userinfo}");
        assert!(!safe_userinfo.contains("ssword123"), "{safe_userinfo}");
        assert!(!safe_userinfo.contains("leak99"), "{safe_userinfo}");
        assert_eq!(
            safe_userinfo,
            "proxy HTTPS://[REDACTED]@api.dhan.co:8443/v2/orders?[REDACTED] done"
        );
        // `@` in path (not authority) must NOT be stripped.
        let path_at = "see https://api.example.com/users/alice@example.com/profile";
        assert_eq!(redact_url_params(path_at), path_at);

        // 4. URL embedded in JSON / quotes / angle brackets stops on delimiter,
        //    preserving sibling JSON fields verbatim.
        let json_url = r#"{"url":"https://x.dhan.co/v2?token=secret_a","status":"ok"}"#;
        let out_json = capture_rest_error_body(json_url);
        assert_eq!(
            out_json,
            r#"{"url":"https://x.dhan.co/v2?[REDACTED]","status":"ok"}"#
        );
        assert_eq!(
            redact_url_params("link <https://x.io/a?k=v> and 'http://y.io/b?p=q'"),
            "link <https://x.io/a?[REDACTED]> and 'http://y.io/b?[REDACTED]'"
        );
        // Standalone param inside JSON also stops on `"`.
        assert_eq!(
            redact_url_params(r#"{"msg":"token=mysecret","status":"ok"}"#),
            r#"{"msg":"token=[REDACTED]","status":"ok"}"#
        );
    }

    #[test]
    fn test_wave33_json_header_and_opaque_bearer_redaction() {
        // 1. All required JSON keys matched ASCII case-insensitively in one pass.
        let keys = [
            "access-token",
            "ACCESS-TOKEN",
            "access_token",
            "Access_Token",
            "authorization",
            "Authorization",
            "api-key",
            "API-KEY",
            "api_key",
            "x-amz-security-token",
            "X-Amz-Security-Token",
            "x-api-key",
            "X-API-Key",
            "secret",
            "SECRET",
            "token",
            "password",
            "client-secret",
            "client_secret",
        ];
        for (idx, key) in keys.iter().enumerate() {
            let val = format!("opaque_secret_val_{idx}_xyz");
            let payload = format!(r#"{{"{key}":"{val}","status":"ok"}}"#);
            let out = capture_rest_error_body(&payload);
            assert!(!out.contains(&val), "key `{key}` leaked: {out}");
            assert!(
                out.contains(&format!(r#""{key}":"[REDACTED]""#)),
                "key `{key}` missing marker: {out}"
            );
            assert!(
                out.contains(r#""status":"ok""#),
                "key `{key}` broke JSON: {out}"
            );
        }

        // 2. Stray unmatched quote before valid JSON secret does not hide it.
        let stray = r#"err " prefix {"access-token":"leak_after_stray","ok":true}"#;
        let out_stray = capture_rest_error_body(stray);
        assert!(!out_stray.contains("leak_after_stray"), "{out_stray}");
        assert!(out_stray.contains(r#""access-token":"[REDACTED]""#));

        // 3. Unclosed JSON string value still redacts to EOF without panic.
        let truncated = r#"{"access-token":"truncated_secret_value"#;
        let out_trunc = capture_rest_error_body(truncated);
        assert!(!out_trunc.contains("truncated_secret_value"), "{out_trunc}");
        assert_eq!(out_trunc, r#"{"access-token":"[REDACTED]"#);

        // 4. Plain HTTP headers + Auth schemes + Rust Debug quoted values + edge delimiters.
        let headers = "Authorization: Basic dXNlcjpwYXNz, X-Amz-Security-Token: aws_tok_123, access-token: dhan_tok_456, x-api-key: key_789";
        let out_hdr = capture_rest_error_body(headers);
        for leak in ["dXNlcjpwYXNz", "aws_tok_123", "dhan_tok_456", "key_789"] {
            assert!(!out_hdr.contains(leak), "header leak `{leak}`: {out_hdr}");
        }
        assert!(
            out_hdr.contains("Authorization: Basic [REDACTED]"),
            "{out_hdr}"
        );
        // Idempotent on second pass (exercises redaction_marker_len branches).
        assert_eq!(capture_rest_error_body(&out_hdr), out_hdr);
        assert_eq!(
            capture_rest_error_body("access-token: [REDACTED-JWT] ok"),
            "access-token: [REDACTED-JWT] ok"
        );
        // Raw Authorization without scheme, trailing empty header, delimiter-only value, Debug quoted value.
        assert_eq!(
            capture_rest_error_body("Authorization: raw_opaque_cred, ok"),
            "Authorization: [REDACTED], ok"
        );
        assert_eq!(
            capture_rest_error_body("Authorization: Basic , ok"),
            "Authorization: Basic , ok"
        );
        assert_eq!(capture_rest_error_body("access-token: "), "access-token: ");
        assert_eq!(
            capture_rest_error_body("access-token: , ok"),
            "access-token: , ok"
        );
        assert_eq!(
            capture_rest_error_body(r#"Resp { access_token: "dbg_secret_1", status: "ok" }"#),
            r#"Resp { access_token: "[REDACTED]", status: "ok" }"#
        );
        assert_eq!(
            capture_rest_error_body(r#"access_token: "unclosed_dbg"#),
            r#"access_token: "[REDACTED]"#
        );
        // Header with spaces before colon and non-boundary `.secret: val`.
        assert_eq!(
            capture_rest_error_body("token : space_colon_secret"),
            "token : [REDACTED]"
        );
        assert_eq!(capture_rest_error_body("a.secret: kept"), "a.secret: kept");

        // 5. Opaque Bearer <token> (case-insensitive, non-JWT, idempotent, boundary-safe).
        for prefix in ["Bearer ", "bearer ", "BEARER   ", "BeArEr\t"] {
            let raw = format!("hdr {prefix}opaque_non_jwt_tok_99! end");
            let safe = redact_url_params(&raw);
            assert!(!safe.contains("opaque_non_jwt_tok_99"), "{safe}");
            assert!(safe.contains("[REDACTED] end"), "{safe}");
            assert_eq!(redact_url_params(&safe), safe, "Bearer must be idempotent");
        }
        assert_eq!(redact_url_params("Bearer "), "Bearer ");
        assert_eq!(
            redact_url_params("Bearer [REDACTED-JWT]"),
            "Bearer [REDACTED-JWT]"
        );
        assert_eq!(redact_url_params("cupbearer wine"), "cupbearer wine");
        assert_eq!(
            capture_rest_error_body(r#"{"token_type":"Bearer","error":"Bearer opaque_123"}"#),
            r#"{"token_type":"Bearer","error":"Bearer [REDACTED]"}"#
        );
        // Unclosed quote edge case in redact_json_fields_matching.
        assert_eq!(
            redact_json_fields_matching("unclosed \" quote", is_secret_key),
            "unclosed \" quote"
        );
    }

    #[test]
    fn test_wave33_multiline_http_headers_and_control_split_redaction() {
        // 1. Multi-line HTTP headers separated by CRLF must redact every secret
        //    header before control characters are stripped.
        let dhan_headers = "Host: api.dhan.co\r\naccess-token: secret_dhan_456\r\n";
        let out_dhan = capture_rest_error_body(dhan_headers);
        assert!(
            !out_dhan.contains("secret_dhan_456"),
            "dhan secret leaked: {out_dhan}"
        );
        assert!(
            out_dhan.contains("[REDACTED]"),
            "missing marker: {out_dhan}"
        );
        assert!(
            !out_dhan.chars().any(char::is_control),
            "control char survived: {out_dhan}"
        );
        assert_eq!(
            capture_rest_error_body(&out_dhan),
            out_dhan,
            "must be idempotent"
        );

        let aws_headers =
            "Authorization: Basic dXNlcjpwYXNz\r\nX-Amz-Security-Token: aws_secret_999\r\n";
        let out_aws = capture_rest_error_body(aws_headers);
        assert!(
            !out_aws.contains("dXNlcjpwYXNz"),
            "basic auth leaked: {out_aws}"
        );
        assert!(
            !out_aws.contains("aws_secret_999"),
            "aws token leaked: {out_aws}"
        );
        assert!(
            out_aws.contains("Authorization: Basic [REDACTED]"),
            "{out_aws}"
        );
        assert!(
            !out_aws.chars().any(char::is_control),
            "control char survived: {out_aws}"
        );
        assert_eq!(
            capture_rest_error_body(&out_aws),
            out_aws,
            "must be idempotent"
        );

        // 2. Control-char-split header secret is caught by pre-strip AND
        //    collapsed completely to `[REDACTED]` by the post-strip pass.
        let split_secret = capture_rest_error_body("access-token: sec\nret");
        assert!(
            !split_secret.contains("sec"),
            "prefix leaked: {split_secret}"
        );
        assert!(
            !split_secret.contains("ret"),
            "suffix leaked: {split_secret}"
        );
        assert_eq!(split_secret, "access-token: [REDACTED]");

        let split_auth = capture_rest_error_body("Authorization: Basic dXNlc\njpwYXNz ok");
        assert!(
            !split_auth.contains("dXNlc"),
            "auth prefix leaked: {split_auth}"
        );
        assert!(
            !split_auth.contains("jpwYXNz"),
            "auth suffix leaked: {split_auth}"
        );
        assert_eq!(split_auth, "Authorization: Basic [REDACTED] ok");
    }

    #[test]
    fn test_wave33_redaction_marker_prefix_bypass_blocked() {
        for payload in [
            "access-token: [REDACTED]real_secret",
            "access-token: [REDACTED-JWT]real_secret",
            "access-token: [REDACTED][REDACTED]real_secret",
        ] {
            let out = capture_rest_error_body(payload);
            assert!(
                !out.contains("real_secret"),
                "marker bypass leaked `{payload}` -> `{out}`"
            );
            assert_eq!(out, "access-token: [REDACTED]");
        }

        let auth_bypass = capture_rest_error_body("Authorization: Basic [REDACTED]real_secret ok");
        assert!(!auth_bypass.contains("real_secret"), "{auth_bypass}");
        assert_eq!(auth_bypass, "Authorization: Basic [REDACTED] ok");

        let bearer_bypass = redact_url_params("Bearer [REDACTED]real_secret end");
        assert!(!bearer_bypass.contains("real_secret"), "{bearer_bypass}");
        assert_eq!(bearer_bypass, "Bearer [REDACTED] end");

        // Standalone markers followed by EOF or token delimiter stay idempotent.
        assert_eq!(
            capture_rest_error_body("access-token: [REDACTED]"),
            "access-token: [REDACTED]"
        );
        assert_eq!(
            capture_rest_error_body("access-token: [REDACTED], ok"),
            "access-token: [REDACTED], ok"
        );
        assert_eq!(
            capture_rest_error_body("access-token: [REDACTED-JWT] ok"),
            "access-token: [REDACTED-JWT] ok"
        );
    }

    #[test]
    fn test_wave33_single_quoted_header_secret_redacted() {
        let single = capture_rest_error_body("access-token: 'secret123'");
        assert!(
            !single.contains("secret123"),
            "single-quoted secret leaked: {single}"
        );
        assert_eq!(single, "access-token: '[REDACTED]'");
        assert_eq!(
            capture_rest_error_body(&single),
            single,
            "must be idempotent"
        );

        let escaped = capture_rest_error_body(r"access-token: 'sec\'ret123', status: ok");
        assert!(
            !escaped.contains("sec"),
            "escaped single-quoted secret leaked: {escaped}"
        );
        assert!(
            !escaped.contains("ret123"),
            "escaped tail leaked: {escaped}"
        );
        assert_eq!(escaped, "access-token: '[REDACTED]', status: ok");

        let unclosed = capture_rest_error_body("x-api-key: 'unclosed_secret");
        assert!(
            !unclosed.contains("unclosed_secret"),
            "unclosed secret leaked: {unclosed}"
        );
        assert_eq!(unclosed, "x-api-key: '[REDACTED]");
    }

    #[test]
    fn test_wave33_auth_scheme_empty_or_delimiter_credential_edge_cases() {
        assert_eq!(
            capture_rest_error_body("Authorization: Basic "),
            "Authorization: Basic "
        );
        assert_eq!(
            capture_rest_error_body("Authorization: Basic , status=401"),
            "Authorization: Basic , status=401"
        );
        assert_eq!(
            capture_rest_error_body("Authorization: Basic [REDACTED]"),
            "Authorization: Basic [REDACTED]"
        );
        assert_eq!(
            capture_rest_error_body("Authorization: Digest user_secret_abc, realm=api"),
            "Authorization: Digest [REDACTED]"
        );
    }

    #[test]
    fn test_wave42_security5_secret_keys_and_case_insensitive_param_boundary() {
        // 1. All 10 new keys in `is_secret_key` are redacted in JSON and header forms.
        let fixture_json = concat!(
            r#"{"p"#,
            r#"in":"123456","dhan_p"#,
            r#"in":"234567","dhan-p"#,
            r#"in":"345678","totp":"654321","totp_sec"#,
            r#"ret":"JBSWY3DPEHPK3PXP","totp-secret":"ABCDEF123456","cookie":"sid=abc","#,
            r#""set-cookie":"sid=def","x-telegram-bot-api-secret-token":"tg_secret_99","x-control-key":"ctrl_secret_88"}"#
        );
        let scrubbed_json = capture_rest_error_body(fixture_json);
        for leaked in [
            "123456",
            "234567",
            "345678",
            "654321",
            "JBSWY3DPEHPK3PXP",
            "ABCDEF123456",
            "sid=abc",
            "sid=def",
            "tg_secret_99",
            "ctrl_secret_88",
        ] {
            assert!(
                !scrubbed_json.contains(leaked),
                "JSON secret {leaked} leaked in: {scrubbed_json}"
            );
        }

        let headers = "Cookie: session_val_1\r\nSet-Cookie: session_val_2; HttpOnly\r\n\
                       X-Telegram-Bot-Api-Secret-Token: tg_hdr_tok\r\n\
                       X-Control-Key: ctrl_hdr_key\r\n\
                       PIN: 778899\r\nTOTP: 112233";
        let scrubbed_hdrs = capture_rest_error_body(headers);
        for leaked in [
            "session_val_1",
            "session_val_2",
            "tg_hdr_tok",
            "ctrl_hdr_key",
            "778899",
            "112233",
        ] {
            assert!(
                !scrubbed_hdrs.contains(leaked),
                "header secret {leaked} leaked in: {scrubbed_hdrs}"
            );
        }

        // 2. `redact_secret_params` is ASCII case-insensitive with a word boundary:
        //    PIN=/TOTP=/Token=/dhanclientid= are scrubbed, while `spin=` is preserved!
        let mixed = "PIN=123456&TOTP=654321&Token=opaque_tok&dhanclientid=998877&spin=42&₹pin=5555";
        let out = redact_url_params(mixed);
        assert_eq!(
            out,
            "PIN=[REDACTED]&TOTP=[REDACTED]&Token=[REDACTED]&dhanclientid=[REDACTED]&spin=42&₹pin=[REDACTED]"
        );
        // Normal broker messages without `:` or `=` stay intact for error classification.
        assert_eq!(capture_rest_error_body("Invalid Pin"), "Invalid Pin");
        assert_eq!(capture_rest_error_body("Invalid TOTP"), "Invalid TOTP");
    }

    #[test]
    fn test_wave42_adversarial_numeric_json_multipair_headers_and_general_params() {
        // 1. Numeric JSON credentials + client ID key variants (`pin`, `totp`, `dhanClientId`,
        //    `client_id`, negative numeric edge case) are redacted while sibling fields survive.
        let num_json = r#"{"pin":987654,"totp":654321,"dhanClientId":1106656882,"dhan_client_id":"2207767993","dhan-client-id":3308878114,"clientId":"4409989225","client_id":5501122334,"client-id":-778899,"status":"ok"}"#;
        let scrubbed_num = capture_rest_error_body(num_json);
        for leaked in [
            "987654",
            "654321",
            "1106656882",
            "2207767993",
            "3308878114",
            "4409989225",
            "5501122334",
            "778899",
        ] {
            assert!(
                !scrubbed_num.contains(leaked),
                "numeric/client-id secret `{leaked}` leaked in: {scrubbed_num}"
            );
        }
        assert!(
            scrubbed_num.contains(r#""status":"ok""#),
            "sibling JSON field corrupted: {scrubbed_num}"
        );
        assert_eq!(
            capture_rest_error_body(&scrubbed_num),
            scrubbed_num,
            "numeric JSON redaction must be idempotent"
        );

        // 2. Multi-pair `Cookie:` / `Set-Cookie:` and `Authorization: Digest` never leak
        //    subsequent pairs (both raw CRLF lines and JSON-embedded snippets).
        let cookie_line = "Cookie: _ga=123; qdb_session=SECRET\r\nHost: x";
        assert_eq!(
            redact_header_secret_fields(cookie_line),
            "Cookie: [REDACTED]\r\nHost: x"
        );
        let scrubbed_cookie = capture_rest_error_body(cookie_line);
        assert!(!scrubbed_cookie.contains("_ga=123"), "{scrubbed_cookie}");
        assert!(
            !scrubbed_cookie.contains("qdb_session"),
            "{scrubbed_cookie}"
        );
        assert!(!scrubbed_cookie.contains("SECRET"), "{scrubbed_cookie}");
        assert_eq!(capture_rest_error_body(&scrubbed_cookie), scrubbed_cookie);

        let set_cookie = "Set-Cookie: a=1; sid=SECRET_2; HttpOnly";
        let scrubbed_set_cookie = capture_rest_error_body(set_cookie);
        assert_eq!(scrubbed_set_cookie, "Set-Cookie: [REDACTED]");
        assert_eq!(
            capture_rest_error_body(&scrubbed_set_cookie),
            scrubbed_set_cookie
        );

        let digest = r#"Authorization: Digest username="u", response="SECRET""#;
        let scrubbed_digest = capture_rest_error_body(digest);
        assert_eq!(scrubbed_digest, "Authorization: Digest [REDACTED]");
        assert_eq!(capture_rest_error_body(&scrubbed_digest), scrubbed_digest);

        // Multi-pair headers embedded inside JSON preserve sibling JSON fields.
        let json_cookie = r#"{"hdr":"Cookie: _ga=123; qdb_session=SECRET","status":"ok"}"#;
        assert_eq!(
            capture_rest_error_body(json_cookie),
            r#"{"hdr":"Cookie: [REDACTED]","status":"ok"}"#
        );
        let json_digest =
            r#"{"hdr":"Authorization: Digest username=\"u\", response=\"SECRET\"","status":"ok"}"#;
        assert_eq!(
            capture_rest_error_body(json_digest),
            r#"{"hdr":"Authorization: Digest [REDACTED]","status":"ok"}"#
        );

        // Smuggling behind `[REDACTED]` in Cookie/Digest is also collapsed.
        assert_eq!(
            capture_rest_error_body("Cookie: [REDACTED]; qdb_session=SECRET"),
            "Cookie: [REDACTED]"
        );
        assert_eq!(
            capture_rest_error_body(r#"Authorization: Digest [REDACTED], response="SECRET""#),
            "Authorization: Digest [REDACTED]"
        );

        // 3. General `=`-scanner in `redact_url_params` catches all `SECRET_KEYS` + `authType`.
        let standalone = "client_secret=SUPERSECRET&api_key=MYKEY&x-control-key=MYCTRL&totp_secret=JBSWY3DPEHPK3PXP&authType=2&client-id=998877&dhan_client_id=112233";
        let scrubbed_params = redact_url_params(standalone);
        for leaked in [
            "SUPERSECRET",
            "MYKEY",
            "MYCTRL",
            "JBSWY3DPEHPK3PXP",
            "998877",
            "112233",
        ] {
            assert!(
                !scrubbed_params.contains(leaked),
                "standalone param `{leaked}` leaked in: {scrubbed_params}"
            );
        }
        assert_eq!(
            scrubbed_params,
            "client_secret=[REDACTED]&api_key=[REDACTED]&x-control-key=[REDACTED]&totp_secret=[REDACTED]&authType=[REDACTED]&client-id=[REDACTED]&dhan_client_id=[REDACTED]"
        );
        assert_eq!(
            redact_url_params(&scrubbed_params),
            scrubbed_params,
            "standalone param redaction must be idempotent"
        );
        assert_eq!(
            redact_url_params("api_key=[REDACTED]real_secret&ok=1"),
            "api_key=[REDACTED]&ok=1"
        );
    }

    #[test]
    fn test_wave42_find_header_line_end_and_redact_secret_params_edge_cases() {
        // 1. Whitespace between `=` and `"` plus escaped quotes `\"` inside quoted
        //    Digest / Cookie parameter values, and whitespace before a closing JSON `"`.
        let spaced_digest =
            r#"Authorization: Digest username= "alice\"bob", response=	"fake_digest_val""#;
        assert_eq!(
            redact_header_secret_fields(spaced_digest),
            "Authorization: Digest [REDACTED]"
        );
        assert_eq!(
            capture_rest_error_body(spaced_digest),
            "Authorization: Digest [REDACTED]"
        );
        let json_spaced_cookie = r#"{"hdr":"Cookie: a= \"x\"; sid=fake_cookie_val ","ok":true}"#;
        assert_eq!(
            redact_header_secret_fields(json_spaced_cookie),
            r#"{"hdr":"Cookie: [REDACTED]","ok":true}"#
        );
        assert_eq!(
            capture_rest_error_body(json_spaced_cookie),
            r#"{"hdr":"Cookie: [REDACTED]","ok":true}"#
        );

        // 2. Balanced nested `{...}` and `[...]` inside non-newline header values are
        //    consumed as part of the secret, while unmatched enclosing `}` / `]` stop early.
        let braced_cookie = "{Cookie: ctx={a:{b:1}}; sid=fake_brace_val}";
        assert_eq!(
            redact_header_secret_fields(braced_cookie),
            "{Cookie: [REDACTED]}"
        );
        assert_eq!(
            redact_header_secret_fields("{Cookie: [REDACTED]}"),
            "{Cookie: [REDACTED]}"
        );
        assert_eq!(
            capture_rest_error_body(braced_cookie),
            "{Cookie: [REDACTED]}"
        );

        let bracketed_set_cookie = "[Set-Cookie: tags=[a,b]; sid=fake_bracket_val]";
        assert_eq!(
            redact_header_secret_fields(bracketed_set_cookie),
            "[Set-Cookie: [REDACTED]]"
        );
        assert_eq!(
            redact_header_secret_fields("[Set-Cookie: [REDACTED]]"),
            "[Set-Cookie: [REDACTED]]"
        );
        assert_eq!(
            capture_rest_error_body(bracketed_set_cookie),
            "[Set-Cookie: [REDACTED]]"
        );

        let bracketed_digest =
            r#"[Authorization: Digest params=[1,2], response="fake_digest_arr"]"#;
        assert_eq!(
            redact_header_secret_fields(bracketed_digest),
            "[Authorization: Digest [REDACTED]]"
        );

        // 3. Empty `Cookie:` / `Set-Cookie:` and `Authorization: Digest` values terminated
        //    immediately by CRLF, enclosing `}` / `]`, or JSON `"`, plus already-redacted lines.
        assert_eq!(
            redact_header_secret_fields("Cookie: \r\nHost: api.dhan.co"),
            "Cookie: \r\nHost: api.dhan.co"
        );
        assert_eq!(
            redact_header_secret_fields("{Set-Cookie: }"),
            "{Set-Cookie: }"
        );
        assert_eq!(redact_header_secret_fields("[Cookie: ]"), "[Cookie: ]");
        assert_eq!(redact_header_secret_fields("Cookie: "), "Cookie: ");
        assert_eq!(
            redact_header_secret_fields("Cookie: [REDACTED]\r\nHost: x"),
            "Cookie: [REDACTED]\r\nHost: x"
        );
        assert_eq!(
            redact_header_secret_fields("Authorization: Digest \r\nHost: api.dhan.co"),
            "Authorization: Digest \r\nHost: api.dhan.co"
        );
        assert_eq!(
            redact_header_secret_fields("{Authorization: Digest }"),
            "{Authorization: Digest }"
        );
        assert_eq!(
            redact_header_secret_fields(r#"{"hdr":"Authorization: Digest ","ok":true}"#),
            r#"{"hdr":"Authorization: Digest ","ok":true}"#
        );
        assert_eq!(
            redact_header_secret_fields("Authorization: Digest [REDACTED]\r\nHost: x"),
            "Authorization: Digest [REDACTED]\r\nHost: x"
        );
        assert_eq!(
            redact_header_secret_fields("access-token: , ok"),
            "access-token: , ok"
        );
        assert_eq!(redact_url_params("Bearer , ok"), "Bearer , ok");

        // 4. `redact_secret_params` empty key, dash-only key, empty value, leading dashes,
        //    and idempotent `[REDACTED-JWT]` marker edge cases.
        assert_eq!(redact_url_params("=abc&---=def&ok=1"), "=abc&---=def&ok=1");
        assert_eq!(
            redact_url_params("token=&client_secret=&pin="),
            "token=&client_secret=&pin="
        );
        assert_eq!(
            redact_url_params("--token=fake_cli_tok&ok=1"),
            "--token=[REDACTED]&ok=1"
        );
        assert_eq!(
            redact_url_params("token=[REDACTED-JWT]&ok=1"),
            "token=[REDACTED-JWT]&ok=1"
        );
    }

    #[test]
    fn test_wave45_sanitize_quoted_escaped_multiline_bot_token_and_sigv4() {
        // 1. Quoted/spaced `key = "val"`, `key='val'`, `key: "val"`, unclosed quotes,
        //    escaped-quoted params, empty/idempotent markers, and trailing `=` at EOF.
        let spaced = "access_token = \"quoted val 1\" api_key = 'single_val_2' pin='998877' token = bare_val_3"; // secret-scan-ignore: synthetic Wave 45 test fixture
        let scrubbed_spaced = redact_url_params(spaced);
        for leaked in ["quoted val 1", "single_val_2", "998877", "bare_val_3"] {
            assert!(!scrubbed_spaced.contains(leaked), "{scrubbed_spaced}");
        }
        assert_eq!(
            scrubbed_spaced,
            "access_token = \"[REDACTED]\" api_key = '[REDACTED]' pin='[REDACTED]' token = [REDACTED]"
        );
        assert_eq!(redact_url_params(&scrubbed_spaced), scrubbed_spaced);

        let colon_quoted = "access_token: \"hdr_secret_1\" api_key: 'hdr_secret_2'";
        let scrubbed_colon = redact_url_params(colon_quoted);
        assert_eq!(
            scrubbed_colon,
            "access_token: \"[REDACTED]\" api_key: '[REDACTED]'"
        );
        assert_eq!(redact_url_params(&scrubbed_colon), scrubbed_colon);
        assert_eq!(
            redact_url_params("access_token: \"unclosed_hdr"),
            "access_token: \"[REDACTED]"
        );

        assert_eq!(redact_url_params("token = "), "token = ");
        assert_eq!(redact_url_params("token = \"\""), "token = \"\"");
        assert_eq!(
            redact_url_params("token = \"[REDACTED-JWT]\""),
            "token = \"[REDACTED-JWT]\""
        );
        assert_eq!(
            redact_url_params("token = \"unclosed_secret"),
            "token = \"[REDACTED]"
        );
        assert_eq!(
            redact_url_params(r#"token = \"esc_val_45\" ok=1"#),
            r#"token = \"[REDACTED]\" ok=1"#
        );
        assert_eq!(
            redact_url_params(r#"token = \"\" token = \"[REDACTED]\""#),
            r#"token = \"\" token = \"[REDACTED]\""#
        );
        assert_eq!(
            redact_url_params(r#"token = \"unclosed_esc"#),
            r#"token = \"[REDACTED]"#
        );

        // 2. Escaped nested JSON (`\"access_token\":\"...\"`, `\"token\":\"...\"`,
        //    nested `\\\"` and `\\n`, numeric values, unclosed at outer `"` and EOF,
        //    trailing lone backslash, non-secret/non-scalar fields).
        let nested = r#"{"outer":"{\"access_token\" : \"esc_a\\\"b\\nc\",\"token\":\"esc_tok_99\",\"pin\": 987654,\"dhanClientId\":-12345,\"status\":\"ok\",\"token\":true}","keep":"yes"}"#;
        let scrubbed_nested = capture_rest_error_body(nested);
        for leaked in ["esc_a", "esc_tok_99", "987654", "12345"] {
            assert!(!scrubbed_nested.contains(leaked), "{scrubbed_nested}");
        }
        assert!(
            scrubbed_nested.contains(r#"\"status\":\"ok\""#),
            "{scrubbed_nested}"
        );
        assert!(
            scrubbed_nested.contains(r#""keep":"yes""#),
            "{scrubbed_nested}"
        );
        assert_eq!(capture_rest_error_body(&scrubbed_nested), scrubbed_nested);

        assert_eq!(
            redact_url_params(r#"{"outer":"{\"token\":\"unclosed_inner","ok":true}"#),
            r#"{"outer":"{\"token\":\"[REDACTED]","ok":true}"#
        );
        assert_eq!(
            redact_url_params(r#"\"token\":\"unclosed_eof"#),
            r#"\"token\":\"[REDACTED]"#
        );
        assert_eq!(
            redact_url_params(r#"\"token\":\"trailing_bs\"#),
            r#"\"token\":\"[REDACTED]"#
        );
        assert_eq!(
            redact_url_params(r#"\"pin\":12345"#),
            r#"\"pin\":[REDACTED]"#
        );
        assert_eq!(
            redact_url_params(r#"\"pin\":12345\\n"#),
            r#"\"pin\":[REDACTED]\\n"#
        );
        assert_eq!(
            redact_url_params(r#"\"unclosed_key \"broken" \"token\" , ok"#),
            r#"\"unclosed_key \"broken" \"token\" , ok"#
        );

        // 3. Multiline HTTP header tails (CRLF/LF obs-fold continuations) & Proxy-Authorization.
        let multiline_auth =
            "Authorization: Bearer part1  \r\n part2\n\tpart3\r\nHost: api.dhan.co";
        assert_eq!(
            redact_url_params(multiline_auth),
            "Authorization: Bearer [REDACTED]\r\nHost: api.dhan.co"
        );
        assert_eq!(
            redact_url_params("Authorization: Bearer [REDACTED]\r\n smuggled_tail\r\nHost: x"),
            "Authorization: Bearer [REDACTED]\r\nHost: x"
        );
        assert_eq!(
            redact_url_params("Authorization: Bearer [REDACTED]\r\nHost: x"),
            "Authorization: Bearer [REDACTED]\r\nHost: x"
        );

        let proxy_auth = "Proxy-Authorization: Basic cHJveHk6cGFzcw==\r\n cont_part\r\nHost: p";
        let scrubbed_proxy = redact_url_params(proxy_auth);
        assert!(
            !scrubbed_proxy.contains("cHJveHk6cGFzcw=="),
            "{scrubbed_proxy}"
        );
        assert!(!scrubbed_proxy.contains("cont_part"), "{scrubbed_proxy}");
        assert_eq!(
            scrubbed_proxy,
            "Proxy-Authorization: Basic [REDACTED]\r\nHost: p"
        );

        let proxy_digest =
            "Proxy_Authorization: Digest username=\"u\",\r\n\tresponse=\"digest_sec\"\r\nHost: p";
        assert_eq!(
            redact_url_params(proxy_digest),
            "Proxy_Authorization: Digest [REDACTED]\r\nHost: p"
        );

        assert_eq!(
            redact_url_params("Cookie: a=1;\r\n sid=cookie_cont\r\nHost: x"),
            "Cookie: [REDACTED]\r\nHost: x"
        );
        assert_eq!(
            redact_url_params("access-token: tok1\r\n tok2\n"),
            "access-token: [REDACTED]\n"
        );
        assert_eq!(
            redact_url_params("access-token: [REDACTED]\r\n tail_leak\r\nHost: x"),
            "access-token: [REDACTED]\r\nHost: x"
        );
        assert_eq!(
            redact_url_params("access-token: [REDACTED]\r\nHost: x"),
            "access-token: [REDACTED]\r\nHost: x"
        );

        // 4. Telegram bot URLs/paths (`/bot<digits>:<token>/` and EOF / non-ASCII boundary).
        let bot_url =
            "https://api.telegram.org/bot123456789:AAFakeWave45BotToken_xyz/sendMessage?chat_id=42"; // secret-scan-ignore: synthetic Wave 45 test fixture
        let scrubbed_bot = redact_url_params(bot_url);
        assert!(!scrubbed_bot.contains("123456789"), "{scrubbed_bot}");
        assert!(
            !scrubbed_bot.contains("AAFakeWave45BotToken_xyz"),
            "{scrubbed_bot}"
        );
        assert!(!scrubbed_bot.contains("/bot"), "{scrubbed_bot}");
        assert_eq!(
            scrubbed_bot,
            "https://api.telegram.org/[REDACTED-BOT]/sendMessage?[REDACTED]"
        );
        assert_eq!(redact_url_params(&scrubbed_bot), scrubbed_bot);
        assert_eq!(redact_url_params("/BOT987654:eof_tok"), "/[REDACTED-BOT]");
        assert_eq!(
            redact_url_params("/bot123456:tok_utf8—done"),
            "/[REDACTED-BOT]—done"
        );
        assert_eq!(
            redact_url_params("/bot123456:/sendMessage /bot123456/sendMessage /botabc:x/y"),
            "/bot123456:/sendMessage /bot123456/sendMessage /botabc:x/y"
        );

        // 5. AWS SigV4 (`Authorization: AWS4-HMAC-SHA256 ...`, standalone, multiline,
        //    idempotent, smuggled, empty, and non-boundary prefix).
        let sigv4_hdr = concat!(
            "Authorization: AWS4-HMAC-SHA256 ",
            "Credential=AKIAEXAMPLE45/20261227/ap-south-1/s3/aws4_request,\r\n ",
            "SignedHeaders=host;x-amz-date, Signature=0123456789abcdef45\r\nHost: s3"
        );
        let scrubbed_sigv4_hdr = redact_url_params(sigv4_hdr);
        assert!(
            !scrubbed_sigv4_hdr.contains("AKIAEXAMPLE45"),
            "{scrubbed_sigv4_hdr}"
        );
        assert!(
            !scrubbed_sigv4_hdr.contains("0123456789abcdef45"),
            "{scrubbed_sigv4_hdr}"
        );
        assert_eq!(
            scrubbed_sigv4_hdr,
            "Authorization: AWS4-HMAC-SHA256 [REDACTED]\r\nHost: s3"
        );
        assert_eq!(redact_url_params(&scrubbed_sigv4_hdr), scrubbed_sigv4_hdr);

        let sigv4_standalone = concat!(
            "sig error: aws4-hmac-sha256 ",
            "Credential=AKIASTAND45/20261227/us-east-1/sts/aws4_request,\r\n ",
            "Signature=fedcba9876543210\r\nHost: sts"
        );
        let scrubbed_standalone = capture_rest_error_body(sigv4_standalone);
        assert!(
            !scrubbed_standalone.contains("AKIASTAND45"),
            "{scrubbed_standalone}"
        );
        assert!(
            !scrubbed_standalone.contains("fedcba9876543210"),
            "{scrubbed_standalone}"
        );
        assert!(
            scrubbed_standalone.contains("aws4-hmac-sha256 [REDACTED]"),
            "{scrubbed_standalone}"
        );
        assert_eq!(
            capture_rest_error_body(&scrubbed_standalone),
            scrubbed_standalone
        );

        assert_eq!(
            redact_url_params("AWS4-HMAC-SHA256 [REDACTED]smuggled_sig"),
            "AWS4-HMAC-SHA256 [REDACTED]"
        );
        assert_eq!(
            redact_url_params("AWS4-HMAC-SHA256 [REDACTED]"),
            "AWS4-HMAC-SHA256 [REDACTED]"
        );
        assert_eq!(
            redact_url_params(r#"{"s":"AWS4-HMAC-SHA256   "}"#),
            r#"{"s":"AWS4-HMAC-SHA256   "}"#
        );
        assert_eq!(
            redact_url_params("xAWS4-HMAC-SHA256 keep_val"),
            "xAWS4-HMAC-SHA256 keep_val"
        );
        assert_eq!(
            redact_url_params("X-Amz-Credential=AKIAQ45&X-Amz-Signature=deadbeef45"),
            "X-Amz-Credential=[REDACTED]&X-Amz-Signature=[REDACTED]"
        );
    }

    #[test]
    fn test_wave45_redteam4_quoted_cookies_auth_escaped_and_obs_fold() {
        // 1. Quoted Cookie / Set-Cookie (leading quotes, semicolon-separated quotes,
        //    post-colon obs-fold, JSON closing quotes, and quote at EOF).
        assert_eq!(
            redact_url_params(r#"Cookie: "a"=1; qdb_session=SECRET_COOK_1"#),
            "Cookie: [REDACTED]"
        );
        assert_eq!(
            redact_url_params(r#"Cookie: "session=SECRET_COOK_2""#),
            "Cookie: [REDACTED]"
        );
        assert_eq!(
            redact_url_params("Cookie: 'a'=1; qdb_session=SECRET_COOK_3"),
            "Cookie: [REDACTED]"
        );
        assert_eq!(
            redact_url_params(
                "Set-Cookie: \"a\"=1;\r\n qdb_session=SECRET_COOK_4\r\nHost: api.dhan.co"
            ),
            "Set-Cookie: [REDACTED]\r\nHost: api.dhan.co"
        );
        assert_eq!(
            redact_url_params(r#"Cookie: a=1; "b"=2; sid=SECRET_COOK_5"#),
            "Cookie: [REDACTED]"
        );
        assert_eq!(
            redact_url_params("Cookie:\r\n \"a\"=1; sid=SECRET_COOK_6\r\nHost: x"),
            "Cookie:[REDACTED]\r\nHost: x"
        );
        assert_eq!(
            redact_url_params(r#"{"hdr":"Cookie: ","ok":true}"#),
            r#"{"hdr":"Cookie: ","ok":true}"#
        );
        assert_eq!(redact_url_params("Cookie: \""), "Cookie: \"");
        assert_eq!(
            redact_url_params(r#"{"err":"Cookie: a=1" , "ok":true}"#),
            r#"{"err":"Cookie: [REDACTED]" , "ok":true}"#
        );

        // 2. Quoted and escaped-quoted auth-scheme credentials + bare Bearer.
        assert_eq!(
            redact_url_params(r#"Authorization: Bearer "my_secret_1""#),
            "Authorization: Bearer [REDACTED]"
        );
        assert_eq!(
            redact_url_params("Proxy-Authorization: Basic 'cHJveHk6cGFzcw=='"),
            "Proxy-Authorization: Basic [REDACTED]"
        );
        assert_eq!(
            redact_url_params(r#"Authorization: Bearer "sec\"ret_2""#),
            "Authorization: Bearer [REDACTED]"
        );
        assert_eq!(
            redact_url_params("Authorization: Bearer \"p1\"\r\n p2_secret\r\nHost: x"),
            "Authorization: Bearer [REDACTED]\r\nHost: x"
        );
        assert_eq!(
            redact_url_params("Authorization: Bearer \"unclosed_line\r\nHost: x"),
            "Authorization: Bearer [REDACTED]\r\nHost: x"
        );
        assert_eq!(
            redact_url_params("Authorization: Bearer \"unclosed_eof"),
            "Authorization: Bearer [REDACTED]"
        );
        assert_eq!(
            redact_url_params(r#"Authorization: Bearer \"esc_cred_1\" ok=1"#),
            "Authorization: Bearer [REDACTED] ok=1"
        );
        assert_eq!(
            redact_url_params(r#"{"hdr":"Authorization: Bearer ","ok":true}"#),
            r#"{"hdr":"Authorization: Bearer ","ok":true}"#
        );
        assert_eq!(
            redact_url_params(r#"Bearer "bare_sec_1" Bearer 'bare_sec_2'"#),
            "Bearer [REDACTED] Bearer [REDACTED]"
        );
        assert_eq!(
            redact_url_params(r#"Bearer \"bare_esc_unclosed"#),
            "Bearer [REDACTED]"
        );
        assert_eq!(
            redact_url_params(r#"{"err":"Bearer \"bare_esc_inner","ok":true}"#),
            r#"{"err":"Bearer [REDACTED]","ok":true}"#
        );
        assert_eq!(
            redact_url_params(r#"{"hdr":"Bearer ","ok":true}"#),
            r#"{"hdr":"Bearer ","ok":true}"#
        );
        assert_eq!(redact_url_params("Bearer \""), "Bearer \"");
        assert_eq!(redact_url_params("Bearer \\plain"), "Bearer [REDACTED]");

        // 3. Colon-escaped quoted header values + obs-fold continuations.
        assert_eq!(
            redact_url_params(r#"token: \"esc_secret_1\" ok=1"#),
            r#"token: \"[REDACTED]\" ok=1"#
        );
        assert_eq!(
            redact_url_params("token: \\\"p1\\\"\r\n p2_esc_secret\r\nHost: x"),
            "token: \\\"[REDACTED]\\\"\r\nHost: x"
        );
        assert_eq!(
            redact_url_params(r#"token: \"unclosed_colon_esc"#),
            r#"token: \"[REDACTED]"#
        );

        // 4. Post-colon obs-fold & quoted-value obs-fold continuations.
        assert_eq!(
            redact_url_params("access-token:\r\n SECRET_VAL_1\r\nHost: api.dhan.co"),
            "access-token:[REDACTED]\r\nHost: api.dhan.co"
        );
        assert_eq!(
            redact_url_params("Proxy-Authorization:\r\n Basic cHJveHk6cGFzcw==\r\nHost: proxy"),
            "Proxy-Authorization:[REDACTED]\r\nHost: proxy"
        );
        assert_eq!(
            redact_url_params("access-token:\r\nHost: api.dhan.co"),
            "access-token:\r\nHost: api.dhan.co"
        );
        assert_eq!(
            redact_url_params("access-token: \"p1\"\r\n p2_secret\r\nHost: api.dhan.co"),
            "access-token: \"[REDACTED]\"\r\nHost: api.dhan.co"
        );
        assert_eq!(
            redact_url_params("access-token: 'p1'\r\n\tp2_secret\r\nHost: api.dhan.co"),
            "access-token: '[REDACTED]'\r\nHost: api.dhan.co"
        );

        // 5. Idempotence across capture_rest_error_body + redact_url_params.
        let combo = concat!(
            "Cookie: \"a\"=1; qdb_session=SECRET_IDEMP\r\n",
            "Authorization: Bearer \"my_secret_idemp\"\r\n",
            "Proxy-Authorization: Basic 'cHJveHk6cGFzcw=='\r\n",
            "token: \\\"esc_idemp\\\"\r\n",
            "access-token:\r\n FOLD_SECRET\r\n",
            "access-token: \"q1\"\r\n q2_secret\r\nHost: api.dhan.co"
        );
        let once = redact_url_params(combo);
        for leaked in [
            "SECRET_IDEMP",
            "my_secret_idemp",
            "cHJveHk6cGFzcw==",
            "esc_idemp",
            "FOLD_SECRET",
            "q1",
            "q2_secret",
        ] {
            assert!(!once.contains(leaked), "leaked {leaked:?}: {once}");
        }
        assert!(once.contains("Host: api.dhan.co"), "{once}");
        assert_eq!(redact_url_params(&once), once);
        let captured = capture_rest_error_body(combo);
        for leaked in [
            "SECRET_IDEMP",
            "my_secret_idemp",
            "cHJveHk6cGFzcw==",
            "esc_idemp",
            "FOLD_SECRET",
            "q1",
            "q2_secret",
        ] {
            assert!(!captured.contains(leaked), "leaked {leaked:?}: {captured}");
        }
        assert_eq!(capture_rest_error_body(&captured), captured);
    }

    #[test]
    fn test_wave48_is_auth_header_key_and_header_continuation_mutants() {
        // Kills `is_auth_header_key -> true` (direct + behavioral).
        assert!(is_auth_header_key("Authorization"));
        assert!(is_auth_header_key("Proxy-Authorization"));
        assert!(is_auth_header_key("proxy_authorization"));
        assert!(!is_auth_header_key("access-token"));
        assert!(!is_auth_header_key("x-api-key"));
        assert!(!is_auth_header_key("token"));

        // Non-auth header key whose value starts with an auth-scheme word must redact
        // the first token directly rather than keeping the scheme word unredacted.
        let non_auth_hdr = concat!("x-api", "-key: basic ", "tail_val");
        assert_eq!(
            redact_header_secret_fields(non_auth_hdr),
            concat!("x-api", "-key: [REDACTED] ", "tail_val")
        );

        // Kills all 4 `header_continuation_after` line-509 mutants (`&& -> ||`,
        // `+ -> -`, `+ -> *`, `< -> <=`).
        assert_eq!(header_continuation_after(b"\n\n x", 0), None);
        assert_eq!(header_continuation_after(b"\r\n x", 0), Some(2));
        assert_eq!(header_continuation_after(b"xx\r", 2), None);
        assert_eq!(header_continuation_after(b"a\r x", 1), Some(2));
        assert_eq!(header_continuation_after(b"a\n\tx", 1), Some(2));
        assert_eq!(header_continuation_after(b"a\n", 1), None);
    }

    #[test]
    fn test_wave48_find_inner_escaped_quote_all_17_mutants() {
        // Nested escaped quote `\\\"` at index 2 (4-byte skip -> lands on closing `\"` at 8).
        assert_eq!(find_inner_escaped_quote(b"ab\\\\\\\"cd\\\"ef", 0), 8);
        // Nested escaped quote `\\\"` at index 3 (kills `idx * 2` and `idx * 3` indexing).
        assert_eq!(find_inner_escaped_quote(b"abc\\\\\\\"de\\\"", 0), 9);
        // Nested escaped quote `\\\"` at index 0 (kills `idx - 1`, `idx - 2`, `idx - 3` underflows).
        assert_eq!(find_inner_escaped_quote(b"\\\\\\\"cd\\\"", 0), 6);
        // Nested escaped quote `\\\"` ending right at EOF (`idx = 2, len = 6`; kills `idx * 3 < len`).
        assert_eq!(find_inner_escaped_quote(b"ab\\\\\\\"", 0), 6);
        // Non-backslash escape `\n` immediately before closing `\"`
        // (kills `577 + -> *`, `577 == -> !=`, `578 && -> ||`, `579 && -> ||`).
        assert_eq!(find_inner_escaped_quote(b"ab\\n\\\"cd", 0), 4);
        // Three trailing backslashes at EOF (`idx = 1, len = 4`; kills `idx + 3 <= len` OOB).
        assert_eq!(find_inner_escaped_quote(b"a\\\\\\", 0), 4);
        // `\n` + `x` + unescaped `"` at `idx + 3` (kills `580 && -> ||`).
        assert_eq!(find_inner_escaped_quote(b"ab\\nx\"cd", 0), 5);
        // Trailing single backslash and unescaped outer quote edge branches.
        assert_eq!(find_inner_escaped_quote(b"ab\\", 0), 3);
        assert_eq!(find_inner_escaped_quote(b"ab\"cd", 0), 2);
    }

    #[test]
    fn test_wave48_redact_header_secret_fields_mutants_and_edges() {
        // Kills `redact_header_secret_fields` line 1010 (`ext_end > next_pos` -> `>=`):
        // standalone `[REDACTED-JWT]` without obs-fold continuation must stay `[REDACTED-JWT]`.
        assert_eq!(
            redact_header_secret_fields("Authorization: Bearer [REDACTED-JWT]"),
            "Authorization: Bearer [REDACTED-JWT]"
        );
        // With obs-fold continuation after `[REDACTED-JWT]`, collapses to `[REDACTED]`.
        assert_eq!(
            redact_header_secret_fields(concat!(
                "Authorization: Bearer [REDACTED-JWT]\r\n ",
                "obs_fold_tail\r\nHost: api.dhan.co"
            )),
            "Authorization: Bearer [REDACTED]\r\nHost: api.dhan.co"
        );
        // Plain header with standalone `[REDACTED]` + obs-fold continuation collapses cleanly.
        assert_eq!(
            redact_header_secret_fields(concat!(
                "access",
                "-token: [REDACTED]\r\n ",
                "obs_fold_tail\r\nHost: api.dhan.co"
            )),
            concat!("access", "-token: [REDACTED]\r\nHost: api.dhan.co")
        );
        // EOF right after auth scheme + whitespace (covers `cred_start == bytes.len()` break).
        assert_eq!(
            redact_header_secret_fields("Authorization: Bearer "),
            "Authorization: Bearer "
        );
        assert_eq!(
            redact_header_secret_fields("Authorization: Digest "),
            "Authorization: Digest "
        );
        // Empty credential followed by newline leaves header structure intact.
        assert_eq!(
            redact_header_secret_fields("Authorization: Bearer \r\nHost: x"),
            "Authorization: Bearer \r\nHost: x"
        );
        assert_eq!(
            redact_header_secret_fields("Cookie: \r\nHost: x"),
            "Cookie: \r\nHost: x"
        );
        // Digest already redacted with `[REDACTED-JWT]` stays idempotent.
        assert_eq!(
            redact_header_secret_fields("Authorization: Digest [REDACTED-JWT]"),
            "Authorization: Digest [REDACTED-JWT]"
        );
    }

    #[test]
    fn test_wave48_redact_escaped_json_fields_all_mutants() {
        // Kills line 1056 (`|| -> &&`): `\\token` and `x"token` are not escaped-JSON keys.
        let not_open_bs = concat!(r#"\\to"#, r#"ken\":\"s1\""#);
        assert_eq!(
            redact_escaped_json_fields(not_open_bs, is_secret_key),
            not_open_bs
        );
        let not_open_q = concat!(r#"x"to"#, r#"ken\":\"s1\""#);
        assert_eq!(
            redact_escaped_json_fields(not_open_q, is_secret_key),
            not_open_q
        );

        // Kills lines 1070, 1073 (`< -> <=`, `&& -> ||`), 1075, 1093 (`< -> <=`).
        let key_eof = concat!(r#"\"to"#, r#"ken\""#);
        assert_eq!(redact_escaped_json_fields(key_eof, is_secret_key), key_eof);
        let key_ws_eof = concat!(r#"\"to"#, r#"ken\"   "#);
        assert_eq!(
            redact_escaped_json_fields(key_ws_eof, is_secret_key),
            key_ws_eof
        );
        let key_non_colon_digits = concat!(r#"\"to"#, r#"ken\"x123"#);
        assert_eq!(
            redact_escaped_json_fields(key_non_colon_digits, is_secret_key),
            key_non_colon_digits
        );
        let key_colon_eof = concat!(r#"\"to"#, r#"ken\":"#);
        assert_eq!(
            redact_escaped_json_fields(key_colon_eof, is_secret_key),
            key_colon_eof
        );
        let key_colon_ws_eof = concat!(r#"\"to"#, r#"ken\":   "#);
        assert_eq!(
            redact_escaped_json_fields(key_colon_ws_eof, is_secret_key),
            key_colon_ws_eof
        );

        // Unclosed key / non-string-non-digit value / unclosed string value at EOF and outer `"`.
        let unclosed_key = concat!(r#"\"to"#, r#"ken"#);
        assert_eq!(
            redact_escaped_json_fields(unclosed_key, is_secret_key),
            unclosed_key
        );
        let outer_quote_key = concat!(r#"\"to"#, r#"ken""#);
        assert_eq!(
            redact_escaped_json_fields(outer_quote_key, is_secret_key),
            outer_quote_key
        );
        let trailing_bs = concat!(r#"\"to"#, r#"ken\": \"#);
        assert_eq!(
            redact_escaped_json_fields(trailing_bs, is_secret_key),
            trailing_bs
        );
        let bool_val = concat!(r#"\"to"#, r#"ken\":true"#);
        assert_eq!(
            redact_escaped_json_fields(bool_val, is_secret_key),
            bool_val
        );
        let unclosed_val_eof = concat!(r#"\"to"#, r#"ken\":\"s1"#);
        assert_eq!(
            redact_escaped_json_fields(unclosed_val_eof, is_secret_key),
            concat!(r#"\"to"#, r#"ken\":\"[REDACTED]"#)
        );
        let outer_quote_val = concat!(r#"\"to"#, r#"ken\":\"s1""#);
        assert_eq!(
            redact_escaped_json_fields(outer_quote_val, is_secret_key),
            concat!(r#"\"to"#, r#"ken\":\"[REDACTED]""#)
        );

        // Kills line 1088 (`value_end + 2` -> `value_end - 2` and `value_end * 2`):
        // 1) Closing `\"` of `s1` immediately followed by `pin\":123456` must NOT be
        //    re-read as the opening `\"` of `pin` (kills `+ -> -`).
        let adjacent_unquoted_key = concat!(r#"\"to"#, r#"ken\":\"s1\"pi"#, r#"n\":123456"#);
        assert_eq!(
            redact_escaped_json_fields(adjacent_unquoted_key, is_secret_key),
            concat!(r#"\"to"#, r#"ken\":\"[REDACTED]\"pi"#, r#"n\":123456"#)
        );
        // 2) Two back-to-back valid fields must BOTH be redacted (kills `+ -> *`).
        let two_fields = concat!(r#"\"to"#, r#"ken\":\"s1\",\"pi"#, r#"n\":123456"#);
        assert_eq!(
            redact_escaped_json_fields(two_fields, is_secret_key),
            concat!(
                r#"\"to"#,
                r#"ken\":\"[REDACTED]\",\"pi"#,
                r#"n\":[REDACTED]"#
            )
        );
    }

    #[test]
    fn test_wave48_redact_telegram_aws_and_secret_params_mutants() {
        // 1. `redact_telegram_bot_paths` (kills lines 1121, 1123, 1127, 1130):
        // Exact 7-byte minimum `/bot1:a` and offset `xx/bot1:a` + 8-byte `/bot1:ab`
        // kill `i + 7 <= len` (`<= -> < / > / ==`, `+ -> - / *`).
        assert_eq!(
            redact_telegram_bot_paths(concat!("/bo", "t1:a")),
            "/[REDACTED-BOT]"
        );
        assert_eq!(
            redact_telegram_bot_paths(concat!("xx/bo", "t1:a")),
            "xx/[REDACTED-BOT]"
        );
        assert_eq!(
            redact_telegram_bot_paths(concat!("/bo", "t1:ab")),
            "/[REDACTED-BOT]"
        );
        // Empty token after `:` stays untouched.
        assert_eq!(
            redact_telegram_bot_paths(concat!("/bo", "t1:")),
            concat!("/bo", "t1:")
        );
        // Missing leading `/` must NOT redact (kills `1123 && -> ||`).
        let no_slash = concat!("xbo", "t1:secret_tok");
        assert_eq!(redact_telegram_bot_paths(no_slash), no_slash);
        // Digits extending to EOF with no `:` (kills `1127 < -> <=` and `1130 < -> <=`).
        let digits_eof = concat!("/bo", "t1234");
        assert_eq!(redact_telegram_bot_paths(digits_eof), digits_eof);

        // 2. `redact_aws_sigv4` (kills lines 1180, 1186, 1187, 1192):
        // Exact PREFIX length with no trailing space (kills `1180 < -> <=`).
        assert_eq!(redact_aws_sigv4("AWS4-HMAC-SHA256"), "AWS4-HMAC-SHA256");
        // Trailing whitespace to EOF (kills `1187 < -> <=`).
        assert_eq!(redact_aws_sigv4("AWS4-HMAC-SHA256 "), "AWS4-HMAC-SHA256 ");
        assert_eq!(
            redact_aws_sigv4("AWS4-HMAC-SHA256   "),
            "AWS4-HMAC-SHA256   "
        );
        // Empty credential before newline leaves line intact.
        assert_eq!(
            redact_aws_sigv4("AWS4-HMAC-SHA256 \r\nHost: x"),
            "AWS4-HMAC-SHA256 \r\nHost: x"
        );
        // Non-zero start index + index 0 kill `i + PREFIX.len()` (`+ -> - / *`).
        assert_eq!(
            redact_aws_sigv4("AWS4-HMAC-SHA256 Credential=abc/20261228"),
            "AWS4-HMAC-SHA256 [REDACTED]"
        );
        assert_eq!(
            redact_aws_sigv4("x AWS4-HMAC-SHA256 Credential=abc/20261228"),
            "x AWS4-HMAC-SHA256 [REDACTED]"
        );
        // Standalone `[REDACTED-JWT]` kills `1192 cred_start + marker_len` (`+ -> * / -`).
        assert_eq!(
            redact_aws_sigv4("AWS4-HMAC-SHA256 [REDACTED-JWT]"),
            "AWS4-HMAC-SHA256 [REDACTED-JWT]"
        );

        // 3. `redact_bearer_tokens` empty-before-newline edge branch.
        assert_eq!(
            redact_bearer_tokens("Bearer \r\nHost: x"),
            "Bearer \r\nHost: x"
        );

        // 4. `redact_secret_params` quoted, escaped-quoted, empty, and marker edges.
        let two_quoted = concat!("to", "ken=\"s1\" & pi", "n='99'");
        assert_eq!(
            redact_secret_params(two_quoted),
            concat!("to", "ken=\"[REDACTED]\" & pi", "n='[REDACTED]'")
        );
        let two_escaped = concat!(r#"to"#, r#"ken=\"s1\" & pi"#, r#"n=\"99\""#);
        assert_eq!(
            redact_secret_params(two_escaped),
            concat!(r#"to"#, r#"ken=\"[REDACTED]\" & pi"#, r#"n=\"[REDACTED]\""#)
        );
        let esc_unclosed_eof = concat!(r#"to"#, r#"ken=\"s1"#);
        assert_eq!(
            redact_secret_params(esc_unclosed_eof),
            concat!(r#"to"#, r#"ken=\"[REDACTED]"#)
        );
        let esc_already_redacted = concat!(r#"to"#, r#"ken=\"[REDACTED-JWT]\""#);
        assert_eq!(
            redact_secret_params(esc_already_redacted),
            esc_already_redacted
        );
        let trailing_bs_param = concat!("to", "ken=\\");
        assert_eq!(
            redact_secret_params(trailing_bs_param),
            concat!("to", "ken=[REDACTED]")
        );
        let empty_delim_param = concat!("to", "ken=&ok=1");
        assert_eq!(redact_secret_params(empty_delim_param), empty_delim_param);
        let jwt_marker_param = concat!("to", "ken=[REDACTED-JWT]&ok=1");
        assert_eq!(redact_secret_params(jwt_marker_param), jwt_marker_param);
    }

    #[test]
    fn test_wave50_json_header_and_bearer_redaction_mutant_boundaries() {
        // 1. `redact_json_fields_matching`: spaces before `:`, whitespace to EOF,
        //    non-colon after secret key, unterminated string value, and adjacent
        //    secret text immediately after a closing value quote.
        let spaced_colon = concat!("{\"access_", "token\"   :  \"s1\"}");
        assert_eq!(
            redact_json_fields_matching(spaced_colon, is_secret_key),
            concat!("{\"access_", "token\"   :  \"[REDACTED]\"}")
        );

        let ws_to_eof = concat!("{\"access_", "token\"   ");
        assert_eq!(
            redact_json_fields_matching(ws_to_eof, is_secret_key),
            ws_to_eof
        );

        let non_colon_after_key = concat!("{\"access_", "token\",\"name\":\"ok\"}");
        assert_eq!(
            redact_json_fields_matching(non_colon_after_key, is_secret_key),
            non_colon_after_key
        );

        let unterminated = concat!("{\"access_", "token\":\"unclosed");
        assert_eq!(
            redact_json_fields_matching(unterminated, is_secret_key),
            concat!("{\"access_", "token\":\"[REDACTED]")
        );

        // Kills `value_end + 1` -> `value_end - 1` / `value_end * 1`: if the
        // closing quote of `"a"` were re-consumed as an opening quote, the
        // unquoted `token":"b"` tail would match key `"token"` and redact `"b"`.
        let adjacent_quote = concat!("{\"to", "ken\":\"a\"to", "ken\":\"b\"}");
        assert_eq!(
            redact_json_fields_matching(adjacent_quote, is_secret_key),
            concat!("{\"to", "ken\":\"[REDACTED]\"to", "ken\":\"b\"}")
        );

        let consecutive_keys = concat!("{\"access_", "token\":\"s1\",\"app_", "secret\":\"s2\"}");
        assert_eq!(
            redact_json_fields_matching(consecutive_keys, is_secret_key),
            concat!(
                "{\"access_",
                "token\":\"[REDACTED]\",\"app_",
                "secret\":\"[REDACTED]\"}"
            )
        );

        // 2. `redact_header_secret_fields`: URL `://` with secret-named scheme,
        //    trailing `:` / `:/`, single slash `:/bar`, `i += 3` skip past `://`,
        //    and `Cookie: [REDACTED-JWT]` idempotence.
        let scheme_host = concat!("to", "ken://host");
        assert_eq!(redact_header_secret_fields(scheme_host), scheme_host);
        let scheme_only = concat!("to", "ken://");
        assert_eq!(redact_header_secret_fields(scheme_only), scheme_only);
        let trailing_colon = concat!("to", "ken:");
        assert_eq!(redact_header_secret_fields(trailing_colon), trailing_colon);
        let trailing_slash = concat!("to", "ken:/");
        assert_eq!(
            redact_header_secret_fields(trailing_slash),
            concat!("to", "ken:[REDACTED]")
        );
        let single_slash = concat!("to", "ken:/bar");
        assert_eq!(
            redact_header_secret_fields(single_slash),
            concat!("to", "ken:[REDACTED]")
        );
        // `https://` has `:` at index 5; `5 * 3 = 15` would jump past `token:` at 14.
        let after_url = concat!("https:// to", "ken:s1");
        assert_eq!(
            redact_header_secret_fields(after_url),
            concat!("https:// to", "ken:[REDACTED]")
        );
        // `[REDACTED-JWT]` distinguishes the marker-skip branch from re-writing `[REDACTED]`.
        let cookie_jwt_and_auth = "Cookie: [REDACTED-JWT]\nAuthorization: s1";
        assert_eq!(
            redact_header_secret_fields(cookie_jwt_and_auth),
            "Cookie: [REDACTED-JWT]\nAuthorization: [REDACTED]"
        );
        let cookie_plain_and_auth = "Cookie: [REDACTED]\nAuthorization: s1";
        assert_eq!(
            redact_header_secret_fields(cookie_plain_and_auth),
            "Cookie: [REDACTED]\nAuthorization: [REDACTED]"
        );

        // 3. `redact_bearer_tokens`: exact `BEARER_LEN` EOF and post-marker advance.
        assert_eq!(redact_bearer_tokens("Bearer"), "Bearer");
        assert_eq!(
            redact_bearer_tokens("Bearer [REDACTED] Bearer s1"),
            "Bearer [REDACTED] Bearer [REDACTED]"
        );
        assert_eq!(redact_bearer_tokens("Bearer\t s1"), "Bearer\t [REDACTED]");
    }
}
