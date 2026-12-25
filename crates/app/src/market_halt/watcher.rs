//! The market-halt watcher: one tokio task, once a second.
//!
//! Each second it reads [`super::INPUTS`] and the owner's command, steps
//! `HaltMachine`, and publishes the state for every reader. On a change it
//! saves the day to one small file (so a restart in the middle of a halt
//! comes back halted), writes one log line and one `market_halt_events` row.
//! It sends no page: noise lock 2026-07-14 allows none for this.
//!
//! The database write runs in its own short task, so a slow database never
//! stops the once-a-second beat. A row that could not be written stays in the
//! saved file and is sent again a minute later, after a restart too.
//!
//! Cost: O(rules) a second, off the price path; a file write and a database
//! write only on a change (one or two on a normal day).

use std::collections::VecDeque;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tickvault_common::config::{ApplicationConfig, QuestDbConfig};
use tickvault_common::error_code::ErrorCode;
use tickvault_common::market_halt::{
    HALT_INDICES, HALT_WATCH_CLOSE_SOD, HaltCommand, HaltDay, HaltEvent, HaltInputs, HaltMachine,
    HaltRules, HaltSource, HaltState, HaltStep, HaltSwitch, MarketHaltConfig, SWITCH,
};
use tickvault_storage::ilp_overflow::{count_given_up_rows, register_given_up_rows};
use tickvault_storage::market_halt_events_persistence::{
    MARKET_HALT_EVENTS_TABLE, ensure_market_halt_events_table, write_market_halt_event,
};
use tokio::task::JoinHandle;
use tracing::{error, info, warn};

use super::{FeedInputs, INPUTS, now_ist_secs};

const SECS_PER_DAY: i64 = 86_400;
const STEP_SECS: u64 = 1;
/// An index price older than this is not used.
const INDEX_FRESH_SECS: i64 = 60;
/// 09:00 IST: before it the feed may still carry the day before's close.
const CLOSE_READ_FROM_SOD: i64 = 32_400;
/// 09:20 IST: both closes must be there by now, or one line says so.
const CLOSE_CHECK_SOD: i64 = 33_600;
/// A watcher started later than that waits this long first: the closes come
/// with the first index prices, not with the process.
const CLOSE_WAIT_SECS: i64 = 300;
/// Seconds in a row a first previous close must repeat to be believed.
const CLOSE_FIRST_RUN: u32 = 3;
/// The same for a value that replaces one already believed.
const CLOSE_REPLACE_RUN: u32 = 30;
/// Unwritten rows kept. A day writes a handful.
const MAX_UNSENT: usize = 64;
const RESEND_SECS: i64 = 60;
/// The first quarter hour of a special session, or of the second part of a
/// drill day, may be quiet by plan: a Muhurat window opens with the pre-open.
/// The same offset as the quiet-instrument check on such a day.
const SPECIAL_OPEN_QUIET_SECS: i64 = 900;
const STATE_FILE: &str = "data/state/market-halt.json";

/// Yesterday's close of one index, believed only when it repeats.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct CloseLatch {
    held: i64,
    candidate: i64,
    run: u32,
}

impl CloseLatch {
    /// Takes this second's value (0 = none). `true` when it replaced another.
    fn see(&mut self, seen: i64) -> bool {
        if seen <= 0 || seen == self.held {
            self.candidate = 0;
            self.run = 0;
            return false;
        }
        if seen == self.candidate {
            self.run = self.run.saturating_add(1);
        } else {
            self.candidate = seen;
            self.run = 1;
        }
        let first = self.held == 0;
        let needed = if first {
            CLOSE_FIRST_RUN
        } else {
            CLOSE_REPLACE_RUN
        };
        if self.run < needed {
            return false;
        }
        *self = Self {
            held: seen,
            ..Self::default()
        };
        !first
    }
}

/// The saved file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Saved {
    day: Option<HaltDay>,
    /// The believed previous closes, paise, in `HALT_INDICES` order.
    closes: [i64; 2],
    /// Rows the database has not taken yet.
    unsent: VecDeque<HaltEvent>,
}

