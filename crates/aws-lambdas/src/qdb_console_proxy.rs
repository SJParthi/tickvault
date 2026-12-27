//! QuestDB console BACK Lambda (B4) — VPC-attached dumb HTTP relay, ZERO
//! secrets. Rust port of `deploy/aws/lambda/questdb-console-proxy/handler.py`
//! (rust-only phase 2b-3, 2026-07-18). Behavior parity is the contract; the
//! Legacy source is the oracle and every deviation is documented inline.
//!
//! Invoked ONLY by the front Lambda (qdb-console-front) via
//! lambda:InvokeFunction with a JSON envelope:
//!   `{"method", "path", "rawQuery", "headers": {accept, content-type, ...}}`
//! Relays the request to QuestDB on the box's PRIVATE IP inside the VPC
//! (env `QDB_BASE`, e.g. `http://<vpc-private-ip>:9000` — injected by
//! Terraform from `aws_instance.tv_app.private_ip`; NEVER hardcoded) and
//! returns `{"status", "headers": {content-type, content-encoding,
//! cache-control, location}, "body_b64"}` (`location` forwarded on BOTH the
//! success and error-status arms so the front can relay a body-less 3xx) or
//! `{"err": "box_unreachable" | "too_large" | "bad_path" | "denied" |
//! "denied_sql" | "upstream_timeout"}`.
//!
//! WHY THIS LAMBDA EXISTS + WHY IT IS SECRET-FREE: a VPC Lambda in this VPC
//! has NO internet/AWS-API path (single public subnet, no NAT, no VPC
//! endpoints), so it CANNOT read SSM at runtime. All auth/secret work lives
//! in the non-VPC front Lambda. This hop carries zero secrets and makes ZERO
//! AWS SDK calls at runtime — a plain HTTP client to the box. The box SG
//! opens TCP 9000 to THIS Lambda's SG only; nothing public.
//!
//! DEFENSE-IN-DEPTH (zero trust of the front): this handler re-runs the SAME
//! read-only SQL gate on /exec + /exp and re-applies the SAME GET/HEAD +
//! path whitelist. A compromised or buggy front cannot turn this relay into
//! a writer.
//!
//! B4 r3 shell-hang fix carry-over (2026-07-06, evidence: §9a/§10 of
//! docs/incidents/2026-07-06-questdb-console-shell-hang/repro-evidence.md):
//! QuestDB 9.3.5 answers GET / with an UNFRAMED keep-alive 301 (no
//! Content-Length, no Transfer-Encoding) and NEVER closes the socket — even
//! under request `Connection: close`. The legacy fix pair is preserved
//! byte-for-byte in behavior:
//!   (1) GET / is rewritten to /index.html so the unframed 301 is never
//!       elicited (the framed shell answers in ~4ms), and
//!   (2) redirects are NEVER followed and a 3xx is relayed BODY-LESS
//!       (status + Location only; reading an unframed 3xx body would block
//!       until the socket timeout). In the legacy runtime this was the
//!       `_NoFollowRedirect` opener; here the live client is built with
//!       `reqwest::redirect::Policy::none()` and [`handle_core`]'s 3xx arm
//!       structurally never touches the body reader (bomb-reader ratchet in
//!       the tests).

use base64::Engine as _;
use serde_json::{Map, Value, json};

/// Deployed-bytes proof marker (proof-3 ratchet: `build_marker_present`).
/// Byte-identical to the legacy `QDB_CONSOLE_BUILD` and to the front's copy.
pub const QDB_CONSOLE_BUILD: &str = "b4-qdb-console-2026-07-06-r3";

/// Single-timeout tradeoff (legacy FIX 8): urllib's `timeout` was the
/// SOCKET-op timeout (it bounded BOTH the connect attempt AND each blocking
/// recv). The Rust live client maps this as `connect_timeout` + the blocking
/// client's op-level `timeout` (reqwest 0.13's blocking builder exposes no
/// per-recv `read_timeout`) — a strictly TIGHTER envelope than the legacy runtime's:
/// a DRIBBLING body that the legacy runtime would let run to the back Lambda's 26s
/// timeout (questdb-console.tf) is bounded at 12s here. Documented
/// deviation; never looser than the oracle.
pub const TIMEOUT_SECS: u64 = 12;

/// Bound on opening the connection to the box (2026-12-24). The box answers
/// a connection attempt inside the VPC in about a millisecond, and a STOPPED
/// box never answers one, so waiting the full [`TIMEOUT_SECS`] only delayed
/// the offline message: on 2026-12-22 and 2026-12-24 all 24 probes of the
/// Terraform deploy gate that ran with the box off took 12 s here. 3 s still
/// allows for one lost first packet (the kernel repeats it after 1 s).
pub const CONNECT_TIMEOUT_SECS: u64 = 3;

/// Keep base64+JSON under Lambda's 6 MiB invoke envelope.
pub const MAX_BODY_BYTES: usize = 4_100_000;

/// Incremental read chunk size (legacy `_READ_CHUNK`).
pub const READ_CHUNK: usize = 262_144;

// ------------------------------------------------------- read-only SQL gate
// BYTE-IDENTICAL to the qdb-console-front gate (zero trust of the front;
// parity is ratcheted by the tests). This is an INTENTIONAL read-only
// SUPERSET of operator-control's `_is_safe_sql`: the QuestDB 9.3.5 console
// SPA issues bare introspection functions (tables(), columns('t'), ...)
// which the select/show/explain/with first-word allowlist would reject;
// operator-control wraps its OWN queries in SELECT so it never needs them.

/// Allowed read-only first keywords (parity: `_SQL_ALLOWED_PREFIXES` in
/// operator-control/handler.py — asserted by the shared-subset parity test).
pub const SQL_ALLOWED_PREFIXES: [&str; 4] = ["select", "show", "explain", "with"];

/// Banned mutating keywords, whole-word, anywhere (parity: `_SQL_BANNED`).
pub const SQL_BANNED: [&str; 31] = [
    "insert",
    "update",
    "delete",
    "drop",
    "alter",
    "truncate",
    "create",
    "copy",
    "rename",
    "reindex",
    "vacuum",
    "grant",
    "revoke",
    "backup",
    "checkpoint",
    "snapshot",
    "cancel",
    "cancel_query",
    "set",
    "refresh",
    "detach",
    "attach",
    "dedup",
    "squash",
    "resume",
    "suspend",
    "flush_query_cache",
    "touch",
    "long_sequence",
    "read_parquet",
    "parquet_metadata",
];

pub const MAX_SQL_LEN: usize = 20_000;

/// Read-only introspection funcs the QuestDB 9.3.5 console calls bare
/// against /exec. The exact set is to be LIVE-VERIFIED against the deployed
/// console.
pub const SQL_ALLOWED_FUNCS: [&str; 11] = [
    "tables",
    "columns",
    "table_columns",
    "materialized_views",
    "wal_tables",
    "table_partitions",
    "functions",
    "hydrate_table_metadata",
    "memory_metrics",
    "reader_pool",
    "query_activity",
];

/// Legacy `\w` word-character test (`re` str patterns are unicode-aware):
/// letters, digits, underscore.
pub(crate) fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Whole-word occurrence scan — the Rust equivalent of
/// `re.search(r"\b" + kw + r"\b", q)` for an all-lowercase-ascii `kw`.
fn contains_word(haystack: &str, word: &str) -> bool {
    let mut start = 0;
    while let Some(idx) = haystack[start..].find(word) {
        let at = start + idx;
        let end = at + word.len();
        let before_ok = haystack[..at]
            .chars()
            .next_back()
            .is_none_or(|c| !is_word_char(c));
        let after_ok = haystack[end..]
            .chars()
            .next()
            .is_none_or(|c| !is_word_char(c));
        if before_ok && after_ok {
            return true;
        }
        // Advance one byte past the match start (kw is ascii; the haystack
        // slice at `at` starts an ascii char, so at+1 is a char boundary
        // only if the next byte is — step to the next char boundary safely.
        start = end;
    }
    false
}

/// First SQL identifier token of an already-lowercased query (letters, digits,
/// underscores) so `select_foo` / `select1` cannot match `select`.
fn first_token(q: &str) -> &str {
    let end = q
        .char_indices()
        .find(|(_, c)| !(c.is_ascii_alphanumeric() || *c == '_'))
        .map_or(q.len(), |(i, _)| i);
    &q[..end]
}

/// Bare-call match per legacy `re.match(r"\s*([a-z_]+)\s*\(", q)` — returns
/// the function name when `q` opens with optional whitespace, a non-empty
/// `[a-z_]+` run, optional whitespace, then `(`.
pub(crate) fn leading_func_name(q: &str) -> Option<&str> {
    let after_ws = q.trim_start();
    let name_end = after_ws
        .char_indices()
        .find(|(_, c)| !(c.is_ascii_lowercase() || *c == '_'))
        .map_or(after_ws.len(), |(i, _)| i);
    if name_end == 0 {
        return None;
    }
    let rest = after_ws[name_end..].trim_start();
    if rest.starts_with('(') {
        Some(&after_ws[..name_end])
    } else {
        None
    }
}

/// True when `tail` (already lowercased and trimmed) is strictly a single
/// `LIMIT lo[, hi]` clause with no trailing tokens.
fn is_limit_clause_only(tail: &str) -> bool {
    let Some(rest) = tail.strip_prefix("limit") else {
        return false;
    };
    let after_kw = rest.trim_start();
    if after_kw.len() == rest.len() {
        return false; // missing whitespace after LIMIT
    }
    fn parse_signed_int(s: &str) -> Option<&str> {
        let s = s.strip_prefix('-').unwrap_or(s);
        let digits = s.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            None
        } else {
            Some(&s[digits..])
        }
    }
    let Some(rem) = parse_signed_int(after_kw) else {
        return false;
    };
    let rem = rem.trim_start();
    if rem.is_empty() {
        return true;
    }
    let Some(after_comma) = rem.strip_prefix(',') else {
        return false;
    };
    let Some(end) = parse_signed_int(after_comma.trim_start()) else {
        return false;
    };
    end.trim().is_empty()
}

/// True when an already-lowercased, comment-free, semicolon-free query `q` is
/// a standalone call to one of [`SQL_ALLOWED_FUNCS`] (no nested subqueries,
/// no `UNION` / `JOIN` / comma-join clauses), optionally followed only by a
/// single trailing `LIMIT` clause (matching `cap_sql_rows` output).
fn is_standalone_allowed_func_call(q: &str) -> bool {
    let after_ws = q.trim_start();
    let Some(name) = leading_func_name(after_ws) else {
        return false;
    };
    if !SQL_ALLOWED_FUNCS.contains(&name) {
        return false;
    }
    let rest = after_ws[name.len()..].trim_start();
    let Some(args_and_tail) = rest.strip_prefix('(') else {
        return false;
    };
    let mut in_single_quote = false;
    let mut chars = args_and_tail.char_indices().peekable();
    let mut close_idx: Option<usize> = None;
    while let Some((idx, ch)) = chars.next() {
        if in_single_quote {
            if ch == '\'' {
                if matches!(chars.peek(), Some(&(_, '\''))) {
                    chars.next();
                } else {
                    in_single_quote = false;
                }
            }
            continue;
        }
        match ch {
            '\'' => in_single_quote = true,
            '(' => return false, // reject nested calls / subqueries inside bare func args
            ')' => {
                close_idx = Some(idx);
                break;
            }
            c if c.is_whitespace()
                || c.is_ascii_alphanumeric()
                || matches!(c, '_' | ',' | '.' | '-' | '+') => {}
            _ => return false,
        }
    }
    if in_single_quote {
        return false;
    }
    let Some(idx) = close_idx else {
        return false;
    };
    let tail = args_and_tail[idx + 1..].trim();
    tail.is_empty() || is_limit_clause_only(tail)
}

