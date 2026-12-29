//! Tests for the index diary's disk and database half.

use super::*;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tickvault_core::instrument::master_csv::ResolvedConstituent;

const FIFTY: &str = "Nifty 50";
/// The wait before the place is saved, left out.
const NOW: Duration = Duration::ZERO;

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("tv-index-diary-run-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `n` members of Nifty 50, less the first `gone`.
fn outcome(n: u64, gone: u64) -> JoinOutcome {
    JoinOutcome {
        resolved: (gone..n)
            .map(|i| ResolvedConstituent {
                index_name: FIFTY.to_owned(),
                symbol: format!("S{i}"),
                isin: format!("INE{i:09}"),
                security_id: i + 1,
                exchange_segment: ExchangeSegment::NseEquity,
                via_isin: true,
            })
            .collect(),
        unresolved: Vec::new(),
        symbol_fallbacks: Vec::new(),
    }
}

fn write_day(dir: &Path, date: &str, outcome: &JoinOutcome) -> (String, PathBuf) {
    let index = tickvault_core::instrument::master_csv::build_isin_index(&[]);
    drop(
        crate::dhan_universe::write_broad_mapping(
            dir,
            date,
            &[],
            &index,
            outcome,
            chrono::Utc::now(),
            None,
        )
        .expect("mapping written"),
    );
    (
        date.to_owned(),
        dir.join(format!("dhan-nse-mapping-{date}.json")),
    )
}

/// A database that records request bodies and accepts them while `up`.
fn database(up: Arc<AtomicBool>) -> (QuestDbConfig, Arc<Mutex<String>>) {
    use std::io::{Read as _, Write as _};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let accepted = Arc::new(Mutex::new(String::new()));
    let log = Arc::clone(&accepted);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut request = Vec::new();
            let mut buf = [0u8; 65_536];
            // Head, then exactly the announced body.
            let body_at = loop {
                let Ok(n) = stream.read(&mut buf) else {
                    break 0;
                };
                if n == 0 {
                    break 0;
                }
                request.extend_from_slice(&buf[..n]);
                if let Some(p) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                    break p + 4;
                }
            };
            if body_at == 0 {
                continue;
            }
            let head = String::from_utf8_lossy(&request[..body_at]).to_lowercase();
            let want = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            while request.len() < body_at + want {
                match stream.read(&mut buf) {
                    Ok(n) if n > 0 => request.extend_from_slice(&buf[..n]),
                    _ => break,
                }
            }
            let answer: &[u8] = if up.load(Ordering::SeqCst) {
                log.lock()
                    .expect("log")
                    .push_str(&String::from_utf8_lossy(&request[body_at..]));
                b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            } else {
                b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            };
            let _ = stream.write_all(answer);
        }
    });
    let config = QuestDbConfig {
        host: "127.0.0.1".to_owned(),
        http_port: port,
        pg_port: 1,
        ilp_port: 1,
    };
    (config, accepted)
}

#[test]
fn test_state_save_and_load_round_trip_and_damage_is_an_error() {
    let dir = Scratch::new("state");
    assert!(load_state(&dir.0).expect("no file yet").is_none());
    let state = DiaryState::empty();
    save_state(&dir.0, &state).expect("saved");
    assert_eq!(load_state(&dir.0).expect("loads"), Some(state));
    std::fs::write(dir.0.join(STATE_FILE), b"{\"version\":1").expect("damage");
    assert!(load_state(&dir.0).is_err(), "never read as 'no diary yet'");
}

#[test]
fn test_read_capped_refuses_a_larger_file() {
    let dir = Scratch::new("cap");
    let path = dir.0.join("f");
    std::fs::write(&path, b"12345").expect("write");
    assert_eq!(read_capped(&path, 5).expect("fits"), b"12345");
    assert!(read_capped(&path, 4).is_err());
}

