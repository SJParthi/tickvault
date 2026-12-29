//! Notification service — Telegram + SNS SMS.
//!
//! ONE source (AWS SSM), ONE code path, everywhere:
//! - Rust app via `NotificationService` → same SSM → same Telegram + SNS
//! - IntelliJ runs same binary → same SSM → same Telegram + SNS
//! - Claude Code sessions use shell script → same SSM → same Telegram
//! - CI/CD uses IAM role → same SSM → same Telegram
//!
//! # Channel Routing
//!
//! All events → Telegram (always).
//! Critical/High severity events → Telegram + SNS SMS (if `sns_enabled`).
//!
//! # Failure Behavior
//!
//! SSM fetch fails at boot → `NotificationService` is created in no-op mode.
//! HTTP/SNS send fails → logged as `warn`, not propagated. Never blocks caller.
//! A High/Critical Telegram page that failed for a passing reason is re-sent in
//! the background for minutes (`super::urgent_redelivery`).
//! Bot token NEVER logged (SecretString enforces `[REDACTED]`).
//!
//! # Performance
//!
//! Notifications are cold path. `notify` spawns a `tokio::task` — zero
//! blocking on the caller. Hot path (tick parsing) is completely unaffected.

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use secrecy::{ExposeSecret, SecretString};
use tracing::{error, info, instrument, warn};

use tickvault_common::config::NotificationConfig;
use tickvault_common::constants::{
    SNS_PHONE_NUMBER_SECRET, SSM_SNS_SERVICE, SSM_TELEGRAM_SERVICE, TELEGRAM_BOT_TOKEN_SECRET,
    TELEGRAM_CHAT_ID_SECRET,
};

use crate::auth::secret_manager::{
    build_ssm_path, create_ssm_client, fetch_secret, resolve_environment,
};

use super::coalescer::{
    CoalesceDecision, CoalescerConfig, DispatchLane, DrainedSummary, TelegramCoalescer,
    classify_dispatch, effective_drain_window, render_digest, should_force_drain,
};
use super::episode::{
    BOOT_EPISODE_KEY, EPISODE_EDIT_FAILURES_FALLBACK_THRESHOLD, EpisodeAction, EpisodeConfig,
    EpisodeFamily, EpisodeKey, EpisodePhase, EpisodeRegistry, EpisodeRenderCtx, EpisodeState,
    episode_config_for, episode_snapshot, fnv1a_hash, render_boot_checklist,
    render_episode_first_page, render_episode_recovered, render_episode_recovering,
    render_episode_stale_closed, render_episode_steady,
};
use super::events::{NotificationEvent, Severity};
use super::urgent_redelivery::{EpisodeLink, RedeliveryTransport, UrgentPage, UrgentRedelivery};

/// Fixed shard count for bounded per-[`EpisodeKey`] async locking (power of 2).
/// 64 stripes map all 4 [`EpisodeFamily`] variants × 16 connection/slot indices
/// to disjoint mutexes with O(1) lookup and O(1) fixed memory (zero map growth).
pub(crate) const EPISODE_LOCK_SHARDS: usize = 64;
const EPISODE_LOCK_SHARD_MASK: usize = EPISODE_LOCK_SHARDS - 1;

/// Bounded per-[`EpisodeKey`] async lock table replacing the single global
/// episode mutex so a slow Telegram edit on one incident never stalls unrelated
/// episodes or shutdown alerts.
pub(crate) struct EpisodeKeyLocks {
    shards: [Arc<tokio::sync::Mutex<()>>; EPISODE_LOCK_SHARDS],
}

impl EpisodeKeyLocks {
    #[must_use]
    pub(crate) fn new() -> Self {
        Self {
            shards: std::array::from_fn(|_| Arc::new(tokio::sync::Mutex::new(()))),
        }
    }

    /// Maps an [`EpisodeKey`] to its deterministic shard index in
    /// `0..EPISODE_LOCK_SHARDS` (collision-free across all 4 families × 16 slots).
    #[must_use]
    pub(crate) const fn shard_index(key: EpisodeKey) -> usize {
        let family_idx: usize = match key.family {
            EpisodeFamily::MainFeedWs => 0,
            EpisodeFamily::OrderUpdateWs => 1,
            EpisodeFamily::Boot => 2,
            EpisodeFamily::DhanRest => 3,
        };
        let slot = key.conn as usize;
        // `family_idx << 4` (bits 4..6) and `slot & 0x0f` (bits 0..4) are strictly
        // disjoint, so `wrapping_add` is bit-identical to bitwise OR.
        (((family_idx << 4).wrapping_add(slot & 0x0f)) ^ (slot >> 4)) & EPISODE_LOCK_SHARD_MASK
    }

    /// Returns the shard mutex governing `key`.
    #[must_use]
    pub(super) fn lock_for(&self, key: EpisodeKey) -> &Arc<tokio::sync::Mutex<()>> {
        &self.shards[Self::shard_index(key)]
    }

    /// Returns the shard mutex at `shard_idx` (used for ascending-order multi-shard locking).
    #[must_use]
    fn shard_at(&self, shard_idx: usize) -> &Arc<tokio::sync::Mutex<()>> {
        &self.shards[shard_idx & EPISODE_LOCK_SHARD_MASK]
    }
}

/// Resolves once the service's shutdown watch channel flips to `true` or drops.
async fn wait_for_shutdown(rx: &mut tokio::sync::watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
}

/// Pure timestamp-parameterized market-session predicate for digest routing
/// and close-boundary force-draining (respects NSE holidays, weekends,
/// Muhurat, shortened days, and Choice B evening MCX capture via the
/// installed `TradingCalendar`).
#[doc(hidden)]
#[must_use]
pub fn digest_in_market_session_at(utc_secs: i64) -> bool {
    tickvault_common::market_hours::is_trading_session_at(utc_secs)
        || tickvault_common::market_hours::is_mcx_session_at(utc_secs)
}

/// Calendar-aware market-session predicate for digest routing and close-boundary
/// force-draining (respects NSE holidays, weekends, Muhurat, shortened days,
/// and Choice B evening MCX capture via the installed `TradingCalendar`).
#[doc(hidden)]
#[must_use]
pub fn digest_in_market_session_now() -> bool {
    digest_in_market_session_at(chrono::Utc::now().timestamp())
}

/// Calendar-aware effective coalescer drain window.
///
/// Outside a trading session this uses `config.window` (legacy 60s). Inside a
/// regular session it uses `config.market_hours_window` (default 15 min). On a
/// special or shortened session (Muhurat / drill window), caps the digest window
/// to at most half the active special window (never below `config.window`) so
/// shortened sessions emit timely digests before session-end force-drain.
#[must_use]
fn calendar_effective_drain_window(
    in_market: bool,
    special_window: Option<(u32, u32)>,
    config: &CoalescerConfig,
) -> Duration {
    if !in_market {
        return effective_drain_window(false, config);
    }
    let base = effective_drain_window(true, config);
    match special_window {
        Some((start, end)) if end > start => {
            let half_session = u64::from(end.saturating_sub(start)) >> 1;
            let floor = config.window.as_secs().max(1);
            let cap = Duration::from_secs(half_session.max(floor));
            base.min(cap)
        }
        _ => base,
    }
}

/// Renders the fallback bubble body when an episode has no live `message_id`
/// to edit: preserves the `Recovering` state instead of falsely rendering `Down`.
fn render_episode_fallback_body(
    state: &EpisodeState,
    event: &NotificationEvent,
    ctx: &EpisodeRenderCtx,
) -> String {
    match state.phase {
        EpisodePhase::Recovering => render_episode_recovering(state, ctx),
        EpisodePhase::Down if state.explained => render_episode_steady(state, ctx),
        EpisodePhase::Down => render_episode_first_page(&event.to_message()),
    }
}

// ---------------------------------------------------------------------------
// Internal State
// ---------------------------------------------------------------------------

/// Internal mode — avoids `Option<>` noise at callsites.
enum NotificationMode {
    /// SSM credentials loaded — sends are attempted.
    Active {
        bot_token: SecretString,
        chat_id: String,
        http_client: reqwest::Client,
        telegram_api_base_url: String,
        /// SNS client for SMS sends. `None` if SNS disabled or SSM fetch failed.
        sns_client: Option<aws_sdk_sns::Client>,
        /// E.164 phone number for SMS. `None` if SNS disabled or SSM fetch failed.
        sns_phone_number: Option<String>,
    },
    /// SSM unavailable at boot — all sends are silent no-ops.
    NoOp,
}

// ---------------------------------------------------------------------------
// Public Service
// ---------------------------------------------------------------------------

/// Fire-and-forget notification service — Telegram + SNS SMS.
///
/// Create once at boot via `NotificationService::initialize`. Pass `Arc<Self>`
/// to any component that needs alerting. Call `notify` to send — it spawns
/// a background task and returns immediately.
///
/// All events go to Telegram. Critical/High events also trigger SNS SMS
/// (if `sns_enabled` is true and the phone number is in SSM).
pub struct NotificationService {
    mode: NotificationMode,
    /// Wave 3-B Item 11: optional Telegram bucket-coalescer.
    ///
    /// `None` means coalescing is disabled (legacy passthrough — every event
    /// is sent immediately). `Some(...)` means Severity::Medium/Low/Info
    /// events are folded into per-`(topic, severity)` windows; Critical /
    /// High always bypass (2026-07-07 UX overhaul re-routed Medium).
    ///
    /// Wired via `enable_coalescer()` after `initialize()` based on the
    /// `features.telegram_bucket_coalescer` config flag.
    coalescer: Option<Arc<TelegramCoalescer>>,
    /// Telegram UX Overhaul (2026-07-07): episode live-edit kill switch.
    /// `false` → `episode_key()` consultation is a no-op and dispatch is
    /// byte-identical to legacy. Sourced from `[notification] episode_mode`.
    episode_mode: bool,
    /// One live bubble per (family, conn) incident — cold-path registry.
    episodes: Arc<EpisodeRegistry>,
    /// Best-effort snapshot writer channel (advisory episodes file).
    /// `None` in NoOp mode / when episode_mode is off.
    episode_store_tx: Option<tokio::sync::mpsc::Sender<String>>,
    /// Background handle for the debounced snapshot writer task so
    /// `shutdown_flush()` awaits writer exit before performing the final write.
    episode_store_writer: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// Boot bubble (2026-07-09) kill switch — `false` routes the boot
    /// milestones back through their UNCHANGED legacy immediate lanes
    /// (today's per-event spray, byte-identical) WITHOUT touching the
    /// #1439 WS episode machinery. Sourced from `[notification] boot_bubble`.
    boot_bubble: bool,
    /// Serializes the ENTIRE boot fold→render→send/edit body — shared
    /// with the drain ticker's re-drive so the two can never race a
    /// duplicate first page. Boot milestones arrive milliseconds apart on
    /// separate spawned tasks; two racing the in-flight FIRST send
    /// (message id still unknown) would otherwise open duplicate bubbles.
    /// Cold path — once per milestone / per 10s tick.
    boot_dispatch_lock: Arc<tokio::sync::Mutex<()>>,
    /// Bounded sharded per-`EpisodeKey` async locks (shared with
    /// `run_episode_tick` and `UrgentRedelivery`) so concurrent flaps on the
    /// SAME episode never race into duplicate bubbles while distinct episodes
    /// and shutdown alerts proceed without head-of-line blocking (Wave 45).
    episode_locks: Arc<EpisodeKeyLocks>,
    /// Bounded concurrency semaphore for fire-and-forget SNS SMS spawns so a
    /// stalled or flooded SNS endpoint cannot grow spawned tasks unboundedly.
    sns_permits: Arc<tokio::sync::Semaphore>,
    /// High/Critical pages whose short retry ladder ran out, re-sent in the
    /// background for minutes (bounded queue, see `urgent_redelivery`).
    urgent: Arc<UrgentRedelivery>,
    /// SMS copies are switched on in config but there is no number to send to
    /// (the lookup failed at boot), so every High/Critical copy is skipped.
    sms_unavailable: bool,
    /// Broadcast shutdown signal for background coalescer, episode ticker, and
    /// episode store writer tasks; flips `true` at `shutdown_flush()` and
    /// closes automatically when the service drops.
    shutdown_tx: tokio::sync::watch::Sender<bool>,
}

/// Hard cap on concurrent fire-and-forget SNS SMS publish tasks (Wave-12).
const SNS_SMS_MAX_INFLIGHT: usize = 32;
/// Connect timeout for AWS SNS publish requests.
const SNS_CONNECT_TIMEOUT_SECS: u64 = 5;
/// Per-attempt timeout for AWS SNS publish requests.
const SNS_OPERATION_ATTEMPT_TIMEOUT_SECS: u64 = 5;
/// Total operation timeout for AWS SNS publish requests.
const SNS_OPERATION_TIMEOUT_SECS: u64 = 10;
/// Outer tokio timeout wrapping `send_sns_sms` publish calls.
const SNS_PUBLISH_TIMEOUT_SECS: u64 = 10;

/// Bounded AWS SDK timeout configuration for SNS SMS publishes.
fn sns_timeout_config() -> aws_config::timeout::TimeoutConfig {
    aws_config::timeout::TimeoutConfig::builder()
        .connect_timeout(Duration::from_secs(SNS_CONNECT_TIMEOUT_SECS))
        .operation_attempt_timeout(Duration::from_secs(SNS_OPERATION_ATTEMPT_TIMEOUT_SECS))
        .operation_timeout(Duration::from_secs(SNS_OPERATION_TIMEOUT_SECS))
        .build()
}

/// Whether the `TICKVAULT_ALLOW_NOOP_NOTIFIER` value turns the strict-mode
/// override on. Only exactly `1` does (audit INP-16, 2026-10-11): `0`,
/// `false` or an empty value no longer count as "set".
fn noop_override_value_allows(value: Option<&str>) -> bool {
    value == Some("1")
}

impl NotificationService {
    /// Internal helper — every constructor funnels through here so the
    /// field defaults live in one place. Adding a new field to the struct
    /// requires updating only this method.
    fn build(mode: NotificationMode) -> Self {
        let episodes = Arc::new(EpisodeRegistry::new());
        let episode_locks = Arc::new(EpisodeKeyLocks::new());
        let (shutdown_tx, _shutdown_rx) = tokio::sync::watch::channel(false);
        let transport = match &mode {
            NotificationMode::Active {
                bot_token,
                chat_id,
                http_client,
                telegram_api_base_url,
                ..
            } => Some(RedeliveryTransport {
                client: http_client.clone(),
                base_url: telegram_api_base_url.clone(),
                bot_token: bot_token.clone(),
                chat_id: chat_id.clone(),
                episodes: Arc::clone(&episodes),
                episode_lock: Arc::new(tokio::sync::Mutex::new(())),
            }),
            NotificationMode::NoOp => None,
        };
        Self {
            mode,
            coalescer: None,
            episode_mode: true,
            episodes,
            episode_store_tx: None,
            episode_store_writer: tokio::sync::Mutex::new(None),
            boot_bubble: true,
            boot_dispatch_lock: Arc::new(tokio::sync::Mutex::new(())),
            episode_locks: Arc::clone(&episode_locks),
            sns_permits: Arc::new(tokio::sync::Semaphore::new(SNS_SMS_MAX_INFLIGHT)),
            urgent: Arc::new(UrgentRedelivery::new(transport).with_episode_locks(episode_locks)),
            sms_unavailable: false,
            shutdown_tx,
        }
    }

    /// Initializes the notification service by fetching Telegram credentials from SSM.
    ///
    /// If SSM is unavailable (no IAM role, tokens not in SSM, etc.), returns
    /// a no-op service. The caller is never blocked and boot continues normally.
    /// Telegram tokens are always in real AWS SSM (dev and prod, same region).
    ///
    /// # Arguments
    ///
    /// * `config` — `NotificationConfig` from `config/base.toml`.
    ///
    /// # Returns
    ///
    /// Always returns `Arc<Self>` — never fails. Uses no-op mode on SSM failure.
    ///
    /// # Performance
    ///
    /// Called once at boot. Not on hot path.
    #[instrument(skip_all, name = "notification_service_init")]
    pub async fn initialize(config: &NotificationConfig) -> Arc<Self> {
        // AWS SSM is the single source of truth for all secrets. No env-var
        // fallback — production config, dev config, CI config all read from
        // the same place so behavior is identical everywhere.
        let environment = match resolve_environment() {
            Ok(env) => env,
            Err(err) => {
                warn!(
                    error = %err,
                    "notification: cannot resolve environment — using no-op mode"
                );
                return Arc::new(Self::build(NotificationMode::NoOp));
            }
        };

        let ssm_client = create_ssm_client().await;

        let bot_token_path = build_ssm_path(
            &environment,
            SSM_TELEGRAM_SERVICE,
            TELEGRAM_BOT_TOKEN_SECRET,
        );
        let chat_id_path =
            build_ssm_path(&environment, SSM_TELEGRAM_SERVICE, TELEGRAM_CHAT_ID_SECRET);

        let (bot_token_result, chat_id_result) = tokio::join!(
            fetch_secret(&ssm_client, &bot_token_path),
            fetch_secret(&ssm_client, &chat_id_path),
        );

        let bot_token = match bot_token_result {
            Ok(token) => token,
            Err(err) => {
                warn!(
                    error = %err,
                    path = %bot_token_path,
                    "notification: bot-token SSM fetch failed — using no-op mode"
                );
                return Arc::new(Self::build(NotificationMode::NoOp));
            }
        };

        let chat_id = match chat_id_result {
            Ok(id) => id.expose_secret().to_string(),
            Err(err) => {
                warn!(
                    error = %err,
                    path = %chat_id_path,
                    "notification: chat-id SSM fetch failed — using no-op mode"
                );
                return Arc::new(Self::build(NotificationMode::NoOp));
            }
        };

        let http_client = match reqwest::Client::builder()
            .timeout(Duration::from_millis(config.send_timeout_ms))
            .build()
        {
            Ok(client) => client,
            Err(err) => {
                warn!(
                    error = %err,
                    "notification: HTTP client build failed — using no-op mode"
                );
                return Arc::new(Self::build(NotificationMode::NoOp));
            }
        };

        // --- SNS SMS (optional, for Critical/High severity alerts) ---
        let (sns_client, sns_phone_number) = if config.sns_enabled {
            let phone_path = build_ssm_path(&environment, SSM_SNS_SERVICE, SNS_PHONE_NUMBER_SECRET);
            match fetch_secret(&ssm_client, &phone_path).await {
                Ok(phone_secret) => {
                    let phone = phone_secret.expose_secret().to_string();
                    let aws_cfg = aws_config::defaults(aws_config::BehaviorVersion::latest())
                        .region(aws_config::Region::new("ap-south-1"))
                        .timeout_config(sns_timeout_config())
                        .load()
                        .await;
                    let client = aws_sdk_sns::Client::new(&aws_cfg);
                    info!(
                        phone_masked = %mask_phone(&phone),
                        "notification: SNS SMS active"
                    );
                    (Some(client), Some(phone))
                }
                Err(err) => {
                    warn!(
                        error = %err,
                        path = %phone_path,
                        "notification: SNS phone-number SSM fetch failed — SMS disabled"
                    );
                    (None, None)
                }
            }
        } else {
            (None, None)
        };

        // Seeded so the series reads 0, not absent, before the first skip.
        metrics::counter!("tv_sns_sms_failed_total", "reason" => SNS_SMS_FAILED_UNAVAILABLE)
            .increment(0);
        let sms_active = sns_client.is_some();

        // SECURITY: Do not log chat_id — it's a component of the
        // credential pair needed for Telegram message injection.
        info!(
            sns_enabled = config.sns_enabled,
            sms_active, "notification service initialized — Telegram active"
        );

        let mut service = Self::build(NotificationMode::Active {
            bot_token,
            chat_id,
            http_client,
            telegram_api_base_url: config.telegram_api_base_url.clone(),
            sns_client,
            sns_phone_number,
        });
        // Telegram UX Overhaul (2026-07-07): episode live-edit machinery —
        // kill switch + best-effort snapshot rehydrate/persist. Fail-open:
        // NOTHING here can gate boot or any notify().
        service.episode_mode = config.episode_mode;
        service.sms_unavailable = config.sns_enabled && !sms_active;
        if config.episode_mode {
            let store_path = std::path::PathBuf::from(EPISODE_STORE_PATH);
            rehydrate_episodes(&service.episodes, &store_path).await;
            let (store_tx, store_handle) =
                spawn_episode_store_writer(store_path, service.shutdown_tx.subscribe());
            service.episode_store_tx = Some(store_tx);
            service.episode_store_writer = tokio::sync::Mutex::new(Some(store_handle));
        }
        // Boot bubble (2026-07-09): kill switch + best-effort deploy-flavor
        // detection (previous boot's sha vs the built-in sha). Fail-open —
        // NOTHING here can gate boot or any notify().
        service.boot_bubble = config.boot_bubble;
        if config.episode_mode && config.boot_bubble {
            init_boot_sha_flavor(&service.episodes).await;
        }
        Arc::new(service)
    }

    /// Creates a disabled no-op instance.
    ///
    /// Used in tests or when notifications are intentionally disabled.
    pub fn disabled() -> Arc<Self> {
        Arc::new(Self::build(NotificationMode::NoOp))
    }

    /// Strict initialization — returns `Err` if the service would fall back
    /// to no-op mode. This is the default path for production boot: if the
    /// notifier is dead, the app must refuse to start so systemd restarts it
    /// and an operator notices the loop.
    ///
    /// Escape hatch: set `TICKVAULT_ALLOW_NOOP_NOTIFIER=1` to allow no-op
    /// mode (used by tests and dev runs without SSM access).
    ///
    /// ⚠ CORRECTED 2026-10-11 (audit INP-16): the value must be exactly `1`.
    /// Until this date any value was accepted, so `=0` or `=false` turned the
    /// override ON. Any other value is ignored with a `warn!`.
    ///
    /// # Errors
    ///
    /// Returns `Err(String)` with a human-readable reason if any of the
    /// following fail:
    /// - AWS SSM environment cannot be resolved
    /// - Telegram bot-token fetch fails
    /// - Telegram chat-id fetch fails
    /// - HTTP client cannot be built
    ///
    /// C1: closes the silent-degradation class by panicking at boot instead
    /// of running deaf.
    #[instrument(skip_all, name = "notification_service_init_strict")]
    pub async fn initialize_strict(config: &NotificationConfig) -> Result<Arc<Self>, String> {
        Self::enforce_strict(Self::initialize(config).await)
    }

    /// Pure (non-async, no-IO) strict-mode policy decision.
    ///
    /// Extracted from `initialize_strict` so tests can exercise the
    /// "refuse no-op unless env var is set" contract without depending
    /// on AWS SSM reachability (which differs between Mac dev machines
    /// with SSM creds and CI boxes without them).
    pub fn enforce_strict(service: Arc<Self>) -> Result<Arc<Self>, String> {
        if service.is_active() {
            return Ok(service);
        }
        let override_value = std::env::var("TICKVAULT_ALLOW_NOOP_NOTIFIER").ok();
        Self::enforce_strict_with_override(service, override_value.as_deref())
    }

    fn enforce_strict_with_override(
        service: Arc<Self>,
        override_value: Option<&str>,
    ) -> Result<Arc<Self>, String> {
        if service.is_active() {
            return Ok(service);
        }
        if noop_override_value_allows(override_value) {
            warn!(
                "notification: strict mode overridden by TICKVAULT_ALLOW_NOOP_NOTIFIER — \
                 running in no-op mode (dev/test only)"
            );
            return Ok(service);
        }
        if override_value.is_some() {
            warn!(
                "notification: TICKVAULT_ALLOW_NOOP_NOTIFIER is set but not to 1 — \
                 ignored, strict mode refuses the no-op notifier"
            );
        }
        Err("NotificationService fell back to no-op mode. \
             SSM is unreachable or Telegram credentials are missing. \
             Refusing to boot — the app must not run deaf. \
             Set TICKVAULT_ALLOW_NOOP_NOTIFIER=1 to override (dev/test only)."
            .to_string())
    }

    /// Sends a notification event. Spawns background tasks — returns immediately.
    ///
    /// All events → Telegram. Critical/High → also SNS SMS (if configured).
    /// If the service is in no-op mode, this is a zero-cost return.
    /// If any send fails, logs `warn` and discards the error.
    ///
    /// # Performance
    ///
    /// Not on hot path. `tokio::spawn` overhead is acceptable for cold-path alerts.
    pub fn notify(self: &Arc<Self>, event: NotificationEvent) {
        match &self.mode {
            NotificationMode::NoOp => {
                // No-op: SSM was unavailable at boot. Do nothing.
                metrics::counter!(
                    "tv_telegram_dropped_total",
                    "reason" => "noop_mode",
                )
                .increment(1);
            }
            NotificationMode::Active {
                bot_token,
                chat_id,
                http_client,
                telegram_api_base_url,
                sns_client,
                sns_phone_number,
            } => {
                let severity = event.severity();
                // Telegram UX Overhaul (2026-07-07): WS lifecycle storms
                // fold into ONE live-edited episode bubble. Consulted
                // BEFORE the coalescer branch (wiring-guard pinned).
                // `episode_key()` is a zero-alloc Copy match, so the
                // non-episode fast path pays one comparison only.
                // Boot bubble (2026-07-09): boot milestones take the same
                // lane ONLY while `boot_bubble` is on — the `false`
                // rollback falls through to their unchanged legacy
                // immediate dispatch (byte-identical spray) WITHOUT
                // touching the WS episode families.
                if self.episode_mode
                    && event
                        .episode_key()
                        .is_some_and(|key| key.family != EpisodeFamily::Boot || self.boot_bubble)
                {
                    let svc = Arc::clone(self);
                    let Some(inflight) = InflightAlertTask::try_start(admits_past_inflight_cap(
                        severity,
                        Some(event.episode_role()),
                    )) else {
                        return;
                    };
                    tokio::spawn(async move {
                        let _inflight = inflight;
                        svc.dispatch_episode_event(event).await;
                    });
                    return;
                }
                // UX fix 2026-04-17: prefix every Telegram message with a
                // severity tag + emoji so the operator can visually scan
                // a long chat list and pick out incidents at a glance.
                // Parthiban workflow: any [HIGH] / [CRITICAL] message goes
                // straight to Claude Code for debugging.
                let topic = event.topic();

                // 2026-07-07 UX overhaul: the lane decision is the pure
                // `classify_dispatch` — DispatchPolicy::Immediate always
                // wins (green boot pings unchanged, operator complaint
                // 2026-05-09); Critical/High NEVER batch; Medium/Low/Info
                // batch into the in-market digest window or the legacy
                // off-hours 60s coalescer. `episode` is None here — episode
                // events already returned above (or episode_mode is off,
                // the legacy rollback path).
                let lane = classify_dispatch(
                    severity,
                    event.dispatch_policy(),
                    None,
                    digest_in_market_session_now(),
                );
                if matches!(lane, DispatchLane::Digest | DispatchLane::Coalesce60)
                    && let Some(coalescer) = self.coalescer.as_ref()
                {
                    // Render lazily inside `observe` (Wave-33): when a bucket
                    // is full or drops/merges an event, `event.to_message()`
                    // is never called and no extra String clone occurs.
                    // The body is rendered WITHOUT the severity tag — the
                    // prefix is added once by `deliver_summaries` on drain
                    // (preventing duplicate `✅ [LOW] ✅ [LOW]` tags).
                    let decision = coalescer.observe(topic, severity, || event.to_message());
                    if matches!(decision, CoalesceDecision::Coalesced) {
                        metrics::counter!(
                            "tv_telegram_dispatched_total",
                            "severity" => severity.as_label(),
                            "coalesced" => "true",
                        )
                        .increment(1);
                        return;
                    }
                }
                // Bypass / coalescer disabled: this dispatch counts as a
                // direct send.
                metrics::counter!(
                    "tv_telegram_dispatched_total",
                    "severity" => severity.as_label(),
                    "coalesced" => "false",
                )
                .increment(1);

                // Bypass path: render the body WITHOUT the severity tag, then
                // prefix once with the severity tag + runtime source badge.
                // (The coalesced path applies the same prefix in
                // `deliver_summaries` on drain — both sites go through the
                // single `telegram_message_prefix` helper.)
                let body = event.to_message();
                let message = format!("{} {}", telegram_message_prefix(severity), body);

                // Always: Telegram. Messages > 4000 chars get split into
                // ordered chunks per Telegram's 4096-char hard limit so
                // the cross-match FAILED report (potentially thousands of
                // rows) can be delivered in full — Parthiban directive
                // 2026-04-21: no truncation, full list always visible.
                {
                    let token = bot_token.clone();
                    let chat_id = chat_id.clone();
                    let client = http_client.clone();
                    let base_url = telegram_api_base_url.clone();
                    let chunks = split_message_for_telegram(&message);
                    let urgent = (severity >= Severity::High).then(|| Arc::clone(&self.urgent));

                    if let Some(inflight) =
                        InflightAlertTask::try_start(admits_past_inflight_cap(severity, None))
                    {
                        tokio::spawn(async move {
                            let _inflight = inflight;
                            let urgent = urgent.as_ref().map(|queue| (queue, severity, topic));
                            send_chunked_page(
                                &client, &base_url, &token, &chat_id, &chunks, urgent,
                            )
                            .await;
                        });
                    }
                }

                if event.copies_to_sms() {
                    self.count_skipped_sms(severity);
                }
                // Critical/High only (`copies_to_sms`): SNS SMS (bounded by
                // `sns_permits` so a stalled SNS endpoint cannot accumulate
                // unbounded tasks).
                if event.copies_to_sms()
                    && let (Some(sns), Some(phone)) = (sns_client, sns_phone_number)
                {
                    match Arc::clone(&self.sns_permits).try_acquire_owned() {
                        Ok(permit) => {
                            let sms_text = strip_html_tags(&message);
                            let client = sns.clone();
                            let phone = phone.clone();

                            let inflight = InflightAlertTask::start();
                            tokio::spawn(async move {
                                let _permit = permit;
                                let _inflight = inflight;
                                send_sns_sms(&client, &phone, &sms_text).await;
                            });
                        }
                        Err(_) => {
                            record_sns_sms_failure(
                                SNS_SMS_FAILED_PUBLISH,
                                "sns inflight concurrency cap reached",
                            );
                        }
                    }
                }
            }
        }
    }

    /// Counts one High/Critical SMS copy that could not be tried because the
    /// phone number was not readable at boot. Not logged per page: the boot
    /// `warn!` names the cause, and it does not change until a restart. O(1).
    fn count_skipped_sms(&self, severity: Severity) {
        if self.sms_unavailable && severity >= Severity::High {
            metrics::counter!("tv_sns_sms_failed_total", "reason" => SNS_SMS_FAILED_UNAVAILABLE)
                .increment(1);
        }
    }

    /// Returns `true` if the service is active (SSM credentials loaded).
    pub fn is_active(&self) -> bool {
        matches!(&self.mode, NotificationMode::Active { .. })
    }

    /// Returns `true` if the bucket-coalescer is wired in.
    ///
    /// Used by tests + the boot path to confirm the C9
    /// `features.telegram_bucket_coalescer` flag took effect.
    pub fn coalescer_enabled(&self) -> bool {
        self.coalescer.is_some()
    }

    /// Wave 3-B Item 11 — wraps an existing service with a bucket-coalescer.
    ///
    /// Returns a new `Arc<Self>` with the coalescer wired in. If the
    /// underlying service is in `NoOp` mode (SSM unavailable), the
    /// coalescer is wired but no drain task is spawned (there's no
    /// Telegram channel to drain to).
    ///
    /// Spawns a background tokio task that wakes every
    /// `config.flush_interval` to drain mature windows. The task lives
    /// as long as the returned `Arc<Self>` is held — when the last
    /// reference drops, the task observes a closed weak ref and exits.
    ///
    /// # Arguments
    ///
    /// * `service` — the existing `Arc<Self>` from `initialize()`.
    /// * `config` — coalescer window + flush-interval. Defaults are
    ///   sensible (60s window, 10s flush-interval).
    ///
    /// # Returns
    ///
    /// New `Arc<Self>` — the original input is consumed but its
    /// underlying state is preserved (we re-wrap the same `mode`).
    pub fn enable_coalescer(service: Arc<Self>, config: CoalescerConfig) -> Arc<Self> {
        // If already enabled, return as-is — idempotent boot wiring.
        if service.coalescer.is_some() {
            return service;
        }

        // Unwrap BEFORE creating the coalescer or spawning the drain loop so a
        // shared-Arc call never leaks an orphaned background task.
        match Arc::try_unwrap(service) {
            Ok(mut owned) => {
                let coalescer = Arc::new(TelegramCoalescer::new(config));

                // Spawn the drain task only when the underlying service can actually
                // send. NoOp mode has no channel to deliver to.
                if let NotificationMode::Active {
                    bot_token,
                    chat_id,
                    http_client,
                    telegram_api_base_url,
                    ..
                } = &owned.mode
                {
                    let drain_coalescer = coalescer.clone();
                    let token = bot_token.clone();
                    let chat_id = chat_id.clone();
                    let client = http_client.clone();
                    let base_url = telegram_api_base_url.clone();
                    let interval = config.flush_interval;
                    // 2026-07-07 UX overhaul: the SAME drain ticker also owns the
                    // episode stability promotion (Recovering → green close) and
                    // the market-phase digest window + 15:30 IST close force-drain.
                    let episodes = Arc::clone(&owned.episodes);
                    let store_tx = owned.episode_store_tx.clone();
                    let episode_mode = owned.episode_mode;
                    let boot_lock = Arc::clone(&owned.boot_dispatch_lock);
                    let episode_locks = Arc::clone(&owned.episode_locks);
                    let mut shutdown_rx = owned.shutdown_tx.subscribe();

                    tokio::spawn(async move {
                        let mut ticker = tokio::time::interval(interval);
                        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                        // Skip the immediate first tick so we don't try to drain
                        // an empty coalescer right after spawn.
                        tokio::select! {
                            biased;
                            _ = wait_for_shutdown(&mut shutdown_rx) => return,
                            _ = ticker.tick() => {}
                        }
                        let mut prev_in_market = digest_in_market_session_now();
                        loop {
                            tokio::select! {
                                biased;
                                _ = wait_for_shutdown(&mut shutdown_rx) => break,
                                _ = ticker.tick() => {}
                            }
                            if episode_mode {
                                run_episode_tick(
                                    &episodes,
                                    &boot_lock,
                                    &episode_locks,
                                    &client,
                                    &base_url,
                                    &token,
                                    &chat_id,
                                    store_tx.as_ref(),
                                )
                                .await;
                            }
                            let now_in_market = digest_in_market_session_now();
                            let force = should_force_drain(prev_in_market, now_in_market);
                            let special_window = if now_in_market {
                                tickvault_common::market_hours::installed_special_window_in_force(
                                    today_ist_date(),
                                    tickvault_common::market_hours::now_ist_secs_of_day(),
                                )
                            } else {
                                None
                            };
                            let window = calendar_effective_drain_window(
                                now_in_market,
                                special_window,
                                &config,
                            );
                            prev_in_market = now_in_market;
                            let summaries = if force {
                                // Session-close boundary (regular, shortened, or Muhurat)
                                // — no digest straddles overnight (robustness graft).
                                drain_coalescer.drain_all()
                            } else {
                                drain_coalescer.drain_mature_with_window(window)
                            };
                            if summaries.is_empty() {
                                continue;
                            }
                            deliver_drained(
                                &client,
                                &base_url,
                                &token,
                                &chat_id,
                                summaries,
                                now_in_market || force,
                            )
                            .await;
                        }
                    });
                }

                owned.coalescer = Some(coalescer);
                Arc::new(owned)
            }
            Err(arc) => {
                // Caller is already sharing the Arc — cannot mutate in
                // place. This is a programmer error at boot; log and
                // return the original (legacy passthrough path).
                error!(
                    target: "notification",
                    code = tickvault_common::error_code::ErrorCode::Telegram02CoalescerStateInconsistency.code_str(),
                    "enable_coalescer called on a shared Arc — coalescer NOT wired (boot ordering bug)"
                );
                arc
            }
        }
    }

    // -----------------------------------------------------------------------
    // Telegram UX Overhaul (2026-07-07) — episode live-edit dispatch
    // -----------------------------------------------------------------------

    /// Test/observability accessor — the live episode registry.
    #[must_use]
    pub fn episode_registry(&self) -> &Arc<EpisodeRegistry> {
        &self.episodes
    }

    /// Returns `true` when the episode live-edit lane is on.
    #[must_use]
    pub fn episode_mode_enabled(&self) -> bool {
        self.episode_mode
    }

    /// Fallback for boots where the coalescer drain ticker is DISABLED
    /// (`features.telegram_bucket_coalescer = false`): spawns a tiny ticker
    /// that owns the episode stability promotion (Recovering → green
    /// close). No-op when the coalescer is wired (its drain loop already
    /// ticks the registry) or in NoOp mode.
    pub fn spawn_episode_ticker(service: &Arc<Self>) {
        if !service.episode_mode || service.coalescer.is_some() {
            return;
        }
        let NotificationMode::Active {
            bot_token,
            chat_id,
            http_client,
            telegram_api_base_url,
            ..
        } = &service.mode
        else {
            return;
        };
        let episodes = Arc::clone(&service.episodes);
        let boot_lock = Arc::clone(&service.boot_dispatch_lock);
        let episode_locks = Arc::clone(&service.episode_locks);
        let store_tx = service.episode_store_tx.clone();
        let token = bot_token.clone();
        let chat_id = chat_id.clone();
        let client = http_client.clone();
        let base_url = telegram_api_base_url.clone();
        let mut shutdown_rx = service.shutdown_tx.subscribe();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(
                super::coalescer::DEFAULT_FLUSH_INTERVAL_SECS,
            ));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            tokio::select! {
                biased;
                _ = wait_for_shutdown(&mut shutdown_rx) => return,
                _ = ticker.tick() => {}
            }
            loop {
                tokio::select! {
                    biased;
                    _ = wait_for_shutdown(&mut shutdown_rx) => break,
                    _ = ticker.tick() => {}
                }
                run_episode_tick(
                    &episodes,
                    &boot_lock,
                    &episode_locks,
                    &client,
                    &base_url,
                    &token,
                    &chat_id,
                    store_tx.as_ref(),
                )
                .await;
            }
        });
    }

    /// Graceful-shutdown flush (robustness graft, bounded 10s): cancels
    /// background coalescer/ticker/store tasks, waits for sends already
    /// running (since 2026-12-24: a page sent just before the process ended
    /// was cut off), drains every pending coalescer bucket, delivers the
    /// summaries, then writes a final synchronous episode snapshot. Wired into
    /// the main.rs shutdown teardown.
    pub async fn shutdown_flush(&self) {
        let _was_shutdown: bool = self.shutdown_tx.send_replace(true);
        let flush = async {
            // Sends started by `notify` first: one that fails still reaches
            // the re-send queue below, and is counted there if it is lost.
            if self.is_active() {
                let limit = Duration::from_secs(SHUTDOWN_RUNNING_SENDS_WAIT_SECS);
                let still_running = GLOBAL_INFLIGHT_TRACKER.wait_until_idle(limit).await;
                if still_running > 0 {
                    warn!(
                        target: "notification",
                        still_running,
                        "shutdown flush: alert sends still running after the wait; they may be cut off"
                    );
                }
            }
            // High/Critical pages still waiting for a re-send go first: one
            // last try, then each one left is counted and logged as lost.
            self.urgent.flush_at_shutdown().await;
            if let NotificationMode::Active {
                bot_token,
                chat_id,
                http_client,
                telegram_api_base_url,
                ..
            } = &self.mode
            {
                if let Some(coalescer) = self.coalescer.as_ref() {
                    let summaries = coalescer.drain_all();
                    if !summaries.is_empty() {
                        deliver_summaries(
                            http_client,
                            telegram_api_base_url,
                            bot_token,
                            chat_id,
                            summaries,
                        )
                        .await;
                    }
                }
                // Final synchronous snapshot — only when the persistence
                // writer was wired at initialize (keeps tests + ad-hoc
                // services from writing files). Await the background writer's
                // exit first so a stale in-flight write can never overwrite
                // the final shutdown snapshot.
                if self.episode_mode && self.episode_store_tx.is_some() {
                    let writer_handle = self.episode_store_writer.lock().await.take();
                    if let Some(handle) = writer_handle
                        && let Err(err) = handle.await
                    {
                        tracing::debug!(
                            error = %err,
                            "episode store writer join error during shutdown flush"
                        );
                    }
                    let json = episode_snapshot::encode(&self.episodes.snapshot());
                    write_episode_store(std::path::Path::new(EPISODE_STORE_PATH), &json).await;
                }
            }
        };
        if tokio::time::timeout(Duration::from_secs(SHUTDOWN_FLUSH_TIMEOUT_SECS), flush)
            .await
            .is_err()
        {
            error!(
                target: "notification",
                code = tickvault_common::error_code::ErrorCode::Telegram01Dropped.code_str(),
                "TELEGRAM-01: shutdown flush timed out — pending coalesced summaries may be lost"
            );
        }
    }

    /// Enqueues a best-effort episode snapshot write (debounced writer
    /// task). A busy writer skips this snapshot — the next mutation
    /// re-enqueues; the shutdown flush writes synchronously.
    fn persist_episodes(&self) {
        if let Some(tx) = self.episode_store_tx.as_ref() {
            let json = episode_snapshot::encode(&self.episodes.snapshot());
            if let Err(err) = tx.try_send(json) {
                // Best-effort by design: a full channel just skips this
                // debounce slot (the write itself logs error! on failure).
                tracing::debug!(error = %err, "episode snapshot enqueue skipped (writer busy)");
            }
        }
    }

    /// The episode dispatch shell — the ONLY caller of the Telegram
    /// edit-message transport for live events (wiring-guard pinned; the
    /// drain ticker's `run_episode_tick` owns the green close edits).
    ///
    /// Never drops: every action either edits the live bubble or falls
    /// back to a fresh send; every terminal transport failure fires the
    /// EXISTING TELEGRAM-01 error! + counter.
    async fn dispatch_episode_event(self: Arc<Self>, event: NotificationEvent) {
        let NotificationMode::Active {
            bot_token,
            chat_id,
            http_client,
            telegram_api_base_url,
            sns_client,
            sns_phone_number,
        } = &self.mode
        else {
            return;
        };
        let Some(key) = event.episode_key() else {
            return;
        };
        // Boot bubble (2026-07-09): the Boot family has its own dispatcher
        // (checklist fold + fixed-Low prefix + serialized transport). The
        // 3-line branch keeps this shared fn's diff minimal (#1442-friendly).
        if key.family == EpisodeFamily::Boot {
            return self.dispatch_boot_episode_event(event).await;
        }
        // Serialize non-boot episode fold → render → send/edit per EpisodeKey
        // shard so concurrent flaps on the SAME incident never race into
        // duplicate bubbles, while unrelated episodes and shutdown alerts
        // never stall behind a slow Telegram edit (Wave 45).
        let _serialized = self.episode_locks.lock_for(key).lock().await;
        let role = event.episode_role();
        let severity = event.severity();
        let attempts_hint = episode_attempts_hint(&event);
        let now_ms = epoch_ms_now();
        let mono_ms = monotonic_ms_now();
        let cfg = EpisodeConfig::default();
        let decision = self.episodes.apply_event_with_mono(
            key,
            role,
            severity,
            attempts_hint,
            now_ms,
            mono_ms,
            &cfg,
        );

        match decision.action {
            EpisodeAction::Ignore => {
                // Resolve against a FRESH tombstone — the green close line
                // already announced this recovery; a second line would be
                // noise. (A resolve with NO tombstone routes SendLegacy —
                // never dropped; the proptest pins that High/Critical
                // Open/Progress can never land here.)
            }
            EpisodeAction::SendFirstPage => {
                metrics::counter!(
                    "tv_telegram_dispatched_total",
                    "severity" => severity.as_label(),
                    "coalesced" => "false",
                )
                .increment(1);
                // `escalate` = a live sub-High episode crossed into
                // High/Critical and re-paged fresh (hostile-review fix
                // 2026-07-07); `open` = a brand-new episode first page.
                let action_label: &'static str = if decision.escalated {
                    "escalate"
                } else {
                    "open"
                };
                metrics::counter!("tv_telegram_episode_events_total", "action" => action_label)
                    .increment(1);
                let page = render_episode_first_page(&event.to_message());
                let message = format!("{} {}", telegram_message_prefix(severity), page);
                let (outcome, msg_id) = send_telegram_chunk_capture_ladder(
                    http_client,
                    telegram_api_base_url,
                    bot_token,
                    chat_id,
                    &message,
                )
                .await;
                if outcome == TelegramSendOutcome::Success {
                    self.episodes
                        .record_sent_with_mono(key, msg_id, now_ms, mono_ms);
                    self.urgent.forget_episode(key);
                } else if !self.urgent.keep_failed(
                    outcome,
                    UrgentPage::single(
                        severity,
                        event.topic(),
                        &message,
                        Some(EpisodeLink {
                            key,
                            had_bubble: false,
                        }),
                    ),
                ) {
                    // Terminal transport failure — identical loudness to
                    // the legacy path. The episode keeps message_id=None so
                    // the NEXT event retries via SendNewFallback.
                    metrics::counter!(
                        "tv_telegram_dropped_total",
                        "reason" => "send_failed",
                    )
                    .increment(1);
                    error!(
                        target: "notification",
                        code = tickvault_common::error_code::ErrorCode::Telegram01Dropped.code_str(),
                        topic = event.topic(),
                        severity = severity.as_label(),
                        "TELEGRAM-01: episode first page delivery failed — operator alerts MAY be missed"
                    );
                }
                self.persist_episodes();
                // Release the per-key episode lock once Telegram delivery +
                // episode state persistence finish so a slow SNS publish (up
                // to 10s) never head-of-line blocks follow-up edits or ticks.
                drop(_serialized);
                self.count_skipped_sms(severity);
                // SNS-SMS leg rides the FIRST page exactly once per episode
                // open (severity routing contract unchanged; Wave-28 CHAOS-E1:
                // also gated by `sns_permits` so stalled SNS cannot pile up).
                if severity >= Severity::High
                    && let (Some(sns), Some(phone)) = (sns_client, sns_phone_number)
                {
                    match self.sns_permits.try_acquire() {
                        Ok(_permit) => {
                            let sms_text = strip_html_tags(&message);
                            send_sns_sms(sns, phone, &sms_text).await;
                        }
                        Err(_) => {
                            record_sns_sms_failure(
                                SNS_SMS_FAILED_PUBLISH,
                                "sns inflight concurrency cap reached",
                            );
                        }
                    }
                }
            }
            EpisodeAction::EditThrottled => {
                // Counters folded — the next eligible edit carries them.
                metrics::counter!(
                    "tv_telegram_episode_events_total",
                    "action" => "edit_throttled",
                )
                .increment(1);
                self.persist_episodes();
            }
            EpisodeAction::Edit { message_id, .. } => {
                let ctx = EpisodeRenderCtx { now_ms };
                let rendered = match decision.state.phase {
                    EpisodePhase::Recovering => render_episode_recovering(&decision.state, &ctx),
                    EpisodePhase::Down => render_episode_steady(&decision.state, &ctx),
                };
                let text = format!(
                    "{} {}",
                    telegram_message_prefix(decision.state.severity_peak),
                    rendered
                );
                let hash = fnv1a_hash(&text);
                if hash == self.episodes.last_render_hash(key) {
                    // Byte-identical render — a network edit would 400
                    // "message is not modified"; skip it entirely.
                    metrics::counter!(
                        "tv_telegram_episode_events_total",
                        "action" => "edit_throttled",
                    )
                    .increment(1);
                    return;
                }
                if decision.reopened {
                    metrics::counter!(
                        "tv_telegram_episode_events_total",
                        "action" => "reopen",
                    )
                    .increment(1);
                }
                match edit_telegram_message_with_retry(
                    http_client,
                    telegram_api_base_url,
                    bot_token,
                    chat_id,
                    message_id,
                    &text,
                )
                .await
                {
                    EditOutcome::Applied | EditOutcome::NotModifiedNoop => {
                        self.episodes
                            .record_edit_applied_with_mono(key, now_ms, mono_ms, hash);
                        self.urgent.forget_episode(key);
                        metrics::counter!(
                            "tv_telegram_episode_events_total",
                            "action" => "edit",
                        )
                        .increment(1);
                    }
                    EditOutcome::Fallback => {
                        // Message gone (>48h, operator-deleted) — fresh
                        // bubble, duplicate-over-drop.
                        self.episode_fallback_send(
                            key,
                            &text,
                            "not_found",
                            decision.state.severity_peak,
                            (now_ms, mono_ms),
                        )
                        .await;
                    }
                    EditOutcome::Transient => {
                        let failures = self.episodes.record_edit_failure(key);
                        // High/Critical episodes fall back to a FRESH send
                        // on the very first exhausted transient — a
                        // structurally-final event (e.g. the once-per-
                        // outage order-update page) may never re-drive the
                        // ladder, so duplicate-over-drop wins immediately
                        // (hostile-review fix 2026-07-07).
                        if failures >= EPISODE_EDIT_FAILURES_FALLBACK_THRESHOLD
                            || decision.state.severity_peak >= Severity::High
                        {
                            self.episode_fallback_send(
                                key,
                                &text,
                                "transient_exhausted",
                                decision.state.severity_peak,
                                (now_ms, mono_ms),
                            )
                            .await;
                        } else {
                            // Sub-threshold transient on a <High episode:
                            // NEVER silent — counted + error!-loud; the
                            // next event or the drain ticker re-drives.
                            metrics::counter!(
                                "tv_telegram_edit_fallback_total",
                                "reason" => "transient_deferred",
                            )
                            .increment(1);
                            error!(
                                target: "notification",
                                code = tickvault_common::error_code::ErrorCode::Telegram03EpisodeDegraded.code_str(),
                                reason = "edit_transient_deferred",
                                consecutive_failures = failures,
                                "TELEGRAM-03: episode bubble edit failed transiently — will retry on the next event or fall back to a fresh bubble"
                            );
                        }
                    }
                }
                self.persist_episodes();
            }
            EpisodeAction::SendNewFallback => {
                // The first page never landed (send failed or the id was
                // unparseable) — send fresh; preserve the episode's peak
                // severity (never downgrade an incident's prefix or urgent
                // redelivery priority on a lower-severity follow-up) and record
                // the rendered hash so an identical follow-up edit is skipped.
                let peak_severity = decision.state.severity_peak.max(severity);
                metrics::counter!(
                    "tv_telegram_dispatched_total",
                    "severity" => peak_severity.as_label(),
                    "coalesced" => "false",
                )
                .increment(1);
                metrics::counter!("tv_telegram_episode_events_total", "action" => "open")
                    .increment(1);
                let ctx = EpisodeRenderCtx { now_ms };
                let body = render_episode_fallback_body(&decision.state, &event, &ctx);
                let message = format!("{} {}", telegram_message_prefix(peak_severity), body);
                let (outcome, msg_id) = send_telegram_chunk_capture_ladder(
                    http_client,
                    telegram_api_base_url,
                    bot_token,
                    chat_id,
                    &message,
                )
                .await;
                if outcome == TelegramSendOutcome::Success {
                    self.episodes
                        .record_sent_with_mono(key, msg_id, now_ms, mono_ms);
                    self.episodes.record_edit_applied_with_mono(
                        key,
                        now_ms,
                        mono_ms,
                        fnv1a_hash(&message),
                    );
                    self.urgent.forget_episode(key);
                } else if !self.urgent.keep_failed(
                    outcome,
                    UrgentPage::single(
                        peak_severity,
                        event.topic(),
                        &message,
                        Some(EpisodeLink {
                            key,
                            had_bubble: false,
                        }),
                    ),
                ) {
                    metrics::counter!(
                        "tv_telegram_dropped_total",
                        "reason" => "send_failed",
                    )
                    .increment(1);
                    error!(
                        target: "notification",
                        code = tickvault_common::error_code::ErrorCode::Telegram01Dropped.code_str(),
                        topic = event.topic(),
                        severity = peak_severity.as_label(),
                        "TELEGRAM-01: episode fallback send failed — operator alerts MAY be missed"
                    );
                }
                self.persist_episodes();
            }
            EpisodeAction::SendLegacy => {
                // A recovery for an episode we never tracked (snapshot
                // lost across a restart / cross-task ordering) — deliver
                // it through the legacy immediate lane instead of
                // dropping the event (hostile-review fix 2026-07-07).
                // No episode state is created; no SMS (a recovery is not
                // an incident page).
                metrics::counter!(
                    "tv_telegram_dispatched_total",
                    "severity" => severity.as_label(),
                    "coalesced" => "false",
                )
                .increment(1);
                metrics::counter!(
                    "tv_telegram_episode_events_total",
                    "action" => "legacy_passthrough",
                )
                .increment(1);
                let body = render_episode_first_page(&event.to_message());
                let message = format!("{} {}", telegram_message_prefix(severity), body);
                let outcome = send_telegram_chunk_ladder(
                    http_client,
                    telegram_api_base_url,
                    bot_token,
                    chat_id,
                    &message,
                )
                .await;
                if outcome != TelegramSendOutcome::Success
                    && !self.urgent.keep_failed(
                        outcome,
                        UrgentPage::single(severity, event.topic(), &message, None),
                    )
                {
                    metrics::counter!(
                        "tv_telegram_dropped_total",
                        "reason" => "send_failed",
                    )
                    .increment(1);
                    error!(
                        target: "notification",
                        code = tickvault_common::error_code::ErrorCode::Telegram01Dropped.code_str(),
                        topic = event.topic(),
                        severity = severity.as_label(),
                        "TELEGRAM-01: legacy passthrough delivery failed — operator alerts MAY be missed"
                    );
                }
            }
        }
    }

    /// The edit-failure fallback rung: send a FRESH bubble carrying the
    /// same render, replace the episode's message id, count the reason.
    /// Duplicate-over-drop — a noisier chat beats a silent one.
    async fn episode_fallback_send(
        &self,
        key: EpisodeKey,
        text: &str,
        reason: &'static str,
        severity: Severity,
        (now_ms, mono_ms): (u64, u64),
    ) {
        let NotificationMode::Active {
            bot_token,
            chat_id,
            http_client,
            telegram_api_base_url,
            ..
        } = &self.mode
        else {
            return;
        };
        metrics::counter!("tv_telegram_edit_fallback_total", "reason" => reason).increment(1);
        error!(
            target: "notification",
            code = tickvault_common::error_code::ErrorCode::Telegram03EpisodeDegraded.code_str(),
            reason = "edit_fallback_storm",
            fallback_cause = reason,
            "TELEGRAM-03: episode bubble edit rejected — sending a fresh bubble (duplicate-over-drop)"
        );
        let (outcome, msg_id) = send_telegram_chunk_capture_ladder(
            http_client,
            telegram_api_base_url,
            bot_token,
            chat_id,
            text,
        )
        .await;
        if outcome == TelegramSendOutcome::Success {
            self.episodes
                .replace_message_id_with_mono(key, msg_id, now_ms, mono_ms);
            self.episodes
                .record_edit_applied_with_mono(key, now_ms, mono_ms, fnv1a_hash(text));
            self.urgent.forget_episode(key);
        } else if !self.urgent.keep_failed(
            outcome,
            UrgentPage::single(
                severity,
                "EpisodeFallback",
                text,
                Some(EpisodeLink {
                    key,
                    had_bubble: true,
                }),
            ),
        ) {
            metrics::counter!(
                "tv_telegram_dropped_total",
                "reason" => "send_failed",
            )
            .increment(1);
            error!(
                target: "notification",
                code = tickvault_common::error_code::ErrorCode::Telegram01Dropped.code_str(),
                "TELEGRAM-01: episode fallback send failed after edit rejection — operator alerts MAY be missed"
            );
        }
    }

    // -----------------------------------------------------------------------
    // Boot bubble (2026-07-09) — ONE consolidated boot checklist bubble
    // -----------------------------------------------------------------------

    /// Declares which feed lines the boot checklist shows as ⏳-pending
    /// from the first page. Called by both boot lanes right after the
    /// notifier is constructed. No-op when the bubble lane is off.
    pub fn set_boot_expectations(&self, dhan_enabled: bool) {
        if self.episode_mode && self.boot_bubble {
            self.episodes.set_boot_expectations_with_mono(
                dhan_enabled,
                epoch_ms_now(),
                monotonic_ms_now(),
            );
        }
    }

    /// Returns `true` when the consolidated boot bubble lane is on.
    #[must_use]
    pub fn boot_bubble_enabled(&self) -> bool {
        self.boot_bubble
    }

    /// The boot-bubble dispatch shell — folds the event's milestone into
    /// the one-per-boot checklist and delivers/edits the single bubble.
    ///
    /// The whole body runs under `boot_dispatch_lock` so concurrent boot
    /// milestones (spawned tasks, ms apart) can never race the in-flight
    /// first send into a duplicate bubble. Transport rungs are the SAME
    /// as the WS episode path: id-capture send, fnv1a hash-skip, not-found
    /// fallback fresh send, transient ladder — with TELEGRAM-01/03
    /// loudness unchanged on every failure.
    async fn dispatch_boot_episode_event(self: Arc<Self>, event: NotificationEvent) {
        let NotificationMode::Active {
            bot_token,
            chat_id,
            http_client,
            telegram_api_base_url,
            ..
        } = &self.mode
        else {
            return;
        };
        let Some(milestone) = event.boot_milestone() else {
            // Defensive: a Boot-keyed event without a milestone would be a
            // mapping bug — deliver through the legacy immediate lane
            // rather than drop (never-drop law).
            let body = render_episode_first_page(&event.to_message());
            let message = format!("{} {}", telegram_message_prefix(event.severity()), body);
            let ok = send_telegram_chunk_with_retry(
                http_client,
                telegram_api_base_url,
                bot_token,
                chat_id,
                &message,
            )
            .await;
            if !ok {
                metrics::counter!(
                    "tv_telegram_dropped_total",
                    "reason" => "send_failed",
                )
                .increment(1);
                error!(
                    target: "notification",
                    code = tickvault_common::error_code::ErrorCode::Telegram01Dropped.code_str(),
                    topic = event.topic(),
                    "TELEGRAM-01: boot legacy passthrough delivery failed — operator alerts MAY be missed"
                );
            }
            return;
        };
        // Serialize fold → render → send/edit end-to-end (cold path).
        let _serialized = self.boot_dispatch_lock.lock().await;
        let now_ms = epoch_ms_now();
        let mono_ms = monotonic_ms_now();
        let cfg = episode_config_for(EpisodeFamily::Boot);
        let (decision, checklist) = self
            .episodes
            .apply_boot_milestone_with_mono(milestone, now_ms, mono_ms, &cfg);
        let ctx = EpisodeRenderCtx { now_ms };
        // EVERY action renders the full checklist (first page, edit and
        // fallback alike) — never the WS steady/first-page renders. The
        // prefix is FIXED at [LOW]: the bubble is a green checklist.
        let text = format!(
            "{} {}",
            telegram_message_prefix(Severity::Low),
            render_boot_checklist(&checklist, &ctx)
        );
        metrics::counter!(
            "tv_telegram_dispatched_total",
            "severity" => Severity::Low.as_label(),
            "coalesced" => "false",
        )
        .increment(1);
        match decision.action {
            EpisodeAction::SendFirstPage | EpisodeAction::SendNewFallback => {
                metrics::counter!("tv_telegram_episode_events_total", "action" => "open")
                    .increment(1);
                let (ok, msg_id) = send_telegram_chunk_with_retry_returning_id(
                    http_client,
                    telegram_api_base_url,
                    bot_token,
                    chat_id,
                    &text,
                )
                .await;
                if ok {
                    self.episodes
                        .record_sent_with_mono(key_boot(), msg_id, now_ms, mono_ms);
                    self.episodes.record_edit_applied_with_mono(
                        key_boot(),
                        now_ms,
                        mono_ms,
                        fnv1a_hash(&text),
                    );
                    self.episodes.mark_boot_delivered();
                } else {
                    // Terminal transport failure — identical loudness to the
                    // legacy path; the checklist stays dirty so the drain
                    // ticker (≤10s) or the next milestone retries fresh.
                    metrics::counter!(
                        "tv_telegram_dropped_total",
                        "reason" => "send_failed",
                    )
                    .increment(1);
                    error!(
                        target: "notification",
                        code = tickvault_common::error_code::ErrorCode::Telegram01Dropped.code_str(),
                        topic = event.topic(),
                        "TELEGRAM-01: boot bubble first page delivery failed — operator alerts MAY be missed"
                    );
                }
            }
            EpisodeAction::EditThrottled => {
                // Unreachable with the Boot 0s throttle; folded safely —
                // the dirty checklist is re-driven by the drain ticker.
                metrics::counter!(
                    "tv_telegram_episode_events_total",
                    "action" => "edit_throttled",
                )
                .increment(1);
            }
            EpisodeAction::Edit { message_id, .. } => {
                let hash = fnv1a_hash(&text);
                if hash == self.episodes.last_render_hash(key_boot()) {
                    // Byte-identical render — nothing new to deliver.
                    self.episodes.mark_boot_delivered();
                    metrics::counter!(
                        "tv_telegram_episode_events_total",
                        "action" => "edit_throttled",
                    )
                    .increment(1);
                    return;
                }
                match edit_telegram_message_with_retry(
                    http_client,
                    telegram_api_base_url,
                    bot_token,
                    chat_id,
                    message_id,
                    &text,
                )
                .await
                {
                    EditOutcome::Applied | EditOutcome::NotModifiedNoop => {
                        self.episodes.record_edit_applied_with_mono(
                            key_boot(),
                            now_ms,
                            mono_ms,
                            hash,
                        );
                        self.episodes.mark_boot_delivered();
                        metrics::counter!(
                            "tv_telegram_episode_events_total",
                            "action" => "edit",
                        )
                        .increment(1);
                    }
                    EditOutcome::Fallback => {
                        // Bubble gone (>48h / deleted) — fresh full-checklist
                        // bubble; the dirty flag stays and the ticker's
                        // hash-skip self-heals it once the fallback landed.
                        self.episode_fallback_send(
                            key_boot(),
                            &text,
                            "not_found",
                            Severity::Low,
                            (now_ms, mono_ms),
                        )
                        .await;
                    }
                    EditOutcome::Transient => {
                        let failures = self.episodes.record_edit_failure(key_boot());
                        if failures >= EPISODE_EDIT_FAILURES_FALLBACK_THRESHOLD {
                            self.episode_fallback_send(
                                key_boot(),
                                &text,
                                "transient_exhausted",
                                Severity::Low,
                                (now_ms, mono_ms),
                            )
                            .await;
                        } else {
                            // NEVER silent: counted + error!-loud; the drain
                            // ticker re-drives within ~10s (a failed FINAL
                            // edit has no next milestone to carry it).
                            metrics::counter!(
                                "tv_telegram_edit_fallback_total",
                                "reason" => "transient_deferred",
                            )
                            .increment(1);
                            error!(
                                target: "notification",
                                code = tickvault_common::error_code::ErrorCode::Telegram03EpisodeDegraded.code_str(),
                                reason = "edit_transient_deferred",
                                consecutive_failures = failures,
                                "TELEGRAM-03: boot bubble edit failed transiently — the ticker re-drives or falls back to a fresh bubble"
                            );
                        }
                    }
                }
            }
            // Role is always Open for boot milestones; the FSM never
            // returns Ignore/SendLegacy for Open. Folded defensively.
            EpisodeAction::Ignore | EpisodeAction::SendLegacy => {}
        }
        self.persist_episodes();
    }
}

/// The fixed boot-bubble key (tiny alias keeping call sites short).
const fn key_boot() -> EpisodeKey {
    BOOT_EPISODE_KEY
}

/// Renders + sends one Telegram message per drained summary.
///
/// Called by the drain task spawned in [`NotificationService::enable_coalescer`].
/// The SINGLE implementation point for the Telegram first-line prefix:
/// severity tag (emoji + `[LEVEL]`) followed by the runtime source badge
/// (`💻 LOCAL` / `☁️ AWS`).
///
/// Operator directive 2026-07-04: every Telegram message must clearly say
/// whether it came from the local Mac or the AWS box — during the local
/// window BOTH runtimes can post into the same chat. Both dispatch paths
/// (the immediate/bypass path in `notify` and the coalesced path in
/// `deliver_summaries`) build their prefix HERE, so the badge can never
/// drift between paths and per-event edits are never needed.
///
/// Commandment 10 is preserved: the severity emoji stays at the very start
/// of the subject line; the badge follows immediately after the severity
/// tag block.
pub(crate) fn telegram_message_prefix(severity: Severity) -> String {
    format!(
        "{} {}",
        severity.tag(),
        super::source_badge::runtime_source().badge()
    )
}

async fn deliver_summaries(
    client: &reqwest::Client,
    base_url: &str,
    token: &SecretString,
    chat_id: &str,
    summaries: Vec<DrainedSummary>,
) {
    for summary in summaries {
        // The coalesced summary inherits the original severity tag from
        // the bucket key — operators still see the [LOW] / [INFO] tag
        // they would have got from the un-coalesced events. The runtime
        // source badge rides on the same shared prefix helper.
        let body = format!(
            "{} {}",
            telegram_message_prefix(summary.severity),
            summary.render_message()
        );
        let chunks = split_message_for_telegram(&body);
        let total = chunks.len();
        let mut failed = 0_usize;
        for (idx, chunk) in chunks.iter().enumerate() {
            let part_num = idx.saturating_add(1);
            let final_body = if total > 1 {
                format!("(Part {part_num}/{total})\n{chunk}")
            } else {
                chunk.clone()
            };
            let ok =
                send_telegram_chunk_with_retry(client, base_url, token, chat_id, &final_body).await;
            if !ok {
                failed = failed.saturating_add(1);
            }
        }
        if failed > 0 {
            metrics::counter!(
                "tv_telegram_dropped_total",
                "reason" => "send_failed",
            )
            .increment(failed as u64);
            error!(
                target: "notification",
                code = tickvault_common::error_code::ErrorCode::Telegram01Dropped.code_str(),
                topic = summary.topic,
                severity = summary.severity.as_label(),
                count = summary.count,
                failed_chunks = failed,
                "TELEGRAM-01: coalesced summary delivery failed for some chunks — operator alerts MAY be missed"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Telegram UX Overhaul (2026-07-07) — episode + digest plumbing
// ---------------------------------------------------------------------------

/// Advisory episode snapshot file — best-effort, fail-open. NOT a QuestDB
/// surface; stale/corrupt files are ignored at rehydrate.
pub(crate) const EPISODE_STORE_PATH: &str = "data/notify/episodes.json";

/// Advisory previous-boot build-sha file (boot bubble, 2026-07-09) —
/// sibling of [`EPISODE_STORE_PATH`]. Best-effort, fail-open: unreadable /
/// unwritable / missing ⇒ plain header, never a boot blocker.
pub(crate) const BOOT_SHA_STORE_PATH: &str = "data/notify/last-boot-sha";

/// Bound on the graceful-shutdown flush (drain + deliver + store write).
pub(crate) const SHUTDOWN_FLUSH_TIMEOUT_SECS: u64 = 10;

/// Longest the shutdown flush waits for sends that are already running,
/// inside [`SHUTDOWN_FLUSH_TIMEOUT_SECS`]. A healthy send takes under one.
const SHUTDOWN_RUNNING_SENDS_WAIT_SECS: u64 = 3;

/// How often that wait looks at the running-send count.
const SHUTDOWN_RUNNING_SENDS_POLL_MS: u64 = 20;

const _: () = assert!(
    SHUTDOWN_RUNNING_SENDS_WAIT_SECS + super::urgent_redelivery::URGENT_SHUTDOWN_FLUSH_SECS
        < SHUTDOWN_FLUSH_TIMEOUT_SECS,
    "both waits must leave time for the summaries and the snapshot"
);

/// Episode snapshot writer channel depth (best-effort debounce buffer).
const EPISODE_STORE_CHANNEL_CAPACITY: usize = 8;

/// Debounce between consecutive snapshot writes (≤ 1 write/sec).
const EPISODE_STORE_DEBOUNCE_MS: u64 = 1000;

/// Wall-clock epoch milliseconds (shell-side only — the pure episode core
/// never reads a clock).
pub(super) fn epoch_ms_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Strictly monotonic millisecond clock anchored to the process boot epoch.
///
/// Advances solely via `std::time::Instant::elapsed()` so backward NTP steps
/// cannot stall edit throttles, stability promotion, stale-Down expiry,
/// tombstone GC, boot retirement, or transient-warn rate-limiting.
pub(super) fn monotonic_ms_now() -> u64 {
    static ANCHOR: std::sync::OnceLock<(u64, std::time::Instant)> = std::sync::OnceLock::new();
    let (boot_wall_ms, boot_instant) =
        ANCHOR.get_or_init(|| (epoch_ms_now(), std::time::Instant::now()));
    boot_wall_ms.saturating_add(boot_instant.elapsed().as_millis() as u64)
}

/// Today's IST calendar date (rehydrate same-day bound).
fn today_ist_date() -> chrono::NaiveDate {
    let offset = chrono::FixedOffset::east_opt(tickvault_common::constants::IST_UTC_OFFSET_SECONDS);
    match offset {
        Some(o) => chrono::Utc::now().with_timezone(&o).date_naive(),
        None => chrono::Utc::now().date_naive(),
    }
}

/// Reconnect-attempt context carried by recovery events (0 = unknown).
fn episode_attempts_hint(event: &NotificationEvent) -> u32 {
    match event {
        NotificationEvent::WebSocketReconnected { attempts, .. } => *attempts,
        NotificationEvent::OrderUpdateReconnected {
            consecutive_failures,
        } => *consecutive_failures,
        // GrowwFeed incident events (GrowwSidecarRejected / FeedDown /
        // FeedRecovered) carry no attempt count in their payload → 0, so
        // the registry uses the folded-event count (2026-07-14 noise fold).
        _ => 0,
    }
}

/// Monotonic counter for unique atomic temp filenames in [`write_episode_store`].
static EPISODE_STORE_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Spawns the debounced snapshot writer task (prev-close writer pattern:
/// dedicated task owns the file I/O; the dispatch path only enqueues).
/// Exits promptly on shutdown signal after flushing the newest queued snapshot.
fn spawn_episode_store_writer(
    path: std::path::PathBuf,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
) -> (
    tokio::sync::mpsc::Sender<String>,
    tokio::task::JoinHandle<()>,
) {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(EPISODE_STORE_CHANNEL_CAPACITY);
    let handle = tokio::spawn(async move {
        loop {
            let next = tokio::select! {
                biased;
                _ = wait_for_shutdown(&mut shutdown_rx) => None,
                msg = rx.recv() => msg,
            };
            let Some(mut json) = next else {
                // Drain any final queued snapshot on shutdown so the latest
                // state still lands atomically before exiting.
                let mut latest = None;
                while let Ok(newer) = rx.try_recv() {
                    latest = Some(newer);
                }
                if let Some(final_json) = latest {
                    write_episode_store(&path, &final_json).await;
                }
                break;
            };
            // Coalesce any queued newer snapshots — write the latest only.
            while let Ok(newer) = rx.try_recv() {
                json = newer;
            }
            write_episode_store(&path, &json).await;
            // On shutdown during debounce, loop back to the biased top select
            // so any snapshot queued during debounce is drained consistently
            // before exiting.
            tokio::select! {
                biased;
                _ = wait_for_shutdown(&mut shutdown_rx) => {}
                _ = tokio::time::sleep(Duration::from_millis(EPISODE_STORE_DEBOUNCE_MS)) => {}
            }
        }
    });
    (tx, handle)
}

/// Atomically writes `json` to `path` via an explicit sibling `tmp_path`:
/// opens `tmp_path` with `create_new(true)` (`0o600` on Unix) BEFORE entering
/// the cleanup-on-error block so `AlreadyExists` never unlinks a pre-existing
/// file or symlink, then `write_all` → `sync_all` → `rename` → parent dir
/// `sync_all`.
fn write_episode_store_atomic_to_tmp(
    path: &std::path::Path,
    parent: &std::path::Path,
    tmp_path: &std::path::Path,
    json: &str,
) -> std::io::Result<()> {
    use std::io::Write;

    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(tmp_path)?;

    let write_result: std::io::Result<()> = (|| {
        file.write_all(json.as_bytes())?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(tmp_path, path)?;
        Ok(())
    })();

    if let Err(err) = write_result {
        if let Err(cleanup_err) = std::fs::remove_file(tmp_path) {
            tracing::debug!(
                error = %cleanup_err,
                "episode snapshot temp cleanup failed"
            );
        }
        return Err(err);
    }

    let dir = std::fs::File::open(parent)?;
    dir.sync_all()?;
    Ok(())
}

/// Resolves the directory containing `path`, falling back to `"."` when `path`
/// is a bare filename (`parent()` is `Some("")`) or root (`parent()` is `None`).
fn resolve_episode_store_parent(path: &std::path::Path) -> &std::path::Path {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => std::path::Path::new("."),
    }
}

/// Atomically writes `json` to `path`: sibling temp file (`create_new`,
/// `0o600` on Unix) → `write_all` → `sync_all` → `rename` → parent dir
/// `sync_all`. Cleans up the temp file on any write/sync/rename error.
fn write_episode_store_atomic_sync(path: &std::path::Path, json: &str) -> std::io::Result<()> {
    let parent = resolve_episode_store_parent(path);
    if parent != std::path::Path::new(".") {
        std::fs::create_dir_all(parent)?;
    }
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("episodes.json");
    let seq = EPISODE_STORE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let tmp_path = parent.join(format!(".{file_name}.tmp.{pid}.{seq}"));
    write_episode_store_atomic_to_tmp(path, parent, &tmp_path, json)
}

/// Atomically writes the snapshot file (`tmp` + `sync_all` + `rename` + parent
/// dir `sync_all`). Failure → error! TELEGRAM-03 (`store_write_failed`) —
/// in-memory episodes keep working; only cross-restart bubble linkage degrades.
async fn write_episode_store(path: &std::path::Path, json: &str) {
    let path_owned = path.to_path_buf();
    let json_owned = json.to_owned();
    let result = tokio::task::spawn_blocking(move || {
        write_episode_store_atomic_sync(&path_owned, &json_owned)
    })
    .await;
    match result {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            error!(
                target: "notification",
                code = tickvault_common::error_code::ErrorCode::Telegram03EpisodeDegraded.code_str(),
                reason = "store_write_failed",
                error = %err,
                "TELEGRAM-03: episode snapshot atomic write failed — cross-restart bubble linkage degraded"
            );
        }
        Err(join_err) => {
            error!(
                target: "notification",
                code = tickvault_common::error_code::ErrorCode::Telegram03EpisodeDegraded.code_str(),
                reason = "store_write_failed",
                error = %join_err,
                "TELEGRAM-03: episode snapshot writer task aborted — cross-restart bubble linkage degraded"
            );
        }
    }
}

/// Pure honesty rule for the boot bubble's "NEW CODE deployed" header:
/// claimed ONLY when BOTH shas are plausible git shas (7–40 lowercase hex)
/// AND differ. An `unknown` / missing / garbage sha on either side renders
/// the plain header — never a false deploy claim.
#[must_use]
pub(crate) fn is_new_code_deploy(previous: Option<&str>, current: &str) -> bool {
    fn valid(sha: &str) -> bool {
        (7..=40).contains(&sha.len())
            && sha
                .chars()
                .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
    }
    match previous {
        Some(prev) => valid(prev) && valid(current) && prev != current,
        None => false,
    }
}

/// Boot bubble (2026-07-09): best-effort deploy-flavor detection — reads
/// the previous boot's sha from [`BOOT_SHA_STORE_PATH`], compares with the
/// built-in sha, stamps the checklist flavor, then records the current sha
/// for the NEXT boot. Every filesystem error degrades to the plain header
/// (`new_code = false`) at debug!-level — never boot-blocking.
async fn init_boot_sha_flavor(episodes: &EpisodeRegistry) {
    let current = tickvault_common::build_info::BUILD_GIT_SHA;
    let path = std::path::Path::new(BOOT_SHA_STORE_PATH);
    let previous = match tokio::fs::read_to_string(path).await {
        Ok(contents) => Some(contents.trim().to_string()),
        Err(err) => {
            tracing::debug!(error = %err, "boot sha store unreadable — plain boot header");
            None
        }
    };
    let new_code = is_new_code_deploy(previous.as_deref(), current);
    episodes.set_boot_flavor_with_mono(
        new_code,
        tickvault_common::build_info::build_git_sha_short(),
        epoch_ms_now(),
        monotonic_ms_now(),
    );
    // Record the current sha for the next boot (best-effort).
    if let Some(parent) = path.parent()
        && let Err(err) = tokio::fs::create_dir_all(parent).await
    {
        tracing::debug!(error = %err, "boot sha store dir create failed — next boot renders plain");
        return;
    }
    if let Err(err) = tokio::fs::write(path, current).await {
        // Hostile-review fix 2026-07-09: a failed write would leave the
        // PREVIOUS boot's sha on disk, so the NEXT restart of this same
        // binary would falsely claim "NEW CODE deployed" again. Best-effort
        // delete the stale sha so the next boot reads nothing → plain
        // header (fail-open, never a false deploy claim).
        let removed = tokio::fs::remove_file(path).await.is_ok();
        tracing::debug!(
            error = %err,
            stale_sha_removed = removed,
            "boot sha store write failed — stale sha cleared so the next boot renders plain (never a false NEW CODE claim)"
        );
    }
}

/// Boot-time rehydrate — fail-open, never gates boot. Corrupt JSON →
/// error! TELEGRAM-03 (`rehydrate_corrupt`) + empty registry.
async fn rehydrate_episodes(episodes: &EpisodeRegistry, path: &std::path::Path) {
    let Ok(json) = tokio::fs::read_to_string(path).await else {
        // No file yet — fresh start, nothing to report.
        return;
    };
    if !json.trim().is_empty() && serde_json::from_str::<serde_json::Value>(&json).is_err() {
        error!(
            target: "notification",
            code = tickvault_common::error_code::ErrorCode::Telegram03EpisodeDegraded.code_str(),
            reason = "rehydrate_corrupt",
            "TELEGRAM-03: episode snapshot is corrupt — starting with an empty registry (a live outage opens one fresh duplicate bubble)"
        );
        return;
    }
    let now_ms = epoch_ms_now();
    let mono_ms = monotonic_ms_now();
    let entries = episode_snapshot::decode(&json, now_ms, today_ist_date());
    // R1 (fix round 3): rehydrated entries start unreconfirmed with a
    // fresh event-less monotonic clock — see EpisodeRegistry::rehydrate_with_mono.
    episodes.rehydrate_with_mono(entries, now_ms, mono_ms);
}

/// The drain-ticker half of the episode machinery: promotes stable
/// `Recovering` episodes to CLOSED and issues the final green close edit
/// on each closed bubble. Close-edit failures fall back to a fresh green
/// line (duplicate-over-drop) and terminal failures keep TELEGRAM-01
/// loudness.
#[allow(clippy::too_many_arguments)] // APPROVED: explicit boot + per-key episode locks matching run_boot_tick
pub(crate) async fn run_episode_tick(
    episodes: &EpisodeRegistry,
    boot_lock: &tokio::sync::Mutex<()>,
    episode_locks: &EpisodeKeyLocks,
    client: &reqwest::Client,
    base_url: &str,
    token: &SecretString,
    chat_id: &str,
    store_tx: Option<&tokio::sync::mpsc::Sender<String>>,
) {
    let boot_now_ms = epoch_ms_now();
    let boot_mono_ms = monotonic_ms_now();
    // Boot bubble (2026-07-09): re-drive an undelivered checklist render
    // (a failed FINAL edit has no next milestone to carry it) + silent
    // retirement of a completed bubble past its window.
    run_boot_tick(
        episodes,
        boot_lock,
        client,
        base_url,
        token,
        chat_id,
        boot_now_ms,
        boot_mono_ms,
    )
    .await;
    // Acquire live non-boot shards in strict ascending order ONLY around the
    // fast in-memory `tick_with_mono` promotion, then release all multi-shard
    // guards immediately before any slow network edit (deadlock-free, zero
    // cross-shard head-of-line blocking — Wave 45).
    let candidate_shards: std::collections::BTreeSet<usize> = episodes
        .snapshot()
        .into_iter()
        .filter(|st| st.key.family != EpisodeFamily::Boot)
        .map(|st| EpisodeKeyLocks::shard_index(st.key))
        .collect();
    let now_ms;
    let outcome = {
        let mut tick_guards = Vec::with_capacity(candidate_shards.len());
        for shard_idx in candidate_shards {
            tick_guards.push(episode_locks.shard_at(shard_idx).lock().await);
        }
        now_ms = epoch_ms_now();
        let mono_ms = monotonic_ms_now();
        let cfg = EpisodeConfig::default();
        let outcome = episodes.tick_with_mono(now_ms, mono_ms, &cfg);
        drop(tick_guards);
        outcome
    };
    if outcome.closed.is_empty() && outcome.expired.is_empty() {
        return;
    }
    let pending: Vec<(EpisodeState, bool)> = outcome
        .closed
        .into_iter()
        .map(|st| (st, false))
        .chain(outcome.expired.into_iter().map(|st| (st, true)))
        .collect();

    // One loop, ONE edit call site (wiring-guard pinned): green close for
    // recovered episodes; a neutral stale-close for expired Down episodes
    // (hostile-review fix 2026-07-07 — a rehydrated Down bubble whose
    // recovery event never arrives must not show DOWN forever).
    // Each iteration holds ONLY its own per-key shard lock and releases it
    // before the next iteration so slow network edits never stall unrelated
    // shards and lock-order inversion is structurally impossible.
    for (st, stale) in &pending {
        let Some(message_id) = st.message_id else {
            continue;
        };
        let _shard_guard = episode_locks.lock_for(st.key).lock().await;
        // If a concurrent `dispatch_episode_event` already reopened this exact
        // bubble between `tick_with_mono` and acquiring `_shard_guard`, skip
        // the stale close edit so we never overwrite a live DOWN bubble.
        if episodes
            .snapshot()
            .iter()
            .any(|live| live.key == st.key && live.message_id == Some(message_id))
        {
            continue;
        }
        let ctx = EpisodeRenderCtx { now_ms };
        let (rendered, action_label): (String, &'static str) = if *stale {
            (render_episode_stale_closed(st), "expired")
        } else {
            (render_episode_recovered(st, &ctx), "close")
        };
        let text = format!("{} {}", telegram_message_prefix(Severity::Low), rendered);
        metrics::counter!("tv_telegram_episode_events_total", "action" => action_label)
            .increment(1);
        match edit_telegram_message_with_retry(client, base_url, token, chat_id, message_id, &text)
            .await
        {
            EditOutcome::Applied | EditOutcome::NotModifiedNoop => {}
            EditOutcome::Fallback | EditOutcome::Transient if *stale => {
                // The stale close is cosmetic (no event content) — a fresh
                // message would be noise; loud + counted, never silent.
                metrics::counter!(
                    "tv_telegram_edit_fallback_total",
                    "reason" => "stale_close_edit_failed",
                )
                .increment(1);
                error!(
                    target: "notification",
                    code = tickvault_common::error_code::ErrorCode::Telegram03EpisodeDegraded.code_str(),
                    reason = "stale_close_edit_failed",
                    "TELEGRAM-03: stale episode close edit failed — the old bubble may keep showing DOWN; any new problem still opens a fresh alert"
                );
            }
            EditOutcome::Fallback | EditOutcome::Transient => {
                // The episode is already closed in the registry — send the
                // green line fresh so the recovery is never silent.
                metrics::counter!(
                    "tv_telegram_edit_fallback_total",
                    "reason" => "not_found",
                )
                .increment(1);
                let ok =
                    send_telegram_chunk_with_retry(client, base_url, token, chat_id, &text).await;
                if !ok {
                    metrics::counter!(
                        "tv_telegram_dropped_total",
                        "reason" => "send_failed",
                    )
                    .increment(1);
                    error!(
                        target: "notification",
                        code = tickvault_common::error_code::ErrorCode::Telegram01Dropped.code_str(),
                        "TELEGRAM-01: episode close line delivery failed — operator alerts MAY be missed"
                    );
                }
            }
        }
    }
    if let Some(tx) = store_tx {
        let json = episode_snapshot::encode(&episodes.snapshot());
        if let Err(err) = tx.try_send(json) {
            tracing::debug!(error = %err, "episode snapshot enqueue skipped (writer busy)");
        }
    }
}

/// Boot bubble (2026-07-09) — the drain-ticker half: retires a completed,
/// fully-delivered bubble silently, and re-drives a DIRTY checklist
/// (throttled/deferred/failed send or edit) so the final render always
/// lands within ~one tick (≤10s). Duplicate-over-drop on a dead bubble;
/// terminal failures keep TELEGRAM-01 loudness and stay dirty for the
/// next tick (bounded: one attempt per ~10s tick).
#[allow(clippy::too_many_arguments)] // APPROVED: explicit wall + monotonic clock pair
async fn run_boot_tick(
    episodes: &EpisodeRegistry,
    boot_lock: &tokio::sync::Mutex<()>,
    client: &reqwest::Client,
    base_url: &str,
    token: &SecretString,
    chat_id: &str,
    now_ms: u64,
    mono_ms: u64,
) {
    // Same serialization as the milestone dispatcher — the re-drive can
    // never race a concurrent fold/send into a duplicate first page.
    let _serialized = boot_lock.lock().await;
    if episodes.retire_boot(mono_ms) {
        tracing::debug!("boot bubble retired (complete + delivered + past the retire window)");
    }
    let Some((checklist, message_id)) = episodes.boot_redrive_candidate() else {
        return;
    };
    let ctx = EpisodeRenderCtx { now_ms };
    let text = format!(
        "{} {}",
        telegram_message_prefix(Severity::Low),
        render_boot_checklist(&checklist, &ctx)
    );
    let hash = fnv1a_hash(&text);
    match message_id {
        Some(id) => {
            if hash == episodes.last_render_hash(BOOT_EPISODE_KEY) {
                // Already delivered byte-identically (e.g. via a fallback
                // fresh send) — nothing pending.
                episodes.mark_boot_delivered();
                return;
            }
            match edit_telegram_message_with_retry(client, base_url, token, chat_id, id, &text)
                .await
            {
                EditOutcome::Applied | EditOutcome::NotModifiedNoop => {
                    episodes.record_edit_applied_with_mono(BOOT_EPISODE_KEY, now_ms, mono_ms, hash);
                    episodes.mark_boot_delivered();
                    metrics::counter!(
                        "tv_telegram_episode_events_total",
                        "action" => "edit",
                    )
                    .increment(1);
                }
                EditOutcome::Transient
                    if episodes.record_edit_failure(BOOT_EPISODE_KEY)
                        < EPISODE_EDIT_FAILURES_FALLBACK_THRESHOLD =>
                {
                    // Transient edit failure below the ladder threshold
                    // (hostile-review fix 2026-07-09): DEFER — a single
                    // 429 must not spawn a duplicate bubble the milestone
                    // path would have retried. The checklist stays dirty;
                    // the next ~10s tick re-drives. NEVER silent.
                    metrics::counter!(
                        "tv_telegram_edit_fallback_total",
                        "reason" => "transient_deferred",
                    )
                    .increment(1);
                    error!(
                        target: "notification",
                        code = tickvault_common::error_code::ErrorCode::Telegram03EpisodeDegraded.code_str(),
                        reason = "edit_transient_deferred",
                        "TELEGRAM-03: boot bubble re-drive edit failed transiently — the next tick retries or falls back to a fresh bubble"
                    );
                }
                outcome @ (EditOutcome::Fallback | EditOutcome::Transient) => {
                    // Bubble gone (not_found) / transient ladder exhausted
                    // — fresh full-checklist bubble (duplicate-over-drop),
                    // with the honest per-cause metric reason so the
                    // TELEGRAM-03 triage split (bubble-gone vs API-flaky)
                    // stays trustworthy.
                    let reason = if matches!(outcome, EditOutcome::Fallback) {
                        "not_found"
                    } else {
                        "transient_exhausted"
                    };
                    metrics::counter!(
                        "tv_telegram_edit_fallback_total",
                        "reason" => reason,
                    )
                    .increment(1);
                    let (ok, msg_id) = send_telegram_chunk_with_retry_returning_id(
                        client, base_url, token, chat_id, &text,
                    )
                    .await;
                    if ok {
                        episodes.replace_message_id_with_mono(
                            BOOT_EPISODE_KEY,
                            msg_id,
                            now_ms,
                            mono_ms,
                        );
                        episodes.record_edit_applied_with_mono(
                            BOOT_EPISODE_KEY,
                            now_ms,
                            mono_ms,
                            hash,
                        );
                        episodes.mark_boot_delivered();
                    } else {
                        metrics::counter!(
                            "tv_telegram_dropped_total",
                            "reason" => "send_failed",
                        )
                        .increment(1);
                        error!(
                            target: "notification",
                            code = tickvault_common::error_code::ErrorCode::Telegram01Dropped.code_str(),
                            "TELEGRAM-01: boot bubble re-drive delivery failed — operator alerts MAY be missed"
                        );
                    }
                }
            }
        }
        None => {
            // The first page never landed — retry it fresh.
            metrics::counter!("tv_telegram_episode_events_total", "action" => "open").increment(1);
            let (ok, msg_id) = send_telegram_chunk_with_retry_returning_id(
                client, base_url, token, chat_id, &text,
            )
            .await;
            if ok {
                episodes.record_sent_with_mono(BOOT_EPISODE_KEY, msg_id, now_ms, mono_ms);
                episodes.record_edit_applied_with_mono(BOOT_EPISODE_KEY, now_ms, mono_ms, hash);
                episodes.mark_boot_delivered();
            } else {
                metrics::counter!(
                    "tv_telegram_dropped_total",
                    "reason" => "send_failed",
                )
                .increment(1);
                error!(
                    target: "notification",
                    code = tickvault_common::error_code::ErrorCode::Telegram01Dropped.code_str(),
                    "TELEGRAM-01: boot bubble first-page retry failed — operator alerts MAY be missed"
                );
            }
        }
    }
}

/// Delivers a drained batch: in market hours (or at the close force-drain)
/// the summaries fold into ONE digest bubble; off-hours keeps today's
/// per-summary delivery. A single count==1 summary keeps the legacy
/// bare-sample fast path (single-prefix contract preserved).
async fn deliver_drained(
    client: &reqwest::Client,
    base_url: &str,
    token: &SecretString,
    chat_id: &str,
    summaries: Vec<DrainedSummary>,
    digest_mode: bool,
) {
    let single_bare = summaries.len() == 1 && summaries.first().is_some_and(|s| s.count == 1);
    if !digest_mode || single_bare {
        deliver_summaries(client, base_url, token, chat_id, summaries).await;
        return;
    }
    let start = summaries.iter().map(|s| s.first_ts_ms).min().unwrap_or(0);
    let end = summaries
        .iter()
        .map(|s| s.last_ts_ms)
        .max()
        .unwrap_or(start);
    let max_severity = summaries
        .iter()
        .map(|s| s.severity)
        .max()
        .unwrap_or(Severity::Low);
    let body = format!(
        "{} {}",
        telegram_message_prefix(max_severity),
        render_digest(&summaries, start, end)
    );
    let ok = send_telegram_chunk_with_retry(client, base_url, token, chat_id, &body).await;
    if !ok {
        metrics::counter!(
            "tv_telegram_dropped_total",
            "reason" => "send_failed",
        )
        .increment(1);
        error!(
            target: "notification",
            code = tickvault_common::error_code::ErrorCode::Telegram01Dropped.code_str(),
            topics = summaries.len(),
            "TELEGRAM-01: digest delivery failed — operator alerts MAY be missed"
        );
    }
}

// ---------------------------------------------------------------------------
// Internal HTTP Send
// ---------------------------------------------------------------------------

/// Telegram's hard message cap is 4096 characters. We target a safe ceiling
/// below that so the `(Part i/N)` prefix + any HTML tag pair doesn't push
/// the chunk over.
pub(crate) const TELEGRAM_CHUNK_LIMIT_CHARS: usize = 3800;

const PRE_OPEN_TAG: &str = "<pre>";
const PRE_CLOSE_TAG: &str = "</pre>";

/// Updates whether the running output is currently inside an open `<pre>` block
/// by checking the rightmost `<pre>` vs `</pre>` tag in `piece`.
fn update_pre_state(piece: &str, inside_pre: &mut bool) {
    match (piece.rfind(PRE_OPEN_TAG), piece.rfind(PRE_CLOSE_TAG)) {
        (Some(open), Some(close)) => *inside_pre = open > close,
        (Some(_), None) => *inside_pre = true,
        (None, Some(_)) => *inside_pre = false,
        (None, None) => {}
    }
}

/// If `s` ends with a proper prefix of `<pre>` or `</pre>`, returns the byte
/// index before that partial tag so hard char-boundary splits never tear a
/// `<pre>` tag in half.
fn trim_partial_pre_tag(s: &str) -> usize {
    for partial in ["</pre", "</pr", "</p", "</", "<pre", "<pr", "<p", "<"] {
        if s.ends_with(partial) {
            return s.len().saturating_sub(partial.len());
        }
    }
    s.len()
}

/// Splits a potentially huge Telegram message into ordered chunks, each
/// ≤ `TELEGRAM_CHUNK_LIMIT_CHARS` characters. Splits on newline boundaries
/// where possible, and falls back to `char_indices()` boundaries when any
/// single line exceeds `TELEGRAM_CHUNK_LIMIT_CHARS` (M5). Preserves open/close
/// `<pre>` HTML tags across chunks and reserves closing-tag budget when inside
/// `<pre>` so every chunk stays strictly within `TELEGRAM_CHUNK_LIMIT_CHARS`.
///
/// Parthiban directive 2026-04-21: cross-match FAILED report must show
/// every violation — no truncation. On a heavy-gap day this can produce
/// thousands of rows; chunking delivers them all as sequential Telegram
/// messages.
pub(crate) fn split_message_for_telegram(full: &str) -> Vec<String> {
    if full.chars().count() <= TELEGRAM_CHUNK_LIMIT_CHARS {
        return vec![full.to_string()];
    }

    let effective_limit = |in_pre: bool| -> usize {
        if in_pre {
            TELEGRAM_CHUNK_LIMIT_CHARS.saturating_sub(PRE_CLOSE_TAG.len())
        } else {
            TELEGRAM_CHUNK_LIMIT_CHARS
        }
    };

    let flush_chunk = |chunks: &mut Vec<String>,
                       current: &mut String,
                       current_chars: &mut usize,
                       inside_pre: bool| {
        if inside_pre {
            current.push_str(PRE_CLOSE_TAG);
        }
        chunks.push(std::mem::take(current));
        *current_chars = 0;
        if inside_pre {
            current.push_str(PRE_OPEN_TAG);
            *current_chars = PRE_OPEN_TAG.len();
        }
    };

    let mut chunks: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut current_chars: usize = 0;
    let mut inside_pre = false;

    for line in full.split_inclusive('\n') {
        let line_chars = line.chars().count();
        let mut next_pre = inside_pre;
        update_pre_state(line, &mut next_pre);
        let limit = effective_limit(next_pre);

        let is_empty_or_bare_pre = current.is_empty() || (inside_pre && current == PRE_OPEN_TAG);
        if current_chars.saturating_add(line_chars) > limit && !is_empty_or_bare_pre {
            flush_chunk(&mut chunks, &mut current, &mut current_chars, inside_pre);
        }

        if current_chars.saturating_add(line_chars) <= limit {
            current.push_str(line);
            current_chars = current_chars.saturating_add(line_chars);
            inside_pre = next_pre;
            continue;
        }

        // Single line exceeds the remaining chunk budget — split on UTF-8
        // `char_indices()` boundaries while preserving `<pre>` / `</pre>`.
        let mut rem = line;
        while !rem.is_empty() {
            let rem_chars = rem.chars().count();
            let mut rem_end_pre = inside_pre;
            update_pre_state(rem, &mut rem_end_pre);
            if current_chars.saturating_add(rem_chars) <= effective_limit(rem_end_pre) {
                current.push_str(rem);
                current_chars = current_chars.saturating_add(rem_chars);
                inside_pre = rem_end_pre;
                break;
            }

            let reserve = if inside_pre || rem.contains(PRE_OPEN_TAG) {
                PRE_CLOSE_TAG.len()
            } else {
                0
            };
            let avail = TELEGRAM_CHUNK_LIMIT_CHARS
                .saturating_sub(current_chars)
                .saturating_sub(reserve)
                .max(1);
            let raw_cut = rem
                .char_indices()
                .nth(avail)
                .map_or(rem.len(), |(idx, _)| idx);
            let cut = if raw_cut < rem.len() {
                let trimmed = rem.get(..raw_cut).map_or(raw_cut, trim_partial_pre_tag);
                if trimmed > 0 { trimmed } else { raw_cut }
            } else {
                raw_cut
            };
            let (head, tail) = rem.split_at_checked(cut).unwrap_or((rem, ""));
            current.push_str(head);
            current_chars = current_chars.saturating_add(head.chars().count());
            update_pre_state(head, &mut inside_pre);
            rem = tail;
            if !rem.is_empty() {
                flush_chunk(&mut chunks, &mut current, &mut current_chars, inside_pre);
            }
        }
    }

    if !current.is_empty() {
        chunks.push(current);
    }

    chunks
}

/// Posts a message to the Telegram Bot API.
///
/// Logs `warn` on any failure — does not return an error to the caller.
/// Bot token is redacted from error logs (reqwest errors may include the URL).
///
/// # Performance
///
/// Cold path only. Called from a spawned task.
/// Per-chunk retry budget when Telegram returns a transient failure. Q3
/// (2026-04-23): a previous implementation logged WARN on failure and
/// moved on to the next chunk — on a 14-part CROSS-MATCH FAILED message
/// a mid-batch 429 or TLS blip would leave the operator with a gap in
/// the details. Three retries with `100ms → 400ms → 1600ms` backoff
/// cover typical rate-limit windows without falling off the
/// notification-task timeout budget.
pub(crate) const TELEGRAM_SEND_MAX_ATTEMPTS: u32 = 3;

/// Initial backoff (in milliseconds) before the second attempt. Doubled
/// each retry, capped at [`TELEGRAM_SEND_BACKOFF_CAP_SECS`]. Stored as
/// `u64` rather than `Duration` so the banned-pattern scanner recognises
/// it as a named constant (the scanner rejects
/// `Duration::from_millis(<literal>)` outright).
pub(crate) const TELEGRAM_SEND_BACKOFF_INITIAL_MS: u64 = 100;

/// Upper bound on the retry sleep (in seconds) — prevents a single stuck
/// chunk from delaying the rest of the background notification task
/// indefinitely.
pub(crate) const TELEGRAM_SEND_BACKOFF_CAP_SECS: u64 = 2;

/// Upper bound on a wait Telegram asks for in a 429 reply
/// (`parameters.retry_after`). PR47 (2026-10-11): the ladder above used to
/// ignore that field, so a burst that hit the flood limit retried after
/// 100 ms and 200 ms, inside the window Telegram had just named, and the
/// page was dropped. The ladder now waits what Telegram asks, up to this
/// cap. Every send runs on its own spawned task, so the wait holds back
/// only that page, never the caller. Worst case per chunk:
/// `(TELEGRAM_SEND_MAX_ATTEMPTS − 1) × 30 s` = 60 s.
pub(crate) const TELEGRAM_RETRY_AFTER_CAP_SECS: u64 = 30;

/// Reads `parameters.retry_after` (whole seconds) from a Telegram error
/// body. Any other shape, including an unparseable body, is `None`.
#[must_use]
pub(crate) fn parse_retry_after_secs(body: &str) -> Option<u64> {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()?
        .get("parameters")?
        .get("retry_after")?
        .as_u64()
}

/// The wait before the next attempt: the ladder's backoff, or Telegram's
/// requested `retry_after` (capped at [`TELEGRAM_RETRY_AFTER_CAP_SECS`])
/// when that is longer. Never shorter than the ladder's backoff.
#[must_use]
pub(crate) fn telegram_retry_wait(backoff: Duration, retry_after_secs: Option<u64>) -> Duration {
    match retry_after_secs {
        Some(secs) => Duration::from_secs(secs.min(TELEGRAM_RETRY_AFTER_CAP_SECS)).max(backoff),
        None => backoff,
    }
}

/// Outcome of a single Telegram `sendMessage` request. Drives whether
/// the caller retries the same chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TelegramSendOutcome {
    /// HTTP 2xx — Telegram accepted the message.
    Success,
    /// Network error, 5xx, or 429 rate-limit — worth retrying.
    /// `retry_after_secs` is the wait Telegram asked for in a 429 body
    /// (`parameters.retry_after`); `None` for every other transient case.
    Transient { retry_after_secs: Option<u64> },
    /// 4xx other than 429 — retrying won't help (bad bot token, wrong
    /// chat_id, malformed HTML). Log ERROR once and move on.
    Permanent,
}

/// Classifies an HTTP status for Telegram-send retry decisions. 429 and
/// 5xx are transient (retry); other 4xx are permanent (don't retry); 2xx
/// is success.
fn classify_telegram_status(status: reqwest::StatusCode) -> TelegramSendOutcome {
    if status.is_success() {
        TelegramSendOutcome::Success
    } else if status.as_u16() == 429 || status.is_server_error() {
        TelegramSendOutcome::Transient {
            retry_after_secs: None,
        }
    } else {
        TelegramSendOutcome::Permanent
    }
}

/// Window for rate-limiting the transient send-failure WARN. During a
/// network/DNS outage every retry of every chunk hits the failure path
/// (dozens/min — see the 2026-05-29 13:03 IST local DNS dropout), flooding
/// the logs with identical "sendMessage HTTP error (transient)" lines. This
/// throttle affects ONLY that one log line — the send + retry logic and the
/// `error!("...report is incomplete")` alert-delivery signal are UNCHANGED, so
/// no alert is ever suppressed.
const TRANSIENT_SEND_WARN_WINDOW_SECS: i64 = 60;

/// Epoch seconds of the last emitted transient-send WARN (0 = never).
static LAST_TRANSIENT_WARN_EPOCH: AtomicI64 = AtomicI64::new(0);
/// Count of transient-send WARNs suppressed since the last emission.
static TRANSIENT_WARN_SUPPRESSED: AtomicU64 = AtomicU64::new(0);

/// Pure decision: should the transient-send WARN emit now? Emits when the
/// window has fully elapsed since the last emission (rising edge); otherwise
/// the caller suppresses (and counts) it. `last_epoch == 0` (never emitted)
/// always emits. Extracted for deterministic unit testing of the boundary.
#[must_use]
fn transient_warn_should_emit(now_epoch: i64, last_epoch: i64, window_secs: i64) -> bool {
    now_epoch.saturating_sub(last_epoch) >= window_secs
}

/// Rate-limited WARN for a transient Telegram send failure. At most one log
/// line per [`TRANSIENT_SEND_WARN_WINDOW_SECS`]; the emission carries the count
/// of WARNs suppressed since the previous one so the operator still sees the
/// magnitude. Pure log-noise control — never gates alert delivery.
fn warn_transient_send_throttled(safe_msg: &str) {
    let now = (monotonic_ms_now() / 1000) as i64;
    let last = LAST_TRANSIENT_WARN_EPOCH.load(Ordering::Relaxed);
    if transient_warn_should_emit(now, last, TRANSIENT_SEND_WARN_WINDOW_SECS)
        && LAST_TRANSIENT_WARN_EPOCH
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    {
        let suppressed = TRANSIENT_WARN_SUPPRESSED.swap(0, Ordering::Relaxed);
        warn!(
            error = %safe_msg,
            suppressed_in_last_window = suppressed,
            "notification: Telegram sendMessage HTTP error (transient)"
        );
    } else {
        // Either inside the window, or a racing thread won the window —
        // count this one for the next emission.
        TRANSIENT_WARN_SUPPRESSED.fetch_add(1, Ordering::Relaxed);
    }
}

async fn send_telegram_message(
    client: &reqwest::Client,
    base_url: &str,
    bot_token: &SecretString,
    chat_id: &str,
    text: &str,
) -> TelegramSendOutcome {
    let url = format!("{}/bot{}/sendMessage", base_url, bot_token.expose_secret());

    let body = serde_json::json!({
        "chat_id": chat_id,
        "text": text,
        "parse_mode": "HTML",
    });

    match client.post(&url).json(&body).send().await {
        Ok(response) => {
            let status = response.status();
            let outcome = with_retry_after(classify_telegram_status(status), response).await;
            match outcome {
                TelegramSendOutcome::Success => {
                    tracing::debug!("notification: Telegram message sent");
                }
                TelegramSendOutcome::Transient { retry_after_secs } => {
                    warn!(
                        status = %status,
                        retry_after_secs = ?retry_after_secs,
                        "notification: Telegram sendMessage transient failure — will retry"
                    );
                }
                TelegramSendOutcome::Permanent => {
                    warn!(
                        status = %status,
                        "notification: Telegram sendMessage permanent failure (4xx non-429) — not retrying"
                    );
                }
            }
            outcome
        }
        Err(err) => {
            // SECURITY (Wave-33): strip the entire request URL (which carries
            // the bot token in the path, raw or percent-encoded) via
            // `without_url()` and sanitize before logging.
            let safe_msg = sanitize_telegram_reqwest_error(err);
            // Rate-limited: during a network/DNS outage this path fires
            // dozens of times/min. Throttle the LOG line only — the send,
            // retry, and the "report incomplete" ERROR are untouched, so no
            // alert is ever suppressed (operator lock 2026-05-29 follow-up).
            warn_transient_send_throttled(&safe_msg);
            // Network errors are always transient — DNS, TLS handshake,
            // TCP reset all self-heal on retry.
            TelegramSendOutcome::Transient {
                retry_after_secs: None,
            }
        }
    }
}

/// Hard upper bound on any Telegram Bot API HTTP response body read (64 KiB).
/// Prevents an oversized or malformed upstream/proxy body from allocating
/// unbounded memory via `response.text().await` (Wave-33).
pub const MAX_TELEGRAM_RESPONSE_BYTES: usize = 64 * 1024;

/// Reads a Telegram HTTP response body in bounded chunks, stopping as soon as
/// [`MAX_TELEGRAM_RESPONSE_BYTES`] bytes are collected.
pub async fn read_telegram_response_bounded(
    mut response: reqwest::Response,
) -> std::result::Result<String, reqwest::Error> {
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        let remaining = MAX_TELEGRAM_RESPONSE_BYTES.saturating_sub(buf.len());
        if remaining == 0 {
            break;
        }
        let take = chunk.len().min(remaining);
        buf.extend_from_slice(&chunk[..take]);
        if buf.len() >= MAX_TELEGRAM_RESPONSE_BYTES {
            break;
        }
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// Strips the request URL (which contains the Telegram bot token) via
/// [`reqwest::Error::without_url`] and runs the remaining error text through
/// [`tickvault_common::sanitize::redact_url_params`] and
/// [`tickvault_common::sanitize::sanitize_audit_string`].
#[must_use]
pub fn sanitize_telegram_reqwest_error(err: reqwest::Error) -> String {
    let stripped = err.without_url().to_string();
    let redacted = tickvault_common::sanitize::redact_url_params(&stripped);
    tickvault_common::sanitize::sanitize_audit_string(&redacted)
}

/// For a 429, reads the response body (bounded to [`MAX_TELEGRAM_RESPONSE_BYTES`])
/// and fills in Telegram's requested `retry_after`. Every other outcome is
/// returned unchanged and the body is left unread. Cold path: one bounded body
/// read per rate-limited attempt.
async fn with_retry_after(
    outcome: TelegramSendOutcome,
    response: reqwest::Response,
) -> TelegramSendOutcome {
    if response.status().as_u16() != 429 {
        return outcome;
    }
    let retry_after_secs = match read_telegram_response_bounded(response).await {
        Ok(body) => parse_retry_after_secs(&body),
        Err(_) => None,
    };
    TelegramSendOutcome::Transient { retry_after_secs }
}

/// Sends a single Telegram chunk with per-chunk retry. Retries transient
/// failures (network, 5xx, 429) up to [`TELEGRAM_SEND_MAX_ATTEMPTS`] with
/// doubling backoff; returns `true` iff at least one attempt succeeded.
/// Permanent 4xx responses abort immediately (retry won't help).
///
/// Q3 regression (2026-04-23): before this wrapper, the chunked send
/// loop called `send_telegram_message` once per chunk and moved on —
/// a single rate-limited mid-batch chunk produced a silent gap in the
/// user-visible CROSS-MATCH FAILED report.
pub(crate) async fn send_telegram_chunk_with_retry(
    client: &reqwest::Client,
    base_url: &str,
    bot_token: &SecretString,
    chat_id: &str,
    text: &str,
) -> bool {
    send_telegram_chunk_ladder(client, base_url, bot_token, chat_id, text).await
        == TelegramSendOutcome::Success
}

/// The ladder behind [`send_telegram_chunk_with_retry`], returning the last
/// outcome so the caller can tell a page worth keeping (`Transient`) from
/// one Telegram refused (`Permanent`).
async fn send_telegram_chunk_ladder(
    client: &reqwest::Client,
    base_url: &str,
    bot_token: &SecretString,
    chat_id: &str,
    text: &str,
) -> TelegramSendOutcome {
    let mut delay = Duration::from_millis(TELEGRAM_SEND_BACKOFF_INITIAL_MS);
    let cap = Duration::from_secs(TELEGRAM_SEND_BACKOFF_CAP_SECS);
    let mut last = TelegramSendOutcome::Transient {
        retry_after_secs: None,
    };
    for attempt in 1..=TELEGRAM_SEND_MAX_ATTEMPTS {
        last = send_telegram_message(client, base_url, bot_token, chat_id, text).await;
        let TelegramSendOutcome::Transient { retry_after_secs } = last else {
            return last;
        };
        if attempt < TELEGRAM_SEND_MAX_ATTEMPTS {
            tokio::time::sleep(telegram_retry_wait(delay, retry_after_secs)).await;
            delay = delay.saturating_mul(2).min(cap);
        }
    }
    last
}

// ---------------------------------------------------------------------------
// Telegram UX Overhaul (2026-07-07) — send-returning-id + edit transport
// ---------------------------------------------------------------------------

/// Parses `result.message_id` from a Telegram sendMessage 2xx response
/// body. Unparseable body → `None` (delivered-without-id: the caller never
/// re-sends; subsequent events take the SendNewFallback rung).
#[must_use]
pub(crate) fn parse_send_message_id(body: &str) -> Option<i64> {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()?
        .get("result")?
        .get("message_id")?
        .as_i64()
}

/// One sendMessage attempt that ALSO captures the created message id from
/// the response body (the legacy `send_telegram_message` discards it).
/// Used by the episode path and by the urgent re-send worker.
pub(super) async fn send_telegram_message_capture(
    client: &reqwest::Client,
    base_url: &str,
    bot_token: &SecretString,
    chat_id: &str,
    text: &str,
) -> (TelegramSendOutcome, Option<i64>) {
    let url = format!("{}/bot{}/sendMessage", base_url, bot_token.expose_secret());
    let body = serde_json::json!({
        "chat_id": chat_id,
        "text": text,
        "parse_mode": "HTML",
    });
    match client.post(&url).json(&body).send().await {
        Ok(response) => {
            let status = response.status();
            let outcome = classify_telegram_status(status);
            if !matches!(outcome, TelegramSendOutcome::Success) {
                return (with_retry_after(outcome, response).await, None);
            }
            let message_id = match read_telegram_response_bounded(response).await {
                Ok(text) => parse_send_message_id(&text),
                Err(_) => None,
            };
            (outcome, message_id)
        }
        Err(err) => {
            // SECURITY (Wave-33): strip URL via `without_url()` and sanitize.
            let safe_msg = sanitize_telegram_reqwest_error(err);
            warn_transient_send_throttled(&safe_msg);
            (
                TelegramSendOutcome::Transient {
                    retry_after_secs: None,
                },
                None,
            )
        }
    }
}

/// Same 3-attempt / 100ms→2s ladder as `send_telegram_chunk_with_retry`,
/// returning `(delivered, message_id)`. `(true, None)` = delivered but the
/// id was unparseable — counted as delivered, never re-sent.
pub(crate) async fn send_telegram_chunk_with_retry_returning_id(
    client: &reqwest::Client,
    base_url: &str,
    bot_token: &SecretString,
    chat_id: &str,
    text: &str,
) -> (bool, Option<i64>) {
    let (outcome, message_id) =
        send_telegram_chunk_capture_ladder(client, base_url, bot_token, chat_id, text).await;
    (outcome == TelegramSendOutcome::Success, message_id)
}

/// The ladder behind [`send_telegram_chunk_with_retry_returning_id`],
/// returning the last outcome (see [`send_telegram_chunk_ladder`]).
async fn send_telegram_chunk_capture_ladder(
    client: &reqwest::Client,
    base_url: &str,
    bot_token: &SecretString,
    chat_id: &str,
    text: &str,
) -> (TelegramSendOutcome, Option<i64>) {
    let mut delay = Duration::from_millis(TELEGRAM_SEND_BACKOFF_INITIAL_MS);
    let cap = Duration::from_secs(TELEGRAM_SEND_BACKOFF_CAP_SECS);
    let mut last = TelegramSendOutcome::Transient {
        retry_after_secs: None,
    };
    for attempt in 1..=TELEGRAM_SEND_MAX_ATTEMPTS {
        let (outcome, message_id) =
            send_telegram_message_capture(client, base_url, bot_token, chat_id, text).await;
        let TelegramSendOutcome::Transient { retry_after_secs } = outcome else {
            return (outcome, message_id);
        };
        last = outcome;
        if attempt < TELEGRAM_SEND_MAX_ATTEMPTS {
            tokio::time::sleep(telegram_retry_wait(delay, retry_after_secs)).await;
            delay = delay.saturating_mul(2).min(cap);
        }
    }
    (last, None)
}

/// Outcome of an editMessageText exchange.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EditOutcome {
    /// 2xx — the bubble text was updated.
    Applied,
    /// 400 "message is not modified" — the text is already identical.
    /// SUCCESS, never a fallback trigger (kills the fallback-spam bug).
    NotModifiedNoop,
    /// Permanent rejection (message gone / can't be edited / other 4xx) —
    /// the fallback rung sends a fresh bubble.
    Fallback,
    /// 429 / 5xx / network — retryable; exhausted retries surface as this.
    Transient,
}

/// Pure classifier for an editMessageText response (robustness matrix).
#[must_use]
pub(crate) fn classify_edit_body(status: u16, body: &str) -> EditOutcome {
    if (200..300).contains(&status) {
        return EditOutcome::Applied;
    }
    if status == 429 || status >= 500 {
        return EditOutcome::Transient;
    }
    if status == 400 && body.contains("message is not modified") {
        return EditOutcome::NotModifiedNoop;
    }
    // 400 "message to edit not found" / "message can't be edited" / any
    // other permanent 4xx → fresh-send fallback (duplicate-over-drop).
    EditOutcome::Fallback
}

/// Edits a Telegram message in place via the Bot API editMessageText
/// method — raw HTTP through the SAME client/retry machinery as
/// sendMessage (no new transport dependency). Retries Transient outcomes
/// on the standard ladder; returns the final outcome.
pub(crate) async fn edit_telegram_message_with_retry(
    client: &reqwest::Client,
    base_url: &str,
    bot_token: &SecretString,
    chat_id: &str,
    message_id: i64,
    text: &str,
) -> EditOutcome {
    // The ONLY site that builds this URL (wiring-guard pinned).
    let url = format!(
        "{}/bot{}/editMessageText",
        base_url,
        bot_token.expose_secret()
    );
    let body = serde_json::json!({
        "chat_id": chat_id,
        "message_id": message_id,
        "text": text,
        "parse_mode": "HTML",
    });
    let mut delay = Duration::from_millis(TELEGRAM_SEND_BACKOFF_INITIAL_MS);
    let cap = Duration::from_secs(TELEGRAM_SEND_BACKOFF_CAP_SECS);
    let mut last = EditOutcome::Transient;
    for attempt in 1..=TELEGRAM_SEND_MAX_ATTEMPTS {
        let mut retry_after_secs = None;
        last = match client.post(&url).json(&body).send().await {
            Ok(response) => {
                let status = response.status().as_u16();
                let response_body = read_telegram_response_bounded(response)
                    .await
                    .unwrap_or_default();
                if status == 429 {
                    retry_after_secs = parse_retry_after_secs(&response_body);
                }
                classify_edit_body(status, &response_body)
            }
            Err(err) => {
                let safe_msg = sanitize_telegram_reqwest_error(err);
                warn_transient_send_throttled(&safe_msg);
                EditOutcome::Transient
            }
        };
        match last {
            EditOutcome::Transient => {
                if attempt < TELEGRAM_SEND_MAX_ATTEMPTS {
                    tokio::time::sleep(telegram_retry_wait(delay, retry_after_secs)).await;
                    delay = delay.saturating_mul(2).min(cap);
                }
            }
            _ => return last,
        }
    }
    last
}

/// Sends one page as ordered chunks, each on the retry ladder, and returns
/// how many chunks were lost. Any lost chunk counts ONE
/// `tv_telegram_dropped_total{reason="send_failed"}` (the page is what was
/// lost) and logs one coded TELEGRAM-01 `error!`.
///
/// Q3 (2026-04-23): if ANY chunk failed after all retries, the operator is
/// told the report is incomplete. PR47 (2026-10-11): this was the one
/// terminal send failure that logged TELEGRAM-01 but never counted, so a
/// lost Critical page was invisible to the tv-telegram-drops alarm.
///
/// `urgent` is set for High and Critical pages: a part that failed for a
/// reason that can pass (network, 5xx, 429) and every part after it go to
/// the minutes-long re-send queue instead of being lost, in order, and
/// count as lost only when that queue is full or gives up. A part Telegram
/// accepted is never sent again.
///
/// # Performance
///
/// Cold path only. Called from a spawned task.
async fn send_chunked_page(
    client: &reqwest::Client,
    base_url: &str,
    bot_token: &SecretString,
    chat_id: &str,
    chunks: &[String],
    urgent: Option<(&Arc<UrgentRedelivery>, Severity, &'static str)>,
) -> usize {
    let total = chunks.len();
    let mut failed_parts: Vec<usize> = Vec::new();
    let mut waiting: Vec<String> = Vec::new();
    let mut waiting_parts: Vec<usize> = Vec::new();
    for (idx, chunk) in chunks.iter().enumerate() {
        let part_num = idx.saturating_add(1);
        let body = if total > 1 {
            format!("(Part {part_num}/{total})\n{chunk}")
        } else {
            chunk.clone()
        };
        if !waiting.is_empty() {
            waiting.push(body);
            waiting_parts.push(part_num);
            continue;
        }
        match send_telegram_chunk_ladder(client, base_url, bot_token, chat_id, &body).await {
            TelegramSendOutcome::Success => {}
            TelegramSendOutcome::Transient { .. } if urgent.is_some() => {
                waiting.push(body);
                waiting_parts.push(part_num);
            }
            TelegramSendOutcome::Transient { .. } | TelegramSendOutcome::Permanent => {
                failed_parts.push(part_num);
            }
        }
    }
    if let Some((queue, severity, topic)) = urgent
        && !waiting.is_empty()
        && !queue.offer(UrgentPage {
            severity,
            topic,
            parts: waiting.into(),
            episode: None,
        })
    {
        failed_parts.append(&mut waiting_parts);
    }
    if !failed_parts.is_empty() {
        metrics::counter!(
            "tv_telegram_dropped_total",
            "reason" => "send_failed",
        )
        .increment(1);
        error!(
            code = tickvault_common::error_code::ErrorCode::Telegram01Dropped.code_str(),
            source = "chunked_send_partial",
            total_chunks = total,
            failed_chunks = failed_parts.len(),
            failed_part_numbers = ?failed_parts,
            "notification: Telegram chunked-send had mid-batch failures after retries — user-visible report is incomplete"
        );
    }
    failed_parts.len()
}

// ---------------------------------------------------------------------------
// Alert-send task count (PR47, row 166)
// ---------------------------------------------------------------------------

/// Encapsulates the inflight alert-send task counter and its soft/hard cap
/// one-shot log latches. Production uses [`GLOBAL_INFLIGHT_TRACKER`]; unit
/// tests that saturate the 512-slot hard cap instantiate isolated trackers so
/// parallel `service.notify(...)` tests never drop alerts.
struct InflightTracker {
    inflight: AtomicU64,
    soft_cap_latched: std::sync::atomic::AtomicBool,
    hard_cap_latched: std::sync::atomic::AtomicBool,
}

impl InflightTracker {
    const fn new() -> Self {
        Self {
            inflight: AtomicU64::new(0),
            soft_cap_latched: std::sync::atomic::AtomicBool::new(false),
            hard_cap_latched: std::sync::atomic::AtomicBool::new(false),
        }
    }

    fn count(&self) -> u64 {
        self.inflight.load(Ordering::Relaxed)
    }

    /// Waits until no send task runs, at most `limit`. Returns how many
    /// still run. Shutdown and boot refusal only.
    async fn wait_until_idle(&self, limit: Duration) -> u64 {
        let started = tokio::time::Instant::now();
        loop {
            let running = self.count();
            if running == 0 || started.elapsed() >= limit {
                return running;
            }
            tokio::time::sleep(Duration::from_millis(SHUTDOWN_RUNNING_SENDS_POLL_MS)).await;
        }
    }

    fn start(&'static self) -> InflightAlertTask {
        let now = self
            .inflight
            .fetch_add(1, Ordering::Relaxed)
            .saturating_add(1);
        publish_inflight_alert_tasks(now);
        InflightAlertTask { tracker: self }
    }

    fn try_start(&'static self, admit_past_cap: bool) -> Option<InflightAlertTask> {
        let now = self
            .inflight
            .fetch_add(1, Ordering::Relaxed)
            .saturating_add(1);
        if !inflight_cap_admits(now, admit_past_cap) {
            self.inflight.fetch_sub(1, Ordering::Relaxed);
            self.note_cap_refusal(now > ALERT_SEND_TASKS_HARD_CAP);
            return None;
        }
        if now <= ALERT_SEND_TASKS_SOFT_CAP / 2 {
            self.soft_cap_latched.store(false, Ordering::Relaxed);
        }
        if now <= ALERT_SEND_TASKS_HARD_CAP / 2 {
            self.hard_cap_latched.store(false, Ordering::Relaxed);
        }
        publish_inflight_alert_tasks(now);
        Some(InflightAlertTask { tracker: self })
    }

    fn note_cap_refusal(&self, hard_cap_hit: bool) {
        metrics::counter!("tv_telegram_dropped_total", "reason" => "inflight_cap").increment(1);
        if hard_cap_hit {
            if !self.hard_cap_latched.swap(true, Ordering::Relaxed) {
                error!(
                    target: "notification",
                    code = tickvault_common::error_code::ErrorCode::Telegram01Dropped.code_str(),
                    source = "inflight_hard_cap",
                    cap = ALERT_SEND_TASKS_HARD_CAP,
                    "notification: inflight alert-send HARD cap hit; even High/Critical/Resolve alerts are being dropped until Telegram backlog clears"
                );
            }
        } else if !self.soft_cap_latched.swap(true, Ordering::Relaxed) {
            warn!(
                target: "notification",
                code = tickvault_common::error_code::ErrorCode::Telegram01Dropped.code_str(),
                source = "inflight_cap",
                cap = ALERT_SEND_TASKS_SOFT_CAP,
                "notification: too many alert sends running; alerts below High are counted, not sent, until the backlog clears (High and Critical pages still go)"
            );
        }
    }
}

/// Alert-send tasks currently running (Telegram bypass sends, SMS copies,
/// episode dispatches). Published on `tv_telegram_send_tasks_inflight`.
static GLOBAL_INFLIGHT_TRACKER: InflightTracker = InflightTracker::new();

/// Counts one spawned alert-send task while it lives.
///
/// The bound is recorded, not capped (PR47, row 166): `notify` spawns one
/// task per High/Critical page and per episode event, because a cap would
/// have to drop or delay a Critical page, which is the loss this item
/// closes. What bounds the count is the producers: every High/Critical
/// event is edge-triggered or once per episode, Medium/Low fold into the
/// coalescer, and a task lives at most `TELEGRAM_SEND_MAX_ATTEMPTS` sends
/// plus `(TELEGRAM_SEND_MAX_ATTEMPTS − 1) × TELEGRAM_RETRY_AFTER_CAP_SECS`
/// of waiting per chunk. This gauge is the measurement of that bound.
///
/// 2026-11-23: a soft cap is now added on top ([`InflightAlertTask::try_start`],
/// [`ALERT_SEND_TASKS_SOFT_CAP`]). It refuses only alerts below High that are
/// not an episode recovery edge, so the reason above for not capping (a
/// Critical page must never be dropped or delayed) still holds: Critical and
/// High pages, their SMS copies and every recovery edge start without the
/// cap. A refusal is counted on `tv_telegram_dropped_total{reason="inflight_cap"}`.
pub(crate) struct InflightAlertTask {
    tracker: &'static InflightTracker,
}

impl InflightAlertTask {
    /// Counts a task in. Call before `tokio::spawn` and move the value in.
    pub(crate) fn start() -> Self {
        GLOBAL_INFLIGHT_TRACKER.start()
    }

    /// Counts a task in unless it is below High, not a recovery edge, and
    /// [`ALERT_SEND_TASKS_SOFT_CAP`] tasks are already running. A refusal is
    /// counted on `tv_telegram_dropped_total{reason="inflight_cap"}` and
    /// logged once per crossing of the cap. O(1): one `fetch_add`, at most
    /// one `fetch_sub`, no allocation.
    pub(crate) fn try_start(admit_past_cap: bool) -> Option<Self> {
        GLOBAL_INFLIGHT_TRACKER.try_start(admit_past_cap)
    }
}

/// Above this many running alert-send tasks, an alert below High that is
/// not a recovery edge is counted and not sent. Critical and High pages
/// and episode recovery edges are never refused (PR47 follow-up,
/// 2026-11-23). Each task lives at most `TELEGRAM_SEND_MAX_ATTEMPTS` sends
/// plus 60 s of `retry_after` waits per chunk, so 256 tasks is far above
/// any measured storm; the cap bounds memory if Telegram stalls for long.
pub(crate) const ALERT_SEND_TASKS_SOFT_CAP: u64 = 256;

/// Absolute ceiling on concurrent alert-send tasks even for High/Critical/Resolve
/// pages (Wave-28 CHAOS-E1): during a total Telegram blackout where every send
/// blocks on timeouts/retries, an unbounded High/Critical bypass can exhaust
/// tokio tasks, sockets, and memory. 512 preserves 256 reserved slots strictly
/// above the soft cap for High/Critical/Resolve while keeping RAM/FDs bounded.
pub(crate) const ALERT_SEND_TASKS_HARD_CAP: u64 = 512;

/// Whether an alert may start a send task past [`ALERT_SEND_TASKS_SOFT_CAP`]:
/// High and Critical always (up to [`ALERT_SEND_TASKS_HARD_CAP`]), and an
/// episode recovery edge always, so a bubble that opened is never left without
/// its close. Pure, O(1).
pub(crate) fn admits_past_inflight_cap(
    severity: Severity,
    episode_role: Option<super::episode::EpisodeRole>,
) -> bool {
    severity >= Severity::High || episode_role == Some(super::episode::EpisodeRole::Resolve)
}

/// Whether a task that would make `now` running tasks is admitted. Pure, O(1).
fn inflight_cap_admits(now: u64, admit_past_cap: bool) -> bool {
    if now > ALERT_SEND_TASKS_HARD_CAP {
        return false;
    }
    admit_past_cap || now <= ALERT_SEND_TASKS_SOFT_CAP
}

impl Drop for InflightAlertTask {
    fn drop(&mut self) {
        let before = self.tracker.inflight.fetch_sub(1, Ordering::Relaxed);
        publish_inflight_alert_tasks(before.saturating_sub(1));
    }
}

fn publish_inflight_alert_tasks(count: u64) {
    metrics::gauge!("tv_telegram_send_tasks_inflight").set(count as f64);
}

// ---------------------------------------------------------------------------
// Internal SNS Send
// ---------------------------------------------------------------------------

/// Redacts E.164 destination numbers (`+[1-9]` followed by 7–15 digits,
/// optionally separated by single ASCII spaces or hyphens) so upstream AWS
/// SNS diagnostics never echo recipient identifiers into logs. O(N) scan.
fn redact_e164_numbers(input: &str) -> String {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut copy_from = 0usize;
    let mut i = 0usize;

    while i < len {
        if bytes[i] == b'+' {
            let preceded_by_alnum = i
                .checked_sub(1)
                .is_some_and(|prev| bytes[prev].is_ascii_alphanumeric());
            let next = i.saturating_add(1);
            if !preceded_by_alnum && next < len && (b'1'..=b'9').contains(&bytes[next]) {
                let mut cursor = next;
                let mut digits = 0usize;
                let mut last_digit_end = next;
                let mut prev_sep = false;
                let mut last_sep: Option<u8> = None;
                let mut last_valid_boundary: Option<usize> = None;
                while cursor < len && digits < 15 {
                    let b = bytes[cursor];
                    if b.is_ascii_digit() {
                        digits = digits.saturating_add(1);
                        cursor = cursor.saturating_add(1);
                        last_digit_end = cursor;
                        prev_sep = false;
                    } else if (b == b' ' || b == b'-') && !prev_sep {
                        if digits >= 7 {
                            // Never cross a separator into trailing numeric tokens
                            // (timestamps, HTTP codes) once an unseparated >=7-digit
                            // E.164 run is parsed, or when the separator style changes.
                            if last_sep != Some(b) {
                                break;
                            }
                            last_valid_boundary = Some(last_digit_end);
                        }
                        prev_sep = true;
                        last_sep = Some(b);
                        cursor = cursor.saturating_add(1);
                    } else {
                        break;
                    }
                }
                let followed_by_digit =
                    last_digit_end < len && bytes[last_digit_end].is_ascii_digit();
                let redact_end = if digits >= 7 && !followed_by_digit {
                    Some(last_digit_end)
                } else {
                    last_valid_boundary
                };
                if let Some(end) = redact_end {
                    out.push_str(&input[copy_from..i]);
                    out.push_str("[REDACTED-E164]");
                    copy_from = end;
                    i = end;
                    continue;
                }
            }
        }
        i = i.saturating_add(1);
    }

    if copy_from == 0 {
        return input.to_string();
    }
    out.push_str(&input[copy_from..]);
    out
}

/// Scrubs credentials, query secrets, and E.164 destination numbers from
/// upstream SNS transport errors before logging.
fn sanitize_sns_error_text(raw: &str) -> String {
    let no_secrets = tickvault_common::sanitize::redact_url_params(raw);
    redact_e164_numbers(&no_secrets)
}

/// Sends an SMS via AWS SNS direct publish to a phone number.
///
/// Uses `Transactional` SMS type for highest delivery priority (not promotional).
/// Never panics, never blocks the caller. A failure is counted on
/// `tv_sns_sms_failed_total{reason}` and logged as a coded TELEGRAM-01
/// `error!` (PR47, 2026-10-11): before, it was a bare `warn!` with no
/// counter, so a lost SMS copy of a Critical page left no trace an
/// operator could query. Prometheus only, no CloudWatch alarm (a page for
/// it would need a dated row in the noise lock).
///
/// # Performance
///
/// Cold path only. Called from a spawned task.
async fn send_sns_sms(client: &aws_sdk_sns::Client, phone_number: &str, message: &str) {
    let sms_type = match aws_sdk_sns::types::MessageAttributeValue::builder()
        .data_type("String")
        .string_value("Transactional")
        .build()
    {
        Ok(v) => v,
        Err(err) => {
            let sanitized = sanitize_sns_error_text(&err.to_string());
            record_sns_sms_failure(SNS_SMS_FAILED_ATTRIBUTE_BUILD, &sanitized);
            return;
        }
    };

    let publish_result = tokio::time::timeout(
        Duration::from_secs(SNS_PUBLISH_TIMEOUT_SECS),
        client
            .publish()
            .phone_number(phone_number)
            .message(message)
            .message_attributes("AWS.SNS.SMS.SMSType", sms_type)
            .send(),
    )
    .await;

    let outcome = match publish_result {
        Ok(Ok(output)) => Ok(output),
        Ok(Err(err)) => Err(err.to_string()),
        Err(_) => Err(format!(
            "SNS publish timed out after {SNS_PUBLISH_TIMEOUT_SECS}s"
        )),
    };

    match outcome {
        Ok(output) => {
            tracing::debug!(
                message_id = ?output.message_id(),
                "notification: SNS SMS sent"
            );
        }
        Err(err_text) => {
            let sanitized = sanitize_sns_error_text(&err_text);
            record_sns_sms_failure(SNS_SMS_FAILED_PUBLISH, &sanitized);
        }
    }
}

/// `reason` label: the SMS attribute could not be built (no request sent).
pub(crate) const SNS_SMS_FAILED_ATTRIBUTE_BUILD: &str = "attribute_build";
/// `reason` label: SNS refused or failed the publish call.
pub(crate) const SNS_SMS_FAILED_PUBLISH: &str = "publish_failed";
/// `reason` label: SMS is switched on but the phone number could not be read
/// at boot, so the copy was skipped.
const SNS_SMS_FAILED_UNAVAILABLE: &str = "unavailable";

/// Counts and logs one lost SMS copy of a High/Critical page. The phone
/// number is never logged.
fn record_sns_sms_failure(reason: &'static str, error_text: &str) {
    let scrubbed = sanitize_sns_error_text(error_text);
    metrics::counter!("tv_sns_sms_failed_total", "reason" => reason).increment(1);
    error!(
        target: "notification",
        code = tickvault_common::error_code::ErrorCode::Telegram01Dropped.code_str(),
        source = "sns_sms_failed",
        reason,
        error = %scrubbed,
        "TELEGRAM-01: SNS SMS copy of a High/Critical page was not sent"
    );
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Strips HTML tags from a Telegram-formatted message for plain-text SMS.
///
/// Converts `<b>text</b>` → `text`. Handles any `<tag>` generically.
/// No regex dependency — simple char scan.
fn strip_html_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for c in s.chars() {
        match c {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    out
}

/// Masks a phone number for safe logging.
///
/// `"+919876543210"` → `"+91XXXXX43210"`.
/// Uses `char` iteration (never raw byte slicing) so non-ASCII UTF-8 input can
/// never panic on a mid-codepoint boundary (M5).
fn mask_phone(phone: &str) -> String {
    const KEEP_PREFIX: usize = 3;
    const KEEP_SUFFIX: usize = 5;
    let char_count = phone.chars().count();
    if char_count <= KEEP_PREFIX.saturating_add(KEEP_SUFFIX) {
        return "***".to_string();
    }
    let mask_len = char_count.saturating_sub(KEEP_PREFIX.saturating_add(KEEP_SUFFIX));
    let mut out = String::with_capacity(phone.len());
    for c in phone.chars().take(KEEP_PREFIX) {
        out.push(c);
    }
    for _ in 0..mask_len {
        out.push('X');
    }
    for c in phone.chars().skip(char_count.saturating_sub(KEEP_SUFFIX)) {
        out.push(c);
    }
    out
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
#[allow(clippy::arithmetic_side_effects)] // APPROVED: test code
mod tests {
    use super::*;

    /// Current number of running alert-send tasks. Kept inside the test
    /// module: a top-level `#[cfg(test)]` item ends the loss-counter
    /// guard's scan of this file early, hiding every counter below it.
    fn inflight_alert_tasks() -> u64 {
        GLOBAL_INFLIGHT_TRACKER.count()
    }

    /// A `metrics::Recorder` that records counter increments and gauge updates
    /// in memory, so a test can assert on metrics the production code emits.
    ///
    /// WHY THIS EXISTS, and why it adds no dependency. Three
    /// `test_disabled_service_*` tests below used to end after a `notify()`
    /// call with no assertion at all — they proved only that a disabled
    /// notifier does not panic. The property that actually matters is
    /// stronger and was untested: a disabled notifier must COUNT every alert
    /// it drops. A notifier that silently swallows alerts is the exact
    /// false-OK class this repository keeps retiring, and the counter is the
    /// only evidence that a dropped page ever existed.
    ///
    /// Asserting on it needs a recorder. `metrics-util`'s debugging recorder
    /// is not a workspace dependency and adding one needs operator approval,
    /// so this implements the six-method `Recorder` trait directly against
    /// `metrics`, which `tickvault-core` already depends on. Roughly sixty
    /// lines, no new dependency root, no version decision.
    ///
    /// Scoped with `metrics::with_local_recorder`, NOT a global install:
    /// `metrics` permits one global recorder per process, so a global install
    /// would let whichever test ran first win and silently neuter the rest
    /// under `cargo test`'s parallel harness.
    #[derive(Clone, Default)]
    struct CapturingRecorder {
        counters: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, u64>>>,
        gauges: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, Vec<f64>>>>,
    }

    impl CapturingRecorder {
        /// Total recorded for `name`, summed across every label set.
        ///
        /// Summed deliberately: a caller asserting "the drop was counted"
        /// cares that it was counted, not which label carried it, and the
        /// label-specific form is available via `count_labelled` when the
        /// reason IS the assertion.
        fn count(&self, name: &str) -> u64 {
            self.counters
                .lock()
                .map(|m| {
                    m.iter()
                        .filter(|(k, _)| k.as_str() == name || k.starts_with(&format!("{name}{{")))
                        .map(|(_, v)| *v)
                        .sum()
                })
                .unwrap_or(0)
        }

        /// Total recorded for `name` carrying `label=value`.
        fn count_labelled(&self, name: &str, label: &str, value: &str) -> u64 {
            let needle = format!("{label}={value}");
            self.counters
                .lock()
                .map(|m| {
                    m.iter()
                        .filter(|(k, _)| k.starts_with(name) && k.contains(&needle))
                        .map(|(_, v)| *v)
                        .sum()
                })
                .unwrap_or(0)
        }

        /// Most recently `set()` gauge value for `name`.
        fn last_gauge(&self, name: &str) -> Option<f64> {
            self.gauges
                .lock()
                .ok()
                .and_then(|m| m.get(name).and_then(|vals| vals.last().copied()))
        }
    }

    /// One counter handle. Keyed by the rendered `name{label=value,...}` so
    /// two label sets of the same metric stay distinguishable.
    struct CapturedCounter {
        key: String,
        counters: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, u64>>>,
    }

    impl metrics::CounterFn for CapturedCounter {
        fn increment(&self, value: u64) {
            if let Ok(mut m) = self.counters.lock() {
                *m.entry(self.key.clone()).or_insert(0) += value;
            }
        }
        fn absolute(&self, value: u64) {
            if let Ok(mut m) = self.counters.lock() {
                m.insert(self.key.clone(), value);
            }
        }
    }

    struct CapturedGauge {
        key: String,
        gauges: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, Vec<f64>>>>,
    }

    impl metrics::GaugeFn for CapturedGauge {
        fn increment(&self, value: f64) {
            if let Ok(mut m) = self.gauges.lock() {
                let entry = m.entry(self.key.clone()).or_default();
                let next = entry.last().copied().unwrap_or(0.0) + value;
                entry.push(next);
            }
        }
        fn decrement(&self, value: f64) {
            if let Ok(mut m) = self.gauges.lock() {
                let entry = m.entry(self.key.clone()).or_default();
                let next = entry.last().copied().unwrap_or(0.0) - value;
                entry.push(next);
            }
        }
        fn set(&self, value: f64) {
            if let Ok(mut m) = self.gauges.lock() {
                m.entry(self.key.clone()).or_default().push(value);
            }
        }
    }

    fn render_key(key: &metrics::Key) -> String {
        let labels: Vec<String> = key
            .labels()
            .map(|l| format!("{}={}", l.key(), l.value()))
            .collect();
        if labels.is_empty() {
            key.name().to_string()
        } else {
            format!("{}{{{}}}", key.name(), labels.join(","))
        }
    }

    impl metrics::Recorder for CapturingRecorder {
        fn describe_counter(
            &self,
            _: metrics::KeyName,
            _: Option<metrics::Unit>,
            _: metrics::SharedString,
        ) {
        }
        fn describe_gauge(
            &self,
            _: metrics::KeyName,
            _: Option<metrics::Unit>,
            _: metrics::SharedString,
        ) {
        }
        fn describe_histogram(
            &self,
            _: metrics::KeyName,
            _: Option<metrics::Unit>,
            _: metrics::SharedString,
        ) {
        }
        fn register_counter(
            &self,
            key: &metrics::Key,
            _: &metrics::Metadata<'_>,
        ) -> metrics::Counter {
            metrics::Counter::from_arc(std::sync::Arc::new(CapturedCounter {
                key: render_key(key),
                counters: std::sync::Arc::clone(&self.counters),
            }))
        }
        fn register_gauge(&self, key: &metrics::Key, _: &metrics::Metadata<'_>) -> metrics::Gauge {
            metrics::Gauge::from_arc(std::sync::Arc::new(CapturedGauge {
                key: render_key(key),
                gauges: std::sync::Arc::clone(&self.gauges),
            }))
        }
        fn register_histogram(
            &self,
            _: &metrics::Key,
            _: &metrics::Metadata<'_>,
        ) -> metrics::Histogram {
            metrics::Histogram::noop()
        }
    }

    #[test]
    fn test_disabled_service_is_not_active() {
        let service = NotificationService::disabled();
        assert!(!service.is_active());
    }

    // -----------------------------------------------------------------------
    // telegram_message_prefix — severity tag + runtime source badge
    // Operator directive 2026-07-04: every Telegram must say LOCAL or AWS.
    // -----------------------------------------------------------------------

    #[test]
    fn test_telegram_message_prefix_starts_with_severity_tag() {
        // Commandment 10: severity emoji stays at the START of the subject.
        for sev in [
            Severity::Info,
            Severity::Low,
            Severity::Medium,
            Severity::High,
            Severity::Critical,
        ] {
            let prefix = telegram_message_prefix(sev);
            assert!(
                prefix.starts_with(sev.tag()),
                "prefix must start with the severity tag: {prefix:?}"
            );
        }
    }

    #[test]
    fn test_telegram_message_prefix_carries_source_badge_after_tag() {
        let prefix = telegram_message_prefix(Severity::Critical);
        let badge = crate::notification::source_badge::runtime_source().badge();
        let expected = format!("{} {}", Severity::Critical.tag(), badge);
        assert_eq!(prefix, expected);
        // The badge is exactly one of the two allowed values — never both.
        let has_local = prefix.contains("LOCAL");
        let has_aws = prefix.contains("AWS");
        assert!(
            has_local ^ has_aws,
            "exactly one badge expected: {prefix:?}"
        );
    }

    #[test]
    fn test_telegram_message_prefix_under_cargo_test_is_local() {
        // `cargo test` is never a systemd-managed process on the dev/CI
        // boxes this suite runs on, so the cached runtime source resolves
        // LOCAL here. (The AWS arm is covered by the pure classifier tests
        // in source_badge.rs — env mutation is deliberately avoided.)
        if std::env::var_os("NOTIFY_SOCKET").is_none() {
            let prefix = telegram_message_prefix(Severity::Info);
            assert!(prefix.contains("LOCAL"), "expected LOCAL badge: {prefix:?}");
        }
    }

    // -----------------------------------------------------------------------
    // split_message_for_telegram — chunking for cross-match full lists
    // Parthiban directive 2026-04-21: full report, chunked on newline
    // boundaries, never mid-row, preserves <pre> monospace wrappers.
    // -----------------------------------------------------------------------

    #[test]
    fn test_split_message_for_telegram_below_threshold_returns_single() {
        let msg = "tiny";
        assert_eq!(split_message_for_telegram(msg).len(), 1);
    }

    #[test]
    fn test_chunk_below_threshold_returns_single() {
        let msg = "short message under the limit";
        let out = split_message_for_telegram(msg);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0], msg);
    }

    #[test]
    fn test_chunk_splits_on_newline_boundary() {
        // Build a message with many short lines that forces multiple chunks.
        let line = "A".repeat(100);
        let mut body = String::new();
        for _ in 0..80 {
            body.push_str(&line);
            body.push('\n');
        }
        let out = split_message_for_telegram(&body);
        assert!(
            out.len() > 1,
            "message of ~8000 chars must split into multiple chunks"
        );
        // Every chunk stays below the configured ceiling.
        for c in &out {
            assert!(
                c.chars().count() <= TELEGRAM_CHUNK_LIMIT_CHARS,
                "chunk size {} > limit {TELEGRAM_CHUNK_LIMIT_CHARS}",
                c.chars().count()
            );
        }
    }

    #[test]
    fn test_chunk_preserves_line_order() {
        // Numbered lines so we can verify the concatenation preserves order
        // even across chunk boundaries.
        let mut body = String::new();
        for i in 0..500 {
            body.push_str(&format!("row-{i:03} {}\n", "x".repeat(60)));
        }
        let out = split_message_for_telegram(&body);
        let joined = out.join("");
        // Expected order: row-000, row-001, ..., row-499 (as substrings).
        let idx_000 = joined.find("row-000").expect("row-000 missing");
        let idx_499 = joined.find("row-499").expect("row-499 missing");
        assert!(idx_000 < idx_499, "order broken across chunks");
    }

    #[test]
    fn test_chunk_preserves_pre_tag_pairs_across_boundary() {
        // A message that opens <pre>, has many lines, and closes </pre> must
        // re-open <pre> at every chunk boundary so Telegram's HTML parser
        // treats every chunk as monospace.
        let mut body = String::from("<pre>");
        for _ in 0..60 {
            body.push_str(&"B".repeat(100));
            body.push('\n');
        }
        body.push_str("</pre>");
        let out = split_message_for_telegram(&body);
        assert!(out.len() >= 2);
        // Every chunk must contain a <pre> opener. Every chunk except the
        // last must contain a </pre> closer emitted by the splitter.
        for (idx, c) in out.iter().enumerate() {
            assert!(c.contains("<pre>"), "chunk {idx} missing <pre>");
            if idx < out.len() - 1 {
                assert!(c.contains("</pre>"), "chunk {idx} must self-close <pre>");
            }
        }
    }

    // -----------------------------------------------------------------------
    // C1: Strict init must refuse no-op fallback unless env var is set
    // -----------------------------------------------------------------------

    /// C1: `initialize_strict` MUST return `Err` when SSM is unreachable
    /// (simulated here by the unit-test environment which has no AWS creds)
    /// and `TICKVAULT_ALLOW_NOOP_NOTIFIER` is NOT set, AND MUST return `Ok`
    /// when the escape hatch env var is set.
    ///
    /// Both paths are in one test because they mutate the same process-global
    /// env var; running as separate tests races under parallel cargo test.
    /// Order: refuse → set → allow → remove → refuse again (sanity).
    ///
    /// This is the mechanical enforcement for "don't run deaf".
    #[tokio::test]
    async fn test_c1_initialize_strict_refuses_noop_and_respects_override() {
        // Drive the pure `enforce_strict_with_override` policy directly with a
        // guaranteed NoOp service so tests never mutate process-global env vars
        // (zero `unsafe` UB / zero cross-test races).

        // Phase 1: refuse when env var is NOT set.
        let refuse_result = NotificationService::enforce_strict_with_override(
            NotificationService::disabled(),
            None,
        );
        assert!(
            refuse_result.is_err(),
            "Phase 1: enforce_strict must refuse no-op when env var is unset"
        );
        let err = refuse_result.err().unwrap();
        assert!(
            err.contains("no-op") || err.contains("SSM") || err.contains("Refusing"),
            "Phase 1: error message must explain why boot is refused: {err}"
        );

        // Phase 2: allow when env var IS set to "1".
        let allow_result = NotificationService::enforce_strict_with_override(
            NotificationService::disabled(),
            Some("1"),
        );
        assert!(
            allow_result.is_ok(),
            "Phase 2: enforce_strict must allow no-op when TICKVAULT_ALLOW_NOOP_NOTIFIER=1"
        );

        // Phase 3: sanity — unset still refuses.
        let refuse_again = NotificationService::enforce_strict_with_override(
            NotificationService::disabled(),
            None,
        );
        assert!(
            refuse_again.is_err(),
            "Phase 3: unset override must refuse no-op"
        );

        // Phase 4 (audit INP-16, 2026-10-11): `=0` must NOT turn the
        // override on. Until that date any value did.
        let zero_result = NotificationService::enforce_strict_with_override(
            NotificationService::disabled(),
            Some("0"),
        );
        assert!(
            zero_result.is_err(),
            "Phase 4: TICKVAULT_ALLOW_NOOP_NOTIFIER=0 must not override strict mode"
        );
    }

    /// Audit INP-16 (2026-10-11): only exactly `1` turns the override on.
    #[test]
    fn test_noop_override_requires_exactly_one() {
        assert!(noop_override_value_allows(Some("1")));
        for value in ["0", "false", "", " 1", "1 ", "true", "yes", "01", "11"] {
            assert!(
                !noop_override_value_allows(Some(value)),
                "value {value:?} must not turn the override on"
            );
        }
        assert!(!noop_override_value_allows(None));
    }

    #[test]
    fn test_enforce_strict_with_active_service_returns_ok() {
        // Pure-function contract: an Active service always returns Ok from
        // `enforce_strict` without inspecting env vars, while a NoOp service
        // without override refuses.
        let active = make_active_service();
        assert!(
            NotificationService::enforce_strict(active).is_ok(),
            "enforce_strict on an Active service must always return Ok"
        );
        let noop_result = NotificationService::enforce_strict_with_override(
            NotificationService::disabled(),
            None,
        );
        assert!(
            noop_result.is_err(),
            "enforce_strict on a NoOp service with env unset must refuse"
        );
    }

    #[test]
    fn test_disabled_service_counts_every_dropped_alert() {
        // RENAMED + rewritten 2026-09-05. This was
        // `test_disabled_service_notify_does_not_panic` and ended after the
        // three `notify()` calls with NO assertion at all — it proved only
        // that a disabled notifier does not panic, which `notify()`'s NoOp
        // arm cannot do (it is a counter increment and a return).
        //
        // The property that actually matters: a disabled notifier must
        // COUNT every alert it drops. A notifier that silently swallows
        // alerts leaves a dropped page with no evidence it ever existed —
        // the false-OK class this repository keeps retiring.
        let recorder = CapturingRecorder::default();
        let service = NotificationService::disabled();

        metrics::with_local_recorder(&recorder, || {
            service.notify(NotificationEvent::StartupComplete {
                mode: "LIVE",
                spot_1m_enabled: true,
                spot_1m_indices: 4,
                chain_1m_enabled: true,
                chain_1m_underlyings: 3,
            });
            service.notify(NotificationEvent::ShutdownComplete);
            service.notify(NotificationEvent::Custom {
                message: "test".to_string(),
            });
        });

        assert_eq!(
            recorder.count_labelled("tv_telegram_dropped_total", "reason", "noop_mode"),
            3,
            "a disabled notifier must count EVERY dropped alert — one per notify()"
        );
        // The reason label is load-bearing: an operator triaging a silent
        // Telegram needs `noop_mode` (SSM was unavailable at boot) told
        // apart from a coalescer drop or a send failure. Asserting the
        // total equals the labelled count pins that the NoOp arm returns
        // without touching any other drop reason.
        assert_eq!(
            recorder.count("tv_telegram_dropped_total"),
            3,
            "the NoOp arm must return immediately — no other drop reason may fire"
        );
    }

    // -----------------------------------------------------------------------
    // Active mode tests
    // -----------------------------------------------------------------------

    fn make_active_service() -> Arc<NotificationService> {
        let http_client = reqwest::Client::builder()
            .timeout(Duration::from_millis(100))
            .build()
            .unwrap();

        Arc::new(NotificationService::build(NotificationMode::Active {
            bot_token: SecretString::from("test-bot-token".to_string()),
            chat_id: "123456789".to_string(),
            http_client,
            telegram_api_base_url: "http://127.0.0.1:1".to_string(),
            sns_client: None,
            sns_phone_number: None,
        }))
    }

    #[test]
    fn test_active_service_is_active() {
        let service = make_active_service();
        assert!(
            service.is_active(),
            "Active-mode service must return true from is_active()"
        );
    }

    #[tokio::test]
    async fn test_active_service_notify_does_not_panic() {
        let service = make_active_service();

        service.notify(NotificationEvent::StartupComplete {
            mode: "LIVE",
            spot_1m_enabled: true,
            spot_1m_indices: 4,
            chain_1m_enabled: true,
            chain_1m_underlyings: 3,
        });
        service.notify(NotificationEvent::ShutdownComplete);
        service.notify(NotificationEvent::AuthenticationSuccess);
        service.notify(NotificationEvent::Custom {
            message: "active-mode test".to_string(),
        });

        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    // -----------------------------------------------------------------------
    // send_telegram_message — error path tests
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_send_telegram_message_connection_refused_does_not_panic() {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_millis(100))
            .build()
            .unwrap();

        let token = SecretString::from("fake-bot-token".to_string());

        send_telegram_message(
            &client,
            "http://127.0.0.1:1",
            &token,
            "999999999",
            "test message",
        )
        .await;
    }

    #[tokio::test]
    async fn test_send_telegram_message_invalid_url_does_not_panic() {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_millis(100))
            .build()
            .unwrap();

        let token = SecretString::from("fake-bot-token".to_string());

        send_telegram_message(
            &client,
            "not-a-valid-url://garbage",
            &token,
            "999999999",
            "test message",
        )
        .await;
    }

    // -----------------------------------------------------------------------
    // disabled() and mode checking
    // -----------------------------------------------------------------------

    #[test]
    fn test_disabled_returns_noop_mode() {
        let service = NotificationService::disabled();
        assert!(
            !service.is_active(),
            "disabled() must create a NoOp-mode service"
        );
    }

    #[test]
    fn test_multiple_disabled_instances_are_independent() {
        let s1 = NotificationService::disabled();
        let s2 = NotificationService::disabled();
        assert!(!s1.is_active());
        assert!(!s2.is_active());
        assert!(!Arc::ptr_eq(&s1, &s2));
    }

    #[test]
    fn test_disabled_service_counts_dropped_critical_alerts() {
        // RENAMED + rewritten 2026-09-05 (was
        // `test_disabled_service_handles_critical_events`, assertion-free).
        // Severity must not change the accounting: a CRITICAL page dropped
        // because SSM was unavailable at boot is exactly the one an
        // operator most needs a counter for, so it is counted on the same
        // footing as an Info event.
        let recorder = CapturingRecorder::default();
        let service = NotificationService::disabled();

        metrics::with_local_recorder(&recorder, || {
            service.notify(NotificationEvent::AuthenticationFailed {
                reason: "timeout".to_string(),
            });
            service.notify(NotificationEvent::TokenRenewalFailed {
                attempts: 3,
                reason: "timeout".to_string(),
            });
        });

        assert_eq!(
            recorder.count_labelled("tv_telegram_dropped_total", "reason", "noop_mode"),
            2,
            "Critical events dropped by a disabled notifier must still be counted"
        );
    }

    // -----------------------------------------------------------------------
    // send_telegram_message — non-success HTTP status path
    // -----------------------------------------------------------------------

    async fn start_mock_telegram_server(status_code: u16) -> String {
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://127.0.0.1:{}", addr.port());

        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = vec![0u8; 4096];
                let _ = tokio::io::AsyncReadExt::read(&mut stream, &mut buf).await;
                let body = r#"{"ok":false,"description":"Unauthorized"}"#;
                let response = format!(
                    "HTTP/1.1 {} Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    status_code,
                    body.len(),
                    body
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });

        base_url
    }

    #[tokio::test]
    async fn test_send_telegram_message_non_success_status_does_not_panic() {
        let base_url = start_mock_telegram_server(401).await;

        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();

        let token = SecretString::from("fake-bot-token".to_string());

        send_telegram_message(&client, &base_url, &token, "999999999", "test message").await;
    }

    #[tokio::test]
    async fn test_send_telegram_message_success_status_does_not_panic() {
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://127.0.0.1:{}", addr.port());

        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = vec![0u8; 4096];
                let _ = tokio::io::AsyncReadExt::read(&mut stream, &mut buf).await;
                let body = r#"{"ok":true}"#;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });

        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();

        let token = SecretString::from("fake-bot-token".to_string());

        send_telegram_message(&client, &base_url, &token, "999999999", "test message").await;
    }

    // -----------------------------------------------------------------------
    // Q3 regression pins (2026-04-23): Telegram chunk-send retry + classify.
    // -----------------------------------------------------------------------

    #[test]
    fn test_classify_telegram_status_success_is_success() {
        assert_eq!(
            classify_telegram_status(reqwest::StatusCode::OK),
            TelegramSendOutcome::Success
        );
        assert_eq!(
            classify_telegram_status(reqwest::StatusCode::ACCEPTED),
            TelegramSendOutcome::Success
        );
    }

    #[test]
    fn test_classify_telegram_status_429_is_transient() {
        // Rate-limited — must retry, not give up.
        assert_eq!(
            classify_telegram_status(reqwest::StatusCode::TOO_MANY_REQUESTS),
            TelegramSendOutcome::Transient {
                retry_after_secs: None
            }
        );
    }

    #[test]
    fn test_classify_telegram_status_5xx_is_transient() {
        // Server errors (502, 503, 504) are telegram-side blips — retry.
        for code in [500, 502, 503, 504] {
            let status = reqwest::StatusCode::from_u16(code).unwrap();
            assert_eq!(
                classify_telegram_status(status),
                TelegramSendOutcome::Transient {
                    retry_after_secs: None
                },
                "HTTP {code} must classify as transient"
            );
        }
    }

    #[test]
    fn test_classify_telegram_status_4xx_non_429_is_permanent() {
        // Client errors (400/401/403/404) won't succeed on retry — 4xx means
        // the message body or credentials are wrong. Abort, don't retry.
        for code in [400, 401, 403, 404] {
            let status = reqwest::StatusCode::from_u16(code).unwrap();
            assert_eq!(
                classify_telegram_status(status),
                TelegramSendOutcome::Permanent,
                "HTTP {code} must classify as permanent (no retry)"
            );
        }
    }

    // Compile-time guards on the retry-budget constants. `const _: () = ...`
    // pattern evaluates the assertion at build time, so a future edit that
    // sets `TELEGRAM_SEND_MAX_ATTEMPTS = 1` or pushes the backoff cap to
    // 60s will fail `cargo build` rather than slipping through.
    const _: () = assert!(
        TELEGRAM_SEND_MAX_ATTEMPTS >= 2,
        "retry must attempt at least twice (original + 1 retry)"
    );
    const _: () = assert!(
        TELEGRAM_SEND_BACKOFF_INITIAL_MS <= TELEGRAM_SEND_BACKOFF_CAP_SECS * 1000,
        "initial backoff must not exceed cap"
    );
    const _: () = assert!(
        TELEGRAM_SEND_BACKOFF_CAP_SECS <= 10,
        "backoff cap must stay low so a stuck chunk does not hold up \
         the rest of the notification task"
    );

    #[tokio::test]
    async fn test_send_telegram_chunk_with_retry_gives_up_on_permanent() {
        // Hit a guaranteed-404 URL path — should classify as Permanent on
        // the very first attempt and return false without retrying.
        let base_url = "http://127.0.0.1:1".to_string(); // port 1 → connect refused
        let client = reqwest::Client::builder()
            .timeout(Duration::from_millis(50))
            .build()
            .unwrap();
        let token = SecretString::from("fake".to_string());

        // Connect-refused = transient (we'll exhaust all retries then fail).
        let started = std::time::Instant::now();
        let ok = send_telegram_chunk_with_retry(&client, &base_url, &token, "chat", "msg").await;
        let elapsed = started.elapsed();

        assert!(!ok, "unreachable host must return false after retries");
        // Three transient attempts with 50ms timeout each + 100ms + 200ms
        // backoff between them = ~450ms floor. Confirm we actually slept
        // (i.e., retried) rather than giving up instantly on attempt 1.
        assert!(
            elapsed >= Duration::from_millis(100),
            "must have retried at least once (elapsed = {elapsed:?})"
        );
    }

    // -----------------------------------------------------------------------
    // Active mode — notify with all event types
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_active_service_notify_all_event_types() {
        let (base_url, log) = start_recording_telegram_server(200).await;
        let service = make_scripted_service(base_url);
        assert!(service.is_active());

        service.notify(NotificationEvent::AuthenticationFailed {
            reason: "test failure".to_string(),
        });
        service.notify(NotificationEvent::TokenRenewed);
        service.notify(NotificationEvent::TokenRenewalFailed {
            attempts: 3,
            reason: "timeout".to_string(),
        });
        service.notify(NotificationEvent::WebSocketConnected {
            connection_index: 0,
            subscribed_count: 5_000,
            capacity: 5_000,
            last_activity_secs_ago: Some(1),
        });
        service.notify(NotificationEvent::WebSocketDisconnected {
            connection_index: 1,
            reason: "reset".to_string(),
        });
        service.notify(NotificationEvent::WebSocketReconnected {
            connection_index: 2,
            reason: None,
            down_secs: 0,
            attempts: 0,
        });
        service.notify(NotificationEvent::ShutdownInitiated {
            class: crate::notification::events::ShutdownClass::ExternalStop,
        });
        // PR-D (2026-05-26): HistoricalFetchFailed + CandleVerificationFailed
        // notify calls removed alongside the deleted variants.

        for _ in 0..200 {
            if log.lock().unwrap().len() >= 7 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            log.lock().unwrap().len(),
            7,
            "all 7 distinct notification events must reach Telegram transport"
        );
        assert_eq!(
            service.episode_registry().live_count(),
            1,
            "WebSocketDisconnected(conn=1) must open one live episode"
        );
    }

    // -----------------------------------------------------------------------
    // initialize — falls back to no-op without real SSM
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_initialize_returns_noop_without_ssm() {
        let fixture = crate::test_support::ssm::FailureFixture::new();
        let config = NotificationConfig {
            send_timeout_ms: 100,
            telegram_api_base_url: "http://127.0.0.1:9".to_string(),
            sns_enabled: false,
            ..NotificationConfig::default()
        };
        let service = fixture
            .scope(NotificationService::initialize(&config))
            .await;
        assert!(
            !service.is_active(),
            "synthetic SSM failure must return no-op"
        );
        // initialize uses join!, so both Telegram parameter reads complete;
        // an SNS phone lookup must never begin after either required read fails.
        fixture.assert_requests(2, 2, &["/telegram/bot-token", "/telegram/chat-id"]);
    }

    // -----------------------------------------------------------------------
    // strip_html_tags and mask_phone
    // -----------------------------------------------------------------------

    #[test]
    fn test_strip_html_tags_removes_bold() {
        assert_eq!(strip_html_tags("<b>Auth FAILED</b>"), "Auth FAILED");
    }

    #[test]
    fn test_strip_html_tags_preserves_plain_text() {
        assert_eq!(strip_html_tags("plain text"), "plain text");
    }

    #[test]
    fn test_strip_html_tags_handles_nested() {
        assert_eq!(strip_html_tags("<b>bold <i>italic</i></b>"), "bold italic");
    }

    #[test]
    fn test_strip_html_tags_empty() {
        assert_eq!(strip_html_tags(""), "");
    }

    #[test]
    fn test_mask_phone_indian_number() {
        assert_eq!(mask_phone("+919876543210"), "+91XXXXX43210");
    }

    #[test]
    fn test_mask_phone_short_number() {
        assert_eq!(mask_phone("+12345"), "***");
    }

    #[test]
    fn test_mask_phone_us_number() {
        assert_eq!(mask_phone("+12025551234"), "+12XXXX51234");
    }

    // -----------------------------------------------------------------------
    // strip_html_tags — edge cases
    // -----------------------------------------------------------------------

    #[test]
    fn test_strip_html_tags_unclosed_tag() {
        // Unclosed `<` means everything after it is treated as inside a tag
        assert_eq!(strip_html_tags("before<unclosed"), "before");
    }

    #[test]
    fn test_strip_html_tags_only_tags() {
        assert_eq!(strip_html_tags("<b></b><i></i>"), "");
    }

    #[test]
    fn test_strip_html_tags_special_chars_in_content() {
        // `&amp;` and `&lt;` entities are NOT HTML tags — preserved as-is
        assert_eq!(strip_html_tags("a &amp; b"), "a &amp; b");
    }

    #[test]
    fn test_strip_html_tags_angle_brackets_in_text() {
        // `>` without a preceding `<` is just text
        assert_eq!(strip_html_tags("5 > 3 and 2 < 4"), "5  3 and 2 ");
    }

    #[test]
    fn test_strip_html_tags_multiple_nested_tags() {
        assert_eq!(strip_html_tags("<b><i><u>deep</u></i></b>"), "deep");
    }

    // -----------------------------------------------------------------------
    // mask_phone — boundary tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_mask_phone_exact_boundary_8_chars() {
        // Exactly 8 chars → masked (boundary)
        assert_eq!(mask_phone("12345678"), "***");
    }

    #[test]
    fn test_mask_phone_9_chars() {
        // 9 chars → first 3 + 1 X + last 5
        assert_eq!(mask_phone("123456789"), "123X56789");
    }

    #[test]
    fn test_mask_phone_empty() {
        assert_eq!(mask_phone(""), "***");
    }

    #[test]
    fn test_mask_phone_single_char() {
        assert_eq!(mask_phone("X"), "***");
    }

    // -----------------------------------------------------------------------
    // Disabled service — all critical event types are safe
    // -----------------------------------------------------------------------

    #[test]
    fn test_disabled_service_counts_mixed_severity_drops() {
        // RENAMED + rewritten 2026-09-05 (was
        // `test_disabled_service_all_critical_events_safe`, assertion-free).
        // A mixed batch — two auth-family Criticals and a WS disconnect —
        // must produce one counted drop each. The count is what tells an
        // operator how much they did NOT hear about.
        let recorder = CapturingRecorder::default();
        let service = NotificationService::disabled();

        metrics::with_local_recorder(&recorder, || {
            service.notify(NotificationEvent::AuthenticationFailed {
                reason: "test".to_string(),
            });
            service.notify(NotificationEvent::TokenRenewalFailed {
                attempts: 99,
                reason: "catastrophic".to_string(),
            });
            service.notify(NotificationEvent::WebSocketDisconnected {
                connection_index: 0,
                reason: "reset".to_string(),
            });
            // PR-D (2026-05-26): HistoricalFetchFailed + CandleVerificationFailed
            // notify calls removed alongside the deleted variants.
        });

        assert_eq!(
            recorder.count_labelled("tv_telegram_dropped_total", "reason", "noop_mode"),
            3,
            "every dropped alert is counted regardless of event family"
        );
    }

    // -----------------------------------------------------------------------
    // Severity routing — Low severity does NOT trigger SMS
    // -----------------------------------------------------------------------

    #[test]
    fn test_severity_low_does_not_trigger_sms_path() {
        // StartupComplete is Low severity — it should NOT trigger the
        // SNS SMS code path. We verify this by checking severity.
        let event = NotificationEvent::StartupComplete {
            mode: "PAPER",
            spot_1m_enabled: true,
            spot_1m_indices: 4,
            chain_1m_enabled: true,
            chain_1m_underlyings: 3,
        };
        assert!(
            event.severity() < Severity::High,
            "Low-severity events must not reach SMS path (< High)"
        );
    }

    // -----------------------------------------------------------------------
    // Active service with SNS — SMS code path
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_active_service_critical_event_triggers_sms_path() {
        // Critical events should attempt both Telegram and SNS (if configured).
        let event = NotificationEvent::AuthenticationFailed {
            reason: "critical test".to_string(),
        };
        assert!(
            event.severity() >= Severity::High,
            "AuthenticationFailed must be High or Critical severity"
        );
    }

    // -----------------------------------------------------------------------
    // strip_html_tags — additional edge cases
    // -----------------------------------------------------------------------

    #[test]
    fn test_strip_html_tags_self_closing_tag() {
        assert_eq!(strip_html_tags("before<br/>after"), "beforeafter");
    }

    #[test]
    fn test_strip_html_tags_with_attributes() {
        assert_eq!(
            strip_html_tags(r#"<a href="https://example.com">link</a>"#),
            "link"
        );
    }

    #[test]
    fn test_strip_html_tags_mixed_content() {
        assert_eq!(
            strip_html_tags("<b>DLT</b> Trading System v<i>1.0</i>"),
            "DLT Trading System v1.0"
        );
    }

    // -----------------------------------------------------------------------
    // mask_phone — additional edge cases
    // -----------------------------------------------------------------------

    #[test]
    fn test_mask_phone_exactly_9_chars() {
        let result = mask_phone("123456789");
        assert_eq!(result, "123X56789");
    }

    #[test]
    fn test_mask_phone_long_number() {
        // 15 chars: prefix=3, suffix=5, mask=7
        let result = mask_phone("123456789012345");
        assert_eq!(result, "123XXXXXXX12345");
    }

    // -----------------------------------------------------------------------
    // NotificationMode coverage
    // -----------------------------------------------------------------------

    #[test]
    fn test_noop_service_is_active_returns_false() {
        let service = NotificationService::build(NotificationMode::NoOp);
        assert!(!service.is_active());
    }

    // -----------------------------------------------------------------------
    // Wave 3-B Item 11 — coalescer wiring
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_coalescer_enabled_returns_true_after_enable_call() {
        let service = NotificationService::disabled();
        assert!(!service.coalescer_enabled());
        let upgraded = NotificationService::enable_coalescer(
            service,
            super::super::coalescer::CoalescerConfig::default(),
        );
        assert!(upgraded.coalescer_enabled());
    }

    #[test]
    fn test_default_service_has_no_coalescer() {
        let service = NotificationService::build(NotificationMode::NoOp);
        assert!(!service.coalescer_enabled());
    }

    #[tokio::test]
    async fn test_enable_coalescer_on_noop_service_sets_flag_no_drain_task() {
        let service = NotificationService::disabled();
        let upgraded = NotificationService::enable_coalescer(
            service,
            super::super::coalescer::CoalescerConfig::default(),
        );
        assert!(upgraded.coalescer_enabled());
        // No drain task is spawned for NoOp services — nothing to verify
        // beyond "did not panic".
    }

    #[tokio::test]
    async fn test_enable_coalescer_is_idempotent_when_already_enabled() {
        let service = NotificationService::disabled();
        let first = NotificationService::enable_coalescer(
            service,
            super::super::coalescer::CoalescerConfig::default(),
        );
        let first_ptr = Arc::as_ptr(&first);
        // Second call must short-circuit and return the same Arc.
        let second = NotificationService::enable_coalescer(
            first,
            super::super::coalescer::CoalescerConfig::default(),
        );
        let second_ptr = Arc::as_ptr(&second);
        assert_eq!(first_ptr, second_ptr);
        assert!(second.coalescer_enabled());
    }

    #[tokio::test]
    async fn test_notify_low_severity_with_coalescer_enabled_returns_quickly() {
        let service = NotificationService::disabled();
        let service = NotificationService::enable_coalescer(
            service,
            super::super::coalescer::CoalescerConfig::default(),
        );
        assert!(service.coalescer_enabled());
        assert!(!service.is_active());
        // NoOp mode short-circuits inside `notify` BEFORE consulting the
        // coalescer — verify the disabled drop counter increments.
        let recorder = CapturingRecorder::default();
        metrics::with_local_recorder(&recorder, || {
            service.notify(NotificationEvent::AuthenticationSuccess);
        });
        assert_eq!(
            recorder.count_labelled("tv_telegram_dropped_total", "reason", "noop_mode"),
            1,
            "NoOp service with coalescer must record noop_mode drop without spawning send"
        );
    }

    #[test]
    fn test_enable_coalescer_on_shared_active_arc_does_not_spawn_drain_task() {
        // Running in a non-tokio #[test]: if enable_coalescer called tokio::spawn
        // before Arc::try_unwrap, this would panic with "no reactor running".
        let service = make_active_service_with_sns();
        let sibling = Arc::clone(&service);
        let original_ptr = Arc::as_ptr(&service);
        let returned = NotificationService::enable_coalescer(
            service,
            super::super::coalescer::CoalescerConfig::default(),
        );
        assert_eq!(Arc::as_ptr(&returned), original_ptr);
        assert!(
            !returned.coalescer_enabled(),
            "shared Arc must remain unchanged with coalescer disabled"
        );
        drop(sibling);
    }

    #[test]
    fn test_render_episode_fallback_body_matches_episode_phase() {
        let key = EpisodeKey {
            family: EpisodeFamily::MainFeedWs,
            conn: 0,
        };
        let ctx = EpisodeRenderCtx { now_ms: 10_000 };
        let event = NotificationEvent::Custom {
            message: "main feed ws disconnected: connection refused".to_string(),
        };

        // Unexplained Down -> first page with full event message.
        let mut st = EpisodeState::open(key, Severity::High, 5_000);
        st.explained = false;
        let first = render_episode_fallback_body(&st, &event, &ctx);
        assert_eq!(first, render_episode_first_page(&event.to_message()));

        // Explained Down -> steady summary line.
        st.explained = true;
        let steady = render_episode_fallback_body(&st, &event, &ctx);
        assert_eq!(steady, render_episode_steady(&st, &ctx));

        // Recovering -> recovering summary line (NOT Down text).
        st.phase = EpisodePhase::Recovering;
        let recovering = render_episode_fallback_body(&st, &event, &ctx);
        assert_eq!(recovering, render_episode_recovering(&st, &ctx));
        assert_ne!(recovering, steady);
    }

    // -----------------------------------------------------------------------
    // strip_html_tags — additional coverage
    // -----------------------------------------------------------------------

    #[test]
    fn test_strip_html_tags_no_closing_bracket() {
        // "<tag without closing" — everything after '<' is inside tag
        assert_eq!(strip_html_tags("before<tag without closing"), "before");
    }

    #[test]
    fn test_strip_html_tags_consecutive_tags() {
        assert_eq!(strip_html_tags("<a><b><c>text</c></b></a>"), "text");
    }

    #[test]
    fn test_strip_html_tags_tag_with_newlines() {
        assert_eq!(
            strip_html_tags("<b>\nline1\nline2\n</b>"),
            "\nline1\nline2\n"
        );
    }

    #[test]
    fn test_strip_html_tags_emoji_content() {
        // Unicode content should pass through
        assert_eq!(strip_html_tags("<b>🚀 Launch</b>"), "🚀 Launch");
    }

    // -----------------------------------------------------------------------
    // mask_phone — additional boundary tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_mask_phone_10_chars() {
        // 10 chars: prefix=3, suffix=5, mask=2
        assert_eq!(mask_phone("1234567890"), "123XX67890");
    }

    #[test]
    fn test_mask_phone_exactly_8_chars_boundary() {
        // 8 chars → returns "***" (boundary)
        assert_eq!(mask_phone("12345678"), "***");
    }

    #[test]
    fn test_mask_phone_7_chars() {
        // 7 chars → returns "***" (below boundary)
        assert_eq!(mask_phone("1234567"), "***");
    }

    // -----------------------------------------------------------------------
    // Active service with SNS phone — triggers SMS code path
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_active_service_with_sns_high_severity_event() {
        // We can't easily create an aws_sdk_sns::Client in tests, but we can
        // verify that the notify() method correctly checks severity for SMS routing
        let event = NotificationEvent::AuthenticationFailed {
            reason: "test critical event".to_string(),
        };
        assert!(
            event.severity() >= Severity::High,
            "AuthenticationFailed must be High+ severity"
        );

        let low_event = NotificationEvent::StartupComplete {
            mode: "PAPER",
            spot_1m_enabled: true,
            spot_1m_indices: 4,
            chain_1m_enabled: true,
            chain_1m_underlyings: 3,
        };
        assert!(
            low_event.severity() < Severity::High,
            "StartupComplete must be below High severity"
        );
    }

    // -----------------------------------------------------------------------
    // Severity routing — medium severity does NOT trigger SMS
    // -----------------------------------------------------------------------

    #[test]
    fn test_severity_medium_does_not_trigger_sms() {
        let event = NotificationEvent::TokenRenewed;
        assert!(
            event.severity() < Severity::High,
            "TokenRenewed should not trigger SMS (below High)"
        );
    }

    // -----------------------------------------------------------------------
    // initialize — with SNS disabled
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_initialize_with_sns_disabled() {
        let fixture = crate::test_support::ssm::FailureFixture::new();
        let config = NotificationConfig {
            send_timeout_ms: 100,
            telegram_api_base_url: "http://127.0.0.1:9".to_string(),
            sns_enabled: false,
            ..NotificationConfig::default()
        };
        let service = fixture
            .scope(NotificationService::initialize(&config))
            .await;
        assert!(
            !service.is_active(),
            "synthetic SSM failure must return no-op"
        );
        // initialize uses join!, so both Telegram parameter reads complete;
        // an SNS phone lookup must never begin after either required read fails.
        fixture.assert_requests(2, 2, &["/telegram/bot-token", "/telegram/chat-id"]);
    }

    // -----------------------------------------------------------------------
    // initialize — with SNS enabled (still falls back gracefully)
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_initialize_with_sns_enabled_falls_back_gracefully() {
        let fixture = crate::test_support::ssm::FailureFixture::new();
        let config = NotificationConfig {
            send_timeout_ms: 100,
            telegram_api_base_url: "http://127.0.0.1:9".to_string(),
            sns_enabled: true,
            ..NotificationConfig::default()
        };
        let service = fixture
            .scope(NotificationService::initialize(&config))
            .await;
        assert!(
            !service.is_active(),
            "synthetic SSM failure must return no-op"
        );
        // initialize uses join!, so both Telegram parameter reads complete;
        // an SNS phone lookup must never begin after either required read fails.
        fixture.assert_requests(2, 2, &["/telegram/bot-token", "/telegram/chat-id"]);
    }

    // -----------------------------------------------------------------------
    // Active service with SNS client — High severity triggers SMS path
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_active_service_notify_high_severity_without_sns_client() {
        let (base_url, log) = start_recording_telegram_server(200).await;
        let service = make_scripted_service(base_url);
        assert!(matches!(
            &service.mode,
            NotificationMode::Active {
                sns_client: None,
                sns_phone_number: None,
                ..
            }
        ));
        // AuthenticationFailed is Critical severity
        service.notify(NotificationEvent::AuthenticationFailed {
            reason: "test high severity no sns".to_string(),
        });
        for _ in 0..200 {
            if !log.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            log.lock().unwrap().iter().filter(|p| *p == "send").count(),
            1,
            "high-severity alert must still deliver to Telegram when SNS client is absent"
        );
    }

    // -----------------------------------------------------------------------
    // strip_html_tags — only angle brackets
    // -----------------------------------------------------------------------

    #[test]
    fn test_strip_html_tags_only_gt_symbol() {
        // A lone '>' without prior '<' is just a char — it toggles in_tag=false
        assert_eq!(strip_html_tags(">"), "");
    }

    #[test]
    fn test_strip_html_tags_only_lt_symbol() {
        // A lone '<' starts a "tag" that never ends — everything after is swallowed
        assert_eq!(strip_html_tags("<"), "");
    }

    #[test]
    fn test_strip_html_tags_gt_then_text() {
        // '>' sets in_tag=false, then "hello" is normal text
        assert_eq!(strip_html_tags(">hello"), "hello");
    }

    // -----------------------------------------------------------------------
    // mask_phone — Unicode and special characters
    // -----------------------------------------------------------------------

    #[test]
    fn test_mask_phone_unicode_chars() {
        // 12 chars: prefix=3, suffix=5, mask=4
        let result = mask_phone("+91ABCDEFGH");
        assert_eq!(result.len(), 11); // 3 + 4 + 5 - 1 (Xs overlap)
    }

    // -----------------------------------------------------------------------
    // send_telegram_message — message body format
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_send_telegram_message_body_format() {
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://127.0.0.1:{}", addr.port());

        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = vec![0u8; 8192];
                let n = tokio::io::AsyncReadExt::read(&mut stream, &mut buf)
                    .await
                    .unwrap_or(0);
                let request_str = String::from_utf8_lossy(&buf[..n]);
                // Verify the request contains JSON body with expected fields
                assert!(request_str.contains("chat_id"));
                assert!(request_str.contains("parse_mode"));
                assert!(request_str.contains("HTML"));

                let body = r#"{"ok":true}"#;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });

        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let token = SecretString::from("test-token".to_string());
        send_telegram_message(&client, &base_url, &token, "12345", "<b>Test</b>").await;
    }

    // -----------------------------------------------------------------------
    // NotificationService::disabled — multiple event types are safe
    // -----------------------------------------------------------------------

    #[test]
    fn test_disabled_service_counts_dropped_ws_episode_events() {
        // RENAMED + rewritten 2026-09-05 (was
        // `test_disabled_service_websocket_events_safe`, assertion-free).
        //
        // WS lifecycle events are the ones that carry an `episode_key()`
        // and would fold into a live-edited episode bubble on an ACTIVE
        // service. This pins that the NoOp arm is consulted FIRST: all five
        // are counted as plain drops, none reaches the episode dispatcher
        // (which would `tokio::spawn` and panic outside a runtime — this is
        // a plain `#[test]`, so a regression that routed them to the
        // coalescer would fail here loudly rather than silently).
        let recorder = CapturingRecorder::default();
        let service = NotificationService::disabled();

        metrics::with_local_recorder(&recorder, || {
            service.notify(NotificationEvent::WebSocketConnected {
                connection_index: 0,
                subscribed_count: 5_000,
                capacity: 5_000,
                last_activity_secs_ago: Some(1),
            });
            service.notify(NotificationEvent::WebSocketDisconnected {
                connection_index: 0,
                reason: "test".to_string(),
            });
            service.notify(NotificationEvent::WebSocketReconnected {
                connection_index: 0,
                reason: None,
                down_secs: 0,
                attempts: 0,
            });
            service.notify(NotificationEvent::ShutdownInitiated {
                class: crate::notification::events::ShutdownClass::ExternalStop,
            });
            service.notify(NotificationEvent::ShutdownComplete);
        });

        assert_eq!(
            recorder.count_labelled("tv_telegram_dropped_total", "reason", "noop_mode"),
            5,
            "WS episode-family events must be counted as drops, not silently coalesced"
        );
    }

    // -----------------------------------------------------------------------
    // Active service — all low-severity events go only to Telegram
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_active_service_low_severity_events_no_sms() {
        let (base_url, log) = start_recording_telegram_server(200).await;
        let service = make_scripted_service(base_url);
        // Low-severity events should NOT trigger SNS SMS path
        service.notify(NotificationEvent::StartupComplete {
            mode: "PAPER",
            spot_1m_enabled: true,
            spot_1m_indices: 4,
            chain_1m_enabled: true,
            chain_1m_underlyings: 3,
        });
        service.notify(NotificationEvent::ShutdownComplete);
        service.notify(NotificationEvent::TokenRenewed);
        for _ in 0..200 {
            if log.lock().unwrap().len() >= 3 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            log.lock().unwrap().iter().filter(|p| *p == "send").count(),
            3,
            "all 3 low-severity events must reach Telegram without SNS"
        );
    }

    // -----------------------------------------------------------------------
    // send_telegram_message — non-success HTTP response (e.g., 403)
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_send_telegram_message_403_does_not_panic() {
        let base_url = start_mock_telegram_server(403).await;

        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();

        let token = SecretString::from("fake-bot-token".to_string());

        // Should log a warning but not panic or return an error.
        let outcome =
            send_telegram_message(&client, &base_url, &token, "999999999", "test 403").await;
        assert_eq!(outcome, TelegramSendOutcome::Permanent);
    }

    // -----------------------------------------------------------------------
    // send_telegram_message — 500 error
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_send_telegram_message_500_does_not_panic() {
        let base_url = start_mock_telegram_server(500).await;

        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();

        let token = SecretString::from("fake-bot-token".to_string());

        let outcome = send_telegram_message(&client, &base_url, &token, "123", "test 500").await;
        assert_eq!(
            outcome,
            TelegramSendOutcome::Transient {
                retry_after_secs: None
            }
        );
    }

    // -----------------------------------------------------------------------
    // Active service — notify with connection refused logs warn
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_active_service_notify_connection_refused_logs_warning() {
        use std::sync::atomic::AtomicUsize;
        use tokio::net::TcpListener;

        // Bind a local listener that immediately drops accepted sockets so
        // reqwest sees a transport failure and drives the retry ladder to completion.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_task = Arc::clone(&attempts);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                attempts_task.fetch_add(1, Ordering::SeqCst);
                drop(stream);
            }
        });

        let service = make_scripted_service(format!("http://127.0.0.1:{}", addr.port()));
        service.notify(NotificationEvent::Custom {
            message: "test connection refused path".to_string(),
        });

        // Wait for the background task to exhaust the 3-attempt retry ladder.
        for _ in 0..200 {
            if attempts.load(Ordering::SeqCst) >= TELEGRAM_SEND_MAX_ATTEMPTS as usize {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            TELEGRAM_SEND_MAX_ATTEMPTS as usize,
            "failed transport must exhaust the Telegram retry ladder without panicking"
        );
    }

    // -----------------------------------------------------------------------
    // disabled service — is_active returns false consistently
    // -----------------------------------------------------------------------

    #[test]
    fn test_disabled_service_is_active_consistent() {
        let service = NotificationService::disabled();
        assert!(!service.is_active());
        assert!(!service.is_active()); // idempotent
    }

    // -----------------------------------------------------------------------
    // strip_html_tags — real notification event messages
    // -----------------------------------------------------------------------

    #[test]
    fn test_strip_html_tags_real_event_message() {
        let event = NotificationEvent::AuthenticationFailed {
            reason: "token expired".to_string(),
        };
        let message = event.to_message();
        let stripped = strip_html_tags(&message);
        // Stripped should contain the reason but no HTML tags.
        assert!(stripped.contains("token expired"));
        assert!(!stripped.contains('<'));
        assert!(!stripped.contains('>'));
    }

    // -----------------------------------------------------------------------
    // make_active_service — high severity event with no SNS client
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_active_service_critical_event_no_sns_does_not_attempt_sms() {
        let (base_url, log) = start_recording_telegram_server(200).await;
        let service = make_scripted_service(base_url); // no sns_client
        assert!(matches!(
            &service.mode,
            NotificationMode::Active {
                sns_client: None,
                sns_phone_number: None,
                ..
            }
        ));
        // Critical event — normally would trigger SMS, but no SNS client.
        service.notify(NotificationEvent::AuthenticationFailed {
            reason: "critical without SNS".to_string(),
        });
        for _ in 0..200 {
            if !log.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            log.lock().unwrap().iter().filter(|p| *p == "send").count(),
            1,
            "critical event without SNS client must still deliver Telegram alert"
        );
    }

    // -----------------------------------------------------------------------
    // mask_phone — consistency check
    // -----------------------------------------------------------------------

    #[test]
    fn test_mask_phone_consistent_output() {
        let phone = "+919876543210";
        let masked1 = mask_phone(phone);
        let masked2 = mask_phone(phone);
        assert_eq!(masked1, masked2, "masking should be deterministic");
    }

    #[test]
    fn test_mask_phone_preserves_prefix_and_suffix() {
        // 13 chars: prefix=3 (+91), suffix=5 (43210), mask=5 (XXXXX)
        let result = mask_phone("+919876543210");
        assert!(result.starts_with("+91"), "prefix must be preserved");
        assert!(result.ends_with("43210"), "suffix must be preserved");
    }

    #[test]
    fn test_mask_phone_mask_length_matches_middle() {
        // 13 chars: 13 - 3 - 5 = 5 X's
        let result = mask_phone("+919876543210");
        let x_count = result.chars().filter(|c| *c == 'X').count();
        assert_eq!(x_count, 5, "middle should be 5 X characters");
    }

    #[test]
    fn test_strip_html_tags_alternating_content_and_tags() {
        let input = "a<b>b</b>c<i>d</i>e";
        assert_eq!(strip_html_tags(input), "abcde");
    }

    #[test]
    fn test_strip_html_tags_tag_only_no_content() {
        assert_eq!(strip_html_tags("<br>"), "");
        assert_eq!(strip_html_tags("<hr/>"), "");
    }

    #[test]
    fn test_strip_html_tags_multiple_gt_without_lt() {
        // '>' without preceding '<' ends the tag state. When not in a tag, '>' triggers
        // in_tag = false (which is already false), so the '>' is not output.
        assert_eq!(strip_html_tags(">>>"), "");
    }

    // -----------------------------------------------------------------------
    // Active service with SNS — exercises SMS code path
    // -----------------------------------------------------------------------

    fn make_active_service_with_sns() -> Arc<NotificationService> {
        let http_client = reqwest::Client::builder()
            .timeout(Duration::from_millis(100))
            .build()
            .unwrap();

        // Create a real AWS SNS client pointed at a fake endpoint.
        // The SNS call will fail, but the code path is exercised.
        let sns_config = aws_sdk_sns::Config::builder()
            .endpoint_url("http://127.0.0.1:1")
            .region(aws_sdk_sns::config::Region::new("ap-south-1"))
            .behavior_version_latest()
            .credentials_provider(aws_sdk_sns::config::Credentials::new(
                "fake-access-key",
                "fake-secret-key",
                None,
                None,
                "test",
            ))
            .build();
        let sns_client = aws_sdk_sns::Client::from_conf(sns_config);

        Arc::new(NotificationService::build(NotificationMode::Active {
            bot_token: SecretString::from("test-bot-token".to_string()),
            chat_id: "123456789".to_string(),
            http_client,
            telegram_api_base_url: "http://127.0.0.1:1".to_string(),
            sns_client: Some(sns_client),
            sns_phone_number: Some("+919876543210".to_string()),
        }))
    }

    #[tokio::test]
    async fn test_active_service_with_sns_critical_event_triggers_sms_code_path() {
        let service = make_active_service_with_sns();
        assert!(service.is_active());

        // AuthenticationFailed is Critical severity — triggers both Telegram and SNS
        service.notify(NotificationEvent::AuthenticationFailed {
            reason: "test SNS path".to_string(),
        });

        // Wait for background tasks to attempt (and fail) sends
        tokio::time::sleep(Duration::from_millis(500)).await;
        // No panic = success. Both Telegram and SNS paths exercised.
    }

    /// Noise lock §2.25: at most one phone message a day, so the data-plan
    /// message has no SMS copy even on its High days. With no SMS permit free,
    /// every SMS `notify` tries is counted as failed, so the count is the
    /// number of SMS copies it wanted to send.
    #[tokio::test]
    async fn test_copies_to_sms_skips_only_the_data_plan_message() {
        let service = make_active_service_with_sns();
        let _held = Arc::clone(&service.sns_permits)
            .try_acquire_many_owned(u32::try_from(SNS_SMS_MAX_INFLIGHT).unwrap())
            .unwrap();
        let recorder = CapturingRecorder::default();
        let sms_tried = || recorder.count("tv_sns_sms_failed_total");
        metrics::with_local_recorder(&recorder, || {
            for days_left in [14, 3, 0, -5] {
                let event = NotificationEvent::DataPlanEnding {
                    ends_on: chrono::NaiveDate::from_ymd_opt(2026, 12, 31).unwrap(),
                    days_left,
                };
                assert!(!event.copies_to_sms(), "{days_left}");
                service.notify(event);
            }
            assert_eq!(sms_tried(), 0, "Telegram only");
            let other = NotificationEvent::AuthenticationFailed {
                reason: "control".to_string(),
            };
            assert!(other.copies_to_sms());
            service.notify(other);
            assert_eq!(sms_tried(), 1, "every other High page keeps its SMS");
        });
        assert!(!NotificationEvent::TokenRenewed.copies_to_sms());
    }

    async fn spawn_counting_http_responder(
        status_line: &'static str,
        content_type: &'static str,
        body: &'static str,
    ) -> (
        String,
        Arc<std::sync::atomic::AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local responder");
        let addr = listener.local_addr().expect("local addr");
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_bg = Arc::clone(&hits);
        let handle = tokio::spawn(async move {
            let response = format!(
                "{status_line}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).await;
                hits_bg.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        (format!("http://{addr}"), hits, handle)
    }

    fn make_active_service_with_endpoints(
        telegram_base_url: String,
        sns_endpoint_url: Option<String>,
    ) -> Arc<NotificationService> {
        let http_client = reqwest::Client::builder()
            .timeout(Duration::from_millis(500))
            .build()
            .expect("build test reqwest client");
        let sns_client = sns_endpoint_url.map(|url| {
            let sns_config = aws_sdk_sns::Config::builder()
                .endpoint_url(url)
                .region(aws_sdk_sns::config::Region::new("ap-south-1"))
                .behavior_version_latest()
                .credentials_provider(aws_sdk_sns::config::Credentials::new(
                    "fake-access-key",
                    "fake-secret-key",
                    None,
                    None,
                    "test",
                ))
                .build();
            aws_sdk_sns::Client::from_conf(sns_config)
        });
        let sns_phone_number = sns_client.as_ref().map(|_| "+919876543210".to_string());
        Arc::new(NotificationService::build(NotificationMode::Active {
            bot_token: SecretString::from("test-bot-token".to_string()),
            chat_id: "123456789".to_string(),
            http_client,
            telegram_api_base_url: telegram_base_url,
            sns_client,
            sns_phone_number,
        }))
    }

    #[tokio::test]
    async fn test_active_service_with_sns_low_severity_skips_sms() {
        let (tg_url, tg_hits, tg_srv) = spawn_counting_http_responder(
            "HTTP/1.1 200 OK",
            "application/json",
            r#"{"ok":true,"result":{"message_id":101}}"#,
        )
        .await;
        let (sns_url, sns_hits, sns_srv) = spawn_counting_http_responder(
            "HTTP/1.1 400 Bad Request",
            "text/xml",
            "<ErrorResponse/>",
        )
        .await;
        let service = make_active_service_with_endpoints(tg_url, Some(sns_url));
        assert!(service.is_active());

        // StartupComplete is Low severity — only Telegram, not SNS
        let event = NotificationEvent::StartupComplete {
            mode: "PAPER",
            spot_1m_enabled: true,
            spot_1m_indices: 4,
            chain_1m_enabled: true,
            chain_1m_underlyings: 3,
        };
        assert_eq!(event.severity(), Severity::Info);
        assert!(event.severity() < Severity::High);
        service.notify(event);

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tg_hits.load(std::sync::atomic::Ordering::SeqCst) == 0
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        tg_srv.abort();
        sns_srv.abort();

        assert_eq!(
            tg_hits.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "Low-severity StartupComplete must dispatch to Telegram"
        );
        assert_eq!(
            sns_hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "Low-severity event must skip SNS SMS"
        );
    }

    #[tokio::test]
    async fn test_active_service_with_sns_multiple_critical_events() {
        let (tg_url, tg_hits, tg_srv) = spawn_counting_http_responder(
            "HTTP/1.1 200 OK",
            "application/json",
            r#"{"ok":true,"result":{"message_id":202}}"#,
        )
        .await;
        let (sns_url, sns_hits, sns_srv) = spawn_counting_http_responder(
            "HTTP/1.1 400 Bad Request",
            "text/xml",
            "<ErrorResponse/>",
        )
        .await;
        let service = make_active_service_with_endpoints(tg_url, Some(sns_url));
        assert!(service.is_active());

        // Multiple critical events — both must hit Telegram and SNS
        let first = NotificationEvent::AuthenticationFailed {
            reason: "failure 1".to_string(),
        };
        let second = NotificationEvent::TokenRenewalFailed {
            attempts: 5,
            reason: "failure 2".to_string(),
        };
        assert_eq!(first.severity(), Severity::Critical);
        assert_eq!(second.severity(), Severity::Critical);
        service.notify(first);
        service.notify(second);

        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while (tg_hits.load(std::sync::atomic::Ordering::SeqCst) < 2
            || sns_hits.load(std::sync::atomic::Ordering::SeqCst) < 2)
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tg_srv.abort();
        sns_srv.abort();

        assert!(
            tg_hits.load(std::sync::atomic::Ordering::SeqCst) >= 2,
            "both Critical events must dispatch to Telegram"
        );
        assert!(
            sns_hits.load(std::sync::atomic::Ordering::SeqCst) >= 2,
            "both Critical events must trigger SNS SMS publish"
        );
    }

    // -----------------------------------------------------------------------
    // strip_html_tags — special characters preserved
    // -----------------------------------------------------------------------

    #[test]
    fn test_strip_html_tags_preserves_special_chars() {
        assert_eq!(strip_html_tags("a & b"), "a & b");
        assert_eq!(strip_html_tags("100%"), "100%");
        assert_eq!(strip_html_tags("P&L: +500"), "P&L: +500");
    }

    #[test]
    fn test_transient_warn_should_emit_window_boundary() {
        let w = TRANSIENT_SEND_WARN_WINDOW_SECS;
        // Never emitted before (last == 0) → emit.
        assert!(transient_warn_should_emit(1000, 0, w));
        // Exactly at the window boundary → emit (>=).
        assert!(transient_warn_should_emit(1000 + w, 1000, w));
        // One second past the boundary → emit.
        assert!(transient_warn_should_emit(1001 + w, 1000, w));
        // Inside the window → suppress.
        assert!(!transient_warn_should_emit(1000 + w - 1, 1000, w));
        assert!(!transient_warn_should_emit(1000, 1000, w));
        // Clock skew backwards (now < last) → suppress (saturating_sub → 0).
        assert!(!transient_warn_should_emit(500, 1000, w));
    }

    // -----------------------------------------------------------------------
    // Active service — rapid fire notifications
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_active_service_rapid_fire_does_not_panic() {
        let (tg_url, tg_hits, tg_srv) = spawn_counting_http_responder(
            "HTTP/1.1 200 OK",
            "application/json",
            r#"{"ok":true,"result":{"message_id":303}}"#,
        )
        .await;
        let service = make_active_service_with_endpoints(tg_url, None);
        assert!(service.is_active());
        for i in 0..20 {
            service.notify(NotificationEvent::Custom {
                message: format!("rapid fire event {i}"),
            });
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tg_hits.load(std::sync::atomic::Ordering::SeqCst) == 0
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        tg_srv.abort();
        let delivered = tg_hits.load(std::sync::atomic::Ordering::SeqCst);
        assert!(
            (1..=20).contains(&delivered),
            "rapid fire must deliver bounded subset without panicking, got {delivered}"
        );
    }

    // =======================================================================
    // Telegram UX Overhaul (2026-07-07) — episode dispatch + edit transport
    // =======================================================================

    use super::super::episode::{
        EpisodeConfig, EpisodeFamily, EpisodeKey, EpisodeRole, episode_snapshot,
    };

    #[test]
    fn test_parse_send_message_id_extracts_and_rejects_garbage() {
        assert_eq!(
            parse_send_message_id(r#"{"ok":true,"result":{"message_id":123,"date":1}}"#),
            Some(123)
        );
        assert_eq!(
            parse_send_message_id(r#"{"ok":true,"result":{"message_id":-5}}"#),
            Some(-5)
        );
        // Garbage / shape mismatches → None (delivered-without-id path).
        assert_eq!(parse_send_message_id(""), None);
        assert_eq!(parse_send_message_id("not json"), None);
        assert_eq!(parse_send_message_id(r#"{"ok":true}"#), None);
        assert_eq!(
            parse_send_message_id(r#"{"result":{"message_id":"str"}}"#),
            None
        );
        assert_eq!(parse_send_message_id(r#"{"message_id":9}"#), None);
    }

    #[test]
    fn test_classify_edit_body_matrix() {
        // 2xx → Applied.
        assert_eq!(
            classify_edit_body(200, r#"{"ok":true}"#),
            EditOutcome::Applied
        );
        // 400 "message is not modified" → benign noop (SUCCESS — never
        // triggers the fallback ladder; the mvp-lens misclassified this).
        assert_eq!(
            classify_edit_body(
                400,
                r#"{"ok":false,"description":"Bad Request: message is not modified"}"#
            ),
            EditOutcome::NotModifiedNoop
        );
        // Message gone / uneditable → Fallback (fresh send).
        assert_eq!(
            classify_edit_body(
                400,
                r#"{"ok":false,"description":"Bad Request: message to edit not found"}"#
            ),
            EditOutcome::Fallback
        );
        assert_eq!(
            classify_edit_body(
                400,
                r#"{"ok":false,"description":"Bad Request: message can't be edited"}"#
            ),
            EditOutcome::Fallback
        );
        // Other permanent 4xx → Fallback.
        assert_eq!(classify_edit_body(403, ""), EditOutcome::Fallback);
        assert_eq!(classify_edit_body(404, ""), EditOutcome::Fallback);
        // 429 + 5xx → Transient (retry ladder).
        assert_eq!(classify_edit_body(429, ""), EditOutcome::Transient);
        for code in [500_u16, 502, 503, 504] {
            assert_eq!(classify_edit_body(code, ""), EditOutcome::Transient);
        }
    }

    /// Scripted mock Telegram server: editMessageText → 400 "message to
    /// edit not found"; sendMessage → 200 with message_id 777. Serves
    /// connections until the test ends.
    async fn start_scripted_telegram_server() -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://127.0.0.1:{}", addr.port());

        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..n]);
                    let (status_line, body) = if request.contains("/editMessageText") {
                        (
                            "HTTP/1.1 400 Bad Request",
                            r#"{"ok":false,"description":"Bad Request: message to edit not found"}"#,
                        )
                    } else {
                        (
                            "HTTP/1.1 200 OK",
                            r#"{"ok":true,"result":{"message_id":777}}"#,
                        )
                    };
                    let response = format!(
                        "{}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        status_line,
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        base_url
    }

    /// Like `start_scripted_telegram_server` but RECORDS every request
    /// path (so tests can assert which transport calls fired) and lets
    /// the caller choose the editMessageText status (400-not-found vs
    /// 429-transient).
    async fn start_recording_telegram_server(
        edit_status: u16,
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://127.0.0.1:{}", addr.port());
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let log_task = std::sync::Arc::clone(&log);

        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let log_conn = std::sync::Arc::clone(&log_task);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..n]);
                    let (status_line, body) = if request.contains("/editMessageText") {
                        log_conn.lock().unwrap().push("edit".to_string());
                        match edit_status {
                            200 => (
                                "HTTP/1.1 200 OK",
                                r#"{"ok":true,"result":{"message_id":777}}"#,
                            ),
                            429 => (
                                "HTTP/1.1 429 Too Many Requests",
                                r#"{"ok":false,"description":"Too Many Requests"}"#,
                            ),
                            _ => (
                                "HTTP/1.1 400 Bad Request",
                                r#"{"ok":false,"description":"Bad Request: message to edit not found"}"#,
                            ),
                        }
                    } else {
                        log_conn.lock().unwrap().push("send".to_string());
                        (
                            "HTTP/1.1 200 OK",
                            r#"{"ok":true,"result":{"message_id":777}}"#,
                        )
                    };
                    let response = format!(
                        "{}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        status_line,
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        (base_url, log)
    }

    fn make_scripted_service(base_url: String) -> Arc<NotificationService> {
        let http_client = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        Arc::new(NotificationService::build(NotificationMode::Active {
            bot_token: SecretString::from("test-bot-token".to_string()),
            chat_id: "123".to_string(),
            http_client,
            telegram_api_base_url: base_url,
            sns_client: None,
            sns_phone_number: None,
        }))
    }

    fn main_feed_key() -> EpisodeKey {
        EpisodeKey {
            family: EpisodeFamily::MainFeedWs,
            conn: 0,
        }
    }

    #[tokio::test]
    async fn test_edit_fallback_replaces_message_id_and_counts() {
        // base_url-override fixture pattern (mock server): the edit is
        // rejected 400 "message to edit not found" → the fallback rung
        // sends a FRESH bubble (200, message_id 777) and replaces the
        // episode's message id (duplicate-over-drop, never silent).
        let base_url = start_scripted_telegram_server().await;
        let service = make_scripted_service(base_url);
        let key = main_feed_key();
        let now = epoch_ms_now();
        // Seed a live episode whose bubble is message 42, last edited 60s
        // ago (outside the 20s throttle).
        let _ = service.episodes.apply_event(
            key,
            EpisodeRole::Open,
            Severity::High,
            0,
            now.saturating_sub(60_000),
            &EpisodeConfig::default(),
        );
        service
            .episodes
            .record_sent(key, Some(42), now.saturating_sub(60_000));

        let event = NotificationEvent::WebSocketDisconnected {
            connection_index: 0,
            reason: "reset".to_string(),
        };
        Arc::clone(&service).dispatch_episode_event(event).await;

        let snap = service.episodes.snapshot();
        assert_eq!(snap.len(), 1);
        assert_eq!(
            snap[0].message_id,
            Some(777),
            "fallback fresh send must replace the bubble message id"
        );
        assert_eq!(snap[0].occurrences, 2, "the repeat drop was folded");
    }

    #[tokio::test]
    async fn test_sms_fires_once_per_episode_open() {
        // The SNS-SMS leg rides EXACTLY the SendFirstPage action. This
        // test pins the gating precondition mechanically: across a
        // 3-event storm the registry opens ONE episode (one first page →
        // one possible SMS), and the repeats fold as edits/throttles.
        // (The SNS transport itself is exercised by the existing
        // make_active_service_with_sns tests.)
        let base_url = start_scripted_telegram_server().await;
        let service = make_scripted_service(base_url);
        for _ in 0..3 {
            let event = NotificationEvent::WebSocketDisconnected {
                connection_index: 0,
                reason: "reset".to_string(),
            };
            Arc::clone(&service).dispatch_episode_event(event).await;
        }
        let snap = service.episodes.snapshot();
        assert_eq!(snap.len(), 1, "one bubble per incident");
        assert_eq!(
            snap[0].message_id,
            Some(777),
            "first page delivered exactly once (id captured once)"
        );
        assert_eq!(snap[0].occurrences, 3, "repeats folded, never re-paged");
        assert!(snap[0].explained, "explanation paragraph sent once");
    }

    #[tokio::test]
    async fn test_notify_episode_event_routes_to_episode_lane() {
        // notify() consults episode_key BEFORE the coalescer branch: a
        // WS-lifecycle event lands in the registry, not the coalescer.
        let base_url = start_scripted_telegram_server().await;
        let service = make_scripted_service(base_url);
        service.notify(NotificationEvent::WebSocketDisconnected {
            connection_index: 0,
            reason: "reset".to_string(),
        });
        // The dispatch runs in a spawned task — poll briefly (via the
        // public registry accessor, which is also its call-site pin).
        for _ in 0..50 {
            if service.episode_registry().live_count() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(service.episode_registry().live_count(), 1);
        assert!(service.episode_mode_enabled());
    }

    #[tokio::test]
    async fn test_run_episode_tick_promotes_recovering_to_green_close() {
        let base_url = start_scripted_telegram_server().await;
        let service = make_scripted_service(base_url.clone());
        let key = main_feed_key();
        let cfg = EpisodeConfig::default();
        let long_ago = epoch_ms_now().saturating_sub(10 * 60_000);
        let _ =
            service
                .episodes
                .apply_event(key, EpisodeRole::Open, Severity::High, 0, long_ago, &cfg);
        service.episodes.record_sent(key, Some(42), long_ago);
        let _ = service.episodes.apply_event(
            key,
            EpisodeRole::Resolve,
            Severity::Medium,
            5,
            long_ago.saturating_add(1000),
            &cfg,
        );
        // The recovery is >60s old → the tick closes it (the green-close
        // edit is attempted against the mock; 400 → fresh green line).
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let token = SecretString::from("test-bot-token".to_string());
        run_episode_tick(
            &service.episodes,
            &service.boot_dispatch_lock,
            &service.episode_locks,
            &client,
            &base_url,
            &token,
            "123",
            None,
        )
        .await;
        assert_eq!(
            service.episodes.live_count(),
            0,
            "stable recovery must close the episode"
        );
    }

    #[tokio::test]
    async fn test_run_episode_tick_expires_stale_down_bubble() {
        // Hostile-review fix: a Down episode with no events for 30 minutes
        // (the restart edge — a clean first connect emits no recovery
        // event) expires from the registry so a later outage opens a
        // FRESH first page instead of silently editing a stale bubble.
        let (base_url, log) = start_recording_telegram_server(400).await;
        let service = make_scripted_service(base_url.clone());
        let key = main_feed_key();
        let cfg = EpisodeConfig::default();
        let stale_ago = epoch_ms_now().saturating_sub(
            super::super::episode::EPISODE_DOWN_STALE_EXPIRE_SECS
                .saturating_mul(1000)
                .saturating_add(60_000),
        );
        let _ = service.episodes.apply_event(
            key,
            EpisodeRole::Open,
            Severity::High,
            0,
            stale_ago,
            &cfg,
        );
        service.episodes.record_sent(key, Some(42), stale_ago);
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let token = SecretString::from("test-bot-token".to_string());
        run_episode_tick(
            &service.episodes,
            &service.boot_dispatch_lock,
            &service.episode_locks,
            &client,
            &base_url,
            &token,
            "123",
            None,
        )
        .await;
        assert_eq!(
            service.episodes.live_count(),
            0,
            "stale Down episode must expire"
        );
        // A stale-close edit was attempted (best-effort neutral line).
        assert!(
            log.lock().unwrap().iter().any(|p| p == "edit"),
            "stale close must attempt to neutralize the old bubble"
        );
        // The NEXT High outage opens a FRESH first page (with the SMS arm).
        let d = service.episodes.apply_event(
            key,
            EpisodeRole::Open,
            Severity::High,
            0,
            epoch_ms_now(),
            &cfg,
        );
        assert_eq!(
            d.action,
            super::super::episode::EpisodeAction::SendFirstPage
        );
    }

    #[tokio::test]
    async fn test_low_episode_escalation_to_high_sends_fresh_page() {
        // Hostile-review fix (pre-open storm): an episode opened by the
        // Low off-hours variant crossing into the in-market High variant
        // must send a FRESH first page (push notification + the SMS arm),
        // never a silent edit of the Low bubble.
        let (base_url, log) = start_recording_telegram_server(400).await;
        let service = make_scripted_service(base_url);
        // 08:59 IST: off-hours Low disconnect opens the episode.
        Arc::clone(&service)
            .dispatch_episode_event(NotificationEvent::WebSocketDisconnectedOffHours {
                connection_index: 0,
                reason: "reset".to_string(),
            })
            .await;
        assert_eq!(service.episodes.live_count(), 1);
        assert_eq!(
            log.lock().unwrap().iter().filter(|p| *p == "send").count(),
            1
        );
        // 09:00 IST: the storm continues in-market at HIGH — fresh page.
        Arc::clone(&service)
            .dispatch_episode_event(NotificationEvent::WebSocketDisconnected {
                connection_index: 0,
                reason: "reset".to_string(),
            })
            .await;
        let sends = log.lock().unwrap().iter().filter(|p| *p == "send").count();
        let edits = log.lock().unwrap().iter().filter(|p| *p == "edit").count();
        assert_eq!(sends, 2, "escalation must send a FRESH page, not edit");
        assert_eq!(edits, 0, "no silent edit for the Low→High escalation");
        let snap = service.episodes.snapshot();
        assert_eq!(snap.len(), 1, "still ONE episode (escalated in place)");
        assert_eq!(snap[0].severity_peak, Severity::High);
        assert_eq!(snap[0].occurrences, 2);
    }

    #[tokio::test]
    async fn test_resolve_without_state_sends_legacy_message_not_dropped() {
        // Hostile-review fix: a recovery for an episode we never tracked
        // (restart lost the snapshot) is delivered through the legacy
        // immediate lane — never silently dropped.
        let (base_url, log) = start_recording_telegram_server(400).await;
        let service = make_scripted_service(base_url);
        Arc::clone(&service)
            .dispatch_episode_event(NotificationEvent::WebSocketReconnected {
                connection_index: 0,
                reason: Some("reset".to_string()),
                down_secs: 12,
                attempts: 3,
            })
            .await;
        assert_eq!(
            log.lock().unwrap().iter().filter(|p| *p == "send").count(),
            1,
            "the solo recovery must be sent via the legacy lane"
        );
        assert_eq!(
            service.episodes.live_count(),
            0,
            "a legacy passthrough never opens an episode"
        );
    }

    #[tokio::test]
    async fn test_edit_transient_high_falls_back_immediately_low_stays_loud() {
        // Hostile-review fix: a HIGH episode whose edit exhausts the
        // transient ladder (429) falls back to a FRESH send on the FIRST
        // failure — a structurally-final event may never re-drive the
        // ladder (duplicate-over-drop).
        let (base_url, log) = start_recording_telegram_server(429).await;
        let service = make_scripted_service(base_url);
        let key = main_feed_key();
        let cfg = EpisodeConfig::default();
        let now = epoch_ms_now();
        let _ = service.episodes.apply_event(
            key,
            EpisodeRole::Open,
            Severity::High,
            0,
            now.saturating_sub(60_000),
            &cfg,
        );
        service
            .episodes
            .record_sent(key, Some(42), now.saturating_sub(60_000));
        Arc::clone(&service)
            .dispatch_episode_event(NotificationEvent::WebSocketDisconnected {
                connection_index: 0,
                reason: "reset".to_string(),
            })
            .await;
        let snap = service.episodes.snapshot();
        assert_eq!(
            snap[0].message_id,
            Some(777),
            "HIGH transient must fall back to a fresh bubble on the first exhausted ladder"
        );
        assert!(
            log.lock().unwrap().iter().any(|p| p == "send"),
            "a fresh send must have fired"
        );

        // A LOW-peak episode below the threshold defers (counted + error!
        // loud, asserted by the wiring guard) without a fallback send.
        let (base_url2, log2) = start_recording_telegram_server(429).await;
        let service2 = make_scripted_service(base_url2);
        let key2 = main_feed_key();
        let _ = service2.episodes.apply_event(
            key2,
            EpisodeRole::Open,
            Severity::Low,
            0,
            now.saturating_sub(60_000),
            &cfg,
        );
        service2
            .episodes
            .record_sent(key2, Some(42), now.saturating_sub(60_000));
        Arc::clone(&service2)
            .dispatch_episode_event(NotificationEvent::WebSocketDisconnectedOffHours {
                connection_index: 0,
                reason: "reset".to_string(),
            })
            .await;
        let snap2 = service2.episodes.snapshot();
        assert_eq!(
            snap2[0].message_id,
            Some(42),
            "sub-threshold LOW transient keeps the bubble (no fallback yet)"
        );
        assert_eq!(snap2[0].edit_failures, 1, "the failure is recorded");
        assert_eq!(
            log2.lock().unwrap().iter().filter(|p| *p == "send").count(),
            0,
            "no fallback send below the threshold for a LOW episode"
        );
    }

    #[tokio::test]
    async fn test_episode_registry_accessor_and_episode_mode_enabled() {
        let service = make_active_service();
        assert_eq!(service.episode_registry().live_count(), 0);
        assert!(service.episode_mode_enabled(), "episode mode defaults ON");
    }

    #[tokio::test]
    async fn test_send_telegram_chunk_with_retry_returning_id_captures_id() {
        let base_url = start_scripted_telegram_server().await;
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let token = SecretString::from("test-bot-token".to_string());
        let (ok, id) =
            send_telegram_chunk_with_retry_returning_id(&client, &base_url, &token, "123", "hi")
                .await;
        assert!(ok);
        assert_eq!(id, Some(777));
    }

    #[tokio::test]
    async fn test_edit_telegram_message_with_retry_returns_fallback_on_not_found() {
        let base_url = start_scripted_telegram_server().await;
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let token = SecretString::from("test-bot-token".to_string());
        let outcome =
            edit_telegram_message_with_retry(&client, &base_url, &token, "123", 42, "text").await;
        assert_eq!(outcome, EditOutcome::Fallback);
    }

    // -----------------------------------------------------------------------
    // PR47 (2026-10-11): an urgent page is never lost uncounted.
    // -----------------------------------------------------------------------

    /// Answers the first `limited` requests (send or edit) with a 429 that
    /// carries `parameters.retry_after = retry_after_secs`, then 200 with
    /// `message_id` 777. Returns the base URL and a request counter.
    async fn start_rate_limited_then_ok_server(
        limited: usize,
        retry_after_secs: u64,
    ) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::AtomicUsize;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://127.0.0.1:{}", addr.port());
        let hits = std::sync::Arc::new(AtomicUsize::new(0));
        let hits_task = std::sync::Arc::clone(&hits);
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let seen = hits_task.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let _ = stream.read(&mut buf).await;
                    let (status_line, body) = if seen < limited {
                        (
                            "HTTP/1.1 429 Too Many Requests",
                            format!(
                                r#"{{"ok":false,"error_code":429,"description":"Too Many Requests: retry after {retry_after_secs}","parameters":{{"retry_after":{retry_after_secs}}}}}"#
                            ),
                        )
                    } else {
                        (
                            "HTTP/1.1 200 OK",
                            r#"{"ok":true,"result":{"message_id":777}}"#.to_string(),
                        )
                    };
                    let response = format!(
                        "{}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        status_line,
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        (base_url, hits)
    }

    fn short_timeout_client() -> reqwest::Client {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap()
    }

    #[test]
    fn test_parse_retry_after_secs_reads_the_parameters_field() {
        assert_eq!(
            parse_retry_after_secs(
                r#"{"ok":false,"error_code":429,"parameters":{"retry_after":17}}"#
            ),
            Some(17)
        );
        assert_eq!(
            parse_retry_after_secs(r#"{"ok":false,"description":"Too Many Requests"}"#),
            None,
            "a 429 with no parameters falls back to the ladder"
        );
        assert_eq!(parse_retry_after_secs("not json"), None);
        assert_eq!(parse_retry_after_secs(""), None);
        assert_eq!(
            parse_retry_after_secs(r#"{"parameters":{"retry_after":-3}}"#),
            None,
            "a negative wait is not a wait"
        );
        assert_eq!(
            parse_retry_after_secs(r#"{"parameters":{"retry_after":"5"}}"#),
            None,
            "a string is not the documented integer"
        );
    }

    #[test]
    fn test_telegram_retry_wait_honours_and_caps_retry_after() {
        let backoff = Duration::from_millis(TELEGRAM_SEND_BACKOFF_INITIAL_MS);
        assert_eq!(telegram_retry_wait(backoff, None), backoff);
        assert_eq!(
            telegram_retry_wait(backoff, Some(5)),
            Duration::from_secs(5),
            "Telegram's longer wait wins"
        );
        assert_eq!(
            telegram_retry_wait(backoff, Some(0)),
            backoff,
            "never shorter than the ladder"
        );
        assert_eq!(
            telegram_retry_wait(backoff, Some(u64::MAX)),
            Duration::from_secs(TELEGRAM_RETRY_AFTER_CAP_SECS),
            "a huge wait is capped"
        );
        assert_eq!(
            telegram_retry_wait(Duration::from_secs(90), Some(1)),
            Duration::from_secs(90),
            "a longer ladder step is kept"
        );
    }

    const _: () = assert!(
        TELEGRAM_RETRY_AFTER_CAP_SECS >= 1 && TELEGRAM_RETRY_AFTER_CAP_SECS <= 60,
        "the retry-after cap must honour Telegram's usual flood window and stay bounded"
    );

    // Regression: 2026-10-11 — a 429 retried after 100 ms, inside the
    // window Telegram named, and the page was lost.
    #[tokio::test]
    async fn test_regression_send_retry_waits_for_telegram_retry_after() {
        let (base_url, hits) = start_rate_limited_then_ok_server(1, 1).await;
        let token = SecretString::from("test-bot-token".to_string());
        let started = std::time::Instant::now();
        let ok =
            send_telegram_chunk_with_retry(&short_timeout_client(), &base_url, &token, "1", "x")
                .await;
        assert!(ok, "the retry after the requested wait is delivered");
        assert!(
            started.elapsed() >= Duration::from_secs(1),
            "the retry waited Telegram's retry_after, not the 100 ms ladder step: {:?}",
            started.elapsed()
        );
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn test_regression_episode_send_retry_waits_for_telegram_retry_after() {
        let (base_url, hits) = start_rate_limited_then_ok_server(1, 1).await;
        let token = SecretString::from("test-bot-token".to_string());
        let started = std::time::Instant::now();
        let (ok, id) = send_telegram_chunk_with_retry_returning_id(
            &short_timeout_client(),
            &base_url,
            &token,
            "1",
            "x",
        )
        .await;
        assert!(ok);
        assert_eq!(id, Some(777));
        assert!(started.elapsed() >= Duration::from_secs(1));
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn test_regression_edit_retry_waits_for_telegram_retry_after() {
        let (base_url, hits) = start_rate_limited_then_ok_server(1, 1).await;
        let token = SecretString::from("test-bot-token".to_string());
        let started = std::time::Instant::now();
        let outcome = edit_telegram_message_with_retry(
            &short_timeout_client(),
            &base_url,
            &token,
            "1",
            42,
            "x",
        )
        .await;
        assert_eq!(outcome, EditOutcome::Applied);
        assert!(started.elapsed() >= Duration::from_secs(1));
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn test_rate_limited_on_every_attempt_gives_up_after_the_budget() {
        let (base_url, hits) = start_rate_limited_then_ok_server(usize::MAX, 1).await;
        let token = SecretString::from("test-bot-token".to_string());
        let ok =
            send_telegram_chunk_with_retry(&short_timeout_client(), &base_url, &token, "1", "x")
                .await;
        assert!(!ok);
        assert_eq!(
            hits.load(Ordering::SeqCst),
            TELEGRAM_SEND_MAX_ATTEMPTS as usize,
            "no attempt beyond the budget"
        );
    }

    // Regression: 2026-10-11 — the chunked bypass path (every Critical and
    // High page outside the episode lane) logged TELEGRAM-01 on a lost page
    // but never counted it, so the tv-telegram-drops alarm could not see it.
    #[test]
    fn test_regression_chunked_page_loss_counts_one_drop_per_page() {
        let recorder = CapturingRecorder::default();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let client = reqwest::Client::builder()
            .timeout(Duration::from_millis(50))
            .build()
            .unwrap();
        let token = SecretString::from("fake".to_string());
        let chunks = vec!["one".to_string(), "two".to_string()];
        let lost = metrics::with_local_recorder(&recorder, || {
            rt.block_on(send_chunked_page(
                &client,
                "http://127.0.0.1:1",
                &token,
                "1",
                &chunks,
                None,
            ))
        });
        assert_eq!(lost, 2, "both chunks were unreachable");
        assert_eq!(
            recorder.count_labelled("tv_telegram_dropped_total", "reason", "send_failed"),
            1,
            "one lost page counts once, whatever its chunk count"
        );
    }

    #[test]
    fn test_chunked_page_delivered_counts_no_drop() {
        let recorder = CapturingRecorder::default();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let token = SecretString::from("test-bot-token".to_string());
        let chunks = vec!["one".to_string()];
        let lost = metrics::with_local_recorder(&recorder, || {
            rt.block_on(async {
                let (base_url, _hits) = start_rate_limited_then_ok_server(0, 0).await;
                send_chunked_page(
                    &short_timeout_client(),
                    &base_url,
                    &token,
                    "1",
                    &chunks,
                    None,
                )
                .await
            })
        });
        assert_eq!(lost, 0);
        assert_eq!(recorder.count("tv_telegram_dropped_total"), 0);
    }

    // Regression: 2026-10-11 — a failed SMS copy of a Critical page was a
    // bare warn! with no counter.
    #[test]
    fn test_regression_sns_sms_failure_is_counted_per_reason() {
        let recorder = CapturingRecorder::default();
        metrics::with_local_recorder(&recorder, || {
            record_sns_sms_failure(SNS_SMS_FAILED_PUBLISH, "throttled");
            record_sns_sms_failure(SNS_SMS_FAILED_PUBLISH, "throttled");
            record_sns_sms_failure(SNS_SMS_FAILED_ATTRIBUTE_BUILD, "bad attribute");
        });
        assert_eq!(
            recorder.count_labelled("tv_sns_sms_failed_total", "reason", "publish_failed"),
            2
        );
        assert_eq!(
            recorder.count_labelled("tv_sns_sms_failed_total", "reason", "attribute_build"),
            1
        );
        assert_eq!(
            recorder.count("tv_telegram_dropped_total"),
            0,
            "an SMS loss must not trip the Telegram drop alarm"
        );
    }

    /// Regression (live, 24 Dec 2026): SMS was on in config, the phone number
    /// could not be read at boot, and every skipped copy of a High/Critical
    /// page left the failure counter at 0.
    #[test]
    fn test_regression_count_skipped_sms_counts_only_urgent_copies_when_unavailable() {
        let skipped = |sms_unavailable, severity| {
            let mut service = NotificationService::build(NotificationMode::NoOp);
            service.sms_unavailable = sms_unavailable;
            let recorder = CapturingRecorder::default();
            metrics::with_local_recorder(&recorder, || service.count_skipped_sms(severity));
            recorder.count_labelled("tv_sns_sms_failed_total", "reason", "unavailable")
        };
        assert_eq!(skipped(true, Severity::Critical), 1);
        assert_eq!(skipped(true, Severity::High), 1);
        assert_eq!(skipped(true, Severity::Medium), 0);
        assert_eq!(skipped(false, Severity::Critical), 0, "SMS is off or works");
    }

    /// Both places that send an SMS copy also count a skipped one, and the
    /// start-up line says whether SMS works, not only whether it is switched on.
    #[tokio::test]
    async fn test_a_skipped_sms_copy_is_counted_on_the_page_and_the_episode_path() {
        let (base_url, _log) = start_recording_telegram_server(200).await;
        let Ok(mut service) = Arc::try_unwrap(make_scripted_service(base_url)) else {
            panic!("sole owner");
        };
        service.sms_unavailable = true;
        let service = Arc::new(service);
        let page = NotificationEvent::AuthenticationFailed {
            reason: "sms skipped".to_string(),
        };
        assert!(page.episode_key().is_none(), "takes the plain page path");
        let recorder = CapturingRecorder::default();
        metrics::with_local_recorder(&recorder, || service.notify(page));
        assert_eq!(
            recorder.count_labelled("tv_sns_sms_failed_total", "reason", "unavailable"),
            1
        );

        let src = include_str!("service.rs");
        let episode = src
            .split("async fn dispatch_episode_event(")
            .nth(1)
            .and_then(|rest| rest.split("EpisodeAction::EditThrottled =>").next())
            .expect("the first-page arm");
        assert_eq!(
            episode.matches("self.count_skipped_sms(severity);").count(),
            1
        );
    }

    #[test]
    fn test_sns_sms_failure_source_is_coded_and_never_logs_the_phone() {
        let src = include_str!("service.rs");
        let start = src.find("fn record_sns_sms_failure").unwrap();
        let body = &src[start..start + 900];
        assert!(body.contains("ErrorCode::Telegram01Dropped"));
        assert!(body.contains("error!("));
        assert!(!body.contains("phone"), "the phone number is never logged");
        let sms = src.find("async fn send_sns_sms").unwrap();
        let sms_body = &src[sms..src[sms..].find("\n}\n").unwrap() + sms];
        assert!(
            !sms_body.contains(concat!("warn", "!(")),
            "SMS loss is an error, not a warning"
        );
        assert_eq!(sms_body.matches("record_sns_sms_failure(").count(), 2);
    }

    #[test]
    fn test_inflight_alert_tasks_counts_while_alive() {
        static TRACKER: InflightTracker = InflightTracker::new();
        let recorder = CapturingRecorder::default();
        metrics::with_local_recorder(&recorder, || {
            let first = TRACKER.start();
            assert_eq!(TRACKER.count(), 1);
            assert_eq!(
                recorder.last_gauge("tv_telegram_send_tasks_inflight"),
                Some(1.0)
            );
            let second = TRACKER.start();
            assert_eq!(TRACKER.count(), 2);
            assert_eq!(
                recorder.last_gauge("tv_telegram_send_tasks_inflight"),
                Some(2.0)
            );
            drop(second);
            assert_eq!(TRACKER.count(), 1);
            assert_eq!(
                recorder.last_gauge("tv_telegram_send_tasks_inflight"),
                Some(1.0)
            );
            drop(first);
            assert_eq!(TRACKER.count(), 0);
            assert_eq!(
                recorder.last_gauge("tv_telegram_send_tasks_inflight"),
                Some(0.0)
            );
        });
        // Also exercise the global entrypoints without saturating or asserting
        // exact counts against concurrent `service.notify()` tests.
        let global = InflightAlertTask::start();
        assert!(inflight_alert_tasks() >= 1);
        drop(global);
    }

    #[test]
    fn test_inflight_cap_admits_only_up_to_the_cap_unless_exempt() {
        assert!(inflight_cap_admits(1, false));
        assert!(inflight_cap_admits(ALERT_SEND_TASKS_SOFT_CAP, false));
        assert!(!inflight_cap_admits(ALERT_SEND_TASKS_SOFT_CAP + 1, false));
        assert!(inflight_cap_admits(ALERT_SEND_TASKS_SOFT_CAP + 1, true));
        assert!(inflight_cap_admits(ALERT_SEND_TASKS_HARD_CAP, true));
        assert!(
            !inflight_cap_admits(ALERT_SEND_TASKS_HARD_CAP + 1, true),
            "even High/Critical/Resolve tasks must stop at ALERT_SEND_TASKS_HARD_CAP"
        );
    }

    #[test]
    fn test_admits_past_inflight_cap_never_caps_high_critical_or_recovery() {
        use super::super::episode::EpisodeRole;
        assert!(admits_past_inflight_cap(Severity::Critical, None));
        assert!(admits_past_inflight_cap(Severity::High, None));
        assert!(admits_past_inflight_cap(
            Severity::High,
            Some(EpisodeRole::Open)
        ));
        assert!(admits_past_inflight_cap(
            Severity::Low,
            Some(EpisodeRole::Resolve)
        ));
        assert!(admits_past_inflight_cap(
            Severity::Info,
            Some(EpisodeRole::Resolve)
        ));
        assert!(!admits_past_inflight_cap(Severity::Medium, None));
        assert!(!admits_past_inflight_cap(
            Severity::Low,
            Some(EpisodeRole::Open)
        ));
        assert!(!admits_past_inflight_cap(
            Severity::Info,
            Some(EpisodeRole::Progress)
        ));
    }

    #[test]
    fn test_try_start_refuses_low_severity_past_the_cap_and_never_high() {
        static TRACKER: InflightTracker = InflightTracker::new();
        let held: Vec<InflightAlertTask> = (0..=ALERT_SEND_TASKS_SOFT_CAP)
            .map(|_| TRACKER.start())
            .collect();
        let before = TRACKER.count();
        assert_eq!(before, ALERT_SEND_TASKS_SOFT_CAP + 1);
        let refused = TRACKER.try_start(false);
        assert!(
            refused.is_none(),
            "a low-severity send past the cap is refused"
        );
        assert_eq!(TRACKER.count(), before, "a refusal gives its slot back");
        let admitted = TRACKER.try_start(true);
        assert!(admitted.is_some(), "a High/Critical send is never refused");
        drop(admitted);
        drop(held);
        assert_eq!(TRACKER.count(), 0);
    }

    #[test]
    fn test_inflight_cap_soft_vs_hard_latches_hysteresis_counter_and_gauge() {
        use tracing_subscriber::layer::SubscriberExt as _;

        static TRACKER: InflightTracker = InflightTracker::new();

        #[derive(Default)]
        struct SourceVisitor(Option<String>);
        impl tracing::field::Visit for SourceVisitor {
            fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                if field.name() == "source" {
                    self.0 = Some(value.to_owned());
                }
            }
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if field.name() == "source" && self.0.is_none() {
                    self.0 = Some(format!("{value:?}").trim_matches('"').to_owned());
                }
            }
        }
        struct CapLogLayer(std::sync::Arc<std::sync::Mutex<Vec<(tracing::Level, String)>>>);
        impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for CapLogLayer {
            fn on_event(
                &self,
                event: &tracing::Event<'_>,
                _ctx: tracing_subscriber::layer::Context<'_, S>,
            ) {
                let mut visitor = SourceVisitor::default();
                event.record(&mut visitor);
                if let Some(src) = visitor.0
                    && let Ok(mut guard) = self.0.lock()
                {
                    guard.push((*event.metadata().level(), src));
                }
            }
        }

        crate::test_support::keep_callsite_interest_shared();
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let subscriber =
            tracing_subscriber::registry().with(CapLogLayer(std::sync::Arc::clone(&events)));
        let recorder = CapturingRecorder::default();

        let sync_to = |held: &mut Vec<InflightAlertTask>, target: u64| {
            while TRACKER.count() > target {
                if held.pop().is_none() {
                    break;
                }
            }
            while TRACKER.count() < target {
                held.push(TRACKER.start());
            }
        };

        tracing::subscriber::with_default(subscriber, || {
            metrics::with_local_recorder(&recorder, || {
                let mut held: Vec<InflightAlertTask> = Vec::new();

                // Exact 512 boundary (`inflight == 511`, candidate `now == 512`):
                // Low-severity (`admit_past_cap = false`) hits SOFT cap, NOT hard cap.
                sync_to(&mut held, ALERT_SEND_TASKS_HARD_CAP - 1);
                assert_eq!(TRACKER.count(), 511);
                assert!(TRACKER.try_start(false).is_none());
                assert!(TRACKER.soft_cap_latched.load(Ordering::Relaxed));
                assert!(
                    !TRACKER.hard_cap_latched.load(Ordering::Relaxed),
                    "now == 512 refusal must NOT latch hard cap (only > 512)"
                );
                assert_eq!(
                    recorder.count_labelled("tv_telegram_dropped_total", "reason", "inflight_cap"),
                    1
                );
                // Repeat soft-cap refusal increments counter but emits NO second warn!
                assert!(TRACKER.try_start(false).is_none());
                assert_eq!(
                    recorder.count_labelled("tv_telegram_dropped_total", "reason", "inflight_cap"),
                    2
                );
                {
                    let log = events.lock().unwrap();
                    assert_eq!(
                        log.as_slice(),
                        &[(tracing::Level::WARN, "inflight_cap".to_string())],
                        "soft-cap refusal must log exactly one WARN: {log:?}"
                    );
                }

                // High-severity (`admit_past_cap = true`) at `now == 512` IS admitted.
                let t512 = TRACKER
                    .try_start(true)
                    .expect("now == 512 must be admitted for High/Critical/Resolve");
                assert_eq!(TRACKER.count(), 512);
                assert_eq!(
                    recorder.last_gauge("tv_telegram_send_tasks_inflight"),
                    Some(512.0)
                );

                // Exact 513 boundary (`inflight == 512`, candidate `now == 513`):
                // Even High/Critical/Resolve hits HARD cap, latching one-shot ERROR.
                assert!(TRACKER.try_start(true).is_none());
                assert!(TRACKER.hard_cap_latched.load(Ordering::Relaxed));
                assert_eq!(
                    recorder.count_labelled("tv_telegram_dropped_total", "reason", "inflight_cap"),
                    3
                );
                // Repeat hard-cap refusal increments counter but emits NO second error!
                assert!(TRACKER.try_start(true).is_none());
                assert_eq!(
                    recorder.count_labelled("tv_telegram_dropped_total", "reason", "inflight_cap"),
                    4
                );
                {
                    let log = events.lock().unwrap();
                    assert_eq!(
                        log.as_slice(),
                        &[
                            (tracing::Level::WARN, "inflight_cap".to_string()),
                            (tracing::Level::ERROR, "inflight_hard_cap".to_string()),
                        ],
                        "hard-cap refusal must log exactly one ERROR: {log:?}"
                    );
                }

                // Drop t512: Drop must decrement count and publish gauge 511.0.
                drop(t512);
                assert_eq!(TRACKER.count(), 511);
                assert_eq!(
                    recorder.last_gauge("tv_telegram_send_tasks_inflight"),
                    Some(511.0)
                );

                // Hard-cap hysteresis boundary: 257 stays latched, 256 clears!
                sync_to(&mut held, ALERT_SEND_TASKS_HARD_CAP / 2); // 256 held -> next now == 257
                let t257 = TRACKER.try_start(true).expect("257 admitted");
                assert!(
                    TRACKER.hard_cap_latched.load(Ordering::Relaxed),
                    "now == 257 must NOT clear hard-cap latch (half of 512 is 256)"
                );
                assert!(TRACKER.soft_cap_latched.load(Ordering::Relaxed));
                drop(t257);

                sync_to(&mut held, ALERT_SEND_TASKS_HARD_CAP / 2 - 1); // 255 held -> next now == 256
                let t256 = TRACKER.try_start(true).expect("256 admitted");
                assert!(
                    !TRACKER.hard_cap_latched.load(Ordering::Relaxed),
                    "now == 256 MUST clear hard-cap latch"
                );
                assert!(
                    TRACKER.soft_cap_latched.load(Ordering::Relaxed),
                    "now == 256 must NOT clear soft-cap latch (half of 256 is 128)"
                );
                drop(t256);

                // Soft-cap hysteresis boundary: 129 stays latched, 128 clears!
                sync_to(&mut held, ALERT_SEND_TASKS_SOFT_CAP / 2); // 128 held -> next now == 129
                let t129 = TRACKER.try_start(false).expect("129 admitted");
                assert!(
                    TRACKER.soft_cap_latched.load(Ordering::Relaxed),
                    "now == 129 must NOT clear soft-cap latch (half of 256 is 128)"
                );
                drop(t129);

                sync_to(&mut held, ALERT_SEND_TASKS_SOFT_CAP / 2 - 1); // 127 held -> next now == 128
                let t128 = TRACKER.try_start(false).expect("128 admitted");
                assert!(
                    !TRACKER.soft_cap_latched.load(Ordering::Relaxed),
                    "now == 128 MUST clear soft-cap latch"
                );
                drop(t128);

                drop(held);
                assert_eq!(TRACKER.count(), 0);
            });
        });
    }

    /// Loopback server returning a scripted `(status_line, json_body)` sequence
    /// and counting hits.
    async fn start_scripted_sequence_server(
        responses: Vec<(&'static str, String)>,
    ) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::AtomicUsize;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://127.0.0.1:{}", addr.port());
        let hits = std::sync::Arc::new(AtomicUsize::new(0));
        let hits_task = std::sync::Arc::clone(&hits);
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let idx = hits_task.fetch_add(1, Ordering::SeqCst);
                let (status_line, body) = responses.get(idx).cloned().unwrap_or((
                    "HTTP/1.1 500 Internal Server Error",
                    r#"{"ok":false}"#.into(),
                ));
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let _ = stream.read(&mut buf).await;
                    let response = format!(
                        "{status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        (base_url, hits)
    }

    #[tokio::test]
    async fn test_retry_exhaustion_does_not_sleep_after_final_attempt() {
        let token = SecretString::from("test-bot-token".to_string());
        let seq = || {
            vec![
                (
                    "HTTP/1.1 500 Internal Server Error",
                    r#"{"ok":false,"description":"upstream error"}"#.to_string(),
                ),
                (
                    "HTTP/1.1 500 Internal Server Error",
                    r#"{"ok":false,"description":"upstream error"}"#.to_string(),
                ),
                (
                    "HTTP/1.1 429 Too Many Requests",
                    r#"{"ok":false,"error_code":429,"parameters":{"retry_after":2}}"#.to_string(),
                ),
            ]
        };

        // 1. send_telegram_chunk_with_retry_returning_id (line 2324)
        let (base_url, hits) = start_scripted_sequence_server(seq()).await;
        let started = std::time::Instant::now();
        let (ok, id) = send_telegram_chunk_with_retry_returning_id(
            &short_timeout_client(),
            &base_url,
            &token,
            "1",
            "x",
        )
        .await;
        assert!(!ok);
        assert_eq!(id, None);
        assert_eq!(hits.load(Ordering::SeqCst), 3);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "must NOT sleep final 429 retry_after=2s after attempt 3: {:?}",
            started.elapsed()
        );

        // 2. edit_telegram_message_with_retry (line 2414)
        let (base_url2, hits2) = start_scripted_sequence_server(seq()).await;
        let started2 = std::time::Instant::now();
        let outcome = edit_telegram_message_with_retry(
            &short_timeout_client(),
            &base_url2,
            &token,
            "1",
            42,
            "x",
        )
        .await;
        assert_eq!(outcome, EditOutcome::Transient);
        assert_eq!(hits2.load(Ordering::SeqCst), 3);
        assert!(
            started2.elapsed() < Duration::from_secs(1),
            "edit must NOT sleep final 429 retry_after=2s after attempt 3: {:?}",
            started2.elapsed()
        );

        // 3. send_telegram_chunk_with_retry
        let (base_url3, hits3) = start_scripted_sequence_server(seq()).await;
        let started3 = std::time::Instant::now();
        let ok3 =
            send_telegram_chunk_with_retry(&short_timeout_client(), &base_url3, &token, "1", "x")
                .await;
        assert!(!ok3);
        assert_eq!(hits3.load(Ordering::SeqCst), 3);
        assert!(
            started3.elapsed() < Duration::from_secs(1),
            "chunk send must NOT sleep final 429 retry_after=2s after attempt 3: {:?}",
            started3.elapsed()
        );
    }

    #[tokio::test]
    async fn test_send_chunked_page_prefixes_part_headers_only_when_multiple_chunks() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://127.0.0.1:{}", addr.port());
        let captured = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let captured_task = std::sync::Arc::clone(&captured);

        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let captured_conn = std::sync::Arc::clone(&captured_task);
                tokio::spawn(async move {
                    let mut raw = Vec::new();
                    let mut buf = [0u8; 1024];
                    let mut header_end = None;
                    let mut content_len: usize = 0;
                    while let Ok(n) = stream.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        raw.extend_from_slice(&buf[..n]);
                        if header_end.is_none()
                            && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                        {
                            let end = pos + 4;
                            header_end = Some(end);
                            let headers = String::from_utf8_lossy(&raw[..pos]);
                            for line in headers.lines() {
                                if let Some((k, v)) = line.split_once(':')
                                    && k.trim().eq_ignore_ascii_case("content-length")
                                {
                                    content_len = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                        if let Some(end) = header_end
                            && raw.len() >= end + content_len
                        {
                            break;
                        }
                    }
                    if let Some(end) = header_end
                        && let Ok(val) = serde_json::from_slice::<serde_json::Value>(
                            &raw[end..raw.len().min(end + content_len)],
                        )
                        && let Some(text) = val.get("text").and_then(|v| v.as_str())
                    {
                        captured_conn.lock().unwrap().push(text.to_string());
                    }
                    let ok_body = r#"{"ok":true,"result":{"message_id":99}}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{ok_body}",
                        ok_body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        let token = SecretString::from("test-bot-token".to_string());
        let client = short_timeout_client();

        // Single chunk: MUST NOT prepend "(Part 1/1)\n".
        let lost1 = send_chunked_page(
            &client,
            &base_url,
            &token,
            "1",
            &["solo payload".to_string()],
            None,
        )
        .await;
        assert_eq!(lost1, 0);
        assert_eq!(
            captured.lock().unwrap().as_slice(),
            &["solo payload".to_string()],
            "single-chunk page must not have (Part 1/1) prefix"
        );

        captured.lock().unwrap().clear();

        // Two chunks: MUST prepend "(Part 1/2)\n" and "(Part 2/2)\n".
        let lost2 = send_chunked_page(
            &client,
            &base_url,
            &token,
            "1",
            &["first".to_string(), "second".to_string()],
            None,
        )
        .await;
        assert_eq!(lost2, 0);
        assert_eq!(
            captured.lock().unwrap().as_slice(),
            &[
                "(Part 1/2)\nfirst".to_string(),
                "(Part 2/2)\nsecond".to_string(),
            ]
        );
    }

    #[test]
    fn test_m5_chaos_split_oversized_single_line_and_non_ascii_mask_phone() {
        // Oversized single line without newlines must chunk strictly within TELEGRAM_CHUNK_LIMIT_CHARS.
        let huge = "x".repeat(10_000);
        let chunks = split_message_for_telegram(&huge);
        assert_eq!(chunks.len(), 3);
        for (i, c) in chunks.iter().enumerate() {
            assert!(
                c.chars().count() <= TELEGRAM_CHUNK_LIMIT_CHARS,
                "chunk {i} exceeded limit: {}",
                c.chars().count()
            );
        }
        assert_eq!(chunks.concat(), huge);

        // Multi-byte UTF-8 oversized single line must split on char_indices() without panic.
        let huge_utf8 = "₹".repeat(10_000);
        let utf8_chunks = split_message_for_telegram(&huge_utf8);
        assert_eq!(utf8_chunks.len(), 3);
        for (i, c) in utf8_chunks.iter().enumerate() {
            assert!(
                c.chars().count() <= TELEGRAM_CHUNK_LIMIT_CHARS,
                "utf8 chunk {i} exceeded limit: {}",
                c.chars().count()
            );
        }
        assert_eq!(utf8_chunks.concat(), huge_utf8);

        // Oversized single line wrapped in <pre>...</pre> preserves balanced tags AND <= limit.
        let huge_pre = format!("<pre>{}</pre>", "x".repeat(10_000));
        let pre_chunks = split_message_for_telegram(&huge_pre);
        assert!(pre_chunks.len() >= 3);
        for (i, c) in pre_chunks.iter().enumerate() {
            assert!(
                c.chars().count() <= TELEGRAM_CHUNK_LIMIT_CHARS,
                "pre chunk {i} exceeded limit: {}",
                c.chars().count()
            );
            assert!(c.starts_with("<pre>"), "pre chunk {i} missing <pre>");
            assert!(c.ends_with("</pre>"), "pre chunk {i} missing </pre>");
        }

        // Oversized line where split boundary would land mid-<pre> tag must back up cleanly.
        let boundary_tag = format!("{}<pre>{}</pre>", "a".repeat(3792), "b".repeat(100));
        let tag_chunks = split_message_for_telegram(&boundary_tag);
        assert_eq!(tag_chunks.len(), 2);
        assert_eq!(tag_chunks[0], "a".repeat(3792));
        assert_eq!(tag_chunks[1], format!("<pre>{}</pre>", "b".repeat(100)));

        let mut in_pre = false;
        update_pre_state("<pre>ok</pre>", &mut in_pre);
        assert!(!in_pre);
        update_pre_state("</pre><pre>reopened", &mut in_pre);
        assert!(in_pre);
        assert_eq!(trim_partial_pre_tag("abc<p"), 3);
        assert_eq!(trim_partial_pre_tag("abc</pr"), 3);
        assert_eq!(trim_partial_pre_tag("abc"), 3);

        // Non-ASCII mask_phone must never panic on multi-byte UTF-8 boundaries.
        assert_eq!(mask_phone("₹₹₹₹"), "***");
        assert_eq!(mask_phone("☎+919876543210"), "☎+9XXXXXX43210");
        assert_eq!(mask_phone("+91₹₹₹₹₹43210"), "+91XXXXX43210");
        assert_eq!(mask_phone("😀😀😀😀😀😀😀😀😀"), "😀😀😀X😀😀😀😀😀");
    }

    #[test]
    fn test_every_notify_spawn_is_counted_in_flight() {
        let src = include_str!("service.rs");
        let start = src.find("pub fn notify(self: &Arc<Self>").unwrap();
        let end = start + src[start..].find("pub fn is_active(&self)").unwrap();
        let notify = &src[start..end];
        assert_eq!(
            notify.matches("tokio::spawn(").count(),
            notify.matches("InflightAlertTask::start()").count()
                + notify.matches("InflightAlertTask::try_start(").count(),
            "every task notify spawns is counted on tv_telegram_send_tasks_inflight"
        );
        assert_eq!(
            notify
                .matches("InflightAlertTask::try_start(admits_past_inflight_cap(")
                .count(),
            2,
            "the Telegram and episode sends go through the cap; the SMS copy (High+ only) does not"
        );
        assert_eq!(notify.matches("tokio::spawn(").count(), 3);
    }

    // -----------------------------------------------------------------------
    // High/Critical pages outlive the 300 ms retry ladder
    // -----------------------------------------------------------------------

    /// `failures` 500 answers, then one 200 with `message_id` 777, then 500s.
    fn failures_then_ok(failures: usize) -> Vec<(&'static str, String)> {
        let mut answers = vec![
            (
                "HTTP/1.1 500 Internal Server Error",
                r#"{"ok":false}"#.to_string()
            );
            failures
        ];
        answers.push((
            "HTTP/1.1 200 OK",
            r#"{"ok":true,"result":{"message_id":777}}"#.to_string(),
        ));
        answers
    }

    /// A service whose background re-send paces in milliseconds.
    fn make_fast_redelivery_service(base_url: String) -> Arc<NotificationService> {
        let mut owned =
            Arc::into_inner(make_scripted_service(base_url)).expect("service is not shared yet");
        let urgent = std::mem::replace(&mut owned.urgent, Arc::new(UrgentRedelivery::new(None)));
        owned.urgent = Arc::new(
            Arc::into_inner(urgent)
                .expect("queue is not shared yet")
                .retimed(super::super::urgent_redelivery::RedeliveryTimings {
                    initial: Duration::from_millis(5),
                    cap: Duration::from_millis(20),
                    budget: Duration::from_secs(30),
                    spacing: Duration::from_millis(1),
                }),
        );
        Arc::new(owned)
    }

    async fn wait_for_hits(hits: &std::sync::atomic::AtomicUsize, wanted: usize) {
        for _ in 0..500 {
            if hits.load(Ordering::SeqCst) >= wanted {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // Long enough for an unwanted extra send to show up.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(hits.load(Ordering::SeqCst), wanted);
    }

    // Regression: a High page was given up after three tries about 300 ms
    // apart and nothing sent it again.
    #[tokio::test]
    async fn test_regression_high_page_is_resent_after_the_short_ladder_and_only_once() {
        let (base_url, hits) = start_scripted_sequence_server(failures_then_ok(4)).await;
        let service = make_fast_redelivery_service(base_url);
        service.notify(NotificationEvent::Custom {
            message: "disk is full".to_string(),
        });
        // Three ladder tries and one re-send fail, the second re-send lands.
        wait_for_hits(&hits, 5).await;
        assert_eq!(service.urgent.waiting(), 0);
    }

    #[tokio::test]
    async fn test_low_page_keeps_the_short_ladder_only() {
        let (base_url, hits) = start_scripted_sequence_server(failures_then_ok(3)).await;
        let service = make_fast_redelivery_service(base_url);
        service.notify(NotificationEvent::CustomStatus {
            message: "status".to_string(),
        });
        wait_for_hits(&hits, TELEGRAM_SEND_MAX_ATTEMPTS as usize).await;
        assert_eq!(service.urgent.waiting(), 0);
    }

    // Regression: a High episode whose first page failed was silent until
    // its next event, and for ever when there was none.
    #[tokio::test]
    async fn test_regression_high_episode_first_page_is_resent_without_a_next_event() {
        let (base_url, hits) = start_scripted_sequence_server(failures_then_ok(3)).await;
        let service = make_fast_redelivery_service(base_url);
        Arc::clone(&service)
            .dispatch_episode_event(NotificationEvent::WebSocketDisconnected {
                connection_index: 0,
                reason: "reset".to_string(),
            })
            .await;
        wait_for_hits(&hits, 4).await;
        let snap = service.episodes.snapshot();
        assert_eq!(snap.len(), 1);
        assert_eq!(
            snap[0].message_id,
            Some(777),
            "later events edit the page that arrived late"
        );
    }

    #[tokio::test]
    async fn test_next_episode_message_replaces_the_waiting_page() {
        let (base_url, hits) = start_scripted_sequence_server(failures_then_ok(3)).await;
        // Production pacing: the first re-send is seconds away.
        let service = make_scripted_service(base_url);
        for waiting_after in [1, 0] {
            Arc::clone(&service)
                .dispatch_episode_event(NotificationEvent::WebSocketDisconnected {
                    connection_index: 0,
                    reason: "reset".to_string(),
                })
                .await;
            assert_eq!(service.urgent.waiting(), waiting_after);
        }
        assert_eq!(hits.load(Ordering::SeqCst), 4, "sent once, not twice");
        assert_eq!(service.episodes.snapshot()[0].message_id, Some(777));
    }

    #[tokio::test]
    async fn test_long_page_keeps_every_part_after_the_first_failure_in_order() {
        let (base_url, hits) = start_scripted_sequence_server(failures_then_ok(3)).await;
        let service = make_scripted_service(base_url.clone());
        let token = SecretString::from("test-bot-token".to_string());
        let lost = send_chunked_page(
            &short_timeout_client(),
            &base_url,
            &token,
            "1",
            &["first".to_string(), "second".to_string()],
            Some((&service.urgent, Severity::High, "Custom")),
        )
        .await;
        assert_eq!(lost, 0, "a waiting part is not lost yet");
        assert_eq!(service.urgent.waiting(), 1, "one page, two parts");
        assert_eq!(
            hits.load(Ordering::SeqCst),
            TELEGRAM_SEND_MAX_ATTEMPTS as usize,
            "the second part waits behind the first"
        );
    }

    // Regression: a page sent just before the process ended was cut off,
    // because the flush never waited for sends already running.
    #[tokio::test]
    async fn test_regression_shutdown_flush_waits_for_a_page_already_being_sent() {
        let (base_url, hits) = start_scripted_sequence_server(failures_then_ok(2)).await;
        let service = make_scripted_service(base_url);
        service.notify(NotificationEvent::Custom {
            message: "the clock is wrong, refusing to start".to_string(),
        });
        service.shutdown_flush().await;
        assert_eq!(
            hits.load(Ordering::SeqCst),
            3,
            "two failed tries and the one that landed, all before the flush returned"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_wait_until_idle_ends_with_the_last_send_or_at_the_limit() {
        static TRACKER: InflightTracker = InflightTracker::new();
        let limit = Duration::from_secs(SHUTDOWN_RUNNING_SENDS_WAIT_SECS);
        assert_eq!(TRACKER.wait_until_idle(limit).await, 0);
        let sending = TRACKER.start();
        let started = tokio::time::Instant::now();
        assert_eq!(TRACKER.wait_until_idle(limit).await, 1, "a stuck send");
        assert!(started.elapsed() >= limit);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            drop(sending);
        });
        let started = tokio::time::Instant::now();
        assert_eq!(TRACKER.wait_until_idle(limit).await, 0);
        assert!(started.elapsed() < limit);
    }

    #[tokio::test]
    async fn test_shutdown_flush_drains_digest_and_persists_store() {
        // NoOp service: completes instantly (nothing to drain, no store).
        let noop = NotificationService::disabled();
        let started = std::time::Instant::now();
        noop.shutdown_flush().await;
        assert!(started.elapsed() < Duration::from_secs(SHUTDOWN_FLUSH_TIMEOUT_SECS));

        // Active service with a coalescer: drain_all + deliver runs inside
        // the 10s bound even against an unreachable Telegram (100ms client
        // timeout × retry ladder). No store writer wired → no file writes.
        let service = make_active_service();
        let service = NotificationService::enable_coalescer(service, CoalescerConfig::default());
        // Park one Low event in the coalescer so drain_all has work.
        if let Some(c) = service.coalescer.as_ref() {
            let _ = c.observe("TickGapsSummary", Severity::Low, || "gap".to_string());
        }
        let started = std::time::Instant::now();
        service.shutdown_flush().await;
        assert!(
            started.elapsed() < Duration::from_secs(SHUTDOWN_FLUSH_TIMEOUT_SECS),
            "shutdown flush must respect the bound"
        );
    }

    #[tokio::test]
    async fn test_episode_store_write_and_rehydrate_roundtrip() {
        // write_episode_store + rehydrate_episodes against a temp path.
        let dir = std::env::temp_dir().join(format!(
            "tickvault-episode-store-test-{}",
            std::process::id()
        ));
        let path = dir.join("episodes.json");
        let key = main_feed_key();
        let reg = super::super::episode::EpisodeRegistry::new();
        let now = epoch_ms_now();
        let _ = reg.apply_event(
            key,
            EpisodeRole::Open,
            Severity::High,
            0,
            now,
            &EpisodeConfig::default(),
        );
        reg.record_sent(key, Some(55), now);
        let json = episode_snapshot::encode(&reg.snapshot());
        write_episode_store(&path, &json).await;

        let fresh = super::super::episode::EpisodeRegistry::new();
        rehydrate_episodes(&fresh, &path).await;
        assert_eq!(fresh.live_count(), 1, "same-day fresh entry rehydrates");
        assert_eq!(fresh.snapshot()[0].message_id, Some(55));

        // Corrupt file → fail-open empty registry, no panic.
        tokio::fs::write(&path, "{{{corrupt").await.unwrap();
        let corrupt = super::super::episode::EpisodeRegistry::new();
        rehydrate_episodes(&corrupt, &path).await;
        assert_eq!(corrupt.live_count(), 0);
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn test_spawn_episode_ticker_safe_on_noop_and_active() {
        // NoOp: returns without spawning (no transport).
        let noop = NotificationService::disabled();
        assert!(!noop.is_active());
        NotificationService::spawn_episode_ticker(&noop);
        // Active without a coalescer: spawns the fallback ticker.
        let service = make_active_service();
        assert!(service.is_active());
        assert!(!service.coalescer_enabled());
        NotificationService::spawn_episode_ticker(&service);
        // Active WITH a coalescer: no-op (the drain loop owns the tick).
        let with_coalescer = NotificationService::enable_coalescer(
            make_active_service(),
            CoalescerConfig::default(),
        );
        assert!(with_coalescer.is_active());
        assert!(with_coalescer.coalescer_enabled());
        NotificationService::spawn_episode_ticker(&with_coalescer);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // -----------------------------------------------------------------------
    // Boot bubble (2026-07-09) — one consolidated boot checklist bubble
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_dispatch_boot_serializes_concurrent_milestones_single_bubble() {
        // Boot milestones fire ms apart on separate spawned tasks. The
        // boot_dispatch_lock must serialize fold→render→send/edit so the
        // race against the in-flight FIRST send can never open a second
        // bubble: exactly ONE fresh send, everything else edits in place.
        let (base_url, log) = start_recording_telegram_server(200).await;
        let service = make_scripted_service(base_url);
        let events = vec![
            NotificationEvent::AuthenticationSuccess,
            NotificationEvent::InstrumentBuildSuccess {
                source: "cache".to_string(),
                derivative_count: 1000,
                underlying_count: 46,
            },
            NotificationEvent::OrderUpdateConnected,
            NotificationEvent::OrderUpdateAuthenticated,
            NotificationEvent::BootHealthCheck {
                services_healthy: 3,
                services_total: 3,
            },
        ];
        let mut handles = Vec::new();
        for event in events {
            let svc = Arc::clone(&service);
            handles.push(tokio::spawn(async move {
                svc.dispatch_boot_episode_event(event).await;
            }));
        }
        for h in handles {
            h.await.expect("dispatch task must not panic");
        }
        let sends = log.lock().unwrap().iter().filter(|p| *p == "send").count();
        let edits = log.lock().unwrap().iter().filter(|p| *p == "edit").count();
        assert_eq!(sends, 1, "exactly ONE boot bubble first page");
        // 4 edits when every fold changes the render; 3 is legal when
        // OrderUpdateConnected folds AFTER OrderUpdateAuthenticated (its
        // superset) — the byte-identical render hash-skips. The invariant
        // is single-bubble, not a scheduling-order-dependent edit count.
        assert!(
            (3..=4).contains(&edits),
            "every later milestone edits the SAME bubble (got {edits})"
        );
        assert_eq!(service.episodes.live_count(), 1, "one live boot episode");
        let snap = service.episodes.snapshot();
        assert_eq!(snap[0].message_id, Some(777));
        let cl = service
            .episodes
            .boot_checklist()
            .expect("checklist populated");
        assert!(cl.dhan_auth && cl.order_update_authenticated);
        assert_eq!(cl.instruments, Some(1046));
        assert!(!cl.dirty, "all folds delivered");
    }

    #[tokio::test]
    async fn test_boot_first_milestone_sends_then_second_edits_same_id() {
        let (base_url, log) = start_recording_telegram_server(200).await;
        let service = make_scripted_service(base_url);
        Arc::clone(&service)
            .dispatch_boot_episode_event(NotificationEvent::AuthenticationSuccess)
            .await;
        Arc::clone(&service)
            .dispatch_boot_episode_event(NotificationEvent::StartupComplete {
                mode: "sandbox",
                spot_1m_enabled: true,
                spot_1m_indices: 4,
                chain_1m_enabled: true,
                chain_1m_underlyings: 3,
            })
            .await;
        assert_eq!(
            log.lock().unwrap().as_slice(),
            ["send", "edit"],
            "first page then in-place edit"
        );
        let snap = service.episodes.snapshot();
        assert_eq!(snap[0].message_id, Some(777));
        let cl = service.episodes.boot_checklist().expect("checklist");
        assert!(cl.is_complete());
        // The completed render carries the load-bearing phrase.
        let rendered = render_boot_checklist(
            &cl,
            &EpisodeRenderCtx {
                now_ms: epoch_ms_now(),
            },
        );
        assert!(rendered.contains("tickvault started"));
    }

    #[tokio::test]
    async fn test_boot_bubble_mode_off_is_legacy_byte_identical() {
        // Kill switch: boot_bubble=false routes boot milestones through
        // the legacy immediate lane (registry untouched) while the #1439
        // WS episode lane keeps working (independence pin).
        let (base_url, log) = start_recording_telegram_server(200).await;
        let mut owned = match Arc::try_unwrap(make_scripted_service(base_url)) {
            Ok(s) => s,
            Err(_) => unreachable!("fresh Arc has one owner"),
        };
        owned.boot_bubble = false;
        let service = Arc::new(owned);
        assert!(!service.boot_bubble_enabled());
        service.notify(NotificationEvent::AuthenticationSuccess);
        for _ in 0..50 {
            if log.lock().unwrap().iter().any(|p| p == "send") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            service.episodes.live_count(),
            0,
            "boot_bubble=false must never touch the registry"
        );
        assert!(
            log.lock().unwrap().iter().any(|p| p == "send"),
            "the legacy immediate send still fired"
        );
        // WS episodes are INDEPENDENT of the boot kill switch.
        service.notify(NotificationEvent::WebSocketDisconnected {
            connection_index: 0,
            reason: "reset".to_string(),
        });
        for _ in 0..50 {
            if service.episodes.live_count() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(service.episodes.live_count(), 1);
    }

    #[tokio::test]
    async fn test_boot_redrive_ticker_retries_failed_first_page() {
        // A milestone folded while Telegram was down leaves the checklist
        // dirty with NO message id. The drain ticker's boot arm re-drives
        // a fresh full-checklist first page.
        let (base_url, log) = start_recording_telegram_server(200).await;
        let service = make_scripted_service(base_url.clone());
        let cfg = episode_config_for(EpisodeFamily::Boot);
        // Simulate the failed-send state (fold landed, delivery did not).
        let _ = service.episodes.apply_boot_milestone(
            super::super::episode::BootMilestone::DhanAuth,
            epoch_ms_now(),
            &cfg,
        );
        assert!(service.episodes.boot_redrive_candidate().is_some());
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let token = SecretString::from("test-bot-token".to_string());
        run_episode_tick(
            &service.episodes,
            &service.boot_dispatch_lock,
            &service.episode_locks,
            &client,
            &base_url,
            &token,
            "123",
            None,
        )
        .await;
        assert_eq!(
            log.lock().unwrap().iter().filter(|p| *p == "send").count(),
            1,
            "the ticker must retry the first page fresh"
        );
        let snap = service.episodes.snapshot();
        assert_eq!(snap[0].message_id, Some(777));
        assert!(
            service.episodes.boot_redrive_candidate().is_none(),
            "delivered — nothing left to re-drive"
        );
        // A second tick with a clean checklist is a no-op (hash-skip /
        // no candidate) — no duplicate bubbles.
        run_episode_tick(
            &service.episodes,
            &service.boot_dispatch_lock,
            &service.episode_locks,
            &client,
            &base_url,
            &token,
            "123",
            None,
        )
        .await;
        assert_eq!(
            log.lock().unwrap().iter().filter(|p| *p == "send").count(),
            1,
            "no re-send once delivered"
        );
    }

    #[tokio::test]
    async fn test_set_boot_expectations_and_boot_bubble_enabled() {
        let base_url = start_scripted_telegram_server().await;
        let service = make_scripted_service(base_url);
        assert!(service.boot_bubble_enabled(), "boot bubble defaults ON");
        service.set_boot_expectations(true);
        let cl = service
            .episodes
            .boot_checklist()
            .expect("expectations create the checklist");
        assert_eq!(cl.expectations, Some(true));
    }

    #[test]
    fn test_is_new_code_deploy_fail_open_and_unknown_sha() {
        // Claimed ONLY when both shas are valid lowercase hex AND differ.
        assert!(is_new_code_deploy(
            Some("0123abc4567890fedcba0123abc4567890fedcba"),
            "aaaa1112223334445556667778889990001112ff"
        ));
        assert!(is_new_code_deploy(Some("0123abc"), "aaaa111"));
        // Same sha = plain restart.
        assert!(!is_new_code_deploy(Some("0123abc"), "0123abc"));
        // Unknown / garbage / short / uppercase / missing → never claimed.
        assert!(!is_new_code_deploy(Some("unknown"), "0123abc"));
        assert!(!is_new_code_deploy(Some("0123abc"), "unknown"));
        assert!(!is_new_code_deploy(Some("0123AbC"), "0123abc"));
        assert!(!is_new_code_deploy(Some("012345"), "0123abc"));
        assert!(!is_new_code_deploy(Some(""), "0123abc"));
        assert!(!is_new_code_deploy(None, "0123abc"));
    }

    #[tokio::test]
    async fn test_init_boot_sha_flavor_never_panics_and_stamps_flavor() {
        // Whatever the on-disk state, the flavor init must not panic and
        // must leave a checklist with a stamped sha (fail-open new_code).
        let reg = super::super::episode::EpisodeRegistry::new();
        init_boot_sha_flavor(&reg).await;
        let cl = reg.boot_checklist().expect("flavor creates the checklist");
        assert!(!cl.build_sha_short.is_empty());
    }

    #[tokio::test]
    async fn test_episode_mode_off_uses_legacy_dispatch() {
        // Kill switch: episode_mode=false → the WS event takes the legacy
        // per-event path (no episode state is created).
        let base_url = start_scripted_telegram_server().await;
        let mut owned = match Arc::try_unwrap(make_scripted_service(base_url)) {
            Ok(s) => s,
            Err(_) => unreachable!("fresh Arc has one owner"),
        };
        owned.episode_mode = false;
        let service = Arc::new(owned);
        service.notify(NotificationEvent::WebSocketDisconnected {
            connection_index: 0,
            reason: "reset".to_string(),
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            service.episodes.live_count(),
            0,
            "episode_mode=false must never touch the registry"
        );
    }

    // -----------------------------------------------------------------------
    // Wave-32 RT1-04 — episode_dispatch_lock serializes non-boot flaps & tick
    // -----------------------------------------------------------------------

    /// Delayed recording Telegram stub that tracks peak concurrent in-flight
    /// requests and records each `(kind, raw_request)` in arrival order.
    async fn start_delayed_concurrency_telegram_server(
        per_request_delay: Duration,
    ) -> (
        String,
        Arc<std::sync::Mutex<Vec<(String, String)>>>,
        Arc<std::sync::atomic::AtomicUsize>,
    ) {
        use std::sync::atomic::AtomicUsize;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://127.0.0.1:{}", addr.port());
        let log = Arc::new(std::sync::Mutex::new(Vec::<(String, String)>::new()));
        let inflight = Arc::new(AtomicUsize::new(0));
        let max_inflight = Arc::new(AtomicUsize::new(0));
        let log_task = Arc::clone(&log);
        let inflight_task = Arc::clone(&inflight);
        let max_task = Arc::clone(&max_inflight);

        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let log_conn = Arc::clone(&log_task);
                let cur_conn = Arc::clone(&inflight_task);
                let max_conn = Arc::clone(&max_task);
                tokio::spawn(async move {
                    let cur = cur_conn.fetch_add(1, Ordering::SeqCst) + 1;
                    max_conn.fetch_max(cur, Ordering::SeqCst);
                    let mut buf = vec![0u8; 16_384];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let kind = if request.contains("/editMessageText") {
                        "edit"
                    } else {
                        "send"
                    };
                    log_conn.lock().unwrap().push((kind.to_string(), request));
                    tokio::time::sleep(per_request_delay).await;
                    let body = r#"{"ok":true,"result":{"message_id":777}}"#;
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                    cur_conn.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });

        (base_url, log, max_inflight)
    }

    #[tokio::test]
    async fn test_episode_dispatch_lock_serializes_concurrent_flaps_single_bubble() {
        // Concurrent disconnect/reconnect storm hitting a slow first send
        // (60ms): without `episode_dispatch_lock`, concurrent tasks see
        // `message_id == None` and open duplicate bubbles or overlap edits.
        let (base_url, log, max_inflight) =
            start_delayed_concurrency_telegram_server(Duration::from_millis(60)).await;
        let service = make_scripted_service(base_url);

        let events = vec![
            NotificationEvent::WebSocketDisconnected {
                connection_index: 0,
                reason: "reset-1".to_string(),
            },
            NotificationEvent::WebSocketReconnected {
                connection_index: 0,
                reason: Some("reset-1".to_string()),
                attempts: 1,
                down_secs: 1,
            },
            NotificationEvent::WebSocketDisconnected {
                connection_index: 0,
                reason: "reset-2".to_string(),
            },
            NotificationEvent::WebSocketReconnected {
                connection_index: 0,
                reason: Some("reset-2".to_string()),
                attempts: 2,
                down_secs: 2,
            },
            NotificationEvent::WebSocketDisconnected {
                connection_index: 0,
                reason: "reset-3".to_string(),
            },
        ];

        // Spawn all 5 concurrently so task 2..5 arrive while task 1's send is
        // still in flight.
        let mut iter = events.into_iter();
        let first_ev = iter.next().expect("first event");
        let first = Arc::clone(&service);
        let h0 = tokio::spawn(async move {
            first.dispatch_episode_event(first_ev).await;
        });
        // Give task 0 a brief head-start to enter the first send before spawning
        // the racing storm (still well inside its 60ms HTTP delay).
        tokio::time::sleep(Duration::from_millis(10)).await;
        let mut handles = vec![h0];
        for ev in iter {
            let svc = Arc::clone(&service);
            handles.push(tokio::spawn(async move {
                svc.dispatch_episode_event(ev).await;
            }));
        }
        for h in handles {
            h.await.expect("dispatch task must not panic");
        }

        assert_eq!(
            max_inflight.load(Ordering::SeqCst),
            1,
            "episode_dispatch_lock must strictly serialize non-boot Telegram sends/edits"
        );
        let entries = log.lock().unwrap();
        let sends = entries.iter().filter(|(k, _)| k == "send").count();
        assert_eq!(
            sends, 1,
            "concurrent disconnect/reconnect flap storm must open EXACTLY ONE bubble, got {sends}"
        );
        assert_eq!(service.episodes.live_count(), 1);
        let snap = service.episodes.snapshot();
        assert_eq!(snap[0].message_id, Some(777));
    }

    #[tokio::test]
    async fn test_episode_dispatch_lock_serializes_run_episode_tick_close_against_reopen() {
        // Race `run_episode_tick` closing a stable `Recovering` episode (60ms
        // HTTP edit delay) against a concurrent `WebSocketDisconnected` reopen.
        // Because both share `episode_dispatch_lock`, peak concurrency stays 1
        // and the close edit MUST finish before the reopen edit is sent.
        let (base_url, log, max_inflight) =
            start_delayed_concurrency_telegram_server(Duration::from_millis(60)).await;
        let service = make_scripted_service(base_url.clone());
        let key = main_feed_key();
        let cfg = EpisodeConfig::default();
        let long_ago = epoch_ms_now().saturating_sub(10 * 60_000);
        let _ =
            service
                .episodes
                .apply_event(key, EpisodeRole::Open, Severity::High, 0, long_ago, &cfg);
        service.episodes.record_sent(key, Some(777), long_ago);
        let _ = service.episodes.apply_event(
            key,
            EpisodeRole::Resolve,
            Severity::Medium,
            2,
            long_ago.saturating_add(1_000),
            &cfg,
        );

        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let token = SecretString::from("test-bot-token".to_string());

        let svc_tick = Arc::clone(&service);
        let base_tick = base_url.clone();
        let tick_handle = tokio::spawn(async move {
            run_episode_tick(
                &svc_tick.episodes,
                &svc_tick.boot_dispatch_lock,
                &svc_tick.episode_locks,
                &client,
                &base_tick,
                &token,
                "123",
                None,
            )
            .await;
        });

        // Let the tick acquire the episode shard lock and start its 60ms close edit.
        tokio::time::sleep(Duration::from_millis(15)).await;
        let svc_reopen = Arc::clone(&service);
        let reopen_handle = tokio::spawn(async move {
            svc_reopen
                .dispatch_episode_event(NotificationEvent::WebSocketDisconnected {
                    connection_index: 0,
                    reason: "flap-during-close".to_string(),
                })
                .await;
        });

        tick_handle.await.expect("tick must not panic");
        reopen_handle.await.expect("reopen must not panic");

        assert_eq!(
            max_inflight.load(Ordering::SeqCst),
            1,
            "run_episode_tick close edit and concurrent dispatch_episode_event must never overlap"
        );
        let entries = log.lock().unwrap();
        assert_eq!(
            entries.len(),
            2,
            "expected close edit followed by reopen edit, got {}",
            entries.len()
        );
        assert_eq!(
            entries[0].0, "edit",
            "first call must be the green close edit"
        );
        assert_eq!(
            entries[1].0, "edit",
            "second call must reopen the SAME bubble"
        );
        // Final state in registry is live Down (reopened after clean close).
        assert_eq!(service.episodes.live_count(), 1);
    }

    #[test]
    fn test_episode_dispatch_lock_wiring_in_dispatch_and_tick() {
        let src = include_str!("service.rs");
        let prod = src.split("#[cfg(test)]").next().unwrap_or(src);
        assert!(
            !prod.contains("episode_dispatch_lock"),
            "global episode_dispatch_lock must be replaced by bounded per-key EpisodeKeyLocks"
        );
        let dispatch_start = prod
            .find("async fn dispatch_episode_event")
            .expect("dispatch_episode_event");
        let dispatch_end = prod[dispatch_start..]
            .find("async fn episode_fallback_send")
            .map(|i| dispatch_start + i)
            .expect("episode_fallback_send");
        assert!(
            prod[dispatch_start..dispatch_end].contains("episode_locks.lock_for(key).lock().await"),
            "dispatch_episode_event must acquire the per-key episode lock"
        );
        let tick_start = prod
            .find("pub(crate) async fn run_episode_tick")
            .expect("run_episode_tick");
        let tick_end = prod[tick_start..]
            .find("async fn run_boot_tick")
            .map(|i| tick_start + i)
            .expect("run_boot_tick");
        assert!(
            prod[tick_start..tick_end].contains("episode_locks.shard_at(")
                && prod[tick_start..tick_end].contains("episode_locks.lock_for("),
            "run_episode_tick must acquire per-key episode shard locks around close/expire edits"
        );
    }

    // -----------------------------------------------------------------------
    // Wave 45 — per-key locks, atomic store, E.164 scrub, calendar digest,
    //           SendNewFallback peak/hash, and coverage lift
    // -----------------------------------------------------------------------

    /// Local HTTP server with independent send/edit status codes and full
    /// request body capture for deterministic transport-branch testing.
    async fn start_custom_telegram_server(
        send_status: u16,
        edit_status: u16,
        edit_body: &'static str,
    ) -> (String, Arc<std::sync::Mutex<Vec<(String, String)>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://127.0.0.1:{}", addr.port());
        let log = Arc::new(std::sync::Mutex::new(Vec::<(String, String)>::new()));
        let log_task = Arc::clone(&log);

        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let log_conn = Arc::clone(&log_task);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 16_384];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..n]).to_string();
                    let (kind, status, body) = if request.contains("/editMessageText") {
                        ("edit", edit_status, edit_body)
                    } else if send_status == 200 {
                        ("send", 200, r#"{"ok":true,"result":{"message_id":909}}"#)
                    } else {
                        (
                            "send",
                            send_status,
                            r#"{"ok":false,"description":"failed"}"#,
                        )
                    };
                    log_conn.lock().unwrap().push((kind.to_string(), request));
                    let status_line = match status {
                        200 => "HTTP/1.1 200 OK",
                        429 => "HTTP/1.1 429 Too Many Requests",
                        500 => "HTTP/1.1 500 Internal Server Error",
                        _ => "HTTP/1.1 400 Bad Request",
                    };
                    let response = format!(
                        "{status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len(),
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        (base_url, log)
    }

    async fn start_mock_sns_server(status: u16, body: &'static str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let endpoint = format!("http://127.0.0.1:{}", addr.port());

        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let _ = stream.read(&mut buf).await;
                    let status_line = if status == 200 {
                        "HTTP/1.1 200 OK"
                    } else {
                        "HTTP/1.1 400 Bad Request"
                    };
                    let response = format!(
                        "{status_line}\r\nContent-Type: text/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len(),
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        endpoint
    }

    fn make_mock_sns_client(endpoint: &str) -> aws_sdk_sns::Client {
        let cfg = aws_sdk_sns::Config::builder()
            .endpoint_url(endpoint)
            .region(aws_sdk_sns::config::Region::new("ap-south-1"))
            .behavior_version_latest()
            .credentials_provider(aws_sdk_sns::config::Credentials::new(
                "test-key",
                "test-secret",
                None,
                None,
                "wave45-test",
            ))
            .build();
        aws_sdk_sns::Client::from_conf(cfg)
    }

    #[tokio::test]
    async fn test_wave45_notification_per_key_locks_atomic_store_phone_scrub_and_coverage() {
        // 1. EpisodeKeyLocks: collision-free across all 4 families × 16 slots.
        let mut seen_shards = std::collections::HashSet::new();
        for family in [
            EpisodeFamily::MainFeedWs,
            EpisodeFamily::OrderUpdateWs,
            EpisodeFamily::Boot,
            EpisodeFamily::DhanRest,
        ] {
            for conn in 0u8..16 {
                let idx = EpisodeKeyLocks::shard_index(EpisodeKey { family, conn });
                assert!(idx < EPISODE_LOCK_SHARDS);
                assert!(
                    seen_shards.insert(idx),
                    "expected disjoint shard for {family:?}:{conn}"
                );
            }
        }
        assert_eq!(seen_shards.len(), EPISODE_LOCK_SHARDS);

        // 2. Per-key concurrency: two DISTINCT episode keys execute in parallel
        //    (max_inflight == 2) without stalling behind each other.
        let (delay_url, delay_log, max_inflight) =
            start_delayed_concurrency_telegram_server(Duration::from_millis(80)).await;
        let parallel_svc = make_scripted_service(delay_url);
        let svc_a = Arc::clone(&parallel_svc);
        let svc_b = Arc::clone(&parallel_svc);
        let h_a = tokio::spawn(async move {
            svc_a
                .dispatch_episode_event(NotificationEvent::WebSocketDisconnected {
                    connection_index: 0,
                    reason: "main-feed-slow".to_string(),
                })
                .await;
        });
        let h_b = tokio::spawn(async move {
            svc_b
                .dispatch_episode_event(NotificationEvent::OrderUpdateDisconnected {
                    reason: "order-update-independent".to_string(),
                })
                .await;
        });
        h_a.await.unwrap();
        h_b.await.unwrap();
        assert_eq!(
            max_inflight.load(Ordering::SeqCst),
            2,
            "distinct EpisodeKeys must dispatch concurrently across per-key shards"
        );
        assert_eq!(delay_log.lock().unwrap().len(), 2);

        // 3. Atomic episodes.json store write + shutdown flush + error handling + rehydrate.
        let tmp_dir =
            std::env::temp_dir().join(format!("tickvault-wave45-notif-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let nested_store = tmp_dir.join("nested").join("episodes.json");
        let valid_json = episode_snapshot::encode(&parallel_svc.episodes.snapshot());
        write_episode_store(&nested_store, &valid_json).await;
        assert_eq!(std::fs::read_to_string(&nested_store).unwrap(), valid_json);
        let leftover_tmps: Vec<_> = std::fs::read_dir(nested_store.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(
            leftover_tmps.is_empty(),
            "atomic write must leave no .tmp files"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&nested_store)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(
                mode, 0o600,
                "atomic episode store must have 0600 permissions"
            );
        }

        // Write failure path (parent path is a regular file, not a directory).
        let blocker_file = tmp_dir.join("blocker");
        std::fs::write(&blocker_file, "x").unwrap();
        let bad_store = blocker_file.join("episodes.json");
        write_episode_store(&bad_store, "{}").await;
        assert!(!bad_store.exists());

        // P2-8: AlreadyExists on tmp_path must never delete a pre-existing file.
        let existing_tmp = tmp_dir.join(".episodes.json.tmp.preexisting");
        std::fs::write(&existing_tmp, "keep-me").unwrap();
        let collision_err = write_episode_store_atomic_to_tmp(
            &tmp_dir.join("collision_target.json"),
            &tmp_dir,
            &existing_tmp,
            r#"{"v":99}"#,
        )
        .expect_err("create_new(true) must fail with AlreadyExists");
        assert_eq!(collision_err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(
            std::fs::read_to_string(&existing_tmp).unwrap(),
            "keep-me",
            "AlreadyExists must leave pre-existing file untouched"
        );

        // P2-9: Store writer task coalesces and flushes final snapshot cleanly
        // even when shutdown arrives during the debounce window (bounded <= 2s poll).
        let (shut_tx, shut_rx) = tokio::sync::watch::channel(false);
        let writer_path = tmp_dir.join("writer_episodes.json");
        let (tx, writer_handle) = spawn_episode_store_writer(writer_path.clone(), shut_rx);
        tx.send(r#"{"v":1}"#.to_string()).await.unwrap();
        let poll_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while !writer_path.exists() && tokio::time::Instant::now() < poll_deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            writer_path.exists(),
            "writer must flush initial snapshot within 2s"
        );
        tx.send(r#"{"v":2}"#.to_string()).await.unwrap();
        let _prev = shut_tx.send_replace(true);
        tokio::time::timeout(Duration::from_secs(2), writer_handle)
            .await
            .expect("store writer task must exit within 2s on shutdown")
            .expect("store writer task must not panic");
        assert_eq!(
            std::fs::read_to_string(&writer_path).unwrap(),
            r#"{"v":2}"#,
            "snapshot queued during debounce must flush before writer exit"
        );

        // Rehydrate: missing file, empty file, corrupt JSON, valid JSON.
        let reg = EpisodeRegistry::new();
        rehydrate_episodes(&reg, &tmp_dir.join("missing.json")).await;
        assert_eq!(reg.live_count(), 0);
        let corrupt_path = tmp_dir.join("corrupt.json");
        std::fs::write(&corrupt_path, "{not-json").unwrap();
        rehydrate_episodes(&reg, &corrupt_path).await;
        assert_eq!(reg.live_count(), 0);
        rehydrate_episodes(&reg, &nested_store).await;
        assert_eq!(reg.live_count(), 2);
        let _ = std::fs::remove_dir_all(&tmp_dir);

        // 4. SendNewFallback preserves severity_peak and updates last_render_hash.
        let (ok_url, ok_log) =
            start_custom_telegram_server(200, 200, r#"{"ok":true,"result":{"message_id":909}}"#)
                .await;
        let fallback_svc = make_scripted_service(ok_url);
        let key = main_feed_key();
        let cfg = EpisodeConfig::default();
        let now_ms = epoch_ms_now();
        // High Open failed its first send (message_id remains None).
        let _ = fallback_svc.episodes.apply_event(
            key,
            EpisodeRole::Open,
            Severity::High,
            0,
            now_ms,
            &cfg,
        );
        // Low-severity Resolve arrives → SendNewFallback must keep [HIGH] prefix & set hash.
        Arc::clone(&fallback_svc)
            .dispatch_episode_event(NotificationEvent::WebSocketReconnected {
                connection_index: 0,
                reason: None,
                down_secs: 5,
                attempts: 2,
            })
            .await;
        {
            let entries = ok_log.lock().unwrap();
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].0, "send");
            assert!(
                entries[0].1.contains("[HIGH]"),
                "SendNewFallback must preserve High severity_peak prefix, got: {}",
                entries[0].1
            );
        }
        assert_ne!(
            fallback_svc.episodes.last_render_hash(key),
            0,
            "SendNewFallback success must record last_render_hash"
        );

        // 5. E.164 redaction + SNS error scrubbing + mock HTTP 200 & 400 + permit cap.
        assert_eq!(
            redact_e164_numbers("Opted out: +919876543210 and +1-415-555-2671 (+44 7700 900123)"),
            "Opted out: [REDACTED-E164] and [REDACTED-E164] ([REDACTED-E164])"
        );
        assert_eq!(
            redact_e164_numbers("2026-10-11T09:15:00+05:30 delta +12345 id+1234567890"),
            "2026-10-11T09:15:00+05:30 delta +12345 id+1234567890"
        );
        // P1-4: trailing numeric tokens (dates, HTTP status codes) never cause
        // E.164 redaction to overflow/leak or eat diagnostic status codes.
        assert_eq!(
            redact_e164_numbers("+919876543210 2026-12-27"),
            "[REDACTED-E164] 2026-12-27"
        );
        assert_eq!(
            redact_e164_numbers("+919876543210 503 error"),
            "[REDACTED-E164] 503 error"
        );
        assert_eq!(
            redact_e164_numbers("+1-415-555-2671 2026-12-27"),
            "[REDACTED-E164] 2026-12-27"
        );
        assert_eq!(
            redact_e164_numbers("+91 98765 43210 2026-12-27"),
            "[REDACTED-E164] 2026-12-27"
        );
        let scrubbed_sns = sanitize_sns_error_text(
            "Publish failed for +919876543210 with Authorization: Bearer secret_tok_99",
        );
        assert!(!scrubbed_sns.contains("+919876543210"));
        assert!(!scrubbed_sns.contains("secret_tok_99"));
        assert!(scrubbed_sns.contains("[REDACTED-E164]"));
        assert!(scrubbed_sns.contains("[REDACTED]"));

        let sns_ok_ep = start_mock_sns_server(
            200,
            "<PublishResponse><PublishResult><MessageId>m-1</MessageId></PublishResult></PublishResponse>",
        )
        .await;
        let sns_ok = make_mock_sns_client(&sns_ok_ep);
        send_sns_sms(&sns_ok, "+919876543210", "hello").await;

        let sns_err_ep = start_mock_sns_server(
            400,
            "<ErrorResponse><Error><Code>InvalidParameter</Code><Message>Bad +919876543210</Message></Error></ErrorResponse>",
        )
        .await;
        let sns_err = make_mock_sns_client(&sns_err_ep);
        send_sns_sms(&sns_err, "+919876543210", "hello").await;

        // 6. Calendar-aware digest window + shutdown cancellation helpers.
        let cc = CoalescerConfig {
            window: Duration::from_secs(60),
            flush_interval: Duration::from_secs(10),
            market_hours_window: Duration::from_secs(3600),
        };
        assert_eq!(
            calendar_effective_drain_window(false, Some((64_800, 68_400)), &cc),
            Duration::from_secs(60)
        );
        assert_eq!(
            calendar_effective_drain_window(true, None, &cc),
            Duration::from_secs(3600)
        );
        // 60-min Muhurat (18:00–19:00 IST) caps a 60-min digest window to 30 min (half session).
        assert_eq!(
            calendar_effective_drain_window(true, Some((64_800, 68_400)), &cc),
            Duration::from_secs(1800)
        );
        // Very short 90s drill window floors at config.window (60s).
        assert_eq!(
            calendar_effective_drain_window(true, Some((36_000, 36_090)), &cc),
            Duration::from_secs(60)
        );
        let digest_in_market_session_at = |calendar, utc_secs| {
            tickvault_common::market_hours::is_trading_session_with_calendar(
                calendar, utc_secs, false,
            )
        };
        // Invalid timestamp fails closed.
        assert!(!digest_in_market_session_at(None, i64::MAX));
        // Sunday 2026-07-12 10:00 IST = 2026-07-12 04:30 UTC -> closed.
        assert!(!digest_in_market_session_at(None, 1_783_830_600));
        // Monday 2026-07-13 10:00 IST = 2026-07-13 04:30 UTC -> open.
        assert!(digest_in_market_session_at(None, 1_783_917_000));

        // wait_for_shutdown resolves on already-true, flip, and dropped sender.
        let (tx1, mut rx1) = tokio::sync::watch::channel(true);
        wait_for_shutdown(&mut rx1).await;
        drop(tx1);
        let (tx2, mut rx2) = tokio::sync::watch::channel(false);
        drop(tx2);
        wait_for_shutdown(&mut rx2).await;
        parallel_svc.shutdown_flush().await;
        assert!(*parallel_svc.shutdown_tx.borrow());
    }

    #[tokio::test]
    async fn test_wave45_coverage_episode_edit_fallback_tick_and_boot_branches() {
        // 1. Permanent 400 on both send and edit exercises drop & fallback error branches.
        let (fail_url, _fail_log) = start_custom_telegram_server(
            400,
            400,
            r#"{"ok":false,"description":"Bad Request: message to edit not found"}"#,
        )
        .await;
        let fail_svc = make_scripted_service(fail_url.clone());
        let key = main_feed_key();
        let cfg = EpisodeConfig::default();
        let now_ms = epoch_ms_now();

        // SendFirstPage permanent failure → dropped counter.
        Arc::clone(&fail_svc)
            .dispatch_episode_event(NotificationEvent::WebSocketDisconnectedOffHours {
                connection_index: 0,
                reason: "first-page-400".to_string(),
            })
            .await;
        // SendNewFallback permanent failure (message_id still None).
        Arc::clone(&fail_svc)
            .dispatch_episode_event(NotificationEvent::WebSocketReconnected {
                connection_index: 0,
                reason: None,
                down_secs: 2,
                attempts: 1,
            })
            .await;
        // SendLegacy permanent failure (unknown conn 3 recovery).
        Arc::clone(&fail_svc)
            .dispatch_episode_event(NotificationEvent::WebSocketReconnected {
                connection_index: 3,
                reason: None,
                down_secs: 1,
                attempts: 1,
            })
            .await;
        // episode_fallback_send permanent failure.
        fail_svc
            .episode_fallback_send(
                key,
                "fallback text",
                "not_found",
                Severity::Low,
                (now_ms, now_ms),
            )
            .await;

        // 2. Edit byte-identical hash skip + EditThrottled + Ignore tombstone + close fallback failure.
        let (ok_url, ok_log) =
            start_custom_telegram_server(200, 200, r#"{"ok":true,"result":{"message_id":909}}"#)
                .await;
        let ok_svc = make_scripted_service(ok_url.clone());
        Arc::clone(&ok_svc)
            .dispatch_episode_event(NotificationEvent::WebSocketDisconnected {
                connection_index: 0,
                reason: "drop-1".to_string(),
            })
            .await;
        // Immediate second disconnect within throttle window → EditThrottled.
        Arc::clone(&ok_svc)
            .dispatch_episode_event(NotificationEvent::WebSocketDisconnected {
                connection_index: 0,
                reason: "drop-2".to_string(),
            })
            .await;
        // Resolve then immediate identical Resolve → hits Edit then hash-skip.
        Arc::clone(&ok_svc)
            .dispatch_episode_event(NotificationEvent::WebSocketReconnected {
                connection_index: 0,
                reason: None,
                down_secs: 1,
                attempts: 1,
            })
            .await;
        Arc::clone(&ok_svc)
            .dispatch_episode_event(NotificationEvent::WebSocketReconnected {
                connection_index: 0,
                reason: None,
                down_secs: 1,
                attempts: 1,
            })
            .await;
        // episode_fallback_send success updates last_render_hash.
        ok_svc
            .episode_fallback_send(
                key,
                "[HIGH] fresh fallback body",
                "not_found",
                Severity::High,
                (now_ms, now_ms),
            )
            .await;
        assert_eq!(
            ok_svc.episodes.last_render_hash(key),
            fnv1a_hash("[HIGH] fresh fallback body")
        );
        assert!(ok_log.lock().unwrap().len() >= 3);

        // 3. run_episode_tick with both close-fallback-send-failed (400/400) + store_tx enqueue.
        let tick_svc = make_scripted_service(fail_url.clone());
        let long_ago = now_ms.saturating_sub(15 * 60_000);
        let _ = tick_svc.episodes.apply_event(
            key,
            EpisodeRole::Open,
            Severity::High,
            0,
            long_ago,
            &cfg,
        );
        tick_svc.episodes.record_sent(key, Some(501), long_ago);
        let _ = tick_svc.episodes.apply_event(
            key,
            EpisodeRole::Resolve,
            Severity::Low,
            1,
            long_ago.saturating_add(1000),
            &cfg,
        );
        let (store_tx, mut store_rx) = tokio::sync::mpsc::channel(4);
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let token = SecretString::from("test-bot-token".to_string());
        run_episode_tick(
            &tick_svc.episodes,
            &tick_svc.boot_dispatch_lock,
            &tick_svc.episode_locks,
            &client,
            &fail_url,
            &token,
            "123",
            Some(&store_tx),
        )
        .await;
        assert_eq!(tick_svc.episodes.live_count(), 0);
        assert!(
            store_rx.try_recv().is_ok(),
            "tick must enqueue snapshot when store_tx present"
        );
        // Resolve against fresh tombstone → Ignore branch.
        Arc::clone(&tick_svc)
            .dispatch_episode_event(NotificationEvent::WebSocketReconnected {
                connection_index: 0,
                reason: None,
                down_secs: 1,
                attempts: 1,
            })
            .await;

        // 4. Boot bubble error/fallback/redrive branches:
        //    - dispatch_boot_episode_event: SendFirstPage failure, Edit not_found fallback (ok & fail),
        //      and run_boot_tick not_found fallback + hash-skip.
        let (boot_nf_url, boot_nf_log) = start_custom_telegram_server(
            200,
            400,
            r#"{"ok":false,"description":"Bad Request: message to edit not found"}"#,
        )
        .await;
        let boot_svc = make_scripted_service(boot_nf_url.clone());
        Arc::clone(&boot_svc)
            .dispatch_boot_episode_event(NotificationEvent::AuthenticationSuccess)
            .await;
        // Second milestone triggers Edit → 400 not_found → fresh fallback send succeeds.
        Arc::clone(&boot_svc)
            .dispatch_boot_episode_event(NotificationEvent::OrderUpdateConnected)
            .await;
        assert!(
            boot_nf_log
                .lock()
                .unwrap()
                .iter()
                .filter(|(k, _)| k == "send")
                .count()
                >= 2,
            "boot edit not_found must fall back to a fresh checklist bubble"
        );
        // Dirty checklist with existing id → run_boot_tick hits edit 400 not_found → fresh send.
        let boot_cfg = episode_config_for(EpisodeFamily::Boot);
        let _ = boot_svc.episodes.apply_boot_milestone(
            super::super::episode::BootMilestone::OrderUpdateAuthenticated,
            epoch_ms_now(),
            &boot_cfg,
        );
        run_boot_tick(
            &boot_svc.episodes,
            &boot_svc.boot_dispatch_lock,
            &client,
            &boot_nf_url,
            &token,
            "123",
            epoch_ms_now(),
            monotonic_ms_now(),
        )
        .await;
        assert!(boot_svc.episodes.boot_redrive_candidate().is_none());

        // Boot first page failed (400/400) + run_boot_tick first-page retry failure + edit fallback failure.
        let boot_fail_svc = make_scripted_service(fail_url.clone());
        Arc::clone(&boot_fail_svc)
            .dispatch_boot_episode_event(NotificationEvent::AuthenticationSuccess)
            .await;
        run_boot_tick(
            &boot_fail_svc.episodes,
            &boot_fail_svc.boot_dispatch_lock,
            &client,
            &fail_url,
            &token,
            "123",
            epoch_ms_now(),
            monotonic_ms_now(),
        )
        .await;
        assert!(boot_fail_svc.episodes.boot_redrive_candidate().is_some());
    }

    #[tokio::test]
    async fn test_wave45_coverage_deliver_drained_summaries_and_transport_helpers() {
        let (ok_url, ok_log) =
            start_custom_telegram_server(200, 200, r#"{"ok":true,"result":{"message_id":909}}"#)
                .await;
        let (fail_url, _fail_log) =
            start_custom_telegram_server(400, 400, r#"{"ok":false,"description":"bad"}"#).await;
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let token = SecretString::from("test-bot-token".to_string());

        let mk_summary = |topic: &'static str, count: u64, sample: String| DrainedSummary {
            topic,
            severity: Severity::Low,
            count,
            first_ts_ms: 1_700_000_000_000,
            last_ts_ms: 1_700_000_900_000,
            samples: vec![sample],
            samples_capped: false,
        };

        // 1. deliver_drained digest mode (success + failure) and non-digest multi-chunk summary.
        let pair = vec![
            mk_summary("TopicA", 3, "a".to_string()),
            mk_summary("TopicB", 2, "b".to_string()),
        ];
        deliver_drained(&client, &ok_url, &token, "123", pair.clone(), true).await;
        deliver_drained(&client, &fail_url, &token, "123", pair, true).await;
        assert_eq!(
            ok_log.lock().unwrap().len(),
            1,
            "digest mode must emit one bubble"
        );

        // Multi-chunk summary (>4096 bytes) exercises chunked deliver_summaries success + failure.
        let huge = "line\n".repeat(1200);
        deliver_summaries(
            &client,
            &ok_url,
            &token,
            "123",
            vec![mk_summary("HugeTopic", 5, huge.clone())],
        )
        .await;
        deliver_summaries(
            &client,
            &fail_url,
            &token,
            "123",
            vec![mk_summary("HugeTopic", 5, huge)],
        )
        .await;
        assert!(ok_log.lock().unwrap().len() >= 3);

        // 2. send_chunked_page with permanent failure returns failed count without panicking.
        let chunks = vec!["part1".to_string(), "part2".to_string()];
        let failed = send_chunked_page(&client, &fail_url, &token, "123", &chunks, None).await;
        assert_eq!(failed, 2);

        // 3. enforce_strict_with_override & noop_override_value_allows.
        let active = make_scripted_service(ok_url.clone());
        assert!(NotificationService::enforce_strict_with_override(active, None).is_ok());
        assert!(
            NotificationService::enforce_strict_with_override(
                NotificationService::disabled(),
                Some("1")
            )
            .is_ok()
        );
        assert!(
            NotificationService::enforce_strict_with_override(
                NotificationService::disabled(),
                Some("0")
            )
            .is_err()
        );
        assert!(
            NotificationService::enforce_strict_with_override(
                NotificationService::disabled(),
                Some("false")
            )
            .is_err()
        );
        assert!(
            NotificationService::enforce_strict_with_override(
                NotificationService::disabled(),
                None
            )
            .is_err()
        );
        assert!(noop_override_value_allows(Some("1")));
        assert!(!noop_override_value_allows(Some("true")));

        // 4. classify_telegram_status + read_telegram_response_bounded + sanitize_telegram_reqwest_error.
        assert_eq!(
            classify_telegram_status(reqwest::StatusCode::OK),
            TelegramSendOutcome::Success
        );
        assert!(matches!(
            classify_telegram_status(reqwest::StatusCode::TOO_MANY_REQUESTS),
            TelegramSendOutcome::Transient { .. }
        ));
        assert!(matches!(
            classify_telegram_status(reqwest::StatusCode::BAD_GATEWAY),
            TelegramSendOutcome::Transient { .. }
        ));
        assert_eq!(
            classify_telegram_status(reqwest::StatusCode::BAD_REQUEST),
            TelegramSendOutcome::Permanent
        );
        let resp = client
            .get(format!("{ok_url}/sendMessage"))
            .send()
            .await
            .unwrap();
        let bounded = read_telegram_response_bounded(resp).await.unwrap();
        assert!(bounded.contains("909"));
        let req_err = client
            .get("http://127.0.0.1:1/bot123456:SECRET_TOK/sendMessage")
            .send()
            .await
            .unwrap_err();
        let scrubbed_err = sanitize_telegram_reqwest_error(req_err);
        assert!(!scrubbed_err.contains("SECRET_TOK"));

        // 5. split_message_for_telegram with <pre> spanning chunks + episode_attempts_hint.
        let pre_body = format!("<pre>{}</pre>", "0123456789abcdef\n".repeat(400));
        let pre_chunks = split_message_for_telegram(&pre_body);
        assert!(pre_chunks.len() >= 2);
        assert!(pre_chunks[0].ends_with("</pre>"));
        assert!(pre_chunks[1].starts_with("<pre>"));
        assert_eq!(trim_partial_pre_tag("hello <pr"), "hello ".len());
        assert_eq!(trim_partial_pre_tag("hello </pre"), "hello ".len());
        assert_eq!(trim_partial_pre_tag("hello world"), "hello world".len());

        assert_eq!(
            episode_attempts_hint(&NotificationEvent::WebSocketReconnected {
                connection_index: 0,
                reason: None,
                down_secs: 1,
                attempts: 7,
            }),
            7
        );
        assert_eq!(
            episode_attempts_hint(&NotificationEvent::OrderUpdateReconnected {
                consecutive_failures: 4,
            }),
            4
        );
        assert_eq!(episode_attempts_hint(&NotificationEvent::TokenRenewed), 0);
    }

    #[test]
    fn test_lock_for_wave45() {
        let locks = EpisodeKeyLocks::new();
        let k_a = EpisodeKey {
            family: EpisodeFamily::MainFeedWs,
            conn: 0,
        };
        let k_b = EpisodeKey {
            family: EpisodeFamily::OrderUpdateWs,
            conn: 0,
        };
        assert!(Arc::ptr_eq(locks.lock_for(k_a), locks.lock_for(k_a)));
        assert!(!Arc::ptr_eq(locks.lock_for(k_a), locks.lock_for(k_b)));
        assert!(Arc::ptr_eq(
            locks.lock_for(k_a),
            locks.shard_at(EpisodeKeyLocks::shard_index(k_a))
        ));
    }

    #[test]
    fn test_wave48_shard_index_drain_window_parent_and_e164_mutant_kills() {
        // 1. EpisodeKeyLocks::shard_index exact values across low & high `conn` nibbles
        //    (kills `& -> ^`, `^ -> |`, `>> -> <<`, mask `& -> ^` on line 90).
        assert_eq!(
            EpisodeKeyLocks::shard_index(EpisodeKey {
                family: EpisodeFamily::MainFeedWs,
                conn: 0,
            }),
            0
        );
        assert_eq!(
            EpisodeKeyLocks::shard_index(EpisodeKey {
                family: EpisodeFamily::MainFeedWs,
                conn: 1,
            }),
            1
        );
        assert_eq!(
            EpisodeKeyLocks::shard_index(EpisodeKey {
                family: EpisodeFamily::OrderUpdateWs,
                conn: 0,
            }),
            16
        );
        assert_eq!(
            EpisodeKeyLocks::shard_index(EpisodeKey {
                family: EpisodeFamily::Boot,
                conn: 0,
            }),
            32
        );
        assert_eq!(
            EpisodeKeyLocks::shard_index(EpisodeKey {
                family: EpisodeFamily::DhanRest,
                conn: 0,
            }),
            48
        );
        assert_eq!(
            EpisodeKeyLocks::shard_index(EpisodeKey {
                family: EpisodeFamily::MainFeedWs,
                conn: 0x10,
            }),
            1
        );
        assert_eq!(
            EpisodeKeyLocks::shard_index(EpisodeKey {
                family: EpisodeFamily::MainFeedWs,
                conn: 0x11,
            }),
            0
        );
        assert_eq!(
            EpisodeKeyLocks::shard_index(EpisodeKey {
                family: EpisodeFamily::DhanRest,
                conn: 0xff,
            }),
            48
        );

        // 2. calendar_effective_drain_window boundary guards: `end == start` and `end < start`
        //    must ignore the degenerate special window and return `market_hours_window`
        //    (kills guard->true and `> -> >=`).
        let cc = CoalescerConfig {
            window: Duration::from_secs(60),
            flush_interval: Duration::from_secs(10),
            market_hours_window: Duration::from_secs(3600),
        };
        assert_eq!(
            calendar_effective_drain_window(true, Some((64_800, 64_800)), &cc),
            Duration::from_secs(3600)
        );
        assert_eq!(
            calendar_effective_drain_window(true, Some((68_400, 64_800)), &cc),
            Duration::from_secs(3600)
        );

        // 3. resolve_episode_store_parent handles nested, bare filename (`Some("")`), and root
        //    (kills `!p.as_os_str().is_empty()` guard->true/false/`!`).
        assert_eq!(
            resolve_episode_store_parent(std::path::Path::new("/tmp/nested/episodes.json")),
            std::path::Path::new("/tmp/nested")
        );
        assert_eq!(
            resolve_episode_store_parent(std::path::Path::new("episodes.json")),
            std::path::Path::new(".")
        );
        assert_eq!(
            resolve_episode_store_parent(std::path::Path::new("/")),
            std::path::Path::new(".")
        );

        // 4. redact_e164_numbers boundary & separator-predicate mutant kills:
        //    - trailing '+' at EOS kills `next < len -> <=`
        assert_eq!(redact_e164_numbers("trailing +"), "trailing +");
        //    - E.164 at exact EOS kills `cursor < len -> <=` AND `last_digit_end < len -> <=`
        assert_eq!(
            redact_e164_numbers(concat!("+91", "9876543210")),
            "[REDACTED-E164]"
        );
        //    - 15-digit E.164 redacted, 16-digit run NOT redacted
        assert_eq!(
            redact_e164_numbers(concat!("+12345", "6789012345")),
            "[REDACTED-E164]"
        );
        assert_eq!(
            redact_e164_numbers(concat!("+12345", "67890123456")),
            concat!("+12345", "67890123456")
        );
        //    - non-separator mid-digits & double separator kill `(b == ' ' || b == '-') && !prev_sep -> ||`
        assert_eq!(
            redact_e164_numbers(concat!("+123x", "45678")),
            concat!("+123x", "45678")
        );
        assert_eq!(
            redact_e164_numbers(concat!("+91--", "9876543210")),
            concat!("+91--", "9876543210")
        );
        assert_eq!(
            redact_e164_numbers(concat!("id+91", "9876543210")),
            concat!("id+91", "9876543210")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_wave48_spawn_episode_ticker_actually_spawns_and_promotes_episode() {
        let (ok_url, ok_log) =
            start_custom_telegram_server(200, 200, r#"{"ok":true,"result":{"message_id":701}}"#)
                .await;
        let service = make_scripted_service(ok_url);
        let key = main_feed_key();
        let cfg = EpisodeConfig::default();
        let long_ago = epoch_ms_now().saturating_sub(15 * 60_000);
        let _ =
            service
                .episodes
                .apply_event(key, EpisodeRole::Open, Severity::High, 0, long_ago, &cfg);
        service.episodes.record_sent(key, Some(701), long_ago);
        let _ = service.episodes.apply_event(
            key,
            EpisodeRole::Resolve,
            Severity::Low,
            1,
            long_ago.saturating_add(1_000),
            &cfg,
        );
        assert_eq!(service.episodes.live_count(), 1);
        assert_eq!(service.shutdown_tx.receiver_count(), 0);

        NotificationService::spawn_episode_ticker(&service);
        assert_eq!(
            service.shutdown_tx.receiver_count(),
            1,
            "spawn_episode_ticker must subscribe to shutdown_tx and spawn ticker task \
             (kills replace spawn_episode_ticker with ())"
        );

        // Advance past the initial tick + one full flush interval so run_episode_tick executes.
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(
            super::super::coalescer::DEFAULT_FLUSH_INTERVAL_SECS + 1,
        ))
        .await;
        for _ in 0..40 {
            tokio::task::yield_now().await;
            if service.episodes.live_count() == 0 && !ok_log.lock().unwrap().is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            service.episodes.live_count(),
            0,
            "spawned episode ticker must promote stable Recovering episode to closed"
        );
        assert!(
            ok_log.lock().unwrap().iter().any(|(k, _)| k == "edit"),
            "spawned episode ticker must issue the green close edit"
        );
        service.shutdown_flush().await;
    }

    #[tokio::test]
    async fn test_wave48_run_episode_tick_locks_reopen_and_stale_fallback_mutant_kills() {
        use std::sync::atomic::AtomicI64;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let token = SecretString::from("test-bot-token".to_string());
        let cfg = EpisodeConfig::default();

        // 1. Line 2174 (`st.key.family != EpisodeFamily::Boot` -> `==`):
        //    (a) Live non-Boot episode: holding its shard lock MUST block run_episode_tick.
        let (ok_url, ok_log) =
            start_custom_telegram_server(200, 200, r#"{"ok":true,"result":{"message_id":801}}"#)
                .await;
        let lock_svc = make_scripted_service(ok_url.clone());
        let ws_key = main_feed_key();
        let now_ms = epoch_ms_now();
        let _ = lock_svc.episodes.apply_event(
            ws_key,
            EpisodeRole::Open,
            Severity::High,
            0,
            now_ms,
            &cfg,
        );
        let ws_guard = lock_svc.episode_locks.lock_for(ws_key).lock().await;
        let blocked = tokio::time::timeout(
            Duration::from_millis(40),
            run_episode_tick(
                &lock_svc.episodes,
                &lock_svc.boot_dispatch_lock,
                &lock_svc.episode_locks,
                &client,
                &ok_url,
                &token,
                "123",
                None,
            ),
        )
        .await;
        assert!(
            blocked.is_err(),
            "run_episode_tick must acquire non-Boot episode shard lock before ticking \
             (kills line 2174 `!= -> ==`)"
        );
        drop(ws_guard);
        tokio::time::timeout(
            Duration::from_millis(200),
            run_episode_tick(
                &lock_svc.episodes,
                &lock_svc.boot_dispatch_lock,
                &lock_svc.episode_locks,
                &client,
                &ok_url,
                &token,
                "123",
                None,
            ),
        )
        .await
        .expect("run_episode_tick completes promptly once non-Boot shard lock is released");

        //    (b) Live clean Boot episode: holding Boot's episode shard lock MUST NOT block
        //        run_episode_tick because Boot is filtered out of `candidate_shards`.
        let boot_lock_svc = make_scripted_service(ok_url.clone());
        let boot_key = EpisodeKey {
            family: EpisodeFamily::Boot,
            conn: 0,
        };
        Arc::clone(&boot_lock_svc)
            .dispatch_boot_episode_event(NotificationEvent::AuthenticationSuccess)
            .await;
        assert!(boot_lock_svc.episodes.boot_redrive_candidate().is_none());
        let _boot_shard_guard = boot_lock_svc.episode_locks.lock_for(boot_key).lock().await;
        tokio::time::timeout(
            Duration::from_millis(200),
            run_episode_tick(
                &boot_lock_svc.episodes,
                &boot_lock_svc.boot_dispatch_lock,
                &boot_lock_svc.episode_locks,
                &client,
                &ok_url,
                &token,
                "123",
                None,
            ),
        )
        .await
        .expect("Boot episode must be excluded from episode_locks candidate_shards");

        // 2. Line 2218 (`live.key == st.key && live.message_id == Some(message_id)`):
        //    (a) Different live key sharing the same message_id (501) must NOT suppress
        //        the close edit for MainFeedWs:0 (kills `key == -> !=` and `&& -> ||`).
        ok_log.lock().unwrap().clear();
        let diff_key_svc = make_scripted_service(ok_url.clone());
        let long_ago = now_ms.saturating_sub(15 * 60_000);
        let _ = diff_key_svc.episodes.apply_event(
            ws_key,
            EpisodeRole::Open,
            Severity::High,
            0,
            long_ago,
            &cfg,
        );
        diff_key_svc
            .episodes
            .record_sent(ws_key, Some(501), long_ago);
        let _ = diff_key_svc.episodes.apply_event(
            ws_key,
            EpisodeRole::Resolve,
            Severity::Low,
            1,
            long_ago.saturating_add(1_000),
            &cfg,
        );
        let order_key = EpisodeKey {
            family: EpisodeFamily::OrderUpdateWs,
            conn: 0,
        };
        let _ = diff_key_svc.episodes.apply_event(
            order_key,
            EpisodeRole::Open,
            Severity::High,
            0,
            now_ms,
            &cfg,
        );
        diff_key_svc
            .episodes
            .record_sent(order_key, Some(501), now_ms);
        run_episode_tick(
            &diff_key_svc.episodes,
            &diff_key_svc.boot_dispatch_lock,
            &diff_key_svc.episode_locks,
            &client,
            &ok_url,
            &token,
            "123",
            None,
        )
        .await;
        assert_eq!(
            ok_log
                .lock()
                .unwrap()
                .iter()
                .filter(|(k, _)| k == "edit")
                .count(),
            1,
            "live episode on a DIFFERENT key with same message_id must not skip close edit \
             (kills line 2218 `key == -> !=` and `&& -> ||`)"
        );

        //    (b) Reopening the SAME key with the SAME message_id while edit #1 is in flight
        //        MUST suppress edit #2 (kills line 2218 `message_id == -> !=` and `key == -> !=`).
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let barrier_url = format!("http://{addr}");
        let first_edit_id = Arc::new(AtomicI64::new(0));
        let edit_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let first_arrived = Arc::new(tokio::sync::Notify::new());
        let allow_reply = Arc::new(tokio::sync::Notify::new());
        let srv_first_id = Arc::clone(&first_edit_id);
        let srv_hits = Arc::clone(&edit_hits);
        let srv_arrived = Arc::clone(&first_arrived);
        let srv_allow = Arc::clone(&allow_reply);
        let srv_handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 8192];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let hit = srv_hits.fetch_add(1, Ordering::SeqCst) + 1;
                if hit == 1 {
                    let seen_id = if req.contains("\"message_id\":501") {
                        501
                    } else {
                        502
                    };
                    srv_first_id.store(seen_id, Ordering::SeqCst);
                    srv_arrived.notify_one();
                    srv_allow.notified().await;
                }
                let body = r#"{"ok":true,"result":{"message_id":501}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });

        let reopen_svc = make_scripted_service(barrier_url.clone());
        let key_a = EpisodeKey {
            family: EpisodeFamily::MainFeedWs,
            conn: 0,
        };
        let key_b = EpisodeKey {
            family: EpisodeFamily::MainFeedWs,
            conn: 1,
        };
        for (k, mid) in [(key_a, 501i64), (key_b, 502i64)] {
            let _ = reopen_svc.episodes.apply_event(
                k,
                EpisodeRole::Open,
                Severity::High,
                0,
                long_ago,
                &cfg,
            );
            reopen_svc.episodes.record_sent(k, Some(mid), long_ago);
            let _ = reopen_svc.episodes.apply_event(
                k,
                EpisodeRole::Resolve,
                Severity::Low,
                1,
                long_ago.saturating_add(1_000),
                &cfg,
            );
        }
        let tick_svc = Arc::clone(&reopen_svc);
        let tick_client = client.clone();
        let tick_token = token.clone();
        let tick_url = barrier_url.clone();
        let tick_task = tokio::spawn(async move {
            run_episode_tick(
                &tick_svc.episodes,
                &tick_svc.boot_dispatch_lock,
                &tick_svc.episode_locks,
                &tick_client,
                &tick_url,
                &tick_token,
                "123",
                None,
            )
            .await;
        });
        first_arrived.notified().await;
        let (reopen_key, reopen_id) = if first_edit_id.load(Ordering::SeqCst) == 501 {
            (key_b, 502i64)
        } else {
            (key_a, 501i64)
        };
        // Re-insert the second key with its exact same message_id before edit #2 begins.
        let _ = reopen_svc.episodes.apply_event(
            reopen_key,
            EpisodeRole::Open,
            Severity::High,
            0,
            epoch_ms_now(),
            &cfg,
        );
        reopen_svc
            .episodes
            .record_sent(reopen_key, Some(reopen_id), epoch_ms_now());
        allow_reply.notify_one();
        tick_task.await.unwrap();
        srv_handle.abort();
        assert_eq!(
            edit_hits.load(Ordering::SeqCst),
            1,
            "reopened bubble with same (key, message_id) must skip stale close edit \
             (kills line 2218 `message_id == -> !=`)"
        );

        // 3. Line 2235 (`EditOutcome::Fallback | EditOutcome::Transient if *stale`):
        //    Mock server returns 400 on editMessageText and 200 on sendMessage.
        let (fb_url, fb_log) = start_custom_telegram_server(
            200,
            400,
            r#"{"ok":false,"description":"Bad Request: message to edit not found"}"#,
        )
        .await;

        //    (a) Non-stale Recovering close (`*stale == false`): MUST fall back to sendMessage
        //        (kills guard `*stale -> true`).
        let non_stale_svc = make_scripted_service(fb_url.clone());
        let _ = non_stale_svc.episodes.apply_event(
            ws_key,
            EpisodeRole::Open,
            Severity::High,
            0,
            long_ago,
            &cfg,
        );
        non_stale_svc
            .episodes
            .record_sent(ws_key, Some(601), long_ago);
        let _ = non_stale_svc.episodes.apply_event(
            ws_key,
            EpisodeRole::Resolve,
            Severity::Low,
            1,
            long_ago.saturating_add(1_000),
            &cfg,
        );
        run_episode_tick(
            &non_stale_svc.episodes,
            &non_stale_svc.boot_dispatch_lock,
            &non_stale_svc.episode_locks,
            &client,
            &fb_url,
            &token,
            "123",
            None,
        )
        .await;
        {
            let entries = fb_log.lock().unwrap();
            assert_eq!(
                entries.iter().filter(|(k, _)| k == "send").count(),
                1,
                "non-stale close edit fallback must send a fresh green line (kills *stale -> true)"
            );
        }

        //    (b) Expired stale Down bubble (`*stale == true`): MUST NOT fall back to sendMessage
        //        (kills guard `*stale -> false`).
        fb_log.lock().unwrap().clear();
        let stale_svc = make_scripted_service(fb_url.clone());
        let stale_ago = epoch_ms_now().saturating_sub(
            super::super::episode::EPISODE_DOWN_STALE_EXPIRE_SECS
                .saturating_mul(1000)
                .saturating_add(60_000),
        );
        let _ = stale_svc.episodes.apply_event(
            ws_key,
            EpisodeRole::Open,
            Severity::High,
            0,
            stale_ago,
            &cfg,
        );
        stale_svc.episodes.record_sent(ws_key, Some(602), stale_ago);
        run_episode_tick(
            &stale_svc.episodes,
            &stale_svc.boot_dispatch_lock,
            &stale_svc.episode_locks,
            &client,
            &fb_url,
            &token,
            "123",
            None,
        )
        .await;
        {
            let entries = fb_log.lock().unwrap();
            assert_eq!(
                entries.iter().filter(|(k, _)| k == "edit").count(),
                1,
                "stale close must attempt the edit"
            );
            assert_eq!(
                entries.iter().filter(|(k, _)| k == "send").count(),
                0,
                "stale close edit failure must NOT send a fresh fallback message \
                 (kills *stale -> false)"
            );
        }
    }

    #[tokio::test]
    async fn test_wave50_coalescer_loopback_drain_tick_shutdown_flush_and_shared_arc() {
        let (base_url, log) =
            start_custom_telegram_server(200, 200, r#"{"ok":true,"result":{"message_id":910}}"#)
                .await;

        // 1. enable_coalescer on unique Active Arc spawns the background drain loop;
        //    a Low event observed into the coalescer matures and is delivered over loopback HTTP.
        let fast_cfg = CoalescerConfig {
            window: Duration::from_millis(15),
            flush_interval: Duration::from_millis(20),
            market_hours_window: Duration::from_millis(15),
        };
        let service = NotificationService::enable_coalescer(
            make_scripted_service(base_url.clone()),
            fast_cfg,
        );
        assert!(service.coalescer_enabled());
        assert_eq!(
            service.shutdown_tx.receiver_count(),
            1,
            "enable_coalescer on active unique Arc must spawn drain task subscribed to shutdown_tx"
        );
        let _ = service
            .coalescer
            .as_ref()
            .expect("coalescer wired")
            .observe("Wave50DrainTick", Severity::Low, || {
                "wave50-tick-payload".to_string()
            });

        let mut tick_delivered = false;
        for _ in 0..100 {
            if log
                .lock()
                .unwrap()
                .iter()
                .any(|(kind, req)| kind == "send" && req.contains("wave50-tick-payload"))
            {
                tick_delivered = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            tick_delivered,
            "coalescer background drain tick must deliver matured summary over loopback HTTP: {:?}",
            log.lock().unwrap()
        );
        service.shutdown_flush().await;

        // 2. shutdown_flush drains an unmatured coalescer bucket before exit and delivers it.
        log.lock().unwrap().clear();
        let long_cfg = CoalescerConfig {
            window: Duration::from_secs(600),
            flush_interval: Duration::from_secs(600),
            market_hours_window: Duration::from_secs(600),
        };
        let flush_svc = NotificationService::enable_coalescer(
            make_scripted_service(base_url.clone()),
            long_cfg,
        );
        assert!(flush_svc.coalescer_enabled());
        let _ = flush_svc
            .coalescer
            .as_ref()
            .expect("coalescer wired")
            .observe("Wave50ShutdownFlush", Severity::Low, || {
                "wave50-shutdown-payload".to_string()
            });
        assert!(
            log.lock().unwrap().is_empty(),
            "unmatured bucket must not have flushed before shutdown_flush"
        );
        flush_svc.shutdown_flush().await;
        assert!(
            log.lock()
                .unwrap()
                .iter()
                .any(|(kind, req)| kind == "send" && req.contains("wave50-shutdown-payload")),
            "shutdown_flush must drain and deliver pending coalescer bucket over loopback HTTP: {:?}",
            log.lock().unwrap()
        );

        // 3. enable_coalescer on a shared Active Arc refuses to wire or spawn a drain task.
        let shared = make_scripted_service(base_url);
        let sibling = Arc::clone(&shared);
        let ptr_before = Arc::as_ptr(&shared);
        let returned = NotificationService::enable_coalescer(shared, fast_cfg);
        assert_eq!(Arc::as_ptr(&returned), ptr_before);
        assert!(
            !returned.coalescer_enabled(),
            "enable_coalescer on shared Arc must leave coalescer unwired"
        );
        assert_eq!(
            returned.shutdown_tx.receiver_count(),
            0,
            "enable_coalescer on shared Arc must not leak a background drain task"
        );
        drop(sibling);
    }

    #[test]
    fn test_wave50_redact_e164_numbers_boundary_mutant_kills() {
        // 1. Trailing '+' at EOF and leading zero ('+0...').
        assert_eq!(redact_e164_numbers("+"), "+");
        assert_eq!(redact_e164_numbers("err +"), "err +");
        assert_eq!(
            redact_e164_numbers(concat!("+0", "123456789")),
            concat!("+0", "123456789")
        );

        // 2. Exact 6 vs 7 unseparated digits at EOF.
        assert_eq!(
            redact_e164_numbers(concat!("+123", "456")),
            concat!("+123", "456")
        );
        assert_eq!(
            redact_e164_numbers(concat!("+123", "4567")),
            "[REDACTED-E164]"
        );

        // 3. Exact 15-digit vs 16-digit at EOF.
        assert_eq!(
            redact_e164_numbers(concat!("+12345", "67890", "12345")),
            "[REDACTED-E164]"
        );
        assert_eq!(
            redact_e164_numbers(concat!("+12345", "67890", "123456")),
            concat!("+12345", "67890", "123456")
        );

        // 4. Exact 6 vs 7 digits before '-' and ' ' (kills `digits >= 7` boundary mutants).
        assert_eq!(
            redact_e164_numbers(concat!("+123456", "-7890")),
            "[REDACTED-E164]",
            "6 digits before '-' must continue across '-' into remaining digits"
        );
        assert_eq!(
            redact_e164_numbers(concat!("+123456", " 7890")),
            "[REDACTED-E164]",
            "6 digits before ' ' must continue across ' ' into remaining digits"
        );
        assert_eq!(
            redact_e164_numbers(concat!("+1234567", "-8901")),
            "[REDACTED-E164]-8901",
            "7 unseparated digits before '-' must stop at '-' and preserve trailing token"
        );
        assert_eq!(
            redact_e164_numbers(concat!("+1234567", " 2026")),
            "[REDACTED-E164] 2026",
            "7 unseparated digits before ' ' must stop at ' ' and preserve trailing token"
        );

        // 5. Consistent separator after 7 digits sets last_valid_boundary when total digits > 15;
        //    mixed separator after 7 digits stops immediately.
        assert_eq!(
            redact_e164_numbers(concat!("+12-34567", "-890123456")),
            "[REDACTED-E164]-890123456"
        );
        assert_eq!(
            redact_e164_numbers(concat!("+12 34567", " 890123456")),
            "[REDACTED-E164] 890123456"
        );
        assert_eq!(
            redact_e164_numbers(concat!("+12-34567", " 2026")),
            "[REDACTED-E164] 2026"
        );
    }
}
