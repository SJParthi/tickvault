//! Wave 47 (`W47-1`) MCX commodities, Choice B session clocks, `$80/mo` budget,
//! and `00:35 IST` weekday stop assurance guard.
//!
//! Enforces the dated 2026-12-27 owner authorization (Quote 71) and key
//! cross-crate safety invariants:
//!
//! 1. Verbatim Quote 71 text (`71A`, `71B`, `71C`) appears in
//!    `.claude/rules/project/aws-budget.md`,
//!    `docs/claude-rules-full/project/daily-universe-scope-expansion-2026-05-27.md`,
//!    `docs/claude-rules-full/project/websocket-connection-scope-lock.md`,
//!    `docs/claude-rules-full/project/operator-charter-forever.md`, and
//!    `.claude/plans/active-plan-audit-2026-10-20.md`, with summary stubs and
//!    mandatory `REJECT` boundaries preserved.
//! 2. `MCX_MAJOR_FUTURE_UNDERLYINGS` has exactly 20 strictly ASCII-sorted
//!    unique entries; `MCX_MAJOR_OPTION_UNDERLYINGS` has exactly 10 strictly
//!    ASCII-sorted unique entries, all a strict subset of the 20 futures;
//!    `is_mcx_major_future_underlying` and `is_mcx_major_option_underlying`
//!    admit every authorized symbol and fail closed on unauthorized MCX
//!    symbols (`CARDAMOM`, `COTTON`, `MENTHAOIL`, `RUBBER`, `""`, etc.).
//! 3. Compile-time Choice B session clock and NSE/BSE isolation invariants:
//!    `TICK_PERSIST_END_SECS_OF_DAY_IST == 56_700` (NSE/BSE strictly
//!    untouched), `EXCHANGE_SEGMENT_MCX_COMM == 5`,
//!    `MCX_OPEN_SECS_OF_DAY_IST == 32_400`,
//!    `MCX_CLOSE_SUMMER_SECS_OF_DAY_IST == 84_600`,
//!    `MCX_CLOSE_WINTER_SECS_OF_DAY_IST == 86_100`,
//!    `MCX_CLOSE_WINTER_SECS_OF_DAY_IST + MCX_ARRIVAL_GRACE_SECS < SECONDS_PER_DAY`,
//!    and `SCHEDULED_DAILY_STOP_SESSION_SECS_IST == 88_500`, plus US DST
//!    transition dates and cross-midnight session helpers in
//!    `tickvault_common::session_window`.
//! 4. Frozen safety boundaries remain locked: `config/base.toml` and
//!    `config/production.toml` keep `[strategy] dry_run = true`,
//!    `[live_fill] enabled = false`, and
//!    `[dhan_universe] depth_sockets_enabled = false`;
//!    `DHAN_MARGIN_GATE_REST_ALLOWED == false`;
//!    `MAX_DAILY_UNIVERSE_SIZE == 5 * 5_000` (zero extra MainFeed sockets);
//!    and frozen §28 `crates/trading/src/{indicator,strategy}/` remains locked.

use std::fs;
use std::path::{Path, PathBuf};

use chrono::NaiveDate;
use tickvault_common::constants::{
    DHAN_MARGIN_GATE_REST_ALLOWED, EXCHANGE_SEGMENT_BSE_EQ, EXCHANGE_SEGMENT_BSE_FNO,
    EXCHANGE_SEGMENT_IDX_I, EXCHANGE_SEGMENT_MCX_COMM, EXCHANGE_SEGMENT_NSE_EQ,
    EXCHANGE_SEGMENT_NSE_FNO, MAX_DAILY_UNIVERSE_SIZE, MAX_INSTRUMENTS_PER_WEBSOCKET_CONNECTION,
    MAX_WEBSOCKET_CONNECTIONS, MCX_ARRIVAL_GRACE_SECS, MCX_CLOSE_SUMMER_SECS_OF_DAY_IST,
    MCX_CLOSE_WINTER_SECS_OF_DAY_IST, MCX_MAJOR_FUTURE_UNDERLYINGS, MCX_MAJOR_OPTION_UNDERLYINGS,
    MCX_OPEN_SECS_OF_DAY_IST, SCHEDULED_DAILY_STOP_SESSION_SECS_IST, SECONDS_PER_DAY,
    TICK_PERSIST_END_SECS_OF_DAY_IST, is_mcx_major_future_underlying,
    is_mcx_major_option_underlying,
};
use tickvault_common::session_window::{
    archive_session_day, is_mcx_us_dst_summer, mcx_close_secs_of_day_ist,
    segment_persist_end_secs_of_day_ist, session_secs_since_trading_day_midnight,
};
use tickvault_common::types::ExchangeSegment;

