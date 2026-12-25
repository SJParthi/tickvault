//! The strategies' trade diary (2026-12-24).
//!
//! It writes down what the paper chain already did, and nothing else: one row
//! when a paper trade opens and one when it is over, one row per strategy a
//! day, one row on a day no strategy ran, and what a strategy saw on each
//! finished candle. It never places, changes, delays or refuses an order.
//!
//! ```text
//! chain  decision ──┐
//! order  fill     ──┼─► queue ─► this task ─► strategy_trades
//! task   1 s price ─┘              └► data/state/trade-diary.json
//! chain  finished candle ─► ring ─► bars task ─► strategy_bar_values
//! ```
//!
//! # Cost and failure
//!
//! Nothing here runs per tick. The four hooks are one atomic load when the
//! diary is off or not started, and otherwise one `try_send` that never waits.
//! A full queue drops the message, counts it, logs a coded line, and marks the
//! trades open at that moment and the day `records_lost`: a row is never
//! quietly wrong.
//!
//! # The day
//!
//! The paper book is emptied at the daily reset (16:00 IST, or 30 minutes
//! after a Muhurat session). One minute later the day is closed: a trade still
//! open then is written as `lost`, because the paper position it stood for is
//! gone and no exit price exists. An app that restarts the same day picks its
//! open trades up again; days the app never ran are written at the next start.
//!
//! A day counts as run only once the app is up on that date from 09:00 IST.
//! After the evening roll the diary already stands on the next day, but that
//! day belongs to whoever is up when it comes: if nobody is, its row says
//! `app_not_started`, and a weekend gets no row.

pub mod bars;
pub mod journal;
pub mod store;

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::Duration;

use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::{error, info, warn};

use tickvault_common::config::{ApplicationConfig, QuestDbConfig};
use tickvault_common::constants::{IST_UTC_OFFSET_SECONDS, TICK_PERSIST_START_SECS_OF_DAY_IST};
use tickvault_common::error_code::ErrorCode;
use tickvault_common::trading_calendar::TradingCalendar;
use tickvault_common::types::ExchangeSegment;
use tickvault_storage::ilp_overflow::{count_given_up_rows, register_given_up_rows};
use tickvault_storage::live_order_events_persistence::{LiveOrderEvent, LiveOrderSide};
use tickvault_storage::off_worker::off_worker;
use tickvault_storage::strategy_diary_persistence::{
    STRATEGY_BAR_VALUES_TABLE, STRATEGY_TRADES_TABLE, StrategyDiaryWriter,
    ensure_strategy_trades_table,
};
use tickvault_trading::brutex_host::engine::{BarInput, IntentSink, OrderIntent, StrategyEngine};
use tickvault_trading::brutex_host::recipe::Recipe;
use tickvault_trading::brutex_host::worst_fill::rupees_to_paise;

use crate::live_fill::BootOutcome;
use crate::live_fill::chain::ChainSetup;
use crate::live_order_events_boot::ensure_retry_secs;
use bars::{BarLabels, BarTap};
use journal::{EndOfDay, Journal, PaperFill, StrategyId};
use store::{DIARY_FILE_PATH, LoadedFile, load_diary_file, save_diary_file, send_rows};

/// How often the diary looks at its clock.
const DIARY_TICK_SECS: u64 = 1;

/// Bounded shutdown drain+flush budget for the trade diary and its bar writer.
pub const TRADE_DIARY_SHUTDOWN_BUDGET_SECS: u64 = 2;
/// [`TRADE_DIARY_SHUTDOWN_BUDGET_SECS`] as a [`Duration`].
pub const TRADE_DIARY_SHUTDOWN_BUDGET: Duration =
    Duration::from_secs(TRADE_DIARY_SHUTDOWN_BUDGET_SECS);

/// Messages waiting for the diary task.
const QUEUE_CAPACITY: usize = 8_192;
/// Messages taken in one go.
const MESSAGES_PER_TURN: usize = 512;
/// The day is closed this long after the paper book was emptied.
const DAY_END_GRACE_SECS: i64 = 60;
/// A price alone is saved to the file at most this often.
const PRICE_SAVE_EVERY_SECS: u64 = 30;
/// One table-setup attempt.
pub(crate) const ENSURE_ATTEMPT_TIMEOUT_SECS: u64 = 15;
/// Days without the app that are written one by one; past it the gap is
/// skipped, with one coded line.
const MISSED_DAYS_MAX: i64 = 31;

