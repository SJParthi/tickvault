//! Loom model of the REAL `DeferredDepth` lock-free table (`wal_deferred_depth.rs`).
//!
//! Under `--features loom`, `DeferredDepth` uses `loom::sync::atomic::*` and a
//! compact 2-slot table (`DEFERRED_BUCKETS = 2`), so Loom exhaustively explores
//! concurrent `note_shed`, `clear`, and `clear_overflow_through` interleavings.
//!
//! Run with:
//!   cargo test -p tickvault-storage --features loom --test loom_wal_deferred_depth

#[cfg(feature = "loom")]
mod loom_tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use loom::sync::Arc;
    use loom::thread;
    use tickvault_storage::wal_deferred_depth::{
        DEFERRED_BUCKET_SHIFT, DeferredDepth, SHED_DEPTH_ALL, ShedDepth,
    };

    const fn seq_of_bucket(bucket_id: u64) -> u64 {
        bucket_id << DEFERRED_BUCKET_SHIFT
    }

    const fn bucket_top(bucket_id: u64) -> u64 {
        ((bucket_id + 1) << DEFERRED_BUCKET_SHIFT) - 1
    }

    /// Concurrent `note_shed(Dedicated)` and `clear(Inline)` on the SAME bucket
    /// must NEVER lose the `Dedicated` mark in any interleaving — either the
    /// slot still holds `Dedicated` or the table failed closed into overflow
    /// covering the bucket.
    #[test]
    fn loom_note_shed_racing_clear_never_drops_a_mark() {
        static EXECUTIONS: AtomicUsize = AtomicUsize::new(0);
        static KEPT_IN_SLOT: AtomicUsize = AtomicUsize::new(0);

        loom::model(|| {
            EXECUTIONS.fetch_add(1, Ordering::Relaxed);
            let table = Arc::new(DeferredDepth::new_for_tests());
            table.note_shed(seq_of_bucket(1), ShedDepth::Inline);

            let t_clear = Arc::clone(&table);
            let clear_handle = thread::spawn(move || {
                t_clear.clear(1, ShedDepth::Inline as u8);
            });

            table.note_shed(seq_of_bucket(1), ShedDepth::Dedicated);
            clear_handle.join().expect("clear thread");

            let snap = table.snapshot();
            let kinds = snap.kinds_in_range(seq_of_bucket(1), Some(seq_of_bucket(1)));
            assert!(
                kinds & (ShedDepth::Dedicated as u8) != 0,
                "Dedicated depth mark lost under concurrent clear(Inline): snap={snap:?}"
            );
            if !snap.overflowed {
                KEPT_IN_SLOT.fetch_add(1, Ordering::Relaxed);
            }
        });

        assert!(
            EXECUTIONS.load(Ordering::Relaxed) > 1,
            "loom must explore multiple interleavings"
        );
        assert!(
            KEPT_IN_SLOT.load(Ordering::Relaxed) > 0,
            "at least one interleaving should keep the mark directly in the slot"
        );
    }

    /// Concurrent `clear_overflow_through(bucket_top(3))` racing a higher
    /// collision (`note_shed` on bucket 5 colliding with bucket 1 in slot 1)
    /// must NEVER clear `overflowed` while the higher overflow at bucket 5
    /// remains uncovered (Dekker SeqCst fence verification).
    #[test]
    fn loom_clear_overflow_through_racing_higher_overflow_never_drops_protection() {
        static EXECUTIONS: AtomicUsize = AtomicUsize::new(0);

        loom::model(|| {
            EXECUTIONS.fetch_add(1, Ordering::Relaxed);
            let table = Arc::new(DeferredDepth::new_for_tests());
            // With DEFERRED_BUCKETS == 2, buckets 1, 3, 5 all hash to slot 1.
            table.note_shed(seq_of_bucket(1), ShedDepth::Inline);
            // Collide bucket 3 against slot 1 -> overflow_high_seq = bucket_top(3).
            table.note_shed(seq_of_bucket(3), ShedDepth::Inline);

            let t_clear = Arc::clone(&table);
            let clear_handle = thread::spawn(move || {
                t_clear.clear_overflow_through(bucket_top(3));
            });

            // Higher collision on slot 1 -> overflow_high_seq = bucket_top(5).
            table.note_shed(seq_of_bucket(5), ShedDepth::Dedicated);
            clear_handle.join().expect("clear_overflow thread");

            let snap = table.snapshot();
            assert!(
                snap.overflowed,
                "higher overflow at bucket 5 must stay armed across clear_overflow_through(3): {snap:?}"
            );
            assert!(
                snap.overflow_high_seq >= bucket_top(5),
                "overflow_high_seq must cover bucket 5: {snap:?}"
            );
            assert_eq!(
                snap.kinds_in_range(seq_of_bucket(5), Some(seq_of_bucket(5))),
                SHED_DEPTH_ALL
            );
        });

        assert!(
            EXECUTIONS.load(Ordering::Relaxed) > 1,
            "loom must explore multiple Dekker interleavings"
        );
    }

    /// Wave-33 Attacker 2 H1: concurrent `clear_overflow_through_gen(covered_seq,
    /// expected_gen)` racing a new `note_overflow` on an OLDER bucket whose
    /// `bucket_top <= covered_seq` MUST NEVER lose overflow protection in any
    /// interleaving.
    #[test]
    fn loom_clear_overflow_through_gen_racing_older_bucket_overflow_never_drops_protection() {
        static EXECUTIONS: AtomicUsize = AtomicUsize::new(0);
        static CLEARED_BEFORE_OVERFLOW: AtomicUsize = AtomicUsize::new(0);
        static REARMED_OR_REJECTED: AtomicUsize = AtomicUsize::new(0);

        loom::model(|| {
            EXECUTIONS.fetch_add(1, Ordering::Relaxed);
            let table = Arc::new(DeferredDepth::new_for_tests());
            // With DEFERRED_BUCKETS == 2:
            // - slot 0 holds bucket 2
            // - slot 1 holds bucket 1, and bucket 5 collides -> overflow_high_seq = bucket_top(5)
            table.note_shed(seq_of_bucket(2), ShedDepth::Inline);
            table.note_shed(seq_of_bucket(1), ShedDepth::Inline);
            table.note_shed(seq_of_bucket(5), ShedDepth::Inline);
            let expected_gen = table.overflow_gen();
            assert!(expected_gen > 0);

            let t_clear = Arc::clone(&table);
            let clear_handle = thread::spawn(move || {
                t_clear.clear_overflow_through_gen(bucket_top(5), expected_gen)
            });

            // Older bucket 4 collides on slot 0 (occupied by bucket 2), calling
            // note_overflow(4) where bucket_top(4) < bucket_top(5) == covered_seq!
            table.note_shed(seq_of_bucket(4), ShedDepth::Dedicated);
            let cleared = clear_handle.join().expect("clear_overflow_gen thread");

            let snap = table.snapshot();
            assert!(
                snap.overflowed,
                "older-bucket overflow at bucket 4 must stay armed across clear_overflow_through_gen(5): {snap:?}"
            );
            assert!(
                table.overflow_gen() > expected_gen,
                "overflow_gen must advance on older-bucket overflow"
            );
            assert_eq!(
                snap.kinds_in_range(seq_of_bucket(4), Some(seq_of_bucket(4))),
                SHED_DEPTH_ALL
            );
            if cleared {
                CLEARED_BEFORE_OVERFLOW.fetch_add(1, Ordering::Relaxed);
            } else {
                REARMED_OR_REJECTED.fetch_add(1, Ordering::Relaxed);
            }
        });

        assert!(
            EXECUTIONS.load(Ordering::Relaxed) > 1,
            "loom must explore multiple generation-checked interleavings"
        );
        assert!(
            REARMED_OR_REJECTED.load(Ordering::Relaxed) > 0,
            "at least one schedule must reject or re-arm via overflow_gen"
        );
        assert!(
            CLEARED_BEFORE_OVERFLOW.load(Ordering::Relaxed) > 0,
            "at least one schedule must clear before the concurrent overflow re-arms"
        );
    }
}

