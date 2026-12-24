//! After the close: does each lot size in the contract file fit the volumes
//! that really traded today?
//!
//! A wrong lot in the file makes every size, profit and loss wrong, and
//! nothing else here would notice. Trades happen in whole lots, so the
//! volumes of a contract share the true lot as a common divisor. This reads a
//! sample of today's stored one-minute candles and compares, per underlying,
//! expiry and listed lot:
//!
//! | Verdict | When | What follows |
//! |---|---|---|
//! | `holds` | every volume is a whole number of listed lots, and not all of them of a bigger pack | nothing |
//! | `too_small` | every volume is a multiple of 2 or more listed lots (listed 425, trading in 4,250) | suspect |
//! | `too_big` | a quarter or more of the volumes are not whole listed lots | suspect |
//! | `unsteady` | some volumes, under a quarter, are not whole listed lots | reported only |
//! | `too_few` | under [`MIN_OBSERVATIONS`] volumes seen | no verdict |
//!
//! brutex's guard finds the first fault only (a lot that is too small), and
//! judges a thin group too; the "too big" and "too few" rows are this
//! check's own. A quarter is the line because a lot that is 2 or more times
//! too big leaves at least about half of the volumes uneven, while a volume
//! the feed restarted or cut leaves a few.
//!
//! A suspect is remembered in one small file ([`LOT_CHECK_FILE`]) for
//! [`SUSPECT_MAX_AGE_DAYS`] days or until a later day judges its group again.
//! The next morning's contract table marks the contracts of that group, and a
//! NEW paper entry on them is refused while `[contract_facts] entry_checks`
//! is on. Once the file carries a corrected lot, the mark no longer matches.
//!
//! # Honest limits
//!
//! - It reads the stored volume as units, as the rest of the app does. If the
//!   vendor sent lots, nearly every group would read `too_big`.
//! - It can only speak after the close; a lot that goes wrong in the morning
//!   is traded on until then.
//! - It is a sample ([`SAMPLE_MINUTES`] minutes), not every trade.
//!
//! # Complexity
//!
//! One small query per sampled minute (each names one minute, at most
//! [`ROW_CAP`] rows) and O(rows) counting, once a trading day after the
//! close, on its own task. Nothing per tick.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use chrono::NaiveDate;
use tickvault_common::config::QuestDbConfig;
use tickvault_common::feed::Feed;
use tickvault_trading::brutex_host::contract_sheet::ContractLookup;
use tickvault_trading::candles::tf_index::TfIndex;
use tracing::{info, warn};

use crate::contract_facts::ContractFactsDay;

/// Where the suspects are kept between days.
pub const LOT_CHECK_FILE: &str = "data/state/lot-check.json";
/// Volumes a group needs before it is judged: 30 volumes that are all even by
/// chance is about one in a billion.
pub const MIN_OBSERVATIONS: u32 = 30;
/// A suspect older than this is dropped.
pub const SUSPECT_MAX_AGE_DAYS: i64 = 10;
/// The first sampled minute, 09:20 IST, seconds of day.
const FIRST_SAMPLE_SECS: u32 = 9 * 3_600 + 20 * 60;
/// One sample every half hour.
const SAMPLE_STEP_SECS: u32 = 1_800;
/// Sampled minutes: 09:20, 09:50 ... 15:20.
pub const SAMPLE_MINUTES: u32 = 13;
/// Most rows one sampled minute may return.
pub const ROW_CAP: usize = 30_000;
const QUERY_TIMEOUT_SECS: u64 = 30;
/// Rest between two sampled minutes, so the database is never pushed.
const SAMPLE_GAP_SECS: u64 = 1;
/// Suspects named in the log line.
const NAMED_SUSPECTS: usize = 10;

/// One group whose listed lot does not fit what traded.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SuspectLot {
    /// The day that found it.
    pub found_on: NaiveDate,
    /// Dhan's segment code.
    pub segment: u8,
    pub underlying: String,
    pub expiry_ymd: u32,
    /// The lot the file listed.
    pub lot_size: u32,
    /// The pack size the day's trades came in.
    pub trades_in: u64,
}

/// `(segment, underlying, expiry YYYYMMDD, listed lot)`.
type Group = (u8, String, u32, u32);

/// The volumes of one group, reduced to three numbers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LotTally {
    /// Volumes above 0.
    pub seen: u32,
    /// Volumes that are not whole listed lots.
    pub uneven: u32,
    /// Greatest common divisor of every volume; 0 before the first.
    pub common: u64,
}