const SECS_PER_DAY: i64 = 86_400;
const NANOS_PER_SEC: i64 = 1_000_000_000;

/// One message to the diary task.
#[derive(Debug)]
enum Note {
    Decision {
        strategy: StrategyId,
        signal_id: i64,
        intent_id: u64,
    },
    Fill(Box<PaperFill>),
    Mark {
        security_id: i64,
        segment_code: u8,
        price_paise: i64,
    },
}

#[derive(Debug)]
struct Message {
    /// Messages dropped before this one was sent.
    dropped_before: u64,
    note: Note,
}

/// The hooks' half.
#[derive(Debug)]
struct Diary {
    tx: mpsc::Sender<Message>,
    dropped: AtomicU64,
    bars: Option<BarTap>,
}

/// Set once by [`boot`]; every hook does nothing until then (the replay tool
/// and the tests never set it).
static DIARY: OnceLock<Diary> = OnceLock::new();

/// Shutdown signal and task handles for the running diary and bar writer.
struct ShutdownHandle {
    stop_tx: watch::Sender<bool>,
    diary_task: Option<JoinHandle<()>>,
    bar_task: Option<JoinHandle<()>>,
}

static SHUTDOWN: Mutex<Option<ShutdownHandle>> = Mutex::new(None);

/// Pre-registers `tv_daily_rows_given_up_total` at 0 for both trade diary
/// tables so Prometheus scrapes see both series from boot.
// TEST-EXEMPT: Wave 42 internal helper exercised by test_wave42_trade_diary_shutdown_drain_and_metrics_preregistration
pub(crate) fn register_given_up_rows_metrics() {
    register_given_up_rows(STRATEGY_TRADES_TABLE);
    register_given_up_rows(STRATEGY_BAR_VALUES_TABLE);
}

impl Diary {
    /// Never waits; O(1).
    fn send(&self, note: Note) {
        let message = Message {
            dropped_before: self.dropped.load(Ordering::Acquire),
            note,
        };
        if self.tx.try_send(message).is_err() {
            let n = self
                .dropped
                .fetch_add(1, Ordering::AcqRel)
                .saturating_add(1);
            count_given_up_rows(STRATEGY_TRADES_TABLE, 1);
            if n.is_power_of_two() {
                error!(
                    code = ErrorCode::Audit06OrderWriteFailed.code_str(),
                    source = "trade_diary_message_dropped",
                    dropped_so_far = n,
                    "AUDIT-06: the trade diary's queue is full; its rows for the trades open now \
                     say records_lost (orders and live_order_events are not affected)"
                );
            }
        }
    }
}

fn strategy_of(event: &LiveOrderEvent) -> StrategyId {
    StrategyId {
        name: event.recipe.clone(),
        version: event.recipe_version,
    }
}

fn recipe_version(recipe: &Recipe) -> i32 {
    i32::try_from(recipe.version).unwrap_or(i32::MAX)
}

/// The strategy asked for a trade (whether or not it was then refused). Called
/// once per decision, on the chain's thread.
pub fn note_decision(event: &LiveOrderEvent, intent: &OrderIntent) {
    if let Some(diary) = DIARY.get() {
        diary.send(Note::Decision {
            strategy: strategy_of(event),
            signal_id: event.signal_id,
            intent_id: intent.intent_id,
        });
    }
}

/// A paper fill was booked. `event` is its finished Fill row, so its charges,
/// when known, are already in it. Called once per fill, on the order task.
/// `book_shares` is what the paper book holds of the contract after it.
pub fn note_fill(event: &LiveOrderEvent, exit: bool, book_shares: i64) {
    if let Some(diary) = DIARY.get() {
        let mut fill = fill_of(event, exit);
        fill.book_shares_after = Some(book_shares);
        diary.send(Note::Fill(Box::new(fill)));
    }
}

