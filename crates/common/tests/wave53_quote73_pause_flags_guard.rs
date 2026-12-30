//! Wave 53 (`W53-5`, PR 1 — Quote 73) non-destructive tier pause flags &
//! all-expiries NIFTY/BANKNIFTY governance and config-lock assurance guard.
//!
//! Enforces the dated 2026-12-30 owner authorization (Quote 73A–E) and key
//! cross-crate non-destructive safety invariants:
//!
//! 1. All 6 governance rule files carry `"2026-12-30"`, `"Quote 73"`,
//!    `"GIFT NIFTY"`, `"INDIA VIX"`, `"index_options_all_expiries"`,
//!    `"subscribe_mcx"`, and `"REJECT"`; the full rule files plus
//!    `.claude/plans/active-plan-audit-2026-10-20.md` preserve verbatim
//!    Quotes 73A–E, `"What violates Quote 73 (REJECT)"`, and the mandatory
//!    verbal-override REJECT sentence; and the active plan records Wave 52
//!    `MERGED #2429` plus Wave 53 lanes `W53-1`..`W53-6`.
//! 2. `config/base.toml` preserves all-on Wave 52 `[dhan_universe]` defaults
//!    (all 6 `subscribe_* = true`, `index_options_all_expiries = false`) while
//!    `config/production.toml` pauses non-core tiers (`subscribe_* = false`,
//!    `cas_feed_enabled = false`) and enables
//!    `index_options_all_expiries = true`, with all sacred locks intact in
//!    BOTH files (`dry_run = true`, `sandbox_only_until = "2099-12-31"`,
//!    `[live_fill] enabled = false`, `depth_sockets_enabled = false`,
//!    `MAX_DAILY_UNIVERSE_SIZE == 25_000`).
//! 3. Non-destructive zero-code-deleted invariants remain intact:
//!    `FULL_CHAIN_INDEX_UNDERLYINGS == ["NIFTY", "BANKNIFTY"]`,
//!    `BSE_OPTION_INDEX_UNDERLYINGS == ["SENSEX"]`,
//!    `MCX_MAJOR_FUTURE_UNDERLYINGS.len() == 20`,
//!    `MCX_MAJOR_OPTION_UNDERLYINGS.len() == 10`,
//!    `GIFTNIFTY_INDEX_SECURITY_ID == 5024`, and
//!    `UniverseSelectionPolicy::default().is_default()`.

use std::fs;
use std::path::{Path, PathBuf};

use tickvault_common::config::UniverseSelectionPolicy;
use tickvault_common::constants::{
    DHAN_MARGIN_GATE_REST_ALLOWED, GIFTNIFTY_INDEX_SECURITY_ID, MAX_DAILY_UNIVERSE_SIZE,
    MAX_INSTRUMENTS_PER_WEBSOCKET_CONNECTION, MAX_WEBSOCKET_CONNECTIONS,
    MCX_MAJOR_FUTURE_UNDERLYINGS, MCX_MAJOR_OPTION_UNDERLYINGS,
};
use tickvault_common::source_scan::{production_code_only, strip_rust_comments};

const VERBATIM_QUOTE_73A: &str = "dude see as of now can ypou subscribe one and only enitrely nifty and banknift alone only now dude all other subscriptiosn and evryhtign put it on hild ro paused dude okay dotn dleete or remove the code dude okay?";
const VERBATIM_QUOTE_73B: &str = "but still keep all other indices spots as it is dude okay?";
const VERBATIM_QUOTE_73C: &str = "even includign indiz vix gift nifty as well also dude okay?";
const VERBATIM_QUOTE_73D: &str =
    "but we need all teh ocntarcts and all the expirires also ddude okay?";
const VERBATIM_QUOTE_73E: &str = "yes approve both PR 1 and PR 2";

const ALL_RULE_FILES: [&str; 6] = [
    "docs/claude-rules-full/project/websocket-connection-scope-lock.md",
    ".claude/rules/project/websocket-connection-scope-lock.md",
    "docs/claude-rules-full/project/daily-universe-scope-expansion-2026-05-27.md",
    ".claude/rules/project/daily-universe-scope-expansion-2026-05-27.md",
    "docs/claude-rules-full/project/operator-charter-forever.md",
    ".claude/rules/project/operator-charter-forever.md",
];

