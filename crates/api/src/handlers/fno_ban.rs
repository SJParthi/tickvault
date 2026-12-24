//! Today's F&O ban list for the dashboard's F&O stocks section.
//!
//! Reads the day record the app's own job saved
//! (`data/instrument-cache/fno-ban-list-<date>.json`). Read-only, one small
//! local file (up to eight when the day has no usable list) per cache miss of
//! `GET /api/fno-stocks` (2 s cache, bearer token, shared limiter), on the
//! blocking pool. A day with no record says so: it never reads as "nobody is
//! banned".

use std::path::Path;

use chrono::NaiveDate;
use serde::Serialize;
use tickvault_common::fno_ban_list::BanDayRecord;
use tickvault_common::fno_ban_records::{last_usable_before, old_list_text, read_day_record};

/// What the page shows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FnoBanView {
    /// `listed`, `nil`, or why the list is not usable (`missing`, `bad`, ...);
    /// `not_read` when no record exists for the day.
    pub state: String,
    /// Banned stocks, spelled as the F&O stock rows are. Empty means "nobody"
    /// only when `state` is `nil`.
    pub banned: Vec<String>,
    /// One plain line.
    pub text: String,
}

impl FnoBanView {
    fn of(record: &BanDayRecord) -> Self {
        let state = serde_json::to_value(record.state)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_else(|| "bad".to_owned());
        Self {
            state,
            banned: record.banned.iter().map(|b| b.symbol.clone()).collect(),
            text: record.screen_text(),
        }
    }

    fn not_read() -> Self {
        Self {
            state: "not_read".to_owned(),
            banned: Vec::new(),
            text: "F&O ban list: not read today".to_owned(),
        }
    }
}

/// The day's record in `dir`, or the "not read" view. When the day's list is
/// not usable the last usable one is added to the text as an OLD list; it is
/// never put in `banned`. Blocking file reads.
pub(super) fn load_ban_view(dir: &Path, day: NaiveDate) -> FnoBanView {
    let today = read_day_record(dir, day);
    let mut view = today
        .as_ref()
        .map_or_else(FnoBanView::not_read, FnoBanView::of);
    if !today.is_some_and(|r| r.state.is_usable())
        && let Some((old_day, old)) = last_usable_before(dir, day)
    {
        view.text.push_str(". ");
        view.text.push_str(&old_list_text(old_day, &old));
    }
    view
}

#[cfg(test)]
mod tests {
    use super::*;
    use tickvault_common::fno_ban_list::{
        BanDayState, BannedStock, FNO_BAN_RECORD_SCHEMA, ban_record_file_name,
    };

    #[test]
    fn test_load_ban_view_shows_the_record_and_says_when_there_is_none() {
        let dir = std::env::temp_dir().join(format!("tv-api-fno-ban-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let day = NaiveDate::from_ymd_opt(2026, 12, 24).expect("date");
        let path = dir.join(ban_record_file_name(day));
        if path.exists() {
            std::fs::remove_file(&path).expect("clean");
        }
        let none = load_ban_view(&dir, day);
        assert_eq!((none.state.as_str(), none.banned.len()), ("not_read", 0));
        assert!(none.text.contains("not read"));

        let record = BanDayRecord {
            schema: FNO_BAN_RECORD_SCHEMA,
            trade_date: "2026-12-24".to_owned(),
            state: BanDayState::Listed,
            detail: String::new(),
            blocks_entries: true,
            banned: vec![BannedStock {
                symbol: "SAIL".to_owned(),
                security_id: None,
                exchange_segment: None,
            }],
            unknown_names: Vec::new(),
            updated_ist: String::new(),
            versions: Vec::new(),
        };
        std::fs::write(&path, serde_json::to_vec(&record).expect("json")).expect("write");
        let view = load_ban_view(&dir, day);
        assert_eq!(view.state, "listed");
        assert_eq!(view.banned, vec!["SAIL".to_owned()]);
        assert!(view.text.contains("SAIL") && view.text.contains("refused"));

        // Today's file is damaged: yesterday's list shows as old, and nobody
        // is named as banned today.
        std::fs::write(&path, b"{").expect("write");
        assert_eq!(load_ban_view(&dir, day).state, "not_read");
        let yesterday = day.pred_opt().expect("date");
        let old_path = dir.join(ban_record_file_name(yesterday));
        let old = BanDayRecord {
            trade_date: "2026-12-23".to_owned(),
            ..record
        };
        std::fs::write(&old_path, serde_json::to_vec(&old).expect("json")).expect("write");
        let view = load_ban_view(&dir, day);
        assert_eq!((view.state.as_str(), view.banned.len()), ("not_read", 0));
        assert!(view.text.contains("OLD list, for Wed 23 Dec 2026"));
        assert!(view.text.contains("SAIL"));
        std::fs::remove_file(&path).expect("clean");
        std::fs::remove_file(&old_path).expect("clean");
    }
}
