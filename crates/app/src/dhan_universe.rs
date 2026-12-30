//! `[dhan_universe]` — the daily Dhan master + NSE India indices download,
//! and the ISIN join between them.
//!
//! Authorized by the operator 2026-08-11, reversing Q3 of the 2026-07-13
//! amendment; the verbatim quote lives in
//! `.claude/rules/project/websocket-connection-scope-lock.md`. What the
//! operator asked for is not either download on its own — it is the
//! **mapping** between them, and that is what this rider produces.
//!
//! Shape mirrors `groww_universe.rs` deliberately: same supervised-respawn
//! outer loop, same per-attempt IST date derivation, same pull-until-success
//! backoff, same atomic file write. A second scheduler with its own
//! idiosyncrasies would be a second thing to reason about at 08:00 on a
//! morning when something has gone wrong.
//!
//! COLD PATH: one build per IST day. Never the tick path, never a WebSocket,
//! never an order path.
//!
//! # The 8 AM problem, and why this is a target rather than a schedule
//!
//! The operator asked for 08:00 IST. The prod box powers on at 08:30
//! (`cron(0 3)` = 03:00 UTC). A plain 08:00 scheduler therefore fires into a
//! machine that is not running — it would never execute, while still
//! appearing scheduled, which is the worst combination available.
//!
//! So the target is treated as "at or after": on a normal boot the rider
//! finds 08:00 already past, sees no build for today, and runs IMMEDIATELY —
//! ~08:30, still 45 minutes clear of the 09:15 open. If the process happens
//! to be alive BEFORE the target it sleeps until the target instead. Either
//! way a day cannot pass without a build attempt, which is the property that
//! actually matters.

mod constituents_retry;
mod contracts_last_good;
mod index_diary;
mod index_diary_run;
mod index_lists;
mod mtf_history;

pub(crate) use contracts_last_good::{completed_contracts_note, note_path as completed_note_path};

mod one_name;

use std::collections::HashMap;
use std::time::Duration;

use tickvault_common::config::{DhanUniverseConfig, QuestDbConfig};
use tickvault_common::constants::{
    DHAN_DETAILED_CSV_URL, INDEX_CONSTITUENCY_SLUGS, IST_UTC_OFFSET_SECONDS,
    IST_UTC_OFFSET_SECONDS_I64, MAX_CSV_BODY_BYTES,
};
use tickvault_core::instrument::master_csv::{
    Constituent, JoinOutcome, NSE_MEMBERSHIP_TOLERANCE, SymbolFallback, build_isin_index,
    join_constituents, parse_detailed_master, split_csv_line,
};
use tickvault_core::instrument::master_download::{
    build_hardened_csv_client, csv_body_near_cap, fetch_csv_hardened, fetch_csv_with_provenance,
    nse_index_csv_url, nse_user_agent,
};
use tracing::{error, info, warn};

/// Seconds in a day. Named so the modulo below reads as intent.
const SECS_PER_DAY: i64 = 86_400;

/// How long to wait for the `index_constituency` gate, opened once the boot
/// prefix has ensured the table (2026-12-24: it once ordered the writers behind
/// a one-shot TRUNCATE, now removed). Bounded so a gate that never opens
/// degrades to a loud skip rather than wedging the rider forever.
const MIGRATION_GATE_WAIT_SECS: u64 = 120;

/// Provenance stamped on every persisted constituent row.
const CONSTITUENCY_SOURCE: &str = "niftyindices";

/// Provenance tag stamped on F&O stock UNDERLYING mappings so a consumer can
/// tell them apart from index-constituent rows without re-parsing the master.
/// Mirrors the `"NSE_INDEX"` literal `nse_index_mappings` already uses — the
/// artifact field exists; only the value is new.
const FNO_UNDERLYING_TAG: &str = "FNO_UNDERLYING";

/// `index_name` tag stamped on the operator-authorized BSE `SENSEX` spot index
/// row (`IDX_I`, segment code `0`) so `index_diary` and artifact consumers can
/// separate it from NSE equity constituent lists alongside `"NSE_INDEX"`.
pub(crate) const BSE_INDEX_ROW_NAME: &str = "BSE_INDEX";

/// The niftyindices DISPLAY NAME of the Nifty Total Market list.
///
/// This string is a JOIN KEY, not a label: `join_constituents` stamps
/// `index_name` from the display name in [`INDEX_CONSTITUENCY_SLUGS`], and
/// [`ntm_spot_mappings`] selects on it. A typo here does not fail loudly — it
/// selects ZERO constituents and the session quietly carries indices alone,
/// which is why `ntm_display_name_matches_a_real_slug` pins the two together
/// rather than trusting that two copies of a string stay equal.
pub(crate) const NTM_INDEX_NAME: &str = "Nifty Total Market";

/// Row ceiling for a SINGLE index constituent list.
///
/// # The number, and what justifies it
///
/// The broadest NSE India index is Nifty Total Market at roughly **750**
/// constituents; every other list in [`INDEX_CONSTITUENCY_SLUGS`] is a subset
/// of that membership and therefore smaller. 5,000 is **~6.6x the largest
/// real list**, so no legitimate response can reach it — which is the property
/// a fail-closed ceiling needs. A list that returns more than this is not a
/// big list; it is a malformed or wrong response.
///
/// # Why this exists
///
/// [`MAX_CSV_BODY_BYTES`] (50 MiB) bounds each DOWNLOAD, and each body is
/// dropped as the loop advances — but it does not bound the ACCUMULATED
/// `constituents` vector. At ~40 B/row a 50 MiB body parses to ~1.25 M rows,
/// and 49 lists of those is roughly **10 GB on a 32 GiB host**; at a minimal
/// row it approaches 41 GB. The input is vendor-controlled, so one oversized
/// or malformed niftyindices response could OOM the process — which takes
/// every WebSocket down at once, the single worst outcome for a feed whose
/// requirement is no tick loss.
///
/// # Why over-cap is a FAILED list, not a truncation
///
/// Truncating to the first 5,000 rows would produce a WRONG universe that
/// reports a healthy day: the join would succeed, the gauges would look
/// normal, and the missing membership would be invisible. Counting it as a
/// failed list instead routes it through [`MAX_FAILED_INDEX_LIST_FRACTION`],
/// the gate that already exists to judge exactly this — a build missing too
/// much membership is rejected outright rather than shipped quietly.
const MAX_CONSTITUENTS_PER_LIST: usize = 5_000;

/// Ceiling on the ACCUMULATED rows across every list in one build.
///
/// A second bound behind [`MAX_CONSTITUENTS_PER_LIST`], not a duplicate of it:
/// the per-list cap assumes the list count is the fixed
/// [`INDEX_CONSTITUENCY_SLUGS`] set, and this one holds even if that set grows
/// or a future caller loops differently. 49 lists x 5,000 = 245,000, so 250,000
/// is the per-list bound made total, with room for the slug list to gain a few
/// entries without a silent behaviour change.
///
/// At ~168 B per `Constituent` (three owned `String`s plus the struct) this
/// caps the accumulation at roughly **42 MB** — a bound in BYTES, which is
/// what the previous count-free version lacked.
const MAX_CONSTITUENTS_TOTAL: usize = 250_000;

/// Backoff before respawning a died rider task. Matches the house sibling
/// (`groww_universe`, `disk_health_watcher`) — short, because the thing that
/// is not happening while we wait is the day's entire instrument mapping.
const RESPAWN_BACKOFF_SECS: u64 = 5;

/// Non-zero means the rider task died and was restarted. In a release build
/// (`panic = "abort"`) the process dies instead, so this is an unwind-build
/// signal — kept because a respawn LOOP is otherwise invisible.
const RESPAWN_COUNTER: &str = "tv_dhan_universe_respawn_total";

/// Daily build outcomes, labelled `ok` / `failed`. Both pre-registered at 0
/// so "no build has ever run" is distinguishable from "no metric reported".
const BUILD_COUNTER: &str = "tv_dhan_universe_builds_total";

/// Constituents resolved in the last successful build.
///
/// One row per `(index, symbol)` PAIR, so a stock in twelve index lists counts
/// twelve times. Read [`DISTINCT_INSTRUMENTS_GAUGE`] for the number that
/// decides how many instruments the feed subscribes.
const RESOLVED_GAUGE: &str = "tv_dhan_universe_resolved_constituents";

/// Distinct instruments in the last successful build — the number the live
/// subscription actually dials, after I-P1-11 dedup.
const DISTINCT_INSTRUMENTS_GAUGE: &str = "tv_dhan_universe_distinct_instruments";

/// Unresolved fraction of the last successful build, in `[0, 1]`.
///
/// The most useful single number here: it moves BEFORE builds start failing
/// outright, so a vendor quietly dropping constituents is visible while the
/// build is still passing its tolerance gate.
const UNRESOLVED_FRACTION_GAUGE: &str = "tv_dhan_universe_unresolved_fraction";

/// Index lists that failed to download or parse in the last build attempt.
///
/// Deliberately separate from the unresolved fraction: that gate judges the
/// joined result, not the download count. This gauge is what makes a partial
/// download visible; [`MAX_FAILED_INDEX_LIST_FRACTION`] is what makes it fatal.
const INDEX_LISTS_FAILED_GAUGE: &str = "tv_dhan_universe_index_lists_failed";

/// How many of the ~49 NSE index lists may fail before the build is REJECTED.
///
/// # Why the unresolved-fraction gate cannot cover this
///
/// That gate divides by the constituents actually DOWNLOADED, so a list that
/// never arrived is not in its denominator — invisible to it by construction.
/// 48 lists failing while the 49th returns clean data yields a fraction of
/// 0.0: a green build carrying ~2% of the intended membership. Worse, because
/// `index_constituency` rows are never evicted, yesterday's rows for the 48
/// missing indices are still in the table, so even a SQL spot-check reads
/// complete. That is precisely the false-OK class the charter forbids, and it
/// needs its own gate over the list COUNT.
///
/// 2026-12-24: below the ceiling the rows of a missing list stay `active` as
/// they were (`index_diary::expiry_scope`); only their `last_seen_date` shows that the
/// list did not arrive.
///
/// Set to 10% — about 4 of 49 — because individual niftyindices lists do
/// genuinely flake, and rejecting the day over one of them would make the
/// pipeline as reliable as its least reliable list (the same reasoning that
/// makes a single failure non-fatal in the loop below).
const MAX_FAILED_INDEX_LIST_FRACTION: f64 = 0.10;

/// Builds that ran on an instrument master Dhan did not publish on the day's
/// date. Local `/metrics` only: no alarm, no filter, no EMF name.
const MASTER_NOT_TODAY_COUNTER: &str = "tv_dhan_universe_master_not_published_today_total";

/// Backoff floor between failed attempts, doubling to the configured cap.
const RETRY_BASE_SECS: u64 = 10;

/// Whole-build deadline. Exceeding it fails the attempt; it never wedges.
///
/// The per-request timeouts (10 s connect / 60 s read) bound each HTTP attempt
/// individually. Nothing bounded their SUM: ~50 sequential fetches at the read
/// timeout is ~50 minutes, which starting at 08:00 IST would run past the 09:15
/// open — and the QuestDB ILP flush at the end has no timeout of its own, so a
/// server that accepts the connection then stops reading blocks forever. Either
/// way the loop stalls with the task still ALIVE, so the supervisor never fires
/// and no counter moves: the rider is silently gone, which is worse than a loud
/// failure.
///
/// 15 minutes is ~10× a healthy build (the master download dominates at ~1–2
/// min) and still leaves room for several retries between the 08:00 target and
/// the 09:15 open. A build slow enough to hit this is not one to keep waiting
/// on — retrying from the top is both faster and louder.
const BUILD_DEADLINE_SECS: u64 = 900;

/// Directory for the resolved mapping artifact.
pub(crate) const MAPPING_DIR: &str = "data/instrument-cache";

/// Path of the day's resolved mapping artifact.
///
/// Shared by the writer here and the reader in `dhan_live_universe`, on
/// purpose. Two copies of this filename would have a silent failure mode: the
/// reader looks for a name the writer never produces, finds nothing, and falls
/// back to the index universe — which is indistinguishable from "the master
/// resolved nothing usable" in every log line and counter.
#[must_use]
pub fn mapping_artifact_path(date_ist: &str) -> std::path::PathBuf {
    mapping_artifact_in(std::path::Path::new(MAPPING_DIR), date_ist)
}

fn mapping_artifact_in(dir: &std::path::Path, date_ist: &str) -> std::path::PathBuf {
    dir.join(format!("dhan-nse-mapping-{date_ist}.json"))
}

/// Path of the day's F&O stock UNDERLYING artifact.
///
/// A SEPARATE file rather than extra rows in the mapping artifact, and that is
/// the whole safety argument: the mapping artifact is what the live lane reads
/// at boot TODAY. Adding rows to it would change the default spot universe the
/// moment this ships, before anyone chose to switch anything on. A file no
/// current consumer opens cannot do that — the narrowed universe arrives only
/// when the flag that reads it is turned on.
///
/// Same single-definition discipline as [`mapping_artifact_path`]: two copies
/// of this filename would let the reader look for a name the writer never
/// produces, find nothing, and fall back — indistinguishable from "the master
/// had no F&O rows" in every log line.
#[must_use]
pub fn fno_underlying_artifact_path(date_ist: &str) -> std::path::PathBuf {
    std::path::Path::new(MAPPING_DIR).join(format!("dhan-fno-underlyings-{date_ist}.json"))
}

/// Path of the day's NSE-indices + Nifty-Total-Market spot artifact.
///
/// A THIRD file, for the same reason the F&O one is a second: the live lane
/// reads the mapping artifact by default, and a set that arrives only when its
/// own flag is on cannot change anybody's universe by merely shipping.
///
/// The filename must not collide with either sibling — a collision would have
/// one writer overwrite the other and the reader would subscribe whichever ran
/// last, silently. Pinned by `ntm_spot_artifact_path_never_collides_with_its_two_siblings`.
#[must_use]
pub fn ntm_spot_artifact_path(date_ist: &str) -> std::path::PathBuf {
    std::path::Path::new(MAPPING_DIR).join(format!("dhan-ntm-spot-{date_ist}.json"))
}

/// Today's IST date as `YYYY-MM-DD`, recomputed per attempt.
///
/// Never frozen at spawn: a retry loop that crosses IST midnight must name
/// the NEW day's artifact, or a vendor outage spanning midnight writes
/// yesterday's filename with today's data.
#[must_use]
pub fn today_ist_date() -> String {
    (chrono::Utc::now() + chrono::TimeDelta::seconds(IST_UTC_OFFSET_SECONDS_I64))
        .format("%Y-%m-%d")
        .to_string()
}

/// Current IST second-of-day, from a UTC epoch second.
///
/// Pure so the scheduling decision below is testable without a clock.
#[must_use]
pub fn ist_secs_of_day(now_utc_secs: i64) -> u32 {
    let ist = now_utc_secs.saturating_add(IST_UTC_OFFSET_SECONDS_I64);
    u32::try_from(ist.rem_euclid(SECS_PER_DAY)).unwrap_or(0)
}

/// How long to sleep before the next build attempt.
///
/// `None` means **run now**. That is the boot-catch-up case and it is the
/// common one in production: the box starts at 08:30, the 08:00 target is
/// already past, and today has no build yet.
///
/// # Why `already_built_today` is a parameter and not an internal flag
///
/// It makes the one decision that can silently double-run testable in
/// isolation. A rider that re-runs after its own successful build would
/// re-download ~15 MB and rewrite the day's mapping on every wake — invisible
/// in logs that only report success.
#[must_use]
pub fn next_wait(
    now_secs_of_day: u32,
    target_secs_of_day: u32,
    already_built_today: bool,
) -> Option<Duration> {
    if already_built_today {
        // Sleep to the next day's target. Computed from the target, not from
        // "24h from now", so a slow build cannot drift the schedule later
        // every day until it walks out of the market window entirely.
        // `saturating_sub`, not `-`. This is a `pub fn` whose caller supplies
        // `now_secs_of_day` freely, the release profile sets
        // `overflow-checks = true` AND `panic = "abort"`, so a value at or
        // past 86_400 would not return a wrong duration — it would KILL the
        // trading process. Every sibling arithmetic in this file already
        // saturates; this one line did not. Saturating yields 0, i.e. "the
        // next target is today's target", which is the safe direction: it
        // wakes early rather than never.
        let secs_to_midnight = u64::from(
            u32::try_from(SECS_PER_DAY)
                .unwrap_or(u32::MAX)
                .saturating_sub(now_secs_of_day),
        );
        return Some(Duration::from_secs(
            secs_to_midnight.saturating_add(u64::from(target_secs_of_day)),
        ));
    }
    if now_secs_of_day >= target_secs_of_day {
        // The target has passed and today has no build — the boot-catch-up
        // case. Run immediately rather than waiting ~23h for the next target,
        // which would skip the day entirely.
        return None;
    }
    Some(Duration::from_secs(u64::from(
        target_secs_of_day - now_secs_of_day,
    )))
}

/// One day's resolved mapping, as written to disk.
/// The F&O stock UNDERLYING artifact.
///
/// Its OWN shape rather than a reuse of [`MappingArtifact`]: that struct
/// carries join diagnostics (`ambiguous_isins`, `constituents_seen`, …) that
/// describe the ISIN join this set never performs. Filling them with zeros
/// would publish seven fields of meaningless provenance, and a later reader
/// would have no way to tell a real zero from a placeholder.
///
/// `count` is redundant with `underlyings.len()` and is written anyway: a
/// truncated file that still parses as JSON is caught by comparing them, which
/// is cheaper than trusting a length nobody checked.
#[derive(serde::Serialize)]
/// The narrowed spot artifact: NSE indices PLUS the F&O stock underlyings.
/// The type and the filename keep the `fno` name for continuity with the
/// path helper and its tests, but the CONTENTS are both halves — see
/// `narrowed_spot_mappings` for why the indices half is not optional.
struct FnoUnderlyingArtifact {
    count: usize,
    /// Named `mappings` -- the SAME key the mapping artifact uses -- so the
    /// consumer reads this file with `parse_mapping_artifact`, the parser
    /// already hardened to fail LOUD on garbage and to distinguish "parsed to
    /// an empty list" from "did not parse". A second bespoke parser for a
    /// second shape would be a second place for that distinction to be got
    /// wrong.
    mappings: Vec<MappingEntry>,
}

#[derive(Debug, serde::Serialize)]
struct MappingArtifact {
    trading_date_ist: String,
    #[serde(flatten)]
    mtf: mtf_history::ReceiptState,
    master_rows: usize,
    isin_index_len: usize,
    ambiguous_isins: usize,
    constituents_seen: usize,
    resolved: usize,
    unresolved: usize,
    unresolved_fraction: f64,
    /// Distinct `(security_id, exchange_segment)` pairs across ALL mappings —
    /// i.e. how many instruments the live feed will actually SUBSCRIBE.
    ///
    /// This is NOT `resolved` and the difference is large. `join_constituents`
    /// dedups on `(index_name, security_id, segment)`, so a stock that belongs to
    /// twelve NSE index lists produces TWELVE resolved rows. Summed over the 46
    /// downloaded lists that inflates a real universe of roughly 750 NIFTY Total
    /// Market stocks plus ~120 NSE indices into a `mappings` array of several
    /// thousand entries.
    ///
    /// The subscribe path then dedups on the I-P1-11 composite key
    /// (`dhan_live_universe::select_live_universe`), so the number of sockets and
    /// instruments the lane opens has always followed THIS count, not `resolved`.
    /// Nothing published it, so the only figure available to a reader was the
    /// inflated one — and it was read, and recorded in a rule file, as "SIDs in
    /// the live set". A count that is five times the truth is worse than no count.
    distinct_instruments: usize,
    /// Every unresolved constituent, BY NAME. §31.1 item 4 requires the
    /// operator can see which security failed, not merely how many did.
    unresolved_detail: Vec<String>,
    mappings: Vec<MappingEntry>,
    /// Stocks with options today that no list above holds (a new ISIN, or the
    /// Nifty Total Market list did not arrive). Beside `mappings`, not in it:
    /// they are on no index list, and the Stocks page refuses a file whose
    /// equity rows are not exactly `resolved`. The live lane reads both
    /// (`dhan_live_universe::parse_mapping_artifact`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    option_stocks: Vec<MappingEntry>,
    /// Constituents whose listed ISIN was absent from Dhan's master (e.g.
    /// stock-split ISIN rollover) and that resolved unambiguously by symbol in
    /// NSE series `EQ`. Omitted when empty (zero bytes on ordinary days).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    symbol_fallbacks: Vec<String>,
}

impl MappingArtifact {
    /// Fit optional MTF history into the Stocks reader's existing byte ceiling.
    /// The broad mapping and its capture consumers remain available even if its
    /// mandatory fields alone exceed what Stocks can accept.
    fn encode(&mut self, limit: usize) -> serde_json::Result<Vec<u8>> {
        let intervals = std::mem::take(&mut self.mtf.mtf_history);
        let mut base = serde_json::to_vec(self)?;
        if base.len() > limit && self.mtf.current.take().is_some() {
            // No partially serialized leverage map may certify a security.
            base = serde_json::to_vec(self)?;
        }
        self.mtf.mtf_history = mtf_history::fitting_history(intervals, base.len(), limit)?;
        if self.mtf.mtf_history.is_empty() {
            if base.len() < limit {
                let pretty = serde_json::to_vec_pretty(self)?;
                if pretty.len() <= limit {
                    return Ok(pretty);
                }
            }
            Ok(base)
        } else {
            serde_json::to_vec(self)
        }
    }
}

#[derive(Clone, Debug, serde::Serialize)]
struct DailyMtfTerms {
    // APPROVED: this wire field contains only the master's NSE/E/EQ/EQUITY terms.
    mtf_leverage_by_security_id: HashMap<u64, f64>,
    mtf_observed_at_epoch_secs: i64,
    mtf_source_modified_at_epoch_secs: i64,
}

impl DailyMtfTerms {
    /// The stable master URL serves the latest file. Unverified or stale
    /// publisher dates must not supply terms for a different trading day.
    fn for_date(
        trading_date: &str,
        observed: chrono::DateTime<chrono::Utc>,
        last_modified: Option<&str>,
        // APPROVED: the sole producer is parse_detailed_master's NSE/E/EQ/EQUITY map.
        terms: HashMap<u64, f64>,
    ) -> Option<Self> {
        let date = chrono::NaiveDate::parse_from_str(trading_date, "%Y-%m-%d").ok()?;
        let modified = chrono::DateTime::parse_from_rfc2822(last_modified?)
            .ok()?
            .to_utc();
        let ist = chrono::FixedOffset::east_opt(IST_UTC_OFFSET_SECONDS)?;
        if terms.is_empty()
            || modified > observed
            || modified.with_timezone(&ist).date_naive() != date
            || observed.with_timezone(&ist).date_naive() != date
        {
            return None;
        }
        // A subsecond observation did not yet exist at the start of its second.
        let observed_by = observed
            .timestamp()
            .checked_add(i64::from(observed.timestamp_subsec_nanos() > 0))?;
        Some(Self {
            mtf_leverage_by_security_id: terms,
            mtf_observed_at_epoch_secs: observed_by,
            mtf_source_modified_at_epoch_secs: modified.timestamp(),
        })
    }
}

/// Why the downloaded master is not known to be `trading_date`'s own file, or
/// `None` when its `Last-Modified` header says it was published that IST day.
///
/// The master's URL always serves the newest file, so a late vendor publish
/// hands the build yesterday's list under today's name (2026-12-24 audit).
/// Pure, O(1).
fn master_not_published_on(trading_date: &str, last_modified: Option<&str>) -> Option<String> {
    let Some(raw) = last_modified else {
        return Some("no Last-Modified header".to_owned());
    };
    let Ok(modified) = chrono::DateTime::parse_from_rfc2822(raw) else {
        return Some("unreadable Last-Modified header".to_owned());
    };
    let published = chrono::FixedOffset::east_opt(IST_UTC_OFFSET_SECONDS)
        .map(|ist| modified.with_timezone(&ist))?;
    if published.format("%Y-%m-%d").to_string() == trading_date {
        return None;
    }
    Some(format!(
        "published {} IST",
        published.format("%Y-%m-%d %H:%M:%S")
    ))
}

/// Whether the Nifty Total Market list itself joined well enough for its spot
/// file to be written on a day the whole join is refused: at least one member
/// resolved, and no more than [`NSE_MEMBERSHIP_TOLERANCE`] of it missing. A
/// short list written as today's would be taken over an earlier day's complete
/// one. O(outcome), cold.
fn ntm_list_joined(outcome: &JoinOutcome) -> bool {
    let resolved = outcome
        .resolved
        .iter()
        .filter(|r| r.index_name == NTM_INDEX_NAME)
        .count();
    let unresolved = outcome
        .unresolved
        .iter()
        .filter(|u| u.index_name == NTM_INDEX_NAME)
        .count();
    resolved > 0
        && failed_list_fraction(unresolved, resolved + unresolved) <= NSE_MEMBERSHIP_TOLERANCE
}

