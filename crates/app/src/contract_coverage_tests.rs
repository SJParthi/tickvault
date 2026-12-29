//! Tests for `contract_coverage`.

use proptest::prelude::*;

use super::*;

fn day() -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 12, 24).expect("date")
}

fn fno(security_id: SecurityId) -> SubscribeInstrument {
    SubscribeInstrument {
        security_id,
        segment: ExchangeSegment::NseFno,
    }
}

/// A selection of `ids` with every authorised strike.
fn selection(ids: &[SecurityId]) -> ContractSelection {
    ContractSelection {
        instruments: ids.iter().map(|id| fno(*id)).collect(),
        atm_window_reason: "applied",
        atm_window_used: STOCK_OPTION_ATM_STRIKES_EACH_SIDE,
        ..ContractSelection::default()
    }
}

fn key(security_id: SecurityId) -> CoverageKey {
    (security_id, ExchangeSegment::NseFno.binary_code())
}

fn entry(state: SentState, first_secs: Option<u32>) -> ContractEntry {
    ContractEntry { state, first_secs }
}

fn record_of(entries: &[(CoverageKey, ContractEntry)]) -> ContractDayRecord {
    let mut record = ContractDayRecord::new(day());
    for (k, e) in entries {
        record.insert(*k, *e);
    }
    record
}

/// A fresh folder under the OS temp dir, removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let nanos = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "tv-contract-coverage-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _removed = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn test_insert_get_len_is_empty_sorted_and_the_cap() {
    let mut record = ContractDayRecord::new(day());
    assert!(record.is_empty());
    // The same number in two segments is two contracts (I-P1-11).
    let bse = (7, ExchangeSegment::BseFno.binary_code());
    record.insert(bse, entry(SentState::NotSent, None));
    record.insert(key(9), entry(SentState::Sent, Some(1)));
    record.insert(key(7), entry(SentState::Sent, Some(2)));
    assert_eq!(record.len(), 3);
    assert_eq!(record.get(bse), Some(entry(SentState::NotSent, None)));
    assert_eq!(record.get(key(7)), Some(entry(SentState::Sent, Some(2))));
    assert_eq!(record.get(key(8)), None);
    let order: Vec<CoverageKey> = record.sorted().into_iter().map(|(k, _)| k).collect();
    assert_eq!(order, vec![key(7), key(9), bse]);

    for id in 0..MAX_CONTRACTS as u64 {
        record.insert(key(1_000 + id), entry(SentState::Sent, None));
    }
    assert_eq!(record.len(), MAX_CONTRACTS);
    assert!(!record.complete, "a refused contract marks the record");
    record.insert(key(7), entry(SentState::Dropped, Some(2)));
    assert_eq!(
        record.get(key(7)).map(|e| e.state),
        Some(SentState::Dropped)
    );
}

#[test]
fn test_merge_restart_keeps_the_early_second_and_names_what_was_dropped() {
    let mut before = record_of(&[
        (key(1), entry(SentState::Sent, Some(32_400))),
        (key(2), entry(SentState::Sent, Some(32_400))),
        (key(3), entry(SentState::NotSent, None)),
        (key(4), entry(SentState::Sent, Some(32_400))),
    ]);
    before.finished = true;
    let now = record_of(&[
        (key(1), entry(SentState::Sent, Some(40_000))),
        (key(4), entry(SentState::NotSent, None)),
        (key(5), entry(SentState::NotSent, None)),
    ]);
    let merged = merge_restart(&before, &now);
    assert_eq!(
        merged.get(key(1)),
        Some(entry(SentState::Sent, Some(32_400)))
    );
    // On a socket before the restart, not chosen after it.
    assert_eq!(
        merged.get(key(2)),
        Some(entry(SentState::Dropped, Some(32_400)))
    );
    // Never on a socket and no longer wanted.
    assert_eq!(merged.get(key(3)), None);
    // On a socket before, still wanted, no room after.
    assert_eq!(
        merged.get(key(4)),
        Some(entry(SentState::Dropped, Some(32_400)))
    );
    assert_eq!(merged.get(key(5)), Some(entry(SentState::NotSent, None)));
    assert!(!merged.finished, "the running process decides that");

    // The latest process's room stands; an earlier one only fills a blank.
    let room = |kept| {
        Some(RoomUse {
            strikes_each_side: Some(kept),
            dropped: 0,
        })
    };
    before.room = room(20);
    let mut now = now;
    assert_eq!(merge_restart(&before, &now).room, room(20));
    now.room = room(25);
    assert_eq!(merge_restart(&before, &now).room, room(25));
}