#[test]
fn test_days_to_read_is_sorted_bounded_and_prefers_the_later_folder() {
    let dir = Scratch::new("days");
    let (past, local) = (dir.0.join("past"), dir.0.join("local"));
    for (folder, date) in [
        (&past, "2026-11-03"),
        (&past, "2026-11-05"),
        (&local, "2026-11-05"),
        (&local, "2026-11-06"),
        (&local, "2026-11-09"),
    ] {
        std::fs::create_dir_all(folder).expect("dir");
        std::fs::write(folder.join(format!("dhan-nse-mapping-{date}.json")), b"{}").expect("write");
    }
    std::fs::write(local.join("dhan-contracts-2026-11-06.json"), b"{}").expect("write");
    let folders = [past.as_path(), local.as_path(), Path::new("/nonexistent")];
    let got = days_to_read(&folders, "2026-11-04", "2026-11-06").expect("reads");
    let dates: Vec<&str> = got.iter().map(|(d, _)| d.as_str()).collect();
    assert_eq!(dates, ["2026-11-05", "2026-11-06"]);
    assert!(got[0].1.starts_with(&local), "the newer build's file wins");
}

#[test]
fn test_todays_expiry_scope_holds_a_short_list_and_refuses_a_damaged_place() {
    let dir = Scratch::new("scope");
    let first = expiry_scope_in(&dir.0, "2026-11-05", &outcome(20, 0)).expect("no diary yet");
    assert!(
        first.lists.is_empty(),
        "with nothing to compare with, a short first list must not expire anybody"
    );

    let day = write_day(&dir.0, "2026-11-05", &outcome(50, 0));
    let (read, _) =
        read_day(&DiaryState::empty(), &day.0, &day.1, &[FIFTY]).expect("the day reads");
    save_state(&dir.0, &read.state).expect("saved");
    let short = expiry_scope_in(&dir.0, "2026-11-06", &outcome(50, 30)).expect("reads");
    assert!(
        short.lists.is_empty(),
        "20 of 50 is not 30 companies leaving"
    );
    let good = expiry_scope_in(&dir.0, "2026-11-06", &outcome(50, 1)).expect("reads");
    assert_eq!(good.lists, [FIFTY], "a believable list is judged");

    // The day the diary already holds, built again after its table write
    // failed: a shorter copy marks nobody, the same list is judged.
    let cut = expiry_scope_in(&dir.0, "2026-11-05", &outcome(50, 30)).expect("reads");
    assert!(
        cut.lists.is_empty(),
        "a cut second copy is not 30 companies leaving"
    );
    let same = expiry_scope_in(&dir.0, "2026-11-05", &outcome(50, 0)).expect("reads");
    assert_eq!(same.lists, [FIFTY]);

    std::fs::write(dir.0.join(STATE_FILE), b"garbage").expect("damage");
    assert!(expiry_scope_in(&dir.0, "2026-11-06", &outcome(50, 0)).is_err());
    // The production entry point reads the real folder, which a test run does
    // not have: with no diary yet no list may be judged.
    if !Path::new(DIARY_DIR).exists() {
        let scope = todays_expiry_scope("2026-11-06", &outcome(3, 0)).expect("no diary");
        assert!(scope.lists.is_empty());
    }
}

/// The database refuses the second day; the next run writes it under its own
/// date, and running once more writes nothing new for it.
#[tokio::test]
async fn test_run_days_catches_up_after_the_database_refused_a_day() {
    let dir = Scratch::new("run");
    let days = [
        write_day(&dir.0, "2026-11-05", &outcome(50, 0)),
        write_day(&dir.0, "2026-11-06", &outcome(50, 1)),
    ];
    let up = Arc::new(AtomicBool::new(true));
    let (questdb, accepted) = database(Arc::clone(&up));

    run_days(&questdb, &dir.0, DiaryState::empty(), &days[..1], NOW)
        .await
        .expect("first day");
    let saved = load_state(&dir.0).expect("loads").expect("saved");
    assert_eq!(saved.last_date, "2026-11-05");
    let first = accepted.lock().expect("log").clone();
    assert_eq!(first.matches("change=start").count(), 50);

    up.store(false, Ordering::SeqCst);
    assert!(
        run_days(&questdb, &dir.0, saved.clone(), &days, NOW)
            .await
            .is_err()
    );
    assert_eq!(
        load_state(&dir.0).expect("loads"),
        Some(saved.clone()),
        "the place does not move until the rows are accepted"
    );

    up.store(true, Ordering::SeqCst);
    run_days(&questdb, &dir.0, saved, &days, NOW)
        .await
        .expect("catches up");
    let all = accepted.lock().expect("log").clone();
    let left: Vec<&str> = all.lines().filter(|l| l.contains("change=left")).collect();
    assert_eq!(left.len(), 1);
    assert!(left[0].contains("symbol=S0"), "{}", left[0]);
    let day = crate::dhan_universe::ist_midnight_nanos("2026-11-06").to_string();
    assert!(left[0].ends_with(&day), "{}", left[0]);

    let done = load_state(&dir.0).expect("loads").expect("saved");
    run_days(&questdb, &dir.0, done, &days, NOW)
        .await
        .expect("again");
    let again = accepted.lock().expect("log").clone();
    assert_eq!(again.matches("change=left").count(), 1);
}

