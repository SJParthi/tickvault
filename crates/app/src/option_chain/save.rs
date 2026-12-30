//! Saving the numbers nothing else saves, one row a contract a minute: today
//! the volatility and Greeks, in `option_greeks_1m`
//! (`crates/storage/src/option_greeks_persistence.rs` has the columns, the
//! size and the lists it is on). Price, open interest and volume of every
//! contract are already saved each minute in `candles_1m`.
//!
//! # How
//!
//! [`save_minute`] only hands the picture over, so a slow database never holds
//! the chain's thread. The `tv-chain-save` thread makes the table, then writes
//! each picture. It takes its core from the thread that starts it, which in
//! production is the background core, never the frame drain's.
//!
//! # When the database is down
//!
//! Up to [`MINUTES_KEPT`] pictures wait (about 7 MB each) and are tried again
//! every minute, after the close too, until it answers. Past that the oldest
//! minute is given up: its rows are missing, which a reader sees, and the log
//! says how many minutes. Pictures still waiting when the program stops are
//! not written.
//!
//! # Cost
//!
//! O(contracts) once a minute, about 7 MB of text in three requests.

use std::collections::VecDeque;
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use tickvault_common::config::{ApplicationConfig, QuestDbConfig};
use tickvault_common::constants::{
    EXCHANGE_SEGMENT_BSE_FNO, EXCHANGE_SEGMENT_MCX_COMM, EXCHANGE_SEGMENT_NSE_FNO,
    MCX_OPEN_SECS_OF_DAY_IST, TICK_PERSIST_END_SECS_OF_DAY_IST,
};
use tickvault_common::error_code::ErrorCode;
use tickvault_common::feed::Feed;
use tickvault_common::market_hours::{
    installed_calendar_session_day, installed_muhurat_session_secs, is_weekend_date,
};
use tickvault_common::option_chain::{ChainGroup, ChainRow, ChainSnapshot};
use tickvault_common::session_window::{mcx_close_secs_of_day_ist, row_is_in_an_open_window};
use tickvault_common::types::ExchangeSegment;
use tickvault_storage::ilp_overflow::{count_given_up_rows, register_given_up_rows};
use tickvault_storage::option_greeks_persistence::{
    OPTION_GREEKS_ROWS_PER_FLUSH, OPTION_GREEKS_TABLE, OptionGreeksRow, OptionGreeksWriter,
    ensure_option_greeks_table,
};
use tracing::{error, info, warn};

/// Pictures that wait for the database at most.
const MINUTES_KEPT: usize = 5;
/// Pictures handed over and not yet taken by the saver.
const HAND_OVER: usize = 2;
/// How long to wait for a new picture before the waiting ones are tried again.
const RETRY_EVERY: Duration = Duration::from_secs(RETRY_EVERY_SECS);
const RETRY_EVERY_SECS: u64 = 60;
const NANOS_PER_SEC: i64 = 1_000_000_000;
const SECS_PER_DAY: i64 = 86_400;
/// 09:15 IST. Before it no option trades, so a row could only say "no price".
const OPTIONS_OPEN_SECS_OF_DAY: i64 = 9 * 3_600 + 15 * 60;

static SAVER: OnceLock<SyncSender<Arc<ChainSnapshot>>> = OnceLock::new();

/// Called on the chain's own thread right after each new picture is published.
/// O(1), never waits; O(contracts) once for a minute the saver cannot take,
/// whose rows it counts as given up.
pub fn save_minute(snapshot: &Arc<ChainSnapshot>) {
    let Some(saver) = SAVER.get() else { return };
    if saver.try_send(Arc::clone(snapshot)).is_err() {
        error!(
            code = ErrorCode::StorageGap03AuditWriteFailed.code_str(),
            source = "option_greeks_saver_busy",
            minute_ist_secs = snapshot.minute_ist_secs,
            "option chain: the saver is still busy; this minute's Greeks are not saved"
        );
        // The rate goes into every row and leaves none out.
        count_given_up_rows(OPTION_GREEKS_TABLE, rows_of(snapshot, 0.0).count());
    }
}

/// Whether the minute's own day has a session it belongs to, by the installed
/// calendar. O(1).
fn day_has_this_minute(minute_ist_secs: i64) -> bool {
    let day = minute_ist_secs.div_euclid(SECS_PER_DAY);
    let Some(date) = tickvault_storage::ltt_correction::ist_day_date(day) else {
        return false;
    };
    session_has(
        installed_calendar_session_day(date).map(|d| d.trading),
        installed_muhurat_session_secs(date),
        minute_ist_secs.rem_euclid(SECS_PER_DAY),
    )
}

