//! The shell every page written wholly in Rust shares: no script, no outside
//! file, a refresh by the browser itself, and every value escaped.

use axum::http::{StatusCode, header};
use axum::response::{Html, IntoResponse, Response};

/// Nothing may load or run; only the page's own style and inline drawings.
const PLAIN_PAGE_CSP: &str = "default-src 'none'; style-src 'unsafe-inline'; \
     frame-ancestors 'self'; base-uri 'none'; form-action 'none'";

const STYLE: &str = "body{font:16px sans-serif;margin:16px;background:#fff;color:#111}\
     table{border-collapse:collapse}td,th{padding:4px 8px;border-bottom:1px solid #ddd;\
     text-align:right;white-space:nowrap}td:first-child,th:first-child{text-align:left}\
     .money{background:#fff3c4}.old,.none{color:#888}.look{color:#b00020;font-weight:bold}\
     a{color:#0645ad}";

/// A picture older than this in the session means the feed or its thread is
/// not running.
pub(super) const PICTURE_OLD_AFTER_SECS: i64 = 120;

/// Text made safe between tags and inside a quoted attribute. O(length).
#[must_use]
pub fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

/// One part of a link's path: everything but letters, digits, `-`, `_` and
/// `.` is percent-encoded, so `M&M` works. O(length).
#[must_use]
pub fn path_part(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' => {
                char::from(b).to_string()
            }
            b => format!("%{b:02X}"),
        })
        .collect()
}

/// `09:05:07 AM` of an IST epoch second.
#[must_use]
pub fn ist_clock(ist_secs: i64) -> String {
    chrono::DateTime::from_timestamp(ist_secs, 0)
        .map_or_else(|| "?".to_owned(), |t| t.format("%I:%M:%S %p").to_string())
}

/// `24 Dec 2026` of an IST epoch second.
#[must_use]
pub fn ist_date(ist_secs: i64) -> String {
    chrono::DateTime::from_timestamp(ist_secs, 0)
        .map_or_else(|| "?".to_owned(), |t| t.format("%d %b %Y").to_string())
}

/// Now, IST epoch nanoseconds, the basis of every time these pages read.
#[must_use]
pub fn now_ist_ns() -> i64 {
    chrono::Utc::now()
        .timestamp_nanos_opt()
        .unwrap_or(0)
        .saturating_add(tickvault_common::constants::IST_UTC_OFFSET_NANOS)
}

/// `12,34,500`, grouped the Indian way.
pub(super) fn grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() * 2);
    for (i, c) in digits.chars().enumerate() {
        let left = digits.len() - i;
        if i > 0 && (left == 3 || (left > 3 && left % 2 == 1)) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// `+650`, `-1,300` or `0`.
pub(super) fn signed(n: i64) -> String {
    let sign = match n {
        ..=-1 => "-",
        0 => "",
        _ => "+",
    };
    format!("{sign}{}", grouped(n.unsigned_abs()))
}

/// `24,000.50` of paise, or a dash.
pub(super) fn rupees(paise: Option<i64>) -> String {
    paise.map_or_else(
        || "-".to_owned(),
        |p| {
            let size = p.unsigned_abs();
            let sign = if p < 0 { "-" } else { "" };
            format!("{sign}{}.{:02}", grouped(size / 100), size % 100)
        },
    )
}

/// Seconds as `48 s`, `3 min` or `2 h`.
pub(super) fn age(secs: i64) -> String {
    match secs {
        ..=99 => format!("{secs} s"),
        100..=5_999 => format!("{} min", secs / 60),
        _ => format!("{} h", secs / 3_600),
    }
}

/// The whole page. `title` is escaped here; `body` must already be.
#[must_use]
pub fn plain_page_html(title: &str, refresh_secs: u32, body: &str) -> String {
    let title = escape_html(title);
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <meta http-equiv=\"refresh\" content=\"{refresh_secs}\">\
         <title>{title}</title><style>{STYLE}</style></head>\
         <body><h1>{title}</h1>{body}</body></html>"
    )
}

/// The response: the page with its headers.
#[must_use]
pub fn plain_page(status: StatusCode, title: &str, refresh_secs: u32, body: &str) -> Response {
    (
        status,
        [
            (header::CONTENT_SECURITY_POLICY, PLAIN_PAGE_CSP),
            (header::X_FRAME_OPTIONS, "SAMEORIGIN"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        Html(plain_page_html(title, refresh_secs, body)),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_escape_html_and_path_part_leave_nothing_live() {
        assert_eq!(
            escape_html("<b a='1' c=\"2\">M&M"),
            "&lt;b a=&#39;1&#39; c=&quot;2&quot;&gt;M&amp;M"
        );
        assert_eq!(path_part("M&M"), "M%26M");
        assert_eq!(path_part("BAJAJ-AUTO"), "BAJAJ-AUTO");
        assert_eq!(path_part("a/../b\"é"), "a%2F..%2Fb%22%C3%A9");
    }

    #[test]
    fn test_ist_clock_and_ist_date_read_ist_seconds_as_they_are() {
        // 2026-12-24 09:05:07 on an IST wall clock.
        let secs = 1_798_103_107;
        assert_eq!(ist_clock(secs), "09:05:07 AM");
        assert_eq!(ist_date(secs), "24 Dec 2026");
        assert_eq!(ist_clock(i64::MAX), "?");
        assert_eq!(ist_date(i64::MIN), "?");
    }

    #[test]
    fn test_now_ist_ns_is_five_and_a_half_hours_ahead_of_utc() {
        let ahead = now_ist_ns() / 1_000_000_000 - chrono::Utc::now().timestamp();
        assert!((19_799..=19_801).contains(&ahead), "{ahead}");
    }

    #[test]
    fn test_plain_page_and_plain_page_html_escape_the_title_and_block_everything() {
        let html = plain_page_html("A<b>", 30, "<p>x</p>");
        assert!(html.contains("<h1>A&lt;b&gt;</h1><p>x</p>"));
        assert!(html.contains("content=\"30\""));
        let r = plain_page(StatusCode::NOT_FOUND, "t", 30, "");
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        let policy = r.headers()[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .expect("ascii");
        assert!(policy.starts_with("default-src 'none'"));
        assert!(!policy.contains("script"));
    }
}
