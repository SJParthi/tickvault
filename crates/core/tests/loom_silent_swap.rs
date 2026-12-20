//! Loom DPOR model of the REAL [`SilentSwapRegister`] (Wave-33).
//!
//! Under the crate's `loom` feature, `SilentSwapRegister` uses `crate::sync`
//! (`loom::sync::atomic::{AtomicI64, AtomicU64}`), so Loom explores every
//! interleaving of the connection task (`store` / `holds` / `take_elapsed`)
//! and the socket read task (`note_packet`).
//!
//! What this proves across every explored schedule:
//! - **No ABA / stale `armed_at_nanos`**: re-arming the exact same contract
//!   with a newer timestamp bumps the 62-bit generation so an in-flight
//!   reader from generation N can never clear generation N+1 or mix
//!   generation N's `armed_at_nanos` into generation N+1.
//! - **No false-held on `PHASE_CLEARING`**: `holds()` never returns `true`
//!   for a clearing slot, for a mismatched contract, or for word 0, and a
//!   `poll_in` sequence (`!holds` -> `take_elapsed`) never drops the read
//!   task's latency sample.
//! - **Single winner**: two concurrent `note_packet` calls on the same armed
//!   slot produce at most one clearing winner.
//!
//! Run with:
//!   cargo test -p tickvault-core --features loom --test loom_silent_swap