/// A trading day has every minute the time of day allows; another day only its
/// published special hours. With no calendar (`None`) the time of day decides.
/// Pure.
fn session_has(trading: Option<bool>, special: Option<(u32, u32)>, secs_of_day: i64) -> bool {
    trading.is_none_or(|yes| {
        yes || special
            .is_some_and(|(open, close)| (i64::from(open)..i64::from(close)).contains(&secs_of_day))
    })
}

/// Whether `segment` is inside its option-saving window at `minute_ist_secs`.
/// `NSE_FNO` and `BSE_FNO` keep `09:15..15:45 IST` (or Muhurat); `MCX_COMM`
/// runs `09:00` through `mcx_close_secs_of_day_ist(date)` (`23:30` summer /
/// `23:55` winter IST) on weekdays and clamps to `15:45 IST`
/// (`TICK_PERSIST_END_SECS_OF_DAY_IST`) on weekend `FullDay` sessions (e.g.
/// Union Budget Saturday, when US COMEX/NYMEX is closed); all other segments
/// are refused. Pure, O(1).
fn group_window_open(segment: u8, minute_ist_secs: i64, from_ns: i64, day_ok: bool) -> bool {
    if !day_ok {
        return false;
    }
    let sod = minute_ist_secs.rem_euclid(SECS_PER_DAY);
    match segment {
        EXCHANGE_SEGMENT_NSE_FNO | EXCHANGE_SEGMENT_BSE_FNO => {
            row_is_in_an_open_window(from_ns) && sod >= OPTIONS_OPEN_SECS_OF_DAY
        }
        EXCHANGE_SEGMENT_MCX_COMM => {
            let day = minute_ist_secs.div_euclid(SECS_PER_DAY);
            let Some(date) = tickvault_storage::ltt_correction::ist_day_date(day) else {
                return false;
            };
            let close = if is_weekend_date(date) {
                TICK_PERSIST_END_SECS_OF_DAY_IST
            } else {
                mcx_close_secs_of_day_ist(date)
            };
            sod >= i64::from(MCX_OPEN_SECS_OF_DAY_IST) && sod < i64::from(close)
        }
        _ => false,
    }
}

/// The rows a picture gives: every contract that sent a packet in its minute,
/// while its segment's options trade. O(contracts).
fn rows_of(s: &ChainSnapshot, yearly_rate: f64) -> impl Iterator<Item = OptionGreeksRow<'_>> {
    let from_ns = s.minute_ist_secs.saturating_mul(NANOS_PER_SEC);
    let day_ok = day_has_this_minute(s.minute_ist_secs);
    s.groups
        .iter()
        .filter(move |g| group_window_open(g.option_segment, s.minute_ist_secs, from_ns, day_ok))
        .flat_map(move |g| {
            s.rows_of(g)
                .iter()
                .filter(move |r| r.updated_ist_ns.is_some_and(|at| at >= from_ns))
                .filter_map(move |r| row_for(s.minute_ist_secs, g, r, yearly_rate))
        })
}

/// Counts the rows of a minute that will not be saved. O(contracts).
fn count_given_up_minute(s: &ChainSnapshot) {
    // The rate goes into every row and leaves none out.
    count_given_up_rows(OPTION_GREEKS_TABLE, rows_of(s, 0.0).count());
}

fn row_for<'a>(
    minute_ist_secs: i64,
    g: &ChainGroup,
    r: &'a ChainRow,
    yearly_rate: f64,
) -> Option<OptionGreeksRow<'a>> {
    let quoted_ist_secs = r.updated_ist_ns?.div_euclid(NANOS_PER_SEC);
    Some(OptionGreeksRow {
        minute_ist_secs,
        feed: Feed::Dhan,
        security_id: i64::try_from(r.security_id).ok()?,
        segment: ExchangeSegment::from_byte(r.segment)?.as_str(),
        contract: &r.contract,
        steps_from_money: r.steps_from_money,
        quoted_ist_secs,
        secs_to_close: g.ends_ist_secs.ok().map(|end| end - quoted_ist_secs),
        spot_paise: r.spot_then_paise,
        spot_traded_ist_secs: g.spot_trade_ist_secs,
        yearly_rate,
        greeks: r.greeks,
    })
}

/// The pictures still to be written, oldest first.
#[derive(Default)]
struct Waiting {
    pictures: VecDeque<Arc<ChainSnapshot>>,
    /// The database refused the last write.
    failing: bool,
    /// Minutes given up since it began to refuse.
    given_up: u32,
}

impl Waiting {
    fn add(&mut self, picture: Arc<ChainSnapshot>) {
        self.pictures.push_back(picture);
        while self.pictures.len() > MINUTES_KEPT {
            if let Some(lost) = self.pictures.pop_front() {
                count_given_up_minute(&lost);
            }
            self.given_up = self.given_up.saturating_add(1);
        }
    }

