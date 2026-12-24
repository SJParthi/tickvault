//! Loads the day's price limits, once, and says what is missing.
//!
//! A task of its own, off the price path. On a session day it looks once a
//! minute for three files (three `stat`s) and loads them when one is new:
//! NSE's contract file of the previous session, Dhan's contract file of today,
//! and today's surveillance list. Loading is O(rows), on a blocking thread. A
//! file that arrives late is used from then on; a process started mid-day reads
//! what is on disk at once.
//!
//! Log only: no page, no alarm, no metric.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use chrono::NaiveDate;
use tickvault_common::price_bands_config::PriceBandsConfig;
use tickvault_common::trading_calendar::TradingCalendar;
use tickvault_storage::gz_text::read_gz_text;
use tickvault_storage::ltt_correction::ist_day_date;
use tickvault_trading::brutex_host::price_limits::ContractBand;
use tokio::task::JoinHandle;
use tracing::{info, warn};

use super::nse_file::{match_bands, nse_file_name, parse_nse_contract_file};
use super::stock_watch::{read_stock_watch, watch_stamp};
use super::{DATA_DIR, DayLimits, Key, PriceBandGate, default_gate};
use crate::dhan_contract_universe::{ContractRow, contract_artifact_path, read_contract_artifact};

/// Between looks.
const LOOK_EVERY_SECS: u64 = 60;
/// 08:55 IST: what is still missing then is said once.
const SAY_MISSING_FROM_SECS_OF_DAY_IST: i64 = 8 * 3_600 + 55 * 60;
/// The longest run of days without a session looked back over.
const PREVIOUS_SESSION_MAX_DAYS: usize = 15;
/// NSE's file unzipped; far above its size, only a stop for a wrong file.
const MAX_FILE_BYTES: u64 = 256 * 1024 * 1024;
const SECS_PER_DAY: i64 = 86_400;

/// `(length, modified)`: enough to see a new file.
pub(super) type FileStamp = (u64, Option<SystemTime>);

pub(super) fn stamp_of(path: &Path) -> Option<FileStamp> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.len(), meta.modified().ok()))
}

/// The three files as last seen; `None` = not there.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Stamps {
    day: i64,
    nse: Option<FileStamp>,
    contracts: Option<FileStamp>,
    watch: Option<FileStamp>,
}

/// What one load found.
#[derive(Debug, Default)]
pub struct LoadReport {
    /// Why there are no bands.
    pub band_problem: Option<String>,
    pub sha256: String,
    pub option_rows: usize,
    pub skipped_rows: usize,
    /// Live NSE options in Dhan's file, and how many got a band.
    pub contracts: usize,
    pub with_band: usize,
    /// The first few without one, and how many underlyings have any.
    pub missing: Vec<String>,
    pub missing_underlyings: usize,
    /// Whether the day's surveillance list was there.
    pub watched: bool,
}

/// The session before `day`, a Muhurat session included (NSE issues a file
/// after it too). `None` when none is found within
/// [`PREVIOUS_SESSION_MAX_DAYS`] days.
#[must_use]
pub fn previous_session(calendar: &TradingCalendar, day: NaiveDate) -> Option<NaiveDate> {
    std::iter::successors(day.pred_opt(), |d| d.pred_opt())
        .take(PREVIOUS_SESSION_MAX_DAYS)
        .find(|d| calendar.is_session_day(*d))
}

type Bands = HashMap<Key, ContractBand, ahash::RandomState>;

/// The bands, or why there are none; the counts go into `report`.
fn load_bands(
    nse_path: Option<&Path>,
    rows: Option<&[ContractRow]>,
    today_ymd: u32,
    report: &mut LoadReport,
) -> Result<Bands, String> {
    let path = nse_path.ok_or("no earlier session in the calendar")?;
    if !path.exists() {
        return Err(format!("{} is not there", path.display()));
    }
    let rows = rows.ok_or("today's Dhan contract file is not there")?;
    let file = read_gz_text(path, MAX_FILE_BYTES).map_err(|e| format!("{e:#}"))?;
    report.sha256 = file.sha256;
    let parsed = parse_nse_contract_file(&file.text)?;
    report.option_rows = parsed.options;
    report.skipped_rows = parsed.skipped;
    let matched = match_bands(&parsed, rows, today_ymd);
    report.contracts = matched.wanted;
    report.with_band = matched.bands.len();
    report.missing = matched.missing;
    report.missing_underlyings = matched.missing_underlyings.len();
    if matched.bands.is_empty() {
        return Err("no contract of today is in it".to_owned());
    }
    Ok(matched.bands)
}

