//! Which shares must not show a change against the previous close today.
//!
//! When one share became five overnight and the previous close was not
//! rescaled, "-80%" is not a fall. The app's `overnight_changes` job names
//! those shares in the day's record; the movers pages read it here and show no
//! change for them, so they drop to the end of the ranking. A share that
//! jumped with nothing to explain it is NOT on that list: it may be a real
//! crash and stays visible.
//!
//! No record, a damaged one or another day's: nothing is hidden, as before.
//! Cost: one small file read per page build, on the blocking pool.

use std::borrow::Cow;
use std::collections::HashSet;
use std::path::Path;

use tickvault_common::overnight_changes::{
    MAX_OVERNIGHT_RECORD_BYTES, overnight_record_file_name, parse_overnight_record,
};

use super::fno_stocks::{FnoUnderlyings, TickRow};

/// The movers wire refuses a longer note.
const NOTE_MAX_BYTES: usize = 256;

/// The shares whose previous close means nothing on `date_ist`, keyed on the
/// composite `(security_id, segment code)`.
pub(super) async fn not_comparable(dir: &Path, date_ist: &str) -> HashSet<(u64, u8)> {
    let path = dir.join(overnight_record_file_name(date_ist));
    let date = date_ist.to_owned();
    crate::response_cache::run_blocking_bounded(move || read(&path, &date))
        .await
        .unwrap_or_default()
}

fn read(path: &Path, date_ist: &str) -> HashSet<(u64, u8)> {
    let Ok(mut file) = super::debug::open_regular_nofollow(path) else {
        return HashSet::new();
    };
    let Ok(bytes) =
        super::debug::read_regular_file_capped(&mut file, MAX_OVERNIGHT_RECORD_BYTES as usize)
    else {
        return HashSet::new();
    };
    parse_overnight_record(&bytes, date_ist)
        .map(|r| r.not_comparable.into_iter().collect())
        .unwrap_or_default()
}

/// Takes the previous close off the rows of those shares. O(rows).
pub(super) fn drop_previous_closes(rows: &mut [TickRow], shares: &HashSet<(u64, u8)>) {
    for r in rows {
        if shares.contains(&(r.security_id, r.segment_code)) {
            r.close = None;
        }
    }
}

/// `basis`, plus the listed shares that show no change today. Never longer
/// than [`NOTE_MAX_BYTES`]: names that do not fit are only counted.
pub(super) fn note(
    basis: &'static str,
    shares: &HashSet<(u64, u8)>,
    list: &FnoUnderlyings,
) -> Cow<'static, str> {
    let mut names: Vec<&str> = shares
        .iter()
        .filter_map(|(id, segment)| list.name_of(*id, *segment))
        .collect();
    if names.is_empty() {
        return Cow::Borrowed(basis);
    }
    names.sort_unstable();
    let mut text = format!("{basis}. Changed overnight, so no change is shown:");
    let mut left = names.len();
    for n in names {
        // Room for this name and for the count of the rest.
        if text.len() + n.len() + 24 > NOTE_MAX_BYTES {
            break;
        }
        text.push(' ');
        text.push_str(n);
        left -= 1;
    }
    if left > 0 {
        text.push_str(&format!(" and {left} more"));
    }
    Cow::Owned(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: u64, segment: u8) -> TickRow {
        TickRow {
            security_id: id,
            segment_code: segment,
            ltp: 200.0,
            close: Some(1_000.0),
            session_open: None,
            session_high: None,
            session_low: None,
            volume: None,
            avg_price: None,
            ts: chrono::NaiveDateTime::MIN,
        }
    }

    #[test]
    fn test_drop_previous_closes_touches_only_the_named_shares() {
        let mut rows = [row(102, 1), row(102, 4), row(103, 1)];
        drop_previous_closes(&mut rows, &HashSet::from([(102, 1)]));
        assert_eq!(rows[0].close, None);
        assert_eq!(rows[1].close, Some(1_000.0));
        assert_eq!(rows[2].close, Some(1_000.0));
    }

    #[test]
    fn test_note_names_the_shares_and_never_outgrows_the_wire() {
        let list = |n: u64| {
            FnoUnderlyings::from_names(
                (0..n)
                    .map(|id| ((id, 1), format!("LONGSYMBOL{id:03}")))
                    .collect(),
            )
        };
        let none = HashSet::new();
        assert_eq!(note("basis", &none, &list(3)), "basis");
        // Not on this list: not this page's business.
        assert_eq!(note("basis", &HashSet::from([(9, 1)]), &list(3)), "basis");
        assert_eq!(
            note("basis", &HashSet::from([(2, 1), (0, 1)]), &list(3)),
            "basis. Changed overnight, so no change is shown: LONGSYMBOL000 LONGSYMBOL002"
        );
        let all: HashSet<(u64, u8)> = (0..220).map(|id| (id, 1)).collect();
        let long = note("basis", &all, &list(220));
        assert!(
            long.len() <= NOTE_MAX_BYTES && long.ends_with(" more"),
            "{long}"
        );
    }

    #[tokio::test]
    async fn test_not_comparable_reads_only_a_whole_record_of_that_day() {
        let dir = std::env::temp_dir().join(format!("tv-overnight-view-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let day = "2026-12-24";
        let path = dir.join(overnight_record_file_name(day));
        assert!(not_comparable(&dir, day).await.is_empty());
        let record = serde_json::json!({
            "schema": 1, "trade_date": day, "state": "changed", "detail": "",
            "compared_with": "2026-12-23", "contracts_before": 1, "contracts_today": 1,
            "names_compared": 1, "strikes_added": 0, "strikes_dropped": 0,
            "unusable_rows": 0, "market_wide": false, "names": [],
            "ex_date_list": "missing", "coming_ex_dates": [], "price_check": "ready",
            "prices_unknown": 0, "not_comparable": [[102, 1]], "blocks_entries": false,
            "updated_ist": "2026-12-24 09:16:05"
        })
        .to_string();
        std::fs::write(&path, &record).expect("write");
        assert_eq!(not_comparable(&dir, day).await, HashSet::from([(102, 1)]));
        std::fs::write(&path, &record[..record.len() / 2]).expect("write");
        assert!(not_comparable(&dir, day).await.is_empty());
        std::fs::write(&path, record.replace(day, "2026-12-23")).expect("write");
        assert!(not_comparable(&dir, day).await.is_empty());
        std::fs::remove_dir_all(&dir).expect("clean");
    }
}
