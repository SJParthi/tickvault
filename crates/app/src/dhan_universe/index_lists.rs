//! Downloads the NSE index lists of the daily build, one after the other,
//! inside a time limit of their own.
//!
//! The build is cut at [`BUILD_DEADLINE_SECS`]. Until 2026-12-24 fifteen lists
//! hanging for a minute each used all of it up inside this loop, so the step
//! after it, which saves today's spot list from whatever arrived, never ran.
//! The Nifty Total Market list, the one the spot set is made of, was sixteenth.
//!
//! * That list is asked for first, and once more at the end if it failed.
//! * All lists share [`LISTS_BUDGET_SECS`]. When it is spent the rest count as
//!   failed, and the build decides on what it has.
//!
//! Honest limit: a site that needs more than about six seconds a list, all
//! morning, never gives a full mapping, only the spot sets. A normal list takes
//! well under a second.

use std::time::Duration;

use tickvault_common::constants::INDEX_CONSTITUENCY_SLUGS;
use tickvault_core::instrument::master_csv::Constituent;
use tokio::time::Instant;
use tracing::warn;

use super::{
    BUILD_DEADLINE_SECS, MAX_CONSTITUENTS_PER_LIST, MAX_CONSTITUENTS_TOTAL, NTM_INDEX_NAME,
    parse_constituent_csv,
};

/// Longest all lists together may take, in seconds.
const LISTS_BUDGET_SECS: u64 = 300;

/// Longest second try of the Nifty Total Market list, in seconds. On top of the
/// budget: without that list the day keeps an earlier day's stocks.
const SPOT_LIST_SECOND_TRY_SECS: u64 = 60;

const _: () = assert!(
    LISTS_BUDGET_SECS + SPOT_LIST_SECOND_TRY_SECS <= BUILD_DEADLINE_SECS / 2,
    "the lists must leave the build time for the master before them and the files after them"
);

/// What arrived.
#[derive(Debug, Default)]
pub(super) struct IndexLists {
    /// Every row of every list that arrived, in the order of the slug table.
    pub(super) constituents: Vec<Constituent>,
    /// Lists that did not arrive, were empty, too long or out of time.
    pub(super) failed: usize,
}

/// One list of the slug table and its rows, `None` until it arrived whole.
struct List {
    name: &'static str,
    slug: &'static str,
    rows: Option<Vec<Constituent>>,
}

