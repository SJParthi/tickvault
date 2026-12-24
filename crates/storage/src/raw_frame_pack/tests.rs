//! Tests of the raw segment packer: every input comes back byte for byte,
//! whatever it holds and however it was written, and a damaged packed file is
//! an error or the right bytes, never wrong ones and never a panic.

use super::*;
use proptest::prelude::*;

/// Small blocks and records, so a file of a few KiB crosses every boundary.
const SMALL: Limits = Limits {
    block: 700,
    max_record: 400,
};

fn pack_with(limits: Limits, raw: &[u8], chunk: usize) -> (Vec<u8>, PackSummary) {
    let mut p = Packer::with_limits(Vec::new(), limits);
    for part in raw.chunks(chunk.max(1)) {
        p.write_all(part).expect("a Vec takes every write");
    }
    p.finish().expect("a Vec takes every write")
}

fn pack(raw: &[u8]) -> Vec<u8> {
    pack_with(Limits::PRODUCTION, raw, usize::MAX).0
}

fn unpack(packed: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    RawReader::new(packed).read_to_end(&mut out)?;
    Ok(out)
}

/// One WAL record of version 1 to 4, exactly as `ws_frame_spill` lays it out.
fn record(version: u8, seq: u64, receipt: i64, endpoint: u8, frame: &[u8]) -> Vec<u8> {
    let mut r = vec![b'T', b'V', b'W', b'0' + version, 1];
    if version >= 2 {
        r.extend_from_slice(&seq.to_le_bytes());
    }
    if version >= 3 {
        r.extend_from_slice(&receipt.to_le_bytes());
    }
    if version >= 4 {
        r.push(endpoint);
    }
    r.extend_from_slice(&u32::try_from(frame.len()).expect("short").to_le_bytes());
    r.extend_from_slice(frame);
    let crc = crate::ws_frame_spill::crc32_ieee_of(&[&r[4..]]);
    r.extend_from_slice(&crc.to_le_bytes());
    r
}

/// A feed packet: code, length, segment, id, then `len - 8` body bytes that
/// move only a little with `step`, as a quote's do.
fn packet(code: u8, len: usize, id: u32, step: u8) -> Vec<u8> {
    let mut p = vec![code];
    p.extend_from_slice(&u16::try_from(len).expect("short").to_le_bytes());
    p.push(2);
    p.extend_from_slice(&id.to_le_bytes());
    p.extend((p.len()..len).map(|i| if i % 9 == 0 { step } else { i as u8 }));
    p
}

/// A session-like recording: frames of one to four stacked packets.
fn recording(records: u32) -> Vec<u8> {
    let mut raw = Vec::new();
    for i in 0..records {
        let mut frame = Vec::new();
        for k in 0..=(i % 4) {
            let (code, len) = [(4u8, 50usize), (8, 162), (2, 16), (5, 12)][((i + k) % 4) as usize];
            frame.extend(packet(code, len, 1_000 + (i * 7 + k) % 23, i as u8));
        }
        let seq = 1_790_000_000_000_000_000 + u64::from(i) * 131_072;
        raw.extend(record(
            4,
            seq,
            1_790_000_000_000_000_000 + i64::from(i) * 977,
            0,
            &frame,
        ));
    }
    raw
}

fn frame_strategy() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        6 => proptest::collection::vec((0usize..6, 0u32..5, any::<u8>()), 0..5).prop_map(|v| {
            v.into_iter()
                .flat_map(|(kind, id, step)| {
                    let (code, len) =
                        [(4, 50), (8, 162), (2, 16), (5, 12), (10, 8), (6, 255)][kind];
                    packet(code, len, id, step)
                })
                .collect()
        }),
        // A depth packet: the length leads its 12-byte header.
        1 => (any::<u8>(), any::<u32>()).prop_map(|(b, id)| {
            let mut p = 332u16.to_le_bytes().to_vec();
            p.extend_from_slice(&[41, 2]);
            p.extend_from_slice(&id.to_le_bytes());
            p.resize(332, b);
            p
        }),
        // An order update, and frames of every length from nothing up.
        1 => Just(br#"{"Data":{"OrderNo":"1"},"Type":"order_alert"}"#.to_vec()),
        3 => proptest::collection::vec(any::<u8>(), 0..512),
    ]
}