/// The fill in `event`. An amount the row does not have becomes 0, which the
/// journal refuses rather than guesses.
// FINANCIAL-TEST-EXEMPT: copies integer paise; no arithmetic
fn fill_of(event: &LiveOrderEvent, exit: bool) -> PaperFill {
    PaperFill {
        strategy: strategy_of(event),
        ts_ist_nanos: event.ts_ist_nanos,
        signal_id: event.signal_id,
        buy: event.side == LiveOrderSide::Buy,
        exit,
        qty: event.fill_qty.unwrap_or(0),
        price_paise: event.fill_price_paise.unwrap_or(0),
        charges_paise: event.charges_paise,
        ltp_paise: event.ltp_paise,
        security_id: event.security_id,
        segment_code: event.segment.binary_code(),
        symbol: event.symbol.clone(),
        order_id: event.order_id.clone().unwrap_or_default(),
        reason: event.reason.clone().unwrap_or_default(),
        book_shares_after: None,
    }
}

/// The 1 s closing price of a contract the paper book holds. Called at most
/// once a second per held contract, on the order task.
pub fn note_mark(security_id: u64, segment: ExchangeSegment, price: f64) {
    if let Some(diary) = DIARY.get()
        && let (Ok(security_id), Ok(price_paise)) =
            (i64::try_from(security_id), rupees_to_paise(price))
    {
        diary.send(Note::Mark {
            security_id,
            segment_code: segment.binary_code(),
            price_paise,
        });
    }
}

/// The strategy was shown a finished candle that ends at `end_ist_secs`, and
/// `sink` holds what it asked for. Called once per strategy candle, on the
/// chain's thread: no allocation after the first candle, no lock.
pub fn note_bar<E: StrategyEngine + ?Sized>(
    engine: &E,
    input: &BarInput,
    end_ist_secs: i64,
    sink: &IntentSink,
) {
    if let Some(tap) = DIARY.get().and_then(|d| d.bars.as_ref()) {
        tap.push(engine, input, end_ist_secs, sink);
    }
}

/// The IST day number of an IST-as-Z instant.
pub(crate) const fn ist_day_of_nanos(ist_nanos: i64) -> i64 {
    ist_nanos.div_euclid(SECS_PER_DAY * NANOS_PER_SEC)
}

/// The IST day number whose diary is open at `now_utc_secs`: today until a
/// minute after the paper book is emptied, then the next day. Pure, O(1).
#[must_use]
pub fn open_diary_day(calendar: &TradingCalendar, now_utc_secs: i64) -> i64 {
    crate::order_runtime::reset_epoch_at(calendar, now_utc_secs.saturating_sub(DAY_END_GRACE_SECS))
        .saturating_add(1)
}

/// Whether the exchange held a session on IST day number `day`. Pure, O(1).
fn is_session_day(calendar: &TradingCalendar, day: i64) -> bool {
    chrono::DateTime::from_timestamp(day.saturating_mul(SECS_PER_DAY), 0)
        .is_some_and(|d| calendar.is_session_day(d.date_naive()))
}

/// The moment of day number `day` this run counts from: `None` until its date
/// has come and it is 09:00 IST. Pure, O(1).
fn up_since(day: i64, now_utc_secs: i64) -> Option<i64> {
    let ist = now_utc_secs.saturating_add(i64::from(IST_UTC_OFFSET_SECONDS));
    let secs = ist.rem_euclid(SECS_PER_DAY);
    (ist.div_euclid(SECS_PER_DAY) == day && secs >= i64::from(TICK_PERSIST_START_SECS_OF_DAY_IST))
        .then_some(secs)
}

/// Why no strategy runs, `None` while the chain does. `setup_is_todays` is
/// false once the loaded strategy setup is for another day than the diary's:
/// the chain then decides nothing until the app restarts. Pure.
fn idle_reason(outcome: Option<BootOutcome>, setup_is_todays: bool) -> Option<&'static str> {
    match outcome {
        Some(BootOutcome::Running) if setup_is_todays => None,
        Some(BootOutcome::Running) => Some("strategy_setup_is_for_another_day"),
        Some(BootOutcome::Off) => Some("paper_chain_off"),
        Some(BootOutcome::RefusedNoOrderRuntime) => Some("order_runtime_off"),
        Some(BootOutcome::IdleNoEngine) => Some("no_approved_strategy"),
        None => Some("paper_chain_not_started"),
    }
}

