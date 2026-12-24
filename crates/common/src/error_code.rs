//! Central structured error-code taxonomy.
//!
//! Every known error/invariant in the tickvault workspace MUST appear as a
//! variant of [`ErrorCode`]. This is the single source of truth that:
//!
//! 1. Lets `error!` sites carry a stable, machine-parseable `code` field —
//!    Claude Code and Loki alert rules pattern-match on this.
//! 2. Maps every code to a [`Severity`] so the notification service can
//!    choose Telegram-only vs Telegram+SNS-SMS automatically.
//! 3. Maps every code to a runbook URL so operators and Claude sessions can
//!    jump directly to the authoritative enforcement rule.
//! 4. Lets the integration test
//!    `tests/error_code_rule_file_crossref.rs` assert that every variant
//!    is mentioned in at least one `.claude/rules/*.md` file AND that every
//!    rule code mentioned there has a matching variant here — the tree
//!    stays in sync mechanically.
//!
//! Phase 1 of `.claude/plans/active-plan.md`.

use std::fmt;
use std::str::FromStr;

/// Operational severity of an error event.
///
/// Order matters: `Info < Low < Medium < High < Critical`. The notification
/// service routes High/Critical events to both Telegram and AWS SNS SMS;
/// lower severities go Telegram-only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Severity {
    /// Informational — no action required, visibility only.
    Info,
    /// Low — log + dashboard; no paging.
    Low,
    /// Medium — Telegram alert, best-effort auto-triage.
    Medium,
    /// High — Telegram + SNS SMS, manual triage likely.
    High,
    /// Critical — Telegram + SNS SMS, halts a sub-system, manual triage required.
    Critical,
}

impl Severity {
    /// Returns the canonical lower-cased label ("info", "low", ...).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Critical => "critical",
        }
    }
}

