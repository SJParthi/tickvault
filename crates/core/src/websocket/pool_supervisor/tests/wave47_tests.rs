//! Wave 47 MCX `FrameSilenceGate::McxSessionIst` + ghost-register & frame-watchdog
//! tests extracted from `pool_supervisor.rs` so it stays below its
//! `source_size_ratchet_guard` pin (same pattern as `owed_close_tests.rs`).

use super::*;

/// A request that turns out not to be a ghost gives its place back, so
/// false verdicts cannot use up a socket's session ceiling; the refund
/// saturates at zero and ignores an out-of-range index.
#[test]
fn refund_ghost_resend_returns_one_place_and_saturates_at_zero() {
    let _guard = GHOST_REGISTER_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    reset_ghost_redials_for_tests();
    let code = GHOST_TEST_SEGMENT_CODE;
    assert!(request_ghost_unsubscribe(13, 1, code, 9_000_000).is_ok());
    assert_eq!(ghost_resends_taken(13), 1);
    refund_ghost_resend(13);
    assert_eq!(ghost_resends_taken(13), 0, "the place is given back");
    refund_ghost_resend(13);
    assert_eq!(ghost_resends_taken(13), 0, "never below zero");
    refund_ghost_resend(u8::MAX);
    reset_ghost_redials_for_tests();
}

/// The taken-count is a plain read: zero before any arm, exactly the number
/// of successful arms after, and zero (never a panic) for an index outside
/// the register.
#[test]
fn ghost_resends_taken_counts_successful_arms_and_reads_zero_out_of_range() {
    let _guard = GHOST_REGISTER_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    reset_ghost_redials_for_tests();
    let code = GHOST_TEST_SEGMENT_CODE;
    assert_eq!(ghost_resends_taken(7), 0, "nothing armed yet");
    assert!(request_ghost_unsubscribe(7, 1, code, 9_000_000).is_ok());
    assert_eq!(ghost_resends_taken(7), 1, "one successful arm");
    assert!(
        take_ghost_unsubscribe(7).is_some(),
        "taken, so the cooldown decides"
    );
    assert_eq!(
        request_ghost_unsubscribe(7, 1, code, 9_000_000 + 1),
        Err(GhostResendRefusal::CoolingDown),
        "a refused arm must not count"
    );
    assert_eq!(ghost_resends_taken(7), 1);
    assert_eq!(
        ghost_resends_taken(u8::MAX),
        0,
        "out of range reads zero, never panics"
    );
}

/// The once-per-socket report latch returns true on the FIRST call for a
/// socket and false on every call after, which is what makes the caller's
/// report once-per-session; an out-of-range index is refused (false) so the
/// caller never logs for a socket the register does not cover.
#[test]
fn ghost_ceiling_first_hit_is_true_once_per_socket_and_false_out_of_range() {
    let _guard = GHOST_REGISTER_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    reset_ghost_redials_for_tests();
    assert!(ghost_ceiling_first_hit(9), "first consult reports");
    assert!(!ghost_ceiling_first_hit(9), "second consult is silent");
    assert!(
        ghost_ceiling_first_hit(10),
        "a sibling socket has its own latch"
    );
    assert!(
        !ghost_ceiling_first_hit(u8::MAX),
        "out of range is refused rather than reported"
    );
}

#[test]
fn the_ghost_register_covers_every_authorized_connection_index() {
    // 5 main + 5 depth-20 + 5 depth-200 + 1 order-update = 16 sockets,
    // each addressed by its global index. The register must cover the
    // highest global index any endpoint can produce.
    // 2026-09-26: plus the depth account's 5 depth-20 + 5 depth-200 at
    // global slots 16..26 — every pool of BOTH accounts.
    use crate::websocket::pool_budget::DhanAccount;
    let max_global = DhanAccount::ALL
        .iter()
        .flat_map(|account| {
            DhanEndpointType::ALL
                .iter()
                .filter(|e| account.max_connections(**e) > 0)
                .map(|e| {
                    usize::from(account.jitter_base(*e))
                        .saturating_add(usize::from(account.max_connections(*e)))
                        .saturating_sub(1)
                })
        })
        .max()
        .unwrap_or(0);
    assert_eq!(max_global, usize::from(MAX_TOTAL_DHAN_CONNECTIONS) - 1);
    assert!(
        max_global < GHOST_REDIAL_SLOTS,
        "highest global connection index {max_global} must fit in {GHOST_REDIAL_SLOTS} slots"
    );
}

