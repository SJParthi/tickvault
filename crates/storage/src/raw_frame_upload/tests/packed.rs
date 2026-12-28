//! Packed WAL segments through the uploader (owner Quote 68 step 4): stored
//! smaller under the same key, never marked before the stored object was read
//! back and compared, plain gzip whenever packing cannot be used, and never a
//! false second copy.

use super::*;
use std::sync::atomic::AtomicI64;

/// A WAL-shaped segment big enough to shrink: `records` quote-like records.
fn segment_bytes(records: u64) -> Vec<u8> {
    let mut raw = Vec::new();
    for i in 0..records {
        let mut frame = vec![4u8, 50, 0, 2];
        frame.extend_from_slice(&(1_000 + (i % 9) as u32).to_le_bytes());
        frame.extend((0..42u64).map(|b| {
            if b % 7 == 0 {
                (i * 13 + b) as u8
            } else {
                b as u8
            }
        }));
        let mut body = vec![1u8];
        body.extend_from_slice(&((i + 1) << 17).to_le_bytes());
        body.extend_from_slice(&(1_790_000_000_000_000_000 + i).to_le_bytes());
        body.push(0);
        body.extend_from_slice(&50u32.to_le_bytes());
        body.extend_from_slice(&frame);
        raw.extend_from_slice(b"TVW4");
        raw.extend_from_slice(&body);
        raw.extend_from_slice(&crate::ws_frame_spill::crc32_ieee_of(&[&body]).to_le_bytes());
    }
    raw
}

async fn pass(store: &FakeStore, dir: &Path, packing: Packing) -> UploadPassSummary {
    run_wal_pass_with(
        store,
        dir,
        usize::MAX,
        &always,
        &never_open,
        SystemTime::now(),
        &move || packing,
    )
    .await
}

fn is_packed(gzip: &[u8]) -> bool {
    let mut first = [0u8; 8];
    GzDecoder::new(gzip).read_exact(&mut first).is_ok() && first == crate::raw_frame_pack::MAGIC
}

fn gunzipped_recording(gzip: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    recording_reader(gzip)
        .read_to_end(&mut out)
        .expect("readable"); // APPROVED: test-only
    out
}

/// Today's bytes for `raw`: gzip level 1 of the bytes themselves.
fn plain_gzip(raw: &[u8]) -> Vec<u8> {
    let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
    enc.write_all(raw).expect("gzip"); // APPROVED: test-only
    enc.finish().expect("gzip") // APPROVED: test-only
}

#[tokio::test]
async fn a_packed_segment_is_smaller_read_back_and_then_marked() {
    let dir = temp_wal_dir("pk-ok");
    let raw = segment_bytes(3_000);
    let seg = plant(&dir, SEG, &raw);
    let store = FakeStore::default();
    let s = pass(&store, &dir, Packing::Packed).await;
    assert_eq!((s.uploaded, s.failed, s.backlog_after), (1, 0, 0));
    let key = segment_key(SEG, 0);
    assert!(key.ends_with(".wal.gz"), "the same key as a plain segment");
    let stored = store.body(&key);
    assert!(is_packed(&stored));
    assert!(stored.len() * 3 < plain_gzip(&raw).len() * 2);
    assert_eq!(gunzipped_recording(&stored), raw);
    let gets = store.gets.lock().expect("lock").clone(); // APPROVED: test-only
    assert_eq!(gets, std::slice::from_ref(&key), "one read-back");
    let m = read_marker(&markers_dir(&dir), SEG).expect("marker"); // APPROVED: test-only
    assert_eq!((m.version, m.key), (MARKER_VERSION, key));
    assert_eq!(
        (m.raw_len, m.gzip_len),
        (raw.len() as u64, stored.len() as u64)
    );
    assert_eq!(m.first_frame_seq, Some(1 << 17));
    // The prune hashes the local file against the marker, as before.
    assert!(remove_verified_wal(&markers_dir(&dir), &seg).expect("prune")); // APPROVED: test-only
    assert!(!seg.exists());
    drop(std::fs::remove_dir_all(&dir));
}

