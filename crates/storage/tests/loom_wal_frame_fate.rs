//! Loom model of the REAL `FrameFate` lock-free CAS table (`wal_frame_fate.rs`).
//!
//! Under `--features loom`, `FrameFate` uses `loom::sync::atomic::AtomicU64`
//! (and `loom::lazy_static!` for `LOST_HIGH_SEQ` / `FLUSHED_HIGH_SEQ`), so Loom
//! exhaustively verifies:
//! 1. `note_shed(Ring)` racing `note_lost` counts the loss EXACTLY ONCE.
//! 2. `allow_drain_shed` racing `note_lost` never silently loses depth rows.
//! 3. `count_unflushed_sheds` racing a detached writer's `note_lost` never
//!    double-counts or drops an unflushed shed.
//!
//! Run with:
//!   cargo test -p tickvault-storage --features loom --test loom_wal_frame_fate

#[cfg(feature = "loom")]
mod loom_tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use loom::sync::Arc;
    use loom::thread;
    use tickvault_storage::wal_frame_fate::{
        FRAME_FATE_SLOTS, FrameFate, LostFate, ShedKind, ShedMark,
    };
    use tickvault_storage::ws_frame_spill::{PACKET_INDEX_BITS, WsType};

    const fn seq(base: u64) -> u64 {
        base << PACKET_INDEX_BITS
    }

    #[test]
    fn loom_ring_shed_racing_note_lost_counts_loss_exactly_once() {
        static SHED_SAW_LOST: AtomicUsize = AtomicUsize::new(0);
        static LOST_SAW_SHED: AtomicUsize = AtomicUsize::new(0);

        loom::model(|| {
            let fate = Arc::new(FrameFate::<FRAME_FATE_SLOTS>::new());
            let f_writer = Arc::clone(&fate);
            let writer = thread::spawn(move || f_writer.note_lost(seq(1), WsType::LiveFeed));

            let shed = fate.note_shed(seq(1), ShedKind::Ring, WsType::LiveFeed);
            let lost = writer.join().expect("writer thread");

            let shed_counted = shed == ShedMark::AlreadyLost;
            let lost_counted = lost == LostFate::WasShed(ShedKind::Ring);
            assert!(
                shed_counted ^ lost_counted,
                "ring shed + WAL loss must be counted by EXACTLY ONE side: shed={shed:?} lost={lost:?}"
            );
            if shed_counted {
                SHED_SAW_LOST.fetch_add(1, Ordering::Relaxed);
            } else {
                LOST_SAW_SHED.fetch_add(1, Ordering::Relaxed);
            }
        });

        assert!(
            SHED_SAW_LOST.load(Ordering::Relaxed) > 0,
            "loom must explore note_lost winning before note_shed"
        );
        assert!(
            LOST_SAW_SHED.load(Ordering::Relaxed) > 0,
            "loom must explore note_shed winning before note_lost"
        );
    }

    #[test]
    fn loom_allow_drain_shed_racing_note_lost_never_silently_drops_depth() {
        static REFUSED_DRAIN_SHED: AtomicUsize = AtomicUsize::new(0);
        static WRITER_ATTRIBUTED_LOSS: AtomicUsize = AtomicUsize::new(0);

        loom::model(|| {
            let fate = Arc::new(FrameFate::<FRAME_FATE_SLOTS>::new());
            let f_writer = Arc::clone(&fate);
            let writer = thread::spawn(move || f_writer.note_lost(seq(2), WsType::LiveFeed));

            let allowed = fate.allow_drain_shed(seq(2), WsType::LiveFeed);
            let lost = writer.join().expect("writer thread");

            if !allowed {
                // Drain refused to shed and wrote the depth rows inline -> zero silent loss.
                REFUSED_DRAIN_SHED.fetch_add(1, Ordering::Relaxed);
                assert_eq!(lost, LostFate::NotShed);
            } else {
                // Drain shed on the strength of the WAL -> writer MUST attribute the loss.
                WRITER_ATTRIBUTED_LOSS.fetch_add(1, Ordering::Relaxed);
                assert_eq!(lost, LostFate::WasShed(ShedKind::DrainDepth));
            }
        });

        assert!(
            REFUSED_DRAIN_SHED.load(Ordering::Relaxed) > 0,
            "loom must explore note_lost blocking drain shed"
        );
        assert!(
            WRITER_ATTRIBUTED_LOSS.load(Ordering::Relaxed) > 0,
            "loom must explore drain shed followed by note_lost attribution"
        );
    }

    #[test]
    fn loom_count_unflushed_sheds_racing_detached_note_lost_never_double_counts() {
        static SHUTDOWN_CLAIMED: AtomicUsize = AtomicUsize::new(0);
        static WRITER_CLAIMED: AtomicUsize = AtomicUsize::new(0);

        loom::model(|| {
            let fate = Arc::new(FrameFate::<FRAME_FATE_SLOTS>::new());
            assert_eq!(
                fate.note_shed(seq(3), ShedKind::Ring, WsType::LiveFeed),
                ShedMark::Marked
            );

            let f_writer = Arc::clone(&fate);
            let writer = thread::spawn(move || f_writer.note_lost(seq(3), WsType::LiveFeed));

            let (ring_claimed, drain_claimed) =
                fate.count_unflushed_sheds(seq(1), WsType::LiveFeed);
            let lost = writer.join().expect("writer thread");

            assert_eq!(drain_claimed, 0);
            let shutdown_won = ring_claimed == 1;
            let writer_won = lost == LostFate::WasShed(ShedKind::Ring);
            assert!(
                shutdown_won ^ writer_won,
                "unflushed shed must be claimed by EXACTLY ONE side: ring_claimed={ring_claimed} lost={lost:?}"
            );
            if shutdown_won {
                SHUTDOWN_CLAIMED.fetch_add(1, Ordering::Relaxed);
            } else {
                WRITER_CLAIMED.fetch_add(1, Ordering::Relaxed);
            }
        });

        assert!(
            SHUTDOWN_CLAIMED.load(Ordering::Relaxed) > 0,
            "loom must explore shutdown claiming before detached writer"
        );
        assert!(
            WRITER_CLAIMED.load(Ordering::Relaxed) > 0,
            "loom must explore detached writer claiming before shutdown"
        );
    }
}

#[cfg(not(feature = "loom"))]
mod std_concurrency_tests {
    use std::sync::Arc;
    use std::thread;

    use tickvault_storage::wal_frame_fate::{FrameFate, LostFate, ShedKind, ShedMark};
    use tickvault_storage::ws_frame_spill::{PACKET_INDEX_BITS, WsType};

    const fn seq(base: u64) -> u64 {
        base << PACKET_INDEX_BITS
    }

    #[test]
    fn std_ring_shed_racing_note_lost_counts_exactly_once() {
        let fate = Arc::new(FrameFate::<16>::new());
        let f = Arc::clone(&fate);
        let h = thread::spawn(move || f.note_lost(seq(1), WsType::LiveFeed));
        let shed = fate.note_shed(seq(1), ShedKind::Ring, WsType::LiveFeed);
        let lost = h.join().expect("join");
        assert!((shed == ShedMark::AlreadyLost) ^ (lost == LostFate::WasShed(ShedKind::Ring)));
    }
}