#[test]
fn a_frame_delivering_socket_is_never_redialled_by_the_frame_watchdog() {
    let t = t0();
    let mut s = sup(DhanEndpointType::MainFeed, 0, t);
    let _ = s.on_event(ConnEvent::BeginDial, t);
    let _ = s.on_event(ConnEvent::DialSucceeded, t);
    let _ = s.on_event(ConnEvent::SubscribeAcked, t);

    // One frame every minute for an hour — twelve full windows' worth of
    // wall time, never a full window of silence.
    let mut now = t;
    for _ in 0..60 {
        now += Duration::from_secs(60);
        let _ = s.on_event(ConnEvent::FrameReceived, now);
        assert_eq!(s.poll(now), SupervisorAction::Continue);
        assert_eq!(s.phase(), ConnPhase::Live);
    }
    assert_eq!(s.reconnects(), 0);
    assert_eq!(s.frames_received(), 60);
    assert_eq!(s.frame_silent_for(now), Duration::ZERO);
}

#[test]
fn the_frame_watchdog_does_not_fire_before_the_socket_is_live() {
    // A hung dial or a slow paced subscribe is the IDLE watchdog's job;
    // the frame watchdog would only double-count it.
    let t = t0();
    let mut s = sup(DhanEndpointType::MainFeed, 0, t);
    let _ = s.on_event(ConnEvent::BeginDial, t);
    let _ = s.on_event(ConnEvent::DialSucceeded, t);
    assert_eq!(s.phase(), ConnPhase::Subscribing);
    assert_eq!(
        s.on_event(ConnEvent::FrameSilenceElapsed, t + FRAME_SILENCE_REDIAL),
        SupervisorAction::Continue
    );
    assert_eq!(s.phase(), ConnPhase::Subscribing);
    assert_eq!(s.reconnects(), 0);
}

#[test]
fn the_frame_silence_gate_defaults_to_always_on_and_opens_only_in_session_when_asked() {
    let mut s = sup(DhanEndpointType::MainFeed, 0, t0());
    assert_eq!(s.frame_silence_gate(), FrameSilenceGate::AlwaysOn);
    s.set_frame_silence_gate(FrameSilenceGate::ContinuousSessionIst);
    assert_eq!(
        s.frame_silence_gate(),
        FrameSilenceGate::ContinuousSessionIst
    );

    let open = CONTINUOUS_SESSION_OPEN_SECS_OF_DAY_IST;
    let close = CONTINUOUS_SESSION_CLOSE_SECS_OF_DAY_IST;
    assert_eq!(open, 9 * 3600 + 15 * 60, "09:15 IST");
    assert!(
        FrameSilenceGate::AlwaysOn.is_open(),
        "the default gate never reads the clock and is always open"
    );
    assert!(!FrameSilenceGate::Off.is_open());
    assert!(!FrameSilenceGate::Off.is_open_at(open));
    // A shut gate holds the silence clock at zero, so even a whole
    // window of pings-only silence never redials.
    s.set_frame_silence_gate(FrameSilenceGate::Off);
    let t = t0();
    let _ = s.on_event(ConnEvent::BeginDial, t);
    let _ = s.on_event(ConnEvent::DialSucceeded, t);
    let _ = s.on_event(ConnEvent::SubscribeAcked, t);
    let later = t + FRAME_SILENCE_REDIAL * 3;
    // A pong at `later` keeps the IDLE watchdog quiet; the frame
    // watchdog is the one under test here.
    let _ = s.on_event(ConnEvent::KeepAliveReceived, later);
    assert_eq!(s.poll(later), SupervisorAction::Continue);
    assert_eq!(s.frame_silent_for(later), Duration::ZERO);
    assert_eq!(s.reconnects(), 0);
    for secs in [0, open - 1, close, close + 1, 86_399] {
        assert!(FrameSilenceGate::AlwaysOn.is_open_at(secs));
        assert!(
            !FrameSilenceGate::ContinuousSessionIst.is_open_at(secs),
            "{secs}s of day is outside the continuous session"
        );
    }
    for secs in [open, open + 1, (open + close) / 2, close - 1] {
        assert!(
            FrameSilenceGate::ContinuousSessionIst.is_open_at(secs),
            "{secs}s of day is inside the continuous session"
        );
    }
}