/// Quote 68: no marker, so no local delete, unless the stored object came
/// back and held the recording. The next healthy pass finishes the job
/// without a second upload.
#[tokio::test]
async fn a_bad_read_back_writes_no_marker_and_the_prune_refuses_the_file() {
    for fault in [
        GetFault::Wrong,
        GetFault::Short,
        GetFault::Refused,
        GetFault::Hung,
        GetFault::Archived,
    ] {
        let dir = temp_wal_dir("pk-bad");
        let raw = segment_bytes(400);
        let seg = plant(&dir, SEG, &raw);
        let mut store = FakeStore {
            get_fault: Some(fault),
            call_budget: Some(Duration::from_millis(400)),
            ..FakeStore::default()
        };
        let s = pass(&store, &dir, Packing::Packed).await;
        assert_eq!((s.marked(), s.failed), (0, 1), "{fault:?}");
        assert_eq!(store.put_count(), 1, "{fault:?}");
        let markers = markers_dir(&dir);
        assert!(
            !marker_matches(&markers, &seg, raw.len() as u64),
            "{fault:?}"
        );
        assert!(!remove_verified_wal(&markers, &seg).expect("prune")); // APPROVED: test-only
        assert!(seg.exists(), "{fault:?}");

        store.get_fault = None;
        store.call_budget = None;
        let s = pass(&store, &dir, Packing::Packed).await;
        assert_eq!((s.reused, s.failed), (1, 0), "{fault:?}");
        assert_eq!(store.put_count(), 1, "the stored object was reused");
        assert!(marker_matches(&markers, &seg, raw.len() as u64));
        drop(std::fs::remove_dir_all(&dir));
    }
}

/// A download that never returns is a time-out, which is what makes the pass
/// report the store unreachable after three.
#[tokio::test]
async fn three_hung_read_backs_mark_the_store_unreachable() {
    let dir = temp_wal_dir("pk-hung");
    for i in 0..4 {
        plant(
            &dir,
            &format!("ws-frames-0179000000000000000{i}.wal"),
            &segment_bytes(2),
        );
    }
    let store = FakeStore {
        get_fault: Some(GetFault::Hung),
        call_budget: Some(Duration::from_millis(400)),
        ..FakeStore::default()
    };
    let s = tokio::time::timeout(PASS_MUST_END_WITHIN, pass(&store, &dir, Packing::Packed))
        .await
        .expect("the pass must end"); // APPROVED: test-only
    assert_eq!((s.marked(), s.failed), (0, MAX_CONSECUTIVE_FAILURES));
    assert!(s.store_unreachable);
    drop(std::fs::remove_dir_all(&dir));
}

/// An object found there with these exact gzip bytes, already in an archive
/// class, is accepted on its checksum: it cannot be read for hours.
#[tokio::test]
async fn an_identical_archived_object_is_reused_on_its_checksum() {
    let dir = temp_wal_dir("pk-deep");
    let raw = segment_bytes(50);
    let seg = plant(&dir, SEG, &raw);
    let stored = prepare_segment(&seg, StoredAs::Recording(Packing::Packed))
        .expect("prepare") // APPROVED: test-only
        .gzip;
    let store = FakeStore {
        get_fault: Some(GetFault::Archived),
        ..FakeStore::default()
    };
    store.preload_body(&segment_key(SEG, 0), stored);
    let s = pass(&store, &dir, Packing::Packed).await;
    assert_eq!((s.reused, s.failed), (1, 0));
    assert_eq!(store.put_count(), 0);
    assert!(marker_matches(&markers_dir(&dir), &seg, raw.len() as u64));
    drop(std::fs::remove_dir_all(&dir));
}