/// Closes every day before `due`, one by one, so a session day the app missed
/// has its own row. `late` when this is a start. Returns whether any was
/// closed. O(days) up to [`MISSED_DAYS_MAX`], cold.
fn close_days(
    journal: &mut Journal,
    calendar: &TradingCalendar,
    due: i64,
    late: bool,
    now_ist_nanos: i64,
) -> bool {
    let mut closed = false;
    while journal.day() < due {
        let day = journal.day();
        let gap = due.saturating_sub(day);
        let next_day = if gap > MISSED_DAYS_MAX {
            error!(
                code = ErrorCode::Audit06OrderWriteFailed.code_str(),
                source = "trade_diary_gap_skipped",
                days = gap,
                "AUDIT-06: the app was away too long for the diary to write every missed day; \
                 the days between have no row"
            );
            due
        } else {
            day.saturating_add(1)
        };
        journal.end_day(&EndOfDay {
            session_day: is_session_day(calendar, day),
            late,
            now_ist_nanos,
            next_day,
        });
        closed = true;
    }
    closed
}

/// The diary's own task state.
struct DiaryTask {
    journal: Journal,
    calendar: TradingCalendar,
    strategies: Vec<StrategyId>,
    /// The IST day number the strategies were set up for.
    setup_day: Option<i64>,
    /// The day this run was last counted as up for.
    counted_day: Option<i64>,
    questdb: QuestDbConfig,
    path: PathBuf,
    writer: StrategyDiaryWriter,
    dropped_seen: u64,
    table_ready: bool,
    failures: u32,
    not_before: Instant,
    /// Something changed that must reach the file now.
    save_now: bool,
    /// Only prices changed since the last save.
    save_later: bool,
    last_save: Instant,
    save_failed: bool,
}

impl DiaryTask {
    fn dropped(&mut self, count: u64) {
        if count > self.dropped_seen {
            self.dropped_seen = count;
            self.journal.on_records_lost();
            self.save_now = true;
        }
    }

    fn take(&mut self, m: Message) {
        self.dropped(m.dropped_before);
        match m.note {
            Note::Decision {
                strategy,
                signal_id,
                intent_id,
            } => {
                self.journal.on_decision(strategy, signal_id, intent_id);
                self.save_now = true;
            }
            Note::Fill(fill) => {
                self.journal.on_fill(&fill);
                self.save_now = true;
            }
            Note::Mark {
                security_id,
                segment_code,
                price_paise,
            } => {
                self.save_later |= self.journal.on_mark(security_id, segment_code, price_paise);
            }
        }
    }

    /// Reads the file and closes the days since.
    fn start(&mut self, loaded: LoadedFile) {
        let due = open_diary_day(&self.calendar, chrono::Utc::now().timestamp());
        self.journal = match loaded {
            LoadedFile::Found(file) => Journal::from_file(*file),
            LoadedFile::Missing => Journal::new(due),
            LoadedFile::Damaged(why) => {
                error!(
                    code = ErrorCode::Audit06OrderWriteFailed.code_str(),
                    source = "trade_diary_file_damaged",
                    reason = %why,
                    "AUDIT-06: the trade diary's file could not be read; trades open before this \
                     start are not on record and today's row says records_lost"
                );
                let mut journal = Journal::new(due);
                journal.on_records_lost();
                journal
            }
        };
        if self.journal.day() > due {
            error!(
                code = ErrorCode::Audit06OrderWriteFailed.code_str(),
                source = "trade_diary_file_ahead",
                file_day = self.journal.day(),
                today = due,
                "AUDIT-06: the trade diary's file is for a later day than today (a clock ran \
                 ahead); it goes on with today, whose rows say records_lost"
            );
            self.journal.move_back_to(due);
        }
        let _closed = close_days(
            &mut self.journal,
            &self.calendar,
            due,
            true,
            crate::live_fill::wall_ist_ns(),
        );
        self.journal.on_app_start();
        self.save_now = true;
    }

