//! The row-by-row, column-by-column comparison of the raw rebuild check
//! (owner Quote 68 step 5). Pure: no file, network or clock.
//!
//! Both sides arrive in time order, the rebuilt rows in write-ahead-log order
//! and the stored rows by designated timestamp, so only a window of rows is
//! ever held. Rows are matched on the table's DEDUP key (timestamp to the
//! microsecond QuestDB keeps, contract id, segment, side, capture sequence)
//! and every other stored column is compared: numbers bit for bit, a blank
//! cell never equal to 0, arrays slot by slot with a missing price keeping
//! its slot.

use std::collections::{BTreeMap, HashMap, VecDeque};

use anyhow::{Context as _, Result, bail};
use tickvault_storage::captured_rows::{CapturedBook, CapturedTick};
use tickvault_storage::day_repair_coverage::{csv_fields, parse_ts_micros, segment_code_of};

/// How far apart, in microseconds, the same row can sit in the two streams.
/// Rows are staged within milliseconds of receipt and a `ticks` row is stamped
/// at most about two seconds from it, so this is generous.
pub const MATCH_WINDOW_MICROS: i64 = 15 * 1_000_000;

/// Differing rows kept word for word per class.
pub const SAMPLES_PER_CLASS: usize = 1_000;

/// The table one run checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckedTable {
    MarketDepthBook,
    TickQuotes,
    Ticks,
}

/// How a stored cell is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Num,
    Int,
    Time,
    Array,
    Text,
}

const TICK_COLUMNS: [(&str, Kind); 15] = [
    ("ltp", Kind::Num),
    ("open", Kind::Num),
    ("high", Kind::Num),
    ("low", Kind::Num),
    ("close", Kind::Num),
    ("volume", Kind::Int),
    ("oi", Kind::Int),
    ("oi_day_high", Kind::Int),
    ("oi_day_low", Kind::Int),
    ("avg_price", Kind::Num),
    ("last_trade_qty", Kind::Int),
    ("total_buy_qty", Kind::Int),
    ("total_sell_qty", Kind::Int),
    ("received_at", Kind::Time),
    ("payload_hash", Kind::Int),
];
const QUOTE_COLUMNS: [(&str, Kind); 16] = [
    TICK_COLUMNS[0],
    TICK_COLUMNS[1],
    TICK_COLUMNS[2],
    TICK_COLUMNS[3],
    TICK_COLUMNS[4],
    TICK_COLUMNS[5],
    TICK_COLUMNS[6],
    TICK_COLUMNS[7],
    TICK_COLUMNS[8],
    TICK_COLUMNS[9],
    TICK_COLUMNS[10],
    TICK_COLUMNS[11],
    TICK_COLUMNS[12],
    TICK_COLUMNS[13],
    TICK_COLUMNS[14],
    ("exchange_timestamp", Kind::Time),
];
const BOOK_COLUMNS: [(&str, Kind); 5] = [
    ("depth_kind", Kind::Text),
    ("levels", Kind::Int),
    ("price", Kind::Array),
    ("quantity", Kind::Array),
    ("orders", Kind::Array),
];

/// The columns that make the key, plus the feed and the name.
const KEY_COLUMNS: [&str; 6] = [
    "ts",
    "security_id",
    "segment",
    "capture_seq",
    "feed",
    "contract",
];

impl CheckedTable {
    /// The QuestDB table name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::MarketDepthBook => "market_depth_book",
            Self::TickQuotes => "tick_quotes",
            Self::Ticks => "ticks",
        }
    }

    /// The table of that name.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        [Self::MarketDepthBook, Self::TickQuotes, Self::Ticks]
            .into_iter()
            .find(|t| t.name() == name)
    }

    pub(super) const fn columns(self) -> &'static [(&'static str, Kind)] {
        match self {
            Self::MarketDepthBook => &BOOK_COLUMNS,
            Self::TickQuotes => &QUOTE_COLUMNS,
            Self::Ticks => &TICK_COLUMNS,
        }
    }
}