const VERBATIM_QUOTE_71A: &str = "i beleive as of now till this its fine right dude am i right dude tell me dude okay?All 20 Major MCX Futures + All 10 MCX Options (current expiry, ATM \u{00b1}25)\t~1,100 \u{2013} 1,125\tYES \u{2014} tight fit (~450 spare left for backups; on peak index-strike days backups trim toward 0)\tZERO";
const VERBATIM_QUOTE_71B: &str = "ok now make it as max 80 dollar dude per month so can we expeat per motnh incldued gst around 7k inr right dide am i irght rbo tell me dude okay? i believe chocie b final 12.35 am closign roght dude am i right bro tell me dude okay?";
const VERBATIM_QUOTE_71C: &str = "see whatver or whichever is recommended do all of tehm everythgn dude okay? btu ensure to ahvieve everyhtign dude okay?";

const VERBATIM_QUOTE_FILES: [&str; 5] = [
    ".claude/rules/project/aws-budget.md",
    "docs/claude-rules-full/project/daily-universe-scope-expansion-2026-05-27.md",
    "docs/claude-rules-full/project/websocket-connection-scope-lock.md",
    "docs/claude-rules-full/project/operator-charter-forever.md",
    ".claude/plans/active-plan-audit-2026-10-20.md",
];

const SUMMARY_STUB_FILES: [&str; 3] = [
    ".claude/rules/project/daily-universe-scope-expansion-2026-05-27.md",
    ".claude/rules/project/websocket-connection-scope-lock.md",
    ".claude/rules/project/operator-charter-forever.md",
];

const EXPECTED_MCX_MAJOR_FUTURES: [&str; 20] = [
    "ALUMINI",
    "ALUMINIUM",
    "COPPER",
    "CRUDEOIL",
    "CRUDEOILM",
    "GOLD",
    "GOLDGUINEA",
    "GOLDM",
    "GOLDPETAL",
    "GOLDTEN",
    "LEAD",
    "LEADMINI",
    "NATGASLITE",
    "NATGASMINI",
    "NATURALGAS",
    "SILVER",
    "SILVERM",
    "SILVERMIC",
    "ZINC",
    "ZINCMINI",
];

const EXPECTED_MCX_MAJOR_OPTIONS: [&str; 10] = [
    "COPPER",
    "CRUDEOIL",
    "CRUDEOILM",
    "GOLD",
    "GOLDM",
    "NATGASMINI",
    "NATURALGAS",
    "SILVER",
    "SILVERM",
    "ZINC",
];

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("wave47_mcx_assurance_guard: cannot canonicalize repo root")
}

fn read(rel: &str) -> String {
    let path = repo_root().join(rel);
    fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!(
            "wave47_mcx_assurance_guard: cannot read {}: {e}",
            path.display()
        )
    })
}

fn ymd(year: i32, month: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(year, month, day)
        .unwrap_or_else(|| panic!("invalid test date {year}-{month:02}-{day:02}"))
}

