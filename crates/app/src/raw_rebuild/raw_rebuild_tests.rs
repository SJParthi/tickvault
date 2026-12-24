//! End-to-end tests of the raw rebuild check (Quote 68 step 5): a real
//! write-ahead-log segment, real copy decisions and stored files in a folder
//! laid out like the bucket.

use super::input::tests::put;
use super::*;
use tickvault_common::constants as k;
use tickvault_storage::captured_rows::CapturedTick;
use tickvault_storage::copy_decisions::{CopyDecisionLog, list_local_files};
use tickvault_storage::ws_frame_spill::{WalEndpoint, WsFrameSpill, WsType};

/// 2026-12-28 12:00:00 IST: IST epoch seconds, and the receipt in UTC nanos.
const NOON_IST_SECS: u32 = 1_798_459_200;
const NOON_UTC_NANOS: i64 = 1_798_439_400_000_000_000;
const DAY_START: u32 = 1_798_416_000;

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "tv-raw-rebuild-{tag}-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).expect("dir");
    dir
}

/// A repeat quote: nine seconds old on arrival.
fn quote(security_id: u32, volume: u32) -> Vec<u8> {
    let mut p = vec![0_u8; k::QUOTE_PACKET_SIZE];
    p[0] = k::RESPONSE_CODE_QUOTE;
    p[1..3].copy_from_slice(
        &u16::try_from(k::QUOTE_PACKET_SIZE)
            .expect("fits")
            .to_le_bytes(),
    );
    p[3] = 2;
    p[4..8].copy_from_slice(&security_id.to_le_bytes());
    p[8..12].copy_from_slice(&101.35_f32.to_le_bytes());
    p[14..18].copy_from_slice(&(NOON_IST_SECS - 9 - 19_800).to_le_bytes());
    p[22..26].copy_from_slice(&volume.to_le_bytes());
    p
}

/// The recorded frames: `(sequence, receipt, packet)`. The last two are one
/// packet delivered on two sockets.
fn recorded() -> Vec<(u64, i64, Vec<u8>)> {
    let at = |i: i64| {
        let receipt = NOON_UTC_NANOS + i * 1_000_000;
        (
            (u64::try_from(receipt).expect("positive") >> 17) << 17,
            receipt,
        )
    };
    let mut out = Vec::new();
    for (i, packet) in [
        quote(930_001, 10),
        quote(930_002, 20),
        quote(930_003, 30),
        quote(930_003, 30),
    ]
    .into_iter()
    .enumerate()
    {
        let (seq, receipt) = at(i64::try_from(i).expect("small"));
        out.push((seq, receipt, packet));
    }
    out
}

fn time(nanos: i64) -> String {
    chrono::DateTime::from_timestamp_micros(nanos.div_euclid(1_000))
        .expect("time")
        .format("%Y-%m-%dT%H:%M:%S%.6fZ")
        .to_string()
}

fn stored_line(t: &CapturedTick<'_>) -> String {
    let r = &t.row;
    let num = |v: Option<f64>| v.map_or(String::new(), |v| format!("{v:?}"));
    let int = |v: Option<i64>| v.map_or(String::new(), |v| v.to_string());
    format!(
        "\"{}\",\"{}\",,\"dhan\",\"{}\",{},{:?},{},{},{},{},{},{},{},{},{},{},{},{},{},{},\"{}\"",
        time(r.received_at_ist_nanos.expect("received")),
        time(r.ts_ist_nanos),
        r.segment,
        r.security_id,
        r.ltp,
        num(r.open),
        num(r.high),
        num(r.low),
        num(r.close),
        r.volume,
        int(r.oi),
        int(r.oi_day_high),
        int(r.oi_day_low),
        num(r.avg_price),
        int(r.last_trade_qty),
        int(r.total_buy_qty),
        int(r.total_sell_qty),
        int(r.payload_hash),
        r.capture_seq,
        time(t.exchange_ts_ist_nanos.expect("trade time")),
    )
}

/// The stored lines of every frame but the dropped second copy.
fn stored_lines() -> Vec<String> {
    let mut source = RawRowSource::new(DAY_START);
    let mut out = Vec::new();
    for (seq, receipt, packet) in recorded().into_iter().take(3) {
        let _outcome = source.frame(
            (seq, receipt, WalEndpoint::MainFeed, packet.into()),
            &mut |t| out.push(stored_line(&t)),
            &mut |_| {},
        );
    }
    assert_eq!(out.len(), 3);
    out
}

