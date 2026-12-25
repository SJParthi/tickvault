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
use crate::contract_underlying_map::contract_label;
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
        self.chosen += 1;
        match state {
            CoverageState::NotSubscribed | CoverageState::Unanswered => self.not_subscribed += 1,
            CoverageState::DroppedMidDay => self.dropped += 1,
            CoverageState::NothingReceived | CoverageState::NoCandle => {
                self.subscribed += 1;
                self.nothing_received += 1;
            }
            CoverageState::Late => {
                self.subscribed += 1;
                self.late += 1;
            }
            CoverageState::NoTrade => {
                self.subscribed += 1;
                self.no_trade += 1;
            }
            CoverageState::Unknown => {
                self.subscribed += 1;
                self.unknown += 1;
            }
            CoverageState::Ok => self.subscribed += 1,
        }
    }

    /// Wanted and not recorded for the whole day.
    #[must_use]
    pub const fn missed(&self) -> usize {
        self.not_subscribed + self.dropped + self.nothing_received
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
    /// Spot instruments.
    pub spots: CoverageCounts,
    /// Per option underlying, by name.
    pub underlyings: BTreeMap<String, CoverageCounts>,
    /// Underlyings with a current chain and not one chosen contract.
    pub without_options: Vec<String>,
    /// Stocks with derivatives whose own price was not recorded.
    pub fno_without_spot: Vec<String>,
    /// Named option contracts, worst state first.
    pub option_names: Vec<NamedInstrument>,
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
        spots: CoverageCounts::default(),
        underlyings: BTreeMap::new(),
        without_options: Vec::new(),
        fno_without_spot: Vec::new(),
        option_names: Vec::new(),
        spot_names: Vec::new(),
        not_named: 0,
    };
    judge_options(inputs, evidence, &mut report);
    judge_spots(inputs, evidence, &mut report);
    for names in [&mut report.option_names, &mut report.spot_names] {
        names.sort_by(|a, b| {
            (a.state, &a.underlying, &a.name, a.key).cmp(&(b.state, &b.underlying, &b.name, b.key))
        });
        report.not_named += names.len().saturating_sub(MAX_NAMED);
        names.truncate(MAX_NAMED);
    }
    let missed = report.options.missed()
        + report.spots.missed()
        + report.options.late
        + report.spots.late
        + report.without_options.len()
        + report.fno_without_spot.len();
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

fn judge_options(inputs: &CoverageInputs<'_>, evidence: Evidence<'_>, report: &mut CoverageReport) {
    // No record at all: only a day with not one option candle is certain, and
    // then every chain is missing. Anything else stays a gap, not a guess.
    let fno = tickvault_common::constants::EXCHANGE_SEGMENT_NSE_FNO;
    let nothing_traded = inputs
        .candles
        .is_some_and(|c| !c.iter().any(|(_, segment)| *segment == fno));
    if inputs.record.is_none() && !nothing_traded {
        return;
    }
    // The file's rows by key, read the way the subscribe check reads them.
    let index = inputs
        .contracts
        .map(|rows| build_expiry_index(rows, inputs.today_ymd, None));
    let chosen = inputs.record.map(ContractDayRecord::sorted);
    for (key, entry) in chosen.unwrap_or_default() {
        let state = evidence.judge(key, Some(entry));
        let row = index.as_ref().and_then(|index| {
            let segment = tickvault_common::types::ExchangeSegment::from_byte(key.1)?;
            index.by_key.get(&(key.0, segment)).copied()
        });
        let underlying = row.map_or(UNLISTED, |r| r.u.trim());
        report.options.add(state);
        report
            .underlyings
            .entry(underlying.to_owned())
            .or_default()
            .add(state);
        if state.is_named() {
            report.option_names.push(NamedInstrument {
                key,
                underlying: underlying.to_owned(),
                name: row.map_or_else(
                    || format!("id {}", key.0),
                    |r| contract_label(&r.u, r.e, r.s, &r.l),
                ),
                state,
                first_secs: entry.first_secs,
            });
        }
    }
    let Some(index) = index else {
        return;
    };
    // Every underlying the app is meant to carry: all NSE stock chains and
    // the index chains it subscribes in full.
    let wanted: BTreeSet<&str> = index
        .nearest
        .keys()
        .filter(|(segment, is_index, underlying)| {
            Some(*segment) == artifact_option_segment("NSE")
                && (!is_index || FULL_CHAIN_INDEX_UNDERLYINGS.contains(underlying))
        })
        .map(|(_, _, underlying)| underlying.trim())
        .filter(|name| !name.contains("NSETEST"))
        .collect();
    report.without_options = wanted
        .into_iter()
        .filter(|name| !report.underlyings.contains_key(*name))
        .map(str::to_owned)
        .collect();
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
        row.state = if counts.missed() + counts.late > 0 {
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
    for name in &report.fno_without_spot {
        let mut row = blank("name", "spot");
        row.underlying.clone_from(name);
        row.state = "fno_stock_not_recorded";
        rows.push(row);
    }
    for (kind, named) in [
        ("option", &report.option_names),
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
