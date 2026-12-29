//! Saves the put/call numbers, one row an underlying and expiry a minute, in
//! `option_pcr_1m`.
//!
//! Its own task: it reads the published picture (one lock-free load every
//! [`LOOK_SECS`]) and writes once a new minute is there, so a slow database
//! never holds the chain's thread or a price. Only minutes of the session are
//! saved, 09:15 to 15:45 IST (the published hours of a Muhurat day), so the
//! day's last row is there before the daily export starts.
//!
//! The table is made as soon as the task starts, not at the first row. While
//! the database is away the rows wait in memory, a day of them at most, are
//! tried again every [`RETRY_SECS`], after the close too, and go out together
//! when it is back. A restart in that time loses them; they can be worked out
//! again from `candles_1m`. A row that could not wait is counted as given up.
//!
//! After a restart the first picture is of a minute this process did not hear.
//! It is not saved: the row the process before it wrote is the whole one.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tickvault_common::config::{ApplicationConfig, QuestDbConfig};
use tickvault_common::constants::{
    EXCHANGE_SEGMENT_BSE_FNO, EXCHANGE_SEGMENT_MCX_COMM, EXCHANGE_SEGMENT_NSE_FNO,
    MCX_OPEN_SECS_OF_DAY_IST, TICK_PERSIST_END_SECS_OF_DAY_IST,
};
use tickvault_common::error_code::ErrorCode;
use tickvault_common::option_chain::{ChainSnapshot, latest_option_chain};
use tickvault_common::session_window::mcx_close_secs_of_day_ist;
use tickvault_common::trading_calendar::TradingCalendar;
use tickvault_storage::ilp_overflow::{count_given_up_rows, register_given_up_rows};
use tickvault_storage::ltt_correction::ist_day_date;
use tickvault_storage::option_pcr_persistence::{
    OPTION_PCR_1M_TABLE, OptionPcrWriter, ensure_option_pcr_1m_table,
};
use tracing::{error, info};

use crate::contract_quality::evening::session_of;
use crate::option_chain::{NANOS_PER_SEC, SECS_PER_DAY};

const LOOK_SECS: u64 = 5;
/// How long after a try that left something to do comes the next one.
const RETRY_SECS: u64 = 60;
const RETRY_EVERY: Duration = Duration::from_secs(RETRY_SECS);

/// Whether the minute starting at `minute_ist_secs` belongs in the table for
/// NSE/BSE F&O (`09:15..15:45 IST`, or Muhurat/special session hours). Pure.
#[must_use]
pub fn is_saved(calendar: &TradingCalendar, minute_ist_secs: i64) -> bool {
    let Some(date) = ist_day_date(minute_ist_secs.div_euclid(SECS_PER_DAY)) else {
        return false;
    };
    let sod = minute_ist_secs.rem_euclid(SECS_PER_DAY);
    if let Ok(sod_u32) = u32::try_from(sod)
        && calendar
            .special_window_in_force(date, sod_u32)
            .is_some_and(|(s, e)| (s..e).contains(&sod_u32))
    {
        return true;
    }
    if calendar.own_session_secs(date).is_some() {
        return false;
    }
    let Some(session) = session_of(calendar, date) else {
        return false;
    };
    (i64::from(session.open())..i64::from(TICK_PERSIST_END_SECS_OF_DAY_IST)).contains(&sod)
}

