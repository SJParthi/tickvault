//! The price each stock's option window was centred on, kept across a restart
//! (audit 2026-12-24).
//!
//! The attach never slides a window that is already on the wire: it hands the
//! dialed prices back to every later selection. A restart in market hours
//! forgot them, picked every window again around the new price, and so dropped
//! options the day had been recording and started others half way through. The
//! prices are now saved when the contracts are first asked for and read back at
//! the next start of the same IST day.
//!
//! # Honest limits
//!
//! * One file, for one day. A damaged or missing file means the old behaviour
//!   (windows centred on the current price), logged once.
//! * The width of the windows is still fitted to the room that is free, so a
//!   restart with less room keeps the centres and may narrow the windows.
//!
//! O(underlyings), about 900, once per start and once per attempt that priced a
//! new stock. Never on the tick path.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use tickvault_common::error_code::ErrorCode;
use tickvault_storage::off_worker::off_worker;
use tracing::{info, warn};

const CENTRES_DIR: &str = "data/instrument-cache";
const CENTRES_FILE: &str = "dialed-centres.json";

/// A real file is about 25 KB; anything far larger is not ours.
const CENTRES_MAX_BYTES: u64 = 1024 * 1024;

#[derive(serde::Serialize, serde::Deserialize)]
struct CentresFile {
    date_ist: String,
    paise_by_symbol: BTreeMap<String, i64>,
}

fn centres_path() -> PathBuf {
    Path::new(CENTRES_DIR).join(CENTRES_FILE)
}

/// Today's saved prices; empty when the file is absent or from another day.
fn read_centres(path: &Path, date_ist: &str) -> std::io::Result<HashMap<String, i64>> {
    let len = match std::fs::metadata(path) {
        Ok(meta) => meta.len(),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(HashMap::new()),
        Err(err) => return Err(err),
    };
    if len > CENTRES_MAX_BYTES {
        return Err(std::io::Error::other("larger than any real file"));
    }
    let file: CentresFile =
        serde_json::from_slice(&std::fs::read(path)?).map_err(std::io::Error::other)?;
    if file.date_ist != date_ist {
        return Ok(HashMap::new());
    }
    Ok(file
        .paise_by_symbol
        .into_iter()
        .filter(|(symbol, paise)| !symbol.is_empty() && *paise > 0)
        .collect())
}

/// Replaces the file whole: temp file, sync, rename.
fn write_centres(
    path: &Path,
    date_ist: &str,
    centres: &HashMap<String, i64>,
) -> std::io::Result<()> {
    use std::io::Write as _;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let body = serde_json::to_vec(&CentresFile {
        date_ist: date_ist.to_owned(),
        paise_by_symbol: centres.iter().map(|(s, p)| (s.clone(), *p)).collect(),
    })
    .map_err(std::io::Error::other)?;
    let tmp = path.with_extension("json.tmp");
    let mut file = std::fs::File::create(&tmp)?;
    file.write_all(&body)?;
    file.sync_all()?;
    std::fs::rename(&tmp, path)
}

/// The prices this IST day's windows were already centred on, or none.
pub(super) fn restore(date_ist: &str) -> HashMap<String, i64> {
    let path = centres_path();
    match off_worker(|| read_centres(&path, date_ist)) {
        Ok(centres) => {
            if !centres.is_empty() {
                info!(
                    restored = centres.len(),
                    "contract attach: restarted during the day, so the option windows keep the \
                     prices they were first centred on"
                );
            }
            centres
        }
        Err(err) => {
            warn!(
                code = ErrorCode::WsGapSubscriptionBatching.code_str(),
                source = "dialed_centres_unreadable",
                path = %path.display(),
                %err,
                "contract attach: the prices today's option windows were centred on could not be \
                 read back; the windows are centred on the current price instead"
            );
            HashMap::new()
        }
    }
}

/// Saves `centres` when it holds more stocks than `saved`, the count last
/// written. A failed save is tried again on the next attempt.
pub(super) fn save_if_grown(date_ist: &str, centres: &HashMap<String, i64>, saved: &mut usize) {
    if centres.len() <= *saved {
        return;
    }
    let path = centres_path();
    match off_worker(|| write_centres(&path, date_ist, centres)) {
        Ok(()) => *saved = centres.len(),
        Err(err) => {
            // APPROVED: a restart aid, tried again on every attempt; no market data is lost.
            warn!(
                code = ErrorCode::WsGapSubscriptionBatching.code_str(),
                source = "dialed_centres_not_saved",
                path = %path.display(),
                %err,
                "contract attach: the prices the option windows are centred on could not be \
                 saved; a restart today would centre them again on the price of that moment"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tv-centres-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join(CENTRES_FILE)
    }

    fn centres(n: i64) -> HashMap<String, i64> {
        (1..=n).map(|i| (format!("STOCK{i}"), i * 1_005)).collect()
    }

    /// Regression (2026-12-24): a restart in market hours forgot the centres.
    #[test]
    fn test_regression_a_same_day_restart_gets_the_dialed_centres_back() {
        let path = temp_file("same-day");
        assert!(
            read_centres(&path, "2026-12-24")
                .expect("absent")
                .is_empty(),
            "no file yet is a normal first start"
        );
        write_centres(&path, "2026-12-24", &centres(3)).expect("save");
        write_centres(&path, "2026-12-24", &centres(28)).expect("a later stock is added");
        assert_eq!(
            read_centres(&path, "2026-12-24").expect("read"),
            centres(28)
        );
        assert!(
            read_centres(&path, "2026-12-25").expect("read").is_empty(),
            "yesterday's prices must never centre today's windows"
        );
        let _ = std::fs::remove_dir_all(path.parent().expect("dir"));
    }

    #[test]
    fn a_damaged_file_is_an_error_and_a_worthless_price_is_dropped() {
        let path = temp_file("damaged");
        let mut some = centres(2);
        some.insert("ZERO".to_owned(), 0);
        some.insert("MINUS".to_owned(), -5);
        some.insert(String::new(), 100);
        write_centres(&path, "2026-12-24", &some).expect("save");
        assert_eq!(read_centres(&path, "2026-12-24").expect("read"), centres(2));
        std::fs::write(&path, b"{\"date_ist\":\"2026-12-24\",").expect("cut short");
        assert!(read_centres(&path, "2026-12-24").is_err());
        let _ = std::fs::remove_dir_all(path.parent().expect("dir"));
    }

    /// Nothing is written while no new stock has a price.
    #[test]
    fn save_if_grown_leaves_an_unchanged_set_alone() {
        let mut saved = 3;
        save_if_grown("2026-12-24", &centres(3), &mut saved);
        assert_eq!(saved, 3);
    }

    #[test]
    fn restore_reads_beside_the_other_daily_files() {
        assert_eq!(
            centres_path().parent(),
            crate::dhan_universe::mapping_artifact_path("2026-12-24").parent()
        );
        assert!(restore("1999-01-01").is_empty(), "no file is for that day");
    }
}