#[cfg(not(feature = "loom"))]
mod std_concurrency_tests {
    use std::sync::Arc;
    use std::thread;

    use tickvault_storage::wal_deferred_depth::{
        DEFERRED_BUCKET_SHIFT, DEFERRED_BUCKETS, DeferredDepth, ShedDepth,
    };

    const fn seq_of_bucket(bucket_id: u64) -> u64 {
        bucket_id << DEFERRED_BUCKET_SHIFT
    }

    const fn bucket_top(bucket_id: u64) -> u64 {
        ((bucket_id + 1) << DEFERRED_BUCKET_SHIFT) - 1
    }

    #[test]
    fn std_concurrent_shed_clear_and_overflow_never_lose_marks() {
        let table = Arc::new(DeferredDepth::new_for_tests());
        let b1 = 1u64;
        let b2 = 1 + DEFERRED_BUCKETS as u64;
        let b3 = 1 + 2 * DEFERRED_BUCKETS as u64;
        table.note_shed(seq_of_bucket(b1), ShedDepth::Inline);
        table.note_shed(seq_of_bucket(b2), ShedDepth::Inline);

        let t = Arc::clone(&table);
        let h = thread::spawn(move || {
            t.clear_overflow_through(bucket_top(b2));
        });
        table.note_shed(seq_of_bucket(b3), ShedDepth::Dedicated);
        h.join().expect("join");

        let snap = table.snapshot();
        assert!(snap.range_is_deferred(seq_of_bucket(b3), Some(seq_of_bucket(b3))));
    }

    #[test]
    fn std_clear_overflow_through_gen_protects_older_bucket_overflow() {
        let table = Arc::new(DeferredDepth::new_for_tests());
        let b_slot0 = 2u64;
        let b_slot1 = 1u64;
        let b_older_collide = b_slot0 + DEFERRED_BUCKETS as u64;
        let b_higher_collide = b_slot1 + 2 * DEFERRED_BUCKETS as u64;
        table.note_shed(seq_of_bucket(b_slot0), ShedDepth::Inline);
        table.note_shed(seq_of_bucket(b_slot1), ShedDepth::Inline);
        table.note_shed(seq_of_bucket(b_higher_collide), ShedDepth::Inline);
        let expected_gen = table.overflow_gen();

        let t = Arc::clone(&table);
        let h = thread::spawn(move || {
            t.clear_overflow_through_gen(bucket_top(b_higher_collide), expected_gen)
        });
        table.note_shed(seq_of_bucket(b_older_collide), ShedDepth::Dedicated);
        let _cleared = h.join().expect("join");

        let snap = table.snapshot();
        assert!(snap.overflowed);
        assert!(table.overflow_gen() > expected_gen);
        assert!(snap.range_is_deferred(
            seq_of_bucket(b_older_collide),
            Some(seq_of_bucket(b_older_collide))
        ));
    }
}