/// Segment-aware version of [`is_saved`]: `NSE_FNO` and `BSE_FNO` keep
/// `09:15..15:45 IST` (or Muhurat/special windows), `MCX_COMM` runs `09:00`
/// through `mcx_close_secs_of_day_ist` (`23:30` summer / `23:55` winter IST)
/// on weekdays, `09:00..15:45 IST` on weekend `FullDay` sessions (e.g. Union
/// Budget Saturday), or Muhurat/special windows; all other segments are
/// refused. Pure.
#[must_use]
pub fn is_saved_for_segment(calendar: &TradingCalendar, segment: u8, minute_ist_secs: i64) -> bool {
    match segment {
        EXCHANGE_SEGMENT_NSE_FNO | EXCHANGE_SEGMENT_BSE_FNO => is_saved(calendar, minute_ist_secs),
        EXCHANGE_SEGMENT_MCX_COMM => {
            let Some(date) = ist_day_date(minute_ist_secs.div_euclid(SECS_PER_DAY)) else {
                return false;
            };
            let sod = minute_ist_secs.rem_euclid(SECS_PER_DAY);
            if let Ok(sod_u32) = u32::try_from(sod)
                && calendar
                    .special_window_in_force(date, sod_u32)
                    .is_some_and(|(s, e)| (s..e).contains(&sod_u32))
            {
                return true;
            }
            if calendar.own_session_secs(date).is_some() {
                return false;
            }
            if !calendar.is_trading_day(date) {
                return false;
            }
            let close = if tickvault_common::market_hours::is_weekend_date(date) {
                TICK_PERSIST_END_SECS_OF_DAY_IST
            } else {
                mcx_close_secs_of_day_ist(date)
            };
            (i64::from(MCX_OPEN_SECS_OF_DAY_IST)..i64::from(close)).contains(&sod)
        }
        _ => false,
    }
}

/// Keeps only the groups whose segment is open at `picture.minute_ist_secs`.
/// Returns the original `Arc` untouched when every group is open (zero copy),
/// or `None` when none are. Pure.
fn filter_saved_picture(
    calendar: &TradingCalendar,
    picture: Arc<ChainSnapshot>,
) -> Option<Arc<ChainSnapshot>> {
    let keep_count = picture
        .groups
        .iter()
        .filter(|g| is_saved_for_segment(calendar, g.option_segment, picture.minute_ist_secs))
        .count();
    if keep_count == 0 {
        return None;
    }
    if keep_count == picture.groups.len() {
        return Some(picture);
    }
    let groups = picture
        .groups
        .iter()
        .filter(|g| is_saved_for_segment(calendar, g.option_segment, picture.minute_ist_secs))
        .cloned()
        .collect();
    Some(Arc::new(ChainSnapshot {
        minute_ist_secs: picture.minute_ist_secs,
        built_ist_ns: picture.built_ist_ns,
        since_ist_ns: picture.since_ist_ns,
        packets_missed: picture.packets_missed,
        unplaced: picture.unplaced,
        old_after_secs: picture.old_after_secs,
        groups,
        rows: Vec::new(),
    }))
}

/// Whether this process was listening before the picture's minute ended. Pure.
fn was_heard(picture: &ChainSnapshot) -> bool {
    let end = picture
        .minute_ist_secs
        .saturating_add(60)
        .saturating_mul(NANOS_PER_SEC);
    picture.since_ist_ns.is_some_and(|since| since < end)
}

/// What the task carries from one minute to the next.
struct Saver {
    /// `None` while a write is under way, or when the address is unusable.
    writer: Option<OptionPcrWriter>,
    /// The table is there with its key.
    ready: bool,
    last_minute: Option<i64>,
    /// When the last try began.
    tried_at: Option<Instant>,
    /// The database is away, and that was said.
    away: bool,
}

impl Saver {
    const fn new(writer: Option<OptionPcrWriter>) -> Self {
        Self {
            writer,
            ready: false,
            last_minute: None,
            tried_at: None,
            away: false,
        }
    }

    /// Whether `picture` is a minute not seen before with at least one group
    /// whose segment is open and belongs in the table.
    fn takes(&mut self, calendar: &TradingCalendar, picture: &ChainSnapshot) -> bool {
        let new = self.last_minute != Some(picture.minute_ist_secs);
        self.last_minute = Some(picture.minute_ist_secs);
        new && was_heard(picture)
            && picture
                .groups
                .iter()
                .any(|g| is_saved_for_segment(calendar, g.option_segment, picture.minute_ist_secs))
    }

    /// Whether the table or some rows still wait and the last try is long ago.
    fn retry_is_due(&self, now: Instant) -> bool {
        let waiting = !self.ready || self.writer.as_ref().is_none_or(|w| w.pending() > 0);
        waiting
            && self
                .tried_at
                .is_none_or(|at| now.saturating_duration_since(at) >= RETRY_EVERY)
    }

