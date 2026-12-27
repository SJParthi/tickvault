//! The daily coverage report, the pure part: what the app wanted to record
//! today, what it recorded, and what it missed, by name.
//!
//! [`build_coverage`] compares five things that already exist and turns them
//! into one [`CoverageReport`]; [`render_page`] prints it for a person and
//! [`table_rows`] shapes it for `instrument_coverage_daily`. The reads and the
//! schedule live in [`crate::coverage_report_boot`].
//!
//! | Input | Says |
//! |---|---|
//! | the day's Dhan contract file | which underlyings have a current option chain, and every contract's name |
//! | `contract-coverage-<date>.json` | which contracts were chosen, which reached a socket, and when |
//! | the day's spot list and the spot day record | which stocks and indices were wanted and subscribed |
//! | today's `candles_1m` | what traded and was saved |
//! | today's `feed_aux_packets` and `tick_quotes` | what sent something without trading |
//!
//! # What one instrument can be
//!
//! | state | meaning |
//! |---|---|
//! | `not_subscribed` | wanted, never on a socket: a hole that is ours |
//! | `unanswered` | queued to a socket that never confirmed, and nothing arrived (both reads were there to show it) |
//! | `dropped_mid_day` | recorded for part of the day only: a later start did not subscribe it again |
//! | `nothing_received` | on a socket all day, no candle and no stored packet |
//! | `no_candle` | a stock or index on a socket that sent packets and has no candle all day: a miss, unlike a far strike |
//! | `late` | on a socket only after the 09:15 open, so its missing morning is ours |
//! | `no_trade` | sent packets, never traded: normal for a far strike |
//! | `ok` | subscribed before the open, and it traded |
//! | `unknown` | an input was missing, so it is not judged |
//!
//! Evidence outranks the record: a contract marked `unanswered` that has a
//! candle was plainly on the wire and is judged as subscribed.
//!
//! # The verdict
//!
//! `short` when anything wanted was not recorded for the whole session (a
//! `late` instrument lost its morning, a cut Nifty Total Market list left its
//! stocks out, strikes cut for lack of room were never asked for), `partial`
//! when nothing was found missing but an input was,
//! `clean` only when every input was there and nothing was missing. A missing
//! input is never read as "nothing missing". Without the Nifty Total Market
//! list the stocks come from the other lists, so which ones were left out is
//! not known and the day is `partial`. Another index's list being cut is
//! printed and changes no verdict: no stock is left out by it.
//!
//! # Honest limits
//!
//! - `nothing_received` means nothing is stored on this box. Packets an hour
//!   old can be moved off a full disk during the session; the packet read is
//!   used only when it still reaches back to the morning.
//! - An underlying with no price before the attach finished has no chosen
//!   contracts at all. It is reported as an underlying with none, because
//!   which strikes it would have had is not known.
//! - A pause in the middle of the day (the app down, a socket off) is not seen
//!   here: the first second on a socket is known, a later gap is not. The tick
//!   conservation check and the frame log cover that.
//! - Whether a missing contract mattered to a strategy is not judged here.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;

use chrono::NaiveDate;

use tickvault_common::feed::Feed;
use tickvault_common::segment::segment_code_to_str;
use tickvault_storage::instrument_coverage_persistence::InstrumentCoverageRow;

use crate::contract_coverage::{ContractDayRecord, ContractEntry, CoverageKey, RoomUse, SentState};
use crate::contract_underlying_map::row_contract_label;
use crate::coverage_names::{ListState, NamesRecord};
use crate::dhan_contract_universe::{ContractRow, FULL_CHAIN_INDEX_UNDERLYINGS};
use crate::expiry_scope_check::{artifact_option_segment, build_expiry_index};

/// Most instruments one report names. Past it the counts still cover all of
/// them and the page says how many are not named.
pub const MAX_NAMED: usize = tickvault_common::constants::MAX_DAILY_UNIVERSE_SIZE;

/// Most names one section of the page prints; the table has the rest.
const PAGE_NAMES: usize = 200;

/// Name given to a contract the day's file does not list.
const UNLISTED: &str = "NOT IN TODAY'S FILE";

/// One wanted spot instrument.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpotName {
    /// `(security_id, segment byte)`.
    pub key: CoverageKey,
    /// Its symbol.
    pub symbol: String,
}

/// Everything one report is built from. `None` always means "could not be
/// read", never "empty".
#[derive(Debug, Clone, Copy)]
pub struct CoverageInputs<'a> {
    /// The day.
    pub day: NaiveDate,
    /// The day as `YYYYMMDD`.
    pub today_ymd: u32,
    /// IST second of the day the session opened.
    pub open_secs: u32,
    /// The day's Dhan contract file.
    pub contracts: Option<&'a [ContractRow]>,
    /// The chosen and sent contracts.
    pub record: Option<&'a ContractDayRecord>,
    /// The spot list the live set was built from.
    pub spot_wanted: Option<&'a [SpotName]>,
    /// The stocks that have derivatives.
    pub fno_spots: Option<&'a [SpotName]>,
    /// Spot instruments subscribed today, with their first second.
    pub spot_subscribed: Option<&'a HashMap<CoverageKey, u32>>,
    /// Instruments with a candle today; `None` also when the day's candles
    /// were not yet all saved.
    pub candles: Option<&'a HashSet<CoverageKey>>,
    /// Instruments with a stored non-trade packet today.
    pub packets: Option<&'a HashSet<CoverageKey>>,
    /// The morning's names file.
    pub names: Option<&'a NamesRecord>,
}

/// What one instrument turned out to be. See the module table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum CoverageState {
    /// Wanted, never on a socket.
    NotSubscribed,
    /// Queued, never confirmed, nothing arrived.
    Unanswered,
    /// Recorded for part of the day only.
    DroppedMidDay,
    /// On a socket, nothing stored.
    NothingReceived,
    /// A spot instrument on a socket with no candle all day, whatever else it
    /// sent.
    NoCandle,
    /// On a socket after the open.
    Late,
    /// Packets, no trade.
    NoTrade,
    /// Recorded.
    Ok,
    /// Not judged.
    Unknown,
}

impl CoverageState {
    /// The stored and printed label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotSubscribed => "not_subscribed",
            Self::Unanswered => "unanswered",
            Self::DroppedMidDay => "dropped_mid_day",
            Self::NothingReceived => "nothing_received",
            Self::NoCandle => "no_candle",
            Self::Late => "late",
            Self::NoTrade => "no_trade",
            Self::Ok => "ok",
            Self::Unknown => "unknown",
        }
    }

    /// Whether the instrument gets its own row and its name on the page.
    #[must_use]
    pub const fn is_named(self) -> bool {
        matches!(
            self,
            Self::NotSubscribed
                | Self::Unanswered
                | Self::DroppedMidDay
                | Self::NothingReceived
                | Self::NoCandle
                | Self::Late
        )
    }
}

/// Counts of one underlying, or of one whole side.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CoverageCounts {
    /// Wanted.
    pub chosen: usize,
    /// On a socket (every state but the three below it).
    pub subscribed: usize,
    /// Wanted, never on a socket (`unanswered` included).
    pub not_subscribed: usize,
    /// Recorded for part of the day only.
    pub dropped: usize,
    /// On a socket, nothing stored; for a spot instrument also packets and no
    /// candle.
    pub nothing_received: usize,
    /// On a socket after the open.
    pub late: usize,
    /// Packets, no trade.
    pub no_trade: usize,
    /// Not judged.
    pub unknown: usize,
}

