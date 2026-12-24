//! Today's F&O ban list for the dashboard's F&O stocks section.
//!
//! Reads the day record the app's own job saved
//! (`data/instrument-cache/fno-ban-list-<date>.json`). Read-only, one small
//! local file per cache miss of `GET /api/fno-stocks` (2 s cache, bearer
//! token, shared limiter), on the blocking pool. A day with no record says so:
//! it never reads as "nobody is banned".

use std::io::Read;
use std::path::Path;

use chrono::NaiveDate;
use serde::Serialize;
use tickvault_common::fno_ban_list::{
    BanDayRecord, MAX_BAN_RECORD_BYTES, ban_record_file_name, parse_ban_record,
};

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

/// The day's record in `dir`, or the "not read" view. Blocking file read.
pub(super) fn load_ban_view(dir: &Path, day: NaiveDate) -> FnoBanView {
    let read = || -> Option<FnoBanView> {
        let file = std::fs::File::open(dir.join(ban_record_file_name(day))).ok()?;
        let mut bytes = Vec::new();
        file.take(MAX_BAN_RECORD_BYTES)
            .read_to_end(&mut bytes)
            .ok()?;
        parse_ban_record(&bytes, day).map(|r| FnoBanView::of(&r))
    };
    read().unwrap_or_else(FnoBanView::not_read)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tickvault_common::fno_ban_list::{BanDayState, BannedStock, FNO_BAN_RECORD_SCHEMA};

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

        std::fs::write(&path, b"{").expect("write");
        assert_eq!(load_ban_view(&dir, day).state, "not_read");
        std::fs::remove_file(&path).expect("clean");
    }
}
