//! Wave 52 (`W52-4`) BSE SENSEX nearest-weekly ATM ±25 options (`BSE_FNO`)
//! governance and scope assurance guard.
//!
//! Enforces the dated 2026-12-29 owner authorization (Quote 72) and key
//! cross-crate safety invariants:
//!
//! 1. All 5 governance rule files carry `"2026-12-29"`, `"Quote 72"`,
//!    `"SENSEX"`, `"BSE_FNO"`, and explicit refusal of `"BANKEX"` /
//!    `"SENSEX50"`; the full rule files preserve verbatim Quote 72 and
//!    explicit `REJECT` boundaries (plus the mandatory verbal-override line);
//!    and `.claude/plans/active-plan-audit-2026-10-20.md` records
//!    `MERGED #2425`, `MERGED #2426`, `MERGED #2427`, `MERGED #2428`, and
//!    `### Wave 52 (2026-12-29):` with lanes `W52-1`..`W52-5`.
//! 2. `crates/app/src/dhan_contract_universe.rs` defines
//!    `BSE_OPTION_INDEX_UNDERLYINGS` (`["SENSEX"]` ONLY — no `BANKEX`/
//!    `SENSEX50`), `SENSEX_OPTION_ATM_STRIKES_EACH_SIDE == 25`, and
//!    `authorized_equity_index_option_segment` (wired in production code),
//!    while keeping `derivative_segment` strictly NSE-only and
//!    `FULL_CHAIN_INDEX_UNDERLYINGS` locked to 2 entries (`NIFTY`,
//!    `BANKNIFTY`).
//! 3. `crates/app/src/dhan_depth_universe.rs` (`segment_supports_depth`) and
//!    `crates/core/src/websocket/subscription_builder.rs`
//!    (`validate_depth_segment`) continue refusing `ExchangeSegment::BseFno`
//!    (Dhan NSE-only depth vendor limit), while `MAX_DAILY_UNIVERSE_SIZE ==
//!    25_000` (`5 * 5_000` MainFeed cap, zero extra sockets),
//!    `DHAN_MARGIN_GATE_REST_ALLOWED == false`,
//!    `TICK_PERSIST_END_SECS_OF_DAY_IST == 56_700`, and `config/{base,production}.toml`
//!    sacred locks (`dry_run = true`, `[live_fill] enabled = false`,
//!    `depth_sockets_enabled = false`) stay intact.

use std::fs;
use std::path::{Path, PathBuf};

use tickvault_common::constants::{
    DHAN_MARGIN_GATE_REST_ALLOWED, MAX_DAILY_UNIVERSE_SIZE,
    MAX_INSTRUMENTS_PER_WEBSOCKET_CONNECTION, MAX_WEBSOCKET_CONNECTIONS,
    STOCK_OPTION_ATM_STRIKES_EACH_SIDE, TICK_PERSIST_END_SECS_OF_DAY_IST,
};
use tickvault_common::source_scan::{production_code_only, strip_rust_comments};
use tickvault_common::types::ExchangeSegment;

const VERBATIM_QUOTE_72: &str = "Please record the SENSEX calls and puts as well, from the next trading day on. Only the nearest weekly expiry, the strike next to the price and 25 strikes on each side, call and put (about 102 contracts, segment BSE_FNO), with the same candles, prices and seconds in the bucket as the NIFTY options have. This widens my own words of 15 and 20 August 2026 (options only of NIFTY and BANKNIFTY in full, NSE alone) for SENSEX alone. BANKEX, SENSEX50 and the shares of BSE stay out. The 25,000 places are full, so let the strikes of the commodity options shrink for it (now 14 on each side, about 3 fewer). Places in the code: derivative_segment and FULL_CHAIN_INDEX_UNDERLYINGS in crates/app/src/dhan_contract_universe.rs, and the refusals of BSE options in expiry_scope_check.rs and option_chain/layout.rs. Never deploy it during market hours, nor while the export runs (from 00:01).";

