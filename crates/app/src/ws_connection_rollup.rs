//! Per-CONNECTION daily WebSocket rollup — the fold that fills
//! `ws_connection_daily`.
//!
//! ## What this answers, and why the existing tables did not
//!
//! Operator directive 2026-08-29 (typos preserved): *"see how will you always
//! montiro in a day si there a wesbcoekt dsiconnect or websocket reocnenct
//! happened for all the conecntons dude ... based on evry day we ened to
//! cpature this rpeicsley rigth dude"*, under the standing *"always ensure to
//! achieve O(1) always"*.
//!
//! The capture was never the gap. `ws_event_audit` has carried one row per
//! lifecycle event per connection since 2026-08-20, and `feed_episode_audit`
//! carries the classified episodes with blame — both keyed on
//! `(feed, ws_type, connection_index)`. What did not exist was a DAILY
//! VERDICT at that grain: `feed_scoreboard_daily` sums all sixteen
//! connections into one row per feed, so "did connection 7 drop today?" could
//! only be answered by scanning a day of events and grouping them by hand.
//!
//! This module folds both sources into one row per connection per day, so
//! that question becomes a single keyed row read.
//!
//! ## Complexity
//!
//! O(events) once per day over a bounded day of rows, O(1) per event, and
//! O(connections) rows written — sixteen at the authorized socket budget.
//! Nothing here runs on the tick hot path; it is a post-close cold-path job.
//! The QUERY it enables is the O(1) part: one row per connection per day,
//! reached by its DEDUP key.
//!
//! ## Why both sources, and not just the episodes
//!
//! A connection that ran all day without incident produces ZERO episode rows.
//! Folding episodes alone would therefore emit no row for exactly the
//! connections that were healthy — and an absent row is indistinguishable
//! from a connection that never started, or from the rollup not having run.
//! That is the absent-series false-OK this repository was bitten by on
//! 2026-08-28 (`tv_depth_rows_spilled_total` published no series at all while
//! its sibling counted 104,540 drops, and the absence read as a healthy zero).
//!
//! So the connection SET comes from `ws_event_audit` — every connection that
//! produced any lifecycle event, healthy or not — and the classified incident
//! counts come from `feed_episode_audit`. A connection present in the episode
//! table but absent from the event table still gets a row, with
//! `saw_any_event = false`, because that combination is itself a finding.
//!
//! ## ✅ RESOLVED 2026-08-29 — a socket that never came up IS now visible
//!
//! **This section described an OPEN gap for a few hours on 2026-08-29 and the
//! gap is now CLOSED. The history is kept because the reasoning is what makes
//! the fix legible, and because a section that silently flips from "cannot" to
//! "can" teaches the next reader nothing.**
//!
//! WHAT CHANGED: `WsEventKind::DialStarted` is emitted once per connection at
//! the top of `run_connection_with_commands`, BEFORE the first dial. The fold
//! sets `dial_started` from it and deliberately does NOT set `saw_any_event`,
//! because a dial that failed is precisely the socket doing nothing. So
//! `dial_started = true` with `connects = 0` is now a keyed row meaning THIS
//! SOCKET NEVER CAME UP, and `clean_day()` refuses it.
//!
//! WHAT REMAINS, precisely -- CORRECTED 2026-08-29, because the first
//! version of this paragraph said "two such paths" and there are THREE, and
//! the one it omitted is the largest:
//!
//! 1. The planner refuses a non-market-data endpoint (`continue`, coded
//!    `WS-GAP-03`).
//! 2. The planner finds no registered supervisor (`continue`, coded
//!    `WS-GAP-03`).
//! 3. **The connection is never PLANNED at all** -- e.g. a depth pool whose
//!    instrument set never resolves, so it never enters `plan.connections`
//!    and `dial_planned_connections` is never called for it. This is the
//!    recorded 2026-08-21 ten-dark-sockets shape, and it is precisely the
//!    case the operator keeps asking about.
//!
//! Paths 1 and 2 are logged and not silent. Path 3 is NOT in this table, and
//! its absence still reads like "never scheduled" -- which for an unplanned
//! connection is literally true, and is exactly why it is unsatisfying: the
//! set this table can describe is the set that got a TASK, not the set the
//! operator AUTHORIZED. Closing it needs the authorized set recorded at boot,
//! which is a separate change.
//!
//! A partial enumeration reads exactly like a complete one -- this file's own
//! lesson, applied to this file, one paragraph after it was written.
//!
//! CLOSED 2026-08-29 -- the EPISODE-HALF false-OK, which was a fourth path and
//! a worse one, because it made a row that DID exist lie. Six of this row's
//! fields (`disconnects_market`, `disconnects_off_hours`, `stalls`, `restarts`
//! and the three `blame_*`) come from a SECOND query against
//! `feed_episode_audit`, and that query is allowed to fail: the row is written
//! anyway with those six at zero, because a partial row beats no row. Whether
//! it HAD failed lived only in the `info!` line below, so the persisted row was
//! indistinguishable from a genuinely quiet day and `clean_day` rendered TRUE
//! off six zeros nobody had measured.
//!
//! The sharpest case is an in-market PROCESS DEATH: it is synthesized straight
//! into `feed_episode_audit` and has NO `ws_event_audit` trace at all, so
//! `restarts` is the ONLY field carrying it. On a day the process died and the
//! episode read failed or merely lagged this rollup, every other field was
//! legitimately zero and nothing contradicted the verdict. `stalls` has the
//! same shape -- `StallRestarted` sets `saw_any_event` and no counted column.
//! `episodes_complete` is now a persisted column and a `clean_day` term, so an
//! unmeasured episode half reads as degraded rather than clean.
//!
//! The original reasoning, retained:
//!
//! The connection set was OBSERVED, not AUTHORIZED. Both sources were things
//! that HAPPENED: a lifecycle event, or a classified episode. A connection
//! the lane planned and then failed to dial produced NEITHER, because there
//! was no `WsEventKind` for a failed dial — the seven kinds are connected /
//! disconnected / disconnected_off_hours / reconnected / sleep_entered /
//! sleep_resumed / stall_restarted, and every one presupposes a socket the
//! supervisor had something to act on.
//!
//! ⚠ CORRECTED 2026-08-29, hours after this section was written, and the
//! error is worth keeping rather than quietly editing away: the first
//! version of this paragraph enumerated SIX kinds and omitted
//! `StallRestarted`. A section written specifically to stop a claim rotting
//! shipped a false enumeration on its first day — and this very file already
//! names the seventh kind further down, so it contradicted its own module.
//! That is the `day_ohlc_tracker` class exactly: the rot is not in the old
//! text, it is in the moment of writing.
//!
//! The narrower honesty that omission cost: `StallRestarted` maps to the
//! episode kind `never_streamed_restart`, whose own doc describes killing
//! and relaunching an *"alive-but-silent (or never-streamed)"* child. So a
//! socket that connected but never delivered a byte CAN produce an episode
//! row and IS visible here. The blind spot is narrower than the first draft
//! implied and is stated precisely below.
//!
//! So the blind spot is precisely this: a connection that never completed a
//! TCP/TLS handshake at all. It is absent from this table, and an absent row
//! reads exactly like a connection that was never planned. A socket that
//! connected and then went silent is NOT in the blind spot — the stall
//! supervisor acts on it and that action is recorded.
//!
//! The blind spot is not hypothetical: on 2026-08-12 the main feed failed
//! twelve dial attempts in a row with `HTTP 400` and never completed a
//! handshake all session. That socket would appear here as nothing at all.
//!
//! It is stated here rather than papered over because the question this
//! module was built to answer is *"for ALL the connections"*, and on this
//! one case the honest answer is that it does not know. The signals that DO
//! see it today are `tv_dhan_ws_dial_failed_total{endpoint,reason}` and the
//! `WS-GAP-03` coded error — both CloudWatch-side, neither in this table.
//!
//! Closing it properly means recording the PLANNED connection set at attach
//! (a new kind, written once per connection before the first dial) so that
//! planned-minus-observed becomes a keyed row rather than an inference.
//! That is a change to the live lane's boot path and a new SYMBOL value in a
//! DEDUP-keyed table, so it is deliberately NOT smuggled in beside a fold —
//! it is its own change with its own review.
//!
//! Deriving the expected set from the 16-socket authorization instead would
//! be WORSE, and the reason is worth recording: the pool plans sockets from
//! instrument counts (the main feed packs, depth spreads one instrument per
//! connection), so the planned count moves day to day. Asserting sixteen
//! would manufacture eight false "never came up" rows on an ordinary day —
//! a fabricated finding, which is worse than a missing one.

use std::collections::BTreeMap;

use tickvault_storage::ws_connection_daily_persistence::WsConnectionDailyRow;

use crate::feed_scoreboard_boot::{EpisodeTally, day_bounds_micros, fold_episode_into_tally};

/// The composite connection identity: `(feed, ws_type, connection_index)`.
/// This is the I-P1-11 composite-uniqueness discipline extended to WebSocket
/// streams — the same key `ws_event_audit` and `feed_episode_audit` use, so
/// the three tables join without translation.
pub type ConnKey = (String, String, i64);

/// Wire label for a `connected` lifecycle event.
pub const EVENT_KIND_CONNECTED: &str = "connected";
/// Wire label for an in-session `disconnected` lifecycle event.
pub const EVENT_KIND_DISCONNECTED: &str = "disconnected";
/// Wire label for an off-hours `disconnected` lifecycle event.
pub const EVENT_KIND_DISCONNECTED_OFF_HOURS: &str = "disconnected_off_hours";
/// Wire label for a successful `reconnected` lifecycle event.
pub const EVENT_KIND_RECONNECTED: &str = "reconnected";
/// Wire label for a further failed attempt inside one outage.
const EVENT_KIND_OUTAGE_CONTINUED: &str = "outage_continued";
/// `ws_event_audit.reason` of the close a deliberate stop makes.
const REASON_SHUTDOWN: &str = "shutdown";
const MICROS_PER_SEC: i64 = 1_000_000;
/// Wire label for the lane BEGINNING to dial a connection.
///
/// The only kind that fires before a socket can deliver, and the one that
/// makes a never-opened connection visible instead of absent.
pub const EVENT_KIND_DIAL_STARTED: &str = "dial_started";

