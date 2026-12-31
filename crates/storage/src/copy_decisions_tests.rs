//! Tests of the copy-decisions log (Quote 68 step 5).

use super::*;
use proptest::prelude::*;

/// 2026-12-28 10:00:00 IST in UTC nanos: a frame number of that day.
const SEQ0: u64 = 1_798_432_200_000_000_000;

fn dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "tv-copy-decisions-{tag}-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
    ));
    std::fs::create_dir_all(&d).expect("dir");
    d
}

fn read_all(d: &Path) -> DayDecisions {
    let mut all = DayDecisions::default();
    for (_, p) in list_local_files(d).expect("list") {
        all.add(&decode(&std::fs::read(p).expect("read")).expect("decode"));
    }
    all
}

#[test]
fn test_note_hand_off_and_close_round_trip_through_the_files() {
    let d = dir("round");
    let mut log = CopyDecisionLog::start(d.clone(), "abc123");
    log.note(SEQ0, false);
    log.note(SEQ0 + 1, true);
    log.hand_off();
    log.note(SEQ0 + 2, true);
    log.close();
    let mut files = list_local_files(&d).expect("list");
    // The start also opened today's file; the newest one is closed.
    let newest = files.last().expect("a file").1.clone();
    let newest = decode(&std::fs::read(newest).expect("read")).expect("decode");
    assert!(newest.closed, "a clean shutdown closes the newest file");
    files.retain(|(day, _)| day == "2026-12-28");
    assert_eq!(files.len(), 1, "one file per process and day: {files:?}");
    let one = decode(&std::fs::read(&files[0].1).expect("read")).expect("decode");
    assert!(!one.torn);
    assert_eq!(one.day, ist_day_of_seq(SEQ0));
    assert_eq!(one.process_start_nanos, process_stamp_nanos());
    assert_eq!(
        one.verdicts,
        vec![(SEQ0, false), (SEQ0 + 1, true), (SEQ0 + 2, true)]
    );
    assert!(one.holes.is_empty());
    assert!(is_this_process(&files[0].1));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn test_off_records_nothing_and_close_is_safe() {
    let mut log = CopyDecisionLog::off();
    log.note(SEQ0, true);
    log.hand_off();
    log.close();
    assert!(log.words.is_empty() && log.hole.is_none());
}

/// A buffer nobody takes fills, then every further verdict widens a hole that
/// lands with the next block: never silently missing.
#[test]
fn test_a_full_buffer_always_writes_a_hole() {
    let (tx, rx) = std::sync::mpsc::sync_channel::<Block>(1);
    let (spent_tx, spent_rx) = std::sync::mpsc::sync_channel::<Vec<u64>>(4);
    let mut log = CopyDecisionLog {
        words: Vec::with_capacity(4),
        hole: None,
        to_thread: Some(tx),
        spent: Some(spent_rx),
        ..CopyDecisionLog::off()
    };
    for i in 0..7 {
        log.note(SEQ0 + i, false);
    }
    assert_eq!(log.words.len(), 4, "no growth past the reserve");
    assert_eq!(
        log.hole,
        Some(Hole {
            low_seq: SEQ0 + 4,
            high_seq: SEQ0 + 6,
            words: 3
        })
    );
    log.hand_off();
    assert_eq!(log.words.len(), 4, "no spare buffer: kept, not dropped");
    spent_tx.try_send(Vec::with_capacity(4)).expect("spare");
    log.hand_off();
    let block = rx.try_recv().expect("handed over");
    assert_eq!(block.words.len(), 4);
    assert_eq!(block.hole.expect("the hole goes with it").words, 3);
    assert!(log.hole.is_none() && log.words.is_empty());

    let d = dir("hole");
    DecisionFiles::new(d.clone(), "c").write(&block.words, block.hole);
    let day = read_all(&d);
    assert_eq!((day.len(), day.holes.len()), (4, 1));
    assert_eq!(day.verdict(SEQ0 + 5), CopyVerdict::Unknown);
    let _ = std::fs::remove_dir_all(&d);
}

/// A refused write leaves a hole over its words, written with the next block.
#[test]
fn test_a_failed_write_becomes_a_hole_in_the_next_block() {
    let d = dir("fail");
    let blocked = d.join("2026-12-28");
    std::fs::write(&blocked, b"a file where the day folder goes").expect("block");
    let mut files = DecisionFiles::new(d.clone(), "c");
    files.write(&[SEQ0, (SEQ0 + 1) | DROPPED_BIT], None);
    assert_eq!(files.hole.expect("hole").words, 2);
    std::fs::remove_file(&blocked).expect("unblock");
    files.write(&[SEQ0 + 9], None);
    assert!(files.hole.is_none());
    let day = read_all(&d);
    assert_eq!(day.verdict(SEQ0 + 9), CopyVerdict::Kept);
    assert_eq!(
        day.holes,
        vec![Hole {
            low_seq: SEQ0,
            high_seq: SEQ0 + 1,
            words: 2
        }]
    );
    let _ = std::fs::remove_dir_all(&d);
}

/// A replay over midnight whose older day refuses its write: the hole must end
/// in THAT day's file. In the newer day's file the older day read as complete,
/// and its twice-subscribed packets would rebuild twice with nothing said.
#[test]
fn test_regression_a_hole_is_written_into_its_own_days_file() {
    let d = dir("hole-day");
    let day = u64::try_from(NANOS_PER_DAY).expect("fits");
    let blocked = d.join("2026-12-27");
    std::fs::write(&blocked, b"in the way").expect("block");
    let mut files = DecisionFiles::new(d.clone(), "c");
    files.write(&[SEQ0 - day, SEQ0], None);
    assert_eq!(files.hole.expect("still waiting").low_seq, SEQ0 - day);
    assert_eq!(files.settled_words, 0, "its day does not know of it yet");
    std::fs::remove_file(&blocked).expect("unblock");
    files.write(&[SEQ0 + 1], None);
    assert!(files.hole.is_none());
    assert_eq!(files.settled_words, 3);
    let on = |name: &str| {
        let mut one = DayDecisions::default();
        for (n, p) in list_local_files(&d).expect("list") {
            if n == name {
                one.add(&decode(&std::fs::read(p).expect("read")).expect("decode"));
            }
        }
        one
    };
    let older = on("2026-12-27");
    assert_eq!(older.holes.len(), 1, "the day that lost a verdict says so");
    assert_eq!(older.holes[0].low_seq, SEQ0 - day);
    let newer = on("2026-12-28");
    assert!(newer.holes.is_empty(), "this day lost nothing");
    assert_eq!(newer.len(), 2);
    let _ = std::fs::remove_dir_all(&d);
}

/// A hole from a month-old replayed frame up to a live one is in the newest
/// day's file too: with only its first days marked, today read as complete.
#[test]
fn test_regression_a_long_hole_reaches_its_newest_day() {
    let d = dir("hole-long");
    let day = u64::try_from(NANOS_PER_DAY).expect("fits");
    let mut files = DecisionFiles::new(d.clone(), "c");
    let long = Hole {
        low_seq: SEQ0 - 30 * day,
        high_seq: SEQ0,
        words: 2,
    };
    files.write(&[], Some(long));
    assert!(files.hole.is_none());
    let days: Vec<String> = list_local_files(&d)
        .expect("list")
        .into_iter()
        .filter(|(_, p)| {
            decode(&std::fs::read(p).expect("read"))
                .expect("decode")
                .holes
                == vec![long]
        })
        .map(|(n, _)| n)
        .collect();
    assert_eq!(days.first().map(String::as_str), Some("2026-11-28"));
    assert_eq!(days.last().map(String::as_str), Some("2026-12-28"));
    assert_eq!(days.len(), 22, "eleven days at each end");
    let _ = std::fs::remove_dir_all(&d);
}

/// A replay of yesterday's frames writes yesterday's file.
#[test]
fn test_words_are_filed_under_the_day_of_their_frame() {
    let d = dir("days");
    let day = u64::try_from(NANOS_PER_DAY).expect("fits");
    let mut files = DecisionFiles::new(d.clone(), "c");
    files.write(&[SEQ0 - day, SEQ0, SEQ0 + 1], None);
    let names: Vec<String> = list_local_files(&d)
        .expect("list")
        .into_iter()
        .map(|(n, _)| n)
        .collect();
    assert_eq!(names, vec!["2026-12-27", "2026-12-28"]);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn test_verdict_kept_wins_over_dropped_across_processes() {
    let mut day = DayDecisions::default();
    let file = |verdicts: Vec<(u64, bool)>| DecodedFile {
        verdicts,
        ..DecodedFile::default()
    };
    assert!(day.is_empty());
    day.add(&file(vec![(1, true), (2, true)]));
    day.add(&file(vec![(1, false), (3, false)]));
    assert_eq!(day.verdict(1), CopyVerdict::Kept);
    assert_eq!(day.verdict(2), CopyVerdict::Dropped);
    assert_eq!(day.verdict(3), CopyVerdict::Kept);
    assert_eq!(day.verdict(4), CopyVerdict::Unknown);
    assert_eq!((day.len(), day.files), (3, 2));
}

/// The earlier process's file, under another start time.
fn as_process(d: &Path, stamp: i64) {
    for (_, path) in list_local_files(d).expect("list") {
        if is_this_process(&path) {
            let name = path.file_name().and_then(|n| n.to_str()).expect("name");
            let other = name.replace(&process_stamp_nanos().to_string(), &stamp.to_string());
            std::fs::rename(&path, path.with_file_name(other)).expect("rename");
        }
    }
}

/// A process killed between a verdict and its sync leaves a recorded hole:
/// from just before its last word to the last frame the recording holds, in
/// every day it touches, written once. A clean shutdown leaves none.
#[test]
fn test_a_killed_process_leaves_a_recorded_hole_and_a_clean_one_does_not() {
    let d = dir("killed");
    DecisionFiles::new(d.clone(), "c").write(&[SEQ0, SEQ0 + 5], None);
    as_process(&d, 17);
    let last_frame = SEQ0 + 2 * REPLAY_REORDER_SLACK_SEQ;
    let start = i64::try_from(last_frame).expect("fits") + 1;
    DecisionFiles::new(d.clone(), "c").begin(start, last_frame);
    let day = read_all(&d);
    assert_eq!(
        day.holes,
        vec![Hole {
            low_seq: SEQ0 + 5 - REPLAY_REORDER_SLACK_SEQ,
            high_seq: last_frame,
            words: 0
        }]
    );
    assert_eq!(day.verdict(SEQ0 + 5), CopyVerdict::Kept);
    // The note keeps the next start from writing it again.
    DecisionFiles::new(d.clone(), "c").begin(start, last_frame);
    assert_eq!(read_all(&d).holes.len(), 1);
    let _ = std::fs::remove_dir_all(&d);

    let d = dir("clean");
    let mut files = DecisionFiles::new(d.clone(), "c");
    files.write(&[SEQ0], None);
    files.write_closed();
    as_process(&d, 17);
    DecisionFiles::new(d.clone(), "c").begin(start, last_frame);
    assert!(read_all(&d).holes.is_empty());
    let _ = std::fs::remove_dir_all(&d);
}

/// A clean shutdown right after a replay of older frames: the last write went
/// to an older day's file, and the next start still reads "closed".
#[test]
fn test_regression_a_clean_shutdown_after_a_replay_of_older_days_leaves_no_hole() {
    let d = dir("replayed");
    let day = u64::try_from(NANOS_PER_DAY).expect("fits");
    let mut files = DecisionFiles::new(d.clone(), "c");
    files.begin(i64::try_from(SEQ0).expect("fits"), SEQ0 - 1);
    files.write(&[SEQ0 - day], None);
    files.write_closed();
    as_process(&d, 17);
    let start = i64::try_from(SEQ0).expect("fits") + 1;
    DecisionFiles::new(d.clone(), "c").begin(start, SEQ0 + 5);
    assert!(read_all(&d).holes.is_empty());
    let _ = std::fs::remove_dir_all(&d);
}

/// The upload may delete a killed process's newest file only after a start has
/// written its hole, and never before that process's older files.
#[test]
fn test_may_remove_keeps_the_trace_of_a_kill_until_its_hole_is_written() {
    let d = dir("remove");
    let day = u64::try_from(NANOS_PER_DAY).expect("fits");
    DecisionFiles::new(d.clone(), "c").write(&[SEQ0 - day, SEQ0], None);
    as_process(&d, 17);
    let files = list_local_files(&d).expect("list");
    let (older, newest) = (&files[0].1, &files[1].1);
    assert!(may_remove(&d, older).expect("read"));
    assert!(
        !may_remove(&d, newest).expect("read"),
        "no hole written yet"
    );
    let start = i64::try_from(SEQ0).expect("fits") + 1;
    DecisionFiles::new(d.clone(), "c").begin(start, SEQ0 + 5);
    assert!(
        !may_remove(&d, newest).expect("read"),
        "the older file would read as another kill"
    );
    std::fs::remove_file(older).expect("remove");
    assert!(may_remove(&d, newest).expect("read"));
    assert!(!may_remove(&d, Path::new("notes.txt")).expect("read"));
    let _ = std::fs::remove_dir_all(&d);

    let d = dir("remove-closed");
    let mut files = DecisionFiles::new(d.clone(), "c");
    files.write(&[SEQ0], None);
    files.write_closed();
    as_process(&d, 17);
    let closed = list_local_files(&d).expect("list")[0].1.clone();
    assert!(may_remove(&d, &closed).expect("read"));
    let _ = std::fs::remove_dir_all(&d);
}

/// A kill before the first word: the file opened at start is the trace, and a
/// hole over midnight is written into both days.
#[test]
fn test_a_kill_before_the_first_word_leaves_a_hole_in_every_day() {
    let d = dir("first");
    let day = u64::try_from(NANOS_PER_DAY).expect("fits");
    let started = i64::try_from(SEQ0).expect("fits");
    DecisionFiles::new(d.clone(), "c").begin(started, SEQ0 - 1);
    assert_eq!(list_local_files(&d).expect("list").len(), 1);
    as_process(&d, started);
    let killed = killed_processes(&d, 1, SEQ0 + day).expect("read");
    assert_eq!(killed.len(), 1);
    DecisionFiles::new(d.clone(), "c").begin(started + 1, SEQ0 + day);
    let mut days = Vec::new();
    for (name, path) in list_local_files(&d).expect("list") {
        let file = decode(&std::fs::read(path).expect("read")).expect("decode");
        if !file.holes.is_empty() {
            days.push(name);
        }
    }
    assert_eq!(days, vec!["2026-12-28", "2026-12-29"]);
    let _ = std::fs::remove_dir_all(&d);
}

/// A verdict counts as settled only once it is on disk, as a word or inside a
/// written hole.
#[test]
fn test_wait_settled_needs_the_words_on_disk() {
    let d = dir("settled");
    let mut log = CopyDecisionLog::start(d.clone(), "c");
    let progress = log.progress().expect("running");
    assert!(progress.wait_settled(u64::MAX - 1, 0), "nothing noted yet");
    log.note(SEQ0, false);
    assert!(
        !progress.wait_settled(SEQ0, 5),
        "still in the drain's buffer"
    );
    log.hand_off();
    assert!(progress.wait_settled(SEQ0, 5_000));
    // The drain goes on judging newer frames while a writer asks for its own
    // batch: they do not hold it back, and the batch that holds them waits.
    log.note(SEQ0 + 9, true);
    assert!(progress.wait_settled(SEQ0 + 8, 0));
    assert!(!progress.wait_settled(SEQ0 + 9, 5));
    log.close();
    assert!(
        progress.wait_settled(SEQ0 + 9, 0),
        "written at the shutdown"
    );
    assert!(CopyDecisionLog::off().progress().is_none());
    let _ = std::fs::remove_dir_all(&d);

    let d = dir("settled-hole");
    let blocked = d.join("2026-12-28");
    std::fs::write(&blocked, b"in the way").expect("block");
    let mut files = DecisionFiles::new(d.clone(), "c");
    files.write(&[SEQ0], None);
    assert_eq!(files.settled_words, 0, "refused by the disk");
    std::fs::remove_file(&blocked).expect("unblock");
    files.write(&[SEQ0 + 1], None);
    assert_eq!(files.settled_words, 2, "the hole landed with the next word");
    let _ = std::fs::remove_dir_all(&d);
}

/// After one refusal a packet no longer tries the queue; the flush arm does.
#[test]
fn test_a_refused_hand_off_is_retried_by_the_arm_only() {
    let (tx, rx) = std::sync::mpsc::sync_channel::<Block>(1);
    let (spent_tx, spent_rx) = std::sync::mpsc::sync_channel::<Vec<u64>>(4);
    let mut log = CopyDecisionLog {
        words: Vec::with_capacity(COPY_DECISIONS_BUFFER_WORDS),
        to_thread: Some(tx),
        spent: Some(spent_rx),
        ..CopyDecisionLog::off()
    };
    for i in 0..=HAND_OFF_WORDS as u64 {
        log.note(SEQ0 + i, false);
    }
    assert!(log.refused, "no spent buffer");
    spent_tx.try_send(Vec::with_capacity(4)).expect("spare");
    log.note(SEQ0, false);
    assert!(rx.try_recv().is_err(), "the packet did not try again");
    log.hand_off();
    assert!(!log.refused && rx.try_recv().is_ok());
}

/// The after-close pass reads one span of a day, joined over every file.
#[test]
fn test_read_local_returns_only_the_span() {
    let d = dir("span");
    DecisionFiles::new(d.clone(), "c").write(
        &[SEQ0, (SEQ0 + 1) | DROPPED_BIT, (SEQ0 + 2) | DROPPED_BIT],
        None,
    );
    as_process(&d, 17);
    DecisionFiles::new(d.clone(), "c").write(&[SEQ0 + 2, (SEQ0 + 9) | DROPPED_BIT], None);
    let got = DayDecisions::read_local(&d, SEQ0 + 1, SEQ0 + 3).expect("read");
    assert_eq!(got.len(), 2);
    assert_eq!(got.verdict(SEQ0 + 1), CopyVerdict::Dropped);
    assert_eq!(got.verdict(SEQ0 + 2), CopyVerdict::Kept, "a replay kept it");
    assert_eq!(got.verdict(SEQ0 + 9), CopyVerdict::Unknown);
    let day = u64::try_from(NANOS_PER_DAY).expect("fits");
    let other = DayDecisions::read_local(&d, SEQ0 + day, SEQ0 + day + 1).expect("read");
    assert_eq!((other.files, other.len()), (0, 0));
    assert!(DayDecisions::read_local(&d.join("absent"), 1, 2).is_ok());
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn test_decode_refuses_foreign_files_and_flags_every_cut() {
    assert!(decode(b"").is_err());
    assert!(decode(&[0; 200]).is_err());
    let d = dir("cut");
    DecisionFiles::new(d.clone(), "c").write(&[SEQ0, SEQ0 + 1], None);
    let path = list_local_files(&d).expect("list")[0].1.clone();
    let whole = std::fs::read(&path).expect("read");
    for cut in HEADER_BYTES + 1..whole.len() {
        let got = decode(&whole[..cut]).expect("header intact");
        assert!(got.torn, "cut at {cut}");
        assert!(got.verdicts.is_empty(), "a torn block yields nothing");
    }
    for at in HEADER_BYTES..whole.len() {
        let mut bad = whole.clone();
        bad[at] ^= 0x01;
        assert!(decode(&bad).expect("header").torn, "flip at {at}");
    }
    let _ = std::fs::remove_dir_all(&d);
}

/// A torn file is never appended to, or the blocks after the tear would be
/// unreadable.
#[test]
fn test_a_torn_file_gets_a_new_name() {
    let d = dir("torn");
    DecisionFiles::new(d.clone(), "c").write(&[SEQ0], None);
    let path = list_local_files(&d).expect("list")[0].1.clone();
    let whole = std::fs::read(&path).expect("read");
    std::fs::write(&path, &whole[..whole.len() - 1]).expect("tear");
    DecisionFiles::new(d.clone(), "c").write(&[SEQ0 + 1], None);
    assert_eq!(list_local_files(&d).expect("list").len(), 2);
    let day = read_all(&d);
    assert_eq!(day.torn_files, 1);
    assert_eq!(day.verdict(SEQ0 + 1), CopyVerdict::Kept);
    let _ = std::fs::remove_dir_all(&d);
}

/// A full disk makes a file and refuses its header, twice a second: the empty
/// file must not keep its name, or 1,000 tries use up the day's names, and a
/// part already found torn is not read again on every try.
#[test]
fn test_regression_a_full_disk_does_not_use_up_the_days_file_names() {
    let d = dir("names");
    let empty = d.join("copy-decisions-1.tvcd");
    std::fs::write(&empty, b"").expect("empty file");
    let full = std::io::Error::from(std::io::ErrorKind::StorageFull);
    assert!(keep_if_started(&empty, Err(full)).is_err());
    assert!(!empty.exists(), "the name is free again");
    std::fs::write(&empty, b"header").expect("file");
    assert!(keep_if_started(&empty, Ok(())).is_ok());
    assert!(empty.exists());
    std::fs::remove_file(&empty).expect("clean");

    let mut files = DecisionFiles::new(d.clone(), "c");
    files.write(&[SEQ0], None);
    let day = ist_day_of_seq(SEQ0);
    let path = list_local_files(&d).expect("list")[0].1.clone();
    let whole = std::fs::read(&path).expect("read");
    std::fs::write(&path, &whole[..whole.len() - 1]).expect("tear");
    files.open = None;
    files.write(&[SEQ0 + 1], None);
    assert_eq!(files.first_whole_part, (day, 1), "part 0 is not read again");
    assert_eq!(read_all(&d).verdict(SEQ0 + 1), CopyVerdict::Kept);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn test_cold_key_sits_beside_the_raw_frames_and_is_recognised() {
    let p = Path::new("data/copy-decisions/2026-12-28/copy-decisions-17.tvcd");
    let key = cold_key("2026-12-28", p).expect("key");
    assert_eq!(key, "raw-frames/2026-12-28/copy-decisions-17.tvcd.gz");
    assert!(is_decisions_key(&key));
    assert!(is_decisions_key(
        "raw-frames/2026-12-28/copy-decisions-17.tvcd.sha-0a1b.gz"
    ));
    assert!(!is_decisions_key(
        "raw-frames/2026-12-28/ws-frames-1.wal.gz"
    ));
    assert!(
        crate::raw_frame_fetch::segment_name_of_key(&key).is_none(),
        "the raw segment lister must keep ignoring it"
    );
    assert!(!is_this_process(p));
}

proptest! {
    /// Every verdict given to the thread's half comes back, in order, however
    /// the words are cut into hand-offs.
    #[test]
    fn proptest_every_verdict_round_trips(
        words in proptest::collection::vec((0_u64..1 << 40, any::<bool>()), 0..400),
        cut in 1_usize..50,
    ) {
        let d = dir("prop");
        let mut files = DecisionFiles::new(d.clone(), "c");
        let raw: Vec<u64> = words
            .iter()
            .map(|(o, dropped)| (SEQ0 + o) | if *dropped { DROPPED_BIT } else { 0 })
            .collect();
        for part in raw.chunks(cut) {
            files.write(part, None);
        }
        let mut back = Vec::new();
        for (_, p) in list_local_files(&d).expect("list") {
            back.extend(decode(&std::fs::read(p).expect("read")).expect("decode").verdicts);
        }
        let want: Vec<(u64, bool)> = words.iter().map(|(o, x)| (SEQ0 + o, *x)).collect();
        prop_assert_eq!(back, want);
        let _ = std::fs::remove_dir_all(&d);
    }
}

#[test]
fn test_decision_files_pre_resolves_counters_and_records_verdicts_and_holes() {
    use std::collections::HashMap;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Rec {
        registrations: AtomicU64,
        counts: Arc<Mutex<HashMap<String, u64>>>,
    }
    struct Handle {
        counts: Arc<Mutex<HashMap<String, u64>>>,
        key: String,
    }
    impl metrics::CounterFn for Handle {
        fn increment(&self, value: u64) {
            let mut m = self
                .counts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *m.entry(self.key.clone()).or_insert(0) += value;
        }
        fn absolute(&self, value: u64) {
            let mut m = self
                .counts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            m.insert(self.key.clone(), value);
        }
    }
    impl metrics::Recorder for Rec {
        fn describe_counter(
            &self,
            _: metrics::KeyName,
            _: Option<metrics::Unit>,
            _: metrics::SharedString,
        ) {
        }
        fn describe_gauge(
            &self,
            _: metrics::KeyName,
            _: Option<metrics::Unit>,
            _: metrics::SharedString,
        ) {
        }
        fn describe_histogram(
            &self,
            _: metrics::KeyName,
            _: Option<metrics::Unit>,
            _: metrics::SharedString,
        ) {
        }
        fn register_counter(
            &self,
            key: &metrics::Key,
            _: &metrics::Metadata<'_>,
        ) -> metrics::Counter {
            self.registrations.fetch_add(1, Ordering::Relaxed);
            let label = key
                .labels()
                .find(|l| l.key() == "copy")
                .map_or("", |l| l.value());
            let full = if label.is_empty() {
                key.name().to_owned()
            } else {
                format!("{}:{label}", key.name())
            };
            metrics::Counter::from_arc(Arc::new(Handle {
                counts: Arc::clone(&self.counts),
                key: full,
            }))
        }
        fn register_gauge(&self, _: &metrics::Key, _: &metrics::Metadata<'_>) -> metrics::Gauge {
            metrics::Gauge::noop()
        }
        fn register_histogram(
            &self,
            _: &metrics::Key,
            _: &metrics::Metadata<'_>,
        ) -> metrics::Histogram {
            metrics::Histogram::noop()
        }
    }

    let d = dir("preresolved-counters");
    let rec = Rec::default();
    let mut files = metrics::with_local_recorder(&rec, || DecisionFiles::new(d.clone(), "c"));
    assert_eq!(
        rec.registrations.load(Ordering::Relaxed),
        3,
        "dropped, kept, and hole counters are resolved once at construction"
    );
    metrics::with_local_recorder(&rec, || {
        files.write(&[SEQ0, (SEQ0 + 1) | DROPPED_BIT, SEQ0 + 2], None);
        files.write(
            &[(SEQ0 + 3) | DROPPED_BIT],
            Some(Hole {
                low_seq: SEQ0 + 4,
                high_seq: SEQ0 + 5,
                words: 2,
            }),
        );
    });
    assert_eq!(
        rec.registrations.load(Ordering::Relaxed),
        3,
        "writes must perform zero additional registry lookups"
    );
    let snap = rec
        .counts
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    assert_eq!(
        snap.get(&format!("{COPY_DECISIONS_COUNTER}:kept")).copied(),
        Some(2)
    );
    assert_eq!(
        snap.get(&format!("{COPY_DECISIONS_COUNTER}:dropped"))
            .copied(),
        Some(2)
    );
    assert_eq!(snap.get(COPY_DECISIONS_HOLE_COUNTER).copied(), Some(2));
    let _ = std::fs::remove_dir_all(&d);
}
