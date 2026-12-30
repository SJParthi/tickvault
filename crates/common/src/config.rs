//! Configuration structs deserialized from `config/base.toml`.
//!
//! Every runtime value that might differ between environments lives here.
//! Secrets are NEVER in config — they come from AWS SSM Parameter Store.

use anyhow::{Result, bail};
use chrono::NaiveTime;
use serde::Deserialize;

use crate::constants::{
    DHAN_DATA_API_DEFAULT_TARGET_RPS, DHAN_DATA_API_RPS_CEILING, DHAN_DATA_API_RPS_FLOOR,
    SEBI_MAX_ORDERS_PER_SECOND,
};
use crate::trading_calendar::TradingCalendar;

/// Root application configuration.
// D2b: `Clone` so the runtime Dhan-lane cold-start can capture an owned
// `Arc<ApplicationConfig>` snapshot at boot (the supervisor outlives `main()`'s
// owned `config` borrow). Config is loaded ONCE from figment; the clone is a
// deep copy of immutable boot config — no env re-parse, no drift.
#[derive(Debug, Clone, Deserialize)]
pub struct ApplicationConfig {
    pub trading: TradingConfig,
    pub dhan: DhanConfig,
    pub questdb: QuestDbConfig,
    // `valkey: ValkeyConfig` field DELETED in #O4 (2026-05-24).
    // `prometheus: PrometheusConfig` field DELETED in #O5 (2026-05-30) — Prometheus container removed in #O3; the /metrics exporter (observability.rs, port 9091) is independent and stays for CloudWatch.
    pub network: NetworkConfig,
    pub token: TokenConfig,
    pub risk: RiskConfig,
    pub logging: LoggingConfig,
    pub instrument: InstrumentConfig,
    pub api: ApiConfig,
    // PR-C3 (2026-07-14): the `subscription` field (SubscriptionConfig /
    // SubscriptionScope) was DELETED with the Dhan instrument-download +
    // subscription chain (operator retirement directive 2026-07-13,
    // scope-lock amendment §B item 2). Groww's watch set is built from its
    // own master; there is no Dhan WS subscription to configure.
    #[serde(default)]
    pub notification: NotificationConfig,
    #[serde(default)]
    pub observability: ObservabilityConfig,
    #[serde(default)]
    pub historical: HistoricalDataConfig,
    #[serde(default)]
    pub strategy: StrategyConfig,
    #[serde(default)]
    pub index_constituency: IndexConstituencyConfig,
    #[serde(default)]
    pub greeks: GreeksConfig,
    #[serde(default)]
    pub infrastructure: InfrastructureConfig,
    #[serde(default)]
    pub partition_retention: PartitionRetentionConfig,
    // PR #2 (2026-05-18): `movers: MoversConfig` retired alongside the
    // deleted movers pipeline. The [movers] section in base.toml was
    // also removed.
    /// Wave 1 C9 feature flags — operator-flippable rollback toggles.
    /// 14 flags spanning Wave 1, Wave 2 and Wave 3 items.
    #[serde(default)]
    pub features: FeaturesConfig,
    /// Wave-5 in-memory store §K-L8 (PR #504c) — runtime-tunable
    /// timeframe list driving the in-memory `CascadeFanout`. Default
    /// is the 21-TF set per L6 (drops 1s/3s/5s/10s/15s/30s seconds
    /// engines per L7).
    #[serde(default)]
    pub engine: EngineConfig,
    // `[in_mem]` section REMOVED 2026-07-19 (dead-code cleanup — BATCH-5):
    // its sole content was `[in_mem.tick_storage].per_instrument_capacity`,
    // which fed the `TickStorage` store that was retired with the PrevDayCache/
    // TickStorage removal. No production reader remained.
    /// Pluggable market-data feed selection (Groww second-feed scope,
    /// operator lock 2026-06-19 — see
    /// `.claude/rules/project/groww-second-feed-scope-2026-06-19.md`).
    /// `[feeds]` toggles which feed providers spawn at boot: Dhan
    /// (feed #1, default ON, unchanged) and Groww (feed #2, default
    /// OFF). A missing `[feeds]` section keeps today's Dhan-only
    /// behaviour byte-identical.
    #[serde(default)]
    pub feeds: FeedsConfig,
    /// `[scoreboard]` — dual-feed daily scoreboard (operator directive
    /// 2026-07-10: run Dhan + Groww live for a month, everything tracked,
    /// captured, blame-attributed). Aggregation-only in PR-A (reads
    /// existing tables), so `enabled` defaults ON — safe-on; flipping it
    /// off is the whole-subsystem rollback switch (B12).
    #[serde(default)]
    pub scoreboard: ScoreboardConfig,
    /// `[oms_reconcile]` — scheduled OMS order-book reconciliation loop
    /// (2026-07-14): a timer arm in the trading pipeline periodically calls
    /// `reconcile()` so OMS state converges with the Dhan order book.
    /// Absent section ⇒ DISABLED (fail-safe default off).
    #[serde(default)]
    pub oms_reconcile: OmsReconcileConfig,
    /// `[dhan_data_api]` — shared Dhan Data-API REST pacing (operator
    /// pacing directive 2026-07-14): the process-wide token-bucket limiter
    /// every per-minute Dhan Data-API REST fire passes through (spot-1m
    /// fires + ladder re-polls + the 15:33:30 sweep + the #1524 diagnostic
    /// probes + the option-chain fires). Absent section ⇒ the directed
    /// 3 rps default. Dhan-ONLY.
    #[serde(default)]
    pub dhan_data_api: DhanDataApiConfig,
    /// `[depth_unsubscribe_probe]` — the operator-armed, one-shot, two-armed
    /// unsubscribe probe (scope lock, 2026-09-12).
    ///
    /// DEFAULT OFF, and an absent section means off. A run EMPTIES one
    /// depth-200 socket for about a minute and stalls the per-minute depth
    /// steering for the length of the measurement; neither is something a
    /// default build should ever do. Flipping the DEFAULT needs a fresh
    /// dated operator quote in the scope lock, never a config edit alone.
    #[serde(default)]
    pub depth_unsubscribe_probe: DepthUnsubscribeProbeConfig,
    /// `[depth_storage]` — where depth rows are written (plan item 49e
    /// step 3). DEFAULT OFF: an absent section keeps one row per level in
    /// `market_depth`. Turning it on is the operator step (step 4).
    #[serde(default)]
    pub depth_storage: DepthStorageConfig,
    /// `[raw_only_tables]` — which tables stop being stored a second time
    /// beside the raw recording (owner Quote 68 step 5). DEFAULT: none.
    #[serde(default)]
    pub raw_only_tables: RawOnlyTablesConfig,
    /// `[tick_storage]` — which ILP encoder writes tick rows (plan ITEM DT,
    /// owner 2026-10-30). DEFAULT OFF: an absent section keeps the
    /// questdb-rs library encoder and sender.
    #[serde(default)]
    pub tick_storage: TickStorageConfig,
    // `[top_volume]` (the boards' spill tier, 2026-10-13) REMOVED 2026-10-22
    // (plan item 62, operator Quote 34) with the top_volume writer. An old
    // config file that still carries the section is ignored, never refused.
    /// `[groww_option_chain_1m]` — Groww per-minute option-chain REST leg
    /// `[tf_consistency]` — daily timeframe-consistency verifier (operator
    /// directive 2026-07-13: *"how will you guarantee that all our defined
    /// timeframes internally are correct"*). At 15:40 IST every trading day,
    /// recompute every sealed higher-TF candle (2m..4h, both feeds) from its
    /// stored `candles_1m` constituents and compare exactly; findings land
    /// in `tf_consistency_audit` + one Telegram summary. Cold path only.
    /// Absent section ⇒ DISABLED (fail-safe default off).
    #[serde(default)]
    pub tf_consistency: TfConsistencyConfig,
    /// `[rest_candle_fold]` — REST-era multi-TF candle derivation (operator
    /// directive 2026-07-16: *"why the fuck remaining candles 1m till 1day
    /// is not yet generated and populated — resolve these"*). Folds
    /// persist-confirmed `spot_1m_rest` 1m bars into all 21 `candles_*`
    /// timeframes via the shared seal-writer channel, with a boot catch-up
    /// over the last `catchup_days` of stored bars. Cold path only. Absent
    /// section ⇒ DISABLED (fail-safe default off); `config/base.toml` opts
    /// in.
    #[serde(default)]
    pub rest_candle_fold: RestCandleFoldConfig,
    /// `[market_ram_store]` — RAM residency stores (operator directive
    /// 2026-07-16: *"how can i believe you that you have all these already
    /// available in our in-memory app RAM — especially for the current day
    /// and even in the future last one month data should be entirely in
    /// memory app RAM"*): the month-deep spot bar rings (fed by the
    /// rest_candle_fold emit path — zero new QuestDB reads) + the
    /// current-day chain minute ring (fed by the chain legs' publish path,
    /// rehydrated at boot from `option_chain_1m`). Cold path only. Absent
    /// section ⇒ DISABLED (fail-safe default off); `config/base.toml` opts
    /// in. RAMSTORE-01 runbook:
    /// `.claude/rules/project/ram-store-error-codes.md`.
    #[serde(default)]
    pub market_ram_store: MarketRamStoreConfig,
    /// `[order_runtime]` — the dry-run ORDER RUNTIME (cluster A, operator
    /// directive 2026-07-14 — `.claude/plans/active-plan-order-runtime-dryrun.md`):
    /// one supervised single-owner task owning OMS (dry_run hard-true) +
    /// RiskEngine, spawned ONLY from the dhan_rest_stack (dhan-OFF arm),
    /// consuming order-update events + Groww marks, with the next-mark paper
    /// filler, the local reconcile invariant, and the once-daily paper
    /// self-test. Absent section ⇒ DISABLED — byte-identical dormant boot
    /// (discard drain, no WAL capture). `config/base.toml` opts in.
    #[serde(default)]
    pub order_runtime: OrderRuntimeConfig,
    /// `[dhan_order_push]` — 🔷 DHAN order-update WS paper-mode push channel
    /// (operator directive 2026-07-16, governance on PR #1597 —
    /// `.claude/plans/active-plan-dhan-order-update-rewire.md`): when
    /// enabled, the dhan_rest_stack re-wires the dormant order-update WS
    /// module RECEIVE-ONLY (notifier `None` per the Dhan noise lock) and a
    /// supervised consumer records each order event as an `order_audit` row
    /// `feed='dhan'`/`mode='paper'`. No live orders; `dry_run` untouched.
    /// Absent section ⇒ DISABLED (fail-safe default off).
    #[serde(default)]
    pub dhan_order_push: DhanOrderPushConfig,
    /// `[order_update_events]` — full-fidelity order/position push-event
    /// capture into `order_update_events` / `position_update_events`
    /// (ORDER-EVT-01; additive forensic lane beside the lossy
    /// `order_audit` lane). Absent section ⇒ DISABLED (fail-safe default
    /// off); `config/base.toml` opts in.
    #[serde(default)]
    pub order_update_events: OrderUpdateEventsConfig,
    /// Per-leg option P&L capture (dry-run forensics; default OFF).
    #[serde(default)]
    pub order_leg_pnl: OrderLegPnlConfig,
    /// `[groww_universe]` — process-global daily Groww watch-set +
    /// `[dhan_universe]` — the daily Dhan instrument-master + NSE India
    /// index-constituent download and ISIN join (operator directive
    /// 2026-08-11, reversing Q3 of the 2026-07-13 amendment; recorded
    /// verbatim in `websocket-connection-scope-lock.md`). Once per IST day it
    /// fetches the Dhan detailed master and the niftyindices constituent
    /// lists, joins them on ISIN per §31.1, and writes the resolved mapping.
    /// Absent section ⇒ DISABLED (fail-safe default off); `config/base.toml`
    /// opts in.
    #[serde(default)]
    pub dhan_universe: DhanUniverseConfig,
    /// `[dhan_feed]` — how the live main feed reads Dhan's Last Trade Time
    /// (scope lock 2026-11-20, "DHAN TRADE TIME SENT AS UTC"). Absent
    /// section ⇒ the default `act`.
    #[serde(default)]
    pub dhan_feed: DhanFeedConfig,
    /// `[dhan_margin_gate]` — 🔷 DHAN pre-trade margin gate (operator
    /// directive 2026-07-14, relayed via the coordinator session — the
    /// Funds & Margin surface runs as its own dedicated build; umbrella
    /// plan cluster E2). Code-ready DEFAULT-OFF: even with
    /// `enabled = true` the REST legs stay dark until the code-change
    /// master lock `DHAN_MARGIN_GATE_REST_ALLOWED` (constants.rs) flips
    /// with a fresh dated operator quote. Absent section ⇒ DISABLED
    /// (fail-safe default off).
    #[serde(default)]
    pub dhan_margin_gate: DhanMarginGateConfig,
    /// `[exit_orders]` — 🔷 DHAN exit-order execution layer (Cluster B,
    /// 2026-07-14; `.claude/rules/project/dhan-exit-order-lockout-2026-07-14.md`).
    /// LOCK #1 of the 4-lock OFF switch: default OFF; absent section =
    /// disabled (fail-safe). The app-crate dispatcher drops every
    /// `ExitCommand` while disabled; enabling activates DRY-RUN PAPER
    /// behavior only (the engine's hardcoded `dry_run` blocks live POSTs).
    #[serde(default)]
    pub exit_orders: ExitOrdersConfig,
    /// `[raw_frame_archive]` — raw WAL segments copied to the cold S3 bucket
    /// and verified before any local delete (plan item 45e-1, operator Quotes
    /// 27 + 28, 2026-09-29). Absent section ⇒ the upload IS required (fail
    /// closed: the safe direction is keeping capture on disk).
    #[serde(default)]
    pub raw_frame_archive: RawFrameArchiveConfig,
    /// `[memory_watchdog]` — the memory action ladder (plan item 4). Absent
    /// section ⇒ `mode = "off"`: no memory poll, nothing acts.
    #[serde(default)]
    pub memory_watchdog: MemoryWatchdogConfig,
    /// `[task_heartbeat]` — what a background task that misses its
    /// heartbeats gets (plan item 4). Absent section ⇒ counted only.
    #[serde(default)]
    pub task_heartbeat: TaskHeartbeatConfig,
    /// `[operator_movers]` — publishing the Stocks movers universe for the
    /// operator Lambda (plan PR MV, 2026-11-06). Absent section ⇒ ON: the
    /// publisher only writes one read-only S3 object; turning it off makes
    /// the portal fall back to the slower box path.
    #[serde(default)]
    pub operator_movers: OperatorMoversConfig,
    /// `[live_fill]` — the live PAPER fill chain (plan item LF-6b): live ticks
    /// → strategy candles → the approved brutex strategy engine → a paper
    /// order on the dry-run OMS with the worst-case fill. Absent section ⇒
    /// OFF. Even when on, the chain idles until an approved brutex strategy
    /// crate exists (`live_fill::select_engine` returns `None` today).
    #[serde(default)]
    pub live_fill: LiveFillConfig,
    /// `[brutex_tools]` — brutex's own Greeks and strike-ladder code (owner
    /// 2026-12-24, strategy-host lock §3.1). Absent section ⇒ OFF.
    #[serde(default)]
    pub brutex_tools: BrutexToolsConfig,
    /// `[fno_ban]` — NSE's daily F&O ban list (paper trading). Absent section
    /// ⇒ everything OFF.
    #[serde(default)]
    pub fno_ban: FnoBanConfig,
    /// `[charges]` — fees on paper orders and profit after fees.
    #[serde(default)]
    pub charges: crate::charges_config::ChargesConfig,
    /// `[contract_facts]` — checks a paper entry against the day's contract
    /// file. Absent section ⇒ OFF.
    #[serde(default)]
    pub contract_facts: crate::contract_facts_config::ContractFactsConfig,
    /// `[contract_quality]` — the daily mark and holes list per instrument
    /// (report on) and the paper-entry gate that reads them (OFF).
    #[serde(default)]
    pub contract_quality: crate::contract_quality_config::ContractQualityConfig,
    /// `[expiry_settlement]` — keeps and settles paper options still held on
    /// their expiry day. Records only. Absent section ⇒ OFF.
    #[serde(default)]
    pub expiry_settlement: crate::expiry_settlement_config::ExpirySettlementConfig,
    /// `[freeze_limits]` — the exchange freeze quantity on the paper order
    /// path. Absent section ⇒ OFF.
    #[serde(default)]
    pub freeze_limits: crate::freeze_limits_config::FreezeLimitsConfig,
    /// `[market_halt]` — tells a market-wide halt from a broken feed. Absent
    /// section ⇒ OFF.
    #[serde(default)]
    pub market_halt: crate::market_halt::MarketHaltConfig,
    /// `[overnight_check]` — the morning compare with the last session's
    /// contracts and shares. Absent section ⇒ everything OFF.
    #[serde(default)]
    pub overnight_check: crate::overnight_changes::OvernightCheckConfig,
    /// `[option_chain]` — the live option chain and the morning check. Shows
    /// only, never touches an order. Absent section ⇒ OFF.
    #[serde(default)]
    pub option_chain: crate::option_chain_config::OptionChainConfig,
    /// `[price_bands]` — the exchange's price rules on paper orders. Absent
    /// section ⇒ everything OFF.
    #[serde(default)]
    pub price_bands: crate::price_bands_config::PriceBandsConfig,
    /// `[strike_rules]` — paper orders that name their contract by rule.
    /// Absent section ⇒ OFF.
    #[serde(default)]
    pub strike_rules: crate::strike_rules_config::StrikeRulesConfig,
    /// `[special_sessions]` — full weekend market days, drill days with a
    /// break, days cut short, and what a paper strategy may do on a special
    /// day. Absent section ⇒ no such day and no order rule.
    #[serde(default)]
    pub special_sessions: crate::special_days::SpecialSessionsConfig,
    /// `[trading_control]` — the owner's stop, pause and close-everything
    /// buttons (practice trading only). Absent section ⇒ OFF.
    #[serde(default)]
    pub trading_control: TradingControlConfig,
    /// `[strategy_books]` — own position book, score and stop per paper
    /// strategy, and the answer each gets about its orders. Absent ⇒ OFF.
    #[serde(default)]
    pub strategy_books: crate::strategy_books_config::StrategyBooksConfig,
    /// `[trade_diary]` — one row per paper trade and per strategy day.
    #[serde(default)]
    pub trade_diary: crate::trade_diary_config::TradeDiaryConfig,
}

/// `[brutex_tools]` — the switch for `tickvault_app::brutex_tools`.
///
/// `enabled = false` (the default, and what an absent section means) runs
/// nothing. `true` checks brutex's pinned code against known answers once at
/// boot and logs the result. Any later user of those tools reads this switch
/// too.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
pub struct BrutexToolsConfig {
    /// Use brutex's shared tools.
    #[serde(default)]
    pub enabled: bool,
}

/// `[fno_ban]` — NSE's daily F&O ban list: read it, save it, show it, and
/// (behind its own switch) refuse NEW paper entries in a banned stock's
/// futures and options. Exits and index contracts are never refused by a
/// listed stock. See the app crate's `fno_ban`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct FnoBanConfig {
    /// Run the daily job: read `data/instrument-cache/fo_secban_DDMMYYYY.csv`
    /// if someone put it there, check it, save the day's record. Read-only.
    /// Default off.
    #[serde(default)]
    pub enabled: bool,
    /// Also download the file from [`Self::base_url`] (no-REST rule section
    /// 12.17, 2026-12-24). Default off, on in `config/base.toml`.
    #[serde(default)]
    pub fetch: bool,
    /// Refuse new paper entries on the list (and while it is not known).
    /// Changes what a paper order does, so default off.
    #[serde(default)]
    pub block_new_entries: bool,
    /// Folder of NSE's dated files (https only).
    #[serde(default = "default_fno_ban_base_url")]
    pub base_url: String,
    /// NSE name → the name today's contract file uses, for a name the two
    /// spell differently. Empty by default; nothing is guessed.
    #[serde(default)]
    pub aliases: std::collections::BTreeMap<String, String>,
}

fn default_fno_ban_base_url() -> String {
    crate::fno_ban_list::FNO_BAN_LIST_BASE_URL.to_owned()
}

impl Default for FnoBanConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            fetch: false,
            block_new_entries: false,
            base_url: default_fno_ban_base_url(),
            aliases: std::collections::BTreeMap::new(),
        }
    }
}

impl FnoBanConfig {
    /// Whether the daily job must run: any of the three switches needs it, so
    /// blocking can never be on with nothing loading the list. O(1).
    #[must_use]
    pub const fn job_needed(&self) -> bool {
        self.enabled || self.fetch || self.block_new_entries
    }
}

/// `[trading_control]` — the owner's trading buttons
/// (`tickvault_common::owner_control`). OFF: every button is refused and no
/// paper order changes. ON: the saved stop and pauses are read at boot and
/// refuse new paper entries; exits always pass.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
pub struct TradingControlConfig {
    #[serde(default)]
    pub enabled: bool,
}

/// `[live_fill]` — the live paper fill chain (plan item LF-6b, owner rules of
/// 2026-11-12: a late price skips the order, a partial fill's remainder is
/// cancelled, 60 s fill window, worst-case fill priced per second). PAPER
/// ONLY: the chain sends to the dry-run OMS and never to a broker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct LiveFillConfig {
    /// Master switch. Default OFF. Needs `[order_runtime] enabled`.
    #[serde(default)]
    pub enabled: bool,
    /// Ticks the drain may queue for the chain thread before the tap drops
    /// (counted). Range 1,024..=1,048,576.
    #[serde(default = "default_live_fill_tap_capacity")]
    pub tap_capacity: usize,
    /// How long after a candle's end the chain waits for its final price
    /// before deciding, ms. Range 100..=10,000.
    #[serde(default = "default_live_fill_wait_ms")]
    pub wait_ms: u64,
    /// The same wait for the first candle of each size that opens at 09:15:00,
    /// ms. Range `wait_ms..=30,000`.
    #[serde(default = "default_live_fill_open_wait_ms")]
    pub open_wait_ms: u64,
    /// Marketable-limit band, basis points. Range 1..=9,999.
    #[serde(default = "default_live_fill_band_bps")]
    pub band_bps: u32,
    /// Our share of a second's traded volume in the worst-case fill, basis
    /// points. Range 1..=10,000.
    #[serde(default = "default_live_fill_participation_bps")]
    pub participation_bps: u32,
    /// The fill window, seconds after the decision (owner rule: 60). The rest
    /// is cancelled. Range 1..=600.
    #[serde(default = "default_live_fill_max_fill_seconds")]
    pub max_fill_seconds: u32,
    /// Bounded event and paper-command channel capacity. Range 64..=65,536.
    #[serde(default = "default_live_fill_event_channel_capacity")]
    pub event_channel_capacity: usize,
    /// Run a recipe on its own session: candles cut from 09:15:00, the
    /// candle-end and clock bells, and its square-off time
    /// (`live_fill::session_bells`). Default OFF: such a recipe is refused.
    #[serde(default)]
    pub session_bells: bool,
    /// Refuse a NEW entry whose fill window does not end before its own
    /// contract stops trading (15:30 for an index option on its expiry day),
    /// or whose closing time is not known. Exits are never refused. Default
    /// OFF: it changes which paper orders are placed.
    #[serde(default)]
    pub contract_close_gate: bool,
    /// `[live_fill.exit_watch]` — paper stops, targets, trailing, time and
    /// square-off exits that are sent again until filled. Absent ⇒ OFF.
    #[serde(default)]
    pub exit_watch: LiveFillExitWatchConfig,
    /// After a restart with a paper trade open: hand the restored book to the
    /// chain, take no new entry until it matches today's order rows, and
    /// close a held trade whose stop or target was passed. Default OFF.
    #[serde(default)]
    pub restart_safe: bool,
    /// Warm the strategy with stored history before 09:00 and refuse new
    /// entries (`not_warm`) for every instrument that is not ready. Exits
    /// always pass. Default OFF.
    #[serde(default)]
    pub require_warm_history: bool,
    /// Refuse new entries (`indicator_state_dirty`) on an instrument once a
    /// candle built from missing or late ticks reached the strategy today.
    /// Exits always pass. Default OFF.
    #[serde(default)]
    pub refuse_dirty_indicator_state: bool,
    /// A NEW entry in an option is refused (`option_price_not_updating`) when
    /// no packet of it arrived for longer than this, seconds. Exits always
    /// pass. ALWAYS ON (owner, 2026-12-24): there is no switch, a missing key
    /// reads 5 and 0 is refused at boot. Range 1..=10.
    #[serde(default = "default_live_fill_option_entry_max_quiet_secs")]
    pub option_entry_max_quiet_secs: u32,
    /// The same check's second half: the option's packets must have come for
    /// at least this long with no longer silence, seconds. Range
    /// `2 * option_entry_max_quiet_secs..=60`.
    #[serde(default = "default_live_fill_option_entry_steady_secs")]
    pub option_entry_steady_secs: u32,
}

/// `[live_fill.exit_watch]` — the paper chain's exit watch. OFF by default:
/// the owner's 2026-11-12 rules cancel an unfilled remainder after 60 s, so
/// sending it again needs his dated words first. PAPER ONLY.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct LiveFillExitWatchConfig {
    /// Master switch. Default OFF.
    #[serde(default)]
    pub enabled: bool,
    /// How long one exit order keeps filling before its rest is priced again
    /// from the newest trade, seconds. Range 5..=600 and, when enabled, at
    /// most `max_fill_seconds`. After a window that filled no whole lot for
    /// want of volume the next one runs `max_fill_seconds`; none runs past
    /// the last exit second.
    #[serde(default = "default_exit_watch_window_secs")]
    pub window_secs: u32,
    /// When every position still open is squared off, IST seconds of day.
    /// Default 54,600 = 15:10:00, brutex's own square-off.
    #[serde(default = "default_exit_watch_square_off")]
    pub square_off_secs_of_day_ist: u32,
    /// The last second an exit may be sent, IST seconds of day; what is
    /// still open then is written down as not closed. Default 55,800 =
    /// 15:30:00. After the square-off, at most 15:30:00.
    #[serde(default = "default_exit_watch_last_exit")]
    pub last_exit_secs_of_day_ist: u32,
    /// Refuse an entry that neither carries a stop nor has one in its recipe.
    /// Default ON.
    #[serde(default = "default_exit_watch_require_stop")]
    pub require_stop: bool,
    /// An exit still owed after this many seconds is reported once. Range
    /// 5..=3,600.
    #[serde(default = "default_exit_watch_stuck_secs")]
    pub stuck_secs: u32,
}

const fn default_exit_watch_window_secs() -> u32 {
    15
}
const fn default_exit_watch_square_off() -> u32 {
    54_600
}
/// 15:30:00 IST, the strategy session close.
const EXIT_WATCH_LAST_EXIT_CEILING_SECS: u32 = 55_800;
/// 09:15:00 IST.
const EXIT_WATCH_SQUARE_OFF_FLOOR_SECS: u32 = 33_300;
const fn default_exit_watch_last_exit() -> u32 {
    EXIT_WATCH_LAST_EXIT_CEILING_SECS
}
const fn default_exit_watch_require_stop() -> bool {
    true
}
const fn default_exit_watch_stuck_secs() -> u32 {
    30
}

impl Default for LiveFillExitWatchConfig {
    /// Matches the serde field defaults.
    fn default() -> Self {
        Self {
            enabled: false,
            window_secs: default_exit_watch_window_secs(),
            square_off_secs_of_day_ist: default_exit_watch_square_off(),
            last_exit_secs_of_day_ist: default_exit_watch_last_exit(),
            require_stop: default_exit_watch_require_stop(),
            stuck_secs: default_exit_watch_stuck_secs(),
        }
    }
}

impl LiveFillExitWatchConfig {
    /// Bounds check against the chain's own fill window, run at boot whether
    /// or not the watch is on. O(1).
    ///
    /// # Errors
    /// The first field out of range, named.
    pub fn validate(&self, max_fill_seconds: u32) -> Result<()> {
        if !(5..=LIVE_FILL_MAX_FILL_SECONDS_CEILING).contains(&self.window_secs)
            || (self.enabled && self.window_secs > max_fill_seconds)
        {
            bail!(
                "live_fill.exit_watch.window_secs ({}) must be in [5, max_fill_seconds ({max_fill_seconds})]",
                self.window_secs
            );
        }
        if self.square_off_secs_of_day_ist <= EXIT_WATCH_SQUARE_OFF_FLOOR_SECS
            || self.square_off_secs_of_day_ist >= self.last_exit_secs_of_day_ist
            || self.last_exit_secs_of_day_ist > EXIT_WATCH_LAST_EXIT_CEILING_SECS
        {
            bail!(
                "live_fill.exit_watch: 09:15 < square_off_secs_of_day_ist ({}) < \
                 last_exit_secs_of_day_ist ({}) <= 15:30 must hold",
                self.square_off_secs_of_day_ist,
                self.last_exit_secs_of_day_ist
            );
        }
        if !(5..=3_600).contains(&self.stuck_secs) {
            bail!(
                "live_fill.exit_watch.stuck_secs ({}) must be in [5, 3600]",
                self.stuck_secs
            );
        }
        Ok(())
    }
}

const fn default_live_fill_tap_capacity() -> usize {
    65_536
}
const fn default_live_fill_wait_ms() -> u64 {
    1_000
}
const fn default_live_fill_open_wait_ms() -> u64 {
    1_000
}
const fn default_live_fill_band_bps() -> u32 {
    1_000
}
const fn default_live_fill_participation_bps() -> u32 {
    2_500
}
/// The highest `[live_fill] max_fill_seconds` the config accepts. The daily
/// report (`live_fill_report`) bounds a stored value by the same figure, so a
/// hand-edited row cannot size an allocation past it.
pub const LIVE_FILL_MAX_FILL_SECONDS_CEILING: u32 = 600;

const fn default_live_fill_max_fill_seconds() -> u32 {
    60
}
const fn default_live_fill_event_channel_capacity() -> usize {
    4_096
}
const fn default_live_fill_option_entry_max_quiet_secs() -> u32 {
    5
}
const fn default_live_fill_option_entry_steady_secs() -> u32 {
    10
}

impl Default for LiveFillConfig {
    /// Matches the serde field defaults: an empty `[live_fill]` section and an
    /// absent one read the same.
    fn default() -> Self {
        Self {
            enabled: false,
            tap_capacity: default_live_fill_tap_capacity(),
            wait_ms: default_live_fill_wait_ms(),
            open_wait_ms: default_live_fill_open_wait_ms(),
            band_bps: default_live_fill_band_bps(),
            participation_bps: default_live_fill_participation_bps(),
            max_fill_seconds: default_live_fill_max_fill_seconds(),
            event_channel_capacity: default_live_fill_event_channel_capacity(),
            session_bells: false,
            contract_close_gate: false,
            exit_watch: LiveFillExitWatchConfig::default(),
            restart_safe: false,
            require_warm_history: false,
            refuse_dirty_indicator_state: false,
            option_entry_max_quiet_secs: default_live_fill_option_entry_max_quiet_secs(),
            option_entry_steady_secs: default_live_fill_option_entry_steady_secs(),
        }
    }
}

impl LiveFillConfig {
    /// Bounds check, run at boot whether or not the chain is enabled (a bad
    /// value is refused before anyone turns it on). O(1).
    ///
    /// # Errors
    /// The first field out of range, named.
    pub fn validate(&self) -> Result<()> {
        if !(1_024..=1_048_576).contains(&self.tap_capacity) {
            bail!(
                "live_fill.tap_capacity ({}) must be in [1024, 1048576]",
                self.tap_capacity
            );
        }
        if !(100..=10_000).contains(&self.wait_ms) {
            bail!(
                "live_fill.wait_ms ({}) must be in [100, 10000]",
                self.wait_ms
            );
        }
        if self.open_wait_ms < self.wait_ms || self.open_wait_ms > 30_000 {
            bail!(
                "live_fill.open_wait_ms ({}) must be in [wait_ms ({}), 30000]",
                self.open_wait_ms,
                self.wait_ms
            );
        }
        if !(1..=9_999).contains(&self.band_bps) {
            bail!(
                "live_fill.band_bps ({}) must be in [1, 9999]",
                self.band_bps
            );
        }
        if !(1..=10_000).contains(&self.participation_bps) {
            bail!(
                "live_fill.participation_bps ({}) must be in [1, 10000]",
                self.participation_bps
            );
        }
        if !(1..=LIVE_FILL_MAX_FILL_SECONDS_CEILING).contains(&self.max_fill_seconds) {
            bail!(
                "live_fill.max_fill_seconds ({}) must be in [1, {LIVE_FILL_MAX_FILL_SECONDS_CEILING}]",
                self.max_fill_seconds
            );
        }
        if !(64..=65_536).contains(&self.event_channel_capacity) {
            bail!(
                "live_fill.event_channel_capacity ({}) must be in [64, 65536]",
                self.event_channel_capacity
            );
        }
        // 0 would switch the check off, and Dhan refreshes a slow option about
        // every 26 s at best, so a longer silence than 10 s proves nothing.
        if !(1..=10).contains(&self.option_entry_max_quiet_secs) {
            bail!(
                "live_fill.option_entry_max_quiet_secs ({}) must be in [1, 10]",
                self.option_entry_max_quiet_secs
            );
        }
        // Twice the silence: one short burst of a slow option never lasts it.
        let steady_floor = self.option_entry_max_quiet_secs * 2;
        if !(steady_floor..=60).contains(&self.option_entry_steady_secs) {
            bail!(
                "live_fill.option_entry_steady_secs ({}) must be in \
                 [2 * option_entry_max_quiet_secs ({steady_floor}), 60]",
                self.option_entry_steady_secs
            );
        }
        self.exit_watch.validate(self.max_fill_seconds)
    }
}

/// `[operator_movers]` — the movers universe publisher (plan PR MV).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct OperatorMoversConfig {
    /// Publish the universe to `s3://<live_view_bucket>/movers/universe.json`
    /// every 5 s while a portal viewer is active (heartbeat), never otherwise.
    /// Default `true`.
    #[serde(default = "default_operator_movers_publish_enabled")]
    pub publish_enabled: bool,
    /// Bucket name; empty derives `tv-<env>-live-view` from `TV_ENVIRONMENT`
    /// (no environment ⇒ not published, fail closed). A name that breaks the
    /// S3 naming rules is refused (not published).
    #[serde(default)]
    pub live_view_bucket: String,
}

const fn default_operator_movers_publish_enabled() -> bool {
    true
}

impl Default for OperatorMoversConfig {
    fn default() -> Self {
        Self {
            publish_enabled: default_operator_movers_publish_enabled(),
            live_view_bucket: String::new(),
        }
    }
}

/// What the memory watchdog does (plan item 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MemoryWatchdogMode {
    /// No memory poll. The default.
    #[default]
    Off,
    /// The ladder is evaluated and what it WOULD do is counted; nothing acts.
    Shadow,
    /// The ladder trims the heap and sends the shed signal.
    Act,
}

impl MemoryWatchdogMode {
    /// The config spelling, for logs.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Shadow => "shadow",
            Self::Act => "act",
        }
    }
}

/// `[memory_watchdog]` — the memory action ladder (plan item 4, scenario
/// #39). Percentages are of the RESOURCE-02 ceiling (the cgroup limit, else
/// the machine's RAM). The ladder never drops a received frame and never
/// stops capture; see `tickvault_storage::memory_watchdog`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct MemoryWatchdogConfig {
    /// `off` (default), `shadow` or `act`.
    #[serde(default)]
    pub mode: MemoryWatchdogMode,
    /// The `trim` rung: return free heap pages to the OS outside the session.
    #[serde(default = "default_memory_trim_pct")]
    pub trim_pct: u8,
    /// The `shed` rung: trim in session too, and empty opt-in caches.
    #[serde(default = "default_memory_shed_pct")]
    pub shed_pct: u8,
    /// The `critical` rung: the same actions, logged once per episode.
    #[serde(default = "default_memory_critical_pct")]
    pub critical_pct: u8,
    /// Points below a rung's line before the ladder leaves it.
    #[serde(default = "default_memory_hysteresis_pct")]
    pub hysteresis_pct: u8,
}

const fn default_memory_trim_pct() -> u8 {
    70
}

const fn default_memory_shed_pct() -> u8 {
    80
}

const fn default_memory_critical_pct() -> u8 {
    90
}

const fn default_memory_hysteresis_pct() -> u8 {
    5
}

impl Default for MemoryWatchdogConfig {
    fn default() -> Self {
        Self {
            mode: MemoryWatchdogMode::Off,
            trim_pct: default_memory_trim_pct(),
            shed_pct: default_memory_shed_pct(),
            critical_pct: default_memory_critical_pct(),
            hysteresis_pct: default_memory_hysteresis_pct(),
        }
    }
}

impl MemoryWatchdogConfig {
    /// Rejects a ladder whose lines are out of order or out of range:
    /// `0 < hysteresis_pct <= 10`, `hysteresis_pct < trim_pct < shed_pct <
    /// critical_pct <= 99`, and `hysteresis_pct` smaller than both gaps
    /// between rungs.
    ///
    /// # Errors
    /// Any bound above is broken.
    pub fn validate(&self) -> Result<()> {
        if self.hysteresis_pct == 0 || self.hysteresis_pct > 10 {
            bail!(
                "memory_watchdog.hysteresis_pct ({}) must be within 1..=10",
                self.hysteresis_pct
            );
        }
        if !(self.hysteresis_pct < self.trim_pct
            && self.trim_pct < self.shed_pct
            && self.shed_pct < self.critical_pct
            && self.critical_pct <= 99)
        {
            bail!(
                "memory_watchdog lines must rise strictly: hysteresis_pct ({}) < trim_pct ({}) \
                 < shed_pct ({}) < critical_pct ({}) <= 99",
                self.hysteresis_pct,
                self.trim_pct,
                self.shed_pct,
                self.critical_pct
            );
        }
        // Hostile review 2026-10-30: a band wider than the gap below a rung
        // would hold that rung while usage is under the next lower rung's
        // line too (shed held at 72% with trim 70, shed 80, hysteresis 9).
        if self.hysteresis_pct >= self.shed_pct - self.trim_pct
            || self.hysteresis_pct >= self.critical_pct - self.shed_pct
        {
            bail!(
                "memory_watchdog.hysteresis_pct ({}) must be smaller than every gap between \
                 rungs (shed_pct - trim_pct = {}, critical_pct - shed_pct = {})",
                self.hysteresis_pct,
                self.shed_pct - self.trim_pct,
                self.critical_pct - self.shed_pct
            );
        }
        Ok(())
    }
}

/// `[task_heartbeat]` — background-task heartbeats (plan item 4, scenarios
/// #57 and #58). The heartbeats are always published; this only decides
/// whether a stuck task is aborted for its supervisor to respawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
pub struct TaskHeartbeatConfig {
    /// Abort the API token reload (the one watched task safe to restart)
    /// after three missed heartbeats so its supervisor respawns it. Every other
    /// watched task is watch-only. Default `false`: counted on
    /// `tv_task_heartbeat_would_respawn_total` only.
    #[serde(default)]
    pub respawn_on_missed_beats: bool,
}

