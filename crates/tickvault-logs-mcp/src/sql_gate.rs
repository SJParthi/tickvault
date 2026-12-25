//! Read-only SQL gate for the `questdb_sql` tool — a MIRROR of the operator
//! console's gate (`crates/aws-lambdas/src/operator_control.rs`).
//!
//! # Why a mirror and not a dependency
//!
//! The console's gate lives in the AWS Lambda crate, which pulls the whole
//! AWS SDK. This server is a small local binary; depending on that crate for
//! ninety lines would put the SDK in its build. So the constants and the
//! three functions below are COPIED, and `tests::gate_source_is_identical_to_the_operator_console`
//! reads the console's source at compile time and fails the build if any
//! copied item differs by a single byte. The two gates cannot drift apart
//! silently: the first edit to either one breaks this crate's tests.
//!
//! # What it guarantees (and what it does not)
//!
//! Until 2026-09-27 the `questdb_sql` tool sent the caller's text to the
//! live database's `/exec` endpoint as-is, so `drop table ticks` or
//! `truncate table ...` would have run. After this gate: exactly ONE
//! statement, no comments, no control chars outside `\t`/`\n`/`\r`, first word
//! `select`/`show`/`explain`/`with`, no `files(...)` table function, and none
//! of 31 mutating/filesystem keywords (`SQL_BANNED`). `SELECT`/`WITH` also get
//! a row cap (`SQL_MAX_ROWS`). Core SQL DML/DDL mutators (`SQL_BANNED[..16]`)
//! are fail-closed even inside single-quoted string literals (defense in depth
//! matching `qdb_console_proxy`), while operational QuestDB keywords
//! (`SQL_BANNED[16..]`, e.g. `'resume'`) and `files(...)` are scanned outside
//! single-quoted string literals (unterminated quotes, backticks, and bare `$`
//! dollar-quotes fail closed).
//!
//! It is a TEXT gate, not a database permission. The stronger control is a
//! read-only database user, which QuestDB's `/exec` endpoint does not offer
//! in the version pinned here; if it ever does, this gate stays as the
//! second layer.

use std::sync::LazyLock;

use regex::Regex;

/// legacy: `_SQL_ALLOWED_PREFIXES` — read-only SQL gate: the first keyword
/// must be one of these.
pub const SQL_ALLOWED_PREFIXES: [&str; 4] = ["select", "show", "explain", "with"];

/// legacy: `_SQL_BANNED` — none of these mutating keywords may appear
/// anywhere (whole-word). The tail 12 are QuestDB-specific mutators
/// (DB-console hardening 2026-07-02) kept banned anywhere as belt-and-braces
/// on top of the single-statement rule.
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

/// legacy: `_SQL_MAX_ROWS = 1000` — server-side row cap for the read-only
/// SQL console (both the Data-tab query box and the DB tab share `sql`).
pub const SQL_MAX_ROWS: i64 = 1000;

// The static gate regexes cannot fail to compile; the `Option` + fail-closed
// arms below exist only to satisfy the no-unwrap/no-expect charter lints.
static SQL_BANNED_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    let alt = SQL_BANNED.join("|");
    Regex::new(&format!(r"\b(?:{alt})\b")).ok()
});
static SQL_LIMIT_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)\blimit\s+(-?\d+)(\s*,\s*-?\d+)?\s*$").ok());

/// First SQL identifier token of an already-lowercased query (letters, digits,
/// underscores) so `select_foo` / `select1` cannot match `select`.
fn first_word(q: &str) -> &str {
    let end = q
        .char_indices()
        .find(|(_, c)| !(c.is_ascii_alphanumeric() || *c == '_'))
        .map_or(q.len(), |(i, _)| i);
    &q[..end]
}