#[cfg(feature = "loom")]
mod loom_tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use loom::sync::Arc;
    use loom::thread;
    use tickvault_core::websocket::silent_swap::{SilentSwapRegister, pack};

    const SLOT: u8 = 2;
    const CONTRACT_ID: u64 = 42_001;
    const OTHER_CONTRACT_ID: u64 = 99_002;
    const FNO_SEG: u8 = 2;

    fn run_bounded_model(f: impl Fn() + Sync + Send + 'static) {
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(2);
        builder.check(f);
    }

    #[test]
    fn aba_rearm_same_contract_never_uses_stale_armed_at_nanos() {
        static SAW_GEN1_CLEAR: AtomicUsize = AtomicUsize::new(0);
        static SAW_GEN2_CLEAR: AtomicUsize = AtomicUsize::new(0);
        static SAW_ABA_REJECT: AtomicUsize = AtomicUsize::new(0);

        let word = pack(CONTRACT_ID, FNO_SEG).expect("packable contract");

        run_bounded_model(move || {
            let reg = Arc::new(SilentSwapRegister::new());
            // Generation 1 armed at t = 1_000.
            reg.store(SLOT, word, 1_000);

            // Spawn both the re-arming connection task and the socket read task
            // as peer threads so Loom 0.7 explores writer-first, reader-first,
            // and interleaved schedules without main-thread last-access masking.
            let writer_reg = Arc::clone(&reg);
            let reader_reg = Arc::clone(&reg);
            let writer = thread::spawn(move || {
                writer_reg.store(SLOT, word, 2_000);
            });
            let reader =
                thread::spawn(move || reader_reg.note_packet(SLOT, CONTRACT_ID, FNO_SEG, 2_500));
            writer.join().expect("writer thread");
            let first = reader.join().expect("reader thread");

            match first {
                Some(1_500) => {
                    // Cleared generation 1 before generation 2 published.
                    SAW_GEN1_CLEAR.fetch_add(1, Ordering::Relaxed);
                    assert!(
                        reg.holds(SLOT, word),
                        "generation 2 must remain armed after generation 1 cleared"
                    );
                    assert_eq!(
                        reg.note_packet(SLOT, CONTRACT_ID, FNO_SEG, 2_600),
                        Some(600),
                        "generation 2 must compute elapsed from 2_000, never stale 1_000"
                    );
                    assert_eq!(reg.take_elapsed(SLOT), Some(600));
                }
                Some(500) => {
                    // Cleared generation 2 after it published.
                    SAW_GEN2_CLEAR.fetch_add(1, Ordering::Relaxed);
                    assert!(!reg.holds(SLOT, word));
                    assert_eq!(reg.take_elapsed(SLOT), Some(500));
                }
                None => {
                    // Reader raced with generation 2's transition and bailed safely.
                    SAW_ABA_REJECT.fetch_add(1, Ordering::Relaxed);
                    assert!(
                        reg.holds(SLOT, word),
                        "generation 2 must stay armed after ABA rejection"
                    );
                    assert_eq!(
                        reg.note_packet(SLOT, CONTRACT_ID, FNO_SEG, 2_600),
                        Some(600),
                        "generation 2 must compute elapsed from 2_000"
                    );
                    assert_eq!(reg.take_elapsed(SLOT), Some(600));
                }
                Some(other) => {
                    panic!("impossible elapsed {other}: stale ABA timestamp leaked across re-arm");
                }
            }
        });

        assert!(
            SAW_GEN1_CLEAR.load(Ordering::Relaxed) > 0,
            "anti-vacuity: Loom never explored generation-1 clear before re-arm"
        );
        assert!(
            SAW_GEN2_CLEAR.load(Ordering::Relaxed) > 0,
            "anti-vacuity: Loom never explored generation-2 clear after re-arm"
        );
        assert!(
            SAW_ABA_REJECT.load(Ordering::Relaxed) > 0,
            "anti-vacuity: Loom never explored concurrent ABA rejection"
        );
    }

    #[test]
    fn holds_never_returns_true_on_clearing_and_elapsed_captured() {
        static SAW_ARMED: AtomicUsize = AtomicUsize::new(0);
        static SAW_CLEARED: AtomicUsize = AtomicUsize::new(0);

        let word = pack(CONTRACT_ID, FNO_SEG).expect("packable contract");
        let other_word = pack(OTHER_CONTRACT_ID, FNO_SEG).expect("packable other");

        run_bounded_model(move || {
            let reg = Arc::new(SilentSwapRegister::new());
            reg.store(SLOT, word, 1_000);

            let reader_reg = Arc::clone(&reg);
            let poller_reg = Arc::clone(&reg);
            let reader = thread::spawn(move || {
                let elapsed = reader_reg.note_packet(SLOT, CONTRACT_ID, FNO_SEG, 1_250);
                assert_eq!(elapsed, Some(250));
            });
            let poller = thread::spawn(move || {
                // Zero word and non-matching contracts are NEVER held, even mid-clearing.
                assert!(!poller_reg.holds(SLOT, 0));
                assert!(!poller_reg.holds(SLOT, other_word));
                let still_armed = poller_reg.holds(SLOT, word);
                if !still_armed {
                    SAW_CLEARED.fetch_add(1, Ordering::Relaxed);
                    // Even if `holds` observed `PHASE_CLEARING`, `take_elapsed` must
                    // wait for the read task's 2-op clearing section to finish.
                    assert_eq!(
                        poller_reg.take_elapsed(SLOT),
                        Some(250),
                        "latency sample must never be dropped when holds() observes PHASE_CLEARING"
                    );
                } else {
                    SAW_ARMED.fetch_add(1, Ordering::Relaxed);
                }
                still_armed
            });

            reader.join().expect("reader thread");
            let still_armed = poller.join().expect("poller thread");

            if still_armed {
                assert!(!reg.holds(SLOT, word));
                assert_eq!(reg.take_elapsed(SLOT), Some(250));
            }
        });

        assert!(
            SAW_ARMED.load(Ordering::Relaxed) > 0,
            "anti-vacuity: Loom never explored holds() before clear"
        );
        assert!(
            SAW_CLEARED.load(Ordering::Relaxed) > 0,
            "anti-vacuity: Loom never explored holds() during/after clear"
        );
    }

    #[test]
    fn two_concurrent_readers_at_most_one_wins() {
        static READER1_WON: AtomicUsize = AtomicUsize::new(0);
        static READER2_WON: AtomicUsize = AtomicUsize::new(0);

        let word = pack(CONTRACT_ID, FNO_SEG).expect("packable contract");

        run_bounded_model(move || {
            let reg = Arc::new(SilentSwapRegister::new());
            reg.store(SLOT, word, 1_000);

            let r1_reg = Arc::clone(&reg);
            let r1 = thread::spawn(move || r1_reg.note_packet(SLOT, CONTRACT_ID, FNO_SEG, 1_100));
            let r2_res = reg.note_packet(SLOT, CONTRACT_ID, FNO_SEG, 1_200);
            let r1_res = r1.join().expect("reader 1");

            match (r1_res, r2_res) {
                (Some(100), None) => {
                    READER1_WON.fetch_add(1, Ordering::Relaxed);
                    assert_eq!(reg.take_elapsed(SLOT), Some(100));
                }
                (None, Some(200)) => {
                    READER2_WON.fetch_add(1, Ordering::Relaxed);
                    assert_eq!(reg.take_elapsed(SLOT), Some(200));
                }
                other => panic!("expected exactly one clearing winner, got {other:?}"),
            }
            assert!(!reg.holds(SLOT, word));
        });

        assert!(
            READER1_WON.load(Ordering::Relaxed) > 0,
            "anti-vacuity: reader 1 never won"
        );
        assert!(
            READER2_WON.load(Ordering::Relaxed) > 0,
            "anti-vacuity: reader 2 never won"
        );
    }
}
