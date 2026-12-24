//! Rows of the checked day that disk pressure moved off the box.
//!
//! When the disk is short the archiver copies some of today's hours to the
//! cold bucket and drops them here, so the hot count alone reads short on
//! exactly the busiest days. The archive receipt carries how many rows it
//! copied. This adds those rows back for a partition that is GONE from the
//! table, so the day can still be judged.
//!
//! Anything unclear answers `None`, and the check stays `unverified`:
//! - a receipt or a partition listing that cannot be read;
//! - a partition dropped twice, or dropped and present again (late rows
//!   re-created it, and may repeat archived ones);
//! - a dropped partition with no verified row count.
//!
//! Honest limit: a receipt counts the rows of EVERY feed in the partition,
//! while the check counts Dhan rows. Only the Dhan writer fills these tables
//! today. Another feed's rows could only push the total ABOVE the accepted
//! count, and [`classify_with_archive`] reads that as `unverified`, never as
//! a mismatch.

use std::collections::{BTreeMap, BTreeSet};

use chrono::NaiveDate;
use serde_json::Value;
use tickvault_common::config::QuestDbConfig;

use super::{ConservationInputs, ConservationVerdict, TICK_COUNT_TABLES, classify, read_query};

/// `reason` of an exact match that needed the archive receipts.
pub const EXACT_WITH_ARCHIVE_REASON: &str = "exact_with_archive";

/// `reason` when hot plus archived rows exceed the accepted ones.
pub const ARCHIVED_COUNT_UNCLEAR_REASON: &str = "archived_count_unclear";

/// Every receipt of the day's `ticks` and `tick_quotes` partitions, oldest
/// first. The lower `ts` bound prunes; there is no upper one, because a
/// partition can be archived on a later day. Pure.
fn receipts_sql(day: NaiveDate) -> String {
    format!(
        "select table_name, partition_name, outcome, rows_archived \
         from partition_archive_audit \
         where ts >= '{day}T00:00:00.000000Z' and table_name in ('ticks','tick_quotes') \
         and partition_name like '{day}%' and outcome in ('verified','dropped') order by ts"
    )
}

/// The partitions of `table` still on the box for `day`. Pure.
fn live_partitions_sql(table: &str, day: NaiveDate) -> String {
    format!("select name from table_partitions('{table}') where name like '{day}%'")
}

/// The `/exec` reply's rows, `None` on any other shape.
fn dataset(body: &str) -> Option<Vec<Vec<Value>>> {
    let mut reply: Value = serde_json::from_str(body).ok()?;
    serde_json::from_value(reply.get_mut("dataset")?.take()).ok()
}

/// What the receipts say about one partition.
#[derive(Default)]
struct Receipt {
    verified_rows: Option<u64>,
    drops: u32,
}

/// Rows that left the box, or `None` when that cannot be told. `live` holds
/// the partitions still present, per table of [`TICK_COUNT_TABLES`]. Pure,
/// O(receipts log receipts).
fn rows_moved_off_box(receipts: &str, live: &[BTreeSet<String>; 2]) -> Option<u64> {
    let mut seen: BTreeMap<(usize, String), Receipt> = BTreeMap::new();
    for row in dataset(receipts)? {
        let [table, partition, outcome, rows] = row.as_slice() else {
            return None;
        };
        let table = table.as_str()?;
        let slot = TICK_COUNT_TABLES.iter().position(|&t| t == table)?;
        let receipt = seen
            .entry((slot, partition.as_str()?.to_string()))
            .or_default();
        match outcome.as_str()? {
            // The newest verified copy is the one its drop relied on.
            "verified" => receipt.verified_rows = Some(u64::try_from(rows.as_i64()?).ok()?),
            "dropped" => receipt.drops = receipt.drops.saturating_add(1),
            _ => return None,
        }
    }
    let mut moved = 0_u64;
    for ((slot, partition), receipt) in seen {
        match (live.get(slot)?.contains(&partition), receipt.drops) {
            // Copied but still here: the hot count already holds its rows.
            (true, 0) => {}
            // Gone. The drop's own receipt can be missing; the verified one
            // is always written before the drop.
            (false, 0 | 1) => moved = moved.checked_add(receipt.verified_rows?)?,
            _ => return None,
        }
    }
    Some(moved)
}

/// Reads the receipts and the partitions still present. Cold, three queries,
/// only on a day with a verified archive receipt.
pub(super) async fn moved_rows(day: NaiveDate, questdb: &QuestDbConfig) -> Option<u64> {
    let receipts = read_query(&receipts_sql(day), questdb).await?;
    dataset(&receipts)?.first().filter(|row| row.len() == 4)?;
    let mut live: [BTreeSet<String>; 2] = Default::default();
    for (names, table) in live.iter_mut().zip(TICK_COUNT_TABLES) {
        for row in dataset(&read_query(&live_partitions_sql(table, day), questdb).await?)? {
            names.insert(row.first()?.as_str()?.to_string());
        }
    }
    rows_moved_off_box(&receipts, &live)
}

