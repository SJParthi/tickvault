use super::*;
use crate::contract_quality::gate::EntryBlock;
use crate::contract_quality::socket_log::read_socket_log;
use tickvault_common::types::ExchangeSegment;
use tickvault_core::websocket::pool_supervisor::SubscribeInstrument;

/// 2026-12-24 00:00 IST as IST epoch nanos.
const MIDNIGHT: i64 = 1_798_070_400_000_000_000;
const SPOT: ContractKey = (13, 0);
const OPTION: ContractKey = (50_001, 2);

fn at(secs: i64) -> i64 {
    MIDNIGHT + secs * 1_000_000_000
}

fn date() -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 12, 24).expect("date")
}

fn instrument(key: ContractKey) -> SubscribeInstrument {
    SubscribeInstrument {
        security_id: key.0,
        segment: if key.1 == 0 {
            ExchangeSegment::IdxI
        } else {
            ExchangeSegment::NseFno
        },
    }
}

fn folder(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("tv_cq_live_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// Sockets `up` have sent a frame; nothing is marked down.
fn sockets(up: &'static [u8]) -> SocketsNow {
    SocketsNow::judge(0, |s| up.contains(&s).then_some(1), 1, 0)
}

fn inputs(
    secs: i64,
    book: Option<&Arc<SubscribeReconcile>>,
    backup: &[ContractKey],
    connected: SocketsNow,
) -> PollInputs {
    PollInputs {
        now_ist_ns: at(secs),
        now: Instant::now(),
        book: book.map(Arc::clone),
        backup: backup.to_vec(),
        connected,
        feed_health: None,
    }
}

#[test]
fn test_poll_writes_the_day_record_and_publishes_the_live_map() {
    let dir = folder("record");
    let gate = crate::contract_quality::gate::default_gate();
    gate.configure(true, false);
    let mut poller = Poller::new(ContractQualityConfig::default(), dir.clone(), gate);
    let (book, _rounds) = SubscribeReconcile::new(false);
    let (tx0, _rx0) = tokio::sync::mpsc::channel(1);
    let (tx3, _rx3) = tokio::sync::mpsc::channel(1);
    book.record_subscribed(&tx0, &[instrument(SPOT)]);
    book.note_wire_slot(&tx0, 0);
    book.record_subscribed(&tx3, &[instrument(OPTION)]);
    book.note_wire_slot(&tx3, 3);

    let both = sockets(&[0, 3]);
    poller.poll(&inputs(31_000, None, &[OPTION], both));
    poller.poll(&inputs(31_005, Some(&book), &[OPTION], both));
    let spot = poller.live[&OPTION];
    assert_eq!((spot.primary, spot.backup), (Some(3), Some(0)));
    assert_eq!(poller.live[&SPOT].backup, None);
    // Socket 3 stops at 36_000 and is seen down until 36_060.
    poller.poll(&inputs(36_000, Some(&book), &[OPTION], sockets(&[0])));
    poller.poll(&inputs(36_060, Some(&book), &[OPTION], sockets(&[0])));
    poller.poll(&inputs(36_065, Some(&book), &[OPTION], both));
    // The lane ends.
    poller.poll(&inputs(59_400, None, &[OPTION], both));

    let day = read_socket_log(&dir, date())
        .expect("read")
        .expect("a file");
    assert_eq!(day.malformed, 0);
    assert_eq!(day.downs, [(3, (36_000, 36_060))]);
    let option = &day.contracts[&OPTION];
    assert_eq!(option.primary[0].slot, Some(3));
    assert_eq!(option.primary[0].span, (31_005, 59_400));
    assert_eq!(option.backup[0].span, (31_005, 59_400));
    assert!(poller.live.is_empty(), "nothing is on a socket any more");
    assert_eq!(day.app_silent, [(0, 31_000), (59_490, 86_400)]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Regression (2026-12-24): nothing told the feeds screens how many
/// instruments are listened to, so the Live Board said 0 all day.
#[test]
fn test_regression_poll_gives_the_feeds_screens_the_instrument_count() {
    let dir = folder("count");
    let gate = crate::contract_quality::gate::default_gate();
    let mut poller = Poller::new(ContractQualityConfig::default(), dir.clone(), gate);
    let (book, _rounds) = SubscribeReconcile::new(false);
    let (tx, _rx) = tokio::sync::mpsc::channel(1);
    let screens = Arc::new(FeedHealthRegistry::new());
    let mut poll = |secs, book: Option<&Arc<SubscribeReconcile>>| {
        poller.poll(&PollInputs {
            feed_health: Some(Arc::clone(&screens)),
            ..inputs(secs, book, &[], sockets(&[0]))
        });
        let input = screens.snapshot(Feed::Dhan, true, true, true, 0).input;
        (input.subscribed_stocks, input.subscribed_indices)
    };
    book.record_subscribed(&tx, &[instrument(SPOT), instrument(OPTION)]);
    assert_eq!(poll(33_000, Some(&book)), (1, 1));
    // A late top-up, then the end of the lane.
    book.record_subscribed(&tx, &[instrument((50_002, 2)), instrument((50_003, 2))]);
    assert_eq!(poll(33_300, Some(&book)), (3, 1));
    assert_eq!(poll(59_400, None), (0, 0));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_poll_over_midnight_starts_a_new_day_with_everything_held() {
    let dir = folder("midnight");
    let gate = crate::contract_quality::gate::default_gate();
    let mut poller = Poller::new(ContractQualityConfig::default(), dir.clone(), gate);
    let (book, _rounds) = SubscribeReconcile::new(false);
    let (tx, _rx) = tokio::sync::mpsc::channel(1);
    book.record_subscribed(&tx, &[instrument(OPTION)]);
    book.note_wire_slot(&tx, 1);
    poller.poll(&inputs(86_390, Some(&book), &[], sockets(&[1])));
    poller.poll(&inputs(86_403, Some(&book), &[], sockets(&[1])));
    let next = date().succ_opt().expect("date");
    let day = read_socket_log(&dir, next).expect("read").expect("a file");
    assert_eq!(day.contracts[&OPTION].primary[0].span, (0, 86_400));
    assert_eq!(day.app_silent, [(93, 86_400)], "it was running at midnight");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_poll_a_failed_write_is_written_whole_later() {
    let dir = folder("retry");
    // A file where the folder should be: every append fails.
    std::fs::write(&dir, "x").expect("write");
    let gate = crate::contract_quality::gate::default_gate();
    let mut poller = Poller::new(ContractQualityConfig::default(), dir.clone(), gate);
    let (book, _rounds) = SubscribeReconcile::new(false);
    let (tx, _rx) = tokio::sync::mpsc::channel(1);
    book.record_subscribed(&tx, &[instrument(OPTION)]);
    book.note_wire_slot(&tx, 1);
    poller.poll(&inputs(31_000, Some(&book), &[], sockets(&[1])));
    assert!(poller.write_failing);
    std::fs::remove_file(&dir).expect("remove");
    poller.poll(&inputs(31_005, Some(&book), &[], sockets(&[1])));
    assert!(!poller.write_failing);
    let day = read_socket_log(&dir, date())
        .expect("read")
        .expect("a file");
    assert_eq!(day.contracts.len(), 1);
    assert_eq!(day.app_silent[0], (0, 31_005), "its first line that landed");
    // Failing again and recovering is the same process, never a stop.
    std::fs::remove_dir_all(&dir).expect("remove");
    std::fs::write(&dir, "x").expect("write");
    poller.poll(&inputs(31_100, Some(&book), &[], sockets(&[1])));
    assert!(poller.write_failing);
    std::fs::remove_file(&dir).expect("remove");
    poller.poll(&inputs(40_000, Some(&book), &[], sockets(&[1])));
    let day = read_socket_log(&dir, date())
        .expect("read")
        .expect("a file");
    assert_eq!(day.app_silent, [(40_090, 86_400)]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_watch_book_is_dropped_with_its_lane() {
    let (book, _rounds) = SubscribeReconcile::new(false);
    watch_book(&book);
    assert!(watched_book().is_some_and(|b| Arc::ptr_eq(&b, &book)));
    drop(book);
    assert!(watched_book().is_none(), "a finished lane is not held");
}

fn needed(keys: &[ContractKey]) -> Needed {
    let mut keys = keys.to_vec();
    keys.sort_unstable();
    Needed {
        strategy: "demo".to_owned(),
        version: 1,
        keys,
        held_only: Vec::new(),
    }
}

/// `[contract_quality] gate_enabled` with `[live_fill] restart_safe`: a trade
/// held from before a restart is in a contract no socket carries any more. It
/// is named, and the strategy's own list, all live, keeps its new entries.
#[test]
fn test_regression_a_held_contract_off_the_feed_never_stops_new_entries() {
    const GONE: ContractKey = (77_777, 2);
    let spot = LiveSpot {
        primary: Some(0),
        backup: None,
    };
    let live = LiveMap::from_iter([(SPOT, spot), (OPTION, spot)]);
    let mut list = needed(&[SPOT, OPTION, GONE]);
    list.held_only = vec![GONE];
    let mut watch = NeedsWatch::default();
    let (check, enough, _) = watch.judge(1, &list, &live, sockets(&[0]), 100);
    assert_eq!(check.missing, [GONE], "still named");
    assert!(enough, "100% of the strategy's own instruments arrive");
    // One of its own missing still stops them.
    let live = LiveMap::from_iter([(SPOT, spot)]);
    let (check, enough, _) = watch.judge(1, &list, &live, sockets(&[0]), 100);
    assert_eq!(check.missing, [OPTION, GONE]);
    assert!(!enough);
}

#[test]
fn test_judge_says_each_change_once() {
    let mut live = LiveMap::default();
    for (key, slot) in [(SPOT, 0), (OPTION, 3)] {
        live.insert(
            key,
            LiveSpot {
                primary: Some(slot),
                backup: None,
            },
        );
    }
    let needed = needed(&[SPOT, OPTION]);
    let mut watch = NeedsWatch::default();
    let all = sockets(&[0, 3]);
    let (check, enough, say) = watch.judge(1, &needed, &live, all, 100);
    assert!(enough && say && check.missing.is_empty());
    assert!(!watch.judge(1, &needed, &live, all, 100).2);
    let (check, enough, say) = watch.judge(1, &needed, &live, sockets(&[0]), 100);
    assert!(!enough && say);
    assert_eq!(check.missing, [OPTION]);
    assert!(!watch.judge(1, &needed, &live, sockets(&[0]), 100).2);
    assert!(watch.judge(1, &needed, &live, all, 100).2, "back");
    assert!(watch.judge(2, &needed, &live, all, 100).2, "a new day");
}

#[test]
fn test_newly_quiet_names_only_the_strategys_own_and_only_once() {
    let needed = needed(&[OPTION]);
    let quiet = |key, now_secs| QuietNow {
        key,
        longest_secs: now_secs,
        now_secs,
    };
    let mut watch = NeedsWatch::default();
    let seen = [quiet(OPTION, 300), quiet(SPOT, 9_000)];
    assert_eq!(watch.newly_quiet(&needed, &seen, 300), [OPTION]);
    assert!(watch.newly_quiet(&needed, &seen, 300).is_empty());
    assert!(
        watch
            .newly_quiet(&needed, &[quiet(OPTION, 1)], 300)
            .is_empty()
    );
    assert_eq!(watch.newly_quiet(&needed, &seen, 300), [OPTION], "again");
}

#[test]
fn test_name_keys_is_bounded() {
    let keys: Vec<ContractKey> = (900_000_000..900_000_025).map(|i| (i, 2)).collect();
    let text = name_keys(&keys);
    assert!(text.starts_with("NSE_FNO:900000000, "), "{text}");
    assert!(text.ends_with("and 5 more"), "{text}");
}

#[test]
fn test_poll_keeps_the_gate_from_trusting_an_unsubscribed_instrument() {
    let dir = folder("gate");
    let gate = crate::contract_quality::gate::default_gate();
    gate.configure(true, false);
    let config = ContractQualityConfig {
        report_enabled: false,
        ..ContractQualityConfig::default()
    };
    let mut poller = Poller::new(config, dir.clone(), gate);
    let mut now = inputs(36_000, None, &[], sockets(&[]));
    now.now_ist_ns = crate::live_fill::wall_ist_ns();
    poller.poll(&now);
    let day = ist_day_of_ist_nanos(now.now_ist_ns);
    assert_eq!(gate.entry_block(OPTION, day), Some(EntryBlock::NotLive));
    assert!(!dir.exists(), "no record with the report off");
}