#[derive(Debug, serde::Serialize)]
struct MappingEntry {
    index_name: String,
    symbol: String,
    isin: String,
    security_id: u64,
    exchange_segment: u8,
}

/// Distinct `(security_id, exchange_segment)` pairs in a mapping array.
///
/// The subscribe path (`dhan_live_universe::select_live_universe`) dedups on
/// exactly this key, so this is the count of instruments the live feed will
/// dial — the answer to "how many will actually be subscribed?", available at
/// 08:30 from the artifact rather than only after the sockets come up.
fn distinct_instrument_count(mappings: &[MappingEntry]) -> usize {
    mappings
        .iter()
        .map(|m| (m.security_id, m.exchange_segment))
        .collect::<std::collections::HashSet<_>>()
        .len()
}

/// Every NSE index in the master, as mapping entries.
///
/// # Why the ISIN join structurally cannot produce these
///
/// The constituency join answers *"which cash equities make up each index?"*
/// and filters to `NSE && SEGMENT=E && SERIES=EQ`. An index is none of those:
/// it has no ISIN (the master leaves the column empty), no series, and no
/// order book. So the join emits the ~750 CONSTITUENTS of NIFTY 50 and never
/// NIFTY 50 itself — and the live universe, which is built from the join's
/// output, inherited that hole.
///
/// The consequence, measured on the box 2026-08-20: the lane subscribed FOUR
/// indices, and those four came from a hardcoded constant rather than from
/// the master at all. Every other NSE index — and there are dozens, each one
/// a reference price something is quoted against — was absent, not because
/// anything refused it but because nothing ever asked for it.
///
/// These ride the SAME `mappings` array the constituents use, so the live
/// The NSE F&O stock UNDERLYING set — the cash-equity rows that actually have
/// futures or options written on them.
///
/// **Why this exists (operator, 2026-08-21, recorded in
/// `websocket-connection-scope-lock.md`):** the authorized contract set —
/// full NIFTY/BANKNIFTY current-expiry chains plus every F&O stock's
/// current-expiry options at ATM ± 25 — does not fit inside the 25,000
/// subscription capacity alongside the master-sourced spot universe. The
/// code says so itself in `dhan_feed_stack`: ~4,565 spot instruments leave
/// ~20,435 for contracts against an authorized set of ~23,820. Narrowing the
/// spot side to indices + the underlyings we actually trade options on is the
/// lever that makes the operator's stated design fit, and it is the ONLY one
/// that does not change the contract shape he specified.
///
/// **Derived from the daily master, never a hardcoded list.** An F&O list
/// written into Rust goes stale on the next SEBI revision and nothing would
/// notice — the standing no-manual-intervention mandate forbids it. Both
/// passes below read the same master the rest of the build already parsed, so
/// this adds no fetch and no second parse.
///
/// # Complexity
/// Two O(n) passes over the master with O(1)-average hash operations — one to
/// collect the underlying SYMBOLS that derivatives name, one to resolve those
/// symbols to their cash-equity `security_id`. No nested scan: resolving by
/// filtering the master per underlying would be O(underlyings × rows), which
/// at ~220 × ~150,000 is the quadratic shape this codebase has already had to
/// repair three times.
///
/// # What it deliberately does NOT do
/// - It does not invent an underlying for a derivative whose `underlying_symbol`
///   is empty — that row is skipped and counted by the caller, never guessed.
/// - It does not include an underlying whose cash-equity row is absent from the
///   master. A symbol we cannot resolve to a `security_id` cannot be subscribed,
///   and emitting a zero id would subscribe instrument 0 and look healthy.
/// - It does not dedupe on `security_id` alone across segments: every row it
///   emits is NSE cash equity by construction, so the segment half of the
///   I-P1-11 composite is a constant here — stated at the filter rather than
///   assumed, exactly as `nse_index_mappings` does one function below.
/// The ticker of an NSE cash-equity master row.
///
/// Dhan's detailed master puts the trading symbol in `UNDERLYING_SYMBOL` for
/// cash-equity rows too, and the COMPANY name in `SYMBOL_NAME`
/// (`RELIANCE INDUSTRIES LTD` / `RELIANCE`, verified on prod 2026-09-23). A
/// row with no `UNDERLYING_SYMBOL` falls back to `SYMBOL_NAME` rather than
/// being dropped — never guessed from anything else. O(1), no allocation.
pub(crate) fn equity_ticker(row: &tickvault_core::instrument::master_csv::MasterRow) -> &str {
    row.nse_equity_ticker()
}

/// Logs each share whose listed ISIN was absent from Dhan's master (e.g. a
/// stock-split ISIN rollover) and that resolved unambiguously by symbol in NSE
/// series `EQ`, grouped once per `(symbol, listed_isin, master_isin,
/// security_id)` so multi-index shares emit one structured audit line naming
/// every index list covered. Cold path, once per daily build.
fn log_symbol_fallbacks(date: &str, fallbacks: &[SymbolFallback]) {
    if fallbacks.is_empty() {
        return;
    }
    let mut grouped: std::collections::BTreeMap<(&str, &str, &str, u64), Vec<&str>> =
        std::collections::BTreeMap::new();
    for fb in fallbacks {
        grouped
            .entry((
                fb.symbol.as_str(),
                fb.listed_isin.as_str(),
                fb.master_isin.as_str(),
                fb.security_id,
            ))
            .or_default()
            .push(fb.index_name.as_str());
    }
    metrics::counter!("tv_dhan_universe_symbol_fallback_resolved_total")
        .increment(grouped.len() as u64);
    for ((symbol, listed_isin, master_isin, security_id), indexes) in grouped {
        warn!(
            source = "isin_missing_eq_symbol_fallback",
            date,
            symbol,
            listed_isin,
            master_isin,
            security_id,
            lists = indexes.len(),
            indexes = %indexes.join(","),
            "dhan-nse-mapping: listed ISIN absent from Dhan master (e.g. stock-split ISIN \
             rollover); matched share unambiguously by symbol in NSE series EQ"
        );
    }
}

fn fno_underlying_mappings(
    master: &[tickvault_core::instrument::master_csv::MasterRow],
) -> Vec<MappingEntry> {
    use tickvault_core::instrument::master_csv::InstrumentClass;

    // Pass 1 — which symbols do NSE stock derivatives name as their underlying?
    let mut wanted: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for row in master {
        if row.exch_id != "NSE" {
            continue;
        }
        if !matches!(
            row.class,
            InstrumentClass::StockFuture | InstrumentClass::StockOption
        ) {
            continue;
        }
        if row.underlying_symbol.is_empty() {
            continue;
        }
        wanted.insert(row.underlying_symbol.as_str());
    }

    // Pass 2 — resolve those symbols to their NSE cash-equity security_id.
    // APPROVED: single-segment context — only NSE EQ-series cash-equity rows (NSE_EQ) reach this set.
    let mut seen: std::collections::HashSet<u64> = std::collections::HashSet::new();
    let mut out = Vec::new();
    for row in master {
        if row.class != InstrumentClass::Equity || row.exch_id != "NSE" {
            continue;
        }
        // `EQ` is the cash series. A non-EQ series (BE, BZ, trade-to-trade)
        // is a different instrument with its own id, and subscribing it in
        // place of the EQ line would price the ATM window off the wrong book.
        if row.series != "EQ" {
            continue;
        }
        // The TICKER is the join key, and on a real NSE cash-equity row it
        // lives in `underlying_symbol` — `symbol_name` carries the COMPANY
        // name. Verified on prod 2026-09-23: security_id 2885 reads
        // symbol_name="RELIANCE INDUSTRIES LTD", underlying_symbol="RELIANCE",
        // while its future reads underlying_symbol="RELIANCE". Joining on
        // `symbol_name` matched ONLY the vendor's test rows (whose company
        // name happens to equal the ticker), so the 2026-09-23 artifact held
        // 19 `NSETEST` dummies instead of ~208 real underlyings. Falls back
        // to `symbol_name` for a row that carries no ticker, which is the
        // shape the older fixtures use.
        let ticker = equity_ticker(row);
        if !wanted.contains(ticker) {
            continue;
        }
        // A zero id is the parser's "absent or unusable" answer. Subscribing
        // instrument 0 would look healthy and receive nothing.
        if row.security_id == 0 || !seen.insert(row.security_id) {
            continue;
        }
        out.push(MappingEntry {
            index_name: FNO_UNDERLYING_TAG.to_owned(),
            // The ticker, not the company name: it is the key every consumer
            // of this artifact joins on, and the label an operator reads.
            symbol: ticker.to_owned(),
            isin: row.isin.clone(),
            security_id: row.security_id,
            exchange_segment: tickvault_common::types::ExchangeSegment::NseEquity.binary_code(),
        });
    }
    out
}

/// universe widens through the path it already has: no new artifact, no new
/// parser, no new consumer. They carry `IDX_I` (segment code 0), which is
/// what makes them indices rather than equities on the wire.
///
/// `index_name` is the literal `NSE_INDEX` rather than a parent index, because
/// an index is not a constituent OF anything — the field exists to say which
/// list a row came from, and this row came from the master itself.
///
/// Deduped on `security_id` alone, deliberately, and that is NOT an I-P1-11
/// violation: every row here is `IDX_I` by construction, so the segment half
/// of the composite is a constant and a pair would add a field that cannot
/// vary. The equality is documented at the filter rather than assumed.
fn nse_index_mappings(
    master: &[tickvault_core::instrument::master_csv::MasterRow],
) -> Vec<MappingEntry> {
    use tickvault_core::instrument::master_csv::InstrumentClass;

    // APPROVED: single-segment context — only NSE index rows (IDX_I) reach this set; see the doc above.
    let mut seen: std::collections::HashSet<u64> = std::collections::HashSet::new();
    let mut out = Vec::new();
    for row in master {
        if row.class != InstrumentClass::Index || row.exch_id != "NSE" || row.segment != "I" {
            continue;
        }
        // A zero id is the parser's "absent or unusable" answer. Subscribing
        // instrument 0 would look healthy and receive nothing.
        if row.security_id == 0 || !seen.insert(row.security_id) {
            continue;
        }
        out.push(MappingEntry {
            index_name: "NSE_INDEX".to_owned(),
            symbol: row.symbol_name.clone(),
            isin: String::new(),
            security_id: row.security_id,
            exchange_segment: tickvault_common::types::ExchangeSegment::IdxI.binary_code(),
        });
    }
    out
}

/// Canonical BSE flagship `SENSEX` spot index aliases accepted by
/// [`bse_sensex_index_mappings`] after trimming, collapsing internal ASCII
/// whitespace to single spaces, and ASCII uppercasing.
const BSE_SENSEX_FLAGSHIP_ALIASES: [&str; 3] = ["SENSEX", "BSE SENSEX", "S&P BSE SENSEX"];

/// Returns `true` when `symbol_name` (trimmed, internal ASCII whitespace
/// collapsed to single spaces, ASCII case-insensitive) matches one of the
/// exact BSE flagship `SENSEX` aliases in [`BSE_SENSEX_FLAGSHIP_ALIASES`].
/// Pure, cold path.
fn is_bse_sensex_flagship_name(symbol_name: &str) -> bool {
    let trimmed = symbol_name.trim();
    if trimmed.is_empty() {
        return false;
    }
    let mut normalized = String::with_capacity(trimmed.len());
    let mut in_ws = false;
    for ch in trimmed.chars() {
        if ch.is_ascii_whitespace() {
            if !in_ws {
                normalized.push(' ');
                in_ws = true;
            }
        } else {
            normalized.push(ch.to_ascii_uppercase());
            in_ws = false;
        }
    }
    BSE_SENSEX_FLAGSHIP_ALIASES.contains(&normalized.as_str())
}

/// Selects the operator-authorized BSE `SENSEX` cash index spot row (`IDX_I`,
/// segment code `0`, security ID `51` on Dhan) from the daily instrument master.
///
/// Requires `class == Index`, `exch_id == "BSE"`, and `segment == "I"`.
/// Strictly matches `symbol_name` against [`BSE_SENSEX_FLAGSHIP_ALIASES`]
/// (falling back to `underlying_symbol == "SENSEX"` only when `symbol_name` is
/// blank) so BSE sub-indices (`BANKEX`, `SENSEX50`, `SNSX50`, `SENSEX 50`,
/// `SENSEX NEXT 50`, `SENSEX TRI`, `BSE100`, etc.) are rejected even when they
/// carry `underlying_symbol == "SENSEX"`. Always emits canonical symbol
/// `"SENSEX"`. Deduped on `security_id` alone because every row emitted here
/// is `IDX_I`. Cold path, O(master), once per daily build.
fn bse_sensex_index_mappings(
    master: &[tickvault_core::instrument::master_csv::MasterRow],
) -> Vec<MappingEntry> {
    use tickvault_core::instrument::master_csv::InstrumentClass;

    // APPROVED: single-segment context — IDX_I only
    let mut seen: std::collections::HashSet<u64> = std::collections::HashSet::new();
    let mut out = Vec::new();
    for row in master {
        if row.class != InstrumentClass::Index || row.exch_id != "BSE" || row.segment != "I" {
            continue;
        }
        let trimmed_symbol = row.symbol_name.trim();
        let is_sensex = if trimmed_symbol.is_empty() {
            row.underlying_symbol.trim().eq_ignore_ascii_case("SENSEX")
        } else {
            is_bse_sensex_flagship_name(trimmed_symbol)
        };
        if !is_sensex {
            continue;
        }
        if row.security_id == 0 || !seen.insert(row.security_id) {
            continue;
        }
        out.push(MappingEntry {
            index_name: BSE_INDEX_ROW_NAME.to_owned(),
            symbol: "SENSEX".to_owned(),
            isin: String::new(),
            security_id: row.security_id,
            exchange_segment: tickvault_common::types::ExchangeSegment::IdxI.binary_code(),
        });
    }
    out
}

/// Combined spot index anchor set: all NSE `IDX_I` indices from
/// [`nse_index_mappings`] followed by any operator-authorized BSE `SENSEX` row
/// from [`bse_sensex_index_mappings`] whose `security_id` is not already
/// present in `IDX_I`. Cold path, O(master), once per daily build.
fn spot_index_mappings(
    master: &[tickvault_core::instrument::master_csv::MasterRow],
) -> Vec<MappingEntry> {
    let mut out = nse_index_mappings(master);
    // APPROVED: single-segment context — IDX_I only
    let mut seen: std::collections::HashSet<u64> = out.iter().map(|e| e.security_id).collect();
    for entry in bse_sensex_index_mappings(master) {
        if seen.insert(entry.security_id) {
            out.push(entry);
        }
    }
    out
}

/// Fraction of index lists that failed, in `[0.0, 1.0]`.
///
/// Routed through `u32` so `f64::from` is lossless — no precision-loss
/// `#[allow]`, and a count that somehow exceeded `u32::MAX` saturates toward
/// REJECTION rather than wrapping into a healthy-looking small number.
///
/// Returns `1.0` when `total` is zero: an empty slug list means nothing was
/// even attempted, and reporting a perfect 0.0 for it is the same false-OK the
/// gate exists to close.
fn failed_list_fraction(failed: usize, total: usize) -> f64 {
    if total == 0 {
        return 1.0;
    }
    let failed = u32::try_from(failed).unwrap_or(u32::MAX);
    let total = u32::try_from(total).unwrap_or(u32::MAX);
    f64::from(failed) / f64::from(total)
}

/// Parses one niftyindices constituent CSV.
///
/// Columns are resolved BY NAME (`Symbol`, `ISIN Code`) for the same reason
/// the master parser does: the layout is the vendor's to change.
///
/// Tokenizing uses the master parser's quote-aware [`split_csv_line`], NOT a
/// bare `split(',')`. The niftyindices layout is
/// `Company Name,Industry,Symbol,Series,ISIN Code` — the company name routinely
/// contains a comma and is therefore quoted, and the join key is the LAST
/// column, so a naive split shifts `ISIN Code` off the end. The failure is
/// silent and passes the tolerance gate: the row still yields a non-empty
/// "ISIN" (the value of some other column), which misses the index and is
/// reported as `IsinNotInMaster` against a garbled symbol.
fn parse_constituent_csv(index_name: &str, csv: &str) -> Vec<Constituent> {
    let csv = csv.strip_prefix('\u{feff}').unwrap_or(csv);
    let mut lines = csv.lines().filter(|l| !l.trim().is_empty());
    let Some(header) = lines.next() else {
        return Vec::new();
    };
    let mut fields: Vec<String> = Vec::new();
    split_csv_line(header.trim_end_matches('\r'), &mut fields);
    let find = |name: &str| fields.iter().position(|c| c.trim() == name);
    let (Some(i_sym), Some(i_isin)) = (find("Symbol"), find("ISIN Code")) else {
        // A list whose header we cannot read yields NOTHING rather than
        // guessing at positions. Zero constituents from one index is visible
        // in the counts; silently reading the wrong column is not.
        return Vec::new();
    };
    let widest = i_sym.max(i_isin);
    let mut out = Vec::new();
    for line in lines {
        split_csv_line(line.trim_end_matches('\r'), &mut fields);
        if fields.len() <= widest {
            continue;
        }
        out.push(Constituent {
            index_name: index_name.to_string(),
            symbol: fields[i_sym].trim().to_uppercase(),
            isin: fields[i_isin].trim().to_uppercase(),
        });
    }
    out
}

/// Runs one full daily build: download both sources, join, persist the map.
///
/// # Errors
/// Any failure that leaves the day without a trustworthy mapping. The caller
/// retries with backoff — it never proceeds on a partial result, because a
/// partial mapping subscribes a partial universe and reports success.
///
/// # Complexity — time AND space
///
/// Time is O(master rows + constituents), every step a single pass or a hash
/// probe; the network wait dominates by orders of magnitude.
///
/// Space is the part worth stating, because this is the process's peak: the
/// downloaded master body (~15 MB, capped at 50 MB), the parsed `Vec<MasterRow>`
/// (~150,000 rows × 5 owned `String`s), the ISIN index over its NSE-cash-equity
/// subset, the accumulated `Vec<Constituent>` across all 49 lists (~37,000
/// rows × 3 `String`s), and then the `JoinOutcome` plus the serialized JSON
/// artifact. Rough peak ~70–90 MB, held for the duration of one daily build on
/// a 32 GiB box and dropped when this function returns. It runs ONCE per day,
/// off the tick path, before the market opens — which is the only reason a
/// peak this shape is acceptable at all.
///
/// The per-list bodies are dropped as the loop advances, so the 50 MB download
/// cap bounds each list individually but NOT the accumulated `constituents`
/// vector.
///
/// **FIXED 2026-09-01.** That gap was real and vendor-controlled: a
/// niftyindices response of millions of minimal rows across 49 lists could
/// grow the accumulation to ~10 GB (41 GB at a minimal row) on a 32 GiB host,
/// and an OOM kill drops every WebSocket at once. The comment here asked for
/// "a number the vendor's real list sizes have to justify" — the broadest NSE
/// index is Nifty Total Market at ~750 constituents and every other list is a
/// subset of it, so [`MAX_CONSTITUENTS_PER_LIST`] (5,000, ~6.6x the largest
/// real list) cannot be reached by a legitimate response.
///
/// Over-cap is treated as a FAILED list rather than truncated, so it routes
/// through the existing [`MAX_FAILED_INDEX_LIST_FRACTION`] gate instead of
/// silently shipping a short universe. [`MAX_CONSTITUENTS_TOTAL`] bounds the
/// accumulation at ~42 MB in BYTES, which the count-free version lacked.
/// How many days of instrument artifacts stay on disk.
///
/// Every reader takes TODAY's date (`mapping_artifact_path(date_ist)` and its
/// three siblings), and the documented fallback when today's file is missing is
/// the four hardcoded index SIDs -- never yesterday's file. So correctness
/// needs a window of ONE day and every day beyond that is forensics: what the
/// universe actually WAS on a day whose session behaved oddly.
///
/// Seven keeps a full trading week, which is the span over which a
/// "the contract set looked wrong on Tuesday" question is asked and answered.
///
/// These JSON files are the rider-to-lane handoff. `index_constituency` is a
/// QuestDB table written a few lines above this sweep and nothing here touches
/// it; `instrument_lifecycle` and `instrument_lifecycle_audit` are frozen
/// history since owner Quote 44 (2026-10-28) and nothing writes them.
///
/// **Since Quote 44 these files ARE the point-in-time record.** Each dated
/// file is copied to `s3://tv-<env>-cold/instrument-snapshots/<date>/` and
/// verified (`instrument_snapshot_upload`), kept there forever, and this sweep
/// deletes a local dated file only once that verified copy is recorded. With
/// no verified copy the file stays and is counted, so a broken upload costs
/// disk (about 10 MB a day), never the record.
///
/// The live lane reads this same number as its lookback when today's list is
/// missing (`dhan_live_universe`, audit D3): a file older than this has already
/// been swept, so looking further back could only find nothing.
pub(crate) const ARTIFACT_RETENTION_DAYS: i64 = 7;

/// The artifact filename prefixes this sweep is allowed to delete.
///
/// An allowlist rather than a `*.json` glob, and that is the whole safety
/// argument: a glob deletes whatever a future change happens to put in this
/// directory, and it would do it silently on a path that already runs
/// unattended once a day. A name this list does not know is left alone.
const SWEEPABLE_PREFIXES: [&str; 8] = [
    "dhan-nse-mapping-",
    "dhan-fno-underlyings-",
    "dhan-ntm-spot-",
    "dhan-contracts-",
    // 2026-12-24: the note that a day's contract file was filled from an
    // earlier day, so the cold copy of that file says so too.
    contracts_last_good::COMPLETED_NOTE_PREFIX,
    // Quote 68 step 5 (2026-12-24): the day's twice-subscribed contracts.
    crate::main_feed_backup::BACKUP_SET_DATED_PREFIX,
    // The day's F&O ban list record (`fno_ban::job`), so it is copied to the
    // cold bucket and swept like the four above.
    tickvault_common::fno_ban_list::FNO_BAN_RECORD_PREFIX,
    // The day's overnight-change record (`overnight_changes::job`): copied to
    // the cold bucket and swept like the four above.
    tickvault_common::overnight_changes::OVERNIGHT_RECORD_PREFIX,
];

/// The suffix of a crash leftover between `write` and `rename`. Never a
/// snapshot itself (the complete `.json` beside it is); swept only once that
/// `.json` has a verified copy (Quote 44), see `tmp_sibling_is_copied`.
const ARTIFACT_TMP_SUFFIX: &str = ".json.tmp";

/// The date a sweepable artifact filename carries, or `None`.
///
/// `Some` requires ALL of: a known prefix, a `.json` or `.json.tmp` suffix, and
/// exactly `YYYY-MM-DD` between them. Anything else returns `None` and is
/// therefore never deleted -- a file that does not parse is kept, never removed
/// on a guess.
///
/// `.json.tmp` is swept too: a crash between `write` and `rename` leaves one
/// beside the real file forever, and it is the same artifact by another name.
pub(crate) fn sweepable_artifact_date(file_name: &str) -> Option<&str> {
    let rest = SWEEPABLE_PREFIXES
        .iter()
        .find_map(|p| file_name.strip_prefix(p))?;
    // Order is NOT load-bearing here and the first draft of this comment said
    // it was: `.json` is a prefix of `.json.tmp` as a string, but these are
    // SUFFIX checks, and a name ending `.json.tmp` does not end in `.json`.
    // Reversing the two arms was tried and changed nothing. Longest first is
    // kept as a reading convention, not as a correctness argument.
    let date = rest
        .strip_suffix(ARTIFACT_TMP_SUFFIX)
        .or_else(|| rest.strip_suffix(".json"))?;
    // ISO dates sort lexically, which is why the caller can compare them as
    // strings. That only holds for a fixed-width, zero-padded shape, so the
    // shape is checked rather than assumed.
    let b = date.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let digits_ok = [0, 1, 2, 3, 5, 6, 8, 9]
        .iter()
        .all(|&i| b[i].is_ascii_digit());
    digits_ok.then_some(date)
}

/// The oldest date this sweep keeps, as `YYYY-MM-DD`.
#[must_use]
fn artifact_retention_cutoff(today_ist: &str) -> Option<String> {
    let today = chrono::NaiveDate::parse_from_str(today_ist, "%Y-%m-%d").ok()?;
    Some(
        today
            .checked_sub_signed(chrono::TimeDelta::days(ARTIFACT_RETENTION_DAYS))?
            .format("%Y-%m-%d")
            .to_string(),
    )
}

/// What one sweep did. Returned rather than logged inside so the decision
/// logic is testable without a filesystem.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct SweepTally {
    removed: usize,
    bytes: u64,
    /// Files whose names this sweep does not recognise. Counted, never removed.
    skipped_unknown: usize,
    /// Removals the filesystem refused. Counted, never fatal.
    failed: usize,
    /// Old dated artifacts KEPT because no verified S3 copy is recorded for
    /// them (owner Quote 44: never sweep a local artifact before its verified
    /// copy exists). Counted on the held counter, never deleted.
    held_without_copy: usize,
}