fn load(path: &Path) -> std::io::Result<Saved> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Saved::default()),
        Err(e) => Err(e),
    }
}

fn save(path: &Path, saved: &Saved) -> std::io::Result<()> {
    let body = serde_json::to_vec(saved)?;
    let tmp = path.with_extension("json.tmp");
    tickvault_storage::off_worker::off_worker(|| {
        let dir = path.parent().unwrap_or(Path::new("."));
        std::fs::create_dir_all(dir)?;
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(&body)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)?;
        std::fs::File::open(dir)?.sync_all()
    })
}

/// Everything the task keeps between seconds.
#[derive(Debug)]
struct Watcher {
    machine: HaltMachine,
    day: i64,
    closes: [CloseLatch; 2],
    closes_checked: bool,
    /// The second this watcher was built.
    started: i64,
    unsent: VecDeque<HaltEvent>,
    /// Rows pushed out of a full `unsent` since the running send took its copy.
    pushed_out: usize,
}

impl Watcher {
    fn new(rules: Option<HaltRules>, warn_percent: u32, saved: Saved, now: i64) -> Self {
        let day = now.div_euclid(SECS_PER_DAY);
        let today = saved.day.filter(|d| d.day == day);
        let closes = if today.is_some() {
            saved.closes
        } else {
            [0; 2]
        };
        Self {
            machine: HaltMachine::new(rules, warn_percent, today),
            day,
            closes: closes.map(|held| CloseLatch {
                held,
                ..CloseLatch::default()
            }),
            closes_checked: false,
            started: now,
            unsent: saved.unsent,
            pushed_out: 0,
        }
    }

    /// One second: read, step, keep the change for the database.
    fn second(&mut self, now: i64, inputs: &FeedInputs, command: Option<HaltCommand>) -> HaltStep {
        let day = now.div_euclid(SECS_PER_DAY);
        if day != self.day {
            self.day = day;
            self.closes = [CloseLatch::default(); 2];
            self.closes_checked = false;
        }
        let sod = now.rem_euclid(SECS_PER_DAY);
        let muhurat = tickvault_storage::ltt_correction::ist_day_date(day)
            .and_then(tickvault_common::market_hours::installed_muhurat_session_secs);
        let latch_open = close_latch_allowed(sod, muhurat);
        let mut indices = [None; 2];
        for (i, latch) in self.closes.iter_mut().enumerate() {
            let Some(mut r) = inputs.index_reading(i, now, INDEX_FRESH_SECS) else {
                continue;
            };
            if latch_open {
                let before = latch.held;
                if latch.see(r.close_paise) {
                    warn!(
                        index = HALT_INDICES[i].1,
                        before_paise = before,
                        now_paise = latch.held,
                        "market halt watch: the feed changed yesterday's close of an index; \
                         the new value is used"
                    );
                }
            }
            r.close_paise = latch.held;
            indices[i] = Some(r);
        }
        if !self.closes_checked
            && (CLOSE_CHECK_SOD..HALT_WATCH_CLOSE_SOD).contains(&sod)
            && now.saturating_sub(self.started) >= CLOSE_WAIT_SECS
        {
            self.closes_checked = true;
            for (latch, (_, name)) in self.closes.iter().zip(HALT_INDICES) {
                if latch.held == 0 {
                    warn!(
                        index = name,
                        "market halt watch: no previous close for this index, so its halt \
                         levels cannot be watched"
                    );
                }
            }
        }
        let (last_stock_trade, last_option_trade) = inputs.last_trades();
        let step = self.machine.step(
            &HaltInputs {
                now,
                indices,
                last_stock_trade,
                last_option_trade,
            },
            command,
        );
        if let Some(e) = step.event {
            if self.unsent.len() >= MAX_UNSENT {
                let dropped = self.unsent.pop_front();
                self.pushed_out = self.pushed_out.saturating_add(1);
                error!(
                    code = ErrorCode::StorageGap03AuditWriteFailed.code_str(),
                    stage = "market_halt_events_overflow",
                    dropped_state = dropped.map_or("none", |d| d.state.label()),
                    max_unsent = MAX_UNSENT,
                    "market halt watch: unsent event queue full; oldest audit row dropped"
                );
                count_given_up_rows(MARKET_HALT_EVENTS_TABLE, 1);
            }
            self.unsent.push_back(e);
        }
        step
    }