/// Records of every version with rubbish between them, then flips, holes,
/// insertions and a cut end.
fn raw_strategy() -> impl Strategy<Value = Vec<u8>> {
    let piece = prop_oneof![
        8 => (any::<u64>(), any::<i64>(), any::<u8>(), frame_strategy())
            .prop_map(|(s, r, e, f)| record(4, s, r, e, &f)),
        2 => (1u8..4, any::<u64>(), any::<i64>(), frame_strategy())
            .prop_map(|(v, s, r, f)| record(v, s, r, 0, &f)),
        1 => proptest::collection::vec(any::<u8>(), 0..90),
        1 => Just(b"TVW4TVW4TVPACK1\n".to_vec()),
        1 => Just(MAGIC.to_vec()),
    ];
    let damage = (any::<prop::sample::Index>(), 0u8..4, any::<u8>());
    (
        proptest::collection::vec(piece, 0..24),
        proptest::collection::vec(damage, 0..4),
        any::<prop::sample::Index>(),
        any::<bool>(),
    )
        .prop_map(|(pieces, damages, cut_at, cut)| {
            let mut raw = pieces.concat();
            for (at, kind, byte) in damages {
                if raw.is_empty() {
                    break;
                }
                let i = at.index(raw.len());
                match kind {
                    0 => raw[i] ^= 1 << (byte % 8),
                    1 => {
                        let end = (i + usize::from(byte)).min(raw.len());
                        raw.drain(i..end);
                    }
                    2 => raw.insert(i, byte),
                    _ => raw[i] = byte,
                }
            }
            if cut && !raw.is_empty() {
                raw.truncate(cut_at.index(raw.len()));
            }
            raw
        })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(400))]

    #[test]
    fn proptest_pack_unpack_is_identity(raw in raw_strategy()) {
        prop_assert_eq!(&unpack(&pack(&raw)).expect("whole"), &raw);
        let (small, summary) = pack_with(SMALL, &raw, usize::MAX);
        prop_assert_eq!(summary.raw_bytes, raw.len() as u64);
        prop_assert_eq!(&unpack(&small).expect("small blocks"), &raw);
    }

    #[test]
    fn proptest_output_is_independent_of_write_chunking(
        raw in raw_strategy(), chunk in 1usize..900,
    ) {
        prop_assert_eq!(
            pack_with(SMALL, &raw, chunk).0,
            pack_with(SMALL, &raw, usize::MAX).0
        );
    }

    /// Any change past the mark: an error, or (a change that means nothing)
    /// exactly the recorded bytes. Never other bytes, never a panic.
    #[test]
    fn proptest_damaged_packed_input_errors_and_never_panics(
        raw in raw_strategy(),
        at in any::<prop::sample::Index>(),
        with in 1u8..=255,
        inserted in proptest::collection::vec(any::<u8>(), 0..3),
        noise in proptest::collection::vec(any::<u8>(), 0..600),
    ) {
        let (good, _) = pack_with(SMALL, &raw, usize::MAX);
        let mut bad = good.clone();
        let i = MAGIC.len() + at.index(bad.len() - MAGIC.len());
        bad[i] ^= with;
        bad.splice(i..i, inserted);
        if let Ok(back) = unpack(&bad) {
            prop_assert_eq!(&back, &raw);
        }
        let mut rubbish = MAGIC.to_vec();
        rubbish.extend(noise);
        drop(unpack(&rubbish));
    }

    #[test]
    fn proptest_a_plain_recording_reads_as_it_is(raw in raw_strategy()) {
        prop_assume!(!raw.starts_with(&MAGIC[..3]));
        prop_assert_eq!(&unpack(&raw).expect("plain"), &raw);
    }

    #[test]
    fn proptest_difference_round_trips(now in any::<u64>(), before in any::<u64>()) {
        prop_assert_eq!(add_difference(before, difference(now, before)), now);
    }
}

/// The packer's CRC is the WAL's: if they ever differed, every record would
/// be kept as it is and nothing would shrink.
#[test]
fn the_checksum_is_the_one_the_wal_writes() {
    let bytes: Vec<u8> = (0..5_000u32).map(|i| (i * 31 % 251) as u8).collect();
    assert_eq!(
        crc32(&bytes),
        crate::ws_frame_spill::crc32_ieee_of(&[&bytes])
    );
    assert_eq!(crc32(b"123456789"), 0xCBF4_3926, "the CRC-32 check value");
}