    /// Counts this run for the diary's day once that day has begun, and lists
    /// the strategies set up for it. Once per day.
    fn begin_day_if_up(&mut self, now_utc_secs: i64) {
        let day = self.journal.day();
        if self.counted_day == Some(day) {
            return;
        }
        let Some(secs) = up_since(day, now_utc_secs) else {
            return;
        };
        self.counted_day = Some(day);
        self.journal.on_day_begun(secs);
        if self.setup_day == Some(day) {
            for id in &self.strategies {
                self.journal.strategy_loaded(id.clone());
            }
        }
        self.save_now = true;
    }

    /// The once-a-second part: why nothing runs, the day's begin, its end.
    fn every_second(&mut self, outcome: Option<BootOutcome>, now_utc_secs: i64) {
        let todays = self.setup_day == Some(self.journal.day());
        self.save_now |= self.journal.set_idle_reason(idle_reason(outcome, todays));
        self.begin_day_if_up(now_utc_secs);
        let due = open_diary_day(&self.calendar, now_utc_secs);
        let now_ist_nanos = now_utc_secs
            .saturating_add(i64::from(IST_UTC_OFFSET_SECONDS))
            .saturating_mul(NANOS_PER_SEC);
        if close_days(&mut self.journal, &self.calendar, due, false, now_ist_nanos) {
            self.save_now = true;
        }
    }

    /// The file first, then the database: a crash between the two sends the
    /// rows again, and the same row twice is one row.
    async fn save_and_send(&mut self) {
        let lost = self.journal.take_rows_lost();
        if lost > 0 {
            count_given_up_rows(
                STRATEGY_TRADES_TABLE,
                usize::try_from(lost).unwrap_or(usize::MAX),
            );
            error!(
                code = ErrorCode::Audit06OrderWriteFailed.code_str(),
                source = "trade_diary_rows_lost",
                rows = lost,
                "AUDIT-06: the database stayed away too long; the oldest waiting diary rows are \
                 lost"
            );
        }
        let price_due = self.save_later
            && self.last_save.elapsed() >= Duration::from_secs(PRICE_SAVE_EVERY_SECS);
        if self.save_now || price_due {
            self.save();
        }
        if self.journal.unsaved_mut().is_empty() || Instant::now() < self.not_before {
            return;
        }
        if !self.table_ready {
            self.table_ready = tokio::time::timeout(
                Duration::from_secs(ENSURE_ATTEMPT_TIMEOUT_SECS),
                ensure_strategy_trades_table(&self.questdb),
            )
            .await
                == Ok(true);
            if !self.table_ready {
                self.failed("the table could not be set up");
                return;
            }
        }
        self.send();
    }

    fn save(&mut self) {
        let file = self.journal.to_file();
        let saved = off_worker(|| save_diary_file(&self.path, &file));
        self.last_save = Instant::now();
        match saved {
            Ok(()) => {
                self.save_now = false;
                self.save_later = false;
                self.save_failed = false;
            }
            Err(err) => {
                // Tried again with the next change, or in 30 s.
                self.save_now = false;
                self.save_later = true;
                if !self.save_failed {
                    self.save_failed = true;
                    error!(
                        code = ErrorCode::Audit06OrderWriteFailed.code_str(),
                        source = "trade_diary_file_save",
                        error = %err,
                        "AUDIT-06: the trade diary's file could not be saved; a restart now would \
                         forget the open trades"
                    );
                }
            }
        }
    }

    fn send(&mut self) {
        let Self {
            journal, writer, ..
        } = self;
        let sent =
            off_worker(|| send_rows(writer, journal.unsaved_mut(), |w, r| w.append_trade(r)));
        if sent.landed > 0 || !sent.refused.is_empty() {
            // The file still lists them; sending them again would be harmless.
            self.save_later = true;
        }
        if !sent.refused.is_empty() {
            count_given_up_rows(STRATEGY_TRADES_TABLE, sent.refused.len());
            error!(
                code = ErrorCode::Audit06OrderWriteFailed.code_str(),
                source = "trade_diary_row_refused",
                rows = sent.refused.len(),
                first = ?sent.refused.first(),
                reason = sent.failure.as_deref().unwrap_or("none"),
                "AUDIT-06: the database refused these diary rows; the first is in this line"
            );
        }
        if sent.landed > 0 {
            self.failures = 0;
        } else if !self.journal.unsaved_mut().is_empty() {
            self.failed(sent.failure.as_deref().unwrap_or("none"));
        }
    }