/// Replace single-quoted SQL string literals (handling `''` escapes) with
/// spaces so data values like `'resume'` do not trip operational keyword bans,
/// while explicitly lexing double-quoted SQL identifiers (`"..."`, handling
/// `""` escapes) so a `'` inside `"'"` can NEVER enter single-quoted string
/// mode and hide real SQL tokens. Emits double-quoted identifier contents
/// delimited by spaces so `"files"('/')` and `"flush_query_cache"()` remain
/// visible. Returns `None` (fail closed) on unterminated `'` / `"` quotes,
/// backticks, or bare `$` dollar-quotes (`$$` / `$tag$`).
fn strip_single_quoted_literals(input: &str) -> Option<String> {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\'' => {
                out.push(' ');
                let mut closed = false;
                while let Some(inner) = chars.next() {
                    if inner == '\'' {
                        if matches!(chars.peek(), Some('\'')) {
                            chars.next();
                        } else {
                            closed = true;
                            break;
                        }
                    }
                }
                if !closed {
                    return None;
                }
                out.push(' ');
            }
            '"' => {
                out.push(' ');
                let mut closed = false;
                while let Some(inner) = chars.next() {
                    if inner == '"' {
                        if matches!(chars.peek(), Some('"')) {
                            chars.next();
                            out.push(' ');
                        } else {
                            closed = true;
                            break;
                        }
                    } else {
                        out.push(inner);
                    }
                }
                if !closed {
                    return None;
                }
                out.push(' ');
            }
            '`' | '$' => return None,
            _ => out.push(ch),
        }
    }
    Some(out)
}

/// True when `unquoted` (already lowercased) invokes QuestDB's `files(...)`
/// table function (`\bfiles[\s\p{Cc}]*\(`), preventing host filesystem
/// enumeration via ASCII, Unicode NBSP, or control-char separators.
fn calls_files_table_fn(unquoted: &str) -> bool {
    let mut start = 0;
    while let Some(rel) = unquoted[start..].find("files") {
        let at = start + rel;
        let end = at + "files".len();
        let before_ok = unquoted[..at]
            .chars()
            .next_back()
            .is_none_or(|c| !is_word_char(c));
        if before_ok
            && unquoted[end..]
                .chars()
                .find(|c| !(c.is_whitespace() || c.is_control()))
                .is_some_and(|c| c == '(')
        {
            return true;
        }
        start = end;
    }
    false
}

/// Read-only gate (hardened 2026-07-02; introspection superset 2026-07-03;
/// Wave-32 W32-A5-02 bare-func suffix hardening; Wave-42 `files(...)`,
/// control-char, dollar-quote, and single-quoted literal hardening).
/// Rules, all fail-closed — legacy `_is_safe_sql` parity:
/// 1. NO CONTROL CHARS outside `\t`, `\n`, `\r`, and SINGLE STATEMENT: one
///    trailing ';' is stripped; ANY remaining ';' rejects (closes the
///    "select 1; <unlisted mutator>" chaining gap).
/// 2. NO SQL COMMENTS ('--' or '/*'): keeps the banned-word scan honest —
///    comments could otherwise hide/split keywords.
/// 3. First TOKEN must be an allowed read-only keyword (select/show/explain/
///    with) OR a standalone bare call to a read-only introspection function in
///    [`SQL_ALLOWED_FUNCS`] (e.g. `tables()`, `table_partitions('ticks')`,
///    optionally with a trailing `LIMIT`), so the QuestDB console's own
///    introspection works while `tables() UNION ALL SELECT * FROM ticks` /
///    `JOIN` / comma-join bypasses are rejected. "explainx ..." / "selector ..."
///    are still rejected.
/// 4. No core SQL mutator keyword (`SQL_BANNED[..16]`) anywhere, no QuestDB
///    operational mutator (`SQL_BANNED[16..]`) or `files(...)` call outside
///    single-quoted string literals (an unclosed quote, backtick, or bare `$`
///    dollar-quote fails closed).
///
/// Pure function — fully unit-tested.
pub fn is_safe_sql(query: &str) -> bool {
    // Fail closed on any control character outside ordinary SQL whitespace
    // (`\t`, `\n`, `\r`) — catches post-decode `%0b` etc. before `.trim()`.
    if query
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\t' | '\n' | '\r'))
    {
        return false;
    }
    let lowered = query.trim().to_lowercase();
    let mut q: &str = &lowered;
    if q.is_empty() {
        return false;
    }
    // Rule 1 — single statement: strip ONE trailing ';', reject any other.
    if let Some(stripped) = q.strip_suffix(';') {
        q = stripped.trim_end();
    }
    if q.is_empty() || q.contains(';') {
        return false;
    }
    // Rule 2 — no comments.
    if q.contains("--") || q.contains("/*") {
        return false;
    }
    // Rule 3 — allowed first token: keyword OR standalone read-only introspection func.
    let first = first_token(q);
    let allowed_first = SQL_ALLOWED_PREFIXES.contains(&first) || is_standalone_allowed_func_call(q);
    if !allowed_first {
        return false;
    }
    // Rule 4 — balanced quotes + no `files(...)` + no banned keywords.
    // Core SQL DML/DDL mutators (`SQL_BANNED[..16]`) remain fail-closed even
    // inside quotes (preserving legacy oracle corpus parity), while QuestDB
    // operational keywords (`SQL_BANNED[16..]`, e.g. `resume`/`suspend`/`set`)
    // and `files(...)` are scanned outside single-quoted string literals so
    // queries like `WHERE action = 'resume'` succeed.
    let Some(unquoted) = strip_single_quoted_literals(q) else {
        return false;
    };
    if calls_files_table_fn(&unquoted) {
        return false;
    }
    !SQL_BANNED[..16].iter().any(|kw| contains_word(q, kw))
        && !SQL_BANNED[16..]
            .iter()
            .any(|kw| contains_word(&unquoted, kw))
}

// --------------------------------------------------------------- path gating
// SAME whitelist + traversal defense as the front (parity ratcheted by
// tests).

pub const STATIC_EXTS: [&str; 10] = [
    ".html", ".js", ".css", ".svg", ".png", ".woff2", ".ico", ".map", ".json", ".txt",
];

/// The legacy `_STATIC_EXTS` tuple carries an 11th entry `.webmanifest`;
/// keeping the array + tail split makes the const arity explicit.
pub const STATIC_EXT_WEBMANIFEST: &str = ".webmanifest";

fn has_static_ext(path_lower: &str) -> bool {
    STATIC_EXTS.iter().any(|e| path_lower.ends_with(e))
        || path_lower.ends_with(STATIC_EXT_WEBMANIFEST)
}

/// Legacy `urllib.parse.unquote` parity for the traversal check: decode
/// every valid `%XX` hex pair to its byte; leave invalid sequences literal;
/// decode the byte string as UTF-8 with replacement (errors='replace').
fn percent_unquote(raw: &str) -> String {
    percent_encoding::percent_decode_str(raw)
        .decode_utf8_lossy()
        .into_owned()
}

/// Path-confusion / traversal reject (zero-trust re-check of the front).
/// True = reject. Checks the raw path AND its URL-decoded form for `..`,
/// `//`, `\`, encoded separators (%2e/%2f/%5c, any case) and control chars.
pub fn bad_path(raw_path: &str) -> bool {
    if !raw_path.is_empty() && !raw_path.starts_with('/') {
        return true;
    }
    let low = raw_path.to_lowercase();
    if low.contains("%2e")
        || low.contains("%2f")
        || low.contains("%5c")
        || low.contains("%3f")
        || low.contains("%23")
        || low.contains("%40")
    {
        return true;
    }
    let decoded = percent_unquote(raw_path);
    for f in [raw_path, decoded.as_str()] {
        if f.contains("..")
            || f.contains("//")
            || f.contains('\\')
            || f.contains('?')
            || f.contains('#')
            || f.contains('@')
        {
            return true;
        }
        if f.chars().any(|ch| (ch as u32) < 0x20 || ch == '\x7f') {
            return true;
        }
    }
    false
}

/// `_classify_path` verdicts, with the exact legacy string labels for the
/// parity ratchets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathKind {
    Deny,
    Method,
    Sql,
    Static,
}

impl PathKind {
    pub fn as_str(self) -> &'static str {
        match self {
            PathKind::Deny => "deny",
            PathKind::Method => "method",
            PathKind::Sql => "sql",
            PathKind::Static => "static",
        }
    }
}

/// Legacy `_classify_path` parity (`path or "/"` then `.rstrip()`).
pub fn classify_path(method: &str, path: &str) -> PathKind {
    let base = if path.is_empty() { "/" } else { path };
    let p = base.trim_end();
    let allowed_sql = p == "/exec" || p == "/exp";
    let allowed_static = matches!(p, "/" | "/index.html" | "/chk" | "/settings")
        || p.starts_with("/assets/")
        || has_static_ext(&p.to_lowercase());
    if !(allowed_sql || allowed_static) {
        return PathKind::Deny;
    }
    if method != "GET" && method != "HEAD" {
        return PathKind::Method;
    }
    if allowed_sql {
        PathKind::Sql
    } else {
        PathKind::Static
    }
}

/// Legacy `parse_qs(raw_query).get("query", [""])[0]` parity: '&'-separated
/// pairs, '+' as space, percent-decoded UTF-8 with replacement, BLANK values
/// dropped (parse_qs default `keep_blank_values=False`), first survivor
/// wins.
pub(crate) fn query_param(raw_query: &str, name: &str) -> String {
    for (k, v) in form_urlencoded::parse(raw_query.as_bytes()) {
        if k == name && !v.is_empty() {
            return v.into_owned();
        }
    }
    String::new()
}

/// Returns `None` when the request may be relayed, else the typed err code
/// (legacy `_gate` returned `""` / the code).
pub fn gate(method: &str, path: &str, raw_query: &str) -> Option<&'static str> {
    match classify_path(method, path) {
        PathKind::Deny | PathKind::Method => Some("denied"),
        PathKind::Sql => {
            let mut found: Option<String> = None;
            for (k, v) in form_urlencoded::parse(raw_query.as_bytes()) {
                if k == "query" && !v.is_empty() {
                    if found.is_some() {
                        // Reject HTTP Parameter Pollution (duplicate query= params).
                        return Some("denied_sql");
                    }
                    found = Some(v.into_owned());
                }
            }
            let Some(q) = found else {
                return Some("denied_sql");
            };
            // Legacy `len(q)` counts CHARS, not bytes.
            if q.chars().count() > MAX_SQL_LEN || !is_safe_sql(&q) {
                Some("denied_sql")
            } else {
                None
            }
        }
        PathKind::Static => None,
    }
}

// ------------------------------------------------------------- upstream seam
// The legacy handler called `urllib.request.urlopen` directly and the tests
// mock-patched it. The Rust port injects the upstream through this seam so
// the pure core stays fully unit-testable; [`ReqwestUpstream`] is the live
// implementation the bin wires in.

/// One relayed request. `timeout_secs` mirrors the legacy
/// `urlopen(req, timeout=_TIMEOUT_SECS)` argument so the fakes can pin it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayRequest {
    pub method: String,
    pub url: String,
    /// Lowercase header names, insertion order. HTTP header names are
    /// case-insensitive on the wire (urllib title-cased them; reqwest
    /// lowercases them — same bytes semantics).
    pub headers: Vec<(String, String)>,
    pub timeout_secs: u64,
}

impl RelayRequest {
    /// Case-insensitive header lookup for tests.
    pub fn header(&self, name: &str) -> Option<&str> {
        let want = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(k, _)| k.to_ascii_lowercase() == want)
            .map(|(_, v)| v.as_str())
    }
}

/// Connect/transport failure classification — the legacy
/// `except (TimeoutError, socket.timeout)` vs `except URLError/Exception`
/// split (a URLError WRAPPING a socket timeout is still a timeout).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchError {
    Timeout,
    Unreachable,
}

