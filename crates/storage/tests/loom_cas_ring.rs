//! Loom model of the REAL multi-writer CAS seqlock rings (`cas_persistence.rs`).
//!
//! Under `--features loom`, `CasRecentSeqlockRing<N>` and `CasDropSeqlockRing<N>`
//! use `loom::sync::atomic::*` (including C11 `fence(Release)` / `fence(Acquire)`
//! and `spin_loop_hint` -> `yield_now`). Parameterizing `N = 1` forces guaranteed
//! slot collisions across concurrent writers and readers, verifying:
//!   1. Multi-writer slot collision never interleaves payload stores (zero torn reads).
//!   2. Sequence wraparound (`u64::MAX - 1 -> u64::MAX -> 2 -> 4`) never wedges at
//!      an odd lock state and never aliases the `0` empty-slot sentinel.
//!
//! Run with:
//!   cargo test -p tickvault-storage --features loom --test loom_cas_ring

#[cfg(feature = "loom")]
mod loom_tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use loom::model::Builder;
    use loom::sync::Arc;
    use loom::thread;
    use tickvault_common::constants::{
        CAS_INDEX_NAME_LEN, EXCHANGE_SEGMENT_BSE_EQ, EXCHANGE_SEGMENT_IDX_I,
        EXCHANGE_SEGMENT_NSE_EQ, EXCHANGE_SEGMENT_NSE_FNO,
    };
    use tickvault_storage::cas_persistence::{
        CasDropSeqlockRing, CasRecentDropEntry, CasRecentEntry, CasRecentSeqlockRing,
    };

    fn make_name(tag: &[u8]) -> ([u8; CAS_INDEX_NAME_LEN], u8) {
        let mut buf = [0u8; CAS_INDEX_NAME_LEN];
        let len = tag.len().min(CAS_INDEX_NAME_LEN);
        buf[..len].copy_from_slice(&tag[..len]);
        (buf, len as u8)
    }

    fn is_valid_drop(entry: &CasRecentDropEntry) -> bool {
        matches!(
            (
                entry.reason,
                entry.segment,
                entry.security_id,
                entry.ts_utc_secs
            ),
            ("non_finite", "NSE_EQ", 1001, 1_700_000_100)
                | ("security_id_width", "NSE_FNO", 2002, 1_700_000_200)
                | ("non_positive_ts", "BSE_EQ", 3003, 1_700_000_300)
        )
    }

    fn is_valid_recent(entry: &CasRecentEntry) -> bool {
        match entry.security_id {
            11_111 => {
                entry.kind == "stock_cas"
                    && entry.segment == "NSE_EQ"
                    && entry.price_paise == 111_100
                    && entry.reference_price_paise == 110_000
                    && entry.buy_qty_at_iep == 1_100
                    && entry.sell_qty_at_iep == 1_200
                    && entry.imbalance_qty == -100
                    && !entry.has_market_orders
                    && entry.ts_utc_secs == 1_700_010_001
                    && entry.index_name == "NIFTY_50_CAS_WRITER_0"
            }
            22_222 => {
                entry.kind == "index_cas_id"
                    && entry.segment == "IDX_I"
                    && entry.price_paise == 222_200
                    && entry.reference_price_paise == 220_000
                    && entry.buy_qty_at_iep == 2_100
                    && entry.sell_qty_at_iep == 2_200
                    && entry.imbalance_qty == 200
                    && entry.has_market_orders
                    && entry.ts_utc_secs == 1_700_020_002
                    && entry.index_name == "BANKNIFTY_CAS_WRITER1"
            }
            33_333 => {
                entry.kind == "index_cas_name"
                    && entry.segment == "NSE_FNO"
                    && entry.price_paise == 333_300
                    && entry.reference_price_paise == 330_000
                    && entry.buy_qty_at_iep == 3_100
                    && entry.sell_qty_at_iep == 3_200
                    && entry.imbalance_qty == -300
                    && !entry.has_market_orders
                    && entry.ts_utc_secs == 1_700_030_003
                    && entry.index_name == "FINNIFTY__CAS_WRITER2"
            }
            _ => false,
        }
    }

    /// Wave-33 Attacker 8 H5: two writers colliding on a 1-slot drop ring while
    /// a concurrent reader polls must NEVER produce a torn tuple.
    #[test]
    fn loom_cas_drop_ring_two_writers_one_reader_never_tears() {
        static EXECUTIONS: AtomicUsize = AtomicUsize::new(0);
        static CONCURRENT_READS: AtomicUsize = AtomicUsize::new(0);

        let mut builder = Builder::new();
        builder.preemption_bound = Some(2);
        builder.check(|| {
            EXECUTIONS.fetch_add(1, Ordering::Relaxed);
            let ring = Arc::new(CasDropSeqlockRing::<1>::new());
            ring.push_drop(1, EXCHANGE_SEGMENT_NSE_EQ, 1001, 1_700_000_100);

            let w1_ring = Arc::clone(&ring);
            let w1 = thread::spawn(move || {
                w1_ring.push_drop(2, EXCHANGE_SEGMENT_NSE_FNO, 2002, 1_700_000_200);
            });

            let w2_ring = Arc::clone(&ring);
            let w2 = thread::spawn(move || {
                w2_ring.push_drop(3, EXCHANGE_SEGMENT_BSE_EQ, 3003, 1_700_000_300);
            });

            let seen = ring.read_drops(None, 4);
            for entry in &seen {
                CONCURRENT_READS.fetch_add(1, Ordering::Relaxed);
                assert!(
                    is_valid_drop(entry),
                    "torn drop entry observed during concurrent multi-writer race: {entry:?}"
                );
            }

            w1.join().expect("w1 join");
            w2.join().expect("w2 join");

            assert_eq!(ring.slot_seq(0), Some(6));
            let final_entries = ring.read_drops(None, 4);
            assert_eq!(final_entries.len(), 1);
            let last = final_entries[0];
            assert!(
                is_valid_drop(&last) && last.security_id != 1001,
                "final drop entry must match writer 1 or writer 2 intact: {last:?}"
            );
        });

        assert!(
            EXECUTIONS.load(Ordering::Relaxed) > 1,
            "loom must explore multiple multi-writer interleavings"
        );
        assert!(
            CONCURRENT_READS.load(Ordering::Relaxed) > 0,
            "reader must observe at least one live snapshot under concurrency"
        );
    }

    /// Wave-33 Attacker 8 H5: crossing `u64::MAX - 1 -> u64::MAX -> 2 -> 4`
    /// under two colliding writers and a concurrent reader must NEVER wedge at
    /// an odd lock value, NEVER alias empty `0`, and NEVER tear.
    #[test]
    fn loom_cas_drop_ring_wraparound_never_wedges_or_tears() {
        static EXECUTIONS: AtomicUsize = AtomicUsize::new(0);

        let mut builder = Builder::new();
        builder.preemption_bound = Some(2);
        builder.check(|| {
            EXECUTIONS.fetch_add(1, Ordering::Relaxed);
            let ring = Arc::new(CasDropSeqlockRing::<1>::new());
            // Seed two versions below wraparound, then write W0 so the slot
            // sits at `u64::MAX - 1` with a genuine payload before spawning.
            ring.seed_wrap_state(0, u64::MAX - 3, u64::MAX - 2);
            ring.push_drop(1, EXCHANGE_SEGMENT_NSE_EQ, 1001, 1_700_000_100);
            assert_eq!(ring.slot_seq(0), Some(u64::MAX - 1));

            let w1_ring = Arc::clone(&ring);
            let w1 = thread::spawn(move || {
                w1_ring.push_drop(2, EXCHANGE_SEGMENT_NSE_FNO, 2002, 1_700_000_200);
            });

            let w2_ring = Arc::clone(&ring);
            let w2 = thread::spawn(move || {
                w2_ring.push_drop(3, EXCHANGE_SEGMENT_BSE_EQ, 3003, 1_700_000_300);
            });

            for entry in ring.read_drops(None, 4) {
                assert!(
                    is_valid_drop(&entry),
                    "torn drop entry across u64::MAX wraparound: {entry:?}"
                );
            }

            w1.join().expect("w1 join");
            w2.join().expect("w2 join");

            // First writer wraps `u64::MAX - 1 -> u64::MAX -> 2`, second
            // advances `2 -> 3 -> 4`.
            assert_eq!(ring.slot_seq(0), Some(4));
            let final_entries = ring.read_drops(None, 4);
            assert_eq!(final_entries.len(), 1);
            assert!(
                is_valid_drop(&final_entries[0]) && final_entries[0].security_id != 1001,
                "post-wraparound drop must stay readable and untorn: {:?}",
                final_entries[0]
            );
        });

        assert!(
            EXECUTIONS.load(Ordering::Relaxed) > 1,
            "loom must explore multiple wraparound interleavings"
        );
    }

    /// Wave-33 Attacker 8 H5: `CasRecentSeqlockRing` (14 atomics per slot,
    /// including all 4 packed `index_name` words) never tears under colliding
    /// writers or concurrent writer+reader races.
    #[test]
    fn loom_cas_recent_ring_colliding_writers_and_concurrent_reader_never_tear() {
        static COLLIDE_EXECS: AtomicUsize = AtomicUsize::new(0);
        static RACE_EXECS: AtomicUsize = AtomicUsize::new(0);

        // Sub-model A: two concurrent writers colliding on slot 0.
        let mut collide = Builder::new();
        collide.preemption_bound = Some(2);
        collide.check(|| {
            COLLIDE_EXECS.fetch_add(1, Ordering::Relaxed);
            let ring = Arc::new(CasRecentSeqlockRing::<1>::new());
            let (name1, len1) = make_name(b"BANKNIFTY_CAS_WRITER1");
            let (name2, len2) = make_name(b"FINNIFTY__CAS_WRITER2");

            let r1 = Arc::clone(&ring);
            let t1 = thread::spawn(move || {
                r1.push_snapshot(
                    2,
                    EXCHANGE_SEGMENT_IDX_I,
                    22_222,
                    222_200,
                    220_000,
                    2_100,
                    2_200,
                    200,
                    true,
                    1_700_020_002,
                    &name1,
                    len1,
                );
            });

            ring.push_snapshot(
                3,
                EXCHANGE_SEGMENT_NSE_FNO,
                33_333,
                333_300,
                330_000,
                3_100,
                3_200,
                -300,
                false,
                1_700_030_003,
                &name2,
                len2,
            );
            t1.join().expect("t1 join");

            assert_eq!(ring.slot_seq(0), Some(4));
            let entries = ring.read_snapshots(None, None, 4);
            assert_eq!(entries.len(), 1);
            assert!(
                is_valid_recent(&entries[0]),
                "colliding writers tore CasRecentSeqlockRing slot: {:?}",
                entries[0]
            );
        });

        // Sub-model B: concurrent writer overwriting an initialized slot while
        // a reader inspects all 12 payload fields + 4 index-name words.
        let mut race = Builder::new();
        race.preemption_bound = Some(2);
        race.check(|| {
            RACE_EXECS.fetch_add(1, Ordering::Relaxed);
            let ring = Arc::new(CasRecentSeqlockRing::<1>::new());
            let (name0, len0) = make_name(b"NIFTY_50_CAS_WRITER_0");
            let (name1, len1) = make_name(b"BANKNIFTY_CAS_WRITER1");

            ring.push_snapshot(
                1,
                EXCHANGE_SEGMENT_NSE_EQ,
                11_111,
                111_100,
                110_000,
                1_100,
                1_200,
                -100,
                false,
                1_700_010_001,
                &name0,
                len0,
            );

            let rw = Arc::clone(&ring);
            let writer = thread::spawn(move || {
                rw.push_snapshot(
                    2,
                    EXCHANGE_SEGMENT_IDX_I,
                    22_222,
                    222_200,
                    220_000,
                    2_100,
                    2_200,
                    200,
                    true,
                    1_700_020_002,
                    &name1,
                    len1,
                );
            });

            for entry in ring.read_snapshots(None, None, 4) {
                assert!(
                    is_valid_recent(&entry),
                    "torn CasRecentEntry observed during writer/reader race: {entry:?}"
                );
            }

            writer.join().expect("writer join");
            assert_eq!(ring.slot_seq(0), Some(4));
        });

        assert!(COLLIDE_EXECS.load(Ordering::Relaxed) > 1);
        assert!(RACE_EXECS.load(Ordering::Relaxed) > 1);
    }
}