    fn failed(&mut self, reason: &str) {
        if self.failures == 0 {
            let waiting = self.journal.unsaved_mut().len();
            error!(
                code = ErrorCode::Audit06OrderWriteFailed.code_str(),
                source = "trade_diary_write",
                waiting,
                reason,
                "AUDIT-06: diary rows could not be written; they stay in the diary's file and \
                 are tried again"
            );
        }
        self.not_before = Instant::now() + Duration::from_secs(ensure_retry_secs(self.failures));
        self.failures = self.failures.saturating_add(1);
    }

    async fn run_with_shutdown<F: Fn() -> u64>(
        mut self,
        dropped: F,
        mut rx: mpsc::Receiver<Message>,
        mut shutdown_rx: watch::Receiver<bool>,
    ) {
        let loaded = off_worker(|| load_diary_file(&self.path));
        self.start(loaded);
        let mut batch: Vec<Message> = Vec::with_capacity(MESSAGES_PER_TURN);
        let mut every_second = tokio::time::interval(Duration::from_secs(DIARY_TICK_SECS));
        every_second.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            let shutting_down = if *shutdown_rx.borrow() {
                true
            } else {
                tokio::select! {
                    biased;
                    changed = shutdown_rx.changed() => changed.is_err() || *shutdown_rx.borrow(),
                    n = rx.recv_many(&mut batch, MESSAGES_PER_TURN) => {
                        if n == 0 {
                            true
                        } else {
                            for m in batch.drain(..) {
                                self.take(m);
                            }
                            false
                        }
                    }
                    _ = every_second.tick() => {
                        if rx.is_empty() {
                            // A drop with no message after it.
                            self.dropped(dropped());
                        }
                        self.every_second(
                            crate::live_fill::last_boot_outcome(),
                            chrono::Utc::now().timestamp(),
                        );
                        false
                    }
                }
            };
            if shutting_down {
                while let Ok(m) = rx.try_recv() {
                    self.take(m);
                }
                self.dropped(dropped());
                self.save_now = true;
                self.not_before = Instant::now();
                self.save_and_send().await;
                if self.save_later {
                    self.save();
                }
                return;
            }
            self.save_and_send().await;
        }
    }
}

/// Drains and flushes the trade diary and its bar writer within `budget`.
/// Returns `true` when both tasks stopped cleanly (or were never started),
/// `false` if the shutdown budget elapsed first.
pub async fn shutdown_trade_diary(budget: Duration) -> bool {
    let handle = SHUTDOWN
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    shutdown_trade_diary_with(handle, budget).await
}

async fn shutdown_trade_diary_with(handle: Option<ShutdownHandle>, budget: Duration) -> bool {
    let Some(mut handle) = handle else {
        return true;
    };
    handle.stop_tx.send(true).ok();
    let diary_task = handle.diary_task.take();
    let bar_task = handle.bar_task.take();
    let mut diary_abort = diary_task.as_ref().map(JoinHandle::abort_handle);
    let mut bar_abort = bar_task.as_ref().map(JoinHandle::abort_handle);
    let joined = tokio::time::timeout(budget, async move {
        if let Some(t) = diary_task {
            drop(t.await);
        }
        if let Some(t) = bar_task {
            drop(t.await);
        }
    })
    .await;
    if joined.is_err() {
        if let Some(a) = diary_abort.take() {
            a.abort();
        }
        if let Some(a) = bar_abort.take() {
            a.abort();
        }
        warn!(
            budget_ms = budget.as_millis(),
            "trade diary: shutdown drain exceeded budget; aborting remaining flush tasks"
        );
        return false;
    }
    true
}

