//! RETIRED (PR-C3, 2026-07-14 — Dhan instrument-chain deletion, operator
//! retirement directive 2026-07-13 per websocket-connection-scope-lock.md
//! "2026-07-13 Amendment" §B; Q3: "hereafter no Dhan instrument
//! download/parsing").
//!
//! This suite pinned the §31 NTM-union subscription contract (the
//! niftyindices constituent resolve → Dhan NSE-EQ union, the 2% dangling
//! tolerance, the role tagging) against the now-DELETED
//! `constituent_resolver` / `daily_universe` / `market_open_self_test`
//! integration surface. The §31/§31.1 NTM contract itself LIVES ON on the
//! GROWW side (the watch build consumes the niftyindices CSV via its own
//! hardened client — `build_isin_token_map` in `feed/groww/instruments.rs`,
//! with its own tests).

#[test]
fn ntm_subscription_contract_suite_retired_with_the_dhan_instrument_chain() {
    // Tombstone: verify the retired Dhan constituent_resolver / daily_universe modules stay deleted.
    let core_src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    assert!(
        !core_src
            .join("instruments/constituent_resolver.rs")
            .exists(),
        "retired constituent_resolver.rs must stay deleted"
    );
    assert!(
        !core_src.join("instruments/daily_universe.rs").exists(),
        "retired daily_universe.rs must stay deleted"
    );
}