impl CoverageCounts {
    fn add(&mut self, state: CoverageState) {
        self.chosen = self.chosen.saturating_add(1);
        match state {
            CoverageState::NotSubscribed | CoverageState::Unanswered => {
                self.not_subscribed = self.not_subscribed.saturating_add(1);
            }
            CoverageState::DroppedMidDay => {
                self.dropped = self.dropped.saturating_add(1);
            }
            CoverageState::NothingReceived | CoverageState::NoCandle => {
                self.subscribed = self.subscribed.saturating_add(1);
                self.nothing_received = self.nothing_received.saturating_add(1);
            }
            CoverageState::Late => {
                self.subscribed = self.subscribed.saturating_add(1);
                self.late = self.late.saturating_add(1);
            }
            CoverageState::NoTrade => {
                self.subscribed = self.subscribed.saturating_add(1);
                self.no_trade = self.no_trade.saturating_add(1);
            }
            CoverageState::Unknown => {
                self.subscribed = self.subscribed.saturating_add(1);
                self.unknown = self.unknown.saturating_add(1);
            }
            CoverageState::Ok => {
                self.subscribed = self.subscribed.saturating_add(1);
            }
        }
    }

    /// Wanted and not recorded for the whole day.
    #[must_use]
    pub const fn missed(&self) -> usize {
        self.not_subscribed
            .saturating_add(self.dropped)
            .saturating_add(self.nothing_received)
    }
}

/// One named instrument.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedInstrument {
    /// `(security_id, segment byte)`.
    pub key: CoverageKey,
    /// Its underlying, or its own symbol for a spot instrument.
    pub underlying: String,
    /// Contract name or symbol.
    pub name: String,
    /// What happened.
    pub state: CoverageState,
    /// First IST second on a socket.
    pub first_secs: Option<u32>,
}

/// How the day reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoverageVerdict {
    /// Every input was there and nothing wanted was missed.
    Clean,
    /// Something wanted was not recorded.
    Short,
    /// Nothing found missing, but an input was.
    Partial,
}

impl CoverageVerdict {
    /// The stored and printed label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Clean => "clean",
            Self::Short => "short",
            Self::Partial => "partial",
        }
    }
}

/// One day's report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoverageReport {
    /// The day.
    pub day: NaiveDate,
    /// How it reads.
    pub verdict: CoverageVerdict,
    /// Every input that was missing or cut short, in a fixed order.
    pub gaps: Vec<&'static str>,
    /// Set when authorised strikes were left out because the sockets were
    /// full. They were never chosen, so no count below holds them.
    pub strikes_cut: Option<RoomUse>,
    /// Option contracts.
    pub options: CoverageCounts,
    /// Future contracts.
    pub futures: CoverageCounts,
    /// Spot instruments.
    pub spots: CoverageCounts,
    /// Per option underlying, by name.
    pub underlyings: BTreeMap<String, CoverageCounts>,
    /// Per future underlying, by name.
    pub future_underlyings: BTreeMap<String, CoverageCounts>,
    /// Underlyings with a current option chain and not one chosen NSE option contract.
    pub without_options: Vec<String>,
    /// Authorized future underlyings with an active expiry and not one chosen future contract.
    pub without_futures: Vec<String>,
    /// Stocks with derivatives whose own price was not recorded.
    pub fno_without_spot: Vec<String>,
    /// Named option contracts, worst state first.
    pub option_names: Vec<NamedInstrument>,
    /// Named future contracts, worst state first.
    pub future_names: Vec<NamedInstrument>,
    /// Named spot instruments, worst state first.
    pub spot_names: Vec<NamedInstrument>,
    /// Instruments that should be named and are past [`MAX_NAMED`].
    pub not_named: usize,
}

impl CoverageReport {
    /// Whether the option counts mean anything: `false` when no subscribe
    /// record was there to count, so a caller never shows their zeros.
    #[must_use]
    pub fn options_read(&self) -> bool {
        !self.gaps.contains(&"no_subscribe_record")
    }

    /// Whether the future counts mean anything: `false` when no subscribe
    /// record was there to count, so a caller never shows their zeros.
    #[must_use]
    pub fn futures_read(&self) -> bool {
        !self.gaps.contains(&"no_subscribe_record")
    }

    /// Whether the spot counts mean anything: `false` when the wanted list or
    /// the subscribe record could not be read.
    #[must_use]
    pub fn spots_read(&self) -> bool {
        !self.gaps.contains(&"no_spot_record") && !self.gaps.contains(&"no_spot_list")
    }
}

/// One contract's or stock's evidence.
#[derive(Clone, Copy)]
struct Evidence<'a> {
    candles: Option<&'a HashSet<CoverageKey>>,
    packets: Option<&'a HashSet<CoverageKey>>,
    open_secs: u32,
}

impl Evidence<'_> {
    /// Judges one instrument from its socket state and what is stored. Pure,
    /// at most two hash probes.
    fn judge(&self, key: CoverageKey, entry: Option<ContractEntry>) -> CoverageState {
        let traded = self.candles.map(|c| c.contains(&key));
        let heard = self.packets.map(|p| p.contains(&key));
        let arrived = traded == Some(true) || heard == Some(true);
        let entry = entry.unwrap_or(ContractEntry {
            state: SentState::NotSent,
            first_secs: None,
        });
        match entry.state {
            // Data for part of the day, from a socket the record lost.
            SentState::NotSent if arrived => return CoverageState::DroppedMidDay,
            SentState::NotSent => return CoverageState::NotSubscribed,
            SentState::Dropped => return CoverageState::DroppedMidDay,
            // Only when both answers are in and neither shows it; with one
            // unread this falls through and reads `unknown`.
            SentState::Unanswered if (traded, heard) == (Some(false), Some(false)) => {
                return CoverageState::Unanswered;
            }
            SentState::Unanswered | SentState::Sent => {}
        }
        match (traded, heard) {
            (Some(false), Some(false)) => CoverageState::NothingReceived,
            // One side could not be read and the other does not settle it.
            (None, _) | (Some(false), None) => CoverageState::Unknown,
            _ if entry.first_secs.is_some_and(|s| s > self.open_secs) => CoverageState::Late,
            (Some(true), _) => CoverageState::Ok,
            (Some(false), Some(true)) => CoverageState::NoTrade,
        }
    }

    /// [`Self::judge`] for a stock or an index. Unlike a far strike it trades
    /// every day, so no candle is a miss whatever packet it sent: the one that
    /// answers the morning's subscribe carries an earlier day's trade and
    /// comes even when nothing follows. The candles alone settle it.
    fn judge_spot(&self, key: CoverageKey, entry: Option<ContractEntry>) -> CoverageState {
        match self.judge(key, entry) {
            CoverageState::NoTrade => CoverageState::NoCandle,
            CoverageState::Unknown if self.candles.is_some() => CoverageState::NoCandle,
            other => other,
        }
    }
}