/// Loads one day. `nse_path` is the previous session's file; `rows` is Dhan's
/// contract file of the day. O(rows), cold.
#[must_use]
pub fn load_day(
    dir: &Path,
    nse_path: Option<&Path>,
    rows: Option<&[ContractRow]>,
    day: i64,
    date: NaiveDate,
) -> (DayLimits, LoadReport) {
    let mut report = LoadReport::default();
    let watched = read_stock_watch(dir, &date.format("%Y-%m-%d").to_string());
    report.watched = watched.is_some();
    let today_ymd = date
        .format("%Y%m%d")
        .to_string()
        .parse()
        .unwrap_or(u32::MAX);
    let bands = load_bands(nse_path, rows, today_ymd, &mut report);
    let bands = match bands {
        Ok(b) => Some(b),
        Err(problem) => {
            report.band_problem = Some(problem);
            None
        }
    };
    (
        DayLimits {
            day,
            bands,
            watched,
        },
        report,
    )
}

/// One look: `None` when nothing changed since `seen`.
fn look(seen: &Stamps, day: i64, date: NaiveDate, previous: Option<NaiveDate>) -> Option<Look> {
    let dir = Path::new(DATA_DIR);
    let iso = date.format("%Y-%m-%d").to_string();
    let nse_path: Option<PathBuf> = previous.map(|p| dir.join(nse_file_name(p)));
    let stamps = Stamps {
        day,
        nse: nse_path.as_deref().and_then(stamp_of),
        contracts: stamp_of(&contract_artifact_path(&iso)),
        watch: watch_stamp(dir),
    };
    if stamps == *seen {
        return None;
    }
    // Without NSE's file there is nothing to match, so Dhan's (about 120,000
    // rows) is not parsed for it.
    let rows = stamps
        .nse
        .and(stamps.contracts)
        .and_then(|_| read_contract_artifact(&iso).ok());
    let (limits, report) = load_day(
        dir,
        nse_path.as_deref(),
        rows.as_deref().map(Vec::as_slice),
        day,
        date,
    );
    Some(Look {
        stamps,
        limits,
        report,
    })
}

struct Look {
    stamps: Stamps,
    limits: DayLimits,
    report: LoadReport,
}

fn say(report: &LoadReport, date: NaiveDate) {
    if report.band_problem.is_none() {
        info!(
            %date,
            contracts = report.contracts,
            with_band = report.with_band,
            option_rows = report.option_rows,
            skipped_rows = report.skipped_rows,
            sha256 = %report.sha256,
            "price bands: NSE's contract file loaded"
        );
    }
}

/// Whether something a check needs is missing, for the once-a-day line.
fn missing_words(report: &LoadReport) -> Option<String> {
    let mut words = Vec::new();
    if let Some(p) = &report.band_problem {
        words.push(format!("no daily band for any contract ({p})"));
    } else if report.with_band < report.contracts {
        words.push(format!(
            "{} of {} contracts have no daily band ({} underlyings; first: {})",
            report.contracts - report.with_band,
            report.contracts,
            report.missing_underlyings,
            report.missing.join(", ")
        ));
    }
    if !report.watched {
        words.push("no surveillance list".to_owned());
    }
    (!words.is_empty()).then(|| words.join("; "))
}

/// Today's IST day number, date and second of the day.
fn ist_now() -> Option<(i64, NaiveDate, i64)> {
    let secs = crate::live_fill::wall_ist_ns().div_euclid(1_000_000_000);
    let day = secs.div_euclid(SECS_PER_DAY);
    Some((day, ist_day_date(day)?, secs.rem_euclid(SECS_PER_DAY)))
}

async fn run(gate: &'static PriceBandGate, calendar: Arc<TradingCalendar>) {
    let mut seen = Stamps::default();
    let mut last = LoadReport::default();
    let mut said_day = 0;
    loop {
        if let Some((day, date, sod)) = ist_now()
            && calendar.is_session_day(date)
        {
            let previous = previous_session(&calendar, date);
            let before = seen.clone();
            match tokio::task::spawn_blocking(move || look(&before, day, date, previous)).await {
                Ok(Some(new)) => {
                    gate.publish_day(new.limits);
                    say(&new.report, date);
                    seen = new.stamps;
                    last = new.report;
                }
                Ok(None) => {}
                Err(e) => warn!(error = %e, "price bands: a look at the files did not finish"),
            }
            if sod >= SAY_MISSING_FROM_SECS_OF_DAY_IST && said_day != day && seen.day == day {
                said_day = day;
                if let Some(missing) = missing_words(&last) {
                    if gate.checks_daily_band() || gate.checks_stock_move() {
                        warn!(%date, %missing, "price bands: new paper positions are refused where a check has nothing to read");
                    } else {
                        info!(%date, %missing, "price bands: report only, no order is affected");
                    }
                }
            }
        }
        tokio::time::sleep(Duration::from_secs(LOOK_EVERY_SECS)).await;
    }
}