    /// Adds `picture`'s rows, when there is one, and sends everything that
    /// waits.
    async fn save(&mut self, questdb: &QuestDbConfig, picture: Option<Arc<ChainSnapshot>>) {
        self.tried_at = Some(Instant::now());
        let outcome = self.try_save(questdb, picture).await;
        let waiting = self.writer.as_ref().map_or(0, OptionPcrWriter::pending);
        match outcome {
            Ok(()) if self.away => {
                self.away = false;
                info!("put/call table: the database is back and the waiting rows are saved");
            }
            Err(err) if !self.away => {
                self.away = true;
                error!(
                    code = ErrorCode::StorageGap03AuditWriteFailed.code_str(),
                    stage = "option_pcr_1m",
                    ?err,
                    waiting,
                    "put/call table: the database did not take it. The page still shows every \
                     minute; the rows wait in memory and are tried again each minute"
                );
            }
            Ok(()) | Err(_) => {}
        }
    }

    async fn try_save(
        &mut self,
        questdb: &QuestDbConfig,
        picture: Option<Arc<ChainSnapshot>>,
    ) -> anyhow::Result<()> {
        let offered = picture.as_ref().map_or(0, |p| p.groups.len());
        let Some(mut writer) = self.writer.take() else {
            count_given_up_rows(OPTION_PCR_1M_TABLE, offered);
            anyhow::bail!("there is no writer");
        };
        let all = writer.pending().saturating_add(offered);
        let added = picture.map_or(Ok(()), |p| writer.append_picture(&p));
        // The rows the writer would not take; each one it took waits in it.
        count_given_up_rows(OPTION_PCR_1M_TABLE, all.saturating_sub(writer.pending()));
        let table = if self.ready {
            Ok(())
        } else {
            ensure_option_pcr_1m_table(questdb).await
        };
        if table.is_err() {
            // Rows sent now could make the table without its key.
            self.writer = Some(writer);
            return table;
        }
        self.ready = true;
        // The send blocks for as long as the database takes.
        let pending_before_flush = writer.pending();
        match tokio::task::spawn_blocking(move || {
            let sent = writer.flush();
            (writer, sent)
        })
        .await
        {
            Ok((writer, sent)) => {
                self.writer = Some(writer);
                sent.and(added)
            }
            Err(join_err) => {
                self.recover_after_join_error(questdb, pending_before_flush);
                Err(anyhow::anyhow!(
                    "option_pcr_1m flush task failed: {join_err}"
                ))
            }
        }
    }

    fn recover_after_join_error(&mut self, questdb: &QuestDbConfig, lost_pending: usize) {
        count_given_up_rows(OPTION_PCR_1M_TABLE, lost_pending);
        self.writer = OptionPcrWriter::new(questdb).ok();
    }
}

async fn run(config: Arc<ApplicationConfig>, calendar: Arc<TradingCalendar>) {
    let writer = match OptionPcrWriter::new(&config.questdb) {
        Ok(writer) => Some(writer),
        Err(err) => {
            error!(
                code = ErrorCode::StorageGap03AuditWriteFailed.code_str(),
                stage = "option_pcr_1m_address",
                ?err,
                "put/call table: the database address cannot be used, so nothing is saved today"
            );
            None
        }
    };
    register_given_up_rows(OPTION_PCR_1M_TABLE);
    let mut saver = Saver::new(writer);
    // With no writer every minute is counted as given up, and it was just said.
    saver.away = saver.writer.is_none();
    loop {
        tokio::time::sleep(Duration::from_secs(LOOK_SECS)).await;
        let picture = latest_option_chain()
            .filter(|p| saver.takes(&calendar, p))
            .and_then(|p| filter_saved_picture(&calendar, p));
        if picture.is_some() || saver.retry_is_due(Instant::now()) {
            saver.save(&config.questdb, picture).await;
        }
    }
}

/// Starts the saver, once.
// TEST-EXEMPT: one spawned loop around `Saver`, which is tested; its call is pinned by tests/ensure_ddl_boot_wiring_guard.rs.
pub fn spawn(config: &Arc<ApplicationConfig>, calendar: &Arc<TradingCalendar>) {
    tokio::spawn(run(Arc::clone(config), Arc::clone(calendar)));
}

