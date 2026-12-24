#![cfg(test)]
//! Tests of the raw rebuild comparison (Quote 68 step 5): equal rows pass,
//! and every single change to one side is caught.

use super::*;
use proptest::prelude::*;
use tickvault_storage::tick_persistence::TickRow;

pub(crate) const HEADER: &str = "\"received_at\",\"ts\",\"contract\",\"feed\",\"segment\",\"security_id\",\
\"ltp\",\"open\",\"high\",\"low\",\"close\",\"volume\",\"oi\",\"oi_day_high\",\"oi_day_low\",\
\"avg_price\",\"last_trade_qty\",\"total_buy_qty\",\"total_sell_qty\",\"payload_hash\",\
\"capture_seq\",\"exchange_timestamp\"";
/// A line of the live 2026-12-22T14 partition.
pub(crate) const LINE: &str = "\"2026-12-22T14:00:00.001259Z\",\"2026-12-22T14:00:00.001259Z\",\
\"DIXON-29Dec2026-12750-PE\",\"dhan\",\"NSE_FNO\",88010,297.0,303.35,390.25,270.0,303.35,49600,\
58600,60550,57350,325.82,50,49350,35300,,1797928200001159168,\"2026-12-22T13:56:46.000000Z\"";
pub(crate) const BOOK_HEADER: &str = "\"feed\",\"contract\",\"segment\",\"depth_kind\",\"side\",\
\"security_id\",\"levels\",\"price\",\"quantity\",\"orders\",\"capture_seq\",\"ts\"";
/// A line of the live 2026-12-22T12 partition.
pub(crate) const BOOK_LINE: &str = "\"dhan\",\"JSWSTEEL-29Dec2026-1350-PE\",\"NSE_FNO\",\"d5\",\"ask\",\
105711,5,\"[50.6,50.65,55.0,55.7,55.75]\",\"[2025.0,675.0,4050.0,20250.0,6750.0]\",\
\"[1.0,1.0,1.0,1.0,1.0]\",1797921000000716800,\"2026-12-22T12:00:00.000736Z\"";
const ALL_TIME: (i64, i64) = (i64::MIN, i64::MAX);

fn quote_row() -> Row {
    StoredColumns::from_header(CheckedTable::TickQuotes, HEADER)
        .expect("header")
        .parse(LINE)
        .expect("line")
}

fn book_row() -> Row {
    StoredColumns::from_header(CheckedTable::MarketDepthBook, BOOK_HEADER)
        .expect("header")
        .parse(BOOK_LINE)
        .expect("line")
}

fn compare(table: CheckedTable, stored: &[(usize, Row)], raw: &[Row]) -> Findings {
    let mut c = Comparer::new(table, ALL_TIME);
    for (copy, row) in stored {
        c.stored(*copy, row.clone());
    }
    for row in raw {
        c.rebuilt(row);
    }
    c.finish();
    c.findings
}

/// The rebuilt row equals the stored text of the same numbers.
#[test]
fn test_a_rebuilt_quote_equals_its_stored_line() {
    let ist = |hms_micros: i64| (1_797_897_600_000_000 + hms_micros) * 1_000;
    let row = TickRow {
        security_id: 88_010,
        segment: "NSE_FNO",
        ltp: 297.0,
        volume: 49_600,
        // Nanoseconds past the microsecond are what QuestDB cuts off.
        ts_ist_nanos: ist(14 * 3_600_000_000 + 1_259) + 777,
        capture_seq: 1_797_928_200_001_159_168,
        open: Some(303.35),
        high: Some(390.25),
        low: Some(270.0),
        close: Some(303.35),
        oi: Some(58_600),
        oi_day_high: Some(60_550),
        oi_day_low: Some(57_350),
        avg_price: Some(325.82),
        last_trade_qty: Some(50),
        total_buy_qty: Some(49_350),
        total_sell_qty: Some(35_300),
        received_at_ist_nanos: Some(ist(14 * 3_600_000_000 + 1_259) + 777),
        payload_hash: None,
    };
    let raw = row_of_tick(&CapturedTick {
        table: "tick_quotes",
        row,
        exchange_ts_ist_nanos: Some(ist((13 * 3_600 + 56 * 60 + 46) * 1_000_000)),
        contract: Some("DIXON-29Dec2026-12750-PE"),
    });
    assert_eq!(raw, quote_row());
    let f = compare(CheckedTable::TickQuotes, &[(0, quote_row())], &[raw]);
    assert_eq!((f.equal, f.differences()), (1, 0));
}

#[test]
fn test_a_rebuilt_book_side_equals_its_stored_line() {
    let p = [50.6, 50.65, 55.0, 55.7, 55.75];
    let q = [2025.0, 675.0, 4050.0, 20250.0, 6750.0];
    let raw = row_of_book(&CapturedBook {
        security_id: 105_711,
        segment: "NSE_FNO",
        depth_kind: "d5",
        side: "ask",
        prices: &p,
        quantities: &q,
        orders: &[1.0; 5],
        capture_seq: 1_797_921_000_000_716_800,
        ts_nanos: (1_797_897_600_000_000 + 12 * 3_600_000_000 + 736) * 1_000 + 999,
        contract: Some("JSWSTEEL-29Dec2026-1350-PE"),
    });
    assert_eq!(raw, book_row());
}