/// Builds one day's report. Pure: O(contract file + chosen + spot list), one
/// or two hash probes per instrument, plus one sort of the named ones.
#[must_use]
pub fn build_coverage(inputs: &CoverageInputs<'_>) -> CoverageReport {
    let evidence = Evidence {
        candles: inputs.candles,
        packets: inputs.packets,
        open_secs: inputs.open_secs,
    };
    let mut report = CoverageReport {
        day: inputs.day,
        verdict: CoverageVerdict::Partial,
        gaps: input_gaps(inputs),
        strikes_cut: inputs
            .record
            .and_then(|r| r.room)
            .filter(|room| room.is_cut()),
        options: CoverageCounts::default(),
        futures: CoverageCounts::default(),
        spots: CoverageCounts::default(),
        underlyings: BTreeMap::new(),
        future_underlyings: BTreeMap::new(),
        without_options: Vec::new(),
        without_futures: Vec::new(),
        fno_without_spot: Vec::new(),
        option_names: Vec::new(),
        future_names: Vec::new(),
        spot_names: Vec::new(),
        not_named: 0,
    };
    judge_options(inputs, evidence, &mut report);
    judge_spots(inputs, evidence, &mut report);
    for names in [
        &mut report.option_names,
        &mut report.future_names,
        &mut report.spot_names,
    ] {
        names.sort_by(|a, b| {
            (a.state, &a.underlying, &a.name, a.key).cmp(&(b.state, &b.underlying, &b.name, b.key))
        });
        report.not_named = report
            .not_named
            .saturating_add(names.len().saturating_sub(MAX_NAMED));
        names.truncate(MAX_NAMED);
    }
    let missed = report
        .options
        .missed()
        .saturating_add(report.futures.missed())
        .saturating_add(report.spots.missed())
        .saturating_add(report.options.late)
        .saturating_add(report.futures.late)
        .saturating_add(report.spots.late)
        .saturating_add(report.without_options.len())
        .saturating_add(report.without_futures.len())
        .saturating_add(report.fno_without_spot.len());
    let cut_list = inputs
        .names
        .is_some_and(|n| n.spot_list_as_used() == Some(ListState::Short));
    report.verdict = if missed > 0 || cut_list || report.strikes_cut.is_some() {
        CoverageVerdict::Short
    } else if report.gaps.is_empty() {
        CoverageVerdict::Clean
    } else {
        CoverageVerdict::Partial
    };
    report
}

/// Every input that was missing or incomplete, in a fixed order.
fn input_gaps(inputs: &CoverageInputs<'_>) -> Vec<&'static str> {
    let mut gaps = Vec::new();
    let mut gap = |missing: bool, name: &'static str| {
        if missing {
            gaps.push(name);
        }
    };
    gap(inputs.contracts.is_none(), "no_contract_file");
    gap(inputs.record.is_none(), "no_subscribe_record");
    if let Some(record) = inputs.record {
        gap(!record.finished, "subscribe_not_finished");
        gap(!record.selection_known, "last_selection_unreadable");
        gap(!record.complete, "subscribe_record_incomplete");
    }
    gap(inputs.spot_wanted.is_none(), "no_spot_list");
    gap(
        inputs
            .names
            .is_some_and(|n| n.spot_list_as_used() == Some(ListState::Missing)),
        "nifty_total_market_missing",
    );
    gap(inputs.fno_spots.is_none(), "no_fno_stock_list");
    gap(inputs.spot_subscribed.is_none(), "no_spot_record");
    gap(inputs.candles.is_none(), "candles_not_final");
    gap(inputs.packets.is_none(), "packets_not_whole");
    gap(
        inputs.names.is_none_or(|n| !n.names_checked),
        "no_names_check",
    );
    gaps
}

fn is_option_contract_row(row: &ContractRow) -> bool {
    matches!(row.c.as_str(), "OPTIDX" | "OPTSTK")
}

fn is_future_contract_row(row: &ContractRow) -> bool {
    matches!(row.c.as_str(), "FUTIDX" | "FUTSTK")
}

fn judge_options(inputs: &CoverageInputs<'_>, evidence: Evidence<'_>, report: &mut CoverageReport) {
    use tickvault_common::types::ExchangeSegment;

    let nse_fno = tickvault_common::constants::EXCHANGE_SEGMENT_NSE_FNO;
    let bse_fno = tickvault_common::constants::EXCHANGE_SEGMENT_BSE_FNO;

    // No subscribe record and no readable candles: nothing certain can be judged.
    if inputs.record.is_none() && inputs.candles.is_none() {
        return;
    }

    // The file's rows by key, read the way the subscribe check reads them.
    let index = inputs
        .contracts
        .map(|rows| build_expiry_index(rows, inputs.today_ymd, None));

    // No record at all: only a side with zero matching candles is certain, and
    // then every wanted underlying of that side is missing. A BSE_FNO candle
    // (or an NSE future candle) never masks a total loss of NSE option chains,
    // and an NSE option candle never masks a total loss of futures. An unlisted
    // or ambiguous NSE_FNO candle stays a gap, not a guess.
    let (check_missing_options, check_missing_futures) = match (inputs.record, index.as_ref()) {
        (Some(_), Some(_)) => (true, true),
        (None, Some(idx)) => {
            let no_nse_option_traded = inputs.candles.is_some_and(|c| {
                !c.iter().any(|&(id, seg)| {
                    seg == nse_fno
                        && !idx
                            .resolve_contract(id, ExchangeSegment::NseFno)
                            .is_some_and(is_future_contract_row)
                })
            });
            let no_future_traded = inputs.candles.is_some_and(|c| {
                !c.iter().any(|&(id, seg)| {
                    (seg == nse_fno || seg == bse_fno)
                        && ExchangeSegment::from_byte(seg).is_some_and(|segment| {
                            !idx.resolve_contract(id, segment)
                                .is_some_and(is_option_contract_row)
                        })
                })
            });
            (no_nse_option_traded, no_future_traded)
        }
        (_, None) => (false, false),
    };

    if inputs.record.is_none() && !check_missing_options && !check_missing_futures {
        return;
    }

    let mut chosen_nse_option_underlyings: HashSet<&str> = HashSet::new();
    let mut chosen_future_underlyings: HashSet<&str> = HashSet::new();
    let chosen = inputs.record.map(ContractDayRecord::sorted);
    for (key, entry) in chosen.unwrap_or_default() {
        let state = evidence.judge(key, Some(entry));
        let row = index.as_ref().and_then(|idx| {
            let segment = ExchangeSegment::from_byte(key.1)?;
            idx.resolve_contract(key.0, segment)
        });
        if let Some(r) = row
            && is_future_contract_row(r)
        {
            let trimmed = r.u.trim();
            let underlying = if trimmed.is_empty() {
                UNLISTED
            } else {
                chosen_future_underlyings.insert(trimmed);
                trimmed
            };
            report.futures.add(state);
            report
                .future_underlyings
                .entry(underlying.to_owned())
                .or_default()
                .add(state);
            if state.is_named() {
                report.future_names.push(NamedInstrument {
                    key,
                    underlying: underlying.to_owned(),
                    name: row_contract_label(r),
                    state,
                    first_secs: entry.first_secs,
                });
            }
        } else {
            let (underlying_key, named_underlying) = match row {
                Some(r) if key.1 == nse_fno && is_option_contract_row(r) => {
                    let trimmed = r.u.trim();
                    if trimmed.is_empty() {
                        (UNLISTED.to_owned(), UNLISTED.to_owned())
                    } else {
                        chosen_nse_option_underlyings.insert(trimmed);
                        (trimmed.to_owned(), trimmed.to_owned())
                    }
                }
                Some(r) => {
                    // Non-NSE option (e.g. unauthorized BSE option): count it
                    // under options and qualify its underlying key with the
                    // segment so it never masks a missing NSE option chain or
                    // emits a contradictory `kind = "option"` row.
                    let trimmed = r.u.trim();
                    let base = if trimmed.is_empty() {
                        UNLISTED
                    } else {
                        trimmed
                    };
                    (
                        format!("{base} ({})", segment_code_to_str(key.1)),
                        base.to_owned(),
                    )
                }
                None => (UNLISTED.to_owned(), UNLISTED.to_owned()),
            };
            report.options.add(state);
            report
                .underlyings
                .entry(underlying_key)
                .or_default()
                .add(state);
            if state.is_named() {
                report.option_names.push(NamedInstrument {
                    key,
                    underlying: named_underlying,
                    name: row.map_or_else(|| format!("id {}", key.0), row_contract_label),
                    state,
                    first_secs: entry.first_secs,
                });
            }
        }
    }

    let Some(index) = index else {
        return;
    };

    if check_missing_options {
        // Every option underlying the app is meant to carry: all NSE stock
        // chains and the index chains it subscribes in full.
        let wanted: BTreeSet<&str> = index
            .nearest
            .keys()
            .filter(|(segment, is_index, underlying)| {
                Some(*segment) == artifact_option_segment("NSE")
                    && (!is_index || FULL_CHAIN_INDEX_UNDERLYINGS.contains(underlying))
            })
            .map(|(_, _, underlying)| underlying.trim())
            .filter(|name| !name.is_empty() && !name.contains("NSETEST") && *name != UNLISTED)
            .collect();
        report.without_options = wanted
            .into_iter()
            .filter(|name| !chosen_nse_option_underlyings.contains(*name))
            .map(str::to_owned)
            .collect();
    }

    if check_missing_futures {
        // Every authorized active future underlying (NSE index + stock futures,
        // BSE SENSEX index futures).
        let wanted_futures: BTreeSet<&str> = index
            .future_underlyings
            .iter()
            .map(|(_, underlying)| underlying.trim())
            .filter(|name| !name.is_empty() && !name.contains("NSETEST") && *name != UNLISTED)
            .collect();
        report.without_futures = wanted_futures
            .into_iter()
            .filter(|name| !chosen_future_underlyings.contains(*name))
            .map(str::to_owned)
            .collect();
    }
}