impl fmt::Display for Severity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Every known error/invariant in the tickvault workspace.
///
/// Variants are grouped by domain. New codes MUST be added here AND in the
/// corresponding `.claude/rules/` markdown file — the cross-ref integration
/// test enforces this.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ErrorCode {
    // -----------------------------------------------------------------------
    // Instrument — Priority 0 (data-loss / correctness)
    // -----------------------------------------------------------------------
    // PR #6b (2026-05-19): I-P0-01 / I-P0-02 / I-P0-04 / I-P0-05 / I-P0-06 RETIRED
    // (universe_builder + validation + binary_cache + s3_backup + instrument_loader
    // modules deleted under 4-IDX_I LOCKED_UNIVERSE).
    /// Expired contract reached OMS submit Gate 4.
    InstrumentP0ExpiryAtGate4,

    // -----------------------------------------------------------------------
    // Instrument — Priority 1
    // -----------------------------------------------------------------------
    // PR #6a (2026-05-19): I-P1-01 / I-P1-02 / I-P1-03 retired
    // (daily_scheduler + delta_detector modules deleted under 4-IDX_I scope).
    /// Compound DEDUP key missing underlying_symbol.
    InstrumentP1CompoundDedupKey,
    /// Tick DEDUP key missing segment.
    InstrumentP1SegmentInTickDedup,
    /// Single-row-per-instrument lifecycle violated (row accumulation).
    InstrumentP1SingleRowLifecycle,
    /// Cross-segment security_id collision detected.
    InstrumentP1CrossSegmentCollision,

    // -----------------------------------------------------------------------
    // Instrument — Priority 2
    // -----------------------------------------------------------------------
    /// Trading-day guard triggered on weekend/holiday download.
    InstrumentP2TradingDayGuard,

    // -----------------------------------------------------------------------
    // Networking / API security
    // -----------------------------------------------------------------------
    /// IP monitor detected unexpected public IP change.
    GapNetIpMonitor,
    /// API auth middleware rejected request.
    GapSecApiAuth,

    // -----------------------------------------------------------------------
    // Order Management System
    // -----------------------------------------------------------------------
    /// OMS order lifecycle state-machine invalid transition.
    OmsGapStateMachine,
    /// OMS reconciliation mismatch between local and Dhan.
    OmsGapReconciliation,
    /// OMS circuit breaker tripped.
    OmsGapCircuitBreaker,
    /// OMS rate limit (SEBI 10/sec or daily cap) exceeded.
    OmsGapRateLimit,
    /// OMS idempotency tracking failed.
    OmsGapIdempotency,
    /// OMS dry-run safety gate triggered (unexpected HTTP attempt).
    OmsGapDryRunSafety,

    // -----------------------------------------------------------------------
    // WebSocket
    // -----------------------------------------------------------------------
    /// WebSocket disconnect code outside known set.
    WsGapDisconnectClassification,
    /// WebSocket subscription batching exceeded Dhan limits.
    WsGapSubscriptionBatching,
    /// WebSocket connection state-machine invalid transition.
    WsGapConnectionState,

    // -----------------------------------------------------------------------
    // Risk engine
    // -----------------------------------------------------------------------
    /// Pre-trade risk check rejected an order.
    RiskGapPreTrade,
    /// Position or P&L tracking invariant violated.
    RiskGapPositionPnl,
    /// Tick-gap detector fired above ERROR threshold.
    RiskGapTickGap,

    // -----------------------------------------------------------------------
    // Authentication
    // -----------------------------------------------------------------------
    /// Token expiry validation failed (expired or invalid state).
    AuthGapTokenExpiry,
    /// Only disconnect-code 807 should trigger token refresh; other code did.
    ///
    /// 2026-10-06 (scope lock, 808 refresh-once): on the live feed the
    /// token-refresh codes are 807 and 809, plus a FIRST 808, which refreshes
    /// once before it may park (`pool_supervisor::classify_disconnect`). The
    /// code string is unchanged.
    AuthGapDisconnectTokenMap,

    // -----------------------------------------------------------------------
    // Storage
    // -----------------------------------------------------------------------
    /// Tick DEDUP key constant missing segment column.
    StorageGapTickDedupSegment,
    /// f32→f64 conversion used raw widening (precision loss).
    StorageGapF32F64Precision,

    // -----------------------------------------------------------------------
    // Wave 1 hot-path / Phase 2 / prev-close / movers (PR #393)
    // -----------------------------------------------------------------------
    /// HOT-PATH-01: sync filesystem I/O failed inside an async writer task.
    HotPath01SyncFsFailed,
    /// HOT-PATH-02: hot-path writer queue full / closed / uninitialized.
    HotPath02WriterQueueDrop,
    /// HOT-PATH-03: the socket reader threads run unpinned because the
    /// requested core pin was refused (core 0, a core outside the allowed
    /// set, an unparseable value, or the kernel said no). Boot continues.
    HotPath03ReaderPinNotApplied,
    /// HOT-PATH-04: the hot-path telemetry thread did not start (the host
    /// refused a new thread). Stage latency, task heartbeats and the
    /// HOT-PATH-STALL-01 page stay dark for this process. Boot continues.
    /// Log-only, one line per boot.
    HotPath04TelemetryNotStarted,
    /// HOT-PATH-STALL-01: in session, a hot task (a tokio runtime, the frame
    /// drain) made no progress for at least two seconds, or one hot-path step
    /// took that long. Socket reads may have waited and Dhan may have skipped
    /// ticks. Edge-triggered, at most one line a minute; pages (noise-lock
    /// §2.8, owner-approved 2026-10-02).
    HotPathStall01,
    /// CLOCK-SKEW-01: chrony's clock offset was over 1 ms for 5 consecutive
    /// minute samples inside 09:00–15:40 IST. Signal and order times taken
    /// from this clock may be off by that much. Edge-triggered once per
    /// episode, no recovery line; pages (noise-lock §2.22, Quote 57,
    /// owner-approved 2026-11-12). A failed sample is a `warn!` with this code
    /// and never pages.
    ClockSkew01OffsetOverOneMs,
    /// NET-RTT-01: the once-per-session TCP + TLS handshake check to the Dhan
    /// hosts could not resolve, connect or finish a handshake, or its rows
    /// could not be written. Log-only, never pages: a failed handshake
    /// attempt is a `warn!` (and a row in `network_rtt_session` with
    /// `ok = false`); a failed row write, or a table that could not be
    /// ensured after one retry (`stage = "ensure_failed"`), is an `error!`
    /// with no CloudWatch filter.
    NetRtt01HandshakeCheckFailed,
    /// DHAN-FEED-TIME-01: the live main feed's trade times look wrong AFTER
    /// the trade-time correction, inside the session (09:15–15:30 IST or the
    /// published Muhurat window). Cause A: in two 30 s scans in a row at least
    /// 20 index ticks and at least half carried a time outside the session or
    /// more than 5 minutes from receipt. Cause B: 10 minutes of main-feed
    /// frames with no candle sealed. At most once per cause per IST day; the
    /// day is auto-held from the archive and the export; pages (noise-lock
    /// §2.24, owner cards 2026-11-20).
    DhanFeedTime01TradeTimesWrong,
    /// DHAN-LTT-01: the Dhan trade-time correction armed or closed (Dhan sent
    /// trade times 5 h 30 min early, scope lock 2026-11-20), or in shadow mode
    /// would have. A `warn!`, never pages (noise-lock §2.24 REJECT "paging the
    /// correction's own coded warnings").
    DhanLtt01CorrectionChanged,
    /// DHAN-LTT-02: the trade-time correction record could not be written, a
    /// started change was never confirmed (that day is held from replay), the
    /// detector froze after 8 changes in a day, or a WAL replay stopped at a
    /// held day. Log-only, never pages.
    DhanLtt02RecordUnsettled,
    /// LIVE-FILL-01: the daily live paper fill calibration report (plan item
    /// LF-7) could not read its rows, re-price an order, write its files,
    /// copy them to the cold bucket, write its daily marker or its database
    /// row, or read a day truncated at its row cap. Field `stage` names the
    /// step. Log-only, never pages: the local files are kept and the next
    /// run retries the copy.
    LiveFill01ReportFailed,
    /// LIVE-FILL-02: the daily calibration report re-priced a paper fill from
    /// the stored 1 s candles and the chain's price differs (worse or better
    /// than the worst case), or a stored row says the fill was worse than the
    /// model. One line per order, at most 50 a report, then one total.
    /// Log-only, never pages (noise lock: no new page without a dated row).
    LiveFill02FillOutsideWorstCase,
    /// TICK-SPILL-01) — a rescued tick-spill file was PERMANENTLY refused by
    /// QuestDB and has been quarantined so the rest of the backlog can drain.
    ///
    /// The spill tier exists so a failed ILP flush costs disk instead of data.
    /// That guarantee has a second half nobody had exercised: the file has to
    /// be replayable. A malformed file is refused with an HTTP 4xx, which no
    /// amount of retrying can change — and before this code existed the drain
    /// stopped the whole round on ANY failure, so one bad file stranded every
    /// file behind it, indefinitely.
    ///
    /// Found live 2026-08-25: a single torn line in a 401 KB file blocked a
    /// 512 MB file holding 1,662,318 rescued ticks. The big file was
    /// perfectly intact; it had simply never been attempted. `replayed_bytes`
    /// read 0 while `replay_failed` climbed every five minutes, and both
    /// files sat on disk for hours.
    ///
    /// The tear itself came from a PARTIAL APPEND while the volume was full:
    /// one buffer's last line was cut mid-field and the next buffer's first
    /// line ran straight into it, producing `lasticks`. So the rescue path
    /// corrupted its own output under exactly the condition it exists for.
    ///
    /// Quarantine, never delete: the surviving lines are recoverable by hand
    /// (1,292 of 1,293 were), and a rescue tier that deletes what it cannot
    /// parse is worse than the loss it was built to prevent. Cold path only;
    /// log-sink-only delivery. Severity::High, auto-triage-safe — the file is
    /// already set aside and the queue is already moving; the operator
    /// decides what to salvage.
    TickSpill01FileQuarantined,
    /// DRAIN-HOLD-01 — the drain hold could not be written to SSM (operator
    /// Quote 31, 2026-10-21). After the close the app writes
    /// `/tickvault/<env>/drain-hold` so the scheduled stops keep the box up
    /// until the day's data is in the database. A hold that is not written
    /// lapses, and the box can be stopped with work left: nothing is lost (the
    /// marks, spill files and WAL segments stay on disk for the next evening),
    /// but the day does not finish the same day. Log-sink-only, no page
    /// (Quote 31). Severity::Medium.
    DrainHold01NotWritten,
    // PR #5 (2026-05-19): PHASE2-01 + PHASE2-02 variants RETIRED.
    // Phase 2 dispatcher chain (phase2_scheduler + phase2_delta +
    // phase2_emit_guard + phase2_readiness_check + phase2_recovery) is
    // deleted under operator-locked 4-IDX_I LOCKED_UNIVERSE.
    /// PREVCLOSE-01: previous_close ILP append or flush failed.
    PrevClose01IlpFailed,
    /// PREVCLOSE-02: first_seen_set inconsistency (reserved for future use).
    PrevClose02FirstSeenInconsistency,
    // Phase 4b cleanup (2026-05-05): MOVERS-01 / MOVERS-02 / MOVERS-03
    // variants RETIRED. Their backing writers (StockMoversWriter,
    // OptionMoversWriter) were deleted in PR #494 along with the
    // `stock_movers` / `option_movers` table-bound persist code.
    // Movers persistence is now exclusively `MoversWriter`
    // (movers_1s + 25 mat views) populated by `movers_pipeline`.
    /// PREVOI-01: prev_oi cache empty at boot — `/api/movers` OI Change
    /// column will display `current_OI - 0 = current_OI` until PR #452
    /// boot orchestrator wires the bhavcopy + Option Chain prev_oi loader.
    /// Severity::Medium — operator-visible WARN per Wave-4 charter Rule 11
    /// (no false-OK signals); the WARN is gated to fire ONCE at boot
    /// rather than per-row. PR #450 commit 8b adversarial-review fix.
    PrevOi01CacheEmptyAtBoot,

    // -----------------------------------------------------------------------
    // Wave 2 — resilience (Items 5–9)
    // -----------------------------------------------------------------------
    /// WS-GAP-04: a WebSocket entered post-close sleep-until-next-open mode.
    /// KEPT in the C4 sweep (2026-07-15): still emitted by the
    /// retained-dormant `order_update_connection.rs` (scope-lock §A.1).
    WsGap04PostCloseSleep,
    // C4 sweep (2026-07-15, Dhan live-WS retirement — operator 2026-07-13,
    // websocket-connection-scope-lock.md "2026-07-13 Amendment"):
    // WS-GAP-05 (pool respawn), WS-GAP-06 (tick-gap summary), WS-GAP-07
    // (live frame channel closed), WS-GAP-08 (429 cooldown) and WS-GAP-09
    // (watchdog reconnect-in-place) variants RETIRED — their only emit
    // sites (the main-feed pool / tick-gap detector) were deleted in
    // Phases C2/C3 (#1522/#1569). Rule-file history retained per the house
    // banner convention (reverse-crossref allowlist entries carry the
    // dated justifications).
    /// WS-GAP-10: the order-update WebSocket is in an in-market outage.
    /// Tags three events (see `reason` field): `in_market_outage` — the
    /// once-per-episode \[HIGH\] `OrderUpdateDisconnected` page fired from
    /// INSIDE the never-give-up reconnect loop when consecutive in-market
    /// failures reach 3 (the old task-exit emit in main.rs was dead code
    /// since the WS-GAP-04 rewrite; verified live 2026-07-06: 39+ in-market
    /// failures, zero HIGH pages); `threshold_streak` — the every-10th-failure
    /// persist error; `task_exited_unreachable` — the defensive log at the
    /// main.rs spawn site. Latch re-arms ONLY after a reconnect survives the
    /// 60s stability window. Severity::High.
    WsGap10OrderUpdateOutage,
    /// DISK-WATCHER-01: the spill disk-health watcher task exited
    /// (panic/cancel) and the supervisor respawned it so free-space
    /// monitoring — the early-warning for the "disk full + QuestDB down"
    /// zero-loss gap — keeps running instead of vanishing silently.
    /// Mirrors the WS-GAP-05 pool-supervisor pattern. Severity::Low
    /// (respawn self-heals; the `tv_disk_watcher_respawn_total` counter
    /// feeds a CloudWatch alarm that pages on a flapping watcher).
    DiskWatcher01Respawned,
    /// WS-SPILL-01: the WAL frame-spill writer thread died (panic or a
    /// transient disk I/O error) and the supervisor respawned it — mirrors
    /// WS-GAP-05 (pool supervisor) and DISK-WATCHER-01 (disk watcher).
    /// Self-healing: respawning with the same channel preserves the durable
    /// WAL floor so no Dhan frame is silently lost across a writer hiccup.
    /// Severity::High (a flapping WAL writer means the disk is failing).
    WsSpill01WriterRespawn,
    /// WS-SPILL-02: a Dhan frame was dropped on the hot path because the WAL
    /// spill writer thread was dead at that instant (crossbeam channel
    /// reported `Disconnected`). The WS-SPILL-01 respawn makes this
    /// practically unreachable, but it is the honest last-resort
    /// durable-loss signal — previously this arm returned silently.
    /// Severity::Critical.
    WsSpill02FrameDropped,
    // 2026-07-17 (evidence-audit Fix PR C): `WsReinject01Aborted`
    // (WS-REINJECT-01) RETIRED — its only emitter, the orphaned
    // `crates/app/src/wal_reinject.rs` module, had zero production
    // callers (the STAGE-C.2b re-injection call sites died with the Dhan
    // live-WS lane; main.rs count-residuals + `confirm_replayed()` are
    // the retained coverage) and was deleted with its dead paging filter.
    // Rule file `ws-reinject-error-codes.md` retained as historical audit
    // (the C4-sweep house pattern); code string reverse-crossref
    // allowlisted.
    /// TICK-FLUSH-01: the off-thread tick ILP flush worker died (panic or a
    /// fatal return) and the supervisor respawned it — mirrors WS-SPILL-01
    /// (WAL writer) and WS-GAP-05 (pool supervisor). Self-healing: the
    /// respawn re-enters the loop with the SAME channels, so queued flush
    /// batches survive and the writer's `append` never sees `Disconnected`.
    /// B6 (2026-07-03): this worker is what keeps the blocking questdb ILP
    /// TCP flush OFF the tick-consumer thread. Severity::High (a flapping
    /// flush worker means QuestDB ILP or the host is degrading).
    ///
    /// **REVIVED 2026-08-21:** the original emit site died in the 2026-07-17
    /// sweep and this variant sat dormant. It is live again from a DIFFERENT
    /// off-thread tick-ILP worker — the tick spill drain supervisor
    /// (`tick_spill_replay::spawn_supervised_tick_spill_replay`). Same meaning,
    /// same severity; `path` and `reason` in the log line say which worker.
    TickFlush01WorkerRespawn,
    /// WAL-SUSPEND-01: a QuestDB table's WAL apply is SUSPENDED — the 60s
    /// `wal_tables()` probe (W2 PR#6, 2026-07-10, audit follow-up row 10)
    /// got a SUCCESSFUL response showing `suspended=true` for the table.
    /// ILP ingestion keeps ACKing rows into the table's WAL, but they
    /// silently stop becoming visible/durable-applied — the
    /// silent-data-visibility-loss class (post disk-full episode or WAL
    /// apply error). Edge-latched: ONE emit per (table, suspension
    /// episode); a merely-DOWN QuestDB never fires this (down ≠ suspended
    /// — BOOT-01/02 own that page). Severity::High; NEVER auto-triaged —
    /// the recovery action `ALTER TABLE <t> RESUME WAL` is an operator
    /// decision (auto-resume can replay into a still-broken disk).
    WalSuspend01TableSuspended,
    /// PROC-01: an OOM kill was detected — the cgroup-v2 `memory.events`
    /// `oom_kill` counter rose above the boot-time baseline. Some process in
    /// this cgroup (tickvault itself or a sidecar) was killed by the kernel
    /// OOM killer. Before this signal an OOM was only caught indirectly
    /// (process dies → systemd → market-hours-liveness page on a missing SLO),
    /// so an OOM-loop was indistinguishable from a panic-loop with zero OOM
    /// attribution. Severity::Critical — the host is out of memory.
    Proc01OomKillDetected,
    /// AUTH-GAP-03: token force-renewed on WebSocket wake.
    AuthGap03TokenForceRenewedOnWake,
    /// AUTH-GAP-04: the login TOTP/2FA secret was rotated externally
    /// (e.g. operator regenerated it via the dhan.co web UI without
    /// updating SSM). Token generation exhausts `TOTP_MAX_RETRIES` and
    /// returns a distinctly-typed failure instead of a generic auth
    /// error, so the operator is pointed at the exact SSM parameter to
    /// reconcile. Severity::Critical — auth is dead until the secret is
    /// fixed. AUTH-P11 (audit 2026-07-01).
    AuthGap04TotpRotatedExternally,
    /// AUTH-GAP-05: sustained mid-session token-invalid — the mid-session
    /// profile watchdog observed the consecutive-REAL-`/v2/profile`-failure
    /// threshold during market hours and forced exactly ONE token re-mint
    /// per failing episode via the existing renewal machinery
    /// (lock-before-mint honored fail-closed; ~125s Dhan mint cooldown
    /// honored; retry-once latch). Severity::High — the re-mint IS the
    /// self-remediation; the standing CRITICAL profile page covers the
    /// unrecovered case. (2026-07-06.)
    AuthGap05ForcedRemintTriggered,
    // C4 sweep (2026-07-15): AUTH-GAP-06 variant RETIRED — the fast-boot
    // cached-token validation module was deleted 2026-07-14 (operator Dhan
    // noise lock, dhan-rest-only-noise-lock-2026-07-14.md; "variant
    // retained until the C4 variant sweep" — this is that sweep).
    /// BOOT-01: slow-boot QuestDB readiness deadline approaching (>30s).
    Boot01QuestDbSlow,
    /// BOOT-02: boot deadline exceeded (>60s) — HALTING.
    Boot02DeadlineExceeded,
    /// BOOT-03: wall-clock skew vs trusted source exceeded threshold — HALTING.
    Boot03ClockSkewExceeded,
    // PR #5 (2026-05-19): AUDIT-01 variant RETIRED. phase2_audit_persistence.rs
    // deleted; the only ILP writer that could fire this code is gone.
    /// AUDIT-02: depth-rebalance audit row write failed.
    Audit02DepthRebalanceWriteFailed,
    /// AUDIT-03: WS reconnect audit row write failed.
    Audit03WsReconnectWriteFailed,
    /// AUDIT-04: boot audit row write failed.
    Audit04BootWriteFailed,
    /// AUDIT-05: selftest audit row write failed.
    Audit05SelftestWriteFailed,
    /// AUDIT-06: order audit row write failed.
    Audit06OrderWriteFailed,
    /// AUDIT-WS-01: `ws_event_audit` row write failed — a WebSocket lifecycle
    /// event (connect/disconnect/reconnect/sleep) could not be persisted to the
    /// forensic table. Supersedes the never-shipped AUDIT-03 ws_reconnect concept
    /// (this table covers ALL 6 WS event kinds, not just reconnect).
    AuditWs01EventWriteFailed,
    /// STORAGE-GAP-03: audit-table write failure (any table).
    StorageGap03AuditWriteFailed,
    /// STORAGE-GAP-04: S3 archive failure (partition upload).
    StorageGap04S3ArchiveFailed,
    /// STORAGE-GAP-05: disk pressure could NOT be relieved — the volume is at
    /// or above the high-water mark and every partition old enough to archive
    /// has already been archived (or could not be verified into S3, so it was
    /// correctly kept).
    ///
    /// Severity::Critical because the next state is a FULL volume, and a full
    /// volume stops every writer — ticks, candles, depth and audit alike. The
    /// failure is not "old data lingers", it is "today's capture stops".
    ///
    /// This code is the deliberate END of the automated response, not a step
    /// in it. The pressure loop will NOT delete anything further to save
    /// itself: the only partitions left are younger than the `MIN_HOT_DAYS`
    /// floor (still being written to, so a drop could lose a tick) or have no
    /// verified S3 copy. Both are data-loss trades, and the operator makes
    /// those, not the process. Remedy is theirs too: grow the gp3 volume
    /// (online, one command, never shrinkable) or reduce ingest scope.
    StorageGap05DiskPressureUnrelievable,
    /// SELFTEST-01: market-open self-test passed (informational positive ping).
    Selftest01Passed,
    /// SELFTEST-02: market-open self-test detected a Critical or Degraded
    /// failure — operator action required.
    Selftest02Failed,
    // C4 sweep (2026-07-15): SLO-01 / SLO-02 / SLO-03 variants RETIRED —
    // the 10s SLO evaluator/publisher was PARKED in PR-C2 (wave-3-d
    // banner: "pending either a Groww-scoped SLO re-design with a fresh
    // dated operator quote, or Phase C variant cleanup" — this is that
    // cleanup; the caller-less slo_score.rs contract stub + its bench
    // retired with them).

    // -----------------------------------------------------------------------
    // Wave 3 — Telegram dispatcher (Item 11)
    // -----------------------------------------------------------------------
    /// TELEGRAM-01: a Telegram event was dropped (queue full, send-after-retry
    /// failure, or coalescer overflow). Operator alerts MAY be missed.
    Telegram01Dropped,
    /// TELEGRAM-02: coalescer state inconsistency (drain failed mid-window;
    /// next drain self-recovers). Informational.
    Telegram02CoalescerStateInconsistency,
    /// TELEGRAM-03: episode live-edit machinery degraded (2026-07-07 UX
    /// overhaul) — snapshot store write failed, rehydrate hit corrupt JSON,
    /// or the edit-fallback ladder is storming. Delivery itself is
    /// unaffected (duplicate-over-drop ladder terminates at TELEGRAM-01);
    /// only the one-bubble-per-incident UX degrades.
    Telegram03EpisodeDegraded,

    // -----------------------------------------------------------------------
    // Dhan Trading API (DH-9xx)
    // -----------------------------------------------------------------------
    /// DH-901: Invalid auth — rotate token, retry once.
    Dh901InvalidAuth,
    /// DH-902: No API access — HALT + alert.
    Dh902NoApiAccess,
    /// DH-903: Account issue — HALT + alert.
    Dh903AccountIssue,
    /// DH-904: Rate limit — exponential backoff.
    Dh904RateLimit,
    /// DH-905: Input exception — never retry.
    Dh905InputException,
    /// DH-906: Order error — never retry.
    Dh906OrderError,
    /// DH-907: Data error — check params.
    Dh907DataError,
    /// DH-908: Internal server error — retry with backoff.
    Dh908InternalServerError,
    /// DH-909: Network error — retry with backoff.
    Dh909NetworkError,
    /// DH-910: Other Dhan error — log + alert.
    Dh910Other,

    // -----------------------------------------------------------------------
    // Dhan Data API (8xx)
    // -----------------------------------------------------------------------
    /// 800: Data API internal server error.
    Data800InternalServerError,
    /// 804: Instruments exceed per-connection limit.
    Data804InstrumentsExceedLimit,
    /// 805: Too many requests/connections — STOP ALL 60s.
    Data805TooManyConnections,
    /// 806: Data APIs not subscribed.
    Data806NotSubscribed,
    /// 807: Access token expired — trigger refresh.
    Data807TokenExpired,
    /// 808: Authentication failed.
    Data808AuthFailed,
    /// 809: Access token invalid.
    Data809TokenInvalid,
    /// 810: Client ID invalid.
    Data810ClientIdInvalid,
    /// 811: Invalid expiry date.
    Data811InvalidExpiry,
    /// 812: Invalid date format.
    Data812InvalidDateFormat,
    /// 813: Invalid SecurityId.
    Data813InvalidSecurityId,
    /// 814: Invalid request.
    Data814InvalidRequest,

    /// ORDER-READY-01 — a live order was refused by the order-readiness gate:
    /// fail-closed on never-probed / stale / invalid profile / token headroom /
    /// OMS halt. Pre-live plumbing while `dry_run` is hardcoded true — the
    /// refusal IS the protection; unreachable in prod today (WS-GAP-10 /
    /// DHAN-LANE-03 class of fail-closed gate). Severity::High.
    OrderReady01GateRefused,

    // VOLUME-MONO-01 (`Volume01MonotonicityBreach`) RETIRED 2026-10-22 (plan
    // item 62, operator Quote 34): its only emitter, the volume leaderboard's
    // monotonicity gate, was deleted with `top_volume`. The runbook keeps the
    // code string as history (crossref REVERSE_CHECK_ALLOWLIST).
    // PR #5 (2026-05-19): PHASE2-READY-01 variant RETIRED. The 09:13:01 IST
    // pre-flight readiness check is deleted alongside the Phase 2 dispatcher
    // chain under operator-locked 4-IDX_I LOCKED_UNIVERSE.
    /// Wave 5 Item 13 — boot-time prev-close routing assertion failed.
    /// The subscription plan contains an instrument whose `(segment,
    /// feed_mode)` pair cannot deliver previous-day close per the
    /// per-segment routing matrix in `live-market-feed.md`:
    /// IDX_I → Ticker (prev close arrives via standalone code 6),
    /// NSE_EQ → Quote/Full (bytes 38-41 / 50-53 of the Quote/Full
    /// packet), NSE_FNO/BSE_FNO → Full (bytes 50-53). Severity::Critical
    /// — halts boot rather than starting a pipeline that loses
    /// prev_close for half the universe.
    PrevClose03BootRoutingAssertion,
    /// PREVCLOSE-04: F2 boot-time `PrevDayCache` loader could not
    /// populate the cache. Either the QuestDB `previous_close` table
    /// is empty (fresh deployment, no prior trading session) or the
    /// SELECT failed outright. The cascade seal-time pct stamping
    /// (PR #520 / F1) falls back to `0.0` for the 3 % fields per the
    /// `compute_*_pct` div-by-zero policy until the next boot
    /// succeeds in reading `previous_close`. Severity::Medium —
    /// degraded but not catastrophic; ratchet for visibility, not
    /// boot-halt.
    PrevClose04CacheEmptyAtBoot,

    // -----------------------------------------------------------------------
    // Wave 6 — Multi-TF aggregator + direct-flush + rehydrate
    // (`.claude/plans/active-plan-aggregator-direct-flush-rehydrate.md` PR1)
    // -----------------------------------------------------------------------
    /// AGGREGATOR-DROP-01: a sealed candle was dropped after the ring
    /// buffer (`SEAL_BUFFER_CAPACITY`), the disk spill, AND the NDJSON
    /// DLQ all refused the row. The only silent-data-loss path for the
    /// aggregator. Severity::Critical — by definition the host is OOM
    /// AND out of disk AND `data/dlq/` unwritable.
    AggregatorDrop01,
    /// AGGREGATOR-STALL-01: the frame-drain task waited at least
    /// `SEAL_INLINE_WAIT_PAGE_MS` on a stalled disk while writing a refused
    /// sealed candle itself (the escalation queue was full or its thread
    /// had died). NOT a loss: the candle reached disk. What stalled is the
    /// socket read. Severity::Critical — the operator chose, 2026-09-27, to
    /// accept the wait and make it loud (noise-lock §2.7).
    AggregatorStall01InlineWait,
    /// AGGREGATOR-LATE-01: a tick arrived after its 1-minute bucket
    /// already sealed. Discarded with `error!` + counter (NOT silently
    /// merged across buckets — that would shift data across
    /// timestamps). Severity::High — typically clock drift or slow
    /// consumer.
    AggregatorLate01,
    /// AGGREGATOR-LAG-01: the candle aggregator's tick-broadcast receiver
    /// returned `Lagged(n)` — it fell so far behind the ~52s
    /// tick broadcast buffer (since removed) that the broadcast dropped `n`
    /// ticks from ITS view. The dropped ticks are NOT lost from the
    /// `ticks` table (a separate, lossless+ordered consumer) — only the
    /// derived candles for that window may under-count. Was a silent
    /// counter bump; now `error!` + counter so the operator sees the
    /// (very rare, >52s-stall-class) incident and can rebuild the
    /// affected candle window from the lossless `ticks` table (the
    /// 15:31 IST post-market 1m cross-verify pinpoints the minutes).
    /// Severity::High. Tick ROUTING and ORDER are untouched.
    AggregatorLag01TickLagDropped,
    /// AGGREGATOR-SEAL-01: seal-time ILP write to one of the 9
    /// `candles_*_shadow` tables failed; the row was caught by the
    /// ring buffer. Severity::Medium — data is buffered, not lost.
    /// Also covers the H11 precursor fix at
    /// `crates/storage/src/candle_persistence.rs::flush_buffer`.
    AggregatorSeal01IlpFailed,
    /// AGGREGATOR-HB-01: per-minute seal-burst heartbeat emitted after
    /// each minute boundary completes. Severity::Info — positive
    /// false-OK-avoidance signal per `audit-findings-2026-04-17.md`
    /// Rule 11.
    AggregatorHb01Heartbeat,
    /// BOUNDARY-01: boundary timer detected one or more skipped minute
    /// boundaries (OS scheduler preemption, clock slew, slow consumer)
    /// and walked forward sealing each missed bucket from the in-cell
    /// state. Severity::Medium — late but correct. Repeated firing
    /// within a minute window indicates wall-clock instability;
    /// escalate to BOOT-03 territory.
    Boundary01CatchupSeal,
    /// RESILIENCE-01: another `tickvault` process holds the SSM
    /// dual-instance lock for this client-id. Two processes running
    /// against the same Dhan account fight over static-IP enforcement
    /// and fragment the WebSocket connection budget. Boot HALTS until
    /// the other instance shuts down (or its 90 s TTL expires after
    /// a hard crash). Severity::Critical.
    Resilience01DualInstanceDetected,
    /// RESILIENCE-03: a Dhan `generateAccessToken` mint was REFUSED
    /// because this process no longer holds the SSM dual-instance lock
    /// (the heartbeat observed a peer taking ownership, or shutdown
    /// released it). Dhan enforces one active token at a time — minting
    /// while a peer owns the session would invalidate the peer's JWT
    /// and start a cross-host mint ping-pong (coexistence audit
    /// 2026-07-04). Fail-closed refusal, loud, never silent.
    /// Severity::Critical.
    Resilience03MintRefusedLockNotHeld,
    /// RESOURCE-01: open file-descriptor count crossed the early-warning
    /// threshold (default 80% of `LimitNOFILE`). A leaked WS / QuestDB
    /// socket can exhaust the fd table with zero signal until `connect()`
    /// starts failing; this monitor pages BEFORE that. Severity::High.
    /// BP-08 (audit 2026-07-01).
    Resource01FdCountHigh,
    /// RESOURCE-02: process resident memory (VmRSS) crossed the
    /// early-warning threshold (default 80% of the cgroup memory limit).
    /// Distinct from the host-aggregate `mem_used_high` alarm — this is
    /// the tickvault process itself approaching its cgroup ceiling before
    /// the OOM killer fires. Severity::High. BP-08 (audit 2026-07-01).
    Resource02ResidentMemoryHigh,
    /// RESOURCE-03: spill-directory free space dropped below the
    /// early-warning percent-of-total threshold (default 20% free). A
    /// process-level percent view distinct from the host `disk_used_high`
    /// aggregate, so a fast-filling spill dir is caught before the zero-
    /// loss chain is at risk. Severity::High. BP-08 (audit 2026-07-01).
    Resource03SpillFreeLow,
    /// ORPHAN-POSITION-01: at 15:25:00 IST the orphan-position
    /// watchdog observed one or more open positions (`net_qty != 0`)
    /// in the account. Strategy is intraday option-buying — NO
    /// overnight positions allowed. Severity::Critical. In Phase 0
    /// (dry-run) the watchdog logs + audits + Telegrams; in Phase 1+
    /// it cancels Super Order legs and places market exits before
    /// the 15:30 IST close.
    OrphanPosition01Detected,
    /// BAR-MISMATCH-01: at 09:16:05 IST the post-open cross-check
    /// fetched Dhan REST `/v2/charts/intraday` for the 09:15 1m bar
    /// across all 222 SIDs and found at least one bar whose OHLCV
    /// disagreed with our `candles_1m_shadow` row outside the
    /// `PRICE_TOLERANCE_RUPEES` (0.01) tolerance. The mismatched bars
    /// were CORRECTED — Dhan's authoritative values written to
    /// `candles_1m_shadow` + `historical_candles` (mirror) + audit
    /// row in `bar_correction_audit`. Severity::Critical so the
    /// operator sees the correction summary before the strategy gate
    /// opens.
    BarMismatch01CorrectedFromHistorical,
    /// BAR-MISMATCH-02: 09:16:05 IST cross-check completed but with
    /// fewer than `MIN_COMPARED_COUNT_FOR_PASS` (200/222) Dhan REST
    /// responses. Cross-check is INCONCLUSIVE — strategy gate stays
    /// CLOSED for the trading day. Operator must inspect Dhan REST
    /// health + manually authorize trading. Severity::Critical.
    BarMismatch02CrossCheckInconclusive,
    /// BAR-MISMATCH-03: 09:16:05 IST cross-check HARD-FAILED (auth
    /// error, network failure, all 222 REST fetches errored). Strategy
    /// gate stays CLOSED. Operator must intervene. Severity::Critical.
    BarMismatch03CrossCheckFailed,

    // C4 sweep (2026-07-15, Dhan live-WS retirement): INSTR-FETCH-01..04 +
    // NTM-CONSTITUENCY-01 variants RETIRED — the daily-universe fetch chain
    // (CSV downloader/parser, universe build, NTM constituency) was deleted
    // in Phase C3 (#1569; operator Q3 2026-07-13: "hereafter no Dhan
    // instrument download/parsing"). CROSS-VERIFY-1M-01/-02 variants
    // RETIRED — the 15:31 IST cross-verify module was deleted in C3 (no
    // Dhan live side to compare); its `cross_verify_1m_audit` table + CSVs
    // stay (forensic). Rule-file retirement banners carry the history.

    // Tick-conservation retirement (2026-07-18, dead-WS sweep follow-up):
    // TICK-CONSERVE-01 variant RETIRED — the daily 15:40 IST audit's every
    // input died with the dead tick chain (stage-2 sweep #1631: no live WAL
    // frame writer, no processor outcome counters, nothing writes `ticks`),
    // so every run could only record `partial`. The audit modules were
    // deleted; the `tick_conservation_audit` TABLE is retained (SEBI 5y,
    // never dropped). Rule-file retirement banner:
    // tick-conservation-audit-error-codes.md.

    // C4 sweep (2026-07-15): REST-CANARY-01 variant RETIRED — the canary
    // module + both spawn sites + its CloudWatch entry were deleted
    // 2026-07-14 (operator Dhan noise lock,
    // dhan-rest-only-noise-lock-2026-07-14.md; "variant retained until the
    // C4 variant sweep" — this is that sweep). The retained spot-1m +
    // option-chain legs self-detect a dead Dhan REST surface via their own
    // escalation edges.

    // -----------------------------------------------------------------------
    // OPTION-CHAIN-01..08 REMOVED 2026-06-28 along with the entire
    // option_chain REST subsystem (operator directive 2026-06-28 — "drop the
    // option chain entire implementations and its table also"). The subsystem
    // was disabled since 2026-06-02 with no live consumer. (PR-C 2026-05-26:
    // CROSS-VERIFY-01..04 stubs were retired earlier.)
    // -----------------------------------------------------------------------

    // -----------------------------------------------------------------------
    // PR #2.5 (AWS-lifecycle 14-PR sequence): Day OHLC tracker for IDX_I
    // indices. Stays with Ticker mode subscription (Dhan ignores Quote/Full
    // for IDX_I per documented restriction). Uses pre-market finalised close
    // as the 09:15:00 IST open price; tracks day high/low/close from LTP
    // stream. Volume intentionally NOT tracked (Dhan historical has none
    // for indices; BRUTEX doesn't use it).
    //
    // See:
    // - crates/trading/src/in_mem/day_ohlc_tracker.rs
    // - docs/error-runbooks/index-day-ohlc-tracker-error-codes.md
    // -----------------------------------------------------------------------
    /// INDEX-OHLC-02: daily reset at IST midnight failed for one or more
    /// SIDs (e.g., parking_lot mutex panic, tracker handle dropped).
    /// Day high/low/close carry over to next trading day — incorrect.
    /// Severity::High. Operator inspects + manually resets via REST or
    /// restart.
    IndexOhlc02DailyResetFailed,

    /// FEED-STALL-01 (2026-06-30) — a live-feed sidecar was ALIVE but streaming
    /// NOTHING across its whole subscribed universe for longer than the stall
    /// threshold during market hours (the silently-closed NATS socket that left
    /// the Groww feed dead at 10:31 IST and never recovering). The FEED-AGNOSTIC
    /// supervisor stall-watchdog killed + relaunched the sidecar so it re-auths +
    /// re-subscribes. NOT auto-triage-safe: a stall restart is a real recovery
    /// action the operator must see (and a flapping restart STORM, escalated with
    /// the rapid-restart count, points at a persistent provider-side reject).
    /// Severity::High.
    FeedStall01SidecarRestarted,
    /// FEED-SUPERVISOR-01 (2026-06-30) — a feed sidecar SUPERVISOR task itself
    /// died (panic / unexpected return) and the respawning wrapper (WS-GAP-05
    /// pattern) re-spawned it so the stall-watchdog can never die silently. The
    /// feed is briefly unsupervised between death and respawn; the relaunch loop
    /// resumes on respawn. Severity::High (a supervisor that keeps dying points at
    /// a real bug), auto-triage-safe (the respawn already self-healed).
    FeedSupervisor01Respawned,
    /// FEED-REJECT-01 (2026-07-09) — a live-feed sidecar opened an
    /// operator-actionable reject/error episode (the once-per-child alert edge
    /// that fires the fixed-wording Telegram), and the supervisor captured a
    /// BOUNDED (≤160 chars), secret-redacted SIGNATURE of the triggering
    /// sidecar diagnostic line into the coded error stream. Closes the
    /// 2026-07-09 all-day reject-loop blindness: the Telegram wording is fixed
    /// per class (10-commandments correct), so without this code the operator
    /// (and triage) could not query errors.jsonl / CloudWatch for WHY the loop
    /// repeats. Severity::High, auto-triage-safe (visibility only — the
    /// restart/backoff machinery already owns recovery).
    FeedReject01SidecarErrorDetail,
    /// HTTP-CLIENT-01 (C2 2026-07-03) — `reqwest::ClientBuilder::build()`
    /// failed (TLS backend init / resolver init / fd exhaustion). Previously
    /// 8 storage sites fell back to `Client::new()`, which PANICS on the
    /// exact same failure conditions — a silent tokio-task death (the
    /// suspected mechanism behind the 2026-07-03 10:35 IST SLO-publisher
    /// death during a 1.13M-frame storm). Now a typed error degrades the
    /// single probe/write and the site logs + counts
    /// (`tv_http_client_build_failed_total{site}`), never the process.
    /// Severity::High, auto-triage-safe (the degrade already happened; the
    /// operator inspects the fd/resolver pressure — cross-check
    /// RESOURCE-01).
    HttpClient01BuildFailed,
    /// GROWW-SCALE-02 (§34 auto-scale, 2026-07-03) — ALL active Groww
    /// GROWW-SCALE-03 (§34 auto-scale, 2026-07-03) — the fail-closed shard
    /// GROWW-SCALE-04 (§34 auto-scale, 2026-07-03) — a `groww_scale_audit`
    /// GROWW-SCALE-05 (Session-B fix, operator go 2026-07-04) — the Groww
    /// GROWW-NATIVE-01 (PR-R1 shadow client, 2026-07-04) — the native-Rust
    /// GROWW-NATIVE-02 (PR-R1 shadow client, 2026-07-04) — the per-session
    /// GROWW-NATIVE-03 (PR-R1 shadow client, 2026-07-04) — a NATS frame or
    /// GROWW-NATIVE-04 (PR-R1 shadow client, 2026-07-04) — the shadow NDJSON
    /// FUTIDX-01 (§36 2026-07-08; §36.7 all monthly expiries 2026-07-10) —
    /// the index-future selection degraded on one feed: a whole underlying
    /// (no FUT rows / all expiries past / unparsable expiry / monthly serial
    /// flood) or a single month (ambiguous duplicate expiry / candidate
    /// flood at that expiry — the payload's `expiry` field names it). That
    /// feed runs WITHOUT that future (or that month) for the day — degrade,
    /// never HALT; the spot universe is unaffected. Severity::High,
    /// auto-triage-safe (the degrade already happened; operator inspects the
    /// day's master CSV + the alias-drift evidence payload at leisure).
    Futidx01SelectionDegraded,
    /// FUTIDX-02 (§36 2026-07-08; §36.7 expiry-SET parity 2026-07-10) — the
    /// boot-time cross-feed comparator found the Dhan and Groww builds chose
    /// DIVERGENT expiry sets in a comparable month (nearest differs, a hole,
    /// or one-sided presence) for an index-future underlying (a pure
    /// far-suffix depth difference is an info-level note, never this code).
    /// Both feeds STAY LIVE
    /// (visibility, never a halt); cross-feed rows for that underlying are
    /// not comparable that day. One vendor's master is stale/divergent —
    /// operator compares the two masters' FUT rows and records a dated note.
    /// Severity::High.
    Futidx02CrossFeedExpiryMismatch,
    /// SCOREBOARD-01 (dual-feed scoreboard PR-A, 2026-07-10) — the daily
    /// 15:45 IST Dhan-vs-Groww scoreboard aggregation was DEGRADED: a
    /// QuestDB `/exec` read failed (sentinels recorded, never fabricated
    /// zeros), the `feed_scoreboard_daily` / `feed_episode_audit` ILP write
    /// was rejected, the boot-time process-death reconciliation could not
    /// read/write, or the same-day `ws_event_audit` drop counter shows the
    /// episode source under-counted. Best-effort forensic aggregate
    /// (AUDIT-WS-01 / GROWW-MASTER-01 class) — the live feeds, tick capture
    /// and trading are NEVER affected; DEDUP-idempotent re-runs
    /// (`TICKVAULT_SCOREBOARD_NOW`) backfill the day. Severity::Medium,
    /// auto-triage-safe.
    Scoreboard01AggregationDegraded,
    /// DHAN-LIVE-XVERIFY-01 — the daily Dhan live-vs-REST cross-verification
    /// run degraded: an HTTP client build failure, an `/exec` query failure or
    /// truncation, an audit-flush failure, or a run past its wall-clock
    /// budget. Read-only over `candles_1m` and the REST tape; writes only its
    /// own audit tables, so the live feed and tick capture are NEVER affected.
    ///
    /// Retired 2026-09-16 with the sockets-only directive, RESTORED 2026-09-24
    /// (`no-rest-except-live-feed-2026-06-27.md` §12.15): it is the only
    /// external check on the captured candles, and the daily S3 archive now
    /// waits for its verdict. A degraded or blind run never renders as a
    /// pass. Severity::High, auto-triage-safe.
    DhanLiveXverify01RunDegraded,
    /// TICK-CONSERVE-01 — the daily tick conservation check (plan item K4,
    /// 2026-10-26) found that the `ticks` rows QuestDB holds for today do not
    /// match the rows this process accepted for persistence, after the rows
    /// already counted as dropped, spilled or deferred to the WAL replay.
    /// Restored (retired 2026-07-18, when nothing wrote `ticks`): the Dhan
    /// live lane writes `ticks` again. Log only (no filter, alarm or page).
    /// Severity::High; never auto-triaged (a data verdict the operator judges).
    TickConserve01DailyMismatch,
    /// EXPIRY-SCOPE-01 — an option contract outside the current expiry of its
    /// underlying was found (owner 2026-10-28: "add the daily expiry check").
    /// Two emitters: the contract attach, which REFUSES such a contract before
    /// it is subscribed, and the after-close check over today's `candles_1m`,
    /// which writes the `expiry_scope_audit` row. Log only (no filter, alarm
    /// or page). Severity::High; never auto-triaged (a scope verdict the
    /// operator judges).
    ExpiryScope01OffExpiry,
    // SPOT1M-01 RETIRED 2026-09-16 with the per-minute spot-1m REST fetch.
    // SPOT1M-02 below SURVIVES — its remaining emitter is the per-contract
    // 1m leg, not the spot leg.
    /// SPOT1M-02 (per-minute REST pipeline PR-2, 2026-07-12) — a per-minute
    /// REST persist leg failed (ensure-DDL non-2xx / unreachable, ILP append
    /// rejected, or the ILP-over-HTTP flush refused by the server ACK).
    /// Best-effort forensic write: the caller continues, rows stay buffered
    /// where possible, and re-appends are DEDUP-idempotent.
    /// Severity::High, auto-triage-safe.
    ///
    /// ⚠ CORRECTED 2026-09-16 — this docblock named `spot_1m_rest` as the
    /// subject, and that leg is GONE (the operator's sockets-only directive
    /// removed the per-minute Dhan spot-1m and option-chain pulls). The code
    /// SURVIVES because a DIFFERENT leg still emits it: the per-contract 1m
    /// writer, `crates/storage/src/option_contract_1m_rest_persistence.rs`,
    /// which reuses SPOT1M-02 rather than owning a code of its own.
    ///
    /// ⚠ AND THAT REUSE IS WHY THIS VARIANT NEARLY DIED BY MISTAKE. Its four
    /// surviving emit sites write the literal `code = "SPOT1M-02"`, never
    /// `ErrorCode::Spot1m02PersistFailed.code_str()`, so a grep for the
    /// VARIANT NAME returns zero hits outside this file and reads exactly
    /// like the ten codes retired beside it. Only a grep for the CODE STRING
    /// separates them. Same shape as the const-identifier trap this
    /// repository has recorded twice: a name-based search answers a question
    /// about names, not about reachability.
    Spot1m02PersistFailed,

    // -----------------------------------------------------------------------
    // Operator 2026-07-13: daily timeframe-consistency verifier.
    // "how will you guarantee that all our defined timeframes internally are
    // correct — how do you identify whether any miscalculation or data
    // issues" → at 15:40 IST every trading day, recompute every sealed
    // higher-TF candle (2m..4h, both feeds) from its stored candles_1m
    // constituents and compare exactly (integer-paise OHLC, exact i64
    // volume). Dhan verifies TODAY; Groww verifies the PREVIOUS trading
    // day (no close-time force-seal — its tails seal at IST midnight).
    // See tf-consistency-error-codes.md.
    // -----------------------------------------------------------------------
    /// TF-VERIFY-01: the daily timeframe-consistency verifier found ≥1
    /// paging finding for a (feed, date) pass — a higher-TF candle
    /// disagrees with its recomputed-from-1m value (`mismatch`), a stored
    /// TF row is missing where 1m data exists (`missing_tf_row`), a TF row
    /// exists over zero 1m rows (`no_1m_coverage`), a stored TF ts is off
    /// the 09:15-anchored grid (`off_grid_ts`), or duplicate rows share a
    /// DEDUP key (`duplicate_key`). ONE coalesced emission per (feed, date)
    /// pass, never per-row. Severity::High, auto-triage NO
    /// (severity-independent override — a TF-definition verdict is an
    /// operator data-integrity judgment, the Futidx02 precedent).
    TfVerify01MismatchFound,
    /// TF-VERIFY-02: the daily timeframe-consistency run DEGRADED — HTTP
    /// client build failure, QuestDB unreachable, discovery failure, a
    /// per-SID query failure, a LIMIT-hit truncation tripwire, an audit
    /// flush failure (pending rows discarded — poisoned-buffer defense),
    /// or the 900s wall-clock budget exceeded (`stage` names the leg).
    /// Severity::High, auto-triage-safe (the next trading day re-runs
    /// automatically; forced reruns are DEDUP-idempotent).
    TfVerify02RunDegraded,
    /// FEED-GAP-01 (Groww hardening PR-3, 2026-07-14) — the feed GAP-EPISODE
    /// forensics machinery DEGRADED: the tracker could not persist an
    /// OPEN/CLOSE row to the `feed_gap_audit` table (ensure-DDL / ILP append /
    /// flush), or the 15:45 IST scoreboard dangling-close sweep failed
    /// (`stage` names the leg). ANNOTATION ONLY — never on the feed recovery
    /// path or the tick hot path; the Telegram episode bubble still fires and
    /// re-appends are DEDUP-idempotent (`ts, trading_date_ist, feed, start_ts,
    /// outcome`). Telegram-episode-only delivery per the operator-approved
    /// 2026-07-14 default (no CloudWatch filter). Severity::Medium,
    /// auto-triage-safe.
    FeedGap01EpisodeDegraded,
    /// FOLD-01 (REST-era multi-TF candle derivation, operator directive
    /// 2026-07-16) — a leg of the bar-fold candle writer DEGRADED: the boot
    /// catch-up / dirty-day refold `/exec` query or parse failed
    /// (`stage="catchup_query"` / `"catchup_parse"` — incl. the LIMIT
    /// truncation tripwire and a segment-allowlist refusal), a sealed
    /// bucket could not be handed to the seal-writer channel or a
    /// confirmed-bar handoff was dropped (`stage="seal_send"`), or the
    /// supervised fold task died and was respawned
    /// (`stage="task_respawn"`). Every degrade is RE-DERIVABLE: the
    /// `candles_*` DEDUP key (`ts, security_id, segment, feed`) makes the
    /// dirty-day refold and the next boot's catch-up idempotent repairs —
    /// no market data is lost (the `spot_1m_rest` source rows stand).
    /// Cold path only; log-sink-only delivery (no CloudWatch filter — see
    /// the runbook's delivery-boundary paragraph). Severity::High,
    /// auto-triage-safe (the degrade already happened; catch-up/refold
    /// self-heal — the operator inspects).
    RestCandleFold01Degraded,
    /// RAMSTORE-01 (RAM residency stores, operator directive 2026-07-16 —
    /// PR-2 of the data-completeness build) — a leg of the RAM residency
    /// machinery DEGRADED: the chain day-store boot rehydrate `/exec` query
    /// or parse failed (`stage="rehydrate_query"` / `"rehydrate_parse"` /
    /// `"rehydrate_truncated"` — the LIMIT tripwire), a published chain
    /// snapshot exceeded the per-minute row cap and was truncated loudly
    /// (`stage="chain_truncated"`), a stale older-day chain publish was
    /// dropped (`stage="day_drop"`), a store install was refused
    /// (`stage="install"`), or the supervised stats/rehydrate task died and
    /// was respawned (`stage="task_respawn"`). Every degrade is
    /// RE-DERIVABLE: QuestDB remains the durable truth (`candles_*` +
    /// `option_chain_1m` DEDUP rows stand) and the next boot re-fills RAM
    /// via PR-1's catch-up + the bounded chain rehydrate — no market data
    /// is ever lost from a RAM degrade. Cold path only; log-sink-only
    /// delivery (no CloudWatch filter — see the runbook's delivery-boundary
    /// paragraph). Severity::High, auto-triage-safe (the degrade already
    /// happened; rehydrate/live-fill self-heal — the operator inspects).
    RamStore01Degraded,
    /// ORDER-EVT-01 (full-fidelity order/position push-event capture,
    /// design 2026-07-18) — a persist leg of the `order_update_events` /
    /// `position_update_events` forensic writers DEGRADED: the boot-time
    /// ensure-DDL client build or DDL failed (`stage="ensure_client_build"`
    /// / `"ensure_ddl"` — the HTTP-CLIENT-01-class duplicate-row window
    /// until a later ensure succeeds), an ILP append was rejected
    /// (`stage="append"`), the ILP-over-HTTP flush was refused by the
    /// per-request server ACK (`stage="flush"` — pending rows DISCARDED,
    /// the poisoned-buffer defense), or a producer's bounded-sink send was
    /// refused (`stage="sink_drop"` — the event's capture row is LOST,
    /// counted; the push read loops are never blocked). Best-effort
    /// forensics: a degrade loses capture rows for the window ONLY — the
    /// 11-field decision seam, the order_audit path, and the push
    /// transports are unaffected. Cold path only; log-sink-only delivery
    /// (no CloudWatch filter, no Telegram — the noise-lock posture; see
    /// the runbook's delivery-boundary paragraph). Severity::High,
    /// auto-triage-safe (the degrade already happened; DEDUP-idempotent
    /// re-appends and the next event self-heal — the operator inspects).
    OrderEvt01PersistFailed,
    /// ORDER-EVT-02 — an order-update frame PARSED but decoded HOLLOW: the
    /// core identity fields (`order_no`, `status`, `security_id`) all came
    /// out empty while the frame itself was well-formed JSON with a `Data`
    /// object. `OrderUpdate` carries `#[serde(default)]` on EVERY field, so
    /// a key-name mismatch — a Dhan schema change, an undocumented message
    /// shape, a super-order leg frame — produces a full struct of defaults
    /// and NO error. Found live 2026-08-25: ten captured rows whose only
    /// populated fields were `ref_ltp`, `tick_size`, `mkt_type`,
    /// `multiplier`, `good_till_days_date` and `algo_ord_no`, with the
    /// operator's manual super order nowhere in them.
    ///
    /// This code exists because the raw frame was DISCARDED at parse time,
    /// so the failure was undiagnosable after the fact. The emit carries a
    /// BOUNDED, client-id-redacted excerpt of the raw JSON precisely so the
    /// next occurrence can be read rather than guessed at. Cold path only;
    /// log-sink-only delivery (no CloudWatch filter, no Telegram — the
    /// 2026-07-14 Dhan noise-lock posture, whose 4-item family is
    /// unchanged). Severity::High, auto-triage-safe: nothing is retried,
    /// the row is still captured, and the operator reads the excerpt.
    ///
    /// `stage = "typed_parse_failed"` (added 2026-10-01, R4) is the opposite
    /// case: the frame carries the order envelope but the typed parse
    /// REFUSED it (a field changed type). That event is DROPPED, not captured
    /// hollow, and is counted on `tv_order_update_frames_dropped_total`
    /// `{reason="unparseable_order"}`; the log is throttled to powers of two.
    OrderEvt02DecodedHollow,
    /// ORDER-PNL-01 — per-leg option P&L persistence degraded (the
    /// `stage` field names the failing leg).
    OrderPnl01PersistFailed,

    // -----------------------------------------------------------------------
    // 🔷 DHAN exit-order execution layer (Cluster B, 2026-07-14).
    // Default-off behind FOUR independent locks (config default-off, no
    // reachable live path, hardcoded dry_run, build-failing ratchet guard).
    // Both codes are LOG-SINK-ONLY (no error_code_alerts map entry, no
    // paging-list edit — the 2026-07-14 Dhan noise lock posture).
    // See dhan-exit-order-lockout-2026-07-14.md.
    // -----------------------------------------------------------------------
    /// EXIT-ORDER-01: an exit engine call degraded — a validation refusal
    /// on a dispatched command, a Dhan API error on a super/forever/sliced
    /// order, an ENTRY_LEG cancel refused post-fill (the naked-position
    /// race U4 — never exercised), or a slicing response anomaly.
    /// Severity::High, auto-triage-safe (the dispatched command already
    /// refused/degraded loudly; the operator inspects the correlation-id
    /// forensic log line).
    ExitOrder01ExecutionDegraded,
    /// EXIT-VERIFY-01: the MPP verify ladder exhausted with a degraded
    /// verdict — `PendingAtLimit` (MARKET→LIMIT auto-conversion resting on
    /// the book past the deadline — orders.md rule 18; NEVER assumed
    /// filled), a partial fill at budget (`needs_reconciliation` set — the
    /// remainder is never silently forgotten), or an `Unknown` unparsable
    /// status (fail-closed). Severity::High, auto-triage-safe (the order
    /// stays tracked; reconcile + the caller's policy own the follow-up).
    ExitVerify01Degraded,

    // -----------------------------------------------------------------------
    // Cadence scheduler (operator directive 2026-07-14) — RETIRED 2026-09-16.
    // CADENCE-01/02/03/05 ceased to exist with `crates/core/src/cadence/`,
    // deleted under the operator's sockets-only directive. CADENCE-04 was
    // already variant-less before this change (its NotificationEvent and emit
    // arm went with the Groww retirement, 2026-08-21).
    // -----------------------------------------------------------------------

    // ------------------------------------------------------------------
    // LAMBDA-* — the AWS Lambda operations family (2026-09-05)
    //
    // `crates/aws-lambdas` was never scanned by `error_code_tag_guard`,
    // which walked a hardcoded six-name crate list against an eight-crate
    // workspace. MEASURED on the day this family landed: 44 production
    // `error!` sites, exactly ONE carrying a `code =` field. They sit in
    // `start_watchdog.rs` (boots the prod box each morning),
    // `budget_killswitch.rs` and `hard_stop_guard.rs` (which can STOP it),
    // and `telegram_webhook.rs` (how the operator is reached) — so these
    // were failures in the paging machinery that could not themselves page,
    // because every CloudWatch metric filter matches on `$.code`.
    //
    // NINE codes for 43 sites, grouped by OPERATOR ACTION rather than by
    // call site: every site inside a group has the same remedy, and the
    // detail that differs (which API, which action, which alarm) already
    // rides as a structured field on the existing `error!`.
    //
    // All NINE are deliberately Severity::Medium, and that is forced rather
    // than chosen: `error_code_alarm_coverage_guard` fails the build for a
    // new High/Critical code that has neither a CloudWatch alarm nor an
    // entry on a shrink-only exemption ratchet. A new alarm costs money
    // against a measured margin to the automatic STOP_EC2_INSTANCES line
    // and needs a dated operator quote, and padding a shrink-only ratchet
    // is exactly what that ratchet exists to prevent. Medium touches
    // neither guard, so this family costs $0.00.
    //
    // HONEST CONSEQUENCE, stated rather than buried: Medium makes these 43
    // failures countable and greppable BY CODE. It does not make them page
    // anyone. Promoting any of them to a paging severity is a separate,
    // operator-gated change.
    /// LAMBDA-START-01: the prod box is not in the state the schedule says
    /// it should be — not running when it should be, still running past the
    /// stop time, launched late, or running with an unreadable launch time.
    /// This is a statement about the BOX, not about our automation.
    /// Severity::Medium.
    LambdaStart01BoxNotRunning,
    /// LAMBDA-START-02: our own start/stop self-heal failed — `StartInstances`
    /// or `StopInstances` returned an error, including an availability-zone
    /// capacity refusal that no retry can satisfy. Distinct from
    /// LAMBDA-START-01 because the remedy differs: there the box is wrong,
    /// here the thing that fixes the box is broken. Severity::Medium.
    LambdaStart02SelfHealFailed,
    /// LAMBDA-AWS-01: a READ-ONLY AWS call failed (`DescribeInstances`,
    /// `GetMetricData`, `GetParameter`). The check that depended on it is
    /// degraded; nothing was changed. Severity::Medium.
    LambdaAws01ReadCallFailed,
    /// LAMBDA-AWS-02: a MUTATING AWS call failed (`StopInstances`,
    /// `DisableRule`, `PutMetricData`, alarm state/action changes, workflow
    /// dispatch). Split from LAMBDA-AWS-01 because a failed write can leave
    /// the box or an alarm in an unintended state, while a failed read only
    /// blinds a check. Severity::Medium.
    LambdaAws02WriteCallFailed,
    /// LAMBDA-CONFIG-01: a required environment variable is empty, so the
    /// Lambda cannot do its job at all. This is a deploy/terraform defect,
    /// not a runtime one — the same input will fail on every invocation
    /// until the environment is fixed. Severity::Medium.
    LambdaConfig01RequiredEnvMissing,
    /// LAMBDA-NOTIFY-01: the operator could not be reached — an SNS publish,
    /// a Telegram POST, a message relay, or the credential read that
    /// precedes them failed. The condition that prompted the notification
    /// still stands and is now unreported. Severity::Medium.
    LambdaNotify01OperatorUnreachable,
    /// LAMBDA-PORTAL-01: an operator-control-portal action failed. The
    /// operator asked for something and did not get it; the portal response
    /// carries which action. Severity::Medium.
    LambdaPortal01ActionFailed,
    /// LAMBDA-PROV-01: the deploy-provenance comparison was skipped because
    /// a sha is unknown, so `tv-<env>-binary-sha-stale` cannot fire. This is
    /// the blindness recorded in `dhan-rest-only-noise-lock-2026-07-14.md`
    /// §2.3q made greppable by code. Severity::Medium.
    LambdaProv01ShaUnknown,
    /// LAMBDA-MINT-01: the Dhan access-token mint failed, so every consumer
    /// keeps serving the previously published token until the next run.
    /// Deliberately NOT DH-901: that code is the in-app token CONSUMER's
    /// failure and carries its own alarm, and conflating producer with
    /// consumer would make an existing alarm fire for a different component.
    /// Severity::Medium.
    LambdaMint01TokenMintFailed,
    // -----------------------------------------------------------------------
    // Audit M3 (2026-10-06): the last uncoded `error!` lines outside the
    // frozen indicator/strategy area. Each had no fitting code, or its only
    // fitting code pages (RISK-GAP-03, WS-SPILL-02 match on any line). Every
    // one is Medium ON PURPOSE, the LAMBDA-* precedent: a High or Critical
    // code makes `error_code_alarm_coverage_guard` demand a new CloudWatch
    // alarm (a new page, which the Dhan noise lock forbids without a dated
    // quote) or an entry on a shrink-only exemption list. No metric filter
    // matches any of them, so coding them adds no page. Where the condition
    // already pages, it is through an EXISTING alarm named in the runbook.
    // Runbook: docs/error-runbooks/audit-m3-error-codes.md.
    // -----------------------------------------------------------------------
    /// WS-SPILL-03: the durable frame WAL could not be opened at boot, so
    /// boot halts (`process::exit(1)`) rather than run without the zero-loss
    /// floor. The halt itself is paged by the existing boot-heartbeat and
    /// market-hours liveness alarms (the process never publishes
    /// `tv_boot_completed`); this line names WHY. Severity::Medium.
    WsSpill03WalInitFailed,
    /// WS-SPILL-04: a WAL segment could not be read at boot replay and was
    /// skipped. Replay does not delete it (it is staged with the other read
    /// segments); its frames are not re-folded, and the next segment is
    /// marked as following a gap. The event already pages through the
    /// existing `durable-floor-breach` alarm on
    /// `tv_wal_replay_corrupted_segments_total`; WS-SPILL-02 (a frame the
    /// writer dropped) would have added a second page for the same event and
    /// blurred what that code means.
    /// Severity::Medium.
    WsSpill04SegmentUnreadable,
    /// PROC-03: the process panicked (the panic hook). Under the release
    /// profile's `panic = "abort"` the process then dies and systemd
    /// restarts it. No alarm pages on a single panic that restarts within
    /// about five minutes; only a restart loop or a 5+ minute outage between
    /// 09:20 and 15:35 IST trips the liveness alarm (corrected 2026-10-11).
    /// This line carries the location, payload and the WAL abort-drain
    /// result. (PROC-02 is reserved for the container restart loop.)
    /// Severity::Medium.
    Proc03Panicked,
    /// API-SERVER-01: the HTTP API server (`axum::serve`) returned an error
    /// and stopped serving. The trading lanes keep running; `/health`,
    /// `/api/*` and the MCP read paths are unreachable until a restart.
    /// Severity::Medium.
    ApiServer01Exited,
    /// TICK-GAP-01: the per-instrument tick-gap tracker saw an instrument go
    /// silent past the error threshold (`source = "instrument_gap"`,
    /// edge-latched per instrument), or opened a backfill window after a
    /// WebSocket reconnect (`source = "reconnect_backfill_window"`), or found
    /// an instrument with no tick for 10 minutes on its 30 s stale scan
    /// (`source = "stale_ltp"`, coded 2026-10-20). Not
    /// RISK-GAP-03, whose filter pages on every line: a per-instrument page
    /// for an illiquid option is noise. Dormant today (the tracker has no
    /// production tick producer). Severity::Medium.
    TickGap01TrackerGap,
    /// PIPELINE-LAG-01: the trading pipeline's tick-broadcast receiver fell
    /// behind and the broadcast skipped at least
    /// `TRADING_PIPELINE_LAG_ERROR_THRESHOLD` ticks in one receive, so
    /// signals for those ticks were not evaluated. The ticks themselves are
    /// still captured (the WAL and the candle fold are separate consumers).
    /// Dormant today (the trading pipeline has no production spawn site).
    /// Severity::Medium.
    PipelineLag01TicksSkipped,
    /// CAS-CAPTURE-01 (Wave-19B, SEBI CAS 2.0 / DhanHQ v2.6 CAS Live Feed):
    /// Closing Auction Session capture degraded — Socket-0 CAS overlay tripped
    /// the 804 safety breaker, CAS cohort empty/unreadable, CAS DDL/ILP/DLQ
    /// error, or non-finite CAS payload dropped (`stage` names the leg).
    /// Log-sink-only (no CloudWatch filter, no Telegram page). Severity::Medium;
    /// `is_auto_triage_safe() == false` (operator investigates broker/plan/wire
    /// cause).
    CasCapture01Anomaly,
}