/// Older Dhan pool writers kept the transport label `connected` when an
/// acknowledgement closed an observed gap. Only those gap-closing rows
/// carried downtime or failed attempts. Zero/zero is ambiguous on old rows.
pub(crate) fn daily_event_kind<'a>(
    feed: &str,
    ws_type: &str,
    kind: &'a str,
    down_secs: i64,
    attempts: i64,
) -> &'a str {
    if kind == EVENT_KIND_CONNECTED
        && feed == "dhan"
        && matches!(ws_type, "main_feed" | "depth_20" | "depth_200")
        && (down_secs > 0 || attempts > 0)
    {
        EVENT_KIND_RECONNECTED
    } else {
        kind
    }
}

/// The day's `ws_event_audit` rows, reduced to what the rollup folds.
///
/// A SEPARATE builder from `feed_scoreboard_boot::build_ws_events_day_sql`
/// deliberately: that shape is pinned by its own tests and read by the
/// classifier, and widening it to carry `pool_size` would put
/// this table's needs inside a query the blame path depends on. Two small
/// queries over the same bounded day cost less than one coupled one.
///
/// Micros literals — the ONLY representation legal in an embedded QuestDB
/// TIMESTAMP comparison (the 2026-04-28 regression lock).
#[must_use]
pub fn build_ws_connection_day_sql(target_ist_day: u64) -> String {
    let (start, end) = day_bounds_micros(target_ist_day);
    format!(
        "select feed, ws_type, connection_index, pool_size, event_kind, \
         down_secs, attempts, (ts / 1) as ts_micros, reason \
         from ws_event_audit where ts >= {start} and ts < {end} and {} order by ts",
        crate::ws_audit_consumer::held_set::NOT_A_CONTRACT_ROW_SQL
    )
}

/// Extract the `/exec` dataset rows. `None` on any shape mismatch — the
/// caller records that as "could not read", never as "no events".
fn parse_dataset(body: &str) -> Option<Vec<serde_json::Value>> {
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    Some(v.get("dataset")?.as_array()?.clone())
}

/// Fold a [`build_ws_connection_day_sql`] response into per-connection rows.
/// Pure. Returns the number of rows folded; `None` = the body itself was
/// unparsable (distinct from a body that parsed to zero rows).
///
/// Rows with an unexpected column shape are SKIPPED rather than panicking,
/// and skipped rows are excluded from the returned count so a caller can see
/// the difference between "folded 100" and "read 100, folded 3".
#[must_use]
pub fn fold_ws_event_rows(
    out: &mut BTreeMap<ConnKey, WsConnectionDailyRow>,
    body: &str,
) -> Option<usize> {
    let rows = parse_dataset(body)?;
    let mut folded = 0_usize;
    for row in rows {
        let cols = match row.as_array() {
            Some(c) if c.len() >= 7 => c,
            _ => continue,
        };
        let feed = cols[0].as_str().unwrap_or("").to_string();
        let ws_type = cols[1].as_str().unwrap_or("").to_string();
        let Some(conn_idx) = cols[2].as_i64() else {
            continue;
        };
        let pool_size = cols[3].as_i64().unwrap_or(0);
        let down_secs = cols[5].as_i64().unwrap_or(0);
        let attempts = cols[6].as_i64().unwrap_or(0);
        let kind = daily_event_kind(
            &feed,
            &ws_type,
            cols[4].as_str().unwrap_or(""),
            down_secs,
            attempts,
        );

        let entry = out
            .entry((feed.clone(), ws_type.clone(), conn_idx))
            .or_insert_with(|| WsConnectionDailyRow {
                feed,
                ws_type,
                connection_index: conn_idx,
                ..WsConnectionDailyRow::default()
            });

        // `dial_started` is the ONE kind that must not set `saw_any_event`.
        //
        // That flag means "the socket DID something", and it is what separates
        // healthy-all-day from never-appeared. A dial that failed is precisely
        // the socket doing nothing, so letting it set the flag would make a
        // dead connection read as a live one — turning the row added to make
        // the failure visible into the thing that hides it.
        if kind == EVENT_KIND_DIAL_STARTED {
            entry.dial_started = true;
        } else {
            entry.saw_any_event = true;
        }
        // pool_size is a configured value, identical on every row of a given
        // ws_type; take the largest seen so a truncated/zero row cannot
        // shrink it below the real pool.
        entry.pool_size = entry.pool_size.max(pool_size);

        match kind {
            EVENT_KIND_CONNECTED => {
                entry.connects = entry.connects.saturating_add(1);
                // The order line comes back from a clean close as `connected`
                // and carries its down time there (2026-12-24).
                let down_secs = down_secs.max(0);
                entry.total_down_secs = entry.total_down_secs.saturating_add(down_secs);
                entry.max_down_secs = entry.max_down_secs.max(down_secs);
            }
            EVENT_KIND_RECONNECTED => {
                entry.reconnects = entry.reconnects.saturating_add(1);
                entry.total_down_secs = entry.total_down_secs.saturating_add(down_secs);
                entry.max_down_secs = entry.max_down_secs.max(down_secs);
                entry.total_attempts = entry.total_attempts.saturating_add(attempts);
                entry.max_attempts = entry.max_attempts.max(attempts);
            }
            EVENT_KIND_DISCONNECTED | EVENT_KIND_DISCONNECTED_OFF_HOURS => {
                entry.disconnect_events = entry.disconnect_events.saturating_add(1);
            }
            // sleep_entered / sleep_resumed / stall_restarted are real events
            // and DO set `saw_any_event`, but they are not disconnects and
            // must not be counted as any. The stall count comes from the
            // classified episode table, which is the single tally rule.
            _ => {}
        }
        folded += 1;
    }
    Some(folded)
}

/// Add the time of every drop that never ended, and of every drop whose
/// come-back row carries no time, to the rows [`fold_ws_event_rows`] built from
/// the same `body`; the first kind is also marked `still_down`. Down time
/// otherwise arrives only on the come-back row, so a line that parked at 10:00
/// for the day read as 0 seconds.
///
/// The time runs from the line's FIRST drop since it was last up to
/// `end_micros` (the session close, or the check when that is earlier; IST
/// micros). A drop at or after that is not counted: a line closed after the
/// close is not an outage. Rows must be in time order. Pure, O(rows log
/// lines). Returns the lines marked; 0 on an unreadable body, which the fold
/// has already refused.
pub fn add_open_outages(
    out: &mut BTreeMap<ConnKey, WsConnectionDailyRow>,
    body: &str,
    end_micros: i64,
) -> usize {
    let mut down_since: BTreeMap<ConnKey, i64> = BTreeMap::new();
    for row in parse_dataset(body).unwrap_or_default() {
        let text = |column: usize| row.get(column).and_then(serde_json::Value::as_str);
        let number = |column: usize| row.get(column).and_then(serde_json::Value::as_i64);
        let (Some(feed), Some(ws_type), Some(index), Some(kind), Some(ts_micros)) =
            (text(0), text(1), number(2), text(4), number(7))
        else {
            continue;
        };
        let line = (feed.to_string(), ws_type.to_string(), index);
        match kind {
            EVENT_KIND_CONNECTED | EVENT_KIND_RECONNECTED => {
                // An app that died while the line was down forgot when it
                // dropped, so the next app's come-back row says 0 seconds.
                // The rows still say when.
                if let Some(since) = down_since.remove(&line)
                    && number(5) == Some(0)
                    && let Some(entry) = out.get_mut(&line)
                {
                    let secs = ts_micros.min(end_micros).saturating_sub(since) / MICROS_PER_SEC;
                    entry.total_down_secs = entry.total_down_secs.saturating_add(secs.max(0));
                    entry.max_down_secs = entry.max_down_secs.max(secs);
                }
            }
            // The close every line makes when the app is stopped on purpose
            // is not a drop of the line.
            EVENT_KIND_DISCONNECTED
            | EVENT_KIND_DISCONNECTED_OFF_HOURS
            | EVENT_KIND_OUTAGE_CONTINUED
                if text(8) != Some(REASON_SHUTDOWN) =>
            {
                down_since.entry(line).or_insert(ts_micros);
            }
            _ => {}
        }
    }
    let mut marked = 0_usize;
    for (line, since) in down_since {
        let open_secs = end_micros.saturating_sub(since) / MICROS_PER_SEC;
        if open_secs <= 0 {
            continue;
        }
        if let Some(entry) = out.get_mut(&line) {
            entry.still_down = true;
            entry.total_down_secs = entry.total_down_secs.saturating_add(open_secs);
            entry.max_down_secs = entry.max_down_secs.max(open_secs);
            marked = marked.saturating_add(1);
        }
    }
    marked
}

/// Where an unfinished outage stops counting for the IST day that starts at
/// `day_start_micros`: `15:45` on weekend `FullDay` dates (e.g. Union Budget
/// Saturday), otherwise the MCX session close for that date (`23:30` summer /
/// `23:55` winter), or now when that is earlier. Pure, O(1).
///
/// Honest limit: regular NSE+MCX close, also on a Muhurat date.
#[must_use]
pub fn open_outage_end_micros(day_start_micros: i64, now_ist_micros: i64) -> i64 {
    let ist_day = u32::try_from(day_start_micros.div_euclid(86_400 * MICROS_PER_SEC)).unwrap_or(0);
    let regular_close_secs = tickvault_common::constants::MARKET_CLOSE_IST_NANOS / 1_000_000_000;
    let is_weekend = i32::try_from(ist_day)
        .ok()
        .and_then(chrono::NaiveDate::from_epoch_days)
        .is_some_and(tickvault_common::market_hours::is_weekend_date);
    let close_secs = if !tickvault_common::market_hours::mcx_subscription_enabled() || is_weekend {
        regular_close_secs
    } else {
        i64::from(tickvault_common::session_window::mcx_close_secs_for_ist_day(ist_day))
            .max(regular_close_secs)
    };
    let close = day_start_micros.saturating_add(close_secs.saturating_mul(MICROS_PER_SEC));
    now_ist_micros.min(close)
}