    /// Writes everything that waits, oldest first, up to the first failure. A
    /// failure is said once, when it begins, and the end of it once.
    fn write_all(&mut self, write: &mut impl FnMut(&ChainSnapshot) -> anyhow::Result<usize>) {
        while let Some(oldest) = self.pictures.front() {
            if let Err(err) = write(oldest) {
                if !self.failing {
                    error!(
                        code = ErrorCode::StorageGap03AuditWriteFailed.code_str(),
                        source = "option_greeks_not_saved",
                        minute_ist_secs = oldest.minute_ist_secs,
                        error = %format!("{err:#}"),
                        kept_minutes = MINUTES_KEPT,
                        "option chain: the Greeks could not be saved; the last minutes are kept \
                         and tried again. Prices and orders are not affected"
                    );
                }
                self.failing = true;
                return;
            }
            self.pictures.pop_front();
        }
        if self.failing {
            info!(
                minutes_missing = self.given_up,
                "option chain: the Greeks are saved again"
            );
        }
        self.failing = false;
        self.given_up = 0;
    }
}

/// Writes one minute of rows through a persistent [`OptionGreeksWriter`] in
/// bounded requests of [`OPTION_GREEKS_ROWS_PER_FLUSH`] rows. O(rows).
fn write_rows_with<'a>(
    writer: &mut OptionGreeksWriter,
    rows: impl IntoIterator<Item = OptionGreeksRow<'a>>,
) -> anyhow::Result<usize> {
    let mut written = 0usize;
    for row in rows {
        writer.append_row(&row)?;
        written = written.saturating_add(1);
        if writer.pending() >= OPTION_GREEKS_ROWS_PER_FLUSH {
            writer.flush()?;
        }
    }
    writer.flush()?;
    Ok(written)
}

/// Makes the table before the first write, on a small runtime of its own, and
/// never writes until QuestDB accepted it. Reuses `writer` across minutes on
/// happy-path writes and drops it (`*writer = None`) on any write error so the
/// next retry reconnects fresh.
fn write_with_factory(
    ready: &mut bool,
    writer: &mut Option<OptionGreeksWriter>,
    questdb: &QuestDbConfig,
    yearly_rate: f64,
    picture: &ChainSnapshot,
    mut make_writer: impl FnMut(&QuestDbConfig) -> anyhow::Result<OptionGreeksWriter>,
) -> anyhow::Result<usize> {
    if !*ready {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        runtime.block_on(ensure_option_greeks_table(questdb))?;
        *ready = true;
    }
    let mut rows = rows_of(picture, yearly_rate).peekable();
    if rows.peek().is_none() {
        return Ok(0);
    }
    if writer.is_none() {
        *writer = Some(make_writer(questdb)?);
    }
    let Some(active) = writer.as_mut() else {
        anyhow::bail!("option_greeks_1m: writer missing after initialization");
    };
    let result = write_rows_with(active, rows);
    if result.is_err() {
        *writer = None;
    }
    result
}

/// Makes the table before the first write, on a small runtime of its own, and
/// never writes until QuestDB accepted it. Reuses `writer` across minutes and
/// resets it to `None` on write error.
fn write(
    ready: &mut bool,
    writer: &mut Option<OptionGreeksWriter>,
    questdb: &QuestDbConfig,
    yearly_rate: f64,
    picture: &ChainSnapshot,
) -> anyhow::Result<usize> {
    write_with_factory(
        ready,
        writer,
        questdb,
        yearly_rate,
        picture,
        OptionGreeksWriter::new,
    )
}