const HEADER: &str = "\"received_at\",\"ts\",\"contract\",\"feed\",\"segment\",\"security_id\",\
\"ltp\",\"open\",\"high\",\"low\",\"close\",\"volume\",\"oi\",\"oi_day_high\",\"oi_day_low\",\
\"avg_price\",\"last_trade_qty\",\"total_buy_qty\",\"total_sell_qty\",\"payload_hash\",\
\"capture_seq\",\"exchange_timestamp\"";
const STORED_KEY: &str = "questdb-partitions/tick_quotes/2026-12-28T12.csv.gz";
const DECISIONS_KEY: &str = "raw-frames/2026-12-28/copy-decisions-1.tvcd.gz";

fn put_stored(root: &Path, lines: &[String]) {
    put(
        root,
        STORED_KEY,
        format!("{HEADER}\r\n{}\r\n", lines.join("\r\n")).as_bytes(),
    );
}

/// Lays the recorded day out as the bucket holds it. `dropped` is the copy
/// the decisions file says the drain dropped.
fn bucket(tag: &str, dropped: usize) -> PathBuf {
    let root = scratch(tag);
    let wal = root.join("wal");
    std::fs::create_dir_all(&wal).expect("dir");
    let spill = WsFrameSpill::new(&wal).expect("spill");
    for (seq, receipt, packet) in recorded() {
        let _queued = spill.append_with_seq_at(
            WsType::LiveFeed,
            packet,
            seq,
            receipt,
            WalEndpoint::MainFeed,
        );
    }
    assert_eq!(spill.shutdown(std::time::Duration::from_secs(20)), 0);
    drop(spill);
    let segment = std::fs::read_dir(&wal)
        .expect("list")
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|e| e == "wal"))
        .expect("one segment");
    put(
        &root,
        &format!("raw-frames/2026-12-28/ws-frames-{NOON_UTC_NANOS}.wal.gz"),
        &std::fs::read(segment).expect("read"),
    );
    let logs = root.join("logs");
    let mut log = CopyDecisionLog::start(logs.clone(), "test");
    for (i, (seq, _, _)) in recorded().iter().enumerate().skip(2) {
        log.note(*seq, i == dropped);
    }
    log.close();
    // The start opens today's file too, so the recorded day's is picked.
    let (_, file) = list_local_files(&logs)
        .expect("list")
        .into_iter()
        .find(|(day, _)| day == "2026-12-28")
        .expect("the recorded day's file");
    put(&root, DECISIONS_KEY, &std::fs::read(file).expect("read"));
    put_stored(&root, &stored_lines());
    root
}

fn args(root: &Path, hour: Option<u32>) -> CheckArgs {
    CheckArgs {
        day: NaiveDate::from_ymd_opt(2026, 12, 28).expect("date"),
        hour,
        table: CheckedTable::TickQuotes,
        work: root.join("work"),
        from_dir: Some(root.to_path_buf()),
        bucket: String::new(),
        config: PathBuf::new(),
        raw_only: false,
        export_csv: None,
    }
}

fn run_check(root: &Path, hour: Option<u32>) -> Outcome {
    run_with(root, args(root, hour))
}

fn run_with(root: &Path, args: CheckArgs) -> Outcome {
    std::fs::create_dir_all(&args.work).expect("work");
    let outcome =
        check(&Source::Folder(root.to_path_buf()), &args, &args.work).expect("the inputs read");
    let report = outcome.render(&args);
    assert!(
        report.contains("table=tick_quotes day=2026-12-28"),
        "{report}"
    );
    outcome
}

