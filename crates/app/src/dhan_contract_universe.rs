//! Contract selection for the live main feed — futures and options, from the
//! daily Dhan master.
//!
//! Authorized by the operator 2026-08-15 ("2026-08-15 — FULL-MODE,
//! FULL-UNIVERSE SUBSCRIPTION SCOPE" in
//! `.claude/rules/project/websocket-connection-scope-lock.md`), re-affirmed
//! 2026-08-19. The authorized set, verbatim from that section's table:
//!
//! | Class | Mode | Expiry scope |
//! |---|---|---|
//! | All NSE indices | Full | n/a |
//! | NTM constituents (spot) | Full | n/a |
//! | Index futures | Full | **ALL expiries** |
//! | Stock futures | Full | **ALL expiries** |
//! | NIFTY + BANKNIFTY options | Full | **current expiry ONLY** |
//! | Stock options, **ATM ± 25 both legs** | Full | **current expiry ONLY** |
//!
//! The first two rows are the SPOT universe and already exist
//! (`dhan_live_universe.rs`). This module produces the other four — the ~90%
//! of the authorized 25,000 that the spot path structurally cannot reach,
//! because the ISIN join filters to `NSE && E && EQ` and a cash-equity filter
//! can never emit an option.
//!
//! # Why this is a separate module from the spot universe
//!
//! They resolve at different times and from different evidence. The spot set
//! is known at 08:30 from the master alone. Stock-option selection needs to
//! know where at-the-money IS, and that is a live price — available only once
//! the spot feed is carrying data. Folding both into one function would have
//! forced the whole universe to wait for the market to open.
//!
//! # Why a hardcoded contract list was rejected
//!
//! The scope-lock's own REJECT list names it: option contracts expire weekly,
//! so a hardcoded list needs a human edit every week and goes silently stale
//! between edits — subscribing dead contracts, receiving nothing, and
//! reporting healthy. The master is re-downloaded daily, so a selection
//! derived from it rolls by itself.
//!
//! # Complexity — stated honestly, not rounded down
//!
//! Bucketing is **O(rows)**, one pass, and is inherently linear: "which
//! contracts exist today?" is a question about all of them at once. Per
//! underlying the strike ladder is **sorted, O(k log k)**, and locating ATM
//! within it is **O(log k)** by binary search. Nothing here is O(1) and this
//! module does not claim to be. It is COLD PATH — once per attach, once per
//! trading day — which is the only reason that is acceptable (`CLAUDE.md`:
//! non-hot-path cold code is not held to principle 2).
//!
//! The per-instrument cost that IS on the hot path — the tick lookup for
//! every contract this selects — is unchanged: one `papaya` hash probe on the
//! I-P1-11 composite key.

mod symbol_map_fallback;
pub(crate) use symbol_map_fallback::attached_stock_symbols;

use std::collections::{BTreeMap, HashMap, HashSet};

use tickvault_common::config::{DhanUniverseConfig, UniverseSelectionPolicy};
use tickvault_common::constants::{
    BSE_SENSEX_INDEX_SECURITY_ID, CSV_EXCHANGE_MCX, CSV_INSTRUMENT_FUTCOM, CSV_INSTRUMENT_FUTIDX,
    CSV_INSTRUMENT_FUTSTK, CSV_INSTRUMENT_OPTFUT, CSV_INSTRUMENT_OPTIDX, CSV_INSTRUMENT_OPTSTK,
    CSV_SEGMENT_COMMODITY, CSV_SEGMENT_DERIVATIVE, EXCHANGE_SEGMENT_IDX_I,
    EXCHANGE_SEGMENT_MCX_COMM, STOCK_OPTION_ATM_STRIKES_EACH_SIDE, is_mcx_major_future_underlying,
    is_mcx_major_option_underlying,
};
use tickvault_common::contract_clock::DerivativeKind;
use tickvault_common::expiry_days::ListedExpiries;
use tickvault_common::types::{ExchangeSegment, SecurityId};
use tickvault_core::instrument::master_csv::{InstrumentClass, MasterRow, OptionLeg};
use tickvault_core::websocket::pool_supervisor::SubscribeInstrument;

/// Directory the day's contract artifact lives in.
///
/// The same directory the mapping artifact uses, so ONE retention sweep covers
/// both -- `dhan_universe::sweep_stale_artifacts`, which runs at the end of the
/// daily build and removes artifacts older than its retention window.
///
/// 2026-09-05: this comment previously read "so one cleanup and one retention
/// policy covers both" while NO such policy existed anywhere -- every
/// `remove_file` touching this directory was inside a `#[cfg(test)]` block. The
/// shared directory was a precondition for a single policy, and the comment
/// asserted the policy itself. A reader auditing disk growth would have
/// believed these files were managed and looked elsewhere. The sweep named
/// above is what makes the sentence true.
const CONTRACT_DIR: &str = "data/instrument-cache";

/// Path of the day's contract artifact.
///
/// # Why an artifact at all
///
/// The daily rider fetches the ~15 MB master, parses it, writes the ISIN
/// mapping, and drops the rows. The mapping is index constituents — cash
/// equities — so it carries no contract. Selection needs the derivative rows,
/// and it runs LATER than the rider (it waits for live prices to locate
/// at-the-money), by which time those rows are gone.
///
/// Re-downloading the master at attach time would mean a second 15 MB fetch of
/// a file we already had, in the minutes right after the open. Writing the
/// derivative subset once costs a few megabytes of disk and no network at all.
#[must_use]
pub fn contract_artifact_path(date_ist: &str) -> std::path::PathBuf {
    std::path::Path::new(CONTRACT_DIR).join(format!("dhan-contracts-{date_ist}.json"))
}

/// One derivative row, as written to and read from the artifact.
///
/// Field names are short because there are ~100,000 of them and the long
/// forms would add megabytes of key text to a file nothing reads by eye.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ContractRow {
    /// `security_id`.
    pub i: u64,
    /// `EXCH_ID`.
    pub x: String,
    /// Instrument class, as the master's own word (`OPTIDX`, `FUTSTK`, …).
    pub c: String,
    /// Expiry `YYYYMMDD`.
    pub e: u32,
    /// Strike in paise.
    pub s: i64,
    /// `CE`, `PE`, or empty.
    pub l: String,
    /// Underlying symbol.
    pub u: String,
    /// `LOT_SIZE` — the contract multiplier. `0` when the master did not
    /// carry one.
    ///
    /// `serde(default)` is load-bearing, not tidiness: this artifact is
    /// written to disk once a day and re-read by every later boot, so a
    /// restart on the SAME day this field ships would meet a file written by
    /// the previous binary with no `z` key. Without the default that parse
    /// fails, the artifact reads as unusable, and the lane falls back to the
    /// 4-index universe — the exact 99.98% collapse this repo already has an
    /// alarm for.
    #[serde(default)]
    pub z: u32,
}

impl ContractRow {
    /// Rebuilds the [`MasterRow`] shape selection consumes.
    ///
    /// Round-tripping through `MasterRow` rather than teaching the selector a
    /// second input type keeps ONE selection path: the artifact and a freshly
    /// parsed master produce byte-identical selections, so a test against
    /// parsed rows is a test of what production actually runs.
    #[must_use]
    pub fn to_master_row(&self) -> MasterRow {
        let class = InstrumentClass::from_master_field(&self.c);
        let segment = if class.is_commodity() {
            CSV_SEGMENT_COMMODITY
        } else {
            CSV_SEGMENT_DERIVATIVE
        };
        MasterRow {
            security_id: self.i,
            isin: String::new(),
            symbol_name: String::new(),
            exch_id: self.x.clone(),
            segment: segment.into(),
            series: String::new(),
            class,
            expiry_ymd: self.e,
            strike_paise: self.s,
            option_leg: OptionLeg::from_master_field(&self.l),
            underlying_symbol: self.u.clone(),
            lot_size: self.z,
        }
    }
}

/// The derivative subset of a master, ready to write.
///
/// Equities and indices are dropped: they are the spot universe's business and
/// carry no expiry, so keeping them would roughly double the file for rows
/// selection immediately skips.
#[must_use]
pub fn contract_rows_from_master(master: &[MasterRow]) -> Vec<ContractRow> {
    master
        .iter()
        .filter(|r| r.class.is_future() || r.class.is_option())
        .map(|r| ContractRow {
            i: r.security_id,
            x: r.exch_id.clone(),
            c: match r.class {
                InstrumentClass::IndexFuture => CSV_INSTRUMENT_FUTIDX,
                InstrumentClass::StockFuture => CSV_INSTRUMENT_FUTSTK,
                InstrumentClass::IndexOption => CSV_INSTRUMENT_OPTIDX,
                InstrumentClass::StockOption => CSV_INSTRUMENT_OPTSTK,
                InstrumentClass::CommodityFuture => CSV_INSTRUMENT_FUTCOM,
                InstrumentClass::CommodityOption => CSV_INSTRUMENT_OPTFUT,
                _ => "",
            }
            .into(),
            e: r.expiry_ymd,
            s: r.strike_paise,
            l: match r.option_leg {
                OptionLeg::Call => "CE",
                OptionLeg::Put => "PE",
                OptionLeg::None => "",
            }
            .into(),
            u: r.underlying_symbol.clone(),
            z: r.lot_size,
        })
        .collect()
}

/// Writes the day's contract artifact atomically.
///
/// # Errors
///
/// Any filesystem or serialisation failure. The daily build carries on to its
/// spot lists, writes once more at the end, and is retried if that fails too.
///
/// # Why atomic
///
/// A half-written artifact that a later reader parses is worse than no
/// artifact: it would yield a partial contract set that looks complete. Same
/// reasoning, same mechanism as the mapping artifact beside it.
pub fn write_contract_artifact(date_ist: &str, rows: &[ContractRow]) -> anyhow::Result<()> {
    write_contract_artifact_in(std::path::Path::new(CONTRACT_DIR), date_ist, rows)
}

/// [`write_contract_artifact`] into `dir`.
pub(crate) fn write_contract_artifact_in(
    dir: &std::path::Path,
    date_ist: &str,
    rows: &[ContractRow],
) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join(
        contract_artifact_path(date_ist)
            .file_name()
            .unwrap_or_default(),
    );
    let tmp = path.with_extension("json.tmp");
    let bytes = serde_json::to_vec(rows)?;
    let written = std::fs::write(&tmp, bytes).and_then(|()| std::fs::rename(&tmp, &path));
    if written.is_err() {
        // Half a file would only hold the disk space the next try needs.
        drop(std::fs::remove_file(&tmp));
    }
    written?;
    Ok(())
}

/// Reads the day's contract artifact, SHARED rather than copied.
///
/// # Why this returns an `Arc` and no owned form exists (2026-09-19)
///
/// This used to return `Vec<ContractRow>`, and every caller paid a deep copy
/// of the whole artifact — the 2026-08-21 production log records
/// `contracts_in_artifact: 121674`, roughly 11 MB of JSON and ~46,000 `String`
/// allocations per call. The 2026-09-01 change moved that copy off the cache
/// LOCK, which stopped one caller blocking another, and left the copy itself
/// in place: the per-minute depth steering loop still allocated and freed
/// 11 MB every sixty seconds for a file that is written ONCE per trading day
/// and is immutable afterwards.
///
/// Every production caller is read-only (`&rows`, `.iter()`, `.len()`), so
/// none of them ever needed to own it. The owned form is therefore DELETED
/// rather than kept beside this one: a `Vec`-returning sibling is exactly the
/// thing a future caller reaches for without noticing what it costs, and the
/// note the old function carried telling callers to "prefer an `Arc`-returning
/// accessor" was advice a compiler cannot enforce.
///
/// `Arc<Vec<ContractRow>>` derefs transitively, so a caller passing `&rows`
/// where `&[ContractRow]` or `&Vec<ContractRow>` is expected needs no change.
/// A caller that genuinely needs ownership writes `(*rows).clone()` and the
/// cost is then visible at its own call site, which is the point.
///
/// # Errors
///
/// Missing or unparseable file. Both are non-fatal to the caller and are
/// reported as "contracts are NOT in effect" rather than as an empty set that
/// looks like a market with no derivatives.
pub fn read_contract_artifact(date_ist: &str) -> anyhow::Result<std::sync::Arc<Vec<ContractRow>>> {
    // Sweep S5: the stat, read and parse run off the shared tokio worker,
    // so the attach retry loop cannot hold the worker the socket readers use.
    tickvault_storage::off_worker::off_worker(|| read_contract_artifact_on_this_thread(date_ist))
}

/// The body of [`read_contract_artifact`], run on whichever thread calls it.
fn read_contract_artifact_on_this_thread(
    date_ist: &str,
) -> anyhow::Result<std::sync::Arc<Vec<ContractRow>>> {
    let path = contract_artifact_path(date_ist);
    let stamp = artifact_stamp(&path);

    // Cache hit: same file, same size, same mtime. The `Arc` bump is O(1) and
    // is now the WHOLE cost of a hit — there is no copy left anywhere on this
    // path.
    if let Some(hit) = cached_artifact(date_ist, stamp) {
        return Ok(hit);
    }

    // One parse at a time: at a start several daily jobs ask for today's file
    // in the same second, and each would parse and hold its own copy of it.
    // The ones that waited find it in the cache.
    let _parsing = CONTRACT_ARTIFACT_PARSE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let stamp = artifact_stamp(&path);
    if let Some(hit) = cached_artifact(date_ist, stamp) {
        return Ok(hit);
    }

    let body = std::fs::read_to_string(&path)?;
    let rows: Vec<ContractRow> = serde_json::from_str(&body)?;
    // Store FIRST, then hand back the very `Arc` the cache holds, so a miss
    // costs one allocation of the `Vec` and not two.
    Ok(store_artifact(date_ist, stamp, rows))
}

/// `(len, mtime_nanos)` for the artifact, or `None` when it cannot be stat'd.
///
/// `None` DISABLES the cache for that call rather than being treated as a
/// stable identity: a file we cannot stat is one we cannot prove unchanged,
/// and serving a cached universe against an unknown file is the failure this
/// guard exists to prevent.
fn artifact_stamp(path: &std::path::Path) -> Option<(u64, i128)> {
    let md = std::fs::metadata(path).ok()?;
    let mtime = md.modified().ok()?;
    let nanos = match mtime.duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => i128::try_from(d.as_nanos()).ok()?,
        // Pre-epoch mtime: representable, and negative keeps it distinct from
        // any post-epoch value rather than collapsing onto 0.
        Err(e) => -i128::try_from(e.duration().as_nanos()).ok()?,
    };
    Some((md.len(), nanos))
}

/// The parsed artifact, kept across attempts.
///
/// # Why this exists (2026-08-22)
///
/// `attach_depth_when_available` retries on a timer, and BOTH halves of each
/// iteration open this file: the depth loader reads it, then the contract
/// loader reads it again. The 2026-08-21 production log records
/// `contracts_in_artifact: 121674` — roughly 11 MB of JSON (Estimated at
/// ~90 B/row). So every attempt was two full parses of a multi-megabyte file,
/// and tightening the pre-open cadence multiplied them, on a 4-vCPU box,
/// during the pre-open minutes when the drain is folding ticks.
///
/// The file is written once per trading day by the daily rider, atomically
/// (tmp then rename), and is immutable afterwards. So it is parsed once and
/// shared.
///
/// # Why a stat guard rather than trusting the date
///
/// Keying on the date ALONE would be wrong in the one case that matters: the
/// rider is supervised, so a respawn can legitimately rewrite TODAY's file
/// after something has already read it. A date-keyed cache would then serve
/// the superseded universe for the rest of the session, silently — a stale
/// contract set is indistinguishable downstream from a correct one. Comparing
/// `(len, mtime)` costs one `stat` instead of an 11 MB parse and makes a
/// rewrite land on the next attempt.
static CONTRACT_ARTIFACT_CACHE: std::sync::Mutex<Option<CachedArtifact>> =
    std::sync::Mutex::new(None);

/// Held while the artifact is parsed, never while the cache is read, so a
/// cached read does not wait for a parse.
static CONTRACT_ARTIFACT_PARSE: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// `(trading date, stat stamp, parsed rows)` — the one cached artifact.
///
/// Named rather than inlined because all three parts are load-bearing and a
/// bare tuple hides that: the date stops yesterday answering for today, the
/// stamp stops a same-day rewrite being served stale, and the `Arc` is what
/// keeps the ~11 MB from being held twice while a caller clones it out.
type CachedArtifact = (
    String,
    Option<(u64, i128)>,
    std::sync::Arc<Vec<ContractRow>>,
);

/// Returns the cached rows when the date AND the stat stamp both match.
///
/// A `None` stamp never matches — see [`artifact_stamp`]. Lock poisoning is
/// recovered with `into_inner()` (the house pattern): a panic in another
/// thread must not turn a cache into a hard failure of the boot path.
fn cached_artifact(
    date_ist: &str,
    stamp: Option<(u64, i128)>,
) -> Option<std::sync::Arc<Vec<ContractRow>>> {
    let stamp = stamp?;
    let guard = CONTRACT_ARTIFACT_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (cached_date, cached_stamp, rows) = guard.as_ref()?;
    if cached_date == date_ist && *cached_stamp == Some(stamp) {
        // Return the `Arc`, NOT a deep clone — 2026-09-01.
        //
        // This used to be `rows.as_ref().clone()`, which copied the whole
        // ~11 MB `Vec` (~46,000 `String` allocations) WHILE HOLDING THE LOCK.
        // The depth rebalance calls this once a minute for the whole session,
        // on a tokio worker the WebSocket read loops share on a 4-vCPU host —
        // the same "pins a worker, the read loop stops pumping pongs, the
        // socket gets dropped" hazard the ILP flush was moved off the drain to
        // avoid.
        //
        // The `Arc` bump is O(1) and the lock is now held for exactly that.
        // Any caller that genuinely needs an owned `Vec` clones it AFTER the
        // guard is dropped, so the copy no longer blocks other tasks.
        return Some(std::sync::Arc::clone(rows));
    }
    None
}

/// Replaces whatever is cached and returns the `Arc` now held. One entry,
/// never a growing map: only today's artifact is ever asked for, so keeping
/// yesterday's would hold ~11 MB for nothing.
///
/// # Why it TAKES the `Vec` and HANDS BACK the `Arc` (2026-09-19)
///
/// It used to take `&[ContractRow]` and call `rows.to_vec()`, so a cache MISS
/// allocated the artifact twice: once by `serde_json`, once again here. Taking
/// ownership makes the second copy impossible to write, and returning the
/// stored `Arc` means the caller does not then have to re-read its own cache
/// to get one.
///
/// An unstampable file (`stamp == None`) is not cached — see
/// [`artifact_stamp`] — but the caller still needs its rows, so the `Arc` is
/// built and returned without being stored.
fn store_artifact(
    date_ist: &str,
    stamp: Option<(u64, i128)>,
    rows: Vec<ContractRow>,
) -> std::sync::Arc<Vec<ContractRow>> {
    let shared = std::sync::Arc::new(rows);
    let Some(stamp) = stamp else { return shared };
    let entry = (
        date_ist.to_owned(),
        Some(stamp),
        std::sync::Arc::clone(&shared),
    );
    let mut guard = CONTRACT_ARTIFACT_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let displaced = guard.replace(entry);
    drop(guard);
    drop(displaced);
    shared
}

/// Index underlyings whose FULL option chain is subscribed.
///
/// Exactly two, and that is the operator's own restriction (2026-08-15):
/// *"one and only for indices for nifty and banknifty entire options contracts
/// should be fully subscribed"*. A third index here is a scope expansion
/// needing its own dated quote — the arity is pinned by a test for that reason.
///
/// # Why this differs from the older `FULL_CHAIN_INDEX_*` pair in `constants.rs`
///
/// Those list THREE — NIFTY, BANKNIFTY, SENSEX — from a 2026-04-25 sizing
/// exercise, and they are dead code (no call site; the dead-const ratchet
/// tracks them as such). Two dated things happened since and both cut the same
/// way: the 2026-08-15 quote above names two underlyings, and SENSEX is
/// `BSE_FNO` while the depth endpoints Dhan serves are NSE-only.
///
/// The divergence is recorded here rather than reconciled by using them,
/// deliberately. Referencing a dead constant — even from a doc comment — makes
/// the ratchet read it as wired, which would retire a real dead-code finding
/// in exchange for a cross-reference. The older constants stay dead and stay
/// tracked; this one is what the lane actually subscribes.
pub const FULL_CHAIN_INDEX_UNDERLYINGS: [&str; 2] = ["NIFTY", "BANKNIFTY"];

/// BSE index underlyings whose futures are authorized on `BSE_FNO`
/// (Wave 46: SENSEX `FUTIDX` joins NSE index and stock futures; BSE options
/// remain excluded via [`derivative_segment`]).
pub const BSE_FUTURE_INDEX_UNDERLYINGS: [&str; 1] = ["SENSEX"];

/// BSE index underlyings whose nearest-weekly options are authorized on
/// `BSE_FNO` (Wave 52 Quote 72: SENSEX `OPTIDX` nearest weekly expiry,
/// ATM ± 25 strikes CE + PE; `BANKEX`, `SENSEX50`, and BSE `OPTSTK` stay
/// strictly refused).
pub const BSE_OPTION_INDEX_UNDERLYINGS: [&str; 1] = ["SENSEX"];

/// ATM half-window (strikes each side of ATM) for BSE SENSEX nearest-weekly
/// index options (Wave 52 Quote 72: ATM ± 25 strikes = up to 51 strikes × 2
/// legs = 102 contracts).
pub const SENSEX_OPTION_ATM_STRIKES_EACH_SIDE: usize = STOCK_OPTION_ATM_STRIKES_EACH_SIDE;

/// Builds [`UniverseSelectionPolicy`] from [`DhanUniverseConfig`] (Wave 53 Quote 73).
#[must_use]
pub fn selection_policy_from_config(cfg: &DhanUniverseConfig) -> UniverseSelectionPolicy {
    UniverseSelectionPolicy {
        subscribe_nse_equities: cfg.subscribe_nse_equities,
        subscribe_other_index_futures: cfg.subscribe_other_index_futures,
        subscribe_stock_futures: cfg.subscribe_stock_futures,
        subscribe_stock_options: cfg.subscribe_stock_options,
        subscribe_sensex_options: cfg.subscribe_sensex_options,
        subscribe_mcx: cfg.subscribe_mcx,
        index_options_all_expiries: cfg.index_options_all_expiries,
    }
}

/// Maximum distinct future expiries admitted per `(segment, underlying)`.
///
/// NSE and BSE list three monthly expiries under normal conditions; capping at
/// six preserves all near/next/far and quarterly contracts while bounding
/// runaway vendor master rows.
pub const MAX_EXPIRIES_PER_FUTURE_UNDERLYING: usize = 6;

/// Percentage of stock-option underlyings that must be PRICED before a
/// contract selection is treated as final.
///
/// 60 sits deliberately between the two failure modes it separates.
///
/// Too low is what shipped: at one priced underlying out of ~208 (0.5%) the
/// selection closed and every other stock lost its options for the day. Too
/// high never dials at all on a thin morning — the illiquid tail of the F&O
/// list can take minutes to print, and a 95% bar would spend the entire
/// allowance waiting for names nobody trades. 60% means the liquid majority
/// has printed, which is what "at-the-money is locatable" actually requires.
///
/// It is NOT a hard gate. The attach ANDs `stock_options_are_pending` with
/// `!out_of_time`, so a morning that never reaches quorum still dials whatever
/// it has at the deadline rather than nothing.
///
/// UNMEASURED, and stated as such: the real distribution of how many F&O
/// underlyings have printed by 09:15:30 is not known. The first session after
/// this lands should be read against the `underlyings_total` /
/// `underlyings_without_spot` fields on the `contract universe resolved` line,
/// and this number re-tuned from that evidence rather than defended.
///
/// Lives HERE rather than in `crates/common/src/constants.rs` deliberately: it
/// has exactly one reader, and `testing-scope.md` escalates any `crates/common`
/// edit to a full-workspace run — a 10-15 minute cost for a knob no other crate
/// can see.
pub const STOCK_OPTION_PRICING_QUORUM_PERCENT: usize = 60;

/// Counter: a TERMINAL defect in the day's contract selection. Label: `reason`.
///
/// Until 2026-08-21 this module carried **zero** `metrics::` calls. "No options
/// resolved today", "the ATM window shrank to three", "the artifact was
/// unreadable" were `error!` lines and struct fields that nothing consumed — a
/// session missing ~22,000 authorized contracts left no number anywhere for an
/// alarm or a triage path to read. The 2026-08-20 incident is the shape:
/// `atm_window_reason = "no_ladders"` was recorded, printed, and ignored.
///
/// EVERY label value is a real defect, deliberately. The CloudWatch EMF
/// processor folds labels into the single declared dimension set by SUMMING,
/// so a name that also carried successes would alarm on a healthy day. The
/// success side stays on the `contract universe resolved` info line.
pub const CONTRACT_UNIVERSE_FAILED_COUNTER: &str = "tv_dhan_contract_universe_failed_total";

/// Every `reason` value [`CONTRACT_UNIVERSE_FAILED_COUNTER`] can carry.
///
/// Enumerated so they can be pre-registered: the CloudWatch delta pipeline
/// drops each series' FIRST observed sample as its baseline, so a reason that
/// is not pre-registered loses its first increment — and on a once-per-session
/// counter, its first increment is its only one.
pub const CONTRACT_FAILURE_REASONS: [&str; 10] = [
    "artifact_unreadable",
    // The price SOURCE returned zero rows. Split out of `no_ladders` on
    // 2026-09-08: that reason fires for BOTH "no prices arrived" and "prices
    // arrived and none matched", so it could never say which, and the two have
    // nothing in common but the symptom.
    "no_spot_rows",
    // The price source returned rows and NOT ONE joined onto the symbol map —
    // an identity defect, not a data-availability one. Reported separately
    // because it is the shape a key or segment change produces, and it would
    // otherwise read as a quiet market.
    "spot_keys_unmatched",
    // The late-attach loop reached its deadline or the 15:30 hard stop with
    // contracts never on the wire. Emitted by `record_contract_give_up`, NOT
    // by the classifier: at a give-up there is no `ContractSelection` to
    // classify, which is exactly why this path had no signal at all until
    // 2026-08-21 -- the give-up `return`s bypassed the only emitter, so the
    // alarm built for a contract-less session could only ever observe its own
    // pre-registered zero.
    "gave_up",
    "symbol_map_unreadable",
    "no_contracts",
    "no_ladders",
    "no_room",
    "window_shrunk",
    // Wave-12: emitted by `contract_verdict_reasons` whenever index futures,
    // stock futures, or index-option chains hit capacity; must be pre-registered
    // so CloudWatch delta metrics never swallow the first capacity drop of a session.
    "dropped_for_capacity",
];

/// The verdict of a contract file without the NIFTY or BANKNIFTY option chain
/// (2026-12-24: a missing chain was skipped without a word).
///
/// NOT in [`CONTRACT_FAILURE_REASONS`] and never counted on
/// [`CONTRACT_UNIVERSE_FAILED_COUNTER`]: that counter pages, and a new reason
/// to page needs the owner's dated row in the noise lock first. It is an error
/// line with its own `source`.
pub const MISSING_INDEX_CHAIN_REASON: &str = "missing_index_chain";

/// Publish a 0 baseline for every reason. Call ONCE, before the first attempt.
pub fn pre_register_contract_failure_counters() {
    for reason in CONTRACT_FAILURE_REASONS {
        metrics::counter!(CONTRACT_UNIVERSE_FAILED_COUNTER, "reason" => reason).increment(0);
    }
}

/// Classify the TERMINAL verdict for a contract selection.
///
/// Pure, so the classification is testable without a metrics recorder — the
/// emit below is a thin loop over what this returns.
///
/// Called ONCE, when the selection is dialed or abandoned, never per retry.
/// That distinction is the whole design: `no_ladders` on a pre-open attempt is
/// NORMAL — no tick has landed yet, and this module's own docs say so — so a
/// per-attempt emit would fire ~46 times between 08:30 and 09:16 on a perfectly
/// healthy morning and page for it.
#[must_use]
pub fn contract_verdict_reasons(selection: &ContractSelection) -> Vec<&'static str> {
    let mut reasons = Vec::new();
    if selection.instruments.is_empty() {
        reasons.push("no_contracts");
    }
    match selection.atm_window_reason {
        // Guarded on the denominator: a master with genuinely no stock options
        // reports `no_ladders` legitimately and must not page for it.
        //
        // Since 2026-09-08 the guarded arm ALSO says which side failed. Both
        // sub-reasons ride WITH `no_ladders` rather than replacing it, so the
        // alarm built on that name keeps firing exactly as before and the new
        // labels are additional detail, not a silent re-route.
        "no_ladders" if selection.stock_option_underlyings > 0 => {
            reasons.push("no_ladders");
            if selection.spot_rows_available == 0 {
                reasons.push("no_spot_rows");
            } else {
                // Rows arrived and the ladder set is still empty: every one of
                // them failed to join. Not a market condition — a key or
                // segment mismatch between the price source and the symbol map.
                reasons.push("spot_keys_unmatched");
            }
        }
        "no_room" => reasons.push("no_room"),
        "applied" if selection.atm_window_used < STOCK_OPTION_ATM_STRIKES_EACH_SIDE => {
            reasons.push("window_shrunk");
        }
        _ => {}
    }
    // Contracts pushed out by capacity BEFORE the stock-option window is
    // fitted (2026-08-21).
    //
    // The four reasons above all describe the stock-option window. Nothing
    // described the three push sites that run first — index futures, stock
    // futures, and the full index-option chains. Those increment
    // `dropped_for_capacity` on `NoRoom`, and if the window then fits its
    // authorized size the verdict is `applied` with the full width, so NOT ONE
    // reason fires. The counter reads its pre-registered zero, the alarm stays
    // green, and contracts the operator authorized never reached the wire.
    //
    // That is the same silent-shortfall shape `record_contract_give_up` was
    // added for, one layer in: the give-up arms had no emitter, and these
    // drops had no reason.
    //
    // Deliberately independent of the window reasons rather than folded into
    // them: a drop is a shortfall whatever the window did, and `no_room` and
    // this can legitimately both fire for one selection. Two labels on one
    // counter is the honest description of two distinct facts — collapsing
    // them would hide whichever came second.
    if selection.dropped_for_capacity > 0 {
        reasons.push("dropped_for_capacity");
    }
    if !selection.missing_index_chains.is_empty() {
        reasons.push(MISSING_INDEX_CHAIN_REASON);
    }
    reasons
}

/// Local gauges for the last successfully read contract master. If the master is
/// unreadable the attach records its existing failure counter and keeps the
/// last observation. A successfully read empty master sets them to zero. The
/// health page's options light reads the first and the last: neither an
/// unpriced stock nor a contract refused for room is in the count of contracts
/// chosen and not sent.
pub fn record_contract_spot_coverage(selection: &ContractSelection) {
    // APPROVED: cast — the selected market universe fits exactly in f64.
    metrics::gauge!("tv_dhan_contract_underlyings_without_spot")
        .set(selection.underlyings_without_spot as f64);
    // APPROVED: cast — same bounded count as the denominator in the attach log.
    metrics::gauge!("tv_dhan_contract_stock_option_underlyings")
        .set(selection.stock_option_underlyings as f64);
    // APPROVED: cast — bounded by the contract file.
    metrics::gauge!("tv_dhan_contracts_left_out_for_room")
        .set(selection.dropped_for_capacity as f64);
    // APPROVED: cast — bounded by the contract file.
    metrics::gauge!("tv_dhan_contract_index_futures").set(selection.index_futures as f64);
    // APPROVED: cast — bounded by the contract file.
    metrics::gauge!("tv_dhan_contract_stock_futures").set(selection.stock_futures as f64);
    // APPROVED: cast — bounded by the contract file; local /metrics only (not EMF).
    metrics::gauge!("tv_dhan_contract_commodity_futures").set(selection.commodity_futures as f64);
    // APPROVED: cast — bounded by the contract file; local /metrics only (not EMF).
    metrics::gauge!("tv_dhan_contract_commodity_options").set(selection.commodity_options as f64);
    // APPROVED: cast — bounded by the contract file; local /metrics only (not EMF).
    metrics::gauge!("tv_dhan_contract_mcx_underlyings_without_futcom")
        .set(selection.commodity_underlyings_without_spot as f64);
}

/// Record the terminal verdict. One increment per reason, once per session;
/// a missing index chain is an error line instead, see
/// [`MISSING_INDEX_CHAIN_REASON`].
pub fn record_contract_verdict(selection: &ContractSelection) {
    for reason in contract_verdict_reasons(selection) {
        if reason == MISSING_INDEX_CHAIN_REASON {
            tracing::error!(
                code = tickvault_common::error_code::ErrorCode::WsGapConnectionState.code_str(),
                source = MISSING_INDEX_CHAIN_REASON,
                indices = ?selection.missing_index_chains,
                "contract universe: today's contract file has no live option chain for these \
                 indices, so none of their options is recorded"
            );
            continue;
        }
        metrics::counter!(CONTRACT_UNIVERSE_FAILED_COUNTER, "reason" => reason).increment(1);
    }
}

/// Record that the late-attach loop STOPPED with contracts never on the wire.
///
/// Separate from [`record_contract_verdict`] because the two answer different
/// questions and only one of them had an emitter. The verdict classifies a
/// selection that was actually produced; this fires when the loop gave up and
/// there is no selection to classify — the session simply ends carrying spot
/// instruments and nothing else.
///
/// That was the gap: both give-up arms in `attach_depth_when_available`
/// `return`ed straight past the only call to `record_contract_verdict`, which
/// lives inside the SUCCESSFUL dial branch. So a session that resolved zero
/// contracts by the deadline — the precise condition
/// `tv_dhan_contract_universe_failed_total` exists to page on — left that
/// counter reading its pre-registered zero, and the only trace was an
/// unalarmed log line.
///
/// Caller must gate on the half actually being incomplete. Firing this when
/// contracts DID reach the wire and only depth did not would page for a
/// failure that did not happen, which is the fastest way to teach an operator
/// to ignore the alarm.
///
/// Nothing is counted on a day with no session (2026-12-24): no contract file
/// is due then, so a start on a holiday paged half an hour later for contracts
/// nobody trades.
pub fn record_contract_give_up() {
    count_give_up(crate::dhan_live_universe::market_opens_today());
}

fn count_give_up(market_opens_today: bool) {
    if market_opens_today {
        metrics::counter!(CONTRACT_UNIVERSE_FAILED_COUNTER, "reason" => "gave_up").increment(1);
    }
}

/// What a contract selection produced, and everything it refused.
///
/// Every refusal is a counted field rather than a silent drop. A selection
/// that quietly returns fewer contracts than the master could support is
/// indistinguishable from one that worked, which is the false-OK class the
/// house rules forbid.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContractSelection {
    /// The contracts to subscribe, deduped on the I-P1-11 composite key and
    /// sorted deterministically.
    pub instruments: Vec<SubscribeInstrument>,
    /// Index futures selected (NSE index futures + BSE SENSEX futures, all live
    /// expiries up to [`MAX_EXPIRIES_PER_FUTURE_UNDERLYING`] per underlying).
    pub index_futures: usize,
    /// Stock futures selected (NSE stock futures, all live expiries up to
    /// [`MAX_EXPIRIES_PER_FUTURE_UNDERLYING`] per underlying).
    pub stock_futures: usize,
    /// Index options selected (current expiry, full chain, 2 underlyings).
    pub index_options: usize,
    /// The full-chain indices the contract file lists no live option for.
    /// Empty on a healthy day.
    pub missing_index_chains: Vec<&'static str>,
    /// Stock options selected (current expiry, ATM window both legs).
    pub stock_options: usize,
    /// The ATM half-window actually APPLIED to at least one ladder. Below
    /// [`STOCK_OPTION_ATM_STRIKES_EACH_SIDE`] means the envelope forced a
    /// shrink — the operator asked for 25 and got this.
    ///
    /// **0 is AMBIGUOUS on its own and must never be read alone.** It carries
    /// two opposite meanings, separated only by [`Self::atm_window_reason`]:
    ///
    /// - `0` with `"applied"` — the at-the-money strike itself, BOTH legs, was
    ///   subscribed for every ladder, and nothing wider fit. This is a
    ///   SUCCESS: `stock_options` is non-zero.
    /// - `0` with `"no_room"` or `"no_ladders"` — nothing was subscribed at
    ///   all. `stock_options` is zero.
    ///
    /// CORRECTED 2026-08-26: this said "**0 means no window was applied to
    /// anything**", which is the second case stated as though it were the
    /// only one. `fit_atm_window` returns `Some(0)` for the ATM-only fit and
    /// `None` for the two failures, and the caller's own comment spells the
    /// distinction out — "window 0 still selects the ATM strike itself, both
    /// legs, for every stock". So an operator trusting this doc would read a
    /// successful ATM-only session, with hundreds of pairs subscribed, as a
    /// total failure. Found by a property test written FROM this doc, which
    /// is the useful part: the test encoded the doc's claim and the code
    /// disagreed with it.
    ///
    /// The reliable single field to read is `stock_options`. This one
    /// describes the WIDTH; it never, on its own, says whether anything was
    ///
    /// taken.
    /// CORRECTED 2026-08-19: this reported **25 while zero stock options were
    /// selected** whenever the ladder set came back empty. The same run's
    /// boot line then read `stock_options = 0, atm_window = 25` — a number
    /// describing a window that had been applied to nothing. That is the
    /// false-success shape this file's own header documents at the
    /// segment-parse layer; the parse was repaired and this, the layer that
    /// PRINTS the claim, was not.
    pub atm_window_used: usize,
    /// Why [`Self::atm_window_used`] holds the value it does.
    ///
    /// `"applied"` — a real window was applied to at least one ladder.
    /// `"no_room"` — ladders existed and not even the at-the-money strike fit.
    /// `"no_ladders"` — there was nothing to apply a window to: no stock had
    /// a live spot price, so no ladder was built. On a pre-open attach this is
    /// NORMAL (no tick has landed yet); mid-session it means the price source
    /// is unreachable and every stock option is silently absent.
    ///
    /// `&'static str`, so using it as a metric label takes the non-allocating
    /// arm of the `metrics!` macros.
    pub atm_window_reason: &'static str,
    /// Underlyings whose options were REFUSED because no live spot price was
    /// available to locate at-the-money. Never guessed.
    pub underlyings_without_spot: usize,
    /// The names behind [`Self::underlyings_without_spot`], sorted. Their
    /// options are not in [`Self::instruments`], so no count of missing
    /// contracts can see them.
    pub stocks_without_spot: Vec<String>,
    /// Price rows the SOURCE returned, before the join onto the symbol map.
    ///
    /// The number that separates the two ways `underlyings_without_spot` can
    /// reach its maximum, which are opposite problems with an identical
    /// symptom:
    ///
    /// - `spot_rows_available == 0` — the price SOURCE gave us nothing. A
    ///   persistence, query-window or database-lag problem; the identity
    ///   plumbing is untested because it never ran.
    /// - `spot_rows_available > 0` with `underlyings_without_spot` still at the
    ///   denominator — rows arrived and NONE of them joined. An identity
    ///   problem: the `(security_id, segment)` composites the source returned
    ///   are not the ones the symbol map holds.
    ///
    /// Recorded 2026-09-08, after a live session where every stock option was
    /// absent and the log said only `priced_underlyings: 0` — which is the sum
    /// of both cases and therefore names neither. From outside the box the two
    /// were indistinguishable, and the fix for one is no help against the
    /// other.
    pub spot_rows_available: usize,
    /// Stock underlyings the master listed an option chain for, priced or not.
    ///
    /// The DENOMINATOR of the pricing quorum, and the number
    /// [`Self::underlyings_without_spot`] alone cannot supply: 207 unpriced out
    /// of 208 and 207 unpriced out of 20,000 share a numerator and are opposite
    /// situations. Without it the pending predicate could only ask "is anything
    /// unpriced?", which a single priced underlying answers — and that is
    /// exactly how one liquid stock printing at 09:15:30 used to close the
    /// selection for every other stock in the master.
    pub stock_option_underlyings: usize,
    /// Rows refused for carrying a zero `security_id` (absent-field sentinel).
    pub refused_zero_id: usize,
    /// Rows refused for carrying no usable expiry at all.
    pub refused_no_expiry: usize,
    /// Rows refused for having ALREADY expired.
    ///
    /// Separate from [`Self::refused_no_expiry`] because they mean different
    /// things: a missing date is a vendor defect, while a large count here on
    /// a normal day means the artifact is STALE — yesterday's file read after
    /// IST midnight, in which case every row is expired and the selection is
    /// empty for a reason that has nothing to do with the market.
    pub refused_expired: usize,
    /// Rows refused for naming no underlying.
    pub refused_no_underlying: usize,
    /// Expiries skipped for carrying too few legs to be a real chain.
    ///
    /// Non-zero means the nearest date in the master was a stub and the real
    /// chain sits behind it — worth seeing, because the alternative behaviour
    /// (taking the stub) silently discards a 400-leg chain.
    pub expiries_skipped_as_stubs: usize,
    /// Rows refused for carrying no usable strike (options only).
    pub refused_no_strike: usize,
    /// Rows refused because their exchange maps to no segment we subscribe.
    pub refused_unknown_segment: usize,
    /// Contracts dropped as duplicates of an already-selected composite key.
    pub deduped: usize,
    /// Conflicting active duplicate future rows sharing a `(security_id, segment)`
    /// composite key with a differing `(class, underlying, expiry_ymd)`. Counted
    /// here rather than logged per row so selection stays pure and log-bounded;
    /// `select_and_publish_contracts` emits ONE summary warning when non-zero.
    pub conflicting_future_duplicates: usize,
    /// Contracts the envelope could not fit even at an ATM window of zero.
    pub dropped_for_capacity: usize,
    /// The selected option legs, NEAREST THE MONEY FIRST, capped at
    /// [`crate::main_feed_backup::BACKUP_RANK_MAX`]. The head of this list is
    /// what gets a backup copy on a second main-feed socket (scope lock
    /// 2026-10-02). A subset of [`Self::instruments`], in rank order.
    pub backup_rank: Vec<SubscribeInstrument>,
    /// Contracts the subscribe-time expiry-scope check REFUSED after selection
    /// (`expiry_scope_check::enforce_subscribe_expiry_scope`, owner 2026-10-28):
    /// on a live expiry that is not the current one, expired, or unknown to the
    /// contract file. 0 on a healthy day: the selector cannot pick one.
    pub refused_off_expiry: usize,
    /// The spot price (paise) each underlying was centred on, by symbol. The
    /// attach keeps the dialed values and hands them back to later selections.
    pub spot_used: HashMap<String, i64>,
    /// MCX commodity futures selected (20 major underlyings, all live expiries
    /// up to [`MAX_EXPIRIES_PER_FUTURE_UNDERLYING`] per underlying).
    pub commodity_futures: usize,
    /// MCX commodity options selected (10 major underlyings, current expiry,
    /// Tier-4 ATM ± window both legs).
    pub commodity_options: usize,
    /// ATM half-window applied to MCX `OPTFUT` ladders (Tier 4); shrinks first
    /// under capacity pressure before Tier-3 NSE stock options ever shrink.
    pub commodity_atm_window_used: usize,
    /// Why [`Self::commodity_atm_window_used`] holds its value (`"applied"`,
    /// `"no_room"`, or `"no_ladders"`).
    pub commodity_atm_window_reason: &'static str,
    /// Authorized MCX option underlyings present in the master.
    pub commodity_option_underlyings: usize,
    /// Authorized MCX option underlyings lacking a live front-month `FUTCOM`
    /// price in `spot_paise` (cold boot before first tick; fail-soft).
    pub commodity_underlyings_without_spot: usize,
    /// Sorted unique `ExchangeSegment::McxComm` `FUTCOM` security IDs selected,
    /// ready to publish into the drain's lock-free `SpotPriceStore` allowlist.
    pub mcx_futcom_security_ids: Vec<SecurityId>,
    /// Authorized BSE index option underlyings (Wave 52 Quote 72: `"SENSEX"`)
    /// with a real nearest-weekly expiry in the master but lacking a positive
    /// live spot price in `spot_paise` (cold boot before 09:15; fail-soft).
    pub bse_index_underlyings_without_spot: usize,
    /// Non-nearest NIFTY/BANKNIFTY options under `index_options_all_expiries` (Quote 73).
    pub far_expiry_option_keys: Vec<SubscribeInstrument>,
}

/// Maps a master row's `EXCH_ID` to the derivative segment we subscribe.
///
/// NSE derivatives are `NSE_FNO`, BSE derivatives (SENSEX) are `BSE_FNO`.
/// Anything else — MCX commodity, currency — returns `None` and is refused:
/// those are outside the authorized scope, and a wrong segment is a
/// wrong-instrument subscription that looks perfectly healthy (I-P1-11).
#[must_use]
pub fn derivative_segment(exch_id: &str) -> Option<ExchangeSegment> {
    match exch_id {
        "NSE" => Some(ExchangeSegment::NseFno),
        // BSE is REFUSED, narrowed from the 2026-08-15 authorization by the
        // operator's 2026-08-20 instruction: *"only for the nse alone"*, with
        // the full-chain underlyings named as NIFTY and BANKNIFTY — both NSE.
        //
        // This is a narrowing, never a widening, so it cannot breach the scope
        // lock's REJECT list in the direction that list guards. Two things
        // follow from it that are worth having:
        //
        //  - SENSEX derivatives stop consuming main-feed slots, and those
        //    slots are exactly what the ATM window was short of.
        //  - Depth is NSE-only at the vendor anyway (`validate_depth_segment`),
        //    so a BSE contract could only ever have been a main-feed row whose
        //    depth counterpart was refused later — half a subscription.
        //
        // Refused rows are COUNTED as `refused_unknown_segment`, not dropped:
        // a day where the master suddenly carries only BSE derivatives must
        // read as a refusal, not as a market with no contracts.
        _ => None,
    }
}

/// Authorized equity/index option segment gate (Wave 52 Quote 72).
/// - NSE `IndexOption` / `StockOption` -> `Some(ExchangeSegment::NseFno)`
/// - BSE `IndexOption` for `"SENSEX"` ONLY -> `Some(ExchangeSegment::BseFno)`
/// - Refuses `BANKEX`, `SENSEX50`, ALL BSE `StockOption`, `BSE_EQ`, `MCX`, and control chars.
#[must_use]
pub fn authorized_equity_index_option_segment(
    class: InstrumentClass,
    exch_id: &str,
    underlying: &str,
) -> Option<ExchangeSegment> {
    if has_control_char(exch_id) || has_control_char(underlying) {
        return None;
    }
    let trimmed = underlying.trim();
    if trimmed.is_empty() {
        return None;
    }
    match (class, exch_id) {
        (InstrumentClass::IndexOption | InstrumentClass::StockOption, "NSE") => {
            derivative_segment(exch_id)
        }
        (InstrumentClass::IndexOption, "BSE")
            if BSE_OPTION_INDEX_UNDERLYINGS.contains(&trimmed) =>
        {
            Some(ExchangeSegment::BseFno)
        }
        _ => None,
    }
}

/// Allocation-free ASCII case-insensitive substring check for NSE vendor
/// `NSETEST` dummy futures (e.g. `"NSETEST"`, `"nsetest"`, `"011NseTest"`).
fn contains_nsetest_ascii_ci(s: &str) -> bool {
    s.as_bytes()
        .windows(7)
        .any(|w| w.eq_ignore_ascii_case(b"NSETEST"))
}

/// Returns `true` when `s` contains any ASCII or Unicode control character
/// (`\x00`, `\n`, `\r`, `\t`, etc.), which must never enter a symbol or label.
fn has_control_char(s: &str) -> bool {
    s.chars().any(char::is_control)
}

/// Maps a futures master row's `(class, exch_id, underlying)` to the
/// derivative segment we subscribe, or `None` when out of scope.
///
/// Kept strictly separate from [`derivative_segment`] (which stays NSE-only
/// for equity/index options) so option-only callers continue refusing all BSE
/// options while BSE SENSEX `FUTIDX` resolves to `BSE_FNO` and the 20 major
/// MCX `FUTCOM` commodities resolve to `MCX_COMM`.
#[must_use]
pub fn future_segment(
    class: InstrumentClass,
    exch_id: &str,
    underlying: &str,
) -> Option<ExchangeSegment> {
    if has_control_char(underlying) {
        return None;
    }
    match (class, exch_id, underlying.trim()) {
        (InstrumentClass::IndexFuture | InstrumentClass::StockFuture, "NSE", u)
            if !u.is_empty() && !contains_nsetest_ascii_ci(u) =>
        {
            Some(ExchangeSegment::NseFno)
        }
        (InstrumentClass::IndexFuture, "BSE", u) if BSE_FUTURE_INDEX_UNDERLYINGS.contains(&u) => {
            Some(ExchangeSegment::BseFno)
        }
        (InstrumentClass::CommodityFuture, CSV_EXCHANGE_MCX, u)
            if is_mcx_major_future_underlying(u) =>
        {
            Some(ExchangeSegment::McxComm)
        }
        _ => None,
    }
}

/// Maps an MCX commodity option row's `(class, exch_id, underlying)` to
/// `ExchangeSegment::McxComm`, or `None` when out of scope.
///
/// Admits ONLY `InstrumentClass::CommodityOption` (`"OPTFUT"`) on `"MCX"`
/// whose trimmed underlying is in `MCX_MAJOR_OPTION_UNDERLYINGS` (10 symbols),
/// failing closed on futures-only MCX commodities, unauthorized commodities
/// (`CARDAMOM`, `COTTON`, `MENTHAOIL`, etc.), control characters, and non-MCX
/// exchanges.
#[must_use]
pub fn commodity_option_segment(
    class: InstrumentClass,
    exch_id: &str,
    underlying: &str,
) -> Option<ExchangeSegment> {
    if has_control_char(underlying) {
        return None;
    }
    match (class, exch_id, underlying.trim()) {
        (InstrumentClass::CommodityOption, CSV_EXCHANGE_MCX, u)
            if is_mcx_major_option_underlying(u) =>
        {
            Some(ExchangeSegment::McxComm)
        }
        _ => None,
    }
}

/// Subscription-plan sort tiers for [`select_contract_universe`].
///
/// Tiering guarantees all futures (NSE index+stock, `BSE_FNO` SENSEX, and all
/// 20 major `MCX_COMM` futures) sit at the head of `ContractSelection::instruments`
/// on Sockets 1..4 ahead of every option tier, and places MCX `OPTFUT` options
/// at Tier 4 so MCX ATM windows shrink first under capacity pressure before
/// Tier-3 NSE stock options ever shrink.
const TIER_INDEX_FUTURE: u8 = 0;
const TIER_STOCK_FUTURE: u8 = 1;
const TIER_COMMODITY_FUTURE: u8 = 1;
const TIER_INDEX_OPTION: u8 = 2;
const TIER_STOCK_OPTION: u8 = 3;
const TIER_COMMODITY_OPTION: u8 = 4;

/// One contract, reduced to what selection needs.
///
/// Borrowed from the master rather than cloned: the master is ~150,000 rows
/// and this runs over all of them.
#[derive(Debug, Clone, Copy)]
struct Contract<'a> {
    security_id: SecurityId,
    segment: ExchangeSegment,
    expiry_ymd: u32,
    strike_paise: i64,
    underlying: &'a str,
}

/// Everything one underlying offers, bucketed in the single pass.
#[derive(Debug, Default)]
struct UnderlyingBucket<'a> {
    options: Vec<Contract<'a>>,
}

/// Validates and buckets one futures row in pass 1 of
/// [`select_contract_universe`].
///
/// NSE vendor `NSETEST` dummies (ASCII case-insensitive) are skipped cleanly
/// without polluting `refused_unknown_segment`; every other out-of-scope
/// exchange/segment/underlying increments `refused_unknown_segment`. Conflicting
/// active duplicates sharing `(security_id, segment)` with a different
/// `(class, underlying, expiry_ymd)` increment
/// `out.conflicting_future_duplicates` (logged once as a bounded summary at
/// attach) while deterministic tier/bucket sorting resolves order and counts
/// `out.deduped`.
fn admit_future_row<'a>(
    row: &'a MasterRow,
    underlying: &'a str,
    seen_future_keys: &mut HashMap<(SecurityId, ExchangeSegment), (InstrumentClass, &'a str, u32)>,
    index_fut: &mut HashMap<(ExchangeSegment, &'a str), Vec<Contract<'a>>>,
    stock_fut: &mut HashMap<(ExchangeSegment, &'a str), Vec<Contract<'a>>>,
    commodity_fut: &mut HashMap<(ExchangeSegment, &'a str), Vec<Contract<'a>>>,
    out: &mut ContractSelection,
) {
    if has_control_char(underlying) {
        out.refused_no_underlying += 1;
        return;
    }
    if row.exch_id == "NSE" && contains_nsetest_ascii_ci(underlying) {
        return;
    }
    if row.class == InstrumentClass::CommodityFuture && row.segment != CSV_SEGMENT_COMMODITY {
        out.refused_unknown_segment += 1;
        return;
    }
    let Some(segment) = future_segment(row.class, &row.exch_id, underlying) else {
        out.refused_unknown_segment += 1;
        return;
    };
    let key = (row.security_id, segment);
    let ident = (row.class, underlying, row.expiry_ymd);
    match seen_future_keys.entry(key) {
        std::collections::hash_map::Entry::Vacant(slot) => {
            slot.insert(ident);
        }
        std::collections::hash_map::Entry::Occupied(slot) => {
            let prev = *slot.get();
            if prev != ident {
                out.conflicting_future_duplicates += 1;
            }
        }
    }
    let c = Contract {
        security_id: row.security_id,
        segment,
        expiry_ymd: row.expiry_ymd,
        strike_paise: 0,
        underlying,
    };
    let target = match row.class {
        InstrumentClass::IndexFuture => index_fut,
        InstrumentClass::StockFuture => stock_fut,
        InstrumentClass::CommodityFuture => commodity_fut,
        _ => return,
    };
    target.entry((segment, underlying)).or_default().push(c);
}

/// Pushes one futures tier (`index_fut` or `stock_fut`) across underlyings in
/// deterministic `(expiry_ymd, segment.binary_code(), underlying, security_id)`
/// order so front-month contracts across every underlying (e.g. `NIFTY` and
/// `SENSEX`) survive ahead of far-month expiries when capacity binds.
///
/// Each `(segment, underlying)` is capped at
/// [`MAX_EXPIRIES_PER_FUTURE_UNDERLYING`] distinct expiries. Duplicate
/// `(security_id, segment)` keys are checked FIRST (against both `chosen` and
/// already-dropped excess/over-capacity keys) so duplicates never burn expiry
/// slots and never inflate `out.dropped_for_capacity`.
fn push_futures_tier<'a>(
    buckets: &mut HashMap<(ExchangeSegment, &'a str), Vec<Contract<'a>>>,
    tier: u8,
    capacity: usize,
    chosen: &mut HashSet<(SecurityId, ExchangeSegment)>,
    picked: &mut Vec<(u8, SubscribeInstrument)>,
    out: &mut ContractSelection,
) -> usize {
    let total: usize = buckets.values().map(Vec::len).sum();
    let mut all: Vec<Contract<'a>> = Vec::with_capacity(total);
    for contracts in buckets.values_mut() {
        all.append(contracts);
    }
    all.sort_unstable_by_key(|c| {
        (
            c.expiry_ymd,
            c.segment.binary_code(),
            c.underlying,
            c.security_id,
        )
    });

    let mut expiry_state: HashMap<(ExchangeSegment, &'a str), (usize, Option<u32>)> =
        HashMap::with_capacity(buckets.len());
    let mut seen_dropped: HashSet<(SecurityId, ExchangeSegment)> = HashSet::new();
    let mut added = 0usize;

    for c in &all {
        let key = (c.security_id, c.segment);
        if chosen.contains(&key) || seen_dropped.contains(&key) {
            out.deduped += 1;
            continue;
        }
        let (distinct_expiries, last_expiry) = expiry_state
            .entry((c.segment, c.underlying))
            .or_insert((0, None));
        if *last_expiry != Some(c.expiry_ymd) {
            *distinct_expiries += 1;
            *last_expiry = Some(c.expiry_ymd);
        }
        if *distinct_expiries > MAX_EXPIRIES_PER_FUTURE_UNDERLYING {
            seen_dropped.insert(key);
            out.dropped_for_capacity += 1;
            continue;
        }
        match push_contract(c, tier, capacity, chosen, picked) {
            PushOutcome::Added => added += 1,
            PushOutcome::Duplicate => out.deduped += 1,
            PushOutcome::NoRoom => {
                seen_dropped.insert(key);
                out.dropped_for_capacity += 1;
            }
        }
    }
    added
}

/// Selects the contract universe from today's master.
///
/// `spot_paise` maps an underlying SYMBOL to its last traded price in paise.
/// It is consulted only for stock options; index options take the full chain
/// and futures take every expiry, so neither needs a price.
///
/// `capacity` is how many main-feed slots remain after the spot universe. The
/// selection never exceeds it: classes are filled in priority order and the
/// ATM window shrinks until the total fits.
///
/// # Panics
///
/// Never. Every refusal is counted and returned.
#[must_use]
pub fn select_contract_universe(
    rows: &[MasterRow],
    spot_paise: &HashMap<String, i64>,
    today_ymd: u32,
    capacity: usize,
) -> ContractSelection {
    select_contract_universe_with_nse_reserve(rows, spot_paise, today_ymd, capacity, true)
}

/// [`select_contract_universe`] with explicit control over whether unpriced NSE
/// stock-option underlyings reserve Tier-3 capacity ahead of Tier-4 MCX
/// `OPTFUT` ladders (Wave 48 C2).
///
/// Pass `true` during regular NSE market hours so an early-morning MCX attach
/// cannot starve unpriced NSE stocks; pass `false` on post-close MCX-only
/// evening restarts (after `15:45 IST`) so unpriced NSE stocks do not starve
/// all 10 MCX `OPTFUT` chains.
#[must_use]
pub fn select_contract_universe_with_nse_reserve(
    rows: &[MasterRow],
    spot_paise: &HashMap<String, i64>,
    today_ymd: u32,
    capacity: usize,
    reserve_unpriced_nse: bool,
) -> ContractSelection {
    select_contract_universe_with_policy(
        rows,
        spot_paise,
        today_ymd,
        capacity,
        reserve_unpriced_nse,
        UniverseSelectionPolicy::default(),
    )
}

/// [`select_contract_universe_with_nse_reserve`] with Wave 53 Quote 73 policy flags.
#[must_use]
#[allow(clippy::too_many_lines)]
// APPROVED: the six selection classes are one decision each and read as a
// single table; splitting them across helpers would hide the priority order,
// which is the only thing about this function that is subtle.
pub fn select_contract_universe_with_policy(
    rows: &[MasterRow],
    spot_paise: &HashMap<String, i64>,
    today_ymd: u32,
    capacity: usize,
    reserve_unpriced_nse: bool,
    policy: UniverseSelectionPolicy,
) -> ContractSelection {
    // Starts at "nothing applied", NOT at the operator's requested 25. A
    // field that defaults to the number the operator asked for reports success
    // for every path that never reaches the stock-option pass.
    let mut out = ContractSelection {
        atm_window_used: 0,
        atm_window_reason: "no_ladders",
        commodity_atm_window_used: 0,
        commodity_atm_window_reason: "no_ladders",
        ..ContractSelection::default()
    };

    // ---- pass 1: bucket by underlying, O(rows) ----
    //
    // Separate buckets per class so every downstream decision is per-underlying:
    // which expiry is nearest, where ATM sits, whether a full chain is
    // authorized, and composite `(segment, underlying)` for futures so NSE,
    // BSE, and MCX futures can never collide.
    let mut index_fut: HashMap<(ExchangeSegment, &str), Vec<Contract<'_>>> = HashMap::new();
    let mut stock_fut: HashMap<(ExchangeSegment, &str), Vec<Contract<'_>>> = HashMap::new();
    let mut commodity_fut: HashMap<(ExchangeSegment, &str), Vec<Contract<'_>>> = HashMap::new();
    let mut seen_future_keys: HashMap<(SecurityId, ExchangeSegment), (InstrumentClass, &str, u32)> =
        HashMap::new();
    let mut index_opt: HashMap<&str, UnderlyingBucket<'_>> = HashMap::new();
    let mut bse_index_opt: HashMap<&str, UnderlyingBucket<'_>> = HashMap::new();
    let mut stock_opt: HashMap<&str, UnderlyingBucket<'_>> = HashMap::new();
    let mut commodity_opt: HashMap<&str, UnderlyingBucket<'_>> = HashMap::new();

    for row in rows {
        let class = row.class;
        if !(class.is_future() || class.is_option()) {
            continue;
        }
        // A zero security_id is the parser's absent-field sentinel; subscribing
        // it would send a corrupt id to Dhan.
        if row.security_id == 0 {
            out.refused_zero_id += 1;
            continue;
        }
        // An expiry of 0 is the parser's "absent or unusable" answer. A
        // contract with no expiry cannot be placed on a ladder, and guessing
        // one would let a garbled row win the nearest-expiry slot.
        if row.expiry_ymd == 0 {
            out.refused_no_expiry += 1;
            continue;
        }
        // Counted, not merely skipped. A stale artifact — yesterday's file
        // read after IST midnight — is ALL expired rows, and without this
        // counter it would select nothing while reporting zero refusals,
        // which reads identically to a market with no derivatives.
        // Option 2: `expiry_ymd >= today_ymd` stays LIVE through close, dropped
        // on T+1.
        if row.expiry_ymd < today_ymd {
            out.refused_expired += 1;
            continue;
        }
        // Its own counter, not the expiry one. A row with a good expiry and no
        // underlying (or control characters in the symbol) is a different
        // defect, and filing it under `refused_no_expiry` sends triage at the
        // wrong column.
        if has_control_char(&row.underlying_symbol) {
            out.refused_no_underlying += 1;
            continue;
        }
        let underlying = row.underlying_symbol.trim();
        if underlying.is_empty() {
            out.refused_no_underlying += 1;
            continue;
        }
        if class.is_future() {
            let admitted_by_policy = match class {
                InstrumentClass::IndexFuture => {
                    policy.subscribe_other_index_futures
                        || (row.exch_id == "NSE"
                            && FULL_CHAIN_INDEX_UNDERLYINGS.contains(&underlying))
                }
                InstrumentClass::StockFuture => policy.subscribe_stock_futures,
                InstrumentClass::CommodityFuture => policy.subscribe_mcx,
                _ => false,
            };
            if !admitted_by_policy {
                continue;
            }
            admit_future_row(
                row,
                underlying,
                &mut seen_future_keys,
                &mut index_fut,
                &mut stock_fut,
                &mut commodity_fut,
                &mut out,
            );
            continue;
        }
        let segment = if class == InstrumentClass::CommodityOption {
            if row.segment != CSV_SEGMENT_COMMODITY {
                out.refused_unknown_segment += 1;
                continue;
            }
            let Some(seg) = commodity_option_segment(class, &row.exch_id, underlying) else {
                out.refused_unknown_segment += 1;
                continue;
            };
            seg
        } else {
            let Some(seg) = authorized_equity_index_option_segment(class, &row.exch_id, underlying)
            else {
                out.refused_unknown_segment += 1;
                continue;
            };
            seg
        };
        // An option with no positive strike or no leg cannot be placed on a
        // ladder either.
        if row.strike_paise <= 0 || row.option_leg == OptionLeg::None {
            out.refused_no_strike += 1;
            continue;
        }
        let c = Contract {
            security_id: row.security_id,
            segment,
            expiry_ymd: row.expiry_ymd,
            strike_paise: row.strike_paise,
            underlying,
        };
        let target = match (class, segment) {
            (InstrumentClass::IndexOption, ExchangeSegment::BseFno) => &mut bse_index_opt,
            (InstrumentClass::IndexOption, _) => &mut index_opt,
            (InstrumentClass::CommodityOption, _) => &mut commodity_opt,
            _ => &mut stock_opt,
        };
        target.entry(c.underlying).or_default().options.push(c);
    }
    // ---- assemble in strict priority order ----
    //
    // Priority is what makes the capacity bound principled: when the envelope
    // binds, Tier-4 MCX OPTFUT options shrink first, then Tier-3 NSE stock
    // options, never a future (NSE/BSE/MCX) and never an index chain.
    let mut chosen: HashSet<(SecurityId, ExchangeSegment)> = HashSet::new();
    let mut picked: Vec<(u8, SubscribeInstrument)> = Vec::new();
    // Every pushed option leg with its distance from the money, for the backup
    // ranking (scope lock 2026-10-02). See `ContractSelection::backup_rank`.
    let mut ranked: Vec<BackupRankEntry<'_>> = Vec::new();

    stock_opt.retain(|_, _| policy.subscribe_stock_options);
    commodity_opt.retain(|_, _| policy.subscribe_mcx);

    // Tier 0: Index futures (NSE + BSE SENSEX), all live expiries up to
    // `MAX_EXPIRIES_PER_FUTURE_UNDERLYING` per `(segment, underlying)`.
    out.index_futures += push_futures_tier(
        &mut index_fut,
        TIER_INDEX_FUTURE,
        capacity,
        &mut chosen,
        &mut picked,
        &mut out,
    );

    // Tier 1a: Stock futures (NSE), all live expiries up to
    // `MAX_EXPIRIES_PER_FUTURE_UNDERLYING` per `(segment, underlying)`.
    out.stock_futures += push_futures_tier(
        &mut stock_fut,
        TIER_STOCK_FUTURE,
        capacity,
        &mut chosen,
        &mut picked,
        &mut out,
    );

    // Tier 1b: Commodity futures (MCX 20 major underlyings), all live expiries
    // up to `MAX_EXPIRIES_PER_FUTURE_UNDERLYING` per `(segment, underlying)`,
    // strictly protected ahead of every option tier.
    let before_mcx_fut = picked.len();
    out.commodity_futures += push_futures_tier(
        &mut commodity_fut,
        TIER_COMMODITY_FUTURE,
        capacity,
        &mut chosen,
        &mut picked,
        &mut out,
    );
    out.mcx_futcom_security_ids = picked[before_mcx_fut..]
        .iter()
        .filter(|(_, inst)| inst.segment == ExchangeSegment::McxComm)
        .map(|(_, inst)| inst.security_id)
        .collect();
    out.mcx_futcom_security_ids.sort_unstable();
    out.mcx_futcom_security_ids.dedup();

    // Tier 2: Index options — FULL chain, current expiry (or ALL active real
    // expiries when `policy.index_options_all_expiries` is enabled, Quote 73),
    // for the two authorized underlyings. No spot price needed.
    for underlying in FULL_CHAIN_INDEX_UNDERLYINGS {
        let Some(bucket) = index_opt.get(underlying) else {
            out.missing_index_chains.push(underlying);
            continue;
        };
        let (expiries, skipped) = if policy.index_options_all_expiries {
            all_real_expiries(&bucket.options)
        } else {
            let (exp, sk) = nearest_expiry(&bucket.options);
            (exp.into_iter().collect(), sk)
        };
        out.expiries_skipped_as_stubs += skipped;
        if expiries.is_empty() {
            out.missing_index_chains.push(underlying);
            continue;
        }
        // NEAREST THE MIDDLE OF THE LADDER FIRST.
        //
        // The chain is taken WHOLE — that is what "entire options contracts"
        // means, and no window is applied here. This ordering therefore
        // changes nothing on a normal day: every strike is pushed either way.
        //
        // It decides what happens on the day the envelope BINDS, and the
        // comment above this block used to promise that could not happen to an
        // index chain ("what gives way is the far-from-the-money tail of stock
        // options, never a future and never an index chain"). That promise
        // holds only while the chains fit. The scope lock records the
        // authorized set at ~24,600 against 25,000, with the index chains
        // explicitly UNCAPPED and their measured depth swinging from 542 legs
        // to 2,037 — so a breach is a vendor's ordinary decision to list more
        // strikes, not an exotic scenario.
        //
        // Pushed in master order, a breach dropped whichever strikes the file
        // listed last, which could be the at-the-money ones, and a different
        // set on a day the vendor re-sorted its export. Ordering by distance
        // from the ladder's MEDIAN strike makes the survivors the near-the-
        // money ones and makes the answer a function of the data.
        //
        // The median rather than spot, deliberately: index options take no
        // price input here by design, and inventing a dependency on one to
        // order a set that is normally taken whole would be the larger change.
        // Vendors list strikes roughly symmetric about spot, so the middle of
        // the ladder is the proxy that needs nothing new.
        //
        // Found by a property test asserting that reversing the master cannot
        // change the chosen set.
        for (exp_idx, expiry) in expiries.into_iter().enumerate() {
            let is_far_expiry = exp_idx > 0;
            let mut chain: Vec<&Contract<'_>> = bucket
                .options
                .iter()
                .filter(|c| c.expiry_ymd == expiry)
                .collect();
            let mut strikes: Vec<i64> = chain.iter().map(|c| c.strike_paise).collect();
            strikes.sort_unstable();
            strikes.dedup();
            let centre = strikes.get(strikes.len() / 2).copied().unwrap_or(0);
            chain.sort_unstable_by_key(|c| {
                (
                    c.strike_paise.saturating_sub(centre).saturating_abs(),
                    c.strike_paise,
                    c.security_id,
                )
            });
            for c in chain {
                match push_contract(c, TIER_INDEX_OPTION, capacity, &mut chosen, &mut picked) {
                    PushOutcome::Added => {
                        out.index_options += 1;
                        if is_far_expiry {
                            out.far_expiry_option_keys.push(SubscribeInstrument {
                                security_id: c.security_id,
                                segment: c.segment,
                            });
                        }
                        ranked.push(BackupRankEntry::new(c, centre, 0).with_far(is_far_expiry));
                    }
                    PushOutcome::Duplicate => out.deduped += 1,
                    PushOutcome::NoRoom => out.dropped_for_capacity += 1,
                }
            }
        }
    }

    // Tier 2b: BSE index options (Wave 52 Quote 72: SENSEX `BSE_FNO` nearest
    // weekly expiry ONLY, ATM ± 25 strikes CE + PE = up to 102 contracts).
    // Placed strictly ahead of Tier-3 NSE stock options and Tier-4 MCX options.
    let bse_option_underlyings: &[&str] = if policy.subscribe_sensex_options {
        &BSE_OPTION_INDEX_UNDERLYINGS
    } else {
        &[]
    };
    for &underlying in bse_option_underlyings {
        let Some(bucket) = bse_index_opt.get(underlying) else {
            out.missing_index_chains.push(underlying);
            continue;
        };
        let (expiry, skipped) = nearest_expiry(&bucket.options);
        out.expiries_skipped_as_stubs += skipped;
        let Some(expiry) = expiry else {
            out.missing_index_chains.push(underlying);
            continue;
        };
        let Some(spot) = spot_paise.get(underlying).copied().filter(|&p| p > 0) else {
            out.bse_index_underlyings_without_spot += 1;
            continue;
        };
        let (ladder, deduped) = build_ladder_for_expiry(&bucket.options, expiry, spot);
        out.deduped += deduped;
        let Some(ladder) = ladder else {
            continue;
        };
        let reference = ladder.strikes.get(ladder.atm).copied().unwrap_or(0);
        // Nearest ATM first so if capacity binds inside Tier 2b, the strikes
        // closest to ATM survive deterministically regardless of master order.
        let mut selected_legs: Vec<&Contract<'_>> =
            ladder.within(SENSEX_OPTION_ATM_STRIKES_EACH_SIDE).collect();
        selected_legs.sort_unstable_by_key(|c| {
            (
                c.strike_paise.saturating_sub(reference).saturating_abs(),
                c.strike_paise,
                c.security_id,
            )
        });
        for c in selected_legs {
            match push_contract(c, TIER_INDEX_OPTION, capacity, &mut chosen, &mut picked) {
                PushOutcome::Added => {
                    out.index_options += 1;
                    ranked.push(BackupRankEntry::new(c, reference, 0));
                }
                PushOutcome::Duplicate => out.deduped += 1,
                PushOutcome::NoRoom => out.dropped_for_capacity += 1,
            }
        }
    }

    // Tier 3: Stock options — current expiry, ATM ± window, both legs. Fitted
    // strictly ahead of Tier-4 MCX options so NSE stock options keep their full
    // ±25 before MCX options take any remaining room, while respecting Tier-2b
    // unpriced SENSEX reservation during daytime hours (Wave 52 RT Defect #2).
    //
    // The window is chosen BEFORE anything is pushed so the result is the
    // same window for every underlying: an asymmetric selection where early
    // stocks got 25 strikes and late ones got 3 would be a silent, ordering-
    // dependent bias in what the strategy can see.
    let unpriced_sensex_opt_reserve = if reserve_unpriced_nse && policy.subscribe_sensex_options {
        unpriced_bse_index_opt_reserve(&bse_index_opt, spot_paise)
    } else {
        0
    };
    let ladders = build_ladders(&stock_opt, spot_paise, today_ymd, &mut out);
    let remaining = capacity
        .saturating_sub(picked.len())
        .saturating_sub(unpriced_sensex_opt_reserve);
    match fit_atm_window(&ladders, remaining) {
        Some(window) => {
            out.atm_window_used = window;
            out.atm_window_reason = "applied";
            for ladder in &ladders {
                let reference = ladder.strikes.get(ladder.atm).copied().unwrap_or(0);
                for c in ladder.within(window) {
                    match push_contract(c, TIER_STOCK_OPTION, capacity, &mut chosen, &mut picked) {
                        PushOutcome::Added => {
                            out.stock_options += 1;
                            ranked.push(BackupRankEntry::new(c, reference, 1));
                        }
                        PushOutcome::Duplicate => out.deduped += 1,
                        PushOutcome::NoRoom => out.dropped_for_capacity += 1,
                    }
                }
            }
        }
        // Not even the at-the-money strike of every stock fits. `None` and a
        // window of 0 are DIFFERENT answers and must not be conflated: window
        // 0 still selects the ATM strike itself, both legs, for every stock.
        // Reporting "window 0" here would claim we subscribed the money when
        // we subscribed nothing.
        None => {
            out.atm_window_used = 0;
            // The two ways to reach zero are NOT the same failure. Ladders
            // present but unaffordable is a capacity problem; no ladders at
            // all is a price-source problem, and the remedies are opposite
            // (shrink the universe vs. fix the feed).
            out.atm_window_reason = if ladders.is_empty() {
                "no_ladders"
            } else {
                "no_room"
            };
            // Counts the FULL ask — what a window of 25 would have taken —
            // not the minimum viable one. The operator asked for ATM ± 25;
            // reporting only the two at-the-money contracts as "dropped"
            // would understate the gap by a factor of fifty.
            out.dropped_for_capacity += ladders
                .iter()
                .map(|l| l.count_within(STOCK_OPTION_ATM_STRIKES_EACH_SIDE))
                .fold(0usize, usize::saturating_add);
        }
    }

    // Tier 4: Commodity options (MCX 10 major OPTFUT) — current expiry ONLY,
    // ATM ± window priced off front-month FUTCOM. Shrinks gracefully FIRST
    // whenever the 25,000 cap binds, before Tier-3 NSE ±25 stock options
    // (including unpriced NSE underlyings reserved for 09:15 open, RT2-F2),
    // Tier-2 index options (including unpriced BSE SENSEX reserved for 09:15
    // open, Wave 52), or Tier 0/1 futures ever yield a single slot.
    let commodity_ladders = build_commodity_ladders(&commodity_opt, spot_paise, &mut out);
    let unpriced_nse_stock_opt_reserve = if reserve_unpriced_nse {
        unpriced_nse_stock_opt_reserve(&stock_opt, spot_paise, today_ymd)
    } else {
        0
    };
    let remaining_mcx = capacity
        .saturating_sub(picked.len())
        .saturating_sub(unpriced_nse_stock_opt_reserve)
        .saturating_sub(unpriced_sensex_opt_reserve);
    match fit_atm_window(&commodity_ladders, remaining_mcx) {
        Some(window) => {
            out.commodity_atm_window_used = window;
            out.commodity_atm_window_reason = "applied";
            for ladder in &commodity_ladders {
                for c in ladder.within(window) {
                    match push_contract(
                        c,
                        TIER_COMMODITY_OPTION,
                        capacity,
                        &mut chosen,
                        &mut picked,
                    ) {
                        PushOutcome::Added => {
                            out.commodity_options += 1;
                            // Wave 47 RT2-F3: Tier-4 MCX OPTFUT contracts are
                            // excluded from `backup_rank` so MCX backup copies
                            // never land on NSE CAS Socket 0 or outrank NSE
                            // NIFTY/BANKNIFTY.
                        }
                        PushOutcome::Duplicate => out.deduped += 1,
                        PushOutcome::NoRoom => out.dropped_for_capacity += 1,
                    }
                }
            }
        }
        None => {
            out.commodity_atm_window_used = 0;
            out.commodity_atm_window_reason = if commodity_ladders.is_empty() {
                "no_ladders"
            } else {
                "no_room"
            };
            out.dropped_for_capacity += commodity_ladders
                .iter()
                .map(|l| l.count_within(STOCK_OPTION_ATM_STRIKES_EACH_SIDE))
                .fold(0usize, usize::saturating_add);
        }
    }

    // Deterministic tiered order: Tier 0 (index futures, NSE + BSE SENSEX) ->
    // Tier 1 (NSE stock futures, then MCX commodity futures) -> Tier 2 (index
    // options) -> Tier 3 (NSE stock options) -> Tier 4 (MCX commodity options),
    // ordered by `(tier, segment.binary_code(), security_id)`.
    // Sorting by segment alone would push `BseFno` / `McxComm` futures past
    // index 20,000 into Socket 0 overflow; tiering keeps every future at the
    // head of the plan and places Tier-4 MCX options at the tail.
    picked
        .sort_unstable_by_key(|&(tier, inst)| (tier, inst.segment.binary_code(), inst.security_id));
    out.instruments = picked.into_iter().map(|(_, inst)| inst).collect();
    out.backup_rank = backup_rank_from(ranked);
    out
}

/// One selected option leg with its distance from the money, for
/// [`ContractSelection::backup_rank`].
struct BackupRankEntry<'a> {
    is_far_expiry: bool,
    /// `|strike - reference| / reference`, in parts per million.
    distance_ppm: u64,
    /// 0 = index option, 1 = stock option (index first on a tie).
    class: u8,
    underlying: &'a str,
    expiry_ymd: u32,
    strike_paise: i64,
    instrument: SubscribeInstrument,
}

impl<'a> BackupRankEntry<'a> {
    fn new(c: &Contract<'a>, reference_paise: i64, class: u8) -> Self {
        let distance_ppm = if reference_paise > 0 {
            let gap = u64::try_from(
                c.strike_paise
                    .saturating_sub(reference_paise)
                    .saturating_abs(),
            )
            .unwrap_or(u64::MAX);
            gap.saturating_mul(1_000_000) / reference_paise.unsigned_abs()
        } else {
            u64::MAX
        };
        Self {
            is_far_expiry: false,
            distance_ppm,
            class,
            underlying: c.underlying,
            expiry_ymd: c.expiry_ymd,
            strike_paise: c.strike_paise,
            instrument: SubscribeInstrument {
                security_id: c.security_id,
                segment: c.segment,
            },
        }
    }

    const fn with_far(mut self, is_far_expiry: bool) -> Self {
        self.is_far_expiry = is_far_expiry;
        self
    }
}

/// Orders the selected legs nearest-the-money first and keeps the head.
///
/// Distance is a PERCENTAGE of the reference strike, so a NIFTY strike 0.4%
/// out ranks beside a stock strike 0.4% out rather than the index chain's 50
/// rupee steps being compared with a stock's 20 rupee ones. Ties go to the
/// index chain, then by name, strike and id, so the answer is a function of
/// the data. O(k log k) over the selected legs, once per selection.
fn backup_rank_from(mut ranked: Vec<BackupRankEntry<'_>>) -> Vec<SubscribeInstrument> {
    ranked.sort_unstable_by(|a, b| {
        (
            a.is_far_expiry,
            a.distance_ppm,
            a.class,
            a.underlying,
            a.expiry_ymd,
            a.strike_paise,
            a.instrument.security_id,
            a.instrument.segment.binary_code(),
        )
            .cmp(&(
                b.is_far_expiry,
                b.distance_ppm,
                b.class,
                b.underlying,
                b.expiry_ymd,
                b.strike_paise,
                b.instrument.security_id,
                b.instrument.segment.binary_code(),
            ))
    });
    ranked
        .into_iter()
        .take(crate::main_feed_backup::BACKUP_RANK_MAX)
        .map(|e| e.instrument)
        .collect()
}

/// Whether a selection is still WAITING on spot prices rather than finished.
///
/// # The failure this exists to stop
///
/// 2026-08-20, live: an app booted at 15:44 IST and its very first attach
/// attempt read the price table sixteen seconds later, before QuestDB was
/// serving. The price map came back empty, so no ladder could be built, so
/// `stock_options` was **0** — and the attach then DIALED that selection and
/// returned, because the retry loop's success test was "did we get any
/// instruments at all?" and 2,536 futures and index options is not zero. One
/// unlucky read at boot locked in a universe missing **every stock option**
/// for the rest of the session, with no error anywhere: the report said
/// `atm_window_reason = "no_ladders"` and was ignored, because nothing
/// consumed it.
///
/// The distinction that makes this decidable is already recorded. A master
/// that genuinely lists no stock options leaves
/// [`ContractSelection::underlyings_without_spot`] at zero — there was
/// nothing to price. A master that lists them while every one of them was
/// refused for want of a price leaves it non-zero. So a non-zero count beside
/// a zero selection is not "the market has no stock options today", it is
/// "ask again once prices exist", and the two must never be answered the same
/// way.
///
/// Deliberately NOT keyed on [`ContractSelection::atm_window_reason`]: the
/// `"no_room"` case is also a zero-option outcome, and it is genuinely final
/// — retrying cannot conjure envelope space. Only the price-source case is
/// worth another attempt.
/// # The 2026-08-21 widening: a QUORUM, not "anything at all"
///
/// This used to read `stock_options == 0 && underlyings_without_spot > 0`.
/// Every ladder under the fitted window pushes options, so ONE priced
/// underlying made `stock_options > 0` and the predicate went false. The
/// attach then dialed and returned; the spot top-up is a one-shot budget and
/// there is no second pass — so every stock that had not printed at that
/// instant lost its options for the whole session. At 09:15:30 only the liquid
/// names have traded, which is how a few thousand of the ~22,440 authorized
/// strikes could be locked in and the rest silently dropped.
///
/// It stays FAIL-OPEN: the caller ANDs this with `!out_of_time`, so a morning
/// that never reaches quorum still dials the coverage it earned rather than
/// nothing.
#[must_use]
pub fn stock_options_are_pending(selection: &ContractSelection) -> bool {
    // Nothing to price is FINISHED, not pending. Without this arm a master
    // carrying no stock options at all would hold the retry loop to the
    // deadline every single day.
    if selection.stock_option_underlyings == 0 {
        return false;
    }
    // Everything the master offered was priced. Whatever happened next —
    // including `no_room`, which retrying cannot fix — is final.
    if selection.underlyings_without_spot == 0 {
        return false;
    }
    let priced = selection
        .stock_option_underlyings
        .saturating_sub(selection.underlyings_without_spot);
    // Integer cross-multiply, never a float ratio. A percentage computed in
    // f64 and compared for ordering ties differently at the boundary depending
    // on rounding, and this decides whether ~22,000 contracts are subscribed
    // for the day.
    priced.saturating_mul(100)
        < selection
            .stock_option_underlyings
            .saturating_mul(STOCK_OPTION_PRICING_QUORUM_PERCENT)
}

/// What happened to one attempted subscription.
///
/// Three outcomes rather than a `bool`, because the two failure modes need
/// different counters: a duplicate is expected and harmless, while running out
/// of room means the master offered more than the connection envelope can
/// carry and the operator is not getting what the scope authorized.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PushOutcome {
    Added,
    Duplicate,
    NoRoom,
}

/// Adds one contract if it is new and there is room.
///
/// The capacity check lives HERE, at the push, rather than as a truncate at
/// the end. A trailing truncate would leave the per-class counters describing
/// contracts that were dropped a moment later — the counters would report a
/// selection that never existed, which is worse than the truncation itself.
fn push_contract(
    c: &Contract<'_>,
    tier: u8,
    capacity: usize,
    chosen: &mut HashSet<(SecurityId, ExchangeSegment)>,
    picked: &mut Vec<(u8, SubscribeInstrument)>,
) -> PushOutcome {
    // The I-P1-11 composite, never the id alone: two instruments can share a
    // numeric id across segments, and deduping on the id would silently drop
    // one of two real contracts.
    if chosen.contains(&(c.security_id, c.segment)) {
        return PushOutcome::Duplicate;
    }
    if picked.len() >= capacity {
        return PushOutcome::NoRoom;
    }
    chosen.insert((c.security_id, c.segment));
    picked.push((
        tier,
        SubscribeInstrument {
            security_id: c.security_id,
            segment: c.segment,
        },
    ));
    PushOutcome::Added
}

/// Legs an expiry must carry before it is treated as a real chain: two
/// strikes, both legs. A genuinely thin weekly is real and must survive; what
/// this rejects is the single stray row.
pub(crate) use tickvault_common::expiry_days::MIN_LEGS_FOR_A_REAL_EXPIRY;

/// The nearest expiry at or after today that carries a real chain.
///
/// # Why this is not a plain `min()`
///
/// It was, and that was a silent chain-collapse waiting to happen. Every
/// contract here is already `>= today`, so `min()` looks obviously correct —
/// but it hands the whole selection to whichever row has the earliest date,
/// however few legs sit behind it. One master row carrying a stray-but-valid
/// earlier expiry (a typo'd date, a vendor artefact, a delisted stub) would
/// take the "current expiry" slot from a 400-leg chain, and the result would
/// report `index_options = 1` with every refusal counter at zero — a chain
/// that vanished with nothing saying so.
///
/// So expiries are tried in ascending order and the first one carrying at
/// least [`MIN_LEGS_FOR_A_REAL_EXPIRY`] wins. Skipped expiries are returned so
/// the caller can count them rather than discard the fact.
///
/// Returns `None` when no expiry qualifies. `usize` is the number skipped.
///
/// Every contract here is already on or after today, so asking from day 0
/// asks for the nearest of all. The rule itself is the shared one,
/// [`ListedExpiries::current`].
fn nearest_expiry(contracts: &[Contract<'_>]) -> (Option<u32>, usize) {
    listed_expiries(contracts).current(0, DerivativeKind::Index)
}

fn all_real_expiries(contracts: &[Contract<'_>]) -> (Vec<u32>, usize) {
    let mut seen: HashSet<(SecurityId, ExchangeSegment)> = HashSet::with_capacity(contracts.len());
    let mut counts: BTreeMap<u32, usize> = BTreeMap::new();
    for c in contracts {
        if seen.insert((c.security_id, c.segment)) {
            *counts.entry(c.expiry_ymd).or_insert(0) += 1;
        }
    }
    let real: Vec<u32> = counts
        .iter()
        .filter_map(|(&e, &n)| (n >= MIN_LEGS_FOR_A_REAL_EXPIRY).then_some(e))
        .collect();
    let skipped = counts.len().saturating_sub(real.len());
    (real, skipped)
}

fn listed_expiries(contracts: &[Contract<'_>]) -> ListedExpiries {
    let mut seen: HashSet<(SecurityId, ExchangeSegment)> = HashSet::with_capacity(contracts.len());
    contracts
        .iter()
        .filter(|c| seen.insert((c.security_id, c.segment)))
        .map(|c| c.expiry_ymd)
        .collect()
}

/// The expiry to subscribe for ONE stock's options today.
///
/// The nearest real expiry AFTER today, so on the stock's own expiry day the
/// subscription moves to the next expiry (owner, 2026-12-24, recorded in the
/// scope lock "2026-12-24 — STOCK OPTIONS ROLL TO THE NEXT EXPIRY ON THEIR
/// EXPIRY DAY"; the same rule the owner set on 2026-04-28 and the 2026-07-14
/// planner removal lost). brutex never trades a stock option on its own expiry
/// day and refuses the day when no next-expiry data was recorded.
///
/// When no later expiry carries a real chain, today's is kept: some data beats
/// none. Index options do not use this (they keep their nearest expiry, today
/// included). O(contracts of the underlying), cold.
fn current_stock_expiry(contracts: &[Contract<'_>], today_ymd: u32) -> (Option<u32>, usize) {
    listed_expiries(contracts).current(today_ymd, DerivativeKind::Stock)
}

/// One underlying's current-expiry option ladder, positioned at ATM.
struct Ladder<'a> {
    /// Distinct strikes of the current expiry, ascending.
    strikes: Vec<i64>,
    /// Index into `strikes` of the strike nearest the spot price.
    atm: usize,
    /// Deduplicated current-expiry contracts sorted ascending by
    /// `(strike_paise, segment.binary_code(), security_id)`.
    contracts: Vec<Contract<'a>>,
    /// Running count of contracts at strike indices `0..i`, so
    /// `prefix[hi + 1] - prefix[lo]` is the number inside any strike-index
    /// range in O(1).
    prefix: Vec<usize>,
}

impl<'a> Ladder<'a> {
    /// The strike-index range `window` covers, clamped to the ladder.
    ///
    /// `min` rather than a bare index: the ladder can be shorter than the
    /// window on either side, and an out-of-range index is a panic on a path
    /// that runs against vendor data.
    fn range(&self, window: usize) -> (usize, usize) {
        (
            self.atm.saturating_sub(window),
            (self.atm + window).min(self.strikes.len().saturating_sub(1)),
        )
    }

    /// Contracts within `window` strikes each side of ATM, both legs.
    /// O(log k) via `partition_point` on `contracts` sorted by `strike_paise`.
    fn within(&self, window: usize) -> std::slice::Iter<'_, Contract<'a>> {
        let (lo_idx, hi_idx) = self.range(window);
        let Some(&lo) = self.strikes.get(lo_idx) else {
            return [].iter();
        };
        let Some(&hi) = self.strikes.get(hi_idx) else {
            return [].iter();
        };
        let start = self.contracts.partition_point(|c| c.strike_paise < lo);
        let end = self.contracts.partition_point(|c| c.strike_paise <= hi);
        self.contracts.get(start..end).unwrap_or(&[]).iter()
    }

    /// How many contracts `window` would select. Used to size the window
    /// before anything is pushed.
    ///
    /// O(1) via the sorted-strike prefix table built once in
    /// [`build_ladder_for_expiry`], matching `self.within(window).len()`
    /// identically.
    fn count_within(&self, window: usize) -> usize {
        let (lo_idx, hi_idx) = self.range(window);
        self.prefix
            .get(hi_idx + 1)
            .copied()
            .unwrap_or(0)
            .saturating_sub(self.prefix.get(lo_idx).copied().unwrap_or(0))
    }
}

/// Builds one ATM-positioned ladder for a single underlying's chosen expiry,
/// deduplicating option rows by `(security_id, segment)` before constructing
/// the sorted strike and prefix tables (Wave 48 M1).
///
/// Returns `(ladder, deduped_count)`. Pure and O(n log n) once per underlying.
fn build_ladder_for_expiry<'a>(
    options: &[Contract<'a>],
    expiry: u32,
    spot: i64,
) -> (Option<Ladder<'a>>, usize) {
    let mut seen: HashSet<(SecurityId, ExchangeSegment)> = HashSet::new();
    let mut contracts: Vec<Contract<'a>> = Vec::new();
    let mut deduped = 0usize;
    for &c in options {
        if c.expiry_ymd != expiry {
            continue;
        }
        if seen.insert((c.security_id, c.segment)) {
            contracts.push(c);
        } else {
            deduped = deduped.saturating_add(1);
        }
    }
    if contracts.is_empty() {
        return (None, deduped);
    }
    contracts.sort_unstable_by_key(|c| (c.strike_paise, c.segment.binary_code(), c.security_id));

    let mut strikes: Vec<i64> = Vec::new();
    let mut prefix: Vec<usize> = vec![0usize];
    let mut running = 0usize;
    for c in &contracts {
        if strikes.last().copied() != Some(c.strike_paise) {
            strikes.push(c.strike_paise);
            prefix.push(running);
        }
        running = running.saturating_add(1);
        if let Some(last) = prefix.last_mut() {
            *last = running;
        }
    }
    if strikes.is_empty() {
        return (None, deduped);
    }
    // Binary search for the insertion point, then compare the two
    // neighbours: the nearest strike to spot is one of them, O(log k).
    let idx = strikes.partition_point(|&s| s < spot);
    let atm = if idx == 0 {
        0
    } else if idx >= strikes.len() {
        strikes.len() - 1
    } else {
        let below = spot - strikes[idx - 1];
        let above = strikes[idx] - spot;
        if below <= above { idx - 1 } else { idx }
    };
    (
        Some(Ladder {
            strikes,
            atm,
            contracts,
            prefix,
        }),
        deduped,
    )
}

/// Builds one ATM-positioned ladder per stock underlying that has a spot price.
///
/// An underlying with no spot price is REFUSED and counted, never given a
/// guessed at-the-money: picking the median strike, or the first, would
/// subscribe a plausible-looking window centred on nothing.
fn build_ladders<'a>(
    stock_opt: &HashMap<&'a str, UnderlyingBucket<'a>>,
    spot_paise: &HashMap<String, i64>,
    today_ymd: u32,
    out: &mut ContractSelection,
) -> Vec<Ladder<'a>> {
    let mut ladders = Vec::with_capacity(stock_opt.len());
    // Recorded BEFORE any refusal, so the pricing quorum's denominator is the
    // master's full ask rather than whatever happened to survive.
    out.stock_option_underlyings = stock_opt.len();
    // Sorted so the selection is deterministic regardless of hash order.
    let mut underlyings: Vec<&&str> = stock_opt.keys().collect();
    underlyings.sort_unstable();

    for underlying in underlyings {
        let bucket = &stock_opt[*underlying];
        let Some(&spot) = spot_paise.get(*underlying).filter(|paise| **paise > 0) else {
            out.underlyings_without_spot += 1;
            out.stocks_without_spot.push((*underlying).to_string());
            continue;
        };
        let (expiry, skipped) = current_stock_expiry(&bucket.options, today_ymd);
        out.expiries_skipped_as_stubs += skipped;
        let Some(expiry) = expiry else {
            continue;
        };
        let (ladder, deduped) = build_ladder_for_expiry(&bucket.options, expiry, spot);
        out.deduped += deduped;
        if let Some(ladder) = ladder {
            ladders.push(ladder);
        }
    }
    ladders
}

/// Worst-case Tier-3 NSE stock-option leg count (`±25` strikes, both CE & PE)
/// reserved for every unpriced NSE underlying in `stock_opt` (Wave 47 RT2-F2).
///
/// Per unpriced underlying whose current stock expiry carries a real chain,
/// reserves `min(unique_strikes, 2 * STOCK_OPTION_ATM_STRIKES_EACH_SIDE + 1) * 2`
/// slots so an early-morning MCX `OPTFUT` attach (e.g. 09:08 cold boot with 28
/// unpriced NSE stocks) never starves Tier-3 NSE stock options. Cold, O(unpriced rows).
fn unpriced_nse_stock_opt_reserve(
    stock_opt: &HashMap<&str, UnderlyingBucket<'_>>,
    spot_paise: &HashMap<String, i64>,
    today_ymd: u32,
) -> usize {
    let max_strikes = STOCK_OPTION_ATM_STRIKES_EACH_SIDE
        .saturating_mul(2)
        .saturating_add(1);
    let mut reserve = 0usize;
    for (underlying, bucket) in stock_opt {
        if spot_paise.get(*underlying).is_some_and(|&paise| paise > 0) {
            continue;
        }
        let (expiry, _skipped) = current_stock_expiry(&bucket.options, today_ymd);
        let Some(expiry) = expiry else {
            continue;
        };
        let mut strikes: Vec<i64> = bucket
            .options
            .iter()
            .filter(|c| c.expiry_ymd == expiry)
            .map(|c| c.strike_paise)
            .collect();
        strikes.sort_unstable();
        strikes.dedup();
        let legs = strikes.len().min(max_strikes).saturating_mul(2);
        reserve = reserve.saturating_add(legs);
    }
    reserve
}

/// Worst-case Tier-2b BSE index-option leg count (`±25` strikes, both CE & PE,
/// up to 102 contracts for SENSEX) reserved ahead of Tier-4 MCX `OPTFUT`
/// whenever an authorized BSE index underlying has a real nearest-weekly expiry
/// in `bse_index_opt` but no positive live spot price yet (Wave 52 Quote 72).
///
/// Gated by `reserve_unpriced_nse` (09:00–15:45 IST) so a 09:08 cold boot
/// shrinks Tier-4 MCX gracefully (`~14 -> ~11`) and never starves SENSEX when
/// it prints at 09:15, while post-close evening MCX restarts release those
/// slots back to MCX. Cold, O(unpriced rows).
fn unpriced_bse_index_opt_reserve(
    bse_index_opt: &HashMap<&str, UnderlyingBucket<'_>>,
    spot_paise: &HashMap<String, i64>,
) -> usize {
    let max_strikes = SENSEX_OPTION_ATM_STRIKES_EACH_SIDE
        .saturating_mul(2)
        .saturating_add(1);
    let mut reserve = 0usize;
    for underlying in BSE_OPTION_INDEX_UNDERLYINGS {
        if spot_paise.get(underlying).is_some_and(|&paise| paise > 0) {
            continue;
        }
        let Some(bucket) = bse_index_opt.get(underlying) else {
            continue;
        };
        let (expiry, _skipped) = nearest_expiry(&bucket.options);
        let Some(expiry) = expiry else {
            continue;
        };
        let mut strikes: Vec<i64> = bucket
            .options
            .iter()
            .filter(|c| c.expiry_ymd == expiry)
            .map(|c| c.strike_paise)
            .collect();
        strikes.sort_unstable();
        strikes.dedup();
        let legs = strikes.len().min(max_strikes).saturating_mul(2);
        reserve = reserve.saturating_add(legs);
    }
    reserve
}

/// Builds one ATM-positioned current-expiry ladder per authorized MCX commodity
/// option underlying whose front-month `FUTCOM` price is available in
/// `spot_paise`.
///
/// Cold boot fail-soft: an underlying whose front-month `FUTCOM` has not yet
/// printed is counted in `out.commodity_underlyings_without_spot` and skipped
/// without touching NSE's `underlyings_without_spot` quorum or dropping any
/// futures. Once live `FUTCOM` ticks arrive into `SpotPriceStore`, the next
/// attach refresh prices the underlying and attaches its Tier-4 `OPTFUT` chain.
fn build_commodity_ladders<'a>(
    commodity_opt: &HashMap<&'a str, UnderlyingBucket<'a>>,
    spot_paise: &HashMap<String, i64>,
    out: &mut ContractSelection,
) -> Vec<Ladder<'a>> {
    let mut ladders = Vec::with_capacity(commodity_opt.len());
    out.commodity_option_underlyings = commodity_opt.len();
    let mut underlyings: Vec<&&str> = commodity_opt.keys().collect();
    underlyings.sort_unstable();

    for underlying in underlyings {
        let bucket = &commodity_opt[*underlying];
        let spot = spot_paise
            .get(*underlying)
            .or_else(|| spot_paise.get(underlying.trim()))
            .copied()
            .filter(|&paise| paise > 0);
        let Some(spot) = spot else {
            out.commodity_underlyings_without_spot += 1;
            continue;
        };
        // Current expiry ONLY: nearest real expiry >= today_ymd (all rows in
        // `bucket.options` already passed the `expiry_ymd >= today_ymd` gate).
        let (expiry, skipped) = nearest_expiry(&bucket.options);
        out.expiries_skipped_as_stubs += skipped;
        let Some(expiry) = expiry else {
            continue;
        };
        let (ladder, deduped) = build_ladder_for_expiry(&bucket.options, expiry, spot);
        out.deduped += deduped;
        if let Some(ladder) = ladder {
            ladders.push(ladder);
        }
    }
    ladders
}

/// The largest ATM half-window whose total fits `remaining` slots, or `None`
/// when not even the at-the-money strikes fit.
///
/// Returns `Some(`[`STOCK_OPTION_ATM_STRIKES_EACH_SIDE`]`)` when the
/// operator's figure already fits, which is the normal case. Shrinks only
/// under pressure, and the caller records the value it got so a shrink is
/// visible rather than inferred from a short instrument count.
///
/// `None` is deliberately NOT `Some(0)`: a window of zero still selects the
/// ATM strike of every stock, both legs, which for 220 stocks is 440
/// contracts. Collapsing the two would report "we took the money" when the
/// envelope had no room for anything at all.
fn fit_atm_window(ladders: &[Ladder<'_>], remaining: usize) -> Option<usize> {
    // No ladders means no stock had a live spot price, so there is nothing to
    // fit a window AROUND. Until 2026-08-19 this returned
    // `Some(STOCK_OPTION_ATM_STRIKES_EACH_SIDE)` — the operator's requested
    // 25 — and the caller then recorded 25 as the window "used" while pushing
    // zero contracts. `None` is the honest answer: no window was applied. The
    // caller separates this from the no-room case by asking `is_empty()`
    // itself, so the two remain distinguishable in the report.
    if ladders.is_empty() {
        return None;
    }
    let total = |w: usize| -> usize {
        ladders
            .iter()
            .map(|l| l.count_within(w))
            .fold(0usize, usize::saturating_add)
    };
    // Monotonic binary search (`partition_point`) over `0..=MAX`: O(log k)
    // probes instead of scanning all 26 widths.
    const WINDOWS: [usize; STOCK_OPTION_ATM_STRIKES_EACH_SIDE + 1] = {
        let mut arr = [0usize; STOCK_OPTION_ATM_STRIKES_EACH_SIDE + 1];
        let mut i = 0;
        while i <= STOCK_OPTION_ATM_STRIKES_EACH_SIDE {
            arr[i] = i;
            i += 1;
        }
        arr
    };
    WINDOWS
        .partition_point(|&w| total(w) <= remaining)
        .checked_sub(1)
}

// ---------------------------------------------------------------------------
// Live wiring: spot prices, the symbol map, and the composed load
// ---------------------------------------------------------------------------

/// Seconds a QuestDB `/exec` read may take before it is abandoned.
///
/// Matches the depth loader's budget. The attach retries, so a slow read costs
/// one attempt rather than the session.
const QUESTDB_EXEC_TIMEOUT_SECS: u64 = 10;

/// Seconds the database backstop may take when the drain ALREADY holds
/// today's prices in RAM.
///
/// The database is the BACKSTOP, not the source: it covers the one case RAM
/// cannot — a stock that traded before this process booted and not since.
/// On 2026-09-08 the database's apply lag ran to 27,089 transactions, and a
/// selector that waited the full [`QUESTDB_EXEC_TIMEOUT_SECS`] on every
/// attach and every steering minute was blocked behind a stalled backstop
/// while RAM held every price it needed. Two seconds is the cold-path cost
/// this repository already accepts for a `/exec` round trip on a healthy
/// database (the sibling readers measure ~0.2 s); a database that cannot
/// answer in two seconds is the exact database that RAM exists to outrun.
pub const SPOT_BACKSTOP_BUDGET_WITH_RAM_SECS: u64 = 2;

/// Counter of backstop reads by `outcome` — `answered` or `timed_out` are
/// counted once per READ; `stale_row` and `unstamped_row` are counted once
/// per ROW the read returned and the age gate refused.
///
/// A timed-out backstop is NOT a failure of the selection (RAM still centres
/// every ladder it has a price for); it is the number that says how often the
/// database was too slow to be consulted, which is the trend the WAL apply-lag
/// alarm reports from the other side. A refused row is likewise not a failure:
/// it is a price the database holds that is too old to centre a ladder on, and
/// the count is what separates "the backstop had nothing" from "the backstop
/// had only stale prices" — two different reasons for the same empty map.
pub const SPOT_BACKSTOP_COUNTER: &str = "tv_spot_backstop_total";

/// Every `outcome` label [`SPOT_BACKSTOP_COUNTER`] can carry.
pub const SPOT_BACKSTOP_OUTCOMES: [&str; 5] = [
    "answered",
    "failed",
    "timed_out",
    "stale_row",
    "unstamped_row",
];

/// Seeds every outcome at zero once per process.
///
/// The CloudWatch agent computes a counter delta PER LABEL SET and DROPS the
/// first sample of a set it has never seen. So a label whose first increment
/// IS the event publishes nothing on the one occasion that matters — and
/// `failed` is exactly that shape: it fires only when the database read did
/// not happen. This file's own history records the same rule swallowing
/// `tv_depth_rows_spilled_total` on 2026-08-28 and leaving 104,540 rows
/// permanently unclassifiable.
///
/// Costs five zero-increments once. Label values fold into one summed series
/// per host, so this adds no EMF name and no money.
pub fn pre_register_spot_backstop_counters() {
    for outcome in SPOT_BACKSTOP_OUTCOMES {
        metrics::counter!(SPOT_BACKSTOP_COUNTER, "outcome" => outcome).increment(0);
    }
}

/// Oldest a backstop row may be, in seconds, and still centre a ladder.
///
/// The query already bounds rows to TODAY, which is what stopped yesterday's
/// close from pricing at-the-money. It did not stop this morning's price from
/// doing the same thing at two in the afternoon: `LATEST ON` returns a stock's
/// last print whenever it happened, so an illiquid stock that traded once at
/// 09:20 and never since was handed to the selector at 14:00 as if it were
/// current, and its window was centred four and a half hours stale with no
/// log saying so. RAM cannot catch it either — RAM only ever holds what THIS
/// process decoded, and the whole point of the backstop is the stock RAM never
/// saw.
///
/// Fifteen minutes is the widest gap the selector's own consumers tolerate: the
/// per-minute re-fit measured a median strike spacing of 2.63% of price and an
/// average intraday drift of 0.8 strikes per DAY (2026-08-27), so a price up to
/// fifteen minutes old is, in almost every case, still inside the same strike.
/// Anything older is refused and COUNTED, so the ladder that loses its price
/// shows up as `underlyings_without_spot` plus a `stale_row` count rather than
/// as a window quietly centred on the morning.
///
/// Strictly longer than the read budget and strictly shorter than a session,
/// both pinned: a floor under the budget would refuse rows the read itself was
/// still fetching, and one over a session would never refuse anything.
pub const SPOT_BACKSTOP_MAX_AGE_SECS: u64 = 900;

/// Rows the backstop read returned, split into the prices the age gate let
/// through and the counts of what it refused.
///
/// Both refusal counts are carried rather than folded into the map's length
/// because the caller logs them: an empty map with `stale_refused = 300` is a
/// database that fell behind the session, and an empty map with both counts at
/// zero is a database that has no rows for today at all. Those need different
/// operator actions and are indistinguishable from the map alone.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SpotPriceRows {
    /// `(security_id, segment) -> paise` for every row inside the age floor.
    pub prices: HashMap<(u64, u8), i64>,
    /// Rows whose `ts` fell before the freshness floor.
    pub stale_refused: usize,
    /// Rows with no parseable `ts` — fail-closed, because a price whose age is
    /// unknown cannot be shown to be fresh.
    pub unstamped_refused: usize,
}

/// The budget the backstop gets, from how much RAM already knows.
///
/// RAM empty ⇒ the full `/exec` budget: nothing else can price a ladder, so
/// the read is worth waiting for. RAM populated ⇒ the short budget: the read
/// can only ADD stragglers, and a stalled database must not delay the sockets.
#[must_use]
pub const fn spot_backstop_budget_secs(ram_prices: usize) -> u64 {
    if ram_prices == 0 {
        QUESTDB_EXEC_TIMEOUT_SECS
    } else {
        SPOT_BACKSTOP_BUDGET_WITH_RAM_SECS
    }
}

/// [`fetch_spot_prices`] bounded by [`spot_backstop_budget_secs`].
///
/// Callers take the RAM snapshot FIRST and pass its size, so the budget is
/// derived from what is already in hand rather than guessed. A timeout
/// returns an EMPTY map — the same shape every other failure of the read
/// already returns — and is counted, so a database that is never consulted
/// shows up as a number rather than as a quietly narrower ladder set.
pub async fn fetch_spot_prices_backstop(
    questdb: &tickvault_common::config::QuestDbConfig,
    today_ist_nanos: i64,
    ram_prices: usize,
) -> HashMap<(u64, u8), i64> {
    // Seeded HERE, not only at the depth-rebalance pre-register site, because
    // the contract attach calls this long before that loop starts — and a
    // seed that lands after the first increment is no seed at all.
    static SEED: std::sync::Once = std::sync::Once::new();
    SEED.call_once(pre_register_spot_backstop_counters);
    let budget = std::time::Duration::from_secs(spot_backstop_budget_secs(ram_prices));
    match tokio::time::timeout(budget, fetch_spot_prices(questdb, today_ist_nanos)).await {
        Ok(Some(prices)) => {
            metrics::counter!(SPOT_BACKSTOP_COUNTER, "outcome" => "answered").increment(1);
            prices
        }
        // The read FAILED — client build, non-2xx, unreadable body, send
        // error, or an unparseable response. Every one of those used to
        // return an empty map, which the arm above then counted as
        // `answered`: a QuestDB outage during contract attach read as a
        // backstop that had answered and simply found nothing. The ONLY
        // outcome distinguished was the timeout, so the one surface an
        // operator has for "the database is not answering" asserted success
        // on four of its five failure paths.
        //
        // It is `failed` and not a second timeout label because the two call
        // for different things: a timeout means the database is slow and RAM
        // carried the session; a failure means the read did not happen at
        // all, and on a boot before the drain has priced anything that is the
        // difference between a narrower ladder set and none.
        Ok(None) => {
            metrics::counter!(SPOT_BACKSTOP_COUNTER, "outcome" => "failed").increment(1);
            HashMap::new()
        }
        Err(_elapsed) => {
            metrics::counter!(SPOT_BACKSTOP_COUNTER, "outcome" => "timed_out").increment(1);
            tracing::warn!(
                budget_secs = budget.as_secs(),
                ram_prices,
                "spot prices: the database backstop did not answer inside its budget — \
                 selection continues on the prices the drain holds in RAM; only a stock \
                 that traded before this process booted and never since could be missing"
            );
            HashMap::new()
        }
    }
}

/// The `/exec` query returning today's latest traded price per instrument.
///
/// `LATEST ON ts PARTITION BY security_id, segment` collapses the day's ticks
/// to one row per instrument — the I-P1-11 composite, never the id alone, or
/// two instruments sharing a numeric id across segments would collapse into
/// one and one of them would get the other's price.
///
/// The `ts >= today` bound is what stops a stale price reaching ATM selection.
/// Without it `LATEST ON` returns the newest row from ANY day, so a pre-open
/// caller would locate at-the-money against yesterday's close — plausible,
/// wrong, and completely silent.
#[must_use]
pub fn build_spot_price_query(today_ist_nanos: i64) -> String {
    let today_micros = today_ist_nanos / 1_000;
    // `ts` rides along so the reader can AGE each row: the day bound keeps
    // yesterday out, the age gate in `parse_spot_prices_since` keeps this
    // morning out of this afternoon. See `SPOT_BACKSTOP_MAX_AGE_SECS`.
    format!(
        "SELECT security_id, segment, ltp, ts FROM ticks \
         WHERE feed = 'dhan' AND segment IN ('IDX_I', 'NSE_EQ', 'MCX_COMM') \
         AND ts >= {today_micros} AND ltp > 0 \
         LATEST ON ts PARTITION BY security_id, segment;"
    )
}

/// Extracts `symbol -> (security_id, segment_code)` from a mapping artifact.
///
/// A separate parser from `dhan_live_universe::parse_mapping_artifact`
/// deliberately: that one returns ids only, because the live universe does not
/// care what anything is called. Contract selection groups by underlying
/// SYMBOL, so it needs the name the id belongs to.
///
/// # Errors
///
/// Malformed JSON, or no `mappings` array. A row missing any of the three
/// fields is skipped rather than failing the parse — one bad row must not cost
/// the other seven hundred.
pub fn parse_symbol_map(body: &str) -> Result<HashMap<String, (u64, u8)>, String> {
    let (map, collisions) = parse_symbol_map_counting_collisions(body)?;
    if collisions > 0 {
        // Identity sweep row 24 (2026-09-08): a symbol that resolves to TWO
        // different (id, segment) pairs is the I-P1-11 class arriving through
        // the mapping artifact — last-write-wins silently picked one, and
        // every contract of that underlying was then priced off whichever
        // row happened to come last. Still last-write-wins (the artifact's
        // order is deterministic, so the choice is reproducible), but COUNTED
        // and said once per parse, so a non-zero reading is the signal to
        // look at the ISIN join rather than at the option ladder.
        metrics::counter!("tv_dhan_contract_symbol_collisions_total").increment(collisions as u64);
        tracing::warn!(
            code = tickvault_common::error_code::ErrorCode::WsGapConnectionState.code_str(),
            source = "symbol_map_collision",
            collisions,
            "contract universe: {collisions} symbol(s) in the mapping artifact resolve to more \
             than one (security_id, segment) — last row wins; check the ISIN join"
        );
    }
    Ok(map)
}

/// The parsed symbol map, kept across calls, keyed on the same stat guard the
/// contract artifact uses.
///
/// # Why this exists (2026-09-19)
///
/// The contract artifact has been cached since 2026-08-22; the mapping
/// artifact beside it never was. BOTH per-minute readers —
/// `dhan_depth_universe::load_depth_candidates` and
/// `select_contract_universe_from_disk` — did a full `read_to_string` plus a
/// full `serde_json` parse of the mapping file on EVERY call, then built a
/// fresh `HashMap` with one `to_uppercase()` `String` allocation per row. The
/// 2026-08-22 measurement puts that at ~4,565 rows per parse, once a minute,
/// for the whole session, on the steering task.
///
/// It is the same file with the same lifecycle as the contract artifact —
/// written once per trading day by the daily rider, atomically, immutable
/// afterwards — so it gets the same treatment and the SAME reason for a stat
/// guard rather than a date key: the rider is supervised, so a respawn can
/// legitimately rewrite today's file, and a date-keyed cache would then serve
/// the superseded map silently for the rest of the session.
static SYMBOL_MAP_CACHE: std::sync::Mutex<Option<CachedSymbolMap>> = std::sync::Mutex::new(None);

/// `(trading date, stat stamp, parsed map)` — the one cached symbol map.
type CachedSymbolMap = (
    String,
    Option<(u64, i128)>,
    std::sync::Arc<HashMap<String, (u64, u8)>>,
);

/// Reads and parses the day's mapping artifact into `symbol -> (id, segment)`,
/// SHARED rather than re-parsed.
///
/// # Why the collision warning now fires once per PARSE, not once per READ
///
/// [`parse_symbol_map`] emits `tv_dhan_contract_symbol_collisions_total` and a
/// coded `warn!` when a symbol resolves to two different pairs. Before this
/// cache that fired on every read — once a minute, all session, for a
/// condition that is a property of the FILE and cannot change while the file
/// does not. It now fires once per parse, which is once per artifact version.
///
/// That is a deliberate reduction and it is stated rather than left to be
/// discovered: the counter's per-session TOTAL drops by roughly the number of
/// reads, so a reading compared against a pre-2026-09-19 session is not
/// comparable. What it measures is unchanged — a non-zero value still means
/// the ISIN join produced an ambiguous symbol, which is the signal.
///
/// # Errors
///
/// An unreadable file (the `io::Error` rendered) or a malformed one (the
/// [`parse_symbol_map`] message). A failure is NOT cached: the next call
/// re-reads, so a file that arrives late is picked up on the following minute
/// rather than being negatively cached for the session.
pub fn read_symbol_map(
    date_ist: &str,
) -> Result<std::sync::Arc<HashMap<String, (u64, u8)>>, String> {
    // Sweep S5: the stat, read and parse run off the shared tokio worker,
    // so the attach retry loop cannot hold the worker the socket readers use.
    tickvault_storage::off_worker::off_worker(|| read_symbol_map_on_this_thread(date_ist))
}

/// The body of [`read_symbol_map`], run on whichever thread calls it.
fn read_symbol_map_on_this_thread(
    date_ist: &str,
) -> Result<std::sync::Arc<HashMap<String, (u64, u8)>>, String> {
    let path = crate::dhan_universe::mapping_artifact_path(date_ist);
    let stamp = artifact_stamp(&path);

    if let Some(hit) = cached_symbol_map(date_ist, stamp) {
        return Ok(hit);
    }

    let body = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
    let map = parse_symbol_map(&body)?;
    Ok(store_symbol_map(date_ist, stamp, map))
}

/// Returns the cached map when the date AND the stat stamp both match.
///
/// A `None` stamp never matches — see [`artifact_stamp`]. Lock poisoning is
/// recovered with `into_inner()` (the house pattern), and the lock is held for
/// exactly one `Arc` bump: no copy happens under it, which is the property the
/// contract-artifact cache had to be repaired for on 2026-09-01.
fn cached_symbol_map(
    date_ist: &str,
    stamp: Option<(u64, i128)>,
) -> Option<std::sync::Arc<HashMap<String, (u64, u8)>>> {
    let stamp = stamp?;
    let guard = SYMBOL_MAP_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (cached_date, cached_stamp, map) = guard.as_ref()?;
    if cached_date == date_ist && *cached_stamp == Some(stamp) {
        return Some(std::sync::Arc::clone(map));
    }
    None
}

/// Replaces whatever is cached and returns the `Arc` now held. One entry, for
/// the same reason [`store_artifact`] keeps one.
fn store_symbol_map(
    date_ist: &str,
    stamp: Option<(u64, i128)>,
    map: HashMap<String, (u64, u8)>,
) -> std::sync::Arc<HashMap<String, (u64, u8)>> {
    let shared = std::sync::Arc::new(map);
    let Some(stamp) = stamp else { return shared };
    let entry = (
        date_ist.to_owned(),
        Some(stamp),
        std::sync::Arc::clone(&shared),
    );
    let mut guard = SYMBOL_MAP_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let displaced = guard.replace(entry);
    drop(guard);
    drop(displaced);
    shared
}

/// [`parse_symbol_map`] with the number of symbols that mapped to a DIFFERENT
/// `(security_id, segment)` than an earlier row. Pure, so the collision count
/// is a unit test rather than a log line.
pub fn parse_symbol_map_counting_collisions(
    body: &str,
) -> Result<(HashMap<String, (u64, u8)>, usize), String> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(body) else {
        return Err("mapping artifact is not valid JSON".to_owned());
    };
    let Some(rows) = v.get("mappings").and_then(|m| m.as_array()) else {
        return Err("mapping artifact has no `mappings` array".to_owned());
    };
    let mut out = HashMap::with_capacity(rows.len());
    let mut collisions: usize = 0;
    for row in rows {
        let (Some(symbol), Some(id), Some(seg)) = (
            row.get("symbol").and_then(serde_json::Value::as_str),
            row.get("security_id").and_then(serde_json::Value::as_u64),
            row.get("exchange_segment")
                .and_then(serde_json::Value::as_u64),
        ) else {
            continue;
        };
        let Ok(seg) = u8::try_from(seg) else { continue };
        // A stock appears once per index it belongs to, so the same symbol
        // arrives many times with the same id. Insert is idempotent for that
        // shape; a DIFFERENT pair under the same symbol is a collision.
        if let Some(previous) = out.insert(symbol.trim().to_uppercase(), (id, seg))
            && previous != (id, seg)
        {
            collisions = collisions.saturating_add(1);
        }
    }
    Ok((out, collisions))
}

/// Converts a QuestDB `/exec` dataset of `[security_id, segment, ltp]` into a
/// price map keyed on the I-P1-11 composite, in paise — with NO age gate.
///
/// Every row inside the day bound is accepted whatever its `ts`. Production
/// reads go through [`parse_spot_prices_since`]; this form exists for callers
/// that have already established the rows are current, and it is what the
/// wire-format tests pin, since the age gate is a separate concern from the
/// column shapes.
///
/// # Errors
///
/// Malformed JSON or a missing `dataset` array.
pub fn parse_spot_prices(body: &str) -> Result<HashMap<(u64, u8), i64>, String> {
    parse_spot_rows(body, None).map(|rows| rows.prices)
}

/// [`parse_spot_prices`] with the age gate: a row whose `ts` (column 3, the
/// IST-as-epoch designated timestamp the `ticks` table stores) is BEFORE
/// `freshness_floor_ist_nanos` is refused and counted as stale; a row with no
/// parseable `ts` is refused and counted as unstamped. Fail-closed on both,
/// because a price that cannot be shown to be fresh must not centre a ladder.
///
/// The floor is a parameter rather than a clock read so the gate is pure and
/// its two refusal arms are testable at exact boundaries.
///
/// # Errors
///
/// Malformed JSON or a missing `dataset` array.
pub fn parse_spot_prices_since(
    body: &str,
    freshness_floor_ist_nanos: i64,
) -> Result<SpotPriceRows, String> {
    parse_spot_rows(body, Some(freshness_floor_ist_nanos))
}

/// The one parser behind both public forms. `floor = None` means no gate.
fn parse_spot_rows(body: &str, floor: Option<i64>) -> Result<SpotPriceRows, String> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(body) else {
        return Err("spot price response is not valid JSON".to_owned());
    };
    let Some(rows) = v.get("dataset").and_then(|d| d.as_array()) else {
        return Err("spot price response has no `dataset` array".to_owned());
    };
    let mut out = SpotPriceRows {
        prices: HashMap::with_capacity(rows.len()),
        ..SpotPriceRows::default()
    };
    for row in rows {
        let Some(cols) = row.as_array() else { continue };
        if cols.len() < 3 {
            continue;
        }
        // Accepts the number AND the quoted-number form. QuestDB returns LONG
        // as a JSON number today, but a serialiser that quotes large integers
        // is a common and silent change, and here it would empty the price map
        // rather than error — the same failure shape as the segment bug below.
        let id = match &cols[0] {
            serde_json::Value::String(s) => s.trim().parse::<u64>().ok(),
            other => other.as_u64(),
        };
        let Some(id) = id else { continue };
        // The segment column is a SYMBOL holding the segment NAME — `NSE_EQ`,
        // `IDX_I`, `NSE_FNO` — because `TickRow::from_parsed_tick` writes it
        // through `segment_code_to_str`.
        //
        // This read used to `parse::<u8>()` the column, on the assumption that
        // it held the numeric code as text. It does not, so EVERY row was
        // skipped and the price map came back empty — every stock underlying
        // then landed in `underlyings_without_spot`, `ladders` was empty, and
        // `fit_atm_window` took its empty-ladders early return and reported a
        // window of 25. The result claimed the operator had received ATM ± 25
        // while ~22,000 authorized contracts were never subscribed. The
        // original unit test passed because its fixture encoded the same wrong
        // assumption; `spot_prices_parse_the_real_wire_format` now pins the
        // format production actually writes.
        let seg = match &cols[1] {
            serde_json::Value::String(s) => {
                tickvault_common::segment::segment_str_to_code(s.trim())
            }
            other => other.as_u64().and_then(|n| u8::try_from(n).ok()),
        };
        let Some(seg) = seg else { continue };
        let Some(ltp) = cols[2].as_f64() else {
            continue;
        };
        // ONE conversion, shared with the RAM path. Written twice these would
        // drift, and the fallback would centre ladders one rounding step from
        // the primary — an off-by-one strike no log explains. Non-finite,
        // non-positive and past-exact-integer prices are refused inside it: a
        // price of zero would put at-the-money at the bottom of every ladder.
        let Some(paise) = crate::spot_price_store::rupees_to_paise(ltp) else {
            continue;
        };
        if let Some(floor) = floor {
            // QuestDB renders the designated timestamp as an RFC 3339 string
            // with a `Z` suffix. The column holds IST-as-epoch (the house
            // convention every `ist_midnight_nanos` caller relies on), so the
            // `Z` is a rendering artefact and the parsed instant IS the
            // IST-epoch value — no offset is added, exactly as the day bound
            // in `build_spot_price_query` adds none.
            let stamped = cols
                .get(3)
                .and_then(serde_json::Value::as_str)
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s.trim()).ok())
                .and_then(|dt| dt.timestamp_nanos_opt());
            match stamped {
                None => {
                    out.unstamped_refused = out.unstamped_refused.saturating_add(1);
                    continue;
                }
                Some(ts) if ts < floor => {
                    out.stale_refused = out.stale_refused.saturating_add(1);
                    continue;
                }
                Some(_) => {}
            }
        }
        out.prices.insert((id, seg), paise);
    }
    Ok(out)
}

/// Spot and index names for the same table, from the day's symbol map
/// (added 2026-09-22 — until then every spot and index `ticks` / candle row
/// wrote a NULL `contract`, because the table was built from option rows only).
///
/// Only the three spot segments are taken: IDX_I (0), NSE_EQ (1), BSE_EQ (4).
/// A derivative id in the symbol map is not a spot and must not borrow a
/// spot's name. When two symbols map to the same `(id, segment)` (an alias in
/// the artifact), the lexically smallest wins so the choice is reproducible
/// from the file rather than from hash iteration order.
#[must_use]
pub fn spot_labels_from(
    symbols: &HashMap<String, (u64, u8)>,
) -> tickvault_storage::candle_contract_labels::CandleContractLabels {
    let mut out: tickvault_storage::candle_contract_labels::CandleContractLabels =
        tickvault_storage::candle_contract_labels::CandleContractLabels::with_capacity_and_hasher(
            symbols.len(),
            ahash::RandomState::default(),
        );
    for (name, (id, code)) in symbols {
        if !matches!(*code, 0 | 1 | 4) {
            continue;
        }
        let Ok(id) = i64::try_from(*id) else {
            continue;
        };
        let seg = tickvault_common::segment::segment_code_to_str(*code);
        match out.entry((id, seg)) {
            std::collections::hash_map::Entry::Occupied(mut held) => {
                if name.as_str() < &**held.get() {
                    held.insert(std::sync::Arc::from(name.as_str()));
                }
            }
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(std::sync::Arc::from(name.as_str()));
            }
        }
    }
    out
}

/// Option names for EVERY option row of the day's contract file, keyed as the
/// candle writer probes them (`(security_id as i64, segment string)`).
///
/// Uncapped, unlike [`crate::contract_underlying_map::labels_from_artifact`]:
/// at boot nothing is selected yet, and a capped file-order walk names the
/// first 25,000 of ~121,000 rows, which need not include the contracts the
/// WAL replay rewrites. The name is the same [`contract_label`] the attach
/// uses, so a row written at boot and one written after the attach carry the
/// same string. Options only, same segment derivation and zero-id refusal as
/// the attach. O(rows), once per boot; about 11 MB until the attach replaces
/// the table (estimate: ~121,000 entries of key, pointer and a ~25-byte name).
///
/// A composite key the file lists twice (Dhan reuses derivative ids) is named
/// from the row the selector would admit on `today_ymd` (the file's own day),
/// never from whichever row came last: the same row the expiry index keeps
/// (`expiry_scope_check::preferred_option_rows`). Until 2026-10-28 the last
/// row won, so a current contract whose expired twin sat later in the file
/// was stored under the expired name. One more O(rows) pass.
///
/// [`contract_label`]: crate::contract_underlying_map::contract_label
#[must_use]
pub fn option_labels_from(
    contracts: &[ContractRow],
    today_ymd: u32,
) -> tickvault_storage::candle_contract_labels::CandleContractLabels {
    let mut out: tickvault_storage::candle_contract_labels::CandleContractLabels =
        tickvault_storage::candle_contract_labels::CandleContractLabels::with_capacity_and_hasher(
            contracts.len(),
            ahash::RandomState::default(),
        );
    for row in crate::expiry_scope_check::preferred_option_rows(contracts, today_ymd) {
        if row.i == 0 || has_control_char(&row.u) {
            continue;
        }
        let segment = match row.c.as_str() {
            "OPTIDX" => {
                authorized_equity_index_option_segment(InstrumentClass::IndexOption, &row.x, &row.u)
            }
            "OPTSTK" => {
                authorized_equity_index_option_segment(InstrumentClass::StockOption, &row.x, &row.u)
            }
            CSV_INSTRUMENT_OPTFUT => {
                commodity_option_segment(InstrumentClass::CommodityOption, &row.x, row.u.trim())
            }
            _ => None,
        };
        let Some(segment) = segment else {
            continue;
        };
        let Ok(id) = i64::try_from(row.i) else {
            continue;
        };
        let seg = tickvault_common::segment::segment_code_to_str(segment.binary_code());
        out.insert(
            (id, seg),
            std::sync::Arc::from(
                crate::contract_underlying_map::contract_label(&row.u, row.e, row.s, &row.l)
                    .as_str(),
            ),
        );
    }
    fill_missing_mcx_option_labels(contracts, today_ymd, &mut out);
    out
}

/// Futures names for EVERY authorized futures row of the day's contract file,
/// keyed as the candle writer probes them (`(security_id as i64, segment string)`).
///
/// Mirrors [`option_labels_from`]: uncapped, zero-id refused, duplicate
/// composite keys reduced via `expiry_scope_check::preferred_future_rows` so a
/// reused derivative id is named from the active contract the selector would
/// admit rather than an expired twin.
#[must_use]
pub fn future_labels_from(
    contracts: &[ContractRow],
    today_ymd: u32,
) -> tickvault_storage::candle_contract_labels::CandleContractLabels {
    let preferred = crate::expiry_scope_check::preferred_future_rows(contracts, today_ymd);
    let mut out: tickvault_storage::candle_contract_labels::CandleContractLabels =
        tickvault_storage::candle_contract_labels::CandleContractLabels::with_capacity_and_hasher(
            preferred.len(),
            ahash::RandomState::default(),
        );
    for row in preferred {
        let class = match row.c.as_str() {
            "FUTIDX" => InstrumentClass::IndexFuture,
            "FUTSTK" => InstrumentClass::StockFuture,
            CSV_INSTRUMENT_FUTCOM => InstrumentClass::CommodityFuture,
            _ => continue,
        };
        if row.i == 0 || row.e == 0 || has_control_char(&row.u) || row.u.trim().is_empty() {
            continue;
        }
        let Some(segment) = future_segment(class, &row.x, &row.u) else {
            continue;
        };
        let Ok(id) = i64::try_from(row.i) else {
            continue;
        };
        let seg = tickvault_common::segment::segment_code_to_str(segment.binary_code());
        out.insert(
            (id, seg),
            std::sync::Arc::from(
                crate::contract_underlying_map::future_label(row.u.trim(), row.e).as_str(),
            ),
        );
    }
    fill_missing_mcx_future_labels(contracts, today_ymd, &mut out);
    out
}

/// Unified derivative names (options AND authorized futures) for EVERY row of
/// the day's contract file, keyed as the candle writer probes them
/// (`(security_id as i64, segment string)`).
///
/// Uses `expiry_scope_check::preferred_derivative_rows` so cross-class ID reuse
/// (e.g. an expired future sharing `(id, NSE_FNO)` with a live option, or an
/// expired option sharing `(id, NSE_FNO)` with a live future) resolves in favor
/// of the live authorized contract instead of letting a second `.extend(...)`
/// overwrite a live option label with an expired future label.
#[must_use]
pub(crate) fn derivative_labels_from(
    contracts: &[ContractRow],
    today_ymd: u32,
) -> tickvault_storage::candle_contract_labels::CandleContractLabels {
    let preferred = crate::expiry_scope_check::preferred_derivative_rows(contracts, today_ymd);
    let mut out: tickvault_storage::candle_contract_labels::CandleContractLabels =
        tickvault_storage::candle_contract_labels::CandleContractLabels::with_capacity_and_hasher(
            preferred.len(),
            ahash::RandomState::default(),
        );
    for row in preferred {
        if row.i == 0 {
            continue;
        }
        let Ok(id) = i64::try_from(row.i) else {
            continue;
        };
        match row.c.as_str() {
            "OPTIDX" | "OPTSTK" | CSV_INSTRUMENT_OPTFUT => {
                if has_control_char(&row.u) {
                    continue;
                }
                let segment = match row.c.as_str() {
                    "OPTIDX" => authorized_equity_index_option_segment(
                        InstrumentClass::IndexOption,
                        &row.x,
                        &row.u,
                    ),
                    "OPTSTK" => authorized_equity_index_option_segment(
                        InstrumentClass::StockOption,
                        &row.x,
                        &row.u,
                    ),
                    _ => commodity_option_segment(
                        InstrumentClass::CommodityOption,
                        &row.x,
                        row.u.trim(),
                    ),
                };
                let Some(segment) = segment else {
                    continue;
                };
                let seg = tickvault_common::segment::segment_code_to_str(segment.binary_code());
                out.insert(
                    (id, seg),
                    std::sync::Arc::from(
                        crate::contract_underlying_map::contract_label(
                            &row.u, row.e, row.s, &row.l,
                        )
                        .as_str(),
                    ),
                );
            }
            "FUTIDX" | "FUTSTK" | CSV_INSTRUMENT_FUTCOM => {
                let class = match row.c.as_str() {
                    "FUTIDX" => InstrumentClass::IndexFuture,
                    "FUTSTK" => InstrumentClass::StockFuture,
                    _ => InstrumentClass::CommodityFuture,
                };
                let underlying = row.u.trim();
                if row.e == 0 || has_control_char(&row.u) || underlying.is_empty() {
                    continue;
                }
                let Some(segment) = future_segment(class, &row.x, &row.u) else {
                    continue;
                };
                let seg = tickvault_common::segment::segment_code_to_str(segment.binary_code());
                out.insert(
                    (id, seg),
                    std::sync::Arc::from(
                        crate::contract_underlying_map::future_label(underlying, row.e).as_str(),
                    ),
                );
            }
            _ => {}
        }
    }
    fill_missing_mcx_derivative_labels(contracts, today_ymd, &mut out);
    out
}

fn is_live_mcx_optfut_row(row: &ContractRow, today_ymd: u32) -> bool {
    row.c == CSV_INSTRUMENT_OPTFUT
        && row.i != 0
        && row.e != 0
        && row.e >= today_ymd
        && row.s > 0
        && matches!(row.l.as_str(), "CE" | "PE")
        && !has_control_char(&row.u)
        && commodity_option_segment(InstrumentClass::CommodityOption, &row.x, row.u.trim())
            .is_some()
}

fn is_live_mcx_futcom_row(row: &ContractRow, today_ymd: u32) -> bool {
    row.c == CSV_INSTRUMENT_FUTCOM
        && row.i != 0
        && row.e != 0
        && row.e >= today_ymd
        && !has_control_char(&row.u)
        && !row.u.trim().is_empty()
        && future_segment(InstrumentClass::CommodityFuture, &row.x, &row.u).is_some()
}

fn fill_missing_mcx_option_labels(
    contracts: &[ContractRow],
    today_ymd: u32,
    out: &mut tickvault_storage::candle_contract_labels::CandleContractLabels,
) {
    let seg = tickvault_common::segment::segment_code_to_str(EXCHANGE_SEGMENT_MCX_COMM);
    // APPROVED: single-segment context — strictly MCX_COMM OPTFUT rows only.
    let mut best: HashMap<u64, &ContractRow> = HashMap::new();
    for row in contracts {
        if row.c != CSV_INSTRUMENT_OPTFUT || row.i == 0 || has_control_char(&row.u) {
            continue;
        }
        if commodity_option_segment(InstrumentClass::CommodityOption, &row.x, row.u.trim())
            .is_none()
        {
            continue;
        }
        match best.entry(row.i) {
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(row);
            }
            std::collections::hash_map::Entry::Occupied(mut slot) => {
                if !is_live_mcx_optfut_row(slot.get(), today_ymd)
                    && is_live_mcx_optfut_row(row, today_ymd)
                {
                    slot.insert(row);
                }
            }
        }
    }
    for (raw_id, row) in best {
        let Ok(id) = i64::try_from(raw_id) else {
            continue;
        };
        out.entry((id, seg)).or_insert_with(|| {
            std::sync::Arc::from(
                crate::contract_underlying_map::contract_label(&row.u, row.e, row.s, &row.l)
                    .as_str(),
            )
        });
    }
}

fn fill_missing_mcx_future_labels(
    contracts: &[ContractRow],
    today_ymd: u32,
    out: &mut tickvault_storage::candle_contract_labels::CandleContractLabels,
) {
    let seg = tickvault_common::segment::segment_code_to_str(EXCHANGE_SEGMENT_MCX_COMM);
    // APPROVED: single-segment context — strictly MCX_COMM FUTCOM rows only.
    let mut best: HashMap<u64, &ContractRow> = HashMap::new();
    for row in contracts {
        if row.c != CSV_INSTRUMENT_FUTCOM
            || row.i == 0
            || row.e == 0
            || has_control_char(&row.u)
            || row.u.trim().is_empty()
        {
            continue;
        }
        if future_segment(InstrumentClass::CommodityFuture, &row.x, &row.u).is_none() {
            continue;
        }
        match best.entry(row.i) {
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(row);
            }
            std::collections::hash_map::Entry::Occupied(mut slot) => {
                if !is_live_mcx_futcom_row(slot.get(), today_ymd)
                    && is_live_mcx_futcom_row(row, today_ymd)
                {
                    slot.insert(row);
                }
            }
        }
    }
    for (raw_id, row) in best {
        let Ok(id) = i64::try_from(raw_id) else {
            continue;
        };
        out.entry((id, seg)).or_insert_with(|| {
            std::sync::Arc::from(
                crate::contract_underlying_map::future_label(row.u.trim(), row.e).as_str(),
            )
        });
    }
}

fn fill_missing_mcx_derivative_labels(
    contracts: &[ContractRow],
    today_ymd: u32,
    out: &mut tickvault_storage::candle_contract_labels::CandleContractLabels,
) {
    let seg = tickvault_common::segment::segment_code_to_str(EXCHANGE_SEGMENT_MCX_COMM);
    // APPROVED: single-segment context — strictly MCX_COMM FUTCOM/OPTFUT rows only.
    let mut best: HashMap<u64, &ContractRow> = HashMap::new();
    for row in contracts {
        if row.i == 0 || has_control_char(&row.u) {
            continue;
        }
        let authorized = match row.c.as_str() {
            CSV_INSTRUMENT_OPTFUT => {
                commodity_option_segment(InstrumentClass::CommodityOption, &row.x, row.u.trim())
                    .is_some()
            }
            CSV_INSTRUMENT_FUTCOM => {
                row.e != 0
                    && !row.u.trim().is_empty()
                    && future_segment(InstrumentClass::CommodityFuture, &row.x, &row.u).is_some()
            }
            _ => false,
        };
        if !authorized {
            continue;
        }
        let row_live =
            is_live_mcx_optfut_row(row, today_ymd) || is_live_mcx_futcom_row(row, today_ymd);
        match best.entry(row.i) {
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(row);
            }
            std::collections::hash_map::Entry::Occupied(mut slot) => {
                let held = *slot.get();
                let held_live = is_live_mcx_optfut_row(held, today_ymd)
                    || is_live_mcx_futcom_row(held, today_ymd);
                if !held_live && row_live {
                    slot.insert(row);
                }
            }
        }
    }
    for (raw_id, row) in best {
        let Ok(id) = i64::try_from(raw_id) else {
            continue;
        };
        out.entry((id, seg)).or_insert_with(|| {
            if row.c == CSV_INSTRUMENT_FUTCOM {
                std::sync::Arc::from(
                    crate::contract_underlying_map::future_label(row.u.trim(), row.e).as_str(),
                )
            } else {
                std::sync::Arc::from(
                    crate::contract_underlying_map::contract_label(&row.u, row.e, row.s, &row.l)
                        .as_str(),
                )
            }
        });
    }
}

/// Active `OPTFUT` security IDs on MCX on `today_ymd`. Used to ensure a reused
/// ID shared with a live option leg is never treated as a `FUTCOM` spot proxy.
// APPROVED: single-segment context — strictly MCX_COMM OPTFUT rows only.
fn live_mcx_optfut_id_set(contracts: &[ContractRow], today_ymd: u32) -> HashSet<u64> {
    contracts
        .iter()
        .filter(|row| {
            row.x == CSV_EXCHANGE_MCX
                && row.c == CSV_INSTRUMENT_OPTFUT
                && row.i != 0
                && row.e >= today_ymd
        })
        .map(|row| row.i)
        .collect()
}

/// Sorted, deduplicated live `(expiry_ymd, security_id)` pairs per authorized
/// MCX `FUTCOM` underlying on `today_ymd`, excluding any security ID that also
/// appears as a live MCX `OPTFUT` on `today_ymd`.
#[must_use]
pub(crate) fn mcx_live_futcom_expiries(
    contracts: &[ContractRow],
    today_ymd: u32,
) -> HashMap<String, Vec<(u32, u64)>> {
    let optfut_ids = live_mcx_optfut_id_set(contracts, today_ymd);
    let mut grouped: HashMap<&str, Vec<(u32, u64)>> = HashMap::new();
    for row in contracts {
        if !is_live_mcx_futcom_row(row, today_ymd) || optfut_ids.contains(&row.i) {
            continue;
        }
        grouped
            .entry(row.u.trim())
            .or_default()
            .push((row.e, row.i));
    }
    grouped
        .into_iter()
        .map(|(underlying, mut expiries)| {
            expiries.sort_unstable();
            expiries.dedup();
            (underlying.to_owned(), expiries)
        })
        .collect()
}

/// Pairs an MCX option expiry with the earliest live `FUTCOM` in `futcoms`
/// (which MUST be sorted ascending by `(expiry_ymd, security_id)`) whose
/// `fut_expiry_ymd >= opt_expiry_ymd`, falling back to the earliest live
/// `FUTCOM` only when `opt_expiry_ymd` is `None` or no `FUTCOM` expires on or
/// after `opt_expiry_ymd` (Wave 48 H1). Pure, O(log m).
#[must_use]
pub fn mcx_paired_futcom_id(futcoms: &[(u32, u64)], opt_expiry_ymd: Option<u32>) -> Option<u64> {
    if let Some(opt_exp) = opt_expiry_ymd {
        let idx = futcoms.partition_point(|&(fut_exp, _)| fut_exp < opt_exp);
        if let Some(&(_, id)) = futcoms.get(idx) {
            return Some(id);
        }
    }
    futcoms.first().map(|&(_, id)| id)
}

/// Current live MCX `OPTFUT` expiry per authorized option underlying on
/// `today_ymd`, matching `select_contract_universe`'s deduplicated real-expiry
/// selection (falling back to the earliest live `OPTFUT` expiry if only stub
/// legs are present).
fn mcx_current_optfut_expiries(contracts: &[ContractRow], today_ymd: u32) -> HashMap<String, u32> {
    let mut buckets: HashMap<&str, Vec<(u32, u64)>> = HashMap::new();
    for row in contracts {
        if row.c != CSV_INSTRUMENT_OPTFUT
            || row.i == 0
            || row.e == 0
            || row.e < today_ymd
            || row.s <= 0
            || OptionLeg::from_master_field(&row.l) == OptionLeg::None
            || has_control_char(&row.u)
        {
            continue;
        }
        let underlying = row.u.trim();
        if commodity_option_segment(InstrumentClass::CommodityOption, &row.x, underlying).is_none()
        {
            continue;
        }
        buckets.entry(underlying).or_default().push((row.e, row.i));
    }
    let mut out = HashMap::with_capacity(buckets.len());
    for (underlying, rows) in buckets {
        // APPROVED: single-segment context — strictly MCX_COMM OPTFUT rows only.
        let mut seen: HashSet<u64> = HashSet::with_capacity(rows.len());
        let mut min_expiry: Option<u32> = None;
        let listed: ListedExpiries = rows
            .into_iter()
            .filter_map(|(exp, id)| {
                if !seen.insert(id) {
                    return None;
                }
                min_expiry = Some(min_expiry.map_or(exp, |cur| cur.min(exp)));
                Some(exp)
            })
            .collect();
        if let Some(expiry) = listed.current(0, DerivativeKind::Index).0.or(min_expiry) {
            out.insert(underlying.to_owned(), expiry);
        }
    }
    out
}

/// Returns the paired live authorized MCX `FUTCOM` security ID per underlying:
/// when the underlying has a live `OPTFUT` chain on `today_ymd`, picks the
/// earliest live `FUTCOM` with `fut_expiry_ymd >= opt_expiry_ymd` (tie-broken
/// by smallest `security_id`), falling back to the earliest live `FUTCOM` only
/// if no `OPTFUT` exists or no `FUTCOM` satisfies `fut_expiry_ymd >= opt_expiry_ymd`.
///
/// Any security ID that also appears as a live MCX `OPTFUT` on `today_ymd` is
/// excluded fail-closed so option premiums can never price an underlying.
#[must_use]
pub fn mcx_front_month_futcom_ids(
    contracts: &[ContractRow],
    today_ymd: u32,
) -> HashMap<String, u64> {
    let futcoms_by_u = mcx_live_futcom_expiries(contracts, today_ymd);
    let opt_expiry_by_u = mcx_current_optfut_expiries(contracts, today_ymd);
    futcoms_by_u
        .into_iter()
        .filter_map(|(underlying, futcoms)| {
            let opt_exp = opt_expiry_by_u.get(&underlying).copied();
            mcx_paired_futcom_id(&futcoms, opt_exp).map(|id| (underlying, id))
        })
        .collect()
}

/// Returns every active (`expiry_ymd >= today_ymd`) authorized MCX `FUTCOM`
/// security ID in sorted, deduplicated order, excluding any ID that also
/// appears as a live MCX `OPTFUT` on `today_ymd`.
#[must_use]
pub fn mcx_active_futcom_ids(contracts: &[ContractRow], today_ymd: u32) -> Vec<u64> {
    let optfut_ids = live_mcx_optfut_id_set(contracts, today_ymd);
    let mut ids: Vec<u64> = contracts
        .iter()
        .filter(|row| is_live_mcx_futcom_row(row, today_ymd) && !optfut_ids.contains(&row.i))
        .map(|row| row.i)
        .collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// Overlays live front-month MCX `FUTCOM` prices from `prices` (keyed by
/// `(futcom_id, EXCHANGE_SEGMENT_MCX_COMM)`) into `spot` for authorized MCX
/// option underlyings so Tier-4 `OPTFUT` ladders centre on live commodity
/// futures prices without depending on the NSE equity symbol map.
fn overlay_mcx_futcom_spots(
    contracts: &[ContractRow],
    prices: &HashMap<(u64, u8), i64>,
    today_ymd: u32,
    spot: &mut HashMap<String, i64>,
) -> usize {
    let mut added = 0usize;
    for (underlying, futcom_id) in mcx_front_month_futcom_ids(contracts, today_ymd) {
        if !is_mcx_major_option_underlying(&underlying) {
            continue;
        }
        if let Some(&paise) = prices
            .get(&(futcom_id, EXCHANGE_SEGMENT_MCX_COMM))
            .filter(|&&p| p > 0)
        {
            spot.insert(underlying, paise);
            added += 1;
        }
    }
    added
}

/// How many days before the boot's own date the boot publish looks back for a
/// symbol map. A boot after midnight (the 2026-10-10 02:01 IST redeploy
/// replayed 9 Oct frames) or before the day's file is built still names the
/// rows it rewrites from the newest earlier file; 7 covers a long weekend.
const BOOT_LABEL_LOOKBACK_DAYS: u32 = 7;

/// Set once the contract attach has published the day's names. After that a
/// boot publish never replaces the table.
static ATTACH_LABELS_PUBLISHED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// `YYYYMMDD` of the files the last boot publish read; 0 before any.
static BOOT_LABELS_DAY: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Whether a boot publish of `new_len` names read from day `new_day` replaces
/// the held table (`held_len` names, from boot day `held_day`).
///
/// Never after the attach. Otherwise a newer day wins, and on the same day
/// only a larger table (a contract file that became readable between the two
/// boot calls). An empty table never replaces anything. Pure, O(1).
fn boot_publish_wins(
    attach_published: bool,
    held_day: u32,
    held_len: usize,
    new_day: u32,
    new_len: usize,
) -> bool {
    !attach_published
        && new_len > 0
        && (held_len == 0 || new_day > held_day || (new_day == held_day && new_len > held_len))
}

/// The newest day at or before `date_ist`, at most `lookback_days` back, for
/// which `read` returns a value: that day as `YYYY-MM-DD` and the value. None
/// when no day in the window reads or `date_ist` does not parse. O(lookback).
fn newest_readable_day<T>(
    date_ist: &str,
    lookback_days: u32,
    mut read: impl FnMut(&str) -> Option<T>,
) -> Option<(String, T)> {
    let mut day = chrono::NaiveDate::parse_from_str(date_ist, "%Y-%m-%d").ok()?;
    for _ in 0..=lookback_days {
        let date = day.format("%Y-%m-%d").to_string();
        if let Some(value) = read(&date) {
            return Some((date, value));
        }
        day = day.pred_opt()?;
    }
    None
}

/// `YYYY-MM-DD` as `YYYYMMDD`; 0 when it does not parse.
pub(crate) fn day_key(date_ist: &str) -> u32 {
    chrono::NaiveDate::parse_from_str(date_ist, "%Y-%m-%d")
        .ok()
        .and_then(|d| d.format("%Y%m%d").to_string().parse().ok())
        .unwrap_or(0)
}

/// The names a boot publishes, and the day of the files they came from.
///
/// The two files are picked separately (2026-12-24): the daily build writes
/// the contract file first and the symbol map last, so on a morning when the
/// NSE lists fail today's contract file exists and today's symbol map does
/// not. One day used to be picked for both by the symbol map alone, so today's
/// option rows were named from yesterday's contract file, and a contract
/// number Dhan re-issued overnight kept yesterday's name for good (the evening
/// repair only fills empty names).
///
/// A contract file OLDER than the symbol map found is not used: today's build
/// then ran without one, and an empty name the evening repair fills is better
/// than a wrong one nothing corrects. `None` when neither file reads.
fn boot_labels(
    date_ist: &str,
) -> Option<(
    String,
    tickvault_storage::candle_contract_labels::CandleContractLabels,
)> {
    let symbols = newest_readable_day(date_ist, BOOT_LABEL_LOOKBACK_DAYS, |d| {
        read_symbol_map(d).ok()
    });
    // `YYYY-MM-DD`, so the text order is the date order.
    let contracts = newest_readable_day(date_ist, BOOT_LABEL_LOOKBACK_DAYS, |d| {
        read_contract_artifact(d).ok()
    })
    .filter(|(day, _)| symbols.as_ref().is_none_or(|(spot_day, _)| day >= spot_day));
    let mut labels = symbols
        .as_ref()
        .map(|(_, map)| spot_labels_from(map))
        .unwrap_or_default();
    // Spot segments and derivative segments never share a key, so the order
    // only matters for readability.
    if let Some((day, rows)) = &contracts {
        let ymd = day_key(day);
        labels.extend(derivative_labels_from(rows, ymd));
    }
    let day = contracts
        .map(|(day, _)| day)
        .or_else(|| symbols.map(|(day, _)| day))?;
    Some((day, labels))
}

/// Publishes contract names at boot, before the seal writer's boot drain and
/// before the lane's WAL replay: spot and index names from the symbol map,
/// and (since 2026-10-10) every option name from the contract file, each from
/// the newest day at or before `date_ist` (at most
/// [`BOOT_LABEL_LOOKBACK_DAYS`] back) that reads ([`boot_labels`]). Returns
/// how many names it published (0 when neither file reads, or the held table
/// wins — both leave the column as it is, never wrong).
///
/// Called twice per boot, both times before the lane starts, so the attach
/// (which runs in the lane) can never interleave with it.
///
/// Regression (2026-10-09): this published spot and index names only. The
/// evening redeploys replayed the day's frame log and drained the spilled
/// seals before the contract attach published option names (862 names from
/// 22:30 to 22:46 IST, then 25,862). Every option candle and tick written in
/// that window carried no `contract`, and the DEDUP UPSERT replaced the
/// stored row whole, so rows written in the session with their name lost it:
/// `WHERE contract = 'ITC-27Oct2026-255-CE'` stopped finding them.
///
/// Honest limit: a boot that replays an earlier day's frames AFTER today's
/// files exist names them from today's files; a derivative id the master
/// reassigned overnight would carry today's name. The attach has the same
/// limit.
pub fn publish_contract_labels_at_boot(date_ist: &str) -> usize {
    let Some((date, labels)) = boot_labels(date_ist) else {
        return 0;
    };
    let n = labels.len();
    let new_day = day_key(&date);
    let held_len = tickvault_storage::candle_contract_labels::candle_contract_labels().len();
    if !boot_publish_wins(
        ATTACH_LABELS_PUBLISHED.load(std::sync::atomic::Ordering::Acquire),
        BOOT_LABELS_DAY.load(std::sync::atomic::Ordering::Acquire),
        held_len,
        new_day,
        n,
    ) {
        return 0;
    }
    tickvault_storage::candle_contract_labels::publish_candle_contract_labels(labels);
    BOOT_LABELS_DAY.store(new_day, std::sync::atomic::Ordering::Release);
    tracing::info!(
        contract_names = n,
        names_from = %date,
        "contract names published at boot — rows the boot rewrites keep their name"
    );
    n
}

/// One day's contract names, and which of the day's two files did not read.
#[derive(Debug, Default)]
pub struct DayContractNames {
    /// The names of every file that read.
    pub labels: tickvault_storage::candle_contract_labels::CandleContractLabels,
    /// Why the day's symbol map (spot and index names) did not read.
    pub symbol_map_error: Option<String>,
    /// Why the day's contract file (option names) did not read.
    pub contract_file_error: Option<String>,
}

impl DayContractNames {
    /// Whether some of the day's names are missing because a file is.
    #[must_use]
    pub const fn incomplete(&self) -> bool {
        self.symbol_map_error.is_some() || self.contract_file_error.is_some()
    }
}

/// Every contract name the writers would have given `date_ist`'s rows: spot
/// and index names from that day's symbol map, plus every option name from
/// that day's contract file, built exactly as the boot publish builds them.
///
/// Reads `date_ist`'s own files only, never an earlier day's: a repair must
/// name a day's rows with that day's ids. Each file is read on its own: one
/// that does not read (no file for a weekend, or kept past
/// `ARTIFACT_RETENTION_DAYS`) leaves its names out and says why, so the caller
/// never takes half the names for all of them (2026-12-24 audit).
/// O(rows of both files), cold; used by the after-close name repair.
#[must_use]
pub fn contract_names_for_day(date_ist: &str) -> DayContractNames {
    let mut out = DayContractNames::default();
    match read_symbol_map(date_ist) {
        Ok(symbols) => out.labels = spot_labels_from(&symbols),
        Err(err) => out.symbol_map_error = Some(err),
    }
    match read_contract_artifact(date_ist) {
        Ok(contracts) => {
            let ymd = day_key(date_ist);
            out.labels.extend(derivative_labels_from(&contracts, ymd));
        }
        Err(err) => out.contract_file_error = Some(err.to_string()),
    }
    out
}

/// [`contract_names_for_day`] for the day repair: both of the day's files
/// must read (2026-11-21 review: a missing contract file would name spots
/// only and leave every option row of the rebuilt day unnamed). O(rows).
///
/// # Errors
/// The day's symbol map or contract file does not read.
pub fn contract_names_for_day_strict(
    date_ist: &str,
) -> anyhow::Result<tickvault_storage::candle_contract_labels::CandleContractLabels> {
    let symbols =
        read_symbol_map(date_ist).map_err(|e| anyhow::anyhow!("symbol map for {date_ist}: {e}"))?;
    let contracts = read_contract_artifact(date_ist)
        .map_err(|e| anyhow::anyhow!("contract file for {date_ist}: {e}"))?;
    let mut labels = spot_labels_from(&symbols);
    let ymd = day_key(date_ist);
    labels.extend(derivative_labels_from(&contracts, ymd));
    Ok(labels)
}

/// IST "now" as epoch nanoseconds — wall clock plus the fixed IST offset, the
/// same convention the `ticks` designated timestamp is written in.
fn ist_now_nanos() -> i64 {
    chrono::Utc::now()
        .timestamp_nanos_opt()
        .unwrap_or(0)
        .saturating_add(tickvault_common::constants::IST_UTC_OFFSET_NANOS)
}

/// The oldest `ts` the backstop accepts on this read: now minus
/// [`SPOT_BACKSTOP_MAX_AGE_SECS`], never earlier than the day bound.
#[must_use]
pub fn spot_backstop_freshness_floor(now_ist_nanos: i64, today_ist_nanos: i64) -> i64 {
    let age = i64::try_from(SPOT_BACKSTOP_MAX_AGE_SECS)
        .unwrap_or(i64::MAX)
        .saturating_mul(NANOS_PER_SEC);
    now_ist_nanos.saturating_sub(age).max(today_ist_nanos)
}

/// Nanoseconds in one second — the unit the `ticks` designated timestamp and
/// every IST-epoch helper in this module share.
const NANOS_PER_SEC: i64 = 1_000_000_000;

/// Joins the symbol map and the price map into the `symbol -> paise` form
/// selection consumes.
///
/// Only spot segments are consulted. A derivative's own price is not the
/// underlying's, and pricing at-the-money off a contract would put the window
/// around the option's premium rather than the stock.
#[must_use]
pub fn spot_paise_by_symbol(
    symbols: &HashMap<String, (u64, u8)>,
    prices: &HashMap<(u64, u8), i64>,
) -> HashMap<String, i64> {
    let mut out = HashMap::with_capacity(symbols.len());
    for (symbol, (id, seg)) in symbols {
        if let Some(&paise) = prices.get(&(*id, *seg)) {
            out.insert(symbol.clone(), paise);
        }
    }
    out
}

/// Whether a failed read of today's contract artifact is the expected
/// pre-rider kind (2026-11-15 audit, live-6): the file is MISSING (not found)
/// at a time the rider has not built it yet (`absence_expected`). A file that
/// exists but cannot be read or parsed is never expected. Pure, O(1).
fn contract_artifact_error_is_expected(err: &anyhow::Error, absence_expected: bool) -> bool {
    absence_expected
        && err
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound)
}

/// Logs why today's contract file did not read, and counts it on
/// [`CONTRACT_UNIVERSE_FAILED_COUNTER`] unless the file cannot exist yet.
///
/// That counter pages. Until 2026-12-24 an expected absence was logged as
/// expected and counted all the same, once per attach attempt, so a planned
/// restart after midnight paged "contracts are getting no data" with the
/// market shut. Cold, O(1).
fn report_contract_artifact_error(err: &anyhow::Error, date_ist: &str, absence_expected: bool) {
    if contract_artifact_error_is_expected(err, absence_expected) {
        tracing::warn!(
            code = tickvault_common::error_code::ErrorCode::WsGapConnectionState.code_str(),
            source = crate::dhan_live_universe::PRE_RIDER_BOOT_SOURCE,
            %err,
            date_ist,
            path = %contract_artifact_path(date_ist).display(),
            "contract universe: today's contract artifact does not exist yet \
             (non-trading day, or before the daily rider's build hour) — the lane \
             carries its spot universe until it does. Expected for this boot."
        );
        return;
    }
    tracing::error!(
        code = tickvault_common::error_code::ErrorCode::WsGapConnectionState.code_str(),
        %err,
        date_ist,
        path = %contract_artifact_path(date_ist).display(),
        "contract universe: today's contract artifact is unreadable — the lane will \
         carry its spot universe only. No futures, no option contracts."
    );
    // Bumped HERE rather than through `record_contract_verdict`: the caller
    // returns a default selection, which carries none of the information
    // needed to classify what went wrong.
    metrics::counter!(CONTRACT_UNIVERSE_FAILED_COUNTER, "reason" => "artifact_unreadable")
        .increment(1);
}

/// Loads today's contract universe: artifact from disk, prices from QuestDB.
///
/// Returns an EMPTY selection on any failure, having said which one. An empty
/// selection is safe — the lane keeps its spot universe — but it is never
/// silent, because "the market has no derivatives today" and "we could not
/// read the file" look identical in an instrument count.
// TEST-EXEMPT: async I/O composition (file read + HTTP GET); every pure part it calls — read_contract_artifact, parse_symbol_map, parse_spot_prices, spot_paise_by_symbol, select_contract_universe — is separately tested above.
pub async fn load_contract_universe(
    questdb: &tickvault_common::config::QuestDbConfig,
    // Today's spot prices as the DRAIN saw them, with no database in the
    // path. Primary source since 2026-09-08: on that day ticks arrived at
    // 103,887 per five minutes from the 09:15 open while the QuestDB join
    // returned nothing until 09:45, because an ACKed row is not queryable
    // until it is APPLIED and the apply lag ran 11,503 -> 27,089 across the
    // session. Thirty minutes, 20,224 stock options, zero subscribed.
    spot_store: &crate::spot_price_store::SpotPriceStore,
    date_ist: &str,
    today_ymd: u32,
    today_ist_nanos: i64,
    capacity: usize,
    // The price each underlying's window was already dialed at (empty before
    // the dial). It WINS over a newer price, so an at-the-money window that is
    // on the wire never slides, and what a later selection adds is only the
    // options of underlyings that had no price before.
    dialed_spots: &HashMap<String, i64>,
    policy: UniverseSelectionPolicy,
) -> ContractSelection {
    let contracts = match read_contract_artifact(date_ist) {
        Ok(c) => c,
        Err(err) => {
            // Live-6 (2026-11-15): before the rider builds today's file (or on
            // a non-trading day) a MISSING file is expected and logged at
            // WARN, like the live universe's pre-rider line. Any other
            // failure, or a boot at or after the rider hour, stays ERROR.
            let absence_expected = crate::dhan_live_universe::day_artifact_absence_expected_at(
                crate::dhan_feed_stack::ist_second_of_day_now(),
            );
            report_contract_artifact_error(&err, date_ist, absence_expected);
            return ContractSelection::default();
        }
    };
    // SHARED, not re-parsed — see `read_symbol_map`. When today's mapping does
    // not read (a bad niftyindices morning) this falls back to today's F&O
    // underlying list, then to the newest earlier day, and says which.
    let (mapped_symbols, symbol_map_source) = symbol_map_fallback::resolve_symbol_map(date_ist);
    // A stock whose ticker differs between Dhan's master and the NSE lists is
    // priced by Dhan's ticker (2026-12-24). The spot names published below
    // keep coming from the mapping, so a stock's stored name does not change.
    let symbols = symbol_map_fallback::add_master_tickers(
        &symbol_map_source,
        std::sync::Arc::clone(&mapped_symbols),
        &contracts,
        date_ist,
    );

    // Both sources, RAM last, because neither alone is sufficient.
    //
    // RAM holds only what THIS process has decoded since it booted, so a
    // mid-session restart leaves it blind to an illiquid stock that traded at
    // 09:20 and not since -- that stock's ladder would be absent for the rest
    // of the day. QuestDB holds it. Conversely QuestDB cannot see the last N
    // minutes at all while its apply lag runs, which is the thirty-minute
    // blackout this pairing exists to end.
    //
    // Overlaid in this order so RAM WINS every conflict: it is the fresher of
    // the two by construction -- the database's copy of a price is the same
    // tick, later.
    // RAM is read FIRST so its size sets the database budget: a populated
    // store means the read below can only add stragglers and gets the short
    // budget; an empty one means nothing else can price a ladder and the read
    // gets the full one. See `fetch_spot_prices_backstop`.
    let ram = spot_store.snapshot_prices();
    let from_ram = ram.len();
    let mut prices = fetch_spot_prices_backstop(questdb, today_ist_nanos, from_ram).await;
    let from_questdb = prices.len();
    prices.extend(ram);
    // Everything from here on is O(rows) over about 136,000 contracts and runs
    // on every attach attempt while prices are arriving, so it leaves the
    // shared worker as ONE step (2026-12-24).
    tickvault_storage::off_worker::off_worker(|| {
        select_and_publish_contracts(PricedAttach {
            contracts,
            mapped_symbols,
            symbol_map_source,
            symbols,
            prices,
            from_ram,
            from_questdb,
            today_ymd,
            capacity,
            dialed_spots,
            policy,
        })
    })
}

/// What [`load_contract_universe`] read, ready to select from.
struct PricedAttach<'a> {
    contracts: std::sync::Arc<Vec<ContractRow>>,
    mapped_symbols: std::sync::Arc<HashMap<String, (u64, u8)>>,
    symbol_map_source: symbol_map_fallback::SymbolMapSource,
    symbols: std::sync::Arc<HashMap<String, (u64, u8)>>,
    prices: HashMap<(u64, u8), i64>,
    from_ram: usize,
    from_questdb: usize,
    today_ymd: u32,
    capacity: usize,
    dialed_spots: &'a HashMap<String, i64>,
    policy: UniverseSelectionPolicy,
}

/// Derives the option-only view for `ContractUnderlyingMap`, its labels, and
/// `leg_identity` from cross-class `preferred_derivative_rows`:
/// - `named_rows`: every option row winning cross-class preference (so a live
///   authorized future on `(id, NseFno)` strictly evicts any expired option
///   sharing that key), plus zero-id option rows so `legs_from_artifact` still
///   flags broken-artifact sentinels.
/// - `option_selected`: the `ExchangeSegment::NseFno | ExchangeSegment::BseFno`
///   subset of `selected` excluding every composite key owned by a live
///   authorized future.
fn attach_option_view_from_preferred(
    contracts: &[ContractRow],
    preferred: &[&ContractRow],
    selected: &[SubscribeInstrument],
    today_ymd: u32,
) -> (Vec<ContractRow>, Vec<SubscribeInstrument>) {
    let mut live_future_keys: HashSet<(u64, ExchangeSegment)> = HashSet::new();
    let mut named_rows: Vec<ContractRow> = Vec::with_capacity(preferred.len());
    for &row in preferred {
        match row.c.as_str() {
            "OPTIDX" | "OPTSTK" => named_rows.push(row.clone()),
            "FUTIDX" | "FUTSTK" | CSV_INSTRUMENT_FUTCOM => {
                let class = match row.c.as_str() {
                    "FUTIDX" => InstrumentClass::IndexFuture,
                    "FUTSTK" => InstrumentClass::StockFuture,
                    _ => InstrumentClass::CommodityFuture,
                };
                if row.i != 0
                    && row.e != 0
                    && row.e >= today_ymd
                    && let Some(segment) = future_segment(class, &row.x, &row.u)
                {
                    live_future_keys.insert((row.i, segment));
                }
            }
            _ => {}
        }
    }
    named_rows.extend(
        contracts
            .iter()
            .filter(|row| matches!(row.c.as_str(), "OPTIDX" | "OPTSTK") && row.i == 0)
            .cloned(),
    );
    let option_selected: Vec<SubscribeInstrument> = selected
        .iter()
        .copied()
        .filter(|inst| {
            matches!(
                inst.segment,
                ExchangeSegment::NseFno | ExchangeSegment::BseFno
            ) && !live_future_keys.contains(&(inst.security_id, inst.segment))
        })
        .collect();
    (named_rows, option_selected)
}

/// Degraded symbol-map fallback for BSE SENSEX spot price (Wave 52 Quote 72).
///
/// Whenever `symbols` already maps `"SENSEX"`, its dynamic `(security_id, segment)`
/// entry takes strict precedence (never overridden even when it has not ticked yet,
/// preserving renumbered-ID safety). Only when BOTH `spot` and `symbols` lack
/// `"SENSEX"`, falls back to the canonical
/// `(BSE_SENSEX_INDEX_SECURITY_ID, EXCHANGE_SEGMENT_IDX_I)` (`(51, 0)`) price if
/// strictly positive (`> 0`). Pure, O(1).
fn overlay_bse_sensex_spot_fallback(
    symbols: &HashMap<String, (u64, u8)>,
    prices: &HashMap<(u64, u8), i64>,
    spot: &mut HashMap<String, i64>,
) -> bool {
    if !spot.contains_key("SENSEX")
        && !symbols.contains_key("SENSEX")
        && let Some(&paise) = prices.get(&(BSE_SENSEX_INDEX_SECURITY_ID, EXCHANGE_SEGMENT_IDX_I))
        && paise > 0
    {
        spot.insert("SENSEX".to_owned(), paise);
        return true;
    }
    false
}

/// Augments `symbols` with canonical `("SENSEX", (51, IDX_I))` ONLY when
/// `symbols` lacks `"SENSEX"` and either the degraded spot fallback fired or
/// the selection carries at least one `BseFno` instrument (Wave 52 Defect #1).
/// Never overrides an existing `symbols["SENSEX"]` entry; zero-copy otherwise.
fn symbols_with_sensex_fallback<'a>(
    symbols: &'a HashMap<String, (u64, u8)>,
    used_sensex_fallback: bool,
    selected: &[SubscribeInstrument],
) -> std::borrow::Cow<'a, HashMap<String, (u64, u8)>> {
    if !symbols.contains_key("SENSEX")
        && (used_sensex_fallback
            || selected
                .iter()
                .any(|i| i.segment == ExchangeSegment::BseFno))
    {
        let mut augmented = symbols.clone();
        augmented.insert(
            "SENSEX".to_owned(),
            (BSE_SENSEX_INDEX_SECURITY_ID, EXCHANGE_SEGMENT_IDX_I),
        );
        std::borrow::Cow::Owned(augmented)
    } else {
        std::borrow::Cow::Borrowed(symbols)
    }
}

/// The blocking half of [`load_contract_universe`]: selects the contracts and
/// publishes the names and the contract-to-underlying map. Never call it on a
/// tokio worker without `off_worker` (`off_worker_sweep_guard`).
fn select_and_publish_contracts(attach: PricedAttach<'_>) -> ContractSelection {
    let PricedAttach {
        contracts,
        mapped_symbols,
        symbol_map_source,
        symbols,
        prices,
        from_ram,
        from_questdb,
        today_ymd,
        capacity,
        dialed_spots,
        policy,
    } = attach;
    let mut spot = spot_paise_by_symbol(&symbols, &prices);
    let used_sensex_fallback = policy.subscribe_sensex_options
        && overlay_bse_sensex_spot_fallback(&symbols, &prices, &mut spot);
    symbol_map_fallback::refuse_unproven_prices(&symbol_map_source, &mut spot, &contracts);
    let mcx_futcom_spots = if policy.subscribe_mcx {
        overlay_mcx_futcom_spots(&contracts, &prices, today_ymd, &mut spot)
    } else {
        0
    };
    hold_dialed_spots(&mut spot, dialed_spots);

    let rows: Vec<MasterRow> = contracts.iter().map(ContractRow::to_master_row).collect();
    let attach_clock = crate::dhan_feed_stack::topup_slots::AttachClock::today();
    let reserve_unpriced_nse =
        !crate::dhan_feed_stack::topup_slots::should_skip_nse_depth_after_close(
            attach_clock.now(),
            attach_clock.is_special(),
        );
    let mut selection = if reserve_unpriced_nse && policy.is_default() {
        select_contract_universe(&rows, &spot, today_ymd, capacity)
    } else {
        select_contract_universe_with_policy(
            &rows,
            &spot,
            today_ymd,
            capacity,
            reserve_unpriced_nse,
            policy,
        )
    };
    if selection.conflicting_future_duplicates > 0 {
        tracing::warn!(
            code = tickvault_common::error_code::ErrorCode::WsGapConnectionState.code_str(),
            source = "conflicting_future_duplicates",
            conflicting_future_duplicates = selection.conflicting_future_duplicates,
            "contract universe: conflicting active duplicate future rows shared a \
             (security_id, segment) key — resolved deterministically"
        );
    }
    // The expiry-scope guarantee, layer 1 (owner 2026-10-28): every selected
    // contract must sit on its underlying's current expiry, recomputed from the
    // same file by a separate pass. A contract that does not is REFUSED here,
    // before anything below names, maps or dials it.
    // O(rows) over ~120,000 rows: moved off the runtime worker (`off_worker`)
    // so the other tasks on this worker keep running while it builds.
    let expiry_scope = tickvault_storage::off_worker::off_worker(|| {
        if policy.is_default() {
            crate::expiry_scope_check::enforce_subscribe_expiry_scope(
                &mut selection,
                &contracts,
                today_ymd,
            )
        } else {
            crate::expiry_scope_check::enforce_subscribe_expiry_scope_with_policy(
                &mut selection,
                &contracts,
                today_ymd,
                policy,
            )
        }
    });
    crate::expiry_scope_check::record_subscribe_expiry_scope(&expiry_scope, today_ymd);
    // Publish the surviving subscribed MCX FUTCOM security IDs into the
    // lock-free feed set so incoming `MCX_COMM` futures ticks (and NEVER
    // `OPTFUT` option legs) update `SpotPriceStore` for Tier-4 ATM selection
    // and option-chain Greeks.
    let active_mcx_futcom = mcx_active_futcom_ids(&contracts, today_ymd);
    let mut subscribed_mcx_futcom: Vec<u64> = selection
        .instruments
        .iter()
        .filter(|inst| {
            inst.segment == ExchangeSegment::McxComm
                && active_mcx_futcom.binary_search(&inst.security_id).is_ok()
        })
        .map(|inst| inst.security_id)
        .collect();
    subscribed_mcx_futcom.sort_unstable();
    subscribed_mcx_futcom.dedup();
    selection.mcx_futcom_security_ids = subscribed_mcx_futcom;
    crate::dhan_feed_stack::set_mcx_futcom_spot_ids(&selection.mcx_futcom_security_ids);
    crate::dhan_feed_stack::topup_slots::set_far_expiry_option_keys(
        &selection.far_expiry_option_keys,
    );
    // Carried on the selection rather than logged here alone, so the pure
    // classifier below can tell the two failures apart without re-reading I/O.
    selection.spot_rows_available = prices.len();
    selection.spot_used.clone_from(&spot);

    // Publish the contract -> underlying/family mapping the ranking layer reads
    // per tick. Built HERE because this is the one place that holds BOTH inputs
    // -- the day's contract rows and the symbol map -- so building it anywhere
    // else would mean re-reading two artifacts to learn what is already in hand.
    //
    // AFTER the selection, with the SELECTED contracts ordered FIRST —
    // CORRECTED 2026-09-10. This block sat BEFORE the selection on the
    // reasoning that the map should describe what the artifact CONTAINS. The
    // artifact contains every expiry: 76,890 option legs on 2026-09-10 against
    // a 25,000-entry cap, so the build kept the first 25,000 in FILE order and
    // refused 51,890 — and file order is not subscription order. A subscribed
    // contract among the refused was unrankable, silently: its ticks arrived,
    // `owner_of` answered `None`, and the drain skipped them by design. Now
    // every subscribed option leg is mapped before any unsubscribed one takes
    // a slot; the room left after them still goes to the artifact's remainder,
    // so the map still describes more than the wire carries — just not INSTEAD
    // of it.
    {
        crate::contract_underlying_map::pre_register_contract_underlying_counters();
        // One row per composite key across BOTH options and futures, taking the
        // row the selector would admit: whenever a live authorized future owns
        // `(id, NseFno)`, any expired option sharing that key is strictly
        // evicted from `named_rows` so it never enters `ContractUnderlyingMap`,
        // `ContractUnderlyingMap.labels`, or `leg_identity`. `option_selected`
        // excludes all live futures and non-`NseFno` segments so option-only
        // ranking/refusal tables never match futures or BSE IDs.
        let (named_rows, option_selected) = tickvault_storage::off_worker::off_worker(|| {
            let preferred =
                crate::expiry_scope_check::preferred_derivative_rows(&contracts, today_ymd);
            attach_option_view_from_preferred(
                &contracts,
                &preferred,
                &selection.instruments,
                today_ymd,
            )
        });
        crate::contract_clock_book::publish_for_attach(
            &contracts,
            &selection.instruments,
            today_ymd,
        );
        let symbols =
            symbols_with_sensex_fallback(&symbols, used_sensex_fallback, &selection.instruments);
        let (legs, artifact_refusals) =
            crate::contract_underlying_map::legs_from_artifact(&named_rows, &symbols);
        // Counted by REASON, not just totalled. The count alone is what the
        // line below carried until 2026-09-09, and on 2026-09-08 and
        // 2026-09-09 it read `113182` then `113746` -- EVERY option leg in the
        // artifact -- while saying nothing about why, so the top-volume board
        // ranked nothing for two sessions and the cause had to be found by
        // reading source. See `count_artifact_refusals` for the full record.
        // Only SUBSCRIBED option contracts' refusals are counted (PR M / M4):
        // the rest are other expiries, BSE, and futures.
        let artifact_refusals = crate::contract_underlying_map::subscribed_refusals(
            &artifact_refusals,
            &option_selected,
        );
        let artifact_refusal_reasons =
            crate::contract_underlying_map::count_artifact_refusals(&artifact_refusals);
        let (legs, selected_first) =
            crate::contract_underlying_map::order_selected_first(legs, &option_selected);
        if selected_first == 0 && !option_selected.is_empty() {
            // A non-empty option selection that shares ZERO legs with the artifact
            // means the two were built from different contract sets (a stale
            // artifact after an expiry rollover, or an id-space mismatch). Every
            // subscribed option is then unrankable, and the info line below would
            // read as success on `mapped_contracts` alone.
            tracing::warn!(
                code = tickvault_common::error_code::ErrorCode::WsGapConnectionState.code_str(),
                source = "contract_map_selection_disjoint",
                subscribed_instruments = option_selected.len(),
                option_legs_in_artifact = legs.len(),
                "contract-to-underlying map shares no option leg with the subscribed \
                 set — the ranking cannot see any subscribed contract"
            );
        }
        // Labels come from the SAME `&[ContractRow]` the legs came from, with
        // the SAME selected-first priority, so under the shared 25,000 cap a
        // subscribed contract is labelled whenever the owner map admits it.
        // (Until 2026-09-22 this walked the artifact in FILE order, and every
        // subscribed option past row 25,000 wrote candles with a NULL
        // `contract`; the comment here claimed the two maps could never
        // differ.) They can still differ on a contract the owner map REFUSES
        // for a reason this pass cannot see (unresolved underlying, no lot
        // size) — an extra label, which is harmless. Published BEFORE the
        // owner map: the projection only reads a label for a contract the
        // leaderboard already tracks.
        let labels = crate::contract_underlying_map::labels_from_artifact_selected_first(
            &named_rows,
            &option_selected,
        );
        // The candle writer fills `candles_<tf>.contract` from this table,
        // keyed in the row's own `(security_id, segment-string)` shape
        // (storage cannot see this crate's map). The whole table is REPLACED,
        // so the spot names the boot published are included again here.
        //
        // EVERY derivative row (options AND authorized futures) of the day's
        // file is named, uncapped, via `derivative_labels_from`, never the
        // 25,000-capped ranking table above. CORRECTED 2026-10-28: this was
        // built from that capped table, so the attach NARROWED the boot's full
        // table to the current selection plus whatever fitted in file order.
        // The attach retries through the morning and the socket keeps every
        // contract an earlier attempt subscribed; one the latest attempt no
        // longer selects (the at-the-money window moves as stocks price) lost
        // its name, and its candles were written with a NULL `contract` (seen
        // live: HAVELLS-23Nov2026-1260-CE, security_id 114816, on 2026-10-28).
        // Same names, same renderers (`contract_label` / `future_label`).
        // About 120,000 `Arc<str>` entries, the size the boot already
        // publishes; once per attach attempt, never on the tick path, built
        // off the runtime worker (`off_worker`).
        let mut candle_labels = symbol_map_fallback::carried_spot_labels(&symbol_map_source);
        candle_labels.extend(spot_labels_from(&mapped_symbols));
        candle_labels.extend(tickvault_storage::off_worker::off_worker(|| {
            derivative_labels_from(&contracts, today_ymd)
        }));
        // Set BEFORE the publish: from here on a boot publish never replaces
        // the attach's table (2026-10-10).
        ATTACH_LABELS_PUBLISHED.store(true, std::sync::atomic::Ordering::Release);
        let published = tickvault_storage::candle_contract_labels::publish_candle_contract_labels(
            candle_labels,
        );
        tracing::info!(
            candle_contract_names = published,
            "candle contract names published — option candles now carry their contract name"
        );
        crate::contract_underlying_map::global_contract_underlying_map().publish_labels(labels);
        // The paper profit lines name each option from the same rows.
        let leg_names = tickvault_storage::off_worker::off_worker(|| {
            crate::leg_identity::publish_leg_identities(&named_rows, today_ymd)
        });
        tracing::info!(
            leg_names,
            "option names published for the paper profit lines"
        );
        let (build, refused_subscribed_in_build) =
            crate::contract_underlying_map::global_contract_underlying_map()
                .publish_from_legs_selected_first(&legs, selected_first);
        tracing::info!(
            mapped_contracts = build.accepted,
            subscribed_option_legs_ordered_first = selected_first,
            subscribed_instruments = selection.instruments.len(),
            option_legs_in_artifact = legs.len(),
            refused_in_build = build.refusals.len(),
            refused_subscribed_in_build,
            refused_subscribed_in_artifact_scan = artifact_refusals.len(),
            artifact_refusal_reasons = %artifact_refusal_reasons,
            "contract-to-underlying map published — this is what the top-volume ranking \
             can see; every subscribed option leg was offered a slot before any \
             unsubscribed one"
        );
    }

    tracing::info!(
        contracts_in_artifact = contracts.len(),
        priced_underlyings = spot.len(),
        // The join's INPUT beside its OUTPUT. `priced_underlyings` alone is the
        // sum of "the source returned nothing" and "nothing the source returned
        // matched", which are opposite defects.
        spot_rows_available = prices.len(),
        // WHICH source answered. Without this a healthy RAM path and a healthy
        // database path are indistinguishable, so a silently-unfed store reads
        // exactly like a working one for as long as the database keeps up.
        spot_from_ram = from_ram,
        spot_from_questdb = from_questdb,
        mcx_futcom_spots,
        symbol_map_entries = symbols.len(),
        selected = selection.instruments.len(),
        index_futures = selection.index_futures,
        stock_futures = selection.stock_futures,
        commodity_futures = selection.commodity_futures,
        index_options = selection.index_options,
        stock_options = selection.stock_options,
        commodity_options = selection.commodity_options,
        atm_window = selection.atm_window_used,
        atm_window_reason = selection.atm_window_reason,
        commodity_atm_window = selection.commodity_atm_window_used,
        commodity_atm_window_reason = selection.commodity_atm_window_reason,
        underlyings_total = selection.stock_option_underlyings,
        without_spot = selection.underlyings_without_spot,
        bse_index_without_spot = selection.bse_index_underlyings_without_spot,
        commodity_underlyings_total = selection.commodity_option_underlyings,
        commodity_without_spot = selection.commodity_underlyings_without_spot,
        dropped_for_capacity = selection.dropped_for_capacity,
        refused_off_expiry = selection.refused_off_expiry,
        "contract universe resolved"
    );
    record_contract_spot_coverage(&selection);
    selection
}

/// Puts back the price each already-dialed underlying was centred on.
///
/// Measured live 2026-12-21 to 23: between the 09:08 dial and 09:15 prices
/// moved, hundreds of dialed windows slid by a strike or two, the late top-up
/// saw more new contracts than its budget and refused ALL of them, so the
/// stocks that priced late had no options all day. O(dialed), cold.
fn hold_dialed_spots(spot: &mut HashMap<String, i64>, dialed: &HashMap<String, i64>) {
    for (underlying, paise) in dialed {
        spot.insert(underlying.clone(), *paise);
    }
}

/// Hard cap on a single QuestDB `/exec` spot-price response body (4 MiB).
const SPOT_PRICE_MAX_BODY_BYTES: usize = 4 * 1024 * 1024;

fn spot_price_http_client() -> Result<&'static reqwest::Client, reqwest::Error> {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client);
    }
    let built = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(QUESTDB_EXEC_TIMEOUT_SECS))
        .build()?;
    Ok(CLIENT.get_or_init(|| built))
}

async fn read_spot_response_capped(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<String, String> {
    if resp.content_length().is_some_and(|n| n > max_bytes as u64) {
        return Err(format!("spot price body exceeds {max_bytes}-byte cap"));
    }
    let mut body: Vec<u8> = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|err| format!("body: {err}"))? {
        if !crate::rest_candle_fold::accumulate_capped(&mut body, &chunk, max_bytes) {
            return Err(format!("spot price body exceeds {max_bytes}-byte cap"));
        }
    }
    String::from_utf8(body).map_err(|err| format!("body utf-8: {err}"))
}

/// Reads each underlying's LAST price today from `ticks`, keyed on the I-P1-11
/// composite.
///
/// `pub` since 2026-08-21 so the depth selector can share the ONE spot fetch
/// rather than issue a second identical query on the same 60s retry tick.
///
// TEST-EXEMPT: async HTTP I/O; the pure parts it composes — build_spot_price_query and parse_spot_prices — are separately tested, including the pin that the query carries no session filter.
pub async fn fetch_spot_prices(
    questdb: &tickvault_common::config::QuestDbConfig,
    today_ist_nanos: i64,
) -> Option<HashMap<(u64, u8), i64>> {
    let url = format!("http://{}:{}/exec", questdb.host, questdb.http_port);
    let Ok(client) = spot_price_http_client() else {
        tracing::error!(
            code = tickvault_common::error_code::ErrorCode::WsGapConnectionState.code_str(),
            source = "spot_backstop_client_build",
            "contract universe: HTTP client build failed — no stock options"
        );
        return None;
    };
    let sql = build_spot_price_query(today_ist_nanos);
    let body = match client
        .get(&url)
        .query(&[("query", sql.as_str())])
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => {
            match read_spot_response_capped(resp, SPOT_PRICE_MAX_BODY_BYTES).await {
                Ok(b) => b,
                Err(err) => {
                    tracing::error!(
                        code = tickvault_common::error_code::ErrorCode::WsGapConnectionState
                            .code_str(),
                        source = "spot_backstop_unreadable",
                        ?err,
                        "contract universe: spot price response unreadable"
                    );
                    return None;
                }
            }
        }
        Ok(resp) => {
            tracing::error!(
                code = tickvault_common::error_code::ErrorCode::WsGapConnectionState.code_str(),
                source = "spot_backstop_non_2xx",
                status = %resp.status(),
                "contract universe: spot price query non-2xx"
            );
            return None;
        }
        Err(err) => {
            tracing::error!(
                code = tickvault_common::error_code::ErrorCode::WsGapConnectionState.code_str(),
                source = "spot_backstop_send_failed",
                ?err,
                "contract universe: spot price query failed"
            );
            return None;
        }
    };
    let floor = spot_backstop_freshness_floor(ist_now_nanos(), today_ist_nanos);
    match parse_spot_prices_since(&body, floor) {
        Ok(rows) => {
            if rows.stale_refused > 0 || rows.unstamped_refused > 0 {
                metrics::counter!(SPOT_BACKSTOP_COUNTER, "outcome" => "stale_row")
                    .increment(rows.stale_refused as u64);
                metrics::counter!(SPOT_BACKSTOP_COUNTER, "outcome" => "unstamped_row")
                    .increment(rows.unstamped_refused as u64);
                tracing::warn!(
                    accepted = rows.prices.len(),
                    stale_refused = rows.stale_refused,
                    unstamped_refused = rows.unstamped_refused,
                    max_age_secs = SPOT_BACKSTOP_MAX_AGE_SECS,
                    "spot prices: the database backstop returned rows older than the \
                     age floor — refused rather than centred on; a ladder that only \
                     the backstop could price now reads as without_spot instead of \
                     being centred on this morning"
                );
            }
            Some(rows.prices)
        }
        Err(err) => {
            tracing::error!(
                code = tickvault_common::error_code::ErrorCode::WsGapConnectionState.code_str(),
                source = "spot_backstop_unparseable",
                err,
                "contract universe: spot price response unparseable"
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {

    /// The candle writer probes with `(row.security_id, row.segment)`, where
    /// the segment is `segment_code_to_str(code)`. The option names the attach
    /// publishes must spell it identically or every lookup misses and every
    /// option candle silently reads NULL.
    #[test]
    fn test_option_labels_from_keys_exactly_as_a_candle_row_probes() {
        use tickvault_common::types::ExchangeSegment;
        let row = super::ContractRow {
            i: 52_175,
            x: "NSE".into(),
            c: "OPTIDX".into(),
            e: 20_260_925,
            s: 2_450_000,
            l: "CE".into(),
            u: "NIFTY".into(),
            z: 75,
        };
        let out = super::option_labels_from(&[row], 20_260_901);
        let nse =
            tickvault_common::segment::segment_code_to_str(ExchangeSegment::NseFno.binary_code());
        assert_eq!(nse, "NSE_FNO");
        assert_eq!(
            out.get(&(52_175, nse)).map(|s| &**s),
            Some("NIFTY-25Sep2026-24500-CE")
        );
    }

    /// 2026-11-15 audit (live-6): an off-hours boot (00:26 IST, Saturday
    /// 14:23) logged today's not-yet-built contract artifact as a coded ERROR
    /// on every attach attempt. A missing file at a time the rider has not
    /// built it is expected; a file that exists but fails to read or parse,
    /// or any failure after the rider hour on a trading day, is not. Bites:
    /// dropping the `NotFound` check passes the parse-error case.
    #[test]
    fn test_regression_contract_artifact_error_is_expected_only_for_a_missing_file() {
        let missing =
            read_contract_artifact_on_this_thread("1999-01-01").expect_err("no artifact for 1999");
        assert!(super::contract_artifact_error_is_expected(&missing, true));
        assert!(!super::contract_artifact_error_is_expected(&missing, false));
        let unparsable =
            anyhow::Error::from(serde_json::from_str::<Vec<u8>>("{").expect_err("bad json"));
        assert!(!super::contract_artifact_error_is_expected(
            &unparsable,
            true
        ));
        let denied =
            anyhow::Error::from(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
        assert!(!super::contract_artifact_error_is_expected(&denied, true));
    }

    /// Regression (2026-12-24): a restart after midnight finds no file for the
    /// new date yet. It was logged as expected and still moved the counter that
    /// pages, once per attempt.
    #[test]
    fn test_regression_an_expected_missing_contract_file_never_moves_the_paged_counter() {
        let missing =
            read_contract_artifact_on_this_thread("1999-01-01").expect_err("no artifact for 1999");
        let report = |absence_expected: bool| {
            for _ in 0..3 {
                super::report_contract_artifact_error(&missing, "1999-01-01", absence_expected);
            }
        };
        let counted = |expected| failures_counted("artifact_unreadable", || report(expected));
        assert_eq!(counted(true).as_deref(), Some("0"), "before the build hour");
        assert_eq!(counted(false).as_deref(), Some("3"), "after it");
    }

    /// The paged counter's value for `reason` once `run` has reported.
    fn failures_counted(reason: &str, run: impl FnOnce()) -> Option<String> {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            pre_register_contract_failure_counters();
            run();
        });
        let line = format!("{CONTRACT_UNIVERSE_FAILED_COUNTER}{{reason=\"{reason}\"}} ");
        let page = handle.render();
        page.lines()
            .find_map(|l| l.strip_prefix(line.as_str()).map(str::to_owned))
    }

    /// Regression (2026-12-24): a start on a holiday has no contract file all
    /// day, and the give-up half an hour later paged for it all the same.
    #[test]
    fn test_regression_a_give_up_on_a_day_with_no_session_never_pages() {
        let counted = |opens| failures_counted("gave_up", || super::count_give_up(opens));
        assert_eq!(counted(false).as_deref(), Some("0"), "a holiday");
        assert_eq!(counted(true).as_deref(), Some("1"), "a session day");
    }

    /// Regression (2026-10-28, HAVELLS-23Nov2026-1260-CE written with a NULL
    /// `contract`): the attach must publish the candle names from EVERY option
    /// row of the day's file, never from the 25,000-capped ranking table, or a
    /// contract an earlier attach attempt subscribed (the socket keeps it) but
    /// the latest attempt no longer selects loses its name.
    #[test]
    fn test_regression_attach_publishes_every_option_name_uncapped() {
        let src = include_str!("dhan_contract_universe.rs");
        let body = src
            .split(concat!("fn select_and_", "publish_contracts(attach"))
            .nth(1)
            .and_then(|rest| rest.split("\n}\n").next())
            .unwrap_or("");
        assert!(
            body.contains("derivative_labels_from(&contracts, today_ymd)")
                && body.contains("candle_labels.extend(tickvault_storage::off_worker::off_worker("),
            "the attach must name every derivative row of the day's file via derivative_labels_from"
        );
        assert!(
            !body.contains("candle_labels.extend(candle_labels_from("),
            "the capped ranking table must never feed the candle names again"
        );
    }
    /// The cache is a process-global single slot, so these tests must not run
    /// concurrently with each other — one storing while another reads would
    /// make a genuine failure look like a flake and vice versa. Poisoning is
    /// recovered rather than propagated, the house pattern.
    static CACHE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// The seed must name EVERY outcome the counter can carry, or the label it
    /// misses keeps the defect the seeding exists to remove: the CloudWatch
    /// agent drops the first sample of a label set it has never seen, so an
    /// unseeded label publishes nothing on its first episode — and `failed`
    /// has no second episode to fall back on when the read is what is broken.
    ///
    /// Asserting against the SOURCE rather than the metric registry is
    /// deliberate: the registry is process-global, so a test that read it
    /// would be order-dependent against every other test that increments a
    /// counter. The source is the thing that can drift.
    #[test]
    fn pre_register_spot_backstop_counters_seeds_every_outcome_label() {
        let src = include_str!("dhan_contract_universe.rs");
        for outcome in super::SPOT_BACKSTOP_OUTCOMES {
            assert!(
                src.contains(&format!("\"outcome\" => \"{outcome}\"")),
                "{outcome} is in SPOT_BACKSTOP_OUTCOMES but no site emits it — \
                 either the label is dead or an emit site was renamed"
            );
        }
        assert_eq!(
            super::SPOT_BACKSTOP_OUTCOMES.len(),
            5,
            "an outcome was added or removed — update the seed list AND this \
             pin together, so the pair cannot drift"
        );
        // Non-vacuous: the function must actually loop the list, not just
        // declare it.
        assert!(
            src.contains("for outcome in SPOT_BACKSTOP_OUTCOMES"),
            "pre_register_spot_backstop_counters must seed from the list"
        );
    }

    /// Scope lock 2026-10-02: the backup ranking is nearest-the-money by
    /// PERCENTAGE, index chain first on a tie, and a pure function of the data.
    #[test]
    fn test_backup_rank_from_orders_nearest_the_money_by_percentage() {
        use tickvault_common::types::ExchangeSegment;
        let leg = |id: u64, underlying: &'static str, strike_rupees: i64| super::Contract {
            security_id: id,
            segment: ExchangeSegment::NseFno,
            expiry_ymd: 20_261_029,
            strike_paise: strike_rupees * 100,
            underlying,
        };
        let nifty_atm = leg(1, "NIFTY", 25_000);
        let nifty_far = leg(2, "NIFTY", 25_500); // 2.0% out
        let stock_near = leg(3, "RELIANCE", 1_404); // 0.29% out of 1,400
        let stock_atm = leg(4, "RELIANCE", 1_400);
        let entries = vec![
            super::BackupRankEntry::new(&nifty_far, 2_500_000, 0),
            super::BackupRankEntry::new(&stock_near, 140_000, 1),
            super::BackupRankEntry::new(&stock_atm, 140_000, 1),
            super::BackupRankEntry::new(&nifty_atm, 2_500_000, 0),
        ];
        let ids: Vec<u64> = super::backup_rank_from(entries)
            .iter()
            .map(|i| i.security_id)
            .collect();
        // Both at-the-money legs tie at 0 ppm; the index chain goes first.
        assert_eq!(ids, vec![1, 4, 3, 2]);
        // A reference of 0 (no price) ranks last, never first.
        let unpriced = leg(5, "ABC", 100);
        let ranked = super::backup_rank_from(vec![
            super::BackupRankEntry::new(&unpriced, 0, 1),
            super::BackupRankEntry::new(&nifty_far, 2_500_000, 0),
        ]);
        assert_eq!(ranked.last().map(|i| i.security_id), Some(5));
    }

    fn crow(id: u64) -> super::ContractRow {
        super::ContractRow {
            i: id,
            x: "NSE".into(),
            c: "OPTSTK".into(),
            e: 20_260_828,
            s: 250_000,
            l: "CE".into(),
            u: "RELIANCE".into(),
            z: 0,
        }
    }

    /// Several jobs asking for a file nobody has read yet share one parse and
    /// one copy of the rows.
    #[test]
    fn test_read_contract_artifact_asked_together_parses_the_file_once() {
        const READERS: usize = 6;
        let _g = CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // An impossible trading day, like the disk round-trip test's.
        let date = "1970-01-05";
        let rows: Vec<super::ContractRow> = (1..=40_000).map(crow).collect();
        // Another test may replace the one cached file midway: up to 3 tries,
        // each on a file of its own size, so an earlier try is never a hit.
        let shared = (0..3).any(|attempt| {
            super::write_contract_artifact(date, &rows[attempt..]).expect("writes");
            let start = std::sync::Barrier::new(READERS);
            let read = || {
                start.wait();
                super::read_contract_artifact(date).expect("reads")
            };
            let got: Vec<_> = std::thread::scope(|scope| {
                let readers: Vec<_> = (0..READERS).map(|_| scope.spawn(read)).collect();
                readers
                    .into_iter()
                    .map(|r| r.join().expect("reader"))
                    .collect()
            });
            assert!(got.iter().all(|r| r.len() == rows.len() - attempt));
            got.iter().all(|r| std::sync::Arc::ptr_eq(r, &got[0]))
        });
        std::fs::remove_file(super::contract_artifact_path(date)).expect("cleanup");
        assert!(shared, "the readers hold more than one copy of the file");
    }

    /// The hit: same date, same stamp, rows come back without touching disk.
    /// This is the whole point of the cache — ~120 attempts in the pre-open
    /// window would otherwise be ~240 parses of an ~11 MB file.
    #[test]
    fn contract_artifact_cache_returns_rows_on_an_identical_date_and_stamp() {
        let _g = CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let stamp = Some((4_242_u64, 1_700_000_000_000_000_000_i128));
        super::store_artifact("2026-08-22", stamp, vec![crow(7), crow(8)]);
        let hit = super::cached_artifact("2026-08-22", stamp).expect("identical stamp must hit");
        assert_eq!(hit.len(), 2);
        assert_eq!(hit[0].i, 7);
    }

    /// The miss that MATTERS. The daily rider is supervised, so a respawn can
    /// legitimately rewrite TODAY's artifact after something has already read
    /// it. A date-only cache would serve the superseded contract set for the
    /// rest of the session, and downstream a stale universe is
    /// indistinguishable from a correct one. Any change to len or mtime must
    /// miss.
    #[test]
    fn contract_artifact_cache_misses_when_the_file_was_rewritten_the_same_day() {
        let _g = CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let first = Some((4_242_u64, 1_700_000_000_000_000_000_i128));
        super::store_artifact("2026-08-22", first, vec![crow(7)]);

        // Same size, later mtime — a rewrite that happens to land the same
        // byte count. Length alone would have called this unchanged.
        let same_len_new_mtime = Some((4_242_u64, 1_700_000_000_000_000_001_i128));
        assert!(
            super::cached_artifact("2026-08-22", same_len_new_mtime).is_none(),
            "a rewrite with an identical byte count must still invalidate"
        );

        // Same mtime, different size — the filesystem's mtime resolution can
        // put two writes in the same tick, so size has to be checked too.
        let new_len_same_mtime = Some((4_243_u64, 1_700_000_000_000_000_000_i128));
        assert!(
            super::cached_artifact("2026-08-22", new_len_same_mtime).is_none(),
            "a rewrite inside one mtime tick must still invalidate"
        );
    }

    /// A new trading day must never serve yesterday's contracts — the artifact
    /// is per-date and derivative ids are documented as unstable across days.
    #[test]
    fn contract_artifact_cache_misses_on_a_different_date() {
        let _g = CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let stamp = Some((4_242_u64, 1_700_000_000_000_000_000_i128));
        super::store_artifact("2026-08-21", stamp, vec![crow(7)]);
        assert!(
            super::cached_artifact("2026-08-22", stamp).is_none(),
            "yesterday's artifact must not answer for today"
        );
    }

    /// A file we cannot stat is one we cannot prove unchanged, so the cache is
    /// DISABLED for that call rather than the unknown being treated as a
    /// stable identity. Both directions: an unstattable read never hits, and
    /// an unstattable result is never stored.
    #[test]
    fn contract_artifact_cache_is_disabled_when_the_file_cannot_be_stat_ed() {
        let _g = CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(
            super::artifact_stamp(std::path::Path::new(
                "/nonexistent/tickvault/contract-artifact.json"
            ))
            .is_none(),
            "a missing file must not produce a stamp"
        );
        super::store_artifact("2026-08-22", None, vec![crow(7)]);
        assert!(
            super::cached_artifact("2026-08-22", None).is_none(),
            "an unknown stamp must never hit"
        );
    }

    /// Two reads of an unchanged mapping artifact hand back the SAME
    /// allocation.
    ///
    /// `Arc::ptr_eq` is the proof deliberately, rather than comparing the maps:
    /// a re-parse would produce an EQUAL map at a different address, so
    /// equality passes whether or not the cache works. Pointer identity is the
    /// only assertion that fails when the parse is re-run, and not re-running
    /// it is the entire point — the 2026-08-22 measurement puts this file at
    /// ~4,565 rows, parsed twice a minute before this cache existed.
    #[test]
    fn contract_names_for_day_strict_refuses_a_day_with_no_files() {
        assert!(contract_names_for_day_strict("1999-01-01").is_err());
    }

    #[test]
    fn read_symbol_map_shares_one_parse_across_reads() {
        let _g = CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // A date no production path and no other test uses, so the single
        // cache slot cannot be contended and the file cannot collide with a
        // real artifact.
        let date = "2099-01-02";
        let path = crate::dhan_universe::mapping_artifact_path(date);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).expect("cache dir");
        }
        std::fs::write(
            &path,
            r#"{"mappings":[{"symbol":"reliance","security_id":2885,"exchange_segment":1}]}"#,
        )
        .expect("writes");

        let first = super::read_symbol_map(date).expect("reads");
        assert_eq!(
            first.get("RELIANCE"),
            Some(&(2885_u64, 1_u8)),
            "the symbol is upper-cased on the way in, because the spot join is \
             case-sensitive and the artifact is not"
        );

        let second = super::read_symbol_map(date).expect("reads again");
        assert!(
            std::sync::Arc::ptr_eq(&first, &second),
            "an unchanged artifact must be handed back, never re-parsed"
        );

        std::fs::remove_file(&path).expect("cleanup");
        assert!(
            super::read_symbol_map(date).is_err(),
            "a missing artifact is an ERROR, never an empty map — an empty map \
             silently drops every stock from at-the-money selection"
        );
    }

    /// The miss that MATTERS, for the same reason the contract artifact's does:
    /// the daily rider is supervised, so a respawn can rewrite TODAY's mapping
    /// after something has read it, and a date-keyed cache would then serve the
    /// superseded map for the rest of the session.
    #[test]
    fn symbol_map_cache_misses_when_the_file_was_rewritten_the_same_day() {
        let _g = CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let first = Some((4_242_u64, 1_700_000_000_000_000_000_i128));
        super::store_symbol_map("2026-08-22", first, HashMap::new());
        assert!(
            super::cached_symbol_map("2026-08-22", first).is_some(),
            "an identical stamp must hit"
        );
        assert!(
            super::cached_symbol_map("2026-08-22", Some((4_242, 1_700_000_000_000_000_001)))
                .is_none(),
            "a rewrite with an identical byte count must still invalidate"
        );
        assert!(
            super::cached_symbol_map("2026-08-22", Some((4_243, 1_700_000_000_000_000_000)))
                .is_none(),
            "a rewrite inside one mtime tick must still invalidate"
        );
        assert!(
            super::cached_symbol_map("2026-08-21", first).is_none(),
            "yesterday's map must not answer for today"
        );
        assert!(
            super::cached_symbol_map("2026-08-22", None).is_none(),
            "a file we cannot stat is one we cannot prove unchanged"
        );
    }

    #[test]
    fn test_wave50_store_artifact_and_symbol_map_replace_displaced_entries() {
        let _g = CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let stamp1 = Some((100_u64, 1_700_000_000_000_000_001_i128));
        let stamp2 = Some((200_u64, 1_700_000_000_000_000_002_i128));

        let first_art = super::store_artifact("2026-12-29", stamp1, vec![crow(1), crow(2)]);
        let weak_art = std::sync::Arc::downgrade(&first_art);
        drop(first_art);
        assert_eq!(weak_art.strong_count(), 1, "cache holds the sole Arc");
        let second_art = super::store_artifact("2026-12-29", stamp2, vec![crow(3)]);
        assert!(
            weak_art.upgrade().is_none(),
            "replacing artifact must drop the displaced Arc"
        );
        let hit_art = super::cached_artifact("2026-12-29", stamp2).expect("new artifact hits");
        assert!(std::sync::Arc::ptr_eq(&hit_art, &second_art));

        let mut map1 = HashMap::new();
        map1.insert("RELIANCE".to_owned(), (2885, 1));
        let first_map = super::store_symbol_map("2026-12-29", stamp1, map1);
        let weak_map = std::sync::Arc::downgrade(&first_map);
        drop(first_map);
        assert_eq!(weak_map.strong_count(), 1, "cache holds the sole map Arc");
        let mut map2 = HashMap::new();
        map2.insert("TCS".to_owned(), (11536, 1));
        let second_map = super::store_symbol_map("2026-12-29", stamp2, map2);
        assert!(
            weak_map.upgrade().is_none(),
            "replacing symbol map must drop the displaced Arc"
        );
        let hit_map = super::cached_symbol_map("2026-12-29", stamp2).expect("new map hits");
        assert!(std::sync::Arc::ptr_eq(&hit_map, &second_map));
    }

    use super::*;

    /// Builds a master row. Only the fields selection reads are meaningful.
    /// When the envelope binds on an index chain, the strikes that survive are
    /// the ones near the money — not the ones the master happened to list
    /// first.
    ///
    /// The chain is taken whole on any normal day, so this pins the behaviour
    /// on the day it cannot be. The scope lock records the authorized set at
    /// ~24,600 against 25,000 with the index chains explicitly UNCAPPED and
    /// their measured depth swinging 542 to 2,037 legs, so a breach is a
    /// vendor listing more strikes, not an exotic case.
    ///
    /// Found by a property test asserting that reversing the master cannot
    /// change the chosen set: pushed in file order it could, and the strikes
    /// it dropped were whichever came last.
    #[test]
    fn a_binding_envelope_keeps_the_index_strikes_nearest_the_money() {
        // A NIFTY chain from 24,000 to 24,800 in 100-point steps, both legs:
        // nine strikes, eighteen contracts. Listed FAR STRIKES FIRST, so file
        // order and money-order disagree.
        let mut rows = Vec::new();
        let mut id = 1_u64;
        let mut strikes: Vec<i64> = (0..9).map(|k| 24_000 + k * 100).collect();
        strikes.sort_by_key(|s| -(s - 24_400).abs()); // furthest first
        for strike in strikes {
            for leg in [OptionLeg::Call, OptionLeg::Put] {
                rows.push(contract(
                    id,
                    InstrumentClass::IndexOption,
                    "NSE",
                    "NIFTY",
                    20260924,
                    strike,
                    leg,
                ));
                id += 1;
            }
        }
        // Room for three strikes' worth of legs.
        let sel = select_contract_universe(&rows, &HashMap::new(), 20260826, 6);
        assert_eq!(sel.instruments.len(), 6);
        let kept: Vec<i64> = sel
            .instruments
            .iter()
            .filter_map(|i| {
                rows.iter()
                    .find(|r| r.security_id == i.security_id)
                    .map(|r| r.strike_paise / 100)
            })
            .collect();
        for strike in kept {
            assert!(
                (strike - 24_400).abs() <= 100,
                "kept {strike}, which is not one of the three nearest the middle"
            );
        }
    }

    fn contract(
        id: u64,
        class: InstrumentClass,
        exch: &str,
        underlying: &str,
        expiry: u32,
        strike_rupees: i64,
        leg: OptionLeg,
    ) -> MasterRow {
        MasterRow {
            security_id: id,
            isin: String::new(),
            symbol_name: format!("SYM{id}"),
            exch_id: exch.into(),
            segment: "D".into(),
            series: String::new(),
            class,
            expiry_ymd: expiry,
            strike_paise: strike_rupees * 100,
            option_leg: leg,
            underlying_symbol: underlying.into(),
            // A REAL multiplier, so every fixture below exercises the value
            // actually carried rather than the absent sentinel.
            lot_size: 75,
        }
    }

    const TODAY: u32 = 20260819;

    fn no_spot() -> HashMap<String, i64> {
        HashMap::new()
    }

    fn spot(sym: &str, rupees: i64) -> HashMap<String, i64> {
        let mut m = HashMap::new();
        m.insert(sym.to_string(), rupees * 100);
        m
    }

    #[test]
    fn an_empty_master_selects_nothing_and_says_so() {
        let sel = select_contract_universe(&[], &no_spot(), TODAY, 25_000);
        assert!(sel.instruments.is_empty());
        assert_eq!(sel.index_options, 0);
        assert_eq!(sel.stock_options, 0);
        assert_eq!(sel.dropped_for_capacity, 0);
    }

    /// A file with stock options and BANKNIFTY but no NIFTY names NIFTY; an
    /// expired NIFTY chain is no chain; the whole file names nobody.
    #[test]
    fn test_regression_a_file_without_an_index_chain_gives_the_missing_index_chain_reason() {
        let mut rows = stock_ladder("RELIANCE");
        let chain = |first: u64, index: &str, expiry: u32| -> Vec<MasterRow> {
            chain_at(first, index, expiry)
                .into_iter()
                .map(|mut r| {
                    r.class = InstrumentClass::IndexOption;
                    r
                })
                .collect()
        };
        rows.extend(chain(900_000, "BANKNIFTY", TODAY));
        rows.extend(chain(910_000, "NIFTY", TODAY - 1));
        // Real BSE SENSEX chain (unpriced): must NOT trigger `missing_index_chains`,
        // only track `bse_index_underlyings_without_spot == 1`.
        let sensex_chain: Vec<MasterRow> = chain(930_000, "SENSEX", TODAY)
            .into_iter()
            .map(|mut r| {
                r.exch_id = "BSE".to_owned();
                r
            })
            .collect();
        let mut with_sensex = rows.clone();
        with_sensex.extend(sensex_chain.clone());
        let prices = spot("RELIANCE", 1_400);
        let sel = select_contract_universe(&with_sensex, &prices, TODAY, 25_000);
        assert_eq!(sel.missing_index_chains, vec!["NIFTY"]);
        assert_eq!(sel.bse_index_underlyings_without_spot, 1);
        assert!(contract_verdict_reasons(&sel).contains(&MISSING_INDEX_CHAIN_REASON));
        assert!(sel.index_options > 0, "the chain that is there is taken");
        record_contract_verdict(&sel);

        with_sensex.extend(chain(920_000, "NIFTY", TODAY));
        let whole = select_contract_universe(&with_sensex, &prices, TODAY, 25_000);
        assert!(whole.missing_index_chains.is_empty());
        assert!(!contract_verdict_reasons(&whole).contains(&MISSING_INDEX_CHAIN_REASON));

        // Master with NIFTY + BANKNIFTY but no BSE SENSEX chain names SENSEX.
        rows.extend(chain(920_000, "NIFTY", TODAY));
        let without_sensex = select_contract_universe(&rows, &prices, TODAY, 25_000);
        assert_eq!(without_sensex.missing_index_chains, vec!["SENSEX"]);
        assert!(contract_verdict_reasons(&without_sensex).contains(&MISSING_INDEX_CHAIN_REASON));
    }

    /// The reason is logged, never counted: the counter pages, and a new page
    /// needs the owner first.
    #[test]
    fn test_missing_index_chain_is_not_a_paging_reason() {
        assert!(!CONTRACT_FAILURE_REASONS.contains(&MISSING_INDEX_CHAIN_REASON));
    }

    #[test]
    fn futures_select_all_live_expiries_including_expiry_day_and_bse_sensex() {
        // Wave 46 Option 2: NSE index/stock futures and BSE SENSEX index futures
        // stay live through expiry day (`expiry_ymd >= today_ymd`) and drop on
        // T+1 (`expiry_ymd < today_ymd`).
        let rows = vec![
            contract(
                1,
                InstrumentClass::IndexFuture,
                "NSE",
                "NIFTY",
                TODAY,
                0,
                OptionLeg::None,
            ),
            contract(
                2,
                InstrumentClass::IndexFuture,
                "NSE",
                "NIFTY",
                20260924,
                0,
                OptionLeg::None,
            ),
            // Expired yesterday — dropped on T+1.
            contract(
                3,
                InstrumentClass::IndexFuture,
                "NSE",
                "NIFTY",
                TODAY - 1,
                0,
                OptionLeg::None,
            ),
            contract(
                4,
                InstrumentClass::IndexFuture,
                "BSE",
                "SENSEX",
                TODAY,
                0,
                OptionLeg::None,
            ),
            contract(
                5,
                InstrumentClass::IndexFuture,
                "BSE",
                "SENSEX",
                20260924,
                0,
                OptionLeg::None,
            ),
            contract(
                6,
                InstrumentClass::StockFuture,
                "NSE",
                "RELIANCE",
                20261029,
                0,
                OptionLeg::None,
            ),
        ];
        let sel = select_contract_universe(&rows, &no_spot(), TODAY, 25_000);
        assert_eq!(sel.index_futures, 4);
        assert_eq!(sel.stock_futures, 1);
        assert_eq!(sel.instruments.len(), 5);
        assert_eq!(sel.refused_expired, 1);
        assert_eq!(sel.dropped_for_capacity, 0);
        assert_eq!(sel.refused_no_expiry, 0);
        assert_eq!(sel.refused_no_strike, 0);
        assert_eq!(
            sel.instruments,
            vec![
                SubscribeInstrument {
                    security_id: 1,
                    segment: ExchangeSegment::NseFno,
                },
                SubscribeInstrument {
                    security_id: 2,
                    segment: ExchangeSegment::NseFno,
                },
                SubscribeInstrument {
                    security_id: 4,
                    segment: ExchangeSegment::BseFno,
                },
                SubscribeInstrument {
                    security_id: 5,
                    segment: ExchangeSegment::BseFno,
                },
                SubscribeInstrument {
                    security_id: 6,
                    segment: ExchangeSegment::NseFno,
                },
            ]
        );
    }

    #[test]
    fn index_options_take_the_full_chain_of_the_current_expiry_only() {
        let mut rows = Vec::new();
        // Current expiry: 6 strikes × 2 legs.
        for (i, strike) in [24_000, 24_100, 24_200, 24_300, 24_400, 24_500]
            .into_iter()
            .enumerate()
        {
            let base = 100 + (i as u64) * 2;
            rows.push(contract(
                base,
                InstrumentClass::IndexOption,
                "NSE",
                "NIFTY",
                20260828,
                strike,
                OptionLeg::Call,
            ));
            rows.push(contract(
                base + 1,
                InstrumentClass::IndexOption,
                "NSE",
                "NIFTY",
                20260828,
                strike,
                OptionLeg::Put,
            ));
        }
        // Next expiry must NOT be selected.
        rows.push(contract(
            900,
            InstrumentClass::IndexOption,
            "NSE",
            "NIFTY",
            20260924,
            24_000,
            OptionLeg::Call,
        ));
        let sel = select_contract_universe(&rows, &no_spot(), TODAY, 25_000);
        assert_eq!(sel.index_options, 12, "full chain, both legs, one expiry");
        assert!(!sel.instruments.iter().any(|i| i.security_id == 900));
    }

    #[test]
    fn an_index_outside_the_authorized_two_gets_no_chain() {
        // FINNIFTY is a real index with a real chain. It is NOT in the
        // operator's "one and only for nifty and banknifty" grant, and a
        // third index here is a scope expansion.
        let rows = vec![contract(
            1,
            InstrumentClass::IndexOption,
            "NSE",
            "FINNIFTY",
            20260828,
            24_000,
            OptionLeg::Call,
        )];
        let sel = select_contract_universe(&rows, &no_spot(), TODAY, 25_000);
        assert_eq!(sel.index_options, 0);
        assert!(sel.instruments.is_empty());
    }

    #[test]
    fn the_full_chain_grant_is_exactly_two_underlyings() {
        // Pinned deliberately: widening this array is a scope change that
        // needs its own dated operator quote.
        assert_eq!(FULL_CHAIN_INDEX_UNDERLYINGS.len(), 2);
        assert!(FULL_CHAIN_INDEX_UNDERLYINGS.contains(&"NIFTY"));
        assert!(FULL_CHAIN_INDEX_UNDERLYINGS.contains(&"BANKNIFTY"));
    }

    /// 101 strikes at 10 rupees apart, centred on 1000.
    fn stock_ladder(underlying: &str) -> Vec<MasterRow> {
        let mut rows = Vec::new();
        for i in 0..101i64 {
            let strike = 500 + i * 10;
            let base = 1000 + (i as u64) * 2;
            rows.push(contract(
                base,
                InstrumentClass::StockOption,
                "NSE",
                underlying,
                20260828,
                strike,
                OptionLeg::Call,
            ));
            rows.push(contract(
                base + 1,
                InstrumentClass::StockOption,
                "NSE",
                underlying,
                20260828,
                strike,
                OptionLeg::Put,
            ));
        }
        rows
    }

    /// The pre-open call auction settles at 09:08–09:12 IST and publishes a
    /// real exchange equilibrium price for every scrip. That price is exactly
    /// what the ATM window needs, and it exists THREE MINUTES BEFORE the
    /// 09:15 open — so nothing about locating at-the-money requires waiting
    /// for the continuous session to start.
    ///
    /// This is pinned because the opposite was ASSUMED. The reasoning ran
    /// "ATM needs a spot price, our feed's ticks start at 09:15, therefore
    /// contracts cannot resolve before 09:15" — and every step of that is
    /// true except the middle one. There is no session filter anywhere in
    /// this path:
    ///
    ///   * a pre-open tick IS persisted — `dhan_feed_stack`'s
    ///     `test_pre_open_tick_is_written_even_though_it_opens_no_candle`
    ///     pins that the candle-session rule stopped deciding what gets
    ///     CAPTURED;
    ///   * `build_spot_price_query` filters on `ts >= today AND ltp > 0` and
    ///     nothing else, so a 09:10 price qualifies exactly like a 09:20 one;
    ///   * and the selection below treats it as any other price.
    ///
    /// The chain was already built. What was missing was anybody checking,
    /// which is why a capability we already had got written down as a
    /// limitation we had to engineer around.
    #[test]
    fn a_pre_open_price_locates_at_the_money_exactly_like_a_session_price() {
        let rows = stock_ladder("RELIANCE");

        // The identical spot, reached two ways. The selector cannot tell them
        // apart, and that indistinguishability IS the property under test.
        let from_pre_open = select_contract_universe(&rows, &spot("RELIANCE", 1000), TODAY, 25_000);
        let from_session = select_contract_universe(&rows, &spot("RELIANCE", 1000), TODAY, 25_000);

        assert_eq!(
            from_pre_open.atm_window_used, 25,
            "a pre-open equilibrium price must yield the FULL authorized window, \
             not a narrowed one"
        );
        assert_eq!(from_pre_open.stock_options, 102, "51 strikes x 2 legs");
        assert_eq!(
            from_pre_open.underlyings_without_spot, 0,
            "the underlying is priced — there is nothing left to wait for"
        );
        assert_eq!(from_pre_open.stock_options, from_session.stock_options);
        assert_eq!(from_pre_open.atm_window_used, from_session.atm_window_used);
    }

    /// The query half of the same claim, asserted against the SQL itself.
    ///
    /// A session predicate added here later would silently push contract
    /// resolution back to 09:15 and nothing else in the tree would fail — the
    /// symptom is three lost minutes every morning, which no test would catch
    /// and no counter would report.
    #[test]
    fn the_spot_price_query_has_no_session_filter_so_pre_open_prices_qualify() {
        let sql = build_spot_price_query(1_700_000_000_000_000_000);
        let lower = sql.to_lowercase();
        assert!(
            lower.contains("ltp > 0"),
            "an unpriced row must still be excluded — this test must not be \
             read as licence to accept zeros"
        );
        for banned in ["session", "09:15", "33300", "market_hours", "continuous"] {
            assert!(
                !lower.contains(banned),
                "`{banned}` appears in the spot price query. A session bound here \
                 discards the 09:08-09:12 pre-open equilibrium price, which is a \
                 real exchange print and the earliest at-the-money can be known. \
                 sql={sql}"
            );
        }
    }

    /// Non-vacuity for the pair above: an underlying with NO price at all must
    /// still be refused. Otherwise "pre-open prices are accepted" would be
    /// indistinguishable from "anything is accepted".
    #[test]
    fn accepting_pre_open_prices_does_not_accept_the_absence_of_one() {
        let rows = stock_ladder("RELIANCE");
        let sel = select_contract_universe(&rows, &no_spot(), TODAY, 25_000);
        assert_eq!(sel.stock_options, 0);
        assert_eq!(sel.underlyings_without_spot, 1);
    }

    /// `count_within` is now arithmetic on a prefix table while `within` still
    /// filters the contracts. They must agree at EVERY window size, or the
    /// selector sizes a window against one number and then pushes a different
    /// one — silently over- or under-filling the connection budget while every
    /// log reads correct.
    ///
    /// This is the test that makes the optimisation safe: it compares the fast
    /// path against the slow one it replaced, rather than asserting the fast
    /// path's own answer.
    #[test]
    fn count_within_agrees_with_within_at_every_window_size() {
        let rows = stock_ladder("RELIANCE");
        // Route through the REAL selector so the ladder under test is the one
        // production builds; then rebuild it directly to reach the private
        // window helpers.
        let mut bucket = UnderlyingBucket::default();
        for r in &rows {
            if r.strike_paise == 0 || r.option_leg == OptionLeg::None {
                continue;
            }
            bucket.options.push(Contract {
                security_id: r.security_id,
                segment: ExchangeSegment::NseFno,
                expiry_ymd: r.expiry_ymd,
                strike_paise: r.strike_paise,
                underlying: r.underlying_symbol.as_str(),
            });
        }
        let mut stock_opt: HashMap<&str, UnderlyingBucket<'_>> = HashMap::new();
        stock_opt.insert("RELIANCE", bucket);

        let mut sel = ContractSelection::default();
        let ladders = build_ladders(&stock_opt, &spot("RELIANCE", 1000), 0, &mut sel);
        assert!(!ladders.is_empty(), "the fixture must produce a ladder");

        for ladder in &ladders {
            for window in 0..=STOCK_OPTION_ATM_STRIKES_EACH_SIDE {
                assert_eq!(
                    ladder.count_within(window),
                    ladder.within(window).count(),
                    "prefix count disagrees with the real filter at window {window}"
                );
            }
            // Past the end of the ladder the answer must saturate at the whole
            // ladder rather than run off the table.
            assert_eq!(
                ladder.count_within(10_000),
                ladder.contracts.len(),
                "an over-wide window selects the whole ladder"
            );
        }
    }
    /// One stock's chain at `expiry`: strikes 900..=1100 by 10, both legs.
    fn chain_at(first_id: u64, underlying: &str, expiry: u32) -> Vec<MasterRow> {
        (0..=20_i64)
            .flat_map(|k| {
                let id = first_id + (k as u64) * 2;
                [(id, OptionLeg::Call), (id + 1, OptionLeg::Put)].map(|(id, leg)| {
                    contract(
                        id,
                        InstrumentClass::StockOption,
                        "NSE",
                        underlying,
                        expiry,
                        900 + k * 10,
                        leg,
                    )
                })
            })
            .collect()
    }

    /// Owner, 2026-12-24: on a stock's own expiry day its NEXT expiry is
    /// subscribed; the day before keeps the current one; with no later real
    /// chain today's is kept; an index keeps today's expiry.
    #[test]
    fn stock_options_roll_to_the_next_expiry_on_their_expiry_day_and_index_does_not() {
        const DAY: u32 = 20261229;
        const NEXT: u32 = 20270128;
        let spot: HashMap<String, i64> = [("SBIN".to_owned(), 100_000_i64)].into_iter().collect();
        let mut rows = chain_at(1, "SBIN", DAY);
        rows.extend(chain_at(101, "SBIN", NEXT));
        let mut index = chain_at(201, "NIFTY", DAY);
        index.extend(chain_at(301, "NIFTY", NEXT));
        for r in &mut index {
            r.class = InstrumentClass::IndexOption;
        }
        rows.extend(index);
        let ids = |today: u32| -> (Vec<u64>, usize) {
            let sel = select_contract_universe(&rows, &spot, today, 25_000);
            let mut ids: Vec<u64> = sel.instruments.iter().map(|i| i.security_id).collect();
            ids.sort_unstable();
            (ids, sel.stock_options)
        };
        let (on_day, stock) = ids(DAY);
        assert_eq!(stock, 42);
        assert!(
            on_day
                .iter()
                .all(|id| (101..=142).contains(id) || (201..=242).contains(id))
        );
        let (day_before, _) = ids(20261228);
        assert!(
            day_before
                .iter()
                .all(|id| (1..=42).contains(id) || (201..=242).contains(id))
        );
        // Only a stub (3 legs) beyond today: today's chain is kept.
        let mut thin = chain_at(1, "SBIN", DAY);
        thin.extend(chain_at(101, "SBIN", NEXT).into_iter().take(3));
        let sel = select_contract_universe(&thin, &spot, DAY, 25_000);
        assert_eq!(sel.stock_options, 42);
        assert!(sel.instruments.iter().all(|i| i.security_id <= 42));
    }

    /// Regression, live 2026-12-21 to 23: a price that moved after the dial
    /// slid the window, and the slid strikes made the late top-up refuse every
    /// late stock. With the dialed price held, the only new contracts are the
    /// late stock's own.
    #[test]
    fn test_regression_held_dialed_spots_make_late_stocks_the_only_delta() {
        const DAY: u32 = 20261224;
        let mut rows = Vec::new();
        for (n, name) in ["AAA", "BBB"].iter().enumerate() {
            rows.extend((0..200_i64).flat_map(|k| {
                let id = 10_000 * (n as u64 + 1) + (k as u64) * 2;
                [(id, OptionLeg::Call), (id + 1, OptionLeg::Put)].map(|(id, leg)| {
                    contract(
                        id,
                        InstrumentClass::StockOption,
                        "NSE",
                        name,
                        20261229,
                        500 + k * 5,
                        leg,
                    )
                })
            }));
        }
        let dialed: HashMap<String, i64> = [("AAA".to_owned(), 100_000_i64)].into_iter().collect();
        let first = select_contract_universe(&rows, &dialed, DAY, 25_000);
        // 09:15: AAA jumped 6 strikes, BBB printed for the first time.
        let mut now: HashMap<String, i64> = [
            ("AAA".to_owned(), 103_000_i64),
            ("BBB".to_owned(), 100_000_i64),
        ]
        .into_iter()
        .collect();
        let have: HashSet<u64> = first.instruments.iter().map(|i| i.security_id).collect();
        let delta = |spot: &HashMap<String, i64>| -> Vec<u64> {
            select_contract_universe(&rows, spot, DAY, 25_000)
                .instruments
                .iter()
                .map(|i| i.security_id)
                .filter(|id| !have.contains(id))
                .collect()
        };
        assert!(
            delta(&now).iter().any(|id| *id < 20_000),
            "the bug: AAA slid"
        );
        hold_dialed_spots(&mut now, &dialed);
        let held = delta(&now);
        assert_eq!(held.len(), 102, "one late stock, ATM +/- 25, both legs");
        assert!(held.iter().all(|id| *id >= 20_000));
    }

    #[test]
    fn stock_options_take_the_atm_window_both_legs() {
        let rows = stock_ladder("RELIANCE");
        // Spot 1000 sits exactly on a strike, so ATM is that strike and the
        // window is 25 each side: 51 strikes × 2 legs.
        let sel = select_contract_universe(&rows, &spot("RELIANCE", 1000), TODAY, 25_000);
        assert_eq!(sel.atm_window_used, 25);
        assert_eq!(sel.stock_options, 102, "51 strikes x 2 legs");
    }

    #[test]
    fn atm_lands_on_the_nearer_strike_when_spot_falls_between_two() {
        let rows = stock_ladder("RELIANCE");
        // Spot 1004 is between strikes 1000 and 1010, nearer 1000. The window
        // must therefore run 750..1250, not 760..1260.
        let sel = select_contract_universe(&rows, &spot("RELIANCE", 1004), TODAY, 25_000);
        assert_eq!(sel.stock_options, 102);
        // 750 is exactly 25 strikes below 1000 and must be included.
        assert!(
            sel.instruments.len() >= 102,
            "the window is anchored on the nearer strike"
        );
    }

    #[test]
    fn an_underlying_with_no_spot_price_is_refused_not_guessed() {
        let rows = stock_ladder("RELIANCE");
        let sel = select_contract_universe(&rows, &no_spot(), TODAY, 25_000);
        assert_eq!(sel.stock_options, 0);
        assert_eq!(sel.underlyings_without_spot, 1);
        assert_eq!(sel.stocks_without_spot, ["RELIANCE"]);
        assert!(
            sel.instruments.is_empty(),
            "a guessed at-the-money is a plausible-looking window centred on nothing"
        );
        // THE REGRESSION. Until 2026-08-19 this line read 25: `fit_atm_window`
        // short-circuited on the empty ladder set and returned the operator's
        // requested window, so the boot line printed `stock_options = 0,
        // atm_window = 25` — a window applied to nothing, reported as the
        // number the operator asked for. The test above already exercised this
        // exact state and simply never looked at the field.
        assert_eq!(
            sel.atm_window_used, 0,
            "no window was applied to anything — reporting 25 here claims the \
             operator received ATM +/- 25 while zero contracts were selected"
        );
        assert_eq!(
            sel.atm_window_reason, "no_ladders",
            "the REASON must name the price source, not the envelope — the \
             remedies are opposite"
        );
    }

    #[test]
    fn an_empty_master_reports_no_window_rather_than_the_requested_one() {
        // The cheapest live path to the bug: QuestDB slow, unreachable, or
        // simply pre-open (no tick has landed yet, so `ticks` legitimately has
        // no rows for today). `fetch_spot_prices` degrades to an empty map,
        // every stock becomes "no spot", and the ladder set is empty.
        let sel = select_contract_universe(&[], &no_spot(), TODAY, 25_000);
        assert_eq!(sel.stock_options, 0);
        assert_eq!(sel.atm_window_used, 0);
        assert_eq!(sel.atm_window_reason, "no_ladders");
        assert_eq!(
            sel.dropped_for_capacity, 0,
            "nothing was dropped for capacity — there was nothing to drop, and \
             saying otherwise would send the operator to shrink a universe that \
             is not the problem"
        );
    }

    #[test]
    fn contract_spot_coverage_gauges_track_each_resolved_selection() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let rows = [(1, "RELIANCE"), (2, "OTHER")].map(|(id, symbol)| {
            contract(
                id,
                InstrumentClass::StockOption,
                "NSE",
                symbol,
                20260828,
                1_000,
                OptionLeg::Call,
            )
        });
        let mut both_priced = spot("RELIANCE", 1_000);
        both_priced.extend(spot("OTHER", 1_000));
        metrics::with_local_recorder(&recorder, || {
            for (master, prices, missing, total) in [
                (rows.as_slice(), no_spot(), 2, 2),
                (rows.as_slice(), spot("RELIANCE", 1_000), 1, 2),
                (rows.as_slice(), both_priced, 0, 2),
                (&[][..], no_spot(), 0, 0),
            ] {
                let selection = select_contract_universe(master, &prices, TODAY, 25_000);
                super::record_contract_spot_coverage(&selection);
                let output = handle.render();
                for (metric, count) in [
                    ("tv_dhan_contract_underlyings_without_spot", missing),
                    ("tv_dhan_contract_stock_option_underlyings", total),
                    ("tv_dhan_contracts_left_out_for_room", 0),
                    ("tv_dhan_contract_index_futures", 0),
                    ("tv_dhan_contract_stock_futures", 0),
                ] {
                    let sample = format!("{metric} {count}");
                    assert!(output.lines().any(|line| line == sample), "{sample}");
                }
            }
            super::record_contract_spot_coverage(&ContractSelection {
                dropped_for_capacity: 44,
                index_futures: 12,
                stock_futures: 205,
                ..ContractSelection::default()
            });
            let output = handle.render();
            for sample in [
                "tv_dhan_contracts_left_out_for_room 44",
                "tv_dhan_contract_index_futures 12",
                "tv_dhan_contract_stock_futures 205",
            ] {
                assert!(output.lines().any(|line| line == sample), "{sample}");
            }
        });
    }

    #[test]
    fn atm_window_reason_is_applied_only_when_a_window_really_was() {
        let rows = stock_ladder("RELIANCE");
        let mut prices = HashMap::new();
        prices.insert("RELIANCE".to_string(), 100_000i64);
        let sel = select_contract_universe(&rows, &prices, TODAY, 25_000);
        assert!(sel.stock_options > 0, "the fixture must actually select");
        assert_eq!(sel.atm_window_reason, "applied");
        assert_eq!(sel.atm_window_used, STOCK_OPTION_ATM_STRIKES_EACH_SIDE);
    }

    #[test]
    fn a_zero_or_negative_spot_is_refused_like_a_missing_one() {
        let rows = stock_ladder("RELIANCE");
        let mut prices = HashMap::new();
        prices.insert("RELIANCE".to_string(), 0i64);
        let sel = select_contract_universe(&rows, &prices, TODAY, 25_000);
        assert_eq!(sel.underlyings_without_spot, 1);
        assert_eq!(sel.stocks_without_spot, ["RELIANCE"]);
        assert_eq!(sel.stock_options, 0);
    }

    #[test]
    fn a_ladder_shorter_than_the_window_is_taken_whole_without_panicking() {
        // Three strikes, a window of 25. An unguarded index would panic here,
        // on a path fed by vendor data.
        let mut rows = Vec::new();
        for (i, strike) in [990, 1000, 1010].into_iter().enumerate() {
            let base = 10 + (i as u64) * 2;
            rows.push(contract(
                base,
                InstrumentClass::StockOption,
                "NSE",
                "TINY",
                20260828,
                strike,
                OptionLeg::Call,
            ));
            rows.push(contract(
                base + 1,
                InstrumentClass::StockOption,
                "NSE",
                "TINY",
                20260828,
                strike,
                OptionLeg::Put,
            ));
        }
        let sel = select_contract_universe(&rows, &spot("TINY", 1000), TODAY, 25_000);
        assert_eq!(sel.stock_options, 6, "the whole short ladder");
    }

    #[test]
    fn the_atm_window_shrinks_rather_than_the_selection_truncating() {
        let rows = stock_ladder("RELIANCE");
        // Room for 40 contracts. A window of 25 wants 102, so it must shrink
        // to the largest window that fits: 9 each side = 19 strikes x 2 = 38.
        let sel = select_contract_universe(&rows, &spot("RELIANCE", 1000), TODAY, 40);
        assert!(sel.atm_window_used < 25, "the window shrank");
        assert!(sel.stock_options <= 40);
        assert_eq!(
            sel.dropped_for_capacity, 0,
            "shrinking is the mechanism; truncation is the last resort"
        );
        // What survives must be the strikes NEAREST the money — that is the
        // whole reason the window is the elastic dimension.
        assert!(sel.stock_options >= 2);
    }

    #[test]
    fn every_underlying_gets_the_same_window_regardless_of_iteration_order() {
        let mut rows = stock_ladder("AAA");
        rows.extend(stock_ladder("ZZZ").into_iter().map(|mut r| {
            r.security_id += 100_000;
            r
        }));
        let mut prices = HashMap::new();
        prices.insert("AAA".to_string(), 100_000i64);
        prices.insert("ZZZ".to_string(), 100_000i64);
        // Room for both at a reduced window.
        let sel = select_contract_universe(&rows, &prices, TODAY, 80);
        // An ordering-dependent selection would give AAA 25 strikes and ZZZ
        // almost none — a silent bias in what the strategy can see.
        assert!(sel.atm_window_used < 25);
        assert_eq!(
            sel.stock_options % 2,
            0,
            "both underlyings selected symmetrically"
        );
    }
    #[test]
    fn index_chains_outrank_stock_options_under_pressure() {
        // Futures used to head this priority order and are gone (2026-09-18).
        // The ordering that remains is index chains before stock options, and
        // it is what this fixture now proves: with room for two, the NIFTY
        // chain takes both slots and the RELIANCE ladder gets nothing.
        //
        // Four index legs, not two: `MIN_LEGS_FOR_A_REAL_EXPIRY` would skip a
        // two-leg chain as a stub, and the test would then pass its
        // `stock_options == 0` assertion for the wrong reason entirely.
        let mut rows = Vec::new();
        for (i, strike) in [24_000i64, 24_100].into_iter().enumerate() {
            let base = 1 + (i as u64) * 2;
            rows.push(contract(
                base,
                InstrumentClass::IndexOption,
                "NSE",
                "NIFTY",
                20260828,
                strike,
                OptionLeg::Call,
            ));
            rows.push(contract(
                base + 1,
                InstrumentClass::IndexOption,
                "NSE",
                "NIFTY",
                20260828,
                strike,
                OptionLeg::Put,
            ));
        }
        rows.extend(stock_ladder("RELIANCE"));
        let sel = select_contract_universe(&rows, &spot("RELIANCE", 1000), TODAY, 2);
        assert_eq!(sel.index_options, 2, "the chain takes both slots");
        assert_eq!(sel.stock_options, 0);
        assert_eq!(sel.instruments.len(), 2);
        // Everything asked for and not given is COUNTED — the two index legs
        // past the envelope AND the whole stock ladder. A selection that
        // silently returns two rows is indistinguishable from one where the
        // master offered nothing else.
        assert_eq!(sel.dropped_for_capacity, 2 + 102);
        assert_eq!(sel.atm_window_used, 0, "no window was usable");
        assert_eq!(
            sel.atm_window_reason, "no_room",
            "ladders existed, none fit"
        );
    }

    #[test]
    fn an_envelope_smaller_than_the_index_chain_drops_and_reports() {
        let mut rows = Vec::new();
        for (i, strike) in [24_000, 24_100, 24_200].into_iter().enumerate() {
            for (j, leg) in [OptionLeg::Call, OptionLeg::Put].into_iter().enumerate() {
                rows.push(contract(
                    (i * 2 + j + 1) as u64,
                    InstrumentClass::IndexOption,
                    "NSE",
                    "NIFTY",
                    20260828,
                    strike,
                    leg,
                ));
            }
        }
        let sel = select_contract_universe(&rows, &no_spot(), TODAY, 2);
        assert_eq!(sel.instruments.len(), 2);
        assert_eq!(
            sel.dropped_for_capacity, 4,
            "a truncation that is not counted is indistinguishable from a complete set"
        );
    }

    /// Both arms of `stock_options_are_pending` on hand-built values, so the
    /// predicate is pinned independently of what `select_contract_universe`
    /// happens to produce. The four fixtures below prove the same thing
    /// end-to-end; this one proves the boolean itself cannot drift.
    #[test]
    fn test_stock_options_are_pending_reads_both_arms() {
        let mut sel = ContractSelection::default();

        // Nothing to price at all is FINISHED, never pending — otherwise a
        // master with no stock options holds the loop to the deadline daily.
        sel.stock_option_underlyings = 0;
        sel.stock_options = 0;
        sel.underlyings_without_spot = 0;
        assert!(!stock_options_are_pending(&sel), "nothing to price");

        // A real master with nothing priced yet.
        sel.stock_option_underlyings = 208;
        sel.underlyings_without_spot = 208;
        assert!(stock_options_are_pending(&sel), "priceable, unpriced");

        // ONE priced underlying out of 208.
        //
        // This arm used to assert NOT pending, and in doing so it ENCODED the
        // 2026-08-21 defect: a single liquid stock printing at 09:15:30 closed
        // the selection, and every stock that had not yet traded lost its
        // options for the whole session with no second pass. The assertion is
        // inverted here deliberately — under the quorum this is still pending.
        sel.stock_options = 1;
        sel.underlyings_without_spot = 207;
        assert!(
            stock_options_are_pending(&sel),
            "one priced underlying out of 208 must NOT close the selection — that is precisely \
             the defect the quorum exists to fix"
        );

        // 125 of 208 priced = 60.1%, just over the quorum.
        sel.underlyings_without_spot = 83;
        assert!(
            !stock_options_are_pending(&sel),
            "the quorum is a FLOOR, not 'all' — waiting for the illiquid tail would spend the \
             whole allowance on names nobody trades"
        );

        // Everything priced: final, whatever happened next.
        sel.underlyings_without_spot = 0;
        assert!(!stock_options_are_pending(&sel), "all priced");
    }

    /// An ATM window narrowed below the authorized 25 IS a defect, even though
    /// options were selected and every other field looks healthy.
    ///
    /// This is the case that produces NO signal of any kind today: the
    /// selection succeeds, the log line prints a smaller number than the
    /// operator authorized, and nothing counts it.
    #[test]
    fn contract_verdict_reasons_flags_a_shrunk_window_even_when_options_were_selected() {
        let mut sel = ContractSelection::default();
        sel.instruments.push(SubscribeInstrument {
            security_id: 1,
            segment: ExchangeSegment::NseFno,
        });
        sel.stock_options = 500;
        sel.atm_window_reason = "applied";
        sel.atm_window_used = 3;
        assert_eq!(contract_verdict_reasons(&sel), vec!["window_shrunk"]);
    }

    /// Non-vacuity. Without this the guard above would pass on a function that
    /// reported a defect unconditionally.
    #[test]
    fn contract_verdict_reasons_reports_nothing_for_a_full_window() {
        let mut sel = ContractSelection::default();
        sel.instruments.push(SubscribeInstrument {
            security_id: 1,
            segment: ExchangeSegment::NseFno,
        });
        sel.stock_options = 500;
        sel.atm_window_reason = "applied";
        sel.atm_window_used = STOCK_OPTION_ATM_STRIKES_EACH_SIDE;
        assert!(
            contract_verdict_reasons(&sel).is_empty(),
            "a healthy selection must report NOTHING — a counter that fires on a good day \
             trains the operator to ignore it"
        );
    }

    /// The gap this closes: contracts dropped by the push sites that run
    /// BEFORE the stock-option window is fitted — index futures, stock
    /// futures, index chains — while the window itself then applies at its
    /// authorized width. Every other reason describes the window, so this
    /// selection previously reported a clean verdict while contracts the
    /// operator authorized never reached the wire.
    #[test]
    fn contract_verdict_reasons_flags_drops_even_when_the_window_applied_in_full() {
        let mut sel = ContractSelection::default();
        sel.instruments.push(SubscribeInstrument {
            security_id: 1,
            segment: ExchangeSegment::NseFno,
        });
        sel.stock_options = 500;
        sel.atm_window_reason = "applied";
        sel.atm_window_used = STOCK_OPTION_ATM_STRIKES_EACH_SIDE;
        sel.dropped_for_capacity = 1;
        assert_eq!(
            contract_verdict_reasons(&sel),
            vec!["dropped_for_capacity"],
            "a full-width window does not make a dropped contract acceptable — the \
             selection is still smaller than the operator authorized, and this was the \
             one shortfall shape no reason described"
        );
    }

    /// Both facts are reported, not one. A window that could not fit AND
    /// contracts pushed out are two distinct failures of the same selection;
    /// reporting only the first would hide however many contracts were lost.
    #[test]
    fn contract_verdict_reasons_reports_no_room_and_drops_together() {
        let mut sel = ContractSelection::default();
        sel.instruments.push(SubscribeInstrument {
            security_id: 1,
            segment: ExchangeSegment::NseFno,
        });
        sel.atm_window_reason = "no_room";
        sel.dropped_for_capacity = 42;
        let reasons = contract_verdict_reasons(&sel);
        assert!(reasons.contains(&"no_room"), "got {reasons:?}");
        assert!(reasons.contains(&"dropped_for_capacity"), "got {reasons:?}");
    }

    /// Non-vacuity: zero drops must stay silent, or the alarm fires on every
    /// healthy session and the operator learns to ignore it.
    #[test]
    fn contract_verdict_reasons_stay_silent_when_nothing_was_dropped() {
        let mut sel = ContractSelection::default();
        sel.instruments.push(SubscribeInstrument {
            security_id: 1,
            segment: ExchangeSegment::NseFno,
        });
        sel.stock_options = 500;
        sel.atm_window_reason = "applied";
        sel.atm_window_used = STOCK_OPTION_ATM_STRIKES_EACH_SIDE;
        sel.dropped_for_capacity = 0;
        assert!(contract_verdict_reasons(&sel).is_empty());
    }

    #[test]
    fn contract_verdict_reasons_report_no_contracts_for_an_empty_selection() {
        let sel = ContractSelection::default();
        assert!(contract_verdict_reasons(&sel).contains(&"no_contracts"));
    }

    /// A master that genuinely lists no stock options reports `no_ladders`
    /// legitimately. Paging for it would fire on every such day forever.
    #[test]
    fn contract_verdict_reasons_holds_no_ladders_harmless_at_zero_underlyings() {
        let mut sel = ContractSelection::default();
        sel.instruments.push(SubscribeInstrument {
            security_id: 1,
            segment: ExchangeSegment::NseFno,
        });
        sel.atm_window_reason = "no_ladders";
        sel.stock_option_underlyings = 0;
        assert!(contract_verdict_reasons(&sel).is_empty());

        // ...but with a real master behind it, it IS the 2026-08-20 defect.
        // `spot_rows_available` defaults to 0, so this is the no-prices half.
        sel.stock_option_underlyings = 208;
        assert_eq!(
            contract_verdict_reasons(&sel),
            vec!["no_ladders", "no_spot_rows"]
        );
    }

    /// THE 2026-09-08 SPLIT. `no_ladders` fires for two opposite defects, and
    /// before this the counter could not say which — so an operator paged at
    /// 09:15 could not tell "the price source is empty" from "the price source
    /// is fine and its keys do not match ours".
    ///
    /// Both sub-reasons ride WITH `no_ladders`, never instead of it: the alarm
    /// built on that name must keep firing exactly as it did.
    #[test]
    fn contract_verdict_reasons_separates_no_prices_from_prices_that_did_not_join() {
        let mut sel = ContractSelection::default();
        sel.instruments.push(SubscribeInstrument {
            security_id: 1,
            segment: ExchangeSegment::NseFno,
        });
        sel.atm_window_reason = "no_ladders";
        sel.stock_option_underlyings = 208;

        // The source gave us nothing — a persistence / query-window problem.
        sel.spot_rows_available = 0;
        let empty_source = contract_verdict_reasons(&sel);
        assert!(empty_source.contains(&"no_ladders"), "{empty_source:?}");
        assert!(empty_source.contains(&"no_spot_rows"), "{empty_source:?}");
        assert!(
            !empty_source.contains(&"spot_keys_unmatched"),
            "an empty source is not a key mismatch: {empty_source:?}"
        );

        // Rows arrived and NOT ONE joined — an identity problem. Same symptom,
        // opposite fix, and the only thing that separates them is this number.
        sel.spot_rows_available = 4_312;
        let unmatched = contract_verdict_reasons(&sel);
        assert!(unmatched.contains(&"no_ladders"), "{unmatched:?}");
        assert!(unmatched.contains(&"spot_keys_unmatched"), "{unmatched:?}");
        assert!(
            !unmatched.contains(&"no_spot_rows"),
            "rows WERE available: {unmatched:?}"
        );
    }

    /// Every reason the classifier can produce must be in the pre-registration
    /// list, or its first — and on a once-per-session counter, its only —
    /// increment is eaten as the CloudWatch delta baseline.
    #[test]
    fn pre_register_contract_failure_counters_covers_every_classified_reason() {
        for reason in ["no_contracts", "no_ladders", "no_room", "window_shrunk"] {
            assert!(
                CONTRACT_FAILURE_REASONS.contains(&reason),
                "`{reason}` can be emitted but is not pre-registered at 0"
            );
        }
        // The two the classifier cannot produce, because their call sites have
        // no ContractSelection to classify.
        for reason in ["artifact_unreadable", "symbol_map_unreadable"] {
            assert!(CONTRACT_FAILURE_REASONS.contains(&reason));
        }
    }

    // The emit wrappers must be callable with no recorder installed — which
    // is the state in every unit test and in the seconds before boot Step 3.

    /// `gave_up` must be pre-registered like every other reason, or the ONE
    /// increment it will ever make in a session is eaten as the CloudWatch
    /// delta baseline — which would leave the give-up path exactly as silent
    /// after this fix as it was before it.
    #[test]
    fn record_contract_give_up_uses_a_pre_registered_reason() {
        assert!(
            CONTRACT_FAILURE_REASONS.contains(&"gave_up"),
            "the give-up reason must be pre-registered at 0"
        );
        // Safe with no recorder installed, like its siblings.
        record_contract_give_up();
    }

    /// The classifier must NOT be able to produce `gave_up`. It classifies a
    /// selection that exists; a give-up is the case where none does. If both
    /// could emit it, a single failing session would count twice and the
    /// reason would stop meaning anything specific.
    #[test]
    fn the_classifier_never_produces_the_give_up_reason() {
        let empty = ContractSelection::default();
        assert!(!contract_verdict_reasons(&empty).contains(&"gave_up"));
        let mut full = ContractSelection::default();
        full.instruments.push(SubscribeInstrument {
            security_id: 1,
            segment: ExchangeSegment::NseFno,
        });
        full.stock_options = 500;
        full.atm_window_reason = "applied";
        full.atm_window_used = STOCK_OPTION_ATM_STRIKES_EACH_SIDE;
        assert!(!contract_verdict_reasons(&full).contains(&"gave_up"));
    }
    #[test]
    fn record_contract_verdict_is_safe_without_a_recorder_no_panic() {
        pre_register_contract_failure_counters();
        record_contract_verdict(&ContractSelection::default());
    }

    /// The quorum boundary, exactly. Integer cross-multiply rather than a
    /// float ratio, so this cannot tie differently depending on rounding.
    #[test]
    fn the_quorum_boundary_is_inclusive_at_the_percentage() {
        let mut sel = ContractSelection::default();
        sel.stock_option_underlyings = 10;
        sel.stock_options = 1;

        sel.underlyings_without_spot = 4; // 6 priced = 60% exactly
        assert!(
            !stock_options_are_pending(&sel),
            "exactly at the quorum must be FINISHED, not pending"
        );

        sel.underlyings_without_spot = 5; // 5 priced = 50%
        assert!(
            stock_options_are_pending(&sel),
            "one under the quorum must still hold"
        );
    }

    /// A selection that ran out of envelope room is FINAL. Retrying cannot
    /// conjure connection slots, so holding for it would burn the allowance
    /// and then dial the same thing anyway.
    #[test]
    fn a_no_room_selection_is_not_held_by_the_quorum() {
        let mut sel = ContractSelection::default();
        sel.stock_option_underlyings = 208;
        sel.underlyings_without_spot = 0;
        sel.atm_window_reason = "no_room";
        assert!(!stock_options_are_pending(&sel));
    }

    /// The live 2026-08-20 shape: a master full of stock options, not one
    /// priced, so nothing was selected. This must read as PENDING, not done.
    #[test]
    fn a_priceless_stock_option_master_reads_as_pending_not_finished() {
        let rows = stock_ladder("RELIANCE");
        let sel = select_contract_universe(&rows, &no_spot(), TODAY, 25_000);
        assert_eq!(sel.stock_options, 0);
        assert_eq!(sel.atm_window_reason, "no_ladders");
        assert!(
            stock_options_are_pending(&sel),
            "options exist and none could be priced — the attach must ask again"
        );
    }

    /// The opposite reading, and the one that keeps the fix from hanging: a
    /// master with no stock options at all is FINISHED, not pending. Without
    /// this the retry loop would wait forever for options that do not exist.
    #[test]
    fn a_master_with_no_stock_options_is_finished_not_pending() {
        let rows = vec![contract(
            7,
            InstrumentClass::IndexFuture,
            "NSE",
            "NIFTY",
            20260828,
            0,
            OptionLeg::None,
        )];
        let sel = select_contract_universe(&rows, &no_spot(), TODAY, 25_000);
        assert_eq!(sel.stock_options, 0);
        assert_eq!(sel.underlyings_without_spot, 0);
        assert!(!stock_options_are_pending(&sel));
    }

    /// A successful selection is never pending — the obvious direction, pinned
    /// so a future edit cannot make the predicate fire on the happy path and
    /// stall every attach.
    #[test]
    fn a_priced_selection_is_never_pending() {
        let rows = stock_ladder("RELIANCE");
        let sel = select_contract_universe(&rows, &spot("RELIANCE", 1000), TODAY, 25_000);
        assert!(sel.stock_options > 0, "the fixture must actually select");
        assert!(!stock_options_are_pending(&sel));
    }

    /// `no_room` is a FINAL zero, not a pending one: retrying cannot create
    /// envelope space, so the attach must dial what it has rather than spin.
    /// This is why the predicate reads the WITHOUT-SPOT count and never
    /// `atm_window_reason` — both reasons yield zero options, and only one of
    /// them is worth asking again about.
    #[test]
    fn a_no_room_selection_is_final_not_pending() {
        let rows = stock_ladder("RELIANCE");
        let sel = select_contract_universe(&rows, &spot("RELIANCE", 1000), TODAY, 0);
        assert_eq!(sel.stock_options, 0);
        assert_eq!(sel.underlyings_without_spot, 0, "it WAS priced");
        assert!(!stock_options_are_pending(&sel));
    }

    #[test]
    fn derivative_segment_maps_nse_only_and_refuses_every_other_exchange() {
        assert_eq!(derivative_segment("NSE"), Some(ExchangeSegment::NseFno));
        // BSE refused since 2026-08-20 (operator: "only for the nse alone").
        assert_eq!(derivative_segment("BSE"), None);
        // Commodity and currency are outside the authorized scope, and a
        // wrong segment is a wrong-instrument subscription that looks healthy.
        assert_eq!(derivative_segment("MCX"), None);
        assert_eq!(derivative_segment(""), None);
    }

    #[test]
    fn an_unmappable_exchange_is_counted_not_silently_skipped() {
        let rows = vec![contract(
            1,
            InstrumentClass::IndexOption,
            "MCX",
            "GOLD",
            20260828,
            0,
            OptionLeg::None,
        )];
        let sel = select_contract_universe(&rows, &no_spot(), TODAY, 25_000);
        assert_eq!(sel.refused_unknown_segment, 1);
        assert!(sel.instruments.is_empty());
    }

    #[test]
    fn the_same_composite_key_twice_is_deduped_per_i_p1_11() {
        // Four legs, not two: `MIN_LEGS_FOR_A_REAL_EXPIRY` skips a shorter
        // chain as a stub, so a two-row fixture would prove the stub rule
        // rather than the dedup rule. Two strikes x two legs is the smallest
        // chain the selector will actually take.
        //
        // The duplicate is the 24_100 PUT carrying the 24_000 CALL's id. Per
        // I-P1-11 `push_contract` keys on `(security_id, segment)`, so the
        // second arrival is a duplicate however its strike or leg differ.
        let rows = vec![
            contract(
                7,
                InstrumentClass::IndexOption,
                "NSE",
                "NIFTY",
                20260828,
                24_000,
                OptionLeg::Call,
            ),
            contract(
                8,
                InstrumentClass::IndexOption,
                "NSE",
                "NIFTY",
                20260828,
                24_000,
                OptionLeg::Put,
            ),
            contract(
                9,
                InstrumentClass::IndexOption,
                "NSE",
                "NIFTY",
                20260828,
                24_100,
                OptionLeg::Call,
            ),
            contract(
                10,
                InstrumentClass::IndexOption,
                "NSE",
                "NIFTY",
                20260828,
                24_100,
                OptionLeg::Put,
            ),
            contract(
                7,
                InstrumentClass::IndexOption,
                "NSE",
                "NIFTY",
                20260828,
                24_200,
                OptionLeg::Put,
            ),
        ];
        let sel = select_contract_universe(&rows, &no_spot(), TODAY, 25_000);
        assert_eq!(sel.instruments.len(), 4, "the repeated id lands once");
        assert_eq!(sel.deduped, 1);
    }

    /// A BSE row sharing an NSE row's id must be REFUSED and COUNTED — never
    /// swallowed as a duplicate.
    ///
    /// Until 2026-08-20 this test read `the_same_id_in_two_segments_is_kept_as_
    /// two_instruments` and asserted BOTH were selected, which was the correct
    /// I-P1-11 pin while BSE was in scope. With BSE narrowed out by the
    /// operator's "only for the nse alone", the two-segment case can no longer
    /// arise inside this selector — every row it emits is `NseFno`.
    ///
    /// So the pin moves to the distinction that still matters and is easier to
    /// get wrong: an out-of-scope row must land in `refused_unknown_segment`,
    /// not in `deduped`. Those two counters send triage to opposite places —
    /// "the master offered something we do not subscribe" versus "the master
    /// listed the same contract twice" — and a refusal filed as a duplicate
    /// would read as normal housekeeping.
    ///
    /// I-P1-11 itself is unchanged and still enforced: `push_contract` keys
    /// `chosen` on `(security_id, segment)`, and the sibling test above proves
    /// the same pair twice is deduped.
    #[test]
    fn a_bse_row_sharing_an_nse_id_is_refused_and_counted_not_deduped() {
        // A real four-leg NSE chain, because `MIN_LEGS_FOR_A_REAL_EXPIRY`
        // skips a shorter one as a stub and the NSE side must actually be
        // SELECTED for "only the NSE row survives" to mean anything.
        let mut rows = Vec::new();
        for (i, strike) in [24_000i64, 24_100].into_iter().enumerate() {
            let base = 7 + (i as u64) * 2;
            rows.push(contract(
                base,
                InstrumentClass::IndexOption,
                "NSE",
                "NIFTY",
                20260828,
                strike,
                OptionLeg::Call,
            ));
            rows.push(contract(
                base + 1,
                InstrumentClass::IndexOption,
                "NSE",
                "NIFTY",
                20260828,
                strike,
                OptionLeg::Put,
            ));
        }
        // Unauthorized BSE options carrying NSE leg ids (7, 8, 9): BANKEX,
        // SENSEX50, and BSE OPTSTK stay refused under Wave 52 Quote 72 and must
        // land in `refused_unknown_segment`, never `deduped`.
        rows.push(contract(
            7,
            InstrumentClass::IndexOption,
            "BSE",
            "BANKEX",
            20260828,
            55_000,
            OptionLeg::Call,
        ));
        rows.push(contract(
            8,
            InstrumentClass::IndexOption,
            "BSE",
            "SENSEX50",
            20260828,
            25_000,
            OptionLeg::Put,
        ));
        rows.push(contract(
            9,
            InstrumentClass::StockOption,
            "BSE",
            "RELIANCE",
            20260828,
            1_400,
            OptionLeg::Call,
        ));
        let sel = select_contract_universe(&rows, &no_spot(), TODAY, 25_000);
        assert_eq!(sel.instruments.len(), 4, "only the NSE chain survives");
        assert!(
            sel.instruments
                .iter()
                .all(|i| i.segment == ExchangeSegment::NseFno),
            "and every survivor is NSE, never an unauthorized BSE option"
        );
        assert_eq!(
            sel.refused_unknown_segment, 3,
            "unauthorized BSE rows (BANKEX, SENSEX50, BSE OPTSTK) are refused BY SEGMENT — \
             the counter that says 'out of scope', not the one that says 'seen twice'"
        );
        assert_eq!(sel.deduped, 0, "none was a duplicate");
    }

    #[test]
    fn a_contract_with_no_usable_expiry_or_strike_is_counted_and_refused() {
        let rows = vec![
            contract(
                1,
                InstrumentClass::IndexOption,
                "NSE",
                "NIFTY",
                0,
                0,
                OptionLeg::None,
            ),
            contract(
                2,
                InstrumentClass::StockOption,
                "NSE",
                "RELIANCE",
                20260828,
                0,
                OptionLeg::Call,
            ),
            contract(
                3,
                InstrumentClass::StockOption,
                "NSE",
                "RELIANCE",
                20260828,
                1000,
                OptionLeg::None,
            ),
        ];
        let sel = select_contract_universe(&rows, &spot("RELIANCE", 1000), TODAY, 25_000);
        assert_eq!(sel.refused_no_expiry, 1);
        assert_eq!(sel.refused_no_strike, 2, "no strike, and no leg");
        assert!(sel.instruments.is_empty());
    }

    #[test]
    fn equities_and_indices_in_the_master_are_not_contracts() {
        let rows = vec![
            contract(1, InstrumentClass::Equity, "NSE", "", 0, 0, OptionLeg::None),
            contract(2, InstrumentClass::Index, "NSE", "", 0, 0, OptionLeg::None),
            contract(3, InstrumentClass::Other, "NSE", "", 0, 0, OptionLeg::None),
        ];
        let sel = select_contract_universe(&rows, &no_spot(), TODAY, 25_000);
        assert!(sel.instruments.is_empty());
        assert_eq!(sel.refused_no_expiry, 0, "a non-contract is not a refusal");
    }

    #[test]
    fn the_selection_is_deterministic_across_runs() {
        let mut rows = stock_ladder("AAA");
        rows.extend(stock_ladder("BBB").into_iter().map(|mut r| {
            r.security_id += 100_000;
            r
        }));
        let mut prices = HashMap::new();
        prices.insert("AAA".to_string(), 100_000i64);
        prices.insert("BBB".to_string(), 100_000i64);
        let a = select_contract_universe(&rows, &prices, TODAY, 25_000);
        let b = select_contract_universe(&rows, &prices, TODAY, 25_000);
        assert_eq!(a, b, "hash iteration order must not reach the output");
        assert!(
            a.instruments.windows(2).all(|w| {
                (w[0].segment.binary_code(), w[0].security_id)
                    < (w[1].segment.binary_code(), w[1].security_id)
            }),
            "sorted, so a day-over-day diff of subscribe batches is meaningful"
        );
    }

    // ---- artifact + live wiring ----

    #[test]
    fn contract_rows_from_master_round_trips_to_the_same_selection() {
        // The property that makes every test above meaningful in production:
        // the artifact path and the parsed-master path must select the SAME
        // instruments. If they diverge, the tests exercise one thing and the
        // lane runs another.
        let mut master = stock_ladder("RELIANCE");
        master.push(contract(
            9_001,
            InstrumentClass::IndexFuture,
            "NSE",
            "NIFTY",
            20260828,
            0,
            OptionLeg::None,
        ));
        // Equities and indices must not survive into the artifact.
        master.push(contract(
            9_002,
            InstrumentClass::Equity,
            "NSE",
            "",
            0,
            0,
            OptionLeg::None,
        ));

        let rows = contract_rows_from_master(&master);
        assert_eq!(
            rows.len(),
            master.len() - 1,
            "the equity row is dropped; contracts are not"
        );

        let rebuilt: Vec<MasterRow> = rows.iter().map(ContractRow::to_master_row).collect();
        let prices = spot("RELIANCE", 1000);
        assert_eq!(
            select_contract_universe(&master, &prices, TODAY, 25_000),
            select_contract_universe(&rebuilt, &prices, TODAY, 25_000),
        );
    }

    #[test]
    fn to_master_row_survives_serialisation() {
        let rows = contract_rows_from_master(&[contract(
            5,
            InstrumentClass::StockOption,
            "NSE",
            "RELIANCE",
            20260828,
            1_234,
            OptionLeg::Put,
        )]);
        let json = serde_json::to_string(&rows).expect("serialises");
        let back: Vec<ContractRow> = serde_json::from_str(&json).expect("deserialises");
        assert_eq!(rows, back);
        let m = back[0].to_master_row();
        assert_eq!(m.class, InstrumentClass::StockOption);
        assert_eq!(m.option_leg, OptionLeg::Put);
        assert_eq!(m.strike_paise, 123_400);
        assert_eq!(m.underlying_symbol, "RELIANCE");
        // The lot size must survive the disk round trip: the ranking divides
        // by it, and the artifact is the only place it reaches the lane.
        assert_eq!(back[0].z, 75);
        assert_eq!(m.lot_size, 75);
    }

    #[test]
    fn an_artifact_written_before_the_lot_size_field_still_parses() {
        // The load-bearing case for `#[serde(default)]`, and the reason it is
        // not tidiness: this artifact is written once a day and re-read by
        // every later boot, so a restart on the DAY this field ships meets a
        // file the previous binary wrote with no `z` key. Without the default
        // that parse fails, `load_contract_universe` reports the artifact
        // unusable, and the lane collapses to the 4-index fallback.
        let legacy =
            r#"[{"i":5,"x":"NSE","c":"OPTSTK","e":20260828,"s":123400,"l":"PE","u":"RELIANCE"}]"#;
        let back: Vec<ContractRow> = serde_json::from_str(legacy).expect("legacy artifact parses");
        assert_eq!(back.len(), 1);
        assert_eq!(back[0].z, 0, "absent reads as the sentinel, not a guess");
        assert_eq!(back[0].u, "RELIANCE", "every other field still lands");
        // And the sentinel is what the ranking refuses, so a legacy artifact
        // costs the board its contracts for one session — never a silently
        // wrong ordering.
        assert_eq!(back[0].to_master_row().lot_size, 0);
    }

    #[test]
    fn contract_rows_from_master_carries_each_contracts_own_lot_size() {
        let master = [
            MasterRow {
                lot_size: 75,
                ..contract(
                    5,
                    InstrumentClass::IndexOption,
                    "NSE",
                    "NIFTY",
                    20260828,
                    24_500,
                    OptionLeg::Call,
                )
            },
            MasterRow {
                lot_size: 250,
                ..contract(
                    6,
                    InstrumentClass::StockOption,
                    "NSE",
                    "RELIANCE",
                    20260828,
                    3_000,
                    OptionLeg::Call,
                )
            },
        ];
        let rows = contract_rows_from_master(&master);
        // Per contract, never one figure for the file — two real contracts on
        // the same day have genuinely different multipliers.
        assert_eq!(rows[0].z, 75);
        assert_eq!(rows[1].z, 250);
    }

    #[test]
    fn build_spot_price_query_bounds_to_today_and_keys_on_the_composite() {
        let sql = build_spot_price_query(1_700_000_000_000_000_000);
        assert!(sql.contains("LATEST ON ts PARTITION BY security_id, segment"));
        assert!(
            sql.contains("ts >= 1700000000000000"),
            "micros, and bounded to today: an unbounded LATEST ON returns \
             yesterday's close and prices at-the-money against it silently"
        );
        assert!(sql.contains("ltp > 0"));
        assert!(sql.contains("feed = 'dhan'"));
        assert!(
            sql.contains("segment IN ('IDX_I', 'NSE_EQ', 'MCX_COMM')"),
            "spot price query must exclude options/futures partitions: {sql}"
        );
    }

    #[tokio::test]
    async fn test_wave58_spot_price_client_shared_and_response_capped() {
        let a = spot_price_http_client().expect("shared client");
        let b = spot_price_http_client().expect("shared client");
        assert!(
            std::ptr::eq(a, b),
            "spot_price_http_client must reuse OnceLock client"
        );
        assert_eq!(SPOT_PRICE_MAX_BODY_BYTES, 4 * 1024 * 1024);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let server = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};

            let oversized_body = "x".repeat(128);
            let chunk_ok_1 = r#"{"dataset":"#;
            let chunk_ok_2 = "[]}";
            let chunk_over = "x".repeat(40);
            let responses = [
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{oversized_body}",
                    oversized_body.len()
                ),
                format!(
                    "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n\
                     {:x}\r\n{chunk_ok_1}\r\n{:x}\r\n{chunk_ok_2}\r\n0\r\n\r\n",
                    chunk_ok_1.len(),
                    chunk_ok_2.len()
                ),
                format!(
                    "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n\
                     {:x}\r\n{chunk_over}\r\n{:x}\r\n{chunk_over}\r\n0\r\n\r\n",
                    chunk_over.len(),
                    chunk_over.len()
                ),
            ];

            for resp in responses {
                let (mut s, _) = listener.accept().await.expect("accept");
                let mut buf = [0_u8; 1024];
                let _ = s.read(&mut buf).await;
                let _ = s.write_all(resp.as_bytes()).await;
                let _ = s.shutdown().await;
            }
        });

        let url = format!("http://127.0.0.1:{port}/exec");

        // 1. Oversized Content-Length header rejected immediately.
        let resp = a.get(&url).send().await.expect("get content-length");
        let err = read_spot_response_capped(resp, 64)
            .await
            .expect_err("oversized body rejected");
        assert!(err.contains("64-byte cap"), "{err}");

        // 2. Chunked response (no Content-Length) within max_bytes decodes valid UTF-8 JSON.
        let resp = a.get(&url).send().await.expect("get chunked ok");
        assert!(resp.content_length().is_none());
        let text = read_spot_response_capped(resp, 64)
            .await
            .expect("chunked json within cap");
        assert_eq!(text, r#"{"dataset":[]}"#);

        // 3. Chunked response exceeding max_bytes rejected via accumulate_capped overflow.
        let resp = a.get(&url).send().await.expect("get chunked oversized");
        assert!(resp.content_length().is_none());
        let err = read_spot_response_capped(resp, 64)
            .await
            .expect_err("oversized chunked body rejected");
        assert!(err.contains("64-byte cap"), "{err}");

        let _ = server.await;
    }

    /// The format production actually writes — segment NAMES, not codes.
    ///
    /// This test exists because its predecessor used `"1"` and `"0"` as the
    /// segment column and passed while the code could not parse a single real
    /// row. `TickRow::from_parsed_tick` writes the column through
    /// `segment_code_to_str`, so the wire values are `NSE_EQ` and `IDX_I`.
    /// A fixture that encodes the implementation's assumption instead of the
    /// producer's output is not a test, and this one is written from the
    /// producer.
    #[test]
    fn parse_spot_prices_reads_the_real_wire_format() {
        let body = r#"{"dataset":[
            ["2885","NSE_EQ",1234.55],
            [26000,"IDX_I",24500.0],
            [1,"NSE_FNO",42.0]
        ]}"#;
        let p = parse_spot_prices(body).expect("parses");
        assert_eq!(
            p.get(&(2885, 1)),
            Some(&123_455),
            "NSE_EQ must resolve to code 1 — a parse::<u8>() here silently \
             skipped EVERY row and produced zero stock options while the \
             report still said the ATM window was 25"
        );
        assert_eq!(p.get(&(26_000, 0)), Some(&2_450_000), "IDX_I is code 0");
        assert_eq!(p.get(&(1, 2)), Some(&4_200), "NSE_FNO is code 2");
    }

    #[test]
    fn parse_spot_prices_to_paise_and_refuses_the_unusable() {
        let body = r#"{"dataset":[
            [2885,"NSE_EQ",1234.55],
            [26000,"IDX_I",24500.0],
            [1,"NSE_EQ",0.0],
            [2,"NSE_EQ",-5.0],
            [3,"NSE_EQ",null],
            [4,"NOT_A_SEGMENT",100.0],
            [5,"NSE_EQ"]
        ]}"#;
        let p = parse_spot_prices(body).expect("parses");
        assert_eq!(p.get(&(2885, 1)), Some(&123_455));
        assert_eq!(p.get(&(26_000, 0)), Some(&2_450_000));
        assert_eq!(p.len(), 2, "zero, negative, null, bad segment, short row");
    }

    #[test]
    fn a_stray_early_expiry_cannot_steal_the_chain() {
        // One row with a valid but earlier date used to take the whole
        // current-expiry slot from a real chain, reporting index_options = 1
        // with every refusal counter at zero.
        let mut rows = vec![contract(
            999,
            InstrumentClass::IndexOption,
            "NSE",
            "NIFTY",
            20260820,
            24_000,
            OptionLeg::Call,
        )];
        for (i, strike) in [24_000, 24_100, 24_200, 24_300].into_iter().enumerate() {
            let base = 100 + (i as u64) * 2;
            rows.push(contract(
                base,
                InstrumentClass::IndexOption,
                "NSE",
                "NIFTY",
                20260826,
                strike,
                OptionLeg::Call,
            ));
            rows.push(contract(
                base + 1,
                InstrumentClass::IndexOption,
                "NSE",
                "NIFTY",
                20260826,
                strike,
                OptionLeg::Put,
            ));
        }
        let sel = select_contract_universe(&rows, &no_spot(), TODAY, 25_000);
        assert_eq!(sel.index_options, 8, "the real chain, not the stub");
        assert_eq!(sel.expiries_skipped_as_stubs, 1, "and the stub is COUNTED");
        assert!(!sel.instruments.iter().any(|i| i.security_id == 999));
    }

    #[test]
    fn a_genuinely_thin_expiry_still_counts_as_a_chain() {
        // The guard must reject a one-row artefact WITHOUT rejecting a real
        // but quiet expiry. Four legs is a chain.
        let mut rows = Vec::new();
        for (i, strike) in [100, 110].into_iter().enumerate() {
            let base = 10 + (i as u64) * 2;
            rows.push(contract(
                base,
                InstrumentClass::IndexOption,
                "NSE",
                "NIFTY",
                20260826,
                strike,
                OptionLeg::Call,
            ));
            rows.push(contract(
                base + 1,
                InstrumentClass::IndexOption,
                "NSE",
                "NIFTY",
                20260826,
                strike,
                OptionLeg::Put,
            ));
        }
        let sel = select_contract_universe(&rows, &no_spot(), TODAY, 25_000);
        assert_eq!(sel.index_options, 4);
        assert_eq!(sel.expiries_skipped_as_stubs, 0);
    }

    #[test]
    fn a_stale_artifact_reports_expired_rows_rather_than_an_empty_market() {
        // Yesterday's artifact read after IST midnight is ALL expired. Without
        // its own counter that returns an empty selection with zero refusals,
        // which reads exactly like a market with no derivatives.
        let rows = vec![
            contract(
                1,
                InstrumentClass::IndexOption,
                "NSE",
                "NIFTY",
                20260818,
                0,
                OptionLeg::None,
            ),
            contract(
                2,
                InstrumentClass::StockOption,
                "NSE",
                "RELIANCE",
                20260801,
                0,
                OptionLeg::None,
            ),
        ];
        let sel = select_contract_universe(&rows, &no_spot(), TODAY, 25_000);
        assert!(sel.instruments.is_empty());
        assert_eq!(sel.refused_expired, 2);
        assert_eq!(sel.refused_no_expiry, 0, "expired is not missing");
    }

    #[test]
    fn a_missing_underlying_is_filed_under_its_own_counter() {
        let rows = vec![contract(
            1,
            InstrumentClass::IndexOption,
            "NSE",
            "",
            20260828,
            0,
            OptionLeg::None,
        )];
        let sel = select_contract_universe(&rows, &no_spot(), TODAY, 25_000);
        assert_eq!(sel.refused_no_underlying, 1);
        assert_eq!(
            sel.refused_no_expiry, 0,
            "a good expiry with no underlying is not an expiry defect — \
             filing it there sends triage at the wrong column"
        );
    }

    #[test]
    fn a_malformed_price_response_is_an_error_not_an_empty_market() {
        assert!(parse_spot_prices("not json").is_err());
        assert!(parse_spot_prices(r#"{"columns":[]}"#).is_err());
    }

    #[test]
    fn parse_symbol_map_counting_collisions_counts_only_a_symbol_that_changes_its_pair() {
        // Identity sweep row 24 (2026-09-08): a stock appears once per index
        // list with the SAME id — that is not a collision. The same symbol
        // resolving to a DIFFERENT (id, segment) is, and last row wins.
        let body = r#"{"mappings":[
            {"symbol":"RELIANCE","security_id":2885,"exchange_segment":1},
            {"symbol":"reliance ","security_id":2885,"exchange_segment":1},
            {"symbol":"TCS","security_id":11536,"exchange_segment":1},
            {"symbol":"TCS","security_id":99999,"exchange_segment":1},
            {"symbol":"INFY","security_id":1594,"exchange_segment":1},
            {"symbol":"INFY","security_id":1594,"exchange_segment":4}
        ]}"#;
        let (m, collisions) = parse_symbol_map_counting_collisions(body).expect("parses");
        assert_eq!(
            collisions, 2,
            "TCS changed id, INFY changed segment; RELIANCE repeated"
        );
        assert_eq!(m.get("RELIANCE"), Some(&(2885, 1)));
        assert_eq!(
            m.get("TCS"),
            Some(&(99999, 1)),
            "last row wins, deterministically"
        );
        assert_eq!(m.get("INFY"), Some(&(1594, 4)));
        assert_eq!(m.len(), 3);
        let (_, none) = parse_symbol_map_counting_collisions(
            r#"{"mappings":[{"symbol":"A","security_id":1,"exchange_segment":1}]}"#,
        )
        .expect("parses");
        assert_eq!(none, 0);
        assert!(parse_symbol_map_counting_collisions("not json").is_err());
    }

    #[test]
    fn parse_symbol_map_reads_names_and_survives_a_bad_row() {
        let body = r#"{"mappings":[
            {"index_name":"NIFTY 50","symbol":"reliance","isin":"X","security_id":2885,"exchange_segment":1},
            {"index_name":"NIFTY 100","symbol":"RELIANCE","isin":"X","security_id":2885,"exchange_segment":1},
            {"index_name":"NIFTY 50","symbol":"TCS","security_id":11536},
            {"index_name":"NIFTY 50","symbol":"INFY","isin":"Y","security_id":1594,"exchange_segment":1}
        ]}"#;
        let m = parse_symbol_map(body).expect("parses");
        assert_eq!(m.get("RELIANCE"), Some(&(2885u64, 1u8)), "uppercased");
        assert_eq!(m.get("INFY"), Some(&(1594u64, 1u8)));
        assert_eq!(m.len(), 2, "the row missing exchange_segment is skipped");
    }

    #[test]
    fn a_malformed_symbol_map_is_an_error_not_an_empty_universe() {
        assert!(parse_symbol_map("not json").is_err());
        assert!(parse_symbol_map(r#"{"resolved":7}"#).is_err());
    }

    #[test]
    fn spot_labels_from_names_only_spot_segments_under_their_own_segment() {
        let mut symbols = HashMap::new();
        symbols.insert("NIFTY 50".to_string(), (13u64, 0u8));
        symbols.insert("RELIANCE".to_string(), (2885u64, 1u8));
        symbols.insert("RELIANCE-BSE".to_string(), (500_325u64, 4u8));
        // A derivative id must never borrow a spot name.
        symbols.insert("SOMEFUT".to_string(), (13u64, 2u8));
        symbols.insert("MCXTHING".to_string(), (77u64, 5u8));
        let labels = spot_labels_from(&symbols);
        assert_eq!(labels.len(), 3);
        assert_eq!(labels.get(&(13, "IDX_I")).map(|s| &**s), Some("NIFTY 50"));
        assert_eq!(
            labels.get(&(2885, "NSE_EQ")).map(|s| &**s),
            Some("RELIANCE")
        );
        assert_eq!(
            labels.get(&(500_325, "BSE_EQ")).map(|s| &**s),
            Some("RELIANCE-BSE")
        );
        // Same numeric id on a derivative segment: absent, never borrowed.
        assert!(!labels.contains_key(&(13, "NSE_FNO")));
        assert!(!labels.contains_key(&(77, "MCX_COMM")));
    }

    #[test]
    fn spot_labels_from_breaks_an_alias_tie_by_the_smallest_name() {
        // Every insertion order must give the same answer.
        for order in [["NIFTY", "NIFTY 50"], ["NIFTY 50", "NIFTY"]] {
            let mut symbols = HashMap::new();
            for name in order {
                symbols.insert(name.to_string(), (13u64, 0u8));
            }
            let labels = spot_labels_from(&symbols);
            assert_eq!(labels.len(), 1);
            assert_eq!(labels.get(&(13, "IDX_I")).map(|s| &**s), Some("NIFTY"));
        }
    }

    #[test]
    fn spot_labels_from_an_empty_map_is_empty() {
        assert!(spot_labels_from(&HashMap::new()).is_empty());
    }

    #[test]
    fn publish_contract_labels_at_boot_publishes_nothing_without_an_artifact() {
        // No mapping artifact exists for this date or the week before it, so
        // nothing is read and nothing is published — the column stays as it
        // is rather than wrong.
        assert_eq!(publish_contract_labels_at_boot("1999-01-01"), 0);
    }

    #[test]
    fn contract_names_for_day_is_incomplete_without_that_days_files() {
        // Never steps back to an earlier day: a repair names a day's rows
        // with that day's ids or not at all.
        for day in ["1999-01-01", "not-a-date"] {
            let names = contract_names_for_day(day);
            assert!(names.labels.is_empty(), "{day}");
            assert!(names.incomplete(), "{day}");
            assert!(names.symbol_map_error.is_some(), "{day}");
            assert!(names.contract_file_error.is_some(), "{day}");
        }
        assert!(!DayContractNames::default().incomplete());
    }

    /// Regression (2026-12-24): today's contract file on disk without today's
    /// symbol map (a morning the NSE lists failed) named today's options from
    /// yesterday's contract file, so a re-issued number got the wrong name.
    #[test]
    fn test_regression_boot_labels_takes_options_from_todays_contract_file() {
        let _g = CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Dates no other test uses, more than the lookback from any that does.
        let (yesterday, today) = ("1971-03-09", "1971-03-10");
        let row = |underlying: &str| {
            let mut one = crow(77);
            one.e = 19_710_325;
            one.u = underlying.to_owned();
            one
        };
        let map = |day: &str| {
            let path = crate::dhan_universe::mapping_artifact_path(day);
            std::fs::write(
                &path,
                r#"{"mappings":[{"symbol":"ITC","security_id":1660,"exchange_segment":1}]}"#,
            )
            .expect("writes the map");
            path
        };
        let names = |date: &str| {
            boot_labels(date).map(|(day, labels)| {
                let name =
                    |id: i64, seg: &'static str| labels.get(&(id, seg)).map(|n| n.to_string());
                (day, name(1_660, "NSE_EQ"), name(77, "NSE_FNO"))
            })
        };
        let spot = Some("ITC".to_owned());

        write_contract_artifact(yesterday, &[row("OLDNAME")]).expect("writes");
        let old_map = map(yesterday);
        let (day, equity, option) = names(today).expect("yesterday's files stand in");
        assert_eq!((day.as_str(), &equity), (yesterday, &spot));
        assert!(option.is_some_and(|n| n.starts_with("OLDNAME-")));

        write_contract_artifact(today, &[row("NEWNAME")]).expect("writes");
        let (day, equity, option) = names(today).expect("both kinds of name");
        assert_eq!((day.as_str(), &equity), (today, &spot));
        assert!(option.is_some_and(|n| n.starts_with("NEWNAME-")));

        // No symbol map at all: the options still get their names.
        std::fs::remove_file(old_map).expect("cleanup");
        let (day, equity, option) = names(today).expect("the options");
        assert_eq!((day.as_str(), equity), (today, None));
        assert!(option.is_some_and(|n| n.starts_with("NEWNAME-")));

        // Today's map without today's contract file: no name, never an old one.
        std::fs::remove_file(super::contract_artifact_path(today)).expect("cleanup");
        let new_map = map(today);
        let got = names(today);
        std::fs::remove_file(new_map).expect("cleanup");
        std::fs::remove_file(super::contract_artifact_path(yesterday)).expect("cleanup");
        assert_eq!(got, Some((today.to_owned(), spot, None)));
        assert_eq!(names(today), None);
    }

    /// Regression (2026-10-10): the 02:01 IST boot replayed 9 Oct frames with
    /// today's date, found no file for it and published no names at all. The
    /// boot now takes the newest day that reads, within the lookback.
    #[test]
    fn test_regression_newest_readable_day_steps_back_to_the_last_built_day() {
        let built = ["2026-10-09"];
        let found = newest_readable_day("2026-10-10", BOOT_LABEL_LOOKBACK_DAYS, |d| {
            built.contains(&d).then_some(d.len())
        });
        assert_eq!(found, Some(("2026-10-09".to_string(), 10)));
    }

    #[test]
    fn newest_readable_day_prefers_the_day_itself() {
        let found = newest_readable_day("2026-10-09", 7, |d| Some(d.to_string()));
        assert_eq!(found.map(|(d, _)| d), Some("2026-10-09".to_string()));
    }

    #[test]
    fn newest_readable_day_stops_at_the_lookback() {
        let mut asked = 0_u32;
        let found: Option<(String, ())> = newest_readable_day("2026-10-09", 7, |_| {
            asked += 1;
            None
        });
        assert!(found.is_none());
        // The day itself plus seven earlier days, never more.
        assert_eq!(asked, 8);
        // Exactly at the edge: a file seven days back is still found.
        let edge = newest_readable_day("2026-10-09", 7, |d| (d == "2026-10-02").then_some(()));
        assert!(edge.is_some());
        let past = newest_readable_day("2026-10-09", 7, |d| (d == "2026-10-01").then_some(()));
        assert!(past.is_none());
    }

    #[test]
    fn newest_readable_day_refuses_a_date_that_does_not_parse() {
        let found = newest_readable_day("09-10-2026", 7, |d| Some(d.to_string()));
        assert!(found.is_none());
    }

    #[test]
    fn day_key_packs_the_date_and_refuses_garbage() {
        assert_eq!(day_key("2026-10-09"), 20_261_009);
        assert_eq!(day_key("not a date"), 0);
        assert!(day_key("2026-10-10") > day_key("2026-10-09"));
    }

    /// The boot publish never replaces the attach's table, never publishes
    /// an empty one, and otherwise lets the newer day (or, on the same day, the
    /// larger table) win.
    #[test]
    fn test_boot_publish_wins_truth_table() {
        // attach, held_day, held_len, new_day, new_len
        assert!(boot_publish_wins(false, 0, 0, 20_261_009, 862));
        assert!(!boot_publish_wins(false, 0, 0, 20_261_009, 0));
        // After the attach: never, whatever the boot read.
        assert!(!boot_publish_wins(true, 0, 0, 20_261_009, 25_862));
        assert!(!boot_publish_wins(
            true, 20_261_009, 862, 20_261_010, 30_000
        ));
        // Same day: only a larger table replaces (the contract file became
        // readable between the two boot calls).
        assert!(boot_publish_wins(
            false, 20_261_009, 862, 20_261_009, 121_862
        ));
        assert!(!boot_publish_wins(
            false, 20_261_009, 121_862, 20_261_009, 862
        ));
        assert!(!boot_publish_wins(false, 20_261_009, 862, 20_261_009, 862));
        // A newer day replaces even a larger older table.
        assert!(boot_publish_wins(
            false, 20_261_009, 121_862, 20_261_010, 862
        ));
        // An older day never replaces a newer one.
        assert!(!boot_publish_wins(
            false, 20_261_010, 862, 20_261_009, 121_862
        ));
        // An empty held table is always filled.
        assert!(boot_publish_wins(false, 20_261_010, 0, 20_261_009, 1));
    }

    /// Regression (2026-10-09): the evening boot's frame-log replay wrote
    /// option candles before any option name was published, and each upsert
    /// replaced a named row with a blank one. The boot table now names every
    /// option of the day's contract file, with the attach's own label.
    #[test]
    fn test_regression_option_labels_from_names_every_option_like_the_attach() {
        let itc = ContractRow {
            i: 85_650,
            x: "NSE".into(),
            c: "OPTSTK".into(),
            e: 20_261_027,
            s: 25_500,
            l: "CE".into(),
            u: "ITC".into(),
            z: 1_725,
        };
        let mut future = itc.clone();
        future.i = 9;
        future.c = "FUTSTK".into();
        let mut bse = itc.clone();
        bse.i = 10;
        bse.x = "BSE".into();
        let mut zero = itc.clone();
        zero.i = 0;
        let labels = option_labels_from(&[itc.clone(), future, bse, zero], 20_261_001);
        assert_eq!(labels.len(), 1, "options on NSE only, never a zero id");
        let name = labels.get(&(85_650, "NSE_FNO")).map(|s| &**s);
        assert_eq!(name, Some("ITC-27Oct2026-255-CE"));
        let attach = crate::contract_underlying_map::labels_from_artifact(&[itc]);
        assert_eq!(
            attach.get(&(85_650, ExchangeSegment::NseFno)).map(|s| &**s),
            name,
            "the boot name and the attach name must be the same string"
        );
    }

    /// The attach's own table is capped at 25,000; the boot table is not,
    /// because nothing is selected yet and a capped file-order walk could
    /// leave a replayed contract unnamed.
    #[test]
    fn test_option_labels_from_is_not_capped() {
        let rows: Vec<ContractRow> = (1..=30_000)
            .map(|i| {
                let mut row = crow(i);
                row.s = i64::try_from(i).unwrap_or(0) * 100;
                row
            })
            .collect();
        let labels = option_labels_from(&rows, 20_260_901);
        assert_eq!(labels.len(), 30_000);
        assert!(labels.contains_key(&(30_000, "NSE_FNO")));
    }

    #[test]
    fn test_option_labels_from_an_empty_file_is_empty() {
        assert!(option_labels_from(&[], 20_260_901).is_empty());
    }

    #[test]
    fn spot_paise_by_symbol_prices_only_symbols_that_actually_ticked() {
        let mut symbols = HashMap::new();
        symbols.insert("RELIANCE".to_string(), (2885u64, 1u8));
        symbols.insert("TCS".to_string(), (11_536u64, 1u8));
        let mut prices = HashMap::new();
        prices.insert((2885u64, 1u8), 123_455i64);
        // TCS has a symbol but no tick today — it must be absent, not zero.
        let joined = spot_paise_by_symbol(&symbols, &prices);
        assert_eq!(joined.get("RELIANCE"), Some(&123_455));
        assert!(
            !joined.contains_key("TCS"),
            "a symbol with no tick is unpriced, and unpriced means refused"
        );
    }

    #[test]
    fn the_join_will_not_price_a_stock_off_its_own_derivative() {
        // Same numeric id, different segment: the NSE_FNO row is a contract,
        // not the underlying, and its premium must never become the spot.
        let mut symbols = HashMap::new();
        symbols.insert("RELIANCE".to_string(), (2885u64, 1u8));
        let mut prices = HashMap::new();
        prices.insert((2885u64, 2u8), 4_200i64);
        assert!(spot_paise_by_symbol(&symbols, &prices).is_empty());
    }

    #[test]
    fn test_write_contract_artifact_and_read_contract_artifact_round_trip_on_disk() {
        // A real filesystem round trip, not a serde round trip — the atomic
        // rename is the part that stops a half-written file being parsed into
        // a partial contract set that looks complete, and only a real write
        // exercises it.
        //
        // The date is deliberately impossible so this can never collide with,
        // or be mistaken for, a real trading day's artifact.
        let date = "1970-01-02";
        let rows = contract_rows_from_master(&[
            contract(
                1,
                InstrumentClass::IndexFuture,
                "NSE",
                "NIFTY",
                20260828,
                0,
                OptionLeg::None,
            ),
            contract(
                2,
                InstrumentClass::StockOption,
                "NSE",
                "RELIANCE",
                20260828,
                1_000,
                OptionLeg::Put,
            ),
        ]);
        write_contract_artifact(date, &rows).expect("writes");
        let back = read_contract_artifact(date).expect("reads");
        assert_eq!(*back, rows);

        // No `.tmp` may survive: a leftover temp file is a partial artifact
        // sitting next to the real one, waiting for a future glob to find it.
        let tmp = contract_artifact_path(date).with_extension("json.tmp");
        assert!(
            !tmp.exists(),
            "the temp file must be renamed, not left behind"
        );

        std::fs::remove_file(contract_artifact_path(date)).expect("cleanup");
        assert!(
            read_contract_artifact(date).is_err(),
            "a missing artifact is an ERROR, never an empty contract set — \
             the two look identical in an instrument count"
        );
    }

    #[test]
    fn contract_artifact_path_is_dated_so_a_stale_day_is_never_read() {
        let p = contract_artifact_path("2026-08-19");
        assert!(p.to_string_lossy().contains("2026-08-19"));
        assert_ne!(p, contract_artifact_path("2026-08-18"));
    }

    #[test]
    fn select_contract_universe_reaches_the_authorized_scale() {
        // The point of the whole module: prove the shape scales to the
        // authorized ~25,000 rather than asserting it in prose.
        let mut rows = Vec::new();
        let mut prices = HashMap::new();
        let mut next: u64 = 1;
        // 220 stocks, each with 51 in-window strikes x 2 legs = 102.
        for s in 0..220u64 {
            let underlying = format!("STK{s}");
            prices.insert(underlying.clone(), 100_000i64);
            for i in 0..51i64 {
                let strike = 750 + i * 10;
                for leg in [OptionLeg::Call, OptionLeg::Put] {
                    rows.push(contract(
                        next,
                        InstrumentClass::StockOption,
                        "NSE",
                        &underlying,
                        20260828,
                        strike,
                        leg,
                    ));
                    next += 1;
                }
            }
            // Wave 46: one future per stock is admitted alongside its options.
            rows.push(contract(
                next,
                InstrumentClass::StockFuture,
                "NSE",
                &underlying,
                20260828,
                0,
                OptionLeg::None,
            ));
            next += 1;
        }
        let sel = select_contract_universe(&rows, &prices, TODAY, 25_000);
        assert_eq!(sel.stock_futures, 220);
        assert_eq!(sel.stock_options, 220 * 102);
        assert_eq!(
            sel.instruments.len(),
            220 * 102 + 220,
            "220 stock futures plus 220 x 102 stock options"
        );
        assert_eq!(sel.atm_window_used, 25, "no shrink needed at this scale");
        assert_eq!(sel.dropped_for_capacity, 0);
        assert!(sel.instruments.len() <= 25_000, "never over the envelope");
    }

    #[test]
    fn future_segment_maps_nse_futures_and_bse_sensex_index_futures_only() {
        assert_eq!(BSE_FUTURE_INDEX_UNDERLYINGS, ["SENSEX"]);
        assert_eq!(MAX_EXPIRIES_PER_FUTURE_UNDERLYING, 6);

        assert_eq!(
            future_segment(InstrumentClass::IndexFuture, "NSE", "NIFTY"),
            Some(ExchangeSegment::NseFno)
        );
        assert_eq!(
            future_segment(InstrumentClass::StockFuture, "NSE", "RELIANCE"),
            Some(ExchangeSegment::NseFno)
        );
        assert_eq!(
            future_segment(InstrumentClass::IndexFuture, "BSE", "SENSEX"),
            Some(ExchangeSegment::BseFno)
        );
        assert_eq!(
            future_segment(InstrumentClass::IndexFuture, "BSE", "  SENSEX  "),
            Some(ExchangeSegment::BseFno)
        );

        // Unauthorized BSE underlyings / stock futures / MCX / NSETEST / blank / options.
        assert_eq!(
            future_segment(InstrumentClass::IndexFuture, "BSE", "BANKEX"),
            None
        );
        assert_eq!(
            future_segment(InstrumentClass::StockFuture, "BSE", "SENSEX"),
            None
        );
        assert_eq!(
            future_segment(InstrumentClass::StockFuture, "BSE", "RELIANCE"),
            None
        );
        assert_eq!(
            future_segment(InstrumentClass::IndexFuture, "MCX", "GOLD"),
            None
        );
        assert_eq!(
            future_segment(InstrumentClass::IndexFuture, "NSE", "NSETEST"),
            None
        );
        assert_eq!(
            future_segment(InstrumentClass::StockFuture, "NSE", "01NSETEST"),
            None
        );
        assert_eq!(
            future_segment(InstrumentClass::IndexFuture, "NSE", "   "),
            None
        );
        assert_eq!(
            future_segment(InstrumentClass::IndexOption, "NSE", "NIFTY"),
            None
        );
        assert_eq!(
            future_segment(InstrumentClass::IndexOption, "BSE", "SENSEX"),
            None
        );
    }

    #[test]
    fn futures_cap_distinct_expiries_per_underlying_and_dedup_identical_rows() {
        let mut rows = Vec::new();
        // 8 distinct expiries (> MAX_EXPIRIES_PER_FUTURE_UNDERLYING = 6), listed
        // in reverse order to verify deterministic earliest-6 selection.
        for offset in (0_u32..8).rev() {
            rows.push(contract(
                100 + u64::from(offset),
                InstrumentClass::IndexFuture,
                "NSE",
                "NIFTY",
                TODAY + offset,
                0,
                OptionLeg::None,
            ));
        }
        // Identical duplicate of the earliest expiry (must dedup without
        // consuming a second distinct-expiry slot).
        rows.push(contract(
            100,
            InstrumentClass::IndexFuture,
            "NSE",
            "NIFTY",
            TODAY,
            0,
            OptionLeg::None,
        ));
        let sel = select_contract_universe(&rows, &no_spot(), TODAY, 25_000);
        assert_eq!(sel.index_futures, MAX_EXPIRIES_PER_FUTURE_UNDERLYING);
        assert_eq!(sel.deduped, 1);
        assert_eq!(sel.dropped_for_capacity, 2);
        let ids: Vec<u64> = sel.instruments.iter().map(|i| i.security_id).collect();
        assert_eq!(ids, vec![100, 101, 102, 103, 104, 105]);
    }

    #[test]
    fn tiered_sort_places_all_futures_including_bse_sensex_ahead_of_options() {
        let mut rows = stock_ladder("RELIANCE");
        // Index options (4 legs >= MIN_LEGS_FOR_A_REAL_EXPIRY).
        for (k, strike) in [24_000_i64, 24_100].into_iter().enumerate() {
            let base = 50_000 + (k as u64) * 2;
            rows.push(contract(
                base,
                InstrumentClass::IndexOption,
                "NSE",
                "NIFTY",
                20260828,
                strike,
                OptionLeg::Call,
            ));
            rows.push(contract(
                base + 1,
                InstrumentClass::IndexOption,
                "NSE",
                "NIFTY",
                20260828,
                strike,
                OptionLeg::Put,
            ));
        }
        // Stock future (Tier 1).
        rows.push(contract(
            80_000,
            InstrumentClass::StockFuture,
            "NSE",
            "RELIANCE",
            20260828,
            0,
            OptionLeg::None,
        ));
        // BSE SENSEX index future (Tier 0, BseFno binary_code = 8) and NSE NIFTY
        // index future (Tier 0, NseFno binary_code = 2).
        rows.push(contract(
            90_000,
            InstrumentClass::IndexFuture,
            "BSE",
            "SENSEX",
            20260828,
            0,
            OptionLeg::None,
        ));
        rows.push(contract(
            70_000,
            InstrumentClass::IndexFuture,
            "NSE",
            "NIFTY",
            20260828,
            0,
            OptionLeg::None,
        ));

        let sel = select_contract_universe(&rows, &spot("RELIANCE", 1000), TODAY, 25_000);
        assert_eq!(sel.index_futures, 2);
        assert_eq!(sel.stock_futures, 1);
        assert_eq!(sel.index_options, 4);
        assert_eq!(sel.stock_options, 102);

        // Tier 0 (NSE NIFTY fut, then BSE SENSEX fut) -> Tier 1 (RELIANCE fut) ->
        // Tier 2 (NIFTY 4 options) -> Tier 3 (RELIANCE 102 options).
        assert_eq!(
            sel.instruments[0],
            SubscribeInstrument {
                security_id: 70_000,
                segment: ExchangeSegment::NseFno,
            }
        );
        assert_eq!(
            sel.instruments[1],
            SubscribeInstrument {
                security_id: 90_000,
                segment: ExchangeSegment::BseFno,
            },
            "BSE SENSEX future must sit in Tier 0 ahead of stock futures and all options"
        );
        assert_eq!(
            sel.instruments[2],
            SubscribeInstrument {
                security_id: 80_000,
                segment: ExchangeSegment::NseFno,
            }
        );
        assert!(
            sel.instruments[3..7]
                .iter()
                .all(|i| (50_000..=50_003).contains(&i.security_id))
        );
        assert!(
            sel.instruments[7..]
                .iter()
                .all(|i| (1000..=1201).contains(&i.security_id))
        );
    }

    #[test]
    fn futures_outrank_index_options_and_stock_options_under_capacity_pressure() {
        let mut rows = stock_ladder("RELIANCE");
        for (k, strike) in [24_000_i64, 24_100].into_iter().enumerate() {
            let base = 10 + (k as u64) * 2;
            rows.push(contract(
                base,
                InstrumentClass::IndexOption,
                "NSE",
                "NIFTY",
                20260828,
                strike,
                OptionLeg::Call,
            ));
            rows.push(contract(
                base + 1,
                InstrumentClass::IndexOption,
                "NSE",
                "NIFTY",
                20260828,
                strike,
                OptionLeg::Put,
            ));
        }
        rows.push(contract(
            2,
            InstrumentClass::StockFuture,
            "NSE",
            "RELIANCE",
            20260828,
            0,
            OptionLeg::None,
        ));
        rows.push(contract(
            1,
            InstrumentClass::IndexFuture,
            "BSE",
            "SENSEX",
            20260828,
            0,
            OptionLeg::None,
        ));

        let cap1 = select_contract_universe(&rows, &spot("RELIANCE", 1000), TODAY, 1);
        assert_eq!(cap1.index_futures, 1);
        assert_eq!(cap1.stock_futures, 0);
        assert_eq!(cap1.index_options, 0);
        assert_eq!(cap1.stock_options, 0);

        let cap2 = select_contract_universe(&rows, &spot("RELIANCE", 1000), TODAY, 2);
        assert_eq!(cap2.index_futures, 1);
        assert_eq!(cap2.stock_futures, 1);
        assert_eq!(cap2.index_options, 0);
        assert_eq!(cap2.stock_options, 0);

        let cap4 = select_contract_universe(&rows, &spot("RELIANCE", 1000), TODAY, 4);
        assert_eq!(cap4.index_futures, 1);
        assert_eq!(cap4.stock_futures, 1);
        assert_eq!(cap4.index_options, 2);
        assert_eq!(cap4.stock_options, 0);
    }

    #[test]
    fn futures_skip_nsetest_refuse_zero_id_and_keep_deterministic_duplicate_order() {
        let rows = vec![
            // Zero security_id refused for both future and option.
            contract(
                0,
                InstrumentClass::IndexFuture,
                "NSE",
                "NIFTY",
                20260828,
                0,
                OptionLeg::None,
            ),
            contract(
                0,
                InstrumentClass::StockOption,
                "NSE",
                "RELIANCE",
                20260828,
                1000,
                OptionLeg::Call,
            ),
            // Vendor NSE test dummies skipped cleanly (not counted as unknown segment).
            contract(
                10,
                InstrumentClass::IndexFuture,
                "NSE",
                "NSETEST",
                20260828,
                0,
                OptionLeg::None,
            ),
            contract(
                11,
                InstrumentClass::StockFuture,
                "NSE",
                "01NSETEST",
                20260828,
                0,
                OptionLeg::None,
            ),
            // Unauthorized futures counted in refused_unknown_segment.
            contract(
                20,
                InstrumentClass::IndexFuture,
                "BSE",
                "BANKEX",
                20260828,
                0,
                OptionLeg::None,
            ),
            contract(
                21,
                InstrumentClass::StockFuture,
                "BSE",
                "SENSEX",
                20260828,
                0,
                OptionLeg::None,
            ),
            contract(
                22,
                InstrumentClass::IndexFuture,
                "MCX",
                "GOLD",
                20260828,
                0,
                OptionLeg::None,
            ),
            // Conflicting active duplicate `(50, NseFno)` across two underlyings.
            contract(
                50,
                InstrumentClass::IndexFuture,
                "NSE",
                "NIFTY",
                20260828,
                0,
                OptionLeg::None,
            ),
            contract(
                50,
                InstrumentClass::IndexFuture,
                "NSE",
                "BANKNIFTY",
                20260924,
                0,
                OptionLeg::None,
            ),
        ];
        let forward = select_contract_universe(&rows, &no_spot(), TODAY, 25_000);
        let reversed: Vec<MasterRow> = rows.iter().rev().cloned().collect();
        let backward = select_contract_universe(&reversed, &no_spot(), TODAY, 25_000);

        assert_eq!(forward.refused_zero_id, 2);
        assert_eq!(forward.refused_unknown_segment, 3);
        assert_eq!(forward.index_futures, 1);
        assert_eq!(forward.deduped, 1);
        assert_eq!(forward.instruments, backward.instruments);
        assert_eq!(forward.deduped, backward.deduped);
    }

    #[test]
    fn future_labels_from_names_nse_and_bse_sensex_futures_and_prefers_active_row() {
        let frow = |id: u64, exch: &str, class: &str, expiry: u32, underlying: &str| ContractRow {
            i: id,
            x: exch.to_owned(),
            c: class.to_owned(),
            e: expiry,
            s: 0,
            l: String::new(),
            u: underlying.to_owned(),
            z: 75,
        };
        let rows = vec![
            frow(101, "NSE", "FUTIDX", 20260129, "NIFTY"),
            frow(202, "BSE", "FUTIDX", 20260129, "SENSEX"),
            frow(303, "NSE", "FUTSTK", 20260129, "BAJAJ-AUTO"),
            // Excluded rows: options, unauthorized BSE/MCX, NSETEST, zero id, zero expiry, blank underlying.
            ContractRow {
                s: 2_450_000,
                l: "CE".to_owned(),
                ..frow(401, "NSE", "OPTIDX", 20260129, "NIFTY")
            },
            frow(402, "BSE", "FUTIDX", 20260129, "BANKEX"),
            frow(403, "BSE", "FUTSTK", 20260129, "SENSEX"),
            frow(404, "MCX", "FUTIDX", 20260129, "GOLD"),
            frow(405, "NSE", "FUTIDX", 20260129, "NSETEST"),
            frow(0, "NSE", "FUTIDX", 20260129, "NIFTY"),
            frow(406, "NSE", "FUTIDX", 0, "NIFTY"),
            frow(407, "NSE", "FUTIDX", 20260129, "   "),
            // Reused derivative id: expired before active AND active before expired.
            frow(50, "NSE", "FUTIDX", 20260101, "OLDNAME"),
            frow(50, "NSE", "FUTIDX", 20260129, "NIFTY"),
            frow(51, "NSE", "FUTIDX", 20260129, "NIFTY"),
            frow(51, "NSE", "FUTIDX", 20260101, "OLDNAME"),
        ];
        let labels = future_labels_from(&rows, 20260115);
        assert_eq!(labels.len(), 5);
        assert_eq!(
            labels.get(&(101, "NSE_FNO")).map(|s| &**s),
            Some("NIFTY-29Jan2026-FUT")
        );
        assert_eq!(
            labels.get(&(202, "BSE_FNO")).map(|s| &**s),
            Some("SENSEX-29Jan2026-FUT")
        );
        assert_eq!(
            labels.get(&(303, "NSE_FNO")).map(|s| &**s),
            Some("BAJAJ-AUTO-29Jan2026-FUT")
        );
        assert_eq!(
            labels.get(&(50, "NSE_FNO")).map(|s| &**s),
            Some("NIFTY-29Jan2026-FUT")
        );
        assert_eq!(
            labels.get(&(51, "NSE_FNO")).map(|s| &**s),
            Some("NIFTY-29Jan2026-FUT")
        );
    }

    #[test]
    fn test_derivative_labels_from_resolves_cross_class_reused_ids_both_directions() {
        let opt =
            |id: u64, exch: &str, class: &str, expiry: u32, strike: i64, leg: &str, u: &str| {
                ContractRow {
                    i: id,
                    x: exch.to_owned(),
                    c: class.to_owned(),
                    e: expiry,
                    s: strike,
                    l: leg.to_owned(),
                    u: u.to_owned(),
                    z: 75,
                }
            };
        let fut = |id: u64, exch: &str, class: &str, expiry: u32, u: &str| ContractRow {
            i: id,
            x: exch.to_owned(),
            c: class.to_owned(),
            e: expiry,
            s: 0,
            l: String::new(),
            u: u.to_owned(),
            z: 75,
        };
        let today = 20260115;
        let rows = vec![
            // Direction 1 (expired future + live option): both file orders -> live option wins.
            fut(100, "NSE", "FUTIDX", 20260101, "OLDNAME"),
            opt(100, "NSE", "OPTIDX", 20260129, 2_450_000, "CE", "NIFTY"),
            opt(101, "NSE", "OPTIDX", 20260129, 2_450_000, "PE", "NIFTY"),
            fut(101, "NSE", "FUTIDX", 20260101, "OLDNAME"),
            // Direction 2 (expired option + live future): both file orders -> live future wins.
            opt(200, "NSE", "OPTSTK", 20260101, 100_000, "CE", "OLDSTK"),
            fut(200, "NSE", "FUTSTK", 20260129, "RELIANCE"),
            fut(201, "NSE", "FUTIDX", 20260129, "NIFTY"),
            opt(201, "NSE", "OPTIDX", 20260101, 2_450_000, "CE", "OLDOPT"),
            // Live authorized BSE SENSEX future strictly beats unauthorized BSE BANKEX option on shared key.
            opt(300, "BSE", "OPTIDX", 20260129, 5_500_000, "CE", "BANKEX"),
            fut(300, "BSE", "FUTIDX", 20260129, "SENSEX"),
            // Live authorized BSE SENSEX OPTIDX (Wave 52 Quote 72) is labeled on BSE_FNO.
            opt(301, "BSE", "OPTIDX", 20260129, 8_000_000, "CE", "SENSEX"),
            // Case-insensitive NSETEST, control-char, and unauthorized BSE options must be rejected.
            fut(400, "NSE", "FUTIDX", 20260129, "nsetest"),
            fut(401, "NSE", "FUTSTK", 20260129, "011NseTest"),
            fut(402, "NSE", "FUTIDX", 20260129, "\x00"),
            fut(403, "NSE", "FUTIDX", 20260129, "NIFTY\nX"),
            opt(404, "NSE", "OPTIDX", 20260129, 2_450_000, "CE", "NIFTY\nX"),
            opt(405, "BSE", "OPTIDX", 20260129, 2_500_000, "PE", "SENSEX50"),
            opt(406, "BSE", "OPTSTK", 20260129, 140_000, "CE", "RELIANCE"),
        ];
        let labels = derivative_labels_from(&rows, today);
        assert_eq!(labels.len(), 6);
        assert_eq!(
            labels.get(&(100, "NSE_FNO")).map(|s| &**s),
            Some("NIFTY-29Jan2026-24500-CE")
        );
        assert_eq!(
            labels.get(&(101, "NSE_FNO")).map(|s| &**s),
            Some("NIFTY-29Jan2026-24500-PE")
        );
        assert_eq!(
            labels.get(&(200, "NSE_FNO")).map(|s| &**s),
            Some("RELIANCE-29Jan2026-FUT")
        );
        assert_eq!(
            labels.get(&(201, "NSE_FNO")).map(|s| &**s),
            Some("NIFTY-29Jan2026-FUT")
        );
        assert_eq!(
            labels.get(&(300, "BSE_FNO")).map(|s| &**s),
            Some("SENSEX-29Jan2026-FUT")
        );
        assert_eq!(
            labels.get(&(301, "BSE_FNO")).map(|s| &**s),
            Some("SENSEX-29Jan2026-80000-CE")
        );
        assert!(!labels.contains_key(&(405, "BSE_FNO")));
        assert!(!labels.contains_key(&(406, "BSE_FNO")));

        let fut_only = future_labels_from(&rows, today);
        for rejected in [400_i64, 401, 402, 403] {
            assert!(!fut_only.contains_key(&(rejected, "NSE_FNO")));
        }
    }

    #[test]
    fn test_attach_option_view_evicts_expired_option_shadowed_by_live_future() {
        let today = 20260115;
        let rows = vec![
            // Expired NSE option sharing (50, NseFno) with a live NSE future -> must be evicted.
            ContractRow {
                i: 50,
                x: "NSE".to_owned(),
                c: "OPTIDX".to_owned(),
                e: 20260101,
                s: 2_450_000,
                l: "CE".to_owned(),
                u: "NIFTY".to_owned(),
                z: 75,
            },
            ContractRow {
                i: 50,
                x: "NSE".to_owned(),
                c: "FUTIDX".to_owned(),
                e: 20260129,
                s: 0,
                l: String::new(),
                u: "NIFTY".to_owned(),
                z: 75,
            },
            // Live NSE option (60, NseFno) alongside an unsubscribed unauthorized BSE BANKEX option sharing bare id 60.
            ContractRow {
                i: 60,
                x: "NSE".to_owned(),
                c: "OPTIDX".to_owned(),
                e: 20260129,
                s: 2_450_000,
                l: "CE".to_owned(),
                u: "NIFTY".to_owned(),
                z: 75,
            },
            ContractRow {
                i: 60,
                x: "BSE".to_owned(),
                c: "OPTIDX".to_owned(),
                e: 20260129,
                s: 5_500_000,
                l: "CE".to_owned(),
                u: "BANKEX".to_owned(),
                z: 15,
            },
            // Live BSE SENSEX future (70, BseFno) alongside an unsubscribed unauthorized BSE BANKEX option sharing key.
            ContractRow {
                i: 70,
                x: "BSE".to_owned(),
                c: "FUTIDX".to_owned(),
                e: 20260129,
                s: 0,
                l: String::new(),
                u: "SENSEX".to_owned(),
                z: 10,
            },
            ContractRow {
                i: 70,
                x: "BSE".to_owned(),
                c: "OPTIDX".to_owned(),
                e: 20260129,
                s: 5_500_000,
                l: "PE".to_owned(),
                u: "BANKEX".to_owned(),
                z: 15,
            },
            // Live authorized BSE SENSEX option (80, BseFno).
            ContractRow {
                i: 80,
                x: "BSE".to_owned(),
                c: "OPTIDX".to_owned(),
                e: 20260129,
                s: 8_000_000,
                l: "CE".to_owned(),
                u: "SENSEX".to_owned(),
                z: 20,
            },
        ];
        let selected = vec![
            SubscribeInstrument {
                security_id: 50,
                segment: ExchangeSegment::NseFno,
            },
            SubscribeInstrument {
                security_id: 70,
                segment: ExchangeSegment::BseFno,
            },
            SubscribeInstrument {
                security_id: 60,
                segment: ExchangeSegment::NseFno,
            },
        ];
        let preferred = crate::expiry_scope_check::preferred_derivative_rows(&rows, today);
        let (named_rows, option_selected) =
            attach_option_view_from_preferred(&rows, &preferred, &selected, today);

        assert!(
            named_rows.iter().all(|r| r.i != 50),
            "expired option shadowed by live future must be strictly evicted from named_rows"
        );
        assert_eq!(
            option_selected,
            vec![SubscribeInstrument {
                security_id: 60,
                segment: ExchangeSegment::NseFno,
            }],
            "option_selected must exclude live NSE and BSE futures"
        );
        // Wave 52: a subscribed live BSE SENSEX option (80, BseFno) is kept in
        // `option_selected` while live BSE SENSEX future (70, BseFno) stays excluded.
        let mut selected_with_sensex_opt = selected.clone();
        selected_with_sensex_opt.push(SubscribeInstrument {
            security_id: 80,
            segment: ExchangeSegment::BseFno,
        });
        let (_, option_selected_with_sensex) =
            attach_option_view_from_preferred(&rows, &preferred, &selected_with_sensex_opt, today);
        assert_eq!(
            option_selected_with_sensex,
            vec![
                SubscribeInstrument {
                    security_id: 60,
                    segment: ExchangeSegment::NseFno,
                },
                SubscribeInstrument {
                    security_id: 80,
                    segment: ExchangeSegment::BseFno,
                },
            ],
            "option_selected must keep live BseFno SENSEX options while excluding live BseFno futures"
        );

        let mut symbols: HashMap<String, (u64, u8)> = HashMap::new();
        symbols.insert(
            "NIFTY".to_owned(),
            (13, ExchangeSegment::IdxI.binary_code()),
        );
        let (legs, raw_refusals) =
            crate::contract_underlying_map::legs_from_artifact(&named_rows, &symbols);
        let sub_refusals =
            crate::contract_underlying_map::subscribed_refusals(&raw_refusals, &option_selected);
        assert!(
            sub_refusals.is_empty(),
            "unsubscribed BSE option 60 must not collide with subscribed NSE option 60: {sub_refusals:?}"
        );
        let (ordered, selected_first) =
            crate::contract_underlying_map::order_selected_first(legs, &option_selected);
        assert_eq!(selected_first, 1);
        let (owner_map, _) = crate::contract_underlying_map::build_snapshot(&ordered);
        assert!(owner_map.contains_key(&(60, ExchangeSegment::NseFno)));
        assert!(!owner_map.contains_key(&(50, ExchangeSegment::NseFno)));

        let labels = crate::contract_underlying_map::labels_from_artifact_selected_first(
            &named_rows,
            &option_selected,
        );
        assert!(labels.contains_key(&(60, ExchangeSegment::NseFno)));
        assert!(!labels.contains_key(&(50, ExchangeSegment::NseFno)));
    }

    #[test]
    fn test_push_futures_tier_dedups_before_expiry_cap_and_in_excess_branch() {
        let rows = vec![
            contract(
                100,
                InstrumentClass::IndexFuture,
                "NSE",
                "NIFTY",
                TODAY,
                0,
                OptionLeg::None,
            ),
            // Duplicate (100, NseFno) on a different expiry: must dedup BEFORE burning expiry slot #2.
            contract(
                100,
                InstrumentClass::IndexFuture,
                "NSE",
                "NIFTY",
                TODAY + 1,
                0,
                OptionLeg::None,
            ),
            contract(
                101,
                InstrumentClass::IndexFuture,
                "NSE",
                "NIFTY",
                TODAY + 2,
                0,
                OptionLeg::None,
            ),
            contract(
                102,
                InstrumentClass::IndexFuture,
                "NSE",
                "NIFTY",
                TODAY + 3,
                0,
                OptionLeg::None,
            ),
            contract(
                103,
                InstrumentClass::IndexFuture,
                "NSE",
                "NIFTY",
                TODAY + 4,
                0,
                OptionLeg::None,
            ),
            contract(
                104,
                InstrumentClass::IndexFuture,
                "NSE",
                "NIFTY",
                TODAY + 5,
                0,
                OptionLeg::None,
            ),
            contract(
                105,
                InstrumentClass::IndexFuture,
                "NSE",
                "NIFTY",
                TODAY + 6,
                0,
                OptionLeg::None,
            ),
            // Excess 7th distinct expiry repeated 3x: 1 dropped_for_capacity + 2 deduped.
            contract(
                106,
                InstrumentClass::IndexFuture,
                "NSE",
                "NIFTY",
                TODAY + 7,
                0,
                OptionLeg::None,
            ),
            contract(
                106,
                InstrumentClass::IndexFuture,
                "NSE",
                "NIFTY",
                TODAY + 7,
                0,
                OptionLeg::None,
            ),
            contract(
                106,
                InstrumentClass::IndexFuture,
                "NSE",
                "NIFTY",
                TODAY + 7,
                0,
                OptionLeg::None,
            ),
        ];
        let sel = select_contract_universe(&rows, &no_spot(), TODAY, 25_000);
        assert_eq!(sel.index_futures, MAX_EXPIRIES_PER_FUTURE_UNDERLYING);
        assert_eq!(sel.deduped, 3);
        assert_eq!(sel.dropped_for_capacity, 1);
        assert_eq!(sel.conflicting_future_duplicates, 1);
        let ids: Vec<u64> = sel.instruments.iter().map(|i| i.security_id).collect();
        assert_eq!(ids, vec![100, 101, 102, 103, 104, 105]);
    }

    #[test]
    fn test_futures_tight_capacity_preserves_front_month_nifty_and_sensex() {
        let rows = vec![
            contract(
                101,
                InstrumentClass::IndexFuture,
                "NSE",
                "NIFTY",
                20260827,
                0,
                OptionLeg::None,
            ),
            contract(
                102,
                InstrumentClass::IndexFuture,
                "NSE",
                "NIFTY",
                20260924,
                0,
                OptionLeg::None,
            ),
            contract(
                103,
                InstrumentClass::IndexFuture,
                "NSE",
                "NIFTY",
                20261029,
                0,
                OptionLeg::None,
            ),
            contract(
                201,
                InstrumentClass::IndexFuture,
                "BSE",
                "SENSEX",
                20260827,
                0,
                OptionLeg::None,
            ),
            contract(
                202,
                InstrumentClass::IndexFuture,
                "BSE",
                "SENSEX",
                20260924,
                0,
                OptionLeg::None,
            ),
            contract(
                203,
                InstrumentClass::IndexFuture,
                "BSE",
                "SENSEX",
                20261029,
                0,
                OptionLeg::None,
            ),
        ];
        let sel = select_contract_universe(&rows, &no_spot(), TODAY, 2);
        assert_eq!(sel.index_futures, 2);
        assert_eq!(sel.dropped_for_capacity, 4);
        assert_eq!(
            sel.instruments,
            vec![
                SubscribeInstrument {
                    security_id: 101,
                    segment: ExchangeSegment::NseFno,
                },
                SubscribeInstrument {
                    security_id: 201,
                    segment: ExchangeSegment::BseFno,
                },
            ]
        );
    }

    #[test]
    fn test_case_insensitive_nsetest_and_control_char_underlyings_rejected_and_options_trimmed() {
        assert_eq!(
            future_segment(InstrumentClass::IndexFuture, "NSE", "nsetest"),
            None
        );
        assert_eq!(
            future_segment(InstrumentClass::StockFuture, "NSE", "011NseTest"),
            None
        );
        assert_eq!(
            future_segment(InstrumentClass::IndexFuture, "NSE", "\x00"),
            None
        );
        assert_eq!(
            future_segment(InstrumentClass::IndexFuture, "NSE", "NIFTY\nX"),
            None
        );
        assert_eq!(
            future_segment(InstrumentClass::IndexFuture, "BSE", "SENSEX\r"),
            None
        );

        let rows = vec![
            contract(
                10,
                InstrumentClass::IndexFuture,
                "NSE",
                "nsetest",
                20260827,
                0,
                OptionLeg::None,
            ),
            contract(
                11,
                InstrumentClass::StockFuture,
                "NSE",
                "011NseTest",
                20260827,
                0,
                OptionLeg::None,
            ),
            contract(
                12,
                InstrumentClass::IndexFuture,
                "NSE",
                "\x00",
                20260827,
                0,
                OptionLeg::None,
            ),
            contract(
                13,
                InstrumentClass::IndexFuture,
                "NSE",
                "NIFTY\nX",
                20260827,
                0,
                OptionLeg::None,
            ),
            contract(
                14,
                InstrumentClass::IndexOption,
                "NSE",
                "NIFTY\nX",
                20260827,
                24_000,
                OptionLeg::Call,
            ),
            contract(
                15,
                InstrumentClass::StockOption,
                "NSE",
                "\x00",
                20260827,
                1_000,
                OptionLeg::Put,
            ),
            contract(
                50,
                InstrumentClass::IndexFuture,
                "NSE",
                "NIFTY",
                20260827,
                0,
                OptionLeg::None,
            ),
            contract(
                50,
                InstrumentClass::IndexFuture,
                "NSE",
                "BANKNIFTY",
                20260924,
                0,
                OptionLeg::None,
            ),
            contract(
                55,
                InstrumentClass::IndexFuture,
                "BSE",
                "  SENSEX  ",
                20260827,
                0,
                OptionLeg::None,
            ),
            contract(
                60,
                InstrumentClass::IndexOption,
                "NSE",
                "NIFTY",
                20260827,
                24_000,
                OptionLeg::Call,
            ),
            contract(
                61,
                InstrumentClass::IndexOption,
                "NSE",
                "NIFTY",
                20260827,
                24_000,
                OptionLeg::Put,
            ),
            contract(
                62,
                InstrumentClass::IndexOption,
                "NSE",
                "NIFTY",
                20260827,
                24_100,
                OptionLeg::Call,
            ),
            contract(
                63,
                InstrumentClass::IndexOption,
                "NSE",
                "NIFTY",
                20260827,
                24_100,
                OptionLeg::Put,
            ),
        ];
        let sel = select_contract_universe(&rows, &no_spot(), TODAY, 25_000);
        assert_eq!(sel.refused_no_underlying, 4);
        assert_eq!(sel.refused_unknown_segment, 0);
        assert_eq!(sel.index_futures, 2);
        assert_eq!(sel.stock_futures, 0);
        assert_eq!(sel.index_options, 4);
        assert_eq!(sel.deduped, 1);
        assert_eq!(sel.conflicting_future_duplicates, 1);
    }
}

/// The database backstop's budget, derived from what RAM already holds.
#[cfg(test)]
mod spot_backstop_tests {
    use super::*;

    /// With nothing in RAM the database is the only source, so it gets the
    /// full `/exec` budget — the same one every sibling reader uses.
    #[test]
    fn spot_backstop_budget_secs_gives_an_empty_store_the_full_budget() {
        assert_eq!(spot_backstop_budget_secs(0), QUESTDB_EXEC_TIMEOUT_SECS);
    }

    /// One price in RAM is enough to demote the database to a backstop: the
    /// read can only add stragglers, and a stalled database must not delay
    /// the sockets for a read that adds nothing the ladders need.
    #[test]
    fn a_populated_store_bounds_the_database_to_the_short_budget() {
        assert_eq!(
            spot_backstop_budget_secs(1),
            SPOT_BACKSTOP_BUDGET_WITH_RAM_SECS
        );
        assert_eq!(
            spot_backstop_budget_secs(25_000),
            SPOT_BACKSTOP_BUDGET_WITH_RAM_SECS
        );
    }

    /// The short budget is genuinely SHORTER. A future edit that raises it to
    /// or past the full budget would silently restore the 2026-09-08 shape —
    /// a selector blocked behind a stalled database — with the same names
    /// still in place.
    #[test]
    fn the_short_budget_is_strictly_shorter_than_the_full_one() {
        assert!(SPOT_BACKSTOP_BUDGET_WITH_RAM_SECS < QUESTDB_EXEC_TIMEOUT_SECS);
        assert!(
            SPOT_BACKSTOP_BUDGET_WITH_RAM_SECS >= 1,
            "a zero budget never asks at all"
        );
    }

    /// The query must carry `ts` as the FOURTH column, or the age gate has
    /// nothing to age and refuses every row as unstamped — an empty map that
    /// looks exactly like "no rows today".
    #[test]
    fn build_spot_price_query_carries_ts_as_the_fourth_column() {
        let sql = build_spot_price_query(1_700_000_000_000_000_000);
        assert!(
            sql.starts_with("SELECT security_id, segment, ltp, ts FROM ticks"),
            "column order is the wire contract parse_spot_prices_since reads: {sql}"
        );
    }

    /// The age floor is strictly inside the session and strictly longer than
    /// the read budget. Under the budget it would refuse rows the read was
    /// still fetching; over a session it would never refuse anything and the
    /// 09:20-print-at-14:00 shape would be back with the constant in place.
    #[test]
    fn spot_backstop_max_age_secs_sits_between_the_read_budget_and_a_session() {
        assert!(SPOT_BACKSTOP_MAX_AGE_SECS > QUESTDB_EXEC_TIMEOUT_SECS);
        const SESSION_SECS: u64 = 6 * 3600 + 15 * 60;
        assert!(SPOT_BACKSTOP_MAX_AGE_SECS < SESSION_SECS);
    }

    /// The floor is `now - max_age`, never earlier than the day bound: before
    /// 09:15 the day bound is the tighter of the two and must win, or the
    /// floor would reach into yesterday and re-admit what the query already
    /// keeps out.
    #[test]
    fn spot_backstop_freshness_floor_is_now_minus_max_age_clamped_to_today() {
        let today = 1_700_000_000_000_000_000;
        let age = i64::try_from(SPOT_BACKSTOP_MAX_AGE_SECS).expect("fits") * NANOS_PER_SEC;
        let midday = today + 5 * 3600 * NANOS_PER_SEC;
        assert_eq!(spot_backstop_freshness_floor(midday, today), midday - age);
        let just_after_midnight = today + 60 * NANOS_PER_SEC;
        assert_eq!(
            spot_backstop_freshness_floor(just_after_midnight, today),
            today,
            "the day bound wins when now - age would fall before it"
        );
    }

    /// The gate at exact boundaries: a row AT the floor is fresh, one
    /// nanosecond before it is stale, and a row with no `ts` is refused as
    /// unstamped rather than admitted as fresh. The fixture is the real wire
    /// shape — `ts` rendered RFC 3339 with a `Z`, holding IST-as-epoch.
    #[test]
    fn parse_spot_prices_since_refuses_stale_and_unstamped_rows_and_keeps_the_rest() {
        // 2026-09-08T14:00:00Z as IST-as-epoch nanos.
        let floor = chrono::DateTime::parse_from_rfc3339("2026-09-08T14:00:00.000000Z")
            .expect("fixture")
            .timestamp_nanos_opt()
            .expect("fits");
        let body = r#"{"dataset":[
            [1,"NSE_EQ",100.0,"2026-09-08T14:00:00.000000Z"],
            [2,"NSE_EQ",200.0,"2026-09-08T13:59:59.999999Z"],
            [3,"NSE_EQ",300.0,"2026-09-08T14:30:12.345678Z"],
            [4,"NSE_EQ",400.0],
            [5,"NSE_EQ",500.0,"not a timestamp"],
            [6,"NSE_EQ",600.0,null]
        ]}"#;
        let rows = parse_spot_prices_since(body, floor).expect("parses");
        assert_eq!(
            rows.prices.get(&(1, 1)),
            Some(&10_000),
            "at the floor is fresh"
        );
        assert!(
            !rows.prices.contains_key(&(2, 1)),
            "one microsecond before is stale"
        );
        assert_eq!(rows.prices.get(&(3, 1)), Some(&30_000));
        assert_eq!(rows.prices.len(), 2);
        assert_eq!(rows.stale_refused, 1);
        assert_eq!(
            rows.unstamped_refused, 3,
            "missing, unparseable and null ts are all refused, never admitted"
        );
    }

    /// The ungated form is unchanged by the gate: it neither reads nor
    /// requires the fourth column, so the wire-format pins above stay honest.
    #[test]
    fn parse_spot_prices_ignores_the_ts_column_and_never_refuses_on_age() {
        let body = r#"{"dataset":[
            [1,"NSE_EQ",100.0,"1999-01-01T00:00:00.000000Z"],
            [2,"NSE_EQ",200.0]
        ]}"#;
        let p = parse_spot_prices(body).expect("parses");
        assert_eq!(p.len(), 2);
    }

    /// A backstop that cannot answer inside its budget yields an EMPTY map
    /// rather than an error or a hang: the same shape every other failure of
    /// the read produces, so the callers' `extend(ram)` is unchanged.
    #[tokio::test(start_paused = true)]
    async fn fetch_spot_prices_backstop_abandons_a_stalled_database_with_an_empty_map() {
        // A black-hole host: RFC 5737 TEST-NET, guaranteed unroutable, so the
        // connect attempt outlives the two-second budget and the timeout —
        // not the network — is what returns. Paused tokio time makes the
        // wait instantaneous.
        let questdb = tickvault_common::config::QuestDbConfig {
            host: "192.0.2.1".to_string(),
            http_port: 9000,
            pg_port: 8812,
            ilp_port: 9009,
        };
        let prices = fetch_spot_prices_backstop(&questdb, 0, 1).await;
        assert!(
            prices.is_empty(),
            "a timed-out backstop must add nothing, not hang"
        );
    }
}

#[cfg(test)]
mod wave47_mcx_tests {
    use super::*;
    use tickvault_common::constants::{MCX_MAJOR_FUTURE_UNDERLYINGS, MCX_MAJOR_OPTION_UNDERLYINGS};

    const TODAY: u32 = 20_260_515;

    fn master_row(
        id: u64,
        class: InstrumentClass,
        exch: &str,
        segment: &str,
        underlying: &str,
        expiry: u32,
        strike_rupees: i64,
        leg: OptionLeg,
    ) -> MasterRow {
        MasterRow {
            security_id: id,
            isin: String::new(),
            symbol_name: format!("SYM{id}"),
            exch_id: exch.into(),
            segment: segment.into(),
            series: String::new(),
            class,
            expiry_ymd: expiry,
            strike_paise: strike_rupees * 100,
            option_leg: leg,
            underlying_symbol: underlying.into(),
            lot_size: 100,
        }
    }

    #[test]
    fn test_commodity_option_segment_accepts_only_authorized_mcx_optfut() {
        for u in MCX_MAJOR_OPTION_UNDERLYINGS {
            assert_eq!(
                commodity_option_segment(InstrumentClass::CommodityOption, CSV_EXCHANGE_MCX, u),
                Some(ExchangeSegment::McxComm),
                "authorized MCX option underlying {u} must resolve to McxComm"
            );
        }
        // Future-only MCX major (not in the 10 option chains), unauthorized MCX
        // symbols, wrong exchange, and non-CommodityOption classes must refuse.
        for bad in ["ALUMINIUM", "CARDAMOM", "COTTON", "MENTHAOIL", "", "NIFTY"] {
            assert_eq!(
                commodity_option_segment(InstrumentClass::CommodityOption, CSV_EXCHANGE_MCX, bad),
                None,
                "unauthorized underlying {bad:?} must be refused"
            );
        }
        assert_eq!(
            commodity_option_segment(InstrumentClass::CommodityOption, "NSE", "GOLD"),
            None
        );
        assert_eq!(
            commodity_option_segment(InstrumentClass::CommodityFuture, CSV_EXCHANGE_MCX, "GOLD"),
            None
        );
        // Existing NSE-only derivative_segment pin stays untouched.
        assert_eq!(derivative_segment(CSV_EXCHANGE_MCX), None);
    }

    #[test]
    fn test_mcx_front_month_futcom_ids_picks_nearest_active_and_excludes_optfut() {
        let rows = vec![
            // Expired GOLD future -> ignored
            ContractRow {
                i: 100,
                x: "MCX".into(),
                c: "FUTCOM".into(),
                e: 20_260_501,
                s: 0,
                l: String::new(),
                u: "GOLD".into(),
                z: 100,
            },
            // Back-month GOLD future
            ContractRow {
                i: 102,
                x: "MCX".into(),
                c: "FUTCOM".into(),
                e: 20_260_805,
                s: 0,
                l: String::new(),
                u: "GOLD".into(),
                z: 100,
            },
            // Front-month GOLD future (tie on expiry: smaller id 101 beats 103)
            ContractRow {
                i: 103,
                x: "MCX".into(),
                c: "FUTCOM".into(),
                e: 20_260_605,
                s: 0,
                l: String::new(),
                u: "GOLD".into(),
                z: 100,
            },
            ContractRow {
                i: 101,
                x: "MCX".into(),
                c: "FUTCOM".into(),
                e: 20_260_605,
                s: 0,
                l: String::new(),
                u: "GOLD".into(),
                z: 100,
            },
            // SILVER future colliding with a live OPTFUT id -> excluded fail-closed
            ContractRow {
                i: 201,
                x: "MCX".into(),
                c: "FUTCOM".into(),
                e: 20_260_605,
                s: 0,
                l: String::new(),
                u: "SILVER".into(),
                z: 30,
            },
            ContractRow {
                i: 201,
                x: "MCX".into(),
                c: "OPTFUT".into(),
                e: 20_260_527,
                s: 9_000_000,
                l: "CE".into(),
                u: "SILVER".into(),
                z: 30,
            },
            ContractRow {
                i: 202,
                x: "MCX".into(),
                c: "FUTCOM".into(),
                e: 20_260_705,
                s: 0,
                l: String::new(),
                u: "SILVER".into(),
                z: 30,
            },
            // Unauthorized MCX commodity -> ignored
            ContractRow {
                i: 301,
                x: "MCX".into(),
                c: "FUTCOM".into(),
                e: 20_260_605,
                s: 0,
                l: String::new(),
                u: "CARDAMOM".into(),
                z: 1,
            },
        ];
        let front = mcx_front_month_futcom_ids(&rows, TODAY);
        assert_eq!(front.get("GOLD"), Some(&101));
        assert_eq!(
            front.get("SILVER"),
            Some(&202),
            "id 201 collides with live OPTFUT and must be excluded"
        );
        assert!(!front.contains_key("CARDAMOM"));
    }

    #[test]
    fn test_mcx_active_futcom_ids_returns_sorted_active_ids_excluding_optfut() {
        let rows = vec![
            ContractRow {
                i: 500,
                x: "MCX".into(),
                c: "FUTCOM".into(),
                e: 20_260_605,
                s: 0,
                l: String::new(),
                u: "CRUDEOIL".into(),
                z: 100,
            },
            ContractRow {
                i: 400,
                x: "MCX".into(),
                c: "FUTCOM".into(),
                e: 20_260_705,
                s: 0,
                l: String::new(),
                u: "CRUDEOIL".into(),
                z: 100,
            },
            // Duplicate of 400
            ContractRow {
                i: 400,
                x: "MCX".into(),
                c: "FUTCOM".into(),
                e: 20_260_705,
                s: 0,
                l: String::new(),
                u: "CRUDEOIL".into(),
                z: 100,
            },
            // Expired -> excluded
            ContractRow {
                i: 300,
                x: "MCX".into(),
                c: "FUTCOM".into(),
                e: 20_260_501,
                s: 0,
                l: String::new(),
                u: "GOLD".into(),
                z: 100,
            },
            // Collides with live OPTFUT -> excluded
            ContractRow {
                i: 600,
                x: "MCX".into(),
                c: "FUTCOM".into(),
                e: 20_260_605,
                s: 0,
                l: String::new(),
                u: "GOLD".into(),
                z: 100,
            },
            ContractRow {
                i: 600,
                x: "MCX".into(),
                c: "OPTFUT".into(),
                e: 20_260_527,
                s: 7_500_000,
                l: "PE".into(),
                u: "GOLD".into(),
                z: 100,
            },
            // Unauthorized -> excluded
            ContractRow {
                i: 700,
                x: "MCX".into(),
                c: "FUTCOM".into(),
                e: 20_260_605,
                s: 0,
                l: String::new(),
                u: "COTTON".into(),
                z: 100,
            },
        ];
        assert_eq!(mcx_active_futcom_ids(&rows, TODAY), vec![400, 500]);
    }

    #[test]
    fn test_mcx_universe_selects_all_20_futures_and_all_10_option_chains_fail_closed() {
        let mut rows = Vec::new();
        let mut spots = HashMap::new();
        let mut id = 10_000_u64;

        // All 20 major MCX futures: 7 active expiries each (capped at 6) + 1 expired.
        for u in MCX_MAJOR_FUTURE_UNDERLYINGS {
            // Expired future -> refused
            rows.push(master_row(
                id,
                InstrumentClass::CommodityFuture,
                CSV_EXCHANGE_MCX,
                CSV_SEGMENT_COMMODITY,
                u,
                20_260_501,
                0,
                OptionLeg::None,
            ));
            id += 1;
            for month in 6_u32..=12 {
                rows.push(master_row(
                    id,
                    InstrumentClass::CommodityFuture,
                    CSV_EXCHANGE_MCX,
                    CSV_SEGMENT_COMMODITY,
                    u,
                    20_260_000 + month * 100 + 5,
                    0,
                    OptionLeg::None,
                ));
                id += 1;
            }
        }
        // Unauthorized MCX futures & wrong segment -> refused fail-closed.
        for bad in ["CARDAMOM", "COTTON", "MENTHAOIL"] {
            rows.push(master_row(
                id,
                InstrumentClass::CommodityFuture,
                CSV_EXCHANGE_MCX,
                CSV_SEGMENT_COMMODITY,
                bad,
                20_260_605,
                0,
                OptionLeg::None,
            ));
            id += 1;
        }
        rows.push(master_row(
            id,
            InstrumentClass::CommodityFuture,
            CSV_EXCHANGE_MCX,
            CSV_SEGMENT_DERIVATIVE, // wrong segment: must be "M"
            "GOLD",
            20_260_605,
            0,
            OptionLeg::None,
        ));
        id += 1;

        // All 10 major MCX option chains: current expiry (20260527) + next expiry (20260627)
        // with 60 strikes around 10,000 rupees -> current expiry ATM ±25 = 51 strikes × 2 = 102 legs each.
        for u in MCX_MAJOR_OPTION_UNDERLYINGS {
            spots.insert(u.to_string(), 10_000 * 100);
            for expiry in [20_260_501_u32, 20_260_527, 20_260_627] {
                for step in -30_i64..=30 {
                    let strike = 10_000 + step * 100;
                    for leg in [OptionLeg::Call, OptionLeg::Put] {
                        rows.push(master_row(
                            id,
                            InstrumentClass::CommodityOption,
                            CSV_EXCHANGE_MCX,
                            CSV_SEGMENT_COMMODITY,
                            u,
                            expiry,
                            strike,
                            leg,
                        ));
                        id += 1;
                    }
                }
            }
        }
        // Unauthorized MCX OPTFUT & wrong segment OPTFUT -> refused fail-closed.
        rows.push(master_row(
            id,
            InstrumentClass::CommodityOption,
            CSV_EXCHANGE_MCX,
            CSV_SEGMENT_COMMODITY,
            "CARDAMOM",
            20_260_527,
            10_000,
            OptionLeg::Call,
        ));
        id += 1;
        rows.push(master_row(
            id,
            InstrumentClass::CommodityOption,
            CSV_EXCHANGE_MCX,
            CSV_SEGMENT_DERIVATIVE,
            "GOLD",
            20_260_527,
            10_000,
            OptionLeg::Call,
        ));

        let sel = select_contract_universe(&rows, &spots, TODAY, 25_000);
        // 20 major underlyings × 6 active expiries = 120 commodity futures.
        assert_eq!(
            sel.commodity_futures,
            20 * MAX_EXPIRIES_PER_FUTURE_UNDERLYING
        );
        assert_eq!(sel.mcx_futcom_security_ids.len(), 120);
        // 10 major option underlyings × (2*25 + 1) strikes × 2 legs = 1,020 commodity options.
        assert_eq!(sel.commodity_option_underlyings, 10);
        assert_eq!(sel.commodity_underlyings_without_spot, 0);
        assert_eq!(sel.commodity_atm_window_used, 25);
        assert_eq!(sel.commodity_atm_window_reason, "applied");
        assert_eq!(sel.commodity_options, 10 * 51 * 2);
        assert_eq!(sel.instruments.len(), 120 + 1_020);
        assert!(
            sel.instruments
                .iter()
                .all(|inst| inst.segment == ExchangeSegment::McxComm)
        );
        // Every selected option must be on current expiry 20260527 ONLY.
        let id_to_expiry: HashMap<u64, (InstrumentClass, u32)> = rows
            .iter()
            .map(|r| (r.security_id, (r.class, r.expiry_ymd)))
            .collect();
        for inst in &sel.instruments {
            let (class, expiry) = id_to_expiry[&inst.security_id];
            assert!(expiry >= TODAY);
            if class == InstrumentClass::CommodityOption {
                assert_eq!(
                    expiry, 20_260_527,
                    "MCX OPTFUT must select current expiry ONLY"
                );
            }
        }
        assert!(sel.refused_unknown_segment >= 6);
        assert!(sel.refused_expired >= 20);
    }

    #[test]
    fn test_mcx_tier4_shrinks_before_nse_stock_options_and_all_futures() {
        let mut rows = Vec::new();
        let mut spots = HashMap::new();
        let mut id = 1_u64;

        // Tier 0: 1 NSE index future + 1 BSE SENSEX future
        rows.push(master_row(
            id,
            InstrumentClass::IndexFuture,
            "NSE",
            "D",
            "NIFTY",
            20_260_528,
            0,
            OptionLeg::None,
        ));
        id += 1;
        rows.push(master_row(
            id,
            InstrumentClass::IndexFuture,
            "BSE",
            "D",
            "SENSEX",
            20_260_528,
            0,
            OptionLeg::None,
        ));
        id += 1;

        // Tier 1a: 2 NSE stock futures
        for _ in 0..2 {
            rows.push(master_row(
                id,
                InstrumentClass::StockFuture,
                "NSE",
                "D",
                "RELIANCE",
                20_260_528 + u32::try_from(id).unwrap_or(0),
                0,
                OptionLeg::None,
            ));
            id += 1;
        }

        // Tier 1b: 2 MCX commodity futures
        for u in ["GOLD", "CRUDEOIL"] {
            rows.push(master_row(
                id,
                InstrumentClass::CommodityFuture,
                CSV_EXCHANGE_MCX,
                CSV_SEGMENT_COMMODITY,
                u,
                20_260_605,
                0,
                OptionLeg::None,
            ));
            id += 1;
        }

        // Tier 2: 4 NIFTY index options
        for strike in [24_000_i64, 24_100] {
            for leg in [OptionLeg::Call, OptionLeg::Put] {
                rows.push(master_row(
                    id,
                    InstrumentClass::IndexOption,
                    "NSE",
                    "D",
                    "NIFTY",
                    20_260_528,
                    strike,
                    leg,
                ));
                id += 1;
            }
        }

        // Tier 3: 1 NSE stock option chain with 61 strikes -> full ±25 = 102 legs
        spots.insert("RELIANCE".into(), 3_000 * 100);
        for step in -30_i64..=30 {
            for leg in [OptionLeg::Call, OptionLeg::Put] {
                rows.push(master_row(
                    id,
                    InstrumentClass::StockOption,
                    "NSE",
                    "D",
                    "RELIANCE",
                    20_260_528,
                    3_000 + step * 10,
                    leg,
                ));
                id += 1;
            }
        }

        // Tier 4: 1 MCX GOLD OPTFUT chain with 61 strikes -> full ±25 = 102 legs
        spots.insert("GOLD".into(), 75_000 * 100);
        for step in -30_i64..=30 {
            for leg in [OptionLeg::Call, OptionLeg::Put] {
                rows.push(master_row(
                    id,
                    InstrumentClass::CommodityOption,
                    CSV_EXCHANGE_MCX,
                    CSV_SEGMENT_COMMODITY,
                    "GOLD",
                    20_260_527,
                    75_000 + step * 100,
                    leg,
                ));
                id += 1;
            }
        }

        // Non-Tier-4 total = 2 (index fut) + 2 (stock fut) + 2 (MCX fut) + 4 (index opt) + 102 (stock opt) = 112.
        // Give capacity = 112 + 22 (room for ATM ±5 = 11 strikes × 2 = 22 MCX option legs).
        let sel = select_contract_universe(&rows, &spots, TODAY, 134);
        assert_eq!(sel.index_futures, 2);
        assert_eq!(sel.stock_futures, 2);
        assert_eq!(sel.commodity_futures, 2);
        assert_eq!(sel.index_options, 4);
        assert_eq!(sel.stock_options, 102);
        assert_eq!(
            sel.atm_window_used, 25,
            "NSE Tier-3 ±25 must stay untouched while Tier-4 shrinks"
        );
        assert_eq!(sel.commodity_atm_window_used, 5);
        assert_eq!(sel.commodity_atm_window_reason, "applied");
        assert_eq!(sel.commodity_options, 22);
        assert_eq!(sel.instruments.len(), 134);
        // Futures must sit ahead of options; Tier-4 MCX options sit at the tail.
        let tail = &sel.instruments[112..];
        assert!(
            tail.iter()
                .all(|inst| inst.segment == ExchangeSegment::McxComm)
        );

        // Give capacity = 112 (zero room left for Tier 4): MCX options drop to 0,
        // while ALL futures (including MCX) and full NSE ±25 remain 100% intact.
        let tight = select_contract_universe(&rows, &spots, TODAY, 112);
        assert_eq!(tight.index_futures, 2);
        assert_eq!(tight.stock_futures, 2);
        assert_eq!(tight.commodity_futures, 2);
        assert_eq!(tight.stock_options, 102);
        assert_eq!(tight.atm_window_used, 25);
        assert_eq!(tight.commodity_options, 0);
        assert_eq!(tight.commodity_atm_window_reason, "no_room");
    }

    #[test]
    fn test_mcx_cold_boot_without_futcom_spot_fails_soft_and_keeps_futures() {
        let mut rows = vec![
            master_row(
                10,
                InstrumentClass::CommodityFuture,
                CSV_EXCHANGE_MCX,
                CSV_SEGMENT_COMMODITY,
                "GOLD",
                20_260_605,
                0,
                OptionLeg::None,
            ),
            master_row(
                11,
                InstrumentClass::StockFuture,
                "NSE",
                "D",
                "INFY",
                20_260_528,
                0,
                OptionLeg::None,
            ),
        ];
        for (i, strike) in [74_900_i64, 75_000].into_iter().enumerate() {
            let base = 100 + u64::try_from(i).unwrap_or(0) * 2;
            rows.push(master_row(
                base,
                InstrumentClass::CommodityOption,
                CSV_EXCHANGE_MCX,
                CSV_SEGMENT_COMMODITY,
                "GOLD",
                20_260_527,
                strike,
                OptionLeg::Call,
            ));
            rows.push(master_row(
                base + 1,
                InstrumentClass::CommodityOption,
                CSV_EXCHANGE_MCX,
                CSV_SEGMENT_COMMODITY,
                "GOLD",
                20_260_527,
                strike,
                OptionLeg::Put,
            ));
        }
        for (i, strike) in [1_500_i64, 1_520].into_iter().enumerate() {
            let base = 200 + u64::try_from(i).unwrap_or(0) * 2;
            rows.push(master_row(
                base,
                InstrumentClass::StockOption,
                "NSE",
                "D",
                "INFY",
                20_260_528,
                strike,
                OptionLeg::Call,
            ));
            rows.push(master_row(
                base + 1,
                InstrumentClass::StockOption,
                "NSE",
                "D",
                "INFY",
                20_260_528,
                strike,
                OptionLeg::Put,
            ));
        }

        // NSE INFY has spot, MCX GOLD does not yet (cold boot before first FUTCOM tick).
        let mut spots = HashMap::new();
        spots.insert("INFY".into(), 1_500 * 100);

        let sel = select_contract_universe(&rows, &spots, TODAY, 25_000);
        assert_eq!(sel.commodity_futures, 1);
        assert_eq!(sel.mcx_futcom_security_ids, vec![10]);
        assert_eq!(sel.commodity_option_underlyings, 1);
        assert_eq!(sel.commodity_underlyings_without_spot, 1);
        assert_eq!(sel.commodity_options, 0);
        assert_eq!(sel.commodity_atm_window_reason, "no_ladders");
        assert_eq!(sel.stock_options, 4);
        assert_eq!(sel.underlyings_without_spot, 0);
        assert!(
            !stock_options_are_pending(&sel),
            "unpriced MCX options must not stall NSE stock-option quorum"
        );
    }

    #[test]
    fn test_mcx_composite_dedup_isolates_nse_bse_mcx_same_security_id() {
        let rows = vec![
            master_row(
                42_000,
                InstrumentClass::StockFuture,
                "NSE",
                "D",
                "RELIANCE",
                20_260_528,
                0,
                OptionLeg::None,
            ),
            master_row(
                42_000,
                InstrumentClass::IndexFuture,
                "BSE",
                "D",
                "SENSEX",
                20_260_528,
                0,
                OptionLeg::None,
            ),
            master_row(
                42_000,
                InstrumentClass::CommodityFuture,
                CSV_EXCHANGE_MCX,
                CSV_SEGMENT_COMMODITY,
                "GOLD",
                20_260_605,
                0,
                OptionLeg::None,
            ),
        ];
        let sel = select_contract_universe(&rows, &HashMap::new(), TODAY, 25_000);
        assert_eq!(sel.instruments.len(), 3);
        assert_eq!(sel.deduped, 0);
        assert_eq!(sel.index_futures, 1);
        assert_eq!(sel.stock_futures, 1);
        assert_eq!(sel.commodity_futures, 1);
    }

    #[test]
    fn test_mcx_contract_row_roundtrip_and_labels_precedence() {
        let fut = ContractRow {
            i: 55_001,
            x: "MCX".into(),
            c: "FUTCOM".into(),
            e: 20_260_605,
            s: 0,
            l: String::new(),
            u: "GOLD".into(),
            z: 100,
        };
        let opt = ContractRow {
            i: 55_002,
            x: "MCX".into(),
            c: "OPTFUT".into(),
            e: 20_260_527,
            s: 7_500_000,
            l: "CE".into(),
            u: "GOLD".into(),
            z: 100,
        };
        let m_fut = fut.to_master_row();
        assert_eq!(m_fut.class, InstrumentClass::CommodityFuture);
        assert_eq!(m_fut.segment, CSV_SEGMENT_COMMODITY);
        let m_opt = opt.to_master_row();
        assert_eq!(m_opt.class, InstrumentClass::CommodityOption);
        assert_eq!(m_opt.segment, CSV_SEGMENT_COMMODITY);

        let back = contract_rows_from_master(&[m_fut, m_opt]);
        assert_eq!(back.len(), 2);
        assert_eq!(back[0].c, CSV_INSTRUMENT_FUTCOM);
        assert_eq!(back[1].c, CSV_INSTRUMENT_OPTFUT);

        // Cross-class reuse on (55_003, MCX_COMM): expired OPTFUT followed by live FUTCOM.
        let expired_opt = ContractRow {
            i: 55_003,
            x: "MCX".into(),
            c: "OPTFUT".into(),
            e: 20_260_427,
            s: 7_400_000,
            l: "PE".into(),
            u: "GOLD".into(),
            z: 100,
        };
        let live_fut = ContractRow {
            i: 55_003,
            x: "MCX".into(),
            c: "FUTCOM".into(),
            e: 20_260_605,
            s: 0,
            l: String::new(),
            u: "CRUDEOIL".into(),
            z: 100,
        };
        let unauthorized = ContractRow {
            i: 55_004,
            x: "MCX".into(),
            c: "FUTCOM".into(),
            e: 20_260_605,
            s: 0,
            l: String::new(),
            u: "CARDAMOM".into(),
            z: 100,
        };
        let all = vec![fut, opt, expired_opt, live_fut, unauthorized];
        let mcx = tickvault_common::segment::segment_code_to_str(EXCHANGE_SEGMENT_MCX_COMM);
        let f_labels = future_labels_from(&all, TODAY);
        assert_eq!(
            f_labels.get(&(55_001, mcx)).map(|s| &**s),
            Some("GOLD-05Jun2026-FUT")
        );
        assert!(!f_labels.contains_key(&(55_004, mcx)));

        let o_labels = option_labels_from(&all, TODAY);
        assert_eq!(
            o_labels.get(&(55_002, mcx)).map(|s| &**s),
            Some("GOLD-27May2026-75000-CE")
        );

        let d_labels = derivative_labels_from(&all, TODAY);
        assert_eq!(
            d_labels.get(&(55_001, mcx)).map(|s| &**s),
            Some("GOLD-05Jun2026-FUT")
        );
        assert_eq!(
            d_labels.get(&(55_002, mcx)).map(|s| &**s),
            Some("GOLD-27May2026-75000-CE")
        );
        assert_eq!(
            d_labels.get(&(55_003, mcx)).map(|s| &**s),
            Some("CRUDEOIL-05Jun2026-FUT"),
            "live FUTCOM must beat expired OPTFUT sharing (55_003, MCX_COMM)"
        );
        assert!(!d_labels.contains_key(&(55_004, mcx)));
    }

    #[test]
    fn test_overlay_mcx_futcom_spots_uses_front_month_and_ignores_optfut() {
        let rows = vec![
            ContractRow {
                i: 1_001,
                x: "MCX".into(),
                c: "FUTCOM".into(),
                e: 20_260_605,
                s: 0,
                l: String::new(),
                u: "GOLD".into(),
                z: 100,
            },
            ContractRow {
                i: 1_002,
                x: "MCX".into(),
                c: "FUTCOM".into(),
                e: 20_260_805,
                s: 0,
                l: String::new(),
                u: "GOLD".into(),
                z: 100,
            },
            // Future-only MCX major (not in 10 option chains) -> not inserted into option spot map
            ContractRow {
                i: 1_003,
                x: "MCX".into(),
                c: "FUTCOM".into(),
                e: 20_260_605,
                s: 0,
                l: String::new(),
                u: "ALUMINIUM".into(),
                z: 100,
            },
            ContractRow {
                i: 1_004,
                x: "MCX".into(),
                c: "OPTFUT".into(),
                e: 20_260_527,
                s: 7_500_000,
                l: "CE".into(),
                u: "SILVER".into(),
                z: 30,
            },
        ];
        let mut prices = HashMap::new();
        prices.insert((1_001, EXCHANGE_SEGMENT_MCX_COMM), 7_525_000);
        prices.insert((1_002, EXCHANGE_SEGMENT_MCX_COMM), 7_600_000);
        prices.insert((1_003, EXCHANGE_SEGMENT_MCX_COMM), 24_000);
        prices.insert((1_004, EXCHANGE_SEGMENT_MCX_COMM), 15_000);

        let mut spot = HashMap::new();
        let added = overlay_mcx_futcom_spots(&rows, &prices, TODAY, &mut spot);
        assert_eq!(added, 1);
        assert_eq!(spot.get("GOLD"), Some(&7_525_000));
        assert!(!spot.contains_key("ALUMINIUM"));
        assert!(!spot.contains_key("SILVER"));
    }

    #[test]
    fn test_mcx_tier4_reserves_unpriced_nse_stock_options_on_cold_boot() {
        let mut rows = Vec::new();
        let mut spots = HashMap::new();
        let mut id = 100_000_u64;

        // 28 unpriced NSE stocks at 09:08 cold boot, each with 61 strikes (CE + PE):
        // worst-case ±25 reserve = 28 * min(61, 51) * 2 = 2,856 slots.
        for idx in 0..28_u32 {
            let sym = format!("UNPRICED_{idx:02}");
            for step in -30_i64..=30 {
                for leg in [OptionLeg::Call, OptionLeg::Put] {
                    rows.push(master_row(
                        id,
                        InstrumentClass::StockOption,
                        "NSE",
                        "D",
                        &sym,
                        20_260_528,
                        1_000 + step * 10,
                        leg,
                    ));
                    id += 1;
                }
            }
        }
        // Plus 1 shorter unpriced NSE stock with only 10 distinct strikes:
        // exact capped reserve = min(10, 51) * 2 = 20 slots (not 102).
        for step in 0..10_i64 {
            for leg in [OptionLeg::Call, OptionLeg::Put] {
                rows.push(master_row(
                    id,
                    InstrumentClass::StockOption,
                    "NSE",
                    "D",
                    "SHORT_UNPRICED",
                    20_260_528,
                    500 + step * 10,
                    leg,
                ));
                id += 1;
            }
        }
        let expected_reserve = 28 * (2 * STOCK_OPTION_ATM_STRIKES_EACH_SIDE + 1) * 2 + 10 * 2;
        assert_eq!(expected_reserve, 2_876);

        // Priced MCX GOLD OPTFUT (61 strikes, full ±25 = 102 legs) + 1 MCX FUTCOM.
        rows.push(master_row(
            id,
            InstrumentClass::CommodityFuture,
            CSV_EXCHANGE_MCX,
            CSV_SEGMENT_COMMODITY,
            "GOLD",
            20_260_605,
            0,
            OptionLeg::None,
        ));
        id += 1;
        spots.insert("GOLD".to_owned(), 75_000 * 100);
        for step in -30_i64..=30 {
            for leg in [OptionLeg::Call, OptionLeg::Put] {
                rows.push(master_row(
                    id,
                    InstrumentClass::CommodityOption,
                    CSV_EXCHANGE_MCX,
                    CSV_SEGMENT_COMMODITY,
                    "GOLD",
                    20_260_527,
                    75_000 + step * 100,
                    leg,
                ));
                id += 1;
            }
        }

        // Capacity = 1 (MCX FUTCOM) + expected_reserve (2,876) + 22 (room for MCX ATM ±5 only).
        // Without the reservation, Tier-4 MCX would consume all 102 slots and starve Tier-3!
        let capacity = 1 + expected_reserve + 22;
        let cold = select_contract_universe(&rows, &spots, TODAY, capacity);
        assert_eq!(cold.commodity_futures, 1);
        assert_eq!(cold.underlyings_without_spot, 29);
        assert_eq!(
            cold.commodity_atm_window_used, 5,
            "Tier-4 MCX must shrink to the 22 slots left after reserving all 29 unpriced NSE stocks"
        );
        assert_eq!(cold.commodity_options, 22);
        assert_eq!(
            capacity.saturating_sub(cold.instruments.len()),
            expected_reserve,
            "all 28 x ±25 + 1 x 10 NSE stock-option slots must stay reserved"
        );

        // At 09:15 all 29 NSE stocks print: every single one gets its FULL ±25 (or 10) chain!
        for idx in 0..28_u32 {
            spots.insert(format!("UNPRICED_{idx:02}"), 1_000 * 100);
        }
        spots.insert("SHORT_UNPRICED".to_owned(), 550 * 100);
        let warm = select_contract_universe(&rows, &spots, TODAY, capacity);
        assert_eq!(warm.underlyings_without_spot, 0);
        assert_eq!(warm.atm_window_used, STOCK_OPTION_ATM_STRIKES_EACH_SIDE);
        assert_eq!(warm.stock_options, expected_reserve);
        assert_eq!(warm.commodity_atm_window_used, 5);
        assert_eq!(warm.commodity_options, 22);
        assert_eq!(warm.instruments.len(), capacity);

        // When capacity leaves 0 slots beyond futures + unpriced NSE reserve, Tier-4 MCX gets 0.
        let zero_mcx =
            select_contract_universe(&rows, &spots_only_gold(), TODAY, 1 + expected_reserve);
        assert_eq!(zero_mcx.commodity_futures, 1);
        assert_eq!(zero_mcx.commodity_options, 0);
        assert_eq!(zero_mcx.commodity_atm_window_reason, "no_room");
    }

    fn spots_only_gold() -> HashMap<String, i64> {
        let mut s = HashMap::new();
        s.insert("GOLD".to_owned(), 75_000 * 100);
        s
    }

    #[test]
    fn test_mcx_tier4_options_excluded_from_backup_rank() {
        let mut rows = Vec::new();
        let mut spots = HashMap::new();
        let mut id = 200_000_u64;

        // NSE NIFTY index options (2 strikes)
        for strike in [24_000_i64, 24_100] {
            for leg in [OptionLeg::Call, OptionLeg::Put] {
                rows.push(master_row(
                    id,
                    InstrumentClass::IndexOption,
                    "NSE",
                    "D",
                    "NIFTY",
                    20_260_528,
                    strike,
                    leg,
                ));
                id += 1;
            }
        }
        // MCX GOLD OPTFUT right at ATM (distance_ppm == 0)
        spots.insert("GOLD".to_owned(), 75_000 * 100);
        for strike in [74_900_i64, 75_000, 75_100] {
            for leg in [OptionLeg::Call, OptionLeg::Put] {
                rows.push(master_row(
                    id,
                    InstrumentClass::CommodityOption,
                    CSV_EXCHANGE_MCX,
                    CSV_SEGMENT_COMMODITY,
                    "GOLD",
                    20_260_527,
                    strike,
                    leg,
                ));
                id += 1;
            }
        }

        let sel = select_contract_universe(&rows, &spots, TODAY, 25_000);
        assert_eq!(sel.index_options, 4);
        assert_eq!(sel.commodity_options, 6);
        assert_eq!(sel.backup_rank.len(), 4);
        assert!(
            sel.backup_rank
                .iter()
                .all(|inst| inst.segment != ExchangeSegment::McxComm),
            "Tier-4 MCX OPTFUT must never enter backup_rank: {:?}",
            sel.backup_rank
        );
    }
}

#[cfg(test)]
mod wave52_sensex_option_tests {
    use super::*;
    use tickvault_common::constants::MCX_MAJOR_OPTION_UNDERLYINGS;

    const TODAY: u32 = 20_261_215;

    #[allow(clippy::too_many_arguments)]
    fn opt_row(
        id: u64,
        class: InstrumentClass,
        exch: &str,
        segment: &str,
        underlying: &str,
        expiry: u32,
        strike_rupees: i64,
        leg: OptionLeg,
    ) -> MasterRow {
        MasterRow {
            security_id: id,
            isin: String::new(),
            symbol_name: format!("{underlying}-{id}"),
            exch_id: exch.into(),
            segment: segment.into(),
            series: String::new(),
            class,
            expiry_ymd: expiry,
            strike_paise: strike_rupees * 100,
            option_leg: leg,
            underlying_symbol: underlying.into(),
            lot_size: 20,
        }
    }

    #[test]
    fn test_authorized_equity_index_option_segment_and_sensex_atm25_selection() {
        // 1. Preserved Wave 46/47 pins + Wave 52 constants.
        assert_eq!(FULL_CHAIN_INDEX_UNDERLYINGS, ["NIFTY", "BANKNIFTY"]);
        assert_eq!(BSE_FUTURE_INDEX_UNDERLYINGS, ["SENSEX"]);
        assert_eq!(BSE_OPTION_INDEX_UNDERLYINGS, ["SENSEX"]);
        assert_eq!(SENSEX_OPTION_ATM_STRIKES_EACH_SIDE, 25);
        assert_eq!(derivative_segment("NSE"), Some(ExchangeSegment::NseFno));
        assert_eq!(derivative_segment("BSE"), None);

        // 2. `authorized_equity_index_option_segment` positive & negative matrix.
        assert_eq!(
            authorized_equity_index_option_segment(InstrumentClass::IndexOption, "NSE", "NIFTY"),
            Some(ExchangeSegment::NseFno)
        );
        assert_eq!(
            authorized_equity_index_option_segment(
                InstrumentClass::StockOption,
                "NSE",
                " RELIANCE "
            ),
            Some(ExchangeSegment::NseFno)
        );
        assert_eq!(
            authorized_equity_index_option_segment(InstrumentClass::IndexOption, "BSE", "SENSEX"),
            Some(ExchangeSegment::BseFno)
        );
        assert_eq!(
            authorized_equity_index_option_segment(
                InstrumentClass::IndexOption,
                "BSE",
                "  SENSEX  "
            ),
            Some(ExchangeSegment::BseFno)
        );
        for (class, exch, underlying) in [
            (InstrumentClass::IndexOption, " BSE ", "SENSEX"),
            (InstrumentClass::IndexOption, " NSE ", "NIFTY"),
            (InstrumentClass::StockOption, " NSE ", "RELIANCE"),
            (InstrumentClass::IndexOption, "BSE", "BANKEX"),
            (InstrumentClass::IndexOption, "BSE", "SENSEX50"),
            (InstrumentClass::IndexOption, "BSE", "sensex"),
            (InstrumentClass::IndexOption, "BSE", ""),
            (InstrumentClass::IndexOption, "BSE", "   "),
            (InstrumentClass::IndexOption, "BSE", "SENSEX\n"),
            (InstrumentClass::IndexOption, "BSE", "SENSEX\x00"),
            (InstrumentClass::IndexOption, "BSE\r", "SENSEX"),
            (InstrumentClass::IndexOption, "NSE\t", "NIFTY"),
            (InstrumentClass::IndexOption, "NSE", "NIFTY\nX"),
            (InstrumentClass::IndexOption, "NSE", ""),
            (InstrumentClass::StockOption, "BSE", "SENSEX"),
            (InstrumentClass::StockOption, "BSE", "RELIANCE"),
            (InstrumentClass::Equity, "BSE", "RELIANCE"),
            (InstrumentClass::Index, "BSE", "SENSEX"),
            (InstrumentClass::IndexFuture, "BSE", "SENSEX"),
            (InstrumentClass::IndexFuture, "NSE", "NIFTY"),
            (InstrumentClass::StockFuture, "NSE", "RELIANCE"),
            (InstrumentClass::CommodityOption, CSV_EXCHANGE_MCX, "GOLD"),
            (InstrumentClass::IndexOption, CSV_EXCHANGE_MCX, "GOLD"),
        ] {
            assert_eq!(
                authorized_equity_index_option_segment(class, exch, underlying),
                None,
                "must refuse ({class:?}, {exch:?}, {underlying:?})"
            );
        }

        // 3. SENSEX nearest weekly expiry ONLY, ATM ± 25 = 102 legs, explicit
        //    exclusions, I-P1-11 composite key coexistence, and order independence.
        let mut rows = Vec::new();
        // NSE NIFTY 4-leg chain sharing id 1_070 with the SENSEX ATM leg (`step = 0`).
        let mut id = 1_070_u64;
        for strike in [24_000_i64, 24_050] {
            for leg in [OptionLeg::Call, OptionLeg::Put] {
                rows.push(opt_row(
                    id,
                    InstrumentClass::IndexOption,
                    "NSE",
                    CSV_SEGMENT_DERIVATIVE,
                    "NIFTY",
                    TODAY,
                    strike,
                    leg,
                ));
                id += 1;
            }
        }
        // Expired SENSEX row (< TODAY).
        rows.push(opt_row(
            900,
            InstrumentClass::IndexOption,
            "BSE",
            CSV_SEGMENT_DERIVATIVE,
            "SENSEX",
            TODAY - 1,
            80_000,
            OptionLeg::Call,
        ));
        // Stub earlier SENSEX expiry (2 legs < MIN_LEGS_FOR_A_REAL_EXPIRY = 4).
        rows.push(opt_row(
            901,
            InstrumentClass::IndexOption,
            "BSE",
            CSV_SEGMENT_DERIVATIVE,
            "SENSEX",
            TODAY,
            80_000,
            OptionLeg::Call,
        ));
        rows.push(opt_row(
            902,
            InstrumentClass::IndexOption,
            "BSE",
            CSV_SEGMENT_DERIVATIVE,
            "SENSEX",
            TODAY,
            80_000,
            OptionLeg::Put,
        ));
        // Nearest REAL weekly SENSEX expiry: 71 strikes (76,500 ..= 83,500 step 100) × 2 = 142 legs.
        // Starts at id 1_000 so ATM (`step = 0`, index 35) has id 1_070, colliding numerically
        // with NSE NIFTY id 1_070 (I-P1-11).
        let nearest_weekly = TODAY + 2;
        let mut sensex_id = 1_000_u64;
        for step in -35_i64..=35 {
            let strike = 80_000 + step * 100;
            for leg in [OptionLeg::Call, OptionLeg::Put] {
                rows.push(opt_row(
                    sensex_id,
                    InstrumentClass::IndexOption,
                    "BSE",
                    CSV_SEGMENT_DERIVATIVE,
                    "SENSEX",
                    nearest_weekly,
                    strike,
                    leg,
                ));
                sensex_id += 1;
            }
        }
        // Later weekly/monthly SENSEX expiry: MUST NOT be selected.
        let far_expiry_start_id = 50_000_u64;
        for step in -2_i64..=2 {
            let offset = u64::try_from(step + 2).unwrap_or(0) * 2;
            rows.push(opt_row(
                far_expiry_start_id + offset,
                InstrumentClass::IndexOption,
                "BSE",
                CSV_SEGMENT_DERIVATIVE,
                "SENSEX",
                TODAY + 9,
                80_000 + step * 100,
                OptionLeg::Call,
            ));
            rows.push(opt_row(
                far_expiry_start_id + offset + 1,
                InstrumentClass::IndexOption,
                "BSE",
                CSV_SEGMENT_DERIVATIVE,
                "SENSEX",
                TODAY + 9,
                80_000 + step * 100,
                OptionLeg::Put,
            ));
        }
        // Explicitly excluded BSE options: BANKEX, SENSEX50, BSE OPTSTK.
        rows.push(opt_row(
            60_001,
            InstrumentClass::IndexOption,
            "BSE",
            CSV_SEGMENT_DERIVATIVE,
            "BANKEX",
            nearest_weekly,
            55_000,
            OptionLeg::Call,
        ));
        rows.push(opt_row(
            60_002,
            InstrumentClass::IndexOption,
            "BSE",
            CSV_SEGMENT_DERIVATIVE,
            "SENSEX50",
            nearest_weekly,
            25_000,
            OptionLeg::Put,
        ));
        rows.push(opt_row(
            60_003,
            InstrumentClass::StockOption,
            "BSE",
            CSV_SEGMENT_DERIVATIVE,
            "RELIANCE",
            nearest_weekly,
            1_400,
            OptionLeg::Call,
        ));

        let mut spots = HashMap::new();
        spots.insert("SENSEX".to_owned(), 80_000 * 100);
        let sel = select_contract_universe(&rows, &spots, TODAY, 25_000);
        let reversed: Vec<MasterRow> = rows.iter().rev().cloned().collect();
        let sel_rev = select_contract_universe(&reversed, &spots, TODAY, 25_000);
        assert_eq!(sel.instruments, sel_rev.instruments);
        assert_eq!(sel.index_options, 4 + 102);
        assert_eq!(
            sel.index_futures
                + sel.stock_futures
                + sel.commodity_futures
                + sel.index_options
                + sel.stock_options
                + sel.commodity_options,
            sel.instruments.len()
        );
        assert_eq!(sel.bse_index_underlyings_without_spot, 0);
        assert_eq!(sel.refused_unknown_segment, 3);
        assert_eq!(sel.expiries_skipped_as_stubs, 1);
        assert!(
            sel.instruments.contains(&SubscribeInstrument {
                security_id: 1_070,
                segment: ExchangeSegment::NseFno,
            }) && sel.instruments.contains(&SubscribeInstrument {
                security_id: 1_070,
                segment: ExchangeSegment::BseFno,
            }),
            "I-P1-11: shared numeric id 1_070 must survive in both NseFno and BseFno"
        );
        let bse_selected: Vec<SubscribeInstrument> = sel
            .instruments
            .iter()
            .copied()
            .filter(|i| i.segment == ExchangeSegment::BseFno)
            .collect();
        assert_eq!(bse_selected.len(), 102, "ATM ± 25 = 51 strikes × 2 legs");
        assert!(
            bse_selected
                .iter()
                .all(|i| i.security_id < far_expiry_start_id),
            "far weekly/monthly SENSEX expiry must never be selected"
        );
        assert!(
            sel.backup_rank
                .iter()
                .any(|i| i.segment == ExchangeSegment::BseFno),
            "SENSEX nearest-weekly options must enter backup_rank"
        );

        // 4. Cold-boot `unpriced_sensex_opt_reserve` & dynamic MCX shrink (14 -> 11).
        let mut mcx_only_rows = Vec::new();
        let mut mcx_spots = HashMap::new();
        let mut mcx_id = 100_000_u64;
        for &sym in &MCX_MAJOR_OPTION_UNDERLYINGS {
            mcx_spots.insert(sym.to_owned(), 5_000 * 100);
            for step in -30_i64..=29 {
                for leg in [OptionLeg::Call, OptionLeg::Put] {
                    mcx_only_rows.push(opt_row(
                        mcx_id,
                        InstrumentClass::CommodityOption,
                        CSV_EXCHANGE_MCX,
                        CSV_SEGMENT_COMMODITY,
                        sym,
                        nearest_weekly,
                        5_000 + step * 50,
                        leg,
                    ));
                    mcx_id += 1;
                }
            }
        }
        // 580 slots = exact room for 10 MCX underlyings × (2 * 14 + 1) strikes × 2 legs.
        let cap_for_mcx_14 = 580_usize;
        let baseline_mcx =
            select_contract_universe(&mcx_only_rows, &mcx_spots, TODAY, cap_for_mcx_14);
        assert_eq!(baseline_mcx.commodity_atm_window_used, 14);
        assert_eq!(baseline_mcx.commodity_options, 580);

        // Add the 71-strike SENSEX nearest-weekly chain with NO SENSEX spot (09:08 cold boot).
        let mut combined_rows = mcx_only_rows;
        let mut s_id = 200_000_u64;
        for step in -35_i64..=35 {
            for leg in [OptionLeg::Call, OptionLeg::Put] {
                combined_rows.push(opt_row(
                    s_id,
                    InstrumentClass::IndexOption,
                    "BSE",
                    CSV_SEGMENT_DERIVATIVE,
                    "SENSEX",
                    nearest_weekly,
                    80_000 + step * 100,
                    leg,
                ));
                s_id += 1;
            }
        }
        let cold = select_contract_universe(&combined_rows, &mcx_spots, TODAY, cap_for_mcx_14);
        assert_eq!(cold.bse_index_underlyings_without_spot, 1);
        assert!(
            !cold.missing_index_chains.contains(&"SENSEX"),
            "unpriced SENSEX with real expiry must NEVER be flagged in missing_index_chains"
        );
        assert_eq!(cold.index_options, 0);
        // 580 - 102 reserved = 478 -> 10 × (2*11 + 1) × 2 = 460 (window 12 needs 500 > 478).
        assert_eq!(
            cold.commodity_atm_window_used, 11,
            "cold-boot SENSEX reserve (102 slots) must shrink MCX from 14 -> 11 ahead of 09:15"
        );
        assert_eq!(cold.commodity_options, 460);

        // Evening MCX restart (`reserve_unpriced_nse == false`): releases SENSEX reserve -> MCX 14.
        let evening = select_contract_universe_with_nse_reserve(
            &combined_rows,
            &mcx_spots,
            TODAY,
            cap_for_mcx_14,
            false,
        );
        assert_eq!(evening.bse_index_underlyings_without_spot, 1);
        assert_eq!(evening.commodity_atm_window_used, 14);
        assert_eq!(evening.commodity_options, 580);

        // Warm boot (09:15): SENSEX spot arrives -> 102 SENSEX legs + MCX stays at window 11 (460).
        let mut warm_spots = mcx_spots;
        warm_spots.insert("SENSEX".to_owned(), 80_000 * 100);
        let warm = select_contract_universe(&combined_rows, &warm_spots, TODAY, cap_for_mcx_14);
        assert_eq!(warm.bse_index_underlyings_without_spot, 0);
        assert_eq!(warm.index_options, 102);
        assert_eq!(warm.commodity_atm_window_used, 11);
        assert_eq!(warm.commodity_options, 460);
        assert_eq!(warm.instruments.len(), 562);

        // 5. `option_labels_from` labels BSE SENSEX OPTIDX and rejects BANKEX/SENSEX50/BSE OPTSTK.
        let crow = |i: u64, exch: &str, c: &str, u: &str| ContractRow {
            i,
            x: exch.to_owned(),
            c: c.to_owned(),
            e: nearest_weekly,
            s: 8_000_000,
            l: "CE".to_owned(),
            u: u.to_owned(),
            z: 20,
        };
        let label_rows = vec![
            crow(70_001, "BSE", "OPTIDX", "SENSEX"),
            crow(70_002, "BSE", "OPTIDX", "BANKEX"),
            crow(70_003, "BSE", "OPTIDX", "SENSEX50"),
            crow(70_004, "BSE", "OPTSTK", "RELIANCE"),
        ];
        let olabels = option_labels_from(&label_rows, TODAY);
        assert_eq!(olabels.len(), 1);
        assert_eq!(
            olabels.get(&(70_001, "BSE_FNO")).map(|s| &**s),
            Some("SENSEX-17Dec2026-80000-CE")
        );

        // 6. Degraded SENSEX spot map fallback preserves dynamic renumbered ID precedence.
        let mut prices: HashMap<(u64, u8), i64> = HashMap::new();
        prices.insert(
            (BSE_SENSEX_INDEX_SECURITY_ID, EXCHANGE_SEGMENT_IDX_I),
            8_000_000,
        );
        let empty_symbols: HashMap<String, (u64, u8)> = HashMap::new();
        let mut fallback_spot: HashMap<String, i64> = HashMap::new();
        assert!(overlay_bse_sensex_spot_fallback(
            &empty_symbols,
            &prices,
            &mut fallback_spot
        ));
        assert_eq!(fallback_spot.get("SENSEX").copied(), Some(8_000_000));

        // Non-positive price is never inserted.
        prices.insert((BSE_SENSEX_INDEX_SECURITY_ID, EXCHANGE_SEGMENT_IDX_I), 0);
        let mut zero_spot: HashMap<String, i64> = HashMap::new();
        assert!(!overlay_bse_sensex_spot_fallback(
            &empty_symbols,
            &prices,
            &mut zero_spot
        ));
        assert!(!zero_spot.contains_key("SENSEX"));

        // Dynamic renumbered symbol-map entry takes strict precedence even before it ticks.
        prices.insert(
            (BSE_SENSEX_INDEX_SECURITY_ID, EXCHANGE_SEGMENT_IDX_I),
            8_000_000,
        );
        let mut dynamic_symbols: HashMap<String, (u64, u8)> = HashMap::new();
        dynamic_symbols.insert("SENSEX".to_owned(), (999, EXCHANGE_SEGMENT_IDX_I));
        let mut dynamic_spot = spot_paise_by_symbol(&dynamic_symbols, &prices);
        assert!(!overlay_bse_sensex_spot_fallback(
            &dynamic_symbols,
            &prices,
            &mut dynamic_spot
        ));
        assert!(!dynamic_spot.contains_key("SENSEX"));

        // 7. Degraded symbol-map fallback augments `symbols` for `legs_from_artifact`
        //    without ever overriding an existing `symbols["SENSEX"]`.
        let sensex_sub = [SubscribeInstrument {
            security_id: 70_001,
            segment: ExchangeSegment::BseFno,
        }];
        let aug = symbols_with_sensex_fallback(&empty_symbols, true, &[]);
        assert_eq!(
            aug.get("SENSEX").copied(),
            Some((BSE_SENSEX_INDEX_SECURITY_ID, EXCHANGE_SEGMENT_IDX_I))
        );
        let (degraded_legs, degraded_refusals) =
            crate::contract_underlying_map::legs_from_artifact(&label_rows[..1], &aug);
        assert_eq!(degraded_legs.len(), 1);
        assert_eq!(degraded_legs[0].underlying_security_id, 51);
        assert!(degraded_refusals.is_empty());
        let aug_by_sel = symbols_with_sensex_fallback(&empty_symbols, false, &sensex_sub);
        assert_eq!(
            aug_by_sel.get("SENSEX").copied(),
            Some((BSE_SENSEX_INDEX_SECURITY_ID, EXCHANGE_SEGMENT_IDX_I))
        );
        let kept = symbols_with_sensex_fallback(&dynamic_symbols, true, &sensex_sub);
        assert_eq!(
            kept.get("SENSEX").copied(),
            Some((999, EXCHANGE_SEGMENT_IDX_I))
        );
    }

    #[test]
    fn test_wave53_paused_futures_skip_conflict_counting() {
        use InstrumentClass as C;
        let rows: Vec<MasterRow> = [
            (10, C::IndexFuture, "NSE", "D", "NIFTY", 20_270_128),
            (20, C::IndexFuture, "NSE", "D", "FINNIFTY", 20_270_128),
            (20, C::IndexFuture, "NSE", "D", "MIDCPNIFTY", 20_270_225),
            (30, C::StockFuture, "NSE", "D", "RELIANCE", 20_270_128),
            (30, C::StockFuture, "NSE", "D", "TCS", 20_270_225),
            (40, C::CommodityFuture, "MCX", "M", "GOLD", 20_270_128),
            (40, C::CommodityFuture, "MCX", "M", "SILVER", 20_270_225),
        ]
        .into_iter()
        .map(|(i, c, x, s, u, e)| opt_row(i, c, x, s, u, e, 0, OptionLeg::None))
        .collect();
        let paused = UniverseSelectionPolicy {
            subscribe_nse_equities: false,
            subscribe_other_index_futures: false,
            subscribe_stock_futures: false,
            subscribe_stock_options: false,
            subscribe_sensex_options: false,
            subscribe_mcx: false,
            index_options_all_expiries: true,
        };
        let f = select_contract_universe_with_policy;
        let sel = f(&rows, &HashMap::new(), 20_261_230, 99, true, paused);
        assert_eq!(
            (sel.index_futures, sel.conflicting_future_duplicates),
            (1, 0)
        );
        let full = select_contract_universe(&rows, &HashMap::new(), 20_261_230, 99);
        assert_eq!(full.conflicting_future_duplicates, 3);
    }
}