/// Writes pictures as they come. While some wait for the database it also
/// tries every `retry_every` with no new one: after the close none may come.
fn run(
    rx: &Receiver<Arc<ChainSnapshot>>,
    retry_every: Duration,
    mut write: impl FnMut(&ChainSnapshot) -> anyhow::Result<usize>,
) {
    let mut waiting = Waiting::default();
    loop {
        let next = if waiting.pictures.is_empty() {
            rx.recv().map_err(RecvTimeoutError::from)
        } else {
            rx.recv_timeout(retry_every)
        };
        match next {
            Ok(picture) => waiting.add(picture),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        waiting.write_all(&mut write);
    }
}

/// Starts the saver, once, before the chain. With `[option_chain] enabled` off
/// it starts nothing.
// TEST-EXEMPT: a thread around `run` and `rows_of`, which are tested; its call is pinned by tests/option_chain_isolation_guard.rs.
pub fn spawn(config: &Arc<ApplicationConfig>) {
    if !config.option_chain.enabled {
        return;
    }
    register_given_up_rows(OPTION_GREEKS_TABLE);
    let (tx, rx) = sync_channel(HAND_OVER);
    let questdb = config.questdb.clone();
    let yearly_rate = config.greeks.risk_free_rate;
    let started = std::thread::Builder::new()
        .name("tv-chain-save".to_owned())
        .spawn(move || {
            let mut ready = false;
            let mut writer = None;
            run(&rx, RETRY_EVERY, |p| {
                write(&mut ready, &mut writer, &questdb, yearly_rate, p)
            });
        });
    match started {
        Ok(_) => {
            if SAVER.set(tx).is_err() {
                warn!("option chain: a saver was already running; the first one stays");
            }
        }
        Err(e) => {
            warn!(error = %e, "option chain: the saver did not start; Greeks are shown and not saved")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::fixture::{NS, ten};
    use super::*;
    use tickvault_common::contract_clock::DerivativeKind;
    use tickvault_common::moneyness::OptionLeg;
    use tickvault_common::option_chain::pcr::Pcr;
    use tickvault_common::option_chain::{Unknown, blank_row};

    /// One group: a contract heard in the minute, one heard before it, one
    /// never heard.
    fn picture(minute: i64) -> Arc<ChainSnapshot> {
        let heard = |id, at: Option<i64>| ChainRow {
            updated_ist_ns: at,
            spot_then_paise: Some(2_453_640),
            steps_from_money: Some(-2),
            greeks: Err(Unknown::NoUsablePrice),
            ..blank_row(id, 2_455_000, OptionLeg::Ce)
        };
        Arc::new(ChainSnapshot {
            minute_ist_secs: minute,
            built_ist_ns: (minute + 62) * NS,
            since_ist_ns: None,
            packets_missed: 0,
            unplaced: 0,
            old_after_secs: 5,
            groups: vec![ChainGroup {
                underlying: Arc::from("NIFTY"),
                underlying_key: Some((13, 0)),
                option_segment: 2,
                kind: DerivativeKind::Index,
                expiry_ymd: 20_261_229,
                ends_ist_secs: Ok(minute + 1_000),
                spot_paise: Some(2_453_640),
                spot_trade_ist_secs: Some(minute + 58),
                at_the_money_paise: Err(Unknown::NoSpot),
                strikes_listed: 1,
                contracts_listed: 3,
                contracts_watched: 3,
                pcr: Pcr::default(),
                history: Arc::from([]),
                rows: 0..3,
            }],
            rows: vec![
                heard(101, Some(minute * NS)),
                heard(102, Some(minute * NS - 1)),
                heard(103, None),
            ],
        })
    }

    #[test]
    fn test_rows_of_keeps_the_contracts_heard_in_the_minute() {
        let s = picture(ten());
        let rows: Vec<_> = rows_of(&s, 0.10).collect();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0],
            OptionGreeksRow {
                minute_ist_secs: ten(),
                feed: Feed::Dhan,
                security_id: 101,
                segment: "NSE_FNO",
                contract: "TEST-2455000-CE",
                steps_from_money: Some(-2),
                quoted_ist_secs: ten(),
                secs_to_close: Some(1_000),
                spot_paise: Some(2_453_640),
                spot_traded_ist_secs: Some(ten() + 58),
                yearly_rate: 0.10,
                greeks: Err(Unknown::NoUsablePrice),
            }
        );
        // An evening restart hears old packets; they are not the market's.
        let evening = picture(ten() + 9 * 3_600);
        assert_eq!(rows_of(&evening, 0.10).count(), 0);
        // 09:14 is before any option trades; 09:15 and 15:44 are saved, 15:45
        // is after the close. `ten()` is 10:00.
        for (minutes, rows) in [(-46, 0), (-45, 1), (344, 1), (345, 0)] {
            let s = picture(ten() + minutes * 60);
            assert_eq!(rows_of(&s, 0.10).count(), rows, "{minutes}");
        }
    }

    #[test]
    fn test_session_has_no_minute_on_a_closed_day() {
        assert!(session_has(Some(true), None, 36_000));
        assert!(!session_has(Some(false), None, 36_000), "a Saturday");
        let evening = Some((64_800, 69_300));
        assert!(!session_has(Some(false), evening, 36_000), "before Muhurat");
        assert!(session_has(Some(false), evening, 64_800));
        assert!(!session_has(Some(false), evening, 69_300));
        assert!(session_has(None, None, 36_000), "no calendar");
    }

    #[test]
    fn test_waiting_writes_in_order_keeps_a_few_and_counts_what_it_gave_up() {
        let mut waiting = Waiting::default();
        let mut tried = Vec::new();
        for i in 0..8 {
            waiting.add(picture(ten() + i * 60));
            waiting.write_all(&mut |p| {
                tried.push(p.minute_ist_secs);
                anyhow::bail!("no database")
            });
        }
        assert!(waiting.failing);
        assert_eq!(waiting.pictures.len(), MINUTES_KEPT);
        assert_eq!(waiting.given_up, 3);
        assert_eq!(tried.len(), 8, "one try a minute, not one a picture");
        let mut wrote = Vec::new();
        waiting.add(picture(ten() + 8 * 60));
        waiting.write_all(&mut |p| {
            wrote.push((p.minute_ist_secs - ten()) / 60);
            Ok(1)
        });
        assert_eq!(wrote, [4, 5, 6, 7, 8]);
        assert!(waiting.pictures.is_empty() && !waiting.failing);
        assert_eq!(waiting.given_up, 0);
    }

    /// A minute dropped for want of room is gone: its rows are counted.
    #[test]
    fn test_waiting_counts_the_rows_of_the_minutes_it_gave_up() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            register_given_up_rows(OPTION_GREEKS_TABLE);
            let mut waiting = Waiting::default();
            for i in 0..=MINUTES_KEPT as i64 + 1 {
                waiting.add(picture(ten() + i * 60));
            }
        });
        let line = "tv_daily_rows_given_up_total{table=\"option_greeks_1m\"} 2";
        let shown = handle.render();
        assert!(shown.lines().any(|l| l == line), "{shown}");
    }

    /// The database comes back after the last picture of the day.
    #[test]
    fn test_run_tries_the_waiting_minutes_again_with_no_new_picture() {
        let (tx, rx) = sync_channel(HAND_OVER);
        tx.send(picture(ten())).expect("room");
        let mut tx = Some(tx);
        let mut tries = 0;
        run(&rx, Duration::from_millis(1), |p| {
            assert_eq!(p.minute_ist_secs, ten());
            tries += 1;
            if tries < 3 {
                anyhow::bail!("no database");
            }
            // Saved: the program may stop now.
            tx = None;
            Ok(1)
        });
        assert_eq!(tries, 3);
    }

    #[test]
    fn test_write_never_sends_rows_before_the_table_is_accepted() {
        let dead = QuestDbConfig {
            host: "tv-test-unreachable.invalid".to_owned(),
            http_port: 1,
            pg_port: 1,
            ilp_port: 1,
        };
        let mut ready = false;
        let mut writer = None;
        let err =
            write(&mut ready, &mut writer, &dead, 0.10, &picture(ten())).expect_err("no database");
        assert!(format!("{err:#}").contains("CREATE TABLE"), "{err:#}");
        assert!(!ready);
        assert!(writer.is_none());
    }

    #[test]
    fn test_save_minute_without_a_saver_does_nothing() {
        save_minute(&picture(ten()));
        assert!(SAVER.get().is_none());
    }

    #[test]
    fn test_wave47_rows_of_mcx_summer_winter_mixed_and_bse_refused() {
        use chrono::NaiveDate;
        use tickvault_common::constants::EXCHANGE_SEGMENT_BSE_EQ;
        use tickvault_storage::ltt_correction::date_ist_day;

        let mixed_picture = |minute: i64| -> ChainSnapshot {
            let mut nse_row = blank_row(101, 2_455_000, OptionLeg::Ce);
            nse_row.segment = EXCHANGE_SEGMENT_NSE_FNO;
            nse_row.updated_ist_ns = Some(minute * NS);

            let mut mcx_row = blank_row(201, 600_000, OptionLeg::Ce);
            mcx_row.segment = EXCHANGE_SEGMENT_MCX_COMM;
            mcx_row.updated_ist_ns = Some(minute * NS);

            let mut bse_row = blank_row(301, 8_000_000, OptionLeg::Ce);
            bse_row.segment = EXCHANGE_SEGMENT_BSE_FNO;
            bse_row.updated_ist_ns = Some(minute * NS);

            let mut eq_row = blank_row(401, 130_000, OptionLeg::Ce);
            eq_row.segment = EXCHANGE_SEGMENT_BSE_EQ;
            eq_row.updated_ist_ns = Some(minute * NS);

            let group = |u: &str, seg: u8, rows: std::ops::Range<usize>| ChainGroup {
                underlying: Arc::from(u),
                underlying_key: Some((13, seg)),
                option_segment: seg,
                kind: DerivativeKind::Stock,
                expiry_ymd: 20_261_229,
                ends_ist_secs: Ok(minute + 1_000),
                spot_paise: Some(600_000),
                spot_trade_ist_secs: Some(minute + 58),
                at_the_money_paise: Err(Unknown::NoSpot),
                strikes_listed: 1,
                contracts_listed: 1,
                contracts_watched: 1,
                pcr: Pcr::default(),
                history: Arc::from([]),
                rows,
            };

            ChainSnapshot {
                minute_ist_secs: minute,
                built_ist_ns: (minute + 62) * NS,
                since_ist_ns: None,
                packets_missed: 0,
                unplaced: 0,
                old_after_secs: 5,
                groups: vec![
                    group("NIFTY", EXCHANGE_SEGMENT_NSE_FNO, 0..1),
                    group("CRUDEOIL", EXCHANGE_SEGMENT_MCX_COMM, 1..2),
                    group("SENSEX", EXCHANGE_SEGMENT_BSE_FNO, 2..3),
                    group("EQUITY", EXCHANGE_SEGMENT_BSE_EQ, 3..4),
                ],
                rows: vec![nse_row, mcx_row, bse_row, eq_row],
            }
        };

        let segs_at = |day: NaiveDate, h: i64, m: i64| -> Vec<&'static str> {
            let minute = date_ist_day(day) * SECS_PER_DAY + h * 3_600 + m * 60;
            let snap = mixed_picture(minute);
            rows_of(&snap, 0.07).map(|r| r.segment).collect()
        };

        // Winter day (2026-12-24): MCX [09:00, 23:55), NSE & BSE_FNO [09:15, 15:45),
        // equity and unknown segments always refused.
        let winter = NaiveDate::from_ymd_opt(2026, 12, 24).expect("winter");
        assert!(segs_at(winter, 8, 59).is_empty());
        assert_eq!(segs_at(winter, 9, 0), vec!["MCX_COMM"]);
        assert_eq!(segs_at(winter, 9, 14), vec!["MCX_COMM"]);
        assert_eq!(
            segs_at(winter, 9, 15),
            vec!["NSE_FNO", "MCX_COMM", "BSE_FNO"]
        );
        assert_eq!(
            segs_at(winter, 15, 44),
            vec!["NSE_FNO", "MCX_COMM", "BSE_FNO"]
        );
        assert_eq!(segs_at(winter, 15, 45), vec!["MCX_COMM"]);
        assert_eq!(segs_at(winter, 22, 0), vec!["MCX_COMM"]);
        assert_eq!(segs_at(winter, 23, 54), vec!["MCX_COMM"]);
        assert!(segs_at(winter, 23, 55).is_empty());

        let ten_am = date_ist_day(winter) * SECS_PER_DAY + 10 * 3_600;
        let ten_am_ns = ten_am * NS;
        assert!(group_window_open(
            EXCHANGE_SEGMENT_BSE_FNO,
            ten_am,
            ten_am_ns,
            true
        ));
        assert!(!group_window_open(
            EXCHANGE_SEGMENT_BSE_EQ,
            ten_am,
            ten_am_ns,
            true
        ));
        assert!(!group_window_open(99, ten_am, ten_am_ns, true));

        // Summer day (2026-07-15, US DST): MCX closes at 23:30 IST.
        let summer = NaiveDate::from_ymd_opt(2026, 7, 15).expect("summer");
        assert_eq!(segs_at(summer, 23, 29), vec!["MCX_COMM"]);
        assert!(segs_at(summer, 23, 30).is_empty());
    }

    #[test]
    fn test_wave56_mcx_weekend_fullday_clamps_to_1545_ist_and_weekday_evening_stays_open() {
        use chrono::NaiveDate;
        use tickvault_storage::ltt_correction::date_ist_day;

        let open_at = |day: NaiveDate, h: i64, m: i64, day_ok: bool| -> bool {
            let minute = date_ist_day(day) * SECS_PER_DAY + h * 3_600 + m * 60;
            group_window_open(EXCHANGE_SEGMENT_MCX_COMM, minute, minute * NS, day_ok)
        };

        // Weekend FullDay (e.g. Union Budget Saturday 2027-02-06 and Sunday 2027-02-07):
        // MCX is open 09:00..15:45 IST and clamped closed at 15:45 / evening.
        for weekend in [
            NaiveDate::from_ymd_opt(2027, 2, 6).expect("Saturday"),
            NaiveDate::from_ymd_opt(2027, 2, 7).expect("Sunday"),
        ] {
            assert!(!open_at(weekend, 8, 59, true), "{weekend} 08:59");
            assert!(open_at(weekend, 9, 0, true), "{weekend} 09:00");
            assert!(open_at(weekend, 15, 44, true), "{weekend} 15:44");
            assert!(!open_at(weekend, 15, 45, true), "{weekend} 15:45 clamped");
            assert!(!open_at(weekend, 20, 0, true), "{weekend} 20:00 clamped");
            assert!(!open_at(weekend, 23, 54, true), "{weekend} 23:54 clamped");
            assert!(!open_at(weekend, 10, 0, false), "{weekend} day_ok=false");
        }

        // Weekday MCX evening stays open until winter 23:55 / summer 23:30 IST.
        let weekday_winter = NaiveDate::from_ymd_opt(2026, 12, 24).expect("Thursday");
        assert!(open_at(weekday_winter, 15, 45, true));
        assert!(open_at(weekday_winter, 20, 0, true));
        assert!(open_at(weekday_winter, 23, 54, true));
        assert!(!open_at(weekday_winter, 23, 55, true));

        let weekday_summer = NaiveDate::from_ymd_opt(2026, 7, 15).expect("Wednesday");
        assert!(open_at(weekday_summer, 20, 0, true));
        assert!(open_at(weekday_summer, 23, 29, true));
        assert!(!open_at(weekday_summer, 23, 30, true));
    }

    #[test]
    fn test_wave56_persistent_option_greeks_writer_reused_across_minutes_and_reset_on_error() {
        use std::io::{Read, Write};
        use std::net::{TcpListener, TcpStream};
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let fail_writes = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let write_reqs = Arc::new(AtomicUsize::new(0));
        let fail_srv = Arc::clone(&fail_writes);
        let stop_srv = Arc::clone(&stop);
        let reqs_srv = Arc::clone(&write_reqs);

        let server = std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stop_srv.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(mut stream) = stream else { continue };
                stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
                let mut got = Vec::new();
                let mut buf = [0u8; 4096];
                let mut is_write = false;
                while let Ok(n) = stream.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    got.extend_from_slice(&buf[..n]);
                    let Some(end) = got.windows(4).position(|w| w == b"\r\n\r\n") else {
                        continue;
                    };
                    let head = String::from_utf8_lossy(&got[..end]).to_ascii_lowercase();
                    is_write = head.starts_with("post ");
                    let len: usize = head
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:"))
                        .and_then(|n| n.trim().parse().ok())
                        .unwrap_or(0);
                    if got.len() >= end + 4 + len {
                        break;
                    }
                }
                if is_write {
                    reqs_srv.fetch_add(1, Ordering::SeqCst);
                }
                let status = if is_write && fail_srv.load(Ordering::SeqCst) {
                    "400 Bad Request"
                } else {
                    "200 OK"
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
                );
                stream.write_all(resp.as_bytes()).ok();
            }
        });

        let config = QuestDbConfig {
            host: "127.0.0.1".to_owned(),
            http_port: addr.port(),
            pg_port: 1,
            ilp_port: 1,
        };
        let mut ready = false;
        let mut writer = None;
        let mut builds = 0usize;

        // Minute 1: ensures table, builds writer once, writes 1 row, keeps writer alive.
        let m1 = write_with_factory(
            &mut ready,
            &mut writer,
            &config,
            0.10,
            &picture(ten()),
            |cfg| {
                builds += 1;
                OptionGreeksWriter::new(cfg)
            },
        )
        .expect("minute 1 written");
        assert_eq!(m1, 1);
        assert!(ready);
        assert!(writer.is_some());
        assert_eq!(builds, 1);

        // Minute 2: reuses the SAME OptionGreeksWriter without rebuilding.
        let m2 = write_with_factory(
            &mut ready,
            &mut writer,
            &config,
            0.10,
            &picture(ten() + 60),
            |cfg| {
                builds += 1;
                OptionGreeksWriter::new(cfg)
            },
        )
        .expect("minute 2 written");
        assert_eq!(m2, 1);
        assert!(writer.is_some());
        assert_eq!(builds, 1, "happy-path minute 2 must reuse existing writer");

        // Minute 3: write error drops the writer back to None so the next retry reconnects fresh.
        fail_writes.store(true, Ordering::SeqCst);
        let err = write_with_factory(
            &mut ready,
            &mut writer,
            &config,
            0.10,
            &picture(ten() + 120),
            |cfg| {
                builds += 1;
                OptionGreeksWriter::new(cfg)
            },
        )
        .expect_err("minute 3 refused");
        assert!(format!("{err:#}").contains("1 rows not written"), "{err:#}");
        assert!(writer.is_none(), "write error must reset writer to None");
        assert_eq!(builds, 1);

        // Minute 4: after error reset, rebuilds fresh writer and succeeds.
        fail_writes.store(false, Ordering::SeqCst);
        let m4 = write_with_factory(
            &mut ready,
            &mut writer,
            &config,
            0.10,
            &picture(ten() + 180),
            |cfg| {
                builds += 1;
                OptionGreeksWriter::new(cfg)
            },
        )
        .expect("minute 4 recovered");
        assert_eq!(m4, 1);
        assert!(writer.is_some());
        assert_eq!(builds, 2, "retry after write error must build fresh writer");

        // Minute 5: reuses the rebuilt writer across subsequent minutes.
        let m5 = write_with_factory(
            &mut ready,
            &mut writer,
            &config,
            0.10,
            &picture(ten() + 240),
            |cfg| {
                builds += 1;
                OptionGreeksWriter::new(cfg)
            },
        )
        .expect("minute 5 reused rebuilt writer");
        assert_eq!(m5, 1);
        assert!(writer.is_some());
        assert_eq!(builds, 2);

        stop.store(true, Ordering::SeqCst);
        TcpStream::connect(addr).ok();
        server.join().expect("mock server joined");
        assert_eq!(write_reqs.load(Ordering::SeqCst), 5);
    }

    #[test]
    fn test_wave56_write_rows_with_flushes_on_chunk_boundary_and_skips_empty_minute() {
        use std::io::{Read, Write};
        use std::net::{TcpListener, TcpStream};
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicBool, Ordering};

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let stop = Arc::new(AtomicBool::new(false));
        let post_line_counts = Arc::new(Mutex::new(Vec::<usize>::new()));
        let stop_srv = Arc::clone(&stop);
        let counts_srv = Arc::clone(&post_line_counts);

        let server = std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stop_srv.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(mut stream) = stream else { continue };
                stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
                let mut got = Vec::new();
                let mut buf = [0u8; 65_536];
                let mut header_end = None;
                let mut content_len = 0usize;
                let mut is_write = false;
                while let Ok(n) = stream.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    got.extend_from_slice(&buf[..n]);
                    if header_end.is_none()
                        && let Some(end) = got.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        let head = String::from_utf8_lossy(&got[..end]).to_ascii_lowercase();
                        is_write = head.starts_with("post ");
                        content_len = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .and_then(|v| v.trim().parse().ok())
                            .unwrap_or(0);
                        header_end = Some(end);
                    }
                    if let Some(end) = header_end
                        && got.len() >= end + 4 + content_len
                    {
                        if is_write {
                            let body = &got[end + 4..end + 4 + content_len];
                            let lines = body.iter().filter(|&&b| b == b'\n').count();
                            counts_srv.lock().expect("counts lock").push(lines);
                        }
                        break;
                    }
                }
                let resp = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
                stream.write_all(resp.as_bytes()).ok();
            }
        });

        let config = QuestDbConfig {
            host: "127.0.0.1".to_owned(),
            http_port: addr.port(),
            pg_port: 1,
            ilp_port: 1,
        };
        let mut ready = true;
        let mut writer = None;
        let mut builds = 0usize;

        // 1. 0-row off-hours minute must skip make_writer and perform zero HTTP POSTs.
        let empty = picture(ten() + 9 * 3_600);
        let written_empty =
            write_with_factory(&mut ready, &mut writer, &config, 0.10, &empty, |cfg| {
                builds += 1;
                OptionGreeksWriter::new(cfg)
            })
            .expect("0-row minute succeeds without writer");
        assert_eq!(written_empty, 0);
        assert_eq!(
            builds, 0,
            "0-row minute must not construct OptionGreeksWriter"
        );
        assert!(writer.is_none());

        // 2. OPTION_GREEKS_ROWS_PER_FLUSH + 1 rows must trigger 2 bounded POSTs: [8192, 1].
        let total = OPTION_GREEKS_ROWS_PER_FLUSH + 1;
        let minute = ten();
        let rows: Vec<ChainRow> = (0..total)
            .map(|i| ChainRow {
                updated_ist_ns: Some(minute * NS),
                spot_then_paise: Some(2_453_640),
                steps_from_money: Some(0),
                greeks: Err(Unknown::NoUsablePrice),
                ..blank_row(100_000 + i as u64, 2_455_000, OptionLeg::Ce)
            })
            .collect();
        let big = ChainSnapshot {
            minute_ist_secs: minute,
            built_ist_ns: (minute + 62) * NS,
            since_ist_ns: None,
            packets_missed: 0,
            unplaced: 0,
            old_after_secs: 5,
            groups: vec![ChainGroup {
                underlying: Arc::from("NIFTY"),
                underlying_key: Some((13, 0)),
                option_segment: EXCHANGE_SEGMENT_NSE_FNO,
                kind: DerivativeKind::Index,
                expiry_ymd: 20_261_229,
                ends_ist_secs: Ok(minute + 1_000),
                spot_paise: Some(2_453_640),
                spot_trade_ist_secs: Some(minute + 58),
                at_the_money_paise: Err(Unknown::NoSpot),
                strikes_listed: total as u32,
                contracts_listed: total as u32,
                contracts_watched: total as u32,
                pcr: Pcr::default(),
                history: Arc::from([]),
                rows: 0..total,
            }],
            rows,
        };
        let written_big = write_with_factory(&mut ready, &mut writer, &config, 0.10, &big, |cfg| {
            builds += 1;
            OptionGreeksWriter::new(cfg)
        })
        .expect("chunked minute written");
        assert_eq!(written_big, total);
        assert_eq!(builds, 1);
        assert!(writer.is_some());

        stop.store(true, Ordering::SeqCst);
        TcpStream::connect(addr).ok();
        server.join().expect("mock server joined");
        assert_eq!(
            *post_line_counts.lock().expect("counts lock"),
            vec![OPTION_GREEKS_ROWS_PER_FLUSH, 1]
        );
    }
}