/// legacy: `_is_safe_sql` (handler.py:220-253) — read-only gate (hardened
/// 2026-07-02; Wave-42 single-quote, control-char, dollar-quote & `files(...)`
/// hardening). Rules, all fail-closed:
/// 1. NO CONTROL CHARS outside `\t`, `\n`, `\r`, and SINGLE STATEMENT: one
///    trailing ';' is stripped; ANY remaining ';' rejects (closes the
///    "select 1; <unlisted mutator>" chaining gap).
/// 2. NO SQL COMMENTS ('--' or '/*'): keeps the banned-word scan honest.
/// 3. First WORD must be an allowed read-only keyword (not just a prefix,
///    so "explainx ..." / "selector ..." are rejected).
/// 4. No core SQL mutator (`SQL_BANNED[..16]`) anywhere (even inside quotes),
///    and no operational mutator (`SQL_BANNED[16..]`) or QuestDB `files(...)`
///    filesystem enumeration call outside single-quoted string literals
///    (unclosed `'`/`"` quotes, backticks, or bare `$` dollar-quotes fail
///    closed).
pub fn is_safe_sql(query: &str) -> bool {
    static SQL_CORE_BANNED_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
        let alt = SQL_BANNED[..16].join("|");
        Regex::new(&format!(r"\b(?:{alt})\b")).ok()
    });

    /// Replace single-quoted SQL string literals (handling `''` escapes) with
    /// spaces so data values like `'resume'` do not trip operational keyword
    /// bans, while explicitly lexing double-quoted SQL identifiers (`"..."`,
    /// handling `""` escapes) so a `'` inside `"'"` can NEVER enter
    /// single-quoted string mode and hide real SQL tokens. Emits double-quoted
    /// identifier contents delimited by spaces so `"files"('/')` and
    /// `"flush_query_cache"()` remain visible. Returns `None` (fail closed) on
    /// unterminated `'` / `"` quotes, backticks, or bare `$` dollar-quotes
    /// (`$$` / `$tag$`).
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
                .is_none_or(|c| !(c.is_alphanumeric() || c == '_'));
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

    // Fail closed on any control character outside ordinary SQL whitespace
    // (`\t`, `\n`, `\r`) before `.trim()` could strip leading/trailing `\x0b`.
    if query
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\t' | '\n' | '\r'))
    {
        return false;
    }
    let mut q = query.trim().to_lowercase();
    if q.is_empty() {
        return false;
    }
    // Rule 1 — single statement: strip ONE trailing ';', reject any other.
    if let Some(stripped) = q.strip_suffix(';') {
        q = stripped.trim_end().to_string();
    }
    if q.is_empty() || q.contains(';') {
        return false;
    }
    // Rule 2 — no comments.
    if q.contains("--") || q.contains("/*") {
        return false;
    }
    // Rule 3 — allowed first word.
    if !SQL_ALLOWED_PREFIXES.contains(&first_word(&q)) {
        return false;
    }
    // Rule 4 — balanced quotes + no `files(...)` + no banned keywords.
    // Core SQL DML/DDL mutators (`SQL_BANNED[..16]`) remain fail-closed even
    // inside single-quoted literals (defense in depth matching
    // `qdb_console_proxy`), while operational keywords (`SQL_BANNED[16..]`,
    // e.g. `'resume'`) and `files(...)` are scanned outside single-quoted
    // literals.
    let Some(unquoted) = strip_single_quoted_literals(&q) else {
        return false;
    };
    if calls_files_table_fn(&unquoted) {
        return false;
    }
    match (SQL_CORE_BANNED_RE.as_ref(), SQL_BANNED_RE.as_ref()) {
        (Some(core_re), Some(all_re)) => !core_re.is_match(&q) && !all_re.is_match(&unquoted),
        _ => false,
    }
}