    fn saved(&self) -> Saved {
        Saved {
            day: Some(self.machine.day().clone()),
            closes: self.closes.map(|c| c.held),
            unsent: self.unsent.clone(),
        }
    }

    /// Whether the both-went-quiet line is due: the silence just `started`
    /// and the market is not `shut` by the calendar. One that began while it
    /// was shut is asked about again, so a feed that died in the break of a
    /// drill day is still said once trading is due.
    const fn quiet_is_news(&mut self, started: bool, shut: bool) -> bool {
        if started && shut {
            self.machine.forget_quiet();
        }
        started && !shut
    }

    /// A copy of the waiting rows for one send.
    fn rows_to_send(&mut self) -> Vec<HaltEvent> {
        self.pushed_out = 0;
        self.unsent.iter().copied().collect()
    }

    /// Drops the first `n` rows of the last [`Self::rows_to_send`], now
    /// written. Rows pushed out meanwhile are already gone: counting them
    /// again would drop a newer row nobody wrote.
    fn mark_sent(&mut self, n: usize) {
        let n = n.saturating_sub(self.pushed_out);
        self.unsent.drain(..n.min(self.unsent.len()));
    }
}

/// `HH:MM:SS` of an IST epoch second, `-` for none.
fn clock(at: Option<i64>) -> String {
    at.map_or_else(
        || "-".to_owned(),
        |t| {
            let s = t.rem_euclid(SECS_PER_DAY);
            format!("{:02}:{:02}:{:02}", s / 3_600, s / 60 % 60, s % 60)
        },
    )
}

fn log_event(e: &HaltEvent) {
    let index = e
        .index
        .and_then(|i| HALT_INDICES.get(usize::from(i)))
        .map_or("-", |(_, name)| *name);
    let loud = e.source == HaltSource::Operator
        || matches!(
            e.state,
            HaltState::NearHalt | HaltState::Suspected | HaltState::Halted | HaltState::Closed
        );
    let (from, resume, trading) = (
        clock(e.halted_from),
        clock(e.resume_at),
        clock(e.trading_from),
    );
    if loud {
        warn!(
            state = e.state.label(),
            source = e.source.label(),
            index,
            move_bps = e.move_bps,
            level_percent = e.percent,
            halted_from = %from,
            resume_at = %resume,
            trading_from = %trading,
            "market halt watch: the market state changed"
        );
    } else {
        info!(
            state = e.state.label(),
            index,
            move_bps = e.move_bps,
            halted_from = %from,
            "market halt watch: the market state changed"
        );
    }
}

/// Whether second-of-day `sod` allows latching yesterday's index close:
/// regular trading pre-open through close (`09:00..15:30 IST`), or a Muhurat
/// evening session (`start - 15 min..end`). Pure.
fn close_latch_allowed(sod: i64, muhurat: Option<(u32, u32)>) -> bool {
    if (CLOSE_READ_FROM_SOD..HALT_WATCH_CLOSE_SOD).contains(&sod) {
        return true;
    }
    muhurat.is_some_and(|(from, to)| {
        (i64::from(from).saturating_sub(SPECIAL_OPEN_QUIET_SECS)..i64::from(to)).contains(&sod)
    })
}

/// Whether second-of-day `sod` lies outside the special session `window` (a
/// drill day's break included) or in its first [`SPECIAL_OPEN_QUIET_SECS`].
/// `false` on an ordinary day. Pure.
fn outside_special_session(window: Option<(u32, u32)>, sod: i64) -> bool {
    window.is_some_and(|(from, to)| {
        !(i64::from(from) + SPECIAL_OPEN_QUIET_SECS..i64::from(to)).contains(&sod)
    })
}