/// Flip each compared value, the name and each part of the key: every one is
/// a difference. A check that skipped a column would pass one of these.
#[test]
fn test_every_single_change_is_caught() {
    for (table, base) in [
        (CheckedTable::TickQuotes, quote_row()),
        (CheckedTable::MarketDepthBook, book_row()),
    ] {
        for i in 0..base.cells.len() {
            let mut bad = base.clone();
            bad.cells[i] = match &bad.cells[i] {
                Cell::Blank => Cell::Int(0),
                Cell::Num(b) => Cell::Num(b ^ 1),
                Cell::Int(v) => Cell::Int(v + 1),
                Cell::Text(_) => Cell::Text("d20".into()),
                Cell::Array(a) => {
                    let mut a = a.clone();
                    a[4] = NO_VALUE;
                    Cell::Array(a)
                }
            };
            let f = compare(table, &[(0, base.clone())], &[bad]);
            assert_eq!(f.count(Difference::ColumnDiff), 1, "{table:?} column {i}");
            assert_eq!(f.equal, 0);
            assert_eq!(f.columns.get(table.columns()[i].0), Some(&1));
        }
        let mut renamed = base.clone();
        renamed.contract = None;
        let f = compare(table, &[(0, base.clone())], &[renamed]);
        assert_eq!(f.count(Difference::NameDiff), 1);
        for k in 0..5 {
            let mut moved = base.clone();
            match k {
                0 => moved.key.ts_micros += 1,
                1 => moved.key.security_id += 1,
                2 => moved.key.segment += 1,
                3 => moved.key.side += 1,
                _ => moved.key.capture_seq += 1,
            }
            let f = compare(table, &[(0, base.clone())], &[moved]);
            assert_eq!(f.count(Difference::StoredNotInRaw), 1, "key part {k}");
            assert_eq!(f.count(Difference::RawNotStored), 1, "key part {k}");
        }
        let missing = compare(table, &[], std::slice::from_ref(&base));
        assert_eq!(missing.count(Difference::RawNotStored), 1);
        let extra = compare(table, &[(0, base)], &[]);
        assert_eq!(extra.count(Difference::StoredNotInRaw), 1);
        assert_eq!(extra.samples(Difference::StoredNotInRaw).len(), 1);
    }
}

#[test]
fn test_a_blank_is_never_zero_and_a_missing_price_keeps_its_slot() {
    let cols =
        StoredColumns::from_header(CheckedTable::MarketDepthBook, BOOK_HEADER).expect("header");
    let line = BOOK_LINE.replace("[50.6,50.65,", "[50.6,null,");
    let row = cols.parse(&line).expect("null slot");
    let Cell::Array(a) = &row.cells[2] else {
        panic!("array");
    };
    assert_eq!((a.len(), a[1]), (5, NO_VALUE));
    assert_eq!(
        slot_bits(-f64::NAN),
        NO_VALUE,
        "one bit pattern for no value"
    );
    assert_ne!(cell_of("", Kind::Int).expect("blank"), Cell::Int(0));
    assert_ne!(
        cell_of("0.0", Kind::Num).expect("0"),
        cell_of("-0.0", Kind::Num).expect("-0")
    );
}

#[test]
fn test_from_header_refuses_missing_and_unknown_columns() {
    let t = CheckedTable::TickQuotes;
    assert!(StoredColumns::from_header(t, &HEADER.replace("\"oi\",", "")).is_err());
    assert!(StoredColumns::from_header(t, &format!("{HEADER},\"new_column\"")).is_err());
    assert!(StoredColumns::from_header(CheckedTable::Ticks, HEADER).is_err());
    let cols = StoredColumns::from_header(t, HEADER).expect("header");
    for bad in [
        LINE.replace("\"dhan\"", "\"gdf\""),
        LINE.replace(",49600,", ",x,"),
        LINE.split(",88010").next().unwrap_or("").to_owned(),
        String::new(),
    ] {
        assert!(cols.parse(&bad).is_err(), "{bad}");
    }
    for table in [
        CheckedTable::MarketDepthBook,
        CheckedTable::TickQuotes,
        CheckedTable::Ticks,
    ] {
        assert_eq!(CheckedTable::from_name(table.name()), Some(table));
    }
    assert_eq!(CheckedTable::from_name("candles_1m"), None);
}