/// What the volumes say about the listed lot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LotVerdict {
    TooFew,
    Holds,
    Unsteady,
    TooSmall,
    TooBig,
}

const fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

impl LotTally {
    /// Adds one volume. The divisor only ever shrinks, so this is usually one
    /// division and at most a few dozen.
    pub fn observe(&mut self, volume: u64, lot: u32) {
        if volume == 0 || lot == 0 {
            return;
        }
        self.seen = self.seen.saturating_add(1);
        if !volume.is_multiple_of(u64::from(lot)) {
            self.uneven = self.uneven.saturating_add(1);
        }
        self.common = gcd(self.common, volume);
    }

    /// The verdict against `lot`. O(1).
    #[must_use]
    pub const fn verdict(self, lot: u32) -> LotVerdict {
        if lot == 0 || self.seen < MIN_OBSERVATIONS {
            return LotVerdict::TooFew;
        }
        if self.uneven == 0 {
            return if self.common / lot as u64 >= 2 {
                LotVerdict::TooSmall
            } else {
                LotVerdict::Holds
            };
        }
        if self.uneven as u64 * 4 >= self.seen as u64 {
            LotVerdict::TooBig
        } else {
            LotVerdict::Unsteady
        }
    }
}

/// One stored minute of one contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VolumeRow {
    pub security_id: u64,
    pub segment: u8,
    pub volume: u64,
}

/// The read for one sampled minute, or `None` past the last sample. The
/// stored volume is signed by the bar's direction, so its size is taken.
/// Timestamps are IST written as Z. Pure.
#[must_use]
pub fn sample_sql(day: NaiveDate, sample: u32) -> Option<String> {
    if sample >= SAMPLE_MINUTES {
        return None;
    }
    let secs = FIRST_SAMPLE_SECS + sample * SAMPLE_STEP_SECS;
    Some(format!(
        "select security_id, segment, abs(volume) from {} where ts = '{}T{:02}:{:02}:00.000000Z' \
         and feed = '{}' and segment in ('NSE_FNO', 'BSE_FNO') and volume != 0 limit {}",
        TfIndex::M1.table_name(),
        day.format("%Y-%m-%d"),
        secs / 3_600,
        secs / 60 % 60,
        Feed::Dhan.as_str(),
        ROW_CAP
    ))
}

/// Reads an answer to [`sample_sql`]. A row that does not parse is left out.
/// Pure, O(rows).
///
/// # Errors
/// The body is not JSON or has no `dataset`.
pub fn parse_volume_rows(body: &str) -> Result<Vec<VolumeRow>, String> {
    let v: serde_json::Value =
        serde_json::from_str(body).map_err(|_| "answer is not JSON".to_owned())?;
    let rows = v
        .get("dataset")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| "answer has no dataset".to_owned())?;
    Ok(rows
        .iter()
        .filter_map(|r| {
            Some(VolumeRow {
                security_id: r.get(0)?.as_u64()?,
                segment: match r.get(1)?.as_str()? {
                    "NSE_FNO" => 2,
                    "BSE_FNO" => 8,
                    _ => return None,
                },
                volume: r.get(2)?.as_u64()?,
            })
        })
        .collect())
}

/// Adds the rows to the groups of the day's contract table. A row whose
/// contract the table does not answer is counted in the return value, never
/// put in a guessed group. O(rows log groups).
pub fn tally_rows(
    rows: &[VolumeRow],
    day: &ContractFactsDay,
    groups: &mut BTreeMap<Group, LotTally>,
) -> usize {
    let mut unknown = 0;
    for r in rows {
        let ContractLookup::Known(f) = day.lookup(r.security_id, r.segment) else {
            unknown += 1;
            continue;
        };
        let group = (
            r.segment,
            f.underlying.to_string(),
            crate::expiry_scope_check::ymd_of(f.expiry),
            f.lot_size,
        );
        groups
            .entry(group)
            .or_default()
            .observe(r.volume, f.lot_size);
    }
    unknown
}