#[test]
fn test_room_use_of_a_selection_and_is_cut() {
    let mut full = selection(&[1]);
    let of = |s: &ContractSelection| RoomUse::of(s).map(|r| (r.strikes_each_side, r.is_cut()));
    assert_eq!(of(&full), Some((Some(25), false)));
    full.atm_window_used = 24;
    assert_eq!(of(&full), Some((Some(24), true)));
    full.atm_window_used = 25;
    full.dropped_for_capacity = 1;
    assert_eq!(of(&full), Some((Some(25), true)));
    // Before any stock has a price there is no window, and nothing was cut.
    full.dropped_for_capacity = 0;
    full.atm_window_reason = "no_ladders";
    full.atm_window_used = 0;
    assert_eq!(of(&full), Some((None, false)));
    assert_eq!(of(&ContractSelection::default()), None);
}

#[test]
fn test_file_round_trip_and_every_refusal() {
    let dir = TempDir::new("file");
    assert_eq!(read_in(&dir.0, day()).expect("no file"), None);
    let mut record = record_of(&[
        (key(1), entry(SentState::Sent, Some(32_400))),
        (key(2), entry(SentState::Unanswered, Some(33_000))),
        (key(3), entry(SentState::NotSent, None)),
    ]);
    record.finished = true;
    record.room = Some(RoomUse {
        strikes_each_side: Some(22),
        dropped: 3,
    });
    write_in(&dir.0, &record).expect("write");
    assert_eq!(read_in(&dir.0, day()).expect("read"), Some(record));

    let path = dated_path(&dir.0, FILE_PREFIX, day(), FILE_SUFFIX);
    let head = r#"{"date_ist":"2026-12-24","finished":true,"selection_known":true,"complete":true,"contracts":["#;
    let one = r#"{"security_id":1,"segment":2,"state":"sent","first_secs_of_day":5}"#;
    // A file from before the room was recorded still reads.
    std::fs::write(&path, format!("{head}{one}]}}")).expect("write old file");
    let old = read_in(&dir.0, day()).expect("read").expect("there");
    assert_eq!((old.len(), old.room), (1, None));
    for (body, why) in [
        (String::new(), "empty"),
        ("{".to_owned(), "cut short"),
        (
            format!("{head}{one}]}}").replace("12-24", "12-23"),
            "another day",
        ),
        (format!("{head}{one},{one}]}}"), "a contract twice"),
        (
            format!("{head}{one}]}}").replace("\"segment\":2", "\"segment\":6"),
            "no such segment",
        ),
        (
            format!("{head}{one}]}}").replace("day\":5", "day\":86400"),
            "no such second",
        ),
        (
            format!("{head}{one}]}}").replace("\"sent\"", "\"gone\""),
            "no such state",
        ),
    ] {
        std::fs::write(&path, body).expect("write bad file");
        assert!(read_in(&dir.0, day()).is_err(), "{why}");
        // The next save starts from a record that says it is not whole.
        assert!(!earlier_record(&dir.0, day()).complete, "{why}");
    }
}

#[test]
fn test_dated_path_write_atomic_sweep_dated_and_dated_files_touch_only_their_own() {
    let dir = TempDir::new("sweep");
    let old = day() - chrono::TimeDelta::try_days(KEEP_DAYS + 1).expect("days");
    let kept = day() - chrono::TimeDelta::try_days(KEEP_DAYS).expect("days");
    for d in [old, kept] {
        write_atomic(&dated_path(&dir.0, FILE_PREFIX, d, FILE_SUFFIX), b"{}").expect("write");
    }
    std::fs::write(dir.0.join("contract-coverage-notes.json"), "x").expect("write");
    std::fs::write(dir.0.join("dhan-contracts-2020-01-01.json"), "x").expect("write");
    write_in(&dir.0, &ContractDayRecord::new(day())).expect("write");
    let days: Vec<NaiveDate> = dated_files(&dir.0, FILE_PREFIX, FILE_SUFFIX)
        .into_iter()
        .map(|(d, _)| d)
        .collect();
    assert_eq!(days, vec![kept, day()]);
    assert!(dir.0.join("contract-coverage-notes.json").exists());
    assert!(dir.0.join("dhan-contracts-2020-01-01.json").exists());
}