/// Downloads every list through `fetch`, which gets a list's slug.
///
/// A single list failing does not stop the others. Never longer than
/// [`LISTS_BUDGET_SECS`] plus [`SPOT_LIST_SECOND_TRY_SECS`].
pub(super) async fn fetch_index_lists<F, Fut, E>(fetch: F) -> IndexLists
where
    F: Fn(&'static str) -> Fut,
    Fut: Future<Output = Result<String, E>>,
    E: std::fmt::Display,
{
    let mut lists: Vec<List> = INDEX_CONSTITUENCY_SLUGS
        .iter()
        .map(|&(name, slug)| List {
            name,
            slug,
            rows: None,
        })
        .collect();
    let mut total = 0_usize;
    let mut not_asked = 0_usize;
    let deadline = Instant::now() + Duration::from_secs(LISTS_BUDGET_SECS);
    for spot_list in [true, false] {
        for list in &mut lists {
            if (list.name == NTM_INDEX_NAME) != spot_list {
                continue;
            }
            if Instant::now() >= deadline {
                not_asked += 1;
                continue;
            }
            list.rows = one_list(&fetch, list.name, list.slug, deadline, &mut total).await;
        }
    }
    if not_asked > 0 {
        warn!(
            not_asked,
            budget_secs = LISTS_BUDGET_SECS,
            "the index lists used up their time: the rest were not asked for and count as failed"
        );
    }
    for list in &mut lists {
        if list.name == NTM_INDEX_NAME && list.rows.is_none() {
            let until = Instant::now() + Duration::from_secs(SPOT_LIST_SECOND_TRY_SECS);
            list.rows = one_list(&fetch, list.name, list.slug, until, &mut total).await;
        }
    }
    let mut out = IndexLists::default();
    for list in lists {
        match list.rows {
            Some(rows) => out.constituents.extend(rows),
            None => out.failed += 1,
        }
    }
    out
}

/// One list, `None` when it did not arrive whole by `until`. `total` counts
/// the rows kept so far.
async fn one_list<F, Fut, E>(
    fetch: &F,
    name: &'static str,
    slug: &'static str,
    until: Instant,
    total: &mut usize,
) -> Option<Vec<Constituent>>
where
    F: Fn(&'static str) -> Fut,
    Fut: Future<Output = Result<String, E>>,
    E: std::fmt::Display,
{
    let body = match tokio::time::timeout_at(until, fetch(slug)).await {
        Ok(Ok(body)) => body,
        Ok(Err(err)) => {
            warn!(index = name, error = %err, "index list download failed");
            return None;
        }
        Err(_) => {
            warn!(
                index = name,
                "index list download cut off: its time is spent"
            );
            return None;
        }
    };
    let rows = parse_constituent_csv(name, &body);
    if rows.is_empty() {
        warn!(index = name, "index list parsed to zero rows");
        return None;
    }
    if rows.len() > MAX_CONSTITUENTS_PER_LIST {
        // Fail the LIST, never truncate it — see `MAX_CONSTITUENTS_PER_LIST`.
        // A silently shortened list would join cleanly and report a healthy
        // day while carrying a fraction of the intended membership; the
        // failed-fraction gate of the build exists to judge exactly that.
        warn!(
            index = name,
            rows = rows.len(),
            ceiling = MAX_CONSTITUENTS_PER_LIST,
            "index list REFUSED — more rows than any real NSE index has (the broadest, Nifty \
             Total Market, is ~750). Treated as a failed list rather than truncated: a \
             shortened list would look healthy while missing membership. Accumulating it \
             unbounded is what could OOM the process, which drops every socket at once"
        );
        return None;
    }
    if total.saturating_add(rows.len()) > MAX_CONSTITUENTS_TOTAL {
        // The accumulation bound. Reachable only if many lists are
        // individually legal yet collectively enormous, which the per-list cap
        // alone cannot catch.
        warn!(
            index = name,
            accumulated = *total,
            rows = rows.len(),
            ceiling = MAX_CONSTITUENTS_TOTAL,
            "index list REFUSED — would push the accumulated constituent set past its total \
             ceiling. Refusing bounds the build's memory in BYTES; the failed-fraction gate \
             decides whether the day survives"
        );
        return None;
    }
    *total += rows.len();
    Some(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use tickvault_core::instrument::master_csv::{
        InstrumentClass, MasterRow, OptionLeg, build_isin_index, join_constituents,
    };

    fn spot_slug() -> &'static str {
        INDEX_CONSTITUENCY_SLUGS
            .iter()
            .find(|(name, _)| *name == NTM_INDEX_NAME)
            .map(|(_, slug)| *slug)
            .expect("the list is in the table")
    }

    fn csv() -> String {
        "Company Name,Industry,Symbol,Series,ISIN Code\nReliance,Oil,RELIANCE,EQ,INE002A01018\n"
            .to_owned()
    }

    fn reliance() -> MasterRow {
        MasterRow {
            security_id: 2885,
            isin: "INE002A01018".to_owned(),
            symbol_name: "RELIANCE INDUSTRIES".to_owned(),
            exch_id: "NSE".to_owned(),
            segment: "E".to_owned(),
            series: "EQ".to_owned(),
            class: InstrumentClass::Equity,
            expiry_ymd: 0,
            strike_paise: 0,
            option_leg: OptionLeg::None,
            underlying_symbol: "RELIANCE".to_owned(),
            lot_size: 1,
        }
    }

    /// The site answers for the Nifty Total Market list and hangs on every
    /// other one for the client's full minute. The lists end well inside the
    /// build's limit, and the spot file is written from the one that came.
    #[tokio::test(start_paused = true)]
    async fn test_regression_a_slow_site_still_leaves_time_to_write_the_spot_list() {
        let started = Instant::now();
        let lists = fetch_index_lists(|slug| async move {
            if slug == spot_slug() {
                return Ok(csv());
            }
            tokio::time::sleep(Duration::from_secs(60)).await;
            Err("operation timed out")
        })
        .await;
        assert!(started.elapsed() < Duration::from_secs(BUILD_DEADLINE_SECS / 2));
        assert_eq!(lists.failed, INDEX_CONSTITUENCY_SLUGS.len() - 1);
        assert_eq!(lists.constituents.len(), 1);

        let master = [reliance()];
        let outcome = join_constituents(&lists.constituents, &build_isin_index(&master));
        // No other test uses this date.
        let date = "2097-07-24";
        super::super::write_narrowed_spot_artifacts(date, &master, &outcome);
        let body = std::fs::read_to_string(super::super::ntm_spot_artifact_path(date));
        for path in [
            super::super::ntm_spot_artifact_path(date),
            super::super::fno_underlying_artifact_path(date),
        ] {
            drop(std::fs::remove_file(path));
        }
        assert!(body.expect("written").contains("RELIANCE"));
    }

    /// The spot list is asked for first and, when that failed, once more at
    /// the end; no other list is asked for twice.
    #[tokio::test(start_paused = true)]
    async fn test_fetch_index_lists_asks_twice_for_the_spot_list_only() {
        let asked = Mutex::new(Vec::new());
        let first_other = INDEX_CONSTITUENCY_SLUGS[0].1;
        assert_ne!(first_other, spot_slug());
        let lists = fetch_index_lists(|slug| {
            let before = {
                let mut asked = asked.lock().expect("lock");
                let before = asked.contains(&slug);
                asked.push(slug);
                before
            };
            async move {
                if slug == first_other || (slug == spot_slug() && !before) {
                    Err("connection reset")
                } else {
                    Ok(csv())
                }
            }
        })
        .await;
        let asked = asked.into_inner().expect("lock");
        assert_eq!(asked.len(), INDEX_CONSTITUENCY_SLUGS.len() + 1);
        assert_eq!(asked.first(), Some(&spot_slug()));
        assert_eq!(asked.last(), Some(&spot_slug()));
        assert_eq!(lists.failed, 1);
        // The rows keep the table's order whatever order they came in.
        let got: Vec<&str> = lists
            .constituents
            .iter()
            .map(|c| c.index_name.as_str())
            .collect();
        let want: Vec<&str> = INDEX_CONSTITUENCY_SLUGS[1..]
            .iter()
            .map(|(name, _)| *name)
            .collect();
        assert_eq!(got, want);
    }

    /// An empty list and one longer than any real index are failed lists, not
    /// shortened ones.
    #[tokio::test(start_paused = true)]
    async fn test_one_list_refuses_an_empty_and_an_overlong_list() {
        let until = Instant::now() + Duration::from_secs(LISTS_BUDGET_SECS);
        let mut total = 0;
        let row = "R,O,REL,EQ,INE002A01018\n";
        let long = csv() + &row.repeat(MAX_CONSTITUENTS_PER_LIST);
        for body in [String::new(), long] {
            let fetch = |_: &'static str| {
                let body = body.clone();
                async move { Ok::<_, String>(body) }
            };
            assert!(
                one_list(&fetch, "x", "x", until, &mut total)
                    .await
                    .is_none()
            );
        }
        assert_eq!(total, 0);
        total = MAX_CONSTITUENTS_TOTAL;
        let fetch = |_: &'static str| async { Ok::<_, String>(csv()) };
        assert!(
            one_list(&fetch, "x", "x", until, &mut total)
                .await
                .is_none()
        );
        total -= 1;
        assert!(
            one_list(&fetch, "x", "x", until, &mut total)
                .await
                .is_some()
        );
        assert_eq!(total, MAX_CONSTITUENTS_TOTAL);
    }
}