/// legacy: `_cap_sql_rows` (handler.py:256-278) — enforce a server-side row
/// cap on an already-validated read-only query. A trailing `LIMIT n` above
/// the cap, `LIMIT -n` with `n > cap`, or `LIMIT lo, hi` with `hi - lo > cap`
/// is clamped to the cap; a SELECT/WITH query with no trailing LIMIT gets
/// `LIMIT <cap>` appended. SHOW/EXPLAIN are left untouched.
pub fn cap_sql_rows_with(query: &str, cap: i64) -> String {
    let cap = cap.max(1);
    let mut q = query.trim();
    if let Some(stripped) = q.strip_suffix(';') {
        q = stripped.trim_end();
    }
    if let Some(re) = SQL_LIMIT_RE.as_ref()
        && let Some(m) = re.captures(q)
    {
        let start = m.get(0).map_or(q.len(), |g| g.start());
        let lo_str = m.get(1).map_or("", |g| g.as_str());
        let hi_opt = m.get(2).map(|g| {
            g.as_str()
                .trim_start_matches(|c: char| c == ',' || c.is_whitespace())
        });
        if let Some(hi_str) = hi_opt {
            // Range form `LIMIT lo, hi`: only same-sign ranges have a bounded
            // row span (QuestDB treats positive lo + negative hi as [lo, N+hi),
            // which would dump the whole table). Rewrite mixed-sign to `LIMIT cap`.
            let clamped = match (lo_str.parse::<i64>(), hi_str.parse::<i64>()) {
                (Ok(lo), Ok(hi)) if (lo >= 0) == (hi >= 0) && hi.saturating_sub(lo) <= cap => {
                    return q.to_string();
                }
                (Ok(lo), Ok(hi)) if (lo >= 0) == (hi >= 0) => {
                    format!("{}LIMIT {lo}, {}", &q[..start], lo.saturating_add(cap))
                }
                _ => format!("{}LIMIT {cap}", &q[..start]),
            };
            return clamped;
        }
        if lo_str.starts_with('-') {
            // Negative tail form `LIMIT -n`: keep when |n| <= cap, else clamp to -cap.
            let over = lo_str.parse::<i64>().map_or(true, |n| n < -cap);
            if over {
                return format!("{}LIMIT -{cap}", &q[..start]);
            }
            return q.to_string();
        }
        // Positive `LIMIT n`: clamp when n > cap (or overflow).
        let over = lo_str.parse::<i64>().map_or(true, |n| n > cap);
        if over {
            return format!("{}LIMIT {cap}", &q[..start]);
        }
        return q.to_string();
    }
    let lowered = q.to_lowercase();
    if matches!(first_word(&lowered), "select" | "with") {
        return format!("{q} LIMIT {cap}");
    }
    q.to_string()
}