/// The database says yes before the rows are on its disk. A machine lost right
/// then kept the synced place and not the rows, and the next day read the date
/// as already written.
#[tokio::test]
async fn test_regression_the_place_is_not_saved_right_after_the_databases_yes() {
    let dir = Scratch::new("settle");
    let days = [write_day(&dir.0, "2026-11-05", &outcome(50, 0))];
    let (questdb, accepted) = database(Arc::new(AtomicBool::new(true)));
    let run = run_days(
        &questdb,
        &dir.0,
        DiaryState::empty(),
        &days,
        Duration::from_secs(3_600),
    );
    let cut = tokio::time::timeout(Duration::from_secs(2), run).await;
    assert!(cut.is_err(), "still waiting");
    assert!(accepted.lock().expect("log").contains("change=start"));
    assert!(load_state(&dir.0).expect("loads").is_none());
}

#[tokio::test]
async fn test_run_days_leaves_out_an_unreadable_day_and_goes_on() {
    let dir = Scratch::new("bad-day");
    let bad = dir.0.join("dhan-nse-mapping-2026-11-06.json");
    std::fs::write(&bad, b"{ half a file").expect("write");
    let days = [
        write_day(&dir.0, "2026-11-05", &outcome(50, 0)),
        ("2026-11-06".to_owned(), bad),
        write_day(&dir.0, "2026-11-09", &outcome(50, 1)),
    ];
    let (questdb, accepted) = database(Arc::new(AtomicBool::new(true)));
    run_days(&questdb, &dir.0, DiaryState::empty(), &days, NOW)
        .await
        .expect("runs");
    let log = accepted.lock().expect("log").clone();
    let left = log
        .lines()
        .find(|l| l.contains("change=left"))
        .expect("one stock left");
    assert!(left.contains("compared_with=2026-11-05"), "{left}");
    let state = load_state(&dir.0).expect("loads").expect("saved");
    assert_eq!(state.last_date, "2026-11-09");
}

/// A cut Nifty Total Market list filled with an earlier day's names must not
/// be read as today's list: the diary says it is missing and nobody is judged.
#[test]
fn test_regression_a_topped_up_spot_list_is_not_todays_membership() {
    let dir = Scratch::new("topped-up");
    let ntm = super::super::NTM_INDEX_NAME;
    let mut both = outcome(4, 0);
    both.resolved
        .extend(outcome(4, 0).resolved.into_iter().map(|mut r| {
            r.index_name = ntm.to_owned();
            r
        }));
    let day = write_day(&dir.0, "2026-11-05", &both);
    let read = |name_file: Option<&str>| {
        let path = dir.0.join("coverage-names-2026-11-05.json");
        match name_file {
            Some(text) => std::fs::write(&path, text).expect("names file"),
            None => assert!(!path.exists()),
        }
        read_day(&DiaryState::empty(), &day.0, &day.1, &[FIFTY, ntm])
            .expect("the day reads")
            .0
    };
    assert!(read(None).missing.is_empty());
    let record = |topped_up: bool| {
        format!(
            r#"{{"date_ist":"2026-11-05","lists":[],"spot_topped_up":{topped_up},"names_checked":true,"issues":[]}}"#
        )
    };
    assert!(read(Some(&record(false))).missing.is_empty());
    for mixed in [record(true).as_str(), "{ half a file"] {
        let got = read(Some(mixed));
        assert_eq!(got.missing, [ntm], "{mixed}");
        assert!(got.state.indices.contains_key(FIFTY));
        assert!(!got.state.indices.contains_key(ntm));
    }
}

#[test]
fn test_rows_of_refuses_a_bad_date() {
    let day = process_day(
        &DiaryState::empty(),
        "2026-11-05",
        lists_from_outcome(&outcome(2, 0)),
        &[FIFTY],
    );
    let mut entries = day.entries;
    assert_eq!(rows_of(&entries, "ab").expect("rows").len(), 2);
    entries[0].date = "someday".to_owned();
    assert!(rows_of(&entries, "ab").is_err());
}