/// `[raw_frame_archive]` — the raw WAL segment upload gate (plan item 45e-1).
#[derive(Debug, Clone, Deserialize)]
pub struct RawFrameArchiveConfig {
    /// Every WAL prune pass (age, byte ceiling, 5% disk floor) deletes a
    /// segment only when a verified copy of it is recorded in the cold bucket.
    /// Default `true`. Set `false` ONLY on a box with no bucket (a dev box) —
    /// with it off, capture can be deleted with no copy anywhere.
    #[serde(default = "default_require_upload_before_prune")]
    pub require_upload_before_prune: bool,
    /// Pack WAL segments more tightly before their gzip (owner Quote 68 step
    /// 4), outside the session only. Default `false` = plain gzip, as before.
    /// Only the uploader obeys it: both forms are always readable, so turning
    /// it off again is safe and leaves the packed files as they are.
    #[serde(default)]
    pub pack_segments: bool,
}

const fn default_require_upload_before_prune() -> bool {
    true
}

impl Default for RawFrameArchiveConfig {
    fn default() -> Self {
        Self {
            require_upload_before_prune: default_require_upload_before_prune(),
            pack_segments: false,
        }
    }
}

/// `[order_runtime]` — dry-run order-runtime configuration (2026-07-14).
///
/// Fail-safe shape: every field `#[serde(default)]`-driven; an absent
/// section (or a TOML written before this PR) keeps the current dormant
/// boot byte-identical.
#[derive(Debug, Clone, Deserialize)]
pub struct OrderRuntimeConfig {
    /// Master switch. Default OFF (fail-safe) — `config/base.toml` turns it
    /// on explicitly so the machinery RUNS in prod.
    #[serde(default)]
    pub enabled: bool,
    /// Next-mark paper filler (effective only while the OMS is dry-run —
    /// a pending `PAPER-n` order fills at the next Groww mark for its sid).
    #[serde(default = "default_order_runtime_paper_fill")]
    pub paper_fill: bool,
    /// Once-daily gated end-to-end paper self-test (place → fill → P&L →
    /// close → flat), [09:20, 15:00) IST trading days, latched once per day.
    #[serde(default = "default_order_runtime_self_test")]
    pub self_test: bool,
    /// Reconcile scheduler cadence (seconds). Dry-run cycles are HONEST
    /// heartbeats ("broker reconcile SKIPPED") + the local Σfills==net_lots
    /// invariant check. Validation floor: ≥ 60.
    #[serde(default = "default_order_runtime_reconcile_interval_secs")]
    pub reconcile_interval_secs: u64,
    /// Bounded mark-forward channel capacity (the Groww per-minute REST
    /// legs → runtime; re-homed 2026-07-16 after #1581).
    /// Validation range: [256, 65536].
    #[serde(default = "default_order_runtime_mark_channel_capacity")]
    pub mark_channel_capacity: usize,
    /// Connect-only TLS pre-warm of the order REST host at 09:14 IST on
    /// trading days (owner card 2026-11-13, `no-rest-except-live-feed`
    /// §12.16). Sends no HTTP request; keeps the TLS session ticket for the
    /// first order. Default OFF; never a substitute for the OMS `dry_run`
    /// hardcode.
    #[serde(default)]
    pub prewarm_order_connection: bool,
}

fn default_order_runtime_paper_fill() -> bool {
    true
}

fn default_order_runtime_self_test() -> bool {
    true
}

fn default_order_runtime_reconcile_interval_secs() -> u64 {
    300
}

fn default_order_runtime_mark_channel_capacity() -> usize {
    8_192
}

impl Default for OrderRuntimeConfig {
    /// Manual impl so `Default` matches the serde field defaults exactly
    /// (the manual-Default house precedent — an empty `[order_runtime]` section
    /// and an ABSENT section must deserialize identically).
    fn default() -> Self {
        Self {
            enabled: false,
            paper_fill: default_order_runtime_paper_fill(),
            self_test: default_order_runtime_self_test(),
            reconcile_interval_secs: default_order_runtime_reconcile_interval_secs(),
            mark_channel_capacity: default_order_runtime_mark_channel_capacity(),
            prewarm_order_connection: false,
        }
    }
}

/// `[feeds]` — pluggable market-data feed selection (operator lock
/// 2026-06-19, Groww second feed). Each feed provider is independently
/// enable/disable-able so the operator can run Dhan-only (default),
/// Groww-only, or both in parallel. Mirrors the `NotificationConfig`
/// simple-boolean-with-`Default`-impl convention.
///
/// EVERY feed defaults to `false` (corrected 2026-08-11 — `dhan_enabled`
/// previously defaulted to `true`, so an absent `[feeds]` section enabled a
/// live market-data lane). A fresh or partial config now connects nothing;
/// each feed is opt-in by explicit key. Groww is native tickvault Rust
/// reusing the same WAL/ring/spill/DLQ/aggregator chain — brutex is a design
/// reference only, no code pulled.
#[derive(Debug, Clone, Deserialize)]
pub struct FeedsConfig {
    /// Dhan live feed (feed #1). Default ON — disabling it is only for
    /// isolated Groww-only testing.
    pub dhan_enabled: bool,
    /// TrueData live feed (feed #4, operator lock 2026-07-24 —
    /// `truedata-feed-scope-2026-07-24.md`). The intended live-tick source,
    /// but ships DEFAULT-OFF (trial-first): everything is code-ready so day
    /// 0 of the trial is a config flip, not a build. `#[serde(default)]` so
    /// an absent `truedata_enabled` key (a TOML written before this PR)
    /// keeps the current boot byte-identical. Flipping the DEFAULT needs a
    /// fresh dated operator quote.
    #[serde(default)]
    pub truedata_enabled: bool,
    /// TrueData connection parameters (`[feeds.truedata]`). Fully
    /// serde-defaulted so an absent section is the disabled/day-0 shape.
    #[serde(default)]
    pub truedata: TruedataConfig,
}

impl Default for FeedsConfig {
    /// Every feed OFF.
    ///
    /// `dhan_enabled` was `true` here until 2026-08-11, dating from when the
    /// Dhan live feed was the only feed and "default = the existing system,
    /// unchanged" was the right instinct. It stopped being right when that
    /// feed was retired (2026-07-13) and the flag inverted meaning: it now
    /// gates a lane that is supposed to be off, so an ABSENT or misspelled
    /// `[feeds]` section silently turned it back on.
    ///
    /// That is a default failing OPEN on a live market-data connection. The
    /// boot site's own comment described the environment variable as "the
    /// belt to the config's braces" — but the braces were backwards, and a
    /// belt is not a reason to leave them that way. Absent config now means
    /// nothing connects.
    fn default() -> Self {
        Self {
            dhan_enabled: false,
            truedata_enabled: false,
            truedata: TruedataConfig::default(),
        }
    }
}

/// `[feeds.truedata]` — TrueData (feed #4) connection parameters (operator
/// lock 2026-07-24, `truedata-feed-scope-2026-07-24.md`). Every field is
/// `#[serde(default)]`-driven so an ABSENT `[feeds.truedata]` section and an
/// empty one deserialize identically to the disabled day-0 shape (the
/// `OrderRuntimeConfig` precedent). The `host`/`port`
/// live per-account and come from SSM in production; the config carries the
/// non-secret shape only (NEVER the user/password — those are SSM-only
/// `Secret<String>` per the scope lock §2).
#[derive(Debug, Clone, Deserialize)]
pub struct TruedataConfig {
    /// `push.truedata.in` host (per-account; issued by TrueData). Empty
    /// default — the connect path resolves the real endpoint from SSM
    /// (`/tickvault/<env>/truedata/endpoint`) when the feed is enabled.
    #[serde(default = "default_truedata_host")]
    pub host: String,
    /// WebSocket port. Default 8086 (the v2.6-doc SANDBOX port; PROD is
    /// 8084) — never hardcoded in the client, sourced from SSM in prod.
    #[serde(default = "default_truedata_port")]
    pub port: u16,
    /// Exchange segments to request (TrueData segment labels). Default =
    /// NSE equity + NSE F&O + indices.
    #[serde(default = "default_truedata_segments")]
    pub segments: Vec<String>,
    /// Feed mode. Default `"tick"` — we DERIVE all timeframes from ticks
    /// (Quote 2); the 1min/5min bar subscription is FORBIDDEN by the lock.
    #[serde(default = "default_truedata_mode")]
    pub mode: String,
    /// Bound on the live subscription symbol set (0 = the auth reply's
    /// `MaxSymbols` governs; a positive value caps below it). Default 0.
    #[serde(default)]
    pub max_symbols: u32,
    /// Subscribe the combined tick+quote frame carrying L1 bid/ask (doc
    /// point (g)) for worst-case-fill lot sizing. Default true.
    #[serde(default = "default_truedata_bidask")]
    pub bidask: bool,
    /// Use the raw-TCP binary port (7070) fallback instead of WSS when the
    /// session-0 probe finds the WSS trade frame is JSON (which breaks
    /// O(1)). Default false — WSS binary is preferred.
    #[serde(default)]
    pub use_tcp_fallback: bool,
}

fn default_truedata_host() -> String {
    String::new()
}

fn default_truedata_port() -> u16 {
    8086
}

fn default_truedata_segments() -> Vec<String> {
    vec!["nse-eq".to_string(), "nse-fo".to_string(), "in".to_string()]
}

fn default_truedata_mode() -> String {
    "tick".to_string()
}

fn default_truedata_bidask() -> bool {
    true
}

impl Default for TruedataConfig {
    /// Manual impl so `Default` matches the serde field defaults exactly (an
    /// empty `[feeds.truedata]` section and an ABSENT section must
    /// deserialize identically).
    fn default() -> Self {
        Self {
            host: default_truedata_host(),
            port: default_truedata_port(),
            segments: default_truedata_segments(),
            mode: default_truedata_mode(),
            max_symbols: 0,
            bidask: default_truedata_bidask(),
            use_tcp_fallback: false,
        }
    }
}

/// `[scoreboard]` — dual-feed daily scoreboard (operator directive
/// 2026-07-10). All fields serde-defaulted so a missing section is the
/// sensible day-1 shape (zero manual setup). `enabled = true` is SAFE-ON:
/// the PR-A subsystem only READS existing tables (`ws_event_audit`,
/// `ticks`) plus its own additive forensic tables — it touches no hot
/// path, no order path, no feed lifecycle. Flipping `enabled = false` is
/// the whole-subsystem rollback (nothing spawns; B12 rollback test
/// `scoreboard_flag_rollback` pins the default + the off shape).
#[derive(Debug, Clone, Deserialize)]
pub struct ScoreboardConfig {
    /// Master switch for the whole subsystem (boot reconciler + 15:45 IST
    /// daily aggregation + Telegram scorecard).
    #[serde(default = "default_scoreboard_enabled")]
    pub enabled: bool,
    /// Send the daily Telegram scorecard (the aggregation + tables still
    /// run when this is off — forensic record without the ping).
    #[serde(default = "default_scoreboard_enabled")]
    pub telegram_enabled: bool,
    /// Populate the per-instrument `feed_coverage_daily` detail rows
    /// (~1.5K/day). INERT since 2026-07-18 (stage-4 dead-producer sweep):
    /// the presence registry — the rows' only source — was deleted, so no
    /// detail row can be built; the field is retained so existing config
    /// files keep parsing (the table + historical rows stay).
    #[serde(default = "default_scoreboard_enabled")]
    pub coverage_detail_rows: bool,
    /// Hot-path per-tick presence fold. INERT since 2026-07-18 (stage-4
    /// dead-producer sweep): the presence registry was deleted (its
    /// record/register producers died with the live feeds), so nothing
    /// reads this flag anymore; retained so existing config files keep
    /// parsing. Coverage is the SQL approximation (`sql_backfill`).
    #[serde(default = "default_scoreboard_enabled")]
    pub presence_fold_enabled: bool,
    /// IST seconds-of-day for the daily aggregation trigger. Default
    /// 57_000 = 15:50:00 IST (5 min past the 15:45 close, after the 15:46
    /// cross-verify + the 15:45/15:50 post-close audits; Wave-19A).
    #[serde(default = "default_scoreboard_trigger_secs")]
    pub trigger_secs_of_day_ist: u32,
}

fn default_scoreboard_enabled() -> bool {
    true
}
fn default_scoreboard_trigger_secs() -> u32 {
    15 * 3600 + 50 * 60 // 57_000 = 15:50:00 IST
}

impl Default for ScoreboardConfig {
    fn default() -> Self {
        Self {
            enabled: default_scoreboard_enabled(),
            telegram_enabled: default_scoreboard_enabled(),
            coverage_detail_rows: default_scoreboard_enabled(),
            presence_fold_enabled: default_scoreboard_enabled(),
            trigger_secs_of_day_ist: default_scoreboard_trigger_secs(),
        }
    }
}

/// `[oms_reconcile]` — scheduled OMS order-book reconciliation
/// (2026-07-14): a `tokio::select!` timer arm in the trading pipeline
/// periodically calls `reconcile()` so OMS state converges with the Dhan
/// order book (the OMS-GAP-02 machinery gains its first scheduled caller).
///
/// Triple-gated fail-safe shape: this config defaults OFF (an absent
/// `[oms_reconcile]` section keeps today's behaviour byte-identical), the
/// OMS dry-run flag short-circuits `reconcile()` before any HTTP, and the
/// trading-pipeline spawn itself is dhan-gated.
#[derive(Debug, Clone, Deserialize)]
pub struct OmsReconcileConfig {
    /// Master switch. Default OFF (fail-safe) — an absent section or an
    /// empty `[oms_reconcile]` section keeps the loop disabled.
    #[serde(default)]
    pub enabled: bool,
    /// Seconds between scheduled reconcile runs. Validated 60..=3600 at
    /// boot — the 60s floor bounds any future live-mode order-book GET
    /// rate to ≤1/min (≤375/session), trivially inside the Data-API budget.
    #[serde(default = "default_oms_reconcile_interval_secs")]
    pub interval_secs: u64,
    /// Gate runs to [09:15, 15:30) IST on NSE trading days (Rule 3
    /// market-hours-aware; holiday-correct via the trading calendar).
    /// Default true.
    #[serde(default = "default_oms_reconcile_trading_hours_only")]
    pub trading_hours_only: bool,
}

/// Serde default for [`OmsReconcileConfig::interval_secs`] — 300 (5 min).
fn default_oms_reconcile_interval_secs() -> u64 {
    300
}

/// Serde default for [`OmsReconcileConfig::trading_hours_only`] — true.
fn default_oms_reconcile_trading_hours_only() -> bool {
    true
}

impl Default for OmsReconcileConfig {
    /// Manual impl so `Default` matches the serde field defaults exactly
    /// (a derived `Default` would zero `interval_secs` while an empty
    /// `[oms_reconcile]` section deserializes it to 300).
    fn default() -> Self {
        Self {
            enabled: false,
            interval_secs: default_oms_reconcile_interval_secs(),
            trading_hours_only: default_oms_reconcile_trading_hours_only(),
        }
    }
}

impl OmsReconcileConfig {
    /// Boot-time validation — the reconcile cadence must be a sane
    /// in-session interval (60..=3600 seconds).
    ///
    /// # Errors
    /// Returns a descriptive error when `interval_secs` is outside
    /// `60..=3600`.
    pub fn validate(&self) -> Result<()> {
        if !(60..=3600).contains(&self.interval_secs) {
            bail!(
                "oms_reconcile.interval_secs ({}) must be within 60..=3600",
                self.interval_secs
            );
        }
        Ok(())
    }
}

/// `[dhan_data_api]` — shared Dhan Data-API REST pacing (operator pacing
/// directive 2026-07-14, relayed via the coordinator session: pace Dhan to
/// 3 requests/sec — tunable DOWN to 2 — spread overflow into the next
/// second(s), route the option-chain API through the SAME limiter, with
/// incremental/decremental self-tuning: "if it accepts max 3 or 2, stick
/// to that and split it up").
///
/// `target_rps` is the tuning CAP: the shared limiter starts here and the
/// self-tuner steps down to the [`DHAN_DATA_API_RPS_FLOOR`] on observed
/// 429 bursts / back up toward this cap on clean streaks. Legal range
/// [`DHAN_DATA_API_RPS_FLOOR`]..=[`DHAN_DATA_API_RPS_CEILING`] (2..=4),
/// rejected at boot by [`Self::validate`]. Absent section ⇒ the directed
/// 3 rps default. Dhan-ONLY.
///
/// NOT IN EFFECT (2026-12-24): the shared limiter was deleted with the
/// per-minute pulls. Boot range-checks `target_rps` and nothing else reads it;
/// the daily cross-check paces itself with a fixed gap.
#[derive(Debug, Clone, Deserialize)]
pub struct DhanDataApiConfig {
    /// Target (cap) requests/second for the shared Dhan Data-API limiter.
    #[serde(default = "default_dhan_data_api_target_rps")]
    pub target_rps: u32,
}

/// Serde default for [`DhanDataApiConfig::target_rps`] — the directed 3.
fn default_dhan_data_api_target_rps() -> u32 {
    DHAN_DATA_API_DEFAULT_TARGET_RPS
}

impl Default for DhanDataApiConfig {
    fn default() -> Self {
        Self {
            target_rps: default_dhan_data_api_target_rps(),
        }
    }
}

impl DhanDataApiConfig {
    /// Boot-time validation — the pacing cap must stay inside the
    /// operator-directed ladder (2..=4; 5/sec is the ACCOUNT budget and is
    /// deliberately never claimable by this process alone).
    ///
    /// # Errors
    /// Returns a descriptive error when `target_rps` is outside the legal
    /// range.
    pub fn validate(&self) -> Result<()> {
        if !(DHAN_DATA_API_RPS_FLOOR..=DHAN_DATA_API_RPS_CEILING).contains(&self.target_rps) {
            bail!(
                "dhan_data_api.target_rps ({}) must be within {}..={}",
                self.target_rps,
                DHAN_DATA_API_RPS_FLOOR,
                DHAN_DATA_API_RPS_CEILING
            );
        }
        Ok(())
    }
}

/// Days after which the operator's freeze-limit review is considered
/// stale (>90 days ⇒ one boot-time WARN at trading-pipeline init —
/// design Ruling 6 amendment, 2026-07-14).
const FREEZE_REVIEW_STALE_DAYS: i64 = 90;

/// Serde default for [`ExitOrdersConfig::mpp_verify_deadline_secs`] — 30.
fn default_mpp_verify_deadline_secs() -> u64 {
    30
}

/// Serde default for [`ExitOrdersConfig::mpp_verify_max_attempts`] — 5
/// (the 1, 2, 4, 8, 10 ladder: 25s cumulative inside the 30s deadline).
fn default_mpp_verify_max_attempts() -> u32 {
    5
}

/// `[exit_orders]` — 🔷 DHAN exit-order execution layer (Cluster B,
/// 2026-07-14 — LOCK #1 of the 4-lock OFF switch;
/// `.claude/rules/project/dhan-exit-order-lockout-2026-07-14.md`).
///
/// Fail-safe: absent section = disabled (every field is
/// `#[serde(default)]`-safe). The app-crate dispatcher
/// (`crates/app/src/exit_execution.rs`) drops every `ExitCommand` while
/// `enabled = false`; flipping to `true` activates DRY-RUN PAPER behavior
/// ONLY (the engine's hardcoded `dry_run: true` blocks every live POST) —
/// a flip is never a silent no-op: one boot log line names the mode.
/// The ENGINE stays config-free (per-call parameters only — policy lives
/// in the app layer, design Ruling 8).
#[derive(Debug, Clone, Deserialize)]
pub struct ExitOrdersConfig {
    /// Master switch for the exit-order dispatcher. Default OFF
    /// (fail-safe) — `config/base.toml` carries the section with
    /// `enabled = false` as the ratchet's non-vacuous scan surface.
    #[serde(default)]
    pub enabled: bool,
    /// Exchange freeze quantity (operator-supplied; NO Dhan-side constant
    /// exists in-repo — Verified V10). `0` = unset; [`Self::validate`]
    /// requires `>= 1` when `enabled`. The per-underlying MAP is deferred
    /// to Cluster A (Ruling 6 amendment); a per-call `freeze_limit`
    /// parameter on `place_order_sliced` always wins over this scalar.
    #[serde(default)]
    pub default_freeze_limit_qty: i64,
    /// `"YYYY-MM-DD"` the operator last verified the freeze limit against
    /// the NSE qtyfreeze file. `>90` days stale ⇒ one boot-time WARN
    /// (via [`freeze_review_is_stale`], logged at trading-pipeline init).
    #[serde(default)]
    pub freeze_limits_reviewed_on: String,
    /// MPP verify-after-place deadline (seconds) — past it a still-PENDING
    /// order classifies `PendingAtLimit` (orders.md rule 18: a MARKET
    /// order auto-converted to LIMIT is NEVER assumed filled).
    #[serde(default = "default_mpp_verify_deadline_secs")]
    pub mpp_verify_deadline_secs: u64,
    /// Verify-ladder probe budget (1-indexed rungs of
    /// `exit_rules::next_verify_backoff_secs`). Default 5 → the
    /// 1, 2, 4, 8, 10 ladder (25s cumulative inside the 30s deadline).
    #[serde(default = "default_mpp_verify_max_attempts")]
    pub mpp_verify_max_attempts: u32,
    /// Default trailing jump for brackets (`0.0` = no trailing).
    #[serde(default)]
    pub default_trailing_jump: f64,
}

impl Default for ExitOrdersConfig {
    /// Manual impl so `Default` matches the serde field defaults exactly
    /// (a derived `Default` would zero the verify deadline/attempts while
    /// an empty `[exit_orders]` section deserializes them to 30/5).
    fn default() -> Self {
        Self {
            enabled: false,
            default_freeze_limit_qty: 0,
            freeze_limits_reviewed_on: String::new(),
            mpp_verify_deadline_secs: default_mpp_verify_deadline_secs(),
            mpp_verify_max_attempts: default_mpp_verify_max_attempts(),
            default_trailing_jump: 0.0,
        }
    }
}

impl ExitOrdersConfig {
    /// Boot-time validation (design §3.6).
    ///
    /// Always: `mpp_verify_deadline_secs` in `1..=300`;
    /// `mpp_verify_max_attempts` in `1..=8`; `default_trailing_jump`
    /// finite and `>= 0.0`. When `enabled`: `default_freeze_limit_qty >= 1`
    /// and `freeze_limits_reviewed_on` parses as `%Y-%m-%d`.
    ///
    /// # Errors
    /// Returns a descriptive error on the first violated bound.
    pub fn validate(&self) -> Result<()> {
        self.validate_with_today(ist_date_from_utc(chrono::Utc::now()))
    }

    /// Deterministic core of [`Self::validate`] — `today_ist` is INJECTED
    /// so tests never read the wall clock (flake root-cause hardening,
    /// refuter round 2 2026-07-14: the L2 future-review-date check
    /// compared hardcoded test dates against `Utc::now()`, so a run on a
    /// host clock before 2026-07-14 IST — skew, or a session straddling
    /// IST midnight — could flip an enabled-config `validate()` verdict).
    /// Production goes through [`Self::validate`], which supplies the
    /// real IST calendar day.
    ///
    /// # Errors
    /// Returns a descriptive error on the first violated bound.
    pub fn validate_with_today(&self, today_ist: chrono::NaiveDate) -> Result<()> {
        if !(1..=300).contains(&self.mpp_verify_deadline_secs) {
            bail!(
                "exit_orders.mpp_verify_deadline_secs ({}) must be within 1..=300",
                self.mpp_verify_deadline_secs
            );
        }
        if !(1..=8).contains(&self.mpp_verify_max_attempts) {
            bail!(
                "exit_orders.mpp_verify_max_attempts ({}) must be within 1..=8",
                self.mpp_verify_max_attempts
            );
        }
        if !(self.default_trailing_jump.is_finite() && self.default_trailing_jump >= 0.0) {
            bail!(
                "exit_orders.default_trailing_jump ({}) must be finite and >= 0.0",
                self.default_trailing_jump
            );
        }
        if self.enabled {
            if self.default_freeze_limit_qty < 1 {
                bail!(
                    "exit_orders.default_freeze_limit_qty ({}) must be >= 1 when \
                     exit_orders.enabled = true (operator-supplied exchange freeze quantity)",
                    self.default_freeze_limit_qty
                );
            }
            match chrono::NaiveDate::parse_from_str(&self.freeze_limits_reviewed_on, "%Y-%m-%d") {
                Err(_) => {
                    bail!(
                        "exit_orders.freeze_limits_reviewed_on ('{}') must be a YYYY-MM-DD date \
                         when exit_orders.enabled = true",
                        self.freeze_limits_reviewed_on
                    );
                }
                Ok(reviewed) => {
                    // L2 (2026-07-14 hostile review): a FUTURE review date is
                    // a typo/backdating error — it would silence the >90-day
                    // staleness WARN forever. IST calendar day (market-hours
                    // rule) — injected by the caller; `validate()` supplies
                    // `ist_date_from_utc(Utc::now())`.
                    if reviewed > today_ist {
                        bail!(
                            "exit_orders.freeze_limits_reviewed_on ('{}') is in the future \
                             (IST today is {today_ist}) — the review date must be today or past",
                            self.freeze_limits_reviewed_on
                        );
                    }
                }
            }
        }
        Ok(())
    }
}

/// Pure staleness check for the operator's freeze-limit review date
/// (>[`FREEZE_REVIEW_STALE_DAYS`] days ⇒ stale). Empty or unparsable
/// `reviewed_on` is STALE (fail-safe — the WARN fires rather than a
/// silent pass). The WARN itself is logged at trading-pipeline init,
/// not here (this function is pure — zero I/O).
pub fn freeze_review_is_stale(reviewed_on: &str, today: chrono::NaiveDate) -> bool {
    match chrono::NaiveDate::parse_from_str(reviewed_on, "%Y-%m-%d") {
        Ok(reviewed) => (today - reviewed).num_days() > FREEZE_REVIEW_STALE_DAYS,
        Err(_) => true,
    }
}

/// `[tf_consistency]` — daily timeframe-consistency verifier (operator
/// directive 2026-07-13). Cold path only — the live candle pipeline, tick
/// capture and trading are untouched; the verifier READS `candles_*` and
/// writes ONLY its own `tf_consistency_audit` table.
///
/// Fail-safe shape: `enabled` is `#[serde(default)]` = `false`, so an
/// absent `[tf_consistency]` section (or a TOML written before this PR)
/// disables the verifier entirely. `config/base.toml` explicitly sets
/// `enabled = true`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct TfConsistencyConfig {
    /// Master switch for the daily 15:40 IST timeframe-consistency
    /// verifier. Default OFF (fail-safe) — `config/base.toml` turns it on
    /// explicitly.
    #[serde(default)]
    pub enabled: bool,
}

/// `[rest_candle_fold]` — REST-era multi-TF candle derivation (operator
/// directive 2026-07-16). Cold path only — folds persist-confirmed
/// `spot_1m_rest` 1m bars into the 21 `candles_*` tables through the shared
/// seal-writer channel; NEVER touches `ticks` (live-feed-purity rules 1-6
/// stand; rule 10 carries the dated 2026-07-16 candles_1d edit).
///
/// Fail-safe shape: `enabled` is `#[serde(default)]` = `false`, so an
/// absent `[rest_candle_fold]` section (or a TOML written before this PR)
/// disables the fold entirely. `config/base.toml` explicitly sets
/// `enabled = true` + `catchup_days = 35` (the operator's one-month spot
/// window demand, 2026-07-16).
#[derive(Debug, Clone, Deserialize)]
pub struct RestCandleFoldConfig {
    /// Master switch for the REST-era bar-fold candle derivation.
    /// Default OFF (fail-safe) — `config/base.toml` turns it on explicitly.
    #[serde(default)]
    pub enabled: bool,
    /// Boot catch-up window in IST days: the fold re-derives all 21 TFs
    /// from the last `catchup_days` calendar days of `spot_1m_rest` rows
    /// per feed — today plus `catchup_days - 1` past days, EXACTLY
    /// `catchup_days` days total (round-2 LOW-3: the code matches this
    /// wording; the old range folded one extra day). Default 35 (one month
    /// of spot history + weekend slack — the operator's 2026-07-16
    /// minimum-one-month demand).
    #[serde(default = "default_rest_candle_fold_catchup_days")]
    pub catchup_days: u32,
}

impl Default for RestCandleFoldConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            catchup_days: default_rest_candle_fold_catchup_days(),
        }
    }
}

/// serde default for [`RestCandleFoldConfig::catchup_days`] — 35 days.
fn default_rest_candle_fold_catchup_days() -> u32 {
    35
}

impl RestCandleFoldConfig {
    /// Boot-time sanity validation — rejected BEFORE the fold task spawns.
    /// The window must be ≥1 day and ≤370 (~one year — the envelope bound;
    /// a larger window is a config typo, not a legitimate ask).
    ///
    /// # Errors
    /// Returns a descriptive error when `catchup_days` is outside `1..=370`.
    pub fn validate(&self) -> Result<()> {
        if !(1..=370).contains(&self.catchup_days) {
            bail!(
                "rest_candle_fold.catchup_days ({}) must be within 1..=370",
                self.catchup_days
            );
        }
        Ok(())
    }
}

/// `[market_ram_store]` — RAM residency stores (operator directive
/// 2026-07-16; PR-2 of the data-completeness build). Two process-RAM
/// stores populated by EXISTING data flows:
///
/// - the SPOT month-deep bar rings
///   (`tickvault_trading::in_mem::spot_bar_store`) — per (feed, sid, tf)
///   rings of sealed bars, capacity `spot_days` × session bars/day,
///   written at the rest_candle_fold emit choke points (live seals +
///   refold re-emits + the boot catch-up — so pre-market rehydration is
///   PR-1's existing catch-up, ZERO new QuestDB reads for spots);
/// - the CHAIN current-day minute ring
///   (`tickvault_core::pipeline::chain_day_store`) — per (feed,
///   underlying) minute → published moneyness snapshot, current IST day
///   only, boot-rehydrated from today's `option_chain_1m` rows via
///   bounded hardened `/exec` windows.
///
/// Fail-safe shape: `enabled` is `#[serde(default)]` = `false`, so an
/// absent `[market_ram_store]` section disables both stores entirely
/// (every hook is a checked no-op). `config/base.toml` explicitly sets
/// `enabled = true`, `spot_days = 35`, `chain_row_cap = 1000`.
#[derive(Debug, Clone, Deserialize)]
pub struct MarketRamStoreConfig {
    /// Master switch for BOTH RAM residency stores.
    /// Default OFF (fail-safe) — `config/base.toml` turns it on explicitly.
    #[serde(default)]
    pub enabled: bool,
    /// Spot ring depth in trading days per (feed, sid, tf) ring. Default 35
    /// (the operator's minimum-one-month spot demand + weekend slack —
    /// matches `rest_candle_fold.catchup_days`). A value BELOW
    /// `rest_candle_fold.catchup_days` is legal (the ring simply retains
    /// less than the catch-up offers — noted with a boot log line, never a
    /// hard error).
    #[serde(default = "default_market_ram_store_spot_days")]
    pub spot_days: u32,
    /// Hard per-minute row cap for the chain day store (rows = strike-leg
    /// snapshot rows per published minute per (feed, underlying)). Default
    /// 1_000 — above the structural 800-row publish bound
    /// (`MAX_STRIKES_PER_CHAIN` 400 × 2 legs), so truncation fires only on
    /// a hostile/runaway snapshot, LOUDLY (counted + coded warn).
    /// Validated 200..=5_000 (PR-2 round-1): the chain-rehydrate window
    /// LIMIT is derived from this cap, so a foot-gun tiny value would make
    /// every rehydrate window hit its LIMIT tripwire — permanently
    /// truncated, never rehydrating. Values in 200..800 are legal but can
    /// still flag genuinely full chains' windows truncated (visible,
    /// never silent).
    #[serde(default = "default_market_ram_store_chain_row_cap")]
    pub chain_row_cap: u32,
}

impl Default for MarketRamStoreConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            spot_days: default_market_ram_store_spot_days(),
            chain_row_cap: default_market_ram_store_chain_row_cap(),
        }
    }
}

/// serde default for [`MarketRamStoreConfig::spot_days`] — 35 days.
fn default_market_ram_store_spot_days() -> u32 {
    35
}

/// serde default for [`MarketRamStoreConfig::chain_row_cap`] — 1_000 rows.
fn default_market_ram_store_chain_row_cap() -> u32 {
    1_000
}

impl MarketRamStoreConfig {
    /// Boot-time sanity validation — rejected BEFORE any store installs.
    ///
    /// # Errors
    /// Returns a descriptive error when `spot_days` is outside `1..=370`
    /// (the same ~one-year envelope bound as `rest_candle_fold.catchup_days`)
    /// or `chain_row_cap` is outside `200..=5_000` (floor: the chain
    /// rehydrate's window LIMIT derives from the cap — a tiny value would
    /// make EVERY rehydrate window permanently hit its truncation
    /// tripwire; ceiling: bounds worst-case resident chain bytes).
    pub fn validate(&self) -> Result<()> {
        if !(1..=370).contains(&self.spot_days) {
            bail!(
                "market_ram_store.spot_days ({}) must be within 1..=370",
                self.spot_days
            );
        }
        if !(200..=5_000).contains(&self.chain_row_cap) {
            bail!(
                "market_ram_store.chain_row_cap ({}) must be within 200..=5000",
                self.chain_row_cap
            );
        }
        Ok(())
    }
}

/// `[depth_unsubscribe_probe]` — the two-armed unsubscribe probe.
///
/// Every field defaults to FALSE, so an absent section, an empty section, and
/// a section with only comments in it all mean the same thing: the probe does
/// not run. That is deliberate — a run empties a depth-200 socket for about a
/// minute, and the fail-safe direction for "somebody forgot to finish the
/// config" is "measure nothing".
///
/// The two arms are separate flags rather than one enum because the honest
/// answer needs BOTH on the same day and the operator may want to stage them.
/// They land on DIFFERENT sockets when both are on: Arm A leaves the guard
/// empty and Arm B measures the replay of that guard, so one socket for both
/// measures neither.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
pub struct DepthUnsubscribeProbeConfig {
    /// Master switch. With this false NEITHER arm runs, whatever the two
    /// flags below say — one place to turn the whole thing off in a hurry.
    #[serde(default)]
    pub enabled: bool,
    /// Arm A: send the depth unsubscribe for ONE contract and watch whether
    /// the vendor honours it.
    #[serde(default)]
    pub unsubscribe_arm: bool,
    /// Arm B: close ONE socket and watch whether the re-dial's replay stops
    /// the stream. The control for Arm A: if frames never stop even here,
    /// the request code was never the variable.
    #[serde(default)]
    pub socket_close_arm: bool,
}

/// `[depth_storage]` — the depth table layout (plan item 49e step 3).
///
/// `array_rows = false` (the default, and what an absent section means)
/// writes one `market_depth` row per price level, as before. `true` writes
/// one `market_depth_book` row per book side per packet, with the levels in
/// three `DOUBLE[]` columns — about 11 to 13.5 times fewer bytes for QuestDB
/// to apply (scratch-table test, 2026-10-06). Frames received before the
/// first boot that had it on keep going to `market_depth`, so a replay never
/// writes one packet into both tables.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
pub struct DepthStorageConfig {
    /// Write depth as array rows into `market_depth_book`.
    #[serde(default)]
    pub array_rows: bool,
}

/// `[raw_only_tables]` — tables kept in the raw recording only (owner Quote 68
/// step 5, 2026-12-24).
///
/// Each value is the first IST day (`YYYY-MM-DD`) whose rows are no longer
/// written to QuestDB, because `raw-frames/` holds the packets they come from
/// and `tv-raw-rebuild-check` proved it rebuilds them exactly. Empty (the
/// default, and what an absent section means) writes the table as before. A
/// row the recording cannot prove it holds is always written. A date in a
/// tracked file needs that table's proof recorded under Quote 68 first
/// (`raw_only_switch_guard.rs`).
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub struct RawOnlyTablesConfig {
    /// First IST day `market_depth_book` is not written.
    #[serde(default)]
    pub market_depth_book_from: String,
    /// First IST day `tick_quotes` is not written.
    #[serde(default)]
    pub tick_quotes_from: String,
}

/// `[tick_storage]` — the tick writer's row encoder (plan ITEM DT, owner
/// decision 2026-10-30: "Yes, build our own").
///
/// `own_ilp_encoder = false` (the default, and what an absent section means)
/// builds `ticks`, `tick_quotes` and `feed_aux_packets` rows with the
/// questdb-rs buffer and sends them with its HTTP sender, as before. `true`
/// uses our own encoder (byte-identical lines, proven against the library)
/// and posts the bytes to the same `/write` endpoint with the same timeout,
/// retry, rescue, spill and replay. Turning it on in production is a
/// separate owner step after a measured live day.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
pub struct TickStorageConfig {
    /// Build and send tick rows with our own ILP encoder.
    #[serde(default)]
    pub own_ilp_encoder: bool,
}

/// `[dhan_universe]` — daily Dhan master + NSE India indices download + join.
///
/// Fail-safe shape, the house pattern: `enabled` is `#[serde(default)]` =
/// `false`, so an absent section (or a TOML written before this feature)
/// disables the rider entirely and the boot is byte-identical to before it.
#[derive(Debug, Clone, Deserialize)]
pub struct DhanUniverseConfig {
    /// Master switch for the daily download + join rider. Default OFF.
    #[serde(default)]
    pub enabled: bool,

    /// Narrow the SPOT universe to NSE indices + the F&O stock underlyings.
    ///
    /// Default OFF, and the default is the safety property: absent this key the
    /// spot set is whatever `live_subscription_from_master` already produces,
    /// byte for byte.
    ///
    /// # Why it exists (operator, 2026-08-21)
    ///
    /// The authorized contract set -- full NIFTY/BANKNIFTY current-expiry
    /// chains plus every F&O stock's current-expiry options at ATM +/- 25 --
    /// does not fit inside the 25,000 subscription capacity alongside the
    /// master-sourced spot universe. `dhan_feed_stack` says so itself: ~4,565
    /// spot instruments leave ~20,435 for contracts against an authorized
    /// ~23,820. Narrowing the spot side to indices plus the underlyings we
    /// actually write options on is the only lever that does not change the
    /// contract shape the operator specified.
    ///
    /// # What turning it ON costs
    ///
    /// Live spot prices for every NSE cash equity that is NOT an F&O
    /// underlying -- roughly 4,200 of them -- stop being subscribed. That is
    /// the trade, stated plainly: it is a real loss of coverage, taken because
    /// the contracts are what the strategy needs and they do not otherwise fit.
    #[serde(default)]
    pub spot_universe_fno_underlyings_only: bool,