/// Body-read failure classification. `Timeout` is the unframed-body
/// per-recv timeout (legacy fixer round 2 → `upstream_timeout`); `Other`
/// collapses the legacy fixer-round-3 class (ConnectionResetError /
/// IncompleteRead / ConnectionAbortedError — peer RST mid body) →
/// `box_unreachable`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BodyReadError {
    Timeout,
    Other,
}

/// Chunked body reader — the legacy runtime's `fp.read(_READ_CHUNK)` semantics: an
/// empty chunk means EOF.
pub trait BodyRead {
    fn read_chunk(&mut self, max_len: usize) -> Result<Vec<u8>, BodyReadError>;
}

/// The upstream response as the relay sees it — status + lowercase headers
/// + a lazily-read body (the 3xx arm must be able to relay WITHOUT reading).
pub struct UpstreamResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Box<dyn BodyRead>,
}

impl UpstreamResponse {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// The urlopen seam. In the legacy runtime every 3xx ALSO surfaced through this call
/// (as an HTTPError with an unread body, courtesy of `_NoFollowRedirect`);
/// here the live impl disables redirects so a 3xx arrives as a plain
/// response and [`handle_core`] relays it body-less.
pub trait Upstream {
    fn fetch(&mut self, req: &RelayRequest) -> Result<UpstreamResponse, FetchError>;
}

/// Incremental read bounded at [`MAX_BODY_BYTES`]. Returns `(body, over)`
/// where `over=true` means the cap was exceeded (body is truncated to the
/// cap). Used on BOTH the success and the error-status path so neither
/// reads-then-slices (legacy `_read_capped`).
pub fn read_capped(fp: &mut dyn BodyRead) -> Result<(Vec<u8>, bool), BodyReadError> {
    let mut out: Vec<u8> = Vec::new();
    let mut total = 0usize;
    loop {
        let chunk = fp.read_chunk(READ_CHUNK)?;
        if chunk.is_empty() {
            return Ok((out, false));
        }
        let room = MAX_BODY_BYTES - total;
        if chunk.len() > room {
            out.extend_from_slice(&chunk[..room]);
            return Ok((out, true));
        }
        total += chunk.len();
        out.extend_from_slice(&chunk);
    }
}

// ------------------------------------------------------------------- handler

fn err_json(code: &str) -> Value {
    json!({ "err": code })
}

/// Legacy `str(event.get(key, default))` parity for the envelope fields.
/// Deliberate documented deviation: a JSON `null` renders as the default
/// (the legacy runtime rendered `str(None) == "None"`); non-string scalars render via
/// their JSON text (legacy `str(5) == "5"` — same for numbers/bools).
fn event_str(event: &Value, key: &str, default: &str) -> String {
    match event.get(key) {
        None | Some(Value::Null) => default.to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

/// Legacy `str(event.get("rawQuery", "") or "")` — any falsy value (null,
/// "", 0, false) collapses to "".
fn event_raw_query(event: &Value) -> String {
    match event.get("rawQuery") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(true)) => "true".to_string(),
        Some(Value::Number(n)) if n.as_f64() != Some(0.0) => n.to_string(),
        _ => String::new(),
    }
}

/// Maximum allowed byte length of any single relayed HTTP header value.
pub const MAX_RELAY_HEADER_VALUE_BYTES: usize = 1_024;

/// True for hop-by-hop headers (RFC 7230 §6.1) or credential/auth headers that
/// must NEVER be forwarded across the front ↔ back ↔ QuestDB boundary.
#[must_use]
pub fn is_forbidden_relay_header(name: &str) -> bool {
    matches!(
        name.trim().to_ascii_lowercase().as_str(),
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailers"
            | "transfer-encoding"
            | "upgrade"
            | "authorization"
            | "cookie"
            | "set-cookie"
            | "x-control-key"
            | "x-api-key"
            | "x-amz-security-token"
    )
}

/// True iff `value` is a safe single-line HTTP header value (non-empty,
/// bounded length, zero CR/LF/NUL/control bytes other than HTAB).
#[must_use]
pub fn is_safe_header_value(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_RELAY_HEADER_VALUE_BYTES
        && !value
            .bytes()
            .any(|b| b == b'\r' || b == b'\n' || b == 0 || (b < 0x20 && b != b'\t') || b == 0x7f)
}

/// True iff `loc` is a safe relative-origin redirect target (single leading
/// `/`, not protocol-relative `//`, no backslashes, safe header value).
#[must_use]
pub fn is_safe_relative_location(loc: &str) -> bool {
    loc.starts_with('/')
        && !loc.starts_with("//")
        && !loc.contains('\\')
        && is_safe_header_value(loc)
}

/// Defense-in-depth SQL row-cap enforcement matching `qdb_console_front`:
/// - Caps the `query` SQL `LIMIT` clause via `qdb_console_front::cap_sql_rows`
/// - Drops non-whitelisted query params and deduplicates repeated keys
/// - Clamps `limit` via `qdb_console_front::clamp_limit_param`
/// - Appends `limit=<SQL_MAX_ROWS>` when omitted on `/exec` or `/exp`
#[must_use]
pub fn enforce_sql_row_cap(path: &str, raw_query: &str) -> String {
    let mut query_val: Option<String> = None;
    let mut passthrough: Vec<(String, String)> = Vec::new();
    let mut seen_keys: Vec<String> = Vec::new();

    for (k, v) in form_urlencoded::parse(raw_query.as_bytes()) {
        if k == "query" && !v.is_empty() && query_val.is_none() {
            query_val = Some(crate::qdb_console_front::cap_sql_rows(&v));
            continue;
        }
        if crate::qdb_console_front::PASSTHROUGH_PARAMS.contains(&k.as_ref())
            && !seen_keys.iter().any(|existing| existing == k.as_ref())
        {
            let value = if k == "limit" {
                crate::qdb_console_front::clamp_limit_param(&v)
            } else {
                v.into_owned()
            };
            seen_keys.push(k.to_string());
            passthrough.push((k.into_owned(), value));
        }
    }

    let mut serializer = form_urlencoded::Serializer::new(String::new());
    if let Some(capped_q) = query_val {
        serializer.append_pair("query", &capped_q);
    }
    let has_limit = passthrough.iter().any(|(k, _)| k == "limit");
    for (k, v) in &passthrough {
        serializer.append_pair(k, v);
    }
    let trimmed_path = path.trim_end();
    if (trimmed_path == "/exec" || trimmed_path == "/exp") && !has_limit {
        serializer.append_pair("limit", &crate::qdb_console_front::SQL_MAX_ROWS.to_string());
    }
    serializer.finish()
}

fn relay_out_headers(resp: &UpstreamResponse) -> Map<String, Value> {
    let mut out = Map::new();
    for k in [
        "content-type",
        "content-encoding",
        "cache-control",
        "location",
    ] {
        if is_forbidden_relay_header(k) {
            continue;
        }
        if let Some(v) = resp.header(k)
            && is_safe_header_value(v)
        {
            if k == "location" && !is_safe_relative_location(v) {
                continue;
            }
            out.insert(k.to_string(), Value::String(v.to_string()));
        }
    }
    out
}

/// The full handler core — legacy `lambda_handler` parity, with the
/// upstream injected. `qdb_base` is the `QDB_BASE` env value (read by the
/// bin per invoke; Lambda env is static per sandbox, so this matches the
/// Legacy module-import read).
pub fn handle_core(event: &Value, qdb_base: &str, upstream: &mut dyn Upstream) -> Value {
    let method = event_str(event, "method", "GET").to_uppercase();
    let mut path = event_str(event, "path", "/");
    let raw_query = event_raw_query(event);
    let empty = Map::new();
    let in_headers = event
        .get("headers")
        .and_then(Value::as_object)
        .unwrap_or(&empty);

    if qdb_base.is_empty() {
        return err_json("box_unreachable");
    }

    // Zero-trust path-confusion reject BEFORE classification (the front
    // already rejects these, but the VPC hop trusts nothing).
    if bad_path(&path) {
        return err_json("bad_path");
    }

    // WHATWG URL parsing strips ASCII \t/\r/\n from query strings before
    // transmission, while `form_urlencoded::parse` keeps them — reject any
    // control byte or '#' fragment delimiter so a direct caller cannot split a
    // keyword or duplicate `query` key past `gate()`.
    if raw_query
        .bytes()
        .any(|b| b < 0x20 || b == 0x7f || b == b'#')
    {
        return err_json("bad_path");
    }

    if let Some(denied) = gate(&method, &path, &raw_query) {
        return err_json(denied);
    }

    let effective_query = if classify_path(&method, &path) == PathKind::Sql {
        enforce_sql_row_cap(&path, &raw_query)
    } else {
        raw_query
    };

    // B4 r3 shell-load fix: QuestDB 9.3.5 does NOT serve the console shell
    // at "/" — it answers an UNFRAMED keep-alive 301 -> /index.html and
    // never closes the socket, so any read-until-EOF relay hangs until its
    // socket timeout. Never elicit the 301: fetch the framed shell
    // directly. GET-only on purpose: HEAD / keeps relaying verbatim
    // (QuestDB answers a FRAMED chunked 405 in 1.2ms; HEAD /index.html is
    // live-unverified — don't change untested behavior). The browser URL
    // stays "/"; the shell's RELATIVE asset refs resolve identically.
    if method == "GET" && (path == "/" || path.is_empty()) {
        path = "/index.html".to_string();
    }

    let mut url = format!("{}{}", qdb_base.trim_end_matches('/'), path);
    if !effective_query.is_empty() {
        url.push('?');
        url.push_str(&effective_query);
    }

    // Forward only clean, allowlisted `accept` + `content-type` from the
    // browser (never hop-by-hop, auth/cookie, or CRLF-tainted values).
    // `accept-encoding` is deliberately NOT forwarded: the retained-hygiene
    // pair below keeps the OBSERVED static paths Content-Length'd /
    // uncompressed (repro-evidence.md §6b); /exec stays chunked (§1)
    // regardless. `Connection: close` is retained as defense-in-depth ONLY
    // — the raw-socket proof showed QuestDB 9.3.5 does NOT honor it on the
    // / 301 (repro-evidence.md §3/§10); the actual fixes are the rewrite
    // above + the never-follow body-less 3xx relay below.
    let mut headers: Vec<(String, String)> = Vec::new();
    for allowed in ["accept", "content-type"] {
        if is_forbidden_relay_header(allowed) {
            continue;
        }
        let found = in_headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(allowed))
            .map(|(_, v)| v);
        if let Some(v) = found {
            let s = match v {
                Value::String(s) => s.clone(),
                Value::Null | Value::Bool(false) => String::new(),
                other => other.to_string(),
            };
            if is_safe_header_value(&s) {
                headers.push((allowed.to_string(), s));
            }
        }
    }
    headers.push(("accept-encoding".to_string(), "identity".to_string()));
    headers.push(("connection".to_string(), "close".to_string()));

    let relay_req = RelayRequest {
        method: method.clone(),
        url,
        headers,
        timeout_secs: TIMEOUT_SECS,
    };

    let mut resp = match upstream.fetch(&relay_req) {
        Ok(r) => r,
        // Diagnostic honesty (B4 r2): a timeout AFTER the connection opened
        // means the box was REACHABLE but slow. Distinct code so the front
        // returns 504. A box that never took the connection (refused, or a
        // connect timeout: a stopped box) is the offline 503 — see the live
        // classifier (2026-12-24; a connect timeout read as "slow" before).
        Err(FetchError::Timeout) => return err_json("upstream_timeout"),
        Err(FetchError::Unreachable) => return err_json("box_unreachable"),
    };

    let out_headers = relay_out_headers(&resp);
    let status = resp.status;

    // 3xx is special: with redirects disabled it arrives here un-drained,
    // and it may be DELIMITER-LESS on a socket QuestDB never closes (the /
    // 301 class) — reading it would block until the socket timeout. Relay
    // 3xx body-less (status + Location); the front forwards Location and
    // the browser follows.
    if (300..400).contains(&status) {
        return json!({ "status": status, "headers": out_headers, "body_b64": "" });
    }