/// A second stored copy: identical passes, a filled name passes, anything
/// else is reported, and so is one copy holding a row twice.
#[test]
fn test_two_stored_copies_are_joined_and_disagreement_is_reported() {
    let t = CheckedTable::TickQuotes;
    let base = quote_row();
    let mut unnamed = base.clone();
    unnamed.contract = None;
    for pair in [[unnamed.clone(), base.clone()], [base.clone(), unnamed]] {
        let stored: Vec<(usize, Row)> = pair.into_iter().enumerate().collect();
        let f = compare(t, &stored, std::slice::from_ref(&base));
        assert_eq!((f.equal, f.differences(), f.stored_rows), (1, 0, 1));
    }
    let mut other = base.clone();
    other.cells[0] = Cell::Blank;
    let f = compare(
        t,
        &[(0, base.clone()), (1, other)],
        std::slice::from_ref(&base),
    );
    assert_eq!(f.count(Difference::CopiesDisagree), 1);
    let f = compare(
        t,
        &[(0, base.clone()), (0, base.clone())],
        std::slice::from_ref(&base),
    );
    assert_eq!(f.count(Difference::StoredTwice), 1);
}

#[test]
fn test_leave_out_explains_a_stored_row_and_still_counts_it() {
    for (why, class) in [
        (LeftOut::Dropped, Difference::CopyChoice),
        (LeftOut::OtherTable, Difference::TableSwap),
        (LeftOut::NoReceipt, Difference::ReceiptUnknown),
    ] {
        let row = quote_row();
        let mut c = Comparer::new(CheckedTable::TickQuotes, ALL_TIME);
        c.leave_out(row.key.capture_seq, why);
        c.stored(0, row);
        c.finish();
        assert_eq!(c.findings.count(class), 1);
        assert_eq!(c.findings.differences(), 1);
    }
}

#[test]
fn test_advance_judges_old_stored_rows_and_span_ignores_the_rest() {
    let row = quote_row();
    let at = row.key.ts_micros;
    let mut c = Comparer::new(CheckedTable::TickQuotes, (at, at + 1));
    assert!(c.in_span(at) && !c.in_span(at + 1));
    assert_eq!(c.advance(at), at + MATCH_WINDOW_MICROS);
    c.stored(0, row.clone());
    let mut outside = row.clone();
    outside.key.ts_micros += 1;
    c.stored(0, outside.clone());
    c.rebuilt(&outside);
    c.advance(at + MATCH_WINDOW_MICROS);
    assert_eq!(c.findings.differences(), 0, "still inside the window");
    c.advance(at + MATCH_WINDOW_MICROS + 1);
    assert_eq!(c.findings.count(Difference::StoredNotInRaw), 1);
    c.advance(at);
    assert_eq!(c.findings.stored_rows, 1);
    c.finish();
    assert_eq!(c.findings.differences(), 1);
}

proptest! {
    /// Any split of rows between the two sides: equal rows count equal, and
    /// each row on one side only is exactly one difference.
    #[test]
    fn proptest_one_sided_rows_are_each_counted_once(
        sides in proptest::collection::vec(0_u8..3, 0..200),
    ) {
        let base = book_row();
        let row = |i: usize| {
            let mut r = base.clone();
            r.key.ts_micros += i as i64 * 1_000;
            r.key.capture_seq += (i as i64) << 17;
            r
        };
        let mut c = Comparer::new(CheckedTable::MarketDepthBook, ALL_TIME);
        for (i, s) in sides.iter().enumerate() {
            if *s != 1 {
                c.stored(0, row(i));
            }
        }
        for (i, s) in sides.iter().enumerate() {
            c.advance(base.key.ts_micros + i as i64 * 1_000);
            if *s != 2 {
                c.rebuilt(&row(i));
            }
        }
        c.finish();
        let n = |k: u8| sides.iter().filter(|s| **s == k).count() as u64;
        prop_assert_eq!(c.findings.equal, n(0));
        prop_assert_eq!(c.findings.count(Difference::RawNotStored), n(1));
        prop_assert_eq!(c.findings.count(Difference::StoredNotInRaw), n(2));
    }
}

/// A day the table was not stored: rebuilt rows need no stored one, a stored
/// row no packet makes is handed back for the export, and the copy the drain
/// dropped is still a difference.
#[test]
fn test_raw_only_take_kept_and_oldest_waiting_name_the_stored_rows_no_packet_makes() {
    let mut c = Comparer::new(CheckedTable::TickQuotes, ALL_TIME).raw_only();
    let with_seq = |seq: i64| {
        let mut row = quote_row();
        row.key.capture_seq = seq;
        row
    };
    for seq in [1, 2, 3] {
        c.stored(0, with_seq(seq));
    }
    assert_eq!(c.oldest_waiting(), Some(quote_row().key.ts_micros));
    c.leave_out(3, LeftOut::Dropped);
    c.rebuilt(&with_seq(1));
    c.rebuilt(&with_seq(9));
    c.finish();
    assert_eq!(c.oldest_waiting(), None);
    assert_eq!(c.take_kept(), vec![with_seq(2)]);
    assert!(c.take_kept().is_empty(), "handed over once");
    let f = c.findings;
    assert_eq!((f.equal, f.only_raw, f.only_stored), (1, 1, 1));
    assert_eq!((f.count(Difference::CopyChoice), f.differences()), (1, 1));
}