#[test]
fn an_empty_recording_round_trips() {
    let packed = pack(b"");
    assert_eq!(packed.len(), MAGIC.len() + 1 + 8);
    assert_eq!(unpack(&packed).expect("empty"), b"");
    assert_eq!(unpack(b"").expect("an empty plain file"), b"");
}

/// The end mark carries the total and `finish` says what it kept unpacked: a
/// file whose packer was dropped without it is refused.
#[test]
fn test_packer_finish_writes_the_end_and_counts_what_was_kept() {
    let mut raw = recording(3);
    let whole = raw.len() as u64;
    raw.extend_from_slice(b"TVW4 torn");
    let (packed, summary) = pack_with(Limits::PRODUCTION, &raw, 100);
    assert_eq!(
        summary,
        PackSummary {
            raw_bytes: whole + 9,
            literal_bytes: 9
        }
    );
    assert!(packed.ends_with(&(whole + 9).to_le_bytes()));
    assert_eq!(unpack(&packed).expect("whole"), raw);

    let mut unfinished = Vec::new();
    let mut p = Packer::with_limits(&mut unfinished, SMALL);
    p.write_all(&recording(24))
        .expect("a Vec takes every write");
    drop(p);
    assert!(unfinished.len() > MAGIC.len(), "some blocks were written");
    assert!(unpack(&unfinished).is_err());
}

/// A cut at any byte is an error, gzipped (the stored form) or not. One and
/// two bytes of the bare mark are left out: they are also how a WAL starts.
#[test]
fn every_cut_file_is_refused() {
    let raw = recording(24);
    let (packed, _) = pack_with(SMALL, &raw, usize::MAX);
    for n in 3..packed.len() {
        assert!(unpack(&packed[..n]).is_err(), "cut at {n}");
    }
    let mut longer = packed.clone();
    longer.push(0);
    assert!(unpack(&longer).is_err(), "nothing may follow the end");

    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(&packed).expect("gzip");
    let gz = gz.finish().expect("gzip");
    let read = |bytes: &[u8]| {
        let mut out = Vec::new();
        RawReader::new(flate2::read::MultiGzDecoder::new(bytes))
            .read_to_end(&mut out)
            .map(|_| out)
    };
    assert_eq!(read(&gz).expect("whole"), raw);
    for n in 1..gz.len() {
        assert!(read(&gz[..n]).is_err(), "gzip cut at {n}");
    }
}

/// An error stays an error: a caller that reads again after one must not get
/// a clean end.
#[test]
fn a_failed_read_never_turns_into_a_clean_end() {
    let (mut packed, _) = pack_with(SMALL, &recording(24), usize::MAX);
    let last = packed.len() - 1;
    packed[last] ^= 1;
    let mut r = RawReader::new(packed.as_slice());
    let mut buf = [0u8; 64];
    let first = loop {
        match r.read(&mut buf) {
            Ok(0) => break None,
            Ok(_) => {}
            Err(e) => break Some(e.kind()),
        }
    };
    assert_eq!(first, Some(ErrorKind::InvalidData));
    assert!(r.read(&mut buf).is_err());
}

/// A claimed length is refused before anything of that size is allocated or
/// read.
#[test]
fn a_length_over_the_block_limit_is_refused() {
    for tag in [TAG_RECORDS, TAG_LITERAL] {
        let mut f = MAGIC.to_vec();
        f.push(tag);
        f.extend_from_slice(&u32::MAX.to_le_bytes());
        let e = unpack(&f).expect_err("too long");
        assert!(e.to_string().contains("out of range"), "{e}");
    }
    let mut empty = MAGIC.to_vec();
    empty.push(TAG_LITERAL);
    empty.extend_from_slice(&[0; 8]);
    assert!(unpack(&empty).is_err(), "an empty block says nothing");
}

