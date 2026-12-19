//! Loom model of the REAL `AppliedWatermark` concurrency protocols
//! (`wal_applied_watermark.rs`).
//!
//! Under `--features loom`, `AppliedWatermark` uses `loom::sync::*` atomics and
//! mutexes with a compact 2-bucket table (`UNAPPLIED_BUCKETS = 2`), so Loom
//! exhaustively verifies:
//! 1. `reset_unapplied_below` CAS + SeqCst Dekker overflow-clearing racing a
//!    concurrent higher `note_unapplied` collision never wipes the newer mark.
//! 2. `note_ticks_acked` racing `note_questdb_probe(false)` under `ack_gate`
//!    never drops an ack between the healthy watermark and the suspicion range.
//!
//! Run with:
//!   cargo test -p tickvault-storage --features loom --test loom_wal_applied_watermark

#[cfg(feature = "loom")]
mod loom_tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use loom::sync::Arc;
    use loom::thread;
    use tickvault_storage::wal_applied_watermark::{
        AppliedWatermark, REPLAY_REORDER_SLACK_SEQ, UNAPPLIED_BUCKET_SHIFT,
    };

    const fn seq_of_bucket(bucket_id: u64) -> u64 {
        bucket_id << UNAPPLIED_BUCKET_SHIFT
    }

    const fn bucket_top(bucket_id: u64) -> u64 {
        ((bucket_id + 1) << UNAPPLIED_BUCKET_SHIFT) - 1
    }

    /// Proves the Wave-11 CRIT-04 CAS + SeqCst Dekker fix in
    /// `reset_unapplied_below`: a concurrent `note_unapplied` on bucket 5
    /// (above the reset ceiling `bucket_top(3) + 1`) is NEVER silently lost
    /// whether it claims slot 1 after the clear or collides and raises
    /// `overflow_high_seq`.
    #[test]
    fn loom_reset_unapplied_below_racing_higher_unapplied_never_drops_mark() {
        static EXECUTIONS: AtomicUsize = AtomicUsize::new(0);
        static CLAIMED_SLOT: AtomicUsize = AtomicUsize::new(0);
        static OVERFLOWED: AtomicUsize = AtomicUsize::new(0);

        loom::model(|| {
            EXECUTIONS.fetch_add(1, Ordering::Relaxed);
            let wm = Arc::new(AppliedWatermark::new());
            // With UNAPPLIED_BUCKETS == 2, buckets 1, 3, 5 all map to slot 1.
            wm.note_unapplied(seq_of_bucket(1));
            wm.note_unapplied(seq_of_bucket(3));

            let t_reset = Arc::clone(&wm);
            let reset_handle = thread::spawn(move || {
                t_reset.reset_unapplied_below(bucket_top(3) + 1);
            });
            let t_note = Arc::clone(&wm);
            let note_handle = thread::spawn(move || {
                t_note.note_unapplied(seq_of_bucket(5));
            });

            reset_handle.join().expect("reset thread");
            note_handle.join().expect("note thread");

            let snap = wm.snapshot();
            assert!(
                snap.range_has_unapplied(seq_of_bucket(5), seq_of_bucket(5)),
                "bucket 5 mark vanished across concurrent reset_unapplied_below(3): snap={snap:?}"
            );
            if snap.overflowed {
                OVERFLOWED.fetch_add(1, Ordering::Relaxed);
            } else {
                CLAIMED_SLOT.fetch_add(1, Ordering::Relaxed);
            }
        });

        assert!(
            EXECUTIONS.load(Ordering::Relaxed) > 1,
            "loom must explore multiple reset/note_unapplied interleavings"
        );
        assert!(
            CLAIMED_SLOT.load(Ordering::Relaxed) > 0,
            "expected at least one schedule where bucket 5 claimed the cleared slot"
        );
        assert!(
            OVERFLOWED.load(Ordering::Relaxed) > 0,
            "expected at least one schedule where bucket 5 collided into overflow"
        );
    }

    /// Proves `ack_gate` serialization between `note_ticks_acked` and
    /// `note_questdb_probe(false)` (suspicion entry): the ack MUST either land
    /// BEFORE entry (captured in the entry unapplied range) or land AFTER entry
    /// (parked in `suspect_max_ticks` and captured in the exit unapplied range
    /// without advancing `hwm_ticks`).
    #[test]
    fn loom_ack_racing_suspicion_entry_is_always_covered_by_unapplied_range() {
        static ACK_BEFORE_ENTRY: AtomicUsize = AtomicUsize::new(0);
        static ACK_AFTER_ENTRY: AtomicUsize = AtomicUsize::new(0);

        loom::model(|| {
            let wm = Arc::new(AppliedWatermark::new());
            let base = 10 * REPLAY_REORDER_SLACK_SEQ;
            let racing_seq = 20 * REPLAY_REORDER_SLACK_SEQ;
            wm.note_ticks_acked(base);
            wm.note_questdb_probe(true);

            let t_probe = Arc::clone(&wm);
            let probe_handle = thread::spawn(move || {
                t_probe.note_questdb_probe(false);
            });

            wm.note_ticks_acked(racing_seq);
            probe_handle.join().expect("probe thread");

            let mid_snap = wm.snapshot();
            if mid_snap.hwm_ticks >= racing_seq {
                ACK_BEFORE_ENTRY.fetch_add(1, Ordering::Relaxed);
                assert!(
                    mid_snap.range_has_unapplied(racing_seq, racing_seq),
                    "ack that raised hwm_ticks before suspicion entry must sit inside entry range: {mid_snap:?}"
                );
            } else {
                ACK_AFTER_ENTRY.fetch_add(1, Ordering::Relaxed);
                assert_eq!(mid_snap.hwm_ticks, base);
                // Exiting suspicion must cover the parked ack in its exit range.
                wm.note_questdb_probe(true);
                let exit_snap = wm.snapshot();
                assert!(
                    exit_snap.range_has_unapplied(racing_seq, racing_seq),
                    "ack parked during suspicion must sit inside exit range: {exit_snap:?}"
                );
            }
        });

        assert!(
            ACK_BEFORE_ENTRY.load(Ordering::Relaxed) > 0,
            "loom must explore ack-before-suspicion-entry"
        );
        assert!(
            ACK_AFTER_ENTRY.load(Ordering::Relaxed) > 0,
            "loom must explore ack-after-suspicion-entry"
        );
    }

    /// Wave-32 F01: proves that exiting suspicion via `note_questdb_probe(true)`
    /// NEVER opens a visibility window where `is_sink_suspect() == false` or
    /// `clean_probe_count()` incremented while the exit range covering parked
    /// acks is missing from `snapshot()`.
    #[test]
    fn loom_suspicion_exit_installs_ranges_before_clearing_suspect_and_bumping_clean_probes() {
        static EXECUTIONS: AtomicUsize = AtomicUsize::new(0);
        static SAW_PRE_EXIT: AtomicUsize = AtomicUsize::new(0);
        static SAW_POST_EXIT: AtomicUsize = AtomicUsize::new(0);

        loom::model(|| {
            EXECUTIONS.fetch_add(1, Ordering::Relaxed);
            let wm = Arc::new(AppliedWatermark::new());
            let base = 10 * REPLAY_REORDER_SLACK_SEQ;
            let parked_seq = 20 * REPLAY_REORDER_SLACK_SEQ;
            wm.note_ticks_acked(base);
            wm.note_questdb_probe(true);
            wm.note_questdb_probe(false);
            wm.note_ticks_acked(parked_seq);
            let clean_before = wm.clean_probe_count();

            let t_exit = Arc::clone(&wm);
            let exit_handle = thread::spawn(move || {
                t_exit.note_questdb_probe(true);
            });

            let t_reader = Arc::clone(&wm);
            let reader_handle = thread::spawn(move || {
                let suspect = t_reader.is_sink_suspect();
                let clean_now = t_reader.clean_probe_count();
                let snap = t_reader.snapshot();
                if !suspect || clean_now > clean_before {
                    SAW_POST_EXIT.fetch_add(1, Ordering::Relaxed);
                    assert!(
                        snap.range_has_unapplied(parked_seq, parked_seq),
                        "Wave-32 F01 violation: observed post-exit state (suspect={suspect}, clean={clean_now}>{clean_before}) without parked exit range: {snap:?}"
                    );
                } else {
                    SAW_PRE_EXIT.fetch_add(1, Ordering::Relaxed);
                }
            });

            exit_handle.join().expect("exit thread");
            reader_handle.join().expect("reader thread");

            let final_snap = wm.snapshot();
            assert!(
                final_snap.range_has_unapplied(parked_seq, parked_seq),
                "parked ack must remain covered after exit: {final_snap:?}"
            );
        });

        assert!(
            EXECUTIONS.load(Ordering::Relaxed) > 1,
            "loom must explore multiple suspicion-exit interleavings"
        );
        assert!(
            SAW_PRE_EXIT.load(Ordering::Relaxed) > 0,
            "loom must observe pre-exit state on the reader thread"
        );
        assert!(
            SAW_POST_EXIT.load(Ordering::Relaxed) > 0,
            "loom must observe post-exit state on the reader thread"
        );
    }

    /// Wave-32 F01: proves that a concurrent `note_ticks_acked` racing
    /// `note_questdb_probe(true)` (suspicion exit under `ack_gate -> ranges`)
    /// never deadlocks and ALWAYS preserves coverage of both parked and racing acks.
    #[test]
    fn loom_suspicion_exit_racing_ack_never_deadlocks_or_loses_coverage() {
        static ACK_BEFORE_EXIT: AtomicUsize = AtomicUsize::new(0);
        static ACK_AFTER_EXIT: AtomicUsize = AtomicUsize::new(0);

        loom::model(|| {
            let wm = Arc::new(AppliedWatermark::new());
            let base = 10 * REPLAY_REORDER_SLACK_SEQ;
            let parked_seq = 20 * REPLAY_REORDER_SLACK_SEQ;
            let post_seq = 30 * REPLAY_REORDER_SLACK_SEQ;
            wm.note_ticks_acked(base);
            wm.note_questdb_probe(true);
            wm.note_questdb_probe(false);
            wm.note_ticks_acked(parked_seq);

            let t_exit = Arc::clone(&wm);
            let exit_handle = thread::spawn(move || {
                t_exit.note_questdb_probe(true);
            });

            let t_ack = Arc::clone(&wm);
            let ack_handle = thread::spawn(move || {
                t_ack.note_ticks_acked(post_seq);
            });

            exit_handle.join().expect("exit thread");
            ack_handle.join().expect("ack thread");

            let final_snap = wm.snapshot();
            assert!(
                final_snap.range_has_unapplied(parked_seq, parked_seq),
                "parked ack must stay covered after exit + racing ack: {final_snap:?}"
            );
            if final_snap.hwm_ticks >= post_seq {
                ACK_AFTER_EXIT.fetch_add(1, Ordering::Relaxed);
            } else {
                ACK_BEFORE_EXIT.fetch_add(1, Ordering::Relaxed);
                assert_eq!(final_snap.hwm_ticks, base);
                assert!(
                    final_snap.range_has_unapplied(post_seq, post_seq),
                    "ack that parked before exit must be covered by the exit range: {final_snap:?}"
                );
            }
        });

        assert!(
            ACK_BEFORE_EXIT.load(Ordering::Relaxed) > 0,
            "loom must explore ack-before-exit"
        );
        assert!(
            ACK_AFTER_EXIT.load(Ordering::Relaxed) > 0,
            "loom must explore ack-after-exit"
        );
    }
}