fn judge_spots(inputs: &CoverageInputs<'_>, evidence: Evidence<'_>, report: &mut CoverageReport) {
    let Some(subscribed) = inputs.spot_subscribed else {
        return;
    };
    let on_wire = |key: CoverageKey| {
        subscribed.get(&key).map(|secs| ContractEntry {
            state: SentState::Sent,
            first_secs: Some(*secs),
        })
    };
    let mut seen: HashSet<CoverageKey> = HashSet::new();
    for spot in inputs.spot_wanted.unwrap_or_default() {
        if !seen.insert(spot.key) {
            continue;
        }
        let entry = on_wire(spot.key);
        let state = evidence.judge_spot(spot.key, entry);
        report.spots.add(state);
        if state.is_named() {
            report.spot_names.push(NamedInstrument {
                key: spot.key,
                underlying: spot.symbol.clone(),
                name: spot.symbol.clone(),
                state,
                first_secs: entry.and_then(|e| e.first_secs),
            });
        }
    }
    let missing: BTreeSet<&str> = inputs
        .fno_spots
        .unwrap_or_default()
        .iter()
        .filter(|s| s.key.1 == EQUITY_SEGMENT && !subscribed.contains_key(&s.key))
        .map(|s| s.symbol.as_str())
        .filter(|name| !name.contains("NSETEST"))
        .collect();
    report.fno_without_spot = missing.into_iter().map(str::to_owned).collect();
}

/// The F&O list file also carries the indices; only its stocks are judged.
const EQUITY_SEGMENT: u8 = tickvault_common::constants::EXCHANGE_SEGMENT_NSE_EQ;

/// `HH:MM` of an IST second of the day.
fn clock(secs: u32) -> String {
    format!("{:02}:{:02}", secs / 3_600, secs % 3_600 / 60)
}

/// Appends one line. Writing into a `String` cannot fail.
fn line(out: &mut String, text: std::fmt::Arguments<'_>) {
    let _written = out.write_fmt(text);
    out.push('\n');
}

fn print_counts(out: &mut String, title: &str, c: &CoverageCounts, read: bool) {
    if !read {
        line(
            out,
            format_args!(
                "{title}: could not be counted, the record of what was subscribed is missing"
            ),
        );
        return;
    }
    line(
        out,
        format_args!(
            "{title}: wanted {}, subscribed {}, never subscribed {}, dropped mid-day {}, \
             subscribed but silent {}, subscribed after the open {}, no trade {}, not judged {}",
            c.chosen,
            c.subscribed,
            c.not_subscribed,
            c.dropped,
            c.nothing_received,
            c.late,
            c.no_trade,
            c.unknown
        ),
    );
}

fn print_list(out: &mut String, title: &str, names: &[String]) {
    if names.is_empty() {
        return;
    }
    line(out, format_args!("\n{title} ({})", names.len()));
    for name in names.iter().take(PAGE_NAMES) {
        line(out, format_args!("  {name}"));
    }
    if names.len() > PAGE_NAMES {
        line(
            out,
            format_args!(
                "  ... and {} more, all in the table",
                names.len() - PAGE_NAMES
            ),
        );
    }
}

fn describe(named: &NamedInstrument) -> String {
    match named.first_secs {
        Some(secs) => format!(
            "{} ({}, on a socket from {})",
            named.name,
            named.state.as_str(),
            clock(secs)
        ),
        None => format!("{} ({})", named.name, named.state.as_str()),
    }
}

/// One line for strikes that were never asked for because the sockets were full.
fn describe_cut(room: RoomUse) -> String {
    let kept = room.strikes_each_side.map_or_else(
        || "contracts left out".to_owned(),
        |kept| format!("strikes cut to {kept} each side"),
    );
    format!(
        "{kept} for lack of room, {} contracts dropped outright",
        room.dropped
    )
}

/// The page a person reads: what we wanted, what we got, what we missed.
/// Plain text. Pure, O(names printed + underlyings).
#[must_use]
pub fn render_page(report: &CoverageReport, names: Option<&NamesRecord>) -> String {
    let mut out = String::new();
    let headline = match report.verdict {
        CoverageVerdict::Clean => {
            "CLEAN: everything we wanted was recorded (a pause in the middle of the day is not checked here)"
        }
        CoverageVerdict::Short => "SHORT: some of what we wanted was not recorded",
        CoverageVerdict::Partial => {
            "NOT SURE: nothing was found missing, but not everything could be checked"
        }
    };
    line(&mut out, format_args!("Coverage for {}", report.day));
    line(&mut out, format_args!("{headline}"));
    if !report.gaps.is_empty() {
        line(
            &mut out,
            format_args!("Could not be checked: {}", report.gaps.join(", ")),
        );
    }
    if let Some(room) = report.strikes_cut {
        line(&mut out, format_args!("{}", describe_cut(room)));
    }
    out.push('\n');
    print_counts(&mut out, "Options", &report.options, report.options_read());
    print_counts(&mut out, "Futures", &report.futures, report.futures_read());
    print_counts(
        &mut out,
        "Stocks and indices",
        &report.spots,
        report.spots_read(),
    );
    print_list(
        &mut out,
        "Underlyings with no option contract today",
        &report.without_options,
    );
    print_list(
        &mut out,
        "Underlyings with no future contract today",
        &report.without_futures,
    );
    print_list(
        &mut out,
        "Stocks with derivatives whose own price was not recorded",
        &report.fno_without_spot,
    );
    let spots: Vec<String> = report.spot_names.iter().map(describe).collect();
    print_list(&mut out, "Stocks and indices missed or late", &spots);
    let holes: Vec<String> = report
        .underlyings
        .iter()
        .filter(|(_, c)| c.missed() > 0 || c.late > 0)
        .map(|(name, c)| {
            format!(
                "{name}: missed {} of {}, late {}",
                c.missed(),
                c.chosen,
                c.late
            )
        })
        .collect();
    print_list(
        &mut out,
        "Underlyings with missed or late contracts",
        &holes,
    );
    let options: Vec<String> = report.option_names.iter().map(describe).collect();
    print_list(&mut out, "Option contracts missed or late", &options);
    let future_holes: Vec<String> = report
        .future_underlyings
        .iter()
        .filter(|(_, c)| c.missed() > 0 || c.late > 0)
        .map(|(name, c)| {
            format!(
                "{name}: missed {} of {}, late {}",
                c.missed(),
                c.chosen,
                c.late
            )
        })
        .collect();
    print_list(
        &mut out,
        "Underlyings with missed or late future contracts",
        &future_holes,
    );
    let futures: Vec<String> = report.future_names.iter().map(describe).collect();
    print_list(&mut out, "Future contracts missed or late", &futures);
    if report.not_named > 0 {
        line(
            &mut out,
            format_args!(
                "\n{} more instruments are counted and not named",
                report.not_named
            ),
        );
    }
    if let Some(names) = names {
        let lists: Vec<String> = names
            .lists
            .iter()
            .filter(|l| matches!(l.state, ListState::Short | ListState::Missing))
            .map(|l| {
                format!(
                    "{}: {} names today, {} on the last good day ({})",
                    l.name,
                    l.count,
                    l.last_good,
                    l.state.as_str()
                )
            })
            .collect();
        print_list(&mut out, "Index lists cut or missing this morning", &lists);
        let issues: Vec<String> = names
            .issues
            .iter()
            .map(|i| {
                format!(
                    "{} {} {}{}{}{}",
                    i.symbol,
                    if i.isin.is_empty() {
                        "-"
                    } else {
                        i.isin.as_str()
                    },
                    i.reason,
                    if i.detail.is_empty() { "" } else { ": " },
                    i.detail,
                    if i.needs_attention() {
                        " (look at this one)"
                    } else {
                        ""
                    }
                )
            })
            .collect();
        print_list(
            &mut out,
            "Names this morning's lists and Dhan disagree on",
            &issues,
        );
    }
    out
}