const VERBATIM_QUOTE_FILES: [&str; 4] = [
    "docs/claude-rules-full/project/websocket-connection-scope-lock.md",
    "docs/claude-rules-full/project/daily-universe-scope-expansion-2026-05-27.md",
    "docs/claude-rules-full/project/operator-charter-forever.md",
    ".claude/plans/active-plan-audit-2026-10-20.md",
];

const PAUSE_SUBSCRIBE_KEYS: [&str; 6] = [
    "subscribe_nse_equities",
    "subscribe_other_index_futures",
    "subscribe_stock_futures",
    "subscribe_stock_options",
    "subscribe_sensex_options",
    "subscribe_mcx",
];

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("wave53_quote73_pause_flags_guard: cannot canonicalize repo root")
}

fn read(rel: &str) -> String {
    let path = repo_root().join(rel);
    fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!(
            "wave53_quote73_pause_flags_guard: cannot read {}: {e}",
            path.display()
        )
    })
}

/// Returns comment-stripped production code of a Rust source file via
/// `tickvault_common::source_scan::{production_code_only, strip_rust_comments}`,
/// so neither inline `#[cfg(test)]` modules nor comments can satisfy a guard.
fn prod_code(src: &str) -> String {
    strip_rust_comments(&production_code_only(src))
}

/// Extracts a `const <name>: <ty> = <expr>;` declaration from `src` respecting
/// identifier boundaries. O(n).
fn extract_const_stmt(src: &str, name: &str) -> String {
    let needle = format!("const {name}");
    let mut search_from = 0;
    let start = loop {
        let rel = src[search_from..]
            .find(&needle)
            .unwrap_or_else(|| panic!("missing constant `const {name}`"));
        let abs = search_from + rel;
        let after = abs + needle.len();
        let boundary_ok = src[after..]
            .bytes()
            .next()
            .is_none_or(|b| !(b.is_ascii_alphanumeric() || b == b'_'));
        if boundary_ok {
            break abs;
        }
        search_from = after;
    };
    let rest = &src[start..];
    let eq = rest
        .find('=')
        .unwrap_or_else(|| panic!("malformed constant `const {name}` (missing `=`)"));
    let end = rest[eq..]
        .find(';')
        .map(|rel| eq + rel)
        .unwrap_or_else(|| panic!("unterminated constant `const {name}` (missing `;`)"));
    rest[..=end].to_owned()
}

#[test]
fn test_wave53_all_rule_files_and_active_plan_carry_quote73_authorization() {
    for rel in ALL_RULE_FILES {
        let body = read(rel);
        for required in [
            "2026-12-30",
            "Quote 73",
            "GIFT NIFTY",
            "INDIA VIX",
            "index_options_all_expiries",
            "subscribe_mcx",
            "REJECT",
        ] {
            assert!(
                body.contains(required),
                "rule file `{rel}` missing Wave 53 Quote 73 marker `{required}`"
            );
        }
    }

    for rel in VERBATIM_QUOTE_FILES {
        let body = read(rel);
        for (label, quote) in [
            ("Quote 73A", VERBATIM_QUOTE_73A),
            ("Quote 73B", VERBATIM_QUOTE_73B),
            ("Quote 73C", VERBATIM_QUOTE_73C),
            ("Quote 73D", VERBATIM_QUOTE_73D),
            ("Quote 73E", VERBATIM_QUOTE_73E),
        ] {
            assert!(
                body.contains(quote),
                "rule/plan file `{rel}` missing verbatim {label}"
            );
        }
    }

    let daily_full =
        read("docs/claude-rules-full/project/daily-universe-scope-expansion-2026-05-27.md");
    assert!(
        daily_full.contains("What violates Quote 73 (REJECT)"),
        "daily-universe-scope-expansion-2026-05-27.md must carry an explicit Quote 73 REJECT section"
    );

    let scope_lock = read("docs/claude-rules-full/project/websocket-connection-scope-lock.md");
    assert!(
        scope_lock.contains("## 2026-12-30") && scope_lock.contains("**REJECT:**"),
        "websocket-connection-scope-lock.md must carry the dated 2026-12-30 section and REJECT block"
    );
    assert!(
        scope_lock.contains(
            "Any such PR MUST be rejected in review even if the operator approves verbally \u{2014} the operator must update this section FIRST with a dated quote."
        ),
        "websocket-connection-scope-lock.md must preserve the mandatory verbal-override REJECT line"
    );

    let active_plan = read(".claude/plans/active-plan-audit-2026-10-20.md");
    for required in [
        "MERGED #2429",
        "### Wave 53 (2026-12-30): Quote 73 Non-Destructive Tier Pause Flags & All-Expiries NIFTY/BANKNIFTY",
        "Quote 73",
        "W53-1",
        "W53-2",
        "W53-3",
        "W53-4",
        "W53-5",
        "W53-6",
    ] {
        assert!(
            active_plan.contains(required),
            "active-plan-audit-2026-10-20.md missing required Wave 53 marker `{required}`"
        );
    }
}