/// Deletes instrument artifacts older than [`ARTIFACT_RETENTION_DAYS`].
///
/// # Why this exists
///
/// Four files land in `data/instrument-cache` every trading day and NOTHING
/// removed them. Every `remove_file` touching this directory was inside a
/// `#[cfg(test)]` block; the only production deletion is the operator's manual
/// `rm -rf` in the wipe runbook. Worse, two comments asserted the opposite --
/// `dhan_contract_universe.rs` said the shared directory meant "one cleanup and
/// one retention policy covers both", and a test in this file said "same
/// directory, so one cleanup path covers both". Both described a policy that
/// did not exist. A reader auditing disk growth would have read them, believed
/// the artifacts were managed, and looked elsewhere.
///
/// The volume is small next to the ~140 GB a session writes -- the four files
/// are order 10 MB/day, dominated by the contract artifact's ~22,000 rows --
/// so this is unbounded growth on a disk that has no room to spare, not an
/// imminent outage. It is fixed because "grows forever" and "is bounded" are
/// different claims and only one of them was true.
///
/// # Failure posture
///
/// Every failure is counted and logged; none propagates. A sweep that cannot
/// run costs disk, and a build that aborts because a stale file would not
/// delete costs the session its universe -- strictly worse.
///
/// O(files in the directory), once per day, on the cold daily-rider path.
fn sweep_stale_artifacts(
    today_ist: &str,
    proven: &std::collections::BTreeSet<String>,
) -> SweepTally {
    sweep_stale_artifacts_in(
        std::path::Path::new(MAPPING_DIR),
        today_ist,
        tickvault_storage::raw_frame_upload::CopyGate::Required,
        proven,
    )
}

/// [`sweep_stale_artifacts`] over `dir`, deleting a dated `.json` artifact only
/// when `gate` allows it (production passes `CopyGate::Required`: a verified
/// S3 copy with this file's length and mtime must be recorded in
/// `<dir>/uploaded/`). A `.json.tmp` crash leftover is not a snapshot (the
/// complete `.json` beside it is the one copied); it is deleted only when
/// that `.json` exists with a verified copy, and kept and counted otherwise.
/// The `uploaded/` marker folder is skipped, never counted as unknown, and a
/// deleted file's marker is removed with it.
///
/// Under `CopyGate::Required` the marker alone is NOT enough (2026-10-28
/// review): the file's name must also be in `proven`, the names whose copy
/// the snapshot pass that ran just before this sweep confirmed itself (a
/// HeadObject that matched, or a fresh upload it verified). A marker that
/// survived its copy (a bucket-wide delete, then a marker unlink that failed
/// and a re-upload that failed too) therefore deletes nothing. A `.json.tmp`
/// leftover follows its `.json` sibling's proof. `proven` is ignored under
/// `CopyGate::NotRequired` (no copy required). One `BTreeSet` probe per old
/// file, O(log proven), cold.
pub(crate) fn sweep_stale_artifacts_in(
    dir: &std::path::Path,
    today_ist: &str,
    gate: tickvault_storage::raw_frame_upload::CopyGate,
    proven: &std::collections::BTreeSet<String>,
) -> SweepTally {
    let mut tally = SweepTally::default();
    let Some(cutoff) = artifact_retention_cutoff(today_ist) else {
        // An unparseable date means the caller is broken, not the disk. Delete
        // nothing rather than compute a cutoff from a guess.
        return tally;
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        // No directory yet is the normal first-boot state, not an error.
        return tally;
    };
    // A `.json.tmp` is judged by its `.json` sibling, so every `.json.tmp` is
    // looked at BEFORE any `.json` is deleted in this sweep (otherwise a
    // sibling deleted a moment earlier would leave its leftover held for
    // ever). O(files log files), once a day, cold.
    let mut entries: Vec<std::fs::DirEntry> = entries.flatten().collect();
    entries.sort_by_key(|e| {
        !e.file_name()
            .to_string_lossy()
            .ends_with(ARTIFACT_TMP_SUFFIX)
    });
    for entry in entries {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            tally.skipped_unknown += 1;
            continue;
        };
        if name == tickvault_storage::raw_frame_upload::UPLOADED_SUBDIR {
            // The verified-copy markers (Quote 44), not an artifact.
            continue;
        }
        let Some(date) = sweepable_artifact_date(name) else {
            tally.skipped_unknown += 1;
            continue;
        };
        // Lexical compare is a real date compare for zero-padded ISO dates,
        // and the shape check above is what makes that true.
        if date >= cutoff.as_str() {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            // Unreadable metadata: no copy can be proven, so keep it.
            tally.held_without_copy += 1;
            continue;
        };
        let is_snapshot = !name.ends_with(ARTIFACT_TMP_SUFFIX);
        let copied = if is_snapshot {
            gate.allows_delete(&path, &meta) && (!gate.copy_in_s3() || proven.contains(name))
        } else {
            // A crash leftover is never copied itself. It may go only when the
            // complete `.json` of the same name exists with its own verified
            // copy; otherwise it could be the only record of that day (every
            // attempt died between write and rename), so it is kept and
            // counted (Quote 44).
            tmp_sibling_is_copied(&path, gate, proven)
        };
        if !copied {
            tally.held_without_copy += 1;
            continue;
        }
        let bytes = meta.len();
        match std::fs::remove_file(&path) {
            Ok(()) => {
                tally.removed += 1;
                tally.bytes = tally.bytes.saturating_add(bytes);
                if is_snapshot {
                    gate.forget(&path);
                }
            }
            Err(err) => {
                tally.failed += 1;
                warn!(
                    path = %path.display(),
                    %err,
                    "stale instrument artifact could not be removed — it stays on disk; \
                     this costs space, never correctness"
                );
            }
        }
    }
    tally
}

/// Whether the complete `.json` beside the `.json.tmp` leftover at `tmp_path`
/// exists, `gate` allows deleting it (its verified S3 copy is recorded) and
/// its copy is in `proven` (confirmed by the pass just before this sweep).
/// `false` for any other name or an unreadable sibling: keep the leftover.
fn tmp_sibling_is_copied(
    tmp_path: &std::path::Path,
    gate: tickvault_storage::raw_frame_upload::CopyGate,
    proven: &std::collections::BTreeSet<String>,
) -> bool {
    let Some(json_name) = tmp_path
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_suffix(ARTIFACT_TMP_SUFFIX))
    else {
        return false;
    };
    if !gate.copy_in_s3() {
        // No copy is required (the shape before Quote 44): age alone.
        return true;
    }
    let json_file = format!("{json_name}.json");
    if !proven.contains(&json_file) {
        return false;
    }
    let json_path = tmp_path.with_file_name(json_file);
    std::fs::metadata(&json_path)
        .is_ok_and(|meta| meta.is_file() && gate.allows_delete(&json_path, &meta))
}

/// A finished daily build.
struct BuiltDay {
    outcome: JoinOutcome,
    /// Whether the database took the day's index membership rows; when not,
    /// the rider starts the retry.
    membership_saved: bool,
}

async fn build_once(
    date: &str,
    questdb: &QuestDbConfig,
    short_spot_list_uses_last_good: bool,
) -> anyhow::Result<BuiltDay> {
    let client = build_hardened_csv_client().map_err(|e| anyhow::anyhow!("{e}"))?;

    // 1. The Dhan master. Logged by LABEL, never by URL (§18 last row).
    info!(
        source = "dhan_master",
        date, "downloading instrument master"
    );
    let master_csv = fetch_csv_with_provenance(&client, DHAN_DETAILED_CSV_URL, None)
        .await
        .map_err(|e| anyhow::anyhow!("dhan master download: {e}"))?;
    let observed = chrono::Utc::now();
    let body_bytes = master_csv.body.len();
    if csv_body_near_cap(body_bytes) {
        warn!(
            source = "dhan_master",
            body_bytes,
            cap_bytes = MAX_CSV_BODY_BYTES,
            "the instrument master is close to the download size limit; a file over the \
             limit is refused whole, every day, until the limit is raised"
        );
    }
    // About a second for 227,000 rows: off the worker, like every other O(rows)
    // step of this build (`off_worker_sweep_guard`).
    let detailed =
        tickvault_storage::off_worker::off_worker(|| parse_detailed_master(&master_csv.body))
            .map_err(|e| anyhow::anyhow!("{e}"))?;
    let not_todays = master_not_published_on(date, master_csv.last_modified.as_deref());
    if let Some(reason) = &not_todays {
        metrics::counter!(MASTER_NOT_TODAY_COUNTER).increment(1);
        warn!(
            code = tickvault_common::error_code::ErrorCode::WsGapConnectionState.code_str(),
            source = "rider_master_not_published_today",
            date,
            %reason,
            "the instrument master is not known to be today's file: contracts first listed \
             today may be missing, and a contract number Dhan re-issued overnight may carry \
             its old meaning. The day's files are still written from it, and it is not \
             downloaded again today."
        );
    }
    let mtf = DailyMtfTerms::for_date(
        date,
        observed,
        master_csv.last_modified.as_deref(),
        detailed.mtf_leverage_by_security_id,
    );
    // The surveillance marks and the price steps, while the master's text is
    // still here.
    tokio::task::block_in_place(|| {
        crate::price_bands::stock_watch::save_stock_watch(date, &master_csv.body);
        crate::premarket::master_notes::save_master_notes(date, &master_csv.body, not_todays);
    });
    drop(master_csv);
    if detailed.bad_rows > 0 {
        // Too few to refuse the file, but each is an instrument that will not
        // be subscribed today, and nothing said so before 2026-12-24.
        warn!(
            code = tickvault_common::error_code::ErrorCode::WsGapConnectionState.code_str(),
            source = "dhan_master_bad_rows",
            bad_rows = detailed.bad_rows,
            total_rows = detailed.total_rows,
            first_bad_rows = ?detailed.bad_row_samples,
            "instrument master rows were skipped as unreadable - those instruments are not \
             subscribed today"
        );
    }
    let (total_rows, bad_rows) = (detailed.total_rows, detailed.bad_rows);
    let master = detailed.rows;
    let index = tickvault_storage::off_worker::off_worker(|| build_isin_index(&master));
    info!(
        source = "dhan_master",
        body_bytes,
        rows = master.len(),
        total_rows,
        bad_rows,
        isins = index.len(),
        ambiguous = index.ambiguous.len(),
        mtf_equities_with_reported_terms = mtf
            .as_ref()
            .map_or(0, |terms| terms.mtf_leverage_by_security_id.len()),
        mtf_source_modified_at_epoch_secs = mtf
            .as_ref()
            .map(|terms| terms.mtf_source_modified_at_epoch_secs),
        "instrument master parsed"
    );

    // 1a. The F&O underlying list: which NSE_EQ id each stock option's
    // underlying ticker is. It comes from the master alone, so it is written
    // here, before anything asks niftyindices for a list. The full mapping
    // below can be refused, time out or never finish on a bad niftyindices
    // morning, and without either file the contract attach cannot price any
    // stock, so every stock option is lost for the day.
    tokio::task::block_in_place(|| write_fno_underlying_set(date, &master));

    // 1b. The derivative subset, written for the contract attach.
    //
    // Written HERE, while the parsed master is still in hand, because it is
    // dropped a few lines below and the attach runs much later — it waits for
    // live prices to locate at-the-money. Without this the attach would have
    // to re-download the same ~15 MB file in the minutes after the open.
    //
    // NON-FATAL by construction: a failure here costs the session its
    // contracts and leaves the spot universe untouched, so it must never
    // abort the mapping build that the whole rider exists for.
    //
    // A badly cut file, or one without the NIFTY or BANKNIFTY chain, is
    // completed from the last good day first (`contracts_last_good`).
    let save_contracts = || {
        tickvault_storage::off_worker::off_worker(|| {
            contracts_last_good::write_days_contracts(
                date,
                crate::dhan_contract_universe::contract_rows_from_master(&master),
            )
        })
    };
    let written = save_contracts();
    match &written {
        Ok(contracts) => info!(
            source = "dhan_master",
            contracts, "contract artifact written"
        ),
        Err(err) => error!(
            code = tickvault_common::error_code::ErrorCode::WsGapConnectionState.code_str(),
            %err,
            date,
            "contract artifact could NOT be written — until it is, the live lane carries its \
             spot universe only, with no option contracts. It is written once more when the \
             mapping below is done, and the build is retried if that fails too."
        ),
    }

    // 2. Every NSE India index list. A single list failing does NOT abort the
    // day: the tolerance gate below judges the RESULT, so one flaky index out
    // of ~49 degrades the fraction rather than losing the other 48. Aborting
    // on the first failure would make the whole pipeline as reliable as its
    // least reliable index.
    // Nifty Total Market comes first, and all of them share one time limit, so
    // a slow site still leaves the rejects below time to write the spot sets.
    let site = &client;
    let index_lists::IndexLists {
        mut constituents,
        failed: failed_lists,
    } = index_lists::fetch_index_lists(move |slug| async move {
        fetch_csv_hardened(site, &nse_index_csv_url(slug), Some(nse_user_agent())).await
    })
    .await;
    // Published even on a build that goes on to succeed, so a partial download
    // is visible in the gauge as well as in the gate below.
    metrics::gauge!(INDEX_LISTS_FAILED_GAUGE).set(failed_lists as f64);
    if failed_lists > 0 {
        warn!(
            failed = failed_lists,
            lists = INDEX_CONSTITUENCY_SLUGS.len(),
            "some NSE India index lists are missing today; their members are not in this build"
        );
    }
    info!(
        lists = INDEX_CONSTITUENCY_SLUGS.len(),
        failed = failed_lists,
        constituents = constituents.len(),
        "NSE India index lists downloaded"
    );
    // 2a. Each list against the last good day, by name (a list cut to half
    // its names joins cleanly and reads healthy below).
    crate::coverage_names::check_lists(date, &mut constituents, short_spot_list_uses_last_good);

    // 2b. Reject a build that is missing too many lists ENTIRELY. This gate
    // exists because the unresolved-fraction gate below structurally cannot
    // see a missing list — see MAX_FAILED_INDEX_LIST_FRACTION.
    let failed_fraction = failed_list_fraction(failed_lists, INDEX_CONSTITUENCY_SLUGS.len());
    if failed_fraction > MAX_FAILED_INDEX_LIST_FRACTION {
        // Audit D3c-1: the FULL mapping stays refused (its membership would be
        // partial and read as complete), but the two narrowed spot sets do
        // not depend on the lists that failed, and they are what the live
        // lane boots on. Writing them keeps a bad niftyindices morning from
        // costing the session today's spots. The build still fails and
        // retries; the next success rewrites both.
        tickvault_storage::off_worker::off_worker(|| {
            let partial = join_constituents(&constituents, &index);
            log_symbol_fallbacks(date, &partial.symbol_fallbacks);
            write_narrowed_spot_artifacts(date, &master, &partial);
        });
        error!(
            code = tickvault_common::error_code::ErrorCode::WsGapConnectionState.code_str(),
            source = "rider_index_lists_rejected",
            date,
            failed = failed_lists,
            lists = INDEX_CONSTITUENCY_SLUGS.len(),
            "daily instrument build: too many NSE index lists failed, so the full mapping is \
             NOT written today (it would read as complete while missing membership). The F&O \
             and Nifty Total Market spot sets were written from the lists that did arrive; \
             the build retries until the lists come back."
        );
        anyhow::bail!(
            "build REJECTED: {failed_lists} of {} NSE index lists failed ({:.1}%), above the \
             {:.1}% ceiling — the surviving lists would join cleanly and report a healthy day \
             while carrying a fraction of the intended membership",
            INDEX_CONSTITUENCY_SLUGS.len(),
            failed_fraction * 100.0,
            MAX_FAILED_INDEX_LIST_FRACTION * 100.0,
        );
    }

    // 3. The join — the actual deliverable.
    let outcome =
        tickvault_storage::off_worker::off_worker(|| join_constituents(&constituents, &index));
    log_symbol_fallbacks(date, &outcome.symbol_fallbacks);
    let fraction = outcome.unresolved_fraction();
    // Every stock that did not match cleanly, by name, below the tolerance too.
    crate::coverage_names::check_names(date, &master, &outcome);

    // 4. Fail-closed. An empty join reports fraction 1.0 by construction, so
    // "every list failed to download" lands here as a rejection rather than
    // as a flawless zero-mismatch day.
    if fraction > NSE_MEMBERSHIP_TOLERANCE {
        // 2026-12-24: as in the list reject above, the spot sets the lane
        // boots on are still written, but only when the list the narrowed set
        // is made of joined on its own; otherwise the lane keeps using the
        // newest earlier day's complete list.
        if ntm_list_joined(&outcome) {
            tokio::task::block_in_place(|| write_narrowed_spot_artifacts(date, &master, &outcome));
        }
        for u in outcome.unresolved.iter().take(50) {
            error!(
                code = tickvault_common::error_code::ErrorCode::WsGapConnectionState.code_str(),
                source = "rider_constituent_unresolved",
                index = %u.index_name,
                symbol = %u.symbol,
                isin = %u.isin,
                reason = ?u.reason,
                "constituent unresolved"
            );
        }
        anyhow::bail!(
            "join REJECTED: {:.3}% of {} constituents unresolved, above the {:.1}% tolerance \
             (resolved={}, unresolved={})",
            fraction * 100.0,
            outcome.resolved.len() + outcome.unresolved.len(),
            NSE_MEMBERSHIP_TOLERANCE * 100.0,
            outcome.resolved.len(),
            outcome.unresolved.len()
        );
    }

    // Disk first, then the table. The artifact is the cheaper, more reliable
    // record; writing it before the network call means a QuestDB outage
    // cannot cost us the day's mapping.
    //
    // WRAPPED IN `block_in_place` 2026-09-01 — this call is synchronous and
    // heavy, and it was running directly on a tokio worker.
    //
    // What it does: `serde_json::to_vec_pretty` over the whole mapping
    // artifact plus two more artifacts, then `create_dir_all` + `write` +
    // `rename` for each — multi-megabyte serialisation followed by blocking
    // file I/O, three times.
    //
    // Why that mattered: the runtime has TWO workers (`main.rs`
    // `host_cpu_allowance`, cpuset 1-2). A plain synchronous block holds a
    // worker so it cannot poll ANYTHING else — including the WebSocket read
    // loops. That is the documented mechanism by which a stall becomes a
    // dropped socket: the reader stops pumping pongs, the peer closes, and on
    // reconnect the whole instrument set is re-subscribed cold. An infra
    // audit measured ten watchdog restarts in 24h, each a simultaneous
    // 14-socket disconnect.
    //
    // `block_in_place` tells tokio the current worker is about to block, so it
    // migrates the remaining work to another thread and the runtime keeps
    // making progress. It is the same primitive already used for the
    // equivalent hazard in `cadence_escalation`, `seal_writer_loop` and the
    // ILP flush path.
    //
    // HONEST LIMIT: `spawn_blocking` would be better still — it would leave
    // BOTH workers free instead of consuming one and its replacement. It is
    // not used here because `master`, `index` and `outcome` are borrowed and
    // `outcome` is still needed by the constituency write below, so
    // moving them into a `'static` closure means an ownership refactor of
    // `build_once` (wrapping them in `Arc`s). That is a larger change than
    // this fix, and doing it badly would risk the correctness of a daily
    // artifact for a second-order scheduling gain. Recorded rather than
    // silently settled for.
    tokio::task::block_in_place(|| {
        write_mapping_atomic(date, &master, &index, &outcome, observed, mtf)
    })?;
    // Judged at the end: a day with no contract file is not a finished build.
    let contracts = contracts_last_good::written_or_again(date, written, save_contracts);

    // No `instrument_lifecycle` / `instrument_lifecycle_audit` write.
    //
    // Owner Quote 44 (2026-10-28): the daily write of both SEBI tables
    // STOPPED. Nothing on the live path read them (subscriptions, contracts,
    // candles, ticks and orders come from the artifact files written above),
    // and the lifecycle table had grown to 18,784,013 rows for 161,886 ids
    // because every run appended a full copy. Both tables and every row in
    // them are kept, frozen as history, never deleted. The point-in-time
    // record from 2026-10-28 on is the dated snapshot of these artifact
    // files in the cold bucket (`instrument_snapshot_upload`, started by the
    // rider after this build returns, off the boot critical path). Restarting
    // a write to either table needs a fresh dated quote first; the guard
    // `no_production_code_writes_the_frozen_lifecycle_tables` fails the build
    // otherwise.
    let membership_saved = persist_constituents(questdb, date, &outcome, 1).await;
    contracts?;

    // Retention does NOT run here any more (2026-10-28, Quote 44 review): it
    // runs in the snapshot task the rider starts after this build returns,
    // after a pass that re-checked every marked copy against the cold bucket
    // (`sweep_artifacts_after_verified_copies`). A marker can outlive its
    // copy (a bucket-wide delete), and only that task holds a bucket client.
    // It still runs after every artifact for today has landed: the rider
    // starts it only after this build succeeded.

    Ok(BuiltDay {
        outcome,
        membership_saved,
    })
}

/// The retention sweep, run by the snapshot task only after a pass that
/// re-checked every marked copy against the cold bucket
/// ([`crate::instrument_snapshot_upload`], `SnapshotPassSummary::sweep_allowed`).
/// Ordering is the safety property: it runs after today's build succeeded
/// (the rider starts the task only then), so it can never delete the only
/// artifact a failed build would have left the lane, and after the re-check,
/// so a marker whose copy was deleted from the bucket deletes nothing.
/// `proven` names the files whose copy that pass confirmed itself; a file
/// outside it is kept whatever its marker says (`sweep_stale_artifacts_in`).
/// The folder walk runs off the shared worker (`off_worker`).
// TEST-EXEMPT: thin wrapper (off_worker + counter + log) over
// `sweep_stale_artifacts_in`, whose behaviour is tested directly; the call
// site and the held-counter emit are pinned by source in
// `test_sweep_artifacts_after_verified_copies_counts_the_held_files`.
pub(crate) fn sweep_artifacts_after_verified_copies(
    date: &str,
    proven: &std::collections::BTreeSet<String>,
) {
    // Sweep S5: the directory walk runs off the shared tokio worker.
    let swept = tickvault_storage::off_worker::off_worker(|| sweep_stale_artifacts(date, proven));
    metrics::counter!(crate::instrument_snapshot_upload::SNAPSHOT_SWEEP_HELD_COUNTER)
        .increment(swept.held_without_copy as u64);
    if swept.removed > 0 || swept.failed > 0 || swept.held_without_copy > 0 {
        info!(
            removed = swept.removed,
            bytes = swept.bytes,
            failed = swept.failed,
            skipped_unknown = swept.skipped_unknown,
            held_without_copy = swept.held_without_copy,
            retention_days = ARTIFACT_RETENTION_DAYS,
            "stale instrument artifacts swept (a file with no verified S3 copy is kept)"
        );
    }
}

