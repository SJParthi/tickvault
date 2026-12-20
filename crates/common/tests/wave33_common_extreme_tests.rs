//! Wave-33 extreme & property-based test suite for `tickvault-common`.
//!
//! Covers:
//! 1. `session_window`: hot/cold split semantics, Muhurat arrival-grace midnight
//!    wrap spillover, exact boundaries, and negative/extreme `i64` timestamps.
//! 2. `sanitize`: case-insensitive URL schemes, `userinfo@` stripping, JSON
//!    embedded URL delimiter preservation, case-insensitive hyphenated/underscore
//!    JSON & HTTP header redaction, opaque `Bearer` redaction, and UTF-8 proptest
//!    idempotency / non-leakage invariants.
//! 3. `market_hours` & `trading_calendar`: fail-closed out-of-range timestamps,
//!    single-clock consistency, and regular-weekday Muhurat windows in
//!    `[15:45, 16:00)` and pre-09:00 IST.
//! 4. `instrument_registry`: deterministic minimum-`security_id` tie-breaking
//!    under arbitrary permutations and rejection of non-finite / non-positive
//!    derivative strikes across live and archived builders.

use std::sync::{Arc, OnceLock};

use chrono::NaiveDate;
use proptest::prelude::*;
use tickvault_common::config::{MuhuratTradingEntry, NseHolidayEntry, TradingConfig};
use tickvault_common::constants::{
    ARRIVAL_GRACE_TAIL_SECS, IST_UTC_OFFSET_SECONDS, SECONDS_PER_DAY,
};
use tickvault_common::instrument_registry::{
    InstrumentRegistry, SubscribedInstrument, SubscriptionCategory, make_derivative_instrument,
    make_derivative_instrument_from_archived,
};
use tickvault_common::instrument_types::{
    ArchivedDerivativeContract, DerivativeContract, DhanInstrumentKind,
};
use tickvault_common::market_hours::{
    in_muhurat_session_at, is_trading_session_at, is_trading_session_now,
    set_market_calendar_for_session,
};
use tickvault_common::sanitize::{
    REST_BODY_CAPTURE_MAX_CHARS, capture_rest_error_body, capture_rest_raw_body_sample,
    redact_url_params,
};
use tickvault_common::session_window::{
    WindowVerdict, arrival_row_is_in_an_open_window, row_is_in_an_open_window, verdict,
};
use tickvault_common::trading_calendar::TradingCalendar;
use tickvault_common::types::{ExchangeSegment, FeedMode, OptionType};

const NANOS_PER_SEC: i64 = 1_000_000_000;

fn wave33_calendar_config() -> TradingConfig {
    TradingConfig {
        market_open_time: "09:00:00".to_string(),
        market_close_time: "15:30:00".to_string(),
        order_cutoff_time: "15:29:00".to_string(),
        data_collection_start: "09:00:00".to_string(),
        data_collection_end: "15:30:00".to_string(),
        timezone: "Asia/Kolkata".to_string(),
        max_orders_per_second: 10,
        nse_holidays: vec![NseHolidayEntry {
            date: "2026-01-26".to_string(),
            name: "Republic Day".to_string(),
        }],
        muhurat_trading_dates: vec![
            // Late Muhurat ending 23:58 -> +240s grace wraps 120s into 2026-11-09 [00:00, 00:02).
            MuhuratTradingEntry {
                date: "2026-11-08".to_string(),
                name: "Midnight-Wrap Muhurat".to_string(),
                session_start_ist: "23:00".to_string(),
                session_end_ist: "23:58".to_string(),
            },
            // Ends 23:56 -> +240s grace reaches exact midnight (86_400), zero spillover on 2026-11-16.
            MuhuratTradingEntry {
                date: "2026-11-15".to_string(),
                name: "Exact-Midnight Muhurat".to_string(),
                session_start_ist: "22:00".to_string(),
                session_end_ist: "23:56".to_string(),
            },
            // Regular Wednesday with Muhurat opening inside [15:45, 16:00) and extending past 16:00.
            MuhuratTradingEntry {
                date: "2026-11-18".to_string(),
                name: "Mid-Gap Weekday Muhurat".to_string(),
                session_start_ist: "15:50".to_string(),
                session_end_ist: "16:50".to_string(),
            },
            // Regular Thursday with Muhurat completely inside [15:45, 16:00).
            MuhuratTradingEntry {
                date: "2026-11-19".to_string(),
                name: "Short-Gap Weekday Muhurat".to_string(),
                session_start_ist: "15:50".to_string(),
                session_end_ist: "15:58".to_string(),
            },
            // Regular Friday with pre-09:00 Muhurat.
            MuhuratTradingEntry {
                date: "2026-11-20".to_string(),
                name: "Pre-Open Weekday Muhurat".to_string(),
                session_start_ist: "07:30".to_string(),
                session_end_ist: "08:30".to_string(),
            },
            // Sunday Muhurat with unpublished times -> legacy [18:00, 19:30 + grace).
            MuhuratTradingEntry {
                date: "2026-11-22".to_string(),
                name: "Unpublished Muhurat".to_string(),
                ..Default::default()
            },
        ],
        nse_mock_trading_dates: vec![],
    }
}