#[test]
fn test_read_bounded_refuses_a_file_over_its_limit() {
    let dir = TempDir::new("bounded");
    let path = dir.0.join("f");
    std::fs::write(&path, [1_u8; 8]).expect("write");
    assert_eq!(read_bounded(&path, 8).expect("fits"), Some(vec![1_u8; 8]));
    assert!(read_bounded(&path, 7).is_err());
    assert_eq!(read_bounded(&dir.0.join("none"), 7).expect("absent"), None);
}

/// Serializes unit tests that touch the process-global `TRACKER`.
static TRACKER_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The whole life of a day: the first dial, a give-back, the finish, a
/// restart in the evening.
#[test]
fn test_note_attempt_and_note_finished_record_a_day_and_ignore_an_evening_start() {
    let _guard = TRACKER_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *TRACKER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    let dir = TempDir::new("notes");
    let base = &dir.0;
    let mut chosen = selection(&[1, 2, 3]);
    let sent: HashSet<CoverageKey> = [key(1), key(2)].into();

    let mcx_end = tickvault_common::session_window::mcx_persist_end_secs_of_day_ist(day());

    // A start at or after Choice B MCX persist end (23:59 winter / 23:34 summer)
    // never opens a day.
    note_in(base, day(), mcx_end, &chosen, &sent, None);
    assert_eq!(read_day_in(base, day()).expect("read"), None);

    note_in(base, day(), 32_700, &chosen, &sent, None);
    let on_disk = read_in(base, day())
        .expect("read")
        .expect("first dial saved");
    assert!(!on_disk.finished);
    assert_eq!(on_disk.get(key(3)), Some(entry(SentState::NotSent, None)));

    // 2 is given back and 3 goes out; an unreadable selection keeps the last.
    let sent: HashSet<CoverageKey> = [key(1), key(3)].into();
    note_in(
        base,
        day(),
        32_760,
        &ContractSelection::default(),
        &sent,
        None,
    );
    let live = read_day_in(base, day()).expect("read").expect("live view");
    assert!(!live.selection_known);
    assert_eq!(live.room, on_disk.room, "the last good look still stands");
    assert!(live.room.is_some_and(|r| !r.is_cut()));
    assert_eq!(live.get(key(2)), Some(entry(SentState::NotSent, None)));

    // 2 goes out again and gets its own second; 3 never answers. A finish
    // after Choice B MCX persist end still counts for a process that watched
    // the day. Late stocks priced meanwhile, and the window was cut to fit them.
    chosen.atm_window_used = 22;
    let sent: HashSet<CoverageKey> = [key(1), key(2), key(3)].into();
    let unanswered: HashSet<CoverageKey> = [key(3)].into();
    note_in(base, day(), mcx_end, &chosen, &sent, Some(&unanswered));
    let done = read_in(base, day()).expect("read").expect("finish saved");
    assert!(done.finished && done.selection_known && done.complete);
    assert_eq!(done.room.and_then(|r| r.strikes_each_side), Some(22));
    assert!(done.room.is_some_and(RoomUse::is_cut));
    assert_eq!(done.get(key(1)), Some(entry(SentState::Sent, Some(32_700))));
    assert_eq!(
        done.get(key(2)),
        Some(entry(SentState::Sent, Some(mcx_end)))
    );
    assert_eq!(
        done.get(key(3)),
        Some(entry(SentState::Unanswered, Some(32_760)))
    );

    // An evening restart (15:53 deploy or 22:00 MCX restart) on a fresh day
    // STILL opens and records the day while < mcx_persist_end_secs_of_day_ist.
    let next = day().succ_opt().expect("next day");
    let deploy_1553 = 15 * 3_600 + 53 * 60;
    note_in(base, next, deploy_1553, &chosen, &HashSet::new(), None);
    let fresh = read_day_in(base, next).expect("read").expect("next day");
    assert_eq!(fresh.get(key(1)), Some(entry(SentState::NotSent, None)));
    // And the finished day is read from its file.
    assert_eq!(read_day_in(base, day()).expect("read"), Some(done));
}

