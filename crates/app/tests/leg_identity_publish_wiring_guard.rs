//! The profit lines' option names have a publisher and a reader on the SAME
//! index. For four months main built an index nothing filled, so every row
//! read `unresolved` and no test noticed: the attach needs the network, so
//! the wiring is pinned by source here. Behaviour:
//! `leg_identity::tests::test_publish_leg_identities_*`.

fn production(src: &str) -> &str {
    src.split("\n#[cfg(test)]\nmod tests").next().unwrap_or(src)
}

#[test]
fn the_contract_attach_publishes_and_main_reads_the_shared_index() {
    let attach = production(include_str!("../src/dhan_contract_universe.rs"));
    assert_eq!(
        attach
            .matches("crate::leg_identity::publish_leg_identities(&named_rows, today_ymd)")
            .count(),
        1,
        "the contract attach must publish the option names"
    );
    let main = include_str!("../src/main.rs");
    let spawn = main
        .find("order_leg_pnl_boot::spawn_order_leg_pnl_capture(")
        .expect("main starts the leg P&L capture");
    let call = &main[spawn..];
    let call = &call[..call.find(");").expect("the call ends")];
    assert!(
        call.contains("leg_identity::shared_leg_identity_index()"),
        "main must hand the capture the index the attach fills: {call}"
    );
    assert!(!main.contains("new_shared_leg_identity_index"));
}