#[test]
fn test_wave53_base_and_production_toml_pause_flags_and_sacred_locks() {
    let base_toml: toml::Value = toml::from_str(&read("config/base.toml"))
        .expect("config/base.toml must parse as valid TOML");
    let prod_toml: toml::Value = toml::from_str(&read("config/production.toml"))
        .expect("config/production.toml must parse as valid TOML");

    let base_universe = base_toml
        .get("dhan_universe")
        .and_then(toml::Value::as_table)
        .expect("config/base.toml missing [dhan_universe]");
    let prod_universe = prod_toml
        .get("dhan_universe")
        .and_then(toml::Value::as_table)
        .expect("config/production.toml missing [dhan_universe]");

    for key in PAUSE_SUBSCRIBE_KEYS {
        assert_eq!(
            base_universe.get(key).and_then(toml::Value::as_bool),
            Some(true),
            "config/base.toml [dhan_universe].{key} must preserve Wave 52 default `true`"
        );
        assert_eq!(
            prod_universe.get(key).and_then(toml::Value::as_bool),
            Some(false),
            "config/production.toml [dhan_universe].{key} must be `false` under Quote 73"
        );
    }

    assert_eq!(
        base_universe
            .get("index_options_all_expiries")
            .and_then(toml::Value::as_bool),
        Some(false),
        "config/base.toml [dhan_universe].index_options_all_expiries must default to `false`"
    );
    assert_eq!(
        prod_universe
            .get("index_options_all_expiries")
            .and_then(toml::Value::as_bool),
        Some(true),
        "config/production.toml [dhan_universe].index_options_all_expiries must be `true` under Quote 73"
    );
    assert_eq!(
        prod_universe
            .get("cas_feed_enabled")
            .and_then(toml::Value::as_bool),
        Some(false),
        "config/production.toml [dhan_universe].cas_feed_enabled must be `false` while NSE_EQ is paused under Quote 73"
    );

    // Sacred locks must hold in BOTH base.toml and production.toml.
    for (name, doc) in [
        ("config/base.toml", &base_toml),
        ("config/production.toml", &prod_toml),
    ] {
        let strategy = doc
            .get("strategy")
            .and_then(toml::Value::as_table)
            .unwrap_or_else(|| panic!("{name} missing [strategy]"));
        assert_eq!(
            strategy.get("dry_run").and_then(toml::Value::as_bool),
            Some(true),
            "sacred lock: {name} [strategy].dry_run must remain true"
        );
        assert_eq!(
            strategy
                .get("sandbox_only_until")
                .and_then(toml::Value::as_str),
            Some("2099-12-31"),
            "sacred lock: {name} [strategy].sandbox_only_until must remain \"2099-12-31\""
        );
    }

    assert_eq!(
        base_toml
            .get("live_fill")
            .and_then(toml::Value::as_table)
            .and_then(|t| t.get("enabled"))
            .and_then(toml::Value::as_bool),
        Some(false),
        "sacred lock: config/base.toml [live_fill].enabled must remain false"
    );
    assert_ne!(
        prod_toml
            .get("live_fill")
            .and_then(toml::Value::as_table)
            .and_then(|t| t.get("enabled"))
            .and_then(toml::Value::as_bool),
        Some(true),
        "sacred lock: config/production.toml must never enable [live_fill].enabled"
    );

    assert_eq!(
        base_universe
            .get("depth_sockets_enabled")
            .and_then(toml::Value::as_bool),
        Some(false),
        "sacred lock: config/base.toml [dhan_universe].depth_sockets_enabled must remain false"
    );
    assert_ne!(
        prod_universe
            .get("depth_sockets_enabled")
            .and_then(toml::Value::as_bool),
        Some(true),
        "sacred lock: config/production.toml must never enable [dhan_universe].depth_sockets_enabled"
    );

    const { assert!(MAX_WEBSOCKET_CONNECTIONS == 5) };
    const { assert!(MAX_INSTRUMENTS_PER_WEBSOCKET_CONNECTION == 5_000) };
    const {
        assert!(
            MAX_DAILY_UNIVERSE_SIZE
                == MAX_WEBSOCKET_CONNECTIONS * MAX_INSTRUMENTS_PER_WEBSOCKET_CONNECTION
        )
    };
    const { assert!(MAX_DAILY_UNIVERSE_SIZE == 25_000) };
    const { assert!(!DHAN_MARGIN_GATE_REST_ALLOWED) };
}

