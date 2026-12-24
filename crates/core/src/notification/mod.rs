//! Notification module — Telegram + SNS SMS.
//!
//! ONE source (AWS SSM), ONE code path, everywhere.
//! Reads credentials from SSM Parameter Store, sends fire-and-forget
//! alerts via Telegram Bot API (all events) and AWS SNS SMS
//! (Critical/High events only, when `sns_enabled`).
//!
//! # Boot Sequence Position
//! Config → Logging → **Notification** → Auth → QuestDB → ...
//!
//! # Usage
//! ```ignore
//! let notifier = NotificationService::initialize(&config.notification).await;
//! notifier.notify(NotificationEvent::StartupComplete {
//!     mode: "LIVE",
//!     spot_1m_enabled: true,
//!     spot_1m_indices: 4,
//!     chain_1m_enabled: true,
//!     chain_1m_underlyings: 3,
//! });
//! ```

pub mod coalescer;
mod data_plan;
pub mod episode;
pub mod events;
pub mod feed_badge;
pub mod position_check;
pub mod service;
pub mod source_badge;
mod strict_init_retry;
pub mod summary_writer;
pub(crate) mod urgent_redelivery;

pub use coalescer::{
    BucketKey, CoalesceDecision, CoalescerConfig, DEFAULT_FLUSH_INTERVAL_SECS, DEFAULT_WINDOW_SECS,
    DrainedSummary, MAX_SAMPLES_PER_BUCKET, TelegramCoalescer,
};
pub use episode::{
    EpisodeAction, EpisodeConfig, EpisodeFamily, EpisodeKey, EpisodePhase, EpisodeRegistry,
    EpisodeRole, EpisodeState,
};
pub use events::{NotificationEvent, Severity};
pub use position_check::PositionCheckTimes;
pub use service::NotificationService;