#[test]
fn test_frame_silence_gate_mcx_session_ist_bounds_and_nse_isolation() {
    use crate::websocket::silence_calendar::SessionClock;

    let mut s = sup(DhanEndpointType::MainFeed, 1, t0());
    s.set_frame_silence_gate(FrameSilenceGate::McxSessionIst);
    assert_eq!(s.frame_silence_gate(), FrameSilenceGate::McxSessionIst);

    let mcx_open = tickvault_common::constants::MCX_OPEN_SECS_OF_DAY_IST;
    let mcx_summer_close = tickvault_common::constants::MCX_CLOSE_SUMMER_SECS_OF_DAY_IST;
    let mcx_winter_close = tickvault_common::constants::MCX_CLOSE_WINTER_SECS_OF_DAY_IST;
    let mcx_summer_confirmed = mcx_summer_close - MCX_CONFIRMED_SILENCE_TAPER_SECS; // 23:15 IST
    let mcx_winter_confirmed = mcx_winter_close - MCX_CONFIRMED_SILENCE_TAPER_SECS; // 23:40 IST
    let nse_close = CONTINUOUS_SESSION_CLOSE_SECS_OF_DAY_IST;

    // Before 09:00 IST -> closed for MCX and NSE alike.
    assert!(!FrameSilenceGate::McxSessionIst.is_open_at(mcx_open - 1));
    assert!(!FrameSilenceGate::McxSessionIst.confirmed_window_open_at(mcx_open - 1));

    // 09:00 IST -> open for MCX, still closed for NSE (09:15 open).
    assert!(FrameSilenceGate::McxSessionIst.is_open_at(mcx_open));
    assert!(!FrameSilenceGate::ContinuousSessionIst.is_open_at(mcx_open));

    // 15:45 / 18:00 / 23:14:59 IST -> MCX stays open (both session and confirmed) while NSE stays closed.
    for evening in [nse_close, 18 * 3_600, mcx_summer_confirmed - 1] {
        assert!(
            FrameSilenceGate::McxSessionIst.is_open_at(evening),
            "MCX must stay monitored at {evening}s"
        );
        assert!(
            FrameSilenceGate::McxSessionIst.confirmed_window_open_at(evening),
            "MCX confirmed window must stay open before pre-close taper at {evening}s"
        );
        assert!(
            !FrameSilenceGate::ContinuousSessionIst.is_open_at(evening),
            "NSE ContinuousSessionIst must remain closed at {evening}s"
        );
    }

    // Pre-close 15-min taper: confirmed_window_open_at closes at 23:15 (summer close - 900),
    // while is_open_at stays open through close.
    assert!(!FrameSilenceGate::McxSessionIst.confirmed_window_open_at(mcx_summer_confirmed));
    assert!(!FrameSilenceGate::McxSessionIst.confirmed_window_open_at(mcx_summer_close - 1));
    assert!(FrameSilenceGate::McxSessionIst.is_open_at(mcx_summer_close - 1));
    assert!(FrameSilenceGate::McxSessionIst.is_open_at(mcx_winter_close - 1));
    assert!(!FrameSilenceGate::McxSessionIst.is_open_at(mcx_winter_close));

    // Single-clock `windows_for_clock` applies DST-aware `mcx_close - 900` for summer & winter.
    let ist_day_of = |y, m, d| -> i64 {
        chrono::NaiveDate::from_ymd_opt(y, m, d)
            .expect("date")
            .and_hms_opt(0, 0, 0)
            .expect("midnight")
            .and_utc()
            .timestamp()
            / i64::from(tickvault_common::constants::SECONDS_PER_DAY)
    };
    let summer_day = ist_day_of(2026, 6, 15);
    let winter_day = ist_day_of(2026, 12, 15);
    let clk = |secs_of_day| SessionClock {
        secs_of_day,
        muhurat_window: None,
    };
    assert_eq!(
        FrameSilenceGate::McxSessionIst
            .windows_for_clock(clk(mcx_summer_confirmed - 1), summer_day),
        (true, true)
    );
    assert_eq!(
        FrameSilenceGate::McxSessionIst.windows_for_clock(clk(mcx_summer_confirmed), summer_day),
        (false, true),
        "summer confirmed window must taper off 15 min before 23:30 close"
    );
    assert_eq!(
        FrameSilenceGate::McxSessionIst.windows_for_clock(clk(mcx_summer_close), summer_day),
        (false, false)
    );
    assert_eq!(
        FrameSilenceGate::McxSessionIst
            .windows_for_clock(clk(mcx_winter_confirmed - 1), winter_day),
        (true, true)
    );
    assert_eq!(
        FrameSilenceGate::McxSessionIst.windows_for_clock(clk(mcx_winter_confirmed), winter_day),
        (false, true),
        "winter confirmed window must taper off 15 min before 23:55 close"
    );
    assert_eq!(
        FrameSilenceGate::McxSessionIst.windows_for_clock(clk(mcx_winter_close), winter_day),
        (false, false)
    );
    // Holiday without live traffic (`SessionClock::ZERO`) stays shut; an NSE-only holiday
    // overridden by `silence_calendar::override_on_evidence` on live traffic opens MCX.
    assert_eq!(
        FrameSilenceGate::McxSessionIst.windows_for_clock(SessionClock::ZERO, winter_day),
        (false, false)
    );
    assert_eq!(
        FrameSilenceGate::McxSessionIst.windows_for_clock(clk(20 * 3_600), winter_day),
        (true, true)
    );

    // `poll_with_windows` honors the pre-close taper (suppressing sibling-confirmed fast
    // redial inside `[mcx_close - 900, mcx_close)` while still holding silence clock when shut).
    let t = t0();
    s.set_silence_evidence(SiblingEvidence::Pool);
    s.set_fast_path(FrameSilenceFastPath::Act);
    s.set_held_instruments(1_000);
    let _ = s.on_event(ConnEvent::BeginDial, t);
    let _ = s.on_event(ConnEvent::DialSucceeded, t);
    let _ = s.on_event(ConnEvent::SubscribeAcked, t);
    let spacing = [const { std::sync::atomic::AtomicI64::new(0) }; CONFIRMED_SPACING_KINDS];
    let wall = 1_800_000_000_000_i64;
    let at_60 = t + Duration::from_secs(60);
    let _ = s.on_event(ConnEvent::KeepAliveReceived, at_60);
    let (taper_confirmed, taper_session) =
        FrameSilenceGate::McxSessionIst.windows_for_clock(clk(mcx_winter_confirmed), winter_day);
    assert!(!taper_confirmed && taper_session);
    assert_eq!(
        s.poll_with_windows(at_60, taper_confirmed, taper_session, winter_day, || {
            SilenceInputs {
                wall_ms: wall,
                overflow_or_halted: false,
                stamps: [wall; GHOST_REDIAL_SLOTS],
                spacing: &spacing,
            }
        }),
        SupervisorAction::Continue,
        "confirmed fast path must not fire inside the 15-min MCX pre-close taper"
    );
    // Outside session (holiday/post-close) holds silence clock at zero.
    let later = t + FRAME_SILENCE_REDIAL * 3;
    let _ = s.on_event(ConnEvent::KeepAliveReceived, later);
    assert_eq!(
        s.poll_with_windows(later, false, false, winter_day, || SilenceInputs {
            wall_ms: wall,
            overflow_or_halted: false,
            stamps: [0; GHOST_REDIAL_SLOTS],
            spacing: &spacing,
        }),
        SupervisorAction::Continue
    );
    assert_eq!(s.frame_silent_for(later), Duration::ZERO);
}