const RULE_FILES: [&str; 5] = [
    "docs/claude-rules-full/project/websocket-connection-scope-lock.md",
    ".claude/rules/project/websocket-connection-scope-lock.md",
    "docs/claude-rules-full/project/daily-universe-scope-expansion-2026-05-27.md",
    ".claude/rules/project/daily-universe-scope-expansion-2026-05-27.md",
    "docs/claude-rules-full/project/operator-charter-forever.md",
];

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("wave52_sensex_options_guard: cannot canonicalize repo root")
}

fn read(rel: &str) -> String {
    let path = repo_root().join(rel);
    fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!(
            "wave52_sensex_options_guard: cannot read {}: {e}",
            path.display()
        )
    })
}

/// Returns comment-stripped production code of a Rust source file via
/// `tickvault_common::source_scan::{production_code_only, strip_rust_comments}`,
/// so neither inline `#[cfg(test)]` modules nor line/doc/block comments can
/// satisfy a guard. O(n).
fn prod_code(src: &str) -> String {
    strip_rust_comments(&production_code_only(src))
}

/// Extracts the brace-balanced body of the first function matching `sig_needle`
/// (e.g. `"fn derivative_segment("`). O(n).
fn extract_fn_body(src: &str, sig_needle: &str) -> String {
    let start = src
        .find(sig_needle)
        .unwrap_or_else(|| panic!("missing function signature `{sig_needle}`"));
    let rest = &src[start..];
    let bytes = rest.as_bytes();
    let mut i = 0;
    let mut depth = 0_usize;
    let mut body_start = None;
    let mut in_str = false;
    let mut escaped = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_str {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'"' {
            in_str = true;
            i += 1;
            continue;
        }
        if b == b'\'' {
            if i + 3 < bytes.len() && bytes[i + 1] == b'\\' && bytes[i + 3] == b'\'' {
                i += 4;
                continue;
            }
            if i + 2 < bytes.len() && bytes[i + 2] == b'\'' {
                i += 3;
                continue;
            }
        }
        if b == b'{' {
            if body_start.is_none() {
                body_start = Some(i);
            }
            depth += 1;
        } else if b == b'}'
            && let Some(open) = body_start
        {
            depth -= 1;
            if depth == 0 {
                return rest[open..=i].to_owned();
            }
        }
        i += 1;
    }
    panic!("unclosed function body for `{sig_needle}`");
}