/// One compared value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cell {
    Blank,
    /// A number, as its `f64` bits.
    Num(u64),
    /// A whole number, or a time in microseconds.
    Int(i64),
    /// Array slots as `f64` bits; a slot with no value is [`NO_VALUE`].
    Array(Box<[u64]>),
    Text(Box<str>),
}

/// The one bit pattern an empty array slot is compared as.
const NO_VALUE: u64 = f64::NAN.to_bits();

fn slot_bits(v: f64) -> u64 {
    if v.is_nan() { NO_VALUE } else { v.to_bits() }
}

fn num(v: Option<f64>) -> Cell {
    // QuestDB stores a non-finite double as null.
    v.filter(|v| v.is_finite())
        .map_or(Cell::Blank, |v| Cell::Num(v.to_bits()))
}

fn int(v: Option<i64>) -> Cell {
    v.map_or(Cell::Blank, Cell::Int)
}

fn micros(v: Option<i64>) -> Cell {
    int(v.map(|n| n.div_euclid(1_000)))
}

/// The table's DEDUP key, less the constant feed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RowKey {
    /// Designated timestamp, IST microseconds.
    pub ts_micros: i64,
    pub security_id: i64,
    /// Wire code, or 255 for a segment the decoder does not know.
    pub segment: u8,
    /// `b'b'` or `b'a'` for a book side, 0 elsewhere.
    pub side: u8,
    pub capture_seq: i64,
}

/// One row, from either side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub key: RowKey,
    pub contract: Option<Box<str>>,
    pub cells: Box<[Cell]>,
}

fn segment_code(name: &str) -> u8 {
    segment_code_of(name).unwrap_or(u8::MAX)
}

fn side_code(name: &str) -> u8 {
    name.bytes().next().unwrap_or(0)
}

/// A rebuilt `ticks` or `tick_quotes` row. O(columns).
#[must_use]
// TEST-EXEMPT: both sides of every comparison test go through it.
pub fn row_of_tick(t: &CapturedTick<'_>) -> Row {
    let r = &t.row;
    let mut cells = vec![
        num(Some(r.ltp)),
        num(r.open),
        num(r.high),
        num(r.low),
        num(r.close),
        int(Some(r.volume)),
        int(r.oi),
        int(r.oi_day_high),
        int(r.oi_day_low),
        num(r.avg_price),
        int(r.last_trade_qty),
        int(r.total_buy_qty),
        int(r.total_sell_qty),
        micros(r.received_at_ist_nanos),
        int(r.payload_hash),
    ];
    if t.table == CheckedTable::TickQuotes.name() {
        cells.push(micros(t.exchange_ts_ist_nanos));
    }
    Row {
        key: RowKey {
            ts_micros: r.ts_ist_nanos.div_euclid(1_000),
            security_id: r.security_id,
            segment: segment_code(r.segment),
            side: 0,
            capture_seq: r.capture_seq,
        },
        contract: t.contract.map(Into::into),
        cells: cells.into_boxed_slice(),
    }
}

/// A rebuilt `market_depth_book` row. O(levels).
#[must_use]
// TEST-EXEMPT: both sides of every comparison test go through it.
pub fn row_of_book(b: &CapturedBook<'_>) -> Row {
    let array = |v: &[f64]| Cell::Array(v.iter().map(|x| slot_bits(*x)).collect());
    Row {
        key: RowKey {
            ts_micros: b.ts_nanos.div_euclid(1_000),
            security_id: b.security_id,
            segment: segment_code(b.segment),
            side: side_code(b.side),
            capture_seq: b.capture_seq,
        },
        contract: b.contract.map(Into::into),
        cells: Box::new([
            Cell::Text(b.depth_kind.into()),
            Cell::Int(i64::try_from(b.prices.len()).unwrap_or(i64::MAX)),
            array(b.prices),
            array(b.quantities),
            array(b.orders),
        ]),
    }
}