/// Fourth frame dropped, as the stored rows were made: every row is equal.
/// Then every way the two sides can disagree is caught.
#[test]
fn test_check_passes_an_equal_day_and_catches_every_change() {
    let root = bucket("equal", 3);
    for hour in [None, Some(12)] {
        let ok = run_check(&root, hour);
        assert_eq!(ok.incomplete, Vec::<String>::new());
        assert_eq!((ok.findings.equal, ok.findings.differences()), (3, 0));
        assert_eq!((ok.frames, ok.segments, ok.decisions), (4, 1, 2));
        assert_eq!(ok.exit_code(), EXIT_EQUAL);
        // An hour run's verdict line names the hour, so it is never read as
        // the proof of a whole day (raw_only_switch_guard.rs).
        let report = ok.render(&args(&root, hour));
        let verdict = report.lines().last().expect("a verdict line");
        assert!(verdict.starts_with("EQUAL table=tick_quotes day=2026-12-28"));
        assert_eq!(verdict.contains(" hour=12 "), hour.is_some(), "{verdict}");
    }

    // A stored row lost.
    let lines = stored_lines();
    put_stored(&root, &lines[..2]);
    let lost = run_check(&root, None);
    assert_eq!(lost.findings.count(Difference::RawNotStored), 1);
    assert_eq!(lost.exit_code(), EXIT_DIFFERENT);

    // One digit of one price.
    let mut changed = lines.clone();
    changed[1] = changed[1].replace("101.35", "101.36");
    put_stored(&root, &changed);
    let one = run_check(&root, None);
    assert_eq!(one.findings.count(Difference::ColumnDiff), 1);
    assert_eq!(one.findings.columns.get("ltp"), Some(&1));

    // An hour whose rows are recorded and never stored.
    std::fs::remove_file(root.join(STORED_KEY)).expect("remove");
    let missing = run_check(&root, None);
    assert_eq!(missing.exit_code(), EXIT_INCOMPLETE);
    let _ = std::fs::remove_dir_all(&root);
}

/// The other copy marked dropped: the stored one shows as the wrong choice.
#[test]
fn test_check_names_a_wrong_copy_choice() {
    let root = bucket("choice", 2);
    let wrong = run_check(&root, None);
    assert_eq!(wrong.findings.count(Difference::CopyChoice), 1);
    assert_eq!(wrong.findings.count(Difference::RawNotStored), 1);
    assert_eq!(wrong.exit_code(), EXIT_DIFFERENT);

    // No decisions at all: both copies are rebuilt, and the day is incomplete.
    std::fs::remove_file(root.join(DECISIONS_KEY)).expect("remove");
    let none = run_check(&root, None);
    assert_eq!(none.findings.count(Difference::RawNotStored), 1);
    assert_eq!(none.exit_code(), EXIT_INCOMPLETE);
    let _ = std::fs::remove_dir_all(&root);
}

/// A day the table was not stored: the rows come back as files. With no
/// stored partition every rebuilt row is there; with one row stored because
/// the recording could not vouch for it, that row joins them; and the last
/// line is never the one the proof record quotes.
#[test]
fn test_raw_only_exports_the_rows_the_database_does_not_hold() {
    let root = bucket("raw-only", 3);
    let raw_only = |tag: &str| CheckArgs {
        raw_only: true,
        export_csv: Some(root.join(tag)),
        ..args(&root, None)
    };
    let written = |tag: &str| -> Vec<String> {
        let file = root.join(tag).join("tick_quotes/2026-12-28T12.csv.gz");
        let mut text = String::new();
        let mut gz = tickvault_storage::raw_frame_fetch::open_gz(&file).expect("open");
        std::io::Read::read_to_string(&mut gz, &mut text).expect("gzip");
        text.lines().map(str::to_owned).collect()
    };
    let lines = stored_lines();
    let mut whole = vec![HEADER.to_owned()];
    whole.extend(lines.iter().cloned());

    // The hour file it writes is the one the archive would hold.
    let everything = run_with(&root, raw_only("a"));
    assert_eq!(everything.exit_code(), EXIT_EQUAL);
    assert_eq!(
        (everything.findings.equal, everything.exported),
        (3, (3, 1))
    );
    assert_eq!(written("a"), whole);

    // Nothing stored at all.
    std::fs::remove_file(root.join(STORED_KEY)).expect("remove");
    let rebuilt = run_with(&root, raw_only("b"));
    assert_eq!(rebuilt.incomplete, Vec::<String>::new());
    assert_eq!((rebuilt.findings.only_raw, rebuilt.exported), (3, (3, 1)));
    assert_eq!(rebuilt.findings.differences(), 0);
    assert_eq!(written("b"), whole);
    let report = rebuilt.render(&raw_only("b"));
    let verdict = report.lines().last().expect("a verdict line");
    assert!(
        verdict.starts_with("REBUILT table=tick_quotes"),
        "{verdict}"
    );
    assert!(!report.contains("EQUAL"), "{report}");

    // Only one row stored, from a frame the recording does not hold.
    let kept = lines[2].replace(&recorded()[2].0.to_string(), "7");
    assert_ne!(kept, lines[2]);
    put_stored(&root, std::slice::from_ref(&kept));
    let joined = run_with(&root, raw_only("c"));
    assert_eq!(joined.exit_code(), EXIT_EQUAL);
    assert_eq!((joined.findings.only_stored, joined.exported), (1, (4, 1)));
    let c = written("c");
    assert_eq!(c.len(), 5);
    assert!(c.contains(&kept), "the stored row is in the files");

    // A cut recording still says so.
    std::fs::remove_file(root.join(DECISIONS_KEY)).expect("remove");
    let holed = run_with(&root, raw_only("d"));
    assert_eq!(holed.exit_code(), EXIT_INCOMPLETE);
    let _ = std::fs::remove_dir_all(&root);
}