/// Fold a `feed_scoreboard_boot::build_episode_day_sql` response into the
/// SAME per-connection rows, using the SINGLE shared tally rule
/// [`fold_episode_into_tally`].
///
/// Reusing that function rather than re-implementing the classification is
/// deliberate: its own doc calls out that the SQL read-back path and the
/// in-memory path must never diverge on what counts as a headline incident.
/// A third, per-connection copy of those rules would be a third way to
/// disagree with the daily scoreboard about the same day.
///
/// Unlike the per-feed scoreboard fold, this does NOT filter out
/// non-market-data ws_types: the order-update socket is one of the sixteen
/// connections the operator asked about, and excluding it would make the
/// table silently incomplete. It is separable at read time by `ws_type`.
///
/// Pure. Returns rows folded; `None` = unparsable body.
#[must_use]
pub fn fold_episode_rows_per_connection(
    out: &mut BTreeMap<ConnKey, WsConnectionDailyRow>,
    body: &str,
) -> Option<usize> {
    let rows = parse_dataset(body)?;
    let mut folded = 0_usize;
    for row in rows {
        // Shape from build_episode_day_sql:
        // feed, episode_kind, blame, market_hours, ws_type, connection_index, ts
        let cols = match row.as_array() {
            Some(c) if c.len() >= 6 => c,
            _ => continue,
        };
        let feed = cols[0].as_str().unwrap_or("").to_string();
        let kind = cols[1].as_str().unwrap_or("");
        let blame = cols[2].as_str().unwrap_or("");
        let market_hours = cols[3].as_bool().unwrap_or(false);
        let ws_type = cols[4].as_str().unwrap_or("").to_string();
        let Some(conn_idx) = cols[5].as_i64() else {
            continue;
        };

        let entry = out
            .entry((feed.clone(), ws_type.clone(), conn_idx))
            .or_insert_with(|| WsConnectionDailyRow {
                feed,
                ws_type,
                connection_index: conn_idx,
                ..WsConnectionDailyRow::default()
            });

        let mut tally = EpisodeTally {
            disconnects_market: entry.disconnects_market,
            disconnects_off_hours: entry.disconnects_off_hours,
            stalls: entry.stalls,
            restarts: entry.restarts,
            blame_broker: entry.blame_broker,
            blame_ours: entry.blame_ours,
            blame_indeterminate: entry.blame_indeterminate,
        };
        fold_episode_into_tally(&mut tally, kind, blame, market_hours);
        entry.disconnects_market = tally.disconnects_market;
        entry.disconnects_off_hours = tally.disconnects_off_hours;
        entry.stalls = tally.stalls;
        entry.restarts = tally.restarts;
        entry.blame_broker = tally.blame_broker;
        entry.blame_ours = tally.blame_ours;
        entry.blame_indeterminate = tally.blame_indeterminate;
        folded += 1;
    }
    Some(folded)
}

/// Stamp the day's deterministic timestamps onto every folded row and return
/// them ready for ILP write, ordered by connection identity.
///
/// The timestamp is DETERMINISTIC (IST midnight of the target day) so a
/// re-run of the daily job UPSERTs its rows in place rather than duplicating
/// them — the same idempotence contract `feed_episode_audit` relies on.
#[must_use]
pub fn finalize_rows(
    folded: BTreeMap<ConnKey, WsConnectionDailyRow>,
    day_ist_midnight_nanos: i64,
    episodes_complete: bool,
) -> Vec<WsConnectionDailyRow> {
    folded
        .into_values()
        .map(|mut r| {
            r.ts_ist_nanos = day_ist_midnight_nanos;
            r.trading_date_ist_nanos = day_ist_midnight_nanos;
            // Stamped on EVERY row, including those the episode fold never
            // touched — a connection with no episodes is exactly the case
            // the flag is for: its zeros mean something only if the table
            // they would have come from was actually read. Taken as an
            // ARGUMENT so no caller can materialise rows without answering.
            r.episodes_complete = episodes_complete;
            r
        })
        .collect()
}

/// One-line operator verdict for the day, built from the finalized rows.
/// Returns `(connections_seen, connections_with_incidents, total_incidents)`.
///
/// `connections_seen` counts only connections that actually produced an
/// event — a row with `saw_any_event = false` is deliberately NOT counted as
/// seen, so "16 connections seen, 0 incidents" can never be produced by
/// sixteen connections that all failed to start.
#[must_use]
pub fn day_verdict(rows: &[WsConnectionDailyRow]) -> (usize, usize, i64) {
    let seen = rows.iter().filter(|r| r.saw_any_event).count();
    let with_incidents = rows.iter().filter(|r| r.incident_total() > 0).count();
    let total = rows
        .iter()
        .fold(0_i64, |acc, r| acc.saturating_add(r.incident_total()));
    (seen, with_incidents, total)
}

// ---------------------------------------------------------------------------
// The daily job step (orchestration over the pure folds above)
// ---------------------------------------------------------------------------

use tickvault_common::config::QuestDbConfig;
use tickvault_storage::ws_connection_daily_persistence::{
    WsConnectionDailyWriter, ensure_ws_connection_daily_table,
};
use tracing::{error, info};

/// HTTP timeout for the two `/exec` reads. Matches the scoreboard's own.
const ROLLUP_HTTP_TIMEOUT_SECS: u64 = 20;

// ---------------------------------------------------------------------------
// Bounded retries for the daily rollups (plan PR AL-2, 2026-11-06)
// ---------------------------------------------------------------------------
//
// Measured 2026-11-05/06: SCOREBOARD-01 fired daily because the 15:45 IST
// rollups made ONE 10-20 s attempt against a stalled QuestDB and never
// retried, so the 5 Nov `ws_connection_daily` and `feed_scoreboard_daily`
// rows are missing. Each rollup now re-runs the WHOLE attempt (DDL, reads,
// build, write) every `ROLLUP_RETRY_INTERVAL_SECS` until it lands, stopping
// at whichever comes first: `ROLLUP_MAX_ATTEMPTS` (8) attempts, or the next
// attempt would start after `ROLLUP_RETRY_DEADLINE_SECS_OF_DAY_IST` (00:20
// D+1 IST, 15 minutes inside the 00:35 D+1 MCX stop). The attempt cap matters
// for a forced same-day run started early in the session, which the deadline
// alone would let loop all day. Only the LAST attempt logs a failure with the
// coded error; earlier ones log `info!` with no code and are counted. Cold
// path: at most 8 attempts a day.

/// Wait between two rollup attempts.
pub const ROLLUP_RETRY_INTERVAL_SECS: u64 = 300;

/// No rollup attempt starts after `00:20:00 D+1` IST (`87_600` session-extended
/// seconds since trading-day midnight, 15 minutes before the `00:35 D+1` stop).
pub const ROLLUP_RETRY_DEADLINE_SECS_OF_DAY_IST: u32 = 24 * 3_600 + 20 * 60;

/// No rollup attempt starts after `16:15:00` IST (`58_500` s, 15 minutes before
/// the `16:30` IST NSE-only scheduled daily stop under Quote 73).
pub const ROLLUP_RETRY_DEADLINE_NSE_SECS_OF_DAY_IST: u32 =
    tickvault_common::constants::SCHEDULED_DAILY_STOP_NSE_SECS_IST - 15 * 60;

/// Effective rollup retry deadline for the active MCX subscription mode. Pure, O(1).
#[inline]
const fn effective_rollup_retry_deadline_secs_for(mcx_enabled: bool) -> u32 {
    if mcx_enabled {
        ROLLUP_RETRY_DEADLINE_SECS_OF_DAY_IST
    } else {
        ROLLUP_RETRY_DEADLINE_NSE_SECS_OF_DAY_IST
    }
}

/// At most this many attempts per rollup per run (plan PR AL-2 review).
pub const ROLLUP_MAX_ATTEMPTS: u32 = 8;

/// [`rollup_attempt_is_final`] with explicit `mcx_enabled` flag for deterministic tests. Pure.
#[inline]
fn rollup_attempt_is_final_for(
    retry_until_deadline: bool,
    attempts_made: u32,
    now_secs_of_day_ist: u32,
    mcx_enabled: bool,
) -> bool {
    !retry_until_deadline
        || attempts_made.saturating_add(1) >= ROLLUP_MAX_ATTEMPTS
        || rollup_retry_delay_secs_for(now_secs_of_day_ist, mcx_enabled).is_none()
}

/// `true` when the attempt about to start is the last one: no retries
/// (`retry_until_deadline` false, a past-day backfill), the attempt cap is
/// reached (`attempts_made` already made, so this one is number
/// `attempts_made + 1`), or another attempt would start after the effective
/// daily auto-stop retry deadline (`00:20 D+1` IST when MCX is enabled, or
/// `16:15` IST under Quote 73 NSE-only stop). Pure.
#[must_use]
pub fn rollup_attempt_is_final(
    retry_until_deadline: bool,
    attempts_made: u32,
    now_secs_of_day_ist: u32,
) -> bool {
    rollup_attempt_is_final_for(
        retry_until_deadline,
        attempts_made,
        now_secs_of_day_ist,
        tickvault_common::market_hours::mcx_subscription_enabled(),
    )
}

/// Counter: one increment per rollup attempt result, label `outcome`
/// (`ok`, `retry`, `gave_up`). Local `/metrics` only.
pub const ROLLUP_ATTEMPTS_COUNTER: &str = "tv_scoreboard_rollup_attempts_total";

/// The result of one rollup write attempt, for the counter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RollupAttemptOutcome {
    /// The rows landed.
    Ok,
    /// The attempt failed and another one is scheduled.
    Retry,
    /// The attempt failed and no further attempt fits before the deadline.
    GaveUp,
}

impl RollupAttemptOutcome {
    /// The `outcome` label value.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Retry => "retry",
            Self::GaveUp => "gave_up",
        }
    }
}

/// Every outcome, in label order.
const ALL_ROLLUP_OUTCOMES: [RollupAttemptOutcome; 3] = [
    RollupAttemptOutcome::Ok,
    RollupAttemptOutcome::Retry,
    RollupAttemptOutcome::GaveUp,
];

/// Registers every `outcome` series at 0, so the first real attempt is a
/// change from a known zero. Called once at boot beside the scoreboard
/// tasks. O(3).
pub fn register_rollup_attempt_counters() {
    for outcome in ALL_ROLLUP_OUTCOMES {
        metrics::counter!(ROLLUP_ATTEMPTS_COUNTER, "outcome" => outcome.label()).increment(0);
    }
}

/// Counts one rollup attempt result. O(1), cold.
pub fn note_rollup_attempt(outcome: RollupAttemptOutcome) {
    metrics::counter!(ROLLUP_ATTEMPTS_COUNTER, "outcome" => outcome.label()).increment(1);
}

/// [`rollup_retry_delay_secs`] with explicit `mcx_enabled` flag. Pure, O(1).
#[inline]
fn rollup_retry_delay_secs_for(now_secs_of_day_ist: u32, mcx_enabled: bool) -> Option<u64> {
    let session_secs =
        tickvault_common::session_window::session_secs_since_midnight_0730(now_secs_of_day_ist);
    let next_start = u64::from(session_secs).saturating_add(ROLLUP_RETRY_INTERVAL_SECS);
    let deadline = effective_rollup_retry_deadline_secs_for(mcx_enabled);
    (next_start <= u64::from(deadline)).then_some(ROLLUP_RETRY_INTERVAL_SECS)
}