#[test]
fn test_wave50_contract_coverage_drops_tracker_lock_before_disk_io_and_tracks_version() {
    let _guard = TRACKER_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *TRACKER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;

    let dir = TempDir::new("wave50-lock");
    let base = &dir.0;
    let d1 = NaiveDate::from_ymd_opt(2026, 12, 27).expect("date");
    let d2 = d1.succ_opt().expect("next day");
    let chosen = selection(&[1, 2]);
    let sent: HashSet<CoverageKey> = [key(1)].into();

    // 1. Both load_earlier and persist must run with TRACKER unlocked, while
    //    persist is serialized under PERSIST_LOCK; matching (date_ist, version)
    //    sets saved = true.
    let mut load_unlocked = false;
    let mut persist_tracker_unlocked = false;
    let mut persist_serialized = false;
    note_in_with(
        base,
        d1,
        32_700,
        &chosen,
        &sent,
        None,
        NoteHooks {
            load_earlier: |b: &Path, d: NaiveDate| {
                load_unlocked = TRACKER.try_lock().is_ok() && PERSIST_LOCK.try_lock().is_ok();
                earlier_record(b, d)
            },
            persist: |b: &Path, rec: &ContractDayRecord| {
                persist_tracker_unlocked = TRACKER.try_lock().is_ok();
                persist_serialized = PERSIST_LOCK.try_lock().is_err();
                save(b, rec)
            },
        },
    );
    assert!(
        load_unlocked,
        "TRACKER and PERSIST_LOCK must be unlocked before earlier_record"
    );
    assert!(
        persist_tracker_unlocked,
        "TRACKER must be dropped before save"
    );
    assert!(
        persist_serialized,
        "PERSIST_LOCK must serialize disk save() calls"
    );
    {
        let slot = TRACKER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tracker = slot.as_ref().expect("tracker installed");
        assert_eq!(tracker.date_ist, d1);
        assert_eq!(tracker.version, 1);
        assert!(tracker.saved);
    }

    // 2. Concurrent version advance during persist prevents stale write from
    //    marking tracker.saved = true.
    let empty_unanswered = HashSet::new();
    note_in_with(
        base,
        d1,
        32_760,
        &chosen,
        &sent,
        Some(&empty_unanswered),
        NoteHooks {
            load_earlier: earlier_record,
            persist: |_: &Path, _: &ContractDayRecord| {
                let mut slot = TRACKER
                    .try_lock()
                    .expect("TRACKER must be unlocked during finish persist");
                let tracker = slot.as_mut().expect("tracker present");
                assert!(
                    !tracker.saved,
                    "saved cleared while newer write is in flight"
                );
                tracker.version = tracker.version.wrapping_add(1);
                true
            },
        },
    );
    {
        let slot = TRACKER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tracker = slot.as_ref().expect("tracker present");
        assert_eq!(tracker.version, 3);
        assert!(
            !tracker.saved,
            "stale write must not set saved=true after version advanced"
        );
    }

    // 3. Concurrent day rollover during persist must not clobber the new day's
    //    tracker.saved flag.
    note_in_with(
        base,
        d1,
        32_800,
        &chosen,
        &sent,
        Some(&empty_unanswered),
        NoteHooks {
            load_earlier: earlier_record,
            persist: |_: &Path, _: &ContractDayRecord| {
                let mut slot = TRACKER
                    .try_lock()
                    .expect("TRACKER must be unlocked during rollover race persist");
                let mut rolled = Tracker::new(d2, ContractDayRecord::new(d2));
                rolled.version = 4; // intentionally same numeric version as d1's written_version
                *slot = Some(rolled);
                true
            },
        },
    );
    {
        let slot = TRACKER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tracker = slot.as_ref().expect("rolled tracker present");
        assert_eq!(tracker.date_ist, d2);
        assert!(
            !tracker.saved,
            "stale write from d1 must not mark d2 tracker saved even if version matches"
        );
    }

    // 4. Backward day rollover (d1 arriving after d2 is installed) must NOT
    //    clobber d2, read from disk, or persist.
    let mut backward_load_called = false;
    let mut backward_persist_called = false;
    note_in_with(
        base,
        d1,
        32_850,
        &chosen,
        &sent,
        None,
        NoteHooks {
            load_earlier: |b: &Path, d: NaiveDate| {
                backward_load_called = true;
                earlier_record(b, d)
            },
            persist: |b: &Path, rec: &ContractDayRecord| {
                backward_persist_called = true;
                save(b, rec)
            },
        },
    );
    assert!(
        !backward_load_called,
        "backward date must return before load_earlier"
    );
    assert!(
        !backward_persist_called,
        "backward date must not persist over a newer day"
    );
    {
        let slot = TRACKER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tracker = slot.as_ref().expect("d2 tracker preserved");
        assert_eq!(tracker.date_ist, d2);
        assert_eq!(tracker.version, 4);
    }

    // 5. Concurrent forward rollover to d2 while d1 is running load_earlier
    //    must NOT clobber d2 when d1 re-acquires TRACKER.
    *TRACKER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    let mut raced_persist_called = false;
    note_in_with(
        base,
        d1,
        32_900,
        &chosen,
        &sent,
        None,
        NoteHooks {
            load_earlier: |b: &Path, d: NaiveDate| {
                let mut slot = TRACKER
                    .try_lock()
                    .expect("TRACKER must be unlocked during load_earlier");
                let mut newer = Tracker::new(d2, ContractDayRecord::new(d2));
                newer.version = 9;
                *slot = Some(newer);
                earlier_record(b, d)
            },
            persist: |b: &Path, rec: &ContractDayRecord| {
                raced_persist_called = true;
                save(b, rec)
            },
        },
    );
    assert!(
        !raced_persist_called,
        "raced d1 must not persist after d2 won TRACKER during load_earlier"
    );
    {
        let slot = TRACKER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tracker = slot.as_ref().expect("d2 tracker preserved after race");
        assert_eq!(tracker.date_ist, d2);
        assert_eq!(tracker.version, 9);
    }

    *TRACKER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
}