/// Where a stored CSV keeps each compared column.
#[derive(Debug, Clone)]
pub struct StoredColumns {
    ts: usize,
    security_id: usize,
    segment: usize,
    capture_seq: usize,
    feed: usize,
    contract: usize,
    side: Option<usize>,
    values: Vec<(usize, Kind)>,
}

impl StoredColumns {
    /// Reads a CSV header line.
    ///
    /// # Errors
    /// A compared column is missing, or the file holds one this check does
    /// not know: a column nothing compares could hide a difference.
    pub fn from_header(table: CheckedTable, header: &str) -> Result<Self> {
        let names = csv_fields(header);
        let at = |name: &str| {
            names
                .iter()
                .position(|n| n == name)
                .with_context(|| format!("the stored {} file has no {name} column", table.name()))
        };
        for n in &names {
            let known = KEY_COLUMNS.contains(&n.as_str())
                || table.columns().iter().any(|(c, _)| c == n)
                || (table == CheckedTable::MarketDepthBook && n == "side");
            if !known {
                bail!(
                    "the stored {} file has a column this check does not compare: {n:?}",
                    table.name()
                );
            }
        }
        Ok(Self {
            ts: at("ts")?,
            security_id: at("security_id")?,
            segment: at("segment")?,
            capture_seq: at("capture_seq")?,
            feed: at("feed")?,
            contract: at("contract")?,
            side: match table {
                CheckedTable::MarketDepthBook => Some(at("side")?),
                CheckedTable::TickQuotes | CheckedTable::Ticks => None,
            },
            values: table
                .columns()
                .iter()
                .map(|(c, k)| Ok((at(c)?, *k)))
                .collect::<Result<_>>()?,
        })
    }

    /// Reads one data line. O(line).
    ///
    /// # Errors
    /// A cell that does not parse, a missing cell, or a feed other than Dhan.
    pub fn parse(&self, line: &str) -> Result<Row> {
        let f = csv_fields(line);
        let get = |i: usize| {
            f.get(i)
                .map(String::as_str)
                .with_context(|| format!("a short stored line: {line:?}"))
        };
        let whole = |i: usize| -> Result<i64> {
            let t = get(i)?;
            t.parse()
                .with_context(|| format!("{t:?} is not a whole number"))
        };
        let feed = get(self.feed)?;
        if feed != "dhan" {
            bail!("a stored row of feed {feed:?}: this check rebuilds Dhan rows only");
        }
        let contract = get(self.contract)?;
        Ok(Row {
            key: RowKey {
                ts_micros: parse_ts_micros(get(self.ts)?)?.context("a stored row with no ts")?,
                security_id: whole(self.security_id)?,
                segment: segment_code(get(self.segment)?),
                side: match self.side {
                    Some(i) => side_code(get(i)?),
                    None => 0,
                },
                capture_seq: whole(self.capture_seq)?,
            },
            contract: (!contract.is_empty()).then(|| contract.into()),
            cells: self
                .values
                .iter()
                .map(|(i, k)| cell_of(get(*i)?, *k))
                .collect::<Result<_>>()?,
        })
    }
}

fn cell_of(text: &str, kind: Kind) -> Result<Cell> {
    if text.is_empty() {
        return Ok(Cell::Blank);
    }
    let number = |t: &str| -> Result<f64> {
        t.parse::<f64>()
            .with_context(|| format!("{t:?} is not a number"))
    };
    Ok(match kind {
        Kind::Num => Cell::Num(number(text)?.to_bits()),
        Kind::Int => Cell::Int(
            text.parse()
                .with_context(|| format!("{text:?} is not a whole number"))?,
        ),
        Kind::Time => int(parse_ts_micros(text)?),
        Kind::Text => Cell::Text(text.into()),
        Kind::Array => {
            let inner = text
                .strip_prefix('[')
                .and_then(|t| t.strip_suffix(']'))
                .with_context(|| format!("{text:?} is not an array"))?;
            if inner.is_empty() {
                return Ok(Cell::Array(Box::new([])));
            }
            Cell::Array(
                inner
                    .split(',')
                    .map(|s| match s.trim() {
                        "null" | "NaN" | "" => Ok(NO_VALUE),
                        s => number(s).map(slot_bits),
                    })
                    .collect::<Result<_>>()?,
            )
        }
    })
}

