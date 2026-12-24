//! The F&O ban list's saved day records, read back from disk: today's, and
//! the last usable one before it.
//!
//! When the exchange's site is down the last list we have is still worth
//! seeing, but only as an OLD list with its own date. It never answers for
//! today: nothing here feeds the gate that can refuse a paper entry
//! (`crates/app/src/fno_ban`), which reads today's list only.
//!
//! Cold: small local files, at most [`LOOK_BACK_DAYS`] of them, only when
//! today's list is not usable.

use std::io::Read;
use std::path::Path;

use chrono::NaiveDate;

use crate::fno_ban_list::{
    BanDayRecord, BanDayState, MAX_BAN_RECORD_BYTES, ban_record_file_name, parse_ban_record,
};

/// Calendar days looked back. The local sweep keeps seven days of records.
pub const LOOK_BACK_DAYS: usize = 7;

/// The record of `day` in `dir`. `None` when it is missing, unreadable, too
/// long, of another day or of another layout. Blocking.
#[must_use]
pub fn read_day_record(dir: &Path, day: NaiveDate) -> Option<BanDayRecord> {
    let file = std::fs::File::open(dir.join(ban_record_file_name(day))).ok()?;
    let mut bytes = Vec::new();
    file.take(MAX_BAN_RECORD_BYTES)
        .read_to_end(&mut bytes)
        .ok()?;
    parse_ban_record(&bytes, day)
}

/// The newest usable list before `day`, with the day it was for. Blocking.
#[must_use]
pub fn last_usable_before(dir: &Path, day: NaiveDate) -> Option<(NaiveDate, BanDayRecord)> {
    std::iter::successors(day.pred_opt(), NaiveDate::pred_opt)
        .take(LOOK_BACK_DAYS)
        .find_map(|d| {
            read_day_record(dir, d)
                .filter(|r| r.state.is_usable())
                .map(|r| (d, r))
        })
}

/// An older list in one plain sentence that cannot be read as today's.
#[must_use]
pub fn old_list_text(day: NaiveDate, record: &BanDayRecord) -> String {
    let names: Vec<&str> = record.banned.iter().map(|b| b.symbol.as_str()).collect();
    let what = if record.state == BanDayState::Nil {
        "nobody was banned".to_owned()
    } else {
        names.join(", ")
    };
    format!(
        "OLD list, for {}, not for today: {what}",
        day.format("%a %d %b %Y")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fno_ban_list::{BannedStock, FNO_BAN_RECORD_SCHEMA};

    fn d(day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, day).expect("date")
    }

    fn record(day: NaiveDate, state: BanDayState, names: &[&str]) -> BanDayRecord {
        BanDayRecord {
            schema: FNO_BAN_RECORD_SCHEMA,
            trade_date: day.format("%Y-%m-%d").to_string(),
            state,
            detail: String::new(),
            blocks_entries: false,
            banned: names
                .iter()
                .map(|n| BannedStock {
                    symbol: (*n).to_owned(),
                    security_id: None,
                    exchange_segment: None,
                })
                .collect(),
            unknown_names: Vec::new(),
            updated_ist: String::new(),
            versions: Vec::new(),
        }
    }

    /// Covers read_day_record, last_usable_before and old_list_text.
    #[test]
    fn test_read_day_record_and_last_usable_before_skip_bad_days() {
        let dir = std::env::temp_dir().join(format!("tv-ban-records-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let put = |day: NaiveDate, r: &BanDayRecord| {
            std::fs::write(
                dir.join(ban_record_file_name(day)),
                serde_json::to_vec(r).expect("json"),
            )
            .expect("write");
        };
        for day in 10..=24 {
            // Left by an earlier run of this process id.
            drop(std::fs::remove_file(dir.join(ban_record_file_name(d(day)))));
        }
        assert_eq!(last_usable_before(&dir, d(24)), None);
        // Today's own record never counts as "before".
        put(d(24), &record(d(24), BanDayState::Listed, &["GNFC"]));
        put(d(23), &record(d(23), BanDayState::Missing, &[]));
        // A file under the wrong name is not that day's.
        put(d(22), &record(d(21), BanDayState::Listed, &["WRONG"]));
        put(d(18), &record(d(18), BanDayState::Listed, &["SAIL", "M&M"]));
        let (day, r) = last_usable_before(&dir, d(24)).expect("the 18th");
        assert_eq!(day, d(18));
        assert_eq!(
            old_list_text(day, &r),
            "OLD list, for Fri 18 Dec 2026, not for today: SAIL, M&M"
        );
        assert_eq!(read_day_record(&dir, d(22)), None);
        assert!(read_day_record(&dir, d(24)).is_some());
        // Past the look-back it is too old to show.
        assert!(last_usable_before(&dir, d(18)).is_none());
        std::fs::remove_dir_all(&dir).expect("clean");
    }

    #[test]
    fn test_old_list_text_says_nobody_only_for_a_nil_list() {
        let nil = record(d(18), BanDayState::Nil, &[]);
        assert!(old_list_text(d(18), &nil).ends_with("nobody was banned"));
        let one = record(d(18), BanDayState::Listed, &["SAIL"]);
        assert!(old_list_text(d(18), &one).ends_with("not for today: SAIL"));
    }
}
