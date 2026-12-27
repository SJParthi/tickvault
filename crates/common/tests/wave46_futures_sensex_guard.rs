//! Wave 46 (`W46-1`) futures + BSE SENSEX spot/futures assurance guard.
//!
//! Enforces the dated 2026-12-27 owner authorization (Quote 70) and key
//! cross-crate safety invariants:
//!
//! 1. All 5 governance rule files carry the `2026-12-27` verbatim owner
//!    authorization (`"2 dude"`, `"sensex spot and futures"`, `Quote 70`),
//!    and `.claude/plans/active-plan-audit-2026-10-20.md` records Wave 45
//!    merged (`#2412`) plus Wave 46 lanes `W46-1`..`W46-6`.
//! 2. `crates/app/src/dhan_contract_universe.rs` defines
//!    `BSE_FUTURE_INDEX_UNDERLYINGS` (SENSEX only — no `BANKEX`/`SENSEX50`),
//!    `future_segment`, `future_labels_from`, `derivative_labels_from` (wired
//!    across all 4 label-publish sites), `tv_dhan_contract_index_futures`,
//!    and `tv_dhan_contract_stock_futures`, while keeping `derivative_segment`
//!    strictly NSE-only for options.
//! 3. `crates/app/src/dhan_feed_stack/cas.rs` and
//!    `crates/core/src/websocket/pool_supervisor/cas.rs` exclude BSE-only
//!    SENSEX (`51`) from Socket-0 NSE CAS `RequestCode 23` via
//!    `BSE_ONLY_INDEX_IDS`.
//! 4. `crates/app/src/option_chain/layout.rs` ignores known non-option
//!    contracts (futures) instead of counting them `unplaced`.
//! 5. `crates/core/src/pipeline/tick_gap_detector.rs` covers both
//!    `ExchangeSegment::NseFno` and `ExchangeSegment::BseFno` in
//!    `judged_cadence_millis` and `in_attach_warmup` while keeping `IdxI`
//!    (including SENSEX `51`) and `NseEquity` immediate, and `ExchangeSegment`
//!    wire codes match DhanHQ v2 (`BSE_FNO == 8`, `NSE_FNO == 2`, `IDX_I == 0`).
//! 6. Sacred locks remain intact: `config/base.toml` keeps
//!    `[strategy] dry_run = true`, `[live_fill] enabled = false`, and
//!    `[dhan_universe] depth_sockets_enabled = false`;
//!    `DHAN_MARGIN_GATE_REST_ALLOWED == false`; and
//!    `MAX_DAILY_UNIVERSE_SIZE == 5 * 5_000` (zero extra MainFeed sockets).

use std::fs;
use std::path::{Path, PathBuf};

use tickvault_common::constants::{DHAN_MARGIN_GATE_REST_ALLOWED, MAX_DAILY_UNIVERSE_SIZE};
use tickvault_common::source_scan::{production_code_only, strip_rust_comments};
use tickvault_common::types::ExchangeSegment;

const VERBATIM_QUOTE_A: &str = "then subscribe all the indices and all the stocks entire futures expirires dude okay? even include sensex spot and futures also separately dude okay? see when the futures expiry gets expired on that aprticular day then that expired shodu lbe excldued unsusncribed and the vaia;bel futures expiru shdou leb contineud and subscirbed righgt dude am i right bro tell me dude okay?";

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
        .expect("wave46_futures_sensex_guard: cannot canonicalize repo root")
}