#[test]
fn test_wave47_quote71_verbatim_in_rule_files_and_active_plan() {
    for rel in VERBATIM_QUOTE_FILES {
        let body = read(rel);
        for (label, quote) in [
            ("Quote 71A", VERBATIM_QUOTE_71A),
            ("Quote 71B", VERBATIM_QUOTE_71B),
            ("Quote 71C", VERBATIM_QUOTE_71C),
        ] {
            assert!(
                body.contains(quote),
                "rule/plan file `{rel}` missing verbatim {label} text"
            );
        }
        assert!(
            body.contains("Quote 71") && body.contains("2026-12-27"),
            "rule/plan file `{rel}` missing dated Quote 71 header markers"
        );
    }

    for rel in SUMMARY_STUB_FILES {
        let body = read(rel);
        for required in ["Quote 71", "2026-12-27", "$80/mo", "00:35 IST"] {
            assert!(
                body.contains(required),
                "summary stub `{rel}` missing Wave 47 marker `{required}`"
            );
        }
    }

    let daily_full =
        read("docs/claude-rules-full/project/daily-universe-scope-expansion-2026-05-27.md");
    assert!(
        daily_full.contains("What violates Quote 71 (REJECT)"),
        "daily-universe-scope-expansion-2026-05-27.md must carry an explicit Quote 71 REJECT section"
    );

    let scope_lock = read("docs/claude-rules-full/project/websocket-connection-scope-lock.md");
    assert!(
        scope_lock.contains(
            "Any such PR MUST be rejected in review even if the operator approves verbally \u{2014} the operator must update this section FIRST with a dated quote."
        ),
        "websocket-connection-scope-lock.md must preserve the mandatory verbal-override REJECT line"
    );

    let active_plan = read(".claude/plans/active-plan-audit-2026-10-20.md");
    assert!(
        active_plan.contains("MERGED #2414"),
        "active-plan-audit-2026-10-20.md must record Wave 46 as MERGED #2414"
    );
    assert!(
        active_plan.contains("### Wave 47 (2026-12-27):"),
        "active-plan-audit-2026-10-20.md must record the Wave 47 section"
    );
    for lane in ["W47-1", "W47-2", "W47-3", "W47-4", "W47-5"] {
        assert!(
            active_plan.contains(lane),
            "active-plan-audit-2026-10-20.md missing lane `{lane}`"
        );
    }
}

#[test]
fn test_wave47_mcx_major_underlyings_sorted_unique_and_subset() {
    const { assert!(MCX_MAJOR_FUTURE_UNDERLYINGS.len() == 20) };
    const { assert!(MCX_MAJOR_OPTION_UNDERLYINGS.len() == 10) };

    for pair in MCX_MAJOR_FUTURE_UNDERLYINGS.windows(2) {
        assert!(
            pair[0] < pair[1],
            "MCX_MAJOR_FUTURE_UNDERLYINGS must be strictly ASCII-sorted and unique: {:?} >= {:?}",
            pair[0],
            pair[1]
        );
    }
    for pair in MCX_MAJOR_OPTION_UNDERLYINGS.windows(2) {
        assert!(
            pair[0] < pair[1],
            "MCX_MAJOR_OPTION_UNDERLYINGS must be strictly ASCII-sorted and unique: {:?} >= {:?}",
            pair[0],
            pair[1]
        );
    }

    assert_eq!(
        MCX_MAJOR_FUTURE_UNDERLYINGS.as_slice(),
        EXPECTED_MCX_MAJOR_FUTURES.as_slice(),
        "MCX_MAJOR_FUTURE_UNDERLYINGS drifted from the Quote 71 authorized 20-underlying list"
    );
    assert_eq!(
        MCX_MAJOR_OPTION_UNDERLYINGS.as_slice(),
        EXPECTED_MCX_MAJOR_OPTIONS.as_slice(),
        "MCX_MAJOR_OPTION_UNDERLYINGS drifted from the Quote 71 authorized 10-underlying list"
    );

    for opt in MCX_MAJOR_OPTION_UNDERLYINGS {
        assert!(
            MCX_MAJOR_FUTURE_UNDERLYINGS.contains(&opt),
            "MCX option underlying `{opt}` must be a subset of MCX_MAJOR_FUTURE_UNDERLYINGS"
        );
    }

    for sym in MCX_MAJOR_FUTURE_UNDERLYINGS {
        assert!(
            is_mcx_major_future_underlying(sym),
            "is_mcx_major_future_underlying must admit authorized symbol `{sym}`"
        );
    }
    for sym in MCX_MAJOR_OPTION_UNDERLYINGS {
        assert!(
            is_mcx_major_option_underlying(sym),
            "is_mcx_major_option_underlying must admit authorized symbol `{sym}`"
        );
    }

    // Futures-only MCX underlyings must be rejected by the option predicate.
    for sym in MCX_MAJOR_FUTURE_UNDERLYINGS {
        if !MCX_MAJOR_OPTION_UNDERLYINGS.contains(&sym) {
            assert!(
                !is_mcx_major_option_underlying(sym),
                "futures-only MCX underlying `{sym}` must be rejected as an option underlying"
            );
        }
    }

    for unauthorized in [
        "CARDAMOM",
        "COTTON",
        "MENTHAOIL",
        "RUBBER",
        "",
        "NIFTY",
        "SENSEX",
        "GOLDMINI",
        "COTTONCANDY",
        "KAPAS",
    ] {
        assert!(
            !is_mcx_major_future_underlying(unauthorized),
            "is_mcx_major_future_underlying must reject unauthorized symbol `{unauthorized}`"
        );
        assert!(
            !is_mcx_major_option_underlying(unauthorized),
            "is_mcx_major_option_underlying must reject unauthorized symbol `{unauthorized}`"
        );
    }
}

