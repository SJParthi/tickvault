use super::*;
use proptest::prelude::*;

const OPEN: u32 = 33_300;
const CLOSE: u32 = 55_800;

fn regular() -> Session {
    Session::new(OPEN, CLOSE).expect("375 minutes")
}

fn all_minutes(session: Session) -> MinuteSet {
    let mut set = MinuteSet::default();
    (0..session.minutes()).for_each(|m| set.insert(m));
    set
}

fn facts(gaps: &[(Option<u8>, Span)]) -> DayFacts {
    let session = regular();
    let down = DownTimes::new(gaps);
    DayFacts {
        session,
        open: open_market_minutes(session, &all_minutes(session), &down),
        down,
        complete: true,
    }
}

fn on(slot: u8, from: u32) -> SocketStay {
    SocketStay {
        span: (from, 86_400),
        slot: Some(slot),
    }
}

fn stays(primary: Vec<SocketStay>, backup: Vec<SocketStay>) -> ContractStays {
    ContractStays { primary, backup }
}

/// A candle of `ticks` ticks in every minute `keep` accepts.
fn candles(ticks: i64, keep: impl Fn(usize) -> bool) -> CandleDay {
    let mut day = CandleDay::default();
    (0..375)
        .filter(|m| keep(*m))
        .for_each(|m| day.add(m, -10, ticks));
    day
}

#[test]
fn test_session_new_minute_of_and_minute_span() {
    let s = regular();
    assert_eq!((s.open(), s.minutes(), s.close()), (OPEN, 375, CLOSE));
    assert_eq!(s.minute_of(i64::from(OPEN)), Some(0));
    assert_eq!(s.minute_of(i64::from(OPEN) - 1), None);
    assert_eq!(s.minute_of(i64::from(CLOSE) - 1), Some(374));
    assert_eq!(s.minute_of(i64::from(CLOSE)), None);
    assert_eq!(s.minute_of(i64::MIN), None);
    assert_eq!(s.minute_span(1), (OPEN + 60, OPEN + 120));
    assert!(Session::new(100, 100).is_none());
    assert!(Session::new(200, 100).is_none());
    assert!(Session::new(0, 449 * 60).is_none());
}

#[test]
fn test_minute_set_insert_contains_count_ignores_a_minute_past_the_end() {
    let mut set = MinuteSet::default();
    set.insert(0);
    set.insert(447);
    set.insert(448);
    set.insert(usize::MAX);
    assert!(set.contains(0) && set.contains(447));
    assert!(!set.contains(448) && !set.contains(usize::MAX));
    assert_eq!(set.count(), 2);
}

#[test]
fn test_candle_day_add_takes_the_magnitude_and_skips_a_bar_with_no_tick() {
    let mut day = CandleDay::default();
    day.add(3, -500, 30);
    day.add(4, 200, 29);
    day.add(5, 100, 0);
    assert_eq!((day.volume, day.ticks), (700, 59));
    assert!(day.busy.contains(3) && !day.busy.contains(4));
    assert_eq!(day.traded.count(), 2);
    day.add(6, i64::MIN, 1);
    assert_eq!(day.volume, i64::MAX, "saturates, never wraps");
}

#[test]
fn test_grade_as_str_and_from_stored_round_trip() {
    for g in [Grade::Ok, Grade::Usable, Grade::Bad, Grade::Unknown] {
        assert_eq!(Grade::from_stored(g.as_str()), g);
    }
    assert_eq!(Grade::from_stored("fine"), Grade::Unknown);
    assert_eq!(Grade::from_stored(""), Grade::Unknown);
}

#[test]
fn test_mark_day_full_day_is_ok() {
    let m = mark_day(
        &facts(&[]),
        Some(&stays(vec![on(1, 30_000)], vec![])),
        &candles(5, |_| true),
    );
    assert_eq!((m.grade, m.reasons), (Grade::Ok, 0));
    assert_eq!((m.minutes_expected, m.minutes_with_ticks), (375, 375));
    assert_eq!(m.subscribed_from, Some(30_000));
}

#[test]
fn test_mark_day_socket_gap_with_a_whole_minute_is_bad_and_names_the_socket() {
    // 10:00:00 to 10:01:30 on socket 3.
    let f = facts(&[(Some(3), (36_000, 36_090))]);
    let day = candles(5, |m| m != 45);
    let bad = mark_day(&f, Some(&stays(vec![on(3, 30_000)], vec![])), &day);
    assert_eq!(bad.grade, Grade::Bad);
    assert_eq!((bad.minutes_lost, bad.hole_secs), (1, 90));
    assert_eq!(bad.reasons & reason::SOCKET_GAP, reason::SOCKET_GAP);
    assert_eq!(bad.holes[0].slot, Some(3));
    assert!(bad.holes[0].source.live_blind());
    // The same instrument on another socket was never blind: its one empty
    // minute is only not judged.
    let other = mark_day(&f, Some(&stays(vec![on(2, 30_000)], vec![])), &day);
    assert_eq!(other.grade, Grade::Usable);
    assert!(other.holes.is_empty());
    assert_eq!(other.reasons, reason::EMPTY_NOT_JUDGED);
}