/// Rows of a frame recorded with no receipt time are never silently left
/// out of a passing comparison.
#[test]
fn test_frames_with_no_receipt_time_make_the_check_incomplete() {
    let root = bucket("no-receipt", 3);
    let wal = root.join("wal-2");
    std::fs::create_dir_all(&wal).expect("dir");
    let spill = WsFrameSpill::new(&wal).expect("spill");
    for (i, (seq, receipt, packet)) in recorded().into_iter().enumerate() {
        let receipt = if i == 0 {
            WAL_RECEIPT_UNKNOWN_NANOS
        } else {
            receipt
        };
        let _queued = spill.append_with_seq_at(
            WsType::LiveFeed,
            packet,
            seq,
            receipt,
            WalEndpoint::MainFeed,
        );
    }
    assert_eq!(spill.shutdown(std::time::Duration::from_secs(20)), 0);
    drop(spill);
    let segment = std::fs::read_dir(&wal)
        .expect("list")
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|e| e == "wal"))
        .expect("one segment");
    put(
        &root,
        &format!("raw-frames/2026-12-28/ws-frames-{NOON_UTC_NANOS}.wal.gz"),
        &std::fs::read(segment).expect("read"),
    );
    // The database holds the two rows the recording can still rebuild.
    put_stored(&root, &stored_lines()[1..]);
    let found = run_check(&root, None);
    assert_eq!((found.findings.equal, found.findings.differences()), (2, 0));
    assert_eq!(found.exit_code(), EXIT_INCOMPLETE);
    assert!(
        found
            .incomplete
            .iter()
            .any(|w| w.starts_with("1 frames were")),
        "{:?}",
        found.incomplete
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn test_ensure_session_day_refuses_a_holiday_and_a_weekend() {
    let config = load_config(
        &Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(DEFAULT_CONFIG_PATH),
    )
    .expect("base config");
    let calendar =
        tickvault_common::trading_calendar::TradingCalendar::from_config(&config.trading)
            .expect("calendar");
    let on = |d| {
        let day = NaiveDate::from_ymd_opt(2026, 12, d).expect("date");
        ensure_session_day(&calendar, day).is_ok()
    };
    assert!(on(24) && on(28));
    assert!(!on(25), "Christmas");
    assert!(!on(26) && !on(27), "a weekend");
}

/// An empty hour, and a day with no recording, never pass.
#[test]
fn test_check_never_passes_on_missing_input() {
    let root = bucket("missing", 3);
    let empty_hour = run_check(&root, Some(15));
    assert_eq!(empty_hour.exit_code(), EXIT_INCOMPLETE);
    assert_eq!(empty_hour.findings.raw_rows, 0);
    std::fs::remove_file(root.join(format!(
        "raw-frames/2026-12-28/ws-frames-{NOON_UTC_NANOS}.wal.gz"
    )))
    .expect("remove");
    let no_recording = run_check(&root, None);
    assert_eq!(no_recording.exit_code(), EXIT_INCOMPLETE);
    assert_eq!(no_recording.findings.count(Difference::StoredNotInRaw), 3);
    let _ = std::fs::remove_dir_all(&root);
}

/// 2026-12-24: with a raw segment missing and its rows not stored either (the
/// normal state of a raw-only day), nothing was left to disagree and the day
/// read EQUAL or REBUILT. The packets the drain says it kept give it away.
#[test]
fn test_regression_a_missing_raw_segment_is_never_a_pass() {
    let root = bucket("no-segment", 3);
    // A packet kept five seconds later, in a segment that is not in the bucket.
    let later = u64::try_from(NOON_UTC_NANOS + 5_000_000_000).expect("positive") >> 17 << 17;
    let logs = root.join("logs-2");
    let mut log = CopyDecisionLog::start(logs.clone(), "test");
    log.note(later, false);
    // A dropped copy needs no frame: its twin is the one that was kept.
    log.note(later + (1 << 17), true);
    log.close();
    let (_, file) = list_local_files(&logs)
        .expect("list")
        .into_iter()
        .find(|(day, _)| day == "2026-12-28")
        .expect("the recorded day's file");
    put(
        &root,
        "raw-frames/2026-12-28/copy-decisions-2.tvcd.gz",
        &std::fs::read(file).expect("read"),
    );
    let raw_only = CheckArgs {
        raw_only: true,
        ..args(&root, None)
    };
    for args in [args(&root, None), args(&root, Some(12)), raw_only] {
        let found = run_with(&root, args);
        assert_eq!((found.findings.equal, found.findings.differences()), (3, 0));
        assert_eq!(found.exit_code(), EXIT_INCOMPLETE);
        assert!(
            found.incomplete.len() == 1 && found.incomplete[0].starts_with("1 frames with"),
            "{:?}",
            found.incomplete
        );
    }
    // Stored, it is a difference like any other and not a missing segment.
    let mut lines = stored_lines();
    lines.push(lines[2].replace(&recorded()[2].0.to_string(), &later.to_string()));
    put_stored(&root, &lines);
    let stored = run_check(&root, None);
    assert_eq!(stored.incomplete, Vec::<String>::new());
    assert_eq!(stored.findings.count(Difference::StoredNotInRaw), 1);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn test_parse_args_judges_only_a_finished_day_from_the_first_one() {
    let today = NaiveDate::from_ymd_opt(2026, 12, 29).expect("date");
    let parse = |line: &str| {
        let args: Vec<String> = format!("tv-raw-rebuild-check {line}")
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        parse_args(&args, today)
    };
    let good = "--day 2026-12-28 --table market_depth_book --work w --bucket b";
    let parsed = parse(&format!("{good} --hour 9")).expect("parses");
    assert_eq!(parsed.table, CheckedTable::MarketDepthBook);
    assert_eq!((parsed.hour, parsed.bucket.as_str()), (Some(9), "b"));
    assert!(parse(good).expect("whole day").hour.is_none());
    let back = parse(&format!("{good} --raw-only --export-csv out")).expect("parses");
    assert_eq!((back.raw_only, back.export_csv), (true, Some("out".into())));
    assert!(
        parse(&format!("{good} --export-csv out")).is_err(),
        "a stored day has its partition files"
    );
    for bad in [
        "",
        "--day 2026-12-28 --table ticks --work w",
        "--day 2026-12-28 --table candles_1m --work w --bucket b",
        "--day 2026-12-29 --table ticks --work w --bucket b",
        "--day 2026-12-08 --table ticks --work w --bucket b",
        "--day 28-12-2026 --table ticks --work w --bucket b",
        "--day 2026-12-28 --table ticks --bucket b",
        "--day 2026-12-28 --work w --bucket b",
        "--day 2026-12-28 --table ticks --work w --bucket b --hour 24",
        "--day 2026-12-28 --table ticks --work w --bucket b --yes",
        "--day 2026-12-28 --table ticks --work w --bucket",
    ] {
        assert!(parse(bad).is_err(), "{bad}");
    }
}

#[test]
fn test_spilled_files_are_found_and_exit_code_puts_incomplete_first() {
    let work = scratch("spilled");
    assert!(spilled_files(&work).is_empty());
    std::fs::create_dir_all(work.join("data/spill/ticks")).expect("dir");
    std::fs::write(work.join("data/spill/ticks/a.ilp"), b"row").expect("file");
    assert_eq!(spilled_files(&work).len(), 1);
    let _ = std::fs::remove_dir_all(&work);

    let mut outcome = Outcome::default();
    assert_eq!(outcome.exit_code(), EXIT_EQUAL);
    outcome.incomplete.push("a reason".to_owned());
    assert_eq!(outcome.exit_code(), EXIT_INCOMPLETE);
}