/// Starts the diary, once, from `live_fill::boot` (inside the tokio runtime).
/// `setup` is the strategy loaded today, if any. Off = nothing starts and
/// every hook stays a no-op.
// TEST-EXEMPT: installs the process-wide hooks and spawns the tasks; the off path is test_boot_off_installs_nothing and the task's parts are tested below.
pub fn boot(config: &ApplicationConfig, setup: Option<&ChainSetup>) {
    register_given_up_rows_metrics();
    if !config.trade_diary.enabled {
        info!("trade diary: off ([trade_diary] enabled = false)");
        return;
    }
    // With the `[special_sessions]` days, like the order runtime's: another
    // calendar would close a special day here at another time than the book.
    let calendar = match TradingCalendar::from_app_config(config) {
        Ok(c) => c,
        Err(err) => {
            error!(
                code = ErrorCode::Audit06OrderWriteFailed.code_str(),
                source = "trade_diary_calendar",
                error = %err,
                "AUDIT-06: the trading calendar could not be read, so the trade diary cannot tell \
                 one day from the next; it stays off this process"
            );
            return;
        }
    };
    let (tx, rx) = mpsc::channel::<Message>(QUEUE_CAPACITY);
    let (tap, bars) = match setup.filter(|_| config.trade_diary.save_bar_values) {
        Some(s) => {
            let (tap, bar_rx) = BarTap::new(s.universe.len(), s.recipe.timeframes.len());
            (Some(tap), Some((bar_rx, BarLabels::from_recipe(&s.recipe))))
        }
        None => (None, None),
    };
    let diary = Diary {
        tx,
        dropped: AtomicU64::new(0),
        bars: tap,
    };
    if DIARY.set(diary).is_err() {
        return;
    }
    let Some(diary) = DIARY.get() else {
        return;
    };
    let (stop_tx, stop_rx) = watch::channel(false);
    let now = Instant::now();
    let task = DiaryTask {
        journal: Journal::new(0),
        calendar,
        strategies: setup
            .map(|s| StrategyId {
                name: s.recipe.name.clone(),
                version: recipe_version(&s.recipe),
            })
            .into_iter()
            .collect(),
        setup_day: setup.map(|s| s.trading_day),
        counted_day: None,
        questdb: config.questdb.clone(),
        path: PathBuf::from(DIARY_FILE_PATH),
        writer: StrategyDiaryWriter::new(&config.questdb),
        dropped_seen: 0,
        table_ready: false,
        failures: 0,
        not_before: now,
        save_now: false,
        save_later: false,
        last_save: now,
        save_failed: false,
    };
    let diary_task = tokio::spawn(task.run_with_shutdown(
        || diary.dropped.load(Ordering::Acquire),
        rx,
        stop_rx.clone(),
    ));
    let bar_task = if let (Some(tap), Some((bar_rx, labels))) = (diary.bars.as_ref(), bars) {
        Some(tokio::spawn(bars::run_bar_writer_with_shutdown(
            tap,
            bar_rx,
            labels,
            config.trade_diary.bar_rows_per_day_max,
            config.questdb.clone(),
            stop_rx,
        )))
    } else {
        None
    };
    *SHUTDOWN.lock().unwrap_or_else(PoisonError::into_inner) = Some(ShutdownHandle {
        stop_tx,
        diary_task: Some(diary_task),
        bar_task,
    });
    info!(
        strategies = usize::from(setup.is_some()),
        "trade diary: on; every paper trade and every strategy day gets a row"
    );
}

#[cfg(test)]
#[path = "mod_tests.rs"]
mod tests;

#[cfg(test)]
mod wave42_tests {
    use super::*;
    use std::sync::Arc;

