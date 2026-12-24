//! L10 (2026-10-04) regressions: the boot high-water probe checks each
//! record's CRC. A child of `ws_frame_spill::tests`, moved to its own file
//! 2026-12-24 so the parent stays under its size pin; it reuses the parent's
//! test helpers (`tmp_dir`, `encode_v4_record_raw`).

use super::*;

fn l10_segment(tag: &str, records: &[Vec<u8>]) -> PathBuf {
    let dir = tmp_dir(tag);
    let seg = dir.join("ws-frames-00000000000000000001.wal");
    let bytes: Vec<u8> = records.iter().flatten().copied().collect();
    std::fs::write(&seg, &bytes).expect("write segment");
    dir
}

/// The probe must walk every record of a segment, not stop after the
/// first: frames of different sizes, so a wrong seek lands mid-record.
#[test]
fn test_regression_high_water_probe_reads_every_record_of_a_segment() {
    let records = vec![
        encode_v4_record_raw(WsType::LiveFeed, 100, 1, 0, &[1; 7]),
        encode_v4_record_raw(WsType::LiveFeed, 200, 2, 0, &[2; 50]),
        encode_v4_record_raw(WsType::LiveFeed, 300, 3, 0, &[]),
        encode_v4_record_raw(WsType::LiveFeed, 400, 4, 0, &[3; 3]),
    ];
    let dir = l10_segment("l10-every", &records);
    assert_eq!(
        highest_frame_seq_on_disk(&dir),
        400,
        "the high-water mark is the LAST record's sequence"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// L10: a flipped high byte in one record's sequence field read as a huge
/// sequence and seeded the counter there. It now fails its CRC and is
/// ignored; the intact records still set the high-water mark.
#[test]
fn test_regression_a_corrupt_sequence_never_seeds_the_counter() {
    let mut records = vec![
        encode_v4_record_raw(WsType::LiveFeed, 100, 1, 0, &[1; 7]),
        encode_v4_record_raw(WsType::LiveFeed, 200, 2, 0, &[2; 9]),
        encode_v4_record_raw(WsType::LiveFeed, 300, 3, 0, &[3; 5]),
    ];
    // Highest byte of the middle record's frame_seq (bytes 5..13).
    records[1][12] = 0x7F;
    let dir = l10_segment("l10-corrupt-mid", &records);
    assert_eq!(
        highest_frame_seq_on_disk(&dir),
        300,
        "a sequence whose record fails its CRC must not become the seed"
    );
    let _ = std::fs::remove_dir_all(&dir);

    let mut records = vec![
        encode_v4_record_raw(WsType::LiveFeed, 100, 1, 0, &[1; 7]),
        encode_v4_record_raw(WsType::LiveFeed, 200, 2, 0, &[2; 9]),
    ];
    records[1][12] = 0x7F;
    let dir = l10_segment("l10-corrupt-last", &records);
    assert_eq!(
        highest_frame_seq_on_disk(&dir),
        100,
        "when the newest record is the corrupt one, the intact one before it wins"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `first_frame_seq_in_segment` keeps its contract after the refactor:
/// the first record's sequence when intact, 0 when its CRC fails.
#[test]
fn test_first_frame_seq_refuses_a_corrupt_first_record() {
    let mut records = vec![encode_v4_record_raw(WsType::LiveFeed, 77, 1, 0, &[1; 4])];
    let dir = l10_segment("l10-first-ok", &records);
    let seg = dir.join("ws-frames-00000000000000000001.wal");
    assert_eq!(first_frame_seq_in_segment(&seg), 77);
    let _ = std::fs::remove_dir_all(&dir);

    records[0][6] ^= 0x01;
    let dir = l10_segment("l10-first-bad", &records);
    let seg = dir.join("ws-frames-00000000000000000001.wal");
    assert_eq!(first_frame_seq_in_segment(&seg), 0);
    let _ = std::fs::remove_dir_all(&dir);
}