/// [`outside_special_session`] at `now`, by the installed calendar.
fn shut_by_the_calendar(now: i64) -> bool {
    let sod = now.rem_euclid(SECS_PER_DAY);
    let window = tickvault_storage::ltt_correction::ist_day_date(now.div_euclid(SECS_PER_DAY))
        .and_then(|date| {
            tickvault_common::market_hours::installed_special_window_in_force(
                date,
                u32::try_from(sod).ok()?,
            )
        });
    outside_special_session(window, sod)
}

/// Sends `rows` in order; returns how many the database took.
async fn send_rows(questdb: QuestDbConfig, rows: Vec<HaltEvent>) -> usize {
    if !ensure_market_halt_events_table(&questdb).await {
        return 0;
    }
    for (i, e) in rows.iter().enumerate() {
        if let Err(err) = write_market_halt_event(&questdb, e).await {
            // APPROVED: not lost; the row stays in the saved file and is sent again in a minute.
            warn!(%err, "market halt watch: a row was not written");
            return i;
        }
    }
    rows.len()
}

/// Reads the rule table and says in the log what works without it.
fn checked_rules(cfg: &MarketHaltConfig) -> Option<HaltRules> {
    match HaltRules::from_config(cfg) {
        Ok(r) => {
            info!(
                source = %cfg.rules_source,
                checked_on = %cfg.rules_checked_on,
                "market halt watch: rule table accepted"
            );
            Some(r)
        }
        Err(why) => {
            if cfg.guard_paper_orders {
                error!(
                    code = ErrorCode::OrderReady01GateRefused.code_str(),
                    source = "market_halt_rules_missing",
                    %why,
                    "market halt watch: the halt levels are not usable, so the state stays \
                     unknown and every new paper entry is refused; exits still go out"
                );
            } else {
                warn!(
                    %why,
                    "market halt watch: the halt levels are not usable; only the owner's \
                     command and the both-went-quiet line work"
                );
            }
            None
        }
    }
}

/// Starts the watcher, once, before the paper chain and the feed start.
/// `None` when `[market_halt] enabled = false`.
// TEST-EXEMPT: spawn glue. The step (`second`), the file and the sender are tested below; the call site is pinned by market_halt_wiring_guard.rs.
pub fn boot(config: &ApplicationConfig) -> Option<JoinHandle<()>> {
    register_given_up_rows(MARKET_HALT_EVENTS_TABLE);
    let cfg = &config.market_halt;
    SWITCH.set_effects(cfg.guard_paper_orders, cfg.pause_silence_checks);
    if !cfg.enabled {
        if cfg.guard_paper_orders {
            error!(
                code = ErrorCode::OrderReady01GateRefused.code_str(),
                source = "market_halt_guard_without_watch",
                "[market_halt] guard_paper_orders is on but enabled is off: nothing can say the \
                 market is open, so every new paper entry is refused"
            );
        }
        info!("market halt watch: off ([market_halt] enabled = false)");
        return None;
    }
    let rules = checked_rules(cfg);
    let path = PathBuf::from(STATE_FILE);
    let saved = load(&path).unwrap_or_else(|err| {
        error!(
            code = ErrorCode::StorageGap03AuditWriteFailed.code_str(),
            stage = "market_halt_state_read",
            %err,
            "market halt watch: today's saved state could not be read; starting fresh (a halt \
             in progress is seen again from the index move)"
        );
        Saved::default()
    });
    let watcher = Watcher::new(rules, cfg.warn_percent, saved, now_ist_secs());
    INPUTS.turn_on();
    Some(tokio::spawn(run(
        watcher,
        &INPUTS,
        &SWITCH,
        config.questdb.clone(),
        path,
    )))
}

/// Whether to write the file this second: at once on a change, and once a
/// minute while an earlier change is still not on disk (a halt can last hours
/// with no further change to write it). Pure.
const fn save_due(changed: bool, unsaved: bool, now: i64) -> bool {
    changed || (unsaved && now.rem_euclid(RESEND_SECS) == 0)
}