/// A crash between an upload and its marker, then the other form on the
/// retry: the same recording is already there, so it is reused, whichever
/// form came first. A sidecar here would make the replay refuse the day.
#[tokio::test]
async fn the_same_recording_in_the_other_form_is_reused_with_no_second_copy() {
    for (first, second) in [
        (Packing::Plain, Packing::Packed),
        (Packing::Packed, Packing::Plain),
    ] {
        let dir = temp_wal_dir("pk-switch");
        let raw = segment_bytes(300);
        let seg = plant(&dir, SEG, &raw);
        let store = FakeStore::default();
        assert_eq!(pass(&store, &dir, first).await.uploaded, 1);
        remove_marker(&markers_dir(&dir), &seg);
        let s = pass(&store, &dir, second).await;
        assert_eq!(
            (s.reused, s.uploaded_sidecar, s.failed),
            (1, 0, 0),
            "{first:?}"
        );
        assert_eq!(store.put_count(), 1);
        let key = segment_key(SEG, 0);
        let stored = store.body(&key);
        assert_eq!(is_packed(&stored), first == Packing::Packed);
        // The marker describes the object that IS there.
        let m = read_marker(&markers_dir(&dir), SEG).expect("marker"); // APPROVED: test-only
        assert_eq!((m.key, m.gzip_len), (key, stored.len() as u64));
        let (_, digest) = digest_of(stored.as_slice(), u64::MAX).expect("digest"); // APPROVED: test-only
        assert_eq!(m.gzip_sha256, hex_encode(&digest));
        assert_eq!(m.raw_len, raw.len() as u64);
        drop(std::fs::remove_dir_all(&dir));
    }
}

/// The faults that say nothing about the object at the key.
const READ_FAULTS: [GetFault; 4] = [
    GetFault::Refused,
    GetFault::Hung,
    GetFault::Short,
    GetFault::Wrong,
];

/// The other form is at the key and its download goes wrong once: a second
/// copy could never be deleted and would make the day unreadable, so a packed
/// segment waits on disk and the next healthy pass reuses the object.
#[tokio::test]
async fn an_unreadable_object_in_the_other_form_waits_and_never_becomes_a_second_copy() {
    for fault in READ_FAULTS {
        let dir = temp_wal_dir("pk-wait");
        let raw = segment_bytes(300);
        let seg = plant(&dir, SEG, &raw);
        let mut store = FakeStore {
            get_fault: Some(fault),
            call_budget: Some(Duration::from_millis(400)),
            ..FakeStore::default()
        };
        let key = segment_key(SEG, 0);
        store.preload_body(&key, plain_gzip(&raw));
        let s = pass(&store, &dir, Packing::Packed).await;
        assert_eq!(
            (s.marked(), s.uploaded_sidecar, s.failed),
            (0, 0, 1),
            "{fault:?}"
        );
        assert_eq!(store.put_count(), 0, "{fault:?}");
        assert_eq!(store.get_count(), 1, "{fault:?}");
        let markers = markers_dir(&dir);
        assert!(!markers.join(SEG).exists(), "{fault:?}");
        assert!(!remove_verified_wal(&markers, &seg).expect("prune")); // APPROVED: test-only
        assert!(seg.exists(), "{fault:?}");

        store.get_fault = None;
        store.call_budget = None;
        let s = pass(&store, &dir, Packing::Packed).await;
        assert_eq!(
            (s.reused, s.uploaded_sidecar, s.failed),
            (1, 0, 0),
            "{fault:?}"
        );
        assert_eq!(store.put_count(), 0, "{fault:?}");
        let m = read_marker(&markers, SEG).expect("marker"); // APPROVED: test-only
        assert_eq!(m.key, key);
        drop(std::fs::remove_dir_all(&dir));
    }
}