#[cfg(not(feature = "loom"))]
mod std_concurrency_tests {
    use std::sync::Arc;
    use std::thread;

    use tickvault_storage::wal_applied_watermark::{
        AppliedWatermark, UNAPPLIED_BUCKET_SHIFT, UNAPPLIED_BUCKETS,
    };

    const fn seq_of_bucket(bucket_id: u64) -> u64 {
        bucket_id << UNAPPLIED_BUCKET_SHIFT
    }

    const fn bucket_top(bucket_id: u64) -> u64 {
        ((bucket_id + 1) << UNAPPLIED_BUCKET_SHIFT) - 1
    }

    #[test]
    fn std_concurrent_reset_and_unapplied_never_drops_higher_mark() {
        let wm = Arc::new(AppliedWatermark::new());
        let b1 = 1u64;
        let b2 = 1 + UNAPPLIED_BUCKETS as u64;
        let b3 = 1 + 2 * UNAPPLIED_BUCKETS as u64;
        wm.note_unapplied(seq_of_bucket(b1));
        wm.note_unapplied(seq_of_bucket(b2));

        let t = Arc::clone(&wm);
        let h = thread::spawn(move || {
            t.reset_unapplied_below(bucket_top(b2) + 1);
        });
        wm.note_unapplied(seq_of_bucket(b3));
        h.join().expect("join");

        assert!(
            wm.snapshot()
                .range_has_unapplied(seq_of_bucket(b3), seq_of_bucket(b3))
        );
    }
}