#[tokio::test(start_paused = true)]
async fn test_wave47_extend_and_resubscribe_promote_mcx_silence_gate() {
    let _mcx_mask_lock = crate::websocket::held_set_audit::LIVE_MCX_MASK_TEST_LOCK
        .lock()
        .await;
    let mcx_optfut = SubscribeInstrument {
        security_id: 450_001,
        segment: ExchangeSegment::McxComm,
    };
    let nse_fno = SubscribeInstrument {
        security_id: 50_001,
        segment: ExchangeSegment::NseFno,
    };

    // 1. MainFeed socket (pool_index = 1) initialized with ContinuousSessionIst
    //    automatically upgrades to McxSessionIst when late MCX OPTFUT arrive via Extend.
    let st = std::sync::Arc::new(Mutex::new(FakeState {
        recv_delay: Some(Duration::from_millis(100)),
        ..FakeState::default()
    }));
    let mut sock = fake(&st);
    let mut supervisor = sup(DhanEndpointType::MainFeed, 1, t0());
    let _clear_sup1 = crate::websocket::held_set_audit::LiveMcxSocketGuard::new(supervisor.slot());
    supervisor.set_frame_silence_gate(FrameSilenceGate::ContinuousSessionIst);
    let _ = supervisor.on_event(ConnEvent::BeginDial, t0());
    let _ = supervisor.on_event(ConnEvent::DialSucceeded, t0());
    let _ = supervisor.on_event(ConnEvent::SubscribeAcked, t0());
    let sink = RecordingSink::default();
    let mut throttle = DrainThrottle::default();
    let mut guard =
        SubscribeGuard::try_new(DhanEndpointType::MainFeed, vec![nse_fno]).expect("fits");
    let mut cas_overlay = cas::CasOverlayState::default();
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let (ack_tx, mut ack_rx) = tokio::sync::oneshot::channel();
    tx.send(LiveSubscriptionCommand::Extend {
        more: vec![mcx_optfut],
        ack: Some(ack_tx),
    })
    .await
    .expect("channel open");
    drop(tx);
    let _ = drain(
        &mut sock,
        &mut supervisor,
        &sink,
        &mut throttle,
        SupervisorAction::Continue,
        &mut guard,
        &mut cas_overlay,
        Some(&mut rx),
    )
    .await;
    assert_eq!(ack_rx.try_recv().ok(), Some(ExtendOutcome::Held));
    assert_eq!(
        supervisor.frame_silence_gate(),
        FrameSilenceGate::McxSessionIst,
        "non-socket-0 MainFeed must promote ContinuousSessionIst -> McxSessionIst on MCX Extend"
    );
    assert!(
        crate::websocket::held_set_audit::any_live_mcx_contract_socket(),
        "MCX Extend on open contract socket must mark live MCX bit"
    );

    // 2. apply_resubscribe also promotes ContinuousSessionIst -> McxSessionIst on MainFeed pool_index != 0.
    let st2 = std::sync::Arc::new(Mutex::new(FakeState {
        recv_delay: Some(Duration::from_millis(100)),
        ..FakeState::default()
    }));
    let mut sock2 = fake(&st2);
    let mut sup2 = sup(DhanEndpointType::MainFeed, 2, t0());
    let _clear_sup2 = crate::websocket::held_set_audit::LiveMcxSocketGuard::new(sup2.slot());
    sup2.set_frame_silence_gate(FrameSilenceGate::ContinuousSessionIst);
    let mut guard2 =
        SubscribeGuard::try_new(DhanEndpointType::MainFeed, vec![nse_fno]).expect("fits");
    let (rack_tx, mut rack_rx) = tokio::sync::oneshot::channel();
    let _ = apply_resubscribe(
        &mut sock2,
        &mut sup2,
        &sink,
        &mut throttle,
        &mut guard2,
        Vec::new(),
        vec![mcx_optfut],
        Some(rack_tx),
    )
    .await;
    assert_eq!(rack_rx.try_recv().ok(), Some(ResubscribeOutcome::Applied));
    assert_eq!(
        sup2.frame_silence_gate(),
        FrameSilenceGate::McxSessionIst,
        "non-socket-0 MainFeed must promote ContinuousSessionIst -> McxSessionIst on MCX Resubscribe"
    );
    assert!(
        crate::websocket::held_set_audit::any_live_mcx_contract_socket(),
        "MCX Resubscribe on open contract socket must mark live MCX bit"
    );

    // 3. Socket 0, Off, AlwaysOn, Depth20, and NSE-only guards must NOT promote.
    let mcx_guard =
        SubscribeGuard::try_new(DhanEndpointType::MainFeed, vec![mcx_optfut]).expect("fits");
    let nse_guard =
        SubscribeGuard::try_new(DhanEndpointType::MainFeed, vec![nse_fno]).expect("fits");
    let depth_guard =
        SubscribeGuard::try_new(DhanEndpointType::Depth20, vec![mcx_optfut]).expect("fits");

    let mut sock0 = sup(DhanEndpointType::MainFeed, 0, t0());
    sock0.set_frame_silence_gate(FrameSilenceGate::ContinuousSessionIst);
    maybe_promote_mcx_silence_gate(&mut sock0, &mcx_guard);
    assert_eq!(
        sock0.frame_silence_gate(),
        FrameSilenceGate::ContinuousSessionIst
    );

    for fixed_gate in [FrameSilenceGate::Off, FrameSilenceGate::AlwaysOn] {
        let mut s_fixed = sup(DhanEndpointType::MainFeed, 1, t0());
        s_fixed.set_frame_silence_gate(fixed_gate);
        maybe_promote_mcx_silence_gate(&mut s_fixed, &mcx_guard);
        assert_eq!(s_fixed.frame_silence_gate(), fixed_gate);
    }

    let mut s_nse = sup(DhanEndpointType::MainFeed, 1, t0());
    s_nse.set_frame_silence_gate(FrameSilenceGate::ContinuousSessionIst);
    maybe_promote_mcx_silence_gate(&mut s_nse, &nse_guard);
    assert_eq!(
        s_nse.frame_silence_gate(),
        FrameSilenceGate::ContinuousSessionIst
    );

    let mut s_depth = sup(DhanEndpointType::Depth20, 1, t0());
    s_depth.set_frame_silence_gate(FrameSilenceGate::ContinuousSessionIst);
    maybe_promote_mcx_silence_gate(&mut s_depth, &depth_guard);
    assert_eq!(
        s_depth.frame_silence_gate(),
        FrameSilenceGate::ContinuousSessionIst
    );
}