/// Which outcome the wait is: a hung comparison counts as a time-out, so three
/// in a row still mark the store unreachable.
#[tokio::test]
async fn three_hung_comparisons_mark_the_store_unreachable() {
    let dir = temp_wal_dir("pk-hungcmp");
    let raw = segment_bytes(2);
    let store = FakeStore {
        get_fault: Some(GetFault::Hung),
        call_budget: Some(Duration::from_millis(400)),
        ..FakeStore::default()
    };
    for i in 0..4 {
        let name = format!("ws-frames-0179000000000000000{i}.wal");
        plant(&dir, &name, &raw);
        store.preload_body(&segment_key(&name, 0), plain_gzip(&raw));
    }
    let s = tokio::time::timeout(PASS_MUST_END_WITHIN, pass(&store, &dir, Packing::Packed))
        .await
        .expect("the pass must end"); // APPROVED: test-only
    assert_eq!((s.marked(), s.failed), (0, MAX_CONSECUTIVE_FAILURES));
    assert!(s.store_unreachable);
    assert_eq!(store.put_count(), 0);
    drop(std::fs::remove_dir_all(&dir));
}

/// Plain gzip is what a disk-pressure batch writes: it asks twice, then takes
/// the second key so the disk can be freed, and overwrites nothing.
#[tokio::test]
async fn a_plain_pass_asks_twice_and_then_uses_the_sidecar_key() {
    for fault in READ_FAULTS {
        let dir = temp_wal_dir("pk-press");
        let raw = segment_bytes(300);
        let seg = plant(&dir, SEG, &raw);
        let packed = prepare_segment(&seg, StoredAs::Recording(Packing::Packed))
            .expect("prepare") // APPROVED: test-only
            .gzip;
        let store = FakeStore {
            get_fault: Some(fault),
            call_budget: Some(Duration::from_millis(400)),
            ..FakeStore::default()
        };
        let key = segment_key(SEG, 0);
        store.preload_body(&key, packed.clone());
        let s = pass(&store, &dir, Packing::Plain).await;
        assert_eq!(
            (s.uploaded_sidecar, s.reused, s.failed),
            (1, 0, 0),
            "{fault:?}"
        );
        assert_eq!(store.get_count(), 2, "{fault:?}");
        assert_eq!(store.body(&key), packed, "never overwritten");
        let m = read_marker(&markers_dir(&dir), SEG).expect("marker"); // APPROVED: test-only
        assert!(m.key.contains(".wal.sha-"), "{}", m.key);
        assert_eq!(store.body(&m.key), plain_gzip(&raw));
        assert!(remove_verified_wal(&markers_dir(&dir), &seg).expect("prune")); // APPROVED: test-only
        drop(std::fs::remove_dir_all(&dir));
    }
}

/// An object that can never be compared (larger than any segment, or in an
/// archive class) cannot be waited for: the bytes go to the sidecar key.
#[tokio::test]
async fn an_object_that_can_never_be_compared_goes_to_the_sidecar_key() {
    for (archived, gets) in [(false, 0), (true, 1)] {
        let dir = temp_wal_dir("pk-never");
        let raw = segment_bytes(300);
        let seg = plant(&dir, SEG, &raw);
        let store = FakeStore {
            get_fault: archived.then_some(GetFault::Archived),
            ..FakeStore::default()
        };
        let key = segment_key(SEG, 0);
        store.preload_body(&key, plain_gzip(&raw));
        if !archived {
            store.preload(
                &key,
                S3ObjectMeta {
                    len: READ_BACK_MAX_BYTES + 1,
                    checksum_sha256_b64: None,
                },
            );
        }
        let prepared = prepare_segment(&seg, StoredAs::Recording(Packing::Packed)).expect("ok"); // APPROVED: test-only
        let there = store.head_object(&key).await.expect("head").expect("there"); // APPROVED: test-only
        assert_eq!(
            same_recording(&store, &key, &there, &prepared).await,
            SameRecording::Different
        );
        assert_eq!(store.get_count(), gets);
        if !archived {
            let s = pass(&store, &dir, Packing::Packed).await;
            assert_eq!((s.uploaded_sidecar, s.failed), (1, 0));
        }
        drop(std::fs::remove_dir_all(&dir));
    }
}

