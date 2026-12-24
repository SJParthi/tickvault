use super::*;
use crate::contract_quality::grade::{ContractStays, SocketStay, reason};
use proptest::prelude::*;

/// 2026-12-24 00:00 IST as IST epoch nanos.
const MIDNIGHT: i64 = 1_798_070_400_000_000_000;
const MIDNIGHT_US: i64 = MIDNIGHT / 1_000;

fn session() -> Session {
    Session::new(33_300, 55_800).expect("375 minutes")
}

fn us(secs: i64) -> i64 {
    MIDNIGHT_US + secs * 1_000_000
}

#[test]
fn test_candles_sql_reads_whole_minutes_and_one_row_past_the_cap() {
    let sql = candles_sql(MIDNIGHT, session(), 0, 5);
    assert!(sql.contains(&format!("ts >= {} AND ts < {}", us(33_300), us(33_600))));
    assert!(sql.contains("FROM candles_1m ") && sql.contains("feed = 'dhan'"));
    assert!(sql.ends_with("LIMIT 125001"), "{sql}");
}

#[test]
fn test_gaps_sql_and_marks_sql_cover_the_day_and_a_gap_that_reaches_into_it() {
    let gaps = gaps_sql(MIDNIGHT);
    assert!(gaps.contains("feed_gap_audit") && gaps.contains("ws_type = 'main_feed'"));
    assert!(gaps.contains(&format!("ts >= {} ", us(-7 * 86_400))));
    assert!(gaps.contains(&format!("ts < {} AND gap_end > {}", us(86_400), us(0))));
    let marks = marks_sql(MIDNIGHT);
    assert!(marks.contains("contract_quality_daily"));
    assert!(marks.contains(&format!("ts >= {} AND ts < {}", us(0), us(86_400))));
}

#[test]
fn test_parse_rows_refuses_a_cut_read_and_a_wrong_shape() {
    let body = r#"{"query":"x","columns":[],"dataset":[[27,"NSE_FNO",5,-10,3],[1,"IDX_I",6,null,2]],"count":2}"#;
    let rows: Vec<CandleCells> = parse_rows(body, 2).expect("two rows");
    assert_eq!(rows[0], (27, "NSE_FNO".to_owned(), 5, Some(-10), Some(3)));
    assert_eq!(rows[1].3, None);
    assert!(parse_rows::<CandleCells>(body, 1).is_err(), "cut");
    assert!(parse_rows::<GapCells>(body, 9).is_err(), "other columns");
    assert!(parse_rows::<GapCells>(r#"{"error":"no table"}"#, 9).is_err());
    assert!(parse_rows::<GapCells>("", 9).is_err());
}

#[test]
fn test_candle_days_add_keys_by_segment_and_index_minutes() {
    let row = |id, segment: &str, secs, volume, ticks| {
        (id, segment.to_owned(), us(secs), Some(volume), Some(ticks))
    };
    let mut days = CandleDays::default();
    days.add(
        MIDNIGHT,
        session(),
        &[
            row(27, "IDX_I", 33_300, 0, 40),
            row(27, "NSE_EQ", 33_360, -500, 5),
            row(27, "NOPE", 33_360, 1, 1),
            row(-1, "NSE_EQ", 33_360, 1, 1),
            row(27, "NSE_EQ", 33_299, 1, 1),
        ],
    );
    assert_eq!((days.by_key.len(), days.unreadable), (2, 3));
    assert_eq!(days.by_key[&(27, 1)].volume, 500);
    let index = days.index_minutes(session());
    assert!(index.contains(0) && !index.contains(1));
}

#[test]
fn test_day_gaps_claims_only_whole_seconds_inside_the_day() {
    let rows = [
        (us(36_000) + 400_000, us(36_010) + 900_000, 3),
        (us(-100), us(50), -1),
        (us(40_000) + 1, us(40_000) + 900_000, 2), // under a second
        (us(41_000), us(41_100), 400),             // no such socket
    ];
    assert_eq!(
        day_gaps(MIDNIGHT, &rows),
        [(Some(3), (36_001, 36_010)), (None, (0, 50))]
    );
}

fn sockets() -> SocketDay {
    let stay = |slot| ContractStays {
        primary: vec![SocketStay {
            span: (31_000, 86_400),
            slot: Some(slot),
        }],
        backup: vec![],
    };
    SocketDay {
        contracts: [((13, 0), stay(0)), ((27, 2), stay(3)), ((28, 2), stay(1))]
            .into_iter()
            .collect(),
        ..SocketDay::default()
    }
}

fn full_day() -> CandleDays {
    let mut days = CandleDays::default();
    for key in [(13, 0), (27, 2), (28, 2), (99, 2)] {
        let day = days.by_key.entry(key).or_default();
        (0..375).for_each(|m| day.add(m, 10, 5));
    }
    days
}

fn inputs<'a>(
    candles: &'a CandleDays,
    gaps: &'a [GapCells],
    sockets: Option<&'a SocketDay>,
    quiet: &'a HashMap<ContractKey, u32>,
    labels: &'a CandleContractLabels,
) -> DayInputs<'a> {
    DayInputs {
        day_start_ist_nanos: MIDNIGHT,
        session: session(),
        candles,
        gaps,
        sockets,
        quiet,
        labels,
        graded_at_ist_nanos: MIDNIGHT + 1,
    }
}

