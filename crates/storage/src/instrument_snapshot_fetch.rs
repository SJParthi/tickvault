//! Read-only fetch of the daily index mapping files kept in the cold bucket
//! (`instrument-snapshots/<date>/dhan-nse-mapping-<date>.json.gz`, owner Quote
//! 44), used once to fill the index diary's past days. ListObjectsV2 and
//! GetObject ONLY: this module never puts, copies or deletes in the bucket.
//!
//! A day rebuilt after a restart also has a `.sha-<hash>.gz` copy beside the
//! first one. Both are lists read that same day; the first is taken.
//!
//! Cold: one listing, O(keys), then one small download per day.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::NaiveDate;

use crate::raw_frame_fetch::{gunzip_to, reserve_new_file};
use crate::s3_cold::S3Cold;

/// Prefix of the daily instrument snapshots in the cold bucket.
const SNAPSHOT_PREFIX: &str = "instrument-snapshots/";
/// A zipped mapping larger than this is refused (they are under 1 MB).
const MAX_ZIPPED_MAPPING_BYTES: u64 = 32 * 1024 * 1024;

/// The date of a mapping file's name (`dhan-nse-mapping-<date>.json`), or
/// `None` for any other name. Pure.
#[must_use]
pub fn mapping_file_date(name: &str) -> Option<&str> {
    let date = name
        .strip_prefix("dhan-nse-mapping-")?
        .strip_suffix(".json")?;
    (date.len() == 10 && NaiveDate::parse_from_str(date, "%Y-%m-%d").is_ok()).then_some(date)
}

/// `(date, key)` of each day's first mapping copy in a listing, oldest first,
/// for days before `before_date`. A key whose folder and file name disagree is
/// left out. Pure, O(k log k).
#[must_use]
pub fn mapping_snapshot_keys(
    listing: &[(String, u64)],
    before_date: &str,
) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = listing
        .iter()
        .filter_map(|(key, _)| {
            let (folder, name) = key.strip_prefix(SNAPSHOT_PREFIX)?.split_once('/')?;
            let date = mapping_file_date(name.strip_suffix(".gz")?)?;
            (date == folder && date < before_date).then(|| (date.to_owned(), key.clone()))
        })
        .collect();
    out.sort();
    out
}

/// Downloads every mapping file kept for a day before `before_date` into
/// `dest` (created; it must hold none of them yet). Returns the unzipped files,
/// oldest first.
///
/// # Errors
/// The listing or any download failed: the caller must not start a diary from
/// part of the history.
// TEST-EXEMPT: S3 calls (the key choice, `mapping_snapshot_keys`, is tested).
pub async fn fetch_mapping_snapshots(
    s3: &S3Cold,
    before_date: &str,
    dest: &Path,
) -> Result<Vec<PathBuf>> {
    let keys = mapping_snapshot_keys(&s3.list_keys(SNAPSHOT_PREFIX).await?, before_date);
    crate::off_worker::off_worker(|| std::fs::create_dir_all(dest))
        .with_context(|| format!("create {}", dest.display()))?;
    let mut files = Vec::with_capacity(keys.len());
    for (date, key) in &keys {
        let file = dest.join(format!("dhan-nse-mapping-{date}.json"));
        let gz = dest.join(format!("dhan-nse-mapping-{date}.json.gz"));
        crate::off_worker::off_worker(|| reserve_new_file(&gz))?;
        s3.get_to_path_capped(key, &gz, MAX_ZIPPED_MAPPING_BYTES)
            .await?;
        crate::off_worker::off_worker(|| gunzip_to(&gz, &file))?;
        files.push(file);
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_mapping_file_date_takes_only_real_dates() {
        assert_eq!(
            mapping_file_date("dhan-nse-mapping-2026-11-05.json"),
            Some("2026-11-05")
        );
        for bad in [
            "dhan-nse-mapping-2026-13-05.json",
            "dhan-nse-mapping-2026-11-5.json",
            "dhan-nse-mapping-2026-11-05.json.tmp",
            "dhan-ntm-spot-2026-11-05.json",
            "",
        ] {
            assert_eq!(mapping_file_date(bad), None, "{bad}");
        }
    }

    #[test]
    fn test_mapping_snapshot_keys_are_dated_sorted_and_first_copies_only() {
        let k = |s: &str| (s.to_owned(), 1_u64);
        let listing = [
            k("instrument-snapshots/2026-11-06/dhan-nse-mapping-2026-11-06.json.gz"),
            k("instrument-snapshots/2026-11-05/dhan-nse-mapping-2026-11-05.json.sha-ab12.gz"),
            k("instrument-snapshots/2026-11-05/dhan-nse-mapping-2026-11-05.json.gz"),
            k("instrument-snapshots/2026-11-05/dhan-contracts-2026-11-05.json.gz"),
            k("instrument-snapshots/2026-11-04/dhan-nse-mapping-2026-11-03.json.gz"),
            k("instrument-snapshots/2026-11-07/dhan-nse-mapping-2026-11-07.json.gz"),
            k("raw-frames/2026-11-05/x.gz"),
        ];
        let got: Vec<String> = mapping_snapshot_keys(&listing, "2026-11-07")
            .into_iter()
            .map(|(d, _)| d)
            .collect();
        assert_eq!(got, ["2026-11-05", "2026-11-06"]);
    }
}