#[test]
fn test_mark_day_a_short_gap_that_loses_no_whole_minute_is_usable() {
    let f = facts(&[(Some(3), (36_030, 36_080))]);
    let m = mark_day(
        &f,
        Some(&stays(vec![on(3, 30_000)], vec![])),
        &candles(5, |_| true),
    );
    assert_eq!(
        (m.grade, m.minutes_lost, m.hole_secs),
        (Grade::Usable, 0, 50)
    );
}

#[test]
fn test_mark_day_a_backup_copy_covers_the_gap_unless_its_socket_is_down_or_unknown() {
    let gap = (36_000, 36_120);
    let backup = |slot| SocketStay {
        span: (30_000, 86_400),
        slot,
    };
    let day = candles(5, |_| true);
    let covered = mark_day(
        &facts(&[(Some(3), gap)]),
        Some(&stays(vec![on(3, 30_000)], vec![backup(Some(0))])),
        &day,
    );
    assert_eq!(covered.grade, Grade::Ok);
    let both_down = mark_day(
        &facts(&[(Some(3), gap), (Some(0), (36_060, 36_120))]),
        Some(&stays(vec![on(3, 30_000)], vec![backup(Some(0))])),
        &day,
    );
    assert_eq!((both_down.grade, both_down.hole_secs), (Grade::Bad, 60));
    let unknown = mark_day(
        &facts(&[(Some(3), gap)]),
        Some(&stays(vec![on(3, 30_000)], vec![backup(None)])),
        &day,
    );
    assert_eq!(unknown.hole_secs, 120, "an unknown backup covers nothing");
}

#[test]
fn test_mark_day_a_restart_is_process_down_then_not_subscribed() {
    // Down 10:00 to 10:02, back on another socket at 10:03.
    let f = facts(&[(None, (36_000, 36_120))]);
    let first = SocketStay {
        span: (30_000, 36_120),
        slot: Some(3),
    };
    let m = mark_day(
        &f,
        Some(&stays(vec![first, on(1, 36_180)], vec![])),
        &candles(5, |m| !(45..48).contains(&m)),
    );
    let sources: Vec<_> = m.holes.iter().map(|h| (h.source, h.span)).collect();
    assert_eq!(
        sources,
        [
            (HoleSource::ProcessDown, (36_000, 36_120)),
            (HoleSource::NotSubscribed, (36_120, 36_180)),
        ]
    );
    assert_eq!((m.grade, m.minutes_lost), (Grade::Bad, 3));
}

#[test]
fn test_mark_day_a_hole_filled_later_is_still_a_hole_and_says_so() {
    let f = facts(&[(Some(3), (36_000, 36_120))]);
    let m = mark_day(
        &f,
        Some(&stays(vec![on(3, 30_000)], vec![])),
        &candles(5, |_| true),
    );
    assert_eq!(m.grade, Grade::Bad);
    assert_eq!(m.holes[0].stored_minutes, 2);
}

#[test]
fn test_mark_day_silence_is_a_hole_only_between_two_busy_minutes() {
    let quiet = |m: usize| !(100..103).contains(&m);
    let on_one = stays(vec![on(1, 30_000)], vec![]);
    let busy = mark_day(&facts(&[]), Some(&on_one), &candles(30, quiet));
    assert_eq!((busy.grade, busy.minutes_lost), (Grade::Bad, 3));
    assert_eq!(busy.holes[0].source, HoleSource::Silence);
    assert!(!busy.holes[0].source.live_blind());
    let slow = mark_day(&facts(&[]), Some(&on_one), &candles(29, quiet));
    assert_eq!((slow.grade, slow.minutes_lost), (Grade::Usable, 0));
    // Nothing on one side: the end of the day is never judged.
    let tail = mark_day(&facts(&[]), Some(&on_one), &candles(90, |m| m < 300));
    assert_eq!((tail.grade, tail.minutes_lost), (Grade::Usable, 0));
}

#[test]
fn test_mark_day_a_thin_option_is_unknown_never_bad() {
    // Three prints a day, and a few bursts an hour apart.
    for (ticks, every) in [(1, 150), (60, 100)] {
        let m = mark_day(
            &facts(&[]),
            Some(&stays(vec![on(1, 30_000)], vec![])),
            &candles(ticks, |m| m % every == 0),
        );
        assert_eq!((m.grade, m.minutes_lost), (Grade::Unknown, 0));
        assert_eq!(m.reasons & reason::THIN, reason::THIN);
    }
}