#[test]
fn test_wave47_choice_b_session_clocks_and_nse_bse_untouched() {
    // Compile-time invariants (Clippy `-D warnings` safe via `const { assert!(...); }`).
    const { assert!(TICK_PERSIST_END_SECS_OF_DAY_IST == 56_700) };
    const { assert!(EXCHANGE_SEGMENT_MCX_COMM == 5) };
    const { assert!(MCX_OPEN_SECS_OF_DAY_IST == 32_400) };
    const { assert!(MCX_CLOSE_SUMMER_SECS_OF_DAY_IST == 84_600) };
    const { assert!(MCX_CLOSE_WINTER_SECS_OF_DAY_IST == 86_100) };
    const { assert!(MCX_CLOSE_WINTER_SECS_OF_DAY_IST + MCX_ARRIVAL_GRACE_SECS < SECONDS_PER_DAY) };
    const { assert!(SCHEDULED_DAILY_STOP_SESSION_SECS_IST == 88_500) };
    const { assert!(MCX_OPEN_SECS_OF_DAY_IST < MCX_CLOSE_SUMMER_SECS_OF_DAY_IST) };
    const { assert!(MCX_CLOSE_SUMMER_SECS_OF_DAY_IST < MCX_CLOSE_WINTER_SECS_OF_DAY_IST) };
    const { assert!(SECONDS_PER_DAY < SCHEDULED_DAILY_STOP_SESSION_SECS_IST) };

    assert_eq!(
        ExchangeSegment::McxComm.binary_code(),
        EXCHANGE_SEGMENT_MCX_COMM
    );
    assert_eq!(
        ExchangeSegment::from_byte(EXCHANGE_SEGMENT_MCX_COMM),
        Some(ExchangeSegment::McxComm)
    );
    assert_eq!(ExchangeSegment::McxComm.as_str(), "MCX_COMM");

    // US DST transitions: 2nd Sunday of March .. 1st Sunday of November.
    // 2026: 2026-03-08 .. 2026-11-01
    // 2027: 2027-03-14 .. 2027-11-07
    // 2028 (leap year): 2028-03-12 .. 2028-11-05
    let dst_cases = [
        (ymd(2026, 1, 15), false),
        (ymd(2026, 3, 7), false),
        (ymd(2026, 3, 8), true),
        (ymd(2026, 3, 9), true),
        (ymd(2026, 7, 15), true),
        (ymd(2026, 10, 31), true),
        (ymd(2026, 11, 1), false),
        (ymd(2026, 11, 2), false),
        (ymd(2026, 12, 27), false),
        (ymd(2027, 3, 13), false),
        (ymd(2027, 3, 14), true),
        (ymd(2027, 11, 6), true),
        (ymd(2027, 11, 7), false),
        (ymd(2028, 3, 11), false),
        (ymd(2028, 3, 12), true),
        (ymd(2028, 11, 4), true),
        (ymd(2028, 11, 5), false),
    ];

    let nse_bse_segments = [
        EXCHANGE_SEGMENT_IDX_I,
        EXCHANGE_SEGMENT_NSE_EQ,
        EXCHANGE_SEGMENT_NSE_FNO,
        EXCHANGE_SEGMENT_BSE_EQ,
        EXCHANGE_SEGMENT_BSE_FNO,
    ];

    for (date, expected_summer) in dst_cases {
        assert_eq!(
            is_mcx_us_dst_summer(date),
            expected_summer,
            "US DST classification wrong for {date}"
        );
        let expected_mcx_close = if expected_summer {
            MCX_CLOSE_SUMMER_SECS_OF_DAY_IST
        } else {
            MCX_CLOSE_WINTER_SECS_OF_DAY_IST
        };
        assert_eq!(
            mcx_close_secs_of_day_ist(date),
            expected_mcx_close,
            "mcx_close_secs_of_day_ist wrong for {date}"
        );
        let expected_mcx_persist_end = expected_mcx_close + MCX_ARRIVAL_GRACE_SECS;
        assert!(
            expected_mcx_persist_end < SECONDS_PER_DAY,
            "MCX persist end must remain strictly pre-midnight on {date}"
        );
        assert_eq!(
            segment_persist_end_secs_of_day_ist(EXCHANGE_SEGMENT_MCX_COMM, date),
            expected_mcx_persist_end,
            "MCX segment_persist_end_secs_of_day_ist wrong for {date}"
        );
        for seg in nse_bse_segments {
            assert_eq!(
                segment_persist_end_secs_of_day_ist(seg, date),
                TICK_PERSIST_END_SECS_OF_DAY_IST,
                "NSE/BSE segment {seg} must stay at 15:45 IST (56_700) on {date}"
            );
        }
    }

    // Cross-midnight session attribution: [00:00, 08:00) IST belongs to the
    // previous trading day with session seconds continuous past 86_400;
    // [08:00, 24:00) IST belongs to the current calendar day.
    let mon = ymd(2026, 12, 28);
    let tue = ymd(2026, 12, 29);

    assert_eq!(archive_session_day(tue, 0), mon);
    assert_eq!(archive_session_day(tue, 2_100), mon);
    assert_eq!(archive_session_day(tue, 28_799), mon);
    assert_eq!(archive_session_day(tue, 28_800), tue);
    assert_eq!(
        archive_session_day(mon, MCX_CLOSE_WINTER_SECS_OF_DAY_IST),
        mon
    );
    assert_eq!(archive_session_day(NaiveDate::MIN, 60), NaiveDate::MIN);

    assert_eq!(session_secs_since_trading_day_midnight(0), 86_400);
    assert_eq!(
        session_secs_since_trading_day_midnight(2_100),
        SCHEDULED_DAILY_STOP_SESSION_SECS_IST
    );
    assert_eq!(session_secs_since_trading_day_midnight(28_799), 115_199);
    assert_eq!(session_secs_since_trading_day_midnight(28_800), 28_800);
    assert_eq!(
        session_secs_since_trading_day_midnight(MCX_OPEN_SECS_OF_DAY_IST),
        MCX_OPEN_SECS_OF_DAY_IST
    );
    assert_eq!(
        session_secs_since_trading_day_midnight(TICK_PERSIST_END_SECS_OF_DAY_IST),
        TICK_PERSIST_END_SECS_OF_DAY_IST
    );
    assert_eq!(
        session_secs_since_trading_day_midnight(MCX_CLOSE_SUMMER_SECS_OF_DAY_IST),
        MCX_CLOSE_SUMMER_SECS_OF_DAY_IST
    );
    assert_eq!(
        session_secs_since_trading_day_midnight(MCX_CLOSE_WINTER_SECS_OF_DAY_IST),
        MCX_CLOSE_WINTER_SECS_OF_DAY_IST
    );
}