/// legacy default-arg form: `_cap_sql_rows(query)` with `cap=_SQL_MAX_ROWS`.
pub fn cap_sql_rows(query: &str) -> String {
    cap_sql_rows_with(query, SQL_MAX_ROWS)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The operator console's source, read at COMPILE time. A move or rename
    /// of that file is a build error here, never a silently skipped check.
    const CONSOLE_SOURCE: &str = include_str!("../../aws-lambdas/src/operator_control.rs");
    const OWN_SOURCE: &str = include_str!("sql_gate.rs");

    /// One top-level item's source text: from the line starting with
    /// `marker` to the item's end — the marker line itself when it ends in
    /// `;`, else the next line that starts in column 0 (the closing `}` /
    /// `];` / `});` of a top-level item).
    fn item_text<'a>(source: &'a str, marker: &str) -> Vec<&'a str> {
        let lines: Vec<&str> = source.lines().collect();
        let start = lines
            .iter()
            .position(|l| l.starts_with(marker))
            .unwrap_or_else(|| panic!("marker not found: {marker}"));
        let mut out = vec![lines[start]];
        if lines[start].trim_end().ends_with(';') {
            return out;
        }
        for l in &lines[start + 1..] {
            out.push(l);
            if !l.is_empty() && !l.starts_with(' ') {
                break;
            }
        }
        out
    }

    const MIRRORED_ITEMS: [&str; 9] = [
        "pub const SQL_ALLOWED_PREFIXES",
        "pub const SQL_BANNED",
        "pub const SQL_MAX_ROWS",
        "static SQL_BANNED_RE",
        "static SQL_LIMIT_RE",
        "fn first_word",
        "pub fn is_safe_sql",
        "pub fn cap_sql_rows_with",
        "pub fn cap_sql_rows(",
    ];

    #[test]
    fn gate_source_is_identical_to_the_operator_console() {
        for marker in MIRRORED_ITEMS {
            let theirs = item_text(CONSOLE_SOURCE, marker);
            let ours = item_text(OWN_SOURCE, marker);
            // Anti-vacuity: every mirrored item is at least one full line,
            // and every multi-line item spans more than its opening line.
            assert!(!theirs.is_empty() && !theirs[0].is_empty(), "{marker}");
            assert_eq!(
                ours, theirs,
                "`{marker}` differs from the operator console's copy — edit both in the same change"
            );
        }
    }

    #[test]
    fn item_text_bites_on_a_one_byte_change() {
        let a = "pub fn f() {\n    1\n}\n";
        let b = "pub fn f() {\n    2\n}\n";
        assert_ne!(item_text(a, "pub fn f"), item_text(b, "pub fn f"));
        assert_eq!(item_text(a, "pub fn f").len(), 3);
    }

    #[test]
    fn test_sql_gate_is_safe_sql_refuses_destructive_statements() {
        for q in [
            "drop table ticks",
            "truncate table ticks",
            "DELETE FROM ticks",
            "alter table ticks drop partition list '2026-09-27'",
            "insert into ticks values (1)",
            "update ticks set ltp = 0",
            "create table x (a int)",
            "select 1; drop table ticks",
            "select 1 -- ; drop",
            "select /* */ 1",
            "vacuum table ticks",
            "copy ticks to '/tmp/x'",
            "with x as (select 1) insert into y select * from x",
            "",
            "   ",
        ] {
            assert!(!is_safe_sql(q), "must refuse: {q:?}");
        }
    }

    #[test]
    fn test_sql_gate_cap_sql_rows_read_only_statements_pass_and_get_a_row_cap() {
        for q in [
            "select count() from ticks",
            "select kind, count() from cas_snapshots where ts in today() group by kind",
            "select trading_date_ist, verdict, db_cas_rows from cas_session_audit order by ts desc limit 10",
            "SHOW TABLES",
            "explain select * from ticks",
            "with x as (select 1) select * from x",
            "select * from ticks;",
        ] {
            assert!(is_safe_sql(q), "must pass: {q:?}");
        }
        assert_eq!(
            cap_sql_rows("select * from ticks"),
            "select * from ticks LIMIT 1000"
        );
        assert_eq!(
            cap_sql_rows("select * from ticks limit 50000"),
            "select * from ticks LIMIT 1000"
        );
        assert_eq!(cap_sql_rows("show tables"), "show tables");
    }

    #[test]
    fn test_sql_gate_cap_sql_rows_with_clamps_to_the_given_cap() {
        assert_eq!(cap_sql_rows_with("select 1", 5), "select 1 LIMIT 5");
        assert_eq!(cap_sql_rows_with("select 1 limit 9", 5), "select 1 LIMIT 5");
        assert_eq!(cap_sql_rows_with("select 1 limit 3", 5), "select 1 limit 3");
    }

    #[test]
    fn test_sql_gate_cap_negative_range_overflow_and_identifier_boundaries() {
        // Identifier boundary: underscores and digits belong to the first word.
        for bad in ["select_foo 1", "select1 1", "show_tables", "with_cte 1"] {
            assert!(!is_safe_sql(bad), "must reject non-keyword prefix {bad:?}");
        }
        // Negative tail LIMIT -n: kept within [-cap, 0], clamped when < -cap or overflowing.
        assert_eq!(
            cap_sql_rows_with("select 1 limit -5", 5),
            "select 1 limit -5"
        );
        assert_eq!(
            cap_sql_rows_with("select 1 limit -6", 5),
            "select 1 LIMIT -5"
        );
        assert_eq!(
            cap_sql_rows_with("select 1 limit -99999999999999999999999999", 5),
            "select 1 LIMIT -5"
        );
        // Range LIMIT lo, hi: kept when hi - lo <= cap, clamped when > cap, fallback on overflow.
        assert_eq!(
            cap_sql_rows_with("select 1 limit 10, 15", 5),
            "select 1 limit 10, 15"
        );
        assert_eq!(
            cap_sql_rows_with("select 1 limit 10, 500", 5),
            "select 1 LIMIT 10, 15"
        );
        assert_eq!(
            cap_sql_rows_with("select 1 limit 10, 99999999999999999999999999", 5),
            "select 1 LIMIT 5"
        );
        assert_eq!(
            cap_sql_rows_with("select 1 limit 99999999999999999999999999", 5),
            "select 1 LIMIT 5"
        );
        // Mixed-sign range LIMIT 0, -1 must rewrite to LIMIT cap (QuestDB dumps N-1 rows otherwise).
        assert_eq!(
            cap_sql_rows_with("select 1 limit 0, -1", 5),
            "select 1 LIMIT 5"
        );
        assert_eq!(
            cap_sql_rows_with("select 1 limit -10, 5", 5),
            "select 1 LIMIT 5"
        );
        assert_eq!(
            cap_sql_rows_with("select 1 limit 10,\n15", 5),
            "select 1 limit 10,\n15"
        );
        // Trailing semicolon stripped cleanly before capping.
        assert_eq!(
            cap_sql_rows_with("select 1 limit 99;", 5),
            "select 1 LIMIT 5"
        );
    }

    #[test]
    fn test_sql_gate_blocks_double_quote_desync_and_parquet_metadata() {
        for blocked in [
            r#"SELECT 1 AS "'", flush_query_cache(), 1 AS "'""#,
            r#"SELECT 1 AS "a""'b", flush_query_cache(), 1 AS "'""#,
            r#"SELECT * FROM "files"('/')"#,
            r#"SELECT * FROM "parquet_metadata"('x')"#,
            "SELECT * FROM parquet_metadata('x')",
            "SELECT * FROM PARQUET_METADATA ('/etc/passwd')",
            r#"SELECT 1 AS "unterminated"#,
            "SELECT 1 AS `'`, flush_query_cache(), 1 AS `'`",
            "SELECT $$'$$, flush_query_cache(), $$'$$",
        ] {
            assert!(!is_safe_sql(blocked), "must block: {blocked:?}");
        }
        for allowed in [
            r#"SELECT * FROM market_halt_events WHERE "action" = 'resume'"#,
            r#"SELECT 'it''s "ok"' AS label LIMIT 5"#,
            r#"SELECT 1 AS "a""b", 2"#,
        ] {
            assert!(is_safe_sql(allowed), "must allow: {allowed:?}");
        }
    }

    #[test]
    fn test_sql_gate_blocks_control_chars_nbsp_files_tagged_dollar_and_quoted_core_ddl() {
        for blocked in [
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
            "SELECT 'drop' FROM ticks",
            "SELECT 'delete' FROM ticks",
            "SELECT 'insert' FROM ticks",
        ] {
            assert!(!is_safe_sql(blocked), "must block: {blocked:?}");
        }
        for allowed in [
            "SELECT\t1,\n2\r\nFROM ticks",
            "SELECT '$100' AS price",
            "SELECT * FROM market_halt_events WHERE action = 'resume'",
        ] {
            assert!(is_safe_sql(allowed), "must allow: {allowed:?}");
        }
    }
}