/// Why a row is not equal on both sides.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Difference {
    /// The same row with a different value.
    ColumnDiff,
    /// The same row under another contract name (a blank included).
    NameDiff,
    /// Stored, and no recorded packet makes it.
    StoredNotInRaw,
    /// A recorded packet makes it, and it is not stored.
    RawNotStored,
    /// Stored from a copy the decisions file says was dropped.
    CopyChoice,
    /// Stored here, while the recording routes the packet to the other table.
    TableSwap,
    /// From a frame recorded with no receipt time, so its timestamp cannot
    /// be rebuilt.
    ReceiptUnknown,
    /// Two stored copies of one partition disagree on the row.
    CopiesDisagree,
    /// One stored copy holds the row twice.
    StoredTwice,
}

impl Difference {
    /// Every class, in report order.
    pub const ALL: [Self; 9] = [
        Self::ColumnDiff,
        Self::NameDiff,
        Self::StoredNotInRaw,
        Self::RawNotStored,
        Self::CopyChoice,
        Self::TableSwap,
        Self::ReceiptUnknown,
        Self::CopiesDisagree,
        Self::StoredTwice,
    ];

    /// The name the report uses.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::ColumnDiff => "COLUMN_DIFF",
            Self::NameDiff => "NAME_DIFF",
            Self::StoredNotInRaw => "STORED_NOT_IN_RAW",
            Self::RawNotStored => "RAW_NOT_STORED",
            Self::CopyChoice => "COPY_CHOICE",
            Self::TableSwap => "TABLE_SWAP",
            Self::ReceiptUnknown => "RECEIPT_UNKNOWN",
            Self::CopiesDisagree => "COPIES_DISAGREE",
            Self::StoredTwice => "STORED_TWICE",
        }
    }
}

/// What the comparison found.
#[derive(Debug, Default)]
pub struct Findings {
    /// Rebuilt rows of the checked table and span.
    pub raw_rows: u64,
    /// Distinct stored rows.
    pub stored_rows: u64,
    /// Rows equal in every column.
    pub equal: u64,
    /// Rebuilt rows with no stored row, on a day the table was not stored
    /// ([`Comparer::raw_only`]).
    pub only_raw: u64,
    /// Stored rows the recording does not make, kept in such a day's export.
    pub only_stored: u64,
    counts: BTreeMap<Difference, u64>,
    samples: BTreeMap<Difference, Vec<String>>,
    /// How often each column differed, most telling first in the report.
    pub columns: BTreeMap<&'static str, u64>,
}

impl Findings {
    /// Rows of one class.
    #[must_use]
    pub fn count(&self, d: Difference) -> u64 {
        self.counts.get(&d).copied().unwrap_or(0)
    }

    /// Every row that is not equal on both sides.
    #[must_use]
    pub fn differences(&self) -> u64 {
        self.counts.values().sum()
    }

    /// The first rows of one class, word for word.
    #[must_use]
    pub fn samples(&self, d: Difference) -> &[String] {
        self.samples.get(&d).map_or(&[], Vec::as_slice)
    }

    fn add(&mut self, d: Difference, text: impl FnOnce() -> String) {
        *self.counts.entry(d).or_insert(0) += 1;
        let kept = self.samples.entry(d).or_default();
        if kept.len() < SAMPLES_PER_CLASS {
            kept.push(text());
        }
    }
}

struct Stored {
    row: Row,
    /// One bit per stored copy that holds it.
    copies: u64,
}

/// The rows of a frame the raw side leaves out, remembered so a stored row
/// with that number is explained.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeftOut {
    /// The decisions file says this copy was dropped.
    Dropped,
    /// The packet routes to the other tick table.
    OtherTable,
    /// The frame has no recorded receipt time.
    NoReceipt,
}