#[test]
fn test_build_day_marks_every_instrument_and_lists_each_hole() {
    let (candles, day) = (full_day(), sockets());
    let quiet = HashMap::from([((27, 2), 61)]);
    let labels = CandleContractLabels::default();
    // Socket 3 down 10:00 to 10:02.
    let gaps = [(us(36_000), us(36_120), 3)];
    let rows = build_day(inputs(&candles, &gaps, Some(&day), &quiet, &labels));
    let grades: Vec<_> = rows
        .marks
        .iter()
        .map(|m| (m.security_id, m.segment, m.grade))
        .collect();
    assert_eq!(
        grades,
        [
            (13, "IDX_I", "OK"),
            (27, "NSE_FNO", "BAD"),
            (28, "NSE_FNO", "OK"),
            // Stored candles, but nothing says it was ever on a socket.
            (99, "NSE_FNO", "UNKNOWN"),
        ]
    );
    assert_eq!(
        (rows.counts, rows.bad.as_slice()),
        ([2, 0, 1, 1], &[(27, 2)][..])
    );
    assert_eq!(rows.holes.len(), 1);
    let hole = &rows.holes[0];
    assert_eq!(hole.end_ist_nanos - hole.start_ist_nanos, 120_000_000_000);
    assert_eq!((hole.source, hole.connection_index), ("socket_gap", 3));
    let marked = &rows.marks[1];
    assert_eq!(
        (marked.minutes_lost, marked.live_longest_quiet_secs),
        (2, 61)
    );
    assert_eq!(rows.marks[0].live_longest_quiet_secs, -1);
}

#[test]
fn test_build_day_a_socket_that_never_came_back_counts_from_the_record_alone() {
    let (candles, mut day) = (full_day(), sockets());
    day.downs.push((3, (50_000, 86_400)));
    let (quiet, labels) = (HashMap::new(), CandleContractLabels::default());
    let rows = build_day(inputs(&candles, &[], Some(&day), &quiet, &labels));
    assert_eq!(rows.bad, [(27, 2)]);
}

#[test]
fn test_build_day_an_app_that_died_and_never_came_back_is_not_an_early_close() {
    // Nothing at all after 14:00: no index, no gap row, no socket seen down.
    let mut candles = CandleDays::default();
    for key in [(13, 0), (27, 2), (28, 2)] {
        let day = candles.by_key.entry(key).or_default();
        (0..285).for_each(|m| day.add(m, 10, 5));
    }
    let mut day = sockets();
    let (quiet, labels) = (HashMap::new(), CandleContractLabels::default());
    day.app_silent.push((50_490, 86_400));
    let rows = build_day(inputs(&candles, &[], Some(&day), &quiet, &labels));
    assert_eq!(rows.counts, [0, 0, 3, 0]);
    assert!(rows.holes.iter().all(|h| h.source == "process_down"));
    // The index kept printing: only the record stopped, so nothing is known.
    let rows = build_day(inputs(&full_day(), &[], Some(&day), &quiet, &labels));
    assert_eq!(rows.counts, [0, 0, 0, 4]);
    assert!(rows.holes.is_empty());
}

#[test]
fn test_build_day_without_a_socket_record_nothing_is_ok_or_bad() {
    let candles = full_day();
    let (quiet, labels) = (HashMap::new(), CandleContractLabels::default());
    let rows = build_day(inputs(&candles, &[], None, &quiet, &labels));
    assert_eq!(rows.counts, [0, 0, 0, 4]);
    assert!(
        rows.marks
            .iter()
            .all(|m| !m.settled && m.reason_bits & i64::from(reason::NO_SUBSCRIBE_RECORD) != 0)
    );
}

#[test]
fn test_marks_for_gate_reads_the_stored_words() {
    let row = |id, segment: &str, grade: &str| {
        let name = (id == 27).then(|| "N".to_owned());
        (id, segment.to_owned(), name, grade.to_owned())
    };
    let marks = marks_for_gate(
        7,
        &[
            row(27, "NSE_FNO", "BAD"),
            row(27, "IDX_I", "OK"),
            row(5, "NOPE", "OK"),
            row(6, "NSE_EQ", "ok?"),
        ],
    );
    assert_eq!((marks.for_day, marks.by_key.len()), (7, 3));
    assert_eq!(marks.by_key[&(27, 2)].grade, Grade::Bad);
    assert_eq!(&*marks.by_key[&(27, 2)].contract, "N");
    assert_eq!(marks.by_key[&(27, 0)].grade, Grade::Ok);
    assert_eq!(marks.by_key[&(6, 1)].grade, Grade::Unknown);
    assert!(marks.by_key[&(6, 1)].contract.is_empty());
}

proptest! {
    /// Any table row gives a span inside the day that the gap really covered.
    #[test]
    fn proptest_day_gaps_never_claims_more_than_the_gap(
        from in -200_000_000_000_i64..200_000_000_000,
        len in 0_i64..200_000_000_000, connection in -3_i64..300,
    ) {
        for (_, (a, b)) in day_gaps(MIDNIGHT, &[(MIDNIGHT_US + from, MIDNIGHT_US + from + len, connection)]) {
            prop_assert!(a < b && b <= 86_400);
            prop_assert!(i64::from(a) * 1_000_000 >= from);
            prop_assert!(i64::from(b) * 1_000_000 <= from + len);
        }
    }
}
