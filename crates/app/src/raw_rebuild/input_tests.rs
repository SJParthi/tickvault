//! Tests of the raw rebuild check's inputs (Quote 68 step 5), on a local
//! folder laid out like the cold bucket.

use super::*;

fn scratch_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "tv-raw-rebuild-input-{tag}-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).expect("dir");
    dir
}

/// Puts a gzipped object at `key`. `gzip` is a small stored-block writer, so
/// the app crate needs no compression library for its tests.
pub(crate) fn put(root: &Path, key: &str, body: &[u8]) {
    let path = root.join(key);
    std::fs::create_dir_all(path.parent().expect("folder")).expect("folder");
    std::fs::write(path, gzip(body)).expect("object");
}

/// A valid gzip member holding `body` in stored (uncompressed) blocks.
fn gzip(body: &[u8]) -> Vec<u8> {
    let mut out = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 255];
    let mut blocks = body.chunks(65_535).peekable();
    if blocks.peek().is_none() {
        out.extend_from_slice(&[1, 0, 0, 255, 255]);
    }
    while let Some(block) = blocks.next() {
        let len = u16::try_from(block.len()).expect("fits");
        out.push(u8::from(blocks.peek().is_none()));
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(!len).to_le_bytes());
        out.extend_from_slice(block);
    }
    let mut crc = u32::MAX;
    for byte in body {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    out.extend_from_slice(&(!crc).to_le_bytes());
    let size = u32::try_from(body.len()).expect("small");
    out.extend_from_slice(&size.to_le_bytes());
    out
}

fn day() -> chrono::NaiveDate {
    chrono::NaiveDate::from_ymd_opt(2026, 12, 28).expect("date")
}