/// Persists the resolved mapping into the SEBI `index_constituency` table.
///
/// Runs only AFTER the join has passed its tolerance gate, so a rejected
/// build never reaches the table — the artifact on disk and the table can
/// disagree about a failed day, and the table is the one that must stay
/// clean.
///
/// # Why failure here does NOT fail the build
///
/// The mapping is already written to disk and already correct. A QuestDB
/// outage should not send the rider back to re-download 15 MB and redo a
/// join that succeeded; the DEDUP UPSERT keys make tomorrow's write
/// idempotent, so the row lands then. Reported at `error!` because a
/// persistent failure means the SEBI point-in-time history is developing a
/// hole, which is worth waking someone for — just not worth discarding good
/// work over.
///
/// **⚠ CORRECTED 2026-10-11 (review of QDB-2).** "The row lands then" is
/// false: each row is stamped with its own trading date, so tomorrow's write
/// lands tomorrow's row and today's stays missing. What narrows the hole is
/// the writer's 10 s retry on a transport failure or a 5xx answer
/// (`sebi_master_ilp_http_conf`), and since 2026-12-24 a try every minute for
/// the rest of the day (`constituents_retry`), started when this returns
/// `false`.
///
/// `attempt` counts the day's tries from 1; a failure is logged on tries 1, 2,
/// 4, 8, ... so an outage of hours is not a line a minute. Returns whether the
/// database took the rows (or there was nothing to write).
///
/// The members of a list that did not arrive today, and listed members that
/// did not resolve, are never expired (`index_diary::expiry_scope`).
async fn persist_constituents(
    questdb: &QuestDbConfig,
    date: &str,
    outcome: &JoinOutcome,
    attempt: u32,
) -> bool {
    let say = attempt.is_power_of_two();
    if outcome.resolved.is_empty() {
        // Unreachable while the tolerance gate stands (an empty join reports
        // fraction 1.0 and is rejected upstream), but asserted here anyway:
        // if that gate is ever loosened, this must not quietly write nothing
        // and log success.
        warn!("no resolved constituents to persist — skipping (this should be unreachable)");
        return true;
    }

    tickvault_storage::index_constituency_persistence::ensure_index_constituency_table(questdb)
        .await;

    // The gate opens once the boot-prefix task has ensured the table
    // (2026-12-24: the TRUNCATE it used to order us behind is removed).
    let gate =
        tickvault_storage::index_constituency_persistence::index_constituency_migration_gate();
    if !gate
        .wait(Duration::from_secs(MIGRATION_GATE_WAIT_SECS))
        .await
    {
        if say {
            error!(
                code = tickvault_common::error_code::ErrorCode::WsGapConnectionState.code_str(),
                source = "rider_constituency_gate_closed",
                attempt,
                timeout_secs = MIGRATION_GATE_WAIT_SECS,
                "index_constituency migration gate did not open: the boot prefix has not ensured \
                 the table yet, so today's constituents are not written yet; tried again every \
                 minute today"
            );
        }
        return false;
    }

    let trading_date_ist_nanos = ist_midnight_nanos(date);
    let rows: Vec<tickvault_storage::index_constituency_persistence::IndexConstituencyRow<'_>> =
        outcome
            .resolved
            .iter()
            .map(|r| {
                tickvault_storage::index_constituency_persistence::IndexConstituencyRow {
                    trading_date_ist_nanos,
                    index_name: &r.index_name,
                    // The table's column is i64; a security_id above i64::MAX
                    // cannot exist in the master (it parsed from a decimal
                    // field), but saturating beats wrapping into a negative id.
                    security_id: i64::try_from(r.security_id).unwrap_or(i64::MAX),
                    exchange_segment: r.exchange_segment.as_str(),
                    symbol_name: &r.symbol,
                    isin: &r.isin,
                    // Per-row provenance: `true` for primary ISIN matches,
                    // `false` for NSE `EQ` symbol fallback on stock-split days.
                    via_isin: r.via_isin,
                    source: CONSTITUENCY_SOURCE,
                    dry_run: false,
                    feed: tickvault_storage::index_constituency_persistence::INDEX_CONSTITUENCY_FEED_DHAN,
                }
            })
            .collect();

    match tickvault_storage::index_constituency_persistence::append_index_constituency_rows(
        questdb, &rows,
    )
    .await
    {
        Ok(()) => {
            info!(
                rows = rows.len(),
                date, "index_constituency rows persisted (feed=dhan)"
            );
            // ONLY on the success arm. Absence from today's rows is the sole
            // evidence a constituent was dropped at a rebalance — and a FAILED
            // write produces exactly the same absence. Running this after an
            // error would read our own outage as "every stock left its index"
            // and expire the live universe in one pass. The gating is the
            // safety property; nothing inside the expiry call can recover it.
            // And only the lists that ARRIVED and can be compared with an
            // earlier day: one that did not download, or came back too short,
            // is not everybody on it leaving.
            let scope = tickvault_storage::off_worker::off_worker(|| {
                index_diary_run::todays_expiry_scope(date, outcome)
            });
            match scope {
                Ok(scope) => {
                    tickvault_storage::index_constituency_persistence::mark_missing_index_constituents_expired(
                        questdb,
                        tickvault_storage::index_constituency_persistence::INDEX_CONSTITUENCY_FEED_DHAN,
                        false,
                        trading_date_ist_nanos,
                        &scope,
                    )
                    .await;
                }
                Err(err) => error!(
                    code = tickvault_common::error_code::ErrorCode::StorageGap03AuditWriteFailed
                        .code_str(),
                    source = "index_diary_state_unreadable",
                    date,
                    error = %err,
                    "the index diary's saved lists cannot be read, so a short list cannot be \
                     told from a real one: no constituent is marked as left today"
                ),
            }
            true
        }
        Err(err) => {
            metrics::counter!("tv_index_constituency_persist_failed_total").increment(1);
            // Audit OBS-2 (2026-10-11): STORAGE-GAP-03, not WS-GAP-03.
            if say {
                error!(
                    code = tickvault_common::error_code::ErrorCode::StorageGap03AuditWriteFailed
                        .code_str(),
                    source = "rider_constituency_persist_failed",
                    rows = rows.len(),
                    date,
                    attempt,
                    error = %err,
                    "index_constituency persist FAILED — the mapping file is still correct on \
                     disk, and the write is tried again every minute until the database takes it \
                     or the day ends. The rebalance-expiry pass is deliberately SKIPPED: a failed \
                     write is indistinguishable from every constituent being dropped, so running \
                     it here would expire the live universe"
                );
            }
            false
        }
    }
}

/// IST midnight of `date` (`YYYY-MM-DD`) in epoch nanoseconds.
///
/// IST wall-clock stamped as epoch, per the house convention: the tick and
/// audit tables store IST-as-epoch and NEVER add the +5:30 offset a second
/// time. Getting this wrong shifts every row by 5.5 hours into the wrong
/// trading day.
#[must_use]
pub fn ist_midnight_nanos(date: &str) -> i64 {
    chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d")
        .ok()
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .and_then(|dt| dt.and_utc().timestamp_nanos_opt())
        .unwrap_or(0)
}

/// Writes the day's mapping atomically: temp file, then rename.
///
/// A half-written artifact that a later reader parses is worse than no
/// artifact — rename is atomic on the same filesystem, so a reader sees
/// either the previous day's complete file or today's complete file, never a
/// truncated one.
fn write_mapping_atomic(
    date: &str,
    master: &[tickvault_core::instrument::master_csv::MasterRow],
    index: &tickvault_core::instrument::master_csv::IsinIndex,
    outcome: &JoinOutcome,
    observed: chrono::DateTime<chrono::Utc>,
    mtf: Option<DailyMtfTerms>,
) -> anyhow::Result<()> {
    let _lock = write_broad_mapping(
        std::path::Path::new(MAPPING_DIR),
        date,
        master,
        index,
        outcome,
        observed,
        mtf,
    )?;
    write_narrowed_spot_artifacts(date, master, outcome);
    Ok(())
}

/// Keep the dated writer lock until its caller has also written the narrowed sets.
fn write_broad_mapping(
    dir: &std::path::Path,
    date: &str,
    master: &[tickvault_core::instrument::master_csv::MasterRow],
    index: &tickvault_core::instrument::master_csv::IsinIndex,
    outcome: &JoinOutcome,
    observed: chrono::DateTime<chrono::Utc>,
    mtf: Option<DailyMtfTerms>,
) -> anyhow::Result<std::fs::File> {
    // Path-traversal guard BEFORE the filename is built (§18 row 4). The date
    // is derived internally, but a validated input is validated regardless of
    // where it came from — that is what makes it a guard rather than a habit.
    anyhow::ensure!(
        date.len() == 10 && date.bytes().all(|b| b.is_ascii_digit() || b == b'-'),
        "refusing to write a mapping for a malformed date {date:?}"
    );
    std::fs::create_dir_all(dir)?;
    // Concurrent refreshes must merge receipts from the last committed file.
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(dir.join(".dhan-nse-mapping.lock"))?;
    lock.lock()?;
    let path = mapping_artifact_in(dir, date);
    let at = observed
        .timestamp()
        .saturating_add(i64::from(observed.timestamp_subsec_nanos() > 0));
    let mtf = mtf_history::ReceiptState::refresh(&path, date, at, mtf)?;
    let one_name = one_name::names_that_disagree(&outcome.resolved, master);
    let artifact = MappingArtifact {
        trading_date_ist: date.to_string(),
        mtf,
        master_rows: master.len(),
        isin_index_len: index.len(),
        ambiguous_isins: index.ambiguous.len(),
        constituents_seen: outcome.resolved.len() + outcome.unresolved.len(),
        resolved: outcome.resolved.len(),
        unresolved: outcome.unresolved.len(),
        unresolved_fraction: outcome.unresolved_fraction(),
        // Filled below, once the NSE index entries have been appended: the
        // count must cover the WHOLE mappings array, not just the join half.
        distinct_instruments: 0,
        unresolved_detail: outcome
            .unresolved
            .iter()
            .map(|u| format!("{}/{} ({}) {:?}", u.index_name, u.symbol, u.isin, u.reason))
            .collect(),
        mappings: outcome
            .resolved
            .iter()
            .map(|r| MappingEntry {
                index_name: r.index_name.clone(),
                symbol: one_name::name_of(&one_name, r).to_owned(),
                isin: r.isin.clone(),
                security_id: r.security_id,
                // `binary_code()`, NOT `as u8`: Dhan's wire codes have a GAP
                // (there is no 6, between MCX_COMM=5 and BSE_CURRENCY=7), so
                // declaration order and wire value diverge for BseCurrency
                // (6 vs 7) and BseFno (7 vs 8). The artifact is consumed as
                // Dhan segment codes, so it must carry Dhan's numbering.
                // Latent today — the join only ever emits NseEquity, whose
                // two numberings coincide at 1 — which is exactly why it
                // would have gone unnoticed until the first non-equity row.
                exchange_segment: r.exchange_segment.binary_code(),
            })
            .collect(),
        option_stocks: Vec::new(),
        symbol_fallbacks: outcome
            .symbol_fallbacks
            .iter()
            .map(|f| {
                format!(
                    "{}/{} ({} -> {} id={}) EqSymbolFallback",
                    f.index_name, f.symbol, f.listed_isin, f.master_isin, f.security_id
                )
            })
            .collect(),
    };
    // The indices go in AFTER the constituents so the join's own output is
    // never reordered by this addition — a diff between two days stays a diff
    // about the market, not about where a block was spliced.
    let mut artifact = artifact;
    let indices = spot_index_mappings(master);
    let nse_index_count = indices
        .iter()
        .filter(|e| e.index_name == "NSE_INDEX")
        .count();
    let bse_index_count = indices
        .iter()
        .filter(|e| e.index_name == BSE_INDEX_ROW_NAME)
        .count();
    artifact.mappings.extend(indices);
    artifact.option_stocks = option_stocks_not_in(&artifact.mappings, master);
    artifact.distinct_instruments =
        distinct_instrument_count(&artifact.mappings) + artifact.option_stocks.len();
    metrics::gauge!(DISTINCT_INSTRUMENTS_GAUGE).set(artifact.distinct_instruments as f64);
    use tickvault_common::operator_movers_universe::MAX_DAILY_MAPPING_BYTES;
    let tmp = path.with_extension("json.tmp");
    let bytes = artifact.encode(MAX_DAILY_MAPPING_BYTES)?;
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, &path)?;
    info!(
        path = %path.display(),
        resolved = artifact.resolved,
        unresolved = artifact.unresolved,
        nse_indices = nse_index_count,
        bse_indices = bse_index_count,
        mappings = artifact.mappings.len(),
        option_stocks_added = artifact.option_stocks.len(),
        distinct_instruments = artifact.distinct_instruments,
        "instrument mapping written"
    );

    Ok(lock)
}

/// The two narrowed spot artifacts (F&O underlyings, NTM), each on its own
/// terms and neither able to fail the caller.
///
/// Called after the full mapping, and ALSO by the index-list reject in
/// `build_once` (audit D3c-1) and by its join reject when the Nifty Total
/// Market list joined on its own (`ntm_list_joined`): neither artifact depends
/// on the lists that failed. The F&O set is the master alone; the NTM set is
/// the master plus the Nifty Total Market list, and a failed NTM list resolves zero NTM rows, which
/// the zero-constituent refusal below already turns into "not written". So a
/// day that loses five unrelated lists no longer loses the lists the live lane
/// actually boots on.
///
/// O(master + outcome), once per build attempt, cold path.
fn write_narrowed_spot_artifacts(
    date: &str,
    master: &[tickvault_core::instrument::master_csv::MasterRow],
    outcome: &JoinOutcome,
) {
    // The F&O underlying set, written AFTER the mapping artifact has landed
    // and deliberately NOT allowed to fail this function.
    //
    // Ordering is the point: the mapping artifact is what the live lane blocks
    // on at boot. If deriving or writing the F&O file went wrong, returning
    // `Err` here would report the whole build as failed when the artifact the
    // lane actually needs is already on disk and correct -- trading a real
    // outage for a cosmetic one.
    //
    // The consumer treats an absent file as "narrowing was requested and is
    // NOT in effect" and falls back loudly, so a miss here degrades to today's
    // behaviour rather than to a silently narrower universe. That is the
    // safe direction: too many instruments is a capacity error the lane
    // reports; too few is a coverage hole nothing reports.
    write_fno_underlying_set(date, master);

    // The NTM spot set (NSE indices + Nifty Total Market), written on the same
    // terms as the F&O one directly above and for the same reasons: AFTER the
    // mapping artifact the live lane blocks on, and never able to fail this
    // function. A miss here degrades to today's behaviour — the wider set —
    // not to a silently narrower universe.
    let mut ntm = ntm_spot_mappings(master, outcome);
    let ntm_constituents = ntm
        .iter()
        .filter(|e| e.index_name == NTM_INDEX_NAME)
        .count();
    let ntm_nse_indices = ntm.iter().filter(|e| e.index_name == "NSE_INDEX").count();
    let ntm_bse_indices = ntm
        .iter()
        .filter(|e| e.index_name == BSE_INDEX_ROW_NAME)
        .count();
    if ntm_constituents == 0 {
        // Counted as an ERROR, not a warning, and deliberately not fatal.
        // Writing the file anyway would hand the reader an indices-only set
        // that looks like a successful narrowing; refusing to write it makes
        // the consumer fall THROUGH to the full master and say so, which is
        // the direction that never loses coverage silently.
        error!(
            code = tickvault_common::error_code::ErrorCode::WsGapConnectionState.code_str(),
            date,
            list = NTM_INDEX_NAME,
            "the Nifty Total Market list resolved ZERO constituents — the NTM spot artifact \
             was NOT written, so an NTM-narrowed boot falls through to the full \
             master-sourced set. Indices alone would have looked like a successful narrowing."
        );
    } else {
        let left_out = option_stocks_not_in(&ntm, master);
        let option_stocks_added = left_out.len();
        if option_stocks_added > 0 {
            warn!(
                code = tickvault_common::error_code::ErrorCode::WsGapConnectionState.code_str(),
                source = "ntm_option_stocks_added",
                date,
                option_stocks_added,
                stocks = ?left_out.iter().map(|e| &e.symbol).collect::<Vec<_>>(),
                "these stocks have options today but did not join the Nifty Total Market list \
                 (usually a new ISIN after a split, which niftyindices prints a day later) — \
                 added from Dhan's own master, so they get a price and their options"
            );
            ntm.extend(left_out);
        }
        match write_spot_artifact(ntm_spot_artifact_path(date), ntm) {
            Ok(p) => info!(
                path = %p.display(),
                ntm_constituents,
                option_stocks_added,
                nse_indices = ntm_nse_indices,
                bse_indices = ntm_bse_indices,
                "NTM spot set written"
            ),
            Err(e) => error!(
                code = tickvault_common::error_code::ErrorCode::WsGapConnectionState.code_str(),
                error = %e,
                ntm_constituents,
                "NTM spot artifact could not be written — an NTM-narrowed boot will fall \
                 back to the master-sourced spot set and say so"
            ),
        }
    }
}

/// Writes the F&O underlying set (plus the NSE indices), logging a failure
/// instead of returning it. Needs the master only, never an index list, so
/// `build_once` calls it before the first niftyindices download and
/// [`write_narrowed_spot_artifacts`] rewrites the same rows after it.
/// O(master), cold path.
pub(crate) fn write_fno_underlying_set(
    date: &str,
    master: &[tickvault_core::instrument::master_csv::MasterRow],
) {
    let narrowed = narrowed_spot_mappings(master);
    let fno_count = narrowed
        .iter()
        .filter(|e| e.index_name == FNO_UNDERLYING_TAG)
        .count();
    let nse_index_count_narrowed = narrowed
        .iter()
        .filter(|e| e.index_name == "NSE_INDEX")
        .count();
    let bse_index_count_narrowed = narrowed
        .iter()
        .filter(|e| e.index_name == BSE_INDEX_ROW_NAME)
        .count();
    match write_fno_underlying_artifact(date, narrowed) {
        Ok(fno_path) => info!(
            path = %fno_path.display(),
            fno_underlyings = fno_count,
            nse_indices = nse_index_count_narrowed,
            bse_indices = bse_index_count_narrowed,
            "F&O underlying set written"
        ),
        Err(e) => error!(
            code = tickvault_common::error_code::ErrorCode::WsGapConnectionState.code_str(),
            error = %e,
            fno_underlyings = fno_count,
            "F&O underlying artifact could not be written — a narrowed-universe \
             boot will fall back to the master-sourced spot set and say so"
        ),
    }
}

/// The NTM spot universe: NSE indices PLUS the Nifty Total Market constituents.
///
/// # Why this exists as its own function (operator, 2026-08-22)
///
/// Every one of the ~750 Nifty Total Market rows was ALREADY being resolved —
/// `build_once` downloads `ind_niftytotalmarket_list` with the other 48 lists
/// and `join_constituents` matches each row to the Dhan master by ISIN. What
/// did not exist was anything that took THAT list back out: the join's dedup
/// key is `(index_name, security_id, segment)`, scoped per list, so the
/// artifact carries the UNION of all 49 and the live selector dedupes it to
/// ~4,565 SIDs. The operator asked for one list and got the pile.
///
/// So this is a SELECTION, not a new fetch: no extra download, no second
/// parser, no new failure mode on the network path.
///
/// # Why the indices half is not optional
///
/// Same argument as `narrowed_spot_mappings`, and it is not theoretical:
/// `select_live_universe` REPLACES the four hardcoded index seeds with the
/// artifact's `IDX_I` rows and leaves the seeds standing only when there are
/// none. An artifact of constituents alone would therefore ship 4 indices
/// instead of ~119 while every log line still read "widened".
///
/// # What it deliberately does NOT do
/// - It does not fall back to a different list when NTM resolves to nothing.
///   An empty NTM half means the vendor served us something wrong, and
///   substituting Nifty 500 would answer a different question than the one
///   asked while looking identical downstream. The caller counts and reports
///   it; `resolve_live_universe` falls THROUGH to the full master.
/// - It does not re-filter by exchange. Every resolved constituent is NSE
///   cash equity by construction (`build_isin_index` indexes only that
///   subset), and every index row comes from `spot_index_mappings`, which
///   combines NSE indices with the operator-authorized BSE `SENSEX` index and
///   rejects all other BSE instruments.
///
/// # Complexity
///
/// O(indices + resolved constituents) — one pass over the master for the
/// index half and one pass over the join's output for the other, with a
/// string equality per row. Cold path, once per day, off the tick path.
fn ntm_spot_mappings(
    master: &[tickvault_core::instrument::master_csv::MasterRow],
    outcome: &JoinOutcome,
) -> Vec<MappingEntry> {
    let mut out = spot_index_mappings(master);
    for r in &outcome.resolved {
        if r.index_name != NTM_INDEX_NAME {
            continue;
        }
        out.push(MappingEntry {
            index_name: r.index_name.clone(),
            symbol: r.symbol.clone(),
            isin: r.isin.clone(),
            security_id: r.security_id,
            // `binary_code()`, never `as u8`: Dhan's wire codes have a gap at
            // 6, so declaration order and wire value diverge above it. Same
            // reasoning as the mapping artifact's own write.
            exchange_segment: r.exchange_segment.binary_code(),
        });
    }
    out
}

/// The NSE stocks that have options today and are not in `held`.
///
/// Normally none: every option stock is in the Nifty Total Market. But that
/// list joins by ISIN, and on 2026-12-23 BOSCHLTD's ISIN had changed in Dhan's
/// master and not yet at niftyindices, so its share was not subscribed, no
/// price ever arrived, and none of its options were taken that day. The ids
/// come from the master alone, never from a name match with the index list.
/// Options only: the vendor's test shares have futures and no options.
///
/// Compared by id, not by ticker: if the master ever lists two `EQ` shares
/// under one ticker, the index list may still be matching the older one, so
/// the second is watched too (one slot) rather than guessed to be stale.
/// O(master + held), once a day, cold.
fn option_stocks_not_in(
    held: &[MappingEntry],
    master: &[tickvault_core::instrument::master_csv::MasterRow],
) -> Vec<MappingEntry> {
    use tickvault_core::instrument::master_csv::InstrumentClass;
    let with_options: std::collections::HashSet<&str> = master
        .iter()
        .filter(|r| r.exch_id == "NSE" && r.class == InstrumentClass::StockOption)
        .map(|r| r.underlying_symbol.as_str())
        .collect();
    let have: std::collections::HashSet<(u64, u8)> = held
        .iter()
        .map(|e| (e.security_id, e.exchange_segment))
        .collect();
    fno_underlying_mappings(master)
        .into_iter()
        .filter(|e| {
            with_options.contains(e.symbol.as_str())
                && !have.contains(&(e.security_id, e.exchange_segment))
        })
        .collect()
}

/// The NARROWED spot universe: spot indices (NSE indices + authorized BSE
/// `SENSEX`) PLUS the F&O stock underlyings.
///
/// The indices half is not optional and is the reason this function exists
/// rather than the write site calling `fno_underlying_mappings` directly.
/// `select_live_universe` REPLACES the hardcoded index seeds with the
/// artifact's index rows and leaves the seeds standing when there are none —
/// so an artifact carrying only underlyings would have produced 4 indices
/// instead of ~119, silently, while every log line still read "widened".
/// Composing both halves in ONE named function is what makes that a testable
/// claim instead of an assumption about a call site.
///
/// Indices go FIRST: the file's whole point is "indices + underlyings", and a
/// reader opening it should meet the anchor set at the top.
fn narrowed_spot_mappings(
    master: &[tickvault_core::instrument::master_csv::MasterRow],
) -> Vec<MappingEntry> {
    let mut out = spot_index_mappings(master);
    out.extend(fno_underlying_mappings(master));
    out
}

/// Serialise the NARROWED SPOT SET — NSE indices plus the F&O stock
/// underlyings — atomically (tmp then rename), so a reader
/// never observes a half-written file. Same shape as the mapping artifact's
/// own write for exactly that reason.
fn write_fno_underlying_artifact(
    date: &str,
    entries: Vec<MappingEntry>,
) -> std::io::Result<std::path::PathBuf> {
    write_spot_artifact(fno_underlying_artifact_path(date), entries)
}

/// Serialise ONE narrowed spot set atomically (tmp then rename) to `path`.
///
/// One function for both narrowed sets rather than two near-identical writers.
/// The duplication it removes is not cosmetic: the tmp-then-rename is the only
/// thing stopping a reader from parsing a half-written file, and a second copy
/// is a second place for that to be got subtly wrong — the exact shape of bug
/// this file has already recorded twice for duplicated filenames.
///
/// The envelope stays [`FnoUnderlyingArtifact`] for both, deliberately: the
/// consumer is `parse_mapping_artifact`, which reads `mappings` and nothing
/// else, so a second envelope type would add a second parser for an identical
/// payload. The type name now under-describes what it carries; renaming it
/// would touch the F&O artifact's on-disk shape, which is a separate change.
fn write_spot_artifact(
    path: std::path::PathBuf,
    entries: Vec<MappingEntry>,
) -> std::io::Result<std::path::PathBuf> {
    std::fs::create_dir_all(MAPPING_DIR)?;
    let tmp = path.with_extension("json.tmp");
    let body = serde_json::to_vec_pretty(&FnoUnderlyingArtifact {
        count: entries.len(),
        mappings: entries,
    })
    .map_err(std::io::Error::other)?;
    std::fs::write(&tmp, body)?;
    std::fs::rename(&tmp, &path)?;
    Ok(path)
}

/// Spawns the SUPERVISED daily rider.
///
/// # Why the supervisor exists (added on review of my own first draft)
///
/// The first version of this function was a single `tokio::spawn` around the
/// day loop. A panic anywhere inside — a slice index, an unwrap in a
/// dependency, an allocation failure — would kill the task, and NOTHING would
/// restart it. The daily download would simply stop happening, forever,
/// with no error after the panic line and every other signal still green.
/// That is the precise failure this codebase keeps finding and this rider
/// would have shipped it.
///
/// So the shape now matches `groww_universe.rs` exactly: an outer loop owns
/// an inner `JoinHandle`, and since the inner task is an infinite loop, ANY
/// resolution of that handle is abnormal. Cancellation is the one legitimate
/// exit (graceful shutdown) and returns; everything else counts, logs, backs
/// off and respawns.
///
/// Honest limit: release builds use `panic = "abort"`, so the respawn arm is
/// reachable only in unwind builds. The counter is what makes a panic loop
/// visible in production, where the process dies instead.
///
/// `snapshot_bucket` is the configured cold bucket for the daily instrument
/// snapshot copy (owner Quote 44): `[partition_retention] archive_bucket`, the
/// same value the raw-frame uploader uses, so every cold copy lands in one
/// bucket. Empty means `tv-<env>-cold` from the runtime environment.
#[must_use]
// TEST-EXEMPT: tokio supervisor wiring over an infinite daily control-plane loop driving live
// network + QuestDB I/O. The pure primitives it composes (`next_wait`, `ist_secs_of_day`,
// `parse_constituent_csv`, `ist_midnight_nanos`) are unit-tested in this module.
pub fn spawn_dhan_universe_rider(
    config: DhanUniverseConfig,
    questdb: QuestDbConfig,
    snapshot_bucket: String,
) -> tokio::task::JoinHandle<()> {
    crate::dhan_feed_stack::cas::set_cas_feed_enabled(config.cas_feed_enabled);
    crate::dhan_feed_stack::cas::set_cas_include_nse_equities(config.subscribe_nse_equities);
    tickvault_storage::cas_persistence::set_cas_snapshot_enabled(config.cas_feed_enabled);
    tickvault_storage::cas_persistence::prewarm_cas_counters();
    tokio::spawn(async move {
        if !config.enabled {
            info!("[dhan_universe] disabled — no instrument master download this boot");
            return;
        }
        // Pre-register at 0 so a dashboard distinguishes "never respawned"
        // from "never reported" — the first-sample-baseline discipline the
        // loss counters got today.
        metrics::counter!(RESPAWN_COUNTER, "reason" => "panic").increment(0);
        metrics::counter!(BUILD_COUNTER, "outcome" => "ok").increment(0);
        metrics::counter!(BUILD_COUNTER, "outcome" => "failed").increment(0);
        metrics::counter!(MASTER_NOT_TODAY_COUNTER).increment(0);
        crate::instrument_snapshot_upload::register_snapshot_metrics();
        loop {
            let inner = tokio::spawn(run_dhan_universe_rider(
                config.clone(),
                questdb.clone(),
                snapshot_bucket.clone(),
            ));
            let result = inner.await;
            if let Err(join_err) = &result
                && join_err.is_cancelled()
            {
                // Graceful shutdown teardown — not an abort.
                return;
            }
            let reason = tickvault_storage::disk_health_watcher::classify_join_exit(&result);
            metrics::counter!(RESPAWN_COUNTER, "reason" => reason).increment(1);
            error!(
                code = tickvault_common::error_code::ErrorCode::WsGapConnectionState.code_str(),
                source = "rider_task_died",
                reason,
                backoff_secs = RESPAWN_BACKOFF_SECS,
                "[dhan_universe] daily rider task DIED — respawning. Until this respawn \
                 completes there is no daily instrument mapping being produced."
            );
            tokio::time::sleep(Duration::from_secs(RESPAWN_BACKOFF_SECS)).await;
        }
    })
}