/// The wait before the next rollup attempt, or `None` when the next attempt
/// would start after the effective daily deadline (`00:20 D+1` IST when MCX is
/// enabled, or `16:15` IST under Quote 73 NSE-only stop). Post-midnight wall
/// seconds `< 07:30 IST` normalize into the trading day's `86_400 + s` session
/// tail. Pure, O(1).
#[must_use]
pub fn rollup_retry_delay_secs(now_secs_of_day_ist: u32) -> Option<u64> {
    rollup_retry_delay_secs_for(
        now_secs_of_day_ist,
        tickvault_common::market_hours::mcx_subscription_enabled(),
    )
}

/// The current IST second of the day, from the wall clock.
#[must_use]
pub fn now_secs_of_day_ist() -> u32 {
    let ist = chrono::Utc::now()
        .timestamp()
        .saturating_add(i64::from(
            tickvault_common::constants::IST_UTC_OFFSET_SECONDS,
        ))
        .rem_euclid(86_400);
    u32::try_from(ist).unwrap_or(0)
}

/// Whether QuestDB has applied everything written to `feed_episode_audit`:
/// 1 when it has, 0 while it lags or the table is suspended.
const EPISODE_TABLE_APPLIED_SQL: &str = "select count() from wal_tables() \
    where name = 'feed_episode_audit' and suspended = false and writerTxn = sequencerTxn";

/// The same question for the table the day's drops come from.
const WS_EVENT_TABLE_APPLIED_SQL: &str = "select count() from wal_tables() \
    where name = 'ws_event_audit' and suspended = false and writerTxn = sequencerTxn";