/// Today's suspects, plus the earlier ones whose group today could not judge
/// and that are not too old. O(groups + previous).
#[must_use]
pub fn next_suspects(
    groups: &BTreeMap<Group, LotTally>,
    previous: Vec<SuspectLot>,
    today: NaiveDate,
) -> Vec<SuspectLot> {
    let mut out: Vec<SuspectLot> = groups
        .iter()
        .filter(|((_, _, _, lot), t)| {
            matches!(t.verdict(*lot), LotVerdict::TooSmall | LotVerdict::TooBig)
        })
        .map(|((segment, underlying, expiry_ymd, lot), t)| SuspectLot {
            found_on: today,
            segment: *segment,
            underlying: underlying.clone(),
            expiry_ymd: *expiry_ymd,
            lot_size: *lot,
            trades_in: t.common,
        })
        .collect();
    out.extend(previous.into_iter().filter(|s| {
        let group = (s.segment, s.underlying.clone(), s.expiry_ymd, s.lot_size);
        still_fresh(s, today)
            && groups
                .get(&group)
                .is_none_or(|t| t.verdict(s.lot_size) == LotVerdict::TooFew)
    }));
    out
}

/// Not from the future and at most [`SUSPECT_MAX_AGE_DAYS`] old. O(1).
fn still_fresh(s: &SuspectLot, today: NaiveDate) -> bool {
    (0..=SUSPECT_MAX_AGE_DAYS).contains(&(today - s.found_on).num_days())
}

/// The remembered suspects still in force on `today`. No file is no suspects.
/// Cold: one small read.
///
/// # Errors
/// The file is there and could not be read or parsed, so what it held is not
/// known.
pub fn load_suspects(path: &Path, today: NaiveDate) -> Result<Vec<SuspectLot>, String> {
    let body = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.to_string()),
    };
    let mut all: Vec<SuspectLot> = serde_json::from_slice(&body).map_err(|e| e.to_string())?;
    all.retain(|s| still_fresh(s, today));
    Ok(all)
}

/// Replaces the suspect file whole: temp file, sync, rename. Cold.
///
/// # Errors
/// The write failed; the old file is untouched.
pub fn save_suspects(path: &Path, suspects: &[SuspectLot]) -> std::io::Result<()> {
    use std::io::Write as _;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    let mut f = std::fs::File::create(&tmp)?;
    f.write_all(&serde_json::to_vec(suspects)?)?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)
}