/// Past the history limit packets are stored without a difference, on both
/// sides alike.
#[test]
fn more_than_65536_headers_still_round_trip() {
    let ids = u32::try_from(MAX_HISTORY).expect("small") + 500;
    let mut raw = Vec::new();
    for round in 0..2u8 {
        for id in 0..ids {
            raw.extend(record(4, u64::from(id), 0, 0, &packet(2, 16, id, round)));
        }
    }
    let (packed, summary) = pack_with(Limits::PRODUCTION, &raw, 1 << 20);
    assert_eq!(summary.literal_bytes, 0);
    assert_eq!(unpack(&packed).expect("unpack"), raw);
}

/// A records block's check must see a wrong byte inside a record. A CRC-32
/// over the rebuilt records would not (each ends in its own matching CRC), so
/// this pins that the check is over the list of the records' CRCs.
#[test]
fn a_wrong_byte_inside_a_record_is_caught_without_gzip() {
    let raw = record(4, 5, 6, 0, &packet(4, 50, 77, 9));
    let good = pack(&raw);
    // The last piece of the packet sits just before the check, the end mark
    // and the total.
    let at = good.len() - (4 + 1 + 8) - 1;
    let mut bad = good.clone();
    bad[at] ^= 0x10;
    let e = unpack(&bad).expect_err("a wrong byte");
    assert!(e.to_string().contains("checksum"), "{e}");
    assert_eq!(unpack(&good).expect("good"), raw);
}

/// Production limits, a recording of several blocks, a record over the limit
/// in the middle, written in uneven chunks.
#[test]
fn a_recording_of_several_full_blocks_round_trips() {
    let part = recording(9_000);
    let mut raw = Vec::new();
    while raw.len() < 2 * BLOCK_BYTES {
        raw.extend_from_slice(&part);
    }
    let long = record(4, 1, 1, 0, &vec![7u8; WAL_RESYNC_MAX_FRAME_BYTES + 1]);
    raw.extend_from_slice(&long);
    raw.extend_from_slice(&part);
    let (packed, summary) = pack_with(Limits::PRODUCTION, &raw, 999_983);
    assert_eq!(summary.raw_bytes, raw.len() as u64);
    assert_eq!(
        summary.literal_bytes,
        long.len() as u64,
        "only the long one"
    );
    assert!(packed.len() < raw.len() / 2 + long.len());
    assert!(unpack(&packed).expect("unpack") == raw);
}

/// False record starts whose stamped lengths all point far ahead: the search
/// gives up on a bound instead of checksumming the block once per start.
#[test]
fn a_file_of_false_record_starts_packs_in_bounded_work() {
    let mut false_start = b"TVW4".to_vec();
    false_start.extend_from_slice(&[0; 18]);
    false_start.extend_from_slice(&3_000_000u32.to_le_bytes());
    let mut raw = false_start.repeat(200_000);
    raw.extend(recording(4));
    let p = {
        let mut p = Packer::new(Vec::new());
        p.buf.clone_from(&raw);
        p
    };
    assert_eq!(p.literal_end(), raw.len(), "gave up, kept the rest");
    assert!(unpack(&pack(&raw)).expect("unpack") == raw);
}