    /// Narrow the SPOT universe to NSE indices + the **Nifty Total Market**
    /// constituents. Default OFF.
    ///
    /// # Why it exists (operator, 2026-08-22)
    ///
    /// Verbatim: *"pcik only nifty toal marjet stcoks and enitre nse indices
    /// aloen"*, alongside *"why the fuck you didnt do the crsoss ebrificatione
    /// ntorley with nse india real nse idncies csv fiels downlaod"*.
    ///
    /// The cross-verification he is asking about was already built and already
    /// running: the daily rider downloads all 49 `INDEX_CONSTITUENCY_SLUGS`
    /// from niftyindices.com — `ind_niftytotalmarket_list` among them — and
    /// joins every constituent to the Dhan master BY ISIN, fail-closed at a 2%
    /// unresolved tolerance. What did not exist was a selector for the ONE
    /// list he named. `join_constituents` dedupes per `(index_name,
    /// security_id, segment)`, so the artifact carries the UNION of all 49 and
    /// the live selector dedupes that to the recorded ~4,565 SIDs. The Nifty
    /// Total Market rows were resolved, tagged, written — and never picked out.
    ///
    /// # Precedence
    ///
    /// When this and `spot_universe_fno_underlyings_only` are BOTH true, this
    /// one wins — it is the later dated instruction. Pinned by a test rather
    /// than left to the order of two `if` blocks, because "whichever branch I
    /// wrote first" is not a decision anyone can review.
    ///
    /// # What turning it ON costs
    ///
    /// Roughly 3,700 NSE cash equities that sit in one of the other 48 lists
    /// but NOT in Nifty Total Market lose their live spot subscription. Their
    /// per-minute REST legs are unaffected. Expected size: ~119 indices +
    /// ~750 constituents. Neither figure is a constant in this repository —
    /// both come from what the vendors serve on the day.
    #[serde(default)]
    pub spot_universe_ntm_only: bool,

    /// IST second-of-day at which the daily build is TARGETED.
    ///
    /// # Why a target rather than a guarantee
    ///
    /// The prod box powers on at 08:30 IST, so a target earlier than that
    /// fires into a machine that is not running. Rather than silently never
    /// executing — which is what a bare scheduler would do, while still
    /// LOOKING scheduled — the rider treats this as "run at or after this
    /// time": if the process starts later than the target and today's build
    /// has not happened, it runs IMMEDIATELY. On the live schedule that is
    /// ~08:30, still 45 minutes before market open.
    ///
    /// Defaults to 08:00 IST per the operator's 2026-08-11 directive.
    #[serde(default = "default_dhan_universe_target_secs")]
    pub target_secs_of_day_ist: u32,

    /// Retry backoff ceiling, in seconds, for a failed daily build.
    ///
    /// The rider retries with exponential backoff up to this ceiling and
    /// NEVER gives up for the day: a vendor outage that clears at 10:00 must
    /// still produce the day's mapping, and a rider that stopped after N
    /// attempts would leave the day silently unmapped.
    #[serde(default = "default_dhan_universe_backoff_cap_secs")]
    pub retry_backoff_cap_secs: u64,

    /// Point the LIVE subscription set at the resolved master, instead of the
    /// 4 hardcoded index SIDs. **Default OFF, and that default is the point.**
    ///
    /// The rider that produces the mapping was authorized separately from the
    /// decision to subscribe it — the operator's 2026-08-11 third quote ordered
    /// the download and explicitly carved the lane out: *"Building the pipeline
    /// is ordered here; re-pointing the lane is not, and must not be smuggled
    /// in."* The fourth quote authorized BUILDING this path; nothing authorizes
    /// enabling it. Both quotes are recorded in
    /// `.claude/rules/project/websocket-connection-scope-lock.md`.
    ///
    /// # Why this should stay off until after a live probe
    ///
    /// Flipping it takes the subscription from 4 instruments to a few hundred
    /// or a few thousand. On a lane that has never received a live tick since
    /// the 2026-07-13 retirement, that turns a first failure from a readable
    /// signal into an unreadable pile. Prove the 4-index path first.
    ///
    /// Turning it on is a config change plus a restart — never a runtime
    /// toggle — so the subscribed set for a session is fixed at boot and
    /// visible in the boot log.
    #[serde(default)]
    pub live_subscription_from_master: bool,

    /// How many near-the-money option contracts get a SECOND, backup copy on
    /// another main-feed socket, so a dropped socket does not cost their
    /// ticks. `0` disables it. Default 1,000 (operator, 2026-10-02 —
    /// `websocket-connection-scope-lock.md`, "2026-10-02 — A BACKUP COPY OF
    /// THE TOP CONTRACTS"). Only free slots are used: the effective count is
    /// `min(this, room on the backup socket)`.
    #[serde(default = "default_main_feed_backup_top_n")]
    pub backup_top_n: usize,

    /// Whether the depth-20 and depth-200 sockets are attached and dialled at
    /// all. Default `false`: switched off by the owner on 2026-10-21
    /// (`websocket-connection-scope-lock.md`, "2026-10-21 — DEPTH-20 AND
    /// DEPTH-200 ARE SWITCHED OFF"). The main feed and order update are not
    /// affected; `true` restores depth exactly as before.
    #[serde(default)]
    pub depth_sockets_enabled: bool,

    /// Whether the evidence-based frame-silence fast paths act, only count,
    /// or are off (scope lock 2026-10-10, "PER-KIND FRAME-SILENCE
    /// THRESHOLDS"). Default `Shadow`: the main-feed (60 s) and depth-20
    /// (90 s) sibling-confirmed redials and the depth-200 cross-feed redial
    /// are COUNTED as "would redial" and never act, so their gap figures are
    /// measured before anything acts on them. `Off` is exactly the old 300 s
    /// behaviour for the main feed and depth-20. The depth-200 900 s backstop
    /// is in code and does not depend on this field.
    #[serde(default)]
    pub frame_silence_fast_path: FrameSilenceFastPath,

    /// Seconds a depth-200 contract may send nothing after its in-place swap
    /// before its subscription is sent again on the same socket, once, with no
    /// redial (scope lock 2026-10-13, "A SILENT DEPTH-200 SWAP IS RESUBSCRIBED
    /// IN PLACE AT 90 s"). 90 is the owner's STARTING value; lower it once the
    /// measured first-packet p99 (`tv_depth_first_packet_latency_ms`,
    /// `basis = "depth200_socket"`) supports it. That is a config change, not a
    /// code change. Validated at boot to
    /// [`DEPTH200_SILENT_SWAP_RESUBSCRIBE_MIN_SECS`]..=[`DEPTH200_SILENT_SWAP_RESUBSCRIBE_MAX_SECS`].
    #[serde(default = "default_depth200_silent_swap_resubscribe_secs")]
    pub depth200_silent_swap_resubscribe_secs: u64,

    /// Whether main-feed instruments that were subscribed over 120 s ago and
    /// have sent nothing, on a socket that delivers others, are offered again
    /// in place (unsubscribe, then subscribe, on the same socket; plan item 3b,
    /// 2026-10-30). Default `false`: the delta is found and counted as
    /// `would_resubscribe` and nothing is sent. Never a redial.
    #[serde(default)]
    pub subscribe_reconcile_auto_resubscribe: bool,

    /// Whether the dynamic Socket-0 DhanHQ v2.6 Closing Auction Session (CAS)
    /// overlay (`RequestCode: 23/24`) is enabled during the 15:30:00–15:41:00
    /// IST window (Wave-19B/23, SEBI CAS 2.0). Default `false` (fail-safe):
    /// absent key leaves Socket 0 byte-identical with zero CAS traffic.
    /// Production opts in via `config/production.toml`.
    #[serde(default)]
    pub cas_feed_enabled: bool,

    /// When the morning's Nifty Total Market list arrives missing, or with
    /// more than a quarter of its names gone, add the last good day's members
    /// back before the spot set is built. Default `false`: the cut list is
    /// reported by name and used as it came. It only ever adds names.
    #[serde(default)]
    pub short_spot_list_uses_last_good: bool,

    /// Subscribe NSE cash equities (`NSE_EQ`) on the live MainFeed.
    /// Default `true` (legacy Wave 52 behaviour); set `false` in production
    /// per Quote 73 (2026-12-30) to pause cash equities while retaining zero-deletion rollback.
    #[serde(default = "default_dhan_universe_subscribe_true")]
    pub subscribe_nse_equities: bool,

    /// Subscribe non-NIFTY/BANKNIFTY index futures (`FINNIFTY`, `MIDCPNIFTY`,
    /// `NIFTYNXT50`, `SENSEX`). Default `true`; set `false` per Quote 73.
    #[serde(default = "default_dhan_universe_subscribe_true")]
    pub subscribe_other_index_futures: bool,

    /// Subscribe NSE F&O stock futures. Default `true`; set `false` per Quote 73.
    #[serde(default = "default_dhan_universe_subscribe_true")]
    pub subscribe_stock_futures: bool,

    /// Subscribe NSE F&O stock options. Default `true`; set `false` per Quote 73.
    #[serde(default = "default_dhan_universe_subscribe_true")]
    pub subscribe_stock_options: bool,

    /// Subscribe BSE SENSEX options (`BSE_FNO`). Default `true`; set `false` per Quote 73.
    #[serde(default = "default_dhan_universe_subscribe_true")]
    pub subscribe_sensex_options: bool,

    /// Subscribe MCX commodity futures and options (`MCX_COMM`) and keep Choice B
    /// evening hours (`15:45..23:30/23:55 IST`) active. Default `true`; set `false` per Quote 73.
    #[serde(default = "default_dhan_universe_subscribe_true")]
    pub subscribe_mcx: bool,

    /// Subscribe ALL available expiries of NIFTY and BANKNIFTY index options
    /// instead of current expiry only. Default `false`; set `true` per Quote 73.
    #[serde(default)]
    pub index_options_all_expiries: bool,
}

/// Subscription cohort selection policy derived from `[dhan_universe]` pause
/// flags (Quote 73, 2026-12-30).
///
/// Defaults preserve the legacy Wave 52 full-universe behaviour
/// (`subscribe_* = true`, `index_options_all_expiries = false`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UniverseSelectionPolicy {
    pub subscribe_nse_equities: bool,
    pub subscribe_other_index_futures: bool,
    pub subscribe_stock_futures: bool,
    pub subscribe_stock_options: bool,
    pub subscribe_sensex_options: bool,
    pub subscribe_mcx: bool,
    pub index_options_all_expiries: bool,
}

impl Default for UniverseSelectionPolicy {
    fn default() -> Self {
        Self {
            subscribe_nse_equities: true,
            subscribe_other_index_futures: true,
            subscribe_stock_futures: true,
            subscribe_stock_options: true,
            subscribe_sensex_options: true,
            subscribe_mcx: true,
            index_options_all_expiries: false,
        }
    }
}

impl UniverseSelectionPolicy {
    /// Returns `true` iff every field equals the legacy Wave 52 default
    /// (all `subscribe_* == true` and `index_options_all_expiries == false`).
    /// Pure, O(1), zero allocation.
    #[must_use]
    pub const fn is_default(&self) -> bool {
        self.subscribe_nse_equities
            && self.subscribe_other_index_futures
            && self.subscribe_stock_futures
            && self.subscribe_stock_options
            && self.subscribe_sensex_options
            && self.subscribe_mcx
            && !self.index_options_all_expiries
    }
}

/// Default and starting value of `depth200_silent_swap_resubscribe_secs`.
pub const DEPTH200_SILENT_SWAP_RESUBSCRIBE_DEFAULT_SECS: u64 = 90;

/// Floor: below 10 s a contract whose book simply has not changed yet would be
/// resubscribed for nothing, and each resend blanks it for the two writes.
pub const DEPTH200_SILENT_SWAP_RESUBSCRIBE_MIN_SECS: u64 = 10;

/// Ceiling: well below the 900 s depth-200 frame-silence backstop, so the
/// in-place resend always gets its chance before the redial.
pub const DEPTH200_SILENT_SWAP_RESUBSCRIBE_MAX_SECS: u64 = 600;

const fn default_depth200_silent_swap_resubscribe_secs() -> u64 {
    DEPTH200_SILENT_SWAP_RESUBSCRIBE_DEFAULT_SECS
}

/// What the evidence-based frame-silence fast paths do (scope lock
/// 2026-10-10). Lives here rather than in the WebSocket crate because the
/// config crate cannot depend on it; the WebSocket crate re-exports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FrameSilenceFastPath {
    /// No fast path: main feed and depth-20 redial only after 300 s of
    /// silence, and nothing is counted.
    Off,
    /// The fast paths are evaluated and COUNTED as "would redial", once per
    /// silence episode, and never act. The default.
    #[default]
    Shadow,
    /// The fast paths redial.
    Act,
}

impl FrameSilenceFastPath {
    /// The config spelling, for logs.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Shadow => "shadow",
            Self::Act => "act",
        }
    }
}

/// What the Dhan trade-time REVERSION GUARD does (`[dhan_feed]
/// ltt_utc_autocorrect`).
///
/// ⚠ CHANGED 2026-11-21 (scope lock "DHAN LIVE LTT IS UTC EPOCH FROM RECEIPT
/// 2026-11-20 00:00 IST"; Dhan ticket #6684672): from WAL receipt 2026-11-20
/// 00:00 IST every Dhan Last Trade Time gets exactly +19,800 s, ALWAYS, in the
/// core dispatcher. No value of this switch turns that correction off or on
/// (a config that switches the correction is a scope-lock REJECT); rolling it
/// back is a code change behind a fresh dated quote. The switch governs only
/// the guard that watches for Dhan going back to IST epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LttUtcAutocorrect {
    /// No reversion guard. The +19,800 s correction is still applied.
    Off,
    /// The guard runs and logs a coded warning on a reversion; no page, no
    /// hold. The correction is still applied.
    Shadow,
    /// The guard pages `DHAN-FEED-TIME-01` on a reversion and the day is
    /// auto-held (daily-universe Quote 63). The default. The correction is
    /// applied as in every mode.
    #[default]
    Act,
}

impl LttUtcAutocorrect {
    /// The config spelling, for logs.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Shadow => "shadow",
            Self::Act => "act",
        }
    }
}

/// `[dhan_feed]` config (scope lock 2026-11-20).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
pub struct DhanFeedConfig {
    /// `"act"` (default), `"shadow"` or `"off"`.
    #[serde(default)]
    pub ltt_utc_autocorrect: LttUtcAutocorrect,
    /// How long the frame drain keeps checking an empty frame ring before it
    /// sleeps, in microseconds (plan item US1-B, 2026-11-24). A frame that
    /// lands inside it is taken with no thread wake on either side. `0`
    /// (the serde default) sleeps at once, the behaviour before. Capped at
    /// 1,000 µs by the ring. Cost: up to this much CPU per gap between frames.
    #[serde(default)]
    pub frame_drain_spin_us: u32,
}

const fn default_main_feed_backup_top_n() -> usize {
    1_000
}

const fn default_dhan_universe_target_secs() -> u32 {
    8 * 3600
}

const fn default_dhan_universe_backoff_cap_secs() -> u64 {
    300
}

const fn default_dhan_universe_subscribe_true() -> bool {
    true
}

impl Default for DhanUniverseConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            target_secs_of_day_ist: default_dhan_universe_target_secs(),
            retry_backoff_cap_secs: default_dhan_universe_backoff_cap_secs(),
            live_subscription_from_master: false,
            spot_universe_fno_underlyings_only: false,
            spot_universe_ntm_only: false,
            backup_top_n: default_main_feed_backup_top_n(),
            depth_sockets_enabled: false,
            frame_silence_fast_path: FrameSilenceFastPath::Shadow,
            depth200_silent_swap_resubscribe_secs: default_depth200_silent_swap_resubscribe_secs(),
            subscribe_reconcile_auto_resubscribe: false,
            cas_feed_enabled: false,
            short_spot_list_uses_last_good: false,
            subscribe_nse_equities: true,
            subscribe_other_index_futures: true,
            subscribe_stock_futures: true,
            subscribe_stock_options: true,
            subscribe_sensex_options: true,
            subscribe_mcx: true,
            index_options_all_expiries: false,
        }
    }
}

/// `[dhan_order_push]` — 🔷 DHAN order-update WS paper-mode push channel
/// (operator directive 2026-07-16; governance authorization on PR #1597).
/// Receive-only observability wiring: the dhan_rest_stack spawns the
/// dormant `order_update_connection` module with `notifier: None` (the
/// 2026-07-14 Dhan noise lock — no Telegram) plus a supervised consumer
/// mapping order updates to `order_audit` rows `feed='dhan'`/`mode='paper'`.
/// No live orders; `dry_run` untouched.
///
/// Fail-safe shape: `enabled` is `#[serde(default)]` = `false`, so an absent
/// `[dhan_order_push]` section (or a TOML written before this PR) disables
/// the channel entirely. `config/base.toml` ships the section with
/// `enabled = false` (the house fail-safe pattern).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct DhanOrderPushConfig {
    /// Master switch for the paper-mode order-update push channel.
    /// Default OFF (fail-safe).
    #[serde(default)]
    pub enabled: bool,
}

/// Per-leg option P&L capture config (`[order_leg_pnl]`).
///
/// Dry-run only forensics: gates the bounded leg-P&L channel + the
/// `order_leg_pnl` QuestDB writer. An ABSENT section means OFF
/// (fail-safe); `config/base.toml` opts in explicitly.
#[derive(Debug, Clone, Deserialize)]
pub struct OrderLegPnlConfig {
    /// Master switch — OFF by default; the effective gate is
    /// `order_runtime.enabled && order_leg_pnl.enabled`.
    #[serde(default)]
    pub enabled: bool,
    /// Bounded channel capacity between the emit seams and the consumer.
    #[serde(default = "default_order_leg_pnl_channel_capacity")]
    pub channel_capacity: usize,
}

impl Default for OrderLegPnlConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            channel_capacity: default_order_leg_pnl_channel_capacity(),
        }
    }
}

fn default_order_leg_pnl_channel_capacity() -> usize {
    2048
}

/// `[order_update_events]` — full-fidelity order/position PUSH-event
/// capture (ORDER-EVT-01; `.claude/rules/project/order-update-events-error-codes.md`):
/// when enabled, the app spawns one supervised consumer draining the two
/// capture channels (Dhan order updates + Groww order/position push
/// records) into the NEW `order_update_events` / `position_update_events`
/// QuestDB tables. ADDITIVE forensic lane — the lossy 11-field
/// `order_audit` lane and the hint lane are untouched; zero Telegram,
/// zero order-path involvement, cold path only.
///
/// Fail-safe shape: `enabled` is `#[serde(default)]` = `false`, so an
/// absent `[order_update_events]` section (or a TOML written before this
/// PR) disables the capture entirely. `config/base.toml` opts in with
/// `enabled = true`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct OrderUpdateEventsConfig {
    /// Master switch for the full-fidelity push-event capture consumer.
    /// Default OFF (fail-safe).
    #[serde(default)]
    pub enabled: bool,
}

// NOTE: the pure `decide_orders_runtime(cfg, live_fire) -> RuntimeLanes`
// resolver (the 7-row truth table, spec-flags-response FLAG-1) lands in
// PR-A core (`oms/groww/`), NOT here — its first truth-table column is the
// compile-time `groww_orders` cargo feature, which a pure runtime fn over
// a broker-specific config pair cannot express; forcing it into `common`
// would misrepresent the feature gate.

/// 🔷 DHAN pre-trade margin gate (`[dhan_margin_gate]`).
///
/// Fail-safe: an absent section deserializes to DISABLED. Even when
/// `enabled = true`, the REST legs stay dark until the code-change master
/// lock `DHAN_MARGIN_GATE_REST_ALLOWED` (constants.rs) flips with a fresh
/// dated operator quote — config flips alone can never turn the REST legs on.
///
/// Shared-account safety (BruteX co-tenant on the same Dhan account):
/// `tenant_budget_percent` caps EACH entry to at most half of the
/// then-current pooled `availabelBalance` (per-entry, not cumulative);
/// `rest_self_cap_per_sec` self-caps our funds/margin REST usage — the
/// funds/margin endpoints' rate bucket is NOT named by Dhan's docs, so the
/// budget is Assumed Non-Trading (20/sec); the 5/sec default stays ≤ 50%
/// even under the more conservative 10/sec reading; live-probe before
/// raising.
#[derive(Debug, Clone, Deserialize)]
pub struct DhanMarginGateConfig {
    /// Master config gate. Serde default FALSE (absent section = disabled).
    #[serde(default)]
    pub enabled: bool,
    /// PER-ENTRY cap: percent of the THEN-CURRENT pooled account
    /// `availabelBalance` a single entry may consume. Hard-capped at 50
    /// (shared account — never assume the full account margin is ours).
    /// CUMULATIVE our-share is NOT capped — sequential entries each
    /// re-read the balance, so they can cumulatively consume more of the
    /// pool (a cumulative tenant ledger is a flagged follow-up for the
    /// OMS-wiring PR).
    #[serde(default = "default_margin_gate_tenant_budget_percent")]
    pub tenant_budget_percent: u8,
    /// Self-imposed funds/margin REST ceiling (requests/sec). Default 5:
    /// the funds/margin endpoints' rate bucket is NOT named by Dhan's docs
    /// — Assumed Non-Trading (20/sec); a 5/sec default stays ≤ 50% even
    /// under the more conservative 10/sec reading; live-probe before
    /// raising. Hard-capped at 10; minimum 2 (one entry check issues two
    /// REST calls in one burst).
    #[serde(default = "default_margin_gate_rest_self_cap_per_sec")]
    pub rest_self_cap_per_sec: u32,
}

/// Serde default for [`DhanMarginGateConfig::tenant_budget_percent`] — 50,
/// the shared-account hard cap (half the pooled balance is the most our
/// entries may ever consume).
fn default_margin_gate_tenant_budget_percent() -> u8 {
    50
}

/// Serde default for [`DhanMarginGateConfig::rest_self_cap_per_sec`] — 5.
/// The funds/margin endpoints' rate bucket is NOT named by Dhan's docs —
/// Assumed Non-Trading (20/sec); a 5/sec default stays ≤ 50% even under the
/// more conservative 10/sec reading; live-probe before raising.
fn default_margin_gate_rest_self_cap_per_sec() -> u32 {
    5
}

impl Default for DhanMarginGateConfig {
    /// Manual impl so `Default` matches the serde field defaults exactly
    /// (a derived `Default` would zero the budget/cap fields while an
    /// absent `[dhan_margin_gate]` section deserializes them to 50/5).
    fn default() -> Self {
        Self {
            enabled: false,
            tenant_budget_percent: default_margin_gate_tenant_budget_percent(),
            rest_self_cap_per_sec: default_margin_gate_rest_self_cap_per_sec(),
        }
    }
}

impl DhanMarginGateConfig {
    /// Boot-time validation — the shared-account envelope must hold.
    ///
    /// # Errors
    /// Returns a descriptive error when `tenant_budget_percent` is outside
    /// `1..=50` (the Dhan account is pooled with the BruteX co-tenant, so
    /// our entries may never claim more than half the pooled balance) or
    /// when `rest_self_cap_per_sec` is outside `2..=10` (the ceiling is
    /// half of the Assumed Non-Trading 20/sec bucket — the funds/margin
    /// endpoints' bucket is NOT named by Dhan's docs; at least 2 because
    /// one entry check issues two REST calls in one burst).
    pub fn validate(&self) -> Result<()> {
        if !(1..=50).contains(&self.tenant_budget_percent) {
            bail!(
                "dhan_margin_gate.tenant_budget_percent ({}) must be within 1..=50 — the Dhan \
                 account is shared with the BruteX co-tenant, so our entries may never claim \
                 more than half of the pooled available balance",
                self.tenant_budget_percent
            );
        }
        if !(2..=10).contains(&self.rest_self_cap_per_sec) {
            bail!(
                "dhan_margin_gate.rest_self_cap_per_sec ({}) must be within 2..=10 — the \
                 ceiling is half of the ASSUMED Non-Trading 20/sec bucket (the funds/margin \
                 endpoints' bucket is not named by Dhan's docs; the account is shared with \
                 the BruteX co-tenant) and at least 2 (one entry check bursts two REST calls)",
                self.rest_self_cap_per_sec
            );
        }
        Ok(())
    }
}

impl FeedsConfig {
    /// `true` when at least one feed provider is enabled. Boot wiring
    /// uses this to refuse a no-feed configuration (a trading system
    /// with every feed disabled has nothing to do). Pure, O(1).
    #[must_use]
    pub const fn any_enabled(&self) -> bool {
        self.dhan_enabled || self.truedata_enabled
    }
}

// `InMemConfig` / `TickStorageConfig` REMOVED 2026-07-19 (dead-code cleanup —
// BATCH-5): they configured the retired in-memory `TickStorage` store (removed
// with the PrevDayCache/TickStorage sweep). No production reader remained.

/// Container for the `[engine.timeframes]` TOML section. L8 pins the
/// "TF list source" to `config/base.toml`, so this struct exists to
/// give downstream code a stable handle to the configured set without
/// duplicating it in code (`tickvault_app::metrics_catalog::Tf::ALL`
/// already enumerates the 9 TFs at compile time post PR #517; this
/// section pins the runtime override / documentation surface).
#[derive(Debug, Clone, Deserialize, Default)]
pub struct EngineConfig {
    #[serde(default)]
    pub timeframes: TimeframesConfig,
}

/// Wave-5 §K-L6 / L7 / L8 — the canonical list of operator-facing
/// timeframes driven by the in-memory `CascadeFanout`. The default
/// matches `tickvault_app::metrics_catalog::Tf::ALL` exactly (9 entries
/// post PR #517, no seconds-resolution engines, no sub-15m engines
/// other than 1m + 5m).
#[derive(Debug, Clone, Deserialize)]
pub struct TimeframesConfig {
    /// 9 entries by default per PR #517: 1m + 5m + 15m + 30m + 1h..4h + 1d.
    /// Operator may override per environment but the ratchet
    /// `test_engine_timeframes_default_excludes_seconds` blocks any
    /// re-introduction of the seconds-level engines (L7), and the
    /// `tf_symmetry_guard` blocks any re-introduction of the 12 sub-15m
    /// timeframes retired by PR #517.
    #[serde(default = "TimeframesConfig::default_list")]
    pub list: Vec<String>,
}

impl Default for TimeframesConfig {
    fn default() -> Self {
        Self {
            list: Self::default_list(),
        }
    }
}

impl TimeframesConfig {
    /// PR #517 — 9 timeframes, ordered ascending. Mirrors the compile-time
    /// `tickvault_app::metrics_catalog::Tf::ALL` list (the catalog stays
    /// the wire-format source of truth; this list is the runtime-tunable
    /// mirror for documentation + future config overrides). PR #517
    /// retired the 12 sub-15m timeframes (2m..14m) — they are blocked
    /// from re-introduction by `tf_symmetry_guard`.
    #[must_use]
    pub fn default_list() -> Vec<String> {
        vec![
            "1m".to_string(),
            "5m".to_string(),
            "15m".to_string(),
            "30m".to_string(),
            "1h".to_string(),
            "2h".to_string(),
            "3h".to_string(),
            "4h".to_string(),
            "1d".to_string(),
        ]
    }

    /// Returns `true` if the configured list contains a seconds-level
    /// timeframe. L7 explicitly retired all seconds engines; the
    /// ratchet `test_engine_timeframes_default_excludes_seconds`
    /// asserts this returns `false` for the default config.
    #[must_use]
    pub fn contains_seconds_tf(&self) -> bool {
        self.list.iter().any(|tf| tf.ends_with('s'))
    }
}

// PR #4 (2026-05-19): `Depth20RootConfig`, `Depth200RootConfig`,
// `DepthDynamicConfig`, and `DepthDynamicUniverseConfig` retired
// alongside the deleted depth-20/depth-200 pipelines per the
// 4-IDX_I LOCKED_UNIVERSE operator lock
// (.claude/rules/project/websocket-connection-scope-lock.md).

/// Wave 1 C9 feature-flag toggles. Default = `true` for every flag (the
/// new code path is the safe default).
///
/// # Status — flag plumbing only (Phase 1)
///
/// This struct ships the **config plumbing** for the 14 toggles. It does
/// NOT yet guarantee that flipping a flag to `false` reverts to a
/// pre-Wave code path: Wave 1 items 0–4 do their work unconditionally
/// today, and the corresponding flag is read at runtime only by future
/// Wave 2 / Wave 3 PRs that ship the actual runtime branching. Setting
/// `hotpath_async_writers = false` in `config/base.toml` will parse
/// cleanly but does NOT today bring back the deleted `std::fs::write`
/// path — that revert needs a code change.
///
/// The honest C9 rollback contract is:
///
/// 1. The flag exists in the config struct + `[features]` section so an
///    operator override file can carry a `false` value end-to-end.
/// 2. Every Wave 2 / Wave 3 item PR is required to wire its runtime
///    branch on the corresponding flag before merge (enforced by the
///    9-box plan checklist + `feature_flag_rollback_guard.rs`).
/// 3. Default is always `true` so a missing `[features]` section in any
///    override file cannot silently disable a Wave item.
///
/// `feature_flag_rollback_guard.rs` ratchets the three guarantees above.
/// The runtime-branch wiring is OUT of scope for this struct — see each
/// Wave 2 / Wave 3 PR for the per-item `if cfg.features.<flag> { ... }`
/// call sites.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(default)]
pub struct FeaturesConfig {
    /// Wave 1 Item 0 — sync std::fs writers moved to dedicated drain tasks.
    pub hotpath_async_writers: bool,
    /// Wave 1 Item 1 — Phase2EmitGuard panic-on-drop in debug, ERROR in release.
    pub phase2_emit_guard: bool,
    // PR #2 (2026-05-18): `stock_movers_full_universe` and
    // `option_movers_5s` flags retired alongside the deleted movers
    // pipeline.
    /// Wave 1 Item 4 — `previous_close` un-deprecate + segment-routed persist.
    pub previous_close_persist: bool,
    /// Wave 2 Item 5 — main-feed WS idle-sleep until 09:00 IST.
    pub ws_main_sleep_until_open: bool,
    /// Wave 2 Item 6 — depth + order-update WS idle-sleep until 09:00 IST.
    pub ws_depth_ou_sleep_until_open: bool,
    /// Wave 2 Item 7 — fast-boot 60-second deadline with mid-market degraded mode.
    pub fast_boot_60s_deadline: bool,
    // PR-C3 (2026-07-14): `tick_gap_detector_60s_coalesce` (Wave 2 Item 8)
    // retired alongside the deleted tick-gap detector (operator Q4-ii
    // 2026-07-13 — the detector was fed only by the retired Dhan WS lane).
    /// Wave 2 Item 9 — 6 audit tables (subscribe/disconnect/depth/etc).
    pub audit_tables_enabled: bool,
    /// Wave 3 Item 11 — Telegram bucket-coalescer + dispatcher hardening.
    pub telegram_bucket_coalescer: bool,
    /// Wave 3 Item 12 — market-open self-test at 09:15 IST.
    pub market_open_self_test: bool,
    /// Wave 3 Item 13 — composite real-time guarantee score gauge.
    pub realtime_guarantee_score: bool,
    // PR-D (2026-05-26): `historical_fetch_enabled` retired alongside
    // the deleted Dhan historical fetch chain.
}

impl Default for FeaturesConfig {
    fn default() -> Self {
        Self {
            hotpath_async_writers: true,
            phase2_emit_guard: true,
            previous_close_persist: true,
            ws_main_sleep_until_open: true,
            ws_depth_ou_sleep_until_open: true,
            fast_boot_60s_deadline: true,
            audit_tables_enabled: true,
            telegram_bucket_coalescer: true,
            market_open_self_test: true,
            realtime_guarantee_score: true,
        }
    }
}

// PR #2 (2026-05-18): `MoversConfig` struct retired alongside the
// deleted movers pipeline. Under the 4-IDX_I-only universe top-N
// gainers/losers/most-active queries are meaningless.

/// Trading execution mode — controls how orders are routed.
///
/// - `Paper`: Zero HTTP calls. Orders simulated locally with PAPER-{counter} IDs.
///   Use for strategy development with real market data.
/// - `Sandbox`: HTTP calls to `sandbox.dhan.co/v2/`. Orders fill at ₹100 (simulated).
///   Use for API integration testing before going live.
/// - `Live`: HTTP calls to `api.dhan.co/v2/`. Real exchange orders, real money.
///   Requires static IP. Use only when ready for production.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TradingMode {
    /// Local simulation — no HTTP calls, PAPER-{counter} order IDs.
    /// Default: safe — never touch real money.
    #[default]
    Paper,
    /// Dhan sandbox — HTTP to sandbox.dhan.co, orders fill at ₹100.
    Sandbox,
    /// Real trading — HTTP to api.dhan.co, real exchange orders.
    Live,
}

impl TradingMode {
    /// Returns true if this mode makes real HTTP calls to Dhan (sandbox or live).
    pub fn is_http_active(self) -> bool {
        matches!(self, Self::Sandbox | Self::Live)
    }

    /// Returns true if this mode is paper trading (no HTTP calls).
    pub fn is_paper(self) -> bool {
        self == Self::Paper
    }

    /// Returns true if this is the live production mode.
    pub fn is_live(self) -> bool {
        self == Self::Live
    }

    /// Returns true if this is the sandbox testing mode.
    pub fn is_sandbox(self) -> bool {
        self == Self::Sandbox
    }

    /// Returns the display name for logging.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Paper => "paper",
            Self::Sandbox => "sandbox",
            Self::Live => "live",
        }
    }
}

/// Strategy and paper-trading configuration.
#[derive(Debug, Clone, Deserialize)]
pub struct StrategyConfig {
    /// Path to the strategy TOML config file (relative to working directory).
    #[serde(default = "default_strategy_config_path")]
    pub config_path: String,
    /// Trading capital in rupees (for risk engine daily loss calculation).
    #[serde(default = "default_capital")]
    pub capital: f64,
    /// Dry-run mode: when true, NO real orders are placed. All orders are simulated.
    /// DEFAULT: true. This is a developer-only tool.
    /// DEPRECATED: Use `mode` instead. Kept for backward compatibility.
    #[serde(default = "default_dry_run")]
    pub dry_run: bool,
    /// Trading execution mode: paper (local sim), sandbox (Dhan DevPortal), live (real).
    /// Overrides dry_run when set. Default: paper.
    #[serde(default)]
    pub mode: TradingMode,
    /// S6-Step4: Sandbox-only enforcement until this date. If the current
    /// date is BEFORE this value, `mode = Live` is forbidden — the boot
    /// sequence panics. Format: `YYYY-MM-DD`. Default `2099-12-31`
    /// (2026-07-14 re-arm — the old `2026-06-30` default EXPIRED silently;
    /// the sentinel matches production.toml, so going live requires an
    /// explicit config edit with a fresh dated operator quote).
    ///
    /// Set to `1970-01-01` to disable the gate — that EXACT sentinel is
    /// exempt from the loud-expiry tripwire (`expired_live_gates`); any
    /// OTHER configured past date warns at every boot as a likely silent
    /// no-op (the 2026-06-30 incident class).
    #[serde(default = "default_sandbox_only_until")]
    pub sandbox_only_until: String,
}

fn default_sandbox_only_until() -> String {
    // 2026-07-14 re-arm: sentinel matching production.toml — an absent key
    // now means ARMED, never silently expired.
    "2099-12-31".to_string()
}

/// The documented intentional-disable value for `[strategy]
/// sandbox_only_until` (the field doc's canonical "disable this gate"
/// sentinel). Exactly this value is exempt from the loud-expiry tripwire —
/// any OTHER configured past date is treated as accidental expiry and
/// warned about at every boot (review round 1, 2026-07-14).
const SANDBOX_ONLY_UNTIL_DISABLE_SENTINEL: &str = "1970-01-01";

impl Default for StrategyConfig {
    fn default() -> Self {
        Self {
            config_path: default_strategy_config_path(),
            capital: default_capital(),
            dry_run: default_dry_run(),
            mode: TradingMode::default(),
            sandbox_only_until: default_sandbox_only_until(),
        }
    }
}

impl StrategyConfig {
    /// S6-Step4: Returns Ok if the current IST date is past
    /// `sandbox_only_until` OR the trading mode is Paper/Sandbox/DryRun.
    /// Returns Err if Live trading is requested before the cutoff.
    ///
    /// Called at boot from `crates/app/src/main.rs`. A failure here is
    /// FATAL — the process panics rather than risk a real-money order
    /// in the sandbox-only window.
    ///
    /// # Errors
    /// Returns `Err(String)` describing the violation.
    // TEST-EXEMPT: covered by test_sandbox_only_until_blocks_real_orders, test_sandbox_date_parses, test_sandbox_already_past_returns_ok in this module
    pub fn check_sandbox_window(&self, today_ist: chrono::NaiveDate) -> Result<(), String> {
        // Live mode check: only enforce on Live trading.
        if !self.mode.is_live() && self.dry_run {
            return Ok(());
        }
        if !self.mode.is_live() {
            return Ok(());
        }

        let cutoff = chrono::NaiveDate::parse_from_str(&self.sandbox_only_until, "%Y-%m-%d")
            .map_err(|e| {
                format!(
                    "invalid sandbox_only_until '{}': {e}",
                    self.sandbox_only_until
                )
            })?;
        if today_ist <= cutoff {
            return Err(format!(
                "S6-Step4 SANDBOX-ONLY VIOLATION: today is {today_ist}, sandbox_only_until={cutoff}, \
                 mode=Live. Real orders are FORBIDDEN until {cutoff}. Set mode=sandbox or mode=paper, \
                 or wait until {cutoff} passes."
            ));
        }
        Ok(())
    }
}

fn default_strategy_config_path() -> String {
    "config/strategies.toml".to_string()
}

const fn default_capital() -> f64 {
    1_000_000.0
}

const fn default_dry_run() -> bool {
    true
}

/// Trading session timing configuration.
#[derive(Debug, Clone, Deserialize)]
pub struct TradingConfig {
    /// Market open time in IST (e.g., "09:00:00").
    pub market_open_time: String,
    /// Market close time in IST (e.g., "15:30:00").
    pub market_close_time: String,
    /// Order submission cutoff in IST (e.g., "15:29:00").
    ///
    /// NOT ENFORCED: boot checks its format and nothing else reads it, so it
    /// stops no order. It must be wired into the order path before live orders.
    pub order_cutoff_time: String,
    /// Data collection start time in IST (e.g., "09:00:00").
    pub data_collection_start: String,
    /// Data collection end time in IST (e.g., "16:00:00").
    pub data_collection_end: String,
    /// Timezone identifier (always "Asia/Kolkata").
    pub timezone: String,
    /// Maximum orders per second (SEBI limit).
    pub max_orders_per_second: u32,
    /// NSE trading holidays with names for display.
    /// Source: official NSE circular (update annually).
    #[serde(default)]
    pub nse_holidays: Vec<NseHolidayEntry>,
    /// Muhurat Trading dates — special sessions on otherwise closed days,
    /// each with its NSE session times (the one source the box schedule,
    /// the deploy freeze and the liveness alarm arming are pinned to).
    #[serde(default)]
    pub muhurat_trading_dates: Vec<MuhuratTradingEntry>,
    /// NSE mock trading session dates (Saturdays, ~monthly).
    /// Source: NSE Contingency Drill / Mock Trading Calendar (update annually).
    /// Mock sessions are NOT real trading days — no real orders, no settlement.
    /// Used for operational awareness and system testing readiness.
    #[serde(default)]
    pub nse_mock_trading_dates: Vec<NseHolidayEntry>,
}