/// Sets the switches, then starts the loader when anything needs it. Called
/// once at boot, before the paper chain starts.
pub fn spawn(config: &PriceBandsConfig, calendar: &Arc<TradingCalendar>) -> Option<JoinHandle<()>> {
    let gate = default_gate();
    gate.configure(config);
    config
        .job_needed()
        .then(|| tokio::spawn(run(gate, Arc::clone(calendar))))
}

#[cfg(test)]
mod tests {
    use super::super::nse_file::tests::{contract, file_text};
    use super::*;
    use tickvault_common::types::ExchangeSegment;

    fn date(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").expect("date")
    }

    fn calendar() -> TradingCalendar {
        use figment::providers::{Format, Toml};
        #[derive(serde::Deserialize)]
        struct Wrapper {
            trading: tickvault_common::config::TradingConfig,
        }
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/base.toml");
        let w: Wrapper = figment::Figment::new()
            .merge(Toml::file(path))
            .extract()
            .expect("base.toml");
        TradingCalendar::from_config(&w.trading).expect("calendar")
    }

    /// brutex's own three cases (tests34i.rs): a Friday file for a Monday, the
    /// Sunday Muhurat file for the Monday after it, and the day before a
    /// holiday for the day after it.
    #[test]
    fn test_previous_session_matches_brutex_file_days() {
        let c = calendar();
        for (day, file) in [
            ("2026-11-02", "2026-10-30"),
            ("2026-11-09", "2026-11-08"),
            ("2026-11-11", "2026-11-09"),
        ] {
            assert_eq!(previous_session(&c, date(day)), Some(date(file)), "{day}");
        }
    }

    #[test]
    fn test_load_day_good_file_then_each_problem() {
        let dir = std::env::temp_dir().join(format!("tv-price-bands-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let today = date("2026-12-24");
        let path = dir.join(nse_file_name(date("2026-12-23")));
        let rows = [
            contract(1, "RELIANCE", 130_000, "CE"),
            contract(2, "RELIANCE", 131_000, "CE"),
        ];
        let load = |p: Option<&Path>, r: Option<&[ContractRow]>| load_day(&dir, p, r, 5, today);

        let (l, r) = load(Some(&path), Some(&rows));
        assert!(l.bands.is_none() && l.watched.is_none());
        assert!(r.band_problem.is_some_and(|p| p.contains("is not there")));

        let text = file_text(&[("RELIANCE", 130_000, "CE", "5", "2500", "5")]);
        std::fs::write(&path, crate_gz(text.as_bytes())).expect("write");
        let (l, r) = load(Some(&path), Some(&rows));
        assert_eq!((l.day, r.band_problem.is_none()), (5, true));
        assert_eq!((r.contracts, r.with_band, r.option_rows), (2, 1, 1));
        assert_eq!(r.sha256.len(), 64);
        assert!(
            l.bands
                .is_some_and(|b| b.contains_key(&(1, ExchangeSegment::NseFno)))
        );
        assert!(missing_words(&r).is_some_and(|w| w.contains("1 of 2") && w.contains("131000")));

        assert!(load(None, Some(&rows)).1.band_problem.is_some());
        assert!(load(Some(&path), None).1.band_problem.is_some());
        let others = [contract(9, "TCS", 1, "CE")];
        assert!(
            load(Some(&path), Some(&others)).0.bands.is_none(),
            "a file that names none of today's contracts is not today's file"
        );
        std::fs::write(&path, b"not zipped").expect("write");
        assert!(load(Some(&path), Some(&rows)).0.bands.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Stored (not compressed) gzip, so the app crate needs no zip library.
    fn crate_gz(body: &[u8]) -> Vec<u8> {
        let len = u16::try_from(body.len()).expect("small");
        let mut crc = !0u32;
        for b in body {
            crc ^= u32::from(*b);
            for _ in 0..8 {
                crc = (crc >> 1) ^ (0xEDB8_8320 & (0u32.wrapping_sub(crc & 1)));
            }
        }
        let mut out = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 255, 1];
        out.extend(len.to_le_bytes());
        out.extend((!len).to_le_bytes());
        out.extend(body);
        out.extend((!crc).to_le_bytes());
        out.extend(u32::from(len).to_le_bytes());
        out
    }

    #[tokio::test]
    async fn test_spawn_starts_the_loader_only_when_something_needs_it() {
        let c = Arc::new(calendar());
        assert!(spawn(&PriceBandsConfig::default(), &c).is_none());
        let on = PriceBandsConfig {
            report: true,
            ..PriceBandsConfig::default()
        };
        spawn(&on, &c).expect("the loader").abort();
    }
}