/// Written through the real WAL writer, no byte of a clean segment is kept as
/// it is: the packer's idea of a record is the writer's.
#[test]
fn a_live_written_segment_packs_with_no_literal_block() {
    use crate::ws_frame_spill::{WalEndpoint, WsFrameSpill, WsType};
    let dir = std::env::temp_dir().join(format!("tv-raw-pack-live-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&dir));
    std::fs::create_dir_all(&dir).expect("dir");
    let spill = WsFrameSpill::new(&dir).expect("spill");
    for i in 0..300u32 {
        let mut frame = packet(8, 162, i % 7, i as u8);
        frame.extend(packet(4, 50, 100 + i % 5, i as u8));
        let endpoint = [WalEndpoint::MainFeed, WalEndpoint::Depth20][(i % 2) as usize];
        let _outcome = spill.append_with_seq_at(
            WsType::LiveFeed,
            frame,
            u64::from(i + 1) << 17,
            1_790_000_000_000_000_000 + i64::from(i),
            endpoint,
        );
    }
    const DRAIN_SECS: u64 = 20;
    assert_eq!(
        spill.shutdown(std::time::Duration::from_secs(DRAIN_SECS)),
        0
    );
    drop(spill);
    let mut segments = 0;
    for entry in std::fs::read_dir(&dir).expect("dir").flatten() {
        if entry.path().extension().is_none_or(|e| e != "wal") {
            continue;
        }
        let raw = std::fs::read(entry.path()).expect("segment");
        let (packed, summary) = pack_with(Limits::PRODUCTION, &raw, 4_096);
        assert_eq!(summary.literal_bytes, 0, "{}", entry.path().display());
        assert!(raw.len() > 60_000 && packed.len() < raw.len() / 2);
        assert_eq!(unpack(&packed).expect("unpack"), raw);
        segments += 1;
    }
    assert_eq!(segments, 1);
    drop(std::fs::remove_dir_all(&dir));
}

/// The reader every consumer of `raw-frames/` goes through: a packed segment
/// and an old plain one unzip to the same file, a damaged packed one leaves
/// nothing behind, and one that was only gunzipped is recognised.
#[test]
fn test_gunzip_to_and_is_packed_recording_read_both_forms() {
    use crate::raw_frame_fetch::{gunzip_to, is_packed_recording};
    let dir = std::env::temp_dir().join(format!("tv-raw-pack-fetch-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&dir));
    std::fs::create_dir_all(&dir).expect("dir");
    let mut raw = recording(500);
    raw.extend_from_slice(b"TVW4\x01torn");
    let gzip = |bytes: &[u8]| {
        let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        enc.write_all(bytes).expect("gzip");
        enc.finish().expect("gzip")
    };
    let packed = pack(&raw);
    for (name, stored) in [("plain", gzip(&raw)), ("packed", gzip(&packed))] {
        let src = dir.join(format!("{name}.wal.gz"));
        let dst = dir.join(format!("{name}.wal"));
        std::fs::write(&src, stored).expect("write");
        assert_eq!(gunzip_to(&src, &dst).expect(name), raw.len() as u64);
        assert!(std::fs::read(&dst).expect("read") == raw, "{name}");
        assert!(!is_packed_recording(&dst).expect("read"), "{name}");
    }

    let half = dir.join("half.wal");
    std::fs::write(&half, &packed).expect("write");
    assert!(is_packed_recording(&half).expect("read"), "only gunzipped");
    assert!(is_packed_recording(&dir.join("gone")).is_err());

    // Damage under a gzip that itself checks out.
    let mut flipped = packed.clone();
    flipped[packed.len() / 2] ^= 1;
    for (name, inner) in [("cut", &packed[..packed.len() - 1]), ("flipped", &flipped)] {
        let src = dir.join(format!("{name}.wal.gz"));
        let dst = dir.join(format!("{name}.wal"));
        std::fs::write(&src, gzip(inner)).expect("write");
        assert!(gunzip_to(&src, &dst).is_err(), "{name}");
        assert!(!dst.exists(), "{name}");
    }
    drop(std::fs::remove_dir_all(&dir));
}

fn golden_recording() -> Vec<u8> {
    let mut raw = recording(5);
    raw.extend(record(4, 9, -1, 3, br#"{"Type":"order_alert"}"#));
    raw.extend(record(3, 10, 11, 0, &packet(2, 16, 3, 1)));
    raw.extend(record(4, 12, 13, 0, &packet(2, 16, 1_000, 200)));
    raw.extend_from_slice(b"TVW4 torn");
    raw
}

/// The format on disk. If this fails, files already in the bucket may no
/// longer read back: the reader must keep accepting these exact bytes for
/// ever. A packer change may alter what is WRITTEN, but only with a second
/// golden file beside this one.
#[test]
fn golden_packed_file_still_unpacks() {
    let golden: Vec<u8> = GOLDEN_HEX
        .split_ascii_whitespace()
        .flat_map(|line| {
            (0..line.len())
                .step_by(2)
                .map(move |i| u8::from_str_radix(&line[i..i + 2], 16).expect("hex"))
        })
        .collect();
    assert_eq!(unpack(&golden).expect("golden"), golden_recording());
    assert_eq!(pack(&golden_recording()), golden, "the packer's output");
}

/// Real segments, by hand: `TV_RAW_PACK_DIR=<folder of *.wal.gz>`. Each file
/// is packed, gzipped, read back and compared. Kept out of the normal run
/// because it needs recordings.
#[test]
#[ignore = "needs TV_RAW_PACK_DIR with real *.wal.gz segments"]
fn real_segments_round_trip() {
    let dir = std::env::var("TV_RAW_PACK_DIR").expect("TV_RAW_PACK_DIR");
    let mut done = 0;
    for entry in std::fs::read_dir(dir).expect("folder").flatten() {
        if entry.path().extension().is_none_or(|e| e != "gz") {
            continue;
        }
        let stored = std::fs::read(entry.path()).expect("read");
        let mut raw = Vec::new();
        RawReader::new(flate2::read::MultiGzDecoder::new(stored.as_slice()))
            .read_to_end(&mut raw)
            .expect("stored file reads");
        let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut p = Packer::new(gz);
        p.write_all(&raw).expect("pack");
        let (gz, summary) = p.finish().expect("pack");
        let packed = gz.finish().expect("gzip");
        let mut back = Vec::new();
        RawReader::new(flate2::read::MultiGzDecoder::new(packed.as_slice()))
            .read_to_end(&mut back)
            .expect("unpack");
        assert!(back == raw, "{} differs", entry.path().display());
        writeln!(
            std::io::stderr(),
            "{}: {} recorded, {} stored, {} packed, {} kept as they are",
            entry.path().display(),
            raw.len(),
            stored.len(),
            packed.len(),
            summary.literal_bytes
        )
        .expect("stderr");
        done += 1;
    }
    assert!(done > 0, "no *.wal.gz in the folder");
}

/// [`golden_recording`] packed by the first released packer (format TVPACK1).
const GOLDEN_HEX: &str = "
54565041434b310a011e0300000600000001010101010100000000000332b24ef0321600000000000000000000000000
00000000000000000000ed0000000000ffe604040404f5470000000047080000000008b700000000b7ae00000000ae31
000000003100a2a2a2a28900070707071ee600000000e6470000000047080000000008b700000000b7ae00000000ae31
00000000310c00000032a210100c320c32a2103200160000007b2254797065223a226f726465725f616c657274227d05
050c0c00000202f7fd0303000000000303080802030a0a0b0b020202101010000000020202f0f6e90303030000000000
000f0f0f0808080102030a0a0a0b0b0b0c0c0c0d0d0d0e0e0e0f0f0f04040404323232320000000002020202e8f8feed
030303030000000000000000ffffffffffffffff1f1f1f1f08080808000203040a0a0a0a0b0b0b0b0c0c0c0c0d0d0d0d
0e0e0e0e0f0f0f0f10101010111111110002030413131313141414141515151516161616171717171818181819191919
1a1a1a1a000203041c1c1c1c1d1d1d1d1e1e1e1e1f1f1f1f202020202121212122222222232323230002030425252525
262626262727272728282828292929292a2a2a2a2b2b2b2b2c2c2c2c000203042e2e2e2e2f2f2f2f3030303031313131
0808a2a200000202efe8030300000000ffffffffffffffffffffffffffffffffffff1f1f080801030a0a0b0b0c0c0d0d
0e0e0f0f10101111010313131414151516161717181819191a1a01031c1c1d1d1e1e1f1f202021212222232301032525
26262727282829292a2a2b2b2c2c01032e2e2f2f30303131323233333434353501033737383839393a3a3b3b3c3c3d3d
3e3e010340404141424243434444454546464747010349494a4a4b4b4c4c4d4d4e4e4f4f505001035252535354545555
565657575858595901035b5b5c5c5d5d5e5e5f5f60606161626201036464656566666767686869696a6a6b6b01036d6d
6e6e6f6f70707171727273737474010376767777787879797a7a7b7b7c7c7d7d01037f7f808081818282838384848585
86860103888889898a8a8b8b8c8c8d8d8e8e8f8f01039191929293939494959596969797989801039a9a9b9b9c9c9d9d
9e9e9f9fa0a0a1a1506ed9f6022d00000054565733010a000000000000000b0000000000000010000000021000020300
000008010a0b0c0d0e0fc1f14df17a01b861012e0000000100000001001000000006000000000000001c000000000000
0001000000100000000002100002e80300000f08c80a0b0c0d0e0f312c758c02090000005456573420746f726eeeaf73
f2008203000000000000
";