/// [`classify`] for a count whose `db_rows` already includes archived rows.
/// Pure, O(1).
pub(super) const fn classify_with_archive(
    i: ConservationInputs,
) -> (ConservationVerdict, &'static str) {
    match classify(i) {
        (ConservationVerdict::Match, _) => (ConservationVerdict::Match, EXACT_WITH_ARCHIVE_REASON),
        // More rows than accepted: another feed's rows, or a copy counted
        // twice. Not proof that anything is wrong.
        (ConservationVerdict::Mismatch, _) if matches!(i.db_rows, Some(db) if db > i.accepted_rows) => {
            (
                ConservationVerdict::Unverified,
                ARCHIVED_COUNT_UNCLEAR_REASON,
            )
        }
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, 24).expect("date")
    }

    fn live(ticks: &[&str], quotes: &[&str]) -> [BTreeSet<String>; 2] {
        [ticks, quotes].map(|names| names.iter().map(|n| (*n).to_string()).collect())
    }

    fn receipts(rows: &[(&str, &str, &str, i64)]) -> String {
        serde_json::json!({ "dataset": rows }).to_string()
    }

    #[test]
    fn test_moved_rows_sql_names_the_partition_day_and_never_caps_the_receipt_time() {
        let sql = receipts_sql(day());
        assert!(sql.contains("partition_name like '2026-12-24%'"));
        assert!(sql.contains("ts >= '2026-12-24T00:00:00.000000Z'"));
        assert!(!sql.contains("ts <"));
        assert_eq!(
            live_partitions_sql("tick_quotes", day()),
            "select name from table_partitions('tick_quotes') where name like '2026-12-24%'"
        );
    }

    #[test]
    fn test_rows_moved_off_box_adds_only_partitions_that_are_gone() {
        let body = receipts(&[
            ("tick_quotes", "2026-12-24T09", "verified", 700),
            ("tick_quotes", "2026-12-24T09", "dropped", 700),
            // Copied, not dropped: still counted in the table.
            ("tick_quotes", "2026-12-24T10", "verified", 50),
            // Gone, its drop receipt lost.
            ("ticks", "2026-12-24T09", "verified", 30),
        ]);
        let live = live(&["2026-12-24T10"], &["2026-12-24T10", "2026-12-24T11"]);
        assert_eq!(rows_moved_off_box(&body, &live), Some(730));
        assert_eq!(rows_moved_off_box(&receipts(&[]), &live), Some(0));
    }

    #[test]
    fn test_rows_moved_off_box_is_unknown_for_a_recreated_partition_or_a_bad_reply() {
        let hour = "2026-12-24T09";
        let dropped_once = [
            ("ticks", hour, "verified", 30),
            ("ticks", hour, "dropped", 30),
        ];
        let dropped_twice = [dropped_once, dropped_once].concat();
        assert_eq!(
            rows_moved_off_box(&receipts(&dropped_once), &live(&[hour], &[])),
            None,
            "late rows re-created the partition"
        );
        assert_eq!(
            rows_moved_off_box(&receipts(&dropped_twice), &live(&[], &[])),
            None
        );
        for bad in [
            receipts(&[("ticks", hour, "dropped", 30)]),
            receipts(&[("ticks", hour, "verified", -1)]),
            receipts(&[("market_depth", hour, "verified", 1)]),
            r#"{"dataset":[[1]]}"#.to_string(),
            r#"{"error":"x"}"#.to_string(),
            "not json".to_string(),
        ] {
            assert_eq!(
                rows_moved_off_box(&bad, &live(&[], &[])),
                None,
                "{bad}: nothing is guessed"
            );
        }
    }

    #[test]
    fn test_classify_with_archive_never_calls_an_excess_a_mismatch() {
        let of = |accepted, not_landed, db| {
            classify_with_archive(ConservationInputs {
                accepted_rows: accepted,
                not_landed_rows: not_landed,
                db_rows: Some(db),
                full_coverage: true,
            })
        };
        assert_eq!(
            of(1_000, 0, 1_000),
            (ConservationVerdict::Match, EXACT_WITH_ARCHIVE_REASON)
        );
        assert_eq!(
            of(1_000, 0, 1_001),
            (
                ConservationVerdict::Unverified,
                ARCHIVED_COUNT_UNCLEAR_REASON
            )
        );
        assert_eq!(
            of(1_000, 0, 999),
            (ConservationVerdict::Mismatch, "unexplained_shortfall")
        );
        assert_eq!(
            of(1_000, 5, 999),
            (ConservationVerdict::Unverified, "within_counted_losses")
        );
    }
}