async fn read_sample(
    client: &reqwest::Client,
    url: &str,
    sql: &str,
) -> Result<Vec<VolumeRow>, String> {
    let resp = client
        .get(url)
        .query(&[("query", sql)])
        .send()
        .await
        .map_err(|e| format!("request: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("status {}", resp.status()));
    }
    let body = resp.text().await.map_err(|e| format!("body: {e}"))?;
    parse_volume_rows(&body)
}

/// One day's check: samples the stored candles, judges every group, logs one
/// line and replaces the suspect file. Reading nothing changes nothing and is
/// said so, never read as "every lot holds".
// TEST-EXEMPT: network glue over the tested parts (sample_sql, parse_volume_rows, tally_rows, next_suspects, load_suspects, save_suspects).
pub async fn run_lot_trade_check(questdb: &QuestDbConfig, day: &ContractFactsDay) {
    let client = match tickvault_storage::http_client::build_probe_client(QUERY_TIMEOUT_SECS) {
        Ok(c) => c,
        Err(e) => {
            warn!(error = %e, "lot check: no database client; not checked today");
            return;
        }
    };
    let url = format!("http://{}:{}/exec", questdb.host, questdb.http_port);
    let mut groups = BTreeMap::new();
    let (mut rows_read, mut unknown, mut failed) = (0usize, 0usize, 0u32);
    let mut last_error = String::new();
    for sample in 0..SAMPLE_MINUTES {
        let Some(sql) = sample_sql(day.day, sample) else {
            break;
        };
        match read_sample(&client, &url, &sql).await {
            Ok(rows) => {
                rows_read += rows.len();
                unknown += tally_rows(&rows, day, &mut groups);
            }
            Err(e) => {
                failed += 1;
                last_error = e;
            }
        }
        tokio::time::sleep(Duration::from_secs(SAMPLE_GAP_SECS)).await;
    }
    if groups.is_empty() {
        warn!(
            samples_failed = failed,
            error = last_error.as_str(),
            "lot check: no traded volume could be read; not checked today"
        );
        return;
    }
    let count = |v: LotVerdict| groups.iter().filter(|(g, t)| t.verdict(g.3) == v).count();
    let path = Path::new(LOT_CHECK_FILE);
    let (suspects, saved) = tickvault_storage::off_worker::off_worker(|| {
        // An unreadable old file is replaced: today's verdicts are newer.
        let previous = load_suspects(path, day.day).unwrap_or_default();
        let suspects = next_suspects(&groups, previous, day.day);
        let saved = save_suspects(path, &suspects);
        (suspects, saved)
    });
    if let Err(e) = saved {
        // APPROVED: advisory file of the read-only lot check; no market data or order row is lost, and the next run writes it again
        warn!(error = %e, "lot check: today's result could not be saved");
    }
    let summary = (
        count(LotVerdict::Holds),
        count(LotVerdict::Unsteady),
        count(LotVerdict::TooFew),
    );
    if suspects.is_empty() {
        info!(
            rows_read,
            unknown_contracts = unknown,
            samples_failed = failed,
            holds = summary.0,
            unsteady = summary.1,
            too_few = summary.2,
            "lot check: no listed lot disagrees with today's trades"
        );
        return;
    }
    let named: Vec<String> = suspects
        .iter()
        .take(NAMED_SUSPECTS)
        .map(|s| {
            format!(
                "{} {}: file says {}, trades come in {} (seen {})",
                s.underlying, s.expiry_ymd, s.lot_size, s.trades_in, s.found_on
            )
        })
        .collect();
    warn!(
        suspects = suspects.len(),
        named = named.join("; ").as_str(),
        rows_read,
        unknown_contracts = unknown,
        samples_failed = failed,
        holds = summary.0,
        unsteady = summary.1,
        too_few = summary.2,
        "lot check: the contract file's lot does not fit what really traded"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn day(d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, d).expect("valid date")
    }

    fn tally(volumes: &[u64], lot: u32) -> LotTally {
        let mut t = LotTally::default();
        for v in volumes {
            t.observe(*v, lot);
        }
        t
    }

    /// The case brutex records: listed 425, everyone trades 4,250.
    #[test]
    fn test_observe_and_verdict_find_a_lot_that_is_too_small() {
        let volumes: Vec<u64> = (1..=40).map(|n| n * 4_250).collect();
        let t = tally(&volumes, 425);
        assert_eq!(t.common, 4_250);
        assert_eq!(t.verdict(425), LotVerdict::TooSmall);
        assert_eq!(tally(&volumes, 4_250).verdict(4_250), LotVerdict::Holds);
    }

    /// The case brutex leaves open: the file still says 75 after the lot
    /// became 65, or lists twice the real lot.
    #[test]
    fn test_verdict_finds_a_lot_that_is_too_big() {
        let volumes: Vec<u64> = (1..=40).map(|n| n * 65).collect();
        let t = tally(&volumes, 75);
        assert_eq!((t.verdict(75), t.common), (LotVerdict::TooBig, 65));
        assert_eq!(tally(&volumes, 130).verdict(130), LotVerdict::TooBig);
    }

    #[test]
    fn test_verdict_needs_enough_volumes_and_forgives_a_few_cut_ones() {
        let few: Vec<u64> = (1..MIN_OBSERVATIONS as u64).map(|n| n * 4_250).collect();
        assert_eq!(tally(&few, 425).verdict(425), LotVerdict::TooFew);
        assert_eq!(LotTally::default().verdict(425), LotVerdict::TooFew);
        let mut cut: Vec<u64> = (1..=40).map(|n| n * 65).collect();
        cut.push(33);
        assert_eq!(tally(&cut, 65).verdict(65), LotVerdict::Unsteady);
        // No volume and no lot are not evidence.
        assert_eq!(tally(&[0; 50], 65).seen, 0);
        assert_eq!(tally(&[65; 50], 0).verdict(0), LotVerdict::TooFew);
    }

    proptest! {
        /// Trades in whole true lots never make the TRUE lot suspect unless
        /// they all really came in a bigger pack, and a wrong lot that does
        /// not divide them is never called right.
        #[test]
        fn proptest_verdict_never_blames_the_true_lot(
            lot in 1u32..5_000,
            packs in proptest::collection::vec(1u64..10_000, 1..200),
            wrong in 1u32..5_000,
        ) {
            let volumes: Vec<u64> = packs.iter().map(|p| p * u64::from(lot)).collect();
            let t = tally(&volumes, lot);
            prop_assert_eq!(t.uneven, 0);
            let shared = packs.iter().fold(0, |a, b| gcd(a, *b));
            match t.verdict(lot) {
                LotVerdict::TooSmall => prop_assert!(shared >= 2),
                LotVerdict::Holds => prop_assert_eq!(shared, 1),
                LotVerdict::TooFew => prop_assert!(packs.len() < MIN_OBSERVATIONS as usize),
                other => prop_assert!(false, "{other:?}"),
            }
            let w = tally(&volumes, wrong);
            if w.verdict(wrong) == LotVerdict::Holds {
                prop_assert_eq!(w.common, u64::from(wrong));
            }
        }
    }

    #[test]
    fn test_sample_sql_names_one_minute_and_stops_after_the_last() {
        let first = sample_sql(day(24), 0).expect("first");
        assert!(
            first.contains("ts = '2026-12-24T09:20:00.000000Z'"),
            "{first}"
        );
        assert!(first.contains("abs(volume)") && first.contains("feed = 'dhan'"));
        let last = sample_sql(day(24), SAMPLE_MINUTES - 1).expect("last");
        assert!(last.contains("T15:20:00"), "{last}");
        assert_eq!(sample_sql(day(24), SAMPLE_MINUTES), None);
    }

    #[test]
    fn test_parse_volume_rows_skips_what_it_cannot_read() {
        let rows = parse_volume_rows(
            r#"{"dataset":[[42,"NSE_FNO",130],[43,"BSE_FNO",20],[-1,"NSE_FNO",5],
                [44,"NSE_EQ",5],[45,"NSE_FNO",null],[]]}"#,
        )
        .expect("rows");
        assert_eq!(
            rows,
            vec![
                VolumeRow {
                    security_id: 42,
                    segment: 2,
                    volume: 130
                },
                VolumeRow {
                    security_id: 43,
                    segment: 8,
                    volume: 20
                },
            ]
        );
        assert!(parse_volume_rows("not json").is_err());
        assert!(parse_volume_rows(r#"{"error":"x"}"#).is_err());
    }

    fn suspect(found: u32, underlying: &str, lot: u32) -> SuspectLot {
        SuspectLot {
            found_on: day(found),
            segment: 2,
            underlying: underlying.to_owned(),
            expiry_ymd: 20_261_229,
            lot_size: lot,
            trades_in: 1,
        }
    }

    /// A suspect stays until its group is judged again or grows old; a day
    /// that could not judge it does not clear it.
    #[test]
    fn test_next_suspects_keeps_what_today_could_not_judge() {
        let mut groups = BTreeMap::new();
        let group = |u: &str, lot: u32| (2u8, u.to_owned(), 20_261_229u32, lot);
        let good: Vec<u64> = (1..=40).map(|n| n * 65).collect();
        groups.insert(group("CLEARED", 65), tally(&good, 65));
        groups.insert(group("NEW", 130), tally(&good, 130));
        groups.insert(group("THIN", 65), tally(&good[..2], 65));
        let previous = vec![
            suspect(23, "CLEARED", 65),
            suspect(23, "THIN", 65),
            suspect(23, "UNSEEN", 65),
            suspect(1, "OLD", 65),
        ];
        let next = next_suspects(&groups, previous, day(24));
        let names: Vec<&str> = next.iter().map(|s| s.underlying.as_str()).collect();
        assert_eq!(names, ["NEW", "THIN", "UNSEEN"]);
        assert_eq!((next[0].found_on, next[0].trades_in), (day(24), 65));
    }

    #[test]
    fn test_save_suspects_and_load_suspects_round_trip() {
        let dir = std::env::temp_dir().join(format!("tv-lot-check-{}", std::process::id()));
        let path = dir.join("state").join("lot-check.json");
        assert_eq!(load_suspects(&path, day(24)), Ok(Vec::new()));
        let all = vec![suspect(23, "A", 65), suspect(1, "TOO-OLD", 65)];
        save_suspects(&path, &all).expect("saved");
        assert_eq!(load_suspects(&path, day(24)), Ok(vec![all[0].clone()]));
        // One dated after today (a stepped clock) and one too old: neither.
        assert_eq!(load_suspects(&path, day(22)), Ok(Vec::new()));
        std::fs::write(&path, b"{torn").expect("write");
        assert!(
            load_suspects(&path, day(24)).is_err(),
            "damaged is not empty"
        );
        std::fs::remove_dir_all(&dir).expect("clean up");
    }
}