fn wave33_calendar() -> &'static Arc<TradingCalendar> {
    static CAL: OnceLock<Arc<TradingCalendar>> = OnceLock::new();
    CAL.get_or_init(|| {
        let cal = Arc::new(
            TradingCalendar::from_config(&wave33_calendar_config())
                .expect("wave33 calendar config must parse"),
        );
        let _ = set_market_calendar_for_session(Arc::clone(&cal));
        cal
    })
}

fn ist_nanos(y: i32, mo: u32, d: u32, h: u32, m: u32, s: u32) -> i64 {
    NaiveDate::from_ymd_opt(y, mo, d)
        .and_then(|day| day.and_hms_opt(h, m, s))
        .map(|t| t.and_utc().timestamp())
        .expect("valid IST wall time")
        * NANOS_PER_SEC
}

fn ist_utc_secs(y: i32, mo: u32, d: u32, h: u32, m: u32, s: u32) -> i64 {
    NaiveDate::from_ymd_opt(y, mo, d)
        .and_then(|day| day.and_hms_opt(h, m, s))
        .map(|t| t.and_utc().timestamp())
        .expect("valid IST wall time")
        - i64::from(IST_UTC_OFFSET_SECONDS)
}

#[test]
fn wave33_session_window_midnight_wrap_arrival_grace_and_exact_boundaries() {
    let _cal = wave33_calendar();

    // 1. 2026-11-08 [23:00, 23:58) + 240s grace -> spillover [00:00:00, 00:02:00) on 2026-11-09.
    assert!(!row_is_in_an_open_window(ist_nanos(
        2026, 11, 8, 22, 59, 59
    )));
    assert!(row_is_in_an_open_window(ist_nanos(2026, 11, 8, 23, 0, 0)));
    assert!(row_is_in_an_open_window(ist_nanos(2026, 11, 8, 23, 57, 59)));
    assert!(!row_is_in_an_open_window(ist_nanos(2026, 11, 8, 23, 58, 0)));

    assert!(arrival_row_is_in_an_open_window(ist_nanos(
        2026, 11, 8, 23, 58, 0
    )));
    assert!(arrival_row_is_in_an_open_window(ist_nanos(
        2026, 11, 8, 23, 59, 59
    )));
    assert!(arrival_row_is_in_an_open_window(ist_nanos(
        2026, 11, 9, 0, 0, 0
    )));
    assert!(arrival_row_is_in_an_open_window(ist_nanos(
        2026, 11, 9, 0, 1, 59
    )));
    assert!(!arrival_row_is_in_an_open_window(ist_nanos(
        2026, 11, 9, 0, 2, 0
    )));

    // Event-clock verdict and row_is_in_an_open_window NEVER admit the midnight-wrap grace tail.
    let spillover = ist_nanos(2026, 11, 9, 0, 0, 30);
    assert!(!row_is_in_an_open_window(spillover));
    assert_eq!(
        verdict(spillover, Some(spillover)),
        WindowVerdict::TsOutOfWindow
    );
    assert_eq!(
        verdict(ist_nanos(2026, 11, 8, 23, 30, 0), Some(spillover)),
        WindowVerdict::ReceivedAtOutOfWindow
    );

    // 2. 2026-11-15 [22:00, 23:56) + 240s == exact midnight -> zero spillover on 2026-11-16.
    assert!(arrival_row_is_in_an_open_window(ist_nanos(
        2026, 11, 15, 23, 59, 59
    )));
    assert!(!arrival_row_is_in_an_open_window(ist_nanos(
        2026, 11, 16, 0, 0, 0
    )));

    // 3. 2026-11-22 unpublished Muhurat -> fallback [18:00, 19:30 + grace).
    assert!(row_is_in_an_open_window(ist_nanos(2026, 11, 22, 18, 0, 0)));
    assert!(!row_is_in_an_open_window(ist_nanos(
        2026, 11, 22, 19, 30, 0
    )));
    assert!(arrival_row_is_in_an_open_window(ist_nanos(
        2026,
        11,
        22,
        19,
        30 + (ARRIVAL_GRACE_TAIL_SECS / 60) - 1,
        59
    )));
    assert!(!arrival_row_is_in_an_open_window(ist_nanos(
        2026,
        11,
        22,
        19,
        30 + (ARRIVAL_GRACE_TAIL_SECS / 60),
        0
    )));

    // 4. Negative and extreme i64 timestamps never panic and fail closed.
    for neg in [i64::MIN, i64::MIN + 1, -NANOS_PER_SEC, -1] {
        assert!(!row_is_in_an_open_window(neg));
        assert!(!arrival_row_is_in_an_open_window(neg));
        assert_eq!(verdict(neg, None), WindowVerdict::TsOutOfWindow);
    }
    assert!(!row_is_in_an_open_window(0));
    assert!(!row_is_in_an_open_window(i64::MAX));
    assert!(!arrival_row_is_in_an_open_window(i64::MAX));
}