#[test]
fn test_list_and_fetch_read_a_folder_like_the_bucket() {
    let (root, work) = (scratch_dir("folder"), scratch_dir("folder-work"));
    put(&root, "raw-frames/2026-12-28/b.gz", b"two");
    put(&root, "raw-frames/2026-12-28/a.gz", b"one");
    put(&root, "raw-frames/2026-12-27/a.gz", b"old");
    let source = Source::Folder(root.clone());
    let keys: Vec<String> = source
        .list("raw-frames/2026-12-28/")
        .expect("list")
        .into_iter()
        .map(|(k, _)| k)
        .collect();
    assert_eq!(
        keys,
        vec!["raw-frames/2026-12-28/a.gz", "raw-frames/2026-12-28/b.gz"]
    );
    assert_eq!(
        source.list("raw-frames/2026-12-28/b").expect("list").len(),
        1,
        "a name prefix narrows the listing"
    );
    assert!(source.list("absent/2026/").expect("absent").is_empty());
    let to = work.join("a.gz");
    source.fetch(&keys[0], &to).expect("fetch");
    assert!(source.fetch(&keys[0], &to).is_err(), "never overwritten");
    let mut text = String::new();
    std::io::Read::read_to_string(&mut open_gz(&to).expect("open"), &mut text).expect("gzip");
    assert_eq!(text, "one");
    for dir in [root, work] {
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn test_segments_in_span_takes_every_segment_that_can_hold_the_span() {
    let key = |n: i64| (format!("raw-frames/d/ws-frames-{n}.wal.gz"), 1);
    let keys = [key(100), key(200), key(300), key(400)];
    let took = |from, to| -> Vec<i64> {
        segments_in_span(&keys, (from, to), 10)
            .iter()
            .map(|k| {
                segment_name_of_key(k)
                    .and_then(segment_name_nanos)
                    .and_then(|n| i64::try_from(n).ok())
                    .expect("named")
            })
            .collect()
    };
    assert_eq!(took(210, 290), vec![100, 200], "10 of slack reaches back");
    assert_eq!(took(215, 285), vec![200]);
    assert_eq!(took(215, 300), vec![200, 300]);
    assert_eq!(
        took(450, 500),
        vec![400],
        "the newest segment is open-ended"
    );
    assert_eq!(took(0, 50), Vec::<i64>::new());
}

#[test]
fn test_partition_span_reads_hours_and_days_only() {
    let (from, to) = partition_span("2026-12-28T10").expect("hour");
    assert_eq!(to - from, MICROS_PER_HOUR);
    assert_eq!(from, 1_798_452_000_000_000);
    let (from, to) = partition_span("2026-12-28").expect("day");
    assert_eq!(
        (from, to - from),
        (1_798_416_000_000_000, 24 * MICROS_PER_HOUR)
    );
    for bad in ["2026-12-28T24", "2026-12-28Tx", "2026-12", ""] {
        assert_eq!(partition_span(bad), None, "{bad}");
    }
}

#[test]
fn test_read_decisions_joins_every_file_and_refuses_a_foreign_one() {
    use tickvault_storage::copy_decisions::{CopyDecisionLog, CopyVerdict, list_local_files};
    let (root, work, logs) = (
        scratch_dir("decisions"),
        scratch_dir("decisions-work"),
        scratch_dir("decisions-logs"),
    );
    let seq = 1_798_432_200_000_000_000_u64;
    let mut log = CopyDecisionLog::start(logs.clone(), "c");
    log.note(seq, true);
    log.close();
    // The start opens today's file too, so the recorded day's is picked.
    let (_, file) = list_local_files(&logs)
        .expect("list")
        .into_iter()
        .find(|(day, _)| day == "2026-12-28")
        .expect("the recorded day's file");
    put(
        &root,
        "raw-frames/2026-12-28/copy-decisions-1.tvcd.gz",
        &std::fs::read(file).expect("read"),
    );
    let source = Source::Folder(root.clone());
    let joined = read_decisions(&source, day(), &work).expect("reads");
    assert_eq!((joined.files, joined.len()), (1, 1));
    assert_eq!(joined.verdict(seq), CopyVerdict::Dropped);
    put(
        &root,
        "raw-frames/2026-12-28/copy-decisions-2.tvcd.gz",
        b"no",
    );
    assert!(read_decisions(&source, day(), &work).is_err());
    for dir in [root, work, logs] {
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// 2026-12-24: a copy uploaded while the file still grew stops inside a block.
/// The whole file is copied beside it the next morning, and the cut copy made
/// the day read as damaged for good.
#[test]
fn test_regression_a_cut_copy_beside_the_whole_file_is_not_damage() {
    use tickvault_storage::copy_decisions::{CopyDecisionLog, CopyVerdict, list_local_files};
    let (root, work, logs) = (
        scratch_dir("cut"),
        scratch_dir("cut-work"),
        scratch_dir("cut-logs"),
    );
    let seq = 1_798_432_200_000_000_000_u64;
    let mut log = CopyDecisionLog::start(logs.clone(), "c");
    log.note(seq, false);
    log.close();
    let (_, file) = list_local_files(&logs)
        .expect("list")
        .into_iter()
        .find(|(day, _)| day == "2026-12-28")
        .expect("the recorded day's file");
    let body = std::fs::read(file).expect("read");
    let source = Source::Folder(root.clone());
    let key = |name: &str| format!("raw-frames/2026-12-28/copy-decisions-{name}.gz");
    let cut_body = &body[..body.len() - 3];
    // The whole copy is listed second, then first.
    for (cut, whole) in [("1.tvcd", "1.tvcd.sha-ab"), ("1.tvcd.sha-0b", "1.tvcd")] {
        put(&root, &key(cut), cut_body);
        let alone = read_decisions(&source, day(), &work).expect("reads");
        assert_eq!((alone.files, alone.torn_files), (1, 1), "a cut file alone");
        put(&root, &key(whole), &body);
        let both = read_decisions(&source, day(), &work).expect("reads");
        assert_eq!((both.files, both.torn_files, both.len()), (1, 0, 1));
        assert_eq!(both.verdict(seq), CopyVerdict::Kept);
        for name in [cut, whole] {
            std::fs::remove_file(root.join(key(name))).expect("remove");
        }
    }
    put(&root, &key("1.tvcd"), &body);
    // Another process's cut file still counts.
    put(&root, &key("2.tvcd"), cut_body);
    let other = read_decisions(&source, day(), &work).expect("reads");
    assert_eq!((other.files, other.torn_files), (2, 1));
    for dir in [root, work, logs] {
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn test_fetch_instrument_files_unzips_them_where_the_app_reads() {
    let (root, work) = (scratch_dir("cache"), scratch_dir("cache-work"));
    put(
        &root,
        "instrument-snapshots/2026-12-28/dhan-contracts-2026-12-28.json.gz",
        b"[]",
    );
    put(
        &root,
        "instrument-snapshots/2026-12-28/dhan-contracts-2026-12-28.json.sha-ab.gz",
        b"later",
    );
    let source = Source::Folder(root.clone());
    assert_eq!(
        fetch_instrument_files(&source, day(), &work).expect("fetch"),
        1
    );
    let body = std::fs::read(work.join("data/instrument-cache/dhan-contracts-2026-12-28.json"));
    assert_eq!(body.expect("written"), b"[]");
    for dir in [root, work] {
        let _ = std::fs::remove_dir_all(&dir);
    }
}

const TICK_HEADER: &str = "\"received_at\",\"ts\",\"contract\",\"feed\",\"segment\",\
\"security_id\",\"ltp\",\"open\",\"high\",\"low\",\"close\",\"volume\",\"oi\",\"oi_day_high\",\
\"oi_day_low\",\"avg_price\",\"last_trade_qty\",\"total_buy_qty\",\"total_sell_qty\",\
\"payload_hash\",\"capture_seq\"\r\n";

fn tick_csv(rows: &[(&str, i64)]) -> String {
    let mut out = TICK_HEADER.to_owned();
    for (time, seq) in rows {
        out.push_str(&format!(
            ",\"2026-12-28T{time}Z\",,\"dhan\",\"NSE_FNO\",7,1.5,,,,,1,,,,,,,,,{seq}\r\n"
        ));
    }
    out
}

#[test]
fn test_stored_reader_reads_hours_in_order_with_their_second_copies() {
    let (root, work) = (scratch_dir("stored"), scratch_dir("stored-work"));
    let key = |name: &str| format!("questdb-partitions/ticks/{name}.csv.gz");
    put(
        &root,
        &key("2026-12-28T10"),
        tick_csv(&[("10:00:00.000000", 1), ("10:59:59.000000", 2)]).as_bytes(),
    );
    put(
        &root,
        &key("2026-12-28T10.sha-ab"),
        tick_csv(&[("10:59:59.000000", 2), ("10:59:59.500000", 3)]).as_bytes(),
    );
    put(
        &root,
        &key("2026-12-28T11"),
        tick_csv(&[("11:00:00.000000", 4)]).as_bytes(),
    );
    let source = Source::Folder(root.clone());
    let whole_day = partition_span("2026-12-28").expect("day");
    let mut reader =
        StoredReader::new(&source, CheckedTable::Ticks, day(), whole_day, &work).expect("lists");
    assert_eq!(reader.partitions(), 2);
    let at = |hms: &str| {
        chrono::DateTime::parse_from_rfc3339(&format!("2026-12-28T{hms}Z"))
            .expect("time")
            .timestamp_micros()
    };
    assert!(reader.covers(at("11:30:00")) && !reader.covers(at("12:00:00")));
    let mut seen = Vec::new();
    reader
        .read_until(&source, at("10:30:00"), &mut |c, r| {
            seen.push((c, r.key.capture_seq));
        })
        .expect("reads");
    assert_eq!(seen, vec![(0, 1)]);
    reader
        .read_until(&source, i64::MAX, &mut |c, r| {
            seen.push((c, r.key.capture_seq));
        })
        .expect("reads");
    seen.sort_by_key(|(c, s)| (*s, *c));
    assert_eq!(seen, vec![(0, 1), (0, 2), (1, 2), (1, 3), (0, 4)]);
    assert_eq!(
        std::fs::read_dir(&work).expect("work").count(),
        0,
        "every fetched copy is removed again"
    );

    let hour = partition_span("2026-12-28T11").expect("hour");
    let one = StoredReader::new(&source, CheckedTable::Ticks, day(), hour, &work).expect("lists");
    assert_eq!(one.partitions(), 1);

    put(
        &root,
        &key("2026-12-28T12"),
        tick_csv(&[("12:00:01.000000", 5), ("12:00:00.000000", 6)]).as_bytes(),
    );
    let hour = partition_span("2026-12-28T12").expect("hour");
    let mut unordered =
        StoredReader::new(&source, CheckedTable::Ticks, day(), hour, &work).expect("lists");
    assert!(
        unordered
            .read_until(&source, i64::MAX, &mut |_, _| {})
            .is_err(),
        "a file out of time order is refused, never half compared"
    );
    for dir in [root, work] {
        let _ = std::fs::remove_dir_all(&dir);
    }
}