/// Whether every acknowledged `ws_event_audit` row can be read, waiting as
/// [`wait_for_episode_rows_applied`] does. A table that is behind still
/// answers, with drops missing. `fetch` runs one query.
pub(crate) async fn ws_event_rows_applied<F, Fut>(fetch: F) -> bool
where
    F: Fn(&'static str) -> Fut,
    Fut: std::future::Future<Output = Option<String>>,
{
    wait_for_episode_rows_applied(|| fetch(WS_EVENT_TABLE_APPLIED_SQL)).await
}

/// Whether `ws_event_audit` rows the database did not take still wait on this
/// disk, where the table's own position says nothing about them. Ask this
/// BEFORE [`ws_event_rows_applied`]: a file goes only after its rows were
/// taken, so the applied check that follows covers them. O(files), cold.
pub(crate) fn ws_event_rows_on_disk() -> bool {
    let dir = tickvault_storage::audit_spill::AuditSpillTable::WsEventAudit.default_dir();
    tickvault_storage::off_worker::off_worker(|| rows_wait_in(&dir))
}

fn rows_wait_in(dir: &std::path::Path) -> bool {
    !tickvault_storage::tick_spill_replay::list_spill_files(dir).is_empty()
}

/// Most looks at [`EPISODE_TABLE_APPLIED_SQL`] in one attempt.
const EPISODE_APPLIED_MAX_READS: u32 = 5;

/// Wait between two of those looks.
const EPISODE_APPLIED_POLL_SECS: u64 = 2;

/// Waits (at most 8 s) until the episode rows this same run wrote seconds ago
/// can be read back. An acknowledged row is in QuestDB's log, not yet in a
/// SELECT, so an unwaited read answers validly without it and a day with a
/// crash reads clean. `false` when the table is still behind after the last
/// look, or when a look could not be read (that ends the wait at once).
async fn wait_for_episode_rows_applied<F, Fut>(mut fetch: F) -> bool
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<String>>,
{
    for read in 1..=EPISODE_APPLIED_MAX_READS {
        let applied = fetch()
            .await
            .and_then(|body| crate::feed_scoreboard_boot::parse_questdb_count(&body));
        match applied {
            Some(1) => return true,
            Some(_) if read < EPISODE_APPLIED_MAX_READS => {
                tokio::time::sleep(std::time::Duration::from_secs(EPISODE_APPLIED_POLL_SECS)).await;
            }
            _ => return false,
        }
    }
    false
}

/// One rollup attempt's result.
enum RollupOnce {
    /// Finished: the rows built (if any) and whether they landed.
    Done {
        rows: Option<Vec<WsConnectionDailyRow>>,
        landed: bool,
    },
    /// Failed on a QuestDB read or write and another attempt is allowed.
    Retryable,
}

/// Build the day's per-connection rollup and persist it. Best-effort by
/// design: this table SUMMARISES `ws_event_audit` + `feed_episode_audit`,
/// both of which are already durable, so a failure here loses a convenience
/// view and never loses evidence. Every failure is loud and coded.
///
/// Returns the rows written, or `None` when nothing could be built.
///
/// FAIL-LOUD, NEVER FAIL-QUIET: an unreadable `ws_event_audit` aborts the
/// rollup with a coded error rather than writing a table full of zeros. A
/// zero-filled row is indistinguishable from a genuinely quiet day, and this
/// table exists precisely so that distinction is never lost again.
// TEST-EXEMPT: orchestration over the unit-tested pure folds above (build_ws_connection_day_sql / fold_ws_event_rows / fold_episode_rows_per_connection / finalize_rows / day_verdict); a direct test needs live QuestDB.
pub async fn run_ws_connection_rollup(
    questdb: &QuestDbConfig,
    target_ist_day: u64,
    day_ist_midnight_nanos: i64,
    episode_day_sql: &str,
    retry_until_deadline: bool,
) -> Option<Vec<WsConnectionDailyRow>> {
    // Plan PR AL-2: retry the whole attempt every 5 minutes until the rows
    // land, at most `ROLLUP_MAX_ATTEMPTS` times and never past 16:20 IST. A
    // past-day backfill (`retry_until_deadline` false) makes one attempt.
    let mut attempts_made = 0_u32;
    let mut ddl_ok = false;
    loop {
        let final_attempt =
            rollup_attempt_is_final(retry_until_deadline, attempts_made, now_secs_of_day_ist());
        attempts_made = attempts_made.saturating_add(1);
        match run_ws_connection_rollup_once(
            questdb,
            target_ist_day,
            day_ist_midnight_nanos,
            episode_day_sql,
            final_attempt,
            // A past-day backfill makes one attempt per DDL statement.
            if retry_until_deadline {
                tickvault_storage::feed_scoreboard_persistence::SCOREBOARD_DDL_MAX_ATTEMPTS
            } else {
                1
            },
            &mut ddl_ok,
        )
        .await
        {
            RollupOnce::Done { rows, landed } => {
                note_rollup_attempt(if landed {
                    RollupAttemptOutcome::Ok
                } else {
                    RollupAttemptOutcome::GaveUp
                });
                return rows;
            }
            RollupOnce::Retryable => {
                note_rollup_attempt(RollupAttemptOutcome::Retry);
                info!(
                    retry_in_secs = ROLLUP_RETRY_INTERVAL_SECS,
                    "ws_connection_daily: rollup attempt did not land (QuestDB \
                     unreachable or slow) — retrying; the coded error is \
                     logged only if the last attempt before 00:20 IST fails"
                );
                tokio::time::sleep(std::time::Duration::from_secs(ROLLUP_RETRY_INTERVAL_SECS))
                    .await;
            }
        }
    }
}

/// One rollup attempt. `final_attempt` decides whether a QuestDB failure is
/// reported (coded `error!`) or handed back as [`RollupOnce::Retryable`].
async fn run_ws_connection_rollup_once(
    questdb: &QuestDbConfig,
    target_ist_day: u64,
    day_ist_midnight_nanos: i64,
    episode_day_sql: &str,
    final_attempt: bool,
    ddl_attempts: u32,
    ddl_ok: &mut bool,
) -> RollupOnce {
    // The table DDL runs until one attempt ensures it. A failure before the
    // final attempt logs `info!` (no code) and retries the whole attempt, so
    // rows are never written into a table auto-created without its DEDUP key
    // while QuestDB is merely slow (review 2026-11-06).
    if !*ddl_ok {
        let failed = ensure_ws_connection_daily_table(questdb, ddl_attempts, final_attempt).await;
        if failed == 0 {
            *ddl_ok = true;
        } else if !final_attempt {
            return RollupOnce::Retryable;
        }
    }

    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(ROLLUP_HTTP_TIMEOUT_SECS))
        .build()
    {
        Ok(c) => c,
        Err(err) => {
            error!(
                code = "SCOREBOARD-01",
                stage = "ws_connection_rollup_client",
                ?err,
                "SCOREBOARD-01: ws_connection_daily rollup skipped — HTTP client \
                 build failed. The per-connection evidence is UNAFFECTED (it \
                 lives in ws_event_audit and feed_episode_audit); only the daily \
                 per-connection summary row is missing for this day."
            );
            return RollupOnce::Done {
                rows: None,
                landed: false,
            };
        }
    };
    let url = format!("http://{}:{}/exec", questdb.host, questdb.http_port);
    // A QuestDB read failure is reported only on the final attempt; an earlier
    // one logs `info!` and the caller retries (plan PR AL-2).
    let fetch = |sql: String| {
        let client = client.clone();
        let url = url.clone();
        async move {
            match client
                .get(&url)
                .query(&[("query", sql.as_str())])
                .send()
                .await
            {
                Ok(resp) if resp.status().is_success() => resp.text().await.ok(),
                Ok(resp) if final_attempt => {
                    error!(
                        code = "SCOREBOARD-01",
                        stage = "ws_connection_rollup_query",
                        status = %resp.status(),
                        "SCOREBOARD-01: ws_connection_daily rollup query returned non-2xx"
                    );
                    None
                }
                Err(err) if final_attempt => {
                    error!(
                        code = "SCOREBOARD-01",
                        stage = "ws_connection_rollup_query",
                        ?err,
                        "SCOREBOARD-01: ws_connection_daily rollup query failed"
                    );
                    None
                }
                Ok(resp) => {
                    info!(
                        status = %resp.status(),
                        "ws_connection_daily: rollup query returned non-2xx (will retry)"
                    );
                    None
                }
                Err(err) => {
                    info!(
                        ?err,
                        "ws_connection_daily: rollup query did not answer (will retry)"
                    );
                    None
                }
            }
        }
    };

    let mut folded: BTreeMap<ConnKey, WsConnectionDailyRow> = BTreeMap::new();

    let events_applied =
        !ws_event_rows_on_disk() && ws_event_rows_applied(|sql| fetch(sql.to_string())).await;
    if !events_applied {
        if !final_attempt {
            return RollupOnce::Retryable;
        }
        error!(
            code = "SCOREBOARD-01",
            stage = "ws_connection_rollup_events_not_applied",
            "SCOREBOARD-01: ws_event_audit is behind, suspended, has rows waiting \
             on disk or its position could not be read, so today's drops may be missing: \
             ws_connection_daily rows are marked episodes_complete = false"
        );
    }
    // The connection SET comes from the event table. Without it there is no
    // honest denominator, so an unreadable body ABORTS rather than producing
    // a table of zeros that would read as a clean day.
    let Some(ws_body) = fetch(build_ws_connection_day_sql(target_ist_day)).await else {
        return if final_attempt {
            RollupOnce::Done {
                rows: None,
                landed: false,
            }
        } else {
            RollupOnce::Retryable
        };
    };
    let ws_folded = match fold_ws_event_rows(&mut folded, &ws_body) {
        Some(n) => n,
        None => {
            error!(
                code = "SCOREBOARD-01",
                stage = "ws_connection_rollup_parse",
                "SCOREBOARD-01: ws_event_audit body unparsable — ws_connection_daily \
                 NOT written for this day. Writing it would have produced zeros, \
                 which is indistinguishable from a day with no disconnects."
            );
            return RollupOnce::Done {
                rows: None,
                landed: false,
            };
        }
    };

    let now_ist_micros = chrono::Utc::now()
        .timestamp_micros()
        .saturating_add(tickvault_common::constants::IST_UTC_OFFSET_NANOS / 1_000);
    let still_down = add_open_outages(
        &mut folded,
        &ws_body,
        open_outage_end_micros(day_ist_midnight_nanos / 1_000, now_ist_micros),
    );
    if still_down > 0 {
        info!(
            still_down,
            "ws_connection_daily: connections that dropped and never came back today"
        );
    }

    // Episodes are additive detail. A failure here degrades the row (counts
    // present, blame absent) rather than losing it — so it is reported, not
    // fatal. Before the final attempt an unread episode table is retried
    // instead (plan PR AL-2), so the row is written whole when QuestDB
    // recovers in time.
    let episodes_applied =
        wait_for_episode_rows_applied(|| fetch(EPISODE_TABLE_APPLIED_SQL.to_string())).await;
    if !episodes_applied {
        if !final_attempt {
            return RollupOnce::Retryable;
        }
        error!(
            code = "SCOREBOARD-01",
            stage = "ws_connection_rollup_episodes_not_applied",
            "SCOREBOARD-01: feed_episode_audit is behind, suspended or its \
             position could not be read, so today's incidents may be missing: \
             ws_connection_daily rows are marked episodes_complete = false"
        );
    }
    let mut episodes_folded = 0_usize;
    let mut episodes_complete = false;
    let episode_body = fetch(episode_day_sql.to_string()).await;
    if episode_body.is_none() && !final_attempt {
        return RollupOnce::Retryable;
    }
    if let Some(ep_body) = episode_body {
        match fold_episode_rows_per_connection(&mut folded, &ep_body) {
            Some(n) => {
                episodes_folded = n;
                // A valid answer without the newest rows is not a full read.
                episodes_complete = episodes_applied && events_applied;
            }
            None => error!(
                code = "SCOREBOARD-01",
                stage = "ws_connection_rollup_episode_parse",
                "SCOREBOARD-01: feed_episode_audit body unparsable — \
                 ws_connection_daily rows are written WITHOUT classified \
                 incident counts or blame for this day (raw event counts are \
                 still present and correct)"
            ),
        }
    }

    let rows = finalize_rows(folded, day_ist_midnight_nanos, episodes_complete);
    if rows.is_empty() {
        info!(
            ws_events_folded = ws_folded,
            "ws_connection_daily: no WebSocket lifecycle events for this day — \
             no per-connection rows written. On a trading day this is itself a \
             finding: it means no connection produced any event at all."
        );
        return RollupOnce::Done {
            rows: Some(rows),
            landed: true,
        };
    }

    let mut writer = WsConnectionDailyWriter::new(questdb);
    let mut appended = 0_usize;
    for r in &rows {
        if let Err(err) = writer.append_row(r) {
            error!(
                code = "SCOREBOARD-01",
                stage = "ws_connection_rollup_append",
                feed = r.feed.as_str(),
                ws_type = r.ws_type.as_str(),
                connection_index = r.connection_index,
                ?err,
                "SCOREBOARD-01: ws_connection_daily append failed for one connection"
            );
            continue;
        }
        appended += 1;
    }
    // Every append failed (a row-encoding fault, not QuestDB): nothing can
    // land, so this is never counted `ok` (review 2026-11-06), and retrying
    // would only rebuild the same rows.
    if appended == 0 {
        return RollupOnce::Done {
            rows: Some(rows),
            landed: false,
        };
    }
    if let Err(err) = tickvault_storage::off_worker::off_worker(|| writer.flush()) {
        if !final_attempt {
            info!(
                rows = appended,
                ?err,
                "ws_connection_daily: flush did not land (will retry)"
            );
            return RollupOnce::Retryable;
        }
        error!(
            code = "SCOREBOARD-01",
            stage = "ws_connection_rollup_flush",
            rows = appended,
            ?err,
            "SCOREBOARD-01: ws_connection_daily flush failed — the per-connection \
             summary is missing for this day (the underlying ws_event_audit and \
             feed_episode_audit rows are unaffected)"
        );
        return RollupOnce::Done {
            rows: Some(rows),
            landed: false,
        };
    }

    let (seen, with_incidents, total_incidents) = day_verdict(&rows);
    let never_appeared = rows.len().saturating_sub(seen);
    info!(
        rows = appended,
        connections_seen = seen,
        connections_never_appeared = never_appeared,
        connections_with_incidents = with_incidents,
        total_incidents,
        ws_events_folded = ws_folded,
        episodes_folded,
        episodes_complete,
        "ws_connection_daily: per-connection day written — \
         'did connection N drop today?' is now a single keyed row read"
    );
    // A connection that produced NO event all day is a finding, not a clean
    // day, and it is the one shape a zero-incident summary would hide.
    if never_appeared > 0 {
        error!(
            code = "SCOREBOARD-01",
            stage = "ws_connection_rollup_never_appeared",
            connections_never_appeared = never_appeared,
            "SCOREBOARD-01: {never_appeared} connection(s) recorded classified \
             incidents but produced NO lifecycle event all day — the event and \
             episode tables disagree about whether those sockets existed"
        );
    }
    RollupOnce::Done {
        rows: Some(rows),
        landed: true,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// The rollup read back rows written seconds earlier and called a valid
    /// but older answer complete (2026-12-24).
    #[tokio::test(start_paused = true)]
    async fn test_regression_wait_for_episode_rows_applied_never_trusts_a_lagging_table() {
        use std::cell::Cell;
        let run = |answers: &'static [Option<i64>]| async move {
            let reads = Cell::new(0_usize);
            let applied = wait_for_episode_rows_applied(|| {
                let at = reads.replace(reads.get() + 1);
                let answer = answers.get(at).copied().flatten();
                async move { answer.map(|n| format!("{{\"dataset\":[[{n}]]}}")) }
            })
            .await;
            (applied, reads.get())
        };
        assert_eq!(run(&[Some(1)]).await, (true, 1));
        assert_eq!(run(&[Some(0), Some(0), Some(1)]).await, (true, 3));
        assert_eq!(run(&[Some(0); 9]).await, (false, 5));
        assert_eq!(
            run(&[None, Some(1)]).await,
            (false, 1),
            "unread is not applied"
        );
    }

    // ---- plan PR AL-2: bounded rollup retries ----

    /// Missing and empty folders hold nothing; a waiting file does.
    #[test]
    fn test_ws_event_rows_on_disk_counts_only_a_waiting_file() {
        let dir = std::env::temp_dir().join(format!("tv-ws-drop-disk-{}", std::process::id()));
        let _old = std::fs::remove_dir_all(&dir);
        assert!(!rows_wait_in(&dir), "no folder yet");
        std::fs::create_dir_all(&dir).expect("temp dir");
        assert!(!rows_wait_in(&dir), "nothing waits");
        std::fs::write(dir.join("ws_event_audit-1.ilp"), b"x 1\n").expect("file");
        assert!(rows_wait_in(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_rollup_retry_delay_secs_retries_until_the_0020_deadline() {
        // 23:45 IST: the first post-MCX attempt, more fit before 00:20 D+1.
        assert_eq!(
            rollup_retry_delay_secs(23 * 3_600 + 45 * 60),
            Some(ROLLUP_RETRY_INTERVAL_SECS)
        );
        // 00:15:00 D+1 (wall secs 900): next attempt starts at 00:20, still allowed.
        assert_eq!(
            rollup_retry_delay_secs(15 * 60),
            Some(ROLLUP_RETRY_INTERVAL_SECS)
        );
        // 00:15:01 D+1: next would start after 00:20, so this one is the last.
        assert_eq!(rollup_retry_delay_secs(15 * 60 + 1), None);
        // 01:00 D+1: past the 00:20 deadline, makes one attempt.
        assert_eq!(rollup_retry_delay_secs(3_600), None);
        // Saturating at the end of u32 never panics.
        assert_eq!(rollup_retry_delay_secs(u32::MAX), None);
    }

    #[test]
    fn test_rollup_retry_schedule_from_2345_makes_eight_attempts() {
        let mut now = 23 * 3_600 + 45 * 60;
        let mut attempts = 1;
        while let Some(delay) = rollup_retry_delay_secs(now) {
            now += u32::try_from(delay).unwrap_or(u32::MAX);
            attempts += 1;
        }
        // 23:45, 23:50, 23:55, 00:00, 00:05, 00:10, 00:15, 00:20 D+1.
        assert_eq!(attempts, 8);
        assert_eq!(now, ROLLUP_RETRY_DEADLINE_SECS_OF_DAY_IST);
    }

    #[test]
    fn test_rollup_attempt_is_final_caps_at_eight_attempts_and_the_deadline() {
        let ten_am = 10 * 3_600;
        // A past-day backfill: the first attempt is the only one.
        assert!(rollup_attempt_is_final(false, 0, ten_am));
        // A forced same-day run at 10:00: the deadline is far away, so only
        // the cap stops it.
        for made in 0..ROLLUP_MAX_ATTEMPTS - 1 {
            assert!(!rollup_attempt_is_final(true, made, ten_am), "{made}");
        }
        assert!(rollup_attempt_is_final(
            true,
            ROLLUP_MAX_ATTEMPTS - 1,
            ten_am
        ));
        // Simulating the loop from 10:00 makes exactly 8 attempts.
        let mut made = 0_u32;
        loop {
            let last = rollup_attempt_is_final(true, made, ten_am);
            made += 1;
            if last {
                break;
            }
        }
        assert_eq!(made, ROLLUP_MAX_ATTEMPTS);
        // Near the 00:20 D+1 deadline (00:16 IST) the clock decides first.
        assert!(rollup_attempt_is_final(true, 0, 16 * 60));
    }

    #[test]
    fn test_wave58_rollup_retry_deadline_scales_with_mcx_flag() {
        assert_eq!(
            ROLLUP_RETRY_DEADLINE_NSE_SECS_OF_DAY_IST,
            16 * 3_600 + 15 * 60
        );
        // MCX paused (Quote 73, 16:30 IST EC2 stop -> 16:15 IST deadline):
        assert_eq!(
            rollup_retry_delay_secs_for(16 * 3_600 + 10 * 60, false),
            Some(ROLLUP_RETRY_INTERVAL_SECS)
        );
        assert_eq!(
            rollup_retry_delay_secs_for(16 * 3_600 + 10 * 60 + 1, false),
            None
        );
        assert!(!rollup_attempt_is_final_for(
            true,
            0,
            16 * 3_600 + 10 * 60,
            false
        ));
        assert!(rollup_attempt_is_final_for(
            true,
            0,
            16 * 3_600 + 11 * 60,
            false
        ));
        // From 15:50 IST under Quote 73: 15:50, 15:55, 16:00, 16:05, 16:10, 16:15 -> 6 attempts,
        // finalizing 15 minutes before the 16:30 IST EC2 stop.
        let mut now = 15 * 3_600 + 50 * 60;
        let mut attempts = 1;
        while let Some(delay) = rollup_retry_delay_secs_for(now, false) {
            now += u32::try_from(delay).unwrap_or(u32::MAX);
            attempts += 1;
        }
        assert_eq!(attempts, 6);
        assert_eq!(now, ROLLUP_RETRY_DEADLINE_NSE_SECS_OF_DAY_IST);

        // MCX enabled (00:35 D+1 stop -> 00:20 D+1 deadline):
        assert_eq!(
            rollup_retry_delay_secs_for(16 * 3_600 + 15 * 60, true),
            Some(ROLLUP_RETRY_INTERVAL_SECS)
        );
        assert_eq!(
            rollup_retry_delay_secs_for(15 * 60, true),
            Some(ROLLUP_RETRY_INTERVAL_SECS)
        );
        assert_eq!(rollup_retry_delay_secs_for(15 * 60 + 1, true), None);
        assert!(!rollup_attempt_is_final_for(
            true,
            0,
            16 * 3_600 + 15 * 60,
            true
        ));
        assert!(rollup_attempt_is_final_for(true, 0, 16 * 60, true));
    }

    #[test]
    fn test_rollup_attempt_outcome_labels_are_stable_and_distinct() {
        assert_eq!(RollupAttemptOutcome::Ok.label(), "ok");
        assert_eq!(RollupAttemptOutcome::Retry.label(), "retry");
        assert_eq!(RollupAttemptOutcome::GaveUp.label(), "gave_up");
        assert_eq!(
            ROLLUP_ATTEMPTS_COUNTER,
            "tv_scoreboard_rollup_attempts_total"
        );
    }

    #[test]
    fn test_register_and_note_rollup_attempts_do_not_panic_without_a_recorder() {
        register_rollup_attempt_counters();
        note_rollup_attempt(RollupAttemptOutcome::Retry);
        note_rollup_attempt(RollupAttemptOutcome::GaveUp);
        note_rollup_attempt(RollupAttemptOutcome::Ok);
    }

    #[test]
    fn test_register_rollup_attempt_counters_seeds_every_outcome_at_zero() {
        // Under a local Prometheus recorder: all three `outcome` series exist
        // at 0 right after registration (so the first real attempt is a change
        // from a known zero), and a noted attempt moves only its own series.
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, register_rollup_attempt_counters);
        let seeded = handle.render();
        for outcome in ALL_ROLLUP_OUTCOMES {
            let line = format!(
                "{ROLLUP_ATTEMPTS_COUNTER}{{outcome=\"{}\"}} 0",
                outcome.label()
            );
            assert!(seeded.contains(&line), "missing `{line}` in:\n{seeded}");
        }
        metrics::with_local_recorder(&recorder, || {
            note_rollup_attempt(RollupAttemptOutcome::Retry);
        });
        let after = handle.render();
        assert!(after.contains(&format!("{ROLLUP_ATTEMPTS_COUNTER}{{outcome=\"retry\"}} 1")));
        assert!(after.contains(&format!("{ROLLUP_ATTEMPTS_COUNTER}{{outcome=\"ok\"}} 0")));
    }

    #[test]
    fn test_now_secs_of_day_ist_is_inside_one_day() {
        assert!(now_secs_of_day_ist() < 86_400);
    }

    fn ws_body(rows: &str) -> String {
        format!("{{\"dataset\":[{rows}]}}")
    }

    #[test]
    fn test_sql_bounds_the_day_and_selects_the_folded_columns() {
        let sql = build_ws_connection_day_sql(20_000);
        for col in [
            "feed",
            "ws_type",
            "connection_index",
            "pool_size",
            "event_kind",
            "down_secs",
            "attempts",
        ] {
            assert!(sql.contains(col), "SQL is missing `{col}`");
        }
        assert!(sql.contains("from ws_event_audit"));
        assert!(
            sql.contains("event_kind not in ('contract_subscribed'"),
            "thousands of per-contract rows must stay out of the day read: {sql}"
        );
        let (start, end) = day_bounds_micros(20_000);
        assert!(sql.contains(&format!("ts >= {start}")));
        assert!(sql.contains(&format!("ts < {end}")));
    }

    #[test]
    fn test_sql_uses_micros_not_nanos() {
        // The 2026-04-28 regression: a nanosecond literal in an embedded
        // QuestDB timestamp comparison puts the window in the year 58502 and
        // silently matches ZERO rows — which renders as "no disconnects".
        let sql = build_ws_connection_day_sql(20_000);
        let (start_micros, _) = day_bounds_micros(20_000);
        let nanos = start_micros.saturating_mul(1_000);
        assert!(sql.contains(&start_micros.to_string()));
        assert!(
            !sql.contains(&nanos.to_string()),
            "a nanos literal would match no rows and read as a clean day"
        );
    }

    /// A line that parks at 10:00 and stays parked is down until the MCX close,
    /// not for 0 seconds.
    #[test]
    fn test_add_open_outages_counts_a_line_that_never_came_back() {
        const S: i64 = MICROS_PER_SEC;
        let ten = 36_000 * S;
        let body = ws_body(&format!(
            r#"["dhan","main_feed",0,5,"connected",0,0,{up},"ack"],
               ["dhan","main_feed",0,5,"disconnected",0,0,{first},"eof"],
               ["dhan","main_feed",0,5,"reconnected",30,1,{back},"ack"],
               ["dhan","main_feed",0,5,"disconnected",0,0,{ten},"pool_overflow"],
               ["dhan","main_feed",0,5,"outage_continued",0,0,{again},"pool_overflow"],
               ["dhan","main_feed",1,5,"disconnected",0,0,{first},"eof"],
               ["dhan","main_feed",1,5,"connected",0,0,{back},"ack"],
               ["dhan","main_feed",2,5,"disconnected",0,0,{ten},"shutdown"],
               ["dhan","main_feed",3,5,"disconnected",0,0,{after_close},"eof"]"#,
            up = 33_000 * S,
            first = 34_000 * S,
            back = 34_030 * S,
            again = ten + 60 * S,
            after_close = 86_200 * S,
        ));
        let mut out = BTreeMap::new();
        assert_eq!(fold_ws_event_rows(&mut out, &body), Some(9));
        // day_start_micros = 0 is 1970-01-01 (winter): MCX close is 23:55 (86_100 s).
        let end = open_outage_end_micros(0, 86_300 * S);
        assert_eq!(
            end,
            86_100 * S,
            "the 23:55 winter MCX close, not the later check"
        );
        assert_eq!(add_open_outages(&mut out, &body, end), 1);
        let row = |i: i64| out[&("dhan".to_string(), "main_feed".to_string(), i)].clone();
        assert!(row(0).still_down);
        assert_eq!(row(0).total_down_secs, 30 + (86_100 - 36_000));
        assert_eq!(row(0).max_down_secs, 86_100 - 36_000);
        // Line 1 came back with no time on its row: 30 s from its drop.
        for (line, down) in [(1, 30), (2, 0), (3, 0)] {
            assert!(!row(line).still_down, "line {line}");
            assert_eq!(row(line).total_down_secs, down, "line {line}");
        }
        // A check at noon counts up to noon.
        assert_eq!(open_outage_end_micros(0, 43_200 * S), 43_200 * S);
        // Rows without a time (an older query shape) change nothing.
        let old = ws_body(r#"["dhan","main_feed",0,5,"disconnected",0,0]"#);
        assert_eq!(add_open_outages(&mut out, &old, end), 0);
        assert_eq!(add_open_outages(&mut out, "not json", end), 0);
    }

    /// The app died at 10:20 with the line already down since 10:00, and the
    /// next one connected at 10:21 knowing nothing of it: 21 minutes, not 0
    /// (2026-12-24). A come-back row that has its time is not added twice.
    #[test]
    fn test_regression_add_open_outages_times_a_drop_the_next_app_forgot() {
        const S: i64 = MICROS_PER_SEC;
        let (ten, close) = (36_000 * S, 56_700 * S);
        let day = |down: i64, back: i64| {
            let body = ws_body(&format!(
                r#"["dhan","main_feed",0,5,"disconnected",0,0,{ten},"eof"],
                   ["dhan","main_feed",0,5,"dial_started",0,0,{back},"begin_dial"],
                   ["dhan","main_feed",0,5,"connected",{down},0,{back},"ack"]"#,
            ));
            let mut out = BTreeMap::new();
            assert_eq!(fold_ws_event_rows(&mut out, &body), Some(3));
            assert_eq!(add_open_outages(&mut out, &body, close), 0);
            let row = out[&("dhan".to_string(), "main_feed".to_string(), 0)].clone();
            assert!(!row.still_down);
            assert_eq!(row.disconnect_events, 1);
            (row.total_down_secs, row.max_down_secs)
        };
        assert_eq!(day(0, ten + 1_260 * S), (1_260, 1_260));
        assert_eq!(day(1_260, ten + 1_260 * S), (1_260, 1_260));
        // Back only after the close: the outage stops counting at the close.
        assert_eq!(day(0, close + 3_600 * S), (20_700, 20_700));
        assert_eq!(day(0, ten), (0, 0), "back within the same second");
    }

    #[tokio::test]
    async fn test_ws_event_rows_applied_asks_for_its_own_table() {
        for (answer, applied) in [(Some(1), true), (None, false)] {
            let got = ws_event_rows_applied(|sql| {
                assert!(sql.contains("name = 'ws_event_audit'"), "{sql}");
                async move { answer.map(|n: i64| format!("{{\"dataset\":[[{n}]]}}")) }
            })
            .await;
            assert_eq!(got, applied);
        }
    }

    #[test]
    fn test_a_healthy_connection_still_gets_a_row() {
        // The whole point: a connection with one connect and nothing else
        // must produce a row saying so, not silence.
        let body = ws_body(r#"["dhan","main_feed",0,5,"connected",0,0]"#);
        let mut out = BTreeMap::new();
        assert_eq!(fold_ws_event_rows(&mut out, &body), Some(1));
        let rows = finalize_rows(out, 1_769_990_400_000_000_000, true);
        assert_eq!(rows.len(), 1);
        assert!(rows[0].saw_any_event);
        assert!(rows[0].clean_day());
        assert_eq!(rows[0].connects, 1);
        assert_eq!(rows[0].pool_size, 5);
    }

    /// The 2026-08-29 false-OK: an unmeasured episode half must not render as
    /// a clean day.
    ///
    /// A process death is synthesized straight into `feed_episode_audit` and
    /// leaves NO `ws_event_audit` trace, so `restarts` is the only field that
    /// carries it. On a day the process died and the episode read failed, every
    /// other field in the row is legitimately zero — there is nothing else left
    /// to contradict a clean verdict.
    ///
    /// Delete the `episodes_complete` term from `clean_day` and this fails.
    #[test]
    fn an_unmeasured_episode_half_is_never_a_clean_day() {
        let mut out = BTreeMap::new();
        let body = ws_body(r#"["dhan","main_feed",0,5,"connected",0,0]"#);
        assert_eq!(fold_ws_event_rows(&mut out, &body), Some(1));

        let measured = finalize_rows(out.clone(), 0, true);
        assert!(
            measured[0].clean_day(),
            "control: a connected socket with a READ episode half is clean"
        );

        let unmeasured = finalize_rows(out, 0, false);
        assert!(
            !unmeasured[0].clean_day(),
            "the identical row with the episode half UNREAD must read degraded \
             — its zeros were never measured, and a process death would live \
             in exactly the fields that query fills"
        );
        assert_eq!(
            unmeasured[0].restarts, 0,
            "and the zero is still there — what changed is that it no longer \
             counts as evidence of a quiet day"
        );
    }

    #[test]
    fn test_each_connection_is_kept_separate() {
        // If the key collapsed to `feed`, fifteen of sixteen sockets would be
        // silently merged — the exact failure the per-feed scoreboard has.
        let body = ws_body(
            r#"["dhan","main_feed",0,5,"connected",0,0],
               ["dhan","main_feed",1,5,"connected",0,0],
               ["dhan","main_feed",1,5,"disconnected",0,0],
               ["dhan","depth_20",0,5,"connected",0,0],
               ["dhan","order_update",0,1,"connected",0,0]"#,
        );
        let mut out = BTreeMap::new();
        assert_eq!(fold_ws_event_rows(&mut out, &body), Some(5));
        assert_eq!(out.len(), 4, "four distinct connections");
        let rows = finalize_rows(out, 0, true);
        let conn1 = rows
            .iter()
            .find(|r| r.ws_type == "main_feed" && r.connection_index == 1)
            .expect("main_feed conn 1");
        assert_eq!(conn1.disconnect_events, 1);
        let conn0 = rows
            .iter()
            .find(|r| r.ws_type == "main_feed" && r.connection_index == 0)
            .expect("main_feed conn 0");
        assert_eq!(
            conn0.disconnect_events, 0,
            "conn 0 must not inherit conn 1's disconnect"
        );
        assert!(conn0.clean_day());
        assert!(!conn1.clean_day());
    }

    #[test]
    fn test_reconnect_carries_downtime_and_attempts() {
        let body = ws_body(
            r#"["dhan","main_feed",2,5,"reconnected",12,3],
               ["dhan","main_feed",2,5,"reconnected",40,1]"#,
        );
        let mut out = BTreeMap::new();
        fold_ws_event_rows(&mut out, &body).expect("parse");
        let rows = finalize_rows(out, 0, true);
        assert_eq!(rows[0].reconnects, 2);
        assert_eq!(rows[0].total_down_secs, 52);
        assert_eq!(
            rows[0].max_down_secs, 40,
            "worst single outage, not the last"
        );
        assert_eq!(rows[0].total_attempts, 4);
        assert_eq!(rows[0].max_attempts, 3, "worst single ladder, not the last");
    }

    #[test]
    fn legacy_dhan_recoveries_keep_their_connection_and_gap_measurements() {
        let body = ws_body(
            r#"["dhan","main_feed",3,5,"connected",0,0],
               ["dhan","main_feed",3,5,"disconnected",0,0],
               ["dhan","main_feed",3,5,"connected",1,0],
               ["dhan","main_feed",3,5,"connected",0,2],
               ["dhan","main_feed",3,5,"reconnected",0,0],
               ["dhan","main_feed",4,5,"connected",0,0],
               ["dhan","depth_20",3,5,"connected",2,0],
               ["dhan","depth_200",3,5,"connected",0,1],
               ["dhan","order_update",3,1,"connected",0,1],
               ["truedata","truedata_feed",3,5,"connected",1,0]"#,
        );
        let mut out = BTreeMap::new();
        fold_ws_event_rows(&mut out, &body).expect("parse");
        let row = |feed: &str, pool: &str, index| &out[&(feed.to_owned(), pool.to_owned(), index)];
        let main = row("dhan", "main_feed", 3);
        assert_eq!(
            (main.connects, main.reconnects, main.disconnect_events),
            (1, 3, 1)
        );
        assert_eq!((main.total_down_secs, main.total_attempts), (1, 2));
        assert_eq!(row("dhan", "main_feed", 4).reconnects, 0);
        assert_eq!(row("dhan", "depth_20", 3).reconnects, 1);
        assert_eq!(row("dhan", "depth_200", 3).reconnects, 1);
        assert_eq!(row("dhan", "order_update", 3).connects, 1);
        assert_eq!(row("truedata", "truedata_feed", 3).connects, 1);
    }

    /// A clean close after a stable session comes back as `connected`, not
    /// `reconnected`, so its down time was left out of the day's total.
    #[test]
    fn test_regression_order_line_clean_close_down_time_reaches_the_day_total() {
        let body = ws_body(
            r#"["dhan","order_update",0,1,"connected",0,0],
               ["dhan","order_update",0,1,"disconnected",0,0],
               ["dhan","order_update",0,1,"connected",7,0],
               ["dhan","order_update",0,1,"disconnected",0,1],
               ["dhan","order_update",0,1,"reconnected",30,1]"#,
        );
        let mut out = BTreeMap::new();
        fold_ws_event_rows(&mut out, &body).expect("parse");
        let row = &out[&("dhan".to_owned(), "order_update".to_owned(), 0)];
        assert_eq!((row.connects, row.reconnects), (2, 1));
        assert_eq!((row.total_down_secs, row.max_down_secs), (37, 30));
    }

    #[test]
    fn test_sleep_events_set_seen_but_count_as_no_disconnect() {
        let body = ws_body(
            r#"["dhan","main_feed",0,5,"sleep_entered",0,0],
               ["dhan","main_feed",0,5,"sleep_resumed",0,0]"#,
        );
        let mut out = BTreeMap::new();
        fold_ws_event_rows(&mut out, &body).expect("parse");
        let rows = finalize_rows(out, 0, true);
        assert!(rows[0].saw_any_event);
        assert_eq!(rows[0].disconnect_events, 0);
        assert_eq!(rows[0].reconnects, 0);
        assert!(
            rows[0].clean_day(),
            "the scheduled post-close sleep is not an incident"
        );
    }

    #[test]
    fn test_off_hours_disconnect_counts_as_a_disconnect_event() {
        let body = ws_body(r#"["dhan","main_feed",0,5,"disconnected_off_hours",0,0]"#);
        let mut out = BTreeMap::new();
        fold_ws_event_rows(&mut out, &body).expect("parse");
        let rows = finalize_rows(out, 0, true);
        assert_eq!(rows[0].disconnect_events, 1);
        assert!(!rows[0].clean_day());
    }

    #[test]
    fn test_unparsable_body_is_none_not_an_empty_clean_day() {
        // Rule 11: "could not read" must never render as "no disconnects".
        let mut out = BTreeMap::new();
        assert_eq!(fold_ws_event_rows(&mut out, "not json"), None);
        assert_eq!(fold_ws_event_rows(&mut out, r#"{"no_dataset":1}"#), None);
        assert!(out.is_empty());
    }

    #[test]
    fn test_short_rows_are_skipped_not_counted() {
        let body = ws_body(r#"["dhan","main_feed",0],["dhan","main_feed",0,5,"connected",0,0]"#);
        let mut out = BTreeMap::new();
        assert_eq!(
            fold_ws_event_rows(&mut out, &body),
            Some(1),
            "the malformed row must not inflate the folded count"
        );
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn test_a_null_connection_index_is_skipped_rather_than_defaulted_to_zero() {
        // Defaulting a missing index to 0 would file another socket's event
        // against connection 0 — a wrong answer that looks like a real one.
        let body = ws_body(r#"["dhan","main_feed",null,5,"disconnected",0,0]"#);
        let mut out = BTreeMap::new();
        assert_eq!(fold_ws_event_rows(&mut out, &body), Some(0));
        assert!(out.is_empty());
    }

    #[test]
    fn test_episodes_fold_onto_the_same_connection_row() {
        let ws = ws_body(r#"["dhan","main_feed",1,5,"connected",0,0]"#);
        // feed, episode_kind, blame, market_hours, ws_type, connection_index, ts
        let ep = ws_body(r#"["dhan","disconnect","broker",true,"main_feed",1,0]"#);
        let mut out = BTreeMap::new();
        fold_ws_event_rows(&mut out, &ws).expect("ws parse");
        fold_episode_rows_per_connection(&mut out, &ep).expect("ep parse");
        assert_eq!(out.len(), 1, "both sources fold onto ONE row");
        let rows = finalize_rows(out, 0, true);
        assert!(rows[0].saw_any_event);
        assert_eq!(rows[0].disconnects_market, 1);
        assert_eq!(rows[0].blame_broker, 1);
        assert!(!rows[0].clean_day());
        assert_eq!(rows[0].incident_total(), 1);
    }

    #[test]
    fn test_an_episode_for_a_connection_with_no_events_is_still_recorded() {
        // The combination is itself a finding: classified incidents exist for
        // a connection that produced no lifecycle event. Dropping the row
        // would hide it.
        let ep = ws_body(r#"["dhan","stall_restart","ours",true,"main_feed",4,0]"#);
        let mut out = BTreeMap::new();
        fold_episode_rows_per_connection(&mut out, &ep).expect("ep parse");
        let rows = finalize_rows(out, 0, true);
        assert_eq!(rows.len(), 1);
        assert!(!rows[0].saw_any_event);
        assert_eq!(rows[0].stalls, 1);
        assert!(!rows[0].clean_day());
    }

    #[test]
    fn test_dial_started_makes_a_never_opened_socket_visible() {
        // THE row the operator asked for, four times: "did any connection
        // fail to come up today?" Before `dial_started` this socket produced
        // nothing at all and its absence read like it was never planned.
        let events = ws_body(r#"["dhan","main_feed",3,5,"dial_started",0,0]"#);
        let mut out = BTreeMap::new();
        fold_ws_event_rows(&mut out, &events).expect("parse");
        let rows = finalize_rows(out, 0, true);

        assert_eq!(rows.len(), 1, "the socket is now IN the record");
        assert!(rows[0].dial_started, "the lane began dialing it");
        assert_eq!(rows[0].connects, 0, "and it never connected");
        assert!(
            !rows[0].saw_any_event,
            "a failed dial is the socket doing NOTHING — letting it set this \
             flag would make the row added to expose the failure hide it"
        );
        assert!(
            !rows[0].clean_day(),
            "dialed-and-never-connected can never be a clean day"
        );
    }

    #[test]
    fn test_dial_started_then_connected_is_an_ordinary_healthy_socket() {
        // The other half, and the one that stops the new field becoming a
        // daily false alarm: a socket that dialed AND connected is clean.
        let events = ws_body(
            r#"["dhan","main_feed",0,5,"dial_started",0,0],
               ["dhan","main_feed",0,5,"connected",0,0]"#,
        );
        let mut out = BTreeMap::new();
        fold_ws_event_rows(&mut out, &events).expect("parse");
        let rows = finalize_rows(out, 0, true);

        assert_eq!(rows.len(), 1);
        assert!(rows[0].dial_started);
        assert_eq!(rows[0].connects, 1);
        assert!(rows[0].saw_any_event, "connecting IS doing something");
        assert!(rows[0].clean_day(), "dialed and connected is a clean day");
    }

    #[test]
    fn test_a_connection_that_never_opened_produces_no_row() {
        // PASSES BY DESIGN — this pins the limitation, it does not assert a
        // feature. Both sources are things that HAPPENED, and a socket that
        // failed every dial produces neither a lifecycle event nor a
        // classified episode, so it is absent from the fold entirely.
        //
        // The 2026-08-12 main feed is the real instance: twelve dial failures,
        // `HTTP 400`, zero handshakes all session. Here that connection is
        // simply not in the input, and the output is empty rather than a row
        // saying it never came up.
        //
        // If a future change records the PLANNED set at attach, THIS test is
        // the one that must flip — and the module header section it mirrors
        // must be rewritten in the same change.
        let events = ws_body(r#"["dhan","main_feed",0,5,"connected",0,0]"#);
        let mut out = BTreeMap::new();
        fold_ws_event_rows(&mut out, &events).expect("parse");
        let rows = finalize_rows(out, 0, true);

        // Connection 0 came up and is here. Connections 1..=4 of the same
        // planned pool never dialled and are invisible.
        // NOTE 2026-08-29: this still passes, and its MEANING narrowed. With
        // `dial_started` wired, a planned socket IS represented — but only
        // once the lane actually begins dialing it. This input carries no
        // dial event for connections 1..=4, so they remain absent, which is
        // now the correct answer rather than a blind spot: no dial was ever
        // attempted for them in this data.
        assert_eq!(
            rows.len(),
            1,
            "only the socket with an event is represented"
        );
        assert_eq!(rows[0].connection_index, 0);
        assert!(
            !rows.iter().any(|r| r.connection_index == 1),
            "a planned-but-never-dialled connection is absent, NOT reported \
             as down — the documented blind spot"
        );
    }

    #[test]
    fn test_the_never_opened_blind_spot_stays_documented() {
        // A limitation that lives only in prose rots (this repository has the
        // receipts). Pin the header section so the gap cannot be quietly
        // dropped from the docs while it is still real in the code.
        //
        // Scan the PRODUCTION region only — split at the first column-0
        // `#[cfg(test)]`, the house pattern. The first draft of this test
        // scanned the whole file and was therefore VACUOUS: the pin strings
        // live in the array below, so `include_str!` found them in the test's
        // own source and the assertion could never fail. Bite-proven after
        // the split (deleting the header section turns it red).
        let whole = include_str!("ws_connection_rollup.rs");
        let src = whole
            .split_once("\n#[cfg(test)]")
            .map_or(whole, |(production, _)| production);
        assert!(
            src.len() < whole.len(),
            "the production/test split marker vanished — without it this test \
             reads its own pin array and passes vacuously"
        );
        for pin in [
            // Updated 2026-08-29 when the gap closed. The pin follows the
            // claim: it now holds the RESOLVED wording and the residual, so
            // neither the fix nor the honest remainder can be dropped from
            // the docs while the code still behaves this way.
            "RESOLVED 2026-08-29",
            "WHAT REMAINS, precisely",
            "would manufacture eight false",
            // The seventh kind. The first draft of the section above listed
            // six and omitted it; pin the corrected count so the same slip
            // cannot land twice.
            "stall_restarted",
        ] {
            assert!(
                src.contains(pin),
                "the never-opened blind spot lost its header pin `{pin}` — either \
                 the limitation was fixed (then rewrite the section and flip \
                 test_a_connection_that_never_opened_produces_no_row) or the \
                 warning was deleted while the gap remains, which is the \
                 false-completeness class this module exists to avoid"
            );
        }
    }

    #[test]
    fn test_the_order_update_socket_is_not_excluded() {
        // The per-feed scoreboard deliberately drops non-market-data ws_types
        // from its headline. This table must NOT, or it silently covers 15 of
        // the 16 connections the operator asked about.
        let ep = ws_body(r#"["dhan","disconnect","broker",true,"order_update",0,0]"#);
        let mut out = BTreeMap::new();
        fold_episode_rows_per_connection(&mut out, &ep).expect("ep parse");
        let rows = finalize_rows(out, 0, true);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].ws_type, "order_update");
        assert_eq!(rows[0].disconnects_market, 1);
    }

    #[test]
    fn test_finalize_stamps_the_same_deterministic_day_on_every_row() {
        let body = ws_body(
            r#"["dhan","main_feed",0,5,"connected",0,0],
               ["dhan","depth_200",0,5,"connected",0,0]"#,
        );
        let mut out = BTreeMap::new();
        fold_ws_event_rows(&mut out, &body).expect("parse");
        let day = 1_769_990_400_000_000_000_i64;
        let rows = finalize_rows(out, day, true);
        assert_eq!(rows.len(), 2);
        for r in &rows {
            assert_eq!(r.ts_ist_nanos, day, "re-runs must UPSERT, not duplicate");
            assert_eq!(r.trading_date_ist_nanos, day);
        }
    }

    #[test]
    fn test_day_verdict_does_not_call_sixteen_dead_connections_a_clean_day() {
        // Sixteen rows, none of which ever produced an event, all with zero
        // incidents. A naive verdict reads "0 incidents" and looks perfect.
        let dead: Vec<WsConnectionDailyRow> = (0..16)
            .map(|i| WsConnectionDailyRow {
                feed: "dhan".to_string(),
                ws_type: "main_feed".to_string(),
                connection_index: i,
                saw_any_event: false,
                ..WsConnectionDailyRow::default()
            })
            .collect();
        let (seen, with_incidents, total) = day_verdict(&dead);
        assert_eq!(seen, 0, "none of them was ever seen — that is the finding");
        assert_eq!(with_incidents, 0);
        assert_eq!(total, 0);
    }

    #[test]
    fn test_day_verdict_counts_seen_connections_and_incidents() {
        let rows = vec![
            WsConnectionDailyRow {
                feed: "dhan".to_string(),
                ws_type: "main_feed".to_string(),
                connection_index: 0,
                saw_any_event: true,
                connects: 1,
                ..WsConnectionDailyRow::default()
            },
            WsConnectionDailyRow {
                feed: "dhan".to_string(),
                ws_type: "main_feed".to_string(),
                connection_index: 1,
                saw_any_event: true,
                connects: 1,
                disconnects_market: 2,
                stalls: 1,
                ..WsConnectionDailyRow::default()
            },
        ];
        let (seen, with_incidents, total) = day_verdict(&rows);
        assert_eq!(seen, 2);
        assert_eq!(with_incidents, 1);
        assert_eq!(total, 3);
    }

    #[test]
    fn test_pool_size_takes_the_largest_seen_not_the_last() {
        // A truncated or zero-valued row must not shrink the recorded pool
        // below its real size — otherwise "conn 4 of 1" reads as impossible.
        let body = ws_body(
            r#"["dhan","main_feed",0,5,"connected",0,0],
               ["dhan","main_feed",0,0,"disconnected",0,0]"#,
        );
        let mut out = BTreeMap::new();
        fold_ws_event_rows(&mut out, &body).expect("parse");
        let rows = finalize_rows(out, 0, true);
        assert_eq!(rows[0].pool_size, 5);
    }
}