/// The windowed comparison. SPACE: the rows of about two
/// [`MATCH_WINDOW_MICROS`] of the day.
pub struct Comparer {
    table: CheckedTable,
    /// `[from, to)` in IST microseconds: rows outside it are ignored.
    span: (i64, i64),
    stored: HashMap<RowKey, Stored, ahash::RandomState>,
    order: VecDeque<RowKey>,
    left_out: HashMap<i64, LeftOut, ahash::RandomState>,
    left_order: VecDeque<(i64, i64)>,
    clock: i64,
    /// Set for a day the table was not stored: a rebuilt row with no stored
    /// row is what is expected, and a stored row no packet makes (one the
    /// recording could not vouch for) is collected here instead of being a
    /// difference.
    kept: Option<Vec<Row>>,
    pub findings: Findings,
}

impl Comparer {
    #[must_use]
    pub fn new(table: CheckedTable, span: (i64, i64)) -> Self {
        Self {
            table,
            span,
            stored: HashMap::default(),
            order: VecDeque::new(),
            left_out: HashMap::default(),
            left_order: VecDeque::new(),
            clock: i64::MIN,
            kept: None,
            findings: Findings::default(),
        }
    }

    /// For a day the table was not stored a second time: the rows the
    /// database does hold are the ones the recording could not vouch for.
    #[must_use]
    pub fn raw_only(mut self) -> Self {
        self.kept = Some(Vec::new());
        self
    }

    /// The stored rows judged since the last call that belong to the day's
    /// rows although no recorded packet makes them.
    pub fn take_kept(&mut self) -> Vec<Row> {
        self.kept.as_mut().map(std::mem::take).unwrap_or_default()
    }

    /// The oldest stored row still waiting for its rebuilt one. O(window).
    #[must_use]
    pub fn oldest_waiting(&self) -> Option<i64> {
        self.stored.keys().map(|k| k.ts_micros).min()
    }

    /// Moves the raw side's clock to a frame's receipt (IST microseconds) and
    /// returns how far the stored side must be read before the frame's rows
    /// are given. Stored rows too old to be met any more are judged now.
    pub fn advance(&mut self, receipt_micros: i64) -> i64 {
        self.clock = self.clock.max(receipt_micros);
        let oldest = self.clock.saturating_sub(MATCH_WINDOW_MICROS);
        while let Some(key) = self.order.front().copied()
            && key.ts_micros < oldest
        {
            self.order.pop_front();
            self.judge_unmet(key);
        }
        // Kept longer than any stored row it could explain.
        let forget = oldest.saturating_sub(MATCH_WINDOW_MICROS.saturating_mul(2));
        while let Some((at, seq)) = self.left_order.front().copied()
            && at < forget
        {
            self.left_order.pop_front();
            self.left_out.remove(&seq);
        }
        self.clock.saturating_add(MATCH_WINDOW_MICROS)
    }

    fn judge_unmet(&mut self, key: RowKey) {
        let Some(s) = self.stored.remove(&key) else {
            return;
        };
        let class = match self.left_out.get(&key.capture_seq) {
            Some(LeftOut::Dropped) => Difference::CopyChoice,
            Some(LeftOut::OtherTable) => Difference::TableSwap,
            Some(LeftOut::NoReceipt) => Difference::ReceiptUnknown,
            None => Difference::StoredNotInRaw,
        };
        // Every row but one from the copy the other copy already stands for.
        if class != Difference::CopyChoice
            && let Some(kept) = self.kept.as_mut()
        {
            self.findings.only_stored += 1;
            kept.push(s.row);
            return;
        }
        self.findings.add(class, || describe(&s.row));
    }