#[cfg(test)]
mod tests {
    use super::super::tests::group;
    use super::*;
    use crate::contract_facts::tests::calendar;
    use crate::option_chain::fixture::ten;

    fn picture(minute_ist_secs: i64) -> ChainSnapshot {
        ChainSnapshot {
            minute_ist_secs,
            built_ist_ns: 0,
            since_ist_ns: Some((minute_ist_secs + 59) * NANOS_PER_SEC),
            packets_missed: 0,
            unplaced: 0,
            old_after_secs: 5,
            groups: vec![group("NIFTY", 20_261_229, 120)],
            rows: Vec::new(),
        }
    }

    #[test]
    fn test_is_saved_takes_the_session_minutes_only() {
        let c = calendar();
        let day = ten() - 36_000;
        let at = |h: i64, m: i64| is_saved(&c, day + h * 3_600 + m * 60);
        assert!(!at(9, 14));
        assert!(at(9, 15));
        assert!(at(15, 44));
        assert!(!at(15, 45));
        // 25 December 2026 is a holiday, 26 December a Saturday.
        assert!(!at(24 + 10, 0));
        assert!(!at(48 + 10, 0));
        // The Muhurat day of 8 November 2026, by its published hours.
        let muhurat = chrono::NaiveDate::from_ymd_opt(2026, 11, 8).expect("a date");
        let (open, close) = c.muhurat_session_secs(muhurat).expect("published");
        let start = tickvault_storage::ltt_correction::date_ist_day(muhurat) * SECS_PER_DAY;
        assert!(!is_saved(&c, start + i64::from(open) - 60));
        assert!(is_saved(&c, start + i64::from(open)));
        assert!(!is_saved(&c, start + i64::from(close)));
    }

    #[test]
    fn test_takes_each_session_minute_once() {
        let c = calendar();
        let mut s = Saver::new(None);
        assert!(s.takes(&c, &picture(ten())));
        assert!(!s.takes(&c, &picture(ten())), "the same picture again");
        assert!(s.takes(&c, &picture(ten() + 60)));
        assert!(
            !s.takes(&c, &picture(ten() + 12 * 3_600)),
            "after the close"
        );
    }

    /// A restart: the first picture is of a minute the process before this one
    /// saved whole, and must not write over it.
    #[test]
    fn test_takes_no_minute_this_process_did_not_hear() {
        let c = calendar();
        let mut s = Saver::new(None);
        let mut p = picture(ten());
        p.since_ist_ns = None;
        assert!(!s.takes(&c, &p), "no packet yet");
        p.minute_ist_secs += 60;
        p.since_ist_ns = Some((ten() + 120) * NANOS_PER_SEC);
        assert!(!s.takes(&c, &p), "the first packet came after it");
        p.minute_ist_secs += 60;
        assert!(s.takes(&c, &p));
    }

    /// The table is made at the start, and what waits is tried again without a
    /// new picture: the last minute of the day has none after it.
    #[test]
    fn test_retry_is_due_a_minute_after_a_try_that_left_something() {
        let now = Instant::now();
        let mut s = Saver::new(Some(OptionPcrWriter::for_test()));
        assert!(s.retry_is_due(now), "the table is not made yet");
        s.tried_at = Some(now);
        assert!(!s.retry_is_due(now + Duration::from_secs(RETRY_SECS - 1)));
        assert!(s.retry_is_due(now + RETRY_EVERY));
        s.ready = true;
        assert!(!s.retry_is_due(now + RETRY_EVERY), "nothing waits");
        if let Some(writer) = s.writer.as_mut() {
            writer.append_picture(&picture(ten())).expect("appended");
        }
        assert!(s.retry_is_due(now + RETRY_EVERY));
    }