#[test]
fn test_wave53_zero_code_deleted_non_destructive_invariants() {
    let raw = read("crates/app/src/dhan_contract_universe.rs");
    let prod = prod_code(&raw);

    let full_chain = extract_const_stmt(&prod, "FULL_CHAIN_INDEX_UNDERLYINGS");
    assert!(
        full_chain.contains("[&str; 2]")
            && full_chain.contains("\"NIFTY\"")
            && full_chain.contains("\"BANKNIFTY\""),
        "FULL_CHAIN_INDEX_UNDERLYINGS must remain [\"NIFTY\", \"BANKNIFTY\"]; got: {full_chain}"
    );
    for forbidden in ["\"SENSEX\"", "\"BANKEX\"", "\"SENSEX50\""] {
        assert!(
            !full_chain.contains(forbidden),
            "FULL_CHAIN_INDEX_UNDERLYINGS must not include {forbidden}; got: {full_chain}"
        );
    }

    let bse_opts = extract_const_stmt(&prod, "BSE_OPTION_INDEX_UNDERLYINGS");
    assert!(
        bse_opts.contains("[&str; 1]") && bse_opts.contains("\"SENSEX\""),
        "BSE_OPTION_INDEX_UNDERLYINGS must remain [\"SENSEX\"] (zero code deleted); got: {bse_opts}"
    );
    for refused in ["\"BANKEX\"", "\"SENSEX50\""] {
        assert!(
            !bse_opts.contains(refused),
            "BSE_OPTION_INDEX_UNDERLYINGS must still refuse {refused}; got: {bse_opts}"
        );
    }

    const { assert!(MCX_MAJOR_FUTURE_UNDERLYINGS.len() == 20) };
    const { assert!(MCX_MAJOR_OPTION_UNDERLYINGS.len() == 10) };
    const { assert!(GIFTNIFTY_INDEX_SECURITY_ID == 5024) };

    let default_policy = UniverseSelectionPolicy::default();
    assert!(
        default_policy.is_default(),
        "UniverseSelectionPolicy::default().is_default() must be true"
    );

    // Anti-vacuity: flipping any Quote 73 flag moves off the Wave 52 default.
    let mut paused = default_policy;
    paused.subscribe_mcx = false;
    assert!(!paused.is_default());
    let mut all_exp = default_policy;
    all_exp.index_options_all_expiries = true;
    assert!(!all_exp.is_default());
}