/// A single NSE holiday or Muhurat trading date with display name.
#[derive(Debug, Clone, Deserialize)]
pub struct NseHolidayEntry {
    /// Date in YYYY-MM-DD format (IST).
    pub date: String,
    /// Human-readable holiday name for display.
    pub name: String,
}

/// One NSE Muhurat trading date with its session times (IST).
///
/// The times are the ONE source of truth for the Muhurat session: the
/// terraform `muhurat_sessions` variable must carry the same values (pinned
/// by `crates/aws-lambdas/tests/muhurat_window_wiring_guard.rs`). NSE
/// announces them in a separate circular weeks before Diwali, so both may be
/// empty until then (the box is then not started for the session).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct MuhuratTradingEntry {
    /// Date in YYYY-MM-DD format (IST).
    pub date: String,
    /// Human-readable name for display.
    pub name: String,
    /// Session start, `HH:MM` IST (the pre-open start). Empty = not yet
    /// published by NSE.
    #[serde(default)]
    pub session_start_ist: String,
    /// Session end, `HH:MM` IST. Empty = not yet published by NSE.
    #[serde(default)]
    pub session_end_ist: String,
}

/// Dhan API and WebSocket connection configuration.
#[derive(Debug, Clone, Deserialize)]
pub struct DhanConfig {
    /// WebSocket V2 binary feed URL.
    pub websocket_url: String,
    /// Order update WebSocket URL (JSON-based, separate from binary feed).
    pub order_update_websocket_url: String,
    /// REST API base URL (for trading, data, renewal).
    pub rest_api_base_url: String,
    /// Sandbox API base URL (for sandbox mode order testing).
    /// Set in config/base.toml — no default in code (must come from config).
    #[serde(default)]
    pub sandbox_base_url: String,
    /// Auth base URL (for token generation — separate from REST API).
    /// Dhan uses `https://auth.dhan.co` for authentication endpoints.
    pub auth_base_url: String,
    /// Primary instrument CSV download URL.
    pub instrument_csv_url: String,
    /// Fallback instrument CSV download URL.
    pub instrument_csv_fallback_url: String,
    /// Maximum instruments per WebSocket connection.
    pub max_instruments_per_connection: usize,
    /// Maximum concurrent WebSocket connections.
    pub max_websocket_connections: usize,
}

/// QuestDB connection configuration.
#[derive(Debug, Clone, Deserialize)]
pub struct QuestDbConfig {
    /// QuestDB Docker hostname.
    pub host: String,
    /// HTTP API port (web console + REST).
    pub http_port: u16,
    /// PostgreSQL wire protocol port.
    pub pg_port: u16,
    /// InfluxDB Line Protocol port (high-speed ingestion).
    pub ilp_port: u16,
}

/// Partition retention configuration (separate from QuestDbConfig to avoid breaking existing code).
///
/// 2026-07-13 (disk-pressure remediation): grew the archive→verify→drop knobs.
/// Two retention classes exist:
/// - **market-data** (`ticks` + the 21 `candles_*` tables) → `market_data_hot_days`
/// - **everything else** (audit / daily-data tables) → `retention_days`
///
/// The destructive archive→verify→drop leg is gated on `archive_enabled`
/// (serde default **false**), so a config rollback (`archive_enabled = false`,
/// or simply deleting the key) restores the legacy detach-only behaviour
/// instantly. `market_data_hot_days` defaulting to 15 is safe-by-default
/// precisely BECAUSE the flow is fail-closed: nothing is ever dropped unless
/// its S3 copy has been row-count- and size-verified, and nothing at all
/// happens while `archive_enabled` is false.
#[derive(Debug, Clone, Deserialize)]
pub struct PartitionRetentionConfig {
    /// Hot partition retention in days for the STANDARD class (audit /
    /// daily-data tables). Partitions older than this are detached (legacy
    /// path) or archived→verified→dropped (when `archive_enabled`).
    /// Default: 90 days. Set to 0 to disable auto-detach.
    #[serde(default = "default_retention_days")]
    pub retention_days: u32,
    /// Hot window in days for the HIGH-VOLUME market-data class (`ticks` +
    /// the 21 `candles_*` tables + the per-minute chain tables since
    /// 2026-07-16). 90 days of ticks (~135+ GB) can never fit the volume —
    /// the hot window must be shorter, with S3 as the durable long-term
    /// store (aws-budget.md §5 hot-window-on-EBS doctrine; SEBI retention
    /// satisfied by the S3 copy). Default 35 since 2026-07-16 (was 14) —
    /// the operator's minimum-one-month spot window demand ("our entire
    /// one month should be stored and fetched from questdb even before
    /// premarket"). Only consulted when `archive_enabled = true`; clamped
    /// to a hard MIN_HOT_DAYS=2 floor at use (today + yesterday are
    /// untouchable).
    #[serde(default = "default_market_data_hot_days")]
    pub market_data_hot_days: u32,
    /// Hot window in days for the DEPTH class (`market_depth` — the common
    /// depth-20 + depth-200 table, 2026-08-15).
    ///
    /// Its own knob because depth is an order of magnitude heavier than
    /// anything else the box stores. Measured over the 24,000-second session
    /// at 72 B/row: ~21 GB/DAY at one snapshot per second per instrument,
    /// ~104 GB/day at five. The market-data window of 35 days would therefore
    /// commit **735 GB minimum** on a 100 GB root — the sweep would never fire
    /// before the disk died, and a full disk drops EVERYTHING, not just depth.
    ///
    /// Default 3: today, yesterday, and one day of slack for a sweep that was
    /// skipped because the box was down. Clamped to the same hard MIN_HOT_DAYS
    /// floor at use, so today and yesterday stay untouchable even at 0.
    ///
    /// This is NOT a retention reduction. Every partition is exported,
    /// uploaded and row-count-VERIFIED in S3 before it is dropped from EBS, so
    /// the data is retained in full — only the hot window on local disk is
    /// short. A drop without a verified S3 copy cannot happen; the leg is
    /// fail-closed by construction.
    #[serde(default = "default_depth_hot_days")]
    pub depth_hot_days: u32,
    /// Hot window in days for the INTRADAY class — `ticks` plus the five
    /// second-level candle tables (`candles_1s`/`5s`/`10s`/`15s`/`30s`).
    ///
    /// Its own knob since 2026-08-19, on an operator directive that separates
    /// two things the old single `market_data_hot_days` window conflated:
    /// *"for depth or whatever it is only current day, worst case busy day …
    /// when it comes to historical we will just have minute levels, because
    /// indicators, strategies and minute level of all these historical"*.
    ///
    /// Why it cannot share the market-data window: at the 25,000-instrument
    /// target `ticks` runs ~14 GB/day and the second-level candles are the
    /// heaviest tables on the box after depth. Holding either for 35 days
    /// commits several hundred GB on a 200 GB root, and a full disk stops
    /// EVERY table — the same reasoning that gave `market_depth` its own knob
    /// on 2026-08-15, applied to the class directly beneath it.
    ///
    /// Minute-and-above candles are deliberately NOT in this class: they are
    /// the history indicators and strategies read, they are two orders of
    /// magnitude smaller per day, and they keep `market_data_hot_days`.
    ///
    /// This is NOT a retention cut. Every partition is exported, uploaded and
    /// row-count-VERIFIED in S3 before it leaves EBS, and the floor clamps to
    /// `MIN_HOT_DAYS` so today and yesterday stay local and untouchable.
    #[serde(default = "default_intraday_hot_days")]
    pub intraday_hot_days: u32,
    /// Master gate for the archive→verify→drop leg. serde default FALSE so
    /// the destructive behaviour must be explicitly configured on
    /// (config/base.toml sets it true for prod); flipping it off restores
    /// the legacy detach-only cycle byte-identically.
    #[serde(default)]
    pub archive_enabled: bool,
    /// S3 bucket receiving verified partition archives. Empty (the default)
    /// = derive `tv-<env>-cold` from TV_ENVIRONMENT/ENVIRONMENT (prod →
    /// `tv-prod-cold`, the bucket the instance role already reads/writes).
    #[serde(default)]
    pub archive_bucket: String,
    /// Per-run bound on archived partitions (oldest first) so the first
    /// catch-up sweep (weeks of hourly ticks partitions) converges over a
    /// few post-market runs instead of overrunning the 16:30 IST box stop.
    /// 0 = unlimited.
    #[serde(default = "default_max_partitions_per_run")]
    pub max_partitions_per_run: u32,
    /// Master gate for PRESSURE-triggered archival (2026-08-19, feed-hardening
    /// Item 5). serde default FALSE — an absent block is byte-identical to the
    /// pre-2026-08-19 behaviour, and the supervised task is not even spawned.
    ///
    /// Why it exists: the daily archive leg above is triggered by partition
    /// AGE and runs ONCE, post-market. At the authorized scale the modelled
    /// tick volume fills a 100 GB volume in ~16 hours — inside the 2-day
    /// minimum eligibility window and hours before the post-market run — so
    /// the age-triggered leg can never fire in time. A full volume stops
    /// EVERY writer, so the failure is "today's capture stops", not "old data
    /// lingers".
    ///
    /// This gate adds a TRIGGER, never a delete path: the pressure loop calls
    /// the same `archive_and_drop_old_partitions` whose `VerifiedArchive`
    /// type-state makes a drop-without-verified-S3-copy unrepresentable.
    #[serde(default)]
    pub pressure_archive_enabled: bool,
    /// Used-percentage at or above which a pressure episode STARTS.
    ///
    /// 75 leaves a quarter of the volume as runway while an episode works —
    /// the export reads and the gzip temp file both need free space, so a
    /// threshold too close to full would leave the remediation itself unable
    /// to run.
    #[serde(default = "default_pressure_high_water_pct")]
    pub pressure_high_water_pct: u8,
    /// Used-percentage strictly below which a pressure episode ENDS.
    ///
    /// MUST be below `pressure_high_water_pct` — the gap is the hysteresis
    /// band that stops a volume hovering at the threshold from thrashing
    /// QuestDB with export queries mid-session. Validated at use, not merely
    /// documented: an inverted pair disables the trigger loudly rather than
    /// oscillating.
    #[serde(default = "default_pressure_low_water_pct")]
    pub pressure_low_water_pct: u8,
    /// Hot window in days used ONLY while a pressure episode is active.
    ///
    /// Still clamped to the same hard `MIN_HOT_DAYS = 2` floor as every other
    /// class, so today's and yesterday's partitions stay untouchable AT ANY
    /// PRESSURE. That floor is not tunable and is the reason this knob cannot
    /// rescue a volume that two days of data alone would overflow — in that
    /// case the loop escalates loudly instead of deleting.
    #[serde(default = "default_pressure_hot_days")]
    pub pressure_hot_days: u32,
    /// Minimum seconds between the END of one pressure episode and the start
    /// of the next. Bounds mid-session export load when usage sits near the
    /// high-water mark for a long stretch.
    #[serde(default = "default_pressure_min_interval_secs")]
    pub pressure_min_interval_secs: u64,
    /// Archive passes allowed within one episode before escalating.
    ///
    /// Bounded so a volume that cannot be relieved (nothing eligible, or S3
    /// unreachable so nothing verifies) reaches the loud Critical escalation
    /// instead of exporting in a loop forever.
    #[serde(default = "default_pressure_max_passes")]
    pub pressure_max_passes: u32,
    /// One trading session's disk burn, in bytes — the runway trigger's only
    /// input, and `0` (the default) leaves that trigger switched OFF.
    ///
    /// Every other threshold in this struct is a PERCENTAGE of the volume, and
    /// 2026-08-28 proved that is the wrong unit for deciding whether the next
    /// session survives. That day burned 138 GB and ended at 55% free: a
    /// healthy-looking disk roughly one session from full, with the shed gate
    /// (which arms at 15% free) never coming close. Worse, growing the volume
    /// pushes every percentage threshold FURTHER AWAY in bytes while the daily
    /// burn is unchanged — so the obvious remedy disarms the safety net.
    ///
    /// Set to the MEASURED burn of a real session, never an estimate: the
    /// number decides what the box stops capturing, and a guess that is too
    /// large sheds depth on an ordinary afternoon. Leaving it at `0` keeps
    /// behaviour byte-identical to the percentage-only gate.
    ///
    /// See `tickvault_common::ingest_shed::SESSION_BURN_BYTES_DEFAULT`.
    #[serde(default = "default_ingest_shed_session_burn_bytes")]
    pub ingest_shed_session_burn_bytes: u64,
    /// Hours of `market_depth` to keep on local disk during a pressure
    /// episode. `0` (the default) disables hour-granular archival entirely.
    ///
    /// # Why this exists
    ///
    /// Every other window in this struct is measured in DAYS, and the pressure
    /// path floors at 2 of them. `market_depth` writes ~13 GB per HOUR. So a
    /// mid-session pressure episode has, by construction, nothing it is
    /// allowed to reclaim: today's partitions are ineligible until tomorrow,
    /// and if the post-close daily leg already ran, yesterday's are gone. The
    /// archiver is not failing — it is being asked a question whose answer is
    /// always "nothing", while the disk fills at 13 GB an hour.
    ///
    /// Archiving by the HOUR is what the 2026-08-15 depth authorization
    /// already describes: *"every row is written, verified in S3, and only
    /// then dropped from EBS. Nothing is missed, hidden, or wiped — the hot
    /// window on local disk is simply short."* This is that policy, built.
    ///
    /// # Why only depth
    ///
    /// `market_depth.ts` is the ARRIVAL instant, so it is monotone and a
    /// closed hour is genuinely closed. `ticks.ts` is the exchange LAST-TRADE
    /// time and ~10% of a session's ticks land more than an hour late, into
    /// partitions that are already closed — hour-archiving `ticks` would race
    /// live writes against a detach. The allowlist that enforces this is
    /// `partition_archive::ARRIVAL_STAMPED_HOUR_TABLES`, and `ticks` is not
    /// on it.
    ///
    /// Clamped up to `partition_archive::MIN_HOT_HOURS` (4) when non-zero, for
    /// WAL replay: a replayed frame carries its ORIGINAL receipt, so a
    /// mid-session restart is the one writer that can move backwards.
    ///
    /// At 6 hours a 09:00-17:30 session can reclaim roughly 78 GB without a
    /// single row leaving the system — it moves to S3 first and is verified
    /// there before anything is dropped.
    #[serde(default = "default_depth_hot_hours")]
    pub depth_hot_hours: u32,
    // ---- PR AA (owner Quote 51, 2026-11-07): the box copies to S3 and
    // ---- deletes by itself. Added in step 1 with their defaults; each is
    // ---- read by the step named on it. Until then none changes behaviour.
    /// Longest the archiver waits, per hour-path partition, for QuestDB to
    /// apply every WAL transaction that existed when it took its snapshot
    /// (step 2). On timeout the partition is kept and counted.
    #[serde(default = "default_archive_wal_snapshot_wait_secs")]
    pub archive_wal_snapshot_wait_secs: u64,
    /// Longest the archiver waits for every writer that can post into an old
    /// hour (WAL replay, spill replay, the after-close depth pass) to stand
    /// aside (step 2). On timeout the partition is kept and counted.
    #[serde(default = "default_archive_quiesce_wait_secs")]
    pub archive_quiesce_wait_secs: u64,
    /// Rollback switch for the hour path on `tick_quotes`,
    /// `market_depth_book` and `feed_aux_packets` (step 3). `false` keeps
    /// them on their day windows.
    #[serde(default = "default_archive_switch_on")]
    pub pressure_hour_tables_enabled: bool,
    /// Whether `ticks` joins the hour path (step 3). Ships `false`: a live
    /// tick can land in an earlier hour of the day, so `ticks` stays on its
    /// day window until the owner decides otherwise.
    #[serde(default)]
    pub ticks_hour_path_enabled: bool,
    /// `market_depth` keeps its existing forced hour path under pressure
    /// while a depth spill file is still pending (today's behaviour, shipped
    /// 2026-09-01), until the owner decides (step 3).
    #[serde(default = "default_archive_switch_on")]
    pub market_depth_force_with_spill_pending: bool,
    /// Pressure also starts when the disk is projected to fill before the
    /// stop (step 4). `false` restores the used-percentage trigger alone.
    #[serde(default = "default_archive_switch_on")]
    pub pressure_projected_fill_enabled: bool,
    /// The projected-fill trigger starts an episode only at or above this
    /// used percentage (step 4).
    #[serde(default = "default_pressure_projected_min_used_pct")]
    pub pressure_projected_min_used_pct: u8,
    /// The daily leg keeps running after the close until free space reaches
    /// at least this percentage of the disk (step 5).
    #[serde(default = "default_daily_free_target_pct")]
    pub daily_free_target_pct: u8,
    /// The daily leg's free-space target is also at least this percentage of
    /// the p95 bytes one session wrote (step 5; 150 = 1.5 sessions).
    #[serde(default = "default_daily_free_target_session_multiplier_pct")]
    pub daily_free_target_session_multiplier_pct: u32,
    /// The session size the daily target uses until five days are measured
    /// (step 5): 40 GiB.
    #[serde(default = "default_daily_free_target_fallback_session_bytes")]
    pub daily_free_target_fallback_session_bytes: u64,
    /// Whether the after-close drain hold also counts bytes still waiting to
    /// be copied to S3 and dropped (step 6). Never past 07:30 IST.
    #[serde(default = "default_archive_switch_on")]
    pub drain_hold_counts_archive: bool,
    /// The daily Brutex export (owner Quote 60, 2026-11-14): after the
    /// close, day D's tick, quote, aux, depth and candle partitions are
    /// written to their canonical archive keys (create-only, rows ordered by
    /// the DEDUP key), then a manifest and a `DONE` marker under
    /// `questdb-partitions/_daily/<D>/`, and the archiver's amend records
    /// for copies a manifest may not name. `false` turns those off; the
    /// archiver's DEDUP-key ordering does not follow the switch (it sorts only
    /// against an existing canonical object, outside the trading-day window).
    /// Never deletes or overwrites.
    #[serde(default)]
    pub brutex_export_enabled: bool,
    /// IST days (`YYYY-MM-DD`) HELD out of the archiver (day, hour and
    /// pressure passes, for `ticks`, `tick_quotes`, `feed_aux_packets` and
    /// `candles_*`), the Brutex export (forced and last-chance runs too) and
    /// the cross-check past-day catch-up, until a verified repair writes
    /// `data/state/day-repair/<day>.done` (daily-universe Quote 63,
    /// 2026-11-20). Empty by default; `config/base.toml` lists 2026-11-20.
    /// Never set `archive_enabled = false` to hold a day: that path drops
    /// partitions without a copy. An entry that is not a date does not stop
    /// the boot (that would stop the live capture): it holds EVERY day, with
    /// one coded error per process, until fixed.
    #[serde(default)]
    pub held_days: Vec<String>,
    /// Copy each day's order tables, and the paper book's safety file, off
    /// the box the same day (`order-records/<day>/` and `state-backup/` in
    /// the cold bucket), and read one old day back once a month
    /// (`order_records_boot`). Create-only; never drops, changes or deletes
    /// anything. Needs `archive_enabled`.
    #[serde(default)]
    pub order_records_enabled: bool,
    /// The monthly read-back also loads a sample of each file into a scratch
    /// table (`restore_drill_<table>`, created and dropped by the drill) and
    /// compares it. Off until one run was watched on the live QuestDB.
    #[serde(default)]
    pub order_restore_load_enabled: bool,
    /// IST days (`YYYY-MM-DD`) whose order rows are put back into QuestDB from
    /// their sealed copy, when QuestDB holds fewer rows than the seal (a new
    /// or lost disk). Empty by default and always, except during a recovery
    /// (`docs/runbooks/aws-disaster-recovery.md` §5b). A day whose rows are
    /// still there is left alone.
    #[serde(default)]
    pub restore_order_days: Vec<String>,
    /// Internal marker: this config drives a DISK-PRESSURE archive pass.
    ///
    /// NOT a config knob. `#[serde(skip)]` means no TOML can set it and an
    /// absent field is `false`, so the only way it becomes true is
    /// `disk_pressure_boot::pressure_config`, which builds the config for a
    /// pressure pass and nothing else.
    ///
    /// It exists because the archiver's hour-granular window is deferred
    /// whenever a spill replay might be in flight, and under sustained disk
    /// pressure that guard becomes self-defeating: the spill dirs are
    /// non-empty BECAUSE the disk is full, so the one table that can be
    /// reclaimed hourly (`market_depth`) falls back to a 2-day window, the
    /// pass reclaims nothing, and the disk stays full. Measured 2026-09-01:
    /// `market_depth` held 185.7 GB in 10 hourly partitions against a
    /// configured 4-hour window, on a 93%-full volume.
    ///
    /// The deferral is defence-in-depth, not the primary defence. The primary
    /// defence is the export -> post-export recount -> HeadObject verify
    /// chain, which is fail-closed: a partition whose row count moved between
    /// export and recount fails verification and is KEPT. Under pressure the
    /// alternative to a narrow, already-guarded race is a full volume, which
    /// WAL-suspends every table at once.
    #[serde(skip)]
    pub under_disk_pressure: bool,
}

impl Default for PartitionRetentionConfig {
    fn default() -> Self {
        Self {
            retention_days: default_retention_days(),
            market_data_hot_days: default_market_data_hot_days(),
            depth_hot_days: default_depth_hot_days(),
            intraday_hot_days: default_intraday_hot_days(),
            archive_enabled: false,
            archive_bucket: String::new(),
            max_partitions_per_run: default_max_partitions_per_run(),
            pressure_archive_enabled: false,
            pressure_high_water_pct: default_pressure_high_water_pct(),
            pressure_low_water_pct: default_pressure_low_water_pct(),
            pressure_hot_days: default_pressure_hot_days(),
            pressure_min_interval_secs: default_pressure_min_interval_secs(),
            pressure_max_passes: default_pressure_max_passes(),
            ingest_shed_session_burn_bytes: default_ingest_shed_session_burn_bytes(),
            depth_hot_hours: default_depth_hot_hours(),
            archive_wal_snapshot_wait_secs: default_archive_wal_snapshot_wait_secs(),
            archive_quiesce_wait_secs: default_archive_quiesce_wait_secs(),
            pressure_hour_tables_enabled: true,
            ticks_hour_path_enabled: false,
            market_depth_force_with_spill_pending: true,
            pressure_projected_fill_enabled: true,
            pressure_projected_min_used_pct: default_pressure_projected_min_used_pct(),
            daily_free_target_pct: default_daily_free_target_pct(),
            daily_free_target_session_multiplier_pct:
                default_daily_free_target_session_multiplier_pct(),
            daily_free_target_fallback_session_bytes:
                default_daily_free_target_fallback_session_bytes(),
            drain_hold_counts_archive: true,
            brutex_export_enabled: false,
            held_days: Vec::new(),
            order_records_enabled: false,
            order_restore_load_enabled: false,
            restore_order_days: Vec::new(),
            under_disk_pressure: false,
        }
    }
}

/// PR AA: the four switches that ship ON (each a rollback lever).
const fn default_archive_switch_on() -> bool {
    true
}

/// PR AA: five minutes for QuestDB to apply the snapshot's transactions.
const fn default_archive_wal_snapshot_wait_secs() -> u64 {
    300
}

/// PR AA: two minutes for the old-hour writers to stand aside.
const fn default_archive_quiesce_wait_secs() -> u64 {
    120
}

/// PR AA: the projected-fill trigger needs the disk at least half used.
const fn default_pressure_projected_min_used_pct() -> u8 {
    50
}

/// PR AA: after the close, free at least 30% of the disk.
const fn default_daily_free_target_pct() -> u8 {
    30
}

/// PR AA: after the close, free at least 1.5 × the p95 session bytes.
const fn default_daily_free_target_session_multiplier_pct() -> u32 {
    150
}

/// PR AA: 40 GiB per session until five sessions are measured.
const fn default_daily_free_target_fallback_session_bytes() -> u64 {
    40 * 1024 * 1024 * 1024
}

/// Hour-granular depth archival ships OFF: it changes what sits on local
/// disk, and it cannot be exercised against a real QuestDB from a dev box.
const fn default_depth_hot_hours() -> u32 {
    0
}

/// The runway trigger ships INERT: an unmeasured burn must never decide
/// what the box stops capturing.
const fn default_ingest_shed_session_burn_bytes() -> u64 {
    // Re-exported rather than restated, so the config default and the
    // decision function that reads it can never drift apart.
    crate::ingest_shed::SESSION_BURN_BYTES_DEFAULT
}

/// Default retention: 90 days of hot data.
const fn default_retention_days() -> u32 {
    90
}

/// Default market-data hot window: 35 days (2026-07-16 operator directive
/// — one month of spot history + weekend slack; was 14). Inert unless
/// `archive_enabled`; safe-by-default because the archive→verify→drop flow
/// is fail-closed (no verified S3 copy ⇒ no drop).
/// Default MARKET-DATA hot window: **15 days** (2026-08-19, operator approval
/// — "i believ its betetr to have 15 dyas ... trim minute history 35->15
/// days"). Was 35 from the 2026-07-16 directive.
///
/// This is the operator scope call that `config/base.toml` had FLAGGED and
/// deliberately left un-taken: the executor may not shorten a window an
/// operator directive set. It is taken now, by the operator.
///
/// The class holds only minute-and-above candles since the 2026-08-19
/// Intraday split, so this window no longer governs ticks or the sixteen
/// sub-minute tables — it governs exactly the history the indicator and
/// strategy paths warm up from, which is why 15 days is a judgement about
/// warmup depth rather than about disk.
///
/// Measured basis (2026-08-18, live): all eight minute-and-above candle
/// tables together run ~0.3 GB/day at the live ~4,565-SID universe, so
/// 35 -> 15 frees ~6 GB today and ~33 GB at the 25,000-instrument target.
///
/// NOT a retention cut: every partition is exported, uploaded and
/// row-count-VERIFIED in S3 before it leaves EBS. Only the local hot window
/// shortens; the history itself is kept in full.
const fn default_market_data_hot_days() -> u32 {
    15
}

/// Default depth hot window: 3 days. See `depth_hot_days` for the arithmetic
/// — at ~21 GB/day the 35-day market-data window would commit 735 GB on a
/// 100 GB root, so the sweep would never fire before the disk filled.
const fn default_depth_hot_days() -> u32 {
    3
}

/// Default INTRADAY hot window: 2 days = the `MIN_HOT_DAYS` floor itself —
/// today plus yesterday, which is the smallest window the sweep can honour
/// without risking a partition that is still being written.
///
/// The operator's directive is "current day only"; 2 is what that means in
/// practice, because a day-partitioned table's current partition cannot be
/// dropped while rows are still landing in it. Setting this to 0 or 1 changes
/// nothing — `effective_hot_days` clamps to the same floor.
const fn default_intraday_hot_days() -> u32 {
    2
}

/// Default per-run archive bound: 200 partitions. At ~8–24 hourly ticks
/// partitions + ~22 daily candle partitions per aged-out day, one run covers
/// several days of backlog while staying far inside the post-market window.
const fn default_max_partitions_per_run() -> u32 {
    200
}

/// Default pressure entry threshold: 75% used.
///
/// The remediation itself needs headroom — the export streams a gzip temp
/// file under `data/tmp/partition-archive/` before anything is dropped — so
/// the trigger has to fire while there is still room to work. A quarter of
/// the volume is that room.
const fn default_pressure_high_water_pct() -> u8 {
    75
}

/// Default pressure exit threshold: 60% used.
///
/// 15 points below the entry mark. The band is the anti-thrash mechanism: an
/// episode that ended at 74% would restart on the next poll.
const fn default_pressure_low_water_pct() -> u8 {
    60
}

/// Default pressure hot window: 2 days — the `MIN_HOT_DAYS` floor itself.
///
/// Under pressure we compress the window as far as it is ALLOWED to go and
/// no further. Setting this lower changes nothing (the clamp holds); it is
/// expressed as 2 rather than 0 so the config states the real behaviour
/// instead of relying on a clamp the reader has to go find.
const fn default_pressure_hot_days() -> u32 {
    2
}

/// Default cooldown between pressure episodes: 15 minutes.
const fn default_pressure_min_interval_secs() -> u64 {
    900
}

/// Default passes per episode: 4.
///
/// Each pass archives up to `max_partitions_per_run` partitions, so four
/// passes is a substantial reclaim; if that has not moved the needle, the
/// volume is not recoverable by retention and the operator needs to hear so.
const fn default_pressure_max_passes() -> u32 {
    4
}

// `ValkeyConfig` struct + `default_valkey_password` helper DELETED in
// #O4 (2026-05-24). Valkey removed from the runtime; the dual-instance
// lock moved to AWS SSM Parameter Store in PR #764.

// `PrometheusConfig` struct DELETED in #O5 (2026-05-30) — Prometheus container removed in #O3.

/// Network timeout and retry configuration.
#[derive(Debug, Clone, Deserialize)]
pub struct NetworkConfig {
    /// HTTP request timeout in milliseconds.
    pub request_timeout_ms: u64,
    /// WebSocket connection timeout in milliseconds.
    pub websocket_connect_timeout_ms: u64,
    /// Initial retry delay in milliseconds (exponential backoff).
    pub retry_initial_delay_ms: u64,
    /// Maximum retry delay in milliseconds.
    pub retry_max_delay_ms: u64,
    /// Maximum number of retry attempts.
    pub retry_max_attempts: u32,
}

/// JWT token lifecycle configuration.
#[derive(Debug, Clone, Deserialize)]
pub struct TokenConfig {
    /// Hours before expiry to trigger token refresh.
    pub refresh_before_expiry_hours: u64,
    /// Token validity duration in hours.
    pub token_validity_hours: u64,
}

/// Risk management configuration.
#[derive(Debug, Clone, Deserialize)]
pub struct RiskConfig {
    /// Maximum allowed daily loss as percentage of capital.
    pub max_daily_loss_percent: f64,
    /// Maximum position size in lots.
    pub max_position_size_lots: u32,
}

/// Logging configuration.
#[derive(Debug, Clone, Deserialize)]
pub struct LoggingConfig {
    /// Log level filter (trace, debug, info, warn, error).
    pub level: String,
    /// Log output format (json, pretty).
    pub format: String,
    /// Write logs to stdout (IntelliJ console / docker logs).
    /// Default: false — prevents unbounded console buffer growth.
    /// File logging (`data/logs/`) is always active regardless of this flag.
    #[serde(default)]
    pub log_to_stdout: bool,
}

/// API server configuration.
#[derive(Debug, Clone, Deserialize)]
pub struct ApiConfig {
    /// Bind address for the HTTP server.
    pub host: String,
    /// HTTP server port.
    pub port: u16,
    /// Allowed CORS origins. Defaults to localhost dev origins.
    #[serde(default = "default_allowed_origins")]
    pub allowed_origins: Vec<String>,
    // `movers_v2_enabled` knob removed 2026-07-06 (audit finding) — the
    // `/api/movers?v=2` route it gated was deleted with the movers
    // pipeline in AWS-lifecycle PR #2 (2026-05-18); the knob had zero
    // runtime reads since.
}

fn default_allowed_origins() -> Vec<String> {
    vec![
        "http://localhost:3000".to_string(),
        "http://localhost:3001".to_string(),
    ]
}

/// Instrument CSV download and universe build configuration.
#[derive(Debug, Clone, Deserialize)]
pub struct InstrumentConfig {
    /// Time of day (IST) to download fresh instrument CSV. Format: "HH:MM:SS".
    pub daily_download_time: String,
    /// Directory path for caching the last successful CSV download.
    pub csv_cache_directory: String,
    /// Cached CSV filename.
    pub csv_cache_filename: String,
    /// Download timeout in seconds (overrides network timeout for this large file).
    pub csv_download_timeout_secs: u64,
    /// Start of instrument build window (IST). Format: "HH:MM:SS".
    pub build_window_start: String,
    /// End of instrument build window (IST). Format: "HH:MM:SS".
    pub build_window_end: String,
}

/// Notification (Telegram alert) configuration.
///
/// Secrets (bot token, chat ID) come from SSM — never in config.
/// This struct holds non-secret settings only.
#[derive(Debug, Clone, Deserialize)]
pub struct NotificationConfig {
    /// Telegram Bot API base URL.
    pub telegram_api_base_url: String,
    /// HTTP send timeout in milliseconds for notification POSTs.
    pub send_timeout_ms: u64,
    /// Enable SMS alerts via AWS SNS for Critical/High severity events.
    /// Phone number is fetched from SSM at `/tickvault/{env}/sns/phone-number`.
    pub sns_enabled: bool,
    /// Telegram UX Overhaul (2026-07-07) kill switch #1: episode live-edit
    /// coalescing (one incident = one live-edited bubble). `false` makes
    /// the `episode_key()` consultation a no-op → byte-identical legacy
    /// per-event dispatch.
    #[serde(default = "default_notification_episode_mode")]
    pub episode_mode: bool,
    /// Telegram UX Overhaul (2026-07-07) kill switch #2: LOW/MEDIUM digest
    /// window (seconds) during market hours. Clamped to
    /// [`NOTIFICATION_DIGEST_WINDOW_MIN_SECS`, `NOTIFICATION_DIGEST_WINDOW_MAX_SECS`]
    /// via [`Self::digest_window_secs_clamped`]. `60` == legacy 60s
    /// coalescing behavior.
    #[serde(default = "default_notification_digest_window_secs")]
    pub digest_window_secs: u64,
    /// Boot bubble (2026-07-09 operator escalation) kill switch: ONE
    /// consolidated, live-edited boot checklist bubble per boot. `false`
    /// routes the boot milestones back through their unchanged legacy
    /// immediate dispatch (per-event spray) WITHOUT touching the
    /// `episode_mode` WS-episode machinery.
    #[serde(default = "default_notification_boot_bubble")]
    pub boot_bubble: bool,
}

/// Lower clamp bound for `[notification] digest_window_secs` (== the legacy
/// 60s coalescer window, i.e. "digest off" behavior).
pub const NOTIFICATION_DIGEST_WINDOW_MIN_SECS: u64 = 60;

/// Upper clamp bound for `[notification] digest_window_secs` — one hour;
/// anything longer would hide LOW/MEDIUM signal for an entire session.
pub const NOTIFICATION_DIGEST_WINDOW_MAX_SECS: u64 = 3600;

fn default_notification_episode_mode() -> bool {
    true
}

fn default_notification_boot_bubble() -> bool {
    true
}

fn default_notification_digest_window_secs() -> u64 {
    900
}

impl NotificationConfig {
    /// The digest window clamped to
    /// [`NOTIFICATION_DIGEST_WINDOW_MIN_SECS`, `NOTIFICATION_DIGEST_WINDOW_MAX_SECS`].
    /// A fat-fingered `0` or `86400` can never silence or flood the
    /// operator — the clamp is applied at every consumer.
    #[must_use]
    pub fn digest_window_secs_clamped(&self) -> u64 {
        self.digest_window_secs.clamp(
            NOTIFICATION_DIGEST_WINDOW_MIN_SECS,
            NOTIFICATION_DIGEST_WINDOW_MAX_SECS,
        )
    }
}

impl Default for NotificationConfig {
    fn default() -> Self {
        Self {
            // APPROVED: config default — overridable via TOML config file
            telegram_api_base_url: "https://api.telegram.org".to_string(),
            send_timeout_ms: 10_000,
            sns_enabled: false,
            episode_mode: default_notification_episode_mode(),
            digest_window_secs: default_notification_digest_window_secs(),
            boot_bubble: default_notification_boot_bubble(),
        }
    }
}

/// Observability stack configuration.
///
/// Controls Prometheus metrics export and OpenTelemetry tracing.
/// Metrics are served via an HTTP endpoint for Prometheus to scrape.
/// Traces are exported via OTLP gRPC to Jaeger.
#[derive(Debug, Clone, Deserialize)]
pub struct ObservabilityConfig {
    /// Bind address for the Prometheus metrics HTTP endpoint.
    ///
    /// Default `127.0.0.1` (loopback only) per the Wave-5 in-memory-store
    /// plan §AA / L123 (review-fold finding SEC-H1): the new
    /// `tv_subsystem_memory_estimated_bytes{component}` gauge would
    /// otherwise be reachable from any peer in the VPC over `0.0.0.0`,
    /// leaking the trading-universe size and per-subsystem footprint to
    /// non-Prometheus scrapers.
    ///
    /// Operators that scrape from a sidecar in the same pod / network
    /// namespace (the current AWS plan) keep loopback. Production
    /// scenarios that need a different bind address (e.g. dedicated
    /// scrape network) override this field per environment.
    #[serde(default = "ObservabilityConfig::default_metrics_bind_addr")]
    pub metrics_bind_addr: std::net::IpAddr,
    /// Port for the Prometheus metrics HTTP endpoint served by the application.
    pub metrics_port: u16,
    /// OTLP gRPC endpoint for trace export (e.g., tv-jaeger:4317).
    pub otlp_endpoint: String,
    /// Enable Prometheus metrics export.
    pub metrics_enabled: bool,
    /// Enable OpenTelemetry trace export to Jaeger.
    pub tracing_enabled: bool,
}

impl ObservabilityConfig {
    /// Default bind for the Prometheus `/metrics` HTTP listener.
    ///
    /// Pinned to loopback `127.0.0.1` (L123) so that the new
    /// per-subsystem memory gauge is not exposed to anything outside
    /// the local network namespace by default. The reconciliation
    /// ratchet (`test_default_metrics_bind_is_loopback`) fails the
    /// build if anyone changes this without updating the alert /
    /// dashboard / disaster-recovery docs.
    #[must_use]
    pub fn default_metrics_bind_addr() -> std::net::IpAddr {
        std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
    }
}

impl Default for ObservabilityConfig {
    fn default() -> Self {
        Self {
            metrics_bind_addr: Self::default_metrics_bind_addr(),
            metrics_port: 9091,
            otlp_endpoint: "http://tv-jaeger:4317".to_string(), // APPROVED: Docker DNS hostname for OTLP collector
            metrics_enabled: true,
            tracing_enabled: true,
        }
    }
}

// PR-C3 (2026-07-14, operator retirement directive 2026-07-13 — scope-lock
// amendment §B item 2): `SubscriptionScope` (the compile-time WS-scope
// contract), `effective_main_feed_pool_size`, and `SubscriptionConfig`
// (with the base.toml `[subscription]` section) were DELETED with the Dhan
// subscription planner — there is no Dhan WS subscription left to scope.
// Re-introducing ANY Dhan market-data subscription surface requires a
// fresh dated operator quote in websocket-connection-scope-lock.md FIRST
// (§D of the amendment).