    #[tokio::test]
    async fn test_wave42_trade_diary_shutdown_drain_and_metrics_preregistration() {
        // 1) Public shutdown_trade_diary is a clean no-op when diary is not booted.
        assert!(shutdown_trade_diary(TRADE_DIARY_SHUTDOWN_BUDGET).await);

        // 2) Active DiaryTask + bar writer drain queued messages and save to disk on shutdown.
        let dir = std::env::temp_dir().join(format!("tv-w42-trade-diary-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("trade-diary.json");
        let app_cfg: ApplicationConfig = {
            use figment::providers::{Format as _, Toml};
            figment::Figment::new()
                .merge(Toml::file(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/../../config/base.toml"
                )))
                .extract()
                .expect("config/base.toml must parse")
        };
        let calendar = TradingCalendar::from_app_config(&app_cfg).expect("calendar");
        let questdb = || QuestDbConfig {
            host: "127.0.0.1".to_owned(),
            http_port: 1,
            pg_port: 1,
            ilp_port: 1,
        };
        let (tx, rx) = mpsc::channel::<Message>(16);
        let dropped = Arc::new(AtomicU64::new(0));
        let (stop_tx, stop_rx) = watch::channel(false);
        let now = Instant::now();
        let task = DiaryTask {
            journal: Journal::new(0),
            calendar,
            strategies: vec![StrategyId {
                name: "w42_strat".to_owned(),
                version: 1,
            }],
            setup_day: None,
            counted_day: None,
            questdb: questdb(),
            path: path.clone(),
            writer: StrategyDiaryWriter::for_test(),
            dropped_seen: 0,
            table_ready: false,
            failures: 0,
            not_before: now,
            save_now: false,
            save_later: false,
            last_save: now,
            save_failed: false,
        };
        tx.send(Message {
            dropped_before: 0,
            note: Note::Decision {
                strategy: StrategyId {
                    name: "w42_strat".to_owned(),
                    version: 1,
                },
                signal_id: 99_001,
                intent_id: 7,
            },
        })
        .await
        .expect("send decision");
        let dropped_for_task = Arc::clone(&dropped);
        let diary_task = tokio::spawn(task.run_with_shutdown(
            move || dropped_for_task.load(Ordering::Acquire),
            rx,
            stop_rx.clone(),
        ));
        let (tap, bar_rx) = BarTap::new(1, 1);
        let labels = BarLabels {
            recipe: "w42_strat".to_owned(),
            recipe_version: 1,
            engine_commit: "test".to_owned(),
            timeframes: vec!["1m".to_owned()],
        };
        let bar_questdb = questdb();
        let bar_task = tokio::spawn(async move {
            bars::run_bar_writer_with_shutdown(&tap, bar_rx, labels, 100, bar_questdb, stop_rx)
                .await;
        });

        let drained = shutdown_trade_diary_with(
            Some(ShutdownHandle {
                stop_tx,
                diary_task: Some(diary_task),
                bar_task: Some(bar_task),
            }),
            Duration::from_secs(2),
        )
        .await;
        assert!(drained, "diary and bar writer must drain cleanly on stop");
        match load_diary_file(&path) {
            LoadedFile::Found(_) => {}
            other => panic!("expected saved trade-diary.json after shutdown, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);

        // 3) Bounded shutdown timeout aborts stuck task and returns false.
        let (stuck_tx, _stuck_rx) = watch::channel(false);
        let stuck_task = tokio::spawn(async {
            tokio::time::sleep(Duration::from_secs(60)).await;
        });
        assert!(
            !shutdown_trade_diary_with(
                Some(ShutdownHandle {
                    stop_tx: stuck_tx,
                    diary_task: Some(stuck_task),
                    bar_task: None,
                }),
                Duration::from_millis(25),
            )
            .await
        );

        // 4) Pre-registration at 0 for Wave 42 boot metrics.
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            register_given_up_rows_metrics();
            crate::live_fill::register_metrics();
            crate::coverage_report_boot::pre_register_coverage_report_metrics();
            crate::overnight_changes::job::reset_gauges();
            crate::fno_ban::job::reset_gauges();
        });
        let page = handle.render();
        for expected in [
            "tv_daily_rows_given_up_total{table=\"strategy_trades\"} 0",
            "tv_daily_rows_given_up_total{table=\"strategy_bar_values\"} 0",
            "tv_coverage_report_missed_instruments{kind=\"option\"} 0",
            "tv_coverage_report_missed_instruments{kind=\"spot\"} 0",
            "tv_overnight_compared 0",
            "tv_overnight_names_changed 0",
            "tv_fno_ban_list_usable 0",
            "tv_fno_ban_stocks 0",
            "tv_live_fill_exit_watched_positions 0",
            "tv_live_fill_exits_owed 0",
            "tv_live_fill_exit_positions_without_stop 0",
            "tv_live_fill_exit_rules_fired_total 0",
            "tv_live_fill_exit_sent_again_total 0",
            "tv_live_fill_exit_waited_seconds_total 0",
            "tv_live_fill_exit_signals_untrusted_total 0",
            "tv_live_fill_exit_not_closed_total 0",
        ] {
            assert!(
                page.contains(expected),
                "missing pre-registered metric `{expected}` in:\n{page}"
            );
        }
    }
}