/// The task. Never ends.
async fn run(
    mut w: Watcher,
    inputs: &'static FeedInputs,
    switch: &'static HaltSwitch,
    questdb: QuestDbConfig,
    path: PathBuf,
) {
    let mut timer = tokio::time::interval(Duration::from_secs(STEP_SECS));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut sending: Option<JoinHandle<usize>> = None;
    let mut next_send = 0_i64;
    let mut save_failed = false;
    // Changed since the last save that landed.
    let mut unsaved = false;
    loop {
        timer.tick().await;
        let now = now_ist_secs();
        let step = w.second(now, inputs, switch.take_command());
        switch.publish(w.machine.day(), now);
        let mut dirty = false;
        if let Some(e) = step.event {
            log_event(&e);
            next_send = 0;
            dirty = true;
        }
        // The break or the end of a special session is quiet by plan.
        let shut = step.quiet_started && shut_by_the_calendar(now);
        if w.quiet_is_news(step.quiet_started, shut) {
            warn!(
                "market halt watch: no stock and no option has traded for a minute and no index \
                 crossed a halt level. Our feed is down, or the exchange stopped by itself; if \
                 it did, mark the halt by hand"
            );
        }
        if step.trades_back_started {
            warn!(
                "market halt watch: stocks and options have traded for a minute, but the owner's \
                 stop still stands. Send clear to /api/market-halt when the market is open; the \
                 feed checks are on again"
            );
        }
        if sending.as_ref().is_some_and(JoinHandle::is_finished)
            && let Some(done) = sending.take()
        {
            let sent = done.await.unwrap_or(0);
            if sent > 0 {
                w.mark_sent(sent);
                dirty = true;
            }
            if !w.unsent.is_empty() {
                next_send = now.saturating_add(RESEND_SECS);
            }
        }
        unsaved |= dirty;
        if save_due(dirty, unsaved, now) {
            match save(&path, &w.saved()) {
                Ok(()) => (save_failed, unsaved) = (false, false),
                Err(err) if !save_failed => {
                    save_failed = true;
                    error!(
                        code = ErrorCode::StorageGap03AuditWriteFailed.code_str(),
                        stage = "market_halt_state_write",
                        %err,
                        "market halt watch: the state could not be saved; a restart now would \
                         have to find the halt again"
                    );
                }
                Err(_) => {}
            }
        }
        if sending.is_none() && !w.unsent.is_empty() && now >= next_send {
            sending = Some(tokio::spawn(send_rows(questdb.clone(), w.rows_to_send())));
        }
    }
}

#[cfg(test)]
#[path = "watcher_tests.rs"]
mod tests;

#[cfg(test)]
mod wave42_tests {
    use super::*;

    #[test]
    fn test_wave42_watcher_muhurat_close_latch_and_overflow_accounting() {
        // Regular day: 09:00..15:30 allowed; 18:00..19:15 disallowed.
        assert!(close_latch_allowed(32_400, None));
        assert!(close_latch_allowed(55_799, None));
        assert!(!close_latch_allowed(55_800, None));
        assert!(!close_latch_allowed(65_700, None));

        // Muhurat evening session (18:15..19:15 = 65_700..69_300): allows 18:00..19:15.
        let muhurat = Some((65_700, 69_300));
        assert!(!close_latch_allowed(64_799, muhurat));
        assert!(close_latch_allowed(64_800, muhurat));
        assert!(close_latch_allowed(65_700, muhurat));
        assert!(close_latch_allowed(69_299, muhurat));
        assert!(!close_latch_allowed(69_300, muhurat));

        // Overflow beyond MAX_UNSENT drops oldest row, tracks pushed_out, and counts given_up_rows.
        register_given_up_rows(MARKET_HALT_EVENTS_TABLE);
        let day = 20_500_i64;
        let base = day * SECS_PER_DAY + 36_000;
        let mut w = Watcher::new(None, 80, Saved::default(), base);
        let inputs = FeedInputs::new();
        for i in 0..=MAX_UNSENT {
            let cmd = if i % 2 == 0 {
                HaltCommand::Halt { resume_at: None }
            } else {
                HaltCommand::Clear
            };
            let _ = w.second(base + i64::try_from(i).expect("fits"), &inputs, Some(cmd));
        }
        assert_eq!(w.unsent.len(), MAX_UNSENT);
        assert!(
            w.pushed_out >= 1,
            "at least one audit row must have been evicted on overflow"
        );
    }
}