impl ErrorCode {
    /// Returns the canonical code string used in logs + rule documentation.
    ///
    /// The strings here must match the codes used in `.claude/rules/*.md`
    /// verbatim — the cross-ref integration test enforces this.
    #[must_use]
    pub const fn code_str(self) -> &'static str {
        match self {
            // Instrument P0 — PR #6b (2026-05-19): I-P0-01/02/04/05/06 retired
            Self::InstrumentP0ExpiryAtGate4 => "I-P0-03",
            // Instrument P1 — PR #6a (2026-05-19): I-P1-01 / I-P1-02 / I-P1-03 retired
            Self::InstrumentP1CompoundDedupKey => "I-P1-05",
            Self::InstrumentP1SegmentInTickDedup => "I-P1-06",
            Self::InstrumentP1SingleRowLifecycle => "I-P1-08",
            Self::InstrumentP1CrossSegmentCollision => "I-P1-11",
            // Instrument P2
            Self::InstrumentP2TradingDayGuard => "I-P2-02",
            // GAP-NET / GAP-SEC
            Self::GapNetIpMonitor => "GAP-NET-01",
            Self::GapSecApiAuth => "GAP-SEC-01",
            // OMS
            Self::OmsGapStateMachine => "OMS-GAP-01",
            Self::OmsGapReconciliation => "OMS-GAP-02",
            Self::OmsGapCircuitBreaker => "OMS-GAP-03",
            Self::OmsGapRateLimit => "OMS-GAP-04",
            Self::OmsGapIdempotency => "OMS-GAP-05",
            Self::OmsGapDryRunSafety => "OMS-GAP-06",
            // WebSocket
            Self::WsGapDisconnectClassification => "WS-GAP-01",
            Self::WsGapSubscriptionBatching => "WS-GAP-02",
            Self::WsGapConnectionState => "WS-GAP-03",
            // Risk
            Self::RiskGapPreTrade => "RISK-GAP-01",
            Self::RiskGapPositionPnl => "RISK-GAP-02",
            Self::RiskGapTickGap => "RISK-GAP-03",
            // Auth
            Self::AuthGapTokenExpiry => "AUTH-GAP-01",
            Self::AuthGapDisconnectTokenMap => "AUTH-GAP-02",
            // Storage
            Self::StorageGapTickDedupSegment => "STORAGE-GAP-01",
            Self::StorageGapF32F64Precision => "STORAGE-GAP-02",
            // Wave 1 (PR #393)
            Self::HotPath01SyncFsFailed => "HOT-PATH-01",
            Self::HotPath02WriterQueueDrop => "HOT-PATH-02",
            Self::HotPath03ReaderPinNotApplied => "HOT-PATH-03",
            Self::HotPath04TelemetryNotStarted => "HOT-PATH-04",
            Self::HotPathStall01 => "HOT-PATH-STALL-01",
            Self::ClockSkew01OffsetOverOneMs => "CLOCK-SKEW-01",
            Self::NetRtt01HandshakeCheckFailed => "NET-RTT-01",
            Self::DhanFeedTime01TradeTimesWrong => "DHAN-FEED-TIME-01",
            Self::DhanLtt01CorrectionChanged => "DHAN-LTT-01",
            Self::DhanLtt02RecordUnsettled => "DHAN-LTT-02",
            Self::LiveFill01ReportFailed => "LIVE-FILL-01",
            Self::LiveFill02FillOutsideWorstCase => "LIVE-FILL-02",
            Self::TickSpill01FileQuarantined => "TICK-SPILL-01",
            Self::DrainHold01NotWritten => "DRAIN-HOLD-01",
            // PR #5 (2026-05-19): PHASE2-01 / PHASE2-02 retired.
            Self::PrevClose01IlpFailed => "PREVCLOSE-01",
            Self::PrevClose02FirstSeenInconsistency => "PREVCLOSE-02",
            // Phase 4b cleanup (2026-05-05): MOVERS-01/02/03 retired.
            Self::PrevOi01CacheEmptyAtBoot => "PREVOI-01",
            // Wave 2
            Self::WsGap04PostCloseSleep => "WS-GAP-04",
            Self::WsGap10OrderUpdateOutage => "WS-GAP-10",
            Self::DiskWatcher01Respawned => "DISK-WATCHER-01",
            Self::WsSpill01WriterRespawn => "WS-SPILL-01",
            Self::WsSpill02FrameDropped => "WS-SPILL-02",
            Self::TickFlush01WorkerRespawn => "TICK-FLUSH-01",
            Self::WalSuspend01TableSuspended => "WAL-SUSPEND-01",
            Self::Proc01OomKillDetected => "PROC-01",
            Self::AuthGap03TokenForceRenewedOnWake => "AUTH-GAP-03",
            Self::AuthGap04TotpRotatedExternally => "AUTH-GAP-04",
            Self::AuthGap05ForcedRemintTriggered => "AUTH-GAP-05",
            Self::Boot01QuestDbSlow => "BOOT-01",
            Self::Boot02DeadlineExceeded => "BOOT-02",
            Self::Boot03ClockSkewExceeded => "BOOT-03",
            // PR #5 (2026-05-19): AUDIT-01 retired with phase2_audit_persistence.rs.
            Self::Audit02DepthRebalanceWriteFailed => "AUDIT-02",
            Self::Audit03WsReconnectWriteFailed => "AUDIT-03",
            Self::Audit04BootWriteFailed => "AUDIT-04",
            Self::Audit05SelftestWriteFailed => "AUDIT-05",
            Self::Audit06OrderWriteFailed => "AUDIT-06",
            Self::AuditWs01EventWriteFailed => "AUDIT-WS-01",
            Self::StorageGap03AuditWriteFailed => "STORAGE-GAP-03",
            Self::StorageGap04S3ArchiveFailed => "STORAGE-GAP-04",
            Self::StorageGap05DiskPressureUnrelievable => "STORAGE-GAP-05",
            // Wave 3 — Telegram dispatcher (Item 11)
            Self::Telegram01Dropped => "TELEGRAM-01",
            Self::Telegram02CoalescerStateInconsistency => "TELEGRAM-02",
            Self::Telegram03EpisodeDegraded => "TELEGRAM-03",
            // Wave 3-C — market-open self-test (Item 12)
            Self::Selftest01Passed => "SELFTEST-01",
            Self::Selftest02Failed => "SELFTEST-02",
            // Wave 3-D — composite real-time guarantee score (Item 13)
            // Dhan Trading API
            Self::Dh901InvalidAuth => "DH-901",
            Self::Dh902NoApiAccess => "DH-902",
            Self::Dh903AccountIssue => "DH-903",
            Self::Dh904RateLimit => "DH-904",
            Self::Dh905InputException => "DH-905",
            Self::Dh906OrderError => "DH-906",
            Self::Dh907DataError => "DH-907",
            Self::Dh908InternalServerError => "DH-908",
            Self::Dh909NetworkError => "DH-909",
            Self::Dh910Other => "DH-910",
            // Data API
            Self::Data800InternalServerError => "DATA-800",
            Self::Data804InstrumentsExceedLimit => "DATA-804",
            Self::Data805TooManyConnections => "DATA-805",
            Self::Data806NotSubscribed => "DATA-806",
            Self::Data807TokenExpired => "DATA-807",
            Self::Data808AuthFailed => "DATA-808",
            Self::Data809TokenInvalid => "DATA-809",
            Self::Data810ClientIdInvalid => "DATA-810",
            Self::Data811InvalidExpiry => "DATA-811",
            Self::Data812InvalidDateFormat => "DATA-812",
            Self::Data813InvalidSecurityId => "DATA-813",
            Self::Data814InvalidRequest => "DATA-814",
            // Cluster F (2026-07-14) — order-readiness gate
            Self::OrderReady01GateRefused => "ORDER-READY-01",
            // Wave 5 Item 13 — prev-close routing
            Self::PrevClose03BootRoutingAssertion => "PREVCLOSE-03",
            // F2 (Wave-5 #504e follow-up) — PrevDayCache boot loader
            Self::PrevClose04CacheEmptyAtBoot => "PREVCLOSE-04",
            // PR #5 (2026-05-19): PHASE2-READY-01 retired with phase2_readiness_check.
            // Wave 6 — Multi-TF aggregator
            Self::AggregatorDrop01 => "AGGREGATOR-DROP-01",
            Self::AggregatorStall01InlineWait => "AGGREGATOR-STALL-01",
            Self::AggregatorLate01 => "AGGREGATOR-LATE-01",
            Self::AggregatorLag01TickLagDropped => "AGGREGATOR-LAG-01",
            Self::AggregatorSeal01IlpFailed => "AGGREGATOR-SEAL-01",
            Self::AggregatorHb01Heartbeat => "AGGREGATOR-HB-01",
            Self::Boundary01CatchupSeal => "BOUNDARY-01",
            Self::Resilience01DualInstanceDetected => "RESILIENCE-01",
            Self::Resilience03MintRefusedLockNotHeld => "RESILIENCE-03",
            Self::Resource01FdCountHigh => "RESOURCE-01",
            Self::Resource02ResidentMemoryHigh => "RESOURCE-02",
            Self::Resource03SpillFreeLow => "RESOURCE-03",
            Self::OrphanPosition01Detected => "ORPHAN-POSITION-01",
            Self::BarMismatch01CorrectedFromHistorical => "BAR-MISMATCH-01",
            Self::BarMismatch02CrossCheckInconclusive => "BAR-MISMATCH-02",
            Self::BarMismatch03CrossCheckFailed => "BAR-MISMATCH-03",
            // Operator 2026-06-02: post-market 1-minute cross-verification
            // DHAN-REST-400 (2026-06-10): scheduled REST-health canary
            // Day OHLC tracker for IDX_I
            Self::IndexOhlc02DailyResetFailed => "INDEX-OHLC-02",
            // Boot-time previous-day OHLCV fetch (PR4 2026-06-01)
            // D2b — runtime Dhan-lane cold-start FSM (2026-06-26)
            // PR-A (2026-06-28): Groww shared-master persist
            Self::FeedStall01SidecarRestarted => "FEED-STALL-01",
            Self::FeedSupervisor01Respawned => "FEED-SUPERVISOR-01",
            // 2026-07-09: bounded sidecar reject-cause signature surfacing
            Self::FeedReject01SidecarErrorDetail => "FEED-REJECT-01",
            // C2 (2026-07-03): panic-free reqwest client construction
            Self::HttpClient01BuildFailed => "HTTP-CLIENT-01",
            // §34 (2026-07-03): Groww multi-connection auto-scale ladder
            // PR-R1 (2026-07-04): Groww native-Rust shadow client
            Self::Futidx01SelectionDegraded => "FUTIDX-01",
            Self::Futidx02CrossFeedExpiryMismatch => "FUTIDX-02",
            // Dual-feed scoreboard PR-A (2026-07-10)
            Self::Scoreboard01AggregationDegraded => "SCOREBOARD-01",
            Self::DhanLiveXverify01RunDegraded => "DHAN-LIVE-XVERIFY-01",
            Self::TickConserve01DailyMismatch => "TICK-CONSERVE-01",
            Self::ExpiryScope01OffExpiry => "EXPIRY-SCOPE-01",
            // Per-minute REST pipeline (operator grant 2026-07-12).
            Self::Spot1m02PersistFailed => "SPOT1M-02",
            // Daily timeframe-consistency verifier (operator 2026-07-13)
            Self::TfVerify01MismatchFound => "TF-VERIFY-01",
            Self::TfVerify02RunDegraded => "TF-VERIFY-02",
            // Feed gap-episode forensics (Groww hardening PR-3, 2026-07-14)
            Self::FeedGap01EpisodeDegraded => "FEED-GAP-01",
            // REST-era multi-TF candle derivation (operator 2026-07-16)
            Self::RestCandleFold01Degraded => "FOLD-01",
            // RAM residency stores (operator 2026-07-16, PR-2)
            Self::RamStore01Degraded => "RAMSTORE-01",
            Self::OrderEvt01PersistFailed => "ORDER-EVT-01",
            Self::OrderEvt02DecodedHollow => "ORDER-EVT-02",
            Self::OrderPnl01PersistFailed => "ORDER-PNL-01",
            Self::ExitOrder01ExecutionDegraded => "EXIT-ORDER-01",
            Self::ExitVerify01Degraded => "EXIT-VERIFY-01",
            // Groww Portfolio area contract stubs (§39.3, 2026-07-14)
            // Groww Smart Orders (GTT/OCO) fan-out contract stubs
            // (2026-07-15)
            // Groww pre-trade margin surface (§39.3 area slot #4, 2026-07-15)
            // Groww orders shared contracts (PR-A0, 2026-07-15)
            // Groww order/position push channel (Stage A, 2026-07-16)
            // RETIRED 2026-09-16 with the per-minute Dhan market-data REST legs.
            Self::LambdaStart01BoxNotRunning => "LAMBDA-START-01",
            Self::LambdaStart02SelfHealFailed => "LAMBDA-START-02",
            Self::LambdaAws01ReadCallFailed => "LAMBDA-AWS-01",
            Self::LambdaAws02WriteCallFailed => "LAMBDA-AWS-02",
            Self::LambdaConfig01RequiredEnvMissing => "LAMBDA-CONFIG-01",
            Self::LambdaNotify01OperatorUnreachable => "LAMBDA-NOTIFY-01",
            Self::LambdaPortal01ActionFailed => "LAMBDA-PORTAL-01",
            Self::LambdaProv01ShaUnknown => "LAMBDA-PROV-01",
            Self::LambdaMint01TokenMintFailed => "LAMBDA-MINT-01",
            // Audit M3 (2026-10-06)
            Self::WsSpill03WalInitFailed => "WS-SPILL-03",
            Self::WsSpill04SegmentUnreadable => "WS-SPILL-04",
            Self::Proc03Panicked => "PROC-03",
            Self::ApiServer01Exited => "API-SERVER-01",
            Self::TickGap01TrackerGap => "TICK-GAP-01",
            Self::PipelineLag01TicksSkipped => "PIPELINE-LAG-01",
            Self::CasCapture01Anomaly => "CAS-CAPTURE-01",
        }
    }

    /// Returns the severity this code should carry when emitted.
    #[must_use]
    pub const fn severity(self) -> Severity {
        match self {
            // Critical: auth / account / global connection cap
            Self::Dh901InvalidAuth
            | Self::Dh902NoApiAccess
            | Self::Dh903AccountIssue
            | Self::Data805TooManyConnections
            | Self::Data808AuthFailed
            | Self::Data809TokenInvalid
            | Self::Data810ClientIdInvalid
            | Self::AuthGapTokenExpiry
            | Self::AuthGapDisconnectTokenMap
            | Self::OmsGapCircuitBreaker
            | Self::OmsGapDryRunSafety
            | Self::Boot02DeadlineExceeded
            | Self::Boot03ClockSkewExceeded
            | Self::Selftest02Failed
            | Self::PrevClose03BootRoutingAssertion
            | Self::AggregatorDrop01
            | Self::AggregatorStall01InlineWait
            | Self::Resilience01DualInstanceDetected
            | Self::Resilience03MintRefusedLockNotHeld
            | Self::OrphanPosition01Detected
            | Self::BarMismatch01CorrectedFromHistorical
            | Self::BarMismatch02CrossCheckInconclusive
            | Self::BarMismatch03CrossCheckFailed
            // AUTH-P11 (2026-07-01) — TOTP secret rotated externally; auth is
            // dead until the SSM secret is reconciled (Critical, not auto-triage).
            | Self::AuthGap04TotpRotatedExternally
            // WS-SPILL-02 — durable frame dropped (writer dead at append instant)
            | Self::WsSpill02FrameDropped
            // PROC-01 — OOM kill detected (host out of memory)
            | Self::Proc01OomKillDetected
            // GROWW-SCALE-03 — shard disjointness/coverage contract violated
            // (a cutter/ladder bug; ladder step HALTs fail-closed)
            // GROWW-SCALE-05 (Session-B 2026-07-04) — dual scale-fleet
            // instance detected / lock unprovable: fleet spawn refused
            // fail-closed; operator must pick the winning host.
            // STORAGE-GAP-05 (feed-hardening Item 5, 2026-08-19): the volume
            // is above high water and retention has nothing left it is
            // ALLOWED to reclaim. The next state is a full disk, which stops
            // every writer — so this is the loud end of the automated
            // response, and Critical is never auto-triaged (blanket rule).
            | Self::StorageGap05DiskPressureUnrelievable => Severity::Critical,
            // Info: positive-ping / lifecycle confirmations
            Self::Selftest01Passed
            | Self::AggregatorHb01Heartbeat => Severity::Info,
            // High: regulatory / order / risk / rate-limit
            Self::Dh904RateLimit
            | Self::Dh905InputException
            | Self::Dh906OrderError
            | Self::OmsGapStateMachine
            | Self::OmsGapReconciliation
            | Self::OmsGapRateLimit
            | Self::OmsGapIdempotency
            | Self::RiskGapPreTrade
            | Self::RiskGapPositionPnl
            | Self::InstrumentP0ExpiryAtGate4
            | Self::Data807TokenExpired
            // ORDER-READY-01 (2026-07-14): High, not Critical — the refusal IS
            // the protection (no live order is sent), the path is unreachable
            // today (dry_run hardcoded true), and it self-heals on the next OK
            // profile probe. Same class as WS-GAP-10 / DHAN-LANE-03.
            | Self::OrderReady01GateRefused
            | Self::Boot01QuestDbSlow
            | Self::AggregatorLate01
            | Self::AggregatorLag01TickLagDropped
            // PR #2.5 — INDEX-OHLC-02 is High (carry-over wrong but recoverable)
            | Self::IndexOhlc02DailyResetFailed
            // WS-GAP-10 — order confirmations feed down in-market; the loop
            // self-retries but the operator must see it (2026-07-06 incident)
            | Self::WsGap10OrderUpdateOutage
            // WS-SPILL-01 — WAL writer respawned (flapping writer = disk dying)
            | Self::WsSpill01WriterRespawn
            // TICK-FLUSH-01 — off-thread tick flush worker respawned (B6);
            // flapping = QuestDB ILP / host degrading
            | Self::TickFlush01WorkerRespawn
            // WAL-SUSPEND-01 — a table's WAL apply is suspended (W2 PR#6):
            // silent data-visibility loss until the operator RESUMEs WAL.
            // High, not Critical: the rows are durably in the table's WAL
            // (apply resumes them) — staleness + disk growth, not
            // permanent loss; but operator action IS required.
            | Self::WalSuspend01TableSuspended
            // FEED-STALL-01 / FEED-SUPERVISOR-01 (2026-06-30) — the feed-agnostic
            // stall-watchdog killed+relaunched a silently-stalled sidecar, or the
            // supervisor task itself was respawned. High (a real recovery action
            // the operator must see; a flapping restart STORM points at a
            // persistent provider-side reject).
            | Self::FeedStall01SidecarRestarted
            | Self::FeedSupervisor01Respawned
            // FEED-REJECT-01 (2026-07-09) — a sidecar reject/error episode
            // opened; the coded line carries the bounded cause signature the
            // operator needs to triage a recurring reject loop. High: it
            // accompanies the HIGH GrowwSidecarRejected Telegram page.
            | Self::FeedReject01SidecarErrorDetail
            // BP-08 (2026-07-01) — fd / RSS / spill-free early-warning
            // monitors: page at 80% so the operator acts before exhaustion.
            | Self::Resource01FdCountHigh
            | Self::Resource02ResidentMemoryHigh
            | Self::Resource03SpillFreeLow
            // HTTP-CLIENT-01 (C2 2026-07-03) — a failed client build means the
            // host is under TLS/resolver/fd pressure; the site already
            // degraded gracefully, but the operator must see it (High).
            | Self::HttpClient01BuildFailed
            // AUTH-GAP-05 (2026-07-06) — sustained mid-session token-invalid
            // forced a re-mint. High: the re-mint IS the self-remediation
            // (auto-triage safe); the existing CRITICAL profile page covers
            // the unrecovered case.
            | Self::AuthGap05ForcedRemintTriggered
            // GROWW-SCALE-01/02 (§34 2026-07-03) — the auto-scale ladder
            // rolled back a failed rung / halved on fleet-wide failure. The
            // auto-correction already applied; the operator must see every
            // rollback (a repeat at the same rung = the discovered
            // server-side cap).
            // SPOT1M-02 (operator grant 2026-07-12) — the per-minute REST
            // persist leg failed. High: the operator must see a failing
            // exchange-record write; never a halt — re-appends are
            // DEDUP-idempotent. SPOT1M-01 and CHAIN-01..04 retired
            // 2026-09-16 with the legs that emitted them.
            | Self::Spot1m02PersistFailed => Severity::High,
            // FUTIDX-01/02 (§36 2026-07-08) — per-underlying selection degrade
            // / cross-feed expiry divergence. Loud (Telegram High), never a
            // halt; the spot universe + both live feeds are unaffected.
            Self::Futidx01SelectionDegraded | Self::Futidx02CrossFeedExpiryMismatch => {
                Severity::High
            }
            // TICK-SPILL-01: rescued ticks are on disk and unreplayable until
            // someone looks. High because the spill tier IS the loss guarantee.
            Self::TickSpill01FileQuarantined => Severity::High,
            // DRAIN-HOLD-01: the box may stop with work left; the work stays on
            // disk and is done the next evening.
            Self::DrainHold01NotWritten => Severity::Medium,
            // HOT-PATH-04: the stall page and the stage gauges are dark for
            // this process; this failure alone does not establish capture loss.
            Self::HotPath04TelemetryNotStarted => Severity::Medium,
            Self::HotPathStall01 => Severity::High,
            // CLOCK-SKEW-01 pages (noise-lock §2.22): signal and order times
            // read from a clock off by more than 1 ms for five minutes.
            Self::ClockSkew01OffsetOverOneMs => Severity::High,
            // NET-RTT-01: a measurement row is missing or failed; log-only.
            Self::NetRtt01HandshakeCheckFailed => Severity::Low,
            Self::DhanFeedTime01TradeTimesWrong => Severity::High,
            Self::DhanLtt01CorrectionChanged => Severity::Low,
            Self::DhanLtt02RecordUnsettled => Severity::Medium,
            // LIVE-FILL-01: a step of the daily report failed; files kept, log-only.
            Self::LiveFill01ReportFailed => Severity::Medium,
            // LIVE-FILL-02: a paper fill outside the re-priced worst case; log-only.
            Self::LiveFill02FillOutsideWorstCase => Severity::High,
            // TF-VERIFY-01/02 (operator 2026-07-13) — the daily
            // timeframe-consistency verifier found a TF-vs-1m divergence /
            // ran degraded. High: operator eyes required on every occurrence
            // (a divergence questions the higher-TF candle store; a degraded
            // run could not vouch for it); never a halt — the live candle
            // pipeline is untouched and reruns are DEDUP-idempotent.
            Self::TfVerify01MismatchFound | Self::TfVerify02RunDegraded => Severity::High,
            // FOLD-01 (REST-era candle derivation, operator 2026-07-16) —
            // a fold leg degraded (catch-up query/parse, seal handoff, task
            // respawn). High: operator eyes required — a silent fold degrade
            // would starve the candles_* tables the operator demanded; never
            // a halt (cold path; refold/catch-up are DEDUP-idempotent
            // repairs and spot_1m_rest source rows stand). LOG-SINK-ONLY.
            Self::RestCandleFold01Degraded => Severity::High,
            // RAMSTORE-01 (RAM residency stores, operator 2026-07-16 PR-2)
            // — a RAM-store leg degraded (chain rehydrate query/parse,
            // row-cap truncation, stale-day drop, task respawn). High:
            // operator eyes required — a silently-thin RAM store would
            // undermine the operator's "believe it is in RAM" demand; never
            // a halt (cold path; QuestDB stays the durable truth and the
            // next boot re-fills). LOG-SINK-ONLY.
            Self::RamStore01Degraded => Severity::High,
            Self::OrderEvt01PersistFailed | Self::OrderEvt02DecodedHollow => Severity::High,
            Self::OrderPnl01PersistFailed => Severity::High,
            // EXIT-ORDER-01 / EXIT-VERIFY-01 (Cluster B, 2026-07-14) — the
            // exit-order layer degraded / the MPP verify ladder exhausted
            // without a clean fill. High: operator eyes on every occurrence
            // (an unverified exit is open exposure); never a halt — the
            // order stays tracked and reconcile owns the follow-up. Both
            // LOG-SINK-ONLY (no pager entry — 2026-07-14 Dhan noise lock).
            Self::ExitOrder01ExecutionDegraded | Self::ExitVerify01Degraded => Severity::High,
            // Medium: data pipeline correctness
            // PR #6b (2026-05-19): I-P0-01/02/04/05 retired with their modules.
            Self::InstrumentP1CrossSegmentCollision
            | Self::InstrumentP1SegmentInTickDedup
            | Self::InstrumentP1CompoundDedupKey
            | Self::InstrumentP1SingleRowLifecycle
            | Self::WsGapDisconnectClassification
            | Self::WsGapSubscriptionBatching
            | Self::WsGapConnectionState
            | Self::RiskGapTickGap
            | Self::StorageGapTickDedupSegment
            | Self::StorageGapF32F64Precision
            | Self::GapNetIpMonitor
            | Self::GapSecApiAuth
            | Self::Dh907DataError
            | Self::Dh908InternalServerError
            | Self::Dh909NetworkError
            | Self::Data800InternalServerError
            | Self::Data804InstrumentsExceedLimit
            | Self::Data806NotSubscribed
            | Self::Data811InvalidExpiry
            | Self::Data812InvalidDateFormat
            | Self::Data813InvalidSecurityId
            | Self::Data814InvalidRequest
            | Self::HotPath01SyncFsFailed
            | Self::PrevClose01IlpFailed
            | Self::PrevClose02FirstSeenInconsistency
            | Self::PrevOi01CacheEmptyAtBoot
            | Self::PrevClose04CacheEmptyAtBoot
            | Self::Audit02DepthRebalanceWriteFailed
            | Self::Audit03WsReconnectWriteFailed
            | Self::Audit04BootWriteFailed
            | Self::Audit05SelftestWriteFailed
            | Self::Audit06OrderWriteFailed
            | Self::AuditWs01EventWriteFailed
            | Self::StorageGap03AuditWriteFailed
            | Self::StorageGap04S3ArchiveFailed
            | Self::Telegram01Dropped
            | Self::AggregatorSeal01IlpFailed
            | Self::Boundary01CatchupSeal
            // GROWW-MASTER-01 (PR-A 2026-06-28): best-effort cold-path master
            // write failed; feed + ticks unaffected, next boot re-runs. Medium.
            // GROWW-SCALE-04 (§34 2026-07-03): best-effort groww_scale_audit
            // row write failed; ladder continues on in-memory state. Medium.
            // GROWW-NATIVE-01..04 (PR-R1 2026-07-04): shadow-only validation
            // client — failures lose comparison data for the window, never
            // production capture. Medium so the operator sees sustained
            // rates without paging on every live-probe reject.
            // SCOREBOARD-01 (2026-07-10): best-effort daily forensic
            // aggregate degraded; feeds/capture/trading unaffected, the
            // DEDUP-idempotent re-run backfills. Medium.
            | Self::Scoreboard01AggregationDegraded => Severity::Medium,
            // DHAN-LIVE-XVERIFY-01 — the only external check on the captured
            // candles ran degraded or blind. Loud (High), never a halt.
            Self::DhanLiveXverify01RunDegraded => Severity::High,
            // TICK-CONSERVE-01 (K4, 2026-10-26): today's `ticks` rows do not
            // reconcile with the rows accepted for persistence. High, log only.
            Self::TickConserve01DailyMismatch => Severity::High,
            // EXPIRY-SCOPE-01 (2026-10-28): a contract outside its underlying's
            // current expiry was refused or stored. High, log only.
            Self::ExpiryScope01OffExpiry => Severity::High,
            // FEED-GAP-01 (2026-07-14): gap-episode forensics degraded —
            // annotation-only side record; capture/recovery unaffected. Medium.
            Self::FeedGap01EpisodeDegraded => Severity::Medium,
            // CADENCE-04 (operator 2026-07-20): a cross_fill_audit
            // forensics write/read failure — best-effort record only; the
            // CADENCE-01 signal + counters still carry the event. Medium.

            // LAMBDA-* (2026-09-05): the AWS Lambda operations family.
            // ALL NINE are Medium, and that is FORCED, not chosen — see the
            // block comment at the variants. A High or Critical code here
            // makes `error_code_alarm_coverage_guard` demand either a new
            // CloudWatch alarm (money, against a measured margin, needing a
            // dated operator quote) or an entry on a shrink-only exemption
            // ratchet. Medium touches neither, so this family costs nothing.
            Self::LambdaStart01BoxNotRunning
            | Self::LambdaStart02SelfHealFailed
            | Self::LambdaAws01ReadCallFailed
            | Self::LambdaAws02WriteCallFailed
            | Self::LambdaConfig01RequiredEnvMissing
            | Self::LambdaNotify01OperatorUnreachable
            | Self::LambdaPortal01ActionFailed
            | Self::LambdaProv01ShaUnknown
            | Self::LambdaMint01TokenMintFailed => Severity::Medium,
            // Audit M3 (2026-10-06): Medium for the same forced reason as
            // LAMBDA-* above — no new alarm, no shrink-only exemption entry.
            // See the block comment at the variants.
            Self::WsSpill03WalInitFailed
            | Self::WsSpill04SegmentUnreadable
            | Self::Proc03Panicked
            | Self::ApiServer01Exited
            | Self::TickGap01TrackerGap
            | Self::PipelineLag01TicksSkipped
            | Self::CasCapture01Anomaly => Severity::Medium,
            // Low: trading-day / Dhan other
            // PR #6a (2026-05-19): I-P1-01 (DailyScheduler) + I-P1-02 (DeltaFieldCoverage) retired
            Self::InstrumentP2TradingDayGuard
            | Self::Dh910Other
            | Self::HotPath02WriterQueueDrop
            | Self::HotPath03ReaderPinNotApplied
            | Self::WsGap04PostCloseSleep
            | Self::DiskWatcher01Respawned
            | Self::AuthGap03TokenForceRenewedOnWake
            | Self::Telegram02CoalescerStateInconsistency
            // TELEGRAM-03 (2026-07-07): episode UX degradation only — the
            // never-drop delivery ladder is untouched, so Low.
            | Self::Telegram03EpisodeDegraded => Severity::Low,
        }
    }

    /// Returns the canonical runbook path inside the repo (relative) that
    /// documents how to triage this error.
    ///
    /// Returning a path rather than a URL makes this usable by Claude Code
    /// sessions that don't necessarily have HTTP egress.
    #[must_use]
    pub const fn runbook_path(self) -> &'static str {
        match self {
            // PR #6b (2026-05-19): I-P0-01/02/04/05/06 retired with their modules.
            Self::InstrumentP0ExpiryAtGate4
            // PR #6a (2026-05-19): I-P1-01 / I-P1-02 / I-P1-03 retired
            | Self::InstrumentP1CompoundDedupKey
            | Self::InstrumentP1SegmentInTickDedup
            | Self::InstrumentP1SingleRowLifecycle
            | Self::InstrumentP1CrossSegmentCollision
            | Self::InstrumentP2TradingDayGuard
            | Self::GapNetIpMonitor
            | Self::GapSecApiAuth
            | Self::OmsGapStateMachine
            | Self::OmsGapReconciliation
            | Self::OmsGapCircuitBreaker
            | Self::OmsGapRateLimit
            | Self::OmsGapIdempotency
            | Self::OmsGapDryRunSafety
            | Self::WsGapDisconnectClassification
            | Self::WsGapSubscriptionBatching
            | Self::WsGapConnectionState
            | Self::RiskGapPreTrade
            | Self::RiskGapPositionPnl
            | Self::RiskGapTickGap
            | Self::AuthGapTokenExpiry
            | Self::AuthGapDisconnectTokenMap
            | Self::StorageGapTickDedupSegment
            | Self::StorageGapF32F64Precision => ".claude/rules/project/gap-enforcement.md",
            Self::TickSpill01FileQuarantined => {
                "docs/error-runbooks/tick-spill-replay-error-codes.md"
            }
            Self::DrainHold01NotWritten => "docs/error-runbooks/drain-hold-error-codes.md",
            Self::HotPath01SyncFsFailed
            | Self::HotPath02WriterQueueDrop
            | Self::HotPath03ReaderPinNotApplied
            | Self::HotPath04TelemetryNotStarted
            | Self::PrevClose01IlpFailed
            | Self::PrevClose02FirstSeenInconsistency
            | Self::PrevOi01CacheEmptyAtBoot
            | Self::PrevClose04CacheEmptyAtBoot => "docs/error-runbooks/wave-1-error-codes.md",
            Self::HotPathStall01 => "docs/error-runbooks/hot-path-stall-error-codes.md",
            Self::DhanFeedTime01TradeTimesWrong
            | Self::DhanLtt01CorrectionChanged
            | Self::DhanLtt02RecordUnsettled => "docs/error-runbooks/dhan-feed-time-error-codes.md",
            Self::ClockSkew01OffsetOverOneMs | Self::NetRtt01HandshakeCheckFailed => {
                "docs/error-runbooks/clock-offset-and-network-rtt-error-codes.md"
            }
            Self::LiveFill01ReportFailed | Self::LiveFill02FillOutsideWorstCase => {
                "docs/error-runbooks/live-fill-report-error-codes.md"
            }
            Self::WsSpill01WriterRespawn | Self::WsSpill02FrameDropped => {
                "docs/error-runbooks/ws-frame-spill-error-codes.md"
            }
            // B6 (2026-07-03): off-thread tick ILP flush worker
            Self::TickFlush01WorkerRespawn => {
                "docs/error-runbooks/tick-flush-worker-error-codes.md"
            }
            // W2 PR#6 (2026-07-10): per-table WAL-suspension probe
            Self::WalSuspend01TableSuspended => {
                "docs/error-runbooks/wal-suspension-error-codes.md"
            }
            Self::WsGap04PostCloseSleep
            | Self::WsGap10OrderUpdateOutage
            | Self::DiskWatcher01Respawned
            | Self::AuthGap03TokenForceRenewedOnWake
            | Self::Boot01QuestDbSlow
            | Self::Boot02DeadlineExceeded
            | Self::Audit02DepthRebalanceWriteFailed
            | Self::Audit03WsReconnectWriteFailed
            | Self::Audit04BootWriteFailed
            | Self::Audit05SelftestWriteFailed
            | Self::Audit06OrderWriteFailed
            | Self::StorageGap03AuditWriteFailed
            | Self::StorageGap04S3ArchiveFailed
            | Self::StorageGap05DiskPressureUnrelievable => {
                "docs/error-runbooks/wave-2-error-codes.md"
            }
            Self::AuditWs01EventWriteFailed => {
                "docs/error-runbooks/ws-event-audit-error-codes.md"
            }
            Self::Boot03ClockSkewExceeded => "docs/error-runbooks/wave-2-c-error-codes.md",
            Self::Telegram01Dropped
            | Self::Telegram02CoalescerStateInconsistency
            | Self::Telegram03EpisodeDegraded => "docs/error-runbooks/wave-3-error-codes.md",
            Self::Selftest01Passed | Self::Selftest02Failed => {
                "docs/error-runbooks/wave-3-c-error-codes.md"
            }
            Self::Dh901InvalidAuth
            | Self::Dh902NoApiAccess
            | Self::Dh903AccountIssue
            | Self::Dh904RateLimit
            | Self::Dh905InputException
            | Self::Dh906OrderError
            | Self::Dh907DataError
            | Self::Dh908InternalServerError
            | Self::Dh909NetworkError
            | Self::Dh910Other => ".claude/rules/dhan/annexure-enums.md",
            Self::Data800InternalServerError
            | Self::Data804InstrumentsExceedLimit
            | Self::Data805TooManyConnections
            | Self::Data806NotSubscribed
            | Self::Data807TokenExpired
            | Self::Data808AuthFailed
            | Self::Data809TokenInvalid
            | Self::Data810ClientIdInvalid
            | Self::Data811InvalidExpiry
            | Self::Data812InvalidDateFormat
            | Self::Data813InvalidSecurityId
            | Self::Data814InvalidRequest => ".claude/rules/dhan/annexure-enums.md",
            Self::OrderReady01GateRefused => {
                "docs/error-runbooks/order-readiness-error-codes.md"
            }
            Self::PrevClose03BootRoutingAssertion => "docs/error-runbooks/wave-5-error-codes.md",
            Self::AggregatorDrop01
            | Self::AggregatorStall01InlineWait
            | Self::AggregatorLate01
            | Self::AggregatorLag01TickLagDropped
            | Self::AggregatorSeal01IlpFailed
            | Self::AggregatorHb01Heartbeat
            | Self::Boundary01CatchupSeal => "docs/error-runbooks/wave-6-error-codes.md",
            Self::Resilience01DualInstanceDetected
            | Self::Proc01OomKillDetected
            // AUTH-P11 (2026-07-01) — TOTP secret rotated externally (promotes
            // the RESERVED AUTH-GAP-04 stub in wave-4-error-codes.md).
            | Self::AuthGap04TotpRotatedExternally
            // AUTH-GAP-05 (2026-07-06) — sustained mid-session token-invalid:
            // forced re-mint triggered (runbook §AUTH-GAP-05).
            | Self::AuthGap05ForcedRemintTriggered
            // BP-08 (2026-07-01) — fd / RSS / spill-free early-warning monitors
            // (promotes the RESERVED RESOURCE-01/02/03 stubs).
            | Self::Resource01FdCountHigh
            | Self::Resource02ResidentMemoryHigh
            | Self::Resource03SpillFreeLow => "docs/error-runbooks/wave-4-error-codes.md",
            // 2026-07-04 dual-instance lock hardening (lock-before-mint)
            Self::Resilience03MintRefusedLockNotHeld => {
                "docs/error-runbooks/dual-instance-lock-2026-07-04.md"
            }
            Self::OrphanPosition01Detected => {
                "docs/error-runbooks/phase-0-item-20-error-codes.md"
            }
            Self::BarMismatch01CorrectedFromHistorical
            | Self::BarMismatch02CrossCheckInconclusive
            | Self::BarMismatch03CrossCheckFailed => {
                "docs/error-runbooks/phase-0-items-15-28-29-error-codes.md"
            }
            // Day OHLC tracker for IDX_I
            Self::IndexOhlc02DailyResetFailed => {
                "docs/error-runbooks/index-day-ohlc-tracker-error-codes.md"
            }
            // PR-A (2026-06-28): Groww shared-master persist
            // 2026-06-30: feed-agnostic sidecar stall-watchdog + supervisor respawn
            Self::FeedStall01SidecarRestarted
            | Self::FeedSupervisor01Respawned
            | Self::FeedReject01SidecarErrorDetail => {
                "docs/error-runbooks/feed-stall-watchdog-error-codes.md"
            }
            // C2 (2026-07-03): panic-free reqwest client construction
            Self::HttpClient01BuildFailed => {
                "docs/error-runbooks/http-client-error-codes.md"
            }
            // §34 (2026-07-03): Groww multi-connection auto-scale ladder
            // PR-R1 (2026-07-04): Groww native-Rust shadow client
            Self::Futidx01SelectionDegraded | Self::Futidx02CrossFeedExpiryMismatch => {
                "docs/error-runbooks/futidx-4-error-codes.md"
            }
            // Dual-feed scoreboard PR-A (2026-07-10)
            // LAMBDA-* (2026-09-05): one runbook for the whole family — the
            // nine codes are grouped by operator ACTION, so one page holds
            // nine short sections rather than nine near-identical files.
            Self::LambdaStart01BoxNotRunning
            | Self::LambdaStart02SelfHealFailed
            | Self::LambdaAws01ReadCallFailed
            | Self::LambdaAws02WriteCallFailed
            | Self::LambdaConfig01RequiredEnvMissing
            | Self::LambdaNotify01OperatorUnreachable
            | Self::LambdaPortal01ActionFailed
            | Self::LambdaProv01ShaUnknown
            | Self::LambdaMint01TokenMintFailed => {
                "docs/error-runbooks/lambda-ops-error-codes.md"
            }
            // Audit M3 (2026-10-06): the last uncoded error lines.
            Self::WsSpill03WalInitFailed
            | Self::WsSpill04SegmentUnreadable
            | Self::Proc03Panicked
            | Self::ApiServer01Exited
            | Self::TickGap01TrackerGap
            | Self::PipelineLag01TicksSkipped => "docs/error-runbooks/audit-m3-error-codes.md",
            Self::Scoreboard01AggregationDegraded => {
                "docs/error-runbooks/dual-feed-scoreboard-error-codes.md"
            }
            Self::DhanLiveXverify01RunDegraded => {
                "docs/error-runbooks/dhan-live-crossverify-error-codes.md"
            }
            Self::TickConserve01DailyMismatch => {
                "docs/error-runbooks/tick-conservation-error-codes.md"
            }
            Self::ExpiryScope01OffExpiry => "docs/error-runbooks/expiry-scope-error-codes.md",
            // Per-minute REST pipeline (operator grant 2026-07-12). Only the
            // contract-1m leg still emits in this family; see SPOT1M-02.
            Self::Spot1m02PersistFailed => {
                "docs/error-runbooks/rest-1m-pipeline-error-codes.md"
            }
            // Daily timeframe-consistency verifier (operator 2026-07-13)
            Self::TfVerify01MismatchFound | Self::TfVerify02RunDegraded => {
                "docs/error-runbooks/tf-consistency-error-codes.md"
            }
            // Feed gap-episode forensics (Groww hardening PR-3, 2026-07-14)
            Self::FeedGap01EpisodeDegraded => {
                "docs/error-runbooks/feed-gap-error-codes.md"
            }
            // REST-era multi-TF candle derivation (operator 2026-07-16)
            Self::RestCandleFold01Degraded => {
                "docs/error-runbooks/rest-candle-fold-error-codes.md"
            }
            // RAM residency stores (operator 2026-07-16, PR-2)
            Self::RamStore01Degraded => "docs/error-runbooks/ram-store-error-codes.md",
            Self::OrderPnl01PersistFailed => {
                "docs/error-runbooks/order-leg-pnl-error-codes.md"
            }
            Self::OrderEvt01PersistFailed | Self::OrderEvt02DecodedHollow => {
                "docs/error-runbooks/order-update-events-error-codes.md"
            }
            // 🔷 DHAN exit-order execution layer (Cluster B, 2026-07-14)
            Self::ExitOrder01ExecutionDegraded | Self::ExitVerify01Degraded => {
                ".claude/rules/project/dhan-exit-order-lockout-2026-07-14.md"
            }
            // Wave-19B (2026-12-08): DhanHQ v2.6 CAS Live Feed capture
            Self::CasCapture01Anomaly => "docs/error-runbooks/cas-capture-error-codes.md",
            // Cadence scheduler RETIRED 2026-09-16 with `crates/core/src/cadence/`.
        }
    }

    /// True when Claude Code auto-triage should attempt a fix before
    /// escalating. False means operator action is required — the auto-triage
    /// daemon will log a summary and stop.
    ///
    /// Conservative default: Critical errors are NEVER auto-actioned.
    ///
    /// Severity-independent overrides (design contracts pinning MANUAL
    /// triage on a non-Critical code):
    /// - `FUTIDX-02` (hostile-review round 3, 2026-07-08): a cross-feed
    ///   data-comparability verdict must never be auto-actioned — the
    ///   operator judges WHICH vendor master is stale (design contract
    ///   `is_auto_triage_safe() == false`; previously drifted to the
    ///   blanket severity derivation and papered over in runbook prose).
    /// - `WAL-SUSPEND-01` (W2 PR#6, 2026-07-10): the recovery action
    ///   `ALTER TABLE <t> RESUME WAL` is an OPERATOR decision — resuming
    ///   into a still-broken disk replays the failure; auto-triage must
    ///   never execute it.
    /// - `BRUTEX-XVERIFY-01` (2026-07-12): a cross-system (BruteX vs
    ///   TickVault) data-comparability verdict is an operator judgment —
    ///   the operator decides which capture chain is at fault (the
    ///   FUTIDX-02 precedent); auto-triage must never act on it.
    #[must_use]
    pub const fn is_auto_triage_safe(self) -> bool {
        if matches!(
            self,
            Self::Futidx02CrossFeedExpiryMismatch
                | Self::WalSuspend01TableSuspended

                // SPOT-XVERIFY-01 (Dhan↔Groww spot cross-broker
                // comparator): a cross-broker OHLC divergence is a
                // data-comparability VERDICT — the operator judges which
                // capture is wrong; the FUTIDX-02 precedent.

                // TF-VERIFY-01 (operator 2026-07-13): a TF-vs-1m divergence
                // is a data-comparability VERDICT over the audit rows — the
                // operator judges whether it is a restart window, a real
                // aggregator bug, or a dead seal leg. An auto-triage rerun
                // would re-stamp rows and could mask the evidence (the
                // Futidx02 precedent).
                | Self::TfVerify01MismatchFound
                // TICK-CONSERVE-01 (K4, 2026-10-26): a row-count verdict the
                // operator judges (restart, apply lag or a real loss); the
                // TF-VERIFY-01 precedent.
                | Self::TickConserve01DailyMismatch
                // DHAN-FEED-TIME-01 (2026-11-20): whether the feed's times are
                // wrong is an operator verdict (the day is auto-held for the
                // manual repair); no auto action may rerun or release it.
                | Self::DhanFeedTime01TradeTimesWrong
                // EXPIRY-SCOPE-01 (2026-10-28): a scope verdict the operator
                // judges (selector bug, stale file, vendor relisting).
                | Self::ExpiryScope01OffExpiry
                // ORDER-READY-01 (Cluster F, 2026-07-14): restoring
                // dataPlan/segment/token is an operator/broker ACCOUNT decision
                // (CHAIN-01 precedent); no auto-triage action may ever touch the
                // ORDER path, so this is severity-independently operator-only.
                | Self::OrderReady01GateRefused // NO — severity-independent
                                                // override arm (FUTIDX-02 precedent: data-comparability
                                                // divergence is never auto-actioned). The operator judges
                                                // which book — ours, the broker's, or the co-tenant's
                                                // activity — explains the residual (§37 doctrine).
                // CAS-CAPTURE-01 (Wave-19B, 2026-12-08): CAS overlay 804
                // breaker or broker plan/schema degradation is operator-triaged
                // so auto-triage never retries CAS on Socket 0.
                | Self::CasCapture01Anomaly
        ) {
            return false;
        }
        !matches!(self.severity(), Severity::Critical)
    }

    /// All known variants, in declaration order.
    ///
    /// Used by the cross-ref integration test and by the future error-code
    /// catalogue dashboard. Update this list whenever a new variant is added —
    /// the `test_all_variants_list_is_exhaustive` unit test will fail
    /// otherwise (compile-time via non_exhaustive pattern match).
    #[must_use]
    pub fn all() -> &'static [ErrorCode] {
        &[
            // PR #6b (2026-05-19): I-P0-01/02/04/05/06 retired with their modules.
            Self::InstrumentP0ExpiryAtGate4,
            // PR #6a (2026-05-19): I-P1-01 / I-P1-02 / I-P1-03 retired
            Self::InstrumentP1CompoundDedupKey,
            Self::InstrumentP1SegmentInTickDedup,
            Self::InstrumentP1SingleRowLifecycle,
            Self::InstrumentP1CrossSegmentCollision,
            Self::InstrumentP2TradingDayGuard,
            Self::GapNetIpMonitor,
            Self::GapSecApiAuth,
            Self::OmsGapStateMachine,
            Self::OmsGapReconciliation,
            Self::OmsGapCircuitBreaker,
            Self::OmsGapRateLimit,
            Self::OmsGapIdempotency,
            Self::OmsGapDryRunSafety,
            Self::WsGapDisconnectClassification,
            Self::WsGapSubscriptionBatching,
            Self::WsGapConnectionState,
            Self::RiskGapPreTrade,
            Self::RiskGapPositionPnl,
            Self::RiskGapTickGap,
            Self::AuthGapTokenExpiry,
            Self::AuthGapDisconnectTokenMap,
            Self::StorageGapTickDedupSegment,
            Self::StorageGapF32F64Precision,
            Self::Dh901InvalidAuth,
            Self::Dh902NoApiAccess,
            Self::Dh903AccountIssue,
            Self::Dh904RateLimit,
            Self::Dh905InputException,
            Self::Dh906OrderError,
            Self::Dh907DataError,
            Self::Dh908InternalServerError,
            Self::Dh909NetworkError,
            Self::Dh910Other,
            Self::Data800InternalServerError,
            Self::Data804InstrumentsExceedLimit,
            Self::Data805TooManyConnections,
            Self::Data806NotSubscribed,
            Self::Data807TokenExpired,
            Self::Data808AuthFailed,
            Self::Data809TokenInvalid,
            Self::Data810ClientIdInvalid,
            Self::Data811InvalidExpiry,
            Self::Data812InvalidDateFormat,
            Self::Data813InvalidSecurityId,
            Self::Data814InvalidRequest,
            Self::OrderReady01GateRefused,
            Self::HotPath01SyncFsFailed,
            Self::HotPath02WriterQueueDrop,
            Self::HotPath03ReaderPinNotApplied,
            Self::HotPath04TelemetryNotStarted,
            Self::HotPathStall01,
            Self::ClockSkew01OffsetOverOneMs,
            Self::NetRtt01HandshakeCheckFailed,
            Self::DhanFeedTime01TradeTimesWrong,
            Self::DhanLtt01CorrectionChanged,
            Self::DhanLtt02RecordUnsettled,
            Self::LiveFill01ReportFailed,
            Self::LiveFill02FillOutsideWorstCase,
            Self::TickSpill01FileQuarantined,
            Self::DrainHold01NotWritten,
            // PR #5 (2026-05-19): Phase201DispatchFailed + Phase202EmitGuardDropped retired.
            Self::PrevClose01IlpFailed,
            Self::PrevClose02FirstSeenInconsistency,
            Self::PrevOi01CacheEmptyAtBoot,
            Self::PrevClose04CacheEmptyAtBoot,
            Self::WsGap04PostCloseSleep,
            Self::WsGap10OrderUpdateOutage,
            Self::DiskWatcher01Respawned,
            Self::WsSpill01WriterRespawn,
            Self::WsSpill02FrameDropped,
            Self::TickFlush01WorkerRespawn,
            Self::WalSuspend01TableSuspended,
            Self::Proc01OomKillDetected,
            Self::AuthGap03TokenForceRenewedOnWake,
            Self::AuthGap04TotpRotatedExternally,
            Self::AuthGap05ForcedRemintTriggered,
            Self::Boot01QuestDbSlow,
            Self::Boot02DeadlineExceeded,
            Self::Boot03ClockSkewExceeded,
            // PR #5 (2026-05-19): Audit01Phase2WriteFailed retired.
            Self::Audit02DepthRebalanceWriteFailed,
            Self::Audit03WsReconnectWriteFailed,
            Self::Audit04BootWriteFailed,
            Self::Audit05SelftestWriteFailed,
            Self::Audit06OrderWriteFailed,
            Self::AuditWs01EventWriteFailed,
            Self::StorageGap03AuditWriteFailed,
            Self::StorageGap04S3ArchiveFailed,
            Self::StorageGap05DiskPressureUnrelievable,
            Self::Telegram01Dropped,
            Self::Telegram02CoalescerStateInconsistency,
            Self::Telegram03EpisodeDegraded,
            Self::Selftest01Passed,
            Self::Selftest02Failed,
            Self::PrevClose03BootRoutingAssertion,
            // PR #5 (2026-05-19): Phase2Ready01PreflightFailed retired.
            // Wave 6 — Multi-TF aggregator (Sub-PR #1)
            Self::AggregatorDrop01,
            Self::AggregatorStall01InlineWait,
            Self::AggregatorLate01,
            Self::AggregatorLag01TickLagDropped,
            Self::AggregatorSeal01IlpFailed,
            Self::AggregatorHb01Heartbeat,
            Self::Boundary01CatchupSeal,
            // Wave 4 — Item 19 dual-instance lock
            Self::Resilience01DualInstanceDetected,
            // 2026-07-04 dual-instance lock hardening (lock-before-mint tripwire)
            Self::Resilience03MintRefusedLockNotHeld,
            // BP-08 (2026-07-01) — fd / RSS / spill-free early-warning monitors
            Self::Resource01FdCountHigh,
            Self::Resource02ResidentMemoryHigh,
            Self::Resource03SpillFreeLow,
            // Phase 0 Item 20 — orphan position 15:25 IST watchdog
            Self::OrphanPosition01Detected,
            // Phase 0 Items 15+28+29 — 09:16:05 IST post-open cross-check
            Self::BarMismatch01CorrectedFromHistorical,
            Self::BarMismatch02CrossCheckInconclusive,
            Self::BarMismatch03CrossCheckFailed,
            // Day OHLC tracker for IDX_I (Ticker mode)
            Self::IndexOhlc02DailyResetFailed,
            // PR-A (2026-06-28): Groww shared-master persist
            // 2026-06-30: feed-agnostic sidecar stall-watchdog + supervisor respawn
            Self::FeedStall01SidecarRestarted,
            Self::FeedSupervisor01Respawned,
            Self::FeedReject01SidecarErrorDetail,
            // C2 (2026-07-03): panic-free reqwest client construction
            Self::HttpClient01BuildFailed,
            // §34 (2026-07-03): Groww multi-connection auto-scale ladder
            // Session-B fix (2026-07-04): Groww fleet dual-instance lock
            // PR-R1 (2026-07-04): Groww native-Rust shadow client
            Self::Futidx01SelectionDegraded,
            Self::Futidx02CrossFeedExpiryMismatch,
            // Dual-feed scoreboard PR-A (2026-07-10)
            Self::Scoreboard01AggregationDegraded,
            Self::DhanLiveXverify01RunDegraded,
            Self::TickConserve01DailyMismatch,
            Self::ExpiryScope01OffExpiry,
            // Per-minute REST pipeline (operator grant 2026-07-12). SPOT1M-02
            // is the sole survivor — see its docblock.
            Self::Spot1m02PersistFailed,
            // Daily timeframe-consistency verifier (operator 2026-07-13)
            Self::TfVerify01MismatchFound,
            Self::TfVerify02RunDegraded,
            // Feed gap-episode forensics (Groww hardening PR-3, 2026-07-14)
            Self::FeedGap01EpisodeDegraded,
            // REST-era multi-TF candle derivation (operator 2026-07-16)
            Self::RestCandleFold01Degraded,
            // RAM residency stores (operator 2026-07-16, PR-2)
            Self::RamStore01Degraded,
            Self::OrderEvt01PersistFailed,
            Self::OrderEvt02DecodedHollow,
            Self::OrderPnl01PersistFailed,
            // 🔷 DHAN exit-order execution layer (Cluster B, 2026-07-14)
            Self::ExitOrder01ExecutionDegraded,
            Self::ExitVerify01Degraded,
            // Groww Portfolio area contract stubs (§39.3, 2026-07-14)
            // Groww Smart Orders (GTT/OCO) fan-out contract stubs
            // (2026-07-15)
            // Groww pre-trade margin surface (§39.3 area slot #4, 2026-07-15)
            // Groww orders shared contracts (PR-A0, 2026-07-15)
            // Groww order/position push channel (Stage A, 2026-07-16)
            // RETIRED 2026-09-16 with the per-minute Dhan market-data REST legs.
            Self::LambdaStart01BoxNotRunning,
            Self::LambdaStart02SelfHealFailed,
            Self::LambdaAws01ReadCallFailed,
            Self::LambdaAws02WriteCallFailed,
            Self::LambdaConfig01RequiredEnvMissing,
            Self::LambdaNotify01OperatorUnreachable,
            Self::LambdaPortal01ActionFailed,
            Self::LambdaProv01ShaUnknown,
            Self::LambdaMint01TokenMintFailed,
            // Audit M3 (2026-10-06)
            Self::WsSpill03WalInitFailed,
            Self::WsSpill04SegmentUnreadable,
            Self::Proc03Panicked,
            Self::ApiServer01Exited,
            Self::TickGap01TrackerGap,
            Self::PipelineLag01TicksSkipped,
            Self::CasCapture01Anomaly,
        ]
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code_str())
    }
}