/// Attempts to extract a `const <name>: <ty> = <expr>;` declaration from `src`
/// respecting identifier boundaries. O(n).
fn try_extract_const_stmt(src: &str, name: &str) -> Option<String> {
    let needle = format!("const {name}");
    let mut search_from = 0;
    let start = loop {
        let rel = src[search_from..].find(&needle)?;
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
    let eq = rest.find('=')?;
    let end = rest[eq..].find(';').map(|rel| eq + rel)?;
    Some(rest[..=end].to_owned())
}

/// Extracts a `const <name>: <ty> = <expr>;` declaration from `src`. O(n).
fn extract_const_stmt(src: &str, name: &str) -> String {
    try_extract_const_stmt(src, name)
        .unwrap_or_else(|| panic!("missing or unterminated constant `const {name}`"))
}

#[test]
fn test_wave52_all_five_rule_files_and_active_plan_carry_quote72_authorization() {
    for rel in RULE_FILES {
        let body = read(rel);
        for required in [
            "2026-12-29",
            "Quote 72",
            "SENSEX",
            "BSE_FNO",
            "BANKEX",
            "SENSEX50",
            "25,000",
            "00:01",
        ] {
            assert!(
                body.contains(required),
                "rule file `{rel}` missing Wave 52 Quote 72 marker `{required}`"
            );
        }
    }

    for full_rel in [
        "docs/claude-rules-full/project/websocket-connection-scope-lock.md",
        "docs/claude-rules-full/project/daily-universe-scope-expansion-2026-05-27.md",
        "docs/claude-rules-full/project/operator-charter-forever.md",
    ] {
        let body = read(full_rel);
        assert!(
            body.contains(VERBATIM_QUOTE_72),
            "full rule file `{full_rel}` must preserve verbatim owner Quote 72"
        );
    }

    let daily_full =
        read("docs/claude-rules-full/project/daily-universe-scope-expansion-2026-05-27.md");
    assert!(
        daily_full.contains("What violates Quote 72 (REJECT)"),
        "daily-universe-scope-expansion-2026-05-27.md must carry an explicit Quote 72 REJECT section"
    );

    let scope_lock = read("docs/claude-rules-full/project/websocket-connection-scope-lock.md");
    assert!(
        scope_lock.contains("## 2026-12-29") && scope_lock.contains("**REJECT:**"),
        "websocket-connection-scope-lock.md must carry the dated 2026-12-29 section and REJECT block"
    );
    assert!(
        scope_lock.contains(
            "Any such PR MUST be rejected in review even if the operator approves verbally \u{2014} the operator must update this section FIRST with a dated quote."
        ),
        "websocket-connection-scope-lock.md must preserve the mandatory verbal-override REJECT line"
    );

    let active_plan = read(".claude/plans/active-plan-audit-2026-10-20.md");
    for required in [
        "MERGED #2425",
        "MERGED #2426",
        "MERGED #2427",
        "MERGED #2428",
        "### Wave 52 (2026-12-29):",
        "Quote 72",
        "W52-1",
        "W52-2",
        "W52-3",
        "W52-4",
        "W52-5",
    ] {
        assert!(
            active_plan.contains(required),
            "active-plan-audit-2026-10-20.md missing required Wave 52 / merged-ledger marker `{required}`"
        );
    }
    assert!(
        active_plan.contains(VERBATIM_QUOTE_72),
        "active-plan-audit-2026-10-20.md must preserve verbatim owner Quote 72"
    );
}

#[test]
fn test_wave52_dhan_contract_universe_sensex_options_wiring_and_refusals() {
    let raw = read("crates/app/src/dhan_contract_universe.rs");
    let prod = prod_code(&raw);

    let bse_opts = extract_const_stmt(&prod, "BSE_OPTION_INDEX_UNDERLYINGS");
    assert!(
        bse_opts.contains("\"SENSEX\""),
        "BSE_OPTION_INDEX_UNDERLYINGS must authorize \"SENSEX\"; got: {bse_opts}"
    );
    for refused in ["\"BANKEX\"", "\"SENSEX50\""] {
        assert!(
            !bse_opts.contains(refused),
            "BSE_OPTION_INDEX_UNDERLYINGS must REFUSE {refused}; got: {bse_opts}"
        );
    }

    const { assert!(STOCK_OPTION_ATM_STRIKES_EACH_SIDE == 25) };
    let sensex_strikes = extract_const_stmt(&prod, "SENSEX_OPTION_ATM_STRIKES_EACH_SIDE");
    let rhs = sensex_strikes
        .split_once('=')
        .map(|(_, v)| v.trim().trim_end_matches(';').trim())
        .unwrap_or("");
    assert!(
        matches!(
            rhs,
            "25" | "25_usize" | "25usize" | "STOCK_OPTION_ATM_STRIKES_EACH_SIDE"
        ),
        "SENSEX_OPTION_ATM_STRIKES_EACH_SIDE must be pinned to 25 (ATM +/-25, up to 102 contracts); got: {sensex_strikes}"
    );
    assert!(
        prod.matches("unpriced_sensex_opt_reserve").count() >= 2,
        "unpriced_sensex_opt_reserve must be computed and applied ahead of Tier-4 MCX in comment-stripped prod code"
    );

    let auth_fn_body = extract_fn_body(&prod, "fn authorized_equity_index_option_segment(");
    assert!(
        auth_fn_body.contains("BSE_OPTION_INDEX_UNDERLYINGS")
            && auth_fn_body.contains("ExchangeSegment::BseFno"),
        "authorized_equity_index_option_segment must gate BSE_FNO options through BSE_OPTION_INDEX_UNDERLYINGS; got: {auth_fn_body}"
    );
    assert!(
        auth_fn_body.contains("derivative_segment")
            || auth_fn_body.contains("ExchangeSegment::NseFno"),
        "authorized_equity_index_option_segment must preserve NSE_FNO routing; got: {auth_fn_body}"
    );
    for refused in ["\"BANKEX\"", "\"SENSEX50\""] {
        assert!(
            !auth_fn_body.contains(refused),
            "authorized_equity_index_option_segment must never admit {refused}; got: {auth_fn_body}"
        );
    }
    assert!(
        prod.matches("authorized_equity_index_option_segment")
            .count()
            >= 2,
        "authorized_equity_index_option_segment must be defined AND wired in comment-stripped prod code"
    );

    // `derivative_segment` MUST remain strictly NSE-only (Quote 72 widens SENSEX
    // exclusively via `authorized_equity_index_option_segment`).
    let deriv_body = extract_fn_body(&prod, "fn derivative_segment(");
    assert!(
        deriv_body.contains("\"NSE\"") && deriv_body.contains("ExchangeSegment::NseFno"),
        "derivative_segment must map NSE options to ExchangeSegment::NseFno; got: {deriv_body}"
    );
    assert!(
        !deriv_body.contains("ExchangeSegment::BseFno") && !deriv_body.contains("\"BSE\""),
        "derivative_segment must remain strictly NSE-only; got: {deriv_body}"
    );

    // `FULL_CHAIN_INDEX_UNDERLYINGS` MUST remain locked to 2 NSE full-chain indices.
    let full_chain = extract_const_stmt(&prod, "FULL_CHAIN_INDEX_UNDERLYINGS");
    assert!(
        full_chain.contains("[&str; 2]")
            && full_chain.contains("\"NIFTY\"")
            && full_chain.contains("\"BANKNIFTY\""),
        "FULL_CHAIN_INDEX_UNDERLYINGS must remain arity 2 (NIFTY, BANKNIFTY); got: {full_chain}"
    );
    for forbidden in ["\"SENSEX\"", "\"BANKEX\"", "\"SENSEX50\""] {
        assert!(
            !full_chain.contains(forbidden),
            "FULL_CHAIN_INDEX_UNDERLYINGS must NOT include {forbidden} (SENSEX is ATM +/-25 only); got: {full_chain}"
        );
    }
}

#[test]
fn test_wave52_depth_universe_still_refuses_bse_fno_and_sacred_locks_hold() {
    // Depth-20 / depth-200 remain strictly NSE-only (Dhan vendor limit: BSE_FNO refused).
    let depth_raw = read("crates/app/src/dhan_depth_universe.rs");
    let depth_prod = prod_code(&depth_raw);
    let depth_fn_body = extract_fn_body(&depth_prod, "fn segment_supports_depth(");
    assert!(
        depth_fn_body.contains("ExchangeSegment::NseEquity")
            && depth_fn_body.contains("ExchangeSegment::NseFno"),
        "dhan_depth_universe.rs::segment_supports_depth must support NseEquity and NseFno; got: {depth_fn_body}"
    );
    for refused in [
        "ExchangeSegment::BseFno",
        "ExchangeSegment::BseEquity",
        "ExchangeSegment::McxComm",
    ] {
        assert!(
            !depth_fn_body.contains(refused),
            "dhan_depth_universe.rs::segment_supports_depth must REFUSE {refused}; got: {depth_fn_body}"
        );
    }

    let sub_builder_raw = read("crates/core/src/websocket/subscription_builder.rs");
    let sub_builder_prod = prod_code(&sub_builder_raw);
    let validate_depth_body = extract_fn_body(&sub_builder_prod, "fn validate_depth_segment(");
    assert!(
        validate_depth_body.contains("ExchangeSegment::NseEquity")
            && validate_depth_body.contains("ExchangeSegment::NseFno")
            && !validate_depth_body.contains("ExchangeSegment::BseFno"),
        "subscription_builder.rs::validate_depth_segment must continue refusing BseFno; got: {validate_depth_body}"
    );

    // Wire-code and compile-time envelope/safety invariants.
    assert_eq!(ExchangeSegment::BseFno.binary_code(), 8);
    assert_eq!(ExchangeSegment::from_byte(8), Some(ExchangeSegment::BseFno));
    assert_eq!(ExchangeSegment::BseFno.as_str(), "BSE_FNO");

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
    const { assert!(TICK_PERSIST_END_SECS_OF_DAY_IST == 56_700) };

    // Sacred config locks in base.toml and production.toml.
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
}