/// Historical data fetching configuration.
///
/// Controls automated fetching of 1-minute OHLCV candles from Dhan's
/// intraday charts API for cross-verification with live tick data.
#[derive(Debug, Clone, Deserialize)]
pub struct HistoricalDataConfig {
    /// Enable automated historical candle fetching after market close.
    pub enabled: bool,
    /// Number of past trading days to fetch on startup for cross-verification.
    /// Dhan allows up to 90 days per request.
    pub lookback_days: u32,
    /// HTTP request timeout in seconds for historical data API calls.
    pub request_timeout_secs: u64,
    /// Maximum retry attempts for failed API requests.
    pub max_retries: u32,
    /// Delay in milliseconds between consecutive API requests (rate limiting).
    pub request_delay_ms: u64,
    /// Idempotency marker file path. Tracks the IST date of the last
    /// successful historical fetch so reboots within the same day skip
    /// re-fetching the 90-day window.
    #[serde(default = "default_historical_marker_path")]
    pub marker_path: String,
}

fn default_historical_marker_path() -> String {
    "data/state/historical_fetch_done.json".to_string()
}

impl Default for HistoricalDataConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            lookback_days: 90,
            request_timeout_secs: 30,
            max_retries: 3,
            request_delay_ms: 500,
            marker_path: default_historical_marker_path(),
        }
    }
}

/// Index constituency download configuration.
///
/// Controls the download of NSE index constituent CSVs from niftyindices.com.
/// Used to build a bidirectional index-stock mapping for the trading system.
#[derive(Debug, Clone, Deserialize)]
pub struct IndexConstituencyConfig {
    /// Whether constituency download is enabled.
    #[serde(default = "default_constituency_enabled")]
    pub enabled: bool,
    /// HTTP request timeout in seconds for individual CSV downloads.
    #[serde(default = "default_constituency_download_timeout_secs")]
    pub download_timeout_secs: u64,
    /// Maximum concurrent CSV downloads.
    #[serde(default = "default_constituency_max_concurrent_downloads")]
    pub max_concurrent_downloads: usize,
    /// Delay in milliseconds between batches of concurrent downloads.
    /// Default 200ms to be respectful to niftyindices.com when downloading ~50 indices.
    #[serde(default = "default_constituency_inter_batch_delay_ms")]
    pub inter_batch_delay_ms: u64,
}

impl Default for IndexConstituencyConfig {
    fn default() -> Self {
        Self {
            enabled: default_constituency_enabled(),
            download_timeout_secs: default_constituency_download_timeout_secs(),
            max_concurrent_downloads: default_constituency_max_concurrent_downloads(),
            inter_batch_delay_ms: default_constituency_inter_batch_delay_ms(),
        }
    }
}

const fn default_constituency_enabled() -> bool {
    true
}

const fn default_constituency_download_timeout_secs() -> u64 {
    30
}

const fn default_constituency_max_concurrent_downloads() -> usize {
    5
}

const fn default_constituency_inter_batch_delay_ms() -> u64 {
    200
}

/// Infrastructure configuration — controls Docker auto-start behavior.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct InfrastructureConfig {
    /// Whether to auto-start Docker services on boot.
    /// When true (default): one-click Run — app auto-launches Docker Desktop
    /// and containers. Probes first, skips if already running. Zero manual steps.
    /// When false: run "Docker Restart" in IntelliJ first, then run the app.
    #[serde(default = "default_auto_start")]
    pub auto_start_docker: bool,
}

impl Default for InfrastructureConfig {
    fn default() -> Self {
        Self {
            auto_start_docker: true,
        }
    }
}

const fn default_auto_start() -> bool {
    true
}

/// Greeks engine configuration.
///
/// Controls Black-Scholes pricing parameters, IV solver settings,
/// and the periodic option chain fetch pipeline.
/// Defaults match Indian market conditions (NIFTY/BANKNIFTY).
#[derive(Debug, Clone, Deserialize)]
pub struct GreeksConfig {
    /// Enable the greeks pipeline (option chain fetch + compute + persist).
    #[serde(default = "default_greeks_enabled")]
    pub enabled: bool,
    /// Interval between option chain fetch cycles (seconds).
    #[serde(default = "default_greeks_fetch_interval_secs")]
    pub fetch_interval_secs: u64,
    /// Risk-free interest rate (annualized). India 91-day T-Bill rate.
    #[serde(default = "default_risk_free_rate")]
    pub risk_free_rate: f64,
    /// Continuous dividend yield (annualized). ~1.2% for NIFTY 50.
    #[serde(default = "default_dividend_yield")]
    pub dividend_yield: f64,
    /// Maximum Newton-Raphson iterations for IV solver.
    #[serde(default = "default_iv_solver_max_iterations")]
    pub iv_solver_max_iterations: u32,
    /// IV solver convergence tolerance.
    #[serde(default = "default_iv_solver_tolerance")]
    pub iv_solver_tolerance: f64,
    /// Day count divisor for theta conversion (365.0 = calendar, 252.0 = trading days).
    /// Calibrated to match Dhan's computation. Default: 365.0.
    #[serde(default = "default_day_count")]
    pub day_count: f64,
    /// Rate mode: "dhan" = fixed 10% (match Dhan/NSE), "theoretical" = RBI repo rate lookup.
    /// Default: "dhan".
    #[serde(default = "default_rate_mode")]
    pub rate_mode: String,
}

impl Default for GreeksConfig {
    fn default() -> Self {
        Self {
            enabled: default_greeks_enabled(),
            fetch_interval_secs: default_greeks_fetch_interval_secs(),
            risk_free_rate: default_risk_free_rate(),
            dividend_yield: default_dividend_yield(),
            iv_solver_max_iterations: default_iv_solver_max_iterations(),
            iv_solver_tolerance: default_iv_solver_tolerance(),
            day_count: default_day_count(),
            rate_mode: default_rate_mode(),
        }
    }
}

const fn default_greeks_enabled() -> bool {
    true
}

const fn default_greeks_fetch_interval_secs() -> u64 {
    60
}

// Calibrated against Dhan's live option chain data (2026-03-23).
// Dhan's theta best matches at r ≈ 0.10. Gamma/vega insensitive to rate for short-dated.
const fn default_risk_free_rate() -> f64 {
    0.10
}

// Calibrated: Dhan uses q=0.0 for index options (no continuous dividend).
const fn default_dividend_yield() -> f64 {
    0.0
}

const fn default_iv_solver_max_iterations() -> u32 {
    50
}

const fn default_iv_solver_tolerance() -> f64 {
    1e-8
}

const fn default_day_count() -> f64 {
    365.0
}

fn default_rate_mode() -> String {
    String::from("dhan")
}

// ---------------------------------------------------------------------------
// Configuration Validation
// ---------------------------------------------------------------------------

impl ApplicationConfig {
    /// Switches set here that do nothing because the switch they work under is
    /// off, as `(set, needs)`. Empty for the shipped files. Read once at boot,
    /// so such a setting is named instead of looking as if it worked. O(1).
    #[must_use]
    pub fn switches_without_effect(&self) -> Vec<(&'static str, &'static str)> {
        const CHAIN: &str = "live_fill.enabled";
        const RECORDS: &str = "partition_retention.order_records_enabled and archive_enabled";
        let chain_off = !self.live_fill.enabled;
        let keep = &self.partition_retention;
        let records_off = !(keep.order_records_enabled && keep.archive_enabled);
        [
            (
                self.charges.net_loss_stop && !self.charges.enabled,
                "charges.net_loss_stop",
                "charges.enabled",
            ),
            (
                !keep.restore_order_days.is_empty() && records_off,
                "partition_retention.restore_order_days",
                RECORDS,
            ),
            (
                keep.order_restore_load_enabled && records_off,
                "partition_retention.order_restore_load_enabled",
                RECORDS,
            ),
            (
                self.market_halt.pause_silence_checks && !self.market_halt.enabled,
                "market_halt.pause_silence_checks",
                "market_halt.enabled",
            ),
            (
                self.trade_diary.save_bar_values && !self.trade_diary.enabled,
                "trade_diary.save_bar_values",
                "trade_diary.enabled",
            ),
            (
                self.contract_facts.sessions_to_expiry.trim() != "all"
                    && !self.contract_facts.entry_checks,
                "contract_facts.sessions_to_expiry",
                "contract_facts.entry_checks",
            ),
            (
                self.freeze_limits.enabled && !self.order_runtime.enabled,
                "freeze_limits.enabled",
                "order_runtime.enabled",
            ),
            (
                self.strategy_books.enabled && chain_off,
                "strategy_books.enabled",
                CHAIN,
            ),
            (
                self.strike_rules.enabled && chain_off,
                "strike_rules.enabled",
                CHAIN,
            ),
            (
                self.live_fill.exit_watch.enabled && chain_off,
                "live_fill.exit_watch.enabled",
                CHAIN,
            ),
            (
                self.live_fill.session_bells && chain_off,
                "live_fill.session_bells",
                CHAIN,
            ),
            (
                self.live_fill.contract_close_gate && chain_off,
                "live_fill.contract_close_gate",
                CHAIN,
            ),
            (
                self.live_fill.restart_safe && chain_off,
                "live_fill.restart_safe",
                CHAIN,
            ),
            (
                self.live_fill.require_warm_history && chain_off,
                "live_fill.require_warm_history",
                CHAIN,
            ),
            (
                self.live_fill.refuse_dirty_indicator_state && chain_off,
                "live_fill.refuse_dirty_indicator_state",
                CHAIN,
            ),
        ]
        .into_iter()
        .filter(|(inert, _, _)| *inert)
        .map(|(_, set, needs)| (set, needs))
        .collect()
    }

    /// Validates all configuration values at startup.
    ///
    /// Catches invalid time formats, SEBI violations, and nonsensical ranges
    /// before the system starts trading.
    ///
    /// # Errors
    /// Returns descriptive error for the first validation failure found.
    pub fn validate(&self) -> Result<()> {
        // Timezone must be Asia/Kolkata — SEBI requirement.
        if self.trading.timezone != "Asia/Kolkata" {
            bail!(
                "trading.timezone must be 'Asia/Kolkata', got '{}'",
                self.trading.timezone
            );
        }

        // Validate time string formats.
        // Helper: parse and validate a single time field.
        let parse_time = |field_name: &str, value: &str| -> Result<NaiveTime> {
            NaiveTime::parse_from_str(value, "%H:%M:%S").map_err(|_| {
                anyhow::anyhow!("{} is not a valid HH:MM:SS time: '{}'", field_name, value)
            })
        };

        // Scope lock 2026-10-13: the silent depth-200 swap wait stays inside
        // its bounds (a floor against needless resends, a ceiling well under
        // the 900 s backstop).
        let silent = self.dhan_universe.depth200_silent_swap_resubscribe_secs;
        if !(DEPTH200_SILENT_SWAP_RESUBSCRIBE_MIN_SECS..=DEPTH200_SILENT_SWAP_RESUBSCRIBE_MAX_SECS)
            .contains(&silent)
        {
            bail!(
                "dhan_universe.depth200_silent_swap_resubscribe_secs must be within \
                 {DEPTH200_SILENT_SWAP_RESUBSCRIBE_MIN_SECS}..={DEPTH200_SILENT_SWAP_RESUBSCRIBE_MAX_SECS} \
                 (got {silent})"
            );
        }

        parse_time("trading.market_open_time", &self.trading.market_open_time)?;
        parse_time("trading.market_close_time", &self.trading.market_close_time)?;
        parse_time("trading.order_cutoff_time", &self.trading.order_cutoff_time)?;
        // Daily-universe Quote 63 (2026-11-20): a `held_days` entry that is not
        // a date is NOT refused here (refusing would stop the live capture).
        // The storage crate's held days then hold EVERY day, with one coded
        // error per process, until the config is fixed
        // (`tickvault_storage::held_days::held_days_config_unreadable`).
        parse_time(
            "trading.data_collection_start",
            &self.trading.data_collection_start,
        )?;
        parse_time(
            "trading.data_collection_end",
            &self.trading.data_collection_end,
        )?;
        parse_time(
            "instrument.daily_download_time",
            &self.instrument.daily_download_time,
        )?;
        // Parse and retain build window times for the comparison below.
        let window_start = parse_time(
            "instrument.build_window_start",
            &self.instrument.build_window_start,
        )?;
        let window_end = parse_time(
            "instrument.build_window_end",
            &self.instrument.build_window_end,
        )?;

        // 2026-08-10: the LOWER bound was missing, and its absence was invisible
        // because something else claimed it existed. `OrderRateLimiter::new`
        // (crates/trading/src/oms/rate_limiter.rs) does
        // `NonZeroU32` construction from this value, unwrapped under an
        // `#[allow(clippy::expect_used)] // APPROVED: config validation ensures > 0`.
        // That validation was never written — only the SEBI upper bound below
        // existed — so the annotation suppressed the one lint that would have
        // caught it, on the strength of a guarantee that did not exist.
        //
        // `[order_runtime] enabled = true` in config/base.toml makes the path
        // reachable, so `max_orders_per_second = 0` in any config would pass
        // validation and PANIC at boot. This makes the cited guarantee real.
        if self.trading.max_orders_per_second == 0 {
            bail!(
                "trading.max_orders_per_second must be >= 1 (got 0). A zero rate \
                 limit is not 'unlimited' — it makes the GCRA quota unconstructible \
                 and panics the process at boot."
            );
        }

        // SEBI: max_orders_per_second must not exceed the SEBI limit.
        if self.trading.max_orders_per_second > SEBI_MAX_ORDERS_PER_SECOND {
            bail!(
                "trading.max_orders_per_second ({}) exceeds SEBI limit ({})",
                self.trading.max_orders_per_second,
                SEBI_MAX_ORDERS_PER_SECOND
            );
        }

        // Token: refresh_before_expiry must be less than token validity.
        if self.token.refresh_before_expiry_hours >= self.token.token_validity_hours {
            bail!(
                "token.refresh_before_expiry_hours ({}) must be less than token.token_validity_hours ({})",
                self.token.refresh_before_expiry_hours,
                self.token.token_validity_hours
            );
        }

        // Network: timeouts and retries must be positive.
        if self.network.request_timeout_ms == 0 {
            bail!("network.request_timeout_ms must be > 0");
        }
        if self.network.retry_max_attempts == 0 {
            bail!("network.retry_max_attempts must be > 0");
        }

        // Risk: daily loss must be a finite positive number in (0, 100].
        // NaN/Inf must be rejected — NaN defeats comparisons (all return false)
        // and would corrupt financial calculations.
        if !self.risk.max_daily_loss_percent.is_finite()
            || self.risk.max_daily_loss_percent <= 0.0
            || self.risk.max_daily_loss_percent > 100.0
        {
            bail!(
                "risk.max_daily_loss_percent must be a finite value in (0, 100], got {}",
                self.risk.max_daily_loss_percent
            );
        }

        // Risk: capital must be finite and strictly positive.
        //
        // 2026-08-07 (red-team finding #2): this was NOT validated, while its
        // sibling above WAS — an asymmetric guard. The daily-loss threshold is
        // `capital * fraction`, so:
        //   * capital = NaN  -> max_loss = NaN -> `pnl.abs() >= NaN` is FALSE
        //                       -> the halt NEVER fires, at ANY drawdown;
        //   * capital = 0.0  -> max_loss = 0.0 -> halt on the first rupee.
        // A single typo in one config field could therefore silently disable
        // the account's primary financial circuit breaker. Fail closed at boot
        // instead — a refusal to start is infinitely cheaper than an unbounded
        // live loss.
        if !self.strategy.capital.is_finite() || self.strategy.capital <= 0.0 {
            bail!(
                "strategy.capital must be a finite value > 0 (it is the base for \
                 the daily-loss halt threshold; NaN would disable the halt \
                 entirely and 0 would halt on the first rupee), got {}",
                self.strategy.capital
            );
        }

        // Instrument: download timeout must be positive.
        if self.instrument.csv_download_timeout_secs == 0 {
            bail!("instrument.csv_download_timeout_secs must be > 0");
        }

        // Order runtime (2026-07-14): the reconcile cadence has a 60s floor
        // (a tighter loop is pointless in dry-run and a REST hammer live) and
        // since 2026-12-24 a one hour ceiling, as [oms_reconcile] has: past it
        // the book is checked once a session or never, and the next check's
        // instant can overflow. The mark channel must stay bounded within a
        // sane envelope.
        if self.order_runtime.enabled {
            if !(60..=3600).contains(&self.order_runtime.reconcile_interval_secs) {
                bail!(
                    "order_runtime.reconcile_interval_secs ({}) must be within 60..=3600",
                    self.order_runtime.reconcile_interval_secs
                );
            }
            if !(256..=65_536).contains(&self.order_runtime.mark_channel_capacity) {
                bail!(
                    "order_runtime.mark_channel_capacity ({}) must be in [256, 65536]",
                    self.order_runtime.mark_channel_capacity
                );
            }
        }

        // Instrument: build window start must be before end.
        // `window_start` and `window_end` already parsed above — no redundant re-parse.
        if window_start >= window_end {
            bail!(
                "instrument.build_window_start ({}) must be before build_window_end ({})",
                self.instrument.build_window_start,
                self.instrument.build_window_end
            );
        }

        // Dhan: max_websocket_connections must be positive (prevents division-by-zero in pool).
        if self.dhan.max_websocket_connections == 0 {
            bail!("dhan.max_websocket_connections must be > 0");
        }

        // Notification: send timeout must be positive.
        if self.notification.send_timeout_ms == 0 {
            bail!("notification.send_timeout_ms must be > 0");
        }

        // Trading calendar: validate all holiday date strings parse correctly
        // and none fall on weekends. This also constructs the calendar to verify
        // internal consistency.
        TradingCalendar::from_app_config(self)?;

        // Historical: validate if enabled.
        if self.historical.enabled {
            if self.historical.lookback_days == 0
                || self.historical.lookback_days
                    > crate::constants::DHAN_INTRADAY_MAX_DAYS_PER_REQUEST
            {
                bail!(
                    "historical.lookback_days must be in [1, {}], got {}",
                    crate::constants::DHAN_INTRADAY_MAX_DAYS_PER_REQUEST,
                    self.historical.lookback_days
                );
            }
            if self.historical.request_timeout_secs == 0 {
                bail!("historical.request_timeout_secs must be > 0");
            }
        }

        // D1: Sandbox enforcement — prevent live trading before LIVE_TRADING_EARLIEST_DATE.
        // This is a fail-fast guard at config validation time. If someone sets
        // mode = "live" before the date, the application refuses to start.
        if self.strategy.mode.is_live() {
            let today = ist_date_from_utc(chrono::Utc::now());
            let earliest = match chrono::NaiveDate::from_ymd_opt(
                crate::constants::LIVE_TRADING_EARLIEST_YEAR,
                crate::constants::LIVE_TRADING_EARLIEST_MONTH,
                crate::constants::LIVE_TRADING_EARLIEST_DAY,
            ) {
                Some(d) => d,
                None => bail!("LIVE_TRADING_EARLIEST_DATE constants are invalid"),
            };
            if is_before_live_trading_earliest(today, earliest) {
                // E1 (deferred): a `tv_sandbox_gate_blocks_total` counter
                // would require pulling the `metrics` crate into common,
                // which is currently framework-free. The bail!() already
                // fires an ERROR log via anyhow chain at the boot caller,
                // and the ERROR log path fires Telegram via the existing
                // hook — so the operator already gets notified. Revisit
                // if we ever need a Prometheus time-series of block count.
                bail!(
                    "SANDBOX GUARD: live trading mode is locked until {}. \
                     Current date (IST): {}. Use mode = \"sandbox\" or \"paper\" until then.",
                    earliest,
                    today
                );
            }
        }

        // LOUD-EXPIRY tripwire (2026-07-14 re-arm): every date safety gate
        // that has silently passed its date is a no-op — the exact class bug
        // that left all three gates dead between 2026-07-01 and 2026-07-14.
        // One warn! per expired gate at every boot (runtime-only; no
        // time-bomb ratchet — unit tests inject dates).
        {
            let today = ist_date_from_utc(chrono::Utc::now());
            for gate in expired_live_gates(today, &self.strategy.sandbox_only_until) {
                tracing::warn!(
                    gate,
                    "date safety gate {gate} is in the PAST — it is a silent \
                     no-op; re-arm it with a dated operator quote"
                );
            }
        }

        // Gap 6: URL format validation — fail-fast on invalid URLs.
        // Catches typos and misconfiguration at boot instead of cryptic runtime errors.
        let validate_url = |name: &str, url: &str, required_scheme: &str| -> Result<()> {
            if url.is_empty() {
                bail!("{name} must not be empty");
            }
            if !url.starts_with(required_scheme) {
                bail!("{name} must start with '{required_scheme}', got '{url}'");
            }
            Ok(())
        };

        validate_url(
            "dhan.rest_api_base_url",
            &self.dhan.rest_api_base_url,
            "https://",
        )?;
        validate_url("dhan.auth_base_url", &self.dhan.auth_base_url, "https://")?;
        validate_url("dhan.websocket_url", &self.dhan.websocket_url, "wss://")?;
        validate_url(
            "dhan.order_update_websocket_url",
            &self.dhan.order_update_websocket_url,
            "wss://",
        )?;
        validate_url(
            "dhan.instrument_csv_url",
            &self.dhan.instrument_csv_url,
            "https://",
        )?;
        // sandbox_base_url is optional (empty when mode=paper).
        if !self.dhan.sandbox_base_url.is_empty() {
            validate_url(
                "dhan.sandbox_base_url",
                &self.dhan.sandbox_base_url,
                "https://",
            )?;
        }
        if self.fno_ban.fetch {
            validate_url("fno_ban.base_url", &self.fno_ban.base_url, "https://")?;
        }
        let validate_ymd_date = |name: &str, raw: &str| -> Result<()> {
            let trimmed = raw.trim();
            if trimmed.len() != 10
                || chrono::NaiveDate::parse_from_str(trimmed, "%Y-%m-%d").is_err()
            {
                bail!("{name} must be a valid YYYY-MM-DD date, got '{raw}'");
            }
            Ok(())
        };
        if !self.raw_only_tables.market_depth_book_from.is_empty() {
            validate_ymd_date(
                "raw_only_tables.market_depth_book_from",
                &self.raw_only_tables.market_depth_book_from,
            )?;
        }
        if !self.raw_only_tables.tick_quotes_from.is_empty() {
            validate_ymd_date(
                "raw_only_tables.tick_quotes_from",
                &self.raw_only_tables.tick_quotes_from,
            )?;
        }
        for day in &self.partition_retention.restore_order_days {
            validate_ymd_date("partition_retention.restore_order_days", day)?;
        }

        // 2026-07-14 operator pacing directive: the shared Dhan Data-API
        // limiter cap must stay inside the 2..=4 ladder — rejected at boot.
        self.dhan_data_api.validate()?;

        // Fix E (2026-07-17): the spot cross-verify severity noise band
        // must stay inside 0..=10_000 paise — an absurd value would demote
        // all real drift to Info.

        // 2026-07-14: scheduled OMS reconcile cadence must stay inside the
        // 60..=3600s envelope — rejected at boot, BEFORE the pipeline spawns.
        self.oms_reconcile.validate()?;

        // 2026-07-14 Dhan margin gate: the shared-account budget/self-cap
        // envelope (≤50% of the pooled balance, ≤10 req/sec) is rejected at
        // boot, BEFORE any gate could consult it.
        self.dhan_margin_gate.validate()?;

        // 🔷 DHAN exit-order layer (Cluster B, 2026-07-14): verify-ladder
        // bounds always; freeze-limit + review-date sanity when enabled —
        // rejected at boot, BEFORE the trading pipeline spawns.
        self.exit_orders.validate()?;
        self.live_fill.validate()?;
        self.contract_quality.validate()?;
        self.option_chain.validate()?;
        self.freeze_limits.validate()?;
        self.strategy_books.validate()?;
        self.trade_diary.validate()?;

        // 2026-07-16 REST-era candle derivation: the boot catch-up window
        // must be a sane 1..=370-day envelope — rejected at boot, BEFORE
        // the fold task spawns.
        self.rest_candle_fold.validate()?;

        // 2026-07-16 RAM residency stores (PR-2): spot ring depth + chain
        // per-minute row cap must be sane — rejected at boot, BEFORE any
        // store installs.
        self.market_ram_store.validate()?;

        // Plan item 4: the memory ladder's lines must rise strictly, rejected
        // at boot, before the watch thread starts.
        self.memory_watchdog.validate()?;

        Ok(())
    }
}

/// IST calendar date for a UTC instant (UTC + 5:30, per
/// `IST_UTC_OFFSET_SECONDS_I64`).
///
/// Extracted from `ApplicationConfig::validate` (B6 mutation hardening,
/// 2026-07-03) so the offset arithmetic is deterministically testable — the
/// inline `chrono::Utc::now() + ...` form made the `+` vs `-` mutant killable
/// only within 5h30m of an IST midnight boundary (flaky by construction).
fn ist_date_from_utc(now_utc: chrono::DateTime<chrono::Utc>) -> chrono::NaiveDate {
    (now_utc + chrono::TimeDelta::seconds(crate::constants::IST_UTC_OFFSET_SECONDS_I64))
        .date_naive()
}

/// True when live trading must be refused: strictly BEFORE the earliest
/// permitted date. On the earliest date itself live mode is ALLOWED.
///
/// Extracted from `ApplicationConfig::validate` (B6 mutation hardening,
/// 2026-07-03) so the `<` boundary is deterministically testable instead of
/// depending on the wall-clock date at test time.
fn is_before_live_trading_earliest(
    today_ist: chrono::NaiveDate,
    earliest: chrono::NaiveDate,
) -> bool {
    today_ist < earliest
}