    // Body-read error mapping is IDENTICAL on the success (<300) and the
    // error-status (>=400) arm in the legacy oracle: a per-recv timeout on
    // an unframed body -> upstream_timeout (fixer round 2); any other read
    // failure (peer RST mid body / IncompleteRead / aborted) ->
    // box_unreachable (fixer round 3 + the success path's blanket arm).
    let (body, over) = match read_capped(resp.body.as_mut()) {
        Ok(pair) => pair,
        Err(BodyReadError::Timeout) => return err_json("upstream_timeout"),
        Err(BodyReadError::Other) => return err_json("box_unreachable"),
    };

    // QuestDB error responses (e.g. /exec 400 with JSON body) are VALID
    // console traffic — relay them. Only the success arm enforces the
    // too_large verdict (legacy parity: the HTTPError arm ignored `over`
    // and relayed the capped body).
    if status < 300 && over {
        return err_json("too_large"); // → front 502, never 503
    }

    json!({
        "status": status,
        "headers": out_headers,
        "body_b64": base64::engine::general_purpose::STANDARD.encode(&body),
    })
}

// ------------------------------------------------------------ live upstream

/// The live relay client. Redirect policy is NONE (the `_NoFollowRedirect`
/// port — a 3xx must surface to [`handle_core`] un-followed and un-read),
/// with the legacy single-timeout semantics mapped to
/// `connect_timeout` + the blocking client's op-level `timeout` (reqwest
/// 0.13's blocking builder exposes no per-recv `read_timeout`; its
/// `timeout` covers connect/read/write ops — a deliberate, documented
/// deviation that is strictly TIGHTER than the legacy runtime's per-socket-op
/// timeout, never looser).
pub struct ReqwestUpstream {
    client: reqwest::blocking::Client,
}

static SHARED_QDB_CLIENT: std::sync::OnceLock<reqwest::blocking::Client> =
    std::sync::OnceLock::new();

impl ReqwestUpstream {
    pub fn new() -> Result<Self, reqwest::Error> {
        if let Some(client) = SHARED_QDB_CLIENT.get() {
            return Ok(Self {
                client: client.clone(),
            });
        }
        let upstream = Self::with_timeouts(
            std::time::Duration::from_secs(CONNECT_TIMEOUT_SECS),
            std::time::Duration::from_secs(TIMEOUT_SECS),
        )?;
        if SHARED_QDB_CLIENT.set(upstream.client.clone()).is_err() {
            // Another thread initialized the shared client concurrently.
        }
        Ok(upstream)
    }

    /// Timeout-injectable constructor so the live tests can exercise the
    /// timeout classification in milliseconds instead of 12s.
    pub fn with_timeouts(
        connect: std::time::Duration,
        read: std::time::Duration,
    ) -> Result<Self, reqwest::Error> {
        let client = reqwest::blocking::Client::builder()
            // Never route private VPC QuestDB relay traffic through ambient
            // HTTP_PROXY / HTTPS_PROXY / ALL_PROXY env vars.
            .no_proxy()
            // The `_NoFollowRedirect` port: never follow ANY 3xx (QuestDB's
            // / 301 is unframed on a never-closed socket; following would
            // hang draining it).
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(connect)
            // Op-level timeout (see the struct doc): reqwest 0.13's blocking
            // builder has no `read_timeout`; `timeout` bounds connect/read/
            // write operations — a tighter-than-legacy envelope.
            .timeout(read)
            .build()?;
        Ok(Self { client })
    }
}

/// A connection that never opened is an unreachable box, whether it was
/// refused or timed out. After that, a reqwest transport error is a timeout
/// when any layer of its source chain says so (the legacy
/// `URLError(reason=socket.timeout)` unwrap).
fn classify_transport_error(e: &reqwest::Error) -> FetchError {
    if e.is_connect() {
        return FetchError::Unreachable;
    }
    if e.is_timeout() {
        return FetchError::Timeout;
    }
    // Walk the source chain for a wrapped io timeout (URLError parity).
    let mut src: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(e);
    while let Some(s) = src {
        if let Some(io) = s.downcast_ref::<std::io::Error>()
            && matches!(
                io.kind(),
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
            )
        {
            return FetchError::Timeout;
        }
        src = s.source();
    }
    FetchError::Unreachable
}

struct BlockingBody {
    resp: reqwest::blocking::Response,
}

impl BodyRead for BlockingBody {
    fn read_chunk(&mut self, max_len: usize) -> Result<Vec<u8>, BodyReadError> {
        use std::io::Read as _;
        let mut buf = vec![0u8; max_len];
        let mut filled = 0usize;
        // io::Read may return short reads; loop until EOF or the chunk is
        // full so the capped reader sees legacy-`fp.read(n)`-like chunks.
        while filled < buf.len() {
            match self.resp.read(&mut buf[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                    ) =>
                {
                    return Err(BodyReadError::Timeout);
                }
                Err(_) => return Err(BodyReadError::Other),
            }
        }
        buf.truncate(filled);
        Ok(buf)
    }
}

impl Upstream for ReqwestUpstream {
    fn fetch(&mut self, req: &RelayRequest) -> Result<UpstreamResponse, FetchError> {
        let method = reqwest::Method::from_bytes(req.method.as_bytes())
            .map_err(|_| FetchError::Unreachable)?;
        let mut builder = self.client.request(method, &req.url);
        for (k, v) in &req.headers {
            builder = builder.header(k, v);
        }
        let resp = builder.send().map_err(|e| classify_transport_error(&e))?;
        let status = resp.status().as_u16();
        let headers = resp
            .headers()
            .iter()
            .map(|(k, v)| {
                (
                    k.as_str().to_string(),
                    String::from_utf8_lossy(v.as_bytes()).into_owned(),
                )
            })
            .collect();
        Ok(UpstreamResponse {
            status,
            headers,
            body: Box::new(BlockingBody { resp }),
        })
    }
}

/// Live entrypoint for the bin: read `QDB_BASE`, run the core on a blocking
/// thread (the blocking reqwest client must not run on the async runtime
/// worker). A join failure (panic) propagates as a Lambda FunctionError —
/// the same escape semantics an unhandled legacy exception had.
pub async fn handle(event: Value) -> Result<Value, lambda_runtime::Error> {
    let qdb_base = std::env::var("QDB_BASE").unwrap_or_default();
    let out = tokio::task::spawn_blocking(move || {
        let mut upstream = match ReqwestUpstream::new() {
            Ok(u) => u,
            // No legacy analog (urllib had no client-construction step);
            // fail-closed to the unreachable-class typed err.
            Err(_) => return err_json("box_unreachable"),
        };
        handle_core(&event, &qdb_base, &mut upstream)
    })
    .await?;
    Ok(out)
}

// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    const FAKE_BASE: &str = "http://10.42.1.99:9000";

    // ---- fakes (the legacy FakeResp / mock.patch("urlopen") equivalents)

    struct ChunkBody {
        chunks: Vec<Vec<u8>>,
    }

    impl BodyRead for ChunkBody {
        fn read_chunk(&mut self, _max: usize) -> Result<Vec<u8>, BodyReadError> {
            if self.chunks.is_empty() {
                Ok(Vec::new())
            } else {
                Ok(self.chunks.remove(0))
            }
        }
    }

    struct FailBody {
        err: BodyReadError,
    }

    impl BodyRead for FailBody {
        fn read_chunk(&mut self, _max: usize) -> Result<Vec<u8>, BodyReadError> {
            Err(self.err)
        }
    }

    /// The bomb-fp port: reading the body at all fails the test.
    struct BombBody;

    impl BodyRead for BombBody {
        fn read_chunk(&mut self, _max: usize) -> Result<Vec<u8>, BodyReadError> {
            panic!("3xx body must NEVER be read (unframed; socket never closes)");
        }
    }

    enum FakeReply {
        Response {
            status: u16,
            headers: Vec<(&'static str, &'static str)>,
            body: Box<dyn BodyRead>,
        },
        Fetch(FetchError),
    }

    /// Captures every RelayRequest (the `up.call_args` / `assert_not_called`
    /// equivalents) and pops queued replies.
    struct FakeUpstream {
        calls: Rc<RefCell<Vec<RelayRequest>>>,
        replies: Vec<FakeReply>,
    }

    impl FakeUpstream {
        fn new(replies: Vec<FakeReply>) -> Self {
            Self {
                calls: Rc::new(RefCell::new(Vec::new())),
                replies,
            }
        }

        fn never_called() -> Self {
            Self::new(Vec::new())
        }
    }

    impl Upstream for FakeUpstream {
        fn fetch(&mut self, req: &RelayRequest) -> Result<UpstreamResponse, FetchError> {
            self.calls.borrow_mut().push(req.clone());
            assert!(
                !self.replies.is_empty(),
                "upstream fetch was called but the test queued no reply (assert_not_called parity)"
            );
            match self.replies.remove(0) {
                FakeReply::Fetch(e) => Err(e),
                FakeReply::Response {
                    status,
                    headers,
                    body,
                } => Ok(UpstreamResponse {
                    status,
                    headers: headers
                        .into_iter()
                        .map(|(k, v)| (k.to_string(), v.to_string()))
                        .collect(),
                    body,
                }),
            }
        }
    }

    fn ok_resp(
        chunks: Vec<&[u8]>,
        status: u16,
        headers: Vec<(&'static str, &'static str)>,
    ) -> FakeReply {
        FakeReply::Response {
            status,
            headers,
            body: Box::new(ChunkBody {
                chunks: chunks.into_iter().map(<[u8]>::to_vec).collect(),
            }),
        }
    }

    fn html_resp(body: &[u8]) -> FakeReply {
        ok_resp(vec![body], 200, vec![("content-type", "text/html")])
    }

    fn event(method: &str, path: &str, raw_query: &str) -> Value {
        json!({ "method": method, "path": path, "rawQuery": raw_query })
    }

    fn b64d(v: &Value) -> Vec<u8> {
        base64::engine::general_purpose::STANDARD
            .decode(v["body_b64"].as_str().unwrap())
            .unwrap()
    }

    // ------------------------------------------------------------- ReGate

    #[test]
    fn regate_rejects_mutator_sql() {
        // Zero trust of the front: even if the front is bypassed, the
        // mutator dies HERE, before any socket is opened.
        let mut up = FakeUpstream::never_called();
        let r = handle_core(
            &event("GET", "/exec", "query=drop+table+ticks"),
            FAKE_BASE,
            &mut up,
        );
        assert_eq!(r, json!({"err": "denied_sql"}));
        assert!(up.calls.borrow().is_empty());
    }

    #[test]
    fn regate_rejects_chained_statement() {
        let mut up = FakeUpstream::never_called();
        let r = handle_core(
            &event("GET", "/exp", "query=select+1%3B+drop+table+ticks"),
            FAKE_BASE,
            &mut up,
        );
        assert_eq!(r, json!({"err": "denied_sql"}));
        assert!(up.calls.borrow().is_empty());
    }

    #[test]
    fn regate_rejects_missing_and_overlong_query() {
        let mut up = FakeUpstream::never_called();
        assert_eq!(
            handle_core(&event("GET", "/exec", ""), FAKE_BASE, &mut up),
            json!({"err": "denied_sql"})
        );
        let long_q = format!("query={}", "a".repeat(MAX_SQL_LEN + 1));
        assert_eq!(
            handle_core(&event("GET", "/exec", &long_q), FAKE_BASE, &mut up),
            json!({"err": "denied_sql"})
        );
        assert!(up.calls.borrow().is_empty());
    }

    #[test]
    fn path_whitelist_parity() {
        // The legacy runtime compared against the front's `_classify_path` (loaded from
        // the sibling handler file). The expected verdicts below are the
        // EXECUTED legacy front verdicts for the same 16 cases; the front
        // Rust module lands in the sibling commit and this table pins the
        // shared contract byte-for-byte.
        let cases: [(&str, &str, &str); 16] = [
            ("GET", "/exec", "sql"),
            ("GET", "/exp", "sql"),
            ("GET", "/", "static"),
            ("GET", "/index.html", "static"),
            ("GET", "/chk", "static"),
            ("GET", "/settings", "static"),
            ("GET", "/assets/app.js", "static"),
            ("GET", "/favicon.ico", "static"),
            ("GET", "/imp", "deny"),
            ("GET", "/api/x", "deny"),
            ("POST", "/exec", "method"),
            ("PUT", "/settings", "method"),
            ("POST", "/imp", "deny"),
            ("HEAD", "/", "static"),
            ("DELETE", "/exp", "method"),
            ("GET", "/weird/path", "deny"),
        ];
        for (method, path, want) in cases {
            assert_eq!(
                classify_path(method, path).as_str(),
                want,
                "whitelist parity broken for {method} {path}"
            );
        }
    }

    #[test]
    fn denied_paths_and_methods() {
        let mut up = FakeUpstream::never_called();
        assert_eq!(
            handle_core(
                &json!({"method": "GET", "path": "/imp"}),
                FAKE_BASE,
                &mut up
            ),
            json!({"err": "denied"})
        );
        assert_eq!(
            handle_core(
                &event("POST", "/exec", "query=select+1"),
                FAKE_BASE,
                &mut up
            ),
            json!({"err": "denied"})
        );
        assert!(up.calls.borrow().is_empty());
    }

    #[test]
    fn sql_gate_parity_with_operator_control_shared_subset() {
        // The back gate is a read-only SUPERSET of operator-control (adds
        // bare introspection funcs); on the NON-func corpus they must agree.
        // The legacy test loaded operator-control/handler.py live; the
        // expected verdicts below are the EXECUTED operator-control
        // `_is_safe_sql` verdicts for the shared corpus, and the tuple pins
        // mirror `opctl._SQL_ALLOWED_PREFIXES` / `opctl._SQL_BANNED`
        // byte-for-byte (operator-control/handler.py — the Rust port of
        // that lambda re-pins the same literals on its side).
        assert_eq!(SQL_ALLOWED_PREFIXES, ["select", "show", "explain", "with"]);
        assert_eq!(SQL_BANNED.len(), 31);
        assert_eq!(
            SQL_BANNED,
            [
                "insert",
                "update",
                "delete",
                "drop",
                "alter",
                "truncate",
                "create",
                "copy",
                "rename",
                "reindex",
                "vacuum",
                "grant",
                "revoke",
                "backup",
                "checkpoint",
                "snapshot",
                "cancel",
                "cancel_query",
                "set",
                "refresh",
                "detach",
                "attach",
                "dedup",
                "squash",
                "resume",
                "suspend",
                "flush_query_cache",
                "touch",
                "long_sequence",
                "read_parquet",
                "parquet_metadata",
            ]
        );
        for (q, want) in [
            ("select 1; drop table ticks", false),
            ("select 1 -- x", false),
            ("select /* x */ 1", false),
            ("backup table ticks", false),
            ("select backup from t", false),
            (r#"SELECT 1 AS "'", flush_query_cache(), 1 AS "'""#, false),
            ("SELECT * FROM parquet_metadata('x')", false),
            (r#"SELECT * FROM "files"('/')"#, false),
            (
                r#"SELECT * FROM market_halt_events WHERE "action" = 'resume'"#,
                true,
            ),
            ("WITH x AS (SELECT 1) SELECT * FROM x", true),
            ("show tables", true),
            ("select 1;", true),
            ("", false),
        ] {
            assert_eq!(is_safe_sql(q), want, "{q:?}");
        }
    }

    #[test]
    fn introspection_funcs_allowed_and_rechecked() {
        // FIX 3: the console's bare introspection funcs pass; unknown funcs
        // + chaining + banned-word-after still reject at the VPC hop.
        for fn_name in SQL_ALLOWED_FUNCS {
            assert!(is_safe_sql(&format!("{fn_name}()")), "{fn_name}");
        }
        assert!(is_safe_sql("columns('ticks')"));
        assert!(!is_safe_sql("evil_func()"));
        assert!(!is_safe_sql("tables(); drop table ticks"));
        assert!(!is_safe_sql("tables() delete"));
        assert!(!is_safe_sql("insert into t values(1)"));
    }

    #[test]
    fn introspection_func_relays_through_gate() {
        let mut up = FakeUpstream::new(vec![ok_resp(
            vec![b"[]"],
            200,
            vec![("content-type", "application/json")],
        )]);
        let r = handle_core(
            &event("GET", "/exec", "query=tables%28%29"),
            FAKE_BASE,
            &mut up,
        );
        assert_eq!(r["status"], 200);
        assert_eq!(up.calls.borrow().len(), 1);
    }

    #[test]
    fn bad_path_rejected_at_vpc_hop() {
        // FIX 1 zero-trust: even if the front is bypassed, traversal dies
        // here.
        let mut up = FakeUpstream::never_called();
        for path in [
            "/assets/../exec",
            "/exec/../imp",
            "/%2e%2e%2fexec",
            "/a//b",
            "/x\\y",
            "/exec?query=DROP+TABLE+ticks&x=.js",
            "/exec%3fquery=drop+table+ticks&.js",
            "@10.0.0.5:9000/a.js",
            "assets/app.js",
            "/index.html#frag",
        ] {
            let r = handle_core(
                &event("GET", path, "query=drop+table+ticks"),
                FAKE_BASE,
                &mut up,
            );
            assert_eq!(r, json!({"err": "bad_path"}), "{path}");
        }
        assert!(up.calls.borrow().is_empty());
    }

    #[test]
    // The legacy test pins the CONSTANT itself — a constant assertion is
    // the point (ratchet on the cap value), so the lint is waived here.
    #[allow(clippy::assertions_on_constants)]
    fn body_cap_constant_within_6mib_envelope() {
        assert!(MAX_BODY_BYTES <= 4_100_000);
    }

    // -------------------------------------------------------------- Relay

    #[test]
    fn happy_path_relays_status_headers_body() {
        let mut up = FakeUpstream::new(vec![ok_resp(
            vec![b"hello ", b"world"],
            200,
            vec![("content-type", "text/csv"), ("content-encoding", "gzip")],
        )]);
        let ev = json!({
            "method": "GET", "path": "/exp", "rawQuery": "query=show+tables",
            "headers": {"accept": "text/csv"},
        });
        let r = handle_core(&ev, FAKE_BASE, &mut up);
        assert_eq!(r["status"], 200);
        assert_eq!(b64d(&r), b"hello world");
        assert_eq!(r["headers"]["content-type"], "text/csv");
        assert_eq!(r["headers"]["content-encoding"], "gzip");
        let calls = up.calls.borrow();
        let req = &calls[0];
        assert!(req.url.starts_with("http://10.42.1.99:9000/exp?"));
        // The legacy runtime asserted `urlopen(..., timeout=_TIMEOUT_SECS)`.
        assert_eq!(req.timeout_secs, TIMEOUT_SECS);
    }

    #[test]
    fn shell_get_forces_identity_and_connection_close() {
        // B4 r3 (honest wording — the r2 premise is DISPROVEN): these two
        // headers are RETAINED hygiene, NOT the shell fix. The 2026-07-06
        // raw-socket probe proved QuestDB 9.3.5 IGNORES request
        // `Connection: close` on the / 301 and never closes the socket. The
        // actual fix is the GET / -> /index.html rewrite (asserted below) +
        // the never-follow body-less 3xx relay.
        let mut up = FakeUpstream::new(vec![html_resp(b"<!doctype html><html></html>")]);
        let ev = json!({
            "method": "GET", "path": "/",
            "headers": {"accept": "text/html", "accept-encoding": "gzip, br"},
        });
        let r = handle_core(&ev, FAKE_BASE, &mut up);
        assert_eq!(r["status"], 200);
        let calls = up.calls.borrow();
        let req = &calls[0];
        assert_eq!(req.header("accept-encoding"), Some("identity"));
        assert_eq!(req.header("connection"), Some("close"));
        // browser accept still relayed
        assert_eq!(req.header("accept"), Some("text/html"));
        // B4 r3: the shell request must target the framed /index.html.
        assert_eq!(req.url, "http://10.42.1.99:9000/index.html");
    }

    #[test]
    fn root_get_is_rewritten_to_index_html() {
        // B4 r3 L1: GET / never reaches QuestDB — the back fetches the
        // framed shell directly (the / 301 is unframed + never-closed →
        // 12s hang).
        let mut up = FakeUpstream::new(vec![html_resp(b"<!DOCTYPE html>\n<html>")]);
        let ev = json!({"method": "GET", "path": "/", "headers": {"accept": "text/html"}});
        let r = handle_core(&ev, FAKE_BASE, &mut up);
        assert_eq!(r["status"], 200);
        assert_eq!(
            up.calls.borrow()[0].url,
            "http://10.42.1.99:9000/index.html"
        );
    }

    #[test]
    fn root_rewrite_preserves_whitelisted_query() {
        // The front's whitelisted static params must survive the rewrite.
        let mut up = FakeUpstream::new(vec![html_resp(b"<!DOCTYPE html>")]);
        let r = handle_core(&event("GET", "/", "v=1"), FAKE_BASE, &mut up);
        assert_eq!(r["status"], 200);
        assert_eq!(
            up.calls.borrow()[0].url,
            "http://10.42.1.99:9000/index.html?v=1"
        );
    }

    #[test]
    fn head_root_not_rewritten() {
        // Scope pin (repro §8): HEAD / is a fast FRAMED chunked 405 from
        // QuestDB — deliberately unchanged (HEAD /index.html is
        // live-unverified). The rewrite is GET-gated.
        let mut up = FakeUpstream::new(vec![ok_resp(
            vec![b""],
            405,
            vec![("content-type", "text/plain")],
        )]);
        let _ = handle_core(&json!({"method": "HEAD", "path": "/"}), FAKE_BASE, &mut up);
        assert_eq!(up.calls.borrow()[0].url, "http://10.42.1.99:9000/");
    }

    #[test]
    fn non_root_paths_not_rewritten() {
        // Guards an over-eager rewrite: ONLY exactly GET "/" is rewritten.
        for p in ["/index.html", "/chk", "/settings", "/assets/app.js"] {
            let mut up = FakeUpstream::new(vec![html_resp(b"x")]);
            let _ = handle_core(&json!({"method": "GET", "path": p}), FAKE_BASE, &mut up);
            let url = up.calls.borrow()[0].url.clone();
            assert!(url.ends_with(p), "{p} was unexpectedly rewritten to {url}");
        }
        let mut up = FakeUpstream::new(vec![ok_resp(
            vec![b"[]"],
            200,
            vec![("content-type", "application/json")],
        )]);
        let _ = handle_core(&event("GET", "/exec", "query=select+1"), FAKE_BASE, &mut up);
        assert!(
            up.calls.borrow()[0]
                .url
                .starts_with("http://10.42.1.99:9000/exec?")
        );
    }

    #[test]
    fn root_rewrite_kills_the_unframed_301_timeout_class() {
        // Behavioral proof of the fix: a fake box that HANGS (fetch
        // timeout, exactly what the unframed keep-alive 301 read-until-EOF
        // produced) for every path EXCEPT /index.html. On r2 bytes GET /
        // returned {"err": "upstream_timeout"} (the prod 504); on r3 it
        // returns the shell with status 200 because the 301 is never
        // elicited.
        struct RewriteProbe;
        impl Upstream for RewriteProbe {
            fn fetch(&mut self, req: &RelayRequest) -> Result<UpstreamResponse, FetchError> {
                if req.url.trim_end_matches('?').ends_with("/index.html") {
                    Ok(UpstreamResponse {
                        status: 200,
                        headers: vec![("content-type".to_string(), "text/html".to_string())],
                        body: Box::new(ChunkBody {
                            chunks: vec![b"<!DOCTYPE html>".to_vec()],
                        }),
                    })
                } else {
                    Err(FetchError::Timeout)
                }
            }
        }
        let r = handle_core(
            &json!({"method": "GET", "path": "/"}),
            FAKE_BASE,
            &mut RewriteProbe,
        );
        assert_eq!(r["status"], 200);
        let body = b64d(&r);
        assert!(
            body.windows(b"<!DOCTYPE html>".len())
                .any(|w| w == b"<!DOCTYPE html>")
        );
    }

    #[test]
    fn redirect_relayed_bodyless_never_reads_body() {
        // B4 r3 L2 (non-vacuous hang guard): a 3xx body may be
        // DELIMITER-LESS on a socket QuestDB never closes — reading it
        // blocks until the 12s timeout. The bomb body proves the 3xx arm
        // NEVER touches the body. /settings is NOT rewritten, so this
        // exercises the 3xx relay arm.
        let mut up = FakeUpstream::new(vec![FakeReply::Response {
            status: 301,
            headers: vec![("location", "/index.html")],
            body: Box::new(BombBody),
        }]);
        let r = handle_core(
            &json!({"method": "GET", "path": "/settings"}),
            FAKE_BASE,
            &mut up,
        );
        assert_eq!(
            r,
            json!({"status": 301, "headers": {"location": "/index.html"}, "body_b64": ""})
        );
    }

    #[test]
    fn no_follow_redirect_client_used_live() {
        // The belt layer, ported behaviorally (the legacy runtime asserted the LIVE
        // installed urllib opener object, not source text — a source grep
        // stays green with the install call moved into dead code). Here a
        // REAL loopback server answers a framed 301; the LIVE
        // ReqwestUpstream must surface it as status 301 WITHOUT following
        // (a follow would produce a second connection — counted).
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_srv = hits.clone();
        let srv = std::thread::spawn(move || {
            // Serve at most 2 connections so a buggy follow is observable.
            for _ in 0..2 {
                let Ok((mut sock, _)) = listener.accept() else {
                    return;
                };
                hits_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf);
                let _ = sock.write_all(
                    b"HTTP/1.1 301 Moved Permanently\r\nLocation: /index.html\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });
        let mut up = ReqwestUpstream::new().unwrap();
        let resp = up
            .fetch(&RelayRequest {
                method: "GET".to_string(),
                url: format!("http://{addr}/settings"),
                headers: vec![],
                timeout_secs: TIMEOUT_SECS,
            })
            .unwrap();
        assert_eq!(resp.status, 301, "3xx must surface un-followed");
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "redirect was FOLLOWED — the no-follow policy is inert"
        );
        drop(resp);
        drop(up);
        // Unblock the server thread's second accept.
        let _ = std::net::TcpStream::connect(addr);
        let _ = srv.join();
    }

    #[test]
    fn disproven_r2_close_claim_removed() {
        // Source ratchet: the factually-wrong r2 claim (that QuestDB
        // "closes the socket <AFTER> the body") can never return — the
        // 2026-07-06 raw-socket probe disproved it verbatim. The needle is
        // assembled at runtime so this test's own literal never matches.
        let src = include_str!("qdb_console_proxy.rs");
        let needle = format!("closes the socket {} the body", "AFTER");
        assert!(!src.contains(&needle));
    }

    #[test]
    fn size_cap_returns_too_large() {
        let chunk = vec![b'x'; READ_CHUNK];
        let n = MAX_BODY_BYTES / chunk.len() + 2;
        let mut up = FakeUpstream::new(vec![FakeReply::Response {
            status: 200,
            headers: vec![("content-type", "text/html")],
            body: Box::new(ChunkBody {
                chunks: vec![chunk; n],
            }),
        }]);
        let r = handle_core(
            &json!({"method": "GET", "path": "/index.html"}),
            FAKE_BASE,
            &mut up,
        );
        assert_eq!(r, json!({"err": "too_large"}));
    }

    #[test]
    fn urlerror_refused_maps_to_box_unreachable() {
        // A genuine connection refusal / reset stays the offline-503 path.
        let mut up = FakeUpstream::new(vec![FakeReply::Fetch(FetchError::Unreachable)]);
        let r = handle_core(&json!({"method": "GET", "path": "/"}), FAKE_BASE, &mut up);
        assert_eq!(r, json!({"err": "box_unreachable"}));
    }

    #[test]
    fn socket_timeout_maps_to_upstream_timeout() {
        // B4 r2 diagnostic honesty: a timeout on an OPEN connection is a
        // REACHABLE-but-slow box, NOT an offline one — distinct code
        // so the front returns 504, never a false 503 "offline".
        let mut up = FakeUpstream::new(vec![FakeReply::Fetch(FetchError::Timeout)]);
        let r = handle_core(&json!({"method": "GET", "path": "/"}), FAKE_BASE, &mut up);
        assert_eq!(r, json!({"err": "upstream_timeout"}));
    }

    #[test]
    fn urlerror_wrapping_timeout_maps_to_upstream_timeout() {
        // legacy: urllib wrapped a socket timeout inside URLError — still
        // an upstream timeout. Rust equivalent: reqwest wraps the per-recv
        // io timeout inside its transport error; the LIVE classifier must
        // yield FetchError::Timeout (which handle_core maps to
        // upstream_timeout — pinned by socket_timeout_maps_to_upstream_
        // timeout above). Proven against a REAL loopback socket that
        // accepts and then stays silent past the read timeout.
        use std::io::Read as _;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = std::thread::spawn(move || {
            if let Ok((mut sock, _)) = listener.accept() {
                // Read the request, answer NOTHING, hold the socket open
                // past the client's read timeout.
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf);
                std::thread::sleep(std::time::Duration::from_millis(1500));
            }
        });
        let mut up = ReqwestUpstream::with_timeouts(
            std::time::Duration::from_secs(5),
            std::time::Duration::from_millis(200),
        )
        .unwrap();
        let out = up.fetch(&RelayRequest {
            method: "GET".to_string(),
            url: format!("http://{addr}/"),
            headers: vec![],
            timeout_secs: TIMEOUT_SECS,
        });
        match out {
            Err(FetchError::Timeout) => {}
            Err(FetchError::Unreachable) => panic!("wrapped timeout misclassified as unreachable"),
            Ok(_) => panic!("silent server produced a response"),
        }
        let _ = srv.join();
    }

    /// Regression (2026-12-24): a stopped box drops the connection attempt, so
    /// the page waited 12 s and then read "slow to respond". It is offline.
    /// A full accept queue drops the attempt the same way on loopback.
    #[test]
    fn test_regression_connect_timeout_is_an_offline_box_not_a_slow_one() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let mut held = Vec::new();
        while let Ok(sock) =
            std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_millis(200))
        {
            held.push(sock);
            assert!(held.len() < 1_000, "the accept queue never filled");
        }
        let mut up = ReqwestUpstream::with_timeouts(
            std::time::Duration::from_millis(200),
            std::time::Duration::from_secs(5),
        )
        .unwrap();
        let out = up.fetch(&RelayRequest {
            method: "GET".to_string(),
            url: format!("http://{addr}/"),
            headers: vec![],
            timeout_secs: TIMEOUT_SECS,
        });
        assert!(
            matches!(out, Err(FetchError::Unreachable)),
            "a connection that never opened must read as an unreachable box"
        );
        drop(held);
    }

    /// The offline answer comes from the short connect bound, never from the
    /// read budget a slow query is allowed.
    #[test]
    fn test_live_client_bounds_the_connect_below_the_read_budget() {
        const { assert!(CONNECT_TIMEOUT_SECS >= 2 && CONNECT_TIMEOUT_SECS * 2 <= TIMEOUT_SECS) };
        let src = include_str!("qdb_console_proxy.rs");
        let new_fn = src
            .split_once("pub fn new() -> Result<Self, reqwest::Error> {")
            .and_then(|(_, rest)| rest.split_once("pub fn with_timeouts("))
            .map(|(body, _)| body)
            .expect("the live constructor");
        assert!(new_fn.contains("from_secs(CONNECT_TIMEOUT_SECS)"));
    }

    #[test]
    fn unframed_non_3xx_body_timeout_maps_to_upstream_timeout() {
        // Fixer round 2 (2026-07-06): a per-recv timeout raised while
        // READING an unframed NON-3xx error body must map to the honest
        // upstream_timeout -> front 504 (in the legacy runtime it originally ESCAPED
        // lambda_handler as a FunctionError -> dishonest offline-503).
        // /settings is NOT rewritten, so this exercises the non-3xx body
        // read (the 3xx arm never reads — see the bomb-body test above).
        let mut up = FakeUpstream::new(vec![FakeReply::Response {
            status: 500,
            headers: vec![],
            body: Box::new(FailBody {
                err: BodyReadError::Timeout,
            }),
        }]);
        let r = handle_core(
            &json!({"method": "GET", "path": "/settings"}),
            FAKE_BASE,
            &mut up,
        );
        assert_eq!(r, json!({"err": "upstream_timeout"}));
    }

    #[test]
    fn non_timeout_error_body_read_failure_maps_to_box_unreachable() {
        // Fixer round 3 (2026-07-06): a NON-timeout failure of the same
        // non-3xx error-body read — the legacy escape class was
        // ConnectionResetError (peer RST mid error body, e.g. the QuestDB
        // container restart on every box deploy), http.client
        // IncompleteRead, ConnectionAbortedError — must map to the typed
        // box_unreachable (a reset/aborted peer IS unreachable-class). The
        // three legacy exception types collapse into BodyReadError::Other
        // at the seam by design.
        let mut up = FakeUpstream::new(vec![FakeReply::Response {
            status: 500,
            headers: vec![],
            body: Box::new(FailBody {
                err: BodyReadError::Other,
            }),
        }]);
        let r = handle_core(
            &json!({"method": "GET", "path": "/settings"}),
            FAKE_BASE,
            &mut up,
        );
        assert_eq!(r, json!({"err": "box_unreachable"}));
    }

    #[test]
    fn http_error_is_relayed_not_swallowed() {
        // QuestDB's own 400 (bad column etc.) must reach the console UI.
        let mut up = FakeUpstream::new(vec![ok_resp(
            vec![br#"{"error":"bad column"}"#],
            400,
            vec![("content-type", "application/json")],
        )]);
        let r = handle_core(
            &event("GET", "/exec", "query=select+bad+from+t"),
            FAKE_BASE,
            &mut up,
        );
        assert_eq!(r["status"], 400);
        assert_eq!(b64d(&r), br#"{"error":"bad column"}"#);
    }

    #[test]
    fn empty_qdb_base_is_box_unreachable() {
        let mut up = FakeUpstream::never_called();
        let r = handle_core(&json!({"method": "GET", "path": "/"}), "", &mut up);
        assert_eq!(r, json!({"err": "box_unreachable"}));
        assert!(up.calls.borrow().is_empty());
    }

    // ------------------------------------------------------------ Hygiene

    /// Everything above the first column-0 `#[cfg(test)]` line — the house
    /// production-region split (the legacy hygiene tests scanned handler.py
    /// while the fixtures lived in test_handler.py; in Rust both share this
    /// file, so the scan excises the test module).
    fn production_region() -> &'static str {
        let src = include_str!("qdb_console_proxy.rs");
        let marker = concat!("#[cfg(", "test)]");
        src.split(marker).next().unwrap_or(src)
    }

    #[test]
    fn no_aws_sdk_import() {
        // The VPC hop is secret-free and SDK-free by contract (it has no
        // AWS-API network path anyway — no NAT, no VPC endpoints). Legacy
        // asserted no `boto3`; the Rust equivalent is no aws_sdk_* /
        // aws_config use in the production region. Needles are assembled at
        // runtime so these literals never self-match.
        let prod = production_region();
        assert!(!prod.contains(&format!("aws_{}", "sdk_")));
        assert!(!prod.contains(&format!("aws_{}", "config")));
        assert!(!prod.contains(&format!("local{}", "host")));
        assert!(!prod.contains(&format!("127.0.{}", "0.1")));
    }

    #[test]
    fn no_hardcoded_private_ip() {
        // IP comes ONLY from the TF-injected env (the fakes' 10.42.1.99
        // lives in the test region, which is excised from the scan).
        let prod = production_region();
        assert!(!prod.contains(&format!("10.{}", "42.")));
    }

    #[test]
    fn build_marker_present() {
        assert!(QDB_CONSOLE_BUILD.starts_with("b4-qdb-console-"));
        // The legacy runtime also asserted the front handler carries the same marker;
        // the front-side cross-pin lands with the qdb_console_front module
        // (its `build_marker_present` asserts equality against this const).
    }

    #[test]
    fn gate_rejects_duplicate_query_hpp_and_identifier_prefix_bypass() {
        assert_eq!(
            gate("GET", "/exec", "query=SELECT+1&query=DROP+TABLE+ticks"),
            Some("denied_sql"),
            "duplicate query= params must be rejected (HTTP Parameter Pollution)"
        );
        assert!(
            !is_safe_sql("select_foo 1"),
            "select_foo must not match first keyword select"
        );
        assert!(
            !is_safe_sql("select1 1"),
            "select1 must not match first keyword select"
        );
    }

    #[test]
    fn raw_query_control_bytes_and_fragment_rejected_before_gate() {
        let mut up = FakeUpstream::never_called();
        for bad_q in [
            "query=SE\tLECT+1",
            "query=SELECT+1\r\n&query=DROP+TABLE+t",
            "query=SELECT+1\n",
            "query=SELECT+1#fragment",
            "query=SELECT+\x001",
            "query=SELECT+\x7f1",
        ] {
            let r = handle_core(&event("GET", "/exec", bad_q), FAKE_BASE, &mut up);
            assert_eq!(
                r,
                json!({"err": "bad_path"}),
                "rawQuery {bad_q:?} must be rejected before gate()"
            );
        }
        assert!(up.calls.borrow().is_empty());
    }

    #[test]
    fn test_read_capped_empty_exact_overflow_multichunk_and_errors() {
        struct MockBody {
            steps: std::collections::VecDeque<Result<Vec<u8>, BodyReadError>>,
            observed_max_lens: Vec<usize>,
        }
        impl BodyRead for MockBody {
            fn read_chunk(&mut self, max_len: usize) -> Result<Vec<u8>, BodyReadError> {
                self.observed_max_lens.push(max_len);
                self.steps.pop_front().unwrap_or(Ok(Vec::new()))
            }
        }

        // 1) Empty stream returns empty vec with over=false.
        let mut empty = MockBody {
            steps: std::collections::VecDeque::from([Ok(Vec::new())]),
            observed_max_lens: Vec::new(),
        };
        let (buf, over) = read_capped(&mut empty).unwrap();
        assert!(buf.is_empty());
        assert!(!over);
        assert_eq!(empty.observed_max_lens, vec![READ_CHUNK]);

        // 2) Multi-chunk stream under cap concatenates all chunks cleanly.
        let mut multi = MockBody {
            steps: std::collections::VecDeque::from([
                Ok(b"hello ".to_vec()),
                Ok(b"world".to_vec()),
                Ok(b"!".to_vec()),
                Ok(Vec::new()),
            ]),
            observed_max_lens: Vec::new(),
        };
        let (buf, over) = read_capped(&mut multi).unwrap();
        assert_eq!(buf, b"hello world!");
        assert!(!over);
        assert_eq!(multi.observed_max_lens, vec![READ_CHUNK; 4]);

        // 3) Exact MAX_BODY_BYTES across multiple chunks returns over=false.
        let full_chunks = MAX_BODY_BYTES / READ_CHUNK;
        let rem = MAX_BODY_BYTES % READ_CHUNK;
        let mut exact_steps = std::collections::VecDeque::new();
        for _ in 0..full_chunks {
            exact_steps.push_back(Ok(vec![b'a'; READ_CHUNK]));
        }
        if rem > 0 {
            exact_steps.push_back(Ok(vec![b'b'; rem]));
        }
        exact_steps.push_back(Ok(Vec::new()));
        let mut exact = MockBody {
            steps: exact_steps,
            observed_max_lens: Vec::new(),
        };
        let (buf, over) = read_capped(&mut exact).unwrap();
        assert_eq!(buf.len(), MAX_BODY_BYTES);
        assert!(!over);

        // 4) Exact cap + 1 byte in a subsequent chunk truncates at cap, sets over=true,
        // and stops reading before pulling trailing chunks.
        let mut over_steps = std::collections::VecDeque::new();
        for _ in 0..full_chunks {
            over_steps.push_back(Ok(vec![b'x'; READ_CHUNK]));
        }
        if rem > 0 {
            over_steps.push_back(Ok(vec![b'y'; rem]));
        }
        over_steps.push_back(Ok(vec![b'z']));
        over_steps.push_back(Err(BodyReadError::Other)); // must NOT be polled
        let mut cap_plus_one = MockBody {
            steps: over_steps,
            observed_max_lens: Vec::new(),
        };
        let (buf, over) = read_capped(&mut cap_plus_one).unwrap();
        assert_eq!(buf.len(), MAX_BODY_BYTES);
        assert!(over);
        assert_eq!(
            cap_plus_one.steps.len(),
            1,
            "read_capped must stop pulling chunks once cap is exceeded"
        );

        // 5) Mid-chunk overflow slices to exact remaining room.
        let mut mid = MockBody {
            steps: std::collections::VecDeque::from([
                Ok(vec![b'm'; MAX_BODY_BYTES - 3]),
                Ok(b"ABCDEF".to_vec()),
            ]),
            observed_max_lens: Vec::new(),
        };
        let (buf, over) = read_capped(&mut mid).unwrap();
        assert_eq!(buf.len(), MAX_BODY_BYTES);
        assert!(over);
        assert_eq!(&buf[MAX_BODY_BYTES - 3..], b"ABC");

        // 6) Transport errors propagate directly.
        for err in [BodyReadError::Timeout, BodyReadError::Other] {
            let mut failing = MockBody {
                steps: std::collections::VecDeque::from([Ok(b"partial".to_vec()), Err(err)]),
                observed_max_lens: Vec::new(),
            };
            assert_eq!(read_capped(&mut failing), Err(err));
        }
    }

    #[test]
    fn test_is_word_char_matches_alnum_and_underscore_only() {
        assert!(is_word_char('a'));
        assert!(is_word_char('9'));
        assert!(is_word_char('_'));
        assert!(!is_word_char('-'));
        assert!(!is_word_char(' '));
        assert!(!is_word_char(';'));
    }

    #[test]
    fn test_is_safe_sql_allows_readonly_and_blocks_dml_ddl() {
        assert!(is_safe_sql("SELECT count() FROM ticks"));
        assert!(is_safe_sql("SHOW TABLES;"));
        assert!(!is_safe_sql("DROP TABLE ticks"));
        assert!(!is_safe_sql("SELECT 1; SELECT 2"));
        assert!(!is_safe_sql("SELECT /* comment */ 1"));
    }

    #[test]
    fn test_as_str_returns_path_kind_labels() {
        assert_eq!(PathKind::Deny.as_str(), "deny");
        assert_eq!(PathKind::Method.as_str(), "method");
        assert_eq!(PathKind::Sql.as_str(), "sql");
        assert_eq!(PathKind::Static.as_str(), "static");
    }

    #[test]
    fn test_classify_path_distinguishes_sql_static_method_and_deny() {
        assert_eq!(classify_path("GET", "/exec"), PathKind::Sql);
        assert_eq!(classify_path("GET", "/index.html"), PathKind::Static);
        assert_eq!(classify_path("POST", "/exec"), PathKind::Method);
        assert_eq!(classify_path("GET", "/imp"), PathKind::Deny);
    }

    #[test]
    fn test_query_param_decodes_and_skips_blank_values() {
        assert_eq!(
            query_param("query=&query=SELECT+1%2B1&limit=10", "query"),
            "SELECT 1+1"
        );
        assert_eq!(query_param("limit=10", "query"), "");
    }

    #[test]
    fn test_handle_core_relays_safe_sql_and_denies_write_sql() {
        let mut deny_up = FakeUpstream::never_called();
        let denied = handle_core(
            &json!({"method": "GET", "path": "/exec", "rawQuery": "query=DROP+TABLE+ticks"}),
            "http://127.0.0.1:9000",
            &mut deny_up,
        );
        assert_eq!(denied, json!({"err": "denied_sql"}));

        let mut ok_up = FakeUpstream::new(vec![ok_resp(
            vec![b"{\"count\":1}"],
            200,
            vec![("content-type", "application/json")],
        )]);
        let allowed = handle_core(
            &json!({"method": "GET", "path": "/exec", "rawQuery": "query=SELECT+1"}),
            "http://127.0.0.1:9000",
            &mut ok_up,
        );
        assert_eq!(allowed["status"], json!(200));
        assert_eq!(ok_up.calls.borrow().len(), 1);
    }

    #[test]
    fn test_with_timeouts_constructs_reqwest_upstream() {
        let up = ReqwestUpstream::with_timeouts(
            std::time::Duration::from_millis(50),
            std::time::Duration::from_millis(100),
        );
        assert!(up.is_ok());
    }

    #[test]
    fn test_w32_a5_02_bare_allowed_funcs_allow_valid_calls_and_reject_compound_bypasses() {
        // Legitimate QuestDB console SPA bare introspection calls (with/without trailing LIMIT or ';').
        for ok in [
            "tables()",
            "TABLES()",
            "  tables()  ",
            "tables();",
            "wal_tables()",
            "table_partitions('ticks')",
            "columns('ticks')",
            "table_columns('ticks')",
            "table_columns('a''b')",
            "table_columns('a)b')",
            "tables() LIMIT 1000",
            "tables() limit 0, 1000",
            "tables() limit -10",
            "table_partitions('ticks') LIMIT 500;",
            "SELECT * FROM tables() UNION ALL SELECT * FROM ticks",
        ] {
            assert!(is_safe_sql(ok), "expected safe SQL for {ok:?}");
        }

        // Bypass attacks attempting to smuggle unbounded table scans behind bare SQL_ALLOWED_FUNCS.
        for bad in [
            "tables() UNION ALL SELECT * FROM ticks",
            "tables() UNION SELECT * FROM ticks",
            "tables() UNION ALL SELECT * FROM ticks LIMIT 10",
            "wal_tables() JOIN ticks ON true",
            "table_partitions('ticks') CROSS JOIN ticks",
            "tables(), ticks",
            "tables() EXCEPT SELECT * FROM ticks",
            "tables() INTERSECT SELECT * FROM ticks",
            "tables() WHERE 1=1",
            "tables() LIMIT 10 UNION ALL SELECT * FROM ticks",
            "tables() LIMIT",
            "tables() LIMIT 10,",
            "columns((SELECT * FROM ticks))",
            "columns('unclosed)",
            "tables() extra_garbage",
        ] {
            assert!(!is_safe_sql(bad), "bypass must be rejected: {bad:?}");
            let mut up = FakeUpstream::never_called();
            let raw_q = form_urlencoded::Serializer::new(String::new())
                .append_pair("query", bad)
                .finish();
            let resp = handle_core(&event("GET", "/exec", &raw_q), FAKE_BASE, &mut up);
            assert_eq!(
                resp,
                json!({"err": "denied_sql"}),
                "VPC proxy must reject {bad:?}"
            );
            assert!(up.calls.borrow().is_empty());
        }
    }

    #[test]
    fn test_leading_func_name_boundary_and_whitespace_cases() {
        assert_eq!(leading_func_name("tables()"), Some("tables"));
        assert_eq!(
            leading_func_name("  \t\ntable_partitions ( 'ticks' )"),
            Some("table_partitions")
        );
        assert_eq!(leading_func_name("columns('ticks')"), Some("columns"));
        assert_eq!(leading_func_name(""), None);
        assert_eq!(leading_func_name("   "), None);
        assert_eq!(leading_func_name("()"), None);
        assert_eq!(leading_func_name("tables"), None);
        assert_eq!(leading_func_name("TABLES()"), None);
        assert_eq!(leading_func_name("123func()"), None);
        assert_eq!(leading_func_name("select * from ticks"), None);
    }

    #[test]
    fn test_wave42_sql_gate_blocks_percent_0b_control_chars_nbsp_files_and_tagged_dollar() {
        for bad in [
            "SELECT * FROM files\x0b('/')",
            "SELECT * FROM files\u{00a0}('/')",
            "SELECT * FROM files\u{2003}('/')",
            "SELECT\x0b1",
            "\x0bSELECT 1",
            "SELECT 1\x0c",
            "SELECT 1\x00",
            "SELECT $a$'$a$, flush_query_cache(), $a$'$a$",
            "SELECT $tag$'drop'$tag$",
            "SELECT $1",
        ] {
            assert!(!is_safe_sql(bad), "qdb proxy must block: {bad:?}");
        }
        assert!(is_safe_sql("SELECT\t'$100'\nFROM ticks"));

        // Post-decode `%0b` in rawQuery (which passes ASCII raw_query check) must be
        // rejected fail-closed by `gate()` / `is_safe_sql()` inside `handle_core`.
        for raw_q in [
            "query=SELECT+*+FROM+files%0b(%27/%27)",
            "query=SELECT%0b1",
            "query=SELECT+%24a%24%27%24a%24%2C+flush_query_cache()%2C+%24a%24%27%24a%24",
            "query=SELECT+*+FROM+files%C2%A0(%27/%27)",
        ] {
            let mut up = FakeUpstream::never_called();
            let resp = handle_core(&event("GET", "/exec", raw_q), FAKE_BASE, &mut up);
            assert_eq!(
                resp,
                json!({"err": "denied_sql"}),
                "handle_core must reject encoded payload {raw_q:?}"
            );
            assert!(up.calls.borrow().is_empty());
        }
    }

    #[test]
    fn test_wave45_lambda_market_hours_gate_muhurat_single_sos_and_qdb_headers() {
        // 1. market_hours_gate: 3s SetAlarmState timeout and single enable_alarm_actions site.
        assert_eq!(crate::market_hours_gate::SET_ALARM_STATE_TIMEOUT_SECS, 3);
        let mhg_src = include_str!("market_hours_gate.rs");
        assert_eq!(
            mhg_src.matches(".enable_alarm_actions()").count(),
            1,
            "market_hours_gate.rs must keep exactly one .enable_alarm_actions() call site"
        );
        assert!(
            mhg_src.contains("SET_ALARM_STATE_TIMEOUT_SECS")
                && mhg_src.contains("tokio::time::timeout("),
            "market_hours_gate.rs must bound set_alarm_state calls with a 3s timeout"
        );

        // 2. start_watchdog: 14-minute single-slot Muhurat SOS window (< 15m cron cadence).
        assert_eq!(
            crate::start_watchdog::MUHURAT_FIRST_FAILURE_PAGE_WINDOW_MINUTES,
            14,
            "Muhurat SOS window must be strictly under the 15-minute cron slot"
        );

        // 3. owner_stop::daily_start_is_off_with_config reuses caller SdkConfig cleanly.
        {
            let _lock = crate::test_support::env_lock();
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("test runtime");
            rt.block_on(async {
                let (endpoint, requests) = crate::test_support::start_loopback_aws(|_| {
                    crate::test_support::LoopbackResponse::json(
                        200,
                        r#"{"Name":"tv-daily-start","State":"DISABLED"}"#,
                    )
                })
                .await;
                let config = crate::test_support::loopback_sdk_config(&endpoint).await;
                let _rule = crate::test_support::EnvVarGuard::set(
                    crate::owner_stop::DAILY_START_RULE_ENV,
                    Some("tv-daily-start"),
                );
                assert!(crate::owner_stop::daily_start_is_off_with_config(&config).await);
                assert_eq!(
                    crate::test_support::operations(&requests),
                    vec!["AWSEvents.DescribeRule"]
                );
            });
        }

        // 4. qdb_console_proxy & front header hygiene: strip hop-by-hop, auth/cookie, and CRLF.
        for forbidden in [
            "Connection",
            "Keep-Alive",
            "Proxy-Authorization",
            "Transfer-Encoding",
            "Upgrade",
            "Authorization",
            "Cookie",
            "Set-Cookie",
            "X-Control-Key",
            "X-Api-Key",
        ] {
            assert!(
                is_forbidden_relay_header(forbidden),
                "{forbidden} must be classified as forbidden"
            );
        }
        assert!(!is_safe_header_value("text/html\r\nSet-Cookie: evil=1"));
        assert!(!is_safe_header_value("text/plain\nX-Injected: 1"));
        assert!(!is_safe_header_value("bad\0nul"));
        assert!(is_safe_header_value("application/json; charset=utf-8"));
        assert!(is_safe_relative_location("/index.html?v=1"));
        assert!(!is_safe_relative_location("https://evil.example/"));
        assert!(!is_safe_relative_location("//evil.example/"));

        let mut up = FakeUpstream::new(vec![ok_resp(
            vec![b"{\"dataset\":[]}"],
            200,
            vec![
                ("content-type", "application/json\r\nSet-Cookie: leaked=1"),
                ("cache-control", "public"),
                ("set-cookie", "session=hijack"),
                ("authorization", "Bearer leak"),
                ("location", "https://evil.example/phish"),
            ],
        )]);
        let ev = json!({
            "method": "GET",
            "path": "/exec",
            "rawQuery": "query=SELECT+*+FROM+ticks+LIMIT+999999&limit=500000&extra=dropme",
            "headers": {
                "Accept": "application/json",
                "Content-Type": "text/plain\r\nX-Evil: 1",
                "Authorization": "Bearer secret_front_tok",
                "Proxy-Authorization": "Basic c2VjcmV0",
                "Cookie": "qdb_sess=secret",
                "Transfer-Encoding": "chunked",
                "X-Control-Key": "secret_key",
            }
        });
        let resp = handle_core(&ev, FAKE_BASE, &mut up);
        assert_eq!(resp["status"], 200);
        // Response header hygiene: CRLF content-type, set-cookie, authorization, and absolute location stripped.
        assert!(resp["headers"].get("content-type").is_none());
        assert!(resp["headers"].get("set-cookie").is_none());
        assert!(resp["headers"].get("authorization").is_none());
        assert!(resp["headers"].get("location").is_none());
        assert_eq!(resp["headers"]["cache-control"], "public");

        // Request header hygiene + proxy SQL row-cap parity with front.
        let calls = up.calls.borrow();
        let req = &calls[0];
        assert_eq!(req.header("accept"), Some("application/json"));
        assert_eq!(
            req.header("content-type"),
            None,
            "CRLF-tainted content-type must be dropped"
        );
        assert_eq!(req.header("authorization"), None);
        assert_eq!(req.header("proxy-authorization"), None);
        assert_eq!(req.header("cookie"), None);
        assert_eq!(req.header("transfer-encoding"), None);
        assert_eq!(req.header("x-control-key"), None);
        assert!(
            req.url.contains("LIMIT+1000") && req.url.contains("limit=1000"),
            "proxy must enforce front-parity 1000-row SQL cap and limit clamp: {}",
            req.url
        );
        assert!(
            !req.url.contains("999999")
                && !req.url.contains("500000")
                && !req.url.contains("extra="),
            "uncapped limits and unwhitelisted params must not reach QuestDB: {}",
            req.url
        );

        // Omitted limit param on /exp gets default SQL_MAX_ROWS cap.
        let capped_exp = enforce_sql_row_cap("/exp", "query=SELECT+*+FROM+ticks");
        assert!(capped_exp.contains("LIMIT+1000"), "{capped_exp}");
        assert!(capped_exp.contains("limit=1000"), "{capped_exp}");

        // 5. clients::aws_error_text and waste_check::sdk_err scrub secrets while keeping AWS codes.
        let leaked = std::io::Error::other(
            "UnauthorizedOperation Authorization: Bearer tok_999 Proxy-Authorization: Basic abc123 https://api.telegram.org/bot123456:SECRET_BOT/sendMessage AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20261227/ap-south-1/ec2/aws4_request, SignedHeaders=host, Signature=deadbeef0123", // secret-scan-ignore: synthetic Wave 45 test fixture
        );
        let scrubbed_clients = crate::clients::aws_error_text(&leaked);
        let scrubbed_sdk = crate::waste_check::sdk_err(&leaked);
        for text in [&scrubbed_clients, &scrubbed_sdk] {
            assert!(text.contains("UnauthorizedOperation"), "{text}");
            assert!(!text.contains("tok_999"), "{text}");
            assert!(!text.contains("abc123"), "{text}");
            assert!(!text.contains("SECRET_BOT"), "{text}");
            assert!(!text.contains("AKIAIOSFODNN7EXAMPLE"), "{text}"); // secret-scan-ignore: synthetic Wave 45 test fixture
            assert!(!text.contains("deadbeef0123"), "{text}");
        }
    }

    #[test]
    fn test_is_forbidden_relay_header_wave45() {
        for forbidden in [
            "Connection",
            "Transfer-Encoding",
            "Authorization",
            "Proxy-Authorization",
            "Cookie",
            "Set-Cookie",
            "X-Control-Key",
            "X-Amz-Security-Token",
        ] {
            assert!(is_forbidden_relay_header(forbidden), "{forbidden}");
        }
        for allowed in ["accept", "content-type", "cache-control", "location"] {
            assert!(!is_forbidden_relay_header(allowed), "{allowed}");
        }
    }

    #[test]
    fn test_is_safe_header_value_wave45() {
        assert!(is_safe_header_value("application/json; charset=utf-8"));
        assert!(is_safe_header_value("a\tb"));
        assert!(!is_safe_header_value(""));
        assert!(!is_safe_header_value("text/html\r\nSet-Cookie: a=1"));
        assert!(!is_safe_header_value("text/plain\nX-Evil: 1"));
        assert!(!is_safe_header_value("bad\0nul"));
        assert!(!is_safe_header_value(
            &"a".repeat(MAX_RELAY_HEADER_VALUE_BYTES + 1)
        ));
    }

    #[test]
    fn test_is_safe_relative_location_wave45() {
        assert!(is_safe_relative_location("/index.html?v=1"));
        assert!(!is_safe_relative_location(""));
        assert!(!is_safe_relative_location("https://evil.example/"));
        assert!(!is_safe_relative_location("//evil.example/"));
        assert!(!is_safe_relative_location("/\\evil.example"));
        assert!(!is_safe_relative_location("/ok\r\nSet-Cookie: a=1"));
    }

    #[test]
    fn test_enforce_sql_row_cap_wave45() {
        let capped = enforce_sql_row_cap(
            "/exec",
            "query=SELECT+*+FROM+ticks+LIMIT+999999&limit=500000&extra=dropme",
        );
        assert!(capped.contains("LIMIT+1000"), "{capped}");
        assert!(capped.contains("limit=1000"), "{capped}");
        assert!(!capped.contains("999999"), "{capped}");
        assert!(!capped.contains("extra="), "{capped}");

        let defaulted = enforce_sql_row_cap("/exp", "query=SELECT+1");
        assert!(defaulted.contains("LIMIT+1000"), "{defaulted}");
        assert!(defaulted.contains("limit=1000"), "{defaulted}");
    }
}