    /// The database is away: the rows wait, it is said once, and nothing is
    /// sent before the table is there with its key.
    #[tokio::test]
    async fn test_save_keeps_the_rows_while_the_database_is_away() {
        let questdb = QuestDbConfig {
            host: "127.0.0.1".to_owned(),
            http_port: 1,
            pg_port: 1,
            ilp_port: 1,
        };
        let mut s = Saver::new(OptionPcrWriter::new(&questdb).ok());
        for n in 1..=2 {
            s.save(&questdb, Some(Arc::new(picture(ten() + n * 60))))
                .await;
            assert!(s.away && !s.ready);
        }
        assert_eq!(s.writer.as_ref().map(OptionPcrWriter::pending), Some(2));
        // The table was there before and only the send fails.
        s.ready = true;
        s.save(&questdb, Some(Arc::new(picture(ten() + 180)))).await;
        assert_eq!(s.writer.as_ref().map(OptionPcrWriter::pending), Some(3));
        s.save(&questdb, None).await;
        assert_eq!(s.writer.as_ref().map(OptionPcrWriter::pending), Some(3));
        let mut none = Saver::new(None);
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        {
            let _here = metrics::set_default_local_recorder(&recorder);
            none.save(&questdb, Some(Arc::new(picture(ten())))).await;
        }
        assert!(none.away, "no writer is said, not a crash");
        let line = "tv_daily_rows_given_up_total{table=\"option_pcr_1m\"} 1";
        assert!(handle.render().lines().any(|l| l == line), "and counted");
    }