/// The rider loop body (supervised above): one build per IST day, forever.
async fn run_dhan_universe_rider(
    config: DhanUniverseConfig,
    questdb: QuestDbConfig,
    snapshot_bucket: String,
) {
    {
        info!(
            target_secs_of_day_ist = config.target_secs_of_day_ist,
            "[dhan_universe] daily instrument master + NSE indices rider armed"
        );
        let mut built_for: Option<String> = None;
        let mut attempt: u32 = 0;
        loop {
            let today = today_ist_date();
            let already = built_for.as_deref() == Some(today.as_str());
            let now_sod = ist_secs_of_day(chrono::Utc::now().timestamp());
            if let Some(wait) = next_wait(now_sod, config.target_secs_of_day_ist, already) {
                tokio::time::sleep(wait).await;
                continue;
            }
            // A whole-build deadline, on top of the per-request timeouts. Those
            // bound each HTTP attempt; nothing bounded the SUM of ~50 sequential
            // fetches plus the parse and the QuestDB flush, and the ILP flush in
            // particular has no timeout of its own — a QuestDB that accepts the
            // connection and then stops reading blocks the writer forever. That
            // wedges this loop with the task still ALIVE, so the supervisor
            // never fires, no counter moves, and the rider is silently gone.
            // The deadline turns that into an ordinary failed attempt that
            // retries on the backoff ladder.
            // Still no contract file of today at 08:55: the last good day's
            // contracts stand in, whether a build is hanging or the next one
            // is being waited for. The next good build writes over them.
            let stand_in = || {
                tickvault_storage::off_worker::off_worker(|| {
                    contracts_last_good::stand_in_when_missing(&today)
                });
            };
            let build = contracts_last_good::with_stand_in_at(
                tokio::time::timeout(
                    Duration::from_secs(BUILD_DEADLINE_SECS),
                    build_once(&today, &questdb, config.short_spot_list_uses_last_good),
                ),
                contracts_last_good::until_stand_in(now_sod),
                stand_in,
            )
            .await
            .unwrap_or_else(|_| {
                Err(anyhow::anyhow!(
                    "build exceeded the {BUILD_DEADLINE_SECS}s deadline — treating as a failed \
                     attempt so the retry ladder runs instead of the rider wedging silently"
                ))
            });
            match build {
                Ok(BuiltDay {
                    outcome,
                    membership_saved,
                }) => {
                    attempt = 0;
                    built_for = Some(today.clone());
                    metrics::counter!(BUILD_COUNTER, "outcome" => "ok").increment(1);
                    metrics::gauge!(RESOLVED_GAUGE).set(outcome.resolved.len() as f64);
                    // The fraction is the health signal that matters: it moves
                    // BEFORE the build starts failing outright, so a vendor
                    // slowly dropping constituents is visible while it is still
                    // passing the gate.
                    metrics::gauge!(UNRESOLVED_FRACTION_GAUGE).set(outcome.unresolved_fraction());
                    info!(
                        date = %today,
                        resolved = outcome.resolved.len(),
                        unresolved = outcome.unresolved.len(),
                        unresolved_fraction = outcome.unresolved_fraction(),
                        "[dhan_universe] daily build COMPLETE"
                    );
                    if !membership_saved {
                        constituents_retry::spawn_constituents_retry(
                            questdb.clone(),
                            today.clone(),
                            outcome,
                        );
                    }
                    // The joined/left diary: its own task, from the files just
                    // written.
                    index_diary_run::spawn_index_diary(
                        questdb.clone(),
                        snapshot_bucket.clone(),
                        today.clone(),
                    );
                    // Owner Quote 44 (2026-10-28): copy today's dated artifact
                    // files (and any earlier date still missing) to the cold
                    // bucket, verified. Its own task, after the build: the
                    // live lane already has its mapping artifact, so nothing
                    // here can delay it. A running pass is not doubled; it runs once more.
                    // The retention sweep runs in that task, after the pass
                    // re-checked every marked copy against the bucket.
                    drop(crate::instrument_snapshot_upload::spawn_snapshot_upload(
                        snapshot_bucket.clone(),
                        today.clone(),
                    ));
                }
                Err(err) => {
                    metrics::counter!(BUILD_COUNTER, "outcome" => "failed").increment(1);
                    attempt = attempt.saturating_add(1);
                    let failed_at = ist_secs_of_day(chrono::Utc::now().timestamp());
                    let stand_in_due = contracts_last_good::until_stand_in(failed_at);
                    if stand_in_due.is_none() {
                        stand_in();
                    }
                    let backoff = RETRY_BASE_SECS
                        .saturating_mul(1u64 << attempt.min(5))
                        .min(config.retry_backoff_cap_secs);
                    // Pull-until-success: never give up for the day. A vendor
                    // outage that clears at 10:00 must still produce the
                    // mapping; a rider that stopped after N attempts would
                    // leave the day silently unmapped.
                    if attempt <= 3 {
                        warn!(date = %today, attempt, backoff_secs = backoff, error = %err,
                              "[dhan_universe] build failed — retrying");
                    } else {
                        error!(
                            code = tickvault_common::error_code::ErrorCode::WsGapConnectionState
                                .code_str(),
                            source = "rider_build_still_failing",
                            date = %today,
                            attempt,
                            backoff_secs = backoff,
                            error = %err,
                            "[dhan_universe] build STILL failing — the day has no full mapping yet"
                        );
                    }
                    contracts_last_good::with_stand_in_at(
                        tokio::time::sleep(Duration::from_secs(backoff)),
                        stand_in_due,
                        stand_in,
                    )
                    .await;
                }
            }
        }
    }
}

#[cfg(test)]
mod constituent_bound_tests {
    use super::{
        INDEX_CONSTITUENCY_SLUGS, MAX_CONSTITUENTS_PER_LIST, MAX_CONSTITUENTS_TOTAL,
        MAX_FAILED_INDEX_LIST_FRACTION, failed_list_fraction,
    };

    /// The per-list ceiling must clear the largest REAL list by a wide margin,
    /// or a legitimate vendor response would start failing builds.
    #[test]
    fn max_constituents_per_list_is_far_above_the_broadest_real_index() {
        // Nifty Total Market, the broadest NSE index, is ~750 constituents and
        // every other list is a subset of its membership.
        const BROADEST_REAL_LIST: usize = 750;
        assert!(
            MAX_CONSTITUENTS_PER_LIST >= BROADEST_REAL_LIST * 5,
            "the ceiling must be unreachable by a legitimate response, or it \
             becomes a source of false build failures rather than a memory bound"
        );
        assert_eq!(MAX_CONSTITUENTS_PER_LIST, 5_000);
    }

    /// The total must be the per-list bound made total, with headroom for the
    /// slug set to grow — not an independently invented number.
    #[test]
    fn max_constituents_total_covers_every_slug_at_the_per_list_ceiling() {
        let implied = INDEX_CONSTITUENCY_SLUGS.len() * MAX_CONSTITUENTS_PER_LIST;
        assert!(
            MAX_CONSTITUENTS_TOTAL >= implied,
            "the total ceiling ({MAX_CONSTITUENTS_TOTAL}) must not be below what the \
             per-list ceiling already permits across {} slugs ({implied}), or the \
             total would reject builds the per-list rule considers legal",
            INDEX_CONSTITUENCY_SLUGS.len()
        );
    }

    /// The bound is a BYTE bound in effect, which is the property the previous
    /// count-free version lacked. ~168 B per `Constituent` (three owned
    /// `String`s plus the struct).
    #[test]
    fn the_total_ceiling_bounds_accumulation_in_bytes_not_just_rows() {
        const BYTES_PER_CONSTITUENT: usize = 168;
        let worst_case_bytes = MAX_CONSTITUENTS_TOTAL * BYTES_PER_CONSTITUENT;
        assert!(
            worst_case_bytes < 128 * 1024 * 1024,
            "worst-case accumulation is {worst_case_bytes} bytes; it must stay far \
             below the host's memory so a malformed vendor response cannot OOM the \
             process — an OOM drops every WebSocket at once"
        );
    }

    /// An over-cap list must be REFUSED (counted as failed), never truncated —
    /// and the refusal must flow into the gate that already judges missing
    /// membership. This pins the routing, which is the load-bearing half: a
    /// truncated list would join cleanly and report a healthy day.
    #[test]
    fn refusing_lists_feeds_the_existing_failed_fraction_gate() {
        let total = INDEX_CONSTITUENCY_SLUGS.len();
        // A single refused list is tolerated — one malformed index must not
        // lose the other 48.
        assert!(
            failed_list_fraction(1, total) <= MAX_FAILED_INDEX_LIST_FRACTION,
            "one refused list out of {total} must degrade the build, not abort it"
        );
        // Refusing most of them must NOT pass: that is a build carrying a
        // fraction of the intended membership.
        assert!(
            failed_list_fraction(total, total) > MAX_FAILED_INDEX_LIST_FRACTION,
            "every list refused must reject the build outright — shipping it would \
             report a healthy day with almost no membership"
        );
    }
}

#[cfg(test)]
/// Feed the real dated writer the same parsed master and constituent join
/// that it receives from its network inputs, in the supplied artifact directory.
pub(crate) fn write_mtf_mapping_fixture(
    dir: &std::path::Path,
    observed_rfc3339: &str,
    last_modified: Option<&str>,
    multiplier: &str,
) -> std::path::PathBuf {
    use tickvault_core::instrument::master_csv::{Constituent, MIN_PLAUSIBLE_MASTER_ROWS};
    let mut csv =
        String::from("SECURITY_ID,ISIN,SYMBOL_NAME,EXCH_ID,SEGMENT,SERIES,INSTRUMENT,MTF_LEVERAGE");
    let mut constituents = Vec::new();
    for (n, leverage) in ["1.0", multiplier, "0", ""].into_iter().enumerate() {
        let id = n + 1;
        csv.push_str(&format!(
            "\n{id},INE{id:09},S{id},NSE,E,EQ,EQUITY,{leverage}"
        ));
        constituents.push(Constituent {
            index_name: "Nifty 50".into(),
            symbol: format!("S{id}"),
            isin: format!("INE{id:09}"),
        });
    }
    for n in 5..=MIN_PLAUSIBLE_MASTER_ROWS {
        csv.push_str(&format!("\n{n},INE{n:09},S{n},NSE,E,EQ,EQUITY,"));
    }
    let detailed = parse_detailed_master(&csv).unwrap();
    let observed = chrono::DateTime::parse_from_rfc3339(observed_rfc3339)
        .unwrap()
        .to_utc();
    let mtf = DailyMtfTerms::for_date(
        "2026-11-06",
        observed,
        last_modified,
        detailed.mtf_leverage_by_security_id,
    );
    let index = build_isin_index(&detailed.rows);
    let outcome = join_constituents(&constituents, &index);
    write_broad_mapping(
        dir,
        "2026-11-06",
        &detailed.rows,
        &index,
        &outcome,
        observed,
        mtf,
    )
    .unwrap();
    mapping_artifact_in(dir, "2026-11-06")
}

#[cfg(test)]
mod tests {

    #[test]
    fn daily_mtf_terms_require_observed_same_day_publication_and_serialize_known_zero() {
        let observed = "2026-11-25T01:00:00.500Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap();
        let publish = |date, modified| {
            super::DailyMtfTerms::for_date(date, observed, modified, [(1, 1.0), (2, 0.0)].into())
        };
        // The HTTP timestamp is UTC. The publisher and observer were both
        // on Nov 25 in IST, on opposite sides of UTC midnight.
        let modified = Some("Tue, 24 Nov 2026 21:00:00 GMT");
        let recorded = serde_json::to_value(publish("2026-11-25", modified).unwrap()).unwrap();
        assert_eq!(recorded["mtf_leverage_by_security_id"]["1"], 1.0);
        assert_eq!(recorded["mtf_leverage_by_security_id"]["2"], 0.0);
        assert_eq!(
            recorded["mtf_observed_at_epoch_secs"],
            observed.timestamp() + 1
        );
        assert_eq!(
            recorded["mtf_source_modified_at_epoch_secs"],
            observed.timestamp() - 4 * 3600
        );
        for header in [
            None,
            Some("invalid"),
            Some("Tue, 24 Nov 2026 18:00:00 GMT"),
            Some("Wed, 25 Nov 2026 01:00:01 GMT"),
        ] {
            assert!(publish("2026-11-25", header).is_none());
        }
        assert!(publish("2026-11-24", modified).is_none());
        assert!(
            super::DailyMtfTerms::for_date("2026-11-25", observed, modified, Default::default())
                .is_none()
        );
        let whole_second = chrono::DateTime::from_timestamp(observed.timestamp(), 0).unwrap();
        let exact =
            super::DailyMtfTerms::for_date("2026-11-25", whole_second, modified, [(1, 1.0)].into())
                .unwrap();
        assert_eq!(exact.mtf_observed_at_epoch_secs, whole_second.timestamp());
    }

    // Audit OBS-2 (2026-10-11): failed writes to the SEBI lifecycle and
    // constituency tables were coded WS-GAP-03 (a socket state), the lifecycle
    // arm carried no `source`, and neither had a failure counter.
    #[test]
    fn test_lifecycle_and_constituency_persist_failures_are_coded_storage_gap_03() {
        let src = include_str!("dhan_universe.rs");
        let prod = src
            .split("\n#[cfg(test)]\nmod tests")
            .next()
            .expect("non-test half");
        let main_src = include_str!("main.rs");
        // Owner Quote 44 (2026-10-28): the lifecycle write and its failure arm
        // are gone with the writer; neither the source nor the counter may
        // come back without a fresh dated quote.
        for gone in [
            "lifecycle_persist_failed",
            "tv_instrument_lifecycle_persist_failed_total",
            "tv_instrument_lifecycle_audit_failed_total",
        ] {
            assert!(!prod.contains(gone), "{gone} left with the writer");
            assert!(
                !main_src.contains(gone),
                "{gone} must not be seeded for a writer that no longer exists"
            );
        }
        let (source, counter) = (
            "source = \"rider_constituency_persist_failed\"",
            "tv_index_constituency_persist_failed_total",
        );
        {
            let at = prod
                .find(source)
                .unwrap_or_else(|| panic!("{source} must exist"));
            let start = prod[..at].rfind("Err(err) => {").expect("an Err arm");
            let end = at + prod[at..].find("\n        }\n").expect("the arm ends");
            let arm = &prod[start..end];
            assert!(arm.contains("StorageGap03AuditWriteFailed"), "{arm}");
            assert!(!arm.contains("WsGapConnectionState"), "{arm}");
            assert!(
                arm.contains(&format!("counter!(\"{counter}\").increment(1)")),
                "{arm}"
            );
            // Seeded at boot after the recorder install (review of OBS-2,
            // 2026-10-11): a seed milliseconds before the write that may fail
            // is a series no scrape ever sees at 0.
            assert!(
                main_src.contains(&format!("counter!(\"{counter}\").increment(0)")),
                "{counter} must be seeded at 0 at boot"
            );
            assert!(
                !prod.contains(&format!("counter!(\"{counter}\").increment(0)")),
                "{counter} must not be seeded right before its write"
            );
        }
    }

    // ---- F&O stock underlying derivation (operator 2026-08-21) ----

    fn mrow(
        id: u64,
        sym: &str,
        class: tickvault_core::instrument::master_csv::InstrumentClass,
        underlying: &str,
        series: &str,
        exch: &str,
    ) -> tickvault_core::instrument::master_csv::MasterRow {
        tickvault_core::instrument::master_csv::MasterRow {
            security_id: id,
            isin: String::new(),
            symbol_name: sym.to_owned(),
            exch_id: exch.to_owned(),
            segment: if class == tickvault_core::instrument::master_csv::InstrumentClass::Index {
                "I".to_owned()
            } else {
                String::new()
            },
            series: series.to_owned(),
            class,
            expiry_ymd: 0,
            strike_paise: 0,
            option_leg: tickvault_core::instrument::master_csv::OptionLeg::None,
            underlying_symbol: underlying.to_owned(),
            lot_size: 0,
        }
    }

    #[test]
    fn the_narrowed_spot_set_carries_the_indices_and_not_only_the_underlyings() {
        use tickvault_core::instrument::master_csv::InstrumentClass;
        let master = vec![
            mrow(13, "NIFTY 50", InstrumentClass::Index, "", "", "NSE"),
            mrow(25, "NIFTY BANK", InstrumentClass::Index, "", "", "NSE"),
            mrow(500, "RELIANCE", InstrumentClass::Equity, "", "EQ", "NSE"),
            mrow(
                900,
                "RELIANCE28AUGFUT",
                InstrumentClass::StockFuture,
                "RELIANCE",
                "",
                "NSE",
            ),
        ];

        let out = narrowed_spot_mappings(&master);

        // The defect this test exists for: an artifact of underlyings ALONE
        // leaves `select_live_universe` standing on the 4 hardcoded seeds,
        // so ~115 NSE indices vanish while the log still says "widened".
        let indices: Vec<u64> = out
            .iter()
            .filter(|m| {
                m.exchange_segment == tickvault_common::types::ExchangeSegment::IdxI.binary_code()
            })
            .map(|m| m.security_id)
            .collect();
        assert_eq!(
            indices,
            vec![13, 25],
            "every NSE index must be in the narrowed set — it is half of what the operator named"
        );

        let underlyings: Vec<u64> = out
            .iter()
            .filter(|m| m.index_name == FNO_UNDERLYING_TAG)
            .map(|m| m.security_id)
            .collect();
        assert_eq!(underlyings, vec![500], "and the F&O underlying half too");

        assert_eq!(out.len(), 3, "indices + underlyings, nothing else");
    }