#[test]
fn test_wave53_market_hours_global_atomic_switches_and_no_calendar_fallback() {
    use chrono::NaiveDate;
    use tickvault_common::constants::{
        MCX_ARRIVAL_GRACE_SECS, MCX_CLOSE_WINTER_SECS_OF_DAY_IST, TICK_PERSIST_END_SECS_OF_DAY_IST,
    };
    use tickvault_common::market_hours::{
        effective_fallback_persist_end_secs_ist, effective_session_close_secs_ist,
        effective_session_persist_end_secs_ist, installed_has_mcx_evening_session,
        mcx_subscription_enabled, nse_equities_subscription_enabled, set_mcx_subscription_enabled,
        set_nse_equities_subscription_enabled,
    };
    use tickvault_common::session_window::{
        mcx_close_secs_of_day_ist, mcx_persist_end_secs_of_day_ist,
    };

    struct RestoreSubscriptionFlags;
    impl Drop for RestoreSubscriptionFlags {
        fn drop(&mut self) {
            set_mcx_subscription_enabled(true);
            set_nse_equities_subscription_enabled(true);
        }
    }
    let _guard = RestoreSubscriptionFlags;

    let summer_wed = NaiveDate::from_ymd_opt(2026, 7, 15).expect("valid summer Wed");
    let winter_wed = NaiveDate::from_ymd_opt(2026, 12, 16).expect("valid winter Wed");
    let sat = NaiveDate::from_ymd_opt(2026, 7, 18).expect("valid Sat");

    // Defaults start enabled in a fresh integration test process.
    assert!(mcx_subscription_enabled());
    assert!(nse_equities_subscription_enabled());

    // Pausing MCX clears the real global AtomicBool and collapses evening/persist windows to NSE 15:45.
    set_mcx_subscription_enabled(false);
    assert!(!mcx_subscription_enabled());
    assert!(!installed_has_mcx_evening_session(summer_wed));
    assert!(!installed_has_mcx_evening_session(winter_wed));
    assert!(!installed_has_mcx_evening_session(sat));
    assert_eq!(
        effective_session_persist_end_secs_ist(summer_wed),
        TICK_PERSIST_END_SECS_OF_DAY_IST
    );
    assert_eq!(
        effective_session_persist_end_secs_ist(winter_wed),
        TICK_PERSIST_END_SECS_OF_DAY_IST
    );
    assert_eq!(
        effective_session_close_secs_ist(summer_wed),
        TICK_PERSIST_END_SECS_OF_DAY_IST
    );
    assert_eq!(
        effective_session_close_secs_ist(winter_wed),
        TICK_PERSIST_END_SECS_OF_DAY_IST
    );
    assert_eq!(
        effective_fallback_persist_end_secs_ist(),
        TICK_PERSIST_END_SECS_OF_DAY_IST
    );

    // Re-enabling MCX restores the real global AtomicBool and US-DST-aware evening/persist closes.
    set_mcx_subscription_enabled(true);
    assert!(mcx_subscription_enabled());
    assert!(installed_has_mcx_evening_session(summer_wed));
    assert!(installed_has_mcx_evening_session(winter_wed));
    assert!(!installed_has_mcx_evening_session(sat));
    assert_eq!(
        effective_session_persist_end_secs_ist(summer_wed),
        mcx_persist_end_secs_of_day_ist(summer_wed)
    );
    assert_eq!(
        effective_session_persist_end_secs_ist(winter_wed),
        mcx_persist_end_secs_of_day_ist(winter_wed)
    );
    assert_eq!(
        effective_session_close_secs_ist(summer_wed),
        mcx_close_secs_of_day_ist(summer_wed)
    );
    assert_eq!(
        effective_session_close_secs_ist(winter_wed),
        mcx_close_secs_of_day_ist(winter_wed)
    );
    assert_eq!(
        effective_fallback_persist_end_secs_ist(),
        MCX_CLOSE_WINTER_SECS_OF_DAY_IST + MCX_ARRIVAL_GRACE_SECS
    );

    // NSE equities global AtomicBool round-trips false -> true cleanly.
    set_nse_equities_subscription_enabled(false);
    assert!(!nse_equities_subscription_enabled());
    set_nse_equities_subscription_enabled(true);
    assert!(nse_equities_subscription_enabled());
}