/// The report as `instrument_coverage_daily` rows, every row under
/// `checked_at_ist_nanos`. Pure, O(names + underlyings + lists).
#[must_use]
pub fn table_rows(
    report: &CoverageReport,
    names: Option<&NamesRecord>,
    checked_at_ist_nanos: i64,
) -> Vec<InstrumentCoverageRow> {
    let count = |n: usize| i64::try_from(n).unwrap_or(i64::MAX);
    // The day the report is about, not the day it was written: a run started
    // late in the evening can end after midnight.
    let day_ist_nanos = report
        .day
        .and_time(chrono::NaiveTime::MIN)
        .and_utc()
        .timestamp_nanos_opt()
        .unwrap_or(checked_at_ist_nanos);
    let blank = |scope: &'static str, kind: &'static str| InstrumentCoverageRow {
        checked_at_ist_nanos,
        day_ist_nanos,
        feed: Feed::Dhan,
        scope,
        kind,
        underlying: "ALL".to_owned(),
        segment: "ALL",
        state: "unknown",
        security_id: 0,
        detail: String::new(),
        chosen: -1,
        subscribed: -1,
        not_subscribed: -1,
        dropped: -1,
        nothing_received: -1,
        late: -1,
        no_trade: -1,
        unknown: -1,
        first_subscribed_secs: -1,
    };
    let with_counts = |mut row: InstrumentCoverageRow, c: &CoverageCounts| {
        row.chosen = count(c.chosen);
        row.subscribed = count(c.subscribed);
        row.not_subscribed = count(c.not_subscribed);
        row.dropped = count(c.dropped);
        row.nothing_received = count(c.nothing_received);
        row.late = count(c.late);
        row.no_trade = count(c.no_trade);
        row.unknown = count(c.unknown);
        row
    };
    let mut rows = Vec::new();
    for (kind, counts, read) in [
        ("option", &report.options, report.options_read()),
        ("spot", &report.spots, report.spots_read()),
        ("future", &report.futures, report.futures_read()),
    ] {
        let mut row = blank("total", kind);
        row.state = report.verdict.as_str();
        row.detail = report.gaps.join(",");
        if kind == "option"
            && let Some(room) = report.strikes_cut
        {
            let comma = if row.detail.is_empty() { "" } else { "," };
            row.detail = format!("{}{comma}{}", describe_cut(room), row.detail);
        }
        // A side that could not be read keeps -1, never a row of zeros.
        rows.push(if read { with_counts(row, counts) } else { row });
    }
    for (name, counts) in &report.underlyings {
        let mut row = blank("underlying", "option");
        row.underlying.clone_from(name);
        row.state = if counts.missed().saturating_add(counts.late) > 0 {
            "short"
        } else {
            "ok"
        };
        rows.push(with_counts(row, counts));
    }
    for name in &report.without_options {
        let mut row = blank("underlying", "option");
        row.underlying.clone_from(name);
        row.state = "no_contracts";
        rows.push(with_counts(row, &CoverageCounts::default()));
    }
    for (name, counts) in &report.future_underlyings {
        let mut row = blank("underlying", "future");
        row.underlying.clone_from(name);
        row.state = if counts.missed().saturating_add(counts.late) > 0 {
            "short"
        } else {
            "ok"
        };
        rows.push(with_counts(row, counts));
    }
    for name in &report.without_futures {
        let mut row = blank("underlying", "future");
        row.underlying.clone_from(name);
        row.state = "no_contracts";
        rows.push(with_counts(row, &CoverageCounts::default()));
    }
    for name in &report.fno_without_spot {
        let mut row = blank("name", "spot");
        row.underlying.clone_from(name);
        row.state = "fno_stock_not_recorded";
        rows.push(row);
    }
    for (kind, named) in [
        ("option", &report.option_names),
        ("future", &report.future_names),
        ("spot", &report.spot_names),
    ] {
        for one in named {
            let mut row = blank("instrument", kind);
            let mut counts = CoverageCounts::default();
            counts.add(one.state);
            row.underlying.clone_from(&one.underlying);
            row.segment = segment_code_to_str(one.key.1);
            row.state = one.state.as_str();
            row.security_id = i64::try_from(one.key.0).unwrap_or(-1);
            row.detail.clone_from(&one.name);
            row.first_subscribed_secs = one.first_secs.map_or(-1, i64::from);
            rows.push(with_counts(row, &counts));
        }
    }
    if let Some(names) = names {
        for list in &names.lists {
            let mut row = blank("list", "spot");
            row.underlying.clone_from(&list.name);
            row.state = list.state.as_str();
            row.chosen = count(list.last_good);
            row.subscribed = count(list.count);
            rows.push(row);
        }
        for issue in &names.issues {
            let mut row = blank("name", "spot");
            row.underlying.clone_from(&issue.symbol);
            row.state = name_state(&issue.reason);
            row.detail = format!("{} {}", issue.isin, issue.detail);
            row.chosen = count(issue.lists);
            rows.push(row);
        }
    }
    rows
}

/// The fixed label of a name problem read back from the morning's file.
fn name_state(reason: &str) -> &'static str {
    match reason {
        "no_isin" => "no_isin",
        "isin_typo" => "isin_typo",
        "isin_on_two_rows" => "isin_on_two_rows",
        "other_series" => "other_series",
        "not_in_dhan_file" => "not_in_dhan_file",
        "symbol_differs" => "symbol_differs",
        "fno_not_in_spot_list" => "fno_not_in_spot_list",
        "fno_has_no_equity_row" => "fno_has_no_equity_row",
        _ => "other",
    }
}