#[test]
fn test_mark_day_a_late_contract_is_judged_from_its_own_start() {
    let m = mark_day(
        &facts(&[]),
        // 09:16:30.
        Some(&stays(vec![on(1, OPEN + 90)], vec![])),
        &candles(5, |m| m >= 1),
    );
    assert_eq!((m.minutes_expected, m.minutes_with_ticks), (373, 373));
    assert_eq!(
        (m.grade, m.reasons),
        (Grade::Usable, reason::LATE_SUBSCRIBED)
    );
}

#[test]
fn test_mark_day_an_app_that_was_not_up_at_the_open_lost_those_minutes() {
    // Up at 09:25, on a socket at 09:26.
    let f = facts(&[(None, (0, OPEN + 600))]);
    let m = mark_day(
        &f,
        Some(&stays(vec![on(1, OPEN + 660)], vec![])),
        &candles(5, |m| m >= 11),
    );
    assert_eq!((m.grade, m.minutes_lost), (Grade::Bad, 10));
    assert_eq!(m.minutes_expected, 374, "the minute between is not judged");
    assert_eq!(m.reasons, reason::LATE_SUBSCRIBED | reason::PROCESS_DOWN);
    assert_eq!(m.holes[0].span, (OPEN, OPEN + 600));
    // Up before the open: nothing is lost.
    let early = mark_day(
        &facts(&[(None, (0, 31_000))]),
        Some(&stays(vec![on(1, 31_060)], vec![])),
        &candles(5, |_| true),
    );
    assert_eq!((early.grade, early.reasons), (Grade::Ok, 0));
}

#[test]
fn test_mark_day_a_silence_beside_a_halt_is_not_judged() {
    // The index printed early in minute 49, then nothing to minute 60.
    let session = regular();
    let mut index = MinuteSet::default();
    (0..375)
        .filter(|m| !(50..60).contains(m))
        .for_each(|m| index.insert(m));
    let f = DayFacts {
        session,
        open: open_market_minutes(session, &index, &DownTimes::default()),
        down: DownTimes::default(),
        complete: true,
    };
    let m = mark_day(
        &f,
        Some(&stays(vec![on(1, 30_000)], vec![])),
        &candles(60, |m| !(49..60).contains(&m)),
    );
    assert_eq!((m.grade, m.minutes_lost), (Grade::Usable, 0));
    assert_eq!(m.reasons, reason::EMPTY_NOT_JUDGED);
}

#[test]
fn test_mark_day_missing_inputs_are_unknown_and_named() {
    let day = candles(5, |_| true);
    let none = mark_day(&facts(&[]), None, &day);
    assert_eq!(
        (none.grade, none.reasons),
        (Grade::Unknown, reason::NO_SUBSCRIBE_RECORD)
    );
    let one = stays(vec![on(1, 30_000)], vec![]);
    let mut f = facts(&[]);
    f.complete = false;
    let early = mark_day(&f, Some(&one), &day);
    assert_eq!(
        (early.grade, early.reasons),
        (Grade::Unknown, reason::INPUTS_INCOMPLETE)
    );
    f.complete = true;
    f.open = None;
    let no_index = mark_day(&f, Some(&one), &day);
    assert_eq!(
        (no_index.grade, no_index.reasons),
        (Grade::Unknown, reason::MARKET_UNKNOWN)
    );
    let lost_slot = stays(
        vec![SocketStay {
            span: (30_000, 86_400),
            slot: None,
        }],
        vec![],
    );
    let m = mark_day(&facts(&[]), Some(&lost_slot), &day);
    assert_eq!(
        (m.grade, m.reasons),
        (Grade::Unknown, reason::SOCKET_UNKNOWN)
    );
    // Put on a socket only after the close: nothing to judge.
    let after = stays(vec![on(1, CLOSE)], vec![]);
    assert_eq!(
        mark_day(&facts(&[]), Some(&after), &day).grade,
        Grade::Unknown
    );
}

#[test]
fn test_mark_day_a_proved_loss_is_bad_even_when_an_input_is_missing() {
    let mut f = facts(&[(Some(1), (36_000, 36_120))]);
    f.complete = false;
    let m = mark_day(
        &f,
        Some(&stays(vec![on(1, 30_000)], vec![])),
        &candles(5, |_| true),
    );
    assert_eq!(m.grade, Grade::Bad);
}