#[test]
fn test_wave47_frozen_section28_and_live_order_safety_invariants() {
    const { assert!(!DHAN_MARGIN_GATE_REST_ALLOWED) };
    const { assert!(MAX_WEBSOCKET_CONNECTIONS == 5) };
    const { assert!(MAX_INSTRUMENTS_PER_WEBSOCKET_CONNECTION == 5_000) };
    const {
        assert!(
            MAX_DAILY_UNIVERSE_SIZE
                == MAX_WEBSOCKET_CONNECTIONS * MAX_INSTRUMENTS_PER_WEBSOCKET_CONNECTION
        )
    };
    const { assert!(MAX_DAILY_UNIVERSE_SIZE == 25_000) };

    let base_toml: toml::Table = read("config/base.toml")
        .parse()
        .expect("config/base.toml must parse as valid TOML");
    assert_eq!(
        base_toml
            .get("strategy")
            .and_then(toml::Value::as_table)
            .and_then(|t| t.get("dry_run"))
            .and_then(toml::Value::as_bool),
        Some(true),
        "sacred lock: [strategy] dry_run must remain true in config/base.toml"
    );
    assert_eq!(
        base_toml
            .get("strategy")
            .and_then(toml::Value::as_table)
            .and_then(|t| t.get("mode"))
            .and_then(toml::Value::as_str),
        Some("sandbox"),
        "sacred lock: [strategy] mode must remain \"sandbox\" in config/base.toml"
    );
    assert_eq!(
        base_toml
            .get("strategy")
            .and_then(toml::Value::as_table)
            .and_then(|t| t.get("sandbox_only_until"))
            .and_then(toml::Value::as_str),
        Some("2099-12-31"),
        "sacred lock: [strategy] sandbox_only_until must remain 2099-12-31 in config/base.toml"
    );
    assert_eq!(
        base_toml
            .get("live_fill")
            .and_then(toml::Value::as_table)
            .and_then(|t| t.get("enabled"))
            .and_then(toml::Value::as_bool),
        Some(false),
        "sacred lock: [live_fill] enabled must remain false in config/base.toml"
    );
    assert_eq!(
        base_toml
            .get("dhan_universe")
            .and_then(toml::Value::as_table)
            .and_then(|t| t.get("depth_sockets_enabled"))
            .and_then(toml::Value::as_bool),
        Some(false),
        "sacred lock: [dhan_universe] depth_sockets_enabled must remain false in config/base.toml"
    );

    let prod_toml: toml::Table = read("config/production.toml")
        .parse()
        .expect("config/production.toml must parse as valid TOML");
    assert_eq!(
        prod_toml
            .get("strategy")
            .and_then(toml::Value::as_table)
            .and_then(|t| t.get("dry_run"))
            .and_then(toml::Value::as_bool),
        Some(true),
        "sacred lock: [strategy] dry_run must remain true in config/production.toml"
    );
    assert_eq!(
        prod_toml
            .get("strategy")
            .and_then(toml::Value::as_table)
            .and_then(|t| t.get("sandbox_only_until"))
            .and_then(toml::Value::as_str),
        Some("2099-12-31"),
        "sacred lock: [strategy] sandbox_only_until must remain 2099-12-31 in config/production.toml"
    );
    assert_ne!(
        prod_toml
            .get("dhan_universe")
            .and_then(toml::Value::as_table)
            .and_then(|t| t.get("depth_sockets_enabled"))
            .and_then(toml::Value::as_bool),
        Some(true),
        "sacred lock: config/production.toml must never enable depth_sockets_enabled"
    );
    assert_ne!(
        prod_toml
            .get("live_fill")
            .and_then(toml::Value::as_table)
            .and_then(|t| t.get("enabled"))
            .and_then(toml::Value::as_bool),
        Some(true),
        "sacred lock: config/production.toml must never enable [live_fill] enabled"
    );

    for rel in [
        "docs/claude-rules-full/project/daily-universe-scope-expansion-2026-05-27.md",
        "docs/claude-rules-full/project/websocket-connection-scope-lock.md",
    ] {
        let body = read(rel);
        for locked in [
            "dry_run = true",
            "[live_fill] enabled = false",
            "depth_sockets_enabled = false",
            "crates/trading/src/{indicator,strategy}/",
        ] {
            assert!(
                body.contains(locked),
                "rule file `{rel}` must preserve frozen safety lock `{locked}`"
            );
        }
    }
}