#[cfg(test)]
#[path = "coverage_report_tests.rs"]
mod tests;

#[cfg(test)]
mod wave46_tests {
    use tickvault_common::constants::{EXCHANGE_SEGMENT_BSE_FNO, EXCHANGE_SEGMENT_NSE_FNO};

    use super::*;

    const EXPIRY: u32 = 20_261_229;
    const OPEN: u32 = 33_300;

    fn test_day() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, 24).expect("date")
    }

    fn option_chain_on(
        exchange: &str,
        first_id: u64,
        class: &str,
        underlying: &str,
    ) -> Vec<ContractRow> {
        (0..20_i64)
            .flat_map(|n| {
                let id = first_id + 2 * n.unsigned_abs();
                [
                    ContractRow {
                        i: id,
                        x: exchange.to_owned(),
                        c: class.to_owned(),
                        e: EXPIRY,
                        s: 100_000 + n * 1_000,
                        l: "CE".to_owned(),
                        u: underlying.to_owned(),
                        z: 1,
                    },
                    ContractRow {
                        i: id + 1,
                        x: exchange.to_owned(),
                        c: class.to_owned(),
                        e: EXPIRY,
                        s: 100_000 + n * 1_000,
                        l: "PE".to_owned(),
                        u: underlying.to_owned(),
                        z: 1,
                    },
                ]
            })
            .collect()
    }

    fn option_chain(first_id: u64, class: &str, underlying: &str) -> Vec<ContractRow> {
        option_chain_on("NSE", first_id, class, underlying)
    }

    fn future_row(id: u64, exchange: &str, class: &str, underlying: &str, lot: u32) -> ContractRow {
        ContractRow {
            i: id,
            x: exchange.to_owned(),
            c: class.to_owned(),
            e: EXPIRY,
            s: 0,
            l: String::new(),
            u: underlying.to_owned(),
            z: lot,
        }
    }

    fn assert_unique_row_keys(rows: &[InstrumentCoverageRow]) {
        let keys: HashSet<_> = rows
            .iter()
            .map(|r| {
                (
                    r.scope,
                    r.kind,
                    r.underlying.clone(),
                    r.security_id,
                    r.segment,
                    r.state,
                )
            })
            .collect();
        assert_eq!(keys.len(), rows.len(), "duplicate table_rows dedup key");
    }

    #[test]
    fn test_wave46_futures_resolve_underlying_and_format_with_fut_suffix() {
        let mut contracts = option_chain(1_000, "OPTSTK", "RELIANCE");
        contracts.extend(option_chain(2_000, "OPTIDX", "NIFTY"));
        contracts.push(future_row(50_001, "NSE", "FUTIDX", "NIFTY", 75));
        contracts.push(future_row(50_002, "NSE", "FUTSTK", "RELIANCE", 500));
        contracts.push(future_row(60_001, "BSE", "FUTIDX", "SENSEX", 20));

        let mut record = ContractDayRecord::new(test_day());
        record.finished = true;
        for key in [
            (1_000, EXCHANGE_SEGMENT_NSE_FNO),
            (2_000, EXCHANGE_SEGMENT_NSE_FNO),
            (50_002, EXCHANGE_SEGMENT_NSE_FNO),
        ] {
            record.insert(
                key,
                ContractEntry {
                    state: SentState::Sent,
                    first_secs: Some(33_000),
                },
            );
        }
        for key in [
            (50_001, EXCHANGE_SEGMENT_NSE_FNO),
            (60_001, EXCHANGE_SEGMENT_BSE_FNO),
        ] {
            record.insert(
                key,
                ContractEntry {
                    state: SentState::NotSent,
                    first_secs: None,
                },
            );
        }

        let spots = vec![SpotName {
            key: (1, EQUITY_SEGMENT),
            symbol: "RELIANCE".to_owned(),
        }];
        let subscribed: HashMap<CoverageKey, u32> = [((1, EQUITY_SEGMENT), 32_400)].into();
        let candles: HashSet<CoverageKey> = [
            (1_000, EXCHANGE_SEGMENT_NSE_FNO),
            (2_000, EXCHANGE_SEGMENT_NSE_FNO),
            (50_002, EXCHANGE_SEGMENT_NSE_FNO),
            (1, EQUITY_SEGMENT),
        ]
        .into();
        let packets: HashSet<CoverageKey> = HashSet::new();
        let names = NamesRecord {
            date_ist: "2026-12-24".to_owned(),
            names_checked: true,
            ..NamesRecord::default()
        };

        let report = build_coverage(&CoverageInputs {
            day: test_day(),
            today_ymd: 20_261_224,
            open_secs: OPEN,
            contracts: Some(&contracts),
            record: Some(&record),
            spot_wanted: Some(&spots),
            fno_spots: Some(&spots),
            spot_subscribed: Some(&subscribed),
            candles: Some(&candles),
            packets: Some(&packets),
            names: Some(&names),
        });

        assert_eq!(report.verdict, CoverageVerdict::Short);
        assert!(!report.underlyings.contains_key(UNLISTED));
        assert!(!report.future_underlyings.contains_key(UNLISTED));
        assert_eq!(
            report.underlyings.keys().cloned().collect::<Vec<_>>(),
            vec!["NIFTY", "RELIANCE"]
        );
        assert_eq!(
            report
                .future_underlyings
                .keys()
                .cloned()
                .collect::<Vec<_>>(),
            vec!["NIFTY", "RELIANCE", "SENSEX"]
        );
        assert_eq!((report.options.chosen, report.options.missed()), (2, 0));
        assert_eq!((report.futures.chosen, report.futures.missed()), (3, 2));
        assert!(report.without_options.is_empty());
        assert!(report.without_futures.is_empty());
        assert!(report.option_names.is_empty());

        let named: Vec<(&str, &str, &str)> = report
            .future_names
            .iter()
            .map(|n| (n.underlying.as_str(), n.name.as_str(), n.state.as_str()))
            .collect();
        assert_eq!(
            named,
            vec![
                ("NIFTY", "NIFTY-29Dec2026-FUT", "not_subscribed"),
                ("SENSEX", "SENSEX-29Dec2026-FUT", "not_subscribed"),
            ]
        );

        let page = render_page(&report, Some(&names));
        for part in [
            "Futures: wanted 3, subscribed 1, never subscribed 2",
            "NIFTY-29Dec2026-FUT (not_subscribed)",
            "SENSEX-29Dec2026-FUT (not_subscribed)",
        ] {
            assert!(page.contains(part), "missing `{part}` in:\n{page}");
        }

        let rows = table_rows(&report, Some(&names), 5);
        assert_unique_row_keys(&rows);
        assert!(
            rows.iter()
                .any(|r| r.scope == "total" && r.kind == "future" && r.chosen == 3)
        );
        assert!(rows.iter().any(|r| {
            r.scope == "instrument"
                && r.kind == "future"
                && r.underlying == "SENSEX"
                && r.segment == "BSE_FNO"
                && r.detail == "SENSEX-29Dec2026-FUT"
        }));
    }

    #[test]
    fn test_wave46_bse_fno_only_candles_are_not_misread_as_nothing_traded() {
        let mut contracts = option_chain(1_000, "OPTSTK", "RELIANCE");
        contracts.extend(option_chain(2_000, "OPTIDX", "NIFTY"));
        contracts.push(future_row(50_002, "NSE", "FUTSTK", "RELIANCE", 500));
        contracts.push(future_row(60_001, "BSE", "FUTIDX", "SENSEX", 20));

        let spots = vec![SpotName {
            key: (1, EQUITY_SEGMENT),
            symbol: "RELIANCE".to_owned(),
        }];
        let subscribed: HashMap<CoverageKey, u32> = [((1, EQUITY_SEGMENT), 32_400)].into();
        let packets: HashSet<CoverageKey> = HashSet::new();
        let names = NamesRecord {
            date_ist: "2026-12-24".to_owned(),
            names_checked: true,
            ..NamesRecord::default()
        };

        let run = |candles: HashSet<CoverageKey>| {
            build_coverage(&CoverageInputs {
                day: test_day(),
                today_ymd: 20_261_224,
                open_secs: OPEN,
                contracts: Some(&contracts),
                record: None,
                spot_wanted: Some(&spots),
                fno_spots: Some(&spots),
                spot_subscribed: Some(&subscribed),
                candles: Some(&candles),
                packets: Some(&packets),
                names: Some(&names),
            })
        };

        // Only BSE_FNO SENSEX future traded and ZERO NSE options traded:
        // BSE futures must NEVER mask total loss of NSE option chains.
        let bse_only = run([(60_001, EXCHANGE_SEGMENT_BSE_FNO), (1, EQUITY_SEGMENT)].into());
        assert_eq!(bse_only.without_options, vec!["NIFTY", "RELIANCE"]);
        assert!(bse_only.without_futures.is_empty());
        assert_eq!(bse_only.verdict, CoverageVerdict::Short);
        assert_eq!(bse_only.gaps, vec!["no_subscribe_record"]);

        // Only NSE FUTSTK traded and ZERO NSE options traded:
        // NSE futures must NEVER mask total loss of NSE option chains either.
        let nse_fut_only = run([(50_002, EXCHANGE_SEGMENT_NSE_FNO), (1, EQUITY_SEGMENT)].into());
        assert_eq!(nse_fut_only.without_options, vec!["NIFTY", "RELIANCE"]);
        assert!(nse_fut_only.without_futures.is_empty());
        assert_eq!(nse_fut_only.verdict, CoverageVerdict::Short);

        // Only NSE option traded and ZERO futures traded:
        // options stay an honest gap, while total loss of futures is flagged.
        let nse_opt_only = run([(1_000, EXCHANGE_SEGMENT_NSE_FNO), (1, EQUITY_SEGMENT)].into());
        assert!(nse_opt_only.without_options.is_empty());
        assert_eq!(nse_opt_only.without_futures, vec!["RELIANCE", "SENSEX"]);
        assert_eq!(nse_opt_only.verdict, CoverageVerdict::Short);

        // Both an NSE option and a BSE future traded: neither side had total loss.
        let both_traded = run([
            (1_000, EXCHANGE_SEGMENT_NSE_FNO),
            (60_001, EXCHANGE_SEGMENT_BSE_FNO),
            (1, EQUITY_SEGMENT),
        ]
        .into());
        assert!(both_traded.without_options.is_empty());
        assert!(both_traded.without_futures.is_empty());
        assert_eq!(both_traded.verdict, CoverageVerdict::Partial);
        assert_eq!(both_traded.gaps, vec!["no_subscribe_record"]);

        // Spot-only candles: zero options AND zero futures traded.
        let spot_only = run([(1, EQUITY_SEGMENT)].into());
        assert_eq!(spot_only.without_options, vec!["NIFTY", "RELIANCE"]);
        assert_eq!(spot_only.without_futures, vec!["RELIANCE", "SENSEX"]);
        assert_eq!(spot_only.verdict, CoverageVerdict::Short);
    }

    /// Regression (W46-RedTeam-5): a stock with subscribed+traded `FUTSTK` and
    /// ZERO `OPTSTK` must land in `report.without_options`, emit NO
    /// contradictory `kind = "option"` rows in `table_rows`, and produce
    /// `CoverageVerdict::Short` (never `Clean`).
    #[test]
    fn test_wave46_future_only_stock_flags_without_options_and_never_emits_contradictory_rows() {
        let mut contracts = option_chain(1_000, "OPTSTK", "RELIANCE");
        contracts.extend(option_chain(2_000, "OPTIDX", "NIFTY"));
        contracts.push(future_row(50_001, "NSE", "FUTIDX", "NIFTY", 75));
        contracts.push(future_row(50_002, "NSE", "FUTSTK", "RELIANCE", 500));
        contracts.push(future_row(60_001, "BSE", "FUTIDX", "SENSEX", 20));

        let mut record = ContractDayRecord::new(test_day());
        record.finished = true;
        // NIFTY has option + future, SENSEX has future, RELIANCE has ONLY its future
        // and ZERO option contracts.
        for key in [
            (2_000, EXCHANGE_SEGMENT_NSE_FNO),
            (50_001, EXCHANGE_SEGMENT_NSE_FNO),
            (50_002, EXCHANGE_SEGMENT_NSE_FNO),
            (60_001, EXCHANGE_SEGMENT_BSE_FNO),
        ] {
            record.insert(
                key,
                ContractEntry {
                    state: SentState::Sent,
                    first_secs: Some(33_000),
                },
            );
        }

        let spots = vec![SpotName {
            key: (1, EQUITY_SEGMENT),
            symbol: "RELIANCE".to_owned(),
        }];
        let subscribed: HashMap<CoverageKey, u32> = [((1, EQUITY_SEGMENT), 32_400)].into();
        let candles: HashSet<CoverageKey> = [
            (2_000, EXCHANGE_SEGMENT_NSE_FNO),
            (50_001, EXCHANGE_SEGMENT_NSE_FNO),
            (50_002, EXCHANGE_SEGMENT_NSE_FNO),
            (60_001, EXCHANGE_SEGMENT_BSE_FNO),
            (1, EQUITY_SEGMENT),
        ]
        .into();
        let packets: HashSet<CoverageKey> = HashSet::new();
        let names = NamesRecord {
            date_ist: "2026-12-24".to_owned(),
            names_checked: true,
            ..NamesRecord::default()
        };

        let report = build_coverage(&CoverageInputs {
            day: test_day(),
            today_ymd: 20_261_224,
            open_secs: OPEN,
            contracts: Some(&contracts),
            record: Some(&record),
            spot_wanted: Some(&spots),
            fno_spots: Some(&spots),
            spot_subscribed: Some(&subscribed),
            candles: Some(&candles),
            packets: Some(&packets),
            names: Some(&names),
        });

        assert!(report.gaps.is_empty());
        assert_eq!(report.without_options, vec!["RELIANCE"]);
        assert!(report.without_futures.is_empty());
        assert!(!report.underlyings.contains_key("RELIANCE"));
        assert_eq!(report.future_underlyings["RELIANCE"].chosen, 1);
        assert_eq!(report.future_underlyings["RELIANCE"].missed(), 0);
        assert_eq!(report.verdict, CoverageVerdict::Short);

        let rows = table_rows(&report, Some(&names), 5);
        assert_unique_row_keys(&rows);

        let reliance_opt_rows: Vec<&str> = rows
            .iter()
            .filter(|r| r.scope == "underlying" && r.kind == "option" && r.underlying == "RELIANCE")
            .map(|r| r.state)
            .collect();
        assert_eq!(
            reliance_opt_rows,
            vec!["no_contracts"],
            "must emit exactly one option row (no_contracts) with no contradictory ok row"
        );

        let reliance_fut_rows: Vec<&str> = rows
            .iter()
            .filter(|r| r.scope == "underlying" && r.kind == "future" && r.underlying == "RELIANCE")
            .map(|r| r.state)
            .collect();
        assert_eq!(reliance_fut_rows, vec!["ok"]);

        let page = render_page(&report, Some(&names));
        assert!(
            page.starts_with("Coverage for 2026-12-24\nSHORT:"),
            "{page}"
        );
        assert!(
            page.contains("Underlyings with no option contract today (1)\n  RELIANCE"),
            "{page}"
        );
    }

    #[test]
    fn test_wave46_missing_future_underlying_and_bse_option_cannot_mask_nse_options() {
        let mut contracts = option_chain(1_000, "OPTSTK", "RELIANCE");
        contracts.extend(option_chain_on("BSE", 9_000, "OPTSTK", "RELIANCE"));
        contracts.extend(option_chain(2_000, "OPTIDX", "NIFTY"));
        contracts.push(future_row(50_002, "NSE", "FUTSTK", "RELIANCE", 500));
        contracts.push(future_row(60_001, "BSE", "FUTIDX", "SENSEX", 20));

        let mut record = ContractDayRecord::new(test_day());
        record.finished = true;
        // RELIANCE has an unauthorized BSE option + NSE future, ZERO NSE options;
        // SENSEX has ZERO chosen futures.
        for key in [
            (9_000, EXCHANGE_SEGMENT_BSE_FNO),
            (2_000, EXCHANGE_SEGMENT_NSE_FNO),
            (50_002, EXCHANGE_SEGMENT_NSE_FNO),
        ] {
            record.insert(
                key,
                ContractEntry {
                    state: SentState::Sent,
                    first_secs: Some(33_000),
                },
            );
        }

        let spots = vec![SpotName {
            key: (1, EQUITY_SEGMENT),
            symbol: "RELIANCE".to_owned(),
        }];
        let subscribed: HashMap<CoverageKey, u32> = [((1, EQUITY_SEGMENT), 32_400)].into();
        let candles: HashSet<CoverageKey> = [
            (9_000, EXCHANGE_SEGMENT_BSE_FNO),
            (2_000, EXCHANGE_SEGMENT_NSE_FNO),
            (50_002, EXCHANGE_SEGMENT_NSE_FNO),
            (1, EQUITY_SEGMENT),
        ]
        .into();
        let packets: HashSet<CoverageKey> = HashSet::new();
        let names = NamesRecord {
            date_ist: "2026-12-24".to_owned(),
            names_checked: true,
            ..NamesRecord::default()
        };

        let report = build_coverage(&CoverageInputs {
            day: test_day(),
            today_ymd: 20_261_224,
            open_secs: OPEN,
            contracts: Some(&contracts),
            record: Some(&record),
            spot_wanted: Some(&spots),
            fno_spots: Some(&spots),
            spot_subscribed: Some(&subscribed),
            candles: Some(&candles),
            packets: Some(&packets),
            names: Some(&names),
        });

        assert_eq!(report.without_options, vec!["RELIANCE"]);
        assert_eq!(report.without_futures, vec!["SENSEX"]);
        assert_eq!(report.verdict, CoverageVerdict::Short);

        let rows = table_rows(&report, Some(&names), 5);
        assert_unique_row_keys(&rows);
        assert_eq!(
            rows.iter()
                .filter(|r| {
                    r.scope == "underlying" && r.kind == "option" && r.underlying == "RELIANCE"
                })
                .map(|r| r.state)
                .collect::<Vec<_>>(),
            vec!["no_contracts"]
        );
        assert_eq!(
            rows.iter()
                .filter(|r| {
                    r.scope == "underlying" && r.kind == "future" && r.underlying == "SENSEX"
                })
                .map(|r| r.state)
                .collect::<Vec<_>>(),
            vec!["no_contracts"]
        );

        // Unlisted NSE_FNO candle with record=None stays an honest gap (Partial),
        // while an unlisted BSE_FNO candle cannot mask total loss of NSE options.
        let unlisted_nse_candles: HashSet<CoverageKey> =
            [(99_999, EXCHANGE_SEGMENT_NSE_FNO), (1, EQUITY_SEGMENT)].into();
        let unlisted_nse = build_coverage(&CoverageInputs {
            day: test_day(),
            today_ymd: 20_261_224,
            open_secs: OPEN,
            contracts: Some(&contracts),
            record: None,
            spot_wanted: Some(&spots),
            fno_spots: Some(&spots),
            spot_subscribed: Some(&subscribed),
            candles: Some(&unlisted_nse_candles),
            packets: Some(&packets),
            names: Some(&names),
        });
        assert!(unlisted_nse.without_options.is_empty());
        assert!(unlisted_nse.without_futures.is_empty());
        assert_eq!(unlisted_nse.verdict, CoverageVerdict::Partial);

        let unlisted_bse_candles: HashSet<CoverageKey> =
            [(99_999, EXCHANGE_SEGMENT_BSE_FNO), (1, EQUITY_SEGMENT)].into();
        let unlisted_bse = build_coverage(&CoverageInputs {
            day: test_day(),
            today_ymd: 20_261_224,
            open_secs: OPEN,
            contracts: Some(&contracts),
            record: None,
            spot_wanted: Some(&spots),
            fno_spots: Some(&spots),
            spot_subscribed: Some(&subscribed),
            candles: Some(&unlisted_bse_candles),
            packets: Some(&packets),
            names: Some(&names),
        });
        assert_eq!(unlisted_bse.without_options, vec!["NIFTY", "RELIANCE"]);
        assert!(unlisted_bse.without_futures.is_empty());
        assert_eq!(unlisted_bse.verdict, CoverageVerdict::Short);
    }

    #[test]
    fn test_futures_read_mirrors_subscribe_record_availability() {
        let contracts = vec![future_row(92_001, "NSE", "FUTIDX", "NIFTY", 75)];
        let spots = vec![SpotName {
            key: (1, EQUITY_SEGMENT),
            symbol: "RELIANCE".to_owned(),
        }];
        let subscribed: HashMap<CoverageKey, u32> = [((1, EQUITY_SEGMENT), 32_400)].into();
        let candles: HashSet<CoverageKey> =
            [(92_001, EXCHANGE_SEGMENT_NSE_FNO), (1, EQUITY_SEGMENT)].into();
        let packets: HashSet<CoverageKey> = candles.clone();
        let names = NamesRecord {
            date_ist: "2026-12-24".to_owned(),
            names_checked: true,
            ..NamesRecord::default()
        };

        let mut record = ContractDayRecord::new(test_day());
        record.finished = true;
        record.insert(
            (92_001, EXCHANGE_SEGMENT_NSE_FNO),
            ContractEntry {
                state: SentState::Sent,
                first_secs: Some(33_000),
            },
        );

        let with_record = build_coverage(&CoverageInputs {
            day: test_day(),
            today_ymd: 20_261_224,
            open_secs: OPEN,
            contracts: Some(&contracts),
            record: Some(&record),
            spot_wanted: Some(&spots),
            fno_spots: Some(&spots),
            spot_subscribed: Some(&subscribed),
            candles: Some(&candles),
            packets: Some(&packets),
            names: Some(&names),
        });
        assert!(with_record.futures_read());
        assert!(with_record.options_read());

        let without_record = build_coverage(&CoverageInputs {
            day: test_day(),
            today_ymd: 20_261_224,
            open_secs: OPEN,
            contracts: Some(&contracts),
            record: None,
            spot_wanted: Some(&spots),
            fno_spots: Some(&spots),
            spot_subscribed: Some(&subscribed),
            candles: Some(&candles),
            packets: Some(&packets),
            names: Some(&names),
        });
        assert!(!without_record.futures_read());
        assert!(!without_record.options_read());
    }
}