#[test]
fn wave33_sanitize_urls_userinfo_uppercase_schemes_and_json_integrity() {
    let payload = r#"{"url":"HTTPS://trader:s3cr@t_pw@api.dhan.co:443/v2/orders?access_token=abc123&pin=7788","ws":"WSS://u:p@feed.dhan.co?token=xyz","status":"ok"}"#;
    let out = capture_rest_error_body(payload);
    for secret in ["trader", "s3cr@t_pw", "abc123", "7788", "u:p", "xyz"] {
        assert!(!out.contains(secret), "secret `{secret}` leaked: {out}");
    }
    assert!(
        out.contains(r#""url":"HTTPS://[REDACTED]@api.dhan.co:443/v2/orders?[REDACTED]""#),
        "HTTPS URL rewrite wrong: {out}"
    );
    assert!(
        out.contains(r#""ws":"WSS://[REDACTED]@feed.dhan.co?[REDACTED]""#),
        "WSS URL rewrite wrong: {out}"
    );
    assert!(
        out.contains(r#""status":"ok""#),
        "subsequent JSON field destroyed: {out}"
    );

    // `@` in URL path is preserved while authority userinfo is stripped.
    assert_eq!(
        redact_url_params("HTTP://user:pw@example.com/acct/bob@example.com?k=v"),
        "HTTP://[REDACTED]@example.com/acct/bob@example.com?[REDACTED]"
    );
    // Delimiters `)`, `"`, `'`, `<`, `>` all terminate URL scanning cleanly.
    assert_eq!(
        redact_url_params("(ws://h/p?a=1) <http://h/p?b=2> 'https://h/p?c=3'"),
        "(ws://h/p?[REDACTED]) <http://h/p?[REDACTED]> 'https://h/p?[REDACTED]'"
    );
    // Unrelated schemes containing `ws` suffix are untouched.
    assert_eq!(
        redact_url_params("aws://role?x=1 news://group"),
        "aws://role?x=1 news://group"
    );
}

#[test]
fn wave33_sanitize_json_headers_and_opaque_bearer_exhaustive() {
    let variants = [
        "access-token",
        "Access-Token",
        "ACCESS-TOKEN",
        "access_token",
        "ACCESS_TOKEN",
        "authorization",
        "Authorization",
        "AUTHORIZATION",
        "api-key",
        "API-Key",
        "api_key",
        "API_KEY",
        "x-amz-security-token",
        "X-Amz-Security-Token",
        "x-api-key",
        "X-API-KEY",
        "secret",
        "Secret",
        "token",
        "Token",
        "password",
        "Password",
        "client-secret",
        "Client-Secret",
        "client_secret",
        "CLIENT_SECRET",
    ];
    for (i, key) in variants.iter().enumerate() {
        let val = format!("opaque_cred_{i}_9a8b7c6d");
        let json_body = format!(r#"{{"{key}":"{val}","keep":"yes"}}"#);
        let out_json = capture_rest_error_body(&json_body);
        assert!(!out_json.contains(&val), "JSON `{key}` leaked: {out_json}");
        assert!(
            out_json.contains(r#""keep":"yes""#),
            "JSON `{key}` mangled sibling: {out_json}"
        );

        let hdr_body = format!("{key}: {val}, keep: yes");
        let out_hdr = capture_rest_raw_body_sample(&hdr_body);
        assert!(!out_hdr.contains(&val), "header `{key}` leaked: {out_hdr}");
        assert!(
            out_hdr.contains("keep: yes"),
            "header `{key}` mangled tail: {out_hdr}"
        );
    }

    // Opaque (non-JWT) Bearer tokens in any case, both standalone and inside JSON.
    let bearer_body =
        r#"{"msg":"failed with bearer opaque-non-jwt-991122 and BEARER sk_test_887766","ok":true}"#;
    let out_bearer = capture_rest_error_body(bearer_body);
    assert!(
        !out_bearer.contains("opaque-non-jwt-991122"),
        "{out_bearer}"
    );
    assert!(!out_bearer.contains("sk_test_887766"), "{out_bearer}");
    assert!(out_bearer.contains("bearer [REDACTED]"), "{out_bearer}");
    assert!(out_bearer.contains("BEARER [REDACTED]"), "{out_bearer}");
    assert!(out_bearer.contains(r#""ok":true"#), "{out_bearer}");
}

#[test]
fn wave33_market_hours_fail_closed_and_weekday_muhurat_windows() {
    let cal = wave33_calendar();

    // 1. Out-of-range / overflow timestamps ALWAYS fail CLOSED (false).
    for invalid in [
        i64::MIN,
        i64::MIN + 1,
        -100_000_000_i64 * i64::from(SECONDS_PER_DAY),
        100_000_000_i64 * i64::from(SECONDS_PER_DAY),
        i64::MAX - i64::from(IST_UTC_OFFSET_SECONDS) + 1,
        i64::MAX - 1,
        i64::MAX,
    ] {
        assert!(
            !is_trading_session_at(invalid),
            "is_trading_session_at({invalid}) must fail CLOSED"
        );
        assert!(
            !in_muhurat_session_at(Some(cal.as_ref()), invalid),
            "in_muhurat_session_at({invalid}) must fail CLOSED"
        );
    }

    // 2. Single-clock live check agrees with `is_trading_session_at` over the
    //    bracketed [before..=after] second window.
    let before = chrono::Utc::now().timestamp();
    let now_open = is_trading_session_now();
    let after = chrono::Utc::now().timestamp();
    assert!(
        now_open == is_trading_session_at(before) || now_open == is_trading_session_at(after),
        "is_trading_session_now()={now_open} disagreed with is_trading_session_at over [{before}..={after}]"
    );

    // 3. Regular-weekday Muhurat windows in [15:45, 16:00) and pre-09:00:
    //    Wed 2026-11-18 has [15:50, 16:50): 15:46 closed, 15:50 open, 16:49 open, 16:50 closed.
    assert!(!is_trading_session_at(ist_utc_secs(
        2026, 11, 18, 15, 46, 0
    )));
    assert!(is_trading_session_at(ist_utc_secs(2026, 11, 18, 15, 50, 0)));
    assert!(is_trading_session_at(ist_utc_secs(
        2026, 11, 18, 16, 49, 59
    )));
    assert!(!is_trading_session_at(ist_utc_secs(
        2026, 11, 18, 16, 50, 0
    )));

    //    Thu 2026-11-19 has [15:50, 15:58): 15:49 closed, 15:50 open, 15:58 closed.
    assert!(!is_trading_session_at(ist_utc_secs(
        2026, 11, 19, 15, 49, 59
    )));
    assert!(is_trading_session_at(ist_utc_secs(2026, 11, 19, 15, 50, 0)));
    assert!(!is_trading_session_at(ist_utc_secs(
        2026, 11, 19, 15, 58, 0
    )));

    //    Fri 2026-11-20 has pre-09:00 [07:30, 08:30): 07:29 closed, 07:30 open, 08:30 closed, 09:00 open.
    assert!(!is_trading_session_at(ist_utc_secs(
        2026, 11, 20, 7, 29, 59
    )));
    assert!(is_trading_session_at(ist_utc_secs(2026, 11, 20, 7, 30, 0)));
    assert!(!is_trading_session_at(ist_utc_secs(2026, 11, 20, 8, 30, 0)));
    assert!(is_trading_session_at(ist_utc_secs(2026, 11, 20, 9, 0, 0)));

    //    Lookahead from Thu 2026-11-19 16:00 -> Fri 2026-11-20 07:30 (15h30m, NOT 09:00).
    assert_eq!(
        cal.secs_until_next_market_open(ist_utc_secs(2026, 11, 19, 16, 0, 0)),
        Some(15 * 3_600 + 30 * 60)
    );
}

#[test]
fn wave33_instrument_registry_rejects_all_non_finite_and_negative_strikes() {
    for bad in [
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        -100.0,
        -0.0001,
        -0.0,
        0.0,
    ] {
        let contract = DerivativeContract {
            security_id: 90_001,
            underlying_symbol: "NIFTY".to_string(),
            instrument_kind: DhanInstrumentKind::OptionIndex,
            exchange_segment: ExchangeSegment::NseFno,
            expiry_date: NaiveDate::from_ymd_opt(2026, 11, 26).expect("date"),
            strike_price: bad,
            option_type: Some(OptionType::Call),
            lot_size: 75,
            tick_size: 0.05,
            symbol_name: "NIFTY-TEST".to_string(),
            display_name: "NIFTY TEST".to_string(),
        };
        let live = make_derivative_instrument(
            &contract,
            SubscriptionCategory::IndexDerivative,
            FeedMode::Full,
        );
        assert!(live.strike_price.is_none(), "live rejected {bad:?}");

        let bytes = rkyv::to_bytes::<rkyv::rancor::Error>(&contract).expect("rkyv encode");
        let archived =
            rkyv::access::<ArchivedDerivativeContract, rkyv::rancor::Error>(&bytes).expect("rkyv");
        let from_arch = make_derivative_instrument_from_archived(
            archived,
            SubscriptionCategory::IndexDerivative,
            FeedMode::Full,
        );
        assert!(
            from_arch.strike_price.is_none(),
            "archived rejected {bad:?}"
        );
    }
}

fn segment_from_idx(idx: u8) -> ExchangeSegment {
    match idx % 8 {
        0 => ExchangeSegment::IdxI,
        1 => ExchangeSegment::NseEquity,
        2 => ExchangeSegment::NseFno,
        3 => ExchangeSegment::NseCurrency,
        4 => ExchangeSegment::BseEquity,
        5 => ExchangeSegment::McxComm,
        6 => ExchangeSegment::BseCurrency,
        _ => ExchangeSegment::BseFno,
    }
}

proptest! {
    #[test]
    fn wave33_session_window_arrival_grace_superset_and_negative_refusal(ist_ns in any::<i64>()) {
        let _cal = wave33_calendar();
        let regular_open = ist_nanos(2026, 11, 10, 11, 0, 0);
        let ev_open = row_is_in_an_open_window(ist_ns);
        let arr_open = arrival_row_is_in_an_open_window(ist_ns);

        if ist_ns < 0 {
            prop_assert!(!ev_open);
            prop_assert!(!arr_open);
            prop_assert_eq!(verdict(ist_ns, None), WindowVerdict::TsOutOfWindow);
            prop_assert_eq!(verdict(ist_ns, Some(regular_open)), WindowVerdict::TsOutOfWindow);
        } else {
            // Arrival-graced window is always a superset of the event-clock window.
            prop_assert!(!ev_open || arr_open);
            if ev_open {
                prop_assert_eq!(verdict(ist_ns, None), WindowVerdict::InWindow);
                prop_assert_eq!(verdict(ist_ns, Some(ist_ns)), WindowVerdict::InWindow);
            } else {
                prop_assert_eq!(verdict(ist_ns, Some(regular_open)), WindowVerdict::TsOutOfWindow);
                prop_assert_eq!(verdict(regular_open, Some(ist_ns)), WindowVerdict::ReceivedAtOutOfWindow);
            }
        }
    }

    #[test]
    fn wave33_sanitize_proptest_utf8_safe_bounded_and_idempotent(raw in ".*") {
        let url_clean = redact_url_params(&raw);
        let err_clean = capture_rest_error_body(&raw);
        prop_assert!(err_clean.chars().count() <= REST_BODY_CAPTURE_MAX_CHARS);
        prop_assert!(!err_clean.chars().any(char::is_control));
        // Second pass over an already-redacted URL string must not panic.
        let _ = redact_url_params(&url_clean);
        // Untruncated error capture is strictly idempotent.
        if err_clean.chars().count() < REST_BODY_CAPTURE_MAX_CHARS {
            prop_assert_eq!(capture_rest_error_body(&err_clean), err_clean);
        }
    }

    #[test]
    fn wave33_sanitize_proptest_opaque_secret_never_leaks(
        secret_body in "[A-Za-z0-9_-]{12,24}",
        scheme in prop_oneof!["http://", "HTTP://", "https://", "HTTPS://", "ws://", "WSS://"],
    ) {
        let secret = format!("sec_{secret_body}");
        let url_case = format!(r#"{{"url":"{scheme}u:{secret}@api.dhan.co/v2?token={secret}","ok":true}}"#);
        let out_url = capture_rest_error_body(&url_case);
        prop_assert!(!out_url.contains(&secret));
        prop_assert!(out_url.contains(r#""ok":true"#));

        let json_case = format!(r#"{{"Access-Token":"{secret}","x-amz-security-token":"{secret}","ok":true}}"#);
        let out_json = capture_rest_error_body(&json_case);
        prop_assert!(!out_json.contains(&secret));
        prop_assert!(out_json.contains(r#""ok":true"#));

        let bearer_case = format!("Authorization: bearer {secret} status=ok");
        let out_bearer = capture_rest_error_body(&bearer_case);
        prop_assert!(!out_bearer.contains(&secret));
    }

    #[test]
    fn wave33_trading_calendar_weekday_muhurat_wait_lands_on_exact_open(
        day_choice in 0_u8..4,
        sec_of_day in 0_u32..SECONDS_PER_DAY,
    ) {
        let cal = wave33_calendar();
        let (y, mo, d) = match day_choice {
            0 => (2026, 11, 8),  // Sunday late Muhurat
            1 => (2026, 11, 18), // Regular Wed mid-gap Muhurat [15:50, 16:50)
            2 => (2026, 11, 19), // Regular Thu short-gap Muhurat [15:50, 15:58)
            _ => (2026, 11, 20), // Regular Fri pre-09:00 Muhurat [07:30, 08:30)
        };
        let date = NaiveDate::from_ymd_opt(y, mo, d).expect("valid date");
        let ts = ist_utc_secs(y, mo, d, 0, 0, 0) + i64::from(sec_of_day);
        let wait = cal.secs_until_next_market_open(ts).expect("lookahead succeeds");
        if wait > 0 {
            let landing = ts + i64::try_from(wait).expect("wait fits i64");
            prop_assert_eq!(cal.secs_until_next_market_open(landing), Some(0));
            prop_assert_eq!(cal.secs_until_next_market_open(landing - 1), Some(1));
        } else {
            let in_regular = cal.is_trading_day(date) && (9 * 3600..16 * 3600).contains(&sec_of_day);
            let in_muhurat = cal
                .muhurat_session_secs(date)
                .is_some_and(|(s, e)| (s..e).contains(&sec_of_day));
            prop_assert!(in_regular || in_muhurat);
        }
    }

    #[test]
    fn wave33_instrument_registry_deterministic_tie_breaking_all_permutations(
        pairs in prop::collection::vec((1_u64..500_000, 0_u8..8), 1..16),
    ) {
        let mut instruments: Vec<SubscribedInstrument> = pairs
            .iter()
            .map(|&(id, seg_idx)| SubscribedInstrument {
                security_id: id,
                exchange_segment: segment_from_idx(seg_idx),
                category: if seg_idx % 2 == 0 {
                    SubscriptionCategory::StockEquity
                } else {
                    SubscriptionCategory::MajorIndexValue
                },
                display_label: format!("REL_{id}"),
                underlying_symbol: "RELIANCE".to_string(),
                instrument_kind: None,
                expiry_date: None,
                strike_price: None,
                option_type: None,
                feed_mode: FeedMode::Ticker,
            })
            .collect();

        // Notice: duplicate (security_id, segment) overwrites in by_composite with
        // the same security_id, so the unique set of security_ids in by_composite
        // always has the same minimum security_id as `pairs`.
        let expected_min = pairs.iter().map(|&(id, _)| id).min();

        let reg_fwd = InstrumentRegistry::from_instruments(instruments.clone());
        instruments.reverse();
        let reg_rev = InstrumentRegistry::from_instruments(instruments.clone());
        let mid = instruments.len() / 2;
        instruments.rotate_left(mid);
        let reg_rot = InstrumentRegistry::from_instruments(instruments);

        prop_assert_eq!(reg_fwd.get_underlying_security_id("RELIANCE"), expected_min);
        prop_assert_eq!(reg_rev.get_underlying_security_id("RELIANCE"), expected_min);
        prop_assert_eq!(reg_rot.get_underlying_security_id("RELIANCE"), expected_min);
    }
}