/// Error returned when parsing an unknown code string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownErrorCode(pub String);

impl fmt::Display for UnknownErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "unknown error code: {}", self.0)
    }
}

impl std::error::Error for UnknownErrorCode {}

impl FromStr for ErrorCode {
    type Err = UnknownErrorCode;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        for code in Self::all() {
            if code.code_str() == s {
                return Ok(*code);
            }
        }
        Err(UnknownErrorCode(s.to_string()))
    }
}

// ---------------------------------------------------------------------------
// Unit tests — invariants that must hold at all times
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn test_all_variants_have_unique_code_str() {
        let mut seen: HashSet<&'static str> = HashSet::new();
        for code in ErrorCode::all() {
            let cs = code.code_str();
            assert!(seen.insert(cs), "duplicate code_str: {cs}");
        }
    }

    #[test]
    fn test_code_str_roundtrip_via_from_str() {
        for code in ErrorCode::all() {
            let cs = code.code_str();
            let parsed: ErrorCode = cs.parse().unwrap_or_else(|e| panic!("{cs}: {e:?}"));
            assert_eq!(parsed, *code);
        }
    }

    #[test]
    fn test_from_str_rejects_unknown_code() {
        let result: Result<ErrorCode, _> = "BOGUS-999".parse();
        assert!(result.is_err());
    }

    #[test]
    fn test_every_variant_has_non_empty_runbook_path() {
        for code in ErrorCode::all() {
            let cs = code.code_str();
            let path = code.runbook_path();
            assert!(!path.is_empty(), "runbook_path empty for {cs}");
            assert!(
                path.starts_with(".claude/") || path.starts_with("docs/error-runbooks/"),
                "{cs} must point at .claude/ or docs/error-runbooks/: {path}"
            );
        }
    }

    #[test]
    fn test_severity_ordering() {
        assert!(Severity::Info < Severity::Low);
        assert!(Severity::Low < Severity::Medium);
        assert!(Severity::Medium < Severity::High);
        assert!(Severity::High < Severity::Critical);
    }

    #[test]
    fn test_severity_as_str_is_stable() {
        assert_eq!(Severity::Info.as_str(), "info");
        assert_eq!(Severity::Low.as_str(), "low");
        assert_eq!(Severity::Medium.as_str(), "medium");
        assert_eq!(Severity::High.as_str(), "high");
        assert_eq!(Severity::Critical.as_str(), "critical");
    }

    #[test]
    fn test_critical_codes_never_auto_triage() {
        for code in ErrorCode::all() {
            if code.severity() == Severity::Critical {
                let cs = code.code_str();
                assert!(
                    !code.is_auto_triage_safe(),
                    "{cs} is Critical but auto-triage-safe"
                );
            }
        }
    }

    #[test]
    fn test_every_severity_is_assigned_to_at_least_one_code() {
        let mut seen = HashSet::new();
        for code in ErrorCode::all() {
            seen.insert(code.severity());
        }
        // Info is allowed to be unused (no code is purely informational in
        // the current catalogue); the remaining four must all appear.
        assert!(seen.contains(&Severity::Low));
        assert!(seen.contains(&Severity::Medium));
        assert!(seen.contains(&Severity::High));
        assert!(seen.contains(&Severity::Critical));
    }

    #[test]
    fn test_display_matches_code_str() {
        for code in ErrorCode::all() {
            assert_eq!(code.to_string(), code.code_str());
        }
    }

    #[test]
    fn test_telegram_03_episode_degraded_contract() {
        // Telegram UX overhaul (2026-07-07): episode live-edit machinery
        // degrade signal. Low + auto-triage-safe — delivery is never at
        // risk (the fallback ladder terminates at TELEGRAM-01 loudness).
        let code = ErrorCode::Telegram03EpisodeDegraded;
        assert_eq!(code.code_str(), "TELEGRAM-03");
        assert_eq!("TELEGRAM-03".parse::<ErrorCode>(), Ok(code));
        assert_eq!(code.severity(), Severity::Low);
        assert!(code.is_auto_triage_safe());
        assert_eq!(
            code.runbook_path(),
            "docs/error-runbooks/wave-3-error-codes.md"
        );
    }

    #[test]
    fn test_futidx_codes_contract() {
        // §36 FUTIDX-4 (hostile-review round 3, 2026-07-08).
        let f1 = ErrorCode::Futidx01SelectionDegraded;
        assert_eq!(f1.code_str(), "FUTIDX-01");
        assert_eq!("FUTIDX-01".parse::<ErrorCode>(), Ok(f1));
        assert_eq!(f1.severity(), Severity::High);
        // Per-feed degrade self-heals next boot — auto-triage may inspect.
        assert!(f1.is_auto_triage_safe());

        let f2 = ErrorCode::Futidx02CrossFeedExpiryMismatch;
        assert_eq!(f2.code_str(), "FUTIDX-02");
        assert_eq!("FUTIDX-02".parse::<ErrorCode>(), Ok(f2));
        assert_eq!(f2.severity(), Severity::High);
        // Design contract (futidx-4-error-codes.md §2 + the R3-4 record in
        // .claude/plans/archive/2026-07-08-futidx-4.md — the in-repo
        // authority (archived from active-plan-futidx-4.md per
        // plan-enforcement rule 7; path synced 2026-07-13, deferred from
        // the Groww REST-1m PR-1);
        // round 4 replaced a dangling scratchpad "FINAL.md" citation that
        // never landed in the tree): a cross-feed comparability
        // verdict is NEVER auto-actioned despite being non-Critical — the
        // severity-independent override arm, not the blanket derivation.
        assert!(!f2.is_auto_triage_safe());
        assert_eq!(
            f2.runbook_path(),
            "docs/error-runbooks/futidx-4-error-codes.md"
        );
    }

    // `test_chain_codes_contract` RETIRED 2026-09-16. Its four subjects
    // (CHAIN-01..04) ceased to exist with the per-minute option-chain REST
    // leg the operator ordered removed; a contract test for a deleted enum
    // variant cannot compile, and re-pointing it at a surviving code would
    // assert a different contract under the old name. SPOT1M-02 keeps its
    // own coverage via `test_all_codes_roundtrip`.

    #[test]
    fn test_audit_m3_codes_contract() {
        // Audit M3 (2026-10-06): six codes for the last uncoded error lines.
        // Every one is Medium (no new alarm, no shrink-only exemption entry)
        // and shares one runbook; none reuses a code an alarm filter matches.
        let expected = [
            (ErrorCode::WsSpill03WalInitFailed, "WS-SPILL-03"),
            (ErrorCode::WsSpill04SegmentUnreadable, "WS-SPILL-04"),
            (ErrorCode::Proc03Panicked, "PROC-03"),
            (ErrorCode::ApiServer01Exited, "API-SERVER-01"),
            (ErrorCode::TickGap01TrackerGap, "TICK-GAP-01"),
            (ErrorCode::PipelineLag01TicksSkipped, "PIPELINE-LAG-01"),
        ];
        for (code, s) in expected {
            assert_eq!(code.code_str(), s);
            assert_eq!(s.parse::<ErrorCode>(), Ok(code));
            assert_eq!(code.severity(), Severity::Medium, "{s}");
            assert!(code.is_auto_triage_safe(), "{s}");
            assert_eq!(
                code.runbook_path(),
                "docs/error-runbooks/audit-m3-error-codes.md"
            );
            assert!(ErrorCode::all().contains(&code), "{s} missing from all()");
            // The codes whose alarms page on any line must never be reused
            // for these lines.
            assert_ne!(s, "WS-SPILL-02");
            assert_ne!(s, "RISK-GAP-03");
        }
    }

    #[test]
    fn test_tf_verify_codes_contract() {
        // Daily timeframe-consistency verifier (operator 2026-07-13).
        let v1 = ErrorCode::TfVerify01MismatchFound;
        assert_eq!(v1.code_str(), "TF-VERIFY-01");
        assert_eq!("TF-VERIFY-01".parse::<ErrorCode>(), Ok(v1));
        assert_eq!(v1.severity(), Severity::High);
        // Design contract: a TF-vs-1m divergence is a data-comparability
        // VERDICT — NEVER auto-actioned despite being non-Critical (the
        // FUTIDX-02 severity-independent override precedent).
        assert!(!v1.is_auto_triage_safe());

        let v2 = ErrorCode::TfVerify02RunDegraded;
        assert_eq!(v2.code_str(), "TF-VERIFY-02");
        assert_eq!("TF-VERIFY-02".parse::<ErrorCode>(), Ok(v2));
        assert_eq!(v2.severity(), Severity::High);
        // The degrade already happened; the next trading day re-runs and
        // forced reruns are DEDUP-idempotent — auto-triage may inspect.
        assert!(v2.is_auto_triage_safe());

        for code in [v1, v2] {
            assert!(ErrorCode::all().contains(&code));
            assert_eq!(
                code.runbook_path(),
                "docs/error-runbooks/tf-consistency-error-codes.md"
            );
        }
    }

    // C4 sweep (2026-07-15): test_prev_day_01_coverage_empty_contract died
    // with its PrevDay01CoverageEmpty variant (Dhan live-WS retirement).

    #[test]
    fn test_exit_order_codes_contract() {
        // 🔷 DHAN exit-order execution layer (Cluster B, 2026-07-14).
        let e1 = ErrorCode::ExitOrder01ExecutionDegraded;
        assert_eq!(e1.code_str(), "EXIT-ORDER-01");
        assert_eq!("EXIT-ORDER-01".parse::<ErrorCode>(), Ok(e1));
        assert_eq!(e1.severity(), Severity::High);
        // The refusal/degrade already happened loudly; the operator
        // inspects the correlation-id forensic line — auto-triage may look.
        assert!(e1.is_auto_triage_safe());

        let e2 = ErrorCode::ExitVerify01Degraded;
        assert_eq!(e2.code_str(), "EXIT-VERIFY-01");
        assert_eq!("EXIT-VERIFY-01".parse::<ErrorCode>(), Ok(e2));
        assert_eq!(e2.severity(), Severity::High);
        assert!(e2.is_auto_triage_safe());

        for code in [e1, e2] {
            assert!(ErrorCode::all().contains(&code));
            assert_eq!(
                code.runbook_path(),
                ".claude/rules/project/dhan-exit-order-lockout-2026-07-14.md"
            );
            // The lockout rule file must exist on disk (cross-ref test 14).
            let abs = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .and_then(std::path::Path::parent)
                .map(|root| root.join(code.runbook_path()))
                .unwrap_or_default();
            let shown = abs.display().to_string();
            assert!(
                abs.exists(),
                "{} runbook missing on disk: {shown}",
                code.code_str()
            );
        }
    }

    #[test]
    fn test_order_ready_01_contract() {
        let c = ErrorCode::OrderReady01GateRefused;
        assert_eq!(c.code_str(), "ORDER-READY-01");
        assert_eq!("ORDER-READY-01".parse::<ErrorCode>(), Ok(c));
        assert_eq!(c.severity(), Severity::High);
        assert!(
            !c.is_auto_triage_safe(),
            "operator-only: account/order-path decision"
        );
        assert_eq!(
            c.runbook_path(),
            "docs/error-runbooks/order-readiness-error-codes.md"
        );
        assert!(ErrorCode::all().contains(&c));
    }

    #[test]
    fn test_code_str_follows_expected_prefix_pattern() {
        for code in ErrorCode::all() {
            let s = code.code_str();
            let has_known_prefix = s.starts_with("I-P")
                || s.starts_with("GAP-")
                || s.starts_with("OMS-GAP-")
                || s.starts_with("WS-GAP-")
                || s.starts_with("RISK-GAP-")
                || s.starts_with("AUTH-GAP-")
                || s.starts_with("STORAGE-GAP-")
                || s.starts_with("DH-")
                || s.starts_with("DATA-")
                // Cluster F (2026-07-14): order-readiness gate
                || s.starts_with("ORDER-READY-")
                // Full-fidelity order/position push-event capture (2026-07-18).
                || s.starts_with("ORDER-EVT-")
                || s.starts_with("ORDER-PNL-")
                // Wave 1 (PR #393): hot-path / phase2 / prev-close / movers prefixes
                || s.starts_with("HOT-PATH-")
                || s.starts_with("PHASE2-")
                || s.starts_with("PREVCLOSE-")
                || s.starts_with("MOVERS-")
                // Wave 2: boot / audit prefixes
                || s.starts_with("BOOT-")
                || s.starts_with("AUDIT-")
                // Wave 3-B: Telegram dispatcher
                || s.starts_with("TELEGRAM-")
                // Wave 3-C: market-open self-test prefix
                || s.starts_with("SELFTEST-")
                // Wave 5 (2026-05-01): core_affinity pinning.
                // (Depth-20/200 dynamic selector prefixes retired by PR #4.)
                || s.starts_with("CORE-PIN-")
                // Wave 5 Item 26 L1: volume cumulative-monotonicity guard.
                || s.starts_with("VOLUME-")
                // B6 (2026-07-03): off-thread tick ILP flush worker.
                || s.starts_with("TICK-FLUSH-")
                || s.starts_with("DRAIN-HOLD-")
                // W2 PR#6 (2026-07-10): per-table WAL-suspension probe.
                || s.starts_with("WAL-SUSPEND-")
                // PR #450 commit 8b (2026-05-03): prev_oi cache state.
                || s.starts_with("PREVOI-")
                // Wave 6 Sub-PR #1: multi-TF aggregator + boundary timer.
                || s.starts_with("AGGREGATOR-")
                || s.starts_with("BOUNDARY-")
                // Wave 4 Item 19 (Phase 0): dual-instance lock.
                || s.starts_with("RESILIENCE-")
                // BP-08 (audit 2026-07-01): fd / RSS / spill-free monitors.
                || s.starts_with("RESOURCE-")
                // Phase 0 Item 20: orphan position 15:25 IST watchdog.
                || s.starts_with("ORPHAN-POSITION-")
                // Phase 0 Items 15+28+29: 09:16:05 IST post-open cross-check.
                || s.starts_with("BAR-MISMATCH-")
                // PR #2.5 (AWS-lifecycle): Day OHLC tracker for IDX_I
                || s.starts_with("INDEX-OHLC-")
                // zero-tick-loss PR-5 (G3): supervised disk-health watcher
                || s.starts_with("DISK-WATCHER-")
                // zero-tick-loss 2026-06-09: WAL frame-spill writer hardening
                || s.starts_with("WS-SPILL-")
                // Operator 2026-07-16: REST-era multi-TF candle derivation
                || s.starts_with("FOLD-")
                // Operator 2026-07-16 (PR-2): RAM residency stores
                || s.starts_with("RAMSTORE-")
                // C4 sweep (2026-07-15): the SLO- / REST-CANARY- /
                // INSTR-FETCH- / CROSS-VERIFY-1M- / NTM-CONSTITUENCY- /
                // PREVDAY- / DHAN-LANE- family prefixes were REMOVED from
                // this allowlist with their last variants — a future variant
                // reusing a retired family must consciously re-add its
                // prefix here (never silently).
                // 2026-07-17 (evidence-audit Fix PR C): the WS-REINJECT-
                // prefix was likewise REMOVED with its only variant
                // (`WsReinject01Aborted` — orphaned emit path deleted).
                // 2026-07-18 (tick-conservation retirement): the
                // TICK-CONSERVE- prefix was likewise REMOVED with its only
                // variant (`TickConserve01DailyResidual` — every audit
                // input died with the dead tick chain, stage-2 sweep).
                // 2026-10-26 (K4): re-added for `TickConserve01DailyMismatch`
                // (the Dhan live lane writes `ticks` again).
                || s.starts_with("TICK-CONSERVE-")
                // 2026-10-28: the daily expiry-scope check.
                || s.starts_with("EXPIRY-SCOPE-")
                // PR-A 2026-06-28: Groww shared-master persist
                // §34 (2026-07-03): Groww multi-connection auto-scale ladder
                // PR-R1 (2026-07-04): Groww native-Rust shadow client
                // 2026-06-30: feed-agnostic sidecar stall-watchdog + respawn
                || s.starts_with("FEED-STALL-")
                || s.starts_with("FEED-SUPERVISOR-")
                // 2026-07-09: bounded sidecar reject-cause signature surfacing
                || s.starts_with("FEED-REJECT-")
                // Wave-4-E1 / BP-07 (2026-07-01): OOM-kill monitor.
                || s.starts_with("PROC-")
                // C2 (2026-07-03): panic-free reqwest client construction.
                || s.starts_with("HTTP-CLIENT-")
                // §36 (2026-07-08; §36.7 all-months 2026-07-10): FUTIDX
                // index futures.
                || s.starts_with("FUTIDX-")
                // Dual-feed scoreboard PR-A (2026-07-10).
                || s.starts_with("SCOREBOARD-")
                // BruteX↔TickVault daily cross-verify (2026-07-12).
                || s.starts_with("BRUTEX-XVERIFY-")
                // Dhan↔Groww spot cross-broker comparator (2026-07-17).
                || s.starts_with("SPOT-XVERIFY-")
                // Per-minute spot 1m REST pipeline (operator grant 2026-07-12).
                || s.starts_with("SPOT1M-")
                // Per-minute option-chain REST pipeline (PR-3, 2026-07-12).
                || s.starts_with("CHAIN-")
                // Operator 2026-07-13: daily timeframe-consistency verifier
                || s.starts_with("TF-VERIFY-")
                // Groww hardening PR-3 (2026-07-14): feed gap-episode
                // forensics.
                || s.starts_with("FEED-GAP-")
                // 🔷 DHAN exit-order execution layer (Cluster B, 2026-07-14)
                || s.starts_with("EXIT-ORDER-")
                || s.starts_with("EXIT-VERIFY-")
                // Operator 2026-07-14: broker-agnostic fetch-cadence scheduler
                || s.starts_with("CADENCE-")
                // The revived Dhan feed's live-vs-REST ground-truth check
                || s.starts_with("DHAN-LIVE-XVERIFY-")
                || s.starts_with("DHAN-FEED-TIME-")
                || s.starts_with("DHAN-LTT-")
                // 2026-08-25: the tick spill tier's replay path — a rescued
                // file QuestDB will never accept, set aside so the rest of
                // the backlog can drain.
                || s.starts_with("TICK-SPILL-")
                // 2026-09-05: the AWS Lambda operations family — 43 uncoded
                // `error!` sites in crates/aws-lambdas, which no guard
                // scanned until the crate list became filesystem discovery.
                || s.starts_with("LAMBDA-")
                // Audit M3 (2026-10-06): the last uncoded error lines —
                // the API server exit, the tick-gap tracker and the
                // trading pipeline's broadcast lag.
                || s.starts_with("API-SERVER-")
                || s.starts_with("TICK-GAP-")
                || s.starts_with("PIPELINE-LAG-")
                // Plan item LF-6a (2026-11-12): the clock-offset page and
                // the session handshake timing check.
                || s.starts_with("CLOCK-SKEW-")
                || s.starts_with("NET-RTT-")
                // Plan item LF-7 (2026-11-12): the daily live paper fill
                // calibration report.
                || s.starts_with("LIVE-FILL-")
                // Wave-19B (2026-12-08): DhanHQ v2.6 CAS Live Feed capture.
                || s.starts_with("CAS-CAPTURE-");
            assert!(has_known_prefix, "unexpected code prefix: {s}");
        }
    }

    #[test]
    fn test_cas_capture_01_contract() {
        let code = ErrorCode::CasCapture01Anomaly;
        assert_eq!(code.code_str(), "CAS-CAPTURE-01");
        assert_eq!(code.severity(), Severity::Medium);
        assert!(!code.is_auto_triage_safe());
        assert_eq!(
            code.runbook_path(),
            "docs/error-runbooks/cas-capture-error-codes.md"
        );
        assert_eq!(
            "CAS-CAPTURE-01".parse::<ErrorCode>(),
            Ok(ErrorCode::CasCapture01Anomaly)
        );
    }

    #[test]
    fn test_severity_display_impl_matches_as_str() {
        // Covers `impl fmt::Display for Severity` (error_code.rs:56-60).
        for sev in [
            Severity::Info,
            Severity::Low,
            Severity::Medium,
            Severity::High,
            Severity::Critical,
        ] {
            assert_eq!(format!("{sev}"), sev.as_str());
        }
    }

    #[test]
    fn test_unknown_error_code_display_and_error_trait() {
        // Covers `impl fmt::Display for UnknownErrorCode`
        // (error_code.rs:516-520) and the std::error::Error impl blanket use.
        let err = UnknownErrorCode("BOGUS-999".to_string());
        let rendered = format!("{err}");
        assert_eq!(rendered, "unknown error code: BOGUS-999");
        // Exercises std::error::Error path via the trait object.
        let as_err: &dyn std::error::Error = &err;
        assert_eq!(as_err.to_string(), "unknown error code: BOGUS-999");
    }

    #[test]
    fn test_unknown_error_code_equality_and_clone() {
        // Covers PartialEq + Clone auto-derives so they are exercised.
        let a = UnknownErrorCode("X".to_string());
        let b = a.clone();
        assert_eq!(a, b);
    }

    #[test]
    fn test_all_variants_list_is_exhaustive() {
        // Inside `tickvault-common`, matching `ErrorCode` without a `_ =>`
        // wildcard is compile-time exhaustive even though the enum is
        // `#[non_exhaustive]` for downstream crates. Adding a new variant
        // without adding it here AND to `ErrorCode::all()` fails the build.
        let all = ErrorCode::all();
        let mut seen = std::collections::HashSet::with_capacity(all.len());
        for &code in all {
            assert!(
                seen.insert(code),
                "duplicate variant in ErrorCode::all(): {code:?}"
            );
            let matched = match code {
                ErrorCode::InstrumentP0ExpiryAtGate4
                | ErrorCode::InstrumentP1CompoundDedupKey
                | ErrorCode::InstrumentP1SegmentInTickDedup
                | ErrorCode::InstrumentP1SingleRowLifecycle
                | ErrorCode::InstrumentP1CrossSegmentCollision
                | ErrorCode::InstrumentP2TradingDayGuard
                | ErrorCode::GapNetIpMonitor
                | ErrorCode::GapSecApiAuth
                | ErrorCode::OmsGapStateMachine
                | ErrorCode::OmsGapReconciliation
                | ErrorCode::OmsGapCircuitBreaker
                | ErrorCode::OmsGapRateLimit
                | ErrorCode::OmsGapIdempotency
                | ErrorCode::OmsGapDryRunSafety
                | ErrorCode::WsGapDisconnectClassification
                | ErrorCode::WsGapSubscriptionBatching
                | ErrorCode::WsGapConnectionState
                | ErrorCode::RiskGapPreTrade
                | ErrorCode::RiskGapPositionPnl
                | ErrorCode::RiskGapTickGap
                | ErrorCode::AuthGapTokenExpiry
                | ErrorCode::AuthGapDisconnectTokenMap
                | ErrorCode::StorageGapTickDedupSegment
                | ErrorCode::StorageGapF32F64Precision
                | ErrorCode::Dh901InvalidAuth
                | ErrorCode::Dh902NoApiAccess
                | ErrorCode::Dh903AccountIssue
                | ErrorCode::Dh904RateLimit
                | ErrorCode::Dh905InputException
                | ErrorCode::Dh906OrderError
                | ErrorCode::Dh907DataError
                | ErrorCode::Dh908InternalServerError
                | ErrorCode::Dh909NetworkError
                | ErrorCode::Dh910Other
                | ErrorCode::Data800InternalServerError
                | ErrorCode::Data804InstrumentsExceedLimit
                | ErrorCode::Data805TooManyConnections
                | ErrorCode::Data806NotSubscribed
                | ErrorCode::Data807TokenExpired
                | ErrorCode::Data808AuthFailed
                | ErrorCode::Data809TokenInvalid
                | ErrorCode::Data810ClientIdInvalid
                | ErrorCode::Data811InvalidExpiry
                | ErrorCode::Data812InvalidDateFormat
                | ErrorCode::Data813InvalidSecurityId
                | ErrorCode::Data814InvalidRequest
                | ErrorCode::OrderReady01GateRefused
                | ErrorCode::HotPath01SyncFsFailed
                | ErrorCode::HotPath02WriterQueueDrop
                | ErrorCode::HotPath03ReaderPinNotApplied
                | ErrorCode::HotPath04TelemetryNotStarted
                | ErrorCode::HotPathStall01
                | ErrorCode::ClockSkew01OffsetOverOneMs
                | ErrorCode::NetRtt01HandshakeCheckFailed
                | ErrorCode::DhanFeedTime01TradeTimesWrong
                | ErrorCode::DhanLtt01CorrectionChanged
                | ErrorCode::DhanLtt02RecordUnsettled
                | ErrorCode::LiveFill01ReportFailed
                | ErrorCode::LiveFill02FillOutsideWorstCase
                | ErrorCode::TickSpill01FileQuarantined
                | ErrorCode::DrainHold01NotWritten
                | ErrorCode::PrevClose01IlpFailed
                | ErrorCode::PrevClose02FirstSeenInconsistency
                | ErrorCode::PrevOi01CacheEmptyAtBoot
                | ErrorCode::PrevClose04CacheEmptyAtBoot
                | ErrorCode::WsGap04PostCloseSleep
                | ErrorCode::WsGap10OrderUpdateOutage
                | ErrorCode::DiskWatcher01Respawned
                | ErrorCode::WsSpill01WriterRespawn
                | ErrorCode::WsSpill02FrameDropped
                | ErrorCode::TickFlush01WorkerRespawn
                | ErrorCode::WalSuspend01TableSuspended
                | ErrorCode::Proc01OomKillDetected
                | ErrorCode::AuthGap03TokenForceRenewedOnWake
                | ErrorCode::AuthGap04TotpRotatedExternally
                | ErrorCode::AuthGap05ForcedRemintTriggered
                | ErrorCode::Boot01QuestDbSlow
                | ErrorCode::Boot02DeadlineExceeded
                | ErrorCode::Boot03ClockSkewExceeded
                | ErrorCode::Audit02DepthRebalanceWriteFailed
                | ErrorCode::Audit03WsReconnectWriteFailed
                | ErrorCode::Audit04BootWriteFailed
                | ErrorCode::Audit05SelftestWriteFailed
                | ErrorCode::Audit06OrderWriteFailed
                | ErrorCode::AuditWs01EventWriteFailed
                | ErrorCode::StorageGap03AuditWriteFailed
                | ErrorCode::StorageGap04S3ArchiveFailed
                | ErrorCode::StorageGap05DiskPressureUnrelievable
                | ErrorCode::Telegram01Dropped
                | ErrorCode::Telegram02CoalescerStateInconsistency
                | ErrorCode::Telegram03EpisodeDegraded
                | ErrorCode::Selftest01Passed
                | ErrorCode::Selftest02Failed
                | ErrorCode::PrevClose03BootRoutingAssertion
                | ErrorCode::AggregatorDrop01
                | ErrorCode::AggregatorStall01InlineWait
                | ErrorCode::AggregatorLate01
                | ErrorCode::AggregatorLag01TickLagDropped
                | ErrorCode::AggregatorSeal01IlpFailed
                | ErrorCode::AggregatorHb01Heartbeat
                | ErrorCode::Boundary01CatchupSeal
                | ErrorCode::Resilience01DualInstanceDetected
                | ErrorCode::Resilience03MintRefusedLockNotHeld
                | ErrorCode::Resource01FdCountHigh
                | ErrorCode::Resource02ResidentMemoryHigh
                | ErrorCode::Resource03SpillFreeLow
                | ErrorCode::OrphanPosition01Detected
                | ErrorCode::BarMismatch01CorrectedFromHistorical
                | ErrorCode::BarMismatch02CrossCheckInconclusive
                | ErrorCode::BarMismatch03CrossCheckFailed
                | ErrorCode::IndexOhlc02DailyResetFailed
                | ErrorCode::FeedStall01SidecarRestarted
                | ErrorCode::FeedSupervisor01Respawned
                | ErrorCode::FeedReject01SidecarErrorDetail
                | ErrorCode::HttpClient01BuildFailed
                | ErrorCode::Futidx01SelectionDegraded
                | ErrorCode::Futidx02CrossFeedExpiryMismatch
                | ErrorCode::Scoreboard01AggregationDegraded
                | ErrorCode::DhanLiveXverify01RunDegraded
                | ErrorCode::TickConserve01DailyMismatch
                | ErrorCode::ExpiryScope01OffExpiry
                | ErrorCode::Spot1m02PersistFailed
                | ErrorCode::TfVerify01MismatchFound
                | ErrorCode::TfVerify02RunDegraded
                | ErrorCode::FeedGap01EpisodeDegraded
                | ErrorCode::RestCandleFold01Degraded
                | ErrorCode::RamStore01Degraded
                | ErrorCode::OrderEvt01PersistFailed
                | ErrorCode::OrderEvt02DecodedHollow
                | ErrorCode::OrderPnl01PersistFailed
                | ErrorCode::ExitOrder01ExecutionDegraded
                | ErrorCode::ExitVerify01Degraded
                | ErrorCode::LambdaStart01BoxNotRunning
                | ErrorCode::LambdaStart02SelfHealFailed
                | ErrorCode::LambdaAws01ReadCallFailed
                | ErrorCode::LambdaAws02WriteCallFailed
                | ErrorCode::LambdaConfig01RequiredEnvMissing
                | ErrorCode::LambdaNotify01OperatorUnreachable
                | ErrorCode::LambdaPortal01ActionFailed
                | ErrorCode::LambdaProv01ShaUnknown
                | ErrorCode::LambdaMint01TokenMintFailed
                | ErrorCode::WsSpill03WalInitFailed
                | ErrorCode::WsSpill04SegmentUnreadable
                | ErrorCode::Proc03Panicked
                | ErrorCode::ApiServer01Exited
                | ErrorCode::TickGap01TrackerGap
                | ErrorCode::PipelineLag01TicksSkipped
                | ErrorCode::CasCapture01Anomaly => true,
            };
            assert!(matched);
        }
        assert_eq!(
            seen.len(),
            148,
            "update count + exhaustive match when adding ErrorCode variants"
        );
    }
}
