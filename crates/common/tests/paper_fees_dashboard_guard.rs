//! The two "Paper Profit" panels read only columns `order_leg_pnl` has, and
//! only SELECT (feature item 31, 2026-12-24).

use std::path::Path;

fn read(rel: &str) -> String {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(rel);
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("read {}: {e}", p.display()))
}

#[test]
fn paper_profit_panels_read_real_columns() {
    let src = read("crates/storage/src/order_leg_pnl_persistence.rs");
    let table = src
        .split("const ORDER_LEG_PNL_COLUMNS")
        .nth(1)
        .and_then(|s| s.split("];").next())
        .expect("the column list");
    let dash: serde_json::Value = serde_json::from_str(&read(
        "deploy/grafana-cloud/tickvault-operator-dashboard.json",
    ))
    .expect("json");
    let mut panels = 0;
    for panel in dash["panels"].as_array().expect("panels") {
        for target in panel["targets"].as_array().into_iter().flatten() {
            let Some(sql) = target["rawSql"].as_str() else {
                continue;
            };
            if !sql.contains("order_leg_pnl") {
                continue;
            }
            assert!(sql.starts_with("SELECT "), "{sql}");
            panels += 1;
            for col in [
                "security_id",
                "segment",
                "net_lots",
                "realized_pnl",
                "unrealized_pnl",
                "charges_day_paise",
                "exit_charges_est_paise",
                "net_pnl",
                "charges_status",
            ] {
                assert!(
                    table.contains(&format!("(\"{col}\"")),
                    "order_leg_pnl has no column {col}"
                );
            }
            for word in sql.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')) {
                let is_money_column = word.ends_with("_paise") || word.ends_with("_pnl");
                assert!(
                    !is_money_column
                        || word == "order_leg_pnl"
                        || table.contains(&format!("(\"{word}\"")),
                    "the panel reads `{word}`, which order_leg_pnl does not have"
                );
            }
        }
    }
    assert_eq!(panels, 2, "both paper profit panels must be there");
}