    #[test]
    fn test_wave42_option_pcr_saver_recreates_writer_on_join_error() {
        let questdb = QuestDbConfig {
            host: "127.0.0.1".to_owned(),
            http_port: 9000,
            pg_port: 8812,
            ilp_port: 9009,
        };
        let mut saver = Saver::new(None);
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            register_given_up_rows(OPTION_PCR_1M_TABLE);
            saver.recover_after_join_error(&questdb, 4);
        });
        assert!(
            saver.writer.is_some(),
            "writer must be recreated after JoinError instead of remaining permanently None"
        );
        let page = handle.render();
        let expected = "tv_daily_rows_given_up_total{table=\"option_pcr_1m\"} 4";
        assert!(
            page.lines().any(|l| l == expected),
            "lost pending rows must be counted in given_up_rows:\n{page}"
        );
    }

    #[test]
    fn test_wave47_is_saved_for_segment_and_filter_saved_picture() {
        use chrono::NaiveDate;
        use tickvault_common::constants::EXCHANGE_SEGMENT_BSE_EQ;
        use tickvault_storage::ltt_correction::date_ist_day;

        let c = calendar();
        let winter = NaiveDate::from_ymd_opt(2026, 12, 24).expect("winter");
        let summer = NaiveDate::from_ymd_opt(2026, 7, 15).expect("summer");
        let at = |d: NaiveDate, h: i64, m: i64| date_ist_day(d) * SECS_PER_DAY + h * 3_600 + m * 60;

        // Winter MCX: [09:00, 23:55) IST.
        assert!(!is_saved_for_segment(
            &c,
            EXCHANGE_SEGMENT_MCX_COMM,
            at(winter, 8, 59)
        ));
        assert!(is_saved_for_segment(
            &c,
            EXCHANGE_SEGMENT_MCX_COMM,
            at(winter, 9, 0)
        ));
        assert!(is_saved_for_segment(
            &c,
            EXCHANGE_SEGMENT_MCX_COMM,
            at(winter, 22, 0)
        ));
        assert!(is_saved_for_segment(
            &c,
            EXCHANGE_SEGMENT_MCX_COMM,
            at(winter, 23, 54)
        ));
        assert!(!is_saved_for_segment(
            &c,
            EXCHANGE_SEGMENT_MCX_COMM,
            at(winter, 23, 55)
        ));

        // Summer MCX (US DST): [09:00, 23:30) IST.
        assert!(is_saved_for_segment(
            &c,
            EXCHANGE_SEGMENT_MCX_COMM,
            at(summer, 23, 29)
        ));
        assert!(!is_saved_for_segment(
            &c,
            EXCHANGE_SEGMENT_MCX_COMM,
            at(summer, 23, 30)
        ));

        // BSE_FNO matches NSE_FNO ([09:15, 15:45) IST on regular sessions).
        for (h, m, expected) in [
            (9, 14, false),
            (9, 15, true),
            (10, 0, true),
            (15, 44, true),
            (15, 45, false),
            (19, 0, false),
        ] {
            let minute = at(winter, h, m);
            assert_eq!(
                is_saved_for_segment(&c, EXCHANGE_SEGMENT_BSE_FNO, minute),
                expected,
                "BSE_FNO at {h:02}:{m:02}"
            );
            assert_eq!(
                is_saved_for_segment(&c, EXCHANGE_SEGMENT_BSE_FNO, minute),
                is_saved_for_segment(&c, EXCHANGE_SEGMENT_NSE_FNO, minute),
                "BSE_FNO must match NSE_FNO at {h:02}:{m:02}"
            );
        }

        // Equity and unknown segments remain refused.
        assert!(!is_saved_for_segment(
            &c,
            EXCHANGE_SEGMENT_BSE_EQ,
            at(winter, 10, 0)
        ));
        assert!(!is_saved_for_segment(&c, 99, at(winter, 10, 0)));

        // Mixed NSE + MCX + BSE_FNO + BSE_EQ picture:
        // - at 10:00 IST winter -> NSE, MCX, and BSE_FNO survive; BSE_EQ is filtered out.
        // - at 19:00 IST winter -> only MCX group survives.
        let mut mcx_group = group("CRUDEOIL", 20_261_229, 110);
        mcx_group.option_segment = EXCHANGE_SEGMENT_MCX_COMM;
        let mut bse_group = group("SENSEX", 20_261_229, 90);
        bse_group.option_segment = EXCHANGE_SEGMENT_BSE_FNO;
        let mut eq_group = group("EQUITY", 20_261_229, 50);
        eq_group.option_segment = EXCHANGE_SEGMENT_BSE_EQ;

        let daytime = Arc::new(ChainSnapshot {
            minute_ist_secs: at(winter, 10, 0),
            built_ist_ns: 0,
            since_ist_ns: Some((at(winter, 10, 0) + 10) * NANOS_PER_SEC),
            packets_missed: 0,
            unplaced: 0,
            old_after_secs: 5,
            groups: vec![
                group("NIFTY", 20_261_229, 120),
                mcx_group.clone(),
                bse_group.clone(),
                eq_group.clone(),
            ],
            rows: Vec::new(),
        });
        let filtered_day = filter_saved_picture(&c, daytime).expect("daytime groups saved");
        let kept_segs: Vec<u8> = filtered_day
            .groups
            .iter()
            .map(|g| g.option_segment)
            .collect();
        assert_eq!(
            kept_segs,
            vec![
                EXCHANGE_SEGMENT_NSE_FNO,
                EXCHANGE_SEGMENT_MCX_COMM,
                EXCHANGE_SEGMENT_BSE_FNO,
            ]
        );

        let mixed = Arc::new(ChainSnapshot {
            minute_ist_secs: at(winter, 19, 0),
            built_ist_ns: 0,
            since_ist_ns: Some((at(winter, 19, 0) + 10) * NANOS_PER_SEC),
            packets_missed: 0,
            unplaced: 0,
            old_after_secs: 5,
            groups: vec![
                group("NIFTY", 20_261_229, 120),
                mcx_group,
                bse_group,
                eq_group,
            ],
            rows: Vec::new(),
        });
        let mut saver = Saver::new(None);
        assert!(saver.takes(&c, &mixed));
        let filtered = filter_saved_picture(&c, Arc::clone(&mixed)).expect("MCX group saved");
        assert_eq!(filtered.groups.len(), 1);
        assert_eq!(&*filtered.groups[0].underlying, "CRUDEOIL");
        assert_eq!(filtered.groups[0].option_segment, EXCHANGE_SEGMENT_MCX_COMM);

        // After MCX close (23:55 IST winter): Saver::takes and filter_saved_picture both refuse.
        let mut after_close = (*mixed).clone();
        after_close.minute_ist_secs = at(winter, 23, 55);
        after_close.since_ist_ns = Some((at(winter, 23, 55) + 10) * NANOS_PER_SEC);
        assert!(!saver.takes(&c, &after_close));
        assert!(filter_saved_picture(&c, Arc::new(after_close)).is_none());
    }
}