/// The comparison's time limit follows the object it downloads: a plain copy
/// is larger than the packed retry that asks about it.
#[tokio::test]
async fn the_comparison_budget_is_sized_by_the_stored_object() {
    let dir = temp_wal_dir("pk-budget");
    let raw = segment_bytes(3_000);
    plant(&dir, SEG, &raw);
    let store = FakeStore::default();
    let there = plain_gzip(&raw);
    store.preload_body(&segment_key(SEG, 0), there.clone());
    assert_eq!(pass(&store, &dir, Packing::Packed).await.reused, 1);
    let lens = store.budget_lens.lock().expect("lock").clone(); // APPROVED: test-only
    assert_eq!(lens.len(), 2, "the canonical key, then the comparison");
    assert!(lens[0] < lens[1], "{lens:?}");
    assert_eq!(lens[1], there.len() as u64);
    drop(std::fs::remove_dir_all(&dir));
}

/// A stored object with no checksum, or only a multipart one, is judged on
/// its length and its content.
#[tokio::test]
async fn an_object_without_a_whole_checksum_is_still_compared() {
    for checksum in [None, Some("bm90IGEgd2hvbGUgb25l-3".to_string())] {
        let dir = temp_wal_dir("pk-nosha");
        let raw = segment_bytes(300);
        plant(&dir, SEG, &raw);
        let store = FakeStore::default();
        let key = segment_key(SEG, 0);
        let there = plain_gzip(&raw);
        store.preload_body(&key, there.clone());
        store.preload(
            &key,
            S3ObjectMeta {
                len: there.len() as u64,
                checksum_sha256_b64: checksum,
            },
        );
        let s = pass(&store, &dir, Packing::Packed).await;
        assert_eq!((s.reused, s.uploaded_sidecar, s.failed), (1, 0, 0));
        drop(std::fs::remove_dir_all(&dir));
    }
}

/// Really different content or a foreign object that arrived whole: nothing is
/// overwritten and the bytes go to the sidecar key, read back too.
#[tokio::test]
async fn different_content_still_goes_to_the_sidecar_key() {
    let raw = segment_bytes(300);
    let mut other = raw.clone();
    other.truncate(raw.len() - 80);
    let mut longer = raw.clone();
    longer.extend(segment_bytes(1));
    for there in [
        plain_gzip(&other),
        plain_gzip(&longer),
        b"not gzip".to_vec(),
    ] {
        for packing in [Packing::Packed, Packing::Plain] {
            let dir = temp_wal_dir("pk-other");
            plant(&dir, SEG, &raw);
            let store = FakeStore::default();
            let key = segment_key(SEG, 0);
            store.preload_body(&key, there.clone());
            let s = pass(&store, &dir, packing).await;
            assert_eq!((s.uploaded_sidecar, s.reused, s.failed), (1, 0, 0));
            assert_eq!(store.body(&key), there, "never overwritten");
            let m = read_marker(&markers_dir(&dir), SEG).expect("marker"); // APPROVED: test-only
            assert!(m.key.contains(".wal.sha-"), "{}", m.key);
            assert_eq!(gunzipped_recording(&store.body(&m.key)), raw);
            let expected_gets = if packing == Packing::Packed { 2 } else { 1 };
            assert_eq!(store.get_count(), expected_gets, "compared, then read back");
            drop(std::fs::remove_dir_all(&dir));
        }
    }
}

/// The switch off (or the session on): exactly the bytes this uploader wrote
/// before packing existed, and no download.
#[tokio::test]
async fn a_plain_pass_writes_the_bytes_it_always_wrote() {
    let dir = temp_wal_dir("pk-off");
    let raw = segment_bytes(200);
    plant(&dir, SEG, &raw);
    let store = FakeStore::default();
    assert_eq!(pass(&store, &dir, Packing::Plain).await.uploaded, 1);
    assert_eq!(store.body(&segment_key(SEG, 0)), plain_gzip(&raw));
    assert_eq!(store.get_count(), 0);
    drop(std::fs::remove_dir_all(&dir));
}

