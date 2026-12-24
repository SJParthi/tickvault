//! The F&O ban list, for the morning check: today's names, or the last list
//! we have, clearly marked OLD, when today's could not be had.
//!
//! Reads the record `crate::fno_ban` keeps for the day, the same one the
//! dashboard shows. It decides nothing: whether a banned stock's paper entry
//! is refused is `[fno_ban] block_new_entries`, off today, and that gate never
//! uses an old list.

use std::path::Path;

use chrono::NaiveDate;
use tickvault_common::fno_ban_list::{BanDayRecord, BanDayState};
use tickvault_common::fno_ban_records::{last_usable_before, old_list_text, read_day_record};
use tickvault_common::premarket::{LineState, MorningLine};

use super::Morning;

const TITLE: &str = "Ban list";

/// Whether the list is for today, and the names on it.
#[must_use]
pub fn lines(morning: &Morning) -> Vec<MorningLine> {
    let session = morning.calendar.is_session_day(morning.day);
    vec![line_in(
        Path::new(crate::dhan_universe::MAPPING_DIR),
        morning.day,
        session,
    )]
}

fn line_in(dir: &Path, day: NaiveDate, session: bool) -> MorningLine {
    if !session {
        return MorningLine {
            title: TITLE,
            state: LineState::Good,
            text: "No market today, so there is no list for today.".to_owned(),
            details: Vec::new(),
        };
    }
    let Some(today) = read_day_record(dir, day) else {
        let mut line = MorningLine::not_known(TITLE, "Today's list has not been read yet.");
        line.details = old_details(dir, day);
        return line;
    };
    let (state, text) = answer(&today);
    let mut details: Vec<String> = today.banned.iter().map(|b| b.symbol.clone()).collect();
    if !today.state.is_usable() {
        details.extend(
            today
                .unknown_names
                .iter()
                .map(|n| format!("{n}: not a stock in today's contract file")),
        );
        details.extend(old_details(dir, day));
    }
    MorningLine {
        title: TITLE,
        state,
        text,
        details,
    }
}

fn old_details(dir: &Path, day: NaiveDate) -> Vec<String> {
    last_usable_before(dir, day)
        .map(|(old_day, r)| old_list_text(old_day, &r))
        .into_iter()
        .collect()
}

fn answer(today: &BanDayRecord) -> (LineState, String) {
    let tail = if today.blocks_entries {
        "New practice trades in them are refused."
    } else {
        "Shown only: practice trades are not stopped."
    };
    match today.state {
        BanDayState::Listed => (
            LineState::Good,
            format!(
                "{} stock(s) banned today: no new futures or options position in them. {tail}",
                today.banned.len()
            ),
        ),
        BanDayState::Nil => (
            LineState::Good,
            "The exchange says nobody is banned today.".to_owned(),
        ),
        BanDayState::UnknownNames => (
            LineState::NeedsLook,
            "Today's list has a name we do not know, so no stock counts as clear.".to_owned(),
        ),
        BanDayState::Waiting | BanDayState::NoContracts => (
            LineState::NotKnown,
            format!("Today's list is not ready: {}.", today.detail),
        ),
        BanDayState::Missing | BanDayState::Bad => (
            LineState::NeedsLook,
            format!("We do not have today's list: {}.", today.detail),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::morning;
    use super::*;
    use tickvault_common::fno_ban_list::{
        BannedStock, FNO_BAN_RECORD_SCHEMA, ban_record_file_name,
    };

    fn d(day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, day).expect("a date")
    }

    fn put(dir: &Path, day: NaiveDate, state: BanDayState, names: &[&str]) {
        let record = BanDayRecord {
            schema: FNO_BAN_RECORD_SCHEMA,
            trade_date: day.format("%Y-%m-%d").to_string(),
            state,
            detail: "the download failed: CSV download refused: HTTP 503".to_owned(),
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
        };
        std::fs::write(
            dir.join(ban_record_file_name(day)),
            serde_json::to_vec(&record).expect("json"),
        )
        .expect("write");
    }

    #[test]
    fn test_line_in_shows_today_or_the_old_list_as_old() {
        let dir = std::env::temp_dir().join(format!("tv-premarket-ban-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        for day in 16..=24 {
            drop(std::fs::remove_file(dir.join(ban_record_file_name(d(day)))));
        }
        let none = line_in(&dir, d(24), true);
        assert_eq!(
            (none.state, none.details.len()),
            (LineState::NotKnown, 0),
            "{none:?}"
        );
        put(&dir, d(23), BanDayState::Listed, &["SAIL"]);
        put(&dir, d(24), BanDayState::Missing, &[]);
        let down = line_in(&dir, d(24), true);
        assert_eq!(down.state, LineState::NeedsLook);
        assert!(down.text.contains("HTTP 503"));
        assert_eq!(
            down.details,
            ["OLD list, for Wed 23 Dec 2026, not for today: SAIL"]
        );
        put(&dir, d(24), BanDayState::Listed, &["GNFC", "M&M"]);
        let good = line_in(&dir, d(24), true);
        assert_eq!(good.state, LineState::Good);
        assert!(good.text.starts_with("2 stock(s) banned today"));
        assert!(good.text.ends_with("not stopped."));
        assert_eq!(good.details, ["GNFC", "M&M"]);
        put(&dir, d(24), BanDayState::Nil, &[]);
        let nil = line_in(&dir, d(24), true);
        assert_eq!((nil.state, nil.details.len()), (LineState::Good, 0));
        assert!(line_in(&dir, d(24), false).text.contains("No market today"));
        std::fs::remove_dir_all(&dir).expect("clean");
    }

    #[test]
    fn test_answer_calls_only_a_usable_list_good() {
        let dir = std::env::temp_dir().join(format!("tv-premarket-ans-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        for state in [
            BanDayState::Listed,
            BanDayState::Nil,
            BanDayState::Waiting,
            BanDayState::Missing,
            BanDayState::Bad,
            BanDayState::UnknownNames,
            BanDayState::NoContracts,
        ] {
            put(&dir, d(24), state, &[]);
            let r = read_day_record(&dir, d(24)).expect("record");
            let good = answer(&r).0 == LineState::Good;
            assert_eq!(good, state.is_usable(), "{state:?}");
        }
        std::fs::remove_dir_all(&dir).expect("clean");
    }

    #[test]
    fn test_lines_give_one_ban_line_on_any_day() {
        for day in [d(24), d(25)] {
            assert_eq!(lines(&morning(day)).len(), 1);
        }
    }
}