/// LOUD-EXPIRY tripwire (2026-07-14 re-arm): returns the names of the date
/// safety gates whose date is strictly in the PAST relative to `today_ist` —
/// i.e. gates that have become silent no-ops. All three gates expired
/// unnoticed between 2026-07-01 and 2026-07-14; `validate()` now warns once
/// per expired gate at every boot so that class of drift can never recur
/// silently. Pure (date injected) so unit tests never depend on the wall
/// clock — no time-bomb ratchets.
///
/// Gates checked (the single sources of truth):
/// - `LIVE_TRADING_EARLIEST` — the `LIVE_TRADING_EARLIEST_*` constants
///   (config-level Live-mode boot gate, strict `<` on IST date).
/// - `SANDBOX_DEADLINE_EPOCH_SECS` — the OMS `place_order` epoch sentinel
///   (converted to its UTC calendar date).
/// - `sandbox_only_until_default` — the serde default for
///   `[strategy] sandbox_only_until`.
/// - `sandbox_only_until_configured` — the CONFIGURED `[strategy]
///   sandbox_only_until` value (review round 1, 2026-07-14: the historical
///   incident WAS the configured base.toml value `2026-06-30` expiring, not
///   the compiled default). The documented disable sentinel
///   [`SANDBOX_ONLY_UNTIL_DISABLE_SENTINEL`] (`1970-01-01`) is exempt —
///   that expiry is intentional; a value equal to the compiled default is
///   also skipped (gate 3 already covers that exact date — no double warn).
///   An unparseable configured value is not this tripwire's job —
///   `check_sandbox_window` rejects it on the Live path.
fn expired_live_gates(
    today_ist: chrono::NaiveDate,
    configured_sandbox_only_until: &str,
) -> Vec<&'static str> {
    let mut expired = Vec::new();

    if let Some(earliest) = chrono::NaiveDate::from_ymd_opt(
        crate::constants::LIVE_TRADING_EARLIEST_YEAR,
        crate::constants::LIVE_TRADING_EARLIEST_MONTH,
        crate::constants::LIVE_TRADING_EARLIEST_DAY,
    ) && earliest < today_ist
    {
        expired.push("LIVE_TRADING_EARLIEST");
    }

    if let Some(deadline_utc) =
        chrono::DateTime::from_timestamp(crate::constants::SANDBOX_DEADLINE_EPOCH_SECS, 0)
        && deadline_utc.date_naive() < today_ist
    {
        expired.push("SANDBOX_DEADLINE_EPOCH_SECS");
    }

    if let Ok(cutoff) = chrono::NaiveDate::parse_from_str(&default_sandbox_only_until(), "%Y-%m-%d")
        && cutoff < today_ist
    {
        // NOTE: this label covers BOTH shapes — default-by-absence AND a CONFIGURED value explicitly equal to the (expired) default (gate 4's `!= default` dedup routes that shape here; pinned by test_expired_live_gates_all_at_2100).
        expired.push("sandbox_only_until_default");
    }

    if configured_sandbox_only_until != default_sandbox_only_until()
        && configured_sandbox_only_until != SANDBOX_ONLY_UNTIL_DISABLE_SENTINEL
        && let Ok(cutoff) =
            chrono::NaiveDate::parse_from_str(configured_sandbox_only_until, "%Y-%m-%d")
        && cutoff < today_ist
    {
        expired.push("sandbox_only_until_configured");
    }

    expired
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // Plan item 49e step 3: array rows stay off unless the operator says so.
    #[test]
    fn test_depth_storage_config_array_rows_is_off_by_default_and_when_absent() {
        assert!(!DepthStorageConfig::default().array_rows);
        let empty: DepthStorageConfig = toml::from_str("").expect("empty section must parse");
        assert!(!empty.array_rows);
        let on: DepthStorageConfig = toml::from_str("array_rows = true").expect("must parse");
        assert!(on.array_rows);
    }

    #[test]
    fn test_depth_storage_config_ships_off_in_base_toml() {
        let base = include_str!("../../../config/base.toml");
        let section = base
            .split_once("[depth_storage]")
            .map(|(_, rest)| rest.split("\n[").next().unwrap_or(""))
            .expect("base.toml must carry a [depth_storage] section");
        assert!(section.contains("array_rows = false"), "{section}");
        assert!(!section.contains("array_rows = true"), "{section}");
    }

    // Owner 2026-12-24: brutex's shared tools stay off until switched on.
    #[test]
    fn test_brutex_tools_config_is_off_by_default_absent_and_in_base_toml() {
        assert!(!BrutexToolsConfig::default().enabled);
        let empty: BrutexToolsConfig = toml::from_str("").expect("empty section must parse");
        assert!(!empty.enabled);
        let on: BrutexToolsConfig = toml::from_str("enabled = true").expect("must parse");
        assert!(on.enabled);
        let base = include_str!("../../../config/base.toml");
        let section = base
            .split_once("\n[brutex_tools]")
            .map(|(_, rest)| rest.split("\n[").next().unwrap_or(""))
            .expect("base.toml must carry a [brutex_tools] section");
        assert!(section.contains("enabled = false"), "{section}");
        assert!(!section.contains("enabled = true"), "{section}");
    }

    // Plan ITEM DT (owner 2026-10-30): our own ILP encoder stays off unless
    // the owner turns it on after a measured live day.
    #[test]
    fn test_tick_storage_config_own_ilp_encoder_is_off_by_default_and_when_absent() {
        assert!(!TickStorageConfig::default().own_ilp_encoder);
        let empty: TickStorageConfig = toml::from_str("").expect("empty section must parse");
        assert!(!empty.own_ilp_encoder);
        let on: TickStorageConfig = toml::from_str("own_ilp_encoder = true").expect("must parse");
        assert!(on.own_ilp_encoder);
    }

    #[test]
    fn test_tick_storage_config_ships_off_in_base_toml() {
        let base = include_str!("../../../config/base.toml");
        let section = base
            .split_once("\n[tick_storage]")
            .map(|(_, rest)| rest.split("\n[").next().unwrap_or(""))
            .expect("base.toml must carry a [tick_storage] section");
        assert!(section.contains("own_ilp_encoder = false"), "{section}");
        assert!(!section.contains("own_ilp_encoder = true"), "{section}");
    }

    #[test]
    fn test_top_volume_section_is_gone_from_base_toml() {
        // 2026-10-22 (plan item 62): the `[top_volume]` section is removed from
        // base.toml, and AppConfig does not refuse a leftover one.
        let base = include_str!("../../../config/base.toml");
        assert!(
            !base.contains("\n[top_volume]"),
            "base.toml still carries [top_volume]"
        );
    }

    // =======================================================================
    // S6-Step4: Sandbox-only enforcement tests
    // =======================================================================

    fn make_sandbox_config(mode: TradingMode, dry_run: bool, until: &str) -> StrategyConfig {
        StrategyConfig {
            config_path: "test.toml".to_string(),
            capital: 100_000.0,
            dry_run,
            mode,
            sandbox_only_until: until.to_string(),
        }
    }

    #[test]
    fn test_sandbox_only_until_blocks_real_orders() {
        // Live trading + sandbox window not yet expired → BLOCKED.
        let cfg = make_sandbox_config(TradingMode::Live, false, "2026-06-30");
        let today = chrono::NaiveDate::from_ymd_opt(2026, 4, 14).unwrap();
        let result = cfg.check_sandbox_window(today);
        assert!(
            result.is_err(),
            "live trading before cutoff must be blocked"
        );
        let err = result.unwrap_err();
        assert!(err.contains("SANDBOX-ONLY VIOLATION"), "error: {err}");
        assert!(err.contains("2026-06-30"), "error must cite cutoff: {err}");
    }

    #[test]
    fn test_sandbox_already_past_returns_ok() {
        // Live trading + sandbox window already expired → OK.
        let cfg = make_sandbox_config(TradingMode::Live, false, "2026-06-30");
        let today = chrono::NaiveDate::from_ymd_opt(2026, 7, 1).unwrap();
        assert!(cfg.check_sandbox_window(today).is_ok());
    }

    #[test]
    fn test_sandbox_paper_mode_always_ok() {
        // Paper mode is always allowed regardless of cutoff.
        let cfg = make_sandbox_config(TradingMode::Paper, false, "2030-01-01");
        let today = chrono::NaiveDate::from_ymd_opt(2026, 4, 14).unwrap();
        assert!(cfg.check_sandbox_window(today).is_ok());
    }

    #[test]
    fn test_sandbox_sandbox_mode_always_ok() {
        // Sandbox mode is always allowed.
        let cfg = make_sandbox_config(TradingMode::Sandbox, false, "2030-01-01");
        let today = chrono::NaiveDate::from_ymd_opt(2026, 4, 14).unwrap();
        assert!(cfg.check_sandbox_window(today).is_ok());
    }

    #[test]
    fn test_sandbox_dry_run_with_paper_ok() {
        // Even with cutoff in the future, dry_run + Paper is OK.
        let cfg = make_sandbox_config(TradingMode::Paper, true, "2030-01-01");
        let today = chrono::NaiveDate::from_ymd_opt(2026, 4, 14).unwrap();
        assert!(cfg.check_sandbox_window(today).is_ok());
    }

    #[test]
    fn test_sandbox_date_parses_invalid() {
        // Bad date string returns Err with parse details.
        let cfg = make_sandbox_config(TradingMode::Live, false, "not-a-date");
        let today = chrono::NaiveDate::from_ymd_opt(2026, 4, 14).unwrap();
        let result = cfg.check_sandbox_window(today);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("invalid sandbox_only_until"));
    }

    #[test]
    fn test_sandbox_date_parses_valid() {
        // Valid YYYY-MM-DD parses correctly.
        let cfg = make_sandbox_config(TradingMode::Live, false, "2026-12-31");
        let today = chrono::NaiveDate::from_ymd_opt(2027, 1, 1).unwrap();
        assert!(cfg.check_sandbox_window(today).is_ok());
    }

    #[test]
    fn test_sandbox_default_value_is_2099_sentinel() {
        // 2026-07-14 re-arm: the default is the 2099-12-31 sentinel matching
        // production.toml — an absent key means ARMED, never silently expired.
        assert_eq!(default_sandbox_only_until(), "2099-12-31");
    }

    #[test]
    fn test_sandbox_exact_cutoff_day_still_blocks() {
        // On the cutoff date itself, Live is still blocked (inclusive).
        let cfg = make_sandbox_config(TradingMode::Live, false, "2026-06-30");
        let today = chrono::NaiveDate::from_ymd_opt(2026, 6, 30).unwrap();
        let result = cfg.check_sandbox_window(today);
        assert!(
            result.is_err(),
            "cutoff day must be blocked; only days AFTER are allowed"
        );
    }

    #[test]
    fn test_sandbox_live_with_dry_run_still_blocks() {
        // B6 mutation kill (config.rs:435 `&&`→`||` + delete-`!`): Live mode
        // MUST be blocked before the cutoff even when dry_run = true — the
        // dry_run early-exit applies ONLY to non-live modes. A mutant that
        // turns `!is_live && dry_run` into `!is_live || dry_run` (or drops
        // the `!`) would let a live+dry_run config skip the sandbox gate.
        let cfg = make_sandbox_config(TradingMode::Live, true, "2026-06-30");
        let today = chrono::NaiveDate::from_ymd_opt(2026, 4, 14).unwrap();
        let result = cfg.check_sandbox_window(today);
        assert!(
            result.is_err(),
            "Live + dry_run before cutoff must STILL be blocked"
        );
        assert!(result.unwrap_err().contains("SANDBOX-ONLY VIOLATION"));
    }

    #[test]
    fn test_sandbox_non_live_with_dry_run_ok_before_cutoff() {
        // Companion boundary: non-live + dry_run takes the first early-exit.
        let cfg = make_sandbox_config(TradingMode::Paper, true, "2030-01-01");
        let today = chrono::NaiveDate::from_ymd_opt(2026, 4, 14).unwrap();
        assert!(cfg.check_sandbox_window(today).is_ok());
    }

    // =======================================================================
    // B6 mutation kills: serde default helpers (exact pinned values)
    // =======================================================================

    #[test]
    fn test_default_retention_days_is_exactly_90() {
        // Kills `default_retention_days -> 0/1` mutants. 90 days of hot
        // partitions is the documented retention default.
        assert_eq!(default_retention_days(), 90);
        assert_eq!(PartitionRetentionConfig::default().retention_days, 90);
    }

    #[test]
    fn test_partition_retention_serde_defaults_backward_compatible() {
        // A pre-2026-07-13 config carrying ONLY retention_days must parse
        // with the archive leg OFF and the documented class defaults —
        // missing keys = legacy behaviour (archive_enabled false).
        let cfg: PartitionRetentionConfig =
            toml::from_str("retention_days = 90").expect("legacy section must parse");
        assert_eq!(cfg.retention_days, 90);
        // 2026-07-16: default raised 14 → 35 (operator one-month spot window).
        assert_eq!(cfg.market_data_hot_days, 15);
        assert!(!cfg.archive_enabled, "archive leg must default OFF");
        assert!(cfg.archive_bucket.is_empty(), "bucket must default derived");
        assert_eq!(cfg.max_partitions_per_run, 200);
    }

    #[test]
    fn test_partition_retention_archive_enabled_default_false() {
        // The destructive leg must be explicitly configured on. Kills
        // `default -> true` mutants and pins the instant-rollback contract
        // (delete the key ⇒ detach-only legacy behaviour).
        assert!(!PartitionRetentionConfig::default().archive_enabled);
        // 2026-07-16: default raised 14 → 35 (operator one-month spot window).
        assert_eq!(default_market_data_hot_days(), 15);
        assert_eq!(default_max_partitions_per_run(), 200);
        let cfg: PartitionRetentionConfig =
            toml::from_str("").expect("empty section must parse via defaults");
        assert!(!cfg.archive_enabled);
    }

    /// PR AA step 1: the eleven new `[partition_retention]` keys. An absent
    /// key reads the same value as `Default`, so a config written before
    /// PR AA parses unchanged, and every value is the one the design names.
    #[test]
    fn test_partition_retention_pr_aa_keys_default_and_parse() {
        let from_toml: PartitionRetentionConfig =
            toml::from_str("").expect("empty section must parse via defaults");
        for cfg in [PartitionRetentionConfig::default(), from_toml] {
            assert_eq!(cfg.archive_wal_snapshot_wait_secs, 300);
            assert_eq!(cfg.archive_quiesce_wait_secs, 120);
            assert!(cfg.pressure_hour_tables_enabled);
            assert!(
                !cfg.ticks_hour_path_enabled,
                "ticks stays off the hour path"
            );
            assert!(cfg.market_depth_force_with_spill_pending);
            assert!(cfg.pressure_projected_fill_enabled);
            assert_eq!(cfg.pressure_projected_min_used_pct, 50);
            assert_eq!(cfg.daily_free_target_pct, 30);
            assert_eq!(cfg.daily_free_target_session_multiplier_pct, 150);
            assert_eq!(
                cfg.daily_free_target_fallback_session_bytes,
                40 * 1024 * 1024 * 1024
            );
            assert!(cfg.drain_hold_counts_archive);
        }
        let set: PartitionRetentionConfig = toml::from_str(
            "archive_wal_snapshot_wait_secs = 60\narchive_quiesce_wait_secs = 30\n\
             pressure_hour_tables_enabled = false\nticks_hour_path_enabled = true\n\
             market_depth_force_with_spill_pending = false\n\
             pressure_projected_fill_enabled = false\npressure_projected_min_used_pct = 70\n\
             daily_free_target_pct = 25\ndaily_free_target_session_multiplier_pct = 200\n\
             daily_free_target_fallback_session_bytes = 1024\ndrain_hold_counts_archive = false\n",
        )
        .expect("every PR AA key must parse");
        assert_eq!(set.archive_wal_snapshot_wait_secs, 60);
        assert_eq!(set.archive_quiesce_wait_secs, 30);
        assert!(!set.pressure_hour_tables_enabled);
        assert!(set.ticks_hour_path_enabled);
        assert!(!set.market_depth_force_with_spill_pending);
        assert!(!set.pressure_projected_fill_enabled);
        assert_eq!(set.pressure_projected_min_used_pct, 70);
        assert_eq!(set.daily_free_target_pct, 25);
        assert_eq!(set.daily_free_target_session_multiplier_pct, 200);
        assert_eq!(set.daily_free_target_fallback_session_bytes, 1024);
        assert!(!set.drain_hold_counts_archive);
    }

    #[test]
    fn test_partition_retention_full_section_parses() {
        let cfg: PartitionRetentionConfig = toml::from_str(
            "retention_days = 90\nmarket_data_hot_days = 35\narchive_enabled = true\narchive_bucket = \"tv-prod-cold\"\nmax_partitions_per_run = 50\n",
        )
        .expect("full section must parse");
        assert!(cfg.archive_enabled);
        assert_eq!(cfg.archive_bucket, "tv-prod-cold");
        // 35, NOT the 15 default: this test parses an EXPLICIT value and
        // exists to prove an explicit setting overrides the default. If this
        // ever tracks the default it stops testing anything.
        assert_eq!(cfg.market_data_hot_days, 35);
        assert_eq!(cfg.max_partitions_per_run, 50);
    }

    // =======================================================================
    // [rest_candle_fold] — RestCandleFoldConfig pins (rest-candle plan Item 2)
    // =======================================================================

    #[test]
    fn test_rest_candle_fold_config_default_off() {
        // Fail-safe pin: the fold is OFF unless a config explicitly turns
        // it on — `Default` and the serde default (absent keys) must agree.
        assert!(!RestCandleFoldConfig::default().enabled);
        assert_eq!(RestCandleFoldConfig::default().catchup_days, 35);
        let cfg: RestCandleFoldConfig = toml::from_str("")
            .expect("empty [rest_candle_fold] section must parse via serde defaults");
        assert!(!cfg.enabled, "absent enabled key must deserialize to false");
        assert_eq!(cfg.catchup_days, 35, "serde catchup_days default is 35");
    }

    #[test]
    fn test_rest_candle_fold_config_validate_bounds() {
        // The 1..=370 catch-up envelope: both edges accepted, both
        // neighbours rejected (a 0/371 window is a config typo, not a
        // legitimate ask).
        let cfg = |catchup_days: u32| RestCandleFoldConfig {
            enabled: true,
            catchup_days,
        };
        assert!(cfg(1).validate().is_ok(), "lower edge 1 must be accepted");
        assert!(
            cfg(370).validate().is_ok(),
            "upper edge 370 must be accepted"
        );
        assert!(cfg(0).validate().is_err(), "0 must be rejected");
        assert!(cfg(371).validate().is_err(), "371 must be rejected");
    }

    // =======================================================================
    // [market_ram_store] — MarketRamStoreConfig pins (ram-residency plan
    // Item 1, operator directive 2026-07-16)
    // =======================================================================

    #[test]
    fn test_market_ram_store_config_default_off() {
        // Fail-safe: Default AND an empty-TOML deserialize are BOTH
        // disabled with the documented depth/cap defaults — an absent
        // [market_ram_store] section installs nothing.
        assert!(!MarketRamStoreConfig::default().enabled);
        assert_eq!(MarketRamStoreConfig::default().spot_days, 35);
        assert_eq!(MarketRamStoreConfig::default().chain_row_cap, 1_000);
        let cfg: MarketRamStoreConfig =
            toml::from_str("").expect("an empty [market_ram_store] section must deserialize");
        assert!(!cfg.enabled, "serde default must be OFF (fail-safe)");
        assert_eq!(cfg.spot_days, 35);
        assert_eq!(cfg.chain_row_cap, 1_000);
    }

    #[test]
    fn test_market_ram_store_config_validate_bounds() {
        // spot_days shares the 1..=370 envelope with
        // rest_candle_fold.catchup_days; chain_row_cap is 200..=5_000
        // (PR-2 round-1: a foot-gun tiny cap would make every chain
        // rehydrate window permanently hit its LIMIT tripwire).
        let cfg = |spot_days: u32, chain_row_cap: u32| MarketRamStoreConfig {
            enabled: true,
            spot_days,
            chain_row_cap,
        };
        assert!(
            cfg(1, 200).validate().is_ok(),
            "lower edges must be accepted"
        );
        assert!(
            cfg(370, 5_000).validate().is_ok(),
            "upper edges must be accepted"
        );
        assert!(cfg(0, 1_000).validate().is_err(), "spot_days 0 rejected");
        assert!(
            cfg(371, 1_000).validate().is_err(),
            "spot_days 371 rejected"
        );
        assert!(
            cfg(35, 199).validate().is_err(),
            "chain_row_cap 199 rejected (rehydrate-tripwire floor)"
        );
        assert!(cfg(35, 0).validate().is_err(), "chain_row_cap 0 rejected");
        assert!(
            cfg(35, 5_001).validate().is_err(),
            "chain_row_cap 5001 rejected"
        );
    }

    // =======================================================================
    // B6 mutation kills: live-trading sandbox gate pure helpers
    // =======================================================================

    #[test]
    fn test_ist_date_from_utc_crosses_midnight_forward() {
        // 2026-01-01T20:00:00Z = 2026-01-02 01:30 IST → date must be Jan 2.
        // Kills `+`→`-` (UTC−5:30 would give Jan 1 14:30 → Jan 1).
        let utc = chrono::DateTime::parse_from_rfc3339("2026-01-01T20:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        assert_eq!(
            ist_date_from_utc(utc),
            chrono::NaiveDate::from_ymd_opt(2026, 1, 2).unwrap()
        );
    }

    #[test]
    fn test_ist_date_from_utc_early_utc_hours_stay_same_day() {
        // 2026-01-01T05:00:00Z = 2026-01-01 10:30 IST → Jan 1. Under the
        // `-` mutant this would be 2025-12-31 23:30 → Dec 31 (killed).
        let utc = chrono::DateTime::parse_from_rfc3339("2026-01-01T05:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        assert_eq!(
            ist_date_from_utc(utc),
            chrono::NaiveDate::from_ymd_opt(2026, 1, 1).unwrap()
        );
    }

    #[test]
    fn test_is_before_live_trading_earliest_boundary() {
        // Kills `<`→`<=` (earliest day itself must be ALLOWED), `<`→`==`
        // (day before must block), and `<`→`>` (day after must not block).
        let earliest = chrono::NaiveDate::from_ymd_opt(
            crate::constants::LIVE_TRADING_EARLIEST_YEAR,
            crate::constants::LIVE_TRADING_EARLIEST_MONTH,
            crate::constants::LIVE_TRADING_EARLIEST_DAY,
        )
        .unwrap();
        let day_before = earliest.pred_opt().unwrap();
        let day_after = earliest.succ_opt().unwrap();
        assert!(
            is_before_live_trading_earliest(day_before, earliest),
            "day before earliest must be blocked"
        );
        assert!(
            !is_before_live_trading_earliest(earliest, earliest),
            "the earliest date itself must be allowed (strict <, not <=)"
        );
        assert!(
            !is_before_live_trading_earliest(day_after, earliest),
            "days after earliest must be allowed"
        );
    }

    // =======================================================================
    // LOUD-EXPIRY tripwire tests (2026-07-14 re-arm) — dates injected, never
    // wall-clock-dependent (no time-bomb tests).
    // =======================================================================

    #[test]
    fn test_expired_live_gates_empty_today() {
        // At the re-arm date (2026-07-14) every gate carries the 2099-12-31
        // sentinel — nothing is expired.
        let today = chrono::NaiveDate::from_ymd_opt(2026, 7, 14).unwrap();
        assert!(
            expired_live_gates(today, &default_sandbox_only_until()).is_empty(),
            "no gate may read expired at the 2026-07-14 re-arm date"
        );
    }

    #[test]
    fn test_expired_live_gates_all_at_2100() {
        // Past the sentinel, all three compile-time gates are silent no-ops —
        // the tripwire must name every one of them. A configured value EQUAL
        // to the compiled default must NOT double-warn (gate 3 already covers
        // that exact date — no `sandbox_only_until_configured` entry).
        let today = chrono::NaiveDate::from_ymd_opt(2100, 1, 1).unwrap();
        let expired = expired_live_gates(today, &default_sandbox_only_until());
        assert_eq!(
            expired,
            vec![
                "LIVE_TRADING_EARLIEST",
                "SANDBOX_DEADLINE_EPOCH_SECS",
                "sandbox_only_until_default",
            ],
            "at 2100-01-01 all three date gates must be reported expired, \
             with NO duplicate configured entry for the default value"
        );
    }

    #[test]
    fn test_expired_live_gates_per_gate_granularity() {
        // The check is strictly-past per gate: ON the sentinel date itself no
        // gate is expired; the DAY AFTER, every 2099-12-31 gate is.
        let sentinel = chrono::NaiveDate::from_ymd_opt(2099, 12, 31).unwrap();
        assert!(
            expired_live_gates(sentinel, &default_sandbox_only_until()).is_empty(),
            "a gate dated today is NOT expired (strictly-past check)"
        );
        let day_after = sentinel.succ_opt().unwrap();
        assert_eq!(
            expired_live_gates(day_after, &default_sandbox_only_until()).len(),
            3,
            "the day after the sentinel every gate reads expired"
        );
    }

    #[test]
    fn test_expired_live_gates_configured_past_date_warns() {
        // Review round 1 (2026-07-14): the historical incident WAS the
        // configured base.toml value (2026-06-30) expiring — a configured
        // past date that is neither the default nor the disable sentinel
        // MUST be named by the tripwire.
        let today = chrono::NaiveDate::from_ymd_opt(2026, 7, 14).unwrap();
        assert_eq!(
            expired_live_gates(today, "2026-06-30"),
            vec!["sandbox_only_until_configured"],
            "a configured past date (the 2026-06-30 incident class) must warn"
        );
    }

    #[test]
    fn test_expired_live_gates_configured_future_silent() {
        // A configured FUTURE date (non-default) is an armed gate — silent.
        let today = chrono::NaiveDate::from_ymd_opt(2026, 7, 14).unwrap();
        assert!(
            expired_live_gates(today, "2097-01-01").is_empty(),
            "a configured future date must not warn"
        );
    }

    #[test]
    fn test_expired_live_gates_disable_sentinel_silent() {
        // The documented intentional-disable sentinel (exactly 1970-01-01)
        // is exempt — that expiry is deliberate, not drift.
        let today = chrono::NaiveDate::from_ymd_opt(2026, 7, 14).unwrap();
        assert!(
            expired_live_gates(today, SANDBOX_ONLY_UNTIL_DISABLE_SENTINEL).is_empty(),
            "the documented 1970-01-01 disable sentinel must not warn"
        );
        // But any OTHER ancient date is NOT the sentinel — it warns.
        assert_eq!(
            expired_live_gates(today, "1970-01-02"),
            vec!["sandbox_only_until_configured"],
            "only the exact documented sentinel is exempt"
        );
    }

    #[test]
    fn test_expired_live_gates_configured_and_default_both_named_when_distinct() {
        // Past the default sentinel with a DIFFERENT configured past date:
        // both the default gate and the configured gate must be named.
        let today = chrono::NaiveDate::from_ymd_opt(2100, 1, 2).unwrap();
        let expired = expired_live_gates(today, "2099-06-30");
        assert!(
            expired.contains(&"sandbox_only_until_default"),
            "the expired compiled default must still be caught: {expired:?}"
        );
        assert!(
            expired.contains(&"sandbox_only_until_configured"),
            "the distinct expired configured value must also be caught: {expired:?}"
        );
    }

    // =======================================================================

    /// Helper: creates a valid ApplicationConfig for testing.
    /// Modify individual fields to test specific validation failures.
    fn make_valid_config() -> ApplicationConfig {
        ApplicationConfig {
            trading: TradingConfig {
                market_open_time: "09:00:00".to_string(),
                market_close_time: "15:30:00".to_string(),
                order_cutoff_time: "15:29:00".to_string(),
                data_collection_start: "09:00:00".to_string(),
                data_collection_end: "15:30:00".to_string(),
                timezone: "Asia/Kolkata".to_string(),
                max_orders_per_second: 10,
                nse_holidays: vec![
                    NseHolidayEntry {
                        date: "2026-01-26".to_string(),
                        name: "Republic Day".to_string(),
                    },
                    NseHolidayEntry {
                        date: "2026-03-03".to_string(),
                        name: "Holi".to_string(),
                    },
                ],
                muhurat_trading_dates: vec![MuhuratTradingEntry {
                    date: "2026-11-08".to_string(),
                    name: "Diwali 2026".to_string(),
                    session_start_ist: "14:05".to_string(),
                    session_end_ist: "15:40".to_string(),
                }],
                nse_mock_trading_dates: vec![],
            },
            dhan: DhanConfig {
                websocket_url: "wss://api-feed.dhan.co".to_string(),
                order_update_websocket_url: "wss://api-order-update.dhan.co".to_string(),
                rest_api_base_url: "https://api.dhan.co/v2".to_string(),
                sandbox_base_url: "https://sandbox.dhan.co/v2".to_string(),
                auth_base_url: "https://auth.dhan.co".to_string(),
                instrument_csv_url: "https://images.dhan.co/api-data/api-scrip-master-detailed.csv"
                    .to_string(),
                instrument_csv_fallback_url: "https://images.dhan.co/api-data/api-scrip-master.csv"
                    .to_string(),
                max_instruments_per_connection: 5000,
                max_websocket_connections: 5,
            },
            questdb: QuestDbConfig {
                host: "tv-questdb".to_string(),
                http_port: 9000,
                pg_port: 8812,
                ilp_port: 9009,
            },
            // `prometheus: PrometheusConfig` DELETED in #O5 (2026-05-30).
            network: NetworkConfig {
                request_timeout_ms: 5000,
                websocket_connect_timeout_ms: 10000,
                retry_initial_delay_ms: 100,
                retry_max_delay_ms: 30000,
                retry_max_attempts: 5,
            },
            token: TokenConfig {
                refresh_before_expiry_hours: 1,
                token_validity_hours: 24,
            },
            risk: RiskConfig {
                max_daily_loss_percent: 2.0,
                max_position_size_lots: 100,
            },
            logging: LoggingConfig {
                level: "info".to_string(),
                format: "json".to_string(),
                log_to_stdout: false,
            },
            instrument: InstrumentConfig {
                daily_download_time: "08:55:00".to_string(),
                csv_cache_directory: "/tmp/tv-cache".to_string(),
                csv_cache_filename: "instruments.csv".to_string(),
                csv_download_timeout_secs: 120,
                build_window_start: "08:25:00".to_string(),
                build_window_end: "08:55:00".to_string(),
            },
            api: ApiConfig {
                host: "0.0.0.0".to_string(),
                port: 3001,
                allowed_origins: default_allowed_origins(),
            },
            notification: NotificationConfig::default(),
            observability: ObservabilityConfig::default(),
            historical: HistoricalDataConfig::default(),
            strategy: StrategyConfig::default(),
            index_constituency: IndexConstituencyConfig::default(),
            greeks: GreeksConfig::default(),
            infrastructure: InfrastructureConfig::default(),
            partition_retention: PartitionRetentionConfig::default(),
            // movers: MoversConfig retired in PR #2 (2026-05-18).
            features: FeaturesConfig::default(),
            engine: EngineConfig::default(),
            // in_mem: InMemConfig retired 2026-07-19 (BATCH-5 dead-code cleanup).
            feeds: FeedsConfig::default(),
            scoreboard: ScoreboardConfig::default(),
            oms_reconcile: OmsReconcileConfig::default(),
            dhan_data_api: DhanDataApiConfig::default(),
            depth_unsubscribe_probe: DepthUnsubscribeProbeConfig::default(),
            depth_storage: DepthStorageConfig::default(),
            raw_only_tables: RawOnlyTablesConfig::default(),
            tick_storage: TickStorageConfig::default(),
            tf_consistency: TfConsistencyConfig::default(),
            rest_candle_fold: RestCandleFoldConfig::default(),
            market_ram_store: MarketRamStoreConfig::default(),
            order_runtime: OrderRuntimeConfig::default(),
            dhan_order_push: DhanOrderPushConfig::default(),
            order_update_events: OrderUpdateEventsConfig::default(),
            order_leg_pnl: OrderLegPnlConfig::default(),
            dhan_universe: DhanUniverseConfig::default(),
            dhan_feed: DhanFeedConfig::default(),
            dhan_margin_gate: DhanMarginGateConfig::default(),
            exit_orders: ExitOrdersConfig::default(),
            raw_frame_archive: RawFrameArchiveConfig::default(),
            memory_watchdog: MemoryWatchdogConfig::default(),
            task_heartbeat: TaskHeartbeatConfig::default(),
            operator_movers: OperatorMoversConfig::default(),
            live_fill: LiveFillConfig::default(),
            brutex_tools: BrutexToolsConfig::default(),
            fno_ban: FnoBanConfig::default(),
            charges: crate::charges_config::ChargesConfig::default(),
            contract_facts: crate::contract_facts_config::ContractFactsConfig::default(),
            contract_quality: Default::default(),
            expiry_settlement: Default::default(),
            freeze_limits: Default::default(),
            market_halt: crate::market_halt::MarketHaltConfig::default(),
            overnight_check: crate::overnight_changes::OvernightCheckConfig::default(),
            option_chain: Default::default(),
            price_bands: crate::price_bands_config::PriceBandsConfig::default(),
            strike_rules: crate::strike_rules_config::StrikeRulesConfig::default(),
            special_sessions: crate::special_days::SpecialSessionsConfig::default(),
            trading_control: TradingControlConfig::default(),
            strategy_books: crate::strategy_books_config::StrategyBooksConfig::default(),
            trade_diary: crate::trade_diary_config::TradeDiaryConfig::default(),
        }
    }

    // -----------------------------------------------------------------------
    // TradingMode tests
    // -----------------------------------------------------------------------
    #[test]
    fn test_trading_mode_default_is_paper() {
        assert_eq!(TradingMode::default(), TradingMode::Paper);
    }

    #[test]
    fn test_trading_mode_paper_no_http() {
        assert!(!TradingMode::Paper.is_http_active());
        assert!(TradingMode::Paper.is_paper());
        assert!(!TradingMode::Paper.is_live());
        assert!(!TradingMode::Paper.is_sandbox());
    }

    #[test]
    fn test_trading_mode_sandbox_has_http() {
        assert!(TradingMode::Sandbox.is_http_active());
        assert!(!TradingMode::Sandbox.is_paper());
        assert!(!TradingMode::Sandbox.is_live());
        assert!(TradingMode::Sandbox.is_sandbox());
    }

    #[test]
    fn test_trading_mode_live_has_http() {
        assert!(TradingMode::Live.is_http_active());
        assert!(!TradingMode::Live.is_paper());
        assert!(TradingMode::Live.is_live());
        assert!(!TradingMode::Live.is_sandbox());
    }

    #[test]
    fn test_trading_mode_as_str() {
        assert_eq!(TradingMode::Paper.as_str(), "paper");
        assert_eq!(TradingMode::Sandbox.as_str(), "sandbox");
        assert_eq!(TradingMode::Live.as_str(), "live");
    }

    #[test]
    fn test_trading_mode_deserialize_lowercase() {
        let paper: TradingMode = serde_json::from_str("\"paper\"").unwrap();
        assert_eq!(paper, TradingMode::Paper);
        let sandbox: TradingMode = serde_json::from_str("\"sandbox\"").unwrap();
        assert_eq!(sandbox, TradingMode::Sandbox);
        let live: TradingMode = serde_json::from_str("\"live\"").unwrap();
        assert_eq!(live, TradingMode::Live);
    }

    #[test]
    fn test_trading_mode_serialize_lowercase() {
        assert_eq!(
            serde_json::to_string(&TradingMode::Paper).unwrap(),
            "\"paper\""
        );
        assert_eq!(
            serde_json::to_string(&TradingMode::Sandbox).unwrap(),
            "\"sandbox\""
        );
        assert_eq!(
            serde_json::to_string(&TradingMode::Live).unwrap(),
            "\"live\""
        );
    }

    // -----------------------------------------------------------------------

    #[test]
    fn test_valid_config_passes_validation() {
        let config = make_valid_config();
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_wrong_timezone_fails() {
        let mut config = make_valid_config();
        config.trading.timezone = "UTC".to_string();
        let err = config.validate().unwrap_err();
        assert!(err.to_string().contains("Asia/Kolkata"));
    }

    #[test]
    fn test_invalid_time_format_fails() {
        let mut config = make_valid_config();
        config.trading.market_open_time = "9:15".to_string(); // Missing seconds
        let err = config.validate().unwrap_err();
        assert!(err.to_string().contains("market_open_time"));
    }

    #[test]
    fn test_sebi_order_limit_exceeded_fails() {
        let mut config = make_valid_config();
        config.trading.max_orders_per_second = 11; // SEBI limit is 10
        let err = config.validate().unwrap_err();
        assert!(err.to_string().contains("SEBI"));
    }

    #[test]
    fn test_sebi_order_limit_at_boundary_passes() {
        let mut config = make_valid_config();
        config.trading.max_orders_per_second = 10; // Exactly at limit
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_token_refresh_exceeds_validity_fails() {
        let mut config = make_valid_config();
        config.token.refresh_before_expiry_hours = 25;
        config.token.token_validity_hours = 24;
        let err = config.validate().unwrap_err();
        assert!(err.to_string().contains("refresh_before_expiry_hours"));
    }

    #[test]
    fn test_token_refresh_equals_validity_fails() {
        let mut config = make_valid_config();
        config.token.refresh_before_expiry_hours = 24;
        config.token.token_validity_hours = 24;
        let err = config.validate().unwrap_err();
        assert!(err.to_string().contains("refresh_before_expiry_hours"));
    }

    #[test]
    fn test_zero_request_timeout_fails() {
        let mut config = make_valid_config();
        config.network.request_timeout_ms = 0;
        let err = config.validate().unwrap_err();
        assert!(err.to_string().contains("request_timeout_ms"));
    }

    #[test]
    fn test_zero_retry_attempts_fails() {
        let mut config = make_valid_config();
        config.network.retry_max_attempts = 0;
        let err = config.validate().unwrap_err();
        assert!(err.to_string().contains("retry_max_attempts"));
    }

    #[test]
    fn test_zero_daily_loss_percent_fails() {
        let mut config = make_valid_config();
        config.risk.max_daily_loss_percent = 0.0;
        let err = config.validate().unwrap_err();
        assert!(err.to_string().contains("max_daily_loss_percent"));
    }

    #[test]
    fn test_negative_daily_loss_percent_fails() {
        let mut config = make_valid_config();
        config.risk.max_daily_loss_percent = -5.0;
        let err = config.validate().unwrap_err();
        assert!(err.to_string().contains("max_daily_loss_percent"));
    }

    #[test]
    fn test_daily_loss_percent_over_100_fails() {
        let mut config = make_valid_config();
        config.risk.max_daily_loss_percent = 100.1;
        let err = config.validate().unwrap_err();
        assert!(err.to_string().contains("max_daily_loss_percent"));
    }

    #[test]
    fn test_daily_loss_percent_at_100_passes() {
        let mut config = make_valid_config();
        config.risk.max_daily_loss_percent = 100.0;
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_daily_loss_percent_nan_fails() {
        let mut config = make_valid_config();
        config.risk.max_daily_loss_percent = f64::NAN;
        let err = config.validate().unwrap_err();
        assert!(err.to_string().contains("max_daily_loss_percent"));
    }

    #[test]
    fn test_daily_loss_percent_inf_fails() {
        let mut config = make_valid_config();
        config.risk.max_daily_loss_percent = f64::INFINITY;
        let err = config.validate().unwrap_err();
        assert!(err.to_string().contains("max_daily_loss_percent"));
    }

    #[test]
    fn test_daily_loss_percent_neg_inf_fails() {
        let mut config = make_valid_config();
        config.risk.max_daily_loss_percent = f64::NEG_INFINITY;
        let err = config.validate().unwrap_err();
        assert!(err.to_string().contains("max_daily_loss_percent"));
    }

    #[test]
    fn test_zero_csv_download_timeout_fails() {
        let mut config = make_valid_config();
        config.instrument.csv_download_timeout_secs = 0;
        let err = config.validate().unwrap_err();
        assert!(err.to_string().contains("csv_download_timeout_secs"));
    }

    #[test]
    fn test_invalid_instrument_download_time_fails() {
        let mut config = make_valid_config();
        config.instrument.daily_download_time = "not-a-time".to_string();
        let err = config.validate().unwrap_err();
        assert!(err.to_string().contains("daily_download_time"));
    }

    // --- Dhan Config Validation ---

    #[test]
    fn test_dhan_zero_max_websocket_connections_fails() {
        let mut config = make_valid_config();
        config.dhan.max_websocket_connections = 0;
        let err = config.validate().unwrap_err();
        assert!(err.to_string().contains("max_websocket_connections"));
    }

    #[test]
    fn test_notification_zero_send_timeout_fails() {
        let mut config = make_valid_config();
        config.notification.send_timeout_ms = 0;
        let err = config.validate().unwrap_err();
        assert!(err.to_string().contains("notification.send_timeout_ms"));
    }

    #[test]
    fn test_build_window_start_after_end_fails() {
        let mut config = make_valid_config();
        config.instrument.build_window_start = "09:00:00".to_string();
        config.instrument.build_window_end = "08:30:00".to_string();
        let err = config.validate().unwrap_err();
        assert!(err.to_string().contains("build_window_start"));
    }

    #[test]
    fn test_build_window_start_equals_end_fails() {
        let mut config = make_valid_config();
        config.instrument.build_window_start = "08:30:00".to_string();
        config.instrument.build_window_end = "08:30:00".to_string();
        let err = config.validate().unwrap_err();
        assert!(err.to_string().contains("build_window_start"));
    }

    #[test]
    fn test_invalid_build_window_start_format_fails() {
        let mut config = make_valid_config();
        config.instrument.build_window_start = "8:25".to_string();
        let err = config.validate().unwrap_err();
        assert!(err.to_string().contains("build_window_start"));
    }

    // -----------------------------------------------------------------------
    // Cross-field and boundary validation tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_market_close_before_open_time_values() {
        // Verify that market_close_time > market_open_time in the default config.
        // The validator doesn't currently reject this cross-field case,
        // but the parsed times should have the expected ordering.
        let config = make_valid_config();
        let open = NaiveTime::parse_from_str(&config.trading.market_open_time, "%H:%M:%S").unwrap();
        let close =
            NaiveTime::parse_from_str(&config.trading.market_close_time, "%H:%M:%S").unwrap();
        assert!(
            close > open,
            "market_close_time ({close}) must be after market_open_time ({open})"
        );
    }

    #[test]
    fn test_order_cutoff_before_close() {
        // Verify that order_cutoff_time < market_close_time in the default config.
        let config = make_valid_config();
        let cutoff =
            NaiveTime::parse_from_str(&config.trading.order_cutoff_time, "%H:%M:%S").unwrap();
        let close =
            NaiveTime::parse_from_str(&config.trading.market_close_time, "%H:%M:%S").unwrap();
        assert!(
            cutoff < close,
            "order_cutoff_time ({cutoff}) must be before market_close_time ({close})"
        );
    }

    #[test]
    fn test_historical_lookback_zero_fails() {
        let mut config = make_valid_config();
        config.historical.enabled = true;
        config.historical.lookback_days = 0;
        let err = config.validate().unwrap_err();
        assert!(err.to_string().contains("lookback_days"));
    }

    #[test]
    fn test_historical_lookback_over_90_fails() {
        let mut config = make_valid_config();
        config.historical.enabled = true;
        config.historical.lookback_days = 91;
        let err = config.validate().unwrap_err();
        assert!(err.to_string().contains("lookback_days"));
    }

    #[test]
    fn test_historical_lookback_at_90_passes() {
        let mut config = make_valid_config();
        config.historical.enabled = true;
        config.historical.lookback_days = 90;
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_historical_lookback_at_1_passes() {
        let mut config = make_valid_config();
        config.historical.enabled = true;
        config.historical.lookback_days = 1;
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_historical_request_timeout_zero_fails() {
        let mut config = make_valid_config();
        config.historical.enabled = true;
        config.historical.request_timeout_secs = 0;
        let err = config.validate().unwrap_err();
        assert!(err.to_string().contains("request_timeout_secs"));
    }

    #[test]
    fn test_historical_disabled_skips_validation() {
        let mut config = make_valid_config();
        config.historical.enabled = false;
        config.historical.lookback_days = 999; // Would fail if validated
        config.historical.request_timeout_secs = 0; // Would fail if validated
        assert!(
            config.validate().is_ok(),
            "disabled historical config should skip validation"
        );
    }

    // PR-C3 (2026-07-14): the SubscriptionScope / SubscriptionConfig /
    // effective_main_feed_pool_size test family (feed-mode parsing, scope
    // serde round-trips, the 1-conn pool pin, the dead-flags contract)
    // retired with the deleted subscription surface (scope-lock amendment
    // §B item 2). The PHASE_0_MAIN_FEED_CONNECTION_COUNT constant pin
    // survives below (historical capacity-math anchor).

    // PR #7b — `PHASE_0_MAIN_FEED_CONNECTION_COUNT` is locked at 1.
    #[test]
    fn test_phase_0_main_feed_connection_count_constant_pinned_at_1() {
        // Defensive ratchet — Phase 0 LEAN MVP locks this at 1. Changing
        // to >1 means the Phase 0 scope is no longer "lean" by definition;
        // operator must re-approve and update PHASE_0_TOTAL_SIDS_TARGET
        // capacity math.
        assert_eq!(crate::constants::PHASE_0_MAIN_FEED_CONNECTION_COUNT, 1);
    }

    // =====================================================================
    // Additional coverage: default impls, edge cases, more validation paths
    // =====================================================================

    #[test]
    fn test_strategy_config_default() {
        let config = StrategyConfig::default();
        assert_eq!(config.config_path, "config/strategies.toml");
        assert!((config.capital - 1_000_000.0).abs() < f64::EPSILON);
        assert!(config.dry_run, "dry_run must default to true");
    }

    #[test]
    fn test_notification_config_default() {
        let config = NotificationConfig::default();
        assert_eq!(config.telegram_api_base_url, "https://api.telegram.org");
        assert_eq!(config.send_timeout_ms, 10_000);
        assert!(!config.sns_enabled);
        // Telegram UX Overhaul (2026-07-07) kill switches.
        assert!(config.episode_mode, "episode mode ships ON by default");
        assert_eq!(config.digest_window_secs, 900);
        // Boot bubble (2026-07-09) ships ON by default.
        assert!(config.boot_bubble, "boot bubble ships ON by default");
    }

    #[test]
    fn test_notification_digest_window_secs_clamped_to_60_3600() {
        let mut config = NotificationConfig {
            digest_window_secs: 0,
            ..NotificationConfig::default()
        };
        assert_eq!(
            config.digest_window_secs_clamped(),
            NOTIFICATION_DIGEST_WINDOW_MIN_SECS,
            "fat-fingered 0 clamps to the 60s legacy floor"
        );
        config.digest_window_secs = 86_400;
        assert_eq!(
            config.digest_window_secs_clamped(),
            NOTIFICATION_DIGEST_WINDOW_MAX_SECS,
            "fat-fingered 86400 clamps to the 3600s ceiling"
        );
        config.digest_window_secs = 900;
        assert_eq!(config.digest_window_secs_clamped(), 900);
        config.digest_window_secs = 60;
        assert_eq!(
            config.digest_window_secs_clamped(),
            60,
            "60 == legacy behavior passes through"
        );
    }

    #[test]
    fn test_notification_episode_knobs_deserialize_with_defaults() {
        // Old TOML without the new keys must still deserialize (serde
        // defaults) — config-file rollback safety.
        let toml_str = r#"
            telegram_api_base_url = "https://api.telegram.org"
            send_timeout_ms = 10000
            sns_enabled = false
        "#;
        let config: NotificationConfig =
            toml::from_str(toml_str).expect("legacy notification TOML must parse");
        assert!(config.episode_mode);
        assert_eq!(config.digest_window_secs, 900);
        assert!(
            config.boot_bubble,
            "legacy TOML defaults the boot bubble ON"
        );
    }

    // --- Wave-5 §K-L6/L7/L8 (PR #504c) ratchets -----------------------

    #[test]
    fn test_engine_timeframes_default_is_9_entries_per_pr517() {
        let cfg = TimeframesConfig::default();
        assert_eq!(
            cfg.list.len(),
            9,
            "PR #517 pins 9 timeframes (was 21 in L6) — drift in the runtime list \
             would silently desync from `metrics_catalog::Tf::ALL`."
        );
    }

    #[test]
    fn test_engine_timeframes_default_excludes_seconds_per_l7() {
        let cfg = TimeframesConfig::default();
        assert!(
            !cfg.contains_seconds_tf(),
            "L7 retired all seconds-resolution timeframes \
             (1s/3s/5s/10s/15s/30s) — the default list MUST NOT \
             contain any. Got: {:?}",
            cfg.list,
        );
    }

    #[test]
    fn test_engine_timeframes_default_matches_canonical_set() {
        // Exact-match the PR #517 list so a future commit cannot
        // silently re-order or substitute a TF.
        let cfg = TimeframesConfig::default();
        let expected: Vec<&str> = vec!["1m", "5m", "15m", "30m", "1h", "2h", "3h", "4h", "1d"];
        assert_eq!(cfg.list, expected, "PR #517 timeframe list drifted");
    }

    #[test]
    fn test_engine_timeframes_contains_seconds_tf_helper_detects_30s() {
        let cfg = TimeframesConfig {
            list: vec!["30s".to_string(), "1m".to_string()],
        };
        assert!(
            cfg.contains_seconds_tf(),
            "helper must detect the seconds suffix on `30s`"
        );
    }

    #[test]
    fn test_engine_config_default_inherits_pr517_timeframes() {
        let engine = EngineConfig::default();
        assert_eq!(engine.timeframes.list.len(), 9);
        assert!(!engine.timeframes.contains_seconds_tf());
    }

    // Wave-5 §K-L10 (PR #504d) TickStorageConfig/InMemConfig ratchets REMOVED
    // 2026-07-19 (BATCH-5): the config surface they pinned was retired with the
    // dead TickStorage store.

    #[test]
    fn test_observability_config_default() {
        let config = ObservabilityConfig::default();
        assert_eq!(config.metrics_port, 9091);
        assert!(config.metrics_enabled);
        assert!(config.tracing_enabled);
        assert!(config.otlp_endpoint.contains("4317"));
    }

    #[test]
    fn test_default_metrics_bind_addr_is_loopback() {
        // L123 (Wave-5 plan §AA, SEC-H1): the helper used by
        // `#[serde(default)]` MUST return a loopback address so that
        // configs that omit `metrics_bind_addr` do not silently
        // expose `/metrics` on `0.0.0.0`.
        let addr = ObservabilityConfig::default_metrics_bind_addr();
        assert!(
            addr.is_loopback(),
            "L123: default metrics bind must be loopback, got {addr}"
        );
        assert_eq!(addr, std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST));
    }

    #[test]
    fn test_observability_config_default_metrics_bind_addr_is_loopback() {
        // Mirror the field-level default in the full struct's
        // `Default` impl so future changes to `default()` cannot drift
        // away from the L123 contract.
        let config = ObservabilityConfig::default();
        assert!(
            config.metrics_bind_addr.is_loopback(),
            "Default ObservabilityConfig must bind metrics to loopback (L123)"
        );
    }

    #[test]
    fn test_historical_data_config_default() {
        let config = HistoricalDataConfig::default();
        assert!(config.enabled);
        assert_eq!(config.lookback_days, 90);
        assert_eq!(config.request_timeout_secs, 30);
        assert_eq!(config.max_retries, 3);
        assert_eq!(config.request_delay_ms, 500);
        assert_eq!(config.marker_path, "data/state/historical_fetch_done.json");
    }

    #[test]
    fn test_historical_data_config_default_marker_path_is_exact() {
        // Stable contract — operators / runbooks reference this exact path.
        assert_eq!(
            super::default_historical_marker_path(),
            "data/state/historical_fetch_done.json"
        );
    }

    #[test]
    fn test_index_constituency_config_default() {
        let config = IndexConstituencyConfig::default();
        assert!(config.enabled);
        assert_eq!(config.download_timeout_secs, 30);
        assert_eq!(config.max_concurrent_downloads, 5);
        assert_eq!(config.inter_batch_delay_ms, 200);
    }

    #[test]
    fn test_greeks_config_default() {
        let config = GreeksConfig::default();
        assert!(config.enabled);
        assert_eq!(config.fetch_interval_secs, 60);
        assert!((config.risk_free_rate - 0.10).abs() < f64::EPSILON);
        assert!((config.dividend_yield - 0.0).abs() < f64::EPSILON);
        assert_eq!(config.iv_solver_max_iterations, 50);
        assert!((config.iv_solver_tolerance - 1e-8).abs() < f64::EPSILON);
        assert!((config.day_count - 365.0).abs() < f64::EPSILON);
        assert_eq!(config.rate_mode, "dhan");
    }

    #[test]
    fn test_default_allowed_origins() {
        let origins = default_allowed_origins();
        assert_eq!(origins.len(), 2);
        assert!(origins.contains(&"http://localhost:3000".to_string()));
        assert!(origins.contains(&"http://localhost:3001".to_string()));
    }

    #[test]
    fn test_invalid_market_close_time_fails() {
        let mut config = make_valid_config();
        config.trading.market_close_time = "bad".to_string();
        let err = config.validate().unwrap_err();
        assert!(err.to_string().contains("market_close_time"));
    }

    #[test]
    fn test_invalid_order_cutoff_time_fails() {
        let mut config = make_valid_config();
        config.trading.order_cutoff_time = "bad".to_string();
        let err = config.validate().unwrap_err();
        assert!(err.to_string().contains("order_cutoff_time"));
    }

    #[test]
    fn test_invalid_data_collection_start_fails() {
        let mut config = make_valid_config();
        config.trading.data_collection_start = "bad".to_string();
        let err = config.validate().unwrap_err();
        assert!(err.to_string().contains("data_collection_start"));
    }

    #[test]
    fn test_invalid_data_collection_end_fails() {
        let mut config = make_valid_config();
        config.trading.data_collection_end = "bad".to_string();
        let err = config.validate().unwrap_err();
        assert!(err.to_string().contains("data_collection_end"));
    }

    #[test]
    fn test_invalid_build_window_end_format_fails() {
        let mut config = make_valid_config();
        config.instrument.build_window_end = "bad".to_string();
        let err = config.validate().unwrap_err();
        assert!(err.to_string().contains("build_window_end"));
    }

    #[test]
    fn test_invalid_holiday_date_fails_validation() {
        // Exercises the TradingCalendar::from_config error propagation (line 638)
        let mut config = make_valid_config();
        config.trading.nse_holidays = vec![NseHolidayEntry {
            date: "not-a-date".to_string(),
            name: "Bad Holiday".to_string(),
        }];
        let err = config.validate().unwrap_err();
        assert!(
            err.to_string().contains("not-a-date"),
            "error should mention the bad date: {}",
            err
        );
    }

    // -----------------------------------------------------------------------
    // D1: Sandbox Guard Tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_sandbox_guard_blocks_live_before_earliest_date() {
        // Renamed 2026-07-14 (was `..._before_july` — era-named; the earliest
        // date is now the 2099-12-31 sentinel). Logic is constant-driven and
        // self-adapts to whichever era "today" is in.
        // Date-robust (2026-07-02 coverage-gate fix): the previous version only
        // called validate() with Live INSIDE `if today < earliest`, so from
        // 2026-07-01 the entire D1 live-mode guard block silently fell out of
        // coverage (the `common` floor regression on main). Now validate() runs
        // through the guard UNCONDITIONALLY and the correct branch is asserted
        // for whichever era "today" is in — the guard stays covered forever.
        let mut config = make_valid_config();
        config.strategy.mode = TradingMode::Live;
        let today = (chrono::Utc::now()
            + chrono::TimeDelta::seconds(crate::constants::IST_UTC_OFFSET_SECONDS_I64))
        .date_naive();
        let earliest = chrono::NaiveDate::from_ymd_opt(
            crate::constants::LIVE_TRADING_EARLIEST_YEAR,
            crate::constants::LIVE_TRADING_EARLIEST_MONTH,
            crate::constants::LIVE_TRADING_EARLIEST_DAY,
        )
        .unwrap();
        let result = config.validate();
        if today < earliest {
            let err = result.unwrap_err();
            assert!(
                err.to_string().contains("SANDBOX GUARD"),
                "should mention SANDBOX GUARD: {}",
                err
            );
        } else {
            // On/after the earliest date the D1 date gate passes and validation
            // proceeds through the URL checks.
            result.expect("live mode on/after LIVE_TRADING_EARLIEST_DATE must validate");
        }
    }

    #[test]
    fn test_sandbox_and_paper_modes_always_pass_guard() {
        let mut config = make_valid_config();
        config.strategy.mode = TradingMode::Sandbox;
        assert!(config.validate().is_ok(), "sandbox mode should always pass");

        config.strategy.mode = TradingMode::Paper;
        assert!(config.validate().is_ok(), "paper mode should always pass");
    }

    #[test]
    fn test_base_config_dry_run_is_true() {
        let config = make_valid_config();
        assert!(
            config.strategy.dry_run,
            "default config must have dry_run = true for safety"
        );
    }

    #[test]
    fn test_base_config_mode_is_not_live() {
        let config = make_valid_config();
        assert!(
            !config.strategy.mode.is_live(),
            "default config must NOT be in live mode"
        );
    }

    // -------------------------------------------------------------------
    // GAP 28: Depth config validation tests
    // -------------------------------------------------------------------

    #[test]
    fn test_default_config_trading_mode_is_paper_not_live() {
        let config = make_valid_config();
        assert!(config.strategy.mode.is_paper());
        assert!(!config.strategy.mode.is_live());
        assert!(!config.strategy.mode.is_sandbox());
        assert!(!config.strategy.mode.is_http_active());
    }

    #[test]
    fn test_default_auto_start_is_true() {
        // Covers `default_auto_start` — referenced via `#[serde(default = ...)]`.
        // Boot sequence relies on Docker auto-start being on by default.
        assert!(super::default_auto_start());
    }

    // `test_default_valkey_password_is_empty_string` DELETED in #O4
    // (2026-05-24) along with the `default_valkey_password` helper.

    /// Daily-universe Quote 63 (2026-11-20): `held_days` defaults empty,
    /// parses a list, and validation never refuses an entry (a bad one would
    /// stop the live capture; the storage crate holds every day instead).
    #[test]
    fn test_partition_retention_held_days_default_parse_and_validate() {
        let from_toml: PartitionRetentionConfig =
            toml::from_str("").expect("empty section must parse via defaults");
        assert!(from_toml.held_days.is_empty());
        assert!(PartitionRetentionConfig::default().held_days.is_empty());
        let set: PartitionRetentionConfig =
            toml::from_str("held_days = [\"2026-11-20\"]\n").expect("held_days parses");
        assert_eq!(set.held_days, vec!["2026-11-20".to_string()]);

        let mut config = make_valid_config();
        config.partition_retention.held_days = vec!["2026-11-20".to_string()];
        assert!(config.validate().is_ok());
        config.partition_retention.held_days = vec!["2026-13-40".to_string()];
        assert!(
            config.validate().is_ok(),
            "a bad held_days entry must not stop the boot"
        );
    }

    #[test]
    fn test_validate_url_empty_rest_api_base_url_rejected() {
        // Covers the `bail!("{name} must not be empty")` branch inside
        // the validate_url closure (config.rs:~998).
        let mut config = make_valid_config();
        config.dhan.rest_api_base_url.clear();
        let err = config.validate().unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("must not be empty"),
            "expected empty-url rejection, got: {msg}"
        );
        assert!(
            msg.contains("dhan.rest_api_base_url"),
            "error must name the offending field: {msg}"
        );
    }

    #[test]
    fn test_validate_url_wrong_scheme_rejected() {
        // Covers the `bail!("{name} must start with ...")` branch
        // inside the validate_url closure (config.rs:~1001).
        let mut config = make_valid_config();
        config.dhan.rest_api_base_url = "http://api.dhan.co/v2/".to_string();
        let err = config.validate().unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("must start with 'https://'"),
            "expected scheme rejection, got: {msg}"
        );
    }

    // PR #2 (2026-05-18): MoversConfig defaults guard tests retired
    // alongside the deleted MoversConfig struct and movers pipeline.

    // -----------------------------------------------------------------------
    // PR #4 (2026-05-19) — DepthDynamicConfig tests retired alongside the
    // deletion of `Depth20RootConfig`, `Depth200RootConfig`, and the
    // depth-20 / depth-200 dynamic pipelines. Operator-locked: only the
    // 1 main-feed + 1 order-update WS remain.
    // -----------------------------------------------------------------------

    #[test]
    fn test_pr4_depth_config_structs_removed_marker() {
        let prod = crate::source_scan::production_code_only(include_str!("config.rs"));
        for removed in [
            "struct Depth20RootConfig",
            "struct Depth200RootConfig",
            "struct DepthDynamicConfig",
        ] {
            assert!(
                !prod.contains(removed),
                "PR #4 removed `{removed}` from config.rs production code"
            );
        }
    }

    // `test_default_movers_v2_enabled_is_false_for_safety` removed
    // 2026-07-06 with the dead `movers_v2_enabled` knob (the gated
    // route was deleted in AWS-lifecycle PR #2, 2026-05-18).

    // =======================================================================
    // Groww second-feed scope (operator lock 2026-06-19) — `[feeds]` toggle.
    // See `.claude/rules/project/groww-second-feed-scope-2026-06-19.md`.
    // Covers the toggle-permutation rows of the coverage matrix (Section G):
    // dhan ON/groww OFF (default), groww-only, both, both-off.
    // =======================================================================

    /// RATCHET: EVERY feed defaults OFF, so a fresh deployment or a missing
    /// `[feeds]` block connects nothing.
    ///
    /// This ratchet was inverted on 2026-08-11. It previously required Dhan
    /// to default ON, with the stated reason "a fresh deployment behaves
    /// byte-identically to today's Dhan-only system" — correct when written,
    /// and quietly wrong from the moment the Dhan live feed was retired on
    /// 2026-07-13. After that, "unchanged" meant OFF, and the ratchet was
    /// pinning a default that would silently enable a live market-data lane
    /// whenever the `[feeds]` section was absent, misspelled, or lost.
    ///
    /// A default that fails toward CONNECTING is the wrong direction for a
    /// feed flag. Turning a feed on should require saying so.
    #[test]
    fn test_feeds_config_default_is_every_feed_off() {
        let feeds = FeedsConfig::default();
        assert!(
            !feeds.dhan_enabled,
            "Dhan must default OFF — an absent [feeds] section must never enable a live feed"
        );
        assert!(!feeds.truedata_enabled, "TrueData must default OFF");
    }

    /// Dual-feed scoreboard PR-A (2026-07-10): the `[scoreboard]` section
    /// defaults SAFE-ON (aggregation-only — reads existing tables, no hot
    /// path), trigger at 15:45:00 IST, and a missing section must default,
    /// never error.
    #[test]
    fn test_scoreboard_config_defaults_enabled_safe_on() {
        let sb = ScoreboardConfig::default();
        assert!(sb.enabled, "scoreboard must default ON (aggregation-only)");
        assert!(sb.telegram_enabled);
        assert!(sb.coverage_detail_rows);
        assert!(sb.presence_fold_enabled);
        assert_eq!(
            sb.trigger_secs_of_day_ist, 57_000,
            "trigger must default to 15:50:00 IST (Wave-19A)"
        );
    }

    /// B12 rollback test (`scoreboard_flag_rollback`): flipping
    /// `[scoreboard] enabled = false` must round-trip through TOML — the
    /// tested off-switch path that disables the whole subsystem — and an
    /// EMPTY `[scoreboard]` section must fill every field from defaults.
    #[test]
    fn scoreboard_flag_rollback() {
        use figment::Figment;
        use figment::providers::{Format, Toml};

        #[derive(Deserialize)]
        struct Wrapper {
            #[serde(default)]
            scoreboard: ScoreboardConfig,
        }
        // Rollback shape: enabled=false parses and turns the subsystem off.
        let off: Wrapper = Figment::new()
            .merge(Toml::string("[scoreboard]\nenabled = false\n"))
            .extract()
            .expect("scoreboard rollback TOML must parse");
        assert!(!off.scoreboard.enabled, "rollback flag must stick");
        // Partial section: unspecified keys fill from serde defaults.
        assert!(off.scoreboard.telegram_enabled);
        assert_eq!(off.scoreboard.trigger_secs_of_day_ist, 57_000);
        // Missing section entirely → full defaults, never an error.
        let missing: Wrapper = Figment::new()
            .merge(Toml::string("[feeds]\ndhan_enabled = true\n"))
            .extract()
            .expect("missing [scoreboard] must default");
        assert!(missing.scoreboard.enabled);
    }

    #[test]
    fn test_oms_reconcile_config_default_is_disabled() {
        let d = OmsReconcileConfig::default();
        assert!(
            !d.enabled,
            "oms_reconcile must default OFF (fail-safe; base.toml keeps it off too)"
        );
        assert_eq!(d.interval_secs, 300, "default cadence must be 5 minutes");
        assert!(
            d.trading_hours_only,
            "default must gate to NSE trading hours"
        );
    }

    #[test]
    fn test_dhan_universe_backup_top_n_defaults_to_1000_and_zero_disables() {
        use figment::Figment;
        use figment::providers::{Format, Toml};

        #[derive(Deserialize)]
        struct Wrapper {
            dhan_universe: DhanUniverseConfig,
        }
        // A section written before the key existed reads the operator's 1,000.
        let absent: Wrapper = Figment::new()
            .merge(Toml::string("[dhan_universe]\nenabled = true\n"))
            .extract()
            .expect("absent backup_top_n must default");
        assert_eq!(absent.dhan_universe.backup_top_n, 1_000);
        assert_eq!(DhanUniverseConfig::default().backup_top_n, 1_000);
        let off: Wrapper = Figment::new()
            .merge(Toml::string("[dhan_universe]\nbackup_top_n = 0\n"))
            .extract()
            .expect("0 parses");
        assert_eq!(off.dhan_universe.backup_top_n, 0);
    }

    #[test]
    fn test_dhan_universe_depth_sockets_enabled_defaults_off() {
        use figment::Figment;
        use figment::providers::{Format, Toml};

        #[derive(Deserialize)]
        struct Wrapper {
            dhan_universe: DhanUniverseConfig,
        }
        let absent: Wrapper = Figment::new()
            .merge(Toml::string("[dhan_universe]\nenabled = true\n"))
            .extract()
            .expect("absent depth_sockets_enabled must default");
        assert!(!absent.dhan_universe.depth_sockets_enabled);
        assert!(!DhanUniverseConfig::default().depth_sockets_enabled);
        let on: Wrapper = Figment::new()
            .merge(Toml::string(
                "[dhan_universe]\ndepth_sockets_enabled = true\n",
            ))
            .extract()
            .expect("true parses");
        assert!(on.dhan_universe.depth_sockets_enabled);
    }

    #[test]
    fn test_operator_movers_publish_defaults_on_and_parses_overrides() {
        use figment::Figment;
        use figment::providers::{Format, Toml};

        #[derive(Deserialize)]
        struct Wrapper {
            #[serde(default)]
            operator_movers: OperatorMoversConfig,
        }
        let absent: Wrapper = Figment::new()
            .merge(Toml::string(""))
            .extract()
            .expect("absent section must default");
        assert!(absent.operator_movers.publish_enabled);
        assert!(absent.operator_movers.live_view_bucket.is_empty());
        let set: Wrapper = Figment::new()
            .merge(Toml::string(
                "[operator_movers]\npublish_enabled = false\nlive_view_bucket = \"b\"\n",
            ))
            .extract()
            .expect("section must parse");
        assert!(!set.operator_movers.publish_enabled);
        assert_eq!(set.operator_movers.live_view_bucket, "b");
    }

    #[test]
    fn test_memory_watchdog_defaults_off_and_parses_every_mode() {
        use figment::Figment;
        use figment::providers::{Format, Toml};

        #[derive(Deserialize)]
        struct Wrapper {
            #[serde(default)]
            memory_watchdog: MemoryWatchdogConfig,
            #[serde(default)]
            task_heartbeat: TaskHeartbeatConfig,
        }
        let absent: Wrapper = Figment::new()
            .merge(Toml::string(""))
            .extract()
            .expect("absent sections must default");
        assert_eq!(absent.memory_watchdog, MemoryWatchdogConfig::default());
        assert_eq!(absent.memory_watchdog.mode, MemoryWatchdogMode::Off);
        assert!(!absent.task_heartbeat.respawn_on_missed_beats);
        assert!(absent.memory_watchdog.validate().is_ok());
        for (spelling, want) in [
            ("off", MemoryWatchdogMode::Off),
            ("shadow", MemoryWatchdogMode::Shadow),
            ("act", MemoryWatchdogMode::Act),
        ] {
            let parsed: Wrapper = Figment::new()
                .merge(Toml::string(&format!(
                    "[memory_watchdog]\nmode = \"{spelling}\"\n"
                )))
                .extract()
                .expect("every spelling parses");
            assert_eq!(parsed.memory_watchdog.mode, want);
            assert_eq!(want.as_str(), spelling);
            assert_eq!(
                parsed.memory_watchdog.trim_pct, 70,
                "partial section keeps defaults"
            );
        }
        let bad: Result<Wrapper, _> = Figment::new()
            .merge(Toml::string("[memory_watchdog]\nmode = \"restart\"\n"))
            .extract();
        assert!(bad.is_err(), "an unknown mode must not silently become off");
    }

    #[test]
    fn test_memory_watchdog_validate_rejects_disordered_lines() {
        let ok = MemoryWatchdogConfig::default();
        assert!(ok.validate().is_ok());
        let with = |trim: u8, shed: u8, critical: u8, hysteresis: u8| MemoryWatchdogConfig {
            trim_pct: trim,
            shed_pct: shed,
            critical_pct: critical,
            hysteresis_pct: hysteresis,
            ..ok
        };
        assert!(with(70, 80, 90, 0).validate().is_err(), "zero hysteresis");
        assert!(
            with(70, 80, 90, 11).validate().is_err(),
            "hysteresis over 10"
        );
        assert!(
            with(70, 80, 90, 9).validate().is_ok(),
            "band 9 < gaps of 10"
        );
        assert!(
            with(70, 80, 90, 10).validate().is_err(),
            "band equal to a gap"
        );
        assert!(
            with(70, 72, 90, 5).validate().is_err(),
            "band wider than shed - trim"
        );
        assert!(
            with(70, 80, 83, 5).validate().is_err(),
            "band wider than critical - shed"
        );
        assert!(with(80, 80, 90, 5).validate().is_err(), "trim == shed");
        assert!(with(70, 90, 90, 5).validate().is_err(), "shed == critical");
        assert!(with(70, 80, 100, 5).validate().is_err(), "critical over 99");
        assert!(with(70, 80, 99, 5).validate().is_ok());
        assert!(
            with(5, 80, 90, 5).validate().is_err(),
            "trim must exceed hysteresis"
        );
        assert!(with(6, 8, 10, 1).validate().is_ok(), "tight but ordered");
        assert!(
            with(6, 7, 8, 5).validate().is_err(),
            "band wider than both gaps"
        );
    }

    #[test]
    fn test_frame_silence_fast_path_defaults_to_shadow_and_parses_every_spelling() {
        use figment::Figment;
        use figment::providers::{Format, Toml};

        #[derive(Deserialize)]
        struct Wrapper {
            dhan_universe: DhanUniverseConfig,
        }
        // Absent: the scope lock 2026-10-10 default, shadow (count, never act).
        let absent: Wrapper = Figment::new()
            .merge(Toml::string("[dhan_universe]\nenabled = true\n"))
            .extract()
            .expect("absent frame_silence_fast_path must default");
        assert_eq!(
            absent.dhan_universe.frame_silence_fast_path,
            FrameSilenceFastPath::Shadow
        );
        assert_eq!(
            DhanUniverseConfig::default().frame_silence_fast_path,
            FrameSilenceFastPath::Shadow
        );
        assert_eq!(
            FrameSilenceFastPath::default(),
            FrameSilenceFastPath::Shadow
        );
        for (spelling, want) in [
            ("off", FrameSilenceFastPath::Off),
            ("shadow", FrameSilenceFastPath::Shadow),
            ("act", FrameSilenceFastPath::Act),
        ] {
            let parsed: Wrapper = Figment::new()
                .merge(Toml::string(&format!(
                    "[dhan_universe]\nframe_silence_fast_path = \"{spelling}\"\n"
                )))
                .extract()
                .expect("a documented spelling parses");
            assert_eq!(parsed.dhan_universe.frame_silence_fast_path, want);
            assert_eq!(want.as_str(), spelling);
        }
        // A typo fails the boot rather than silently picking a mode.
        let typo: Result<Wrapper, _> = Figment::new()
            .merge(Toml::string(
                "[dhan_universe]\nframe_silence_fast_path = \"acts\"\n",
            ))
            .extract();
        assert!(typo.is_err(), "an unknown mode must be refused");
    }

    #[test]
    fn test_base_toml_ships_frame_silence_fast_path_shadow() {
        let base = include_str!("../../../config/base.toml");
        let section = base
            .split("\n[dhan_universe]")
            .nth(1)
            .expect("base.toml carries [dhan_universe]");
        let section = section.split("\n[").next().unwrap_or(section);
        assert!(
            section.contains("frame_silence_fast_path = \"shadow\""),
            "base.toml must ship the frame-silence fast paths in shadow mode"
        );
    }

    #[test]
    fn test_ltt_utc_autocorrect_defaults_to_act_and_parses_every_spelling() {
        use figment::Figment;
        use figment::providers::{Format, Toml};

        #[derive(Deserialize)]
        struct Wrapper {
            #[serde(default)]
            dhan_feed: DhanFeedConfig,
        }
        // Absent section and absent key: the scope lock 2026-11-20 default.
        let absent: Wrapper = Figment::new()
            .merge(Toml::string("[questdb]\nhost = \"x\"\n"))
            .extract()
            .expect("absent [dhan_feed] must default");
        assert_eq!(absent.dhan_feed.ltt_utc_autocorrect, LttUtcAutocorrect::Act);
        assert_eq!(LttUtcAutocorrect::default(), LttUtcAutocorrect::Act);
        for (spelling, want) in [
            ("off", LttUtcAutocorrect::Off),
            ("shadow", LttUtcAutocorrect::Shadow),
            ("act", LttUtcAutocorrect::Act),
        ] {
            let parsed: Wrapper = Figment::new()
                .merge(Toml::string(&format!(
                    "[dhan_feed]\nltt_utc_autocorrect = \"{spelling}\"\n"
                )))
                .extract()
                .expect("a documented spelling parses");
            assert_eq!(parsed.dhan_feed.ltt_utc_autocorrect, want);
            assert_eq!(want.as_str(), spelling);
        }
        let typo: Result<Wrapper, _> = Figment::new()
            .merge(Toml::string("[dhan_feed]\nltt_utc_autocorrect = \"on\"\n"))
            .extract();
        assert!(typo.is_err(), "an unknown mode must be refused");
    }

    #[test]
    fn test_base_toml_ships_ltt_utc_autocorrect_act() {
        let base = include_str!("../../../config/base.toml");
        let section = base
            .split("\n[dhan_feed]")
            .nth(1)
            .expect("base.toml carries [dhan_feed]");
        let section = section.split("\n[").next().unwrap_or(section);
        assert!(
            section.contains("ltt_utc_autocorrect = \"act\""),
            "base.toml must ship the Dhan trade-time correction in act mode"
        );
    }

    /// US1-B: absent means off (0); base.toml ships 50 µs.
    #[test]
    fn test_frame_drain_spin_us_defaults_to_off_and_base_ships_fifty() {
        let absent: DhanFeedConfig = toml::from_str("").expect("empty section parses");
        assert_eq!(
            absent.frame_drain_spin_us, 0,
            "absent: off, the old behaviour"
        );
        let set: DhanFeedConfig = toml::from_str("frame_drain_spin_us = 50\n").expect("parses");
        assert_eq!(set.frame_drain_spin_us, 50);
        let base = include_str!("../../../config/base.toml");
        let section = base
            .split("\n[dhan_feed]")
            .nth(1)
            .and_then(|rest| rest.split("\n[").next())
            .expect("base.toml has [dhan_feed]");
        assert!(
            section.contains("frame_drain_spin_us = 50"),
            "base ships 50 µs"
        );
    }

    #[test]
    fn test_depth200_silent_swap_resubscribe_secs_defaults_to_90_and_is_bounded() {
        assert_eq!(
            DhanUniverseConfig::default().depth200_silent_swap_resubscribe_secs,
            90
        );
        let base = include_str!("../../../config/base.toml");
        assert!(base.contains("depth200_silent_swap_resubscribe_secs = 90"));
        // The ceiling stays below the 900 s depth-200 backstop.
        const { assert!(DEPTH200_SILENT_SWAP_RESUBSCRIBE_MAX_SECS < 900) };
        const { assert!(DEPTH200_SILENT_SWAP_RESUBSCRIBE_MIN_SECS >= 10) };
        let mut config = make_valid_config();
        for ok in [10, 90, 600] {
            config.dhan_universe.depth200_silent_swap_resubscribe_secs = ok;
            assert!(config.validate().is_ok(), "{ok} s is inside the bounds");
        }
        for bad in [0, 9, 601, 900] {
            config.dhan_universe.depth200_silent_swap_resubscribe_secs = bad;
            let err = config.validate().expect_err("outside the bounds");
            assert!(
                err.to_string()
                    .contains("depth200_silent_swap_resubscribe_secs")
            );
        }
    }

    #[test]
    fn test_oms_reconcile_config_serde_defaults_and_round_trip() {
        use figment::Figment;
        use figment::providers::{Format, Toml};

        #[derive(Deserialize)]
        struct Wrapper {
            #[serde(default)]
            oms_reconcile: OmsReconcileConfig,
        }
        // Missing section entirely → disabled with full defaults, never an error.
        let missing: Wrapper = Figment::new()
            .merge(Toml::string("[other]\nx = 1\n"))
            .extract()
            .expect("missing [oms_reconcile] must default, not error");
        assert!(!missing.oms_reconcile.enabled);
        assert_eq!(missing.oms_reconcile.interval_secs, 300);
        assert!(missing.oms_reconcile.trading_hours_only);
        // Empty section (no keys) → disabled via the field-level defaults.
        let empty: Wrapper = Figment::new()
            .merge(Toml::string("[oms_reconcile]\n"))
            .extract()
            .expect("empty [oms_reconcile] must default, not error");
        assert!(!empty.oms_reconcile.enabled);
        assert_eq!(empty.oms_reconcile.interval_secs, 300);
        // Explicit values round-trip.
        let on: Wrapper = Figment::new()
            .merge(Toml::string(
                "[oms_reconcile]\nenabled = true\ninterval_secs = 120\ntrading_hours_only = false\n",
            ))
            .extract()
            .expect("explicit [oms_reconcile] values must round-trip");
        assert!(on.oms_reconcile.enabled);
        assert_eq!(on.oms_reconcile.interval_secs, 120);
        assert!(!on.oms_reconcile.trading_hours_only);
    }

    #[test]
    fn test_oms_reconcile_interval_validation_bounds() {
        let mut cfg = OmsReconcileConfig {
            interval_secs: 59,
            ..OmsReconcileConfig::default()
        };
        assert!(cfg.validate().is_err(), "59s is below the 60s floor");
        cfg.interval_secs = 60;
        assert!(cfg.validate().is_ok(), "60s floor is inclusive");
        cfg.interval_secs = 3600;
        assert!(cfg.validate().is_ok(), "3600s ceiling is inclusive");
        cfg.interval_secs = 3601;
        assert!(cfg.validate().is_err(), "3601s is above the ceiling");
    }

    #[test]
    fn test_application_config_validate_rejects_bad_reconcile_interval() {
        let mut config = make_valid_config();
        config.oms_reconcile.interval_secs = 59;
        let err = config
            .validate()
            .expect_err("59s reconcile interval must fail whole-config validation");
        assert!(
            err.to_string().contains("oms_reconcile.interval_secs"),
            "error must name the offending key, got: {err}"
        );
        config.oms_reconcile.interval_secs = 300;
        config
            .validate()
            .expect("default reconcile interval must pass whole-config validation");
    }

    /// 2026-07-14 operator pacing directive: `[dhan_data_api] target_rps`
    /// defaults to the directed 3 (via `Default`, a missing section, and
    /// an empty section), explicit values round-trip, and `validate()`
    /// rejects anything outside the 2..=4 ladder.
    #[test]
    fn test_dhan_data_api_config_default_is_3_and_round_trips() {
        use figment::Figment;
        use figment::providers::{Format, Toml};

        assert_eq!(
            DhanDataApiConfig::default().target_rps,
            3,
            "target_rps must default to the operator-directed 3"
        );

        #[derive(Deserialize)]
        struct Wrapper {
            #[serde(default)]
            dhan_data_api: DhanDataApiConfig,
        }
        let missing: Wrapper = Figment::new()
            .merge(Toml::string("[other]\nx = 1\n"))
            .extract()
            .expect("missing [dhan_data_api] must default, not error");
        assert_eq!(missing.dhan_data_api.target_rps, 3);
        let empty: Wrapper = Figment::new()
            .merge(Toml::string("[dhan_data_api]\n"))
            .extract()
            .expect("empty [dhan_data_api] must default, not error");
        assert_eq!(empty.dhan_data_api.target_rps, 3);
        let two: Wrapper = Figment::new()
            .merge(Toml::string("[dhan_data_api]\ntarget_rps = 2\n"))
            .extract()
            .expect("explicit target_rps must round-trip");
        assert_eq!(two.dhan_data_api.target_rps, 2);
    }

    /// The 2..=4 pacing ladder is REJECTED-at-boot enforced: 0/1/5 fail,
    /// every in-range value passes.
    #[test]
    fn test_dhan_data_api_config_validate_rejects_out_of_range() {
        for bad in [0_u32, 1, 5, 100] {
            let cfg = DhanDataApiConfig { target_rps: bad };
            assert!(
                cfg.validate().is_err(),
                "target_rps {bad} must be rejected (legal range 2..=4)"
            );
        }
        for good in [2_u32, 3, 4] {
            let cfg = DhanDataApiConfig { target_rps: good };
            assert!(cfg.validate().is_ok(), "target_rps {good} must pass");
        }
    }

    /// 🔷 DHAN margin gate (2026-07-14): `[dhan_margin_gate]` is FAIL-SAFE
    /// default OFF on every path — `Default`, a missing section, and an
    /// empty section — with the shared-account defaults (50% tenant budget,
    /// 5 req/sec self-cap — the funds/margin rate bucket is Assumed
    /// Non-Trading, unnamed by Dhan's docs) intact on all of them.
    #[test]
    fn test_dhan_margin_gate_config_default_is_disabled() {
        use figment::Figment;
        use figment::providers::{Format, Toml};

        let d = DhanMarginGateConfig::default();
        assert!(!d.enabled, "margin gate must default OFF (fail-safe)");
        assert_eq!(d.tenant_budget_percent, 50);
        assert_eq!(d.rest_self_cap_per_sec, 5);

        #[derive(Deserialize)]
        struct Wrapper {
            #[serde(default)]
            dhan_margin_gate: DhanMarginGateConfig,
        }
        // Missing section entirely → disabled, never an error.
        let missing: Wrapper = Figment::new()
            .merge(Toml::string("[other]\nx = 1\n"))
            .extract()
            .expect("missing [dhan_margin_gate] must default, not error");
        assert!(!missing.dhan_margin_gate.enabled);
        assert_eq!(missing.dhan_margin_gate.tenant_budget_percent, 50);
        assert_eq!(missing.dhan_margin_gate.rest_self_cap_per_sec, 5);
        // Empty section (no keys) → disabled via the field-level default.
        let empty: Wrapper = Figment::new()
            .merge(Toml::string("[dhan_margin_gate]\n"))
            .extract()
            .expect("empty [dhan_margin_gate] must default, not error");
        assert!(!empty.dhan_margin_gate.enabled);
        assert_eq!(empty.dhan_margin_gate.tenant_budget_percent, 50);
        assert_eq!(empty.dhan_margin_gate.rest_self_cap_per_sec, 5);
    }

    /// Shared-account tenant budget: 0% and >50% are REJECTED at boot
    /// (the Dhan account is pooled with the BruteX co-tenant — our entries
    /// may never claim more than half the pooled balance); the 1..=50
    /// boundaries pass.
    #[test]
    fn test_dhan_margin_gate_validate_rejects_over_50_percent() {
        for bad in [0_u8, 51, 100] {
            let cfg = DhanMarginGateConfig {
                tenant_budget_percent: bad,
                ..DhanMarginGateConfig::default()
            };
            assert!(
                cfg.validate().is_err(),
                "tenant_budget_percent {bad} must be rejected (legal range 1..=50)"
            );
        }
        for good in [1_u8, 50] {
            let cfg = DhanMarginGateConfig {
                tenant_budget_percent: good,
                ..DhanMarginGateConfig::default()
            };
            assert!(
                cfg.validate().is_ok(),
                "tenant_budget_percent {good} must pass"
            );
        }
    }

    /// Funds/margin REST self-cap: 0/1 (below the 2-call entry burst) and
    /// 11+ (over half of the ASSUMED Non-Trading 20/sec bucket — unnamed
    /// by Dhan's docs) are REJECTED; the 2..=10 boundaries pass.
    #[test]
    fn test_dhan_margin_gate_validate_rejects_rest_cap_out_of_range() {
        for bad in [0_u32, 1, 11, 100] {
            let cfg = DhanMarginGateConfig {
                rest_self_cap_per_sec: bad,
                ..DhanMarginGateConfig::default()
            };
            assert!(
                cfg.validate().is_err(),
                "rest_self_cap_per_sec {bad} must be rejected (legal range 2..=10)"
            );
        }
        for good in [2_u32, 10] {
            let cfg = DhanMarginGateConfig {
                rest_self_cap_per_sec: good,
                ..DhanMarginGateConfig::default()
            };
            assert!(
                cfg.validate().is_ok(),
                "rest_self_cap_per_sec {good} must pass"
            );
        }
    }

    /// Daily timeframe-consistency verifier (operator 2026-07-13): the
    /// `[tf_consistency]` section is fail-safe DEFAULT-OFF — via `Default`,
    /// via a missing section, and via an empty section — and the explicit
    /// base.toml opt-in round-trips.
    #[test]
    fn test_tf_consistency_config_default_off_and_round_trip() {
        use figment::Figment;
        use figment::providers::{Format, Toml};

        assert!(
            !TfConsistencyConfig::default().enabled,
            "tf_consistency must default OFF (fail-safe; base.toml opts in)"
        );

        #[derive(Deserialize)]
        struct Wrapper {
            #[serde(default)]
            tf_consistency: TfConsistencyConfig,
        }
        // Missing section entirely → disabled, never an error.
        let missing: Wrapper = Figment::new()
            .merge(Toml::string("[other]\nx = 1\n"))
            .extract()
            .expect("missing [tf_consistency] must default, not error");
        assert!(!missing.tf_consistency.enabled);
        // Empty section (no keys) → disabled via the field-level default.
        let empty: Wrapper = Figment::new()
            .merge(Toml::string("[tf_consistency]\n"))
            .extract()
            .expect("empty [tf_consistency] must default, not error");
        assert!(!empty.tf_consistency.enabled);
        // Explicit ON (the base.toml shape) round-trips.
        let on: Wrapper = Figment::new()
            .merge(Toml::string("[tf_consistency]\nenabled = true\n"))
            .extract()
            .expect("explicit enabled = true must round-trip");
        assert!(on.tf_consistency.enabled);
    }

    /// The files as shipped name nothing; each switch alone under an off
    /// parent is named, and never once its parent is on.
    #[test]
    fn test_switches_without_effect_names_each_and_ships_empty() {
        use figment::Figment;
        use figment::providers::{Format, Toml};
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config");
        let load = |extra: &str| -> ApplicationConfig {
            Figment::new()
                .merge(Toml::file(dir.join("base.toml")))
                .merge(Toml::file(dir.join("production.toml")))
                .merge(Toml::file(dir.join("local.toml")))
                .merge(Toml::string(extra))
                .extract()
                .expect("loads")
        };
        let named = load("").switches_without_effect();
        assert!(named.is_empty(), "{named:?}");
        let off = "[charges]\nenabled = false\n[market_halt]\nenabled = false\n";
        let named = load(off).switches_without_effect();
        assert!(named.is_empty(), "{named:?}");
        for (toml, set) in [
            (
                "[charges]\nenabled = false\nnet_loss_stop = true\n",
                "charges.net_loss_stop",
            ),
            (
                "[partition_retention]\norder_records_enabled = false\n\
                 restore_order_days = [\"2026-11-03\"]\n",
                "partition_retention.restore_order_days",
            ),
            (
                "[partition_retention]\narchive_enabled = false\n\
                 order_restore_load_enabled = true\n",
                "partition_retention.order_restore_load_enabled",
            ),
            (
                "[market_halt]\nenabled = false\npause_silence_checks = true\n",
                "market_halt.pause_silence_checks",
            ),
            (
                "[trade_diary]\nenabled = false\n",
                "trade_diary.save_bar_values",
            ),
            (
                "[contract_facts]\nsessions_to_expiry = \"0\"\n",
                "contract_facts.sessions_to_expiry",
            ),
            (
                "[order_runtime]\nenabled = false\n[freeze_limits]\nenabled = true\n",
                "freeze_limits.enabled",
            ),
            (
                "[strategy_books]\nenabled = true\n",
                "strategy_books.enabled",
            ),
            ("[strike_rules]\nenabled = true\n", "strike_rules.enabled"),
            (
                "[live_fill.exit_watch]\nenabled = true\n",
                "live_fill.exit_watch.enabled",
            ),
            (
                "[live_fill]\nsession_bells = true\n",
                "live_fill.session_bells",
            ),
            (
                "[live_fill]\ncontract_close_gate = true\n",
                "live_fill.contract_close_gate",
            ),
            (
                "[live_fill]\nrestart_safe = true\n",
                "live_fill.restart_safe",
            ),
            (
                "[live_fill]\nrequire_warm_history = true\n",
                "live_fill.require_warm_history",
            ),
            (
                "[live_fill]\nrefuse_dirty_indicator_state = true\n",
                "live_fill.refuse_dirty_indicator_state",
            ),
        ] {
            let named = load(toml).switches_without_effect();
            let names: Vec<&str> = named.iter().map(|(set, _)| *set).collect();
            assert_eq!(names, [set], "{toml}");
        }
        let mut on = load("[live_fill]\nrestart_safe = true\n");
        on.live_fill.enabled = true;
        on.strategy_books.enabled = true;
        on.charges.net_loss_stop = true;
        on.partition_retention.restore_order_days = vec!["2026-11-03".to_owned()];
        let named = on.switches_without_effect();
        assert!(named.is_empty(), "{named:?}");
    }

    /// The owner's trading buttons are off unless switched on by name.
    #[test]
    fn test_trading_control_config_defaults_off() {
        use figment::Figment;
        use figment::providers::{Format, Toml};
        #[derive(Deserialize)]
        struct Wrapper {
            #[serde(default)]
            trading_control: TradingControlConfig,
        }
        for (toml, want) in [
            ("[other]\nx = 1\n", false),
            ("[trading_control]\n", false),
            ("[trading_control]\nenabled = true\n", true),
        ] {
            let w: Wrapper = Figment::new()
                .merge(Toml::string(toml))
                .extract()
                .expect("parses");
            assert_eq!(w.trading_control.enabled, want, "{toml}");
        }
        assert!(!TradingControlConfig::default().enabled);
    }

    /// LF-6b: `[live_fill]` defaults OFF; an absent and an empty section read
    /// the same; `validate` refuses every out-of-range field and accepts the
    /// defaults.
    #[test]
    fn test_live_fill_config_defaults_off_and_validate_bounds() {
        use figment::Figment;
        use figment::providers::{Format, Toml};

        let d = LiveFillConfig::default();
        assert!(!d.enabled, "live_fill must default OFF");
        assert!(!d.restart_safe, "restart_safe must default OFF");
        assert_eq!(d.tap_capacity, 65_536);
        assert_eq!(d.wait_ms, 1_000);
        assert_eq!(d.open_wait_ms, 1_000);
        assert_eq!(d.max_fill_seconds, 60);
        // Always on: nothing in the file still means 5 s and 10 s.
        assert_eq!(
            (d.option_entry_max_quiet_secs, d.option_entry_steady_secs),
            (5, 10)
        );
        assert!(d.validate().is_ok());

        #[derive(Deserialize)]
        struct Wrapper {
            #[serde(default)]
            live_fill: LiveFillConfig,
        }
        let missing: Wrapper = Figment::new()
            .merge(Toml::string("[other]\nx = 1\n"))
            .extract()
            .expect("missing section defaults");
        let empty: Wrapper = Figment::new()
            .merge(Toml::string("[live_fill]\n"))
            .extract()
            .expect("empty section defaults");
        assert_eq!(missing.live_fill, d);
        assert_eq!(empty.live_fill, d);

        let bad = [
            LiveFillConfig {
                tap_capacity: 1_023,
                ..d
            },
            LiveFillConfig {
                tap_capacity: 1_048_577,
                ..d
            },
            LiveFillConfig { wait_ms: 99, ..d },
            LiveFillConfig {
                wait_ms: 10_001,
                open_wait_ms: 10_001,
                ..d
            },
            LiveFillConfig {
                open_wait_ms: 999,
                ..d
            },
            LiveFillConfig {
                open_wait_ms: 30_001,
                ..d
            },
            LiveFillConfig { band_bps: 0, ..d },
            LiveFillConfig {
                band_bps: 10_000,
                ..d
            },
            LiveFillConfig {
                participation_bps: 0,
                ..d
            },
            LiveFillConfig {
                participation_bps: 10_001,
                ..d
            },
            LiveFillConfig {
                max_fill_seconds: 0,
                ..d
            },
            LiveFillConfig {
                max_fill_seconds: 601,
                ..d
            },
            LiveFillConfig {
                event_channel_capacity: 63,
                ..d
            },
            LiveFillConfig {
                event_channel_capacity: 65_537,
                ..d
            },
            // 0 would switch the option check off.
            LiveFillConfig {
                option_entry_max_quiet_secs: 0,
                ..d
            },
            LiveFillConfig {
                option_entry_max_quiet_secs: 11,
                option_entry_steady_secs: 60,
                ..d
            },
            LiveFillConfig {
                option_entry_steady_secs: 0,
                ..d
            },
            LiveFillConfig {
                option_entry_steady_secs: 9,
                ..d
            },
            LiveFillConfig {
                option_entry_steady_secs: 61,
                ..d
            },
        ];
        for b in bad {
            assert!(b.validate().is_err(), "{b:?} must be refused");
        }
        let edges = [
            LiveFillConfig {
                tap_capacity: 1_024,
                wait_ms: 100,
                open_wait_ms: 100,
                ..d
            },
            LiveFillConfig {
                band_bps: 9_999,
                participation_bps: 10_000,
                max_fill_seconds: 600,
                ..d
            },
            LiveFillConfig {
                event_channel_capacity: 64,
                open_wait_ms: 30_000,
                ..d
            },
            LiveFillConfig {
                option_entry_max_quiet_secs: 1,
                option_entry_steady_secs: 2,
                ..d
            },
            LiveFillConfig {
                option_entry_max_quiet_secs: 10,
                option_entry_steady_secs: 60,
                ..d
            },
        ];
        for e in edges {
            assert!(e.validate().is_ok(), "{e:?} is inside the bounds");
        }
    }

    #[test]
    fn test_live_fill_exit_watch_ships_off_and_validate_refuses_bad_values() {
        let d = LiveFillExitWatchConfig::default();
        assert!(!d.enabled && d.require_stop);
        assert!(d.validate(60).is_ok());
        assert!(d.validate(1).is_ok(), "off: not held to the fill window");
        let on = LiveFillExitWatchConfig { enabled: true, ..d };
        assert!(on.validate(60).is_ok());
        assert!(on.validate(14).is_err(), "longer than the fill window");
        let empty: LiveFillExitWatchConfig = figment::Figment::new()
            .merge(<figment::providers::Toml as figment::providers::Format>::string(""))
            .extract()
            .expect("an empty section defaults");
        assert_eq!(empty, d);
        for bad in [
            LiveFillExitWatchConfig {
                window_secs: 4,
                ..d
            },
            LiveFillExitWatchConfig {
                window_secs: 601,
                ..d
            },
            LiveFillExitWatchConfig {
                square_off_secs_of_day_ist: 33_300,
                ..d
            },
            LiveFillExitWatchConfig {
                square_off_secs_of_day_ist: 55_800,
                ..d
            },
            LiveFillExitWatchConfig {
                last_exit_secs_of_day_ist: 55_801,
                ..d
            },
            LiveFillExitWatchConfig { stuck_secs: 4, ..d },
        ] {
            assert!(bad.validate(600).is_err(), "{bad:?}");
            let chain = LiveFillConfig {
                exit_watch: bad,
                ..LiveFillConfig::default()
            };
            assert!(chain.validate().is_err(), "{bad:?}");
        }
    }

    /// Order runtime (2026-07-14, cluster A): the `[order_runtime]` section
    /// is FAIL-SAFE default OFF — an absent section, an empty section, and
    /// an older TOML all deserialize to disabled with the pinned field
    /// defaults (paper_fill/self_test ON, 300s reconcile, 8192 marks);
    /// explicit values round-trip.
    /// The order-host TLS pre-warm (no-rest rule §12.16) is OFF by default:
    /// the `Default` impl, an `[order_runtime]` section without the key, and
    /// the tracked `config/base.toml` all read false.
    #[test]
    fn test_order_runtime_prewarm_defaults_off() {
        use figment::Figment;
        use figment::providers::{Format, Toml};

        assert!(!OrderRuntimeConfig::default().prewarm_order_connection);
        #[derive(Deserialize)]
        struct Wrapper {
            order_runtime: OrderRuntimeConfig,
        }
        let absent: Wrapper = Figment::new()
            .merge(Toml::string("[order_runtime]\nenabled = true\n"))
            .extract()
            .expect("a section without the key must parse");
        assert!(!absent.order_runtime.prewarm_order_connection);
        let set: Wrapper = Figment::new()
            .merge(Toml::string(
                "[order_runtime]\nprewarm_order_connection = true\n",
            ))
            .extract()
            .expect("an explicit key must parse");
        assert!(set.order_runtime.prewarm_order_connection);
        let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/base.toml");
        let tracked: Wrapper = Figment::new()
            .merge(Toml::file(base))
            .extract()
            .expect("config/base.toml must carry [order_runtime]");
        assert!(
            !tracked.order_runtime.prewarm_order_connection,
            "config/base.toml must keep the order pre-warm OFF (no-rest rule §12.16)"
        );
    }

    #[test]
    fn test_order_runtime_config_defaults_off() {
        use figment::Figment;
        use figment::providers::{Format, Toml};

        let d = OrderRuntimeConfig::default();
        assert!(!d.enabled, "order_runtime must default OFF (fail-safe)");
        assert!(d.paper_fill);
        assert!(d.self_test);
        assert_eq!(d.reconcile_interval_secs, 300);
        assert_eq!(d.mark_channel_capacity, 8_192);

        #[derive(Deserialize)]
        struct Wrapper {
            #[serde(default)]
            order_runtime: OrderRuntimeConfig,
        }
        // Missing section entirely → disabled, never an error.
        let missing: Wrapper = Figment::new()
            .merge(Toml::string("[other]\nx = 1\n"))
            .extract()
            .expect("missing [order_runtime] must default, not error");
        assert!(!missing.order_runtime.enabled);
        // Empty section (no keys) → the SAME defaults as Default (the
        // manual-Default house precedent).
        let empty: Wrapper = Figment::new()
            .merge(Toml::string("[order_runtime]\n"))
            .extract()
            .expect("empty [order_runtime] must default, not error");
        assert!(!empty.order_runtime.enabled);
        assert!(empty.order_runtime.paper_fill);
        assert_eq!(empty.order_runtime.reconcile_interval_secs, 300);
        assert_eq!(empty.order_runtime.mark_channel_capacity, 8_192);
        // Explicit ON (the base.toml shape) round-trips.
        let on: Wrapper = Figment::new()
            .merge(Toml::string(
                "[order_runtime]\nenabled = true\npaper_fill = false\n\
                 self_test = false\nreconcile_interval_secs = 120\n\
                 mark_channel_capacity = 4096\n",
            ))
            .extract()
            .expect("explicit values must round-trip");
        assert!(on.order_runtime.enabled);
        assert!(!on.order_runtime.paper_fill);
        assert!(!on.order_runtime.self_test);
        assert_eq!(on.order_runtime.reconcile_interval_secs, 120);
        assert_eq!(on.order_runtime.mark_channel_capacity, 4_096);
    }

    /// Dhan order-update push (2026-07-16): the `[dhan_order_push]` section
    /// is FAIL-SAFE default OFF — `Default`, a missing section, and an
    /// empty section all deserialize to disabled; explicit `enabled = true`
    /// round-trips.
    #[test]
    fn dhan_order_push_config_defaults_off() {
        use figment::Figment;
        use figment::providers::{Format, Toml};

        let d = DhanOrderPushConfig::default();
        assert!(!d.enabled, "dhan_order_push must default OFF (fail-safe)");

        #[derive(Deserialize)]
        struct Wrapper {
            #[serde(default)]
            dhan_order_push: DhanOrderPushConfig,
        }
        // Missing section entirely → disabled, never an error.
        let missing: Wrapper = Figment::new()
            .merge(Toml::string("[other]\nx = 1\n"))
            .extract()
            .expect("missing [dhan_order_push] must default, not error");
        assert!(!missing.dhan_order_push.enabled);
        // Empty section (no keys) → disabled.
        let empty: Wrapper = Figment::new()
            .merge(Toml::string("[dhan_order_push]\n"))
            .extract()
            .expect("empty [dhan_order_push] must default, not error");
        assert!(!empty.dhan_order_push.enabled);
        // Explicit ON round-trips.
        let on: Wrapper = Figment::new()
            .merge(Toml::string("[dhan_order_push]\nenabled = true\n"))
            .extract()
            .expect("explicit enabled = true must round-trip");
        assert!(on.dhan_order_push.enabled);
    }

    /// Full-fidelity push-event capture (ORDER-EVT-01): the
    /// `[order_update_events]` section defaults OFF (fail-safe) whether the
    /// section is absent, empty, or pre-dates the feature; explicit ON
    /// round-trips.
    #[test]
    fn test_order_update_events_config_defaults_off() {
        use figment::Figment;
        use figment::providers::{Format, Toml};

        let d = OrderUpdateEventsConfig::default();
        assert!(
            !d.enabled,
            "order_update_events must default OFF (fail-safe)"
        );

        #[derive(Deserialize)]
        struct Wrapper {
            #[serde(default)]
            order_update_events: OrderUpdateEventsConfig,
        }
        // Missing section entirely → disabled, never an error.
        let missing: Wrapper = Figment::new()
            .merge(Toml::string("[other]\nx = 1\n"))
            .extract()
            .expect("missing [order_update_events] must default, not error");
        assert!(!missing.order_update_events.enabled);
        // Empty section (no keys) → disabled.
        let empty: Wrapper = Figment::new()
            .merge(Toml::string("[order_update_events]\n"))
            .extract()
            .expect("empty [order_update_events] must default, not error");
        assert!(!empty.order_update_events.enabled);
        // Explicit ON round-trips.
        let on: Wrapper = Figment::new()
            .merge(Toml::string("[order_update_events]\nenabled = true\n"))
            .extract()
            .expect("explicit enabled = true must round-trip");
        assert!(on.order_update_events.enabled);
    }

    #[test]
    fn test_order_leg_pnl_config_default_off() {
        // Absent [order_leg_pnl] section must mean OFF (fail-safe) with the
        // documented channel capacity.
        let cfg = OrderLegPnlConfig::default();
        assert!(!cfg.enabled);
        assert_eq!(cfg.channel_capacity, 2048);

        let parsed: OrderLegPnlConfig = toml::from_str("").expect("empty section parses");
        assert!(!parsed.enabled);
        assert_eq!(parsed.channel_capacity, 2048);
    }

    /// Order runtime validation: the 60s to 3600s reconcile range + the bounded
    /// [256, 65536] mark-channel envelope apply ONLY when enabled (a
    /// disabled section is never rejected — rollback safety).
    #[test]
    fn test_order_runtime_config_validation() {
        let mut config = make_valid_config();
        config.order_runtime.enabled = true;
        config.order_runtime.reconcile_interval_secs = 59;
        assert!(
            config.validate().is_err(),
            "reconcile interval < 60 must be rejected when enabled"
        );
        // The ceiling: one second past it, and the largest TOML integer.
        for too_long in [3_601, i64::MAX.unsigned_abs()] {
            config.order_runtime.reconcile_interval_secs = too_long;
            let refused = config.validate().expect_err("over an hour is refused");
            assert!(refused.to_string().contains("60..=3600"), "{refused}");
        }
        for allowed in [60, 3_600] {
            config.order_runtime.reconcile_interval_secs = allowed;
            assert!(config.validate().is_ok(), "{allowed} seconds is allowed");
        }
        config.order_runtime.reconcile_interval_secs = 60;
        config.order_runtime.mark_channel_capacity = 255;
        assert!(
            config.validate().is_err(),
            "mark channel capacity < 256 must be rejected when enabled"
        );
        config.order_runtime.mark_channel_capacity = 65_537;
        assert!(
            config.validate().is_err(),
            "mark channel capacity > 65536 must be rejected when enabled"
        );
        config.order_runtime.mark_channel_capacity = 8_192;
        assert!(config.validate().is_ok(), "sane enabled config validates");
        // Disabled: even out-of-range values never block boot (rollback).
        config.order_runtime.enabled = false;
        config.order_runtime.reconcile_interval_secs = 1;
        config.order_runtime.mark_channel_capacity = 1;
        assert!(
            config.validate().is_ok(),
            "a DISABLED order_runtime section is never rejected"
        );
    }

    /// `[raw_frame_archive]` keeps the upload-before-prune gate ON unless
    /// the operator writes `false` explicitly (plan item 45e-1).
    #[test]
    fn test_raw_frame_archive_requires_upload_unless_explicitly_off() {
        assert!(RawFrameArchiveConfig::default().require_upload_before_prune);
        let empty: RawFrameArchiveConfig =
            toml::from_str("").expect("empty section must parse via defaults");
        assert!(
            empty.require_upload_before_prune,
            "an absent key must keep the upload gate ON (fail closed)"
        );
        let off: RawFrameArchiveConfig =
            toml::from_str("require_upload_before_prune = false").expect("explicit off parses");
        assert!(!off.require_upload_before_prune);
    }

    /// Quote 68 step 4: packing ships off. A program older than the packed
    /// reader reports packed files as damaged, so the switch may go on only
    /// after the conditions in the rule file's "Switch" row are recorded; the
    /// change that turns it on also changes this test.
    #[test]
    fn test_raw_frame_archive_pack_segments_defaults_off_and_base_keeps_it_off_until_the_day_proof()
    {
        assert!(!RawFrameArchiveConfig::default().pack_segments);
        let empty: RawFrameArchiveConfig = toml::from_str("").expect("defaults");
        assert!(!empty.pack_segments);
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config");
        let base: toml::Table = std::fs::read_to_string(dir.join("base.toml"))
            .expect("base.toml")
            .parse()
            .expect("base.toml parses");
        let section: RawFrameArchiveConfig = base["raw_frame_archive"]
            .clone()
            .try_into()
            .expect("the section parses");
        assert!(!section.pack_segments && section.require_upload_before_prune);
        // No environment file may turn it on past base.toml.
        let mut files = 0;
        for entry in std::fs::read_dir(&dir).expect("config folder").flatten() {
            let path = entry.path();
            if path.extension().is_none_or(|e| e != "toml") {
                continue;
            }
            files += 1;
            let table: toml::Table = std::fs::read_to_string(&path)
                .expect("config file")
                .parse()
                .expect("config file parses");
            let on = table
                .get("raw_frame_archive")
                .and_then(|s| s.get("pack_segments"))
                .and_then(toml::Value::as_bool)
                .unwrap_or(false);
            assert!(!on, "{} turns the packing on", path.display());
        }
        assert!(files > 1, "base.toml and the environment files were read");
    }

    /// 🔷 DHAN exit-order layer (Cluster B, 2026-07-14): the
    /// `[exit_orders]` section is FAIL-SAFE default OFF — via `Default`,
    /// a missing section, and an empty section — with the verify-ladder
    /// defaults (30s deadline, 5 attempts) intact; explicit values
    /// round-trip. LOCK #1 of the 4-lock OFF switch.
    #[test]
    fn test_exit_orders_config_defaults_off_and_round_trips() {
        use figment::Figment;
        use figment::providers::{Format, Toml};

        let d = ExitOrdersConfig::default();
        assert!(
            !d.enabled,
            "exit_orders must default OFF (LOCK #1 — fail-safe)"
        );
        assert_eq!(d.default_freeze_limit_qty, 0, "freeze default is UNSET");
        assert!(d.freeze_limits_reviewed_on.is_empty());
        assert_eq!(d.mpp_verify_deadline_secs, 30);
        assert_eq!(d.mpp_verify_max_attempts, 5);
        assert!((d.default_trailing_jump - 0.0).abs() < f64::EPSILON);

        #[derive(Deserialize)]
        struct Wrapper {
            #[serde(default)]
            exit_orders: ExitOrdersConfig,
        }
        // Missing section entirely → disabled, never an error.
        let missing: Wrapper = Figment::new()
            .merge(Toml::string("[other]\nx = 1\n"))
            .extract()
            .expect("missing [exit_orders] must default, not error");
        assert!(!missing.exit_orders.enabled);
        assert_eq!(missing.exit_orders.mpp_verify_deadline_secs, 30);
        assert_eq!(missing.exit_orders.mpp_verify_max_attempts, 5);
        // Empty section (no keys) → field-level defaults (the base.toml
        // enabled = false shape must also parse).
        let empty: Wrapper = Figment::new()
            .merge(Toml::string("[exit_orders]\nenabled = false\n"))
            .extract()
            .expect("the base.toml [exit_orders] shape must parse");
        assert!(!empty.exit_orders.enabled);
        assert_eq!(empty.exit_orders.mpp_verify_deadline_secs, 30);
        // Explicit values (the future dry-run-enable shape) round-trip.
        let on: Wrapper = Figment::new()
            .merge(Toml::string(
                "[exit_orders]\nenabled = true\ndefault_freeze_limit_qty = 1800\n\
                 freeze_limits_reviewed_on = \"2026-07-14\"\nmpp_verify_deadline_secs = 45\n\
                 mpp_verify_max_attempts = 6\ndefault_trailing_jump = 0.5\n",
            ))
            .extract()
            .expect("explicit values must round-trip");
        assert!(on.exit_orders.enabled);
        assert_eq!(on.exit_orders.default_freeze_limit_qty, 1800);
        assert_eq!(on.exit_orders.freeze_limits_reviewed_on, "2026-07-14");
        assert_eq!(on.exit_orders.mpp_verify_deadline_secs, 45);
        assert_eq!(on.exit_orders.mpp_verify_max_attempts, 6);
        assert!((on.exit_orders.default_trailing_jump - 0.5).abs() < f64::EPSILON);
        // Deterministic (refuter round 2, 2026-07-14): injected today —
        // this assertion must never depend on the host wall clock.
        let today = chrono::NaiveDate::from_ymd_opt(2026, 7, 14).unwrap_or_default();
        assert!(on.exit_orders.validate_with_today(today).is_ok());
    }

    /// `ExitOrdersConfig::validate` — every bound, boundary-tested
    /// (design §3.6): deadline 1..=300, attempts 1..=8, finite
    /// non-negative trailing jump always; freeze >= 1 + parseable
    /// review date only when enabled.
    #[test]
    fn test_exit_orders_config_validate_with_today_bounds_and_dates() {
        // Disabled defaults are always valid (the shipped state).
        assert!(ExitOrdersConfig::default().validate().is_ok());

        // Deadline bounds — 0 and 301 reject, 1 and 300 pass.
        for (deadline, ok) in [(0_u64, false), (301, false), (1, true), (300, true)] {
            let cfg = ExitOrdersConfig {
                mpp_verify_deadline_secs: deadline,
                ..Default::default()
            };
            assert_eq!(
                cfg.validate().is_ok(),
                ok,
                "deadline {deadline} boundary verdict must be {ok}"
            );
        }

        // Attempt bounds — 0 and 9 reject, 1 and 8 pass.
        for (attempts, ok) in [(0_u32, false), (9, false), (1, true), (8, true)] {
            let cfg = ExitOrdersConfig {
                mpp_verify_max_attempts: attempts,
                ..Default::default()
            };
            assert_eq!(
                cfg.validate().is_ok(),
                ok,
                "attempts {attempts} boundary verdict must be {ok}"
            );
        }

        // Trailing jump — NaN / infinity / negative reject; 0.0 passes.
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -0.05] {
            let cfg = ExitOrdersConfig {
                default_trailing_jump: bad,
                ..Default::default()
            };
            assert!(
                cfg.validate().is_err(),
                "trailing jump {bad} must reject (finite >= 0.0 required)"
            );
        }
        let cfg = ExitOrdersConfig {
            default_trailing_jump: 0.0,
            ..Default::default()
        };
        assert!(cfg.validate().is_ok());

        // Enabled-only gates: freeze must be >= 1 and the review date must
        // parse — the DISABLED default (freeze 0, empty date) stays valid.
        // Deterministic (refuter round 2, 2026-07-14): every enabled-arm
        // assertion injects a fixed today so the hardcoded review dates
        // can never flip against the host wall clock.
        let today = chrono::NaiveDate::from_ymd_opt(2026, 7, 14).unwrap_or_default();
        let mut cfg = ExitOrdersConfig {
            enabled: true,
            ..Default::default()
        };
        assert!(
            cfg.validate_with_today(today).is_err(),
            "enabled with freeze 0 (unset) must reject"
        );
        cfg.default_freeze_limit_qty = 1800;
        assert!(
            cfg.validate_with_today(today).is_err(),
            "enabled with empty review date must reject"
        );
        cfg.freeze_limits_reviewed_on = "14-07-2026".to_string();
        assert!(
            cfg.validate_with_today(today).is_err(),
            "enabled with non-%Y-%m-%d review date must reject"
        );
        cfg.freeze_limits_reviewed_on = "2026-07-14".to_string();
        assert!(
            cfg.validate_with_today(today).is_ok(),
            "enabled with sane values must pass"
        );
        cfg.default_freeze_limit_qty = -5;
        assert!(
            cfg.validate_with_today(today).is_err(),
            "negative freeze must reject"
        );
    }

    /// L2 (2026-07-14 hostile review): a FUTURE `freeze_limits_reviewed_on`
    /// rejects when enabled — a typo'd/backdated future review date would
    /// silence the >90-day staleness WARN forever. Past dates (even stale
    /// ones) stay valid — staleness is the WARN's job, not validate()'s.
    #[test]
    fn test_exit_orders_config_validate_rejects_future_review_date() {
        // Deterministic (refuter round 2, 2026-07-14): injected today —
        // the boundary assertions can never flip against the wall clock.
        let today = chrono::NaiveDate::from_ymd_opt(2026, 7, 14).unwrap_or_default();
        let mut cfg = ExitOrdersConfig {
            enabled: true,
            default_freeze_limit_qty: 1800,
            freeze_limits_reviewed_on: "2026-07-15".to_string(),
            ..Default::default()
        };
        let err = cfg.validate_with_today(today).unwrap_err();
        assert!(
            err.to_string().contains("future"),
            "error must name the future date, got: {err}"
        );
        // Same-day review is valid (today-or-past rule, strict >).
        cfg.freeze_limits_reviewed_on = "2026-07-14".to_string();
        assert!(cfg.validate_with_today(today).is_ok());
        // A stale-but-past date validates (the staleness WARN handles it).
        cfg.freeze_limits_reviewed_on = "2020-01-01".to_string();
        assert!(cfg.validate_with_today(today).is_ok());
        // Disabled configs never evaluate the date at all — proven through
        // the PRODUCTION wall-clock entry point (also the pub-fn wiring
        // call-site pin for `validate()` delegating to the injected core).
        cfg.enabled = false;
        cfg.freeze_limits_reviewed_on = "2999-01-01".to_string();
        assert!(cfg.validate().is_ok());
    }

    /// `freeze_review_is_stale` — pure >90-day boundary + fail-safe on
    /// empty/garbage input (stale ⇒ the boot WARN fires, never a silent
    /// pass on an unparsable date).
    #[test]
    fn test_freeze_review_is_stale_boundary_and_fail_safe() {
        let today = chrono::NaiveDate::from_ymd_opt(2026, 7, 14).unwrap_or_default();
        // Exactly 90 days old = NOT stale (strict > per the design).
        assert!(!freeze_review_is_stale("2026-04-15", today));
        // 91 days old = stale.
        assert!(freeze_review_is_stale("2026-04-14", today));
        // Same-day and future reviews are fresh.
        assert!(!freeze_review_is_stale("2026-07-14", today));
        // Empty / garbage / wrong format ⇒ STALE (fail-safe).
        assert!(freeze_review_is_stale("", today));
        assert!(freeze_review_is_stale("not-a-date", today));
        assert!(freeze_review_is_stale("14-07-2026", today));
    }

    /// `ApplicationConfig::validate` rejects a bad `[exit_orders]`
    /// section (the boot-time hook is actually wired).
    #[test]
    fn test_application_config_validate_rejects_bad_exit_orders() {
        let mut config = make_valid_config();
        config.exit_orders.mpp_verify_max_attempts = 0;
        let err = config.validate().unwrap_err();
        assert!(
            err.to_string().contains("mpp_verify_max_attempts"),
            "error must name the violated exit_orders bound, got: {err}"
        );
        // And the valid default passes end-to-end.
        let config = make_valid_config();
        assert!(config.validate().is_ok());
    }

    /// A missing `[feeds]` section must fall back to the safe default
    /// (Dhan ON, Groww OFF) via `#[serde(default)]` — never error.
    #[test]
    fn test_feeds_config_missing_section_uses_default() {
        use figment::Figment;
        use figment::providers::{Format, Toml};

        #[derive(Deserialize)]
        struct Wrapper {
            #[serde(default)]
            feeds: FeedsConfig,
        }
        let wrapper: Wrapper = Figment::new()
            .merge(Toml::string("[other]\nx = 1\n"))
            .extract()
            .expect("missing [feeds] must use defaults, not error");
        // Every feed OFF since 2026-08-11 — a config with no `[feeds]` block
        // must not bring a live market-data lane up by omission.
        assert!(
            !wrapper.feeds.dhan_enabled,
            "a missing [feeds] section must leave Dhan OFF"
        );
        // TrueData (feed #4) ships DEFAULT-OFF; an absent key/section keeps
        // the day-0 disabled shape (serde default) — port 8086 sandbox default.
        assert!(!wrapper.feeds.truedata_enabled);
        assert_eq!(wrapper.feeds.truedata.port, 8086);
        assert_eq!(wrapper.feeds.truedata.mode, "tick");
    }

    /// `any_enabled` is the boot no-feed guard signal: false ONLY when
    /// every feed is disabled.
    #[test]
    fn test_feeds_any_enabled_false_only_when_all_off() {
        for (dhan, truedata) in [(false, false), (true, false), (false, true), (true, true)] {
            let cfg = FeedsConfig {
                dhan_enabled: dhan,
                truedata_enabled: truedata,
                ..Default::default()
            };
            assert_eq!(
                cfg.any_enabled(),
                dhan || truedata,
                "any_enabled must be false ONLY when every feed is off \
                 (dhan={dhan}, truedata={truedata})"
            );
        }
    }

    #[test]
    fn test_default_list_contains_canonical_nine_timeframes_without_seconds() {
        let list = TimeframesConfig::default_list();
        assert_eq!(
            list,
            vec!["1m", "5m", "15m", "30m", "1h", "2h", "3h", "4h", "1d"]
        );
        assert!(list.iter().all(|tf| !tf.ends_with('s')));
    }

    /// `[fno_ban]`: an absent section leaves everything off, and any one of
    /// the three switches starts the job (blocking can never run with nothing
    /// loading the list).
    #[test]
    fn test_fno_ban_config_defaults_off_and_job_needed() {
        let d: FnoBanConfig = serde_json::from_str("{}").expect("defaults");
        assert_eq!(d, FnoBanConfig::default());
        assert!(!d.enabled && !d.fetch && !d.block_new_entries && !d.job_needed());
        assert!(d.base_url.starts_with("https://") && d.aliases.is_empty());
        for on in [
            r#"{"enabled":true}"#,
            r#"{"fetch":true}"#,
            r#"{"block_new_entries":true}"#,
        ] {
            let c: FnoBanConfig = serde_json::from_str(on).expect("one switch");
            assert!(c.job_needed(), "{on}");
        }
    }

    /// The tracked config downloads and shows the list, from NSE's own https
    /// folder, and stops no paper order.
    #[test]
    fn test_base_toml_fno_ban_downloads_and_never_blocks() {
        use figment::Figment;
        use figment::providers::{Format, Toml};
        #[derive(Deserialize)]
        struct Wrapper {
            fno_ban: FnoBanConfig,
        }
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/base.toml");
        let w: Wrapper = Figment::new()
            .merge(Toml::file(path))
            .extract()
            .expect("base.toml has [fno_ban]");
        assert!(w.fno_ban.enabled);
        assert!(!w.fno_ban.block_new_entries, "blocking ships off");
        assert!(w.fno_ban.fetch, "no-REST rule section 12.17");
        assert_eq!(
            w.fno_ban.base_url,
            crate::fno_ban_list::FNO_BAN_LIST_BASE_URL
        );
    }

    #[test]
    fn test_is_http_active_true_for_sandbox_and_live_only() {
        assert!(!TradingMode::Paper.is_http_active());
        assert!(TradingMode::Sandbox.is_http_active());
        assert!(TradingMode::Live.is_http_active());
    }

    #[test]
    fn test_is_live_matches_only_live_variant() {
        assert!(!TradingMode::Paper.is_live());
        assert!(!TradingMode::Sandbox.is_live());
        assert!(TradingMode::Live.is_live());
    }

    #[test]
    fn test_is_sandbox_matches_only_sandbox_variant() {
        assert!(!TradingMode::Paper.is_sandbox());
        assert!(TradingMode::Sandbox.is_sandbox());
        assert!(!TradingMode::Live.is_sandbox());
    }

    #[test]
    fn test_wave42_m5_validates_fno_ban_url_and_raw_only_and_restore_dates() {
        use figment::Figment;
        use figment::providers::{Format, Toml};

        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config");
        for overlay in [None, Some("local.toml"), Some("production.toml")] {
            let mut fig = Figment::new().merge(Toml::file(dir.join("base.toml")));
            if let Some(file) = overlay {
                fig = fig.merge(Toml::file(dir.join(file)));
            }
            let cfg: ApplicationConfig = fig.extract().expect("shipped config loads");
            cfg.validate()
                .unwrap_or_else(|e| panic!("shipped config ({overlay:?}) must validate: {e}"));
        }

        let base: ApplicationConfig = Figment::new()
            .merge(Toml::file(dir.join("base.toml")))
            .extract()
            .expect("base.toml loads");

        // fno_ban.base_url must be https:// when fetch = true, ignored when fetch = false.
        let mut bad_url = base.clone();
        bad_url.fno_ban.fetch = true;
        bad_url.fno_ban.base_url = "http://nsearchives.nseindia.com/content/fo/".to_owned();
        assert!(
            bad_url.validate().is_err(),
            "http:// must fail when fetch=true"
        );

        let mut empty_url = base.clone();
        empty_url.fno_ban.fetch = true;
        empty_url.fno_ban.base_url = String::new();
        assert!(
            empty_url.validate().is_err(),
            "empty URL must fail when fetch=true"
        );

        let mut fetch_off = base.clone();
        fetch_off.fno_ban.fetch = false;
        fetch_off.fno_ban.base_url = "http://not-https.example".to_owned();
        assert!(
            fetch_off.validate().is_ok(),
            "fetch=false skips base_url validation"
        );

        // raw_only_tables date validation.
        for bad in ["2026-13-01", "2026-2-5", "soon", "2026/11/03", "   "] {
            let mut c1 = base.clone();
            c1.raw_only_tables.market_depth_book_from = bad.to_owned();
            assert!(c1.validate().is_err(), "bad market_depth_book_from={bad:?}");

            let mut c2 = base.clone();
            c2.raw_only_tables.tick_quotes_from = bad.to_owned();
            assert!(c2.validate().is_err(), "bad tick_quotes_from={bad:?}");

            let mut c3 = base.clone();
            c3.partition_retention.restore_order_days = vec![bad.to_owned()];
            assert!(c3.validate().is_err(), "bad restore_order_days={bad:?}");
        }

        let mut valid_dates = base;
        valid_dates.raw_only_tables.market_depth_book_from = "2026-11-03".to_owned();
        valid_dates.raw_only_tables.tick_quotes_from = "2026-11-04".to_owned();
        valid_dates.partition_retention.restore_order_days =
            vec!["2026-11-03".to_owned(), "2026-11-05".to_owned()];
        assert!(
            valid_dates.validate().is_ok(),
            "valid YYYY-MM-DD dates pass"
        );
    }

    #[test]
    fn test_wave50_expired_live_gates_configured_cutoff_exact_today_boundary() {
        let today = chrono::NaiveDate::from_ymd_opt(2026, 5, 15).expect("valid date");
        let configured = "2026-05-15";
        assert_ne!(configured, default_sandbox_only_until().as_str());
        assert_ne!(configured, SANDBOX_ONLY_UNTIL_DISABLE_SENTINEL);

        // Exact equality `cutoff == today_ist` is not expired (`<`, not `<=`).
        let on_day = expired_live_gates(today, configured);
        assert!(
            !on_day.contains(&"sandbox_only_until_configured"),
            "cutoff == today_ist must not expire: {on_day:?}"
        );

        // One day past the cutoff (`cutoff < today_ist`) must expire.
        let next_day = chrono::NaiveDate::from_ymd_opt(2026, 5, 16).expect("valid date");
        let after = expired_live_gates(next_day, configured);
        assert!(
            after.contains(&"sandbox_only_until_configured"),
            "cutoff < today_ist must expire: {after:?}"
        );
    }

    #[test]
    fn test_universe_selection_policy_is_default() {
        let base = UniverseSelectionPolicy::default();
        assert!(base.is_default());
        assert!(base.subscribe_nse_equities);
        assert!(base.subscribe_other_index_futures);
        assert!(base.subscribe_stock_futures);
        assert!(base.subscribe_stock_options);
        assert!(base.subscribe_sensex_options);
        assert!(base.subscribe_mcx);
        assert!(!base.index_options_all_expiries);

        // Flipping any single field away from default must make is_default() return false.
        assert!(
            !UniverseSelectionPolicy {
                subscribe_nse_equities: false,
                ..base
            }
            .is_default()
        );
        assert!(
            !UniverseSelectionPolicy {
                subscribe_other_index_futures: false,
                ..base
            }
            .is_default()
        );
        assert!(
            !UniverseSelectionPolicy {
                subscribe_stock_futures: false,
                ..base
            }
            .is_default()
        );
        assert!(
            !UniverseSelectionPolicy {
                subscribe_stock_options: false,
                ..base
            }
            .is_default()
        );
        assert!(
            !UniverseSelectionPolicy {
                subscribe_sensex_options: false,
                ..base
            }
            .is_default()
        );
        assert!(
            !UniverseSelectionPolicy {
                subscribe_mcx: false,
                ..base
            }
            .is_default()
        );
        assert!(
            !UniverseSelectionPolicy {
                index_options_all_expiries: true,
                ..base
            }
            .is_default()
        );
    }

    #[test]
    fn test_dhan_universe_config_quote73_defaults_and_serde() {
        let def = DhanUniverseConfig::default();
        assert!(def.subscribe_nse_equities);
        assert!(def.subscribe_other_index_futures);
        assert!(def.subscribe_stock_futures);
        assert!(def.subscribe_stock_options);
        assert!(def.subscribe_sensex_options);
        assert!(def.subscribe_mcx);
        assert!(!def.index_options_all_expiries);

        // Empty TOML table preserves legacy Wave 52 defaults.
        let empty: DhanUniverseConfig = toml::from_str("").expect("empty dhan_universe parses");
        assert!(empty.subscribe_nse_equities);
        assert!(empty.subscribe_other_index_futures);
        assert!(empty.subscribe_stock_futures);
        assert!(empty.subscribe_stock_options);
        assert!(empty.subscribe_sensex_options);
        assert!(empty.subscribe_mcx);
        assert!(!empty.index_options_all_expiries);

        // Explicit Quote 73 pause/expiry overrides deserialize cleanly.
        let paused: DhanUniverseConfig = toml::from_str(
            r#"
            subscribe_nse_equities = false
            subscribe_other_index_futures = false
            subscribe_stock_futures = false
            subscribe_stock_options = false
            subscribe_sensex_options = false
            subscribe_mcx = false
            index_options_all_expiries = true
            "#,
        )
        .expect("quote73 dhan_universe parses");
        assert!(!paused.subscribe_nse_equities);
        assert!(!paused.subscribe_other_index_futures);
        assert!(!paused.subscribe_stock_futures);
        assert!(!paused.subscribe_stock_options);
        assert!(!paused.subscribe_sensex_options);
        assert!(!paused.subscribe_mcx);
        assert!(paused.index_options_all_expiries);
    }
}