#[test]
fn test_open_market_minutes_a_halt_shortens_the_day_and_a_dead_socket_does_not() {
    let session = regular();
    let mut index = all_minutes(session);
    index.0[0] = 0; // the index printed nothing for the first 64 minutes
    let halt = open_market_minutes(session, &index, &DownTimes::default()).expect("open");
    assert_eq!(halt.count(), 375 - 64);
    let down = DownTimes::new(&[(Some(0), (OPEN, OPEN + 600))]);
    let ours = open_market_minutes(session, &index, &down).expect("open");
    assert_eq!(ours.count(), 375 - 64 + 10);
    assert!(open_market_minutes(session, &MinuteSet::default(), &down).is_none());

    // Every instrument is empty through the halt; nobody is marked down.
    let f = DayFacts {
        session,
        open: Some(halt),
        down: DownTimes::default(),
        complete: true,
    };
    let m = mark_day(
        &f,
        Some(&stays(vec![on(1, 30_000)], vec![])),
        &candles(40, |m| m >= 64),
    );
    assert_eq!((m.grade, m.minutes_expected), (Grade::Ok, 311));
}

#[test]
fn test_hole_source_as_str_is_distinct_and_only_silence_is_not_live_blind() {
    let all = [
        HoleSource::SocketGap,
        HoleSource::ProcessDown,
        HoleSource::NotSubscribed,
        HoleSource::Silence,
    ];
    let names: std::collections::HashSet<_> = all.iter().map(|s| s.as_str()).collect();
    assert_eq!(names.len(), all.len());
    let heard: Vec<_> = all.iter().filter(|s| !s.live_blind()).collect();
    assert_eq!(heard, [&HoleSource::Silence]);
}

fn any_span() -> impl Strategy<Value = Span> {
    (32_000_u32..57_000, 1_u32..4_000).prop_map(|(from, len)| (from, from + len))
}

fn any_stay() -> impl Strategy<Value = SocketStay> {
    (any_span(), proptest::option::of(0_u8..4)).prop_map(|(span, slot)| SocketStay { span, slot })
}

proptest! {
    /// For any day: `OK` means no doubt at all, `BAD` always has a proved
    /// lost minute, holes stay inside the session and only the app itself being
    /// down starts before the instrument did, and the totals agree.
    #[test]
    fn proptest_mark_day_never_overclaims(
        gaps in proptest::collection::vec((proptest::option::of(0_u8..4), any_span()), 0..6),
        primary in proptest::collection::vec(any_stay(), 0..4),
        backup in proptest::collection::vec(any_stay(), 0..3),
        minutes in proptest::collection::vec((0_usize..400, 0_i64..80), 0..400),
        complete in any::<bool>(),
    ) {
        let mut f = facts(&gaps);
        f.complete = complete;
        let mut day = CandleDay::default();
        for (m, ticks) in minutes {
            if m < 375 {
                day.add(m, 1, ticks);
            }
        }
        let held = stays(primary, backup);
        let m = mark_day(&f, Some(&held), &day);
        prop_assert!(m.minutes_with_ticks <= m.minutes_expected || m.minutes_expected == 0);
        prop_assert!(m.minutes_lost <= m.minutes_expected);
        prop_assert!(m.minutes_lost * 60 <= m.hole_secs);
        prop_assert!(m.longest_hole_secs <= m.hole_secs);
        for h in &m.holes {
            prop_assert!(h.span.0 < h.span.1);
            prop_assert!(h.span.1 <= CLOSE);
            prop_assert!(h.span.0 >= OPEN);
            prop_assert!(
                h.source == HoleSource::ProcessDown
                    || h.span.0 >= m.subscribed_from.unwrap_or(0)
            );
        }
        match m.grade {
            Grade::Bad => prop_assert!(m.minutes_lost > 0),
            Grade::Ok => {
                prop_assert_eq!(m.reasons, 0);
                prop_assert_eq!(m.minutes_with_ticks, m.minutes_expected);
                prop_assert!(complete && m.holes.is_empty());
            }
            Grade::Usable => {
                prop_assert!(m.minutes_lost == 0 && complete);
                prop_assert!(m.minutes_with_ticks * 2 >= m.minutes_expected);
            }
            Grade::Unknown => prop_assert_eq!(m.minutes_lost, 0),
        }
    }

    /// Taking the backup copy away never makes a day look better.
    #[test]
    fn proptest_a_backup_copy_only_ever_shrinks_the_blind_time(
        gaps in proptest::collection::vec((proptest::option::of(0_u8..4), any_span()), 0..6),
        primary in proptest::collection::vec(any_stay(), 1..4),
        backup in proptest::collection::vec(any_stay(), 0..3),
    ) {
        let f = facts(&gaps);
        let day = CandleDay::default();
        let with = mark_day(&f, Some(&stays(primary.clone(), backup)), &day);
        let without = mark_day(&f, Some(&stays(primary, vec![])), &day);
        prop_assert!(with.hole_secs <= without.hole_secs);
    }
}