/// The form is chosen per segment: a pressure pass that starts before 09:00
/// packs until then and writes plain gzip from there on.
#[tokio::test]
async fn a_pass_that_runs_into_the_session_stops_packing_there() {
    let dir = temp_wal_dir("pk-0900");
    let names: Vec<String> = (0..4)
        .map(|i| format!("ws-frames-0179000000000000000{i}.wal"))
        .collect();
    for name in &names {
        plant(&dir, name, &segment_bytes(20));
    }
    // 2026-09-21 08:57 IST, one more minute gone at every segment.
    let clock = AtomicI64::new(1_789_929_000 + 8 * 3_600 + 57 * 60);
    let packing = move || packing_at(true, clock.fetch_add(60, Ordering::SeqCst), None);
    let store = FakeStore::default();
    let s = run_wal_pass_with(
        &store,
        &dir,
        usize::MAX,
        &always,
        &never_open,
        SystemTime::now(),
        &packing,
    )
    .await;
    assert_eq!((s.uploaded, s.failed), (4, 0));
    let forms: Vec<bool> = names
        .iter()
        .map(|n| is_packed(&store.body(&segment_key(n, 0))))
        .collect();
    assert_eq!(
        forms,
        [true, true, false, false],
        "08:57, 08:58, 08:59, 09:00"
    );
    drop(std::fs::remove_dir_all(&dir));
}

#[test]
fn test_packing_at_is_packed_only_with_the_switch_on_and_no_session_near() {
    // 2026-09-21 00:00 IST (US DST summer: Choice B MCX persists until 23:34 IST).
    let at = |h: i64, m: i64| 1_789_929_000 + h * 3_600 + m * 60;
    let evening = Some((18 * 3_600, 19 * 3_600 + 30 * 60));
    assert_eq!(packing_at(true, at(23, 34), None), Packing::Packed);
    assert_eq!(packing_at(true, at(23, 45), None), Packing::Packed);
    assert_eq!(packing_at(true, at(3, 0), None), Packing::Packed);
    assert_eq!(packing_at(false, at(23, 45), None), Packing::Plain);
    for (h, m) in [(8, 59), (9, 0), (12, 0), (15, 45), (16, 0), (23, 33)] {
        assert_eq!(packing_at(true, at(h, m), None), Packing::Plain, "{h}:{m}");
    }
    // Evening Muhurat window on a weekend (2026-09-20 Sunday, outside weekday MCX session).
    let sun = |h: i64, m: i64| (1_789_929_000 - 86_400) + h * 3_600 + m * 60;
    for (h, m) in [(17, 59), (18, 0), (19, 29)] {
        assert_eq!(
            packing_at(true, sun(h, m), evening),
            Packing::Plain,
            "{h}:{m}"
        );
    }
    assert_eq!(packing_at(true, sun(19, 30), evening), Packing::Packed);
    assert_eq!(packing_at(true, sun(17, 58), evening), Packing::Packed);
}

/// The process-wide switch starts off and only ever allows packing.
#[test]
fn test_set_pack_segments_drives_packing_now() {
    assert_eq!(packing_now(), Packing::Plain, "off until the boot sets it");
    set_pack_segments(true);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0));
    let expected = packing_at(true, now, None);
    let got = packing_now();
    set_pack_segments(false);
    // The two clock reads may straddle a boundary; both answers are then
    // allowed, but never "packed" inside the session.
    assert!(got == expected || packing_at(true, now + 1, None) == got);
    assert_eq!(packing_now(), Packing::Plain);
}