    /// One stored row, from copy number `copy` of its partition.
    pub fn stored(&mut self, copy: usize, row: Row) {
        if !self.in_span(row.key.ts_micros) {
            return;
        }
        let bit = 1_u64 << copy.min(63);
        let Some(held) = self.stored.get_mut(&row.key) else {
            self.findings.stored_rows += 1;
            self.order.push_back(row.key);
            self.stored.insert(row.key, Stored { row, copies: bit });
            return;
        };
        if held.copies & bit != 0 {
            self.findings
                .add(Difference::StoredTwice, || describe(&row));
            return;
        }
        held.copies |= bit;
        // The after-close name repair fills a blank name, so an earlier copy
        // of the same partition can lack it: the filled one stands.
        let names_agree = match (&held.row.contract, &row.contract) {
            (None, Some(name)) => {
                held.row.contract = Some(name.clone());
                true
            }
            (Some(_), None) => true,
            (a, b) => a == b,
        };
        if held.row.cells != row.cells || !names_agree {
            let both = format!("{} | other copy: {}", describe(&held.row), describe(&row));
            self.findings.add(Difference::CopiesDisagree, || both);
        }
    }

    /// One rebuilt row of the checked table.
    pub fn rebuilt(&mut self, row: &Row) {
        if !self.in_span(row.key.ts_micros) {
            return;
        }
        self.findings.raw_rows += 1;
        let Some(Stored { row: stored, .. }) = self.stored.remove(&row.key) else {
            if self.kept.is_some() {
                self.findings.only_raw += 1;
                return;
            }
            self.findings
                .add(Difference::RawNotStored, || describe(row));
            return;
        };
        let mut differing = Vec::new();
        for ((name, _), (raw, kept)) in self
            .table
            .columns()
            .iter()
            .zip(row.cells.iter().zip(stored.cells.iter()))
        {
            if raw != kept {
                differing.push(*name);
            }
        }
        if row.cells.len() != stored.cells.len() {
            differing.push("column_count");
        }
        for name in &differing {
            *self.findings.columns.entry(*name).or_insert(0) += 1;
        }
        if !differing.is_empty() {
            self.findings.add(Difference::ColumnDiff, || {
                format!(
                    "{} | raw: {} | stored: {}",
                    differing.join(","),
                    describe(row),
                    describe(&stored)
                )
            });
        } else if row.contract != stored.contract {
            self.findings.add(Difference::NameDiff, || {
                format!("raw: {} | stored: {}", describe(row), describe(&stored))
            });
        } else {
            self.findings.equal += 1;
        }
    }

    /// A packet the raw side makes no row of the checked table for, so a
    /// stored row carrying its number can be explained.
    pub fn leave_out(&mut self, capture_seq: i64, why: LeftOut) {
        if self.left_out.insert(capture_seq, why).is_none() {
            self.left_order.push_back((self.clock, capture_seq));
        }
    }

    /// Whether a timestamp is in the checked span.
    #[must_use]
    pub const fn in_span(&self, ts_micros: i64) -> bool {
        ts_micros >= self.span.0 && ts_micros < self.span.1
    }

    /// The end of both streams: every stored row still waiting is judged.
    pub fn finish(&mut self) {
        while let Some(key) = self.order.pop_front() {
            self.judge_unmet(key);
        }
    }
}

fn describe(r: &Row) -> String {
    let cell = |c: &Cell| match c {
        Cell::Blank => "blank".to_owned(),
        Cell::Num(b) => f64::from_bits(*b).to_string(),
        Cell::Int(i) => i.to_string(),
        Cell::Text(t) => t.to_string(),
        Cell::Array(a) => {
            let slots: Vec<String> = a.iter().map(|b| f64::from_bits(*b).to_string()).collect();
            format!("[{}]", slots.join(" "))
        }
    };
    let cells: Vec<String> = r.cells.iter().map(cell).collect();
    format!(
        "seq={} id={} segment={} side={} ts={} name={} [{}]",
        r.key.capture_seq,
        r.key.security_id,
        r.key.segment,
        r.key.side,
        r.key.ts_micros,
        r.contract.as_deref().unwrap_or("blank"),
        cells.join(", ")
    )
}

#[cfg(test)]
#[path = "compare_tests.rs"]
pub(super) mod tests;
