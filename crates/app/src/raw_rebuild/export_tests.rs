//! Tests of the rebuilt-row files (Quote 68 step 5): a row reads back as
//! itself, a stored line is written back letter for letter, and the files are
//! in DEDUP-key order whatever order the rows came in.

use super::super::compare::tests::{BOOK_HEADER, BOOK_LINE, HEADER, LINE};
use super::super::compare::{RowKey, StoredColumns};
use super::*;
use std::io::BufRead as _;
use tickvault_storage::raw_frame_fetch::open_gz;

fn scratch(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "tv-raw-rebuild-export-{tag}-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
    ))
}

fn lines_of(path: &Path) -> Vec<String> {
    open_gz(path)
        .expect("open")
        .lines()
        .map(|l| l.expect("line"))
        .collect()
}

/// The live partition lines come back unchanged, columns and order included.
#[test]
fn test_a_stored_line_is_written_back_letter_for_letter() {
    for (table, head, line) in [
        (CheckedTable::TickQuotes, HEADER, LINE),
        (CheckedTable::MarketDepthBook, BOOK_HEADER, BOOK_LINE),
    ] {
        let columns: Vec<String> = header(table).into_iter().map(quoted).collect();
        assert_eq!(columns.join(","), head);
        let row = StoredColumns::from_header(table, head)
            .expect("header")
            .parse(line)
            .expect("line");
        assert_eq!(line_of(table, &row).expect("writes"), line);
    }
    // A blank slot keeps its place and reads back as one.
    let head = StoredColumns::from_header(CheckedTable::MarketDepthBook, BOOK_HEADER);
    let head = head.expect("header");
    let gap = BOOK_LINE.replace("50.65", "null");
    let row = head.parse(&gap).expect("line");
    let written = line_of(CheckedTable::MarketDepthBook, &row).expect("writes");
    assert_eq!(head.parse(&written).expect("reads back"), row);
}

/// The column lists are the tables' own.
#[test]
fn test_the_columns_are_the_tables_columns_in_order() {
    use tickvault_storage::{depth_persistence, tick_persistence, tick_quotes_persistence};
    for (table, ddl) in [
        (
            CheckedTable::Ticks,
            tick_persistence::ticks_ensure_statements(),
        ),
        (
            CheckedTable::MarketDepthBook,
            depth_persistence::market_depth_book_ensure_statements(),
        ),
        (
            CheckedTable::TickQuotes,
            tick_quotes_persistence::tick_quotes_ensure_statements(&[]),
        ),
    ] {
        let create = ddl.first().expect("CREATE first");
        let body = create
            .split_once('(')
            .and_then(|(_, rest)| rest.split_once(") TIMESTAMP(ts)"))
            .expect("a column list")
            .0;
        let columns: Vec<&str> = body
            .split(',')
            .filter_map(|c| c.split_whitespace().next())
            .collect();
        assert_eq!(header(table), columns, "{}", table.name());
    }
}

fn row(ts_micros: i64, security_id: i64, segment: u8, side: u8, capture_seq: i64) -> Row {
    let columns = StoredColumns::from_header(CheckedTable::MarketDepthBook, BOOK_HEADER);
    let mut row = columns.expect("header").parse(BOOK_LINE).expect("line");
    row.key = RowKey {
        ts_micros,
        security_id,
        segment,
        side,
        capture_seq,
    };
    row
}

/// 2026-12-28T10:00:00 IST.
const TEN: i64 = 1_798_452_000_000_000;

#[test]
fn test_write_before_makes_one_file_per_hour_in_key_order_and_counts_late_rows() {
    let dir = scratch("order");
    let table = CheckedTable::MarketDepthBook;
    let mut e = Exporter::new(table, &dir).expect("new folder");
    assert!(Exporter::new(table, &dir).is_err(), "never written twice");
    // Shuffled: the wanted order is ts, id, segment NAME (BSE_FNO is code 8
    // and sorts before NSE_EQ, code 1), side, number.
    for r in [
        row(TEN + MICROS_PER_HOUR, 1, 2, b'a', 9),
        row(TEN + 5, 7, 1, b'a', 3),
        row(TEN + 5, 7, 8, b'b', 2),
        row(TEN + 5, 7, 8, b'a', 2),
        row(TEN + 5, 6, 2, b'b', 8),
        row(TEN, 9, 2, b'a', 1),
    ] {
        e.add(&r).expect("row");
    }
    e.write_before(TEN + 1).expect("writes");
    e.add(&row(TEN, 1, 2, b'a', 4)).expect("late");
    e.add(&row(TEN + 1, 1, 2, b'a', 4)).expect("in time");
    e.finish().expect("closes");
    assert_eq!((e.rows, e.files, e.late), (7, 2, 1));
    let first = lines_of(&dir.join("market_depth_book/2026-12-28T10.csv.gz"));
    assert_eq!(first[0], BOOK_HEADER);
    let columns = StoredColumns::from_header(table, &first[0]).expect("header");
    let got: Vec<(i64, i64, u8, u8)> = first[1..]
        .iter()
        .map(|l| columns.parse(l).expect("line").key)
        .map(|k| (k.ts_micros - TEN, k.security_id, k.segment, k.side))
        .collect();
    assert_eq!(
        got,
        vec![
            (0, 9, 2, b'a'),
            (1, 1, 2, b'a'),
            (5, 6, 2, b'b'),
            (5, 7, 8, b'a'),
            (5, 7, 8, b'b'),
            (5, 7, 1, b'a'),
        ]
    );
    let second = lines_of(&dir.join("market_depth_book/2026-12-28T11.csv.gz"));
    assert_eq!(second.len(), 2);
    let _ = std::fs::remove_dir_all(&dir);
}