#[cfg(not(feature = "loom"))]
mod std_concurrency_tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::thread;

    use tickvault_common::constants::{
        CAS_INDEX_NAME_LEN, EXCHANGE_SEGMENT_BSE_EQ, EXCHANGE_SEGMENT_IDX_I,
        EXCHANGE_SEGMENT_NSE_EQ, EXCHANGE_SEGMENT_NSE_FNO,
    };
    use tickvault_storage::cas_persistence::{CasDropSeqlockRing, CasRecentSeqlockRing};

    fn make_name(tag: &[u8]) -> ([u8; CAS_INDEX_NAME_LEN], u8) {
        let mut buf = [0u8; CAS_INDEX_NAME_LEN];
        let len = tag.len().min(CAS_INDEX_NAME_LEN);
        buf[..len].copy_from_slice(&tag[..len]);
        (buf, len as u8)
    }

    #[test]
    fn test_cas_ring_push_snapshot_read_snapshots_push_drop_read_drops_slot_seq_seed_wrap_state() {
        // Zero-capacity rings degrade cleanly without panicking.
        let empty_recent = CasRecentSeqlockRing::<0>::default();
        let (name0, len0) = make_name(b"ZERO_CAP_TEST_NAME_00");
        empty_recent.push_snapshot(
            1,
            EXCHANGE_SEGMENT_NSE_EQ,
            10,
            100,
            90,
            1,
            2,
            -1,
            false,
            1_700_000_000,
            &name0,
            len0,
        );
        assert!(empty_recent.read_snapshots(None, None, 4).is_empty());
        assert_eq!(empty_recent.slot_seq(0), None);

        let empty_drops = CasDropSeqlockRing::<0>::default();
        empty_drops.push_drop(1, EXCHANGE_SEGMENT_NSE_EQ, 10, 1_700_000_000);
        assert!(empty_drops.read_drops(None, 4).is_empty());
        assert_eq!(empty_drops.slot_seq(0), None);

        // Non-power-of-two capacity (`N = 3`) + filters + limit == 0.
        let recent = CasRecentSeqlockRing::<3>::new();
        assert_eq!(recent.slot_seq(0), Some(0));
        assert_eq!(recent.slot_seq(3), None);
        recent.seed_wrap_state(0, u64::MAX - 1, u64::MAX);
        assert_eq!(recent.slot_seq(0), Some(u64::MAX - 1));
        let (name1, len1) = make_name(b"WRAPAROUND_INDEX_NAME");
        recent.push_snapshot(
            1,
            EXCHANGE_SEGMENT_NSE_EQ,
            5001,
            500_100,
            500_000,
            50,
            60,
            -10,
            true,
            1_700_000_501,
            &name1,
            len1,
        );
        // `u64::MAX % 3 == 0` -> wrapped slot 0: `u64::MAX - 1 -> u64::MAX -> 2`.
        assert_eq!(recent.slot_seq(0), Some(2));
        assert!(recent.read_snapshots(None, None, 0).is_empty());
        let snaps = recent.read_snapshots(Some(5001), Some("stock_cas"), 4);
        assert_eq!(snaps.len(), 1);
        assert_eq!(snaps[0].index_name, "WRAPAROUND_INDEX_NAME");
        assert!(recent.read_snapshots(Some(9999), None, 4).is_empty());
        assert!(
            recent
                .read_snapshots(None, Some("index_cas_id"), 4)
                .is_empty()
        );

        // Drop ring wraparound across `u64::MAX - 1 -> u64::MAX -> 2 -> 4`.
        let drops = CasDropSeqlockRing::<1>::new();
        drops.seed_wrap_state(0, u64::MAX - 1, u64::MAX - 1);
        drops.push_drop(4, EXCHANGE_SEGMENT_BSE_EQ, 7007, 1_700_000_707);
        assert_eq!(drops.slot_seq(0), Some(2));
        drops.push_drop(2, EXCHANGE_SEGMENT_NSE_FNO, 8008, 1_700_000_808);
        assert_eq!(drops.slot_seq(0), Some(4));
        assert!(drops.read_drops(None, 0).is_empty());
        assert!(drops.read_drops(Some(7007), 4).is_empty());
        let got = drops.read_drops(Some(8008), 4);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].reason, "security_id_width");
        assert_eq!(got[0].segment, "NSE_FNO");
        assert_eq!(got[0].ts_utc_secs, 1_700_000_808);
    }

    #[test]
    fn test_cas_drop_ring_multithreaded_stress_never_tears() {
        const WRITERS: usize = 4;
        const ITERS_PER_WRITER: usize = 4_000;
        let ring = Arc::new(CasDropSeqlockRing::<2>::new());
        let done = Arc::new(AtomicBool::new(false));
        let samples = Arc::new(AtomicUsize::new(0));

        let mut reader_handles = Vec::new();
        for _ in 0..2 {
            let r = Arc::clone(&ring);
            let d = Arc::clone(&done);
            let s = Arc::clone(&samples);
            reader_handles.push(thread::spawn(move || {
                // One more pass after the writers are done, as below.
                let mut last_pass = false;
                while !last_pass {
                    last_pass = d.load(Ordering::Acquire);
                    for entry in r.read_drops(None, 2) {
                        s.fetch_add(1, Ordering::Relaxed);
                        let writer_id = entry.security_id / 1_000_000;
                        let step = entry.security_id % 1_000_000;
                        let expected_reason = match writer_id {
                            1 => "non_finite",
                            2 => "security_id_width",
                            3 => "non_positive_ts",
                            4 => "invalid_wire",
                            _ => "bad",
                        };
                        let expected_seg = match writer_id {
                            1 => "NSE_EQ",
                            2 => "NSE_FNO",
                            3 => "BSE_EQ",
                            4 => "IDX_I",
                            _ => "BAD",
                        };
                        let expected_ts =
                            1_700_000_000_i64 + (writer_id as i64) * 100_000 + (step as i64);
                        assert_eq!(entry.reason, expected_reason, "torn reason: {entry:?}");
                        assert_eq!(entry.segment, expected_seg, "torn segment: {entry:?}");
                        assert_eq!(entry.ts_utc_secs, expected_ts, "torn ts: {entry:?}");
                    }
                }
            }));
        }

        let mut writer_handles = Vec::new();
        for w in 1..=WRITERS {
            let r = Arc::clone(&ring);
            writer_handles.push(thread::spawn(move || {
                let reason = w as u8;
                let seg = match w {
                    1 => EXCHANGE_SEGMENT_NSE_EQ,
                    2 => EXCHANGE_SEGMENT_NSE_FNO,
                    3 => EXCHANGE_SEGMENT_BSE_EQ,
                    _ => EXCHANGE_SEGMENT_IDX_I,
                };
                for step in 0..ITERS_PER_WRITER {
                    let sid = (w as u64) * 1_000_000 + (step as u64);
                    let ts = 1_700_000_000_i64 + (w as i64) * 100_000 + (step as i64);
                    r.push_drop(reason, seg, sid, ts);
                }
            }));
        }

        for h in writer_handles {
            h.join().expect("writer thread");
        }
        done.store(true, Ordering::Release);
        for h in reader_handles {
            h.join().expect("reader thread");
        }

        assert!(samples.load(Ordering::Relaxed) > 0);
        for idx in 0..2 {
            let seq = ring.slot_seq(idx).expect("slot exists");
            assert!(seq > 0 && (seq & 1) == 0, "slot {idx} left odd/zero: {seq}");
        }
    }

    #[test]
    fn test_cas_recent_ring_multithreaded_stress_never_tears() {
        const WRITERS: usize = 3;
        const ITERS_PER_WRITER: usize = 3_000;
        let ring = Arc::new(CasRecentSeqlockRing::<2>::new());
        let done = Arc::new(AtomicBool::new(false));
        let samples = Arc::new(AtomicUsize::new(0));

        let mut reader_handles = Vec::new();
        for _ in 0..2 {
            let r = Arc::clone(&ring);
            let d = Arc::clone(&done);
            let s = Arc::clone(&samples);
            reader_handles.push(thread::spawn(move || {
                // One more pass after the writers are done: a reader scheduled
                // only then still checks the finished slots.
                let mut last_pass = false;
                while !last_pass {
                    last_pass = d.load(Ordering::Acquire);
                    for entry in r.read_snapshots(None, None, 2) {
                        s.fetch_add(1, Ordering::Relaxed);
                        let w = entry.security_id / 1_000_000;
                        let step = (entry.security_id % 1_000_000) as i64;
                        let (exp_kind, exp_seg, exp_mo, exp_name) = match w {
                            1 => ("stock_cas", "NSE_EQ", false, "WRITER_ONE_FULL_21_CH"),
                            2 => ("index_cas_id", "IDX_I", true, "WRITER_TWO_FULL_21_CH"),
                            3 => ("index_cas_name", "NSE_FNO", false, "WRITER_THREE_21_CHARS"),
                            _ => ("bad", "BAD", false, "BAD"),
                        };
                        assert_eq!(entry.kind, exp_kind, "torn kind: {entry:?}");
                        assert_eq!(entry.segment, exp_seg, "torn segment: {entry:?}");
                        assert_eq!(entry.has_market_orders, exp_mo, "torn mo: {entry:?}");
                        assert_eq!(entry.index_name, exp_name, "torn index_name: {entry:?}");
                        assert_eq!(entry.price_paise, (w as i64) * 100_000 + step);
                        assert_eq!(entry.reference_price_paise, (w as i64) * 200_000 + step);
                        assert_eq!(entry.buy_qty_at_iep, (w as i64) * 300_000 + step);
                        assert_eq!(entry.sell_qty_at_iep, (w as i64) * 400_000 + step);
                        assert_eq!(entry.imbalance_qty, -((w as i64) * 50_000 + step));
                        assert_eq!(
                            entry.ts_utc_secs,
                            1_700_000_000 + (w as i64) * 10_000 + step
                        );
                    }
                }
            }));
        }

        let mut writer_handles = Vec::new();
        for w in 1..=WRITERS {
            let r = Arc::clone(&ring);
            writer_handles.push(thread::spawn(move || {
                let (kind, seg, mo, tag): (u8, u8, bool, &[u8]) = match w {
                    1 => (1, EXCHANGE_SEGMENT_NSE_EQ, false, b"WRITER_ONE_FULL_21_CH"),
                    2 => (2, EXCHANGE_SEGMENT_IDX_I, true, b"WRITER_TWO_FULL_21_CH"),
                    _ => (3, EXCHANGE_SEGMENT_NSE_FNO, false, b"WRITER_THREE_21_CHARS"),
                };
                let (name, len) = make_name(tag);
                for step in 0..ITERS_PER_WRITER {
                    let sid = (w as u64) * 1_000_000 + (step as u64);
                    let s = step as i64;
                    let wi = w as i64;
                    r.push_snapshot(
                        kind,
                        seg,
                        sid,
                        wi * 100_000 + s,
                        wi * 200_000 + s,
                        wi * 300_000 + s,
                        wi * 400_000 + s,
                        -(wi * 50_000 + s),
                        mo,
                        1_700_000_000 + wi * 10_000 + s,
                        &name,
                        len,
                    );
                }
            }));
        }

        for h in writer_handles {
            h.join().expect("writer thread");
        }
        done.store(true, Ordering::Release);
        for h in reader_handles {
            h.join().expect("reader thread");
        }

        assert!(samples.load(Ordering::Relaxed) > 0);
        for idx in 0..2 {
            let seq = ring.slot_seq(idx).expect("slot exists");
            assert!(seq > 0 && (seq & 1) == 0, "slot {idx} left odd/zero: {seq}");
        }
    }
}