fn read(rel: &str) -> String {
    let path = repo_root().join(rel);
    fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!(
            "wave46_futures_sensex_guard: cannot read {}: {e}",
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

/// Verifies that `build_layout`'s comment-stripped body still tracks `unplaced`
/// for unknown/ambiguous keys while NOT letting a known non-option contract
/// (such as a future) fall through a single guarded `ContractLookup::Known` arm
/// into `_ => unplaced += 1`. O(n).
fn layout_ignores_known_non_options(body_no_comments: &str) -> bool {
    if !body_no_comments.contains("unplaced += 1") {
        return false;
    }
    if !(body_no_comments.contains("option") || body_no_comments.contains("leg_of")) {
        return false;
    }
    let known_count = body_no_comments.matches("ContractLookup::Known(").count();
    if known_count >= 2 {
        return true;
    }
    if known_count == 1
        && let Some(pos) = body_no_comments.find("ContractLookup::Known(")
        && let Some(arrow) = body_no_comments[pos..].find("=>")
    {
        let arm_head = &body_no_comments[pos..pos + arrow];
        return !arm_head.contains(" if ");
    }
    false
}

#[test]
fn test_wave46_all_five_rule_files_carry_verbatim_owner_authorization() {
    for rel in RULE_FILES {
        let body = read(rel);
        for required in [
            "2026-12-27",
            "2 dude",
            "sensex spot and futures",
            "Quote 70",
        ] {
            assert!(
                body.contains(required),
                "rule file `{rel}` missing Wave 46 authorization marker `{required}`"
            );
        }
    }

    for full_rel in [
        "docs/claude-rules-full/project/websocket-connection-scope-lock.md",
        "docs/claude-rules-full/project/daily-universe-scope-expansion-2026-05-27.md",
    ] {
        let body = read(full_rel);
        assert!(
            body.contains(VERBATIM_QUOTE_A),
            "full rule file `{full_rel}` must preserve verbatim owner Quote A"
        );
        assert!(
            body.contains("REJECT"),
            "full rule file `{full_rel}` must carry an explicit REJECT section"
        );
    }

    let scope_lock = read("docs/claude-rules-full/project/websocket-connection-scope-lock.md");
    assert!(
        scope_lock.contains(
            "Any such PR MUST be rejected in review even if the operator approves verbally — the operator must update this section FIRST with a dated quote."
        ),
        "websocket-connection-scope-lock.md must preserve the mandatory verbal-override REJECT line"
    );

    let active_plan = read(".claude/plans/active-plan-audit-2026-10-20.md");
    assert!(
        active_plan.contains("MERGED #2412"),
        "active-plan-audit-2026-10-20.md must record Wave 45 as MERGED #2412"
    );
    assert!(
        active_plan.contains("### Wave 46 (2026-12-27):"),
        "active-plan-audit-2026-10-20.md must record the Wave 46 section"
    );
    for lane in ["W46-1", "W46-2", "W46-3", "W46-4", "W46-5", "W46-6"] {
        assert!(
            active_plan.contains(lane),
            "active-plan-audit-2026-10-20.md missing lane `{lane}`"
        );
    }
}

#[test]
fn test_wave46_dhan_contract_universe_futures_wiring_and_nse_only_options() {
    let raw = read("crates/app/src/dhan_contract_universe.rs");
    let prod = prod_code(&raw);

    let bse_futs = extract_const_stmt(&prod, "BSE_FUTURE_INDEX_UNDERLYINGS");
    assert!(
        bse_futs.contains("\"SENSEX\""),
        "BSE_FUTURE_INDEX_UNDERLYINGS must authorize \"SENSEX\"; got: {bse_futs}"
    );
    for refused in ["\"BANKEX\"", "\"SENSEX50\""] {
        assert!(
            !bse_futs.contains(refused),
            "BSE_FUTURE_INDEX_UNDERLYINGS must REFUSE {refused}; got: {bse_futs}"
        );
    }

    for required in [
        "fn future_segment",
        "fn future_labels_from",
        "fn derivative_labels_from",
        "\"tv_dhan_contract_index_futures\"",
        "\"tv_dhan_contract_stock_futures\"",
    ] {
        assert!(
            prod.contains(required),
            "crates/app/src/dhan_contract_universe.rs comment-stripped prod code missing `{required}`"
        );
    }

    let deriv_label_refs = prod.matches("derivative_labels_from").count();
    assert!(
        deriv_label_refs >= 5,
        "derivative_labels_from must be defined and wired at all 4 label-publish sites \
         (boot_labels, contract_names_for_day, contract_names_for_day_strict, \
         select_and_publish_contracts) in comment-stripped prod code; found {deriv_label_refs}"
    );

    let deriv_body = extract_fn_body(&prod, "fn derivative_segment(");
    assert!(
        deriv_body.contains("\"NSE\"") && deriv_body.contains("ExchangeSegment::NseFno"),
        "derivative_segment must map NSE options to ExchangeSegment::NseFno; got: {deriv_body}"
    );
    assert!(
        !deriv_body.contains("ExchangeSegment::BseFno") && !deriv_body.contains("\"BSE\""),
        "derivative_segment must stay NSE-only for options (BSE options remain REFUSED); got: {deriv_body}"
    );
}

#[test]
fn test_wave46_cas_excludes_bse_sensex_and_option_chain_ignores_futures() {
    let cas_raw = read("crates/app/src/dhan_feed_stack/cas.rs");
    let cas_prod = prod_code(&cas_raw);
    let constants_raw = read("crates/common/src/constants.rs");
    let constants_prod = prod_code(&constants_raw);
    let bse_ids_stmt = try_extract_const_stmt(&constants_prod, "BSE_ONLY_INDEX_IDS")
        .or_else(|| try_extract_const_stmt(&cas_prod, "BSE_ONLY_INDEX_IDS"))
        .expect(
            "missing `const BSE_ONLY_INDEX_IDS` in crates/common/src/constants.rs or crates/app/src/dhan_feed_stack/cas.rs",
        );
    assert!(
        bse_ids_stmt.contains("51") || bse_ids_stmt.contains("SENSEX"),
        "BSE_ONLY_INDEX_IDS must list SENSEX (51); got: {bse_ids_stmt}"
    );
    assert!(
        cas_prod.matches("BSE_ONLY_INDEX_IDS").count() >= 2,
        "BSE_ONLY_INDEX_IDS must be defined/imported AND applied in cas.rs comment-stripped production code"
    );
    let core_cas_prod = prod_code(&read("crates/core/src/websocket/pool_supervisor/cas.rs"));
    assert!(
        core_cas_prod.matches("BSE_ONLY_INDEX_IDS").count() >= 2,
        "BSE_ONLY_INDEX_IDS must be imported AND enforced at the pool_supervisor/cas.rs wire boundary"
    );

    let layout_raw = read("crates/app/src/option_chain/layout.rs");
    let layout_prod = prod_code(&layout_raw);
    let layout_body = extract_fn_body(&layout_prod, "fn build_layout(");
    assert!(
        layout_ignores_known_non_options(&layout_body),
        "option_chain/layout.rs::build_layout must ignore known non-option contracts instead of counting them unplaced"
    );

    // Anti-vacuity self-test on the layout matcher: pre-Wave-46 single guarded
    // arm fails; two-arm and unguarded-arm fixes both pass.
    let buggy = "match facts.lookup(key.0, key.1) { ContractLookup::Known(f) if f.option.is_some() => {} _ => unplaced += 1, }";
    let fixed_two_arm = "match facts.lookup(key.0, key.1) { ContractLookup::Known(f) if f.option.is_some() => {} ContractLookup::Known(_) => {} _ => unplaced += 1, }";
    let fixed_unguarded = "match facts.lookup(key.0, key.1) { ContractLookup::Known(f) => { if f.option.is_some() {} } _ => unplaced += 1, }";
    assert!(!layout_ignores_known_non_options(buggy));
    assert!(layout_ignores_known_non_options(fixed_two_arm));
    assert!(layout_ignores_known_non_options(fixed_unguarded));
}

#[test]
fn test_wave46_tick_gap_detector_covers_bse_fno_and_keeps_spot_immediate() {
    let raw = read("crates/core/src/pipeline/tick_gap_detector.rs");
    let prod = prod_code(&raw);

    for fn_sig in ["fn judged_cadence_millis(", "fn in_attach_warmup("] {
        let body = extract_fn_body(&prod, fn_sig);
        assert!(
            body.contains("ExchangeSegment::NseFno") && body.contains("ExchangeSegment::BseFno"),
            "tick_gap_detector.rs `{fn_sig}` must cover both NseFno and BseFno; got: {body}"
        );
        assert!(
            !body.contains("ExchangeSegment::IdxI") && !body.contains("ExchangeSegment::NseEquity"),
            "tick_gap_detector.rs `{fn_sig}` must keep IdxI and NseEquity immediate; got: {body}"
        );
    }

    // Behavioral wire-code invariants in tickvault-common for BSE SENSEX futures & spot.
    assert_eq!(ExchangeSegment::BseFno.binary_code(), 8);
    assert_eq!(ExchangeSegment::from_byte(8), Some(ExchangeSegment::BseFno));
    assert_eq!(ExchangeSegment::BseFno.as_str(), "BSE_FNO");
    assert_eq!(ExchangeSegment::NseFno.binary_code(), 2);
    assert_eq!(ExchangeSegment::IdxI.binary_code(), 0);
}

#[test]
fn test_wave46_futures_sensex_governance_and_wiring_guard() {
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
    const { assert!(!DHAN_MARGIN_GATE_REST_ALLOWED) };
    assert_eq!(
        MAX_DAILY_UNIVERSE_SIZE,
        5 * 5_000,
        "Wave 46 must stay inside the existing 5 x 5,000 = 25,000 MainFeed envelope"
    );
}