/// A packer that returns an error, or whose output does not round-trip, costs
/// size only.
#[test]
fn a_failing_packer_falls_back_to_plain_gzip() {
    let dir = temp_wal_dir("pk-fall");
    let raw = segment_bytes(100);
    let seg = plant(&dir, SEG, &raw);
    let plain =
        prepare_or_plain(&seg, |_| anyhow::bail!("the packer is broken")).expect("plain instead"); // APPROVED: test-only
    assert!(!plain.packed);
    assert_eq!(plain.gzip, plain_gzip(&raw));
    let packed = prepare_or_plain(&seg, |p| {
        prepare_segment(p, StoredAs::Recording(Packing::Packed))
    })
    .expect("packed"); // APPROVED: test-only
    assert!(packed.packed && packed.gzip.len() < plain.gzip.len());
    // Neither form: an unreadable file stays a failure.
    assert!(prepare_or_plain(&dir.join("gone.wal"), |_| anyhow::bail!("x")).is_err());
    drop(std::fs::remove_dir_all(&dir));
}

/// The check that decides both the round trip and the read-back.
#[test]
fn check_decodes_to_accepts_both_forms_and_nothing_else() {
    let raw = segment_bytes(60);
    let sha = {
        use sha2::Digest as _;
        hex_encode(&sha2::Sha256::digest(&raw))
    };
    let len = raw.len() as u64;
    let mut packer = Packer::new(GzEncoder::new(Vec::new(), Compression::fast()));
    packer.write_all(&raw).expect("pack"); // APPROVED: test-only
    let packed = packer.finish().expect("pack").0.finish().expect("gzip"); // APPROVED: test-only
    for good in [&packed, &plain_gzip(&raw)] {
        assert!(check_decodes_to(good, len, &sha).is_ok());
        assert!(check_decodes_to(good, len + 1, &sha).is_err());
        assert!(check_decodes_to(good, len - 1, &sha).is_err());
        assert!(check_decodes_to(&good[..good.len() - 1], len, &sha).is_err());
    }
    let mut other = raw.clone();
    other[40] ^= 1;
    assert!(check_decodes_to(&plain_gzip(&other), len, &sha).is_err());
    assert!(
        check_decodes_to(b"", 0, &sha).is_err(),
        "nothing is not a gzip"
    );
}

/// An empty segment (the bucket already holds one) still uploads and marks.
#[tokio::test]
async fn an_empty_segment_is_packed_and_marked() {
    let dir = temp_wal_dir("pk-empty");
    let seg = plant(&dir, SEG, b"");
    let store = FakeStore::default();
    let s = pass(&store, &dir, Packing::Packed).await;
    assert_eq!((s.uploaded, s.failed), (1, 0));
    assert!(gunzipped_recording(&store.body(&segment_key(SEG, 0))).is_empty());
    assert!(marker_matches(&markers_dir(&dir), &seg, 0));
    drop(std::fs::remove_dir_all(&dir));
}

/// Spill, quarantine and report files are stored as they are, whatever the
/// switch says, even when their bytes start like a packed recording.
#[tokio::test]
async fn other_files_are_never_packed_nor_read_as_packed() {
    let dir = temp_wal_dir("pk-files");
    let mut body = crate::raw_frame_pack::MAGIC.to_vec();
    body.extend(segment_bytes(3));
    let file = plant(&dir, DAY_FILE, &body);
    let store = FakeStore::default();
    let set = ColdFileSet::seal_spill(&dir);
    let s = run_file_pass(&store, &set, usize::MAX, &always, &never_open).await;
    assert_eq!((s.uploaded, s.failed), (1, 0));
    let key = store.puts.lock().expect("lock")[0].clone(); // APPROVED: test-only
    assert_eq!(store.body(&key), plain_gzip(&body));
    let out = copy_file_verified(&store, &file, "live-fill-logs/x.gz").await;
    assert!(matches!(out, SegmentOutcome::Uploaded { .. }), "{out:?}");
    assert_eq!(store.body("live-fill-logs/x.gz"), plain_gzip(&body));
    assert_eq!(store.get_count(), 0);
    drop(std::fs::remove_dir_all(&dir));
}
