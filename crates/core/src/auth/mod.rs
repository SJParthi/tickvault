//! Authentication & token management for Dhan API.
//!
//! # Boot Chain Position
//!
//! `Config → ★ Auth ★ → WebSocket → Parse → Route`
//!
//! # Modules
//!
//! - [`data_plan_validity`] — days left on the Dhan data plan (gauge, one
//!   coded warning a day near the end, and the readings behind the owner's
//!   one phone message a day)
//! - [`dhan_token_publisher`] — Publishes the minted Dhan token to SSM so peer
//!   consumers READ it instead of minting (Dhan allows ONE active token per
//!   account; a second minter would invalidate ours). Operator 2026-08-08.
//! - [`secret_manager`] — Fetches credentials from AWS SSM Parameter Store
//! - [`totp_generator`] — Generates TOTP codes for 2FA
//! - [`token_manager`] — JWT lifecycle with O(1) arc-swap reads and renewal
//! - [`token_health_gauge`] — Live 15s token-health gauge poller (AUTH-GAP-05;
//!   re-homed to the Dhan REST-only stack 2026-07-14, GAP-06)
//! - [`types`] — Authentication types (TokenState, DhanCredentials, API structs)
//!
//! # Usage
//!
//! ```ignore
//! // At startup (boot chain):
//! let token_manager = TokenManager::initialize(
//!     &config.dhan, &config.token, &config.network,
//! ).await?;
//!
//! // Hand token handle to downstream consumers:
//! let token_handle = token_manager.token_handle();
//!
//! // Spawn background renewal task:
//! let _renewal_task = token_manager.spawn_renewal_task();
//!
//! // In WebSocket client or REST caller (O(1) read):
//! let guard = token_handle.load();
//! let token = guard.as_ref().as_ref().expect("token must exist"); // APPROVED: doc example
//! let auth_header = token.access_token().expose_secret();
//! ```

pub mod data_plan_validity;
pub mod dhan_token_publisher;
pub mod mid_session_watchdog;
pub mod secret_manager;
pub mod token_cache;
pub mod token_health_gauge;
mod token_install_record;
pub mod token_manager;
pub mod totp_generator;
pub mod types;

// Dead-code batch 2 (2026-07-18): `FastCacheResult` re-export DELETED with
// the fast-boot cache arm (zero production callers since PR-C2).
pub use data_plan_validity::data_plan_detail;
pub use token_manager::{TokenHandle, TokenManager};
pub use types::{DhanCredentials, QuestDbCredentials, TelegramCredentials, TokenState};