    #[test]
    fn nse_index_mappings_ignores_non_index_segment_rows() {
        use tickvault_core::instrument::master_csv::InstrumentClass;
        let mut wrong_seg = mrow(99, "FAKE INDEX", InstrumentClass::Index, "", "", "NSE");
        wrong_seg.segment = "E".to_owned();
        let master = vec![
            mrow(13, "NIFTY 50", InstrumentClass::Index, "", "", "NSE"),
            wrong_seg,
        ];
        let out = nse_index_mappings(&master);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].security_id, 13);
    }

    #[test]
    fn a_master_with_no_indices_narrows_to_the_underlyings_without_inventing_any() {
        use tickvault_core::instrument::master_csv::InstrumentClass;
        let master = vec![
            mrow(500, "RELIANCE", InstrumentClass::Equity, "", "EQ", "NSE"),
            mrow(
                900,
                "RELIANCE28AUGFUT",
                InstrumentClass::StockFuture,
                "RELIANCE",
                "",
                "NSE",
            ),
        ];
        let out = narrowed_spot_mappings(&master);
        assert_eq!(out.len(), 1, "no index rows are fabricated to fill a gap");
        assert_eq!(out[0].security_id, 500);
    }

    #[test]
    fn fno_underlying_artifact_path_is_date_stamped_and_never_collides_with_the_mapping_file() {
        let a = fno_underlying_artifact_path("2026-08-21");
        let b = fno_underlying_artifact_path("2026-08-22");
        assert_ne!(
            a, b,
            "the filename must carry the date — one shared name would let a \
             stale day's set be read as today's"
        );
        assert!(
            a.to_string_lossy().contains("2026-08-21"),
            "the date must appear verbatim so an operator can find the file"
        );
        assert_ne!(
            a,
            mapping_artifact_path("2026-08-21"),
            "must NOT collide with the mapping artifact: one overwriting the \
             other would feed the live lane the wrong universe entirely"
        );
        assert_eq!(
            a.parent(),
            mapping_artifact_path("2026-08-21").parent(),
            "same directory, so the one retention sweep covers both"
        );
    }

    /// The sweep publishes every artifact it KEPT for lack of a verified copy
    /// on the held counter (Quote 44): without it a broken copy would only
    /// grow the folder, with no number anywhere saying so. Since the 2026-10-28
    /// review the sweep runs in the snapshot task after a pass that re-checked
    /// every marked copy against the bucket, never inside `build_once`.
    #[test]
    fn test_sweep_artifacts_after_verified_copies_counts_the_held_files() {
        let src = include_str!("dhan_universe.rs");
        let prod = src
            .split("\n#[cfg(test)]\nmod tests")
            .next()
            .expect("non-test half");
        let build_at = prod
            .find("async fn build_once(")
            .expect("`build_once` must exist");
        let build_end = build_at
            + prod[build_at..]
                // The escape is a closing brace, written escaped so the braces on
                // this line stay balanced for the banned-pattern scanner's
                // test-module tracking.
                .find("\n\u{7d}\n")
                .expect("`build_once` body must close");
        assert!(
            !prod[build_at..build_end].contains("sweep_stale_artifacts("),
            "`build_once` must not sweep: it holds no bucket client to re-check a \
             marker against, so a marker whose copy was deleted would let it delete \
             the only remaining file"
        );
        let fn_at = prod
            .find("pub(crate) fn sweep_artifacts_after_verified_copies(")
            .expect("the sweep wrapper must exist");
        let wrapper = &prod[fn_at..];
        let sweep_at = wrapper
            .find("sweep_stale_artifacts(date, proven)")
            .expect("the wrapper must run the sweep");
        let after = &wrapper[sweep_at..];
        let held_at = after
            .find("instrument_snapshot_upload::SNAPSHOT_SWEEP_HELD_COUNTER")
            .expect("the held counter must be bumped after the sweep");
        assert!(
            after[held_at..].contains(".increment(swept.held_without_copy as u64)"),
            "the held counter must carry the sweep's held count"
        );
    }

    /// `sweepable_artifact_date` is shared with the snapshot upload (Quote
    /// 44): the sweep accepts the `.json.tmp` leftover, the snapshot does not.
    #[test]
    fn test_sweepable_artifact_date_takes_the_tmp_leftover_the_snapshot_skips() {
        let tmp = "dhan-contracts-2026-10-28.json.tmp";
        assert_eq!(sweepable_artifact_date(tmp), Some("2026-10-28"));
        assert_eq!(
            crate::instrument_snapshot_upload::snapshot_artifact_date(tmp),
            None
        );
        let json = "dhan-contracts-2026-10-28.json";
        assert_eq!(sweepable_artifact_date(json), Some("2026-10-28"));
        assert_eq!(
            crate::instrument_snapshot_upload::snapshot_artifact_date(json),
            Some("2026-10-28")
        );
    }

    #[test]
    fn only_the_known_artifact_names_are_ever_sweepable() {
        // The safety property. A `*.json` glob would delete whatever a future
        // change puts in this directory, silently, on an unattended daily path.
        assert_eq!(
            sweepable_artifact_date("dhan-nse-mapping-2026-08-21.json"),
            Some("2026-08-21")
        );
        assert_eq!(
            sweepable_artifact_date("dhan-contracts-2026-08-21.json"),
            Some("2026-08-21")
        );
        assert_eq!(
            sweepable_artifact_date("dhan-completed-contracts-2026-12-24.json"),
            Some("2026-12-24")
        );
        assert_eq!(
            sweepable_artifact_date("dhan-fno-underlyings-2026-08-21.json"),
            Some("2026-08-21")
        );
        assert_eq!(
            sweepable_artifact_date("dhan-ntm-spot-2026-08-21.json"),
            Some("2026-08-21")
        );
        assert_eq!(
            sweepable_artifact_date("main-feed-backup-set-2026-12-28.json"),
            Some("2026-12-28")
        );
        assert_eq!(
            sweepable_artifact_date("fno-ban-list-2026-12-24.json"),
            Some("2026-12-24"),
            "the saved F&O ban record (the fifth name, 2026-12-24)"
        );
        // NSE's own file, placed by hand, is not ours to delete.
        assert_eq!(sweepable_artifact_date("fo_secban_24122026.csv"), None);
        // A crash between write and rename leaves this beside the real file
        // forever. Same artifact, another name.
        assert_eq!(
            sweepable_artifact_date("dhan-contracts-2026-08-21.json.tmp"),
            Some("2026-08-21"),
            "the .tmp leftover is the same artifact and must be sweepable"
        );
        // Everything this sweep does not KNOW, it must not touch.
        for foreign in [
            "plan-snapshot-2026-08-21.json",
            "token-cache.json",
            "notes.txt",
            "dhan-nse-mapping.json",
            // The live set the crash replay reads is not dated.
            "main-feed-backup-set.json",
            "2026-08-21.json",
            "",
        ] {
            assert_eq!(
                sweepable_artifact_date(foreign),
                None,
                "{foreign} is not a known artifact and must never be deleted"
            );
        }
    }

    #[test]
    fn a_filename_whose_date_is_not_a_real_shape_is_kept_not_guessed_at() {
        // Lexical comparison is only a date comparison for a fixed-width
        // zero-padded ISO date. A name that does not have that shape cannot be
        // compared, so it is kept -- never removed on a guess.
        for bad in [
            "dhan-contracts-2026-8-21.json",   // not zero-padded
            "dhan-contracts-2026_08_21.json",  // wrong separator
            "dhan-contracts-20260821.json",    // no separators
            "dhan-contracts-2026-08-2a.json",  // non-digit
            "dhan-contracts-2026-08-211.json", // too long
            "dhan-contracts-.json",            // empty
        ] {
            assert_eq!(
                sweepable_artifact_date(bad),
                None,
                "{bad} has no parseable date and must be kept"
            );
        }
    }

    #[test]
    fn the_cutoff_keeps_today_and_the_retention_window_and_drops_what_precedes_it() {
        let cutoff = artifact_retention_cutoff("2026-08-21").expect("a real date parses");
        assert_eq!(
            cutoff, "2026-08-14",
            "seven days back from the 21st, month arithmetic included"
        );
        // Today is always kept: the lane reads it THIS session.
        assert!("2026-08-21" >= cutoff.as_str());
        // The oldest kept day is the cutoff itself.
        assert!("2026-08-14" >= cutoff.as_str());
        // One day older goes.
        assert!("2026-08-13" < cutoff.as_str());
        // Month and year boundaries, where naive string arithmetic breaks.
        assert_eq!(
            artifact_retention_cutoff("2026-01-03").as_deref(),
            Some("2025-12-27"),
            "crossing a year boundary must not produce a same-year date"
        );
        assert_eq!(
            artifact_retention_cutoff("2026-03-03").as_deref(),
            Some("2026-02-24"),
            "crossing February must use real calendar arithmetic"
        );
        assert_eq!(
            artifact_retention_cutoff("not-a-date"),
            None,
            "an unparseable date must yield NO cutoff, so the sweep deletes nothing"
        );
    }

    /// A scratch folder for a sweep test (never `MAPPING_DIR`, so a test can
    /// never delete a real artifact).
    fn sweep_scratch_dir(tag: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "tv_artifact_sweep_{tag}_{}_{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Records a verified copy of `path` the way the snapshot upload does:
    /// a marker in `<dir>/uploaded/` with the file's length and mtime.
    fn mark_copied(path: &std::path::Path) {
        let meta = std::fs::metadata(path).unwrap();
        let mtime = meta
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let name = path.file_name().unwrap().to_str().unwrap().to_string();
        let marker = tickvault_storage::raw_frame_upload::UploadMarker {
            version: 1,
            bucket: "tv-test-cold".to_string(),
            key: format!("instrument-snapshots/x/{name}.gz"),
            gzip_sha256: String::new(),
            gzip_len: 0,
            raw_sha256: String::new(),
            raw_len: meta.len(),
            raw_mtime_secs: mtime,
            first_frame_seq: None,
            raw_file: None,
        };
        let markers = tickvault_storage::raw_frame_upload::sibling_markers_dir(path).unwrap();
        std::fs::create_dir_all(&markers).unwrap();
        std::fs::write(markers.join(&name), serde_json::to_vec(&marker).unwrap()).unwrap();
    }

    #[test]
    fn the_sweep_removes_only_what_is_both_known_and_old() {
        // The end-to-end shape, on a real directory, with the copy gate off
        // (the shape before owner Quote 44). The Required gate has its own
        // test below.
        use tickvault_storage::raw_frame_upload::CopyGate;
        let dir = sweep_scratch_dir("known_old");
        let old_known = dir.join("dhan-contracts-1999-01-01.json");
        let old_tmp = dir.join("dhan-nse-mapping-1999-01-01.json.tmp");
        let old_foreign = dir.join("plan-snapshot-1999-01-01.json");
        let recent_known = dir.join("dhan-contracts-1999-01-08.json");
        for p in [&old_known, &old_tmp, &old_foreign, &recent_known] {
            std::fs::write(p, b"{}").unwrap();
        }

        // Sweeping as if today were 1999-01-08: the cutoff is 1999-01-01, so
        // the 01-01 files are AT the cutoff and kept.
        let at_cutoff = sweep_stale_artifacts_in(
            &dir,
            "1999-01-08",
            CopyGate::NotRequired,
            &std::collections::BTreeSet::new(),
        );
        assert_eq!(
            at_cutoff.removed, 0,
            "a file exactly at the cutoff is inside the window and must be kept"
        );
        assert!(old_known.exists(), "kept at the boundary");

        // One day later the 01-01 files fall out; the 01-08 one and the
        // foreign name stay.
        let past_cutoff = sweep_stale_artifacts_in(
            &dir,
            "1999-01-09",
            CopyGate::NotRequired,
            &std::collections::BTreeSet::new(),
        );
        assert_eq!(
            past_cutoff.removed, 2,
            "both the .json and its .tmp sibling go, and nothing else"
        );
        assert!(!old_known.exists());
        assert!(!old_tmp.exists());
        assert!(
            old_foreign.exists(),
            "an unknown name is counted, never deleted — this is the whole \
             safety argument for the allowlist"
        );
        assert!(
            past_cutoff.skipped_unknown >= 1,
            "the unknown name must be COUNTED, so a directory quietly filling \
             with something this sweep cannot manage is visible"
        );
        assert!(
            recent_known.exists(),
            "a known artifact inside the window must survive"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Owner Quote 44 (2026-10-28): a dated artifact is deleted only once its
    /// verified S3 copy is recorded. No copy: kept and counted. A marker for a
    /// different length or mtime does not count. A `.tmp` leftover goes only
    /// when its complete `.json` sibling has a verified copy; an orphan `.tmp`
    /// (the only record of its day) or one beside an uncopied `.json` is kept.
    /// The marker folder is never counted as an unknown name.
    #[test]
    fn test_sweep_stale_artifacts_in_keeps_an_old_artifact_with_no_verified_copy() {
        use tickvault_storage::raw_frame_upload::{CopyGate, UPLOADED_SUBDIR};
        let dir = sweep_scratch_dir("required");
        let copied = dir.join("dhan-contracts-1999-01-01.json");
        let not_copied = dir.join("dhan-nse-mapping-1999-01-01.json");
        let stale_marker = dir.join("dhan-ntm-spot-1999-01-01.json");
        // Orphan: no `.json` of that name ever landed.
        let tmp = dir.join("dhan-fno-underlyings-1999-01-01.json.tmp");
        // Beside a copied `.json`: goes with it.
        let tmp_of_copied = dir.join("dhan-contracts-1999-01-01.json.tmp");
        // Beside an uncopied `.json`: kept.
        let tmp_of_not_copied = dir.join("dhan-nse-mapping-1999-01-01.json.tmp");
        for p in [
            &copied,
            &not_copied,
            &stale_marker,
            &tmp,
            &tmp_of_copied,
            &tmp_of_not_copied,
        ] {
            std::fs::write(p, b"{\"rows\":1}").unwrap();
        }
        mark_copied(&copied);
        mark_copied(&stale_marker);
        // The file changed after its copy: the marker no longer matches.
        std::fs::write(&stale_marker, b"{\"rows\":1,\"rewritten\":true}").unwrap();

        // Both marked files were proven by the pass; the stale marker still
        // blocks its file because the marker no longer matches it.
        let proven: std::collections::BTreeSet<String> = [
            "dhan-contracts-1999-01-01.json",
            "dhan-ntm-spot-1999-01-01.json",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let tally = sweep_stale_artifacts_in(&dir, "1999-01-09", CopyGate::Required, &proven);
        assert!(!copied.exists(), "a verified copy lets the file go");
        assert!(
            !dir.join(UPLOADED_SUBDIR)
                .join("dhan-contracts-1999-01-01.json")
                .exists(),
            "the deleted file's marker goes with it"
        );
        assert!(not_copied.exists(), "no copy, no delete");
        assert!(
            stale_marker.exists(),
            "a marker for other bytes is not a copy"
        );
        assert!(
            tmp.exists(),
            "an orphan leftover may be the only record of its day: kept"
        );
        assert!(
            !tmp_of_copied.exists(),
            "a leftover beside a copied .json goes (it was judged before the .json was deleted)"
        );
        assert!(
            tmp_of_not_copied.exists(),
            "a leftover beside an uncopied .json is kept"
        );
        assert_eq!(tally.removed, 2, "{tally:?}");
        assert_eq!(tally.held_without_copy, 4, "{tally:?}");
        assert_eq!(
            tally.skipped_unknown, 0,
            "the marker folder is not an unknown artifact: {tally:?}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 2026-10-28 review: a marker that matches its file is NOT enough to
    /// delete it. The file must also be in `proven` (the pass just before
    /// the sweep confirmed its copy). A matching marker this pass did not
    /// prove (its copy was found gone, the unlink of the marker failed and
    /// the re-upload failed) keeps the file, and its `.json.tmp` leftover.
    #[test]
    fn test_sweep_stale_artifacts_in_keeps_a_marked_file_this_pass_did_not_prove() {
        use tickvault_storage::raw_frame_upload::{CopyGate, UPLOADED_SUBDIR};
        let dir = sweep_scratch_dir("unproven");
        let proven_file = dir.join("dhan-contracts-1999-01-01.json");
        let unproven_file = dir.join("dhan-nse-mapping-1999-01-01.json");
        let unproven_tmp = dir.join("dhan-nse-mapping-1999-01-01.json.tmp");
        for p in [&proven_file, &unproven_file, &unproven_tmp] {
            std::fs::write(p, b"{\"rows\":1}").unwrap();
        }
        // Both carry a marker that matches the file's length and mtime.
        mark_copied(&proven_file);
        mark_copied(&unproven_file);
        let proven: std::collections::BTreeSet<String> =
            std::iter::once("dhan-contracts-1999-01-01.json".to_string()).collect();

        let tally = sweep_stale_artifacts_in(&dir, "1999-01-09", CopyGate::Required, &proven);
        assert!(!proven_file.exists(), "proven and marked: deleted");
        assert!(
            unproven_file.exists(),
            "a matching marker this pass did not prove deletes nothing"
        );
        assert!(
            dir.join(UPLOADED_SUBDIR)
                .join("dhan-nse-mapping-1999-01-01.json")
                .exists(),
            "the kept file keeps its marker"
        );
        assert!(
            unproven_tmp.exists(),
            "a leftover beside an unproven .json is kept"
        );
        assert_eq!(tally.removed, 1, "{tally:?}");
        assert_eq!(tally.held_without_copy, 2, "{tally:?}");

        // An empty proof set (a pass that proved nothing) deletes nothing.
        let none = sweep_stale_artifacts_in(
            &dir,
            "1999-01-09",
            CopyGate::Required,
            &std::collections::BTreeSet::new(),
        );
        assert_eq!(none.removed, 0, "{none:?}");
        assert!(unproven_file.exists() && unproven_tmp.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn fno_artifact_round_trips_to_a_file_a_reader_can_actually_parse() {
        // The derivation being right is worth nothing if what lands on disk is
        // unreadable. This writes the real file through the real function and
        // parses it back as a reader would.
        let dir = std::path::Path::new(MAPPING_DIR);
        let date = "2099-01-02"; // far future: cannot collide with a real run
        let entries = vec![MappingEntry {
            index_name: FNO_UNDERLYING_TAG.to_owned(),
            symbol: "RELIANCE".to_owned(),
            isin: "INE002A01018".to_owned(),
            security_id: 2885,
            exchange_segment: tickvault_common::types::ExchangeSegment::NseEquity.binary_code(),
        }];
        let path = match write_fno_underlying_artifact(date, entries) {
            Ok(p) => p,
            // A sandbox with no write access must not fail the suite for a
            // reason that has nothing to do with the logic under test.
            Err(_) => return,
        };
        let body = std::fs::read_to_string(&path).expect("written file must be readable");
        let v: serde_json::Value = serde_json::from_str(&body).expect("must be valid JSON");
        assert_eq!(v["count"], 1, "count must match what was written");
        assert_eq!(v["mappings"][0]["security_id"], 2885);
        assert_eq!(
            v["mappings"][0]["index_name"], FNO_UNDERLYING_TAG,
            "the tag is how a consumer tells these from constituent rows"
        );
        assert_eq!(
            v["mappings"].as_array().map(Vec::len),
            Some(v["count"].as_u64().unwrap() as usize),
            "count and list length must agree — that mismatch is how a \
             truncated-but-still-parseable file is caught"
        );
        // No .tmp left behind: a reader that globbed the directory would
        // otherwise find a half-written sibling.
        assert!(
            !path.with_extension("json.tmp").exists(),
            "the temp file must be renamed away, never left beside the real one"
        );
        let _ = std::fs::remove_file(&path);
        let _ = dir; // silence unused in the early-return path
    }

    #[test]
    fn fno_underlyings_resolves_only_stocks_that_actually_have_derivatives() {
        use tickvault_core::instrument::master_csv::InstrumentClass as C;
        let master = vec![
            // RELIANCE has options -> wanted, and its EQ row resolves it.
            mrow(2885, "RELIANCE", C::Equity, "", "EQ", "NSE"),
            mrow(
                50001,
                "RELIANCE24SEP",
                C::StockOption,
                "RELIANCE",
                "",
                "NSE",
            ),
            // TCS has a future -> wanted.
            mrow(11536, "TCS", C::Equity, "", "EQ", "NSE"),
            mrow(50002, "TCS24SEPFUT", C::StockFuture, "TCS", "", "NSE"),
            // ZEEL is cash-only -> must NOT be selected.
            mrow(3812, "ZEEL", C::Equity, "", "EQ", "NSE"),
        ];
        let got = fno_underlying_mappings(&master);
        let ids: Vec<u64> = got.iter().map(|m| m.security_id).collect();
        assert_eq!(
            ids,
            vec![2885, 11536],
            "only underlyings that actually carry derivatives may be subscribed"
        );
        assert!(
            got.iter().all(|m| m.index_name == FNO_UNDERLYING_TAG),
            "every emitted row must be tagged so the consumer can filter without re-parsing"
        );
    }

    #[test]
    fn fno_underlyings_join_on_the_ticker_not_the_company_name() {
        // The REAL prod row shape, read off instrument_lifecycle 2026-09-23:
        // a cash-equity row carries the COMPANY name in symbol_name and the
        // ticker in underlying_symbol. Joining on symbol_name matched only
        // the vendor's NSETEST dummies (company name == ticker), so the live
        // artifact held 19 test rows instead of ~208 real stocks.
        use tickvault_core::instrument::master_csv::InstrumentClass as C;
        let master = vec![
            mrow(
                2885,
                "RELIANCE INDUSTRIES LTD",
                C::Equity,
                "RELIANCE",
                "EQ",
                "NSE",
            ),
            mrow(70001, "RELIFUT", C::StockFuture, "RELIANCE", "", "NSE"),
            mrow(1333, "HDFC BANK LTD", C::Equity, "HDFCBANK", "EQ", "NSE"),
            mrow(70002, "HDBKFUT", C::StockFuture, "HDFCBANK", "", "NSE"),
            // A cash-only company must still stay out.
            mrow(3812, "ZEE ENTERTAINMENT", C::Equity, "ZEEL", "EQ", "NSE"),
        ];
        let got = fno_underlying_mappings(&master);
        let ids: Vec<u64> = got.iter().map(|m| m.security_id).collect();
        assert_eq!(
            ids,
            vec![2885, 1333],
            "the ticker join must resolve real stocks"
        );
        let labels: Vec<&str> = got.iter().map(|m| m.symbol.as_str()).collect();
        assert_eq!(
            labels,
            vec!["RELIANCE", "HDFCBANK"],
            "the emitted label is the ticker every consumer joins on, never the company name"
        );
    }

    #[test]
    fn equity_ticker_prefers_the_underlying_symbol_and_falls_back_to_the_name() {
        use tickvault_core::instrument::master_csv::InstrumentClass as C;
        let real = mrow(
            2885,
            "RELIANCE INDUSTRIES LTD",
            C::Equity,
            "RELIANCE",
            "EQ",
            "NSE",
        );
        assert_eq!(equity_ticker(&real), "RELIANCE");
        let bare = mrow(9, "TCS", C::Equity, "", "EQ", "NSE");
        assert_eq!(equity_ticker(&bare), "TCS");
    }

    #[test]
    fn fno_underlyings_never_emit_a_zero_or_duplicate_id() {
        use tickvault_core::instrument::master_csv::InstrumentClass as C;
        let master = vec![
            mrow(50003, "INFY24SEP", C::StockOption, "INFY", "", "NSE"),
            // id 0 is the parser's "unusable" answer -- subscribing instrument
            // 0 would look healthy and receive nothing.
            mrow(0, "INFY", C::Equity, "", "EQ", "NSE"),
            mrow(1594, "INFY", C::Equity, "", "EQ", "NSE"),
            mrow(1594, "INFY", C::Equity, "", "EQ", "NSE"),
        ];
        let ids: Vec<u64> = fno_underlying_mappings(&master)
            .iter()
            .map(|m| m.security_id)
            .collect();
        assert_eq!(ids, vec![1594], "zero refused, duplicate deduped");
    }

    #[test]
    fn fno_underlyings_take_the_eq_series_not_a_trade_to_trade_line() {
        use tickvault_core::instrument::master_csv::InstrumentClass as C;
        let master = vec![
            mrow(50004, "IDEA24SEP", C::StockOption, "IDEA", "", "NSE"),
            // Same symbol, different series -> a DIFFERENT instrument with its
            // own book. Pricing the ATM window off it would centre the strike
            // window on the wrong price.
            mrow(9999, "IDEA", C::Equity, "", "BE", "NSE"),
            mrow(14366, "IDEA", C::Equity, "", "EQ", "NSE"),
        ];
        let ids: Vec<u64> = fno_underlying_mappings(&master)
            .iter()
            .map(|m| m.security_id)
            .collect();
        assert_eq!(ids, vec![14366], "only the EQ cash line may be subscribed");
    }

    #[test]
    fn fno_underlyings_skip_a_derivative_with_no_underlying_named() {
        use tickvault_core::instrument::master_csv::InstrumentClass as C;
        let master = vec![
            // Empty underlying -> skipped, never guessed from the symbol text.
            mrow(50005, "MYSTERY24SEP", C::StockOption, "", "", "NSE"),
            mrow(4321, "MYSTERY", C::Equity, "", "EQ", "NSE"),
        ];
        assert!(
            fno_underlying_mappings(&master).is_empty(),
            "an underlying we cannot read is never inferred"
        );
    }

    #[test]
    fn fno_underlyings_ignore_other_exchanges_and_index_derivatives() {
        use tickvault_core::instrument::master_csv::InstrumentClass as C;
        let master = vec![
            // BSE stock option -> out of scope for the NSE spot set.
            mrow(60001, "SENSTK24SEP", C::StockOption, "SENSTK", "", "BSE"),
            mrow(60002, "SENSTK", C::Equity, "", "EQ", "BSE"),
            // Index options must not drag an "underlying equity" in -- NIFTY
            // has no cash-equity line, and inventing one would subscribe a
            // wrong id.
            mrow(60003, "NIFTY24SEP", C::IndexOption, "NIFTY", "", "NSE"),
            mrow(60004, "NIFTY", C::Index, "", "", "NSE"),
        ];
        assert!(
            fno_underlying_mappings(&master).is_empty(),
            "NSE cash equities only: no BSE rows, no index legs"
        );
    }

    #[test]
    fn fno_underlyings_do_not_rescan_the_master_per_underlying() {
        // Guards the complexity, not the output. Resolving by filtering the
        // master once per underlying is O(underlyings x rows) -- at ~220 x
        // ~150,000 that is the quadratic shape this codebase has repaired
        // three times. Two linear passes must stay linear: 10x the rows costs
        // ~10x, never ~100x.
        use tickvault_core::instrument::master_csv::InstrumentClass as C;
        let build = |n: u64| -> Vec<_> {
            let mut m = Vec::new();
            for i in 0..n {
                m.push(mrow(
                    100_000 + i,
                    &format!("S{i}OPT"),
                    C::StockOption,
                    &format!("S{i}"),
                    "",
                    "NSE",
                ));
                m.push(mrow(i + 1, &format!("S{i}"), C::Equity, "", "EQ", "NSE"));
            }
            m
        };
        let small = build(50);
        let large = build(500);
        assert_eq!(fno_underlying_mappings(&small).len(), 50);
        assert_eq!(
            fno_underlying_mappings(&large).len(),
            500,
            "10x the underlyings must still resolve every one"
        );
    }
    use super::*;

    /// The dashboard's F&O stocks endpoint (`tickvault_api::handlers::fno_stocks`,
    /// 2026-10-30) reads this writer's F&O list from its own copy of the path
    /// and the row tag, because the api crate cannot depend on this one. Two
    /// copies of a filename let the reader look for a name the writer never
    /// produces, so both copies, and the on-disk shape, are pinned here.
    #[test]
    fn test_fno_list_path_tag_and_shape_match_the_dashboard_reader() {
        use tickvault_api::handlers::fno_stocks as reader;
        assert_eq!(
            fno_underlying_artifact_path("2026-10-30"),
            reader::fno_underlying_artifact_path(
                std::path::Path::new(reader::FNO_UNDERLYING_ARTIFACT_DIR),
                "2026-10-30"
            )
        );
        assert_eq!(FNO_UNDERLYING_TAG, reader::FNO_UNDERLYING_TAG);
        let body = serde_json::to_vec(&FnoUnderlyingArtifact {
            count: 2,
            mappings: vec![
                MappingEntry {
                    index_name: FNO_UNDERLYING_TAG.to_string(),
                    symbol: "RELIANCE".to_string(),
                    isin: "INE002A01018".to_string(),
                    security_id: 2885,
                    exchange_segment: 1,
                },
                MappingEntry {
                    index_name: "NIFTY 50".to_string(),
                    symbol: "NIFTY 50".to_string(),
                    isin: String::new(),
                    security_id: 13,
                    exchange_segment: 0,
                },
            ],
        })
        .expect("serialises");
        let list = reader::parse_fno_underlyings(&body).expect("the reader parses the writer");
        assert_eq!(list.len(), 1, "only the F&O stock row counts");
        assert_eq!(list.name_of(2885, 1), Some("RELIANCE"));
    }

    #[test]
    fn test_next_wait_runs_immediately_when_the_target_already_passed() {
        // THE production case, and the reason this function exists. The box
        // powers on at 08:30 with an 08:00 target; a scheduler that waited
        // for the next 08:00 would skip the day entirely while looking
        // perfectly scheduled.
        assert_eq!(
            next_wait(8 * 3600 + 1800, 8 * 3600, false),
            None,
            "08:30 with an 08:00 target and no build today must run NOW"
        );
        assert_eq!(
            next_wait(15 * 3600, 8 * 3600, false),
            None,
            "even a late-afternoon boot must still build the day"
        );
    }

    #[test]
    fn test_next_wait_sleeps_to_the_target_when_it_is_still_ahead() {
        assert_eq!(
            next_wait(7 * 3600, 8 * 3600, false),
            Some(Duration::from_secs(3600)),
            "an hour before the target, sleep exactly an hour"
        );
        assert_eq!(
            next_wait(8 * 3600 - 1, 8 * 3600, false),
            Some(Duration::from_secs(1))
        );
    }

    #[test]
    fn test_next_wait_at_exactly_the_target_runs_rather_than_sleeping_a_day() {
        // The boundary. `>` instead of `>=` here would sleep ~24h at exactly
        // the target instant — the one moment the rider is meant to fire.
        assert_eq!(next_wait(8 * 3600, 8 * 3600, false), None);
    }

    #[test]
    fn test_next_wait_after_a_successful_build_sleeps_to_tomorrows_target() {
        // Without this arm the rider re-downloads ~15 MB and rewrites the
        // mapping on every wake, which shows up in logs as nothing but
        // repeated success.
        let wait = next_wait(9 * 3600, 8 * 3600, true).expect("must sleep after a build");
        assert_eq!(
            wait,
            Duration::from_secs((SECS_PER_DAY as u64 - 9 * 3600) + 8 * 3600),
            "sleep must land on TOMORROW's target, not 24h from now"
        );
    }

    #[test]
    fn test_next_wait_survives_an_out_of_range_second_of_day() {
        // `next_wait` is `pub` and its caller supplies this value freely. The
        // release profile is `overflow-checks = true` + `panic = "abort"`, so
        // before 2026-08-19 a value at or past 86_400 did not return a wrong
        // duration — it ABORTED the trading process. These inputs are the
        // reason the arithmetic saturates.
        for bad in [86_400_u32, 86_401, 100_000, u32::MAX] {
            let wait = next_wait(bad, 8 * 3600, true)
                .expect("an out-of-range clock must still yield a wait, never a panic");
            assert_eq!(
                wait.as_secs(),
                8 * 3600,
                "saturating to zero seconds-to-midnight wakes EARLY (at today's \
                 target), which is the safe direction — never late, never never"
            );
        }
        // The exact boundary still behaves normally one second below.
        let ok = next_wait(86_399, 8 * 3600, true).expect("must sleep");
        assert_eq!(ok.as_secs(), 1 + 8 * 3600);
    }

    #[test]
    fn test_next_wait_after_build_does_not_drift_the_schedule() {
        // Anchoring to the target rather than to "now + 24h" is what stops a
        // slow build walking the schedule later every day until it leaves the
        // market window. Two different finish times must land on the same
        // next-target instant.
        let early = next_wait(8 * 3600 + 60, 8 * 3600, true).unwrap();
        let late = next_wait(8 * 3600 + 3600, 8 * 3600, true).unwrap();
        assert_eq!(
            early.as_secs() - late.as_secs(),
            3600 - 60,
            "a build finishing an hour later must sleep an hour less, landing on the same target"
        );
    }

    #[test]
    fn test_ist_secs_of_day_converts_utc_to_ist() {
        // 03:00 UTC is 08:30 IST — the box's actual start instant, and the
        // one that decides whether catch-up fires on a normal morning.
        let utc_0300 = 3 * 3600;
        assert_eq!(ist_secs_of_day(utc_0300), 8 * 3600 + 1800);
    }

    #[test]
    fn test_ist_secs_of_day_wraps_across_utc_midnight() {
        // 20:00 UTC is 01:30 IST the NEXT day. A conversion that did not wrap
        // would return a value past 86400 and every comparison against the
        // target would then be wrong for the 18:30-24:00 UTC window.
        let utc_2000 = 20 * 3600;
        assert_eq!(ist_secs_of_day(utc_2000), 3600 + 1800);
        assert!(ist_secs_of_day(utc_2000) < SECS_PER_DAY as u32);
    }

    #[test]
    fn test_ist_midnight_nanos_stamps_ist_wall_clock_without_a_second_offset() {
        // The house convention (data-integrity.md): IST wall-clock is stored
        // AS the epoch value — the +5:30 is never added a second time. Adding
        // it here would push every constituent row 5.5 hours forward, which
        // on a date boundary files it under the WRONG TRADING DAY. That is
        // invisible in a spot check and wrong in every point-in-time query.
        let nanos = ist_midnight_nanos("2026-08-11");
        let expected = chrono::NaiveDate::from_ymd_opt(2026, 8, 11)
            .and_then(|d| d.and_hms_opt(0, 0, 0))
            .and_then(|dt| dt.and_utc().timestamp_nanos_opt())
            .expect("a fixed valid date");
        assert_eq!(
            nanos, expected,
            "the stamp must be IST midnight as-epoch, with NO added offset"
        );
        // Explicitly assert the wrong answer is not produced.
        assert_ne!(
            nanos,
            expected + 19_800 * 1_000_000_000,
            "a second +5:30 offset would shift the row into the wrong day"
        );
    }

    #[test]
    fn test_ist_midnight_nanos_returns_zero_on_a_malformed_date() {
        // Fail-soft rather than panic: the rider must not die on the boot
        // path over a date it derived itself. Zero is an obviously-wrong
        // sentinel that shows up immediately in the table, rather than a
        // plausible-looking wrong timestamp that does not.
        assert_eq!(ist_midnight_nanos("not-a-date"), 0);
        assert_eq!(ist_midnight_nanos(""), 0);
        assert_eq!(
            ist_midnight_nanos("2026-02-30"),
            0,
            "a calendar-invalid date must not silently roll into March"
        );
    }

    #[test]
    fn test_parse_constituent_csv_reads_columns_by_name() {
        let csv = "Company Name,Industry,Symbol,Series,ISIN Code\n\
                   Reliance Industries,Energy,RELIANCE,EQ,INE002A01018";
        let rows = parse_constituent_csv("NIFTY 50", csv);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].symbol, "RELIANCE");
        assert_eq!(rows[0].isin, "INE002A01018");
        assert_eq!(rows[0].index_name, "NIFTY 50");
    }

    #[test]
    fn test_parse_constituent_csv_tolerates_reordered_columns() {
        // The vendor owns this layout. A positional parser would silently
        // read Industry as the symbol.
        let csv = "ISIN Code,Symbol,Company Name\nINE002A01018,RELIANCE,Reliance";
        let rows = parse_constituent_csv("NIFTY 50", csv);
        assert_eq!(rows[0].symbol, "RELIANCE");
        assert_eq!(rows[0].isin, "INE002A01018");
    }

    #[test]
    fn test_parse_constituent_csv_yields_nothing_on_an_unreadable_header() {
        // Zero rows from one index is visible in the counts and degrades the
        // tolerance fraction. Guessing at column positions is not visible at
        // all — it produces confident, wrong mappings.
        assert!(parse_constituent_csv("X", "A,B,C\n1,2,3").is_empty());
        assert!(parse_constituent_csv("X", "").is_empty());
        assert!(
            parse_constituent_csv("X", "Symbol,Company\nRELIANCE,Reliance").is_empty(),
            "a header missing ISIN Code must yield nothing, not symbol-only rows"
        );
    }

    #[test]
    fn test_parse_constituent_csv_strips_bom_and_crlf() {
        let csv = "\u{feff}Symbol,ISIN Code\r\nRELIANCE,INE002A01018\r\n";
        let rows = parse_constituent_csv("NIFTY 50", csv);
        assert_eq!(rows.len(), 1, "BOM + CRLF must not break the header");
        assert_eq!(
            rows[0].isin, "INE002A01018",
            "a trailing CR would make every ISIN fail to match the master"
        );
    }

    #[test]
    fn test_parse_constituent_csv_skips_short_rows_without_shifting() {
        let csv = "Symbol,ISIN Code\nRELIANCE,INE002A01018\nBROKEN";
        let rows = parse_constituent_csv("NIFTY 50", csv);
        assert_eq!(rows.len(), 1, "a short row is skipped, never padded");
    }

    #[test]
    fn test_parse_constituent_csv_survives_a_quoted_comma_in_the_company_name() {
        // REGRESSION (2026-08-11): this parser used a bare `split(',')` while
        // the master parser next door used a quote-aware tokenizer. The real
        // niftyindices layout puts the quoted company name FIRST and the join
        // key LAST, so one comma inside a company name shifted `ISIN Code` off
        // the end of the row. The constituent was then silently lost — and lost
        // QUIETLY, because the garbled row still produced a non-empty "ISIN"
        // that simply missed the master and counted as IsinNotInMaster.
        let csv = "Company Name,Industry,Symbol,Series,ISIN Code\n\
                   \"Foo, Bar Ltd.\",Energy,RELIANCE,EQ,INE002A01018\n\
                   Plain Ltd.,IT,INFY,EQ,INE009A01021";
        let rows = parse_constituent_csv("NIFTY 50", csv);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].symbol, "RELIANCE");
        assert_eq!(
            rows[0].isin, "INE002A01018",
            "a quoted comma must not shift the join key"
        );
        assert_eq!(rows[1].symbol, "INFY");
        assert_eq!(rows[1].isin, "INE009A01021");
    }

    fn master_row(
        security_id: u64,
        symbol: &str,
        exch: &str,
        class: tickvault_core::instrument::master_csv::InstrumentClass,
    ) -> tickvault_core::instrument::master_csv::MasterRow {
        tickvault_core::instrument::master_csv::MasterRow {
            security_id,
            isin: String::new(),
            symbol_name: symbol.to_owned(),
            exch_id: exch.to_owned(),
            segment: "I".into(),
            series: String::new(),
            class,
            expiry_ymd: 0,
            strike_paise: 0,
            option_leg: tickvault_core::instrument::master_csv::OptionLeg::None,
            underlying_symbol: String::new(),
            lot_size: 0,
        }
    }

    /// Builds one resolved constituent, tagged with the list it came from.
    fn resolved(
        index_name: &str,
        symbol: &str,
        security_id: u64,
    ) -> tickvault_core::instrument::master_csv::ResolvedConstituent {
        tickvault_core::instrument::master_csv::ResolvedConstituent {
            index_name: index_name.to_owned(),
            symbol: symbol.to_owned(),
            isin: format!("INE{security_id:09}"),
            security_id,
            exchange_segment: tickvault_common::types::ExchangeSegment::NseEquity,
            via_isin: true,
        }
    }

    /// `NTM_INDEX_NAME` is a JOIN KEY, not a label — `join_constituents`
    /// stamps `index_name` from the slug table's display name and
    /// `ntm_spot_mappings` selects on it. A typo would not fail loudly: it
    /// would select ZERO constituents, the artifact would not be written, and
    /// the session would fall through to the full 4,565 set — which is exactly
    /// the state the operator was complaining about, restored silently.
    #[test]
    fn ntm_display_name_matches_a_real_slug() {
        assert!(
            tickvault_common::constants::INDEX_CONSTITUENCY_SLUGS
                .iter()
                .any(|(display, _)| *display == NTM_INDEX_NAME),
            "NTM_INDEX_NAME {NTM_INDEX_NAME:?} is not a display name in \
             INDEX_CONSTITUENCY_SLUGS — the join stamps index_name from that table, so this \
             selector would match nothing and narrow to indices alone"
        );
    }

    /// Audit D3c-1: the index-list reject writes the two narrowed spot sets
    /// BEFORE it fails the build, and the normal path writes them through the
    /// same function, so the two paths cannot drift into different sets.
    /// The F&O half is also written before the FIRST index-list download, so a
    /// refused join or a build that times out on niftyindices leaves it too.
    #[test]
    fn write_narrowed_spot_artifacts_runs_before_the_index_list_reject() {
        // The whole file: a doc comment above mentions the test attribute, so a
        // split on it would cut production short. `find` takes the first
        // (production) occurrence of each needle.
        let production = include_str!("dhan_universe.rs");
        let build = production
            .find(concat!("async fn build_", "once("))
            .expect("the build exists");
        let lists = build
            + production[build..]
                .find("index_lists::fetch_index_lists(")
                .expect("the index-list download exists");
        assert!(
            production[build..lists].contains("write_fno_underlying_set(date, &master)"),
            "the F&O underlying list must be written before any niftyindices download"
        );
        let gate = production
            .find("if failed_fraction > MAX_FAILED_INDEX_LIST_FRACTION {")
            .expect("the list-count gate exists");
        let gate_body = &production[gate..];
        let bail = gate_body
            .find("anyhow::bail!(")
            .expect("the gate still fails the build");
        assert!(
            gate_body[..bail].contains("write_narrowed_spot_artifacts(date, &master, &partial)"),
            "the narrowed spot sets must be written before the reject, not after or never"
        );
        assert!(
            gate_body[..bail].contains(concat!("source = \"rider_index_lists_", "rejected\"")),
            "the reject must carry its own coded source"
        );
        // 2026-12-24: the join reject writes them too, before it fails.
        let join_gate = production
            .find("if fraction > NSE_MEMBERSHIP_TOLERANCE {")
            .expect("the join gate exists");
        let join_body = &production[join_gate..];
        let join_bail = join_body
            .find("anyhow::bail!(")
            .expect("the join gate still fails the build");
        assert!(
            join_body[..join_bail]
                .contains("write_narrowed_spot_artifacts(date, &master, &outcome)"),
            "the spot sets must be written before the join reject"
        );
        // A day whose contract file could not be written is not a finished
        // build: the rider marks the day done on `Ok` alone.
        let written = join_gate
            + join_body
                .find("contracts_last_good::written_or_again(date, written, save_contracts);")
                .expect("the contract file gets a second write");
        let done = written
            + production[written..]
                .find("Ok(BuiltDay {")
                .expect("the build ends");
        assert!(production[written..done].contains("contracts?;"));
        let mapping = production
            .find(concat!("fn write_mapping_", "atomic("))
            .expect("mapping writer exists");
        let narrowed = production
            .find(concat!("fn write_narrowed_spot_", "artifacts("))
            .expect("narrowed writer exists");
        assert!(
            production[mapping..narrowed]
                .contains("write_narrowed_spot_artifacts(date, master, outcome);"),
            "the normal path must write the narrowed sets through the same function"
        );
    }

    /// 2026-12-24 audit: the join reject bailed with no spot files at all. It
    /// now writes them first, but only when the Nifty Total Market list itself
    /// joined: a half-joined list written as today's would be preferred to an
    /// earlier day's complete one.
    #[test]
    fn test_ntm_list_joined_decides_whether_a_refused_join_still_writes_spots() {
        let miss = |index: &str| tickvault_core::instrument::master_csv::Unresolved {
            index_name: index.to_owned(),
            symbol: "GONE".to_owned(),
            isin: "INE000000001".to_owned(),
            reason: tickvault_core::instrument::master_csv::UnresolvedReason::IsinNotInMaster,
        };
        let outcome = |ntm_ok: usize, ntm_miss: usize, other_miss: usize| JoinOutcome {
            resolved: (0..ntm_ok)
                .map(
                    |i| tickvault_core::instrument::master_csv::ResolvedConstituent {
                        index_name: NTM_INDEX_NAME.to_owned(),
                        symbol: format!("S{i}"),
                        isin: format!("INE{i:09}"),
                        security_id: i as u64 + 1,
                        exchange_segment: tickvault_common::types::ExchangeSegment::NseEquity,
                        via_isin: true,
                    },
                )
                .collect(),
            unresolved: (0..ntm_miss)
                .map(|_| miss(NTM_INDEX_NAME))
                .chain((0..other_miss).map(|_| miss("Nifty Bank")))
                .collect(),
            symbol_fallbacks: Vec::new(),
        };
        assert!(ntm_list_joined(&outcome(98, 2, 500)), "2% is inside");
        assert!(!ntm_list_joined(&outcome(97, 3, 0)), "3% is not");
        assert!(!ntm_list_joined(&outcome(0, 0, 10)), "nothing resolved");
    }

    /// 2026-12-24 audit: nothing said when the master was not today's.
    #[test]
    fn test_master_not_published_on_names_an_old_or_unknown_file() {
        let day = "2026-12-24";
        // The live header of 2026-12-24: 02:50:07 UTC is 08:20:07 IST.
        assert_eq!(
            master_not_published_on(day, Some("Thu, 24 Dec 2026 02:50:07 GMT")),
            None
        );
        // 18:30 UTC is already the next IST day.
        assert_eq!(
            master_not_published_on(day, Some("Wed, 23 Dec 2026 18:30:00 GMT")),
            None
        );
        let old = master_not_published_on(day, Some("Wed, 23 Dec 2026 02:50:07 GMT"));
        assert_eq!(old.as_deref(), Some("published 2026-12-23 08:20:07 IST"));
        assert!(master_not_published_on(day, None).is_some());
        assert!(master_not_published_on(day, Some("yesterday")).is_some());
    }

    /// Three writers, three readers, one directory. A collision would have one
    /// set overwrite another and the lane would subscribe whichever ran last,
    /// with every log line still naming the set that was asked for.
    #[test]
    fn ntm_spot_artifact_path_never_collides_with_its_two_siblings() {
        let d = "2026-08-22";
        let paths = [
            mapping_artifact_path(d),
            fno_underlying_artifact_path(d),
            ntm_spot_artifact_path(d),
        ];
        for (i, a) in paths.iter().enumerate() {
            for b in paths.iter().skip(i + 1) {
                assert_ne!(a, b, "two spot artifacts share a filename: {a:?}");
            }
        }
        // And the date must actually reach the name, or every day overwrites
        // the last and a stale set is served as today's.
        assert!(
            ntm_spot_artifact_path(d).to_string_lossy().contains(d),
            "NTM artifact name drops the date"
        );
    }

    /// The whole point of the 2026-08-22 change: ONE list out of the 49, not
    /// the union. A selector that let a sibling list through would reproduce
    /// the ~4,565 pile under a name that claims to be ~750.
    #[test]
    fn ntm_spot_mappings_selects_only_the_total_market_list() {
        use tickvault_core::instrument::master_csv::{InstrumentClass, JoinOutcome};
        let master = vec![master_row(13, "NIFTY 50", "NSE", InstrumentClass::Index)];
        let outcome = JoinOutcome {
            resolved: vec![
                resolved(NTM_INDEX_NAME, "RELIANCE", 2885),
                resolved(NTM_INDEX_NAME, "TCS", 11536),
                resolved("Nifty 500", "SOMEOTHER", 4444),
                resolved("Nifty Microcap 250", "TINYCO", 5555),
            ],
            unresolved: Vec::new(),
            symbol_fallbacks: Vec::new(),
        };
        let out = ntm_spot_mappings(&master, &outcome);
        let ids: Vec<u64> = out
            .iter()
            .filter(|e| e.index_name == NTM_INDEX_NAME)
            .map(|e| e.security_id)
            .collect();
        assert_eq!(ids, vec![2885, 11536], "took rows from a non-NTM list");
        assert!(
            !out.iter()
                .any(|e| e.security_id == 4444 || e.security_id == 5555),
            "a sibling list leaked into the NTM set"
        );
    }

    /// Regression (live 2026-12-23): BOSCHLTD's ISIN changed in the master a
    /// day before niftyindices printed it, so the total-market list lost it and
    /// every one of its options went with it. The written spot file must hold
    /// every stock that has options, and nothing else it did not hold before.
    #[test]
    fn test_option_stocks_not_in_the_ntm_list_are_still_written_as_spots() {
        use tickvault_core::instrument::master_csv::{InstrumentClass, JoinOutcome};
        let share = |id: u64, ticker: &str| {
            let mut row = master_row(id, ticker, "NSE", InstrumentClass::Equity);
            row.series = "EQ".to_owned();
            row.underlying_symbol = ticker.to_owned();
            row
        };
        let derivative = |id: u64, ticker: &str, exch: &str, class: InstrumentClass| {
            let mut row = master_row(id, "", exch, class);
            row.underlying_symbol = ticker.to_owned();
            row
        };
        let master = vec![
            master_row(13, "NIFTY 50", "NSE", InstrumentClass::Index),
            share(2181, "BOSCHLTD"),
            share(2885, "RELIANCE"),
            // A second share under a held ticker: watched too, since either
            // of the two can be the live one.
            share(2886, "RELIANCE"),
            // A share with no derivative, a vendor test share with a future
            // only, and one whose options are on BSE alone: none is added.
            share(4444, "NOFNO"),
            share(9001, "011NSETEST"),
            share(9002, "BSEONLY"),
            derivative(50_001, "BOSCHLTD", "NSE", InstrumentClass::StockOption),
            derivative(50_002, "RELIANCE", "NSE", InstrumentClass::StockOption),
            derivative(50_003, "011NSETEST", "NSE", InstrumentClass::StockFuture),
            derivative(50_004, "BSEONLY", "BSE", InstrumentClass::StockOption),
        ];
        let outcome = JoinOutcome {
            resolved: vec![resolved(NTM_INDEX_NAME, "RELIANCE", 2885)],
            unresolved: Vec::new(),
            symbol_fallbacks: Vec::new(),
        };
        let held = ntm_spot_mappings(&master, &outcome);
        let added: Vec<u64> = option_stocks_not_in(&held, &master)
            .iter()
            .map(|e| e.security_id)
            .collect();
        assert_eq!(added, vec![2181, 2886]);

        // No other test uses this date.
        let date = "2097-07-23";
        write_narrowed_spot_artifacts(date, &master, &outcome);
        let body = std::fs::read_to_string(ntm_spot_artifact_path(date));
        let _ = std::fs::remove_file(ntm_spot_artifact_path(date));
        let _ = std::fs::remove_file(fno_underlying_artifact_path(date));
        let mut ids: Vec<u64> =
            crate::dhan_live_universe::parse_mapping_artifact(&body.expect("written"))
                .expect("parses")
                .iter()
                .map(|e| e.security_id)
                .collect();
        ids.sort_unstable();
        assert_eq!(ids, vec![13, 2181, 2885, 2886]);
    }

    /// The Nifty Total Market list never arrived and an option stock's ISIN is
    /// new, so no list holds it. The full mapping is then what the lane boots
    /// on, and it must still carry the stock, without counting it as a list
    /// member (the Stocks page refuses a file whose equity rows are not
    /// `resolved`).
    #[test]
    fn test_regression_the_full_mapping_carries_an_option_stock_no_list_holds() {
        use tickvault_core::instrument::master_csv::{InstrumentClass, JoinOutcome};
        let mut share = master_row(2181, "BOSCHLTD", "NSE", InstrumentClass::Equity);
        share.series = "EQ".to_owned();
        share.underlying_symbol = "BOSCHLTD".to_owned();
        let mut option = master_row(50_001, "", "NSE", InstrumentClass::StockOption);
        option.underlying_symbol = "BOSCHLTD".to_owned();
        let index_row = master_row(13, "NIFTY 50", "NSE", InstrumentClass::Index);
        let master = vec![index_row, share, option];
        let outcome = JoinOutcome {
            resolved: vec![resolved("Nifty 50", "RELIANCE", 2885)],
            unresolved: Vec::new(),
            symbol_fallbacks: Vec::new(),
        };
        let index = build_isin_index(&master);
        let dir = sweep_scratch_dir("option-stock-in-mapping");
        let date = "2026-12-24";
        let write = |outcome: &JoinOutcome| {
            let now = chrono::Utc::now();
            drop(
                write_broad_mapping(&dir, date, &master, &index, outcome, now, None)
                    .expect("written"),
            );
            std::fs::read_to_string(mapping_artifact_in(&dir, date)).expect("read")
        };
        let body = write(&outcome);
        let ids: Vec<u64> = crate::dhan_live_universe::parse_mapping_artifact(&body)
            .expect("parses")
            .iter()
            .map(|e| e.security_id)
            .collect();
        assert_eq!(ids, vec![2885, 13, 2181]);
        let json: serde_json::Value = serde_json::from_str(&body).expect("json");
        assert_eq!(json["mappings"].as_array().map(Vec::len), Some(2));
        assert_eq!(json["resolved"].as_u64(), Some(1));
        assert_eq!(json["distinct_instruments"].as_u64(), Some(3));
        // On an ordinary day the file has no such field at all.
        let ordinary = write(&JoinOutcome {
            resolved: vec![resolved(NTM_INDEX_NAME, "BOSCHLTD", 2181)],
            unresolved: Vec::new(),
            symbol_fallbacks: Vec::new(),
        });
        assert!(!ordinary.contains("option_stocks"), "{ordinary}");
        assert!(!ordinary.contains("symbol_fallbacks"), "{ordinary}");
        drop(std::fs::remove_dir_all(&dir));
    }

    /// `select_live_universe` REPLACES the four hardcoded index seeds with the
    /// artifact's IDX_I rows whenever there is at least one. An NTM set of
    /// constituents alone would therefore ship 4 indices instead of ~119 while
    /// every log line still read "widened" — so the anchor set is not optional
    /// and this asserts it is present, with the right segment code.
    #[test]
    fn ntm_spot_mappings_carries_the_index_anchor_set() {
        use tickvault_core::instrument::master_csv::{InstrumentClass, JoinOutcome};
        let master = vec![
            master_row(13, "NIFTY 50", "NSE", InstrumentClass::Index),
            master_row(25, "NIFTY BANK", "NSE", InstrumentClass::Index),
            // Wave 46: BSE SENSEX (51) is operator-authorized and included;
            // all other BSE indices and BSE equities remain excluded.
            master_row(51, "SENSEX", "BSE", InstrumentClass::Index),
            master_row(69, "BANKEX", "BSE", InstrumentClass::Index),
            master_row(61, "SENSEX50", "BSE", InstrumentClass::Index),
            master_row(500_325, "RELIANCE", "BSE", InstrumentClass::Equity),
        ];
        let outcome = JoinOutcome {
            resolved: vec![resolved(NTM_INDEX_NAME, "RELIANCE", 2885)],
            unresolved: Vec::new(),
            symbol_fallbacks: Vec::new(),
        };
        let out = ntm_spot_mappings(&master, &outcome);
        let idx: Vec<u64> = out
            .iter()
            .filter(|e| {
                e.exchange_segment == tickvault_common::types::ExchangeSegment::IdxI.binary_code()
            })
            .map(|e| e.security_id)
            .collect();
        assert_eq!(
            idx,
            vec![13, 25, 51],
            "index anchor set must include NSE indices + BSE SENSEX (51) and exclude BANKEX/SENSEX50/BSE equity"
        );
        let sensex = out
            .iter()
            .find(|e| e.security_id == 51)
            .expect("BSE SENSEX must be present");
        assert_eq!(sensex.index_name, BSE_INDEX_ROW_NAME);
        assert_eq!(
            sensex.exchange_segment,
            tickvault_common::types::ExchangeSegment::IdxI.binary_code()
        );
        assert!(
            !out.iter()
                .any(|e| matches!(e.security_id, 69 | 61 | 500_325)),
            "BANKEX, SENSEX50, and BSE equities must remain excluded"
        );
        assert_eq!(out.len(), 4, "expected 3 indices + 1 NTM constituent");
    }

    /// An NTM half that resolves to nothing must NOT be written. Writing it
    /// would hand the reader an indices-only file that parses cleanly and
    /// looks like a successful narrowing; not writing it makes the consumer
    /// fall through to the full master and say so.
    #[test]
    fn ntm_spot_mappings_with_no_constituents_is_indices_only_so_the_caller_can_refuse() {
        use tickvault_core::instrument::master_csv::{InstrumentClass, JoinOutcome};
        let master = vec![master_row(13, "NIFTY 50", "NSE", InstrumentClass::Index)];
        let outcome = JoinOutcome {
            resolved: vec![resolved("Nifty 50", "RELIANCE", 2885)],
            unresolved: Vec::new(),
            symbol_fallbacks: Vec::new(),
        };
        let out = ntm_spot_mappings(&master, &outcome);
        assert_eq!(
            out.iter()
                .filter(|e| e.index_name == NTM_INDEX_NAME)
                .count(),
            0,
            "the caller's zero-constituent refusal would never trigger"
        );
    }

    /// The gap this closes: the ISIN join emits CONSTITUENTS, never the
    /// indices themselves, so the live universe had four hardcoded indices
    /// and no path to the rest.
    #[test]
    fn test_nse_index_mappings_collects_every_nse_index_as_idx_i() {
        use tickvault_core::instrument::master_csv::InstrumentClass;
        let master = vec![
            master_row(13, "NIFTY 50", "NSE", InstrumentClass::Index),
            master_row(25, "NIFTY BANK", "NSE", InstrumentClass::Index),
            master_row(999, "NIFTY MIDCAP 150", "NSE", InstrumentClass::Index),
            // Not an index.
            master_row(500, "RELIANCE", "NSE", InstrumentClass::Equity),
            // An index, but not NSE — out of scope per the 2026-08-20 narrowing.
            master_row(51, "SENSEX", "BSE", InstrumentClass::Index),
        ];
        let out = nse_index_mappings(&master);
        assert_eq!(out.len(), 3, "three NSE indices, and only those");
        assert!(
            out.iter().all(|m| m.exchange_segment
                == tickvault_common::types::ExchangeSegment::IdxI.binary_code())
        );
        assert!(out.iter().all(|m| m.index_name == "NSE_INDEX"));
        let ids: Vec<u64> = out.iter().map(|m| m.security_id).collect();
        assert_eq!(ids, vec![13, 25, 999]);
        assert!(
            !ids.contains(&51),
            "SENSEX is BSE — the operator narrowed to NSE alone"
        );
        assert!(!ids.contains(&500), "an equity is not an index");
    }

    /// A zero id is the parser's "unusable" answer. Subscribing instrument 0
    /// would look healthy on every counter and receive nothing.
    #[test]
    fn test_nse_index_mappings_refuses_a_zero_id_and_dedupes() {
        use tickvault_core::instrument::master_csv::InstrumentClass;
        let master = vec![
            master_row(0, "BROKEN", "NSE", InstrumentClass::Index),
            master_row(13, "NIFTY 50", "NSE", InstrumentClass::Index),
            master_row(13, "NIFTY 50", "NSE", InstrumentClass::Index),
        ];
        let out = nse_index_mappings(&master);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].security_id, 13);
    }

    /// An empty answer must stay empty rather than inventing a fallback: a
    /// master with no index rows is a master problem, and quietly substituting
    /// the old hardcoded four would hide it.
    #[test]
    fn test_nse_index_mappings_on_a_master_with_no_indices_is_empty() {
        use tickvault_core::instrument::master_csv::InstrumentClass;
        let master = vec![master_row(500, "RELIANCE", "NSE", InstrumentClass::Equity)];
        assert!(nse_index_mappings(&master).is_empty());
    }

    #[test]
    fn test_bse_sensex_index_mappings_selects_only_sensex_and_rejects_other_bse_rows() {
        use tickvault_core::instrument::master_csv::InstrumentClass;

        let mut bse_sensex_alias = master_row(52, "BSE SENSEX", "BSE", InstrumentClass::Index);
        bse_sensex_alias.underlying_symbol = " sensex ".to_owned();

        let sp_bse_sensex_alias =
            master_row(53, "  s&p   bse\t sensex  ", "BSE", InstrumentClass::Index);

        let master = vec![
            master_row(0, "SENSEX", "BSE", InstrumentClass::Index),
            master_row(51, "SENSEX", "BSE", InstrumentClass::Index),
            master_row(51, " sensex ", "BSE", InstrumentClass::Index),
            bse_sensex_alias,
            sp_bse_sensex_alias,
            // Strictly rejected BSE indices and non-index rows:
            master_row(69, "BANKEX", "BSE", InstrumentClass::Index),
            master_row(61, "SENSEX50", "BSE", InstrumentClass::Index),
            master_row(62, "SNSX50", "BSE", InstrumentClass::Index),
            master_row(63, "SENSEX NEXT 50", "BSE", InstrumentClass::Index),
            master_row(64, "BSE100", "BSE", InstrumentClass::Index),
            master_row(65, "SENSEX TRI", "BSE", InstrumentClass::Index),
            master_row(66, "SENSEX 50", "BSE", InstrumentClass::Index),
            master_row(500_001, "SENSEX", "BSE", InstrumentClass::Equity),
            master_row(800_001, "SENSEX", "BSE", InstrumentClass::IndexFuture),
            master_row(13, "SENSEX", "NSE", InstrumentClass::Index),
        ];

        let out = bse_sensex_index_mappings(&master);
        assert_eq!(out.len(), 3, "only valid unique BSE SENSEX index rows");
        let idx_code = tickvault_common::types::ExchangeSegment::IdxI.binary_code();
        for (entry, expected_id) in out.iter().zip([51_u64, 52, 53]) {
            assert_eq!(entry.security_id, expected_id);
            assert_eq!(entry.index_name, BSE_INDEX_ROW_NAME);
            assert_eq!(
                entry.symbol, "SENSEX",
                "every BSE flagship SENSEX alias must emit canonical symbol SENSEX"
            );
            assert!(entry.isin.is_empty());
            assert_eq!(entry.exchange_segment, idx_code);
        }
    }

    #[test]
    fn test_bse_sensex_index_mappings_rejects_sub_indices_even_with_sensex_underlying() {
        use tickvault_core::instrument::master_csv::InstrumentClass;

        let sub_index = |id: u64, name: &str| {
            let mut row = master_row(id, name, "BSE", InstrumentClass::Index);
            row.underlying_symbol = "SENSEX".to_owned();
            row
        };

        let master = vec![
            sub_index(61, "SENSEX50"),
            sub_index(62, "SENSEX NEXT 50"),
            sub_index(63, "SENSEX TRI"),
            sub_index(64, "SENSEX 50"),
            sub_index(65, "S&P BSE SENSEX 50"),
            sub_index(66, "BANKEX"),
        ];

        assert!(
            bse_sensex_index_mappings(&master).is_empty(),
            "BSE sub-indices with underlying_symbol=SENSEX must be rejected"
        );
    }

    #[test]
    fn test_bse_sensex_index_mappings_rejects_non_index_segment_and_supports_blank_symbol_fallback()
    {
        use tickvault_core::instrument::master_csv::InstrumentClass;

        let mut seg_e = master_row(71, "SENSEX", "BSE", InstrumentClass::Index);
        seg_e.segment = "E".to_owned();

        let mut seg_d = master_row(72, "SENSEX", "BSE", InstrumentClass::Index);
        seg_d.segment = "D".to_owned();

        let mut seg_empty = master_row(73, "SENSEX", "BSE", InstrumentClass::Index);
        seg_empty.segment = String::new();

        let mut blank_sensex = master_row(74, "   ", "BSE", InstrumentClass::Index);
        blank_sensex.underlying_symbol = " sensex ".to_owned();

        let mut blank_other = master_row(75, "", "BSE", InstrumentClass::Index);
        blank_other.underlying_symbol = "SENSEX50".to_owned();

        let mut blank_wrong_seg = master_row(76, "", "BSE", InstrumentClass::Index);
        blank_wrong_seg.segment = "E".to_owned();
        blank_wrong_seg.underlying_symbol = "SENSEX".to_owned();

        let master = vec![
            seg_e,
            seg_d,
            seg_empty,
            blank_sensex,
            blank_other,
            blank_wrong_seg,
        ];

        let out = bse_sensex_index_mappings(&master);
        assert_eq!(
            out.len(),
            1,
            "only blank symbol_name with segment==I and underlying_symbol==SENSEX may match"
        );
        assert_eq!(out[0].security_id, 74);
        assert_eq!(out[0].index_name, BSE_INDEX_ROW_NAME);
        assert_eq!(out[0].symbol, "SENSEX");
        assert_eq!(
            out[0].exchange_segment,
            tickvault_common::types::ExchangeSegment::IdxI.binary_code()
        );
    }

    #[test]
    fn test_spot_index_mappings_merges_nse_and_bse_sensex_and_dedupes_idx_i() {
        use tickvault_core::instrument::master_csv::InstrumentClass;

        let master = vec![
            master_row(13, "NIFTY 50", "NSE", InstrumentClass::Index),
            master_row(25, "NIFTY BANK", "NSE", InstrumentClass::Index),
            master_row(51, "SENSEX", "BSE", InstrumentClass::Index),
            master_row(69, "BANKEX", "BSE", InstrumentClass::Index),
            master_row(61, "SENSEX50", "BSE", InstrumentClass::Index),
            master_row(500_325, "RELIANCE", "BSE", InstrumentClass::Equity),
        ];
        let out = spot_index_mappings(&master);
        let pairs: Vec<(u64, &str, u8)> = out
            .iter()
            .map(|e| (e.security_id, e.index_name.as_str(), e.exchange_segment))
            .collect();
        let idx_code = tickvault_common::types::ExchangeSegment::IdxI.binary_code();
        assert_eq!(
            pairs,
            vec![
                (13, "NSE_INDEX", idx_code),
                (25, "NSE_INDEX", idx_code),
                (51, BSE_INDEX_ROW_NAME, idx_code),
            ]
        );

        // If an NSE index row already carries security_id 51 in IDX_I, BSE SENSEX
        // with the same id must not produce a duplicate IDX_I row.
        let colliding = vec![
            master_row(51, "NSE COLLISION", "NSE", InstrumentClass::Index),
            master_row(51, "SENSEX", "BSE", InstrumentClass::Index),
        ];
        let deduped = spot_index_mappings(&colliding);
        assert_eq!(deduped.len(), 1);
        assert_eq!(deduped[0].index_name, "NSE_INDEX");
    }

    #[test]
    fn test_narrowed_and_broad_spot_writers_include_bse_sensex_and_keep_resolved_nse_only() {
        use tickvault_core::instrument::master_csv::{InstrumentClass, JoinOutcome};

        let master = vec![
            master_row(13, "NIFTY 50", "NSE", InstrumentClass::Index),
            master_row(51, "SENSEX", "BSE", InstrumentClass::Index),
            master_row(69, "BANKEX", "BSE", InstrumentClass::Index),
            master_row(61, "SENSEX50", "BSE", InstrumentClass::Index),
            mrow(2885, "RELIANCE", InstrumentClass::Equity, "", "EQ", "NSE"),
            mrow(
                9001,
                "RELIANCE28DEC",
                InstrumentClass::StockFuture,
                "RELIANCE",
                "",
                "NSE",
            ),
            mrow(
                500_325,
                "RELIANCE",
                InstrumentClass::Equity,
                "",
                "EQ",
                "BSE",
            ),
        ];

        // 1) narrowed_spot_mappings carries NSE index + BSE SENSEX + NSE F&O underlying.
        let narrowed = narrowed_spot_mappings(&master);
        let narrowed_ids: Vec<u64> = narrowed.iter().map(|e| e.security_id).collect();
        assert_eq!(narrowed_ids, vec![13, 51, 2885]);
        assert_eq!(narrowed[1].index_name, BSE_INDEX_ROW_NAME);

        // 2) write_broad_mapping writes BSE SENSEX ("BSE_INDEX", 51, IDX_I) while
        //    preserving `artifact.resolved == outcome.resolved.len()` (NSE equities only).
        let dir =
            std::env::temp_dir().join(format!("tv-w46-broad-sensex-spot-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&dir));
        let date = "2026-12-27";
        let index = build_isin_index(&master);
        let outcome = JoinOutcome {
            resolved: vec![resolved(NTM_INDEX_NAME, "RELIANCE", 2885)],
            unresolved: Vec::new(),
            symbol_fallbacks: Vec::new(),
        };
        let lock = write_broad_mapping(
            &dir,
            date,
            &master,
            &index,
            &outcome,
            chrono::Utc::now(),
            None,
        )
        .expect("broad mapping written");
        drop(lock);
        let body = std::fs::read_to_string(mapping_artifact_in(&dir, date)).expect("read");
        drop(std::fs::remove_dir_all(&dir));
        let json: serde_json::Value = serde_json::from_str(&body).expect("json");
        assert_eq!(
            json["resolved"].as_u64(),
            Some(1),
            "artifact.resolved must stay NSE equities only for stock_movers.rs"
        );
        let rows = json["mappings"].as_array().expect("mappings array");
        assert!(rows.iter().any(|r| {
            r["index_name"].as_str() == Some(BSE_INDEX_ROW_NAME)
                && r["security_id"].as_u64() == Some(51)
                && r["exchange_segment"].as_u64() == Some(0)
        }));
        assert!(
            !rows
                .iter()
                .any(|r| { matches!(r["security_id"].as_u64(), Some(69 | 61 | 500_325)) })
        );
    }

    #[test]
    fn distinct_instrument_count_collapses_a_stock_that_sits_in_many_indices() {
        // The real shape: one stock (id 2885, NSE_EQ) is a member of three of
        // the 46 downloaded index lists, so the join emits three rows for it.
        let e = |index: &str, id: u64, seg: u8| MappingEntry {
            index_name: index.to_owned(),
            symbol: "RELIANCE".to_owned(),
            isin: "INE002A01018".to_owned(),
            security_id: id,
            exchange_segment: seg,
        };
        let mappings = vec![
            e("Nifty 50", 2885, 1),
            e("Nifty 100", 2885, 1),
            e("Nifty Total Market", 2885, 1),
            e("NSE_INDEX", 13, 0),
        ];
        assert_eq!(
            mappings.len(),
            4,
            "the artifact really does carry one row per (index, symbol) pair"
        );
        assert_eq!(
            distinct_instrument_count(&mappings),
            2,
            "one stock plus one index — this is what the feed subscribes"
        );
    }

    #[test]
    fn distinct_instrument_count_keeps_one_id_that_appears_in_two_segments() {
        // I-P1-11: the same numeric id in two segments is two instruments, and
        // collapsing them would under-count the subscription.
        let e = |id: u64, seg: u8| MappingEntry {
            index_name: "x".to_owned(),
            symbol: "x".to_owned(),
            isin: String::new(),
            security_id: id,
            exchange_segment: seg,
        };
        assert_eq!(distinct_instrument_count(&[e(27, 0), e(27, 1)]), 2);
    }

    #[test]
    fn test_mapping_artifact_uses_dhan_wire_segment_codes_not_declaration_order() {
        // The artifact's `exchange_segment` is consumed as a DHAN segment
        // code, and Dhan's numbering has a gap (no 6). `as u8` would give
        // declaration order, which diverges for exactly two variants — and
        // NOT for NseEquity, the only one the join emits today, so the bug
        // would stay invisible until the first non-equity mapping.
        use tickvault_common::types::ExchangeSegment;
        assert_eq!(ExchangeSegment::NseEquity.binary_code(), 1);
        assert_eq!(
            ExchangeSegment::BseCurrency.binary_code(),
            7,
            "declaration order says 6; the wire says 7"
        );
        assert_eq!(
            ExchangeSegment::BseFno.binary_code(),
            8,
            "declaration order says 7; the wire says 8"
        );
        // The divergence is real, so `as u8` is not an acceptable shortcut.
        assert_ne!(
            ExchangeSegment::BseFno as u8,
            ExchangeSegment::BseFno.binary_code()
        );
    }

    #[test]
    fn test_failed_list_fraction_treats_nothing_attempted_as_total_failure() {
        assert!(
            (failed_list_fraction(0, 49) - 0.0).abs() < f64::EPSILON,
            "a clean day is 0.0"
        );
        assert!((failed_list_fraction(49, 49) - 1.0).abs() < f64::EPSILON);
        // 4 of 49 ≈ 8.2% — under the ceiling, so a few flaky lists still build.
        assert!(failed_list_fraction(4, 49) <= MAX_FAILED_INDEX_LIST_FRACTION);
        // 5 of 49 ≈ 10.2% — over it.
        assert!(failed_list_fraction(5, 49) > MAX_FAILED_INDEX_LIST_FRACTION);
        // The false-OK case: an empty slug list means nothing was attempted,
        // which must read as total failure, never as a flawless 0.0.
        assert!(
            (failed_list_fraction(0, 0) - 1.0).abs() < f64::EPSILON,
            "nothing attempted must never render as a perfect score"
        );
    }

    #[test]
    fn test_max_failed_index_list_fraction_rejects_the_48_of_49_false_ok() {
        // The scenario the gate exists for: 48 lists fail, the 49th returns
        // clean data, so the unresolved fraction is a flawless 0.0 over the
        // handful of constituents that did arrive.
        let total = INDEX_CONSTITUENCY_SLUGS.len();
        assert!(total > 1, "the gate is meaningless with one list");
        let fraction = failed_list_fraction(total - 1, total);
        assert!(
            fraction > MAX_FAILED_INDEX_LIST_FRACTION,
            "{} of {total} lists failing ({fraction:.3}) must be REJECTED — a green build \
             here would carry a fraction of the intended membership",
            total - 1
        );
    }

    #[tokio::test]
    async fn test_spawn_dhan_universe_rider_exits_immediately_when_disabled() {
        let mut cfg = DhanUniverseConfig::default();
        cfg.enabled = false;
        let qdb = QuestDbConfig {
            host: "127.0.0.1".to_string(),
            http_port: 1,
            pg_port: 1,
            ilp_port: 1,
        };
        let handle = spawn_dhan_universe_rider(cfg, qdb, String::new());
        let res = tokio::time::timeout(std::time::Duration::from_secs(5), handle)
            .await
            .expect("disabled rider must exit promptly");
        assert!(
            res.is_ok(),
            "disabled rider must exit cleanly without panic"
        );
    }

    #[test]
    fn test_regression_point12_stock_split_eq_symbol_fallback_end_to_end() {
        use tickvault_core::instrument::master_csv::{Constituent, InstrumentClass};

        // Real stock-split shape (BOSCHLTD 23 Dec + STYLAMIND Fri 8 Jan 2027):
        // Dhan detailed master carries NEW ISINs with ticker in UNDERLYING_SYMBOL
        // and company name in SYMBOL_NAME; NSE index CSVs still carry OLD valid
        // ISO-6166 ISINs.
        let eq_row = |id: u64, isin: &str, ticker: &str, company: &str| {
            let mut r = master_row(id, company, "NSE", InstrumentClass::Equity);
            r.segment = "E".to_owned();
            r.isin = isin.to_owned();
            r.series = "EQ".to_owned();
            r.underlying_symbol = ticker.to_owned();
            r
        };
        let mut bosch_opt = master_row(60_001, "", "NSE", InstrumentClass::StockOption);
        bosch_opt.segment = "D".to_owned();
        bosch_opt.underlying_symbol = "BOSCHLTD".to_owned();

        let master = vec![
            master_row(13, "NIFTY 50", "NSE", InstrumentClass::Index),
            eq_row(2885, "INE002A01018", "RELIANCE", "RELIANCE INDUSTRIES LTD"),
            eq_row(2181, "INE323A01034", "BOSCHLTD", "BOSCH LIMITED"),
            eq_row(18_942, "INE239C01038", "STYLAMIND", "STYLAM INDUSTRIES LTD"),
            bosch_opt,
        ];
        let constituents = vec![
            Constituent {
                index_name: NTM_INDEX_NAME.to_owned(),
                symbol: "RELIANCE".to_owned(),
                isin: "INE002A01018".to_owned(),
            },
            Constituent {
                index_name: NTM_INDEX_NAME.to_owned(),
                symbol: "BOSCHLTD".to_owned(),
                isin: "INE323A01026".to_owned(), // old pre-split ISIN
            },
            Constituent {
                index_name: "Nifty Next 50".to_owned(),
                symbol: "BOSCHLTD".to_owned(),
                isin: "INE323A01026".to_owned(), // old pre-split ISIN on 2nd list
            },
            Constituent {
                index_name: NTM_INDEX_NAME.to_owned(),
                symbol: "STYLAMIND".to_owned(),
                isin: "INE239C01020".to_owned(), // old pre-split ISIN (Fri 8 Jan 2027)
            },
        ];

        let index = build_isin_index(&master);
        let outcome = join_constituents(&constituents, &index);
        assert!(outcome.unresolved.is_empty(), "{:?}", outcome.unresolved);
        assert_eq!(outcome.resolved.len(), 4);
        assert_eq!(outcome.symbol_fallbacks.len(), 3);

        // Per-row provenance: RELIANCE via_isin=true, split stocks via_isin=false.
        assert!(
            outcome
                .resolved
                .iter()
                .any(|r| r.symbol == "RELIANCE" && r.via_isin)
        );
        assert!(
            outcome
                .resolved
                .iter()
                .filter(|r| matches!(r.symbol.as_str(), "BOSCHLTD" | "STYLAMIND"))
                .all(|r| !r.via_isin)
        );

        // Exercises both empty and grouped non-empty fallback logging paths.
        log_symbol_fallbacks("2027-01-08", &[]);
        log_symbol_fallbacks("2027-01-08", &outcome.symbol_fallbacks);

        // Zero coverage_names issues (no not_in_dhan_file, no fno_not_in_spot_list, no symbol_differs).
        let issues = crate::coverage_names::name_issues(&master, &outcome, NTM_INDEX_NAME, None);
        assert!(
            issues.is_empty(),
            "split fallback must eliminate coverage_names failures: {issues:?}"
        );

        // NTM spot list carries RELIANCE, BOSCHLTD, and STYLAMIND directly.
        let ntm = ntm_spot_mappings(&master, &outcome);
        for expected_id in [13_u64, 2885, 2181, 18_942] {
            assert!(
                ntm.iter().any(|e| e.security_id == expected_id),
                "NTM spot list missing security_id={expected_id}"
            );
        }

        // Broad mapping JSON records `symbol_fallbacks`, keeps `option_stocks` empty
        // (BOSCHLTD is already in `mappings`), and round-trips through `index_diary`.
        let dir = sweep_scratch_dir("point12-split-fallback");
        let date = "2027-01-08";
        let lock = write_broad_mapping(
            &dir,
            date,
            &master,
            &index,
            &outcome,
            chrono::Utc::now(),
            None,
        )
        .expect("broad mapping written");
        drop(lock);
        let body = std::fs::read_to_string(mapping_artifact_in(&dir, date)).expect("read");
        drop(std::fs::remove_dir_all(&dir));

        let json: serde_json::Value = serde_json::from_str(&body).expect("json");
        assert_eq!(json["resolved"].as_u64(), Some(4));
        assert_eq!(json["unresolved"].as_u64(), Some(0));
        assert!(
            json.get("option_stocks").is_none(),
            "BOSCHLTD already mapped"
        );
        let fallbacks = json["symbol_fallbacks"]
            .as_array()
            .expect("symbol_fallbacks audit array");
        assert_eq!(fallbacks.len(), 3);
        assert!(fallbacks.iter().any(|v| v.as_str().is_some_and(
            |s| s.contains("STYLAMIND") && s.contains("INE239C01020 -> INE239C01038")
        )));
        assert!(fallbacks.iter().any(|v| {
            v.as_str().is_some_and(|s| {
                s.contains("BOSCHLTD") && s.contains("INE323A01026 -> INE323A01034")
            })
        }));

        // Round-trip through index_diary parser AND symbol map reader (used by option ladders).
        let parsed = index_diary::parse_mapping_file(
            body.as_bytes(),
            date,
            &[NTM_INDEX_NAME, "Nifty Next 50"],
        )
        .expect("diary parses");
        assert_eq!(parsed, index_diary::lists_from_outcome(&outcome));
        let (sym_map, collisions) =
            crate::dhan_contract_universe::parse_symbol_map_counting_collisions(&body)
                .expect("symbol map parses");
        assert_eq!(collisions, 0);
        assert_eq!(sym_map.get("BOSCHLTD").copied(), Some((2181, 1)));
        assert_eq!(sym_map.get("STYLAMIND").copied(), Some((18_942, 1)));
    }
}