#[test]
fn test_pre_register_contract_coverage_metrics_shows_every_reason_at_zero() {
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    metrics::with_local_recorder(&recorder, pre_register_contract_coverage_metrics);
    let page = handle.render();
    for reason in ["not_sent", "unanswered"] {
        let line = format!("{NOT_SUBSCRIBED_COUNTER}{{reason=\"{reason}\"}} 0");
        assert!(page.contains(&line), "{line} missing in:\n{page}");
    }
}

#[test]
fn test_read_contract_day_record_is_none_for_a_day_nobody_recorded() {
    let never = NaiveDate::from_ymd_opt(1999, 1, 1).expect("date");
    assert_eq!(read_contract_day_record(never).expect("absent"), None);
}

fn any_state() -> impl Strategy<Value = SentState> {
    prop_oneof![
        Just(SentState::Sent),
        Just(SentState::Unanswered),
        Just(SentState::NotSent),
        Just(SentState::Dropped),
    ]
}

/// Records as this module makes them: a contract has a first second exactly
/// when it was ever sent.
fn any_record() -> impl Strategy<Value = ContractDayRecord> {
    proptest::collection::hash_map(0_u64..12, (any_state(), 0_u32..86_400), 0..12).prop_map(
        |entries| {
            let mut record = ContractDayRecord::new(day());
            for (id, (state, secs)) in entries {
                let first = (state != SentState::NotSent).then_some(secs);
                record.insert(key(id), entry(state, first));
            }
            record
        },
    )
}

proptest! {
    /// Whatever two processes recorded: a contract that was ever on a socket
    /// is still named, with the earliest second; nothing is invented; and a
    /// contract that was on a socket never reads as "never subscribed".
    #[test]
    fn proptest_merge_restart_never_loses_a_contract_that_was_sent(
        before in any_record(),
        now in any_record(),
    ) {
        let merged = merge_restart(&before, &now);
        for (k, e) in merged.sorted() {
            let earliest = [before.get(k), now.get(k)]
                .into_iter()
                .flatten()
                .filter_map(|e| e.first_secs)
                .min();
            prop_assert_eq!(e.first_secs, earliest);
            prop_assert_eq!(e.state == SentState::NotSent, earliest.is_none());
        }
        for (k, e) in before.sorted() {
            prop_assert_eq!(
                merged.get(k).is_some(),
                e.first_secs.is_some() || now.get(k).is_some()
            );
        }
        for (k, _) in now.sorted() {
            prop_assert!(merged.get(k).is_some());
        }
        // Reading the file back and merging again changes nothing.
        prop_assert_eq!(merge_restart(&before, &merged), merged);
    }
}
